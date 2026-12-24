//! Tracked, panic-safe background task spawning and graceful cancellation.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Error returned when a background task cannot be spawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RuntimeError {
    /// No Tokio runtime is currently active on this thread.
    NoTokioRuntime,
    /// The [`TaskTracker`] has been closed and no longer accepts new tasks.
    TrackerClosed,
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoTokioRuntime => {
                f.write_str("no active Tokio runtime available to spawn background task")
            }
            Self::TrackerClosed => {
                f.write_str("task tracker is closed and cannot accept new tasks")
            }
        }
    }
}

impl std::error::Error for RuntimeError {}

/// Spawns a background task on the currently active Tokio runtime without panicking.
///
/// # Errors
///
/// Returns [`RuntimeError::NoTokioRuntime`] if called outside a Tokio runtime context.
pub fn spawn<F>(future: F) -> Result<JoinHandle<F::Output>, RuntimeError>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let handle = Handle::try_current().map_err(|_| RuntimeError::NoTokioRuntime)?;
    Ok(spawn_on(&handle, future))
}

/// Spawns a background task onto an explicit Tokio runtime [`Handle`].
pub fn spawn_on<F>(handle: &Handle, future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    // Sole permitted task-spawn entrypoint in the workspace; tracked supervision
    // and shutdown coordination attach here rather than scattered `tokio::spawn` calls.
    #[allow(clippy::disallowed_methods)]
    handle.spawn(future)
}

struct TrackerInner {
    token: CancellationToken,
    active: AtomicUsize,
    closed: AtomicBool,
    notify: Notify,
}

struct TaskGuard {
    inner: Arc<TrackerInner>,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        if self.inner.active.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.inner.notify.notify_waiters();
        }
    }
}

/// Safe, lock-free background task tracker combining [`CancellationToken`]
/// cooperative cancellation with zero-leak active-task accounting.
///
/// Every spawned task carries a [`Drop`] guard that decrements the active task
/// count on normal completion, cancellation, or panic, ensuring
/// [`TaskTracker::close_and_wait`] never hangs or leaks tasks.
#[derive(Clone)]
pub struct TaskTracker {
    inner: Arc<TrackerInner>,
}

impl fmt::Debug for TaskTracker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskTracker")
            .field("active_count", &self.active_count())
            .field("closed", &self.is_closed())
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl Default for TaskTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskTracker {
    /// Creates a new open [`TaskTracker`] with zero active tasks.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(TrackerInner {
                token: CancellationToken::new(),
                active: AtomicUsize::new(0),
                closed: AtomicBool::new(false),
                notify: Notify::new(),
            }),
        }
    }

    /// Returns a clone of this tracker's [`CancellationToken`].
    #[must_use]
    pub fn token(&self) -> CancellationToken {
        self.inner.token.clone()
    }

    /// Returns a child [`CancellationToken`] cancelled automatically when this
    /// tracker is cancelled.
    #[must_use]
    pub fn child_token(&self) -> CancellationToken {
        self.inner.token.child_token()
    }

    /// Spawns `future` on the currently active Tokio runtime under this tracker.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::TrackerClosed`] if this tracker has been closed,
    /// or [`RuntimeError::NoTokioRuntime`] if no Tokio runtime is active.
    pub fn spawn<F>(&self, future: F) -> Result<JoinHandle<F::Output>, RuntimeError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(RuntimeError::TrackerClosed);
        }
        let handle = Handle::try_current().map_err(|_| RuntimeError::NoTokioRuntime)?;
        self.spawn_on(&handle, future)
    }

    /// Spawns `future` onto an explicit Tokio runtime [`Handle`] under this tracker.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::TrackerClosed`] if this tracker has been closed.
    pub fn spawn_on<F>(
        &self,
        handle: &Handle,
        future: F,
    ) -> Result<JoinHandle<F::Output>, RuntimeError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(RuntimeError::TrackerClosed);
        }

        // Reserve a slot with `SeqCst` before re-checking `closed` (also `SeqCst`)
        // so `close_and_wait` (`closed.store(true, SeqCst)` -> `active.load(SeqCst)`)
        // cannot observe `active == 0` concurrently with an accepted spawn across
        // store buffers.
        self.inner.active.fetch_add(1, Ordering::SeqCst);
        let guard = TaskGuard {
            inner: Arc::clone(&self.inner),
        };
        if self.inner.closed.load(Ordering::SeqCst) {
            drop(guard);
            return Err(RuntimeError::TrackerClosed);
        }

        Ok(spawn_on(handle, async move {
            let _guard = guard;
            future.await
        }))
    }

    /// Signals cancellation to all tasks observing [`TaskTracker::token`].
    pub fn cancel(&self) {
        self.inner.token.cancel();
    }

    /// Closes the tracker so no further tasks may be spawned into it.
    pub fn close(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
    }

    /// Returns `true` if [`TaskTracker::close`] or [`TaskTracker::close_and_wait`]
    /// has been called.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    /// Returns `true` if [`TaskTracker::cancel`] has been called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inner.token.is_cancelled()
    }

    /// Returns the number of currently active tracked tasks.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.inner.active.load(Ordering::SeqCst)
    }

    /// Waits until [`TaskTracker::active_count`] reaches zero.
    pub async fn wait(&self) {
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.active.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Closes the tracker, cancels its [`CancellationToken`], and awaits
    /// completion of all currently active tasks.
    pub async fn close_and_wait(&self) {
        self.close();
        self.cancel();
        self.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::Notify;

    use super::{RuntimeError, TaskTracker, spawn};

    #[tokio::test]
    async fn spawn_runs_future_to_completion() {
        let handle = spawn(async { 21 + 21 }).unwrap();
        let result = handle.await.unwrap();
        assert_eq!(result, 42);
    }

    #[test]
    fn spawn_outside_tokio_runtime_returns_error() {
        let err = spawn(async { 1_u32 }).unwrap_err();
        assert_eq!(err, RuntimeError::NoTokioRuntime);

        let tracker = TaskTracker::new();
        let tracker_err = tracker.spawn(async { 1_u32 }).unwrap_err();
        assert_eq!(tracker_err, RuntimeError::NoTokioRuntime);
        assert_eq!(tracker.active_count(), 0);
    }

    #[tokio::test]
    async fn tracker_accounts_for_completion_cancellation_and_panics() {
        let tracker = TaskTracker::new();
        let started = Arc::new(Notify::new());
        let started_c = Arc::clone(&started);
        let token = tracker.token();

        let _cancellable = tracker
            .spawn(async move {
                started_c.notify_one();
                token.cancelled().await;
            })
            .unwrap();
        started.notified().await;
        assert_eq!(tracker.active_count(), 1);

        let panic_handle = tracker
            .spawn(async move {
                panic!("simulated background task panic");
            })
            .unwrap();
        assert!(panic_handle.await.unwrap_err().is_panic());

        tracker.close_and_wait().await;
        assert_eq!(tracker.active_count(), 0);
        assert!(tracker.is_closed());
        assert!(tracker.is_cancelled());

        let rejected = tracker.spawn(async {}).unwrap_err();
        assert_eq!(rejected, RuntimeError::TrackerClosed);
    }
}

#![forbid(unsafe_code)]
//! Exhaustive Loom model-checks for self-contained Loom models of the two
//! lock-free atomic protocols in `cloudflare-flagship` (modeling the atomic
//! cell and guards directly under `loom::sync::atomic` rather than running
//! Loom inside `arc-swap`):
//!
//! 1. **Wait-free `PublishedClientState` + `required_context_epoch` read guard**
//!    (`src/providers/client.rs`):
//!    - Writer serializes `store_published` behind `lifecycle: Mutex<_>`,
//!      raising `required_context_epoch` (`Release`) before swapping the atomic
//!      published cell (`Release`), and atomically marking `Fatal` with cleared
//!      snapshot in a single swap.
//!    - Wait-free readers load the published cell (`Acquire`), reject `Fatal`,
//!      load `required_context_epoch` (`Acquire`), and reject
//!      `published.context_epoch < req`.
//!    - Verified across identity switch (`Alice -> Bob`), terminal `Fatal`, and
//!      the `A -> B -> A` stale epoch-1 completion race.
//!
//! 2. **4-state `SeqCst` CAS pre-poll drop guard protocol**
//!    (`src/openfeature/registry.rs`: `InitGuard` and `ReconcileDriverGuard`):
//!    - `GUARD_PENDING (0)`, `GUARD_ARMED (1)`, `GUARD_COMPLETED (2)`,
//!      `GUARD_DROPPED_EARLY (3)`.
//!    - Proves cleanup runs **exactly once** on every interleaving of spawn vs.
//!      abort/early-drop/panic, and **zero times** on every interleaving of spawn
//!      vs. normal disarm + drop.

use std::sync::PoisonError;

use loom::sync::Arc;
use loom::sync::Mutex;
use loom::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use loom::thread;

// ============================================================================
// Proof 1: Wait-Free PublishedClientState + required_context_epoch Guard
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ready,
    Reconciling,
    Fatal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Identity {
    Alice,
    Bob,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PublishedSlot {
    status: Status,
    context_epoch: u64,
    snapshot: Option<Identity>,
}

const SLOT_ALICE_E1: usize = 0;
const SLOT_CLEARED: usize = 1;
const SLOT_BOB_E2: usize = 2;
const SLOT_FATAL: usize = 3;

const fn slot_at(idx: usize) -> PublishedSlot {
    match idx {
        SLOT_ALICE_E1 => PublishedSlot {
            status: Status::Ready,
            context_epoch: 1,
            snapshot: Some(Identity::Alice),
        },
        SLOT_BOB_E2 => PublishedSlot {
            status: Status::Ready,
            context_epoch: 2,
            snapshot: Some(Identity::Bob),
        },
        SLOT_FATAL => PublishedSlot {
            status: Status::Fatal,
            context_epoch: 0,
            snapshot: None,
        },
        _ => PublishedSlot {
            status: Status::Reconciling,
            context_epoch: 0,
            snapshot: None,
        },
    }
}

struct LifecycleState {
    latest_target: Identity,
    target_epoch: u64,
}

struct PublishedCellModel {
    published_slot: AtomicUsize,
    required_context_epoch: AtomicU64,
    lifecycle: Mutex<LifecycleState>,
}

impl PublishedCellModel {
    fn new_alice_ready() -> Self {
        Self {
            published_slot: AtomicUsize::new(SLOT_ALICE_E1),
            required_context_epoch: AtomicU64::new(1),
            lifecycle: Mutex::new(LifecycleState {
                latest_target: Identity::Alice,
                target_epoch: 1,
            }),
        }
    }

    /// Reads the raw published slot directly (WITHOUT the wait-free reader
    /// epoch gate) so tests can assert stale writers never overwrite the cell.
    fn read_raw_published(&self) -> PublishedSlot {
        slot_at(self.published_slot.load(Ordering::Acquire))
    }

    /// Mirrors `FlagshipClientProvider::snapshot()` wait-free read order:
    ///   1. Load `published` (`Acquire`)
    ///   2. If `published.status == Fatal` -> `None`
    ///   3. Load `req = required_context_epoch.load(Acquire)`
    ///   4. If `published.context_epoch < req` -> `None`
    ///   5. Return `published.snapshot`
    fn read_wait_free(&self) -> (Status, u64, Option<Identity>) {
        let slot_idx = self.published_slot.load(Ordering::Acquire);
        let published = slot_at(slot_idx);
        if published.status == Status::Fatal {
            return (
                published.status,
                self.required_context_epoch.load(Ordering::Acquire),
                None,
            );
        }
        let req = self.required_context_epoch.load(Ordering::Acquire);
        if published.context_epoch < req {
            return (published.status, req, None);
        }
        (published.status, req, published.snapshot)
    }

    /// Mirrors `ClientProviderInner::record_target_and_clear_if_needed`:
    /// stores `required_context_epoch` (`Release`) strictly BEFORE swapping
    /// `published` (`Release`) to `(Reconciling, 0, None)`.
    fn identity_switch_clear(&self, next_target: Identity) -> u64 {
        let mut guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.latest_target = next_target;
        guard.target_epoch += 1;
        let new_epoch = guard.target_epoch;
        self.required_context_epoch
            .store(new_epoch, Ordering::Release);
        self.published_slot.store(SLOT_CLEARED, Ordering::Release);
        new_epoch
    }

    /// Mirrors `ClientProviderInner::try_publish_snapshot_if_current`.
    fn try_publish_if_current(&self, ctx: Identity, epoch: u64, slot_idx: usize) -> bool {
        let guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let cur = slot_at(self.published_slot.load(Ordering::Acquire));
        if cur.status == Status::Fatal {
            return false;
        }
        let req = self.required_context_epoch.load(Ordering::Acquire);
        if epoch < req || guard.latest_target != ctx {
            return false;
        }
        self.published_slot.store(slot_idx, Ordering::Release);
        true
    }

    /// Mirrors `ClientProviderInner::mark_fatal`: atomic swap to `(Fatal, 0, None)`.
    fn mark_fatal(&self) {
        let _guard = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.published_slot.store(SLOT_FATAL, Ordering::Release);
    }
}

#[test]
fn loom_published_state_and_required_context_epoch_blocks_cross_identity_reads() {
    // Sub-proof 1A: Alice(e1) -> identity clear to Bob(e2) -> publish Bob(e2)
    // concurrently with a wait-free reader.
    loom::model(|| {
        let cell = Arc::new(PublishedCellModel::new_alice_ready());
        let clear_completed = Arc::new(AtomicBool::new(false));

        let writer_cell = Arc::clone(&cell);
        let writer_done = Arc::clone(&clear_completed);
        let writer = thread::spawn(move || {
            let epoch = writer_cell.identity_switch_clear(Identity::Bob);
            assert_eq!(epoch, 2);
            writer_done.store(true, Ordering::Release);
            assert!(writer_cell.try_publish_if_current(Identity::Bob, 2, SLOT_BOB_E2));
        });

        let saw_clear_before_read = clear_completed.load(Ordering::Acquire);
        let (status, req, snap) = cell.read_wait_free();

        if req >= 2 || saw_clear_before_read {
            assert_ne!(
                snap,
                Some(Identity::Alice),
                "wait-free reader must NEVER return Alice once required_context_epoch >= 2 or clear completed"
            );
        }
        if status == Status::Fatal {
            assert_eq!(snap, None, "Fatal status must NEVER return a snapshot");
        }

        writer.join().expect("writer thread");
        let (final_status, final_req, final_snap) = cell.read_wait_free();
        assert_eq!(final_status, Status::Ready);
        assert_eq!(final_req, 2);
        assert_eq!(final_snap, Some(Identity::Bob));
    });

    // Sub-proof 1B: Alice(e1) -> identity clear to Bob(e2) -> mark_fatal()
    // concurrently with a wait-free reader.
    loom::model(|| {
        let cell = Arc::new(PublishedCellModel::new_alice_ready());
        let fatal_completed = Arc::new(AtomicBool::new(false));

        let writer_cell = Arc::clone(&cell);
        let writer_fatal = Arc::clone(&fatal_completed);
        let writer = thread::spawn(move || {
            let _ = writer_cell.identity_switch_clear(Identity::Bob);
            writer_cell.mark_fatal();
            writer_fatal.store(true, Ordering::Release);
        });

        let saw_fatal_before_read = fatal_completed.load(Ordering::Acquire);
        let (status, req, snap) = cell.read_wait_free();

        if req >= 2 {
            assert_ne!(snap, Some(Identity::Alice));
        }
        if status == Status::Fatal || saw_fatal_before_read {
            assert_eq!(
                snap, None,
                "wait-free reader must NEVER return a snapshot once Fatal"
            );
        }

        writer.join().expect("writer thread");
        let (final_status, _, final_snap) = cell.read_wait_free();
        assert_eq!(final_status, Status::Fatal);
        assert_eq!(final_snap, None);
    });

    // Sub-proof 1C: A -> B -> A interleaving where Alice(e1) has already been
    // superseded by B(e2) (`required_context_epoch == 2`), and then a stale
    // epoch-1 Alice writer races with B -> A (epoch 3) and a concurrent
    // wait-free reader. Even when `latest_target` returns to Alice,
    // `required_context_epoch >= 2 > 1` MUST reject the stale epoch-1 publish
    // and never overwrite the raw published slot.
    loom::model(|| {
        let cell = Arc::new(PublishedCellModel::new_alice_ready());
        let e_bob = cell.identity_switch_clear(Identity::Bob);
        assert_eq!(e_bob, 2);

        let switch_cell = Arc::clone(&cell);
        let switcher = thread::spawn(move || {
            let e_alice = switch_cell.identity_switch_clear(Identity::Alice);
            assert_eq!(e_alice, 3);
        });

        let stale_cell = Arc::clone(&cell);
        let stale_writer = thread::spawn(move || {
            // Stale epoch-1 Alice response attempting to publish after A -> B (and racing B -> A).
            let stale_published =
                stale_cell.try_publish_if_current(Identity::Alice, 1, SLOT_ALICE_E1);
            assert!(!stale_published, "stale epoch-1 writer must be rejected");
        });

        let (_status, req, snap) = cell.read_wait_free();
        assert!(req >= 2);
        assert_ne!(
            snap,
            Some(Identity::Alice),
            "stale epoch-1 Alice must never be readable once required_context_epoch >= 2"
        );

        switcher.join().expect("switcher thread");
        stale_writer.join().expect("stale writer thread");

        // Inspect the raw published slot directly (WITHOUT passing through the
        // wait-free reader epoch gate) to prove stale epoch-1 Alice never overwrote it.
        let raw_final = cell.read_raw_published();
        assert_ne!(
            raw_final.context_epoch, 1,
            "raw published slot must never be overwritten by stale epoch-1 Alice"
        );
        assert_eq!(raw_final.snapshot, None);

        let (_final_status, final_req, final_snap) = cell.read_wait_free();
        assert_eq!(final_req, 3);
        assert_eq!(
            final_snap, None,
            "stale epoch-1 Alice completion must never overwrite post-A->B->A cleared state"
        );
    });
}

// ============================================================================
// Proof 2: 4-State SeqCst CAS Guard Protocol (InitGuard & ReconcileDriverGuard)
// ============================================================================

const GUARD_PENDING: u8 = 0;
const GUARD_ARMED: u8 = 1;
const GUARD_COMPLETED: u8 = 2;
const GUARD_DROPPED_EARLY: u8 = 3;

struct GuardModel {
    state: AtomicU8,
    cleanup_count: AtomicUsize,
}

impl GuardModel {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(GUARD_PENDING),
            cleanup_count: AtomicUsize::new(0),
        }
    }

    fn run_cleanup(&self) {
        self.cleanup_count.fetch_add(1, Ordering::SeqCst);
    }

    /// Spawner side (`registry.rs` after `tracker.spawn` returns `Ok`).
    fn spawner_arm(&self) {
        if self.state.compare_exchange(
            GUARD_PENDING,
            GUARD_ARMED,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) == Err(GUARD_DROPPED_EARLY)
        {
            self.run_cleanup();
        }
    }

    /// Task side normal completion (`InitGuard::disarm` / `ReconcileDriverGuard::disarm`).
    ///
    /// Plain `store(GUARD_COMPLETED, Ordering::SeqCst)` is already C11-sound;
    /// `swap(GUARD_COMPLETED, Ordering::SeqCst)` preserves identical runtime
    /// semantics while working around Loom 0.7's `store` + `rmw` coherence
    /// approximation.
    fn task_disarm(&self) {
        let _ = self.state.swap(GUARD_COMPLETED, Ordering::SeqCst);
    }

    /// Task side `Drop` impl (`InitGuard::drop` / `ReconcileDriverGuard::drop`).
    fn task_drop(&self) {
        if self.state.compare_exchange(
            GUARD_PENDING,
            GUARD_DROPPED_EARLY,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) == Err(GUARD_ARMED)
        {
            self.run_cleanup();
        }
    }
}

#[test]
fn loom_init_and_reconcile_guard_cas_executes_cleanup_exactly_once_on_abort_and_zero_on_disarm() {
    // Case A (Abort / Early Drop / Panic): spawner arms while task drops without disarming.
    // Cleanup MUST execute exactly once (never 0, never 2) in 100% of interleavings.
    loom::model(|| {
        let guard = Arc::new(GuardModel::new());

        let task_guard = Arc::clone(&guard);
        let task = thread::spawn(move || {
            task_guard.task_drop();
        });

        guard.spawner_arm();
        task.join().expect("task thread");

        assert_eq!(
            guard.cleanup_count.load(Ordering::SeqCst),
            1,
            "aborted guard must execute cleanup exactly once"
        );
    });

    // Case B (Normal Completion / Disarm): spawner arms while task disarms then drops.
    // Cleanup MUST execute zero times in 100% of interleavings.
    loom::model(|| {
        let guard = Arc::new(GuardModel::new());

        let task_guard = Arc::clone(&guard);
        let task = thread::spawn(move || {
            task_guard.task_disarm();
            task_guard.task_drop();
        });

        guard.spawner_arm();
        task.join().expect("task thread");

        assert_eq!(
            guard.cleanup_count.load(Ordering::SeqCst),
            0,
            "disarmed guard must never execute abort cleanup"
        );
    });
}

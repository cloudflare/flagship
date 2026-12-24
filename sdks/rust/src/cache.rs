//! Pure clock-injected bounded LRU + TTL evaluation cache and lock-free snapshot store.
//!
//! Contains zero unsafe code, zero direct clock calls (`Instant::now`), and
//! zero panicking indexing operations.

use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;

struct Node<K, V> {
    key: Arc<K>,
    value: V,
    expires_at: Duration,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Pure, clock-injected bounded LRU + fixed-TTL cache.
///
/// - `capacity == 0` or `ttl == Duration::ZERO` disables caching (all inserts
///   are no-ops and lookups always miss).
/// - Reads update LRU recency in O(1) time without extending TTL expiration.
/// - Expiration boundary is strict: an entry is expired when `now >= expires_at`
///   and fresh when `now < expires_at`.
/// - Keys are stored once inside an [`Arc<K>`] shared between the index map and
///   linked-list node so large keys are never duplicated.
/// - Implemented over an index-based doubly-linked list (`Vec<Option<Node>>` +
///   `HashMap<Arc<K>, usize>`) with `#![forbid(unsafe_code)]` and zero indexing/panics.
pub struct EvaluationCache<K, V> {
    capacity: usize,
    ttl: Duration,
    index: HashMap<Arc<K>, usize>,
    nodes: Vec<Option<Node<K, V>>>,
    free_slots: Vec<usize>,
    /// Most recently used node index.
    head: Option<usize>,
    /// Least recently used node index.
    tail: Option<usize>,
    /// Lower bound on the earliest `expires_at` among stored entries.
    ///
    /// Maintained conservatively so `now < min_expires_at` guarantees zero
    /// entries are expired, allowing capacity eviction to skip the O(N) expiry
    /// scan and evict the LRU tail in O(1). Recomputed exactly on `prune_expired`.
    min_expires_at: Option<Duration>,
}

impl<K, V> fmt::Debug for EvaluationCache<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvaluationCache")
            .field("capacity", &self.capacity)
            .field("ttl", &self.ttl)
            .field("len", &self.index.len())
            .finish_non_exhaustive()
    }
}

impl<K, V> EvaluationCache<K, V>
where
    K: Eq + Hash,
{
    /// Creates a new [`EvaluationCache`] with the given `capacity` and fixed `ttl`.
    ///
    /// Passing `capacity == 0` or `ttl == Duration::ZERO` creates a disabled cache
    /// that never stores entries.
    #[must_use]
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity,
            ttl,
            index: HashMap::new(),
            nodes: Vec::new(),
            free_slots: Vec::new(),
            head: None,
            tail: None,
            min_expires_at: None,
        }
    }

    /// Returns the configured maximum number of entries.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the configured fixed time-to-live duration.
    #[must_use]
    pub const fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Returns the tracked lower bound on the earliest expiration timestamp
    /// among currently stored entries, or `None` when the cache is empty.
    #[must_use]
    pub const fn min_expires_at(&self) -> Option<Duration> {
        self.min_expires_at
    }

    /// Returns the number of entries currently stored (including not-yet-pruned expired entries).
    #[must_use]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// Returns `true` if no entries are currently stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Looks up `key` at caller-supplied monotonic timestamp `now`.
    ///
    /// If the entry exists and is expired (`now >= expires_at`), it is evicted
    /// immediately and `None` is returned. If live, its LRU position is moved to
    /// most-recently-used without extending its TTL.
    pub fn get(&mut self, key: &K, now: Duration) -> Option<&V> {
        let idx = *self.index.get(key)?;
        let expired = self
            .nodes
            .get(idx)
            .and_then(Option::as_ref)
            .is_none_or(|node| now >= node.expires_at);

        if expired {
            let _ = self.remove_at(idx);
            return None;
        }

        self.move_to_head(idx);
        self.nodes
            .get(idx)
            .and_then(Option::as_ref)
            .map(|node| &node.value)
    }

    /// Inserts or updates `(key, value)` with expiration `now.saturating_add(ttl)`.
    ///
    /// If the cache is at capacity, expired entries are reclaimed first (checking
    /// the LRU tail in O(1) and pruning any other expired entries before evicting
    /// a live LRU entry). Does nothing when `capacity == 0` or `ttl == Duration::ZERO`.
    pub fn insert(&mut self, key: K, value: V, now: Duration) {
        if self.capacity == 0 || self.ttl.is_zero() {
            return;
        }

        let expires_at = now.saturating_add(self.ttl);

        if let Some(&existing_idx) = self.index.get(&key) {
            if let Some(Some(node)) = self.nodes.get_mut(existing_idx) {
                node.value = value;
                node.expires_at = expires_at;
            }
            if self.index.len() == 1 {
                self.min_expires_at = Some(expires_at);
            } else {
                self.update_min_expires_at(expires_at);
            }
            self.move_to_head(existing_idx);
            return;
        }

        if self.index.len() >= self.capacity {
            // Fast path: if the LRU tail is already expired, reclaim it in O(1).
            if let Some(tail_idx) = self.tail
                && self
                    .nodes
                    .get(tail_idx)
                    .and_then(Option::as_ref)
                    .is_some_and(|node| now >= node.expires_at)
            {
                let _ = self.remove_at(tail_idx);
            }
            // Only run the O(N) expiry scan if at least one entry may be expired;
            // otherwise skip straight to O(1) LRU tail eviction.
            if self.index.len() >= self.capacity
                && self.min_expires_at.is_some_and(|min| now >= min)
            {
                let _ = self.prune_expired(now);
            }
            while self.index.len() >= self.capacity {
                let Some(lru_idx) = self.tail else {
                    break;
                };
                let _ = self.remove_at(lru_idx);
            }
        }

        let shared_key = Arc::new(key);
        let node = Node {
            key: Arc::clone(&shared_key),
            value,
            expires_at,
            prev: None,
            next: None,
        };

        let slot = if let Some(reused) = self.free_slots.pop() {
            if let Some(entry) = self.nodes.get_mut(reused) {
                *entry = Some(node);
            }
            reused
        } else {
            let idx = self.nodes.len();
            self.nodes.push(Some(node));
            idx
        };

        self.index.insert(shared_key, slot);
        self.attach_head(slot);
        self.update_min_expires_at(expires_at);
    }

    /// Removes `key` from the cache, returning its value if present.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        let idx = *self.index.get(key)?;
        self.remove_at(idx)
    }

    /// Removes all entries from the cache and resets internal storage.
    pub fn clear(&mut self) {
        self.index.clear();
        self.nodes.clear();
        self.free_slots.clear();
        self.head = None;
        self.tail = None;
        self.min_expires_at = None;
    }

    /// Eagerly removes all entries expired at `now` (`now >= expires_at`),
    /// returning the number of evicted entries.
    pub fn prune_expired(&mut self, now: Duration) -> usize {
        if self.min_expires_at.is_none_or(|min| now < min) {
            return 0;
        }

        let mut removed = 0;
        let mut next_min: Option<Duration> = None;
        let mut cursor = self.head;

        while let Some(idx) = cursor {
            let (next_idx, expires_at) = match self.nodes.get(idx).and_then(Option::as_ref) {
                Some(node) => (node.next, Some(node.expires_at)),
                None => (None, None),
            };
            if let Some(exp) = expires_at {
                if now >= exp {
                    if self.remove_at(idx).is_some() {
                        removed += 1;
                    }
                } else {
                    next_min = Some(match next_min {
                        Some(current) => current.min(exp),
                        None => exp,
                    });
                }
            }
            cursor = next_idx;
        }

        self.min_expires_at = next_min;
        removed
    }

    fn update_min_expires_at(&mut self, expires_at: Duration) {
        self.min_expires_at = Some(match self.min_expires_at {
            Some(current) => current.min(expires_at),
            None => expires_at,
        });
    }

    fn attach_head(&mut self, idx: usize) {
        let old_head = self.head;

        if let Some(Some(node)) = self.nodes.get_mut(idx) {
            node.prev = None;
            node.next = old_head;
        }

        if let Some(head_idx) = old_head {
            if let Some(Some(head_node)) = self.nodes.get_mut(head_idx) {
                head_node.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }

        self.head = Some(idx);
    }

    fn detach(&mut self, idx: usize) {
        let (prev, next) = match self.nodes.get(idx).and_then(Option::as_ref) {
            Some(node) => (node.prev, node.next),
            None => return,
        };

        if let Some(prev_idx) = prev {
            if let Some(Some(prev_node)) = self.nodes.get_mut(prev_idx) {
                prev_node.next = next;
            }
        } else {
            self.head = next;
        }

        if let Some(next_idx) = next {
            if let Some(Some(next_node)) = self.nodes.get_mut(next_idx) {
                next_node.prev = prev;
            }
        } else {
            self.tail = prev;
        }

        if let Some(Some(node)) = self.nodes.get_mut(idx) {
            node.prev = None;
            node.next = None;
        }
    }

    fn move_to_head(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.detach(idx);
        self.attach_head(idx);
    }

    fn remove_at(&mut self, idx: usize) -> Option<V> {
        self.detach(idx);
        let slot = self.nodes.get_mut(idx)?;
        let node = slot.take()?;
        self.index.remove(&node.key);
        self.free_slots.push(idx);
        if self.index.is_empty() {
            self.min_expires_at = None;
        }
        Some(node.value)
    }
}

/// Lock-free configuration snapshot cell backed by [`ArcSwapOption`].
///
/// Enables wait-free concurrent reads of immutable snapshots (such as
/// [`crate::eval::ValidatedSnapshot`]) while background polling or SSE tasks
/// swap in newly compiled snapshots atomically.
pub struct SnapshotStore<T> {
    inner: ArcSwapOption<T>,
}

impl<T> Default for SnapshotStore<T> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T> fmt::Debug for SnapshotStore<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SnapshotStore")
            .field("loaded", &self.load().is_some())
            .finish()
    }
}

impl<T> SnapshotStore<T> {
    /// Creates an empty [`SnapshotStore`] holding no snapshot.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            inner: ArcSwapOption::empty(),
        }
    }

    /// Creates a [`SnapshotStore`] pre-populated with `snapshot`.
    #[must_use]
    pub fn new(snapshot: Arc<T>) -> Self {
        Self {
            inner: ArcSwapOption::from(Some(snapshot)),
        }
    }

    /// Loads the current snapshot atomically without acquiring locks.
    #[must_use]
    pub fn load(&self) -> Option<Arc<T>> {
        self.inner.load_full()
    }

    /// Atomically replaces the stored snapshot with `snapshot`.
    pub fn store(&self, snapshot: Arc<T>) {
        self.inner.store(Some(snapshot));
    }

    /// Atomically clears the stored snapshot.
    pub fn clear(&self) {
        self.inner.store(None);
    }
}

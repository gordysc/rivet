//! Generic bounded LRU image cache that keeps running requests apart from settled entries.
//!
//! Shared by [`crate::link_previews::PreviewImageCache`] and [`crate::emoji_images::EmojiImages`]
//! so both obey the same memory, count, and concurrency invariants:
//! - Running downloads live in `in_flight` and are never dropped to make room for settled pictures.
//! - Settled entries evict least recently used items first whenever entry count or byte budget is
//!   exceeded, preferring non-zero-byte entries when trimming memory.
//! - A monotonic `version` counter bumps on every state change so virtualized views redraw.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;

/// One settled entry in [`BoundedImageCache`], tracked with its byte size and LRU timestamp.
#[derive(Clone, Debug)]
struct CacheEntry<V> {
    /// Settled payload (for example a ready bitmap or a failed marker).
    value: V,
    /// Decoded memory footprint in bytes (`0` for failed markers).
    bytes: usize,
    /// Monotonic access stamp for least-recently-used eviction.
    touched: u64,
}

/// Bounded in-memory cache of decoded pictures keyed by `K`, storing settled payloads `V` apart
/// from active `in_flight` fetches.
#[derive(Debug)]
pub struct BoundedImageCache<K, V> {
    /// Settled ready or failed entries.
    entries: HashMap<K, CacheEntry<V>>,
    /// Keys currently downloading or decoding off the UI thread.
    in_flight: HashSet<K>,
    /// Sum of `bytes` across all settled entries.
    total_bytes: usize,
    /// Monotonic counter incremented on every insert or touch for LRU ordering.
    clock: u64,
    /// Monotonic version counter bumped on every visible state transition.
    version: u64,
    /// Maximum number of settled entries kept in memory.
    max_entries: usize,
    /// Maximum total decoded bytes kept in memory across settled entries.
    max_bytes: usize,
    /// Maximum concurrent downloads allowed in [`Self::in_flight`].
    max_in_flight: usize,
}

impl<K, V> BoundedImageCache<K, V>
where
    K: Eq + Hash + Clone,
{
    /// Creates an empty cache with fixed `max_entries`, `max_bytes`, and `max_in_flight` limits.
    #[must_use]
    pub fn new(max_entries: usize, max_bytes: usize, max_in_flight: usize) -> Self {
        Self {
            entries: HashMap::new(),
            in_flight: HashSet::new(),
            total_bytes: 0,
            clock: 0,
            version: 0,
            max_entries,
            max_bytes,
            max_in_flight,
        }
    }

    /// Monotonic version counter bumped whenever entries or in-flight state change.
    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Advances the redraw version counter for auxiliary state changes owned by a wrapper.
    pub fn bump(&mut self) {
        self.version = self.version.wrapping_add(1);
    }

    /// Number of settled entries currently stored in the cache.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache currently holds no settled entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of fetches currently running.
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// How many additional concurrent fetches may start right now.
    #[must_use]
    pub fn remaining_slots(&self) -> usize {
        self.max_in_flight.saturating_sub(self.in_flight.len())
    }

    /// Total decoded byte footprint across all settled entries.
    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Whether a fetch for `key` is currently running.
    #[must_use]
    pub fn is_in_flight<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.in_flight.contains(key)
    }

    /// Returns the settled payload for `key`, if cached.
    #[must_use]
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.entries.get(key).map(|entry| &entry.value)
    }

    /// Returns the recorded decoded byte footprint of `key` (`0` if uncached or failed).
    #[must_use]
    pub fn entry_bytes<Q>(&self, key: &Q) -> usize
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.entries.get(key).map_or(0, |entry| entry.bytes)
    }

    /// Refreshes the LRU recency stamp of an already-cached `key` so active on-screen entries
    /// stay hot ahead of older off-screen images.
    pub fn touch<Q>(&mut self, key: &Q)
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        if self.entries.contains_key(key) {
            let stamp = self.next_stamp();
            if let Some(entry) = self.entries.get_mut(key) {
                entry.touched = stamp;
            }
        }
    }

    /// Reserves an in-flight slot for `key` when concurrency allows and `key` is neither already
    /// running nor already settled.
    ///
    /// Returns `true` when the caller should start a fetch.
    pub fn begin_load(&mut self, key: K) -> bool {
        if self.in_flight.len() >= self.max_in_flight {
            return false;
        }
        if self.in_flight.contains(&key) || self.entries.contains_key(&key) {
            return false;
        }
        self.in_flight.insert(key);
        self.bump();
        true
    }

    /// Removes `key` from in-flight tracking without inserting a settled entry.
    pub fn cancel_in_flight<Q>(&mut self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.in_flight.remove(key)
    }

    /// Clears any in-flight slot for `key`, stores `value` with `bytes`, evicts oldest settled
    /// entries over budget (never touching `in_flight`), and bumps [`Self::version`].
    pub fn insert(&mut self, key: K, value: V, bytes: usize) {
        self.in_flight.remove(&key);
        self.remove_existing(&key);
        let stamp = self.next_stamp();
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(key.clone(), CacheEntry { value, bytes, touched: stamp });
        self.evict_if_needed(Some(&key));
        self.bump();
    }

    /// Removes `key` from both settled entries and `in_flight`, adjusting byte totals and bumping
    /// [`Self::version`] when a settled entry was removed.
    pub fn remove<Q>(&mut self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let was_flight = self.in_flight.remove(key);
        let was_entry = self.remove_existing(key);
        if was_entry {
            self.bump();
        }
        was_flight || was_entry
    }

    /// Keeps only keys for which `keep` returns `true` in both settled entries and `in_flight`.
    pub fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        let mut removed_any = false;
        self.entries.retain(|key, entry| {
            if keep(key) {
                true
            } else {
                self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
                removed_any = true;
                false
            }
        });
        self.in_flight.retain(|key| keep(key));
        if removed_any {
            self.bump();
        }
    }

    /// Removes any existing settled entry for `key` and subtracts its byte footprint.
    fn remove_existing<Q>(&mut self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        if let Some(prev) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
            true
        } else {
            false
        }
    }

    /// Evicts least-recently-used settled entries (never evicting `keep` or anything in
    /// `in_flight`) until both entry count and byte budget are within limits.
    fn evict_if_needed(&mut self, keep: Option<&K>) {
        while self.entries.len() > self.max_entries || self.total_bytes > self.max_bytes {
            let need_bytes = self.total_bytes > self.max_bytes;
            let victim = self
                .entries
                .iter()
                .filter(|(key, entry)| keep.is_none_or(|k| k != *key) && (!need_bytes || entry.bytes > 0))
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(key, _)| key.clone())
                .or_else(|| {
                    self.entries
                        .iter()
                        .filter(|(key, _)| keep.is_none_or(|k| k != *key))
                        .min_by_key(|(_, entry)| entry.touched)
                        .map(|(key, _)| key.clone())
                });
            let Some(victim) = victim else { break };
            self.remove_existing(&victim);
        }
    }

    /// Advances and returns the next LRU access stamp.
    fn next_stamp(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }
}

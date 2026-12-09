/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Latest-wins dedup queue.
//!
//! Generic queue keyed by `K` that replaces the value when the same key
//! is pushed again. A bounded queue evicts the oldest distinct key when a new
//! key arrives at capacity. Used by health report sinks (keyed by machine/rack
//! + report source) and OtlpSink (keyed by event type identity string).
//!
//! A sharded queue spreads its keys over independently locked shards, so
//! producers on different threads seldom wait for each other. Entries leave in
//! insertion order within a shard, taken from the shards in turn, and a full
//! queue evicts the oldest key of the shard that receives the new key.

use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hash, RandomState};
use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Notify;

struct QueueState<K: Eq + Hash, V> {
    values: HashMap<K, V>,
    ready: VecDeque<K>,
}

impl<K: Eq + Hash, V> QueueState<K, V> {
    fn take_oldest(&mut self) -> Option<(K, V)> {
        while let Some(key) = self.ready.pop_front() {
            if let Some(value) = self.values.remove(&key) {
                return Some((key, value));
            }
        }
        None
    }
}

/// One independently locked part of the queue, aligned so that two shards
/// never share a cache line.
#[repr(align(128))]
struct Shard<K: Eq + Hash, V> {
    state: Mutex<QueueState<K, V>>,
    len: AtomicUsize,
}

impl<K: Eq + Hash, V> Shard<K, V> {
    fn new() -> Self {
        Self {
            state: Mutex::new(QueueState {
                values: HashMap::new(),
                ready: VecDeque::new(),
            }),
            len: AtomicUsize::new(0),
        }
    }

    fn pop(&self) -> Option<(K, V)> {
        // An empty shard is passed over without locking it. A save that this
        // misses notifies the consumer after it has stored the new length.
        if self.len.load(Ordering::Acquire) == 0 {
            return None;
        }

        let mut state = self.state.lock().expect("dedup queue mutex poisoned");
        let oldest = state.take_oldest();
        self.len.store(state.values.len(), Ordering::Release);
        oldest
    }
}

/// Result of saving a value by its deduplication key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SaveOutcome {
    /// A new key was added without evicting another entry.
    Inserted,

    /// The value for an existing key was replaced in its current queue position.
    Replaced,

    /// A new key was added after evicting the oldest distinct key.
    DroppedOldest,
}

pub(crate) struct DedupQueue<K: Eq + Hash + Clone, V> {
    shards: Box<[Shard<K, V>]>,
    capacity: Option<NonZeroUsize>,
    /// The number of keys in all shards, counting each from the moment a save
    /// claims room for it.
    len: AtomicUsize,
    /// Assigns each key to its shard.
    hasher: RandomState,
    /// The shard the next `pop` tries first.
    next_shard: AtomicUsize,
    notify: Notify,
}

impl<K: Eq + Hash + Clone, V> DedupQueue<K, V> {
    pub(super) fn new() -> Self {
        Self::with_shards(1, None)
    }

    /// Creates a queue limited to `capacity` distinct keys.
    pub(super) fn bounded(capacity: NonZeroUsize) -> Self {
        Self::with_shards(1, Some(capacity))
    }

    /// Creates a queue limited to `capacity` distinct keys and split into
    /// `shards` shards.
    pub(super) fn sharded(capacity: NonZeroUsize, shards: NonZeroUsize) -> Self {
        Self::with_shards(shards.get(), Some(capacity))
    }

    fn with_shards(shards: usize, capacity: Option<NonZeroUsize>) -> Self {
        Self {
            shards: (0..shards).map(|_| Shard::new()).collect(),
            capacity,
            len: AtomicUsize::new(0),
            hasher: RandomState::new(),
            next_shard: AtomicUsize::new(0),
            notify: Notify::new(),
        }
    }

    fn shard(&self, key: &K) -> &Shard<K, V> {
        match &*self.shards {
            [only] => only,
            shards => &shards[(self.hasher.hash_one(key) % shards.len() as u64) as usize],
        }
    }

    /// Claims room for one more key, unless a bounded queue is full.
    fn claim_room(&self) -> bool {
        let Some(capacity) = self.capacity else {
            self.len.fetch_add(1, Ordering::AcqRel);
            return true;
        };

        self.len
            .try_update(Ordering::AcqRel, Ordering::Acquire, |len| {
                (len < capacity.get()).then_some(len + 1)
            })
            .is_ok()
    }

    /// Saves the latest value for `key` and wakes a waiting consumer.
    ///
    /// Replacing an existing key preserves its queue position. When a bounded
    /// queue is full, inserting a new key evicts the oldest distinct key of
    /// the new key's shard, or of another shard when that one is empty.
    pub(super) fn save_latest(&self, key: K, value: V) -> SaveOutcome {
        let shard = self.shard(&key);
        // The entry evicted to make room; its room passes to this key.
        // Whatever this save displaces is freed after the shard is unlocked.
        let mut evicted = None;

        let replaced = loop {
            {
                let mut state = shard.state.lock().expect("dedup queue mutex poisoned");
                if let Some(current) = state.values.get_mut(&key) {
                    break Some(std::mem::replace(current, value));
                }

                if evicted.is_none() && !self.claim_room() {
                    evicted = state.take_oldest();
                    if evicted.is_none() {
                        // Only another shard has a key to evict.
                        drop(state);
                        evicted = self
                            .shards
                            .iter()
                            .filter(|other| !std::ptr::eq(*other, shard))
                            .find_map(Shard::pop);
                        continue;
                    }
                }

                state.values.insert(key.clone(), value);
                state.ready.push_back(key);
                shard.len.store(state.values.len(), Ordering::Release);
                break None;
            }
        };

        if replaced.is_some() && evicted.is_some() {
            // Another save added this key while room was being made for it.
            self.len.fetch_sub(1, Ordering::AcqRel);
        }

        self.notify.notify_one();
        if evicted.is_some() {
            SaveOutcome::DroppedOldest
        } else if replaced.is_some() {
            SaveOutcome::Replaced
        } else {
            SaveOutcome::Inserted
        }
    }

    pub(super) async fn next(&self) -> (K, V) {
        loop {
            if let Some(pair) = self.pop() {
                return pair;
            }
            self.notify.notified().await;
        }
    }

    pub(crate) fn pop(&self) -> Option<(K, V)> {
        let first = self.next_shard.load(Ordering::Relaxed);

        for offset in 0..self.shards.len() {
            let index = (first + offset) % self.shards.len();
            if let Some(pair) = self.shards[index].pop() {
                self.len.fetch_sub(1, Ordering::AcqRel);
                // Each shard is taken from in turn, so none waits behind a
                // busy one.
                self.next_shard.store(index + 1, Ordering::Relaxed);

                return Some(pair);
            }
        }
        None
    }

    pub(crate) async fn notified(&self) {
        self.notify.notified().await;
    }

    /// Returns a lock-free snapshot of the number of queued entries.
    pub(super) fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn deduplicates_by_key() {
        let queue = DedupQueue::<String, i32>::new();

        queue.save_latest("a".into(), 1);
        queue.save_latest("a".into(), 2);
        queue.save_latest("b".into(), 3);

        assert_eq!(queue.len(), 2);

        let mut count = 0;
        while queue.pop().is_some() {
            count += 1;
        }

        assert_eq!(count, 2);
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn different_keys_are_separate() {
        let queue = DedupQueue::<String, i32>::new();

        queue.save_latest("a".into(), 1);
        queue.save_latest("b".into(), 2);

        let mut count = 0;
        while queue.pop().is_some() {
            count += 1;
        }
        assert_eq!(count, 2);
    }

    #[test]
    fn preserves_fifo_order() {
        let queue = DedupQueue::<String, i32>::new();

        queue.save_latest("first".into(), 1);
        queue.save_latest("second".into(), 2);

        assert_eq!(queue.pop().unwrap().0, "first");
        assert_eq!(queue.pop().unwrap().0, "second");
        assert!(queue.pop().is_none());
    }

    #[test]
    fn update_replaces_value_but_keeps_position() {
        let queue = DedupQueue::<String, i32>::new();

        queue.save_latest("a".into(), 1);
        queue.save_latest("b".into(), 2);
        queue.save_latest("a".into(), 99);

        let (key_a, val_a) = queue.pop().unwrap();
        assert_eq!(key_a, "a");
        assert_eq!(val_a, 99);
        assert_eq!(queue.pop().unwrap().0, "b");
    }

    #[test]
    fn bounded_queue_drops_oldest_distinct_key_and_tracks_depth() {
        let queue = DedupQueue::<String, i32>::bounded(NonZeroUsize::new(2).unwrap());

        assert_eq!(queue.save_latest("a".into(), 1), SaveOutcome::Inserted);
        assert_eq!(queue.save_latest("b".into(), 2), SaveOutcome::Inserted);
        assert_eq!(queue.save_latest("c".into(), 3), SaveOutcome::DroppedOldest);

        assert_eq!(queue.len(), 2);
        assert_eq!(queue.pop(), Some(("b".to_string(), 2)));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.pop(), Some(("c".to_string(), 3)));
        assert_eq!(queue.len(), 0);
    }

    fn sharded<V>(capacity: usize, shards: usize) -> DedupQueue<usize, V> {
        DedupQueue::sharded(
            NonZeroUsize::new(capacity).unwrap(),
            NonZeroUsize::new(shards).unwrap(),
        )
    }

    #[test]
    fn sharded_queue_evicts_only_once_the_whole_queue_is_full_and_keeps_latest_values() {
        const CAPACITY: usize = 256;
        let queue = sharded(CAPACITY, 4);

        for key in 0..3 * CAPACITY {
            let expected = if key < CAPACITY {
                SaveOutcome::Inserted
            } else {
                SaveOutcome::DroppedOldest
            };
            assert_eq!(queue.save_latest(key, 0), expected, "key {key}");
            assert_eq!(queue.save_latest(key, key), SaveOutcome::Replaced);
        }

        assert_eq!(queue.len(), CAPACITY);

        let popped: HashMap<_, _> = std::iter::from_fn(|| queue.pop()).collect();
        assert_eq!(popped.len(), CAPACITY);
        assert!(popped.iter().all(|(key, value)| key == value));
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn full_sharded_queue_evicts_from_another_shard_when_the_new_keys_shard_is_empty() {
        const CAPACITY: usize = 16;
        let queue = sharded(CAPACITY, 2);
        let in_first_shard = |key: &usize| std::ptr::eq(queue.shard(key), &queue.shards[0]);

        // Every queued key is in the first shard.
        let queued: Vec<_> = (0..).filter(in_first_shard).take(CAPACITY).collect();
        for key in &queued {
            assert_eq!(queue.save_latest(*key, ()), SaveOutcome::Inserted);
        }

        let newcomer = (0..).find(|key| !in_first_shard(key)).unwrap();
        assert_eq!(queue.save_latest(newcomer, ()), SaveOutcome::DroppedOldest);

        assert_eq!(queue.len(), CAPACITY);
        let popped: HashSet<_> = std::iter::from_fn(|| queue.pop())
            .map(|(key, ())| key)
            .collect();
        let expected: HashSet<_> = queued[1..].iter().copied().chain([newcomer]).collect();
        assert_eq!(popped, expected);
    }

    #[test]
    fn full_sharded_queue_stays_at_capacity_while_several_threads_save_new_keys() {
        const PRODUCERS: usize = 4;
        const KEYS_PER_PRODUCER: usize = 3_000;
        const CAPACITY: usize = 4_000;
        let queue = sharded(CAPACITY, 4);

        let dropped: usize = std::thread::scope(|scope| {
            let producers: Vec<_> = (0..PRODUCERS)
                .map(|producer| {
                    let queue = &queue;
                    scope.spawn(move || {
                        (0..KEYS_PER_PRODUCER)
                            .map(|key| queue.save_latest(producer * KEYS_PER_PRODUCER + key, ()))
                            .filter(|outcome| *outcome == SaveOutcome::DroppedOldest)
                            .count()
                    })
                })
                .collect();
            producers
                .into_iter()
                .map(|producer| producer.join().unwrap())
                .sum()
        });

        assert_eq!(dropped, PRODUCERS * KEYS_PER_PRODUCER - CAPACITY);
        assert_eq!(queue.len(), CAPACITY);
        assert_eq!(std::iter::from_fn(|| queue.pop()).count(), CAPACITY);
        assert_eq!(queue.len(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn consumer_receives_each_key_once_while_other_threads_save_to_a_sharded_queue() {
        const PRODUCERS: usize = 4;
        const KEYS_PER_PRODUCER: usize = 5_000;
        let keys = PRODUCERS * KEYS_PER_PRODUCER;

        let queue = Arc::new(sharded(keys, 16));

        let producers: Vec<_> = (0..PRODUCERS)
            .map(|producer| {
                let queue = Arc::clone(&queue);
                std::thread::spawn(move || {
                    for key in 0..KEYS_PER_PRODUCER {
                        queue.save_latest(producer * KEYS_PER_PRODUCER + key, ());
                    }
                })
            })
            .collect();

        let mut received = HashSet::new();
        while received.len() < keys {
            let (key, ()) = tokio::time::timeout(Duration::from_secs(30), queue.next())
                .await
                .expect("a saved key reaches the waiting consumer");
            assert!(received.insert(key), "key {key} was received twice");
        }

        for producer in producers {
            producer.join().unwrap();
        }
        assert_eq!(queue.pop(), None);
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn bounded_queue_replacement_does_not_evict() {
        let queue = DedupQueue::<String, i32>::bounded(NonZeroUsize::new(2).unwrap());

        queue.save_latest("a".into(), 1);
        queue.save_latest("b".into(), 2);

        assert_eq!(queue.save_latest("a".into(), 3), SaveOutcome::Replaced);
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.pop(), Some(("a".to_string(), 3)));
        assert_eq!(queue.pop(), Some(("b".to_string(), 2)));
    }
}

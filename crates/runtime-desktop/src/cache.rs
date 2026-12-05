//! Bounded insertion-order caches for desktop render workers. Hits remain
//! read-only so render threads can share a read lock.

use std::{
   collections::{
      HashMap,
      HashSet,
      VecDeque,
   },
   hash::Hash,
   sync::mpsc,
};

pub struct BoundedCache<V, K = u64> {
   entries: HashMap<K, (u64, V)>,
   order:   VecDeque<K>,
   limit:   usize,
   next:    u64,
}

impl<V, K: Copy + Eq + Hash> BoundedCache<V, K> {
   pub fn new(limit: usize) -> Self {
      Self {
         entries: HashMap::new(),
         order:   VecDeque::new(),
         limit:   limit.max(1),
         next:    0,
      }
   }

   pub fn get(&self, key: K) -> Option<&V> {
      self.entries.get(&key).map(|(_, value)| value)
   }

   pub fn contains_key(&self, key: K) -> bool {
      self.entries.contains_key(&key)
   }

   pub fn keys(&self) -> impl Iterator<Item = K> + '_ {
      self.order.iter().copied()
   }

   /// A worker may only publish a result if the entry it started from still
   /// exists and has not been replaced. Clearing does not reset revisions.
   pub fn revision(&self, key: K) -> Option<u64> {
      self.entries.get(&key).map(|(revision, _)| *revision)
   }

   pub fn insert(&mut self, key: K, value: V) -> Option<V> {
      self.next = self.next.wrapping_add(1);
      let revision = self.next;
      if let Some(entry) = self.entries.get_mut(&key) {
         return Some(std::mem::replace(entry, (revision, value)).1);
      }
      if self.entries.len() >= self.limit
         && let Some(oldest) = self.order.pop_front()
      {
         self.entries.remove(&oldest);
      }
      self.order.push_back(key);
      self.entries.insert(key, (revision, value));
      None
   }

   /// Publish a result without changing the render's revision.
   pub fn replace_at(&mut self, key: K, revision: u64, value: V) -> Option<V> {
      let (current, old) = self.entries.get_mut(&key)?;
      if *current != revision {
         return None;
      }
      Some(std::mem::replace(old, value))
   }

   pub fn remove(&mut self, key: K) {
      if self.entries.remove(&key).is_some() {
         self.order.retain(|entry| *entry != key);
      }
   }

   pub fn clear(&mut self) {
      self.entries.clear();
      self.order.clear();
   }
}

/// Bound each drain so a busy producer cannot indefinitely delay rendering.
pub fn batch<K: Copy + Eq + Hash>(first: K, rx: &mpsc::Receiver<K>) -> Vec<K> {
   const MAX_BATCH: usize = 256;
   let mut batch = vec![first];
   let mut seen = HashSet::from([first]);
   for _ in 1..MAX_BATCH {
      let Ok(id) = rx.try_recv() else { break };
      if seen.insert(id) {
         batch.push(id);
      }
   }
   batch
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn evicts_only_oldest_and_replacements_do_not_grow() {
      let mut cache = BoundedCache::new(3);
      for id in 1..=3 {
         cache.insert(id, id);
      }
      assert_eq!(cache.insert(2, 20), Some(2));
      cache.insert(4, 4);
      assert_eq!(cache.get(1), None);
      cache.remove(3);
      cache.insert(5, 5);
      cache.insert(6, 6);
      assert_eq!(cache.get(2), None);
      assert_eq!(cache.order.len(), 3);
   }

   #[test]
   fn replacement_eviction_and_clear_invalidate_revisions() {
      let mut cache = BoundedCache::new(1);
      cache.insert(1, 10);
      let first = cache.revision(1).unwrap();
      assert_eq!(cache.replace_at(1, first, 15), Some(10));
      cache.insert(1, 11);
      assert_eq!(cache.replace_at(1, first, 99), None);
      cache.insert(2, 20);
      assert_eq!(cache.revision(1), None);
      cache.clear();
      cache.insert(1, 12);
      assert_ne!(cache.revision(1), Some(first));
   }
}

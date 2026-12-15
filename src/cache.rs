use std::borrow::Borrow;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

struct LruSlot<V> {
    value: V,
    weight: usize,
    tick: u64,
}

/// Caché LRU genérica con soporte para límite por cantidad de entradas,
/// límite por peso en bytes (o ambos), y compactación lineal O(N) sin ordenaciones.
pub struct LruCache<K, V> {
    map: HashMap<K, LruSlot<V>>,
    order: VecDeque<(K, u64)>,
    tick: u64,
    total_weight: usize,
    max_entries: usize,
    max_weight: usize,
    max_item_weight: usize,
}

impl<K: Eq + Hash + Clone, V> LruCache<K, V> {
    pub fn with_capacity(max_entries: usize) -> Self {
        Self::with_limits(max_entries, usize::MAX, usize::MAX)
    }

    pub fn with_weight_limit(max_weight: usize, max_item_weight: usize) -> Self {
        Self::with_limits(usize::MAX, max_weight, max_item_weight)
    }

    pub fn with_limits(max_entries: usize, max_weight: usize, max_item_weight: usize) -> Self {
        let cap = if max_entries == usize::MAX {
            512
        } else {
            max_entries.min(4096)
        };
        Self {
            map: HashMap::with_capacity(cap),
            order: VecDeque::with_capacity(cap.saturating_mul(2).min(8192)),
            tick: 0,
            total_weight: 0,
            max_entries,
            max_weight,
            max_item_weight,
        }
    }

    #[inline]
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.map.contains_key(key)
    }

    #[inline]
    pub fn peek<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.map.get(key).map(|slot| &slot.value)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.map.iter().map(|(k, slot)| (k, &slot.value))
    }

    #[inline]
    fn compact_if_needed(&mut self) {
        let threshold = self.map.len().saturating_mul(4).max(256);
        if self.order.len() > threshold {
            let map = &self.map;
            self.order
                .retain(|(k, stamp)| map.get(k).is_some_and(|slot| slot.tick == *stamp));
        }
    }

    #[inline]
    pub fn get_and_touch<Q, R>(&mut self, key: &Q, f: impl FnOnce(&V) -> R) -> Option<R>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let (already_mru, res) = {
            let slot = self.map.get(key)?;
            (slot.tick == self.tick, f(&slot.value))
        };
        if !already_mru
            && let Some((k_ref, _)) = self.map.get_key_value(key)
        {
            let owned_key = k_ref.clone();
            if let Some(slot) = self.map.get_mut(key) {
                self.tick = self.tick.wrapping_add(1);
                slot.tick = self.tick;
                self.order.push_back((owned_key, self.tick));
            }
            self.compact_if_needed();
        }
        Some(res)
    }

    #[inline]
    pub fn get_cloned<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
        V: Clone,
    {
        self.get_and_touch(key, Clone::clone)
    }

    pub fn insert(&mut self, key: K, value: V) {
        self.insert_weighted(key, value, 1);
    }

    pub fn insert_weighted(&mut self, key: K, value: V, weight: usize) {
        if weight == 0 || weight > self.max_item_weight || weight > self.max_weight {
            if let Some(removed) = self.map.remove(&key) {
                self.total_weight = self.total_weight.saturating_sub(removed.weight);
            }
            return;
        }

        self.tick = self.tick.wrapping_add(1);
        let stamp = self.tick;

        if let Some(slot) = self.map.get_mut(&key) {
            self.total_weight = self
                .total_weight
                .saturating_sub(slot.weight)
                .saturating_add(weight);
            slot.value = value;
            slot.weight = weight;
            slot.tick = stamp;
            self.order.push_back((key, stamp));
            self.evict_excess(0);
            self.compact_if_needed();
            return;
        }

        self.evict_excess(weight);
        self.total_weight = self.total_weight.saturating_add(weight);
        self.order.push_back((key.clone(), stamp));
        self.map.insert(
            key,
            LruSlot {
                value,
                weight,
                tick: stamp,
            },
        );
        self.compact_if_needed();
    }

    fn evict_excess(&mut self, incoming_weight: usize) {
        let incoming_entries = usize::from(incoming_weight > 0);
        while (self.map.len().saturating_add(incoming_entries) > self.max_entries)
            || (self.total_weight.saturating_add(incoming_weight) > self.max_weight)
        {
            let Some((old_k, old_stamp)) = self.order.pop_front() else {
                break;
            };
            if self
                .map
                .get(&old_k)
                .is_some_and(|slot| slot.tick == old_stamp)
                && let Some(removed) = self.map.remove(&old_k)
            {
                self.total_weight = self.total_weight.saturating_sub(removed.weight);
            }
        }
    }

    pub fn remove<Q>(&mut self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if let Some(removed) = self.map.remove(key) {
            self.total_weight = self.total_weight.saturating_sub(removed.weight);
            self.compact_if_needed();
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    #[cfg(test)]
    pub fn total_weight(&self) -> usize {
        self.total_weight
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.total_weight = 0;
        self.tick = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_lru_evicts_oldest_and_compacts() {
        let mut cache = LruCache::with_capacity(3);
        cache.insert("a".to_string(), 1);
        cache.insert("b".to_string(), 2);
        cache.insert("c".to_string(), 3);
        // Promote "a" repeatedly to trigger compaction
        for _ in 0..300 {
            assert_eq!(cache.get_cloned("a"), Some(1));
        }
        cache.insert("d".to_string(), 4);
        assert_eq!(cache.peek("a"), Some(&1));
        assert_eq!(cache.peek("b"), None);
        assert_eq!(cache.peek("c"), Some(&3));
        assert_eq!(cache.peek("d"), Some(&4));
    }

    #[test]
    fn weighted_lru_evicts_by_bytes_and_skips_oversized() {
        let mut cache = LruCache::with_limits(4, 100, 60);
        cache.insert_weighted(1u32, "one", 50);
        cache.insert_weighted(2u32, "two", 50);
        // Oversized (>60) ignored
        cache.insert_weighted(99u32, "huge", 61);
        assert!(!cache.contains_key(&99));
        // Touch 1 so 2 is evicted on inserting 3 (40 bytes)
        assert_eq!(cache.get_cloned(&1), Some("one"));
        cache.insert_weighted(3u32, "three", 40);
        assert!(cache.contains_key(&1));
        assert!(!cache.contains_key(&2));
        assert!(cache.contains_key(&3));
    }
}

//! Insertion-ordered maps and sets, as Python's `dict` keeps order: setting a key that is there
//! keeps its place, removing one forgets it, and iteration goes oldest first. The installer and
//! discovery depend on that order: what became owed first is handled first, and a stream of new
//! reports can't starve one already waiting.
#![forbid(unsafe_code)]

use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

pub struct OrderedMap<K, V> {
    next: u64,
    items: HashMap<K, (u64, V)>,
    order: BTreeMap<u64, K>,
}

impl<K, V> Default for OrderedMap<K, V> {
    fn default() -> Self {
        Self {
            next: 0,
            items: HashMap::new(),
            order: BTreeMap::new(),
        }
    }
}

impl<K: Hash + Eq + Clone, V> OrderedMap<K, V> {
    /// Sets `key`, keeping its place if it is there; returns the value it replaced.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        if let Some((_, old)) = self.items.get_mut(&key) {
            return Some(std::mem::replace(old, value));
        }
        self.order.insert(self.next, key.clone());
        self.items.insert(key, (self.next, value));
        self.next = self.next.wrapping_add(1);
        None
    }

    /// Room for `additional` more keys, so the inserts that follow never grow the table.
    pub fn reserve(&mut self, additional: usize) {
        self.items.reserve(additional);
    }

    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let (position, value) = self.items.remove(key)?;
        self.order.remove(&position);
        Some(value)
    }

    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.items.get(key).map(|(_, value)| value)
    }

    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.items.get_mut(key).map(|(_, value)| value)
    }

    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.items.contains_key(key)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.order.clear();
    }

    /// Keys, oldest first.
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.order.values()
    }

    /// Empties the map, calling `pace` before freeing each entry, so freeing many is no long
    /// stretch with the GIL held.
    pub fn clear_paced(&mut self, pace: &mut dyn FnMut()) {
        let items = std::mem::take(&mut self.items);
        let order = std::mem::take(&mut self.order);
        for entry in items {
            pace();
            drop(entry);
        }
        for entry in order {
            pace();
            drop(entry);
        }
    }

    /// Keeps only the entries `keep` accepts, in order.
    pub fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) {
        let items = &mut self.items;
        self.order.retain(|_, key| match items.get(key) {
            Some((_, value)) if keep(key, value) => true,
            _ => {
                items.remove(key);
                false
            }
        });
    }
}

/// An insertion-ordered set.
pub type OrderedSet<K> = OrderedMap<K, ()>;

impl<K: Hash + Eq + Clone> OrderedMap<K, ()> {
    /// Adds `key` at the end unless it is there; whether it was added.
    pub fn add(&mut self, key: K) -> bool {
        self.insert(key, ()).is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_is_first_insertion_and_a_removed_key_comes_back_last() {
        let mut set: OrderedSet<&str> = OrderedSet::default();
        set.add("a");
        set.add("b");
        set.add("a");
        set.add("c");
        assert_eq!(set.keys().copied().collect::<Vec<_>>(), ["a", "b", "c"]);
        set.remove("a");
        set.add("a");
        assert_eq!(set.keys().copied().collect::<Vec<_>>(), ["b", "c", "a"]);
        set.retain(|key, _| *key != "c");
        assert_eq!(set.keys().copied().collect::<Vec<_>>(), ["b", "a"]);
        assert_eq!(set.len(), 2);
    }
}

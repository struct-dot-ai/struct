//! A map that keeps insertion order, as a Python `dict` does: re-assigning a key keeps its place.

use std::collections::HashMap;
use std::hash::Hash;

#[derive(Clone, Debug, PartialEq)]
pub struct OMap<K: Eq + Hash + Clone, V> {
    items: Vec<(K, V)>,
    index: HashMap<K, usize>,
}

impl<K: Eq + Hash + Clone, V> Default for OMap<K, V> {
    fn default() -> Self {
        OMap {
            items: Vec::new(),
            index: HashMap::new(),
        }
    }
}

impl<K: Eq + Hash + Clone, V> OMap<K, V> {
    pub fn new() -> Self {
        Self::default()
    }

    /// `d[key] = value`.
    pub fn insert(&mut self, key: K, value: V) {
        match self.index.get(&key) {
            Some(&at) => {
                if let Some(slot) = self.items.get_mut(at) {
                    slot.1 = value;
                }
            }
            None => {
                self.index.insert(key.clone(), self.items.len());
                self.items.push((key, value));
            }
        }
    }

    /// `d.setdefault(key, value)`, without returning the value.
    pub fn setdefault(&mut self, key: K, value: V) {
        if !self.index.contains_key(&key) {
            self.index.insert(key.clone(), self.items.len());
            self.items.push((key, value));
        }
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        self.index
            .get(key)
            .and_then(|&at| self.items.get(at))
            .map(|(_, v)| v)
    }

    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        match self.index.get(key) {
            Some(&at) => self.items.get_mut(at).map(|(_, v)| v),
            None => None,
        }
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.index.contains_key(key)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.items.iter().map(|(k, v)| (k, v))
    }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.items.iter().map(|(k, _)| k)
    }

    pub fn into_vec(self) -> Vec<(K, V)> {
        self.items
    }
}

impl<K: Eq + Hash + Clone, V> FromIterator<(K, V)> for OMap<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut m = OMap::new();
        for (k, v) in iter {
            m.insert(k, v);
        }
        m
    }
}

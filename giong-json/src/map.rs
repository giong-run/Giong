//! JSON objects: keys in the order they were inserted, found by hash once
//! there are more than a few.

use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::BuildHasher;

use crate::Value;

/// Objects with up to this many keys are searched in order; larger ones
/// get a hash index.
pub(crate) const SCAN: usize = 8;

/// A JSON object: keys and values in the order they were inserted.
///
/// Small objects are searched key by key, which beats hashing for the few
/// keys most objects have; past eight keys an index of hashes (SipHash
/// with a random key, so crafted keys cannot make lookups slow) finds a key
/// in constant time. Two maps are equal when they hold the same keys with
/// equal values, in any order.
#[derive(Clone, Default)]
pub struct Map {
    entries: Vec<(String, Value)>,
    /// Boxed, so a small object costs two words fewer.
    index: Option<Box<Index>>,
}

/// Open addressing over `entries`: each slot holds an entry's position plus
/// one, 0 for empty. Each entry's hash is kept, so growing the table hashes
/// no key again and a probe compares hashes before keys.
#[derive(Clone)]
struct Index {
    slots: Vec<u32>,
    hashes: Vec<u64>,
    hasher: RandomState,
}

impl Index {
    fn build(entries: &[(String, Value)]) -> Index {
        let hasher = RandomState::new();
        let hashes = entries
            .iter()
            .map(|(k, _)| hasher.hash_one(k.as_str()))
            .collect();
        let mut index = Index {
            slots: Vec::new(),
            hashes,
            hasher,
        };
        index.fill(entries.len());
        index
    }

    /// Lays out slots for `len` entries, from the kept hashes.
    fn fill(&mut self, len: usize) {
        self.slots.clear();
        self.slots.resize((len * 2).next_power_of_two().max(32), 0);
        for i in 0..len {
            self.put(self.hashes[i], i);
        }
    }

    fn hash(&self, key: &str) -> u64 {
        self.hasher.hash_one(key)
    }

    fn mask(&self) -> usize {
        self.slots.len() - 1
    }

    fn put(&mut self, hash: u64, i: usize) {
        let mut s = hash as usize & self.mask();
        while self.slots[s] != 0 {
            s = (s + 1) & self.mask();
        }
        self.slots[s] = i as u32 + 1;
    }

    /// Adds entry `i`, which is `entries.len()`, with its hash.
    fn add(&mut self, hash: u64, i: usize) {
        self.hashes.push(hash);
        if (i + 1) * 2 > self.slots.len() {
            self.fill(i + 1);
        } else {
            self.put(hash, i);
        }
    }

    fn find(&self, entries: &[(String, Value)], key: &str, hash: u64) -> Option<usize> {
        let mut s = hash as usize & self.mask();
        loop {
            match self.slots[s] as usize {
                0 => return None,
                n if self.hashes[n - 1] == hash && entries[n - 1].0 == key => return Some(n - 1),
                _ => s = (s + 1) & self.mask(),
            }
        }
    }
}

impl Map {
    /// An empty object.
    pub fn new() -> Map {
        Map::default()
    }

    /// An empty object with room for `n` keys.
    pub fn with_capacity(n: usize) -> Map {
        Map {
            entries: Vec::with_capacity(n),
            index: None,
        }
    }

    /// The number of keys.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether there are no keys.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn position(&self, key: &str) -> Option<usize> {
        match &self.index {
            Some(index) => index.find(&self.entries, key, index.hash(key)),
            None => self.entries.iter().position(|(k, _)| k == key),
        }
    }

    /// The value of `key`.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.position(key).map(|i| &self.entries[i].1)
    }

    /// The value of `key`, to change.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.position(key).map(move |i| &mut self.entries[i].1)
    }

    /// Whether `key` is there.
    pub fn contains_key(&self, key: &str) -> bool {
        self.position(key).is_some()
    }

    /// Sets `key` to `value`. A key already there keeps its place and its
    /// old value is returned; a new key goes last.
    pub fn insert(&mut self, key: impl Into<String>, value: Value) -> Option<Value> {
        let key = key.into();
        // The hash is worked out once, for the search and the insert.
        let hash = self.index.as_ref().map(|index| index.hash(&key));
        let found = match (&self.index, hash) {
            (Some(index), Some(h)) => index.find(&self.entries, &key, h),
            _ => self.entries.iter().position(|(k, _)| *k == key),
        };
        match found {
            Some(i) => Some(std::mem::replace(&mut self.entries[i].1, value)),
            None => {
                self.push_hashed(key, value, hash);
                None
            }
        }
    }

    /// The map of an object just parsed, its entries in order, in a vector
    /// of exactly their number. The parser has checked the first `SCAN`
    /// keys for repeats; the others are checked here, as the index is built,
    /// each key hashed once. A repeated key is an error, given as the
    /// position of the repeat, unless `allow_repeats`: then its last value
    /// takes the place of the first.
    pub(crate) fn from_parsed(
        mut entries: Vec<(String, Value)>,
        allow_repeats: bool,
    ) -> Result<Map, usize> {
        if entries.len() <= SCAN || entries.len() >= u32::MAX as usize - 1 {
            return Ok(Map {
                entries,
                index: None,
            });
        }
        let hasher = RandomState::new();
        let mut index = Index {
            slots: vec![0; (entries.len() * 2).next_power_of_two().max(32)],
            hashes: Vec::with_capacity(entries.len()),
            hasher,
        };
        let mut repeats = Vec::new();
        for i in 0..entries.len() {
            let (before, rest) = entries.split_at_mut(i);
            let hash = index.hash(&rest[0].0);
            index.hashes.push(hash);
            match index.find(before, &rest[0].0, hash) {
                None => index.put(hash, i),
                Some(_) if !allow_repeats => return Err(i),
                Some(first) => {
                    before[first].1 = std::mem::take(&mut rest[0].1);
                    repeats.push(i);
                }
            }
        }
        if !repeats.is_empty() {
            let mut i = 0;
            let mut next = repeats.iter().peekable();
            entries.retain(|_| {
                let keep = next.peek() != Some(&&i);
                if !keep {
                    next.next();
                }
                i += 1;
                keep
            });
            return Ok(Map {
                index: (entries.len() > SCAN).then(|| Box::new(Index::build(&entries))),
                entries,
            });
        }
        Ok(Map {
            entries,
            index: Some(Box::new(index)),
        })
    }

    /// Appends a key known not to be there.
    pub(crate) fn push(&mut self, key: String, value: Value) {
        let hash = self.index.as_ref().map(|index| index.hash(&key));
        self.push_hashed(key, value, hash);
    }

    /// Appends a key known not to be there, with its hash when there is an
    /// index.
    fn push_hashed(&mut self, key: String, value: Value, hash: Option<u64>) {
        let i = self.entries.len();
        self.entries.push((key, value));
        if i >= u32::MAX as usize - 1 {
            // More keys than an index slot can count: search in order.
            self.index = None;
        } else if let (Some(index), Some(h)) = (&mut self.index, hash) {
            index.add(h, i);
        } else if i == SCAN {
            self.index = Some(Box::new(Index::build(&self.entries)));
        }
    }

    /// Removes `key` and gives its value; the keys after it keep their
    /// order.
    pub fn remove(&mut self, key: &str) -> Option<Value> {
        let i = self.position(key)?;
        let (_, v) = self.entries.remove(i);
        self.reindex();
        Some(v)
    }

    /// Keeps only the keys for which `keep` returns true, in order.
    pub fn retain(&mut self, mut keep: impl FnMut(&str, &mut Value) -> bool) {
        let before = self.entries.len();
        self.entries.retain_mut(|(k, v)| keep(k, v));
        if self.entries.len() != before {
            self.reindex();
        }
    }

    /// Removes every key.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.index = None;
    }

    fn reindex(&mut self) {
        self.index = (self.entries.len() > SCAN).then(|| Box::new(Index::build(&self.entries)));
    }

    /// The entry for `key`, to read, insert or change it in one lookup.
    pub fn entry(&mut self, key: impl Into<String>) -> Entry<'_> {
        let key = key.into();
        match self.position(&key) {
            Some(i) => Entry::Occupied(OccupiedEntry { map: self, i }),
            None => Entry::Vacant(VacantEntry { map: self, key }),
        }
    }

    /// The keys and values, in order.
    pub fn iter(&self) -> Iter<'_> {
        Iter(self.entries.iter())
    }

    /// The keys and values, in order, the values to change.
    pub fn iter_mut(&mut self) -> IterMut<'_> {
        IterMut(self.entries.iter_mut())
    }

    /// The keys, in order.
    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &String> + ExactSizeIterator {
        self.entries.iter().map(|(k, _)| k)
    }

    /// The values, in order.
    pub fn values(&self) -> impl DoubleEndedIterator<Item = &Value> + ExactSizeIterator {
        self.entries.iter().map(|(_, v)| v)
    }

    /// The values, in order, to change.
    pub fn values_mut(
        &mut self,
    ) -> impl DoubleEndedIterator<Item = &mut Value> + ExactSizeIterator {
        self.entries.iter_mut().map(|(_, v)| v)
    }

    /// Sorts the keys, for output that does not depend on insertion order.
    pub fn sort_keys(&mut self) {
        self.entries.sort_by(|a, b| a.0.cmp(&b.0));
        self.reindex();
    }
}

/// One key of a [`Map`], there or not: [`Map::entry`].
pub enum Entry<'a> {
    /// The key is there.
    Occupied(OccupiedEntry<'a>),
    /// The key is not there.
    Vacant(VacantEntry<'a>),
}

/// A key that is there: [`Entry::Occupied`].
pub struct OccupiedEntry<'a> {
    map: &'a mut Map,
    i: usize,
}

/// A key that is not there: [`Entry::Vacant`].
pub struct VacantEntry<'a> {
    map: &'a mut Map,
    key: String,
}

impl<'a> Entry<'a> {
    /// The key.
    pub fn key(&self) -> &str {
        match self {
            Entry::Occupied(e) => &e.map.entries[e.i].0,
            Entry::Vacant(e) => &e.key,
        }
    }

    /// The value, inserting `default` first if the key is not there.
    pub fn or_insert(self, default: Value) -> &'a mut Value {
        match self {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(default),
        }
    }

    /// The value, inserting what `default` returns first if the key is not
    /// there.
    pub fn or_insert_with(self, default: impl FnOnce() -> Value) -> &'a mut Value {
        match self {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(default()),
        }
    }

    /// Calls `f` on the value if the key is there.
    pub fn and_modify(mut self, f: impl FnOnce(&mut Value)) -> Entry<'a> {
        if let Entry::Occupied(e) = &mut self {
            f(e.get_mut());
        }
        self
    }
}

impl<'a> OccupiedEntry<'a> {
    /// The value.
    pub fn get(&self) -> &Value {
        &self.map.entries[self.i].1
    }

    /// The value, to change.
    pub fn get_mut(&mut self) -> &mut Value {
        &mut self.map.entries[self.i].1
    }

    /// The value, to change, for as long as the map is borrowed.
    pub fn into_mut(self) -> &'a mut Value {
        &mut self.map.entries[self.i].1
    }

    /// Replaces the value and gives the old one.
    pub fn insert(&mut self, value: Value) -> Value {
        std::mem::replace(self.get_mut(), value)
    }
}

impl<'a> VacantEntry<'a> {
    /// Inserts the key, last, with `value`.
    pub fn insert(self, value: Value) -> &'a mut Value {
        self.map.push(self.key, value);
        &mut self.map.entries.last_mut().expect("just pushed").1
    }
}

impl PartialEq for Map {
    fn eq(&self, other: &Map) -> bool {
        self.len() == other.len() && self.iter().all(|(k, v)| other.get(k) == Some(v))
    }
}

impl fmt::Debug for Map {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl std::ops::Index<&str> for Map {
    type Output = Value;

    /// The value of `key`. Panics if it is not there.
    fn index(&self, key: &str) -> &Value {
        self.get(key)
            .unwrap_or_else(|| panic!("the JSON object has no key {key:?}"))
    }
}

impl std::ops::IndexMut<&str> for Map {
    /// The value of `key`, to change. Panics if it is not there.
    fn index_mut(&mut self, key: &str) -> &mut Value {
        self.get_mut(key)
            .unwrap_or_else(|| panic!("the JSON object has no key {key:?}"))
    }
}

impl<K: Into<String>, V: Into<Value>> FromIterator<(K, V)> for Map {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Map {
        let mut m = Map::new();
        m.extend(iter);
        m
    }
}

impl<K: Into<String>, V: Into<Value>> Extend<(K, V)> for Map {
    fn extend<I: IntoIterator<Item = (K, V)>>(&mut self, iter: I) {
        for (k, v) in iter {
            self.insert(k, v.into());
        }
    }
}

/// The keys and values of a [`Map`], in order.
pub struct Iter<'a>(std::slice::Iter<'a, (String, Value)>);

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a String, &'a Value);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (k, v))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl DoubleEndedIterator for Iter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back().map(|(k, v)| (k, v))
    }
}

impl ExactSizeIterator for Iter<'_> {}

/// The keys and values of a [`Map`], in order, the values to change.
pub struct IterMut<'a>(std::slice::IterMut<'a, (String, Value)>);

impl<'a> Iterator for IterMut<'a> {
    type Item = (&'a String, &'a mut Value);

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (&*k, v))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl DoubleEndedIterator for IterMut<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back().map(|(k, v)| (&*k, v))
    }
}

impl ExactSizeIterator for IterMut<'_> {}

impl<'a> IntoIterator for &'a Map {
    type Item = (&'a String, &'a Value);
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Iter<'a> {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut Map {
    type Item = (&'a String, &'a mut Value);
    type IntoIter = IterMut<'a>;

    fn into_iter(self) -> IterMut<'a> {
        self.iter_mut()
    }
}

impl IntoIterator for Map {
    type Item = (String, Value);
    type IntoIter = std::vec::IntoIter<(String, Value)>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_keep_their_order_through_inserts_and_removals() {
        let mut m = Map::new();
        for i in 0..100 {
            assert!(m.insert(format!("k{i}"), Value::from(i)).is_none());
        }
        assert_eq!(m.insert("k5", Value::from("five")), Some(Value::from(5)));
        assert_eq!(m.len(), 100);
        assert_eq!(m.keys().nth(5).unwrap(), "k5");
        assert_eq!(m["k5"], "five");
        assert_eq!(m.remove("k0"), Some(Value::from(0)));
        assert_eq!(m.keys().next().unwrap(), "k1");
        for i in 1..100 {
            assert!(m.contains_key(&format!("k{i}")), "k{i}");
        }
        assert!(!m.contains_key("k0"));
        m.retain(|k, _| k.len() == 2);
        assert_eq!(
            m.keys().collect::<Vec<_>>(),
            ["k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9"]
        );
        assert_eq!(m.get("k9"), Some(&Value::from(9)));
        assert_eq!(m.get("k10"), None);
    }

    #[test]
    fn entries_insert_once_and_change_in_place() {
        let mut m = Map::new();
        *m.entry("n").or_insert(Value::from(0)) = Value::from(1);
        m.entry("n")
            .and_modify(|v| *v = Value::from(2))
            .or_insert(Value::Null);
        m.entry("list").or_insert_with(|| Value::Array(vec![]));
        assert_eq!(m.len(), 2);
        assert_eq!(m["n"], 2);
        assert!(m["list"].is_array());
    }

    #[test]
    fn equality_ignores_order() {
        let a: Map = [("a", 1), ("b", 2)].into_iter().collect();
        let b: Map = [("b", 2), ("a", 1)].into_iter().collect();
        assert_eq!(a, b);
        let c: Map = [("a", 1), ("b", 3)].into_iter().collect();
        assert_ne!(a, c);
    }
}

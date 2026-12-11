//! An ordered table of counters split into an immutable sorted base and one
//! handle's changes. A table decoded from a checkpoint becomes the base;
//! cloning shares it. Forking freezes the current changes behind an `Arc`.
use borsh::{BorshDeserialize, BorshSerialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(crate) struct CountMap<K> {
    /// Ascending by key.
    base: Option<Arc<Vec<(K, u64)>>>,
    frozen: Option<Arc<BTreeMap<K, Option<u64>>>>,
    /// `None` hides an underlying row.
    changes: Arc<BTreeMap<K, Option<u64>>>,
    len: usize,
}

impl<K> Default for CountMap<K> {
    fn default() -> Self {
        Self {
            base: None,
            frozen: None,
            changes: Arc::new(BTreeMap::new()),
            len: 0,
        }
    }
}

impl<K: Ord + Copy> CountMap<K> {
    fn shared(&self) -> &[(K, u64)] {
        self.base.as_ref().map_or(&[], |b| b.as_slice())
    }

    fn base_get(&self, key: K) -> Option<u64> {
        let rows = self.shared();
        rows.binary_search_by(|(k, _)| k.cmp(&key))
            .ok()
            .map(|i| rows[i].1)
    }

    fn under_get(&self, key: K) -> Option<u64> {
        if let Some(change) = self.frozen.as_ref().and_then(|f| f.get(&key)) {
            return *change;
        }
        self.base_get(key)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn get(&self, key: K) -> Option<u64> {
        match self.changes.get(&key) {
            Some(change) => *change,
            None => self.under_get(key),
        }
    }

    /// Stores `count` at `key`, or removes the key for `None`.
    pub(crate) fn set(&mut self, key: K, count: Option<u64>) {
        let before = self.get(key).is_some();
        let shared = self.under_get(key);
        if shared == count {
            if self.changes.contains_key(&key) {
                Arc::make_mut(&mut self.changes).remove(&key);
            }
        } else {
            Arc::make_mut(&mut self.changes).insert(key, count);
        }
        self.len = self.len + usize::from(count.is_some()) - usize::from(before);
    }

    /// Freezes current changes behind an `Arc` so a detached snapshot starts
    /// with empty mutable changes.
    pub(crate) fn fork(&self) -> Self {
        if self.frozen.is_none() {
            return Self {
                base: self.base.clone(),
                frozen: (!self.changes.is_empty()).then(|| Arc::clone(&self.changes)),
                changes: Arc::new(BTreeMap::new()),
                len: self.len,
            };
        }
        if self.changes.is_empty() {
            return self.clone();
        }
        let mut combined = self
            .frozen
            .as_ref()
            .map(|f| (**f).clone())
            .unwrap_or_default();
        for (&k, &v) in self.changes.iter() {
            combined.insert(k, v);
        }
        Self {
            base: self.base.clone(),
            frozen: Some(Arc::new(combined)),
            changes: Arc::new(BTreeMap::new()),
            len: self.len,
        }
    }

    /// The greatest key present.
    pub(crate) fn last(&self) -> Option<K> {
        let own = self
            .changes
            .iter()
            .rev()
            .find_map(|(k, change)| change.map(|_| *k));
        let frozen = self.frozen.as_ref().and_then(|f| {
            f.iter()
                .rev()
                .filter(|(k, _)| !self.changes.contains_key(*k))
                .find_map(|(k, change)| change.map(|_| *k))
        });
        let shared = self.shared().iter().rev().map(|(k, _)| *k).find(|k| {
            !self.changes.contains_key(k)
                && !self.frozen.as_ref().is_some_and(|f| f.contains_key(k))
        });
        own.max(frozen).max(shared)
    }

    /// Every row, ascending by key.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (K, u64)> {
        let mut shared = self.shared().iter().copied().peekable();
        let mut frozen = self
            .frozen
            .iter()
            .flat_map(|f| f.iter().map(|(k, c)| (*k, *c)))
            .peekable();
        let mut changes = self.changes.iter().map(|(k, c)| (*k, *c)).peekable();
        std::iter::from_fn(move || {
            loop {
                let sk = shared.peek().map(|(k, _)| *k);
                let fk = frozen.peek().map(|(k, _)| *k);
                let ck = changes.peek().map(|(k, _)| *k);
                let min_key = [sk, fk, ck].into_iter().flatten().min()?;
                let sv = if sk == Some(min_key) {
                    shared.next().map(|(_, v)| v)
                } else {
                    None
                };
                let fv = if fk == Some(min_key) {
                    Some(frozen.next().expect("peeked frozen counter").1)
                } else {
                    None
                };
                let cv = if ck == Some(min_key) {
                    Some(changes.next().expect("peeked changed counter").1)
                } else {
                    None
                };
                if let Some(c) = cv {
                    if let Some(v) = c {
                        return Some((min_key, v));
                    }
                    continue;
                }
                if let Some(f) = fv {
                    if let Some(v) = f {
                        return Some((min_key, v));
                    }
                    continue;
                }
                if let Some(v) = sv {
                    return Some((min_key, v));
                }
            }
        })
    }

    /// Whether both tables read the same immutable base allocation.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn shares_base_with(&self, other: &Self) -> bool {
        match (&self.base, &other.base) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

// The wire form is an ordered map's: a count, then rows ascending by key.
impl<K: Ord + Copy + BorshSerialize> BorshSerialize for CountMap<K> {
    fn serialize<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        u32::try_from(self.len)
            .map_err(|_| io::ErrorKind::InvalidData)?
            .serialize(writer)?;
        for row in self.iter() {
            row.serialize(writer)?;
        }
        Ok(())
    }
}

impl<K: Ord + Copy + BorshDeserialize> BorshDeserialize for CountMap<K> {
    fn deserialize_reader<R: Read>(reader: &mut R) -> io::Result<Self> {
        let rows = Vec::<(K, u64)>::deserialize_reader(reader)?;
        if !rows.windows(2).all(|pair| pair[0].0 < pair[1].0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "checkpoint counters out of order",
            ));
        }
        Ok(Self {
            len: rows.len(),
            base: Some(Arc::new(rows)),
            frozen: None,
            changes: Arc::new(BTreeMap::new()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn steps() -> impl Strategy<Value = Vec<(i8, Option<u64>)>> {
        prop::collection::vec((-6i8..6, prop::option::of(0u64..3)), 0..40)
    }

    proptest! {
        // Counters set before and after a checkpoint read like one B-tree.
        #[test]
        fn layered_counters_match_an_ordered_map(before in steps(), after in steps()) {
            let mut model = BTreeMap::new();
            let mut map = CountMap::default();
            let apply = |map: &mut CountMap<i8>, model: &mut BTreeMap<i8, u64>, steps: &[(i8, Option<u64>)]| {
                for &(k, count) in steps {
                    map.set(k, count);
                    match count {
                        Some(n) => model.insert(k, n),
                        None => model.remove(&k),
                    };
                    assert_eq!(map.get(k), count);
                    assert_eq!(map.len(), model.len());
                    assert_eq!(map.last(), model.keys().next_back().copied());
                    assert!(map.iter().eq(model.iter().map(|(k, n)| (*k, *n))));
                }
            };
            apply(&mut map, &mut model, &before);
            let bytes = borsh::to_vec(&map).unwrap();
            prop_assert_eq!(&bytes, &borsh::to_vec(&model).unwrap());
            let mut map: CountMap<i8> = borsh::from_slice(&bytes).unwrap();
            let sibling = map.clone();
            let frozen = model.clone();
            apply(&mut map, &mut model, &after);
            prop_assert_eq!(borsh::to_vec(&map).unwrap(), borsh::to_vec(&model).unwrap());
            prop_assert!((-6..6).all(|k| map.get(k) == model.get(&k).copied()));
            // The other handle on the base saw none of it.
            prop_assert!(sibling.shares_base_with(&map));
            prop_assert!(sibling.iter().eq(frozen.iter().map(|(k, n)| (*k, *n))));

            // Forking shares prior changes and isolates new writes.
            let mut forked = map.fork();
            let mut forked_model = model.clone();
            apply(&mut forked, &mut forked_model, &before);
            prop_assert!(map.iter().eq(model.iter().map(|(k, n)| (*k, *n))));
        }
    }

    #[test]
    fn restoring_a_base_row_drops_the_change() {
        let mut map: CountMap<i8> =
            borsh::from_slice(&borsh::to_vec(&vec![(1i8, 2u64)]).unwrap()).unwrap();
        map.set(1, None);
        assert_eq!((map.len(), map.last()), (0, None));
        map.set(1, Some(2));
        assert!(map.changes.is_empty());
        assert_eq!((map.len(), map.last()), (1, Some(1)));
    }

    #[test]
    fn decoder_rejects_duplicate_and_reversed_keys() {
        for rows in [vec![(1i8, 1u64), (1, 1)], vec![(2, 1), (1, 1)]] {
            let bytes = borsh::to_vec(&rows).unwrap();
            assert!(borsh::from_slice::<CountMap<i8>>(&bytes).is_err());
        }
    }
}

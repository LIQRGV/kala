//! The storage seam: the ordered key-value contract every index is written
//! against.
//!
//! The temporal layer ([`crate::world`]) and doctor read and write the
//! indexes only through the [`OrderedKv`] contract: point reads and writes
//! by full key, and forward scans in byte order from a lower bound.
//! [`OrderedMap`] uses an in-memory B-tree for newly built indexes. When
//! a checkpoint is loaded, its sorted table stays immutable and new writes
//! go to an overlay; callers continue to read the merged key order.
//!
//! The derived tables beside the indexes follow the same shape, so every
//! large structure a checkpoint decodes is an immutable base that handles
//! on that checkpoint share: [`GrownMap`] and [`GrownSet`] (hash tables
//! that only gain rows), [`CountMap`] (ordered counters) and [`PrefixVec`]
//! (append-only sequences).
//!
//! The contract is deliberately small:
//!
//! - keys are byte strings, ordered as bytes (layouts in the private `key`
//!   module);
//! - a scan starts at a lower bound and walks forward; callers stop it
//!   themselves by checking the key prefix, so there is no upper bound and
//!   no reverse scan;
//! - the store needs no crash safety of its own: every map is derived from
//!   the log and rebuilt from it.

use std::collections::BTreeMap;
use std::ops::Bound;

/// The ordered key-value contract: a map from byte-string keys to
/// [`Value`](Self::Value), sorted by key bytes. Exactly what the index code
/// uses today, nothing more; the engine behind [`OrderedMap`] implements
/// it. Dispatch is static: the index code names the engine through the
/// alias or a generic parameter, never a trait object.
pub(crate) trait OrderedKv {
    /// What the map stores at each key.
    type Value;

    /// How many keys the map holds.
    fn len(&self) -> usize;

    /// Whether the map holds no key.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The value at exactly `key`.
    fn get(&self, key: &[u8]) -> Option<&Self::Value>;

    /// Whether exactly `key` is present.
    fn contains_key(&self, key: &[u8]) -> bool {
        self.get(key).is_some()
    }

    /// Stores `value` at `key`, returning the value it replaced.
    fn insert(&mut self, key: Vec<u8>, value: Self::Value) -> Option<Self::Value>;

    /// Stores `value` at `key`, replacing what is there. Like
    /// [`insert`](Self::insert), but takes the key by reference: an
    /// existing key is updated in place.
    fn set(&mut self, key: &[u8], value: Self::Value);

    /// Removes `key`, returning its value.
    fn remove(&mut self, key: &[u8]) -> Option<Self::Value>;

    /// Every entry from `lower` on, in key order. The caller ends the scan
    /// (usually when the key leaves a prefix).
    fn scan<'m>(
        &'m self,
        lower: Bound<&[u8]>,
    ) -> impl Iterator<Item = (&'m [u8], &'m Self::Value)> + use<'m, Self>;

    /// Every entry at or after `key`, in key order: a seek.
    fn scan_from<'m>(
        &'m self,
        key: &[u8],
    ) -> impl Iterator<Item = (&'m [u8], &'m Self::Value)> + use<'m, Self> {
        self.scan(Bound::Included(key))
    }

    /// Every entry, in key order.
    fn iter(&self) -> impl Iterator<Item = (&[u8], &Self::Value)> {
        self.scan(Bound::Unbounded)
    }
}

mod counts;
mod grown;
mod prefix;
mod snapshot;

pub(crate) use counts::CountMap;
pub(crate) use grown::{GrownMap, GrownSet};
pub(crate) use prefix::PrefixVec;

/// The engine used by native temporal indexes.
pub(crate) use snapshot::SnapshotMap as OrderedMap;

/// The in-memory engine used by fresh worlds, a byte-ordered B-tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MemoryMap<V>(BTreeMap<Vec<u8>, V>);

impl<V> Default for MemoryMap<V> {
    fn default() -> Self {
        MemoryMap(BTreeMap::new())
    }
}

impl<V> OrderedKv for MemoryMap<V> {
    type Value = V;

    fn len(&self) -> usize {
        self.0.len()
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn get(&self, key: &[u8]) -> Option<&V> {
        self.0.get(key)
    }

    fn contains_key(&self, key: &[u8]) -> bool {
        self.0.contains_key(key)
    }

    fn insert(&mut self, key: Vec<u8>, value: V) -> Option<V> {
        self.0.insert(key, value)
    }

    fn set(&mut self, key: &[u8], value: V) {
        match self.0.get_mut(key) {
            Some(current) => *current = value,
            None => {
                self.0.insert(key.to_vec(), value);
            }
        }
    }

    fn remove(&mut self, key: &[u8]) -> Option<V> {
        self.0.remove(key)
    }

    fn scan<'m>(
        &'m self,
        lower: Bound<&[u8]>,
    ) -> impl Iterator<Item = (&'m [u8], &'m V)> + use<'m, V> {
        self.0
            .range::<[u8], _>((lower, Bound::Unbounded))
            .map(|(k, v)| (k.as_slice(), v))
    }

    fn iter(&self) -> impl Iterator<Item = (&[u8], &V)> {
        self.0.iter().map(|(k, v)| (k.as_slice(), v))
    }
}

impl<V> FromIterator<(Vec<u8>, V)> for MemoryMap<V> {
    fn from_iter<I: IntoIterator<Item = (Vec<u8>, V)>>(iter: I) -> Self {
        MemoryMap(iter.into_iter().collect())
    }
}

#[cfg(test)]
mod conformance {
    use super::*;
    use proptest::prelude::*;

    // Every backend runs the same operations against a sorted reference model.
    // The small key alphabet exercises overwrites, adjacent prefixes, the
    // empty key, NUL and the highest possible byte.
    fn check<M: OrderedKv<Value = u16>>(
        mut map: M,
        initial: &[(Vec<u8>, u16)],
        ops: &[(u8, Vec<u8>, u16)],
    ) -> M {
        let mut expected = initial.to_vec();
        assert!(
            map.iter()
                .eq(expected.iter().map(|(k, v)| (k.as_slice(), v)))
        );
        for (op, key, value) in ops {
            let existing = expected.binary_search_by(|(k, _)| k.cmp(key));
            let previous = existing.ok().map(|i| expected[i].1);
            match op {
                0 | 1 => {
                    if *op == 0 {
                        assert_eq!(map.insert(key.clone(), *value), previous);
                    } else {
                        map.set(key, *value);
                    }
                    match existing {
                        Ok(i) => expected[i].1 = *value,
                        Err(i) => expected.insert(i, (key.clone(), *value)),
                    }
                }
                2 => {
                    assert_eq!(map.remove(key), previous);
                    if let Ok(i) = existing {
                        expected.remove(i);
                    }
                }
                _ => (),
            }
            let entries: Vec<_> = expected.iter().map(|(k, v)| (k.as_slice(), v)).collect();
            let present = entries.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
            assert_eq!(map.get(key), present);
            assert_eq!(map.contains_key(key), present.is_some());
            assert_eq!(map.len(), entries.len());
            assert_eq!(map.is_empty(), entries.is_empty());
            assert!(map.iter().eq(entries.iter().copied()));
            assert!(map.scan(Bound::Unbounded).eq(entries.iter().copied()));
            let from = entries.partition_point(|(k, _)| *k < key);
            let after = entries.partition_point(|(k, _)| *k <= key);
            assert!(map.scan_from(key).eq(entries[from..].iter().copied()));
            assert!(
                map.scan(Bound::Excluded(key))
                    .eq(entries[after..].iter().copied())
            );
        }
        map
    }

    fn operations() -> impl Strategy<Value = Vec<(u8, Vec<u8>, u16)>> {
        let key = prop::collection::vec(prop::sample::select(vec![0, 1, 127, 128, 255]), 0..5);
        prop::collection::vec((0u8..4, key, any::<u16>()), 1..80)
    }

    proptest! {
        #[test]
        fn memory_matches_ordered_kv_contract(ops in operations()) {
            check(MemoryMap::default(), &[], &ops);
        }

        #[test]
        fn checkpoint_overlay_matches_ordered_kv_contract(before in operations(), after in operations()) {
            let initial = check(OrderedMap::new(), &[], &before);
            let rows: Vec<_> = initial.iter().map(|(k, v)| (k.to_vec(), *v)).collect();
            let forked_mem = check(initial.fork(), &rows, &after);
            assert_eq!(
                borsh::from_slice::<OrderedMap<u16>>(&borsh::to_vec(&forked_mem).unwrap()).unwrap(),
                forked_mem
            );
            let bytes = borsh::to_vec(&initial).unwrap();
            let layered = borsh::from_slice::<OrderedMap<u16>>(&bytes).unwrap();
            let changed = check(layered, &rows, &after);
            let changed_rows: Vec<_> = changed.iter().map(|(k, v)| (k.to_vec(), *v)).collect();
            let forked_layered = check(changed.fork(), &changed_rows, &before);
            assert_eq!(
                borsh::from_slice::<OrderedMap<u16>>(&borsh::to_vec(&forked_layered).unwrap()).unwrap(),
                forked_layered
            );
            let reopened = borsh::from_slice::<OrderedMap<u16>>(&borsh::to_vec(&changed).unwrap()).unwrap();
            assert_eq!(reopened, changed);
        }
    }

    #[test]
    fn table_decoder_rejects_duplicates_and_reversed_keys() {
        for keys in [[b"a", b"a"], [b"b", b"a"]] {
            let rows = keys.map(|k| (k.to_vec(), 1u16)).to_vec();
            let bytes = borsh::to_vec(&rows).unwrap();
            assert!(borsh::from_slice::<OrderedMap<u16>>(&bytes).is_err());
        }
    }

    #[test]
    fn neighboring_keys_and_overwrites() {
        let ops = [
            (0, vec![255], 1),
            (0, vec![1], 2),
            (1, vec![], 3),
            (0, vec![1, 0], 4),
            (0, vec![1], 5),
            (1, vec![1], 6),
            (3, vec![0, 255], 0),
            (2, vec![1], 0),
            (2, vec![1], 0),
            (3, vec![255, 0], 0),
            (2, vec![1, 0], 0),
            (2, vec![255], 0),
            (2, vec![], 0),
        ];
        check(MemoryMap::default(), &[], &ops);
    }
}

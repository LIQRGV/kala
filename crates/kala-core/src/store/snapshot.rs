//! Checkpoint table segments store ordered (length-prefixed key, value) rows.
//! Reopening reads their keys into a contiguous immutable byte array. Its row
//! offsets support binary search, and sharing the base keeps preview clones
//! small. Only keys changed after opening occupy the mutable B-tree overlay.
use super::{MemoryMap, OrderedKv};
use borsh::{BorshDeserialize, BorshSerialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::ops::Bound;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(crate) enum SnapshotMap<V> {
    Memory(MemoryMap<V>),
    Layered {
        base: Arc<Table<V>>,
        changes: BTreeMap<Vec<u8>, Option<V>>,
        len: usize,
    },
}

#[derive(Debug)]
pub(crate) struct Table<V> {
    keys: Vec<u8>,
    rows: Vec<(usize, V)>,
}

impl<V> Table<V> {
    fn row(&self, i: usize) -> Option<(&[u8], &V)> {
        let (start, value) = self.rows.get(i)?;
        let end = self.rows.get(i + 1).map_or(self.keys.len(), |r| r.0);
        Some((&self.keys[*start..end], value))
    }

    fn seek(&self, lower: Bound<&[u8]>) -> usize {
        let key = match lower {
            Bound::Unbounded => return 0,
            Bound::Included(key) | Bound::Excluded(key) => key,
        };
        let (mut lo, mut hi) = (0, self.rows.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let ordering = self.row(mid).expect("midpoint inside table").0.cmp(key);
            if ordering.is_lt() || (ordering.is_eq() && matches!(lower, Bound::Excluded(_))) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn get(&self, key: &[u8]) -> Option<&V> {
        self.row(self.seek(Bound::Included(key)))
            .filter(|(k, _)| *k == key)
            .map(|(_, v)| v)
    }
}

impl<V> Default for SnapshotMap<V> {
    fn default() -> Self {
        Self::Memory(MemoryMap::default())
    }
}

impl<V> SnapshotMap<V> {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

impl<V: Clone> OrderedKv for SnapshotMap<V> {
    type Value = V;

    fn len(&self) -> usize {
        match self {
            Self::Memory(m) => m.len(),
            Self::Layered { len, .. } => *len,
        }
    }

    fn get(&self, key: &[u8]) -> Option<&V> {
        match self {
            Self::Memory(m) => m.get(key),
            Self::Layered { base, changes, .. } => match changes.get(key) {
                Some(change) => change.as_ref(),
                None => base.get(key),
            },
        }
    }

    fn insert(&mut self, key: Vec<u8>, value: V) -> Option<V> {
        match self {
            Self::Memory(m) => m.insert(key, value),
            Self::Layered { base, changes, len } => {
                use std::collections::btree_map::Entry;
                let old = match changes.entry(key) {
                    Entry::Occupied(mut e) => e.insert(Some(value)),
                    Entry::Vacant(e) => {
                        let old = base.get(e.key()).cloned();
                        e.insert(Some(value));
                        old
                    }
                };
                *len += usize::from(old.is_none());
                old
            }
        }
    }

    fn set(&mut self, key: &[u8], value: V) {
        match self {
            Self::Memory(m) => m.set(key, value),
            Self::Layered { changes, len, .. } => match changes.get_mut(key) {
                Some(change) => {
                    *len += usize::from(change.replace(value).is_none());
                }
                None => {
                    self.insert(key.to_vec(), value);
                }
            },
        }
    }

    fn remove(&mut self, key: &[u8]) -> Option<V> {
        match self {
            Self::Memory(m) => m.remove(key),
            Self::Layered { base, changes, len } => {
                let old = if let Some(original) = base.get(key) {
                    match changes.get_mut(key) {
                        Some(change) => change.take(),
                        None => {
                            changes.insert(key.to_vec(), None);
                            Some(original.clone())
                        }
                    }
                } else {
                    changes.remove(key).flatten()
                };
                *len -= usize::from(old.is_some());
                old
            }
        }
    }

    fn scan<'m>(
        &'m self,
        lower: Bound<&[u8]>,
    ) -> impl Iterator<Item = (&'m [u8], &'m V)> + use<'m, V> {
        match self {
            Self::Memory(m) => Scan::Memory(m.scan(lower)),
            Self::Layered { base, changes, .. } => {
                let mut i = base.seek(lower);
                let mut changes = changes
                    .range::<[u8], _>((lower, Bound::Unbounded))
                    .peekable();
                Scan::Layered(std::iter::from_fn(move || {
                    loop {
                        let disk = base.row(i);
                        let change = changes.peek();
                        let order = match (disk, change) {
                            (Some((key, _)), Some((changed, _))) => key.cmp(changed),
                            (Some(_), None) => Ordering::Less,
                            (None, Some(_)) => Ordering::Greater,
                            (None, None) => return None,
                        };
                        if order != Ordering::Greater {
                            i += 1
                        }
                        if order == Ordering::Less {
                            return disk;
                        }
                        let (k, value) = changes.next().expect("peeked overlay row");
                        if let Some(v) = value {
                            return Some((k.as_slice(), v));
                        }
                    }
                }))
            }
        }
    }
}

// Both arms remain statically dispatched, including the memory-only case.
enum Scan<A, B> {
    Memory(A),
    Layered(B),
}

impl<T, A: Iterator<Item = T>, B: Iterator<Item = T>> Iterator for Scan<A, B> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        match self {
            Self::Memory(a) => a.next(),
            Self::Layered(b) => b.next(),
        }
    }
}

impl<V: Clone + PartialEq> PartialEq for SnapshotMap<V> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<V: Clone + Eq> Eq for SnapshotMap<V> {}

impl<V> FromIterator<(Vec<u8>, V)> for SnapshotMap<V> {
    fn from_iter<I: IntoIterator<Item = (Vec<u8>, V)>>(iter: I) -> Self {
        Self::Memory(iter.into_iter().collect())
    }
}

impl<V: Clone + BorshSerialize> BorshSerialize for SnapshotMap<V> {
    fn serialize<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        let count = u32::try_from(self.len()).map_err(|_| io::ErrorKind::InvalidData)?;
        count.serialize(writer)?;
        for (key, value) in self.iter() {
            key.serialize(writer)?;
            value.serialize(writer)?;
        }
        Ok(())
    }
}

impl<V: BorshDeserialize> BorshDeserialize for SnapshotMap<V> {
    fn deserialize_reader<R: Read>(reader: &mut R) -> io::Result<Self> {
        let count = u32::deserialize_reader(reader)? as usize;
        let mut table = Table {
            keys: Vec::new(),
            rows: Vec::new(),
        };
        for _ in 0..count {
            let len = u32::deserialize_reader(reader)? as usize;
            let start = table.keys.len();
            // A key's encoded length must fit a transaction entry plus the
            // fixed index fields. Malformed cache lengths cannot reserve
            // arbitrarily large buffers before the first read.
            if len > crate::log::MAX_ENTRY_BYTES + 128 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            table
                .keys
                .try_reserve(len)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            table.keys.resize(start + len, 0);
            reader.read_exact(&mut table.keys[start..])?;
            if let Some((last, _)) = table.rows.last()
                && table.keys[*last..start] >= table.keys[start..]
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "checkpoint keys out of order",
                ));
            }
            table.rows.push((start, V::deserialize_reader(reader)?));
        }
        Ok(Self::Layered {
            base: Arc::new(table),
            changes: BTreeMap::new(),
            len: count,
        })
    }
}

#[cfg(any(test, feature = "test-hooks"))]
impl<V: Clone> SnapshotMap<V> {
    pub(crate) fn keys(&self) -> impl Iterator<Item = &[u8]> {
        self.iter().map(|(k, _)| k)
    }

    /// Whether both maps read the same immutable base table allocation.
    pub(crate) fn shares_base_with(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Layered { base: a, .. }, Self::Layered { base: b, .. }) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

#[cfg(test)]
impl<V: Clone> SnapshotMap<V> {
    pub(crate) fn clear(&mut self) {
        *self = Self::new();
    }

    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        if let Self::Layered { .. } = self {
            *self = self.iter().map(|(k, v)| (k.to_vec(), v.clone())).collect();
        }
        let Self::Memory(map) = self else {
            unreachable!()
        };
        map.0.values_mut()
    }
}

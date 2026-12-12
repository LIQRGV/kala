//! Hash tables that only gain or replace keys, split into an immutable base
//! and the rows one handle added. A table decoded from a checkpoint becomes
//! the base; cloning shares it, so several handles on one checkpoint keep a
//! single copy and each pays only for what it wrote since. Forking freezes
//! the current own rows behind an `Arc` so detached snapshots copy nothing up front.
//!
//! The serialized form is the standard library table's: rows sorted by key.
//! A table rebuilt from the journal and one layered over a base therefore
//! encode identically.
use borsh::{BorshDeserialize, BorshSerialize};
use std::borrow::Borrow;
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hash};
use std::io::{self, Read, Write};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(crate) struct GrownMap<K, V, S = RandomState> {
    base: Option<Arc<HashMap<K, V, S>>>,
    frozen: Option<Arc<HashMap<K, V, S>>>,
    own: Arc<HashMap<K, V, S>>,
    base_len: usize,
    /// Keys of `own` that replace a base or frozen row: counted once in `len`.
    replaced: usize,
}

impl<K, V, S: Default> Default for GrownMap<K, V, S> {
    fn default() -> Self {
        Self {
            base: None,
            frozen: None,
            own: Arc::new(HashMap::default()),
            base_len: 0,
            replaced: 0,
        }
    }
}

impl<K: Eq + Hash, V, S: BuildHasher> GrownMap<K, V, S> {
    /// A map whose every row is the shared, immutable `base`.
    pub(crate) fn over(base: HashMap<K, V, S>) -> Self
    where
        S: Default,
    {
        let base_len = base.len();
        Self {
            base: Some(Arc::new(base)),
            base_len,
            ..Self::default()
        }
    }

    fn base_get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.base.as_ref()?.get(key)
    }

    fn frozen_get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.frozen.as_ref()?.get(key)
    }

    pub(crate) fn len(&self) -> usize {
        self.base_len + self.own.len() - self.replaced
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.own
            .get(key)
            .or_else(|| self.frozen_get(key))
            .or_else(|| self.base_get(key))
    }

    pub(crate) fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.get(key).is_some()
    }

    /// Stores `value` at `key`, replacing what is there. A row equal to the
    /// underlying shared layers' costs nothing.
    pub(crate) fn insert(&mut self, key: K, value: V)
    where
        K: Clone,
        V: PartialEq + Clone,
        S: Clone,
    {
        if !self.own.contains_key(&key)
            && let Some(shared) = self.frozen_get(&key).or_else(|| self.base_get(&key))
        {
            if *shared == value {
                return;
            }
            self.replaced += 1;
        }
        Arc::make_mut(&mut self.own).insert(key, value);
    }

    /// Freezes the current table behind immutable `Arc` layers so a detached
    /// snapshot starts with an empty own map.
    pub(crate) fn fork(&self) -> Self
    where
        K: Clone,
        V: Clone,
        S: Default + Clone,
    {
        if self.frozen.is_none() {
            if self.base.is_none() {
                return Self {
                    base: Some(Arc::clone(&self.own)),
                    frozen: None,
                    own: Arc::new(HashMap::with_hasher(S::default())),
                    base_len: self.own.len(),
                    replaced: 0,
                };
            }
            return Self {
                base: self.base.clone(),
                frozen: (!self.own.is_empty()).then(|| Arc::clone(&self.own)),
                own: Arc::new(HashMap::with_hasher(S::default())),
                base_len: self.len(),
                replaced: 0,
            };
        }
        if self.own.is_empty() {
            return self.clone();
        }
        let mut combined = self
            .frozen
            .as_ref()
            .map(|f| (**f).clone())
            .unwrap_or_default();
        for (k, v) in self.own.iter() {
            combined.insert(k.clone(), v.clone());
        }
        Self {
            base: self.base.clone(),
            frozen: Some(Arc::new(combined)),
            own: Arc::new(HashMap::with_hasher(S::default())),
            base_len: self.len(),
            replaced: 0,
        }
    }

    /// Every row once, in no particular order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        let frozen = self
            .frozen
            .iter()
            .flat_map(|f| f.iter())
            .filter(|(k, _)| !self.own.contains_key(*k));
        let shared = self.base.iter().flat_map(|b| b.iter()).filter(|(k, _)| {
            (self.replaced == 0 && self.frozen.is_none())
                || (!self.own.contains_key(*k)
                    && !self.frozen.as_ref().is_some_and(|f| f.contains_key(*k)))
        });
        self.own.iter().chain(frozen).chain(shared)
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(k, _)| k)
    }

    /// Whether both maps read the same immutable base allocation.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn shares_base_with(&self, other: &Self) -> bool {
        match (&self.base, &other.base) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// Whether a checkpoint supplied rows to this map.
    #[cfg(feature = "test-hooks")]
    pub(crate) fn has_base(&self) -> bool {
        self.base.is_some()
    }
}

impl<K, V, S> Extend<(K, V)> for GrownMap<K, V, S>
where
    K: Eq + Hash + Clone,
    V: PartialEq + Clone,
    S: BuildHasher + Clone,
{
    fn extend<I: IntoIterator<Item = (K, V)>>(&mut self, rows: I) {
        for (key, value) in rows {
            self.insert(key, value);
        }
    }
}

impl<K, V, S> BorshSerialize for GrownMap<K, V, S>
where
    K: BorshSerialize + Ord + Eq + Hash,
    V: BorshSerialize,
    S: BuildHasher,
{
    fn serialize<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        let mut rows: Vec<_> = self.iter().collect();
        rows.sort_unstable_by_key(|(key, _)| *key);
        u32::try_from(rows.len())
            .map_err(|_| io::ErrorKind::InvalidData)?
            .serialize(writer)?;
        for (key, value) in rows {
            key.serialize(writer)?;
            value.serialize(writer)?;
        }
        Ok(())
    }
}

impl<K, V, S> BorshDeserialize for GrownMap<K, V, S>
where
    K: BorshDeserialize + Eq + Hash + Ord,
    V: BorshDeserialize,
    S: BuildHasher + Default,
{
    fn deserialize_reader<R: Read>(reader: &mut R) -> io::Result<Self> {
        HashMap::<K, V, S>::deserialize_reader(reader).map(Self::over)
    }
}

/// A [`GrownMap`] of keys alone.
#[derive(Debug, Clone)]
pub(crate) struct GrownSet<T, S = RandomState>(GrownMap<T, (), S>);

impl<T, S: Default> Default for GrownSet<T, S> {
    fn default() -> Self {
        Self(GrownMap::default())
    }
}

impl<T: Eq + Hash, S: BuildHasher> GrownSet<T, S> {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn contains<Q>(&self, item: &Q) -> bool
    where
        T: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.0.contains_key(item)
    }

    pub(crate) fn insert(&mut self, item: T)
    where
        T: Clone,
        S: Clone,
    {
        self.0.insert(item, ());
    }

    pub(crate) fn fork(&self) -> Self
    where
        T: Clone,
        S: Default + Clone,
    {
        Self(self.0.fork())
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> {
        self.0.keys()
    }

    #[cfg(feature = "test-hooks")]
    pub(crate) fn shares_base_with(&self, other: &Self) -> bool {
        self.0.shares_base_with(&other.0)
    }

    #[cfg(feature = "test-hooks")]
    pub(crate) fn has_base(&self) -> bool {
        self.0.has_base()
    }
}

// A set and a map to `()` have the same wire form: the unit encodes nothing.
impl<T, S> BorshSerialize for GrownSet<T, S>
where
    T: BorshSerialize + Ord + Eq + Hash,
    S: BuildHasher,
{
    fn serialize<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        self.0.serialize(writer)
    }
}

impl<T, S> BorshDeserialize for GrownSet<T, S>
where
    T: BorshDeserialize + Eq + Hash + Ord,
    S: BuildHasher + Default,
{
    fn deserialize_reader<R: Read>(reader: &mut R) -> io::Result<Self> {
        let count = u32::deserialize_reader(reader)? as usize;
        let mut rows = HashMap::with_hasher(S::default());
        for _ in 0..count {
            rows.insert(T::deserialize_reader(reader)?, ());
        }
        Ok(Self(GrownMap::over(rows)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::{BTreeMap, HashSet};

    fn reopened(map: &GrownMap<u8, u16>) -> GrownMap<u8, u16> {
        borsh::from_slice(&borsh::to_vec(map).unwrap()).unwrap()
    }

    proptest! {
        // Rows written before and after a checkpoint read like one table.
        #[test]
        fn layered_map_matches_a_plain_table(
            before in prop::collection::vec((0u8..24, 0u16..4), 0..40),
            after in prop::collection::vec((0u8..24, 0u16..4), 0..40),
        ) {
            let mut model = BTreeMap::new();
            let mut map = GrownMap::<u8, u16>::default();
            for (k, v) in before {
                map.insert(k, v);
                model.insert(k, v);
            }
            let mut map = reopened(&map);
            let sibling = map.clone();
            let frozen = model.clone();
            for (k, v) in after.iter().copied() {
                map.insert(k, v);
                model.insert(k, v);
                prop_assert_eq!(map.get(&k), Some(&v));
            }
            prop_assert_eq!(map.len(), model.len());
            prop_assert_eq!(map.is_empty(), model.is_empty());
            let rows: BTreeMap<_, _> = map.iter().map(|(k, v)| (*k, *v)).collect();
            prop_assert_eq!(map.iter().count(), model.len());
            prop_assert_eq!(&rows, &model);
            for k in 0..24 {
                prop_assert_eq!(map.get(&k), model.get(&k));
                prop_assert_eq!(map.contains_key(&k), model.contains_key(&k));
            }
            // The wire form is the standard table's, whatever the layering.
            let plain: HashMap<u8, u16> = model.clone().into_iter().collect();
            prop_assert_eq!(borsh::to_vec(&map).unwrap(), borsh::to_vec(&plain).unwrap());
            // The other handle on the base saw none of it.
            prop_assert!(sibling.shares_base_with(&map));
            let untouched: BTreeMap<_, _> = sibling.iter().map(|(k, v)| (*k, *v)).collect();
            prop_assert_eq!(untouched, frozen);

            // Forking freezes own changes and isolates subsequent mutations.
            let mut forked = map.fork();
            let mut forked_model = model.clone();
            for (k, v) in after {
                forked.insert(k.wrapping_add(1), v.wrapping_add(1));
                forked_model.insert(k.wrapping_add(1), v.wrapping_add(1));
            }
            prop_assert_eq!(forked.len(), forked_model.len());
            let got_forked: BTreeMap<_, _> = forked.iter().map(|(k, v)| (*k, *v)).collect();
            prop_assert_eq!(got_forked, forked_model);
            let unchanged_parent: BTreeMap<_, _> = map.iter().map(|(k, v)| (*k, *v)).collect();
            prop_assert_eq!(unchanged_parent, model);
        }

        #[test]
        fn layered_set_matches_a_plain_set(
            before in prop::collection::vec(0u8..24, 0..40),
            after in prop::collection::vec(0u8..24, 0..40),
        ) {
            let mut set = GrownSet::<u8>::default();
            before.iter().for_each(|n| set.insert(*n));
            let bytes = borsh::to_vec(&set).unwrap();
            let mut set: GrownSet<u8> = borsh::from_slice(&bytes).unwrap();
            after.iter().for_each(|n| set.insert(*n));
            let model: HashSet<u8> = before.into_iter().chain(after).collect();
            prop_assert_eq!(set.len(), model.len());
            prop_assert_eq!(set.iter().copied().collect::<HashSet<_>>(), model.clone());
            prop_assert!((0..24).all(|n| set.contains(&n) == model.contains(&n)));
            prop_assert_eq!(borsh::to_vec(&set).unwrap(), borsh::to_vec(&model).unwrap());
        }
    }

    #[test]
    fn a_row_equal_to_the_base_is_not_copied() {
        let mut map = GrownMap::<u8, u16>::default();
        map.insert(1, 10);
        let mut map = reopened(&map);
        map.insert(1, 10);
        assert!(map.own.is_empty());
        map.insert(1, 11);
        map.insert(1, 12);
        assert_eq!((map.len(), map.replaced, map.get(&1)), (1, 1, Some(&12)));
    }

    #[test]
    fn unrelated_maps_share_nothing() {
        let a = reopened(&GrownMap::default());
        assert!(!a.shares_base_with(&reopened(&GrownMap::default())));
        assert!(!GrownMap::<u8, u16>::default().shares_base_with(&GrownMap::default()));
    }
}

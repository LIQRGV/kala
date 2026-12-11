//! An append-only sequence split into an immutable prefix and one handle's
//! own tail. A sequence decoded from a checkpoint becomes the prefix;
//! cloning shares it, so handles on one checkpoint keep a single copy of
//! the history it covers and each holds only what it appended since.
//! Forking freezes the current tail behind an `Arc` so detached snapshots
//! copy nothing up front.
use borsh::{BorshDeserialize, BorshSerialize};
use std::io::{self, Read, Write};
use std::ops::Index;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(crate) struct PrefixVec<T> {
    /// `None` until a checkpoint or fork supplies one: a fresh sequence
    /// allocates nothing.
    prefix: Option<Arc<Vec<T>>>,
    frozen: Option<Arc<Vec<T>>>,
    tail: Arc<Vec<T>>,
}

impl<T> Default for PrefixVec<T> {
    fn default() -> Self {
        Self {
            prefix: None,
            frozen: None,
            tail: Arc::new(Vec::new()),
        }
    }
}

impl<T> PrefixVec<T> {
    /// A sequence whose every item is the shared, immutable `prefix`.
    pub(crate) fn over(prefix: Vec<T>) -> Self {
        Self {
            prefix: Some(Arc::new(prefix)),
            frozen: None,
            tail: Arc::new(Vec::new()),
        }
    }

    fn shared(&self) -> &[T] {
        self.prefix.as_ref().map_or(&[], |p| p.as_slice())
    }

    fn frozen_slice(&self) -> &[T] {
        self.frozen.as_ref().map_or(&[], |p| p.as_slice())
    }

    pub(crate) fn len(&self) -> usize {
        self.shared().len() + self.frozen_slice().len() + self.tail.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn get(&self, index: usize) -> Option<&T> {
        let shared = self.shared();
        let Some(rest) = index.checked_sub(shared.len()) else {
            return shared.get(index);
        };
        let frozen = self.frozen_slice();
        match rest.checked_sub(frozen.len()) {
            None => frozen.get(rest),
            Some(own) => self.tail.get(own),
        }
    }

    pub(crate) fn last(&self) -> Option<&T> {
        self.tail
            .last()
            .or_else(|| self.frozen_slice().last())
            .or_else(|| self.shared().last())
    }

    pub(crate) fn push(&mut self, item: T)
    where
        T: Clone,
    {
        Arc::make_mut(&mut self.tail).push(item);
    }

    /// Drops every item. The prefix is released, not changed: other
    /// handles keep reading it.
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> + Clone {
        self.shared()
            .iter()
            .chain(self.frozen_slice())
            .chain(self.tail.iter())
    }

    /// The items from position `start` on (none if it is past the end).
    pub(crate) fn iter_from(&self, start: usize) -> impl Iterator<Item = &T> + Clone {
        let shared = self.shared();
        let frozen = self.frozen_slice();
        let frozen_start = start.saturating_sub(shared.len());
        let tail_start = frozen_start.saturating_sub(frozen.len());
        shared
            .get(start..)
            .unwrap_or_default()
            .iter()
            .chain(frozen.get(frozen_start..).unwrap_or_default())
            .chain(self.tail.get(tail_start..).unwrap_or_default())
    }

    /// The first position whose item fails `in_front`, for a sequence
    /// partitioned by it: a binary search, as on a slice.
    pub(crate) fn partition_point(&self, mut in_front: impl FnMut(&T) -> bool) -> usize {
        let shared = self.shared();
        let split = shared.partition_point(&mut in_front);
        if split < shared.len() {
            return split;
        }
        let frozen = self.frozen_slice();
        let mid = frozen.partition_point(&mut in_front);
        if mid < frozen.len() {
            return split + mid;
        }
        split + mid + self.tail.partition_point(in_front)
    }

    /// Freezes the current tail behind an `Arc` so a detached snapshot starts
    /// with an empty tail and shares all prior items.
    pub(crate) fn fork(&self) -> Self
    where
        T: Clone,
    {
        if self.frozen.is_none() {
            if self.prefix.is_none() {
                return Self {
                    prefix: Some(Arc::clone(&self.tail)),
                    frozen: None,
                    tail: Arc::new(Vec::new()),
                };
            }
            return Self {
                prefix: self.prefix.clone(),
                frozen: (!self.tail.is_empty()).then(|| Arc::clone(&self.tail)),
                tail: Arc::new(Vec::new()),
            };
        }
        if self.tail.is_empty() {
            return self.clone();
        }
        let mut combined = self.frozen_slice().to_vec();
        combined.extend(self.tail.iter().cloned());
        Self {
            prefix: self.prefix.clone(),
            frozen: Some(Arc::new(combined)),
            tail: Arc::new(Vec::new()),
        }
    }

    /// Whether both sequences read the same immutable prefix allocation.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn shares_prefix_with(&self, other: &Self) -> bool {
        match (&self.prefix, &other.prefix) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl<T> Index<usize> for PrefixVec<T> {
    type Output = T;

    fn index(&self, index: usize) -> &T {
        self.get(index).expect("index inside the sequence")
    }
}

impl<T: Clone> Extend<T> for PrefixVec<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, items: I) {
        Arc::make_mut(&mut self.tail).extend(items);
    }
}

impl<T: PartialEq, const N: usize> PartialEq<[T; N]> for PrefixVec<T> {
    fn eq(&self, other: &[T; N]) -> bool {
        self.iter().eq(other)
    }
}

/// Writes `count` items as the standard vector encoding.
fn write_items<'a, T: BorshSerialize + 'a>(
    writer: &mut impl Write,
    count: usize,
    items: impl Iterator<Item = &'a T>,
) -> io::Result<()> {
    u32::try_from(count)
        .map_err(|_| io::ErrorKind::InvalidData)?
        .serialize(writer)?;
    let mut written = 0;
    for item in items {
        item.serialize(writer)?;
        written += 1;
    }
    if written != count {
        return Err(io::Error::other("sequence length changed while encoding"));
    }
    Ok(())
}

// The wire form is a vector's, whatever the split.
impl<T: BorshSerialize> BorshSerialize for PrefixVec<T> {
    fn serialize<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        write_items(writer, self.len(), self.iter())
    }
}

impl<T: BorshDeserialize> BorshDeserialize for PrefixVec<T> {
    fn deserialize_reader<R: Read>(reader: &mut R) -> io::Result<Self> {
        Vec::deserialize_reader(reader).map(Self::over)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        // Any split of a sequence into prefix and tail reads like the whole.
        #[test]
        fn split_sequence_matches_a_vector(
            prefix in prop::collection::vec(0u16..50, 0..20),
            tail in prop::collection::vec(0u16..50, 0..20),
            shared in any::<bool>(),
        ) {
            let mut model = prefix.clone();
            let mut seq = if shared { PrefixVec::over(prefix) } else {
                let mut seq = PrefixVec::default();
                seq.extend(prefix);
                seq
            };
            let sibling = seq.clone();
            let frozen = model.clone();
            let (first, rest) = tail.split_at(tail.len() / 2);
            seq.extend(first.iter().copied());
            rest.iter().for_each(|n| seq.push(*n));
            model.extend(&tail);

            prop_assert_eq!(seq.len(), model.len());
            prop_assert_eq!(seq.is_empty(), model.is_empty());
            prop_assert_eq!(seq.last(), model.last());
            prop_assert!(seq.iter().eq(&model));
            for i in 0..model.len() + 2 {
                prop_assert_eq!(seq.get(i), model.get(i));
                prop_assert!(seq.iter_from(i).eq(model.get(i..).unwrap_or_default()));
            }
            if let Some(i) = model.len().checked_sub(1) {
                prop_assert_eq!(seq[i], model[i]);
            }
            prop_assert_eq!(borsh::to_vec(&seq).unwrap(), borsh::to_vec(&model).unwrap());
            let reopened: PrefixVec<u16> = borsh::from_slice(&borsh::to_vec(&seq).unwrap()).unwrap();
            prop_assert!(reopened.iter().eq(&model) && reopened.tail.is_empty());

            // Appends stay on the handle that made them.
            prop_assert!(sibling.iter().eq(&frozen));
            prop_assert_eq!(sibling.shares_prefix_with(&seq), shared);

            // Forked sequences share prior items and isolate later appends.
            let mut forked = seq.fork();
            forked.push(99);
            prop_assert_eq!(seq.len(), model.len());
            prop_assert_eq!(forked.len(), model.len() + 1);
            prop_assert_eq!(forked.last(), Some(&99));
            prop_assert!(forked.iter().take(model.len()).eq(&model));
        }

        #[test]
        fn partition_point_agrees_with_a_slice_across_the_split(
            mut items in prop::collection::vec(0u16..40, 0..30),
            split in 0usize..31,
            bound in 0u16..41,
        ) {
            items.sort_unstable();
            let split = split.min(items.len());
            let mut seq = PrefixVec::over(items[..split].to_vec());
            seq.extend(items[split..].iter().copied());
            prop_assert_eq!(
                seq.partition_point(|n| *n < bound),
                items.partition_point(|n| *n < bound)
            );
            let forked = seq.fork();
            prop_assert_eq!(
                forked.partition_point(|n| *n < bound),
                items.partition_point(|n| *n < bound)
            );
        }
    }

    #[test]
    fn clearing_releases_the_prefix_without_changing_it() {
        let mut seq = PrefixVec::over(vec![1, 2]);
        let sibling = seq.clone();
        seq.clear();
        seq.push(9);
        assert_eq!(seq, [9]);
        assert_eq!(sibling, [1, 2]);
        assert!(!seq.shares_prefix_with(&sibling));
        assert!(write_items(&mut Vec::new(), 3, sibling.iter()).is_err());
    }
}

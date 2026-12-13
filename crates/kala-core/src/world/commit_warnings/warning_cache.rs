//! Interval candidates for successive edits to directed cardinality-one sides.
use super::WarningScope;
use crate::id::{AttrId, EntityId};
use crate::key;
use crate::overlap::{Interval, Overlap, Side, Warnings, value_intervals};
use crate::tick::Tick;
use crate::value::{Value, ValueType};
use crate::world::{Change, TxId, World};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

/// The intervals of one `(entity, attr)` forward side at the handle's
/// latest canon.
#[derive(Debug)]
pub(in crate::world) struct WarningCache {
    entity: EntityId,
    attr: AttrId,
    intervals: BTreeMap<EntityId, Vec<Interval>>,
    finite: BTreeMap<(Tick, EntityId), Tick>,
    longest: u64,
    open: BTreeSet<(Tick, EntityId)>,
    /// How many intervals this side holds: its share of the handle's allowance.
    size: usize,
}

/// One outcome of looking a side up in the handle's cache, counted for tests.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WarningCachePath {
    /// The side's intervals were cached at the current canon.
    Hit,
    /// The side's history was read to build its intervals.
    Miss,
    /// A committed fact changed a cached side, which was dropped.
    Touched,
    /// A side was dropped to keep the cache within its allowance.
    Evicted,
    /// Every side was dropped: the canon moved without this handle's commit
    /// path (another handle's commits, a replay) or the schema changed.
    Cleared,
}

#[cfg(any(test, feature = "test-hooks"))]
impl WarningCachePath {
    /// How often this thread has taken the path.
    pub fn count(self) -> u64 {
        COUNTS.with(|c| c[self as usize].get())
    }
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    static COUNTS: [std::cell::Cell<u64>; 5] = const { [const { std::cell::Cell::new(0) }; 5] };
}

/// Counts `path` for tests; nothing in an ordinary build.
#[inline]
fn note(path: WarningCachePath) {
    #[cfg(any(test, feature = "test-hooks"))]
    COUNTS.with(|c| c[path as usize].set(c[path as usize].get() + 1));
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = path;
}

/// The cached sides of one handle, least recently used first. Every entry
/// describes the same canon: the handle's latest when its own commit path
/// last ran. An entry leaves when a committed fact touches its side, so the
/// rest stay exact across commits that edit other sides.
#[derive(Debug)]
pub(in crate::world) struct WarningCaches {
    canon: TxId,
    sides: Vec<WarningCache>,
}

impl Default for WarningCaches {
    fn default() -> Self {
        Self {
            canon: TxId(0),
            sides: Vec::new(),
        }
    }
}

impl WarningCaches {
    /// The most sides kept.
    const MAX_SIDES: usize = 8;
    /// The most intervals kept across all sides: about 4 MiB at roughly 96
    /// bytes an interval over its three maps. The side used last is kept
    /// whatever its size, as the single-side cache was.
    const MAX_INTERVALS: usize = 4 * 1024 * 1024 / 96;

    /// Removes and returns the side's entry if it describes `canon`.
    fn take(&mut self, entity: EntityId, attr: AttrId, canon: TxId) -> Option<Box<WarningCache>> {
        if self.canon != canon {
            self.clear();
            return None;
        }
        let at = self
            .sides
            .iter()
            .position(|c| (c.entity, c.attr) == (entity, attr))?;
        Some(Box::new(self.sides.remove(at)))
    }

    /// Returns a side, exact at `canon`, as the most recently used.
    pub(super) fn put(&mut self, side: WarningCache, canon: TxId) {
        if self.canon != canon {
            self.clear();
            self.canon = canon;
        }
        self.sides.push(side);
        while self.sides.len() > 1
            && (self.sides.len() > Self::MAX_SIDES
                || self.sides.iter().map(|c| c.size).sum::<usize>() > Self::MAX_INTERVALS)
        {
            self.sides.remove(0);
            note(WarningCachePath::Evicted);
        }
    }

    /// A fact of `entity.attr` was written to the indexes: its side's
    /// cached intervals no longer describe it.
    pub(in crate::world) fn touch(&mut self, entity: EntityId, attr: AttrId) {
        if self.sides.is_empty() {
            return;
        }
        let before = self.sides.len();
        self.sides.retain(|c| (c.entity, c.attr) != (entity, attr));
        if self.sides.len() != before {
            note(WarningCachePath::Touched);
        }
    }

    /// This handle's commit path moved its canon from `before` to `after`.
    /// The sides the commit left untouched now describe `after`, unless
    /// they were already behind or the commit changed the schema.
    pub(in crate::world) fn committed(&mut self, before: TxId, after: TxId, schema_changed: bool) {
        if schema_changed || self.canon != before {
            self.clear();
        }
        self.canon = after;
    }

    fn clear(&mut self) {
        if !self.sides.is_empty() {
            self.sides.clear();
            note(WarningCachePath::Cleared);
        }
    }
}

impl WarningCache {
    fn replace(&mut self, partner: EntityId, intervals: Vec<Interval>) {
        if let Some(previous) = self.intervals.remove(&partner) {
            self.size -= previous.len();
            for i in previous {
                self.finite.remove(&(i.from, partner));
                self.open.remove(&(i.from, partner));
            }
        }
        for i in &intervals {
            if let Some(end) = i.until {
                self.longest = self.longest.max(end.0.abs_diff(i.from.0));
                self.finite.insert((i.from, partner), end);
            } else {
                self.open.insert((i.from, partner));
            }
        }
        self.size += intervals.len();
        if !intervals.is_empty() {
            self.intervals.insert(partner, intervals);
        }
    }

    fn candidates(&self, spans: &[Interval], ids: &mut BTreeSet<EntityId>) {
        let low_id = EntityId::from_bytes([0; 8]);
        for span in spans {
            // A finite interval crossing this span starts at most longest ticks before it.
            let lower = Tick(span.from.0.saturating_sub_unsigned(self.longest));
            let upper = span
                .until
                .map_or(Bound::Unbounded, |end| Bound::Excluded((end, low_id)));
            for (&(_, id), &end) in self.finite.range((Bound::Included((lower, low_id)), upper)) {
                if end > span.from {
                    ids.insert(id);
                }
            }
            ids.extend(
                self.open
                    .range((Bound::Unbounded, upper))
                    .map(|&(_, id)| id),
            );
        }
    }

    pub(super) fn start(world: &mut World, scope: &WarningScope) -> Option<(Box<Self>, EntityId)> {
        let WarningScope::Sides(sides) = scope else {
            return None;
        };
        let view = world.at_canon(world.latest_tx());
        let mut checked = sides
            .iter()
            .filter(|side| view.is_checked(side.side.1, side.side.2));
        let side = checked.next()?;
        let (entity, attr, direction) = side.side;
        if checked.next().is_some()
            || direction != Side::Forward
            || world.catalog.is_bidirectional(attr)
            || view.definition(attr)?.value_type != ValueType::Ref
        {
            return None;
        }
        let [bytes] = side.values.as_slice() else {
            return None;
        };
        let Value::Ref(partner) = Value::decode(bytes).ok()? else {
            return None;
        };
        let canon = world.latest_tx();
        if let Some(cache) = world.warning_cache.take(entity, attr, canon) {
            note(WarningCachePath::Hit);
            return Some((cache, partner));
        }
        note(WarningCachePath::Miss);
        let view = world.at_canon(canon);
        let mut cache = Box::new(Self {
            entity,
            attr,
            intervals: Default::default(),
            finite: Default::default(),
            longest: 0,
            open: Default::default(),
            size: 0,
        });
        for (value, intervals) in view.warning_intervals(entity, attr, direction) {
            if let Value::Ref(id) = value {
                cache.replace(id, intervals);
            }
        }
        Some((cache, partner))
    }

    pub(super) fn finish(&mut self, world: &World, partner: EntityId) -> Warnings {
        let value = Value::Ref(partner);
        let bytes = value.encode().expect("valid ref");
        let prefix = key::e_value_prefix(self.entity, self.attr, &bytes);
        let view = world.at_canon(world.latest_tx());
        let changes: Vec<_> = view
            .e_current(&prefix)
            .into_iter()
            .rev()
            .map(|(tick, _, op, precision)| Change {
                tick,
                op,
                precision,
                value: value.clone(),
            })
            .collect();
        let next = value_intervals(&changes)
            .pop()
            .map(|(_, i)| i)
            .unwrap_or_default();
        let mut ids = BTreeSet::from([partner]);
        if let Some(old) = self.intervals.get(&partner) {
            self.candidates(old, &mut ids);
        }
        self.candidates(&next, &mut ids);
        let snapshot = |c: &Self| {
            ids.iter()
                .filter_map(|id| c.intervals.get(id).map(|i| (Value::Ref(*id), i.clone())))
                .collect::<Vec<_>>()
        };
        let before = snapshot(self);
        self.replace(partner, next);
        let after = snapshot(self);
        let mut warnings = Warnings::default();
        crate::overlap::diff_intervals(
            &before,
            &after,
            Some(&[bytes]),
            |introduced, a, b, during| {
                warnings.push(introduced, || Overlap {
                    entity: self.entity,
                    attr: world.attr_name(self.attr).unwrap_or_default().to_owned(),
                    side: Side::Forward,
                    a: a.clone(),
                    b: b.clone(),
                    during,
                });
            },
        );
        warnings
    }
}

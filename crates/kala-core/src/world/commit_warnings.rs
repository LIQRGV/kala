//! Determine which cardinality overlaps a commit introduced or resolved.

mod warning_cache;
use super::catalog::Catalog;
use super::schema_ops::OrderedEntry;
use super::txn::Txn;
use super::{FactDef, World};
use crate::id::{AttrId, EntityId};
use crate::overlap::{Interval, Overlap, Side, Warnings};
use crate::schema::{Cardinality, Kind, SchemaEdit};
use crate::value::Value;
use std::collections::BTreeMap;
#[cfg(feature = "test-hooks")]
pub use warning_cache::WarningCachePath;
pub(super) use warning_cache::{WarningCache, WarningCaches};

/// Warning state captured before publication and compared after the log append.
pub(super) enum CapturedWarnings {
    All(OverlapsBefore),
    Partner(Box<WarningCache>, EntityId),
}

impl CapturedWarnings {
    pub(super) fn capture(scope: WarningScope, world: &mut World, schema_changed: bool) -> Self {
        if !schema_changed && let Some((cache, partner)) = WarningCache::start(world, &scope) {
            return Self::Partner(cache, partner);
        }
        Self::All(OverlapsBefore::capture(scope, world))
    }

    pub(super) fn warnings(self, world: &mut World) -> Warnings {
        match self {
            Self::All(before) => before.warnings(world),
            Self::Partner(mut cache, partner) => {
                let warnings = cache.finish(world, partner);
                world.warning_cache.put(*cache, world.latest_tx());
                warnings
            }
        }
    }
}

impl Txn<'_> {
    /// Whether this transaction's staged schema edits can change overlap
    /// warnings on sides no staged fact touches.
    pub(super) fn overlap_schema_changed(&self) -> bool {
        self.s.schema.schema_before.as_ref().is_some_and(|before| {
            before.changes_overlaps(&self.world.catalog)
                || self
                    .s
                    .staging
                    .order
                    .iter()
                    .any(|e| matches!(e, OrderedEntry::Schema(SchemaEdit::Migration { .. })))
        })
    }

    /// Which overlap checks this commit's warnings compare before and
    /// after. Read while the transaction's schema edits are still applied.
    pub(super) fn warning_scope(&self, warn: bool) -> WarningScope {
        if !warn {
            return WarningScope::Off;
        }
        // Only a schema edit that can change overlaps on sides no staged fact
        // touches (a relabel, rename or migration) needs the whole-world scan;
        // new declarations, node types, deprecations and settings keep the
        // touched-sides diff, which costs what the transaction wrote.
        if self.overlap_schema_changed() {
            return WarningScope::World;
        }
        // Touched sides are named and oriented with this transaction's schema
        // applied, so facts on an attribute it declares can be sorted; that
        // schema is the one `after` reads.
        WarningScope::Sides(
            self.world
                .catalog
                .touched_side_values(self.s.staging.entries.iter().map(|e| e.key_and_mark().0)),
        )
    }
}

/// One `(entity, attr, side)` check a commit touches, with the values
/// (encoded, ascending, deduplicated) whose intervals it may change there.
#[derive(Debug)]
pub(super) struct TouchedSide {
    side: (EntityId, AttrId, Side),
    values: Vec<Vec<u8>>,
}

/// Which overlap checks a commit's write warnings compare before and after
/// it is applied.
#[derive(Debug)]
pub(super) enum WarningScope {
    /// No warnings ([`Txn::commit_quiet`]).
    Off,
    /// The sides the transaction's entries touch, with the values they
    /// change there: costs what the transaction wrote.
    Sides(Vec<TouchedSide>),
    /// Every attribute's overlaps: a schema edit may have changed overlaps
    /// on sides no staged fact touches.
    World,
}

type WarningKey = (EntityId, AttrId, u8);
type WarningIntervals = Vec<(Value, Vec<Interval>)>;
type WarningSnapshot = BTreeMap<WarningKey, WarningIntervals>;
impl WarningScope {
    pub(super) fn intervals(&self, world: &World) -> WarningSnapshot {
        let view = world.at_canon(world.latest_tx());
        let mut snapshot = BTreeMap::new();
        let mut capture = |entity, attr, side| {
            let intervals = view.warning_intervals(entity, attr, side);
            // An overlap needs two values, so a side with fewer forms no pair
            // in this snapshot and the before/after diff is the same without
            // it (a side that grows from one value to two is compared against
            // an empty "before", where the single value had no pair either).
            // Not keeping it matters for the world scope, which would
            // otherwise hold every entity's decoded values (large unindexed
            // strings included) twice.
            if intervals.len() >= 2 {
                snapshot.insert((entity, attr, u8::from(side == Side::Reverse)), intervals);
            }
        };
        match self {
            Self::Off => {}
            Self::Sides(sides) => {
                for touched in sides {
                    let (e, a, s) = touched.side;
                    capture(e, a, s);
                }
            }
            Self::World => {
                for entity in world.catalog.defined_ids() {
                    for (i, def) in world.catalog.attributes.iter().enumerate() {
                        if def.kind != Kind::State {
                            continue;
                        }
                        let attr = AttrId(i as u32);
                        if def.cardinality == Cardinality::One {
                            capture(entity, attr, Side::Forward);
                        }
                        if def.reverse_cardinality == Some(Cardinality::One) {
                            capture(entity, attr, Side::Reverse);
                        }
                    }
                }
            }
        }
        snapshot
    }
}

/// Keep value intervals, never overlap pairs. Snapshot memory is linear in
/// history; the only overlap allocations are the capped result lists.
pub(super) struct OverlapsBefore {
    scope: WarningScope,
    intervals: WarningSnapshot,
}
impl OverlapsBefore {
    pub(super) fn capture(scope: WarningScope, world: &World) -> Self {
        Self {
            intervals: scope.intervals(world),
            scope,
        }
    }
    pub(super) fn warnings(self, world: &World) -> Warnings {
        let after = self.scope.intervals(world);
        let touched: BTreeMap<_, _> = match &self.scope {
            WarningScope::Sides(sides) => sides
                .iter()
                .map(|t| {
                    let (e, a, s) = t.side;
                    ((e, a, u8::from(s == Side::Reverse)), t.values.as_slice())
                })
                .collect(),
            _ => BTreeMap::new(),
        };
        let mut keys: Vec<_> = self.intervals.keys().chain(after.keys()).copied().collect();
        keys.sort_unstable();
        keys.dedup();
        // Names are the latest namespace even for resolved warnings after rename.
        keys.sort_by(|a, b| {
            (a.0, world.attr_name(a.1), a.2).cmp(&(b.0, world.attr_name(b.1), b.2))
        });
        let mut warnings = Warnings::default();
        for key @ (entity, attr, side) in keys {
            let old = self
                .intervals
                .get(&key)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let new = after.get(&key).map(Vec::as_slice).unwrap_or_default();
            crate::overlap::diff_intervals(
                old,
                new,
                touched.get(&key).copied(),
                |introduced, a, b, during| {
                    warnings.push(introduced, || Overlap {
                        entity,
                        attr: world.attr_name(attr).unwrap_or_default().to_owned(),
                        side: if side == 0 {
                            Side::Forward
                        } else {
                            Side::Reverse
                        },
                        a: a.clone(),
                        b: b.clone(),
                        during,
                    });
                },
            );
        }
        warnings
    }
}

/// The overlap checks a commit touches: which `(entity, attr, side)` checks
/// a set of written keys can change. Decided by the schema alone.
impl Catalog {
    /// The `(entity, attr, side)` overlap checks the stored entries at the
    /// keys `facts` can change (write warnings): the fact's entity
    /// (Forward), for a `ref` fact its target (Reverse), and for a
    /// bidirectional one also the target's Forward side (its partners
    /// include the entity). A value-moving correction lists both its old
    /// and its new key, so both targets are covered. Sorted by `(entity,
    /// attr name, side)` with Forward first, deduplicated: the order the
    /// warnings are reported in. Cost: proportional to the entries, not the
    /// world.
    pub(super) fn touched_sides<'f>(
        &self,
        facts: impl Iterator<Item = &'f FactDef>,
    ) -> Vec<(EntityId, AttrId, Side)> {
        let mut touched = Vec::new();
        for f in facts {
            self.sides_of(f, |side, _| touched.push(side));
        }
        self.sort_sides(&mut touched, |s| *s);
        touched.dedup();
        touched
    }

    /// [`Catalog::touched_sides`], each side with the values the entries
    /// change on it (their encodings, ascending and deduplicated): on the
    /// entity's Forward side the fact's value, on the target's Reverse (and
    /// bidirectional Forward) side `Ref(entity)`. Only those values'
    /// intervals can differ before and after the commit.
    fn touched_side_values<'f>(
        &self,
        facts: impl Iterator<Item = &'f FactDef>,
    ) -> Vec<TouchedSide> {
        let mut pairs: Vec<((EntityId, AttrId, Side), Vec<u8>)> = Vec::new();
        for f in facts {
            self.sides_of(f, |side, value| pairs.push((side, value)));
        }
        self.sort_sides(&mut pairs, |p| p.0);
        let mut out: Vec<TouchedSide> = Vec::new();
        for (side, value) in pairs {
            match out.last_mut() {
                Some(last) if last.side == side => last.values.push(value),
                _ => out.push(TouchedSide {
                    side,
                    values: vec![value],
                }),
            }
        }
        for t in &mut out {
            t.values.sort_unstable();
            t.values.dedup();
        }
        out
    }

    /// Calls `push` with each `(entity, attr, side)` check the stored entry
    /// at `f`'s key can change and the value (encoded) it changes there.
    fn sides_of(&self, f: &FactDef, mut push: impl FnMut((EntityId, AttrId, Side), Vec<u8>)) {
        push((f.entity, f.attr, Side::Forward), f.value.clone());
        if let Some(target) = f.target {
            let source = || {
                Value::Ref(f.entity)
                    .encode()
                    .expect("invariant: a ref value always encodes")
            };
            push((target, f.attr, Side::Reverse), source());
            if self.is_bidirectional(f.attr) {
                push((target, f.attr, Side::Forward), source());
            }
        }
    }

    /// Sorts by `(entity, attr name, side)` with Forward first (stable, so
    /// equal sides keep their order): the order warnings are reported in.
    fn sort_sides<T>(&self, items: &mut [T], side: impl Fn(&T) -> (EntityId, AttrId, Side)) {
        let rank = |s: Side| match s {
            Side::Forward => 0u8,
            Side::Reverse => 1,
        };
        let name = |a: AttrId| self.attributes[a.0 as usize].name.as_str();
        items.sort_by(|x, y| {
            let (x, y) = (side(x), side(y));
            (x.0.raw(), name(x.1), rank(x.2)).cmp(&(y.0.raw(), name(y.1), rank(y.2)))
        });
    }
}

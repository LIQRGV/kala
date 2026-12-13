//! Neighbor, history, interval, and cardinality-overlap reads on [`View`].

use super::View;
use crate::error::Error;
use crate::id::{AttrId, EdgeId, EntityId};
use crate::interval::IntervalSet;
use crate::key;
use crate::overlap::{
    Interval, Overlap, Side, find_overlaps, find_overlaps_touching, value_intervals,
};
use crate::schema::{Cardinality, Kind};
use crate::tick::{Precision, Tick};
use crate::value::{Value, ValueType};
use crate::world::delete;
use crate::world::ids::edge_or_panic;
use crate::world::index::tick_after;
use crate::world::{Change, Direction, Op};
use std::borrow::Cow;
use std::collections::HashSet;

impl View<'_> {
    /// The neighbors of `entity` through the `ref` attribute `attr` at tick
    /// `t` in this canon, as `(neighbor, edge)` pairs sorted ascending,
    /// without duplicates.
    ///
    /// [`Direction::Out`]: `entity` is the source; every target `x` with
    /// `(entity, attr, x)` holding at `t`. [`Direction::In`]: `entity` is
    /// the target; every source `x` with `(x, attr, entity)` holding.
    /// [`Direction::Both`]: the union (a pair linked both ways appears once
    /// per edge). A pair holds iff its latest op with tick `<= t` among the
    /// visible transactions (deleted ticks skipped) is an assert, so an event holds from its tick
    /// on. `attr` may be an inverse name (`child_of` for `parent_of`): it
    /// reads the base attribute with `Out` and `In` swapped. For a
    /// bidirectional attribute every direction returns the partners from
    /// either side (each pair is stored once, normalised to `(min, max)`).
    ///
    /// At the latest canon, reads at or beyond the latest story tick scan
    /// only active pairs. Earlier reads use matching
    /// [prepared snapshots](crate::World::prepare_neighbor_snapshots) or seek each distinct historical partner.
    /// Fails with [`Error::UnknownAttribute`] (neither an attribute nor an
    /// inverse name), [`Error::UnknownEntity`] (undefined entity or edge) or
    /// [`Error::NotARef`] (not a `ref` attribute).
    pub fn neighbors(
        &self,
        entity: EntityId,
        attr: &str,
        dir: Direction,
        t: Tick,
    ) -> Result<Vec<(EntityId, EdgeId)>, Error> {
        let world = self.world;
        let (attr_id, dir) = self.neighbor_direction(entity, attr, dir)?;
        // Every stored ref fact's triple has an edge: a stored assert
        // interns it before (or with) the fact, and a stored retract needs a
        // stored assert. An edge defined after this canon can't show up
        // here, since its facts are newer too, so the latest table serves.
        // `edge_of` finds a bidirectional pair in either order; a directed
        // one is asked with `entity` on the side it was read from.
        let mut out = Vec::new();
        if dir.reads_out() {
            self.for_each_partner_holding(entity, attr_id, true, false, t, |x| {
                out.push((x, edge_or_panic(world, attr_id, entity, x)));
            });
        }
        if dir.reads_in() {
            self.for_each_partner_holding(entity, attr_id, false, true, t, |x| {
                out.push((x, edge_or_panic(world, attr_id, x, entity)));
            });
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    pub(in crate::world) fn neighbor_direction(
        &self,
        entity: EntityId,
        attr: &str,
        dir: Direction,
    ) -> Result<(AttrId, Direction), Error> {
        let world = self.world;
        self.resolve_attribute(attr)?;
        let (attr_id, dir) = world.catalog.resolve_neighbor_attr(attr, dir)?;
        let def = self.require_definition(attr_id)?;
        if !self.id_visible(entity) {
            return Err(Error::UnknownEntity(entity));
        }
        if def.value_type != ValueType::Ref {
            return Err(Error::NotARef(attr.to_owned()));
        }
        // A bidirectional pair is stored once, under its normalised
        // (min, max) order, so every direction reads both sides.
        let direction = if world.catalog.is_bidirectional(attr_id) {
            Direction::Both
        } else {
            dir
        };
        Ok((attr_id, direction))
    }

    /// Members of `node_type` visible at this canon, excluding `entity`
    /// and its active neighbors in the given direction. Includes entities
    /// with no relationship history. Results are in ascending ID order.
    pub fn non_neighbors(
        &self,
        entity: EntityId,
        attr: &str,
        dir: Direction,
        t: Tick,
        node_type: &str,
    ) -> Result<Vec<EntityId>, Error> {
        let candidates = self.defined_entities_of_type(node_type)?;
        let (attr, dir) = self.neighbor_direction(entity, attr, dir)?;
        if self.retired(entity, t) {
            return Ok(Vec::new());
        }
        let mut neighbors = HashSet::new();
        self.for_each_partner_holding(
            entity,
            attr,
            dir.reads_out(),
            dir.reads_in(),
            t,
            |partner| {
                neighbors.insert(partner);
            },
        );
        self.work.finish(Ok(()))?;
        let mut result = Vec::new();
        for candidate in candidates {
            if !self.work.id() {
                break;
            }
            if candidate != entity && !neighbors.contains(&candidate) && !self.retired(candidate, t)
            {
                result.push(candidate);
            }
        }
        self.work.finish(Ok(result))
    }

    /// The change points of `entity.attr` in this canon: for every key
    /// `(value, tick)`, its current entry (the one written by the newest tx
    /// `<=` the canon) if that is an assert or retract, ordered by tick
    /// ascending, then (same tick) by value encoding ascending. A key whose
    /// current entry is a `DELETED` marker is left out; older canon, before
    /// the correction, still lists it.
    ///
    /// Only effective writes are stored, so no-ops and failed writes never
    /// appear. A change point is where something changed, not every tick
    /// where a value holds. For a bidirectional attribute the changes of
    /// every pair `entity` is in are listed, from either side, with the
    /// partner as value; a self pair's changes are listed once. Cost is one
    /// scan of `E|e|a|` (and, bidirectional, of `R|e|a|`): every entry the
    /// attribute has ever had. Fails with [`Error::UnknownAttribute`] or
    /// [`Error::UnknownEntity`].
    pub fn history(&self, entity: EntityId, attr: &str) -> Result<Vec<Change>, Error> {
        let (attr_id, _) = self.resolve(entity, attr)?;
        Ok(self.changes(entity, attr_id))
    }

    /// The change points of `attr` across every entity and edge ID defined
    /// at this canon: for each ID, ascending, exactly what
    /// [`View::history`] returns for it, in the same order (by tick, then
    /// value), as `(id, change)` rows. IDs with no history under `attr`,
    /// and IDs defined after the canon, contribute nothing. Corrections and
    /// precision are honoured as in [`View::history`] (same code, run per
    /// ID).
    ///
    /// An inverse name (`child_of` for `parent_of`) reads the base
    /// attribute through `R`: for each target, the changes of the pairs
    /// pointing at it, with `Ref(source)` as value (as [`View::attr_scan`]
    /// lists `(child, parent)`).
    ///
    /// Visits the same historical carriers as [`View::attr_scan`].
    /// Fails with [`Error::UnknownAttribute`] for a
    /// name that is neither an attribute nor an inverse name.
    pub fn history_scan(&self, attr: &str) -> Result<Vec<(EntityId, Change)>, Error> {
        self.resolve_attribute(attr)?;
        let world = self.world;
        let (attr_id, inverse) = match world.catalog.attr_by_name.get(attr) {
            Some(&id) => (id, false),
            None => (
                *world
                    .catalog
                    .inverse_by_name
                    .get(attr)
                    .ok_or_else(|| Error::UnknownAttribute(attr.to_owned()))?,
                true,
            ),
        };
        let def = self.require_definition(attr_id)?;
        if inverse && def.inverse.as_deref() != Some(attr) {
            return Err(Error::UnknownAttribute(attr.into()));
        }
        let mut out = Vec::new();
        for id in self.attribute_subjects(attr_id, inverse) {
            if !self.id_visible(id) {
                continue;
            }
            let changes = if inverse {
                self.reverse_changes(id, attr_id)
            } else {
                self.changes(id, attr_id)
            };
            out.extend(changes.into_iter().map(|c| (id, c)));
        }
        // Preserve each subject's existing (tick, encoded value) order.
        out.sort_by_key(|(id, _)| *id);
        Ok(out)
    }

    /// The ticks where `entity.attr` holds `value` in this canon, as an
    /// [`IntervalSet`]: [`IntervalSet::from_changes`] of the
    /// [`View::history`] changes whose value is `value`. For a
    /// bidirectional attribute the pair is read from either side.
    ///
    /// Intervals end when either endpoint retires. Fails with
    /// [`Error::UnknownAttribute`] or [`Error::UnknownEntity`], as
    /// [`View::history`] does.
    pub fn holds_during(
        &self,
        entity: EntityId,
        attr: &str,
        value: &Value,
    ) -> Result<IntervalSet, Error> {
        let (attr_id, _) = self.resolve(entity, attr)?;
        let points = self
            .changes(entity, attr_id)
            .into_iter()
            .filter(|c| &c.value == value)
            .map(|c| (c.tick, c.op, c.precision));
        let mut until = None;
        if let Some(retirement) = self.retirement {
            let marker = retirement.attr;
            let indexes = &self.world.indexes;
            let target = match value {
                Value::Ref(id) => Some(*id),
                _ => None,
            };
            for subject in std::iter::once(entity).chain(target) {
                self.world
                    .catalog
                    .find_node_endpoint(subject, None, self.work, |node| {
                        if !retirement.nodes.contains(&node) {
                            return None;
                        }
                        let mut prefix = delete::retirement_prefix(node, marker);
                        if let Some((k, _)) = self.entry_at(
                            &indexes.e_index,
                            &indexes.e_latest,
                            &mut prefix,
                            Tick(i64::MAX),
                        ) {
                            let end = tick_after(k, prefix.len());
                            until = Some(until.map_or(end, |t: Tick| t.min(end)));
                        }
                        None::<()>
                    });
            }
        }
        let end = until.map(|t| (t, Op::Retract, Precision::Exact));
        Ok(IntervalSet::from_facts(
            points
                .filter(|(t, _, _)| until.is_none_or(|end| *t < end))
                .chain(end),
        ))
    }

    /// [`View::history`] of a resolved attribute.
    pub(in crate::world) fn changes(&self, entity: EntityId, attr_id: AttrId) -> Vec<Change> {
        let world = self.world;
        let attr_prefix = key::e_attr_prefix(entity, attr_id);
        // The scan yields value-ascending, then newest tick first; collect
        // the value bytes (borrowed from E keys) and reorder by
        // (tick, value bytes).
        // Value references are resolved to the full encodings they name, so
        // the order below is by value, whatever the references are.
        // A key whose value part can't be resolved or decoded (only by
        // tampering) is skipped; doctor reports it.
        // (value encoding, change): sorted by (tick, encoding) at the end.
        let mut points: Vec<(Cow<'_, [u8]>, Change)> = self
            .e_current(&attr_prefix)
            .into_iter()
            .filter_map(|(tick, part, op, precision)| {
                let (bytes, value) = world.decode_e_value(attr_id, part)?;
                let change = Change {
                    tick,
                    op,
                    value,
                    precision,
                };
                Some((Cow::Borrowed(bytes), change))
            })
            .collect();
        if world.catalog.is_bidirectional(attr_id) {
            // The pairs stored under a smaller partner: their R mirrors.
            // A self pair's R mirror is the E entry already collected.
            for (source, tick, op, precision) in self.r_current(entity, attr_id) {
                if source != entity {
                    let value = Value::Ref(source);
                    let bytes = value
                        .encode()
                        .expect("invariant: a ref value always encodes");
                    let change = Change {
                        tick,
                        op,
                        value,
                        precision,
                    };
                    points.push((Cow::Owned(bytes), change));
                }
            }
        }
        if self.work.finish(Ok(())).is_err() {
            return Vec::new();
        }
        // (tick, value) is unique among the points: only each key's
        // current entry is listed, and a bidirectional pair is stored under
        // one side only (the self pair's R side is skipped).
        points.sort_unstable_by(|a, b| (a.1.tick, &a.0).cmp(&(b.1.tick, &b.0)));
        points.into_iter().map(|(_, change)| change).collect()
    }

    /// The change points of the sources pointing at `target` through the
    /// `ref` attribute `attr` (`R|target|attr|`) in this canon, with
    /// `Ref(source)` as value, ordered like [`View::history`]: by tick, then
    /// source ID (= value encoding).
    fn reverse_changes(&self, target: EntityId, attr: AttrId) -> Vec<Change> {
        let mut points = self.r_current(target, attr);
        points.sort_unstable_by_key(|&(source, tick, ..)| (tick, source));
        points
            .into_iter()
            .map(|(source, tick, op, precision)| Change {
                tick,
                op,
                value: Value::Ref(source),
                precision,
            })
            .collect()
    }

    /// Every cardinality overlap of `attr` in this canon, over the whole
    /// story timeline (see [`crate::overlap`]): two values that hold at the
    /// same time on a side labelled cardinality one.
    ///
    /// For a cardinality-one **state** attribute, the [`Side::Forward`]
    /// overlaps of every entity (and edge) among its values as
    /// [`View::history`] lists them (for a bidirectional attribute, the
    /// partners from either side, so both ends of a pair agree); for a
    /// directed `ref` state attribute with a reverse cardinality of one,
    /// the [`Side::Reverse`] overlaps of every target among its sources.
    /// Cardinality many, no reverse label and event attributes have none.
    /// Touching intervals and gaps are never reported.
    ///
    /// Sorted by `(entity, side, a, b, during.from)`, Forward before
    /// Reverse. Cost: one history read per defined entity and side checked.
    /// Fails with [`Error::UnknownAttribute`].
    pub fn overlaps(&self, attr: &str) -> Result<Vec<Overlap>, Error> {
        let world = self.world;
        let attr_id = *world
            .catalog
            .attr_by_name
            .get(attr)
            .ok_or_else(|| Error::UnknownAttribute(attr.to_owned()))?;
        self.require_definition(attr_id)?;
        let mut out = Vec::new();
        if !self.is_checked(attr_id, Side::Forward) && !self.is_checked(attr_id, Side::Reverse) {
            return Ok(out);
        }
        for entity in world.catalog.defined_ids() {
            if !self.work.id() {
                break;
            }
            for side in [Side::Forward, Side::Reverse] {
                out.extend(self.overlaps_of(entity, attr_id, side));
            }
        }
        Ok(out)
    }

    /// Whether `side` of `attr` is labelled cardinality one on a state
    /// attribute, i.e. has overlaps to check.
    pub(in crate::world) fn is_checked(&self, attr: AttrId, side: Side) -> bool {
        let Some(def) = self.definition(attr) else {
            return false;
        };
        def.kind == Kind::State
            && match side {
                Side::Forward => def.cardinality == Cardinality::One,
                // Only a directed ref attribute can carry this label
                // (checked at world creation and replay).
                Side::Reverse => def.reverse_cardinality == Some(Cardinality::One),
            }
    }

    /// The overlaps of one `(entity, attr, side)` in this canon, sorted by
    /// `(a, b, during.from)`; empty if that side isn't checked (see
    /// [`View::overlaps`]). The per-entity step of [`View::overlaps`], for
    /// callers that only need the entities a write touched.
    pub(crate) fn overlaps_of(&self, entity: EntityId, attr: AttrId, side: Side) -> Vec<Overlap> {
        self.overlaps_of_touching(entity, attr, side, None)
    }

    /// Interval snapshot for bounded commit warning comparison.
    pub(in crate::world) fn warning_intervals(
        &self,
        entity: EntityId,
        attr: AttrId,
        side: Side,
    ) -> Vec<(Value, Vec<Interval>)> {
        if !self.is_checked(attr, side) {
            return Vec::new();
        }
        let changes = match side {
            Side::Forward => self.changes(entity, attr),
            Side::Reverse => self.reverse_changes(entity, attr),
        };
        value_intervals(&changes)
    }

    /// [`View::overlaps_of`] restricted, when `touched` is given, to the
    /// overlaps in which one value is among `touched` (value encodings,
    /// ascending and deduplicated), in the same order.
    pub(in crate::world) fn overlaps_of_touching(
        &self,
        entity: EntityId,
        attr: AttrId,
        side: Side,
        touched: Option<&[Vec<u8>]>,
    ) -> Vec<Overlap> {
        if !self.is_checked(attr, side) {
            return Vec::new();
        }
        let changes = match side {
            Side::Forward => self.changes(entity, attr),
            Side::Reverse => self.reverse_changes(entity, attr),
        };
        if changes.is_empty() {
            return Vec::new();
        }
        let name = &self.world.catalog.attributes[attr.0 as usize].name;
        let per_value = value_intervals(&changes);
        let rows = match touched {
            None => find_overlaps(&per_value),
            Some(values) => find_overlaps_touching(&per_value, values),
        };
        rows.into_iter()
            .map(|(a, b, during)| Overlap {
                entity,
                attr: name.clone(),
                side,
                a,
                b,
                during,
            })
            .collect()
    }
}

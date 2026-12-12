//! Point-in-time (`as_of*`) and attribute scan reads on [`View`].

use super::View;
use crate::error::Error;
use crate::id::{AttrId, EntityId};
use crate::key;
use crate::store::OrderedKv;
use crate::tick::Tick;
use crate::value::Value;
use crate::world::index::{
    Index, LatestIndex, for_each_history, holds, holds_latest, latest_seek, seek_entry, tick_after,
};
use crate::world::{Change, Op, TxId, check_type};

impl View<'_> {
    /// Whether value `v` of `entity.attr` holds at tick `t` in this canon.
    ///
    /// Takes the latest op with tick `<= t` for that `(entity, attr, v)`
    /// among the visible transactions (ticks whose current entry is a
    /// `DELETED` marker skipped): it holds if that op is an assert, and not
    /// if it is a retract or there is none. Fails with
    /// [`Error::UnknownAttribute`], [`Error::UnknownEntity`],
    /// [`Error::WrongValueType`] for a value of another type than the
    /// attribute's, or [`Error::Value`] for NaN.
    pub fn as_of_value(
        &self,
        entity: EntityId,
        attr: &str,
        v: &Value,
        t: Tick,
    ) -> Result<bool, Error> {
        let world = self.world;
        let (attr_id, def) = self.resolve(entity, attr)?;
        check_type(attr, def, v)?;
        if self.retired(entity, t) || matches!(v, Value::Ref(target) if self.retired(*target, t)) {
            return Ok(false);
        }
        // A bidirectional pair is stored once, normalised: look it up there.
        let mut prefix = match v {
            Value::Ref(target) if world.catalog.is_bidirectional(attr_id) => {
                let (source, target) = world.catalog.stored_pair(attr_id, entity, *target);
                key::e_value_prefix(source, attr_id, &Value::Ref(target).encode()?)
            }
            _ => {
                let encoded = v.encode()?;
                // An unindexed value never stored has no history.
                let Some(part) = world.committed_key_part(attr_id, &encoded) else {
                    return Ok(false);
                };
                key::e_value_prefix(entity, attr_id, &part)
            }
        };
        if matches!(v, Value::Ref(_)) && self.use_active_refs(t) {
            return Ok(self.work.add(1) && world.indexes.active_refs.contains_key(&prefix));
        }
        Ok(self.holds_e(&mut prefix, t))
    }

    /// Whether the `E` history `value_prefix` (`E|e|a|v|`) holds at `t` in
    /// this canon: one seek in `E_latest` at the latest canon, else in the
    /// main `E` index with the canon skip. Reuses `value_prefix` as the seek
    /// key buffer; it is restored before returning.
    pub(super) fn holds_e(&self, value_prefix: &mut Vec<u8>, t: Tick) -> bool {
        if self.latest {
            holds_latest(&self.world.indexes.e_latest, value_prefix, t, self.work)
        } else {
            holds(
                &[&self.world.indexes.e_index],
                value_prefix,
                t,
                self.canon,
                self.work,
            )
        }
    }

    /// Every value of `entity.attr` that holds at tick `t` in this canon,
    /// sorted by value encoding (the value's natural order within its type;
    /// for `ref`, entity ID order).
    ///
    /// For a bidirectional attribute these are `entity`'s partners from
    /// either side (each pair is stored once, under its smaller ID), each
    /// once, so both ends of a pair agree.
    ///
    /// Current ref reads scan active pairs. Historical ref reads can use
    /// [prepared snapshots](crate::World::prepare_neighbor_snapshots). Other reads seek each distinct
    /// historical value (plus skipped newer-tx entries at an older canon). Fails with [`Error::UnknownAttribute`] or
    /// [`Error::UnknownEntity`].
    pub fn as_of(&self, entity: EntityId, attr: &str, t: Tick) -> Result<Vec<Value>, Error> {
        let (attr_id, _) = self.resolve(entity, attr)?;
        Ok(self.values_holding(entity, attr_id, t))
    }

    /// The body of [`View::as_of`] for a resolved attribute: every value of
    /// `entity.attr` holding at `t`, sorted by value encoding (bidirectional
    /// partners from either side, each once). Shared with
    /// [`View::attr_scan`], so the two can't disagree.
    fn values_holding(&self, entity: EntityId, attr_id: AttrId, t: Tick) -> Vec<Value> {
        let world = self.world;
        if world.catalog.is_bidirectional(attr_id) {
            // Ref encoding order is entity ID order, so sorting the IDs
            // sorts by value encoding.
            let mut partners = Vec::new();
            self.for_each_partner_holding(entity, attr_id, true, true, t, |p| partners.push(p));
            partners.sort_unstable();
            partners.dedup();
            return partners.into_iter().map(Value::Ref).collect();
        }
        let mut out = Vec::new();
        self.for_each_e_value_holding(entity, attr_id, t, |value| {
            // An unresolvable key (only by tampering) is skipped.
            if let Some(v) = world.decode_e_part(attr_id, value) {
                out.push(v);
            }
        });
        if self.work.finish(Ok(())).is_err() {
            return Vec::new();
        }
        if world.catalog.keys_by_ref(attr_id) {
            // Value references sort by hash, not by value: restore the
            // value-encoding order every other attribute has by key order
            // (`Ord for Value` is that order).
            out.sort_unstable();
        }
        out
    }

    // The planner already retains every stored subject and distinct value,
    // even after a correction. A ref value is the subject of an inverse scan.
    pub(super) fn attribute_subjects(
        &self,
        attr: AttrId,
        inverse: bool,
    ) -> impl Iterator<Item = EntityId> + '_ {
        let both = self.world.catalog.is_bidirectional(attr);
        self.world
            .indexes
            .attr_counts
            .get(&attr)
            .into_iter()
            .flat_map(move |counts| {
                let outgoing = (!inverse)
                    .then_some(&counts.entities)
                    .into_iter()
                    .flat_map(|ids| ids.iter())
                    .copied()
                    .take_while(|_| self.work.id());
                let incoming = (inverse || both)
                    .then_some(&counts.values)
                    .into_iter()
                    .flat_map(|v| v.keys())
                    .take_while(|_| self.work.id())
                    .filter_map(move |value| match Value::decode(value).ok()? {
                        Value::Ref(id) if inverse || !counts.entities.contains(&id) => Some(id),
                        _ => None,
                    });
                outgoing.chain(incoming)
            })
    }

    /// Every `(entity, value)` pair of `attr` that holds at tick `t` in this
    /// canon: the pairs whose latest op with tick `<= t` is an assert, with
    /// corrections honoured exactly as in [`View::as_of`] (it is the same
    /// code, run for every ID). Entities include edges (edge properties).
    /// Sorted ascending by `(entity, value)` ([`Value`]'s order), no
    /// duplicates.
    ///
    /// - A bidirectional attribute lists each pair in both orientations,
    ///   `(a, b)` and `(b, a)`; a self pair once.
    /// - An inverse name (`child_of` for `parent_of`) lists the base
    ///   attribute's pairs swapped, `(child, parent)`, read through `R`.
    /// - Unindexed string attributes return their full values.
    ///
    /// Visits historical carriers of this attribute, including incoming
    /// endpoints for inverse and bidirectional scans.
    ///
    /// Fails with [`Error::UnknownAttribute`] for a name that is neither an
    /// attribute nor an inverse name.
    pub fn attr_scan(&self, attr: &str, t: Tick) -> Result<Vec<(EntityId, Value)>, Error> {
        self.resolve_attribute(attr)?;
        let world = self.world;
        let mut out = Vec::new();
        if let Some(&attr_id) = world.catalog.attr_by_name.get(attr) {
            self.require_definition(attr_id)?;
            for id in self.attribute_subjects(attr_id, false) {
                for v in self.values_holding(id, attr_id, t) {
                    out.push((id, v));
                }
            }
            out.sort_unstable();
            return Ok(out);
        }
        let &attr_id = world
            .catalog
            .inverse_by_name
            .get(attr)
            .ok_or_else(|| Error::UnknownAttribute(attr.to_owned()))?;
        self.require_definition(attr_id)?;
        if self.require_definition(attr_id)?.inverse.as_deref() != Some(attr) {
            return Err(Error::UnknownAttribute(attr.into()));
        }
        // Inverse names belong to directed attributes only, so each stored
        // pair `source -> id` is read once, from `R|id|attr|`.
        for id in self.attribute_subjects(attr_id, true) {
            self.for_each_partner_holding(id, attr_id, false, true, t, |source| {
                out.push((id, Value::Ref(source)));
            });
        }
        out.sort_unstable();
        Ok(out)
    }

    /// [`View::as_of`] with detail: for every value of `entity.attr` that
    /// holds at tick `t` in this canon, the [`Change`] that makes it hold,
    /// i.e. its latest op with tick `<= t` (an assert), with that op's tick
    /// and [`Precision`](crate::Precision). Sorted by value encoding, so the values are
    /// exactly [`View::as_of`]'s, in the same order; for a bidirectional
    /// attribute each partner once, from either side.
    ///
    /// Same cost as [`View::as_of`]: one seek per value the attribute has
    /// ever had. Fails with [`Error::UnknownAttribute`] or
    /// [`Error::UnknownEntity`].
    pub fn as_of_detail(
        &self,
        entity: EntityId,
        attr: &str,
        t: Tick,
    ) -> Result<Vec<Change>, Error> {
        let (attr_id, _) = self.resolve(entity, attr)?;
        if self.retired(entity, t) {
            return Ok(Vec::new());
        }
        // (value encoding, change), sorted by the encoding at the end.
        let mut out: Vec<(Vec<u8>, Change)> = Vec::new();
        self.stored_details(entity, attr_id, t, &mut out);
        if self.world.catalog.is_bidirectional(attr_id) {
            self.mirrored_details(entity, attr_id, t, &mut out);
        }
        if self.retirement.is_some() {
            out.retain(|(_, c)| !matches!(c.value, Value::Ref(id) if self.retired(id, t)));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.dedup_by(|a, b| a.0 == b.0);
        Ok(out.into_iter().map(|(_, c)| c).collect())
    }

    /// [`View::as_of_detail`] for the values stored under `entity` (its `E`
    /// histories): pushes `(value encoding, change)` for each one holding
    /// at tick `t`.
    fn stored_details(
        &self,
        entity: EntityId,
        attr_id: AttrId,
        t: Tick,
        out: &mut Vec<(Vec<u8>, Change)>,
    ) {
        let world = self.world;
        self.for_each_e_history(entity, attr_id, |p| {
            let Some((k, Op::Assert)) =
                self.entry_at(&world.indexes.e_index, &world.indexes.e_latest, p, t)
            else {
                return;
            };
            // An unresolvable or mistyped key (only by tampering) is skipped.
            let Some((bytes, value)) = world.decode_e_value(attr_id, &p[key::E_ATTR_PREFIX_LEN..])
            else {
                return;
            };
            let change = Change {
                tick: tick_after(k, p.len()),
                op: Op::Assert,
                value,
                precision: self.precision_at(k),
            };
            out.push((bytes.to_vec(), change));
        });
    }

    /// [`View::as_of_detail`] for the partners of `entity` in a
    /// bidirectional attribute whose pair is stored under the partner:
    /// pushes `(value encoding, change)` for each one holding at tick `t`.
    fn mirrored_details(
        &self,
        entity: EntityId,
        attr_id: AttrId,
        t: Tick,
        out: &mut Vec<(Vec<u8>, Change)>,
    ) {
        let world = self.world;
        // The pairs stored under a smaller partner, through their R
        // mirrors; a self pair was found on the E side.
        let prefix = key::r_attr_prefix(entity, attr_id);
        let source_end = |_: &[u8]| key::R_SOURCE_PREFIX_LEN;
        let mut on_history = |p: &mut Vec<u8>| {
            let Some((k, Op::Assert)) =
                self.entry_at(&world.indexes.r_index, &world.indexes.r_latest, p, t)
            else {
                return;
            };
            let Some(source) = key::r_source(p).filter(|s| *s != entity) else {
                return;
            };
            let tick = tick_after(k, p.len());
            // A latest-revision key has no tx (and the latest path
            // ignores it); a main R key ends in its entry's.
            let tx = key::e_key_tx(k).filter(|_| !self.latest);
            let value = Value::Ref(source);
            let bytes = value
                .encode()
                .expect("invariant: a ref value always encodes");
            let change = Change {
                tick,
                op: Op::Assert,
                value,
                precision: self.r_precision(source, attr_id, entity, tick, tx.unwrap_or(TxId(0))),
            };
            out.push((bytes, change));
        };
        if self.latest {
            for_each_history(
                &world.indexes.r_latest,
                &prefix,
                source_end,
                self.work,
                &mut on_history,
            );
        } else {
            for_each_history(
                &world.indexes.r_index,
                &prefix,
                source_end,
                self.work,
                &mut on_history,
            );
        }
    }

    /// The key and op of the current entry of the latest tick `<= t` in
    /// the history `value_prefix` (`E|e|a|v|` or `R|t|a|s|`) of the index
    /// this view reads: `latest` at the latest canon, else `main` with the
    /// canon skip (`DELETED` ticks skipped). Reuses `value_prefix` as the
    /// seek key buffer; it is restored before returning.
    pub(super) fn entry_at<'i>(
        &self,
        main: &'i Index,
        latest: &'i LatestIndex,
        value_prefix: &mut Vec<u8>,
        t: Tick,
    ) -> Option<(&'i [u8], Op)> {
        if self.latest {
            return latest_seek(latest, value_prefix, t, self.work);
        }
        let len = value_prefix.len();
        key::push_seek_tick(value_prefix, t);
        let found = seek_entry(
            &[main],
            value_prefix,
            &value_prefix[..len],
            self.canon,
            self.work,
        );
        value_prefix.truncate(len);
        found
    }
}

//! Value, range, case-insensitive, and index-level lookups on [`View`].

use super::View;
use crate::error::Error;
use crate::id::{AttrId, EntityId};
use crate::key;
use crate::store::OrderedKv;
use crate::tick::{Precision, Tick};
use crate::value::{Value, ValueType, fold_for_search};
use crate::world::Direction;
use crate::world::ids::StagedIds;
use crate::world::index::{
    Index, LatestIndex, current_entries_metered, for_each_history, for_each_holding, holds,
    holds_latest, under,
};
use crate::world::{Op, TxId, check_type};
use std::ops::Bound;

impl View<'_> {
    /// Sorted, distinct holders of indexed scalar values in the given range.
    /// Bounds compare stored values; `t` and this view's canon select visibility.
    pub fn lookup_range(
        &self,
        attr: &str,
        lower: Bound<&Value>,
        upper: Bound<&Value>,
        t: Tick,
    ) -> Result<Vec<EntityId>, Error> {
        let mut ids = std::collections::BTreeSet::new();
        self.visit_range_holders(attr, lower, upper, t, |id| -> Result<(), Error> {
            ids.insert(id);
            Ok(())
        })?;
        Ok(ids.into_iter().collect())
    }

    pub(in crate::world) fn visit_range_holders<E: From<Error>>(
        &self,
        attr: &str,
        lower: Bound<&Value>,
        upper: Bound<&Value>,
        t: Tick,
        mut visit: impl FnMut(EntityId) -> Result<(), E>,
    ) -> Result<(), E> {
        self.visit_range_histories(attr, lower, upper, t, |entity, _| visit(entity))
    }

    /// [`View::visit_range_holders`] with each holder's value: one visit per
    /// visible `(entity, value)` pair, in value order.
    pub(in crate::world) fn visit_range_pairs<E: From<Error>>(
        &self,
        attr: &str,
        lower: Bound<&Value>,
        upper: Bound<&Value>,
        t: Tick,
        mut visit: impl FnMut(EntityId, Value) -> Result<(), E>,
    ) -> Result<(), E> {
        self.visit_range_histories(attr, lower, upper, t, |entity, encoding| {
            // An undecodable key (only by tampering) is skipped; doctor reports it.
            match Value::decode(encoding) {
                Ok(value) => visit(entity, value),
                Err(_) => Ok(()),
            }
        })
    }

    /// Walks the visible `V|attr|value|entity|` histories whose value lies
    /// between the bounds, passing each entity and its value encoding.
    fn visit_range_histories<E: From<Error>>(
        &self,
        attr: &str,
        lower: Bound<&Value>,
        upper: Bound<&Value>,
        t: Tick,
        mut visit: impl FnMut(EntityId, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let id = *self
            .world
            .catalog
            .attr_by_name
            .get(attr)
            .ok_or_else(|| Error::UnknownAttribute(attr.into()))?;
        let def = self.require_definition(id)?;
        if !def.indexed || def.value_type == ValueType::Ref {
            return Err(Error::NotIndexed(attr.into()).into());
        }
        let prefix = key::v_value_prefix(id, &[]);
        // Full V keys end in entity, inverted tick and inverted tx (24 bytes).
        // Appending the maximum suffix places a bound after every holder of that value.
        let boundary = |v: &Value, after: bool| -> Result<Vec<u8>, Error> {
            check_type(attr, def, v)?;
            let mut k = key::v_value_prefix(id, &v.encode()?);
            if after {
                k.extend_from_slice(&[0xff; 24]);
            }
            Ok(k)
        };
        let mut from = match lower {
            Bound::Included(v) => Bound::Included(boundary(v, false)?),
            Bound::Excluded(v) => Bound::Excluded(boundary(v, true)?),
            Bound::Unbounded => Bound::Included(prefix.clone()),
        };
        let end = match upper {
            Bound::Included(v) => Some(boundary(v, true)?),
            Bound::Excluded(v) => Some(boundary(v, false)?),
            Bound::Unbounded => None,
        };
        let ix = &self.world.indexes;
        loop {
            let start = from.as_ref().map(Vec::as_slice);
            let next = if self.latest {
                ix.v_latest.scan(start).next().map(|(k, _)| (k, 8))
            } else {
                ix.v_index.scan(start).next().map(|(k, _)| (k, 16))
            };
            let Some((k, suffix)) = next else { break };
            if !self.work.add(1)
                || !k.starts_with(&prefix)
                || end.as_ref().is_some_and(|end| k > end.as_slice())
            {
                break;
            }
            let mut history = k[..k.len() - suffix].to_vec();
            from = Bound::Excluded(key::past_value(&history));
            let visible = if self.latest {
                holds_latest(&ix.v_latest, &mut history, t, self.work)
            } else {
                holds(&[&ix.v_index], &mut history, t, self.canon, self.work)
            };
            let entity = key::v_prefix_entity(&history).expect("V history has entity");
            if visible && !self.retired(entity, t) {
                let value = &history[prefix.len()..history.len() - key::V_ENTITY_LEN];
                visit(entity, value)?;
            }
        }
        self.work.finish(Ok(()))?;
        Ok(())
    }

    /// Every entity for which `attr = v` holds at tick `t` in this canon,
    /// ascending by [`EntityId`], each once: "the entity named Edwin".
    ///
    /// Holding is judged as in [`View::as_of_value`]: the latest op with
    /// tick `<= t` for `(e, attr, v)` among the visible transactions
    /// (`DELETED` ticks skipped) is an assert, so an event holds from its
    /// tick on. An edge property finds the edge's entity ID.
    ///
    /// A non-ref attribute is answered from the `V` index (`V_latest` at
    /// the latest canon, the main `V` with the canon skip at an older one):
    /// one seek per entity that ever had `attr = v`. A `ref` attribute is
    /// answered from `R`, whatever its `indexed` flag: for `Ref(x)`, every
    /// source `s` of `(s, attr, x)`, and for a bidirectional attribute the
    /// partners of `x` on either side.
    ///
    /// Fails with [`Error::UnknownAttribute`] (an inverse name included),
    /// [`Error::NotIndexed`] for a non-ref attribute declared unindexed,
    /// [`Error::WrongValueType`], or [`Error::Value`] for NaN. `-0.0` finds
    /// `0.0`, as it is stored. A string too long to be indexed, or a `Ref`
    /// to an undefined entity, can't have been written, so it finds nothing.
    pub fn lookup(&self, attr: &str, v: &Value, t: Tick) -> Result<Vec<EntityId>, Error> {
        let world = self.world;
        let attr_id = *world
            .catalog
            .attr_by_name
            .get(attr)
            .ok_or_else(|| Error::UnknownAttribute(attr.to_owned()))?;
        let def = self.require_definition(attr_id)?;
        if def.value_type != ValueType::Ref && !def.indexed {
            return Err(Error::NotIndexed(attr.to_owned()));
        }
        check_type(attr, def, v)?;
        // Encoding rejects NaN and normalises -0.0, exactly as a write does.
        let encoded = v.encode()?;
        let mut out = Vec::new();
        match v {
            Value::Ref(x) => {
                if !world.catalog.is_defined_staged(&StagedIds::default(), *x) {
                    return Ok(out);
                }
                let both = world.catalog.is_bidirectional(attr_id);
                self.for_each_partner_holding(*x, attr_id, both, true, t, |s| out.push(s));
                // Two sides (and a self pair, stored under both) may repeat.
                out.sort_unstable();
                out.dedup();
            }
            _ => {
                if v.check_indexed().is_err() {
                    return Ok(out);
                }
                let prefix = key::v_value_prefix(attr_id, &encoded);
                // V keys are fixed-width from the value on: `V|a|v|e|` is
                // the history of one entity, in entity order.
                let entity_end = |k: &[u8]| (prefix.len() + key::V_ENTITY_LEN).min(k.len());
                self.for_each_value_holder(
                    &world.indexes.v_index,
                    &world.indexes.v_latest,
                    &prefix,
                    entity_end,
                    t,
                    |e| out.push(e),
                );
            }
        }
        Ok(out)
    }

    /// Every entity (or edge) with ANY value of the string attribute `attr`
    /// holding at tick `t` in this canon whose [`fold_for_search`] equals
    /// `fold_for_search(text)`: a case- and normalisation-insensitive
    /// [`View::lookup`] ("edwin" finds "Edwin" and "EDWIN"). Ascending by
    /// [`EntityId`], each once.
    ///
    /// Each original value keeps its own history, judged latest-wins as in
    /// [`View::lookup`]: an entity is found if at least one of its values
    /// that fold equal holds at `t`. Answered from `VFold_latest` at the
    /// latest canon and from the main `VFold` with the canon skip at an
    /// older one: one seek per `(original value, entity)` that ever folded
    /// to the text.
    ///
    /// Fails with [`Error::UnknownAttribute`] (an inverse name included),
    /// then [`Error::NotIndexed`] for an attribute declared unindexed (of
    /// any type), then [`Error::WrongValueType`] for a non-string
    /// attribute. The text has no length limit: a fold no stored value has
    /// finds nothing.
    pub fn lookup_ci(&self, attr: &str, text: &str, t: Tick) -> Result<Vec<EntityId>, Error> {
        let world = self.world;
        let attr_id = *world
            .catalog
            .attr_by_name
            .get(attr)
            .ok_or_else(|| Error::UnknownAttribute(attr.to_owned()))?;
        let def = self.require_definition(attr_id)?;
        if !def.indexed {
            return Err(Error::NotIndexed(attr.to_owned()));
        }
        if def.value_type != ValueType::Str {
            return Err(Error::WrongValueType {
                attr: attr.to_owned(),
                expected: def.value_type,
                got: ValueType::Str,
            });
        }
        let fold = Value::Str(fold_for_search(text))
            .encode()
            .expect("invariant: encoding a string never fails");
        // The fold's encoding is self-delimiting, so `F|a|fold|` never
        // matches a longer fold it is a byte prefix of.
        let prefix = key::vfold_prefix(attr_id, &fold);
        let fold_prefix_len = prefix.len();
        let history_end = |k: &[u8]| key::vfold_history_end(fold_prefix_len, k);
        let mut out = Vec::new();
        self.for_each_value_holder(
            &world.indexes.vfold_index,
            &world.indexes.vfold_latest,
            &prefix,
            history_end,
            t,
            |e| out.push(e),
        );
        // Keys run by original value first, so one entity may hold several
        // values that fold equal, and entities aren't in order across them.
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// Calls `f`, in key order, with the entity of every history under
    /// `value_prefix` in a value index (`main` and its latest-revision copy
    /// `latest`) that holds at `t` in this canon. `history_end(key)` is the
    /// length of a key's `…|entity|` history prefix, whose last 8 bytes are
    /// the entity. Shared by every value index layout.
    fn for_each_value_holder(
        &self,
        main: &Index,
        latest: &LatestIndex,
        value_prefix: &[u8],
        history_end: impl Fn(&[u8]) -> usize,
        t: Tick,
        mut f: impl FnMut(EntityId),
    ) {
        let f = |p: &[u8]| {
            let entity = key::v_prefix_entity(p).expect("value history has entity");
            if !self.retired(entity, t) {
                f(entity);
            }
        };
        let work = self.work;
        if self.latest {
            let holds_at = |p: &mut Vec<u8>| holds_latest(latest, p, t, work);
            for_each_holding(latest, value_prefix, history_end, work, holds_at, f);
        } else {
            let holds_at = |p: &mut Vec<u8>| holds(&[main], p, t, self.canon, work);
            for_each_holding(main, value_prefix, history_end, work, holds_at, f);
        }
    }

    // A transaction may select an earlier default tick for its private view.
    // Compare against the newest indexed fact, including staged facts.
    pub(super) fn use_active_refs(&self, t: Tick) -> bool {
        self.latest && t >= self.world.indexes.latest_tick()
    }

    /// Calls `f` with every neighbor `x` of `entity` through the `ref`
    /// attribute `attr` whose pair holds at `t` in this canon: targets of
    /// `E|entity|attr|` if `out`, sources of `R|entity|attr|` if `inn`.
    /// Unsorted across the two sides, and a self pair (stored under both)
    /// is reported by each side read.
    pub(super) fn for_each_partner_holding(
        &self,
        entity: EntityId,
        attr: AttrId,
        out: bool,
        inn: bool,
        t: Tick,
        mut f: impl FnMut(EntityId),
    ) {
        if self.retired(entity, t) {
            return;
        }
        let mut f = |partner| {
            if !self.retired(partner, t) {
                f(partner);
            }
        };
        if out {
            let world = self.world;
            self.for_each_live_e_value_holding(entity, attr, t, false, |value| {
                // An unresolvable key, or one holding a plain value on this
                // ref attribute (only by tampering), is skipped.
                if let Some(Value::Ref(target)) = world.decode_e_part(attr, value) {
                    f(target);
                }
            });
        }
        if inn {
            let prefix = key::r_attr_prefix(entity, attr);
            if self.use_active_refs(t) {
                for (key, ()) in under(&self.world.indexes.active_refs, &prefix, self.work) {
                    if let Some(source) = key::r_source(key) {
                        f(source);
                    }
                }
                return;
            }
            if self.prepared_partners(entity, attr, Direction::In, t, &mut f) {
                return;
            }
            // Both R layouts are fixed-width up to and including the source.
            let source_end = |_: &[u8]| key::R_SOURCE_PREFIX_LEN;
            let f =
                |p: &[u8]| f(key::r_source(p).expect("invariant: R index keys are fixed-width"));
            let world = self.world;
            let work = self.work;
            if self.latest {
                let index = &world.indexes.r_latest;
                let holds_at = |p: &mut Vec<u8>| holds_latest(index, p, t, work);
                for_each_holding(index, &prefix, source_end, work, holds_at, f);
            } else {
                let index = &world.indexes.r_index;
                let holds_at = |p: &mut Vec<u8>| holds(&[index], p, t, self.canon, work);
                for_each_holding(index, &prefix, source_end, work, holds_at, f);
            }
        }
    }

    /// Calls `f` with the encoded value of every value of `entity.attr`
    /// that holds at `t` in this canon, in value-encoding order: the
    /// distinct-value walk under `E|entity|attr|`.
    pub(in crate::world) fn for_each_e_value_holding(
        &self,
        entity: EntityId,
        attr: AttrId,
        t: Tick,
        f: impl FnMut(&[u8]),
    ) {
        if !self.retired(entity, t) {
            self.for_each_live_e_value_holding(entity, attr, t, true, f);
        }
    }

    /// [`View::for_each_e_value_holding`] for an `entity` the caller has
    /// already found visible at `t`. A caller that decodes each ref value
    /// itself clears `live_targets` and tests the targets it decodes.
    fn for_each_live_e_value_holding(
        &self,
        entity: EntityId,
        attr: AttrId,
        t: Tick,
        live_targets: bool,
        mut f: impl FnMut(&[u8]),
    ) {
        let refs = self.world.catalog.attributes[attr.0 as usize].value_type == ValueType::Ref;
        let mut f = |bytes: &[u8]| {
            if refs
                && live_targets
                && self.retirement.is_some()
                && matches!(Value::decode(bytes), Ok(Value::Ref(id)) if self.retired(id, t))
            {
                return;
            }
            f(bytes);
        };
        if refs && self.use_active_refs(t) {
            let prefix = key::e_attr_prefix(entity, attr);
            for (key, ()) in under(&self.world.indexes.active_refs, &prefix, self.work) {
                f(&key[prefix.len()..]);
            }
            return;
        }
        if self.prepared_partners(entity, attr, Direction::Out, t, |partner| {
            f(&Value::Ref(partner).encode().expect("a ref always encodes"));
        }) {
            return;
        }
        self.for_each_e_history(entity, attr, |p| {
            if self.holds_e(p, t) {
                f(&p[key::E_ATTR_PREFIX_LEN..]);
            }
        });
    }

    /// Calls `f` with the history prefix `E|entity|attr|value` of every
    /// value `entity.attr` has ever had in the index this view reads, in
    /// key order (value-encoding order, value references aside).
    pub(super) fn for_each_e_history(
        &self,
        entity: EntityId,
        attr: AttrId,
        f: impl FnMut(&mut Vec<u8>),
    ) {
        let prefix = key::e_attr_prefix(entity, attr);
        let world = self.world;
        // Keys in both E indexes are only ever built by `key::e_fact_key`
        // (the latest one without its `^tx`) from a successful
        // `Value::encode`, so they always parse.
        if self.latest {
            let value_end = |k: &[u8]| {
                key::E_ATTR_PREFIX_LEN
                    + key::latest_e_value_and_tick(k)
                        .expect("invariant: E_latest keys are E keys without their ^tx")
                        .0
                        .len()
            };
            for_each_history(&world.indexes.e_latest, &prefix, value_end, self.work, f);
        } else {
            let value_end = |k: &[u8]| {
                key::E_ATTR_PREFIX_LEN
                    + key::e_value_bytes(k)
                        .expect("invariant: E index keys are built only by key::e_fact_key")
                        .len()
            };
            for_each_history(&world.indexes.e_index, &prefix, value_end, self.work, f);
        }
    }

    /// The current entry of every `E` key under `attr_prefix` (`E|e|a|`) in
    /// this canon, `DELETED` ones left out, as `(tick, value encoding, op,
    /// precision)` in key order.
    pub(in crate::world) fn e_current<'v>(
        &'v self,
        attr_prefix: &'v [u8],
    ) -> Vec<(Tick, &'v [u8], Op, Precision)> {
        let world = self.world;
        if self.latest {
            under(&world.indexes.e_latest, attr_prefix, self.work)
                .map(|(k, op)| {
                    let (value, tick) = key::latest_e_value_and_tick(k)
                        .expect("invariant: E_latest keys are E keys without their ^tx");
                    (tick, value, *op, self.precision_at(k))
                })
                .collect()
        } else {
            current_entries_metered(&world.indexes.e_index, attr_prefix, self.canon, self.work)
                .map(|(k, op)| {
                    let (value, tick) = key::e_value_and_tick(k)
                        .expect("invariant: E index keys are built only by key::e_fact_key");
                    (tick, value, op, self.precision_at(k))
                })
                .collect()
        }
    }

    /// The precision of the fact stored at `E` key `k` of the index this
    /// view reads (`E_latest` keys at the latest canon, main `E` keys
    /// otherwise): [`Precision::Exact`] unless a vague one is recorded.
    pub(super) fn precision_at(&self, k: &[u8]) -> Precision {
        let precisions = if self.latest {
            &self.world.indexes.e_latest_precision
        } else {
            &self.world.indexes.e_precision
        };
        precisions.get(k).copied().unwrap_or_default()
    }

    /// The precision of the fact an `R` entry mirrors: the `E` entry of
    /// `(source, attr, Ref(target))` at `tick` (and `tx`, for a main-index
    /// read). Builds that `E` key only if the world holds any vague tick.
    pub(super) fn r_precision(
        &self,
        source: EntityId,
        attr: AttrId,
        target: EntityId,
        tick: Tick,
        tx: TxId,
    ) -> Precision {
        let world = self.world;
        if world.indexes.e_precision.is_empty() {
            return Precision::Exact;
        }
        let value = Value::Ref(target)
            .encode()
            .expect("invariant: a ref value always encodes");
        let k = key::e_fact_key(source, attr, &value, tick, tx);
        if self.latest {
            self.precision_at(key::without_tx(&k))
        } else {
            self.precision_at(&k)
        }
    }

    /// The current entry of every `R` key under `R|target|attr|` in this
    /// canon, `DELETED` ones left out, as `(source, tick, op, precision)` in
    /// key order.
    pub(in crate::world) fn r_current(
        &self,
        target: EntityId,
        attr: AttrId,
    ) -> Vec<(EntityId, Tick, Op, Precision)> {
        let world = self.world;
        let attr_prefix = key::r_attr_prefix(target, attr);
        if self.latest {
            under(&world.indexes.r_latest, &attr_prefix, self.work)
                .map(|(k, op)| {
                    let (source, tick) = key::latest_r_source_and_tick(k)
                        .expect("invariant: R_latest keys are R keys without their ^tx");
                    // The latest path ignores the tx.
                    let precision = self.r_precision(source, attr, target, tick, TxId(0));
                    (source, tick, *op, precision)
                })
                .collect()
        } else {
            current_entries_metered(&world.indexes.r_index, &attr_prefix, self.canon, self.work)
                .map(|(k, op)| {
                    let (_, _, source, tick, tx) =
                        key::decode_r_key(k).expect("invariant: R index keys are fixed-width");
                    let precision = self.r_precision(source, attr, target, tick, tx);
                    (source, tick, op, precision)
                })
                .collect()
        }
    }
}

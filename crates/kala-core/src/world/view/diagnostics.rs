//! Evidence for doctor findings at the view's pinned canon.

use super::View;
use crate::id::{AttrId, EdgeId, EntityId};
use crate::key;
use crate::log::{EntryBody, EntryId};
use crate::overlap::{Overlap, Side};
use crate::tick::Tick;
use crate::value::Value;
use crate::world::journal::{StoredEntry, as_fact};
use crate::world::{FactDef, Mark, Op, TxId};
use std::collections::HashMap;

impl View<'_> {
    /// The entries visible in this canon that store something at a key
    /// (facts, `Revised` facts and `DELETED` markers), in log order, with
    /// their tx and key.
    fn visible_keyed_entries(&self) -> impl Iterator<Item = (EntryId, &StoredEntry, FactDef)> + '_ {
        let canon = self.canon;
        let world = self.world;
        world
            .journal
            .indexed_entries()
            .take_while(move |(_, e)| e.tx <= canon)
            .filter_map(|(id, e)| {
                let (entity, attr, value, tick, op) = match &e.body {
                    EntryBody::Deleted {
                        entity,
                        attr,
                        value,
                        tick,
                        ..
                    } => (*entity, *attr, value, *tick, Op::Assert),
                    body => {
                        let (entity, attr, value, tick, op, _) = as_fact(body)?;
                        (entity, attr, value, tick, op)
                    }
                };
                // Kept entries were applied, so their values encode.
                Some((
                    id,
                    e,
                    world.stored_fact_def(entity, attr, value, tick, op).ok()?,
                ))
            })
    }

    /// Every cardinality overlap in this canon ([`View::overlaps`] of every
    /// attribute, in schema order), each with the newest tx `<=` canon of an
    /// entry touching its `(entity, attr, side)` as `Catalog::touched_sides`
    /// judges a write: doctor's `since` tag.
    pub(crate) fn tagged_overlaps(&self) -> Vec<(TxId, Overlap)> {
        let world = self.world;
        let mut touched: HashMap<(EntityId, AttrId, Side), TxId> = HashMap::new();
        for (_, e, fact) in self.visible_keyed_entries() {
            for side in world.catalog.touched_sides(std::iter::once(&fact)) {
                let tx = touched.entry(side).or_insert(e.tx);
                *tx = (*tx).max(e.tx);
            }
        }
        let mut out = Vec::new();
        for (i, _) in world.catalog.attributes.iter().enumerate() {
            let attr = AttrId(i as u32);
            let Some(def) = self.definition(attr) else {
                continue;
            };
            let overlaps = self
                .overlaps(&def.name)
                .expect("invariant: every schema attribute is known by its name");
            out.extend(overlaps.into_iter().map(|o| {
                // Every overlap's side has entries, so it was touched.
                let tx = touched
                    .get(&(o.entity, attr, o.side))
                    .copied()
                    .unwrap_or(self.canon);
                let history = &world.catalog.attribute_history[attr.0 as usize];
                let schema_tx = history
                    .iter()
                    .rev()
                    .find(|(tx, _)| *tx <= self.canon)
                    .map_or(TxId(0), |(tx, _)| *tx);
                (tx.max(schema_tx), o)
            }));
        }
        out
    }

    /// Every property assert on an edge whose current entry in this canon
    /// is an assert at a tick where the edge's own triple doesn't hold in
    /// this canon, in entry order, as `(tag, entry, edge, attr name, tick)`.
    /// `entry` is the key's current entry (the base fact or its last
    /// `Revised`); `tag` is the newer of its tx and the newest tx `<=` canon
    /// of an entry on the edge's triple: doctor's `since` tag. Property
    /// retracts are never reported: cleaning up at the edge's end is normal.
    pub(crate) fn unasserted_edge_properties(&self) -> Vec<(TxId, EntryId, EdgeId, String, Tick)> {
        // Per key: its current entry (the last one in log order); per
        // history `E|e|a|v`: the newest tx writing to it.
        type Current = (EntryId, TxId, Mark, EdgeId, FactDef);
        let mut current: HashMap<(Vec<u8>, Tick), Current> = HashMap::new();
        let mut history_tx: HashMap<Vec<u8>, TxId> = HashMap::new();
        for (id, e, fact) in self.visible_keyed_entries() {
            let prefix = key::e_value_prefix(fact.entity, fact.attr, &fact.value);
            // An edge's own triple may have an edge as its source.
            let tx = history_tx.entry(prefix.clone()).or_insert(e.tx);
            *tx = (*tx).max(e.tx);
            let Some(edge) = fact.entity.as_edge() else {
                continue;
            };
            let mark = match e.body {
                EntryBody::Deleted { .. } => Mark::Deleted,
                _ => Mark::from(fact.op),
            };
            current.insert((prefix, fact.tick), (id, e.tx, mark, edge, fact));
        }
        let mut out: Vec<_> = current
            .into_values()
            .filter(|(_, _, mark, _, _)| *mark == Mark::Assert)
            .filter_map(|(entry, tx, _, edge, fact)| {
                let i = usize::try_from(edge.seq().checked_sub(1)?).ok()?;
                let &(source, attr, target) = self
                    .world
                    .catalog
                    .edges
                    .get(i)
                    .expect("invariant: a kept entry's edge subject is defined");
                let value = Value::Ref(target)
                    .encode()
                    .expect("invariant: a ref value always encodes");
                let mut triple = key::e_value_prefix(source, attr, &value);
                if self.holds_e(&mut triple, fact.tick) {
                    return None;
                }
                let tag = history_tx.get(&triple).map_or(tx, |t| tx.max(*t));
                let name = self.world.catalog.attributes[fact.attr.0 as usize]
                    .name
                    .clone();
                Some((tag, entry, edge, name, fact.tick))
            })
            .collect();
        out.sort_unstable_by_key(|f| f.1);
        out
    }
}

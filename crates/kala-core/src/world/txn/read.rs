//! Transaction-local reads (`values_at`, `entry_at_tick`, relationship and edge queries).

use super::{FactRequest, HeldValues, TickOccupant, Txn};
use crate::error::{Error, WorkInterruptReason};
use crate::id::{EdgeId, EntityId};
use crate::key;
use crate::log::{EntryBody, EntryId};
use crate::store::OrderedKv;
use crate::tick::{Precision, Tick};
use crate::value::{Value, ValueType};
use crate::world::delete;
use crate::world::index::{self, holds};
use crate::world::meter::{Work, WorkMeter};
use crate::world::{Change, DeprecatedWrites, Direction, Op, TxId, World};
use std::collections::BTreeMap;

impl Txn<'_> {
    /// Values held at a tick, including earlier staged operations. This is a
    /// read only: language-level replacement still writes explicit primitives.
    /// Distinct-value walks and seeks charge `meter`. At most `limit` values are
    /// retained: when more are held, [`HeldValues::more`] is set (not an
    /// error, so a caller can say exactly that). Exceeding `max_bytes` encoded
    /// bytes (at most 16 MiB) or the meter is [`Error::WorkInterrupted`].
    pub fn values_at(
        &self,
        entity: EntityId,
        attr: &str,
        tick: Tick,
        limit: usize,
        max_bytes: usize,
        meter: &WorkMeter<'_>,
    ) -> Result<HeldValues, Error> {
        if self.s.poisoned {
            return Err(Error::TransactionAborted);
        }
        let resolved = self
            .world
            .catalog
            .resolve_neighbor_attr(attr, Direction::Out);
        let (attr_id, direction) = self.or_absent(attr, resolved)?;
        if !self
            .world
            .catalog
            .is_defined_staged(&self.s.staging.ids, entity)
        {
            return Err(Error::UnknownEntity(entity));
        }
        let def = &self.world.catalog.attributes[attr_id.0 as usize];
        // The read `[:set …]` decides from: a newer entry on this entity
        // and attribute invalidates it.
        self.note_key(entity, attr_id, &def.name, direction.reads_out());
        let work = Work(Some(meter));
        let layers = [&self.world.indexes.e_index, &self.s.staging.staged];
        let marker = self
            .world
            .catalog
            .attr_by_name
            .get(crate::RETIRED_ATTRIBUTE)
            .copied();
        if marker.is_none() {
            self.note_undeclared_attr(crate::RETIRED_ATTRIBUTE);
        }
        let committed = self.world.retirement();
        let retired = |id| {
            marker.is_some_and(|attr| {
                self.world
                    .catalog
                    .find_node_endpoint(id, Some(&self.s.staging.ids), work, |node| {
                        self.note_key(node, attr, crate::RETIRED_ATTRIBUTE, true);
                        // A node with no committed retirement can only
                        // have one staged by this transaction.
                        let layers = if committed.is_some_and(|r| r.nodes.contains(&node)) {
                            &layers[..]
                        } else {
                            &layers[1..]
                        };
                        holds(
                            layers,
                            &mut delete::retirement_prefix(node, attr),
                            tick,
                            TxId(u64::MAX),
                            work,
                        )
                        .then_some(())
                    })
                    .is_some()
            })
        };
        if retired(entity) {
            return work.finish(Ok(HeldValues {
                values: Vec::new(),
                more: false,
            }));
        }
        let mut values = BTreeMap::new();
        let mut bytes = 0usize;
        let mut error = None;
        let mut more = false;
        let mut keep = |encoding: &[u8]| {
            if error.is_some() || more || values.contains_key(encoding) {
                return;
            }
            if marker.is_some()
                && def.value_type == ValueType::Ref
                && matches!(Value::decode(encoding), Ok(Value::Ref(id)) if retired(id))
            {
                return;
            }
            if values.len() >= limit {
                more = true;
                return;
            }
            if bytes.saturating_add(encoding.len()) > max_bytes.min(crate::MAX_ENTRY_BYTES) {
                error = Some(Error::WorkInterrupted {
                    reason: WorkInterruptReason::Limit,
                });
                return;
            }
            match Value::decode(encoding) {
                Ok(value) => {
                    bytes += encoding.len();
                    values.insert(encoding.to_vec(), value);
                }
                Err(e) => error = Some(Error::Value(e)),
            }
        };
        let mut read = |prefix: &mut Vec<u8>| {
            if !holds(&layers, prefix, tick, TxId(u64::MAX), work) {
                return;
            }
            let part = &prefix[key::E_ATTR_PREFIX_LEN..];
            let encoding = if def.value_type == ValueType::Str && !def.indexed {
                key::ValueRef::from_key_bytes(part).and_then(|r| {
                    self.s
                        .staging
                        .ids
                        .values
                        .resolve(r)
                        .or_else(|| self.world.indexes.values.resolve(r))
                })
            } else {
                Some(part)
            };
            if let Some(encoding) = encoding {
                keep(encoding);
            }
        };
        if direction.reads_out() {
            let prefix = key::e_attr_prefix(entity, attr_id);
            for index in layers {
                index::for_each_history(
                    index,
                    &prefix,
                    |k| key::E_ATTR_PREFIX_LEN + key::e_value_bytes(k).map_or(0, |v| v.len()),
                    work,
                    &mut read,
                );
            }
        }
        if direction.reads_in() || self.world.catalog.is_bidirectional(attr_id) {
            // Committed reverse histories identify partners. Judge their E keys
            // against both layers so staged retracts/corrections are visible.
            let mut reverse = |source: EntityId| {
                let mut prefix = key::e_value_prefix(
                    source,
                    attr_id,
                    &Value::Ref(entity).encode().expect("ref encoding"),
                );
                if holds(&layers, &mut prefix, tick, TxId(u64::MAX), work) {
                    keep(&Value::Ref(source).encode().expect("ref encoding"));
                }
            };
            index::for_each_history(
                &self.world.indexes.r_index,
                &key::r_attr_prefix(entity, attr_id),
                |_| key::R_SOURCE_PREFIX_LEN,
                work,
                |p| {
                    if let Some(source) = key::r_source(p) {
                        reverse(source);
                    }
                },
            );
            for (source, attr) in self.s.staging.incoming.get(&entity).into_iter().flatten() {
                if !work.add(1) {
                    break;
                }
                if *attr == attr_id {
                    reverse(*source);
                }
            }
        }
        meter.check()?;
        if let Some(error) = error {
            return Err(error);
        }
        Ok(HeldValues {
            values: values.into_values().collect(),
            more,
        })
    }

    /// The entry currently occupying a value's exact tick: one this transaction
    /// staged earlier, else a committed one. Used to explain same-tick errors.
    /// A staged entry is reported by position, never by a provisional entry ID.
    pub fn entry_at_tick(
        &self,
        entity: EntityId,
        attr: &str,
        value: &Value,
        tick: Tick,
        meter: &WorkMeter<'_>,
    ) -> Result<Option<TickOccupant>, Error> {
        let fact = self.world.prepare_fact(
            &self.s.staging.ids,
            FactRequest {
                entity,
                attr,
                value,
                tick,
                op: Op::Assert,
                precision: Precision::Exact,
                deprecated: DeprecatedWrites::Correction,
            },
        )?;
        let work = Work(Some(meter));
        let mut prefix = key::e_value_prefix(fact.entity, fact.attr, fact.key_value());
        key::push_seek_tick(&mut prefix, tick);
        if !work.add(1) {
            meter.check()?;
        }
        if self
            .s
            .staging
            .staged
            .scan_from(&prefix)
            .next()
            .is_some_and(|(k, _)| k.starts_with(&prefix))
        {
            for (position, entry) in self.s.staging.entries.iter().enumerate().rev() {
                if !work.add(1) {
                    meter.check()?;
                }
                let (f, mark) = entry.key_and_mark();
                if (f.entity, f.attr, &f.value, f.tick)
                    == (fact.entity, fact.attr, &fact.value, tick)
                {
                    return Ok(mark.op().map(|op| TickOccupant::Staged { position, op }));
                }
            }
        }
        if !work.add(1) {
            meter.check()?;
        }
        let Some((key, mark)) = self
            .world
            .indexes
            .e_index
            .scan_from(&prefix)
            .next()
            .filter(|(k, _)| k.starts_with(&prefix))
        else {
            return Ok(None);
        };
        if mark.op().is_none() {
            return Ok(None);
        }
        let Some(tx) = key::e_key_tx(key) else {
            return Ok(None);
        };
        let entries = self.world.journal.entries();
        // Locate the owning transaction without walking unrelated later history.
        let start = entries.partition_point(|e| e.tx < tx);
        let end = entries.partition_point(|e| e.tx <= tx);
        for index in (start..end).rev() {
            let entry = &entries[index];
            if !work.add(1) {
                meter.check()?;
            }
            let (e, a, v, t, op) = match &entry.body {
                EntryBody::Fact {
                    entity,
                    attr,
                    value,
                    tick,
                    op,
                    ..
                }
                | EntryBody::Revised {
                    entity,
                    attr,
                    value,
                    tick,
                    op,
                    ..
                } => (*entity, *attr, value, *tick, Some(*op)),
                EntryBody::Deleted {
                    entity,
                    attr,
                    value,
                    tick,
                    ..
                } => (*entity, *attr, value, *tick, None),
                _ => continue,
            };
            let matches_value = match fact.target {
                Some(target) => v == &Value::Ref(target),
                None => v == value,
            };
            if e == fact.entity && a == fact.attr && t == tick && matches_value {
                return Ok(op.map(|op| TickOccupant::Committed {
                    entry: self.world.journal.id_at(index),
                    op,
                }));
            }
        }
        Ok(None)
    }

    /// Current committed correction target (staged corrections of it are refused).
    /// A read of the entry's chain: under optimistic concurrency a newer
    /// correction of it conflicts with this transaction's commit.
    pub fn current_change(&self, entry: EntryId) -> Result<Change, Error> {
        let target = self.world.correction_target(entry)?;
        self.note_chain(target.base, entry, target.fact.attr);
        Ok(Change {
            tick: target.fact.tick,
            op: target.fact.op,
            precision: target.fact.precision,
            value: target.value,
        })
    }

    /// Resolve the stored orientation of a relationship name, flipping endpoints
    /// for an inverse name. An unknown name stays as written for schema inference.
    pub fn relationship<'a>(
        &'a self,
        source: EntityId,
        attr: &'a str,
        target: EntityId,
    ) -> (EntityId, &'a str, EntityId) {
        if let Some(id) = self.world.catalog.inverse_by_name.get(attr) {
            (
                target,
                &self.world.catalog.attributes[id.0 as usize].name,
                source,
            )
        } else {
            (source, attr, target)
        }
    }

    /// Look up the stored triple for a committed or provisionally interned edge.
    pub fn edge(&self, id: EdgeId) -> Option<(EntityId, String, EntityId)> {
        if let Some(triple) = self.world.edge(id) {
            return Some(triple);
        }
        let index = usize::try_from(id.seq().checked_sub(1)?)
            .ok()?
            .checked_sub(self.world.catalog.edges.len())?;
        let edge = self.s.staging.ids.edges.get(index)?;
        Some((
            edge.source,
            self.world.catalog.attr_name(edge.attr)?.to_owned(),
            edge.target,
        ))
    }

    /// The edge interned for `(source, attr, target)`, as
    /// [`World::edge_id`] but also seeing edges interned earlier in this
    /// transaction.
    pub fn edge_id(&self, source: EntityId, attr: &str, target: EntityId) -> Option<EdgeId> {
        let attr = *self.world.catalog.attr_by_name.get(attr)?;
        self.world
            .catalog
            .edge_of(&self.s.staging.ids, source, attr, target)
    }
}

impl World {
    /// The current fact in an entry's correction chain, at the latest canon.
    /// Accepts the same entry IDs as [`World::correct`] and returns the same
    /// target errors (including a chain already deleted). This is a read only;
    /// it does not validate or stage a proposed replacement.
    pub fn current_change(&self, entry: EntryId) -> Result<Change, Error> {
        let target = self.correction_target(entry)?;
        Ok(Change {
            tick: target.fact.tick,
            op: target.fact.op,
            precision: target.fact.precision,
            value: target.value,
        })
    }
}

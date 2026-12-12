//! Node lifetime validation and the incident facts retracted by Cypher DELETE.
use super::ids::StagedIds;
use super::index::{self, Index, holds, tick_after};
use super::meter::{Work, WorkMeter};
use super::txn::{Txn, TxnState};
use super::{FactDef, IdSet, Op, TxId, World, WriteResult};
use crate::error::{Error, WorkInterruptReason};
use crate::id::{AttrId, EntityId};
use crate::key;
use crate::schema::Kind;
use crate::tick::Tick;
use crate::value::{Value, ValueType};
use std::collections::{BTreeMap, HashSet};

impl Txn<'_> {
    pub(super) fn validate_lifetime(&self, fact: &FactDef) -> Result<(), Error> {
        let meter = self
            .deadline()
            .map(|deadline| WorkMeter::new().with_deadline(Some(deadline)));
        self.world
            .validate_lifetime(fact, Some(&self.s), Work(meter.as_ref()))
    }

    /// End this node's visibility from the specified tick. Its definition
    /// and all earlier canon remain available. DELETE uses this after
    /// staging the permitted state retractions.
    pub fn retire_node(&mut self, entity: EntityId, tick: Tick) -> Result<WriteResult, Error> {
        if self.attribute(crate::RETIRED_ATTRIBUTE).is_none() {
            self.declare_attribute(crate::schema::retirement_definition())?;
        }
        self.assert(
            entity,
            crate::RETIRED_ATTRIBUTE,
            Value::Bool(true),
            Some(tick),
        )
    }

    /// The node's state at a tick, including earlier staged writes, in
    /// deterministic stored-key order. Ref states are returned in their stored
    /// orientation, including incoming references. Events are retained, and
    /// so are the values of deprecated attributes: both are skipped, as
    /// states to retract and as relationships that block a plain delete.
    ///
    /// A plain delete refuses any held relationship. The operation count,
    /// value bytes, key work and deadline bound this read before staging.
    pub fn delete_facts(
        &self,
        entity: EntityId,
        tick: Tick,
        detach: bool,
        remaining: usize,
        meter: &WorkMeter<'_>,
    ) -> Result<Vec<(EntityId, String, Value)>, Error> {
        meter.check()?;
        if self.s.poisoned {
            return Err(Error::TransactionAborted);
        }
        if !self
            .world
            .catalog
            .is_defined_staged(&self.s.staging.ids, entity)
        {
            return Err(Error::UnknownEntity(entity));
        }
        self.note_read_entity(entity);
        let work = Work(Some(meter));
        let layers = [&self.world.indexes.e_index, &self.s.staging.staged];
        self.world
            .check_retirement(entity, tick, Some(&self.s), &layers, work)?;
        let mut facts = BTreeMap::new();
        let mut bytes = crate::MAX_ENTRY_BYTES;
        // Every source of candidate histories (E, R, and staged incoming
        // entries) is judged against the same committed + staged E layers.
        let mut visit = |source, attr: AttrId, prefix: &mut Vec<u8>| {
            let def = &self.world.catalog.attributes[attr.0 as usize];
            // Events are never retracted in story time and a deprecated
            // attribute's values are frozen (its retract would be refused):
            // neither is a state to end, and neither blocks a plain delete,
            // which could otherwise never succeed for such a node.
            if def.kind == Kind::Event || def.deprecated {
                return Ok(());
            }
            if facts.contains_key(prefix.as_slice())
                || !holds(&layers, prefix, tick, TxId(u64::MAX), work)
            {
                return Ok(());
            }
            if !detach && def.value_type == ValueType::Ref {
                return Err(Error::ConnectedEntity {
                    name: self.format_id(entity),
                    handle: self.handle_of(entity).map(str::to_owned),
                    tick,
                });
            }
            if facts.len() >= remaining {
                return Err(Error::DeleteLimit);
            }
            let part = &prefix[key::E_ATTR_PREFIX_LEN..];
            let encoded = if let Some(id) = key::ValueRef::from_key_bytes(part) {
                self.s
                    .staging
                    .ids
                    .values
                    .resolve(id)
                    .or_else(|| self.world.indexes.values.resolve(id))
                    .ok_or_else(|| Error::Corrupt("unresolved string in a fact index".into()))?
            } else {
                part
            };
            bytes = bytes
                .checked_sub(encoded.len().saturating_add(def.name.len()))
                .ok_or(Error::WorkInterrupted {
                    reason: WorkInterruptReason::Limit,
                })?;
            facts.insert(
                prefix.clone(),
                (source, def.name.clone(), Value::decode(encoded)?),
            );
            Ok(())
        };
        self.world.visit_incident(
            entity,
            &layers,
            self.s.staging.incoming.get(&entity),
            work,
            &mut visit,
        )?;
        meter.check()?;
        Ok(facts.into_values().collect())
    }
}

/// The retirement marker and every node with a committed retirement entry
/// in any canon, including entries a later correction deleted. A node
/// outside `nodes` is retired at no tick of any canon, so its lifetime test
/// is a hash probe. A node inside still needs the tick and canon seek.
#[derive(Clone, Copy, Debug)]
pub(super) struct Retirement<'w> {
    pub(super) attr: AttrId,
    pub(super) nodes: &'w IdSet,
}

impl World {
    /// `None` while no retirement has been committed. The node set is the
    /// planner's per-attribute entity set: derived from the journal on
    /// replay, carried by checkpoints and only ever added to.
    pub(super) fn retirement(&self) -> Option<Retirement<'_>> {
        let attr = *self.catalog.attr_by_name.get(crate::RETIRED_ATTRIBUTE)?;
        let nodes = &self.indexes.attr_counts.get(&attr)?.entities;
        Some(Retirement { attr, nodes })
    }

    /// Walk committed and staged histories in the same orientation as E.
    fn visit_incident(
        &self,
        entity: EntityId,
        layers: &[&Index],
        staged_incoming: Option<&std::collections::BTreeSet<(EntityId, AttrId)>>,
        work: Work<'_>,
        mut visit: impl FnMut(EntityId, AttrId, &mut Vec<u8>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let outgoing = key::e_attr_prefix(entity, AttrId(0));
        for index in layers {
            index::try_for_each_history(
                *index,
                &outgoing[..key::ENTITY_PREFIX_LEN],
                |k| key::E_ATTR_PREFIX_LEN + key::e_value_bytes(k).map_or(0, |v| v.len()),
                work,
                |prefix| {
                    let attr = key::history_attribute(prefix)
                        .ok_or_else(|| Error::Corrupt("incomplete fact index key".into()))?;
                    visit(entity, attr, prefix)
                },
            )?;
        }
        let target_value = Value::Ref(entity).encode()?;
        let mut incoming = |source, attr| {
            visit(
                source,
                attr,
                &mut key::e_value_prefix(source, attr, &target_value),
            )
        };
        let reverse = key::r_attr_prefix(entity, AttrId(0));
        index::try_for_each_history(
            &self.indexes.r_index,
            &reverse[..key::ENTITY_PREFIX_LEN],
            |_| key::R_SOURCE_PREFIX_LEN,
            work,
            |prefix| {
                let source = key::r_source(prefix)
                    .ok_or_else(|| Error::Corrupt("incomplete reverse index key".into()))?;
                let attr = key::history_attribute(prefix)
                    .ok_or_else(|| Error::Corrupt("incomplete reverse index key".into()))?;
                incoming(source, attr)
            },
        )?;
        // The private overlay has a forward index only; the staged refs
        // that point at this node are found through `incoming` (kept as
        // entries are staged), so the cost is theirs, not the size of the
        // transaction. They include corrections and retractions, so consult
        // holds for each.
        for (source, attr) in staged_incoming.into_iter().flatten() {
            if !work.add(1) {
                break;
            }
            incoming(*source, *attr)?;
        }
        work.finish(Ok(()))
    }

    pub(super) fn validate_lifetime(
        &self,
        fact: &FactDef,
        staged: Option<&TxnState>,
        work: Work<'_>,
    ) -> Result<(), Error> {
        let Some(&marker) = self.catalog.attr_by_name.get(crate::RETIRED_ATTRIBUTE) else {
            return Ok(());
        };
        let indexes = [
            &self.indexes.e_index,
            staged.map_or(&self.indexes.e_index, |s| &s.staging.staged),
        ];
        let layers = &indexes[..if staged.is_some() { 2 } else { 1 }];
        if fact.attr == marker {
            if fact.entity.is_edge()
                || fact.op != Op::Assert
                || fact.value != Value::Bool(true).encode()?
            {
                return Err(Error::Schema(
                    "node retirement requires a true assertion on a node".into(),
                ));
            }
            self.check_retirement(fact.entity, fact.tick, staged, layers, work)?;
        } else {
            let committed = self.retirement();
            for subject in std::iter::once(fact.entity).chain(fact.target) {
                let conflict = self.catalog.find_node_endpoint(
                    subject,
                    staged.map(|s| &s.staging.ids),
                    work,
                    |entity| {
                        // A node with no committed retirement can only
                        // have one staged by this transaction.
                        let layers = if committed.is_some_and(|r| r.nodes.contains(&entity)) {
                            layers
                        } else {
                            &layers[1..]
                        };
                        if layers.is_empty() {
                            return None;
                        }
                        let prefix = retirement_prefix(entity, marker);
                        let (key, _) =
                            index::seek_entry(layers, &prefix, &prefix, TxId(u64::MAX), work)?;
                        let retirement = tick_after(key, prefix.len());
                        (retirement <= fact.tick).then_some(Error::RetirementConflict {
                            entity,
                            retirement,
                            fact: fact.tick,
                        })
                    },
                );
                if let Some(error) = conflict {
                    return Err(error);
                }
            }
        }
        work.finish(Ok(()))
    }

    /// A fact on an edge (including a nested edge property) also depends on
    /// its endpoints. Walk those edge identities, never the neighboring nodes.
    fn check_retirement(
        &self,
        entity: EntityId,
        tick: Tick,
        staged: Option<&TxnState>,
        layers: &[&Index],
        work: Work<'_>,
    ) -> Result<(), Error> {
        let maximum = self
            .indexes
            .latest_tick()
            .max(staged.map_or(Tick(i64::MIN), |s| s.current_tick()));
        if tick >= maximum {
            return Ok(());
        }
        let empty = StagedIds::default();
        let ids = staged.map_or(&empty, |s| &s.staging.ids);
        let mut pending = vec![entity];
        let mut seen = HashSet::from([entity]);
        while let Some(subject) = pending.pop() {
            self.visit_incident(
                subject,
                layers,
                staged.and_then(|s| s.staging.incoming.get(&subject)),
                work,
                |source, attr, prefix| {
                    check_later_fact(entity, tick, layers, prefix, work)?;
                    if self.catalog.attributes[attr.0 as usize].value_type == ValueType::Ref
                        && let Ok(Value::Ref(target)) =
                            Value::decode(&prefix[key::E_ATTR_PREFIX_LEN..])
                        && let Some(edge) = self.catalog.edge_of(ids, source, attr, target)
                        && seen.insert(EntityId::from(edge))
                    {
                        pending.push(edge.into());
                    }
                    Ok(())
                },
            )?;
        }
        work.finish(Ok(()))
    }
}

fn check_later_fact(
    entity: EntityId,
    retirement: Tick,
    layers: &[&Index],
    prefix: &[u8],
    work: Work<'_>,
) -> Result<(), Error> {
    if let Some((key, _)) = index::seek_entry(layers, prefix, prefix, TxId(u64::MAX), work) {
        let fact = tick_after(key, prefix.len());
        if fact > retirement {
            return Err(Error::RetirementConflict {
                entity,
                retirement,
                fact,
            });
        }
    }
    Ok(())
}

pub(super) fn retirement_prefix(entity: EntityId, attr: AttrId) -> Vec<u8> {
    key::e_value_prefix(
        entity,
        attr,
        &Value::Bool(true).encode().expect("boolean encoding"),
    )
}

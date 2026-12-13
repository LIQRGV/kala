//! Replay recorded calls on the caught-up world and resolve provisional IDs.

use super::{Concurrency, Finalized, FinalizedOp, IdMap, TickMoved};
use crate::error::{Conflict, ConflictKey, Error};
use crate::id::{EdgeId, EntityId};
use crate::log::{EntryId, WriterLock};
use crate::schema::{AttrDef, AttributeOptions, Cardinality, MigrationOptions};
use crate::tick::{Precision, Tick};
use crate::value::{Value, ValueType};
use crate::world::txn::CommitResult;
use crate::world::{Correction, Op, TxId, Txn};
use std::collections::HashMap;

/// One operation of a transaction, as the caller made it: what
/// [`Txn::finalize`] makes again. Attributes and node types are names;
/// entity IDs (subjects and `ref` values) may be provisional.
#[derive(Debug)]
pub(in crate::world) enum Call {
    Create {
        node_type: String,
        handle: Option<String>,
        /// The provisional ID it returned.
        id: EntityId,
    },
    FindOrCreate {
        node_type: String,
        handle: String,
        id: EntityId,
        created: bool,
    },
    Write {
        entity: EntityId,
        attr: String,
        value: Value,
        /// The tick the write resolved to.
        tick: Tick,
        op: Op,
        precision: Precision,
    },
    RetractUnknownStart {
        entity: EntityId,
        attr: String,
        value: Value,
        tick: Tick,
        precision: Precision,
    },
    Correct {
        entry: EntryId,
        correction: Correction,
        /// The chain it corrected, by base entry, and the chain's
        /// revision in the world the transaction began on.
        chain: Option<(EntryId, u32)>,
    },
    InferWriteAttribute {
        name: String,
        value: Value,
        op: Op,
    },
    /// [`Txn::write_inferring`]: the inference and the write it guards.
    InferredWrite {
        entity: EntityId,
        attr: String,
        value: Value,
        tick: Tick,
        op: Op,
        precision: Precision,
    },
    InferAttribute {
        name: String,
        value: Value,
    },
    InferAttributeWith {
        name: String,
        value_type: ValueType,
        options: AttributeOptions,
    },
    InferNodeType(String),
    DeclareAttribute(AttrDef),
    DeclareAttributeWith {
        name: String,
        value_type: ValueType,
        options: AttributeOptions,
    },
    DeclareNodeType(String),
    Rename {
        old: String,
        new: String,
    },
    Deprecate(String),
    SetCardinality {
        name: String,
        cardinality: Cardinality,
    },
    WorldSetting {
        key: String,
        value: String,
    },
    Migrate {
        name: String,
        options: MigrationOptions,
    },
}

/// A recorded operation and the edges it interned.
#[derive(Debug)]
pub(in crate::world) struct Recorded {
    call: Call,
    /// Each edge the operation interned: its provisional ID and its triple,
    /// the attribute by the name it had when the operation finished.
    edges: Vec<(EdgeId, EntityId, String, EntityId)>,
}

impl Txn<'_> {
    /// The warning of a commit whose tick-less writes landed on the latest
    /// tick the transaction began with (`ops`: its recorded operations)
    /// while the world it is committed over has another latest tick.
    pub(in crate::world) fn tick_moved(&self, ops: &[Recorded]) -> Option<TickMoved> {
        let from = self.s.staging.base_tick;
        let to = self.world.latest_tick();
        // A transaction that records operations knows whether a write that
        // fell back to the base tick was actually made (not only resolved).
        let used = self.s.tracking.used_base_tick.get()
            && (!self.s.tracking.track
                || ops.iter().any(|r| {
                    matches!(
                        r.call,
                        Call::Write { .. }
                            | Call::InferredWrite { .. }
                            | Call::RetractUnknownStart { .. }
                    )
                }));
        (used && to != from).then_some(TickMoved { from, to })
    }

    /// Runs one public write operation `f` and, if it succeeds, records it
    /// (as `call` describes it) for [`Txn::finalize`], with the edges it
    /// interned. An operation made inside another isn't recorded: the outer
    /// one is made again as a whole. Nothing is recorded by a transaction
    /// that can't find the world changed at commit (in memory, or holding
    /// the lock since it began), so `call` isn't run and nothing is cloned.
    pub(in crate::world) fn recorded<T>(
        &mut self,
        call: impl FnOnce(&T) -> Call,
        f: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        if !self.s.tracking.track || self.s.tracking.nested {
            return f(self);
        }
        let edges_before = self.s.staging.ids.edges.len();
        self.s.tracking.nested = true;
        let result = f(self);
        self.s.tracking.nested = false;
        if let Ok(value) = &result {
            let edges = self.s.staging.ids.edges[edges_before..]
                .iter()
                .map(|e| {
                    let attr = self.world.catalog.attributes[e.attr.0 as usize]
                        .name
                        .clone();
                    (e.id, e.source, attr, e.target)
                })
                .collect();
            self.s.tracking.ops.push(Recorded {
                call: call(value),
                edges,
            });
        }
        result
    }

    /// What a commit does when `applied` (> 0) transactions were appended
    /// to the log since this transaction began. It holds the writer lock
    /// `held` (released on every path out of here), the world is caught up
    /// with those transactions and has its committed schema, and
    /// everything this transaction staged is relative to the world it
    /// began on, so none of it is used: the recorded operations are.
    ///
    /// Optimistic mode first checks the read set against the new entries.
    /// Then the operations are made again, in order, in a new transaction
    /// on the caught-up world that holds the lock: exactly what a caller
    /// making them now would stage, except that tick-less writes keep the
    /// latest tick this transaction began with (every write was recorded
    /// with the tick it resolved to). IDs this transaction allocated are
    /// translated as the operations that allocated them are made again. An
    /// operation that now fails returns its ordinary error; nothing is
    /// written then.
    pub(in crate::world) fn finalize(
        mut self,
        held: WriterLock,
        applied: usize,
        warn: bool,
    ) -> Result<CommitResult, Error> {
        let reads = std::mem::take(&mut *self.s.tracking.reads.borrow_mut());
        let optimistic = self.s.tracking.concurrency == Concurrency::Optimistic;
        // Reads made on an older snapshot ([`Txn::set_read_version`]) are
        // checked from there on.
        let behind = self.reads_behind();
        let applied = applied + behind;
        let conflict = |key: ConflictKey, operation: usize| {
            Error::Conflict(Conflict {
                key,
                operation,
                applied,
            })
        };
        if optimistic {
            let first = TxId(self.s.tx.0 - behind as u64);
            reads.check(self.world, first, applied)?;
        }
        let ops = std::mem::take(&mut self.s.tracking.ops);
        let exposed = self.s.tracking.ids_exposed;
        let base_tick = self.s.staging.base_tick;
        let tick_moved = self.tick_moved(&ops);
        // The edges every handle knows now: one found among them for a
        // triple this transaction interned is a newer commit's.
        let committed_edges = self.world.catalog.edges.len() as u64;

        let deadline = self.s.deadline;
        let (additions_only, unknown_settings) =
            (self.s.schema.additions_only, self.s.schema.unknown_settings);
        let mut fresh = self.world.begin_without_catch_up();
        fresh.s.deadline = deadline;
        fresh.s.held = Some(held);
        fresh.s.tracking.track = false;
        fresh.s.staging.base_tick = base_tick;
        fresh.s.schema.additions_only = additions_only;
        fresh.s.schema.unknown_settings = unknown_settings;
        // Provisional ID -> final ID, for every ID this transaction
        // allocated (edges as entity IDs).
        let mut map: HashMap<EntityId, EntityId> = HashMap::new();
        let mut ids = IdMap::default();
        let mut outcomes = Vec::with_capacity(ops.len());
        for (index, recorded) in ops.iter().enumerate() {
            fresh.check_deadline()?;
            let translate = |id: EntityId| map.get(&id).copied().unwrap_or(id);
            let value_of = |v: &Value| match v {
                Value::Ref(id) => Value::Ref(translate(*id)),
                other => other.clone(),
            };
            let entries_before = fresh.s.staging.entries.len();
            let schema_before = fresh.s.schema.schema_changes.len();
            let mut outcome = FinalizedOp {
                changed: 0,
                declared: 0,
                created: None,
                precision: None,
            };
            // The entity an operation allocated: its provisional ID, the
            // final one, and whether that is an entity another commit made.
            let mut allocated = None;
            match &recorded.call {
                Call::Create {
                    node_type,
                    handle,
                    id,
                } => {
                    let fin = fresh.create_entity(node_type, handle.as_deref())?;
                    allocated = Some((*id, fin, false));
                }
                Call::FindOrCreate {
                    node_type,
                    handle,
                    id,
                    created,
                } => {
                    let (fin, created_now) = fresh.find_or_create_entity(node_type, handle)?;
                    outcome.created = Some(created_now);
                    if *created {
                        allocated = Some((*id, fin, !created_now));
                    }
                }
                Call::Write {
                    entity,
                    attr,
                    value,
                    tick,
                    op,
                    precision,
                } => {
                    let written = fresh.write(
                        translate(*entity),
                        attr,
                        &value_of(value),
                        Some(*tick),
                        *op,
                        *precision,
                    )?;
                    outcome.precision = (written.changed > 0).then_some(*precision);
                }
                Call::RetractUnknownStart {
                    entity,
                    attr,
                    value,
                    tick,
                    precision,
                } => {
                    let written = fresh.retract_unknown_start(
                        translate(*entity),
                        attr,
                        &value_of(value),
                        *tick,
                        *precision,
                    )?;
                    outcome.precision = (written.changed > 0).then_some(*precision);
                }
                Call::Correct {
                    entry,
                    correction,
                    chain,
                } => {
                    // The correction was decided on the chain's current
                    // fact as the transaction saw it. If a newer commit
                    // corrected the chain since (optimistic mode has
                    // already conflicted on it), making it again would
                    // stack a revision on a fact the caller never saw, or
                    // override the other writer's correction: refused.
                    if let Some((base, rev)) = chain {
                        let now = fresh.world.journal.chain(*base).rev;
                        if now != *rev {
                            return Err(Error::AlreadyCorrected {
                                entry: *entry,
                                rev: now,
                            });
                        }
                    }
                    let correction = match correction {
                        Correction::Replace {
                            value,
                            tick,
                            op,
                            precision,
                        } => Correction::Replace {
                            value: value.as_ref().map(value_of),
                            tick: *tick,
                            op: *op,
                            precision: *precision,
                        },
                        Correction::Delete => Correction::Delete,
                    };
                    fresh.correct(*entry, correction)?;
                }
                Call::InferWriteAttribute { name, value, op } => {
                    fresh.infer_write_attribute(name, &value_of(value), *op)?;
                }
                // Made again as a whole: a retract that was dropped because
                // the attribute didn't exist is judged against the
                // attribute a newer commit declared, as one writer's would.
                Call::InferredWrite {
                    entity,
                    attr,
                    value,
                    tick,
                    op,
                    precision,
                } => {
                    let written = fresh.write_inferring(
                        translate(*entity),
                        attr,
                        &value_of(value),
                        Some(*tick),
                        *op,
                        *precision,
                    )?;
                    outcome.precision =
                        written.is_some_and(|w| w.changed > 0).then_some(*precision);
                }
                Call::InferAttribute { name, value } => {
                    fresh.infer_attribute(name, &value_of(value))?;
                }
                Call::InferAttributeWith {
                    name,
                    value_type,
                    options,
                } => fresh.infer_attribute_with(name, *value_type, options)?,
                Call::InferNodeType(name) => fresh.infer_node_type(name)?,
                Call::DeclareAttribute(def) => fresh.declare_attribute(def.clone())?,
                Call::DeclareAttributeWith {
                    name,
                    value_type,
                    options,
                } => fresh.declare_attribute_with(name, *value_type, options)?,
                Call::DeclareNodeType(name) => fresh.declare_node_type(name)?,
                Call::Rename { old, new } => fresh.rename_attribute(old, new)?,
                Call::Deprecate(name) => fresh.deprecate_attribute(name)?,
                Call::SetCardinality { name, cardinality } => {
                    fresh.set_cardinality(name, *cardinality)?;
                }
                Call::WorldSetting { key, value } => fresh.world_setting(key, value)?,
                Call::Migrate { name, options } => {
                    fresh.migrate_attribute(name, options.clone())?;
                }
            }
            if let Some((provisional, fin, merged)) = allocated {
                if exposed && (merged || fin != provisional) {
                    return Err(conflict(ConflictKey::ExposedId { id: provisional }, index));
                }
                map.insert(provisional, fin);
                if fin != provisional {
                    ids.entities.push((provisional, fin));
                }
            }
            for (provisional, source, attr, target) in &recorded.edges {
                let as_entity = EntityId::from(*provisional);
                let translate = |id: EntityId| map.get(&id).copied().unwrap_or(id);
                // The same operation, made again, stored or found the same
                // triple, so its edge exists now. If it somehow doesn't,
                // nothing later can name it: refuse rather than guess.
                let Some(fin) = fresh.edge_id(translate(*source), attr, translate(*target)) else {
                    return Err(conflict(ConflictKey::ExposedId { id: as_entity }, index));
                };
                let merged = fin.seq() <= committed_edges;
                if exposed && (merged || fin != *provisional) {
                    return Err(conflict(ConflictKey::ExposedId { id: as_entity }, index));
                }
                // The transaction read this edge's properties (or what
                // refers to it) as a new edge's: empty. It isn't new.
                if optimistic
                    && merged
                    && let Some((at, attr)) = reads.read_provisional(as_entity)
                {
                    // Named as the committed edge the triple turned out
                    // to be: the provisional number means nothing any
                    // more, or names another committed edge by now.
                    let key = ConflictKey::EntityAttribute {
                        entity: EntityId::from(fin),
                        attr: attr.clone(),
                    };
                    return Err(conflict(key, *at));
                }
                map.insert(as_entity, EntityId::from(fin));
                if fin != *provisional {
                    ids.edges.push((*provisional, fin));
                }
            }
            outcome.changed = fresh.s.staging.entries.len() - entries_before;
            outcome.declared = fresh.s.schema.schema_changes.len() - schema_before;
            outcomes.push(outcome);
        }
        let mut result = fresh.commit_with(warn)?;
        result.ids = ids;
        result.latest_tick_moved = tick_moved;
        result.finalized = Some(Finalized {
            applied,
            ops: outcomes,
        });
        Ok(result)
    }
}

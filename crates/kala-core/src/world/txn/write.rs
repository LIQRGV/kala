//! Fact validation, judgement, entity creation, and write staging on [`Txn`].

use super::{FactRequest, Staged, Txn, Verdict};
use crate::error::Error;
use crate::id::{AttrId, EntityId};
use crate::key;
use crate::log;
use crate::overlap::Warnings;
use crate::schema::Kind;
use crate::tick::{Precision, Tick};
use crate::value::Value;
use crate::world::concurrency::Call;
use crate::world::ids::StagedIds;
use crate::world::index::{self, Index, has_key, holds, op_at_tick};
use crate::world::meter::Work;
use crate::world::schema_ops::OrderedEntry;
use crate::world::{DeprecatedWrites, FactDef, Op, TxId, World, WriteResult, check_type};

impl Txn<'_> {
    /// Find a handle of the requested type, or stage a new entity. The returned
    /// boolean says whether a definition was staged. Type mismatches poison the
    /// transaction just like ordinary duplicate-handle errors.
    pub fn find_or_create_entity(
        &mut self,
        node_type: &str,
        handle: &str,
    ) -> Result<(EntityId, bool), Error> {
        self.recorded(
            |(id, created)| Call::FindOrCreate {
                node_type: node_type.to_owned(),
                handle: handle.to_owned(),
                id: *id,
                created: *created,
            },
            |tx| {
                tx.guard(|tx| {
                    let expected = *tx
                        .world
                        .catalog
                        .node_type_by_name
                        .get(node_type)
                        .ok_or_else(|| Error::UnknownNodeType(node_type.to_owned()))?;
                    // A free handle is a read: `entity_by_handle` records it.
                    if let Some(id) = tx.entity_by_handle(handle) {
                        if id.node_type() != expected {
                            return Err(Error::HandleTypeMismatch {
                                handle: handle.to_owned(),
                                node_type: tx.world.catalog.node_types
                                    [usize::from(id.node_type().0)]
                                .name
                                .clone(),
                            });
                        }
                        return Ok((id, false));
                    }
                    tx.create_entity(node_type, Some(handle))
                        .map(|id| (id, true))
                })
            },
        )
    }

    /// Stages a new entity of the given node type, with an optional handle,
    /// and returns its ID.
    ///
    /// The ID and handle are assigned as by [`World::create_entity`],
    /// counting this transaction's earlier creates: sequences continue from
    /// them and handles must differ from them. Later writes in this
    /// transaction can use the entity as subject or `ref` value. It exists
    /// for everyone else only after [`Txn::commit`]. Fails (poisoning the
    /// transaction) with [`Error::UnknownNodeType`],
    /// [`Error::InvalidHandle`], [`Error::DottedName`], [`Error::DuplicateHandle`] or
    /// [`Error::Id`].
    pub fn create_entity(
        &mut self,
        node_type: &str,
        handle: Option<&str>,
    ) -> Result<EntityId, Error> {
        self.recorded(
            |id| Call::Create {
                node_type: node_type.to_owned(),
                handle: handle.map(str::to_owned),
                id: *id,
            },
            |txn| {
                txn.guard(|txn| {
                    let def =
                        txn.world
                            .catalog
                            .prepare_entity(&txn.s.staging.ids, node_type, handle)?;
                    let id = def.id;
                    txn.s
                        .staging
                        .order
                        .push(OrderedEntry::Entity(txn.s.staging.ids.defs.len()));
                    txn.s.staging.ids.push(def);
                    Ok(id)
                })
            },
        )
    }

    /// Record that a state value stopped holding at a tick. When the value has
    /// no change at or before that tick, its prior start is unknown. The
    /// first returned journal entry on commit is then the inferential
    /// assertion; correcting its tick supplies a known start.
    pub fn retract_unknown_start(
        &mut self,
        entity: EntityId,
        attr: &str,
        value: &Value,
        tick: Tick,
        precision: Precision,
    ) -> Result<WriteResult, Error> {
        self.recorded(
            |_| Call::RetractUnknownStart {
                entity,
                attr: attr.to_owned(),
                value: value.clone(),
                tick,
                precision,
            },
            |txn| {
                txn.guard(|txn| {
                    let fact = txn.world.prepare_fact(
                        &txn.s.staging.ids,
                        FactRequest {
                            entity,
                            attr,
                            value,
                            tick,
                            op: Op::Retract,
                            precision,
                            deprecated: DeprecatedWrites::Refuse,
                        },
                    )?;
                    // The history read decides whether an additional fact is needed.
                    txn.note_read(entity, attr)?;
                    let mut prefix = key::e_value_prefix(fact.entity, fact.attr, fact.key_value());
                    let len = prefix.len();
                    key::push_seek_tick(&mut prefix, tick);
                    let prior = index::seek_entry(
                        &[&txn.world.indexes.e_index, &txn.s.staging.staged],
                        &prefix,
                        &prefix[..len],
                        TxId(u64::MAX),
                        Work::NONE,
                    );
                    let mut inferred = 0;
                    if prior.is_none() {
                        if tick == Tick(i64::MIN) {
                            return Err(Error::Schema(
                                "no representable story tick precedes this state ending".into(),
                            ));
                        }
                        inferred = txn
                            .write_at(FactRequest {
                                entity,
                                attr,
                                value,
                                tick: Tick(i64::MIN),
                                op: Op::Assert,
                                precision: Precision::UnknownStart,
                                deprecated: DeprecatedWrites::Refuse,
                            })?
                            .changed;
                    }
                    let mut result = txn.write_at(FactRequest {
                        entity,
                        attr,
                        value,
                        tick,
                        op: Op::Retract,
                        precision,
                        deprecated: DeprecatedWrites::Refuse,
                    })?;
                    result.changed += inferred;
                    Ok(result)
                })
            },
        )
    }

    /// Stages an assert of `v` for `entity.attr` from `tick` on.
    ///
    /// The tick is `tick`, else the transaction default, else the world's
    /// latest tick captured at [`World::begin`]; the result reports it.
    /// Validated and judged like [`World::assert`], with the transaction's
    /// own earlier writes counted as stored. Nothing is visible until
    /// [`Txn::commit`].
    pub fn assert(
        &mut self,
        entity: EntityId,
        attr: &str,
        v: Value,
        tick: Option<Tick>,
    ) -> Result<WriteResult, Error> {
        self.write(entity, attr, &v, tick, Op::Assert, Precision::Exact)
    }

    /// [`Txn::assert`] with the tick's precision: staged with `p`, judged
    /// exactly like [`Txn::assert`] (see [`World::assert_with_precision`]).
    pub fn assert_with_precision(
        &mut self,
        entity: EntityId,
        attr: &str,
        v: Value,
        tick: Option<Tick>,
        p: Precision,
    ) -> Result<WriteResult, Error> {
        self.write(entity, attr, &v, tick, Op::Assert, p)
    }

    /// [`Txn::retract`] with the tick's precision: staged with `p`, judged
    /// exactly like [`Txn::retract`].
    pub fn retract_with_precision(
        &mut self,
        entity: EntityId,
        attr: &str,
        v: Value,
        tick: Option<Tick>,
        p: Precision,
    ) -> Result<WriteResult, Error> {
        self.write(entity, attr, &v, tick, Op::Retract, p)
    }

    /// Stages a retract of `v` for `entity.attr` from `tick` on.
    ///
    /// Ticks default as for [`Txn::assert`]. Validated and judged like
    /// [`World::retract`], with the transaction's own earlier writes
    /// counted as stored.
    pub fn retract(
        &mut self,
        entity: EntityId,
        attr: &str,
        v: Value,
        tick: Option<Tick>,
    ) -> Result<WriteResult, Error> {
        self.write(entity, attr, &v, tick, Op::Retract, Precision::Exact)
    }

    /// Resolves the tick, validates, judges against committed + staged
    /// facts, and stages the fact unless it is a no-op.
    pub(in crate::world) fn write(
        &mut self,
        entity: EntityId,
        attr: &str,
        v: &Value,
        tick: Option<Tick>,
        op: Op,
        precision: Precision,
    ) -> Result<WriteResult, Error> {
        let tick = self.write_tick(tick);
        self.recorded(
            |_| Call::Write {
                entity,
                attr: attr.to_owned(),
                value: v.clone(),
                tick,
                op,
                precision,
            },
            |txn| {
                txn.write_at(FactRequest {
                    entity,
                    attr,
                    value: v,
                    tick,
                    op,
                    precision,
                    deprecated: DeprecatedWrites::Refuse,
                })
            },
        )
    }

    /// [`Txn::write`] at a resolved tick.
    fn write_at(&mut self, request: FactRequest<'_>) -> Result<WriteResult, Error> {
        let FactRequest {
            entity, attr, tick, ..
        } = request;
        self.guard(|txn| {
            let fact = txn.world.prepare_fact(&txn.s.staging.ids, request)?;
            txn.validate_lifetime(&fact)?;
            check_entry_size(attr, &fact)?;
            if judge(
                &txn.world.indexes.e_index,
                &txn.s.staging.staged,
                &fact,
                entity,
                attr,
            )? == Verdict::Noop
            {
                // Find-then-act: nothing to change, so nothing is staged.
                return Ok(WriteResult {
                    changed: 0,
                    tick,
                    entries: Vec::new(),
                    edges: Vec::new(),
                    warnings: Warnings::default(),
                    schema: Vec::new(),
                });
            }
            // A stored retract never needs an edge: it requires a stored
            // assert, which interned it.
            txn.intern_edge(&fact)?;
            txn.stage(Staged::Fact(fact));
            Ok(WriteResult {
                changed: 1,
                tick,
                entries: Vec::new(),
                edges: Vec::new(),
                warnings: Warnings::default(),
                schema: Vec::new(),
            })
        })
    }

    /// Stages the edge a stored assert of the `ref` fact `fact` interns, if
    /// its triple has none yet (committed or staged). Retracts and non-ref
    /// facts intern nothing.
    pub(super) fn intern_edge(&mut self, fact: &FactDef) -> Result<(), Error> {
        if let (Some(target), Op::Assert) = (fact.target, fact.op)
            && let Some(edge) = self.world.catalog.prepare_edge(
                &self.s.staging.ids,
                fact.entity,
                fact.attr,
                target,
            )?
        {
            self.s
                .staging
                .order
                .push(OrderedEntry::Edge(self.s.staging.ids.edges.len()));
            self.s.staging.ids.push_edge(edge);
        }
        Ok(())
    }
}

/// Refuses a live write of `fact` with [`Error::EntryTooLarge`] if a
/// `Revised` entry carrying its value would exceed
/// [`MAX_ENTRY_BYTES`](log::MAX_ENTRY_BYTES): every value is judged by the
/// largest entry it may ever need, so any accepted value can later be
/// deleted or replaced in place. Checked before anything is staged, so the
/// log never gets a frame a reader refuses. Replay doesn't check: its
/// entries already fit their frames.
pub(in crate::world) fn check_entry_size(attr: &str, fact: &FactDef) -> Result<(), Error> {
    let len = log::revised_payload_len(fact.value.len());
    if len > log::MAX_ENTRY_BYTES {
        return Err(Error::EntryTooLarge {
            attr: attr.to_owned(),
            len,
            max: log::MAX_ENTRY_BYTES,
        });
    }
    Ok(())
}

/// Judges a validated fact against the committed `E` index plus a
/// transaction's `staged` entries, at the fact's own tick (never the latest
/// tick, so out-of-order writes are kept). A key whose current entry is a
/// `DELETED` marker holds nothing.
///
/// First the same-tick rule: if the opposite op is current for the same
/// `(entity, attr, value)` at exactly this tick, the write fails with
/// [`Error::SameTickConflict`] (tick order can't decide between them, and
/// letting tx order decide would break "truth follows tick order"). Then
/// the no-op rule: an assert of a value that already holds there, or a
/// retract of one that doesn't, changes nothing. Last, a write that would be
/// stored at a key the transaction already staged an entry at (only a
/// `DELETED` marker can get there) fails with [`Error::TxnKeyConflict`]: a
/// transaction stores at most one entry per key. `written` (the subject as
/// the caller wrote it, before any bidirectional normalisation) and `attr`
/// (the attribute's name) are for the errors.
fn judge(
    committed: &Index,
    staged: &Index,
    fact: &FactDef,
    written: EntityId,
    attr: &str,
) -> Result<Verdict, Error> {
    let layers = [committed, staged];
    let layers = &layers[..];
    let mut prefix = key::e_value_prefix(fact.entity, fact.attr, fact.key_value());
    // Writes are judged at the latest canon plus the transaction's own
    // staged facts, so every entry is visible.
    let all = TxId(u64::MAX);
    if let Some(stored) = op_at_tick(layers, &mut prefix, fact.tick, all)
        && stored != fact.op
    {
        return Err(Error::SameTickConflict {
            entity: written,
            attr: attr.to_owned(),
            tick: fact.tick,
        });
    }
    let holds = holds(layers, &mut prefix, fact.tick, all, Work::NONE);
    let noop = match fact.op {
        Op::Assert => holds,
        Op::Retract => !holds,
    };
    if noop {
        return Ok(Verdict::Noop);
    }
    if has_key(staged, fact) {
        return Err(Error::TxnKeyConflict {
            entity: fact.entity,
            attr: attr.to_owned(),
            tick: fact.tick,
        });
    }
    Ok(Verdict::Store)
}

impl World {
    /// One auto-committed write: a transaction holding just this write.
    /// A no-op stages nothing, so its commit consumes no tx.
    pub(in crate::world) fn write(
        &mut self,
        entity: EntityId,
        attr: &str,
        v: &Value,
        tick: Option<Tick>,
        op: Op,
        precision: Precision,
    ) -> Result<WriteResult, Error> {
        let mut txn = self.begin_locked()?;
        let mut res = txn.write(entity, attr, v, tick, op, precision)?;
        let commit = txn.commit()?;
        res.entries = commit.entries;
        res.edges = commit.edges;
        res.warnings = commit.warnings;
        Ok(res)
    }

    /// Validates a fact against the schema and the defined entities without
    /// changing the world.
    ///
    /// Entities staged by the writing transaction (`staged`) count as
    /// defined, both as the subject and as a `ref` value. A fact on a
    /// bidirectional attribute comes back normalised (see
    /// [`Catalog::stored_pair`](crate::world::catalog::Catalog)), so both spellings judge and store as one.
    ///
    /// The request names the deprecation rule: corrections may revise
    /// deprecated history; only a migration's own verified copy may append
    /// plain facts to deprecated attributes.
    pub(in crate::world) fn prepare_fact(
        &self,
        staged: &StagedIds,
        request: FactRequest<'_>,
    ) -> Result<FactDef, Error> {
        let FactRequest {
            entity,
            attr,
            value: v,
            tick,
            op,
            precision,
            deprecated,
        } = request;
        let (attr_id, def) = self.catalog.resolve(staged, entity, attr)?;
        if def.deprecated && deprecated == DeprecatedWrites::Refuse {
            return Err(Error::DeprecatedAttribute(attr.to_owned()));
        }
        check_type(attr, def, v)?;
        if precision == Precision::UnknownStart
            && (tick != Tick(i64::MIN) || op != Op::Assert || def.kind != Kind::State)
        {
            return Err(Error::Schema(
                "an unknown start belongs to an initial state assertion".into(),
            ));
        }
        // Length check before encoding, so an oversized string isn't copied.
        if def.indexed {
            v.check_indexed()?;
        }
        let mut value = v.encode()?;
        if let Value::Ref(target) = v
            && !self.catalog.is_defined_staged(staged, *target)
        {
            return Err(Error::UnknownEntity(*target));
        }
        // Events are never retracted in story time, whatever is stored, so
        // this is a schema error: judged after input validation but before
        // the same-tick and no-op rules, which look at stored facts.
        if op == Op::Retract && def.kind == Kind::Event {
            return Err(Error::RetractEvent(attr.to_owned()));
        }
        let (entity, target) = match v {
            Value::Ref(target) => {
                let (source, target) = self.catalog.stored_pair(attr_id, entity, *target);
                if source != entity {
                    // Swapped: the value is now the caller's entity.
                    value = Value::Ref(target).encode()?;
                }
                (source, Some(target))
            }
            _ => (entity, None),
        };
        let vref = self.indexes.value_ref(staged, def, v, &value)?;
        Ok(FactDef {
            entity,
            attr: attr_id,
            value,
            tick,
            op,
            precision,
            target,
            vref,
        })
    }

    /// The [`FactDef`] (keys and op) of a stored entry, from its decoded
    /// fields: its value reference is the one the world's table holds.
    pub(in crate::world) fn stored_fact_def(
        &self,
        entity: EntityId,
        attr: AttrId,
        value: &Value,
        tick: Tick,
        op: Op,
    ) -> Result<FactDef, Error> {
        let encoded = value.encode()?;
        let vref = match self.catalog.attributes.get(attr.0 as usize) {
            Some(def) => self
                .indexes
                .value_ref(&StagedIds::default(), def, value, &encoded)?,
            None => None,
        };
        Ok(FactDef {
            entity,
            attr,
            value: encoded,
            tick,
            op,
            precision: Precision::Exact,
            target: match value {
                Value::Ref(target) => Some(*target),
                _ => None,
            },
            vref,
        })
    }
}

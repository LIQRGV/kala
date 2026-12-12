//! The write path: validating a fact into a definition, judging it against
//! what holds at its tick, and [`Txn`], which stages writes.

mod correct;
mod read;
mod write;

pub(super) use write::check_entry_size;

use super::concurrency::{Concurrency, IdMap, ReadSet, Recorded, Snapshot, TickMoved};
use super::ids::{EdgeDef, EntityDef, StagedIds};
use super::index::Index;
use super::journal::Chain;
use super::schema_ops::{OrderedEntry, SchemaSnapshot};
use super::{DeprecatedWrites, FactDef, Mark, Op, TxId, World};
use crate::error::{Error, WorkInterruptReason};
use crate::id::{AttrId, EdgeId, EntityId};
use crate::key;
use crate::log::{EntryId, WriterLock};
use crate::overlap::Warnings;
use crate::schema::{SchemaChange, SchemaEdit};
use crate::store::{OrderedKv, OrderedMap};
use crate::tick::{Precision, Tick};
use crate::value::Value;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

/// One entry a transaction staged, in write order: the order of its log
/// entries.
#[derive(Debug)]
pub(super) enum Staged {
    /// A fact (assert or retract).
    Fact(FactDef),
    /// A `DELETED` marker: revision `rev` of the chain of base entry `of`,
    /// at the key of `fact`, the chain's current fact.
    Deleted {
        of: EntryId,
        rev: u32,
        fact: FactDef,
    },
    /// A revised fact: revision `rev` of the chain of base entry `of`, its
    /// new current fact.
    Revised {
        of: EntryId,
        rev: u32,
        fact: FactDef,
    },
}

impl Target {
    /// The revision the next correction of the chain carries.
    pub(super) fn next_rev(&self) -> Result<u32, Error> {
        self.chain
            .rev
            .checked_add(1)
            .ok_or(Error::TooManyRevisions(self.base))
    }
}

impl Staged {
    /// The key the entry is stored at and what it says there.
    pub(super) fn key_and_mark(&self) -> (&FactDef, Mark) {
        match self {
            Staged::Fact(fact) | Staged::Revised { fact, .. } => (fact, Mark::from(fact.op)),
            Staged::Deleted { fact, .. } => (fact, Mark::Deleted),
        }
    }
}

/// What a correction acts on (from [`World::correction_target`]).
#[derive(Debug)]
pub(super) struct Target {
    /// The chain's base entry.
    pub(super) base: EntryId,
    chain: Chain,
    /// The chain's current fact, as stored.
    pub(super) fact: FactDef,
    /// Its value, decoded.
    pub(super) value: Value,
}

/// A fact as it was written, before validation: what [`World::prepare_fact`]
/// turns into a [`FactDef`].
#[derive(Clone, Copy, Debug)]
pub(super) struct FactRequest<'a> {
    /// The subject as written (a bidirectional pair isn't normalised yet).
    pub(super) entity: EntityId,
    /// The attribute's name.
    pub(super) attr: &'a str,
    pub(super) value: &'a Value,
    pub(super) tick: Tick,
    pub(super) op: Op,
    /// The precision of the tick: a payload the fact carries, never judged.
    pub(super) precision: Precision,
    /// Whether the fact may target a deprecated attribute.
    pub(super) deprecated: DeprecatedWrites,
}

/// Outcome of judging a valid write against the stored facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// The write changes something: store it.
    Store,
    /// The write changes nothing ("0 changed").
    Noop,
}

/// The result of committing a transaction.
#[derive(Clone, Debug, PartialEq)]
pub struct CommitResult {
    /// Whether this call appended a transaction, including entity-only commits.
    pub committed: bool,
    /// Schema changes, in operation order.
    pub schema: Vec<SchemaChange>,
    /// The transaction's number. If nothing was written (every write was a
    /// no-op and no entity was created), nothing is appended and this is
    /// the unchanged latest tx.
    pub tx: TxId,
    /// Fact, `DELETED` and revised entries, including migration copies.
    /// Entity creation, edge interning and schema actions do not count.
    pub changed: usize,
    /// Reported schema actions, excluding no-ops. A migration reports its
    /// rename, deprecation, declaration and copy action.
    pub declared: usize,
    /// IDs of the fact, `DELETED` and `Revised` entries the transaction appended, in
    /// log order (`DEFINE`s and the `Commit` are not listed): one per stored
    /// entry. Empty if nothing was appended.
    pub entries: Vec<EntryId>,
    /// Edges newly interned by the transaction, in interning order (the
    /// order of their `DEFINE` entries). Re-asserting an already interned
    /// triple interns nothing.
    pub edges: Vec<EdgeId>,
    /// The cardinality overlaps the transaction introduced and resolved:
    /// its net effect, so an overlap made and resolved inside the
    /// transaction isn't reported (see [`Warnings`]). Empty if nothing was
    /// appended.
    pub warnings: Warnings,
    /// The IDs this transaction allocated that the commit changed, because
    /// other transactions were committed since it began: provisional to
    /// final (see [`IdMap`]). Translate any entity or edge ID the
    /// transaction returned before the commit through it. Empty when
    /// nothing moved.
    pub ids: IdMap,
    /// Set when the transaction made a write with no tick (it landed on
    /// the latest tick the transaction began with) and a newer commit had
    /// moved the world's latest tick by the time it committed. A warning,
    /// never a refusal: the write stays where it is.
    pub latest_tick_moved: Option<TickMoved>,
    /// Set when other transactions were committed since this one began:
    /// what the commit made of each operation on the caught-up world
    /// (counts may differ from what the operations returned when they were
    /// staged). `None` when the staged entries were committed as they were.
    pub finalized: Option<super::Finalized>,
}

/// The values [`Txn::values_at`] read.
#[derive(Clone, Debug, PartialEq)]
pub struct HeldValues {
    /// The values held, in encoding order: all of them, or the first `limit`
    /// found when `more` is set.
    pub values: Vec<Value>,
    /// The attribute holds more than `limit` values at the tick; the read
    /// stopped retaining at `limit`.
    pub more: bool,
}

/// What holds a value's exact tick, from [`Txn::entry_at_tick`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TickOccupant {
    /// A committed log entry. Its ID is permanent, so it may be named in a
    /// `correct`.
    Committed {
        /// The entry (a base fact or its current revision).
        entry: EntryId,
        /// What it says at that tick.
        op: Op,
    },
    /// An entry this transaction staged and has not committed. It has no
    /// entry ID yet: if the transaction aborts, the ID it would have got goes
    /// to an unrelated later entry, so nothing may name it.
    Staged {
        /// Its position among the transaction's staged entries: the count
        /// [`Txn::staged_entry_count`] returned just before it was staged.
        position: usize,
        /// What it says at that tick.
        op: Op,
    },
}

/// A write transaction on a [`World`], started with [`World::begin`].
///
/// Writes are judged as they are made, against the committed facts *and*
/// the transaction's own earlier writes, then staged; [`Txn::commit`] makes
/// them all visible under one new tx. Dropping a `Txn` without committing
/// discards everything it staged, including created entities: their IDs and
/// handles are free again.
///
/// The first write that fails returns its own error and poisons the
/// transaction: every later write returns [`Error::TransactionAborted`], and
/// so does [`Txn::commit`], which then applies nothing. A no-op is not a
/// failure.
///
/// A transaction works on the world as it was when it began. Other handles
/// on the same log file may commit while it runs; [`Txn::commit`] says what
/// happens then ("Committing over newer transactions"): by default it
/// conflicts only if they wrote something this transaction read.
#[derive(Debug)]
pub struct Txn<'w> {
    pub(super) world: &'w mut World,
    /// Everything the transaction staged, recorded and read.
    pub(super) s: TxnState,
}

/// What a transaction holds besides its world: staged writes, provisional
/// schema state, optimistic read/operation tracking, and lifecycle flags.
#[derive(Debug)]
pub(super) struct TxnState {
    /// The tx this transaction commits as. Fixed at begin: the `Txn` holds
    /// the world mutably, so no other commit can take it first.
    pub(super) tx: TxId,
    /// Staged writes, allocated IDs, and tick state.
    pub(super) staging: StagedBuffer,
    /// Provisional schema edits and rollback snapshot.
    pub(super) schema: SchemaTxnState,
    /// Optimistic concurrency read-set, recorded calls, and snapshot bounds.
    pub(super) tracking: OptimisticTracker,
    /// The writer lock, if the transaction took it when it began (the
    /// auto-committed writes, see [`World::begin_locked`]): then the world
    /// was caught up under it and nothing can have been appended since.
    /// Released when the transaction commits or is dropped.
    pub(super) held: Option<WriterLock>,
    pub(super) deadline: Option<std::time::Instant>,
    /// Set by the first failed write; the transaction then applies nothing.
    pub(super) poisoned: bool,
    /// A replay regenerating what a committed transaction staged (a
    /// migration's copy): nothing of it is written, so the world's write
    /// gate (read-only, unacknowledged recovery, failed log) isn't asked.
    pub(super) replaying: bool,
}

/// Staged write entries, allocated entities/edges, and tick resolution state.
#[derive(Debug)]
pub(super) struct StagedBuffer {
    /// The starting latest tick, retained for concurrent commit warnings.
    pub(super) base_tick: Tick,
    pub(super) staged_latest_tick: Option<Tick>,
    pub(super) default_tick: Option<Tick>,
    /// Staged entries (facts, `DELETED` markers, revised facts), keyed exactly as they
    /// will be in the `E` index (with `tx`), so judging seeks the committed
    /// and staged entries the same way.
    pub(super) staged: Index,
    /// The staged entries in write order: the order of their log entries.
    pub(super) entries: Vec<Staged>,
    /// For each entity, the `(source, attribute)` of every staged entry
    /// whose ref value points at it (duplicates removed): the staged side of
    /// the `R` index, so a read of "what points at X" costs what it finds
    /// instead of a walk of every staged entry.
    pub(super) incoming: BTreeMap<EntityId, std::collections::BTreeSet<(EntityId, AttrId)>>,
    /// Entities created and edges interned by this transaction.
    pub(super) ids: StagedIds,
    pub(super) order: Vec<OrderedEntry>,
}

/// Provisional schema state and policy flags for one transaction.
#[derive(Debug)]
pub(super) struct SchemaTxnState {
    pub(super) schema_before: Option<SchemaSnapshot>,
    pub(super) schema_changes: Vec<SchemaChange>,
    /// [`Txn::set_schema_additions_only`].
    pub(super) additions_only: bool,
    /// [`Txn::set_unknown_settings_allowed`].
    pub(super) unknown_settings: bool,
}

/// Read-set and operation recording state for optimistic concurrency.
#[derive(Debug)]
pub(super) struct OptimisticTracker {
    /// Whether another handle can commit while this transaction runs (a
    /// file-backed world, the lock not taken at begin): only then are
    /// operations and reads recorded.
    pub(super) track: bool,
    /// Inside a recorded operation: operations it makes aren't recorded.
    pub(super) nested: bool,
    /// The operations made so far, as the caller made them (see
    /// [`Txn::finalize`]).
    pub(super) ops: Vec<Recorded>,
    /// What the transaction read (optimistic mode). Interior, because reads
    /// take `&self`.
    pub(super) reads: RefCell<ReadSet>,
    pub(super) concurrency: Concurrency,
    pub(super) ids_exposed: bool,
    /// The ID tables' sizes when the transaction began.
    pub(super) snapshot: Snapshot,
    /// Whether a write fell back to `base_tick`.
    pub(super) used_base_tick: Cell<bool>,
    /// [`Txn::set_read_version`]: the reads were made on the world as of
    /// this tx, older than the snapshot, so the commit's read-set check
    /// covers every transaction after it.
    pub(super) read_version: Option<TxId>,
    /// A read was made under [`Concurrency::Weak`], which records none.
    pub(super) unrecorded_reads: Cell<bool>,
    /// Inside [`Txn::without_read_recording`]: reads record nothing.
    pub(super) reads_muted: Cell<bool>,
}

impl Txn<'_> {
    /// Bound staging and the start of durable append by an absolute deadline.
    /// Expiry returns `Error::WorkInterrupted` with `WorkInterruptReason::Stopped`.
    /// The deadline survives reborrowing and commit finalization. It bounds the
    /// writer-lock wait and is checked before append; an append already started
    /// is completed durably and reported as success.
    pub fn set_deadline(&mut self, deadline: std::time::Instant) {
        self.s.deadline = Some(deadline);
    }

    /// The caller's deadline, if one was supplied.
    pub fn deadline(&self) -> Option<std::time::Instant> {
        self.s.deadline
    }

    pub(super) fn check_deadline(&self) -> Result<(), Error> {
        self.s.check_deadline()
    }

    /// Resolve an optional tick using the explicit default or the highest tick staged since BEGIN.
    pub fn write_tick(&self, tick: Option<Tick>) -> Tick {
        tick.or(self.s.staging.default_tick).unwrap_or_else(|| {
            self.note_base_tick();
            self.s.current_tick()
        })
    }

    /// The tick [`Txn::write_tick`] resolves `tick` to, without counting as
    /// a write that landed on the latest tick the transaction began with:
    /// for reporting an operation that stores no tick (a create, a schema
    /// operation), which must not raise the commit's
    /// [`TickMoved`](crate::TickMoved) warning.
    pub fn report_tick(&self, tick: Option<Tick>) -> Tick {
        tick.or(self.s.staging.default_tick)
            .unwrap_or_else(|| self.s.current_tick())
    }

    /// Set the initial latest tick for a caller that pinned a snapshot before
    /// opening its writable handle. Staged fact ticks advance the fallback
    /// from this point. The original tick remains available for the commit's
    /// [`CommitResult::latest_tick_moved`] warning.
    pub fn set_start_tick(&mut self, tick: Tick) {
        self.s.staging.base_tick = tick;
    }

    /// Number of primitive entries staged so far, for language report offsets.
    pub fn staged_entry_count(&self) -> usize {
        self.s.staging.entries.len()
    }

    /// Poison the transaction after an adapter error; partial forms cannot commit.
    pub fn abort(&mut self) {
        self.s.poisoned = true;
    }

    /// Sets the tick for this transaction's writes that don't give their
    /// own (`AT TICK` for the transaction). It wins over the world's latest
    /// tick; a write's own tick wins over it.
    pub fn set_default_tick(&mut self, t: Tick) {
        self.s.staging.default_tick = Some(t);
    }

    /// Runs one write: refused if the transaction is already poisoned or
    /// the world refuses writes (failed log), and poisons it if the write
    /// fails.
    pub(super) fn guard<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        if self.s.poisoned {
            return Err(Error::TransactionAborted);
        }
        let gate = if self.s.replaying {
            Ok(())
        } else {
            self.world.writable()
        };
        let res = gate
            .and_then(|()| self.check_deadline())
            .and_then(|()| f(self));
        self.s.poisoned = res.is_err();
        res
    }

    /// Stages one entry: its `E` key in the staged index (so later writes
    /// in the transaction are judged against it) and the entry itself, in
    /// write order.
    pub(super) fn stage(&mut self, entry: Staged) {
        let (fact, mark) = entry.key_and_mark();
        self.s.staging.staged_latest_tick = Some(
            self.s
                .staging
                .staged_latest_tick
                .map_or(fact.tick, |t| t.max(fact.tick)),
        );
        // A value new to the world is held here until the commit applies it.
        if let Some(r) = fact.value_ref()
            && self.world.indexes.values.get(&fact.value).is_none()
        {
            self.s.staging.ids.values.insert(&fact.value, r);
        }
        let k = key::e_fact_key(
            fact.entity,
            fact.attr,
            fact.key_value(),
            fact.tick,
            self.s.tx,
        );
        self.s.staging.staged.insert(k, mark);
        if let Some(target) = fact.target {
            self.s
                .staging
                .incoming
                .entry(target)
                .or_default()
                .insert((fact.entity, fact.attr));
        }
        self.s
            .staging
            .order
            .push(OrderedEntry::Fact(self.s.staging.entries.len()));
        self.s.staging.entries.push(entry);
    }
}

impl TxnState {
    pub(super) fn check_deadline(&self) -> Result<(), Error> {
        if self
            .deadline
            .is_some_and(|at| std::time::Instant::now() >= at)
        {
            Err(Error::WorkInterrupted {
                reason: WorkInterruptReason::Stopped,
            })
        } else {
            Ok(())
        }
    }

    pub(super) fn current_tick(&self) -> Tick {
        self.staging
            .staged_latest_tick
            .map_or(self.staging.base_tick, |t| t.max(self.staging.base_tick))
    }

    /// Advance committed or transaction-private indexes with one validated entry.
    pub(super) fn apply_one(
        &self,
        world: &mut World,
        ordered: &OrderedEntry,
        id: EntryId,
        migrating: &mut bool,
    ) {
        match ordered {
            OrderedEntry::Schema(SchemaEdit::Migration { .. }) => {
                *migrating = true;
            }
            OrderedEntry::Schema(edit) => {
                world
                    .apply_schema_edit(edit, self.tx, *migrating)
                    .expect("invariant: staged schema edit was validated in operation order");
            }
            OrderedEntry::Entity(i) => {
                let d = &self.staging.ids.defs[*i];
                world.catalog.apply_entity(
                    EntityDef {
                        id: d.id,
                        handle: d.handle.clone(),
                    },
                    self.tx,
                );
            }
            OrderedEntry::Edge(i) => {
                let d = &self.staging.ids.edges[*i];
                world.catalog.apply_edge(
                    EdgeDef {
                        id: d.id,
                        source: d.source,
                        attr: d.attr,
                        target: d.target,
                    },
                    self.tx,
                );
            }
            OrderedEntry::Fact(i) => {
                world.apply_staged(&self.staging.entries[*i], id, self.tx);
            }
        }
    }
}

impl World {
    /// Begins a write transaction on this world: see [`Txn`].
    ///
    /// A world backed by a log file first applies what other handles
    /// committed to it since this one last looked (a [`World::catch_up`]
    /// that costs one `stat` when nothing was appended), so the transaction
    /// starts from the latest committed state. That look takes no lock and
    /// reports nothing: [`Txn::commit`] checks again under the writer lock.
    pub fn begin(&mut self) -> Txn<'_> {
        self.catch_up_if_grown();
        self.begin_without_catch_up()
    }

    /// Starts a write transaction on the world as this handle has it,
    /// without looking at the log file.
    pub(super) fn begin_without_catch_up(&mut self) -> Txn<'_> {
        let s = self.new_txn_state();
        Txn { world: self, s }
    }

    /// The state of a transaction that begins on the world as this handle
    /// has it now.
    pub(super) fn new_txn_state(&self) -> TxnState {
        let base_tick = self.latest_tick();
        let tx = self.next_tx();
        // Only a file other handles can append to can change under a
        // transaction.
        let track = self.journal.log.is_some();
        let snapshot = Snapshot::of(&self.catalog);
        TxnState {
            tx,
            staging: StagedBuffer {
                base_tick,
                staged_latest_tick: None,
                default_tick: None,
                staged: OrderedMap::new(),
                entries: Vec::new(),
                incoming: BTreeMap::new(),
                ids: StagedIds::default(),
                order: Vec::new(),
            },
            schema: SchemaTxnState {
                schema_before: None,
                schema_changes: Vec::new(),
                additions_only: false,
                unknown_settings: false,
            },
            tracking: OptimisticTracker {
                track,
                nested: false,
                ops: Vec::new(),
                reads: RefCell::new(ReadSet::default()),
                concurrency: Concurrency::Optimistic,
                ids_exposed: false,
                snapshot,
                used_base_tick: Cell::new(false),
                read_version: None,
                unrecorded_reads: Cell::new(false),
                reads_muted: Cell::new(false),
            },
            held: None,
            deadline: None,
            poisoned: false,
            replaying: false,
        }
    }

    /// Starts the transaction of an auto-committed write
    /// ([`World::assert`], [`World::create_entity`], ...): the writer lock
    /// is taken first (waiting up to the busy timeout) and the world caught
    /// up under it, so the write is judged on the latest committed state
    /// and its commit can't find the world changed. The lock is released
    /// when the transaction commits or is dropped. A world that refuses
    /// writes anyway, or has no log file, takes no lock.
    ///
    /// Fails, before anything is staged, as a commit's own locking does:
    /// [`Error::WorldLocked`], [`Error::LogDiverged`], [`Error::Corrupt`],
    /// [`Error::RecoveryRequired`] or [`Error::Io`].
    pub(super) fn begin_locked(&mut self) -> Result<Txn<'_>, Error> {
        let held = self.lock_and_catch_up()?;
        let mut txn = self.begin_without_catch_up();
        // Under the lock nothing can be appended before the commit.
        txn.s.tracking.track = held.is_none() && txn.s.tracking.track;
        txn.s.held = held;
        Ok(txn)
    }
}

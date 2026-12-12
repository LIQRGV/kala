//! Opening a world: replaying a log into the in-memory tables, with the
//! same validation a live write gets.

use super::checkpoint;
use super::ids::{EdgeDef, StagedIds, Triple};
use super::index::{holds, op_at_tick};
use super::journal::{Chain, LogReader};
use super::meter::Work;
use super::owned::OwnedTxn;
use super::txn::FactRequest;
use super::write_gate::{DamagedTail, WriteGate};
use super::{CutCause, DeprecatedWrites, FactDef, Mark, Op, RecoveryReport, TxId, World};
use crate::error::Error;
use crate::id::{AttrId, EdgeId, EntityId};
use crate::key;
use crate::log::{self, EntryBody, EntryId, LogEntry, LogWriter, SurveyedTxn};
use crate::schema::{AttrDef, RefDirection, Schema, SchemaEdit};
use crate::tick::{Precision, Tick};
use crate::value::{Value, ValueType};
use crate::value_table::{ContentHash, fnv1a64};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

/// How often a writable open starts over because its path was given another
/// file between opening and locking it.
const OPEN_ATTEMPTS: usize = 4;

/// Replay state spanning one transaction after the genesis, for the rules a
/// single entry can't check on its own.
#[derive(Debug, Default)]
pub(super) struct ReplayTxn {
    /// Whether the transaction has any entry before its `Commit`.
    has_entries: bool,
    pub(super) migration_expected: std::collections::VecDeque<EntryBody>,
    /// Edges the transaction defined whose triple it hasn't (yet) asserted.
    unasserted_edges: HashMap<Triple, EdgeId>,
    /// The keys (`E` key without `^tx`) of the transaction's facts,
    /// `DELETED` markers and revised facts so far.
    keys: HashSet<Vec<u8>>,
    /// `(of, rev)` of the `DELETED` marker that is the previous entry, if it
    /// is one: a `Revised` right after it shares its rev (a moved key).
    prev_deleted: Option<(EntryId, u32)>,
}

impl ReplayTxn {
    /// Records that the transaction writes an entry at `fact`'s key; `Err`
    /// if it already wrote one there (a live transaction stores at most one
    /// entry per key).
    fn claim_key(&mut self, fact: &FactDef) -> Result<(), String> {
        let mut k = key::e_value_prefix(fact.entity, fact.attr, fact.key_value());
        key::push_seek_tick(&mut k, fact.tick);
        if self.keys.insert(k) {
            Ok(())
        } else {
            Err(format!(
                "a second entry at one key at {:?} in one transaction",
                fact.tick
            ))
        }
    }

    /// While a migration's copy sequence is being replayed, checks `body`
    /// is its next expected entry and returns `true`; `false` outside one.
    fn take_expected_copy(&mut self, body: &EntryBody) -> Result<bool, ReplayFault> {
        let Some(expected) = self.migration_expected.pop_front() else {
            return Ok(false);
        };
        if expected != *body {
            return Err(invalid("migration copy does not match its source history"));
        }
        Ok(true)
    }

    /// Records that the transaction stored `fact`: a stored assert of a
    /// `ref` fact asserts its edge's triple.
    fn note_assert(&mut self, fact: &FactDef) {
        if let (Some(target), Op::Assert) = (fact.target, fact.op) {
            self.unasserted_edges
                .remove(&(fact.entity, fact.attr, target));
        }
    }
}

/// A fact as a `Fact`, `Revised` or `DELETED` entry says it, for the replay
/// handlers.
#[derive(Clone, Copy, Debug)]
struct LoggedFact<'a> {
    entity: EntityId,
    attr: AttrId,
    value: &'a Value,
    tick: Tick,
    op: Op,
    precision: Precision,
}

impl LoggedFact<'_> {
    /// Whether the entry spells a pair of the bidirectional attribute `def`
    /// the other way round than a live write stores it (smaller ID first).
    fn is_unnormalised(&self, def: &AttrDef) -> bool {
        def.direction == Some(RefDirection::Bidirectional)
            && matches!(self.value, Value::Ref(target) if self.entity > *target)
    }
}

/// Which revision a replayed `Revised` entry is.
#[derive(Clone, Copy, Debug)]
struct LoggedRevision {
    /// The `Revised` entry itself.
    entry: EntryId,
    /// The base entry of the chain it revises.
    of: EntryId,
    rev: u32,
    /// Whether it directly follows the `DELETED` marker of the same `of`
    /// and `rev`: a moved key.
    after_its_marker: bool,
}

/// A replay rule no more specific fault covers.
fn invalid(why: impl std::fmt::Display) -> ReplayFault {
    ReplayFault::Invalid(why.to_string())
}

/// A correction entry that breaks a correction rule.
fn bad_correction(why: impl std::fmt::Display) -> ReplayFault {
    ReplayFault::BadCorrection(why.to_string())
}

/// Replay: `rev` must be the next revision of `chain` (base entry `of`).
fn check_next_rev(chain: Chain, of: EntryId, rev: u32) -> Result<(), ReplayFault> {
    match chain.rev.checked_add(1) {
        Some(expected) if expected == rev => Ok(()),
        Some(expected) => Err(ReplayFault::RevisionSkip {
            of,
            expected,
            found: rev,
        }),
        None => Err(ReplayFault::Invalid(format!(
            "revision {rev} of entry#{}, which already has the most revisions",
            of.0
        ))),
    }
}

/// Why replay refused one entry: no live writer could have written it.
/// [`World::open`] turns any of them into [`Error::Corrupt`]; doctor reports
/// each as its own finding and replays on without the entry.
#[derive(Debug)]
pub(crate) enum ReplayFault {
    /// The entry uses an entity or edge ID that no earlier entry defines.
    DanglingId(EntityId),
    /// The entry uses an attribute ID the schema doesn't define.
    DanglingAttr(AttrId),
    /// A correction that names a missing or non-fact entry, isn't at its
    /// chain's current key, or corrects a deleted chain.
    BadCorrection(String),
    /// A correction whose revision isn't its chain's next one.
    RevisionSkip {
        /// The chain's base entry.
        of: EntryId,
        /// The chain's next revision.
        expected: u32,
        /// The revision the entry carries.
        found: u32,
    },
    /// A write a live writer refuses with this error (a value of the wrong
    /// type, a retracted event, an invalid value, ...).
    Refused(Error),
    /// Any other replay rule.
    Invalid(String),
}

impl ReplayFault {
    /// The fault of a fact a live write refuses with `e`.
    fn from_write(e: Error) -> ReplayFault {
        match e {
            Error::UnknownEntity(id) => ReplayFault::DanglingId(id),
            other => ReplayFault::Refused(other),
        }
    }
}

impl std::fmt::Display for ReplayFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReplayFault::DanglingId(id) => write!(f, "undefined ID {id:?}"),
            ReplayFault::DanglingAttr(attr) => write!(f, "unknown attribute {attr:?}"),
            ReplayFault::BadCorrection(why) | ReplayFault::Invalid(why) => f.write_str(why),
            ReplayFault::RevisionSkip {
                of,
                expected,
                found,
            } => write!(
                f,
                "revision {found} of entry#{} where {expected} was next",
                of.0
            ),
            ReplayFault::Refused(e @ (Error::DottedName(_) | Error::IdShapedHandle(_))) => write!(
                f,
                "{e}. To open this world, dump it with the older binary, rename the identifier and its references in the dump, then reload it"
            ),
            ReplayFault::Refused(e) => write!(f, "{e}"),
        }
    }
}

/// The schema declared by the genesis transaction's entries (without its
/// Commit): node type and attribute `DEFINE`s only, each kind numbered
/// 0, 1, 2, ... in log order, as [`World::create`] writes them.
fn genesis_schema(entries: &[LogEntry]) -> Result<Schema, Error> {
    let mut schema = Schema::new();
    let (mut node_types, mut attrs) = (0usize, 0usize);
    for entry in entries {
        let corrupt = |why: String| Error::Corrupt(format!("genesis entry#{}: {why}", entry.id.0));
        match &entry.body {
            EntryBody::DefineNodeType { id, name } => {
                if usize::from(id.0) != node_types {
                    return Err(corrupt(format!("node type {id:?} out of sequence")));
                }
                node_types += 1;
                schema = schema.node_type(name);
            }
            EntryBody::DefineAttr { id, def } => {
                if def.inferred || def.deprecated {
                    return Err(corrupt(
                        "genesis attributes must be declared and writable".into(),
                    ));
                }
                if usize::try_from(id.0).ok() != Some(attrs) {
                    return Err(corrupt(format!("attribute {id:?} out of sequence")));
                }
                attrs += 1;
                schema = schema.attribute(def.clone());
            }
            EntryBody::Schema(SchemaEdit::Setting { key, value }) => {
                schema = schema.setting(key, value);
            }
            _ => {
                return Err(corrupt(
                    "not a genesis schema definition or world setting".into(),
                ));
            }
        }
    }
    // A log may hold a setting key this build doesn't know.
    Ok(schema.accepting_unknown_settings())
}

struct OpenedPrefix {
    world: World,
    tip: Option<log::ChainTip>,
    rest: Vec<u8>,
    cause: Option<CutCause>,
}

impl OpenedPrefix {
    fn read(
        path: &Path,
        file: &std::fs::File,
        bases: &dyn checkpoint::BaseProvider,
    ) -> Result<Self, Error> {
        if let Some((mut world, base)) = World::verified_checkpoint(path, file, bases) {
            // The cache can race a truncation or failed fsync. If its tip no
            // longer fits the file, let the regular scan rediscover its state.
            if let Ok(tail) = log::scan_after_checkpoint(file, &base, world.journal.next_entry().0)
            {
                world.replay_entries(&tail.entries)?;
                return Ok(Self {
                    world,
                    tip: tail.tip.or(Some(base)),
                    rest: tail.rest,
                    cause: tail.cause,
                });
            }
        }
        let scanned = log::scan_file(file)?;
        Ok(Self {
            world: World::replay(&scanned.entries)?,
            tip: scanned.tip,
            rest: scanned.rest,
            cause: scanned.cause,
        })
    }
}

impl World {
    /// Creates a new world backed by a new log file at `path`.
    ///
    /// The schema is validated exactly as by [`World::in_memory`] before the
    /// file system is touched. Then the file is created (never overwritten:
    /// an existing path fails with [`Error::Io`] of kind `AlreadyExists`),
    /// the header and the schema are written as the genesis transaction
    /// tx#0, and the file and its directory are fsynced. Like an in-memory
    /// world, the new world's [`latest_tx`](World::latest_tx) is `TxId(0)`.
    ///
    /// The file is written under its exclusive advisory lock (taken right
    /// after creating it, before writing, released when this returns), so a
    /// [`World::open`] of the same file meanwhile waits for the genesis to
    /// be whole. Afterwards the world takes the lock only while one of its
    /// transactions commits (see [`Txn::commit`](crate::Txn::commit)): other handles on the
    /// file, in this process or others, can commit in between, and
    /// [`World::catch_up`] applies what they wrote. Advisory means it keeps
    /// out other Kala worlds, not other programs.
    ///
    /// Every later commit is appended to the file and fsynced before it
    /// becomes visible. If an append fails, the commit fails with
    /// [`Error::Io`], the world is left as it was, and every later write
    /// fails with [`Error::Io`] too. If only the fsync failed, the
    /// transaction's bytes are first cut off the file again (best effort),
    /// so the failed commit doesn't reappear on reopen.
    pub fn create(path: &Path, schema: Schema) -> Result<World, Error> {
        let (mut world, genesis) = World::with_genesis(schema)?;
        world.journal.attach_log(LogWriter::create(path, &genesis)?);
        Ok(world)
    }

    /// Opens the world backed by the existing log file at `path` by
    /// replaying its committed transactions: the schema from the genesis
    /// transaction tx#0, then every later transaction's entity `DEFINE`s
    /// and facts, in log order. The rebuilt world answers every read, at
    /// every canon, exactly as the world that wrote the log did, and later
    /// commits are appended to the same file. A clean log is not modified.
    ///
    /// Fails with [`Error::Io`] if the file can't be opened (`NotFound` if
    /// it doesn't exist; it is never created; `InvalidInput` for anything
    /// but a regular file, such as a directory, FIFO or device, refused
    /// before any read), [`Error::BadMagic`] or
    /// [`Error::UnsupportedVersion`] for a foreign header, or
    /// [`Error::Corrupt`] if the log has no committed genesis transaction, a
    /// transaction whose chained checksum doesn't continue the log before it
    /// (an earlier transaction was replaced, even by a valid one; see "The
    /// checksum chain" in [`crate::log`]), or
    /// a committed transaction that a live write could not have produced
    /// (an ID used before its `DEFINE`, a value of the wrong type, a no-op
    /// fact, an edge `DEFINE` with no assert of its triple in its
    /// transaction, a transaction with nothing but its `Commit`, two entries
    /// at one key in one transaction, a `DELETED` or `Revised` entry that
    /// doesn't point at an earlier base fact or skips a revision, a
    /// `DELETED` marker not at its chain's current key or of an already
    /// deleted chain, a `Revised` that changes nothing at the current key,
    /// sits at another key without directly following its rev's `DELETED`
    /// marker, or lands on a key with a current entry, ...).
    ///
    /// The log is read and replayed without the file's lock, so opening a
    /// large world doesn't keep other handles from committing meanwhile.
    /// The open then takes the exclusive (advisory) lock for a moment to
    /// settle what it read, exactly as a commit's catch-up does: the last
    /// transaction it replayed is re-read, transactions committed
    /// during the replay are applied, and an incomplete tail is judged
    /// with no writer in the middle of an append. The world returned is the
    /// file's state at that moment. The lock is held for longer, for a
    /// second read and replay of the whole file (other writers wait that
    /// long, up to their busy timeout), only when the lock-free read can't
    /// be settled: it failed (it caught the file being created or cut, or
    /// the file is corrupt), it found no committed transaction, or its
    /// last transaction is gone or changed (a tail was cut meanwhile). If another handle holds the lock (a
    /// commit, an open's last step or a cut in progress) this waits for it
    /// up to 5 seconds (see [`World::open_waiting`]), then fails with
    /// [`Error::WorldLocked`], the file untouched: no cut, no quarantine.
    /// The opened world takes the lock again only while one of its
    /// transactions commits. If the path is given another file while the
    /// open runs (a `kala load --force`), the open starts over on that
    /// file.
    ///
    /// A torn tail (a last transaction cut short by a crash mid-append, or a
    /// zero-filled tail) was never acknowledged to anyone: it is cut off
    /// the file and fsynced once the rest has replayed cleanly; the world
    /// then continues entry IDs and tx from the last committed transaction.
    /// Before the cut, the cut bytes are saved and fsynced to
    /// `<path>.torn-<valid_len>` (with `-1`, `-2`, ... added if that
    /// exists); if saving them fails, this fails with [`Error::Io`] and the
    /// log is not cut. [`World::recovery`] reports what was cut, why and
    /// where it was saved.
    ///
    /// A damaged tail (a last transaction whose bytes are all there but
    /// fail its body checksum, with no valid begin record after it; exact
    /// rules in [`crate::log`]) may have been acknowledged, so the open
    /// only reports it: the transaction is left out of the world and **in
    /// the file**, [`World::recovery`] says how long it is (no quarantine
    /// file yet), and every write fails with
    /// [`Error::RecoveryUnacknowledged`] until
    /// [`World::acknowledge_recovery`] is called. The next commit then
    /// saves it to the quarantine file and cuts it, under the writer lock.
    /// Because the bytes stay until then, every other handle on the file,
    /// in any process, meets the same damaged tail at its own next commit
    /// and is refused in the same way: none can reuse the lost
    /// transaction's entry IDs without its own caller's acknowledgement.
    ///
    /// Any other damage, in any transaction, is [`Error::Corrupt`] instead,
    /// with the file untouched.
    pub fn open(path: &Path) -> Result<World, Error> {
        Self::open_with(
            path,
            true,
            log::DEFAULT_BUSY_TIMEOUT,
            checkpoint::process_bases(),
        )
    }

    /// Like [`World::open`], but a *damaged* last transaction (see
    /// [`CutCause::Damaged`]) fails the open with
    /// [`Error::RecoveryRequired`] instead of being reported by an opened
    /// world; the file is left untouched either way. The check runs under
    /// the writer lock, so no other handle can change the tail in between.
    /// Use it where a damaged tail must be reviewed before anything is
    /// written (it may hold an acknowledged write); then [`World::open`]
    /// and [`World::acknowledge_recovery`].
    /// Clean logs and torn tails open exactly as with [`World::open`].
    pub fn open_refusing_damaged(path: &Path) -> Result<World, Error> {
        Self::open_with(
            path,
            false,
            log::DEFAULT_BUSY_TIMEOUT,
            checkpoint::process_bases(),
        )
    }

    /// [`World::open`], waiting up to `busy_timeout` (instead of the default
    /// 5 s) for the writer lock the open needs; zero means one attempt. The
    /// world's commits then wait as long (see
    /// [`World::set_busy_timeout`]).
    pub fn open_waiting(path: &Path, busy_timeout: Duration) -> Result<World, Error> {
        Self::open_with(path, true, busy_timeout, checkpoint::process_bases())
    }

    /// [`World::open_refusing_damaged`] with [`World::open_waiting`]'s
    /// bounded wait for the writer lock.
    pub fn open_refusing_damaged_waiting(
        path: &Path,
        busy_timeout: Duration,
    ) -> Result<World, Error> {
        Self::open_with(path, false, busy_timeout, checkpoint::process_bases())
    }

    /// Every open reads checkpoints through `bases`: the process-wide
    /// registry for the public entry points, a caller's own for tests.
    pub(super) fn open_with(
        path: &Path,
        report_damaged: bool,
        busy_timeout: Duration,
        bases: &dyn checkpoint::BaseProvider,
    ) -> Result<World, Error> {
        // The path can come to name another file between opening it and
        // locking it (a `kala load --force` renames a new log over it):
        // then the open starts over on the file the path names now.
        for _ in 0..OPEN_ATTEMPTS {
            if let Some(world) = Self::open_once(path, report_damaged, busy_timeout, bases)? {
                return Ok(world);
            }
        }
        Err(Error::LogDiverged)
    }

    /// One attempt of [`World::open_with`]; `None` if the path no longer
    /// named the opened file once it was locked (nothing was touched).
    ///
    /// The log is scanned and replayed **without** the writer lock, so an
    /// open costs other handles nothing however long the log is. Then,
    /// under the lock, the open is settled as a commit's catch-up is: the
    /// handle's last transaction is re-read (which proves the log before it
    /// is still what was replayed), transactions committed meanwhile are
    /// applied, and the tail is judged with nobody appending. If the first
    /// look can't be settled that way (the file changed under it, or it
    /// caught a file being created or cut), the whole file is scanned and
    /// replayed again under the lock, which is the open of earlier
    /// versions: the result is the same either way.
    fn open_once(
        path: &Path,
        report_damaged: bool,
        busy_timeout: Duration,
        bases: &dyn checkpoint::BaseProvider,
    ) -> Result<Option<World>, Error> {
        let mut writer = LogWriter::open_file(path, busy_timeout)?;
        // Errors of the lock-free look are not final: see below.
        let first =
            OpenedPrefix::read(path, writer.file(), bases).map(|state| (state.world, state.tip));
        #[cfg(feature = "test-hooks")]
        log::fire_hook(log::LogHook::OpenReplayed);
        let held = writer.lock()?;
        if !writer.path_is_this_file()? {
            return Ok(None);
        }
        let settled = match first {
            Ok((mut world, Some(tip))) => {
                writer.stand_at(Some(tip));
                match writer.read_tail(Some(&held), world.journal.next_entry().0, Duration::ZERO) {
                    Ok(tail) => world.replay_entries(&tail.entries).map(|()| {
                        if let Some(tip) = tail.tip {
                            writer.advance(tip);
                        }
                        (world, tail.rest, tail.cause)
                    }),
                    Err(Error::LogDiverged) => Self::scan_and_replay(&mut writer, bases),
                    Err(e) => Err(e),
                }
            }
            _ => Self::scan_and_replay(&mut writer, bases),
        };
        let (mut world, rest, cause) = settled?;
        // An in-memory buffer's length always fits a u64.
        let rest_len = rest.len() as u64;
        // The tail starts where the committed log ends.
        let end = writer.tip().map_or(0, |tip| tip.end);
        let damaged = (cause == Some(CutCause::Damaged)).then(|| DamagedTail::new(end, &rest));
        let recovery = match cause {
            Some(CutCause::Damaged) if !report_damaged => {
                return Err(Error::RecoveryRequired { bytes: rest_len });
            }
            // May have been acknowledged: reported, and left in the file
            // for every handle on it to see under the lock, until one of
            // them cuts it with its caller's acknowledgement.
            Some(CutCause::Damaged) => RecoveryReport {
                bytes_cut: rest_len,
                quarantine: None,
                cause: Some(CutCause::Damaged),
            },
            // Never acknowledged to anyone: cut now, under the lock.
            Some(CutCause::Torn) => writer.cut_tail(&held, &rest, CutCause::Torn)?,
            None => RecoveryReport::default(),
        };
        drop(held);
        world.journal.attach_log(writer);
        world.gate = WriteGate::after_recovery(recovery, damaged);
        Ok(Some(world))
    }

    /// The whole file scanned and replayed, with `writer` put at the end of
    /// its committed log: the world, the incomplete tail's bytes and why
    /// they are incomplete. Under the writer lock this is the file's state.
    fn scan_and_replay(
        writer: &mut LogWriter,
        bases: &dyn checkpoint::BaseProvider,
    ) -> Result<(World, Vec<u8>, Option<CutCause>), Error> {
        let state = OpenedPrefix::read(writer.path(), writer.file(), bases)?;
        writer.stand_at(state.tip);
        Ok((state.world, state.rest, state.cause))
    }

    /// Applies `entries`, the committed transactions that follow the ones
    /// this world has replayed, as the replay of a longer log would.
    pub(super) fn replay_entries(&mut self, entries: &[LogEntry]) -> Result<(), Error> {
        let mut txn = ReplayTxn::default();
        entries
            .iter()
            .try_for_each(|entry| self.replay_entry(entry, &mut txn))
    }

    /// Opens the world in the existing log file at `path` for reading only:
    /// a snapshot of its committed transactions at the moment of the call,
    /// replayed exactly as [`World::open`] replays them, so every read
    /// answers as a `World::open` of the same bytes would. Commits appended
    /// to the file afterwards (by a writer world) are not seen until
    /// [`World::catch_up`] is called (or the world is opened again).
    ///
    /// Never takes the writer lock, and succeeds while another handle holds
    /// it. The log is read and replayed with no lock at all; then that look
    /// is settled under the file's **shared** lock, so the snapshot holds
    /// no transaction whose writer was still between its write and its
    /// fsync: such a transaction is taken back if the fsync fails.
    /// Normally the shared lock is held only for a re-read of the last
    /// transaction and of what was appended since, not for the length of
    /// the log. It is held for a whole second read and replay of the file
    /// (writers wait that long, up to their busy timeout) only when the
    /// lock-free look can't be settled: it failed (it caught the file
    /// being created or cut, or the file is corrupt, which the second look
    /// then reports), it found no committed transaction, or its last
    /// transaction is no longer in the file (a failed fsync took it back,
    /// or a tail was cut, between the look and the lock). The open waits
    /// up to 100 ms for that lock. On timeout it returns a consistent older
    /// snapshot, withholding up to [`OwnedTxn::MAX_GROUP_SIZE`] transactions
    /// from the first read. A verified checkpoint can confirm a newer prefix.
    /// Genesis remains visible. A later [`World::catch_up`] applies the
    /// transactions that survived, including any withheld by an idle lock.
    ///
    /// It never modifies the file system: a torn or
    /// damaged tail is left in the file and only left out in memory, and
    /// [`World::recovery`] reports what `World::open` would cut
    /// (`bytes_cut`, `cause`) with `quarantine: None`.
    ///
    /// Every write (create, assert, retract, correct, a [`Txn`](crate::Txn) op or
    /// commit, a no-op included) fails with [`Error::ReadOnly`] and appends
    /// nothing; [`World::acknowledge_recovery`] has no effect on that.
    ///
    /// Fails as [`World::open`] does short of cutting, never with
    /// [`Error::WorldLocked`]:
    /// [`Error::Io`] if the file can't be read (`NotFound` if it doesn't
    /// exist; it is never created; `InvalidInput` for anything but a
    /// regular file, such as a directory, FIFO or device, refused before
    /// any read), [`Error::BadMagic`] or
    /// [`Error::UnsupportedVersion`] for a foreign header, or
    /// [`Error::Corrupt`] for any damage other than a torn or damaged tail.
    pub fn open_read_only(path: &Path) -> Result<World, Error> {
        Self::open_reader(path, None, checkpoint::process_bases())
    }

    /// Open a read-only snapshot confirmed against the journal under its shared
    /// lock. Backup callers must never export a writer's unflushed transaction.
    pub fn open_snapshot(path: &Path, timeout: std::time::Duration) -> Result<World, Error> {
        Self::open_reader(path, Some(timeout), checkpoint::process_bases())
    }

    pub(super) fn open_reader(
        path: &Path,
        timeout: Option<std::time::Duration>,
        bases: &dyn checkpoint::BaseProvider,
    ) -> Result<World, Error> {
        let file = log::LogFile::open(path)?;
        let look = |file: &log::LogFile| {
            let state = OpenedPrefix::read(path, file.file(), bases)?;
            Ok::<_, Error>((state.world, state.tip, state.rest.len(), state.cause))
        };
        // First a look with no lock at all (the scan and the replay cost
        // the length of the log, and a reader must not keep writers out for
        // that long). Then the look is settled under the shared lock, where
        // no append is in flight: the last transaction replayed is re-read
        // (it would be gone if its writer's fsync failed meanwhile) and
        // what was committed since is applied.
        let first = look(&file);
        #[cfg(feature = "test-hooks")]
        log::fire_hook(log::LogHook::OpenReplayed);
        let wait = timeout.unwrap_or(log::READ_SETTLE_WAIT);
        #[cfg(feature = "test-hooks")]
        let wait = log::read_settle_wait(wait);
        let (mut world, tip, rest, cause) = match file.settle_lock(wait)? {
            Some(shared) => match first {
                Ok((mut world, Some(tip), ..)) => {
                    match file.read_tail(&shared, &tip, world.journal.next_entry().0) {
                        Ok(tail) => {
                            world.replay_entries(&tail.entries)?;
                            (world, tail.tip.or(Some(tip)), tail.rest.len(), tail.cause)
                        }
                        Err(Error::LogDiverged) => look(&file)?,
                        Err(e) => return Err(e),
                    }
                }
                // What a lock-free look makes of a file being created or
                // cut is not final: look again, with nobody writing.
                _ => look(&file)?,
            },
            None if timeout.is_some() => return Err(Error::WorldLocked),
            None => {
                let (tentative, tip, rest, cause) = first?;
                let tip = tip.ok_or_else(|| Error::Corrupt("missing genesis".into()))?;
                drop(tentative);
                let (world, confirmed) = Self::confirmed_reader_prefix(path, &file, bases, tip)?;
                (world, Some(confirmed), rest, cause)
            }
        };
        let recovery = RecoveryReport {
            // A buffer's length always fits a u64.
            bytes_cut: rest as u64,
            quarantine: None,
            cause: cause.filter(|_| rest != 0),
        };
        world.journal.set_reader(Some(LogReader {
            path: path.to_owned(),
            tip,
        }));
        world.gate = WriteGate::read_only(recovery);
        Ok(world)
    }

    /// Format 6 does not mark sync boundaries. Even a partial frame after
    /// several complete frames can belong to the same unflushed group.
    fn confirmed_reader_prefix(
        path: &Path,
        file: &log::LogFile,
        bases: &dyn checkpoint::BaseProvider,
        observed: log::ChainTip,
    ) -> Result<(World, log::ChainTip), Error> {
        let through = TxId(
            observed
                .tx
                .0
                .saturating_sub(OwnedTxn::MAX_GROUP_SIZE as u64),
        );
        if let Some((mut world, tip)) = Self::verified_checkpoint(path, file.file(), bases) {
            if tip.tx >= through {
                return Ok((world, tip));
            }
            let from = (tip, world.journal.next_entry().0);
            let (entries, confirmed) = file.confirmed_entries(Some(from), through, observed.end)?;
            world.replay_entries(&entries)?;
            Ok((world, confirmed))
        } else {
            let (entries, confirmed) = file.confirmed_entries(None, through, observed.end)?;
            Ok((World::replay(&entries)?, confirmed))
        }
    }

    /// A detached, writable in-memory copy of the committed state, for previews.
    /// Writes to this copy cannot touch this world's log or acquire its lock.
    /// Replays the kept entries with the same validation as opening a world;
    /// costs O(log size) memory and replay work. Recovery tails are not copied.
    pub fn preview_copy(&self) -> Result<World, Error> {
        World::replay_with_hash(&self.journal.log_entries(), self.indexes.content_hash)
    }

    /// Rebuilds a world from the entries of a log's committed transactions.
    pub(super) fn replay(entries: &[LogEntry]) -> Result<World, Error> {
        World::replay_with_hash(entries, fnv1a64)
    }

    /// [`World::replay`] with value references hashed by `hash`.
    pub(super) fn replay_with_hash(
        entries: &[LogEntry],
        hash: ContentHash,
    ) -> Result<World, Error> {
        // Split off the genesis transaction: everything up to the first
        // Commit. `read_log`'s scan guarantees the first Commit is tx#0.
        let genesis_end = entries
            .iter()
            .position(|e| matches!(e.body, EntryBody::Commit { .. }))
            .ok_or_else(|| Error::Corrupt("no committed genesis transaction".to_owned()))?;
        let mut world = World::from_genesis(&entries[..=genesis_end])?;
        world.set_rebuild_hash(hash);
        let mut txn = ReplayTxn::default();
        for entry in &entries[genesis_end + 1..] {
            world.replay_entry(entry, &mut txn)?;
        }
        Ok(world)
    }

    /// A world holding just the genesis transaction `genesis` (its schema
    /// `DEFINE`s, then its `Commit`), as a log has it. Fails with
    /// [`Error::Corrupt`] if those entries don't declare a valid schema.
    pub(crate) fn from_genesis(genesis: &[LogEntry]) -> Result<World, Error> {
        let defines = genesis.split_last().map_or(&[][..], |(_, d)| d);
        let mut world = World::in_memory(genesis_schema(defines)?)
            .map_err(|e| Error::Corrupt(format!("genesis schema: {}", ReplayFault::Refused(e))))?;
        // Keep the genesis entries as the file has them, not as this build
        // would re-encode them: `entry` reports what the log says. Kept
        // as given, not through `record_one`: `World::open`'s scan has
        // already refused entry IDs that don't start at 1, but doctor's
        // survey reports them (`EntryIdGap`) and rebuilds anyway, and a
        // rebuild copes with ascending IDs that have gaps (see
        // `Journal::kept_entry`).
        world.journal.clear_entries();
        for e in genesis {
            world.journal.keep(e.clone(), TxId(0));
        }
        Ok(world)
    }

    /// Applies one entry of a transaction after the genesis. Facts are
    /// keyed at the tx of the `Commit` ending their transaction; since the
    /// tx isn't known until then, they're keyed at `latest_tx + 1`, which
    /// the scan guarantees is the Commit's tx. `txn` tracks the rules that
    /// span the current transaction and is reset by its `Commit`.
    pub(super) fn replay_entry(
        &mut self,
        entry: &LogEntry,
        txn: &mut ReplayTxn,
    ) -> Result<(), Error> {
        // The scan guarantees the transaction's Commit has tx `next_tx`.
        let tx = self.next_tx();
        self.apply_entry(entry, txn)
            .map_err(|fault| Error::Corrupt(format!("entry#{}: {fault}", entry.id.0)))?;
        self.journal.record_one(entry.clone(), tx);
        Ok(())
    }

    /// Doctor's replay of one whole transaction `tx` (after the genesis):
    /// like [`World::replay_entry`] for each entry, but an entry that fails
    /// is passed to `refused` with its [`ReplayFault`], left out (not
    /// applied, not kept) and the replay goes on. The transaction counts as
    /// committed at `tx` whatever happened to its entries, so the next one
    /// replays at its own tx even after a skipped transaction (a gap).
    ///
    /// Entries kept this way may have ID gaps; `Journal::kept_entry` copes.
    /// Only a doctor rebuild, never a live world, takes this path.
    pub(crate) fn replay_txn_collecting(
        &mut self,
        tx: TxId,
        entries: &[LogEntry],
        mut refused: impl FnMut(EntryId, ReplayFault),
    ) {
        if tx <= self.latest_tx() {
            // A scan only hands over ascending txs; refuse rather than rewind.
            if let Some(first) = entries.first() {
                refused(
                    first.id,
                    ReplayFault::Invalid(format!("{tx:?} after {:?}", self.latest_tx())),
                );
            }
            return;
        }
        // Facts are keyed at `next_tx()`: make that `tx`.
        self.journal.set_latest_tx(TxId(tx.0 - 1));
        let mut txn = ReplayTxn::default();
        for entry in entries {
            match self.apply_entry(entry, &mut txn) {
                Ok(()) => self.journal.keep(entry.clone(), tx),
                Err(fault) => refused(entry.id, fault),
            }
        }
        // A refused Commit still ends this transaction in a doctor rebuild.
        if self.latest_tx() < tx {
            self.finish_committed_tx(tx);
        }
    }

    /// Every kept entry grouped by transaction, in log order: what doctor
    /// replays for an in-memory world (a file-backed one is re-read from
    /// disk instead).
    pub(crate) fn kept_txns(&self) -> Vec<SurveyedTxn> {
        self.journal.kept_txns()
    }

    /// Validates and applies one replayed entry (see
    /// [`World::replay_entry`]): the rules every entry gets, then the
    /// handler of its kind.
    fn apply_entry(&mut self, entry: &LogEntry, txn: &mut ReplayTxn) -> Result<(), ReplayFault> {
        if !matches!(entry.body, EntryBody::Commit { .. }) {
            txn.has_entries = true;
        }
        let copied = txn.take_expected_copy(&entry.body)?;
        // Only the entry right after a DELETED marker may share its rev.
        let prev_deleted = txn.prev_deleted.take();
        match &entry.body {
            EntryBody::Schema(SchemaEdit::Migration {
                source,
                def,
                skip_unconvertible,
            }) => self.replay_migration_marker(*source, def, *skip_unconvertible, txn),
            EntryBody::Schema(edit) => self
                .apply_schema_edit(edit, self.next_tx(), copied)
                .map_err(ReplayFault::Refused),
            EntryBody::DefineNodeType { .. } | EntryBody::DefineAttr { .. } => Err(invalid(
                "genesis definition outside the genesis transaction; use a schema revision",
            )),
            EntryBody::DefineEntity { id, handle } => {
                self.replay_define_entity(*id, handle.as_deref())
            }
            EntryBody::DefineEdge {
                id,
                source,
                attr,
                target,
            } => {
                let def = EdgeDef {
                    id: *id,
                    source: *source,
                    attr: *attr,
                    target: *target,
                };
                self.replay_define_edge(def, copied, txn)
            }
            EntryBody::Fact {
                entity,
                attr,
                value,
                tick,
                op,
                precision,
            } => {
                let logged = LoggedFact {
                    entity: *entity,
                    attr: *attr,
                    value,
                    tick: *tick,
                    op: *op,
                    precision: *precision,
                };
                self.replay_fact(logged, copied, txn)
            }
            EntryBody::Deleted {
                of,
                rev,
                entity,
                attr,
                value,
                tick,
            } => {
                let at = LoggedFact {
                    entity: *entity,
                    attr: *attr,
                    value,
                    tick: *tick,
                    // Unused: the marker is indexed as Deleted.
                    op: Op::Assert,
                    precision: Precision::Exact,
                };
                self.replay_deleted(*of, *rev, at, txn)
            }
            EntryBody::Revised {
                of,
                rev,
                entity,
                attr,
                value,
                tick,
                op,
                precision,
            } => {
                let logged = LoggedFact {
                    entity: *entity,
                    attr: *attr,
                    value,
                    tick: *tick,
                    op: *op,
                    precision: *precision,
                };
                let revision = LoggedRevision {
                    entry: entry.id,
                    of: *of,
                    rev: *rev,
                    after_its_marker: prev_deleted == Some((*of, *rev)),
                };
                self.replay_revised(revision, logged, txn)
            }
            EntryBody::Commit { tx, .. } => self.replay_commit(*tx, txn),
        }
    }

    /// Replays a migration marker: regenerates the copy sequence the
    /// migration wrote, which the transaction's next entries must match
    /// one by one (see [`ReplayTxn::take_expected_copy`]).
    fn replay_migration_marker(
        &mut self,
        source: AttrId,
        def: &AttrDef,
        skip_unconvertible: bool,
        txn: &mut ReplayTxn,
    ) -> Result<(), ReplayFault> {
        txn.migration_expected = self
            .migration_expected(source, def, skip_unconvertible)
            .map_err(ReplayFault::Refused)?;
        Ok(())
    }

    /// Replays an entity `DEFINE`.
    fn replay_define_entity(
        &mut self,
        id: EntityId,
        handle: Option<&str>,
    ) -> Result<(), ReplayFault> {
        // Validate as a live create would, then check the log
        // assigned exactly the ID a live create assigns.
        let name = self
            .catalog
            .node_types
            .get(usize::from(id.node_type().0))
            .filter(|_| !id.is_edge())
            .map(|nt| nt.name.clone())
            .ok_or_else(|| invalid(format!("entity {id:?} has an unknown node type")))?;
        let def = self
            .catalog
            .prepare_entity(&StagedIds::default(), &name, handle)
            .map_err(ReplayFault::Refused)?;
        if def.id != id {
            return Err(invalid(format!(
                "entity {id:?} defined where {:?} was next",
                def.id
            )));
        }
        // Both replay paths key the transaction at `next_tx`.
        let tx = self.next_tx();
        self.catalog.apply_entity(def, tx);
        Ok(())
    }

    /// Replays an edge `DEFINE`. Unless it is part of a migration's copy
    /// (`copied`), the transaction must go on to assert the edge's triple.
    fn replay_define_edge(
        &mut self,
        edge: EdgeDef,
        copied: bool,
        txn: &mut ReplayTxn,
    ) -> Result<(), ReplayFault> {
        // Exactly what a live interning writes: a ref attribute,
        // endpoints defined by earlier entries, a triple not yet
        // interned, and the next edge sequence.
        let def = self.replay_attr(edge.attr)?;
        if def.value_type != ValueType::Ref {
            return Err(invalid(format!("edge on non-ref attribute {:?}", def.name)));
        }
        for end in [edge.source, edge.target] {
            if !self.catalog.is_defined_staged(&StagedIds::default(), end) {
                return Err(ReplayFault::DanglingId(end));
            }
        }
        // A bidirectional pair is interned once, normalised.
        if def.direction == Some(RefDirection::Bidirectional) && edge.source > edge.target {
            return Err(invalid("bidirectional edge with source > target"));
        }
        let triple = (edge.source, edge.attr, edge.target);
        if let Some(existing) = self.catalog.edge_by_triple.get(&triple) {
            return Err(invalid(format!("triple already interned as {existing:?}")));
        }
        if edge.id.seq() != self.catalog.last_edge_seq(&StagedIds::default()) + 1 {
            return Err(invalid(format!("{:?} out of sequence", edge.id)));
        }
        if !copied {
            txn.unasserted_edges.insert(triple, edge.id);
        }
        let tx = self.next_tx();
        self.catalog.apply_edge(edge, tx);
        Ok(())
    }

    /// Replays a `Fact` entry: validated like a live write and judged by
    /// the same-tick and no-op rules (a migration's verified copy, `copied`,
    /// may be a redundant assert).
    fn replay_fact(
        &mut self,
        logged: LoggedFact<'_>,
        copied: bool,
        txn: &mut ReplayTxn,
    ) -> Result<(), ReplayFault> {
        let def = self.replay_attr(logged.attr)?;
        // A live write stores a bidirectional fact normalised; checked
        // before `prepare_fact`, which would normalise it silently.
        if logged.is_unnormalised(def) {
            return Err(invalid("bidirectional fact with entity > value"));
        }
        // A migration copies edge properties of deprecated
        // attributes too; only entries matching the regenerated copy
        // sequence (`copied`) may write them.
        let deprecated = if copied {
            DeprecatedWrites::MigrationCopy
        } else {
            DeprecatedWrites::Refuse
        };
        let fact = self.prepare_logged(&def.name, logged, deprecated)?;
        // A live write logs a ref fact's DefineEdge ahead of its
        // first stored assert, and a stored retract needs a stored
        // assert, so every stored ref fact's triple has an edge
        // defined by an earlier entry.
        if fact.target.is_some() && !self.has_edge(&fact) {
            return Err(invalid("ref fact with no edge defined before it"));
        }
        self.check_fact_changes_something(&fact, copied)?;
        // A live transaction stores at most one entry per key.
        // Claimed last, so a refused fact claims nothing.
        txn.claim_key(&fact).map_err(invalid)?;
        txn.note_assert(&fact);
        self.index_entry(&fact, Mark::from(fact.op), self.next_tx());
        Ok(())
    }

    /// Replay: the same-tick and no-op rules of a live write for `fact`,
    /// judged against everything before it.
    fn check_fact_changes_something(
        &self,
        fact: &FactDef,
        copied: bool,
    ) -> Result<(), ReplayFault> {
        // A live write never stores a fact at a key whose current
        // entry has the opposite op: a same-tick conflict. (The same
        // op again is a no-op, caught below.) A key whose current
        // entry is a DELETED marker holds nothing. Judged at the
        // latest canon; the current transaction's entries are
        // already in.
        let mut prefix = key::e_value_prefix(fact.entity, fact.attr, fact.key_value());
        let all = TxId(u64::MAX);
        if let Some(stored) = op_at_tick(&[&self.indexes.e_index], &mut prefix, fact.tick, all)
            && stored != fact.op
        {
            return Err(invalid(format!(
                "a same-tick conflict: {:?} at {:?} where {stored:?} is current",
                fact.op, fact.tick
            )));
        }
        // A live write never stores a no-op: an assert of a value
        // that holds at its tick, or a retract of one that doesn't.
        // Judged like a live write, against everything before it
        // (the current transaction's earlier facts are already in).
        let held = holds(
            &[&self.indexes.e_index],
            &mut prefix,
            fact.tick,
            all,
            Work::NONE,
        );
        if !copied && held == (fact.op == Op::Assert) {
            return Err(invalid(format!(
                "a no-op {:?} at {:?} (the value {} held there)",
                fact.op,
                fact.tick,
                if held { "already" } else { "never" }
            )));
        }
        Ok(())
    }

    /// Replays a `DELETED` marker: revision `rev` of the chain of base
    /// entry `of`, at the key `at` of the chain's current fact.
    fn replay_deleted(
        &mut self,
        of: EntryId,
        rev: u32,
        at: LoggedFact<'_>,
        txn: &mut ReplayTxn,
    ) -> Result<(), ReplayFault> {
        let def = self.replay_attr(at.attr)?;
        if at.is_unnormalised(def) {
            return Err(bad_correction(
                "bidirectional DELETED marker with entity > value",
            ));
        }
        let chain = self.journal.replay_chain(of).map_err(bad_correction)?;
        let current = chain.current.ok_or_else(|| {
            bad_correction(format!("the chain of entry#{} is already deleted", of.0))
        })?;
        check_next_rev(chain, of, rev)?;
        // The marker sits at the key of the chain's current fact.
        // (Its op is unused: the marker is indexed as Deleted.)
        let fact = self
            .stored_fact_def(at.entity, at.attr, at.value, at.tick, at.op)
            .map_err(ReplayFault::Refused)?;
        if self.journal.op_if_at_key(current, &fact).is_none() {
            return Err(bad_correction(format!(
                "DELETED marker not at the current key of entry#{}",
                of.0
            )));
        }
        txn.claim_key(&fact).map_err(invalid)?;
        self.index_entry(&fact, Mark::Deleted, self.next_tx());
        self.journal.set_chain(of, rev, None);
        txn.prev_deleted = Some((of, rev));
        Ok(())
    }

    /// Replays a `Revised` entry: the new current fact of its chain, either
    /// in place (same key, another op or precision) or at a moved key right
    /// after the `DELETED` marker of the old one.
    fn replay_revised(
        &mut self,
        revision: LoggedRevision,
        logged: LoggedFact<'_>,
        txn: &mut ReplayTxn,
    ) -> Result<(), ReplayFault> {
        let LoggedRevision { entry, of, rev, .. } = revision;
        let def = self.replay_attr(logged.attr)?;
        if def.name == crate::RETIRED_ATTRIBUTE {
            return Err(bad_correction(
                "a node retirement can only be undone by deleting its entry",
            ));
        }
        if logged.is_unnormalised(def) {
            return Err(bad_correction(
                "bidirectional revised fact with entity > value",
            ));
        }
        // Validated like a live write (type, defined IDs, string
        // length, RetractEvent); not judged by the hold-based no-op
        // rules, which don't apply to corrections.
        let fact = self.prepare_logged(&def.name, logged, DeprecatedWrites::Correction)?;
        // A live correction interns the edge of a revised assert's
        // triple before it, as for a fact; a revised retract may be
        // the triple's only entry (no edge).
        if fact.target.is_some() && fact.op == Op::Assert && !self.has_edge(&fact) {
            return Err(invalid("revised ref assert with no edge defined before it"));
        }
        let chain = self.journal.replay_chain(of).map_err(bad_correction)?;
        if revision.after_its_marker {
            self.check_moved_revision(&fact)?;
        } else {
            self.check_in_place_revision(chain, of, rev, &fact)?;
        }
        txn.claim_key(&fact).map_err(invalid)?;
        // Only an accepted revised assert asserts its edge's triple
        // (as for a Fact): a refused one must leave the edge
        // unasserted, so doctor's collecting replay judges the
        // Commit like a fresh rebuild.
        txn.note_assert(&fact);
        self.index_entry(&fact, Mark::from(fact.op), self.next_tx());
        self.journal.set_chain(of, rev, Some(entry));
        Ok(())
    }

    /// Replay: the rule for a `Revised` at a moved key, right after the
    /// `DELETED` marker of the old one (which already took this rev).
    fn check_moved_revision(&self, fact: &FactDef) -> Result<(), ReplayFault> {
        // The same-tick rule at the new key: a live writer errs on the
        // opposite op and writes no Revised for the same one, so any
        // current entry there means no live writer wrote this.
        let mut prefix = key::e_value_prefix(fact.entity, fact.attr, fact.key_value());
        let all = TxId(u64::MAX);
        if let Some(stored) = op_at_tick(&[&self.indexes.e_index], &mut prefix, fact.tick, all) {
            return Err(invalid(format!(
                "a moved revision onto {:?} where {stored:?} is current",
                fact.tick
            )));
        }
        Ok(())
    }

    /// Replay: the rules for a `Revised` that revises its chain's current
    /// fact in place: same key, its own next rev, another op or precision.
    fn check_in_place_revision(
        &self,
        chain: Chain,
        of: EntryId,
        rev: u32,
        fact: &FactDef,
    ) -> Result<(), ReplayFault> {
        let current = chain.current.ok_or_else(|| {
            bad_correction(format!(
                "a revision of the deleted chain of entry#{} not right after its \
                 DELETED marker",
                of.0
            ))
        })?;
        check_next_rev(chain, of, rev)?;
        let Some((c_op, c_precision)) = self.journal.op_if_at_key(current, fact) else {
            return Err(bad_correction(format!(
                "a revision of entry#{} at another key not right after its \
                 DELETED marker",
                of.0
            )));
        };
        if (fact.op, fact.precision) == (c_op, c_precision) {
            return Err(invalid(format!(
                "a revision of entry#{} that changes nothing",
                of.0
            )));
        }
        Ok(())
    }

    /// Replays a `Commit`: checks the transaction it ends could have been
    /// written, then makes `tx` the latest and resets `txn` for the next.
    fn replay_commit(&mut self, tx: TxId, txn: &mut ReplayTxn) -> Result<(), ReplayFault> {
        if tx != self.next_tx() {
            return Err(invalid(format!("{tx:?} out of sequence")));
        }
        // A live commit with nothing staged appends nothing.
        if !txn.has_entries {
            return Err(invalid("a transaction with nothing but its Commit"));
        }
        // A live write interns an edge only for a stored assert of
        // its triple in the same transaction.
        if let Some(id) = txn.unasserted_edges.values().min() {
            return Err(invalid(format!(
                "{id:?} defined in a transaction that doesn't assert its triple"
            )));
        }
        *txn = ReplayTxn::default();
        #[cfg(any(test, feature = "test-hooks"))]
        {
            self.journal.replayed_commits += 1;
        }
        self.finish_committed_tx(tx);
        Ok(())
    }

    /// Replay: the definition of the attribute an entry names.
    fn replay_attr(&self, attr: AttrId) -> Result<&AttrDef, ReplayFault> {
        self.catalog
            .attributes
            .get(attr.0 as usize)
            .ok_or(ReplayFault::DanglingAttr(attr))
    }

    /// Replay: the logged fact validated as a live write of attribute
    /// `attr` (its name) would be, carrying the entry's precision.
    fn prepare_logged(
        &self,
        attr: &str,
        logged: LoggedFact<'_>,
        deprecated: DeprecatedWrites,
    ) -> Result<FactDef, ReplayFault> {
        let request = FactRequest {
            entity: logged.entity,
            attr,
            value: logged.value,
            tick: logged.tick,
            op: logged.op,
            precision: logged.precision,
            deprecated,
        };
        let fact = self
            .prepare_fact(&StagedIds::default(), request)
            .map_err(ReplayFault::from_write)?;
        self.validate_lifetime(&fact, None, Work::NONE)
            .map_err(ReplayFault::from_write)?;
        Ok(fact)
    }

    /// Replay: whether the triple of the `ref` fact `fact` has an edge
    /// defined by an earlier entry (`false` for a non-ref fact).
    fn has_edge(&self, fact: &FactDef) -> bool {
        fact.target.is_some_and(|target| {
            self.catalog
                .edge_of(&StagedIds::default(), fact.entity, fact.attr, target)
                .is_some()
        })
    }
}

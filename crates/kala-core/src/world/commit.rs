//! Publish a staged transaction and report the overlaps changed by its commit.

use super::commit_warnings::CapturedWarnings;
use super::concurrency::IdMap;
use super::schema_ops::OrderedEntry;
use super::txn::{CommitResult, Txn};
use crate::error::Error;
use crate::log::{EncodedTxn, EntryId, WriterLock};
use crate::overlap::Warnings;

impl Txn<'_> {
    /// Makes every staged entity, write and correction visible as one new
    /// transaction and returns its tx and the number of entries stored.
    ///
    /// With nothing staged (only no-ops), nothing is appended and the tx
    /// doesn't advance; a transaction that only creates entities does
    /// advance it. Fails with [`Error::TransactionAborted`], applying
    /// nothing, if a write in the transaction failed.
    ///
    /// In a file-backed world entries are appended in operation order, with
    /// every ID defined before use and the `COMMIT` last, in one write and
    /// fsynced, and only then applied in memory. If that fails, the commit
    /// returns [`Error::Io`], nothing is applied, and the world refuses
    /// further writes.
    ///
    /// **Other handles on the same file.** The commit takes the log file's
    /// exclusive lock for its own length only, waiting up to the world's
    /// busy timeout for another holder ([`Error::WorldLocked`] after it; see
    /// [`World::set_busy_timeout`](crate::World::set_busy_timeout)), and releases it on every path out, a
    /// panic included. Under the lock it first looks at the file:
    ///
    /// - transactions other handles appended since this handle last looked
    ///   are applied to the world (as [`World::catch_up`](crate::World::catch_up) does). If there
    ///   are any, this transaction was staged on a world that is no longer
    ///   the latest, and it is committed **over** them (below);
    /// - a torn last transaction (a writer died mid-append) is cut off, as
    ///   [`World::open`](crate::World::open) cuts it: saved to a quarantine file first and
    ///   reported by [`World::recovery`](crate::World::recovery). The commit then goes ahead;
    /// - a damaged last transaction (all there, checksum wrong) is not cut:
    ///   the commit fails with [`Error::RecoveryRequired`], the file
    ///   untouched, and so does every later one until
    ///   [`World::acknowledge_recovery`](crate::World::acknowledge_recovery) is called; the next commit then
    ///   cuts it (quarantine file, report) and goes ahead;
    /// - a file that is no longer this handle's log is
    ///   [`Error::LogDiverged`], and a tail that isn't a valid continuation
    ///   is [`Error::Corrupt`] (see [`World::catch_up`](crate::World::catch_up)); nothing is
    ///   written.
    ///
    /// **Committing over newer transactions.** Everything a transaction
    /// allocates is provisional until it commits: entity and edge IDs,
    /// entry IDs, its tx. If other transactions were appended since it
    /// began, the commit, still under the lock:
    ///
    /// 1. under [`Concurrency::Optimistic`](crate::Concurrency::Optimistic) (the default), checks what the
    ///    transaction **read** ([`Txn::values_at`], find-or-create, a
    ///    correction's entry, the `note_*` methods) against the entries
    ///    those transactions appended. If one of them wrote through a key
    ///    it read, the commit fails with [`Error::Conflict`] and writes
    ///    nothing; run the transaction again. Blind writes never conflict.
    ///    [`Concurrency::Weak`](crate::Concurrency::Weak) skips this step;
    /// 2. makes the transaction's operations again, in order, on the
    ///    caught-up world: what one writer making them now would store.
    ///    Entities and edges get their final IDs
    ///    ([`CommitResult::ids`] maps the provisional ones); an edge a
    ///    newer commit interned for the same triple is reused; a write
    ///    that became redundant is "0 changed"
    ///    ([`CommitResult::finalized`] has the outcome of each operation);
    ///    an operation the store's rules now refuse (a duplicate handle,
    ///    the opposite op at the same tick, an entry corrected meanwhile
    ///    ([`Error::AlreadyCorrected`]: a correction is never stacked on
    ///    another writer's), a deprecated attribute, strict schema, a
    ///    value's type) fails the commit with its ordinary error, nothing
    ///    written;
    /// 3. keeps the ticks resolved during staging and reports a movement of
    ///    the starting latest tick by a concurrent commit
    ///    ([`CommitResult::latest_tick_moved`]).
    ///
    /// A transaction that staged nothing (every write was a no-op where it
    /// began) is a read: it returns without taking the lock, as if it had
    /// committed when it began.
    ///
    /// The auto-committed writes ([`World::assert`](crate::World::assert), [`World::retract`](crate::World::retract),
    /// [`World::correct`](crate::World::correct), [`World::create_entity`](crate::World::create_entity)) take the lock before
    /// they stage their one write, so they are judged on the latest state
    /// and never conflict.
    pub fn commit(self) -> Result<CommitResult, Error> {
        self.commit_with(true)
    }

    /// [`Txn::commit`] without the write warnings: the returned
    /// [`CommitResult::warnings`] is always empty. Everything stored (log
    /// bytes, entry and edge IDs, tx numbering) is identical to `commit`.
    ///
    /// For the fixture loader, which discards warnings: computing them
    /// rescans each touched cardinality-one side's whole history and is
    /// quadratic in the overlapping values one transaction touches
    /// (security review H1/H2).
    pub fn commit_quiet(self) -> Result<CommitResult, Error> {
        self.commit_with(false)
    }

    /// The body of [`Txn::commit`]; `warn` selects whether the overlap
    /// warnings diff is computed. Nothing else depends on it.
    pub(super) fn commit_with(self, warn: bool) -> Result<CommitResult, Error> {
        self.commit_under(warn, None)
    }

    pub(super) fn commit_under(
        mut self,
        warn: bool,
        group_lock: Option<WriterLock>,
    ) -> Result<CommitResult, Error> {
        if self.s.poisoned {
            return Err(Error::TransactionAborted);
        }
        self.check_deadline()?;
        self.world.accepts_writes()?;
        if self.s.staging.order.is_empty() {
            self.validate_older_reads()?;
            return Ok(CommitResult {
                committed: false,
                tx: self.world.latest_tx(),
                changed: 0,
                declared: 0,
                entries: Vec::new(),
                edges: Vec::new(),
                warnings: Warnings::default(),
                schema: Vec::new(),
                ids: IdMap::default(),
                latest_tick_moved: None,
                finalized: None,
            });
        }
        // The writer lock, from here until the log has the transaction (or
        // this returns: the guard releases it on every path, a panic
        // included). `None` only in memory.
        let held = match self.s.held.take() {
            Some(held) => Some(held),
            None => {
                let locked = if let Some(lock) = group_lock {
                    self.world.journal.after_lock(&lock);
                    Ok(Some(lock))
                } else {
                    let busy = self.world.busy_timeout();
                    if let Some(deadline) = self.s.deadline {
                        self.world.set_busy_timeout(
                            busy.min(deadline.saturating_duration_since(std::time::Instant::now())),
                        );
                    }
                    let locked = self.world.lock_log();
                    self.world.set_busy_timeout(busy);
                    locked
                };
                self.check_deadline()?;
                match locked? {
                    Some(held) => {
                        let applied = self.catch_up_under_lock(&held)?;
                        // Reads made on an older snapshot than the one this
                        // transaction began on are checked against the
                        // transactions in between as well, by the same
                        // path: the world is put back on its committed
                        // schema and the operations are made again (which,
                        // with nothing appended since, stages what was
                        // staged).
                        if applied > 0 || self.reads_behind() > 0 {
                            if let Some(before) = self.s.schema.schema_before.take() {
                                before.restore(&mut self.world.catalog);
                            }
                            return self.finalize(held, applied, warn);
                        }
                        Some(held)
                    }
                    None => None,
                }
            }
        };
        let latest_tick_moved = self.tick_moved(&self.s.tracking.ops);
        let encoded = self.encode_ordered()?;
        let scope = self.warning_scope(warn);
        let overlap_schema_changed = self.overlap_schema_changed();
        // The staged schema edits were applied provisionally; the world is
        // the committed one again until the log has the transaction.
        if let Some(before) = self.s.schema.schema_before.take() {
            before.restore(&mut self.world.catalog);
        }
        let before = CapturedWarnings::capture(scope, self.world, overlap_schema_changed);
        self.check_deadline()?;
        self.world.journal.append(held.as_ref(), &encoded)?;
        // A group holds its outer lock and keeps this copy private until sync.
        drop(held);
        let previous = self.world.latest_tx();
        let entries = self.apply(&encoded);
        self.world.finish_committed_tx(self.s.tx);
        self.world
            .warning_cache
            .committed(previous, self.s.tx, overlap_schema_changed);
        self.world.journal.record(encoded.entries, self.s.tx);
        let warnings = before.warnings(self.world);
        Ok(CommitResult {
            committed: true,
            tx: self.s.tx,
            changed: self.s.staging.entries.len(),
            declared: self.s.schema.schema_changes.len(),
            entries,
            edges: self.s.staging.ids.edges.iter().map(|d| d.id).collect(),
            warnings,
            schema: std::mem::take(&mut self.s.schema.schema_changes),
            ids: IdMap::default(),
            latest_tick_moved,
            finalized: None,
        })
    }

    /// The first thing a commit does once it holds the lock `held`: reads
    /// what other handles appended since this handle last looked, applies
    /// it to the world and returns how many transactions that was. An
    /// incomplete tail is cut as [`World::apply_tail`] says. If anything
    /// was appended, the transaction's provisional schema edits are taken
    /// back first: they were staged on a schema that is no longer the
    /// latest.
    fn catch_up_under_lock(&mut self, held: &WriterLock) -> Result<usize, Error> {
        let Some(tail) = self
            .world
            .read_tail(Some(held), std::time::Duration::ZERO)?
        else {
            return Ok(0);
        };
        if tail.tip.is_some()
            && let Some(before) = self.s.schema.schema_before.take()
        {
            before.restore(&mut self.world.catalog);
        }
        self.world.apply_tail(tail, Some(held))
    }

    /// Applies every staged operation to the world in operation order,
    /// after the log has them as `encoded` (one logged entry per
    /// operation). Returns the IDs of the fact and correction entries, in
    /// log order.
    fn apply(&mut self, encoded: &EncodedTxn) -> Vec<EntryId> {
        let mut entries = Vec::new();
        let mut migrating = false;
        for (ordered, logged) in self.s.staging.order.iter().zip(&encoded.entries) {
            self.s
                .apply_one(self.world, ordered, logged.id, &mut migrating);
            if matches!(ordered, OrderedEntry::Fact(_)) {
                entries.push(logged.id);
            }
        }
        entries
    }
}

//! Bounded transaction options and session-owned snapshot state.
use crate::{
    error::{Failure, INVALID},
    message::Map,
    packstream::{self, Value},
    reads::Reads,
    registry::{Registry, WriteSlot},
    server::ServerConfig,
    write,
};
use kala_core::{Concurrency, OwnedTxn, World};
use kala_lang::write::StagedWrite;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) struct Options {
    pub read_only: bool,
    pub concurrency: Concurrency,
    pub pessimistic: bool,
    pub timeout: Duration,
    pub bookmark: u64,
}
impl Options {
    pub fn parse(extra: &Map, db: &str, config: &ServerConfig) -> Result<Self, Failure> {
        let read_only = match extra.get("mode") {
            None => false,
            Some(Value::String(m)) if m == "r" => true,
            Some(Value::String(m)) if m == "w" => false,
            _ => return Err(Failure::invalid()),
        };
        let mut pessimistic = false;
        let mut concurrency = Concurrency::default();
        if let Some(metadata) = extra.get("tx_metadata") {
            let Value::Map(metadata) = metadata else {
                return Err(Failure::invalid());
            };
            packstream::encode_with_limits(
                &Value::Map(metadata.clone()),
                16 * 1024,
                config.max_depth,
            )
            .map_err(|_| Failure::new(INVALID, "tx_metadata exceeds the 16 KiB limit"))?;
            if let Some(mode) = metadata.get("concurrency_mode") {
                concurrency = match mode {
                    Value::String(s) if s == "weak" => Concurrency::Weak,
                    Value::String(s) if s == "optimistic" => Concurrency::Optimistic,
                    Value::String(s) if s == "pessimistic" => {
                        pessimistic = true;
                        Concurrency::Optimistic
                    }
                    _ => {
                        return Err(Failure::new(
                            INVALID,
                            "concurrency_mode must be weak, optimistic or pessimistic",
                        ));
                    }
                };
            }
        }
        let timeout = match extra.get("tx_timeout") {
            None | Some(Value::Integer(0)) => config.tx_timeout,
            Some(Value::Integer(ms)) if *ms > 0 => {
                config.tx_timeout.min(Duration::from_millis(*ms as u64))
            }
            _ => return Err(Failure::invalid()),
        };
        let mut bookmark = 0;
        if let Some(bookmarks) = extra.get("bookmarks") {
            let Value::List(bookmarks) = bookmarks else {
                return Err(Failure::new(
                    write::BOOKMARK,
                    "bookmarks must be a list of strings",
                ));
            };
            if bookmarks.len() > 64 {
                return Err(Failure::new(
                    write::BOOKMARK,
                    "at most 64 bookmarks are allowed",
                ));
            }
            for item in bookmarks {
                let Value::String(s) = item else {
                    return Err(Failure::new(write::BOOKMARK, "invalid bookmark"));
                };
                // A driver's bookmark manager sends every bookmark it holds,
                // whatever database the request targets: one that names
                // another database is skipped, only a malformed one refused.
                if let Some(tx) = bookmark_tx(s, db)? {
                    bookmark = bookmark.max(tx);
                }
            }
        }
        Ok(Self {
            read_only,
            concurrency,
            pessimistic,
            timeout,
            bookmark,
        })
    }
}
/// The tx a `kala:<db>:<tx>` bookmark names, or `None` when it is a
/// well-formed bookmark of another database (which says nothing about `db`).
fn bookmark_tx(bookmark: &str, db: &str) -> Result<Option<u64>, Failure> {
    let bad = || Failure::new(write::BOOKMARK, "invalid bookmark");
    if bookmark.len() > 256 {
        return Err(bad());
    }
    let (name, tx) = bookmark
        .strip_prefix("kala:")
        .and_then(|rest| rest.rsplit_once(':'))
        .ok_or_else(bad)?;
    if !kala_system::valid_database_name(name)
        || tx.is_empty()
        || !tx.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(bad());
    }
    let tx = tx.parse::<u64>().map_err(|_| bad())?;
    Ok((name == db).then_some(tx))
}
/// What an explicit transaction reads and, once it writes, stages into.
pub(crate) enum Snapshot {
    /// The registry's shared read snapshot, pinned when the transaction
    /// began. An ordinary transaction starts here, and one
    /// that never writes stays here: it costs no replay and no slot.
    Read(Arc<World>),
    /// A private writable handle and the transaction staged on it, opened
    /// at the transaction's first write form, with its slot under the
    /// write-transaction cap.
    Write(Box<OwnedTxn>, WriteSlot),
}
pub(crate) struct Transaction {
    pub snapshot: Snapshot,
    pub db: String,
    pub read_only: bool,
    /// The mode BEGIN asked for; set on the writable handle when it opens.
    pub concurrency: Concurrency,
    pub forms: Vec<StagedWrite>,
    pub bytes: usize,
    pub queried: bool,
    /// The summary type includes reads for a query, a read pipeline or RETURN.
    pub summary_reads: bool,
    pub mode_set: bool,
    /// Indexes into forms for which the per-operation report goes in the summary.
    pub cypher_forms: Vec<usize>,
    pub server_statement: bool,
    /// What the queries run so far depend on, kept until the writable
    /// handle exists to record it on.
    pub pending: Reads,
    /// The end of the transaction's total time (`--tx-timeout`, or the
    /// client's shorter `tx_timeout`). It bounds all server-side work:
    /// queries, staging, the commit and sending responses.
    pub deadline: Instant,
    /// When the client has been idle for too long: counted from the moment
    /// the last response was sent, and only read while the next request is
    /// awaited. Work in progress is never "idle".
    pub idle_deadline: Instant,
}
impl Transaction {
    /// The pinned snapshot plus all changes staged by earlier statements.
    pub fn read_view(&mut self) -> Result<&World, Failure> {
        match &mut self.snapshot {
            Snapshot::Read(world) => Ok(world),
            Snapshot::Write(tx, _) => tx.read_view().map_err(|e| write::store_error(e, true)),
        }
    }
    /// Attach dependencies before opening a writer or directly to a live transaction.
    pub fn record(&mut self, reads: &Reads, include_in_summary: bool) {
        self.queried = true;
        self.summary_reads |= include_in_summary;
        if reads.is_empty() {
            return;
        }
        match &mut self.snapshot {
            Snapshot::Write(owned, _) => {
                owned.with(|tx| {
                    if tx.schema_changes().is_empty() {
                        reads.note(tx);
                    } else {
                        tx.note_read_all();
                    }
                });
            }
            Snapshot::Read(_) if !self.read_only => self.pending.merge(reads),
            _ => {}
        }
    }
    /// The transaction's writable handle, if it has written.
    pub fn written(&mut self) -> Option<&mut OwnedTxn> {
        match &mut self.snapshot {
            Snapshot::Write(tx, _) => Some(tx),
            Snapshot::Read(_) => None,
        }
    }
    /// The writable transaction, opened now if this is the first write.
    ///
    /// Opening takes a slot under the write-transaction cap (for `account`)
    /// and replays the world into a private handle, so it happens here, at
    /// the first write form, and never at BEGIN: drivers begin every
    /// transaction in write mode, and most of them only read.
    ///
    /// A reader pins its snapshot when it first queries. Open the writer
    /// against that same history so staging, reads and commit validation
    /// agree on identities even when a concurrent commit won the race.
    /// A blind first Datalog write can adopt the writer's current snapshot.
    /// `admin` is whether the identity administers the database: without
    /// it the transaction may add to the schema but not change what the
    /// committed schema has (`Txn::set_schema_additions_only`).
    pub fn writer(
        &mut self,
        registry: &Registry,
        config: &ServerConfig,
        account: &str,
        admin: bool,
    ) -> Result<&mut OwnedTxn, Failure> {
        if let Snapshot::Read(world) = &self.snapshot {
            let begun = Arc::clone(world);
            let pinned = begun.latest_tx();
            let slot = registry.write_slot(config.max_write_transactions, account)?;
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            let writer = registry.open_writer(&self.db, config.busy_timeout.min(remaining))?;
            if writer.latest_tx() < pinned {
                return Err(Failure::new(
                    write::CONFLICT,
                    "the world changed; run the transaction again",
                ));
            }
            let mut owned = if self.queried {
                writer
                    .into_transaction_at(&begun)
                    .map_err(|e| write::store_error(e, true))?
            } else {
                writer.into_transaction()
            };
            owned.with(|tx| {
                tx.set_concurrency(self.concurrency);
                tx.set_deadline(self.deadline);
                tx.set_schema_additions_only(!admin);
                tx.set_start_tick(begun.latest_tick());
                self.pending.note(tx);
            });
            self.pending = Reads::default();
            self.snapshot = Snapshot::Write(Box::new(owned), slot);
        }
        self.written().ok_or_else(Failure::invalid)
    }
    /// When to give up waiting for the client's next request.
    pub fn idle_expires(&self) -> Instant {
        self.deadline.min(self.idle_deadline)
    }
}

//! Bounded transaction options and session-owned snapshot state.
mod concurrency;

pub(crate) use concurrency::ConcurrencyMode;

use crate::{
    error::{Failure, INVALID},
    message::Map,
    packstream::{self, Value},
    reads::Reads,
    registry::{Registry, WriteSlot},
    server::ServerConfig,
    write,
};
use kala_core::{OwnedTxn, World};
use kala_lang::write::StagedWrite;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) struct Options {
    pub read_only: bool,
    pub concurrency: ConcurrencyMode,
    pub compact_summary: bool,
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
        let mut concurrency = ConcurrencyMode::default();
        let mut compact_summary = false;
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
                concurrency = ConcurrencyMode::parse(mode)?;
            }
            if let Some(details) = metadata.get("summary_details") {
                match details {
                    Value::String(s) if s == "full" => compact_summary = false,
                    Value::String(s) if s == "compact" => compact_summary = true,
                    _ => {
                        return Err(Failure::new(
                            INVALID,
                            "summary_details must be full or compact",
                        ));
                    }
                }
            }
        }
        let tx_limits = config.tx_limits();
        let timeout = match extra.get("tx_timeout") {
            None | Some(Value::Integer(0)) => tx_limits.tx_timeout,
            Some(Value::Integer(ms)) if *ms > 0 => {
                tx_limits.tx_timeout.min(Duration::from_millis(*ms as u64))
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
            compact_summary,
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
    /// began, with reads accumulated before a write handle opens.
    /// An ordinary transaction starts here, and one that never writes
    /// stays here: it costs no replay and no slot.
    Read { world: Arc<World>, pending: Reads },
    /// A private writable handle, its slot under the write-transaction cap,
    /// and its staged forms, opened at the first write or by the mode at BEGIN.
    Write {
        tx: Box<OwnedTxn>,
        _slot: WriteSlot,
        forms: Vec<StagedWrite>,
        /// Indexes into `forms` for which the per-operation report goes in the summary.
        cypher_forms: Vec<usize>,
    },
}
pub(crate) struct Transaction {
    pub snapshot: Snapshot,
    pub db: String,
    pub read_only: bool,
    /// The selected mode; applied to a writer when it opens.
    pub concurrency: ConcurrencyMode,
    pub compact_summary: bool,
    pub bytes: usize,
    pub queried: bool,
    /// The summary type includes reads for a query, a read pipeline or RETURN.
    pub summary_reads: bool,
    pub mode_set: bool,
    pub server_statement: bool,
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
    /// The number of write forms or statements staged in this transaction.
    pub fn form_count(&self) -> usize {
        match &self.snapshot {
            Snapshot::Read { .. } => 0,
            Snapshot::Write { forms, .. } => forms.len(),
        }
    }

    /// Whether any write forms or statements have been staged in this transaction.
    pub fn has_forms(&self) -> bool {
        self.form_count() > 0
    }

    /// Records a staged write form or statement on the opened write snapshot.
    pub fn push_form(&mut self, form: StagedWrite, is_cypher: bool) {
        if let Snapshot::Write {
            forms,
            cypher_forms,
            ..
        } = &mut self.snapshot
        {
            if is_cypher {
                cypher_forms.push(forms.len());
            }
            forms.push(form);
        }
    }

    /// The pinned snapshot plus all changes staged by earlier statements.
    pub fn read_view(&mut self) -> Result<&World, Failure> {
        match &mut self.snapshot {
            Snapshot::Read { world, .. } => Ok(world),
            Snapshot::Write { tx, .. } => tx.read_view().map_err(|e| write::store_error(e, true)),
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
            Snapshot::Write { tx, .. } => {
                tx.with(|t| {
                    if t.schema_changes().is_empty() {
                        reads.note(t);
                    } else {
                        t.note_read_all();
                    }
                });
            }
            Snapshot::Read { pending, .. } if !self.read_only => pending.merge(reads),
            Snapshot::Read { .. } => {}
        }
    }
    /// The transaction's writable handle, if it is already open.
    pub fn written(&mut self) -> Option<&mut OwnedTxn> {
        match &mut self.snapshot {
            Snapshot::Write { tx, .. } => Some(tx),
            Snapshot::Read { .. } => None,
        }
    }
    /// The writable transaction, opened now if this is the first write.
    ///
    /// Opening takes a slot under the write-transaction cap (for `account`)
    /// and replays the world into a private handle. Modes that start with a
    /// read snapshot defer that cost until the first write form. Drivers
    /// begin in write mode by default even for transactions that only read.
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
        if let Snapshot::Read { world, pending } = &mut self.snapshot {
            let begun = Arc::clone(world);
            let pinned = begun.latest_tx();
            let tx_limits = config.tx_limits();
            let slot = registry.write_slot(tx_limits.max_write_transactions, account)?;
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            let writer = registry.open_writer(&self.db, tx_limits.busy_timeout.min(remaining))?;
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
            let taken_pending = std::mem::take(pending);
            owned.with(|tx| {
                tx.set_concurrency(self.concurrency.core_mode());
                tx.set_deadline(self.deadline);
                tx.set_schema_additions_only(!admin);
                tx.set_start_tick(begun.latest_tick());
                taken_pending.note(tx);
            });
            self.snapshot = Snapshot::Write {
                tx: Box::new(owned),
                _slot: slot,
                forms: Vec::new(),
                cypher_forms: Vec::new(),
            };
        }
        self.written().ok_or_else(Failure::invalid)
    }
    /// When to give up waiting for the client's next request.
    pub fn idle_expires(&self) -> Instant {
        self.deadline.min(self.idle_deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kala_core::Concurrency;

    fn concurrency_metadata(mode: Value) -> Map {
        let metadata = Map::from([("concurrency_mode".into(), mode)]);
        Map::from([("tx_metadata".into(), Value::Map(metadata))])
    }

    #[test]
    fn begin_metadata_selects_concurrency_policy() {
        let config = ServerConfig::default();
        for (name, expected, core, writer_at_begin, early_read) in [
            (
                None,
                ConcurrencyMode::Optimistic,
                Concurrency::Optimistic,
                false,
                true,
            ),
            (
                Some("optimistic"),
                ConcurrencyMode::Optimistic,
                Concurrency::Optimistic,
                false,
                true,
            ),
            (
                Some("weak"),
                ConcurrencyMode::Weak,
                Concurrency::Weak,
                false,
                false,
            ),
            (
                Some("pessimistic"),
                ConcurrencyMode::Pessimistic,
                Concurrency::Optimistic,
                true,
                false,
            ),
        ] {
            let extra =
                name.map_or_else(Map::new, |s| concurrency_metadata(Value::String(s.into())));
            let mode = Options::parse(&extra, "varrow", &config)
                .unwrap()
                .concurrency;
            assert_eq!(mode, expected);
            assert_eq!(mode.core_mode(), core);
            assert_eq!(mode.requires_writer_at_begin(), writer_at_begin);
            assert_eq!(mode.can_read_before_writer(), early_read);
        }
    }

    #[test]
    fn concurrency_metadata_rejects_unknown_modes_and_non_strings() {
        let config = ServerConfig::default();
        for value in [Value::String("serializable".into()), Value::Integer(1)] {
            let Err(failure) = Options::parse(&concurrency_metadata(value), "varrow", &config)
            else {
                panic!("invalid concurrency mode accepted");
            };
            assert_eq!(failure.code, INVALID);
            assert_eq!(
                failure.message,
                "concurrency_mode must be weak, optimistic or pessimistic"
            );
        }
    }

    #[test]
    fn begin_metadata_selects_summary_details() {
        let config = ServerConfig::default();
        assert!(
            !Options::parse(&Map::new(), "varrow", &config)
                .unwrap()
                .compact_summary
        );
        let full = Map::from([(
            "tx_metadata".into(),
            Value::Map(Map::from([(
                "summary_details".into(),
                Value::String("full".into()),
            )])),
        )]);
        assert!(
            !Options::parse(&full, "varrow", &config)
                .unwrap()
                .compact_summary
        );
        let compact = Map::from([(
            "tx_metadata".into(),
            Value::Map(Map::from([(
                "summary_details".into(),
                Value::String("compact".into()),
            )])),
        )]);
        assert!(
            Options::parse(&compact, "varrow", &config)
                .unwrap()
                .compact_summary
        );

        for invalid in [Value::String("minimal".into()), Value::Integer(1)] {
            let extra = Map::from([(
                "tx_metadata".into(),
                Value::Map(Map::from([("summary_details".into(), invalid)])),
            )]);
            let Err(failure) = Options::parse(&extra, "varrow", &config) else {
                panic!("invalid summary_details accepted");
            };
            assert_eq!(failure.code, INVALID);
            assert_eq!(failure.message, "summary_details must be full or compact");
        }
    }
}

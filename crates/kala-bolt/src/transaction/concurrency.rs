//! Bolt concurrency modes and how they open an explicit transaction.
use super::Snapshot;
use crate::{
    auth::Identity,
    error::{Failure, INVALID},
    packstream::Value,
    reads::Reads,
    registry::Registry,
    server::ServerConfig,
    write,
};
use kala_core::{Concurrency, World};
use std::{sync::Arc, time::Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ConcurrencyMode {
    Weak,
    #[default]
    Optimistic,
    Pessimistic,
}

impl From<Concurrency> for ConcurrencyMode {
    fn from(mode: Concurrency) -> Self {
        match mode {
            Concurrency::Weak => Self::Weak,
            Concurrency::Optimistic => Self::Optimistic,
        }
    }
}

impl ConcurrencyMode {
    pub(super) fn parse(value: &Value) -> Result<Self, Failure> {
        match value {
            Value::String(s) if s == "weak" => Ok(Self::Weak),
            Value::String(s) if s == "optimistic" => Ok(Self::Optimistic),
            Value::String(s) if s == "pessimistic" => Ok(Self::Pessimistic),
            _ => Err(Failure::new(
                INVALID,
                "concurrency_mode must be weak, optimistic or pessimistic",
            )),
        }
    }

    pub(crate) fn requires_writer_at_begin(self) -> bool {
        self == Self::Pessimistic
    }

    /// An auto-commit write can read a cached snapshot first if commit can
    /// validate those reads.
    pub(crate) fn can_read_before_writer(self) -> bool {
        self == Self::Optimistic
    }

    pub(crate) fn core_mode(self) -> Concurrency {
        match self {
            Self::Weak => Concurrency::Weak,
            Self::Optimistic | Self::Pessimistic => Concurrency::Optimistic,
        }
    }

    /// The session authorizes write access before starting a pessimistic snapshot.
    pub(crate) fn start_snapshot(
        self,
        registry: &Registry,
        config: &ServerConfig,
        db: &str,
        identity: &Identity,
        begun: Arc<World>,
        deadline: Instant,
    ) -> Result<Snapshot, Failure> {
        if !self.requires_writer_at_begin() {
            return Ok(Snapshot::Read {
                world: begun,
                pending: Reads::default(),
            });
        }

        let tx_limits = config.tx_limits();
        let account = format!("{}@{}", identity.principal, identity.host);
        let slot = registry.write_slot(tx_limits.max_write_transactions, &account)?;
        let remaining = || {
            tx_limits
                .busy_timeout
                .min(deadline.saturating_duration_since(Instant::now()))
        };
        let mut writer = registry.open_writer(db, remaining())?;
        writer.set_busy_timeout(remaining());
        let mut tx = writer
            .into_locked_transaction()
            .map_err(|e| write::store_error(e, true))?;
        if tx.snapshot_tx() < begun.latest_tx() {
            return Err(Failure::new(
                write::CONFLICT,
                "the world changed; run the transaction again",
            ));
        }
        tx.with(|t| {
            t.set_concurrency(self.core_mode());
            t.set_deadline(deadline);
            t.set_schema_additions_only(!identity.permits_admin(db));
        });
        Ok(Snapshot::Write {
            tx: Box::new(tx),
            _slot: slot,
            forms: Vec::new(),
            cypher_forms: Vec::new(),
        })
    }
}

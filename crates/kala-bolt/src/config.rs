//! Internal domain-grouped configuration views over [`crate::ServerConfig`].

use std::time::Duration;

/// PackStream framing and nesting limits for Bolt messages and query results.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MessageLimits {
    pub max_message_bytes: usize,
    pub max_depth: usize,
}

/// Write staging and transaction size bounds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WriteLimits {
    pub max_transaction_forms: usize,
    pub max_transaction_bytes: usize,
    pub max_write_primitives: usize,
    pub max_write_rows: usize,
}

/// Write-slot, busy-wait, and explicit-transaction lifetime limits.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TxLimits {
    pub max_write_transactions: usize,
    pub busy_timeout: Duration,
    pub tx_timeout: Duration,
    pub tx_idle_timeout: Duration,
}

/// Background checkpoint scheduling and rotation thresholds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CheckpointPolicy {
    pub log_size: u64,
    pub interval: Duration,
    pub delta_percent: u8,
    pub on_shutdown: bool,
}

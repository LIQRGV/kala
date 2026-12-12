// The crate docs are the README, so its examples run as doctests and
// can't drift from the API.
#![doc = include_str!("../README.md")]

pub mod doctor;
mod echo;
pub mod error;
pub mod id;
pub mod interval;
mod key;
pub mod log;
pub mod overlap;
pub mod schema;
mod store;
pub mod tick;
pub mod value;
mod value_table;
pub mod world;
pub mod write;

#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use doctor::Tamper;
pub use doctor::{DoctorOptions, Finding, IndexName, Report, Severity, doctor, doctor_log};
pub use echo::{Echo, must_escape};
pub use error::{
    Conflict, ConflictKey, Error, ErrorCategory, ErrorEntity, UnconvertibleValue,
    WorkInterruptReason,
};
pub use id::{AttrId, EdgeId, EntityId, IdError, NodeTypeId};
pub use interval::IntervalSet;
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use log::LogFault;
pub use log::{EntryId, MAX_ENTRY_BYTES};
pub use overlap::{
    Interval, MAX_COMMIT_WARNINGS, Overlap, Side, Warnings, find_overlaps, value_intervals,
};
pub use schema::{
    AttrDef, AttributeOptions, BUILTIN_NAME_PREFIX, Cardinality, Kind, MigrationOptions,
    MigrationReport, RESERVED_NAME_PREFIX, RETIRED_ATTRIBUTE, RefDirection, SYSTEM_NODE_TYPE,
    Schema, SchemaChange, WORLD_SETTING_KEYS,
};
pub use tick::{Precision, Tick};
pub use value::{MAX_INDEXED_STRING_BYTES, Value, ValueError, ValueType, fold_for_search};
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use world::BaseRegistry;
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use world::SnapshotPath;
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use world::WarningCachePath;
pub use world::{
    AttrStats, Change, CommitResult, Concurrency, Correction, CutCause, DeltaImage, DeltaSkip,
    Direction, EntryInfo, Finalized, FinalizedOp, HeldValues, IdMap, IndexDump, MAX_READ_KEYS,
    Mark, MeteredView, Op, OwnedCommit, OwnedTxn, QueryNeighborSnapshots, RecoveryReport,
    TickMoved, TickOccupant, TxId, Txn, View, WorkMeter, World, WriteResult,
};

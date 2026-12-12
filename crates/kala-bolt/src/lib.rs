//! Read-only Bolt access to Kala worlds.
#![forbid(unsafe_code)]
pub mod auth;
mod checkpoints;
mod chunk;
mod config;
mod error;
mod handshake;
mod language;
mod log;
mod message;
pub mod packstream;
mod query;
mod registry;
mod result_stream;
mod server;
mod session;
mod standby;
pub mod transport;
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use server::{Hook, OpenCounts};
pub use server::{Server, ServerConfig};
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub use standby::StandbyBench;

// The `system` database lives in kala-system; `crate::system` names it here.
use kala_system::system;

mod metadata;

mod transaction;
mod write;

use kala_query::reads;

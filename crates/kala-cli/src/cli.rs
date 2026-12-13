//! The command line's shape (clap derive). Only argument shapes live here;
//! what each command does is in `cmd/`.
//!
//! Security conditions (slice 5): no argfile expansion, no env-var arguments,
//! no `allow_hyphen_values` / `trailing_var_arg`; negative ticks go through
//! `--at` with `allow_negative_numbers`.

// The doc comments on the items below are the `--help` text clap prints, not
// rustdoc: `<database>` and `[IPv6]` are meant literally.
#![allow(rustdoc::broken_intra_doc_links, rustdoc::invalid_html_tags)]

use std::path::PathBuf;
use std::time::Duration;

use clap::{ArgGroup, Args, Parser, Subcommand};

/// Kala: a temporal graph database for story and game worlds.
#[derive(Debug, Parser)]
#[command(name = "kala", version, propagate_version = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

/// A canon (author-timeline position): `tx#N` or `N`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Canon(pub u64);

pub(crate) fn parse_canon(s: &str) -> Result<Canon, String> {
    let digits = s.strip_prefix("tx#").unwrap_or(s);
    digits
        .parse::<u64>()
        .map(Canon)
        .map_err(|_| "expected `tx#N` or `N` (N a non-negative integer)".to_string())
}

/// The longest `--busy-timeout`: a wait is always bounded.
pub const MAX_BUSY_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// A `--busy-timeout` value: a whole number with a unit, `500ms`, `5s` or
/// `2m`; a bare number is seconds (like `--idle-timeout`); `0` means don't
/// wait at all. At most [`MAX_BUSY_TIMEOUT`].
pub(crate) fn parse_busy_timeout(s: &str) -> Result<Duration, String> {
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    let duration = s[..digits]
        .parse::<u64>()
        .ok()
        .and_then(|n| match &s[digits..] {
            "ms" => Some(Duration::from_millis(n)),
            "" | "s" => Some(Duration::from_secs(n)),
            "m" => n.checked_mul(60).map(Duration::from_secs),
            _ => None,
        });
    duration.filter(|d| *d <= MAX_BUSY_TIMEOUT).ok_or_else(|| {
        "expected a duration such as `500ms`, `5s` or `2m` (a bare number is seconds; \
         `0` fails at once; at most 60m)"
            .to_string()
    })
}

/// The `--concurrency` values, default first.
pub const CONCURRENCY_MODES: [&str; 2] = ["optimistic", "weak"];

/// A value clap accepted for `--concurrency` (one of [`CONCURRENCY_MODES`]).
pub(crate) fn concurrency(mode: &str) -> kala_core::Concurrency {
    match mode {
        "weak" => kala_core::Concurrency::Weak,
        _ => kala_core::Concurrency::Optimistic,
    }
}

/// The tick and canon options shared by point-in-time reads.
#[derive(Debug, Args)]
pub struct ReadAt {
    /// Read at this story tick (default: the latest tick); same as `@T`.
    #[arg(long = "at", value_name = "T", value_parser = clap::value_parser!(i64), allow_negative_numbers = true)]
    pub at: Option<i64>,
    /// Read at this canon: `tx#N` or `N` (default: the latest).
    #[arg(long, value_name = "C", value_parser = parse_canon)]
    pub canon: Option<Canon>,
    /// Print one JSON document instead of text.
    #[arg(long)]
    pub json: bool,
}

/// A query's text (inline or from a file) and its parameters.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("source").required(true).args(["query", "file"])))]
pub struct QueryInput {
    /// Query language: `datalog` or `cypher` (the REPL remains Datalog-only).
    #[arg(
        long,
        default_value = crate::cmd::language::NAMES[0],
        value_parser = clap::builder::PossibleValuesParser::new(crate::cmd::language::NAMES)
    )]
    pub lang: String,
    /// The query text.
    pub query: Option<String>,
    /// Read the query text from this file (a regular file, UTF-8).
    #[arg(short = 'f', value_name = "FILE")]
    pub file: Option<PathBuf>,
    /// A query parameter, `name=value` (`name` with or without `?` or `$`).
    #[arg(long = "param", value_name = "NAME=VALUE", value_parser = parse_param)]
    pub params: Vec<(String, String)>,
}

/// `name=value`, split at the first `=`; the name may start with `?` or `$`.
fn parse_param(s: &str) -> Result<(String, String), String> {
    let (name, value) = s
        .split_once('=')
        .ok_or_else(|| "expected `name=value`".to_string())?;
    Ok((name.to_string(), value.to_string()))
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Archive journal transactions following a verified base or previous segment.
    Archive(ArchiveArgs),
    /// An entity's values at a tick (every attribute, or one).
    Asof(AsofArgs),
    /// Capture all discoverable worlds into a new private backup directory.
    Backup(DirectoryTransferArgs),
    /// Save derived indexes for a world.
    Checkpoint {
        /// The world file.
        world: PathBuf,
    },
    /// Manage persistent settings for an accounts-enabled server.
    #[command(subcommand)]
    Config(ConfigAction),
    /// Create an empty world, optionally declaring its genesis schema.
    Create(CreateArgs),
    /// Check the world's integrity (read-only).
    Doctor(DoctorArgs),
    /// Write a replayable world script.
    Dump(DumpArgs),
    /// An edge's triple and its properties at a tick.
    Edge(EdgeArgs),
    /// Print a Cypher or Datalog query's plan without running it.
    Explain(ExplainArgs),
    /// Export a JSON snapshot at a tick and canon.
    Export(ExportArgs),
    /// Entities whose attribute holds a value at a tick.
    Find(FindArgs),
    /// Every change point of an entity's attribute.
    History(HistoryArgs),
    /// Format version, latest tx and tick, counts, recovery report.
    Info(InfoArgs),
    /// Every entity of a node type at a tick.
    List(ListArgs),
    /// Build a world file from a YAML fixture.
    Load(LoadArgs),
    /// The log's transactions in order.
    Log(LogArgs),
    /// An entity's neighbors through a ref attribute at a tick.
    Neighbors(NeighborsArgs),
    /// Run a Cypher or Datalog query.
    Query(QueryArgs),
    /// Recover a world up to an inclusive transaction using an archived chain.
    Recover(RecoverArgs),
    /// Ask Datalog questions; with --write, also commit write forms.
    Repl(ReplArgs),
    /// Verify and replay a backup into a new server directory.
    Restore(DirectoryTransferArgs),
    /// Show schema definitions and settings at a canon.
    Schema(SchemaArgs),
    /// Serve Cypher and Datalog queries and writes over Bolt 5.
    Serve(Box<ServeArgs>),
    /// Commit Cypher or Datalog write transactions from a file or stdin (-).
    Transact(TransactArgs),
    /// Rebuild a copy of a server directory using the current log format.
    Upgrade(DirectoryTransferArgs),
    /// Manage the server directory's accounts and database privileges.
    User(UserArgs),
}

// `kala dump`.
#[derive(Debug, Args)]
pub struct DumpArgs {
    /// The world file, or server directory when `--all` is set.
    pub world: PathBuf,
    /// Write the script to this file (or directory with `--all`) instead of stdout.
    #[arg(short = 'o')]
    pub output: Option<PathBuf>,
    /// Dump every discoverable world in a server directory into `-o`.
    #[arg(long)]
    pub all: bool,
    /// Include the system accounts database when dumping with `--all`.
    #[arg(long)]
    pub force: bool,
}

/// Persistent settings subcommands for an accounts-enabled server directory.
#[derive(Debug, Subcommand)]
pub enum ConfigAction {
    /// List effective settings for a server directory.
    List {
        /// The server directory containing `system.kala`.
        dir: PathBuf,
    },
    /// Reset a setting to its default value.
    Reset {
        /// The server directory containing `system.kala`.
        dir: PathBuf,
        /// The setting key to reset.
        key: String,
    },
    /// Set a persistent setting value.
    Set {
        /// The server directory containing `system.kala`.
        dir: PathBuf,
        /// The setting key to update.
        key: String,
        /// The new setting value.
        value: String,
    },
}

#[derive(Debug, Args)]
pub struct DirectoryTransferArgs {
    /// The source server or backup directory.
    pub source: PathBuf,
    /// The new destination directory to create.
    #[arg(short = 'o', long, value_name = "NEW_DIRECTORY")]
    pub output: PathBuf,
}

#[derive(Debug, Args)]
pub struct ArchiveArgs {
    /// The source world file.
    pub world: PathBuf,
    /// Export committed transactions strictly after this base or previous segment.
    #[arg(long, requires = "output", required_unless_present = "directory")]
    pub after: Option<PathBuf>,
    /// Write the archived journal segment to this file.
    #[arg(short = 'o', long, requires = "after")]
    pub output: Option<PathBuf>,
    /// Maintain an automatically named base and segments in this directory.
    #[arg(long, conflicts_with_all = ["after", "output"])]
    pub directory: Option<PathBuf>,
    /// Keep archiving new commits until the process stops.
    #[arg(long, requires = "directory")]
    pub follow: bool,
}

#[derive(Debug, Args)]
pub struct RecoverArgs {
    /// The verified base world file.
    pub base: PathBuf,
    /// Archived journal segments to replay after the base, in order.
    pub segments: Vec<PathBuf>,
    /// Recover through this inclusive transaction ID.
    #[arg(long)]
    pub through: u64,
    /// Write the recovered world to this file.
    #[arg(short = 'o', long)]
    pub output: PathBuf,
}

// `kala create`.
#[derive(Debug, Args)]
pub struct CreateArgs {
    /// The new world file to create.
    pub world: PathBuf,
    /// Declare the genesis schema from this file.
    #[arg(long)]
    pub schema: Option<PathBuf>,
    /// Accepted like on the other write commands (`500ms`, `5s`, `2m`; a
    /// bare number is seconds). A new world is built in a private file and
    /// then placed, so there is no other writer to wait for.
    #[arg(long, value_name = "DURATION", value_parser = parse_busy_timeout)]
    pub busy_timeout: Option<Duration>,
}

// `kala export`.
#[derive(Debug, Args)]
pub struct ExportArgs {
    /// The world file.
    pub world: PathBuf,
    /// Export state at this story tick (default: the canon's latest tick).
    #[arg(long, allow_negative_numbers = true)]
    pub at: Option<i64>,
    /// Export state at this canon: `tx#N` or `N` (default: the latest).
    #[arg(long, value_parser = parse_canon)]
    pub canon: Option<Canon>,
    /// Write JSON to this file instead of stdout.
    #[arg(short = 'o')]
    pub output: Option<PathBuf>,
}

// `kala schema`.
#[derive(Debug, Args)]
pub struct SchemaArgs {
    /// The world file.
    pub world: PathBuf,
    /// Read the schema at this canon: `tx#N` or `N` (default: the latest).
    #[arg(long, value_name="C", value_parser=parse_canon)]
    pub canon: Option<Canon>,
    /// Print one JSON document instead of text.
    #[arg(long)]
    pub json: bool,
}

// `kala serve`.
#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Directory containing <database>.kala world files.
    pub dir: PathBuf,
    /// Repeatable: IP:port, bolt://HOST:port, bolt+s://HOST:port, or unix:///absolute/path (no DNS).
    #[arg(long, default_value = "127.0.0.1:7687")]
    pub listen: Vec<String>,
    /// PEM certificate chain for every bolt+s:// listener, leaf first.
    #[arg(long = "tls.cert", value_name = "FILE")]
    pub tls_cert: Option<PathBuf>,
    /// Unencrypted PEM private key for that certificate.
    #[arg(long = "tls.key", value_name = "FILE")]
    pub tls_key: Option<PathBuf>,
    /// Unix socket permissions in octal; other-write requires an explicit mode.
    #[arg(long = "unix.mode", default_value = "0600", value_parser = crate::cmd::serve::unix_mode)]
    pub unix_mode: u32,
    /// Public HOST:PORT used by routing drivers; defaults to the reached address.
    #[arg(long)]
    pub advertised_address: Option<String>,
    /// Authentication policy (accounts by default; none is loopback-only).
    #[arg(long, default_value = "accounts", value_parser = ["accounts", "none"])]
    pub auth: String,
    /// Allow passwords over plaintext on a non-loopback listener.
    #[arg(long)]
    pub insecure_allow_plaintext: bool,
    /// Default database when a client does not specify one.
    #[arg(long)]
    pub default_db: Option<String>,
    /// Mounted primary server directory for asynchronous standby replication.
    #[arg(long, requires = "read_only", requires = "default_db")]
    pub standby_from: Option<PathBuf>,
    /// Journal growth in bytes to trigger a checkpoint.
    #[arg(long)]
    pub checkpoint_log_size: Option<u64>,
    /// Maximum cumulative delta as a percentage of the full checkpoint.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
    pub checkpoint_delta_percent: Option<u8>,
    /// Checkpoint interval in seconds for dirty worlds.
    #[arg(long)]
    pub checkpoint_interval: Option<u64>,
    /// Flush dirty world indexes on shutdown.
    #[arg(long, action = clap::ArgAction::Set)]
    pub checkpoint_on_shutdown: Option<bool>,
    /// Maximum rows accepted by a single write statement.
    #[arg(long)]
    pub max_write_rows: Option<usize>,
    /// Maximum write primitives allowed per transaction.
    #[arg(long)]
    pub max_write_primitives: Option<usize>,
    /// Maximum Datalog or Cypher forms allowed per transaction.
    #[arg(long)]
    pub max_transaction_forms: Option<usize>,
    /// Maximum encoded statement bytes allowed per transaction.
    #[arg(long)]
    pub max_transaction_bytes: Option<usize>,
    /// Maximum simultaneous client connections.
    #[arg(long, default_value_t = 64)]
    pub max_connections: usize,
    /// Seconds allowed to receive a complete message.
    #[arg(long, default_value_t = 600)]
    pub idle_timeout: u64,
    /// Refuse every write (transactions may still read).
    #[arg(long)]
    pub read_only: bool,
    /// Let the server cut a world's damaged last transaction to a quarantine
    /// file by itself and go on writing, instead of refusing writes until an
    /// operator runs a write command with this flag. Entry IDs of a cut
    /// transaction are issued again. Never applies to `system`.
    #[arg(long)]
    pub acknowledge_recovery: bool,
    /// Maximum open explicit write transactions (default: 8).
    #[arg(long)]
    pub max_write_transactions: Option<usize>,
    /// Maximum transaction lifetime (default: 60s).
    #[arg(long, value_parser = parse_busy_timeout)]
    pub tx_timeout: Option<Duration>,
    /// Maximum time between transaction messages (default: 30s).
    #[arg(long, value_parser = parse_busy_timeout)]
    pub tx_idle_timeout: Option<Duration>,
    /// Maximum wait for a world writer or bookmark (default: 5s).
    #[arg(long, value_parser = parse_busy_timeout)]
    pub busy_timeout: Option<Duration>,
    /// Maximum user databases on the server when creating new ones (default: 1024).
    #[arg(long)]
    pub max_databases: Option<std::num::NonZeroUsize>,
}

// `kala user`.
#[derive(Debug, Args)]
pub struct UserArgs {
    #[command(subcommand)]
    pub command: UserCommand,
}

// `kala load`.
#[derive(Debug, Args)]
pub struct LoadArgs {
    /// The YAML fixture to load.
    pub fixture: PathBuf,
    /// The world file to create.
    pub world: PathBuf,
    /// Replace the world file if it exists.
    #[arg(long)]
    pub force: bool,
    /// How long to wait for the world's writer lock while another writer
    /// commits: `500ms`, `5s`, `2m` (a bare number is seconds); `0` fails
    /// at once. Default: 5s.
    #[arg(long, value_name = "DURATION", value_parser = parse_busy_timeout)]
    pub busy_timeout: Option<Duration>,
}

// `kala asof`.
#[derive(Debug, Args)]
pub struct AsofArgs {
    /// The world file.
    pub world: PathBuf,
    /// A handle (`edwin`), an ID (`CHARACTER#1`) or an edge (`edge#9`).
    pub entity: String,
    /// The attribute (default: every attribute holding a value).
    pub attr: Option<String>,
    /// The tick, as `@T`.
    #[arg(value_name = "@T")]
    pub tick: Option<String>,
    #[command(flatten)]
    pub read: ReadAt,
}

// `kala neighbors`.
#[derive(Debug, Args)]
pub struct NeighborsArgs {
    /// The world file.
    pub world: PathBuf,
    /// A handle (`edwin`), an ID (`CHARACTER#1`) or an edge (`edge#9`).
    pub entity: String,
    /// The attribute.
    pub attr: String,
    /// The tick, as `@T`.
    #[arg(value_name = "@T")]
    pub tick: Option<String>,
    /// List other members of TYPE with no active edge in the selected direction.
    #[arg(long, value_name = "TYPE")]
    pub non_neighbors: Option<String>,
    /// Follow incoming edges.
    #[arg(long = "in", conflicts_with_all = ["out", "both"])]
    pub incoming: bool,
    /// Follow outgoing edges.
    #[arg(long, conflicts_with = "both")]
    pub out: bool,
    /// Follow edges both ways.
    #[arg(long)]
    pub both: bool,
    #[command(flatten)]
    pub read: ReadAt,
}

// `kala history`.
#[derive(Debug, Args)]
pub struct HistoryArgs {
    /// The world file.
    pub world: PathBuf,
    /// A handle (`edwin`), an ID (`CHARACTER#1`) or an edge (`edge#9`).
    pub entity: String,
    /// The attribute.
    pub attr: String,
    /// Read at this canon: `tx#N` or `N` (default: the latest).
    #[arg(long, value_name = "C", value_parser = parse_canon)]
    pub canon: Option<Canon>,
    /// Print one JSON document instead of text.
    #[arg(long)]
    pub json: bool,
}

// `kala find`.
#[derive(Debug, Args)]
pub struct FindArgs {
    /// The world file.
    pub world: PathBuf,
    /// The attribute.
    pub attr: String,
    /// The value to look for.
    pub value: String,
    /// The tick, as `@T`.
    #[arg(value_name = "@T")]
    pub tick: Option<String>,
    /// Case-insensitive match.
    #[arg(short = 'i')]
    pub ignore_case: bool,
    #[command(flatten)]
    pub read: ReadAt,
}

// `kala list`.
#[derive(Debug, Args)]
pub struct ListArgs {
    /// The world file.
    pub world: PathBuf,
    /// The node type (`CHARACTER`).
    #[arg(value_name = "NODE_TYPE")]
    pub node_type: String,
    /// The tick, as `@T`.
    #[arg(value_name = "@T")]
    pub tick: Option<String>,
    #[command(flatten)]
    pub read: ReadAt,
}

// `kala edge`.
#[derive(Debug, Args)]
pub struct EdgeArgs {
    /// The world file.
    pub world: PathBuf,
    /// `edge#N`, or `SOURCE ATTR TARGET`, optionally followed by `@T`.
    #[arg(value_name = "EDGE", required = true, num_args = 1..=4)]
    pub edge: Vec<String>,
    #[command(flatten)]
    pub read: ReadAt,
}

// `kala doctor`.
#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// The world file.
    pub world: PathBuf,
    /// Check schema rules at this canon: `tx#N` or `N`.
    #[arg(long, value_name = "C", value_parser = parse_canon)]
    pub canon: Option<Canon>,
    /// Check only what changed since this canon: `tx#N` or `N`.
    #[arg(long, value_name = "C", value_parser = parse_canon)]
    pub since: Option<Canon>,
    /// Also run the story checks in this file (`[[:name [:find ...]] ...]`);
    /// each one returning rows is a hint.
    #[arg(long, value_name = "FILE")]
    pub checks: Option<PathBuf>,
    /// Print one JSON document instead of text.
    #[arg(long)]
    pub json: bool,
}

// `kala log`.
#[derive(Debug, Args)]
pub struct LogArgs {
    /// The world file.
    pub world: PathBuf,
    /// Start at this transaction: `tx#N` or `N`.
    #[arg(long, value_name = "C", value_parser = parse_canon)]
    pub from: Option<Canon>,
    /// Show at most N transactions.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64))]
    pub limit: Option<u64>,
    /// Print one JSON document instead of text.
    #[arg(long)]
    pub json: bool,
}

// `kala info`.
#[derive(Debug, Args)]
pub struct InfoArgs {
    /// The world file.
    pub world: PathBuf,
    /// Print one JSON document instead of text.
    #[arg(long)]
    pub json: bool,
}

// `kala query`.
#[derive(Debug, Args)]
pub struct QueryArgs {
    /// The world file.
    pub world: PathBuf,
    #[command(flatten)]
    pub query: QueryInput,
    /// Print one JSON document instead of text.
    #[arg(long)]
    pub json: bool,
}

// `kala transact`.
#[derive(Debug, Args)]
pub struct TransactArgs {
    /// A write parameter shared by the statements in this file.
    #[arg(long = "param", value_name = "NAME=VALUE", value_parser = parse_param, conflicts_with = "create")]
    pub params: Vec<(String, String)>,
    /// Language of the transaction file. A Cypher file has one transaction per statement.
    #[arg(long, default_value = "datalog", value_parser = crate::cmd::language::NAMES, conflicts_with = "create")]
    pub lang: String,
    /// Replay a dump into a new world, preserving its genesis.
    #[arg(long, conflicts_with_all = ["dry_run", "acknowledge_recovery"])]
    pub create: bool,
    /// The world file.
    pub world: PathBuf,
    /// The transaction file, or `-` to read from stdin.
    pub input: PathBuf,
    /// Preview the forms in order (each sees the ones before it)
    /// without changing the log.
    #[arg(long)]
    pub dry_run: bool,
    /// Print one JSON document instead of text.
    #[arg(long)]
    pub json: bool,
    /// Accept cutting a damaged last transaction (see `kala info`) to a
    /// quarantine file before writing.
    #[arg(long)]
    pub acknowledge_recovery: bool,
    /// The concurrency mode of forms that don't name one with a leading
    /// `[:concurrency …]`: `optimistic` refuses a form (exit 4) if another
    /// writer changed something it read; `weak` keeps only the store rules.
    #[arg(
        long,
        value_name = "MODE",
        default_value = CONCURRENCY_MODES[0],
        value_parser = clap::builder::PossibleValuesParser::new(CONCURRENCY_MODES),
        conflicts_with = "create"
    )]
    pub concurrency: String,
    /// How long to wait for the world's writer lock while another writer
    /// commits: `500ms`, `5s`, `2m` (a bare number is seconds); `0` fails
    /// at once. Default: 5s.
    #[arg(long, value_name = "DURATION", value_parser = parse_busy_timeout)]
    pub busy_timeout: Option<Duration>,
}

// `kala repl`.
#[derive(Debug, Args)]
pub struct ReplArgs {
    /// Enable writes; each commit takes the world's exclusive writer lock.
    #[arg(long, conflicts_with = "canon")]
    pub write: bool,
    /// The world file.
    pub world: PathBuf,
    /// Initial default story tick.
    #[arg(long, value_name = "T", allow_negative_numbers = true)]
    pub at: Option<i64>,
    /// Initial default canon: `tx#N` or `N`.
    #[arg(long, value_name = "C", value_parser = parse_canon)]
    pub canon: Option<Canon>,
    /// Opt in to private, bounded query history at this path.
    #[arg(long, value_name = "FILE")]
    pub history: Option<PathBuf>,
    /// With --write: accept cutting a damaged last transaction (see
    /// `kala info`) to a quarantine file.
    #[arg(long, requires = "write")]
    pub acknowledge_recovery: bool,
    /// With --write: the session's starting `.concurrency` mode.
    #[arg(
        long,
        value_name = "MODE",
        requires = "write",
        value_parser = clap::builder::PossibleValuesParser::new(CONCURRENCY_MODES)
    )]
    pub concurrency: Option<String>,
    /// How long to wait for the world's writer lock while another writer
    /// commits: `500ms`, `5s`, `2m` (a bare number is seconds); `0` fails
    /// at once. Default: 5s.
    #[arg(long, value_name = "DURATION", value_parser = parse_busy_timeout, requires = "write")]
    pub busy_timeout: Option<Duration>,
}

// `kala explain`.
#[derive(Debug, Args)]
pub struct ExplainArgs {
    /// The world file.
    pub world: PathBuf,
    #[command(flatten)]
    pub query: QueryInput,
}

/// Authentication input is never taken from argv.
#[derive(Debug, Args)]
pub struct UserCredentials {
    /// Read exactly one password line from stdin.
    #[arg(long, conflicts_with = "trust")]
    pub password_stdin: bool,
    /// Trust a loopback-only account without a password.
    #[arg(long)]
    pub trust: bool,
}

/// Recovery handling for the `kala user` write subcommands.
#[derive(Debug, Args)]
pub struct UserWrite {
    /// Accept cutting a damaged last transaction of system.kala (see
    /// `kala info`) to a quarantine file, then apply the change.
    #[arg(long)]
    pub acknowledge_recovery: bool,
    /// How long to wait for system.kala's writer lock while another writer
    /// commits: `500ms`, `5s`, `2m` (a bare number is seconds); `0` fails
    /// at once. Default: 5s.
    #[arg(long, value_name = "DURATION", value_parser = parse_busy_timeout)]
    pub busy_timeout: Option<Duration>,
}

/// Local administrative operations, serialized by the system world's writer lock.
#[derive(Debug, Subcommand)]
pub enum UserCommand {
    /// Create an account (a TTY prompts without echo if no plugin flag is given).
    Add {
        /// The server directory containing `system.kala`.
        dir: PathBuf,
        /// The account identifier (`name@host`).
        account: String,
        #[command(flatten)]
        credentials: UserCredentials,
        #[command(flatten)]
        write: UserWrite,
    },
    /// Drop an account while preserving its audit history.
    Drop {
        /// The server directory containing `system.kala`.
        dir: PathBuf,
        /// The account identifier (`name@host`).
        account: String,
        #[command(flatten)]
        write: UserWrite,
    },
    /// Grant read, write, backup, admin or create on a database (or * / <prefix>*).
    Grant {
        /// The server directory containing `system.kala`.
        dir: PathBuf,
        /// The account identifier (`name@host`).
        account: String,
        /// Privilege to grant (`read`, `write`, `backup`, `admin`, or `create`).
        privilege: String,
        /// Target database name, `*`, or `<prefix>*` (for `create`).
        database: String,
        #[command(flatten)]
        write: UserWrite,
    },
    /// List accounts, plugins and grants (never password hashes).
    List {
        /// The server directory containing `system.kala`.
        dir: PathBuf,
    },
    /// Revoke a grant; the last admin:* account is protected.
    Revoke {
        /// The server directory containing `system.kala`.
        dir: PathBuf,
        /// The account identifier (`name@host`).
        account: String,
        /// Privilege to revoke (`read`, `write`, `backup`, `admin`, or `create`).
        privilege: String,
        /// Target database name, `*`, or `<prefix>*` (for `create`).
        database: String,
        #[command(flatten)]
        write: UserWrite,
    },
    /// Change an account's authentication plugin or password.
    Set {
        /// The server directory containing `system.kala`.
        dir: PathBuf,
        /// The account identifier (`name@host`).
        account: String,
        #[command(flatten)]
        credentials: UserCredentials,
        #[command(flatten)]
        write: UserWrite,
    },
}

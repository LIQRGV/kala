//! One connection's Bolt state. Authentication failures are terminal.
use crate::log::logln;
use crate::transport::Peer;
use crate::{
    auth::{AuthToken, Authenticator, Credentials, Identity},
    chunk,
    error::{Failure, INVALID},
    handshake,
    message::{Map, Message, success},
    packstream::{self, Value},
    query,
    registry::Registry,
    result_stream::{PendingResult, RunResult},
    server::ServerConfig,
    transport::Transport,
};
use crate::{
    transaction::{Options, Snapshot, Transaction},
    write,
};
use kala_lang::write::StagedWrite;
use std::io;
use std::ops::ControlFlow;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

enum SessionPhase {
    Connected,
    Authentication,
    Ready(AuthContext),
    Streaming {
        auth: AuthContext,
        pending_result: PendingResult,
    },
    TxReady {
        auth: AuthContext,
        tx: Transaction,
    },
    TxStreaming {
        auth: AuthContext,
        tx: Transaction,
        pending_result: PendingResult,
    },
    Failed(AuthContext),
}

struct AuthContext {
    identity: Identity,
    /// The accounts file as it was when `identity`'s grants were read.
    grants_seen: Option<crate::registry::Stamp>,
}

impl SessionPhase {
    fn auth(&self) -> Option<&AuthContext> {
        match self {
            Self::Connected | Self::Authentication => None,
            Self::Ready(auth)
            | Self::Streaming { auth, .. }
            | Self::TxReady { auth, .. }
            | Self::TxStreaming { auth, .. }
            | Self::Failed(auth) => Some(auth),
        }
    }

    fn auth_mut(&mut self) -> Option<&mut AuthContext> {
        match self {
            Self::Connected | Self::Authentication => None,
            Self::Ready(auth)
            | Self::Streaming { auth, .. }
            | Self::TxReady { auth, .. }
            | Self::TxStreaming { auth, .. }
            | Self::Failed(auth) => Some(auth),
        }
    }

    fn tx(&self) -> Option<&Transaction> {
        match self {
            Self::TxReady { tx, .. } | Self::TxStreaming { tx, .. } => Some(tx),
            _ => None,
        }
    }

    fn tx_mut(&mut self) -> Option<&mut Transaction> {
        match self {
            Self::TxReady { tx, .. } | Self::TxStreaming { tx, .. } => Some(tx),
            _ => None,
        }
    }

    fn auth_and_tx_mut(&mut self) -> Result<(&AuthContext, Option<&mut Transaction>), Failure> {
        match self {
            Self::Ready(auth) => Ok((auth, None)),
            Self::TxReady { auth, tx } => Ok((auth, Some(tx))),
            _ => Err(Failure::invalid()),
        }
    }

    fn stream_parts_mut(
        &mut self,
    ) -> Result<(&mut PendingResult, Option<&mut Transaction>), Failure> {
        match self {
            Self::Streaming { pending_result, .. } => Ok((pending_result, None)),
            Self::TxStreaming {
                tx, pending_result, ..
            } => Ok((pending_result, Some(tx))),
            _ => Err(Failure::invalid()),
        }
    }

    fn take_auth(phase: Self) -> Option<AuthContext> {
        match phase {
            Self::Connected | Self::Authentication => None,
            Self::Ready(auth)
            | Self::Streaming { auth, .. }
            | Self::TxReady { auth, .. }
            | Self::TxStreaming { auth, .. }
            | Self::Failed(auth) => Some(auth),
        }
    }

    fn reset(&mut self) {
        let old = std::mem::replace(self, Self::Connected);
        if let Some(auth) = Self::take_auth(old) {
            *self = Self::Ready(auth);
        }
    }

    fn expire_tx(&mut self) {
        if matches!(self, Self::TxReady { .. } | Self::TxStreaming { .. }) {
            self.reset();
        }
    }

    fn enter_failed(&mut self) -> bool {
        let old = std::mem::replace(self, Self::Connected);
        if let Some(auth) = Self::take_auth(old) {
            *self = Self::Failed(auth);
            true
        } else {
            false
        }
    }

    fn enter_tx(&mut self, tx: Transaction) -> Result<(), Failure> {
        let old = std::mem::replace(self, Self::Connected);
        match old {
            Self::Ready(auth) => {
                *self = Self::TxReady { auth, tx };
                Ok(())
            }
            other => {
                *self = other;
                Err(Failure::invalid())
            }
        }
    }

    fn take_tx_to_ready(&mut self) -> Result<Transaction, Failure> {
        let old = std::mem::replace(self, Self::Connected);
        match old {
            Self::TxReady { auth, tx } => {
                *self = Self::Ready(auth);
                Ok(tx)
            }
            other => {
                *self = other;
                Err(Failure::invalid())
            }
        }
    }

    fn enter_stream(&mut self, pending_result: PendingResult) -> Result<(), Failure> {
        let old = std::mem::replace(self, Self::Connected);
        match old {
            Self::Ready(auth) => {
                *self = Self::Streaming {
                    auth,
                    pending_result,
                };
                Ok(())
            }
            Self::TxReady { auth, tx } => {
                *self = Self::TxStreaming {
                    auth,
                    tx,
                    pending_result,
                };
                Ok(())
            }
            other => {
                *self = other;
                Err(Failure::invalid())
            }
        }
    }

    fn finish_stream(&mut self) -> Result<PendingResult, Failure> {
        let old = std::mem::replace(self, Self::Connected);
        match old {
            Self::Streaming {
                auth,
                pending_result,
            } => {
                *self = Self::Ready(auth);
                Ok(pending_result)
            }
            Self::TxStreaming {
                auth,
                tx,
                pending_result,
            } => {
                *self = Self::TxReady { auth, tx };
                Ok(pending_result)
            }
            other => {
                *self = other;
                Err(Failure::invalid())
            }
        }
    }
}

// Once any bytes might have been written, a transport error is terminal:
// appending FAILURE could otherwise corrupt a partially transmitted chunk.
enum RequestError {
    Client(Failure),
    Transport(io::Error),
}
impl From<Failure> for RequestError {
    fn from(failure: Failure) -> Self {
        Self::Client(failure)
    }
}
struct Session<'a> {
    phase: SessionPhase,
    minor: u8,
    registry: &'a Registry,
    auth: &'a dyn Authenticator,
    config: &'a ServerConfig,
    id: u64,
    peer: Peer,
    /// The connection arrived over TLS (for the auth log only).
    tls: bool,
    advertised_address: String,
    /// The open transaction expired while the next request was awaited.
    expired: bool,
}
/// What every connection of one server shares.
pub(crate) struct Shared<'a> {
    pub registry: &'a Registry,
    pub auth: &'a dyn Authenticator,
    pub config: &'a ServerConfig,
    /// Set at shutdown; cancels running queries.
    pub stop: &'a AtomicBool,
}
/// Where a connection comes from, as the accepted (unwrapped) connection
/// reported it.
pub(crate) struct Origin {
    /// The peer identity used for account matching.
    pub peer: Peer,
    /// The reached endpoint, advertised when no address is configured.
    pub reached: crate::transport::ListenAddr,
    /// Whether the listener that accepted it wraps connections in TLS.
    pub tls: bool,
}
pub(crate) fn serve(
    stream: &mut dyn Transport,
    origin: Origin,
    id: u64,
    shared: &Shared<'_>,
) -> io::Result<()> {
    let config = shared.config;
    let Origin { peer, reached, tls } = origin;
    let Some(minor) = handshake::negotiate(stream, config.handshake_timeout, config.write_timeout)?
    else {
        return Ok(());
    };
    logln!("event=bolt_negotiated connection_id={id} version=5.{minor}");
    let mut session = Session {
        phase: SessionPhase::Connected,
        minor,
        registry: shared.registry,
        auth: shared.auth,
        config,
        id,
        peer,
        tls,
        advertised_address: config
            .advertised_address
            .clone()
            .unwrap_or_else(|| reached.to_string()),
        expired: false,
    };
    loop {
        let Some(message) = session.receive(stream)? else {
            return Ok(());
        };
        let deadline = Instant::now() + config.write_timeout;
        if matches!(message, Ok(Message::Goodbye)) {
            return Ok(());
        }
        // The transaction is already gone (rolled back, its slot free). RESET
        // must succeed whatever happened before, and GOODBYE (above) closes;
        // any other request is told why it cannot run.
        let message =
            if std::mem::take(&mut session.expired) && !matches!(message, Ok(Message::Reset)) {
                Err(write::timeout())
            } else {
                message
            };
        if matches!(session.phase, SessionPhase::Failed(_))
            && !matches!(message, Ok(Message::Reset))
        {
            session.send(stream, &Value::Structure(0x7e, vec![]), deadline)?;
            continue;
        }
        let result = match message {
            Ok(msg) => session.handle(stream, msg, shared.stop),
            Err(e) => Err(RequestError::Client(e)),
        };
        if let Err(error) = result
            && session.fail(stream, error)?.is_break()
        {
            return Ok(());
        }
        // The idle clock runs only while the server waits for the client:
        // it starts when the response has been sent, never while a request
        // is being worked on.
        if let Some(tx) = session.phase.tx_mut() {
            tx.idle_deadline = Instant::now() + config.tx_limits().tx_idle_timeout;
        }
    }
}
impl Session<'_> {
    /// Reads and parses the next request. `None` ends the connection: the
    /// message was over the size limit or not PackStream, and the client
    /// has been told so (if it is still listening).
    fn receive(
        &mut self,
        stream: &mut dyn Transport,
    ) -> io::Result<Option<Result<Message, Failure>>> {
        let config = self.config;
        let expires = self.phase.tx().map(Transaction::idle_expires);
        let mut expired = false;
        let bytes = match chunk::read_message_expiring(
            stream,
            config.max_message_bytes,
            config.idle_timeout,
            expires,
            || {
                self.phase.expire_tx();
                expired = true;
            },
        ) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                let _ = self.send(
                    stream,
                    &Failure::new(INVALID, "message size limit exceeded").value(),
                    Instant::now() + config.write_timeout,
                );
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        self.expired = expired;
        let value = packstream::decode_request(
            &bytes,
            config.max_message_bytes,
            config.max_depth,
            write::MAX_STAGED_BYTES,
        );
        // Input may carry credentials. Drop the original bytes before dispatch,
        // never format them or the decoded request, even on malformed input.
        drop(bytes);
        let value = match value {
            Ok(v) => v,
            Err(e) if e.parameter_limit() => {
                let code = if e.parameter_budget() {
                    INVALID
                } else {
                    crate::error::TYPE
                };
                return Ok(Some(Err(Failure::new(code, e.0))));
            }
            Err(_) => {
                let _ = self.send(
                    stream,
                    &Failure::new(INVALID, "malformed PackStream message").value(),
                    Instant::now() + config.write_timeout,
                );
                return Ok(None);
            }
        };
        Ok(Some(Message::parse(value)))
    }
    /// Reports a failed request. Breaks (the connection ends) if the client
    /// never authenticated; otherwise the session ignores requests until
    /// RESET.
    fn fail(
        &mut self,
        stream: &mut dyn Transport,
        error: RequestError,
    ) -> io::Result<ControlFlow<()>> {
        let failure = match error {
            RequestError::Transport(error) => return Err(error),
            RequestError::Client(failure) => failure,
        };
        logln!(
            "event=bolt_request_failed connection_id={} code={}",
            self.id,
            failure.code
        );
        self.send(
            stream,
            &failure.value(),
            Instant::now() + self.config.write_timeout,
        )?;
        if self.phase.enter_failed() {
            Ok(ControlFlow::Continue(()))
        } else {
            Ok(ControlFlow::Break(()))
        }
    }
    fn send(&self, stream: &mut dyn Transport, value: &Value, deadline: Instant) -> io::Result<()> {
        let deadline = self
            .phase
            .tx()
            .map_or(deadline, |tx| tx.deadline.min(deadline));
        let bytes = packstream::encode_with_limits(
            value,
            self.config.max_message_bytes,
            self.config.max_depth,
        )
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "response size limit exceeded"))?;
        chunk::write_message(stream, &bytes, deadline)
    }
    fn authenticate(&mut self, mut map: Map) -> Result<AuthContext, Failure> {
        fn field(map: &mut Map, name: &str) -> Result<String, Failure> {
            match map.remove(name) {
                None => Ok(String::new()),
                Some(Value::String(s)) => Ok(s),
                _ => Err(Failure::invalid()),
            }
        }
        // The official Python driver's auth=None is an empty auth map.
        // Only absence of every auth field means none; incomplete basic
        // tokens must not accidentally select the local root/trust account.
        let scheme = if !["scheme", "principal", "credentials"]
            .iter()
            .any(|key| map.contains_key(*key))
        {
            "none".into()
        } else {
            field(&mut map, "scheme")?
        };
        let token = AuthToken {
            scheme,
            principal: field(&mut map, "principal")?,
            credentials: Credentials::new(field(&mut map, "credentials")?),
        };
        // Before the accounts are read: a change that lands in between is
        // then noticed (a newer stamp), never missed.
        let grants_seen = self.registry.accounts_stamp().and_then(Result::ok);
        let identity = self
            .auth
            .authenticate_peer(&token, self.peer)
            .map_err(|_| {
                Failure::new(
                    "Neo.ClientError.Security.Unauthorized",
                    "authentication failed",
                )
            })?;
        // A Unix peer has no IP; `-` rather than a host name that could be
        // mistaken for a loopback TCP client.
        let (client_ip, transport) = match self.peer {
            Peer::Ip(ip) if self.tls => (ip.to_string(), "tls"),
            Peer::Ip(ip) => (ip.to_string(), "tcp"),
            Peer::Local => ("-".to_owned(), "unix"),
        };
        logln!(
            "event=bolt_authenticated connection_id={} user={:?} client_ip={client_ip} peer={transport}",
            self.id,
            crate::error::escape(&identity.principal),
        );
        Ok(AuthContext {
            identity,
            grants_seen,
        })
    }
    /// Runs one request and sends its response. Each message is accepted
    /// only in the states the guards name; anything else is invalid.
    fn handle(
        &mut self,
        stream: &mut dyn Transport,
        msg: Message,
        stop: &AtomicBool,
    ) -> Result<(), RequestError> {
        let response = match msg {
            Message::Hello(extra) if matches!(self.phase, SessionPhase::Connected) => {
                self.hello(extra)?
            }
            Message::Logon(extra)
                if self.minor >= 1 && matches!(self.phase, SessionPhase::Authentication) =>
            {
                self.logon(extra)?
            }
            Message::Logoff if self.minor >= 1 && matches!(self.phase, SessionPhase::Ready(_)) => {
                self.logoff()
            }
            Message::Reset if self.phase.auth().is_some() => self.reset(),
            Message::Route { db, impersonate } if matches!(self.phase, SessionPhase::Ready(_)) => {
                self.route(db.as_deref(), impersonate)?
            }
            Message::Telemetry
                if self.minor >= 4 && matches!(self.phase, SessionPhase::Ready(_)) =>
            {
                success([])
            }
            Message::Begin(extra) if matches!(self.phase, SessionPhase::Ready(_)) => {
                self.begin(&extra)?
            }
            Message::Commit if matches!(self.phase, SessionPhase::TxReady { .. }) => {
                self.end(true)?
            }
            Message::Rollback if matches!(self.phase, SessionPhase::TxReady { .. }) => {
                self.end(false)?
            }
            Message::Run {
                text,
                params,
                extra,
            } if matches!(
                self.phase,
                SessionPhase::Ready(_) | SessionPhase::TxReady { .. }
            ) =>
            {
                self.run(&text, &params, &extra, stop)?
            }
            Message::Pull { n, qid, discard }
                if matches!(
                    self.phase,
                    SessionPhase::Streaming { .. } | SessionPhase::TxStreaming { .. }
                ) =>
            {
                self.pull(stream, n, qid, discard)?
            }
            _ => return Err(Failure::invalid().into()),
        };
        self.send(
            stream,
            &response,
            Instant::now() + self.config.write_timeout,
        )
        .map_err(RequestError::Transport)
    }
    /// HELLO: Bolt 5.0 authenticates here; from 5.1 on LOGON does.
    fn hello(&mut self, extra: Map) -> Result<Value, Failure> {
        if self.minor == 0 {
            let auth = self.authenticate(extra)?;
            self.phase = SessionPhase::Ready(auth);
        } else {
            self.phase = SessionPhase::Authentication;
        }
        // Drivers require an agent starting with `Neo4j/` and may
        // read its version for feature checks, so it names the Bolt-5
        // compatibility level, not Kala's own version (which is
        // `kala_version`; drivers ignore unknown keys).
        let mut hints = Map::new();
        // Lets pooled drivers retire connections before the idle
        // timeout closes them. Drivers also use it as a read timeout
        // while waiting for a response, so it is only sent for a
        // whole number of seconds (0 means "none" to some drivers).
        let secs = self.config.idle_timeout.as_secs();
        if secs >= 1 {
            hints.insert(
                "connection.recv_timeout_seconds".into(),
                Value::Integer(i64::try_from(secs).unwrap_or(i64::MAX)),
            );
        }
        Ok(success([
            ("server", Value::String("Neo4j/5.0.0".into())),
            (
                "kala_version",
                Value::String(env!("CARGO_PKG_VERSION").into()),
            ),
            ("connection_id", Value::String(format!("kala-{}", self.id))),
            ("hints", Value::Map(hints)),
        ]))
    }
    /// LOGON (Bolt 5.1+).
    fn logon(&mut self, extra: Map) -> Result<Value, Failure> {
        let auth = self.authenticate(extra)?;
        self.phase = SessionPhase::Ready(auth);
        Ok(success([]))
    }
    /// LOGOFF (Bolt 5.1+): back to waiting for a LOGON.
    fn logoff(&mut self) -> Value {
        self.phase = SessionPhase::Authentication;
        success([])
    }
    /// RESET: drops any unsent result and clears a failure.
    fn reset(&mut self) -> Value {
        self.phase.reset();
        success([])
    }
    /// Shared authorization and existence checks; ROUTE reveals no more than
    /// RUN (its one exception, `system`, is explained in `route`).
    fn database(&self, requested: Option<&str>) -> Result<String, Failure> {
        let name = self.registry.name(requested)?;
        if !self
            .phase
            .auth()
            .is_some_and(|auth| auth.identity.permits_read(name))
        {
            return Err(Failure::new(
                crate::error::FORBIDDEN,
                format!("access to database {name:?} is forbidden"),
            ));
        }
        self.registry.require(name)?;
        Ok(name.to_owned())
    }
    fn route(&mut self, requested: Option<&str>, impersonate: bool) -> Result<Value, Failure> {
        if impersonate {
            return Err(Failure::impersonation());
        }
        if self.peer == Peer::Local && self.config.advertised_address.is_none() {
            return Err(Failure::new(
                INVALID,
                "routing over a Unix socket needs --advertised-address",
            ));
        }
        // Tools list databases on `system` through a routing URI, and RUN
        // lets any identity do that there, so the table for `system` is not
        // gated on reading it. It holds only the advertised address, which
        // the caller already gets for its own databases; `system` is a
        // reserved name, so nothing is learned from its existence; and RUN
        // still checks read access. Every other name answers exactly as RUN.
        let db = match self.registry.name(requested)? {
            "system" => "system".to_owned(),
            name => {
                let name = name.to_owned();
                self.refresh_grants()?;
                if !self.phase.auth().is_some_and(|auth| {
                    auth.identity.permits_read(&name) || auth.identity.permits_write(&name)
                }) {
                    return Err(Failure::new(
                        crate::error::FORBIDDEN,
                        format!("access to database {name:?} is forbidden"),
                    ));
                }
                self.registry.require(&name)?;
                name
            }
        };
        let servers = ["WRITE", "READ", "ROUTE"]
            .into_iter()
            .map(|role| {
                Value::Map(
                    [
                        ("role".into(), Value::String(role.into())),
                        (
                            "addresses".into(),
                            Value::List(vec![Value::String(self.advertised_address.clone())]),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                )
            })
            .collect();
        logln!("event=bolt_route connection_id={} db={db}", self.id);
        Ok(success([(
            "rt",
            Value::Map(
                [
                    ("ttl".into(), Value::Integer(300)),
                    ("db".into(), Value::String(db)),
                    ("servers".into(), Value::List(servers)),
                ]
                .into_iter()
                .collect(),
            ),
        )]))
    }
    /// Re-reads this connection's grants if any account changed since they
    /// were read, so a privilege revoked (or an account dropped) with
    /// `kala user` stops a pooled connection's next transaction or write
    /// instead of lasting until its next login. Called at BEGIN and before
    /// an auto-commit write, not for reads: it costs one look at the
    /// accounts file, and a reload of the accounts only when it changed.
    fn refresh_grants(&mut self) -> Result<(), Failure> {
        let Some(stamp) = self.registry.accounts_stamp() else {
            return Ok(());
        };
        let stamp = stamp?;
        let auth = self.phase.auth_mut().ok_or_else(Failure::invalid)?;
        if auth.grants_seen.as_ref() == Some(&stamp) {
            return Ok(());
        }
        let current = self.auth.refresh(&auth.identity).map_err(|_| {
            Failure::new(
                crate::error::FORBIDDEN,
                "this connection's privileges could not be verified",
            )
        })?;
        auth.grants_seen = Some(stamp);
        match current {
            Some(current) => {
                auth.identity = current;
                Ok(())
            }
            None => {
                // Fail closed for everything that follows on this connection.
                auth.identity.grants.clear();
                Err(Failure::new(
                    crate::error::FORBIDDEN,
                    "this connection's account no longer exists",
                ))
            }
        }
    }
    fn write_allowed(&self, db: &str, read_mode: bool) -> Result<(), Failure> {
        let refused = if self.config.read_only {
            Some((
                crate::error::FORBIDDEN,
                "this server is read-only",
                "read_only",
            ))
        } else if db == "system" {
            Some((
                crate::error::FORBIDDEN,
                "the system database is written only with kala user",
                "system",
            ))
        } else if read_mode {
            Some((
                write::ACCESS,
                "a read transaction cannot write",
                "read_only",
            ))
        } else if !self
            .phase
            .auth()
            .is_some_and(|auth| auth.identity.permits_write(db))
        {
            Some((
                crate::error::FORBIDDEN,
                "write privilege is required",
                "privilege",
            ))
        } else {
            None
        };
        if let Some((code, message, reason)) = refused {
            self.log_refused(db, reason);
            Err(Failure::new(code, message))
        } else {
            self.registry.require(db)
        }
    }
    fn log_refused(&self, db: &str, reason: &str) {
        logln!(
            "event=bolt_write_refused connection_id={} db={:?} user={:?} reason={reason}",
            self.id,
            crate::error::escape(db),
            self.phase
                .auth()
                .map(|auth| crate::error::escape(&auth.identity.principal))
        );
    }
    fn requested<'a>(&self, extra: &'a Map) -> Result<Option<&'a str>, Failure> {
        if crate::message::impersonated(extra)? {
            return Err(Failure::impersonation());
        }
        match extra.get("db") {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            _ => Err(Failure::invalid()),
        }
    }
    /// By default BEGIN pins the shared read snapshot (after any
    /// bookmark wait) and nothing else. Whether the transaction may write
    /// is decided when a write form arrives (`write_allowed`), and the
    /// writable handle and its slot are taken then (`Transaction::writer`):
    /// drivers begin in write mode by default, also for reads, on `system`
    /// and against a read-only server. Pessimistic BEGIN takes the writer lock eagerly.
    fn begin(&mut self, extra: &Map) -> Result<Value, Failure> {
        let name = self.registry.name(self.requested(extra)?)?.to_owned();
        let options = Options::parse(extra, &name, self.config)?;
        self.refresh_grants()?;
        let identity = &self.phase.auth().ok_or_else(Failure::invalid)?.identity;
        if !identity.permits_read(&name) && !identity.permits_write(&name) {
            return Err(Failure::new(
                crate::error::FORBIDDEN,
                "read or write privilege is required",
            ));
        }
        let writer_at_begin = options.concurrency.requires_writer_at_begin();
        if writer_at_begin {
            self.write_allowed(&name, options.read_only)?;
        }
        self.registry.require(&name)?;
        let tx_limits = self.config.tx_limits();
        let now = Instant::now();
        let begun = self.registry.at_least(
            &name,
            options.bookmark,
            tx_limits.busy_timeout.min(options.timeout),
        )?;
        let deadline = now + options.timeout;
        let identity = &self.phase.auth().ok_or_else(Failure::invalid)?.identity;
        let snapshot = options.concurrency.start_snapshot(
            self.registry,
            self.config,
            &name,
            identity,
            begun,
            deadline,
        )?;
        let tx = Transaction {
            snapshot,
            db: name,
            read_only: options.read_only,
            concurrency: options.concurrency,
            compact_summary: options.compact_summary,
            bytes: 0,
            queried: false,
            summary_reads: false,
            mode_set: writer_at_begin,
            server_statement: false,
            deadline,
            idle_deadline: Instant::now() + tx_limits.tx_idle_timeout,
        };
        if Instant::now() >= tx.deadline {
            return Err(write::timeout());
        }
        self.phase.enter_tx(tx)?;
        Ok(success([]))
    }
    fn end(&mut self, commit: bool) -> Result<Value, Failure> {
        let transaction = self.phase.take_tx_to_ready()?;
        if !commit {
            return Ok(success([]));
        }
        let db = transaction.db;
        let read = self
            .phase
            .auth()
            .is_some_and(|auth| auth.identity.permits_read(&db));
        let deadline = transaction.deadline;
        match transaction.snapshot {
            Snapshot::Write {
                mut tx,
                forms,
                cypher_forms,
                ..
            } => {
                if forms.is_empty() {
                    let txid = tx.snapshot_tx().0;
                    return Ok(success([
                        ("db", Value::String(db.clone())),
                        ("type", Value::String("r".into())),
                        ("bookmark", Value::String(format!("kala:{db}:{txid}"))),
                    ]));
                }
                tx.with(|t| t.set_deadline(deadline));
                let (world, result) =
                    if transaction.concurrency == crate::transaction::ConcurrencyMode::Optimistic {
                        self.registry.group_commit(&db, *tx, deadline, read)?
                    } else {
                        tx.commit()
                    };
                let result = result.map_err(|e| {
                    self.log_refused(&db, "conflict");
                    write::commit_error(&world, e, &forms, read)
                })?;
                write::log_commit(
                    self.id,
                    self.phase
                        .auth()
                        .map(|auth| auth.identity.principal.as_str()),
                    &db,
                    &result,
                    forms.len(),
                );
                let mut summary = write::Summary::new(self.config.max_message_bytes)
                    .with_compact(transaction.compact_summary);
                let completed: Vec<_> = forms
                    .into_iter()
                    .map(|form| {
                        let report = form.clone().complete(&result);
                        StagedWrite {
                            ops: report.ops,
                            ..form
                        }
                    })
                    .collect();
                summary.add(&world, &result, &completed, read);
                self.registry.committed(&db, world);
                for index in cypher_forms {
                    summary.operations(index + 1, &completed[index].ops);
                }
                Ok(Value::Structure(
                    0x70,
                    vec![Value::Map(summary.metadata(
                        &db,
                        transaction.summary_reads,
                        self.config.max_message_bytes,
                        self.config.max_depth,
                    ))],
                ))
            }
            Snapshot::Read { world, .. } => Ok(success([
                ("db", Value::String(db.clone())),
                ("type", Value::String("r".into())),
                (
                    "bookmark",
                    Value::String(format!("kala:{db}:{}", world.latest_tx().0)),
                ),
            ])),
        }
    }
    /// Classify once through kala-lang, after database authorization.
    fn run(
        &mut self,
        text: &str,
        params: &Map,
        extra: &Map,
        stop: &AtomicBool,
    ) -> Result<Value, Failure> {
        let requested = self.requested(extra)?;
        let name = if let Some(tx) = self.phase.tx() {
            if requested.is_some_and(|name| name != tx.db) {
                return Err(Failure::new(
                    INVALID,
                    "RUN cannot change a transaction's database",
                ));
            }
            tx.db.clone()
        } else {
            self.registry.name(requested)?.to_owned()
        };
        let options = Options::parse(extra, &name, self.config)?;
        if options.concurrency.requires_writer_at_begin() {
            return Err(Failure::new(
                INVALID,
                "pessimistic concurrency requires BEGIN metadata",
            ));
        }
        let (mut read, mut write_grant) = {
            let identity = &self.phase.auth().ok_or_else(Failure::invalid)?.identity;
            (identity.permits_read(&name), identity.permits_write(&name))
        };
        let system = name == "system";
        if !system && !read && !write_grant && self.phase.tx().is_none() {
            self.refresh_grants()?;
            let identity = &self.phase.auth().ok_or_else(Failure::invalid)?.identity;
            read = identity.permits_read(&name);
            write_grant = identity.permits_write(&name);
        }
        if system
            && self.phase.tx().is_none()
            && let Ok(Some(prepared)) = query::constant_return(text)
        {
            let started = Instant::now();
            let deadline = started + options.timeout;
            let output = query::until(deadline, |deadline| {
                query::run_constant(
                    &prepared,
                    query::Stop {
                        flag: stop,
                        deadline,
                    },
                    self.config.message_limits(),
                )
            })?;
            let pending_result = PendingResult::new(RunResult::typed(output, "r"), name, started);
            let header = pending_result.header();
            self.phase.enter_stream(pending_result)?;
            return Ok(header);
        }
        let source = crate::language::detect(text);
        let statement = if !read && !write_grant {
            // Preserve the existing SHOW DATABASES exception and refusal-before-parse behavior,
            // while also allowing callers to submit CREATE DATABASE on `system`.
            let denied = self.database(Some(&name)).err().unwrap_or_else(|| {
                Failure::new(crate::error::FORBIDDEN, "read privilege is required")
            });
            if !system {
                return Err(denied);
            }
            match query::server_statement(text, true) {
                Ok(Some(s)) if matches!(s.request, kala_lang::ServerRequest::Databases(_)) => {
                    kala_lang::Statement::Server(Box::new(s))
                }
                _ => {
                    let has_create = self.phase.auth().is_some_and(|auth| {
                        auth.identity
                            .grants
                            .iter()
                            .any(|g| g.starts_with("create:"))
                    });
                    match source.as_ref().ok().filter(|src| {
                        src.front_end.write_syntax() == kala_lang::WriteSyntax::Cypher
                    }) {
                        Some(src) => match kala_lang::classify(src.front_end, &src.text, &|attr| {
                            system && attr == "password_hash"
                        }) {
                            Ok(stmt @ kala_lang::Statement::CreateDatabase(_)) => stmt,
                            Err(err)
                                if has_create
                                    && src
                                        .text
                                        .split_whitespace()
                                        .next()
                                        .is_some_and(|w| w.eq_ignore_ascii_case("create")) =>
                            {
                                return Err(err.into());
                            }
                            _ => return Err(denied),
                        },
                        None => return Err(denied),
                    }
                }
            }
        } else {
            self.registry.require(&name)?;
            let source = source
                .as_ref()
                .map_err(|_| Failure::new(crate::error::SYNTAX, "Gremlin is not supported yet"))?;
            kala_lang::classify(source.front_end, &source.text, &|attr| {
                system && attr == "password_hash"
            })?
        };
        let started = Instant::now();
        let deadline = self
            .phase
            .tx()
            .map_or(started + options.timeout, |tx| tx.deadline);
        let result = match statement {
            kala_lang::Statement::Concurrency(mode) => {
                self.allow_write_run(&name, &options)?;
                let tx = self.phase.tx_mut().ok_or_else(|| {
                    Failure::new(
                        INVALID,
                        "use BEGIN metadata or put SET CONCURRENCY_MODE first in an explicit transaction",
                    )
                })?;
                if tx.mode_set || tx.queried || tx.server_statement || tx.has_forms() {
                    return Err(Failure::new(
                        INVALID,
                        "concurrency is allowed only in the first statement of a transaction",
                    ));
                }
                tx.concurrency = mode.into();
                tx.mode_set = true;
                RunResult::typed(query::Output::empty(), "r")
            }
            kala_lang::Statement::CreateDatabase(cmd) => {
                if !system {
                    return Err(Failure::new(
                        crate::error::FORBIDDEN,
                        "CREATE DATABASE must run against the \"system\" database",
                    ));
                }
                if self.phase.tx().is_some() {
                    return Err(Failure::new(
                        INVALID,
                        "CREATE DATABASE cannot run inside an explicit transaction",
                    ));
                }
                if self.config.read_only {
                    return Err(Failure::new(
                        crate::error::FORBIDDEN,
                        "this server is read-only",
                    ));
                }
                if options.read_only {
                    return Err(Failure::new(
                        write::ACCESS,
                        "a read transaction cannot write",
                    ));
                }
                if !self.registry.serves_system() {
                    return Err(Failure::new(
                        crate::error::FORBIDDEN,
                        "CREATE DATABASE requires account authentication",
                    ));
                }
                self.refresh_grants()?;
                let db_name = match &cmd.name {
                    kala_lang::DatabaseName::Literal(name) => name.clone(),
                    kala_lang::DatabaseName::Param(param) => match params.get(param.as_str()) {
                        Some(Value::String(s)) => s.clone(),
                        Some(_) => {
                            return Err(Failure::new(
                                crate::error::TYPE,
                                format!("parameter ${param} must be a string"),
                            ));
                        }
                        None => {
                            return Err(Failure::new(
                                crate::error::MISSING,
                                format!("missing parameter ${param}"),
                            ));
                        }
                    },
                };
                if db_name == "system"
                    || db_name.len() > 250
                    || !kala_system::valid_database_name(&db_name)
                {
                    return Err(Failure::new(
                        INVALID,
                        format!("invalid database name {:?}", crate::error::escape(&db_name)),
                    ));
                }
                let owner = self
                    .phase
                    .auth()
                    .ok_or_else(Failure::invalid)?
                    .identity
                    .clone();
                if !owner.permits_create(&db_name) {
                    self.log_refused(&db_name, "privilege");
                    return Err(Failure::new(
                        crate::error::FORBIDDEN,
                        format!("create privilege is required for database {db_name:?}"),
                    ));
                }
                let created = self.registry.create_database(
                    &db_name,
                    &owner,
                    self.config.max_databases,
                    cmd.if_not_exists,
                    self.config.busy_timeout.min(options.timeout),
                )?;
                self.refresh_grants()?;
                if created {
                    logln!(
                        "event=bolt_database_created connection_id={} db={} principal={}",
                        self.id,
                        crate::error::escape(&db_name),
                        crate::error::escape(&owner.principal),
                    );
                }
                RunResult::typed(query::Output::empty(), "s")
            }
            kala_lang::Statement::CypherWrite(statement) => {
                let execution = self.write_execution(&name, &options, deadline)?;
                execution
                    .cypher(
                        &statement,
                        source?.front_end.parameter_policy(),
                        params,
                        text.len(),
                        stop,
                    )
                    .inspect_err(|failure| self.log_refused(&name, refusal_reason(failure)))?
            }
            kala_lang::Statement::Writes => {
                let execution = self.write_execution(&name, &options, deadline)?;
                let source = source?;
                execution
                    .datalog(&source.text, params, source.front_end.parameter_policy())
                    .inspect_err(|failure| self.log_refused(&name, refusal_reason(failure)))?
            }
            kala_lang::Statement::Server(statement) => {
                if self.phase.tx().is_some_and(Transaction::has_forms) {
                    return Err(Failure::new(
                        INVALID,
                        "server statements cannot run inside a write transaction",
                    ));
                }
                if !read
                    && !(system
                        && matches!(statement.request, kala_lang::ServerRequest::Databases(_)))
                {
                    return Err(Failure::new(
                        crate::error::FORBIDDEN,
                        "read privilege is required",
                    ));
                }
                if let Some(tx) = self.phase.tx_mut() {
                    tx.server_statement = true;
                }
                let identity = &self.phase.auth().ok_or_else(Failure::invalid)?.identity;
                let output = query::until(deadline, |deadline| {
                    let rows = crate::metadata::rows(
                        &statement.request,
                        self.registry,
                        identity,
                        &self.advertised_address,
                        stop,
                    )?;
                    query::run_server(
                        &statement,
                        rows,
                        params,
                        query::Stop {
                            flag: stop,
                            deadline,
                        },
                        self.config.message_limits(),
                        system,
                    )
                })?;
                RunResult::typed(output, "r")
            }
            kala_lang::Statement::Query => {
                if !read {
                    return Err(Failure::new(
                        crate::error::FORBIDDEN,
                        "read privilege is required",
                    ));
                }
                logln!(
                    "event=bolt_query_started connection_id={} db={name}",
                    self.id
                );
                let message_limits = self.config.message_limits();
                let output = if let Some(tx) = self.phase.tx_mut() {
                    let output = query::run(
                        tx.read_view()?,
                        text,
                        params,
                        stop,
                        message_limits,
                        deadline,
                    )?;
                    tx.record(&output.reads, true);
                    output
                } else {
                    let world = self.registry.at_least(
                        &name,
                        options.bookmark,
                        self.config.busy_timeout.min(options.timeout),
                    )?;
                    query::run(&world, text, params, stop, message_limits, deadline)?
                };
                logln!(
                    "event=bolt_query_completed connection_id={} rows={}",
                    self.id,
                    output.rows.len()
                );
                RunResult::typed(output, "r")
            }
        };
        if self
            .phase
            .tx()
            .is_some_and(|t| Instant::now() >= t.deadline)
        {
            return Err(write::timeout());
        }
        let pending_result = PendingResult::new(result, name, started);
        let header = pending_result.header();
        self.phase.enter_stream(pending_result)?;
        Ok(header)
    }
    fn allow_write_run(
        &mut self,
        db: &str,
        options: &Options,
    ) -> Result<write::Privileges, Failure> {
        if self.phase.tx().is_none() {
            self.refresh_grants()?;
        }
        let mode = self.phase.tx().map_or(options.read_only, |tx| tx.read_only);
        self.write_allowed(db, mode)?;
        if self.config.max_message_bytes < 1024 || self.config.max_depth < 8 {
            return Err(Failure::new(
                INVALID,
                "writes require a message limit of at least 1024 bytes and depth 8",
            ));
        }
        if self.phase.tx().is_some_and(|tx| tx.server_statement) {
            return Err(Failure::new(
                INVALID,
                "server statements and writes cannot share a transaction",
            ));
        }
        let identity = &self.phase.auth().ok_or_else(Failure::invalid)?.identity;
        Ok(write::Privileges {
            read: identity.permits_read(db),
            admin: identity.permits_admin(db),
        })
    }
    fn write_execution<'a>(
        &'a mut self,
        db: &'a str,
        options: &'a Options,
        deadline: Instant,
    ) -> Result<write::execute::Execution<'a>, Failure> {
        let privileges = self.allow_write_run(db, options)?;
        let (auth, transaction) = self.phase.auth_and_tx_mut()?;
        Ok(write::execute::Execution {
            db,
            registry: self.registry,
            config: self.config,
            options,
            transaction,
            privileges,
            deadline,
            connection_id: self.id,
            principal: &auth.identity.principal,
            host: &auth.identity.host,
        })
    }
    /// PULL, or DISCARD (`discard`): sends or drops the next `n` rows (-1 =
    /// all of them) and says whether more remain.
    fn pull(
        &mut self,
        stream: &mut dyn Transport,
        n: i64,
        qid: i64,
        discard: bool,
    ) -> Result<Value, RequestError> {
        if qid != -1 && qid != 0 {
            return Err(
                Failure::new(INVALID, "only the last result (qid 0 or -1) is available").into(),
            );
        }
        let write_timeout = self.config.write_timeout;
        let has_more = {
            let (result, mut tx) = self.phase.stream_parts_mut()?;
            let now = Instant::now();
            let deadline = tx.as_deref().map_or(now + write_timeout, |tx| {
                tx.deadline.min(now + write_timeout)
            });
            for (bytes, exposes) in result.take_rows(n) {
                if !discard
                    && exposes
                    && let Some(tx) = tx.as_deref_mut()
                {
                    tx.written()
                        .ok_or_else(Failure::invalid)?
                        .with(|t| t.set_ids_exposed(true));
                }
                if !discard {
                    chunk::write_message(stream, &bytes, deadline)
                        .map_err(RequestError::Transport)?;
                }
            }
            result.has_more()
        };
        if has_more {
            Ok(success([("has_more", Value::Bool(true))]))
        } else {
            let result = self.phase.finish_stream()?;
            Ok(result.finish())
        }
    }
}
/// The `reason=` of a refused write's log line: never the statement's text
/// or values, only which kind of refusal it was.
fn refusal_reason(failure: &Failure) -> &'static str {
    if failure.code == crate::error::FORBIDDEN {
        "privilege"
    } else if failure.code.starts_with("Neo.TransientError") {
        "conflict"
    } else {
        "statement"
    }
}

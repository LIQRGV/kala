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

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Connected,
    Authentication,
    Ready,
    Streaming,
    TxReady,
    TxStreaming,
    Failed,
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
    state: State,
    minor: u8,
    authenticated: bool,
    identity: Option<Identity>,
    registry: &'a Registry,
    auth: &'a dyn Authenticator,
    config: &'a ServerConfig,
    id: u64,
    peer: Peer,
    /// The connection arrived over TLS (for the auth log only).
    tls: bool,
    advertised_address: String,
    pending_result: Option<PendingResult>,
    transaction: Option<Transaction>,
    /// The open transaction expired while the next request was awaited.
    expired: bool,
    /// The accounts file as it was when `identity`'s grants were read.
    grants_seen: Option<crate::registry::Stamp>,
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
        state: State::Connected,
        minor,
        authenticated: false,
        identity: None,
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
        pending_result: None,
        transaction: None,
        expired: false,
        grants_seen: None,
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
        if session.state == State::Failed && !matches!(message, Ok(Message::Reset)) {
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
        if let Some(tx) = &mut session.transaction {
            tx.idle_deadline = Instant::now() + config.tx_idle_timeout;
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
        let expires = self.transaction.as_ref().map(Transaction::idle_expires);
        let mut expired = false;
        let bytes = match chunk::read_message_expiring(
            stream,
            config.max_message_bytes,
            config.idle_timeout,
            expires,
            || {
                self.transaction = None;
                self.pending_result = None;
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
        self.pending_result = None;
        self.transaction = None;
        self.send(
            stream,
            &failure.value(),
            Instant::now() + self.config.write_timeout,
        )?;
        if !self.authenticated {
            return Ok(ControlFlow::Break(()));
        }
        self.state = State::Failed;
        Ok(ControlFlow::Continue(()))
    }
    fn send(&self, stream: &mut dyn Transport, value: &Value, deadline: Instant) -> io::Result<()> {
        let deadline = self
            .transaction
            .as_ref()
            .map_or(deadline, |tx| tx.deadline.min(deadline));
        let bytes = packstream::encode_with_limits(
            value,
            self.config.max_message_bytes,
            self.config.max_depth,
        )
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "response size limit exceeded"))?;
        chunk::write_message(stream, &bytes, deadline)
    }
    fn authenticate(&mut self, mut map: Map) -> Result<(), Failure> {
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
        self.grants_seen = self.registry.accounts_stamp().and_then(Result::ok);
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
        self.identity = Some(identity);
        Ok(())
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
            Message::Hello(extra) if self.state == State::Connected => self.hello(extra)?,
            Message::Logon(extra) if self.minor >= 1 && self.state == State::Authentication => {
                self.logon(extra)?
            }
            Message::Logoff if self.minor >= 1 && self.state == State::Ready => self.logoff(),
            Message::Reset if self.authenticated => self.reset(),
            Message::Route { db, impersonate } if self.state == State::Ready => {
                self.route(db.as_deref(), impersonate)?
            }
            Message::Telemetry if self.minor >= 4 && self.state == State::Ready => success([]),
            Message::Begin(extra) if self.state == State::Ready => self.begin(&extra)?,
            Message::Commit if self.state == State::TxReady => self.end(true)?,
            Message::Rollback if self.state == State::TxReady => self.end(false)?,
            Message::Run {
                text,
                params,
                extra,
            } if matches!(self.state, State::Ready | State::TxReady) => {
                self.run(&text, &params, &extra, stop)?
            }
            Message::Pull { n, qid, discard }
                if matches!(self.state, State::Streaming | State::TxStreaming) =>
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
            self.authenticate(extra)?;
            self.authenticated = true;
            self.state = State::Ready;
        } else {
            self.state = State::Authentication;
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
        self.authenticate(extra)?;
        self.authenticated = true;
        self.state = State::Ready;
        Ok(success([]))
    }
    /// LOGOFF (Bolt 5.1+): back to waiting for a LOGON.
    fn logoff(&mut self) -> Value {
        self.authenticated = false;
        self.identity = None;
        self.grants_seen = None;
        self.state = State::Authentication;
        success([])
    }
    /// RESET: drops any unsent result and clears a failure.
    fn reset(&mut self) -> Value {
        self.transaction = None;
        self.pending_result = None;
        self.state = State::Ready;
        success([])
    }
    /// Shared authorization and existence checks; ROUTE reveals no more than
    /// RUN (its one exception, `system`, is explained in `route`).
    fn database(&self, requested: Option<&str>) -> Result<String, Failure> {
        let name = self.registry.name(requested)?;
        if !self
            .identity
            .as_ref()
            .is_some_and(|id| id.permits_read(name))
        {
            return Err(Failure::new(
                crate::error::FORBIDDEN,
                format!("access to database {name:?} is forbidden"),
            ));
        }
        self.registry.require(name)?;
        Ok(name.to_owned())
    }
    fn route(&self, requested: Option<&str>, impersonate: bool) -> Result<Value, Failure> {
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
                if !self
                    .identity
                    .as_ref()
                    .is_some_and(|id| id.permits_read(name) || id.permits_write(name))
                {
                    return Err(Failure::new(
                        crate::error::FORBIDDEN,
                        format!("access to database {name:?} is forbidden"),
                    ));
                }
                self.registry.require(name)?;
                name.to_owned()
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
        if self.grants_seen.as_ref() == Some(&stamp) {
            return Ok(());
        }
        let identity = self.identity.as_mut().ok_or_else(Failure::invalid)?;
        let current = self.auth.refresh(identity).map_err(|_| {
            Failure::new(
                crate::error::FORBIDDEN,
                "this connection's privileges could not be verified",
            )
        })?;
        self.grants_seen = Some(stamp);
        match current {
            Some(current) => {
                *identity = current;
                Ok(())
            }
            None => {
                // Fail closed for everything that follows on this connection.
                identity.grants.clear();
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
            .identity
            .as_ref()
            .is_some_and(|id| id.permits_write(db))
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
            self.identity
                .as_ref()
                .map(|id| crate::error::escape(&id.principal))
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
        let identity = self.identity.as_ref().ok_or_else(Failure::invalid)?;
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
        let now = Instant::now();
        let begun = self.registry.at_least(
            &name,
            options.bookmark,
            self.config.busy_timeout.min(options.timeout),
        )?;
        let deadline = now + options.timeout;
        let snapshot = options.concurrency.start_snapshot(
            self.registry,
            self.config,
            &name,
            identity,
            begun,
            deadline,
        )?;
        self.transaction = Some(Transaction {
            snapshot,
            db: name,
            read_only: options.read_only,
            concurrency: options.concurrency,
            compact_summary: options.compact_summary,
            forms: Vec::new(),
            bytes: 0,
            queried: false,
            summary_reads: false,
            mode_set: writer_at_begin,
            cypher_forms: Vec::new(),
            server_statement: false,
            pending: crate::reads::Reads::default(),
            deadline,
            idle_deadline: Instant::now() + self.config.tx_idle_timeout,
        });
        if self
            .transaction
            .as_ref()
            .is_some_and(|t| Instant::now() >= t.deadline)
        {
            self.transaction = None;
            return Err(write::timeout());
        }
        self.state = State::TxReady;
        Ok(success([]))
    }
    fn end(&mut self, commit: bool) -> Result<Value, Failure> {
        let transaction = self.transaction.take().ok_or_else(Failure::invalid)?;
        self.state = State::Ready;
        if !commit {
            return Ok(success([]));
        }
        let db = transaction.db;
        let read = self
            .identity
            .as_ref()
            .is_some_and(|id| id.permits_read(&db));
        let forms = transaction.forms;
        let deadline = transaction.deadline;
        if let Snapshot::Write(mut tx, _slot) = transaction.snapshot {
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
            self.registry.committed(&db, &world);
            write::log_commit(
                self.id,
                self.identity.as_ref().map(|id| id.principal.as_str()),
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
            for index in transaction.cypher_forms {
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
        } else {
            let Snapshot::Read(world) = transaction.snapshot else {
                unreachable!()
            };
            Ok(success([
                ("db", Value::String(db.clone())),
                ("type", Value::String("r".into())),
                (
                    "bookmark",
                    Value::String(format!("kala:{db}:{}", world.latest_tx().0)),
                ),
            ]))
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
        let name = if let Some(tx) = &self.transaction {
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
        let identity = self.identity.as_ref().ok_or_else(Failure::invalid)?;
        let read = identity.permits_read(&name);
        let write_grant = identity.permits_write(&name);
        let system = name == "system";
        let source = crate::language::detect(text);
        let statement = if !read && !write_grant {
            // Preserve the existing SHOW DATABASES exception and refusal-before-parse behavior.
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
                _ => return Err(denied),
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
            .transaction
            .as_ref()
            .map_or(started + options.timeout, |tx| tx.deadline);
        let result = match statement {
            kala_lang::Statement::Concurrency(mode) => {
                self.allow_write_run(&name, &options)?;
                let tx = self.transaction.as_mut().ok_or_else(|| Failure::new(INVALID,
                    "use BEGIN metadata or put SET CONCURRENCY_MODE first in an explicit transaction"))?;
                if tx.mode_set || tx.queried || tx.server_statement || !tx.forms.is_empty() {
                    return Err(Failure::new(
                        INVALID,
                        "concurrency is allowed only in the first statement of a transaction",
                    ));
                }
                tx.concurrency = mode.into();
                tx.mode_set = true;
                RunResult::typed(query::Output::empty(), "r")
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
                if self
                    .transaction
                    .as_ref()
                    .is_some_and(|tx| !tx.forms.is_empty())
                {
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
                let identity = self.identity.as_ref().ok_or_else(Failure::invalid)?;
                if let Some(tx) = &mut self.transaction {
                    tx.server_statement = true;
                }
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
                        self.config.max_message_bytes,
                        self.config.max_depth,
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
                let output = if let Some(tx) = &mut self.transaction {
                    let output = query::run(
                        tx.read_view()?,
                        text,
                        params,
                        stop,
                        self.config.max_message_bytes,
                        self.config.max_depth,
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
                    query::run(
                        &world,
                        text,
                        params,
                        stop,
                        self.config.max_message_bytes,
                        self.config.max_depth,
                        deadline,
                    )?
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
            .transaction
            .as_ref()
            .is_some_and(|t| Instant::now() >= t.deadline)
        {
            self.transaction = None;
            return Err(write::timeout());
        }
        let pending_result = PendingResult::new(result, name, started);
        let header = pending_result.header();
        self.pending_result = Some(pending_result);
        self.state = if self.transaction.is_some() {
            State::TxStreaming
        } else {
            State::Streaming
        };
        Ok(header)
    }
    fn allow_write_run(
        &mut self,
        db: &str,
        options: &Options,
    ) -> Result<write::Privileges, Failure> {
        if self.transaction.is_none() {
            self.refresh_grants()?;
        }
        let mode = self
            .transaction
            .as_ref()
            .map_or(options.read_only, |tx| tx.read_only);
        self.write_allowed(db, mode)?;
        if self.config.max_message_bytes < 1024 || self.config.max_depth < 8 {
            return Err(Failure::new(
                INVALID,
                "writes require a message limit of at least 1024 bytes and depth 8",
            ));
        }
        if self
            .transaction
            .as_ref()
            .is_some_and(|tx| tx.server_statement)
        {
            return Err(Failure::new(
                INVALID,
                "server statements and writes cannot share a transaction",
            ));
        }
        let identity = self.identity.as_ref().ok_or_else(Failure::invalid)?;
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
        let identity = self.identity.as_ref().ok_or_else(Failure::invalid)?;
        Ok(write::execute::Execution {
            db,
            registry: self.registry,
            config: self.config,
            options,
            transaction: self.transaction.as_mut(),
            privileges,
            deadline,
            connection_id: self.id,
            principal: &identity.principal,
            host: &identity.host,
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
        let mut result = self.pending_result.take().ok_or_else(Failure::invalid)?;
        let deadline = self
            .transaction
            .as_ref()
            .map_or(Instant::now() + self.config.write_timeout, |tx| {
                tx.deadline.min(Instant::now() + self.config.write_timeout)
            });
        for (bytes, exposes) in result.take_rows(n) {
            if !discard
                && exposes
                && let Some(tx) = &mut self.transaction
            {
                tx.written()
                    .ok_or_else(Failure::invalid)?
                    .with(|t| t.set_ids_exposed(true));
            }
            if !discard {
                chunk::write_message(stream, &bytes, deadline).map_err(RequestError::Transport)?;
            }
        }
        if result.has_more() {
            self.pending_result = Some(result);
            Ok(success([("has_more", Value::Bool(true))]))
        } else {
            self.state = if self.transaction.is_some() {
                State::TxReady
            } else {
                State::Ready
            };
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

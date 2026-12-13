//! Lazily cached world handles, bookmark waits and write-transaction slots.
mod commit_queue;
mod discovery;

use crate::error::{DATABASE, DATABASE_EXISTS, Failure, escape};
use crate::log::logln;
use discovery::{DatabaseNames, Discovery};
use kala_core::World;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
pub(crate) struct Database {
    commits: commit_queue::CommitQueue,
    pub(crate) path: PathBuf,
    pub(crate) checkpoint_due: AtomicU64,
    cached: Mutex<Option<(Stamp, Arc<World>)>>,
    /// Held while a snapshot is reloaded, so concurrent RUNs that need the
    /// new snapshot share one replay instead of each replaying the world
    /// (peak memory stays at about two snapshots, not one per connection).
    loading: Mutex<()>,
    writer: Mutex<Option<World>>,
    /// How often the reader snapshot was replayed from the file, and how
    /// often a writable handle was. Each is a replay of the whole log, so
    /// tests pin how many a sequence of requests may cost.
    reader_opens: AtomicUsize,
    writer_opens: AtomicUsize,
    /// How often a checkpoint had to open a handle of its own.
    pub(crate) checkpoint_opens: AtomicUsize,
    /// Whether this file is known to be a whole world: it was there when
    /// the server started, or one open of it since found no torn or damaged
    /// tail. A world that appears while the server runs may still be being
    /// copied into the directory, and a copy in progress looks exactly like
    /// a torn tail: until it is verified, such a tail refuses the world
    /// (see [`Registry::incomplete`]) and nothing ever cuts it.
    verified: AtomicBool,
    /// The file as it was when an unverified world's tail was last found
    /// incomplete: while the file stays like that, requests are refused
    /// without replaying it again.
    incomplete: Mutex<Option<Stamp>>,
}

impl Database {
    /// Clone the current serving snapshot without holding the cache mutex during I/O.
    pub(crate) fn checkpoint_snapshot(&self) -> Option<Arc<World>> {
        let current = stamp(&self.path).ok()?;
        Registry::lock_cached(self)
            .as_ref()
            .filter(|(label, _)| *label == current)
            .map(|(_, world)| Arc::clone(world))
    }

    /// Copy the changes since its full checkpoint out of the cached writer,
    /// between two statements. The mutex is held for the copy alone; the
    /// caller hashes and writes without it. `None` if there is no cached
    /// writer or it has not applied the whole file, and `Some(Err(_))` if
    /// that writer cannot source a delta.
    pub(crate) fn writer_delta_image(
        &self,
        percent: u8,
    ) -> Option<Result<kala_core::DeltaImage, kala_core::DeltaSkip>> {
        let writer = self.writer.lock().ok()?;
        let world = writer.as_ref()?;
        // Another handle's commits, or bytes that may yet be withdrawn, are
        // beyond what this writer can describe.
        let len = std::fs::metadata(&self.path).ok()?.len();
        if world.chain_tip()?.end != len {
            return None;
        }
        world.checkpoint_delta_image(percent).ok()
    }

    /// Cache `world` as this database's live writer when no cached writer is
    /// present or `world` is strictly newer, so a writer-only checkpoint can
    /// source deltas directly after explicit transactions commit.
    pub(crate) fn adopt_writer(&self, world: World) {
        let mut writer = self.writer.lock().unwrap_or_else(|poisoned| {
            let mut lock = poisoned.into_inner();
            *lock = None;
            self.writer.clear_poison();
            lock
        });
        let replace = writer
            .as_ref()
            .is_none_or(|prev| prev.latest_tx() < world.latest_tx());
        if replace {
            *writer = Some(world);
        }
    }

    /// Release a cached writer that can no longer source a delta, so the
    /// next statement opens one on the newly published base.
    pub(crate) fn release_writer(&self) {
        if let Ok(mut writer) = self.writer.lock() {
            *writer = None;
        }
    }

    fn new(path: PathBuf, verified: bool) -> Self {
        Self {
            commits: Default::default(),
            path,
            checkpoint_due: AtomicU64::new(0),
            cached: Mutex::new(None),
            loading: Mutex::new(()),
            writer: Mutex::new(None),
            reader_opens: AtomicUsize::new(0),
            writer_opens: AtomicUsize::new(0),
            checkpoint_opens: AtomicUsize::new(0),
            verified: AtomicBool::new(verified),
            incomplete: Mutex::new(None),
        }
    }
}

/// What a cached snapshot was loaded from. The length alone is not enough:
/// recovery can cut a log and a later commit can grow it back to the same
/// length with different content. The last bytes of the file hold the last
/// transaction's commit checksum, so they change with any different last
/// transaction; the modification time covers the rest.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Stamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    /// `(dev, ino)` of the file the tail was read from (Unix).
    file: Option<(u64, u64)>,
    tail: Vec<u8>,
}

/// Bytes read from the end of the file for [`Stamp::tail`].
const TAIL_BYTES: u64 = 64;

fn stamp(path: &Path) -> Result<Stamp, Failure> {
    use std::io::{Read, Seek, SeekFrom};
    let metadata = std::fs::symlink_metadata(path).map_err(Failure::store)?;
    if !metadata.file_type().is_file() {
        return Err(Failure::store("world is not a regular file"));
    }
    let mut file = std::fs::File::open(path).map_err(Failure::store)?;
    // Describe the file actually opened (fstat), not the path checked
    // before (lstat): length, mtime and tail all come from one inode, and a
    // swap between the two calls is refused rather than half-described.
    let opened = file.metadata().map_err(Failure::store)?;
    if !opened.file_type().is_file() {
        return Err(Failure::store("world is not a regular file"));
    }
    #[cfg(unix)]
    let file_id = {
        use std::os::unix::fs::MetadataExt;
        if (metadata.dev(), metadata.ino()) != (opened.dev(), opened.ino()) {
            return Err(Failure::store("world file changed while being checked"));
        }
        Some((opened.dev(), opened.ino()))
    };
    #[cfg(not(unix))]
    let file_id = None;
    let len = opened.len();
    let mut tail = Vec::new();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))
        .map_err(Failure::store)?;
    file.take(TAIL_BYTES)
        .read_to_end(&mut tail)
        .map_err(Failure::store)?;
    Ok(Stamp {
        len,
        modified: opened.modified().ok(),
        file: file_id,
        tail,
    })
}
fn bookmark_unavailable() -> Failure {
    Failure::new(
        crate::write::CONFLICT,
        "bookmark is not available within the busy timeout",
    )
}
/// Whether a registry serves the reserved `system` database.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SystemDb {
    /// Register `system.kala` (account authentication reads it; admins query it).
    Serve,
    /// Never register, open or read `system.kala` (`--auth none`): the file is
    /// skipped by name, whatever it contains or whoever may read it.
    Skip,
}
pub(crate) struct Registry {
    discovery: Discovery,
    pub(crate) checkpoints: Mutex<Option<crate::checkpoints::Signals>>,
    default: Option<String>,
    write_transactions: Arc<Mutex<WriteSlots>>,
    /// Serializes Bolt `CREATE DATABASE` preflight, publish, and rollback.
    create_lock: Mutex<()>,
    /// `kala serve --acknowledge-recovery`: see [`Registry::recover`].
    acknowledge_recovery: bool,
}
/// How many explicit transactions hold a private writable handle: in total
/// and per account.
#[derive(Default)]
struct WriteSlots {
    total: usize,
    by_account: BTreeMap<String, usize>,
}
/// One open writing transaction's place under the cap; freed on drop.
pub(crate) struct WriteSlot {
    slots: Arc<Mutex<WriteSlots>>,
    account: String,
}
impl Drop for WriteSlot {
    fn drop(&mut self) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.total = slots.total.saturating_sub(1);
        if let Some(held) = slots.by_account.get_mut(&self.account) {
            *held = held.saturating_sub(1);
            if *held == 0 {
                slots.by_account.remove(&self.account);
            }
        }
    }
}
/// The most write slots one account may hold when the server allows `max`
/// in total: half of them (at least one), so that a single account can
/// never keep every other account from writing in explicit transactions.
pub(crate) fn account_write_slots(max: usize) -> usize {
    (max / 2).max(1)
}
impl Registry {
    /// `(reader, writer)`: how often each kind of handle of `name` was
    /// replayed from its file.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn opens(&self, name: &str) -> (usize, usize) {
        let db = self
            .discovery
            .known(name)
            .expect("registered test database");
        (
            db.reader_opens.load(Ordering::Relaxed),
            db.writer_opens.load(Ordering::Relaxed),
        )
    }
    /// Whether this registry's writable handles cut a damaged tail by
    /// themselves (`kala serve --acknowledge-recovery`); off unless set.
    pub fn acknowledging_recovery(mut self, on: bool) -> Self {
        self.acknowledge_recovery = on;
        self
    }
    /// With `--acknowledge-recovery`: if `world` (a writable handle of
    /// `name`) has met a damaged last transaction, acknowledges it and cuts
    /// it to a quarantine file under the writer lock, as an operator's
    /// `kala transact --acknowledge-recovery` would, and logs one line per
    /// cut. Without the flag this does nothing: the handle keeps refusing
    /// writes and the bytes stay in the file.
    ///
    /// Called when a handle is opened (the open reports a damaged tail) and
    /// before each use of the cached handle (a tail that appeared since:
    /// the file is then longer than the log the handle has applied; that
    /// costs one `stat`, and only then is the lock taken to look). A torn
    /// tail needs none of this: a commit cuts it by itself. `system` never
    /// gets here: no writable handle of it is ever opened.
    fn recover(&self, name: &str, db: &Database, world: &mut World) -> Result<(), Failure> {
        use kala_core::{CutCause, Error};
        if !self.acknowledge_recovery {
            return Ok(());
        }
        let reported = {
            let report = world.recovery();
            report.cause == Some(CutCause::Damaged) && report.quarantine.is_none()
        };
        let unapplied = world
            .chain_tip()
            .is_some_and(|tip| std::fs::metadata(&db.path).map_or(true, |m| m.len() > tip.end));
        if !reported && !unapplied {
            return Ok(());
        }
        let mut acknowledged = false;
        let report = loop {
            match world.cut_acknowledged_tail() {
                Ok(report) => break report.clone(),
                Err(Error::RecoveryRequired { .. } | Error::RecoveryUnacknowledged)
                    if !acknowledged =>
                {
                    world.acknowledge_recovery();
                    acknowledged = true;
                }
                Err(error) => return Err(crate::write::store_error(error, true)),
            }
        };
        if acknowledged
            && report.cause == Some(CutCause::Damaged)
            && let Some(quarantine) = &report.quarantine
        {
            logln!(
                "event=recovery_acknowledged db={name} bytes={} quarantine={}",
                report.bytes_cut,
                escape(&quarantine.file_name().unwrap_or_default().to_string_lossy()),
            );
        }
        Ok(())
    }
    /// Runs `f` on the database's cached writable handle, caught up with
    /// the file and holding at least tx `at_least` (a bookmark; 0 for none).
    ///
    /// The handle is borrowed only while one statement stages and commits,
    /// never across client I/O. It is opened on first use and kept: an
    /// ordinary failed write (a store rule, a conflict, a syntax error in a
    /// later form) leaves it valid, and only an error that breaks the handle
    /// (`write::leaves_handle_unusable`, or a failed catch-up) drops it, so
    /// that a client repeating a bad request can't make every writer replay
    /// the log under this mutex.
    ///
    /// A bookmark the file hasn't reached yet is waited for, up to `busy`,
    /// with the mutex released between looks. The reader snapshot is not
    /// touched: a write neither needs nor refreshes it.
    pub fn write<R>(
        &self,
        name: &str,
        busy: Duration,
        at_least: u64,
        f: impl FnOnce(&mut World) -> Result<R, Failure>,
    ) -> Result<R, Failure> {
        let db = self.database(name)?;
        let until = Instant::now() + busy;
        let mut cached = loop {
            let mut cached = Self::lock_writer(&db, until)?;
            if cached.is_none() {
                *cached = Some(self.open_writer_for(name, &db, busy)?);
            }
            let world = cached.as_mut().ok_or_else(Failure::invalid)?;
            world.set_busy_timeout(busy);
            if let Err(error) = world.catch_up() {
                *cached = None;
                return Err(crate::write::store_error(error, true));
            }
            if let Err(failure) = self.recover(name, &db, world) {
                *cached = None;
                return Err(failure);
            }
            if world.latest_tx().0 >= at_least {
                break cached;
            }
            drop(cached);
            if Instant::now() >= until {
                return Err(bookmark_unavailable());
            }
            std::thread::sleep(
                Duration::from_millis(5).min(until.saturating_duration_since(Instant::now())),
            );
        };
        let world = cached.as_mut().ok_or_else(Failure::invalid)?;
        let before = world.latest_tx();
        let result = f(world);
        if world.latest_tx() != before {
            self.signal_checkpoint_tip(&db, world.chain_tip());
        }
        if result.as_ref().is_err_and(|failure| failure.handle_lost) {
            *cached = None;
        }
        result
    }
    /// The database's writer slot, waiting for another statement until
    /// `until`. A poisoned mutex (a session thread panicked while it held
    /// the writer) is recovered by discarding the handle that thread was
    /// using: the next statement rebuilds one from the log, which is the
    /// source of truth, instead of the database refusing writes until the
    /// server restarts.
    fn lock_writer(
        db: &Database,
        until: Instant,
    ) -> Result<std::sync::MutexGuard<'_, Option<World>>, Failure> {
        loop {
            match db.writer.try_lock() {
                Ok(lock) => return Ok(lock),
                Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                    let mut lock = poisoned.into_inner();
                    *lock = None;
                    db.writer.clear_poison();
                    return Ok(lock);
                }
                Err(std::sync::TryLockError::WouldBlock) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    return Err(crate::write::store_error(
                        kala_core::Error::WorldLocked,
                        true,
                    ));
                }
            }
        }
    }
    pub(crate) fn group_commit(
        &self,
        name: &str,
        tx: kala_core::OwnedTxn,
        deadline: Instant,
        read: bool,
    ) -> Result<kala_core::OwnedCommit, Failure> {
        self.database(name)?
            .commits
            .submit(tx, deadline)
            .map_err(|e| crate::write::store_error(e, read))
    }
    pub fn open_writer(&self, name: &str, busy: Duration) -> Result<World, Failure> {
        let db = self.database(name)?;
        self.open_writer_for(name, &db, busy)
    }

    fn open_writer_for(&self, name: &str, db: &Database, busy: Duration) -> Result<World, Failure> {
        if name == "system" {
            return Err(Failure::new(
                crate::error::FORBIDDEN,
                "the system database is written only with kala user",
            ));
        }
        let path = &db.path;
        stamp(path)?;
        if !db.verified.load(Ordering::Acquire) {
            // A writable open cuts a torn tail, and the "torn tail" of a
            // world added while the server ran may be a copy in progress.
            // Look first, without writing: the one extra replay such a
            // world costs, and it leaves the reader snapshot behind.
            self.load(name, db)?;
        }
        db.writer_opens.fetch_add(1, Ordering::Relaxed);
        let mut world =
            World::open_waiting(path, busy).map_err(|e| crate::write::store_error(e, true))?;
        if crate::system::is_system(&world) {
            return Err(Failure::new(
                crate::error::FORBIDDEN,
                "the system database is written only with kala user",
            ));
        }
        self.recover(name, db, &mut world)?;
        Ok(world)
    }
    /// What the `system` database's file looks like now, or `None` when
    /// this server doesn't serve one (`--auth none`). A connection compares
    /// it with the stamp taken when its grants were read: equal means no
    /// account changed since.
    pub fn accounts_stamp(&self) -> Option<Result<Stamp, Failure>> {
        self.discovery.known("system").map(|db| stamp(&db.path))
    }
    /// Takes a slot for an explicit transaction that starts writing, for
    /// `account` (the authenticated `user@host`). Refused, with a code
    /// drivers retry, when `max` are held in total or the account already
    /// holds its share ([`account_write_slots`]).
    pub fn write_slot(&self, max: usize, account: &str) -> Result<WriteSlot, Failure> {
        let mut slots = self
            .write_transactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = slots.by_account.get(account).copied().unwrap_or(0);
        if slots.total >= max {
            return Err(Failure::new(
                crate::write::CONFLICT,
                "too many open write transactions",
            ));
        }
        if held >= account_write_slots(max) {
            return Err(Failure::new(
                crate::write::CONFLICT,
                "too many open write transactions for this account",
            ));
        }
        slots.total += 1;
        slots.by_account.insert(account.to_owned(), held + 1);
        Ok(WriteSlot {
            slots: Arc::clone(&self.write_transactions),
            account: account.to_owned(),
        })
    }
    /// Causal reads share the normal stamped snapshot refresh, with a bounded wait.
    pub fn at_least(&self, name: &str, tx: u64, busy: Duration) -> Result<Arc<World>, Failure> {
        let deadline = Instant::now() + busy;
        loop {
            let (_, world) = self.get(Some(name))?;
            if world.latest_tx().0 >= tx {
                return Ok(world);
            }
            if Instant::now() >= deadline {
                return Err(bookmark_unavailable());
            }
            std::thread::sleep(
                Duration::from_millis(5).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }

    /// The cached reader snapshot of `name`, but only if it is the current
    /// committed state (its stamp is the file's) and holds at least tx
    /// `at_least` (a bookmark; 0 for none). **Never replays the log**: this
    /// is what the write path asks, and a write must not cost a replay.
    ///
    /// A cached snapshot that is behind the file is brought up to date in
    /// place by [`World::catch_up`], which costs the transactions committed
    /// since (plus one re-read of the snapshot's last transaction), when no
    /// query holds it and no reload is in flight; under the `loading`
    /// mutex, so a reader that finds the slot empty meanwhile waits for
    /// this instead of replaying. `None` in every other case (nothing
    /// cached, a query still reading the stale snapshot, a reload in
    /// flight, a commit landing during the catch-up, a bookmark the
    /// snapshot hasn't reached): the caller then reads on the writer.
    pub fn cached_at_least(
        &self,
        name: &str,
        at_least: u64,
    ) -> Result<Option<Arc<World>>, Failure> {
        let db = self.database(name)?;
        let reached = |world: Arc<World>| (world.latest_tx().0 >= at_least).then_some(world);
        let now = stamp(&db.path)?;
        match Self::lock_cached(&db).as_ref() {
            None => return Ok(None),
            Some((s, world)) if *s == now => return Ok(reached(Arc::clone(world))),
            Some(_) => {}
        }
        // Never wait behind a reload: that reader replays the log anyway.
        let Ok(_loading) = db.loading.try_lock() else {
            return Ok(None);
        };
        let before = stamp(&db.path)?;
        let Some((labelled, shared)) = Self::lock_cached(&db).take() else {
            return Ok(None);
        };
        if labelled == before {
            *Self::lock_cached(&db) = Some((labelled, Arc::clone(&shared)));
            return Ok(reached(shared));
        }
        let mut world = match Arc::try_unwrap(shared) {
            Ok(world) => world,
            Err(shared) => {
                // A query is still reading it; it stays what it was.
                *Self::lock_cached(&db) = Some((labelled, shared));
                return Ok(None);
            }
        };
        if world.catch_up().is_err() {
            // The file is no longer the log this snapshot applied: the
            // next reader replays it, as after any other change.
            return Ok(None);
        }
        // The label is the stamp taken BEFORE the catch-up, as in `get`: a
        // commit that landed since changes the stamp again, so a snapshot
        // is never labelled with a newer stamp than its own.
        let current = stamp(&db.path)? == before
            && world.chain_tip().is_some_and(|tip| tip.end == before.len);
        if !current {
            // The catch-up did not reach the file's end as stamped (a writer
            // still held its lock, or a commit landed meanwhile). Caching
            // the snapshot under `before` would hand later readers an older
            // world as current, because releasing a lock doesn't change the
            // stamp. The slot stays empty: the next reader replays.
            return Ok(None);
        }
        let world = Arc::new(world);
        *Self::lock_cached(&db) = Some((before, Arc::clone(&world)));
        Ok(reached(world))
    }

    pub fn open(directory: &Path, default: Option<String>, system: SystemDb) -> io::Result<Self> {
        let discovery = Discovery::open(directory, system)?;
        let names = discovery.registered();
        if default.as_ref().is_some_and(|d| !names.contains_key(d)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "default database is not a registered world",
            ));
        }
        let mut users = names.keys().filter(|name| name.as_str() != "system");
        let default = default.or_else(|| {
            let first = users.next()?;
            users.next().is_none().then(|| first.clone())
        });
        Ok(Self {
            discovery,
            checkpoints: Mutex::default(),
            default,
            write_transactions: Arc::default(),
            create_lock: Mutex::default(),
            acknowledge_recovery: false,
        })
    }

    fn database(&self, name: &str) -> Result<Arc<Database>, Failure> {
        self.discovery
            .lookup(name)
            .ok_or_else(|| Failure::new(DATABASE, format!("database {name:?} was not found")))
    }

    /// Resolve the name before loading a world, so authorization precedes I/O.
    pub fn name<'a>(&'a self, requested: Option<&'a str>) -> Result<&'a str, Failure> {
        requested
            .or(self.default.as_deref())
            .ok_or_else(|| Failure::new(DATABASE, "no default database; specify a database name"))
    }
    pub(crate) fn serves_system(&self) -> bool {
        self.discovery.serves_system()
    }

    pub(crate) fn checkpoint_databases(&self) -> Vec<Arc<Database>> {
        self.discovery.registered().values().cloned().collect()
    }

    pub(crate) fn committed(&self, name: &str, world: World) {
        if let Some(db) = self.discovery.known(name) {
            let tip = world.chain_tip();
            db.adopt_writer(world);
            self.signal_checkpoint_tip(&db, tip);
        }
    }

    fn signal_checkpoint_tip(&self, db: &Arc<Database>, tip: Option<kala_core::log::ChainTip>) {
        let Some(tip) = tip else { return };
        let due = db.checkpoint_due.load(Ordering::Relaxed);
        if tip.end >= due
            && db
                .checkpoint_due
                .compare_exchange(due, u64::MAX, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            && let Some(signals) = self
                .checkpoints
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
        {
            signals.check(db);
        }
    }

    pub fn names(&self) -> DatabaseNames {
        self.discovery.names()
    }
    pub fn default_name(&self) -> Option<&str> {
        self.default.as_deref()
    }
    pub fn require(&self, name: &str) -> Result<(), Failure> {
        self.database(name).map(drop)
    }

    /// Creates a new empty world `<directory>/<name>.kala` without overwriting
    /// any existing database, atomically grants `read` and `write` to `owner`
    /// when needed, and registers the world immediately.
    ///
    /// Returns `Ok(true)` if created, or `Ok(false)` when `if_not_exists` is
    /// true and the database already exists (never altering existing grants).
    pub(crate) fn create_database(
        &self,
        name: &str,
        owner: &kala_system::auth::Identity,
        max_databases: usize,
        if_not_exists: bool,
        busy_timeout: Duration,
    ) -> Result<bool, Failure> {
        if name == "system" || name.len() > 250 || !kala_system::valid_database_name(name) {
            return Err(Failure::new(
                crate::error::INVALID,
                format!("invalid database name {:?}", escape(name)),
            ));
        }
        if !self.discovery.serves_system() || owner.generation == 0 {
            return Err(Failure::new(
                crate::error::FORBIDDEN,
                "CREATE DATABASE requires account authentication",
            ));
        }
        let _guard = self
            .create_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.discovery.refresh_now().map_err(Failure::store)?;
        let dir = self.discovery.directory();
        let target = dir.join(format!("{name}.kala"));
        let exists_on_disk = match std::fs::symlink_metadata(&target) {
            Ok(_) => true,
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => return Err(Failure::store(err)),
        };
        if self.discovery.known(name).is_some() || exists_on_disk {
            if if_not_exists {
                return Ok(false);
            }
            return Err(Failure::new(
                DATABASE_EXISTS,
                format!("database {name:?} already exists"),
            ));
        }
        if self.discovery.user_database_count() >= max_databases {
            return Err(Failure::new(
                crate::error::EXECUTION,
                format!("database limit of {max_databases} reached"),
            ));
        }
        let staging = CreateStaging::new(dir).map_err(Failure::store)?;
        let staged = staging.path().join("world.kala");
        {
            let world = World::create(&staged, kala_core::Schema::new())
                .map_err(|e| crate::write::store_error(e, false))?;
            drop(world);
        }
        std::fs::File::open(&staged)
            .and_then(|f| f.sync_all())
            .map_err(Failure::store)?;
        match publish_new_file(&staged, &target) {
            Ok(()) => {}
            Err(PublishError::AlreadyExists) if if_not_exists => {
                let _ = self.discovery.refresh_now();
                return Ok(false);
            }
            Err(PublishError::AlreadyExists) => {
                return Err(Failure::new(
                    DATABASE_EXISTS,
                    format!("database {name:?} already exists"),
                ));
            }
            Err(PublishError::Failure(failure)) => return Err(failure),
        }
        sync_dir(dir);
        if !owner.permits_admin(name) && (!owner.permits_read(name) || !owner.permits_write(name)) {
            let account = format!("{}@{}", owner.principal, owner.host);
            let applied = kala_system::system::grant_created_database(
                dir,
                &account,
                name,
                owner.generation,
                busy_timeout,
            );
            if let Err(err) = applied.result {
                let _ = std::fs::remove_file(&target);
                sync_dir(dir);
                return Err(match err {
                    kala_system::system::SystemError::AccountNotFound => Failure::new(
                        crate::error::FORBIDDEN,
                        "this connection's account no longer exists",
                    ),
                    kala_system::system::SystemError::Busy => {
                        Failure::new(crate::write::CONFLICT, err.to_string())
                    }
                    kala_system::system::SystemError::InvalidGrant
                    | kala_system::system::SystemError::ReservedSystem => {
                        Failure::new(crate::error::INVALID, err.to_string())
                    }
                    other => Failure::store(other),
                });
            }
        }
        self.discovery.register_created(name, target);
        Ok(true)
    }
    /// The database's reader snapshot slot. A poisoned mutex (a session
    /// thread panicked while it held the slot or a reload) is recovered as
    /// [`Registry::lock_writer`] recovers the writer: the cached snapshot is
    /// discarded and the next read reloads it from the log, instead of the
    /// database refusing reads until the server restarts.
    fn lock_cached(db: &Database) -> std::sync::MutexGuard<'_, Option<(Stamp, Arc<World>)>> {
        db.cached.lock().unwrap_or_else(|poisoned| {
            let mut lock = poisoned.into_inner();
            *lock = None;
            db.cached.clear_poison();
            lock
        })
    }
    pub fn get(&self, requested: Option<&str>) -> Result<(String, Arc<World>), Failure> {
        let name = self.name(requested)?;
        let db = self.database(name)?;
        Ok((name.into(), self.load(name, &db)?))
    }

    /// The refusal of a world added while the server ran whose tail is
    /// incomplete (see [`Database::verified`]). The code is one drivers
    /// retry: if the file is still being copied, a managed transaction
    /// succeeds once the copy is done.
    fn incomplete(name: &str) -> Failure {
        Failure::new(
            crate::write::LOCK,
            format!(
                "world {name} was added while the server ran and its last transaction is incomplete; if it is still being copied, retry when the copy is done; otherwise restart the server or repair it with the CLI"
            ),
        )
    }

    /// The current reader snapshot of `db`, replayed from the file if the
    /// cached one is not of the file as it is now.
    ///
    /// This is also where a world added while the server ran is verified:
    /// the read-only open cuts nothing and reports what a writer would
    /// cut. If that is anything, the world is refused; if nothing, it is
    /// verified for good and the snapshot serves readers as usual, so
    /// verification by itself never costs a reader a replay.
    fn load(&self, name: &str, db: &Database) -> Result<Arc<World>, Failure> {
        let lock = || Self::lock_cached(db);
        // Take the stamp BEFORE loading: a commit after this observation
        // changes the stamp again and forces another refresh, so a snapshot
        // is never labelled with a newer stamp than its own.
        let stamp = stamp(&db.path)?;
        if let Some((s, world)) = lock().as_ref()
            && *s == stamp
        {
            return Ok(Arc::clone(world));
        }
        // Single-flight: one thread replays, the others wait for it and then
        // find the fresh snapshot. Queries whose stamp matches (above) never
        // wait behind a reload.
        let _loading = db.loading.lock().unwrap_or_else(|poisoned| {
            // A reload panicked: whatever it left is not trusted either.
            let lock = poisoned.into_inner();
            *Self::lock_cached(db) = None;
            db.loading.clear_poison();
            lock
        });
        let stamp = self::stamp(&db.path)?;
        if let Some((s, world)) = lock().as_ref()
            && *s == stamp
        {
            return Ok(Arc::clone(world));
        }
        let verified = db.verified.load(Ordering::Acquire);
        let seen_incomplete = || db.incomplete.lock().unwrap_or_else(|e| e.into_inner());
        if !verified && seen_incomplete().as_ref() == Some(&stamp) {
            // Nothing was written to the file since the last look.
            return Err(Self::incomplete(name));
        }
        db.reader_opens.fetch_add(1, Ordering::Relaxed);
        // A fresh authentication decision needs settled account grants.
        let opened = if name == "system" {
            World::open_snapshot(&db.path, kala_core::log::DEFAULT_BUSY_TIMEOUT)
        } else {
            World::open_read_only(&db.path)
        };
        let world = Arc::new(opened.map_err(Failure::store)?);
        // Content, not a filename, identifies privileged worlds. A renamed
        // system file must never become readable using an ordinary read grant.
        if crate::system::is_system(&world) != (name == "system") {
            return Err(Failure::store("reserved system database marker mismatch"));
        }
        if !verified {
            let recovery = world.recovery();
            if let Some(cause) = recovery.cause {
                logln!(
                    "event=bolt_database_incomplete db={name} cause={cause:?} bytes={}",
                    recovery.bytes_cut
                );
                *seen_incomplete() = Some(stamp);
                return Err(Self::incomplete(name));
            }
            *seen_incomplete() = None;
            db.verified.store(true, Ordering::Release);
        }
        logln!(
            "event=bolt_database_loaded db={name} canon={}",
            world.latest_tx().0
        );
        // Unlocking after a slow sync does not change the stamp. Cache only
        // snapshots that account for all the stamped bytes.
        if world
            .chain_tip()
            .is_some_and(|tip| tip.end.checked_add(world.recovery().bytes_cut) == Some(stamp.len))
        {
            *lock() = Some((stamp, Arc::clone(&world)));
        }
        Ok(world)
    }
}

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

/// Private `0o700` staging directory inside the data directory, removed on drop.
struct CreateStaging(PathBuf);

impl CreateStaging {
    fn new(parent: &Path) -> io::Result<Self> {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        for _ in 0..64 {
            let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".kala-create-{}-{seq}", std::process::id()));
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique database staging directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for CreateStaging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

enum PublishError {
    AlreadyExists,
    Failure(Failure),
}

fn publish_new_file(staged: &Path, target: &Path) -> Result<(), PublishError> {
    match std::fs::hard_link(staged, target) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(PublishError::AlreadyExists),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::CrossesDevices | io::ErrorKind::Unsupported
            ) =>
        {
            let mut src = std::fs::File::open(staged)
                .map_err(|e| PublishError::Failure(Failure::store(e)))?;
            let mut dst = match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target)
            {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(PublishError::AlreadyExists);
                }
                Err(e) => return Err(PublishError::Failure(Failure::store(e))),
            };
            if let Err(e) = io::copy(&mut src, &mut dst).and_then(|_| dst.sync_all()) {
                let _ = std::fs::remove_file(target);
                return Err(PublishError::Failure(Failure::store(e)));
            }
            Ok(())
        }
        Err(err) => Err(PublishError::Failure(Failure::store(err))),
    }
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(handle) = std::fs::File::open(dir) {
        let _ = handle.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn registry() -> (tempfile::TempDir, Registry) {
        let dir = tempfile::tempdir().unwrap();
        let fixture = include_str!("../../kala-core/tests/fixtures/varrow.yaml");
        drop(kala_fixture::load_fixture_to(fixture, &dir.path().join("varrow.kala")).unwrap());
        let registry = Registry::open(dir.path(), None, SystemDb::Skip).unwrap();
        (dir, registry)
    }

    /// The directory's file names and the bytes of `world`: what a refused
    /// request must leave exactly as it was (no cut, no quarantine file).
    fn on_disk(dir: &Path, world: &str) -> (Vec<OsString>, Vec<u8>) {
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        files.sort();
        (files, std::fs::read(dir.join(world)).unwrap())
    }

    fn commit_alias(registry: &Registry, db: &str, alias: &str) -> Result<u64, Failure> {
        registry.write(db, Duration::from_secs(1), 0, |world| {
            let greg = world.entity_by_handle("greg").unwrap();
            let mut tx = world.begin();
            tx.assert(
                greg,
                "alias",
                kala_core::Value::Str(alias.into()),
                Some(kala_core::Tick(300)),
            )
            .unwrap();
            Ok(tx.commit().unwrap().tx.0)
        })
    }

    #[test]
    fn a_cold_reader_under_a_held_lock_refreshes_after_release() {
        let (dir, registry) = registry();
        let path = dir.path().join("varrow.kala");
        let latest = World::open(&path).unwrap().latest_tx();
        let held = std::fs::File::open(&path).unwrap();
        held.try_lock().unwrap();
        let (_, lagging) = registry.get(Some("varrow")).unwrap();
        assert!(lagging.latest_tx() < latest);
        drop(held);
        let current = registry
            .at_least("varrow", latest.0, Duration::ZERO)
            .unwrap();
        assert_eq!(current.latest_tx(), latest);
        assert!(Arc::ptr_eq(
            &current,
            &registry.get(Some("varrow")).unwrap().1
        ));
    }

    #[test]
    fn checkpoint_reuses_only_a_current_serving_snapshot() {
        let (_dir, registry) = registry();
        let db = registry.database("varrow").unwrap();
        assert!(db.checkpoint_snapshot().is_none());
        let (_, serving) = registry.get(Some("varrow")).unwrap();
        assert!(Arc::ptr_eq(&serving, &db.checkpoint_snapshot().unwrap()));
        commit_alias(&registry, "varrow", "new alias").unwrap();
        assert!(db.checkpoint_snapshot().is_none());
        let (_, current) = registry.get(Some("varrow")).unwrap();
        assert!(Arc::ptr_eq(&current, &db.checkpoint_snapshot().unwrap()));
    }

    #[test]
    fn a_world_still_being_copied_in_is_refused_and_left_untouched() {
        let (dir, registry) = registry();
        let complete = std::fs::read(dir.path().join("varrow.kala")).unwrap();
        let committed = registry.get(Some("varrow")).unwrap().1.latest_tx().0;
        let path = dir.path().join("new.kala");
        let busy = Duration::from_secs(1);
        let refused = |result: Result<(), Failure>| {
            let failure = result.unwrap_err();
            assert_eq!(failure.code, crate::write::LOCK);
            assert_eq!(
                failure.message,
                "world new was added while the server ran and its last transaction is incomplete; if it is still being copied, retry when the copy is done; otherwise restart the server or repair it with the CLI"
            );
            assert!(!failure.handle_lost);
        };
        // `cp` has written all but the end of the last transaction (a torn
        // tail), then all of it with one byte still wrong (a damaged one).
        let mut damaged = complete.clone();
        *damaged.iter_mut().nth_back(40).unwrap() ^= 0xff;
        for (copied, replays) in [(&complete[..complete.len() - 7], 1), (&damaged[..], 2)] {
            std::fs::write(&path, copied).unwrap();
            let before = on_disk(dir.path(), "new.kala");
            refused(registry.get(Some("new")).map(drop));
            refused(commit_alias(&registry, "new", "Cut").map(drop));
            refused(registry.open_writer("new", busy).map(drop));
            refused(registry.at_least("new", 0, busy).map(drop));
            assert_eq!(on_disk(dir.path(), "new.kala"), before);
            // One look per state of the file, not one replay per request.
            assert_eq!(registry.opens("new"), (replays, 0));
        }
        // The copy is done: the world is served, and stays served.
        std::fs::write(&path, &complete).unwrap();
        assert_eq!(
            registry.get(Some("new")).unwrap().1.latest_tx().0,
            committed
        );
        assert_eq!(
            commit_alias(&registry, "new", "Kept").unwrap(),
            committed + 1
        );
        assert_eq!(registry.opens("new"), (3, 1));
        // From here on it is an ordinary world: a tail torn later (a writer
        // that crashed) is cut by the next commit, as for any other.
        let mut torn = std::fs::read(&path).unwrap();
        torn.extend_from_slice(&complete[complete.len() - 30..complete.len() - 7]);
        std::fs::write(&path, &torn).unwrap();
        registry.get(Some("new")).unwrap();
        assert_eq!(
            commit_alias(&registry, "new", "After").unwrap(),
            committed + 2
        );
    }

    #[test]
    fn a_complete_world_added_at_runtime_costs_a_write_one_extra_replay() {
        let (dir, registry) = registry();
        std::fs::copy(dir.path().join("varrow.kala"), dir.path().join("new.kala")).unwrap();
        commit_alias(&registry, "new", "One").unwrap();
        // The look that found its tail complete, and the writable handle.
        assert_eq!(registry.opens("new"), (1, 1));
        commit_alias(&registry, "new", "Two").unwrap();
        registry.open_writer("new", Duration::from_secs(1)).unwrap();
        assert_eq!(registry.opens("new"), (1, 2));
    }

    #[test]
    fn a_world_found_at_startup_with_a_torn_tail_is_served_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("varrow.kala");
        let fixture = include_str!("../../kala-core/tests/fixtures/varrow.yaml");
        drop(kala_fixture::load_fixture_to(fixture, &path).unwrap());
        let complete = std::fs::read(&path).unwrap();
        let mut torn = complete.clone();
        torn.extend_from_slice(&complete[complete.len() - 30..complete.len() - 7]);
        std::fs::write(&path, &torn).unwrap();
        let registry = Registry::open(dir.path(), None, SystemDb::Skip).unwrap();
        let committed = registry.get(Some("varrow")).unwrap().1.latest_tx().0;
        // A write never costs a startup world a look first.
        assert_eq!(
            commit_alias(&registry, "varrow", "One").unwrap(),
            committed + 1
        );
        assert_eq!(registry.opens("varrow"), (1, 1));
        assert!(std::fs::read(&path).unwrap().starts_with(&complete));
        assert_eq!(
            on_disk(dir.path(), "varrow.kala").0.len(),
            2,
            "a quarantine file"
        );
    }

    #[test]
    fn discovery_never_registers_the_reserved_name_without_accounts() {
        let (dir, registry) = registry();
        std::fs::write(dir.path().join("system.kala"), []).unwrap();
        std::fs::copy(dir.path().join("varrow.kala"), dir.path().join("new.kala")).unwrap();
        registry.require("new").unwrap();
        assert_eq!(registry.require("system").unwrap_err().code, DATABASE);
    }

    #[test]
    fn a_poisoned_writer_mutex_is_recovered_by_reopening_the_writer() {
        let (_dir, registry) = registry();
        let busy = Duration::from_secs(1);
        registry.write("varrow", busy, 0, |_| Ok(())).unwrap();
        let panicked = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    registry.write("varrow", busy, 0, |_| -> Result<(), Failure> {
                        panic!("a session thread panicked while holding the writer")
                    })
                })
                .join()
        });
        assert!(panicked.is_err());
        assert!(
            registry
                .discovery
                .known("varrow")
                .unwrap()
                .writer
                .is_poisoned()
        );
        // The handle the panic interrupted is discarded, not trusted; the
        // next write rebuilds one from the log and the database stays
        // writable without a restart.
        let tx = registry
            .write("varrow", busy, 0, |world| {
                let greg = world.entity_by_handle("greg").unwrap();
                let mut tx = world.begin();
                tx.assert(
                    greg,
                    "alias",
                    kala_core::Value::Str("After the panic".into()),
                    Some(kala_core::Tick(300)),
                )
                .unwrap();
                Ok(tx.commit().unwrap().tx)
            })
            .unwrap();
        assert_eq!(registry.opens("varrow").1, 2);
        assert!(
            !registry
                .discovery
                .known("varrow")
                .unwrap()
                .writer
                .is_poisoned()
        );
        registry.write("varrow", busy, tx.0, |_| Ok(())).unwrap();
        assert_eq!(registry.opens("varrow").1, 2);
    }

    #[test]
    fn poisoned_reader_mutexes_are_recovered_by_reloading_the_snapshot() {
        let (_dir, registry) = registry();
        registry.get(Some("varrow")).unwrap();
        assert_eq!(registry.opens("varrow").0, 1);
        let db = &registry.discovery.known("varrow").unwrap();
        // A session thread panics while it holds each of the reader's
        // mutexes (a reload, and the snapshot slot).
        for poison_cached in [false, true] {
            let panicked = std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let _loading = (!poison_cached).then(|| db.loading.lock().unwrap());
                        let _cached = poison_cached.then(|| db.cached.lock().unwrap());
                        panic!("a session thread panicked while holding a reader mutex")
                    })
                    .join()
            });
            assert!(panicked.is_err());
        }
        assert!(db.cached.is_poisoned() && db.loading.is_poisoned());
        // The snapshot the panic may have interrupted is discarded, not
        // trusted: the next read reloads it from the log, and the database
        // stays readable without a restart.
        let (_, world) = registry.get(Some("varrow")).unwrap();
        assert!(world.entity_by_handle("greg").is_some());
        assert_eq!(registry.opens("varrow").0, 2);
        assert!(!db.cached.is_poisoned() && !db.loading.is_poisoned());
        // Recovered once: later reads share the reloaded snapshot.
        registry.get(Some("varrow")).unwrap();
        registry
            .at_least("varrow", 0, Duration::from_secs(1))
            .unwrap();
        assert_eq!(registry.opens("varrow").0, 2);
    }

    #[test]
    fn the_write_path_gets_a_current_snapshot_without_ever_replaying_the_log() {
        let (_dir, registry) = registry();
        let busy = Duration::from_secs(1);
        let commit = |alias: &str| {
            registry
                .write("varrow", busy, 0, |world| {
                    let greg = world.entity_by_handle("greg").unwrap();
                    let mut tx = world.begin();
                    tx.assert(
                        greg,
                        "alias",
                        kala_core::Value::Str(alias.into()),
                        Some(kala_core::Tick(300)),
                    )
                    .unwrap();
                    Ok(tx.commit().unwrap().tx.0)
                })
                .unwrap()
        };
        // Nothing cached: nothing is loaded for a write.
        assert!(registry.cached_at_least("varrow", 0).unwrap().is_none());
        assert_eq!(registry.opens("varrow").0, 0);
        // A reader loaded it and it is current.
        let (_, held) = registry.get(Some("varrow")).unwrap();
        let loaded = held.latest_tx().0;
        let current = registry.cached_at_least("varrow", 0).unwrap().unwrap();
        assert!(Arc::ptr_eq(&current, &held));
        // A bookmark it hasn't reached is the writer's to wait for.
        assert!(
            registry
                .cached_at_least("varrow", loaded + 1)
                .unwrap()
                .is_none()
        );
        drop(current);
        // Behind the file while a query still reads it: left alone.
        let first = commit("One");
        assert!(registry.cached_at_least("varrow", 0).unwrap().is_none());
        assert_eq!(held.latest_tx().0, loaded);
        drop(held);
        let original = std::fs::read(&registry.discovery.known("varrow").unwrap().path).unwrap();
        // Behind the file and unused: the log's tail is applied to it.
        let second = commit("Two");
        assert!(second > first);
        let caught_up = registry.cached_at_least("varrow", second).unwrap().unwrap();
        assert_eq!(caught_up.latest_tx().0, second);
        // And that is the snapshot readers get, with no reload.
        let (_, read) = registry.get(Some("varrow")).unwrap();
        assert!(Arc::ptr_eq(&read, &caught_up));
        assert_eq!(registry.opens("varrow").0, 1);
        // A log that is no longer the one the snapshot applied drops it:
        // the write path loads nothing, the next reader replays.
        drop((read, caught_up));
        std::fs::write(
            &registry.discovery.known("varrow").unwrap().path,
            &original[..],
        )
        .unwrap();
        assert!(registry.cached_at_least("varrow", 0).unwrap().is_none());
        assert_eq!(registry.opens("varrow").0, 1);
        let (_, reloaded) = registry.get(Some("varrow")).unwrap();
        assert_eq!(reloaded.latest_tx().0, first);
        assert_eq!(registry.opens("varrow").0, 2);
    }

    #[test]
    fn a_catch_up_that_could_not_read_the_tail_never_labels_the_snapshot_current() {
        // A commit is in the file but its writer still holds the lock (its
        // fsync is in flight), so the cached snapshot's catch-up applies
        // nothing. The snapshot must not then be cached under the file's
        // stamp: the stamp doesn't change when the lock is released, and
        // every later reader would be handed the older world as current.
        let (_dir, registry) = registry();
        let (_, held) = registry.get(Some("varrow")).unwrap();
        let loaded = held.latest_tx().0;
        drop(held);
        let committed = registry
            .write("varrow", Duration::from_secs(1), 0, |world| {
                let greg = world.entity_by_handle("greg").unwrap();
                let mut tx = world.begin();
                tx.assert(
                    greg,
                    "alias",
                    kala_core::Value::Str("One".into()),
                    Some(kala_core::Tick(300)),
                )
                .unwrap();
                Ok(tx.commit().unwrap().tx.0)
            })
            .unwrap();
        assert!(committed > loaded);
        let writer =
            std::fs::File::open(&registry.discovery.known("varrow").unwrap().path).unwrap();
        writer.lock().unwrap();
        assert!(registry.cached_at_least("varrow", 0).unwrap().is_none());
        writer.unlock().unwrap();
        let (_, read) = registry.get(Some("varrow")).unwrap();
        assert_eq!(
            read.latest_tx().0,
            committed,
            "a reader was handed a snapshot older than the file it is labelled with"
        );
    }

    #[test]
    fn only_errors_that_break_the_handle_drop_the_cached_writer() {
        use kala_core::Error;
        for (error, lost) in [
            (Error::LogDiverged, true),
            (Error::Corrupt("x".into()), true),
            (Error::BadMagic, true),
            (Error::UnsupportedVersion(9), true),
            (Error::RecoveryUnacknowledged, true),
            (Error::WorldLocked, false),
            (Error::TransactionAborted, false),
            (Error::DuplicateHandle("greg".into()), false),
            (Error::UnknownAttribute("nope".into()), false),
        ] {
            assert_eq!(error.is_fatal_to_handle(), lost, "{error:?}");
            let (_dir, registry) = registry();
            let busy = Duration::from_secs(1);
            let failed = registry.write("varrow", busy, 0, |_| -> Result<(), Failure> {
                Err(crate::write::store_error(error.clone(), true))
            });
            assert!(failed.is_err());
            registry.write("varrow", busy, 0, |_| Ok(())).unwrap();
            assert_eq!(
                registry.opens("varrow").1,
                1 + usize::from(lost),
                "{error:?}"
            );
        }
    }
}

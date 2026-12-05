//! On-demand database discovery and lazily cached, committed read-only snapshots.
use crate::error::{DATABASE, Failure, escape};
use crate::log::logln;
use kala_core::World;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
struct Database {
    path: PathBuf,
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
type DatabaseMap = BTreeMap<String, Arc<Database>>;

/// A metadata query can walk one consistent set of names without holding a lock.
pub(crate) struct DatabaseNames(Arc<DatabaseMap>);

impl DatabaseNames {
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

/// One directory entry as a scan sees it. A seam: tests list entries whose
/// reads fail, which a real directory does only under I/O errors.
trait Listed {
    fn file_name(&self) -> OsString;
    fn path(&self) -> PathBuf;
    /// Whether it is a regular file (a symlink is not: it is never followed).
    fn is_file(&self) -> io::Result<bool>;
}

impl Listed for std::fs::DirEntry {
    fn file_name(&self) -> OsString {
        self.file_name()
    }
    fn path(&self) -> PathBuf {
        self.path()
    }
    fn is_file(&self) -> io::Result<bool> {
        Ok(self.file_type()?.is_file())
    }
}

/// After this many entries the listing itself failed at, a pass stops
/// asking it for more (an iterator that failed forever would never end).
const MAX_BROKEN_ENTRIES: usize = 16;

/// The directory is listed at most once in this long, whoever asks.
const WINDOW: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Discovery {
    /// When the last listing `(started, finished)`. The window runs from
    /// its end; its start tells a lookup whether the listing is newer than
    /// the request (a world created before the request is then in it).
    last: Option<(Instant, Instant)>,
    /// Names in the directory that are not served, each logged once while
    /// it stays there: only names the last complete listing held.
    skipped: HashSet<OsString>,
}

pub(crate) struct Registry {
    directory: PathBuf,
    system: SystemDb,
    databases: RwLock<Arc<DatabaseMap>>,
    discovery: Mutex<Discovery>,
    #[cfg(test)]
    listings: AtomicUsize,
    default: Option<String>,
    write_transactions: Arc<Mutex<WriteSlots>>,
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
        let db = self.known(name).expect("registered test database");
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
        let result = f(cached.as_mut().ok_or_else(Failure::invalid)?);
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
        self.known("system").map(|db| stamp(&db.path))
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
        let mut registry = Self {
            directory: directory.to_owned(),
            system,
            databases: RwLock::default(),
            discovery: Mutex::default(),
            #[cfg(test)]
            listings: AtomicUsize::new(0),
            default: None,
            write_transactions: Arc::default(),
            acknowledge_recovery: false,
        };
        // Startup doesn't consume the first client-triggered rescan.
        registry.scan(
            &mut registry.discovery.lock().unwrap_or_else(|e| e.into_inner()),
            true,
        )?;
        let names = registry.snapshot();
        if default.as_ref().is_some_and(|d| !names.contains_key(d)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "default database is not a registered world",
            ));
        }
        let mut users = names.keys().filter(|name| name.as_str() != "system");
        registry.default = default.or_else(|| {
            let first = users.next()?;
            users.next().is_none().then(|| first.clone())
        });
        Ok(registry)
    }

    fn snapshot(&self) -> Arc<DatabaseMap> {
        Arc::clone(&self.databases.read().unwrap_or_else(|e| e.into_inner()))
    }

    fn known(&self, name: &str) -> Option<Arc<Database>> {
        self.databases
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    /// Only the scanner takes the discovery mutex. Directory I/O and building
    /// the updated map both happen outside the lock used by ordinary lookups.
    ///
    /// `startup`: the worlds found are the ones the server starts with,
    /// trusted to be whole files. Any found later are unverified at first
    /// (see [`Database::verified`]).
    fn scan(&self, discovery: &mut Discovery, startup: bool) -> io::Result<()> {
        #[cfg(test)]
        self.listings.fetch_add(1, Ordering::Relaxed);
        self.register(discovery, std::fs::read_dir(&self.directory)?, startup)
    }

    /// Registers the worlds among one listing's `entries`.
    ///
    /// An entry that can't be read (the listing fails at it, or its file
    /// type can't be told) is left out of this pass and looked at again by
    /// the next one; the worlds listed before and after it are registered
    /// all the same. One log line per pass says how many were left out.
    /// The `startup` listing is the exception: it fails with the first such
    /// error instead, as it always has.
    fn register<E: Listed>(
        &self,
        discovery: &mut Discovery,
        entries: impl Iterator<Item = io::Result<E>>,
        startup: bool,
    ) -> io::Result<()> {
        let mut names = self.snapshot();
        let mut added = 0;
        let mut unreadable = 0;
        let mut first_error = None;
        let mut failed = |error: io::Error| {
            unreadable += 1;
            first_error.get_or_insert(error);
        };
        let mut broken = 0;
        // The skipped names this listing still holds.
        let mut present = HashSet::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    failed(error);
                    // A listing that keeps failing has nothing more to give.
                    broken += 1;
                    if broken == MAX_BROKEN_ENTRIES {
                        break;
                    }
                    continue;
                }
            };
            let file = entry.file_name();
            let name = file.to_str().and_then(|file| file.strip_suffix(".kala"));
            if self.system == SystemDb::Skip && name == Some("system") {
                // Skip by name, even before reading the file type.
                present.insert(file.clone());
                if discovery.skipped.insert(file) {
                    logln!(
                        "kala serve: skipping system.kala: the system database is never served without account authentication"
                    );
                }
                continue;
            }
            if let Some(name) = name.filter(|n| kala_system::valid_database_name(n)) {
                if names.contains_key(name) {
                    continue;
                }
                let is_file = match entry.is_file() {
                    Ok(is_file) => is_file,
                    Err(error) => {
                        failed(error);
                        continue;
                    }
                };
                if is_file {
                    Arc::make_mut(&mut names).insert(
                        name.to_owned(),
                        Arc::new(Database {
                            path: entry.path(),
                            cached: Mutex::new(None),
                            loading: Mutex::new(()),
                            writer: Mutex::new(None),
                            reader_opens: AtomicUsize::new(0),
                            writer_opens: AtomicUsize::new(0),
                            verified: AtomicBool::new(startup),
                            incomplete: Mutex::new(None),
                        }),
                    );
                    added += 1;
                    continue;
                }
            }
            if discovery.skipped.insert(file.clone()) {
                logln!(
                    "event=bolt_database_skipped name={:?}",
                    escape(&file.to_string_lossy())
                );
            }
            present.insert(file);
        }
        if first_error.is_none() {
            // A complete listing: forget the names that are gone, so the
            // set is never larger than the directory. (One that comes back
            // is logged again.) An incomplete listing can't tell which
            // names are gone, and forgets none.
            discovery.skipped = present;
        }
        if added > 0 {
            // Destroying the old map can free every key. Release the write
            // guard first so known-name lookups don't wait for that work.
            std::mem::swap(
                &mut *self.databases.write().unwrap_or_else(|e| e.into_inner()),
                &mut names,
            );
            logln!("event=bolt_databases_discovered count={added}");
        }
        if let Some(error) = first_error {
            if startup {
                // The server never starts on a list it knows is incomplete:
                // a world left out would be found later as one "added while
                // the server ran", and an implicit default could be chosen
                // from the worlds that happened to be readable.
                return Err(error);
            }
            logln!(
                "event=bolt_discovery_entries_unreadable count={unreadable} first={:?}",
                escape(&error.to_string())
            );
        }
        Ok(())
    }

    /// Lists the directory again, unless that is not due: it was listed
    /// within the last [`WINDOW`] (then this returns how long is left of
    /// it), or a listing started at or after `since` (then that listing
    /// already answers the caller, and this returns `None` at once).
    ///
    /// A listing that fails (the directory can't be read just now) is
    /// logged and changes nothing: the worlds already registered are in
    /// memory and keep being served, and callers answer from them.
    fn rescan(&self, since: Option<Instant>) -> Option<Duration> {
        let mut discovery = self.discovery.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((started, finished)) = discovery.last {
            if since.is_some_and(|since| started >= since) {
                return None;
            }
            let left = WINDOW.saturating_sub(finished.elapsed());
            if !left.is_zero() {
                return Some(left);
            }
        }
        let started = Instant::now();
        if let Err(error) = self.scan(&mut discovery, false) {
            logln!(
                "event=bolt_discovery_failed detail={:?}",
                escape(&error.to_string())
            );
        }
        // A directory I/O error consumes the same budget as a successful scan.
        discovery.last = Some((started, Instant::now()));
        None
    }

    /// A lookup of a name that isn't registered needs a listing made after
    /// the request arrived: the world may have been created a moment ago,
    /// and "not found" from an older listing would be a fatal error for a
    /// database that exists. Inside the window it therefore waits for the
    /// window to end (at most [`WINDOW`], holding no lock) and then lists,
    /// or finds that another session did: any number of concurrent misses
    /// share that one listing, so the directory is still listed at most
    /// once per window.
    fn database(&self, name: &str) -> Result<Arc<Database>, Failure> {
        if let Some(db) = self.known(name) {
            return Ok(db);
        }
        // No listing can register these, so none is waited for.
        if !kala_system::valid_database_name(name)
            || (self.system == SystemDb::Skip && name == "system")
        {
            return Err(Failure::new(
                DATABASE,
                format!("database {name:?} was not found"),
            ));
        }
        let arrived = Instant::now();
        // After one wait the window has passed, so the second look lists
        // (or another session has); the bound is for a clock that says
        // otherwise.
        for _ in 0..3 {
            let wait = self.rescan(Some(arrived));
            if let Some(db) = self.known(name) {
                return Ok(db);
            }
            match wait {
                Some(left) => std::thread::sleep(left),
                None => break,
            }
        }
        Err(Failure::new(
            DATABASE,
            format!("database {name:?} was not found"),
        ))
    }
    /// Resolve the name before loading a world, so authorization precedes I/O.
    pub fn name<'a>(&'a self, requested: Option<&'a str>) -> Result<&'a str, Failure> {
        requested
            .or(self.default.as_deref())
            .ok_or_else(|| Failure::new(DATABASE, "no default database; specify a database name"))
    }
    pub(crate) fn serves_system(&self) -> bool {
        matches!(self.system, SystemDb::Serve)
    }

    pub(crate) fn checkpoint_paths(&self) -> Vec<PathBuf> {
        self.snapshot().values().map(|db| db.path.clone()).collect()
    }

    /// Registry names only: does not open any world. Inside the listing
    /// window, or if the directory can't be listed, these are the worlds
    /// registered so far; it never waits.
    pub fn names(&self) -> DatabaseNames {
        self.rescan(None);
        DatabaseNames(self.snapshot())
    }
    pub fn default_name(&self) -> Option<&str> {
        self.default.as_deref()
    }
    pub fn require(&self, name: &str) -> Result<(), Failure> {
        self.database(name).map(drop)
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
        let world = Arc::new(World::open_read_only(&db.path).map_err(Failure::store)?);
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
        *lock() = Some((stamp, Arc::clone(&world)));
        Ok(world)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> (tempfile::TempDir, Registry) {
        let dir = tempfile::tempdir().unwrap();
        let fixture = include_str!("../../kala-core/tests/fixtures/varrow.yaml");
        drop(kala_fixture::load_fixture_to(fixture, &dir.path().join("varrow.kala")).unwrap());
        let registry = Registry::open(dir.path(), None, SystemDb::Skip).unwrap();
        (dir, registry)
    }

    #[test]
    fn discovery_shares_a_listing_window_between_misses_and_database_lists() {
        let (dir, registry) = registry();
        let listings = || registry.listings.load(Ordering::Relaxed);
        assert_eq!(listings(), 1);
        registry.require("varrow").unwrap();
        assert_eq!(listings(), 1);

        registry.require("missing").unwrap_err();
        assert_eq!(listings(), 2);
        let listed = Instant::now();

        // Inside the window SHOW DATABASES answers from the registered
        // worlds: no listing and no waiting.
        std::fs::copy(dir.path().join("varrow.kala"), dir.path().join("new.kala")).unwrap();
        for _ in 0..64 {
            assert_eq!(registry.names().iter().collect::<Vec<_>>(), ["varrow"]);
        }
        assert_eq!(listings(), 2);
        assert!(listed.elapsed() < WINDOW, "the window passed: rerun");

        // Lookups of unknown names wait for the window to end instead of
        // answering from a listing older than the request, and all of them
        // share the one listing that follows.
        std::thread::scope(|scope| {
            for i in 0..64 {
                let registry = &registry;
                scope.spawn(move || {
                    assert_eq!(
                        registry.require(&format!("missing_{i}")).unwrap_err().code,
                        DATABASE
                    );
                });
            }
            scope.spawn(|| registry.require("new").unwrap());
        });
        assert!(listed.elapsed() >= WINDOW);
        assert_eq!(listings(), 3);
    }

    #[test]
    fn a_world_created_right_after_a_listing_is_found_by_a_single_lookup() {
        let (dir, registry) = registry();
        // Another session (a tool polling SHOW DATABASES) has just listed.
        registry.require("missing").unwrap_err();
        registry.names();
        let listings = registry.listings.load(Ordering::Relaxed);
        std::fs::copy(dir.path().join("varrow.kala"), dir.path().join("new.kala")).unwrap();
        let asked = Instant::now();
        registry.require("new").unwrap();
        assert!(asked.elapsed() <= WINDOW + Duration::from_millis(500));
        assert_eq!(registry.listings.load(Ordering::Relaxed), listings + 1);
    }

    /// A listed entry for [`Registry::register`]: `kind` is what reading
    /// its file type gives.
    struct Entry(PathBuf, io::Result<bool>);

    impl Listed for Entry {
        fn file_name(&self) -> OsString {
            self.0.file_name().unwrap().to_owned()
        }
        fn path(&self) -> PathBuf {
            self.0.clone()
        }
        fn is_file(&self) -> io::Result<bool> {
            match &self.1 {
                Ok(is_file) => Ok(*is_file),
                Err(error) => Err(io::Error::from(error.kind())),
            }
        }
    }

    #[test]
    fn a_listing_registers_every_world_around_entries_that_cannot_be_read() {
        let (dir, registry) = registry();
        let world = |name: &str| {
            let path = dir.path().join(format!("{name}.kala"));
            std::fs::copy(dir.path().join("varrow.kala"), &path).unwrap();
            path
        };
        let failed = || io::Error::from(io::ErrorKind::PermissionDenied);
        let entries = vec![
            Ok(Entry(world("before"), Ok(true))),
            Err(failed()),
            Ok(Entry(world("unreadable"), Err(failed()))),
            Ok(Entry(world("after"), Ok(true))),
        ];
        let mut discovery = Discovery::default();
        registry
            .register(&mut discovery, entries.into_iter(), false)
            .unwrap();
        let names = DatabaseNames(registry.snapshot());
        assert_eq!(
            names.iter().collect::<Vec<_>>(),
            ["after", "before", "varrow"]
        );
        // The entry whose type could not be read was not judged: it is
        // neither registered nor remembered as "not a world", so the next
        // listing looks at it again.
        assert!(discovery.skipped.is_empty());
    }

    #[test]
    fn a_startup_listing_fails_on_an_entry_it_cannot_read() {
        let (dir, registry) = registry();
        let failed = || io::Error::from(io::ErrorKind::PermissionDenied);
        let unreadable = || {
            let entry = Entry(dir.path().join("other.kala"), Err(failed()));
            [Ok(entry)].into_iter()
        };
        // A server must not start with a world missing from its list: the
        // world would be found later as one "added while the server ran",
        // and an implicit default could be chosen from an incomplete list.
        let mut discovery = Discovery::default();
        let error = registry
            .register(&mut discovery, unreadable(), true)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let broken = [Err::<Entry, _>(failed())].into_iter();
        registry.register(&mut discovery, broken, true).unwrap_err();
        // A listing made for a client still tolerates it.
        registry
            .register(&mut discovery, unreadable(), false)
            .unwrap();
    }

    #[test]
    fn a_name_no_world_file_can_have_is_not_found_without_waiting_or_listing() {
        let (_dir, registry) = registry();
        // Opens the window: a miss inside it would wait for it to end.
        registry.require("missing").unwrap_err();
        let listings = registry.listings.load(Ordering::Relaxed);
        let asked = Instant::now();
        for name in ["Not A Name", "", "a.b", "system"] {
            assert_eq!(registry.require(name).unwrap_err().code, DATABASE);
        }
        assert!(asked.elapsed() < WINDOW / 2, "{:?}", asked.elapsed());
        assert_eq!(registry.listings.load(Ordering::Relaxed), listings);
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_be_listed_is_answered_from_the_known_worlds() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, registry) = registry();
        let mode = |mode| {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o000);
        let listable = std::fs::read_dir(dir.path()).is_ok();
        let names: Vec<_> = registry.names().iter().map(str::to_owned).collect();
        registry.discovery.lock().unwrap().last = None;
        let missing = registry.require("missing").map_err(|failure| failure.code);
        mode(0o700);
        if listable {
            // Running as root: nothing can be made unreadable this way.
            return;
        }
        assert_eq!(names, ["varrow"]);
        assert_eq!(missing, Err(DATABASE));
        // The next listing works again.
        std::fs::copy(dir.path().join("varrow.kala"), dir.path().join("new.kala")).unwrap();
        registry.discovery.lock().unwrap().last = None;
        registry.require("new").unwrap();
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
    fn skipped_names_are_remembered_only_while_they_stay_in_the_directory() {
        let (dir, registry) = registry();
        let scan = || {
            let mut discovery = registry.discovery.lock().unwrap();
            registry.scan(&mut discovery, false).unwrap();
            let mut skipped: Vec<_> = discovery.skipped.iter().cloned().collect();
            skipped.sort();
            skipped
        };
        std::fs::write(dir.path().join("stays.txt"), []).unwrap();
        for i in 0..100 {
            // A tool's temporary files come and go under ever new names.
            let temporary = dir.path().join(format!("upload-{i}.tmp"));
            std::fs::write(&temporary, []).unwrap();
            assert_eq!(
                scan(),
                [
                    OsString::from("stays.txt"),
                    temporary.file_name().unwrap().into()
                ]
            );
            std::fs::remove_file(temporary).unwrap();
        }
        assert_eq!(scan(), ["stays.txt"]);
        // A listing that left entries out says nothing about what is gone.
        let mut discovery = registry.discovery.lock().unwrap();
        let failed: io::Result<Entry> = Err(io::Error::from(io::ErrorKind::PermissionDenied));
        registry
            .register(&mut discovery, [failed].into_iter(), false)
            .unwrap();
        assert!(
            discovery
                .skipped
                .contains(std::ffi::OsStr::new("stays.txt"))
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
        assert!(registry.known("varrow").unwrap().writer.is_poisoned());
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
        assert!(!registry.known("varrow").unwrap().writer.is_poisoned());
        registry.write("varrow", busy, tx.0, |_| Ok(())).unwrap();
        assert_eq!(registry.opens("varrow").1, 2);
    }

    #[test]
    fn poisoned_reader_mutexes_are_recovered_by_reloading_the_snapshot() {
        let (_dir, registry) = registry();
        registry.get(Some("varrow")).unwrap();
        assert_eq!(registry.opens("varrow").0, 1);
        let db = &registry.known("varrow").unwrap();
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
        let original = std::fs::read(&registry.known("varrow").unwrap().path).unwrap();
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
        std::fs::write(&registry.known("varrow").unwrap().path, &original[..]).unwrap();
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
        let writer = std::fs::File::open(&registry.known("varrow").unwrap().path).unwrap();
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
            assert_eq!(
                crate::write::leaves_handle_unusable(&error),
                lost,
                "{error:?}"
            );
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

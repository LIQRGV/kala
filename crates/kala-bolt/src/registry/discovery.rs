//! Directory scanning and the published map of registered databases.
use super::{Database, SystemDb};
use crate::{error::escape, log::logln};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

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
struct ScanState {
    /// When the last listing `(started, finished)`. The window runs from
    /// its end; its start tells a lookup whether the listing is newer than
    /// the request (a world created before the request is then in it).
    last: Option<(Instant, Instant)>,
    /// Names in the directory that are not served, each logged once while
    /// it stays there: only names the last complete listing held.
    skipped: HashSet<OsString>,
}

/// Discovers files and publishes name lookups independently of the scan lock.
pub(super) struct Discovery {
    directory: PathBuf,
    system: SystemDb,
    databases: RwLock<Arc<DatabaseMap>>,
    scan_state: Mutex<ScanState>,
    #[cfg(test)]
    listings: AtomicUsize,
}

impl Discovery {
    pub(super) fn open(directory: &Path, system: SystemDb) -> io::Result<Self> {
        let discovery = Self {
            directory: directory.to_owned(),
            system,
            databases: RwLock::default(),
            scan_state: Mutex::default(),
            #[cfg(test)]
            listings: AtomicUsize::new(0),
        };
        // Startup doesn't consume the first client-triggered rescan.
        discovery.scan(
            &mut discovery
                .scan_state
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            true,
        )?;
        Ok(discovery)
    }

    pub(super) fn serves_system(&self) -> bool {
        self.system == SystemDb::Serve
    }

    pub(super) fn directory(&self) -> &Path {
        &self.directory
    }

    /// A stable view of the current map without refreshing the directory.
    pub(super) fn registered(&self) -> Arc<DatabaseMap> {
        Arc::clone(&self.databases.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// A lookup of the published map without waiting for a scan.
    pub(super) fn known(&self, name: &str) -> Option<Arc<Database>> {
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
    fn scan(&self, state: &mut ScanState, startup: bool) -> io::Result<()> {
        #[cfg(test)]
        self.listings.fetch_add(1, Ordering::Relaxed);
        self.register(state, std::fs::read_dir(&self.directory)?, startup)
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
        state: &mut ScanState,
        entries: impl Iterator<Item = io::Result<E>>,
        startup: bool,
    ) -> io::Result<()> {
        let mut names = self.registered();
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
                if state.skipped.insert(file) {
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
                        Arc::new(Database::new(entry.path(), startup)),
                    );
                    added += 1;
                    continue;
                }
            }
            if state.skipped.insert(file.clone()) {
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
            state.skipped = present;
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
        let mut state = self.scan_state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((started, finished)) = state.last {
            if since.is_some_and(|since| started >= since) {
                return None;
            }
            let left = WINDOW.saturating_sub(finished.elapsed());
            if !left.is_zero() {
                return Some(left);
            }
        }
        let started = Instant::now();
        if let Err(error) = self.scan(&mut state, false) {
            logln!(
                "event=bolt_discovery_failed detail={:?}",
                escape(&error.to_string())
            );
        }
        // A directory I/O error consumes the same budget as a successful scan.
        state.last = Some((started, Instant::now()));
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
    pub(super) fn lookup(&self, name: &str) -> Option<Arc<Database>> {
        if let Some(db) = self.known(name) {
            return Some(db);
        }
        // No listing can register these, so none is waited for.
        if !kala_system::valid_database_name(name)
            || (self.system == SystemDb::Skip && name == "system")
        {
            return None;
        }
        let arrived = Instant::now();
        // After one wait the window has passed, so the second look lists
        // (or another session has); the bound is for a clock that says
        // otherwise.
        for _ in 0..3 {
            let wait = self.rescan(Some(arrived));
            if let Some(db) = self.known(name) {
                return Some(db);
            }
            match wait {
                Some(left) => std::thread::sleep(left),
                None => break,
            }
        }
        None
    }

    /// Refresh when the listing window allows it and return a stable view of
    /// the registered names. The listing window never delays this request.
    pub(super) fn names(&self) -> DatabaseNames {
        self.rescan(None);
        DatabaseNames(self.registered())
    }

    /// Lists the directory immediately, ignoring the rescan window, so
    /// pre-flight creation checks see files added outside this process too.
    pub(super) fn refresh_now(&self) -> io::Result<()> {
        let mut state = self.scan_state.lock().unwrap_or_else(|e| e.into_inner());
        let started = Instant::now();
        let result = self.scan(&mut state, false);
        state.last = Some((started, Instant::now()));
        result
    }

    /// Count of currently registered non-`system` databases.
    pub(super) fn user_database_count(&self) -> usize {
        self.registered()
            .keys()
            .filter(|name| name.as_str() != "system")
            .count()
    }

    /// Publishes a newly created database immediately under the scan lock so a
    /// concurrent `scan` cannot overwrite the update.
    pub(super) fn register_created(&self, name: &str, path: PathBuf) {
        let _state = self.scan_state.lock().unwrap_or_else(|e| e.into_inner());
        let mut names = self.registered();
        if !names.contains_key(name) {
            Arc::make_mut(&mut names).insert(name.to_owned(), Arc::new(Database::new(path, true)));
            std::mem::swap(
                &mut *self.databases.write().unwrap_or_else(|e| e.into_inner()),
                &mut names,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discovery() -> (tempfile::TempDir, Discovery) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("varrow.kala"), []).unwrap();
        let discovery = Discovery::open(dir.path(), SystemDb::Skip).unwrap();
        (dir, discovery)
    }

    #[test]
    fn publishing_new_names_keeps_existing_map_snapshots_and_database_handles() {
        let (dir, discovery) = discovery();
        let original = discovery.registered();
        std::fs::write(dir.path().join("new.kala"), []).unwrap();

        assert_eq!(
            discovery.names().iter().collect::<Vec<_>>(),
            ["new", "varrow"]
        );
        assert_eq!(
            original.keys().map(String::as_str).collect::<Vec<_>>(),
            ["varrow"]
        );
        assert!(Arc::ptr_eq(
            &original["varrow"],
            &discovery.known("varrow").unwrap()
        ));
    }

    #[test]
    fn discovery_shares_a_listing_window_between_misses_and_database_lists() {
        let (dir, discovery) = discovery();
        let listings = || discovery.listings.load(Ordering::Relaxed);
        assert_eq!(listings(), 1);
        discovery.lookup("varrow").unwrap();
        assert_eq!(listings(), 1);

        assert!(discovery.lookup("missing").is_none());
        assert_eq!(listings(), 2);
        let listed = Instant::now();

        // Inside the window SHOW DATABASES answers from the registered
        // worlds: no listing and no waiting.
        std::fs::copy(dir.path().join("varrow.kala"), dir.path().join("new.kala")).unwrap();
        for _ in 0..64 {
            assert_eq!(discovery.names().iter().collect::<Vec<_>>(), ["varrow"]);
        }
        assert_eq!(listings(), 2);
        assert!(listed.elapsed() < WINDOW, "the window passed: rerun");

        // Lookups of unknown names wait for the window to end instead of
        // answering from a listing older than the request, and all of them
        // share the one listing that follows.
        std::thread::scope(|scope| {
            for i in 0..64 {
                let discovery = &discovery;
                scope.spawn(move || {
                    assert!(discovery.lookup(&format!("missing_{i}")).is_none());
                });
            }
            scope.spawn(|| discovery.lookup("new").unwrap());
        });
        assert!(listed.elapsed() >= WINDOW);
        assert_eq!(listings(), 3);
    }

    #[test]
    fn a_world_created_right_after_a_listing_is_found_by_a_single_lookup() {
        let (dir, discovery) = discovery();
        // Another session (a tool polling SHOW DATABASES) has just listed.
        assert!(discovery.lookup("missing").is_none());
        discovery.names();
        let listings = discovery.listings.load(Ordering::Relaxed);
        std::fs::copy(dir.path().join("varrow.kala"), dir.path().join("new.kala")).unwrap();
        let asked = Instant::now();
        discovery.lookup("new").unwrap();
        assert!(asked.elapsed() <= WINDOW + Duration::from_millis(500));
        assert_eq!(discovery.listings.load(Ordering::Relaxed), listings + 1);
    }

    /// A listed entry for [`Discovery::register`]: `kind` is what reading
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
        let (dir, discovery) = discovery();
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
        let mut state = discovery.scan_state.lock().unwrap();
        discovery
            .register(&mut state, entries.into_iter(), false)
            .unwrap();
        let names = DatabaseNames(discovery.registered());
        assert_eq!(
            names.iter().collect::<Vec<_>>(),
            ["after", "before", "varrow"]
        );
        // The entry whose type could not be read was not judged: it is
        // neither registered nor remembered as "not a world", so the next
        // listing looks at it again.
        assert!(state.skipped.is_empty());
    }

    #[test]
    fn a_startup_listing_fails_on_an_entry_it_cannot_read() {
        let (dir, discovery) = discovery();
        let failed = || io::Error::from(io::ErrorKind::PermissionDenied);
        let unreadable = || {
            let entry = Entry(dir.path().join("other.kala"), Err(failed()));
            [Ok(entry)].into_iter()
        };
        // A server must not start with a world missing from its list: the
        // world would be found later as one "added while the server ran",
        // and an implicit default could be chosen from an incomplete list.
        let mut state = discovery.scan_state.lock().unwrap();
        let error = discovery
            .register(&mut state, unreadable(), true)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let broken = [Err::<Entry, _>(failed())].into_iter();
        discovery.register(&mut state, broken, true).unwrap_err();
        // A listing made for a client still tolerates it.
        discovery.register(&mut state, unreadable(), false).unwrap();
    }

    #[test]
    fn a_name_no_world_file_can_have_is_not_found_without_waiting_or_listing() {
        let (_dir, discovery) = discovery();
        // Opens the window: a miss inside it would wait for it to end.
        assert!(discovery.lookup("missing").is_none());
        let listings = discovery.listings.load(Ordering::Relaxed);
        let asked = Instant::now();
        for name in ["Not A Name", "", "a.b", "system"] {
            assert!(discovery.lookup(name).is_none());
        }
        assert!(asked.elapsed() < WINDOW / 2, "{:?}", asked.elapsed());
        assert_eq!(discovery.listings.load(Ordering::Relaxed), listings);
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_be_listed_is_answered_from_the_known_worlds() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, discovery) = discovery();
        let mode = |mode| {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o000);
        let listable = std::fs::read_dir(dir.path()).is_ok();
        let names: Vec<_> = discovery.names().iter().map(str::to_owned).collect();
        discovery.scan_state.lock().unwrap().last = None;
        let missing = discovery.lookup("missing");
        mode(0o700);
        if listable {
            // Running as root: nothing can be made unreadable this way.
            return;
        }
        assert_eq!(names, ["varrow"]);
        assert!(missing.is_none());
        // The next listing works again.
        std::fs::copy(dir.path().join("varrow.kala"), dir.path().join("new.kala")).unwrap();
        discovery.scan_state.lock().unwrap().last = None;
        discovery.lookup("new").unwrap();
    }

    #[test]
    fn skipped_names_are_remembered_only_while_they_stay_in_the_directory() {
        let (dir, discovery) = discovery();
        let scan = || {
            let mut state = discovery.scan_state.lock().unwrap();
            discovery.scan(&mut state, false).unwrap();
            let mut skipped: Vec<_> = state.skipped.iter().cloned().collect();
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
        let mut state = discovery.scan_state.lock().unwrap();
        let failed: io::Result<Entry> = Err(io::Error::from(io::ErrorKind::PermissionDenied));
        discovery
            .register(&mut state, [failed].into_iter(), false)
            .unwrap();
        assert!(state.skipped.contains(std::ffi::OsStr::new("stays.txt")));
    }
}

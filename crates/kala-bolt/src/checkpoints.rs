//! Commit signals and a periodic check for out-of-process changes. Each world
//! has at most one active snapshot builder; clean worlds cost no idle thread.
use crate::{
    config::CheckpointPolicy,
    log::logln,
    registry::{Database, Registry},
};
use kala_core::World;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

enum Event {
    Check(Arc<Database>),
    Finished(Arc<Database>),
    Stop,
}

#[derive(Clone)]
pub(crate) struct Signals(mpsc::Sender<Event>);
impl Signals {
    pub(crate) fn check(&self, db: &Arc<Database>) {
        let _ = self.0.send(Event::Check(db.clone()));
    }
}

// A builder without a current serving snapshot or a usable writer opens another world. Allow
// different worlds to progress concurrently while bounding aggregate open handles.
const MAX_BUILDERS: usize = 2;

struct Schedule {
    size: u64,
    interval: Duration,
    percent: u8,
    dirty: HashMap<PathBuf, Instant>,
    retry: HashMap<PathBuf, Instant>,
    running: HashMap<PathBuf, JoinHandle<Result<bool, kala_core::Error>>>,
    signals: Signals,
    queue: VecDeque<Arc<Database>>,
    queued: HashSet<PathBuf>,
}

fn save(db: &Database, percent: u8) -> Result<u64, kala_core::Error> {
    if let Some(world) = db.checkpoint_snapshot() {
        return world.checkpoint_incremental(percent);
    }
    // A writer-only world: publish the writer's changes since its base
    // instead of decoding a second copy of the world.
    let skipped = match db.writer_delta_image(percent) {
        Some(Ok(image)) => match image.publish()? {
            Ok(end) => return Ok(end),
            Err(skip) => Some(skip),
        },
        Some(Err(skip)) => Some(skip),
        None => None,
    };
    db.checkpoint_opens.fetch_add(1, Ordering::Relaxed);
    let end = World::open_read_only(&db.path)?.checkpoint_incremental(percent)?;
    if skipped.is_some() {
        // The writer's base is absent, outgrown or replaced, and this
        // publication did not change that handle.
        db.release_writer();
    }
    Ok(end)
}

impl Schedule {
    fn due(&mut self, db: &Database, shutdown: bool) -> Option<u64> {
        let path = &db.path;
        if self.running.contains_key(path)
            || self.queued.contains(path)
            || (!shutdown && self.retry.get(path).is_some_and(|at| Instant::now() < *at))
        {
            return None;
        }
        if !fs::symlink_metadata(path).ok()?.is_file() {
            return None;
        }
        let covered = World::checkpoint_offset(path).unwrap_or(0);
        let threshold = covered.saturating_add(self.size);
        db.checkpoint_due.store(threshold, Ordering::Relaxed);
        // Arm before observing the length. A simultaneous crossing is either
        // in this sample or sends a new signal.
        let len = fs::symlink_metadata(path).ok()?.len();
        if covered == len {
            self.dirty.remove(path);
            return None;
        }
        let since = self.dirty.entry(path.clone()).or_insert_with(Instant::now);
        (shutdown || len >= threshold || since.elapsed() >= self.interval).then_some(covered)
    }

    fn check(&mut self, db: Arc<Database>) {
        let Some(start) = self.due(&db, false) else {
            return;
        };
        db.checkpoint_due.store(u64::MAX, Ordering::Relaxed);
        if self.running.len() >= MAX_BUILDERS {
            self.queued.insert(db.path.clone());
            self.queue.push_back(db);
            return;
        }
        let signals = self.signals.clone();
        let path = db.path.clone();
        let percent = self.percent;
        // Notify on unwind too, so a failed builder releases its world slot.
        struct Done(Arc<Database>, Signals);
        impl Drop for Done {
            fn drop(&mut self) {
                let _ = self.1.0.send(Event::Finished(self.0.clone()));
            }
        }
        match thread::Builder::new()
            .name("kala-world-checkpoint".into())
            .spawn(move || {
                let done = Done(db, signals);
                save(&done.0, percent).map(|end| end > start)
            }) {
            Ok(job) => {
                self.running.insert(path, job);
            }
            Err(_) => self.failed(&path),
        }
    }

    fn failed(&mut self, path: &Path) {
        logln!("event=checkpoint_failed world={:?}", path.file_name());
        self.retry
            .insert(path.to_owned(), Instant::now() + Duration::from_secs(60));
    }

    fn finish(&mut self, path: &Path) {
        if let Some(job) = self.running.remove(path) {
            match job.join() {
                Ok(Ok(true)) => {
                    self.dirty.remove(path);
                    self.retry.remove(path);
                }
                // Uncommitted or torn bytes can keep the file above the size
                // threshold without moving its durable tip. Avoid a tight loop.
                Ok(Ok(false)) | Ok(Err(kala_core::Error::LogDiverged)) => {
                    self.retry
                        .insert(path.to_owned(), Instant::now() + Duration::from_secs(1));
                }
                _ => self.failed(path),
            }
        }
    }
}

pub(crate) struct Worker {
    signals: Signals,
    thread: Option<JoinHandle<()>>,
}
impl Worker {
    pub fn start(registry: Arc<Registry>, policy: CheckpointPolicy) -> io::Result<Self> {
        Self::with_sweep(registry, policy, Duration::from_secs(1))
    }

    fn with_sweep(
        registry: Arc<Registry>,
        policy: CheckpointPolicy,
        sweep_period: Duration,
    ) -> io::Result<Self> {
        let (send, receive) = mpsc::channel();
        let signals = Signals(send);
        let mut schedule = Schedule {
            size: policy.log_size,
            interval: policy.interval,
            percent: policy.delta_percent,
            dirty: HashMap::new(),
            retry: HashMap::new(),
            running: HashMap::new(),
            queue: VecDeque::new(),
            queued: HashSet::new(),
            signals: signals.clone(),
        };
        let flush = policy.on_shutdown;
        let thread = thread::Builder::new()
            .name("kala-checkpoint".into())
            .spawn(move || {
                *registry
                    .checkpoints
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(schedule.signals.clone());
                let mut sweep = Instant::now();
                loop {
                    if Instant::now() >= sweep {
                        for db in registry.checkpoint_databases() {
                            schedule.check(db);
                        }
                        sweep = Instant::now() + sweep_period;
                    }
                    match receive.recv_timeout(sweep.saturating_duration_since(Instant::now())) {
                        Ok(Event::Check(db)) => schedule.check(db),
                        Ok(Event::Finished(db)) => {
                            schedule.finish(&db.path);
                            while schedule.running.len() < MAX_BUILDERS
                                && let Some(next) = schedule.queue.pop_front()
                            {
                                schedule.queued.remove(&next.path);
                                schedule.check(next);
                            }
                            schedule.check(db);
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Ok(Event::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                *registry
                    .checkpoints
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                for path in schedule.running.keys().cloned().collect::<Vec<_>>() {
                    schedule.finish(&path);
                }
                schedule.queued.clear();
                if flush {
                    for db in registry.checkpoint_databases() {
                        if schedule.due(&db, true).is_some() && save(&db, schedule.percent).is_err()
                        {
                            schedule.failed(&db.path);
                        }
                    }
                }
            })?;
        Ok(Self {
            signals,
            thread: Some(thread),
        })
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.stop()
    }
    fn stop(&mut self) -> io::Result<()> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        let _ = self.signals.0.send(Event::Stop);
        thread
            .join()
            .map_err(|_| io::Error::other("checkpoint scheduler panicked"))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::SystemDb;
    use kala_core::{Tick, Value};
    use kala_fixture::load_fixture_to;

    const SEED: &str = include_str!("../../kala-core/tests/fixtures/varrow.yaml");

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < until, "checkpoint deadline exceeded");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn commit_signals_only_on_crossing_and_another_world_can_checkpoint_while_one_is_locked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("varrow.kala");
        let blocked = dir.path().join("blocked.kala");
        let w = load_fixture_to(SEED, &path).unwrap();
        let base = w.checkpoint().unwrap();
        let lock = load_fixture_to(SEED, &blocked)
            .unwrap()
            .into_locked_transaction()
            .unwrap();
        let registry = Arc::new(Registry::open(dir.path(), None, SystemDb::Serve).unwrap());
        let config = crate::server::ServerConfig {
            checkpoint_log_size: 512,
            checkpoint_on_shutdown: false,
            ..crate::server::ServerConfig::default()
        };
        // After the startup sweep only a commit signal can schedule new work
        // within this test's deadline.
        let worker = Worker::with_sweep(
            registry.clone(),
            config.checkpoint_policy(),
            Duration::from_secs(3600),
        )
        .unwrap();
        let db = registry
            .checkpoint_databases()
            .into_iter()
            .find(|db| db.path == path)
            .unwrap();
        wait_for(|| db.checkpoint_due.load(Ordering::Relaxed) == base + 512);
        let mut writes = 0;
        let end = loop {
            writes += 1;
            let end = registry
                .write("varrow", Duration::from_secs(2), 0, |w| {
                    let greg = w.entity_by_handle("greg").unwrap();
                    w.assert(
                        greg,
                        "alias",
                        Value::Str(format!("test-{writes}")),
                        Some(Tick(900 + writes)),
                    )
                    .unwrap();
                    Ok(w.chain_tip().unwrap().end)
                })
                .unwrap();
            if end >= base + 512 {
                break end;
            }
            assert_eq!(World::checkpoint_offset(&path), Some(base));
        };
        wait_for(|| World::checkpoint_offset(&path) == Some(end));
        assert_eq!(
            &fs::read(path.with_extension("kala.checkpoint.1")).unwrap()[..8],
            b"KALADL01"
        );
        assert_eq!(World::checkpoint_offset(&blocked), None);
        drop(lock);
        worker.finish().unwrap();
        assert!(World::checkpoint_offset(&blocked).is_some());
    }
    #[test]
    fn a_writer_only_world_checkpoints_from_its_writer_without_a_second_handle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("varrow.kala");
        let layer = path.with_extension("kala.checkpoint.1");
        load_fixture_to(SEED, &path).unwrap().checkpoint().unwrap();
        let registry = Registry::open(dir.path(), None, SystemDb::Skip).unwrap();
        let db = registry.checkpoint_databases().pop().unwrap();
        let commit = |n: i64| {
            registry
                .write("varrow", Duration::from_secs(2), 0, |w| {
                    let greg = w.entity_by_handle("greg").unwrap();
                    w.assert(
                        greg,
                        "alias",
                        Value::Str(format!("w{n}")),
                        Some(Tick(900 + n)),
                    )
                    .unwrap();
                    Ok(w.chain_tip().unwrap().end)
                })
                .unwrap()
        };
        let opens = || db.checkpoint_opens.load(Ordering::Relaxed);
        let magic = |slot: &Path| fs::read(slot).unwrap()[..8].to_vec();

        // Only a writer is cached. Its changes since the base are published
        // and no other handle of the world is opened, twice over.
        for n in 1..=2 {
            let end = commit(n);
            assert!(db.checkpoint_snapshot().is_none());
            assert_eq!(save(&db, 100).unwrap(), end);
            assert_eq!(World::checkpoint_offset(&path), Some(end));
            assert_eq!(magic(&layer), b"KALADL01");
            assert_eq!((opens(), registry.opens("varrow")), (0, (0, 1)));
        }
        let reopened = World::open_read_only(&path).unwrap();
        assert_eq!(reopened.replayed_commits(), 0);
        assert!(World::invalid_checkpoints(&path).unwrap().is_empty());
        drop(reopened);

        // Another handle's commit is beyond the cached writer: the worker
        // opens its own handle, as before, and the writer is kept.
        let mut outside = World::open(&path).unwrap();
        let greg = outside.entity_by_handle("greg").unwrap();
        outside
            .assert(greg, "alias", Value::Str("outside".into()), Some(Tick(950)))
            .unwrap();
        let end = outside.chain_tip().unwrap().end;
        drop(outside);
        assert_eq!(save(&db, 100).unwrap(), end);
        assert_eq!((opens(), registry.opens("varrow")), (1, (0, 1)));

        // A delta over the limit rotates to a full generation through a
        // fresh handle. The writer is released to reopen on the new base.
        let end = commit(3);
        assert_eq!(save(&db, 1).unwrap(), end);
        assert_eq!(magic(&layer), b"KALACK04");
        assert_eq!((opens(), registry.opens("varrow")), (2, (0, 1)));
        let end = commit(4);
        assert_eq!(registry.opens("varrow"), (0, 2));
        assert_eq!(save(&db, 100).unwrap(), end);
        assert_eq!(
            magic(&path.with_extension("kala.checkpoint.0")),
            b"KALADL01"
        );
        assert_eq!((opens(), registry.opens("varrow")), (2, (0, 2)));
        assert_eq!(World::open_read_only(&path).unwrap().replayed_commits(), 0);
        assert!(World::invalid_checkpoints(&path).unwrap().is_empty());
    }

    #[test]
    fn explicit_commit_adopts_writer_for_zero_open_delta_checkpoint_and_releases_on_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("varrow.kala");
        load_fixture_to(SEED, &path).unwrap().checkpoint().unwrap();

        let layer = path.with_extension("kala.checkpoint.1");
        let registry = Registry::open(dir.path(), Some("varrow".into()), SystemDb::Skip).unwrap();
        let db = registry.checkpoint_databases().pop().unwrap();
        let opens = || db.checkpoint_opens.load(Ordering::Relaxed);
        let magic = |slot: &Path| fs::read(slot).unwrap()[..8].to_vec();

        // Explicit-tx commit on an independent opened writer (as Bolt sessions do)
        // hands its World to `Registry::committed`, which adopts it cleanly.
        let writer = registry
            .open_writer("varrow", Duration::from_secs(2))
            .unwrap();
        let greg = writer.entity_by_handle("greg").unwrap();
        let mut owned = writer.into_transaction();
        owned
            .with(|t| t.assert(greg, "alias", Value::Str("exp1".into()), Some(Tick(901))))
            .unwrap();
        let (world, res) = owned.commit();
        res.unwrap();
        let end = world.chain_tip().unwrap().end;
        registry.committed("varrow", world);

        assert!(db.checkpoint_snapshot().is_none());
        assert_eq!(save(&db, 100).unwrap(), end);
        assert_eq!(World::checkpoint_offset(&path), Some(end));
        assert_eq!(magic(&layer), b"KALADL01");
        assert_eq!(opens(), 0);

        // Rotation through full checkpoint releases the adopted writer so the
        // next write reopens onto the new base.
        let writer2 = registry
            .open_writer("varrow", Duration::from_secs(2))
            .unwrap();
        let mut owned2 = writer2.into_transaction();
        let long = "x".repeat(64);
        owned2
            .with(|t| {
                for i in 0..25i64 {
                    t.assert(
                        greg,
                        "alias",
                        Value::Str(format!("{long}-{i}")),
                        Some(Tick(902 + i)),
                    )?;
                }
                Ok::<_, kala_core::Error>(())
            })
            .unwrap();
        let (world2, res2) = owned2.commit();
        res2.unwrap();
        let end2 = world2.chain_tip().unwrap().end;
        registry.committed("varrow", world2);
        assert_eq!(save(&db, 1).unwrap(), end2);
        assert_eq!(magic(&layer), b"KALACK04");
        assert_eq!(opens(), 1);
        registry
            .write("varrow", Duration::from_secs(2), 0, |_| Ok(()))
            .unwrap();
        assert_eq!(registry.opens("varrow"), (0, 3));
    }
}

#[cfg(test)]
mod publication_benchmark;

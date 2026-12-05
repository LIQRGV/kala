//! Periodic derived-index maintenance for writable account servers.
use crate::{log::logln, registry::Registry, server::ServerConfig};
use kala_core::World;
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

struct Schedule {
    size: u64,
    interval: Duration,
    dirty: HashMap<PathBuf, Dirty>,
}

struct Dirty {
    since: Instant,
    retry_after: Instant,
}

impl Schedule {
    fn check(&mut self, path: &Path, shutdown: bool) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if !meta.is_file() {
            return;
        }
        let covered = World::checkpoint_offset(path).unwrap_or(0);
        if covered == meta.len() {
            self.dirty.remove(path);
            return;
        }
        let now = Instant::now();
        let dirty = self.dirty.entry(path.to_owned()).or_insert(Dirty {
            since: now,
            retry_after: now,
        });
        if !shutdown
            && (now < dirty.retry_after
                || (meta.len().saturating_sub(covered) < self.size
                    && dirty.since.elapsed() < self.interval))
        {
            return;
        }
        match World::open_read_only(path).and_then(|w| w.checkpoint()) {
            Ok(_) => {
                self.dirty.remove(path);
            }
            Err(_) => {
                logln!("event=checkpoint_failed world={:?}", path.file_name());
                dirty.retry_after = Instant::now() + Duration::from_secs(60);
            }
        }
    }
}

pub(crate) struct Worker {
    stop: mpsc::Sender<()>,
    thread: JoinHandle<()>,
}

impl Worker {
    pub fn start(registry: Arc<Registry>, config: &ServerConfig) -> io::Result<Self> {
        let (stop, signal) = mpsc::channel();
        let mut schedule = Schedule {
            size: config.checkpoint_log_size,
            interval: config.checkpoint_interval,
            dirty: HashMap::new(),
        };
        let flush = config.checkpoint_on_shutdown;
        let thread = thread::Builder::new()
            .name("kala-checkpoint".into())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    signal.recv_timeout(Duration::from_secs(1))
                {
                    for path in registry.checkpoint_paths() {
                        schedule.check(&path, false);
                    }
                }
                if flush {
                    for path in registry.checkpoint_paths() {
                        schedule.check(&path, true);
                    }
                }
            })?;
        Ok(Self { stop, thread })
    }

    pub fn finish(self) -> io::Result<()> {
        let _ = self.stop.send(());
        self.thread
            .join()
            .map_err(|_| io::Error::other("checkpoint worker panicked"))
    }
}

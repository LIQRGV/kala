//! A single read-only standby following an operator-mounted primary journal.
//! Its only durable progress record is advanced after fsync of the new image
//! and its directory entry. A crash between these operations is safe to retry.
use crate::server::ServerConfig;
use std::io;
use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool};
use std::thread::JoinHandle;

/// Check before account bootstrap or creating a lock in the destination.
/// Compare Unix directory identities so a bind mount cannot alias the primary.
pub(crate) fn check_directories(dir: &Path, cfg: &ServerConfig) -> io::Result<()> {
    let Some(primary) = &cfg.standby_from else {
        return Ok(());
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let a = dir.metadata()?;
        let b = primary.metadata()?;
        if !cfg.read_only || !a.is_dir() || !b.is_dir() || (a.dev(), a.ino()) == (b.dev(), b.ino())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "standby requires a read-only server and distinct primary and local directories",
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, primary);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "filesystem standby requires Unix",
        ))
    }
}

#[cfg(unix)]
pub(super) use unix::Standby;
#[cfg(unix)]
mod unix {
    use super::*;
    use crate::log::{LogLimit, logln};
    use kala_core::{World, log::archive};
    use std::fs::{self, File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use tempfile::NamedTempFile;

    fn invalid(msg: &str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, msg)
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Stamp {
        dev: u64,
        ino: u64,
        len: u64,
        ctime: (i64, i64),
    }

    fn stamp(path: &Path) -> io::Result<Stamp> {
        let m = fs::symlink_metadata(path)?;
        if !m.is_file() {
            return Err(invalid("standby requires a regular journal file"));
        }
        Ok(Stamp {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            ctime: (m.ctime(), m.ctime_nsec()),
        })
    }

    fn open_local_writer(local: &Path, expected: &Stamp) -> io::Result<File> {
        fs::set_permissions(local, fs::Permissions::from_mode(0o600))?;
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(local);
        let restored = fs::set_permissions(local, fs::Permissions::from_mode(0o400));
        let file = opened?;
        restored?;
        let meta = file.metadata()?;
        if !meta.is_file() || (meta.dev(), meta.ino()) != (expected.dev, expected.ino) {
            return Err(invalid("standby journal identity changed during open"));
        }
        Ok(file)
    }

    fn append_durable(writer: &mut File, expected_len: u64, bytes: &[u8]) -> io::Result<()> {
        writer.lock()?;
        let res = (|| -> io::Result<()> {
            let len = writer.metadata()?.len();
            if len != expected_len {
                return Err(invalid("local standby journal length changed unexpectedly"));
            }
            writer.seek(SeekFrom::End(0))?;
            if let Err(e) = writer.write_all(bytes).and_then(|()| writer.sync_all()) {
                let _ = writer.set_len(expected_len);
                let _ = writer.sync_all();
                return Err(e);
            }
            Ok(())
        })();
        let _ = writer.unlock();
        res
    }

    pub(crate) struct Standby {
        source: PathBuf,
        local: PathBuf,
        dir: PathBuf,
        mark_path: PathBuf,
        mark: Option<Vec<u8>>,
        stamps: Option<(Stamp, Stamp)>,
        stream: Option<((u64, u64), archive::StandbyStream)>,
        validator: Option<World>,
        local_writer: Option<((u64, u64), File)>,
        pub(super) applied_tx: u64,
        _lock: File,
    }

    impl Standby {
        pub(crate) fn prepare(dir: &Path, cfg: &ServerConfig) -> io::Result<Option<Self>> {
            let Some(primary) = cfg.standby_from.as_ref() else {
                if !cfg.read_only {
                    for entry in dir.read_dir()? {
                        let name = entry?.file_name();
                        if name
                            .to_str()
                            .is_some_and(|s| s.starts_with('.') && s.ends_with(".standby"))
                        {
                            return Err(invalid(
                                "managed standby directory requires a read-only server",
                            ));
                        }
                    }
                }
                return Ok(None);
            };
            let name = cfg
                .default_db
                .as_deref()
                .filter(|n| *n != "system" && kala_system::valid_database_name(n))
                .ok_or_else(|| invalid("standby requires a named ordinary default database"))?;
            check_directories(dir, cfg)?;
            let dir = fs::canonicalize(dir)?;
            let primary = fs::canonicalize(primary)?;
            let source = primary.join(format!("{name}.kala"));
            let local = dir.join(format!("{name}.kala"));
            let mark_path = archive::standby_watermark_path(&local)
                .ok_or_else(|| invalid("invalid standby database path"))?;
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(dir.join(".kala-standby.lock"))?;
            if !lock.metadata()?.is_file() {
                return Err(invalid("invalid standby lock file"));
            }
            lock.try_lock()
                .map_err(|_| io::Error::other("standby directory already in use"))?;
            let mark = match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&mark_path)
            {
                Ok(file) => {
                    if !file.metadata()?.is_file() || file.metadata()?.len() > 128 {
                        return Err(invalid("invalid standby watermark file"));
                    }
                    let mut bytes = Vec::new();
                    file.take(129).read_to_end(&mut bytes)?;
                    (!bytes.is_empty()).then_some(bytes)
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    match fs::symlink_metadata(&local) {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Ok(_) => {
                            return Err(invalid("standby refuses to adopt an unmanaged journal"));
                        }
                        Err(e) => return Err(e),
                    }
                    None
                }
                Err(e) => return Err(e),
            };
            let mut s = Self {
                source,
                local,
                dir,
                mark_path,
                mark,
                stamps: None,
                stream: None,
                validator: None,
                local_writer: None,
                applied_tx: 0,
                _lock: lock,
            };
            s.refresh()?;
            Ok(Some(s))
        }

        fn reset_incremental(&mut self) {
            self.stamps = None;
            self.stream = None;
            self.validator = None;
            self.local_writer = None;
        }

        fn write_watermark(&mut self, watermark: &[u8]) -> io::Result<()> {
            if self.mark.as_deref() != Some(watermark) {
                let mut marker = NamedTempFile::new_in(&self.dir)?;
                marker.write_all(watermark)?;
                marker.as_file().sync_all()?;
                marker.persist(&self.mark_path)?;
                File::open(&self.dir)?.sync_all()?;
                self.mark = Some(watermark.to_vec());
            }
            Ok(())
        }

        pub(super) fn refresh(&mut self) -> io::Result<()> {
            let source = stamp(&self.source)?;
            let previous = match stamp(&self.local) {
                Ok(local) => Some(local),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            if let Some(local) = &previous {
                if (local.dev, local.ino) == (source.dev, source.ino) {
                    return Err(invalid("standby journal aliases primary"));
                }
                if fs::symlink_metadata(&self.local)?.permissions().mode() & 0o777 != 0o400 {
                    return Err(invalid("standby journal must be owner-read-only"));
                }
                if self
                    .stamps
                    .as_ref()
                    .is_some_and(|(src, replica)| *src == source && replica == local)
                {
                    return Ok(());
                }
                let can_incremental = self
                    .stream
                    .as_ref()
                    .is_some_and(|(id, _)| *id == (source.dev, source.ino))
                    && self.validator.is_some()
                    && self
                        .local_writer
                        .as_ref()
                        .is_some_and(|(id, _)| *id == (local.dev, local.ino));
                if can_incremental {
                    return self.refresh_incremental(source);
                }
            }
            self.refresh_full(source, previous)
        }

        fn refresh_incremental(&mut self, source: Stamp) -> io::Result<()> {
            let delta = {
                let (_, stream) = self.stream.as_ref().expect("incremental requires stream");
                match stream.prepare_delta(&self.source) {
                    Ok(Some(delta)) => delta,
                    Ok(None) => {
                        self.stamps = Some((source, stamp(&self.local)?));
                        return Ok(());
                    }
                    Err(e) => {
                        self.reset_incremental();
                        return Err(io::Error::other(e));
                    }
                }
            };
            let validator = self
                .validator
                .as_mut()
                .expect("incremental requires validator");
            if validator.validate_standby_tail(&delta.bytes).is_err() {
                self.reset_incremental();
                return Err(invalid("standby image failed replay validation"));
            }
            let expected_len = self
                .stream
                .as_ref()
                .expect("incremental requires stream")
                .1
                .offset();
            let (_, writer) = self
                .local_writer
                .as_mut()
                .expect("incremental requires local writer");
            if let Err(e) = append_durable(writer, expected_len, &delta.bytes) {
                self.reset_incremental();
                return Err(e);
            }
            let through = delta.through.0;
            let added = delta.added;
            if let Err(e) = self.write_watermark(&delta.watermark) {
                self.reset_incremental();
                return Err(e);
            }
            if let Some((_, stream)) = self.stream.as_mut() {
                stream.commit_delta(delta);
            }
            logln!(
                "event=standby_caught_up through_tx={} applied={} sampled_lag_tx=0",
                through,
                added
            );
            self.applied_tx = through;
            self.stamps = Some((source, stamp(&self.local)?));
            Ok(())
        }

        fn refresh_full(&mut self, source: Stamp, previous: Option<Stamp>) -> io::Result<()> {
            self.reset_incremental();
            let mut image = NamedTempFile::new_in(&self.dir)?;
            let (stream, progress) = archive::StandbyStream::bootstrap(
                &self.source,
                previous.as_ref().map(|_| self.local.as_path()),
                self.mark.as_deref(),
                image.as_file_mut(),
            )
            .map_err(io::Error::other)?;
            let staged = progress.added > 0;
            let checked = World::open_read_only(if staged { image.path() } else { &self.local })
                .map_err(|_| invalid("standby image failed replay validation"))?;
            if crate::system::is_system(&checked) {
                return Err(invalid("standby source may not contain system accounts"));
            }
            // A durable empty marker records intentionally managed state before
            // the first publication. Unmanaged existing files are never adopted.
            if !self.mark_path.try_exists()? {
                let marker = NamedTempFile::new_in(&self.dir)?;
                marker.as_file().sync_all()?;
                marker.persist_noclobber(&self.mark_path)?;
                File::open(&self.dir)?.sync_all()?;
            }
            let rw = if staged {
                let rw = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(image.path())?;
                image
                    .as_file()
                    .set_permissions(fs::Permissions::from_mode(0o400))?;
                image.as_file().sync_all()?;
                if previous.is_some() {
                    image.persist(&self.local)?;
                } else {
                    image.persist_noclobber(&self.local)?;
                }
                File::open(&self.dir)?.sync_all()?;
                rw
            } else {
                open_local_writer(
                    &self.local,
                    previous
                        .as_ref()
                        .expect("non-staged refresh implies previous local file"),
                )?
            };
            self.write_watermark(&progress.watermark)?;
            logln!(
                "event=standby_caught_up through_tx={} applied={} sampled_lag_tx=0",
                progress.through.0,
                progress.added
            );
            self.applied_tx = progress.through.0;
            let local_stamp = stamp(&self.local)?;
            self.local_writer = Some(((local_stamp.dev, local_stamp.ino), rw));
            self.validator = Some(checked);
            self.stream = Some(((source.dev, source.ino), stream));
            self.stamps = Some((source, local_stamp));
            Ok(())
        }

        pub(crate) fn start(mut self, stop: Arc<AtomicBool>) -> io::Result<JoinHandle<()>> {
            std::thread::Builder::new()
                .name("kala-standby".into())
                .spawn(move || {
                    let mut errors = LogLimit::new();
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::park_timeout(Duration::from_millis(500));
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if let Err(e) = self.refresh() {
                            self.stamps = None;
                            errors.log(format_args!(
                                "event=standby_refresh_failed last_applied_tx={} sampled_lag_tx=unknown error={:?} detail={:?}",
                                self.applied_tx,
                                e.kind(),
                                e.to_string()
                            ));
                        }
                    }
                })
        }
    }
}

#[cfg(not(unix))]
pub(crate) struct Standby;
#[cfg(not(unix))]
impl Standby {
    pub(crate) fn prepare(_: &Path, cfg: &ServerConfig) -> io::Result<Option<Self>> {
        if cfg.standby_from.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "filesystem standby requires Unix",
            ));
        }
        Ok(None)
    }
    pub(crate) fn start(self, _: Arc<AtomicBool>) -> io::Result<JoinHandle<()>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "filesystem standby requires Unix",
        ))
    }
}

#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub struct StandbyBench(Standby);

#[cfg(feature = "test-hooks")]
impl StandbyBench {
    pub fn prepare(dir: &Path, cfg: &ServerConfig) -> io::Result<Option<Self>> {
        Standby::prepare(dir, cfg).map(|opt| opt.map(Self))
    }

    pub fn refresh(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.0.refresh()
        }
        #[cfg(not(unix))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "filesystem standby requires Unix",
            ))
        }
    }

    pub fn applied_tx(&self) -> u64 {
        #[cfg(unix)]
        {
            self.0.applied_tx
        }
        #[cfg(not(unix))]
        {
            0
        }
    }
}

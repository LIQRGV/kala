//! A private archive directory contains a base, strictly ordered segments
//! and a durable cursor. Publish data before the cursor so a crash may leave
//! a verified next segment to adopt, never a cursor pointing past new data.
use super::{CliError, journal, transfer};
use kala_core::World;
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

fn invalid(msg: &str) -> CliError {
    CliError::User(msg.into())
}
fn sync_dir(dir: &Path) -> Result<(), CliError> {
    #[cfg(unix)]
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(transfer::io)?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
fn name(first: u64, last: u64) -> String {
    format!("{first:020}-{last:020}.seg")
}
fn digest(path: &Path) -> Result<Vec<u8>, CliError> {
    let mut file = File::open(path).map_err(transfer::io)?;
    let mut h = Context::new(&SHA256);
    let mut buf = [0; 16384];
    loop {
        let n = file.read(&mut buf).map_err(transfer::io)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finish().as_ref().to_vec())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    world: String,
    anchor: String,
    sha256: Vec<u8>,
}

struct Directory<'a> {
    dir: &'a Path,
    source: &'a Path,
    world: &'a str,
    anchor: PathBuf,
    through: u64,
    _lock: File,
}
impl<'a> Directory<'a> {
    fn open(dir: &'a Path, source: &'a Path) -> Result<Self, CliError> {
        let world = source
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| invalid("expected a world filename"))?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(dir) {
            Ok(()) => sync_dir(transfer::parent(dir))?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(transfer::io(e)),
        }
        let meta = fs::symlink_metadata(dir).map_err(transfer::io)?;
        if !meta.is_dir() {
            return Err(invalid("archive destination must be a directory"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(invalid("archive directory must be private (0700)"));
            }
        }
        let src = source.canonicalize().map_err(transfer::io)?;
        let src_dir = src
            .parent()
            .ok_or_else(|| invalid("expected a source journal file"))?;
        #[cfg(unix)]
        let same_dir = {
            use std::os::unix::fs::MetadataExt;
            let m = src_dir.metadata().map_err(transfer::io)?;
            (m.dev(), m.ino()) == (meta.dev(), meta.ino())
        };
        #[cfg(not(unix))]
        let same_dir = src_dir == dir.canonicalize().map_err(transfer::io)?;
        if same_dir {
            return Err(invalid(
                "source journal must reside outside its archive directory",
            ));
        }
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let lock = opts.open(dir.join(".archive.lock")).map_err(transfer::io)?;
        if !lock.metadata().map_err(transfer::io)?.is_file() {
            return Err(invalid("invalid archive lock"));
        }
        lock.try_lock()
            .map_err(|_| invalid("archive directory already in use"))?;
        let mut segments = vec![];
        let mut has_base = false;
        let mut record = None;
        for entry in dir.read_dir().map_err(transfer::io)? {
            let entry = entry.map_err(transfer::io)?;
            let name = entry.file_name();
            let n = name
                .to_str()
                .ok_or_else(|| invalid("unexpected archive entry"))?;
            let ty = entry.file_type().map_err(transfer::io)?;
            if ty.is_dir() && n.starts_with(".kala-transfer-") {
                continue;
            }
            if !ty.is_file() {
                return Err(invalid("unexpected non-file archive entry"));
            }
            match n {
                "base.kala" => has_base = true,
                ".archive.lock" => {}
                "cursor.json" => {
                    let f = File::open(entry.path()).map_err(transfer::io)?;
                    if f.metadata().map_err(transfer::io)?.len() > 4096 {
                        return Err(invalid("invalid archive cursor"));
                    }
                    record = Some(
                        serde_json::from_reader::<_, Record>(f.take(4097))
                            .map_err(|_| invalid("invalid archive cursor"))?,
                    );
                }
                n if n.ends_with(".seg") => segments.push(entry.path()),
                _ => return Err(invalid("unexpected file in archive directory")),
            }
        }
        let base = dir.join("base.kala");
        let mut d = Self {
            dir,
            source,
            world,
            anchor: base.clone(),
            through: 0,
            _lock: lock,
        };
        if !has_base {
            if record.is_some() || !segments.is_empty() {
                return Err(invalid("archive base is missing"));
            }
            let stage = transfer::Staging::new(&base)?;
            let mut f = transfer::private_file(&stage.path)?;
            let info = journal::replica_image(source, None, None, &mut f)
                .map_err(|e| CliError::at_path(source, &e))?;
            f.sync_all().map_err(transfer::io)?;
            drop(f);
            World::open_read_only(&stage.path)
                .map_err(|_| invalid("archive base failed replay validation"))?;
            stage.place(&base, false, true)?;
            sync_dir(dir)?;
            d.through = info.through.0;
            d.save()?;
            return Ok(d);
        }
        segments.sort();
        let ends =
            journal::inventory(&base, &segments).map_err(|e| CliError::at_path(&base, &e))?;
        for (seg, txs) in segments.iter().zip(ends.windows(2)) {
            if seg.file_name().and_then(|n| n.to_str()) != Some(&name(txs[0].0 + 1, txs[1].0)) {
                return Err(invalid(
                    "archive segment filename disagrees with its verified contents",
                ));
            }
        }
        if let Some(rec) = record.as_ref() {
            let saved = std::iter::once(&base)
                .chain(&segments)
                .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(&rec.anchor))
                .ok_or_else(|| invalid("recorded archive segment is missing"))?;
            if rec.version != 1 || rec.world != world || rec.sha256 != digest(saved)? {
                return Err(invalid(
                    "archive cursor does not match this world and history",
                ));
            }
        } else if !segments.is_empty() {
            return Err(invalid("archive cursor is missing"));
        }
        d.anchor = segments.pop().unwrap_or(base);
        d.through = ends.last().expect("inventory includes base").0;
        // Adopt any complete segments left by a crash after file publication.
        // Check them against the operator's source before moving the cursor.
        if record.as_ref().is_none_or(|r| {
            Some(r.anchor.as_str()) != d.anchor.file_name().and_then(|n| n.to_str())
        }) {
            journal::export(source, &d.anchor, std::io::sink())
                .map_err(|e| CliError::at_path(source, &e))?;
            d.save()?;
        }
        Ok(d)
    }

    fn save(&self) -> Result<(), CliError> {
        let path = self.dir.join("cursor.json");
        let stage = transfer::Staging::new(&path)?;
        let mut f = transfer::private_file(&stage.path)?;
        let record = Record {
            version: 1,
            world: self.world.to_owned(),
            anchor: self
                .anchor
                .file_name()
                .and_then(|n| n.to_str())
                .expect("internal archive name")
                .to_owned(),
            sha256: digest(&self.anchor)?,
        };
        serde_json::to_writer(&mut f, &record)
            .map_err(|_| invalid("cannot write archive cursor"))?;
        f.write_all(b"\n")
            .and_then(|()| f.sync_all())
            .map_err(transfer::io)?;
        drop(f);
        stage.place(&path, true, true)?;
        sync_dir(self.dir)
    }

    fn update(&mut self) -> Result<(), CliError> {
        let stage = transfer::Staging::new(&self.dir.join("pending"))?;
        let mut file = transfer::private_file(&stage.path)?;
        let range = journal::export(self.source, &self.anchor, &mut file)
            .map_err(|e| CliError::at_path(self.source, &e))?;
        if let Some((first, last)) = range {
            if self.through.checked_add(1) != Some(first.0) {
                return Err(invalid("archive cursor diverged"));
            }
            let path = self.dir.join(name(first.0, last.0));
            file.sync_all().map_err(transfer::io)?;
            drop(file);
            stage.place(&path, false, true)?;
            sync_dir(self.dir)?;
            self.anchor = path;
            self.through = last.0;
            self.save()?;
            eprintln!(
                "event=archive_segment_published first_tx={} last_tx={}",
                first.0, last.0
            );
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    inode: (u64, u64, i64, i64),
}
fn stamp(path: &Path) -> Result<Stamp, CliError> {
    let m = fs::metadata(path).map_err(transfer::io)?;
    Ok(Stamp {
        len: m.len(),
        modified: m.modified().map_err(transfer::io)?,
        #[cfg(unix)]
        inode: {
            use std::os::unix::fs::MetadataExt;
            (m.dev(), m.ino(), m.ctime(), m.ctime_nsec())
        },
    })
}
pub(super) fn run(source: &Path, dir: &Path, follow: bool) -> Result<String, CliError> {
    let mut archive = Directory::open(dir, source)?;
    let mut last = None;
    loop {
        let current = stamp(source)?;
        if last.as_ref() != Some(&current) {
            archive.update()?;
            last = Some(current);
        }
        if !follow {
            return Ok(format!("archive current through tx#{}\n", archive.through));
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

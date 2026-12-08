//! Disposable snapshots of indexes, catalog, correction chains and kept entries.
//! Opening a checkpoint hashes the covered journal bytes. Only transactions
//! following a verified prefix need journal decoding and semantic replay.
use super::*;
use borsh::{BorshDeserialize, BorshSerialize};
use ring::digest::{Context, SHA256};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};

const MAGIC: [u8; 8] = *b"KALACK04";
type Snapshot = (Catalog, Indexes, HashMap<EntryId, Chain>, Vec<EntryInfo>);

#[derive(BorshSerialize, BorshDeserialize, PartialEq, Eq)]
struct Format {
    magic: [u8; 8],
    journal: u32,
    fold: (u64, u64, u64),
    normalization: (u8, u8, u8),
}

impl Format {
    fn current() -> Self {
        Self {
            magic: MAGIC,
            journal: log::LOG_FORMAT_VERSION,
            fold: caseless::UNICODE_VERSION,
            normalization: unicode_normalization::UNICODE_VERSION,
        }
    }
}

#[derive(BorshSerialize, BorshDeserialize)]
struct Header {
    format: Format,
    identity: (u64, u64),
    tx: TxId,
    entry_count: u64,
    end: u64,
    offset: u64,
    chain: u32,
    journal_digest: [u8; 32],
    payload_digest: [u8; 32],
}

impl Header {
    fn count(&self, entries: &[LogEntry]) -> Option<usize> {
        let count = usize::try_from(self.entry_count).ok()?;
        let last = entries.get(count.checked_sub(1)?)?;
        matches!(last.body, EntryBody::Commit { tx, checksum, .. } if tx == self.tx && checksum == self.chain).then_some(count)
    }
}

fn identity(file: &File) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok((0, 0))
    }
}

fn cache_paths(path: &Path) -> [PathBuf; 2] {
    [".checkpoint.0", ".checkpoint.1"].map(|suffix| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        name.into()
    })
}

fn open_cache(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, open};
        use std::os::unix::fs::MetadataExt;
        let fd = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let file = File::from(fd);
        let m = file.metadata()?;
        // A process may load serialized native structures only from a
        // regular private file written by its own OS identity.
        if !m.is_file() || m.uid() != rustix::process::geteuid().as_raw() || m.mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        // Cache files inherit the journal directory's access control.
        if !path.symlink_metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        File::open(path)
    }
}

fn header(path: &Path, log: &File) -> Option<(Header, File)> {
    let mut f = open_cache(path).ok()?;
    let h = Header::deserialize_reader(&mut f).ok()?;
    if h.format != Format::current()
        || h.identity != identity(log).ok()?
        || h.end > log.metadata().ok()?.len()
    {
        return None;
    }
    Some((h, f))
}

fn checksum(context: Context) -> [u8; 32] {
    context
        .finish()
        .as_ref()
        .try_into()
        .expect("SHA-256 is 32 bytes")
}

// Checksum the fixed header (including the journal digest) together with
// the payload. A torn write or damage to metadata also invalidates the cache.
fn payload_context(h: &Header) -> io::Result<Context> {
    let mut context = Context::new(&SHA256);
    context.update(&borsh::to_vec(&(
        &h.format,
        h.identity,
        h.tx,
        h.entry_count,
        h.end,
        h.offset,
        h.chain,
        h.journal_digest,
    ))?);
    Ok(context)
}

fn hash_range(
    mut file: &File,
    offset: u64,
    len: u64,
    mut context: Context,
) -> io::Result<[u8; 32]> {
    file.seek(SeekFrom::Start(offset))?;
    let mut source = file.take(len);
    let mut buf = [0; 32768];
    loop {
        let n = source.read(&mut buf)?;
        if n == 0 {
            break;
        }
        context.update(&buf[..n]);
    }
    if source.limit() != 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(checksum(context))
}

struct HashWriter<W> {
    file: W,
    context: Context,
}

impl<W: Write> Write for HashWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.file.write(bytes)?;
        self.context.update(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn verified_payload(
    mut cache: File,
    h: &Header,
    log: &File,
) -> io::Result<BufReader<io::Take<File>>> {
    if hash_range(log, 0, h.end, Context::new(&SHA256))? != h.journal_digest {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let offset = cache.stream_position()?;
    let len = cache
        .metadata()?
        .len()
        .checked_sub(offset)
        .ok_or(io::ErrorKind::InvalidData)?;
    if hash_range(&cache, offset, len, payload_context(h)?)? != h.payload_digest {
        return Err(io::ErrorKind::InvalidData.into());
    }
    cache.seek(SeekFrom::Start(offset))?;
    Ok(BufReader::new(cache.take(len)))
}

impl World {
    /// Persist the derived state of this handle at its committed prefix. The
    /// journal is never changed. The temporary file and directory are synced;
    /// the older of two generations is replaced only after writing succeeds.
    pub fn checkpoint(&self) -> Result<u64, Error> {
        let path = self
            .journal
            .log
            .as_ref()
            .map(|log| log.path())
            .or_else(|| self.journal.reader.as_ref().map(|r| r.path.as_path()))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "checkpoint requires a file-backed world",
                )
            })?;
        let tip = self.journal.chain_tip().ok_or(Error::LogDiverged)?;
        let log = log::LogFile::open(path)?;
        // A bounded shared lock prevents an unfsynced or withdrawn commit
        // from acquiring a durable cache through a lock-free reader.
        let _lock = log
            .settle_lock(self.busy_timeout())?
            .ok_or(Error::WorldLocked)?;
        if !log::chain_tip_holds(path, &tip)? {
            return Err(Error::LogDiverged);
        }
        if self.recovery().cause == Some(CutCause::Damaged) {
            return Err(Error::RecoveryUnacknowledged);
        }
        // The tip is durable. Scanning the known prefix and building the
        // sidecar can run concurrently with new commits beyond that tip.
        drop(_lock);
        let mut h = Header {
            format: Format::current(),
            identity: identity(log.file())?,
            tx: tip.tx,
            entry_count: self.journal.next_entry().0 - 1,
            end: tip.end,
            offset: tip.offset,
            chain: tip.checksum,
            journal_digest: log::checkpoint_digest(log.file(), tip, self.journal.entries())?,
            payload_digest: [0; 32],
        };
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        h.serialize(&mut temp)?;
        let mut sink = HashWriter {
            file: temp.as_file_mut(),
            context: payload_context(&h)?,
        };
        {
            let mut buf = BufWriter::new(&mut sink);
            borsh::to_writer(
                &mut buf,
                &(
                    &self.catalog,
                    &self.indexes,
                    &self.journal.chains,
                    self.journal.entries(),
                ),
            )?;
            buf.flush()?;
        }
        h.payload_digest = checksum(sink.context);
        temp.seek(SeekFrom::Start(0))?;
        h.serialize(&mut temp)?;
        temp.as_file().sync_all()?;
        #[cfg(feature = "test-hooks")]
        log::fire_hook(log::LogHook::CheckpointSynced);
        // Concurrent publishers choose their slot under the journal lock.
        // An older handle cannot evict a newer published prefix, and a
        // renamed or truncated journal cannot receive this sidecar.
        log::with_checkpoint_lock(path, self.busy_timeout(), || -> Result<u64, Error> {
            if !log.names_path(path)? || !log::chain_tip_holds(path, &tip)? {
                return Err(Error::LogDiverged);
            }
            let paths = cache_paths(path);
            // Repair or replace the same generation in place, retaining a
            // distinct older fallback across repeated manual checkpoints.
            let slot = paths
                .iter()
                .find(|p| header(p, log.file()).is_some_and(|(old, _)| old.end == tip.end))
                .or_else(|| {
                    paths
                        .iter()
                        .min_by_key(|p| header(p, log.file()).map(|(h, _)| h.end))
                })
                .expect("two slots");
            if header(slot, log.file()).is_some_and(|(older, _)| older.end > tip.end) {
                return Ok(tip.end);
            }
            temp.persist(slot).map_err(|e| e.error)?;
            #[cfg(feature = "test-hooks")]
            log::fire_hook(log::LogHook::CheckpointPublished);
            #[cfg(unix)]
            File::open(dir)?.sync_all()?;
            Ok(tip.end)
        })?
        .ok_or(Error::LogDiverged)?
    }

    /// Most recent compatible checkpoint offset, for scheduling. Its header
    /// is cheap to read; open verifies the contents before using them.
    pub fn checkpoint_offset(path: &Path) -> Option<u64> {
        let file = log::LogFile::open(path).ok()?;
        cache_paths(path)
            .iter()
            .filter_map(|p| header(p, file.file()).map(|(h, _)| h.end))
            .max()
    }

    /// Check both existing generations independently against a semantic
    /// replay of the authoritative journal prefix. Missing caches are normal.
    /// Returns the paths of unusable generations for doctor to report.
    pub fn invalid_checkpoints(path: &Path) -> Result<Vec<PathBuf>, Error> {
        let slots = cache_paths(path);
        if slots
            .iter()
            .all(|p| matches!(p.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound))
        {
            return Ok(Vec::new());
        }
        let log = log::LogFile::open(path)?;
        let entries = log.scan()?.entries;
        let mut invalid = Vec::new();
        for slot in slots {
            if matches!(slot.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound) {
                continue;
            }
            let valid = header(&slot, log.file()).and_then(|(h, cache)| {
                let count = h.count(&entries)?;
                verified_payload(cache, &h, log.file()).ok()?;
                let reference = World::replay(&entries[..count]).ok()?;
                let mut sink = HashWriter {
                    file: io::sink(),
                    context: payload_context(&h).ok()?,
                };
                {
                    let mut buf = BufWriter::new(&mut sink);
                    borsh::to_writer(
                        &mut buf,
                        &(
                            &reference.catalog,
                            &reference.indexes,
                            &reference.journal.chains,
                            reference.journal.entries(),
                        ),
                    )
                    .ok()?;
                    buf.flush().ok()?;
                }
                (checksum(sink.context) == h.payload_digest).then_some(())
            });
            if valid.is_none() {
                invalid.push(slot);
            }
        }
        Ok(invalid)
    }

    /// Load the newest snapshot whose exact source prefix and complete native
    /// payload verify. A miss leaves the ordinary whole-journal path available.
    pub(super) fn verified_checkpoint(path: &Path, file: &File) -> Option<(Self, log::ChainTip)> {
        let mut candidates: Vec<_> = cache_paths(path)
            .iter()
            .filter_map(|p| header(p, file))
            .collect();
        candidates.sort_by_key(|(h, _)| std::cmp::Reverse(h.end));
        for (h, f) in candidates {
            let Ok((catalog, indexes, chains, entries)) = verified_payload(f, &h, file)
                .and_then(|mut source| borsh::from_reader::<_, Snapshot>(&mut source))
            else {
                continue;
            };
            if entries.len() as u64 != h.entry_count || !entries.last().is_some_and(|e|
                e.id.0 == h.entry_count && e.tx == h.tx && matches!(e.body, EntryBody::Commit {tx,checksum} if tx == h.tx && checksum == h.chain)) {
                continue;
            }
            let tip = log::ChainTip {
                tx: h.tx,
                offset: h.offset,
                end: h.end,
                checksum: h.chain,
            };
            let mut journal = Journal::in_memory();
            journal.chains = chains;
            journal.entries = entries;
            journal.set_latest_tx(h.tx);
            let world = Self {
                catalog,
                indexes,
                neighbor_snapshots: None,
                journal,
                gate: WriteGate::open(),
            };
            return Some((world, tip));
        }
        None
    }
}

//! Disposable snapshots of indexes, catalog, correction chains and kept entries.
//! Opening a checkpoint hashes the covered journal bytes. Only transactions
//! following a verified prefix need journal decoding and semantic replay.
mod delta;
mod shared;
use super::catalog::Catalog;
use super::journal::{Journal, StoredEntry};
use super::write_gate::WriteGate;
use super::{CutCause, TxId, World};
use crate::error::Error;
use crate::log::{self, EntryBody, EntryId, LogEntry};
use crate::store::PrefixVec;
use borsh::{BorshDeserialize, BorshSerialize};
use ring::digest::{Context, SHA256};
use shared::BaseKey;
#[cfg(feature = "test-hooks")]
pub use shared::BaseRegistry;
pub(super) use shared::{BaseProvider, DecodedBase, Unshared, process_bases};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAGIC: [u8; 8] = *b"KALACK04";
// The final field of both checkpoint payloads is the original Borsh
// Vec<EntryInfo>. Stream it to/from compact rows without a second journal.
fn write_entries<'a>(
    w: &mut impl Write,
    preceding: u64,
    count: usize,
    entries: impl Iterator<Item = &'a StoredEntry>,
) -> io::Result<()> {
    u32::try_from(count)
        .map_err(io::Error::other)?
        .serialize(w)?;
    let mut written = 0;
    for (i, entry) in entries.enumerate() {
        EntryId(preceding + i as u64 + 1).serialize(w)?;
        entry.serialize(w)?;
        written += 1;
    }
    if written != count {
        return Err(io::Error::other("entry count changed while encoding"));
    }
    Ok(())
}

fn read_entries(r: &mut impl Read, preceding: u64, total: u64) -> io::Result<Vec<StoredEntry>> {
    let count = u32::deserialize_reader(r)?;
    if preceding.checked_add(u64::from(count)) != Some(total) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // Grow with decoded rows, capped at the final count. A bogus count must
    // not allocate a whole journal before we have read even its first entry.
    let mut entries = Vec::new();
    for offset in 0..u64::from(count) {
        if EntryId::deserialize_reader(r)?.0 != preceding + offset + 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let entry = StoredEntry::deserialize_reader(r)?;
        if entries.len() == entries.capacity() {
            let remaining = count as usize - entries.len();
            entries
                .try_reserve_exact(remaining.min(entries.len().max(1)))
                .map_err(io::Error::other)?;
        }
        entries.push(entry);
    }
    if r.read(&mut [0])? != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(entries)
}

/// Identity of the immutable tables underneath this handle's overlays.
#[derive(Clone, Copy, Debug)]
pub(super) struct Anchor {
    tx: TxId,
    end: u64,
    entry_count: u64,
    payload_digest: [u8; 32],
    bytes: u64,
    /// The base's commit checksum and the digest of the journal bytes it
    /// covers, both verified when this handle loaded the base.
    chain: u32,
    journal_digest: [u8; 32],
}

/// Why a cumulative delta could not be taken from, or published for, a
/// handle. The caller publishes through [`World::checkpoint_incremental`]
/// on a freshly opened handle instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeltaSkip {
    /// The handle was not opened from a full checkpoint, or holds nothing
    /// after it.
    NoBase,
    /// The delta exceeds the allowed share of its base. A full generation
    /// is due.
    TooLarge,
    /// The journal or the published base is no longer the one this image
    /// was taken from.
    Diverged,
}

/// The changes of one handle since its full checkpoint, detached from the
/// handle: see [`World::checkpoint_delta_image`]. It holds the changed index
/// rows and the entries after the base, so its size follows the tail.
pub struct DeltaImage {
    path: PathBuf,
    busy: std::time::Duration,
    damaged: bool,
    base: Anchor,
    tip: log::ChainTip,
    limit: u64,
    image: delta::Image,
}

impl std::fmt::Debug for DeltaImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeltaImage")
            .field("path", &self.path)
            .field("tip", &self.tip)
            .finish_non_exhaustive()
    }
}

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
    fn matches_last_entry(&self, last: Option<&StoredEntry>) -> bool {
        last.is_some_and(|e| {
            e.tx == self.tx && matches!(e.body, EntryBody::Commit { tx, checksum } if tx == self.tx && checksum == self.chain)
        })
    }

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
    let mut expected = Format::current();
    if h.format.magic == delta::MAGIC {
        expected.magic = delta::MAGIC;
    }
    if h.format != expected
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

fn verified_payload(cache: File, h: &Header, log: &File) -> io::Result<BufReader<io::Take<File>>> {
    verified_payload_from(cache, h, log, 0)
}

fn verified_payload_from(
    mut cache: File,
    h: &Header,
    log: &File,
    start: u64,
) -> io::Result<BufReader<io::Take<File>>> {
    let journal_len = h.end.checked_sub(start).ok_or(io::ErrorKind::InvalidData)?;
    let offset = cache.stream_position()?;
    let len = cache
        .metadata()?
        .len()
        .checked_sub(offset)
        .ok_or(io::ErrorKind::InvalidData)?;
    let journal_hash = || hash_range(log, start, journal_len, Context::new(&SHA256));
    let payload_hash = || hash_range(&cache, offset, len, payload_context(h)?);
    // Independent file cursors. Finish both digest checks before decoding
    // any native data, including when the journal or payload is truncated.
    let (journal_digest, payload_digest) = if journal_len.min(len) >= 1024 * 1024 {
        std::thread::scope(|scope| -> io::Result<_> {
            let job = std::thread::Builder::new()
                .name("kala-journal-digest".into())
                .spawn_scoped(scope, journal_hash);
            let payload = payload_hash()?;
            let journal = match job {
                Ok(job) => job
                    .join()
                    .map_err(|_| io::Error::other("journal digest worker failed"))??,
                Err(_) => journal_hash()?,
            };
            Ok((journal, payload))
        })?
    } else {
        (journal_hash()?, payload_hash()?)
    };
    if journal_digest != h.journal_digest || payload_digest != h.payload_digest {
        return Err(io::ErrorKind::InvalidData.into());
    }
    cache.seek(SeekFrom::Start(offset))?;
    Ok(BufReader::new(cache.take(len)))
}

/// Choose under the publication lock using the headers visible at that moment.
/// A newer published tip makes the staged file redundant.
fn publication_slot(
    heads: &[Option<Header>; 2],
    end: u64,
    anchor: Option<Anchor>,
) -> Result<Option<usize>, Error> {
    if heads
        .iter()
        .flatten()
        .map(|h| h.end)
        .max()
        .is_some_and(|published| published > end)
    {
        return Ok(None);
    }
    let slot = if let Some(a) = anchor {
        // A competing publisher may have rotated away or repaired the
        // base after our handle opened. Never install an orphan delta.
        let Some(base) = heads.iter().position(|h| {
            h.as_ref()
                .is_some_and(|h| h.format.magic == MAGIC && h.payload_digest == a.payload_digest)
        }) else {
            return Err(Error::LogDiverged);
        };
        if heads[1 - base]
            .as_ref()
            .is_some_and(|h| h.format.magic == MAGIC && h.end >= end)
        {
            return Ok(None);
        }
        if heads[1 - base]
            .as_ref()
            .is_some_and(|h| h.format.magic == MAGIC && h.end > a.end)
        {
            return Err(Error::LogDiverged);
        }
        1 - base
    } else {
        // Replace a dependent delta first. Until the rename its base
        // survives, and afterwards either full generation can open.
        heads
            .iter()
            .position(|h| h.as_ref().is_some_and(|h| h.format.magic == delta::MAGIC))
            .or_else(|| {
                heads
                    .iter()
                    .position(|h| h.as_ref().is_some_and(|h| h.end == end))
            })
            .unwrap_or_else(|| {
                usize::from(heads[1].as_ref().map(|h| h.end) < heads[0].as_ref().map(|h| h.end))
            })
    };
    Ok(Some(slot))
}

struct Capped<'a, W> {
    inner: &'a mut W,
    left: u64,
}
impl<W: Write> Write for Capped<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.left {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let n = self.inner.write(bytes)?;
        self.left -= n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn encode(
    temp: &mut tempfile::NamedTempFile,
    h: &Header,
    payload: impl FnOnce(&mut BufWriter<HashWriter<&mut File>>) -> io::Result<()>,
) -> io::Result<[u8; 32]> {
    h.serialize(temp)?;
    let mut sink = BufWriter::new(HashWriter {
        file: temp.as_file_mut(),
        context: payload_context(h)?,
    });
    payload(&mut sink)?;
    sink.flush()?;
    Ok(checksum(
        sink.into_inner().map_err(|e| e.into_error())?.context,
    ))
}

fn sidecar_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn delta_limit(base: &Anchor, percent: u8) -> u64 {
    (u128::from(base.bytes) * u128::from(percent) / 100) as u64
}

fn valid_percent(percent: u8) -> Result<(), Error> {
    if (1..=100).contains(&percent) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "checkpoint delta percentage must be 1 to 100",
    )
    .into())
}

/// Stage a delta payload under its byte cap. `None` when it does not fit.
fn encode_delta(
    temp: &mut tempfile::NamedTempFile,
    h: &Header,
    limit: u64,
    image: &delta::Image,
) -> io::Result<Option<[u8; 32]>> {
    match encode(temp, h, |w| {
        let mut capped = Capped {
            inner: w,
            left: limit.saturating_sub(borsh::object_length(h)? as u64),
        };
        image.write(&mut capped)
    }) {
        Ok(digest) => Ok(Some(digest)),
        Err(e) if e.kind() == io::ErrorKind::FileTooLarge => Ok(None),
        Err(e) => Err(e),
    }
}

/// Complete the staged file, sync it and rename it into a generation slot.
/// Concurrent publishers choose their slot under the journal lock. An older
/// handle cannot evict a newer published prefix, and a renamed or truncated
/// journal cannot receive this sidecar.
fn publish_staged(
    mut temp: tempfile::NamedTempFile,
    h: &Header,
    path: &Path,
    log: &log::LogFile,
    anchor: Option<Anchor>,
    busy: std::time::Duration,
) -> Result<u64, Error> {
    let tip = log::ChainTip {
        tx: h.tx,
        offset: h.offset,
        end: h.end,
        checksum: h.chain,
    };
    temp.seek(SeekFrom::Start(0))?;
    h.serialize(&mut temp)?;
    {
        let _timed = log::time_phase(log::Phase::TempSync);
        temp.as_file().sync_all()?;
    }
    #[cfg(feature = "test-hooks")]
    log::fire_hook(log::LogHook::CheckpointSynced);
    log::with_checkpoint_lock(path, busy, || -> Result<u64, Error> {
        let publishing = log::time_phase(log::Phase::Publish);
        if !log.names_path(path)? || !log::chain_tip_holds(path, &tip)? {
            return Err(Error::LogDiverged);
        }
        let paths = cache_paths(path);
        let heads = paths
            .each_ref()
            .map(|p| header(p, log.file()).map(|(h, _)| h));
        let Some(slot) = publication_slot(&heads, tip.end, anchor)? else {
            return Ok(tip.end);
        };
        let slot = &paths[slot];
        temp.persist(slot).map_err(|e| e.error)?;
        #[cfg(feature = "test-hooks")]
        log::fire_hook(log::LogHook::CheckpointPublished);
        drop(publishing);
        #[cfg(unix)]
        {
            let _timed = log::time_phase(log::Phase::DirSync);
            File::open(sidecar_dir(path))?.sync_all()?;
        }
        Ok(tip.end)
    })?
    .ok_or(Error::LogDiverged)?
}

impl DeltaImage {
    /// The journal offset this image covers.
    pub fn end(&self) -> u64 {
        self.tip.end
    }

    /// Publish this image as a cumulative delta beside its base, without the
    /// handle it was taken from. Returns the covered journal end, as
    /// [`World::checkpoint_incremental`] does, or the reason the caller
    /// should publish from a freshly opened handle instead. Nothing is
    /// published in that case.
    ///
    /// The journal before the base must still hash to the digest verified
    /// when the handle loaded that base. Every later transaction is decoded
    /// and compared with the entries in the image.
    pub fn publish(&self) -> Result<Result<u64, DeltaSkip>, Error> {
        let (path, tip, a) = (self.path.as_path(), self.tip, self.base);
        let log = log::LogFile::open(path)?;
        {
            // As for a handle: only a durable tip may acquire a cache.
            let _lock = log.settle_lock(self.busy)?.ok_or(Error::WorldLocked)?;
            if !log::chain_tip_holds(path, &tip)? {
                return Ok(Err(DeltaSkip::Diverged));
            }
            if self.damaged {
                return Err(Error::RecoveryUnacknowledged);
            }
        }
        // The published base must still be the generation this handle
        // verified, payload included: a fresh reader would have rehashed it.
        // Publication checks its identity again under the lock.
        let based = cache_paths(path).iter().any(|slot| {
            header(slot, log.file()).is_some_and(|(h, mut cache)| {
                let mut payload = || -> io::Result<[u8; 32]> {
                    let offset = cache.stream_position()?;
                    let len = cache.metadata()?.len().saturating_sub(offset);
                    hash_range(&cache, offset, len, payload_context(&h)?)
                };
                h.format.magic == MAGIC
                    && h.payload_digest == a.payload_digest
                    && h.journal_digest == a.journal_digest
                    && (h.tx, h.end, h.entry_count, h.chain)
                        == (a.tx, a.end, a.entry_count, a.chain)
                    && payload().is_ok_and(|digest| digest == a.payload_digest)
            })
        });
        if !based {
            return Ok(Err(DeltaSkip::Diverged));
        }
        let entries = self.image.entries();
        let base = log::ChainTip {
            tx: a.tx,
            offset: 0,
            end: a.end,
            checksum: a.chain,
        };
        let history = entries
            .iter()
            .zip(a.entry_count + 1..)
            .map(|(e, id)| (EntryId(id), e.tx, &e.body));
        let suffix = match log::checkpoint_suffix_digest(
            log.file(),
            base,
            a.entry_count,
            &a.journal_digest,
            tip,
            history,
        ) {
            Ok(digest) => digest,
            Err(Error::LogDiverged) => return Ok(Err(DeltaSkip::Diverged)),
            Err(e) => return Err(e),
        };
        let mut format = Format::current();
        format.magic = delta::MAGIC;
        let mut h = Header {
            format,
            identity: identity(log.file())?,
            tx: tip.tx,
            entry_count: a.entry_count + entries.len() as u64,
            end: tip.end,
            offset: tip.offset,
            chain: tip.checksum,
            journal_digest: suffix,
            payload_digest: [0; 32],
        };
        let mut temp = tempfile::NamedTempFile::new_in(sidecar_dir(path))?;
        let Some(digest) = encode_delta(&mut temp, &h, self.limit, &self.image)? else {
            return Ok(Err(DeltaSkip::TooLarge));
        };
        h.payload_digest = digest;
        match publish_staged(temp, &h, path, &log, Some(a), self.busy) {
            Ok(end) => Ok(Ok(end)),
            Err(Error::LogDiverged) => Ok(Err(DeltaSkip::Diverged)),
            Err(e) => Err(e),
        }
    }
}

impl World {
    fn write_snapshot(&self, w: &mut impl Write) -> io::Result<()> {
        (&self.catalog, &self.indexes, &self.journal.chains).serialize(w)?;
        let entries = self.journal.entries();
        write_entries(w, 0, entries.len(), entries.iter())
    }

    fn snapshot_digest(&self, h: &Header) -> io::Result<[u8; 32]> {
        let mut sink = HashWriter {
            file: io::sink(),
            context: payload_context(h)?,
        };
        let mut buf = BufWriter::new(&mut sink);
        self.write_snapshot(&mut buf)?;
        buf.flush()?;
        drop(buf);
        Ok(checksum(sink.context))
    }

    /// Persist the derived state of this handle at its committed prefix. The
    /// journal is never changed. The temporary file and directory are synced;
    /// the older of two generations is replaced only after writing succeeds.
    pub fn checkpoint(&self) -> Result<u64, Error> {
        self.save_checkpoint(None)
    }

    /// Publish a cumulative delta if this handle has a verified full base and
    /// the encoded delta fits the given percentage of its file size (1–100).
    /// Otherwise publish a full generation. Returns the covered journal end.
    pub fn checkpoint_incremental(&self, max_delta_percent: u8) -> Result<u64, Error> {
        valid_percent(max_delta_percent)?;
        self.save_checkpoint(Some(max_delta_percent))
    }

    /// Copy what a cumulative delta at this handle's committed tip needs,
    /// so that [`DeltaImage::publish`] can write it after the handle is
    /// released or has moved on. Reads no file. The cost follows the changes
    /// since the handle's full checkpoint, not the world.
    ///
    /// The inner error says why this handle cannot source a delta within
    /// `max_delta_percent` (1–100) of its base: publish through
    /// [`World::checkpoint_incremental`] on another handle instead.
    pub fn checkpoint_delta_image(
        &self,
        max_delta_percent: u8,
    ) -> Result<Result<DeltaImage, DeltaSkip>, Error> {
        valid_percent(max_delta_percent)?;
        let path = self.checkpoint_path()?;
        let tip = self.journal.chain_tip().ok_or(Error::LogDiverged)?;
        let Some(base) = self.delta_base(&tip) else {
            return Ok(Err(DeltaSkip::NoBase));
        };
        let limit = delta_limit(&base, max_delta_percent);
        let image = match delta::Image::collect(self, &base, limit)? {
            Ok(image) => image,
            Err(skip) => return Ok(Err(skip)),
        };
        Ok(Ok(DeltaImage {
            path: path.to_owned(),
            busy: self.busy_timeout(),
            damaged: self.recovery().cause == Some(CutCause::Damaged),
            base,
            tip,
            limit,
            image,
        }))
    }

    fn checkpoint_path(&self) -> Result<&Path, Error> {
        self.journal
            .log
            .as_ref()
            .map(|log| log.path())
            .or_else(|| self.journal.reader.as_ref().map(|r| r.path.as_path()))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "checkpoint requires a file-backed world",
                )
                .into()
            })
    }

    /// The verified full generation under this handle, if `tip` is past it.
    fn delta_base(&self, tip: &log::ChainTip) -> Option<Anchor> {
        self.journal
            .checkpoint_base
            .filter(|a| a.end < tip.end && a.tx < tip.tx)
    }

    fn save_checkpoint(&self, percent: Option<u8>) -> Result<u64, Error> {
        let path = self.checkpoint_path()?;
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
        let mut anchor = self.delta_base(&tip).zip(percent);
        let (full_digest, suffix_digest) = {
            let _timed = log::time_phase(log::Phase::Digest);
            log::checkpoint_digests(
                log.file(),
                tip,
                self.journal
                    .indexed_entries()
                    .map(|(id, e)| (id, e.tx, &e.body)),
                anchor.map(|(a, _)| a.end),
            )?
        };
        let mut h = Header {
            format: Format::current(),
            identity: identity(log.file())?,
            tx: tip.tx,
            entry_count: self.journal.next_entry().0 - 1,
            end: tip.end,
            offset: tip.offset,
            chain: tip.checksum,
            journal_digest: full_digest,
            payload_digest: [0; 32],
        };
        let mut temp = tempfile::NamedTempFile::new_in(sidecar_dir(path))?;
        let encoding = log::time_phase(log::Phase::Encode);
        if let Some(((a, percent), suffix)) = anchor.zip(suffix_digest) {
            h.format.magic = delta::MAGIC;
            h.journal_digest = suffix;
            let limit = delta_limit(&a, percent);
            // A handle and a detached image share one encoder.
            let staged = match delta::Image::collect(self, &a, limit)? {
                Ok(image) => encode_delta(&mut temp, &h, limit, &image)?,
                Err(_) => None,
            };
            match staged {
                Some(digest) => h.payload_digest = digest,
                None => {
                    temp.as_file_mut().set_len(0)?;
                    temp.seek(SeekFrom::Start(0))?;
                    h.format.magic = MAGIC;
                    h.journal_digest = full_digest;
                    anchor = None;
                }
            }
        }
        if anchor.is_none() {
            h.payload_digest = encode(&mut temp, &h, |w| self.write_snapshot(w))?;
        }
        drop(encoding);
        publish_staged(
            temp,
            &h,
            path,
            &log,
            anchor.map(|(a, _)| a),
            self.busy_timeout(),
        )
    }

    /// Most recent compatible checkpoint offset, for scheduling. Its header
    /// is cheap to read; open verifies the contents before using them.
    pub fn checkpoint_offset(path: &Path) -> Option<u64> {
        let file = log::LogFile::open(path).ok()?;
        let mut full = None;
        let mut delta = None;
        for slot in cache_paths(path) {
            if let Some((h, mut f)) = header(&slot, file.file()) {
                if h.format.magic == MAGIC {
                    if full.is_none_or(|(end, _)| h.end > end) {
                        full = Some((h.end, h.payload_digest));
                    }
                } else if let Ok(base) = <[u8; 32]>::deserialize_reader(&mut f) {
                    delta = Some((h.end, base));
                }
            }
        }
        let (end, digest) = full?;
        Some(
            delta
                .filter(|(tip, base)| *base == digest && *tip > end)
                .map_or(end, |(tip, _)| tip),
        )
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
                let reference = World::replay(&entries[..count]).ok()?;
                if h.format.magic == MAGIC {
                    verified_payload(cache, &h, log.file()).ok()?;
                    (reference.snapshot_digest(&h).ok()? == h.payload_digest).then_some(())
                } else {
                    let reference_digest = reference.snapshot_digest(&h).ok()?;
                    let other = cache_paths(path).into_iter().find(|p| p != &slot)?;
                    let (b, f) = header(&other, log.file())?;
                    // Check the file's own bytes, not a copy another handle decoded.
                    let mut world = Self::load_base(&b, f, log.file(), &Unshared)?;
                    delta::load(&h, cache, log.file(), &b, &mut world)?;
                    let actual = world.snapshot_digest(&h).ok()?;
                    (actual == reference_digest).then_some(())
                }
            });
            if valid.is_none() {
                invalid.push(slot);
            }
        }
        Ok(invalid)
    }

    /// Load the newest snapshot whose exact source prefix and complete native
    /// payload verify. A miss leaves the ordinary whole-journal path available.
    ///
    /// `bases` may supply the decoded form of a full generation whose file
    /// has just verified, so handles on one file hold it once.
    pub(super) fn verified_checkpoint(
        path: &Path,
        file: &File,
        bases: &dyn BaseProvider,
    ) -> Option<(Self, log::ChainTip)> {
        let mut candidates: Vec<_> = cache_paths(path)
            .iter()
            .filter_map(|p| header(p, file))
            .collect();
        candidates.sort_by_key(|(h, _)| std::cmp::Reverse(h.end));
        let mut pending = None;
        for (h, f) in candidates {
            if h.format.magic == delta::MAGIC {
                pending = Some((h, f));
                continue;
            }
            if let Some(mut world) = Self::load_base(&h, f, file, bases) {
                let tip = pending
                    .take()
                    .and_then(|(d, f)| delta::load(&d, f, file, &h, &mut world))
                    .unwrap_or(log::ChainTip {
                        tx: h.tx,
                        offset: h.offset,
                        end: h.end,
                        checksum: h.chain,
                    });
                return Some((world, tip));
            }
        }
        None
    }

    fn load_base(h: &Header, f: File, file: &File, bases: &dyn BaseProvider) -> Option<Self> {
        if h.format.magic != MAGIC {
            return None;
        }
        let bytes = f.metadata().ok()?.len();
        // Both digests of this file are checked here on every load, before
        // any base is looked up: a file that fails never reaches `bases`.
        let mut source = verified_payload(f, h, file).ok()?;
        let catalog = Catalog::deserialize_reader(&mut source).ok()?;
        // The payload digest covers the header fields and every payload
        // byte. A live base under the same digest was decoded from these
        // exact bytes, so decoding them again would only build a second
        // copy of the same tables.
        let key = BaseKey::new(h.identity, h.payload_digest);
        let base = match bases.lookup(&key) {
            Some(base) => base,
            None => {
                let (indexes, chains) = BorshDeserialize::deserialize_reader(&mut source).ok()?;
                let entries = read_entries(&mut source, 0, h.entry_count).ok()?;
                bases.offer(
                    key,
                    Arc::new(DecodedBase {
                        indexes,
                        chains,
                        entries: PrefixVec::over(entries),
                    }),
                )
            }
        };
        if u64::try_from(base.entries.len()).ok() != Some(h.entry_count)
            || !h.matches_last_entry(base.entries.last())
        {
            return None;
        }
        let mut journal = Journal::in_memory();
        // Clones share the base's immutable tables; the overlays start empty.
        journal.chains = base.chains.clone();
        journal.entries = base.entries.clone();
        let indexes = base.indexes.clone();
        journal.checkpoint_base = Some(Anchor {
            tx: h.tx,
            end: h.end,
            entry_count: h.entry_count,
            payload_digest: h.payload_digest,
            bytes,
            chain: h.chain,
            journal_digest: h.journal_digest,
        });
        journal.shared_base = Some(base);
        journal.set_latest_tx(h.tx);
        let world = Self {
            catalog,
            indexes,
            neighbor_snapshots: None,
            warning_cache: Default::default(),
            query_scope: Default::default(),
            journal,
            gate: WriteGate::open(),
        };
        Some(world)
    }
}

#[cfg(test)]
mod tests {
    use super::{read_entries, write_entries};
    use crate::log::{EntryBody, EntryId};
    use crate::world::{EntryInfo, TxId};

    #[test]
    fn compact_rows_keep_the_entry_info_wire_format_and_validate_each_id() {
        for preceding in [0, 100] {
            let legacy: Vec<_> = (1..=3)
                .map(|n| EntryInfo {
                    id: EntryId(preceding + n),
                    tx: TxId(n),
                    body: EntryBody::Commit {
                        tx: TxId(n),
                        checksum: n as u32,
                    },
                })
                .collect();
            let total = preceding + legacy.len() as u64;
            let bytes = borsh::to_vec(&legacy).unwrap();
            let compact = read_entries(&mut bytes.as_slice(), preceding, total).unwrap();
            let mut encoded = Vec::new();
            write_entries(&mut encoded, preceding, compact.len(), compact.iter()).unwrap();
            assert_eq!(encoded, bytes);
            assert_eq!(
                borsh::from_slice::<Vec<EntryInfo>>(&encoded).unwrap(),
                legacy
            );

            let mut invalid = legacy;
            invalid[1].id = invalid[0].id;
            let bytes = borsh::to_vec(&invalid).unwrap();
            assert!(read_entries(&mut bytes.as_slice(), preceding, total).is_err());
            encoded.push(0);
            assert!(read_entries(&mut encoded.as_slice(), preceding, total).is_err());
        }
    }
}

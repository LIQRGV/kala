//! Local, opt-in archival of committed transactions. A segment contains its
//! predecessor cursor, prefix SHA-256, exact journal bytes and a SHA-256
//! covering all fields. Segment
//! files are versioned independently of the journal and contain no indexes.
//! All inputs must be trusted operator files (unkeyed hashes detect damage).
use super::file::read_log_file;
use super::format::{BEGIN_LEN, HEADER_LEN};
use super::scan::{self, ScanFrom};
use super::{LogFile, TxId};
use crate::{CutCause, Error};
use ring::digest::{Context, SHA256, digest};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"KALASEG1";
const HEADER: usize = 36;

fn invalid(msg: &str) -> Error {
    Error::Corrupt(msg.to_owned())
}

// Capture bytes while writers are settled, then release the lock before any
// decoding, output I/O or acquisition of another input's lock.
fn snapshot(path: &Path) -> Result<Vec<u8>, Error> {
    LogFile::open(path)?.settled_bytes()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cursor {
    offset: u64,
    next_tx: u64,
    next_entry: u64,
    link: u32,
}

impl Cursor {
    fn header() -> Self {
        Self {
            offset: HEADER_LEN as u64,
            next_tx: 0,
            next_entry: 1,
            link: super::header_checksum(),
        }
    }

    fn encode(self) -> [u8; HEADER] {
        let mut header = [0; HEADER];
        header[..8].copy_from_slice(MAGIC);
        header[8..16].copy_from_slice(&self.offset.to_le_bytes());
        header[16..24].copy_from_slice(&self.next_tx.to_le_bytes());
        header[24..32].copy_from_slice(&self.next_entry.to_le_bytes());
        header[32..36].copy_from_slice(&self.link.to_le_bytes());
        header
    }
}

// Decode at most one transaction at a time. Use the journal scanner's exact
// commit, chain, entry ID, and recovery rules. The size hint only delimits an
// input slice; it cannot allocate memory or bypass the scanner's checks.
type LastTx<'a> = Option<(u64, &'a [u8])>;

fn walk_last(
    bytes: &[u8],
    cursor: Cursor,
    allow_torn: bool,
) -> Result<(Cursor, LastTx<'_>), Error> {
    let mut last: Option<(usize, usize)> = None;
    let base_offset = cursor.offset;
    let end = walk(bytes, cursor, allow_torn, |_, txn| {
        let start = last.map_or(0, |(s, l)| s + l);
        last = Some((start, txn.len()));
        Ok(())
    })?;
    Ok((
        end,
        last.map(|(s, l)| (base_offset + s as u64, &bytes[s..s + l])),
    ))
}

fn walk(
    mut bytes: &[u8],
    mut cursor: Cursor,
    allow_torn: bool,
    mut committed: impl FnMut(TxId, &[u8]) -> Result<(), Error>,
) -> Result<Cursor, Error> {
    while !bytes.is_empty() {
        let size = match scan::begin_step(bytes) {
            scan::BeginStep::Begin(_, _) => {
                let n = u64::from_le_bytes(bytes[9..17].try_into().unwrap());
                usize::try_from(n)
                    .ok()
                    .and_then(|n| n.checked_add(BEGIN_LEN))
                    .unwrap_or(bytes.len())
                    .min(bytes.len())
            }
            _ => bytes.len(),
        };
        let (txn, rest) = bytes.split_at(size);
        let scan = scan::scan_txns(
            txn,
            ScanFrom {
                offset: cursor.offset,
                next_tx: cursor.next_tx,
                next_entry: cursor.next_entry,
                link: cursor.link,
            },
        )?;
        if allow_torn && scan.cause == Some(CutCause::Torn) {
            break;
        }
        let tip = scan
            .tip
            .filter(|_| scan.cause.is_none() && scan.valid_len == size)
            .ok_or_else(|| invalid("archive input contains a torn or damaged transaction"))?;
        committed(tip.tx, txn)?;
        cursor = Cursor {
            offset: tip.end,
            next_tx: tip.tx.0 + 1,
            next_entry: cursor.next_entry + scan.entries.len() as u64,
            link: tip.checksum,
        };
        bytes = rest;
    }
    Ok(cursor)
}

fn base_cursor(bytes: &[u8]) -> Result<Cursor, Error> {
    let rest = scan::check_header(bytes)?;
    let cursor = walk(rest, Cursor::header(), false, |_, _| Ok(()))?;
    if cursor.next_tx == 0 {
        return Err(invalid("archive base is missing genesis"));
    }
    Ok(cursor)
}

struct Segment<'a> {
    header: &'a [u8; HEADER],
    payload: &'a [u8],
    prefix: &'a [u8; 32],
    hash: [u8; 32],
}

impl<'a> Segment<'a> {
    fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        let (checked, hash) = bytes
            .split_last_chunk::<32>()
            .ok_or_else(|| invalid("truncated archive segment"))?;
        if digest(&SHA256, checked).as_ref() != hash {
            return Err(invalid("archive segment checksum mismatch"));
        }
        let (header, payload) = checked
            .split_first_chunk::<HEADER>()
            .ok_or_else(|| invalid("truncated archive segment header"))?;
        let (prefix, payload) = payload
            .split_first_chunk::<32>()
            .ok_or_else(|| invalid("missing archive prefix hash"))?;
        if !header.starts_with(MAGIC) || payload.is_empty() {
            return Err(invalid("unrecognized or empty archive segment"));
        }
        Ok(Self {
            header,
            payload,
            prefix,
            hash: *hash,
        })
    }

    fn offset(&self) -> Result<usize, Error> {
        let offset = u64::from_le_bytes(self.header[8..16].try_into().unwrap());
        usize::try_from(offset).map_err(|_| invalid("archive offset out of bounds"))
    }
}

fn after_cursor(after: &[u8], source: &[u8]) -> Result<Cursor, Error> {
    if !after.starts_with(MAGIC) {
        if !source.starts_with(after) {
            return Err(invalid("base is not a prefix of the source journal"));
        }
        return base_cursor(after);
    }
    let segment = Segment::parse(after)?;
    let (prefix, tail) = source
        .split_at_checked(segment.offset()?)
        .ok_or_else(|| invalid("previous segment lies beyond the source journal"))?;
    let start = base_cursor(prefix)?;
    if &start.encode() != segment.header
        || digest(&SHA256, prefix).as_ref() != segment.prefix
        || !tail.starts_with(segment.payload)
    {
        return Err(invalid(
            "previous segment does not match the source journal",
        ));
    }
    walk(segment.payload, start, false, |_, _| Ok(()))
}

/// Write the new committed suffix after an exact base journal or previous
/// segment. Returns its inclusive transaction range, or `None` when caught up.
/// The caller publishes the output only after success.
pub fn export(
    world: &Path,
    after: &Path,
    mut output: impl Write,
) -> Result<Option<(TxId, TxId)>, Error> {
    let after = snapshot(after)?;
    let source = snapshot(world)?;
    let start = after_cursor(&after, &source)?;
    let tail = &source[start.offset as usize..];
    let end = walk(tail, start, true, |_, _| Ok(()))?;
    if end == start {
        return Ok(None);
    }
    let header = start.encode();
    let payload = &source[start.offset as usize..end.offset as usize];
    let prefix = digest(&SHA256, &source[..start.offset as usize]);
    let mut hash = Context::new(&SHA256);
    for bytes in [&header[..], prefix.as_ref(), payload] {
        hash.update(bytes);
        output.write_all(bytes)?;
    }
    output.write_all(hash.finish().as_ref())?;
    Ok(Some((TxId(start.next_tx), TxId(end.next_tx - 1))))
}

/// Rebuild a base and an ordered set of segments through the requested commit
/// (inclusive). Check even segments beyond the target before returning success.
/// Previously seen segments may be supplied again. Gaps, divergent chains and
/// unavailable targets fail. Output must be staged privately until success.
pub fn recover(
    base: &Path,
    segments: &[PathBuf],
    through: TxId,
    output: impl Write,
) -> Result<(), Error> {
    validate_chain(base, segments, Some(through), output, |_| {})?;
    Ok(())
}

/// Verify a strictly ordered archive inventory. Returns the base transaction
/// followed by the exact last transaction of each supplied segment.
pub fn inventory(base: &Path, segments: &[PathBuf]) -> Result<Vec<TxId>, Error> {
    let mut ends = Vec::new();
    validate_chain(base, segments, None, std::io::sink(), |tx| ends.push(tx))?;
    Ok(ends)
}

fn validate_chain(
    base: &Path,
    segments: &[PathBuf],
    through: Option<TxId>,
    mut output: impl Write,
    mut boundary: impl FnMut(TxId),
) -> Result<(), Error> {
    let base = snapshot(base)?;
    let mut cursor = base_cursor(&base)?;
    boundary(TxId(cursor.next_tx - 1));
    if through.is_some_and(|tx| tx.0 < cursor.next_tx - 1) {
        return Err(invalid("target is earlier than the archive base"));
    }
    let mut prefix = Context::new(&SHA256);
    prefix.update(&base);
    output.write_all(&base)?;
    drop(base);
    let mut processed = HashMap::new();
    for path in segments {
        let bytes = read_log_file(path)?;
        let segment = Segment::parse(&bytes)?;
        let identity = segment.hash;
        if through.is_some() && processed.get(segment.header) == Some(&identity) {
            continue;
        }
        if &cursor.encode() != segment.header || prefix.clone().finish().as_ref() != segment.prefix
        {
            return Err(invalid(
                "archive segment does not continue the recovered chain",
            ));
        }
        cursor = walk(segment.payload, cursor, false, |tx, bytes| {
            if through.is_some_and(|through| tx <= through) {
                output.write_all(bytes)?;
            }
            Ok(())
        })?;
        prefix.update(segment.payload);
        boundary(TxId(cursor.next_tx - 1));
        processed.insert(*segment.header, identity);
    }
    if through.is_some_and(|through| cursor.next_tx <= through.0) {
        return Err(invalid("target transaction is missing from the archive"));
    }
    Ok(())
}

/// Path of the durable standby watermark for a managed database name.
pub fn standby_watermark_path(world: &Path) -> Option<PathBuf> {
    if world.extension()? != "kala" {
        return None;
    }
    let mut name = std::ffi::OsString::from(".");
    name.push(world.file_stem()?);
    name.push(".standby");
    Some(world.with_file_name(name))
}

/// Refuse an ordinary local writer when the standby adapter owns the file.
pub fn require_writable_path(world: &Path) -> Result<(), Error> {
    if let Some(marker) = standby_watermark_path(world) {
        match std::fs::symlink_metadata(marker) {
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "standby database is read-only",
                )
                .into());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// The last verified journal cursor, serialized for crash-safe standby resume.
/// On disk this includes format, byte length, next tx and entry IDs, and the
/// chained commit checksum. Recovery only compares it to verified history.
pub struct ReplicaImage {
    /// Persist this opaque value after the world file is durably published.
    pub watermark: Vec<u8>,
    /// Last verified source transaction.
    pub through: TxId,
    /// Number of commits added since the prior local journal (including genesis).
    pub added: u64,
}

/// Stateful incremental standby stream anchored to one verified prefix of a
/// primary journal. Steady-state polls read and hash only newly appended
/// transactions rather than re-reading and re-hashing from genesis.
pub struct StandbyStream {
    cursor: Cursor,
    last_tx_start: u64,
    last_tx_bytes: Vec<u8>,
    hasher: Context,
}

/// Verified delta transactions staged to extend an active [`StandbyStream`].
pub struct StandbyDelta {
    /// Exact journal bytes to append after the current local end.
    pub bytes: Vec<u8>,
    /// Next 68-byte watermark to persist after the append is durable.
    pub watermark: Vec<u8>,
    /// Last verified source transaction included in this delta.
    pub through: TxId,
    /// Number of commits in `bytes`.
    pub added: u64,
    next_cursor: Cursor,
    next_last_tx_start: u64,
    next_last_tx_bytes: Vec<u8>,
    next_hasher: Context,
}

impl StandbyStream {
    /// Perform full initial verification (`replica_image` rules) and initialize
    /// an incremental stream at its verified tip.
    pub fn bootstrap(
        source: &Path,
        previous: Option<&Path>,
        watermark: Option<&[u8]>,
        output: impl Write,
    ) -> Result<(Self, ReplicaImage), Error> {
        let (stream, image) = prepare_replica_image(source, previous, watermark, output)?;
        Ok((stream, image))
    }

    /// Byte offset of the verified prefix end (expected local journal length).
    pub fn offset(&self) -> u64 {
        self.cursor.offset
    }

    /// Read and hash only newly committed transactions since the last verified
    /// transaction. Returns `Ok(None)` when the primary has no new committed tx.
    pub fn prepare_delta(&self, source: &Path) -> Result<Option<StandbyDelta>, Error> {
        let tail = LogFile::open(source)?.settled_tail(self.last_tx_start)?;
        if !tail.starts_with(&self.last_tx_bytes) {
            return Err(invalid("source diverged from the standby watermark"));
        }
        let suffix = &tail[self.last_tx_bytes.len()..];
        let (end, last) = walk_last(suffix, self.cursor, true)?;
        if end == self.cursor {
            return Ok(None);
        }
        let delta_len = (end.offset - self.cursor.offset) as usize;
        let bytes = suffix[..delta_len].to_vec();
        let mut next_hasher = self.hasher.clone();
        next_hasher.update(&bytes);
        let mut watermark = end.encode().to_vec();
        watermark.extend_from_slice(next_hasher.clone().finish().as_ref());
        let (next_last_tx_start, last_slice) =
            last.expect("end > cursor implies >= 1 committed tx");
        Ok(Some(StandbyDelta {
            bytes,
            watermark,
            through: TxId(end.next_tx - 1),
            added: end.next_tx - self.cursor.next_tx,
            next_cursor: end,
            next_last_tx_start,
            next_last_tx_bytes: last_slice.to_vec(),
            next_hasher,
        }))
    }

    /// Advance the stream state after `delta` has been validated, durably
    /// appended locally, and its watermark persisted.
    pub fn commit_delta(&mut self, delta: StandbyDelta) {
        self.cursor = delta.next_cursor;
        self.last_tx_start = delta.next_last_tx_start;
        self.last_tx_bytes = delta.next_last_tx_bytes;
        self.hasher = delta.next_hasher;
    }
}

/// Prepare a complete next standby image, verifying that its source extends
/// both the durably recorded high water and every byte already served. A torn
/// final source append is excluded. On failure discard the private output.
pub fn replica_image(
    source: &Path,
    previous: Option<&Path>,
    watermark: Option<&[u8]>,
    output: impl Write,
) -> Result<ReplicaImage, Error> {
    let (_, image) = prepare_replica_image(source, previous, watermark, output)?;
    Ok(image)
}

fn prepare_replica_image(
    source: &Path,
    previous: Option<&Path>,
    watermark: Option<&[u8]>,
    mut output: impl Write,
) -> Result<(StandbyStream, ReplicaImage), Error> {
    let source = snapshot(source)?;
    scan::check_header(&source)?;
    if let Some(mark) = watermark {
        let (header, hash) = mark
            .split_first_chunk::<HEADER>()
            .ok_or_else(|| invalid("invalid standby watermark"))?;
        let offset = usize::try_from(u64::from_le_bytes(header[8..16].try_into().unwrap()))
            .map_err(|_| invalid("invalid standby watermark offset"))?;
        let prefix = source
            .get(..offset)
            .ok_or_else(|| invalid("source fell behind the standby watermark"))?;
        if digest(&SHA256, prefix).as_ref() != hash || &base_cursor(prefix)?.encode() != header {
            return Err(invalid("source diverged from the standby watermark"));
        }
    }
    let base_bytes;
    let (start, prev_last) = match previous {
        Some(path) => {
            base_bytes = snapshot(path)?;
            if !source.starts_with(&base_bytes) {
                return Err(invalid("source diverged from the local standby journal"));
            }
            let rest = scan::check_header(&base_bytes)?;
            let (cursor, last) = walk_last(rest, Cursor::header(), false)?;
            if cursor.next_tx == 0 {
                return Err(invalid("archive base is missing genesis"));
            }
            (cursor, last)
        }
        None => (Cursor::header(), None),
    };
    let (end, tail_last) = walk_last(&source[start.offset as usize..], start, true)?;
    if end.next_tx == 0 {
        return Err(invalid("standby source is missing genesis"));
    }
    let added = end.next_tx - start.next_tx;
    let verified = &source[..end.offset as usize];
    if added > 0 {
        output.write_all(verified)?;
    }
    let mut hasher = Context::new(&SHA256);
    hasher.update(verified);
    let mut watermark = end.encode().to_vec();
    watermark.extend_from_slice(hasher.clone().finish().as_ref());
    let (last_tx_start, last_tx_bytes) = tail_last
        .or(prev_last)
        .expect("end.next_tx > 0 guarantees at least genesis");
    let stream = StandbyStream {
        cursor: end,
        last_tx_start,
        last_tx_bytes: last_tx_bytes.to_vec(),
        hasher,
    };
    Ok((
        stream,
        ReplicaImage {
            watermark,
            through: TxId(end.next_tx - 1),
            added,
        },
    ))
}

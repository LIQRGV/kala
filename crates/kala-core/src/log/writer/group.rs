//! Private format-6 frames under one journal writer turn. The next member
//! validates against the durable tail followed by previously accepted frames.
use super::*;
use std::sync::Mutex;

#[derive(Debug)]
pub(crate) struct PreparedGroup {
    lock: FileLock,
    handoff: Arc<Handoff>,
    path: PathBuf,
    pending: Mutex<Pending>,
}

#[derive(Debug, Default)]
struct Pending {
    base: Option<ChainTip>,
    tip: Option<ChainTip>,
    bytes: Vec<u8>,
    entries: Vec<LogEntry>,
    faults: ArmedFaults,
}

impl LogWriter {
    pub(crate) fn shares_journal(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.handoff, &other.handoff)
    }
}

impl PreparedGroup {
    pub(crate) fn begin(writer: &LogWriter, wait: Duration) -> Result<Arc<Self>, Error> {
        Ok(Arc::new(Self {
            lock: lock(&writer.file, &writer.handoff, TurnKind::Write, wait)?,
            handoff: writer.handoff.clone(),
            path: writer.path.clone(),
            pending: Mutex::default(),
        }))
    }

    pub(crate) fn member(self: &Arc<Self>, writer: &LogWriter) -> Result<WriterLock, Error> {
        if !Arc::ptr_eq(&self.handoff, &writer.handoff) || !writer.path_is_this_file()? {
            return Err(Error::LogDiverged);
        }
        Ok(WriterLock::Group(self.clone()))
    }

    pub(super) fn file(&self) -> &File {
        &self.lock.file
    }

    pub(super) fn extend_tail(&self, tail: &mut Tail, from: ChainTip) -> Result<(), Error> {
        let pending = self.pending.lock().unwrap();
        if let Some(base) = pending.base {
            if tail.cause.is_some() || base != tail.tip.unwrap_or(from) {
                return Err(Error::LogDiverged);
            }
            tail.entries.extend_from_slice(&pending.entries);
            tail.tip = pending.tip;
        }
        Ok(())
    }

    pub(super) fn stage(&self, writer: &mut LogWriter, txn: &EncodedTxn) -> Result<(), Error> {
        let mut pending = self.pending.lock().unwrap();
        let disk_end = self.file().metadata()?.len();
        let end = pending.tip.map_or(disk_end, |tip| tip.end);
        if pending.base.is_some_and(|base| base.end != disk_end) || !writer.continues_file(txn, end)
        {
            return Err(writer.refuse(Error::LogDiverged));
        }
        pending.base = pending.base.or(writer.tip);
        pending.faults.collect_append_faults(&mut writer.faults);
        pending.bytes.extend_from_slice(&txn.bytes);
        pending.entries.extend_from_slice(&txn.entries);
        let tip = tip_of(txn, end, end + txn.bytes.len() as u64);
        pending.tip = tip;
        writer.stand_at(tip);
        Ok(())
    }

    pub(crate) fn flush(&self) -> Result<(), Error> {
        let mut pending = self.pending.lock().unwrap();
        let Some(base) = pending.base else {
            return Ok(());
        };
        let file = self.file();
        if !names_file(&self.path, file)? || file.metadata()?.len() != base.end {
            return Err(Error::LogDiverged);
        }
        pending.faults.before_write()?;
        let mut rollback = Rollback {
            file,
            start: base.end,
            armed: true,
        };
        let written = {
            let _timed = super::super::time_phase(super::super::Phase::Append);
            (&*file).write_all(&pending.bytes)
        };
        let result = written.and_then(|()| {
            #[cfg(feature = "test-hooks")]
            super::super::fault::fire(super::super::fault::LogHook::BeforeSync);
            pending.faults.before_sync()?;
            let _timed = super::super::time_phase(super::super::Phase::Sync);
            file.sync_data()
        });
        if result.is_err() {
            rollback.truncate()?;
        }
        rollback.armed = false;
        Ok(result?)
    }
}

// Keep the exclusive lock across rollback on a short write, failed sync or unwind.
struct Rollback<'a> {
    file: &'a File,
    start: u64,
    armed: bool,
}
impl Rollback<'_> {
    fn truncate(&self) -> std::io::Result<()> {
        self.file.set_len(self.start)?;
        self.file.sync_all()
    }
}
impl Drop for Rollback<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.truncate();
        }
    }
}

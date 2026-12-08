//! In-process admission to the journal's exclusive OS lock. A checkpoint
//! queues for publication only after its temporary file is durable.

use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use crate::error::Error;

#[cfg(unix)]
type JournalKey = (u64, u64);
#[cfg(not(unix))]
type JournalKey = std::path::PathBuf;

#[cfg(unix)]
fn journal_key(_path: &Path, file: &File) -> std::io::Result<JournalKey> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn journal_key(path: &Path, _file: &File) -> std::io::Result<JournalKey> {
    Ok(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnKind {
    Write,
    Publish,
}

#[derive(Debug, Default)]
struct State {
    held: bool,
    publications: usize,
}

#[derive(Debug, Default)]
pub(super) struct Handoff {
    state: Mutex<State>,
    ready: Condvar,
}

impl Handoff {
    pub(super) fn for_journal(path: &Path, file: &File) -> Result<Arc<Self>, Error> {
        static JOURNALS: OnceLock<Mutex<HashMap<JournalKey, Weak<Handoff>>>> = OnceLock::new();
        let key = journal_key(path, file)?;
        let mut journals = JOURNALS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(handoff) = journals.get(&key).and_then(Weak::upgrade) {
            return Ok(handoff);
        }
        journals.retain(|_, handoff| handoff.strong_count() != 0);
        let handoff = Arc::new(Self::default());
        journals.insert(key, Arc::downgrade(&handoff));
        Ok(handoff)
    }

    pub(super) fn take(self: &Arc<Self>, kind: TurnKind, timeout: Duration) -> Result<Turn, Error> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if kind == TurnKind::Publish {
            state.publications += 1;
        }
        // A writer that arrives after a publisher registered must wait for
        // the publisher, even if it runs first after the current turn ends.
        let (mut state, wait) = self
            .ready
            .wait_timeout_while(state, timeout, |state| {
                state.held || (kind == TurnKind::Write && state.publications != 0)
            })
            .unwrap_or_else(PoisonError::into_inner);
        if kind == TurnKind::Publish {
            state.publications -= 1;
        }
        if wait.timed_out() {
            if kind == TurnKind::Publish {
                self.ready.notify_all();
            }
            return Err(Error::WorldLocked);
        }
        state.held = true;
        Ok(Turn(Arc::clone(self)))
    }

    #[cfg(test)]
    pub(super) fn pending_publications(&self) -> usize {
        self.state.lock().unwrap().publications
    }
}

/// Stored in the OS lock guard, whose destructor unlocks the file before
/// releasing the turn. Failed OS acquisitions also release the turn.
#[derive(Debug)]
pub(super) struct Turn(Arc<Handoff>);

impl Drop for Turn {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.held = false;
        self.0.ready.notify_all();
    }
}

//! A caller leads one batch of ready COMMITs. An uncontended caller takes
//! the ordinary native commit path immediately. Write slots bound the queue.
use kala_core::{Error, OwnedCommit, OwnedTxn, WorkInterruptReason};
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, mpsc};
use std::thread::{self, ThreadId};
use std::time::Instant;

type Outcome = Result<OwnedCommit, Error>;

#[derive(Default)]
pub(super) struct CommitQueue {
    state: Mutex<State>,
    ready: Condvar,
}

#[derive(Default)]
struct State {
    active: bool,
    pending: VecDeque<Request>,
}

struct Request {
    caller: ThreadId,
    wait_until: Instant,
    deadline: Instant,
    tx: OwnedTxn,
    reply: mpsc::Sender<Outcome>,
}

// Drop after all replies (or their senders on unwind). Every waiter then
// sees its result, a disconnected channel, or the opportunity to lead.
struct Turn<'a>(&'a CommitQueue);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().active = false;
        self.0.ready.notify_all();
    }
}

impl CommitQueue {
    pub(super) fn submit(&self, tx: OwnedTxn, deadline: Instant) -> Outcome {
        let mut state = self.state.lock().unwrap();
        if !state.active && state.pending.is_empty() {
            state.active = true;
            drop(state);
            let _turn = Turn(self);
            return Ok(tx.commit());
        }

        let (reply, response) = mpsc::channel();
        let caller = thread::current().id();
        let queued = Instant::now();
        let wait_until = queued
            .checked_add(tx.world().busy_timeout())
            .map_or(deadline, |busy| busy.min(deadline));
        state.pending.push_back(Request {
            caller,
            wait_until,
            deadline,
            tx,
            reply,
        });
        loop {
            match response.try_recv() {
                Ok(outcome) => return outcome,
                Err(mpsc::TryRecvError::Disconnected) => return Err(interrupted()),
                Err(mpsc::TryRecvError::Empty) => {}
            }
            let remaining = wait_until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if let Some(index) = state.pending.iter().position(|r| r.caller == caller) {
                    let removed = state.pending.remove(index);
                    drop(state);
                    self.ready.notify_all();
                    drop(removed);
                    return Err(wait_error(deadline));
                }
                // Already selected. A timeout cannot revoke a durable commit.
                drop(state);
                return response.recv().map_err(|_| interrupted())?;
            }
            if state.active || state.pending.front().is_none_or(|r| r.caller != caller) {
                state = self.ready.wait_timeout(state, remaining).unwrap().0;
                continue;
            }
            state.active = true;
            let count = state.pending.len().min(OwnedTxn::MAX_GROUP_SIZE);
            let batch = state.pending.drain(..count).collect();
            drop(state);
            self.commit_batch(batch);
            state = self.state.lock().unwrap();
        }
    }

    fn commit_batch(&self, batch: Vec<Request>) {
        let _turn = Turn(self);
        let (edits, replies): (Vec<_>, Vec<_>) = batch
            .into_iter()
            .filter_map(|mut request| {
                // A parked caller may miss the wake before its budget expires.
                let remaining = request.wait_until.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = request.reply.send(Err(wait_error(request.deadline)));
                    None
                } else {
                    request.tx.set_busy_timeout(remaining);
                    Some((request.tx, request.reply))
                }
            })
            .unzip();
        match OwnedTxn::commit_group(edits) {
            Ok(outcomes) => {
                for (reply, outcome) in replies.into_iter().zip(outcomes) {
                    let _ = reply.send(Ok(outcome));
                }
            }
            Err(e) => {
                for reply in replies {
                    let _ = reply.send(Err(e.clone()));
                }
            }
        }
    }
}

fn wait_error(deadline: Instant) -> Error {
    if Instant::now() >= deadline {
        Error::WorkInterrupted {
            reason: WorkInterruptReason::Stopped,
        }
    } else {
        Error::WorldLocked
    }
}

fn interrupted() -> Error {
    std::io::Error::other("group commit interrupted").into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kala_core::log::{LogHook, on_log_hook};
    use kala_core::{Tick, Value, World};
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    fn edit(path: &Path, tag: &str) -> OwnedTxn {
        let w = World::open(path).unwrap();
        let greg = w.entity_by_handle("greg").unwrap();
        let mut tx = w.into_transaction();
        tx.with(|t| {
            t.assert(greg, "alias", Value::Str(tag.into()), Some(Tick(45)))
                .unwrap()
        });
        tx
    }

    fn wait_for_pending(queue: &CommitQueue, len: usize, deadline: Instant) {
        while queue.state.lock().unwrap().pending.len() != len {
            assert!(Instant::now() < deadline, "COMMIT did not enter queue");
            thread::yield_now();
        }
    }

    #[test]
    fn group_leader_unwind_releases_followers_and_the_next_turn() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("world.kala");
        let base = kala_fixture::load_fixture_to(
            include_str!("../../../kala-core/tests/fixtures/varrow.yaml"),
            &p,
        )
        .unwrap()
        .latest_tx()
        .0;
        let first = edit(&p, "first");
        let second = edit(&p, "second");
        let third = edit(&p, "third");
        let expired = edit(&p, "expired");
        let queue = Arc::new(CommitQueue::default());
        let deadline = Instant::now() + Duration::from_secs(10);
        let (held, wait) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        thread::scope(|scope| {
            let q = &queue;
            let one = scope.spawn(move || {
                on_log_hook(LogHook::BeforeAppend, move || {
                    held.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(10)).unwrap();
                });
                q.submit(first, deadline).unwrap().1.unwrap()
            });
            wait.recv_timeout(Duration::from_secs(10)).unwrap();
            let two = scope.spawn(move || {
                on_log_hook(LogHook::BeforeSync, || {
                    panic!("leader failed at group sync")
                });
                q.submit(second, deadline)
            });
            wait_for_pending(q, 1, deadline);
            let three = scope.spawn(move || q.submit(third, deadline));
            wait_for_pending(q, 2, deadline);
            assert!(matches!(
                q.submit(expired, Instant::now()),
                Err(Error::WorkInterrupted { .. })
            ));
            release.send(()).unwrap();
            assert_eq!(one.join().unwrap().tx.0, base + 1);
            assert!(two.join().is_err());
            assert!(matches!(three.join().unwrap(), Err(Error::Io { .. })));
        });
        assert_eq!(World::open(&p).unwrap().latest_tx().0, base + 1);
        assert_eq!(
            queue
                .submit(edit(&p, "retry"), deadline)
                .unwrap()
                .1
                .unwrap()
                .tx
                .0,
            base + 2
        );
    }
}

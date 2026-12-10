//! Format-6 durability and per-author validation across a shared journal sync.
use kala_core::log::{LogHook, on_log_hook};
use kala_core::{Error, LogFault, OwnedTxn, Tick, TxId, Value, WorkMeter, World};
use std::cell::Cell;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::rc::Rc;

fn fixture(path: &Path) -> TxId {
    kala_fixture::load_fixture_to(include_str!("fixtures/varrow.yaml"), path)
        .unwrap()
        .latest_tx()
}
fn edit(path: &Path, who: &str, tag: &str, fault: Option<LogFault>) -> OwnedTxn {
    let mut world = World::open(path).unwrap();
    if let Some(fault) = fault {
        world.inject_log_fault(fault);
    }
    let id = world.entity_by_handle(who).unwrap();
    let mut tx = world.into_transaction();
    tx.with(|tx| {
        tx.values_at(id, "alias", Tick(45), 64, 65536, &WorkMeter::new())
            .unwrap();
        tx.assert(id, "alias", Value::Str(tag.into()), Some(Tick(45)))
            .unwrap();
    });
    tx
}

fn group(path: &Path) -> (TxId, TxId) {
    let edits = vec![
        edit(path, "greg", "first", None),
        edit(path, "greg", "refused", None),
        edit(path, "mara", "last", None),
    ];
    let syncs = Rc::new(Cell::new(0));
    // Arm a second observation from the first, so two syncs would fail.
    let count = syncs.clone();
    on_log_hook(LogHook::BeforeSync, move || {
        count.set(1);
        on_log_hook(LogHook::BeforeSync, move || count.set(2));
    });
    let mut outcomes = OwnedTxn::commit_group(edits).unwrap().into_iter();
    let first = outcomes.next().unwrap().1.unwrap().tx;
    assert!(matches!(
        outcomes.next().unwrap().1,
        Err(Error::Conflict(_))
    ));
    let last = outcomes.next().unwrap().1.unwrap().tx;
    assert!(outcomes.next().is_none());
    assert_eq!(syncs.get(), 1);
    (first, last)
}

#[test]
fn acknowledged_group_survives_process_death() {
    const CHILD: &str = "KALA_TEST_GROUP_CHILD_WORLD";
    if let Some(path) = std::env::var_os(CHILD) {
        let (a, b) = group(Path::new(&path));
        println!("ACK {} {}", a.0, b.0);
        std::io::stdout().flush().unwrap();
        loop {
            std::thread::park();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let base = fixture(&path).0;
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "acknowledged_group_survives_process_death",
            "--nocapture",
        ])
        .env(CHILD, &path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let ack = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(Result::unwrap)
        .find(|line| line.starts_with("ACK "));
    let _ = child.kill();
    child.wait().unwrap();
    assert_eq!(ack, Some(format!("ACK {} {}", base + 1, base + 2)));
    let w = World::open(&path).unwrap();
    assert_eq!(w.latest_tx().0, base + 2);
    for (who, tag, start) in [
        ("greg", "first", Some(base + 1)),
        ("greg", "refused", None),
        ("mara", "last", Some(base + 2)),
    ] {
        for canon in base..=base + 2 {
            let values = w
                .at_canon(TxId(canon))
                .as_of(w.entity_by_handle(who).unwrap(), "alias", Tick(45))
                .unwrap();
            assert_eq!(
                values.contains(&Value::Str(tag.into())),
                start.is_some_and(|tx| canon >= tx)
            );
        }
    }
}

#[test]
fn failed_group_writes_and_syncs_restore_the_journal() {
    for fault in [LogFault::FailNextWrite, LogFault::FailNextSync] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("world.kala");
        let base = fixture(&path);
        let bytes = std::fs::read(&path).unwrap();
        let edits = vec![
            edit(&path, "greg", "first", None),
            edit(&path, "mara", "last", Some(fault)),
        ];
        assert!(matches!(
            OwnedTxn::commit_group(edits),
            Err(Error::Io { .. })
        ));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            edit(&path, "greg", "retry", None).commit().1.unwrap().tx.0,
            base.0 + 1
        );
    }
}

/// Hold all eight complete frames on disk before the group's single sync.
#[test]
fn read_only_open_under_group_sync_returns_a_stable_prefix() {
    for checkpoint in [false, true] {
        for fail in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("group.kala");
            let mut base = fixture(&path);
            if checkpoint {
                let mut world = World::open(&path).unwrap();
                world.checkpoint().unwrap();
                // The confirmed prefix also includes a commit beyond the checkpoint.
                world
                    .create_entity("CHARACTER", Some("before_group"))
                    .unwrap();
                base = world.latest_tx();
            }
            let edits = (0..OwnedTxn::MAX_GROUP_SIZE)
                .map(|i| {
                    let mut w = World::open(&path).unwrap();
                    if fail && i == 0 {
                        w.inject_log_fault(LogFault::FailNextSync);
                    }
                    let mut tx = w.into_transaction();
                    tx.with(|t| {
                        t.create_entity("CHARACTER", Some(&format!("new_{i}")))
                            .unwrap()
                    });
                    tx
                })
                .collect();
            let (written, ready) = std::sync::mpsc::channel();
            let (release, resume) = std::sync::mpsc::channel();
            let writer = std::thread::spawn(move || {
                on_log_hook(LogHook::BeforeSync, move || {
                    written.send(()).unwrap();
                    resume
                        .recv_timeout(std::time::Duration::from_secs(30))
                        .unwrap();
                });
                OwnedTxn::commit_group(edits)
            });
            ready
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap();
            let mut reader = World::open_read_only(&path).unwrap();
            let seen = reader.latest_tx();
            let exposed = reader.entity_by_handle("new_0").is_some();
            release.send(()).unwrap();
            assert_eq!(writer.join().unwrap().is_err(), fail);
            assert_eq!(seen, base);
            assert_eq!(
                reader.entity_by_handle("before_group").is_some(),
                checkpoint
            );
            assert!(!exposed);
            let accepted = if fail { 0 } else { OwnedTxn::MAX_GROUP_SIZE };
            assert_eq!(reader.catch_up(), Ok(accepted));
            assert_eq!(reader.latest_tx().0, base.0 + accepted as u64);
            assert_eq!(reader.entity_by_handle("new_0").is_some(), !fail);
        }
    }
}

#[test]
fn panic_after_write_rolls_back_before_unlocking() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    fixture(&path);
    let bytes = std::fs::read(&path).unwrap();
    let edits = vec![
        edit(&path, "greg", "first", None),
        edit(&path, "mara", "last", None),
    ];
    on_log_hook(LogHook::BeforeSync, || panic!("interrupt group sync"));
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| OwnedTxn::commit_group(
            edits
        )))
        .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert!(edit(&path, "greg", "retry", None).commit().1.is_ok());
}

#[test]
fn grouped_schema_and_entity_allocations_match_serial_journal_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("group.kala");
    let control = dir.path().join("serial.kala");
    fixture(&path);
    std::fs::copy(&path, &control).unwrap();
    let edits = |path: &Path| -> Vec<_> {
        ["ada_new", "bea_new"]
            .into_iter()
            .map(|name| {
                let mut txn = World::open(path).unwrap().into_transaction();
                txn.with(|t| {
                    let who = t.create_entity("CHARACTER", Some(name)).unwrap();
                    let field = format!("{name}_rank");
                    t.infer_attribute(&field, &Value::I64(7)).unwrap();
                    t.assert(who, &field, Value::I64(7), Some(Tick(45)))
                        .unwrap();
                });
                txn
            })
            .collect()
    };
    let grouped = OwnedTxn::commit_group(edits(&path)).unwrap();
    for ((mut world, result), serial) in grouped.into_iter().zip(edits(&control)) {
        let (serial_world, expected) = serial.commit();
        assert_eq!(result.unwrap().tx, expected.unwrap().tx);
        assert_eq!(world.latest_tx(), serial_world.latest_tx());
        world.catch_up().unwrap();
        for name in ["ada_new", "bea_new"] {
            let id = world.entity_by_handle(name).unwrap();
            assert_eq!(
                world.as_of(id, &format!("{name}_rank"), Tick(45)).unwrap(),
                vec![Value::I64(7)]
            );
        }
    }
    assert_eq!(
        std::fs::read(&path).unwrap(),
        std::fs::read(&control).unwrap()
    );
}

#[test]
fn expired_edit_between_two_accepted_edits_gets_no_canon() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let base = fixture(&path);
    let mut expired = edit(&path, "mara", "expired", None);
    expired.with(|t| t.set_deadline(std::time::Instant::now()));
    let mut outcomes = OwnedTxn::commit_group(vec![
        edit(&path, "greg", "first", None),
        expired,
        edit(&path, "mara", "last", None),
    ])
    .unwrap()
    .into_iter();
    assert_eq!(outcomes.next().unwrap().1.unwrap().tx.0, base.0 + 1);
    assert!(matches!(
        outcomes.next().unwrap().1,
        Err(Error::WorkInterrupted { .. })
    ));
    assert_eq!(outcomes.next().unwrap().1.unwrap().tx.0, base.0 + 2);
}

#[test]
fn interrupted_group_append_recovers_a_complete_transaction_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.kala");
    let base = fixture(&path);
    let start = std::fs::metadata(&path).unwrap().len();
    let (first, last) = group(&path);
    let w = World::open(&path).unwrap();
    let tip = w.chain_tip().unwrap();
    assert_eq!(tip.tx, last);
    let bytes = std::fs::read(&path).unwrap();
    // Simulate a short journal write before acknowledgment, including the
    // boundary between the two complete format-6 frames.
    for (end, expected) in [
        (start, base),
        (start + 1, base),
        (tip.offset - 1, base),
        (tip.offset, first),
        (tip.end - 1, first),
        (tip.end, last),
    ] {
        let copy = dir.path().join(format!("cut-{end}.kala"));
        std::fs::write(&copy, &bytes[..end as usize]).unwrap();
        assert_eq!(World::open(&copy).unwrap().latest_tx(), expected);
        assert_eq!(
            edit(&copy, "greg", "after-recovery", None)
                .commit()
                .1
                .unwrap()
                .tx
                .0,
            expected.0 + 1
        );
    }
}

#[test]
fn a_partial_group_and_file_growth_do_not_confirm_an_earlier_frame() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.kala");
    let base = fixture(&path);
    let start = std::fs::metadata(&path).unwrap().len();
    group(&path);
    let tip = World::open(&path).unwrap().chain_tip().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let copy = dir.path().join("live.kala");
    std::fs::write(&copy, &bytes[..tip.offset as usize + 1]).unwrap();
    let mut held = std::fs::OpenOptions::new()
        .append(true)
        .open(&copy)
        .unwrap();
    held.try_lock().unwrap();
    let release = held.try_clone().unwrap();
    on_log_hook(LogHook::OpenReplayed, move || {
        held.write_all(&bytes[tip.offset as usize + 1..]).unwrap();
    });
    let mut reader = World::open_read_only(&copy).unwrap();
    let seen = reader.latest_tx();
    assert!(seen <= base);
    assert_eq!(reader.recovery().cause, Some(kala_core::CutCause::Torn));
    assert_eq!(reader.recovery().bytes_cut, 1);
    release.set_len(start).unwrap();
    drop(release);
    assert_eq!(reader.catch_up(), Ok((base.0 - seen.0) as usize));
    assert_eq!(reader.latest_tx(), base);
}

#[test]
fn distinct_journals_commit_only_to_their_own_file() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.kala");
    let b = dir.path().join("b.kala");
    let base = fixture(&a);
    std::fs::copy(&a, &b).unwrap();
    let edits = vec![
        edit(&a, "greg", "first", None),
        edit(&b, "mara", "last", None),
    ];
    for (world, result) in OwnedTxn::commit_group(edits).unwrap() {
        assert_eq!(world.latest_tx(), result.unwrap().tx);
    }
    for (p, greg, mara) in [(&a, true, false), (&b, false, true)] {
        let w = World::open(p).unwrap();
        assert_eq!(w.latest_tx().0, base.0 + 1);
        for (who, tag, expected) in [("greg", "first", greg), ("mara", "last", mara)] {
            let aliases = w
                .as_of(w.entity_by_handle(who).unwrap(), "alias", Tick(45))
                .unwrap();
            assert_eq!(aliases.contains(&Value::Str(tag.into())), expected);
        }
    }
}

#[test]
fn busy_journal_preserves_individual_timeout_errors_and_handle_settings() {
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let base = fixture(&path);
    let mut short = edit(&path, "greg", "short", None);
    short.set_busy_timeout(Duration::ZERO);
    let mut expired = edit(&path, "mara", "expired", None);
    let busy = expired.world().busy_timeout();
    expired.with(|tx| tx.set_deadline(Instant::now()));
    let mut holder = World::open(&path).unwrap();
    let results = holder
        .with_writer_lock(|| OwnedTxn::commit_group(vec![short, expired]))
        .unwrap()
        .unwrap();
    let mut outcomes = results.into_iter();
    let (w, result) = outcomes.next().unwrap();
    assert!(matches!(result, Err(Error::WorldLocked)));
    assert_eq!(w.busy_timeout(), Duration::ZERO);
    let (w, result) = outcomes.next().unwrap();
    assert!(matches!(result, Err(Error::WorkInterrupted { .. })));
    assert_eq!(w.busy_timeout(), busy);
    assert_eq!(
        edit(&path, "mara", "retry", None).commit().1.unwrap().tx.0,
        base.0 + 1
    );
}

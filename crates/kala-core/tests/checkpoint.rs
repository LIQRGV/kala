//! Checkpoint snapshots must preserve the entire author timeline, and a
//! disposable sidecar must never conceal damage to, or change, the journal.
use kala_core::{Correction, Direction, DoctorOptions, Tick, TxId, Value, World, doctor};
use kala_fixture::load_fixture_to;
use std::fs;

const SEED: &str = r#"
schema:
  node_types: [PERSON]
  attributes:
    - {name: name, type: string}
    - {name: note, type: string, indexed: false}
    - {name: knows, type: ref, direction: bidirectional, cardinality: many}
entities:
  PERSON: [a, b]
transactions:
  - tick: -45
    ops:
      - {assert: [a, name, First], label: first, precision: year}
      - assert: [a, knows, b]
      - assert: [a, note, This note lives in the value table]
  - ops:
      - correct: first
        replace: {value: Second}
"#;

#[test]
fn historical_state_tail_and_further_writes_match_full_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut writer = load_fixture_to(SEED, &path).unwrap();
    let a = writer.entity_by_handle("a").unwrap();
    let note = writer
        .assert(a, "name", Value::Str("Tail".into()), Some(Tick(60)))
        .unwrap()
        .entries[0];
    let peak = writer.latest_tx();
    let bytes = fs::read(&path).unwrap();
    assert_eq!(writer.checkpoint().unwrap(), bytes.len() as u64);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(World::checkpoint_offset(&path), Some(bytes.len() as u64));
    assert_eq!(World::open(&path).unwrap().replayed_commits(), 0);
    let mut follower = World::open(&path).unwrap();
    writer.correct(note, Correction::Delete).unwrap();
    assert_eq!(follower.catch_up().unwrap(), 1);
    let reader = World::open_read_only(&path).unwrap();
    let mut resumed = World::open(&path).unwrap();
    for world in [&reader, &resumed, &follower] {
        assert_eq!(world.replayed_commits(), 1);
        assert_eq!(world.at_canon(TxId(peak.0 - 1)).latest_tick(), Tick(-45));
        assert_eq!(world.at_canon(peak).latest_tick(), Tick(60));
        assert_eq!(world.latest_tick(), Tick(-45));
        assert_eq!(
            world.entries().collect::<Vec<_>>(),
            writer.entries().collect::<Vec<_>>()
        );
        assert_eq!(world.index_dump(), writer.index_dump());
        assert!(doctor(world, &DoctorOptions::default()).errors().is_empty());
        for (canon, name) in [(2, "First"), (3, "Second")] {
            assert_eq!(
                world
                    .at_canon(TxId(canon))
                    .as_of(a, "name", Tick(-40))
                    .unwrap(),
                [Value::Str(name.into())]
            );
        }
    }
    let c = resumed.create_entity("PERSON", Some("c")).unwrap();
    resumed
        .assert(a, "knows", Value::Ref(c), Some(Tick(1)))
        .unwrap();
    let reference = dir.path().join("full.kala");
    fs::copy(&path, &reference).unwrap();
    let full = World::open_read_only(&reference).unwrap();
    for tx in 0..=resumed.latest_tx().0 {
        assert_eq!(
            resumed.at_canon(TxId(tx)).latest_tick(),
            full.at_canon(TxId(tx)).latest_tick()
        );
    }
    assert_eq!(resumed.index_dump(), full.index_dump());
    assert_eq!(
        resumed.entries().collect::<Vec<_>>(),
        full.entries().collect::<Vec<_>>()
    );
}

#[test]
fn invalid_generation_falls_back_to_previous_then_journal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut writer = load_fixture_to(SEED, &path).unwrap();
    writer.checkpoint().unwrap();
    writer.create_entity("PERSON", Some("later")).unwrap();
    let reader = World::open_read_only(&path).unwrap();
    reader.checkpoint().unwrap();
    let newer = dir.path().join("world.kala.checkpoint.1");
    let older = dir.path().join("world.kala.checkpoint.0");
    let mut damaged = fs::read(&newer).unwrap();
    *damaged.last_mut().unwrap() ^= 4;
    fs::write(newer, damaged).unwrap();
    assert_eq!(World::open_read_only(&path).unwrap().replayed_commits(), 1);
    fs::write(older, b"truncated").unwrap();
    let full = World::open(&path).unwrap();
    assert_eq!(full.replayed_commits(), writer.latest_tx().0);
    assert_eq!(full.index_dump(), writer.index_dump());
}

#[test]
fn checkpoint_does_not_conceal_changed_journal_or_follow_foreign_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let w = load_fixture_to(SEED, &path).unwrap();
    w.checkpoint().unwrap();
    let other = dir.path().join("other.kala");
    let fresh = load_fixture_to(&SEED.replace("First", "Other"), &other).unwrap();
    fs::copy(
        dir.path().join("world.kala.checkpoint.0"),
        dir.path().join("other.kala.checkpoint.0"),
    )
    .unwrap();
    let open = World::open_read_only(&other).unwrap();
    assert_eq!(open.replayed_commits(), fresh.latest_tx().0);
    assert_eq!(open.index_dump(), fresh.index_dump());
    // Corrupt the body of the genesis, well before the checkpointed commit.
    let mut journal = fs::read(&path).unwrap();
    journal[40] ^= 1;
    fs::write(&path, journal).unwrap();
    assert!(World::open_read_only(&path).is_err());
}

#[cfg(unix)]
#[test]
fn nonprivate_sidecar_is_ignored() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let w = load_fixture_to(SEED, &path).unwrap();
    w.checkpoint().unwrap();
    let slot = dir.path().join("world.kala.checkpoint.0");
    assert_eq!(
        fs::metadata(&slot).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::set_permissions(slot, fs::Permissions::from_mode(0o666)).unwrap();
    assert_eq!(
        World::open(&path).unwrap().replayed_commits(),
        w.latest_tx().0
    );
}

#[test]
fn private_reads_overlay_the_sorted_base_and_rollback_discards_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let w = load_fixture_to(SEED, &path).unwrap();
    w.checkpoint().unwrap();
    let mut txn = World::open(&path).unwrap().into_transaction();
    let a = w.entity_by_handle("a").unwrap();
    let at = Tick(7);
    txn.with(|t| {
        t.retract(a, "name", Value::Str("Second".into()), Some(at))?;
        t.assert(a, "name", Value::Str("Private".into()), Some(at))
    })
    .unwrap();
    let private = txn.read_view().unwrap();
    assert_eq!(private.latest_tick(), at);
    assert_eq!(private.at_canon(w.latest_tx()).latest_tick(), Tick(-45));
    assert_eq!(
        private.as_of(a, "name", at).unwrap(),
        [Value::Str("Private".into())]
    );
    assert_eq!(
        txn.world().as_of(a, "name", at).unwrap(),
        [Value::Str("Second".into())]
    );
    assert_eq!(
        World::open_read_only(&path)
            .unwrap()
            .as_of(a, "name", at)
            .unwrap(),
        [Value::Str("Second".into())]
    );
    drop(txn);
    assert_eq!(World::open(&path).unwrap().index_dump(), w.index_dump());
}

#[test]
fn publication_process_exit_leaves_a_complete_generation() {
    use kala_core::log::{LogHook, on_log_hook};
    const PATH_VAR: &str = "KALA_TEST_CHECKPOINT_CRASH_WORLD";
    const STAGE_VAR: &str = "KALA_TEST_CHECKPOINT_CRASH_STAGE";
    if let Some(path) = std::env::var_os(PATH_VAR) {
        let stage = std::env::var(STAGE_VAR).unwrap();
        let hook = match stage.as_str() {
            "synced" => LogHook::CheckpointSynced,
            "published" => LogHook::CheckpointPublished,
            _ => panic!("unknown stage"),
        };
        on_log_hook(hook, || std::process::exit(72));
        let worker = World::open_read_only(path.as_ref()).unwrap();
        match std::env::var("KALA_TEST_CHECKPOINT_KIND").unwrap().as_str() {
            "full" => worker.checkpoint().unwrap(),
            "delta" => worker.checkpoint_incremental(100).unwrap(),
            "rotate" => worker.checkpoint_incremental(1).unwrap(),
            _ => unreachable!(),
        };
        panic!("checkpoint publication did not reach the fault");
    }
    for kind in ["full", "delta", "rotate"] {
        for stage in ["synced", "published"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("world.kala");
            let mut writer = load_fixture_to(SEED, &path).unwrap();
            writer.checkpoint().unwrap();
            let a = writer.entity_by_handle("a").unwrap();
            if kind == "rotate" {
                writer
                    .assert(a, "name", Value::Str("prior delta".into()), Some(Tick(20)))
                    .unwrap();
                World::open_read_only(&path)
                    .unwrap()
                    .checkpoint_incremental(100)
                    .unwrap();
                assert_eq!(
                    &fs::read(path.with_extension("kala.checkpoint.1")).unwrap()[..8],
                    b"KALADL01"
                );
            }
            writer
                .assert(a, "name", Value::Str("after".into()), Some(Tick(30)))
                .unwrap();
            let bytes = fs::read(&path).unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "publication_process_exit_leaves_a_complete_generation",
                ])
                .env(PATH_VAR, &path)
                .env(STAGE_VAR, stage)
                .env("KALA_TEST_CHECKPOINT_KIND", kind)
                .output()
                .unwrap();
            assert_eq!(
                child.status.code(),
                Some(72),
                "{}",
                String::from_utf8_lossy(&child.stdout)
            );
            let recovered = World::open_read_only(&path).unwrap();
            assert_eq!(recovered.replayed_commits(), u64::from(stage == "synced"));
            assert_eq!(recovered.index_dump(), writer.index_dump());
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert!(World::invalid_checkpoints(&path).unwrap().is_empty());
        }
    }
}

#[test]
fn damage_before_the_tip_refuses_publication_from_an_existing_handle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let writer = load_fixture_to(SEED, &path).unwrap();
    let mut journal = fs::read(&path).unwrap();
    journal[40] ^= 1;
    fs::write(&path, &journal).unwrap();
    assert!(writer.checkpoint().is_err());
    assert!(World::checkpoint_offset(&path).is_none());
    assert!(World::open_read_only(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), journal);
}

#[test]
fn repeating_a_checkpoint_repairs_its_slot_and_preserves_the_older_generation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let old = dir.path().join("world.kala.checkpoint.0");
    let new = dir.path().join("world.kala.checkpoint.1");
    let mut writer = load_fixture_to(SEED, &path).unwrap();
    writer.checkpoint().unwrap();
    let old_bytes = fs::read(&old).unwrap();
    writer.create_entity("PERSON", Some("later")).unwrap();
    writer.checkpoint().unwrap();
    let new_bytes = fs::read(&new).unwrap();
    let mut bad = new_bytes.clone();
    *bad.last_mut().unwrap() ^= 1;
    fs::write(&new, bad).unwrap();
    writer.checkpoint().unwrap();
    assert_eq!(fs::read(old).unwrap(), old_bytes);
    assert_eq!(fs::read(new).unwrap(), new_bytes);
    assert!(World::invalid_checkpoints(&path).unwrap().is_empty());
}

#[test]
fn checkpoint_opens_decode_only_the_tail() {
    use kala_core::log::{LogHook, on_log_hook};
    use std::{cell::Cell, rc::Rc};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut world = load_fixture_to(SEED, &path).unwrap();
    world.checkpoint().unwrap();
    world.create_entity("PERSON", Some("later")).unwrap();
    let seen = Rc::new(Cell::new(false));
    let observed = Rc::clone(&seen);
    on_log_hook(LogHook::FullJournalScan, move || observed.set(true));
    assert_eq!(World::open_read_only(&path).unwrap().replayed_commits(), 1);
    assert!(!seen.get());
    assert_eq!(World::open(&path).unwrap().replayed_commits(), 1);
    assert!(!seen.get());
    fs::remove_file(dir.path().join("world.kala.checkpoint.0")).unwrap();
    assert_eq!(
        World::open(&path).unwrap().replayed_commits(),
        world.latest_tx().0
    );
    assert!(seen.get());
}

#[test]
fn doctor_compares_even_an_intact_payload_to_the_authoritative_prefix() {
    use kala_core::{IndexName, Tamper};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut writer = load_fixture_to(SEED, &path).unwrap();
    writer.tamper_index(Tamper::RemoveRow {
        index: IndexName::E,
        nth: 0,
    });
    writer.checkpoint().unwrap();
    assert_eq!(
        World::invalid_checkpoints(&path).unwrap(),
        [dir.path().join("world.kala.checkpoint.0")]
    );
}

#[test]
fn active_neighbors_from_checkpoint_follow_journal_tail_and_older_canon() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut writer = load_fixture_to(SEED, &path).unwrap();
    let a = writer.entity_by_handle("a").unwrap();
    let b = writer.entity_by_handle("b").unwrap();
    let before = writer.latest_tx();
    writer.checkpoint().unwrap();
    writer
        .retract(a, "knows", Value::Ref(b), Some(Tick(58)))
        .unwrap();
    let verify = |world: &World| {
        for (person, other) in [(a, b), (b, a)] {
            assert_eq!(
                world
                    .non_neighbors(person, "knows", Direction::Both, Tick(58), "PERSON")
                    .unwrap(),
                [other]
            );
            assert!(
                world
                    .at_canon(before)
                    .non_neighbors(person, "knows", Direction::Both, Tick(58), "PERSON")
                    .unwrap()
                    .is_empty()
            );
        }
    };
    let reopened = World::open_read_only(&path).unwrap();
    assert_eq!(reopened.replayed_commits(), 1);
    verify(&reopened);
    // A sidecar from before latest-tick history was serialized falls back to
    // full replay. The format-6 journal still reconstructs the same answers.
    let sidecar = dir.path().join("world.kala.checkpoint.0");
    let mut bytes = fs::read(&sidecar).unwrap();
    bytes[..8].copy_from_slice(b"KALACK03");
    fs::write(sidecar, bytes).unwrap();
    let replayed = World::open_read_only(&path).unwrap();
    assert_eq!(replayed.replayed_commits(), writer.latest_tx().0);
    verify(&replayed);
}

#[test]
fn cumulative_deltas_rotate_and_recover_from_either_slot_or_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let base = dir.path().join("world.kala.checkpoint.0");
    let layer = dir.path().join("world.kala.checkpoint.1");
    let mut writer = load_fixture_to(SEED, &path).unwrap();
    let a = writer.entity_by_handle("a").unwrap();
    let b = writer.entity_by_handle("b").unwrap();
    let note = writer
        .assert(a, "note", Value::Str("b".repeat(65_536)), Some(Tick(90)))
        .unwrap()
        .entries[0];
    writer.checkpoint_incremental(25).unwrap();
    let base_tx = writer.latest_tx();
    let base_bytes = fs::read(&base).unwrap();
    assert_eq!(&base_bytes[..8], b"KALACK04");
    writer
        .retract(a, "knows", Value::Ref(b), Some(Tick(10)))
        .unwrap();
    let first = World::open_read_only(&path).unwrap();
    first.checkpoint_incremental(25).unwrap();
    let first_bytes = fs::read(&layer).unwrap();
    assert_eq!(&first_bytes[..8], b"KALADL01");
    let c = writer.create_entity("PERSON", Some("c")).unwrap();
    writer
        .assert(a, "knows", Value::Ref(c), Some(Tick(30)))
        .unwrap();
    writer
        .assert(a, "note", Value::Str("new".into()), Some(Tick(30)))
        .unwrap();
    let r = World::open_read_only(&path).unwrap();
    assert_eq!(r.replayed_commits(), 3);
    r.checkpoint_incremental(25).unwrap();
    assert_eq!(fs::read(&base).unwrap(), base_bytes);
    assert_ne!(fs::read(&layer).unwrap(), first_bytes);
    assert_eq!(World::open_read_only(&path).unwrap().replayed_commits(), 0);
    assert!(World::invalid_checkpoints(&path).unwrap().is_empty());
    let later = fs::read(&layer).unwrap();
    fs::write(&layer, &later[..later.len() - 1]).unwrap();
    let fallback = World::open_read_only(&path).unwrap();
    assert_eq!(
        fallback.replayed_commits(),
        writer.latest_tx().0 - base_tx.0
    );
    assert_eq!(fallback.index_dump(), writer.index_dump());
    assert_eq!(
        World::invalid_checkpoints(&path).unwrap(),
        std::slice::from_ref(&layer)
    );
    fs::write(&layer, &later).unwrap();
    fs::remove_file(&base).unwrap();
    assert_eq!(World::checkpoint_offset(&path), None);
    assert_eq!(
        World::open_read_only(&path).unwrap().replayed_commits(),
        writer.latest_tx().0
    );
    fs::write(&base, &base_bytes).unwrap();
    let stale = World::open_read_only(&path).unwrap();
    // Moving the peak of the base's large string forces a full rotation.
    writer
        .correct(
            note,
            Correction::Replace {
                value: None,
                tick: Some(Tick(-40)),
                op: None,
                precision: None,
            },
        )
        .unwrap();
    let tip = fs::metadata(&path).unwrap().len();
    World::open_read_only(&path)
        .unwrap()
        .checkpoint_incremental(1)
        .unwrap();
    assert_eq!(&fs::read(&layer).unwrap()[..8], b"KALACK04");
    assert_eq!(fs::read(&base).unwrap(), base_bytes);
    assert_eq!(
        stale.checkpoint_incremental(25).unwrap(),
        stale.chain_tip().unwrap().end
    );
    assert_eq!(World::checkpoint_offset(&path), Some(tip));
    writer
        .assert(
            a,
            "note",
            Value::Str("after rotation".into()),
            Some(Tick(32)),
        )
        .unwrap();
    World::open_read_only(&path)
        .unwrap()
        .checkpoint_incremental(25)
        .unwrap();
    assert_eq!(&fs::read(&base).unwrap()[..8], b"KALADL01");
    let live = World::open(&path).unwrap();
    assert_eq!(live.replayed_commits(), 0);
    assert_eq!(live.at_canon(base_tx).latest_tick(), Tick(90));
    assert_eq!(live.latest_tick(), Tick(32));
    assert_eq!(live.index_dump(), writer.index_dump());
    assert!(World::invalid_checkpoints(&path).unwrap().is_empty());
}

#[test]
fn a_verified_delta_does_not_hide_damage_in_its_journal_suffix() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut writer = load_fixture_to(SEED, &path).unwrap();
    writer.checkpoint().unwrap();
    let a = writer.entity_by_handle("a").unwrap();
    writer
        .assert(a, "name", Value::Str("x".into()), Some(Tick(20)))
        .unwrap();
    let end = writer.chain_tip().unwrap().end;
    World::open_read_only(&path)
        .unwrap()
        .checkpoint_incremental(100)
        .unwrap();
    assert_eq!(
        &fs::read(path.with_extension("kala.checkpoint.1")).unwrap()[..8],
        b"KALADL01"
    );
    writer
        .assert(a, "name", Value::Str("y".into()), Some(Tick(30)))
        .unwrap();
    assert_eq!(World::open_read_only(&path).unwrap().replayed_commits(), 1);
    let mut log = fs::read(&path).unwrap();
    log[end as usize - 1] ^= 1;
    fs::write(&path, &log).unwrap();
    assert!(World::open_read_only(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), log);
}

#[test]
fn a_full_rotation_between_delta_sync_and_rename_preserves_the_newer_base() {
    use kala_core::log::{LogHook, on_log_hook};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut w = load_fixture_to(SEED, &path).unwrap();
    let a = w.entity_by_handle("a").unwrap();
    w.assert(a, "note", Value::Str("x".repeat(16_384)), Some(Tick(0)))
        .unwrap();
    w.checkpoint().unwrap();
    w.assert(a, "name", Value::Str("one".into()), Some(Tick(20)))
        .unwrap();
    let competing = World::open_read_only(&path).unwrap();
    let mid = competing.chain_tip().unwrap().end;
    w.assert(a, "name", Value::Str("two".into()), Some(Tick(30)))
        .unwrap();
    let stale = World::open_read_only(&path).unwrap();
    on_log_hook(LogHook::CheckpointSynced, move || {
        competing.checkpoint().unwrap();
    });
    assert!(matches!(
        stale.checkpoint_incremental(100),
        Err(kala_core::Error::LogDiverged)
    ));
    assert_eq!(World::checkpoint_offset(&path), Some(mid));
    let retry = World::open_read_only(&path).unwrap();
    assert_eq!(retry.replayed_commits(), 1);
    retry.checkpoint_incremental(100).unwrap();
    assert_eq!(World::open_read_only(&path).unwrap().replayed_commits(), 0);
    assert!(World::invalid_checkpoints(&path).unwrap().is_empty());
}

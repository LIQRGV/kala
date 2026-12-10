//! A cumulative delta published from an image of a live writer must be the
//! delta a freshly opened reader would publish, and must refuse whenever
//! the journal or the base is no longer what that writer verified.
use kala_core::log::{LogHook, on_log_hook};
use kala_core::{Correction, DeltaSkip, EntryId, Tick, Value, World};
use kala_fixture::load_fixture_to;
use std::fs;
use std::path::{Path, PathBuf};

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

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
    base: PathBuf,
    layer: PathBuf,
    /// Opened from the full generation in `base`.
    writer: World,
}

/// A world with a full checkpoint, large enough that a few edits fit 25%.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut seed = load_fixture_to(SEED, &path).unwrap();
    let a = seed.entity_by_handle("a").unwrap();
    seed.assert(a, "note", Value::Str("x".repeat(16_384)), Some(Tick(0)))
        .unwrap();
    seed.checkpoint().unwrap();
    drop(seed);
    Fixture {
        base: dir.path().join("world.kala.checkpoint.0"),
        layer: dir.path().join("world.kala.checkpoint.1"),
        writer: World::open(&path).unwrap(),
        path,
        _dir: dir,
    }
}

/// Index rows, a catalog change, a correction chain and a moved latest tick.
fn edit(w: &mut World) -> EntryId {
    let a = w.entity_by_handle("a").unwrap();
    let b = w.entity_by_handle("b").unwrap();
    let name = w
        .assert(a, "name", Value::Str("Tail".into()), Some(Tick(60)))
        .unwrap()
        .entries[0];
    w.retract(a, "knows", Value::Ref(b), Some(Tick(10)))
        .unwrap();
    let c = w.create_entity("PERSON", None).unwrap();
    w.assert(a, "knows", Value::Ref(c), Some(Tick(30))).unwrap();
    w.assert(a, "note", Value::Str("a new note".into()), Some(Tick(30)))
        .unwrap();
    name
}

fn magic(path: &Path) -> [u8; 8] {
    fs::read(path).unwrap()[..8].try_into().unwrap()
}

fn same_world(actual: &World, expected: &World) {
    assert_eq!(actual.index_dump(), expected.index_dump());
    assert_eq!(
        actual.entries().collect::<Vec<_>>(),
        expected.entries().collect::<Vec<_>>()
    );
    for tx in 0..=expected.latest_tx().0 {
        let canon = kala_core::TxId(tx);
        assert_eq!(
            actual.at_canon(canon).latest_tick(),
            expected.at_canon(canon).latest_tick()
        );
    }
}

#[test]
fn a_writer_image_publishes_the_delta_a_fresh_reader_would() {
    let mut f = fixture();
    let name = edit(&mut f.writer);
    f.writer.correct(name, Correction::Delete).unwrap();
    let journal = fs::read(&f.path).unwrap();
    let base = fs::read(&f.base).unwrap();
    let tip = f.writer.chain_tip().unwrap().end;

    let image = f.writer.checkpoint_delta_image(25).unwrap().unwrap();
    assert_eq!(image.end(), tip);
    assert!(!f.layer.exists());
    assert_eq!(image.publish().unwrap(), Ok(tip));
    assert_eq!(magic(&f.layer), *b"KALADL01");
    let from_writer = fs::read(&f.layer).unwrap();
    assert_eq!(fs::read(&f.path).unwrap(), journal);
    assert_eq!(fs::read(&f.base).unwrap(), base);
    assert_eq!(World::checkpoint_offset(&f.path), Some(tip));
    assert!(World::invalid_checkpoints(&f.path).unwrap().is_empty());

    // Opening decodes no journal transaction and answers as the writer does.
    let scanned = std::rc::Rc::new(std::cell::Cell::new(false));
    let seen = scanned.clone();
    on_log_hook(LogHook::FullJournalScan, move || seen.set(true));
    for opened in [
        World::open_read_only(&f.path).unwrap(),
        World::open(&f.path).unwrap(),
    ] {
        assert_eq!(opened.replayed_commits(), 0);
        same_world(&opened, &f.writer);
    }
    assert!(!scanned.get());

    // The reader that today's worker opens writes the same bytes.
    fs::remove_file(&f.layer).unwrap();
    let reader = World::open_read_only(&f.path).unwrap();
    assert_eq!(reader.replayed_commits(), 6);
    assert_eq!(reader.checkpoint_incremental(25).unwrap(), tip);
    assert_eq!(fs::read(&f.layer).unwrap(), from_writer);
}

#[test]
fn an_image_stays_at_its_tip_while_the_writer_continues_and_deltas_accumulate() {
    let mut f = fixture();
    edit(&mut f.writer);
    let first = f.writer.checkpoint_delta_image(25).unwrap().unwrap();
    let a = f.writer.entity_by_handle("a").unwrap();
    f.writer
        .assert(a, "name", Value::Str("later".into()), Some(Tick(70)))
        .unwrap();
    assert_eq!(first.publish().unwrap(), Ok(first.end()));
    let behind = World::open_read_only(&f.path).unwrap();
    assert_eq!(behind.replayed_commits(), 1);
    same_world(&behind, &f.writer);

    // The same writer replaces its delta with a cumulative one.
    let second = f.writer.checkpoint_delta_image(25).unwrap().unwrap();
    assert!(second.end() > first.end());
    assert_eq!(second.publish().unwrap(), Ok(second.end()));
    // A stale image never replaces a newer published tip.
    assert_eq!(first.publish().unwrap(), Ok(first.end()));
    assert_eq!(World::checkpoint_offset(&f.path), Some(second.end()));

    // So does a writer that loaded the base together with that delta.
    let mut resumed = World::open(&f.path).unwrap();
    assert_eq!(resumed.replayed_commits(), 0);
    resumed
        .assert(a, "name", Value::Str("resumed".into()), Some(Tick(80)))
        .unwrap();
    let third = resumed.checkpoint_delta_image(25).unwrap().unwrap();
    assert_eq!(third.publish().unwrap(), Ok(third.end()));
    assert_eq!(magic(&f.base), *b"KALACK04");
    assert_eq!(magic(&f.layer), *b"KALADL01");
    let opened = World::open_read_only(&f.path).unwrap();
    assert_eq!(opened.replayed_commits(), 0);
    same_world(&opened, &resumed);
    assert!(World::invalid_checkpoints(&f.path).unwrap().is_empty());
}

#[test]
fn a_changed_journal_prefix_suffix_or_base_refuses_publication() {
    let flip = |path: &Path, at: usize| {
        let mut bytes = fs::read(path).unwrap();
        bytes[at] ^= 1;
        fs::write(path, bytes).unwrap();
    };
    // Genesis, long before the base's commit.
    let mut f = fixture();
    edit(&mut f.writer);
    let image = f.writer.checkpoint_delta_image(25).unwrap().unwrap();
    flip(&f.path, 40);
    assert_eq!(image.publish().unwrap(), Err(DeltaSkip::Diverged));
    assert!(!f.layer.exists());

    // The first transaction after the base, behind the image's tip.
    let mut f = fixture();
    let after_base = f.writer.chain_tip().unwrap().end as usize;
    edit(&mut f.writer);
    let image = f.writer.checkpoint_delta_image(25).unwrap().unwrap();
    flip(&f.path, after_base + 20);
    assert!(!matches!(image.publish(), Ok(Ok(_))));
    assert!(!f.layer.exists());

    // The image's own tip.
    let mut f = fixture();
    edit(&mut f.writer);
    let image = f.writer.checkpoint_delta_image(25).unwrap().unwrap();
    flip(&f.path, image.end() as usize - 1);
    assert_eq!(image.publish().unwrap(), Err(DeltaSkip::Diverged));
    assert!(!f.layer.exists());

    // A journal cut back to the base and regrown with other commits.
    let mut f = fixture();
    edit(&mut f.writer);
    let image = f.writer.checkpoint_delta_image(25).unwrap().unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&f.path)
        .unwrap()
        .set_len(after_base as u64)
        .unwrap();
    let mut other = World::open(&f.path).unwrap();
    let a = other.entity_by_handle("a").unwrap();
    for n in 0..64 {
        if fs::metadata(&f.path).unwrap().len() >= image.end() {
            break;
        }
        other
            .assert(
                a,
                "name",
                Value::Str(format!("other {n}")),
                Some(Tick(100 + n)),
            )
            .unwrap();
    }
    assert!(fs::metadata(&f.path).unwrap().len() >= image.end());
    assert_eq!(image.publish().unwrap(), Err(DeltaSkip::Diverged));
    assert!(!f.layer.exists());

    // The base's payload, which a fresh reader would have rehashed.
    let mut f = fixture();
    edit(&mut f.writer);
    let image = f.writer.checkpoint_delta_image(25).unwrap().unwrap();
    let last = fs::metadata(&f.base).unwrap().len() as usize - 1;
    flip(&f.base, last);
    assert_eq!(image.publish().unwrap(), Err(DeltaSkip::Diverged));
    assert!(!f.layer.exists());
    // The ordinary path then repairs the generation from the journal.
    let reader = World::open_read_only(&f.path).unwrap();
    assert_eq!(reader.replayed_commits(), f.writer.latest_tx().0);
    reader.checkpoint_incremental(25).unwrap();
    assert_eq!(
        World::open_read_only(&f.path).unwrap().replayed_commits(),
        0
    );
}

#[test]
fn a_damaged_writer_delta_falls_back_to_its_base_and_doctor_reports_it() {
    let mut f = fixture();
    edit(&mut f.writer);
    let image = f.writer.checkpoint_delta_image(25).unwrap().unwrap();
    image.publish().unwrap().unwrap();
    let intact = fs::read(&f.layer).unwrap();
    for at in [intact.len() - 1, intact.len() / 2, 100] {
        let mut damaged = intact.clone();
        damaged[at] ^= 4;
        fs::write(&f.layer, damaged).unwrap();
        let opened = World::open_read_only(&f.path).unwrap();
        assert_eq!(opened.replayed_commits(), 5);
        same_world(&opened, &f.writer);
        assert_eq!(
            World::invalid_checkpoints(&f.path).unwrap(),
            std::slice::from_ref(&f.layer)
        );
    }
    // Republishing the same image repairs the slot.
    assert_eq!(image.publish().unwrap(), Ok(image.end()));
    assert_eq!(fs::read(&f.layer).unwrap(), intact);
    assert!(World::invalid_checkpoints(&f.path).unwrap().is_empty());
    // With the base gone the delta alone opens nothing.
    fs::remove_file(&f.base).unwrap();
    assert_eq!(image.publish().unwrap(), Err(DeltaSkip::Diverged));
    assert_eq!(
        World::open_read_only(&f.path).unwrap().replayed_commits(),
        f.writer.latest_tx().0
    );
}

#[test]
fn handles_that_cannot_source_a_delta_say_so_and_publish_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    // Built by journal replay: no full generation underneath.
    let mut replayed = load_fixture_to(SEED, &path).unwrap();
    assert_eq!(
        replayed.checkpoint_delta_image(25).unwrap().unwrap_err(),
        DeltaSkip::NoBase
    );
    replayed.checkpoint().unwrap();
    // Publishing a base does not turn the publisher's tables into overlays.
    replayed.create_entity("PERSON", Some("c")).unwrap();
    assert_eq!(
        replayed.checkpoint_delta_image(25).unwrap().unwrap_err(),
        DeltaSkip::NoBase
    );
    drop(replayed);
    assert!(
        World::in_memory(kala_core::Schema::new())
            .unwrap()
            .checkpoint_delta_image(25)
            .is_err()
    );

    let mut f = fixture();
    // Nothing after the base.
    assert_eq!(
        f.writer.checkpoint_delta_image(25).unwrap().unwrap_err(),
        DeltaSkip::NoBase
    );
    for percent in [0, 101] {
        assert!(f.writer.checkpoint_delta_image(percent).is_err());
    }
    edit(&mut f.writer);
    // The changed keys alone exceed one percent of this base.
    assert_eq!(
        f.writer.checkpoint_delta_image(1).unwrap().unwrap_err(),
        DeltaSkip::TooLarge
    );
    // A large value passes that estimate and stops at the encoder's cap.
    let a = f.writer.entity_by_handle("a").unwrap();
    f.writer
        .assert(a, "note", Value::Str("y".repeat(65_536)), Some(Tick(90)))
        .unwrap();
    let image = f.writer.checkpoint_delta_image(100).unwrap().unwrap();
    assert_eq!(image.publish().unwrap(), Err(DeltaSkip::TooLarge));
    assert!(!f.layer.exists());
    let files = fs::read_dir(f.path.parent().unwrap()).unwrap().count();
    assert_eq!(files, 2, "a refused publication leaves no temporary file");
    // The ordinary path rotates to a full generation.
    assert_eq!(
        World::open_read_only(&f.path)
            .unwrap()
            .checkpoint_incremental(100)
            .unwrap(),
        image.end()
    );
    assert_eq!(magic(&f.layer), *b"KALACK04");
    // The writer still stands on the older base, which is no longer current.
    f.writer
        .assert(a, "name", Value::Str("after".into()), Some(Tick(95)))
        .unwrap();
    let stale = f.writer.checkpoint_delta_image(100).unwrap().unwrap();
    // Refused either way: its cumulative delta is still over the limit.
    assert!(stale.publish().unwrap().is_err());
    assert_eq!(magic(&f.base), *b"KALACK04");
    assert_eq!(magic(&f.layer), *b"KALACK04");
    assert_eq!(
        World::open_read_only(&f.path).unwrap().replayed_commits(),
        1
    );
    // A writer reopened on the new base sources deltas again.
    let reopened = World::open(&f.path).unwrap();
    let image = reopened.checkpoint_delta_image(100).unwrap().unwrap();
    assert_eq!(image.publish().unwrap(), Ok(image.end()));
    assert_eq!(magic(&f.base), *b"KALADL01");
    assert_eq!(
        World::open_read_only(&f.path).unwrap().replayed_commits(),
        0
    );
    assert!(World::invalid_checkpoints(&f.path).unwrap().is_empty());
}

#[test]
fn a_full_rotation_between_image_sync_and_rename_preserves_the_newer_base() {
    let mut f = fixture();
    let a = f.writer.entity_by_handle("a").unwrap();
    f.writer
        .assert(a, "name", Value::Str("one".into()), Some(Tick(20)))
        .unwrap();
    let competing = World::open_read_only(&f.path).unwrap();
    let mid = competing.chain_tip().unwrap().end;
    f.writer
        .assert(a, "name", Value::Str("two".into()), Some(Tick(30)))
        .unwrap();
    let image = f.writer.checkpoint_delta_image(100).unwrap().unwrap();
    on_log_hook(LogHook::CheckpointSynced, move || {
        competing.checkpoint().unwrap();
    });
    assert_eq!(image.publish().unwrap(), Err(DeltaSkip::Diverged));
    assert_eq!(World::checkpoint_offset(&f.path), Some(mid));
    assert_eq!(magic(&f.base), *b"KALACK04");
    assert_eq!(magic(&f.layer), *b"KALACK04");
    let files = fs::read_dir(f.path.parent().unwrap()).unwrap().count();
    assert_eq!(files, 3, "the refused delta leaves no temporary file");
    let retry = World::open_read_only(&f.path).unwrap();
    assert_eq!(retry.replayed_commits(), 1);
    retry.checkpoint_incremental(100).unwrap();
    assert_eq!(
        World::open_read_only(&f.path).unwrap().replayed_commits(),
        0
    );
    assert!(World::invalid_checkpoints(&f.path).unwrap().is_empty());
}

//! Handles opened in one process from the same verified full checkpoint read
//! one decoded copy of it. Sharing must be invisible: each handle answers as
//! a handle that decoded its own copy would, a write stays on the handle
//! that made it, and a checkpoint file is verified on every open whether or
//! not its decoded form is already in memory.
//!
//! Every test opens through its own registry, so tests share nothing with
//! each other or with the process-wide registry the ordinary opens use.
mod common;

use common::spans;
use kala_core::doctor::{DoctorOptions, doctor};
use kala_core::log::EntryBody;
use kala_core::*;
use proptest::prelude::*;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

fn schema() -> Schema {
    Schema::new()
        .node_type("CHARACTER")
        .attribute(AttrDef::new(
            "tag",
            ValueType::Str,
            Kind::State,
            Cardinality::Many,
        ))
        .attribute(AttrDef::new("note", ValueType::Str, Kind::State, Cardinality::Many).unindexed())
        .attribute(AttrDef::new("knows", ValueType::Ref, Kind::State, Cardinality::Many).directed())
}

fn tag(s: &str) -> Value {
    Value::Str(s.into())
}

/// A file-backed world with history worth sharing: facts in every index,
/// an unindexed value, a correction, then a full checkpoint. The handle
/// that wrote it is dropped, so nothing holds the checkpoint's base yet.
fn checkpointed() -> (tempfile::TempDir, PathBuf, EntityId, EntityId) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut w = World::create(&path, schema()).unwrap();
    let greg = w.create_entity("CHARACTER", Some("greg")).unwrap();
    let mara = w.create_entity("CHARACTER", Some("mara")).unwrap();
    let first = w
        .assert(greg, "tag", tag("a"), Some(Tick(1)))
        .unwrap()
        .entries[0];
    w.assert(greg, "note", tag("kept in the value table"), Some(Tick(2)))
        .unwrap();
    w.assert(greg, "knows", Value::Ref(mara), Some(Tick(3)))
        .unwrap();
    w.correct(
        first,
        Correction::Replace {
            value: Some(tag("b")),
            tick: None,
            op: None,
            precision: None,
        },
    )
    .unwrap();
    w.checkpoint().unwrap();
    (dir, path, greg, mara)
}

/// Everything a handle can be asked, as one comparable value.
type State = (
    IndexDump,
    Vec<EntryInfo>,
    TxId,
    Tick,
    Vec<Tick>,
    Vec<AttrStats>,
);

fn state(w: &World) -> State {
    (
        w.index_dump(),
        w.entries().collect(),
        w.latest_tx(),
        w.latest_tick(),
        (0..=w.latest_tx().0)
            .map(|tx| w.at_canon(TxId(tx)).latest_tick())
            .collect(),
        ["tag", "note", "knows"]
            .map(|attr| w.attr_stats(attr).unwrap())
            .to_vec(),
    )
}

/// What a handle that shares nothing reads from the same journal bytes: a
/// whole replay of a copy that has no checkpoint beside it.
fn replayed(path: &Path) -> State {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy.kala");
    fs::copy(path, &copy).unwrap();
    let world = World::open_read_only(&copy).unwrap();
    assert_eq!(world.replayed_commits(), world.latest_tx().0);
    state(&world)
}

fn assert_clean(w: &World) {
    let report = doctor(w, &DoctorOptions::default());
    assert!(report.errors().is_empty(), "{:?}", report.errors());
}

fn slot(path: &Path, n: u8) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".checkpoint.{n}"));
    name.into()
}

#[test]
fn handles_opened_from_one_checkpoint_share_its_decoded_base() {
    let (_dir, path, ..) = checkpointed();
    let bases = BaseRegistry::new();
    let writer = World::open_with_bases(&path, &bases).unwrap();
    let reader = World::open_read_only_with_bases(&path, &bases).unwrap();
    let second = World::open_read_only_with_bases(&path, &bases).unwrap();
    assert_eq!(bases.live(), 1);
    assert!(writer.shares_checkpoint_base_with(&reader));
    assert!(reader.shares_checkpoint_base_with(&second));
    let expected = replayed(&path);
    for world in [&writer, &reader, &second] {
        assert_eq!(world.replayed_commits(), 0);
        assert_eq!(state(world), expected);
        assert_clean(world);
    }
    assert!(World::invalid_checkpoints(&path).unwrap().is_empty());
}

#[test]
fn separate_registries_and_the_process_registry_share_nothing() {
    let (_dir, path, ..) = checkpointed();
    let (one, other) = (BaseRegistry::new(), BaseRegistry::new());
    let a = World::open_read_only_with_bases(&path, &one).unwrap();
    let b = World::open_read_only_with_bases(&path, &other).unwrap();
    let ordinary = World::open_read_only(&path).unwrap();
    assert!(!a.shares_checkpoint_base_with(&b));
    assert!(!a.shares_checkpoint_base_with(&ordinary));
    assert_eq!((one.live(), other.live()), (1, 1));
    assert_eq!(state(&a), state(&b));
    // The ordinary entry points share through the process-wide registry.
    assert!(ordinary.shares_checkpoint_base_with(&World::open(&path).unwrap()));
}

#[test]
fn a_write_stays_on_its_handle_until_the_other_catches_up() {
    let (_dir, path, greg, mara) = checkpointed();
    let bases = BaseRegistry::new();
    let mut writer = World::open_with_bases(&path, &bases).unwrap();
    let mut reader = World::open_read_only_with_bases(&path, &bases).unwrap();
    let before = state(&reader);

    // One of everything the derived tables hold: a new entity, new and
    // repeated values, a retract of a base row, a new unindexed value, a
    // later maximum tick, and corrections of base and of new entries.
    let sam = writer.create_entity("CHARACTER", Some("sam")).unwrap();
    writer.assert(sam, "tag", tag("b"), Some(Tick(9))).unwrap();
    writer.assert(greg, "tag", tag("c"), Some(Tick(4))).unwrap();
    writer
        .retract(greg, "knows", Value::Ref(mara), Some(Tick(5)))
        .unwrap();
    writer
        .assert(mara, "note", tag("a second long value"), Some(Tick(6)))
        .unwrap();
    let late = writer
        .assert(mara, "knows", Value::Ref(sam), Some(Tick(50)))
        .unwrap()
        .entries[0];
    writer.correct(late, Correction::Delete).unwrap();
    let base_fact = writer
        .entries()
        .find(|e| matches!(&e.body, EntryBody::Fact { tick: Tick(3), .. }))
        .unwrap()
        .id;
    writer.correct(base_fact, Correction::Delete).unwrap();

    assert_eq!(
        state(&reader),
        before,
        "the reader saw the writer's overlay"
    );
    assert!(reader.entity_by_handle("sam").is_none());
    assert_eq!(state(&writer), replayed(&path));
    assert!(writer.shares_checkpoint_base_with(&reader));

    assert_eq!(reader.catch_up().unwrap(), 8);
    assert_eq!(state(&reader), state(&writer));
    assert!(writer.shares_checkpoint_base_with(&reader));
    assert_eq!(bases.live(), 1);
    assert_clean(&reader);
    assert_clean(&writer);

    // A handle opened now replays the same tail over the same base.
    let late_reader = World::open_read_only_with_bases(&path, &bases).unwrap();
    assert_eq!(late_reader.replayed_commits(), 8);
    assert!(late_reader.shares_checkpoint_base_with(&writer));
    assert_eq!(state(&late_reader), state(&writer));
}

#[test]
fn a_delta_loads_onto_the_shared_base_without_touching_other_handles() {
    let (_dir, path, greg, _) = checkpointed();
    let bases = BaseRegistry::new();
    let mut writer = World::open_with_bases(&path, &bases).unwrap();
    writer.assert(greg, "tag", tag("c"), Some(Tick(7))).unwrap();
    let stale = World::open_read_only_with_bases(&path, &bases).unwrap();
    writer
        .assert(greg, "note", tag("after"), Some(Tick(8)))
        .unwrap();
    let before = state(&stale);

    // The worker's sequence: a private handle, then a cumulative delta.
    let worker = World::open_read_only_with_bases(&path, &bases).unwrap();
    assert!(worker.shares_checkpoint_base_with(&writer));
    worker.checkpoint_incremental(100).unwrap();
    drop(worker);
    assert_eq!(&fs::read(slot(&path, 1)).unwrap()[..8], b"KALADL01");

    let loaded = World::open_read_only_with_bases(&path, &bases).unwrap();
    assert_eq!(loaded.replayed_commits(), 0);
    assert!(loaded.shares_checkpoint_base_with(&writer));
    assert!(loaded.shares_checkpoint_base_with(&stale));
    assert_eq!(state(&loaded), state(&writer));
    assert_eq!(state(&loaded), replayed(&path));
    assert_eq!(state(&stale), before);
    assert_eq!(bases.live(), 1);
    assert!(World::invalid_checkpoints(&path).unwrap().is_empty());
}

#[test]
fn a_replaced_base_is_decoded_again_and_the_old_one_stays_with_its_handles() {
    let (_dir, path, greg, _) = checkpointed();
    let bases = BaseRegistry::new();
    let mut writer = World::open_with_bases(&path, &bases).unwrap();
    let old_reader = World::open_read_only_with_bases(&path, &bases).unwrap();
    let before = state(&old_reader);
    writer.assert(greg, "tag", tag("c"), Some(Tick(7))).unwrap();

    // A full generation covering the new write goes to the other slot.
    World::open_read_only_with_bases(&path, &bases)
        .unwrap()
        .checkpoint()
        .unwrap();
    assert_eq!(&fs::read(slot(&path, 1)).unwrap()[..8], b"KALACK04");

    let new_reader = World::open_read_only_with_bases(&path, &bases).unwrap();
    assert_eq!(new_reader.replayed_commits(), 0);
    assert!(!new_reader.shares_checkpoint_base_with(&writer));
    assert!(!new_reader.shares_checkpoint_base_with(&old_reader));
    assert!(writer.shares_checkpoint_base_with(&old_reader));
    assert_eq!(bases.live(), 2);
    let again = World::open_read_only_with_bases(&path, &bases).unwrap();
    assert!(again.shares_checkpoint_base_with(&new_reader));
    assert_eq!(bases.live(), 2);

    assert_eq!(state(&new_reader), state(&writer));
    assert_eq!(state(&old_reader), before);
    drop((writer, old_reader));
    assert_eq!(bases.live(), 1);
    assert_eq!(state(&again), replayed(&path));
}

#[test]
fn the_registry_entry_ends_with_the_last_handle() {
    let (_dir, path, ..) = checkpointed();
    let bases = BaseRegistry::new();
    assert_eq!(bases.live(), 0);
    let a = World::open_read_only_with_bases(&path, &bases).unwrap();
    let b = World::open_with_bases(&path, &bases).unwrap();
    assert_eq!(bases.live(), 1);
    drop(a);
    assert_eq!(bases.live(), 1);
    let c = World::open_read_only_with_bases(&path, &bases).unwrap();
    assert!(c.shares_checkpoint_base_with(&b));
    drop(b);
    drop(c);
    assert_eq!(bases.live(), 0);
    // Nothing is left to reuse: the next open decodes the file again.
    let d = World::open_read_only_with_bases(&path, &bases).unwrap();
    assert_eq!((bases.live(), d.replayed_commits()), (1, 0));
    assert_eq!(state(&d), replayed(&path));
}

#[test]
fn a_tampered_checkpoint_is_rejected_while_its_old_base_is_in_memory() {
    let (_dir, path, greg, _) = checkpointed();
    let bases = BaseRegistry::new();
    let holder = World::open_read_only_with_bases(&path, &bases).unwrap();
    let expected = state(&holder);
    let file = slot(&path, 0);
    let intact = fs::read(&file).unwrap();

    // Damage anywhere in the file: the fixed header, the first payload
    // bytes (the catalog a sharing open still decodes), the middle and the
    // last byte. The decoded base is live in the registry each time.
    for at in [8, 150, intact.len() / 2, intact.len() - 1] {
        let mut damaged = intact.clone();
        damaged[at] ^= 0x10;
        fs::write(&file, &damaged).unwrap();
        let opened = World::open_read_only_with_bases(&path, &bases).unwrap();
        assert_eq!(
            opened.replayed_commits(),
            opened.latest_tx().0,
            "byte {at}: a damaged file was not replaced by the journal"
        );
        assert!(!opened.shares_checkpoint_base_with(&holder), "byte {at}");
        assert_eq!(state(&opened), expected, "byte {at}");
        assert_eq!(bases.live(), 1, "byte {at}");
    }
    // A truncated file is refused the same way.
    fs::write(&file, &intact[..intact.len() - 1]).unwrap();
    let opened = World::open_with_bases(&path, &bases).unwrap();
    assert!(!opened.shares_checkpoint_base_with(&holder));
    assert_eq!(opened.replayed_commits(), opened.latest_tx().0);
    drop(opened);

    // A journal that no longer matches the checkpoint is not hidden by the
    // base in memory either: the open replays the journal as it now is.
    fs::write(&file, &intact).unwrap();
    assert!(
        World::open_read_only_with_bases(&path, &bases)
            .unwrap()
            .shares_checkpoint_base_with(&holder)
    );
    let mut journal = fs::read(&path).unwrap();
    let last = *spans(&journal).last().unwrap();
    journal.truncate(last.start);
    fs::write(&path, &journal).unwrap();
    let cut = World::open_read_only_with_bases(&path, &bases).unwrap();
    assert!(!cut.shares_checkpoint_base_with(&holder));
    assert_eq!(cut.latest_tx().0, holder.latest_tx().0 - 1);
    assert_eq!(state(&cut), replayed(&path));
    assert_eq!(state(&holder), expected);
    let _ = greg;
}

#[test]
fn another_journal_with_the_same_content_does_not_alias() {
    let (dir, path, greg, _) = checkpointed();
    let bases = BaseRegistry::new();
    let original = World::open_read_only_with_bases(&path, &bases).unwrap();

    // Byte-identical journal, different file. A copied sidecar names the
    // first journal and is ignored; the copy's own checkpoint holds the
    // same derived state under its own journal's identity.
    let twin = dir.path().join("twin.kala");
    fs::copy(&path, &twin).unwrap();
    fs::copy(slot(&path, 0), slot(&twin, 0)).unwrap();
    let foreign = World::open_read_only_with_bases(&twin, &bases).unwrap();
    assert_eq!(foreign.replayed_commits(), foreign.latest_tx().0);
    assert!(!foreign.shares_checkpoint_base_with(&original));
    assert_eq!(bases.live(), 1);
    foreign.checkpoint().unwrap();
    drop(foreign);

    let mut twin_writer = World::open_with_bases(&twin, &bases).unwrap();
    let twin_reader = World::open_read_only_with_bases(&twin, &bases).unwrap();
    assert_eq!(twin_writer.replayed_commits(), 0);
    assert!(twin_writer.shares_checkpoint_base_with(&twin_reader));
    assert!(!twin_writer.shares_checkpoint_base_with(&original));
    assert_eq!(bases.live(), 2);
    assert_eq!(state(&twin_reader), state(&original));

    // The two worlds diverge without seeing each other.
    let before = state(&original);
    twin_writer
        .assert(greg, "tag", tag("twin only"), Some(Tick(40)))
        .unwrap();
    assert_eq!(state(&original), before);
    assert_eq!(state(&twin_reader), before);
    assert_eq!(state(&twin_writer), replayed(&twin));
}

fn append_raw(path: &Path, more: &[u8]) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(more).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn a_failed_catch_up_rolls_back_over_a_shared_prefix() {
    let (_dir, path, greg, _) = checkpointed();
    let bases = BaseRegistry::new();
    let mut writer = World::open_with_bases(&path, &bases).unwrap();
    writer
        .assert(greg, "tag", tag("x"), Some(Tick(11)))
        .unwrap();
    let mut reader = World::open_read_only_with_bases(&path, &bases).unwrap();
    let mut follower = World::open_with_bases(&path, &bases).unwrap();
    let witness = World::open_read_only_with_bases(&path, &bases).unwrap();
    let before = state(&reader);

    // Right framing and chain, wrong content: a transaction that defines an
    // entity and then repeats a fact that already holds. A catch-up applies
    // the definition, meets the no-op and must undo the whole transaction.
    let base = fs::read(&path).unwrap();
    let good = {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("copy.kala");
        fs::write(&copy, &base).unwrap();
        let mut w = World::open(&copy).unwrap();
        let mut txn = w.begin();
        txn.create_entity("CHARACTER", Some("sam")).unwrap();
        txn.assert(greg, "tag", tag("y"), Some(Tick(11))).unwrap();
        txn.commit().unwrap();
        fs::read(&copy).unwrap()
    };
    let mut bad = good;
    let last = *spans(&bad).last().unwrap();
    let at = (last.body_start..last.end)
        .rev()
        .find(|&i| bad[i] == b'y')
        .unwrap();
    bad[at] = b'x';
    let last_index = spans(&bad).len() - 1;
    common::rechain(&mut bad, last_index);
    append_raw(&path, &bad[base.len()..]);

    for (name, handle) in [("read-only", &mut reader), ("writable", &mut follower)] {
        let err = handle.catch_up().unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)), "{name}: {err:?}");
        assert_eq!(state(handle), before, "{name}: rolled back whole");
        assert!(handle.entity_by_handle("sam").is_none(), "{name}");
        // The rebuild owns its tables: it left the base to the others.
        assert!(!handle.shares_checkpoint_base_with(&witness), "{name}");
        let copy = handle.preview_copy().unwrap();
        assert_eq!(copy.index_dump(), handle.index_dump(), "{name}");
    }
    // The handles still on the base are exactly as they were.
    assert_eq!(state(&witness), before);
    assert!(witness.shares_checkpoint_base_with(&writer));
    assert_eq!(bases.live(), 1);
}

#[test]
fn private_transactions_read_and_commit_over_a_shared_prefix() {
    let (_dir, path, greg, mara) = checkpointed();
    let bases = BaseRegistry::new();
    let pinned = World::open_read_only_with_bases(&path, &bases).unwrap();
    let before = state(&pinned);
    let mut other = World::open_with_bases(&path, &bases).unwrap();
    other
        .assert(mara, "tag", tag("elsewhere"), Some(Tick(20)))
        .unwrap();

    // A writer started at the pinned snapshot stands on a detached copy of
    // it: the same base, private edits, then a commit over the other write.
    let mut txn = World::open_with_bases(&path, &bases)
        .unwrap()
        .into_transaction_at(&pinned)
        .unwrap();
    txn.with(|t| t.assert(greg, "tag", tag("private"), Some(Tick(21))))
        .unwrap();
    let view = txn.read_view().unwrap();
    assert_eq!(view.latest_tick(), Tick(21));
    assert_eq!(
        view.as_of(greg, "tag", Tick(21)).unwrap(),
        [tag("b"), tag("private")]
    );
    assert_eq!(state(&pinned), before);
    let (committed, result) = txn.commit();
    result.unwrap();
    assert_eq!(state(&committed), replayed(&path));
    assert_eq!(state(&pinned), before);
    assert_clean(&committed);

    // A discarded transaction leaves its handle on the base.
    let mut dropped = World::open_with_bases(&path, &bases)
        .unwrap()
        .into_transaction();
    dropped
        .with(|t| t.assert(greg, "tag", tag("never"), Some(Tick(99))))
        .unwrap();
    let handle = dropped.rollback();
    assert!(handle.shares_checkpoint_base_with(&pinned));
    assert_eq!(state(&handle), replayed(&path));
    assert_eq!(bases.live(), 1);
}

#[test]
fn a_base_keeps_serving_handles_on_other_threads() {
    let (_dir, path, greg, _) = checkpointed();
    let bases = BaseRegistry::new();
    let mut writer = World::open_with_bases(&path, &bases).unwrap();
    let expected = state(&writer);
    // Every reader opens before the first commit. A reader that opened
    // after another had rotated to a new generation would load that one.
    let opened = std::sync::Barrier::new(5);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let reader = World::open_read_only_with_bases(&path, &bases).unwrap();
                    opened.wait();
                    reader.checkpoint_incremental(25).unwrap();
                    reader
                })
            })
            .collect();
        opened.wait();
        for n in 0..20 {
            writer
                .assert(greg, "tag", tag(&format!("w{n}")), Some(Tick(100 + n)))
                .unwrap();
        }
        for worker in workers {
            let mut reader = worker.join().unwrap();
            assert!(reader.shares_checkpoint_base_with(&writer));
            reader.catch_up().unwrap();
            assert_eq!(state(&reader), state(&writer));
        }
    });
    assert_ne!(state(&writer), expected);
    assert_eq!(state(&writer), replayed(&path));
    assert_eq!(bases.live(), 1);
}

#[derive(Clone, Debug)]
enum Step {
    Create,
    Tag {
        who: usize,
        value: u8,
        tick: i64,
        retract: bool,
    },
    Note {
        who: usize,
        value: u8,
        tick: i64,
    },
    Knows {
        who: usize,
        whom: usize,
        tick: i64,
        retract: bool,
    },
    Delete {
        nth: usize,
    },
    Replace {
        nth: usize,
        value: u8,
    },
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let step = prop_oneof![
        1 => Just(Step::Create),
        4 => (0usize..6, 0u8..4, -3i64..12, any::<bool>())
            .prop_map(|(who, value, tick, retract)| Step::Tag { who, value, tick, retract }),
        2 => (0usize..6, 0u8..3, -3i64..12).prop_map(|(who, value, tick)| Step::Note { who, value, tick }),
        3 => (0usize..6, 0usize..6, -3i64..12, any::<bool>())
            .prop_map(|(who, whom, tick, retract)| Step::Knows { who, whom, tick, retract }),
        1 => (0usize..40).prop_map(|nth| Step::Delete { nth }),
        1 => (0usize..40, 0u8..4).prop_map(|(nth, value)| Step::Replace { nth, value }),
    ];
    prop::collection::vec(step, 0..24)
}

/// Applies what the store accepts and ignores what it refuses: the journal
/// decides the expected state, through a whole replay.
fn apply(w: &mut World, steps: &[Step]) {
    for step in steps {
        let people: Vec<_> = (0..)
            .map_while(|n| w.entity_by_handle(&format!("p{n}")))
            .collect();
        let pick = |n: usize| people[n % people.len()];
        let facts: Vec<_> = w
            .entries()
            .filter(|e| matches!(e.body, EntryBody::Fact { .. }))
            .map(|e| e.id)
            .collect();
        let _ = match step {
            Step::Create => w
                .create_entity("CHARACTER", Some(&format!("p{}", people.len())))
                .map(|_| ()),
            Step::Tag {
                who,
                value,
                tick,
                retract,
            } => {
                let value = tag(&format!("t{value}"));
                if *retract {
                    w.retract(pick(*who), "tag", value, Some(Tick(*tick)))
                        .map(|_| ())
                } else {
                    w.assert(pick(*who), "tag", value, Some(Tick(*tick)))
                        .map(|_| ())
                }
            }
            Step::Note { who, value, tick } => w
                .assert(
                    pick(*who),
                    "note",
                    tag(&format!("a long note {value}")),
                    Some(Tick(*tick)),
                )
                .map(|_| ()),
            Step::Knows {
                who,
                whom,
                tick,
                retract,
            } => {
                let value = Value::Ref(pick(*whom));
                if *retract {
                    w.retract(pick(*who), "knows", value, Some(Tick(*tick)))
                        .map(|_| ())
                } else {
                    w.assert(pick(*who), "knows", value, Some(Tick(*tick)))
                        .map(|_| ())
                }
            }
            Step::Delete { nth } if !facts.is_empty() => w
                .correct(facts[nth % facts.len()], Correction::Delete)
                .map(|_| ()),
            Step::Replace { nth, value } if !facts.is_empty() => w
                .correct(
                    facts[nth % facts.len()],
                    Correction::Replace {
                        value: None,
                        tick: Some(Tick(i64::from(*value) - 2)),
                        op: None,
                        precision: None,
                    },
                )
                .map(|_| ()),
            Step::Delete { .. } | Step::Replace { .. } => Ok(()),
        };
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    // Whatever was written before and after a checkpoint, by whichever
    // handle, every handle on the shared base answers as a whole replay of
    // the journal does, through full and delta generations.
    #[test]
    fn handles_on_a_shared_base_match_a_whole_replay(
        before in steps(),
        by_writer in steps(),
        by_second in steps(),
        after_delta in steps(),
        rotate in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("world.kala");
        let mut seed = World::create(&path, schema()).unwrap();
        seed.create_entity("CHARACTER", Some("p0")).unwrap();
        apply(&mut seed, &before);
        seed.checkpoint().unwrap();
        drop(seed);

        let bases = BaseRegistry::new();
        let mut writer = World::open_with_bases(&path, &bases).unwrap();
        let mut second = World::open_with_bases(&path, &bases).unwrap();
        let mut reader = World::open_read_only_with_bases(&path, &bases).unwrap();
        let at_base = replayed(&path);
        prop_assert_eq!(&state(&reader), &at_base);

        apply(&mut writer, &by_writer);
        prop_assert_eq!(&state(&reader), &at_base);
        apply(&mut second, &by_second);
        prop_assert_eq!(&state(&reader), &at_base);
        second.catch_up().unwrap();
        prop_assert_eq!(state(&second), replayed(&path));

        // The worker's turn: a private handle publishes a delta, or a full
        // generation that the handles already open do not stand on.
        let worker = World::open_read_only_with_bases(&path, &bases).unwrap();
        prop_assert!(worker.shares_checkpoint_base_with(&writer));
        if rotate {
            worker.checkpoint().unwrap();
        } else {
            worker.checkpoint_incremental(100).unwrap();
        }
        drop(worker);
        prop_assert!(World::invalid_checkpoints(&path).unwrap().is_empty());
        // A delta larger than its small base is published as a full one.
        let rotate = [0, 1].iter().all(|n| {
            fs::read(slot(&path, *n)).is_ok_and(|bytes| bytes.starts_with(b"KALACK04"))
        });

        apply(&mut writer, &after_delta);
        let expected = replayed(&path);
        let fresh = World::open_read_only_with_bases(&path, &bases).unwrap();
        prop_assert_eq!(fresh.shares_checkpoint_base_with(&reader), !rotate);
        reader.catch_up().unwrap();
        second.catch_up().unwrap();
        writer.catch_up().unwrap();
        for world in [&writer, &second, &reader, &fresh] {
            prop_assert_eq!(&state(world), &expected);
            prop_assert!(doctor(world, &DoctorOptions::default()).errors().is_empty());
        }
        prop_assert_eq!(bases.live(), 1 + usize::from(rotate));

        // A generation written from a handle on the shared base is the
        // generation a whole replay writes.
        fresh.checkpoint().unwrap();
        prop_assert!(World::invalid_checkpoints(&path).unwrap().is_empty());
        let reopened = World::open_read_only_with_bases(&path, &bases).unwrap();
        prop_assert_eq!(reopened.replayed_commits(), 0);
        prop_assert_eq!(&state(&reopened), &expected);
    }
}

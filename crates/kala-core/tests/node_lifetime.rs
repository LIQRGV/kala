//! The set of ever-retired nodes behind the lifetime fast path must follow
//! every way a world's indexes are built: commit, delta checkpoint, replay
//! and the staged layer of an open transaction.
use kala_core::{
    AttrDef, Cardinality, Correction, Direction, EntityId, Error, Kind, Schema, Tick, Value,
    ValueType, WorkMeter, World,
};
use std::fs;

fn schema() -> Schema {
    Schema::new()
        .node_type("Person")
        .attribute(AttrDef::new(
            "score",
            ValueType::I64,
            Kind::State,
            Cardinality::Many,
        ))
        .attribute(AttrDef::new("knows", ValueType::Ref, Kind::State, Cardinality::Many).directed())
}

/// A hub that knows, and is known by, each of `n` partners from tick 10.
fn hub_world(world: &mut World, n: usize) -> (EntityId, Vec<EntityId>) {
    let hub = world.create_entity("Person", Some("hub")).unwrap();
    let mut partners = Vec::new();
    for i in 0..n {
        let partner = world
            .create_entity("Person", Some(&format!("p{i}")))
            .unwrap();
        world
            .assert(hub, "knows", Value::Ref(partner), Some(Tick(10)))
            .unwrap();
        world
            .assert(partner, "knows", Value::Ref(hub), Some(Tick(10)))
            .unwrap();
        partners.push(partner);
    }
    (hub, partners)
}

fn retire(world: &mut World, node: EntityId, tick: i64) -> kala_core::EntryId {
    let mut tx = world.begin();
    tx.retire_node(node, Tick(tick)).unwrap();
    tx.commit().unwrap().entries[0]
}

fn partners(world: &World, hub: EntityId, dir: Direction, tick: i64) -> Vec<EntityId> {
    world
        .neighbors(hub, "knows", dir, Tick(tick))
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

#[test]
fn retirements_in_a_delta_checkpoint_tail_stay_retired_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let layer = dir.path().join("world.kala.checkpoint.1");
    let mut writer = World::create(&path, schema()).unwrap();
    let (hub, p) = hub_world(&mut writer, 4);
    // The full base predates the marker attribute and every retirement.
    writer.checkpoint_incremental(100).unwrap();
    assert_eq!(
        &fs::read(dir.path().join("world.kala.checkpoint.0")).unwrap()[..8],
        b"KALACK04"
    );
    let before = writer.latest_tx();
    retire(&mut writer, p[0], 30);
    World::open_read_only(&path)
        .unwrap()
        .checkpoint_incremental(100)
        .unwrap();
    assert_eq!(&fs::read(&layer).unwrap()[..8], b"KALADL01");
    // A second delta extends a set the first delta created, and carries a
    // retirement that a correction deletes again.
    retire(&mut writer, p[1], 30);
    let undone = retire(&mut writer, p[2], 30);
    writer.correct(undone, Correction::Delete).unwrap();
    World::open_read_only(&path)
        .unwrap()
        .checkpoint_incremental(100)
        .unwrap();
    assert_eq!(&fs::read(&layer).unwrap()[..8], b"KALADL01");
    drop(writer);

    let journal = dir.path().join("journal-only.kala");
    fs::copy(&path, &journal).unwrap();
    let from_delta = World::open_read_only(&path).unwrap();
    assert_eq!(from_delta.replayed_commits(), 0);
    let replayed = World::open_read_only(&journal).unwrap();
    assert!(replayed.replayed_commits() > 0);
    assert_eq!(from_delta.index_dump(), replayed.index_dump());
    for world in [&from_delta, &replayed] {
        let latest = world.at_canon(world.latest_tx());
        for dir in [Direction::Out, Direction::In] {
            assert_eq!(partners(world, hub, dir, 40), [p[2], p[3]]);
            assert_eq!(partners(world, hub, dir, 29), p);
        }
        assert!(!latest.is_visible_at(p[0], Tick(30)));
        assert!(!latest.is_visible_at(p[1], Tick(30)));
        assert!(latest.is_visible_at(p[1], Tick(29)));
        assert!(latest.is_visible_at(p[2], Tick(40)));
        assert!(world.at_canon(before).is_visible_at(p[0], Tick(40)));
        assert_eq!(
            world
                .at_canon(before)
                .neighbors(hub, "knows", Direction::Out, Tick(40))
                .unwrap()
                .len(),
            4
        );
    }
    drop((from_delta, replayed));

    // Lifetime validation reads the same set on the write side.
    let mut writer = World::open(&path).unwrap();
    for retired in [p[0], p[1]] {
        assert!(matches!(
            writer.assert(retired, "score", Value::I64(1), Some(Tick(50))),
            Err(Error::RetirementConflict { .. })
        ));
        assert!(matches!(
            writer.assert(hub, "knows", Value::Ref(retired), Some(Tick(50))),
            Err(Error::RetirementConflict { .. })
        ));
    }
    writer
        .assert(p[2], "score", Value::I64(1), Some(Tick(50)))
        .unwrap();
    writer
        .assert(p[0], "score", Value::I64(1), Some(Tick(29)))
        .unwrap();
}

#[test]
fn a_transaction_sees_its_own_staged_retirement() {
    let mut world = World::in_memory(schema()).unwrap();
    let (hub, p) = hub_world(&mut world, 3);
    // Once with no committed retirement at all, once beside a committed one.
    for (round, node) in [p[0], p[1]].into_iter().enumerate() {
        let live = p.len() - round;
        let mut tx = world.begin();
        tx.retire_node(node, Tick(30)).unwrap();
        let meter = WorkMeter::new();
        let held = |tx: &kala_core::Txn<'_>, entity, tick| {
            tx.values_at(entity, "knows", Tick(tick), 10, 1024, &meter)
                .unwrap()
                .values
        };
        assert_eq!(held(&tx, hub, 29).len(), p.len());
        assert_eq!(held(&tx, hub, 30).len(), live - 1);
        assert!(!held(&tx, hub, 30).contains(&Value::Ref(node)));
        assert_eq!(held(&tx, node, 29), [Value::Ref(hub)]);
        assert!(held(&tx, node, 30).is_empty());
        assert!(matches!(
            tx.assert(node, "score", Value::I64(1), Some(Tick(31))),
            Err(Error::RetirementConflict { .. })
        ));
        drop(tx);
        // The rejected write aborted the transaction: nothing was retired.
        assert!(
            world
                .at_canon(world.latest_tx())
                .is_visible_at(node, Tick(30))
        );
        retire(&mut world, node, 30);
        assert!(
            !world
                .at_canon(world.latest_tx())
                .is_visible_at(node, Tick(30))
        );
        assert_eq!(partners(&world, hub, Direction::Out, 30).len(), live - 1);
    }
}

#[test]
fn a_concurrent_retirement_invalidates_a_staged_later_fact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut world = World::create(&path, schema()).unwrap();
    let (hub, p) = hub_world(&mut world, 2);
    let mut other = World::open(&path).unwrap();
    // Once as the first retirement the journal has seen, once beside one.
    for node in p {
        let mut tx = world.begin();
        tx.assert(node, "score", Value::I64(7), Some(Tick(70)))
            .unwrap();
        retire(&mut other, node, 55);
        assert!(tx.commit().is_err());
        let mut tx = world.begin();
        tx.assert(hub, "knows", Value::Ref(node), Some(Tick(80)))
            .unwrap_err();
        drop(tx);
        let seen = World::open(&path).unwrap();
        let latest = seen.at_canon(seen.latest_tx());
        assert!(!latest.is_visible_at(node, Tick(55)));
        assert!(latest.as_of(node, "score", Tick(70)).unwrap().is_empty());
    }
}

//! Node lifetime applies in story time and in the canon that recorded it.
use kala_core::{
    AttrDef, Cardinality, Direction, EntityId, Kind, Schema, Tick, Value, ValueType, WorkMeter,
    World,
};
use kala_query::{Datum, Limits, Params, RunOptions};

fn delete(world: &mut World, tick: i64) -> Result<(), kala_cypher::write::WriteError> {
    delete_handle(world, "a", tick)
}

fn delete_handle(
    world: &mut World,
    handle: &str,
    tick: i64,
) -> Result<(), kala_cypher::write::WriteError> {
    let text = format!("MATCH (n {{kala_handle:'{handle}'}}) DETACH DELETE n AT TICK {tick}");
    let kala_cypher::ast::Statement::Write(stmt) = kala_cypher::parse_statement(&text).unwrap()
    else {
        panic!("expected write")
    };
    kala_cypher::write::execute(world, &stmt, &Params::new(), RunOptions::default()).map(|_| ())
}

fn count(world: &World, pattern: &str, tick: i64) -> i64 {
    let query = format!("MATCH {pattern} AT TICK {tick} RETURN count(*)");
    query_count(world, &query)
}

fn query_count(world: &World, query: &str) -> i64 {
    let plan = kala_cypher::prepare(world, query).unwrap();
    let rows = kala_query::run(world, &plan.plan, &Params::new(), &Limits::default())
        .unwrap()
        .rows;
    match &rows[..] {
        [row] => match row.as_slice() {
            [Datum::Value(Value::I64(n))] => *n,
            _ => panic!("{rows:?}"),
        },
        _ => panic!("{rows:?}"),
    }
}

fn schema() -> Schema {
    Schema::new()
        .node_type("Person")
        .attribute(AttrDef::new(
            "score",
            ValueType::I64,
            Kind::State,
            Cardinality::Many,
        ))
        .attribute(AttrDef::new(
            "appeared",
            ValueType::Bool,
            Kind::Event,
            Cardinality::Many,
        ))
        .attribute(AttrDef::new("met", ValueType::Ref, Kind::Event, Cardinality::Many).directed())
}

#[test]
fn deleting_next_tick_preserves_today_and_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut world = World::create(&path, schema()).unwrap();
    let a = world.create_entity("Person", Some("a")).unwrap();
    world
        .assert(a, "score", Value::I64(1), Some(Tick(60)))
        .unwrap();
    let old = world.latest_tx();
    delete(&mut world, 61).unwrap();
    world.checkpoint().unwrap();
    drop(world);
    let journal = dir.path().join("journal-only.kala");
    std::fs::copy(&path, &journal).unwrap();
    for source in [&path, &journal] {
        let world = World::open(source).unwrap();
        assert!(world.at_canon(old).is_visible_at(a, Tick(70)));
        assert!(
            world
                .at_canon(old)
                .entities_of_type_at("Person", Tick(70))
                .unwrap()
                .eq([a])
        );
        assert_eq!(world.entities_of_type("Person").unwrap().count(), 0);
        for pattern in ["(p:Person)", "(p {kala_handle:'a'})"] {
            assert_eq!(count(&world, pattern, 60), 1);
            assert_eq!(count(&world, pattern, 61), 0);
            assert_eq!(count(&world, pattern, 70), 0);
        }
        assert_eq!(
            query_count(
                &world,
                "MATCH (n {kala_handle:'a'}) AT TICK 60 MATCH (n) AT TICK 61 RETURN count(*)"
            ),
            0
        );
    }
}

#[test]
fn backdated_deletion_conflicts_with_a_later_event_or_modification() {
    for attr in ["score", "appeared", "met"] {
        let mut world = World::in_memory(schema()).unwrap();
        let a = world.create_entity("Person", Some("a")).unwrap();
        let b = world.create_entity("Person", Some("b")).unwrap();
        let (source, value) = match attr {
            "score" => (a, Value::I64(2)),
            "appeared" => (a, Value::Bool(true)),
            _ => (b, Value::Ref(a)),
        };
        world.assert(source, attr, value, Some(Tick(70))).unwrap();
        let before = world.latest_tx();
        let error = delete(&mut world, 55).expect_err(attr).to_string();
        assert!(error.contains("70") && error.contains("55"), "{error}");
        assert_eq!(world.latest_tx(), before);
        assert_eq!(count(&world, "(p {kala_handle:'a'})", 71), 1);
    }
}

#[test]
fn corrected_away_future_does_not_block_a_retcon_and_unrelated_nodes_remain_visible() {
    let mut world = World::in_memory(schema()).unwrap();
    let a = world.create_entity("Person", Some("a")).unwrap();
    let b = world.create_entity("Person", Some("b")).unwrap();
    world
        .assert(b, "met", Value::Ref(a), Some(Tick(40)))
        .unwrap();
    let future = world
        .assert(a, "score", Value::I64(9), Some(Tick(70)))
        .unwrap()
        .entries[0];
    world
        .correct(future, kala_core::Correction::Delete)
        .unwrap();
    world
        .assert(b, "score", Value::I64(10), Some(Tick(80)))
        .unwrap();
    let old = world.latest_tx();
    delete(&mut world, 55).unwrap();
    assert!(world.at_canon(old).is_visible_at(a, Tick(80)));
    assert_eq!(count(&world, "(p:Person)", 54), 2);
    assert_eq!(count(&world, "(p:Person)", 55), 1);
    assert!(
        world
            .neighbors(b, "met", kala_core::Direction::Out, Tick(55))
            .unwrap()
            .is_empty()
    );
    assert!(
        world
            .non_neighbors(b, "met", kala_core::Direction::Out, Tick(55), "Person")
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        world
            .neighbors(b, "met", kala_core::Direction::Out, Tick(54))
            .unwrap()
            .len(),
        1
    );
    {
        let tx = world.begin();
        let meter = kala_core::WorkMeter::new();
        assert_eq!(
            tx.values_at(b, "met", Tick(54), 10, 1024, &meter)
                .unwrap()
                .values,
            [Value::Ref(a)]
        );
        assert!(
            tx.values_at(b, "met", Tick(55), 10, 1024, &meter)
                .unwrap()
                .values
                .is_empty()
        );
    }
    let during = world.holds_during(b, "met", &Value::Ref(a)).unwrap();
    assert!(during.contains(Tick(54)));
    assert!(!during.contains(Tick(55)));
    let before = world.latest_tx();
    assert!(matches!(
        world.assert(b, "met", Value::Ref(a), Some(Tick(56))),
        Err(kala_core::Error::RetirementConflict { .. })
    ));
    assert_eq!(world.latest_tx(), before);
}

#[test]
fn a_later_staged_event_conflicts_and_aborts_the_whole_transaction() {
    let mut world = World::in_memory(schema()).unwrap();
    let a = world.create_entity("Person", Some("a")).unwrap();
    let before = world.latest_tx();
    let mut tx = world.begin();
    tx.assert(a, "appeared", Value::Bool(true), Some(Tick(70)))
        .unwrap();
    assert!(matches!(
        tx.retire_node(a, Tick(55)),
        Err(kala_core::Error::RetirementConflict { .. })
    ));
    assert!(tx.commit().is_err());
    assert_eq!(world.latest_tx(), before);
    assert!(world.history(a, "appeared").unwrap().is_empty());
}

#[test]
fn a_later_property_on_an_incident_edge_conflicts_too() {
    let mut world = World::in_memory(schema()).unwrap();
    let a = world.create_entity("Person", Some("a")).unwrap();
    let b = world.create_entity("Person", Some("b")).unwrap();
    world
        .assert(b, "met", Value::Ref(a), Some(Tick(20)))
        .unwrap();
    let edge = world.edge_id(b, "met", a).unwrap().into();
    world
        .assert(edge, "score", Value::I64(8), Some(Tick(70)))
        .unwrap();
    assert!(
        delete(&mut world, 55)
            .unwrap_err()
            .to_string()
            .contains("70")
    );
    delete(&mut world, 71).unwrap();
    assert!(world.as_of(edge, "score", Tick(71)).unwrap().is_empty());
    assert_eq!(
        world.as_of(edge, "score", Tick(70)).unwrap(),
        [Value::I64(8)]
    );
}

#[test]
fn a_concurrent_future_event_invalidates_a_staged_retirement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut world = World::create(&path, schema()).unwrap();
    let a = world.create_entity("Person", Some("a")).unwrap();
    let mut other = World::open(&path).unwrap();
    let mut tx = world.begin();
    tx.retire_node(a, Tick(55)).unwrap();
    other
        .assert(a, "appeared", Value::Bool(true), Some(Tick(70)))
        .unwrap();
    assert!(tx.commit().is_err());
    let visible = World::open(&path).unwrap();
    assert_eq!(visible.latest_tx(), other.latest_tx());
    assert!(
        visible
            .at_canon(visible.latest_tx())
            .is_visible_at(a, Tick(70))
    );
}

/// Partners of `hub` through `knows` at the latest canon, with the index
/// keys the lookup examined.
fn metered_partners(world: &World, hub: EntityId, dir: Direction, tick: i64) -> (usize, u64) {
    let meter = WorkMeter::new();
    let partners = world
        .at_canon(world.latest_tx())
        .metered(&meter)
        .neighbors(hub, "knows", dir, Tick(tick))
        .unwrap();
    (partners.len(), meter.keys())
}

#[test]
fn an_unrelated_retirement_adds_no_index_work_to_live_neighbor_reads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let schema = schema().attribute(
        AttrDef::new("knows", ValueType::Ref, Kind::State, Cardinality::Many).directed(),
    );
    let mut world = World::create(&path, schema).unwrap();
    let hub = world.create_entity("Person", Some("hub")).unwrap();
    world.create_entity("Person", Some("a")).unwrap();
    let mut partners = Vec::new();
    for i in 0..8 {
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
    let before = [Direction::Out, Direction::In].map(|d| metered_partners(&world, hub, d, 20));
    assert!(before.iter().all(|&(found, keys)| found == 8 && keys > 0));

    delete(&mut world, 15).unwrap();
    let after = [Direction::Out, Direction::In].map(|d| metered_partners(&world, hub, d, 20));
    assert_eq!(after, before);
    assert_eq!(count(&world, "(p:Person)", 20), 9);

    // A retired partner is still filtered by story tick and by canon.
    let old = world.latest_tx();
    delete_handle(&mut world, "p0", 30).unwrap();
    world.checkpoint().unwrap();
    drop(world);
    let world = World::open(&path).unwrap();
    for dir in [Direction::Out, Direction::In] {
        assert_eq!(metered_partners(&world, hub, dir, 40).0, 7);
        assert_eq!(metered_partners(&world, hub, dir, 20).0, 8);
        let canon = world.at_canon(old);
        assert_eq!(
            canon.neighbors(hub, "knows", dir, Tick(40)).unwrap().len(),
            8
        );
    }
    assert!(
        !world
            .at_canon(world.latest_tx())
            .is_visible_at(partners[0], Tick(40))
    );
    assert!(world.at_canon(old).is_visible_at(partners[0], Tick(40)));
    assert_eq!(count(&world, "(p:Person)", 40), 8);
    assert_eq!(count(&world, "(p:Person)", 20), 9);
}

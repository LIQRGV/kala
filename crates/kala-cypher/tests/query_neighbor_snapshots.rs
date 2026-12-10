//! Both front ends enumerate the same historical occupants on a shared handle.
use kala_core::{AttrDef, Cardinality, Correction, Kind, Schema, Tick, Value, ValueType, World};
use kala_query::{Limits, Params, Plan, run};

#[test]
fn cypher_and_datalog_share_only_a_matching_canon_and_invalidate_on_write() {
    let schema = Schema::new().node_type("N").attribute(
        AttrDef::new("visits", ValueType::Ref, Kind::State, Cardinality::Many).directed(),
    );
    let mut world = World::in_memory(schema).unwrap();
    let hub = world.create_entity("N", Some("hub")).unwrap();
    let mut tx = world.begin();
    for i in 0..128 {
        let p = tx.create_entity("N", None).unwrap();
        tx.assert(p, "visits", Value::Ref(hub), Some(Tick(10 * i)))
            .unwrap();
        tx.retract(p, "visits", Value::Ref(hub), Some(Tick(10 * i + 8)))
            .unwrap();
    }
    let visits = tx.commit_quiet().unwrap();
    let canon = world.latest_tx();
    world.create_entity("N", None).unwrap();
    let mut cypher = format!(
        "MATCH (h {{kala_handle:'hub'}}) AT TICK 0 CANON {}",
        canon.0
    );
    let mut datalog = format!("[:find ?p5 :canon {} :where", canon.0);
    for i in 0..6 {
        let tick = 10 * i + 2;
        cypher.push_str(&format!(" MATCH (p{i})-[:visits]->(h) AT TICK {tick}"));
        datalog.push_str(&format!(" (at {tick} [?p{i} :visits :hub])"));
    }
    cypher.push_str(" RETURN p5");
    datalog.push(']');
    let first = kala_cypher::prepare(&world, &cypher).unwrap().plan;
    let old = kala_datalog::prepare(&world, &datalog).unwrap().plan;
    let latest = kala_datalog::prepare(
        &world,
        &datalog.replace(&format!(" :canon {}", canon.0), ""),
    )
    .unwrap()
    .plan;
    let bounded = |w: &World, p: &Plan| {
        run(
            w,
            p,
            &Params::new(),
            &Limits {
                max_steps: 200,
                ..Limits::default()
            },
        )
    };
    assert!(bounded(&world, &old).is_err());
    let expected = run(&world, &first, &Params::new(), &Limits::default())
        .unwrap()
        .rows;
    assert_eq!(expected.len(), 1);
    assert_eq!(bounded(&world, &old).unwrap().rows, expected);
    assert!(bounded(&world, &latest).is_err());
    world
        .correct(
            visits.entries[1],
            Correction::Replace {
                tick: Some(Tick(1)),
                op: None,
                value: None,
                precision: None,
            },
        )
        .unwrap();
    assert!(bounded(&world, &old).is_err());
    assert_eq!(
        run(&world, &old, &Params::new(), &Limits::default())
            .unwrap()
            .rows,
        expected
    );
    assert!(
        run(&world, &latest, &Params::new(), &Limits::default())
            .unwrap()
            .rows
            .is_empty()
    );
}

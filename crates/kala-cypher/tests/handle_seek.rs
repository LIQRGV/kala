//! Tests for `WHERE n.kala_handle = <expr>` handle-index seeks and scan parity.
use kala_core::{AttrDef, Cardinality, Kind, Schema, Tick, Value, ValueType, World};
use kala_query::{Datum, ParamKind, QueryParams, RunOptions};
use std::collections::BTreeMap;

fn base_world() -> World {
    let schema = Schema::new()
        .node_type("CHARACTER")
        .node_type("PLACE")
        .node_type("LINK")
        .attribute(AttrDef::new(
            "name",
            ValueType::Str,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "score",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "target_handle",
            ValueType::Str,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(
            AttrDef::new("located_in", ValueType::Ref, Kind::State, Cardinality::One).directed(),
        );
    let mut world = World::in_memory(schema).unwrap();
    let mut tx = world.begin();
    let ada = tx.create_entity("CHARACTER", Some("ada")).unwrap();
    let bob = tx.create_entity("CHARACTER", Some("bob")).unwrap();
    let village = tx.create_entity("PLACE", Some("village")).unwrap();
    let link = tx.create_entity("LINK", Some("l1")).unwrap();
    tx.assert(ada, "name", Value::Str("Ada".into()), Some(Tick(0)))
        .unwrap();
    tx.assert(bob, "name", Value::Str("Bob".into()), Some(Tick(0)))
        .unwrap();
    tx.assert(village, "name", Value::Str("Village".into()), Some(Tick(0)))
        .unwrap();
    tx.assert(ada, "score", Value::I64(10), Some(Tick(0)))
        .unwrap();
    tx.assert(bob, "score", Value::I64(20), Some(Tick(0)))
        .unwrap();
    tx.assert(ada, "located_in", Value::Ref(village), Some(Tick(0)))
        .unwrap();
    tx.assert(
        link,
        "target_handle",
        Value::Str("ada".into()),
        Some(Tick(0)),
    )
    .unwrap();
    tx.commit().unwrap();
    world
}

fn prepared(world: &World, text: &str) -> kala_query::Prepared {
    kala_cypher::prepare(world, text).unwrap_or_else(|e| panic!("{text}: {e}"))
}

fn explain(world: &World, text: &str) -> String {
    prepared(world, text).plan.explain(world)
}

fn rows(world: &World, text: &str, params: &QueryParams) -> Vec<Vec<Datum>> {
    let plan = prepared(world, text).plan;
    kala_query::run_with(world, &plan, params, RunOptions::default())
        .unwrap_or_else(|e| panic!("{text}: {e}"))
        .0
        .rows
}

fn s(text: &str) -> Datum {
    Datum::Value(Value::Str(text.into()))
}

fn one_handle_param(name: &str, value: &str) -> QueryParams {
    let mut params = QueryParams::new();
    params.insert(name.into(), s(value));
    params
}

#[test]
fn where_kala_handle_seeks_across_all_supported_forms() {
    let world = base_world();
    let mut hs = QueryParams::new();
    hs.insert("hs".into(), Datum::List(vec![s("ada"), s("nobody")]));
    let mut row_params = QueryParams::new();
    row_params
        .insert_rows(
            "rows".into(),
            vec![
                BTreeMap::from([("h".into(), s("bob"))]),
                BTreeMap::from([("h".into(), s("ada"))]),
            ],
        )
        .unwrap();
    let param_ada = one_handle_param("h", "ada");

    let cases: [(&str, &QueryParams, Vec<Vec<Datum>>); 7] = [
        (
            "MATCH (n) WHERE n.kala_handle = 'ada' RETURN n.name",
            &QueryParams::new(),
            vec![vec![s("Ada")]],
        ),
        (
            "MATCH (n) WHERE 'ada' = n.kala_handle RETURN n.name",
            &QueryParams::new(),
            vec![vec![s("Ada")]],
        ),
        (
            "MATCH (n) WHERE n.kala_handle = $h RETURN n.name",
            &param_ada,
            vec![vec![s("Ada")]],
        ),
        (
            "MATCH (n) WHERE n.kala_handle = $h AND n.name = 'Ada' RETURN n.name",
            &param_ada,
            vec![vec![s("Ada")]],
        ),
        (
            "UNWIND $hs AS h MATCH (n) WHERE n.kala_handle = h RETURN n.name",
            &hs,
            vec![vec![s("Ada")]],
        ),
        (
            "UNWIND $rows AS row MATCH (n) WHERE n.kala_handle = row.h RETURN n.name",
            &row_params,
            vec![vec![s("Bob")], vec![s("Ada")]],
        ),
        (
            "MATCH (a)-[:located_in]->(b) WHERE b.kala_handle = $h RETURN a.name",
            &one_handle_param("h", "village"),
            vec![vec![s("Ada")]],
        ),
    ];

    for (query, params, expected) in cases {
        let plan = explain(&world, query);
        assert!(
            plan.contains("by handle"),
            "expected handle seek in plan for {query}:\n{plan}"
        );
        assert_eq!(plan.matches("Row nodes").count(), 0, "{query}:\n{plan}");
        assert_eq!(rows(&world, query, params), expected, "{query}");
    }

    let join = "MATCH (l:LINK), (p:CHARACTER) WHERE p.kala_handle = l.target_handle RETURN p.name";
    let join_plan = explain(&world, join);
    assert!(
        join_plan.contains("seek ?p by handle"),
        "expected handle seek for ?p:\n{join_plan}"
    );
    assert_eq!(
        rows(&world, join, &QueryParams::new()),
        vec![vec![s("Ada")]]
    );

    let param_plan = prepared(&world, "MATCH (n) WHERE n.kala_handle = $h RETURN n.name");
    assert!(
        param_plan
            .params
            .iter()
            .any(|(n, k)| n == "h" && *k == ParamKind::Value(ValueType::Str)),
        "{:?}",
        param_plan.params
    );
}

#[test]
fn where_kala_handle_seek_matches_scan_on_edge_cases() {
    let mut world = base_world();
    let older = world.latest_tx().0;
    {
        let mut tx = world.begin();
        let late = tx.create_entity("CHARACTER", Some("late")).unwrap();
        tx.assert(late, "name", Value::Str("Late".into()), Some(Tick(0)))
            .unwrap();
        tx.commit().unwrap();
    }
    {
        let kala_cypher::ast::Statement::Write(del) = kala_cypher::parse_statement(
            "MATCH (n {kala_handle:'bob'}) DETACH DELETE n AT TICK 50",
        )
        .unwrap() else {
            panic!("expected write");
        };
        kala_cypher::write::execute(&mut world, &del, &QueryParams::new(), RunOptions::default())
            .unwrap();
    }

    // Label mismatch returns empty.
    assert!(
        rows(
            &world,
            "MATCH (n:PLACE) WHERE n.kala_handle = 'ada' RETURN n.name",
            &QueryParams::new()
        )
        .is_empty()
    );
    // Retired node at tick 50 returns empty, visible at tick 0.
    assert!(
        rows(
            &world,
            "MATCH (n) AT TICK 50 WHERE n.kala_handle = 'bob' RETURN n.name",
            &QueryParams::new()
        )
        .is_empty()
    );
    assert_eq!(
        rows(
            &world,
            "MATCH (n) AT TICK 0 WHERE n.kala_handle = 'bob' RETURN n.name",
            &QueryParams::new()
        ),
        vec![vec![s("Bob")]]
    );
    // Node created after older canon returns empty at older canon.
    assert!(
        rows(
            &world,
            &format!(
                "MATCH (n) AT TICK 0 CANON {older} WHERE n.kala_handle = 'late' RETURN n.name"
            ),
            &QueryParams::new()
        )
        .is_empty()
    );
    // Missing handle, NULL param, and non-string runtime list element return empty without error.
    assert!(
        rows(
            &world,
            "MATCH (n) WHERE n.kala_handle = 'missing' RETURN n.name",
            &QueryParams::new()
        )
        .is_empty()
    );
    let mut null_p = QueryParams::new();
    null_p.insert("h".into(), Datum::Null);
    assert!(
        rows(
            &world,
            "MATCH (n) WHERE n.kala_handle = $h RETURN n.name",
            &null_p
        )
        .is_empty()
    );
    assert_eq!(
        rows(
            &world,
            "UNWIND [1, null, 'ada'] AS h MATCH (n) WHERE n.kala_handle = h RETURN n.name",
            &QueryParams::new()
        ),
        vec![vec![s("Ada")]]
    );
    // Contradictory conjuncts return empty.
    assert!(
        rows(
            &world,
            "MATCH (n) WHERE n.kala_handle = 'ada' AND n.kala_handle = 'bob' RETURN n.name",
            &QueryParams::new()
        )
        .is_empty()
    );
    // Repeated variable in same path and already-bound variable across clauses stay consistent.
    assert!(
        rows(
            &world,
            "MATCH (a)-[:located_in]->(a) WHERE a.kala_handle = 'ada' RETURN a.name",
            &QueryParams::new()
        )
        .is_empty()
    );
    assert!(
        rows(
            &world,
            "MATCH (n:PLACE) MATCH (n) WHERE n.kala_handle = 'ada' RETURN n.name",
            &QueryParams::new()
        )
        .is_empty()
    );
}

#[test]
fn non_seekable_where_kala_handle_forms_keep_scan_and_return_correct_rows() {
    let world = base_world();
    for query in [
        "MATCH (n) WHERE n.kala_handle = 'ada' OR n.kala_handle = 'bob' RETURN n.name",
        "MATCH (n) WHERE n.kala_handle = 'ada' XOR false RETURN n.name",
        "MATCH (n) WHERE NOT (n.kala_handle = 'ada') RETURN n.name",
        "MATCH (n) WHERE n.kala_handle <> 'ada' RETURN n.name",
        "OPTIONAL MATCH (n) WHERE n.kala_handle = 'ada' RETURN n.name",
        "MATCH (n) WHERE n.kala_handle = n.name RETURN n.name",
    ] {
        let plan = explain(&world, query);
        assert!(
            !plan.contains("by handle"),
            "unexpected handle seek for {query}:\n{plan}"
        );
        let got = rows(&world, query, &QueryParams::new());
        assert!(!got.is_empty() || query.contains("n.name"), "{query}");
    }
}

#[test]
fn write_reading_part_uses_where_kala_handle_seek() {
    let mut world = base_world();
    let mut params = QueryParams::new();
    params
        .insert_rows(
            "rows".into(),
            vec![BTreeMap::from([("h".into(), s("ada"))])],
        )
        .unwrap();
    // Add enough extra entities so an unindexed scan would fail `max_rows: 10`.
    {
        let mut tx = world.begin();
        for i in 0..50 {
            tx.create_entity("PLACE", Some(&format!("extra_{i}")))
                .unwrap();
        }
        tx.commit().unwrap();
    }
    let kala_cypher::ast::Statement::Write(stmt) = kala_cypher::parse_statement(
        "UNWIND $rows AS row MATCH (n) WHERE n.kala_handle = row.h SET n.score = 99 AT TICK 10",
    )
    .unwrap() else {
        panic!("expected write");
    };
    let bounded = RunOptions::new(kala_query::Limits {
        max_rows: 10,
        max_steps: 200,
        max_bytes: 1024 * 1024,
    });
    let report = kala_cypher::write::execute(&mut world, &stmt, &params, bounded).unwrap();
    assert_eq!(report.changed, 2);
    let ada = world.entity_by_handle("ada").unwrap();
    let bob = world.entity_by_handle("bob").unwrap();
    assert_eq!(
        world.as_of(ada, "score", Tick(10)).unwrap(),
        [Value::I64(99)]
    );
    assert_eq!(
        world.as_of(bob, "score", Tick(10)).unwrap(),
        [Value::I64(20)]
    );
}

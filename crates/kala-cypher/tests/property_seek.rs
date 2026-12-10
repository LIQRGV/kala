//! Indexed anchors and correlated equality seeks through the ordinary Cypher planner.
use kala_core::{Value, World};
use kala_fixture::load_fixture;
use kala_query::{Datum, Limits, Params, QueryError, run};

fn ring() -> World {
    let handles: Vec<_> = (0..64).map(|i| format!("p{i}")).collect();
    let mut yaml = format!(
        "schema:\n  node_types: [Person]\n  attributes:\n    - {{name: id, type: i64}}\n    - {{name: next, type: ref}}\nentities:\n  Person: [{}]\ntransactions:\n  - tick: 0\n    ops:\n",
        handles.join(", ")
    );
    for i in 0..64 {
        yaml.push_str(&format!(
            "      - assert: [p{i}, id, {i}]\n      - assert: [p{i}, next, p{}]\n",
            (i + 1) % 64
        ));
    }
    load_fixture(&yaml).unwrap()
}

fn rows(w: &World, q: &str, max_rows: usize) -> Result<Vec<Vec<Datum>>, QueryError> {
    let p = kala_cypher::prepare(w, q).unwrap();
    let params = Params::from([("id".into(), Value::I64(7))]);
    let params = if p.plan.params.is_empty() {
        Params::new()
    } else {
        params
    };
    Ok(run(
        w,
        &p.plan,
        &params,
        &Limits {
            max_rows,
            ..Limits::default()
        },
    )?
    .rows)
}

#[test]
fn seek_limits_the_frontier_before_a_two_hop_trail() {
    let w = ring();
    let q = "MATCH (p:Person {id:$id})-[:next*1..2]->(f) RETURN f.id ORDER BY f.id";
    let plan = kala_cypher::prepare(&w, q).unwrap().plan.explain(&w);
    assert!(
        plan.find("Row trail").unwrap() < plan.find("seek ?p.id via value index = $id").unwrap(),
        "{plan}"
    );
    let expected = vec![
        vec![Datum::from(Value::I64(8))],
        vec![Datum::from(Value::I64(9))],
    ];
    assert_eq!(rows(&w, q, 4).unwrap(), expected);
    assert_eq!(rows(&w,"MATCH (p:Person)-[:next*1..2]->(f) WHERE $id = p.id AND p.id IS NOT NULL RETURN f.id ORDER BY f.id",4).unwrap(),expected);
    assert!(matches!(
        rows(
            &w,
            "MATCH (p:Person)-[:next*1..2]->(f) WHERE NOT(p.id <> $id) RETURN f.id",
            4
        ),
        Err(QueryError::RowLimit { .. })
    ));
}

#[test]
fn equality_join_seeks_per_outer_row_in_both_spellings() {
    let w = ring();
    for pattern in [
        "MATCH (a:Person), (b:Person) WHERE a.id = b.id",
        "MATCH (a:Person) MATCH (b:Person) WHERE b.id = a.id",
        "MATCH (a:Person) MATCH (b:Person {id:a.id})",
    ] {
        let q = format!("{pattern} RETURN count(*)");
        let plan = kala_cypher::prepare(&w, &q).unwrap().plan.explain(&w);
        assert!(
            plan.contains("seek ?b.id via value index = ?a.id"),
            "{plan}"
        );
        assert_eq!(
            rows(&w, &q, 65).unwrap(),
            vec![vec![Datum::from(Value::I64(64))]]
        );
    }
    assert!(matches!(
        rows(
            &w,
            "MATCH (a:Person), (b:Person) WHERE NOT (b.id <> a.id) RETURN count(*)",
            65
        ),
        Err(QueryError::RowLimit { .. })
    ));
}

const HISTORY: &str = "
schema:
  node_types: [Person, Place]
  attributes:
    - {name: id, type: i64}
    - {name: plain, type: i64, indexed: false}
entities:
  Person: [a,b,c]
  Place: [city]
transactions:
  - tick: 0
    ops:
      - assert: [a, id, 7]
      - assert: [a, plain, 7]
      - assert: [b, id, 7]
        label: old
      - assert: [b, plain, 7]
      - assert: [city, id, 7]
  - tick: 5
    ops:
      - assert: [a, id, 8]
      - assert: [c, id, 7]
  - ops:
      - correct: old
        replace: {value: 9}
";

#[test]
fn historical_joins_use_binding_ticks_and_preserve_lists_nulls_and_bags() {
    let w = load_fixture(HISTORY).unwrap();
    let handles = |ss: &[&str]| {
        ss.iter()
            .map(|s| vec![Datum::from(Value::Str((*s).into()))])
            .collect::<Vec<_>>()
    };
    let cases = [
        (
            "MATCH (p:Person {id:7}) AT TICK 0 CANON 2 RETURN p.kala_handle ORDER BY p.kala_handle",
            vec!["a", "b"],
        ),
        (
            "MATCH (p:Person {id:7}) AT TICK 5 RETURN p.kala_handle",
            vec!["c"],
        ),
        (
            "MATCH (p:Person {id:7.0}) AT TICK 0 RETURN p.kala_handle",
            vec!["a"],
        ),
        (
            "UNWIND [7,7,NULL,77] AS k MATCH (p:Person {id:k}) AT TICK 0 RETURN p.kala_handle",
            vec!["a", "a"],
        ),
        (
            "MATCH (a {kala_handle:'a'}) AT TICK 0 MATCH (p:Person) AT TICK 5 WHERE p.id = a.id RETURN p.kala_handle",
            vec!["c"],
        ),
        (
            "MATCH (a {kala_handle:'a'}) AT TICK 5 MATCH (p:Person {id:a.id}) AT TICK 5 RETURN p.kala_handle",
            vec!["a"],
        ),
    ];
    for (q, expected) in cases {
        assert_eq!(rows(&w, q, 100).unwrap(), handles(&expected), "{q}");
    }
    for q in [
        "OPTIONAL MATCH (p:Person {id:55}) RETURN p",
        "MATCH (p:Person {plain:7}) RETURN p",
        "MATCH (p:Person) WHERE p.id=7 OR p.id=9 RETURN p",
    ] {
        assert!(
            !kala_cypher::prepare(&w, q)
                .unwrap()
                .plan
                .explain(&w)
                .contains("via value index"),
            "{q}"
        );
    }
}

#[test]
fn where_seek_does_not_hide_an_invalid_boolean_conjunct() {
    let world = ring();
    let q = "MATCH (n:Person) WHERE n.id=999 AND 42 RETURN n";
    assert!(matches!(
        rows(&world, q, 100),
        Err(QueryError::TypeMismatch(_))
    ));
}

#[test]
fn bound_start_checks_labels_and_properties_before_expansion() {
    let world = ring();
    for start in [
        "Missing {kala_handle:'p7'}",
        "Person {kala_handle:'p7', id:22}",
    ] {
        let q = format!("MATCH (p:{start})-[:next*1..2]->(f) RETURN f.id");
        assert!(rows(&world, &q, 1).unwrap().is_empty());
    }
}

#[test]
fn a_property_on_an_edge_only_seeds_patterns_that_can_bind_edges() {
    let w = load_fixture(
        "
schema:
  node_types: [Person]
  attributes:
    - {name: link, type: ref}
    - {name: points, type: ref}
    - {name: id, type: i64}
entities:
  Person: [a,b]
transactions:
  - ops:
      - assert: [a,link,b]
  - ops:
      - assert: [[a,link,b],id,7]
      - assert: [b,points,[a,link,b]]
",
    )
    .unwrap();
    assert!(
        rows(&w, "MATCH (n {id:7}) RETURN n.id", 100)
            .unwrap()
            .is_empty()
    );
    let q = "MATCH (n {id:7})<-[:points]-(p) RETURN p.kala_handle";
    let scan = "MATCH (n)<-[:points]-(p) WHERE NOT (n.id <> 7) RETURN p.kala_handle";
    let expected = vec![vec![Datum::from(Value::Str("b".into()))]];
    assert_eq!(rows(&w, q, 100).unwrap(), expected);
    assert_eq!(rows(&w, scan, 100).unwrap(), expected);
    assert!(
        rows(&w, "MATCH (n) WHERE n.id <= 7 RETURN n", 100)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        rows(
            &w,
            "MATCH (n)<-[:points]-(p) WHERE n.id <= 7 RETURN p.kala_handle",
            100
        )
        .unwrap(),
        expected
    );
}

#[test]
fn declared_type_scan_skips_unrelated_nodes_under_budget() {
    let mut w = World::in_memory(
        kala_core::Schema::new()
            .node_type("Person")
            .node_type("Place"),
    )
    .unwrap();
    w.create_entity("Person", None).unwrap();
    for _ in 0..512 {
        w.create_entity("Place", None).unwrap();
    }
    let q = kala_cypher::prepare(&w, "MATCH (p:Person) RETURN p").unwrap();
    assert_eq!(
        run(
            &w,
            &q.plan,
            &Params::new(),
            &Limits {
                max_steps: 100,
                ..Default::default()
            }
        )
        .unwrap()
        .rows
        .len(),
        1
    );
}

#[test]
fn range_seek_matches_scan_at_historical_ticks_and_canons() {
    let mut w = load_fixture(HISTORY).unwrap();
    for _ in 0..24 {
        w.create_entity("Person", None).unwrap();
    }
    for pred in [
        "p.id < 8",
        "8 > p.id",
        "p.id <= $id",
        "p.id >= 7",
        "7 < p.id",
        "p.id < 7.5",
        "p.id <= 's'",
        "p.id >= 0 AND p.id <= 7",
    ] {
        for at in [" AT TICK 0 CANON 2", " AT TICK 5", " AT TICK 0"] {
            let q = format!("MATCH (p:Person){at} WHERE {pred} RETURN p");
            // An equivalent double negation keeps the ordinary scan.
            let scan = format!("MATCH (p:Person){at} WHERE NOT (NOT ({pred})) RETURN p");
            assert_eq!(
                rows(&w, &q, 100).unwrap(),
                rows(&w, &scan, 100).unwrap(),
                "{q}"
            );
        }
    }
    let fast = kala_cypher::prepare(
        &w,
        "MATCH (p) AT TICK 5 CANON 2 WHERE p.id <= $bound RETURN p",
    )
    .unwrap();
    let ordinary = kala_cypher::prepare(
        &w,
        "MATCH (p) AT TICK 5 CANON 2 WHERE NOT (NOT (p.id <= $bound)) RETURN p",
    )
    .unwrap();
    assert!(fast.plan.explain(&w).contains("via value index <="));
    for bound in [
        Datum::Null,
        Datum::from(Value::I64(7)),
        Datum::from(Value::F64(7.5)),
        Datum::List(vec![Datum::from(Value::I64(8))]),
    ] {
        let mut params = kala_query::QueryParams::new();
        params.insert("bound".into(), bound);
        assert_eq!(
            run(&w, &fast.plan, &params, &Limits::default())
                .unwrap()
                .rows,
            run(&w, &ordinary.plan, &params, &Limits::default())
                .unwrap()
                .rows
        );
    }
    let optimized = kala_cypher::prepare(&w, "MATCH (p:Person) WHERE p.id <= 7 RETURN p").unwrap();
    assert!(optimized.plan.explain(&w).contains("via value index <= "));
}

#[test]
fn empty_range_tracks_concurrent_attribute_insert() {
    use kala_core::{AttrDef, Cardinality, Kind, Schema, Tick, ValueType};
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("range.kala");
    let mut w = World::create(
        &path,
        Schema::new().node_type("P").attribute(AttrDef::new(
            "score",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        )),
    )
    .unwrap();
    let id = w.create_entity("P", None).unwrap();
    let q = kala_cypher::prepare(&w, "MATCH (p:P) WHERE p.score < 7 RETURN p").unwrap();
    assert!(q.plan.explain(&w).contains("via value index <"));
    assert!(
        run(&w, &q.plan, &Params::new(), &Limits::default())
            .unwrap()
            .rows
            .is_empty()
    );
    let reads = kala_query::reads::Reads::plan(&q.plan, &w);
    let mut other = World::open(&path).unwrap();
    let mut tx = w.begin();
    reads.note(&tx);
    tx.create_entity("P", None).unwrap();
    other
        .assert(id, "score", Value::I64(5), Some(Tick(0)))
        .unwrap();
    assert!(matches!(tx.commit(), Err(kala_core::Error::Conflict(_))));
}

#[test]
fn historical_type_label_falls_back_to_stored_label() {
    use kala_core::{AttrDef, Cardinality, Kind, Schema, Tick, ValueType};
    let mut w = World::in_memory(Schema::new().node_type("Thing").attribute(AttrDef::new(
        "label",
        ValueType::Str,
        Kind::State,
        Cardinality::Many,
    )))
    .unwrap();
    let id = w.create_entity("Thing", None).unwrap();
    w.assert(id, "label", Value::Str("Person".into()), Some(Tick(1)))
        .unwrap();
    let before = w.latest_tx().0;
    let mut tx = w.begin();
    tx.declare_node_type("Person").unwrap();
    tx.commit().unwrap();
    assert_eq!(
        rows(
            &w,
            &format!("MATCH (p:Thing:Person) AT TICK 1 CANON {before} RETURN p"),
            10
        )
        .unwrap()
        .len(),
        1
    );
    assert_eq!(
        rows(
            &w,
            &format!("MATCH (p:Person) AT TICK 1 CANON {before} RETURN p"),
            10
        )
        .unwrap()
        .len(),
        1
    );
    assert!(
        rows(&w, "MATCH (p:Person) RETURN p", 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn dense_attribute_uses_value_seek_only_for_a_narrow_literal_range() {
    let w = ring();
    for (predicate, seek) in [("p.id <= 2", true), ("p.id <= 63", false)] {
        let q = format!("MATCH (p:Person) WHERE {predicate} RETURN p");
        assert_eq!(
            kala_cypher::prepare(&w, &q)
                .unwrap()
                .plan
                .explain(&w)
                .contains("via value index <="),
            seek
        );
    }
}

#[test]
fn datalog_narrow_and_broad_ranges_return_the_cypher_rows() {
    let w = ring();
    let steps = |q: &str| {
        let plan = kala_datalog::prepare(&w, q).unwrap().plan;
        let (rows, usage) =
            kala_query::run_with(&w, &plan, &Params::new(), Default::default()).unwrap();
        (rows.rows, usage.steps)
    };
    let mut cost = Vec::new();
    for bound in [2, 63] {
        let cypher = format!("MATCH (p:Person) WHERE p.id <= {bound} RETURN p");
        let datalog = format!("[:find ?p :where [?p :id ?v] [(<= ?v {bound})]]");
        let (found, used) = steps(&datalog);
        assert_eq!(found, rows(&w, &cypher, 100).unwrap(), "{datalog}");
        assert_eq!(found.len(), bound + 1);
        cost.push(used);
    }
    // The narrow range reads three values; the broad one scans all 64.
    assert!(cost[0] * 4 < cost[1], "{cost:?}");
}

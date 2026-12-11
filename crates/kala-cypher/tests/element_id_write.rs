//! Tests for `elementId()` in Cypher write `RETURN`, `SET`, `CREATE`, and `MERGE`.
use kala_core::{
    AttrDef, Cardinality, Concurrency, Error as CoreError, Kind, Schema, Tick, Value, ValueType,
    World, write::stage as native,
};
use kala_query::{Datum, QueryParams, RunOptions};
use tempfile::tempdir;

fn schema() -> Schema {
    Schema::new()
        .node_type("CHARACTER")
        .node_type("PLACE")
        .attribute(AttrDef::new(
            "name",
            ValueType::Str,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "src_id",
            ValueType::Str,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "self_id",
            ValueType::Str,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "ids",
            ValueType::Str,
            Kind::State,
            Cardinality::Many,
        ))
        .attribute(
            AttrDef::new("located_in", ValueType::Ref, Kind::State, Cardinality::One).directed(),
        )
}

fn base_world(path: Option<&std::path::Path>) -> World {
    let mut world = match path {
        Some(p) => World::create(p, schema()).unwrap(),
        None => World::in_memory(schema()).unwrap(),
    };
    let mut tx = world.begin();
    let ada = tx.create_entity("CHARACTER", Some("ada")).unwrap();
    tx.assert(ada, "name", Value::Str("Ada".into()), Some(Tick(0)))
        .unwrap();
    tx.commit().unwrap();
    world
}

fn parse_write(text: &str) -> kala_cypher::ast::WriteStatement {
    let kala_cypher::ast::Statement::Write(stmt) =
        kala_cypher::parse_statement(text).unwrap_or_else(|e| panic!("{text}: {e}"))
    else {
        panic!("expected write: {text}");
    };
    stmt
}

fn run_write(
    world: &mut World,
    text: &str,
    params: &QueryParams,
) -> (Vec<Vec<Datum>>, kala_core::write::WriteReport) {
    let stmt = parse_write(text);
    let mut tx = world.begin();
    let input =
        kala_cypher::write::prepare(tx.base_world(), &stmt, params, RunOptions::default()).unwrap();
    let mut staged = kala_cypher::write::stage(&mut tx, &stmt, input, params).unwrap();
    let report = native::commit(tx, staged.staged.clone()).unwrap();
    let rows = staged.committed_rows(world, &report.ids).unwrap();
    (rows, report)
}

#[test]
fn create_and_merge_return_committed_node_and_edge_element_ids() {
    let mut world = base_world(None);
    let (rows, _) = run_write(
        &mut world,
        "CREATE (a:CHARACTER {kala_handle: 'x'})-[r:located_in]->(b:PLACE {kala_handle: 'p'}) RETURN elementId(a), elementId(r), elementId(b)",
        &QueryParams::new(),
    );
    let a = world.entity_by_handle("x").unwrap();
    let p = world.entity_by_handle("p").unwrap();
    let r = world.edge_id(a, "located_in", p).unwrap();
    assert_eq!(
        rows,
        vec![vec![
            Datum::Value(Value::Str(world.format_id(a))),
            Datum::Value(Value::Str(world.format_id(r.into()))),
            Datum::Value(Value::Str(world.format_id(p))),
        ]]
    );

    // MERGE create and MERGE match both return the node's elementId.
    let (created, _) = run_write(
        &mut world,
        "MERGE (m:CHARACTER {kala_handle: 'm1'}) RETURN elementId(m)",
        &QueryParams::new(),
    );
    let (matched, _) = run_write(
        &mut world,
        "MERGE (m:CHARACTER {kala_handle: 'm1'}) RETURN elementId(m)",
        &QueryParams::new(),
    );
    let m1 = world.entity_by_handle("m1").unwrap();
    let expected = vec![vec![Datum::Value(Value::Str(world.format_id(m1)))]];
    assert_eq!(created, expected);
    assert_eq!(matched, expected);
}

#[test]
fn optional_match_null_and_create_set_property_expressions() {
    let mut world = base_world(None);
    let (opt_rows, _) = run_write(
        &mut world,
        "OPTIONAL MATCH (m {kala_handle: 'nobody'}) CREATE (n:CHARACTER {kala_handle: 'c1'}) RETURN elementId(m), elementId(n)",
        &QueryParams::new(),
    );
    let c1 = world.entity_by_handle("c1").unwrap();
    assert_eq!(
        opt_rows,
        vec![vec![
            Datum::Null,
            Datum::Value(Value::Str(world.format_id(c1)))
        ]]
    );

    let ada = world.entity_by_handle("ada").unwrap();
    let ada_id = world.format_id(ada);
    let (prop_rows, _) = run_write(
        &mut world,
        "MATCH (m {kala_handle: 'ada'}) CREATE (n:CHARACTER {kala_handle: 'c2', src_id: elementId(m)}) SET n.ids = [elementId(m), elementId(n)] AT TICK 5 RETURN n.src_id, elementId(n)",
        &QueryParams::new(),
    );
    let c2 = world.entity_by_handle("c2").unwrap();
    let c2_id = world.format_id(c2);
    assert_eq!(
        prop_rows,
        vec![vec![
            Datum::Value(Value::Str(ada_id.clone())),
            Datum::Value(Value::Str(c2_id.clone())),
        ]]
    );
    assert_eq!(
        world.as_of(c2, "src_id", Tick(5)).unwrap(),
        [Value::Str(ada_id.clone())]
    );
    let mut ids = world.as_of(c2, "ids", Tick(5)).unwrap();
    ids.sort();
    let mut expected_ids = vec![Value::Str(ada_id), Value::Str(c2_id)];
    expected_ids.sort();
    assert_eq!(ids, expected_ids);
}

#[test]
fn non_entity_element_id_in_write_fails_and_poisons_transaction() {
    for text in [
        "UNWIND [1] AS x CREATE (n:CHARACTER {kala_handle: 'bad1'}) RETURN elementId(x)",
        "UNWIND [1] AS x CREATE (n:CHARACTER {kala_handle: 'bad2'}) SET n.src_id = elementId(x)",
    ] {
        let mut world = base_world(None);
        let stmt = parse_write(text);
        let mut tx = world.begin();
        let input = kala_cypher::write::prepare(
            tx.base_world(),
            &stmt,
            &QueryParams::new(),
            RunOptions::default(),
        )
        .unwrap();
        let err = kala_cypher::write::stage(&mut tx, &stmt, input, &QueryParams::new())
            .err()
            .expect("expected type error");
        assert!(
            err.to_string()
                .contains("elementId needs a node or relationship"),
            "{text}: {err}"
        );
        assert!(matches!(tx.commit(), Err(CoreError::TransactionAborted)));
        assert!(world.entity_by_handle("bad1").is_none());
        assert!(world.entity_by_handle("bad2").is_none());
    }
}

#[test]
fn renumbering_remaps_auto_commit_return_and_conflicts_on_stored_provisional_id() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("w.kala");
    let mut w1 = base_world(Some(&path));
    let mut w2 = World::open(&path).unwrap();

    // 1. Auto-commit RETURN elementId(n): remaps to the final committed ID on renumbering.
    let stmt_ret = parse_write("CREATE (n:CHARACTER {kala_handle: 'mine'}) RETURN elementId(n)");
    let mut tx1 = w1.begin();
    tx1.set_concurrency(Concurrency::Optimistic);
    let input = kala_cypher::write::prepare(
        tx1.base_world(),
        &stmt_ret,
        &QueryParams::new(),
        RunOptions::default(),
    )
    .unwrap();
    let mut staged =
        kala_cypher::write::stage(&mut tx1, &stmt_ret, input, &QueryParams::new()).unwrap();
    assert!(!tx1.ids_exposed());
    let theirs = w2.create_entity("CHARACTER", Some("theirs")).unwrap();
    let report = native::commit(tx1, staged.staged.clone()).unwrap();
    let rows = staged.committed_rows(&w1, &report.ids).unwrap();
    let mine = w1.entity_by_handle("mine").unwrap();
    assert_ne!(mine, theirs);
    assert_eq!(
        rows,
        vec![vec![Datum::Value(Value::Str(w1.format_id(mine)))]]
    );

    // 2. Storing a provisional elementId(n) in a property sets ids_exposed and conflicts on renumbering.
    let stmt_self =
        parse_write("CREATE (n:CHARACTER {kala_handle: 'self_ref'}) SET n.self_id = elementId(n)");
    let mut tx2 = w1.begin();
    tx2.set_concurrency(Concurrency::Weak);
    let input2 = kala_cypher::write::prepare(
        tx2.base_world(),
        &stmt_self,
        &QueryParams::new(),
        RunOptions::default(),
    )
    .unwrap();
    let staged2 =
        kala_cypher::write::stage(&mut tx2, &stmt_self, input2, &QueryParams::new()).unwrap();
    assert!(tx2.ids_exposed());
    w2.create_entity("CHARACTER", Some("theirs2")).unwrap();
    let err = native::commit(tx2, staged2.staged).unwrap_err();
    assert!(
        matches!(err.cause, native::Failure::Store(CoreError::Conflict(_))),
        "{err}"
    );
    assert!(w1.entity_by_handle("self_ref").is_none());

    // 3. Storing a committed node's elementId(m) does NOT set ids_exposed and commits cleanly.
    let stmt_ref = parse_write(
        "MATCH (m {kala_handle: 'ada'}) CREATE (n:CHARACTER {kala_handle: 'ok_ref'}) SET n.src_id = elementId(m)",
    );
    let mut tx3 = w1.begin();
    tx3.set_concurrency(Concurrency::Weak);
    let input3 = kala_cypher::write::prepare(
        tx3.base_world(),
        &stmt_ref,
        &QueryParams::new(),
        RunOptions::default(),
    )
    .unwrap();
    let staged3 =
        kala_cypher::write::stage(&mut tx3, &stmt_ref, input3, &QueryParams::new()).unwrap();
    assert!(!tx3.ids_exposed());
    w2.create_entity("CHARACTER", Some("theirs3")).unwrap();
    native::commit(tx3, staged3.staged).unwrap();
    let ok_ref = w1.entity_by_handle("ok_ref").unwrap();
    let ada = w1.entity_by_handle("ada").unwrap();
    assert_eq!(
        w1.as_of(ok_ref, "src_id", Tick(0)).unwrap(),
        [Value::Str(w1.format_id(ada))]
    );
}

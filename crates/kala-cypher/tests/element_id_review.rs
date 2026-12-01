//! Reviewer-written cases for `elementId()`: odd ID text, scoping, map rows and writes.
use kala_core::{Schema, Value, World};
use kala_query::{Datum, QueryParams, RunOptions};
use std::collections::BTreeMap;

fn world() -> World {
    let mut w = World::in_memory(Schema::new().node_type("NPC").node_type("PLACE")).unwrap();
    kala_datalog::apply::execute(
        &mut w,
        &kala_datalog::parse_write(
            "[[:attribute :name :string] [:attribute :ally_of :ref] [:create :NPC :rook] [:create :NPC :wren] [:create :PLACE :varrow] \
             [:assert :rook :name \"Rook\" :at 1] [:assert :wren :name \"Wren\" :at 1] [:assert :rook :ally_of :wren :at 1]]",
        )
        .unwrap(),
        None,
    )
    .unwrap();
    w
}
fn rows(w: &World, text: &str, p: &QueryParams) -> Vec<Vec<Datum>> {
    let prepared = kala_cypher::prepare(w, text).unwrap_or_else(|e| panic!("{text}: {e}"));
    kala_query::run_with(w, &prepared.plan, p, RunOptions::default())
        .unwrap_or_else(|e| panic!("{text}: {e}"))
        .0
        .rows
}
fn s(t: &str) -> Datum {
    Datum::Value(Value::Str(t.into()))
}

#[test]
fn a_handle_that_is_also_text_of_nothing_never_resolves_and_weird_text_never_panics() {
    let w = world();
    for text in [
        "rook",
        "",
        "#",
        "NPC#",
        "NPC#-1",
        "NPC#99999999999999999999999",
        "npc#1",
        " NPC#1",
        "edge#1",
        "NPC#1 ",
        &"N".repeat(100_000),
    ] {
        let mut p = QueryParams::new();
        p.insert("id".into(), s(text));
        assert!(
            rows(&w, "MATCH (n) WHERE elementId(n) = $id RETURN n", &p).is_empty(),
            "{:.20}",
            text
        );
    }
    // NULL and non-string parameters: no rows or a type error, never a panic or a match.
    let mut p = QueryParams::new();
    p.insert("id".into(), Datum::Null);
    assert!(rows(&w, "MATCH (n) WHERE elementId(n) = $id RETURN n", &p).is_empty());
}

#[test]
fn seek_and_filter_agree_for_every_node_and_for_a_repeated_or_prebound_variable() {
    let w = world();
    for h in ["rook", "wren", "varrow"] {
        let id = w.format_id(w.entity_by_handle(h).unwrap());
        let mut p = QueryParams::new();
        p.insert("id".into(), s(&id));
        let seek = rows(
            &w,
            "MATCH (n) WHERE elementId(n) = $id RETURN elementId(n)",
            &p,
        );
        let filter = rows(
            &w,
            "MATCH (n) WHERE NOT (elementId(n) <> $id) RETURN elementId(n)",
            &p,
        );
        assert_eq!(seek, vec![vec![s(&id)]]);
        assert_eq!(seek, filter);
        // prebound: the second clause must compare, not rebind
        let pre = rows(
            &w,
            "MATCH (n:NPC) MATCH (n) WHERE elementId(n) = $id RETURN elementId(n)",
            &p,
        );
        assert_eq!(pre.len(), usize::from(h != "varrow"));
    }
    let rook = w.format_id(w.entity_by_handle("rook").unwrap());
    let wren = w.format_id(w.entity_by_handle("wren").unwrap());
    let mut p = QueryParams::new();
    p.insert("a".into(), s(&rook));
    p.insert("b".into(), s(&wren));
    // two seeks in one clause, and contradictory seeks on one variable
    assert_eq!(
        rows(
            &w,
            "MATCH (a)-[:ally_of]->(b) WHERE elementId(a) = $a AND elementId(b) = $b RETURN a.name, b.name",
            &p
        ),
        vec![vec![s("Rook"), s("Wren")]]
    );
    assert!(
        rows(
            &w,
            "MATCH (n) WHERE elementId(n) = $a AND elementId(n) = $b RETURN n",
            &p
        )
        .is_empty()
    );
    assert_eq!(
        rows(
            &w,
            "MATCH (n) WHERE elementId(n) = $a OR elementId(n) = $b RETURN n",
            &p
        )
        .len(),
        2
    );
}

#[test]
fn map_rows_and_lists_seek_per_row_and_keep_order_and_duplicates() {
    let w = world();
    let rook = w.format_id(w.entity_by_handle("rook").unwrap());
    let wren = w.format_id(w.entity_by_handle("wren").unwrap());
    let mut p = QueryParams::new();
    p.insert_rows(
        "rows".into(),
        [&wren, "nope", &rook, &wren]
            .iter()
            .map(|id| BTreeMap::from([("id".to_owned(), s(id))]))
            .collect(),
    )
    .unwrap();
    p.insert(
        "ids".into(),
        Datum::List(vec![s(&wren), Datum::Null, s(&rook)]),
    );
    assert_eq!(
        rows(
            &w,
            "UNWIND $rows AS row MATCH (n) WHERE elementId(n) = row.id RETURN n.name",
            &p
        ),
        vec![vec![s("Wren")], vec![s("Rook")], vec![s("Wren")]]
    );
    assert_eq!(
        rows(
            &w,
            "UNWIND $ids AS id MATCH (n) WHERE elementId(n) = id RETURN n.name",
            &p
        ),
        vec![vec![s("Wren")], vec![s("Rook")]]
    );
    // a whole map row is not a node
    assert!(
        kala_cypher::prepare(&w, "UNWIND $rows AS row RETURN elementId(row)").is_err()
            || kala_query::run_with(
                &w,
                &kala_cypher::prepare(&w, "UNWIND $rows AS row RETURN elementId(row)")
                    .unwrap()
                    .plan,
                &p,
                RunOptions::default()
            )
            .is_err()
    );
}

#[test]
fn a_write_through_the_seek_changes_only_that_node_and_the_string_param_stays_a_string() {
    let mut w = world();
    let wren = w.entity_by_handle("wren").unwrap();
    let mut p = QueryParams::new();
    p.insert("id".into(), s(&w.format_id(wren)));
    let kala_cypher::ast::Statement::Write(stmt) = kala_cypher::parse_statement(
        "MATCH (n) WHERE elementId(n) = $id SET n.score = 7 AT TICK 3",
    )
    .unwrap() else {
        panic!()
    };
    let report = kala_cypher::write::execute(&mut w, &stmt, &p, RunOptions::default()).unwrap();
    assert_eq!(report.changed, 1);
    assert_eq!(
        w.as_of(wren, "score", kala_core::Tick(3)).unwrap(),
        [Value::I64(7)]
    );
    let rook = w.entity_by_handle("rook").unwrap();
    assert!(
        w.as_of(rook, "score", kala_core::Tick(3))
            .unwrap()
            .is_empty()
    );
    let prepared = kala_cypher::prepare(&w, "MATCH (n) WHERE elementId(n) = $id RETURN n").unwrap();
    assert!(
        prepared.params.iter().any(
            |(n, k)| n == "id" && *k == kala_query::ParamKind::Value(kala_core::ValueType::Str)
        ),
        "{:?}",
        prepared.params
    );
}

#[test]
fn scopes_shadowing_and_optional_inputs() {
    let w = world();
    let rook = w.format_id(w.entity_by_handle("rook").unwrap());
    let wren = w.format_id(w.entity_by_handle("wren").unwrap());
    let mut p = QueryParams::new();
    p.insert("a".into(), s(&rook));
    p.insert("b".into(), s(&wren));
    // n dropped by WITH, then matched again by id
    assert_eq!(
        rows(
            &w,
            "MATCH (n) WHERE elementId(n) = $a WITH n.name AS x MATCH (n) WHERE elementId(n) = $b RETURN x, n.name",
            &p
        ),
        vec![vec![s("Rook"), s("Wren")]]
    );
    // n kept by WITH: the second MATCH must compare
    assert!(
        rows(
            &w,
            "MATCH (n) WHERE elementId(n) = $a WITH n MATCH (n) WHERE elementId(n) = $b RETURN n",
            &p
        )
        .is_empty()
    );
    // a NULL from OPTIONAL MATCH as the id text
    assert!(rows(&w, "OPTIONAL MATCH (m {kala_handle:'nobody'}) WITH m.name AS t MATCH (n) WHERE elementId(n) = t RETURN n", &p).is_empty());
    // id text taken from another node's elementId (not seekable operand; still right)
    assert_eq!(
        rows(
            &w,
            "MATCH (m {kala_handle:'rook'}) MATCH (n) WHERE elementId(n) = elementId(m) RETURN n.name",
            &p
        ),
        vec![vec![s("Rook")]]
    );
    // a node variable as the text operand
    assert!(
        rows(
            &w,
            "MATCH (m {kala_handle:'rook'}) MATCH (n) WHERE elementId(n) = m RETURN n.name",
            &p
        )
        .is_empty()
    );
    // seek on the far end of a pattern, and with the handle seek on the same node
    assert_eq!(
        rows(
            &w,
            "MATCH (a)-[:ally_of]->(b) WHERE elementId(b) = $b RETURN a.name",
            &p
        ),
        vec![vec![s("Rook")]]
    );
    assert_eq!(
        rows(
            &w,
            "MATCH (n {kala_handle:'rook'}) WHERE elementId(n) = $a RETURN n.name",
            &p
        ),
        vec![vec![s("Rook")]]
    );
    assert!(
        rows(
            &w,
            "MATCH (n {kala_handle:'rook'}) WHERE elementId(n) = $b RETURN n.name",
            &p
        )
        .is_empty()
    );
    // order by and with
    assert_eq!(
        rows(
            &w,
            "MATCH (n:NPC) WITH elementId(n) AS id ORDER BY id RETURN id",
            &p
        ),
        vec![vec![s(&rook)], vec![s(&wren)]]
    );
    // integer list as ids: type error or empty, never a panic
    let mut q = QueryParams::new();
    q.insert("ids".into(), Datum::List(vec![Datum::Value(Value::I64(1))]));
    let prepared = kala_cypher::prepare(
        &w,
        "UNWIND $ids AS id MATCH (n) WHERE elementId(n) = id RETURN n",
    )
    .unwrap();
    let _ = kala_query::run_with(&w, &prepared.plan, &q, RunOptions::default())
        .map(|r| assert!(r.0.rows.is_empty()));
}

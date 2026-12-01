//! Reviewer-written cases for renamed variables after WITH.
use kala_core::{Schema, Value, World};
use kala_query::{Datum, QueryParams, RunOptions};

fn world() -> World {
    let mut w = World::in_memory(Schema::new().node_type("NPC").node_type("PLACE")).unwrap();
    kala_datalog::apply::execute(
        &mut w,
        &kala_datalog::parse_write(
            "[[:attribute :ally_of :ref] [:attribute :located_in :ref] [:attribute :score :i64] \
             [:create :NPC :a] [:create :NPC :b] [:create :NPC :c] [:create :PLACE :p] [:create :PLACE :q] \
             [:assert :a :ally_of :b :at 1] [:assert :a :located_in :p :at 1] [:assert :b :located_in :q :at 1]]",
        )
        .unwrap(),
        None,
    )
    .unwrap();
    w
}
fn rows(w: &World, text: &str) -> Vec<Vec<Datum>> {
    let prepared = kala_cypher::prepare(w, text).unwrap_or_else(|e| panic!("{text}: {e}"));
    let mut rows = kala_query::run_with(
        w,
        &prepared.plan,
        &QueryParams::new(),
        RunOptions::default(),
    )
    .unwrap_or_else(|e| panic!("{text}: {e}"))
    .0
    .rows;
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}
fn s(t: &str) -> Datum {
    Datum::Value(Value::Str(t.into()))
}
fn n(i: i64) -> Datum {
    Datum::Value(Value::I64(i))
}

#[test]
fn a_renamed_group_key_and_a_reused_name_are_two_variables() {
    let w = world();
    assert_eq!(
        rows(
            &w,
            "MATCH (m:NPC) WITH m AS n, count(*) AS c MATCH (m:PLACE) RETURN count(*)"
        ),
        vec![vec![n(6)]]
    );
    // the reused name bound by a relationship pattern instead of a label
    assert_eq!(
        rows(
            &w,
            "MATCH (m:NPC) WITH m AS n, count(*) AS c MATCH (n)-[:located_in]->(m) RETURN n.kala_handle, m.kala_handle"
        ),
        vec![vec![s("a"), s("p")], vec![s("b"), s("q")]]
    );
    // twice in a row
    assert_eq!(
        rows(
            &w,
            "MATCH (m:NPC) WITH m AS n, count(*) AS c WITH n AS m, count(*) AS d MATCH (n:PLACE) RETURN count(*)"
        ),
        vec![vec![n(6)]]
    );
    // an aggregate argument still reads the old variable before the rename
    assert_eq!(
        rows(
            &w,
            "MATCH (m:NPC)-[:located_in]->(x) WITH x AS m, count(m) AS c RETURN m.kala_handle, c"
        ),
        vec![vec![s("p"), n(1)], vec![s("q"), n(1)]]
    );
    // a renamed property key stays a value
    assert_eq!(
        rows(
            &w,
            "MATCH (m:NPC) WITH m.kala_handle AS m, count(*) AS c MATCH (x:PLACE) RETURN m, x.kala_handle"
        ),
        ["a", "b", "c"]
            .iter()
            .flat_map(|h| ["p", "q"].iter().map(move |p| vec![s(h), s(p)]))
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_renamed_node_is_still_writable_in_a_write_statement() {
    let mut w = world();
    let kala_cypher::ast::Statement::Write(stmt) =
        kala_cypher::parse_statement("MATCH (m:NPC) WITH m AS n, count(*) AS c MATCH (m:PLACE {kala_handle:'p'}) SET n.score = 7 AT TICK 3").unwrap()
    else {
        panic!()
    };
    let report =
        kala_cypher::write::execute(&mut w, &stmt, &QueryParams::new(), RunOptions::default())
            .unwrap();
    assert_eq!(report.changed, 3);
    let p = w.entity_by_handle("p").unwrap();
    assert!(w.history(p, "score").unwrap().is_empty());
}

#[test]
fn order_by_on_an_old_name_never_leaks_it_past_the_clause() {
    let w = world();
    // The old name sorts, in both directions, with LIMIT; the alias wins when names overlap.
    assert_eq!(
        rows(
            &w,
            "MATCH (m:NPC) WITH m AS n, count(*) AS c ORDER BY m.kala_handle DESC LIMIT 1 RETURN n.kala_handle"
        ),
        vec![vec![s("c")]]
    );
    // After the clause the old name is free again, also for a relationship pattern and a write.
    assert_eq!(
        rows(
            &w,
            "MATCH (m:NPC) WITH m AS n, count(*) AS c ORDER BY m.kala_handle MATCH (n)-[:located_in]->(m) RETURN n.kala_handle, m.kala_handle"
        ),
        vec![vec![s("a"), s("p")], vec![s("b"), s("q")]]
    );
    // and referring to it in a later expression is an error, not the old node
    assert!(
        kala_cypher::prepare(
            &w,
            "MATCH (m:NPC) WITH m AS n, count(*) AS c ORDER BY m.kala_handle RETURN m.kala_handle"
        )
        .is_err()
    );
    // swap with ORDER BY: `a` in ORDER BY is the alias (the PLACE), not the old NPC
    assert_eq!(
        rows(
            &w,
            "MATCH (a:NPC {kala_handle:'a'}), (b:PLACE) WITH a AS b, b AS a, count(*) AS c ORDER BY a.kala_handle DESC LIMIT 1 RETURN a.kala_handle"
        ),
        vec![vec![s("q")]]
    );
}

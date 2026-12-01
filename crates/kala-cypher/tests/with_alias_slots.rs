//! A variable renamed by an aggregating WITH must not capture a later variable
//! of the old name (PLAN.md, "A variable renamed by an aggregating WITH must
//! not capture a later variable of the old name").
use kala_core::{AttrDef, Cardinality, Kind, Schema, Tick, Value, ValueType, World};
use kala_query::{Datum, Limits, Params, RunOptions, run_with};

fn npc_world() -> World {
    let schema = Schema::new()
        .node_type("NPC")
        .node_type("PLACE")
        .attribute(AttrDef::new(
            "name",
            ValueType::Str,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "ally_of",
            ValueType::Ref,
            Kind::State,
            Cardinality::Many,
        ))
        .attribute(AttrDef::new(
            "x",
            ValueType::Ref,
            Kind::State,
            Cardinality::Many,
        ))
        .attribute(AttrDef::new(
            "y",
            ValueType::Ref,
            Kind::State,
            Cardinality::Many,
        ))
        .attribute(AttrDef::new(
            "visited",
            ValueType::Bool,
            Kind::State,
            Cardinality::One,
        ));
    let mut world = World::in_memory(schema).unwrap();
    apply(
        &mut world,
        r#"[:at 0
            [:create :NPC :npc1]
            [:create :NPC :npc2]
            [:create :NPC :npc3]
            [:create :PLACE :place1]
            [:create :PLACE :place2]
            [:assert :npc1 :name "One"]
            [:assert :npc2 :name "Two"]
            [:assert :npc3 :name "Three"]
            [:assert :place1 :name "Place One"]
            [:assert :place2 :name "Place Two"]
            [:assert :npc1 :ally_of :npc2]
            [:assert :npc2 :ally_of :npc3]
            [:assert :npc1 :x :npc2]
            [:assert :npc2 :x :npc3]
            [:assert :place1 :y :place2]
            [:assert :npc3 :y :place1]
            [:assert :npc2 :y :place1]]"#,
    );
    world
}

fn apply(world: &mut World, form: &str) {
    let write = kala_datalog::parse_write(form).unwrap_or_else(|error| panic!("{form}: {error}"));
    kala_datalog::apply::execute(world, &write, None).unwrap_or_else(|_| panic!("{form}"));
}

fn query(world: &World, text: &str) -> Vec<Vec<Datum>> {
    let prepared =
        kala_cypher::prepare(world, text).unwrap_or_else(|error| panic!("{text}: {error}"));
    run_with(
        world,
        &prepared.plan,
        &Params::new(),
        RunOptions::new(Limits::default()),
    )
    .unwrap_or_else(|error| panic!("{text}: {error}"))
    .0
    .rows
}

fn string(value: &str) -> Datum {
    Value::Str(value.into()).into()
}

fn int(value: i64) -> Datum {
    Value::I64(value).into()
}

fn sorted(mut rows: Vec<Vec<Datum>>) -> Vec<Vec<Datum>> {
    rows.sort();
    rows
}

#[test]
fn aggregating_with_rename_leaves_the_old_name_free_for_a_new_place_match() {
    // PLAN.md Acceptance criteria, bullet 1: with 3 NPC and 2 PLACE nodes,
    // `WITH m AS n, count(*) AS c MATCH (m:PLACE) RETURN count(*)` is 6,
    // matching both the non-aggregating and renamed-new-variable forms.
    let world = npc_world();
    let rewritten = query(
        &world,
        "MATCH (m:NPC) WITH m AS n, count(*) AS c MATCH (m:PLACE) RETURN count(*)",
    );
    assert_eq!(rewritten, vec![vec![int(6)]]);
    assert_eq!(
        rewritten,
        query(
            &world,
            "MATCH (m:NPC) WITH m AS n MATCH (m:PLACE) RETURN count(*)",
        )
    );
    assert_eq!(
        rewritten,
        query(
            &world,
            "MATCH (m:NPC) WITH m AS n, count(*) AS c MATCH (x:PLACE) RETURN count(*)",
        )
    );
}

#[test]
fn aggregating_with_rename_returns_all_npc_place_handle_pairs() {
    // PLAN.md Acceptance criteria, bullet 2: `RETURN n.kala_handle, m.kala_handle` gives every
    // NPC handle paired with every PLACE handle (3 x 2 = 6 rows).
    let world = npc_world();
    assert_eq!(
        sorted(query(
            &world,
            "MATCH (m:NPC) WITH m AS n, count(*) AS c MATCH (m:PLACE) RETURN n.kala_handle, m.kala_handle",
        )),
        vec![
            vec![string("npc1"), string("place1")],
            vec![string("npc1"), string("place2")],
            vec![string("npc2"), string("place1")],
            vec![string("npc2"), string("place2")],
            vec![string("npc3"), string("place1")],
            vec![string("npc3"), string("place2")],
        ]
    );
}

#[test]
fn renamed_and_plain_with_bindings_keep_their_own_group_values() {
    // PLAN.md Acceptance criteria, bullet 3: the renamed node still returns one handle with one
    // count, while an unrenamed `m` still means the NPC in the next MATCH.
    let world = npc_world();
    assert_eq!(
        query(
            &world,
            "MATCH (m:NPC) WITH m AS n, count(*) AS c RETURN n.kala_handle, c ORDER BY n.kala_handle",
        ),
        vec![
            vec![string("npc1"), int(1)],
            vec![string("npc2"), int(1)],
            vec![string("npc3"), int(1)],
        ]
    );
    assert!(
        query(
            &world,
            "MATCH (m:NPC) WITH m, count(*) AS c MATCH (m:PLACE) RETURN m.kala_handle",
        )
        .is_empty(),
        "without a rename, m remains the NPC, so matching it as PLACE has no rows"
    );
    assert_eq!(
        query(
            &world,
            "MATCH (m:NPC) WITH m, count(*) AS c MATCH (m:PLACE) RETURN count(*)",
        ),
        vec![vec![int(0)]]
    );
}

#[test]
fn a_renamed_node_keeps_its_relationship_traversal() {
    // PLAN.md Acceptance criteria, bullet 4: the renamed variable still works as a node, so the
    // stored `ally_of` alliances remain visible through `n`.
    let world = npc_world();
    assert_eq!(
        sorted(query(
            &world,
            "MATCH (m:NPC) WITH m AS n, count(*) AS c MATCH (n)-[:ally_of]->(o) RETURN n.kala_handle, o.kala_handle",
        )),
        vec![
            vec![string("npc1"), string("npc2")],
            vec![string("npc2"), string("npc3")],
        ]
    );
}

#[test]
fn two_renames_that_swap_names_return_the_swapped_entities() {
    // PLAN.md Acceptance criteria, bullet 5: with a NPC and b PLACE, `WITH a AS b, b AS a,
    // count(*) AS c` makes the first returned column PLACE handles and the
    // second NPC handles.
    let world = npc_world();
    assert_eq!(
        sorted(query(
            &world,
            "MATCH (a:NPC), (b:PLACE) WITH a AS b, b AS a, count(*) AS c RETURN a.kala_handle, b.kala_handle",
        )),
        vec![
            vec![string("place1"), string("npc1")],
            vec![string("place1"), string("npc2")],
            vec![string("place1"), string("npc3")],
            vec![string("place2"), string("npc1")],
            vec![string("place2"), string("npc2")],
            vec![string("place2"), string("npc3")],
        ]
    );
}

#[test]
fn with_distinct_rename_does_not_capture_the_old_name() {
    // PLAN.md Decisions, sibling case `WITH DISTINCT m AS n` must likewise leave `m`
    // free for the following PLACE match.
    let world = npc_world();
    assert_eq!(
        sorted(query(
            &world,
            "MATCH (m:NPC) WITH DISTINCT m AS n MATCH (m:PLACE) RETURN n.kala_handle, m.kala_handle",
        )),
        vec![
            vec![string("npc1"), string("place1")],
            vec![string("npc1"), string("place2")],
            vec![string("npc2"), string("place1")],
            vec![string("npc2"), string("place2")],
            vec![string("npc3"), string("place1")],
            vec![string("npc3"), string("place2")],
        ]
    );
}

#[test]
fn with_rename_order_by_and_limit_does_not_capture_the_old_name() {
    // PLAN.md Decisions, sibling case `WITH m AS n ORDER BY ... LIMIT` must leave `m`
    // free after taking the first two NPC groups.
    let world = npc_world();
    assert_eq!(
        sorted(query(
            &world,
            "MATCH (m:NPC) WITH m AS n ORDER BY n.kala_handle LIMIT 2 MATCH (m:PLACE) RETURN n.kala_handle, m.kala_handle",
        )),
        vec![
            vec![string("npc1"), string("place1")],
            vec![string("npc1"), string("place2")],
            vec![string("npc2"), string("place1")],
            vec![string("npc2"), string("place2")],
        ]
    );
}

#[test]
fn with_rename_where_does_not_capture_the_old_name() {
    // PLAN.md Decisions, sibling case `WITH m AS n WHERE ...` must leave `m` free after
    // filtering to one NPC group.
    let world = npc_world();
    assert_eq!(
        sorted(query(
            &world,
            "MATCH (m:NPC) WITH m AS n WHERE n.kala_handle = 'npc2' MATCH (m:PLACE) RETURN n.kala_handle, m.kala_handle",
        )),
        vec![
            vec![string("npc2"), string("place1")],
            vec![string("npc2"), string("place2")],
        ]
    );
}

#[test]
fn renamed_relationship_does_not_capture_a_later_relationship_variable() {
    // PLAN.md Decisions, sibling case: renaming a relationship with an aggregate and then
    // reusing its old name in a later MATCH must cross the x and y edges
    // (2 x edges * 3 y edges), not require one edge to be both.
    let world = npc_world();
    assert_eq!(
        query(
            &world,
            "MATCH (a)-[r:x]->(b) WITH r AS s, count(*) AS c MATCH (a)-[r:y]->(b) RETURN count(*), count(s)",
        ),
        vec![vec![int(6), int(6)]]
    );
}

#[test]
fn renamed_path_does_not_capture_a_later_path_variable() {
    // PLAN.md Decisions, sibling case: a path renamed through an aggregate keeps its
    // path value, and its old name is free in a later MATCH. There are
    // 2 x paths * 3 y paths = 6 rows, each carrying an x path of length 1.
    let world = npc_world();
    assert_eq!(
        query(
            &world,
            "MATCH p = (a)-[:x]->(b) WITH p AS q, count(*) AS c MATCH p = (a)-[:y]->(b) RETURN count(*), count(q), min(length(q)), max(length(q))",
        ),
        vec![vec![int(6), int(6), int(1), int(1)]]
    );
}

#[test]
fn renamed_unwind_variable_does_not_capture_the_old_name() {
    // PLAN.md Decisions, sibling case: an UNWIND variable renamed by an aggregating WITH
    // keeps its value, while a later UNWIND may introduce a new `x`.
    let world = npc_world();
    assert_eq!(
        query(
            &world,
            "UNWIND [2, 1] AS x WITH x AS y, count(*) AS c UNWIND [20, 10] AS x RETURN y, x, c ORDER BY y, x",
        ),
        vec![
            vec![int(1), int(10), int(1)],
            vec![int(1), int(20), int(1)],
            vec![int(2), int(10), int(1)],
            vec![int(2), int(20), int(1)],
        ]
    );
}

#[test]
fn a_renamed_node_is_writable_after_the_old_name_starts_a_new_match() {
    // PLAN.md Risks: the write path compiles its reading part through the
    // same slot assignment, so a renamed node must stay writable after the old
    // name introduces a fresh PLACE variable.
    let mut world = npc_world();
    let statement = match kala_cypher::parse_statement(
        "MATCH (m:NPC) WITH m AS n, count(*) AS c MATCH (m:PLACE) SET n.visited = true, m.visited = true AT TICK 10",
    )
    .unwrap()
    {
        kala_cypher::ast::Statement::Write(statement) => statement,
        _ => panic!("expected a write statement"),
    };
    kala_cypher::write::execute(
        &mut world,
        &statement,
        &Params::new(),
        RunOptions::default(),
    )
    .unwrap();
    for handle in ["place1", "place2", "npc1", "npc2", "npc3"] {
        let id = world.entity_by_handle(handle).unwrap();
        assert_eq!(
            world.as_of(id, "visited", Tick(10)).unwrap(),
            vec![Value::Bool(true)],
            "SET must reach {handle}"
        );
    }
}

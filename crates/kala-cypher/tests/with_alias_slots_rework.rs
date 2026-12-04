//! Regression coverage for ORDER BY on an old group-key name and for passing
//! a generated slot through an aggregating WITH under its own name.
use kala_core::{AttrDef, Cardinality, Kind, Schema, Value, ValueType, World};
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
    kala_datalog::apply::execute(world, &write, None)
        .unwrap_or_else(|error| panic!("{form}: {error}"));
}

fn query(world: &World, text: &str) -> Result<Vec<Vec<Datum>>, String> {
    let prepared = kala_cypher::prepare(world, text).map_err(|error| format!("{text}: {error}"))?;
    run_with(
        world,
        &prepared.plan,
        &Params::new(),
        RunOptions::new(Limits::default()),
    )
    .map(|result| result.0.rows)
    .map_err(|error| format!("{text}: {error}"))
}

fn explain(world: &World, text: &str) -> String {
    kala_cypher::prepare(world, text)
        .unwrap_or_else(|error| panic!("{text}: {error}"))
        .plan
        .explain(world)
}

fn string(value: &str) -> Datum {
    Value::Str(value.into()).into()
}

fn int(value: i64) -> Datum {
    Value::I64(value).into()
}

fn entity(world: &World, handle: &str) -> Datum {
    Value::Ref(world.entity_by_handle(handle).unwrap()).into()
}

fn sorted(mut rows: Vec<Vec<Datum>>) -> Vec<Vec<Datum>> {
    rows.sort();
    rows
}

#[test]
fn return_order_by_may_name_a_renamed_group_key_by_its_old_name() {
    // "a group key that is a variable keeps its slot only
    // when its alias is its own name". ORDER BY of the same projection may
    // still name the group key by its old variable name and sort on the key's
    // slot, so all 3 NPCs come back in handle order.
    let world = npc_world();
    assert_eq!(
        query(
            &world,
            "MATCH (m:NPC) RETURN m AS n, count(*) AS c ORDER BY m.kala_handle",
        ),
        Ok(vec![
            vec![entity(&world, "npc1"), int(1)],
            vec![entity(&world, "npc2"), int(1)],
            vec![entity(&world, "npc3"), int(1)],
        ])
    );
}

#[test]
fn with_order_by_may_name_a_renamed_group_key_by_its_old_name() {
    // after WITH only projected names exist, but the
    // ORDER BY inside that WITH may still name the grouped expression by its
    // old variable name; all 3 NPC handles come back in handle order.
    let world = npc_world();
    assert_eq!(
        query(
            &world,
            "MATCH (m:NPC) WITH m AS n, count(*) AS c ORDER BY m.kala_handle RETURN n.kala_handle",
        ),
        Ok(vec![
            vec![string("npc1")],
            vec![string("npc2")],
            vec![string("npc3")],
        ])
    );
}

#[test]
fn with_order_by_old_name_stays_out_of_scope_after_the_clause() {
    // after WITH only projected names exist, so
    // the later MATCH introduces a fresh `m`.
    // require 6 rows on this world (3 NPC groups x 2 PLACE nodes).
    let world = npc_world();
    assert_eq!(
        query(
            &world,
            "MATCH (m:NPC) WITH m AS n, count(*) AS c ORDER BY m.kala_handle MATCH (m:PLACE) RETURN count(*)",
        ),
        Ok(vec![vec![int(6)]])
    );
}

#[test]
fn passing_a_generated_slot_through_under_its_own_name_does_not_bind_a_copy() {
    // a group key keeps its slot when its alias is the
    // variable's own authored name, whatever the execution slot is called.
    // Here the UNWIND variable's slot is generated, and `WITH x` passes it
    // through unchanged, so `Row group` must directly key on the UNWIND slot
    // with no `Row bind` copy between the two row actions.
    let world = npc_world();
    let text = explain(
        &world,
        "UNWIND [2, 1] AS x WITH x, count(*) AS c RETURN x, c",
    );
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let unwind_index = lines
        .iter()
        .position(|line| line.starts_with("Row unwind [2, 1] as "))
        .unwrap_or_else(|| panic!("missing UNWIND row action:\n{text}"));
    let unwind = lines[unwind_index];
    let unwind_var = unwind
        .strip_prefix("Row unwind [2, 1] as ")
        .expect("UNWIND row action must name its slot");
    let group_index = lines
        .iter()
        .position(|line| line.starts_with("Row group "))
        .unwrap_or_else(|| panic!("missing group row action:\n{text}"));
    let group = lines[group_index];
    let keys = group
        .strip_prefix("Row group ")
        .and_then(|rest| rest.split("  ").next())
        .expect("group row action must list its keys");
    assert_eq!(
        keys.split_whitespace().collect::<Vec<_>>(),
        vec![unwind_var],
        "group key must be the UNWIND variable's slot:\n{text}"
    );
    assert_eq!(
        lines.get(group_index + 1).copied(),
        Some(unwind),
        "no Row bind may sit between Row group and the UNWIND row action:\n{text}"
    );
}

#[test]
fn passing_a_generated_slot_through_under_its_own_name_keeps_the_rows() {
    // a group key passed through under its own authored
    // name keeps its slot, and the results of queries that do not reuse an old
    // name must not change. The query's groups are the two UNWIND values,
    // each with one row.
    let world = npc_world();
    assert_eq!(
        sorted(
            query(
                &world,
                "UNWIND [2, 1] AS x WITH x, count(*) AS c RETURN x, c",
            )
            .unwrap_or_else(|error| panic!("{error}"))
        ),
        vec![vec![int(1), int(1)], vec![int(2), int(1)]]
    );
}

#[test]
fn a_variable_renamed_twice_still_leaves_the_old_name_out_of_scope() {
    // after the second `WITH n, count(*) AS d` only `n`
    // and `d` exist, so `MATCH (m:PLACE)` introduces a new `m`; the three NPC
    // groups crossed with two PLACE nodes give 6.
    let world = npc_world();
    assert_eq!(
        query(
            &world,
            "MATCH (m:NPC) WITH m AS n, count(*) AS c WITH n, count(*) AS d MATCH (m:PLACE) RETURN count(*)",
        ),
        Ok(vec![vec![int(6)]])
    );
}

//! `elementId()` acceptance tests from PLAN.md.
use kala_core::{AttrDef, Cardinality, Kind, Schema, Tick, Value, ValueType, World};
use kala_query::{Datum, ParamKind, QueryParams, RunOptions};
use std::collections::BTreeMap;

fn base_world() -> World {
    let schema = Schema::new()
        .node_type("CHARACTER")
        .node_type("PLACE")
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
        .attribute(
            AttrDef::new("located_in", ValueType::Ref, Kind::State, Cardinality::One).directed(),
        );
    let mut world = World::in_memory(schema).unwrap();
    let form = kala_datalog::parse_write(
        r#"[
            [:create :CHARACTER :ada]
            [:create :CHARACTER :bob]
            [:create :PLACE :village]
            [:assert :ada :name "Ada" :at 0]
            [:assert :bob :name "Bob" :at 0]
            [:assert :village :name "Village" :at 0]
            [:assert :ada :score 1 :at 0]
            [:assert :bob :score 1 :at 0]
            [:assert :ada :located_in :village :at 0]
        ]"#,
    )
    .unwrap();
    kala_datalog::apply::execute(&mut world, &form, None).unwrap();
    world
}

fn prepared(world: &World, text: &str) -> kala_query::Prepared {
    let result = kala_cypher::prepare(world, text);
    assert_eq!(
        result.as_ref().err().map(|error| error.to_string()),
        None,
        "{text}: {result:?}"
    );
    result.unwrap()
}

fn explain(world: &World, text: &str) -> String {
    prepared(world, text).plan.explain(world)
}

fn rows(world: &World, text: &str, params: &QueryParams) -> Vec<Vec<Datum>> {
    let plan = prepared(world, text).plan;
    let result = kala_query::run_with(world, &plan, params, RunOptions::default());
    assert_eq!(
        result.as_ref().err().map(|error| error.to_string()),
        None,
        "{text}: {result:?}"
    );
    result.unwrap().0.rows
}

fn one_string_param(name: &str, value: &str) -> QueryParams {
    let mut params = QueryParams::new();
    params.insert(name.to_owned(), Value::Str(value.to_owned()).into());
    params
}

fn string(value: &str) -> Datum {
    Value::Str(value.to_owned()).into()
}

fn first_column_strings(rows: &[Vec<Datum>]) -> Vec<String> {
    rows.iter()
        .map(|row| {
            let Some(Value::Str(value)) = row[0].as_value() else {
                panic!("expected a string cell, got {:?}", row[0]);
            };
            value.clone()
        })
        .collect()
}

// PLAN.md acceptance criterion: `MATCH (n) WHERE elementId(n) = $id RETURN n.name` with the ID of a
// known node returns that node's name; with a handle, garbage, an edge ID, or a well-formed ID nobody
// holds it returns no rows and no error.
#[test]
fn a_parameter_matches_only_the_known_node_id_and_never_a_handle() {
    let world = base_world();
    let ada = world.entity_by_handle("ada").unwrap();
    let village = world.entity_by_handle("village").unwrap();
    let ada_id = world.format_id(ada);
    let text = "MATCH (n) WHERE elementId(n) = $id RETURN n.name";

    let found = rows(&world, text, &one_string_param("id", &ada_id));
    assert_eq!(found, vec![vec![string("Ada")]]);

    let edge = world.edge_id(ada, "located_in", village).unwrap();
    let edge_id = world.format_id(edge.into());
    let prefix = ada_id.split('#').next().unwrap();
    let missing_id = format!("{prefix}#{}", ada.seq() + 1_000_000);
    assert_ne!(world.parse_id(&missing_id), None, "{missing_id}");
    assert_eq!(
        world
            .is_defined(world.parse_id(&missing_id).unwrap())
            .then_some(()),
        None,
        "{missing_id}"
    );
    for invalid in ["ada", "x", edge_id.as_str(), missing_id.as_str()] {
        let found = rows(&world, text, &one_string_param("id", invalid));
        assert_eq!(found, Vec::<Vec<Datum>>::new(), "{invalid}: {found:?}");
    }
}

// PLAN.md acceptance criterion: the same with a string literal, with operands swapped, with `AND`
// beside another condition, with `UNWIND $ids AS id`, and with `UNWIND $rows AS row`.
#[test]
fn seekable_comparison_forms_return_the_known_node_in_any_operand_position() {
    let world = base_world();
    let ada = world.entity_by_handle("ada").unwrap();
    let ada_id = world.format_id(ada);

    let literal = format!("MATCH (n) WHERE elementId(n) = '{ada_id}' RETURN n.name");
    assert_eq!(
        rows(&world, &literal, &QueryParams::new()),
        vec![vec![string("Ada")]]
    );

    let swapped = "MATCH (n) WHERE $id = elementId(n) RETURN n.name";
    assert_eq!(
        rows(&world, swapped, &one_string_param("id", &ada_id)),
        vec![vec![string("Ada")]]
    );

    let and = "MATCH (n) WHERE elementId(n) = $id AND n.name = 'Ada' RETURN n.name";
    assert_eq!(
        rows(&world, and, &one_string_param("id", &ada_id)),
        vec![vec![string("Ada")]]
    );

    let mut ids = QueryParams::new();
    ids.insert(
        "ids".into(),
        Datum::List(vec![string(&ada_id), string("not-an-id")]),
    );
    let unwound = "UNWIND $ids AS id MATCH (n) WHERE elementId(n) = id RETURN n.name";
    assert_eq!(rows(&world, unwound, &ids), vec![vec![string("Ada")]]);

    let mut rows_param = QueryParams::new();
    rows_param
        .insert_rows(
            "rows".into(),
            vec![
                BTreeMap::from([("id".into(), string(&ada_id))]),
                BTreeMap::from([("id".into(), string("not-an-id"))]),
            ],
        )
        .unwrap();
    let row_field = "UNWIND $rows AS row MATCH (n) WHERE elementId(n) = row.id RETURN n.name";
    assert_eq!(
        rows(&world, row_field, &rows_param),
        vec![vec![string("Ada")]]
    );
}

// PLAN.md acceptance criterion: each seekable plan explains with `Row seek ?n by id` and without a
// node scan for the bare `(n)` pattern.
#[test]
fn each_seekable_form_explains_a_seek_and_not_a_node_scan() {
    let world = base_world();
    let ada = world.entity_by_handle("ada").unwrap();
    let ada_id = world.format_id(ada);
    let literal = format!("MATCH (n) WHERE elementId(n) = '{ada_id}' RETURN n.name");
    let parameter = "MATCH (n) WHERE elementId(n) = $id RETURN n.name";
    let swapped = "MATCH (n) WHERE $id = elementId(n) RETURN n.name";
    let and = "MATCH (n) WHERE elementId(n) = $id AND n.name = 'Ada' RETURN n.name";
    let unwound = "UNWIND $ids AS id MATCH (n) WHERE elementId(n) = id RETURN n.name";
    let row_field = "UNWIND $rows AS row MATCH (n) WHERE elementId(n) = row.id RETURN n.name";

    for text in [
        literal.as_str(),
        parameter,
        swapped,
        and,
        unwound,
        row_field,
    ] {
        let plan = explain(&world, text);
        assert_eq!(
            plan.matches("Row seek ?n by id").count(),
            1,
            "{text}:\n{plan}"
        );
        assert_eq!(plan.matches("Row nodes").count(), 0, "{text}:\n{plan}");
    }

    let parameter_plan = prepared(&world, parameter);
    assert_eq!(
        parameter_plan
            .params
            .iter()
            .filter(|(name, kind)| name == "id" && *kind == ParamKind::Value(ValueType::Str))
            .count(),
        1,
        "{:?}",
        parameter_plan.params
    );
}

// PLAN.md acceptance criterion: under `OR`, `NOT`, in an `OPTIONAL MATCH`, or with `<>` there is no
// seek and the rows are still right.
#[test]
fn non_seekable_predicates_scan_and_still_return_correct_rows() {
    let world = base_world();
    let ada = world.entity_by_handle("ada").unwrap();
    let ada_id = world.format_id(ada);
    let params = one_string_param("id", &ada_id);

    let or = "MATCH (n) WHERE elementId(n) = $id OR false RETURN n.name";
    let or_plan = explain(&world, or);
    assert_eq!(or_plan.matches("Row seek ?n by id").count(), 0, "{or_plan}");
    assert_eq!(or_plan.matches("Row nodes ?n").count(), 1, "{or_plan}");
    assert_eq!(rows(&world, or, &params), vec![vec![string("Ada")]]);

    let xor = "MATCH (n) WHERE elementId(n) = $id XOR false RETURN n.name";
    let xor_plan = explain(&world, xor);
    assert_eq!(
        xor_plan.matches("Row seek ?n by id").count(),
        0,
        "{xor_plan}"
    );
    assert_eq!(xor_plan.matches("Row nodes ?n").count(), 1, "{xor_plan}");
    assert_eq!(rows(&world, xor, &params), vec![vec![string("Ada")]]);

    let not = "MATCH (n) WHERE NOT (elementId(n) = $id) RETURN n.name";
    let not_plan = explain(&world, not);
    assert_eq!(
        not_plan.matches("Row seek ?n by id").count(),
        0,
        "{not_plan}"
    );
    assert_eq!(not_plan.matches("Row nodes ?n").count(), 1, "{not_plan}");
    let mut not_names = first_column_strings(&rows(&world, not, &params));
    not_names.sort();
    assert_eq!(not_names, ["Bob", "Village"]);

    let optional = "OPTIONAL MATCH (n) WHERE elementId(n) = $id RETURN n.name";
    let optional_plan = explain(&world, optional);
    assert_eq!(
        optional_plan.matches("Row seek ?n by id").count(),
        0,
        "{optional_plan}"
    );
    assert_eq!(
        optional_plan.matches("Row nodes ?n").count(),
        1,
        "{optional_plan}"
    );
    assert_eq!(rows(&world, optional, &params), vec![vec![string("Ada")]]);

    let not_equal = "MATCH (n) WHERE elementId(n) <> $id RETURN n.name";
    let not_equal_plan = explain(&world, not_equal);
    assert_eq!(
        not_equal_plan.matches("Row seek ?n by id").count(),
        0,
        "{not_equal_plan}"
    );
    assert_eq!(
        not_equal_plan.matches("Row nodes ?n").count(),
        1,
        "{not_equal_plan}"
    );
    let mut not_equal_names = first_column_strings(&rows(&world, not_equal, &params));
    not_equal_names.sort();
    assert_eq!(not_equal_names, ["Bob", "Village"]);
}

// PLAN.md acceptance criterion: `MATCH (n:PLACE) WHERE elementId(n) = <a CHARACTER's ID>` returns no
// rows because the label still constrains the sought node.
#[test]
fn a_label_still_constrains_a_node_sought_by_id() {
    let world = base_world();
    let ada = world.entity_by_handle("ada").unwrap();
    let village = world.entity_by_handle("village").unwrap();

    let character_id = world.format_id(ada);
    let character_rows = rows(
        &world,
        "MATCH (n:PLACE) WHERE elementId(n) = $id RETURN n.name",
        &one_string_param("id", &character_id),
    );
    assert_eq!(
        character_rows,
        Vec::<Vec<Datum>>::new(),
        "{character_rows:?}"
    );

    let place_id = world.format_id(village);
    let place_rows = rows(
        &world,
        "MATCH (n:PLACE) WHERE elementId(n) = $id RETURN n.name",
        &one_string_param("id", &place_id),
    );
    assert_eq!(place_rows, vec![vec![string("Village")]]);
}

// PLAN.md acceptance criterion: `MATCH (n) RETURN elementId(n)` returns exactly `World::format_id`
// of each node; `MATCH (a)-[r]->(b) RETURN elementId(r)` returns edge texts equal to `format_id` of
// the edge; an `OPTIONAL MATCH` that finds nothing returns NULL.
#[test]
fn element_id_returns_formatted_node_and_edge_ids_and_null_for_no_match() {
    let world = base_world();
    let ada = world.entity_by_handle("ada").unwrap();
    let village = world.entity_by_handle("village").unwrap();

    let mut expected_nodes = Vec::new();
    for node_type in world.node_types() {
        expected_nodes.extend(
            world
                .entities_of_type(node_type)
                .unwrap()
                .map(|id| world.format_id(id)),
        );
    }
    expected_nodes.sort();
    let mut actual_nodes = first_column_strings(&rows(
        &world,
        "MATCH (n) RETURN elementId(n)",
        &QueryParams::new(),
    ));
    actual_nodes.sort();
    assert_eq!(actual_nodes, expected_nodes);

    let node_text = "MATCH (n {kala_handle: 'ada'}) RETURN eLeMeNtId(n)";
    assert_eq!(
        rows(&world, node_text, &QueryParams::new()),
        vec![vec![string(&world.format_id(ada))]]
    );

    let edge = world.edge_id(ada, "located_in", village).unwrap();
    let edge_id = world.format_id(edge.into());
    let edge_text = "MATCH (a)-[r:located_in]->(b) RETURN elementId(r)";
    assert_eq!(
        rows(&world, edge_text, &QueryParams::new()),
        vec![vec![string(&edge_id)]]
    );

    let edge_filter = "MATCH (a)-[r:located_in]->(b) WHERE elementId(r) = $edge RETURN b.name";
    assert_eq!(
        rows(&world, edge_filter, &one_string_param("edge", &edge_id)),
        vec![vec![string("Village")]]
    );

    let optional = "OPTIONAL MATCH (n {kala_handle: 'nobody'}) RETURN elementId(n)";
    assert_eq!(
        rows(&world, optional, &QueryParams::new()),
        vec![vec![Datum::Null]]
    );
}

// PLAN.md decision: a non-variable argument is a positioned syntax error with the stated message, and
// `id(n)` still fails with its existing unsupported-function message.
#[test]
fn non_variable_arguments_are_positioned_syntax_errors_and_id_remains_unsupported() {
    for text in [
        "MATCH (n) RETURN elementId('a')",
        "MATCH (n) RETURN elementId(n.name)",
        "MATCH (n) RETURN elementId($p)",
        "MATCH (n) RETURN elementId()",
    ] {
        let parsed = kala_cypher::parse(text);
        assert_eq!(
            parsed.as_ref().err().map(|error| error.kind),
            Some(kala_cypher::ErrorKind::Syntax),
            "{text}: {parsed:?}"
        );
        let error = parsed.err().unwrap();
        assert_eq!(
            error.kind,
            kala_cypher::ErrorKind::Syntax,
            "{text}: {error}"
        );
        assert_eq!(
            error
                .message
                .matches("elementId() takes a node or relationship variable")
                .count(),
            1,
            "{text}: {error}"
        );
        let argument_start = text.find("elementId(").unwrap() + "elementId(".len();
        assert_eq!(error.offset, argument_start, "{text}: {error}");
    }

    let parsed = kala_cypher::parse("MATCH (n) RETURN id(n)");
    assert_eq!(
        parsed.as_ref().err().map(|error| error.kind),
        Some(kala_cypher::ErrorKind::Syntax),
        "{parsed:?}"
    );
    let error = parsed.err().unwrap();
    assert_eq!(error.kind, kala_cypher::ErrorKind::Syntax, "{error}");
    assert_eq!(
        error
            .message
            .matches("id functions/aggregates are not supported yet")
            .count(),
        1,
        "{error}"
    );
}

// PLAN.md decision: a variable holding a non-node, non-relationship runtime value is the type error
// `elementId needs a node or relationship`.
#[test]
fn runtime_values_that_are_not_entities_are_type_errors() {
    let world = base_world();
    for value in ["1", "'text'", "true", "[1]"] {
        let text = format!("UNWIND [{value}] AS x RETURN elementId(x)");
        let plan = prepared(&world, &text).plan;
        let result =
            kala_query::run_with(&world, &plan, &QueryParams::new(), RunOptions::default());
        assert_eq!(result.as_ref().err().map(|_| ()), Some(()), "{text}");
        let error = result.unwrap_err().to_string();
        assert_eq!(
            error
                .matches("elementId needs a node or relationship")
                .count(),
            1,
            "{text}: {error}"
        );
    }
}

// PLAN.md acceptance criterion: an ID defined after the canon read (`... CANON <older tx>`) matches
// nothing.
#[test]
fn an_id_defined_after_the_canon_does_not_match() {
    let mut world = base_world();
    let older = world.latest_tx().0;
    let late = {
        let mut tx = world.begin();
        let id = tx.create_entity("CHARACTER", Some("late")).unwrap();
        tx.assert(id, "name", Value::Str("Late".into()), Some(Tick(0)))
            .unwrap();
        tx.commit().unwrap();
        id
    };
    let late_id = world.format_id(late);
    let text = format!("MATCH (n) AT TICK 0 CANON {older} WHERE elementId(n) = $id RETURN n.name");
    let found = rows(&world, &text, &one_string_param("id", &late_id));
    assert_eq!(found, Vec::<Vec<Datum>>::new(), "{found:?}");

    let latest = rows(
        &world,
        "MATCH (n) WHERE elementId(n) = $id RETURN n.name",
        &one_string_param("id", &late_id),
    );
    assert_eq!(latest, vec![vec![string("Late")]]);
}

// PLAN.md acceptance criterion: a write whose reading part uses it changes exactly that node.
#[test]
fn a_write_whose_reading_part_uses_element_id_updates_only_the_selected_node() {
    let mut world = base_world();
    let ada = world.entity_by_handle("ada").unwrap();
    let bob = world.entity_by_handle("bob").unwrap();
    let text = "MATCH (n) WHERE elementId(n) = $id SET n.score = 7 AT TICK 50";
    let parsed = kala_cypher::parse_statement(text);
    assert_eq!(
        parsed.as_ref().err().map(|error| error.to_string()),
        None,
        "{text}: {parsed:?}"
    );
    let kala_cypher::ast::Statement::Write(statement) = parsed.unwrap() else {
        panic!("expected a write: {text}");
    };
    let ada_id = world.format_id(ada);
    let params = one_string_param("id", &ada_id);
    let report =
        kala_cypher::write::execute(&mut world, &statement, &params, RunOptions::default());
    assert_eq!(
        report.as_ref().err().map(|error| error.to_string()),
        None,
        "{text}: {report:?}"
    );
    assert_ne!(report.unwrap().changed, 0);
    assert_eq!(
        world.as_of(ada, "score", Tick(50)).unwrap(),
        [Value::I64(7)]
    );
    assert_eq!(
        world.as_of(bob, "score", Tick(50)).unwrap(),
        [Value::I64(1)]
    );
}

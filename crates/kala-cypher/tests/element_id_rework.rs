//! Regression tests for review findings on `elementId()`.
use kala_core::{Schema, Value, World};
use kala_query::{Datum, QueryParams, RunOptions};

fn world() -> World {
    let mut w = World::in_memory(Schema::new().node_type("NPC").node_type("PLACE")).unwrap();
    kala_datalog::apply::execute(
        &mut w,
        &kala_datalog::parse_write(
            "[[:attribute :name :string] [:attribute :ally_of :ref] [:attribute :witness_of :ref] \
             [:create :NPC :rook] [:create :NPC :wren] [:create :PLACE :varrow] \
             [:assert :rook :name \"Rook\" :at 1] [:assert :wren :name \"Wren\" :at 1] \
             [:assert :rook :ally_of :wren :at 1] \
             [:assert :varrow :witness_of [:rook :ally_of :wren] :at 1]]",
        )
        .unwrap(),
        None,
    )
    .unwrap();
    w
}

fn prepared(w: &World, text: &str) -> kala_query::Prepared {
    let result = kala_cypher::prepare(w, text);
    assert_eq!(
        result.as_ref().err().map(|error| error.to_string()),
        None,
        "{text}: {result:?}"
    );
    result.unwrap()
}

fn rows(w: &World, text: &str, p: &QueryParams) -> Vec<Vec<Datum>> {
    let plan = prepared(w, text).plan;
    let result = kala_query::run_with(w, &plan, p, RunOptions::default());
    assert_eq!(
        result.as_ref().err().map(|error| error.to_string()),
        None,
        "{text}: {result:?}"
    );
    result.unwrap().0.rows
}

fn s(t: &str) -> Datum {
    Datum::Value(Value::Str(t.into()))
}

fn string_param(name: &str, value: &str) -> QueryParams {
    let mut p = QueryParams::new();
    p.insert(name.into(), s(value));
    p
}

// PLAN.md "The seek" and "Risks": the seek must return the same rows as the plain filter. A variable
// at either end of a relationship pattern may hold an edge, so its edge ID must be seekable; a bare
// node pattern never binds an edge and must not match that ID.
#[test]
fn an_edge_id_seeks_a_variable_that_a_relationship_pattern_can_bind_to_an_edge() {
    let w = world();
    let rook = w.entity_by_handle("rook").unwrap();
    let wren = w.entity_by_handle("wren").unwrap();
    let edge = w.format_id(w.edge_id(rook, "ally_of", wren).unwrap().into());

    let discovered = "MATCH (a)-[:witness_of]->(x) RETURN elementId(x)";
    assert_eq!(
        rows(&w, discovered, &QueryParams::new()),
        vec![vec![s(&edge)]],
        "{edge}"
    );

    let filter = format!(
        "MATCH (a)-[:witness_of]->(x) WHERE NOT (elementId(x) <> '{edge}') RETURN elementId(x)"
    );
    assert_eq!(rows(&w, &filter, &QueryParams::new()), vec![vec![s(&edge)]]);

    let literal =
        format!("MATCH (a)-[:witness_of]->(x) WHERE elementId(x) = '{edge}' RETURN elementId(x)");
    let literal_plan = prepared(&w, &literal).plan.explain(&w);
    assert_eq!(
        literal_plan.matches("Row seek ?x by id").count(),
        1,
        "{literal_plan}"
    );
    assert_eq!(
        rows(&w, &literal, &QueryParams::new()),
        vec![vec![s(&edge)]]
    );

    let parameter = "MATCH (a)-[:witness_of]->(x) WHERE elementId(x) = $id RETURN elementId(x)";
    let parameter_plan = prepared(&w, parameter).plan.explain(&w);
    assert_eq!(
        parameter_plan.matches("Row seek ?x by id").count(),
        1,
        "{parameter_plan}"
    );
    assert_eq!(
        rows(&w, parameter, &string_param("id", &edge)),
        vec![vec![s(&edge)]]
    );

    let bare = format!("MATCH (x) WHERE elementId(x) = '{edge}' RETURN x");
    let bare_plan = prepared(&w, &bare).plan.explain(&w);
    assert_eq!(
        bare_plan.matches("Row seek ?x by id").count(),
        1,
        "{bare_plan}"
    );
    assert_eq!(
        rows(&w, &bare, &QueryParams::new()),
        Vec::<Vec<Datum>>::new()
    );
    let bare_filter = format!("MATCH (x) WHERE NOT (elementId(x) <> '{edge}') RETURN x");
    assert_eq!(
        rows(&w, &bare_filter, &QueryParams::new()),
        Vec::<Vec<Datum>>::new()
    );
}

// PLAN.md "The seek": every top-level equality conjunct on one node is considered independently.
// An unseekable conjunct must not prevent a later seekable conjunct for the same variable.
#[test]
fn an_unseekable_conjunct_does_not_suppress_another_seekable_conjunct() {
    let w = world();
    let rook = w.format_id(w.entity_by_handle("rook").unwrap());
    let first = format!(
        "MATCH (n), (x) WHERE elementId(n) = '{rook}' AND elementId(n) = x RETURN count(*)"
    );
    let swapped = format!(
        "MATCH (n), (x) WHERE elementId(n) = x AND elementId(n) = '{rook}' RETURN count(*)"
    );

    for text in [first, swapped] {
        let plan = prepared(&w, &text).plan.explain(&w);
        assert_eq!(
            plan.matches("Row seek ?n by id").count(),
            1,
            "{text}:\n{plan}"
        );
        assert_eq!(
            rows(&w, &text, &QueryParams::new()),
            vec![vec![Datum::Value(Value::I64(0))]],
            "{text}"
        );
    }
}

// PLAN.md "elementId(x) returns ... `x` must be a variable": a backquoted identifier is a variable
// even when its text is `null`, `true` or `false`, which are literals only when unquoted.
#[test]
fn backquoted_null_true_and_false_are_variable_arguments() {
    let w = world();
    let rook = w.format_id(w.entity_by_handle("rook").unwrap());

    for name in ["null", "true", "false"] {
        let text =
            format!("MATCH (`{name}`) WHERE elementId(`{name}`) = '{rook}' RETURN `{name}`.name");
        assert_eq!(
            rows(&w, &text, &QueryParams::new()),
            vec![vec![s("Rook")]],
            "{text}"
        );

        let unquoted =
            format!("MATCH ({name}) WHERE elementId({name}) = '{rook}' RETURN {name}.name");
        let result = kala_cypher::parse(&unquoted);
        assert_eq!(
            result.as_ref().err().map(|error| error.kind),
            Some(kala_cypher::ErrorKind::Syntax),
            "{unquoted}: {result:?}"
        );
        let error = result.err().unwrap();
        assert_eq!(
            error.kind,
            kala_cypher::ErrorKind::Syntax,
            "{unquoted}: {error}"
        );
        assert_eq!(
            error
                .message
                .matches("elementId() takes a node or relationship variable")
                .count(),
            1,
            "{unquoted}: {error}"
        );
    }
}

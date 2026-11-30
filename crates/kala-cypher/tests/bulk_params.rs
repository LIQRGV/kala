//! Map-row writes keep their independently supplied story ticks.
use kala_core::{Schema, Tick, Value, World};
use kala_query::{Datum, QueryParams, RunOptions};
use std::collections::BTreeMap;

const MERGE: &str = "UNWIND $rows AS row MERGE (n:NPC {kala_handle: row.handle}) SET n.name = row.name AT TICK row.tick";

fn inputs() -> QueryParams {
    let mut params = QueryParams::new();
    let rows = [("rook", "Rook", -17), ("finch", "Finch", 9)]
        .into_iter()
        .map(|(handle, name, tick)| {
            BTreeMap::from([
                ("handle".into(), Datum::Value(Value::Str(handle.into()))),
                ("name".into(), Datum::Value(Value::Str(name.into()))),
                ("tick".into(), Datum::Value(Value::I64(tick))),
            ])
        })
        .collect();
    params.insert_rows("rows".into(), rows).unwrap();
    params
}

fn load() -> World {
    let mut world = World::in_memory(Schema::new().node_type("NPC")).unwrap();
    let parsed = kala_cypher::parse_statement(MERGE);
    assert!(
        parsed.is_ok(),
        "per-row write tick should parse: {parsed:?}"
    );
    let kala_cypher::ast::Statement::Write(stmt) = parsed.unwrap() else {
        panic!("expected a write");
    };
    kala_cypher::write::execute(&mut world, &stmt, &inputs(), RunOptions::default()).unwrap();
    world
}

#[test]
fn map_rows_merge_supplied_handles_and_names() {
    let w = load();
    for (handle, name) in [("rook", "Rook"), ("finch", "Finch")] {
        let id = w
            .entity_by_handle(handle)
            .expect("MERGE should bind row.handle");
        assert_eq!(
            w.as_of(id, "name", Tick(i64::MAX)).unwrap(),
            [Value::Str(name.into())]
        );
    }
}

#[test]
fn map_rows_land_at_two_distinct_ticks() {
    let w = load();
    for (handle, tick) in [("rook", -17), ("finch", 9)] {
        let id = w.entity_by_handle(handle).unwrap();
        let history = w.history(id, "name").unwrap();
        assert_eq!(
            history.iter().map(|fact| fact.tick).collect::<Vec<_>>(),
            [Tick(tick)]
        );
        assert!(w.as_of(id, "name", Tick(tick - 1)).unwrap().is_empty());
    }
}

fn write(
    world: &mut World,
    text: &str,
    params: &QueryParams,
) -> Result<kala_core::write::WriteReport, kala_cypher::write::WriteError> {
    let kala_cypher::ast::Statement::Write(stmt) = kala_cypher::parse_statement(text).unwrap()
    else {
        panic!("expected write");
    };
    kala_cypher::write::execute(world, &stmt, params, RunOptions::default())
}

#[test]
fn map_rows_and_primitive_limits_accept_the_last_row_and_refuse_the_next() {
    use kala_cypher::write::{MAX_WRITE_PRIMITIVES, MAX_WRITE_ROWS};
    // One bare CREATE costs one primitive. A CREATE carrying a value costs two.
    for (statement, accepted, reason) in [
        (
            "UNWIND $rows AS row CREATE (:NPC) AT TICK row.tick",
            MAX_WRITE_ROWS,
            "row",
        ),
        (
            "UNWIND $rows AS row CREATE (:NPC {age:17}) AT TICK row.tick",
            MAX_WRITE_PRIMITIVES / 2,
            "primitive",
        ),
    ] {
        for count in [accepted, accepted + 1] {
            let mut w = World::in_memory(Schema::new().node_type("NPC")).unwrap();
            let original = w.latest_tx();
            let mut p = QueryParams::new();
            let row = BTreeMap::from([("tick".to_owned(), Value::I64(0).into())]);
            let outcome = p
                .insert_rows("rows".into(), vec![row; count])
                .map_err(|e| e.to_string())
                .and_then(|()| write(&mut w, statement, &p).map_err(|e| e.to_string()));
            if count == accepted {
                outcome.unwrap();
                assert!(w.latest_tx() > original);
            } else {
                let message = outcome.unwrap_err();
                assert!(message.contains(reason), "{message}");
                assert_eq!(w.latest_tx(), original);
            }
        }
    }
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]
    #[test]
    fn map_rows_match_a_tick_model_and_leave_doctor_clean(ticks in proptest::collection::vec(-12i64..=12, 1..20)) {
        let mut w = World::in_memory(Schema::new().node_type("NPC")).unwrap();
        let rows = ticks.iter().enumerate().map(|(i,t)| BTreeMap::from([
            ("handle".to_owned(), Value::Str(format!("bird_{i}")).into()),
            ("name".to_owned(), Value::Str(format!("Bird {i}")).into()),
            ("tick".to_owned(), Value::I64(*t).into()),
        ])).collect();
        let mut p = QueryParams::new();
        p.insert_rows("rows".into(), rows).unwrap();
        write(&mut w, MERGE, &p).unwrap();
        for (i,t) in ticks.iter().enumerate() {
            let e = w.entity_by_handle(&format!("bird_{i}")).unwrap();
            proptest::prop_assert!(w.as_of(e, "name", Tick(*t - 1)).unwrap().is_empty());
            proptest::prop_assert_eq!(w.as_of(e, "name", Tick(*t)).unwrap(), [Value::Str(format!("Bird {i}"))]);
        }
        let report = kala_core::doctor(&w, &Default::default());
        proptest::prop_assert!(report.errors().is_empty() && report.warnings().is_empty(), "doctor: {:?}", report);
    }
}

#[test]
fn same_tick_replacement_fails_on_its_row_and_appends_nothing() {
    let mut w = World::in_memory(Schema::new().node_type("NPC")).unwrap();
    let before = w.latest_tx();
    let mut p = QueryParams::new();
    let rows = ["first", "second"]
        .map(|value| {
            BTreeMap::from([
                ("handle".into(), Value::Str("rook".into()).into()),
                ("name".into(), Value::Str(value.into()).into()),
                ("tick".into(), Value::I64(17).into()),
            ])
        })
        .into_iter()
        .collect();
    p.insert_rows("rows".into(), rows).unwrap();
    let error = write(&mut w, MERGE, &p).unwrap_err().to_string();
    assert!(error.contains("row 1") && error.contains("tick"), "{error}");
    assert_eq!(w.latest_tx(), before);
}

#[test]
fn property_names_follow_variable_scope_through_with() {
    let pass = kala_cypher::parse("UNWIND $rows AS row WITH * RETURN row.title").unwrap();
    assert!(!pass.attributes().contains(&"title"));
    let shadowed =
        kala_cypher::parse("UNWIND $rows AS row MATCH (n) WITH n AS row RETURN row.title").unwrap();
    assert!(shadowed.attributes().contains(&"title"));
}

#[test]
fn scalar_trailing_tick_controls_match_and_null_uses_transaction_default() {
    let mut w = World::in_memory(Schema::new().node_type("NPC")).unwrap();
    for (tick, score) in [(0, 1), (50, 2)] {
        let form = if tick == 0 {
            "[[:create :NPC :rook] [:set :rook :score 1 :at 0]]".into()
        } else {
            format!("[:set :rook :score {score} :at {tick}]")
        };
        kala_datalog::apply::execute(&mut w, &kala_datalog::parse_write(&form).unwrap(), None)
            .unwrap();
    }
    let q = "MATCH (n:NPC {score:1}) SET n.mark=true AT TICK $t";
    let mut p = QueryParams::new();
    p.insert("t".into(), Value::I64(0).into());
    assert_eq!(write(&mut w, q, &p).unwrap().changed, 1);

    let kala_cypher::ast::Statement::Write(stmt) = kala_cypher::parse_statement(
        "UNWIND $rows AS row CREATE (:NPC {kala_handle:row.handle,mark:true}) AT TICK row.tick",
    )
    .unwrap() else {
        panic!("expected write");
    };
    let mut rows = QueryParams::new();
    rows.insert_rows(
        "rows".into(),
        vec![BTreeMap::from([
            ("handle".into(), Value::Str("wren".into()).into()),
            ("tick".into(), Datum::Null),
        ])],
    )
    .unwrap();
    let input = kala_cypher::write::prepare(&w, &stmt, &rows, RunOptions::default()).unwrap();
    let mut tx = w.begin();
    tx.set_default_tick(Tick(-33));
    kala_cypher::write::stage(&mut tx, &stmt, input, &rows).unwrap();
    tx.commit().unwrap();
    let wren = w.entity_by_handle("wren").unwrap();
    assert_eq!(w.history(wren, "mark").unwrap()[0].tick, Tick(-33));
}

#[test]
fn write_tick_accepts_only_row_scoped_integers_and_names_the_rule() {
    for tick in [
        "count(*)",
        "size($xs)",
        "n.age",
        "n",
        "1.5",
        "'soon'",
        "true",
        "[1]",
        "$ticks[n.age]",
        "row.ticks[0]",
        "(1)",
    ] {
        let text = format!("UNWIND $rows AS row MATCH (n:NPC) SET n.flag = true AT TICK {tick}");
        let error = kala_cypher::parse_statement(&text)
            .expect_err(&format!("AT TICK {tick} must be refused at parse time"));
        assert_eq!(error.kind, kala_cypher::ErrorKind::Syntax, "{tick}");
        assert!(
            error.message.contains("AT TICK on a write takes"),
            "{tick}: {error}"
        );
        assert!(error.column > 50, "{tick}: positioned at the tick: {error}");
    }
    for tick in [
        "-17",
        "+3",
        "0",
        "$t",
        "i",
        "t",
        "row.tick",
        "$ticks[i]",
        "$ticks[0]",
        "$ticks[$k]",
        "NULL",
    ] {
        let text = format!(
            "UNWIND $rows AS row UNWIND $indices AS i WITH *, i AS t MATCH (n:NPC) SET n.flag = true AT TICK {tick}"
        );
        let parsed = kala_cypher::parse_statement(&text);
        assert!(parsed.is_ok(), "AT TICK {tick}: {:?}", parsed.err());
    }
}

#[test]
fn a_set_member_cannot_be_picked_by_position() {
    for text in [
        r#"MATCH (n {kala_handle:"greg"}) RETURN n.alias[0]"#,
        r#"MATCH (n {kala_handle:"greg"}) WHERE n.alias[0] = "x" RETURN n"#,
        "UNWIND $rows AS row MATCH (n:NPC) RETURN row.names[n.rank]",
        "UNWIND $rows AS row MATCH (n:NPC) SET n.name = n.alias[row.i]",
        "MATCH (n:NPC) SET n.name = $names[n.rank]",
    ] {
        let error = kala_cypher::parse_statement(text).expect_err(text);
        assert!(
            error.message.starts_with("[ is not supported yet"),
            "{text}: {error}"
        );
        let bracket = text.find('[').unwrap();
        assert_eq!(error.offset, bracket, "{text}: {error}");
    }
    for text in [
        "UNWIND $rows AS row RETURN row.names[0]",
        "UNWIND $rows AS row UNWIND $is AS i RETURN row.names[i], $xs[row.i]",
        "UNWIND $rows AS row MATCH (n:NPC) SET n.name = row.names[row.i]",
    ] {
        let parsed = kala_cypher::parse_statement(text);
        assert!(parsed.is_ok(), "{text}: {:?}", parsed.err());
    }
}

#[test]
fn a_row_same_tick_conflict_names_the_entity_tick_entry_and_correction() {
    let mut w = World::in_memory(Schema::new().node_type("NPC")).unwrap();
    let report = kala_datalog::apply::execute(
        &mut w,
        &kala_datalog::parse_write(
            r#"[[:create :NPC :rook] [:assert :rook :name "first" :at 17]]"#,
        )
        .unwrap(),
        None,
    )
    .unwrap();
    let entry = report.entries.last().unwrap().0;
    let before = w.latest_tx();
    let mut p = QueryParams::new();
    let rows = ["wren", "rook"]
        .map(|handle| {
            BTreeMap::from([
                ("handle".into(), Value::Str(handle.into()).into()),
                ("name".into(), Value::Str("second".into()).into()),
                ("tick".into(), Value::I64(17).into()),
            ])
        })
        .into_iter()
        .collect();
    p.insert_rows("rows".into(), rows).unwrap();
    let error = write(&mut w, MERGE, &p).unwrap_err().to_string();
    for part in [
        "row 1: ",
        "same-tick conflict",
        "rook",
        "\"name\"",
        "at tick 17",
        &format!("entry#{entry}"),
        &format!("[:correct {entry} :delete]"),
    ] {
        assert!(error.contains(part), "missing {part:?}: {error}");
    }
    assert_eq!(w.latest_tx(), before);
}

#[test]
fn a_row_field_compared_with_a_ref_attribute_is_typed_as_an_entity() {
    use kala_query::ParamKind;
    let w = kala_fixture::load_fixture(include_str!("../../kala-core/tests/fixtures/varrow.yaml"))
        .unwrap();
    for text in [
        "UNWIND $rows AS row MATCH (n:CHARACTER) WHERE n.located_in = row.place AND n.name = row.name RETURN n",
        "UNWIND $rows AS row MATCH (n:CHARACTER {located_in: row.place, name: row.name}) RETURN n",
    ] {
        assert_eq!(
            kala_cypher::prepare(&w, text).unwrap().params,
            [(
                "rows".to_owned(),
                ParamKind::Unwind(vec![("place".into(), ParamKind::Entity)])
            )],
            "{text}"
        );
    }
    let error = kala_cypher::prepare(
        &w,
        "UNWIND $rows AS row MATCH (n:CHARACTER {located_in: row.x}) WHERE n.name = row.x RETURN n",
    )
    .unwrap_err();
    assert_eq!(error.kind, kala_cypher::ErrorKind::Type, "{error}");
    assert!(error.message.contains("row field `x` of $rows"), "{error}");

    // The write clauses cannot use the same field as a handle to create or
    // as the value of a string attribute.
    for text in [
        "UNWIND $rows AS row MATCH (p {located_in: row.x}) MERGE (n:CHARACTER {kala_handle: row.x})",
        "UNWIND $rows AS row MATCH (p {located_in: row.x}) SET p.name = row.x",
    ] {
        let kala_cypher::ast::Statement::Write(stmt) = kala_cypher::parse_statement(text).unwrap()
        else {
            panic!("expected write");
        };
        let error = kala_cypher::write::compile(&w, &stmt).err().unwrap();
        assert!(
            error.to_string().contains("row field `x` of $rows"),
            "{text}: {error}"
        );
    }
}

fn rows_of(fields: &[(&str, Vec<String>)]) -> QueryParams {
    let n = fields[0].1.len();
    let rows = (0..n)
        .map(|i| {
            fields
                .iter()
                .map(|(key, column)| ((*key).to_owned(), Value::Str(column[i].clone()).into()))
                .collect::<BTreeMap<String, Datum>>()
        })
        .collect();
    let mut p = QueryParams::new();
    p.insert_rows("rows".into(), rows).unwrap();
    p
}

#[test]
fn a_row_field_handle_seeks_its_node_instead_of_scanning_every_node() {
    let mut w = World::in_memory(Schema::new().node_type("NPC")).unwrap();
    // More nodes than 40 rows could scan under the 100,000-row limit.
    for chunk in 0..31 {
        let ops: String = (0..100)
            .map(|i| format!("[:create :NPC :npc_{}]", chunk * 100 + i))
            .collect();
        kala_datalog::apply::execute(
            &mut w,
            &kala_datalog::parse_write(&format!("[{ops}]")).unwrap(),
            None,
        )
        .unwrap();
    }
    let explain = |text: &str| {
        kala_cypher::prepare(&w, text)
            .unwrap_or_else(|e| panic!("{text}: {e}"))
            .plan
            .explain(&w)
    };
    let one = explain("UNWIND $rows AS row MATCH (n {kala_handle: row.h}) RETURN n");
    assert!(one.contains("Row seek ?n by handle"), "{one}");
    assert!(!one.contains("Row nodes"), "{one}");
    let two = explain(
        "UNWIND $rows AS row MATCH (a {kala_handle: row.src}), (b {kala_handle: row.dst}) RETURN a, b",
    );
    assert!(
        two.contains("Row seek ?a by handle") && two.contains("Row seek ?b by handle"),
        "{two}"
    );
    assert!(!two.contains("Row nodes"), "{two}");

    let handles = |from: usize| {
        (0..40)
            .map(|i| format!("npc_{}", from + i))
            .collect::<Vec<_>>()
    };
    let found = kala_query::run_with(
        &w,
        &kala_cypher::prepare(
            &w,
            "UNWIND $rows AS row MATCH (n {kala_handle: row.h}) RETURN n",
        )
        .unwrap()
        .plan,
        &rows_of(&[("h", handles(0))]),
        RunOptions::default(),
    )
    .unwrap()
    .0;
    assert_eq!(found.rows.len(), 40);

    // The loader's edge import, and MERGE by a row's handle.
    let params = rows_of(&[("src", handles(0)), ("dst", handles(1000))]);
    let report = write(
        &mut w,
        "UNWIND $rows AS row MATCH (a {kala_handle: row.src}), (b {kala_handle: row.dst}) CREATE (a)-[:knows]->(b) AT TICK 5",
        &params,
    )
    .unwrap();
    assert_eq!(report.changed, 40);
    let (a, b) = (
        w.entity_by_handle("npc_39").unwrap(),
        w.entity_by_handle("npc_1039").unwrap(),
    );
    assert_eq!(w.as_of(a, "knows", Tick(5)).unwrap(), [Value::Ref(b)]);
    let merged = write(
        &mut w,
        "UNWIND $rows AS row MERGE (n:NPC {kala_handle: row.src}) SET n.seen = true AT TICK 6",
        &params,
    )
    .unwrap();
    assert_eq!(merged.changed, 40);
}

fn typed_rows(rows: Vec<Vec<(&str, Value)>>) -> QueryParams {
    let rows = rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|(k, v)| (k.to_owned(), Datum::from(v)))
                .collect::<BTreeMap<String, Datum>>()
        })
        .collect();
    let mut p = QueryParams::new();
    p.insert_rows("rows".into(), rows).unwrap();
    p
}

#[test]
fn a_row_error_names_the_input_row_or_says_result_row_when_it_cannot_be_traced() {
    let s = |text: &str| Value::Str(text.into());
    let world = || {
        let mut w = World::in_memory(Schema::new().node_type("NPC")).unwrap();
        kala_datalog::apply::execute(
            &mut w,
            &kala_datalog::parse_write("[[:attribute :name :string] [:create :NPC :rook]]")
                .unwrap(),
            None,
        )
        .unwrap();
        w
    };
    let fails = |text: &str, params: &QueryParams| {
        let mut w = world();
        let before = w.latest_tx();
        let error = write(&mut w, text, params).unwrap_err().to_string();
        assert_eq!(w.latest_tx(), before, "{text}");
        error
    };
    // The MATCH drops input row 0, so result row 1 is input row 2.
    let conflict = typed_rows(vec![
        vec![("h", s("nobody")), ("a", s("x")), ("t", Value::I64(901))],
        vec![("h", s("rook")), ("a", s("y")), ("t", Value::I64(901))],
        vec![("h", s("rook")), ("a", s("z")), ("t", Value::I64(901))],
    ]);
    let by_field =
        "UNWIND $rows AS row MATCH (n {kala_handle: row.h}) SET n.name = row.a AT TICK row.t";
    let error = fails(by_field, &conflict);
    assert!(error.starts_with("row 2: "), "{error}");
    assert!(error.contains("same-tick conflict"), "{error}");

    let tick = typed_rows(vec![
        vec![("h", s("nobody")), ("a", s("x")), ("t", s("never"))],
        vec![("h", s("rook")), ("a", s("y")), ("t", s("soon"))],
    ]);
    let error = fails(by_field, &tick);
    assert!(error.starts_with("row 1: write tick"), "{error}");

    let duplicate = typed_rows(vec![
        vec![("h", s("nobody")), ("new", s("a"))],
        vec![("h", s("rook")), ("new", s("wren"))],
        vec![("h", s("rook")), ("new", s("wren"))],
    ]);
    let error = fails(
        "UNWIND $rows AS row MATCH (n {kala_handle: row.h}) CREATE (:NPC {kala_handle: row.new})",
        &duplicate,
    );
    assert!(error.starts_with("row 2: "), "{error}");

    // A WITH between the source and the writes: the row cannot be traced.
    let error = fails(
        "UNWIND $rows AS row WITH row.h AS h, row.a AS a, row.t AS t MATCH (n {kala_handle: h}) SET n.name = a AT TICK t",
        &conflict,
    );
    assert!(error.starts_with("result row 1: "), "{error}");
    // Two sources: no single input row either.
    let mut two = conflict.clone();
    two.insert("once".into(), Datum::List(vec![Value::I64(0).into()]));
    let error = fails(
        "UNWIND $rows AS row UNWIND $once AS o MATCH (n {kala_handle: row.h}) SET n.name = row.a AT TICK row.t",
        &two,
    );
    assert!(error.starts_with("result row 1: "), "{error}");

    // A list source with nothing after it: the result row is the element.
    let mut lists = QueryParams::new();
    let list = |xs: Vec<Value>| Datum::List(xs.into_iter().map(Datum::from).collect());
    lists.insert(
        "is".into(),
        list(vec![Value::I64(0), Value::I64(1), Value::I64(2)]),
    );
    lists.insert("hs".into(), list(vec![s("wren"), s("rook"), s("rook")]));
    lists.insert("ns".into(), list(vec![s("x"), s("y"), s("z")]));
    lists.insert("ts".into(), list(vec![Value::I64(901); 3]));
    let error = fails(
        "UNWIND $is AS i MERGE (n:NPC {kala_handle: $hs[i]}) SET n.name = $ns[i] AT TICK $ts[i]",
        &lists,
    );
    assert!(error.starts_with("row 2: "), "{error}");
    // A list source followed by a MATCH that drops elements is not traced.
    let error = fails(
        "UNWIND $is AS i MATCH (n {kala_handle: $hs[i]}) SET n.name = $ns[i] AT TICK $ts[i]",
        &lists,
    );
    assert!(error.starts_with("result row 1: "), "{error}");
}

#[test]
fn a_write_tick_cannot_read_a_property_of_an_unwound_entity() {
    // `p` is used whole, so it holds values (here: entities), not map rows:
    // `p.age` would be a graph property read choosing the write's tick.
    for text in [
        "UNWIND $ids AS p MATCH (m:NPC) WHERE m.located_in = p SET m.flag = true AT TICK p.age",
        "UNWIND $ids AS p MATCH (m:NPC {located_in: p}) SET m.flag = true AT TICK p.age",
        "UNWIND $ids AS p MATCH (m:NPC) SET m.flag = true AT TICK p.age RETURN p",
        "UNWIND $rows AS row WITH row AS r MATCH (m:NPC) SET m.flag = true AT TICK row.tick",
    ] {
        let error = kala_cypher::parse_statement(text).expect_err(text);
        assert!(
            error.message.contains("AT TICK on a write takes"),
            "{text}: {error}"
        );
        assert_eq!(
            error.offset,
            text.find("p.age").or(text.find("row.tick")).unwrap(),
            "{text}"
        );
    }
    // A real row field still is one.
    kala_cypher::parse_statement(
        "UNWIND $rows AS row MATCH (m:NPC {kala_handle: row.h}) SET m.flag = true AT TICK row.tick",
    )
    .unwrap();
}

#[test]
fn omitted_and_null_write_ticks_use_the_last_match_tick() {
    let mut ticks = Vec::new();
    for read_tick in ["9", "$read_tick"] {
        for write_tick in ["", " AT TICK NULL", " AT TICK row.t"] {
            let mut world = World::in_memory(Schema::new().node_type("NPC")).unwrap();
            world.create_entity("NPC", Some("rook")).unwrap();
            world.create_entity("NPC", Some("wren")).unwrap();
            // Only a NULL the client wrote means "no tick"; see the test of
            // a missing field below.
            let mut params = QueryParams::new();
            params
                .insert_rows(
                    "rows".into(),
                    vec![BTreeMap::from([("t".into(), Datum::Null)])],
                )
                .unwrap();
            if read_tick.starts_with('$') {
                params.insert("read_tick".into(), Value::I64(9).into());
            }
            let text = format!(
                "UNWIND $rows AS row MATCH (a {{kala_handle:'rook'}}) AT TICK 5 MATCH (b {{kala_handle:'wren'}}) AT TICK {read_tick} SET a.score = 1{write_tick}"
            );
            let report = write(&mut world, &text, &params).unwrap();
            assert_eq!(report.changed, 1, "{text}");
            ticks.push(report.ops.last().unwrap().tick);
            let rook = world.entity_by_handle("rook").unwrap();
            assert_eq!(
                world.history(rook, "score").unwrap()[0].tick,
                *ticks.last().unwrap()
            );
        }
    }
    assert_eq!(
        ticks,
        [Tick(9); 6],
        "omitted, NULL and a NULL field for literal then parameter read tick"
    );
}

#[test]
fn every_staging_error_for_a_read_row_keeps_its_message_and_origin() {
    let s = |text: &str| Value::Str(text.into());
    let long = "x".repeat(300);
    let mut missing_prefixes = Vec::new();
    for (text, params, row, reason) in [
        (
            "UNWIND $rows AS row MERGE (n:NPC {kala_handle: row.h})",
            typed_rows(vec![vec![("h", s("wren"))], vec![]]),
            "row 1: ",
            "kala_handle requires a string",
        ),
        (
            "UNWIND $rows AS row MATCH (n {kala_handle: row.h}) SET n.flag = row.v",
            typed_rows(vec![
                vec![("h", s("missing")), ("v", s("bad"))],
                vec![("h", s("rook")), ("v", s("bad"))],
            ]),
            "row 1: ",
            "op 1 (:set): attribute \"flag\" holds Bool values, got a Str value",
        ),
        (
            "UNWIND $rows AS row WITH row.h AS h, row.v AS v MATCH (n {kala_handle:h}) SET n.name = v",
            typed_rows(vec![
                vec![("h", s("rook")), ("v", s("Rook"))],
                vec![("h", s("finch")), ("v", s(&long))],
            ]),
            "result row 1: ",
            "op 2 (:set): invalid value: string of 300 bytes exceeds the 256-byte limit for indexed attributes",
        ),
    ] {
        let mut world = World::in_memory(Schema::new().node_type("NPC")).unwrap();
        let setup = kala_datalog::parse_write(
            "[[:create :NPC :rook] [:create :NPC :finch] [:attribute :flag :bool] [:attribute :name :string]]",
        )
        .unwrap();
        kala_datalog::apply::execute(&mut world, &setup, None).unwrap();
        let before = world.latest_tx();
        let error = write(&mut world, text, &params).unwrap_err().to_string();
        assert!(error.contains(reason), "{text}: {error}");
        assert_eq!(world.latest_tx(), before, "{text}");
        if error != format!("{row}{reason}") {
            missing_prefixes.push((row, error));
        }
    }
    assert!(missing_prefixes.is_empty(), "{missing_prefixes:?}");
}

#[test]
fn map_rows_cannot_group_by_star_but_can_group_by_a_field() {
    let world = World::in_memory(Schema::new()).unwrap();
    let params = typed_rows(vec![vec![("a", Value::I64(1))]; 2]);
    let run = |text| {
        let prepared = kala_cypher::prepare(&world, text).map_err(|err| err.to_string())?;
        kala_query::run_with(&world, &prepared.plan, &params, RunOptions::default())
            .map(|(result, _)| result.rows)
            .map_err(|err| err.to_string())
    };
    let rows = run("UNWIND $rows AS row WITH row.a AS a, count(*) AS c RETURN a, c").unwrap();
    assert_eq!(rows, [vec![Value::I64(1), Value::I64(2)]]);
    let distinct = run("UNWIND $rows AS row WITH DISTINCT * RETURN row.a").unwrap_err();
    assert_eq!(
        run("UNWIND $rows AS row WITH *, count(*) AS c RETURN row.a, c"),
        Err(distinct.clone())
    );
    let error = run("UNWIND $rows AS row RETURN *, count(*) AS c").unwrap_err();
    assert!(
        error.contains(distinct.strip_prefix("type mismatch: ").unwrap()),
        "{error}"
    );
}

#[test]
fn a_bare_trailing_tick_type_error_names_the_parameter_but_allows_null() {
    let mut world = World::in_memory(Schema::new().node_type("NPC")).unwrap();
    world.create_entity("NPC", Some("rook")).unwrap();
    let text = "MATCH (n {kala_handle:'rook'}) SET n.flag = true AT TICK $t";
    let mut params = QueryParams::new();
    params.insert("t".into(), Value::Str("soon".into()).into());
    let error = write(&mut world, text, &params).unwrap_err().to_string();
    assert!(error.contains("parameter $t"), "{error}");
    params.insert("t".into(), Datum::Null);
    assert_eq!(write(&mut world, text, &params).unwrap().changed, 1);
}

#[test]
fn a_write_tick_alias_must_come_from_an_allowed_tick_expression() {
    let mut world = World::in_memory(Schema::new().node_type("NPC")).unwrap();
    let mut params = typed_rows(vec![vec![("tick", Value::I64(i64::MAX))]]);
    params.insert(
        "ticks".into(),
        Datum::List(vec![Value::I64(i64::MIN).into()]),
    );
    params.insert("t".into(), Value::I64(0).into());
    for (text, tick) in [
        (
            "UNWIND $ticks AS t CREATE (:NPC {flag:true}) AT TICK t",
            i64::MIN,
        ),
        (
            "UNWIND $rows AS row WITH row.tick AS t WITH t AS u CREATE (:NPC {flag:true}) AT TICK u",
            i64::MAX,
        ),
        (
            "UNWIND [-1] AS i WITH *, $ticks[0] AS t CREATE (:NPC {flag:true}) AT TICK t",
            i64::MIN,
        ),
        ("WITH $t AS t CREATE (:NPC {flag:true}) AT TICK t", 0),
        ("WITH -1 AS t CREATE (:NPC {flag:true}) AT TICK t", -1),
    ] {
        let report = write(&mut world, text, &params).unwrap();
        assert_eq!(report.ops.last().unwrap().tick, Tick(tick), "{text}");
    }

    let mut accepted = Vec::new();
    for text in [
        "MATCH (n:NPC) WITH n, n.score AS t SET n.flag = true AT TICK t",
        "MATCH (n:NPC) WITH n, n.score AS t WITH n, t AS u SET n.flag = true AT TICK u",
        "MATCH (n:NPC) WITH n, count(*) AS t SET n.flag = true AT TICK t",
        "MATCH (n:NPC) WITH n, size(n.name) AS t SET n.flag = true AT TICK t",
        "MATCH (n:NPC) UNWIND [n.score] AS t SET n.flag = true AT TICK t",
        "MATCH (n:NPC) WITH n, n.score AS t SET n.flag = true AT TICK $ticks[t]",
        "UNWIND $ids AS p MATCH (n:NPC {located_in: p}) WITH n, p.age AS t SET n.flag = true AT TICK t",
    ] {
        match kala_cypher::parse_statement(text) {
            Ok(_) => accepted.push(text),
            Err(error) => {
                assert_eq!(
                    error.kind,
                    kala_cypher::ErrorKind::Syntax,
                    "{text}: {error}"
                );
                assert!(
                    error.message.contains("AT TICK on a write takes"),
                    "{text}: {error}"
                );
                assert_eq!(
                    error.offset,
                    text.rfind("AT TICK ").unwrap() + 8,
                    "{text}: {error}"
                );
            }
        }
    }
    assert!(
        accepted.is_empty(),
        "accepted graph-derived ticks: {accepted:?}"
    );
}

fn weighed() -> World {
    let mut w = World::in_memory(Schema::new().node_type("NPC")).unwrap();
    kala_datalog::apply::execute(
        &mut w,
        &kala_datalog::parse_write(
            "[[:attribute :weight :f64] [:attribute :age :i64] [:create :NPC :rook] [:create :NPC :wren]]",
        )
        .unwrap(),
        None,
    )
    .unwrap();
    w
}

fn weight(w: &World, handle: &str, tick: i64) -> Vec<Value> {
    w.as_of(w.entity_by_handle(handle).unwrap(), "weight", Tick(tick))
        .unwrap()
}

#[test]
fn an_integer_written_to_an_f64_attribute_is_stored_as_that_f64() {
    let f = |x: f64| Value::f64(x).unwrap();
    let mut w = weighed();
    // An integer literal: SET, a CREATE property map, MERGE … ON CREATE SET.
    write(
        &mut w,
        "MATCH (n {kala_handle:'rook'}) SET n.weight = 1 AT TICK 1",
        &QueryParams::new(),
    )
    .unwrap();
    assert_eq!(weight(&w, "rook", 1), [f(1.0)]);
    write(
        &mut w,
        "CREATE (:NPC {kala_handle:'made', weight: 2}) AT TICK 1",
        &QueryParams::new(),
    )
    .unwrap();
    assert_eq!(weight(&w, "made", 1), [f(2.0)]);
    write(
        &mut w,
        "MERGE (n:NPC {kala_handle:'merged'}) ON CREATE SET n.weight = 3 AT TICK 1",
        &QueryParams::new(),
    )
    .unwrap();
    assert_eq!(weight(&w, "merged", 1), [f(3.0)]);

    // A scalar parameter and a list element.
    let mut p = QueryParams::new();
    p.insert("w".into(), Value::I64(4).into());
    p.insert(
        "ws".into(),
        Datum::List(vec![Value::I64(5).into(), Value::I64(6).into()]),
    );
    write(
        &mut w,
        "MATCH (n {kala_handle:'rook'}) SET n.weight = $w AT TICK 2",
        &p,
    )
    .unwrap();
    assert_eq!(weight(&w, "rook", 2), [f(4.0)]);
    write(
        &mut w,
        "MATCH (n {kala_handle:'rook'}) SET n.weight = $ws[1] AT TICK 3",
        &p,
    )
    .unwrap();
    assert_eq!(weight(&w, "rook", 3), [f(6.0)]);

    // A map-row field, with integers and floats mixed in one numeric field.
    let rows = typed_rows(vec![
        vec![("h", Value::Str("rook".into())), ("w", Value::I64(7))],
        vec![("h", Value::Str("wren".into())), ("w", f(2.5))],
    ]);
    write(
        &mut w,
        "UNWIND $rows AS row MATCH (n {kala_handle: row.h}) SET n.weight = row.w AT TICK 4",
        &rows,
    )
    .unwrap();
    assert_eq!(weight(&w, "rook", 4), [f(7.0)]);
    assert_eq!(weight(&w, "wren", 4), [f(2.5)]);

    // An integer an f64 cannot hold exactly stays an error naming the attribute.
    let before = w.latest_tx();
    for n in [(1i64 << 53) + 1, -(1i64 << 53) - 1] {
        let error = write(
            &mut w,
            &format!("MATCH (n {{kala_handle:'rook'}}) SET n.weight = {n} AT TICK 5"),
            &QueryParams::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("\"weight\""), "{error}");
    }
    assert_eq!(w.latest_tx(), before);
    write(
        &mut w,
        &format!(
            "MATCH (n {{kala_handle:'rook'}}) SET n.weight = {} AT TICK 5",
            1i64 << 53
        ),
        &QueryParams::new(),
    )
    .unwrap();

    // Nothing else changes: an undeclared attribute still infers i64, and
    // an i64 attribute still refuses a float.
    write(
        &mut w,
        "MATCH (n {kala_handle:'rook'}) SET n.size = 1 AT TICK 6",
        &QueryParams::new(),
    )
    .unwrap();
    assert_eq!(
        w.attribute("size").unwrap().value_type,
        kala_core::ValueType::I64
    );
    assert!(
        write(
            &mut w,
            "MATCH (n {kala_handle:'rook'}) SET n.age = 1.5 AT TICK 6",
            &QueryParams::new(),
        )
        .is_err()
    );
}

#[test]
fn a_mixed_numeric_field_fails_at_the_row_holding_the_float_where_an_integer_is_required() {
    let f = |x: f64| Value::f64(x).unwrap();
    let s = |text: &str| Value::Str(text.into());
    let rows = typed_rows(vec![
        vec![("h", s("rook")), ("n", Value::I64(1))],
        vec![("h", s("wren")), ("n", f(2.5))],
    ]);
    let mut w = weighed();
    let before = w.latest_tx();
    let error = write(
        &mut w,
        "UNWIND $rows AS row MATCH (m {kala_handle: row.h}) SET m.weight = 1 AT TICK row.n",
        &rows,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.starts_with("row 1: ") && error.contains("field `n`"),
        "{error}"
    );
    let error = write(
        &mut w,
        "UNWIND $rows AS row MATCH (m {kala_handle: row.h}) SET m.age = row.n AT TICK 1",
        &rows,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.starts_with("row 1: ") && error.contains("\"age\""),
        "{error}"
    );
    assert_eq!(w.latest_tx(), before);
    // Any other mix in one field is still refused when the table is built.
    let mut p = QueryParams::new();
    let mixed = [Value::I64(1), s("two")]
        .map(|v| BTreeMap::from([("n".to_owned(), Datum::from(v))]))
        .to_vec();
    let error = p.insert_rows("rows".into(), mixed).unwrap_err().to_string();
    assert!(error.contains("mixed types at row 1 key n"), "{error}");
}

#[test]
fn datalog_and_cypher_store_the_same_bytes_for_an_integer_on_an_f64_attribute() {
    let mut by_cypher = weighed();
    write(
        &mut by_cypher,
        "MATCH (n {kala_handle:'rook'}) SET n.weight = 5 AT TICK 9",
        &QueryParams::new(),
    )
    .unwrap();
    for form in [
        "[:set :rook :weight 5 :at 9]",
        "[:set :rook :weight 5.0 :at 9]",
        "[:assert :rook :weight 5 :at 9]",
    ] {
        let mut by_datalog = weighed();
        kala_datalog::apply::execute(
            &mut by_datalog,
            &kala_datalog::parse_write(form).unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(
            by_datalog.entries().collect::<Vec<_>>(),
            by_cypher.entries().collect::<Vec<_>>(),
            "{form}"
        );
    }
}

/// A write tick that is not there is not "no tick": a misspelled key or a
/// tick list shorter than the rows would put the write at the default tick
/// without a word. Only a NULL the client wrote falls back.
#[test]
fn a_missing_write_tick_is_an_error_and_only_a_written_null_falls_back() {
    let s = |text: &str| Value::Str(text.into());
    let world = || {
        let mut w = World::in_memory(Schema::new().node_type("NPC")).unwrap();
        w.create_entity("NPC", Some("rook")).unwrap();
        w.create_entity("NPC", Some("wren")).unwrap();
        w
    };
    let fails = |text: &str, params: &QueryParams| {
        let mut w = world();
        let error = write(&mut w, text, params).expect_err(text).to_string();
        let rook = w.entity_by_handle("rook").unwrap();
        assert!(
            w.history(rook, "score").is_err() || w.history(rook, "score").unwrap().is_empty(),
            "{text}: something was written"
        );
        error
    };
    const FIELD: &str =
        "UNWIND $rows AS row MATCH (a {kala_handle: row.h}) SET a.score = 1 AT TICK row.t";

    // A misspelled key: every row lacks it.
    let error = fails(
        "UNWIND $rows AS row MATCH (a {kala_handle: row.h}) SET a.score = 1 AT TICK row.tik",
        &typed_rows(vec![vec![("h", s("rook")), ("tick", Value::I64(5))]]),
    );
    assert_eq!(
        error,
        "row 0: write tick field `tik` is missing from the row (write NULL for no tick)"
    );
    // One row lacks it; the row is the supplied one although the MATCH drops row 0.
    let error = fails(
        FIELD,
        &typed_rows(vec![
            vec![("h", s("nobody")), ("t", Value::I64(5))],
            vec![("h", s("rook"))],
        ]),
    );
    assert!(
        error.starts_with("row 1: write tick field `t` is missing"),
        "{error}"
    );
    // The only statement shape with no MATCH.
    let error = fails(
        "UNWIND $rows AS row MERGE (n:NPC {kala_handle: row.h}) SET n.score = 1 AT TICK row.t",
        &typed_rows(vec![
            vec![("h", s("rook")), ("t", Value::I64(5))],
            vec![("h", s("wren"))],
        ]),
    );
    assert!(
        error.starts_with("row 1: write tick field `t` is missing"),
        "{error}"
    );

    // A written NULL is "no tick": the default, here the world's latest tick.
    let mut params = QueryParams::new();
    params
        .insert_rows(
            "rows".into(),
            vec![BTreeMap::from([
                ("h".into(), Datum::Value(s("rook"))),
                ("t".into(), Datum::Null),
            ])],
        )
        .unwrap();
    let mut w = world();
    let report = write(&mut w, FIELD, &params).unwrap();
    assert_eq!(
        (report.changed, report.ops.last().unwrap().tick),
        (1, Tick(0))
    );

    // A list index: outside the list, or itself NULL, is missing too.
    const INDEXED: &str =
        "UNWIND $is AS i MATCH (a {kala_handle: $hs[i]}) SET a.score = 1 AT TICK $ts[i]";
    let lists = |is: Vec<Datum>, ts: Vec<Datum>| {
        let mut p = QueryParams::new();
        p.insert("is".into(), Datum::List(is));
        p.insert(
            "hs".into(),
            Datum::List(vec![Datum::Value(s("rook")), Datum::Value(s("wren"))]),
        );
        p.insert("ts".into(), Datum::List(ts));
        p
    };
    let i = |n: i64| Datum::Value(Value::I64(n));
    let error = fails(INDEXED, &lists(vec![i(0), i(1)], vec![i(5)]));
    assert_eq!(
        error,
        "result row 1: write tick index is NULL or outside the list `$ts` (write NULL for no tick)"
    );
    let error = fails(
        "UNWIND $is AS i MATCH (a {kala_handle: 'rook'}) SET a.score = 1 AT TICK $ts[i]",
        &lists(vec![i(-3)], vec![i(5), i(6)]),
    );
    assert!(error.contains("outside the list `$ts`"), "{error}");
    // In range, from either end, and a NULL element the client wrote.
    for (is, ts, ticks) in [
        (vec![i(0), i(1)], vec![i(5), i(6)], vec![Tick(5), Tick(6)]),
        (vec![i(-1)], vec![i(5), i(6)], vec![Tick(6)]),
        (
            vec![i(0), i(1)],
            vec![i(5), Datum::Null],
            vec![Tick(5), Tick(0)],
        ),
    ] {
        let mut w = world();
        let report = write(&mut w, INDEXED, &lists(is, ts)).unwrap();
        assert_eq!(
            report.ops.iter().map(|op| op.tick).collect::<Vec<_>>(),
            ticks
        );
    }
    // A literal and a parameter offset.
    let error = fails(
        "MATCH (a {kala_handle: 'rook'}) SET a.score = 1 AT TICK $ts[2]",
        &lists(vec![], vec![i(5)]),
    );
    assert!(error.contains("outside the list `$ts`"), "{error}");
    let mut p = lists(vec![], vec![i(5)]);
    p.insert("n".into(), i(4));
    let error = fails(
        "MATCH (a {kala_handle: 'rook'}) SET a.score = 1 AT TICK $ts[$n]",
        &p,
    );
    assert!(error.contains("outside the list `$ts`"), "{error}");
    // The whole list NULL is a NULL the client wrote.
    let mut p = QueryParams::new();
    p.insert("ts".into(), Datum::Null);
    let mut w = world();
    let report = write(
        &mut w,
        "MATCH (a {kala_handle: 'rook'}) SET a.score = 1 AT TICK $ts[0]",
        &p,
    )
    .unwrap();
    assert_eq!(report.ops.last().unwrap().tick, Tick(0));
}

/// The numbers the READMEs and the guide give for the primitive limit: it
/// is shared by all rows, so it caps rows at 10,000 / primitives per row.
#[test]
fn the_primitive_limit_divides_by_the_primitives_one_row_writes() {
    let sets = (1..=16)
        .map(|i| format!("n.p{i} = row.v"))
        .collect::<Vec<_>>()
        .join(", ");
    for (statement, accepted) in [
        (
            "UNWIND $rows AS row MERGE (n:NPC {kala_handle: row.h}) ON CREATE SET n.name = row.h AT TICK row.tick".to_owned(),
            5_000,
        ),
        (
            format!("UNWIND $rows AS row MERGE (n:NPC {{kala_handle: row.h}}) SET {sets} AT TICK row.tick"),
            588,
        ),
    ] {
        for count in [accepted, accepted + 1] {
            let mut w = World::in_memory(Schema::new().node_type("NPC")).unwrap();
            let rows = (0..count)
                .map(|i| {
                    BTreeMap::from([
                        ("h".to_owned(), Value::Str(format!("n{i}")).into()),
                        ("v".to_owned(), Value::I64(1).into()),
                        ("tick".to_owned(), Value::I64(0).into()),
                    ])
                })
                .collect();
            let mut p = QueryParams::new();
            p.insert_rows("rows".into(), rows).unwrap();
            let outcome = write(&mut w, &statement, &p).map_err(|e| e.to_string());
            if count == accepted {
                outcome.unwrap();
            } else {
                let error = outcome.unwrap_err();
                assert!(
                    error.starts_with(&format!("row {accepted}: "))
                        && error.ends_with("statement exceeds the 10000-primitive write limit"),
                    "{error}"
                );
            }
        }
    }
}

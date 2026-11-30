//! Datalog write parameters preserve the literal form's log representation.
use kala_core::{Schema, Value, World};
use kala_datalog::{apply::execute, parse_write};
use kala_query::Params;

#[test]
fn parameterized_assert_equals_the_literal_log_entries() {
    let world = || {
        let mut w = World::in_memory(Schema::new().node_type("NPC")).unwrap();
        w.create_entity("NPC", Some("rook")).unwrap();
        // A string parameter needs its attribute declared (a string cannot
        // say whether it is a handle or text).
        execute(
            &mut w,
            &parse_write("[:attribute :name :string]").unwrap(),
            None,
        )
        .unwrap();
        w
    };
    let mut literal = world();
    let mut parameterized = world();
    let literal_form = parse_write(r#"[:assert :rook :name "Rook" :at -17]"#).unwrap();
    execute(&mut literal, &literal_form, None).unwrap();
    let params = Params::from([
        ("e".into(), Value::Str("rook".into())),
        ("v".into(), Value::Str("Rook".into())),
        ("t".into(), Value::I64(-17)),
    ]);
    let parsed = kala_datalog::prepare_write_forms("[:assert ?e :name ?v :at ?t]")
        .unwrap()
        .next()
        .unwrap();
    assert!(
        parsed.is_ok(),
        "handle, value, and tick parameters should parse: {:?}",
        parsed.err()
    );
    let form = parsed.unwrap().bind(&parameterized, &params).unwrap();
    execute(&mut parameterized, &form, None).unwrap();
    assert_eq!(
        literal.entries().collect::<Vec<_>>(),
        parameterized.entries().collect::<Vec<_>>()
    );
}

#[test]
fn parameterized_write_structure_is_fixed_by_the_form() {
    for text in [
        "[?verb :NPC :rook]",
        "[:create ?node_type :rook]",
        "[:assert :rook ?attribute 4]",
        "[:assert :rook :name ?v :precision ?precision]",
        "[:attribute ?name :string]",
        "[:attribute :score ?type]",
        "[:world-setting :schema ?mode]",
    ] {
        let result =
            kala_datalog::prepare_write_forms(text).and_then(|mut forms| forms.next().unwrap());
        assert!(
            result.is_err(),
            "accepted a parameter in structural position: {text}"
        );
    }
}

#[test]
fn parameterized_batch_resolves_handles_created_earlier_and_keeps_text_as_data() {
    let mut world = World::in_memory(Schema::new().node_type("NPC")).unwrap();
    let name = "the \"Wren\"]\nsecond line";
    let params = Params::from([
        ("bird".into(), Value::Str("wren".into())),
        ("name".into(), Value::Str(name.into())),
        ("from".into(), Value::I64(i64::MIN)),
        ("to".into(), Value::I64(i64::MAX)),
    ]);
    let source = "[:at ?from [:attribute :name :string] [:create :NPC ?bird] [:assert ?bird :name ?name] [:retract ?bird :name ?name :at ?to]]";
    let template = kala_datalog::prepare_write_forms(source)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let form = template.bind(&world, &params).unwrap();
    execute(&mut world, &form, None).unwrap();
    let e = world.entity_by_handle("wren").unwrap();
    assert_eq!(
        world.as_of(e, "name", kala_core::Tick(i64::MIN)).unwrap(),
        [Value::Str(name.into())]
    );
    assert!(
        world
            .as_of(e, "name", kala_core::Tick(i64::MAX))
            .unwrap()
            .is_empty()
    );
    assert!(
        kala_core::doctor(&world, &Default::default())
            .errors()
            .is_empty()
    );
}

fn apply_params(world: &mut World, text: &str, params: &Params) {
    let template = kala_datalog::prepare_write_forms(text)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let form = template.bind(world, params).unwrap();
    execute(world, &form, None).unwrap();
}

#[test]
fn parameterized_refs_set_members_and_corrected_entry_match_literal_forms() {
    let init = || {
        let mut w = World::in_memory(Schema::new().node_type("NPC")).unwrap();
        for text in [
            "[:attribute :knows :ref :state :many :directed]",
            "[:attribute :alias :string :state :many]",
        ] {
            execute(&mut w, &parse_write(text).unwrap(), None).unwrap();
        }
        w
    };
    let mut literal = init();
    let mut bound = init();
    let setup = "[[:create :NPC :rook] [:create :NPC :wren] [:create :NPC :finch] [:set :rook :alias [\"R\" \"Bird\"] :at 0] [:assert :rook :knows :wren :at -1]]";
    execute(&mut literal, &parse_write(setup).unwrap(), None).unwrap();
    let mut params = Params::from([
        ("a".into(), Value::Str("rook".into())),
        ("b".into(), Value::Str("wren".into())),
        ("c".into(), Value::Str("finch".into())),
        ("alias1".into(), Value::Str("R".into())),
        ("alias2".into(), Value::Str("Bird".into())),
        ("t".into(), Value::I64(-1)),
    ]);
    apply_params(
        &mut bound,
        "[[:create :NPC ?a] [:create :NPC ?b] [:create :NPC ?c] [:set ?a :alias [?alias1 ?alias2] :at 0] [:assert ?a :knows ?b :at ?t]]",
        &params,
    );
    let entry = bound
        .entries()
        .find(|e| {
            matches!(
                e.body,
                kala_core::log::EntryBody::Fact {
                    tick: kala_core::Tick(-1),
                    ..
                }
            )
        })
        .unwrap()
        .id;
    params.insert("entry".into(), Value::I64(i64::try_from(entry.0).unwrap()));
    let literal_correction = format!("[:correct {} :replace :value :finch]", entry.0);
    execute(
        &mut literal,
        &parse_write(&literal_correction).unwrap(),
        None,
    )
    .unwrap();
    apply_params(&mut bound, "[:correct ?entry :replace :value ?c]", &params);
    assert_eq!(
        bound.entries().collect::<Vec<_>>(),
        literal.entries().collect::<Vec<_>>()
    );
}

#[test]
fn every_bound_occurrence_charges_the_form_budget_before_staging() {
    let mut world = World::in_memory(Schema::new().node_type("NPC")).unwrap();
    execute(
        &mut world,
        &parse_write("[:attribute :name :string]").unwrap(),
        None,
    )
    .unwrap();
    let template =
        kala_datalog::prepare_write_forms("[[:assert :rook :name ?v] [:assert :wren :name ?v]]")
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
    let params = Params::from([("v".into(), Value::Str("a".repeat(1024)))]);
    let mut remaining = 1536;
    let error = template
        .bind_with_budget(&world, &params, &mut remaining)
        .unwrap_err();
    assert_eq!(error.kind, kala_datalog::ErrorKind::Limit, "{error}");
}

fn template(text: &str) -> kala_datalog::WriteTemplate {
    kala_datalog::prepare_write_forms(text)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
}

fn two_birds() -> World {
    let mut w = World::in_memory(Schema::new().node_type("NPC")).unwrap();
    execute(
        &mut w,
        &parse_write("[[:create :NPC :rook] [:create :NPC :wren]]").unwrap(),
        None,
    )
    .unwrap();
    w
}

#[test]
fn a_string_parameter_for_an_undeclared_attribute_is_refused_and_writes_nothing() {
    let pair = Params::from([
        ("a".into(), Value::Str("rook".into())),
        ("b".into(), Value::Str("wren".into())),
    ]);
    let mut world = two_birds();
    let before = world.latest_tx();
    for text in [
        "[:assert ?a :friend_of ?b :at 700]",
        "[:set ?a :friend_of ?b :at 700]",
        "[:set ?a :friend_of [?b] :at 700]",
        // The first use decides; a literal after it cannot rescue it.
        "[[:assert ?a :friend_of ?b :at 700] [:assert :rook :friend_of :wren :at 701]]",
    ] {
        // Decided when the operation is staged, on the schema the
        // transaction has by then; the failed form writes nothing.
        let form = template(text).bind(&world, &pair).unwrap();
        let error = execute(&mut world, &form, None).unwrap_err();
        assert!(
            matches!(
                error.cause,
                kala_datalog::apply::Failure::UntypedString { .. }
            ),
            "{text}: {error}"
        );
        let message = error.to_string();
        for part in [
            "?b",
            ":friend_of",
            "[:attribute :friend_of :ref]",
            "[:attribute :friend_of :string]",
        ] {
            assert!(message.contains(part), "{text}: missing {part}: {message}");
        }
        assert!(!message.contains("wren"), "{text}: {message}");
    }
    assert_eq!(world.latest_tx(), before);
    assert!(world.attribute("friend_of").is_none());

    // Numbers and bools say what they are: they infer as a literal would.
    for (attr, value, literal) in [
        ("age", Value::I64(3), "3"),
        ("height", Value::f64(1.5).unwrap(), "1.5"),
        ("tame", Value::Bool(true), "true"),
    ] {
        let (mut bound, mut plain) = (two_birds(), two_birds());
        let params = Params::from([("a".into(), Value::Str("rook".into())), ("v".into(), value)]);
        apply_params(
            &mut bound,
            &format!("[:assert ?a :{attr} ?v :at 1]"),
            &params,
        );
        execute(
            &mut plain,
            &parse_write(&format!("[:assert :rook :{attr} {literal} :at 1]")).unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(
            bound.entries().collect::<Vec<_>>(),
            plain.entries().collect::<Vec<_>>(),
            "{attr}"
        );
    }
}

#[test]
fn a_string_parameter_follows_an_attribute_defined_earlier_in_the_form_or_the_transaction() {
    let pair = Params::from([
        ("a".into(), Value::Str("rook".into())),
        ("b".into(), Value::Str("wren".into())),
    ]);
    // Declared, or first written by a literal, earlier in the same form.
    for (bound_form, literal_form) in [
        (
            "[[:attribute :friend_of :ref] [:assert ?a :friend_of ?b :at 700]]",
            "[[:attribute :friend_of :ref] [:assert :rook :friend_of :wren :at 700]]",
        ),
        (
            "[[:assert :wren :friend_of :rook :at 700] [:assert ?a :friend_of ?b :at 700]]",
            "[[:assert :wren :friend_of :rook :at 700] [:assert :rook :friend_of :wren :at 700]]",
        ),
        (
            "[[:assert :wren :motto \"caw\" :at 700] [:assert ?a :motto ?b :at 700]]",
            "[[:assert :wren :motto \"caw\" :at 700] [:assert :rook :motto \"wren\" :at 700]]",
        ),
    ] {
        let (mut bound, mut plain) = (two_birds(), two_birds());
        apply_params(&mut bound, bound_form, &pair);
        execute(&mut plain, &parse_write(literal_form).unwrap(), None).unwrap();
        assert_eq!(
            bound.entries().collect::<Vec<_>>(),
            plain.entries().collect::<Vec<_>>(),
            "{bound_form}"
        );
    }

    // Declared by an earlier form of the same transaction: the form is bound
    // against the transaction's own view, just before it is staged.
    let (mut bound, mut plain) = (two_birds(), two_birds());
    {
        let mut tx = bound.begin();
        kala_datalog::apply::stage(
            &mut tx,
            &parse_write("[[:attribute :friend_of :ref] [:attribute :weight :f64]]").unwrap(),
            None,
        )
        .unwrap();
        let later =
            template("[[:assert ?a :friend_of ?b :at 700] [:assert ?a :weight ?w :at 700]]");
        let mut kinds_seen = Vec::new();
        let params = later
            .bind_parameters(
                tx.base_world(),
                |kinds| {
                    kinds_seen.extend(kinds.iter().cloned());
                    Ok::<_, kala_datalog::DatalogError>(kala_query::QueryParams::from(
                        Params::from([
                            ("a".into(), Value::Str("rook".into())),
                            ("b".into(), Value::Str("wren".into())),
                            ("w".into(), Value::f64(80.0).unwrap()),
                        ]),
                    ))
                },
                |e| e,
            )
            .unwrap();
        assert!(
            kinds_seen.contains(&(
                "w".to_owned(),
                kala_datalog::ParamKind::Value(kala_core::ValueType::F64)
            )),
            "{kinds_seen:?}"
        );
        let form = later.bind(tx.base_world(), &params).unwrap();
        kala_datalog::apply::stage(&mut tx, &form, None).unwrap();
        tx.commit().unwrap();
    }
    execute(
        &mut plain,
        &parse_write(
            "[[:attribute :friend_of :ref] [:attribute :weight :f64] [:assert :rook :friend_of :wren :at 700] [:assert :rook :weight 80.0 :at 700]]",
        )
        .unwrap(),
        None,
    )
    .unwrap();
    assert_eq!(
        bound.entries().collect::<Vec<_>>(),
        plain.entries().collect::<Vec<_>>()
    );
}

#[test]
fn an_earlier_op_that_declares_nothing_does_not_type_a_string_parameter() {
    let params = Params::from([
        ("a".into(), Value::Str("rook".into())),
        ("n".into(), Value::I64(3)),
    ]);
    // A retract of an undeclared attribute is a "0 changed" no-op and an
    // empty :set of one is an error: neither defines `:pal`.
    for text in [
        "[[:retract :rook :pal :wren :at 900] [:assert :wren :pal ?a :at 900]]",
        "[[:retract :rook :pal \"wren\" :at 900] [:assert :wren :pal ?a :at 900]]",
        "[[:retract :rook :pal ?n :at 900] [:assert :wren :pal ?a :at 900]]",
        "[[:set :rook :pal [] :at 900] [:assert :wren :pal ?a :at 900]]",
    ] {
        let mut world = two_birds();
        let before = world.latest_tx();
        let form = template(text).bind(&world, &params);
        let error = match form {
            Ok(form) => execute(&mut world, &form, None).unwrap_err().to_string(),
            Err(e) => e.to_string(),
        };
        assert_eq!(world.latest_tx(), before, "{text}");
        assert!(world.attribute("pal").is_none(), "{text}");
        if !text.contains(":set") {
            for part in ["op 2 (:assert)", "?a", ":pal", "[:attribute :pal :ref]"] {
                assert!(error.contains(part), "{text}: missing {part}: {error}");
            }
        }
    }
    // An op of the same vector that really declared it does type the string.
    for (text, expected) in [
        (
            "[[:assert :rook :pal :wren :at 900] [:assert :wren :pal ?a :at 900]]",
            Value::Ref(two_birds().entity_by_handle("rook").unwrap()),
        ),
        (
            "[[:set :rook :pal [\"x\"] :at 900] [:assert :wren :pal ?a :at 900]]",
            Value::Str("rook".into()),
        ),
        (
            "[[:attribute :pal :string] [:retract :rook :pal \"x\" :at 900] [:assert :wren :pal ?a :at 900]]",
            Value::Str("rook".into()),
        ),
    ] {
        let mut world = two_birds();
        apply_params(&mut world, text, &params);
        let wren = world.entity_by_handle("wren").unwrap();
        assert_eq!(
            world.as_of(wren, "pal", kala_core::Tick(900)).unwrap(),
            [expected],
            "{text}"
        );
    }
}

#[test]
fn integer_parameter_follows_a_float_attribute_inferred_in_the_same_form() {
    let mut bound = two_birds();
    let mut plain = two_birds();
    let params = Params::from([
        ("who".into(), Value::Str("rook".into())),
        ("f".into(), Value::I64(2)),
    ]);
    let form = template("[[:assert :rook :w 1.5 :at 5] [:assert ?who :w ?f :at 6]]")
        .bind(&bound, &params)
        .unwrap();
    let result = execute(&mut bound, &form, None);
    assert!(
        result.is_ok(),
        "exact integer should stage as f64: {result:?}"
    );

    execute(
        &mut plain,
        &parse_write("[[:assert :rook :w 1.5 :at 5] [:assert :rook :w 2.0 :at 6]]").unwrap(),
        None,
    )
    .unwrap();
    assert_eq!(
        bound.entries().collect::<Vec<_>>(),
        plain.entries().collect::<Vec<_>>()
    );
}

#[test]
fn negative_entry_parameter_points_to_the_correction_target() {
    let world = two_birds();
    let params = Params::from([
        ("e".into(), Value::I64(-3)),
        ("v".into(), Value::Str("Zed".into())),
    ]);
    let error = template("[:correct ?e :replace :value ?v]")
        .bind(&world, &params)
        .unwrap_err();
    assert_eq!(error.kind, kala_datalog::ErrorKind::TypeMismatch);
    let message = error.to_string();
    assert!(
        message.starts_with("line 1, column 11: ") && message.contains("?e"),
        "{message}"
    );
}

#[test]
fn a_parameterized_retract_of_an_undeclared_attribute_is_the_literal_no_op() {
    let params = Params::from([
        ("who".into(), Value::Str("rook".into())),
        ("v".into(), Value::Str("abc".into())),
    ]);
    let (mut bound, mut plain) = (two_birds(), two_birds());
    let form = template("[:retract ?who :nothere ?v :at 5]")
        .bind(&bound, &params)
        .unwrap();
    let report = execute(&mut bound, &form, None).unwrap();
    let literal = execute(
        &mut plain,
        &parse_write("[:retract :rook :nothere \"abc\" :at 5]").unwrap(),
        None,
    )
    .unwrap();
    assert_eq!((report.changed, report.declared), (0, 0));
    assert_eq!(report.changed, literal.changed);
    assert!(bound.attribute("nothere").is_none());
    assert_eq!(
        bound.entries().collect::<Vec<_>>(),
        plain.entries().collect::<Vec<_>>()
    );
}

#[test]
fn an_undefined_id_is_reported_as_the_author_wrote_it() {
    // The ID token, and a parameter a transport resolved from ID syntax
    // (CLI text), for an ID nothing defines.
    let undefined = two_birds().parse_id("NPC#99").unwrap();
    for (text, who) in [
        (
            "[[:attribute :knows :ref] [:assert :rook :knows [:id \"NPC#99\"] :at 1]]",
            Value::Str(String::new()),
        ),
        (
            "[:assert [:id \"NPC#99\"] :age 3 :at 1]",
            Value::Str(String::new()),
        ),
        (
            "[[:attribute :knows :ref] [:assert :rook :knows ?who :at 1]]",
            Value::Ref(undefined),
        ),
        ("[:assert ?who :age 3 :at 1]", Value::Ref(undefined)),
        (
            "[[:attribute :knows :ref] [:assert :rook :knows :wren :at 1] [:assert [?who :knows :wren] :age 3 :at 1]]",
            Value::Ref(undefined),
        ),
    ] {
        let mut world = two_birds();
        let params = Params::from([("who".into(), who)]);
        let form = template(text).bind(&world, &params).unwrap();
        let error = execute(&mut world, &form, None).unwrap_err().to_string();
        assert!(
            error.ends_with("unknown entity `NPC#99`"),
            "{text}: {error}"
        );
        assert!(!error.contains("EntityId("), "{text}: {error}");
    }
    // A string parameter is a handle, only: an ID's text is a handle nobody
    // holds, also for an ID that is defined.
    for id in ["NPC#99", "NPC#1"] {
        let mut world = two_birds();
        let params = Params::from([("who".into(), Value::Str(id.into()))]);
        let form = template("[:assert ?who :age 3 :at 1]")
            .bind(&world, &params)
            .unwrap();
        let error = execute(&mut world, &form, None).unwrap_err().to_string();
        assert!(
            error.ends_with(&format!("unknown entity `:{id}`")),
            "{error}"
        );
    }
    // An ID supplied resolved names its entity.
    let mut world = two_birds();
    let rook = world.entity_by_handle("rook").unwrap();
    let params = Params::from([("who".into(), Value::Ref(rook))]);
    let form = template("[:assert ?who :age 3 :at 1]")
        .bind(&world, &params)
        .unwrap();
    execute(&mut world, &form, None).unwrap();
    assert_eq!(
        world.as_of(rook, "age", kala_core::Tick(1)).unwrap(),
        [Value::I64(3)]
    );
    // An ID this transaction defined itself is known.
    let mut world = two_birds();
    let next = world.format_id(world.entity_by_handle("wren").unwrap());
    let next = format!(
        "NPC#{}",
        next.rsplit('#').next().unwrap().parse::<u64>().unwrap() + 1
    );
    let form = parse_write(&format!(
        "[[:create :NPC :finch] [:assert [:id \"{next}\"] :age 3 :at 1]]"
    ))
    .unwrap();
    assert_eq!(execute(&mut world, &form, None).unwrap().changed, 1);
}

/// Bind `text` as a transport does: the kinds the template asks for, then
/// the typed values. Returns the kinds and the outcome of executing it.
fn kinds_and_outcome(
    world: &mut World,
    text: &str,
    params: &Params,
) -> (
    Vec<(String, kala_datalog::ParamKind)>,
    Result<usize, String>,
) {
    let t = template(text);
    let mut kinds_seen = Vec::new();
    let bound = t.bind_parameters(
        world,
        |kinds| {
            kinds_seen = kinds.to_vec();
            Ok::<_, kala_datalog::DatalogError>(kala_query::QueryParams::from(params.clone()))
        },
        |e| e,
    );
    let outcome = bound
        .and_then(|p| t.bind(world, &p))
        .map_err(|e| e.to_string())
        .and_then(|form| {
            execute(world, &form, None)
                .map(|report| report.changed)
                .map_err(|e| e.to_string())
        });
    (kinds_seen, outcome)
}

fn tamed() -> World {
    let mut w = two_birds();
    execute(
        &mut w,
        &parse_write(
            "[[:attribute :tame :bool] [:attribute :w :f64] [:assert :rook :tame true :at 1]]",
        )
        .unwrap(),
        None,
    )
    .unwrap();
    w
}

#[test]
fn a_parameter_follows_a_schema_change_made_earlier_in_the_same_form() {
    use kala_core::ValueType;
    use kala_datalog::ParamKind;
    let kind_of = |kinds: &[(String, ParamKind)], name: &str| {
        kinds.iter().find(|(n, _)| n == name).unwrap().1.clone()
    };
    let v = |value: Value| Params::from([("v".into(), value)]);
    // Migrated to string: the parameter is text, not the old bool.
    let mut w = tamed();
    let (kinds, outcome) = kinds_and_outcome(
        &mut w,
        "[[:migrate :tame :string] [:assert :wren :tame ?v :at 5]]",
        &v(Value::Str("yes".into())),
    );
    assert_eq!(kind_of(&kinds, "v"), ParamKind::Value(ValueType::Str));
    outcome.unwrap();
    let wren = w.entity_by_handle("wren").unwrap();
    assert_eq!(
        w.as_of(wren, "tame", kala_core::Tick(5)).unwrap(),
        [Value::Str("yes".into())]
    );
    // Renamed: the new name has the old type.
    let mut w = tamed();
    let (kinds, outcome) = kinds_and_outcome(
        &mut w,
        "[[:rename :tame :docile] [:assert :wren :docile ?v :at 5]]",
        &v(Value::Bool(true)),
    );
    assert_eq!(kind_of(&kinds, "v"), ParamKind::Value(ValueType::Bool));
    outcome.unwrap();
    // The old name, declared again with another type, has that type.
    let mut w = tamed();
    let (kinds, outcome) = kinds_and_outcome(
        &mut w,
        "[[:rename :tame :docile] [:attribute :tame :string] [:assert :wren :tame ?v :at 5]]",
        &v(Value::Str("very".into())),
    );
    assert_eq!(kind_of(&kinds, "v"), ParamKind::Value(ValueType::Str));
    outcome.unwrap();
    // The old name, free again and not declared: decided when staged.
    let mut w = tamed();
    let (kinds, outcome) = kinds_and_outcome(
        &mut w,
        "[[:rename :tame :docile] [:assert :wren :tame ?v :at 5]]",
        &v(Value::I64(3)),
    );
    assert_eq!(kind_of(&kinds, "v"), ParamKind::Scalar);
    outcome.unwrap();
    assert_eq!(w.attribute("tame").unwrap().value_type, ValueType::I64);
}

#[test]
fn one_integer_parameter_serves_as_tick_and_as_i64_and_f64_value() {
    use kala_datalog::ParamKind;
    let params = Params::from([
        ("e".into(), Value::Str("wren".into())),
        ("t".into(), Value::I64(5)),
    ]);
    let (mut bound, mut plain) = (tamed(), tamed());
    let (kinds, outcome) = kinds_and_outcome(
        &mut bound,
        "[[:assert ?e :w ?t :at ?t] [:assert ?e :age ?t]]",
        &params,
    );
    assert_eq!(
        kinds.iter().find(|(n, _)| n == "t").unwrap().1,
        ParamKind::Tick,
        "an integer kind, so a float is refused at binding by name"
    );
    outcome.unwrap();
    execute(
        &mut plain,
        &parse_write("[[:assert :wren :w 5 :at 5] [:assert :wren :age 5]]").unwrap(),
        None,
    )
    .unwrap();
    assert_eq!(
        bound.entries().collect::<Vec<_>>(),
        plain.entries().collect::<Vec<_>>()
    );
    // Without a tick or i64 use, an f64 position alone keeps its kind.
    let (kinds, _) = kinds_and_outcome(&mut tamed(), "[:assert ?e :w ?t :at 5]", &params);
    assert_eq!(
        kinds.iter().find(|(n, _)| n == "t").unwrap().1,
        ParamKind::Value(kala_core::ValueType::F64)
    );
}

#[test]
fn bind_errors_are_located_and_a_conflict_names_the_parameter_and_both_kinds() {
    let mut w = tamed();
    let text = "[:assert :rook :tame true :at 2]\n  [:correct ?n :delete]";
    let t = kala_datalog::prepare_write_forms(text)
        .unwrap()
        .nth(1)
        .unwrap()
        .unwrap();
    let error = t
        .bind(&w, &Params::from([("n".into(), Value::I64(-3))]))
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "line 2, column 13: write parameter ?n requires a non-negative entry number"
    );
    let missing = t.bind(&w, &Params::new()).unwrap_err().to_string();
    assert!(missing.starts_with("line 2, column 13: "), "{missing}");
    let (_, outcome) = kinds_and_outcome(
        &mut w,
        "[[:assert :wren :tame ?x :at 2] [:assert ?x :age 3 :at ?x]]",
        &Params::from([("x".into(), Value::I64(1))]),
    );
    let conflict = outcome.unwrap_err();
    assert!(conflict.starts_with("line 1, column "), "{conflict}");
    for part in ["?x", "a bool", "an entity"] {
        assert!(conflict.contains(part), "missing {part}: {conflict}");
    }
}

#[test]
fn a_correction_replacing_an_f64_value_with_an_integer_stores_that_f64() {
    let weigh = || {
        let mut w = tamed();
        let report = execute(
            &mut w,
            &parse_write("[:assert :wren :w 1.5 :at 3]").unwrap(),
            None,
        )
        .unwrap();
        (w, report.entries[0])
    };
    let held = |w: &World| {
        w.as_of(w.entity_by_handle("wren").unwrap(), "w", kala_core::Tick(3))
            .unwrap()
    };
    // A literal, as a parameter already did.
    let (mut literal, entry) = weigh();
    execute(
        &mut literal,
        &parse_write(&format!("[:correct {} :replace :value 4]", entry.0)).unwrap(),
        None,
    )
    .unwrap();
    assert_eq!(held(&literal), [Value::f64(4.0).unwrap()]);
    let (mut bound, entry) = weigh();
    let params = Params::from([
        ("n".into(), Value::I64(i64::try_from(entry.0).unwrap())),
        ("v".into(), Value::f64(4.0).unwrap()),
    ]);
    apply_params(&mut bound, "[:correct ?n :replace :value ?v]", &params);
    assert_eq!(
        bound.entries().collect::<Vec<_>>(),
        literal.entries().collect::<Vec<_>>()
    );
    // The native API agrees: the rule lives where the stored type is known.
    let (mut native, entry) = weigh();
    let mut tx = native.begin();
    tx.correct(
        entry,
        kala_core::Correction::Replace {
            value: Some(Value::I64(4)),
            tick: None,
            op: None,
            precision: None,
        },
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(held(&native), [Value::f64(4.0).unwrap()]);
    // An integer an f64 cannot hold exactly is still the type error.
    let (mut w, entry) = weigh();
    let error = execute(
        &mut w,
        &parse_write(&format!(
            "[:correct {} :replace :value {}]",
            entry.0,
            (1i64 << 53) + 1
        ))
        .unwrap(),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("\"w\""), "{error}");
    assert_eq!(held(&w), [Value::f64(1.5).unwrap()]);
}

use kala_core::{Direction, Tick, Value, World};
use kala_datalog::{apply::execute, parse_write};
use kala_fixture::load_fixture_to;

const SCHEMA: &str = "
schema:
  node_types: [PERSON]
  attributes:
    - {name: friend, type: ref, cardinality: many, direction: bidirectional}
entities:
  PERSON: [a, e]
";

fn write(w: &mut World, form: &str) -> kala_core::write::WriteReport {
    execute(w, &parse_write(form).unwrap(), None).unwrap()
}

#[test]
fn inferred_friendship_and_its_later_boundary_survive_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut w = load_fixture_to(SCHEMA, &path).unwrap();
    let a = w.entity_by_handle("a").unwrap();
    let e = w.entity_by_handle("e").unwrap();
    let original = write(&mut w, "[:assert :a :friend :e :at 58]").tx.unwrap();
    assert_eq!(write(&mut w, "[:retract :a :friend :e :at 55]").changed, 0);
    let breakup = write(&mut w, "[:retract :e :friend :a :at 55 :unknown-start]");
    let inferred = breakup.tx.unwrap();
    assert_eq!(breakup.changed, 2);
    assert_eq!(breakup.entries.len(), 2);
    assert_eq!(
        write(&mut w, "[:retract :a :friend :e :at 55 :unknown-start]").changed,
        0
    );
    w.checkpoint().unwrap();
    let refined = write(
        &mut w,
        &format!("[:correct {} :replace :at 10]", breakup.entries[0].0),
    )
    .tx
    .unwrap();
    let replay = dir.path().join("replay.kala");
    std::fs::copy(&path, &replay).unwrap();
    for world in [
        &w,
        &World::open_read_only(&path).unwrap(),
        &World::open_read_only(&replay).unwrap(),
    ] {
        for (canon, start, interval) in [
            (original, None, "{[58, ∞)}"),
            (inferred, Some(i64::MIN), "{(-∞, 55), [58, ∞)}"),
            (refined, Some(10), "{[10, 55), [58, ∞)}"),
        ] {
            let view = world.at_canon(canon);
            let set = view.holds_during(a, "friend", &Value::Ref(e)).unwrap();
            assert_eq!(set.to_string(), interval);
            for pattern in [":a :friend :e", ":a :friend ?v", "?e :friend ?v"] {
                let q = format!(
                    "[:find ?i :canon {} :where (during [{pattern}] ?i)]",
                    canon.0
                );
                let plan = kala_datalog::prepare(world, &q).unwrap().plan;
                let result = kala_query::run(
                    world,
                    &plan,
                    &kala_query::Params::default(),
                    &kala_query::Limits::default(),
                )
                .unwrap();
                assert_eq!(
                    result.rows,
                    vec![vec![kala_query::Datum::Intervals(set.clone())]]
                );
            }
            for tick in [i64::MIN, 9, 10, 54, 55, 57, 58, 70] {
                let held = tick >= 58 || start.is_some_and(|s| s <= tick && tick < 55);
                assert_eq!(set.contains(Tick(tick)), held);
                assert_eq!(
                    view.as_of_value(a, "friend", &Value::Ref(e), Tick(tick))
                        .unwrap(),
                    held
                );
                assert_eq!(
                    !view
                        .neighbors(e, "friend", Direction::Both, Tick(tick))
                        .unwrap()
                        .is_empty(),
                    held
                );
            }
        }
    }
}

#[test]
fn a_known_start_including_the_first_signed_tick_stays_known() {
    let mut w = kala_fixture::load_fixture(SCHEMA).unwrap();
    let a = w.entity_by_handle("a").unwrap();
    let e = w.entity_by_handle("e").unwrap();
    write(&mut w, &format!("[:assert :a :friend :e :at {}]", i64::MIN));
    let ended = write(&mut w, "[:retract :a :friend :e :at -10 :unknown-start]");
    assert_eq!(ended.changed, 1);
    let set = w.holds_during(a, "friend", &Value::Ref(e)).unwrap();
    assert_eq!(
        set.bounds().collect::<Vec<_>>(),
        [(Some(Tick(i64::MIN)), Some(Tick(-10)))]
    );
    assert_eq!(
        write(&mut w, "[:retract :a :friend :e :at 20 :unknown-start]").changed,
        0
    );
}

#[test]
fn a_failed_form_cannot_leave_an_inferred_start_behind() {
    let mut w = kala_fixture::load_fixture(SCHEMA).unwrap();
    let before = w.latest_tx();
    let form = parse_write(
        "[[:retract :a :friend :e :at 55 :unknown-start] [:assert :a :friend :e :at 55]]",
    )
    .unwrap();
    assert!(execute(&mut w, &form, None).is_err());
    assert_eq!(w.latest_tx(), before);
    let a = w.entity_by_handle("a").unwrap();
    assert!(w.history(a, "friend").unwrap().is_empty());
}

#[test]
fn concurrent_start_is_respected_when_recording_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("concurrent.kala");
    let mut author = load_fixture_to(SCHEMA, &path).unwrap();
    let mut other = World::open(&path).unwrap();
    let end = parse_write("[:retract :e :friend :a :at 55 :unknown-start]").unwrap();
    let mut tx = author.begin();
    kala_datalog::apply::stage(&mut tx, &end, None).unwrap();
    write(&mut other, "[:assert :a :friend :e :at 10]");
    assert!(matches!(tx.commit(), Err(kala_core::Error::Conflict(_))));
    let ended = execute(&mut author, &end, None).unwrap();
    assert_eq!(ended.changed, 1);
    let a = author.entity_by_handle("a").unwrap();
    let e = author.entity_by_handle("e").unwrap();
    assert_eq!(
        author
            .holds_during(a, "friend", &Value::Ref(e))
            .unwrap()
            .to_string(),
        "{[10, 55)}"
    );
}

#[test]
fn resurrection_ends_a_scalar_state_with_an_unknown_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("warrior.kala");
    let mut w = load_fixture_to(SCHEMA, &path).unwrap();
    let old = write(&mut w, r#"[:assert :a :role "zombie warrior" :at 70]"#)
        .tx
        .unwrap();
    write(
        &mut w,
        r#"[:at 50 [:retract :a :life "dead" :unknown-start] [:assert :a :life "undead"]]"#,
    );
    let w = World::open_read_only(&path).unwrap();
    let a = w.entity_by_handle("a").unwrap();
    let dead = Value::Str("dead".into());
    let v = w.at_canon(w.latest_tx());
    assert!(w.at_canon(old).as_of(a, "life", Tick(49)).is_err());
    assert_eq!(
        v.holds_during(a, "life", &dead).unwrap().to_string(),
        "{(-∞, 50)}"
    );
    assert_eq!(v.lookup("life", &dead, Tick(49)).unwrap(), [a]);
    assert_eq!(
        v.as_of(a, "life", Tick(50)).unwrap(),
        [Value::Str("undead".into())]
    );
    assert_eq!(
        v.as_of(a, "role", Tick(70)).unwrap(),
        [Value::Str("zombie warrior".into())]
    );
}

#[test]
fn unknown_start_is_a_retraction_modifier_and_events_cannot_be_ended() {
    for bad in [
        "[:assert :a :dead true :unknown-start]",
        "[:set :a :dead true :unknown-start]",
        "[:retract :a :dead true :unknown-start :unknown-start]",
    ] {
        assert!(parse_write(bad).is_err(), "{bad}");
    }
    let mut w = kala_fixture::load_fixture(SCHEMA).unwrap();
    write(&mut w, "[:attribute :resurrected :bool :event]");
    let before = w.latest_tx();
    let form = parse_write("[:retract :a :resurrected true :unknown-start :at 50]").unwrap();
    assert!(execute(&mut w, &form, None).is_err());
    assert_eq!(before, w.latest_tx());
}

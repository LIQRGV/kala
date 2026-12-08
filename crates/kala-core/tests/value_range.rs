use kala_core::{
    AttrDef, Cardinality, Correction, Kind, Schema, Tick, Value, ValueType, WorkMeter, World,
};
use std::ops::Bound::{Excluded, Included, Unbounded};

#[test]
fn range_bounds_and_visibility_agree_with_attribute_scan() {
    let mut w = World::in_memory(Schema::new().node_type("P").attribute(AttrDef::new(
        "date",
        ValueType::I64,
        Kind::State,
        Cardinality::Many,
    )))
    .unwrap();
    let a = w.create_entity("P", None).unwrap();
    let b = w.create_entity("P", None).unwrap();
    let orig = w
        .assert(a, "date", Value::I64(-4), Some(Tick(-10)))
        .unwrap()
        .entries[0];
    w.assert(a, "date", Value::I64(5), Some(Tick(1))).unwrap();
    w.assert(b, "date", Value::I64(5), Some(Tick(2))).unwrap();
    let old = w.latest_tx();
    w.retract(b, "date", Value::I64(5), Some(Tick(4))).unwrap();
    w.correct(
        orig,
        Correction::Replace {
            value: Some(Value::I64(50)),
            tick: None,
            op: None,
            precision: None,
        },
    )
    .unwrap();
    for canon in [old, w.latest_tx()] {
        let v = w.at_canon(canon);
        for t in [-11, 0, 2, 4, 50].map(Tick) {
            let five = Value::I64(5);
            for lo in [Unbounded, Included(&five), Excluded(&five)] {
                for hi in [Unbounded, Included(&five), Excluded(&five)] {
                    let mut expected = v
                        .attr_scan("date", t)
                        .unwrap()
                        .into_iter()
                        .filter(|(_, x)| std::ops::RangeBounds::contains(&(lo, hi), x))
                        .map(|(e, _)| e)
                        .collect::<Vec<_>>();
                    expected.dedup();
                    assert_eq!(v.lookup_range("date", lo, hi, t).unwrap(), expected);
                }
            }
        }
        assert!(
            v.metered(&WorkMeter::bounded(1, None))
                .lookup_range("date", Unbounded, Unbounded, Tick(5))
                .is_err()
        );
    }
}

#[test]
fn string_bounds_keep_prefixes_and_embedded_nuls_distinct_on_reopen() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("strings.kala");
    let mut w = World::create(
        &path,
        Schema::new().node_type("N").attribute(AttrDef::new(
            "name",
            ValueType::Str,
            Kind::State,
            Cardinality::One,
        )),
    )
    .unwrap();
    let mut ids = vec![];
    for s in ["a", "a\0", "aa", "b"] {
        let id = w.create_entity("N", None).unwrap();
        ids.push(id);
        w.assert(id, "name", Value::Str(s.into()), Some(Tick(0)))
            .unwrap();
    }
    w.checkpoint().unwrap();
    drop(w);
    let mut w = World::open(&path).unwrap();
    w.retract(ids[2], "name", Value::Str("aa".into()), Some(Tick(1)))
        .unwrap();
    let v = w.at_canon(w.latest_tx());
    assert_eq!(
        v.lookup_range(
            "name",
            Excluded(&Value::Str("a".into())),
            Excluded(&Value::Str("b".into())),
            Tick(1)
        )
        .unwrap(),
        [ids[1]]
    );
}

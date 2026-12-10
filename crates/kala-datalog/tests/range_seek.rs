//! A comparison against a constant, placed right after the scan binding its
//! variable, reads the value index instead of the whole attribute.
//!
//! Every indexed attribute here has an unindexed twin holding the same
//! facts. The twin can only be scanned, so it is the oracle: both must
//! return the same rows at every tick and canon.

use kala_core::*;
use kala_datalog::prepare;
use kala_query::{Datum, Params, RunOptions, run_with};

const PEOPLE: i64 = 400;

fn schema() -> Schema {
    let one = |name: &str, ty| AttrDef::new(name, ty, Kind::State, Cardinality::One);
    let many = |name: &str, ty| AttrDef::new(name, ty, Kind::State, Cardinality::Many);
    Schema::new()
        .node_type("CHARACTER")
        .attribute(one("date", ValueType::I64))
        .attribute(one("date_plain", ValueType::I64).unindexed())
        .attribute(many("score", ValueType::F64))
        .attribute(many("score_plain", ValueType::F64).unindexed())
        .attribute(one("name", ValueType::Str))
        .attribute(one("name_plain", ValueType::Str).unindexed())
}

struct Fixture {
    w: World,
    /// The canon before the corrections.
    older: TxId,
}

/// 400 people. Person `i` has date `i` from tick 0; every seventh moves to
/// `i + 1000` at tick 50; every eleventh loses the date at tick 80. Then,
/// in later transactions, the first three dates are struck from canon.
fn world() -> Fixture {
    let mut w = World::in_memory(schema()).unwrap();
    let mut ids = Vec::new();
    let mut t = w.begin();
    for i in 0..PEOPLE {
        let e = t.create_entity("CHARACTER", None).unwrap();
        for a in ["date", "date_plain"] {
            if (1..4).contains(&i) {
                // Written below, one commit each, to keep their entry IDs.
                continue;
            }
            t.assert(e, a, Value::I64(i), Some(Tick(0))).unwrap();
            if i % 7 == 0 {
                t.retract(e, a, Value::I64(i), Some(Tick(50))).unwrap();
                t.assert(e, a, Value::I64(i + 1000), Some(Tick(50)))
                    .unwrap();
            }
            if i % 11 == 0 {
                let held = if i % 7 == 0 { i + 1000 } else { i };
                t.retract(e, a, Value::I64(held), Some(Tick(80))).unwrap();
            }
        }
        for a in ["score", "score_plain"] {
            for x in [-2.0, -0.0, 0.0, 1.5] {
                t.assert(e, a, Value::F64(x + (i % 3) as f64), Some(Tick(0)))
                    .unwrap();
            }
        }
        for a in ["name", "name_plain"] {
            t.assert(e, a, Value::Str(format!("n{i:03}")), Some(Tick(0)))
                .unwrap();
        }
        ids.push(e);
    }
    t.commit().unwrap();
    let mut entries = Vec::new();
    for i in 1..4 {
        for a in ["date", "date_plain"] {
            let written = w
                .assert(ids[i as usize], a, Value::I64(i), Some(Tick(0)))
                .unwrap();
            entries.push(written.entries[0]);
        }
    }
    let older = w.latest_tx();
    for entry in entries {
        w.correct(entry, Correction::Delete).unwrap();
    }
    Fixture { w, older }
}

fn go(w: &World, q: &str, params: &[(&str, Value)]) -> (Vec<Vec<Datum>>, u64) {
    let p = prepare(w, q).unwrap_or_else(|e| panic!("prepare failed: {e}\n{q}"));
    let mut ps = Params::new();
    for (k, v) in params {
        ps.insert((*k).into(), v.clone());
    }
    let (rows, usage) = run_with(w, &p.plan, &ps, RunOptions::default())
        .unwrap_or_else(|e| panic!("run failed: {e}\n{q}"));
    (rows.rows, usage.steps)
}

/// Runs `template` (with `{a}` for the attribute) on `attr` and its twin,
/// requires equal rows, and returns the row count and both step counts.
fn both(w: &World, template: &str, attr: &str, params: &[(&str, Value)]) -> (usize, u64, u64) {
    let (seek, seek_steps) = go(w, &template.replace("{a}", attr), params);
    let twin = format!("{attr}_plain");
    let (scan, scan_steps) = go(w, &template.replace("{a}", &twin), params);
    assert_eq!(seek, scan, "{template} on {attr}");
    (seek.len(), seek_steps, scan_steps)
}

#[test]
fn a_narrow_range_reads_far_fewer_keys_than_the_scan_and_returns_the_same_rows() {
    let f = world();
    for q in [
        "[:find ?e ?v :at 10 :where [?e :{a} ?v] [(<= ?v 8)]]",
        "[:find ?e ?v :at 10 :where [?e :{a} ?v] [(< ?v 8)]]",
        "[:find ?e ?v :at 60 :where [?e :{a} ?v] [(>= ?v 1385)]]",
        "[:find ?e ?v :at 60 :where [?e :{a} ?v] [(> ?v 1385)]]",
        "[:find ?e ?v :at 10 :where [?e :{a} ?v] [(> 8 ?v)]]",
        "[:find ?e ?v :at 10 :where [?e :{a} ?v] [(< 100 ?v)] [(<= ?v 108)]]",
        "[:find ?e :at 10 :where [?e :{a} ?v] [(<= ?v 8)] [(!= ?v 4)]]",
    ] {
        let (rows, seek, scan) = both(&f.w, q, "date", &[]);
        assert!(rows > 0, "{q}");
        assert!(seek * 4 < scan, "{q}: {seek} steps against {scan}");
    }
}

#[test]
fn ranges_agree_with_the_scan_at_every_tick_and_canon() {
    let f = world();
    let canon = f.older.0;
    for tick in [-1, 0, 49, 50, 79, 80, 200] {
        for bound in ["(<= ?v 12)", "(>= ?v 1380)", "(< ?v 0)", "(> ?v 5000)"] {
            for version in [String::new(), format!(" :canon {canon}")] {
                let q =
                    format!("[:find ?e ?v :at {tick}{version} :where [?e :{{a}} ?v] [{bound}]]");
                both(&f.w, &q, "date", &[]);
            }
        }
    }
    // The struck dates are gone now and still there at the older canon.
    let now = "[:find ?e :at 10 :where [?e :{a} ?v] [(<= ?v 3)]]";
    let then = format!("[:find ?e :at 10 :canon {canon} :where [?e :{{a}} ?v] [(<= ?v 3)]]");
    assert_eq!(both(&f.w, now, "date", &[]).0, 1);
    assert_eq!(both(&f.w, &then, "date", &[]).0, 4);
}

#[test]
fn a_parameter_bound_narrows_the_read_too() {
    let f = world();
    let q = "[:find ?e ?v :in $ ?c :at 10 :where [?e :{a} ?v] [(< ?v ?c)]]";
    let (rows, seek, scan) = both(&f.w, q, "date", &[("c", Value::I64(6))]);
    assert_eq!(rows, 3);
    assert!(seek * 4 < scan, "{seek} steps against {scan}");
}

#[test]
fn a_broad_range_keeps_the_scan() {
    let f = world();
    let q = "[:find ?e :at 10 :where [?e :{a} ?v] [(>= ?v 20)]]";
    let (rows, seek, scan) = both(&f.w, q, "date", &[]);
    assert_eq!(rows as i64, PEOPLE - 20);
    assert!(seek * 2 > scan, "{seek} steps against {scan}");
}

#[test]
fn zeros_strings_and_many_valued_attributes_match_the_scan() {
    let f = world();
    for bound in [
        "(>= ?v 0.0)",
        "(> ?v 0.0)",
        "(<= ?v -0.0)",
        "(< ?v -1.5)",
        "(> ?v 3.0)",
        "(>= ?v 3)",
    ] {
        let q = format!("[:find ?e ?v :at 10 :where [?e :{{a}} ?v] [{bound}]]");
        both(&f.w, &q, "score", &[]);
    }
    for bound in ["(< ?v \"n003\")", "(>= ?v \"n397\")", "(> ?v \"z\")"] {
        let q = format!("[:find ?e ?v :at 10 :where [?e :{{a}} ?v] [{bound}]]");
        both(&f.w, &q, "name", &[]);
    }
    let q = "[:find ?e ?v :at 10 :where [?e :{a} ?v] [(< ?v \"n003\")]]";
    let (rows, seek, scan) = both(&f.w, q, "name", &[]);
    assert_eq!(rows, 3);
    assert!(seek * 4 < scan, "{seek} steps against {scan}");
}

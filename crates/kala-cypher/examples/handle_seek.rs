//! Release comparison of `WHERE n.kala_handle = ...` against handle-map lookup and scans.
use kala_core::{AttrDef, Cardinality, Kind, Schema, Tick, Value, ValueType, World};
use kala_query::{Datum, Limits, QueryParams, RunOptions, run_with};
use std::{collections::BTreeMap, error::Error, time::Instant};

fn build_world() -> Result<(World, u64), Box<dyn Error>> {
    let schema = Schema::new()
        .node_type("Person")
        .node_type("Place")
        .node_type("Link")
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
        .attribute(AttrDef::new(
            "target_handle",
            ValueType::Str,
            Kind::State,
            Cardinality::One,
        ));
    let mut w = World::in_memory(schema)?;
    for start in (0..25_000).step_by(2_500) {
        let mut tx = w.begin();
        for i in start..(start + 2_500) {
            let p = tx.create_entity("Person", Some(&format!("p{i}")))?;
            tx.assert(p, "name", Value::Str(format!("Person {i}")), Some(Tick(0)))?;
            tx.assert(p, "score", Value::I64(i), Some(Tick(0)))?;
            tx.create_entity("Place", Some(&format!("loc{i}")))?;
        }
        tx.commit()?;
    }
    {
        let mut tx = w.begin();
        for i in 0..20 {
            let link = tx.create_entity("Link", Some(&format!("link{i}")))?;
            tx.assert(link, "name", Value::Str(format!("Link {i}")), Some(Tick(0)))?;
            tx.assert(
                link,
                "target_handle",
                Value::Str(format!("p{}", i * 1_000)),
                Some(Tick(0)),
            )?;
        }
        tx.commit()?;
    }
    let old = w.latest_tx().0;
    w.create_entity("Place", Some("loc_extra"))?;
    Ok((w, old))
}

fn measure(
    w: &World,
    name: &str,
    canon_label: &str,
    query: &str,
    params: &QueryParams,
    expected_rows: usize,
) -> Result<(), Box<dyn Error>> {
    let plan = kala_cypher::prepare(w, query)?.plan;
    let ex = plan.explain(w);
    let seek_mode = if ex.contains("Row seek") && ex.contains("by handle") {
        "row_seek"
    } else if ex.contains("via handle") {
        "expand_handle"
    } else {
        "scan"
    };
    let default_ok = match run_with(w, &plan, params, RunOptions::default()) {
        Ok((result, _)) => {
            assert_eq!(result.rows.len(), expected_rows);
            true
        }
        Err(e) => {
            eprintln!("default_limit_failed,{name},{canon_label},{e}");
            false
        }
    };
    let opts = if default_ok {
        RunOptions::default()
    } else {
        RunOptions::new(Limits {
            max_rows: 10_000_000,
            max_steps: 100_000_000,
            max_bytes: 1024 * 1024 * 1024,
        })
    };
    let runs = if default_ok { 21 } else { 3 };
    let mut times = Vec::with_capacity(runs);
    let mut steps = 0;
    for i in 0..=runs {
        let now = Instant::now();
        let plan = kala_cypher::prepare(w, query)?.plan;
        let (result, usage) = run_with(w, &plan, params, opts)?;
        if i > 0 {
            times.push(now.elapsed().as_micros());
        }
        assert_eq!(
            result.rows.len(),
            expected_rows,
            "{name} ({canon_label}): got {} rows",
            result.rows.len()
        );
        steps = usage.steps;
    }
    times.sort();
    let median = times[times.len() / 2];
    let p95 = times[((times.len() * 95) / 100).min(times.len() - 1)];
    println!(
        "{name},{canon_label},{seek_mode},{default_ok},{median},{p95},{steps},{expected_rows}"
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let (w, old) = build_world()?;
    let mut param_h = QueryParams::new();
    param_h.insert("h".into(), Datum::Value(Value::Str("p12345".into())));

    let mut rows_param = QueryParams::new();
    let row_items: Vec<BTreeMap<String, Datum>> = (0..100)
        .map(|i| {
            BTreeMap::from([(
                "h".to_owned(),
                Datum::Value(Value::Str(format!("p{}", i * 250))),
            )])
        })
        .collect();
    rows_param.insert_rows("rows".into(), row_items)?;

    let empty = QueryParams::new();
    println!("case,canon,seek,default_ok,median_us,p95_us,steps,rows");
    for (canon_label, canon_clause) in [
        ("latest", String::new()),
        ("older", format!(" AT TICK 0 CANON {old}")),
    ] {
        measure(
            &w,
            "literal_map_ref",
            canon_label,
            &format!("MATCH (n {{kala_handle: 'p12345'}}){canon_clause} RETURN n.name"),
            &empty,
            1,
        )?;
        measure(
            &w,
            "literal",
            canon_label,
            &format!("MATCH (n){canon_clause} WHERE n.kala_handle = 'p12345' RETURN n.name"),
            &empty,
            1,
        )?;
        measure(
            &w,
            "param_swapped",
            canon_label,
            &format!("MATCH (n){canon_clause} WHERE $h = n.kala_handle RETURN n.name"),
            &param_h,
            1,
        )?;
        measure(
            &w,
            "typed_and",
            canon_label,
            &format!(
                "MATCH (n:Person){canon_clause} WHERE n.kala_handle = $h AND n.score >= 0 RETURN n.name"
            ),
            &param_h,
            1,
        )?;
        let unwind_q = if canon_clause.is_empty() {
            "UNWIND $rows AS row MATCH (n) WHERE n.kala_handle = row.h RETURN n.name".to_owned()
        } else {
            format!(
                "UNWIND $rows AS row MATCH (n){canon_clause} WHERE n.kala_handle = row.h RETURN n.name"
            )
        };
        measure(&w, "unwind_rows", canon_label, &unwind_q, &rows_param, 100)?;
        measure(
            &w,
            "correlated_join",
            canon_label,
            &format!(
                "MATCH (a:Link), (b:Person){canon_clause} WHERE b.kala_handle = a.target_handle RETURN a.name, b.name"
            ),
            &empty,
            20,
        )?;
        measure(
            &w,
            "or_control",
            canon_label,
            &format!(
                "MATCH (n:Person){canon_clause} WHERE n.kala_handle = 'p1' OR n.kala_handle = 'p2' RETURN n.name"
            ),
            &empty,
            2,
        )?;
    }
    Ok(())
}

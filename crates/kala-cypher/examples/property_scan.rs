//! Release comparison of typed Cypher scans and indexed scalar ranges.
use kala_core::{AttrDef, Cardinality, Kind, Schema, Tick, Value, ValueType, World};
use kala_query::{Params, RunOptions, run_with};
use std::{error::Error, time::Instant};

fn main() -> Result<(), Box<dyn Error>> {
    let schema = Schema::new()
        .node_type("Person")
        .node_type("Place")
        .attribute(AttrDef::new(
            "date",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ));
    for (case, people, places, dates, cutoff) in [
        ("typed", 20, 50_000, 20, 45),
        ("sparse", 100_000, 0, 12, 5),
        ("revisions", 20, 0, 20, 5),
        ("narrow", 2000, 0, 2000, 5),
        ("broad", 2000, 0, 2000, 1998),
    ] {
        let mut w = World::in_memory(schema.clone())?;
        let start = Instant::now();
        let mut first = None;
        for i in 0..people {
            let id = w.create_entity("Person", None)?;
            if i < dates {
                let result = w.assert(id, "date", Value::I64(i), Some(Tick(0)))?;
                first.get_or_insert(result.entries[0]);
            }
        }
        for _ in 0..places {
            w.create_entity("Place", None)?;
        }
        if case == "revisions" {
            for i in 0..1000 {
                w.correct(
                    first.unwrap(),
                    kala_core::Correction::Replace {
                        value: Some(Value::I64(100 + i)),
                        tick: None,
                        op: None,
                        precision: None,
                    },
                )?;
            }
        }
        let write = start.elapsed().as_nanos()
            / (people + places + dates + if case == "revisions" { 1000 } else { 0 }) as u128;
        let old = w.latest_tx();
        w.create_entity("Place", None)?;
        for canon in [String::new(), format!(" CANON {}", old.0)] {
            let query =
                format!("MATCH (p:Person) AT TICK 45{canon} WHERE p.date <= {cutoff} RETURN p");
            let mut times = Vec::new();
            let mut steps = 0;
            let expected = dates.min(cutoff + 1) - i64::from(case == "revisions");
            for i in 0..22 {
                let now = Instant::now();
                let plan = kala_cypher::prepare(&w, &query)?.plan;
                let (result, usage) = run_with(&w, &plan, &Params::new(), RunOptions::default())?;
                if i > 0 {
                    times.push(now.elapsed().as_micros());
                }
                assert_eq!(result.rows.len(), expected as usize);
                steps = usage.steps;
            }
            if std::env::args().any(|arg| arg == "--datalog") {
                let version = canon.replace(" CANON ", " :canon ");
                let source =
                    format!("[:find ?p :at 45{version} :where [?p :date ?v] [(<= ?v {cutoff})]]");
                let plan = kala_datalog::prepare(&w, &source)?.plan;
                let (rows, usage) = run_with(&w, &plan, &Params::new(), RunOptions::default())?;
                assert_eq!(rows.rows.len(), expected as usize);
                eprintln!("datalog,{case},{canon},{},{expected}", usage.steps);
            }
            times.sort();
            println!(
                "{case},{},{},{},{steps},{expected},{write}",
                if canon.is_empty() { "latest" } else { "older" },
                times[10],
                times[19]
            );
        }
    }
    Ok(())
}

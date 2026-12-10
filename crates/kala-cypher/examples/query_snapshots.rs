//! Compare cold preparation and warm handle reuse against the low-memory ordinary path.
use kala_core::{AttrDef, Cardinality, Kind, Schema, Tick, Value, ValueType, World};
use kala_query::{Limits, Params, RunOptions, run_with};
use std::{error::Error, time::Instant};

fn main() -> Result<(), Box<dyn Error>> {
    for partners in [1, 1024] {
        let schema = Schema::new().node_type("N").attribute(
            AttrDef::new("visits", ValueType::Ref, Kind::State, Cardinality::Many).directed(),
        );
        let mut w = World::in_memory(schema)?;
        let hub = w.create_entity("N", Some("hub"))?;
        let mut tx = w.begin();
        let recurring = tx.create_entity("N", None)?;
        for i in 0..1024 {
            let p = if partners == 1 {
                recurring
            } else {
                tx.create_entity("N", None)?
            };
            tx.assert(p, "visits", Value::Ref(hub), Some(Tick(10 * i)))?;
            tx.retract(p, "visits", Value::Ref(hub), Some(Tick(10 * i + 8)))?;
        }
        let departure = tx.commit_quiet()?.entries[1];
        let old = w.latest_tx().0;
        w.create_entity("N", None)?;
        for historical in [false, true] {
            let canon = if historical {
                format!(" AT TICK 0 CANON {old}")
            } else {
                String::new()
            };
            let mut cypher = format!("MATCH (h {{kala_handle:'hub'}}){canon}");
            let mut datalog = if historical {
                format!("[:find ?p15 :canon {old} :where")
            } else {
                "[:find ?p15 :where".into()
            };
            for i in 0..16 {
                let t = 4002 + i * 50;
                cypher.push_str(&format!(" MATCH (p{i})-[:visits]->(h) AT TICK {t}"));
                datalog.push_str(&format!(" (at {t} [?p{i} :visits :hub])"));
            }
            cypher.push_str(" RETURN p15");
            datalog.push(']');
            for (lang, plan) in [
                ("cypher", kala_cypher::prepare(&w, &cypher)?.plan),
                ("datalog", kala_datalog::prepare(&w, &datalog)?.plan),
            ] {
                // Advance the handle before each language so each first optimized
                // execution starts cold, including when measuring a historical canon.
                w.create_entity("N", None)?;
                let mut cold = [0; 2];
                let mut rows = None;
                let mut times = [Vec::new(), Vec::new()];
                let mut steps = [0; 2];
                for round in 0..10 {
                    for i in [round % 2, 1 - round % 2] {
                        let limits = Limits {
                            max_bytes: if i == 0 { 2 << 20 } else { 256 << 20 },
                            ..Limits::default()
                        };
                        let start = Instant::now();
                        let (r, u) = run_with(&w, &plan, &Params::new(), RunOptions::new(limits))?;
                        if round == 0 {
                            cold[i] = start.elapsed().as_micros();
                        }
                        if round > 0 {
                            times[i].push(start.elapsed().as_micros());
                        }
                        assert_eq!(r.rows.len(), 1);
                        assert_eq!(&r.rows, rows.get_or_insert_with(|| r.rows.clone()));
                        steps[i] = u.steps;
                    }
                }
                for samples in &mut times {
                    samples.sort_unstable();
                }
                println!(
                    "{lang},{partners},{historical},{},{},{},{},{},{}",
                    cold[0], cold[1], times[0][4], times[1][4], steps[0], steps[1]
                );
            }
        }
        if partners > 1 {
            let mut samples = [Vec::new(), Vec::new()];
            let mut tick = 8;
            for round in 0..32 {
                for mode in [round % 2, 1 - round % 2] {
                    w.clear_neighbor_snapshots();
                    if mode == 1 {
                        let meter = kala_core::WorkMeter::new();
                        let view = w.at_canon(w.latest_tx()).metered(&meter);
                        assert!(
                            view.query_neighbor_snapshots(hub, "visits", kala_core::Direction::In)?
                                .is_some()
                        );
                    }
                    tick = if tick == 8 { 9 } else { 8 };
                    let start = Instant::now();
                    w.correct(
                        departure,
                        kala_core::Correction::Replace {
                            tick: Some(Tick(tick)),
                            op: None,
                            value: None,
                            precision: None,
                        },
                    )?;
                    if round > 0 {
                        samples[mode].push(start.elapsed().as_nanos());
                    }
                }
            }
            for times in &mut samples {
                times.sort_unstable();
            }
            println!(
                "correction_ns,ordinary,{},prepared,{}",
                samples[0][15], samples[1][15]
            );
        }
    }
    Ok(())
}

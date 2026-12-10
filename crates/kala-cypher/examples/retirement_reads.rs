//! Release cost of live reads and writes beside retired nodes.
//!
//! `retirement_reads [RETIRED]` builds 2,048 people around a hub with 1,024
//! live neighbors each way, retires `RETIRED` unrelated control nodes and
//! prints the median nanoseconds of each operation. The retirement is Cypher
//! text, so `retirement_reads 0` also builds on a commit without the feature.
use kala_core::{AttrDef, Cardinality, Direction, Kind, Schema, Tick, Value, ValueType, World};
use kala_query::{Params, RunOptions, run_with};
use std::{error::Error, hint::black_box, time::Instant};

const PEOPLE: usize = 2048;
const NEIGHBORS: usize = 1024;

fn median(mut run: impl FnMut() -> Result<(), Box<dyn Error>>) -> Result<u128, Box<dyn Error>> {
    let mut times = Vec::new();
    for i in 0..60 {
        let now = Instant::now();
        run()?;
        if i >= 10 {
            times.push(now.elapsed().as_nanos());
        }
    }
    times.sort();
    Ok(times[times.len() / 2])
}

fn main() -> Result<(), Box<dyn Error>> {
    let retired: usize = match std::env::args().nth(1) {
        Some(n) => n.parse()?,
        None => 1,
    };
    let schema = Schema::new()
        .node_type("Person")
        .node_type("Control")
        .attribute(AttrDef::new(
            "score",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "tag",
            ValueType::I64,
            Kind::State,
            Cardinality::Many,
        ))
        .attribute(
            AttrDef::new("knows", ValueType::Ref, Kind::State, Cardinality::Many).directed(),
        );
    let mut w = World::in_memory(schema)?;
    let hub = w.create_entity("Person", Some("hub"))?;
    let mut people = Vec::new();
    for i in 1..PEOPLE {
        let person = w.create_entity("Person", None)?;
        if i <= NEIGHBORS {
            w.assert(hub, "knows", Value::Ref(person), Some(Tick(10)))?;
            w.assert(person, "knows", Value::Ref(hub), Some(Tick(10)))?;
        }
        people.push(person);
    }
    for i in 0..retired {
        let control = w.create_entity("Control", Some(&format!("c{i}")))?;
        w.assert(control, "score", Value::I64(1), Some(Tick(10)))?;
    }
    for i in 0..retired {
        let text = format!("MATCH (n {{kala_handle:'c{i}'}}) DETACH DELETE n AT TICK 11");
        let kala_cypher::ast::Statement::Write(stmt) = kala_cypher::parse_statement(&text)? else {
            return Err("expected a write".into());
        };
        kala_cypher::write::execute(&mut w, &stmt, &Params::new(), RunOptions::default())?;
    }

    let mut out = vec![retired as u128];
    for (query, expected) in [
        ("MATCH (p:Person) RETURN count(*)", PEOPLE),
        (
            "MATCH (h:Person {kala_handle:'hub'})-[:knows]->(p) RETURN count(*)",
            NEIGHBORS,
        ),
    ] {
        let plan = kala_cypher::prepare(&w, query)?.plan;
        let want = vec![vec![kala_query::Datum::Value(Value::I64(expected as i64))]];
        out.push(median(|| {
            let (result, _) = run_with(&w, &plan, &Params::new(), RunOptions::default())?;
            assert_eq!(result.rows, want);
            Ok(())
        })?);
    }
    for dir in [Direction::Out, Direction::In] {
        let tick = w.latest_tick();
        out.push(median(|| {
            let view = w.at_canon(w.latest_tx());
            assert_eq!(
                black_box(view.neighbors(hub, "knows", dir, tick)?).len(),
                NEIGHBORS
            );
            Ok(())
        })?);
    }
    // One transaction of 100 scalar writes at the world's latest tick, each
    // validated against the lifetime of the node it lands on.
    let mut value = 0;
    out.push(median(|| {
        value += 1;
        let mut tx = w.begin();
        for person in &people[NEIGHBORS..NEIGHBORS + 100] {
            tx.assert(*person, "tag", Value::I64(value), Some(Tick(11)))?;
        }
        tx.commit()?;
        Ok(())
    })?);
    println!(
        "{}",
        out.iter()
            .map(u128::to_string)
            .collect::<Vec<_>>()
            .join(",")
    );
    Ok(())
}

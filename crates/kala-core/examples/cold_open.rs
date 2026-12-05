//! Run with `cargo run --locked --release -p kala-core --example cold_open`.
//! Each measurement starts a new process with an empty Kala cache. The OS
//! page cache is left alone. Generation and child startup are outside timers.
use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use kala_core::{Correction, Tick, TxId, Value, World};
use kala_fixture::load_fixture_to;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const SEED: &str = r#"
schema:
  node_types: [PERSON]
  attributes:
    - {name: name, type: string}
    - {name: note, type: string, kind: event, cardinality: many, indexed: false}
    - {name: score, type: i64, kind: event, cardinality: many}
    - {name: visited, type: ref, kind: event, cardinality: many}
entities:
  PERSON: [guide]
"#;

fn generate(path: &Path, entities: usize, events: usize) -> Result<()> {
    let mut world = load_fixture_to(SEED, path)?;
    let guide = world.entity_by_handle("guide").ok_or("missing guide")?;
    let original = world
        .assert(guide, "name", Value::Str("Scout".into()), Some(Tick(-5)))?
        .entries[0];
    let mut txn = world.begin();
    let mut ids = vec![guide];
    for i in 1..entities {
        ids.push(txn.create_entity("PERSON", Some(&format!("person{i}")))?);
    }
    txn.commit()?;
    let note =
        "The expedition recorded the condition of the road and the local settlement. ".repeat(4);
    for start in (0..events).step_by(5) {
        let mut txn = world.begin();
        for i in start..(start + 5).min(events) {
            let e = ids[i % ids.len()];
            let (attr, value) = match i % 3 {
                0 => ("note", Value::Str(format!("{note}Observation {i}."))),
                1 => ("score", Value::I64(i as i64)),
                _ => (
                    "visited",
                    Value::Ref(ids[(i + 1 + i / entities) % entities]),
                ),
            };
            txn.assert(e, attr, value, Some(Tick(i as i64)))?;
        }
        txn.commit()?;
    }
    // A retcon changes today's answer at the probe's tick. The first query
    // after cold open must still see the name canonically recorded at tx 2.
    world.correct(
        original,
        Correction::Replace {
            value: Some(Value::Str("Captain".into())),
            tick: None,
            op: None,
            precision: None,
        },
    )?;
    Ok(())
}

fn peak_rss_kib() -> Option<u64> {
    fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| {
            let mut fields = line.strip_prefix("VmHWM:")?.split_whitespace();
            let kib = fields.next()?.parse().ok()?;
            (fields.next() == Some("kB")).then_some(kib)
        })
}

fn sample(path: &Path, size: &str, run: &str) -> Result<()> {
    let bytes = fs::metadata(path)?.len();
    let begin = Instant::now();
    let world = World::open_read_only(path)?;
    let open_us = begin.elapsed().as_micros();
    let begin = Instant::now();
    let guide = world.entity_by_handle("guide").ok_or("missing guide")?;
    let answer = world.at_canon(TxId(2)).as_of(guide, "name", Tick(-5))?;
    let query_us = begin.elapsed().as_micros();
    if answer != [Value::Str("Scout".into())] {
        return Err("first historical query returned an unexpected answer".into());
    }
    let rss = peak_rss_kib().map_or_else(|| "NA".into(), |n| n.to_string());
    println!(
        "{size},{run},{bytes},{},{},{open_us},{query_us},{rss}",
        world.latest_tx().0,
        world.replayed_commits()
    );
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let [mode, path, size, run] = args.as_slice()
        && mode == "--sample"
    {
        return sample(Path::new(path), size, run);
    }
    if !args.is_empty() {
        return Err("run the example without arguments".into());
    }
    let dir = tempfile::tempdir()?;
    let exe = std::env::current_exe()?;
    println!(
        "world,sample,log_bytes,committed_txns,replayed_txns,open_us,first_historical_query_us,peak_rss_kib"
    );
    for (label, entities, events) in [("small", 24, 150), ("campaign", 416, 13_420)] {
        let path = dir.path().join(format!("{label}.kala"));
        generate(&path, entities, events)?;
        for mode in ["journal", "checkpoint"] {
            if mode == "checkpoint" {
                World::open_read_only(&path)?.checkpoint()?;
            }
            for run in 1..=5 {
                let status = Command::new(&exe)
                    .arg("--sample")
                    .arg(&path)
                    .arg(format!("{label}-{mode}"))
                    .arg(run.to_string())
                    .status()?;
                if !status.success() {
                    return Err(format!("sample {run} of {label} exited with {status}").into());
                }
            }
        }
    }
    Ok(())
}

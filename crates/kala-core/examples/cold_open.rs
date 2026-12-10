//! Run with `cargo run --locked --release -p kala-core --example cold_open`.
//! Each measurement starts a new process with an empty Kala cache. The OS
//! page cache is left alone. Generation and child startup are outside timers.
//! Pass `--large` to include a 120,000-event world or `--under-writes` to
//! measure the background checkpoint path and a matched writer-only baseline.
//! `--checkpoint-baseline` measures full saves and opens against replaying a tail.
//! `--under-writes-unpaced` runs the same comparison at writer saturation.
#[path = "cold_open/checkpoint_load.rs"]
mod checkpoint_load;
#[path = "cold_open/checkpoint_comparison.rs"]
mod comparison;

#[path = "cold_open/checkpoint_latency.rs"]
mod checkpoint_latency;
#[path = "cold_open/checkpoint_memory.rs"]
mod checkpoint_memory;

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

fn generate(path: &Path, entities: usize, events: usize) -> Result<TxId> {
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
    Ok(world.latest_tx())
}

fn rss_kib(field: &str) -> Option<u64> {
    fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| {
            let mut fields = line.strip_prefix(field)?.split_whitespace();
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
    let rss = rss_kib("VmHWM:").map_or_else(|| "NA".into(), |n| n.to_string());
    println!(
        "{size},{run},{bytes},{},{},{open_us},{query_us},{rss}",
        world.latest_tx().0,
        world.replayed_commits()
    );
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let large = match args.as_slice() {
        [flag, mode, path] if flag == "--writer-review" => {
            return checkpoint_latency::sample(mode, Path::new(path));
        }
        [flag, path] if flag == "--campaign-journal" => {
            generate(Path::new(path), 416, 13_420)?;
            return Ok(());
        }
        [flag, path] if flag == "--large-journal" => {
            generate(Path::new(path), LARGE.1, LARGE.2)?;
            return Ok(());
        }
        [flag, path, edits @ ..] if flag == "--prepare-review-tail" && edits.len() < 2 => {
            let edits: usize = edits.first().map_or(Ok(1_000), |n| n.parse())?;
            World::open(Path::new(path))?.checkpoint()?;
            // Load the published anchor, then create a known incremental tail.
            let mut w = World::open(Path::new(path))?;
            checkpoint_load::writes(&mut w, std::time::Duration::ZERO, |n| n < edits)?;
            return Ok(());
        }
        [flag, mode, paths @ ..] if flag == "--memory-review" => {
            return checkpoint_memory::sample(mode, paths);
        }
        [flag] if flag == "--checkpoint-baseline" => return comparison::run(false),
        [flag] if flag == "--checkpoint-comparison" => return comparison::run(true),
        [flag, mode, path, tail] if flag == "--checkpoint-sample" => {
            return comparison::sample(mode, Path::new(path), tail.parse()?);
        }
        [flag] if flag == "--under-writes-delta" => return checkpoint_load::run(5, true, false),
        [flag] if flag == "--under-writes-shared" => return checkpoint_load::run(5, true, true),
        [] => false,
        [flag] if flag == "--large" => true,
        [flag] if flag == "--under-writes" => return checkpoint_load::run(5, false, false),
        [flag] if flag == "--under-writes-unpaced" => return checkpoint_load::run(0, false, false),
        [flag, path, size, run] if flag == "--sample" => {
            return sample(Path::new(path), size, run);
        }
        [flag, path, window, interval] if flag == "--write-sample" => {
            return checkpoint_load::sample(Path::new(path), window, interval.parse()?);
        }
        _ => {
            return Err(
                "use --large, --checkpoint-baseline, --checkpoint-comparison, --under-writes, --under-writes-delta, --under-writes-unpaced or no arguments".into(),
            );
        }
    };
    let dir = tempfile::tempdir()?;
    let exe = std::env::current_exe()?;
    println!(
        "world,sample,log_bytes,committed_txns,replayed_txns,open_us,first_historical_query_us,peak_rss_kib"
    );
    let worlds = [("small", 24, 150), ("campaign", 416, 13_420), LARGE];
    for (label, entities, events) in worlds.into_iter().take(if large { 3 } else { 2 }) {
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

const LARGE: (&str, usize, usize) = ("large", 2000, 120_000);

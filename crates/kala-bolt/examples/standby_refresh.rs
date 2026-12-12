//! Release benchmark for asynchronous local standby refresh latency and write volume.
//!
//! Run with:
//! `cargo run --release --locked -p kala-bolt --features test-hooks --example standby_refresh`

use std::error::Error;
use std::fs;
use std::time::Instant;

use kala_bolt::{ServerConfig, StandbyBench};
use kala_core::{AttrDef, Cardinality, Kind, Schema, Tick, Value, ValueType, World};

fn proc_io_wchar() -> Option<u64> {
    let text = fs::read_to_string("/proc/self/io").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("wchar:") {
            return rest.trim().parse().ok();
        }
    }
    None
}

fn schema() -> Schema {
    Schema::new()
        .node_type("Actor")
        .attribute(AttrDef::new(
            "name",
            ValueType::Str,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new("note", ValueType::Str, Kind::Event, Cardinality::Many).unindexed())
        .attribute(AttrDef::new(
            "score",
            ValueType::I64,
            Kind::Event,
            Cardinality::Many,
        ))
}

fn main() -> Result<(), Box<dyn Error>> {
    let primary = tempfile::tempdir()?;
    let standby = tempfile::tempdir()?;
    let source = primary.path().join("world.kala");
    let local = standby.path().join("world.kala");

    let mut w = World::create(&source, schema())?;
    let mut actors = Vec::with_capacity(200);
    {
        let mut tx = w.begin();
        for i in 0..200 {
            let id = tx.create_entity("Actor", Some(&format!("a{i}")))?;
            tx.assert(id, "name", Value::Str(format!("Actor {i}")), Some(Tick(0)))?;
            actors.push(id);
        }
        tx.commit()?;
    }

    let pad = "Chronicle detail for the archive journal baseline. ".repeat(10);
    let target_bytes = 12 * 1024 * 1024u64;
    let mut seq = 0i64;
    while fs::metadata(&source)?.len() < target_bytes {
        let mut tx = w.begin();
        for k in 0..10 {
            let idx = (seq as usize * 10 + k) % actors.len();
            tx.assert(
                actors[idx],
                "note",
                Value::Str(format!("{pad}seq={seq}-{k}")),
                Some(Tick(seq * 10 + k as i64)),
            )?;
        }
        tx.commit()?;
        seq += 1;
    }
    let initial_bytes = fs::metadata(&source)?.len();
    let initial_tx = w.latest_tx().0;

    let cfg = ServerConfig {
        read_only: true,
        default_db: Some("world".into()),
        standby_from: Some(primary.path().to_path_buf()),
        ..Default::default()
    };

    let init_start = Instant::now();
    let mut bench = StandbyBench::prepare(standby.path(), &cfg)?
        .ok_or("standby configuration did not activate")?;
    let init_ms = init_start.elapsed().as_millis();

    let actor = actors[0];
    let mut refresh_us = Vec::with_capacity(21);
    let mut wchar_deltas = Vec::with_capacity(21);

    for step in 0..22i64 {
        w.assert(actor, "score", Value::I64(step), Some(Tick(100_000 + step)))?;

        let wchar_before = proc_io_wchar();
        let t0 = Instant::now();
        bench.refresh()?;
        let elapsed = t0.elapsed().as_micros();
        let wchar_after = proc_io_wchar();

        assert_eq!(bench.applied_tx(), w.latest_tx().0);
        if step > 0 {
            refresh_us.push(elapsed);
            if let (Some(b), Some(a)) = (wchar_before, wchar_after) {
                wchar_deltas.push(a.saturating_sub(b));
            }
        }
    }

    assert_eq!(fs::read(&local)?, fs::read(&source)?);
    refresh_us.sort_unstable();
    wchar_deltas.sort_unstable();
    let median_us = refresh_us[10];
    let p95_us = refresh_us[20];
    let median_wchar = if wchar_deltas.is_empty() {
        "NA".to_string()
    } else {
        wchar_deltas[wchar_deltas.len() / 2].to_string()
    };

    println!(
        "journal_bytes={initial_bytes} initial_tx={initial_tx} prepare_ms={init_ms} \
         refresh_median_us={median_us} refresh_p95_us={p95_us} wchar_median_bytes={median_wchar}"
    );
    Ok(())
}

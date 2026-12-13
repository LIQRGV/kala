//! Same harness can run on the previous polling scheduler. It times the
//! actual registered writer, daemon scheduler and publication in two worlds.
use super::Worker;
use crate::{
    registry::{Registry, SystemDb},
    server::ServerConfig,
};
use kala_core::{Tick, Value, World};
use std::{
    fs,
    path::Path,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const SEED: &str = r#"
schema:
  node_types: [PERSON]
  attributes:
    - {name: score, type: i64, kind: event, cardinality: many}
entities:
  PERSON: [guide]
"#;

fn append(w: &mut World, start: i64, count: i64) {
    let id = w.entity_by_handle("guide").unwrap();
    let mut tx = w.begin();
    for n in start..start + count {
        tx.assert(id, "score", Value::I64(n), Some(Tick(n)))
            .unwrap();
    }
    tx.commit().unwrap();
}

fn wait_for_publication(dir: &Path, ends: &[u64; 2], start: Instant) -> [u128; 2] {
    let mut elapsed = [None; 2];
    while elapsed.iter().any(Option::is_none) {
        for (i, name) in ["a.kala", "b.kala"].iter().enumerate() {
            if elapsed[i].is_none() && World::checkpoint_offset(&dir.join(name)) == Some(ends[i]) {
                elapsed[i] = Some(start.elapsed().as_micros());
            }
        }
        assert!(start.elapsed() < Duration::from_secs(20));
        thread::sleep(Duration::from_millis(1));
    }
    elapsed.map(Option::unwrap)
}

#[test]
#[ignore = "release benchmark for two concurrent dirty worlds"]
fn two_world_publication() {
    let seed_dir = tempfile::tempdir().unwrap();
    let seed = seed_dir.path().join("seed.kala");
    let mut w = kala_fixture::load_fixture_to(SEED, &seed).unwrap();
    for start in (0..40_000).step_by(100) {
        append(&mut w, start, 100);
    }
    drop(w);
    let config = ServerConfig {
        checkpoint_log_size: 4096,
        checkpoint_interval: Duration::from_secs(3600),
        checkpoint_on_shutdown: false,
        ..Default::default()
    };
    println!("phase_ms,first_us,second_us,bytes_per_publication");
    for phase in [100, 300, 500, 700, 900] {
        let pair = tempfile::tempdir().unwrap();
        for name in ["a.kala", "b.kala"] {
            let path = pair.path().join(name);
            fs::copy(&seed, &path).unwrap();
            World::open_read_only(&path).unwrap().checkpoint().unwrap();
        }
        let registry = Arc::new(Registry::open(pair.path(), None, SystemDb::Serve).unwrap());
        for name in ["a", "b"] {
            registry
                .write(name, Duration::from_secs(5), 0, |_| Ok(()))
                .unwrap();
        }
        let worker = Worker::start(registry.clone(), config.checkpoint_policy()).unwrap();
        thread::sleep(Duration::from_millis(phase));
        let start = Instant::now();
        let ends = ["a", "b"].map(|name| {
            registry
                .write(name, Duration::from_secs(5), 0, |w| {
                    let before = w.chain_tip().unwrap().end;
                    append(w, 40_000, 200);
                    let end = w.chain_tip().unwrap().end;
                    assert!(end - before >= config.checkpoint_log_size);
                    Ok(end)
                })
                .unwrap()
        });
        let [first, second] = wait_for_publication(pair.path(), &ends, start);
        worker.finish().unwrap();
        let bytes = fs::metadata(pair.path().join("a.kala.checkpoint.1"))
            .unwrap()
            .len();
        println!("{phase},{first},{second},{bytes}");
    }
}

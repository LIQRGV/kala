//! Compare the same public operations across revisions. Each run reports one sample.
//! Use an optimized build and the same temporary filesystem for both binaries.
use kala_core::{
    AttrDef, Cardinality, EntityId, Kind, Schema, Tick, TxId, Value, ValueType, WorkMeter, World,
};
use std::{error::Error, fs, hint::black_box, time::Instant};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const COMMITS: u64 = 4096;
const READS: u64 = 512;

fn schema() -> Schema {
    Schema::new().node_type("N").attribute(AttrDef::new(
        "score",
        ValueType::I64,
        Kind::State,
        Cardinality::Many,
    ))
}

fn populate(world: &mut World, entity: EntityId, advancing: bool) -> Result<()> {
    for i in 0..COMMITS {
        // Both workloads use the same set of ticks. Only the author order differs.
        let tick = if advancing {
            i + 1
        } else if i == 0 {
            COMMITS
        } else {
            i
        };
        world.assert(
            entity,
            "score",
            Value::I64(i as i64),
            Some(Tick(tick as i64)),
        )?;
    }
    Ok(())
}

fn run(advancing: bool) -> Result<()> {
    let mut world = World::in_memory(schema())?;
    let entity = world.create_entity("N", None)?;
    let base = world.latest_tx();
    let start = Instant::now();
    populate(&mut world, entity, advancing)?;
    let write_ns = start.elapsed().as_nanos() / u128::from(COMMITS);

    let meter = WorkMeter::new();
    let mut probes = Vec::new();
    for i in 0..READS {
        let offset = 1 + (i * 127) % (COMMITS - 1);
        let canon = TxId(base.0 + offset);
        let expected = Tick(if advancing { offset } else { COMMITS } as i64);
        assert_eq!(
            world.at_canon(canon).metered(&meter).latest_tick()?,
            expected
        );
        probes.push(canon);
    }
    let start = Instant::now();
    for &canon in &probes {
        black_box(world.at_canon(black_box(canon)).latest_tick());
    }
    let read_ns = start.elapsed().as_nanos() / u128::from(READS);

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("world.kala");
    let mut disk = World::create(&path, schema())?;
    let entity = disk.create_entity("N", None)?;
    populate(&mut disk, entity, advancing)?;
    drop(disk);
    let start = Instant::now();
    let replayed = World::open_read_only(&path)?;
    let replay_us = start.elapsed().as_micros();
    assert_eq!(replayed.replayed_commits(), base.0 + COMMITS);
    let start = Instant::now();
    replayed.checkpoint()?;
    let checkpoint_us = start.elapsed().as_micros();
    drop(replayed);
    let start = Instant::now();
    let restored = World::open_read_only(&path)?;
    let restore_us = start.elapsed().as_micros();
    assert_eq!(restored.replayed_commits(), 0);
    for canon in probes {
        assert_eq!(
            restored.at_canon(canon).latest_tick(),
            world.at_canon(canon).latest_tick()
        );
    }
    let journal = fs::metadata(path)?.len();
    let checkpoint = fs::metadata(dir.path().join("world.kala.checkpoint.0"))?.len();
    let workload = if advancing { "advancing" } else { "plateau" };
    println!(
        "{workload},{write_ns},{read_ns},{:.2},{replay_us},{checkpoint_us},{restore_us},{journal},{checkpoint}",
        meter.keys() as f64 / READS as f64
    );
    Ok(())
}

fn main() -> Result<()> {
    println!(
        "workload,write_ns,old_read_ns,mean_keys,replay_us,checkpoint_us,checkpoint_open_us,journal_bytes,checkpoint_bytes"
    );
    run(false)?;
    run(true)
}

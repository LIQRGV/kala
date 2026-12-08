//! Measure point and history reads through the native temporal indexes.
use std::error::Error;
use std::hint::black_box;
use std::time::Instant;

use kala_core::{
    AttrDef, Cardinality, Correction, Kind, Precision, Schema, Tick, TxId, Value, ValueType,
    WorkMeter, World,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const ATTR: &str = "status";
const VALUE: Value = Value::I64(1);
const READS_PER_SAMPLE: u128 = 500;

#[derive(Clone, Copy)]
enum Workload {
    Revisions,
    Backdated,
}

impl Workload {
    fn name(self) -> &'static str {
        match self {
            Self::Revisions => "same_tick_revisions",
            Self::Backdated => "backdated_changes",
        }
    }
}

fn median_ns<T>(mut read: impl FnMut() -> Result<T>) -> Result<u128> {
    black_box(read()?);
    let mut samples = [0; 5];
    for sample in &mut samples {
        let start = Instant::now();
        for _ in 0..READS_PER_SAMPLE {
            black_box(read()?);
        }
        *sample = start.elapsed().as_nanos() / READS_PER_SAMPLE;
    }
    samples.sort_unstable();
    Ok(samples[samples.len() / 2])
}

fn precision(change: i64) -> Precision {
    match change {
        0 => Precision::Exact,
        n if n % 2 == 1 => Precision::Day,
        _ => Precision::Year,
    }
}

fn run(workload: Workload, depth: i64) -> Result<()> {
    let schema = Schema::new().node_type("PERSON").attribute(AttrDef::new(
        ATTR,
        ValueType::I64,
        Kind::State,
        Cardinality::Many,
    ));
    let mut world = World::in_memory(schema)?;
    let subject = world.create_entity("PERSON", Some("subject"))?;
    let anchor = world.create_entity("PERSON", Some("anchor"))?;
    world.assert(anchor, ATTR, VALUE, Some(Tick(depth + 1)))?;
    let original = world.assert(subject, ATTR, VALUE, Some(Tick(0)))?.entries[0];
    let first = world.latest_tx();
    for change in 1..=depth {
        let written = match workload {
            Workload::Revisions => world.correct(
                original,
                Correction::Replace {
                    value: None,
                    tick: None,
                    op: None,
                    precision: Some(precision(change)),
                },
            )?,
            Workload::Backdated if change % 2 == 1 => {
                world.retract(subject, ATTR, VALUE, Some(Tick(change)))?
            }
            Workload::Backdated => world.assert(subject, ATTR, VALUE, Some(Tick(change)))?,
        };
        assert_eq!(written.changed, 1);
    }
    assert_eq!(world.latest_tx().0, first.0 + depth as u64);

    let workload_name = workload.name();
    for (canon, visible) in [("old", 0), ("middle", depth / 2), ("latest", depth)] {
        let view = world.at_canon(TxId(first.0 + visible as u64));
        let meter = WorkMeter::new();
        let measured = view.metered(&meter);
        for (probe, tick) in [("first_tick", Tick(0)), ("last_change_tick", Tick(depth))] {
            let expected = matches!(workload, Workload::Revisions) || tick.0.min(visible) % 2 == 0;
            assert_eq!(measured.as_of_value(subject, ATTR, &VALUE, tick)?, expected);
            let keys = meter.take_keys();
            let time = median_ns(|| Ok(view.as_of_value(subject, ATTR, &VALUE, tick)?))?;
            println!("{workload_name},{depth},{canon},{probe},{keys},{time}");
        }

        let history = measured.history(subject, ATTR)?;
        match workload {
            Workload::Revisions => {
                assert_eq!(history.len(), 1);
                assert_eq!(history[0].precision, precision(visible));
            }
            Workload::Backdated => {
                assert_eq!(history.len(), visible as usize + 1);
                assert_eq!(
                    history.last().map(|change| change.tick),
                    Some(Tick(visible))
                );
            }
        }
        let keys = meter.take_keys();
        let time = median_ns(|| Ok(view.history(subject, ATTR)?))?;
        println!("{workload_name},{depth},{canon},history,{keys},{time}");
    }
    Ok(())
}

fn main() -> Result<()> {
    println!("workload,later_transactions,canon,read,index_keys,median_ns_per_read");
    for workload in [Workload::Revisions, Workload::Backdated] {
        for depth in [0, 32, 256, 4096] {
            run(workload, depth)?;
        }
    }
    Ok(())
}

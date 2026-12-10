//! Run one writer and the same open-and-checkpoint sequence as the Bolt worker.
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use kala_core::{Tick, Value, World};

use super::{LARGE, Result, generate, rss_kib};

pub(super) fn writes(
    world: &mut World,
    interval: Duration,
    keep_writing: impl Fn(usize) -> bool,
) -> Result<Vec<Duration>> {
    let guide = world.entity_by_handle("guide").ok_or("missing guide")?;
    let mut tick = world.latest_tick().0;
    let mut latency = Vec::new();
    while keep_writing(latency.len()) {
        tick += 1;
        let start = Instant::now();
        let result = world.assert(guide, "score", Value::I64(tick), Some(Tick(tick)))?;
        let elapsed = start.elapsed();
        latency.push(elapsed);
        assert_eq!(result.changed, 1);
        if let Some(remaining) = interval.checked_sub(elapsed).filter(|wait| !wait.is_zero()) {
            thread::sleep(remaining);
        }
    }
    Ok(latency)
}

pub(super) struct CheckpointSample {
    window: Duration,
    open: Duration,
    pub(super) status: &'static str,
}

pub(super) fn with_checkpoint(
    world: &mut World,
    path: &Path,
    interval: Duration,
    delta: bool,
    serving: Option<&World>,
) -> Result<(Vec<Duration>, CheckpointSample)> {
    let start = Barrier::new(2);
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            start.wait();
            let begin = Instant::now();
            let opened = if serving.is_none() {
                Some(World::open_read_only(path)?)
            } else {
                None
            };
            let snapshot = serving.or(opened.as_ref()).expect("serving or opened");
            let open = begin.elapsed();
            let save = {
                let world = snapshot;
                if delta {
                    world.checkpoint_incremental(25)
                } else {
                    world.checkpoint()
                }
            };
            let status = match save {
                Ok(_) => "ok",
                Err(kala_core::Error::WorldLocked) => "world_locked",
                Err(error) => return Err(error),
            };
            Ok(CheckpointSample {
                window: begin.elapsed(),
                open,
                status,
            })
        });
        start.wait();
        let latency = writes(world, interval, |_| !worker.is_finished());
        let sample = worker.join().map_err(|_| "checkpoint worker panicked")??;
        Ok((latency?, sample))
    })
}

/// The writer-sourced path of the Bolt worker: copy the changes since the
/// base out of the writer between two commits, then publish them from
/// another thread while the writer continues.
pub(super) fn with_writer_delta(
    world: &mut World,
    interval: Duration,
) -> Result<(Vec<Duration>, CheckpointSample)> {
    let begin = Instant::now();
    let image = world
        .checkpoint_delta_image(25)?
        .map_err(|skip| format!("writer cannot source a delta: {skip:?}"))?;
    let open = begin.elapsed();
    thread::scope(|scope| {
        let worker = scope.spawn(move || {
            let status = match image.publish() {
                Ok(Ok(_)) => "ok",
                Ok(Err(_)) => "not_applicable",
                Err(kala_core::Error::WorldLocked) => "world_locked",
                Err(error) => return Err(error),
            };
            Ok(CheckpointSample {
                window: begin.elapsed(),
                open,
                status,
            })
        });
        let latency = writes(world, interval, |_| !worker.is_finished());
        let sample = worker.join().map_err(|_| "checkpoint worker panicked")??;
        Ok((latency?, sample))
    })
}

pub(super) fn sample(path: &Path, scenario: &str, interval_ms: u64) -> Result<()> {
    let bytes = fs::metadata(path)?.len();
    let mut world = World::open(path)?;
    let shared = scenario.strip_prefix("shared-");
    let serving = shared.map(|_| World::open_read_only(path)).transpose()?;
    let scenario = shared.unwrap_or(scenario);
    let steady = rss_kib("VmRSS:");
    let interval = Duration::from_millis(interval_ms);
    let (mut latency, timings) = if matches!(scenario, "checkpoint" | "delta") {
        with_checkpoint(
            &mut world,
            path,
            interval,
            scenario == "delta",
            serving.as_ref(),
        )?
    } else {
        let window = Duration::from_micros(scenario.parse()?);
        let end = Instant::now() + window;
        (
            writes(&mut world, interval, |_| Instant::now() < end)?,
            CheckpointSample {
                window,
                open: Duration::ZERO,
                status: "baseline",
            },
        )
    };
    if latency.is_empty() {
        return Err("sample finished before the first write".into());
    }
    latency.sort_unstable();
    let percentile = |p: usize| latency[(p * latency.len()).div_ceil(100) - 1].as_micros();
    let rss = |value: Option<u64>| value.map_or_else(|| "NA".into(), |n| n.to_string());
    let peak = rss_kib("VmHWM:");
    println!(
        "{},{bytes},{},{},{},{},{},{},{},{}",
        timings.window.as_micros(),
        timings.open.as_micros(),
        timings.status,
        latency.len(),
        percentile(50),
        percentile(95),
        percentile(100),
        rss(steady),
        rss(peak),
    );
    Ok(())
}

fn child(exe: &Path, path: &Path, scenario: &str, interval_ms: u64) -> Result<String> {
    let out = Command::new(exe)
        .arg("--write-sample")
        .arg(path)
        .arg(scenario)
        .arg(interval_ms.to_string())
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "sample exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(out.stdout)?)
}

pub(super) fn run(interval_ms: u64, delta: bool, shared: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let exe = std::env::current_exe()?;
    println!(
        "world,sample,mode,min_write_interval_ms,window_us,log_bytes,worker_open_us,status,commits,commit_p50_us,commit_p95_us,commit_max_us,steady_rss_kib,peak_rss_kib"
    );
    for ((label, entities, events), tail) in [(("campaign", 416, 13_420), 200), (LARGE, 1000)] {
        let seed = dir.path().join("seed.kala");
        generate(&seed, entities, events)?;
        for trial in 1..=5 {
            let pair = tempfile::tempdir_in(dir.path())?;
            let checkpoint = pair.path().join("checkpoint.kala");
            let baseline = pair.path().join("baseline.kala");
            for path in [&checkpoint, &baseline] {
                fs::copy(&seed, path)?;
                let mut world = World::open(path)?;
                world.checkpoint()?;
                writes(&mut world, Duration::ZERO, |count| count < tail)?;
            }
            let mode = if shared {
                "shared-delta"
            } else if delta {
                "delta"
            } else {
                "checkpoint"
            };
            let loaded = child(&exe, &checkpoint, mode, interval_ms)?;
            let (window, _) = loaded.split_once(',').ok_or("missing sample duration")?;
            let control = if shared {
                format!("shared-{window}")
            } else {
                window.to_owned()
            };
            let alone = child(&exe, &baseline, &control, interval_ms)?;
            print!("{label},{trial},{mode},{interval_ms},{loaded}");
            print!("{label},{trial},baseline,{interval_ms},{alone}");
        }
        fs::remove_file(seed)?;
    }
    Ok(())
}

//! Disk-backed process PSS while one or two independent worlds checkpoint.
use super::{Result, World, checkpoint_load};
use std::fs;
use std::path::Path;
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn pss() -> std::io::Result<u64> {
    fs::read_to_string("/proc/self/smaps_rollup")?
        .lines()
        .find_map(|line| {
            line.strip_prefix("Pss:")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .ok_or_else(|| std::io::Error::other("missing Linux Pss"))
}

pub(super) fn sample(mode: &str, paths: &[String]) -> Result<()> {
    // full-worker publishes a full generation instead of a delta.
    // rotated-worker publishes a delta right after such a rotation, while
    // the writer still stands on the generation it was opened from.
    // The writer- arms publish from an image of the live writer and open no
    // second handle. Their control is the same writer alone.
    let scenarios = [
        "alone",
        "worker",
        "shared-alone",
        "shared-worker",
        "full-worker",
        "rotated-worker",
        "writer-alone",
        "writer-worker",
    ];
    if paths.is_empty() || !scenarios.contains(&mode) {
        return Err("expected a memory scenario and at least one world".into());
    }
    let mut handles = Vec::new();
    for path in paths {
        let writer = World::open(Path::new(path))?;
        let reader = if mode.starts_with("shared-") {
            Some(World::open_read_only(Path::new(path))?)
        } else {
            None
        };
        if mode == "rotated-worker" {
            World::open_read_only(Path::new(path))?.checkpoint()?;
        }
        handles.push((writer, reader));
    }
    let steady = pss()?;
    let finished = AtomicBool::new(false);
    let barrier = Barrier::new(paths.len());
    let (peak, observations, rows) = thread::scope(|s| -> Result<_> {
        let sampler = s.spawn(|| -> std::io::Result<_> {
            let mut peak = steady;
            let mut samples = 0;
            while !finished.load(Ordering::Acquire) {
                peak = peak.max(pss()?);
                samples += 1;
                thread::sleep(Duration::from_millis(2));
            }
            Ok((peak, samples))
        });
        let mut writers = Vec::new();
        for ((w, reader), path) in handles.iter_mut().zip(paths) {
            let barrier = &barrier;
            writers.push(s.spawn(move || -> std::result::Result<_, String> {
                barrier.wait();
                let pace = Duration::from_millis(5);
                if mode == "writer-worker" {
                    let (writes, sample) =
                        checkpoint_load::with_writer_delta(w, pace).map_err(|e| e.to_string())?;
                    Ok((writes.len(), sample.status))
                } else if mode.ends_with("worker") {
                    let (writes, sample) = checkpoint_load::with_checkpoint(
                        w,
                        Path::new(path),
                        pace,
                        mode != "full-worker",
                        reader.as_ref(),
                    )
                    .map_err(|e| e.to_string())?;
                    Ok((writes.len(), sample.status))
                } else {
                    let end = Instant::now() + Duration::from_millis(400);
                    let writes = checkpoint_load::writes(w, pace, |_| Instant::now() < end)
                        .map_err(|e| e.to_string())?;
                    Ok((writes.len(), "baseline"))
                }
            }));
        }
        let rows: Vec<_> = writers.into_iter().map(|w| w.join()).collect();
        finished.store(true, Ordering::Release);
        let (peak, n) = sampler.join().map_err(|_| "PSS sampler panicked")??;
        let rows = rows
            .into_iter()
            .map(|r| r.map_err(|_| "writer panicked".to_owned())?)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok((peak, n, rows))
    })?;
    let commits: usize = rows.iter().map(|r| r.0).sum();
    let status = rows.iter().map(|r| r.1).collect::<Vec<_>>().join("+");
    println!("{steady},{peak},{observations},{commits},{status}");
    Ok(())
}

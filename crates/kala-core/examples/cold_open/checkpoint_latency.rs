//! Matched paced writers with repeated delta publication throughout the writer arm.
use super::{Result, World, checkpoint_load};
use kala_core::log::{LogHook, Phase, on_log_hook, take_phase_nanos};
use kala_core::{Tick, Value};
use std::cell::Cell;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::rc::Rc;
use std::sync::Barrier;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn delta_magic(path: &Path) -> std::io::Result<bool> {
    let mut name = path.as_os_str().to_owned();
    name.push(".checkpoint.1");
    let mut magic = [0; 8];
    File::open(name)?.read_exact(&mut magic)?;
    Ok(&magic == b"KALADL01")
}

fn publish(reader: &World) -> std::result::Result<&'static str, kala_core::Error> {
    let synced = Rc::new(Cell::new(false));
    let observer = Rc::clone(&synced);
    on_log_hook(LogHook::CheckpointSynced, move || observer.set(true));
    match reader.checkpoint_incremental(25) {
        Ok(_) => Ok("ok"),
        Err(kala_core::Error::WorldLocked) => Ok(if synced.get() {
            "world_locked_after_sync"
        } else {
            "world_locked_before_sync"
        }),
        Err(e) => Err(e),
    }
}

fn publish_delta_image(
    image: kala_core::DeltaImage,
) -> std::result::Result<&'static str, kala_core::Error> {
    let synced = Rc::new(Cell::new(false));
    let observer = Rc::clone(&synced);
    on_log_hook(LogHook::CheckpointSynced, move || observer.set(true));
    match image.publish() {
        Ok(Ok(_)) => Ok("ok"),
        Ok(Err(_)) => Ok("not_applicable"),
        Err(kala_core::Error::WorldLocked) => Ok(if synced.get() {
            "world_locked_after_sync"
        } else {
            "world_locked_before_sync"
        }),
        Err(e) => Err(e),
    }
}

pub(super) fn sample(mode: &str, path: &Path) -> Result<()> {
    if mode == "lock-diagnostic" {
        // Hold the same OS lock as a syncing writer, on a disposable journal.
        let reader = World::open_read_only(path)?;
        let holder = File::options().read(true).write(true).open(path)?;
        holder.lock()?;
        let start = Instant::now();
        let status = publish(&reader)?;
        let wait = start.elapsed();
        holder.unlock()?;
        let retry = publish(&reader)?;
        println!("{status},{},{retry}", wait.as_micros());
        assert_eq!((status, retry), ("world_locked_before_sync", "ok"));
        return Ok(());
    }
    if let Some(mode) = mode.strip_suffix("-phases") {
        return phases(mode, path);
    }
    if !matches!(mode, "worker" | "alone") {
        return Err("expected worker or alone".into());
    }
    let mut w = World::open(path)?;
    let done = AtomicBool::new(false);
    let start = Barrier::new(2);
    let (mut writes, (publications, status)) = thread::scope(|scope| -> Result<_> {
        let job = scope.spawn(|| -> std::result::Result<_, String> {
            start.wait();
            let mut count = 0;
            while mode == "worker" && !done.load(Ordering::Acquire) {
                let reader = World::open_read_only(path).map_err(|e| e.to_string())?;
                let status = publish(&reader).map_err(|e| e.to_string())?;
                if status != "ok" {
                    return Ok((count, status));
                }
                if !delta_magic(path).map_err(|e| e.to_string())? {
                    return Err("expected delta, got full checkpoint".into());
                }
                count += 1;
            }
            Ok((count, "ok"))
        });
        start.wait();
        let writes = checkpoint_load::writes(&mut w, Duration::from_millis(5), |n| n < 400);
        done.store(true, Ordering::Release);
        let status = job.join().map_err(|_| "worker panicked")??;
        Ok((writes?, status))
    })?;
    assert_eq!(writes.len(), 400);
    writes.sort_unstable();
    let percentile = |p: usize| writes[(p * writes.len()).div_ceil(100) - 1].as_micros();
    println!(
        "{},{publications},{status},{},{},{}",
        writes.len(),
        percentile(50),
        percentile(95),
        percentile(100)
    );
    Ok(())
}

/// One worker activity, in microseconds since the arm started, with the
/// time the worker thread spent in each [`Phase`] during it.
struct Window {
    kind: &'static str,
    start: u128,
    end: u128,
    phases: [u64; 10],
}

/// The same paced writer and worker as [`sample`], reporting where each
/// commit's time went and which worker activity it overlapped. One `commit`
/// row per commit and one `worker` row per reader open or publication, with
/// the phase columns of the header in microseconds.
fn phases(mode: &str, path: &Path) -> Result<()> {
    if !matches!(mode, "worker" | "writer-delta" | "alone") {
        return Err("expected worker-phases, writer-delta-phases or alone-phases".into());
    }
    let w = World::open(path)?;
    let guide = w.entity_by_handle("guide").ok_or("missing guide")?;
    let mut tick = w.latest_tick().0;
    let shared_w = Mutex::new(w);
    let done = AtomicBool::new(false);
    let start = Barrier::new(2);
    let windows = Mutex::new(Vec::new());
    let epoch = Instant::now();
    let micros = |nanos: u64| nanos / 1_000;
    let commits = thread::scope(|scope| -> Result<_> {
        let job = scope.spawn(|| -> std::result::Result<(), String> {
            start.wait();
            let record = |kind, began: Instant| {
                windows.lock().unwrap().push(Window {
                    kind,
                    start: began.duration_since(epoch).as_micros(),
                    end: epoch.elapsed().as_micros(),
                    phases: take_phase_nanos(),
                });
            };
            while !done.load(Ordering::Acquire) {
                if mode == "worker" {
                    let began = Instant::now();
                    let reader = World::open_read_only(path).map_err(|e| e.to_string())?;
                    record("open", began);
                    let began = Instant::now();
                    let status = publish(&reader).map_err(|e| e.to_string())?;
                    record(status, began);
                    if status != "ok" {
                        break;
                    }
                } else if mode == "writer-delta" {
                    let began = Instant::now();
                    let extracted = {
                        let guard = shared_w.lock().unwrap();
                        guard
                            .checkpoint_delta_image(25)
                            .map_err(|e| e.to_string())?
                    };
                    record("delta_image", began);
                    match extracted {
                        Ok(image) => {
                            let began = Instant::now();
                            let status = publish_delta_image(image).map_err(|e| e.to_string())?;
                            record(status, began);
                            if status != "ok" {
                                break;
                            }
                        }
                        Err(_) => {
                            let began = Instant::now();
                            let reader = World::open_read_only(path).map_err(|e| e.to_string())?;
                            record("open", began);
                            let began = Instant::now();
                            let status = publish(&reader).map_err(|e| e.to_string())?;
                            record(status, began);
                            if status != "ok" {
                                break;
                            }
                        }
                    }
                } else {
                    break;
                }
            }
            Ok(())
        });
        start.wait();
        take_phase_nanos();
        let mut commits = Vec::new();
        while commits.len() < 400 {
            tick += 1;
            let began = Instant::now();
            let result = {
                let mut guard = shared_w.lock().unwrap();
                guard.assert(guide, "score", Value::I64(tick), Some(Tick(tick)))?
            };
            let elapsed = began.elapsed();
            assert_eq!(result.changed, 1);
            commits.push((
                began.duration_since(epoch).as_micros(),
                elapsed.as_micros(),
                take_phase_nanos(),
            ));
            if let Some(rest) = Duration::from_millis(5).checked_sub(elapsed) {
                thread::sleep(rest);
            }
        }
        done.store(true, Ordering::Release);
        job.join().map_err(|_| "worker panicked")??;
        Ok(commits)
    })?;
    let names = Phase::ALL.map(|p| format!("{p:?}")).join(",");
    println!("row,kind,start_us,total_us,{names}");
    let windows = windows.into_inner().unwrap();
    for (began, total, spent) in commits {
        let end = began + total;
        let mut during: Vec<&str> = windows
            .iter()
            .filter(|w| w.start < end && began < w.end)
            .map(|w| w.kind)
            .collect();
        during.dedup();
        let during = if during.is_empty() {
            "quiet".to_owned()
        } else {
            during.join("+")
        };
        let spent = spent.map(|n| micros(n).to_string()).join(",");
        println!("commit,{during},{began},{total},{spent}");
    }
    for w in windows {
        let spent = w.phases.map(|n| micros(n).to_string()).join(",");
        println!("worker,{},{},{},{spent}", w.kind, w.start, w.end - w.start);
    }
    Ok(())
}

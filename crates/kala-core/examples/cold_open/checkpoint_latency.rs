//! Matched paced writers with repeated delta publication throughout the writer arm.
use super::{Result, World, checkpoint_load};
use kala_core::log::{LogHook, on_log_hook};
use std::cell::Cell;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::rc::Rc;
use std::sync::Barrier;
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

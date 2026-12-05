//! Exercise saved checkpoint settings through the daemon's normal entry point.
#![cfg(unix)]
mod common;
#[path = "common/serving.rs"]
mod serving;
use common::{VARROW, kala, stderr};
use kala_core::World;
use std::time::{Duration, Instant};

#[test]
fn size_interval_and_shutdown_checkpoint_dirty_worlds() {
    for trigger in ["size", "interval", "shutdown"] {
        let dir = tempfile::tempdir().unwrap();
        let server = dir.path().to_str().unwrap();
        let path = dir.path().join("varrow.kala");
        let run = |args: &[&str]| {
            let out = kala(args.iter().copied());
            assert!(out.status.success(), "{}", stderr(&out));
        };
        run(&["load", VARROW, path.to_str().unwrap()]);
        let bytes = std::fs::metadata(&path).unwrap().len();
        match trigger {
            "size" => run(&["config", "set", server, "checkpoint-log-size", "1"]),
            "interval" => run(&["config", "set", server, "checkpoint-interval", "1"]),
            _ => {}
        }
        let mut process = serving::Serving::start(dir.path(), &["127.0.0.1:0"], &[]);
        if trigger != "shutdown" {
            let deadline = Instant::now() + Duration::from_secs(12);
            while World::checkpoint_offset(&path) != Some(bytes) {
                assert!(Instant::now() < deadline, "{trigger}: {}", process.stderr());
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        assert!(process.signal("-TERM").success());
        assert_eq!(World::checkpoint_offset(&path), Some(bytes));
    }
}

#[test]
fn cli_shutdown_override_takes_precedence_over_saved_setting() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("varrow.kala");
    let out = kala(["load", VARROW, path.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = kala([
        "config",
        "set",
        dir.path().to_str().unwrap(),
        "checkpoint-on-shutdown",
        "true",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let mut process = serving::Serving::start(
        dir.path(),
        &["127.0.0.1:0"],
        &["--checkpoint-on-shutdown", "false"],
    );
    assert!(process.signal("-TERM").success());
    assert_eq!(World::checkpoint_offset(&path), None);
}

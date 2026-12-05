//! A capture must never export a write that later fails fsync and rolls back.
use kala_core::log::archive;
use kala_core::{Schema, World};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn archive_waits_for_a_writer_to_settle_before_copying_its_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let world = dir.path().join("source");
    let base = dir.path().join("base");
    let mut open = World::create(&world, Schema::new().node_type("PERSON")).unwrap();
    fs::copy(&world, &base).unwrap();
    let before = fs::metadata(&world).unwrap().len();
    open.create_entity("PERSON", Some("one")).unwrap();
    drop(open);
    let committed = fs::read(&world).unwrap();
    let mut writer = OpenOptions::new().append(true).open(&world).unwrap();
    writer.lock().unwrap();
    writer.set_len(before).unwrap();
    writer.write_all(&committed[before as usize..]).unwrap();
    let (started, wait_start) = mpsc::channel();
    let (done, result) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            started.send(()).unwrap();
            done.send(archive::export(&world, &base, Vec::new()))
                .unwrap();
        });
        wait_start.recv().unwrap();
        assert!(matches!(
            result.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        writer.set_len(before).unwrap();
        writer.sync_all().unwrap();
        writer.unlock().unwrap();
        assert_eq!(
            result
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap(),
            None
        );
    });
}

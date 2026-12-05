//! The journal's OS lock is released even when the Bolt server cannot clean up.
#![cfg(unix)]
#[path = "common/bolt.rs"]
mod bolt;
mod common;
#[path = "common/serving.rs"]
mod serving;
use common::{VARROW, kala, stderr};
use kala_bolt::packstream::{Value, encode};
use kala_core::World;
use std::{net::TcpStream, time::Duration};

#[test]
fn cli_writer_retries_after_server_dies_with_a_staged_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("varrow.kala");
    let load = kala(["load", VARROW, path.to_str().unwrap()]);
    assert!(load.status.success(), "{}", stderr(&load));
    let before = std::fs::read(&path).unwrap();
    let mut server = serving::Serving::start(dir.path(), &["127.0.0.1:0"], &[]);
    let mut stream = TcpStream::connect(&server.addresses[0]).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    bolt::log_on(&mut stream);
    let map = |key: &str, value| Value::Map([(key.to_owned(), value)].into());
    let mut send = |tag, fields| {
        bolt::send(
            &mut stream,
            &encode(&Value::Structure(tag, fields)).unwrap(),
        );
        bolt::success(&mut stream);
    };
    send(
        0x11,
        vec![map(
            "tx_metadata",
            map("concurrency_mode", Value::String("pessimistic".into())),
        )],
    );
    send(
        0x10,
        vec![
            Value::String("// kala:datalog\n[:create :CHARACTER :uncommitted]".into()),
            Value::Map(Default::default()),
            Value::Map(Default::default()),
        ],
    );
    let script = dir.path().join("direct.edn");
    std::fs::write(&script, "[:create :CHARACTER :after_crash]").unwrap();
    let attempt = || {
        kala([
            "transact",
            path.to_str().unwrap(),
            script.to_str().unwrap(),
            "--busy-timeout",
            "50ms",
        ])
    };
    let locked = attempt();
    assert!(!locked.status.success());
    assert!(stderr(&locked).contains("lock"), "{}", stderr(&locked));
    assert!(!server.signal("-KILL").success());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let retry = attempt();
    assert!(retry.status.success(), "{}", stderr(&retry));
    let world = World::open_read_only(&path).unwrap();
    assert!(world.entity_by_handle("after_crash").is_some());
    assert!(world.entity_by_handle("uncommitted").is_none());
}

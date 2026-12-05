#![cfg(unix)]
#[path = "common/client.rs"]
mod client;
mod common;

use client::{Client, map, string};
use common::{Running, VARROW};
use kala_bolt::{Server, ServerConfig};
use kala_core::{Schema, World};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

fn config(primary: &Path) -> ServerConfig {
    ServerConfig {
        listen: vec!["127.0.0.1:0".parse().unwrap()],
        default_db: Some("varrow".into()),
        read_only: true,
        standby_from: Some(primary.to_owned()),
        ..Default::default()
    }
}

#[test]
fn serves_the_followed_world_and_rejects_direct_and_bolt_writes() {
    let primary = tempfile::tempdir().unwrap();
    let source = primary.path().join("varrow.kala");
    let mut world = kala_fixture::load_fixture_to(VARROW, &source).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("varrow.kala");
    let server = Server::bind_accounts(dir.path(), config(primary.path())).unwrap();
    let server = Running::from_server(dir, server);
    assert_eq!(fs::read(&local).unwrap(), fs::read(&source).unwrap());
    assert_eq!(
        fs::metadata(&local).unwrap().permissions().mode() & 0o777,
        0o400
    );
    assert!(World::open(&local).is_err());
    let mut client = Client::ready(&server);
    assert_eq!(client.query(client::ALLIES).len(), 2);
    client.send(
        0x10,
        vec![
            string("// kala:datalog\n[:assert :greg :alias \"Ned\" :at 300]"),
            map(&[]),
            map(&[]),
        ],
    );
    client.failure("Neo.ClientError.Security.Forbidden");
    client.reset();
    // A disconnected source leaves the previously applied read snapshot available.
    let offline = primary.path().join("detached");
    fs::rename(&source, &offline).unwrap();
    std::thread::sleep(Duration::from_millis(650));
    assert_eq!(client.query(client::ALLIES).len(), 2);
    fs::rename(&offline, &source).unwrap();
    let primary_server = Server::bind_accounts(
        primary.path(),
        ServerConfig {
            listen: vec!["127.0.0.1:0".parse().unwrap()],
            default_db: Some("varrow".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let primary_server = Running::from_server(primary, primary_server);
    let mut primary_client = Client::ready(&primary_server);
    primary_client.query("// kala:datalog\n[:assert :greg :alias \"via Bolt\" :at 300]");
    let who = world
        .create_entity("CHARACTER", Some("standby_observed"))
        .unwrap();
    world
        .assert(
            who,
            "name",
            kala_core::Value::Str("visible on replica".into()),
            Some(kala_core::Tick(-210)),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !client
        .query(client::NAMES)
        .iter()
        .flatten()
        .any(|v| *v == string("visible on replica"))
    {
        assert!(Instant::now() < deadline, "async apply timed out");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(fs::read(&local).unwrap(), fs::read(&source).unwrap());
}

#[test]
fn restart_verifies_durable_watermark_and_refuses_unmanaged_or_diverged_worlds() {
    let primary = tempfile::tempdir().unwrap();
    let source = primary.path().join("varrow.kala");
    let mut primary_world = World::create(&source, Schema::new().node_type("PERSON")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(primary.path());
    assert!(Server::bind_accounts(primary.path(), cfg.clone()).is_err());
    assert!(!primary.path().join("system.kala").exists());
    assert!(!primary.path().join(".kala-standby.lock").exists());
    let local = dir.path().join("varrow.kala");
    fs::copy(&source, &local).unwrap();
    assert!(Server::bind(dir.path(), cfg.clone()).is_err());
    fs::remove_file(&local).unwrap();
    let server = Server::bind(dir.path(), cfg.clone()).unwrap();
    assert!(
        Server::bind(dir.path(), cfg.clone()).is_err(),
        "only one follower"
    );
    drop(server);
    primary_world.create_entity("PERSON", Some("fred")).unwrap();
    drop(Server::bind(dir.path(), cfg.clone()).unwrap());
    assert_eq!(fs::read(&source).unwrap(), fs::read(&local).unwrap());
    assert!(
        Server::bind(
            dir.path(),
            ServerConfig {
                standby_from: None,
                read_only: false,
                ..cfg.clone()
            }
        )
        .is_err(),
        "implicit promotion"
    );
    // Loss of the local image cannot erase the watermark or permit a new fork.
    fs::remove_file(&local).unwrap();
    drop(primary_world);
    fs::remove_file(&source).unwrap();
    let mut fork = World::create(&source, Schema::new().node_type("PERSON")).unwrap();
    fork.create_entity("PERSON", Some("bert")).unwrap();
    assert!(Server::bind(dir.path(), cfg).is_err());
    assert!(!local.exists());
}

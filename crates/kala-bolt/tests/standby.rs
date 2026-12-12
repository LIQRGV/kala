#![cfg(unix)]
#[path = "common/client.rs"]
mod client;
mod common;

use client::{Client, map, string};
use common::{Running, VARROW};
use kala_bolt::{Server, ServerConfig, StandbyBench};
use kala_core::{Schema, World};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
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

#[test]
fn incremental_refresh_preserves_inode_and_mode_across_commits() {
    let primary = tempfile::tempdir().unwrap();
    let source = primary.path().join("varrow.kala");
    let mut primary_world = kala_fixture::load_fixture_to(VARROW, &source).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("varrow.kala");
    let cfg = config(primary.path());

    let mut standby = StandbyBench::prepare(dir.path(), &cfg).unwrap().unwrap();
    let meta0 = fs::symlink_metadata(&local).unwrap();
    let inode0 = (meta0.dev(), meta0.ino());
    assert_eq!(meta0.permissions().mode() & 0o777, 0o400);

    for i in 0..3 {
        let who = primary_world
            .create_entity("CHARACTER", Some(&format!("inc_{i}")))
            .unwrap();
        primary_world
            .assert(
                who,
                "name",
                kala_core::Value::Str(format!("Incremental {i}")),
                Some(kala_core::Tick(-210 - i)),
            )
            .unwrap();
        standby.refresh().unwrap();

        let meta = fs::symlink_metadata(&local).unwrap();
        assert_eq!((meta.dev(), meta.ino()), inode0);
        assert_eq!(meta.permissions().mode() & 0o777, 0o400);
        assert_eq!(fs::read(&local).unwrap(), fs::read(&source).unwrap());
        assert_eq!(standby.applied_tx(), primary_world.latest_tx().0);
    }

    // Read-only server opened on the local directory serves the incrementally appended state.
    drop(standby);
    let server = Server::bind_accounts(dir.path(), cfg).unwrap();
    let running = Running::from_server(dir, server);
    let mut client = Client::ready(&running);
    let names = client.query(client::NAMES);
    for i in 0..3 {
        assert!(
            names
                .iter()
                .flatten()
                .any(|v| *v == string(&format!("Incremental {i}")))
        );
    }
}

#[test]
fn incremental_refresh_rejects_in_place_primary_truncation_and_leaves_local_intact() {
    let primary = tempfile::tempdir().unwrap();
    let source = primary.path().join("varrow.kala");
    let mut primary_world = World::create(&source, Schema::new().node_type("PERSON")).unwrap();
    primary_world
        .create_entity("PERSON", Some("alice"))
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("varrow.kala");
    let cfg = config(primary.path());

    let mut standby = StandbyBench::prepare(dir.path(), &cfg).unwrap().unwrap();
    primary_world.create_entity("PERSON", Some("bob")).unwrap();
    standby.refresh().unwrap();
    let good_bytes = fs::read(&local).unwrap();
    let good_tx = standby.applied_tx();
    drop(primary_world);

    // Truncate the primary in place before the last verified transaction.
    let truncated_len = good_bytes.len() as u64 - 8;
    let file = OpenOptions::new().write(true).open(&source).unwrap();
    file.set_len(truncated_len).unwrap();
    file.sync_all().unwrap();
    drop(file);

    assert!(standby.refresh().is_err());
    assert_eq!(fs::read(&local).unwrap(), good_bytes);
    assert_eq!(standby.applied_tx(), good_tx);
}

#[test]
fn primary_inode_replacement_falls_back_cleanly() {
    let primary = tempfile::tempdir().unwrap();
    let source = primary.path().join("varrow.kala");
    let mut primary_world = World::create(&source, Schema::new().node_type("PERSON")).unwrap();
    primary_world
        .create_entity("PERSON", Some("alice"))
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("varrow.kala");
    let cfg = config(primary.path());

    let mut standby = StandbyBench::prepare(dir.path(), &cfg).unwrap().unwrap();
    let old_ino = fs::symlink_metadata(&local).unwrap().ino();
    drop(primary_world);

    // Replace primary inode with a copy extending the verified prefix by one commit.
    let replacement = primary.path().join("replacement.kala");
    fs::copy(&source, &replacement).unwrap();
    let mut new_primary = World::open(&replacement).unwrap();
    new_primary.create_entity("PERSON", Some("carol")).unwrap();
    drop(new_primary);
    fs::rename(&replacement, &source).unwrap();

    standby.refresh().unwrap();
    assert_eq!(fs::read(&local).unwrap(), fs::read(&source).unwrap());
    assert_ne!(fs::symlink_metadata(&local).unwrap().ino(), old_ino);
    assert_eq!(
        fs::symlink_metadata(&local).unwrap().permissions().mode() & 0o777,
        0o400
    );

    // Replace primary inode with a completely diverged journal -> must fail and preserve local.
    let kept = fs::read(&local).unwrap();
    let fork_path = primary.path().join("fork.kala");
    let mut fork = World::create(&fork_path, Schema::new().node_type("PERSON")).unwrap();
    fork.create_entity("PERSON", Some("mallory")).unwrap();
    drop(fork);
    fs::rename(&fork_path, &source).unwrap();

    assert!(standby.refresh().is_err());
    assert_eq!(fs::read(&local).unwrap(), kept);
}

#[test]
fn crash_with_local_ahead_of_watermark_recovers_on_restart() {
    let primary = tempfile::tempdir().unwrap();
    let source = primary.path().join("varrow.kala");
    let mut primary_world = World::create(&source, Schema::new().node_type("PERSON")).unwrap();
    primary_world
        .create_entity("PERSON", Some("alice"))
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("varrow.kala");
    let mark = dir.path().join(".varrow.standby");
    let cfg = config(primary.path());

    let mut standby = StandbyBench::prepare(dir.path(), &cfg).unwrap().unwrap();
    let stale_mark = fs::read(&mark).unwrap();

    primary_world.create_entity("PERSON", Some("bob")).unwrap();
    standby.refresh().unwrap();
    let current_mark = fs::read(&mark).unwrap();
    assert_ne!(stale_mark, current_mark);
    drop(standby);

    // Simulate crash after durable local append + fsync but before watermark rename.
    fs::write(&mark, &stale_mark).unwrap();

    let restarted = StandbyBench::prepare(dir.path(), &cfg).unwrap().unwrap();
    assert_eq!(restarted.applied_tx(), primary_world.latest_tx().0);
    assert_eq!(fs::read(&local).unwrap(), fs::read(&source).unwrap());
    assert_eq!(fs::read(&mark).unwrap(), current_mark);
    assert_eq!(
        fs::symlink_metadata(&local).unwrap().permissions().mode() & 0o777,
        0o400
    );
}

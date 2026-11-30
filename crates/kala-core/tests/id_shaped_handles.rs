//! A handle can never be mistaken for an ID: one that has the shape of an
//! entity or edge ID is refused, on live writes and in a log.
mod common;

use kala_core::*;
use std::fs;

#[test]
fn a_handle_shaped_like_an_id_is_refused_before_commit() {
    let mut world = World::in_memory(Schema::new().node_type("NPC")).unwrap();
    for handle in ["NPC#12", "edge#3", "ROOM#7", "a#b#44", "#5"] {
        let before = world.latest_tx();
        let mut tx = world.begin();
        tx.create_entity("NPC", Some("staged")).unwrap();
        let error = tx
            .create_entity("NPC", Some(handle))
            .expect_err("accepted an ID-shaped handle");
        assert_eq!(error, Error::IdShapedHandle(handle.to_owned()));
        let message = error.to_string();
        assert!(
            message.contains(handle) && message.contains("an ID"),
            "{message}"
        );
        assert_eq!(tx.commit(), Err(Error::TransactionAborted));
        assert_eq!(world.latest_tx(), before);
        assert!(world.entity_by_handle("staged").is_none());
        assert!(world.create_entity("NPC", Some(handle)).is_err());
    }
    // What can never be an ID stays a handle: no sequence, a leading zero,
    // a zero, text after the digits.
    for handle in ["room#", "room#07", "room#0", "room#7b", "number7", "#"] {
        world.create_entity("NPC", Some(handle)).unwrap();
        assert!(world.entity_by_handle(handle).is_some(), "{handle}");
    }
}

#[test]
fn an_id_shaped_handle_in_a_log_reports_the_handle_and_recovery_steps() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut world = World::create(&path, Schema::new().node_type("NPC")).unwrap();
    world.create_entity("NPC", Some("NPC_12")).unwrap();
    drop(world);
    let mut bytes = fs::read(&path).unwrap();
    let start = bytes
        .windows(6)
        .position(|window| window == b"NPC_12")
        .unwrap();
    bytes[start..start + 6].copy_from_slice(b"NPC#12");
    common::rechain(&mut bytes, 0);
    fs::write(&path, &bytes).unwrap();
    let Err(error) = World::open_read_only(&path) else {
        panic!("a log with an ID-shaped handle opened")
    };
    assert!(matches!(error, Error::Corrupt(_)), "{error}");
    let text = error.to_string();
    for expected in ["NPC#12", "an ID", "dump", "older", "rename", "reload"] {
        assert!(text.contains(expected), "missing {expected} in {text}");
    }
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

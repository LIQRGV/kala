mod common;

use common::{code, kala, parse_one_json, stderr, stdout};
use kala_core::{Schema, World};
use std::fs;

#[test]
fn checkpoint_command_and_doctor_leave_journal_intact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut world = World::create(&path, Schema::new().node_type("PERSON")).unwrap();
    world.create_entity("PERSON", Some("scout")).unwrap();
    let before = fs::read(&path).unwrap();
    let path = path.to_str().unwrap();
    let output = kala(["checkpoint", path]);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert_eq!(stdout(&kala(["doctor", path])), "clean\n");
    let slot = dir.path().join("world.kala.checkpoint.0");
    fs::write(&slot, b"incomplete").unwrap();
    let output = kala(["doctor", path, "--json"]);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let report = parse_one_json(&stdout(&output));
    assert_eq!(report["warnings"][0]["kind"], "checkpoint_mismatch");
    assert_eq!(report["errors"].as_array().unwrap().len(), 0);
    assert_eq!(report["clean"], false);
    assert_eq!(fs::read(slot).unwrap(), b"incomplete");
    assert_eq!(fs::read(path).unwrap(), before);
}

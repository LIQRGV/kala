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

#[test]
fn doctor_reports_a_damaged_delta_published_from_a_writer_image() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut world = World::create(&path, Schema::new().node_type("PERSON")).unwrap();
    for n in 0..64 {
        world
            .create_entity("PERSON", Some(&format!("p{n}")))
            .unwrap();
    }
    world.checkpoint().unwrap();
    drop(world);
    let mut writer = World::open(&path).unwrap();
    writer.create_entity("PERSON", Some("scout")).unwrap();
    let image = writer.checkpoint_delta_image(100).unwrap().unwrap();
    assert_eq!(image.publish().unwrap(), Ok(image.end()));
    drop(writer);
    let before = fs::read(&path).unwrap();
    let slot = dir.path().join("world.kala.checkpoint.1");
    let mut delta = fs::read(&slot).unwrap();
    assert_eq!(&delta[..8], b"KALADL01");
    let path = path.to_str().unwrap();
    assert_eq!(stdout(&kala(["doctor", path])), "clean\n");
    *delta.last_mut().unwrap() ^= 1;
    fs::write(&slot, &delta).unwrap();
    let output = kala(["doctor", path, "--json"]);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let report = parse_one_json(&stdout(&output));
    assert_eq!(report["warnings"].as_array().unwrap().len(), 1);
    assert_eq!(report["warnings"][0]["kind"], "checkpoint_mismatch");
    assert_eq!(report["errors"].as_array().unwrap().len(), 0);
    assert_eq!(fs::read(slot).unwrap(), delta);
    assert_eq!(fs::read(path).unwrap(), before);
}

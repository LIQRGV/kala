//! Verify archive and point-in-time recovery via the executable.
mod common;
use common::{code, kala, stderr, stdout};
use kala_core::{Schema, World};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::Output;

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
}
fn archive(source: &Path, base: &Path, dest: &Path) -> Output {
    kala(["archive", s(source), "--after", s(base), "-o", s(dest)])
}
fn recover(base: &Path, segments: &[&Path], target: &str, dest: &Path) -> Output {
    let mut args = vec!["recover", s(base)];
    args.extend(segments.iter().map(|p| s(p)));
    args.extend(["--through", target, "-o", s(dest)]);
    kala(args)
}
fn ok(out: Output) {
    assert_eq!(code(&out), 0, "{}", stderr(&out));
}
fn fail(out: Output) {
    assert_ne!(code(&out), 0, "{}", stdout(&out));
}

#[test]
fn committed_ranges_restore_exact_bytes_and_never_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let p = |name| dir.path().join(name);
    let (source, base, first, second) = (p("world.kala"), p("base.kala"), p("1.seg"), p("2.seg"));
    let mut world = World::create(&source, Schema::new().node_type("PERSON")).unwrap();
    ok(recover(&source, &[], "0", &base));
    world.create_entity("PERSON", Some("one")).unwrap();
    let at_one = fs::read(&source).unwrap();
    world.create_entity("PERSON", Some("two")).unwrap();
    ok(archive(&source, &base, &first));
    world.create_entity("PERSON", Some("three")).unwrap();
    ok(archive(&source, &first, &second));
    ok(archive(&source, &second, &p("empty")));
    assert!(!p("empty").exists());

    let out = p("restored.kala");
    ok(recover(&base, &[&first, &second], "1", &out));
    assert_eq!(fs::read(&out).unwrap(), at_one);
    fail(recover(&base, &[&first, &second], "3", &out));
    assert_eq!(fs::read(&out).unwrap(), at_one);
    ok(recover(&base, &[&first, &second, &first], "3", &p("full")));
    assert_eq!(fs::read(p("full")).unwrap(), fs::read(&source).unwrap());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [&base, &first, &second, &out] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    let missing = p("missing");
    fail(recover(&base, &[&second], "0", &missing));
    fail(recover(&base, &[&first, &second], "4", &missing));
    fail(recover(&out, &[], "0", &missing));
    fail(recover(&base, &[], "0", &p("system.kala")));
    assert!(!missing.exists());
    assert!(!p("system.kala").exists());

    let divergent = p("fork.kala");
    fs::copy(&base, &divergent).unwrap();
    let mut fork = World::open(&divergent).unwrap();
    fork.create_entity("PERSON", Some("new")).unwrap();
    fork.create_entity("PERSON", Some("two")).unwrap();
    ok(archive(&divergent, &base, &p("fork.seg")));
    fail(recover(&base, &[&p("fork.seg"), &second], "3", &missing));
    fail(archive(&divergent, &first, &missing));
    assert!(!missing.exists());

    let mut broken = fs::read(&second).unwrap();
    broken.pop();
    fs::write(&second, broken).unwrap();
    fail(recover(&base, &[&first, &second], "1", &missing));
    assert!(!missing.exists());
}

#[test]
fn live_torn_tail_is_excluded_and_damage_stops_export() {
    let dir = tempfile::tempdir().unwrap();
    let p = |name| dir.path().join(name);
    let (source, base, seg) = (p("live"), p("base"), p("seg"));
    let mut world = World::create(&source, Schema::new().node_type("PERSON")).unwrap();
    fs::copy(&source, &base).unwrap();
    world.create_entity("PERSON", Some("one")).unwrap();
    drop(world);
    let mut intact = fs::read(&source).unwrap();
    OpenOptions::new()
        .append(true)
        .open(&source)
        .unwrap()
        .write_all(&[7, 2])
        .unwrap();
    ok(archive(&source, &base, &seg));
    ok(recover(&base, &[&seg], "1", &p("result")));
    assert_eq!(fs::read(p("result")).unwrap(), intact);
    *intact.last_mut().unwrap() ^= 1;
    fs::write(&source, intact).unwrap();
    fail(archive(&source, &base, &p("new")));
    assert!(!p("new").exists());
}

#[test]
fn directory_archival_resumes_after_interruption_and_checks_its_saved_cursor() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    fn until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for archive");
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    let root = tempfile::tempdir().unwrap();
    let world = root.path().join("story.kala");
    let dir = root.path().join("archive");
    let out = root.path().join("recovered");
    let mut w = World::create(&world, Schema::new().node_type("PERSON")).unwrap();
    let args = ["archive", s(&world), "--directory", s(&dir)];
    ok(kala(args));
    let base_cursor = fs::read(dir.join("cursor.json")).unwrap();
    let follower = Child(
        Command::new(env!("CARGO_BIN_EXE_kala"))
            .args(args)
            .arg("--follow")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    w.create_entity("PERSON", Some("one")).unwrap();
    let one = dir.join(format!("{:020}-{:020}.seg", 1, 1));
    until(|| one.exists() && fs::read(dir.join("cursor.json")).is_ok_and(|s| s != base_cursor));
    fail(kala(args));
    drop(follower);
    let current = fs::read(dir.join("cursor.json")).unwrap();
    // A crash after fsync of the segment and before updating its cursor
    // leaves a complete next segment. The next pass must adopt exactly it.
    fs::write(dir.join("cursor.json"), base_cursor).unwrap();
    ok(kala(args));
    assert_eq!(fs::read(dir.join("cursor.json")).unwrap(), current);
    w.create_entity("PERSON", Some("two")).unwrap();
    ok(kala(args));
    let two = dir.join(format!("{:020}-{:020}.seg", 2, 2));
    ok(recover(&dir.join("base.kala"), &[&one, &two], "2", &out));
    assert_eq!(fs::read(&out).unwrap(), fs::read(&world).unwrap());
    let before = fs::read(dir.join("cursor.json")).unwrap();
    fs::remove_file(&two).unwrap();
    fail(kala(args));
    assert_eq!(fs::read(dir.join("cursor.json")).unwrap(), before);
    assert!(!two.exists());
}

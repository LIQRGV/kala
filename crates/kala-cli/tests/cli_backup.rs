//! Recovery drills use disposable worlds, a fresh server root and the real CLI.
#[path = "common/bolt.rs"]
mod bolt;
mod common;
#[path = "common/serving.rs"]
mod serving;

use common::{VARROW, feed, kala, stderr, stdout};
use kala_bolt::packstream::{Value, encode};
use kala_core::World;
use serde_json::{Value as Json, json};
use std::fs;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

fn path(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn ok(o: Output) -> Output {
    assert!(o.status.success(), "{}", stderr(&o));
    o
}

fn source(root: &Path) -> PathBuf {
    let server = root.join("server");
    fs::create_dir(&server).unwrap();
    ok(kala(["load", VARROW, path(&server.join("varrow.kala"))]));
    server
}

fn transfer(command: &str, input: &Path, dest: &Path) -> Output {
    kala([command, path(input), "-o", path(dest)])
}

fn manifest(bundle: &Path) -> Json {
    serde_json::from_slice(&fs::read(bundle.join("manifest.json")).unwrap()).unwrap()
}

fn sha256(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn assert_restored_login(server: &Path, password: &str) {
    let process = serving::Serving::start(server, &["127.0.0.1:0"], &["--auth", "accounts"]);
    let mut stream = TcpStream::connect(&process.addresses[0]).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    bolt::hello(&mut stream);
    let map = |entries: &[(&str, &str)]| {
        Value::Map(
            entries
                .iter()
                .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
                .collect(),
        )
    };
    let login = Value::Structure(
        0x6a,
        vec![map(&[
            ("scheme", "basic"),
            ("principal", "reader"),
            ("credentials", password),
        ])],
    );
    bolt::send(&mut stream, &encode(&login).unwrap());
    bolt::success(&mut stream);
    let run = Value::Structure(
        0x10,
        vec![
            Value::String("MATCH (n) RETURN count(n)".into()),
            map(&[]),
            map(&[("db", "varrow")]),
        ],
    );
    bolt::send(&mut stream, &encode(&run).unwrap());
    bolt::success(&mut stream);
}

#[test]
fn isolated_restore_recovers_two_canons_accounts_and_permissions() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let server = source(root);
    let password = "restore-drill-only-password";
    let mut add = Command::new(env!("CARGO_BIN_EXE_kala"))
        .args([
            "user",
            "add",
            path(&server),
            "reader@127.0.0.1",
            "--password-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    feed(&mut add, format!("{password}\n").as_bytes());
    ok(add.wait_with_output().unwrap());
    ok(kala([
        "user",
        "grant",
        path(&server),
        "reader@127.0.0.1",
        "read",
        "varrow",
    ]));

    let bundle = root.join("bundle");
    let restored = root.join("restored");
    ok(transfer("backup", &server, &bundle));
    let m = manifest(&bundle);
    assert_eq!(m["version"], 1);
    let entries = m["worlds"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    for name in ["system", "varrow"] {
        let entry = entries.iter().find(|e| e["name"] == name).unwrap();
        let canonical = server.join(format!("{name}.kala"));
        assert_eq!(
            entry["latest_tx"],
            World::open_read_only(&canonical).unwrap().latest_tx().0
        );
        let dump = fs::read(bundle.join(format!("{name}.dump.edn"))).unwrap();
        assert_eq!(entry["sha256"], sha256(&dump));
    }

    let before = fs::read(server.join("varrow.kala")).unwrap();
    let input = root.join("later.edn");
    fs::write(&input, "[[:assert :edwin :age 42 :at 0]]").unwrap();
    ok(kala([
        "transact",
        path(&server.join("varrow.kala")),
        path(&input),
    ]));
    assert_ne!(
        before.len(),
        fs::metadata(server.join("varrow.kala")).unwrap().len() as usize
    );

    ok(transfer("restore", &bundle, &restored));
    let world = restored.join("varrow.kala");
    assert!(fs::read(&world).unwrap() == before);
    assert!(
        fs::read(restored.join("system.kala")).unwrap()
            == fs::read(server.join("system.kala")).unwrap()
    );
    ok(kala(["doctor", path(&world)]));
    for case in ["09-retcon-old-canon", "10-retcon-new-canon"] {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/acceptance")
            .join(case);
        let actual = ok(kala([
            "query",
            path(&world),
            "-f",
            path(&base.with_extension("edn")),
        ]));
        assert_eq!(
            stdout(&actual),
            fs::read_to_string(base.with_extension("expected")).unwrap()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [&bundle, &restored] {
            assert_eq!(
                fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            for file in fs::read_dir(dir).unwrap() {
                assert_eq!(
                    file.unwrap().metadata().unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
    }
    let accounts = ok(kala(["user", "list", path(&restored)]));
    assert!(stdout(&accounts).contains("read:varrow"));
    assert_restored_login(&restored, password);
}

#[test]
fn malformed_missing_or_inconsistent_backup_is_never_published() {
    let tmp = tempfile::tempdir().unwrap();
    let server = source(tmp.path());
    let bundle = tmp.path().join("bundle");
    let restore = tmp.path().join("restored");
    ok(transfer("backup", &server, &bundle));
    let assert_refused = || {
        let output = transfer("restore", &bundle, &restore);
        assert!(!output.status.success());
        assert!(!restore.exists());
    };
    let original = manifest(&bundle);
    let index = bundle.join("manifest.json");
    let file = bundle.join("varrow.dump.edn");
    let dump = fs::read(&file).unwrap();
    fs::remove_file(&file).unwrap();
    assert_refused();
    fs::write(&file, &dump[..dump.len() - 1]).unwrap();
    assert_refused();
    fs::write(&file, &dump).unwrap();
    fs::remove_file(&index).unwrap();
    assert_refused();
    fs::write(&index, b"{").unwrap();
    assert_refused();
    for (field, value) in [
        ("version", json!(999)),
        ("source_format", json!(999)),
        ("worlds", json!([])),
        (
            "worlds",
            json!([original["worlds"][0], original["worlds"][0]]),
        ),
    ] {
        let mut altered = original.clone();
        altered[field] = value;
        fs::write(&index, serde_json::to_vec(&altered).unwrap()).unwrap();
        assert_refused();
    }
    let mut altered = original.clone();
    altered["worlds"][0]["latest_tx"] = json!(1000);
    fs::write(&index, serde_json::to_vec(&altered).unwrap()).unwrap();
    assert_refused();
    fs::write(&index, serde_json::to_vec(&original).unwrap()).unwrap();
    ok(transfer("restore", &bundle, &restore));
    assert!(
        fs::read(restore.join("varrow.kala")).unwrap()
            == fs::read(server.join("varrow.kala")).unwrap()
    );
}

#[test]
fn existing_destinations_and_prior_backup_survive_failed_capture() {
    let tmp = tempfile::tempdir().unwrap();
    let server = source(tmp.path());
    let prior = tmp.path().join("previous");
    let next = tmp.path().join("next");
    ok(transfer("backup", &server, &prior));
    let old_manifest = fs::read(prior.join("manifest.json")).unwrap();
    let old_dump = fs::read(prior.join("varrow.dump.edn")).unwrap();
    fs::write(server.join("zzz.kala"), b"not a Kala log").unwrap();
    assert!(!transfer("backup", &server, &next).status.success());
    assert!(!next.exists());
    assert!(!transfer("backup", &server, &prior).status.success());
    assert_eq!(fs::read(prior.join("manifest.json")).unwrap(), old_manifest);
    assert!(fs::read(prior.join("varrow.dump.edn")).unwrap() == old_dump);
    let out = tmp.path().join("restored");
    fs::create_dir(&out).unwrap();
    assert!(!transfer("restore", &prior, &out).status.success());
    assert!(fs::read_dir(&out).unwrap().next().is_none());
    fs::remove_dir(&out).unwrap();
    ok(transfer("restore", &prior, &out));
}

#[cfg(unix)]
#[test]
fn interrupted_output_never_replaces_prior_backup_or_publishes_partial_restore() {
    let tmp = tempfile::tempdir().unwrap();
    let server = source(tmp.path());
    let prior = tmp.path().join("prior");
    ok(transfer("backup", &server, &prior));
    for (action, input) in [("backup", &server), ("restore", &prior)] {
        let out = tmp.path().join(action);
        let stopped = Command::new("sh")
            .args([
                "-c",
                r#"ulimit -c 0 && ulimit -f 1 && exec "$@""#,
                "bounded-kala",
            ])
            .arg(env!("CARGO_BIN_EXE_kala"))
            .arg(action)
            .arg(input)
            .arg("-o")
            .arg(&out)
            .output()
            .unwrap();
        assert!(!stopped.status.success());
        assert!(!out.exists());
    }
    ok(transfer("restore", &prior, &tmp.path().join("recovered")));
}

#[test]
fn capture_overlapping_a_commit_restores_a_complete_transaction_boundary() {
    let tmp = tempfile::tempdir().unwrap();
    let server = source(tmp.path());
    let world = server.join("varrow.kala");
    let bundle = tmp.path().join("bundle");
    let restored = tmp.path().join("restored");
    let before = fs::read(&world).unwrap();
    let before_tx = World::open_read_only(&world).unwrap().latest_tx().0;
    let writes = tmp.path().join("changes.edn");
    fs::write(&writes, "[[:assert :edwin :age 42 :at 0] [:assert :greg :age 43 :at 1] [:assert :mara :age 44 :at 2]]").unwrap();
    let capture = Command::new(env!("CARGO_BIN_EXE_kala"))
        .arg("backup")
        .arg(&server)
        .arg("-o")
        .arg(&bundle)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    ok(kala(["transact", path(&world), path(&writes)]));
    ok(capture.wait_with_output().unwrap());
    ok(transfer("restore", &bundle, &restored));
    let recovered = restored.join("varrow.kala");
    let actual = fs::read(&recovered).unwrap();
    let tip = World::open_read_only(&recovered).unwrap().latest_tx().0;
    assert_eq!(manifest(&bundle)["worlds"][0]["latest_tx"], tip);
    if tip == before_tx {
        assert!(actual == before);
    } else {
        assert_eq!(tip, before_tx + 1);
        assert!(actual == fs::read(world).unwrap());
    }
}

/// The baseline producer and digests are documented alongside these fixtures.
#[test]
fn pinned_format_six_upgrade_and_rollback_preserve_history_and_accounts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = root.join("upgrade");
    fs::create_dir(&source).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format6-6a051ce");
    for (name, expected) in [
        (
            "varrow",
            "60306a37a4d336088945bdcbd7a08cfaf693d2fbec229ade678c8f2fac83831e",
        ),
        (
            "system",
            "9300b7ace9f75aeba7df9c86ff3d4dd53956a9ad01b63811ec3c5d0101bab975",
        ),
    ] {
        let file = source.join(format!("{name}.kala"));
        let pinned = fs::read(fixtures.join(format!("{name}.bin"))).unwrap();
        assert_eq!(sha256(&pinned), expected);
        fs::write(&file, pinned).unwrap();
        ok(kala(["doctor", path(&file)]));
    }
    let checkpoint = root.join("before-upgrade");
    ok(transfer("backup", &source, &checkpoint));
    let world = source.join("varrow.kala");
    let writes = root.join("upgrade.edn");
    fs::write(&writes, "[[:assert :edwin :age 55 :at 1000]]").unwrap();
    ok(kala(["transact", path(&world), path(&writes)]));
    ok(kala([
        "user",
        "revoke",
        path(&source),
        "reader@127.0.0.1",
        "read",
        "varrow",
    ]));
    assert_eq!(World::open_read_only(&world).unwrap().latest_tx().0, 13);
    assert!(!stdout(&ok(kala(["user", "list", path(&source)]))).contains("read:varrow"));
    let rollback = root.join("rollback");
    ok(transfer("restore", &checkpoint, &rollback));
    for name in ["varrow", "system"] {
        assert!(
            fs::read(rollback.join(format!("{name}.kala"))).unwrap()
                == fs::read(fixtures.join(format!("{name}.bin"))).unwrap()
        );
    }
    let restored_world = rollback.join("varrow.kala");
    let list = "reader@127.0.0.1 kala_password read:varrow\nroot@localhost trust admin:*\n";
    assert_eq!(stdout(&ok(kala(["user", "list", path(&rollback)]))), list);
    assert_restored_login(&rollback, "public-format-six-fixture");

    // The pinned bytes and expected answers run in every workspace test.
    // Release operators can also execute the previous binary on the rollback.
    let current = std::ffi::OsString::from(env!("CARGO_BIN_EXE_kala"));
    let baseline = std::env::var_os("KALA_COMPAT_BASELINE");
    for binary in std::iter::once(current).chain(baseline) {
        let run = |args: &[&str]| ok(Command::new(&binary).args(args).output().unwrap());
        assert_eq!(stdout(&run(&["user", "list", path(&rollback)])), list);
        for case in ["09-retcon-old-canon", "10-retcon-new-canon"] {
            let base = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/acceptance")
                .join(case);
            let actual = run(&[
                "query",
                path(&restored_world),
                "-f",
                path(&base.with_extension("edn")),
            ]);
            assert_eq!(
                stdout(&actual),
                fs::read_to_string(base.with_extension("expected")).unwrap()
            );
        }
    }
}

#[test]
fn upgrade_copies_both_databases_and_refuses_foreign_format_without_touching_source() {
    let tmp = tempfile::tempdir().unwrap();
    let server = tmp.path().join("source");
    fs::create_dir(&server).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format6-6a051ce");
    for name in ["varrow", "system"] {
        fs::copy(
            fixtures.join(format!("{name}.bin")),
            server.join(format!("{name}.kala")),
        )
        .unwrap();
    }
    let copy = tmp.path().join("copy");
    ok(transfer("upgrade", &server, &copy));
    for name in ["varrow", "system"] {
        let original = fs::read(fixtures.join(format!("{name}.bin"))).unwrap();
        for dir in [&server, &copy] {
            let file = dir.join(format!("{name}.kala"));
            assert!(fs::read(&file).unwrap() == original);
        }
    }
    assert!(!transfer("upgrade", &server, &copy).status.success());
    let nested = server.join("nested");
    assert!(!transfer("upgrade", &server, &nested).status.success());
    assert!(!nested.exists());
    let path = server.join("zzz.kala");
    let mut bytes = b"KALALOG\0".to_vec();
    bytes.extend_from_slice(&5u32.to_le_bytes());
    fs::write(&path, &bytes).unwrap();
    let refused = tmp.path().join("refused");
    let result = transfer("upgrade", &server, &refused);
    assert!(!result.status.success());
    assert!(
        stderr(&result).contains("older kala binary"),
        "{}",
        stderr(&result)
    );
    assert!(!refused.exists());
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

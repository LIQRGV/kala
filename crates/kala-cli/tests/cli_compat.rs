//! The on-disk journal format, pinned against a world written by an older
//! commit (`tests/fixtures/format6-6a051ce`, see its README).
//!
//! Reading: that journal opens, passes `kala doctor` and answers every
//! acceptance question. Writing: this build loads the same fixture into the
//! same bytes. A change to either direction fails here before a release
//! can strand a world on disk.

mod common;

use common::*;
use std::fs;
use std::path::{Path, PathBuf};

fn pinned() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format6-6a051ce/varrow.bin")
}

fn acceptance() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/acceptance")
}

#[test]
fn the_pinned_journal_answers_every_acceptance_question() {
    let tmp = tempfile::tempdir().unwrap();
    let world = tmp.path().join("varrow.kala");
    fs::copy(pinned(), &world).unwrap();
    let world = world.to_str().unwrap();
    let doctor = kala(["doctor", world]);
    assert_eq!(code(&doctor), 0, "doctor: {}", stderr(&doctor));

    let mut cases: Vec<String> = fs::read_dir(acceptance())
        .unwrap()
        .filter_map(|e| {
            let name = e.unwrap().file_name().into_string().unwrap();
            name.strip_suffix(".edn").map(str::to_string)
        })
        .collect();
    cases.sort();
    assert!(
        cases.len() >= 21,
        "acceptance cases went missing: {cases:?}"
    );
    for case in cases {
        let edn = acceptance().join(format!("{case}.edn"));
        let want = fs::read_to_string(edn.with_extension("expected")).unwrap();
        let edn_path = edn.to_str().unwrap();
        let mut args = if case == "checks" {
            vec!["doctor", world, "--checks", edn_path]
        } else {
            vec!["query", world, "-f", edn_path]
        };
        let text = fs::read_to_string(&edn).unwrap();
        let params: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix(";; params:"))
            .map(str::trim)
            .collect();
        for p in &params {
            args.extend(["--param", p]);
        }
        let out = kala(&args);
        assert_eq!(code(&out), 0, "{case}: {}", stderr(&out));
        assert!(
            stdout(&out) == want,
            "{case} on the pinned journal\nexpected:\n{want}\nactual:\n{}",
            stdout(&out)
        );
    }
    // Reading leaves the journal as it was written.
    assert!(fs::read(world).unwrap() == fs::read(pinned()).unwrap());
}

#[test]
fn this_build_writes_the_pinned_journal_byte_for_byte() {
    let tmp = tempfile::tempdir().unwrap();
    let world = tmp.path().join("varrow.kala");
    let out = kala(["load", VARROW, world.to_str().unwrap()]);
    assert_eq!(code(&out), 0, "load: {}", stderr(&out));
    assert!(
        fs::read(&world).unwrap() == fs::read(pinned()).unwrap(),
        "the journal this build writes for the Varrow fixture differs from the \
         one commit 6a051ce wrote: the format-6 encoding changed"
    );
}

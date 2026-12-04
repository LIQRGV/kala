#[path = "../../kala-lang/tests/common/id_shaped_handles.rs"]
mod cases;
mod common;

use common::{code, kala, stderr, varrow};
use std::fs;
use std::process::Output;

fn refusal(output: &Output, handle: &str) {
    assert_ne!(code(output), 0, "accepted the handle {handle}");
    let text = stderr(output);
    assert!(
        text.contains(handle) && text.contains("may not have the form of an ID"),
        "{text}"
    );
}

#[test]
fn id_shaped_handles_through_transact_leave_the_log_untouched() {
    let fx = varrow();
    let before = fs::read(&fx.path).unwrap();
    let source = fx.dir.path().join("input");
    for &(lang, handle, statement) in cases::WRITES {
        fs::write(&source, statement).unwrap();
        refusal(
            &fx.run("transact", &["--lang", lang, source.to_str().unwrap()]),
            handle,
        );
        assert!(fs::read(&fx.path).unwrap() == before, "{statement}");
    }
    for &(lang, statement) in cases::PARAMETERIZED {
        fs::write(&source, statement).unwrap();
        let param = if statement.contains("$rows") {
            r#"rows=[{"h":"CHARACTER#99"}]"#
        } else {
            "h=CHARACTER#99"
        };
        refusal(
            &fx.run(
                "transact",
                &["--lang", lang, source.to_str().unwrap(), "--param", param],
            ),
            "CHARACTER#99",
        );
        assert!(fs::read(&fx.path).unwrap() == before, "{statement}");
    }
}

#[test]
fn id_shaped_handles_in_load_preserve_the_destination() {
    let fx = varrow();
    let before = fs::read(&fx.path).unwrap();
    let source = fx.dir.path().join("bad.yaml");
    for yaml in [
        "schema: {node_types: [NPC]}\nentities: {NPC: [durn, \"NPC#12\"]}\n",
        "schema: {node_types: [NPC]}\noperations: [{create: [NPC, \"edge#3\"]}]\n",
    ] {
        fs::write(&source, yaml).unwrap();
        let handle = if yaml.contains("edge#3") {
            "edge#3"
        } else {
            "NPC#12"
        };
        refusal(
            &kala([
                "load",
                source.to_str().unwrap(),
                fx.path.to_str().unwrap(),
                "--force",
            ]),
            handle,
        );
        assert!(fs::read(&fx.path).unwrap() == before);
    }
}

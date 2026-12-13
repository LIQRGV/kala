use kala_system::auth::Identity;

#[test]
fn permits_write_truth_table_keeps_read_and_write_independent() {
    for (grants, db, write, read) in [
        (vec!["admin:varrow"], "varrow", true, true),
        (vec!["admin:*"], "varrow", true, true),
        (vec!["write:varrow"], "varrow", true, false),
        (vec!["write:*"], "varrow", true, false),
        (vec!["read:varrow"], "varrow", false, true),
        (vec!["read:*"], "varrow", false, true),
        (vec!["write:system"], "system", false, false),
        (vec!["write:*"], "system", false, false),
        // `system` is written only through account management (`kala user`):
        // no grant makes it writable, while admin still reads it.
        (vec!["admin:system"], "system", false, true),
        (vec!["admin:*"], "system", false, true),
        (
            vec!["admin:*", "write:*", "write:system"],
            "system",
            false,
            true,
        ),
        (vec!["admin:varrow"], "system", false, false),
        (vec!["write:other"], "varrow", false, false),
        (
            vec!["write", "write:", "write:varrow:extra"],
            "varrow",
            false,
            false,
        ),
        (vec![], "varrow", false, false),
    ] {
        let identity = Identity {
            principal: "author".into(),
            host: "localhost".into(),
            grants: grants.into_iter().map(str::to_owned).collect(),
            generation: 0,
        };
        assert_eq!(
            identity.permits_write(db),
            write,
            "{:?} on {db}",
            identity.grants
        );
        assert_eq!(
            identity.permits_read(db),
            read,
            "{:?} on {db}",
            identity.grants
        );
    }
}

#[test]
fn permits_create_supports_prefix_exact_wildcard_and_never_implies_rw_or_system() {
    let mk = |grants: &[&str]| Identity {
        principal: "worldapp".into(),
        host: "localhost".into(),
        grants: grants.iter().map(|s| (*s).to_owned()).collect(),
        generation: 1,
    };

    let prefix = mk(&["create:wa_*"]);
    assert!(prefix.permits_create("wa_123"));
    assert!(prefix.permits_create("wa_"));
    assert!(!prefix.permits_create("wb_123"));
    assert!(!prefix.permits_create("wa"));
    assert!(!prefix.permits_create("system"));
    assert!(!prefix.permits_read("wa_123"));
    assert!(!prefix.permits_write("wa_123"));
    assert!(!prefix.permits_backup("wa_123"));
    assert!(!prefix.permits_admin("wa_123"));

    let any = mk(&["create:*"]);
    assert!(any.permits_create("anything"));
    assert!(!any.permits_create("system"));
    assert!(!any.permits_create("BadName"));
    assert!(!any.permits_read("anything"));
    assert!(!any.permits_write("anything"));

    let sys_prefix = mk(&["create:sys*"]);
    assert!(!sys_prefix.permits_create("system"));
    assert!(sys_prefix.permits_create("sys_test"));

    let admin_all = mk(&["admin:*"]);
    assert!(admin_all.permits_create("wa_123"));
    assert!(!admin_all.permits_create("system"));
}

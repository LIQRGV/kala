//! End-to-end Bolt protocol coverage for `CREATE DATABASE` on `system`.
#[path = "common/client.rs"]
mod client;
mod common;

use client::{Client, map, string};
use common::Running;
use kala_bolt::packstream::Value;
use kala_bolt::{Server, ServerConfig};
use kala_system::system;
use std::collections::BTreeMap;
use std::sync::{Arc, Barrier};

const INVALID: &str = "Neo.ClientError.Request.Invalid";
const SYNTAX: &str = "Neo.ClientError.Statement.SyntaxError";
const TYPE: &str = "Neo.ClientError.Statement.TypeError";
const MISSING: &str = "Neo.ClientError.Statement.ParameterMissing";
const EXECUTION: &str = "Neo.ClientError.Statement.ExecutionFailed";
const FORBIDDEN: &str = "Neo.ClientError.Security.Forbidden";
const DATABASE_EXISTS: &str = "Neo.ClientError.Database.DatabaseAlreadyExists";
const ACCESS_MODE: &str = "Neo.ClientError.Transaction.ForbiddenDueToTransactionType";

fn accounts_server_with(config: ServerConfig, setup: impl FnOnce(&std::path::Path)) -> Running {
    let dir = tempfile::tempdir().unwrap();
    for name in ["varrow", "hidden"] {
        drop(
            kala_fixture::load_fixture_to(common::VARROW, &dir.path().join(format!("{name}.kala")))
                .unwrap(),
        );
    }
    setup(dir.path());
    let server = Server::bind_accounts(
        dir.path(),
        ServerConfig {
            listen: vec!["127.0.0.1:0".parse().unwrap()],
            advertised_address: Some("127.0.0.1:7687".into()),
            ..config
        },
    )
    .unwrap();
    Running::from_server(dir, server)
}

fn login(server: &Running, principal: &str) -> Client {
    let mut c = Client::connected(server, 4);
    c.hello();
    c.success();
    c.send(
        0x6a,
        vec![map(&[
            ("scheme", string("basic")),
            ("principal", string(principal)),
            ("credentials", string("")),
        ])],
    );
    c.success();
    c
}

fn run_ok(
    c: &mut Client,
    query: &str,
    params: &[(&str, Value)],
    db: &str,
) -> BTreeMap<String, Value> {
    c.run(query, map(params), map(&[("db", string(db))]));
    c.pull(-1).1
}

fn run_fails(
    c: &mut Client,
    query: &str,
    params: &[(&str, Value)],
    extra: &[(&str, Value)],
    code: &str,
) -> String {
    c.send(0x10, vec![string(query), map(params), map(extra)]);
    let meta = c.failure(code);
    c.reset();
    match &meta["message"] {
        Value::String(s) => s.clone(),
        other => panic!("message: {other:?}"),
    }
}

fn show_database_names(c: &mut Client) -> Vec<String> {
    c.run("SHOW DATABASES", map(&[]), map(&[("db", string("system"))]));
    let (rows, _) = c.pull(-1);
    rows.into_iter()
        .map(|row| match &row[0] {
            Value::String(name) => name.clone(),
            other => panic!("db name: {other:?}"),
        })
        .collect()
}

#[test]
fn create_prefix_grant_creates_and_seeds_across_pooled_connections() {
    let server = accounts_server_with(ServerConfig::default(), |dir| {
        system::add(dir, "worldapp@localhost", None).unwrap();
        system::grant(dir, "worldapp@localhost", "create", "wa_*").unwrap();
    });

    let mut primary = login(&server, "worldapp");
    // Open a second connection BEFORE creating any databases to exercise pool refresh.
    let mut pooled = login(&server, "worldapp");

    assert!(show_database_names(&mut primary).is_empty());

    let summary1 = run_ok(&mut primary, "CREATE DATABASE wa_campaign_1", &[], "system");
    assert_eq!(summary1.get("type"), Some(&string("s")));

    let summary2 = run_ok(
        &mut primary,
        "CREATE DATABASE $name",
        &[("name", string("wa_campaign_2"))],
        "system",
    );
    assert_eq!(summary2.get("type"), Some(&string("s")));

    // Same connection immediately writes and reads in both new databases.
    for (db, hero) in [("wa_campaign_1", "edwin"), ("wa_campaign_2", "lyra")] {
        run_ok(
            &mut primary,
            "CREATE (:CHARACTER {name: $hero})",
            &[("hero", string(hero))],
            db,
        );
        primary.run(
            "MATCH (c:CHARACTER) RETURN c.name",
            map(&[]),
            map(&[("db", string(db))]),
        );
        let (rows, _) = primary.pull(-1);
        assert_eq!(rows, vec![vec![string(hero)]]);
    }

    // Pre-authenticated pooled connection picks up new DBs and grants immediately.
    pooled.send(
        0x66,
        vec![
            map(&[]),
            Value::List(vec![]),
            map(&[("db", string("wa_campaign_1"))]),
        ],
    );
    let route_meta = pooled.success();
    let Value::Map(rt) = &route_meta["rt"] else {
        panic!("expected rt map");
    };
    assert_eq!(rt.get("db"), Some(&string("wa_campaign_1")));

    let visible = show_database_names(&mut pooled);
    assert_eq!(
        visible,
        vec!["wa_campaign_1".to_string(), "wa_campaign_2".to_string()]
    );

    pooled.send(0x11, vec![map(&[("db", string("wa_campaign_2"))])]);
    pooled.success();
    pooled.run(
        "CREATE (:CHARACTER {name: 'garin'})",
        map(&[]),
        map(&[("db", string("wa_campaign_2"))]),
    );
    pooled.pull(-1);
    pooled.send(0x12, vec![]);
    pooled.success();

    assert!(server.dir.path().join("wa_campaign_1.kala").is_file());
    assert!(server.dir.path().join("wa_campaign_2.kala").is_file());
    let opened =
        kala_core::World::open_read_only(&server.dir.path().join("wa_campaign_2.kala")).unwrap();
    assert!(opened.latest_tx().0 >= 2);
}

#[test]
fn prefix_isolation_and_no_overwrite_existing_databases() {
    let server = accounts_server_with(ServerConfig::default(), |dir| {
        system::add(dir, "alice@localhost", None).unwrap();
        system::grant(dir, "alice@localhost", "create", "wa_*").unwrap();
        system::add(dir, "bob@localhost", None).unwrap();
        system::grant(dir, "bob@localhost", "create", "*").unwrap();
    });

    let mut alice = login(&server, "alice");
    for forbidden_name in ["other_db", "wb_campaign", "wa"] {
        run_fails(
            &mut alice,
            "CREATE DATABASE $name",
            &[("name", string(forbidden_name))],
            &[("db", string("system"))],
            FORBIDDEN,
        );
        assert!(
            !server
                .dir
                .path()
                .join(format!("{forbidden_name}.kala"))
                .exists()
        );
    }

    let varrow_tx_before = kala_core::World::open_read_only(&server.dir.path().join("varrow.kala"))
        .unwrap()
        .latest_tx()
        .0;

    let mut bob = login(&server, "bob");
    // create:* neither exposes ungranted databases in SHOW DATABASES nor grants access.
    assert!(show_database_names(&mut bob).is_empty());

    run_fails(
        &mut bob,
        "CREATE DATABASE varrow",
        &[],
        &[("db", string("system"))],
        DATABASE_EXISTS,
    );

    let summary = run_ok(
        &mut bob,
        "CREATE DATABASE varrow IF NOT EXISTS",
        &[],
        "system",
    );
    assert_eq!(summary.get("type"), Some(&string("s")));

    // IF NOT EXISTS on an existing ungranted database must never escalate grants.
    run_fails(
        &mut bob,
        "MATCH (n) RETURN n",
        &[],
        &[("db", string("varrow"))],
        FORBIDDEN,
    );
    run_fails(
        &mut bob,
        "CREATE (:CHARACTER {name: 'intruder'})",
        &[],
        &[("db", string("varrow"))],
        FORBIDDEN,
    );
    let varrow_tx_after = kala_core::World::open_read_only(&server.dir.path().join("varrow.kala"))
        .unwrap()
        .latest_tx()
        .0;
    assert_eq!(varrow_tx_after, varrow_tx_before);

    // Non-existent with IF NOT EXISTS creates and grants read+write.
    run_ok(
        &mut bob,
        "CREATE DATABASE brand_new IF NOT EXISTS",
        &[],
        "system",
    );
    run_ok(
        &mut bob,
        "CREATE (:CHARACTER {name: 'ok'})",
        &[],
        "brand_new",
    );
}

#[test]
fn refuses_invalid_targets_modes_params_and_names() {
    let server = accounts_server_with(ServerConfig::default(), |dir| {
        system::add(dir, "admin@localhost", None).unwrap();
        system::grant(dir, "admin@localhost", "admin", "*").unwrap();
        system::add(dir, "app@localhost", None).unwrap();
        system::grant(dir, "app@localhost", "create", "wa_*").unwrap();
        system::grant(dir, "app@localhost", "read", "varrow").unwrap();
    });

    let mut app = login(&server, "app");
    // Non-system target is forbidden.
    run_fails(
        &mut app,
        "CREATE DATABASE wa_wrong_target",
        &[],
        &[("db", string("varrow"))],
        FORBIDDEN,
    );
    // Read access mode is rejected.
    run_fails(
        &mut app,
        "CREATE DATABASE wa_read_mode",
        &[],
        &[("db", string("system")), ("mode", string("r"))],
        ACCESS_MODE,
    );
    // Impersonation is forbidden.
    run_fails(
        &mut app,
        "CREATE DATABASE wa_imp",
        &[],
        &[("db", string("system")), ("imp_user", string("admin"))],
        FORBIDDEN,
    );
    // CREATE OR REPLACE DATABASE is refused.
    run_fails(
        &mut app,
        "CREATE OR REPLACE DATABASE wa_replace",
        &[],
        &[("db", string("system"))],
        SYNTAX,
    );
    // Parameter validation.
    run_fails(
        &mut app,
        "CREATE DATABASE $name",
        &[],
        &[("db", string("system"))],
        MISSING,
    );
    run_fails(
        &mut app,
        "CREATE DATABASE $name",
        &[("name", Value::Integer(42))],
        &[("db", string("system"))],
        TYPE,
    );
    // Invalid database names.
    let too_long = "w".repeat(251);
    for bad in ["system", "../evil", "", too_long.as_str()] {
        run_fails(
            &mut app,
            "CREATE DATABASE $name",
            &[("name", string(bad))],
            &[("db", string("system"))],
            INVALID,
        );
    }

    // Explicit transaction on `system` is refused even for admins.
    let mut admin = login(&server, "admin");
    admin.send(0x11, vec![map(&[("db", string("system"))])]);
    admin.success();
    run_fails(
        &mut admin,
        "CREATE DATABASE wa_in_tx",
        &[],
        &[("db", string("system"))],
        INVALID,
    );

    assert!(!server.dir.path().join("wa_wrong_target.kala").exists());
    assert!(!server.dir.path().join("wa_read_mode.kala").exists());
    assert!(!server.dir.path().join("wa_in_tx.kala").exists());
}

#[test]
fn refuses_on_read_only_server_and_auth_none() {
    let ro_server = accounts_server_with(
        ServerConfig {
            read_only: true,
            ..ServerConfig::default()
        },
        |dir| {
            system::add(dir, "app@localhost", None).unwrap();
            system::grant(dir, "app@localhost", "create", "wa_*").unwrap();
        },
    );
    let mut app = login(&ro_server, "app");
    run_fails(
        &mut app,
        "CREATE DATABASE wa_ro",
        &[],
        &[("db", string("system"))],
        FORBIDDEN,
    );
    assert!(!ro_server.dir.path().join("wa_ro.kala").exists());

    let no_auth = Running::start();
    let mut client = Client::ready(&no_auth);
    run_fails(
        &mut client,
        "CREATE DATABASE wa_noauth",
        &[],
        &[("db", string("system"))],
        FORBIDDEN,
    );
    run_fails(
        &mut client,
        "CREATE DATABASE wa_noauth",
        &[],
        &[("db", string("varrow"))],
        FORBIDDEN,
    );
}

#[test]
fn revoked_create_and_dropped_account_leave_no_file() {
    let server = accounts_server_with(ServerConfig::default(), |dir| {
        system::add(dir, "alice@localhost", None).unwrap();
        system::grant(dir, "alice@localhost", "create", "wa_*").unwrap();
        system::add(dir, "bob@localhost", None).unwrap();
        system::grant(dir, "bob@localhost", "create", "wa_*").unwrap();
    });

    let mut alice = login(&server, "alice");
    let mut bob = login(&server, "bob");

    system::revoke(server.dir.path(), "alice@localhost", "create", "wa_*").unwrap();
    run_fails(
        &mut alice,
        "CREATE DATABASE wa_after_revoke",
        &[],
        &[("db", string("system"))],
        FORBIDDEN,
    );
    assert!(!server.dir.path().join("wa_after_revoke.kala").exists());

    // Dropping and re-adding `bob` changes its generation, so the stale session is refused.
    system::drop_account(server.dir.path(), "bob@localhost").unwrap();
    system::add(server.dir.path(), "bob@localhost", None).unwrap();
    system::grant(server.dir.path(), "bob@localhost", "create", "wa_*").unwrap();
    run_fails(
        &mut bob,
        "CREATE DATABASE wa_after_readd",
        &[],
        &[("db", string("system"))],
        FORBIDDEN,
    );
    assert!(!server.dir.path().join("wa_after_readd.kala").exists());
}

#[test]
fn enforces_max_databases_cap() {
    let server = accounts_server_with(
        ServerConfig {
            max_databases: 3,
            ..ServerConfig::default()
        },
        |dir| {
            system::add(dir, "app@localhost", None).unwrap();
            system::grant(dir, "app@localhost", "create", "wa_*").unwrap();
        },
    );
    // Accounts server starts with 2 user databases (`varrow`, `hidden`).
    let mut app = login(&server, "app");
    run_ok(&mut app, "CREATE DATABASE wa_third", &[], "system");
    run_fails(
        &mut app,
        "CREATE DATABASE wa_fourth",
        &[],
        &[("db", string("system"))],
        EXECUTION,
    );
    assert!(server.dir.path().join("wa_third.kala").is_file());
    assert!(!server.dir.path().join("wa_fourth.kala").exists());
}

#[test]
fn concurrent_create_database_races_cleanly() {
    let server = Arc::new(accounts_server_with(ServerConfig::default(), |dir| {
        system::add(dir, "app@localhost", None).unwrap();
        system::grant(dir, "app@localhost", "create", "wa_*").unwrap();
    }));

    let barrier = Arc::new(Barrier::new(2));
    let outcomes: Vec<bool> = std::thread::scope(|scope| {
        (0..2)
            .map(|_| {
                let server = Arc::clone(&server);
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    let mut c = login(&server, "app");
                    barrier.wait();
                    c.send(
                        0x10,
                        vec![
                            string("CREATE DATABASE wa_race"),
                            map(&[]),
                            map(&[("db", string("system"))]),
                        ],
                    );
                    let reply = c.recv();
                    match reply {
                        Value::Structure(0x70, _) => {
                            c.pull(-1);
                            true
                        }
                        Value::Structure(0x7f, fields) => {
                            let Value::Map(meta) = &fields[0] else {
                                panic!("expected failure map");
                            };
                            assert_eq!(meta.get("code"), Some(&string(DATABASE_EXISTS)));
                            c.reset();
                            false
                        }
                        other => panic!("unexpected reply: {other:?}"),
                    }
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    assert_eq!(outcomes.iter().filter(|ok| **ok).count(), 1);
    assert!(server.dir.path().join("wa_race.kala").is_file());

    // Racing with IF NOT EXISTS succeeds cleanly on both connections.
    let barrier2 = Arc::new(Barrier::new(2));
    std::thread::scope(|scope| {
        for _ in 0..2 {
            let server = Arc::clone(&server);
            let barrier2 = Arc::clone(&barrier2);
            scope.spawn(move || {
                let mut c = login(&server, "app");
                barrier2.wait();
                let summary = run_ok(
                    &mut c,
                    "CREATE DATABASE wa_race_ine IF NOT EXISTS",
                    &[],
                    "system",
                );
                assert_eq!(summary.get("type"), Some(&string("s")));
            });
        }
    });
    assert!(server.dir.path().join("wa_race_ine.kala").is_file());
}

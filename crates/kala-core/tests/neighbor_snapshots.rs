use kala_core::{
    AttrDef, Cardinality, Correction, Direction, Kind, Schema, Tick, Value, ValueType, WorkMeter,
    World,
};

fn schema() -> Schema {
    Schema::new().node_type("N").attribute(
        AttrDef::new("visits", ValueType::Ref, Kind::State, Cardinality::Many)
            .directed()
            .inverse("visited_by"),
    )
}

fn moved(to: i64) -> Correction {
    Correction::Replace {
        tick: Some(Tick(to)),
        value: None,
        op: None,
        precision: None,
    }
}

#[test]
fn moved_departure_and_redundant_events_match_an_unprepared_world() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut w = World::create(&path, schema()).unwrap();
    let place = w.create_entity("N", None).unwrap();
    let greg = w.create_entity("N", None).unwrap();
    let v = Value::Ref(place);
    w.assert(greg, "visits", v.clone(), Some(Tick(40))).unwrap();
    let departure = w
        .retract(greg, "visits", v.clone(), Some(Tick(48)))
        .unwrap()
        .entries[0];
    w.assert(greg, "visits", v.clone(), Some(Tick(60))).unwrap();
    w.retract(greg, "visits", v.clone(), Some(Tick(91)))
        .unwrap();
    let mut control = World::open(&path).unwrap();
    let start = w.latest_tx();
    w.prepare_neighbor_snapshots(
        place,
        "visited_by",
        Direction::Out,
        &[Tick(90), Tick(35), Tick(45), Tick(45), Tick(50), Tick(100)],
    )
    .unwrap();
    for to in [43, 75, 30, 110, 47] {
        w.correct(departure, moved(to)).unwrap();
        control.catch_up().unwrap();
        for canon in start.0 - 1..=w.latest_tx().0 {
            let a = w.at_canon(kala_core::TxId(canon));
            let b = control.at_canon(kala_core::TxId(canon));
            for t in 29..=111 {
                assert_eq!(
                    a.neighbors(place, "visited_by", Direction::Out, Tick(t))
                        .unwrap(),
                    b.neighbors(place, "visited_by", Direction::Out, Tick(t))
                        .unwrap(),
                    "at {t}, canon {canon}, moved to {to}"
                );
            }
        }
    }
}

#[test]
fn batch_edits_keep_unchanged_later_snapshot_usable_at_its_original_canon() {
    let mut w = World::in_memory(schema()).unwrap();
    let p = w.create_entity("N", None).unwrap();
    let mut leaves = vec![];
    for _ in 0..256 {
        let e = w.create_entity("N", None).unwrap();
        w.assert(e, "visits", Value::Ref(p), Some(Tick(40)))
            .unwrap();
        leaves.push(
            w.retract(e, "visits", Value::Ref(p), Some(Tick(48)))
                .unwrap()
                .entries[0],
        );
    }
    let old = w.latest_tx();
    w.prepare_neighbor_snapshots(p, "visits", Direction::In, &[Tick(40), Tick(45), Tick(50)])
        .unwrap();
    for to in [43, 47, 42] {
        let mut tx = w.begin();
        for &entry in &leaves {
            tx.correct(entry, moved(to)).unwrap();
        }
        tx.commit().unwrap();
        assert_eq!(
            w.lookup("visits", &Value::Ref(p), Tick(45)).unwrap().len(),
            if to > 45 { 256 } else { 0 }
        );
    }
    let meter = WorkMeter::bounded(16, None);
    assert!(
        w.at_canon(old)
            .metered(&meter)
            .lookup("visits", &Value::Ref(p), Tick(50))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        w.at_canon(old)
            .lookup("visits", &Value::Ref(p), Tick(45))
            .unwrap()
            .len(),
        256
    );
}

#[test]
fn bidirectional_catch_up_private_rollback_and_metering() {
    let schema = Schema::new().node_type("N").attribute(
        AttrDef::new("ally", ValueType::Ref, Kind::State, Cardinality::Many).bidirectional(),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut writer = World::create(&path, schema).unwrap();
    let low = writer.create_entity("N", None).unwrap();
    let hub = writer.create_entity("N", None).unwrap();
    let high = writer.create_entity("N", None).unwrap();
    writer
        .assert(hub, "ally", Value::Ref(hub), Some(Tick(i64::MIN)))
        .unwrap();
    writer
        .assert(low, "ally", Value::Ref(high), Some(Tick(i64::MAX)))
        .unwrap();
    let mut reader = World::open(&path).unwrap();
    reader
        .prepare_neighbor_snapshots(
            hub,
            "ally",
            Direction::In,
            &[Tick(i64::MIN), Tick(0), Tick(i64::MAX)],
        )
        .unwrap();
    let before = writer.latest_tx();
    let mut txn = writer.begin();
    for p in [low, high] {
        txn.assert(hub, "ally", Value::Ref(p), Some(Tick(-1)))
            .unwrap();
    }
    txn.retract(hub, "ally", Value::Ref(hub), Some(Tick(5)))
        .unwrap();
    txn.commit().unwrap();
    reader.catch_up().unwrap();
    for canon in [before, writer.latest_tx()] {
        for tick in [i64::MIN, -1, 0, 1, 4, 5, i64::MAX - 1, i64::MAX].map(Tick) {
            let a = reader.at_canon(canon);
            let b = writer.at_canon(canon);
            assert_eq!(
                a.as_of(hub, "ally", tick).unwrap(),
                b.as_of(hub, "ally", tick).unwrap()
            );
            assert_eq!(
                a.neighbors(hub, "ally", Direction::Both, tick).unwrap(),
                b.neighbors(hub, "ally", Direction::Both, tick).unwrap()
            );
            assert_eq!(
                a.non_neighbors(hub, "ally", Direction::Out, tick, "N")
                    .unwrap(),
                b.non_neighbors(hub, "ally", Direction::Out, tick, "N")
                    .unwrap()
            );
        }
    }
    // The same journal prefix produces identical checkpoint bytes with and
    // without a prepared scope, including after catch-up.
    writer.checkpoint().unwrap();
    let checkpoint = dir.path().join("world.kala.checkpoint.0");
    let ordinary = std::fs::read(&checkpoint).unwrap();
    reader.checkpoint().unwrap();
    assert_eq!(std::fs::read(checkpoint).unwrap(), ordinary);
    let read = |meter: &WorkMeter<'_>| {
        reader
            .at_canon(before)
            .metered(meter)
            .lookup("ally", &Value::Ref(hub), Tick(1))
    };
    let meter = WorkMeter::new();
    let answer = read(&meter).unwrap();
    let count = meter.keys();
    assert!(read(&WorkMeter::bounded(count - 1, None)).is_err());
    assert_eq!(read(&WorkMeter::bounded(count, None)).unwrap(), answer);
    let mut tx = reader.into_transaction();
    tx.with(|tx| tx.retract(hub, "ally", Value::Ref(low), Some(Tick(0))))
        .unwrap();
    assert_eq!(
        tx.read_view().unwrap().as_of(hub, "ally", Tick(0)).unwrap(),
        [Value::Ref(hub), Value::Ref(high)]
    );
    let restored = tx.rollback();
    assert_eq!(
        restored.as_of(hub, "ally", Tick(0)).unwrap(),
        writer.as_of(hub, "ally", Tick(0)).unwrap()
    );
}

#[test]
fn query_scope_is_capped_and_reads_at_its_preparation_canon() {
    let mut w = World::in_memory(schema()).unwrap();
    let hub = w.create_entity("N", None).unwrap();
    let mut tx = w.begin();
    for _ in 0..64 {
        let guest = tx.create_entity("N", None).unwrap();
        tx.assert(guest, "visits", Value::Ref(hub), Some(Tick(0)))
            .unwrap();
    }
    tx.commit_quiet().unwrap();
    let original = w.latest_tx();
    let mut tx = w.begin();
    let guest = tx.create_entity("N", None).unwrap();
    tx.assert(guest, "visits", Value::Ref(hub), Some(Tick(0)))
        .unwrap();
    tx.commit_quiet().unwrap();
    let meter = WorkMeter::new();
    let old = w.at_canon(original).metered(&meter);
    let scope = old
        .query_neighbor_snapshots(hub, "visits", Direction::In)
        .unwrap()
        .unwrap();
    assert_eq!(
        scope
            .view()
            .neighbors(hub, "visits", Direction::In, Tick(0))
            .unwrap()
            .len(),
        64
    );
    assert!(
        old.query_neighbor_snapshots(hub, "visits", Direction::In)
            .unwrap()
            .is_none()
    );
    drop(scope);
    assert!(
        old.cached_neighbor_snapshots(hub, "visits", Direction::In)
            .is_some()
    );
    assert!(
        w.at_canon(w.latest_tx())
            .metered(&meter)
            .cached_neighbor_snapshots(hub, "visits", Direction::In)
            .is_none()
    );
    let mut tx = w.begin();
    for t in 1..=4096 {
        if t % 2 == 1 {
            tx.retract(guest, "visits", Value::Ref(hub), Some(Tick(t)))
                .unwrap();
        } else {
            tx.assert(guest, "visits", Value::Ref(hub), Some(Tick(t)))
                .unwrap();
        }
    }
    tx.commit_quiet().unwrap();
    assert!(
        w.at_canon(original)
            .metered(&meter)
            .cached_neighbor_snapshots(hub, "visits", Direction::In)
            .is_none()
    );
    let view = w.at_canon(w.latest_tx()).metered(&meter);
    assert!(
        view.query_neighbor_snapshots(hub, "visits", Direction::In)
            .unwrap()
            .is_none()
    );
}

#[test]
fn corrections_past_the_event_allowance_drop_the_preparation_and_reads_stay_correct() {
    let mut w = World::in_memory(schema()).unwrap();
    let place = w.create_entity("N", None).unwrap();
    let greg = w.create_entity("N", None).unwrap();
    let arrival = w
        .assert(greg, "visits", Value::Ref(place), Some(Tick(1)))
        .unwrap()
        .entries[0];
    let ticks = [Tick(0), Tick(10_000)];
    w.prepare_neighbor_snapshots(greg, "visits", Direction::Out, &ticks)
        .unwrap();
    let there = |w: &World, t: i64| {
        !w.neighbors(greg, "visits", Direction::Out, Tick(t))
            .unwrap()
            .is_empty()
    };
    // Each move to a new date adds one event key and removes none. The
    // arrival's own key is the first; 4,096 more are allowed.
    for date in 2..=4_097 {
        w.correct(arrival, moved(date)).unwrap();
        assert!(w.has_neighbor_snapshots(), "dropped early at {date}");
    }
    assert!(!there(&w, 4_096) && there(&w, 4_097));
    let before = kala_core::SnapshotPath::EventsOverflowed.count();
    w.correct(arrival, moved(4_098)).unwrap();
    assert!(!w.has_neighbor_snapshots());
    assert!(kala_core::SnapshotPath::EventsOverflowed.count() > before);
    // The ordinary indexes answer from here on.
    assert!(!there(&w, 4_097) && there(&w, 4_098) && there(&w, 10_000));
    w.correct(arrival, moved(5_000)).unwrap();
    assert!(!there(&w, 4_999) && there(&w, 5_000));
    // Preparing again starts from the one current date.
    w.prepare_neighbor_snapshots(greg, "visits", Direction::Out, &ticks)
        .unwrap();
    assert!(w.has_neighbor_snapshots());
    w.correct(arrival, moved(6_000)).unwrap();
    assert!(w.has_neighbor_snapshots());
    assert!(!there(&w, 5_999) && there(&w, 6_000));
}

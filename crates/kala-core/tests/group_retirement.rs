//! Node retirement inside a shared journal sync: each member of a commit
//! group is validated against the members accepted before it, exactly as if
//! they had committed one after another.
use kala_core::log::{LogHook, on_log_hook};
use kala_core::{
    AttrDef, Cardinality, EntityId, Error, Kind, OwnedTxn, Schema, Tick, TxId, Txn, Value,
    ValueType, WorkMeter, World,
};
use std::cell::Cell;
use std::fs;
use std::path::Path;
use std::rc::Rc;

/// A hub that knows each of six people from tick 10.
fn world(path: &Path) -> (EntityId, Vec<EntityId>) {
    let schema = Schema::new()
        .node_type("Person")
        .attribute(AttrDef::new(
            "score",
            ValueType::I64,
            Kind::State,
            Cardinality::Many,
        ))
        .attribute(
            AttrDef::new("knows", ValueType::Ref, Kind::State, Cardinality::Many).directed(),
        );
    let mut w = World::create(path, schema).unwrap();
    let hub = w.create_entity("Person", Some("hub")).unwrap();
    let mut people = Vec::new();
    for i in 0..6 {
        let person = w.create_entity("Person", Some(&format!("p{i}"))).unwrap();
        w.assert(hub, "knows", Value::Ref(person), Some(Tick(10)))
            .unwrap();
        people.push(person);
    }
    (hub, people)
}

/// Counts every journal sync this thread makes from now on.
fn count_syncs() -> Rc<Cell<u32>> {
    fn arm(count: Rc<Cell<u32>>) {
        on_log_hook(LogHook::BeforeSync, move || {
            count.set(count.get() + 1);
            arm(count.clone());
        });
    }
    let count = Rc::new(Cell::new(0));
    arm(count.clone());
    count
}

fn edit(path: &Path, f: impl FnOnce(&mut Txn<'_>)) -> OwnedTxn {
    let mut tx = World::open(path).unwrap().into_transaction();
    tx.with(f);
    tx
}

fn retire(path: &Path, node: EntityId, tick: i64) -> OwnedTxn {
    edit(path, |tx| {
        tx.retire_node(node, Tick(tick)).unwrap();
    })
}

fn score(path: &Path, node: EntityId, value: i64, tick: i64) -> OwnedTxn {
    edit(path, |tx| {
        tx.assert(node, "score", Value::I64(value), Some(Tick(tick)))
            .unwrap();
    })
}

/// Records how many people the hub knows at tick 60: a write that depends
/// on the lifetime of every one of them.
fn tally(path: &Path, hub: EntityId, tick: i64) -> OwnedTxn {
    edit(path, |tx| {
        let known = tx
            .values_at(hub, "knows", Tick(60), 64, 65536, &WorkMeter::new())
            .unwrap()
            .values
            .len();
        tx.assert(hub, "score", Value::I64(known as i64), Some(Tick(tick)))
            .unwrap();
    })
}

/// Commits `edits` as one group under exactly one journal sync.
fn group(syncs: &Cell<u32>, edits: Vec<OwnedTxn>) -> Vec<Result<TxId, Error>> {
    let before = syncs.get();
    let outcomes = OwnedTxn::commit_group(edits).unwrap();
    assert_eq!(syncs.get(), before + 1);
    outcomes
        .into_iter()
        .map(|(_, result)| result.map(|commit| commit.tx))
        .collect()
}

fn visible(world: &World, node: EntityId, tick: i64) -> bool {
    world
        .at_canon(world.latest_tx())
        .is_visible_at(node, Tick(tick))
}

#[test]
fn the_first_retirements_of_a_world_conflict_within_one_group_and_retry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let (_, p) = world(&path);
    let syncs = count_syncs();
    // Both members declare the built-in marker. Only one declaration lands.
    let outcomes = group(
        &syncs,
        vec![retire(&path, p[0], 55), retire(&path, p[1], 55)],
    );
    assert!(outcomes[0].is_ok());
    assert!(matches!(outcomes[1], Err(Error::Conflict(_))));
    let w = World::open(&path).unwrap();
    assert!(!visible(&w, p[0], 55));
    assert!(visible(&w, p[1], 55));
    // The refused retirement succeeds when repeated, and two retirements
    // share a group once the marker exists.
    let outcomes = group(
        &syncs,
        vec![retire(&path, p[1], 55), retire(&path, p[2], 55)],
    );
    assert!(outcomes.iter().all(Result::is_ok));
    let w = World::open(&path).unwrap();
    assert!(!visible(&w, p[1], 55) && !visible(&w, p[2], 55));
    assert!(visible(&w, p[3], 55));
}

#[test]
fn a_group_orders_a_retirement_against_facts_on_the_same_node() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let (_, p) = world(&path);
    let before = OwnedTxn::commit_group(vec![retire(&path, p[0], 55)])
        .unwrap()
        .remove(0)
        .1
        .unwrap()
        .tx;
    let syncs = count_syncs();
    let conflict = |outcome: &Result<TxId, Error>, node| {
        matches!(
            outcome,
            Err(Error::RetirementConflict { entity, retirement: Tick(55), fact: Tick(70) })
                if *entity == node
        )
    };

    // A later fact behind the retirement of its node is refused.
    let outcomes = group(
        &syncs,
        vec![retire(&path, p[1], 55), score(&path, p[1], 1, 70)],
    );
    assert!(outcomes[0].is_ok() && conflict(&outcomes[1], p[1]));
    // A backdated retirement behind a later fact on its node is refused.
    let outcomes = group(
        &syncs,
        vec![score(&path, p[2], 1, 70), retire(&path, p[2], 55)],
    );
    assert!(outcomes[0].is_ok() && conflict(&outcomes[1], p[2]));
    // An earlier fact is no conflict, and each member keeps its own canon.
    let outcomes = group(
        &syncs,
        vec![retire(&path, p[3], 55), score(&path, p[3], 1, 40)],
    );
    let retired = *outcomes[0].as_ref().unwrap();
    assert_eq!(*outcomes[1].as_ref().unwrap(), TxId(retired.0 + 1));
    // A later reference to the retired node is refused like a fact on it.
    let outcomes = group(
        &syncs,
        vec![
            retire(&path, p[4], 55),
            edit(&path, |tx| {
                tx.assert(p[5], "knows", Value::Ref(p[4]), Some(Tick(70)))
                    .unwrap();
            }),
        ],
    );
    assert!(outcomes[0].is_ok() && conflict(&outcomes[1], p[4]));

    let w = World::open(&path).unwrap();
    assert_eq!(
        p.iter()
            .map(|&node| visible(&w, node, 60))
            .collect::<Vec<_>>(),
        [false, false, true, false, false, true]
    );
    let latest = w.at_canon(w.latest_tx());
    assert!(latest.as_of(p[1], "score", Tick(70)).unwrap().is_empty());
    assert_eq!(
        latest.as_of(p[2], "score", Tick(70)).unwrap(),
        [Value::I64(1)]
    );
    assert_eq!(
        latest.as_of(p[3], "score", Tick(40)).unwrap(),
        [Value::I64(1)]
    );
    assert!(
        w.at_canon(retired)
            .as_of(p[3], "score", Tick(40))
            .unwrap()
            .is_empty()
    );
    assert!(!w.at_canon(retired).is_visible_at(p[3], Tick(60)));
    for &node in &p[1..] {
        assert!(w.at_canon(before).is_visible_at(node, Tick(60)));
    }

    // The grouped journal replays to the indexes a checkpoint carries.
    w.checkpoint().unwrap();
    drop(w);
    let journal = dir.path().join("journal-only.kala");
    fs::copy(&path, &journal).unwrap();
    let from_checkpoint = World::open_read_only(&path).unwrap();
    assert_eq!(from_checkpoint.replayed_commits(), 0);
    assert_eq!(
        from_checkpoint.index_dump(),
        World::open_read_only(&journal).unwrap().index_dump()
    );
}

#[test]
fn a_grouped_retirement_invalidates_a_later_members_read_of_the_node() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let (hub, p) = world(&path);
    drop(OwnedTxn::commit_group(vec![retire(&path, p[0], 55)]).unwrap());
    let syncs = count_syncs();
    // The tally counted a person the retirement ahead of it removes.
    let outcomes = group(&syncs, vec![retire(&path, p[1], 55), tally(&path, hub, 60)]);
    assert!(outcomes[0].is_ok());
    assert!(matches!(outcomes[1], Err(Error::Conflict(_))));
    // Beside an unrelated write the same read stands, and it counts neither
    // retired person.
    let outcomes = group(
        &syncs,
        vec![score(&path, p[2], 1, 70), tally(&path, hub, 60)],
    );
    assert!(outcomes.iter().all(Result::is_ok));
    let w = World::open(&path).unwrap();
    assert_eq!(
        w.at_canon(w.latest_tx())
            .as_of(hub, "score", Tick(60))
            .unwrap(),
        [Value::I64(4)]
    );
}

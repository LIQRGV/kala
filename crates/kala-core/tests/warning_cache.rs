//! A handle keeps the overlap intervals of several cardinality-one sides
//! between commits. These tests pin when a side is reused, when it is
//! dropped, and that the warnings equal the before/after overlap diff
//! whichever path computed them.

use kala_core::WarningCachePath::{Cleared, Evicted, Hit, Miss, Touched};
use kala_core::*;

fn schema() -> Schema {
    Schema::new()
        .node_type("N")
        .attribute(AttrDef::new("at", ValueType::Ref, Kind::State, Cardinality::One).directed())
}

fn counts() -> [u64; 5] {
    [Hit, Miss, Touched, Evicted, Cleared].map(WarningCachePath::count)
}

/// The paths taken since `since`, as `[hit, miss, touched, evicted, cleared]`.
fn taken(since: [u64; 5]) -> [u64; 5] {
    let now = counts();
    std::array::from_fn(|i| now[i] - since[i])
}

/// Commits `write` and requires its warnings to be the overlap diff.
fn checked(w: &mut World, write: impl FnOnce(&mut World) -> Warnings) {
    let before = w.overlaps("at").unwrap();
    let warnings = write(w);
    let after = w.overlaps("at").unwrap();
    for o in &warnings.introduced {
        assert!(after.contains(o) && !before.contains(o), "introduced {o:?}");
    }
    for o in &warnings.resolved {
        assert!(before.contains(o) && !after.contains(o), "resolved {o:?}");
    }
    for o in &after {
        assert!(
            before.contains(o) || warnings.introduced.contains(o),
            "missed {o:?}"
        );
    }
    for o in &before {
        assert!(
            after.contains(o) || warnings.resolved.contains(o),
            "kept {o:?}"
        );
    }
}

struct Fixture {
    w: World,
    people: Vec<EntityId>,
    places: Vec<EntityId>,
}

fn fixture(w: World, people: usize) -> Fixture {
    let mut w = w;
    let mut setup = w.begin();
    let people = (0..people)
        .map(|_| setup.create_entity("N", None).unwrap())
        .collect();
    let places = (0..32)
        .map(|_| setup.create_entity("N", None).unwrap())
        .collect();
    setup.commit_quiet().unwrap();
    Fixture { w, people, places }
}

fn visit(f: &mut Fixture, who: usize, place: usize, tick: i64) {
    let (person, place) = (f.people[who], Value::Ref(f.places[place]));
    checked(&mut f.w, |w| {
        w.assert(person, "at", place, Some(Tick(tick)))
            .unwrap()
            .warnings
    });
}

#[test]
fn alternating_between_two_people_reuses_both_sides() {
    let mut f = fixture(World::in_memory(schema()).unwrap(), 2);
    let start = counts();
    visit(&mut f, 0, 0, 0);
    visit(&mut f, 1, 0, 0);
    assert_eq!(taken(start), [0, 2, 0, 0, 0]);
    let start = counts();
    for i in 1..=20 {
        // Each visit overlaps the open-ended one before it.
        visit(&mut f, (i % 2) as usize, i as usize, i);
    }
    assert_eq!(taken(start), [20, 0, 0, 0, 0]);
    assert!(!f.w.overlaps("at").unwrap().is_empty());
}

#[test]
fn a_commit_on_the_ordinary_path_drops_only_the_side_it_wrote() {
    let mut f = fixture(World::in_memory(schema()).unwrap(), 2);
    visit(&mut f, 0, 0, 0);
    visit(&mut f, 1, 0, 0);
    // Two values on one side in one commit: not the single-value path.
    let (person, a, b) = (f.people[0], f.places[1], f.places[2]);
    let start = counts();
    checked(&mut f.w, |w| {
        let mut tx = w.begin();
        tx.assert(person, "at", Value::Ref(a), Some(Tick(5)))
            .unwrap();
        tx.assert(person, "at", Value::Ref(b), Some(Tick(6)))
            .unwrap();
        tx.commit().unwrap().warnings
    });
    assert_eq!(taken(start), [0, 0, 1, 0, 0]);
    let start = counts();
    visit(&mut f, 1, 3, 9);
    assert_eq!(taken(start), [1, 0, 0, 0, 0], "the other side survived");
    let start = counts();
    visit(&mut f, 0, 3, 9);
    assert_eq!(taken(start), [0, 1, 0, 0, 0], "the written side is rebuilt");
}

#[test]
fn a_quiet_commit_drops_the_side_it_wrote_too() {
    let mut f = fixture(World::in_memory(schema()).unwrap(), 1);
    visit(&mut f, 0, 0, 0);
    let (person, place) = (f.people[0], f.places[1]);
    let mut tx = f.w.begin();
    tx.assert(person, "at", Value::Ref(place), Some(Tick(3)))
        .unwrap();
    tx.commit_quiet().unwrap();
    let start = counts();
    visit(&mut f, 0, 2, 7);
    assert_eq!(taken(start), [0, 1, 0, 0, 0]);
}

fn visit_attr(f: &mut Fixture, attr: &str, who: usize, place: usize, tick: i64) {
    let (person, place) = (f.people[who], Value::Ref(f.places[place]));
    let before = f.w.overlaps(attr).unwrap();
    let warnings =
        f.w.assert(person, attr, place, Some(Tick(tick)))
            .unwrap()
            .warnings;
    let after = f.w.overlaps(attr).unwrap();
    for o in &warnings.introduced {
        assert!(after.contains(o) && !before.contains(o), "introduced {o:?}");
    }
    for o in &warnings.resolved {
        assert!(before.contains(o) && !after.contains(o), "resolved {o:?}");
    }
    for o in &after {
        assert!(
            before.contains(o) || warnings.introduced.contains(o),
            "missed {o:?}"
        );
    }
    for o in &before {
        assert!(
            after.contains(o) || warnings.resolved.contains(o),
            "kept {o:?}"
        );
    }
}

#[test]
fn non_overlap_schema_commits_preserve_cached_sides_while_overlap_edits_clear_them() {
    let mut f = fixture(World::in_memory(schema()).unwrap(), 2);
    visit(&mut f, 0, 0, 0);
    visit(&mut f, 1, 0, 0);
    let start = counts();
    let mut tx = f.w.begin();
    tx.declare_node_type("M").unwrap();
    tx.declare_attribute(AttrDef::new(
        "extra",
        ValueType::I64,
        Kind::State,
        Cardinality::One,
    ))
    .unwrap();
    tx.world_setting("tick_unit", "turn").unwrap();
    tx.commit().unwrap();
    let mut tx = f.w.begin();
    tx.deprecate_attribute("extra").unwrap();
    tx.commit().unwrap();
    visit(&mut f, 0, 1, 4);
    visit(&mut f, 1, 1, 4);
    assert_eq!(taken(start), [2, 0, 0, 0, 0]);

    // An overlap-relevant schema edit (renaming the attribute) clears every cached side.
    let start = counts();
    let mut tx = f.w.begin();
    tx.rename_attribute("at", "located_at").unwrap();
    tx.commit().unwrap();
    visit_attr(&mut f, "located_at", 0, 2, 8);
    visit_attr(&mut f, "located_at", 1, 2, 8);
    assert_eq!(taken(start), [0, 2, 0, 0, 1]);
}

#[test]
fn another_handles_commit_drops_only_touched_sides_on_catch_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("world.kala");
    let mut f = fixture(World::create(&path, schema()).unwrap(), 2);
    visit(&mut f, 0, 0, 0);
    visit(&mut f, 1, 0, 0);
    let mut other = World::open(&path).unwrap();
    let written = other
        .assert(f.people[0], "at", Value::Ref(f.places[1]), Some(Tick(2)))
        .unwrap();
    let start = counts();
    // Catching up applies only `people[0]`, leaving untouched `people[1]` exact.
    f.w.catch_up().unwrap();
    visit(&mut f, 1, 2, 5);
    assert_eq!(taken(start), [1, 0, 1, 0, 0]);
    let start = counts();
    visit(&mut f, 0, 2, 5);
    assert_eq!(taken(start), [0, 1, 0, 0, 0]);

    // A correction by another handle also invalidates only its target side.
    other
        .correct(written.entries[0], Correction::Delete)
        .unwrap();
    let start = counts();
    f.w.catch_up().unwrap();
    visit(&mut f, 1, 3, 8);
    assert_eq!(taken(start), [1, 0, 1, 0, 0]);
    let start = counts();
    visit(&mut f, 0, 3, 8);
    assert_eq!(taken(start), [0, 1, 0, 0, 0]);

    // An unrelated schema commit on another handle preserves both cached sides.
    let mut tx = other.begin();
    tx.declare_node_type("M").unwrap();
    tx.commit().unwrap();
    let start = counts();
    f.w.catch_up().unwrap();
    visit(&mut f, 0, 4, 11);
    visit(&mut f, 1, 4, 11);
    assert_eq!(taken(start), [2, 0, 0, 0, 0]);

    // An overlap-relevant schema commit on another handle clears all cached sides.
    let mut tx = other.begin();
    tx.rename_attribute("at", "located_at").unwrap();
    tx.commit().unwrap();
    let start = counts();
    f.w.catch_up().unwrap();
    visit_attr(&mut f, "located_at", 0, 5, 14);
    visit_attr(&mut f, "located_at", 1, 5, 14);
    assert_eq!(taken(start), [0, 2, 0, 0, 1]);
}

#[test]
fn the_ninth_side_evicts_the_least_recently_used() {
    let mut f = fixture(World::in_memory(schema()).unwrap(), 9);
    for who in 0..8 {
        visit(&mut f, who, 0, 0);
    }
    // Use the first person again, so the second is now the oldest.
    visit(&mut f, 0, 1, 1);
    let start = counts();
    visit(&mut f, 8, 0, 0);
    assert_eq!(taken(start), [0, 1, 0, 1, 0]);
    let start = counts();
    visit(&mut f, 0, 2, 2);
    assert_eq!(taken(start), [1, 0, 0, 0, 0]);
    let start = counts();
    visit(&mut f, 1, 1, 1);
    assert_eq!(taken(start), [0, 1, 0, 1, 0]);
}

//! One visit is one normal author transaction, with a separate quiet setup.
use kala_core::{
    AttrDef, Cardinality, Correction, EntryId, Kind, Schema, Tick, Value, ValueType, World,
};
use std::error::Error;
use std::time::Instant;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn seeded_schema(card: Cardinality) -> Schema {
    Schema::new()
        .node_type("N")
        .attribute(AttrDef::new("at", ValueType::Ref, Kind::State, card).directed())
}

fn populate(w: &mut World, n: usize) -> Result<Vec<EntryId>> {
    let mut setup = w.begin();
    let hubs = [
        setup.create_entity("N", None)?,
        setup.create_entity("N", None)?,
    ];
    let partners = (0..n)
        .map(|_| setup.create_entity("N", None))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    setup.commit_quiet()?;
    let mut middle = Vec::new();
    for hub in hubs {
        for (i, &dst) in partners.iter().enumerate() {
            let mut tx = w.begin();
            let tick = i as i64 * 10;
            tx.assert(hub, "at", Value::Ref(dst), Some(Tick(tick)))?;
            tx.retract(hub, "at", Value::Ref(dst), Some(Tick(tick + 10)))?;
            let write = tx.commit()?;
            if i == n / 2 {
                middle.push(write.entries[1]);
            }
        }
    }
    Ok(middle)
}

fn timed_edit(
    w: &mut World,
    moved: &mut [bool; 2],
    side: usize,
    entry: EntryId,
    n: usize,
) -> Result<u128> {
    moved[side] = !moved[side];
    let tick = (n / 2) as i64 * 10 + 10 + if moved[side] { 4 } else { 0 };
    let start = Instant::now();
    let mut tx = w.begin();
    tx.correct(
        entry,
        Correction::Replace {
            tick: Some(Tick(tick)),
            op: None,
            value: None,
            precision: None,
        },
    )?;
    assert_eq!(tx.commit()?.changed, 2);
    Ok(start.elapsed().as_nanos())
}

fn sample(n: usize, card: Cardinality, trial: usize) -> Result<()> {
    let schema = Schema::new()
        .node_type("N")
        .attribute(AttrDef::new("at", ValueType::Ref, Kind::State, card).directed());
    let mut w = World::in_memory(schema)?;
    let mut setup = w.begin();
    let hubs = [
        setup.create_entity("N", None)?,
        setup.create_entity("N", None)?,
    ];
    let partners = (0..n)
        .map(|_| setup.create_entity("N", None))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    setup.commit_quiet()?;
    let mut middle = Vec::new();
    let mut bulk = 0;
    for hub in hubs {
        let start = Instant::now();
        for (i, &dst) in partners.iter().enumerate() {
            let mut tx = w.begin();
            let tick = i as i64 * 10;
            tx.assert(hub, "at", Value::Ref(dst), Some(Tick(tick)))?;
            tx.retract(hub, "at", Value::Ref(dst), Some(Tick(tick + 10)))?;
            let write = tx.commit()?;
            if i == n / 2 {
                middle.push(write.entries[1]);
            }
        }
        bulk += start.elapsed().as_nanos();
    }
    // Loading left both hubs cached. An overlap-relevant schema commit drops
    // every cached side, so the first edit reads its hub's whole history again.
    let mut schema = w.begin();
    schema.rename_attribute("at", "at_tmp")?;
    schema.commit()?;
    let mut schema = w.begin();
    schema.rename_attribute("at_tmp", "at")?;
    schema.commit()?;
    let mut moved = [false; 2];
    let mut edit = |side: usize, entry: EntryId| -> Result<u128> {
        moved[side] = !moved[side];
        let tick = (n / 2) as i64 * 10 + 10 + if moved[side] { 4 } else { 0 };
        let start = Instant::now();
        let mut tx = w.begin();
        tx.correct(
            entry,
            Correction::Replace {
                tick: Some(Tick(tick)),
                op: None,
                value: None,
                precision: None,
            },
        )?;
        assert_eq!(tx.commit()?.changed, 2);
        Ok(start.elapsed().as_nanos())
    };
    let miss = edit(0, middle[0])?;
    let mut warm = Vec::new();
    for _ in 0..101 {
        warm.push(edit(0, middle[0])?);
    }
    warm.sort_unstable();
    // Hub 1 pays its own miss once, outside the alternating sample.
    edit(1, middle[1])?;
    let mut alternating = 0;
    for i in 0..100 {
        let side = 1 - i % 2;
        alternating += edit(side, middle[side])?;
    }
    println!(
        "{trial},{n},{card:?},{miss},{},{},{}",
        warm[50],
        alternating / 100,
        bulk / 2
    );
    Ok(())
}

fn sample_invalidation(n: usize, trial: usize) -> Result<()> {
    // Part 1: In-memory schema scenarios (matching default `sample` baseline).
    let mut w = World::in_memory(seeded_schema(Cardinality::One))?;
    let middle = populate(&mut w, n)?;
    let mut moved = [false; 2];

    // Ensure hub 0 is cached, then declare an unrelated node type.
    timed_edit(&mut w, &mut moved, 0, middle[0], n)?;
    let mut schema = w.begin();
    schema.declare_node_type("M")?;
    schema.commit()?;
    let after_node_type = timed_edit(&mut w, &mut moved, 0, middle[0], n)?;

    // Ensure hub 0 is cached, then declare a new unrelated attribute.
    let mut schema = w.begin();
    schema.declare_attribute(AttrDef::new(
        "extra",
        ValueType::I64,
        Kind::State,
        Cardinality::One,
    ))?;
    schema.commit()?;
    let after_new_attr = timed_edit(&mut w, &mut moved, 0, middle[0], n)?;

    let mut warm = Vec::with_capacity(51);
    for _ in 0..51 {
        warm.push(timed_edit(&mut w, &mut moved, 0, middle[0], n)?);
    }
    warm.sort_unstable();
    let mem_warm = warm[25];

    // Part 2: File-backed scenarios (reopen miss & cross-handle catch_up).
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("world.kala");
    let mut file_w = World::create(&path, seeded_schema(Cardinality::One))?;
    let file_middle = populate(&mut file_w, n)?;
    drop(file_w);

    let mut file_w = World::open(&path)?;
    let mut file_moved = [false; 2];
    let true_cold_miss = timed_edit(&mut file_w, &mut file_moved, 0, file_middle[0], n)?;
    // Warm both hubs on `file_w`.
    timed_edit(&mut file_w, &mut file_moved, 1, file_middle[1], n)?;

    // Another handle mutates only hub 0.
    let mut other = World::open(&path)?;
    let mut other_moved = [file_moved[0], file_moved[1]];
    timed_edit(&mut other, &mut other_moved, 0, file_middle[0], n)?;
    file_moved[0] = other_moved[0];
    drop(other);

    file_w.catch_up()?;
    // Untouched hub 1 vs touched hub 0 after catch_up.
    let after_catch_up_untouched = timed_edit(&mut file_w, &mut file_moved, 1, file_middle[1], n)?;
    let after_catch_up_touched = timed_edit(&mut file_w, &mut file_moved, 0, file_middle[0], n)?;

    let mut file_warm = Vec::with_capacity(11);
    for _ in 0..11 {
        file_warm.push(timed_edit(
            &mut file_w,
            &mut file_moved,
            1,
            file_middle[1],
            n,
        )?);
    }
    file_warm.sort_unstable();

    println!(
        "{trial},{n},{after_node_type},{after_new_attr},{mem_warm},\
         {true_cold_miss},{after_catch_up_untouched},{after_catch_up_touched},{}",
        file_warm[5]
    );
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.as_slice() == ["--invalidation"] {
        println!(
            "trial,visits,after_node_type_ns,after_new_attr_ns,mem_warm_ns,\
             true_cold_miss_ns,after_catch_up_untouched_ns,after_catch_up_touched_ns,file_warm_ns"
        );
        for trial in 1..=5 {
            for n in [256, 1024, 4096] {
                sample_invalidation(n, trial)?;
            }
        }
        return Ok(());
    }
    println!(
        "trial,visits,cardinality,first_miss_ns,warm_median_ns,alternating_mean_ns,load_ns_per_side"
    );
    for trial in 0..5 {
        for n in [256, 1024, 4096] {
            let mut cards = [Cardinality::One, Cardinality::Many];
            if trial % 2 == 1 {
                cards.reverse();
            }
            for card in cards {
                sample(n, card, trial + 1)?;
            }
        }
    }
    Ok(())
}

//! One visit is one normal author transaction, with a separate quiet setup.
use kala_core::{
    AttrDef, Cardinality, Correction, EntryId, Kind, Schema, Tick, Value, ValueType, World,
};
use std::error::Error;
use std::time::Instant;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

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
    // Loading left both hubs cached. A schema commit drops every cached
    // side, so the first edit reads its hub's whole history again.
    let mut schema = w.begin();
    schema.declare_node_type("M")?;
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

fn main() -> Result<()> {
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

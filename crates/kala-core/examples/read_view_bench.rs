//! Release benchmark of `OwnedTxn::read_view()` across uncheckpointed tail sizes.
use kala_core::{AttrDef, Cardinality, Kind, Schema, Tick, Value, ValueType, World};
use std::{error::Error, time::Instant};

fn schema() -> Schema {
    Schema::new()
        .node_type("Person")
        .attribute(AttrDef::new(
            "name",
            ValueType::Str,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new("bio", ValueType::Str, Kind::State, Cardinality::One).unindexed())
        .attribute(AttrDef::new(
            "score",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "friend",
            ValueType::Ref,
            Kind::State,
            Cardinality::Many,
        ))
}

fn build_world(commits: usize) -> Result<World, Box<dyn Error>> {
    let mut w = World::in_memory(schema())?;
    let mut people = Vec::with_capacity(2_000);
    {
        let mut tx = w.begin();
        for i in 0..2_000 {
            let p = tx.create_entity("Person", Some(&format!("p{i}")))?;
            tx.assert(p, "name", Value::Str(format!("Person {i}")), Some(Tick(0)))?;
            tx.assert(
                p,
                "bio",
                Value::Str(format!(
                    "Longer biography text for person #{i} in the world."
                )),
                Some(Tick(0)),
            )?;
            people.push(p);
        }
        tx.commit()?;
    }
    for i in 0..commits {
        let mut tx = w.begin();
        let a = people[i % 2_000];
        let b = people[(i + 1) % 2_000];
        tx.assert(a, "score", Value::I64(i as i64), Some(Tick((i + 1) as i64)))?;
        if i % 4 == 0 {
            tx.assert(a, "friend", Value::Ref(b), Some(Tick((i + 1) as i64)))?;
        }
        tx.commit()?;
    }
    Ok(w)
}

fn measure<F>(name: &str, commits: usize, mut f: F) -> Result<(), Box<dyn Error>>
where
    F: FnMut(usize) -> Result<(), Box<dyn Error>>,
{
    let mut times = Vec::with_capacity(11);
    for i in 0..12 {
        let now = Instant::now();
        f(i)?;
        if i > 0 {
            times.push(now.elapsed().as_micros());
        }
    }
    times.sort();
    println!("{name},{commits},{},{}", times[5], times[10]);
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    println!("case,commits,median_us,p95_us");
    for commits in [1_000usize, 10_000, 20_000] {
        let mut w = build_world(commits)?;
        let target = w.entity_by_handle("p0").unwrap();
        let next_tick = Tick((commits + 10) as i64);

        measure("read_view_set", commits, |i| {
            let owned_world = std::mem::replace(&mut w, World::in_memory(schema())?);
            let mut owned = owned_world.into_transaction();
            owned.with(|tx| {
                tx.assert(
                    target,
                    "score",
                    Value::I64(999_999 + i as i64),
                    Some(next_tick),
                )
            })?;
            let view = owned.read_view()?;
            let got = view.as_of(target, "score", next_tick)?;
            assert!(got.contains(&Value::I64(999_999 + i as i64)), "{got:?}");
            w = owned.rollback();
            Ok(())
        })?;

        measure("read_view_create", commits, |i| {
            let owned_world = std::mem::replace(&mut w, World::in_memory(schema())?);
            let mut owned = owned_world.into_transaction();
            let created = owned.with(|tx| {
                let id = tx.create_entity("Person", Some(&format!("staged_{i}")))?;
                tx.assert(id, "name", Value::Str("Staged".into()), Some(next_tick))?;
                Ok::<_, kala_core::Error>(id)
            })?;
            let view = owned.read_view()?;
            let got = view.as_of(created, "name", next_tick)?;
            assert_eq!(got, [Value::Str("Staged".into())]);
            w = owned.rollback();
            Ok(())
        })?;

        let start = Instant::now();
        for i in 0..500 {
            let mut tx = w.begin();
            tx.assert(
                target,
                "score",
                Value::I64(1_000_000 + i),
                Some(Tick((commits + 100 + i as usize) as i64)),
            )?;
            tx.commit()?;
        }
        let ns_per_commit = start.elapsed().as_nanos() / 500;
        println!("commit_control,{commits},{ns_per_commit},0");
    }
    Ok(())
}

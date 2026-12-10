//! Matched, end-to-end native reads and corrections. Run in release mode.
use kala_core::{
    AttrDef, Cardinality, Correction, Direction, EdgeId, EntityId, EntryId, Kind, Schema, Tick,
    TxId, Value, ValueType, World,
};
use std::{error::Error, hint::black_box, time::Instant};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Neighbors = Vec<(EntityId, EdgeId)>;
const N: usize = 1024;
const UPDATES: usize = 24;
const ROUNDS: usize = 7;
const ATTR: &str = "located_in";

#[derive(Clone, Copy)]
struct Case {
    name: &'static str,
    dir: Direction,
    // For distinct partners each arrival is 10 ticks after the previous one.
    stay: i64,
    repeated: bool,
    cardinality: Cardinality,
    move_by: i64,
    batch: usize,
    extra_anchors: i64,
}

struct Fixture {
    w: World,
    hub: EntityId,
    edits: Vec<(EntryId, i64)>,
    anchors: Vec<Tick>,
}
impl Fixture {
    fn new(c: Case) -> Result<Self> {
        Self::with_visits(c, N)
    }
    fn with_visits(c: Case, visits: usize) -> Result<Self> {
        let schema = Schema::new()
            .node_type("N")
            .attribute(AttrDef::new(ATTR, ValueType::Ref, Kind::State, c.cardinality).directed());
        let mut w = World::in_memory(schema)?;
        let hub = w.create_entity("N", None)?;
        let recurring = w.create_entity("N", None)?;
        let mut edits = Vec::new();
        for i in 0..visits {
            let partner = if c.repeated {
                recurring
            } else {
                w.create_entity("N", None)?
            };
            let (src, dst) = if c.dir == Direction::In {
                (partner, hub)
            } else {
                (hub, partner)
            };
            let arrive = i as i64 * 10 + 1;
            let leave = arrive + c.stay;
            // Warnings on fixture generation are outside the measurement.
            // The timed corrections use ordinary commits with warnings enabled.
            let mut visit = w.begin();
            visit.assert(src, ATTR, Value::Ref(dst), Some(Tick(arrive)))?;
            visit.retract(src, ATTR, Value::Ref(dst), Some(Tick(leave)))?;
            let entry = visit.commit_quiet()?.entries[1];
            if (visits / 2..visits / 2 + c.batch).contains(&i) {
                edits.push((entry, leave));
            }
        }
        let boundary = edits[0].1 + 2;
        let start = boundary.rem_euclid(50) - 50;
        let last = visits as i64 * 10 + c.stay + 50 + 50 * c.extra_anchors;
        let anchors = (start..=last).step_by(50).map(Tick).collect();
        Ok(Self {
            w,
            hub,
            edits,
            anchors,
        })
    }
    fn prepare(&mut self, c: Case) -> Result<()> {
        Ok(self
            .w
            .prepare_neighbor_snapshots(self.hub, ATTR, c.dir, &self.anchors)?)
    }
    fn update(&mut self, c: Case, moved: bool) -> Result<()> {
        self.update_mode(c, moved, false)
    }
    fn update_mode(&mut self, c: Case, moved: bool, quiet: bool) -> Result<()> {
        let mut tx = self.w.begin();
        for &(entry, leave) in &self.edits {
            tx.correct(
                entry,
                Correction::Replace {
                    tick: Some(Tick(leave + if moved { c.move_by } else { 0 })),
                    op: None,
                    value: None,
                    precision: None,
                },
            )?;
        }
        let result = if quiet {
            tx.commit_quiet()?
        } else {
            tx.commit()?
        };
        assert_eq!(result.changed, c.batch * 2);
        Ok(())
    }
    fn reads(&self, c: Case, canon: TxId, ticks: &[Tick]) -> Result<Vec<Neighbors>> {
        let view = self.w.at_canon(canon);
        ticks
            .iter()
            .map(|&t| Ok(view.neighbors(self.hub, ATTR, c.dir, t)?))
            .collect()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Ordinary,
    Rebuild,
    Patch,
}

#[derive(Default)]
struct Times {
    build: u128,
    write: u128,
    read: u128,
    previous_read: u128,
}

fn run(c: Case) -> Result<()> {
    let mut oracle = Fixture::new(c)?;
    let leave = oracle.edits[0].1;
    let boundary = leave + 2;
    // Exact anchor, reverse from it, forward from it and unrelated historical ticks.
    let ticks = [
        Tick(boundary),
        Tick(boundary - 1),
        Tick(boundary + 1),
        Tick(boundary - 18),
        Tick(boundary + 24),
        Tick(leave + c.move_by - 1),
        Tick(37),
        Tick(8001),
    ];
    let base = oracle.w.latest_tx();
    let original = oracle.reads(c, base, &ticks)?;
    oracle.update(c, true)?;
    let moved = oracle.reads(c, oracle.w.latest_tx(), &ticks)?;
    assert_ne!(original, moved);
    // Number of stored entity IDs across all starting snapshots. Every visit
    // is disjoint in the repeated-pair control, so this also counts that case.
    let member_slots: usize = oracle
        .anchors
        .iter()
        .map(|t| {
            (0..N)
                .filter(|&i| {
                    let arrival = i as i64 * 10 + 1;
                    arrival <= t.0 && t.0 < arrival + c.stay
                })
                .count()
        })
        .sum();
    let modes = [Mode::Ordinary, Mode::Rebuild, Mode::Patch];
    let mut samples: [Vec<Times>; 3] = Default::default();
    for round in 0..=ROUNDS {
        for j in 0..3 {
            let ix = (round + j) % 3;
            let mode = modes[ix];
            let mut fx = Fixture::new(c)?;
            let mut sample = Times::default();
            if mode != Mode::Ordinary {
                let start = Instant::now();
                fx.prepare(c)?;
                sample.build = start.elapsed().as_nanos();
            }
            // Time commits in a separate phase. A full ordinary read can evict
            // the write working set, distorting a comparison of write latency.
            let start = Instant::now();
            for change in 0..UPDATES {
                if mode == Mode::Rebuild {
                    fx.w.clear_neighbor_snapshots();
                }
                fx.update(c, change % 2 == 0)?;
                if mode == Mode::Rebuild {
                    fx.prepare(c)?;
                }
            }
            sample.write = start.elapsed().as_nanos();
            let latest = fx.w.latest_tx();
            assert_eq!(fx.reads(c, base, &ticks)?, original);
            let previous = TxId(latest.0 - 1);
            assert_eq!(fx.reads(c, latest, &ticks)?, original);
            assert_eq!(fx.reads(c, previous, &ticks)?, moved);
            for (canon, time) in [
                (latest, &mut sample.read),
                (previous, &mut sample.previous_read),
            ] {
                let start = Instant::now();
                for _ in 0..UPDATES {
                    black_box(fx.reads(c, canon, &ticks)?);
                }
                *time = start.elapsed().as_nanos();
            }
            if round != 0 {
                samples[ix].push(sample);
            }
        }
    }
    for (mode, mut v) in ["ordinary", "rebuild", "patch"].into_iter().zip(samples) {
        v.sort_unstable_by_key(|s| s.build);
        let build = v[ROUNDS / 2].build;
        v.sort_unstable_by_key(|s| s.write);
        let write = v[ROUNDS / 2].write / UPDATES as u128;
        v.sort_unstable_by_key(|s| s.read);
        let read = v[ROUNDS / 2].read / (UPDATES * ticks.len()) as u128;
        v.sort_unstable_by_key(|s| s.previous_read);
        let previous = v[ROUNDS / 2].previous_read / (UPDATES * ticks.len()) as u128;
        println!(
            "{},{mode},{},{member_slots},{build},{write},{read},{previous}",
            c.name,
            oracle.anchors.len()
        );
    }
    Ok(())
}

fn main() -> Result<()> {
    let busy = Case {
        name: "busy_short",
        dir: Direction::In,
        stay: 302,
        repeated: false,
        cardinality: Cardinality::Many,
        move_by: 4,
        batch: 1,
        extra_anchors: 0,
    };
    println!(
        "case,mode,anchor_grid_size,initial_grid_members,initial_build_ns,ns_per_commit,latest_read_ns,previous_read_ns"
    );
    if std::env::args().any(|a| a == "--warning-scaling") {
        for visits in [256, 1024, 4096] {
            for cardinality in [Cardinality::One, Cardinality::Many] {
                let case = Case {
                    dir: Direction::Out,
                    stay: 10,
                    cardinality,
                    ..busy
                };
                for quiet in [true, false] {
                    let mut f = Fixture::with_visits(case, visits)?;
                    let start = Instant::now();
                    f.update_mode(case, true, quiet)?;
                    let first = start.elapsed().as_nanos();
                    let mut times = Vec::new();
                    for i in 0..101 {
                        let start = Instant::now();
                        f.update_mode(case, i % 2 == 1, quiet)?;
                        times.push(start.elapsed().as_nanos());
                    }
                    times.sort_unstable();
                    println!("{visits},{cardinality:?},{quiet},{first},{}", times[50]);
                }
            }
        }
        return Ok(());
    }
    for c in [
        busy,
        Case {
            name: "no_crossing",
            move_by: 1,
            ..busy
        },
        Case {
            name: "extra_tail",
            extra_anchors: 1000,
            ..busy
        },
        Case {
            name: "busy_long",
            move_by: 3414,
            ..busy
        },
        Case {
            name: "busy_batch16",
            batch: 16,
            ..busy
        },
        Case {
            name: "traveller",
            dir: Direction::Out,
            stay: 10,
            ..busy
        },
        Case {
            name: "traveller_cardinality_one",
            dir: Direction::Out,
            stay: 10,
            cardinality: Cardinality::One,
            ..busy
        },
        Case {
            name: "dense",
            stay: 5122,
            ..busy
        },
        Case {
            name: "repeated",
            repeated: true,
            dir: Direction::Out,
            stay: 8,
            ..busy
        },
    ] {
        run(c)?;
    }
    Ok(())
}

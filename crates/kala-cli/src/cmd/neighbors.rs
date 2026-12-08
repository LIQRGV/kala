//! `kala neighbors <world> <entity> <attr> [--in|--out|--both] [@T]`.

use std::fmt::Write as _;

use kala_core::{Direction, EntityId};
use serde::Serialize;

use super::read::{Ctx, entity_err, tick_arg};
use crate::cli::NeighborsArgs;
use crate::error::CliError;
use crate::escape;
use crate::out::{JEntity, Text, entity_text, render};

#[derive(Serialize)]
struct Neighbor {
    entity: JEntity,
    edge: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Matches {
    Active {
        neighbors: Vec<Neighbor>,
    },
    Complement {
        node_type: String,
        non_neighbors: Vec<JEntity>,
    },
}

#[derive(Serialize)]
struct Neighbors {
    command: &'static str,
    canon: u64,
    tick: i64,
    entity: JEntity,
    attr: String,
    direction: &'static str,
    #[serde(flatten)]
    matches: Matches,
}

impl Text for Neighbors {
    fn text(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(
            s,
            "{} {} ({}) at tick {}, canon tx#{}",
            entity_text(&self.entity),
            escape::value(&self.attr),
            self.direction,
            self.tick,
            self.canon
        );
        match &self.matches {
            Matches::Active { neighbors } => {
                if neighbors.is_empty() {
                    s.push_str("  (none)\n");
                }
                for n in neighbors {
                    let _ = writeln!(s, "  {}  ({})", entity_text(&n.entity), n.edge);
                }
            }
            Matches::Complement {
                node_type,
                non_neighbors,
            } => {
                let _ = writeln!(s, "  Non-neighbors of type {}", escape::value(node_type));
                if non_neighbors.is_empty() {
                    s.push_str("  (none)\n");
                }
                for n in non_neighbors {
                    let _ = writeln!(s, "  {}", entity_text(n));
                }
            }
        }
        s
    }
}

pub fn run(args: &NeighborsArgs) -> Result<String, CliError> {
    let (world, entity, attr) = (&args.world, args.entity.as_str(), args.attr.as_str());
    let read = &args.read;
    let given = tick_arg(args.tick.as_deref(), read.at)?;
    // The direction flags, already checked by clap to be at most one
    // (`--out` is the default, so its flag changes nothing).
    let (dir, dir_name) = match (args.incoming, args.both) {
        (true, _) => (Direction::In, "in"),
        (_, true) => (Direction::Both, "both"),
        _ => (Direction::Out, "out"),
    };
    let ctx = Ctx::open(world, read.canon)?;
    let id = ctx.entity(entity)?;
    let tick = ctx.tick(given);
    let l = ctx.labeler(tick);
    let matches = if let Some(node_type) = &args.non_neighbors {
        let ids = ctx
            .view()
            .non_neighbors(id, attr, dir, tick, node_type)
            .map_err(entity_err(entity))?;
        Matches::Complement {
            node_type: node_type.clone(),
            non_neighbors: ids.into_iter().map(|id| l.entity(id)).collect(),
        }
    } else {
        let found = ctx
            .view()
            .neighbors(id, attr, dir, tick)
            .map_err(entity_err(entity))?;
        Matches::Active {
            neighbors: found
                .into_iter()
                .map(|(n, e)| Neighbor {
                    entity: l.entity(n),
                    edge: ctx.world.format_id(EntityId::from(e)),
                })
                .collect(),
        }
    };
    let out = Neighbors {
        command: "neighbors",
        canon: ctx.canon.0,
        tick: tick.0,
        entity: l.entity(id),
        attr: attr.to_string(),
        direction: dir_name,
        matches,
    };
    Ok(render(&out, read.json))
}

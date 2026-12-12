//! Cumulative changes to the immutable tables of a verified full generation.
use super::{Anchor, DeltaSkip, Header, read_entries, verified_payload_from, write_entries};
use crate::id::{AttrId, EntityId};
use crate::key::{self, ValueRef};
use crate::log::{self, EntryBody, EntryId};
use crate::store::OrderedMap;
use crate::tick::{Precision, Tick};
use crate::world::catalog::Catalog;
use crate::world::index::Indexes;
use crate::world::journal::{Chain, StoredEntry};
use crate::world::{Mark, Op, TxId, World};
use borsh::{BorshDeserialize, BorshSerialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Write};
use std::sync::Arc;

pub(super) const MAGIC: [u8; 8] = *b"KALADL01";

type Changes<V> = BTreeMap<Vec<u8>, Option<V>>;

fn overlay<V>(map: &OrderedMap<V>) -> Option<(usize, &Changes<V>)> {
    match map {
        OrderedMap::Layered { len, changes, .. } => Some((*len, changes.as_ref())),
        _ => None,
    }
}

// One field list keeps the encoder, copier and decoder in wire order.
macro_rules! tables {
    ($($name:ident : $ty:ty),+ $(,)?) => {
        #[derive(BorshSerialize, BorshDeserialize)]
        struct Tables { $( $name: (usize, Changes<$ty>), )+ }
        impl Tables {
            /// The encoded size of the changed keys alone, or `None` for a
            /// handle whose tables are not overlays of a checkpoint. Walks
            /// the overlays without allocating.
            fn key_bytes(i: &Indexes) -> Option<u64> {
                let mut total = 0u64;
                $(total += overlay(&i.$name)?.1.keys().map(|k| k.len() as u64 + 5).sum::<u64>();)+
                Some(total)
            }
            fn copy(i: &Indexes) -> Option<Self> {
                Some(Self { $($name: overlay(&i.$name).map(|(len, c)| (len, c.clone()))?,)+ })
            }
            fn apply(self, i: &mut Indexes) {
                $(let OrderedMap::Layered {changes, len, ..} = &mut i.$name else {
                    unreachable!("verified base has immutable index tables")
                };
                (*len, *changes) = (self.$name.0, Arc::new(self.$name.1));)+
            }
        }
    };
}
tables!(
    e_index: Mark, r_index: Mark, e_latest: Op, r_latest: Op,
    active_refs: (), e_precision: Precision, e_latest_precision: Precision,
    v_index: Mark, v_latest: Op, vfold_index: Mark, vfold_latest: Op,
);

#[derive(Default, BorshSerialize, BorshDeserialize)]
struct Auxiliary {
    ticks: BTreeMap<Tick, Option<u64>>,
    // Preserve the planner's existing value ordinals even if rows arrive
    // in a different order from the writes that first assigned the ordinals.
    pairs: BTreeSet<(AttrId, EntityId, Vec<u8>, usize)>,
    strings: BTreeMap<ValueRef, Vec<u8>>,
    chains: BTreeMap<EntryId, Chain>,
}

impl Auxiliary {
    fn collect(
        world: &World,
        e_index: &Changes<Mark>,
        entries: &[StoredEntry],
    ) -> io::Result<Self> {
        let mut out = Self::default();
        let i = &world.indexes;
        for (key, mark) in e_index {
            let (entity, attr, part, tick, _) = key::decode_e_key(key).map_err(io::Error::other)?;
            out.ticks.insert(tick, i.tick_counts.get(tick));
            if let Some(reference) = ValueRef::from_key_bytes(part) {
                let value = i
                    .values
                    .resolve(reference)
                    .ok_or(io::ErrorKind::InvalidData)?;
                out.strings.insert(reference, value.to_vec());
            }
            if mark.is_some_and(|m| m != Mark::Deleted) {
                let ordinal = i
                    .attr_counts
                    .get(&attr)
                    .and_then(|c| c.values.get(part))
                    .ok_or(io::ErrorKind::InvalidData)?;
                out.pairs.insert((attr, entity, part.to_vec(), *ordinal));
            }
        }
        for (id, _) in entries.iter().filter_map(|e| e.body.revision()) {
            let chain = world
                .journal
                .chains
                .get(&id)
                .ok_or(io::ErrorKind::InvalidData)?;
            out.chains.insert(id, *chain);
        }
        Ok(out)
    }

    fn apply(self, world: &mut World) {
        let i = &mut world.indexes;
        for (tick, count) in self.ticks {
            i.tick_counts.set(tick, count);
        }
        for (attr, entity, bytes, ordinal) in self.pairs {
            let counts = i.attr_counts.entry(attr).or_default();
            counts.entities.insert(entity);
            counts.values.insert(bytes.into_boxed_slice(), ordinal);
            counts.pairs.insert((entity, ordinal));
        }
        for (r, bytes) in self.strings {
            i.values.insert(&bytes, r);
        }
        world.journal.chains.extend(self.chains);
    }
}

#[derive(BorshSerialize, BorshDeserialize)]
struct Delta {
    base: [u8; 32],
    catalog: Option<Catalog>,
    tables: Tables,
    auxiliary: Auxiliary,
    history: Vec<(TxId, Tick)>,
}

/// Everything a cumulative delta stores, copied out of a handle: the rows
/// changed since `base` and the entries after it. Its size follows the tail,
/// never the world, so it can outlive the borrow of a live writer.
pub(super) struct Image {
    delta: Delta,
    preceding: u64,
    entries: Vec<StoredEntry>,
}

impl Image {
    /// Copy what changed after `base`. `Err(NoBase)` if the handle's tables
    /// are not overlays of a checkpoint; `Err(TooLarge)` without copying
    /// anything if the changed keys alone would exceed `limit` bytes.
    pub(super) fn collect(
        world: &World,
        base: &Anchor,
        limit: u64,
    ) -> io::Result<Result<Self, DeltaSkip>> {
        let kept = world.journal.entries();
        let Some(covered) = usize::try_from(base.entry_count)
            .ok()
            .filter(|n| *n <= kept.len())
        else {
            return Ok(Err(DeltaSkip::Diverged));
        };
        match Tables::key_bytes(&world.indexes) {
            None => return Ok(Err(DeltaSkip::NoBase)),
            Some(bytes) if bytes > limit => return Ok(Err(DeltaSkip::TooLarge)),
            Some(_) => {}
        }
        let Some(tables) = Tables::copy(&world.indexes) else {
            return Ok(Err(DeltaSkip::NoBase));
        };
        let entries: Vec<StoredEntry> = kept.iter_from(covered).cloned().collect();
        let catalog_changed = entries.iter().any(|e| {
            matches!(
                e.body,
                EntryBody::Schema(_)
                    | EntryBody::DefineNodeType { .. }
                    | EntryBody::DefineAttr { .. }
                    | EntryBody::DefineEntity { .. }
                    | EntryBody::DefineEdge { .. }
            )
        });
        let auxiliary = Auxiliary::collect(world, &tables.e_index.1, &entries)?;
        let history = &world.indexes.tick_history;
        Ok(Ok(Self {
            delta: Delta {
                base: base.payload_digest,
                catalog: catalog_changed.then(|| world.catalog.clone()),
                tables,
                auxiliary,
                history: history
                    .iter_from(history.partition_point(|(tx, _)| *tx <= base.tx))
                    .copied()
                    .collect(),
            },
            preceding: base.entry_count,
            entries,
        }))
    }

    pub(super) fn entries(&self) -> &[StoredEntry] {
        &self.entries
    }

    /// The one encoder of a delta payload, for every publisher.
    pub(super) fn write(&self, out: &mut impl Write) -> io::Result<()> {
        self.delta.serialize(out)?;
        write_entries(out, self.preceding, self.entries.len(), self.entries.iter())
    }
}

pub(super) fn load(
    h: &Header,
    f: File,
    log: &File,
    base: &Header,
    world: &mut World,
) -> Option<log::ChainTip> {
    if h.tx <= base.tx || h.end <= base.end || h.entry_count <= base.entry_count {
        return None;
    }
    let mut source = verified_payload_from(f, h, log, base.end).ok()?;
    let d = Delta::deserialize_reader(&mut source).ok()?;
    if d.base != base.payload_digest {
        return None;
    }
    let entries = read_entries(&mut source, base.entry_count, h.entry_count).ok()?;
    if !h.matches_last_entry(entries.last()) {
        return None;
    }
    if let Some(catalog) = d.catalog {
        world.catalog = catalog;
    }
    d.tables.apply(&mut world.indexes);
    d.auxiliary.apply(world);
    world.indexes.tick_history.extend(d.history);
    world.journal.entries.extend(entries);
    world.journal.set_latest_tx(h.tx);
    Some(log::ChainTip {
        tx: h.tx,
        end: h.end,
        offset: h.offset,
        checksum: h.chain,
    })
}

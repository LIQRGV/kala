//! Cumulative changes to the immutable tables of a verified full generation.
use super::*;
use std::collections::BTreeSet;

pub(super) const MAGIC: [u8; 8] = *b"KALADL01";

type Changes<V> = BTreeMap<Vec<u8>, Option<V>>;

fn overlay<V>(map: &OrderedMap<V>) -> io::Result<(usize, &Changes<V>)> {
    match map {
        OrderedMap::Layered { len, changes, .. } => Ok((*len, changes)),
        _ => Err(io::Error::other("worker must open the immutable base")),
    }
}

// One field list keeps the borrowed writer and owning decoder in wire order.
macro_rules! tables {
    ($($name:ident : $ty:ty),+ $(,)?) => {
        #[derive(BorshDeserialize)]
        struct Tables { $( $name: (usize, Changes<$ty>), )+ }
        impl Tables {
            fn write(i: &Indexes, w: &mut impl Write) -> io::Result<()> {
                $(overlay(&i.$name)?.serialize(w)?;)+
                Ok(())
            }
            fn apply(self, i: &mut Indexes) {
                $(let OrderedMap::Layered {changes, len, ..} = &mut i.$name else {
                    unreachable!("verified base has immutable index tables")
                };
                (*len, *changes) = self.$name;)+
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
struct Auxiliary<B: Ord> {
    ticks: BTreeMap<Tick, Option<u64>>,
    // Preserve the planner's existing value ordinals even if rows arrive
    // in a different order from the writes that first assigned the ordinals.
    pairs: BTreeSet<(AttrId, EntityId, B, usize)>,
    strings: BTreeMap<ValueRef, B>,
    chains: BTreeMap<EntryId, Chain>,
}

impl<'a> Auxiliary<&'a [u8]> {
    fn collect(world: &'a World, entries: &[EntryInfo]) -> io::Result<Self> {
        let mut out = Self::default();
        let i = &world.indexes;
        for (key, mark) in overlay(&i.e_index)?.1 {
            let (entity, attr, part, tick, _) = key::decode_e_key(key).map_err(io::Error::other)?;
            out.ticks.insert(tick, i.tick_counts.get(&tick).copied());
            if let Some(reference) = ValueRef::from_key_bytes(part) {
                let value = i
                    .values
                    .resolve(reference)
                    .ok_or(io::ErrorKind::InvalidData)?;
                out.strings.insert(reference, value);
            }
            if mark.is_some_and(|m| m != Mark::Deleted) {
                let ordinal = i
                    .attr_counts
                    .get(&attr)
                    .and_then(|c| c.values.get(part))
                    .ok_or(io::ErrorKind::InvalidData)?;
                out.pairs.insert((attr, entity, part, *ordinal));
            }
        }
        for (id, _) in entries.iter().filter_map(EntryInfo::revision) {
            let chain = world
                .journal
                .chains
                .get(&id)
                .ok_or(io::ErrorKind::InvalidData)?;
            out.chains.insert(id, *chain);
        }
        Ok(out)
    }
}

impl Auxiliary<Vec<u8>> {
    fn apply(self, world: &mut World) {
        let i = &mut world.indexes;
        for (tick, count) in self.ticks {
            match count {
                Some(n) => {
                    i.tick_counts.insert(tick, n);
                }
                None => {
                    i.tick_counts.remove(&tick);
                }
            }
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

pub(super) fn write(world: &World, base: &Anchor, out: &mut impl Write) -> io::Result<()> {
    let entries = world
        .journal
        .entries()
        .get(base.entry_count as usize..)
        .ok_or_else(|| io::Error::other("base beyond worker tip"))?;
    base.payload_digest.serialize(out)?;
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
    catalog_changed.then_some(&world.catalog).serialize(out)?;
    Tables::write(&world.indexes, out)?;
    Auxiliary::collect(world, entries)?.serialize(out)?;
    let history = &world.indexes.tick_history;
    history[history.partition_point(|(tx, _)| *tx <= base.tx)..].serialize(out)?;
    entries.serialize(out)
}

#[derive(BorshDeserialize)]
struct Delta {
    base: [u8; 32],
    catalog: Option<Catalog>,
    tables: Tables,
    auxiliary: Auxiliary<Vec<u8>>,
    history: Vec<(TxId, Tick)>,
    entries: Vec<EntryInfo>,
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
    let d: Delta = borsh::from_reader(&mut source).ok()?;
    if d.base != base.payload_digest
        || d.entries.len() as u64 != h.entry_count - base.entry_count
        || !d.entries.last().is_some_and(|e| {
            e.id.0 == h.entry_count
                && e.tx == h.tx
                && matches!(e.body,EntryBody::Commit{tx,checksum} if tx==h.tx && checksum==h.chain)
        })
    {
        return None;
    }
    if let Some(catalog) = d.catalog {
        world.catalog = catalog;
    }
    d.tables.apply(&mut world.indexes);
    d.auxiliary.apply(world);
    world.indexes.tick_history.extend(d.history);
    world.journal.entries.extend(d.entries);
    world.journal.set_latest_tx(h.tx);
    Some(log::ChainTip {
        tx: h.tx,
        end: h.end,
        offset: h.offset,
        checksum: h.chain,
    })
}

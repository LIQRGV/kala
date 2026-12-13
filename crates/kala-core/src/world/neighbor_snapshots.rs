//! Optional per-handle snapshots of one adjacency list at selected story ticks.
use super::index::{LatestIndex, holds, holds_latest, under};
use super::meter::{MeteredView, Work};
use super::view::View;
use super::{Direction, Op, TxId, World};
use crate::error::Error;
use crate::id::{AttrId, EntityId};
use crate::key;
use crate::tick::Tick;
use crate::value::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

/// Event keys a timeline may add after it is built. Corrections to new dates
/// add one key each and none is ever removed, so past this allowance the
/// preparation is dropped and reads use the ordinary indexes until the
/// caller prepares again.
const EVENT_ALLOWANCE: usize = 4096;

/// One outcome of the prepared read or patch path. Tests count these to
/// prove a workload reaches each of them.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotPath {
    /// A read of another entity or attribute used the ordinary indexes.
    ForeignEndpoint,
    /// A read of a side that was not prepared used the ordinary indexes.
    UnpreparedSide,
    /// A read outside the prepared tick range used the ordinary indexes.
    TickOutOfRange,
    /// A read at a canon older than the retained undo used the ordinary indexes.
    CanonTooOld,
    /// A read at a snapshot's own tick and canon returned its members.
    ExactAnchor,
    /// A read one change behind a snapshot replayed its undo list.
    UndoReplay,
    /// A read between snapshots walked the events from the nearest one.
    EventWalk,
    /// A commit changed a snapshot's members.
    AnchorPatched,
    /// A commit stopped patching at the first snapshot that already agreed.
    PatchStoppedEarly,
    /// A commit outgrew the event allowance and dropped the preparation.
    EventsOverflowed,
}

#[cfg(any(test, feature = "test-hooks"))]
impl SnapshotPath {
    /// Every path, in counter order.
    pub const ALL: [Self; 10] = [
        Self::ForeignEndpoint,
        Self::UnpreparedSide,
        Self::TickOutOfRange,
        Self::CanonTooOld,
        Self::ExactAnchor,
        Self::UndoReplay,
        Self::EventWalk,
        Self::AnchorPatched,
        Self::PatchStoppedEarly,
        Self::EventsOverflowed,
    ];

    /// How often this process has taken the path.
    pub fn count(self) -> u64 {
        COUNTS[self as usize].load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(any(test, feature = "test-hooks"))]
static COUNTS: [std::sync::atomic::AtomicU64; 10] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 10];

/// Counts `path` for tests; nothing in an ordinary build.
#[inline]
fn note(path: SnapshotPath) {
    #[cfg(any(test, feature = "test-hooks"))]
    COUNTS[path as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = path;
}

#[derive(Debug)]
pub(super) struct Prepared {
    entity: EntityId,
    attr: AttrId,
    out: Option<Timeline>,
    incoming: Option<Timeline>,
}

#[derive(Debug)]
struct Snapshot {
    tick: Tick,
    members: BTreeSet<EntityId>,
    since: TxId,
    previous_since: TxId,
    // One undo per changed partner for the most recent commit that altered
    // this snapshot. Older reads can always fall back to the journal indexes.
    undo: Vec<EntityId>,
}

impl Snapshot {
    fn patch(&mut self, partner: EntityId, present: bool, tx: TxId) -> bool {
        let changed = if present {
            self.members.insert(partner)
        } else {
            self.members.remove(&partner)
        };
        if changed {
            if self.since != tx {
                self.previous_since = self.since;
                self.since = tx;
                self.undo.clear();
            }
            self.undo.push(partner);
        }
        changed
    }
}

#[derive(Debug)]
struct Timeline {
    anchors: Vec<Snapshot>,
    // Includes old event positions so an older canon can still use the anchor.
    // Pair seeks at the requested tick/canon resolve moves and redundant ops.
    events: BTreeSet<(Tick, EntityId)>,
    /// The most event keys this timeline may hold (see [`EVENT_ALLOWANCE`]).
    event_limit: usize,
    touched: BTreeMap<EntityId, (Tick, Tick)>,
}

fn pair_prefix(subject: EntityId, attr: AttrId, side: Direction, partner: EntityId) -> Vec<u8> {
    let (target, source) = if side == Direction::In {
        (subject, partner)
    } else {
        (partner, subject)
    };
    let mut prefix = key::r_attr_prefix(target, attr);
    prefix.extend_from_slice(&source.to_bytes());
    prefix
}

impl Timeline {
    fn build(ticks: &[Tick], canon: TxId, mut facts: Vec<(Tick, EntityId, Op)>) -> Self {
        facts.sort_unstable_by_key(|&(t, p, _)| (t, p));
        let mut rows = facts.into_iter().peekable();
        let mut members = BTreeSet::new();
        let mut events = BTreeSet::new();
        let mut anchors = Vec::with_capacity(ticks.len());
        for &tick in ticks {
            while let Some((t, p, op)) = rows.next_if(|&(t, _, _)| t <= tick) {
                if t > ticks[0] {
                    events.insert((t, p));
                }
                match op {
                    Op::Assert => members.insert(p),
                    Op::Retract => members.remove(&p),
                };
            }
            anchors.push(Snapshot {
                tick,
                members: members.clone(),
                since: canon,
                previous_since: canon,
                undo: Vec::new(),
            });
        }
        Self {
            anchors,
            event_limit: events.len() + EVENT_ALLOWANCE,
            events,
            touched: BTreeMap::new(),
        }
    }

    /// Whether corrections have added more event keys than the allowance.
    fn overflowed(&self) -> bool {
        self.events.len() > self.event_limit
    }

    fn touch(&mut self, partner: EntityId, t: Tick) {
        let last = self.anchors.last().expect("nonempty snapshots").tick;
        if t > last {
            return;
        }
        if t > self.anchors[0].tick {
            self.events.insert((t, partner));
        }
        let span = self.touched.entry(partner).or_insert((t, t));
        span.0 = span.0.min(t);
        span.1 = span.1.max(t);
    }

    fn publish(
        &mut self,
        index: &LatestIndex,
        subject: EntityId,
        attr: AttrId,
        side: Direction,
        tx: TxId,
    ) {
        for (partner, (first, last)) in std::mem::take(&mut self.touched) {
            let mut prefix = pair_prefix(subject, attr, side, partner);
            self.patch_partner(partner, first, last, tx, |tick| {
                holds_latest(index, &mut prefix, tick, Work::NONE)
            });
        }
    }

    fn patch_partner(
        &mut self,
        partner: EntityId,
        first: Tick,
        last: Tick,
        tx: TxId,
        mut holds: impl FnMut(Tick) -> bool,
    ) {
        let from = self.anchors.partition_point(|s| s.tick < first);
        for anchor in &mut self.anchors[from..] {
            let changed = anchor.patch(partner, holds(anchor.tick), tx);
            if changed {
                note(SnapshotPath::AnchorPatched);
            }
            // Past the last edit, both histories see the same subsequent
            // operations. Once membership agrees it cannot diverge again.
            if anchor.tick >= last && !changed {
                note(SnapshotPath::PatchStoppedEarly);
                break;
            }
        }
    }

    fn nearest(&self, t: Tick, work: Work<'_>) -> Option<&Snapshot> {
        if t < self.anchors.first()?.tick || t > self.anchors.last()?.tick {
            return None;
        }
        let right = self.anchors.partition_point(|s| {
            work.add(1);
            s.tick < t
        });
        let later = &self.anchors[right];
        let earlier = right.checked_sub(1).map(|i| &self.anchors[i]);
        Some(
            earlier
                .filter(|s| s.tick.0.abs_diff(t.0) < later.tick.0.abs_diff(t.0))
                .unwrap_or(later),
        )
    }

    fn read(
        &self,
        view: &View<'_>,
        anchor: &Snapshot,
        t: Tick,
        mut holds: impl FnMut(EntityId) -> bool,
        mut f: impl FnMut(EntityId),
    ) {
        let work = view.work;
        if t == anchor.tick && view.canon >= anchor.since {
            note(SnapshotPath::ExactAnchor);
            for &p in &anchor.members {
                if !work.add(1) {
                    return;
                }
                f(p);
            }
            return;
        }
        let mut members = BTreeSet::new();
        for &p in &anchor.members {
            if !work.add(1) {
                return;
            }
            members.insert(p);
        }
        if t != anchor.tick {
            note(SnapshotPath::EventWalk);
        }
        if view.canon < anchor.since {
            note(SnapshotPath::UndoReplay);
            for &p in &anchor.undo {
                if !work.add(1) {
                    return;
                }
                if !members.remove(&p) {
                    members.insert(p);
                }
            }
        }
        let high_id = EntityId::from_bytes([u8::MAX; 8]);
        let lower = Bound::Excluded((t.min(anchor.tick), high_id));
        let upper = Bound::Included((t.max(anchor.tick), high_id));
        let mut checked = BTreeSet::new();
        for &(_, p) in self.events.range((lower, upper)) {
            if !work.add(1) {
                return;
            }
            if checked.insert(p) {
                if holds(p) {
                    members.insert(p);
                } else {
                    members.remove(&p);
                }
            }
        }
        for p in members {
            if !work.add(1) {
                return;
            }
            f(p);
        }
    }
}

impl Prepared {
    pub(super) fn touch(&mut self, source: EntityId, attr: AttrId, target: EntityId, t: Tick) {
        if self.attr != attr {
            return;
        }
        if source == self.entity
            && let Some(side) = &mut self.out
        {
            side.touch(target, t);
        }
        if target == self.entity
            && let Some(side) = &mut self.incoming
        {
            side.touch(source, t);
        }
    }

    /// Patches the snapshots a commit touched. Returns whether the
    /// preparation is still within its event allowance; the caller drops one
    /// that is not.
    #[must_use]
    pub(super) fn publish(&mut self, index: &LatestIndex, tx: TxId) -> bool {
        let mut kept = true;
        if let Some(side) = &mut self.out {
            side.publish(index, self.entity, self.attr, Direction::Out, tx);
            kept &= !side.overflowed();
        }
        if let Some(side) = &mut self.incoming {
            side.publish(index, self.entity, self.attr, Direction::In, tx);
            kept &= !side.overflowed();
        }
        if !kept {
            note(SnapshotPath::EventsOverflowed);
        }
        kept
    }
}

impl World {
    /// Prepare historical adjacency reads on this handle for one entity and
    /// attribute. Supply the story ticks to freeze; an empty slice clears the
    /// preparation. Later commits update affected snapshots. Reads outside
    /// the supplied tick range or retained canons use the native indexes.
    pub fn prepare_neighbor_snapshots(
        &mut self,
        entity: EntityId,
        attr: &str,
        dir: Direction,
        ticks: &[Tick],
    ) -> Result<(), Error> {
        if ticks.is_empty() {
            self.clear_neighbor_snapshots();
            return Ok(());
        }
        let view = self.at_canon(self.latest_tx());
        let (attr, dir) = view.neighbor_direction(entity, attr, dir)?;
        let mut ticks = ticks.to_vec();
        ticks.sort_unstable();
        ticks.dedup();
        let out = dir.reads_out().then(|| {
            let prefix = key::e_attr_prefix(entity, attr);
            let facts = view
                .e_current(&prefix)
                .into_iter()
                .filter_map(|(t, value, op, _)| match Value::decode(value).ok()? {
                    Value::Ref(p) => Some((t, p, op)),
                    _ => None,
                })
                .collect();
            Timeline::build(&ticks, view.canon, facts)
        });
        let incoming = dir.reads_in().then(|| {
            let facts = view
                .r_current(entity, attr)
                .into_iter()
                .map(|(p, t, op, _)| (t, p, op))
                .collect();
            Timeline::build(&ticks, view.canon, facts)
        });
        self.neighbor_snapshots = Some(Box::new(Prepared {
            entity,
            attr,
            out,
            incoming,
        }));
        Ok(())
    }

    /// Release this handle's optional adjacency snapshots.
    pub fn clear_neighbor_snapshots(&mut self) {
        self.neighbor_snapshots = None;
        *self
            .query_scope
            .get_mut()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl View<'_> {
    pub(super) fn prepared_partners(
        &self,
        subject: EntityId,
        attr: AttrId,
        side: Direction,
        t: Tick,
        f: impl FnMut(EntityId),
    ) -> bool {
        let Some(p) = self.prepared else {
            return false;
        };
        if p.entity != subject || p.attr != attr {
            note(SnapshotPath::ForeignEndpoint);
            return false;
        }
        let timeline = if side == Direction::In {
            &p.incoming
        } else {
            &p.out
        };
        let Some(timeline) = timeline else {
            note(SnapshotPath::UnpreparedSide);
            return false;
        };
        let Some(anchor) = timeline.nearest(t, self.work) else {
            note(SnapshotPath::TickOutOfRange);
            return false;
        };
        if self.canon < anchor.previous_since {
            note(SnapshotPath::CanonTooOld);
            return false;
        }
        let indexes = &self.world.indexes;
        timeline.read(
            self,
            anchor,
            t,
            |partner| {
                let mut prefix = pair_prefix(subject, attr, side, partner);
                if self.latest {
                    holds_latest(&indexes.r_latest, &mut prefix, t, self.work)
                } else {
                    holds(&[&indexes.r_index], &mut prefix, t, self.canon, self.work)
                }
            },
            f,
        );
        true
    }
}

/// A disposable adjacency scope pinned to one execution's world and canon.
/// The ordinary neighbor reader handles retirements, direction and edge identity.
pub struct QueryNeighborSnapshots<'w> {
    base: MeteredView<'w>,
    slot: std::sync::MutexGuard<'w, Option<CachedScope>>,
}

#[derive(Debug)]
pub(super) struct CachedScope {
    pub(super) canon: Option<TxId>,
    scope: Prepared,
}

impl QueryNeighborSnapshots<'_> {
    /// Conservative allocation allowance for the capped facts, events and anchors.
    pub const MAX_BYTES: usize = 4 * 1024 * 1024;

    pub fn view(&self) -> MeteredView<'_> {
        MeteredView {
            view: View {
                prepared: self.slot.as_ref().map(|cached| &cached.scope),
                ..self.base.view
            },
        }
    }
}

impl<'w> MeteredView<'w> {
    /// Borrow an already prepared scope for this world and canon. A concurrent
    /// user keeps its scope; other queries continue on the ordinary indexes.
    pub fn cached_neighbor_snapshots(
        &self,
        entity: EntityId,
        name: &str,
        dir: Direction,
    ) -> Option<QueryNeighborSnapshots<'w>> {
        let view = self.view;
        if view.prepared.is_some() || view.world.journal.transaction_context.is_some() {
            return None;
        }
        let slot = view.world.query_scope.try_lock().ok()?;
        let cache = slot.as_ref()?;
        let scope = &cache.scope;
        if cache.canon != Some(view.canon) || scope.entity != entity {
            return None;
        }
        let (attr, dir) = view.neighbor_direction(entity, name, dir).ok()?;
        if attr != scope.attr
            || (dir.reads_in() && scope.incoming.is_none())
            || (dir.reads_out() && scope.out.is_none())
        {
            return None;
        }
        Some(QueryNeighborSnapshots { base: *self, slot })
    }

    /// Prepare one repeatedly enumerated directed endpoint. Limit temporary and
    /// retained allocations even when its complete history would be very large.
    pub fn query_neighbor_snapshots(
        &self,
        entity: EntityId,
        name: &str,
        dir: Direction,
    ) -> Result<Option<QueryNeighborSnapshots<'w>>, Error> {
        const LIMIT: usize = 4096;
        let view = self.view;
        let (attr, dir) = view.neighbor_direction(entity, name, dir)?;
        if dir == Direction::Both || view.prepared.is_some() {
            return Ok(None);
        }
        if view.world.journal.transaction_context.is_some() {
            return Ok(None);
        }
        let Ok(mut slot) = view.world.query_scope.try_lock() else {
            return Ok(None);
        };
        // Drop the previous scope before allocating its replacement.
        *slot = None;
        let ix = &view.world.indexes;
        let outgoing = dir == Direction::Out;
        let (index, prefix) = if outgoing {
            (&ix.e_index, key::e_attr_prefix(entity, attr))
        } else {
            (&ix.r_index, key::r_attr_prefix(entity, attr))
        };
        let count = under(index, &prefix, view.work).take(LIMIT + 1).count();
        view.work.finish(Ok(()))?;
        if !(64..=LIMIT).contains(&count) {
            return Ok(None);
        }
        let mut facts: Vec<_> = if outgoing {
            view.e_current(&prefix)
                .into_iter()
                .filter_map(|(t, v, op, _)| match Value::decode(v).ok()? {
                    Value::Ref(p) => Some((t, p, op)),
                    _ => None,
                })
                .collect()
        } else {
            view.r_current(entity, attr)
                .into_iter()
                .map(|(p, t, op, _)| (t, p, op))
                .collect()
        };
        view.work.finish(Ok(()))?;
        if facts.is_empty() {
            return Ok(None);
        }
        facts.sort_unstable_by_key(|f| f.0);
        let mut members = BTreeSet::new();
        let mut peak_members = 0;
        for &(_, partner, op) in &facts {
            match op {
                Op::Assert => {
                    members.insert(partner);
                }
                Op::Retract => {
                    members.remove(&partner);
                }
            }
            peak_members = peak_members.max(members.len());
        }
        // Denser timelines need fewer anchors to respect the same space cap.
        // Include per-anchor overhead even for empty or single-member sets.
        let anchors = (24_576 / (peak_members + 16)).clamp(2, 512);
        let mut ticks: Vec<_> = (0..anchors)
            .map(|i| facts[i * (facts.len() - 1) / (anchors - 1)].0)
            .collect();
        ticks.dedup();
        let timeline = Timeline::build(&ticks, view.canon, facts);
        let (out, incoming) = if outgoing {
            (Some(timeline), None)
        } else {
            (None, Some(timeline))
        };
        *slot = Some(CachedScope {
            canon: Some(view.canon),
            scope: Prepared {
                entity,
                attr,
                out,
                incoming,
            },
        });
        Ok(Some(QueryNeighborSnapshots { base: *self, slot }))
    }
}

#[cfg(test)]
mod tests {
    use super::Timeline;
    use crate::id::{EntityId, NodeTypeId};
    use crate::schema::{AttrDef, Cardinality, Kind, Schema};
    use crate::tick::Tick;
    use crate::value::{Value, ValueType};
    use crate::world::{Correction, Direction, Op, TxId, World};

    #[test]
    fn corrections_patch_prepared_reads_and_repreparation_discards_old_dates() {
        let schema = Schema::new().node_type("N").attribute(
            AttrDef::new("visits", ValueType::Ref, Kind::State, Cardinality::Many).directed(),
        );
        let mut world = World::in_memory(schema).unwrap();
        let from = world.create_entity("N", None).unwrap();
        let to = world.create_entity("N", None).unwrap();
        let initial = world.latest_tx();
        let fact = world
            .assert(from, "visits", Value::Ref(to), Some(Tick(1)))
            .unwrap()
            .entries[0];
        let ticks = [Tick(0), Tick(16), Tick(33)];
        world
            .prepare_neighbor_snapshots(from, "visits", Direction::Out, &ticks)
            .unwrap();
        let attr = world.catalog.attr_by_name["visits"];
        let mut prepared = 0;
        let mut fallback = 0;
        let mut patches = 0;
        for date in 2..=32 {
            world
                .correct(
                    fact,
                    Correction::Replace {
                        tick: Some(Tick(date)),
                        op: None,
                        value: None,
                        precision: None,
                    },
                )
                .unwrap();
            let tx = world.latest_tx();
            let timeline = world
                .neighbor_snapshots
                .as_ref()
                .unwrap()
                .out
                .as_ref()
                .unwrap();
            patches += usize::from(timeline.anchors[1].since == tx);
            for canon in [tx, initial] {
                let mut members = Vec::new();
                if world.at_canon(canon).prepared_partners(
                    from,
                    attr,
                    Direction::Out,
                    ticks[1],
                    |p| members.push(p),
                ) {
                    prepared += 1;
                    assert_eq!(members.contains(&to), date <= 16);
                } else {
                    fallback += 1;
                    assert_eq!(canon, initial);
                }
            }
        }
        assert_eq!((prepared, fallback, patches), (31, 31, 1));
        let events = |w: &World| {
            w.neighbor_snapshots
                .as_ref()
                .unwrap()
                .out
                .as_ref()
                .unwrap()
                .events
                .len()
        };
        assert_eq!(events(&world), 32);
        world
            .prepare_neighbor_snapshots(from, "visits", Direction::Out, &ticks)
            .unwrap();
        assert_eq!(events(&world), 1);
    }

    #[test]
    fn moving_a_departure_probes_only_the_changed_snapshot_and_the_first_agreement() {
        let guest = EntityId::new(NodeTypeId(0), 1).unwrap();
        // Thousands of later snapshots, all unchanged by this correction.
        let ticks = (0..10_000).map(|i| Tick(i * 5)).collect::<Vec<_>>();
        let mut timeline = Timeline::build(
            &ticks,
            TxId(1),
            vec![
                (Tick(40), guest, Op::Assert),
                (Tick(48), guest, Op::Retract),
            ],
        );
        let mut probed = Vec::new();
        timeline.patch_partner(guest, Tick(43), Tick(48), TxId(2), |t| {
            probed.push(t);
            (40..43).contains(&t.0)
        });
        assert_eq!(probed, [Tick(45), Tick(50)]);
        let changed = timeline
            .anchors
            .iter()
            .filter(|s| s.since == TxId(2))
            .map(|s| s.tick)
            .collect::<Vec<_>>();
        assert_eq!(changed, [Tick(45)]);
    }
}

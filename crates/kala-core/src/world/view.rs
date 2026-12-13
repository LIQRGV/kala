//! [`View`]: every read, at a pinned canon.

mod diagnostics;
mod history;
mod lookup;
mod point;

use super::delete::{self, Retirement};
use super::ids::StagedIds;
use super::meter::{MeteredView, Work, WorkMeter};
use super::neighbor_snapshots;
use super::{TxId, World};
use crate::error::Error;
use crate::id::{AttrId, EdgeId, EntityId};
use crate::schema::AttrDef;
use crate::tick::Tick;

/// A read-only view of a [`World`] pinned to one canon tx, from
/// [`World::at_canon`]: it reads only facts written by transactions `<=`
/// that tx, so it never sees half a transaction or anything committed later.
///
/// Entity existence is pinned too: an entity or edge whose `DEFINE` is in a
/// transaction after the view's canon doesn't exist there, so reading it
/// (as a subject of [`View::as_of`], [`View::as_of_value`],
/// [`View::as_of_detail`], [`View::history`] or [`View::neighbors`]) is
/// [`Error::UnknownEntity`], exactly as for an ID the world never defined.
/// At or after its defining tx it reads normally (with no facts until some
/// are written). Scans ([`View::attr_scan`], [`View::entities_of_type`])
/// simply leave such IDs out.
#[derive(Clone, Copy, Debug)]
pub struct View<'w> {
    pub(super) world: &'w World,
    /// `None` until this world records its first retirement, so lifetime
    /// tests cost nothing in a world that has never deleted a node.
    pub(super) retirement: Option<Retirement<'w>>,
    /// The newest tx visible; never past the world's latest tx.
    pub(super) canon: TxId,
    /// Read the latest-revision indexes (`canon` is the latest tx) instead
    /// of the main ones with the canon skip.
    pub(super) latest: bool,
    pub(super) prepared: Option<&'w neighbor_snapshots::Prepared>,
    /// Where reads count the index keys they examine ([`View::metered`]).
    pub(super) work: Work<'w>,
}

impl<'w> View<'w> {
    /// The world this view reads.
    pub fn world(&self) -> &'w World {
        self.world
    }

    /// This view (same world, canon and indexes), with every read adding
    /// the index keys it examines to `meter` (see [`WorkMeter`]). Successful
    /// answers and key counts are unchanged. The returned [`MeteredView`]
    /// also makes latest-tick and lazy entity reads fallible.
    pub fn metered<'m>(&self, meter: &'m WorkMeter<'m>) -> MeteredView<'m>
    where
        'w: 'm,
    {
        MeteredView {
            view: View {
                work: Work(Some(meter)),
                ..*self
            },
        }
    }

    /// Visible members of a type at this canon's latest tick.
    pub fn entities_of_type(
        &self,
        node_type: &str,
    ) -> Result<impl Iterator<Item = EntityId> + use<'w>, Error> {
        self.entities_of_type_at(node_type, self.latest_tick())
    }

    /// Visible members of a node type at both the selected tick and pinned canon.
    pub fn entities_of_type_at(
        &self,
        node_type: &str,
        tick: Tick,
    ) -> Result<impl Iterator<Item = EntityId> + use<'w>, Error> {
        let view = *self;
        Ok(self
            .defined_entities_of_type(node_type)?
            .filter(move |&id| !view.retired(id, tick)))
    }

    /// Permanent identities defined by this canon, including retired nodes.
    /// The iterator's exact size hint supplies the planner's type population.
    pub fn defined_entities_of_type(
        &self,
        node_type: &str,
    ) -> Result<impl Iterator<Item = EntityId> + use<'w>, Error> {
        let world = self.world;
        let type_id = *world
            .catalog
            .node_type_by_name
            .get(node_type)
            .ok_or_else(|| Error::UnknownNodeType(node_type.to_owned()))?;
        let canon = self.canon;
        if world.catalog.node_origins[usize::from(type_id.0)][0].0 > canon {
            return Err(Error::UnknownNodeType(node_type.into()));
        }
        let defined_in = &world.catalog.node_types[usize::from(type_id.0)].defined_in;
        // Entities are defined in tx order, so those visible at the canon
        // are a prefix of the type's sequences.
        let visible = defined_in.partition_point(|&tx| tx <= canon) as u64;
        Ok((1..=visible).map(move |seq| {
            EntityId::new(type_id, seq).expect("invariant: assigned entity sequences fit an ID")
        }))
    }
}

impl View<'_> {
    /// The canon tx this view reads at.
    pub fn canon(&self) -> TxId {
        self.canon
    }

    /// Whether the entity or edge `id` was defined at this view's canon (its
    /// `DEFINE` is in a transaction `<=` the canon). False for an ID the
    /// world never defined. Constant time (one lookup in the ID tables).
    pub fn is_defined(&self, id: EntityId) -> bool {
        self.id_visible(id)
    }

    /// Whether this identity is defined in this canon and visible at this story tick.
    pub fn is_visible_at(&self, id: EntityId, t: Tick) -> bool {
        self.id_visible(id) && !self.retired(id, t)
    }

    pub(super) fn retired(&self, id: EntityId, t: Tick) -> bool {
        let Some(retirement) = self.retirement else {
            return false;
        };
        if !id.is_edge() {
            return retirement.nodes.contains(&id)
                && self.holds_e(&mut delete::retirement_prefix(id, retirement.attr), t);
        }
        self.world
            .catalog
            .find_node_endpoint(id, None, self.work, |node| {
                // Only a node with a retirement entry in some canon can be
                // retired in this one: the rest skip the index seek.
                (retirement.nodes.contains(&node)
                    && self.holds_e(&mut delete::retirement_prefix(node, retirement.attr), t))
                .then_some(())
            })
            .is_some()
    }

    /// [`View::is_defined`].
    fn id_visible(&self, id: EntityId) -> bool {
        if let Some(edge) = id.as_edge() {
            return self.edge_visible(edge);
        }
        if id.is_edge() {
            return false;
        }
        id.seq()
            .checked_sub(1)
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|i| {
                self.world
                    .catalog
                    .node_types
                    .get(usize::from(id.node_type().0))?
                    .defined_in
                    .get(i)
            })
            .is_some_and(|&tx| tx <= self.canon)
    }

    /// [`Catalog::resolve`](super::catalog::Catalog::resolve) for a read at this canon: a known attribute, and
    /// `entity` defined at the canon (else [`Error::UnknownEntity`]).
    pub(super) fn resolve(
        &self,
        entity: EntityId,
        attr: &str,
    ) -> Result<(AttrId, &AttrDef), Error> {
        let resolved = self
            .world
            .catalog
            .resolve(&StagedIds::default(), entity, attr)?;
        if !self.id_visible(entity) {
            return Err(Error::UnknownEntity(entity));
        }
        Ok((resolved.0, self.require_definition(resolved.0)?))
    }

    /// Whether the edge with ID `id` was defined at this view's canon (its
    /// `DEFINE` is in a transaction `<=` the canon).
    fn edge_visible(&self, id: EdgeId) -> bool {
        id.seq()
            .checked_sub(1)
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|i| self.world.catalog.edges_defined_in.get(i))
            .is_some_and(|&tx| tx <= self.canon)
    }

    /// The triple `(source, attribute name, target)` of edge `id`, as
    /// [`World::edge`], but `None` if the edge's `DEFINE` is in a
    /// transaction after this view's canon.
    pub fn edge(&self, id: EdgeId) -> Option<(EntityId, String, EntityId)> {
        self.edge_visible(id).then(|| self.world.edge(id))?
    }

    /// The edge interned for `(source, attr, target)`, as [`World::edge_id`]
    /// (a bidirectional pair in either order), but `None` if the edge's
    /// `DEFINE` is in a transaction after this view's canon.
    pub fn edge_id(&self, source: EntityId, attr: &str, target: EntityId) -> Option<EdgeId> {
        self.world
            .edge_id(source, attr, target)
            .filter(|&id| self.edge_visible(id))
    }

    /// The latest tick at this canon: the highest tick of any fact (assert
    /// or retract) visible here, or `Tick(0)` if there is none. A fact that
    /// a correction visible here deleted (or moved away) doesn't count; one
    /// deleted only by a later correction does. At the latest canon this is
    /// [`World::latest_tick`].
    ///
    /// Cost: at the latest canon, one lookup in the world's per-tick counts.
    /// At an older canon, binary-search the commits that changed the maximum.
    pub fn latest_tick(&self) -> Tick {
        if self.latest {
            return self.world.latest_tick();
        }
        let history = &self.world.indexes.tick_history;
        let (mut from, mut to) = (0, history.len());
        let mut best = Tick(0);
        while from < to && self.work.add(1) {
            let mid = from + (to - from) / 2;
            let (tx, tick) = history[mid];
            if tx <= self.canon {
                best = tick;
                if tx == self.canon {
                    break;
                }
                from = mid + 1;
            } else {
                to = mid;
            }
        }
        best
    }
}

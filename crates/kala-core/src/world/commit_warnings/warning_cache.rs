//! Interval candidates for successive edits to one directed cardinality-one side.
use super::*;
use std::collections::BTreeSet;

#[derive(Debug)]
pub(in crate::world) struct WarningCache {
    entity: EntityId,
    attr: AttrId,
    canon: TxId,
    intervals: BTreeMap<EntityId, Vec<Interval>>,
    finite: BTreeMap<(Tick, EntityId), Tick>,
    longest: u64,
    open: BTreeSet<(Tick, EntityId)>,
}

impl WarningCache {
    fn replace(&mut self, partner: EntityId, intervals: Vec<Interval>) {
        if let Some(previous) = self.intervals.remove(&partner) {
            for i in previous {
                self.finite.remove(&(i.from, partner));
                self.open.remove(&(i.from, partner));
            }
        }
        for i in &intervals {
            if let Some(end) = i.until {
                self.longest = self.longest.max(end.0.abs_diff(i.from.0));
                self.finite.insert((i.from, partner), end);
            } else {
                self.open.insert((i.from, partner));
            }
        }
        if !intervals.is_empty() {
            self.intervals.insert(partner, intervals);
        }
    }

    fn candidates(&self, spans: &[Interval], ids: &mut BTreeSet<EntityId>) {
        let low_id = EntityId::from_bytes([0; 8]);
        for span in spans {
            // A finite interval crossing this span starts at most longest ticks before it.
            let lower = Tick(span.from.0.saturating_sub_unsigned(self.longest));
            let upper = span
                .until
                .map_or(Bound::Unbounded, |end| Bound::Excluded((end, low_id)));
            for (&(_, id), &end) in self.finite.range((Bound::Included((lower, low_id)), upper)) {
                if end > span.from {
                    ids.insert(id);
                }
            }
            ids.extend(
                self.open
                    .range((Bound::Unbounded, upper))
                    .map(|&(_, id)| id),
            );
        }
    }

    pub(super) fn start(world: &mut World, scope: &WarningScope) -> Option<(Box<Self>, EntityId)> {
        let WarningScope::Sides(sides) = scope else {
            return None;
        };
        let view = world.at_canon(world.latest_tx());
        let mut checked = sides
            .iter()
            .filter(|side| view.is_checked(side.side.1, side.side.2));
        let side = checked.next()?;
        let (entity, attr, direction) = side.side;
        if checked.next().is_some()
            || direction != Side::Forward
            || world.catalog.is_bidirectional(attr)
            || view.definition(attr)?.value_type != ValueType::Ref
        {
            return None;
        }
        let [bytes] = side.values.as_slice() else {
            return None;
        };
        let Value::Ref(partner) = Value::decode(bytes).ok()? else {
            return None;
        };
        let canon = world.latest_tx();
        if world
            .warning_cache
            .as_ref()
            .is_some_and(|c| (c.entity, c.attr, c.canon) == (entity, attr, canon))
        {
            return Some((world.warning_cache.take()?, partner));
        }
        let mut cache = Box::new(Self {
            entity,
            attr,
            canon,
            intervals: Default::default(),
            finite: Default::default(),
            longest: 0,
            open: Default::default(),
        });
        for (value, intervals) in view.warning_intervals(entity, attr, direction) {
            if let Value::Ref(id) = value {
                cache.replace(id, intervals);
            }
        }
        Some((cache, partner))
    }

    pub(super) fn finish(&mut self, world: &World, partner: EntityId) -> Warnings {
        let value = Value::Ref(partner);
        let bytes = value.encode().expect("valid ref");
        let prefix = key::e_value_prefix(self.entity, self.attr, &bytes);
        self.canon = world.latest_tx();
        let view = world.at_canon(self.canon);
        let changes: Vec<_> = view
            .e_current(&prefix)
            .into_iter()
            .rev()
            .map(|(tick, _, op, precision)| Change {
                tick,
                op,
                precision,
                value: value.clone(),
            })
            .collect();
        let next = value_intervals(&changes)
            .pop()
            .map(|(_, i)| i)
            .unwrap_or_default();
        let mut ids = BTreeSet::from([partner]);
        if let Some(old) = self.intervals.get(&partner) {
            self.candidates(old, &mut ids);
        }
        self.candidates(&next, &mut ids);
        let snapshot = |c: &Self| {
            ids.iter()
                .filter_map(|id| c.intervals.get(id).map(|i| (Value::Ref(*id), i.clone())))
                .collect::<Vec<_>>()
        };
        let before = snapshot(self);
        self.replace(partner, next);
        let after = snapshot(self);
        let mut warnings = Warnings::default();
        crate::overlap::diff_intervals(
            &before,
            &after,
            Some(&[bytes]),
            |introduced, a, b, during| {
                warnings.push(introduced, || Overlap {
                    entity: self.entity,
                    attr: world.attr_name(self.attr).unwrap_or_default().to_owned(),
                    side: Side::Forward,
                    a: a.clone(),
                    b: b.clone(),
                    during,
                });
            },
        );
        warnings
    }
}

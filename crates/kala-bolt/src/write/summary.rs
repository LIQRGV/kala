//! Bounded Bolt write summary counters, details, and PackStream budget truncation.

use super::{ids, int, writes_data};
use crate::{
    message::Map,
    packstream::{self, Value},
};
use kala_core::{CommitResult, EntityId, SchemaChange, World};
use kala_lang::write::{StagedWrite, WriteOperation};

/// Remaining byte budget reserved for optional summary lists (`notifications`, `ops`, `ids`, `entries`).
#[derive(Default)]
struct SizeBudget {
    remaining: usize,
}

impl SizeBudget {
    fn new(max: usize) -> Self {
        Self {
            remaining: max.saturating_sub(1024) / 2,
        }
    }

    fn remaining(&self) -> usize {
        self.remaining
    }

    fn try_charge(&mut self, cost: usize) -> bool {
        if cost <= self.remaining {
            self.remaining -= cost;
            true
        } else {
            false
        }
    }
}

/// A summary detail list paired with its omitted-item counter.
struct BoundedList<T> {
    items: Vec<T>,
    omitted: usize,
}

impl<T> Default for BoundedList<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            omitted: 0,
        }
    }
}

impl<T> BoundedList<T> {
    fn push_or_omit(&mut self, item: T, budget: &mut SizeBudget, cost: usize) {
        if budget.try_charge(cost) {
            self.items.push(item);
        } else {
            self.omitted += 1;
        }
    }

    fn omit_one(&mut self) {
        self.omitted += 1;
    }

    fn omit_many(&mut self, count: usize) {
        self.omitted += count;
    }
}

#[derive(Default)]
struct WriteCounters {
    changed: usize,
    declared: usize,
    nodes: usize,
    edges: usize,
    relationships_deleted: usize,
    labels_added: usize,
    labels_removed: usize,
    properties: usize,
    updates: bool,
    data: bool,
    schema: bool,
}

impl WriteCounters {
    fn count_form_ops(&mut self, forms: &[StagedWrite]) {
        for form in forms {
            for op in &form.ops {
                self.nodes += usize::from(op.kind == "create" && op.created != Some(false));
                self.data |= writes_data(op.kind);
                self.schema |= !writes_data(op.kind);
            }
        }
    }

    fn count_entry_effects(&mut self, world: &World, entries: &[kala_core::EntryId]) {
        use kala_core::log::EntryBody;
        for id in entries {
            let Some(info) = world.entry(*id) else {
                continue;
            };
            if let EntryBody::Fact {
                op, attr, value, ..
            }
            | EntryBody::Revised {
                op, attr, value, ..
            } = info.body
            {
                let asserted = op == kala_core::Op::Assert;
                if matches!(value, kala_core::Value::Ref(_)) {
                    self.relationships_deleted += usize::from(!asserted);
                } else {
                    self.properties += usize::from(asserted);
                    if world.attr_name(attr) == Some("label") {
                        self.labels_added += usize::from(asserted);
                        self.labels_removed += usize::from(!asserted);
                    }
                }
            }
        }
    }

    fn into_stats(self) -> Map {
        [
            ("nodes-created".into(), int(self.nodes)),
            ("relationships-created".into(), int(self.edges)),
            (
                "relationships-deleted".into(),
                int(self.relationships_deleted),
            ),
            ("labels-added".into(), int(self.labels_added)),
            ("labels-removed".into(), int(self.labels_removed)),
            ("properties-set".into(), int(self.properties)),
            ("contains-updates".into(), Value::Bool(self.updates)),
        ]
        .into()
    }

    fn statement_type(&self, queried: bool, cypher: bool) -> &'static str {
        if queried {
            "rw"
        } else if self.data || (cypher && !self.schema) {
            "w"
        } else {
            "s"
        }
    }
}

#[derive(Default)]
pub(crate) struct Summary {
    budget: SizeBudget,
    compact: bool,
    pub tx: u64,
    ticks: Option<(i64, i64, usize)>,
    cypher: bool,
    moved: Option<Value>,
    counters: WriteCounters,
    entries: BoundedList<kala_core::EntryId>,
    mapping: BoundedList<Value>,
    notifications: BoundedList<Value>,
    ops: BoundedList<Value>,
}

fn notification(code: &str, title: &str, description: String, warning: bool) -> Value {
    Value::Map(
        [
            ("code".into(), Value::String(code.into())),
            ("title".into(), Value::String(title.into())),
            (
                "description".into(),
                Value::String(crate::error::escape(&description)),
            ),
            (
                "severity".into(),
                Value::String(if warning { "WARNING" } else { "INFORMATION" }.into()),
            ),
        ]
        .into(),
    )
}

impl Summary {
    pub fn new(max: usize) -> Self {
        Self {
            budget: SizeBudget::new(max),
            ..Self::default()
        }
    }

    pub fn with_compact(mut self, compact: bool) -> Self {
        self.compact = compact;
        self
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> &[kala_core::EntryId] {
        &self.entries.items
    }

    #[cfg(test)]
    pub(crate) fn mapping(&self) -> &[Value] {
        &self.mapping.items
    }

    #[cfg(test)]
    pub(crate) fn notifications(&self) -> &[Value] {
        &self.notifications.items
    }

    fn notify(&mut self, value: Value) {
        let cost = packstream::encode_with_limits(&value, self.budget.remaining(), 32)
            .ok()
            .map(|bytes| bytes.len().saturating_add(128));
        if let Some(cost) = cost
            && self.budget.try_charge(cost)
        {
            self.notifications.items.push(value);
        } else {
            self.notifications.omit_one();
        }
    }

    fn mapping_entry(&mut self, from: EntityId, to: EntityId) {
        self.mapping.push_or_omit(
            Value::List(vec![
                Value::Integer(from.raw() as i64),
                Value::Integer(to.raw() as i64),
            ]),
            &mut self.budget,
            128,
        );
    }

    /// Save bounded per-operation details where a Cypher result's rows
    /// have been reserved for RETURN. Counts, positions and entry IDs carry
    /// the same information as the reduced Datalog operation records.
    pub fn operations(&mut self, form: usize, ops: &[WriteOperation]) {
        self.cypher = true;
        for op in ops {
            let (lo, hi, count) = self.ticks.get_or_insert((op.tick.0, op.tick.0, 0));
            *lo = (*lo).min(op.tick.0);
            *hi = (*hi).max(op.tick.0);
            *count += 1;
            if self.compact {
                self.ops.omit_one();
                continue;
            }
            let cost = 192usize.saturating_add(op.entries.len().saturating_mul(9));
            let item = Value::Map(
                [
                    ("form".into(), int(form)),
                    ("op".into(), int(op.position)),
                    ("kind".into(), Value::String(op.kind.into())),
                    ("tick".into(), Value::Integer(op.tick.0)),
                    ("changed".into(), int(op.changed)),
                    ("entries".into(), ids(&op.entries)),
                ]
                .into(),
            );
            self.ops.push_or_omit(item, &mut self.budget, cost);
        }
    }

    pub fn add(&mut self, world: &World, result: &CommitResult, forms: &[StagedWrite], read: bool) {
        self.tx = result.tx.0;
        self.counters.changed += result.changed;
        self.counters.declared += result.declared;
        self.counters.updates |= result.committed;
        self.counters.edges += result.edges.len();
        if self.compact {
            self.entries.omit_many(result.entries.len());
        } else {
            for entry in &result.entries {
                self.entries.push_or_omit(*entry, &mut self.budget, 16);
            }
        }
        self.counters.count_form_ops(forms);
        self.counters.count_entry_effects(world, &result.entries);
        self.record_id_remappings(result);
        self.record_overlap_notifications(world, result, read);
        self.record_latest_tick_and_inferred(result);
    }

    fn record_id_remappings(&mut self, result: &CommitResult) {
        for (a, b) in &result.ids.entities {
            self.mapping_entry(*a, *b);
        }
        for (a, b) in &result.ids.edges {
            self.mapping_entry((*a).into(), (*b).into());
        }
    }

    fn record_overlap_notifications(&mut self, world: &World, result: &CommitResult, read: bool) {
        for (overlaps, resolved) in [
            (&result.warnings.introduced, false),
            (&result.warnings.resolved, true),
        ] {
            for overlap in overlaps {
                let description = if read {
                    let verb = if resolved { "resolved" } else { "introduced" };
                    let detail = overlap.describe(
                        |id| {
                            world
                                .handle_of(id)
                                .map(crate::error::escape)
                                .unwrap_or_else(|| world.format_id(id))
                        },
                        crate::error::escape,
                        |s| format!("\"{}\"", crate::error::escape(s)),
                    );
                    format!("overlap {verb}: {detail}")
                } else {
                    "overlap details require read privilege".into()
                };
                self.notify(notification(
                    if resolved {
                        "Kala.Information.OverlapResolved"
                    } else {
                        "Kala.Warning.Overlap"
                    },
                    "Cardinality overlap",
                    description,
                    !resolved,
                ));
            }
        }
        let warnings = &result.warnings;
        if warnings.introduced_omitted > 0 || warnings.resolved_omitted > 0 {
            self.notify(notification(
                "Kala.Information.OverlapsOmitted",
                "Overlap notifications capped",
                format!(
                    "{} introduced and {} resolved overlaps omitted",
                    warnings.introduced_omitted, warnings.resolved_omitted
                ),
                false,
            ));
        }
    }

    fn record_latest_tick_and_inferred(&mut self, result: &CommitResult) {
        if let Some(moved) = result.latest_tick_moved {
            self.moved = Some(Value::Map(
                [
                    ("from".into(), Value::Integer(moved.from.0)),
                    ("to".into(), Value::Integer(moved.to.0)),
                ]
                .into(),
            ));
            self.notify(notification(
                "Kala.Warning.LatestTickMoved",
                "Latest tick moved",
                moved.to_string(),
                true,
            ));
        }
        for change in &result.schema {
            let description = match change {
                SchemaChange::Attribute {
                    name,
                    value_type,
                    inferred: true,
                } => Some(format!(
                    "declared :{name} as {} (inferred)",
                    value_type.name()
                )),
                SchemaChange::NodeType {
                    name,
                    inferred: true,
                } => Some(format!("declared node type {name} (inferred)")),
                _ => None,
            };
            if let Some(description) = description {
                self.notify(notification(
                    "Kala.Information.InferredDeclaration",
                    "Inferred declaration",
                    description,
                    false,
                ));
            }
        }
    }

    fn take_kala_metadata(&mut self) -> Map {
        let mut kala: Map = [
            ("tx".into(), Value::Integer(self.tx as i64)),
            ("changed".into(), int(self.counters.changed)),
            ("declared".into(), int(self.counters.declared)),
            ("entries".into(), ids(&self.entries.items)),
        ]
        .into();
        if let Some((lo, hi, count)) = self.ticks {
            kala.insert("tick_min".into(), Value::Integer(lo));
            kala.insert("tick_max".into(), Value::Integer(hi));
            kala.insert("tick_count".into(), int(count));
        }
        if self.cypher {
            kala.insert(
                "ops".into(),
                Value::List(std::mem::take(&mut self.ops.items)),
            );
        }
        for (name, count) in [
            ("ops_omitted", self.ops.omitted),
            ("entries_omitted", self.entries.omitted),
            ("ids_omitted", self.mapping.omitted),
            ("notifications_omitted", self.notifications.omitted),
        ] {
            if count > 0 {
                kala.insert(name.into(), int(count));
            }
        }
        if !self.mapping.items.is_empty() {
            kala.insert(
                "ids".into(),
                Value::List(std::mem::take(&mut self.mapping.items)),
            );
        }
        if let Some(moved) = self.moved.take() {
            kala.insert("latest_tick_moved".into(), moved);
        }
        kala
    }

    pub fn metadata(mut self, db: &str, queried: bool, max: usize, depth: usize) -> Map {
        let statement_type = self.counters.statement_type(queried, self.cypher);
        let kala = self.take_kala_metadata();
        let notifications = self.notifications.items;
        let stats = self.counters.into_stats();
        let mut map: Map = [
            ("type".into(), Value::String(statement_type.into())),
            ("db".into(), Value::String(db.into())),
            (
                "bookmark".into(),
                Value::String(format!("kala:{db}:{}", self.tx)),
            ),
            ("stats".into(), Value::Map(stats)),
            ("kala".into(), Value::Map(kala)),
        ]
        .into();
        if !notifications.is_empty() {
            map.insert("notifications".into(), Value::List(notifications));
        }
        truncate_to_fit(map, max, depth)
    }
}

/// Checks whether a PackStream `SUCCESS` response fits within `max` without
/// cloning its maps; `map` is temporarily moved into a `Value::Structure` and
/// immediately restored.
fn fits(map: &mut Map, max: usize, depth: usize) -> bool {
    let msg = Value::Structure(0x70, vec![Value::Map(std::mem::take(map))]);
    let ok = packstream::encode_with_limits(&msg, max.saturating_sub(32), depth).is_ok();
    if let Value::Structure(_, mut fields) = msg
        && let Some(Value::Map(restored)) = fields.pop()
    {
        *map = restored;
    }
    ok
}

/// Shrinks optional summary detail lists until the serialized `SUCCESS`
/// response fits within `max`, preserving `bookmark`, `tx`, totals, and stats.
fn truncate_to_fit(mut map: Map, max: usize, depth: usize) -> Map {
    if fits(&mut map, max, depth) {
        return map;
    }
    for field in ["notifications", "ops", "ids", "entries"] {
        loop {
            let target = if field == "notifications" {
                &mut map
            } else {
                let Some(Value::Map(kala)) = map.get_mut("kala") else {
                    break;
                };
                kala
            };
            let Some(Value::List(values)) = target.get_mut(field) else {
                break;
            };
            if values.is_empty() {
                break;
            }
            let omitted = values.len().div_ceil(2);
            values.truncate(values.len() - omitted);
            let Some(Value::Map(kala)) = map.get_mut("kala") else {
                break;
            };
            let count = kala
                .entry(format!("{field}_omitted"))
                .or_insert(Value::Integer(0));
            if let Value::Integer(count) = count {
                *count += omitted as i64;
            }
            if fits(&mut map, max, depth) {
                return map;
            }
        }
    }
    map
}

//! Resolve staged RETURN rows against the committed identities and property values.

use super::{Result, invalid};
use kala_core::{Cardinality, EntityId, IdMap, Tick, Value, WorkMeter, World, write::StagedWrite};
use kala_query::{Datum, QueryError};

/// A staged write and its explicit-transaction projection. Nodes and
/// relationships are identity values; the adapter renders the graph objects.
pub struct WriteResult {
    /// Estimated expanded write state to charge across RUNs until commit/rollback.
    pub retained_bytes: usize,
    pub staged: StagedWrite,
    pub rows: Vec<Vec<Datum>>,
    pub tick: Tick,
    /// Effective tick of each RETURN row, including the transaction default.
    pub row_ticks: Vec<Tick>,
    /// Provisional ID strings evaluated in the reading part or returned by writes.
    pub provisional_element_ids: std::collections::HashSet<String>,
    pub(super) element_ids: Vec<(usize, usize, EntityId)>,
    pub(super) properties: Vec<(usize, usize, EntityId, String)>,
    pub(super) limits: kala_query::Limits,
    pub(super) render_bytes: usize,
    pub(super) deadline: Option<std::time::Instant>,
}

pub(super) fn shape(mut values: Vec<Value>, many: bool) -> Datum {
    match values.len() {
        0 => Datum::Null,
        1 if !many => Datum::Value(values.remove(0)),
        _ => {
            values.sort();
            Datum::List(values.into_iter().map(Datum::Value).collect())
        }
    }
}

impl WriteResult {
    /// Re-evaluate property cells against the committed world, and resolve
    /// provisional identities before graph objects are rendered.
    pub fn committed_rows(&mut self, world: &World, ids: &IdMap) -> Result<Vec<Vec<Datum>>> {
        fn remap(d: &mut Datum, ids: &IdMap) {
            match d {
                Datum::Value(Value::Ref(id)) => *id = ids.resolve(*id),
                Datum::List(xs) => {
                    for d in xs {
                        remap(d, ids);
                    }
                }
                _ => {}
            }
        }
        if self.row_ticks.len() != self.rows.len() {
            return Err(invalid(
                "RETURN rows or ticks were modified before rendering",
            ));
        }
        let mut rows = std::mem::take(&mut self.rows);
        // Staging already charged the source rows and property metadata. Keep that
        // charge while replacements are allocated, including an old cell's payload.
        let budget = std::cell::Cell::new(self.render_bytes);
        let reserve = |bytes: usize| {
            budget.set(
                budget
                    .get()
                    .checked_sub(bytes)
                    .ok_or(QueryError::MemoryBudget {
                        limit: self.limits.max_bytes,
                    })?,
            );
            Ok::<(), QueryError>(())
        };
        let meter = WorkMeter::bounded(self.limits.max_steps, None).with_deadline(self.deadline);
        let schema = world.at_canon(world.latest_tx());
        let view = schema.metered(&meter);

        for row in &mut rows {
            meter.check()?;
            for d in row {
                remap(d, ids);
            }
        }
        for (r, c, id) in std::mem::take(&mut self.element_ids) {
            meter.check()?;
            let entity = ids.resolve(id);
            let cell = rows
                .get_mut(r)
                .and_then(|row| row.get_mut(c))
                .ok_or_else(|| invalid("RETURN projection was modified before rendering"))?;
            let text = world.format_id(entity);
            reserve(text.len())?;
            *cell = Datum::Value(Value::Str(text));
        }
        for (r, c, id, key) in std::mem::take(&mut self.properties) {
            meter.check()?;
            let entity = ids.resolve(id);
            let cell = rows
                .get_mut(r)
                .and_then(|row| row.get_mut(c))
                .ok_or_else(|| invalid("RETURN projection was modified before rendering"))?;
            *cell = if key == "kala_handle" {
                if let Some(handle) = world.handle_of(entity) {
                    reserve(handle.len())?;
                    Datum::Value(Value::Str(handle.to_owned()))
                } else {
                    Datum::Null
                }
            } else if let Ok((def, inverse)) = schema.resolve_attribute(&key) {
                let many = if inverse {
                    def.reverse_cardinality == Some(Cardinality::Many)
                } else {
                    def.cardinality == Cardinality::Many
                };
                let vals = if def.value_type == kala_core::ValueType::Ref {
                    // Each retained neighbor requires an examined index key. Cap
                    // the scan before it builds a result larger than the budget.
                    let per_value = std::mem::size_of::<(EntityId, kala_core::EdgeId)>()
                        + std::mem::size_of::<Value>()
                        + std::mem::size_of::<Datum>();
                    let cap = budget.get() / per_value;
                    meter.set_max_keys(
                        self.limits
                            .max_steps
                            .min(meter.keys().saturating_add(cap as u64)),
                    );
                    let neighbors =
                        view.neighbors(entity, &key, kala_core::Direction::Out, self.row_ticks[r])?;
                    reserve(neighbors.len().saturating_mul(per_value))?;
                    meter.set_max_keys(self.limits.max_steps);
                    neighbors
                        .into_iter()
                        .map(|(id, _)| Value::Ref(id))
                        .collect()
                } else {
                    let mut vals = vec![];
                    view.visit_non_ref_values_charged(
                        entity,
                        &key,
                        self.row_ticks[r],
                        |encoded| {
                            reserve(encoded.saturating_add(
                                std::mem::size_of::<Value>() + std::mem::size_of::<Datum>(),
                            ))
                            .map_err(|_| {
                                kala_core::Error::WorkInterrupted {
                                    reason: kala_core::WorkInterruptReason::Limit,
                                }
                            })
                        },
                        |v| {
                            vals.push(v);
                            Ok(())
                        },
                    )?;
                    vals
                };
                shape(vals, many)
            } else {
                Datum::Null
            };
        }
        Ok(rows)
    }
}

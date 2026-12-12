//! Materialize the reading pipeline on its snapshot, then drive the shared
//! primitive stager once for each ordered binding. RETURN projections keep
//! their origins so auto-commit can resolve them against the final world.
mod prepare;
mod projection;

pub use prepare::{CompiledWrite, WriteInput, compile, prepare, run};
pub use projection::WriteResult;
use projection::shape;

use crate::{CypherError, ast::*};
use kala_core::{
    Cardinality, Concurrency, EntityId, Op, Precision, Tick, Txn, Value, WorkMeter, World,
    write::{
        WriteReport,
        stage::{self as native, Stager},
    },
};
use kala_query::{Datum, Expr, ParameterInput, ParameterValue, QueryError, RunOptions};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

/// Maximum number of input rows that can drive an update.
pub use kala_query::MAX_MAP_ROWS as MAX_WRITE_ROWS;
/// Maximum number of primitives (including no-ops) in one statement.
pub const MAX_WRITE_PRIMITIVES: usize = 10_000;

/// Preserve store and query failures for typed protocol error mapping.
#[derive(Debug)]
pub enum WriteError {
    Syntax(CypherError),
    Query(QueryError),
    Store(kala_core::Error),
    Stage(native::WriteError),
    Invalid(String),
    /// The row that supplied a non-integer tick.
    RowTick {
        row: RowRef,
        /// The row field the tick was read from (`AT TICK row.t`).
        field: Option<String>,
    },
    /// The row whose tick is not there: a key the row lacks, or an offset
    /// outside the tick list. Only a NULL the client wrote means "no tick".
    RowTickMissing {
        row: RowRef,
        source: MissingTick,
    },
    /// A same-tick conflict in a statement driven by rows, with the row
    /// that met it. The cause keeps what an author
    /// needs to resolve it: the subject, attribute, tick, and the entry
    /// holding the tick with its `[:correct …]` form.
    RowConflict {
        row: RowRef,
        cause: Box<native::WriteError>,
    },
    /// An error while staging a row of the reading pipeline: the cause's
    /// own message, after the row. A statement with a reading part needs
    /// `read`, so nothing here is hidden from its author; an adapter
    /// reduces the whole failure for an identity without `read`.
    RowData {
        row: RowRef,
        cause: Box<WriteError>,
    },
}
impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(e) => e.fmt(f),
            Self::Query(e) => e.fmt(f),
            Self::Store(e) => e.fmt(f),
            Self::Stage(e) if matches!(e.cause, native::Failure::SetEvent(_)) => {
                write!(f, "{e} in Datalog (// kala:datalog)")
            }
            Self::Stage(native::WriteError {
                cause: native::Failure::SetTooManyHeld { attr, tick },
                ..
            }) => write!(
                f,
                "cannot SET {}: it holds more than {} values at tick {} (the limit of one SET); remove members with DELETE or a Datalog [:retract …]",
                kala_core::Echo(attr),
                native::MAX_SET_VALUES,
                tick.0
            ),
            Self::Stage(e) => e.fmt(f),
            Self::Invalid(s) => f.write_str(s),
            Self::RowData { row, cause } => write!(f, "{row}: {cause}"),
            Self::RowTick { row, field } => {
                write!(f, "{row}: write tick requires an integer or NULL")?;
                match field {
                    Some(key) => write!(f, " (field `{}`)", kala_core::Echo(key)),
                    None => Ok(()),
                }
            }
            Self::RowTickMissing { row, source } => {
                match source {
                    MissingTick::Field(key) => write!(
                        f,
                        "{row}: write tick field `{}` is missing from the row",
                        kala_core::Echo(key)
                    )?,
                    MissingTick::Index(list) => write!(
                        f,
                        "{row}: write tick index is NULL or outside the list `${}`",
                        kala_core::Echo(list)
                    )?,
                }
                f.write_str(" (write NULL for no tick)")
            }
            Self::RowConflict { row, cause } => write!(f, "{row}: {cause}"),
        }
    }
}
/// Where a write tick was looked for and not found. The offset itself is a
/// parameter value and is never quoted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MissingTick {
    /// `AT TICK row.key`: the row has no such key.
    Field(String),
    /// `AT TICK $list[i]`: `i` is NULL or outside the named list.
    Index(String),
}

/// Which row a write error is about, zero-based. The write clauses run once
/// per row of the reading part's result, and a MATCH can drop or multiply
/// rows, so a result row's position is not the position of the element the
/// client supplied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowRef {
    /// The element of the statement's one UNWIND source (`row 2`).
    Input(usize),
    /// A row of the reading part's result, when it cannot be traced to one
    /// supplied element (`result row 2`).
    Result(usize),
}
impl fmt::Display for RowRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Input(n) => write!(f, "row {n}"),
            Self::Result(n) => write!(f, "result row {n}"),
        }
    }
}

/// How a result row leads back to the element that produced it.
enum RowOrigin {
    /// The reading part is one UNWIND and nothing else: same position.
    Same,
    /// One UNWIND over map rows, then clauses that keep its variable: the
    /// variable holds the element's index.
    Variable(String),
    /// Several sources, a WITH in between, or a list source followed by
    /// other clauses.
    Unknown,
}
impl RowOrigin {
    fn of(stmt: &WriteStatement, params: &dyn ParameterInput) -> Self {
        let clauses = &stmt.read.clauses;
        let mut unwinds = clauses.iter().filter_map(|c| match c {
            Clause::Unwind(source, var) => Some((source, var)),
            _ => None,
        });
        let (Some((source, var)), None) = (unwinds.next(), unwinds.next()) else {
            return Self::Unknown;
        };
        if clauses.len() == 1 {
            return Self::Same;
        }
        let rows = matches!(source, Expr::RowParameter(p)
            if matches!(params.binding(p), Some(ParameterValue::Rows(_))));
        if rows && !clauses.iter().any(|c| matches!(c, Clause::With(..))) {
            Self::Variable(var.clone())
        } else {
            Self::Unknown
        }
    }
    /// The reference for result row `index`, whose value of a variable is
    /// given by `value`.
    fn row<'d>(&self, index: usize, value: impl FnOnce(&str) -> Option<&'d Datum>) -> RowRef {
        match self {
            Self::Same => RowRef::Input(index),
            Self::Variable(var) => match value(var) {
                Some(Datum::Value(Value::I64(i))) => {
                    usize::try_from(*i).map_or(RowRef::Result(index), RowRef::Input)
                }
                _ => RowRef::Result(index),
            },
            Self::Unknown => RowRef::Result(index),
        }
    }
}

impl std::error::Error for WriteError {}
impl From<CypherError> for WriteError {
    fn from(e: CypherError) -> Self {
        Self::Syntax(e)
    }
}
impl From<QueryError> for WriteError {
    fn from(e: QueryError) -> Self {
        Self::Query(e)
    }
}
impl From<kala_core::Error> for WriteError {
    fn from(e: kala_core::Error) -> Self {
        Self::Store(e)
    }
}
impl From<native::WriteError> for WriteError {
    fn from(e: native::WriteError) -> Self {
        Self::Stage(e)
    }
}

fn invalid(s: &str) -> WriteError {
    WriteError::Invalid(s.into())
}
type Result<T> = std::result::Result<T, WriteError>;
type Row = BTreeMap<String, Datum>;

/// Apply once per input row. Any staging error poisons the caller's entire
/// transaction; a prefix of a failed statement cannot be committed.
pub fn stage(
    tx: &mut Txn<'_>,
    stmt: &WriteStatement,
    input: WriteInput<'_>,
    params: &dyn ParameterInput,
) -> Result<WriteResult> {
    stage_with_primitive_limit(tx, stmt, input, params, MAX_WRITE_PRIMITIVES)
}

/// Stage a write under the server's configured primitive limit.
pub fn stage_with_primitive_limit(
    tx: &mut Txn<'_>,
    stmt: &WriteStatement,
    input: WriteInput<'_>,
    params: &dyn ParameterInput,
    max_primitives: usize,
) -> Result<WriteResult> {
    let result = apply(tx, stmt, input, params, max_primitives);
    if result.is_err() {
        tx.abort();
    }
    result
}

fn apply(
    tx: &mut Txn<'_>,
    stmt: &WriteStatement,
    input: WriteInput<'_>,
    params: &dyn ParameterInput,
    max_primitives: usize,
) -> Result<WriteResult> {
    let deadline = input
        .options
        .deadline
        .into_iter()
        .chain(tx.deadline())
        .min();
    input.note_reads(tx)?;
    let tick = tx.report_tick(input.row_ticks.first().copied().flatten());
    let stager = Stager::new(
        tx,
        None,
        Default::default(),
        max_primitives.min(MAX_WRITE_PRIMITIVES),
    )?;
    let mut writer = Writer {
        tx,
        stager,
        params,
        tick,
        cols: &input.property_columns,
        snapshot: Vec::new(),
        touched: BTreeMap::new(),
        provisional_element_ids: input.result.provisional_element_ids,
        meter: WorkMeter::bounded(
            input.options.limits.max_steps.saturating_sub(input.steps),
            input.options.cancel,
        )
        .with_deadline(deadline),
        bytes: input.options.limits.max_bytes.saturating_sub(input.bytes),
        steps: input.options.limits.max_steps.saturating_sub(input.steps),
        limits: input.options.limits,
        step_bound: false,
    };
    let mut rows = Vec::new();
    let mut element_ids = Vec::new();
    let mut properties = Vec::new();
    let mut row_ticks = Vec::new();
    let origin = RowOrigin::of(stmt, params);
    let mut current_row = RowRef::Result(0);
    let width = input.property_columns.len();
    let each = |writer: &mut Writer<'_, '_>| -> Result<()> {
        for (i, mut data) in input.result.rows.into_iter().enumerate() {
            let at = input.row_ticks.get(i).copied().flatten();
            writer.tick = writer.tx.report_tick(at);
            writer.stager.set_row_tick(writer.tx, at);
            writer.snapshot = data.split_off(data.len() - width);
            let mut row: Row = input
                .result
                .columns
                .iter()
                .map(|v| v.0.clone())
                .zip(data)
                .collect();
            current_row = origin.row(i, |var| row.get(var));
            writer.step()?;
            for clause in &stmt.writes {
                writer.step()?;
                match clause {
                    Update::Create(paths) => {
                        for p in paths {
                            writer.path(p, false, &mut row)?;
                        }
                    }
                    Update::Merge {
                        path,
                        created,
                        matched,
                    } => {
                        let new = writer.path(path, true, &mut row)?;
                        writer.assign(if new { created } else { matched }, &row)?;
                    }
                    Update::Assign(assign) => writer.assign(assign, &row)?,
                    Update::Constraint {
                        label,
                        attribute,
                        value_type,
                        if_not_exists,
                    } => {
                        // A constraint only ever ADDS a declaration. A name
                        // that is already an attribute is left exactly as it
                        // is: with IF NOT EXISTS the statement does nothing
                        // at all (no node type either), without it only the
                        // same type is accepted (the no-op the Datalog form
                        // makes of it). A type change, which the store
                        // allows while an attribute has no facts and which
                        // resets its other labels, is the Datalog form's.
                        let existing = writer.tx.attribute(attribute).map(|def| def.value_type);
                        if let Some(has) = existing
                            && !*if_not_exists
                            && has != *value_type
                        {
                            return Err(invalid(&format!(
                                "attribute :{attribute} already exists with type {}; change it with // kala:datalog [:attribute …] or [:migrate …]",
                                has.name()
                            )));
                        }
                        let skip = existing.is_some() && *if_not_exists;
                        // Exactly `[:attribute :prop :type]`; a new label is
                        // a node type declared by the schema-on-write rule.
                        writer.stager.other(writer.tx, "attribute", |tx, tick| {
                            if skip {
                                return Ok(native::Effect::schema(tick));
                            }
                            tx.infer_node_type(label)
                                .and_then(|()| {
                                    tx.declare_attribute_with(
                                        attribute,
                                        *value_type,
                                        &Default::default(),
                                    )
                                })
                                .map_err(native::Failure::Store)?;
                            Ok(native::Effect::schema(tick))
                        })?;
                    }
                    Update::Delete { names, detach } => {
                        for n in names {
                            writer.delete(n, *detach, &row)?;
                        }
                    }
                }
            }
            if !stmt.returns.is_empty() {
                writer.charge(
                    std::mem::size_of::<Vec<Datum>>()
                        + std::mem::size_of::<Tick>()
                        + stmt
                            .returns
                            .len()
                            .saturating_mul(std::mem::size_of::<Datum>()),
                )?;
                let mut cells = Vec::with_capacity(stmt.returns.len());
                for (col, item) in stmt.returns.iter().enumerate() {
                    if let Expr::Property { entity, key, .. } = &item.expr
                        && let Some(Datum::Value(Value::Ref(id))) = row.get(entity)
                    {
                        writer.charge(
                            key.len() + std::mem::size_of::<(usize, usize, EntityId, String)>(),
                        )?;
                        properties.push((rows.len(), col, *id, key.clone()));
                    } else if let Expr::Function(kala_query::RowFn::ElementId, arg) = &item.expr
                        && let Expr::Var(entity) = arg.as_ref()
                        && let Some(Datum::Value(Value::Ref(id))) = row.get(entity)
                    {
                        writer.charge(std::mem::size_of::<(usize, usize, EntityId)>())?;
                        element_ids.push((rows.len(), col, *id));
                    }
                    let d = writer.eval(&item.expr, &row, true)?;
                    cells.push(d);
                }
                rows.push(cells);
                row_ticks.push(writer.tick);
            }
        }
        Ok(())
    };
    if let Err(error) = each(&mut writer) {
        let has_reading_part = stmt.has_reading_part();
        let per_row_tick = stmt
            .tick
            .as_ref()
            .is_some_and(|e| !matches!(e, Expr::Value(_) | Expr::Param(_) | Expr::Null));
        let error = match error {
            WriteError::Stage(cause)
                if (has_reading_part || per_row_tick)
                    && matches!(cause.cause, native::Failure::SameTick(_)) =>
            {
                return Err(WriteError::RowConflict {
                    row: current_row,
                    cause: Box::new(cause),
                });
            }
            other => other,
        };
        let error = writer.limit(error);
        if has_reading_part {
            return Err(WriteError::RowData {
                row: current_row,
                cause: Box::new(error),
            });
        }
        return Err(error);
    }
    writer.meter.check()?;
    Ok(WriteResult {
        retained_bytes: writer.stager.retained_bytes(),
        staged: writer.stager.finish(),
        provisional_element_ids: writer.provisional_element_ids,
        rows,
        row_ticks,
        tick,
        element_ids,
        properties,
        limits: input.options.limits,
        render_bytes: writer.bytes,
        deadline,
    })
}

struct Writer<'a, 't> {
    tx: &'a mut Txn<'t>,
    stager: Stager,
    params: &'a dyn ParameterInput,
    tick: Tick,
    cols: &'a BTreeMap<(String, String), usize>,
    snapshot: Vec<Datum>,
    touched: BTreeMap<EntityId, BTreeSet<String>>,
    provisional_element_ids: std::collections::HashSet<String>,
    meter: WorkMeter<'a>,
    bytes: usize,
    steps: u64,
    limits: kala_query::Limits,
    /// The stager's read meter is capped by the statement's step budget,
    /// not by its own read allowance.
    step_bound: bool,
}
impl Writer<'_, '_> {
    /// Name the limit a stager read really hit.
    fn limit(&self, error: WriteError) -> WriteError {
        match error {
            WriteError::Stage(native::WriteError {
                cause: native::Failure::ReadWork(_),
                ..
            }) if self.step_bound => QueryError::StepBudget {
                limit: self.limits.max_steps,
            }
            .into(),
            other => other,
        }
    }
    fn step(&mut self) -> Result<()> {
        self.meter.check()?;
        self.steps = self.steps.checked_sub(1).ok_or(QueryError::StepBudget {
            limit: self.limits.max_steps,
        })?;
        // The reads SET, REMOVE and DELETE make through the stager are
        // bounded by min(256 index keys x the 10,000 primitives a statement
        // may stage, the statement's remaining step budget), and by its
        // deadline. (A Datalog form has the same 256 keys for each of its
        // 256 operations.)
        let native_reads = self.stager.read_meter();
        let remaining = self.steps.saturating_sub(self.meter.keys());
        self.step_bound = remaining < self.stager.read_limit();
        native_reads.set_max_keys(self.stager.read_limit().min(remaining));
        self.meter
            .set_max_keys(self.steps.saturating_sub(native_reads.keys()));
        if self.meter.keys().saturating_add(native_reads.keys()) > self.steps {
            return Err(QueryError::StepBudget {
                limit: self.limits.max_steps,
            }
            .into());
        }
        Ok(())
    }
    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.bytes = self
            .bytes
            .checked_sub(bytes)
            .ok_or(QueryError::MemoryBudget {
                limit: self.limits.max_bytes,
            })?;
        Ok(())
    }
    /// Borrow a single row field, preserving NULL for an absent key.
    fn row_field<'p>(
        params: &'p dyn ParameterInput,
        parameter: &str,
        index: Option<&Datum>,
        key: &str,
    ) -> Result<&'p Datum> {
        match (params.binding(parameter), index) {
            (Some(ParameterValue::Rows(rows)), Some(Datum::Value(Value::I64(i)))) => {
                Ok(usize::try_from(*i)
                    .ok()
                    .and_then(|i| rows.get(i))
                    .and_then(|r| r.get(key))
                    .unwrap_or(&Datum::Null))
            }
            (_, Some(Datum::Null)) => Ok(&Datum::Null),
            _ => Err(invalid(
                "row.key requires an UNWIND parameter containing map rows",
            )),
        }
    }
    /// The bulk import lists can be much larger than one updated property.
    /// Inspect the bindings in place and charge before cloning only the selected cell.
    fn indexed_value(
        &mut self,
        list: &Expr<String>,
        index: &Expr<String>,
        row: &Row,
    ) -> Result<Datum> {
        self.step()?;
        let operand = |e: &'_ Expr<String>| -> Result<ParameterValue<'_>> {
            match e {
                Expr::Null => Ok(ParameterValue::Datum(&Datum::Null)),
                Expr::Var(name) => row
                    .get(name)
                    .map(ParameterValue::Datum)
                    .ok_or_else(|| invalid("unbound list operand")),
                Expr::Param(name) => self
                    .params
                    .binding(name)
                    .ok_or_else(|| QueryError::MissingParam(name.clone()).into()),
                Expr::RowField {
                    parameter,
                    row: var,
                    key,
                } => Self::row_field(self.params, parameter, row.get(var), key)
                    .map(ParameterValue::Datum),
                _ => Err(invalid(
                    "list indexing requires a list and an integer offset",
                )),
            }
        };
        let list = operand(list)?;
        let index = if let Expr::Value(v) = index {
            ParameterValue::Scalar(v)
        } else {
            operand(index)?
        };
        if matches!(list, ParameterValue::Datum(Datum::Null))
            || matches!(index, ParameterValue::Datum(Datum::Null))
        {
            return Ok(Datum::Null);
        }
        let ParameterValue::Datum(Datum::List(values)) = list else {
            return Err(QueryError::TypeMismatch("list indexing requires a list".into()).into());
        };
        let (ParameterValue::Scalar(Value::I64(i))
        | ParameterValue::Datum(Datum::Value(Value::I64(i)))) = index
        else {
            return Err(QueryError::TypeMismatch("list offset must be an integer".into()).into());
        };
        match kala_query::rows::list_element(values, *i) {
            Some(value) => {
                self.charge(datum_bytes(value))?;
                Ok(value.clone())
            }
            None => Ok(Datum::Null),
        }
    }
    fn eval(&mut self, e: &Expr<String>, row: &Row, returned: bool) -> Result<Datum> {
        self.step()?;
        let borrowed = match e {
            Expr::ListIndex(list, index) => return self.indexed_value(list, index, row),
            Expr::Var(n) => Some(
                row.get(n)
                    .ok_or_else(|| invalid("unbound write variable"))?,
            ),
            Expr::Property { entity, key, .. } => {
                let id = match row.get(entity) {
                    Some(Datum::Value(Value::Ref(id))) => *id,
                    Some(Datum::Null) => return Ok(Datum::Null),
                    _ => return Err(invalid("property requires a node or relationship")),
                };
                if !returned
                    && !self
                        .touched
                        .get(&id)
                        .is_some_and(|attrs| attrs.contains(key))
                    && let Some(col) = self.cols.get(&(entity.clone(), key.clone()))
                {
                    let col = *col;
                    self.charge(datum_bytes(&self.snapshot[col]))?;
                    return Ok(self.snapshot[col].clone());
                } else {
                    return self.property(id, key);
                }
            }
            Expr::RowField {
                parameter,
                row: var,
                key,
            } => Some(Self::row_field(self.params, parameter, row.get(var), key)?),
            Expr::Null => return Ok(Datum::Null),
            Expr::Value(v) => {
                self.charge(value_bytes(v))?;
                return Ok(Datum::Value(v.clone()));
            }
            Expr::Param(p) => match self
                .params
                .binding(p)
                .ok_or_else(|| QueryError::MissingParam(p.clone()))?
            {
                ParameterValue::Scalar(v) => {
                    self.charge(value_bytes(v))?;
                    return Ok(Datum::Value(v.clone()));
                }
                ParameterValue::Datum(d) => Some(d),
                ParameterValue::Rows(_) => {
                    return Err(invalid("map rows must be accessed through row.key"));
                }
            },
            Expr::Function(kala_query::RowFn::ElementId, arg) => {
                let Expr::Var(name) = arg.as_ref() else {
                    return Err(invalid("elementId() takes a node or relationship variable"));
                };
                match row.get(name) {
                    Some(Datum::Null) => return Ok(Datum::Null),
                    Some(Datum::Value(Value::Ref(id))) => {
                        let id = *id;
                        let text = self.tx.format_id(id);
                        self.charge(text.len())?;
                        if self.tx.is_provisional(id) {
                            if returned {
                                if !self.provisional_element_ids.contains(&text) {
                                    self.charge(64 + text.len())?;
                                    self.provisional_element_ids.insert(text.clone());
                                }
                            } else {
                                self.tx.set_ids_exposed(true);
                            }
                        }
                        return Ok(Datum::Value(Value::Str(text)));
                    }
                    Some(_) => {
                        return Err(QueryError::TypeMismatch(
                            "elementId needs a node or relationship".into(),
                        )
                        .into());
                    }
                    None => return Err(invalid("unbound write variable")),
                }
            }
            Expr::List(xs) => {
                return xs
                    .iter()
                    .map(|e| self.eval(e, row, returned))
                    .collect::<Result<Vec<_>>>()
                    .map(Datum::List);
            }
            _ => return Err(invalid("unsupported expression in write")),
        };
        let d = borrowed.ok_or_else(|| invalid("missing value"))?;
        self.charge(datum_bytes(d))?;
        Ok(d.clone())
    }
    fn property(&mut self, id: EntityId, key: &str) -> Result<Datum> {
        if key == "kala_handle" {
            if let Some(len) = self.tx.handle_of(id).map(str::len) {
                self.charge(len)?;
            }
            return Ok(self
                .tx
                .handle_of(id)
                .map(|h| Datum::Value(Value::Str(h.into())))
                .unwrap_or(Datum::Null));
        }
        let Some(cardinality) = self.tx.property_cardinality(key) else {
            return Ok(Datum::Null);
        };
        let many = cardinality == Cardinality::Many;
        let held = self.tx.values_at(
            id,
            key,
            self.tick,
            MAX_WRITE_PRIMITIVES,
            self.bytes,
            &self.meter,
        )?;
        if held.more {
            return Err(invalid(
                "property value exceeds the write statement value limit",
            ));
        }
        let d = shape(held.values, many);
        self.charge(datum_bytes(&d))?;
        Ok(d)
    }
    fn fact(&mut self, id: EntityId, key: &str, value: Value, op: Op) -> Result<usize> {
        self.step()?;
        if !self.cols.is_empty() {
            self.touched.entry(id).or_default().insert(key.to_owned());
            if let Value::Ref(to) = &value
                && let Some(def) = self.tx.attribute(key)
            {
                if def.direction == Some(kala_core::RefDirection::Bidirectional) {
                    self.touched.entry(*to).or_default().insert(key.to_owned());
                } else if let Some(inverse) = &def.inverse {
                    self.touched.entry(*to).or_default().insert(inverse.clone());
                }
            }
        }
        Ok(self.stager.fact(
            self.tx,
            kala_core::write::FactWrite {
                entity: id,
                attr: key,
                value,
                op,
                at: None,
                precision: Precision::Exact,
            },
        )?)
    }
    /// A string written to a ref attribute names an entity by its handle, as
    /// a Datalog form's `:handle` does (entities created earlier in the
    /// transaction included). A handle nobody holds is the ordinary
    /// unknown-entity error. An undeclared attribute keeps the string: it
    /// is inferred as a string property.
    fn handles(&mut self, id: EntityId, key: &str, values: &mut [Value]) -> Result<()> {
        if !values.iter().any(|v| matches!(v, Value::Str(_))) {
            return Ok(());
        }
        let stored = self.tx.relationship(id, key, id).1;
        if !self
            .tx
            .attribute(stored)
            .is_some_and(|def| def.value_type == kala_core::ValueType::Ref)
        {
            return Ok(());
        }
        for value in values {
            if let Value::Str(handle) = value {
                // A string is a handle, only: an ID has no syntax in
                // Cypher, and no handle can be spelled like one.
                let Some(entity) = self.tx.entity_by_handle(handle) else {
                    self.tx.abort();
                    return Err(native::WriteError {
                        operation: None,
                        cause: native::Failure::UnknownEntity(std::mem::take(handle)),
                    }
                    .into());
                };
                *value = Value::Ref(entity);
            }
        }
        Ok(())
    }
    /// Whether `name` is undeclared, recording that its absence was read:
    /// a newer declaration of the name then conflicts with this
    /// transaction under optimistic concurrency.
    fn absent(&self, id: EntityId, name: &str) -> bool {
        let stored = self.tx.relationship(id, name, id);
        if self.tx.attribute(stored.1).is_some() {
            return false;
        }
        // The lookup's error is the answer; the read of the name is recorded.
        let _ = self.tx.note_read_attribute(name);
        true
    }
    fn assign(&mut self, items: &[Assignment], row: &Row) -> Result<()> {
        for item in items {
            self.step()?;
            match item {
                Assignment::Label(var, label, assert) => {
                    // A NULL variable (OPTIONAL MATCH found nothing) has
                    // nothing to write to: the row is skipped, as for DELETE.
                    if row.get(var) == Some(&Datum::Null) {
                        continue;
                    }
                    let id = reference(row.get(var))?;
                    if id.is_edge() {
                        return Err(invalid("labels apply only to nodes"));
                    }
                    if !*assert && self.absent(id, "label") {
                        continue;
                    }
                    self.fact(
                        id,
                        "label",
                        Value::Str(label.clone()),
                        if *assert { Op::Assert } else { Op::Retract },
                    )?;
                }
                Assignment::Property(var, key, expr) => {
                    if key == "kala_handle" {
                        return Err(invalid("kala_handle is permanent"));
                    }
                    if row.get(var) == Some(&Datum::Null) {
                        continue;
                    }
                    let id = reference(row.get(var))?;
                    let mut wanted = if let Some(e) = expr {
                        values(self.eval(e, row, false)?)?
                    } else {
                        vec![]
                    };
                    self.handles(id, key, &mut wanted)?;
                    // Removing a property nobody declared changes nothing
                    // (in Datalog an empty `:set` of an unknown name is an
                    // error; in Cypher REMOVE and `= NULL` are no-ops).
                    if wanted.is_empty() && self.absent(id, key) {
                        continue;
                    }
                    self.stager
                        .set(self.tx, id, key, &wanted, None, Precision::Exact)?;
                    if !self.cols.is_empty() {
                        self.touched.entry(id).or_default().insert(key.clone());
                    }
                }
            }
        }
        Ok(())
    }
    fn path(&mut self, path: &Path, merge: bool, row: &mut Row) -> Result<bool> {
        let mut nodes = vec![];
        let mut changed = false;
        for node in &path.nodes {
            self.step()?;
            if node.labels.is_empty() {
                let id = reference(node.name.as_ref().and_then(|n| row.get(n)))?;
                if id.is_edge() {
                    return Err(invalid("relationship endpoints must be nodes"));
                }
                nodes.push(id);
                continue;
            }
            let handle = if let Some((_, e)) = node.props.iter().find(|(k, _)| k == "kala_handle") {
                match self.eval(e, row, false)? {
                    Datum::Value(Value::Str(s)) => Some(s),
                    _ => return Err(invalid("kala_handle requires a string")),
                }
            } else {
                None
            };
            let (id, created) =
                self.stager
                    .create(self.tx, &node.labels[0], handle.as_deref(), merge)?;
            changed = created;
            if let Some(n) = &node.name {
                row.insert(n.clone(), Datum::Value(Value::Ref(id)));
            }
            for l in &node.labels[1..] {
                self.fact(id, "label", Value::Str(l.clone()), Op::Assert)?;
            }
            self.properties(id, &node.props, row, true)?;
            nodes.push(id);
        }
        for (i, edge) in path.edges.iter().enumerate() {
            let (a, b) = if edge.direction == kala_query::Orientation::In {
                (nodes[i + 1], nodes[i])
            } else {
                (nodes[i], nodes[i + 1])
            };
            let (src, kind, tgt) = self.tx.relationship(a, &edge.kind, b);
            let kind = kind.to_owned();
            // A conditional MERGE branch depends on whether the edge was held.
            if merge && self.tx.attribute(&kind).is_some() {
                self.tx.note_read(src, &kind)?;
            }
            changed = self.fact(src, &kind, Value::Ref(tgt), Op::Assert)? != 0;
            if edge.name.is_some() || !edge.props.is_empty() {
                let id = EntityId::from(
                    self.tx
                        .edge_id(src, &kind, tgt)
                        .ok_or_else(|| invalid("assert did not resolve an edge"))?,
                );
                if let Some(n) = &edge.name {
                    row.insert(n.clone(), Datum::Value(Value::Ref(id)));
                }
                self.properties(id, &edge.props, row, false)?;
            }
        }
        Ok(changed)
    }
    fn properties(
        &mut self,
        id: EntityId,
        props: &[(String, Expr<String>)],
        row: &Row,
        node: bool,
    ) -> Result<()> {
        for (key, e) in props {
            if node && key == "kala_handle" {
                continue;
            }
            let mut wanted = values(self.eval(e, row, false)?)?;
            self.handles(id, key, &mut wanted)?;
            for v in wanted {
                // A ref-valued key is a relationship type: an inverse name
                // writes the stored attribute with the endpoints flipped,
                // exactly as `SET n.key = m` and `CREATE (n)-[:key]->(m)`.
                if let Value::Ref(to) = v {
                    let (src, kind, tgt) = self.tx.relationship(id, key, to);
                    let kind = kind.to_owned();
                    self.fact(src, &kind, Value::Ref(tgt), Op::Assert)?;
                } else {
                    self.fact(id, key, v, Op::Assert)?;
                }
            }
        }
        Ok(())
    }
    fn delete(&mut self, name: &str, detach: bool, row: &Row) -> Result<()> {
        self.step()?;
        if row.get(name) == Some(&Datum::Null) {
            return Ok(());
        }
        let id = reference(row.get(name))?;
        if let Some(edge) = id.as_edge() {
            if detach {
                return Err(invalid("DETACH DELETE applies only to nodes"));
            }
            let (src, attr, tgt) = self
                .tx
                .edge(edge)
                .ok_or_else(|| invalid("unknown relationship"))?;
            self.fact(src, &attr, Value::Ref(tgt), Op::Retract)?;
        } else {
            let facts = self
                .tx
                .delete_facts(
                    id,
                    self.tick,
                    detach,
                    self.stager.remaining_operations(),
                    self.stager.read_meter(),
                )
                .map_err(|e| match e {
                    kala_core::Error::WorkInterrupted {
                        reason: kala_core::WorkInterruptReason::Limit,
                    } => WriteError::Stage(native::WriteError {
                        operation: None,
                        cause: self.stager.read_limit_failure(),
                    }),
                    e => e.into(),
                })?;
            for (s, k, v) in facts {
                self.fact(s, &k, v, Op::Retract)?;
            }
            self.step()?;
            self.stager.retire_node(self.tx, id, self.tick)?;
        }
        Ok(())
    }
}
fn reference(value: Option<&Datum>) -> Result<EntityId> {
    match value {
        Some(Datum::Value(Value::Ref(e))) => Ok(*e),
        _ => Err(invalid("write requires a bound node or relationship")),
    }
}
fn value_bytes(v: &Value) -> usize {
    std::mem::size_of::<Datum>()
        + match v {
            Value::Str(s) => s.len(),
            _ => 0,
        }
}
fn datum_bytes(d: &Datum) -> usize {
    fn size(d: &Datum, depth: usize) -> usize {
        if depth >= crate::MAX_DEPTH {
            return usize::MAX;
        }
        match d {
            Datum::Value(v) => value_bytes(v),
            Datum::List(xs) => xs.iter().fold(std::mem::size_of::<Datum>(), |n, d| {
                n.saturating_add(size(d, depth + 1))
            }),
            Datum::Path(p) => std::mem::size_of::<Datum>() + p.nodes().len() * 24,
            _ => std::mem::size_of::<Datum>(),
        }
    }
    size(d, 0)
}
fn values(d: Datum) -> Result<Vec<Value>> {
    match d {
        Datum::Null => Ok(vec![]),
        Datum::Value(v) => Ok(vec![v]),
        Datum::List(xs) => xs
            .into_iter()
            .map(|x| {
                if let Datum::Value(v) = x {
                    Ok(v)
                } else {
                    Err(invalid("property lists must contain stored scalar values"))
                }
            })
            .collect(),
        _ => Err(invalid("property requires a stored value or list")),
    }
}

/// Execute one statement on the native transaction path.
pub fn execute(
    world: &mut World,
    stmt: &WriteStatement,
    params: &dyn ParameterInput,
    options: RunOptions<'_>,
) -> Result<WriteReport> {
    execute_in(world, stmt, params, options, Concurrency::default())
}

/// Execute using the caller's concurrency policy. Reads and writes share
/// the snapshot acquired by begin, including a catch-up to another writer.
pub fn execute_in(
    world: &mut World,
    stmt: &WriteStatement,
    params: &dyn ParameterInput,
    options: RunOptions<'_>,
    mode: Concurrency,
) -> Result<WriteReport> {
    let mut tx = world.begin();
    tx.set_concurrency(mode);
    if let Some(at) = options.deadline {
        tx.set_deadline(at);
    }
    let input = prepare(tx.base_world(), stmt, params, options)?;
    let staged = stage(&mut tx, stmt, input, params)?.staged;
    Ok(native::commit(tx, staged)?)
}

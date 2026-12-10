//! Compile the reading part and materialize the snapshot input for staging.

use super::{MAX_WRITE_ROWS, MissingTick, Result, RowOrigin, WriteError, invalid};
use crate::{
    CypherError,
    ast::{Assignment, Item, WriteStatement},
};
use kala_core::{Tick, Txn, Value, World, write::stage as native};
use kala_query::{
    Datum, Expr, ParamKind, ParameterInput, ParameterValue, Prepared, QueryError, ResultSet,
    RunOptions, Term,
};
use std::collections::BTreeMap;

/// A snapshot's complete input. Its plan supplies dependency keys even when
/// its result is empty.
pub struct WriteInput<'a> {
    pub prepared: Prepared,
    reads: kala_query::reads::Reads,
    defined_names: Vec<bool>,
    depends_on_snapshot: bool,
    read_version: kala_core::TxId,
    pub(super) result: ResultSet,
    pub(super) property_columns: BTreeMap<(String, String), usize>,
    pub(super) row_ticks: Vec<Option<Tick>>,
    pub(super) options: RunOptions<'a>,
    pub(super) bytes: usize,
    pub(super) steps: u64,
}

impl WriteInput<'_> {
    /// Snapshot dependencies for a server that opens a writable handle lazily.
    /// Staging also records them, so all callers get optimistic validation.
    pub fn reads(&self) -> &kala_query::reads::Reads {
        &self.reads
    }

    /// The limits staging runs under, when they differ from those the
    /// reading part ran under (an adapter that gave the reading part a
    /// smaller step budget than the statement as a whole). What the reading
    /// part used still counts against them.
    pub fn with_stage_limits(mut self, limits: kala_query::Limits) -> Self {
        self.options.limits = limits;
        self
    }

    pub(super) fn note_reads(&self, tx: &mut Txn<'_>) -> Result<()> {
        if !self.depends_on_snapshot {
            return Ok(());
        }
        if tx.snapshot_tx() < self.read_version {
            return Err(invalid(
                "write input was read on a newer snapshot than this transaction",
            ));
        }
        let moved = tx.snapshot_tx() != self.read_version;
        if !tx.schema_changes().is_empty()
            || (moved && self.defined_names != self.reads.defined_names(tx.base_world()))
        {
            tx.note_read_all();
        } else {
            self.reads.note(tx);
        }
        tx.set_read_version(self.read_version);
        Ok(())
    }
}

/// A statement compiled against one snapshot: the reading part's plan, the
/// property cells the write clauses read from it, and the kind each
/// parameter must have. An adapter converts its parameters with
/// [`CompiledWrite::parameter_kinds`] before [`run`], so a handle given for a
/// ref-typed position of the reading part resolves exactly as in a read query.
pub struct CompiledWrite {
    prepared: Prepared,
    property_columns: BTreeMap<(String, String), usize>,
    kinds: Vec<(String, kala_query::ParamKind)>,
}

impl CompiledWrite {
    /// Every parameter in order of first appearance. The reading pipeline
    /// determines its kind, except a write-only value is a scalar (or NULL
    /// or a list) and a bare trailing write tick is an integer or NULL.
    pub fn parameter_kinds(&self) -> &[(String, kala_query::ParamKind)] {
        &self.kinds
    }
}

/// Compile the reading part (a bare write has one empty row) without running it.
pub fn compile(world: &World, stmt: &WriteStatement) -> Result<CompiledWrite> {
    if world.is_system() {
        return Err(native::WriteError {
            operation: None,
            cause: native::Failure::SystemWorld,
        }
        .into());
    }
    let mut read = stmt.read.clone();
    let mut props = BTreeMap::new();
    let bound: std::collections::BTreeSet<_> = read.items.iter().map(|i| i.name.clone()).collect();
    let mut expressions = stmt.write_expressions();
    let mut serial = 0;
    while let Some(e) = expressions.pop() {
        match e {
            Expr::Property { entity, key, .. } if bound.contains(entity) => {
                let pair = (entity.clone(), key.clone());
                if props.contains_key(&pair) {
                    continue;
                }
                loop {
                    serial += 1;
                    let col = format!("\0write-property{serial}");
                    if !bound.contains(&col) {
                        read.items.push(Item {
                            name: col.clone(),
                            expr: e.clone(),
                        });
                        props.insert(pair, props.len());
                        break;
                    }
                }
            }
            Expr::List(xs) => expressions.extend(xs),
            _ => {}
        }
    }
    // Keep an occurrence for a pipeline that exposes no named variables.
    if read.items.is_empty() {
        read.items.push(Item {
            name: String::new(),
            expr: Expr::Value(Value::Bool(true)),
        });
    }
    if let Some(expr) = &stmt.tick {
        // The tick belongs to the input row. Project it on the snapshot so
        // no staged write can influence another row's tick expression.
        let mut name = String::from("\0write-tick");
        while read.items.iter().any(|item| item.name == name) {
            name.push('_');
        }
        read.items.push(Item {
            name,
            expr: expr.clone(),
        });
    }
    let prepared = crate::compile::compile(world, "", &read)?;
    entity_fields_stay_references(world, stmt, &prepared)?;
    let kinds = stmt
        .params
        .iter()
        .map(|name| {
            let inferred = prepared
                .params
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, kind)| kind.clone())
                .unwrap_or(ParamKind::Scalar);
            let kind = if matches!(&stmt.read_tick, Some(Term::Param(p)) if p == name) {
                ParamKind::Tick
            } else if matches!(&stmt.tick, Some(Expr::Param(p)) if p == name) {
                match inferred {
                    ParamKind::Tick => ParamKind::Tick,
                    ParamKind::Scalar | ParamKind::Value(kala_core::ValueType::I64) => {
                        ParamKind::NullableTick
                    }
                    _ => {
                        return Err(WriteError::Syntax(CypherError::new(
                            "",
                            0,
                            crate::ErrorKind::Type,
                            "incompatible parameter uses",
                        )));
                    }
                }
            } else {
                inferred
            };
            Ok((name.clone(), kind))
        })
        .collect::<Result<_>>()?;
    Ok(CompiledWrite {
        prepared,
        property_columns: props,
        kinds,
    })
}

/// A row field the reading part compares with a `ref` attribute arrives as
/// an entity. Refuse a statement that also writes it as plain data (a
/// handle to create, a value of a non-`ref` attribute) instead of guessing
/// which of the two the author meant.
fn entity_fields_stay_references(
    world: &World,
    stmt: &WriteStatement,
    prepared: &Prepared,
) -> Result<()> {
    let entity = |parameter: &str, key: &str| {
        prepared.params.iter().any(|(name, kind)| {
            name == parameter
                && matches!(kind, kala_query::ParamKind::Unwind(fields)
                    if fields.iter().any(|(field, _)| field == key))
        })
    };
    let check = |attribute: &str, value: &Expr<String>| match value {
        Expr::RowField { parameter, key, .. }
            if entity(parameter, key)
                && (attribute == "kala_handle"
                    || world
                        .attribute(attribute)
                        .is_some_and(|def| def.value_type != kala_core::ValueType::Ref)) =>
        {
            Err(WriteError::Syntax(crate::compile::row_field_conflict(
                "", parameter, key,
            )))
        }
        _ => Ok(()),
    };
    for update in &stmt.writes {
        for path in update.paths() {
            for (key, value) in path
                .nodes
                .iter()
                .flat_map(|n| &n.props)
                .chain(path.edges.iter().flat_map(|e| &e.props))
            {
                check(key, value)?;
            }
        }
        for assignment in update.assignments() {
            if let Assignment::Property(_, key, Some(value)) = assignment {
                check(key, value)?;
            }
        }
    }
    Ok(())
}

/// Run a compiled reading part on the snapshot it was compiled against. It is
/// refused, before its answer is built, when more rows than a write statement
/// may take reach the final projection.
pub fn run<'a>(
    world: &World,
    stmt: &WriteStatement,
    compiled: CompiledWrite,
    params: &dyn ParameterInput,
    options: RunOptions<'a>,
) -> Result<WriteInput<'a>> {
    for name in &stmt.params {
        if !params.contains_key(name) {
            return Err(QueryError::MissingParam(name.clone()).into());
        }
    }
    for (name, kind) in compiled.parameter_kinds() {
        if let Some(ParameterValue::Rows(rows)) = params.binding(name) {
            if !matches!(kind, kala_query::ParamKind::Unwind(_)) {
                return Err(invalid(kala_query::MAP_ROW_ACCESS_RULE));
            }
            if rows.len() > MAX_WRITE_ROWS {
                return Err(row_limit());
            }
        }
    }
    let CompiledWrite {
        mut prepared,
        property_columns,
        ..
    } = compiled;
    // A trailing scalar tick historically supplied the read snapshot too.
    // NULL leaves that snapshot at its default. A row expression can only
    // affect writes because its inputs do not exist until after the read.
    if let Some(Expr::Param(name)) = &stmt.tick {
        match params.binding(name) {
            Some(
                ParameterValue::Scalar(Value::I64(t))
                | ParameterValue::Datum(Datum::Value(Value::I64(t))),
            ) => {
                if stmt.read_tick.is_none() {
                    prepared.plan.default_tick = kala_query::TickSource::Const(Tick(*t));
                }
            }
            Some(ParameterValue::Datum(Datum::Null)) => {}
            _ => return Err(tick_parameter_type(name).into()),
        }
    }
    let read_tick = match &stmt.read_tick {
        Some(Term::Const(Value::I64(t))) => Some(Tick(*t)),
        Some(Term::Param(name)) => match params.get(name) {
            Some(Value::I64(t)) => Some(Tick(*t)),
            _ => return Err(tick_parameter_type(name).into()),
        },
        _ => None,
    };
    // The 10,000-row limit is on the rows that reach the write clauses: the
    // run is refused before it builds a larger answer. Intermediate
    // operators keep the caller's own row limit, so a selective MATCH over
    // a type with more nodes than that still works.
    let bounded = options.with_result_rows(
        options
            .result_rows
            .map_or(MAX_WRITE_ROWS, |rows| rows.min(MAX_WRITE_ROWS)),
    );
    let (mut result, usage) = match kala_query::run_with(world, &prepared.plan, params, bounded) {
        Err(QueryError::RowLimit { limit }) if limit == MAX_WRITE_ROWS => {
            return Err(row_limit());
        }
        other => other?,
    };
    if result.rows.len() > MAX_WRITE_ROWS {
        return Err(row_limit());
    }
    let mut row_ticks = Vec::new();
    let mut bytes = usage.peak_bytes;
    if stmt.tick.is_some() {
        bytes = bytes.saturating_add(
            result
                .rows
                .len()
                .saturating_mul(std::mem::size_of::<Option<Tick>>()),
        );
        if bytes > options.limits.max_bytes {
            return Err(QueryError::MemoryBudget {
                limit: options.limits.max_bytes,
            }
            .into());
        }
        row_ticks.reserve_exact(result.rows.len());
        result.columns.pop();
        let origin = RowOrigin::of(stmt, params);
        let columns = &result.columns;
        for (i, row) in result.rows.iter_mut().enumerate() {
            row_ticks.push(match row.pop() {
                Some(Datum::Value(Value::I64(t))) => Some(Tick(t)),
                Some(Datum::Null) => match missing_tick(stmt, params, columns, row) {
                    Some(source) => {
                        let row = origin.row(i, |var| {
                            let column = columns.iter().position(|c| c.0 == var)?;
                            row.get(column)
                        });
                        return Err(WriteError::RowTickMissing { row, source });
                    }
                    None => read_tick,
                },
                _ => {
                    let row = origin.row(i, |var| {
                        let column = columns.iter().position(|c| c.0 == var)?;
                        row.get(column)
                    });
                    let field = match &stmt.tick {
                        Some(Expr::RowField { key, .. }) => Some(key.clone()),
                        _ => None,
                    };
                    return Err(WriteError::RowTick { row, field });
                }
            });
        }
    }
    let reads = kala_query::reads::Reads::plan(&prepared.plan, world);
    let defined_names = reads.defined_names(world);
    Ok(WriteInput {
        prepared,
        reads,
        defined_names,
        depends_on_snapshot: stmt.requires_read(),
        read_version: result.canon.min(world.committed_canon()),
        result,
        property_columns,
        row_ticks,
        options,
        bytes,
        steps: usage.steps,
    })
}

/// Why a row's write tick evaluated to NULL, when that is because it is
/// absent and not because the client wrote NULL. A tick that reaches the
/// write through a WITH alias is an ordinary value by then and is not traced.
fn missing_tick(
    stmt: &WriteStatement,
    params: &dyn ParameterInput,
    columns: &[kala_query::Var],
    row: &[Datum],
) -> Option<MissingTick> {
    let column = |var: &str| row.get(columns.iter().position(|c| c.0 == var)?);
    // `None`: the row is not a map this statement can look into.
    let field = |parameter: &str, var: &str, key: &str| -> Option<Option<&Datum>> {
        let ParameterValue::Rows(rows) = params.binding(parameter)? else {
            return None;
        };
        let Datum::Value(Value::I64(i)) = column(var)? else {
            return None;
        };
        Some(rows.get(usize::try_from(*i).ok()?)?.get(key))
    };
    match stmt.tick.as_ref()? {
        Expr::RowField {
            parameter,
            row: var,
            key,
        } => field(parameter, var, key)?
            .is_none()
            .then(|| MissingTick::Field(key.clone())),
        Expr::ListIndex(list, index) => {
            let Expr::Param(name) = &**list else {
                return None;
            };
            // A NULL list is a NULL the client wrote.
            let ParameterValue::Datum(Datum::List(ticks)) = params.binding(name)? else {
                return None;
            };
            let offset = match &**index {
                Expr::Value(v) => Some(Datum::Value(v.clone())),
                Expr::Param(p) => Some(match params.binding(p)? {
                    ParameterValue::Scalar(v) => Datum::Value(v.clone()),
                    ParameterValue::Datum(d) => d.clone(),
                    ParameterValue::Rows(_) => return None,
                }),
                Expr::Var(var) => Some(column(var)?.clone()),
                Expr::RowField {
                    parameter,
                    row: var,
                    key,
                } => field(parameter, var, key)?.cloned(),
                _ => return None,
            };
            match offset {
                Some(Datum::Value(Value::I64(i)))
                    if kala_query::rows::list_element(ticks, i).is_some() =>
                {
                    None
                }
                Some(Datum::Value(Value::I64(_)) | Datum::Null) | None => {
                    Some(MissingTick::Index(name.clone()))
                }
                // Not an integer: the executor has refused it already.
                Some(_) => None,
            }
        }
        _ => None,
    }
}

fn tick_parameter_type(name: &str) -> QueryError {
    QueryError::ParamType {
        name: name.to_owned(),
        expected: "a tick (a signed 64-bit integer)".into(),
    }
}

fn row_limit() -> WriteError {
    invalid("statement exceeds the 10000-row write limit")
}

/// [`compile`] then [`run`], for a caller whose parameters are already typed.
pub fn prepare<'a>(
    world: &World,
    stmt: &WriteStatement,
    params: &dyn ParameterInput,
    options: RunOptions<'a>,
) -> Result<WriteInput<'a>> {
    let compiled = compile(world, stmt)?;
    run(world, stmt, compiled, params, options)
}

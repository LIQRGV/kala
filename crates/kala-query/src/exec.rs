//! The executor: runs a [`Plan`] against a [`View`] (a pinned canon) through
//! kala-core's public reads only.
//!
//! Relational operators retain a set of complete bindings. The opt-in `Output`
//! operator projects bags or sets, orders and slices; `Row` evaluates nullable
//! expressions and optional reads. Without `Output`, final rows keep the
//! original sorted, duplicate-free semantics. Front-ends select these explicit
//! language-neutral operators.
//!
//! Execution is two passes. `compile` checks the plan statically (attribute
//! names, which variables each operator binds, access feasibility, params)
//! and resolves params to constants; `eval` then reads the indexes. Errors
//! therefore don't depend on the data, except for the types of values bound
//! to variables, which are checked per row.
//!
//! Neither pass recurses: a plan is walked with an explicit stack and run as
//! a flat program, so a deep plan (a long left-deep chain of `Expand`s, from
//! any front-end) costs heap, not native stack. Plans deeper than
//! [`MAX_PLAN_DEPTH`] are refused up front with [`QueryError::Plan`].
//!
//! Limits are enforced as errors, never by truncating: every index key a
//! read examines and every row produced by any operator costs one step, no
//! operator may hold more than `max_rows` rows, and the row sets, scans and
//! strings alive at once may not take more than `max_bytes`.
//!
//! `Fixpoint` and `Rel` run, recursion included, as do `Not`,
//! `Difference`, `Intersect` and `History` (change points at every tick, at
//! the view's canon: one [`View::history`] read per row with the entity
//! bound, else one [`View::history_scan`] per attribute, cached for the
//! query). `During` binds the interval set where a fact holds (at the
//! view's canon, over every tick): one [`View::holds_during`] read per row
//! with the entity and value bound, one [`View::history`] read with only a
//! (forward) entity bound, else the cached `history_scan` grouped by
//! `(entity, value)`, once per query. `Apply` runs the interval-set
//! functions ([`Func`]); every set it or `During` creates is charged to the
//! byte budget by size. `Aggregate` groups its input's rows (a set: one per
//! distinct binding of every variable the input binds) by its group
//! variables and binds one row per group: `count` (bindings), `count-distinct`
//! (values), `sum` (over the bindings; i64 checked, [`QueryError::Overflow`],
//! or IEEE f64, where ±inf is a result and NaN an overflow), `min`/`max`
//! (i64, f64 or string); no input, no rows. It may not appear inside a
//! `Fixpoint`'s rules, which must stay monotone.
//!
//! How rows hold values (shared, interned strings and interval sets) is
//! described in `exec/val.rs`; how a `Fixpoint` compiles and is evaluated
//! semi-naively, in `exec/eval/fixpoint.rs`.
//!
//! [`Func`]: crate::ir::Func

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::AtomicBool;

use kala_core::{Error as CoreError, MeteredView, Tick, TxId, Value, View, WorkMeter, World};

use crate::ParameterInput;
use crate::datum::Datum;
use crate::ir::{CanonSource, Plan, TickSource, Var};

use budget::{Budget, check_cancel, check_deadline};
use compile::{CompileEnv, compile, plan_depth};
use eval::Exec;
use program::{Program, Slots};
use val::{Interner, Val, cmp_real_rows, result_row_bytes, row_bytes, tuple_bytes};

mod agg;
mod budget;
mod compile;
mod error;
mod eval;
mod program;
mod range;
mod val;

pub use error::QueryError;
pub use range::range_is_narrow;

/// The most operators a plan may nest on one root-to-leaf path (the root
/// and the `Unit` leaf included). Deeper plans are refused with
/// [`QueryError::Plan`] before anything runs.
///
/// The executor itself doesn't recurse, so this isn't what keeps it off the
/// native stack; it is a sanity bound for plans no front-end should build
/// (Datalog's 256-pattern limit gives a few hundred), and it keeps such
/// plans away from code that does recurse over [`Op`] (its derived `Clone`,
/// `Debug` and `PartialEq`).
///
/// [`Op`]: crate::ir::Op
pub const MAX_PLAN_DEPTH: usize = 4096;

/// Query parameters by name (without `?`/`$`). Tick params are
/// [`Value::I64`], canon params non-negative [`Value::I64`].
pub type Params = BTreeMap<String, Value>;

/// Resource limits for one query. Exceeding any is an error
/// ([`QueryError::RowLimit`], [`QueryError::StepBudget`],
/// [`QueryError::MemoryBudget`]), never a truncated answer. All three are
/// deterministic: they count work and sizes, never time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The most rows any single operator (intermediate or final) may produce.
    pub max_rows: usize,
    /// The most steps the query may take: one per index key examined by a
    /// kala-core read, one per index read and one per row produced by any
    /// operator, plus about one per 64 bytes (or 4 intervals) compared in
    /// value order (ordering filters, `min`/`max`, sorting the answer).
    pub max_steps: u64,
    /// The most bytes the query may hold at once: its materialized row sets
    /// (a fixed cost per row slot), its scans, the strings it read (each
    /// distinct string once, however many rows share it) and the final
    /// [`ResultSet`] at its real size.
    pub max_bytes: usize,
}

impl Default for Limits {
    /// 100 000 rows, 10 000 000 steps, 256 MiB.
    fn default() -> Limits {
        Limits {
            max_rows: 100_000,
            max_steps: 10_000_000,
            max_bytes: 256 * 1024 * 1024,
        }
    }
}

/// A query's answer.
#[derive(Clone, Debug, PartialEq)]
pub struct ResultSet {
    /// The result columns: the plan's `find` variables, in order.
    pub columns: Vec<Var>,
    /// The rows, one datum per column. Set plans sort and deduplicate; an
    /// `Output` root preserves its requested order and multiplicity.
    pub rows: Vec<Vec<Datum>>,
    /// The resolved default tick (what [`TickSource::Default`] read at).
    pub tick: Tick,
    /// The canon the query read at.
    pub canon: TxId,
    /// Provisional identities formatted by elementId during this execution.
    pub provisional_element_ids: std::collections::HashSet<String>,
}

/// Measured resource usage of a successful run. A batch can deduct these
/// values from its remaining budget without changing [`Limits`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Steps charged by the executor, including index reads.
    pub steps: u64,
    /// Peak charged live memory, including the final answer.
    pub peak_bytes: usize,
}

/// How one [`run_with`] is bounded: its resource limits and, optionally, a
/// caller-owned cancellation flag. The default is [`Limits::default`] and no
/// cancellation.
#[derive(Clone, Copy, Debug, Default)]
pub struct RunOptions<'a> {
    /// The run's resource limits.
    pub limits: Limits,
    /// Set to `true` (from any thread) to stop the run with
    /// [`QueryError::Cancelled`]; `None` runs to the end.
    pub cancel: Option<&'a AtomicBool>,
    /// Stop the run with [`QueryError::Cancelled`] once this moment has
    /// passed; `None` sets no deadline. Checked where the flag is checked
    /// (in kala-core's scans and in the executor), with the clock read only
    /// every few dozen checks, so a deadline needs no watchdog thread and
    /// costs a query next to nothing.
    pub deadline: Option<std::time::Instant>,
    /// Refuse the run with [`QueryError::RowLimit`] (carrying this number)
    /// when more rows than this reach the final projection, before the
    /// answer is built. Unlike [`Limits::max_rows`] it does not bound
    /// intermediate operators: a caller that accepts only so many answer
    /// rows (a write statement's reading part) can still scan and filter
    /// more. `None` sets no such bound.
    pub result_rows: Option<usize>,
}

impl<'a> RunOptions<'a> {
    /// `limits`, with no cancellation.
    pub fn new(limits: Limits) -> RunOptions<'a> {
        RunOptions {
            limits,
            cancel: None,
            deadline: None,
            result_rows: None,
        }
    }

    /// The same options, refusing an answer of more than `rows` rows.
    pub fn with_result_rows(self, rows: usize) -> RunOptions<'a> {
        RunOptions {
            result_rows: Some(rows),
            ..self
        }
    }

    /// The same options, stopping once `deadline` has passed.
    pub fn with_deadline(self, deadline: std::time::Instant) -> RunOptions<'a> {
        RunOptions {
            deadline: Some(deadline),
            ..self
        }
    }

    /// The same options, stopping once `cancel` is set.
    pub fn with_cancel(self, cancel: &'a AtomicBool) -> RunOptions<'a> {
        RunOptions {
            cancel: Some(cancel),
            ..self
        }
    }
}

/// Resolves `plan.canon` against `world` (a canon past the latest is the
/// latest), runs the plan there and reports the resources it consumed.
/// `params` is a scalar [`Params`] map or nullable/list
/// [`QueryParams`](crate::QueryParams). Batches conservatively sum each
/// run's peak memory, even though runs execute sequentially.
pub fn run_with(
    world: &World,
    plan: &Plan,
    params: &dyn ParameterInput,
    options: RunOptions<'_>,
) -> Result<(ResultSet, Usage), QueryError> {
    let never = AtomicBool::new(false);
    let request = Request {
        world,
        plan,
        params,
        limits: &options.limits,
        cancel: options.cancel.unwrap_or(&never),
        deadline: options.deadline,
        result_rows: options.result_rows,
    };
    check_cancel(request.cancel)?;
    check_deadline(request.deadline)?;
    let canon = request.canon()?;
    request.execute_on(&world.at_canon(canon))
}

/// [`run_with`] under `limits` alone (no cancellation), returning only the
/// answer.
pub fn run(
    world: &World,
    plan: &Plan,
    params: &dyn ParameterInput,
    limits: &Limits,
) -> Result<ResultSet, QueryError> {
    run_with(world, plan, params, RunOptions::new(*limits)).map(|(rows, _)| rows)
}

/// Runs `plan` on `view`. `plan.canon` is ignored: the view is already
/// pinned. The default tick is resolved once ([`View::latest_tick`] at most
/// once).
pub fn execute(
    view: &View,
    plan: &Plan,
    params: &dyn ParameterInput,
    limits: &Limits,
) -> Result<ResultSet, QueryError> {
    let request = Request {
        world: view.world(),
        plan,
        params,
        limits,
        cancel: &AtomicBool::new(false),
        deadline: None,
        result_rows: None,
    };
    request.execute_on(view).map(|(rows, _)| rows)
}

/// One execution's inputs: what every phase of a run reads.
struct Request<'a> {
    world: &'a World,
    plan: &'a Plan,
    params: &'a dyn ParameterInput,
    limits: &'a Limits,
    cancel: &'a AtomicBool,
    deadline: Option<std::time::Instant>,
    result_rows: Option<usize>,
}

impl Request<'_> {
    /// The canon the plan reads: `plan.canon` resolved, never past the
    /// world's latest.
    fn canon(&self) -> Result<TxId, QueryError> {
        let latest = self.world.latest_tx();
        let canon = match &self.plan.canon {
            CanonSource::Latest => return Ok(latest),
            CanonSource::Const(n) => TxId(*n),
            CanonSource::Param(name) => match self.params.scalar(name)? {
                Value::I64(n) if *n >= 0 => TxId(n.unsigned_abs()),
                _ => {
                    return Err(QueryError::ParamType {
                        name: name.clone(),
                        expected: "non-negative i64".into(),
                    });
                }
            },
        };
        Ok(canon.min(self.world.committed_canon()))
    }

    /// Runs the plan on `view` under a meter bounded by the step budget,
    /// reporting an interrupted kala-core read as the budget or the
    /// cancellation that stopped it.
    fn execute_on(&self, view: &View) -> Result<(ResultSet, Usage), QueryError> {
        let meter = WorkMeter::bounded(self.limits.max_steps, Some(self.cancel))
            .with_deadline(self.deadline);
        self.execute_inner(view, &meter)
            .map_err(|error| match error {
                QueryError::Core(CoreError::WorkInterrupted { reason }) => match reason {
                    kala_core::WorkInterruptReason::Limit => QueryError::StepBudget {
                        limit: self.limits.max_steps,
                    },
                    kala_core::WorkInterruptReason::Stopped => QueryError::Cancelled,
                },
                other => other,
            })
    }

    fn execute_inner(
        &self,
        view: &View,
        meter: &WorkMeter,
    ) -> Result<(ResultSet, Usage), QueryError> {
        let plan = self.plan;
        check_cancel(self.cancel)?;
        self.check_plan()?;
        // Every read below goes through the metered view, so its index work is
        // charged to the step budget (after each kala-core call).
        let view = &view.metered(meter);
        let default_tick = self.default_tick(view)?;
        let mut slots = Slots::default();
        // Plan constants are interned first, uncharged; the rest of the query's
        // strings and interval sets join the same table.
        let mut interner = Interner::default();
        let (root, output) = match &plan.root {
            crate::Op::Output { input, spec } => (input.as_ref(), Some(spec)),
            root => (root, None),
        };
        let mut budget = Budget::new(self.cancel, *self.limits);
        budget.deadline = self.deadline;
        let env = CompileEnv {
            world: self.world,
            canon: view.canon(),
            params: self.params,
            default_tick,
        };
        let prog = compile(root, env, &mut slots, &mut interner, &mut budget)?;
        let find = self.find_slots(output, &slots, &prog)?;
        let width = slots.len();
        budget.row_bytes = row_bytes(width);
        let mut ex = Exec::new(self.world, view, meter, width, budget, interner, &prog.rels);
        // Charge the historical lookup used to resolve the default tick.
        ex.charge_index_work()?;
        let rows = ex.eval(&prog.steps)?;
        if let Some(limit) = self.result_rows
            && rows.len() > limit
        {
            return Err(QueryError::RowLimit { limit });
        }
        let rows = match output {
            Some(spec) => output_rows(&rows, &find, spec, &slots, self.params, &mut ex.budget)?,
            None => set_rows(&rows, &find, &mut ex.budget)?,
        };
        check_cancel(self.cancel)?;
        check_deadline(self.deadline)?;
        Ok((
            ResultSet {
                columns: plan.find.clone(),
                rows,
                tick: default_tick,
                canon: view.canon(),
                provisional_element_ids: ex.provisional_element_ids,
            },
            Usage {
                steps: ex.budget.steps,
                peak_bytes: ex.budget.peak_bytes,
            },
        ))
    }

    /// The checks that need no read: the plan's depth, then that every
    /// declared parameter was supplied.
    fn check_plan(&self) -> Result<(), QueryError> {
        let depth = plan_depth(&self.plan.root);
        if depth > MAX_PLAN_DEPTH {
            return Err(QueryError::Plan(format!(
                "plan too deep: {depth} nested operators, at most {MAX_PLAN_DEPTH}"
            )));
        }
        for name in &self.plan.params {
            if !self.params.contains_key(name) {
                return Err(QueryError::MissingParam(name.clone()));
            }
        }
        Ok(())
    }

    /// What [`TickSource::Default`] reads at: the plan's default tick,
    /// resolved once.
    fn default_tick(&self, view: &MeteredView) -> Result<Tick, QueryError> {
        match &self.plan.default_tick {
            TickSource::Default => Ok(view.latest_tick()?),
            TickSource::Const(t) => Ok(*t),
            TickSource::Param(name) => tick_param(self.params, name),
            TickSource::Var(v) => Err(QueryError::Plan(format!(
                "the default tick can't be a variable (?{})",
                v.0
            ))),
        }
    }

    /// The slots of the result columns (an `Output` root's, else the plan's
    /// `find`), each of which the compiled root must bind.
    fn find_slots(
        &self,
        output: Option<&crate::OutputSpec>,
        slots: &Slots,
        prog: &Program,
    ) -> Result<Vec<usize>, QueryError> {
        let plan = self.plan;
        let mut find = Vec::with_capacity(plan.find.len());
        for v in output.map_or(&plan.find, |spec| &spec.vars) {
            match slots.get(v) {
                Some(s) if prog.bound.contains(&s) => find.push(s),
                _ => {
                    return Err(QueryError::Plan(format!(
                        "find variable ?{} is not bound by the plan (its root is {})",
                        v.0,
                        plan.root.name()
                    )));
                }
            }
        }
        Ok(find)
    }
}

/// A set plan's answer: the `find` slots of `rows`, deduplicated and sorted
/// in value order, the result charged at its real size.
fn set_rows(
    rows: &BTreeSet<val::Row>,
    find: &[usize],
    budget: &mut Budget,
) -> Result<Vec<Vec<Datum>>, QueryError> {
    let mut out = BTreeSet::new();
    for row in rows {
        let r: Vec<Val> = find
            .iter()
            .map(|&s| row[s].clone().expect("checked find binding"))
            .collect();
        out.insert(r);
    }
    let result_bytes = out.iter().map(|r| result_row_bytes(r)).sum();
    budget.charge_bytes(result_bytes)?;
    let out: Vec<Vec<Val>> = out.into_iter().collect();
    let order = sort_real(&out, budget)?;
    Ok(order
        .into_iter()
        .map(|i| out[i].iter().map(Val::to_datum).collect())
        .collect())
}

/// The order of `rows` (their indices) ascending by [`cmp_real_rows`]: a
/// stable bottom-up merge sort whose comparisons are charged to `budget` as
/// they happen, so a sort of many long values stops at the step budget
/// instead of finishing first. Deterministic: the comparisons made depend
/// only on the rows.
fn sort_real(rows: &[Vec<Val>], budget: &mut Budget) -> Result<Vec<usize>, QueryError> {
    let n = rows.len();
    let mut a: Vec<usize> = (0..n).collect();
    let mut b = vec![0; n];
    let mut width = 1;
    while width < n {
        let mut lo = 0;
        while lo < n {
            let mid = lo.saturating_add(width).min(n);
            let hi = lo.saturating_add(width.saturating_mul(2)).min(n);
            let (mut i, mut j, mut k) = (lo, mid, lo);
            while i < mid && j < hi {
                let ord = cmp_real_rows(&rows[a[i]], &rows[a[j]], &mut budget.cmp);
                budget.charge_cmp()?;
                if ord.is_le() {
                    b[k] = a[i];
                    i += 1;
                } else {
                    b[k] = a[j];
                    j += 1;
                }
                k += 1;
            }
            b[k..k + (mid - i)].copy_from_slice(&a[i..mid]);
            k += mid - i;
            b[k..hi].copy_from_slice(&a[j..hi]);
            lo = hi;
        }
        std::mem::swap(&mut a, &mut b);
        width = width.saturating_mul(2);
    }
    Ok(a)
}

fn tick_param(params: &dyn ParameterInput, name: &str) -> Result<Tick, QueryError> {
    match params.scalar(name)? {
        Value::I64(n) => Ok(Tick(*n)),
        _ => Err(QueryError::ParamType {
            name: name.to_owned(),
            expected: "i64".into(),
        }),
    }
}

#[cfg(test)]
mod scan_meter_tests;

fn count_term(
    term: Option<&crate::Term>,
    params: &dyn ParameterInput,
    default: usize,
) -> Result<usize, QueryError> {
    let Some(term) = term else { return Ok(default) };
    let value = match term {
        crate::Term::Const(v) => v,
        crate::Term::Param(p) => params.scalar(p)?,
        _ => {
            return Err(QueryError::Plan(
                "pagination needs an integer literal or parameter".into(),
            ));
        }
    };
    match value {
        Value::I64(n) if *n >= 0 => Ok(usize::try_from(*n).unwrap_or(usize::MAX)),
        _ => Err(QueryError::TypeMismatch(
            "pagination needs a non-negative integer".into(),
        )),
    }
}
fn output_rows(
    rows: &BTreeSet<val::Row>,
    find: &[usize],
    spec: &crate::OutputSpec,
    slots: &Slots,
    params: &dyn ParameterInput,
    budget: &mut Budget,
) -> Result<Vec<Vec<Datum>>, QueryError> {
    let skip = count_term(spec.skip.as_ref(), params, 0)?;
    let limit = count_term(spec.limit.as_ref(), params, usize::MAX)?;
    let keys = spec
        .order
        .iter()
        .map(|(v, desc)| {
            slots
                .get(v)
                .map(|s| (s, *desc))
                .ok_or_else(|| QueryError::Plan("unbound order key".into()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen = HashSet::new();
    let key_bytes = val::index_entry_bytes(find.len());
    let mut seen_bytes = 0usize;
    let mut out = Vec::new();
    let mut orders = Vec::new();
    for row in rows {
        budget.step(1)?;
        budget.charge_bytes(tuple_bytes(find.len()))?;
        let value: Vec<_> = find
            .iter()
            .map(|&s| row[s].clone().expect("checked find binding"))
            .collect();
        if spec.distinct {
            // The hash key and projected output retain separate tuples.
            budget.charge_bytes(key_bytes)?;
            if !seen.insert(value.clone()) {
                budget.release_bytes(key_bytes.saturating_add(tuple_bytes(find.len())));
                continue;
            }
            seen_bytes = seen_bytes.saturating_add(key_bytes);
        }
        budget.charge_bytes(result_row_bytes(&value).saturating_add(tuple_bytes(keys.len())))?;
        orders.push(
            keys.iter()
                .map(|&(s, _)| {
                    row[s]
                        .clone()
                        .ok_or_else(|| QueryError::Plan("unbound order key".into()))
                })
                .collect::<Result<Vec<_>, _>>()?,
        );
        out.push(value);
    }
    drop(seen);
    budget.release_bytes(seen_bytes);
    let order = sort_by(out.len(), budget, |a, b, budget| {
        for (k, (_, desc)) in keys.iter().enumerate() {
            // Charge list traversal as well as string comparison prefixes.
            budget.step(
                (result_row_bytes(std::slice::from_ref(&orders[a][k]))
                    .saturating_add(result_row_bytes(std::slice::from_ref(&orders[b][k])))
                    / 64) as u64,
            )?;
            let cmp = eval::order(&orders[a][k], &orders[b][k], &mut budget.cmp);
            budget.charge_cmp()?;
            if !cmp.is_eq() {
                return Ok(if *desc { cmp.reverse() } else { cmp });
            }
        }
        Ok(std::cmp::Ordering::Equal)
    })?;
    Ok(order
        .into_iter()
        .skip(skip)
        .take(limit)
        .map(|i| out[i].iter().map(Val::to_datum).collect())
        .collect())
}
fn sort_values(values: &[Val], budget: &mut Budget) -> Result<Vec<usize>, QueryError> {
    sort_by(values.len(), budget, |a, b, budget| {
        let cmp = val::cmp_real(&values[a], &values[b], &mut budget.cmp);
        budget.charge_cmp()?;
        Ok(cmp)
    })
}
/// Fallible stable merge sort: temporary indices are charged before allocation,
/// and every comparison checks cancellation and the work budget.
fn sort_by(
    n: usize,
    budget: &mut Budget,
    mut compare: impl FnMut(usize, usize, &mut Budget) -> Result<std::cmp::Ordering, QueryError>,
) -> Result<Vec<usize>, QueryError> {
    budget.charge_bytes(n.saturating_mul(2 * std::mem::size_of::<usize>()))?;
    let mut a: Vec<_> = (0..n).collect();
    let mut b = vec![0; n];
    let mut width: usize = 1;
    while width < n {
        let mut lo = 0;
        while lo < n {
            let mid = lo.saturating_add(width).min(n);
            let hi = mid.saturating_add(width).min(n);
            let (mut i, mut j, mut k) = (lo, mid, lo);
            while i < mid && j < hi {
                budget.step(1)?;
                if compare(a[i], a[j], budget)?.is_le() {
                    b[k] = a[i];
                    i += 1;
                } else {
                    b[k] = a[j];
                    j += 1;
                }
                k += 1;
            }
            b[k..k + mid - i].copy_from_slice(&a[i..mid]);
            k += mid - i;
            b[k..hi].copy_from_slice(&a[j..hi]);
            lo = hi;
        }
        std::mem::swap(&mut a, &mut b);
        width = width.saturating_mul(2);
    }
    budget.release_bytes(n.saturating_mul(std::mem::size_of::<usize>()));
    Ok(a)
}

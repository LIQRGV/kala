//! Build transaction reports and render the CLI's text and JSON output.

use crate::cmd::{
    query::{row_text, table_at_ticks},
    schema,
};
use crate::{error::Conflicted, escape, names, out};
use kala_core::World;
use kala_lang::write::{StatementError, WriteReport};
use serde::Serialize;
use std::fmt::Write as _;

#[derive(Serialize)]
struct Operation {
    position: usize,
    kind: &'static str,
    tick: i64,
    /// The precision stored; `null` for a no-op, which stores nothing (a
    /// precision change on a held fact needs `:correct`).
    precision: Option<&'static str>,
    changed: usize,
    declared: usize,
    entries: Vec<u64>,
    entity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    created: Option<bool>,
    #[serde(skip)]
    handle: Option<String>,
}
#[derive(Serialize)]
struct TickSummary {
    tick_min: i64,
    tick_max: i64,
    tick_count: usize,
}
#[derive(Serialize)]
struct Warnings {
    introduced: Vec<String>,
    resolved: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    introduced_omitted: u128,
    #[serde(skip_serializing_if = "is_zero")]
    resolved_omitted: u128,
}
/// The latest tick another writer moved while the transaction ran.
#[derive(Serialize)]
struct TickMoved {
    /// The latest tick the transaction began with: where its tick-less
    /// writes are.
    from: i64,
    /// The latest tick it was committed over.
    to: i64,
    #[serde(skip)]
    line: String,
}
#[derive(Serialize)]
pub(super) struct Returned {
    columns: Vec<String>,
    rows: Vec<Vec<out::JValue>>,
}

impl Returned {
    pub(super) fn at_ticks(
        world: &World,
        result: &kala_query::ResultSet,
        ticks: &[kala_core::Tick],
    ) -> Self {
        let (columns, rows) = table_at_ticks(world, result, ticks);
        Self { columns, rows }
    }
}

#[derive(Serialize)]
pub struct Report {
    pub(super) form: usize,
    /// What the text output calls one input item: a Datalog "form" or a
    /// Cypher "statement". The JSON field stays `form` for both.
    #[serde(skip)]
    item: &'static str,
    pub(super) dry_run: bool,
    /// The committed transaction; `null` when the form changed nothing, so
    /// nothing was appended.
    pub(super) tx: Option<u64>,
    changed: usize,
    declared: usize,
    entries: Vec<u64>,
    edges: Vec<String>,
    ops: Vec<Operation>,
    #[serde(flatten)]
    ticks: Option<TickSummary>,
    warnings: Warnings,
    /// Present only when another writer's commit moved the world's latest
    /// tick while this transaction ran (its tick-less writes stayed on the
    /// tick it began with).
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_tick_moved: Option<TickMoved>,
    schema: Vec<serde_json::Value>,
    #[serde(skip)]
    schema_text: Vec<String>,
    #[serde(flatten)]
    returned: Option<Returned>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) return_error: Option<String>,
}

fn is_zero(n: &u128) -> bool {
    *n == 0
}

/// The JSON document `kala transact --json` prints on stdout for a form
/// refused by a conflict (the message also goes to stderr, like every
/// error): which form to run again, and what was invalidated.
pub(super) fn conflict_json(form: usize, prior: usize, conflict: &Conflicted) -> String {
    out::to_json(&serde_json::json!({
        "form": form,
        "error": "conflict",
        "key": conflict.key,
        "op": conflict.op.map(|(position, _)| position),
        "kind": conflict.op.map(|(_, kind)| kind),
        "applied": conflict.applied,
        "prior_forms_committed": prior,
        "message": conflict.message,
    }))
}

/// The report of a committed form: each op gets the entries it stored and
/// the entity it created.
///
/// If other writers committed while the form ran, the commit renumbered
/// what the form had allocated provisionally; the report holds only the
/// committed IDs (`result.ops` and `result.edges` are final, and `w` is
/// the committed world they are formatted against), plus the warning that
/// the latest tick moved, when it did.
pub(super) fn committed_report(w: &World, result: WriteReport) -> Report {
    let ops = result
        .ops
        .iter()
        .map(|op| Operation {
            position: op.position,
            kind: op.kind,
            tick: op.tick.0,
            precision: op.precision.map(out::precision_str),
            changed: op.changed,
            declared: op.declared,
            entries: op.entries.iter().map(|e| e.0).collect(),
            entity: op.entity.map(|e| w.format_id(e)),
            created: op.created,
            handle: op
                .created
                .and_then(|_| op.entity.and_then(|e| w.handle_of(e).map(str::to_owned))),
        })
        .collect();
    let overlap_lines = |overlaps: &[_]| -> Vec<String> {
        overlaps.iter().map(|o| names::overlap_line(w, o)).collect()
    };
    Report {
        form: 1,
        item: "form",
        dry_run: false,
        returned: None,
        return_error: None,
        tx: result.tx.map(|tx| tx.0),
        schema: result.schema.iter().map(schema::change_json).collect(),
        schema_text: result.schema.iter().map(schema::change_text).collect(),
        changed: result.changed,
        declared: result.declared,
        entries: result.entries.iter().map(|e| e.0).collect(),
        edges: result
            .edges
            .iter()
            .map(|e| w.format_id((*e).into()))
            .collect(),
        ops,
        ticks: None,
        warnings: Warnings {
            introduced: overlap_lines(&result.warnings.introduced),
            resolved: overlap_lines(&result.warnings.resolved),
            introduced_omitted: result.warnings.introduced_omitted,
            resolved_omitted: result.warnings.resolved_omitted,
        },
        latest_tick_moved: result.latest_tick_moved.map(|moved| TickMoved {
            from: moved.from.0,
            to: moved.to.0,
            line: moved.to_string(),
        }),
    }
}

pub(super) fn statement_report(
    world: &World,
    written: WriteReport,
    returned: Result<Option<Returned>, StatementError>,
) -> Report {
    // A Cypher CREATE names its handle as MERGE does (a Datalog `:create`
    // report keeps its shape).
    let handles: Vec<_> = written
        .ops
        .iter()
        .map(|op| {
            op.entity
                .and_then(|e| world.handle_of(e).map(str::to_owned))
        })
        .collect();
    let mut report = committed_report(world, written);
    report.item = "statement";
    if let (Some(lo), Some(hi)) = (
        report.ops.iter().map(|op| op.tick).min(),
        report.ops.iter().map(|op| op.tick).max(),
    ) {
        report.ticks = Some(TickSummary {
            tick_min: lo,
            tick_max: hi,
            tick_count: report.ops.len(),
        });
    }
    for (op, handle) in report.ops.iter_mut().zip(handles) {
        op.handle = handle;
    }
    match returned {
        Ok(rows) => report.returned = rows,
        // Save the write report even when a bounded post-commit read fails.
        Err(e) => report.return_error = Some(e.to_string()),
    }
    report
}

fn counts(changed: usize, declared: usize) -> String {
    let mut text = format!("{changed} changed");
    if declared > 0 {
        let _ = write!(text, ", {declared} declared");
    }
    text
}

pub fn render(report: &Report, json: bool) -> String {
    if json {
        return out::to_json(report);
    }
    let mut s = match report.tx {
        Some(tx) => format!(
            "{} {}: {}tx#{tx}: {}\n",
            report.item,
            report.form,
            if report.dry_run {
                "dry-run "
            } else {
                "committed "
            },
            counts(report.changed, report.declared)
        ),
        None => format!(
            "{} {}: {}: 0 changed\n",
            report.item,
            report.form,
            if report.dry_run {
                "dry-run, nothing to commit"
            } else {
                "nothing committed"
            }
        ),
    };
    if let Some(ticks) = &report.ticks
        && ticks.tick_min != ticks.tick_max
    {
        let _ = writeln!(
            s,
            "  {} operations at ticks {} through {}",
            ticks.tick_count, ticks.tick_min, ticks.tick_max
        );
    }
    for change in &report.schema_text {
        let _ = writeln!(s, "  {change}");
    }
    for op in &report.ops {
        let _ = write!(s, "  op {} (:{}): tick {}", op.position, op.kind, op.tick);
        if let Some(p) = op.precision.filter(|p| *p != "exact") {
            let _ = write!(s, " ({p})");
        }
        let _ = write!(s, ", {}", counts(op.changed, op.declared));
        if let Some(e) = &op.entity {
            let verb = if op.created == Some(false) {
                "exists"
            } else {
                "created"
            };
            let _ = write!(s, ", {verb} {e}");
            if let Some(handle) = &op.handle {
                let _ = write!(s, " {}", escape::label(handle));
            }
        }
        for id in &op.entries {
            let _ = write!(s, ", entry#{id}");
        }
        s.push('\n');
    }
    for e in &report.edges {
        let _ = writeln!(s, "  new {e}");
    }
    if let Some(moved) = &report.latest_tick_moved {
        let _ = writeln!(s, "warning: {}", moved.line);
    }
    for o in &report.warnings.introduced {
        let _ = writeln!(s, "warning: {o}");
    }
    if report.warnings.introduced_omitted > 0 {
        let _ = writeln!(
            s,
            "… and {} more overlap warnings (run kala doctor to list them)",
            report.warnings.introduced_omitted
        );
    }
    for o in &report.warnings.resolved {
        let _ = writeln!(s, "resolved warning: {o}");
    }
    // Doctor lists current overlaps only; resolved ones no longer exist, so
    // this line has no doctor hint.
    if report.warnings.resolved_omitted > 0 {
        let _ = writeln!(
            s,
            "… and {} more resolved overlap warnings",
            report.warnings.resolved_omitted
        );
    }
    if let Some(result) = &report.returned {
        let columns: Vec<_> = result
            .columns
            .iter()
            .map(|name| escape::value(name))
            .collect();
        let _ = writeln!(s, "  {}", columns.join("  "));
        if result.rows.is_empty() {
            s.push_str("  (no rows)\n");
        }
        for row in &result.rows {
            let _ = writeln!(s, "  {}", row_text(row));
        }
    }
    s
}

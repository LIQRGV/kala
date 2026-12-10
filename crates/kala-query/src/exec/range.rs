//! Narrow value ranges: a comparison against a constant, placed right after
//! the attribute scan that binds its variable, becomes bounds on a value
//! index read. The plan is unchanged and the comparison still runs, so the
//! bounds only skip pairs the comparison would reject.

use std::ops::Bound;

use kala_core::{Tick, TxId, Value, ValueType, View, WorkMeter, World};

use crate::ir::{Access, CmpOp};

use super::program::{Attr, Pos, Step};
use super::val::{Val, ValKind};

/// The most index keys a planning probe examines.
const PROBE_KEYS: usize = 64;

/// Bounds on the value an [`Access::Scan`] read binds.
#[derive(Debug)]
pub(super) struct ValueRange {
    /// Names this range in the executor's per-query cache.
    pub(super) id: usize,
    pub(super) lower: Bound<Val>,
    pub(super) upper: Bound<Val>,
    /// Whether the planning probe found the range narrow. A broad bound is
    /// kept so a later comparison on the other side can close the range.
    pub(super) narrow: bool,
}

/// Whether the values of `attr` between the bounds can be listed within a
/// small budget: a quarter of `population`, at most [`PROBE_KEYS`] keys. A
/// range that exhausts it is broad, and a scan serves it better.
pub fn range_is_narrow(
    view: &View<'_>,
    attr: &str,
    lower: Bound<&Value>,
    upper: Bound<&Value>,
    population: usize,
) -> bool {
    let meter = WorkMeter::bounded((population / 4).min(PROBE_KEYS) as u64, None);
    view.metered(&meter)
        .visit_range_holders(attr, lower, upper, Tick(i64::MAX), |_| {
            Ok::<(), kala_core::Error>(())
        })
        .is_ok()
}

/// The bound a comparison `value op constant` puts on the value.
fn bound_of(op: CmpOp, constant: &Val) -> Option<(Bound<Val>, Bound<Val>)> {
    let c = || constant.clone();
    Some(match op {
        CmpOp::Lt => (Bound::Unbounded, Bound::Excluded(c())),
        CmpOp::Le => (Bound::Unbounded, Bound::Included(c())),
        CmpOp::Gt => (Bound::Excluded(c()), Bound::Unbounded),
        CmpOp::Ge => (Bound::Included(c()), Bound::Unbounded),
        _ => return None,
    })
}

/// `op` with its operands swapped.
fn flipped(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
        other => other,
    }
}

/// Whether index key order agrees with the comparison for this constant.
/// NaN is unordered and the two zeros compare equal but encode apart.
fn key_ordered(constant: &Val, attr: &Attr) -> bool {
    constant.kind() == ValKind::Value(attr.value_type)
        && !matches!(constant, Val::F64(x) if x.is_nan() || *x == 0.0)
}

/// Whether the value index can serve this scan's values.
fn seekable(attr: &Attr) -> bool {
    attr.indexed && !attr.inverse && attr.value_type != ValueType::Ref
}

/// If the last step is a comparison of a variable against a constant and
/// the steps before it (comparisons only) lead back to the scan binding
/// that variable, gives the scan the comparison's bound and notes whether
/// the resulting range is narrow.
pub(super) fn narrow_scan(steps: &mut [Step], world: &World, canon: TxId, next_id: &mut usize) {
    let Some((Step::Filter { op, left, right }, before)) = steps.split_last_mut() else {
        return;
    };
    let (slot, op, constant) = match (&*left, &*right) {
        (Pos::Bound(s), Pos::Const(c)) => (*s, *op, c),
        (Pos::Const(c), Pos::Bound(s)) => (*s, flipped(*op), c),
        _ => return,
    };
    let Some((lower, upper)) = bound_of(op, constant) else {
        return;
    };
    for step in before.iter_mut().rev() {
        match step {
            Step::Filter { .. } => continue,
            Step::Expand {
                entity: Pos::Free(_) | Pos::Any,
                attr,
                value: Pos::Free(s),
                access: Access::Scan,
                range,
                ..
            } if *s == slot && seekable(attr) && key_ordered(constant, attr) => {
                let (old_lower, old_upper) = match range.take() {
                    Some(r) => (r.lower, r.upper),
                    None => (Bound::Unbounded, Bound::Unbounded),
                };
                // One bound per side: a second comparison on a side still
                // filters, it just doesn't tighten the read.
                let pick = |old: Bound<Val>, new: Bound<Val>| match old {
                    Bound::Unbounded => new,
                    kept => kept,
                };
                let mut merged = ValueRange {
                    id: *next_id,
                    lower: pick(old_lower, lower),
                    upper: pick(old_upper, upper),
                    narrow: false,
                };
                let value = |b: &Bound<Val>| match b {
                    Bound::Included(v) => v.to_value().map(Bound::Included),
                    Bound::Excluded(v) => v.to_value().map(Bound::Excluded),
                    Bound::Unbounded => Some(Bound::Unbounded),
                };
                let (Some(lo), Some(hi)) = (value(&merged.lower), value(&merged.upper)) else {
                    return;
                };
                let population = world.attr_stats(&attr.base).map_or(0, |s| s.pairs);
                let view = world.at_canon(canon);
                merged.narrow =
                    range_is_narrow(&view, &attr.base, lo.as_ref(), hi.as_ref(), population);
                *next_id += 1;
                *range = Some(merged);
                return;
            }
            _ => return,
        }
    }
}

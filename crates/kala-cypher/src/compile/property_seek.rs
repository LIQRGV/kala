//! Choose an equality lookup only once its right-hand side is available.
//! Keep path order: a later path can use bindings emitted by earlier ones.
use super::*;

impl Compiler<'_> {
    /// WHERE evaluates both sides of AND. Only move its equalities when the
    /// other predicates cannot raise a dynamic type error on the discarded rows.
    pub(super) fn seekable_where(&self, clause: &Match, expr: &Expr<String>) -> bool {
        let operand = |e: &Expr<String>| match e {
            Expr::Property { entity, .. } => {
                self.bindings
                    .get(entity)
                    .is_some_and(|(v, _, edge)| !edge && !self.loose.contains(v))
                    || clause.paths.iter().any(|p| {
                        p.nodes.iter().any(|n| n.name.as_ref() == Some(entity))
                            || p.edges
                                .iter()
                                .any(|e| e.bounds.is_none() && e.name.as_ref() == Some(entity))
                    })
            }
            Expr::Var(_) | Expr::Param(_) | Expr::RowField { .. } | Expr::Value(_) | Expr::Null => {
                true
            }
            _ => false,
        };
        match expr {
            Expr::Compare(_, a, b) => operand(a) && operand(b),
            Expr::And(a, b) | Expr::Or(a, b) | Expr::Xor(a, b) => {
                self.seekable_where(clause, a) && self.seekable_where(clause, b)
            }
            Expr::Not(e) => self.seekable_where(clause, e),
            Expr::IsNull(e) => operand(e),
            Expr::Value(Value::Bool(_)) | Expr::Null => true,
            _ => false,
        }
    }
    /// Return the position bound by the lookup. The executor also checks the
    /// labels and full property equality before yielding a candidate.
    pub(super) fn property_seek(
        &mut self,
        path: &Path,
        vars: &[Var],
        tick: &TickSource,
        predicate: Option<&Expr<String>>,
    ) -> Result<Option<(usize, Option<usize>)>, CypherError> {
        if vars.iter().any(|v| self.bound.contains(v)) {
            return Ok(None);
        }
        // A bounded trail requires its source. A single-hop expansion can
        // seek from either end of its first edge, including an incoming one.
        let fixed = path.edges.first().is_some_and(|e| e.bounds.is_none());
        for (pos, (node, var)) in path
            .nodes
            .iter()
            .zip(vars)
            .take(if fixed { 2 } else { 1 })
            .enumerate()
        {
            let mut candidates: Vec<_> = node.props.iter().map(|(k, v)| (k.as_str(), v)).collect();
            if let (Some(name), Some(predicate)) = (&node.name, predicate) {
                where_equalities(predicate, name, &mut candidates);
            }
            for (i, (key, rhs)) in candidates.into_iter().enumerate() {
                if key == "kala_handle"
                    || !self.world.attribute(key).is_some_and(|d| {
                        d.indexed
                            && d.value_type != ValueType::Ref
                            && d.cardinality == kala_core::Cardinality::One
                    })
                    || !self.lookup_input(rhs)
                {
                    continue;
                }
                let map_index = (i < node.props.len()).then_some(i);
                let value = if map_index.is_some() {
                    self.property_input(key, rhs)?
                } else {
                    self.expr(rhs)?
                };
                self.row(RowAction::NodeByProperty {
                    var: var.clone(),
                    key: key.to_owned(),
                    value,
                    labels: node.labels.clone(),
                    tick: tick.clone(),
                    allow_edges: fixed,
                });
                self.bound.insert(var.clone());
                return Ok(Some((pos, map_index)));
            }
        }
        Ok(None)
    }

    pub(super) fn lookup_input(&self, expr: &Expr<String>) -> bool {
        let bound = |n: &str| {
            self.bindings
                .get(n)
                .filter(|(v, _, _)| self.bound.contains(v))
        };
        match expr {
            Expr::Value(_) | Expr::Param(_) | Expr::Null => true,
            Expr::Var(n) | Expr::RowField { row: n, .. } => bound(n).is_some(),
            Expr::Property { entity, .. } => {
                bound(entity).is_some_and(|(v, _, edge)| !edge && !self.loose.contains(v))
            }
            _ => false,
        }
    }
}

/// Only top-level AND conjuncts can constrain every result row.
fn where_equalities<'a>(
    e: &'a Expr<String>,
    target: &str,
    out: &mut Vec<(&'a str, &'a Expr<String>)>,
) {
    match e {
        Expr::And(a, b) => {
            where_equalities(a, target, out);
            where_equalities(b, target, out);
        }
        Expr::Compare(CmpOp::Eq, a, b) => {
            for (lhs, rhs) in [(a, b), (b, a)] {
                if let Expr::Property { entity, key, .. } = lhs.as_ref()
                    && entity == target
                {
                    out.push((key, rhs.as_ref()));
                }
            }
        }
        _ => {}
    }
}

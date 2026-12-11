//! Bind names and per-clause ticks, then emit the shared logical operators.
mod property_seek;
use crate::{CypherError, ErrorKind, ast::*};
use kala_core::{Tick, Value, ValueType, World};
use kala_query::{
    Access, AttrRef, CanonSource, CmpOp, Expr, Op, Orientation, OutputSpec, ParamKind, Plan,
    Prepared, RowAction, Term, TickSource, Var,
};
use std::collections::{BTreeMap, BTreeSet};
pub(crate) fn compile(world: &World, text: &str, q: &Query) -> Result<Prepared, CypherError> {
    Compiler {
        world,
        text,
        root: Op::Unit,
        bindings: BTreeMap::new(),
        params: Vec::new(),
        serial: 0,
        canon: CanonSource::Latest,
        bound: BTreeSet::new(),
        used: BTreeSet::new(),
        ordinal: None,
        nullable: false,
        unwind_params: BTreeMap::new(),
        row_fields: BTreeMap::new(),
        list_params: BTreeSet::new(),
        loose: BTreeSet::new(),
        untyped: BTreeSet::new(),
    }
    .run(q)
}
struct Compiler<'a> {
    world: &'a World,
    ordinal: Option<Var>,
    nullable: bool,
    unwind_params: BTreeMap<String, String>,
    /// `(parameter, key)` of each row field compared with a typed property
    /// or literal, with the value type that position gives it.
    row_fields: BTreeMap<(String, String), ValueType>,
    list_params: BTreeSet<String>,
    text: &'a str,
    root: Op,
    bindings: BTreeMap<String, (Var, TickSource, bool)>,
    params: Vec<(String, ParamKind)>,
    serial: usize,
    used: BTreeSet<String>,
    canon: CanonSource,
    /// Variables some earlier operator already binds.
    bound: BTreeSet<Var>,
    /// Bound variables that may hold NULL or something that is not a node:
    /// whatever WITH computed, UNWIND or YIELD produced, a path, and what an
    /// OPTIONAL MATCH bound. A node pattern checks one before reading from it.
    loose: BTreeSet<Var>,
    /// The loose variables whose kind is only known at run time (a WITH
    /// expression, an UNWIND or YIELD value): a pattern may use one as a node
    /// or as a relationship.
    untyped: BTreeSet<Var>,
}
impl Compiler<'_> {
    fn error(&self, s: impl Into<String>) -> CypherError {
        CypherError::new(self.text, 0, ErrorKind::Syntax, s)
    }
    fn fresh(&mut self) -> Var {
        loop {
            self.serial += 1;
            let name = format!("\0{}", self.serial);
            if self.used.insert(name.clone()) {
                return Var(name);
            }
        }
    }
    fn row(&mut self, action: RowAction) {
        self.root = Op::Row {
            input: Box::new(std::mem::replace(&mut self.root, Op::Unit)),
            action,
        };
    }
    /// Bind `expr` to a fresh variable and return it.
    fn bind_fresh(&mut self, expr: Expr) -> Var {
        let var = self.fresh();
        self.row(RowAction::Bind {
            var: var.clone(),
            expr,
        });
        var
    }
    /// Append an index expansion to the pipeline.
    fn expand(
        &mut self,
        entity: Term,
        attr: AttrRef,
        value: Term,
        tick: TickSource,
        access: Access,
    ) {
        self.root = Op::Expand {
            input: Box::new(std::mem::replace(&mut self.root, Op::Unit)),
            entity,
            attr,
            value,
            tick,
            access,
        };
    }
    fn param(&mut self, p: &str, kind: ParamKind) -> Result<(), CypherError> {
        if let Some((_, old)) = self.params.iter_mut().find(|(n, _)| n == p) {
            if *old == ParamKind::Scalar {
                *old = kind;
            } else if kind != ParamKind::Scalar && *old != kind {
                let integer = |k: &ParamKind| {
                    matches!(
                        k,
                        ParamKind::Tick | ParamKind::Canon | ParamKind::Value(ValueType::I64)
                    )
                };
                if !(integer(old) && integer(&kind)) {
                    return Err(CypherError::new(
                        self.text,
                        0,
                        ErrorKind::Type,
                        "incompatible parameter uses",
                    ));
                }
            }
        } else {
            self.params.push((p.into(), kind));
        }
        Ok(())
    }
    /// Note the type a row field's position gives it. A scalar parameter
    /// compared with a `ref` attribute names an entity (a handle or an ID),
    /// and so does a row field; the binding seam can resolve it only one
    /// way, so a field that is also compared as a plain value is refused.
    fn field(&mut self, parameter: &str, key: &str, ty: ValueType) -> Result<(), CypherError> {
        let old = *self
            .row_fields
            .entry((parameter.into(), key.into()))
            .or_insert(ty);
        if (old == ValueType::Ref) != (ty == ValueType::Ref) {
            return Err(row_field_conflict(self.text, parameter, key));
        }
        Ok(())
    }
    fn time(&mut self, t: &Term, kind: ParamKind) -> Result<TickSource, CypherError> {
        match t {
            Term::Const(Value::I64(n)) => Ok(TickSource::Const(Tick(*n))),
            Term::Param(p) => {
                self.param(p, kind)?;
                Ok(TickSource::Param(p.clone()))
            }
            _ => Err(self.error("integer time expected")),
        }
    }
    fn bind_name(
        &mut self,
        name: &Option<String>,
        tick: &TickSource,
        edge: bool,
    ) -> Result<Var, CypherError> {
        if let Some(name) = name {
            if let Some((v, _, is_edge)) = self.bindings.get(name) {
                if *is_edge != edge && !self.untyped.contains(v) {
                    return Err(self.error("a variable cannot be both a node and a relationship"));
                }
                return Ok(v.clone());
            }
            let v = Var(name.clone());
            self.bindings
                .insert(name.clone(), (v.clone(), tick.clone(), edge));
            Ok(v)
        } else {
            Ok(self.fresh())
        }
    }
    fn expr(&mut self, e: &Expr<String>) -> Result<Expr, CypherError> {
        Ok(match e {
            Expr::Var(n) => Expr::Var(
                self.bindings
                    .get(n)
                    .ok_or_else(|| {
                        self.error(format!("Variable `{n}` not defined (unbound variable)"))
                    })?
                    .0
                    .clone(),
            ),
            Expr::RowParameter(p) => {
                self.param(p, ParamKind::Unwind(Vec::new()))?;
                Expr::RowParameter(p.clone())
            }
            Expr::RowField {
                parameter,
                row,
                key,
            } => Expr::RowField {
                parameter: parameter.clone(),
                row: self
                    .bindings
                    .get(row)
                    .ok_or_else(|| self.error("unbound parameter row"))?
                    .0
                    .clone(),
                key: key.clone(),
            },
            Expr::Value(v) => Expr::Value(v.clone()),
            Expr::Null => Expr::Null,
            Expr::Function(f, e) => Expr::Function(*f, Box::new(self.expr(e)?)),
            Expr::ListIndex(list, index) => {
                Expr::ListIndex(Box::new(self.expr(list)?), Box::new(self.expr(index)?))
            }
            Expr::Disjoint(a, b) => {
                Expr::Disjoint(Box::new(self.expr(a)?), Box::new(self.expr(b)?))
            }
            Expr::Path { .. } => {
                return Err(self.error("path expressions must originate in a pattern"));
            }
            Expr::List(xs) => {
                Expr::List(xs.iter().map(|e| self.expr(e)).collect::<Result<_, _>>()?)
            }
            Expr::Aggregate { .. } => {
                return Err(self.error("aggregates are only allowed as projection items"));
            }
            Expr::Param(p) => {
                self.param(p, ParamKind::Scalar)?;
                Expr::Param(p.clone())
            }
            Expr::Property { entity, key, .. } => {
                let (var, tick, _) = self.bindings.get(entity).ok_or_else(|| {
                    self.error(format!(
                        "Variable `{entity}` not defined (unbound variable)"
                    ))
                })?;
                Expr::Property {
                    entity: var.clone(),
                    key: key.clone(),
                    tick: tick.clone(),
                }
            }
            Expr::Compare(op, a, b) => {
                self.infer_comparison(a, b)?;
                self.infer_comparison(b, a)?;
                Expr::Compare(*op, Box::new(self.expr(a)?), Box::new(self.expr(b)?))
            }
            Expr::And(a, b) => Expr::And(Box::new(self.expr(a)?), Box::new(self.expr(b)?)),
            Expr::Or(a, b) => Expr::Or(Box::new(self.expr(a)?), Box::new(self.expr(b)?)),
            Expr::Xor(a, b) => Expr::Xor(Box::new(self.expr(a)?), Box::new(self.expr(b)?)),
            Expr::Not(e) => Expr::Not(Box::new(self.expr(e)?)),
            Expr::IsNull(e) => Expr::IsNull(Box::new(self.expr(e)?)),
        })
    }
    fn infer_comparison(&mut self, a: &Expr<String>, b: &Expr<String>) -> Result<(), CypherError> {
        let parameter = match b {
            Expr::Param(p) => Some(p.clone()),
            Expr::Var(v) => self.unwind_params.get(v).cloned(),
            _ => None,
        };
        let field = match b {
            Expr::RowField { parameter, key, .. } => Some((parameter, key)),
            _ => None,
        };
        if parameter.is_none() && field.is_none() {
            return Ok(());
        }
        let ty = match a {
            Expr::Property { key, .. } => {
                if key == "kala_handle" {
                    Some(ValueType::Str)
                } else {
                    self.world.attribute(key).map(|d| d.value_type)
                }
            }
            Expr::Function(kala_query::RowFn::ElementId, _) => Some(ValueType::Str),
            Expr::Value(v) => Some(v.value_type()),
            _ => None,
        };
        if let Some(ty) = ty {
            if let Some(p) = parameter {
                self.param(&p, ParamKind::Value(ty))?;
            }
            if let Some((parameter, key)) = field {
                self.field(parameter, key, ty)?;
            }
        }
        Ok(())
    }
    /// Infer binding types the same way for an index probe and a residual comparison.
    fn property_input(&mut self, key: &str, value: &Expr<String>) -> Result<Expr, CypherError> {
        let parameter = match value {
            Expr::Param(p) => Some(p.clone()),
            Expr::Var(v) => self.unwind_params.get(v).cloned(),
            _ => None,
        };
        if let Some(p) = parameter {
            let kind = if key == "kala_handle" {
                ParamKind::Value(ValueType::Str)
            } else {
                self.world
                    .attribute(key)
                    .map_or(ParamKind::Scalar, |d| ParamKind::Value(d.value_type))
            };
            self.param(&p, kind)?;
        }
        if let Expr::RowField {
            parameter,
            key: field,
            ..
        } = value
        {
            let ty = if key == "kala_handle" {
                Some(ValueType::Str)
            } else {
                self.world.attribute(key).map(|d| d.value_type)
            };
            if let Some(ty) = ty {
                self.field(parameter, field, ty)?;
            }
        }
        self.expr(value)
    }
    fn property_map(
        &mut self,
        var: &Var,
        tick: &TickSource,
        props: &[(String, Expr<String>)],
    ) -> Result<(), CypherError> {
        for (key, value) in props {
            let rhs = self.property_input(key, value)?;
            self.row(RowAction::Select(Expr::Compare(
                CmpOp::Eq,
                Box::new(Expr::Property {
                    entity: var.clone(),
                    key: key.clone(),
                    tick: tick.clone(),
                }),
                Box::new(rhs),
            )));
        }
        Ok(())
    }
    /// Compile the query clause by clause, then wrap the row pipeline in its
    /// output operator.
    fn run(mut self, q: &Query) -> Result<Prepared, CypherError> {
        // Reserve every authored name, including quoted NUL-prefixed ones.
        self.reserve_names(q);
        if q.clauses.iter().any(|c| {
            matches!(
                c,
                Clause::With(..) | Clause::Unwind(..) | Clause::Source(..)
            )
        }) {
            let ordinal = self.bind_fresh(Expr::Value(Value::I64(0)));
            self.ordinal = Some(ordinal);
        }
        let first_tick = q
            .clauses
            .iter()
            .find_map(|c| match c {
                Clause::Match(m) => Some(m.tick.as_ref()),
                Clause::Source(s) => Some(s.tick.as_ref()),
                _ => None,
            })
            .flatten();
        let default_tick = if let Some(t) = first_tick {
            self.time(t, ParamKind::Tick)?
        } else {
            TickSource::Default
        };
        self.resolve_canon(q)?;
        let mut match_index = 0;
        for clause in &q.clauses {
            match clause {
                Clause::Match(m) => {
                    self.match_clause(match_index, m)?;
                    match_index += 1;
                }
                Clause::With(q, predicate) => self.with_clause(q, predicate.as_ref())?,
                Clause::Source(s) => {
                    self.source_clause(s)?;
                    match_index += 1;
                }
                Clause::Unwind(e, name) => {
                    if self.bindings.contains_key(name) {
                        return Err(self.error("UNWIND variable already declared"));
                    }
                    let expr = self.expr(e)?;
                    let var = self.fresh();
                    self.row(RowAction::Unwind {
                        expr,
                        var: var.clone(),
                        ordinal: self.ordinal.clone().expect("pipeline ordinal"),
                    });
                    self.mark_computed(&var);
                    self.bindings
                        .insert(name.clone(), (var, TickSource::Default, false));
                    let parameter = match e {
                        Expr::Param(p) => Some(p.clone()),
                        Expr::Var(v) => self.unwind_params.get(v).cloned(),
                        _ => None,
                    };
                    if let Some(p) = parameter {
                        self.list_params.insert(p.clone());
                        self.unwind_params.insert(name.clone(), p);
                    }
                }
            }
        }
        let returned = self.return_items(q)?;
        let order = self.order_keys(q, &returned)?;
        for t in [&q.skip, &q.limit].into_iter().flatten() {
            if let Term::Param(p) = t {
                self.param(p, ParamKind::Value(ValueType::I64))?;
            }
        }
        for (name, kind) in self.params.clone() {
            if let ParamKind::Value(expected) = kind
                && self.list_params.contains(&name)
            {
                self.row(RowAction::CheckParameter { name, expected });
            }
        }
        self.output(q, returned.find, order);
        // Keep execution slots separate from column labels; aliases can shadow input names.
        let columns = q.items.iter().map(|i| Var(i.name.clone())).collect();
        let plan = Plan {
            find: columns,
            params: self.params.iter().map(|(n, _)| n.clone()).collect(),
            default_tick,
            canon: self.canon,
            root: self.root,
        };
        let mut params = self.params;
        for (name, kind) in &mut params {
            if let ParamKind::Unwind(fields) = kind {
                *fields = self
                    .row_fields
                    .iter()
                    .filter(|((p, _), ty)| p == name && **ty == ValueType::Ref)
                    .map(|((_, key), _)| (key.clone(), ParamKind::Entity))
                    .collect();
            }
        }
        Ok(Prepared { plan, params })
    }
    /// Record a variable an UNWIND, YIELD or WITH expression bound: any
    /// value, known only at run time.
    fn mark_computed(&mut self, var: &Var) {
        self.bound.insert(var.clone());
        self.loose.insert(var.clone());
        self.untyped.insert(var.clone());
    }
    fn reserve_names(&mut self, q: &Query) {
        for clause in &q.clauses {
            match clause {
                Clause::Match(m) => {
                    for p in &m.paths {
                        self.used.extend(p.name.clone());
                        self.used
                            .extend(p.nodes.iter().filter_map(|n| n.name.clone()));
                        self.used
                            .extend(p.edges.iter().filter_map(|n| n.name.clone()));
                    }
                }
                Clause::With(q, _) => self.reserve_names(q),
                Clause::Source(s) => self.used.extend(s.yields.iter().map(|(_, n)| n.clone())),
                Clause::Unwind(_, n) => {
                    self.used.insert(n.clone());
                }
            }
        }
        self.used.extend(q.items.iter().map(|i| i.name.clone()));
    }
    fn source_clause(&mut self, source: &Source) -> Result<(), CypherError> {
        let columns: Vec<_> = source
            .source
            .columns()
            .iter()
            .map(|_| self.fresh())
            .collect();
        let tick = if let Some(t) = &source.tick {
            self.time(t, ParamKind::Tick)?
        } else {
            TickSource::Default
        };
        self.row(RowAction::Source {
            source: source.source.clone(),
            columns: columns.clone(),
            tick: tick.clone(),
            ordinal: self.ordinal.clone().expect("source ordinal"),
        });
        for (name, alias) in &source.yields {
            let i = source
                .source
                .columns()
                .iter()
                .position(|n| *n == name)
                .ok_or_else(|| self.error(format!("unknown YIELD column {name}")))?;
            if self.bindings.contains_key(alias) {
                return Err(self.error("YIELD variable already declared"));
            }
            self.mark_computed(&columns[i]);
            self.bindings
                .insert(alias.clone(), (columns[i].clone(), tick.clone(), false));
        }
        if let Some(e) = &source.predicate {
            let e = self.expr(e)?;
            self.row(RowAction::Select(e));
        }
        Ok(())
    }
    fn with_clause(
        &mut self,
        projection: &Query,
        predicate: Option<&Expr<String>>,
    ) -> Result<(), CypherError> {
        let mut expanded;
        let q = if projection.include_all {
            expanded = projection.clone();
            expanded.items = self
                .bindings
                .keys()
                .map(|n| Item {
                    name: n.clone(),
                    expr: Expr::Var(n.clone()),
                })
                .collect();
            for item in &projection.items {
                if expanded.items.iter().any(|i| i.name == item.name) {
                    return Err(
                        self.error("Multiple result columns with the same name are not supported")
                    );
                }
                expanded.items.push(item.clone());
            }
            &expanded
        } else {
            projection
        };
        let returned = self.return_items(q)?;
        let order = self.order_keys(q, &returned)?;
        for t in [&q.skip, &q.limit].into_iter().flatten() {
            if let Term::Param(p) = t {
                self.param(p, ParamKind::Value(ValueType::I64))?;
            }
        }
        let mut bindings = BTreeMap::new();
        let mut unwind_params = BTreeMap::new();
        let (mut loose, mut untyped) = (BTreeSet::new(), BTreeSet::new());
        for (item, var) in q.items.iter().zip(&returned.find) {
            // A variable passed through keeps what is known about it; any
            // other expression can produce NULL or a value of any kind.
            let source = match &item.expr {
                Expr::Var(n) => self.bindings.get(n).map(|(v, _, _)| v),
                _ => None,
            };
            if source.is_none_or(|v| self.loose.contains(v)) {
                loose.insert(var.clone());
            }
            if source.is_none_or(|v| self.untyped.contains(v)) {
                untyped.insert(var.clone());
            }
            if let Expr::Param(p) = &item.expr {
                unwind_params.insert(item.name.clone(), p.clone());
            }
            let (tick, edge) = if let Expr::Var(n) = &item.expr {
                if let Some(p) = self.unwind_params.get(n) {
                    unwind_params.insert(item.name.clone(), p.clone());
                }
                self.bindings
                    .get(n)
                    .map(|(_, t, e)| (t.clone(), *e))
                    .unwrap_or((TickSource::Default, false))
            } else {
                (TickSource::Default, false)
            };
            bindings.insert(item.name.clone(), (var.clone(), tick, edge));
        }
        self.row(RowAction::Project {
            vars: returned.find.clone(),
            distinct: q.distinct,
            order,
            skip: q.skip.clone(),
            limit: q.limit.clone(),
            ordinal: self.ordinal.clone().expect("WITH ordinal"),
        });
        self.bindings = bindings;
        self.unwind_params = unwind_params;
        self.bound = returned.find.into_iter().collect();
        self.loose = loose;
        self.untyped = untyped;
        if let Some(e) = predicate {
            let e = self.expr(e)?;
            self.row(RowAction::Select(e));
        }
        Ok(())
    }
    /// A MATCH clause's own `AT TICK`, or the query default when it has none.
    fn clause_tick(&mut self, m: &Match) -> Result<TickSource, CypherError> {
        Ok(match &m.tick {
            Some(t) => self.time(t, ParamKind::Tick)?,
            None => TickSource::Default,
        })
    }
    /// The query's canon: the `CANON` of whichever MATCH carries one.
    fn resolve_canon(&mut self, q: &Query) -> Result<(), CypherError> {
        for clause in &q.clauses {
            let canon = match clause {
                Clause::Match(m) => m.canon.as_ref(),
                Clause::Source(s) => s.canon.as_ref(),
                _ => None,
            };
            if let Some(t) = canon {
                self.canon = match t {
                    Term::Const(Value::I64(n)) => CanonSource::Const(*n as u64),
                    Term::Param(p) => {
                        self.param(p, ParamKind::Canon)?;
                        CanonSource::Param(p.clone())
                    }
                    _ => return Err(self.error("integer canon expected")),
                };
            }
        }
        Ok(())
    }
    /// One MATCH clause: its paths, then its WHERE. The first clause's tick
    /// is the query default, so its operators read at `Default`.
    fn match_clause(&mut self, index: usize, m: &Match) -> Result<(), CypherError> {
        let tick = if index == 0 {
            TickSource::Default
        } else {
            self.clause_tick(m)?
        };
        self.nullable |= m.optional;
        let input = if m.optional {
            Some(Box::new(std::mem::replace(&mut self.root, Op::Unit)))
        } else {
            None
        };
        // A check inside an OPTIONAL MATCH body proves nothing about the
        // rows the clause keeps, and what the body binds is NULL on them.
        let outer = m.optional.then(|| {
            let known: BTreeSet<Var> = self.bindings.values().map(|b| b.0.clone()).collect();
            (self.loose.clone(), self.untyped.clone(), known)
        });
        if !m.optional {
            self.id_seeks(m, &tick)?;
        }
        let mut scope = MatchScope {
            tick,
            edge_count: if m
                .paths
                .iter()
                .any(|p| p.name.is_some() || p.edges.iter().any(|e| e.bounds.is_some()))
            {
                2
            } else {
                m.paths.iter().map(|p| p.edges.len()).sum()
            },
            previous_edges: Vec::new(),
        };
        let predicate = m.predicate.as_ref().filter(|e| self.seekable_where(m, e));
        for path in &m.paths {
            self.path(path, &mut scope, m.optional, predicate)?;
        }
        if let Some(e) = &m.predicate {
            let e = self.expr(e)?;
            self.row(RowAction::Select(e));
        }
        if let Some(input) = input {
            self.root = Op::Optional {
                input,
                body: Box::new(std::mem::replace(&mut self.root, Op::Unit)),
            };
        }
        if let Some((loose, untyped, known)) = outer {
            self.loose = loose;
            self.untyped = untyped;
            let new = self.bindings.values().map(|b| b.0.clone());
            self.loose.extend(new.filter(|v| !known.contains(v)));
        }
        Ok(())
    }
    /// Seek the nodes named by a top-level `elementId(n) = <text>` conjunct
    /// before the paths bind them. Only equality is seekable, only under
    /// conjunction, and only a node variable this clause introduces once.
    /// The predicate itself stays in the `Select` below.
    fn id_seeks(&mut self, m: &Match, tick: &TickSource) -> Result<(), CypherError> {
        let Some(predicate) = &m.predicate else {
            return Ok(());
        };
        // A var repeated among the clause's node positions is not uniquely
        // named by it, so let the filter compare it instead.
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        let mut edge_vars = BTreeSet::new();
        for path in &m.paths {
            for node in &path.nodes {
                if let Some(name) = &node.name {
                    *counts.entry(name.as_str()).or_default() += 1;
                    if !path.edges.is_empty() {
                        edge_vars.insert(name.as_str());
                    }
                }
            }
        }
        let mut conjuncts = Vec::new();
        let mut pending = vec![predicate];
        while let Some(e) = pending.pop() {
            match e {
                Expr::And(a, b) => {
                    pending.push(a);
                    pending.push(b);
                }
                _ => conjuncts.push(e),
            }
        }
        let mut sought = BTreeSet::new();
        for conjunct in conjuncts {
            let Expr::Compare(CmpOp::Eq, a, b) = conjunct else {
                continue;
            };
            let candidate = Self::element_id_var(a)
                .and_then(|name| Self::seek_text(b, name).map(|text| (name, text)))
                .or_else(|| {
                    Self::element_id_var(b)
                        .and_then(|name| Self::seek_text(a, name).map(|text| (name, text)))
                });
            let Some((name, text)) = candidate else {
                continue;
            };
            if counts.get(name).copied() != Some(1)
                || self.bindings.contains_key(name)
                || sought.contains(name)
            {
                continue;
            }
            let Some(id) = self.seek_value(text, name)? else {
                continue;
            };
            sought.insert(name.to_owned());
            let var = Var(name.to_owned());
            self.row(RowAction::NodeById {
                var: var.clone(),
                id,
                edges: edge_vars.contains(name),
                tick: tick.clone(),
            });
            self.bound.insert(var);
        }
        Ok(())
    }
    /// The variable argument of an `elementId` call.
    fn element_id_var(e: &Expr<String>) -> Option<&str> {
        let Expr::Function(kala_query::RowFn::ElementId, argument) = e else {
            return None;
        };
        let Expr::Var(name) = argument.as_ref() else {
            return None;
        };
        Some(name)
    }
    /// The text operand of a seekable comparison, when it may name `node`.
    fn seek_text<'e>(e: &'e Expr<String>, node: &str) -> Option<&'e Expr<String>> {
        match e {
            Expr::Value(Value::Str(_)) | Expr::Param(_) | Expr::RowField { .. } => Some(e),
            Expr::Var(name) if name != node => Some(e),
            _ => None,
        }
    }
    /// Bind the seek's text operand to a slot of its own: a literal, a
    /// string parameter, a map-row field or an earlier clause's variable.
    fn seek_value(&mut self, e: &Expr<String>, node: &str) -> Result<Option<Var>, CypherError> {
        match e {
            Expr::Value(v @ Value::Str(_)) => Ok(Some(self.bind_fresh(Expr::Value(v.clone())))),
            Expr::Param(p) => {
                self.param(p, ParamKind::Value(ValueType::Str))?;
                Ok(Some(self.bind_fresh(Expr::Param(p.clone()))))
            }
            Expr::RowField { parameter, key, .. } => {
                self.field(parameter, key, ValueType::Str)?;
                let value = self.expr(e)?;
                Ok(Some(self.bind_fresh(value)))
            }
            Expr::Var(name) => {
                let Some(var) = self.bindings.get(name).map(|(v, _, _)| v.clone()) else {
                    return Ok(None);
                };
                if !self.bound.contains(&var) || name == node {
                    return Ok(None);
                }
                if let Some(p) = self.unwind_params.get(name).cloned() {
                    self.param(&p, ParamKind::Value(ValueType::Str))?;
                }
                Ok(Some(var))
            }
            _ => Ok(None),
        }
    }
    /// One path: bind its node variables, choose an index when possible, expand
    /// each edge, then scan and filter the nodes.
    fn path(
        &mut self,
        path: &Path,
        scope: &mut MatchScope,
        optional: bool,
        predicate: Option<&Expr<String>>,
    ) -> Result<(), CypherError> {
        let vars = path
            .nodes
            .iter()
            .map(|n| self.bind_name(&n.name, &scope.tick, false))
            .collect::<Result<Vec<_>, _>>()?;
        let mut checked = self.loose_node_checks(path, &vars, &scope.tick);
        let mut consumed = self.handle_lookups(path, &vars, &scope.tick)?;
        if !optional {
            self.where_handle_seeks(path, &vars, &scope.tick, predicate)?;
            if let Some((pos, map_index)) =
                self.property_seek(path, &vars, &scope.tick, predicate)?
            {
                checked.insert(pos);
                if let Some(i) = map_index {
                    consumed.insert((pos, i));
                }
            }
            // Only push filters on nodes already bound before the first hop.
            // A property referring to a later variable stays after expansion.
            for (pos, (node, var)) in path.nodes.iter().zip(&vars).enumerate() {
                if !self.bound.contains(var) {
                    continue;
                }
                if !node.labels.is_empty() && checked.insert(pos) {
                    self.row(RowAction::Nodes {
                        var: var.clone(),
                        labels: node.labels.clone(),
                        tick: scope.tick.clone(),
                    });
                }
                for (i, prop) in node.props.iter().enumerate() {
                    if !consumed.contains(&(pos, i)) && self.lookup_input(&prop.1) {
                        self.property_map(var, &scope.tick, std::slice::from_ref(prop))?;
                        consumed.insert((pos, i));
                    }
                }
            }
        }
        let mut segments = Vec::new();
        for (i, edge) in path.edges.iter().enumerate() {
            if let Some((min, max)) = edge.bounds {
                if !self.bound.contains(&vars[i]) {
                    self.row(RowAction::Nodes {
                        var: vars[i].clone(),
                        labels: path.nodes[i].labels.clone(),
                        tick: scope.tick.clone(),
                    });
                    self.bound.insert(vars[i].clone());
                }
                let history = self.fresh();
                let properties = edge
                    .props
                    .iter()
                    .map(|(k, e)| Ok((k.clone(), self.expr(e)?)))
                    .collect::<Result<_, CypherError>>()?;
                self.row(RowAction::Trail {
                    source: vars[i].clone(),
                    target: vars[i + 1].clone(),
                    path: history.clone(),
                    attr: edge.kind.clone(),
                    direction: edge.direction,
                    tick: scope.tick.clone(),
                    min,
                    max,
                    excluded: scope.previous_edges.clone(),
                    properties,
                });
                let rels = self.bind_name(&edge.name, &scope.tick, true)?;
                let expr = Expr::Function(
                    kala_query::RowFn::Relationships,
                    Box::new(Expr::Var(history.clone())),
                );
                if self.bound.contains(&rels) {
                    self.row(RowAction::Select(Expr::Compare(
                        CmpOp::Eq,
                        Box::new(Expr::Var(rels.clone())),
                        Box::new(expr),
                    )));
                } else {
                    self.row(RowAction::Bind {
                        var: rels.clone(),
                        expr,
                    });
                }
                self.bound.extend([vars[i + 1].clone(), rels.clone()]);
                scope.previous_edges.push(rels);
                segments.push(history);
            } else if self.is_simple_edge(edge, scope.edge_count) {
                self.simple_edge(edge, &vars[i], &vars[i + 1], &scope.tick);
                self.bound.extend([vars[i].clone(), vars[i + 1].clone()]);
            } else {
                let r = self.general_edge(edge, &vars[i], &vars[i + 1], scope)?;
                self.bound
                    .extend([vars[i].clone(), vars[i + 1].clone(), r.clone()]);
                segments.push(r);
            }
        }
        self.node_filters(path, &vars, &consumed, &checked, &scope.tick)?;
        if let Some(name) = &path.name {
            if self.bindings.contains_key(name) {
                return Err(self.error("path variable already declared"));
            }
            let var = self.bind_fresh(Expr::Path {
                start: vars[0].clone(),
                segments,
            });
            // A path is a bound value that is never a node.
            self.bound.insert(var.clone());
            self.loose.insert(var.clone());
            self.bindings
                .insert(name.clone(), (var, scope.tick.clone(), false));
        }
        Ok(())
    }
    /// Constrain every already-bound node variable of the path that may hold
    /// NULL or a non-node (see `loose`) before anything reads from it: NULL
    /// matches nothing and a non-node is a type error, so the seeks after it
    /// only see nodes. Returns the node positions whose labels it checked.
    fn loose_node_checks(
        &mut self,
        path: &Path,
        vars: &[Var],
        tick: &TickSource,
    ) -> BTreeSet<usize> {
        let mut checked = BTreeSet::new();
        // A matched edge already checks both endpoints at the clause's tick.
        // A bare node or a zero-hop path can match without reading an edge.
        let needs_lifetime_check = path.edges.is_empty()
            || path
                .edges
                .iter()
                .any(|edge| matches!(edge.bounds, Some((0, _))));
        for (position, (node, var)) in path.nodes.iter().zip(vars).enumerate() {
            let different_tick = node
                .name
                .as_ref()
                .and_then(|name| self.bindings.get(name))
                .is_some_and(|(_, bound_tick, _)| bound_tick != tick);
            if self.bound.contains(var)
                && (self.loose.remove(var) || (needs_lifetime_check && different_tick))
            {
                self.untyped.remove(var);
                self.row(RowAction::Nodes {
                    var: var.clone(),
                    labels: node.labels.clone(),
                    tick: tick.clone(),
                });
                checked.insert(position);
            }
        }
        checked
    }
    /// Turn each `{kala_handle: …}` property into a handle seek, and return
    /// the `(node position, property index)` pairs it consumed.
    fn handle_lookups(
        &mut self,
        path: &Path,
        vars: &[Var],
        tick: &TickSource,
    ) -> Result<BTreeSet<(usize, usize)>, CypherError> {
        // The handle is permanent. The seek checks node visibility at this tick.
        // Keyed by node position, not variable: a variable repeated in the path
        // keeps every other occurrence's property filters.
        let mut handles = BTreeSet::new();
        for (position, (n, v)) in path.nodes.iter().zip(vars).enumerate() {
            if self.nullable && self.bound.contains(v) {
                continue;
            }
            for (i, (key, value)) in n.props.iter().enumerate() {
                if key != "kala_handle" {
                    continue;
                }
                let value = match value {
                    Expr::Value(v @ Value::Str(_)) => Term::Const(v.clone()),
                    Expr::Param(p) => {
                        self.param(p, ParamKind::Value(ValueType::Str))?;
                        Term::Param(p.clone())
                    }
                    // A value an earlier clause bound: seek the node by it.
                    // A node that is already bound is compared instead.
                    Expr::Var(name) => {
                        let seek = self
                            .bindings
                            .get(name)
                            .map(|(h, _, _)| h.clone())
                            .filter(|h| self.bound.contains(h) && !self.bound.contains(v));
                        let Some(handle) = seek else { continue };
                        if let Some(p) = self.unwind_params.get(name).cloned() {
                            self.param(&p, ParamKind::Value(ValueType::Str))?;
                        }
                        self.row(RowAction::NodeByHandle {
                            var: v.clone(),
                            handle,
                            tick: tick.clone(),
                        });
                        self.bound.insert(v.clone());
                        handles.insert((position, i));
                        continue;
                    }
                    // A map row's field: evaluate it into a slot of the row,
                    // then seek by it, as for a bound value. Without this
                    // every row would scan every node.
                    Expr::RowField { parameter, key, .. } => {
                        if self.bound.contains(v) {
                            continue;
                        }
                        self.field(parameter, key, ValueType::Str)?;
                        let field = self.expr(value)?;
                        let handle = self.bind_fresh(field);
                        self.row(RowAction::NodeByHandle {
                            var: v.clone(),
                            handle,
                            tick: tick.clone(),
                        });
                        self.bound.insert(v.clone());
                        handles.insert((position, i));
                        continue;
                    }
                    // Other values stay ordinary (never-equal) property filters.
                    _ => continue,
                };
                self.expand(
                    Term::Var(v.clone()),
                    AttrRef::Handle,
                    value,
                    tick.clone(),
                    Access::Handle,
                );
                self.bound.insert(v.clone());
                handles.insert((position, i));
            }
        }
        Ok(handles)
    }
    /// Whether an edge compiles to the same plain `Expand` Datalog emits: the
    /// clause's only edge, anonymous, outgoing, without properties, over a
    /// ref attribute known at a canon fixed at compile time.
    fn is_simple_edge(&self, edge: &Edge, edge_count: usize) -> bool {
        let view = self.world.at_canon(match self.canon {
            CanonSource::Const(n) => kala_core::TxId(n).min(self.world.committed_canon()),
            _ => self.world.latest_tx(),
        });
        !self.nullable
            && edge_count == 1
            && edge.name.is_none()
            && edge.props.is_empty()
            && edge.direction == Orientation::Out
            && !matches!(self.canon, CanonSource::Param(_))
            && view
                .resolve_attribute(&edge.kind)
                .is_ok_and(|(d, _)| d.value_type == ValueType::Ref)
    }
    /// The fast path: an index expansion from whichever end is already bound.
    fn simple_edge(&mut self, edge: &Edge, source: &Var, target: &Var, tick: &TickSource) {
        let access = if self.bound.contains(source) {
            Access::E
        } else if self.bound.contains(target) {
            Access::R
        } else {
            Access::Scan
        };
        self.expand(
            Term::Var(source.clone()),
            AttrRef::Named(edge.kind.clone()),
            Term::Var(target.clone()),
            tick.clone(),
            access,
        );
    }
    /// The general path: bind the relationship itself, keep it distinct from
    /// the clause's earlier relationships, then filter on its properties.
    fn general_edge(
        &mut self,
        edge: &Edge,
        source: &Var,
        target: &Var,
        scope: &mut MatchScope,
    ) -> Result<Var, CypherError> {
        let var = self.bind_name(&edge.name, &scope.tick, true)?;
        self.row(RowAction::Edge {
            source: source.clone(),
            target: target.clone(),
            edge: var.clone(),
            attr: edge.kind.clone(),
            direction: edge.direction,
            tick: scope.tick.clone(),
        });
        for old in &scope.previous_edges {
            self.row(RowAction::Select(Expr::Disjoint(
                Box::new(Expr::Var(var.clone())),
                Box::new(Expr::Var(old.clone())),
            )));
        }
        scope.previous_edges.push(var.clone());
        self.property_map(&var, &scope.tick, &edge.props)?;
        Ok(var)
    }
    /// Scan the path's nodes that are still unbound or carry labels, and
    /// filter every node on the properties no handle seek consumed.
    fn node_filters(
        &mut self,
        path: &Path,
        vars: &[Var],
        handles: &BTreeSet<(usize, usize)>,
        checked: &BTreeSet<usize>,
        tick: &TickSource,
    ) -> Result<(), CypherError> {
        for (position, (node, var)) in path.nodes.iter().zip(vars).enumerate() {
            let labelled = !node.labels.is_empty() && !checked.contains(&position);
            if !self.bound.contains(var) || labelled {
                self.row(RowAction::Nodes {
                    var: var.clone(),
                    labels: node.labels.clone(),
                    tick: tick.clone(),
                });
                self.bound.insert(var.clone());
            }
            let props: Vec<_> = node
                .props
                .iter()
                .enumerate()
                .filter(|(i, _)| !handles.contains(&(position, *i)))
                .map(|(_, p)| p.clone())
                .collect();
            self.property_map(var, tick, &props)?;
        }
        Ok(())
    }
    /// Give every RETURN item an execution slot: a returned variable keeps its
    /// own unless an alias renames it; anything else is bound to a fresh one.
    fn return_items(&mut self, q: &Query) -> Result<Returned, CypherError> {
        if q.items.iter().any(|i| crate::parse::has_aggregate(&i.expr)) {
            return self.aggregate_items(q);
        }
        let mut returned = Returned::default();
        for item in &q.items {
            let expr = self.expr(&item.expr)?;
            let v = match &expr {
                Expr::Var(v) if v.0 == item.name => v.clone(),
                _ => self.bind_fresh(expr),
            };
            returned.aliases.insert(item.name.clone(), v.clone());
            returned.items.push((item.expr.clone(), v.clone()));
            returned.find.push(v);
        }
        Ok(returned)
    }
    fn aggregate_items(&mut self, q: &Query) -> Result<Returned, CypherError> {
        let mut returned = Returned::default();
        let mut keys = Vec::new();
        let mut aggregates = Vec::new();
        for item in &q.items {
            let v = if let Expr::Aggregate {
                function,
                distinct,
                argument,
            } = &item.expr
            {
                let argument = argument.as_deref().map(|e| self.expr(e)).transpose()?;
                let output = self.fresh();
                aggregates.push(kala_query::BagAggregate {
                    output: output.clone(),
                    function: *function,
                    distinct: *distinct,
                    argument,
                });
                output
            } else {
                let expr = self.expr(&item.expr)?;
                let v = match (&item.expr, &expr) {
                    // A group key keeps its slot only when its alias is the
                    // variable's own authored name, whatever the execution
                    // slot is called; a rename gets its own slot and leaves
                    // the old name free for a later clause.
                    (Expr::Var(name), Expr::Var(v)) if *name == item.name => v.clone(),
                    _ => self.bind_fresh(expr),
                };
                keys.push(v.clone());
                v
            };
            returned.aliases.insert(item.name.clone(), v.clone());
            returned.items.push((item.expr.clone(), v.clone()));
            returned.find.push(v);
        }
        self.row(RowAction::Group { keys, aggregates });
        Ok(returned)
    }
    /// The ORDER BY keys: a returned item (by alias or by expression) sorts on
    /// its slot; any other expression is bound to a fresh one.
    fn order_keys(
        &mut self,
        q: &Query,
        returned: &Returned,
    ) -> Result<Vec<(Var, bool)>, CypherError> {
        let original = self.bindings.clone();
        // ORDER BY sees projected aliases. After grouping it can only read
        // retained keys/aggregate outputs, not pre-group bindings.
        if q.items.iter().any(|i| crate::parse::has_aggregate(&i.expr)) {
            self.bindings
                .retain(|_, (v, _, _)| returned.find.contains(v));
        }
        for (item, var) in q.items.iter().zip(&returned.find) {
            let (tick, edge) = match &item.expr {
                Expr::Var(name) => original
                    .get(name)
                    .map(|(_, tick, edge)| (tick.clone(), *edge))
                    .unwrap_or((TickSource::Default, false)),
                _ => (TickSource::Default, false),
            };
            self.bindings
                .insert(item.name.clone(), (var.clone(), tick, edge));
        }
        if q.items.iter().any(|i| crate::parse::has_aggregate(&i.expr)) {
            for (item, var) in q.items.iter().zip(&returned.find) {
                // ORDER BY may still name a grouped key by the variable's old
                // name. It sorts on the key's executed slot, while projected
                // aliases take precedence when the names overlap.
                if let Expr::Var(name) = &item.expr {
                    let (tick, edge) = original
                        .get(name)
                        .map(|(_, tick, edge)| (tick.clone(), *edge))
                        .unwrap_or((TickSource::Default, false));
                    self.bindings
                        .entry(name.clone())
                        .or_insert((var.clone(), tick, edge));
                }
            }
        }
        let mut order = Vec::new();
        for (e, desc) in &q.order {
            let known = if let Expr::Var(v) = e {
                returned.aliases.get(v).cloned()
            } else {
                None
            }
            .or_else(|| {
                returned
                    .items
                    .iter()
                    .find(|(x, _)| x == e)
                    .map(|(_, v)| v.clone())
            });
            let var = if let Some(v) = known {
                v
            } else {
                if q.distinct {
                    return Err(self.error("ORDER BY with DISTINCT must reference a returned item"));
                }
                let expr = self.expr(e)?;
                self.bind_fresh(expr)
            };
            order.push((var, *desc));
        }
        self.bindings = original;
        Ok(order)
    }
    /// Wrap the pipeline in its result operator. A plain `RETURN DISTINCT` of
    /// variables is the same `Project` Datalog emits.
    fn output(&mut self, q: &Query, find: Vec<Var>, order: Vec<(Var, bool)>) {
        let plain_names = q.items.iter().zip(&find).all(|(i, v)| i.name == v.0);
        let input = Box::new(std::mem::replace(&mut self.root, Op::Unit));
        self.root = if q.distinct
            && order.is_empty()
            && q.skip.is_none()
            && q.limit.is_none()
            && plain_names
        {
            Op::Project { input, vars: find }
        } else {
            Op::Output {
                input,
                spec: OutputSpec {
                    vars: find,
                    distinct: q.distinct,
                    order,
                    skip: q.skip.clone(),
                    limit: q.limit.clone(),
                },
            }
        };
    }
}
/// What one MATCH clause's paths share.
struct MatchScope {
    /// The tick the clause's operators read at.
    tick: TickSource,
    /// How many relationship patterns the clause has, over all its paths.
    edge_count: usize,
    /// The clause's relationship variables so far: Cypher never matches one
    /// relationship twice within a clause.
    previous_edges: Vec<Var>,
}
/// The RETURN items' execution slots.
#[derive(Default)]
struct Returned {
    /// One slot per item, in column order.
    find: Vec<Var>,
    /// Column name to slot.
    aliases: BTreeMap<String, Var>,
    /// Each item's source expression and slot.
    items: Vec<(Expr<String>, Var)>,
}

/// One row field cannot name an entity in one place and be plain data in
/// another: the handle would have to be both a string and a reference.
pub(crate) fn row_field_conflict(text: &str, parameter: &str, key: &str) -> CypherError {
    CypherError::new(
        text,
        0,
        ErrorKind::Type,
        format!(
            "row field `{key}` of ${parameter} is used both as an entity (compared with a ref attribute) and as a plain value; pass it in two fields"
        ),
    )
}

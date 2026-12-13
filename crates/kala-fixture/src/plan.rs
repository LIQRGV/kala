//! Validate fixture shape before opening a world.
use std::collections::{HashMap, HashSet};

use kala_core::schema::{
    AttrDef, Cardinality, Kind, Schema, check_handle_is_not_an_id, check_undotted_name,
};
use kala_core::{Echo, Error, Op, Precision, Tick, ValueType};

use crate::error::{FixtureError, FixtureErrorKind, OpRef, SourceLoc, err, invalid, store};
use crate::yaml::{
    Args, Handles, Item, NoTag, RawAttr, RawDoc, RawEntities, RawOp, RawSchema, RawTxn, Scalar,
    loc_of, parse,
};

/// The most ops in one fixture.
const MAX_OPS: usize = 1_000_000;
/// The most ops in one transaction.
const MAX_OPS_PER_TXN: usize = 100_000;
/// The most entities in the `entities` section.
const MAX_ENTITIES: usize = 1_000_000;
/// The most node types, and the most attributes, in the schema.
const MAX_SCHEMA_NAMES: usize = 65_536;
/// The longest handle, label or node type name, in bytes.
const MAX_NAME_BYTES: usize = 256;

/// A declared entity handle paired with its optional YAML source location.
pub(super) type HandleDecl = (String, Option<SourceLoc>);
/// Entity declarations grouped by node type, in schema order.
pub(super) type EntitiesPlan = Vec<(String, Vec<HandleDecl>)>;
type RawTxnSpec = (
    Option<SourceLoc>,
    Option<serde_saphyr::Spanned<Scalar>>,
    Vec<serde_saphyr::Spanned<RawOp>>,
);

/// A fixture checked for shape: everything that needs no world.
#[derive(Debug)]
pub(super) struct Plan {
    pub(super) schema: Schema,
    /// Declared attributes' value types, by name.
    pub(super) attr_types: HashMap<String, ValueType>,
    /// Source locations of declared schema attributes, in YAML order (repeats kept
    /// so duplicate-name errors point to the conflicting declaration).
    schema_attr_locs: HashMap<String, Vec<Option<SourceLoc>>>,
    /// Source locations of declared schema node types, in YAML order.
    schema_type_locs: HashMap<String, Vec<Option<SourceLoc>>>,
    /// First known line of the schema section.
    schema_loc: Option<SourceLoc>,
    /// The entities section, per node type in schema order.
    pub(super) entities: EntitiesPlan,
    pub(super) txns: Vec<PTxn>,
    /// Every label an op defines (so a `correct` can tell "not yet" from
    /// "never").
    pub(super) labels: HashSet<String>,
}

impl Plan {
    /// Attaches schema source location and context to a store error from
    /// creating the world's schema, leaving I/O errors un-annotated.
    pub(super) fn schema_error(&self, e: Error) -> FixtureError {
        if matches!(e, Error::Io { .. }) {
            return store(None, e);
        }
        let (loc, ctx) = match &e {
            Error::DuplicateName(name)
            | Error::InvalidName(name)
            | Error::DottedName(name)
            | Error::ReservedName(name) => {
                if let Some(locs) = self.schema_attr_locs.get(name) {
                    let loc = locs
                        .get(1)
                        .copied()
                        .flatten()
                        .or_else(|| locs.first().copied().flatten());
                    let ctx = if name.is_empty() {
                        "schema attribute".to_owned()
                    } else {
                        format!("schema attribute `{}`", Echo(name))
                    };
                    (loc, Some(ctx))
                } else if let Some(locs) = self.schema_type_locs.get(name) {
                    let loc = locs
                        .get(1)
                        .copied()
                        .flatten()
                        .or_else(|| locs.first().copied().flatten());
                    let ctx = if name.is_empty() {
                        "schema node type".to_owned()
                    } else {
                        format!("schema node type `{}`", Echo(name))
                    };
                    (loc, Some(ctx))
                } else {
                    (self.schema_loc, Some("schema".to_owned()))
                }
            }
            Error::Schema(msg) => {
                let mut found = None;
                for (name, locs) in &self.schema_attr_locs {
                    if !name.is_empty() && msg.contains(name) {
                        found = Some((
                            locs.first().copied().flatten(),
                            Some(format!("schema attribute `{}`", Echo(name))),
                        ));
                        break;
                    }
                }
                found.unwrap_or((self.schema_loc, Some("schema".to_owned())))
            }
            _ => (self.schema_loc, Some("schema".to_owned())),
        };
        store(None, e).with_loc(loc).with_context(ctx)
    }
}

#[derive(Debug)]
pub(super) struct PTxn {
    pub(super) tick: Option<Tick>,
    pub(super) ops: Vec<PlannedOp>,
}

#[derive(Debug)]
pub(super) struct PlannedOp {
    pub(super) at: OpRef,
    pub(super) loc: Option<SourceLoc>,
    pub(super) context: Option<String>,
    pub(super) op: POp,
}

#[derive(Debug)]
pub(super) enum POp {
    Write {
        op: Op,
        subject: Subject,
        attr: String,
        value: Item,
        tick: Option<Tick>,
        precision: Precision,
        label: Option<String>,
    },
    Create {
        node_type: String,
        handle: String,
    },
    Correct {
        label: String,
        fix: PFix,
    },
}

#[derive(Debug)]
pub(super) enum PFix {
    Delete,
    Replace {
        value: Option<Item>,
        tick: Option<Tick>,
        op: Option<Op>,
        precision: Option<Precision>,
    },
}

/// A write's subject: a handle or an edge triple.
#[derive(Debug)]
pub(super) enum Subject {
    Handle(String),
    Edge(String, String, String),
}

pub(super) fn plan(yaml: &str) -> Result<Plan, FixtureError> {
    let doc = parse(yaml)?;
    let RawDoc {
        schema,
        entities,
        transactions,
        operations,
    } = doc.unwrap_or(RawDoc {
        schema: None,
        entities: None,
        transactions: None,
        operations: None,
    });
    let (schema, node_types, attr_types, schema_attr_locs, schema_type_locs, schema_loc) =
        plan_schema(schema)?;
    let entities = plan_entities(entities, &node_types)?;
    let raw_txns: Vec<RawTxnSpec> = match (transactions, operations) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                None,
                "a fixture has `transactions` or `operations`, not both",
            ));
        }
        (Some(t), None) => t
            .into_iter()
            .map(|NoTag(t)| {
                let loc = loc_of(t.referenced);
                let RawTxn { tick, ops } = t.value;
                (loc, tick, ops.into_iter().map(|o| o.0).collect())
            })
            .collect(),
        // The bare form: each op its own transaction, with no default tick.
        (None, Some(o)) => o
            .into_iter()
            .map(|NoTag(op)| (loc_of(op.referenced), None, vec![op]))
            .collect(),
        (None, None) => Vec::new(),
    };
    let total: usize = raw_txns.iter().map(|t| t.2.len()).sum();
    if total > MAX_OPS {
        return Err(invalid(
            None,
            format!("{total} ops; the limit is {MAX_OPS}"),
        ));
    }
    let mut labels = HashSet::new();
    let mut txns = Vec::with_capacity(raw_txns.len());
    for (ti, (txn_loc, tick, ops)) in raw_txns.into_iter().enumerate() {
        txns.push(plan_txn(ti, txn_loc, tick, ops, &mut labels)?);
    }
    // Check handle declarations before load_fixture_to creates the log.
    // References and scalar strings in the fixture are not declarations.
    if !node_types.iter().any(|t| t == kala_core::SYSTEM_NODE_TYPE) {
        for (ty, handles) in &entities {
            for (handle, loc) in handles {
                let entity_err = |e| {
                    store(None, e).with_loc(*loc).with_context(Some(format!(
                        "entity {} `{}`",
                        Echo(ty),
                        Echo(handle)
                    )))
                };
                check_undotted_name(handle).map_err(entity_err)?;
                check_handle_is_not_an_id(handle).map_err(entity_err)?;
            }
        }
        for p in txns.iter().flat_map(|txn| &txn.ops) {
            if let POp::Create { handle, .. } = &p.op {
                let op_err = |e| {
                    store(Some(p.at.clone()), e)
                        .with_loc(p.loc)
                        .with_context(p.context.clone())
                };
                check_undotted_name(handle).map_err(op_err)?;
                check_handle_is_not_an_id(handle).map_err(op_err)?;
            }
        }
    }
    Ok(Plan {
        schema,
        attr_types,
        schema_attr_locs,
        schema_type_locs,
        schema_loc,
        entities,
        txns,
        labels,
    })
}

fn plan_txn(
    ti: usize,
    txn_loc: Option<SourceLoc>,
    tick: Option<serde_saphyr::Spanned<Scalar>>,
    ops: Vec<serde_saphyr::Spanned<RawOp>>,
    labels: &mut HashSet<String>,
) -> Result<PTxn, FixtureError> {
    if ops.len() > MAX_OPS_PER_TXN {
        let loc = ops
            .get(MAX_OPS_PER_TXN)
            .and_then(|o| loc_of(o.referenced))
            .or(txn_loc);
        return Err(invalid(
            Some(OpRef {
                txn: ti,
                op: MAX_OPS_PER_TXN,
                label: None,
            }),
            format!(
                "{} ops in one transaction; the limit is {MAX_OPS_PER_TXN}",
                ops.len()
            ),
        )
        .with_loc(loc));
    }
    let tick = match tick {
        None => None,
        Some(s) => {
            let loc = loc_of(s.referenced).or(txn_loc);
            Some(to_tick(&s.value).map_err(|m| {
                invalid(None, format!("`tick` {m}"))
                    .with_loc(loc)
                    .with_context(Some(format!("transaction #{}", ti + 1)))
            })?)
        }
    };
    let mut planned = Vec::with_capacity(ops.len());
    for (oi, raw) in ops.into_iter().enumerate() {
        let item = plan_op(ti, oi, raw)?;
        if let POp::Write { label: Some(l), .. } = &item.op
            && !labels.insert(l.clone())
        {
            return Err(
                err(Some(item.at), FixtureErrorKind::DuplicateLabel(l.clone()))
                    .with_loc(item.loc)
                    .with_context(item.context),
            );
        }
        planned.push(item);
    }
    Ok(PTxn { tick, ops: planned })
}

/// A name (handle, label, node type) from a scalar: a string of at most
/// [`MAX_NAME_BYTES`] bytes.
pub(super) fn to_name(s: &Scalar, what: &str) -> Result<String, String> {
    match s {
        Scalar::Str(v) if v.len() <= MAX_NAME_BYTES => Ok(v.clone()),
        Scalar::Str(v) => Err(format!(
            "{what} is {} bytes; the limit is {MAX_NAME_BYTES}",
            v.len()
        )),
        other => Err(format!("{what} must be a string, not {}", other.describe())),
    }
}

/// A plain string (attribute name, schema keyword) from a scalar.
fn to_string(s: &Scalar, what: &str) -> Result<String, String> {
    s.as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{what} must be a string, not {}", s.describe()))
}

fn to_tick(s: &Scalar) -> Result<Tick, String> {
    match s {
        Scalar::Int(i) => i64::try_from(*i)
            .map(Tick)
            .map_err(|_| "is outside the i64 range".to_owned()),
        Scalar::BigInt => Err("is outside the i64 range".to_owned()),
        other => Err(format!("must be an integer, not {}", other.describe())),
    }
}

fn to_precision(s: &Scalar) -> Result<Precision, String> {
    Ok(match s.as_str() {
        Some("exact") => Precision::Exact,
        Some("day") => Precision::Day,
        Some("month") => Precision::Month,
        Some("year") => Precision::Year,
        Some("decade") => Precision::Decade,
        Some("century") => Precision::Century,
        Some("unknown-start") => Precision::UnknownStart,
        _ => {
            return Err(
                "`precision` must be one of exact, day, month, year, decade, century".to_owned(),
            );
        }
    })
}

fn to_op(s: &Scalar) -> Result<Op, String> {
    match s.as_str() {
        Some("assert") => Ok(Op::Assert),
        Some("retract") => Ok(Op::Retract),
        _ => Err("`op` must be assert or retract".to_owned()),
    }
}

/// Picks one of several keyword spellings, or says what was expected.
fn keyword<T: Copy>(s: &Scalar, field: &str, options: &[(&str, T)]) -> Result<T, String> {
    let names: Vec<&str> = options.iter().map(|o| o.0).collect();
    s.as_str()
        .and_then(|v| options.iter().find(|o| o.0 == v).map(|o| o.1))
        .ok_or_else(|| format!("`{field}` must be one of {}", names.join(", ")))
}

type SchemaPlan = (
    Schema,
    Vec<String>,
    HashMap<String, ValueType>,
    HashMap<String, Vec<Option<SourceLoc>>>,
    HashMap<String, Vec<Option<SourceLoc>>>,
    Option<SourceLoc>,
);

fn plan_schema(raw: Option<RawSchema>) -> Result<SchemaPlan, FixtureError> {
    let mut schema = Schema::new();
    let mut node_types = Vec::new();
    let mut attr_types = HashMap::new();
    let mut attr_locs: HashMap<String, Vec<Option<SourceLoc>>> = HashMap::new();
    let mut type_locs: HashMap<String, Vec<Option<SourceLoc>>> = HashMap::new();
    let Some(raw) = raw else {
        return Ok((schema, node_types, attr_types, attr_locs, type_locs, None));
    };
    let types = raw.node_types.unwrap_or_default();
    let first_type_loc = types.first().and_then(|t| loc_of(t.referenced));
    if types.len() > MAX_SCHEMA_NAMES {
        return Err(invalid(
            None,
            format!(
                "{} node types; the limit is {MAX_SCHEMA_NAMES}",
                types.len()
            ),
        )
        .with_loc(first_type_loc)
        .with_context(Some("schema node_types".to_owned())));
    }
    for (i, t) in types.iter().enumerate() {
        let loc = loc_of(t.referenced);
        let ctx = t
            .value
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| format!("schema node type `{}`", Echo(s)))
            .unwrap_or_else(|| format!("schema node type #{}", i + 1));
        let name = to_name(&t.value, "a node type name")
            .map_err(|m| invalid(None, m).with_loc(loc).with_context(Some(ctx)))?;
        type_locs.entry(name.clone()).or_default().push(loc);
        schema = schema.node_type(&name);
        node_types.push(name);
    }
    let attrs = raw.attributes.unwrap_or_default();
    let first_attr_loc = attrs.first().and_then(|a| loc_of(a.0.referenced));
    if attrs.len() > MAX_SCHEMA_NAMES {
        return Err(invalid(
            None,
            format!(
                "{} attributes; the limit is {MAX_SCHEMA_NAMES}",
                attrs.len()
            ),
        )
        .with_loc(first_attr_loc)
        .with_context(Some("schema attributes".to_owned())));
    }
    for (i, a) in attrs.iter().enumerate() {
        let loc = loc_of(a.0.referenced);
        let ctx = match a.0.value.name.as_ref().and_then(Scalar::as_str) {
            Some(n) if !n.is_empty() => format!("schema attribute `{}`", Echo(n)),
            _ => format!("schema attribute #{}", i + 1),
        };
        let def = plan_attr(&a.0.value)
            .map_err(|m| invalid(None, m).with_loc(loc).with_context(Some(ctx)))?;
        attr_locs.entry(def.name.clone()).or_default().push(loc);
        attr_types.entry(def.name.clone()).or_insert(def.value_type);
        schema = schema.attribute(def);
    }
    let schema_loc = first_type_loc.or(first_attr_loc);
    Ok((
        schema, node_types, attr_types, attr_locs, type_locs, schema_loc,
    ))
}

fn plan_attr(a: &RawAttr) -> Result<AttrDef, String> {
    let name = to_string(a.name.as_ref().ok_or("`name` is missing")?, "`name`")?;
    let value_type = keyword(
        a.value_type.as_ref().ok_or("`type` is missing")?,
        "type",
        &[
            ("bool", ValueType::Bool),
            ("i64", ValueType::I64),
            ("f64", ValueType::F64),
            ("string", ValueType::Str),
            ("ref", ValueType::Ref),
        ],
    )?;
    let kind = match &a.kind {
        None => Kind::State,
        Some(s) => keyword(s, "kind", &[("state", Kind::State), ("event", Kind::Event)])?,
    };
    let card = [("one", Cardinality::One), ("many", Cardinality::Many)];
    let cardinality = match &a.cardinality {
        None => Cardinality::One,
        Some(s) => keyword(s, "cardinality", &card)?,
    };
    let mut def = AttrDef::new(&name, value_type, kind, cardinality);
    if let Some(s) = &a.direction {
        // Set whatever the type: the store refuses a direction on a non-ref
        // attribute when the schema is given to the world.
        def = match keyword(
            s,
            "direction",
            &[("directed", false), ("bidirectional", true)],
        )? {
            false => def.directed(),
            true => def.bidirectional(),
        };
    }
    if let Some(s) = &a.inverse {
        def = def.inverse(&to_string(s, "`inverse`")?);
    }
    if let Some(s) = &a.reverse {
        def.reverse_cardinality = Some(keyword(s, "reverse", &card)?);
    }
    if let Some(s) = &a.indexed {
        match s {
            Scalar::Bool(true) => {}
            Scalar::Bool(false) => def = def.unindexed(),
            other => {
                return Err(format!(
                    "`indexed` must be true or false, not {}",
                    other.describe()
                ));
            }
        }
    }
    Ok(def)
}

fn plan_entities(
    raw: Option<RawEntities>,
    node_types: &[String],
) -> Result<EntitiesPlan, FixtureError> {
    let Some(RawEntities(raw)) = raw else {
        return Ok(Vec::new());
    };
    let mut by_type: HashMap<String, Vec<HandleDecl>> = HashMap::new();
    let mut total = 0usize;
    for (key, item) in &raw {
        let key_loc = loc_of(key.referenced);
        let ty = to_name(&key.value, "a node type name").map_err(|m| {
            invalid(None, m)
                .with_loc(key_loc)
                .with_context(Some("entities".to_owned()))
        })?;
        let type_ctx = format!("entities `{}`", Echo(&ty));
        let Handles::List(handles) = &item.value else {
            return Err(
                invalid(None, format!("`{}` must be a list of handles", Echo(&ty)))
                    .with_loc(loc_of(item.referenced).or(key_loc))
                    .with_context(Some(type_ctx)),
            );
        };
        total = total.saturating_add(handles.len());
        if total > MAX_ENTITIES {
            let overflow_loc = handles
                .last()
                .and_then(|h| loc_of(h.referenced))
                .or(key_loc);
            return Err(invalid(
                None,
                format!("more than {MAX_ENTITIES} entities; the limit is {MAX_ENTITIES}"),
            )
            .with_loc(overflow_loc)
            .with_context(Some(type_ctx)));
        }
        let mut parsed = Vec::with_capacity(handles.len());
        for h in handles {
            let h_loc = loc_of(h.referenced);
            let name = to_name(&h.value, "a handle").map_err(|m| {
                invalid(None, m)
                    .with_loc(h_loc)
                    .with_context(Some(type_ctx.clone()))
            })?;
            parsed.push((name, h_loc));
        }
        if by_type.insert(ty.clone(), parsed).is_some() {
            return Err(invalid(None, format!("`{}` is listed twice", Echo(&ty)))
                .with_loc(key_loc)
                .with_context(Some(type_ctx)));
        }
    }
    // A type the schema doesn't declare is the store's refusal, as a create
    // of that type would be.
    for (key, _) in &raw {
        if let Some(ty) = key.value.as_str()
            && !node_types.iter().any(|t| t == ty)
        {
            return Err(store(None, Error::UnknownNodeType(ty.to_owned()))
                .with_loc(loc_of(key.referenced))
                .with_context(Some(format!("entities `{}`", Echo(ty)))));
        }
    }
    // Schema order, whatever the YAML order.
    Ok(node_types
        .iter()
        .filter_map(|t| by_type.remove(t).map(|hs| (t.clone(), hs)))
        .collect())
}

fn scalar_summary(s: &Scalar) -> String {
    match s {
        Scalar::Str(v) => Echo(v).to_string(),
        Scalar::Int(i) => i.to_string(),
        Scalar::Bool(b) => b.to_string(),
        Scalar::Float(f) => f.to_string(),
        Scalar::Null => "null".to_owned(),
        Scalar::BigInt | Scalar::Other(_) => s.describe().to_owned(),
    }
}

fn subject_summary(item: &Item) -> &'static str {
    let _ = item;
    "[edge]"
}

pub(super) fn verb_str(op: Op) -> &'static str {
    verb(op)
}

fn summarize_raw_op(raw: &RawOp) -> Option<String> {
    if let Some((v, args)) = raw
        .assert
        .as_ref()
        .map(|a| ("assert", a))
        .or_else(|| raw.retract.as_ref().map(|r| ("retract", r)))
    {
        return Some(match args {
            Args::List(items) => match (items.first(), items.get(1)) {
                (Some(Item::Scalar(s)), Some(Item::Scalar(a))) if a.as_str().is_some() => {
                    format!("{v} {} :{}", scalar_summary(s), Echo(a.as_str().unwrap()))
                }
                (Some(Item::List(l)), Some(Item::Scalar(a))) if a.as_str().is_some() => {
                    format!(
                        "{v} {} :{}",
                        subject_summary(&Item::List(l.clone())),
                        Echo(a.as_str().unwrap())
                    )
                }
                (Some(Item::Scalar(s)), _) => format!("{v} {}", scalar_summary(s)),
                (Some(l @ Item::List(_)), _) => format!("{v} {}", subject_summary(l)),
                (None, _) => v.to_owned(),
            },
            Args::NotAList(_) => v.to_owned(),
        });
    }
    if let Some(args) = &raw.create {
        return Some(match args {
            Args::List(items) => match (items.first(), items.get(1)) {
                (Some(Item::Scalar(t)), Some(Item::Scalar(h))) => {
                    format!("create {} {}", scalar_summary(t), scalar_summary(h))
                }
                _ => "create".to_owned(),
            },
            Args::NotAList(_) => "create".to_owned(),
        });
    }
    raw.correct
        .as_ref()
        .map(|target| format!("correct {}", scalar_summary(target)))
}

fn plan_op(
    txn: usize,
    op: usize,
    raw: serde_saphyr::Spanned<RawOp>,
) -> Result<PlannedOp, FixtureError> {
    let at = OpRef {
        txn,
        op,
        label: None,
    };
    let loc = loc_of(raw.referenced);
    let context = summarize_raw_op(&raw.value);
    let mut raw = raw.value;
    plan_op_inner(at, loc, context.clone(), &mut raw)
        .map_err(|e| e.with_loc(loc).with_context(context))
}

fn plan_op_inner(
    at: OpRef,
    loc: Option<SourceLoc>,
    context: Option<String>,
    raw: &mut RawOp,
) -> Result<PlannedOp, FixtureError> {
    check_verb(raw, &at)?;
    if let Some((op, args)) = raw
        .assert
        .take()
        .map(|a| (Op::Assert, a))
        .or(raw.retract.take().map(|r| (Op::Retract, r)))
    {
        return plan_write(at, loc, context, op, args, raw);
    }
    if let Some(args) = raw.create.take() {
        return plan_create(at, loc, context, args, raw);
    }
    let Some(target) = raw.correct.take() else {
        // Unreachable: exactly one verb is present and it isn't any of the
        // others. Reported, never a panic.
        return Err(invalid(Some(at), "an op needs a verb"));
    };
    plan_correct(at, loc, context, target, raw)
}

fn check_verb(raw: &RawOp, at: &OpRef) -> Result<(), FixtureError> {
    let verbs = [
        raw.assert.is_some(),
        raw.retract.is_some(),
        raw.create.is_some(),
        raw.correct.is_some(),
    ];
    if verbs.iter().filter(|v| **v).count() != 1 {
        return Err(invalid(
            Some(at.clone()),
            "an op is exactly one of `assert`, `retract`, `create`, `correct`",
        ));
    }
    Ok(())
}

fn refuse_correction_fields(raw: &RawOp, at: &OpRef) -> Result<(), FixtureError> {
    if raw.delete.is_some() || raw.replace.is_some() {
        return Err(invalid(
            Some(at.clone()),
            "`delete` and `replace` belong to a `correct`",
        ));
    }
    Ok(())
}

fn plan_write(
    mut at: OpRef,
    loc: Option<SourceLoc>,
    context: Option<String>,
    op: Op,
    args: Args,
    raw: &mut RawOp,
) -> Result<PlannedOp, FixtureError> {
    // The op's own label names its position, once it is a valid label.
    let label = match &raw.label {
        None => None,
        Some(s) => Some(to_name(s, "`label`").map_err(|m| invalid(Some(at.clone()), m))?),
    };
    at.label.clone_from(&label);
    let bad = |m: String| invalid(Some(at.clone()), m);
    refuse_correction_fields(raw, &at)?;
    let (subject, attr, value) = write_args(op, args, &at)?;
    let tick = match &raw.tick {
        None => None,
        Some(s) => Some(to_tick(s).map_err(|m| bad(format!("`tick` {m}")))?),
    };
    let precision = match &raw.precision {
        None => Precision::Exact,
        Some(s) => to_precision(s).map_err(&bad)?,
    };
    Ok(PlannedOp {
        at,
        loc,
        context,
        op: POp::Write {
            op,
            subject,
            attr,
            value,
            tick,
            precision,
            label,
        },
    })
}

fn write_args(op: Op, args: Args, at: &OpRef) -> Result<(Subject, String, Item), FixtureError> {
    let bad = |m: String| invalid(Some(at.clone()), m);
    let Args::List(mut items) = args else {
        return Err(bad(format!(
            "`{}` takes a list [subject, attr, value]",
            verb(op)
        )));
    };
    if items.len() != 3 {
        return Err(bad(format!(
            "`{}` takes a list [subject, attr, value], not {} items",
            verb(op),
            items.len()
        )));
    }
    let value = items.pop().ok_or_else(|| bad("missing value".to_owned()))?;
    let attr = items.pop().ok_or_else(|| bad("missing attr".to_owned()))?;
    let subject = items
        .pop()
        .ok_or_else(|| bad("missing subject".to_owned()))?;
    let subject = to_subject(&subject).map_err(&bad)?;
    let attr = match attr {
        Item::Scalar(Scalar::Str(a)) => a,
        Item::Scalar(s) => {
            return Err(bad(format!(
                "the attribute must be a string, not {}",
                s.describe()
            )));
        }
        Item::List(_) => return Err(bad("the attribute must be a string".to_owned())),
    };
    Ok((subject, attr, value))
}

fn plan_create(
    at: OpRef,
    loc: Option<SourceLoc>,
    context: Option<String>,
    args: Args,
    raw: &mut RawOp,
) -> Result<PlannedOp, FixtureError> {
    let bad = |m: &str| invalid(Some(at.clone()), m.to_owned());
    if raw.label.is_some() {
        return Err(bad("a `create` has no label"));
    }
    if raw.tick.is_some() || raw.precision.is_some() {
        return Err(bad("`tick` and `precision` belong to an assert or retract"));
    }
    refuse_correction_fields(raw, &at)?;
    let Args::List(items) = args else {
        return Err(bad("`create` takes a list [NODE_TYPE, handle]"));
    };
    let [Item::Scalar(t), Item::Scalar(h)] = items.as_slice() else {
        return Err(bad("`create` takes a list [NODE_TYPE, handle]"));
    };
    let node_type = to_name(t, "the node type").map_err(|m| invalid(Some(at.clone()), m))?;
    let handle = to_name(h, "the handle").map_err(|m| invalid(Some(at.clone()), m))?;
    Ok(PlannedOp {
        at,
        loc,
        context,
        op: POp::Create { node_type, handle },
    })
}

fn plan_correct(
    mut at: OpRef,
    loc: Option<SourceLoc>,
    context: Option<String>,
    target: Scalar,
    raw: &mut RawOp,
) -> Result<PlannedOp, FixtureError> {
    let target =
        to_name(&target, "the corrected label").map_err(|m| invalid(Some(at.clone()), m))?;
    at.label = Some(target.clone());
    let bad = |m: &str| invalid(Some(at.clone()), m.to_owned());
    if raw.label.is_some() {
        return Err(bad("a `correct` has no label of its own"));
    }
    if raw.tick.is_some() || raw.precision.is_some() {
        return Err(bad(
            "`tick` and `precision` of a correction go inside `replace`",
        ));
    }
    let fix = match (raw.delete.take(), raw.replace.take()) {
        (Some(Scalar::Bool(true)), None) => PFix::Delete,
        (Some(_), None) => return Err(bad("`delete` must be true")),
        (None, Some(r)) => {
            let bad = |m: String| invalid(Some(at.clone()), format!("`replace`: {m}"));
            PFix::Replace {
                value: r.value,
                tick: match &r.tick {
                    None => None,
                    Some(s) => Some(to_tick(s).map_err(|m| bad(format!("`tick` {m}")))?),
                },
                op: match &r.op {
                    None => None,
                    Some(s) => Some(to_op(s).map_err(&bad)?),
                },
                precision: match &r.precision {
                    None => None,
                    Some(s) => Some(to_precision(s).map_err(&bad)?),
                },
            }
        }
        _ => {
            return Err(bad(
                "a `correct` takes exactly one of `delete: true` or `replace: {...}`",
            ));
        }
    };
    Ok(PlannedOp {
        at,
        loc,
        context,
        op: POp::Correct { label: target, fix },
    })
}

fn verb(op: Op) -> &'static str {
    match op {
        Op::Assert => "assert",
        Op::Retract => "retract",
    }
}

/// A subject: a handle, or an edge triple of three strings.
fn to_subject(item: &Item) -> Result<Subject, String> {
    match item {
        Item::Scalar(s) => Ok(Subject::Handle(to_name(s, "the subject handle")?)),
        Item::List(l) => {
            let (s, a, t) = to_triple(l)?;
            Ok(Subject::Edge(s, a, t))
        }
    }
}

/// An edge triple `[source, attr, target]` of strings (handles bounded).
pub(super) fn to_triple(l: &[Scalar]) -> Result<(String, String, String), String> {
    let [s, a, t] = l else {
        return Err(format!(
            "an edge triple is [source, attr, target], not {} items",
            l.len()
        ));
    };
    Ok((
        to_name(s, "the edge source")?,
        to_string(a, "the edge attribute")?,
        to_name(t, "the edge target")?,
    ))
}

//! Bind write parameters at the grammar positions that accept data.
use super::{Form, Tok, WriteTxn, transaction};
use crate::{DatalogError, ErrorKind, ParamKind, Span};
use kala_core::{EntryId, Value, ValueType, World};
use kala_query::{ParameterInput, QueryParams};
use std::collections::{BTreeMap, BTreeSet};

/// A syntax-checked write form whose parameters have yet to be supplied.
#[derive(Debug)]
pub struct WriteTemplate {
    prototype: WriteTxn,
    source: Option<Form>,
    uses: Vec<ParameterUse>,
    /// The text the form was read from, to locate errors raised at binding.
    text: std::sync::Arc<str>,
}

#[derive(Debug)]
pub(super) struct ParameterUse {
    name: String,
    span: Span,
    kind: Requirement,
}

#[derive(Debug)]
enum Requirement {
    Correction(EntryId),
    CorrectionParameter(String, Span),
    Attribute(String),
    Known(ParamKind),
}

impl WriteTemplate {
    pub(super) fn prepare(form: Form, text: std::sync::Arc<str>) -> Result<Self, DatalogError> {
        fn has_variable(f: &Form) -> bool {
            match f {
                Form::Atom { tok, .. } => matches!(tok, Tok::Var(_)),
                Form::Seq { items, .. } => items.iter().any(has_variable),
            }
        }

        let mut uses = Vec::new();
        let (prototype, source) = if has_variable(&form) {
            let prototype = transaction(
                form.clone(),
                false,
                &mut Bindings::Discover {
                    uses: &mut uses,
                    declarations: BTreeMap::new(),
                },
            )?;
            (prototype, Some(form))
        } else {
            (transaction(form, false, &mut Bindings::Literal)?, None)
        };
        Ok(Self {
            prototype,
            source,
            uses,
            text,
        })
    }

    /// The form's static shape for authorization and transaction-mode checks.
    /// Parameter positions contain inert placeholders. Execute the result of
    /// [Self::bind] after admission.
    pub fn prototype(&self) -> &WriteTxn {
        &self.prototype
    }

    /// Names accepted in the RUN parameter map.
    pub fn parameter_names(&self) -> impl Iterator<Item = &str> {
        self.uses.iter().map(|u| u.name.as_str())
    }

    /// Decode only correction-entry parameters first: a replacement value
    /// takes its type from the fact that its supplied entry number names.
    /// Both passes use the caller's usual transport conversion.
    pub fn bind_parameters<E>(
        &self,
        world: &World,
        mut convert: impl FnMut(&[(String, ParamKind)]) -> Result<QueryParams, E>,
        error: impl Fn(DatalogError) -> E,
    ) -> Result<QueryParams, E> {
        let entries: BTreeSet<_> = self
            .uses
            .iter()
            .filter_map(|u| match &u.kind {
                Requirement::CorrectionParameter(name, _) => Some(name),
                _ => None,
            })
            .collect();
        let targets = if entries.is_empty() {
            QueryParams::new()
        } else {
            let kinds: Vec<_> = entries
                .into_iter()
                .map(|name| (name.clone(), ParamKind::Value(ValueType::I64)))
                .collect();
            convert(&kinds)?
        };
        let kinds = self
            .parameter_kinds(world, &targets)
            .map_err(|e| error(e.locate(&self.text)))?;
        convert(&kinds.into_iter().collect::<Vec<_>>())
    }

    fn parameter_kinds(
        &self,
        world: &World,
        targets: &dyn ParameterInput,
    ) -> Result<BTreeMap<String, ParamKind>, DatalogError> {
        let mut kinds = BTreeMap::new();
        for usage in &self.uses {
            let kind = match &usage.kind {
                Requirement::Correction(entry) => correction_kind(world, *entry),
                Requirement::CorrectionParameter(name, span) => match targets.get(name) {
                    Some(Value::I64(n)) if *n >= 0 => {
                        correction_kind(world, EntryId(n.unsigned_abs()))
                    }
                    None if !targets.contains_key(name) => return Err(missing(name, *span)),
                    _ => return Err(wrong_entry(name, *span)),
                },
                Requirement::Known(kind) => kind.clone(),
                Requirement::Attribute(attr) => attribute_kind(world, attr),
            };
            let previous = kinds.entry(usage.name.clone()).or_insert(ParamKind::Scalar);
            if *previous == ParamKind::Scalar {
                *previous = kind;
            } else if *previous != kind && kind != ParamKind::Scalar {
                // One integer may be a tick, an i64 value and an f64 value
                // at once, as the literal `5` may: it is bound as an
                // integer (so a float is refused by name) and the stager
                // widens it where the attribute is f64.
                // A handle that is created and then referred to
                // (`[:create :NPC ?h] [:assert ?h …]`) is one string.
                let text = |k: &ParamKind| {
                    matches!(k, ParamKind::Reference | ParamKind::Value(ValueType::Str))
                };
                if text(previous) && text(&kind) {
                    *previous = ParamKind::Value(ValueType::Str);
                    continue;
                }
                let integer =
                    |k: &ParamKind| matches!(k, ParamKind::Tick | ParamKind::Value(ValueType::I64));
                let number = |k: &ParamKind| integer(k) || *k == ParamKind::Value(ValueType::F64);
                if number(previous) && number(&kind) && (integer(previous) || integer(&kind)) {
                    *previous = if *previous == ParamKind::Tick || kind == ParamKind::Tick {
                        ParamKind::Tick
                    } else {
                        ParamKind::Value(ValueType::I64)
                    };
                } else {
                    return Err(conflicting(&usage.name, previous, &kind, usage.span));
                }
            }
        }
        Ok(kinds)
    }

    /// Bind typed values into a parsed write. A value never becomes source text.
    pub fn bind(
        &self,
        world: &World,
        params: &dyn ParameterInput,
    ) -> Result<WriteTxn, DatalogError> {
        let mut remaining = kala_query::MAX_STAGED_BYTES;
        self.bind_with_budget(world, params, &mut remaining)
    }

    /// Like [Self::bind], with the caller's remaining allowance for bound data
    /// across all forms. Charge each occurrence before cloning its payload.
    pub fn bind_with_budget(
        &self,
        world: &World,
        params: &dyn ParameterInput,
        remaining: &mut usize,
    ) -> Result<WriteTxn, DatalogError> {
        let Some(f) = &self.source else {
            return Ok(self.prototype.clone());
        };
        self.parameter_kinds(world, params)
            .and_then(|kinds| {
                transaction(
                    f.clone(),
                    false,
                    &mut Bindings::Values {
                        kinds: &kinds,
                        params,
                        remaining,
                    },
                )
            })
            .map_err(|e| e.locate(&self.text))
    }
}

/// The value type of attribute (or inverse) `name` as `world` defines it.
/// Given a transaction's own view (`Txn::base_world`), that includes what
/// the transaction has staged so far.
fn attribute_type(world: &World, name: &str) -> Option<ValueType> {
    world.attribute(name).map(|def| def.value_type).or_else(|| {
        world
            .at_canon(world.latest_tx())
            .resolve_attribute(name)
            .ok()
            .map(|(def, _)| def.value_type)
    })
}

fn attribute_kind(world: &World, name: &str) -> ParamKind {
    attribute_type(world, name).map_or(ParamKind::Scalar, value_kind)
}

fn correction_kind(world: &World, entry: EntryId) -> ParamKind {
    world
        .fact_value_type(entry)
        .map_or(ParamKind::Scalar, value_kind)
}

fn value_kind(ty: ValueType) -> ParamKind {
    // Resolve reference data only when the transaction stages the write.
    if ty == ValueType::Ref {
        ParamKind::Reference
    } else {
        ParamKind::Value(ty)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Position<'a> {
    Reference,
    Handle,
    Tick,
    Entry,
    Attribute(&'a str),
    Correction(EntryId, Option<(&'a str, Span)>),
}

impl Position<'_> {
    fn kind(self) -> ParamKind {
        match self {
            Self::Reference => ParamKind::Reference,
            Self::Handle => ParamKind::Value(ValueType::Str),
            Self::Tick => ParamKind::Tick,
            Self::Entry => ParamKind::Value(ValueType::I64),
            Self::Attribute(_) | Self::Correction(..) => ParamKind::Scalar,
        }
    }
}

pub(super) enum Bindings<'a> {
    Literal,
    Discover {
        uses: &'a mut Vec<ParameterUse>,
        declarations: BTreeMap<String, Declared>,
    },
    Values {
        kinds: &'a BTreeMap<String, ParamKind>,
        params: &'a dyn ParameterInput,
        remaining: &'a mut usize,
    },
}

/// What an earlier operation of the form makes of an attribute name, when
/// that differs from what the world says before the form runs.
#[derive(Debug)]
pub(super) enum Declared {
    /// `[:attribute name type]`, or `[:migrate name type]`.
    Type(ValueType),
    /// `[:rename old name]`: the type the world gives `old`.
    SameAs(String),
    /// A name a rename freed: whatever the transaction's schema says when
    /// the operation is staged.
    Unsettled,
}

fn kind_name(kind: &ParamKind) -> &'static str {
    match kind {
        ParamKind::Tick | ParamKind::NullableTick => "a tick",
        ParamKind::Canon => "a canon",
        ParamKind::Entity | ParamKind::Reference | ParamKind::Value(ValueType::Ref) => "an entity",
        ParamKind::Value(ValueType::Str) => "a string",
        ParamKind::Value(ValueType::I64) => "an i64",
        ParamKind::Value(ValueType::F64) => "an f64",
        ParamKind::Value(ValueType::Bool) => "a bool",
        ParamKind::Scalar | ParamKind::Unwind(_) => "a scalar",
    }
}

fn conflicting(name: &str, first: &ParamKind, second: &ParamKind, span: Span) -> DatalogError {
    DatalogError::new(
        ErrorKind::TypeMismatch,
        Some(span),
        format!(
            "write parameter ?{name} is used both as {} and as {}; use two parameters",
            kind_name(first),
            kind_name(second)
        ),
    )
}

fn wrong_type(span: Span) -> DatalogError {
    DatalogError::new(
        ErrorKind::TypeMismatch,
        Some(span),
        "wrong type for write parameter",
    )
}

fn missing(name: &str, span: Span) -> DatalogError {
    DatalogError::new(
        ErrorKind::UnboundVariable,
        Some(span),
        format!("missing write parameter ?{name}"),
    )
}

fn wrong_entry(name: &str, span: Span) -> DatalogError {
    DatalogError::new(
        ErrorKind::TypeMismatch,
        Some(span),
        format!("write parameter ?{name} requires a non-negative entry number"),
    )
}

impl Bindings<'_> {
    /// Later operations bind against an explicit declaration in this form.
    ///
    /// Every operation that changes what a name means is followed: a
    /// declaration and a migration to a type give that type, a rename
    /// carries the old name's type to the new one and frees the old name.
    /// A parameter typed by the world as it was before the form would be
    /// converted for an attribute that no longer exists in that shape.
    pub(super) fn note_declaration(&mut self, op: &crate::ast::WriteOp) {
        use crate::ast::WriteOp;
        let Self::Discover { declarations, .. } = self else {
            return;
        };
        match op {
            WriteOp::Attribute {
                name, value_type, ..
            } => {
                declarations.insert(name.clone(), Declared::Type(*value_type));
            }
            // A migration without a type keeps the one the name has.
            WriteOp::Migrate { name, options, .. } => {
                if let Some(value_type) = options.value_type {
                    declarations.insert(name.clone(), Declared::Type(value_type));
                }
            }
            WriteOp::Rename { old, new, .. } => {
                let carried = declarations
                    .remove(old)
                    .unwrap_or_else(|| Declared::SameAs(old.clone()));
                declarations.insert(new.clone(), carried);
                declarations.insert(old.clone(), Declared::Unsettled);
            }
            _ => {}
        }
    }

    /// During discovery substitute inert typed data; running the ordinary grammar
    /// still checks every structural position before any binding or staging.
    pub(super) fn take(
        &mut self,
        f: &Form,
        position: Position<'_>,
    ) -> Result<Option<Value>, DatalogError> {
        let Form::Atom {
            tok: Tok::Var(name),
            span,
        } = f
        else {
            return Ok(None);
        };
        let value = match self {
            Self::Literal => return Ok(None),
            Self::Discover { uses, declarations } => {
                let kind = position.kind();
                let sample = match kind {
                    ParamKind::Tick | ParamKind::Value(ValueType::I64) => Value::I64(0),
                    _ => Value::Str(String::new()),
                };
                uses.push(ParameterUse {
                    name: name.clone(),
                    span: *span,
                    kind: match position {
                        Position::Correction(_, Some((name, span))) => {
                            Requirement::CorrectionParameter(name.to_owned(), span)
                        }
                        Position::Correction(entry, None) => Requirement::Correction(entry),
                        Position::Attribute(name) => match declarations.get(name) {
                            None => Requirement::Attribute(name.to_owned()),
                            Some(Declared::Type(ty)) => Requirement::Known(value_kind(*ty)),
                            Some(Declared::SameAs(old)) => Requirement::Attribute(old.clone()),
                            Some(Declared::Unsettled) => Requirement::Known(ParamKind::Scalar),
                        },
                        _ => Requirement::Known(kind),
                    },
                });
                sample
            }
            Self::Values {
                kinds,
                params,
                remaining,
            } => {
                let v = params.get(name).ok_or_else(|| {
                    if params.contains_key(name) {
                        wrong_type(*span)
                    } else {
                        missing(name, *span)
                    }
                })?;

                let correct = match kinds.get(name).ok_or_else(|| missing(name, *span))? {
                    ParamKind::Tick => matches!(v, Value::I64(_)),
                    ParamKind::Value(ty) => v.value_type() == *ty,
                    // A handle, or an ID the transport read from ID syntax.
                    ParamKind::Reference => matches!(v, Value::Str(_) | Value::Ref(_)),
                    ParamKind::Scalar => true,
                    _ => false,
                };
                if matches!(position, Position::Entry) && matches!(v, Value::I64(n) if *n < 0) {
                    return Err(wrong_entry(name, *span));
                }
                if !correct {
                    return Err(wrong_type(*span));
                }
                let size = match v {
                    Value::Str(s) => s.len(),
                    _ => 8,
                };
                **remaining = remaining.checked_sub(size).ok_or_else(|| {
                    DatalogError::limit(
                        Some(*span),
                        "expanded write parameters exceed the transaction byte limit",
                    )
                })?;
                v.clone()
            }
        };
        Ok(Some(value))
    }
}

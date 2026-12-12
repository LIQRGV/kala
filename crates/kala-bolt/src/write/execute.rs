//! Executes authorized write requests and returns their rows and summary.
use crate::{
    error::{Failure, INVALID},
    message::Map,
    query,
    registry::Registry,
    result_stream::{RunResult, run_success},
    server::ServerConfig,
    transaction::{Options, Transaction},
    write,
};
use kala_core::OwnedTxn;
use kala_lang::write::StagedWrite;
use std::{
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

/// Inputs from the session for one RUN whose write access has been checked.
pub(crate) struct Execution<'a> {
    pub db: &'a str,
    pub registry: &'a Registry,
    pub config: &'a ServerConfig,
    pub options: &'a Options,
    pub transaction: Option<&'a mut Transaction>,
    pub privileges: write::Privileges,
    pub deadline: Instant,
    pub connection_id: u64,
    pub principal: &'a str,
    pub host: &'a str,
}

#[derive(Clone, Copy)]
struct WriteContext<'a> {
    db: &'a str,
    registry: &'a Registry,
    config: &'a ServerConfig,
    options: &'a Options,
    privileges: write::Privileges,
    deadline: Instant,
    connection_id: u64,
    principal: &'a str,
    host: &'a str,
}

impl<'a> WriteContext<'a> {
    fn remaining_busy_timeout(self) -> Duration {
        self.config
            .tx_limits()
            .busy_timeout
            .min(self.deadline.saturating_duration_since(Instant::now()))
    }

    fn open_tx_writer(self, tx: &mut Transaction) -> Result<&mut OwnedTxn, Failure> {
        let account = format!("{}@{}", self.principal, self.host);
        tx.writer(self.registry, self.config, &account, self.privileges.admin)
    }

    fn run_autocommit_txn<R>(
        self,
        world: &mut kala_core::World,
        stage: impl FnOnce(&mut kala_core::Txn<'_>) -> Result<R, Failure>,
        staged_of: impl Fn(&R) -> &[StagedWrite],
    ) -> Result<(R, kala_core::CommitResult), Failure> {
        let mut tx = world.begin();
        tx.set_concurrency(self.options.concurrency.core_mode());
        tx.set_deadline(self.deadline);
        tx.set_schema_additions_only(!self.privileges.admin);
        let state = stage(&mut tx)?;
        if Instant::now() >= self.deadline {
            return Err(write::timeout());
        }
        let result = tx
            .commit()
            .map_err(|e| write::commit_error(world, e, staged_of(&state), self.privileges.read))?;
        write::log_commit(
            self.connection_id,
            Some(self.principal),
            self.db,
            &result,
            1,
        );
        Ok((state, result))
    }
}

impl<'a> Execution<'a> {
    fn into_parts(self) -> (WriteContext<'a>, Option<&'a mut Transaction>) {
        let ctx = WriteContext {
            db: self.db,
            registry: self.registry,
            config: self.config,
            options: self.options,
            privileges: self.privileges,
            deadline: self.deadline,
            connection_id: self.connection_id,
            principal: self.principal,
            host: self.host,
        };
        (ctx, self.transaction)
    }

    pub fn cypher(
        self,
        statement: &kala_lang::write::WriteStatement,
        policy: kala_lang::ParamPolicy,
        given: &Map,
        text_len: usize,
        flag: &AtomicBool,
    ) -> Result<RunResult, Failure> {
        use kala_lang::write::{compile_statement, run_statement, stage_statement_with_limit};
        let (ctx, transaction) = self.into_parts();
        let db = ctx.db;
        let options = ctx.options;
        let held = ctx.privileges;
        let deadline = ctx.deadline;
        let fields = statement.fields();
        let rw = statement.has_reading_part() || !fields.is_empty();
        let prior = transaction.as_ref().map_or(0, |tx| tx.forms.len());
        let write_limits = ctx.config.write_limits();
        let message_limits = ctx.config.message_limits();
        write::admit_needs(
            write::WriteRequirements {
                read: statement.requires_read(),
                admin: false,
                disallowed_concurrency_change: false,
            },
            prior,
            write_limits.max_transaction_forms,
            held,
        )?;
        let stop = query::Stop { flag, deadline };
        let max = message_limits.max_message_bytes;
        let depth = message_limits.max_depth;
        // RUN publishes its field names before PULL. Verify that response
        // fits before we append anything, even for a long quoted alias.
        let header = run_success(&fields, i64::MAX);
        crate::packstream::encode_with_limits(&header, max, depth)
            .map_err(|_| Failure::new(INVALID, "RETURN column names exceed the message limit"))?;
        // Parameters take the kinds the reading part's compilation computed,
        // as for a read query: a handle given for a ref position resolves to
        // its entity, and a wrongly typed value is refused before evaluation.
        let prepare = |world: &kala_core::World, limits: kala_query::Limits| {
            let compiled = compile_statement(world, statement)
                .map_err(|e| write::statement_error(e, held.read))?;
            let params = query::parameters(world, compiled.parameter_kinds(), given, policy)?;
            let run = kala_query::RunOptions::new(limits)
                .with_result_rows(write_limits.max_write_rows)
                .with_cancel(flag)
                .with_deadline(deadline);
            let input = query::until(deadline, |_| {
                run_statement(world, statement, compiled, &params, run)
                    .map_err(|e| write::statement_error(e, held.read))
            })?;
            Ok::<_, Failure>((params, input))
        };
        let input_bytes = write_input_bytes(text_len, given, write_limits.max_transaction_bytes)?;
        let full = kala_query::Limits::default();
        if let Some(tx) = transaction {
            write::charge(
                &mut tx.bytes,
                input_bytes,
                write_limits.max_transaction_bytes,
            )?;
            let (params, input) = prepare(tx.read_view()?, full)?;
            // Pin BEGIN even for the one empty input row of a blind CREATE.
            // A later MATCH reads that same snapshot.
            tx.record(input.reads(), rw);
            let owned = ctx.open_tx_writer(tx)?;
            let (output, staged, retained_bytes) = owned.with(|t| {
                let result = stage_statement_with_limit(
                    t,
                    statement,
                    input,
                    &params,
                    write_limits.max_write_primitives,
                )
                .map_err(|e| write::statement_error(e, held.read))?;
                let output = query::render(
                    query::RenderWorld::Staged(t),
                    fields,
                    result.rows,
                    result.tick,
                    Default::default(),
                    query::RenderOptions::write(stop, max, depth, &result.row_ticks)
                        .with_element_ids(&result.provisional_element_ids),
                )?;
                Ok::<_, Failure>((output, result.staged, result.retained_bytes))
            })?;
            write::charge(
                &mut tx.bytes,
                retained_bytes,
                write_limits.max_transaction_bytes,
            )?;
            let kind = if rw {
                "rw"
            } else if statement.schema_only() {
                "s"
            } else {
                "w"
            };
            tx.cypher_forms.push(tx.forms.len());
            tx.forms.push(staged);
            Ok(RunResult::typed(output, kind))
        } else {
            // Where the reading part runs. A write never replays the log to
            // get a snapshot (`Registry::cached_at_least` only ever applies
            // the log's tail to the cached one):
            //
            // - A blind statement (nothing but CREATE or a constraint, no
            //   RETURN) has no reading part to speak of, one empty row: it
            //   takes no snapshot and is compiled on the writer.
            // - A statement that reads, in the default mode, reads the
            //   cached reader snapshot BEFORE the database's writer is
            //   taken, when that snapshot is the current committed state:
            //   however heavy the reading part is, no other writer waits
            //   for it. A commit that lands between this read and the stage
            //   below is checked precisely: staging records the read keys
            //   as read at the snapshot's tx (`Txn::set_read_version`), so
            //   only a commit that touched what was read is a conflict
            //   (transient: drivers retry it).
            // - Otherwise (no current snapshot to be had without a replay,
            //   or weak mode, which checks no reads and so must not read a
            //   state a commit may have overtaken) the reading part runs on
            //   the writer, under the mutex, within `UNDER_WRITER_STEPS`.
            let reads = statement.requires_read();
            let snapshot = if reads && options.concurrency.can_read_before_writer() {
                ctx.registry.cached_at_least(db, options.bookmark)?
            } else {
                None
            };
            let early = match snapshot {
                Some(snapshot) => {
                    let (params, input) = prepare(&snapshot, full)?;
                    // A statement that read lands its tick-less writes on
                    // the latest tick its reading part saw.
                    let seen = (snapshot.latest_tx().0, snapshot.latest_tick());
                    drop(snapshot);
                    #[cfg(feature = "test-hooks")]
                    if let Some(hook) = &ctx.config.after_statement_read {
                        (hook.0)();
                    }
                    Some((params, input, seen))
                }
                None => None,
            };
            let pinned = early.as_ref().map_or(0, |(_, _, (tx, _))| *tx);
            let (output, summary) = ctx.registry.write(
                db,
                ctx.remaining_busy_timeout(),
                options.bookmark.max(pinned),
                |world| {
                    let (mut staged, result) = ctx.run_autocommit_txn(
                        world,
                        |tx| {
                            let (params, input) = match early {
                                Some((params, input, (_, tick))) => {
                                    tx.set_start_tick(tick);
                                    (params, input)
                                }
                                None => {
                                    // Other writers wait while this runs, so a
                                    // reading part gets a tenth of a query's steps;
                                    // staging then has the whole statement's budget
                                    // again, as on the other path.
                                    let limits = kala_query::Limits {
                                        max_steps: if reads { UNDER_WRITER_STEPS } else { full.max_steps },
                                        ..full
                                    };
                                    let (params, input) = prepare(tx.base_world(), limits)?;
                                    (params, input.with_stage_limits(full))
                                }
                            };
                            let staged = stage_statement_with_limit(
                                tx,
                                statement,
                                input,
                                &params,
                                write_limits.max_write_primitives,
                            )
                            .map_err(|e| write::statement_error(e, held.read))?;
                            // Render RETURN from the staged transaction before the
                            // durable append, under the limits the real rendering
                            // has: a result that cannot be sent refuses the
                            // statement while nothing is committed. Final IDs can
                            // only be a few digits wider (a commit renumbering over
                            // another process's writes), hence the margin.
                            let mut total = input_bytes;
                            write::charge(&mut total, staged.retained_bytes, write_limits.max_transaction_bytes)?;
                            if !fields.is_empty() {
                                query::render(
                                    query::RenderWorld::Staged(tx),
                                    fields.clone(),
                                    staged.rows.clone(),
                                    staged.tick,
                                    Default::default(),
                                    query::RenderOptions::write(stop, max.saturating_sub(64), depth, &staged.row_ticks)
                                        .preview(),
                                )?;
                            }
                            Ok(staged)
                        },
                        |staged| std::slice::from_ref(&staged.staged),
                    )?;
                    let outcome = if result.committed {
                        "write committed"
                    } else {
                        "write completed without changes"
                    };
                    // Past the append nothing is retryable: a failure the
                    // preview could not see is reported as committed.
                    let after_commit = || {
                        Failure::new(
                            crate::error::STORE,
                            format!(
                                "{outcome} at tx {} (bookmark kala:{db}:{}); RETURN could not be rendered",
                                result.tx.0, result.tx.0
                            ),
                        )
                    };
                    let rows = staged
                        .committed_rows(world, &result.ids)
                        .map_err(|_| after_commit())?;
                    let output = query::render(
                        query::RenderWorld::Snapshot(world, result.tx),
                        fields,
                        rows,
                        staged.tick,
                        Default::default(),
                        query::RenderOptions::write(stop, max, depth, &staged.row_ticks),
                    )
                    .map_err(|_| after_commit())?;
                    let ops = staged.staged.clone().complete(&result).ops;
                    let form = StagedWrite {
                        ops,
                        ..staged.staged
                    };
                    let mut summary = write::Summary::new(max).with_compact(options.compact_summary);
                    summary.add(world, &result, std::slice::from_ref(&form), held.read);
                    summary.operations(1, &form.ops);
                    Ok((output, summary.metadata(db, rw, max, depth)))
                },
            )?;
            Ok(RunResult::with_summary(output, summary))
        }
    }
    pub fn datalog(
        self,
        text: &str,
        given: &Map,
        policy: kala_lang::ParamPolicy,
    ) -> Result<RunResult, Failure> {
        let (ctx, transaction) = self.into_parts();
        let db = ctx.db;
        let options = ctx.options;
        let held = ctx.privileges;
        let read = held.read;
        let write_limits = ctx.config.write_limits();
        let message_limits = ctx.config.message_limits();
        let input_bytes = write_input_bytes(text.len(), given, write_limits.max_transaction_bytes)?;
        let templates = kala_lang::write::prepare_write_forms(text)
            .map_err(write::parse_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(write::parse_error)?;
        let used: std::collections::BTreeSet<_> =
            templates.iter().flat_map(|t| t.parameter_names()).collect();
        // A name is part of the request's shape, not a value: say which.
        if let Some(unused) = given.keys().find(|k| !used.contains(k.as_str())) {
            return Err(Failure::new(
                INVALID,
                format!(
                    "unknown parameter ?{} for write forms",
                    crate::error::escape(unused)
                ),
            ));
        }
        // A missing parameter needs no schema to detect: refuse the whole
        // RUN for it before any form is staged or committed.
        if let Some(name) = used.iter().find(|name| !given.contains_key(**name)) {
            return Err(Failure::new(
                crate::error::MISSING,
                format!("missing parameter `?{}`", crate::error::escape(name)),
            ));
        }
        // A parameter's type follows the attribute it is written to, so a
        // form is bound just before it is staged, against the schema its
        // transaction sees (`Txn::base_world`): declarations staged by
        // earlier forms of an explicit transaction, or committed by earlier
        // forms of the same auto-commit RUN, included.
        let bind = |world: &kala_core::World,
                    template: &kala_lang::write::WriteTemplate,
                    remaining: &mut usize| {
            template
                .bind_parameters(
                    world,
                    |kinds| query::parameters(world, kinds, given, policy),
                    form_binding_error,
                )
                .and_then(|params| {
                    template
                        .bind_with_budget(world, &params, remaining)
                        .map_err(form_binding_error)
                })
                .map_err(|e| write::parameter_binding_error(e, read))
        };
        let mut output = write::output();
        let max_message = message_limits.max_message_bytes;
        let max_depth = message_limits.max_depth;
        if let Some(tx) = transaction {
            write::charge(
                &mut tx.bytes,
                input_bytes,
                write_limits.max_transaction_bytes,
            )?;
            for (index, template) in templates.iter().enumerate() {
                write::admit(
                    template.prototype(),
                    tx.forms.len() + index,
                    write_limits.max_transaction_forms,
                    tx.mode_set,
                    held,
                )?;
            }
            let mut remaining = write_limits.max_transaction_bytes - tx.bytes;
            // Source text already covers the ordinary literal effects. Charge
            // the extra retained state when a small request expands at staging.
            let mut covered = input_bytes;
            let mut data = false;
            for (index, template) in templates.iter().enumerate() {
                let expires = tx.deadline;
                let owned = ctx.open_tx_writer(tx)?;
                let (staged, retained) = owned.with(|t| {
                    t.set_deadline(expires);
                    let form = bind(t.base_world(), template, &mut remaining)?;
                    write::stage(t, &form, read, write_limits.max_write_primitives)
                })?;
                write::consume(
                    &mut remaining,
                    retained.saturating_sub(covered),
                    write_limits.max_transaction_bytes,
                )?;
                covered = covered.saturating_sub(retained);
                data |= staged.ops.iter().any(|op| write::writes_data(op.kind));
                // Label using the transaction so provisional node types resolve.
                owned.with(|t| {
                    write::rows(
                        &mut output,
                        &staged.ops,
                        index + 1,
                        read,
                        |id| t.format_id(id),
                        max_message,
                        max_depth,
                    )
                })?;
                tx.forms.push(staged);
            }
            tx.bytes = write_limits.max_transaction_bytes - remaining;
            let kind = if tx.summary_reads {
                "rw"
            } else if data {
                "w"
            } else {
                "s"
            };
            Ok(RunResult::typed(output, kind))
        } else {
            // Each form is its own transaction, the first of it.
            for template in &templates {
                write::admit(
                    template.prototype(),
                    0,
                    write_limits.max_transaction_forms,
                    false,
                    held,
                )?;
            }
            let mut summary =
                write::Summary::new(max_message).with_compact(options.compact_summary);
            ctx.registry.write(
                db,
                ctx.remaining_busy_timeout(),
                options.bookmark,
                |world| {
                    let mut remaining = write_limits.max_transaction_bytes - input_bytes;
                    let mut committed = 0;
                    for (index, template) in templates.iter().enumerate() {
                        let prior = committed;
                        let result = (|| {
                            if Instant::now() >= ctx.deadline {
                                return Err(write::timeout());
                            }
                            let (staged, result) = ctx.run_autocommit_txn(
                                world,
                                |tx| {
                                    let form = bind(tx.base_world(), template, &mut remaining)?;
                                    let (staged, retained) = write::stage(
                                        tx,
                                        &form,
                                        read,
                                        write_limits.max_write_primitives,
                                    )?;
                                    // Each auto-commit form releases its expanded staged state at commit.
                                    let mut available = remaining;
                                    write::consume(
                                        &mut available,
                                        retained.saturating_sub(input_bytes),
                                        write_limits.max_transaction_bytes,
                                    )?;
                                    // Check record size before durable append; final IDs have fixed encoding bounds.
                                    let mut preview = write::output();
                                    let mut preview_ops = staged.ops.clone();
                                    for op in &mut preview_ops {
                                        op.entries =
                                            vec![kala_core::EntryId(i64::MAX as u64); op.changed];
                                    }
                                    write::rows(
                                        &mut preview,
                                        &preview_ops,
                                        index + 1,
                                        read,
                                        |id| tx.format_id(id),
                                        max_message.saturating_sub(64),
                                        max_depth,
                                    )?;
                                    if output.encoded_bytes.saturating_add(preview.encoded_bytes)
                                        > write::MAX_STAGED_BYTES
                                    {
                                        return Err(Failure::new(
                                            INVALID,
                                            "write result exceeds the 16 MiB result limit",
                                        ));
                                    }
                                    Ok(staged)
                                },
                                std::slice::from_ref,
                            )?;
                            committed += usize::from(result.committed);
                            let report = staged.clone().complete(&result);
                            summary.add(
                                world,
                                &result,
                                &[StagedWrite {
                                    ops: report.ops.clone(),
                                    ..staged
                                }],
                                read,
                            );
                            write::rows(
                                &mut output,
                                &report.ops,
                                index + 1,
                                read,
                                |id| world.format_id(id),
                                max_message,
                                max_depth,
                            )
                            .map_err(|_| {
                                Failure::new(
                                    crate::error::STORE,
                                    "write committed; result could not be encoded",
                                )
                            })?;
                            Ok(())
                        })();
                        if let Err(failure) = result {
                            return Err(write::form_failed(
                                failure,
                                index + 1,
                                prior,
                                committed,
                                db,
                                summary.tx,
                            ));
                        }
                    }
                    Ok(())
                },
            )?;
            Ok(RunResult::with_summary(
                output,
                summary.metadata(db, false, max_message, max_depth),
            ))
        }
    }
}

/// The step budget of an auto-commit Cypher write's reading part when it
/// has to run on the writable handle, i.e. while every other writer of the
/// database waits: a tenth of a query's default (10,000,000). The rows it
/// may hand to the write clauses (10,000) and the statement's deadline bound
/// it as everywhere else.
const UNDER_WRITER_STEPS: u64 = 1_000_000;

fn write_input_bytes(text: usize, params: &Map, limit: usize) -> Result<usize, Failure> {
    let mut total = text;
    let bytes = crate::packstream::map_size(params, limit).map_err(|_| {
        Failure::new(
            INVALID,
            format!("parameters exceed the {limit}-byte transaction limit"),
        )
    })?;
    write::charge(&mut total, bytes, limit)?;
    Ok(total)
}

fn form_binding_error(e: kala_lang::write::FormError) -> Failure {
    use kala_lang::write::FormErrorKind;
    let code = match e.kind {
        FormErrorKind::TypeMismatch => crate::error::TYPE,
        FormErrorKind::UnboundVariable => crate::error::MISSING,
        FormErrorKind::Limit => INVALID,
        _ => crate::error::SYNTAX,
    };
    Failure::new(code, e.to_string())
}

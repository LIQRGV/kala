//! Author-time corrections (`correct`, deletion, revision, key movement) on [`Txn`].

use super::write::check_entry_size;
use super::{FactRequest, Staged, Target, Txn};
use crate::error::Error;
use crate::key;
use crate::log::{EntryBody, EntryId};
use crate::overlap::Warnings;
use crate::tick::Tick;
use crate::world::concurrency::Call;
use crate::world::index::{has_key, op_at_tick};
use crate::world::{Correction, DeprecatedWrites, FactDef, TxId, World, WriteResult};

impl Txn<'_> {
    /// Stages a correction of the committed fact entry `entry`: see
    /// [`World::correct`]. Nothing is visible until [`Txn::commit`], whose
    /// result lists the correction's entry IDs (this result's `entries` is
    /// empty).
    ///
    /// Fails (poisoning the transaction) as [`World::correct`] does, judged
    /// against the committed world plus this transaction's staged entries,
    /// and with [`Error::TxnKeyConflict`] if this transaction already staged
    /// an entry at the corrected key (e.g. it corrected the same chain
    /// before, even if this correction would be a no-op) or at a replaced
    /// fact's new key.
    pub fn correct(&mut self, entry: EntryId, c: Correction) -> Result<WriteResult, Error> {
        let recorded = self.s.tracking.track.then(|| c.clone());
        // The committed chain as this transaction sees it (staging changes
        // nothing committed, so before or after the call is the same).
        let chain = (self.s.tracking.track && !self.s.tracking.nested)
            .then(|| self.world.correction_target(entry).ok())
            .flatten()
            .map(|target| (target.base, target.chain.rev));
        self.recorded(
            |_| Call::Correct {
                entry,
                correction: recorded.unwrap_or(Correction::Delete),
                chain,
            },
            |txn| txn.correct_inner(entry, c),
        )
    }

    fn correct_inner(&mut self, entry: EntryId, c: Correction) -> Result<WriteResult, Error> {
        self.guard(|txn| {
            let target = txn.world.correction_target(entry)?;
            // A correction acts on the chain's current fact: it read it.
            txn.note_chain(target.base, entry, target.fact.attr);
            let attr = txn.world.catalog.attributes[target.fact.attr.0 as usize]
                .name
                .clone();
            txn.check_correctable(&target, &attr)?;
            let (value, tick, op, precision) = match c {
                Correction::Delete => return txn.stage_deletion(target),
                Correction::Replace {
                    value,
                    tick,
                    op,
                    precision,
                } => (value, tick, op, precision),
            };
            // The one rule for an integer where an f64 is declared, here
            // where the corrected fact's type is known: every caller (the
            // native API, the fixture loader, each language) agrees, and
            // a replay of this call applies it again.
            let declared = txn.world.catalog.attributes[target.fact.attr.0 as usize].value_type;
            let value = value.map(|v| v.widened_for(declared));
            // The new fact is the current one with the given fields
            // replaced, validated like a write. The subject is the current
            // fact's (stored) entity; a bidirectional pair is renormalised,
            // which may swap it with the value.
            let current = &target.fact;
            let new = txn.world.prepare_fact(
                &txn.s.staging.ids,
                FactRequest {
                    entity: current.entity,
                    attr: &attr,
                    value: value.as_ref().unwrap_or(&target.value),
                    tick: tick.unwrap_or(current.tick),
                    op: op.unwrap_or(current.op),
                    precision: precision.unwrap_or_else(|| current.precision.at_known_tick(tick)),
                    deprecated: DeprecatedWrites::Correction,
                },
            )?;
            if attr == crate::RETIRED_ATTRIBUTE {
                return Err(Error::Schema(
                    "undo the retirement with a delete correction before retiring at a different tick"
                        .into(),
                ));
            }
            txn.validate_lifetime(&new)?;
            check_entry_size(&attr, &new)?;
            let same_key = (new.entity, &new.value, new.tick)
                == (current.entity, &current.value, current.tick);
            if same_key {
                txn.revise_in_place(target, new)
            } else {
                txn.move_fact(target, new, attr)
            }
        })
    }

    /// The checks every correction of `target` (a chain's current fact, of
    /// the attribute named `attr`) passes before anything is staged.
    fn check_correctable(&self, target: &Target, attr: &str) -> Result<(), Error> {
        let current = &target.fact;
        // Judged against the committed chain: if this transaction already
        // corrected it, that state is stale, so refuse before anything
        // else (a "no-op" against stale state could be a real change).
        if has_key(&self.s.staging.staged, current) {
            return Err(Error::TxnKeyConflict {
                entity: current.entity,
                attr: attr.to_owned(),
                tick: current.tick,
            });
        }
        // Every correction entry carries the current value (a `DELETED`
        // marker) or a value derived from it, so the current value must
        // fit a correction entry before anything is staged. A value that
        // fit only as a plain fact (a crafted log) is refused here with
        // the typed error, not later by the log writer.
        check_entry_size(attr, current)
    }

    /// [`Correction::Delete`]: stages a `DELETED` marker at the key of the
    /// chain's current fact.
    fn stage_deletion(&mut self, target: Target) -> Result<WriteResult, Error> {
        let tick = target.fact.tick;
        self.stage(Staged::Deleted {
            of: target.base,
            rev: target.next_rev()?,
            fact: target.fact,
        });
        Ok(written(1, tick))
    }

    /// A replace that keeps the key: stages `new` as the chain's `Revised`
    /// entry, unless nothing changed.
    fn revise_in_place(&mut self, target: Target, new: FactDef) -> Result<WriteResult, Error> {
        let tick = new.tick;
        if (new.op, new.precision) == (target.fact.op, target.fact.precision) {
            // Nothing changed: find-then-act, nothing staged.
            return Ok(written(0, tick));
        }
        // The chain's own entry is the current one at its key, so
        // changing the op or the precision there can't conflict
        // with anything else.
        self.intern_edge(&new)?;
        self.stage(Staged::Revised {
            of: target.base,
            rev: target.next_rev()?,
            fact: new,
        });
        Ok(written(1, tick))
    }

    /// A replace that moves the key (tick or value): stages a `DELETED`
    /// marker at the old key and, unless the new key already says the same,
    /// the `Revised` fact `new` at the new one. `attr` names the attribute
    /// for the errors.
    fn move_fact(
        &mut self,
        target: Target,
        new: FactDef,
        attr: String,
    ) -> Result<WriteResult, Error> {
        let tick = new.tick;
        let of = target.base;
        // A moved key: the same-tick rule at the new key, judged at the
        // latest canon plus the staged entries. The hold-based no-op
        // rules don't apply: this changes what canon says, not the story.
        let layers = [&self.world.indexes.e_index, &self.s.staging.staged];
        let mut prefix = key::e_value_prefix(new.entity, new.attr, new.key_value());
        let there = op_at_tick(&layers, &mut prefix, new.tick, TxId(u64::MAX));
        match there {
            Some(stored) if stored != new.op => Err(Error::SameTickConflict {
                entity: new.entity,
                attr,
                tick,
            }),
            Some(_) => {
                // The new key already says this: only the old key goes.
                self.stage(Staged::Deleted {
                    of,
                    rev: target.next_rev()?,
                    fact: target.fact,
                });
                Ok(written(1, tick))
            }
            None => {
                if has_key(&self.s.staging.staged, &new) {
                    return Err(Error::TxnKeyConflict {
                        entity: new.entity,
                        attr,
                        tick,
                    });
                }
                let rev = target.next_rev()?;
                self.intern_edge(&new)?;
                self.stage(Staged::Deleted {
                    of,
                    rev,
                    fact: target.fact,
                });
                self.stage(Staged::Revised { of, rev, fact: new });
                Ok(written(2, tick))
            }
        }
    }
}

fn written(changed: usize, tick: Tick) -> WriteResult {
    WriteResult {
        changed,
        tick,
        entries: Vec::new(),
        edges: Vec::new(),
        warnings: Warnings::default(),
        schema: Vec::new(),
    }
}

impl World {
    /// Resolves the target of a correction of `entry` (a base `Fact` or any
    /// `Revised` entry of its chain): the chain's base entry, its state and
    /// its current fact (as stored, encoded). Changes nothing.
    pub(in crate::world) fn correction_target(&self, entry: EntryId) -> Result<Target, Error> {
        let info = self
            .journal
            .kept_entry(entry)
            .ok_or(Error::UnknownEntry(entry))?;
        let base = match info.body {
            EntryBody::Fact { .. } => entry,
            // A Revised entry always names its chain's base (replay checks it).
            EntryBody::Revised { of, .. } => of,
            _ => return Err(Error::NotAFact(entry)),
        };
        let chain = self.journal.chain(base);
        let current = chain.current.ok_or(Error::AlreadyDeleted(entry))?;
        let (entity, attr, value, tick, op, precision) = self.journal.current_fact(current);
        // A committed fact's value was encoded once before; it encodes.
        let mut fact = self.stored_fact_def(entity, attr, value, tick, op)?;
        fact.precision = precision;
        Ok(Target {
            base,
            chain,
            fact,
            value: value.clone(),
        })
    }

    /// Applies one staged entry of committed transaction `tx`, logged as
    /// entry `logged`: its index entries, and for a correction its chain's
    /// new state.
    pub(in crate::world) fn apply_staged(&mut self, entry: &Staged, logged: EntryId, tx: TxId) {
        let (fact, mark) = entry.key_and_mark();
        self.index_entry(fact, mark, tx);
        match entry {
            Staged::Fact(_) => {}
            Staged::Deleted { of, rev, .. } => self.journal.set_chain(*of, *rev, None),
            Staged::Revised { of, rev, .. } => self.journal.set_chain(*of, *rev, Some(logged)),
        }
    }
}

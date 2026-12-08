//! The rows and metadata of the one result a Bolt connection can stream.
use crate::{
    message::{Map, success},
    packstream::Value,
    query::Output,
};
use std::time::Instant;

pub(crate) struct RunResult {
    output: Output,
    summary: Summary,
}

enum Summary {
    /// The type sent for reads and statements inside explicit transactions.
    Type(&'static str),
    AutoCommit(Map),
}

impl RunResult {
    pub fn typed(output: Output, kind: &'static str) -> Self {
        Self {
            output,
            summary: Summary::Type(kind),
        }
    }

    pub fn with_summary(output: Output, summary: Map) -> Self {
        Self {
            output,
            summary: Summary::AutoCommit(summary),
        }
    }
}

pub(crate) struct PendingResult {
    result: RunResult,
    db: String,
    started: Instant,
}

impl PendingResult {
    pub fn new(result: RunResult, db: String, started: Instant) -> Self {
        Self {
            result,
            db,
            started,
        }
    }

    pub fn header(&self) -> Value {
        run_success(&self.result.output.fields, elapsed(self.started))
    }

    /// Drain up to `n` rows along with whether each exposes provisional IDs.
    pub fn take_rows(&mut self, n: i64) -> impl Iterator<Item = (Vec<u8>, bool)> + '_ {
        let output = &mut self.result.output;
        let count = if n == -1 {
            output.rows.len()
        } else {
            usize::try_from(n)
                .unwrap_or(usize::MAX)
                .min(output.rows.len())
        };
        std::iter::from_fn(|| {
            let row = output.rows.pop_front()?;
            Some((row, output.exposes.pop_front().unwrap_or(false)))
        })
        .take(count)
    }

    pub fn has_more(&self) -> bool {
        !self.result.output.rows.is_empty()
    }

    pub fn finish(self) -> Value {
        let mut summary = match self.result.summary {
            Summary::Type(kind) => [
                ("type".into(), Value::String(kind.into())),
                ("db".into(), Value::String(self.db)),
            ]
            .into(),
            Summary::AutoCommit(summary) => summary,
        };
        summary.insert("t_last".into(), Value::Integer(elapsed(self.started)));
        Value::Structure(0x70, vec![Value::Map(summary)])
    }
}

/// Also used to check a write's RUN header before committing.
pub(crate) fn run_success(fields: &[String], t_first: i64) -> Value {
    success([
        (
            "fields",
            Value::List(fields.iter().cloned().map(Value::String).collect()),
        ),
        ("t_first", Value::Integer(t_first)),
        ("qid", Value::Integer(0)),
    ])
}

fn elapsed(start: Instant) -> i64 {
    i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX)
}

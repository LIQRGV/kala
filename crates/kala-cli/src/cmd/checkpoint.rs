//! Persist native indexes at the committed prefix without modifying the journal.
use super::read::open_world;
use crate::error::CliError;
use std::path::Path;

pub(super) fn run(path: &Path) -> Result<(), CliError> {
    open_world(path)?
        .checkpoint()
        .map(|_| ())
        .map_err(|e| CliError::at_path(path, &e))
}

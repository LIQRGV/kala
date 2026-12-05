//! Build a checked copy of a server directory using the logical backup format.
use super::{backup, transfer};
use crate::{cli::DirectoryTransferArgs, error::CliError};

pub fn run(args: &DirectoryTransferArgs) -> Result<String, CliError> {
    transfer::absent(&args.output)?;
    let source = args.source.canonicalize().map_err(transfer::io)?;
    let parent = transfer::parent(&args.output)
        .canonicalize()
        .map_err(transfer::io)?;
    if parent.starts_with(&source) {
        return Err(CliError::Usage(
            "the upgraded directory must be outside the source directory".into(),
        ));
    }
    // Keep intermediate exports (including account hashes) private and on the
    // destination filesystem. Only the verified, replayed directory is published.
    let bundle = transfer::Staging::new(&args.output)?;
    backup::capture(&DirectoryTransferArgs {
        source,
        output: bundle.path.clone(),
    })?;
    backup::restore(&DirectoryTransferArgs {
        source: bundle.path.clone(),
        output: args.output.clone(),
    })?;
    Ok(format!(
        "created verified server copy in {}\n",
        crate::escape::path(&args.output)
    ))
}

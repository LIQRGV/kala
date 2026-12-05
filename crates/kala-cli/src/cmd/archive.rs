//! Local committed-journal segment export and point-in-time recovery.
use super::transfer;
use crate::cli::{ArchiveArgs, RecoverArgs};
use crate::error::CliError;
use kala_core::{TxId, World, log::archive as journal};

mod directory;

pub fn archive(args: &ArchiveArgs) -> Result<String, CliError> {
    if let Some(dir) = args.directory.as_deref() {
        return directory::run(&args.world, dir, args.follow);
    }
    let (Some(after), Some(output)) = (&args.after, &args.output) else {
        return Err(CliError::Usage(
            "manual archive requires --after and --output".into(),
        ));
    };
    transfer::absent(output)?;
    let stage = transfer::Staging::new(output)?;
    let mut file = transfer::private_file(&stage.path)?;
    let range = journal::export(&args.world, after, &mut file)
        .map_err(|e| CliError::at_path(&args.world, &e))?;
    let Some((first, last)) = range else {
        return Ok("archive is current\n".into());
    };
    file.sync_all().map_err(transfer::io)?;
    drop(file);
    stage.place(output, false, true)?;
    Ok(format!("archived tx#{} through tx#{}\n", first.0, last.0))
}

pub fn recover(args: &RecoverArgs) -> Result<String, CliError> {
    transfer::absent(&args.output)?;
    let stage = transfer::Staging::new(&args.output)?;
    let mut file = transfer::private_file(&stage.path)?;
    journal::recover(&args.base, &args.segments, TxId(args.through), &mut file)
        .map_err(|e| CliError::at_path(&args.base, &e))?;
    file.sync_all().map_err(transfer::io)?;
    drop(file);
    let world = World::open_read_only(&stage.path)
        .map_err(|_| CliError::Store("recovered journal failed replay validation".into()))?;
    if kala_system::is_system(&world) {
        if args.output.file_name().is_none_or(|n| n != "system.kala") {
            return Err(CliError::User(
                "recover accounts to a new system.kala".into(),
            ));
        }
        kala_system::validate_restore(&world)
            .map_err(|_| CliError::User("invalid accounts database restore".into()))?;
    } else if args.output.file_name().is_some_and(|n| n == "system.kala") {
        return Err(CliError::User(
            "system.kala requires an accounts database".into(),
        ));
    }
    drop(world);
    stage.place(&args.output, false, true)?;
    Ok(format!("recovered through tx#{}\n", args.through))
}

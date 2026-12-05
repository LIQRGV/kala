//! Manifest-backed directory transfers. Only the completed directory is published.
use super::{create, dump, transfer};
use crate::{cli::DirectoryTransferArgs, error::CliError};
use kala_core::{DoctorOptions, Severity, doctor_log};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    source_format: u32,
    worlds: Vec<Snapshot>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    name: String,
    latest_tx: u64,
    sha256: String,
}

fn checksum(input: &[u8]) -> String {
    use std::fmt::Write;
    let mut hex = String::with_capacity(64);
    for byte in ring::digest::digest(&ring::digest::SHA256, input).as_ref() {
        write!(hex, "{byte:02x}").expect("writing to a String");
    }
    hex
}

fn invalid(msg: &str) -> CliError {
    CliError::User(msg.to_owned())
}

fn publish_dir(stage: &Path, dest: &Path) -> Result<(), CliError> {
    #[cfg(unix)]
    File::open(stage)
        .and_then(|f| f.sync_all())
        .map_err(transfer::io)?;
    rename_new_directory(stage, dest)?;
    #[cfg(unix)]
    File::open(transfer::parent(dest))
        .and_then(|f| f.sync_all())
        .map_err(|_| {
            CliError::Store("directory published, but syncing its parent failed".into())
        })?;
    Ok(())
}

// An absence check followed by ordinary POSIX rename would replace an empty
// destination created by another operator between the two calls.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn rename_new_directory(stage: &Path, dest: &Path) -> Result<(), CliError> {
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        stage,
        rustix::fs::CWD,
        dest,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(|e| transfer::io(e.into()))
}

#[cfg(windows)]
fn rename_new_directory(stage: &Path, dest: &Path) -> Result<(), CliError> {
    // Windows MoveFileEx cannot replace an existing directory.
    fs::rename(stage, dest).map_err(transfer::io)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    windows
)))]
fn rename_new_directory(_: &Path, _: &Path) -> Result<(), CliError> {
    Err(invalid(
        "atomic directory publication is unsupported on this platform",
    ))
}

pub fn capture(args: &DirectoryTransferArgs) -> Result<String, CliError> {
    transfer::absent(&args.output)?;
    let stage = transfer::Staging::new(&args.output)?;
    let mut manifest = Manifest {
        version: 1,
        source_format: kala_core::log::LOG_FORMAT_VERSION,
        worlds: Vec::new(),
    };
    dump::dump_all(&args.source, &stage.path, true, |name, latest_tx, data| {
        manifest.worlds.push(Snapshot {
            name: name.to_owned(),
            latest_tx,
            sha256: checksum(data),
        });
    })?;
    let mut file = transfer::private_file(&stage.path.join("manifest.json"))?;
    serde_json::to_writer_pretty(&mut file, &manifest)
        .map_err(|_| CliError::Store("cannot write manifest".into()))?;
    file.write_all(b"\n")
        .and_then(|()| file.sync_all())
        .map_err(transfer::io)?;
    publish_dir(&stage.path, &args.output)?;
    Ok(format!("backed up {} worlds\n", manifest.worlds.len()))
}

// Capture bytes from one opened regular file for both verification and replay.
fn read_regular(path: &Path) -> Result<String, CliError> {
    if !fs::symlink_metadata(path).map_err(transfer::io)?.is_file() {
        return Err(invalid("backup input must be a regular file"));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).map_err(transfer::io)?;
    let meta = file.metadata().map_err(transfer::io)?;
    if !meta.is_file() {
        return Err(invalid("backup input must be a regular file"));
    }
    let mut text = String::new();
    file.take(meta.len())
        .read_to_string(&mut text)
        .map_err(transfer::io)?;
    Ok(text)
}

pub fn restore(args: &DirectoryTransferArgs) -> Result<String, CliError> {
    transfer::absent(&args.output)?;
    let manifest: Manifest =
        serde_json::from_str(&read_regular(&args.source.join("manifest.json"))?)
            .map_err(|_| invalid("invalid backup manifest"))?;
    if manifest.version != 1 || manifest.source_format == 0 {
        return Err(invalid("unsupported backup manifest version"));
    }
    let mut files = BTreeSet::from(["manifest.json".to_owned()]);
    for world in &manifest.worlds {
        if !kala_system::valid_database_name(&world.name)
            || !files.insert(format!("{}.dump.edn", world.name))
        {
            return Err(invalid("invalid or duplicate database in manifest"));
        }
    }
    for entry in fs::read_dir(&args.source).map_err(transfer::io)? {
        let name = entry.map_err(transfer::io)?.file_name();
        if !name.to_str().is_some_and(|s| files.remove(s)) {
            return Err(invalid("unexpected file in backup directory"));
        }
    }
    if !files.is_empty() {
        return Err(invalid("missing file in backup directory"));
    }
    let stage = transfer::Staging::new(&args.output)?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&stage.path).map_err(transfer::io)?;
    for snap in &manifest.worlds {
        let text = read_regular(&args.source.join(format!("{}.dump.edn", snap.name)))?;
        if checksum(text.as_bytes()) != snap.sha256 {
            return Err(invalid("backup checksum mismatch"));
        }
        let source_format = text
            .lines()
            .take_while(|line| line.starts_with(";;"))
            .find_map(|line| line.strip_prefix(";; Source format version: "))
            .and_then(|version| version.parse::<u32>().ok());
        if source_format != Some(manifest.source_format) {
            return Err(invalid("dump source format does not match manifest"));
        }
        let path = stage.path.join(format!("{}.kala", snap.name));
        let (latest, _, system) = create::replay_text(&path, &text, None)?;
        if system != (snap.name == "system") {
            return Err(invalid("system database filename and contents disagree"));
        }
        if latest != snap.latest_tx {
            return Err(invalid("restored transaction does not match manifest"));
        }
        let report = doctor_log(&path, &DoctorOptions::default())
            .map_err(|e| CliError::at_path(&path, &e))?;
        if report
            .findings
            .iter()
            .any(|f| f.severity() == Severity::Error)
        {
            return Err(invalid("restored world failed integrity checks"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(transfer::io)?;
        }
        OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|f| f.sync_all())
            .map_err(transfer::io)?;
    }
    publish_dir(&stage.path, &args.output)?;
    Ok(format!(
        "verified and restored {} worlds\n",
        manifest.worlds.len()
    ))
}

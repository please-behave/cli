use super::{git, safe_path};
use crate::config::{self, PublishSettings};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

const MAX_RUN_IDS: usize = 100;
const UUID_BYTES: u64 = 36;

pub fn new_run_id() -> Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

pub fn track_run(root: &Path, settings: Option<&PublishSettings>, run_id: &str) -> Result<()> {
    if !settings.is_some_and(PublishSettings::links_commits) {
        return Ok(());
    }
    let path = pending_path(root)?;
    let _lock = lock(&path)?;
    let mut ids = read_pending(&path)?;
    ids.push(run_id.to_owned());
    let start = ids.len().saturating_sub(MAX_RUN_IDS);
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().context("missing Git directory")?)?;
    for id in &ids[start..] {
        writeln!(file, "{id}")?;
    }
    file.persist(&path)?;
    Ok(())
}

pub fn take_pending(root: &Path) -> Result<Vec<String>> {
    let path = pending_path(root)?;
    let _lock = lock(&path)?;
    let ids = read_pending(&path);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("cannot clear pending run IDs"),
    }
    ids
}

fn pending_path(root: &Path) -> Result<PathBuf> {
    let directory =
        PathBuf::from(git(root, &["rev-parse", "--absolute-git-dir"])?).canonicalize()?;
    let path = directory.join("please-pending-run-ids");
    safe_path(&path)?;
    Ok(path)
}

fn read_pending(path: &Path) -> Result<Vec<String>> {
    match path.symlink_metadata() {
        Ok(metadata) => ensure!(metadata.is_file(), "pending run IDs must be a regular file"),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    }
    let text = config::read_bounded(path, (UUID_BYTES + 1) * MAX_RUN_IDS as u64)?;
    ensure!(
        text.lines().all(|id| id.len() as u64 == UUID_BYTES),
        "invalid pending run ID length"
    );
    Ok(text.lines().map(str::to_owned).collect())
}

#[cfg(unix)]
fn lock(path: &Path) -> Result<File> {
    use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};

    // Keep the lock inode stable while the pending file is replaced or removed.
    let file = open(
        path.with_extension("lock"),
        OFlags::CREATE | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    flock(&file, FlockOperation::LockExclusive)?;
    Ok(file.into())
}

#[cfg(not(unix))]
fn lock(_: &Path) -> Result<File> {
    anyhow::bail!("commit links require Unix file locking")
}

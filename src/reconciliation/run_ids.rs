//! Git-hook run IDs and the commits they belong to (why:DEC-0047). Pending runs live in the
//! current worktree's Git directory, commit assignments in the clone's common Git directory.
use super::safe_path;
use crate::config::{self, PublishSettings};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

pub(super) const PENDING_FILE: &str = "please-pending-runs";
pub(super) const ASSIGNED_FILE: &str = "please-commit-runs";
const MAX_PENDING: usize = 100;
const MAX_RUNS_PER_COMMIT: usize = 100;
const MAX_COMMITS: usize = 1_000;
const UUID_BYTES: usize = 36;
const MAX_OBJECT_ID_BYTES: usize = 64;
/// The recorded HEAD of a run before the first commit.
const UNBORN: &str = "-";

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

/// Keep a pre-commit or commit-msg run pending on the current HEAD until a commit takes it.
pub fn track_run(
    root: &Path,
    settings: Option<&PublishSettings>,
    event: &str,
    run_id: &str,
) -> Result<()> {
    if !matches!(event, "pre-commit" | "commit-msg")
        || !settings.is_some_and(PublishSettings::links_commits)
    {
        return Ok(());
    }
    let head = commit(root, "HEAD")?.unwrap_or_else(|| UNBORN.to_owned());
    let store = Store::open(root)?;
    let mut pending = store.pending()?;
    pending.push(Pending {
        run_id: run_id.to_owned(),
        head,
    });
    let start = pending.len().saturating_sub(MAX_PENDING);
    store.write_pending(&pending[start..])
}

/// post-commit: the new commit takes the runs pending on its first parent.
pub fn assign_commit(root: &Path) -> Result<()> {
    let head = commit(root, "HEAD")?.context("cannot resolve the new Git commit")?;
    let parent = commit(root, "HEAD^1")?.unwrap_or_else(|| UNBORN.to_owned());
    assign(root, &head, &parent)
}

/// post-merge: a merge commit created by this merge takes the runs pending on its first parent.
/// A fast-forward, also of `git pull --rebase` without local commits, moves the recorded HEAD
/// of the runs pending on the old HEAD to the new one.
pub fn assign_merge(root: &Path) -> Result<()> {
    let Some(old) = commit(root, "ORIG_HEAD")? else {
        return Ok(());
    };
    let line = output(root, &["rev-list", "--parents", "-n", "1", "HEAD"])?;
    let commits: Vec<&str> = line.split_whitespace().collect();
    let Some((&head, parents)) = commits.split_first() else {
        return Ok(());
    };
    if parents.len() >= 2 && parents[0] == old {
        return assign(root, head, &old);
    }
    if head != old && is_ancestor(root, &old, head)? {
        return follow_fast_forward(root, &old, head);
    }
    Ok(())
}

fn follow_fast_forward(root: &Path, old: &str, new: &str) -> Result<()> {
    let store = Store::open(root)?;
    let mut pending = store.pending()?;
    let mut moved = false;
    for run in pending.iter_mut().filter(|run| run.head == old) {
        new.clone_into(&mut run.head);
        moved = true;
    }
    if moved {
        store.write_pending(&pending)?;
    }
    Ok(())
}

fn is_ancestor(root: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let result = git(root, &["merge-base", "--is-ancestor", ancestor, descendant])?;
    ensure!(
        !result.timed_out,
        "cannot compare {ancestor} with {descendant}"
    );
    match result.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!("Git merge-base failed: {}", result.stderr.text.trim()),
    }
}

fn assign(root: &Path, commit: &str, parent: &str) -> Result<()> {
    let store = Store::open(root)?;
    let (taken, kept): (Vec<_>, Vec<_>) = store
        .pending()?
        .into_iter()
        .partition(|run| run.head == parent);
    if taken.is_empty() {
        return Ok(());
    }
    let mut assigned = store.assigned()?;
    assigned.add(commit, taken.into_iter().map(|run| run.run_id).collect());
    store.write_assigned(&assigned)?;
    store.write_pending(&kept)
}

/// post-rewrite: runs follow each `old new` pair of an amend or a rebase.
pub fn follow_rewrite(root: &Path, kind: &str, input: &str) -> Result<()> {
    ensure!(
        matches!(kind, "amend" | "rebase"),
        "unsupported post-rewrite command"
    );
    let mut pairs = Vec::new();
    for line in input.lines() {
        let mut fields = line.split_whitespace();
        let (Some(old), Some(new)) = (fields.next(), fields.next()) else {
            anyhow::bail!("malformed post-rewrite line");
        };
        ensure!(
            is_object_id(old) && is_object_id(new),
            "malformed object ID in post-rewrite input"
        );
        if old != new {
            pairs.push((old, new));
        }
    }
    if pairs.is_empty() {
        return Ok(());
    }
    let published = published(root, pairs.iter().map(|(_, new)| *new))?;
    let store = Store::open(root)?;
    let mut pending = store.pending()?;
    let mut assigned = store.assigned()?;
    for (old, new) in pairs {
        if published.contains(new) {
            continue;
        }
        let mut runs = assigned.take(old);
        if kind == "amend" {
            let (taken, kept): (Vec<_>, Vec<_>) =
                pending.into_iter().partition(|run| run.head == old);
            runs.extend(taken.into_iter().map(|run| run.run_id));
            pending = kept;
        } else {
            for run in pending.iter_mut().filter(|run| run.head == old) {
                new.clone_into(&mut run.head);
            }
        }
        if !runs.is_empty() {
            assigned.add(new, runs);
        }
    }
    store.write_assigned(&assigned)?;
    store.write_pending(&pending)
}

/// The run IDs assigned to each commit, oldest first.
pub fn assigned_runs(root: &Path) -> Result<HashMap<String, Vec<String>>> {
    Ok(Store::open(root)?.assigned()?.0.into_iter().collect())
}

/// The new commits already reachable from a remote-tracking reference, such as an upstream
/// commit that a rebase found to contain a local patch.
fn published<'a>(root: &Path, news: impl Iterator<Item = &'a str>) -> Result<HashSet<&'a str>> {
    let news: Vec<&str> = news.collect::<HashSet<_>>().into_iter().collect();
    if output(
        root,
        &["for-each-ref", "--count=1", "--format=x", "refs/remotes/"],
    )?
    .is_empty()
    {
        return Ok(HashSet::new());
    }
    let mut arguments = vec!["rev-list"];
    arguments.extend(&news);
    arguments.extend(["--not", "--remotes"]);
    let unpublished = output(root, &arguments)?;
    let unpublished: HashSet<&str> = unpublished.lines().collect();
    Ok(news
        .into_iter()
        .filter(|new| !unpublished.contains(new))
        .collect())
}

fn git(root: &Path, arguments: &[&str]) -> Result<crate::process::Output> {
    crate::process::run(
        Command::new("git")
            .current_dir(root)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .stdin(Stdio::null())
            .args(arguments),
        Duration::from_secs(10),
    )
}

fn commit(root: &Path, revision: &str) -> Result<Option<String>> {
    let result = git(
        root,
        &[
            "rev-parse",
            "--verify",
            "-q",
            &format!("{revision}^{{commit}}"),
        ],
    )?;
    ensure!(
        !result.timed_out && !result.stdout.truncated,
        "cannot resolve {revision}"
    );
    Ok(result
        .status
        .success()
        .then(|| result.stdout.text.trim().to_owned()))
}

fn output(root: &Path, arguments: &[&str]) -> Result<String> {
    let result = git(root, arguments)?;
    ensure!(
        result.status.success() && !result.timed_out && !result.stdout.truncated,
        "Git {} failed: {}",
        arguments.first().copied().unwrap_or_default(),
        result.stderr.text.trim()
    );
    Ok(result.stdout.text.trim().to_owned())
}

fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_run_id(text: &str) -> bool {
    text.len() == UUID_BYTES
        && text
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

struct Pending {
    run_id: String,
    head: String,
}

/// Commits with their run IDs, from the least to the most recently assigned.
struct Assigned(Vec<(String, Vec<String>)>);

impl Assigned {
    fn take(&mut self, commit: &str) -> Vec<String> {
        self.0
            .iter()
            .position(|(assigned, _)| assigned == commit)
            .map(|index| self.0.remove(index).1)
            .unwrap_or_default()
    }

    fn add(&mut self, commit: &str, runs: Vec<String>) {
        let mut merged = self.take(commit);
        for run in runs {
            if !merged.contains(&run) {
                merged.push(run);
            }
        }
        merged.drain(..merged.len().saturating_sub(MAX_RUNS_PER_COMMIT));
        self.0.push((commit.to_owned(), merged));
        self.0.drain(..self.0.len().saturating_sub(MAX_COMMITS));
    }
}

/// Both files of a clone under one lock in its common Git directory.
struct Store {
    pending: PathBuf,
    assigned: PathBuf,
    _lock: File,
}

impl Store {
    fn open(root: &Path) -> Result<Self> {
        let directory = |argument| -> Result<PathBuf> {
            Ok(PathBuf::from(output(
                root,
                &["rev-parse", "--path-format=absolute", argument],
            )?)
            .canonicalize()?)
        };
        let pending = directory("--git-dir")?.join(PENDING_FILE);
        let assigned = directory("--git-common-dir")?.join(ASSIGNED_FILE);
        safe_path(&pending)?;
        safe_path(&assigned)?;
        let lock = lock(&assigned)?;
        Ok(Self {
            pending,
            assigned,
            _lock: lock,
        })
    }

    fn pending(&self) -> Result<Vec<Pending>> {
        let bound = MAX_PENDING * (UUID_BYTES + MAX_OBJECT_ID_BYTES + 2);
        read(&self.pending, bound, "pending runs")?
            .lines()
            .map(|line| {
                let (run_id, head) = line.split_once(' ').context("invalid pending run")?;
                ensure!(
                    is_run_id(run_id) && (head == UNBORN || is_object_id(head)),
                    "invalid pending run"
                );
                Ok(Pending {
                    run_id: run_id.to_owned(),
                    head: head.to_owned(),
                })
            })
            .collect()
    }

    fn assigned(&self) -> Result<Assigned> {
        let bound =
            MAX_COMMITS * (MAX_OBJECT_ID_BYTES + MAX_RUNS_PER_COMMIT * (UUID_BYTES + 1) + 1);
        let entries = read(&self.assigned, bound, "commit runs")?
            .lines()
            .map(|line| {
                let mut fields = line.split(' ');
                let commit = fields.next().unwrap_or_default().to_owned();
                let runs: Vec<String> = fields.map(str::to_owned).collect();
                ensure!(
                    is_object_id(&commit)
                        && (1..=MAX_RUNS_PER_COMMIT).contains(&runs.len())
                        && runs.iter().all(|run| is_run_id(run)),
                    "invalid commit runs"
                );
                Ok((commit, runs))
            })
            .collect::<Result<_>>()?;
        Ok(Assigned(entries))
    }

    fn write_pending(&self, pending: &[Pending]) -> Result<()> {
        write(
            &self.pending,
            pending
                .iter()
                .map(|run| format!("{} {}\n", run.run_id, run.head)),
        )
    }

    fn write_assigned(&self, assigned: &Assigned) -> Result<()> {
        write(
            &self.assigned,
            assigned
                .0
                .iter()
                .map(|(commit, runs)| format!("{commit} {}\n", runs.join(" "))),
        )
    }
}

fn read(path: &Path, bound: usize, name: &str) -> Result<String> {
    match path.symlink_metadata() {
        Ok(metadata) => ensure!(metadata.is_file(), "{name} must be a regular file"),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error.into()),
    }
    config::read_bounded(path, bound as u64)
}

/// An empty list removes the file, so the managed hooks can skip starting Please Behave.
fn write(path: &Path, lines: impl Iterator<Item = String>) -> Result<()> {
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().context("missing Git directory")?)?;
    let mut empty = true;
    for line in lines {
        file.write_all(line.as_bytes())?;
        empty = false;
    }
    if empty {
        return match fs::remove_file(path) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                Err(error).with_context(|| format!("cannot clear {}", path.display()))
            }
            _ => Ok(()),
        };
    }
    file.persist(path)?;
    Ok(())
}

#[cfg(unix)]
fn lock(path: &Path) -> Result<File> {
    use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};

    // Keep the lock inode stable while the files are replaced or removed.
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

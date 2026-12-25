//! Desired-state inspection and approved reconciliation, independent of rule execution.
mod run_ids;

use crate::{config::Project, process};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fmt::Write as _,
    fs::{self, Permissions},
    io::{IsTerminal, Write},
    path::{Component, Path, PathBuf},
    process::Command,
    time::Duration,
};

pub use crate::config::GIT_EVENTS;
pub use run_ids::{
    assign_commit, assign_merge, assigned_runs, follow_rewrite, new_run_id, track_run,
};
const BEGIN: &str = "# BEGIN PLEASE MANAGED";
const END: &str = "# END PLEASE MANAGED";
const HEADER: &str = "#!/bin/sh\n# Please Behave hook wrapper\n";
const GUARD: &str = "PLEASE_ACTIVE_HOOK";
/// Reporting hooks that keep commit links locally (why:DEC-0068).
const LINK_EVENTS: &[&str] = &["post-commit", "post-merge", "post-rewrite"];

#[derive(Debug, Clone)]
pub struct HookInvocation {
    pub event: String,
    pub path: PathBuf,
    pub arguments: Vec<OsString>,
}

/// Validated Git invocation; raw hook arguments are supplied only to checks.
pub struct HookContext {
    invocation: HookInvocation,
    owner: String,
    push_input: String,
}
impl HookContext {
    #[must_use]
    pub fn event(&self) -> &str {
        &self.invocation.event
    }
    #[must_use]
    pub fn arguments(&self) -> &[OsString] {
        &self.invocation.arguments
    }
    /// Reference updates Git sends to pre-push on stdin; empty for other events.
    #[must_use]
    pub fn push_input(&self) -> &str {
        &self.push_input
    }
    pub(crate) fn commit_message_path(&self, root: &Path) -> Result<PathBuf> {
        ensure!(
            self.invocation.event == "commit-msg" && self.invocation.arguments.len() == 1,
            "a review at commit-msg requires exactly one message file from the managed commit-msg hook"
        );
        let path = PathBuf::from(&self.invocation.arguments[0]);
        let path = if path.is_absolute() {
            path
        } else {
            root.join(path)
        };
        safe_path(&path)?;
        Ok(path)
    }
    pub fn configure(&self, command: &mut Command) {
        command.env(GUARD, &self.owner);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileState {
    text: String,
    mode: u32,
}
#[derive(Debug, PartialEq, Eq)]
struct Change {
    path: PathBuf,
    before: Option<FileState>,
    after: Option<FileState>,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    directory: PathBuf,
    owner: String,
    changes: Vec<Change>,
}
impl Plan {
    #[must_use]
    pub fn synchronized(&self) -> bool {
        self.changes.is_empty()
    }
    #[must_use]
    pub fn display(&self) -> String {
        let mut text = String::new();
        for change in &self.changes {
            let action = match (&change.before, &change.after) {
                (None, _) => "Create hook",
                (_, None) => "Remove owned hook",
                _ => "Update hook managed section/permissions (preserve unmanaged content)",
            };
            _ = writeln!(
                text,
                "  {action}: {}",
                crate::terminal::clean(&change.path.display().to_string())
            );
        }
        text
    }
}

fn git(root: &Path, arguments: &[&str]) -> Result<String> {
    let output = process::run(
        Command::new("git")
            .current_dir(root)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(arguments),
        Duration::from_secs(10),
    )?;
    ensure!(
        !output.timed_out && output.status.success() && !output.stdout.truncated,
        "cannot resolve Git hook location: {}",
        output.stderr.text
    );
    Ok(output
        .stdout
        .text
        .strip_suffix('\n')
        .unwrap_or(&output.stdout.text)
        .to_owned())
}

/// Reject links at every existing component, including dangling links.
fn safe_path(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute(),
        "hook path must be absolute: {}",
        path.display()
    );
    let mut current = PathBuf::new();
    for component in path.components() {
        ensure!(
            !matches!(component, Component::ParentDir),
            "unsafe hook path: {}",
            path.display()
        );
        current.push(component);
        match current.symlink_metadata() {
            Ok(metadata) => ensure!(
                !metadata.file_type().is_symlink(),
                "symlink conflict: {}; use a real repository-local hook directory",
                current.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", current.display()));
            }
        }
    }
    Ok(())
}

fn repository_identity(root: &Path) -> Result<(PathBuf, String)> {
    let common = PathBuf::from(git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?)
    .canonicalize()?;
    let owner = crate::hex(&Sha256::digest(common.as_os_str().as_encoded_bytes()));
    Ok((common, owner))
}

/// Reject a nested run or synchronization before loading or refreshing imports.
pub fn ensure_not_recursive(root: &Path) -> Result<()> {
    let (_, owner) = repository_identity(root)?;
    ensure!(
        std::env::var_os(GUARD).as_deref() != Some(std::ffi::OsStr::new(&owner)),
        "recursive Please Behave hook execution blocked; run please sync manually outside the hook"
    );
    Ok(())
}

pub(crate) fn configure_guard(project: &Project, command: &mut Command) -> Result<()> {
    let (_, owner) = repository_identity(&project.root)?;
    command.env(GUARD, owner);
    Ok(())
}

fn location(project: &Project) -> Result<(PathBuf, String)> {
    let (common, owner) = repository_identity(&project.root)?;
    let directory = PathBuf::from(git(
        &project.root,
        &["rev-parse", "--path-format=absolute", "--git-path", "hooks"],
    )?);
    ensure!(
        directory == common.join("hooks")
            || (directory.starts_with(&project.root) && directory != project.root),
        "ambiguous/shared hook directory {}; set a repository-local core.hooksPath or use Git's default hooks directory",
        directory.display()
    );
    safe_path(&directory)?;
    if directory.try_exists()? {
        ensure!(
            directory.is_dir(),
            "hook location is not a directory: {}",
            directory.display()
        );
    }
    Ok((directory, owner))
}

#[cfg(unix)]
fn mode(permissions: &Permissions) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    permissions.mode() & 0o7777
}
#[cfg(not(unix))]
fn mode(_: &Permissions) -> u32 {
    0o755
}
#[cfg(unix)]
fn permissions(mode: u32) -> Permissions {
    use std::os::unix::fs::PermissionsExt;
    Permissions::from_mode(mode)
}
#[cfg(not(unix))]
fn permissions(_: u32) -> Permissions {
    unimplemented!("Git hook reconciliation requires Unix executable permissions")
}

fn read(path: &Path) -> Result<Option<FileState>> {
    safe_path(path)?;
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
    };
    ensure!(
        metadata.is_file(),
        "hook conflict: {} is not a regular file",
        path.display()
    );
    Ok(Some(FileState {
        text: crate::config::read_bounded(path, crate::limits::MAX_METADATA_BYTES)?,
        mode: mode(&metadata.permissions()),
    }))
}

fn block(owner: &str, command: &str) -> String {
    format!("{BEGIN}\n# Please Behave repository: {owner}\n{command}\n{END}\n")
}

/// The managed command of a hook, if the configuration needs one. Git events are fixed ASCII
/// names, never shell source. Reporting hooks only warn, so they never block Git.
fn command(project: &Project, event: &str) -> Option<String> {
    let warn =
        |hook: &str| format!("printf '%s\\n' 'Warning: Please Behave {hook} hook failed' >&2");
    let pending = format!(
        "test -s \"$(git rev-parse --git-path {})\"",
        run_ids::PENDING_FILE
    );
    if rules_assigned(project, event) {
        return Some(format!(
            "please run --at '{event}' --git-hook '{event}' --git-hook-path \"$0\" -- \"$@\" || exit \"$?\""
        ));
    }
    if !links_commits(project) {
        return None;
    }
    match event {
        "pre-push" => Some(format!("please pre-push -- \"$@\" || {}", warn(event))),
        "post-commit" | "post-merge" => Some(format!(
            "if {pending}; then please {event} || {}; fi",
            warn(event)
        )),
        "post-rewrite" => Some(format!(
            "if {pending} || test -s \"$(git rev-parse --git-common-dir)/{}\"; then please {event} \"$@\" || {}; fi",
            run_ids::ASSIGNED_FILE,
            warn(event)
        )),
        _ => None,
    }
}

fn desired(
    before: Option<&FileState>,
    owner: &str,
    command: Option<&str>,
) -> Result<Option<FileState>> {
    let required = command.is_some();
    let Some(before) = before else {
        return Ok(command.map(|command| FileState {
            text: format!("{HEADER}{}", block(owner, command)),
            mode: 0o755,
        }));
    };
    let text = &before.text;
    let begins: Vec<_> = text.match_indices(BEGIN).collect();
    let ends: Vec<_> = text.match_indices(END).collect();
    // Any Please Behave ownership claim must use exactly one well-formed section.
    let managed = !begins.is_empty()
        || !ends.is_empty()
        || text.contains("Please Behave repository:")
        || text.contains("Please Behave hook wrapper");
    if !managed && !required {
        return Ok(Some(before.clone()));
    }
    let shebang = "#!/bin/sh\n";
    ensure!(
        text.starts_with(shebang),
        "hook conflict: safe composition requires an LF-terminated #!/bin/sh shebang"
    );
    let (start, end) = if managed {
        ensure!(
            begins.len() == 1 && ends.len() == 1,
            "hook conflict: malformed or duplicate ownership markers"
        );
        let start = begins[0].0;
        let end = ends[0].0 + END.len();
        ensure!(
            start > 0
                && text.as_bytes()[start - 1] == b'\n'
                && start < end
                && text.as_bytes().get(end) == Some(&b'\n'),
            "hook conflict: malformed ownership markers"
        );
        let section = &text[start..=end];
        let owner_line = format!("# Please Behave repository: {owner}\n");
        ensure!(
            section
                .lines()
                .filter(|line| line.starts_with("# Please Behave repository:"))
                .count()
                == 1
                && section.starts_with(&format!("{BEGIN}\n{owner_line}")),
            "hook conflict: missing or foreign repository ownership; inspect the hook manually"
        );
        ensure!(
            text.matches("# Please Behave repository:").count() == 1,
            "hook conflict: conflicting ownership claims"
        );
        // Only the insertion point we own is composable without interpreting shell.
        ensure!(
            start == shebang.len() || (text.starts_with(HEADER) && start == HEADER.len()),
            "hook conflict: managed section must immediately follow the shebang or owned header"
        );
        (start, end + 1)
    } else {
        ensure!(
            before.mode & 0o111 != 0,
            "hook conflict: unmanaged hook is not executable; enable it manually before composition"
        );
        (shebang.len(), shebang.len())
    };
    let replacement = command.map_or_else(String::new, |command| block(owner, command));
    let whole = text.starts_with(HEADER) && start == HEADER.len() && end == text.len();
    if whole && !required {
        return Ok(None);
    }
    let result = format!("{}{}{}", &text[..start], replacement, &text[end..]);
    ensure!(
        result.len() as u64 <= crate::limits::MAX_METADATA_BYTES,
        "composed hook exceeds metadata byte limit"
    );
    Ok(Some(FileState {
        text: result,
        mode: if required {
            before.mode | 0o100
        } else {
            before.mode
        },
    }))
}

/// Effective assignments already include Rule Set inheritance and imported Rules.
fn rules_assigned(project: &Project, event: &str) -> bool {
    GIT_EVENTS.contains(&event)
        && project
            .effective
            .rules
            .values()
            .any(|rule| rule.execution_points.contains(event))
}

fn links_commits(project: &Project) -> bool {
    project
        .config
        .publish
        .as_ref()
        .is_some_and(crate::config::PublishSettings::links_commits)
}

pub fn inspect(project: &Project) -> Result<Plan> {
    let (directory, owner) = location(project)?;
    let mut changes = Vec::new();
    for event in GIT_EVENTS.iter().chain(LINK_EVENTS).copied() {
        let path = directory.join(event);
        let before = read(&path)?;
        let after = desired(before.as_ref(), &owner, command(project, event).as_deref())
            .with_context(|| format!("inspect hook {}; no changes applied; resolve conflict manually, then run please sync", path.display()))?;
        if before != after {
            changes.push(Change {
                path,
                before,
                after,
            });
        }
    }
    Ok(Plan {
        directory,
        owner,
        changes,
    })
}

fn stage(directory: &Path, state: &FileState) -> Result<tempfile::NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .prefix(".please-hook-")
        .tempfile_in(directory)?;
    file.write_all(state.text.as_bytes())?;
    file.as_file().set_permissions(permissions(state.mode))?;
    file.as_file().sync_all()?;
    Ok(file)
}

/// Apply only a still-current approved plan. Each replacement is atomic, the set is not.
pub fn apply(project: &Project, plan: &Plan) -> Result<()> {
    apply_operations(project, plan, &mut |_| Ok(()))
}

/// Internal fault-injection boundary for offline integration tests. The callback runs
/// after staging, before each write (with the number already applied), and once
/// before verification (with the total count). Normal application uses a no-op;
/// this boundary has no CLI or configuration surface.
#[doc(hidden)]
pub fn apply_operations(
    project: &Project,
    plan: &Plan,
    before_write: &mut dyn FnMut(usize) -> Result<()>,
) -> Result<()> {
    ensure!(
        inspect(project)? == *plan,
        "hook state changed after planning; no changes applied; rerun please sync"
    );
    if plan.synchronized() {
        return Ok(());
    }
    let mut directories = Vec::new();
    let mut ancestor = plan.directory.as_path();
    while !ancestor.try_exists()? {
        directories.push(ancestor.to_path_buf());
        ancestor = ancestor
            .parent()
            .context("hook directory has no existing ancestor")?;
    }
    let mut applied = 0;
    let mut created_directories = Vec::new();
    let result = (|| -> Result<()> {
        for directory in directories.iter().rev() {
            fs::create_dir(directory)
                .with_context(|| format!("create hook directory {}", directory.display()))?;
            created_directories.push(directory.clone());
        }
        // Prepare every replacement before touching any hook. Tempfiles clean up on errors.
        let staged: Vec<_> = plan
            .changes
            .iter()
            .map(|change| {
                change
                    .after
                    .as_ref()
                    .map(|state| {
                        stage(&plan.directory, state)
                            .with_context(|| format!("stage hook {}", change.path.display()))
                    })
                    .transpose()
            })
            .collect::<Result<_>>()?;
        ensure!(
            inspect(project)? == *plan,
            "hook state changed while staging; rerun please sync"
        );
        for (change, file) in plan.changes.iter().zip(staged) {
            before_write(applied)
                .with_context(|| format!("apply hook {}", change.path.display()))?;
            ensure!(
                read(&change.path)? == change.before,
                "hook changed concurrently: {}",
                change.path.display()
            );
            if let Some(file) = file {
                file.persist(&change.path)
                    .map_err(|error| error.error)
                    .with_context(|| format!("replace hook {}", change.path.display()))?;
            } else {
                fs::remove_file(&change.path)
                    .with_context(|| format!("remove hook {}", change.path.display()))?;
            }
            applied += 1;
        }
        fs::File::open(&plan.directory)?.sync_all()?;
        before_write(applied).context("verify hooks")?;
        ensure!(inspect(project)?.synchronized(), "hook verification failed");
        Ok(())
    })();
    if let Err(error) = result {
        let mut failures = Vec::new();
        for change in plan.changes[..applied].iter().rev() {
            let rollback = (|| -> Result<()> {
                ensure!(
                    read(&change.path)? == change.after,
                    "concurrent edit; preserve file"
                );
                if let Some(before) = &change.before {
                    stage(&plan.directory, before)?
                        .persist(&change.path)
                        .map_err(|error| error.error)?;
                } else {
                    fs::remove_file(&change.path)?;
                }
                Ok(())
            })();
            if let Err(error) = rollback {
                failures.push(format!("{}: {error:#}", change.path.display()));
            }
        }
        for directory in created_directories.iter().rev() {
            let _ = fs::remove_dir(directory);
        }
        bail!(
            "reconciliation failed in {}: {error:#}; {applied} earlier operations applied; rollback {}; inspect hooks and rerun please sync",
            plan.directory.display(),
            if failures.is_empty() {
                "completed".into()
            } else {
                failures.join("; ")
            }
        );
    }
    Ok(())
}

/// Shared lifecycle. Approval is an injected boundary for terminals and offline tests.
pub fn reconcile(
    project: &Project,
    approve: &mut dyn FnMut(&Plan) -> Result<bool>,
) -> Result<bool> {
    let plan = inspect(project)?;
    if !plan.synchronized() {
        ensure!(
            approve(&plan)?,
            "reconciliation declined; no changes applied; run please sync when ready"
        );
        apply(project, &plan)?;
    }
    Ok(!plan.synchronized())
}

fn approve_plan(plan: &Plan, auto_approve: bool) -> Result<bool> {
    eprint!("Planned changes:\n{}", plan.display());
    if auto_approve {
        return Ok(true);
    }
    ensure!(
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        "reconciliation requires confirmation in a terminal; run please sync interactively; no changes applied"
    );
    eprint!("Apply these changes? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().eq_ignore_ascii_case("y") || answer.trim().eq_ignore_ascii_case("yes"))
}

pub fn prepare(
    project: &Project,
    invocation: Option<HookInvocation>,
    point: Option<&str>,
    auto_approve: bool,
) -> Result<(Option<HookContext>, bool)> {
    ensure_not_recursive(&project.root)?;
    // Direct explicit points need recursion protection, but no hook state.
    if invocation.is_none() && point.is_some_and(|point| !GIT_EVENTS.contains(&point)) {
        return Ok((None, false));
    }
    if let Some(invocation) = invocation {
        let (_, owner) = repository_identity(&project.root)?;
        let plan = inspect(project)?;
        ensure!(
            GIT_EVENTS.contains(&invocation.event.as_str()),
            "unsupported hook invocation context"
        );
        ensure!(
            point == Some(invocation.event.as_str()) && rules_assigned(project, &invocation.event),
            "hook invocation point must match its Git event and require enabled Rules; run please sync manually"
        );
        let path = if invocation.path.is_absolute() {
            invocation.path.clone()
        } else {
            project.root.join(&invocation.path)
        };
        safe_path(&path)?;
        ensure!(
            path.canonicalize()? == plan.directory.join(&invocation.event).canonicalize()?,
            "hook invocation path does not match this repository"
        );
        ensure!(
            plan.synchronized(),
            "Git hooks require synchronization; run please sync manually outside the hook; no checks executed"
        );
        let push_input = if invocation.event == "pre-push" && !std::io::stdin().is_terminal() {
            let mut input = String::new();
            std::io::Read::read_to_string(
                &mut std::io::Read::take(std::io::stdin(), 16 * 1024 * 1024),
                &mut input,
            )
            .context("cannot read the pre-push reference list")?;
            input
        } else {
            String::new()
        };
        Ok((
            Some(HookContext {
                invocation,
                owner,
                push_input,
            }),
            false,
        ))
    } else {
        let changed = reconcile(project, &mut |plan| approve_plan(plan, auto_approve))?;
        Ok((None, changed))
    }
}

//! The file manifest of a rule directory under ledger:CON-0005 scheme 2.
use crate::{
    config::{self, RuleDefinition},
    git_snapshot::{self, git},
    limits::{CONFIG_DIRECTORY, MAX_SNAPSHOT_BYTES, MAX_SNAPSHOT_FILE_BYTES, MAX_SNAPSHOT_FILES},
};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read,
    path::Path,
    time::Duration,
};

const MAX_PATHS: usize = 4096;
const MAX_SHARED_PATHS: usize = 64;
const MAX_PATH_CHARS: usize = 256;
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// How Git records a tracked path.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    File,
    Link,
    Other,
}

impl Entry {
    pub(crate) fn from_mode(mode: &str) -> Self {
        match mode {
            "100644" | "100755" => Self::File,
            "120000" => Self::Link,
            _ => Self::Other,
        }
    }
}

/// Which listing names the Git-tracked files of a rule.
#[derive(Clone, Copy)]
pub(crate) enum Tracked<'a> {
    /// The index of the project repository, read with working-tree content.
    Index(&'a Result<BTreeMap<String, Entry>>),
    /// An immutable import snapshot, which holds exactly the tracked files of its commit.
    Snapshot,
}

impl<'a> Tracked<'a> {
    pub(crate) fn list(
        self,
        root: &Path,
        directory: &str,
        shared: &[String],
    ) -> Result<Cow<'a, BTreeMap<String, Entry>>> {
        match self {
            Self::Index(Ok(index)) => Ok(Cow::Borrowed(index)),
            Self::Index(Err(error)) => bail!("{error:#}"),
            Self::Snapshot => {
                let mut entries = BTreeMap::new();
                let start = if directory == "." {
                    String::new()
                } else {
                    directory.to_owned()
                };
                walk(root, &start, &mut entries)?;
                for path in shared {
                    walk_path(root, path, &mut entries)?;
                }
                Ok(Cow::Owned(entries))
            }
        }
    }
}

/// Validate the shared paths a rule declares and return them. A path is a
/// file or directory of the source repository, spelled like an `@source/` path.
pub(crate) fn declared(rule: &RuleDefinition) -> Result<&[String]> {
    let id = &rule.id;
    ensure!(
        rule.shared_paths.len() <= MAX_SHARED_PATHS,
        "rule {id}: shared_paths declares at most {MAX_SHARED_PATHS} paths"
    );
    for path in &rule.shared_paths {
        ensure!(
            path.chars().count() <= MAX_PATH_CHARS
                && !path.contains(['\\', ':', '\0', '\u{fffd}'])
                && path
                    .split('/')
                    .all(|part| !part.is_empty() && part != "." && part != ".."),
            "rule {id}: shared path {path:?} must be a relative path of at most {MAX_PATH_CHARS} characters with nonempty components separated by /, without ., .., backslashes or drive prefixes"
        );
        ensure!(
            path != CONFIG_DIRECTORY && !path.starts_with(&format!("{CONFIG_DIRECTORY}/")),
            "rule {id}: shared path {path:?} must not lie inside {CONFIG_DIRECTORY}"
        );
    }
    Ok(&rule.shared_paths)
}

/// The covered files of a rule: those of its directory and those of its
/// declared shared paths. Every `@source/` path of the command must lie inside
/// one of them. `tracked` holds repository-relative paths.
pub(crate) fn covered(
    root: &Path,
    directory: &str,
    rule: &RuleDefinition,
    declared: &[String],
    tracked: &BTreeMap<String, Entry>,
) -> Result<(BTreeMap<String, String>, BTreeMap<String, String>)> {
    require_declared_sources(rule, directory, declared)?;
    let shared = shared(root, &rule.id, directory, declared, tracked)?;
    Ok((manifest(root, directory, tracked)?, shared))
}

fn inside(path: &str, parent: &str) -> bool {
    parent == "."
        || path == parent
        || path
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn require_declared_sources(
    rule: &RuleDefinition,
    directory: &str,
    declared: &[String],
) -> Result<()> {
    let Some(check) = &rule.check else {
        return Ok(());
    };
    for (argument, path) in check.command.source_references() {
        ensure!(
            inside(path, directory) || declared.iter().any(|shared| inside(path, shared)),
            "rule {}: check.command argument {argument:?} lies outside the rule directory and the declared shared_paths",
            rule.id
        );
    }
    Ok(())
}

fn shared(
    root: &Path,
    id: &str,
    directory: &str,
    declared: &[String],
    tracked: &BTreeMap<String, Entry>,
) -> Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    let mut total = 0;
    for shared in declared {
        let ancestors = shared.match_indices('/').map(|(end, _)| &shared[..end]);
        ensure!(
            !ancestors
                .chain([shared.as_str()])
                .any(|part| tracked.contains_key(&format!("{part}/ruleset.toml"))),
            "rule {id}: shared path {shared:?} must not lie inside a Rule Set directory"
        );
        let under: Vec<(&String, Entry)> = tracked
            .iter()
            .filter(|(path, _)| inside(path, shared))
            .map(|(path, entry)| (path, *entry))
            .collect();
        ensure!(
            !under.is_empty(),
            "rule {id}: shared path {shared:?} does not exist or has no tracked files"
        );
        for (path, entry) in under {
            if inside(path, directory) {
                continue;
            }
            ensure!(
                entry == Entry::File,
                "rule {id}: {path} is not a regular file, which makes the rule ineligible for a digest"
            );
            ensure!(
                path.chars().count() <= MAX_PATH_CHARS && !path.contains(['\\', '\0', '\u{fffd}']),
                "{path}: covered file paths must be UTF-8 without backslashes and at most {MAX_PATH_CHARS} characters"
            );
            if files.contains_key(path) {
                continue;
            }
            ensure!(
                files.len() < MAX_PATHS,
                "rule {id}: shared paths cover at most {MAX_PATHS} files"
            );
            let content = read(root, path)?;
            total += content.len() as u64;
            ensure!(
                total <= MAX_SNAPSHOT_BYTES,
                "rule {id}: the shared files exceed {MAX_SNAPSHOT_BYTES} bytes"
            );
            files.insert(path.clone(), hash(&content));
        }
    }
    Ok(files)
}

/// Map each covered file, relative to the rule directory, to the hash of its
/// content in `root`. `tracked` holds repository-relative paths.
pub(crate) fn manifest(
    root: &Path,
    directory: &str,
    tracked: &BTreeMap<String, Entry>,
) -> Result<BTreeMap<String, String>> {
    let prefix = if directory == "." {
        String::new()
    } else {
        format!("{directory}/")
    };
    let inside: Vec<(&str, &str, Entry)> = tracked
        .iter()
        .filter_map(|(path, entry)| {
            path.strip_prefix(&prefix)
                .map(|relative| (path.as_str(), relative, *entry))
        })
        .collect();
    let nested: BTreeSet<&str> = inside
        .iter()
        .filter_map(|(_, relative, _)| {
            let (parent, name) = relative.rsplit_once('/')?;
            matches!(name, "rule.toml" | "ruleset.toml").then_some(parent)
        })
        .collect();
    let mut files = BTreeMap::new();
    let mut total = 0;
    for (path, relative, entry) in inside {
        if matches!(relative, "rule.toml" | "rule.yaml")
            || nested.iter().any(|parent| {
                relative
                    .strip_prefix(parent)
                    .is_some_and(|r| r.starts_with('/'))
            })
        {
            continue;
        }
        match entry {
            Entry::File => {}
            Entry::Link => {
                bail!("{path} is a symbolic link, which makes the rule ineligible for a digest")
            }
            Entry::Other => {
                bail!("{path} is not a regular file, which makes the rule ineligible for a digest")
            }
        }
        ensure!(
            relative.chars().count() <= MAX_PATH_CHARS
                && !relative.contains(['\\', '\0', '\u{fffd}']),
            "{path}: covered file paths must be UTF-8 without backslashes and at most {MAX_PATH_CHARS} characters"
        );
        ensure!(
            files.len() < MAX_PATHS,
            "a rule directory covers at most {MAX_PATHS} files"
        );
        let content = read(root, path)?;
        total += content.len() as u64;
        ensure!(
            total <= MAX_SNAPSHOT_BYTES,
            "the files of a rule directory exceed {MAX_SNAPSHOT_BYTES} bytes"
        );
        files.insert(relative.to_owned(), hash(&content));
    }
    Ok(files)
}

fn hash(content: &[u8]) -> String {
    let digest = match std::str::from_utf8(content) {
        Ok(text) => Sha256::digest(text.replace("\r\n", "\n").replace('\r', "\n")),
        Err(_) => Sha256::digest(content),
    };
    format!("sha256:{}", crate::hex(&digest))
}

fn read(root: &Path, path: &str) -> Result<Vec<u8>> {
    let full = config::source_path(root, Path::new(path))
        .with_context(|| format!("cannot read covered file {path}"))?;
    ensure!(
        full.symlink_metadata()?.is_file(),
        "{path} is not a regular file, which makes the rule ineligible for a digest"
    );
    let mut content = Vec::new();
    File::open(&full)
        .and_then(|file| {
            file.take(MAX_SNAPSHOT_FILE_BYTES + 1)
                .read_to_end(&mut content)
        })
        .with_context(|| format!("cannot read covered file {path}"))?;
    ensure!(
        content.len() as u64 <= MAX_SNAPSHOT_FILE_BYTES,
        "{path} exceeds {MAX_SNAPSHOT_FILE_BYTES} bytes"
    );
    Ok(content)
}

/// List the paths in the index of the repository at `root`, relative to it.
pub(crate) fn index(root: &Path) -> Result<BTreeMap<String, Entry>> {
    let output =
        git_snapshot::path_output(git(root).args(["ls-files", "-z", "--stage"]), GIT_TIMEOUT)?;
    ensure!(
        output.status.success() && !output.timed_out && !output.stdout.truncated,
        "Git could not list the tracked files of the repository"
    );
    let mut entries = BTreeMap::new();
    for line in output.stdout.text.split_terminator('\0') {
        let (metadata, path) = line.split_once('\t').context("invalid Git index entry")?;
        let mode = metadata.split(' ').next().unwrap_or_default();
        // Unmerged paths list one entry per stage.
        entries.insert(path.to_owned(), Entry::from_mode(mode));
        ensure!(
            entries.len() <= MAX_SNAPSHOT_FILES,
            "the repository exceeds {MAX_SNAPSHOT_FILES} tracked files"
        );
    }
    Ok(entries)
}

fn walk_path(root: &Path, path: &str, entries: &mut BTreeMap<String, Entry>) -> Result<()> {
    match root.join(path).symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => walk(root, path, entries),
        Ok(metadata) => {
            let entry = if metadata.file_type().is_symlink() {
                Entry::Link
            } else if metadata.is_file() {
                Entry::File
            } else {
                Entry::Other
            };
            entries.insert(path.to_owned(), entry);
            Ok(())
        }
        Err(_) => Ok(()),
    }
}

fn walk(root: &Path, directory: &str, entries: &mut BTreeMap<String, Entry>) -> Result<()> {
    for item in fs::read_dir(root.join(directory))? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_str().context("snapshot paths must be UTF-8")?;
        let path = if directory.is_empty() {
            name.to_owned()
        } else {
            format!("{directory}/{name}")
        };
        let kind = item.file_type()?;
        if kind.is_dir() {
            walk(root, &path, entries)?;
            continue;
        }
        let entry = if kind.is_symlink() {
            Entry::Link
        } else if kind.is_file() {
            Entry::File
        } else {
            Entry::Other
        };
        entries.insert(path, entry);
        ensure!(
            entries.len() <= MAX_SNAPSHOT_FILES,
            "the rule directory exceeds {MAX_SNAPSHOT_FILES} files"
        );
    }
    Ok(())
}

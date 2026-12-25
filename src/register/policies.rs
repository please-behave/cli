mod assignments;

use super::{
    INVALID_RECEIPT, MAX_BATCH_BYTES, MAX_RECEIPT_BYTES, Receipt, State, committed_text, git_text,
    post, report_outcomes, validate_source,
};
use crate::{config, discovery, rule_digest};
use anyhow::{Context, Result, anyhow, ensure};
use jsonschema::Validator;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::LazyLock,
};
use ureq::http::{HeaderValue, Uri};

const MAX_POLICIES: usize = 100;
const MAX_CLASSES: usize = 100;
const MAX_ASSIGNMENTS: usize = 100;
const MAX_STAGES: usize = 256;
const MAX_REPOSITORIES: usize = 256;
const MAX_WAIVERS: usize = 256;

const SCHEMA_TEXT: &str = include_str!("../../why/contracts/configuration/policy.schema.json");

static SCHEMA: LazyLock<Result<Validator>> = LazyLock::new(|| {
    let schema = serde_json::from_str(SCHEMA_TEXT)?;
    jsonschema::options()
        .should_validate_formats(true)
        .build(&schema)
        .map_err(|error| anyhow!("cannot compile embedded policy schema: {}", error.masked()))
});

#[derive(Serialize)]
pub(super) struct Batch<'a> {
    policies: Vec<Policy<'a>>,
}

#[derive(Serialize)]
struct Policy<'a> {
    source: &'a str,
    path: String,
    commit: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    document: Value,
    #[serde(skip)]
    digest: String,
}

#[derive(Deserialize, Serialize)]
struct Body {
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    classes: BTreeMap<String, Class>,
    assignments: Vec<Assignment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    waivers: Vec<Waiver>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Class {
    All,
    Attribute { name: String, values: Vec<String> },
    Repositories { repositories: Vec<String> },
}

#[derive(Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct Assignment {
    rule_set: RuleSet,
    classes: Vec<String>,
    stages: Vec<Stage>,
}

#[derive(Clone, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct RuleSet {
    source: String,
    path: String,
    id: String,
}

#[derive(Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct Waiver {
    repository: String,
    rule_set: RuleSet,
    reason: String,
    expires: String,
}

#[derive(Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct Stage {
    date: String,
    minimum_version: String,
}

fn is_policy(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "policy.toml")
}

pub(super) fn definition_paths<'a>(
    paths: impl Iterator<Item = &'a str>,
) -> Result<BTreeSet<PathBuf>> {
    paths
        .map(Path::new)
        .filter(|path| is_policy(path) || assignments::policy_of(path).is_some())
        .map(|path| {
            ensure!(
                !path.to_string_lossy().contains('\u{fffd}'),
                "{}: unsupported non-UTF-8 policy path",
                path.display()
            );
            config::relative(path)?;
            Ok(path.to_owned())
        })
        .collect()
}

pub(super) fn require_locations(
    policies: &BTreeSet<PathBuf>,
    rules: &BTreeSet<PathBuf>,
    sets: &BTreeSet<PathBuf>,
) -> Result<()> {
    for policy in policies {
        let inside_rule =
            rules.contains(Path::new(".")) || policy.ancestors().any(|path| rules.contains(path));
        let inside_set = policy
            .ancestors()
            .skip(1)
            .any(|path| sets.contains(&path.join("ruleset.toml")));
        ensure!(
            !inside_rule && !inside_set,
            "{} must be outside Rule and Rule Set directories",
            policy.display()
        );
    }
    Ok(())
}

pub(super) fn require_outside_shared(
    policies: &BTreeSet<PathBuf>,
    shared: &[String],
) -> Result<()> {
    for policy in policies {
        ensure!(
            !shared.iter().any(|path| policy.starts_with(path)),
            "{} must be outside declared shared paths",
            policy.display()
        );
    }
    Ok(())
}

pub(super) fn require_committed_shared_paths(
    root: &Path,
    tree: &BTreeMap<&str, (&str, &str)>,
    rules: &BTreeSet<PathBuf>,
    policies: &BTreeSet<PathBuf>,
) -> Result<()> {
    #[derive(Deserialize)]
    struct SharedPaths {
        #[serde(default)]
        shared_paths: Vec<String>,
    }

    for directory in rules {
        let path = rule_digest::portable_path(&directory.join("rule.toml"))?;
        if let Some(("100644" | "100755", oid)) = tree.get(path.as_str()) {
            let text = git_text(root, &["cat-file", "blob", oid])?;
            if let Ok(rule) = toml::from_str::<SharedPaths>(&text) {
                require_outside_shared(policies, &rule.shared_paths)?;
            }
        }
    }
    Ok(())
}

pub(super) fn prepare<'a>(
    root: &Path,
    source: &'a str,
    commit: &'a str,
    tree: &BTreeMap<&str, (&str, &str)>,
    paths: &BTreeSet<PathBuf>,
) -> Result<Batch<'a>> {
    let files = assignments::by_policy(paths)?;
    ensure!(
        files.len() <= MAX_POLICIES,
        "registration exceeds the gateway limit of {MAX_POLICIES} policies per batch"
    );
    if !paths.is_empty() {
        validate_policy_source(source)?;
    }
    let policies = files
        .iter()
        .map(|(path, assignment_files)| {
            prepare_one(root, source, commit, tree, path, assignment_files)
                .with_context(|| format!("cannot register policy {}", path.display()))
        })
        .collect::<Result<_>>()?;
    Ok(Batch { policies })
}

fn prepare_one<'a>(
    root: &Path,
    source: &'a str,
    commit: &'a str,
    tree: &BTreeMap<&str, (&str, &str)>,
    file: &Path,
    assignment_files: &[&Path],
) -> Result<Policy<'a>> {
    let path = rule_digest::portable_path(file.parent().context("missing policy directory")?)?;
    let bytes = path.as_bytes();
    ensure!(
        path.chars().count() <= 256
            && !path.starts_with('\\')
            && !matches!(bytes, [first, b':', ..] if first.is_ascii_alphabetic()),
        "invalid policy registration directory"
    );
    let text = committed_text(root, file, MAX_BATCH_BYTES as u64, tree)?;
    let mut document = parse(&text)?;
    let mut body: Body = validated(&SCHEMA, &document)?;
    let version = body.version.clone();
    body.canonicalize()?;
    assignments::merge(root, tree, file, assignment_files, &mut document, &mut body)?;
    let digest = body.canonical_digest()?;
    Ok(Policy {
        source,
        path,
        commit,
        version,
        document,
        digest,
    })
}

fn parse(text: &str) -> Result<Value> {
    let mut document: toml::Table = toml::from_str(text).map_err(|error| {
        anyhow!(
            "invalid TOML: {}",
            crate::discovery::syntax_problem(text, &error)
        )
    })?;
    ensure!(
        matches!(document.get("format"), Some(toml::Value::Integer(2))),
        "format must be the integer 2"
    );
    for (list, field) in [("assignments", "stages"), ("waivers", "")] {
        let Some(entries) = document.get_mut(list).and_then(toml::Value::as_array_mut) else {
            continue;
        };
        for entry in entries {
            if field.is_empty() {
                local_date_to_string(entry, "expires");
            } else if let Some(stages) = entry.get_mut(field).and_then(toml::Value::as_array_mut) {
                for stage in stages {
                    local_date_to_string(stage, "date");
                }
            }
        }
    }
    Ok(serde_json::to_value(document)?)
}

fn local_date_to_string(table: &mut toml::Value, key: &str) {
    if let Some(date) = table.get_mut(key)
        && let Some(local) = date.as_datetime()
        && let (Some(value), None, None) = (local.date, local.time, local.offset)
    {
        *date = toml::Value::String(value.to_string());
    }
}

fn validated<T: DeserializeOwned>(
    schema: &LazyLock<Result<Validator>>,
    document: &Value,
) -> Result<T> {
    let schema = schema.as_ref().map_err(|error| anyhow!("{error:#}"))?;
    schema.validate(document).map_err(|error| {
        let path = error.instance_path().to_string();
        let path = if path.is_empty() { "<root>" } else { &path };
        anyhow!("field {path}: {}", error.masked())
    })?;
    Ok(T::deserialize(document)?)
}

fn validate_policy_source(source: &str) -> Result<()> {
    validate_source(source)?;
    ensure!(
        !source.as_bytes().ends_with(b".git")
            && source
                .split_once('/')
                .is_some_and(|(host, _)| !host.contains(char::is_whitespace)),
        "policy source must be a normalized Git repository identity"
    );
    Ok(())
}

impl Body {
    fn canonicalize(&mut self) -> Result<()> {
        for class in self.classes.values_mut() {
            match class {
                Class::All => {}
                Class::Attribute { values, .. } => {
                    values.sort_by_cached_key(|value| rule_digest::normalize_line_endings(value));
                }
                Class::Repositories { repositories } => {
                    ensure!(
                        repositories.len() <= MAX_REPOSITORIES,
                        "too many repositories in class"
                    );
                    for repository in repositories.iter() {
                        validate_policy_source(repository)?;
                    }
                    repositories.sort_unstable();
                }
            }
        }
        canonicalize_entries(&mut self.assignments, &mut self.waivers, &self.classes)
    }

    fn canonical_digest(mut self) -> Result<String> {
        ensure!(
            self.classes.len() <= MAX_CLASSES
                && self.assignments.len() <= MAX_ASSIGNMENTS
                && self
                    .assignments
                    .iter()
                    .map(|item| item.stages.len())
                    .sum::<usize>()
                    <= MAX_STAGES
                && self.waivers.len() <= MAX_WAIVERS,
            "policy exceeds the document bounds"
        );
        if let Some(version) = &mut self.version
            && let Some(short) = version.strip_suffix(".0")
            && short.contains('.')
        {
            version.truncate(short.len());
        }
        self.assignments.sort_unstable();
        self.waivers.sort_unstable();
        rule_digest::digest(serde_json::to_value(self)?)
    }
}

fn canonicalize_entries(
    assignments: &mut [Assignment],
    waivers: &mut [Waiver],
    classes: &BTreeMap<String, Class>,
) -> Result<()> {
    for assignment in assignments {
        assignment.canonicalize(classes)?;
    }
    for waiver in &mut *waivers {
        validate_policy_source(&waiver.repository)?;
        validate_policy_source(&waiver.rule_set.source)?;
        waiver.rule_set.path = rule_digest::normalize_line_endings(&waiver.rule_set.path);
    }
    waivers.sort_unstable();
    ensure!(
        waivers.windows(2).all(|pair| {
            (&pair[0].repository, &pair[0].rule_set) != (&pair[1].repository, &pair[1].rule_set)
        }),
        "policy waives a repository and Rule Set more than once"
    );
    Ok(())
}

impl Assignment {
    fn canonicalize(&mut self, classes: &BTreeMap<String, Class>) -> Result<()> {
        validate_policy_source(&self.rule_set.source)?;
        ensure!(
            self.classes.iter().all(|class| classes.contains_key(class)),
            "assignment references an undeclared class"
        );
        self.rule_set.path = rule_digest::normalize_line_endings(&self.rule_set.path);
        self.classes.sort_unstable();
        self.stages.sort_unstable();
        ensure!(
            self.stages.windows(2).all(|pair| {
                pair[0].date < pair[1].date
                    && !discovery::compare_rule_versions(
                        &pair[0].minimum_version,
                        &pair[1].minimum_version,
                    )
                    .is_gt()
            }),
            "policy stage dates must be unique and minimum versions must not decrease"
        );
        Ok(())
    }
}

impl Batch<'_> {
    pub(super) fn is_empty(&self) -> bool {
        self.policies.is_empty()
    }

    pub(super) fn send(
        &self,
        endpoint: Uri,
        authorization: HeaderValue,
        body: &[u8],
        show: &mut impl FnMut(&str),
    ) -> Result<bool> {
        let (receipt, exchange): (Receipt, _) =
            post(endpoint, authorization, body, MAX_RECEIPT_BYTES)?;
        if !receipt.outcomes.iter().all(|item| {
            rule_digest::valid_digest(&item.digest) && !matches!(item.outcome, State::Conflict)
        }) {
            return Err(exchange.invalid_receipt(INVALID_RECEIPT));
        }
        report_outcomes(
            self.policies.iter().map(|policy| {
                (
                    format!("policy {} ({})", policy.path, &policy.commit[..7]),
                    policy.digest.as_str(),
                )
            }),
            receipt,
            &exchange,
            show,
        )
    }
}

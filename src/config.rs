use crate::limits::{
    CONFIG_DIRECTORY, DEFAULT_FAIL_FAST_TERMINATION_GRACE_SECONDS, DEFAULT_MAX_PARALLEL,
    MAX_CONTEXT_ENTRIES, MAX_CONTEXT_HEADINGS, MAX_DISPLAY_FILES, MAX_ID_BYTES,
    MAX_TIMEOUT_SECONDS, MAX_TOTAL_INSTRUCTION_BYTES,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};

pub use crate::limits::{
    MAX_INSTRUCTION_BYTES as MAX_INSTRUCTIONS, MAX_METADATA_BYTES as MAX_METADATA,
};

pub const GIT_EVENTS: &[&str] = &["commit-msg", "pre-commit", "pre-push"];

pub fn path(relative: impl AsRef<Path>) -> PathBuf {
    // A trailing slash would make symlink_metadata follow a directory symlink.
    if relative.as_ref().as_os_str().is_empty() {
        PathBuf::from(CONFIG_DIRECTORY)
    } else {
        Path::new(CONFIG_DIRECTORY).join(relative)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_adapter: Option<String>,
    #[serde(default)]
    pub execution: Execution,
    #[serde(default)]
    pub context: ContextSettings,
    #[serde(default)]
    pub report: ReportSettings,
    #[serde(default)]
    pub review: ReviewSettings,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "publish_settings"
    )]
    pub publish: Option<PublishSettings>,
    #[serde(default)]
    pub targets: Vec<DeploymentTarget>,
    #[serde(default = "default_display")]
    pub max_display_files: usize,
    #[serde(default)]
    pub execution_points: ExecutionPoints,
    #[serde(default)]
    pub imports: Vec<crate::external::Import>,
    #[serde(default)]
    pub adapter_imports: Vec<crate::external::AdapterImport>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentTarget {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

pub(crate) fn valid_target_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 64
        && bytes
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

impl Config {
    pub(crate) fn validate_targets(&self) -> Result<()> {
        const MAX_TARGETS: usize = 100;
        ensure!(
            self.targets.len() <= MAX_TARGETS,
            "targets must contain at most {MAX_TARGETS} entries"
        );
        for (index, target) in self.targets.iter().enumerate() {
            ensure!(
                valid_target_name(&target.name),
                "targets[{}].name must start with an ASCII letter or digit and contain 1 to 64 ASCII letters, digits, dots, underscores or hyphens",
                index + 1
            );
            if let Some(description) = &target.description {
                ensure!(
                    (1..=512).contains(&description.chars().count()) && !description.contains('\0'),
                    "targets[{}].description must contain 1 to 512 Unicode characters without NUL",
                    index + 1
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Execution {
    pub max_parallel: std::num::NonZeroUsize,
    pub fail_fast_terminate_running_instances: bool,
    pub fail_fast_termination_grace_seconds: u64,
}
impl Default for Execution {
    fn default() -> Self {
        Self {
            max_parallel: std::num::NonZeroUsize::new(DEFAULT_MAX_PARALLEL)
                .unwrap_or(std::num::NonZeroUsize::MIN),
            fail_fast_terminate_running_instances: false,
            fail_fast_termination_grace_seconds: DEFAULT_FAIL_FAST_TERMINATION_GRACE_SECONDS,
        }
    }
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContextSettings {
    pub retain_runs: usize,
    pub max_section_bytes: u64,
}
impl Default for ContextSettings {
    fn default() -> Self {
        Self {
            retain_runs: crate::limits::DEFAULT_CONTEXT_RETAIN_RUNS,
            max_section_bytes: crate::limits::DEFAULT_CONTEXT_SECTION_BYTES,
        }
    }
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReportSettings {
    pub retain_runs: usize,
}
impl Default for ReportSettings {
    fn default() -> Self {
        Self {
            retain_runs: crate::limits::DEFAULT_REPORT_RETAIN_RUNS,
        }
    }
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReviewSettings {
    pub max_scope_files: usize,
}
impl Default for ReviewSettings {
    fn default() -> Self {
        Self {
            max_scope_files: crate::limits::DEFAULT_MAX_SCOPE_FILES,
        }
    }
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublishSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(default)]
    pub run_at: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct RemovedPublishField(pub(crate) &'static str);

impl RemovedPublishField {
    pub(crate) const NAMES: [&str; 2] = ["auth", "key_env"];
}

impl std::fmt::Display for RemovedPublishField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "unknown field `{}` in [publish]; remove auth and key_env. Automatic delivery uses PLEASE_GATEWAY_KEY and explicit commands use GitHub OIDC",
            self.0
        )
    }
}

impl std::error::Error for RemovedPublishField {}

fn publish_settings<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<PublishSettings>, D::Error> {
    let Some(table) = Option::<toml::Table>::deserialize(deserializer)? else {
        return Ok(None);
    };
    for field in RemovedPublishField::NAMES {
        if table.contains_key(field) {
            return Err(serde::de::Error::custom(RemovedPublishField(field)));
        }
    }
    table.try_into().map(Some).map_err(serde::de::Error::custom)
}

impl PublishSettings {
    pub(crate) fn links_commits(&self) -> bool {
        self.run_at
            .iter()
            .any(|point| matches!(point.as_str(), "pre-commit" | "commit-msg"))
    }

    pub(crate) fn validate(&self) -> Result<()> {
        for point in &self.run_at {
            ensure!(
                GIT_EVENTS.contains(&point.as_str()),
                "publish.run_at only accepts pre-commit, commit-msg and pre-push; use please publish to deliver runs at {point:?}"
            );
        }
        if let Some(repository) = &self.repository {
            ensure!(
                !repository.is_empty()
                    && repository.chars().count() <= 2048
                    && repository.trim() == repository
                    && !repository.chars().any(char::is_control),
                "publish.repository must be 1 to 2048 characters without surrounding whitespace or control characters"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterProfile {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub requirements: RuntimeRequirements,
    pub timeout_seconds: u64,
    #[serde(default, deserialize_with = "adapter_parameters")]
    pub parameters: BTreeMap<String, serde_json::Value>,
}
fn adapter_parameters<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, serde_json::Value>, D::Error> {
    fn convert(value: toml::Value) -> Result<serde_json::Value> {
        Ok(match value {
            toml::Value::Float(n) => serde_json::Value::Number(
                serde_json::Number::from_f64(n)
                    .context("adapter parameters require finite numbers")?,
            ),
            toml::Value::Datetime(_) => {
                anyhow::bail!("adapter parameters do not support TOML dates; use a string")
            }
            toml::Value::Array(values) => {
                serde_json::Value::Array(values.into_iter().map(convert).collect::<Result<_>>()?)
            }
            toml::Value::Table(values) => serde_json::Value::Object(
                values
                    .into_iter()
                    .map(|(k, v)| Ok((k, convert(v)?)))
                    .collect::<Result<_>>()?,
            ),
            value => serde_json::to_value(value)?,
        })
    }
    let values = BTreeMap::<String, toml::Value>::deserialize(deserializer)?;
    values
        .into_iter()
        .map(|(k, v)| convert(v).map(|v| (k, v)).map_err(serde::de::Error::custom))
        .collect()
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeRequirements {
    pub env: Vec<String>,
    pub executables: Vec<String>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewContext {
    pub path: String,
    #[serde(default)]
    pub headings: Vec<String>,
}
/// A loaded check retaining its source boundary and declaring directory for execution.
#[derive(Debug, Clone, Serialize)]
pub struct Check {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub command: crate::check_command::Command,
    pub source_root: PathBuf,
    pub rule_directory: PathBuf,
    pub timeout_seconds: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Trigger>,
    pub run_at: Vec<String>,
    pub parameters: crate::parameters::Binding,
}
/// What a review receives besides its instructions.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ReviewInclusion {
    pub include_content: bool,
    pub include_change_set: bool,
}
#[derive(Debug, Clone, Serialize)]
pub struct Review {
    pub adapter_parameters: BTreeMap<String, serde_json::Value>,
    #[serde(flatten)]
    pub inclusion: ReviewInclusion,
    pub trigger: Option<Trigger>,
    pub adapter: Option<String>,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub blocking: bool,
    pub context: Vec<ReviewContext>,
    pub run_at: Vec<String>,
    pub text: String,
    pub parameters: crate::parameters::Binding,
    pub execution_error: Option<String>,
}
pub(crate) fn default_true() -> bool {
    true
}
fn default_display() -> usize {
    MAX_DISPLAY_FILES
}
fn default_timeout() -> u64 {
    30
}

/// The single rule document format used by local and imported rules.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuleDefinition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<Vec<String>>,
    pub id: String,
    // Retain the TOML type so discovery can diagnose invalid values with the rule ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<toml::Value>,
    pub name: Option<String>,
    pub description: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Reviews only; defaults to true. A check must not declare it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocking: Option<bool>,
    #[serde(default)]
    pub run_at: Vec<String>,
    /// Paths of the source repository outside the rule directory that the
    /// rule digest covers as shared code.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_paths: Vec<String>,
    #[serde(default)]
    pub parameters: BTreeMap<String, crate::parameters::Declaration>,
    pub check: Option<CheckDefinition>,
    pub review: Option<ReviewDefinition>,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckDefinition {
    pub resource: Option<String>,
    #[serde(deserialize_with = "crate::check_command::deserialize")]
    pub command: crate::check_command::Command,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Trigger>,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewDefinition {
    #[serde(
        default,
        deserialize_with = "adapter_parameters",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub parameters: BTreeMap<String, serde_json::Value>,
    #[serde(default = "default_true")]
    pub include_content: bool,
    #[serde(default)]
    pub include_change_set: bool,
    pub trigger: Option<Trigger>,
    pub adapter: Option<String>,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context: Vec<ReviewContext>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    pub changed_files: Vec<String>,
}
#[derive(Debug)]
pub struct Project {
    pub root: PathBuf,
    pub config: Config,
    pub adapter: Option<AdapterProfile>,
    pub adapters: BTreeMap<String, AdapterProfile>,
    pub external_adapters: BTreeMap<String, crate::external::AdapterSource>,
    pub checks: Vec<Check>,
    pub reviews: Vec<Review>,
    pub rule_sets: Vec<RuleSet>,
    pub(crate) versioned_rule_sets: BTreeMap<crate::rules::RuleSetIdentity, BTreeSet<String>>,
    pub effective: crate::rules::EffectiveConfig,
    pub(crate) rule_metadata: BTreeMap<String, crate::rule_digest::RuleMetadata>,
    /// Absolute path of the current run's context file, set once per execution.
    pub context: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionPoints {
    #[serde(default)]
    pub custom: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuleSet {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<toml::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub description: String,
    pub rules: Vec<RuleReference>,
    pub run_at: Vec<String>,
}

/// A scope-local rule ID (or an external Rule directory) with optional assignments.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum RuleReference {
    Id(String),
    Configured {
        id: String,
        run_at: Option<Vec<String>>,
    },
}
impl RuleReference {
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Id(id) | Self::Configured { id, .. } => id,
        }
    }
    pub(crate) fn id_mut(&mut self) -> &mut String {
        match self {
            Self::Id(id) | Self::Configured { id, .. } => id,
        }
    }
    pub(crate) fn run_at(&self) -> Option<&[String]> {
        match self {
            Self::Id(_) => None,
            Self::Configured { run_at, .. } => run_at.as_deref(),
        }
    }
}
impl From<String> for RuleReference {
    fn from(id: String) -> Self {
        Self::Id(id)
    }
}

pub fn relative(path: &Path) -> Result<()> {
    ensure!(
        !path.as_os_str().is_empty() && !path.is_absolute(),
        "path must be nonempty and relative: {}",
        path.display()
    );
    ensure!(
        path.components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "path cannot traverse parents: {}",
        path.display()
    );
    Ok(())
}
/// Resolve a source resource without following any symlink component.
pub(crate) fn source_path(root: &Path, relative: &Path) -> Result<PathBuf> {
    self::relative(relative)?;
    let mut path = root.to_path_buf();
    ensure!(
        path.symlink_metadata()?.is_dir() && !path.symlink_metadata()?.file_type().is_symlink(),
        "source boundary must be a directory, not a symlink"
    );
    for part in relative.components() {
        if let Component::Normal(part) = part {
            path.push(part);
            let metadata = path.symlink_metadata().context("missing source path")?;
            ensure!(
                !metadata.file_type().is_symlink(),
                "source symlink traversal is unsupported"
            );
        }
    }
    ensure!(
        path.canonicalize()?.starts_with(root.canonicalize()?),
        "source escapes selected directory"
    );
    Ok(path)
}

pub fn inside(root: &Path, path: &Path) -> Result<PathBuf> {
    relative(path)?;
    let root = root.canonicalize()?;
    let p = root
        .join(path)
        .canonicalize()
        .with_context(|| format!("missing path {}", path.display()))?;
    ensure!(
        p.starts_with(root),
        "path escapes project: {}",
        path.display()
    );
    Ok(p)
}
pub fn read_bounded(path: &Path, limit: u64) -> Result<String> {
    ensure!(
        path.metadata()?.is_file(),
        "{} must be a regular file",
        path.display()
    );
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "{} exceeds {} bytes",
        path.display(),
        limit
    );
    String::from_utf8(bytes).context("file must be UTF-8")
}
fn timeout(value: u64) -> Result<()> {
    ensure!(
        (1..=MAX_TIMEOUT_SECONDS).contains(&value),
        "timeout_seconds must be 1..={MAX_TIMEOUT_SECONDS}"
    );
    Ok(())
}
pub(crate) fn nonempty(value: &str, name: &str) -> Result<()> {
    ensure!(
        !value.trim().is_empty() && !value.contains('\0'),
        "{name} must be nonempty and contain no NUL"
    );
    Ok(())
}
pub(crate) fn identity(id: &str, description: &str, ids: &mut BTreeSet<String>) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= MAX_ID_BYTES
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c)),
        "invalid id {id:?}: use 1..{MAX_ID_BYTES} ASCII letters, digits, - or _"
    );
    ensure!(
        !id.starts_with("please-"),
        "IDs beginning please- are reserved"
    );
    ensure!(ids.insert(id.to_owned()), "duplicate id: {id}");
    nonempty(description, "description")
}
pub fn load(root: &Path) -> Result<Project> {
    crate::external::load(root, false, None, None)
}

/// Refresh external sources and publish resolution state only after full validation.
pub fn refresh(root: &Path) -> Result<(Project, bool)> {
    let mut changed = false;
    let project = crate::external::load_with_changes(root, true, None, None, &mut changed)?;
    Ok((project, changed))
}

fn assignments(loaded: &crate::discovery::Loaded) -> Vec<crate::rules::Assignment> {
    loaded
        .checks
        .iter()
        .map(|(source, rule)| crate::rules::Assignment {
            id: rule.id.clone(),
            enabled: rule.enabled,
            run_at: rule.run_at.clone(),
            source: source.clone(),
        })
        .chain(
            loaded
                .reviews
                .iter()
                .map(|(source, rule)| crate::rules::Assignment {
                    id: rule.id.clone(),
                    enabled: rule.enabled,
                    run_at: rule.run_at.clone(),
                    source: source.clone(),
                }),
        )
        .collect()
}

fn validate_settings(config: &Config) -> Result<()> {
    config.validate_targets().context(".please/config.toml")?;
    if let Some(publish) = &config.publish {
        publish.validate().context(".please/config.toml")?;
    }
    ensure!(
        (1..=MAX_TIMEOUT_SECONDS).contains(&config.execution.fail_fast_termination_grace_seconds),
        ".please/config.toml: execution.fail_fast_termination_grace_seconds must be 1..={MAX_TIMEOUT_SECONDS}"
    );
    ensure!(
        cfg!(unix) || !config.execution.fail_fast_terminate_running_instances,
        ".please/config.toml: execution.fail_fast_terminate_running_instances requires Unix process groups"
    );
    ensure!(
        (1..=crate::limits::MAX_CONTEXT_RETAIN_RUNS).contains(&config.context.retain_runs),
        ".please/config.toml: context.retain_runs must be 1..={}",
        crate::limits::MAX_CONTEXT_RETAIN_RUNS
    );
    ensure!(
        (1..=crate::limits::MAX_REPORT_RETAIN_RUNS).contains(&config.report.retain_runs),
        ".please/config.toml: report.retain_runs must be 1..={}",
        crate::limits::MAX_REPORT_RETAIN_RUNS
    );
    ensure!(
        (1..=crate::limits::MAX_SCOPE_FILES).contains(&config.review.max_scope_files),
        ".please/config.toml: review.max_scope_files must be 1..={}",
        crate::limits::MAX_SCOPE_FILES
    );
    ensure!(
        (crate::limits::MIN_CONTEXT_SECTION_BYTES..=crate::limits::MAX_CONTEXT_SECTION_BYTES)
            .contains(&config.context.max_section_bytes),
        ".please/config.toml: context.max_section_bytes must be {}..={}",
        crate::limits::MIN_CONTEXT_SECTION_BYTES,
        crate::limits::MAX_CONTEXT_SECTION_BYTES
    );
    nonempty(&config.project, "project").context(".please/config.toml")?;
    ensure!(
        (1..=MAX_DISPLAY_FILES).contains(&config.max_display_files),
        ".please/config.toml: max_display_files must be 1..={MAX_DISPLAY_FILES}"
    );
    Ok(())
}

fn validated_adapters(
    loaded: Vec<(PathBuf, String, AdapterProfile)>,
) -> Result<BTreeMap<String, AdapterProfile>> {
    let mut adapters = BTreeMap::new();
    for (path, id, config) in loaded {
        let mut ids = BTreeSet::new();
        identity(&id, "adapter profile", &mut ids)
            .and_then(|()| validate_adapter(&config))
            .with_context(|| format!("invalid adapter profile {id:?} ({})", path.display()))?;
        ensure!(
            adapters.insert(id.clone(), config).is_none(),
            "duplicate adapter profile identifier {id:?}"
        );
    }
    Ok(adapters)
}

fn validate_check(check: &Check, ids: &mut BTreeSet<String>) -> Result<()> {
    identity(&check.id, &check.description, ids)?;
    timeout(check.timeout_seconds)?;
    if let Some(trigger) = &check.trigger {
        crate::trigger::validate(trigger)?;
    }
    for dependency in &check.depends_on {
        ensure!(
            !dependency.is_empty()
                && dependency.trim() == dependency
                && !dependency.chars().any(char::is_control),
            "depends_on: expected nonempty exact check identities without control characters or surrounding whitespace"
        );
    }
    if let Some(resource) = &check.resource {
        ensure!(
            !resource.is_empty()
                && resource.trim() == resource
                && !resource.chars().any(char::is_control),
            "resource must be nonempty without control characters or surrounding whitespace"
        );
    }
    Ok(())
}

fn validate_review(
    root: &Path,
    review: &mut Review,
    ids: &mut BTreeSet<String>,
    instruction_bytes: &mut usize,
) -> Result<()> {
    identity(&review.id, &review.description, ids)?;
    if let Some(trigger) = &review.trigger {
        crate::trigger::validate(trigger)?;
    }
    ensure!(
        review.context.len() <= MAX_CONTEXT_ENTRIES,
        "review permits at most {MAX_CONTEXT_ENTRIES} context entries"
    );
    for source in &mut review.context {
        let full = inside(root, Path::new(&source.path))?;
        ensure!(
            full.is_file(),
            "context must be a regular file: {}",
            source.path
        );
        source.path = full
            .strip_prefix(root)?
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        ensure!(
            source.headings.len() <= MAX_CONTEXT_HEADINGS,
            "at most {MAX_CONTEXT_HEADINGS} headings per context entry"
        );
        for heading in &source.headings {
            nonempty(heading, "context heading")?;
        }
    }
    if review.execution_error.is_none() {
        nonempty(&review.text, "instructions")?;
    }
    *instruction_bytes += review.text.len();
    ensure!(
        *instruction_bytes <= MAX_TOTAL_INSTRUCTION_BYTES,
        "total review instructions exceed {MAX_TOTAL_INSTRUCTION_BYTES} bytes"
    );
    Ok(())
}

pub(crate) fn validate(root: PathBuf, loaded: crate::discovery::Loaded) -> Result<Project> {
    let assignments = assignments(&loaded);
    let config = loaded.config;
    validate_settings(&config)?;
    let adapter = match root.join(self::path("adapter.toml")).symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
        Ok(_) => Some(crate::discovery::document(
            &root,
            &self::path("adapter.toml"),
            crate::discovery::Layout::Legacy,
        )?),
    };
    if let Some(adapter) = &adapter {
        validate_adapter(adapter).context("adapter.toml")?;
    }
    let adapters = validated_adapters(loaded.adapters)?;
    let mut ids = BTreeSet::new();
    let mut checks = Vec::new();
    for (path, check) in loaded.checks {
        validate_check(&check, &mut ids)
            .with_context(|| format!("invalid check '{}' ({})", check.id, path.display()))?;
        checks.push(check);
    }
    let mut reviews = Vec::new();
    let mut instruction_bytes = 0;
    for (path, mut review) in loaded.reviews {
        validate_review(&root, &mut review, &mut ids, &mut instruction_bytes)
            .with_context(|| format!("invalid review '{}' ({})", review.id, path.display()))?;
        reviews.push(review);
    }
    checks.sort_by(|a, b| a.id.cmp(&b.id));
    reviews.sort_by(|a, b| a.id.cmp(&b.id));
    crate::review_context::collect(
        &root,
        &reviews
            .iter()
            .filter(|r| r.trigger.is_none())
            .collect::<Vec<_>>(),
    )?;
    let mut effective =
        crate::rules::resolve(&config.execution_points, &assignments, &loaded.rule_sets)?;
    effective.diagnostics.extend(loaded.diagnostics);
    let versioned_rule_sets =
        effective.versioned_rule_sets(&loaded.rule_sets, loaded.rule_source.as_deref())?;
    let rule_sets = loaded.rule_sets.into_iter().map(|(_, set)| set).collect();
    Ok(Project {
        root,
        config,
        adapter,
        adapters,
        external_adapters: BTreeMap::new(),
        checks,
        reviews,
        rule_sets,
        versioned_rule_sets,
        effective,
        rule_metadata: loaded.rule_metadata,
        context: None,
    })
}

/// Shared validation for legacy and named configurations.
pub(crate) fn validate_adapter(adapter: &AdapterProfile) -> Result<()> {
    nonempty(&adapter.command, "adapter command")?;
    ensure!(
        adapter.args.iter().all(|arg| !arg.contains('\0')),
        "adapter args must contain no NUL"
    );
    for name in &adapter.requirements.env {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .enumerate()
                    .all(|(i, b)| b.is_ascii_alphabetic()
                        || b == b'_'
                        || (i > 0 && b.is_ascii_digit())),
            "invalid required environment variable name"
        );
    }
    for executable in &adapter.requirements.executables {
        ensure!(
            !executable.trim().is_empty() && !executable.contains('\0'),
            "invalid required executable"
        );
    }
    if adapter.timeout_seconds != 0 {
        timeout(adapter.timeout_seconds)?;
    }

    Ok(())
}

impl Project {
    pub(crate) fn resolve_adapters(&mut self) -> Result<()> {
        if let Some(id) = &self.config.default_adapter {
            ensure!(
                self.adapters.contains_key(id),
                ".please/config.toml: unknown default adapter profile {id:?}"
            );
        }
        for review in &mut self.reviews {
            if review.adapter.is_none() {
                review.adapter.clone_from(&self.config.default_adapter);
            }
            if let Some(id) = &review.adapter {
                ensure!(
                    self.adapters.contains_key(id),
                    "review {:?}: unknown adapter profile {id:?}",
                    review.id
                );
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn review_adapter(&self, review: &Review) -> Option<&AdapterProfile> {
        match &review.adapter {
            Some(id) => self.adapters.get(id),
            None => self.adapter.as_ref(),
        }
    }
}

//! Compute ledger-compatible digests from rule source files.
mod canonical;
pub(crate) mod files;
pub(crate) mod knowledge;

use crate::{
    config::{self, RuleDefinition},
    discovery,
    limits::{MAX_INSTRUCTION_BYTES, MAX_METADATA_BYTES},
    repository_identity,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    io::ErrorKind,
    path::{Component, Path},
};

pub(crate) use files::Tracked;

const MAX_DEFINITION_PROPERTIES: usize = 256;
const MAX_DEFINITION_KEY_CHARS: usize = 256;
const MAX_DEFINITION_ITEMS: usize = 1024;
const MAX_DEFINITION_STRING_CHARS: usize = 65536;

/// The repository from which the rule files were loaded.
#[derive(Clone, Copy)]
pub enum RuleSource<'a> {
    Local,
    Imported { git: &'a str },
}

/// Portable metadata captured from a rule directory before import qualification.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub path: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

impl PartialEq for RuleMetadata {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
            && self.path == other.path
            && self.id == other.id
            && self.digest == other.digest
            && match (self.version.as_deref(), other.version.as_deref()) {
                (Some(left), Some(right)) => discovery::compare_rule_versions(left, right).is_eq(),
                (None, None) => true,
                _ => false,
            }
    }
}

impl Eq for RuleMetadata {}

impl RuleMetadata {
    /// Capture the metadata of a loaded rule. An eligible rule whose digest
    /// input is unusable keeps its identity and version without a digest, and
    /// the reason is returned as a diagnostic.
    pub(crate) fn from_definition(
        source: Option<(&str, Tracked<'_>)>,
        root: &Path,
        directory: &Path,
        rule: &RuleDefinition,
        version: Option<&str>,
    ) -> (Option<Self>, Option<String>) {
        if source.is_none() && version.is_none() {
            return (None, None);
        }
        let Ok(path) = portable_path(directory) else {
            return (None, None);
        };
        let (digest, diagnostic) = match source.zip(version) {
            None => (None, None),
            Some(((source, tracked), version)) => {
                match digest_definition(
                    root,
                    directory,
                    tracked,
                    rule,
                    || Some(source.to_owned()),
                    version,
                ) {
                    Ok(digest) => (digest, None),
                    Err(error) => (
                        None,
                        Some(format!("rule {} has no digest: {error:#}", rule.id)),
                    ),
                }
            }
        };
        let metadata = Self {
            source: source.map(|(source, _)| source.to_owned()),
            path,
            id: rule.id.clone(),
            version: version.map(str::to_owned),
            digest,
        };
        (Some(metadata), diagnostic)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            [&self.path, &self.id]
                .into_iter()
                .all(|value| !value.is_empty() && !value.contains('\0'))
                && self.source.as_deref().is_none_or(|source| {
                    !source.is_empty() && !source.contains('\0') && source.chars().count() <= 2048
                })
                && (self.source.is_some() || self.version.is_some())
                && self
                    .version
                    .as_deref()
                    .is_none_or(discovery::valid_rule_version)
                && self.digest.as_deref().is_none_or(|digest| {
                    self.source.is_some() && self.version.is_some() && valid_digest(digest)
                }),
            "invalid report rule metadata"
        );
        Ok(())
    }
}

pub(crate) fn valid_digest(digest: &str) -> bool {
    digest.strip_prefix("v2:sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

#[derive(Serialize)]
struct DigestInput<'a> {
    source: &'a str,
    path: &'a str,
    id: &'a str,
    version: &'a str,
    #[serde(flatten)]
    kind: Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    description: &'a str,
    knowledge: Value,
    definition: Value,
    files: BTreeMap<String, String>,
    shared_files: BTreeMap<String, String>,
}

/// The rule material that the digest covers besides identity and display fields.
pub(crate) struct Covered {
    pub definition: Value,
    pub files: BTreeMap<String, String>,
    pub shared_files: BTreeMap<String, String>,
    pub knowledge: Value,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Kind {
    Check,
    Review { blocking: bool, prompt: String },
}

/// Digest a rule in the project repository or an already resolved import checkout.
/// `directory` is relative to that repository's root. For an import, pass the
/// configured Git selector along with the checkout root.
///
/// A local rule covers the files Git tracks with their working-tree content; an
/// imported checkout holds exactly the tracked files of its commit.
///
/// Returns `None` when the definition lacks a version or the rule has no knowledge
/// document. An eligible rule with unreadable or invalid digest input returns an error.
pub fn from_directory(
    source: RuleSource<'_>,
    root: &Path,
    directory: &Path,
) -> Result<Option<String>> {
    config::relative(directory)?;
    let definition_path = directory.join("rule.toml");
    let layout = if matches!(source, RuleSource::Local)
        && discovery::Layout::Catalog.local_rule(directory)
    {
        discovery::Layout::Catalog
    } else {
        discovery::Layout::Legacy
    };
    let rule: RuleDefinition = discovery::document(root, &definition_path, layout)?;
    let Some(version) = discovery::rule_version(&rule, &definition_path)? else {
        return Ok(None);
    };
    let index = matches!(source, RuleSource::Local).then(|| files::index(root));
    let tracked = index.as_ref().map_or(Tracked::Snapshot, Tracked::Index);
    let source = || match source {
        RuleSource::Local => repository_identity::read_origin(root),
        RuleSource::Imported { git } => repository_identity::normalize(git),
    };
    digest_definition(root, directory, tracked, &rule, source, version)
}

pub(crate) fn portable_path(directory: &Path) -> Result<String> {
    let path = directory
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_str().context("rule path must be UTF-8")),
            _ => None,
        })
        .collect::<Result<Vec<_>>>()?
        .join("/");
    Ok(if path.is_empty() { ".".into() } else { path })
}

fn digest_definition(
    root: &Path,
    directory: &Path,
    tracked: Tracked<'_>,
    rule: &RuleDefinition,
    source: impl FnOnce() -> Option<String>,
    version: &str,
) -> Result<Option<String>> {
    let knowledge_path = directory.join("rule.yaml");
    let full = match config::source_path(root, &knowledge_path) {
        Ok(path) => path,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("unsafe {}", knowledge_path.display()));
        }
    };
    let knowledge = config::read_bounded(&full, MAX_METADATA_BYTES)?;
    let identity =
        source().context("cannot determine rule source identity from a network Git remote")?;
    let knowledge = knowledge::parse(&knowledge)
        .with_context(|| format!("invalid {}", knowledge_path.display()))?;
    let definition_path = directory.join("rule.toml");
    let definition = definition(
        &config::read_bounded(
            &config::source_path(root, &definition_path)?,
            MAX_METADATA_BYTES,
        )?,
        &definition_path,
    )?;
    let portable = portable_path(directory)?;
    let declared = files::declared(rule)?;
    let tracked = tracked.list(root, &portable, declared)?;
    let (files, shared_files) = files::covered(root, &portable, rule, declared, &tracked)?;
    let document = rule_document(
        root,
        directory,
        rule,
        &identity,
        version,
        Covered {
            definition,
            files,
            shared_files,
            knowledge: Value::Object(knowledge),
        },
        |prompt| {
            config::read_bounded(prompt, MAX_INSTRUCTION_BYTES)
                .with_context(|| format!("cannot read review prompt {}", prompt.display()))
        },
    )?;
    digest(document)
        .map(Some)
        .with_context(|| format!("cannot digest rule {:?}", rule.id))
}

/// Project a parsed `rule.toml` or `ruleset.toml` into the digest's data
/// types, which have no floats, dates or times.
pub(crate) fn definition(text: &str, path: &Path) -> Result<Value> {
    let mut table: toml::Table = toml::from_str(text)
        .map_err(|error| anyhow::anyhow!("invalid {}: {}", path.display(), error.message()))?;
    table.remove("kind");
    table.remove("format");
    project(toml::Value::Table(table), "")
        .with_context(|| format!("{} cannot be digested", path.display()))
}

fn project(value: toml::Value, key: &str) -> Result<Value> {
    Ok(match value {
        toml::Value::String(text) => {
            ensure!(
                text.chars().count() <= MAX_DEFINITION_STRING_CHARS,
                "{key} exceeds {MAX_DEFINITION_STRING_CHARS} characters"
            );
            Value::String(text)
        }
        toml::Value::Integer(number) => Value::from(number),
        toml::Value::Boolean(flag) => Value::Bool(flag),
        toml::Value::Float(_) => bail!("{key} is a float, which the rule digest does not accept"),
        toml::Value::Datetime(_) => {
            bail!("{key} is a date or time, which the rule digest does not accept")
        }
        toml::Value::Array(items) => {
            ensure!(
                items.len() <= MAX_DEFINITION_ITEMS,
                "{key} exceeds {MAX_DEFINITION_ITEMS} entries"
            );
            Value::Array(
                items
                    .into_iter()
                    .enumerate()
                    .map(|(index, item)| project(item, &format!("{key}[{index}]")))
                    .collect::<Result<_>>()?,
            )
        }
        toml::Value::Table(table) => {
            ensure!(
                table.len() <= MAX_DEFINITION_PROPERTIES,
                "{key} exceeds {MAX_DEFINITION_PROPERTIES} properties"
            );
            let mut members = Map::new();
            for (name, item) in table {
                ensure!(
                    name.chars().count() <= MAX_DEFINITION_KEY_CHARS,
                    "a key in {key} exceeds {MAX_DEFINITION_KEY_CHARS} characters"
                );
                let path = if key.is_empty() {
                    name.clone()
                } else {
                    format!("{key}.{name}")
                };
                members.insert(name, project(item, &path)?);
            }
            Value::Object(members)
        }
    })
}

pub(crate) fn rule_document(
    root: &Path,
    directory: &Path,
    rule: &RuleDefinition,
    source: &str,
    version: &str,
    covered: Covered,
    read_prompt: impl FnOnce(&Path) -> Result<String>,
) -> Result<serde_json::Value> {
    let path = portable_path(directory)?;
    let kind = match (&rule.check, &rule.review) {
        (Some(_), None) => {
            ensure!(rule.blocking.is_none(), "a check must not declare blocking");
            Kind::Check
        }
        (None, Some(review)) => {
            let prompt = discovery::review_prompt_path(root, directory, &review.prompt)?;
            Kind::Review {
                blocking: rule.blocking.unwrap_or(true),
                prompt: read_prompt(&prompt)?,
            }
        }
        _ => bail!("expected exactly one rule implementation"),
    };

    Ok(serde_json::to_value(DigestInput {
        source,
        path: &path,
        id: &rule.id,
        version,
        kind,
        name: rule.name.as_deref(),
        description: &rule.description,
        knowledge: covered.knowledge,
        definition: covered.definition,
        files: covered.files,
        shared_files: covered.shared_files,
    })?)
}

pub(crate) fn digest(document: serde_json::Value) -> Result<String> {
    canonical::digest(document)
}

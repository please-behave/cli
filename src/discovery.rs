//! Local discovery and explicit external Rule references share one Rule loader.
use crate::{
    config::source_path,
    config::{self, Check, Config, Review, RuleDefinition, RuleSet},
    limits::{
        MAX_INSTRUCTION_BYTES, MAX_METADATA_BYTES, MAX_RULE_NAME_CHARS, MAX_RULE_VERSION_CHARS,
        MAX_RULES,
    },
    repository_identity,
    rule_digest::{self, RuleMetadata, Tracked},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    Legacy,
    Catalog,
}

impl Layout {
    fn rules(self) -> PathBuf {
        config::path(match self {
            Self::Legacy => "",
            Self::Catalog => "rules",
        })
    }

    fn sets(self) -> PathBuf {
        config::path(match self {
            Self::Legacy => "rule-sets",
            Self::Catalog => "rulesets",
        })
    }

    pub(crate) fn validate(self, root: &Path) -> Result<()> {
        let incompatible: &[&str] = match self {
            Self::Legacy => &["rules", "rulesets"],
            Self::Catalog => &["checks", "reviews", "rule-sets", "adapter.toml"],
        };
        for path in incompatible.iter().map(config::path) {
            match root.join(&path).symlink_metadata() {
                Ok(_) => self.mixed(&path)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn mixed(self, path: &Path) -> Result<()> {
        let format = if self == Self::Catalog { 2 } else { 1 };
        bail!(
            "mixed configuration layouts: {} is incompatible with .please/config.toml format {format}",
            path.display()
        )
    }

    pub(crate) fn local_rule(self, directory: &Path) -> bool {
        directory.parent().is_some_and(|parent| {
            parent == self.rules().join("checks") || parent == self.rules().join("reviews")
        })
    }
}

pub(crate) trait Document: serde::de::DeserializeOwned {
    const KIND: &'static str;
}

impl Document for Config {
    const KIND: &'static str = "please-behave/project";
}
impl Document for config::AdapterProfile {
    const KIND: &'static str = "please-behave/adapter";
}
impl Document for RuleDefinition {
    const KIND: &'static str = "please-behave/rule";
}
impl Document for RuleSet {
    const KIND: &'static str = "please-behave/rule-set";
}

pub(crate) fn format_two<T: Document + serde::Serialize>(value: &T) -> Result<String> {
    Ok(format!(
        "kind = {:?}\nformat = 2\n{}",
        T::KIND,
        toml::to_string(value)?
    ))
}

fn read_document(root: &Path, path: &Path) -> Result<String> {
    let full =
        source_path(root, path).with_context(|| format!("missing or unsafe {}", path.display()))?;
    config::read_bounded(&full, MAX_METADATA_BYTES)
}

pub(crate) fn project_document(root: &Path) -> Result<(Config, Layout)> {
    let path = config::path("config.toml");
    let (config, layout): (Config, Layout) =
        parse_configuration(&read_document(root, &path)?, &path, None)?;
    ensure!(
        layout == Layout::Catalog || config.default_adapter.is_none(),
        "{}: default_adapter requires format 2",
        path.display()
    );
    Ok((config, layout))
}

/// Enumerate declared local inputs without resolving imports or executing tools.
pub(crate) fn snapshot_inputs(root: &Path) -> Result<BTreeSet<PathBuf>> {
    fn argument(root: &Path, value: &Path, paths: &mut BTreeSet<PathBuf>) {
        let full = root.join(value);
        if let Ok(relative) = full.strip_prefix(root) {
            if config::relative(relative).is_ok() && full.is_file() {
                paths.insert(relative.to_path_buf());
            }
        }
    }
    fn parameters(
        root: &Path,
        values: impl Iterator<Item = toml::Value>,
        paths: &mut BTreeSet<PathBuf>,
    ) {
        for value in values {
            if let Some(value) = value.as_str() {
                argument(root, Path::new(value), paths);
            }
        }
    }
    fn adapter(
        root: &Path,
        path: &Path,
        adapter: &config::AdapterProfile,
        paths: &mut BTreeSet<PathBuf>,
    ) {
        paths.insert(path.to_owned());
        for value in std::iter::once(&adapter.command).chain(&adapter.args) {
            argument(root, Path::new(value), paths);
        }
    }

    let directory = config::path("");
    let central = directory.join("config.toml");
    let mut paths = BTreeSet::new();
    if !root.join(&central).try_exists()? {
        return Ok(paths);
    }
    let (config, layout) = project_document(root)?;
    layout.validate(root)?;
    paths.insert(central);
    for import in config.imports {
        parameters(
            root,
            import
                .rule_parameters
                .into_values()
                .flat_map(std::collections::BTreeMap::into_values),
            &mut paths,
        );
    }
    for path in local_set_paths(root, layout)? {
        if layout == Layout::Catalog {
            let knowledge = path.with_file_name("ruleset.yaml");
            if root.join(&knowledge).try_exists()? {
                paths.insert(knowledge);
            }
        }
        paths.insert(path);
    }
    if layout == Layout::Legacy {
        let legacy = directory.join("adapter.toml");
        if root.join(&legacy).try_exists()? {
            adapter(root, &legacy, &document(root, &legacy, layout)?, &mut paths);
        }
    }
    for (path, _, profile) in local_adapters(root, layout)? {
        adapter(root, &path, &profile, &mut paths);
    }
    for (_, dir) in local_rule_directories(root, layout)? {
        let path = dir.join("rule.toml");
        let rule: RuleDefinition = document(root, &path, layout)?;
        paths.insert(path);
        parameters(
            root,
            rule.parameters.into_values().filter_map(|p| p.value),
            &mut paths,
        );
        if let Some(check) = rule.check {
            for path in check.command.input_paths(root, &root.join(&dir))? {
                argument(root, &path, &mut paths);
            }
        }
        if let Some(review) = rule.review {
            let prompt = resource(root, &dir, &review.prompt)?;
            paths.insert(prompt.strip_prefix(root)?.to_path_buf());
            for path in review.context.iter().map(|c| &c.path) {
                argument(root, Path::new(path), &mut paths);
            }
        }
    }
    Ok(paths)
}

pub(crate) struct Loaded {
    pub config: Config,
    pub adapters: Vec<(PathBuf, String, config::AdapterProfile)>,
    pub checks: Vec<(PathBuf, Check)>,
    pub reviews: Vec<(PathBuf, Review)>,
    pub rule_sets: Vec<(PathBuf, RuleSet)>,
    pub rule_source: Option<String>,
    pub rule_metadata: BTreeMap<String, RuleMetadata>,
    pub diagnostics: Vec<String>,
}
fn local_set_paths(root: &Path, layout: Layout) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for path in entries(root, &layout.sets())? {
        let full = source_path(root, &path)?;
        if layout == Layout::Catalog {
            ensure!(
                full.is_dir(),
                "{}: expected a Rule Set directory",
                path.display()
            );
            paths.push(path.join("ruleset.toml"));
        } else if path.file_name().is_some_and(|name| name == "ruleset.yaml") && full.is_file() {
            paths.push(path);
        } else {
            ensure!(
                full.is_file() && path.extension().is_some_and(|e| e == "toml"),
                "{}: expected a rule-set TOML file",
                path.display()
            );
            paths.push(path);
        }
    }
    Ok(paths)
}

fn local_rule_directories(root: &Path, layout: Layout) -> Result<Vec<(&'static str, PathBuf)>> {
    if layout == Layout::Catalog {
        let collection = layout.rules();
        match root.join(&collection).symlink_metadata() {
            Ok(_) => ensure!(
                source_path(root, &collection)?.is_dir(),
                "{} must be a directory",
                collection.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(error) => return Err(error.into()),
        }
    }
    let mut directories = Vec::new();
    for kind in ["checks", "reviews"] {
        directories.extend(
            entries(root, &layout.rules().join(kind))?
                .into_iter()
                .map(|dir| (kind, dir)),
        );
    }
    Ok(directories)
}

pub(crate) fn load(root: &Path) -> Result<Loaded> {
    let (config, layout) = project_document(root)?;
    layout.validate(root)?;
    let sets = local_set_paths(root, layout)?
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .map(|path| Ok((path.clone(), rule_set(root, &path, layout)?)))
        .collect::<Result<Vec<_>>>()?;
    let directories = local_rule_directories(root, layout)?;
    let source = (!directories.is_empty() || !sets.is_empty())
        .then(|| repository_identity::for_local_rule(root, config.publish.as_ref()))
        .flatten();
    let index = source.is_some().then(|| rule_digest::files::index(root));
    let mut loaded = load_rules(
        root,
        config,
        directories,
        source.as_deref().zip(index.as_ref().map(Tracked::Index)),
        layout,
    )?;
    for (path, mut set) in sets {
        if layout == Layout::Catalog {
            resolve_member_paths(root, &mut set, &loaded)
                .with_context(|| format!("invalid Rule Set {}", path.display()))?;
        }
        loaded.rule_sets.push((path, set));
    }
    loaded.adapters = local_adapters(root, layout)?;
    Ok(loaded)
}
pub(crate) fn load_external(
    root: &Path,
    selected: &Path,
    consumer: Config,
    git: &str,
) -> Result<Loaded> {
    let central = selected.join("ruleset.toml");
    let mut set = rule_set(root, &central, Layout::Legacy)?;
    let mut directories = BTreeMap::new();
    for reference in &set.rules {
        let reference = reference.id();
        let directory = source_path(root, Path::new(reference))
            .with_context(|| format!("missing or unsafe rule reference {reference:?}"))?;
        ensure!(
            directory.is_dir(),
            "rule reference must name a directory: {reference:?}"
        );
        let kind = directory
            .parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str());
        let kind = match kind {
            Some("checks") => "checks",
            Some("reviews") => "reviews",
            _ => bail!(
                "rule reference must name a directory directly under checks/ or reviews/: {reference:?}"
            ),
        };
        directories.insert(directory.strip_prefix(root)?.to_path_buf(), kind);
        ensure!(directories.len() <= MAX_RULES, "at most {MAX_RULES} rules");
    }
    let mut loaded = load_rules(
        root,
        consumer,
        directories
            .into_iter()
            .map(|(path, kind)| (kind, path))
            .collect(),
        repository_identity::normalize(git)
            .as_deref()
            .map(|source| (source, Tracked::Snapshot)),
        Layout::Legacy,
    )?;
    resolve_member_paths(root, &mut set, &loaded)
        .with_context(|| format!("invalid Rule Set {}", central.display()))?;
    loaded.adapters = adapters(root, &selected.join("adapters"), Layout::Legacy, false)?;
    loaded.rule_sets.push((central, set));
    Ok(loaded)
}

fn resolve_member_paths(root: &Path, set: &mut RuleSet, loaded: &Loaded) -> Result<()> {
    // The shared assignment resolver works with source-local IDs.
    let ids: BTreeMap<_, _> = loaded
        .checks
        .iter()
        .map(|(path, rule)| (path, &rule.id))
        .chain(loaded.reviews.iter().map(|(path, rule)| (path, &rule.id)))
        .filter_map(|(path, id)| Some((path.parent()?, id)))
        .collect();
    for reference in &mut set.rules {
        let name = reference.id();
        let directory = source_path(root, Path::new(name))
            .with_context(|| format!("missing or unsafe rule reference {name:?}"))?;
        let id = ids
            .get(directory.strip_prefix(root)?)
            .with_context(|| format!("unknown rule directory {name:?}"))?;
        reference.id_mut().clone_from(id);
    }
    Ok(())
}

type AdapterDocuments = Vec<(PathBuf, String, config::AdapterProfile)>;

fn local_adapters(root: &Path, layout: Layout) -> Result<AdapterDocuments> {
    adapters(root, &config::path("adapters"), layout, true)
}

fn adapters(
    root: &Path,
    directory: &Path,
    layout: Layout,
    local: bool,
) -> Result<AdapterDocuments> {
    let mut adapters = Vec::new();
    for path in entries(root, directory)? {
        let is_dir = source_path(root, &path)?.is_dir();
        let (document_path, id) = if layout == Layout::Catalog {
            if path.extension().is_some_and(|ext| ext == "toml") && !is_dir {
                layout.mixed(&path)?;
            }
            ensure!(
                is_dir,
                "{}: expected an adapter profile directory",
                path.display()
            );
            (path.join("adapter.toml"), path.file_name())
        } else {
            if is_dir {
                if local {
                    let package = path.join("adapter.toml");
                    match root.join(&package).symlink_metadata() {
                        Ok(_) => layout.mixed(&package)?,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                // Legacy adapter directories can hold supporting data.
                continue;
            }
            ensure!(
                path.extension().is_some_and(|e| e == "toml"),
                "{}: expected an adapter profile TOML file",
                path.display()
            );
            (path.clone(), path.file_stem())
        };
        let id = id
            .and_then(|s| s.to_str())
            .context("adapter profile ID must be UTF-8")?
            .to_owned();
        let adapter = document(root, &document_path, layout).with_context(|| {
            format!(
                "invalid adapter profile {id:?} ({})",
                document_path.display()
            )
        })?;
        adapters.push((document_path, id, adapter));
    }
    Ok(adapters)
}

pub(crate) fn document<T: Document>(root: &Path, path: &Path, layout: Layout) -> Result<T> {
    parse_document(&read_document(root, path)?, path, layout)
}

pub(crate) fn parse_document<T: Document>(text: &str, path: &Path, layout: Layout) -> Result<T> {
    parse_configuration(text, path, Some(layout)).map(|(value, _)| value)
}

fn parse_configuration<T: Document>(
    text: &str,
    path: &Path,
    layout: Option<Layout>,
) -> Result<(T, Layout)> {
    let mut document = toml::de::DeTable::parse(text)
        .map_err(|error| anyhow::anyhow!("invalid {}: {}", path.display(), error.message()))?;
    let table = document.get_mut();
    let kind = table.remove("kind");
    let format = table.remove("format");
    let version = format
        .as_ref()
        .and_then(|value| value.get_ref().as_integer())
        .and_then(|integer| i64::from_str_radix(integer.as_str(), integer.radix()).ok());
    let layout = layout.unwrap_or(if version == Some(2) {
        Layout::Catalog
    } else {
        Layout::Legacy
    });
    let required = layout == Layout::Catalog;
    if required || kind.is_some() {
        ensure!(
            kind.as_ref().and_then(|value| value.get_ref().as_str()) == Some(T::KIND),
            "{}: expected kind {:?}",
            path.display(),
            T::KIND
        );
    }
    ensure!(
        !required || format.is_some(),
        "{}: missing format; expected 2",
        path.display()
    );
    if format.is_some() {
        ensure!(
            matches!(version, Some(1 | 2)),
            "{}: unsupported format; expected integer 1 or 2",
            path.display()
        );
    }
    ensure!(
        !required || version == Some(2),
        "{}: local configuration requires format 2",
        path.display()
    );

    // The parsed TOML deserializer preserves dates for field validators.
    let config = T::deserialize(toml::de::Deserializer::from(document)).map_err(|error| {
        for field in config::RemovedPublishField::NAMES {
            let removed = config::RemovedPublishField(field);
            if error.message() == removed.to_string() {
                return anyhow::Error::new(removed).context(format!("invalid {}", path.display()));
            }
        }
        anyhow::anyhow!("invalid {}: {}", path.display(), error.message())
    })?;
    Ok((config, layout))
}

fn rule_set(root: &Path, path: &Path, layout: Layout) -> Result<RuleSet> {
    let set: RuleSet = document(root, path, layout)?;
    validate_rule_set_name(&set, path)?;
    rule_set_version(&set, path)?;
    Ok(set)
}

pub(crate) fn validate_rule_set_name(set: &RuleSet, path: &Path) -> Result<()> {
    if let Some(name) = &set.name {
        validate_display_name(name, path)?;
    }
    Ok(())
}

fn validate_display_name(name: &str, path: &Path) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.chars().count() <= MAX_RULE_NAME_CHARS
            && name.trim() == name
            && !name.chars().any(char::is_control),
        "{}: name must contain 1..={MAX_RULE_NAME_CHARS} characters without control characters or surrounding whitespace",
        path.display()
    );
    Ok(())
}

fn resource(root: &Path, directory: &Path, filename: &str) -> Result<PathBuf> {
    ensure!(
        !filename.is_empty()
            && filename != "."
            && filename != ".."
            && !filename.contains(['/', '\\', ':', '\0'])
            && !Path::new(filename).is_absolute(),
        "resource must be a filename directly inside its rule directory: {filename:?}"
    );
    resolve_resource(root, &directory.join(filename))
}

fn resolve_resource(root: &Path, relative: &Path) -> Result<PathBuf> {
    let path = match source_path(root, relative) {
        Ok(path) => path,
        // Missing implementations become per-rule execution errors, including
        // when an interpreter would otherwise turn a missing script into FAIL.
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(root.join(relative));
        }
        Err(error) => return Err(error),
    };
    ensure!(
        path.is_file(),
        "resource must be a regular file: {}",
        path.display()
    );
    Ok(path)
}

fn entries(root: &Path, directory: &Path) -> Result<Vec<PathBuf>> {
    match root.join(directory).symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    let full = source_path(root, directory)?;
    ensure!(full.is_dir(), "{} must be a directory", directory.display());
    let mut entries = fs::read_dir(full)?
        .map(|e| Ok(directory.join(e?.file_name())))
        .collect::<Result<Vec<_>>>()?;
    entries.sort();
    ensure!(
        entries.len() <= MAX_RULES,
        "at most {MAX_RULES} entries in {}",
        directory.display()
    );
    Ok(entries)
}

fn load_rules(
    root: &Path,
    config: Config,
    directories: Vec<(&str, PathBuf)>,
    source: Option<(&str, Tracked<'_>)>,
    layout: Layout,
) -> Result<Loaded> {
    let mut loaded = Loaded {
        config,
        adapters: vec![],
        rule_sets: vec![],
        rule_source: source.map(|(source, _)| source.to_owned()),
        checks: vec![],
        reviews: vec![],
        rule_metadata: BTreeMap::new(),
        diagnostics: vec![],
    };
    for (kind, dir) in directories {
        let full = source_path(root, &dir)?;
        ensure!(
            full.is_dir(),
            "{}: a rule must be a directory",
            dir.display()
        );
        let path = dir.join("rule.toml");
        let rule: RuleDefinition = document(root, &path, layout)?;
        let version = rule_version(&rule, &path)?.map(str::to_owned);
        let (metadata, diagnostic) =
            RuleMetadata::from_definition(source, root, &dir, &rule, version.as_deref());
        if let Some(metadata) = metadata {
            loaded.rule_metadata.insert(rule.id.clone(), metadata);
        }
        loaded.diagnostics.extend(diagnostic);
        let name = rule.name.unwrap_or_else(|| rule.id.clone());
        validate_display_name(&name, &path)?;
        match (kind, rule.check, rule.review) {
            ("checks", Some(check), None) => {
                ensure!(
                    rule.blocking.is_none(),
                    "{}: checks are always blocking and must not declare blocking",
                    path.display()
                );
                ensure!(
                    check
                        .command
                        .first()
                        .is_some_and(|program| !program.trim().is_empty())
                        && check
                            .command
                            .iter()
                            .all(|argument| !argument.contains('\0')),
                    "{}: command requires a nonblank executable and arguments without NUL",
                    path.display()
                );
                for name in check.command.parameter_names() {
                    ensure!(
                        rule.parameters.contains_key(name),
                        "{}: command refers to undeclared parameter {name:?}; supported are @context, @param/<name>, @rule/, @repo/ and @source/; use @@ for a literal @",
                        path.display()
                    );
                }
                loaded.checks.push((
                    path.clone(),
                    Check {
                        depends_on: rule
                            .depends_on
                            .unwrap_or_default()
                            .into_iter()
                            .collect::<std::collections::BTreeSet<_>>()
                            .into_iter()
                            .collect(),
                        resource: check.resource,
                        id: rule.id.clone(),
                        version,
                        name,
                        description: rule.description,
                        enabled: rule.enabled,
                        command: check.command,
                        source_root: root.to_path_buf(),
                        rule_directory: full,
                        timeout_seconds: check.timeout_seconds,
                        trigger: check.trigger,
                        run_at: rule.run_at.clone(),
                        parameters: crate::parameters::Binding::local(rule.parameters),
                    },
                ));
            }
            ("reviews", None, Some(review)) => {
                ensure!(
                    rule.depends_on.is_none(),
                    "{}: depends_on is supported only for deterministic checks; reviews cannot declare dependencies",
                    path.display()
                );
                let prompt = review_prompt_path(root, &dir, &review.prompt)?;
                let (text, execution_error) =
                    match config::read_bounded(&prompt, MAX_INSTRUCTION_BYTES) {
                        Ok(text) => (text, None),
                        Err(error)
                            if error
                                .downcast_ref::<std::io::Error>()
                                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                        {
                            (
                                String::new(),
                                Some(format!("Missing review prompt {}", prompt.display())),
                            )
                        }
                        Err(error) => return Err(error),
                    };
                loaded.reviews.push((
                    path.clone(),
                    Review {
                        inclusion: config::ReviewInclusion {
                            include_content: review.include_content,
                            include_change_set: review.include_change_set,
                        },
                        trigger: review.trigger,
                        adapter: review.adapter,
                        adapter_parameters: review.parameters,
                        id: rule.id.clone(),
                        version,
                        name,
                        description: rule.description,
                        enabled: rule.enabled,
                        blocking: rule.blocking.unwrap_or(true),
                        context: review.context,
                        run_at: rule.run_at.clone(),
                        text,
                        execution_error,
                        parameters: crate::parameters::Binding::local(rule.parameters),
                    },
                ));
            }
            _ => anyhow::bail!(
                "{}: expected exactly one [{}] implementation",
                path.display(),
                if kind == "checks" { "check" } else { "review" }
            ),
        }
        ensure!(
            loaded.checks.len() + loaded.reviews.len() <= MAX_RULES,
            "at most {MAX_RULES} rules"
        );
    }
    Ok(loaded)
}

pub(crate) fn review_prompt_path(root: &Path, dir: &Path, filename: &str) -> Result<PathBuf> {
    let prompt = resource(root, dir, filename)?;
    ensure!(
        Path::new(filename).extension().is_some_and(|e| e == "md"),
        "review prompt must be Markdown (.md)"
    );
    Ok(prompt)
}

pub(crate) fn rule_version<'a>(rule: &'a RuleDefinition, path: &Path) -> Result<Option<&'a str>> {
    declared_version(rule.version.as_ref(), path, "rule", &rule.id)
}

pub(crate) fn rule_set_version<'a>(set: &'a RuleSet, path: &Path) -> Result<Option<&'a str>> {
    declared_version(set.version.as_ref(), path, "Rule Set", &set.id)
}

fn declared_version<'a>(
    value: Option<&'a toml::Value>,
    path: &Path,
    kind: &str,
    id: &str,
) -> Result<Option<&'a str>> {
    value
        .map(|value| {
            value
                .as_str()
                .filter(|version| valid_rule_version(version))
                .with_context(|| {
                    format!(
                        "{}: {kind} {id:?}: version must be a string in A.B or A.B.C form with no leading zeros and at most {MAX_RULE_VERSION_CHARS} characters",
                        path.display()
                    )
                })
        })
        .transpose()
}

pub(crate) fn valid_rule_version(version: &str) -> bool {
    let mut parts = version.split('.');
    version.len() <= MAX_RULE_VERSION_CHARS
        && (2..=3).contains(&parts.clone().count())
        && parts.all(|part| {
            !part.is_empty()
                && (part == "0" || !part.starts_with('0'))
                && part.bytes().all(|digit| digit.is_ascii_digit())
        })
}

pub(crate) fn compare_rule_versions(left: &str, right: &str) -> std::cmp::Ordering {
    fn numeric_parts(version: &str) -> [(usize, &str); 3] {
        let mut parts = version.splitn(3, '.');
        [
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or("0"),
        ]
        .map(|part| (part.len(), part))
    }

    // Length and digit order compare components larger than a machine integer.
    numeric_parts(left).cmp(&numeric_parts(right))
}

//! Prepare and submit rule, Rule Set, deployment target and policy registrations in order.
mod knowledge;
mod policies;
mod sets;
mod targets;

use crate::{
    config::{self, RuleDefinition},
    discovery, gateway,
    git_snapshot::{self, git},
    limits::{MAX_INSTRUCTION_BYTES, MAX_METADATA_BYTES},
    process, rule_digest,
};
use anyhow::{Context, Result, bail, ensure};
pub use knowledge::InvalidKnowledge;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    time::Duration,
};
use ureq::http::{HeaderValue, Uri, uri::Authority};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BATCH_RULES: usize = 100;
const MAX_BATCH_BYTES: usize = 2 * 1024 * 1024;
const MAX_RECEIPT_BYTES: u64 = 16 * 1024;
const INVALID_RECEIPT: &str = "registration gateway returned an invalid receipt";

#[derive(Serialize)]
struct Batch<'a> {
    commit: &'a str,
    rules: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    outcomes: Vec<Outcome>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Outcome {
    outcome: State,
    digest: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Created,
    Unchanged,
    Conflict,
}

pub fn send(root: &Path, gateway_url: &str, show: impl FnMut(&str)) -> Result<()> {
    send_with_authorization(root, Some(gateway_url), show, gateway::oidc_authorization)
}

pub fn dry_run(root: &Path, show: impl FnMut(&str)) -> Result<()> {
    send_with_authorization(root, None, show, gateway::oidc_authorization)
}

pub(crate) fn send_with_authorization(
    root: &Path,
    gateway_url: Option<&str>,
    mut show: impl FnMut(&str),
    authorize: impl FnOnce(&Uri) -> Result<HeaderValue>,
) -> Result<()> {
    let delivery = gateway_url
        .map(|url| gateway::endpoint(url, "/v1/rule-registrations").map(|endpoint| (url, endpoint)))
        .transpose()?;
    git_snapshot::require_root(root)?;
    let config = match fs::symlink_metadata(root.join(config::path("config.toml"))) {
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        _ => Some(gateway::project_config(root)?),
    };
    let configured_source = config
        .as_ref()
        .map(|config| {
            discovery::validate_local_layout(root)?;
            config.validate_targets().context(".please/config.toml")?;
            let source = gateway::repository(root, &gateway::settings_from(config)?)?;
            validate_source(&source)?;
            Ok::<_, anyhow::Error>(source)
        })
        .transpose()?;
    let head = head(root)?;
    let tree = git_text(root, &["ls-tree", "-rz", "--full-tree", &head])
        .context("cannot enumerate files in the registration commit")?;
    let tree = committed_files(&tree)?;
    let policy_paths = policies::definition_paths(tree.keys().copied())?;
    ensure!(
        config.is_some() || !tree.contains_key(".please/config.toml"),
        "cannot read .please/config.toml; check the project configuration"
    );
    if config.is_none() && policy_paths.is_empty() {
        show("No policies to register.");
        return Ok(());
    }
    let source = match configured_source {
        Some(source) => source,
        None => crate::repository_identity::read_origin(root)
            .context("cannot determine policy source; set a network Git remote named origin")?
            .to_lowercase(),
    };
    let (directories, set_paths) = if config.is_some() {
        configured_paths(root, &tree)?
    } else {
        let directories = rule_directories(tree.keys().copied())?;
        let set_paths = sets::definition_paths(tree.keys().copied())?;
        policies::require_locations(&policy_paths, &directories, &set_paths)?;
        policies::require_committed_shared_paths(root, &tree, &directories, &policy_paths)?;
        (BTreeSet::new(), BTreeSet::new())
    };
    policies::require_locations(&policy_paths, &directories, &set_paths)?;
    let targets = config.as_ref().map_or(&[][..], |config| &config.targets);
    if directories.is_empty()
        && set_paths.is_empty()
        && targets.is_empty()
        && policy_paths.is_empty()
    {
        show("No rule directories to register.");
        return Ok(());
    }
    let tracked = tracked_entries(&tree);
    ensure!(
        directories.len() <= MAX_BATCH_RULES,
        "registration exceeds the gateway limit of {MAX_BATCH_RULES} rules per batch"
    );
    let mut batch = Batch {
        commit: &head,
        rules: Vec::with_capacity(directories.len()),
    };
    let mut members = BTreeMap::new();
    let mut shared = BTreeSet::new();
    for directory in &directories {
        let (rule, verification) = prepare_rule(
            root,
            directory,
            &source,
            &tree,
            &tracked,
            &mut shared,
            &policy_paths,
        )
        .with_context(|| format!("cannot register rule directory {}", directory.display()))?;
        batch.rules.push(rule);
        members.insert(directory.clone(), verification);
    }
    let sets = sets::prepare(root, &source, &tree, &set_paths, &members)?;
    let policies = policies::prepare(root, &source, &head, &tree, &policy_paths)?;
    let rules_body = batch_body(&batch)?;
    let sets_body = batch_body(&sets::Batch {
        commit: &head,
        sets: &sets,
    })
    .context("cannot prepare Rule Set registration batch")?;
    let targets_body =
        targets::prepare(targets).context("cannot prepare deployment target registration batch")?;
    let policy_body = batch_body(&policies).context("cannot prepare policy registration batch")?;
    let individual_inputs = set_paths
        .iter()
        .cloned()
        .chain(
            set_paths
                .iter()
                .map(|path| path.with_file_name("ruleset.yaml")),
        )
        .chain(policy_paths)
        .collect();
    require_clean_inputs(root, &directories, &shared, &individual_inputs, &head)?;
    let Some((gateway_url, endpoint)) = delivery else {
        show(&validated_message(&head));
        return Ok(());
    };
    let settings = config
        .as_ref()
        .and_then(|config| config.publish.clone())
        .unwrap_or_default();
    let outage = gateway::Outage::default();
    let sender = gateway::Sender::new(
        authorize(&endpoint)?,
        &settings,
        gateway::Repeat::WhenUnanswered,
        &outage,
    );
    let mut rules_failed = false;
    if !members.is_empty() {
        let (receipt, exchange) = post(&sender, &endpoint, &rules_body, MAX_RECEIPT_BYTES)?;
        rules_failed = report_rules(&members, receipt, &exchange, &mut show)?;
    }
    let mut sets_failed = false;
    if !sets.is_empty() {
        let endpoint = gateway::endpoint(gateway_url, "/v1/rule-set-registrations")?;
        sets_failed = sets::send(&sender, &endpoint, &sets_body, &sets, &mut show)
            .context("cannot register Rule Sets")?;
    }
    if let Some(body) = targets_body {
        let endpoint = gateway::endpoint(gateway_url, "/v1/target-registrations")?;
        targets::send(&sender, &endpoint, &body, targets, &mut show)
            .context("cannot register deployment targets")?;
    }
    if !policies.is_empty() {
        let endpoint = gateway::endpoint(gateway_url, "/v1/policy-registrations")?;
        ensure!(
            !policies
                .send(&sender, &endpoint, &policy_body, &mut show)
                .context("cannot register policies")?,
            "one or more policy registrations failed"
        );
    }
    match (rules_failed, sets_failed) {
        (true, true) => bail!("one or more rule and Rule Set registrations failed"),
        (true, false) => bail!("one or more rule registrations failed"),
        (false, true) => bail!("one or more Rule Set registrations failed"),
        (false, false) => Ok(()),
    }
}

fn configured_paths(
    root: &Path,
    tree: &BTreeMap<&str, (&str, &str)>,
) -> Result<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)> {
    let files = git_text(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )
    .context("cannot enumerate local rule files")?;
    let files = tree.keys().copied().chain(files.split_terminator('\0'));
    for path in files.clone() {
        discovery::reject_old_layout_path(Path::new(path))?;
    }
    let directories = rule_directories(files.clone())?;
    let set_paths = sets::definition_paths(files)?;
    Ok((directories, set_paths))
}

fn batch_body(batch: &impl Serialize) -> Result<Vec<u8>> {
    let body = serde_json::to_vec(batch)?;
    ensure!(
        body.len() <= MAX_BATCH_BYTES,
        "registration exceeds the gateway request size limit"
    );
    Ok(body)
}

fn report_rules(
    members: &BTreeMap<PathBuf, sets::Member>,
    receipt: Receipt,
    exchange: &gateway::Exchange,
    show: &mut impl FnMut(&str),
) -> Result<bool> {
    report_outcomes(
        members
            .values()
            .map(|rule| (rule.label(), rule.digest.as_str())),
        receipt,
        exchange,
        show,
    )
}

fn report_outcomes<'a>(
    entries: impl ExactSizeIterator<Item = (String, &'a str)>,
    receipt: Receipt,
    exchange: &gateway::Exchange,
    show: &mut impl FnMut(&str),
) -> Result<bool> {
    if receipt.outcomes.len() != entries.len() {
        return Err(exchange.invalid_receipt(INVALID_RECEIPT));
    }
    let mut failed = false;
    for ((label, digest), outcome) in entries.zip(receipt.outcomes) {
        let status = match outcome.outcome {
            State::Created => "created",
            State::Unchanged => "unchanged",
            State::Conflict => {
                failed = true;
                "conflict (content changed without a new version)"
            }
        };
        if outcome.digest == digest {
            show(&format!("{status} {label}"));
        } else {
            failed = true;
            show(&format!(
                "{status} {label} (returned digest does not match)"
            ));
        }
    }
    Ok(failed)
}

fn validate_source(source: &str) -> Result<()> {
    ensure!(
        source.chars().count() <= 256
            && !source.chars().any(char::is_control)
            && Path::new(source).extension().is_none_or(|e| e != "git")
            && !source.ends_with('/')
            && source.split_once('/').is_some_and(|(host, path)| {
                !host.contains('@')
                    && !path.is_empty()
                    && !path.starts_with(['/', '\\'])
                    && host
                        .parse::<Authority>()
                        .is_ok_and(|authority| authority.host() == host)
            }),
        "registration requires a normalized Git host and path in origin or publish.repository"
    );
    Ok(())
}

fn validated_message(head: &str) -> String {
    format!("Registration documents of commit {} validated.", &head[..7])
}

fn head(root: &Path) -> Result<String> {
    let value = git_text(root, &["rev-parse", "--verify", "HEAD^{commit}"])
        .context("registration requires a current Git commit")?;
    let commit = value.trim_end();
    ensure!(
        matches!(commit.len(), 40 | 64) && commit.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "registration requires a current Git commit"
    );
    Ok(commit.into())
}

fn git_text(root: &Path, args: &[&str]) -> Result<String> {
    let output = git_snapshot::path_output(
        git(root).env("GIT_NO_REPLACE_OBJECTS", "1").args(args),
        GIT_TIMEOUT,
    )?;
    ensure!(
        output.status.success() && !output.timed_out && !output.stdout.truncated,
        "Git could not inspect the registration inputs"
    );
    Ok(output.stdout.text)
}

fn committed_files(tree: &str) -> Result<BTreeMap<&str, (&str, &str)>> {
    tree.split_terminator('\0')
        .map(|entry| {
            let (metadata, path) = entry.split_once('\t').context("invalid Git tree entry")?;
            let (mode, object) = metadata.split_once(' ').context("invalid Git tree entry")?;
            let (_, oid) = object.split_once(' ').context("invalid Git tree entry")?;
            Ok((path, (mode, oid)))
        })
        .collect()
}

fn tracked_entries(
    tree: &BTreeMap<&str, (&str, &str)>,
) -> BTreeMap<String, rule_digest::files::Entry> {
    tree.iter()
        .map(|(path, (mode, _))| {
            (
                (*path).to_owned(),
                rule_digest::files::Entry::from_mode(mode),
            )
        })
        .collect()
}

fn rule_directories<'a>(paths: impl Iterator<Item = &'a str>) -> Result<BTreeSet<PathBuf>> {
    paths
        .filter_map(|name| {
            let path = Path::new(name);
            (path.file_name().is_some_and(|name| name == "rule.toml")).then_some((name, path))
        })
        .map(|(name, path)| {
            ensure!(
                !name.contains('\u{fffd}'),
                "unsupported non-UTF-8 rule path"
            );
            config::relative(path)?;
            Ok(path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
                .to_path_buf())
        })
        .collect()
}

fn committed_text(
    root: &Path,
    path: &Path,
    limit: u64,
    tree: &BTreeMap<&str, (&str, &str)>,
) -> Result<String> {
    let path_key = rule_digest::portable_path(path)?;
    let changed = || format!("{} differs from the current commit", path.display());
    ensure!(
        tree.contains_key(path_key.as_str()) || root.join(path).symlink_metadata().is_ok(),
        "{} is missing",
        path.display()
    );
    let (mode, oid) = tree.get(path_key.as_str()).with_context(changed)?;
    ensure!(matches!(*mode, "100644" | "100755"), "{}", changed());
    let full = config::source_path(root, path).with_context(changed)?;
    let text = config::read_bounded(&full, limit)?;
    let hash = process::run_with_input(
        git(root).args(["hash-object", "--stdin"]),
        GIT_TIMEOUT,
        text.as_bytes().to_vec(),
        |_| {},
    )?;
    ensure!(
        hash.status.success() && !hash.timed_out && hash.stdout.text.trim_end() == *oid,
        "{}",
        changed()
    );
    Ok(text)
}

fn prepare_rule(
    root: &Path,
    directory: &Path,
    source: &str,
    tree: &BTreeMap<&str, (&str, &str)>,
    tracked: &BTreeMap<String, rule_digest::files::Entry>,
    shared: &mut BTreeSet<PathBuf>,
    policy_paths: &BTreeSet<PathBuf>,
) -> Result<(Value, sets::Member)> {
    let definition_path = directory.join("rule.toml");
    let definition = committed_text(root, &definition_path, MAX_METADATA_BYTES, tree)?;
    let rule: RuleDefinition = discovery::parse_document(&definition, &definition_path)?;
    let declared = rule_digest::files::declared(&rule)?;
    policies::require_outside_shared(policy_paths, declared)?;
    let definition = rule_digest::definition(&definition, &definition_path)?;
    config::identity(&rule.id, &rule.description, &mut BTreeSet::new())?;
    let version = discovery::rule_version(&rule, &definition_path)?
        .with_context(|| format!("rule {} is missing version", rule.id))?;
    let knowledge_path = directory.join("rule.yaml");
    let knowledge = committed_text(root, &knowledge_path, MAX_METADATA_BYTES, tree)
        .with_context(|| format!("rule {} requires a committed rule.yaml", rule.id))?;
    let knowledge = knowledge::validate(&knowledge, &knowledge_path, &rule.id, &knowledge::RULE)?;
    shared.extend(declared.iter().map(PathBuf::from));
    let (files, shared_files) = rule_digest::files::covered(
        root,
        &rule_digest::portable_path(directory)?,
        &rule,
        declared,
        tracked,
    )?;
    let document = rule_digest::rule_document(
        root,
        directory,
        &rule,
        source,
        version,
        rule_digest::Covered {
            definition,
            files,
            shared_files,
            knowledge,
        },
        |prompt| {
            committed_text(
                root,
                prompt.strip_prefix(root)?,
                MAX_INSTRUCTION_BYTES,
                tree,
            )
        },
    )?;
    let digest = rule_digest::digest(document.clone())?;
    Ok((
        document,
        sets::Member {
            source: source.to_owned(),
            path: rule_digest::portable_path(directory)?,
            id: rule.id.clone(),
            version: version.to_owned(),
            digest,
            enabled: rule.enabled,
            file_change_triggers: rule.check.as_ref().is_some_and(|c| c.trigger.is_some())
                || rule.review.as_ref().is_some_and(|r| r.trigger.is_some()),
        },
    ))
}

fn require_clean_inputs(
    root: &Path,
    directories: &BTreeSet<PathBuf>,
    shared: &BTreeSet<PathBuf>,
    individual_inputs: &BTreeSet<PathBuf>,
    commit: &str,
) -> Result<()> {
    let status = git_text(
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--ignore-submodules=none",
            "--untracked-files=all",
        ],
    )
    .context("cannot check registration files against the current commit")?;
    for change in status.split_terminator('\0') {
        let path = Path::new(change.get(3..).context("invalid Git status entry")?);
        ensure!(
            !directories.contains(Path::new("."))
                && !path
                    .ancestors()
                    .any(|part| directories.contains(part) || shared.contains(part))
                && !individual_inputs.contains(path),
            "{} differs from the current commit",
            path.display()
        );
    }
    ensure!(
        head(root)? == commit,
        "Git HEAD changed during rule registration"
    );
    Ok(())
}

fn post<T: serde::de::DeserializeOwned>(
    sender: &gateway::Sender<'_>,
    endpoint: &Uri,
    body: &[u8],
    receipt_limit: u64,
) -> Result<(T, gateway::Exchange)> {
    let response = sender.post(endpoint, body, "registration")?;
    let exchange = gateway::Exchange::of(&response);
    let rejection = match response.status().as_u16() {
        200 => None,
        401 | 403 => Some("registration gateway rejected the API credentials".to_owned()),
        429 => Some("registration gateway rate limit exceeded".to_owned()),
        400 | 413 => Some("registration gateway rejected the registration document".to_owned()),
        status => Some(format!("registration gateway error (HTTP {status})")),
    };
    if let Some(sentence) = rejection {
        return Err(exchange.failure(&sentence));
    }
    let mut body = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(receipt_limit + 1)
        .read_to_end(&mut body)
        .map_err(|_| gateway::unreachable("could not receive the registration gateway response"))?;
    if body.len() as u64 > receipt_limit {
        return Err(exchange.invalid_receipt(INVALID_RECEIPT));
    }
    let receipt =
        serde_json::from_slice(&body).map_err(|_| exchange.invalid_receipt(INVALID_RECEIPT))?;
    Ok((receipt, exchange))
}

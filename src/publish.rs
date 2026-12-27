//! Projects verification reports onto the gateway ingest contract.
pub use crate::gateway::Outage;
use crate::{
    change_set,
    config::{PublishSettings, RemovedPublishField},
    gateway, git_snapshot,
    report::{self, Item, Report, Status},
    rule_digest::RuleMetadata,
    rules::RuleSetIdentity,
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::path::Path;
use ureq::http::{HeaderValue, Uri};

#[derive(Clone, Copy, Default)]
struct Declared<'a> {
    agent: Option<&'a str>,
    context: Option<&'a str>,
}

#[derive(Serialize)]
struct Attestation<'a> {
    schema_version: u32,
    repository: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<&'a str>,
    execution_points: [&'a str; 1],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    rule_sets: Vec<PublishedRuleSet<'a>>,
    overall: Status,
    results: Vec<RuleResult<'a>>,
}

#[derive(Serialize)]
struct PublishedRuleSet<'a> {
    #[serde(flatten)]
    identity: &'a RuleSetIdentity,
    execution_points: [&'a str; 1],
}

#[derive(Serialize)]
struct RuleResult<'a> {
    id: &'a str,
    kind: &'a str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<PublishedRule<'a>>,
}

const MAX_DURATION_MS: u64 = 86_400_000;

#[derive(Serialize)]
struct PublishedRule<'a> {
    source: &'a str,
    path: &'a str,
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<&'a str>,
}

impl<'a> PublishedRule<'a> {
    fn from_metadata(metadata: &'a RuleMetadata) -> Option<Self> {
        let source = metadata.source.as_deref()?;
        if source.chars().count() > 256
            || metadata.path.chars().count() > 256
            || metadata.id.chars().count() > 128
        {
            return None;
        }
        let pair = metadata.version.as_deref().zip(metadata.digest.as_deref());
        Some(Self {
            source,
            path: &metadata.path,
            id: &metadata.id,
            version: pair.map(|(version, _)| version),
            digest: pair.map(|(_, digest)| digest),
        })
    }
}

impl<'a> From<&'a Item> for RuleResult<'a> {
    fn from(item: &'a Item) -> Self {
        let status = match item.status {
            Status::Cancelled => "NOT_RUN",
            Status::Fail | Status::Error if item.kind == "review" && !item.blocking => "WARN",
            status => status.label(),
        };
        Self {
            id: &item.id,
            kind: &item.kind,
            status,
            duration_ms: Some(item.duration_ms).filter(|ms| *ms <= MAX_DURATION_MS),
            rule: item
                .rule_metadata
                .as_ref()
                .and_then(PublishedRule::from_metadata),
        }
    }
}

fn attestation<'a>(
    report: &'a Report,
    repository: &'a str,
    declared: Declared<'a>,
    run_id: Option<&'a str>,
) -> Result<Attestation<'a>> {
    ensure!(
        report.plan.bound_rule_sets.len() <= 100,
        "the gateway accepts at most 100 bound Rule Sets per attestation"
    );
    ensure!(
        report
            .plan
            .bound_rule_sets
            .iter()
            .all(|set| { set.source.chars().count() <= 256 && set.path.chars().count() <= 256 }),
        "the gateway accepts bound Rule Set sources and paths up to 256 characters"
    );
    let execution_points = [report.plan.at.as_str()];
    let rule_sets = report
        .plan
        .bound_rule_sets
        .iter()
        .map(|identity| PublishedRuleSet {
            identity,
            execution_points,
        })
        .collect();
    Ok(Attestation {
        schema_version: report.schema_version,
        repository,
        commit: attested_commit(report),
        agent: declared.agent,
        context: declared.context,
        run_id,
        execution_points,
        rule_sets,
        overall: report.overall,
        results: report.results.iter().map(RuleResult::from).collect(),
    })
}

fn attested_commit(report: &Report) -> Option<&str> {
    if precedes_commit(report) {
        return None;
    }
    report
        .snapshot
        .head
        .as_deref()
        .filter(|head| !head.is_empty())
}

fn precedes_commit(report: &Report) -> bool {
    matches!(report.plan.at.as_str(), "pre-commit" | "commit-msg")
}

pub fn gateway_url(flag: Option<String>) -> Result<String> {
    flag.or_else(|| std::env::var("PLEASE_GATEWAY_URL").ok())
        .context("provide --gateway-url <URL> or set PLEASE_GATEWAY_URL")
}

/// What the gateway did with an attestation it accepted (why:DEC-0078).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    PassedOn,
    Kept,
}

impl Delivery {
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::PassedOn => "Attestation accepted.",
            Self::Kept => "Attestation accepted. The gateway passes it on to the ledger later.",
        }
    }
}

pub fn send_run(
    root: &Path,
    settings: &PublishSettings,
    report: &Report,
    run_id: Option<&str>,
    outage: &Outage,
) -> Result<Delivery> {
    let endpoint = gateway::endpoint(&gateway_url(None)?, "/v1/attestations")?;
    let repository = gateway::repository(root, settings)?;
    let (agent, context) = (agent(), context());
    deliver(
        report,
        &repository,
        &endpoint,
        Declared {
            agent: agent.as_deref(),
            context: context.as_deref(),
        },
        run_id,
        (settings, outage),
        |_| gateway::api_key_authorization(),
    )
}

const MAX_PUSHED_COMMITS: usize = 100;
const MAX_PUSHED_RUNS: usize = 1_000;
const MAX_REF_UPDATES: usize = 20;

#[derive(Serialize)]
struct PushRecord<'a> {
    repository: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<&'a str>,
    ref_updates: &'a [RefUpdate<'a>],
    commits: Vec<PushedCommit>,
    truncated: bool,
}

#[derive(Serialize)]
struct RefUpdate<'a> {
    #[serde(rename = "ref")]
    reference: &'a str,
    old: Option<&'a str>,
    new: &'a str,
}

#[derive(Serialize)]
struct PushedCommit {
    commit: String,
    run_ids: Vec<String>,
}

/// Send the outgoing commits of a push with the runs assigned to them (why:DEC-0068).
/// A push without outgoing commits sends nothing.
pub fn send_push(
    root: &Path,
    remote: Option<&str>,
    push_input: &str,
    run_id: Option<&str>,
    outage: &Outage,
) -> Result<()> {
    let settings = gateway::settings(root)?;
    if !settings.links_commits() {
        return Ok(());
    }
    let mut updates = Vec::new();
    for line in push_input.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        ensure!(fields.len() == 4, "malformed pre-push reference line");
        let (local, remote_ref, remote_sha) = (fields[1], fields[2], fields[3]);
        ensure!(
            change_set::is_object_id(local) && change_set::is_object_id(remote_sha),
            "malformed object ID in pre-push input"
        );
        if !change_set::is_zero(local) {
            updates.push(RefUpdate {
                reference: remote_ref,
                old: (!change_set::is_zero(remote_sha)).then_some(remote_sha),
                new: local,
            });
        }
    }
    let more_updates = updates.len() > MAX_REF_UPDATES;
    updates.truncate(MAX_REF_UPDATES);
    let (outgoing, more_commits) = outgoing(root, remote, &updates)?;
    if outgoing.is_empty() {
        return Ok(());
    }
    let assigned = crate::reconciliation::assigned_runs(root)?;
    let mut budget = MAX_PUSHED_RUNS;
    // The newest commits keep their runs when the record reaches its run bound.
    let mut commits: Vec<PushedCommit> = outgoing
        .into_iter()
        .rev()
        .map(|commit| {
            let runs = assigned.get(&commit).map_or(&[][..], Vec::as_slice);
            let run_ids = runs[runs.len() - runs.len().min(budget)..].to_vec();
            budget -= run_ids.len();
            PushedCommit { commit, run_ids }
        })
        .collect();
    commits.reverse();
    let endpoint = gateway::endpoint(&gateway_url(None)?, "/v1/pushes")?;
    let repository = gateway::repository(root, &settings)?;
    let body = serde_json::to_vec(&PushRecord {
        repository: &repository,
        run_id,
        ref_updates: &updates,
        commits,
        truncated: more_updates || more_commits,
    })?;
    let response = gateway::Sender::new(
        gateway::api_key_authorization()?,
        &settings,
        gateway::Repeat::WhenNotTaken,
        outage,
    )
    .post(&endpoint, &body, "push record")?;
    let status = response.status().as_u16();
    if matches!(status, 201 | 202) {
        return Ok(());
    }
    Err(gateway::Exchange::of(&response).failure(&format!(
        "push record gateway rejected the request (HTTP {status})"
    )))
}

/// The newest outgoing commits in push order, parents first, and whether there were more.
fn outgoing(
    root: &Path,
    remote: Option<&str>,
    updates: &[RefUpdate],
) -> Result<(Vec<String>, bool)> {
    if updates.is_empty() {
        return Ok((Vec::new(), false));
    }
    let mut arguments = vec![
        "rev-list".to_owned(),
        "--topo-order".to_owned(),
        "--reverse".to_owned(),
        format!("--max-count={}", MAX_PUSHED_COMMITS + 1),
    ];
    arguments.extend(updates.iter().map(|update| update.new.to_owned()));
    for old in updates.iter().filter_map(|update| update.old) {
        // A remote tip that is unknown locally, as before a rejected "fetch first" push, excludes nothing.
        if git(root, &["cat-file", "-e", &format!("{old}^{{commit}}")])?
            .status
            .success()
        {
            arguments.push(format!("^{old}"));
        }
    }
    arguments.push("--not".to_owned());
    arguments.push(remote.map_or_else(
        || "--remotes".to_owned(),
        |name| format!("--remotes={name}"),
    ));
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let list = git(root, &arguments)?;
    ensure!(
        list.status.success() && !list.stdout.truncated,
        "cannot list the outgoing commits"
    );
    let mut commits: Vec<String> = list.stdout.text.lines().map(str::to_owned).collect();
    let more = commits.len() > MAX_PUSHED_COMMITS;
    commits.drain(..commits.len().saturating_sub(MAX_PUSHED_COMMITS));
    Ok((commits, more))
}

fn git(root: &Path, arguments: &[&str]) -> Result<crate::process::Output> {
    let output = crate::process::run(
        git_snapshot::git(root)
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args(arguments),
        gateway::DELIVERY_TIMEOUT,
    )?;
    ensure!(!output.timed_out, "Git timed out while listing the push");
    Ok(output)
}

pub fn send(root: &Path, gateway_url: &str) -> Result<Delivery> {
    send_with_authorization(
        root,
        gateway_url,
        agent().as_deref(),
        context().as_deref(),
        gateway::oidc_authorization,
    )
}

pub(crate) fn send_with_authorization(
    root: &Path,
    gateway_url: &str,
    agent: Option<&str>,
    context: Option<&str>,
    authorize: impl FnOnce(&Uri) -> Result<HeaderValue>,
) -> Result<Delivery> {
    let endpoint = gateway::endpoint(gateway_url, "/v1/attestations")?;
    git_snapshot::require_root(root)?;
    let settings = match gateway::settings(root) {
        Err(error) if error.is::<RemovedPublishField>() => return Err(error),
        settings => settings,
    };
    let number = report::saved(root)?
        .last()
        .copied()
        .context("no saved report; run please run before publishing")?;
    let report = report::read_number(root, number)
        .map_err(|_| anyhow::anyhow!("cannot read saved report {number}; run please run again"))?;
    ensure!(
        precedes_commit(&report) || attested_commit(&report).is_some(),
        "saved report has no commit; create a commit and run please run again"
    );

    let (changes, _) = git_snapshot::compare_current(
        root,
        &report.snapshot,
        report.max_display_files,
    )
    .map_err(|_| {
        anyhow::anyhow!("saved report freshness is UNKNOWN; run please run again before publishing")
    })?;
    ensure!(
        changes.state == "CURRENT",
        "saved report is {}; run please run again before publishing",
        changes.state
    );

    let settings = settings?;
    let repository = gateway::repository(root, &settings)?;
    ensure!(
        report.plan.scheduled.iter().all(|rule| {
            rule.origin
                .as_ref()
                .is_some_and(|origin| origin.external.is_some())
                || rule
                    .rule_metadata
                    .as_ref()
                    .and_then(|metadata| metadata.source.as_deref())
                    .is_none_or(|source| source == repository)
        }),
        "saved report has a different local rule source; run please run again before publishing"
    );
    deliver(
        &report,
        &repository,
        &endpoint,
        Declared { agent, context },
        None,
        (&settings, &Outage::default()),
        authorize,
    )
}

fn agent() -> Option<String> {
    opaque_value("PLEASE_AGENT", 256)
}

fn context() -> Option<String> {
    opaque_value("PLEASE_CONTEXT", 128)
}

fn opaque_value(name: &str, bound: usize) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| (1..=bound).contains(&value.chars().count()) && !value.contains('\0'))
}

fn deliver(
    report: &Report,
    repository: &str,
    endpoint: &Uri,
    declared: Declared,
    run_id: Option<&str>,
    (settings, outage): (&PublishSettings, &Outage),
    authorize: impl FnOnce(&Uri) -> Result<HeaderValue>,
) -> Result<Delivery> {
    let body = serde_json::to_vec(&attestation(report, repository, declared, run_id)?)?;
    let authorization = authorize(endpoint)?;

    let response = gateway::Sender::new(
        authorization,
        settings,
        gateway::Repeat::WhenNotTaken,
        outage,
    )
    .post(endpoint, &body, "attestation")?;
    let sentence = match response.status().as_u16() {
        201 => return Ok(Delivery::PassedOn),
        202 => return Ok(Delivery::Kept),
        401 | 403 => "attestation gateway rejected the API credentials".to_owned(),
        429 => "attestation gateway rate limit exceeded".to_owned(),
        400 | 413 => "attestation gateway rejected the attestation document".to_owned(),
        status => format!("attestation gateway error (HTTP {status})"),
    };
    Err(gateway::Exchange::of(&response).failure(&sentence))
}

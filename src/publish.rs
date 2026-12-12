//! Projects verification reports onto the gateway ingest contract.
use crate::{
    config::{PublishSettings, RemovedPublishField},
    gateway, git_snapshot,
    report::{self, Item, Report, Status},
    rule_digest::RuleMetadata,
    rules::RuleSetIdentity,
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{path::Path, time::Duration};
use ureq::http::{HeaderValue, Uri};

const HOOK_DELIVERY_TIMEOUT: Duration = Duration::from_secs(3);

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
    rule: Option<PublishedRule<'a>>,
}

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

pub fn send_run(
    root: &Path,
    settings: &PublishSettings,
    report: &Report,
    run_id: Option<&str>,
) -> Result<()> {
    let endpoint = gateway::endpoint(&gateway_url(None)?, "/v1/attestations")?;
    let repository = gateway::repository(root, settings)?;
    let (agent, context) = (agent(), context());
    deliver(
        report,
        &repository,
        endpoint,
        HOOK_DELIVERY_TIMEOUT,
        Declared {
            agent: agent.as_deref(),
            context: context.as_deref(),
        },
        run_id,
        |_| gateway::api_key_authorization(),
    )
}

pub fn send_commit_link(root: &Path, run_ids: &[String]) -> Result<()> {
    if run_ids.is_empty() {
        return Ok(());
    }
    let settings = gateway::settings(root)?;
    if !settings.links_commits() {
        return Ok(());
    }
    let endpoint = gateway::endpoint(&gateway_url(None)?, "/v1/commit-links")?;
    let repository = gateway::repository(root, &settings)?;
    let head = crate::process::run(
        git_snapshot::git(root)
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args(["rev-parse", "--verify", "HEAD^{commit}"]),
        HOOK_DELIVERY_TIMEOUT,
    )?;
    ensure!(
        head.status.success() && !head.timed_out && !head.stdout.truncated,
        "cannot resolve the new Git commit"
    );
    let body = serde_json::to_vec(&serde_json::json!({
        "repository": repository,
        "commit": head.stdout.text.trim(),
        "run_ids": run_ids,
    }))?;
    let response = gateway::post_with_timeout(
        endpoint,
        gateway::api_key_authorization()?,
        &body,
        "commit link",
        HOOK_DELIVERY_TIMEOUT,
    )?;
    let status = response.status().as_u16();
    if status == 201 {
        return Ok(());
    }
    Err(gateway::Exchange::of(&response).failure(&format!(
        "commit link gateway rejected the request (HTTP {status})"
    )))
}

pub fn send(root: &Path, gateway_url: &str) -> Result<()> {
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
) -> Result<()> {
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

    let repository = gateway::repository(root, &settings?)?;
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
        endpoint,
        gateway::DELIVERY_TIMEOUT,
        Declared { agent, context },
        None,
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
    endpoint: Uri,
    timeout: Duration,
    declared: Declared,
    run_id: Option<&str>,
    authorize: impl FnOnce(&Uri) -> Result<HeaderValue>,
) -> Result<()> {
    let body = serde_json::to_vec(&attestation(report, repository, declared, run_id)?)?;
    let authorization = authorize(&endpoint)?;

    let response =
        gateway::post_with_timeout(endpoint, authorization, &body, "attestation", timeout)?;
    let sentence = match response.status().as_u16() {
        201 => return Ok(()),
        401 | 403 => "attestation gateway rejected the API credentials".to_owned(),
        429 => "attestation gateway rate limit exceeded".to_owned(),
        400 | 413 => "attestation gateway rejected the attestation document".to_owned(),
        status => format!("attestation gateway error (HTTP {status})"),
    };
    Err(gateway::Exchange::of(&response).failure(&sentence))
}

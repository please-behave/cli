//! Deliver release and deployment facts independently of verification evidence.
use crate::{config, gateway, git_snapshot, process, repository_identity};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{io::Read, path::Path, time::Duration};
use ureq::http::{HeaderValue, Response, Uri};

const MAX_RECEIPT_BYTES: u64 = 1024;

#[derive(Serialize)]
struct Release<'a> {
    repository: &'a str,
    version: &'a str,
    commit: &'a str,
}

#[derive(Serialize)]
struct Deployment<'a> {
    target: &'a str,
    repository: &'a str,
    #[serde(flatten)]
    revision: Revision<'a>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Revision<'a> {
    Version { version: &'a str },
    Commit { commit: &'a str },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    outcome: Outcome,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Created,
    Unchanged,
    Conflict,
}

pub fn release(
    root: &Path,
    gateway_url: &str,
    version: &str,
    commit: Option<&str>,
) -> Result<&'static str> {
    release_with_authorization(
        root,
        gateway_url,
        version,
        commit,
        gateway::oidc_authorization,
    )
}

pub(crate) fn release_with_authorization(
    root: &Path,
    gateway_url: &str,
    version: &str,
    commit: Option<&str>,
    authorize: impl FnOnce(&Uri) -> Result<HeaderValue>,
) -> Result<&'static str> {
    let endpoint = gateway::endpoint(gateway_url, "/v1/facts/releases")?;
    ensure!(
        (1..=256).contains(&version.chars().count()) && !version.contains('\0'),
        "release version must contain 1 to 256 characters and no NUL"
    );
    git_snapshot::require_root(root)?;
    let head;
    let commit = if let Some(commit) = commit {
        ensure!(
            is_full_object_id(commit),
            "--commit must be a full Git object ID (40 or 64 hexadecimal characters)"
        );
        commit
    } else {
        head = head_commit(root)?;
        &head
    };
    let settings = gateway::settings(root)?;
    let repository = gateway::repository(root, &settings)?;
    let body = serde_json::to_vec(&Release {
        repository: &repository,
        version,
        commit,
    })?;
    let authorization = authorize(&endpoint)?;
    let outage = gateway::Outage::default();
    let response = gateway::Sender::new(
        authorization,
        &settings,
        gateway::Repeat::WhenUnanswered,
        &outage,
    )
    .post(&endpoint, &body, "release fact")?;
    let status = response.status().as_u16();
    let exchange = gateway::Exchange::of(&response);
    let rejection = match status {
        200 | 201 | 409 => None,
        401 | 403 => Some(
            "release fact gateway rejected the credentials or repository authorization".to_owned(),
        ),
        429 => Some("release fact gateway rate limit exceeded".to_owned()),
        400 | 413 => Some("release fact gateway rejected the release document".to_owned()),
        _ => Some(format!("release fact gateway error (HTTP {status})")),
    };
    if let Some(sentence) = rejection {
        return Err(exchange.failure(&sentence));
    }

    match (status, read_outcome(response, &exchange, "release fact")?) {
        (201, Outcome::Created) => Ok("Release recorded."),
        (200, Outcome::Unchanged) => Ok("Release already known."),
        (409, Outcome::Conflict) => bail!("Release version conflicts with a recorded commit."),
        _ => Err(exchange.invalid_receipt("release fact gateway returned an invalid receipt")),
    }
}

pub fn deployment(
    root: &Path,
    gateway_url: &str,
    target: &str,
    repository: &str,
    version: Option<&str>,
    commit: Option<&str>,
) -> Result<&'static str> {
    deployment_with_authorization(
        root,
        gateway_url,
        target,
        repository,
        version,
        commit,
        gateway::oidc_authorization,
    )
}

pub(crate) fn deployment_with_authorization(
    root: &Path,
    gateway_url: &str,
    target: &str,
    repository: &str,
    version: Option<&str>,
    commit: Option<&str>,
    authorize: impl FnOnce(&Uri) -> Result<HeaderValue>,
) -> Result<&'static str> {
    let endpoint = gateway::endpoint(gateway_url, "/v1/facts/deployments")?;
    ensure!(
        config::valid_target_name(target),
        "--target must start with an ASCII letter or digit and contain 1 to 64 ASCII letters, digits, dots, underscores or hyphens"
    );
    let invalid_repository = "--repository must identify a deployed repository by its host and path (1 to 256 characters after normalization)";
    let repository = repository_identity::from_identity_or_remote(repository)
        .map(|identity| identity.to_lowercase())
        .filter(|identity| identity.chars().count() <= 256)
        .context(invalid_repository)?;
    let revision = match (version, commit) {
        (Some(version), None) => {
            ensure!(
                (1..=256).contains(&version.chars().count()) && !version.contains('\0'),
                "deployment version must contain 1 to 256 characters and no NUL"
            );
            Revision::Version { version }
        }
        (None, Some(commit)) => {
            ensure!(
                is_full_object_id(commit),
                "--commit must be a full Git object ID (40 or 64 hexadecimal characters)"
            );
            Revision::Commit { commit }
        }
        _ => bail!("specify exactly one of --version and --commit"),
    };
    git_snapshot::require_root(root)?;
    let settings = gateway::settings(root)?;
    let body = serde_json::to_vec(&Deployment {
        target,
        repository: &repository,
        revision,
    })?;
    let authorization = authorize(&endpoint)?;
    let outage = gateway::Outage::default();
    let response = gateway::Sender::new(
        authorization,
        &settings,
        gateway::Repeat::WhenUnanswered,
        &outage,
    )
    .post(&endpoint, &body, "deployment fact")?;
    let status = response.status().as_u16();
    let exchange = gateway::Exchange::of(&response);
    let sentence = match status {
        200 | 201 => {
            return match (
                status,
                read_outcome(response, &exchange, "deployment fact")?,
            ) {
                (201, Outcome::Created) => Ok("Deployment recorded."),
                (200, Outcome::Unchanged) => Ok("Deployment unchanged."),
                _ => {
                    Err(exchange
                        .invalid_receipt("deployment fact gateway returned an invalid receipt"))
                }
            };
        }
        400 => {
            if read_receipt(response, &exchange, "deployment fact")?.is_empty() {
                "Deployment target is unknown to the gateway for the authenticated sender."
            } else {
                "deployment fact gateway rejected the deployment document"
            }
        }
        401 | 403 => "deployment fact gateway rejected the credentials or authorization",
        413 => "deployment fact gateway rejected the deployment document",
        429 => "deployment fact gateway rate limit exceeded",
        _ => {
            return Err(exchange.failure(&format!("deployment fact gateway error (HTTP {status})")));
        }
    };
    Err(exchange.failure(sentence))
}

fn read_outcome(
    response: Response<ureq::Body>,
    exchange: &gateway::Exchange,
    fact: &str,
) -> Result<Outcome> {
    let body = read_receipt(response, exchange, fact)?;
    let receipt: Receipt = serde_json::from_slice(&body).map_err(|_| {
        exchange.invalid_receipt(&format!("{fact} gateway returned an invalid receipt"))
    })?;
    Ok(receipt.outcome)
}

fn read_receipt(
    response: Response<ureq::Body>,
    exchange: &gateway::Exchange,
    fact: &str,
) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(MAX_RECEIPT_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|_| {
            gateway::unreachable(&format!("could not receive the {fact} gateway response"))
        })?;
    if body.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(
            exchange.invalid_receipt(&format!("{fact} gateway returned an invalid receipt"))
        );
    }
    Ok(body)
}

fn is_full_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn head_commit(root: &Path) -> Result<String> {
    let missing_head = "recording a release without --commit requires a current Git commit";
    let output = process::run(
        git_snapshot::git(root)
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args(["rev-parse", "--verify", "HEAD^{commit}"]),
        Duration::from_secs(10),
    )
    .context(missing_head)?;
    let head = output.stdout.text.trim_end_matches(['\r', '\n']);
    ensure!(
        output.status.success()
            && !output.timed_out
            && !output.stdout.truncated
            && is_full_object_id(head),
        "{missing_head}"
    );
    Ok(head.to_owned())
}

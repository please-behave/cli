//! Shared delivery settings and HTTP transport for the gateway commands.
mod auth;

use crate::{
    config::{Config, PublishSettings, RemovedPublishField},
    discovery, repository_identity,
};
use anyhow::{Context, Result, ensure};
use std::{path::Path, time::Duration};
use ureq::http::{HeaderMap, HeaderValue, Response, Uri};

pub(crate) const DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn endpoint(gateway_url: &str, path: &str) -> Result<Uri> {
    let invalid_url = "--gateway-url must be an HTTP or HTTPS origin without credentials, a path, query or fragment";
    let base: Uri = gateway_url
        .parse()
        .map_err(|_| anyhow::anyhow!(invalid_url))?;
    let scheme = base.scheme().context(invalid_url)?;
    let authority = base.authority().context(invalid_url)?;
    let host = authority.host();
    ensure!(
        matches!(scheme.as_str(), "http" | "https")
            && !gateway_url.contains(['?', '#', '@'])
            && base.path() == "/"
            && !host.is_empty()
            && (authority.as_str() == host || authority.port_u16().is_some()),
        "{invalid_url}"
    );
    Uri::builder()
        .scheme(scheme.clone())
        .authority(authority.clone())
        .path_and_query(path)
        .build()
        .map_err(|_| anyhow::anyhow!(invalid_url))
}

pub(crate) fn settings(root: &Path) -> Result<PublishSettings> {
    let config = project_config(root)?;
    settings_from(&config)
}

pub(crate) fn project_config(root: &Path) -> Result<Config> {
    discovery::project_document(root).map_err(|error| {
        if error.is::<RemovedPublishField>() || error.is::<discovery::MigrationRequired>() {
            error
        } else {
            anyhow::anyhow!("cannot read .please/config.toml; check the project configuration")
        }
    })
}

pub(crate) fn settings_from(config: &Config) -> Result<PublishSettings> {
    let settings = config
        .publish
        .clone()
        .context("configure [publish] in .please/config.toml")?;
    settings.validate()?;
    Ok(settings)
}

pub(crate) fn repository(root: &Path, settings: &PublishSettings) -> Result<String> {
    repository_identity::for_delivery(root, settings)
        .context("cannot determine repository identity; set a network Git remote named origin or publish.repository")
}

pub(crate) fn oidc_authorization(endpoint: &Uri) -> Result<HeaderValue> {
    let request_value = |name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .with_context(|| {
                format!("GitHub OIDC requires {name}; grant id-token: write in the workflow")
            })
    };
    let url = request_value("ACTIONS_ID_TOKEN_REQUEST_URL")?;
    let request_token = request_value("ACTIONS_ID_TOKEN_REQUEST_TOKEN")?;
    let agent = ureq::Agent::new_with_defaults();
    auth::request_token_from_github(&agent, &url, &request_token, endpoint, DELIVERY_TIMEOUT)
}

pub(crate) fn api_key_authorization() -> Result<HeaderValue> {
    let key = std::env::var("PLEASE_GATEWAY_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())
        .context("API key environment variable PLEASE_GATEWAY_KEY is unset, empty or invalid")?;
    auth::bearer(&key).context("PLEASE_GATEWAY_KEY contains an invalid API key")
}

pub(crate) fn post(
    endpoint: Uri,
    authorization: HeaderValue,
    body: &[u8],
    destination: &str,
) -> Result<ureq::http::Response<ureq::Body>> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(DELIVERY_TIMEOUT))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .new_agent();
    agent
        .post(endpoint)
        .header("Authorization", authorization)
        .header("Content-Type", "application/json")
        .send(body)
        .map_err(|error| {
            unreachable(&format!(
                "could not reach the {destination} gateway or receive its response: {}",
                transport_cause(&error)
            ))
        })
}

/// A fixed phrase, because the library's error text can echo the URL or a proxy.
fn transport_cause(error: &ureq::Error) -> &'static str {
    match error {
        ureq::Error::Timeout(_) => "the request timed out",
        ureq::Error::HostNotFound => "the host name did not resolve",
        ureq::Error::ConnectionFailed => "the connection failed",
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => "the TLS handshake failed",
        ureq::Error::Io(error) => io_cause(error),
        _ => "the exchange failed",
    }
}

fn io_cause(error: &std::io::Error) -> &'static str {
    // rustls errors arrive wrapped in I/O errors, and ureq does not re-export their type.
    if error.to_string().starts_with("invalid peer certificate") {
        return "the TLS certificate was rejected";
    }
    match error.kind() {
        std::io::ErrorKind::ConnectionRefused => "the connection was refused",
        std::io::ErrorKind::InvalidData => "the TLS handshake failed",
        std::io::ErrorKind::TimedOut => "the request timed out",
        _ => "the connection broke",
    }
}

/// What a diagnostic may echo from a gateway response: a reason code and a request ID.
pub(crate) struct Exchange {
    status: u16,
    reason: Option<String>,
    request_id: Option<String>,
}

impl Exchange {
    pub(crate) fn of(response: &Response<ureq::Body>) -> Self {
        let headers = response.headers();
        Self {
            status: response.status().as_u16(),
            reason: single_header(headers, "x-reason")
                .filter(|value| is_reason(value))
                .map(str::to_owned),
            request_id: single_header(headers, "x-request-id")
                .filter(|value| is_uuid(value))
                .map(str::to_owned),
        }
    }

    pub(crate) fn failure(&self, sentence: &str) -> anyhow::Error {
        let fallback = match self.status {
            401 => "unauthorized",
            400..=499 => "gateway_rejected",
            _ => "gateway_error",
        };
        self.diagnostic(sentence, fallback)
    }

    pub(crate) fn invalid_receipt(&self, sentence: &str) -> anyhow::Error {
        self.diagnostic(sentence, "invalid_receipt")
    }

    fn diagnostic(&self, sentence: &str, fallback: &str) -> anyhow::Error {
        diagnostic(
            sentence,
            self.reason.as_deref().unwrap_or(fallback),
            self.request_id.as_deref(),
        )
    }
}

pub(crate) fn unreachable(sentence: &str) -> anyhow::Error {
    diagnostic(sentence, "gateway_unreachable", None)
}

fn diagnostic(sentence: &str, reason: &str, request_id: Option<&str>) -> anyhow::Error {
    match request_id {
        Some(id) => anyhow::anyhow!("{sentence} (reason={reason} request_id={id})"),
        None => anyhow::anyhow!("{sentence} (reason={reason})"),
    }
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.to_str().ok()
}

fn is_reason(value: &str) -> bool {
    value.len() <= 64
        && value.starts_with(|first: char| first.is_ascii_lowercase())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

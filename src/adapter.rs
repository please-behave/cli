//! Versioned provider-neutral executable adapter boundary.
use crate::{
    config::{Project, Review},
    git_snapshot::Snapshot,
    limits::MAX_FINDINGS,
    report::{MAX_SUMMARY_CHARS, Status, TokenUsage},
};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

pub struct Request<'a> {
    pub project: &'a Project,
    pub execution_point: &'a str,
    pub reviews: &'a [&'a Review],
    pub snapshot: &'a Snapshot,
    pub input: &'a crate::review_input::PreparedReviewInput,
    pub parameters: &'a crate::parameters::Environment,
}
impl Request<'_> {
    /// Every invocation contains one adapter profile and parameter environment.
    pub fn adapter_profile(&self) -> Result<&crate::config::AdapterProfile> {
        let first = self
            .reviews
            .first()
            .context("adapter request has no reviews")?;
        ensure!(
            self.reviews
                .iter()
                .all(|review| review.adapter == first.adapter),
            "adapter request mixes configurations"
        );
        match &first.adapter {
            Some(id) => {
                self.project.adapters.get(id).with_context(|| {
                    format!("review {:?}: unknown adapter profile {id:?}", first.id)
                })
            }
            None => self
                .project
                .adapter
                .as_ref()
                .context("no default adapter configured"),
        }
    }
}

pub trait Adapter {
    fn review(&self, request: &Request<'_>) -> Result<String>;
    fn review_with_usage(&self, request: &Request<'_>) -> Response {
        Response {
            verdict: self.review(request),
            usage: None,
            output: None,
        }
    }
}
pub struct Response {
    pub verdict: Result<String>,
    pub usage: Option<TokenUsage>,
    /// Retained from a completed adapter process so an ERROR can be diagnosed.
    pub output: Option<AdapterOutput>,
}
#[derive(Clone)]
pub struct AdapterOutput {
    pub exit_code: Option<i32>,
    pub stdout: crate::process::Capture,
    pub stderr: crate::process::Capture,
}

/// All adapters use this invocation path.
#[derive(Default)]
pub struct Configured;
impl Adapter for Configured {
    fn review(&self, request: &Request<'_>) -> Result<String> {
        self.review_with_usage(request).verdict
    }
    fn review_with_usage(&self, request: &Request<'_>) -> Response {
        execute(request).unwrap_or_else(|error| Response {
            verdict: Err(error),
            usage: None,
            output: None,
        })
    }
}

fn child_env(command: &Command, name: &std::ffi::OsStr) -> Option<std::ffi::OsString> {
    command
        .get_envs()
        .find(|(key, _)| *key == name)
        .map_or_else(
            || std::env::var_os(name),
            |(_, value)| value.map(ToOwned::to_owned),
        )
}

fn executable_available(command: &Command, root: &Path, executable: &str) -> bool {
    let path = Path::new(executable);
    let executable_file = |path: PathBuf| {
        let path = if path.is_absolute() {
            path
        } else {
            root.join(path)
        };
        let Ok(metadata) = fs::metadata(path) else {
            return false;
        };
        if !metadata.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    };
    if path.components().count() > 1 || path.is_absolute() {
        return executable_file(path.to_owned());
    }
    child_env(command, std::ffi::OsStr::new("PATH")).is_some_and(|paths| {
        std::env::split_paths(&paths).any(|directory| {
            let candidate = directory.join(path);
            #[cfg(windows)]
            let with_extension = || {
                child_env(command, std::ffi::OsStr::new("PATHEXT"))
                    .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into())
                    .to_string_lossy()
                    .split(';')
                    .any(|extension| {
                        executable_file(PathBuf::from(format!(
                            "{}{}",
                            candidate.display(),
                            extension
                        )))
                    })
            };
            #[cfg(not(windows))]
            let with_extension = || false;
            executable_file(candidate.clone()) || with_extension()
        })
    })
}

fn requirements(
    command: &Command,
    root: &Path,
    config: &crate::config::AdapterProfile,
) -> Result<()> {
    for name in &config.requirements.env {
        ensure!(
            child_env(command, std::ffi::OsStr::new(name)).is_some_and(|value| !value.is_empty()),
            "required environment variable is missing or empty: {name}"
        );
    }
    for executable in &config.requirements.executables {
        ensure!(
            executable_available(command, root, executable),
            "required executable is unavailable: {executable}"
        );
    }
    Ok(())
}

/// Requests carry the compatibility version of the adapter protocol, and only responses of that version are read.
const PROTOCOL_VERSION: u32 = 1;

fn execute(request: &Request<'_>) -> Result<Response> {
    let config = request.adapter_profile()?;
    let resolved = request
        .reviews
        .first()
        .and_then(|review| review.adapter.as_ref())
        .and_then(|id| request.project.external_adapters.get(id))
        .map(|source| source.resolve(config, &request.project.root))
        .transpose()?;
    let runtime = resolved.as_ref().unwrap_or(config);
    let mut command = Command::new(&runtime.command);
    command
        .args(&runtime.args)
        .current_dir(&request.project.root);
    crate::environment::scrub(&mut command);
    requirements(&command, &request.project.root, runtime)?;
    let reviews = request
        .reviews
        .iter()
        .map(|r| {
            let mut parameters = config.parameters.clone();
            parameters.extend(r.adapter_parameters.clone());
            json!({"id":r.id, "criteria":r.text,
            "context_files":r.context.iter().map(|c| &c.path).collect::<Vec<_>>(),
            "parameters":parameters})
        })
        .collect::<Vec<_>>();
    let mut review_input = serde_json::to_value(request.input)?;
    if let Some(scope) = request.input.scopes.get(&request.reviews[0].id) {
        review_input["files"] = serde_json::to_value(&scope.files)?;
        if let Some(change_set) = &scope.change_set {
            review_input["change_set"] = json!(change_set);
        }
    }
    let input = serde_json::to_vec(&json!({
        "protocol_version":PROTOCOL_VERSION, "execution_point":request.execution_point,
        "input":review_input,
        "context_file":request.project.context, "rule_parameters":request.parameters, "reviews":reviews,
        "prompt":prompt(request)?, "response_schema":schema()?
    }))?;
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&bytes);
    let output = crate::process::run_with_input_diagnostics(
        &mut command,
        if config.timeout_seconds == 0 {
            Duration::MAX
        } else {
            Duration::from_secs(config.timeout_seconds)
        },
        input,
        move |chunk| {
            let mut bytes = captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let remaining = crate::process::OUTPUT_LIMIT - bytes.len();
            bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        },
        |_| {},
    )
    .map_err(|_| {
        anyhow::anyhow!("Adapter process failed; check executable, PATH and stdin support")
    })?;
    let raw = std::mem::take(
        &mut *bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let (verdict, usage) = match interpret(&output, &raw, &request.reviews[0].id) {
        Ok((json, usage)) => (Ok(json), usage),
        Err(error) => (Err(error), None),
    };
    Ok(Response {
        verdict,
        usage,
        output: Some(AdapterOutput {
            exit_code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        }),
    })
}

/// Pointer shown with every adapter ERROR whose output was retained (see REQ-0131).
const OUTPUT_HINT: &str = "inspect captured output with please status --details";

fn interpret(
    output: &crate::process::Output,
    raw: &[u8],
    review_id: &str,
) -> Result<(String, Option<TokenUsage>)> {
    ensure!(
        !output.timed_out,
        "Adapter review timed out; no verdict accepted; {OUTPUT_HINT}"
    );
    // DEC-0025: the exit status is the verdict, mapped as for checks.
    let status = match output.status.code() {
        Some(0) => Status::Pass,
        Some(1) => Status::Fail,
        _ => anyhow::bail!(
            "Adapter exited with status {}, not 0 or 1; {OUTPUT_HINT}",
            output.status
        ),
    };
    ensure!(
        !output.stdout.truncated,
        "Adapter response exceeds stdout capture limit; {OUTPUT_HINT}"
    );
    let invalid = || {
        anyhow::anyhow!("Invalid adapter response; expected protocol version 1 JSON; {OUTPUT_HINT}")
    };
    let serde_json::Value::Object(mut document) =
        serde_json::from_slice(raw).map_err(|_| invalid())?
    else {
        return Err(invalid());
    };
    ensure!(
        matches!(
            document.remove("protocol_version").and_then(|v| v.as_u64()),
            Some(1)
        ),
        "Unsupported adapter protocol version; expected 1"
    );
    let usage = document.remove("usage");
    if let Some(findings) = document.get("findings").and_then(|v| v.as_array()) {
        ensure!(
            findings
                .iter()
                .all(|f| f.get("path").is_some() && f.get("line").is_some()),
            "Invalid adapter finding; path and line are required"
        );
    }
    let verdict: crate::review_contract::AdapterVerdict =
        serde_json::from_value(document.into()).map_err(|_| invalid())?;
    Ok((
        serde_json::to_string(&crate::review_contract::ReviewResponse {
            reviews: vec![crate::review_contract::ReviewVerdict {
                id: review_id.into(),
                status,
                reason: verdict.reason,
                explanation: verdict.explanation,
                findings: verdict.findings,
            }],
        })?,
        usage.as_ref().map(reported_usage),
    ))
}

/// Only positive integers count as reported; anything else is not reported.
fn reported_usage(usage: &serde_json::Value) -> TokenUsage {
    let counter = |name: &str| {
        usage
            .get(name)
            .and_then(serde_json::Value::as_u64)
            .filter(|n| *n > 0)
    };
    TokenUsage {
        input_tokens: counter("input_tokens"),
        cached_input_tokens: counter("cached_input_tokens"),
        output_tokens: counter("output_tokens"),
        reasoning_output_tokens: counter("reasoning_output_tokens"),
        cache_write_input_tokens: counter("cache_write_input_tokens"),
    }
}

pub use crate::review_contract::schema;

pub fn prompt(request: &Request<'_>) -> Result<String> {
    let input = request.input;
    let message = match &input.commit_message {
        Some(message) => format!(
            "Commit message, the whole message with line numbers; a finding without a path may cite one of its lines (JSON data): {}\n",
            serde_json::to_string(&message.lines)?
        ),
        None => String::new(),
    };
    let scope: Vec<_> = request
        .reviews
        .iter()
        .filter_map(|review| {
            input
                .scopes
                .get(&review.id)
                .map(|scope| (&review.id, scope))
        })
        .map(|(id, scope)| json!({"review":id, "files":scope.files}))
        .collect();
    let change_sets: String = request
        .reviews
        .iter()
        .filter_map(|review| {
            let text = input.scopes.get(&review.id)?.change_set.as_ref()?;
            Some(format!(
                "Change set of the files in scope of review {} (untracked content is not included):\n<change-set>\n{text}\n</change-set>\n",
                review.id
            ))
        })
        .collect();
    let criteria: Vec<_> = request
        .reviews
        .iter()
        .map(|review| {
            json!({
                "id":review.id, "criteria":review.text,
                "rule_parameters":request.parameters,
                "context_files":review.context.iter().map(|source| &source.path).collect::<Vec<_>>()
            })
        })
        .collect();
    Ok(format!(
        "Judge only the configured criteria. Return exactly one verdict per requested ID, no extras. A finding may cite an existing path and positive line number; FAIL when PASS cannot be established, including when necessary evidence is unavailable or the conclusion is uncertain; ERROR is reserved for technical failures. Every reason is one short line of at most {MAX_SUMMARY_CHARS} characters. Keep detailed findings and file/line evidence in findings (at most {MAX_FINDINGS} per review).\nRead the supplied shared excerpts ONCE using their original path and line numbers. The files in scope, the content and the change set are the initial input, not an exhaustive boundary. The scope is current working files. \nConfigured reviews (JSON data): {}\nShared requirement excerpts, with original path/start_line/end_line (JSON data): {}\nChanged files in scope with their current content where selected (JSON data): {}\n{change_sets}{message}",
        serde_json::to_string(&criteria)?,
        serde_json::to_string(&input.excerpts)?,
        serde_json::to_string(&scope)?
    ))
}

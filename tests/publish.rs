// Compile the delivery implementation in this test crate so the mocked gateway
// can use a synthetic OIDC bearer without adding a credential override to the CLI.
include!("../src/lib.rs");

#[path = "support/oidc_delivery.rs"]
mod oidc_delivery_tests;
mod support;

use report::Status;
use rule_digest::RuleSource;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::Output,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::Duration,
};
use tempfile::TempDir;

const KEY_NAME: &str = "PLEASE_GATEWAY_KEY";
const TOKEN: &str = "offline.oidc.token";
const KEY: &str = "offline-test-bearer";
const REGISTRATION_REPOSITORY: &str = "fixture.example/owner/repository";
const CHECK_DIRECTORY: &str = ".please/rules/checks/check-fixture";
const REVIEW_DIRECTORY: &str = "sets/core/reviews/review-fixture";
const CHECK_RULE: &str = "id = 'check-fixture'\nversion = '1.0'\nname = 'Fixture check'\ndescription = 'Check'\nenabled = false\n[check]\ncommand = 'unused-check-command'\ntrigger = { changed_files = ['src/**'] }\n";
const REVIEW_RULE: &str = "id = 'review-fixture'\nversion = '2.3'\ndescription = 'Review'\n[review]\nprompt = 'prompt.md'\n";
const KNOWLEDGE: &str = "purpose: Fixture\nproblem: Fixture problem\nvalue: Fixture value\nplacement: Fixture placement\nconditions:\n  - statement: Fixture condition\n    rationale: Fixture rationale\n";
const SET_KNOWLEDGE: &str = "purpose: Fixture\naudience: Maintainers\ncommonality: Repository checks\nrules:\n  - rule: check-fixture\n    role: Checks inputs\nadmission: [Checks repository inputs]\nexecution_points: Check\n";
const LOCAL_SET_PATH: &str = ".please/rulesets/local/ruleset.toml";
const LOCAL_SET: &str = "id = 'local'\nname = 'Local checks'\ndescription = 'The local set'\nrun_at = ['check']\nrules = ['.please/rules/checks/check-fixture']\n";
const TRIGGER_DIRECTORY: &str = "sets/core/reviews/triggered-fixture";
const TRIGGER_RULE: &str = "id = 'triggered-fixture'\nversion = '1.1'\ndescription = 'Triggered'\n[review]\nprompt = 'prompt.md'\ntrigger = { changed_files = ['src/**'] }\n";
const PROMPT: &str = "Inspect the project.\n";
const POLICY: &str =
    "kind = 'please-behave/policy'\nformat = 2\nversion = '2.8'\nclasses = {}\nassignments = []\n";
const POLICY_DIGEST: &str =
    "v2:sha256:dbef5e10a05ca3b34d259de5f209e238b937b38efcbcde1c7dbdc539fce66e3b";

fn git(root: &Path, args: &[&str]) {
    let result = support::command("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
}

fn cli(root: &Path, args: &[&str], key: Option<&str>) -> Output {
    let mut command = cli_command(root, args);
    if let Some(key) = key {
        command.env(KEY_NAME, key);
    }
    command.output().unwrap()
}

fn cli_command(root: &Path, args: &[&str]) -> std::process::Command {
    let mut command = support::command(env!("CARGO_BIN_EXE_please"));
    command
        .current_dir(root)
        .args(args)
        .env("PLEASE_CHANGE_BASE", "HEAD")
        .env("NO_PROXY", "*")
        .env("no_proxy", "*")
        .env_remove(KEY_NAME)
        .env_remove("PLEASE_AGENT")
        .env_remove("PLEASE_CONTEXT")
        .env_remove("PLEASE_GATEWAY_URL")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_URL")
        .env_remove("ACTIONS_ID_TOKEN_REQUEST_TOKEN");
    command
}

fn publish(root: &Path, gateway_url: &str, key: Option<&str>) -> Output {
    cli(root, &["publish", "--gateway-url", gateway_url], key)
}

fn gateway_url(listener: &TcpListener) -> String {
    format!("http://{}", listener.local_addr().unwrap())
}

fn fixture(repository: Option<&str>) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "--quiet"]);
    support::init_fixture(root.path());
    let path = root.path().join(".please/config.toml");
    let config = fs::read_to_string(&path).unwrap();
    let identity = repository.map_or_else(String::new, |value| format!("repository = {value:?}\n"));
    fs::write(path, format!("{config}\n[publish]\n{identity}")).unwrap();
    root
}

fn run(root: &Path, expected: i32) -> report::Report {
    let output = cli(root, &["run", "--at", "check"], None);
    assert_eq!(output.status.code(), Some(expected), "{output:?}");
    report::read(root).unwrap()
}

fn listen() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}

fn exchange(listener: &TcpListener, root: &Path, status: u16) -> (Output, Value) {
    exchange_delivery(
        listener,
        root,
        status,
        &["publish"],
        "/v1/attestations",
        |_| KEY.as_bytes().to_vec(),
    )
}

fn exchange_delivery(
    listener: &TcpListener,
    root: &Path,
    status: u16,
    command: &[&str],
    endpoint: &'static str,
    reply: impl FnOnce(&Value) -> Vec<u8> + Send + 'static,
) -> (Output, Value) {
    exchange_delivery_with_headers(listener, root, status, "", command, endpoint, reply)
}

fn exchange_delivery_with_headers(
    listener: &TcpListener,
    root: &Path,
    status: u16,
    headers: &'static str,
    command: &[&str],
    endpoint: &'static str,
    reply: impl FnOnce(&Value) -> Vec<u8> + Send + 'static,
) -> (Output, Value) {
    let server = listener.try_clone().unwrap();
    server.set_nonblocking(true).unwrap();
    let request = thread::spawn(move || {
        answer_with_headers(&server, status, headers, endpoint, TOKEN, reply)
    });
    let output = mock_delivery(root, command, &gateway_url(listener));
    let body = request
        .join()
        .unwrap_or_else(|_| panic!("missing gateway request: {output:?}"));
    assert_no_request(listener);
    (output, body)
}

fn mock_delivery(root: &Path, command: &[&str], url: &str) -> Output {
    use crate::cli::{Cli, Fact, Words};
    use clap::Parser as _;
    let root = root.canonicalize().unwrap();
    let args = ["please"]
        .into_iter()
        .chain(command.iter().copied())
        .chain(["--gateway-url", url]);
    let command = Cli::try_parse_from(args).unwrap().command;
    let authorize = |_: &ureq::http::Uri| {
        let mut token = ureq::http::HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap();
        token.set_sensitive(true);
        Ok(token)
    };
    let mut stdout = String::new();
    let result = match command {
        Words::Publish { .. } => {
            crate::publish::send_with_authorization(&root, url, None, None, authorize)
                .map(crate::publish::Delivery::message)
        }
        Words::Register { .. } => crate::register::send_with_authorization(
            &root,
            Some(url),
            |message| writeln!(stdout, "{message}").unwrap(),
            authorize,
        )
        .map(|()| ""),
        Words::Record {
            fact: Fact::Release {
                version, commit, ..
            },
        } => crate::record::release_with_authorization(
            &root,
            url,
            &version,
            commit.as_deref(),
            authorize,
        ),
        Words::Record {
            fact:
                Fact::Deployment {
                    target,
                    repository,
                    version,
                    commit,
                    ..
                },
        } => crate::record::deployment_with_authorization(
            &root,
            url,
            &target,
            &repository,
            version.as_deref(),
            commit.as_deref(),
            authorize,
        ),
        _ => panic!("expected an explicit delivery command"),
    };
    let (code, stderr) = match result {
        Ok(message) => {
            stdout.push_str(message);
            (0, Vec::new())
        }
        Err(error) => (2, format!("{error:#}").into_bytes()),
    };
    Output {
        status: exit_status(code),
        stdout: stdout.into_bytes(),
        stderr,
    }
}

#[cfg(unix)]
fn exit_status(code: i32) -> std::process::ExitStatus {
    std::os::unix::process::ExitStatusExt::from_raw(code << 8)
}

#[cfg(windows)]
fn exit_status(code: u32) -> std::process::ExitStatus {
    std::os::windows::process::ExitStatusExt::from_raw(code)
}

fn exchange_command(
    listener: &TcpListener,
    mut command: std::process::Command,
    status: u16,
    endpoint: &'static str,
    reply: impl FnOnce(&Value) -> Vec<u8> + Send + 'static,
) -> (Output, Value) {
    let server = listener.try_clone().unwrap();
    server.set_nonblocking(true).unwrap();
    let request = thread::spawn(move || answer_delivery(&server, status, endpoint, KEY, reply));
    let output = command.env(KEY_NAME, KEY).output().unwrap();
    let body = request
        .join()
        .unwrap_or_else(|_| panic!("missing gateway request: {output:?}"));
    assert_no_request(listener);
    (output, body)
}

/// Distinct messages keep commits made within one second from sharing a hash.
static COMMITS: AtomicUsize = AtomicUsize::new(0);

fn commit_with_gateway(
    listener: &TcpListener,
    root: &Path,
    verify: bool,
    requests: &[(u16, &'static str)],
) -> (Output, Vec<Value>) {
    let server = listener.try_clone().unwrap();
    server.set_nonblocking(true).unwrap();
    let requests = requests.to_vec();
    let server = thread::spawn(move || {
        requests
            .into_iter()
            .map(|(status, endpoint)| answer_delivery(&server, status, endpoint, KEY, |_| vec![]))
            .collect()
    });
    let mut path = vec![
        Path::new(env!("CARGO_BIN_EXE_please"))
            .parent()
            .unwrap()
            .to_path_buf(),
    ];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let mut command = support::command("git");
    command
        .current_dir(root)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            &format!("fixture {}", COMMITS.fetch_add(1, Ordering::Relaxed)),
            "--allow-empty",
        ])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("NO_PROXY", "*")
        .env("no_proxy", "*")
        .env("PLEASE_GATEWAY_URL", gateway_url(listener))
        .env(KEY_NAME, KEY);
    if !verify {
        command.arg("--no-verify");
    }
    let output = command.output().unwrap();
    let bodies = server
        .join()
        .unwrap_or_else(|_| panic!("missing gateway request: {output:?}"));
    assert_no_request(listener);
    (output, bodies)
}

fn answer_delivery(
    server: &TcpListener,
    status: u16,
    endpoint: &str,
    credential: &str,
    reply: impl FnOnce(&Value) -> Vec<u8>,
) -> Value {
    answer_with_headers(server, status, "", endpoint, credential, reply)
}

fn answer_with_headers(
    server: &TcpListener,
    status: u16,
    extra_headers: &str,
    endpoint: &str,
    credential: &str,
    reply: impl FnOnce(&Value) -> Vec<u8>,
) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match server.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(std::time::Instant::now() < deadline, "no publish request");
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("{error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut request = BufReader::new(&mut stream);
    let mut line = String::new();
    request.read_line(&mut line).unwrap();
    assert_eq!(line, format!("POST {endpoint} HTTP/1.1\r\n"));
    let (mut length, mut authorization, mut json_content) = (None, false, false);
    loop {
        line.clear();
        assert_ne!(request.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        match name.to_ascii_lowercase().as_str() {
            "authorization" => {
                assert_eq!(value.trim(), format!("Bearer {credential}"));
                authorization = true;
            }
            "content-type" => json_content = value.trim() == "application/json",
            "content-length" => length = Some(value.trim().parse::<usize>().unwrap()),
            _ => assert!(!value.contains(credential)),
        }
    }
    assert!(authorization && json_content);
    let mut body = vec![0; length.unwrap()];
    request.read_exact(&mut body).unwrap();
    assert!(!String::from_utf8_lossy(&body).contains(credential));
    let document: Value = serde_json::from_slice(&body).unwrap();
    let response_body = reply(&document);
    let document = without_durations(document);
    // Even adversarial response bodies and redirect locations must stay out of diagnostics.
    let redirect = format!(
        "Location: http://{}/redirect\r\n",
        server.local_addr().unwrap()
    );
    write!(
        stream,
        "HTTP/1.1 {status} Test\r\n{redirect}{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        response_body.len()
    )
    .unwrap();
    stream.write_all(&response_body).unwrap();
    document
}

/// Measured durations vary between runs; the replies still see them.
fn without_durations(mut document: Value) -> Value {
    for result in document
        .get_mut("results")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        result.as_object_mut().unwrap().remove("duration_ms");
    }
    document
}

fn assert_no_request(listener: &TcpListener) {
    listener.set_nonblocking(true).unwrap();
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
}

#[test]
// @verifies REQ-0364, REQ-0365: delivery uses HEAD or the exact supplied object ID and checks the receipt.
fn records_release_facts_without_a_saved_report() {
    let listener = listen();
    let root = fixture(None);
    git(
        root.path(),
        &["remote", "add", "origin", "git@Example.org:Owner/Repo.git"],
    );
    support::commit_all(root.path());
    let head = support::command("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(head.status.success());
    let head = String::from_utf8(head.stdout).unwrap();
    let explicit = "Ab".repeat(32);
    let version = " Train 7/β ";

    for (commit, status, receipt, code, message) in [
        (None, 201, "created", 0, "Release recorded."),
        (None, 200, "unchanged", 0, "Release already known."),
        (
            Some(explicit.as_str()),
            409,
            "conflict",
            2,
            "conflicts with a recorded commit",
        ),
    ] {
        let mut args = vec!["record", "release", "--version", version];
        if let Some(commit) = commit {
            args.extend(["--commit", commit]);
        }
        let (output, document) = exchange_delivery(
            &listener,
            root.path(),
            status,
            &args,
            "/v1/facts/releases",
            move |_| serde_json::to_vec(&json!({"outcome": receipt})).unwrap(),
        );
        assert_output(&output, code, message);
        assert_eq!(
            document,
            json!({
                "repository": "example.org/owner/repo",
                "version": version,
                "commit": commit.unwrap_or_else(|| head.trim()),
            })
        );
    }
    assert_eq!(report::saved(root.path()).unwrap(), [] as [u64; 0]);
}

#[test]
// @verifies REQ-0364, REQ-0365: validate local prerequisites and distinguish receipt and transport failures.
fn release_errors_use_publish_exit_codes() {
    let listener = listen();
    let url = gateway_url(&listener);
    let root = fixture(Some("example.org/Configured/Repo"));
    let args = [
        "record",
        "release",
        "--version",
        "Build",
        "--gateway-url",
        &url,
    ];
    for invalid in ["HEAD", "0123456789", &"g".repeat(40)] {
        let mut with_commit = args.to_vec();
        with_commit.extend(["--commit", invalid]);
        assert_output(
            &cli(root.path(), &with_commit, Some(KEY)),
            2,
            "--commit must be a full Git object ID",
        );
    }
    assert_output(
        &cli(root.path(), &args, Some(KEY)),
        2,
        "requires a current Git commit",
    );
    assert_no_request(&listener);

    let commit = "ab".repeat(20);
    let mut args = args.to_vec();
    args.extend(["--commit", &commit]);
    assert_output(
        &cli(root.path(), &args, None),
        2,
        "GitHub OIDC requires ACTIONS_ID_TOKEN_REQUEST_URL",
    );
    assert_no_request(&listener);

    for (status, receipt, message) in [
        (201, r#"{"outcome":"unchanged"}"#, "invalid receipt"),
        (202, r#"{"outcome":"created"}"#, "HTTP 202"),
        (409, KEY, "invalid receipt"),
        (302, KEY, "HTTP 302"),
        (503, KEY, "HTTP 503"),
    ] {
        let (output, document) = exchange_delivery(
            &listener,
            root.path(),
            status,
            &[
                "record",
                "release",
                "--version",
                "Build",
                "--commit",
                &commit,
            ],
            "/v1/facts/releases",
            move |_| receipt.as_bytes().to_vec(),
        );
        assert_output(&output, 2, message);
        assert_eq!(document["repository"], "example.org/configured/repo");
    }

    drop(listener);
    assert_output(
        &mock_delivery(
            root.path(),
            &[
                "record",
                "release",
                "--version",
                "Build",
                "--commit",
                &commit,
            ],
            &url,
        ),
        2,
        "could not reach the release fact gateway",
    );
}

#[test]
// @verifies REQ-0345, REQ-0348: delivery needs no publish table and takes the lowercase identity from origin.
fn delivery_commands_work_without_a_publish_table() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path();
    let listener = listen();
    git(project, &["init", "--quiet"]);
    git(
        project,
        &["remote", "add", "origin", "git@example.org:Owner/Repo.git"],
    );
    support::init_fixture(project);
    support::check(project, "local", &["check"], "exit 0\n");
    support::commit_all(project);
    run(project, 0);

    let (output, document) = exchange(&listener, project, 201);
    assert_output(&output, 0, "Attestation accepted.");
    assert_eq!(document["repository"], "example.org/owner/repo");
    let (output, document) = exchange_delivery(
        &listener,
        project,
        201,
        &["record", "release", "--version", "1.0"],
        "/v1/facts/releases",
        |_| br#"{"outcome":"created"}"#.to_vec(),
    );
    assert_output(&output, 0, "");
    assert_eq!(document["repository"], "example.org/owner/repo");
    let (output, _) = exchange_delivery(
        &listener,
        project,
        201,
        &[
            "record",
            "deployment",
            "--target",
            "production",
            "--repository",
            "example.org/owner/app",
            "--version",
            "1.0",
        ],
        "/v1/facts/deployments",
        |_| br#"{"outcome":"created"}"#.to_vec(),
    );
    assert_output(&output, 0, "");

    let rule = ".please/rules/checks/local";
    support::write(
        project,
        &format!("{rule}/rule.toml"),
        "id = 'local'\nversion = '1.0'\ndescription = 'Fixture'\nrun_at = ['check']\n[check]\ncommand = 'git --version'\n",
    );
    support::write(project, &format!("{rule}/rule.yaml"), KNOWLEDGE);
    for starter in [
        "checks/always-ok",
        "checks/deliberately-failing",
        "reviews/product-consistency",
    ] {
        fs::remove_dir_all(project.join(".please/rules").join(starter)).unwrap();
    }
    support::commit_all(project);
    assert_output(
        &cli(project, &["register", "--dry-run"], None),
        0,
        "Registration documents of commit ",
    );
}

#[test]
// @verifies REQ-0368, REQ-0369: report the deployed subject independently of the sender's repository.
fn records_deployment_facts_with_versions_and_full_commits() {
    let root = fixture(Some("example.org/Infrastructure/Owner"));
    let listener = listen();
    let version = " Train 7/β ";
    let sha1 = "Ab".repeat(20);
    let sha256 = "Cd".repeat(32);
    for (repository, flag, revision, status, receipt, code, message) in [
        (
            "software.example/Team/Application",
            "--version",
            version,
            201,
            r#"{"outcome":"created"}"#,
            0,
            "Deployment recorded.",
        ),
        (
            "ssh://git@SOFTWARE.example:2222/Team/Application.git",
            "--commit",
            sha1.as_str(),
            200,
            r#"{"outcome":"unchanged"}"#,
            0,
            "Deployment unchanged.",
        ),
        (
            "git@SOFTWARE.example:Team/Application.git",
            "--commit",
            sha256.as_str(),
            400,
            "",
            2,
            "Deployment target is unknown",
        ),
    ] {
        let (output, document) = exchange_delivery(
            &listener,
            root.path(),
            status,
            &[
                "record",
                "deployment",
                "--target",
                "Prod.eu-1",
                "--repository",
                repository,
                flag,
                revision,
            ],
            "/v1/facts/deployments",
            move |_| receipt.as_bytes().to_vec(),
        );
        assert_output(&output, code, message);
        let mut expected = json!({
            "target": "Prod.eu-1",
            "repository": "software.example/team/application",
        });
        expected[flag.trim_start_matches("--")] = json!(revision);
        assert_eq!(document, expected);
    }
    assert_eq!(report::saved(root.path()).unwrap(), [] as [u64; 0]);
}

#[test]
// @verifies REQ-0368, REQ-0369: invalid arguments never reach the gateway and technical errors exit 2.
fn deployment_errors_use_gateway_exit_codes() {
    let listener = listen();
    let url = gateway_url(&listener);
    let root = fixture(None);
    let base = [
        "record",
        "deployment",
        "--gateway-url",
        &url,
        "--target",
        "Prod",
    ];
    assert_output(
        &cli(
            root.path(),
            &[base.as_slice(), &["--version", "Build"]].concat(),
            Some(KEY),
        ),
        2,
        "--repository",
    );
    let args = [
        base.as_slice(),
        &["--repository", "example.org/Team/Software"],
    ]
    .concat();
    let commit = "ab".repeat(20);
    for (revision, message) in [
        (&[][..], "--version"),
        (
            &["--version", "Build", "--commit", commit.as_str()],
            "cannot be used with",
        ),
        (
            &["--commit", "HEAD"],
            "--commit must be a full Git object ID",
        ),
        (
            &["--commit", &"g".repeat(40)],
            "--commit must be a full Git object ID",
        ),
        (&["--version", ""], "deployment version must contain"),
    ] {
        assert_output(
            &cli(
                root.path(),
                &[args.as_slice(), revision].concat(),
                Some(KEY),
            ),
            2,
            message,
        );
    }
    for (target, repository, message) in [
        ("-invalid", "example.org/Team/Software", "--target"),
        (
            "bad target",
            "example.org/Team/Software",
            "--target must start",
        ),
        (
            "Prod",
            "file:///tmp/example.git",
            "--repository must identify",
        ),
    ] {
        assert_output(
            &cli(
                root.path(),
                &[
                    "record",
                    "deployment",
                    "--gateway-url",
                    &url,
                    "--target",
                    target,
                    "--repository",
                    repository,
                    "--version",
                    "Build",
                ],
                Some(KEY),
            ),
            2,
            message,
        );
    }
    let valid = [args.as_slice(), &["--version", "Build"]].concat();
    assert_output(
        &cli(root.path(), &valid, None),
        2,
        "GitHub OIDC requires ACTIONS_ID_TOKEN_REQUEST_URL",
    );
    assert_no_request(&listener);

    let oversized = " ".repeat(1025);
    for (status, receipt, message) in [
        (201, r#"{"outcome":"unchanged"}"#, "invalid receipt"),
        (
            200,
            r#"{"outcome":"unchanged","extra":true}"#,
            "invalid receipt",
        ),
        (200, "", "invalid receipt"),
        (200, oversized.as_str(), "invalid receipt"),
        (202, r#"{"outcome":"created"}"#, "HTTP 202"),
        (400, KEY, "rejected the deployment document"),
        (302, KEY, "HTTP 302"),
        (503, KEY, "HTTP 503"),
    ] {
        let reply = receipt.as_bytes().to_vec();
        let (output, _) = exchange_delivery(
            &listener,
            root.path(),
            status,
            &[
                "record",
                "deployment",
                "--target",
                "Prod",
                "--repository",
                "example.org/Team/Software",
                "--version",
                "Build",
            ],
            "/v1/facts/deployments",
            move |_| reply,
        );
        assert_output(&output, 2, message);
    }
    drop(listener);
    assert_output(
        &mock_delivery(
            root.path(),
            &[
                "record",
                "deployment",
                "--target",
                "Prod",
                "--repository",
                "example.org/Team/Software",
                "--version",
                "Build",
            ],
            &url,
        ),
        2,
        "could not reach the deployment fact gateway",
    );
}

#[test]
// @verifies REQ-0358: gateway commands select OIDC without an API key and require HTTPS.
fn oidc_delivery_requires_workflow_permission_and_a_secure_token_endpoint() {
    const URL_ENV: &str = "ACTIONS_ID_TOKEN_REQUEST_URL";
    const TOKEN_ENV: &str = "ACTIONS_ID_TOKEN_REQUEST_TOKEN";

    let listener = listen();
    let url = gateway_url(&listener);
    let root = registration_fixture();
    let project = root.path();
    run(project, 0);

    for command in [
        &["publish"][..],
        &["register"],
        &["record", "release", "--version", "workflow-release"],
        &[
            "record",
            "deployment",
            "--target",
            "Prod",
            "--repository",
            "example.org/Team/Software",
            "--version",
            "workflow-release",
        ],
    ] {
        let mut args = command.to_vec();
        args.extend(["--gateway-url", &url]);
        for (provided, missing) in [(TOKEN_ENV, URL_ENV), (URL_ENV, TOKEN_ENV)] {
            let output = cli_command(project, &args)
                .env(KEY_NAME, KEY)
                .env(provided, &url)
                .output()
                .unwrap();
            assert_output(&output, 2, "id-token: write");
            assert_output(&output, 2, missing);
        }
        let output = cli_command(project, &args)
            .env(KEY_NAME, KEY)
            .env(URL_ENV, format!("{url}/{KEY}"))
            .env(TOKEN_ENV, KEY)
            .output()
            .unwrap();
        assert_output(&output, 2, "GitHub OIDC request URL must be an HTTPS URL");
        assert_no_request(&listener);
    }
}

fn registration_fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let project = root.path();
    git(project, &["init", "--quiet"]);
    git(
        project,
        &[
            "remote",
            "add",
            "origin",
            "git@different.example.invalid:owner/repo.git",
        ],
    );
    support::write(
        project,
        ".please/config.toml",
        &format!("project = 'Fixture'\n[publish]\nrepository = '{REGISTRATION_REPOSITORY}'\n"),
    );
    for (directory, definition) in [
        (CHECK_DIRECTORY, CHECK_RULE),
        (REVIEW_DIRECTORY, REVIEW_RULE),
    ] {
        support::write(project, &format!("{directory}/rule.toml"), definition);
        support::write(project, &format!("{directory}/rule.yaml"), KNOWLEDGE);
    }
    support::write(project, &format!("{REVIEW_DIRECTORY}/prompt.md"), PROMPT);
    support::commit_all(project);
    root
}

fn registration_digest(root: &Path, directory: &str) -> String {
    let git = format!("https://{REGISTRATION_REPOSITORY}.git");
    please::rule_digest::from_directory(
        please::rule_digest::RuleSource::Imported { git: &git },
        root,
        Path::new(directory),
    )
    .unwrap()
    .unwrap()
}

const STAGED_POLICY: &str = r#"kind = "please-behave/policy"
format = 2
version = "2.8"
[classes.everyone]
type = "all"
[[assignments]]
rule_set = { source = "github.com/example/standards", path = "sets/lint", id = "lint" }
classes = ["everyone"]
stages = [
    { date = 2026-03-01, minimum_version = "1.10" },
    { date = "2026-02-28", minimum_version = "1.9" },
]
"#;

fn policy_repository() -> TempDir {
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "--quiet"]);
    git(
        root.path(),
        &[
            "remote",
            "add",
            "origin",
            "git@Fixture.Example:Owner/Repository.git",
        ],
    );
    root
}

fn head_commit(root: &Path) -> String {
    let commit = support::command("git")
        .current_dir(root)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(commit.status.success());
    String::from_utf8(commit.stdout).unwrap().trim_end().into()
}

#[test]
// @verifies REQ-0378, REQ-0379, REQ-0380: policy-only registration discovers HEAD documents at any depth and matches the ledger digest vectors.
fn registers_only_policy_documents_without_project_configuration() {
    let root = policy_repository();
    let project = root.path();
    let vectors: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/ledger-policy-digest-vectors.json")).unwrap();
    let mut expected = Vec::new();
    let mut outcomes = Vec::new();
    for (index, vector) in vectors.iter().enumerate() {
        let directory = [
            "aaa",
            "governance/nested/1",
            "governance/nested/2",
            "governance/nested/3",
            "governance/nested/4",
            ".",
            "unversioned/1",
            "unversioned/2",
        ][index];
        let mut toml = toml::to_string(&vector["input"]).unwrap();
        if index == 0 {
            toml = toml.replace("date = \"2027-01-01\"", "date = 2027-01-01");
            assert!(toml.contains("date = 2027-01-01"));
        }
        fs::create_dir_all(project.join(directory)).unwrap();
        fs::write(project.join(directory).join("policy.toml"), toml).unwrap();
        outcomes.push(json!({"outcome": "created", "digest": vector["digest"]}));
        let mut entry = json!({
            "source": REGISTRATION_REPOSITORY, "path": directory, "document": vector["input"],
        });
        if let Some(version) = vector["input"].get("version") {
            entry["version"] = version.clone();
        }
        expected.push(entry);
    }
    support::write(project, "unrelated/rule.toml", CHECK_RULE);
    support::write(project, "unrelated-set/ruleset.toml", LOCAL_SET);
    support::commit_all(project);
    fs::create_dir(project.join("untracked")).unwrap();
    fs::write(project.join("untracked/policy.toml"), "invalid").unwrap();
    git(project, &["add", "untracked/policy.toml"]);
    let listener = listen();
    let (output, body) = exchange_delivery(
        &listener,
        project,
        200,
        &["register"],
        "/v1/policy-registrations",
        move |_| serde_json::to_vec(&json!({"outcomes": outcomes})).unwrap(),
    );
    let commit = head_commit(project);
    for policy in &mut expected {
        policy["commit"] = commit.as_str().into();
    }
    for directory in ["aaa", ".", "unversioned/1"] {
        let line = format!("created policy {directory} ({})", &commit[..7]);
        assert_output(&output, 0, &line);
    }
    assert_eq!(body, json!({"policies": expected}));
    assert_no_request(&listener);
}

#[test]
// @verifies REQ-0378, REQ-0379: dry-run checks schema, local dates, waivers, class references, stage order and committed inputs without delivery.
fn policy_dry_run_validates_the_committed_document() {
    let root = policy_repository();
    let project = root.path();
    let path = "governance/policy.toml";
    fs::create_dir(project.join("governance")).unwrap();
    let dry_run = || cli(project, &["register", "--dry-run"], None);
    for (document, reason) in [
        (POLICY.replace("format = 2", "format = 2.0"), "format"),
        (POLICY.replace("assignments = []", "unknown = []"), "field"),
        (
            STAGED_POLICY.replace("\"2026-02-28\"", "\"2026-02-29\""),
            "field",
        ),
        (
            STAGED_POLICY.replace("\"everyone\"", "\"missing\""),
            "undeclared class",
        ),
        (
            STAGED_POLICY.replace("\"1.9\"", "\"1.11\""),
            "must not decrease",
        ),
        (
            STAGED_POLICY.replace("\"2026-02-28\"", "\"2026-03-01\""),
            "must be unique",
        ),
        (
            STAGED_POLICY.replace("github.com/example", "github.com:443/example"),
            "normalized Git",
        ),
    ] {
        fs::write(project.join(path), document).unwrap();
        support::commit_all(project);
        let output = dry_run();
        assert_output(&output, 2, path);
        assert_output(&output, 2, reason);
    }
    fs::write(project.join(path), STAGED_POLICY).unwrap();
    support::commit_all(project);
    assert_output(&dry_run(), 0, "Registration documents of commit ");
    fs::write(project.join(path), STAGED_POLICY).unwrap();
    support::commit_all(project);
    fs::write(project.join(path), POLICY).unwrap();
    assert_output(
        &dry_run(),
        2,
        "governance/policy.toml differs from the current commit",
    );
    git(project, &["add", path]);
    fs::write(project.join(path), STAGED_POLICY).unwrap();
    assert_output(
        &dry_run(),
        2,
        "governance/policy.toml differs from the current commit",
    );
}

#[test]
// @verifies REQ-0378: dry-run validates waiver fields, bounds, uniqueness and accepts waivers without an assignment.
fn policy_dry_run_validates_waivers() {
    let root = policy_repository();
    let project = root.path();
    let path = "policy.toml";
    let waiver_entry = |repository: &str, expires: &str| {
        format!(
            "[[waivers]]\nrepository = \"{repository}\"\nrule_set = {{ source = \"github.com/example/standards\", path = \"sets/other\", id = \"lint\" }}\nreason = \"r\"\nexpires = \"{expires}\"\n"
        )
    };
    let with_waivers = |waivers: &str| format!("{STAGED_POLICY}{waivers}");
    let dry_run = || cli(project, &["register", "--dry-run"], None);
    for (document, reason) in [
        (
            with_waivers(
                &waiver_entry("github.com/example/app", "2026-12-31")
                    .replace("reason = \"r\"", "reason = \"\""),
            ),
            "field",
        ),
        (
            with_waivers(
                &waiver_entry("github.com/example/app", "2026-12-31").replace(
                    "reason = \"r\"",
                    &format!("reason = \"{}\"", "x".repeat(1025)),
                ),
            ),
            "field",
        ),
        (
            with_waivers(&waiver_entry("github.com/example/app", "2026-02-30")),
            "field",
        ),
        (
            with_waivers(&waiver_entry("github.com/example/app", "not a date")),
            "field",
        ),
        (
            with_waivers(&waiver_entry("github.com/example/app.git", "2026-12-31")),
            "field",
        ),
        (
            with_waivers(&waiver_entry("github.com:443/example/app", "2026-12-31")),
            "normalized Git",
        ),
        (
            with_waivers(
                &waiver_entry("github.com/example/app", "2026-12-31")
                    .replace("id = \"lint\"", "id = \"bad id\""),
            ),
            "field",
        ),
        (
            with_waivers(
                &waiver_entry("github.com/example/app", "2026-12-31")
                    .replace("\nreason", "\nextra = 1\nreason"),
            ),
            "field",
        ),
        (
            with_waivers(&format!(
                "{0}{0}",
                waiver_entry("github.com/example/app", "2026-12-31")
            )),
            "more than once",
        ),
        (
            with_waivers(
                &(0..257)
                    .map(|index| {
                        waiver_entry(&format!("github.com/example/app{index}"), "2026-12-31")
                    })
                    .collect::<String>(),
            ),
            "document bounds",
        ),
    ] {
        fs::write(project.join(path), document).unwrap();
        support::commit_all(project);
        let output = dry_run();
        assert_output(&output, 2, path);
        assert_output(&output, 2, reason);
    }
    for waivers in [
        waiver_entry("github.com/example/app", "2026-12-31")
            .replace("\"2026-12-31\"", "2026-12-31"),
        format!(
            "{}{}",
            waiver_entry("github.com/example/app", "2026-12-31"),
            waiver_entry("github.com/example/other", "2026-12-31")
        ),
    ] {
        fs::write(project.join(path), with_waivers(&waivers)).unwrap();
        support::commit_all(project);
        assert_output(&dry_run(), 0, "Registration documents of commit ");
    }
    fs::write(
        project.join(path),
        POLICY.replace("assignments = []", "assignments = []\nwaivers = []"),
    )
    .unwrap();
    support::commit_all(project);
    assert_output(&dry_run(), 0, "Registration documents of commit ");
}

#[test]
// @verifies REQ-0379: reject policies under Rule and Rule Set directories or declared shared paths.
fn rejects_policy_documents_in_rule_material() {
    for (parent, config, reason) in [
        (
            CHECK_DIRECTORY,
            true,
            "outside Rule and Rule Set directories",
        ),
        (
            ".please/rulesets/local",
            true,
            "outside Rule and Rule Set directories",
        ),
        (".", false, "outside Rule and Rule Set directories"),
        ("shared/nested", true, "outside declared shared paths"),
        ("shared/nested", false, "outside declared shared paths"),
        ("shared/exact", true, "outside declared shared paths"),
    ] {
        let root = if config {
            registration_fixture()
        } else {
            policy_repository()
        };
        let project = root.path();
        let path = format!("{parent}/policy.toml");
        fs::create_dir_all(project.join(parent)).unwrap();
        fs::write(project.join(&path), POLICY).unwrap();
        if parent == "." || parent == ".please/rulesets/local" {
            support::write(project, &format!("{parent}/ruleset.toml"), LOCAL_SET);
        }
        if parent.starts_with("shared") {
            support::write(
                project,
                &format!("{CHECK_DIRECTORY}/rule.toml"),
                &format!(
                    "shared_paths = ['shared/nested', 'shared/exact/policy.toml']\n{CHECK_RULE}"
                ),
            );
        }
        support::commit_all(project);
        let output = cli(project, &["register", "--dry-run"], None);
        assert_output(&output, 2, path.trim_start_matches("./"));
        assert_output(&output, 2, reason);
    }
}

#[test]
// @verifies REQ-0380: policy receipts name directory and commit and fail for conflicts, mismatches and rejected requests.
fn reports_policy_outcomes_and_rejects_bad_receipts() {
    let root = policy_repository();
    let project = root.path();
    fs::write(project.join("policy.toml"), POLICY).unwrap();
    support::commit_all(project);
    let other_digest = format!("v2:sha256:{}", "a".repeat(64));
    let unchanged = format!("unchanged policy . ({})", &head_commit(project)[..7]);
    for (status, response, code, message) in [
        (
            200,
            json!({"outcomes": [{"outcome": "unchanged", "digest": POLICY_DIGEST}]}),
            0,
            unchanged.as_str(),
        ),
        (
            200,
            json!({"outcomes": [{"outcome": "conflict", "digest": POLICY_DIGEST}]}),
            2,
            "invalid receipt",
        ),
        (
            200,
            json!({"outcomes": [{"outcome": "created", "digest": other_digest}]}),
            2,
            "returned digest does not match",
        ),
        (200, json!({"outcomes": []}), 2, "invalid receipt"),
        (400, json!({}), 2, "rejected the registration document"),
    ] {
        let listener = listen();
        let (output, _) = exchange_delivery(
            &listener,
            project,
            status,
            &["register"],
            "/v1/policy-registrations",
            move |_| serde_json::to_vec(&response).unwrap(),
        );
        assert_output(&output, code, message);
        assert_no_request(&listener);
    }
}

#[test]
// @verifies REQ-0380: policy delivery follows all other batches and uses the configured repository.
fn registers_policies_after_rules_sets_and_targets() {
    let root = registration_fixture();
    let project = root.path();
    write_registration_inputs(project);
    fs::remove_file(project.join("ruleset.toml")).unwrap();
    fs::remove_file(project.join("ruleset.yaml")).unwrap();
    fs::write(project.join("policy.toml"), "kind = 'wrong'").unwrap();
    support::commit_all(project);
    let listener = listen();
    let url = gateway_url(&listener);
    let invalid = cli(project, &["register", "--gateway-url", &url], None);
    assert_output(&invalid, 2, "cannot register policy policy.toml");
    assert_no_request(&listener);
    fs::write(project.join("policy.toml"), POLICY).unwrap();
    support::commit_all(project);
    let server = listener.try_clone().unwrap();
    server.set_nonblocking(true).unwrap();
    let rule_digests = [CHECK_DIRECTORY, REVIEW_DIRECTORY, TRIGGER_DIRECTORY]
        .map(|path| registration_digest(project, path));
    let worker = thread::spawn(move || {
        let rules = answer_delivery(&server, 200, "/v1/rule-registrations", TOKEN, |_| {
            let outcomes =
                rule_digests.map(|digest| json!({"outcome": "created", "digest": digest}));
            serde_json::to_vec(&json!({"outcomes": outcomes})).unwrap()
        });
        answer_delivery(&server, 200, "/v1/rule-set-registrations", TOKEN, |_| {
            let digest = format!("v2:sha256:{}", "a".repeat(64));
            serde_json::to_vec(&json!({"outcomes": [{"outcome": "created", "digest": digest}]}))
                .unwrap()
        });
        answer_delivery(&server, 200, "/v1/target-registrations", TOKEN, |_| {
            br#"{"outcomes":[{"name":"Prod.eu_1-west","outcome":"created"}]}"#.to_vec()
        });
        let policies = answer_delivery(&server, 200, "/v1/policy-registrations", TOKEN, |_| {
            serde_json::to_vec(
                &json!({"outcomes": [{"outcome": "created", "digest": POLICY_DIGEST}]}),
            )
            .unwrap()
        });
        (rules, policies)
    });
    let output = mock_delivery(project, &["register"], &gateway_url(&listener));
    let (rules, policies) = worker.join().unwrap();
    assert_output(&output, 0, "created policy . (");
    assert_eq!(policies["policies"][0]["source"], REGISTRATION_REPOSITORY);
    assert_eq!(policies["policies"][0]["commit"], rules["commit"]);
    assert_no_request(&listener);
}

const ASSIGNMENT_BASE: &str = r#"kind = "please-behave/policy"
format = 2
assignments = []
[classes.everyone]
type = "all"
"#;
const SECURITY_ENTRY: &str = r#"[[assignments]]
classes = ["everyone"]
stages = [{ date = 2027-01-01, minimum_version = "2.1" }]
"#;
const SECURITY_WAIVER: &str = r#"[[waivers]]
repository = "github.com/example/legacy"
reason = "Replaced."
expires = 2027-05-01
"#;
const FIRST_FILE: &str = "governance/assignments/first/assignment.toml";
const SECOND_FILE: &str = "governance/assignments/second/assignment.toml";

fn rule_set_line(id: &str) -> String {
    format!(
        "rule_set = {{ source = \"github.com/example/standards\", path = \"sets/{id}\", id = \"{id}\" }}\n"
    )
}

fn assignment_file(id: &str, entries: &str) -> String {
    format!(
        "kind = \"please-behave/policy-assignment\"\nformat = 2\n{}{entries}",
        rule_set_line(id)
    )
}

fn inline_entries(id: &str, entries: &str) -> String {
    let rule_set = rule_set_line(id);
    entries
        .replace("[[assignments]]\n", &format!("[[assignments]]\n{rule_set}"))
        .replace("[[waivers]]\n", &format!("[[waivers]]\n{rule_set}"))
}

fn registered_policy(project: &Path) -> Value {
    support::commit_all(project);
    let listener = listen();
    let (_, mut body) = exchange_delivery(
        &listener,
        project,
        200,
        &["register"],
        "/v1/policy-registrations",
        |_| {
            serde_json::to_vec(
                &json!({"outcomes": [{"outcome": "created", "digest": POLICY_DIGEST}]}),
            )
            .unwrap()
        },
    );
    body["policies"][0]["document"].take()
}

fn accepts_digest_of(project: &Path, digest: &str) {
    let response =
        serde_json::to_vec(&json!({"outcomes": [{"outcome": "created", "digest": digest}]}))
            .unwrap();
    let (output, _) = exchange_delivery(
        &listen(),
        project,
        200,
        &["register"],
        "/v1/policy-registrations",
        move |_| response,
    );
    assert_output(&output, 0, "created policy governance (");
}

#[test]
// @verifies REQ-0380, REQ-0382: one file and several files with the same content register the same document and the ledger digest of the vectors.
fn merges_assignment_files_into_the_policy_document() {
    let vectors: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/ledger-policy-digest-vectors.json")).unwrap();
    let vector = vectors
        .iter()
        .find(|vector| vector["name"] == "unordered without a version")
        .unwrap();
    let root = policy_repository();
    let project = root.path();
    let mut base = vector["input"].clone();
    let assignments = base["assignments"].take();
    base["assignments"] = json!([]);
    support::write(
        project,
        "governance/policy.toml",
        &toml::to_string(&base).unwrap(),
    );
    for (directory, id) in [("first", "security"), ("second", "lint")] {
        let entries: Vec<Value> = assignments
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["rule_set"]["id"] == id)
            .map(|entry| json!({"classes": entry["classes"], "stages": entry["stages"]}))
            .collect();
        let file = json!({
            "kind": "please-behave/policy-assignment", "format": 2,
            "rule_set": {"source": "github.com/example/standards", "path": format!("sets/{id}"), "id": id},
            "assignments": entries,
        });
        support::write(
            project,
            &format!("governance/assignments/{directory}/assignment.toml"),
            &toml::to_string(&file).unwrap(),
        );
    }
    support::commit_all(project);
    accepts_digest_of(project, vector["digest"].as_str().unwrap());

    let entries = format!("{SECURITY_ENTRY}{SECURITY_WAIVER}");
    fs::remove_file(project.join(SECOND_FILE)).unwrap();
    support::write(project, "governance/policy.toml", ASSIGNMENT_BASE);
    support::write(project, FIRST_FILE, &assignment_file("security", &entries));
    let merged = registered_policy(project);
    fs::remove_file(project.join(FIRST_FILE)).unwrap();
    let inline = format!(
        "{}{}",
        ASSIGNMENT_BASE.replace("assignments = []\n", ""),
        inline_entries("security", &entries)
    );
    support::write(project, "governance/policy.toml", &inline);
    assert_eq!(merged, registered_policy(project));
    assert_eq!(merged["waivers"][0]["rule_set"]["id"], "security");
}

type InvalidAssignment = (String, Vec<(&'static str, String)>, Vec<&'static str>);

#[test]
// @verifies REQ-0379, REQ-0382, REQ-0383: dry-run names the paths of each invalid assignment file, with and without project configuration.
fn dry_run_rejects_invalid_assignment_files() {
    let policy = "governance/policy.toml";
    let valid = assignment_file("security", SECURITY_ENTRY);
    let inline = ASSIGNMENT_BASE.replace("assignments = []\n", "");
    let many = SECURITY_ENTRY.repeat(51);
    let cases: Vec<InvalidAssignment> = vec![
        (
            ASSIGNMENT_BASE.into(),
            vec![(FIRST_FILE, valid.clone()), (SECOND_FILE, valid.clone())],
            vec![FIRST_FILE, SECOND_FILE, "also declared"],
        ),
        (
            format!("{inline}{}", inline_entries("security", SECURITY_ENTRY)),
            vec![(FIRST_FILE, valid.clone())],
            vec![policy, FIRST_FILE, "also declared"],
        ),
        (
            format!(
                "{ASSIGNMENT_BASE}{}",
                inline_entries("security", SECURITY_WAIVER)
            ),
            vec![(FIRST_FILE, valid.clone())],
            vec![policy, FIRST_FILE, "also declared"],
        ),
        (
            ASSIGNMENT_BASE.into(),
            vec![("other/assignments/first/assignment.toml", valid.clone())],
            vec![
                "other/assignments/first/assignment.toml",
                "other/policy.toml",
            ],
        ),
        (
            ASSIGNMENT_BASE.into(),
            vec![(FIRST_FILE, valid.replace("everyone", "missing"))],
            vec![FIRST_FILE, "undeclared class"],
        ),
        (
            ASSIGNMENT_BASE.into(),
            vec![(
                FIRST_FILE,
                assignment_file("security", "assignments = []\n"),
            )],
            vec![FIRST_FILE, "field /assignments"],
        ),
        (
            ASSIGNMENT_BASE.into(),
            vec![(FIRST_FILE, valid.replace("policy-assignment", "policy"))],
            vec![FIRST_FILE, "field /kind"],
        ),
        (
            ASSIGNMENT_BASE.into(),
            vec![(FIRST_FILE, valid.replace("2027-01-01", "\"2027-02-30\""))],
            vec![FIRST_FILE, "field /assignments/0/stages/0/date"],
        ),
        (
            ASSIGNMENT_BASE.into(),
            vec![
                (FIRST_FILE, assignment_file("security", &many)),
                (SECOND_FILE, assignment_file("lint", &many)),
            ],
            vec![policy, "document bounds"],
        ),
    ];
    for configured in [false, true] {
        for (document, files, messages) in &cases {
            let root = if configured {
                registration_fixture()
            } else {
                policy_repository()
            };
            let project = root.path();
            support::write(project, policy, document);
            for (path, text) in files {
                support::write(project, path, text);
            }
            support::commit_all(project);
            let output = cli(project, &["register", "--dry-run"], None);
            for message in messages {
                assert_output(&output, 2, message);
            }
        }
        let root = if configured {
            registration_fixture()
        } else {
            policy_repository()
        };
        let project = root.path();
        support::write(project, policy, ASSIGNMENT_BASE);
        support::write(project, FIRST_FILE, &valid);
        support::commit_all(project);
        let output = cli(project, &["register", "--dry-run"], None);
        assert_output(&output, 0, "Registration documents of commit ");
    }
}

#[test]
// @verifies REQ-0379: an assignment file must match the commit, whether its change is staged, unstaged or a deletion.
fn rejects_uncommitted_assignment_files() {
    let root = policy_repository();
    let project = root.path();
    let valid = assignment_file("security", SECURITY_ENTRY);
    support::write(project, "governance/policy.toml", ASSIGNMENT_BASE);
    support::write(project, FIRST_FILE, &valid);
    support::commit_all(project);
    let expected = format!("{FIRST_FILE} differs from the current commit");
    let dry_run = || cli(project, &["register", "--dry-run"], None);
    support::write(project, FIRST_FILE, &valid.replace("2.1", "2.2"));
    assert_output(&dry_run(), 2, &expected);
    git(project, &["add", FIRST_FILE]);
    support::write(project, FIRST_FILE, &valid);
    assert_output(&dry_run(), 2, &expected);
    git(project, &["reset", "--quiet"]);
    assert_output(&dry_run(), 0, "Registration documents of commit ");
    fs::remove_file(project.join(FIRST_FILE)).unwrap();
    assert_output(&dry_run(), 2, &expected);
}

#[test]
// @verifies REQ-0379: reject assignment files in Rule Set directories and declared shared paths.
fn rejects_assignment_files_in_rule_material() {
    for (extra, text, reason) in [
        (
            "governance/assignments/first/ruleset.toml".to_owned(),
            LOCAL_SET.to_owned(),
            "outside Rule and Rule Set directories",
        ),
        (
            format!("{CHECK_DIRECTORY}/rule.toml"),
            format!("shared_paths = ['governance/assignments']\n{CHECK_RULE}"),
            "outside declared shared paths",
        ),
    ] {
        let root = policy_repository();
        let project = root.path();
        support::write(project, "governance/policy.toml", ASSIGNMENT_BASE);
        support::write(
            project,
            FIRST_FILE,
            &assignment_file("security", SECURITY_ENTRY),
        );
        support::write(project, &extra, &text);
        support::commit_all(project);
        let output = cli(project, &["register", "--dry-run"], None);
        assert_output(&output, 2, FIRST_FILE);
        assert_output(&output, 2, reason);
    }
}

fn registration_exchange(
    listener: &TcpListener,
    root: &Path,
    status: u16,
    response: Value,
) -> (Output, Value) {
    exchange_delivery(
        listener,
        root,
        status,
        &["register"],
        "/v1/rule-registrations",
        move |_| serde_json::to_vec(&response).unwrap(),
    )
}

fn write_registration_inputs(project: &Path) {
    let config = project.join(".please/config.toml");
    let mut contents = fs::read_to_string(&config).unwrap();
    contents.push_str("\n[[targets]]\nname = 'Prod.eu_1-west'\ndescription = 'Région ouest'\n");
    fs::write(config, contents).unwrap();
    support::write(
        project,
        LOCAL_SET_PATH,
        &format!("{LOCAL_SET}version = '3.1'\n"),
    );
    support::write(
        project,
        ".please/rulesets/local/ruleset.yaml",
        SET_KNOWLEDGE,
    );
    support::write(
        project,
        "ruleset.toml",
        &format!(
            "id = 'shared'\nversion = '1.4'\ndescription = 'Shared rules'\nrun_at = ['check']\nrules = ['{REVIEW_DIRECTORY}', {{ id = './{CHECK_DIRECTORY}', run_at = ['pre-push'] }}, '{CHECK_DIRECTORY}', '{TRIGGER_DIRECTORY}']\n"
        ),
    );
    support::write(
        project,
        "ruleset.yaml",
        &format!("{SET_KNOWLEDGE}  # comments stay local\n"),
    );
    support::write(
        project,
        &format!("{TRIGGER_DIRECTORY}/rule.toml"),
        TRIGGER_RULE,
    );
    support::write(
        project,
        &format!("{TRIGGER_DIRECTORY}/rule.yaml"),
        KNOWLEDGE,
    );
    support::write(project, &format!("{TRIGGER_DIRECTORY}/prompt.md"), PROMPT);
}

#[test]
// @verifies REQ-0355, REQ-0356, REQ-0360: dry-run and delivery check the same committed knowledge before authorization.
fn registration_dry_run_and_delivery_validate_the_same_documents() {
    let root = registration_fixture();
    let project = root.path();
    write_registration_inputs(project);
    support::commit_all(project);

    let listener = listen();
    let url = gateway_url(&listener);
    let dry_run = || cli(project, &["register", "--dry-run"], None);
    let send = || cli(project, &["register", "--gateway-url", &url], None);
    assert_output(&dry_run(), 0, "Registration documents of commit ");
    assert_output(&cli(project, &["register"], None), 2, "--gateway-url");
    assert_output(&send(), 2, "ACTIONS_ID_TOKEN_REQUEST_URL");
    assert_no_request(&listener);

    let rule_path = format!("{CHECK_DIRECTORY}/rule.yaml");
    for (path, content, field, reason) in [
        (
            rule_path.as_str(),
            format!("{KNOWLEDGE}limitations:\n  - After push: the runner starts\n"),
            "(check-fixture), field /limitations/0",
            "not of type",
        ),
        (
            "ruleset.yaml",
            SET_KNOWLEDGE.replace("    role: Checks inputs\n", ""),
            "(shared), field /rules/0/role",
            "required property",
        ),
    ] {
        support::write(project, path, &content);
        assert_output(&dry_run(), 2, "differs from the current commit");
        support::commit_all(project);
        let dry_output = dry_run();
        let send_output = send();
        assert_output(&dry_output, 1, &format!("{path} {field}"));
        assert_output(&dry_output, 1, reason);
        assert_eq!(dry_output.stderr, send_output.stderr);
        assert_eq!(send_output.status.code(), Some(1));
        assert_no_request(&listener);
        support::write(
            project,
            path,
            if path == rule_path {
                KNOWLEDGE
            } else {
                SET_KNOWLEDGE
            },
        );
        support::commit_all(project);
    }
}

#[test]
// @verifies REQ-0360, REQ-0361, REQ-0367: deliver all three batches in order and report outcomes, with the trigger flag of checks and reviews.
fn registers_rules_then_local_and_shareable_rule_sets_then_targets() {
    let root = registration_fixture();
    let project = root.path();
    write_registration_inputs(project);
    support::commit_all(project);

    let check = registration_digest(project, CHECK_DIRECTORY);
    let review = registration_digest(project, REVIEW_DIRECTORY);
    let triggered = registration_digest(project, TRIGGER_DIRECTORY);
    let set_digest = format!("v2:sha256:{}", "a".repeat(64));
    for (outcomes, valid_set_receipt, code, messages) in [
        (
            json!([
                {"outcome": "created", "digest": set_digest},
                {"outcome": "unchanged", "digest": set_digest},
            ]),
            true,
            0,
            vec![
                "created Rule Set local 3.1",
                "unchanged Rule Set shared 1.4",
            ],
        ),
        (
            json!([
                {"outcome": "conflict", "digest": set_digest},
                {"outcome": "invalid_members", "failures": [
                    {"member_index": 0, "reason": "digest_mismatch"},
                    {"member_index": 1, "reason": "unregistered"},
                ]},
            ]),
            true,
            2,
            vec![
                "conflict Rule Set local 3.1",
                "invalid_members Rule Set shared 1.4",
                &format!(
                    "member review-fixture 2.3 ({REVIEW_DIRECTORY}): rule digest does not match"
                ),
                &format!(
                    "member check-fixture 1.0 ({CHECK_DIRECTORY}): rule version is unregistered"
                ),
            ],
        ),
        (
            json!([
                {"outcome": "created", "digest": set_digest},
                {"outcome": "invalid_members", "failures": [
                    {"member_index": 3, "reason": "digest_mismatch"},
                ]},
            ]),
            false,
            2,
            vec!["registration gateway returned an invalid receipt"],
        ),
    ] {
        let listener = listen();
        let server = listener.try_clone().unwrap();
        server.set_nonblocking(true).unwrap();
        let rule_outcomes = json!({"outcomes": [
            {"outcome": "created", "digest": check},
            {"outcome": "created", "digest": review},
            {"outcome": "created", "digest": triggered},
        ]});
        let worker = thread::spawn(move || {
            let rules = answer_delivery(&server, 200, "/v1/rule-registrations", TOKEN, |_| {
                serde_json::to_vec(&rule_outcomes).unwrap()
            });
            let sets = answer_delivery(&server, 200, "/v1/rule-set-registrations", TOKEN, |_| {
                serde_json::to_vec(&json!({"outcomes": outcomes})).unwrap()
            });
            let targets = valid_set_receipt.then(|| {
                answer_delivery(&server, 200, "/v1/target-registrations", TOKEN, |_| {
                    br#"{"outcomes":[{"name":"Prod.eu_1-west","outcome":"created"}]}"#.to_vec()
                })
            });
            (rules, sets, targets)
        });
        let output = mock_delivery(project, &["register"], &gateway_url(&listener));
        let (rules, sets, targets) = worker.join().unwrap();
        assert_no_request(&listener);
        for message in messages {
            assert_output(&output, code, message);
        }
        if valid_set_receipt {
            assert_output(&output, code, "created Prod.eu_1-west");
            assert_eq!(
                targets.unwrap(),
                json!({"targets": [{"name": "Prod.eu_1-west", "description": "Région ouest"}]})
            );
        }
        let knowledge = json!({
            "purpose": "Fixture", "audience": "Maintainers", "commonality": "Repository checks",
            "rules": [{"rule": "check-fixture", "role": "Checks inputs"}],
            "admission": ["Checks repository inputs"], "execution_points": "Check",
        });
        let check_member = json!({
            "source": REGISTRATION_REPOSITORY, "path": CHECK_DIRECTORY, "id": "check-fixture",
            "version": "1.0", "digest": check, "enabled": false,
            "file_change_triggers": true,             "execution_points": ["check"],
        });
        let shared_check_member = json!({
            "source": REGISTRATION_REPOSITORY, "path": CHECK_DIRECTORY, "id": "check-fixture",
            "version": "1.0", "digest": check, "enabled": false,
            "file_change_triggers": true,             "execution_points": ["check", "pre-push"],
        });
        let review_member = json!({
            "source": REGISTRATION_REPOSITORY, "path": REVIEW_DIRECTORY, "id": "review-fixture",
            "version": "2.3", "digest": review, "enabled": true,
            "execution_points": ["check"],
        });
        let triggered_member = json!({
            "source": REGISTRATION_REPOSITORY, "path": TRIGGER_DIRECTORY, "id": "triggered-fixture",
            "version": "1.1", "digest": triggered, "enabled": true,
            "file_change_triggers": true, "execution_points": ["check"],
        });
        assert_eq!(
            sets,
            json!({"commit": rules["commit"], "sets": [
                {"source": REGISTRATION_REPOSITORY, "path": ".please/rulesets/local", "id": "local",
                 "version": "3.1", "name": "Local checks", "description": "The local set",
                 "knowledge": knowledge, "members": [check_member],
                 "definition": {"id": "local", "name": "Local checks",
                                "description": "The local set", "run_at": ["check"],
                                "rules": [CHECK_DIRECTORY]}},
                {"source": REGISTRATION_REPOSITORY, "path": ".", "id": "shared",
                 "version": "1.4", "description": "Shared rules", "knowledge": knowledge,
                 "members": [review_member, shared_check_member, triggered_member],
                 "definition": {"id": "shared", "description": "Shared rules",
                                "run_at": ["check"],
                                "rules": [REVIEW_DIRECTORY,
                                          {"id": "./.please/rules/checks/check-fixture",
                                           "run_at": ["pre-push"]},
                                          CHECK_DIRECTORY, TRIGGER_DIRECTORY]}},
            ]})
        );
    }
}

#[test]
// @verifies REQ-0366, REQ-0367: a target-only project reports each ordered, authenticated outcome.
fn registers_targets_without_rules_and_rejects_invalid_receipts() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path();
    git(project, &["init", "--quiet"]);
    let config =
        format!("project = 'Fixture'\n[publish]\nrepository = '{REGISTRATION_REPOSITORY}'\n");
    support::write(project, ".please/config.toml", &config);
    support::commit_all(project);
    let listener = listen();
    let url = gateway_url(&listener);
    let invoke = || cli(project, &["register", "--gateway-url", &url], Some(KEY));
    assert_output(&invoke(), 0, "No rule directories to register.");
    assert_no_request(&listener);

    support::write(
        project,
        ".please/config.toml",
        &format!("{config}\n[[targets]]\nname = 'Prod'\n[[targets]]\nname = 'prod'\n"),
    );
    support::commit_all(project);
    let exchange = |status, reply: Value| {
        exchange_delivery(
            &listener,
            project,
            status,
            &["register"],
            "/v1/target-registrations",
            move |_| serde_json::to_vec(&reply).unwrap(),
        )
    };
    let created = json!({"name": "Prod", "outcome": "created"});
    let unchanged = json!({"name": "prod", "outcome": "unchanged"});
    let (output, body) = exchange(200, json!({"outcomes": [created, unchanged]}));
    assert_output(&output, 0, "created Prod\nunchanged prod");
    assert_eq!(
        body,
        json!({"targets": [{"name": "Prod"}, {"name": "prod"}]})
    );

    for outcomes in [
        json!([created]),
        json!([unchanged, created]),
        json!([created, {"name": "prod", "outcome": "conflict"}]),
        json!([created, {"name": KEY, "outcome": "unchanged"}]),
    ] {
        let (output, _) = exchange(200, json!({"outcomes": outcomes}));
        assert_output(
            &output,
            2,
            "registration gateway returned an invalid receipt",
        );
        assert_eq!(output.stdout, [] as [u8; 0]);
    }
    let (output, _) = exchange(400, json!(KEY));
    assert_output(
        &output,
        2,
        "registration gateway rejected the registration document",
    );
    drop(listener);
    assert_output(
        &mock_delivery(project, &["register"], &url),
        2,
        "could not reach the registration gateway",
    );
}

#[test]
// @verifies REQ-0366: invalid target declarations prevent even an otherwise valid rule batch.
fn rejects_invalid_targets_before_sending_any_batch() {
    let root = registration_fixture();
    let project = root.path();
    let path = project.join(".please/config.toml");
    let config = fs::read_to_string(&path).unwrap();
    let listener = listen();
    let url = gateway_url(&listener);
    for name in ["", "-prod", "prod east", "prod/edge", "é", &"a".repeat(65)] {
        fs::write(&path, format!("{config}\n[[targets]]\nname = '{name}'\n")).unwrap();
        let output = cli(project, &["register", "--gateway-url", &url], Some(KEY));
        assert_output(&output, 2, "targets[1].name");
        assert_no_request(&listener);
    }
    fs::write(
        &path,
        format!("{config}\n[[targets]]\nname = 'prod'\ndescription = ''\n"),
    )
    .unwrap();
    let output = cli(project, &["register", "--gateway-url", &url], Some(KEY));
    assert_output(&output, 2, "targets[1].description");
    assert_no_request(&listener);
}

#[test]
// @verifies REQ-0360: missing set inputs fail preparation even when rules could be registered.
fn rejects_missing_rule_set_version_and_knowledge_before_sending() {
    let listener = listen();
    let root = registration_fixture();
    let project = root.path();
    let url = gateway_url(&listener);
    let invoke = || cli(project, &["register", "--gateway-url", &url], Some(KEY));
    support::write(project, LOCAL_SET_PATH, LOCAL_SET);
    support::commit_all(project);
    assert_output(&invoke(), 2, "Rule Set local is missing version");
    assert_no_request(&listener);

    support::write(
        project,
        LOCAL_SET_PATH,
        &format!("{LOCAL_SET}version = '3.1'\n"),
    );
    support::commit_all(project);
    assert_output(
        &invoke(),
        2,
        "requires a committed ruleset.yaml: .please/rulesets/local/ruleset.yaml is missing",
    );
    assert_no_request(&listener);

    support::write(
        project,
        ".please/rulesets/local/ruleset.yaml",
        SET_KNOWLEDGE,
    );
    support::commit_all(project);
    support::write(
        project,
        ".please/rulesets/local/ruleset.yaml",
        "purpose: Uncommitted\n",
    );
    assert_output(&invoke(), 2, "ruleset.yaml differs from the current commit");
    assert_no_request(&listener);

    support::commit_all(project);
    support::write(
        project,
        LOCAL_SET_PATH,
        &format!("{LOCAL_SET}version = '3.1'\n# uncommitted\n"),
    );
    assert_output(
        &cli(project, &["register", "--dry-run"], None),
        2,
        "ruleset.toml differs from the current commit",
    );
}

#[test]
fn register_dry_run_help_names_the_current_commit() {
    let root = registration_fixture();
    let output = cli(root.path(), &["register", "--help"], None);
    assert_output(
        &output,
        0,
        "Validate the registrations of the current commit without sending them",
    );
}

#[test]
// @verifies REQ-0355, REQ-0356, REQ-0357, REQ-0376: explicitly send one committed batch with definitions and file manifests and process independent outcomes.
fn registers_committed_checks_and_reviews_and_reports_repeated_and_conflicting_versions() {
    let listener = listen();
    let root = registration_fixture();
    let project = root.path();
    let commit = support::command("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(project)
        .output()
        .unwrap();
    assert!(commit.status.success());
    let commit = String::from_utf8(commit.stdout)
        .unwrap()
        .trim_end()
        .to_owned();
    // An unrelated working change does not alter the registered content.
    support::write(project, "unrelated", "uncommitted\n");

    let check_digest = registration_digest(project, CHECK_DIRECTORY);
    let review_digest = registration_digest(project, REVIEW_DIRECTORY);
    let knowledge = json!({
        "purpose": "Fixture",
        "problem": "Fixture problem",
        "value": "Fixture value",
        "placement": "Fixture placement",
        "conditions": [{"statement": "Fixture condition", "rationale": "Fixture rationale"}]
    });
    let expected = json!({
        "commit": commit,
        "rules": [
            {"source": REGISTRATION_REPOSITORY, "path": CHECK_DIRECTORY, "id": "check-fixture",
             "version": "1.0", "kind": "check", "name": "Fixture check",
             "description": "Check", "knowledge": knowledge,
             "definition": {"id": "check-fixture", "version": "1.0", "name": "Fixture check",
                            "description": "Check", "enabled": false,
                            "check": {"command": "unused-check-command",
                                      "trigger": {"changed_files": ["src/**"]}}},
             "files": {}, "shared_files": {}},
            {"source": REGISTRATION_REPOSITORY, "path": REVIEW_DIRECTORY, "id": "review-fixture",
             "version": "2.3", "kind": "review", "description": "Review",
             "blocking": true, "prompt": PROMPT, "knowledge": knowledge,
             "definition": {"id": "review-fixture", "version": "2.3", "description": "Review",
                            "review": {"prompt": "prompt.md"}},
             "files": {"prompt.md": format!("sha256:{}", support::hex(&Sha256::digest(PROMPT)))},
             "shared_files": {}}
        ]
    });
    for state in ["created", "unchanged"] {
        let (output, body) = registration_exchange(
            &listener,
            project,
            200,
            json!({"outcomes": [
                {"outcome": state, "digest": check_digest},
                {"outcome": state, "digest": review_digest}
            ]}),
        );
        assert_output(&output, 0, &format!("{state} check-fixture 1.0"));
        assert_output(&output, 0, &format!("{state} review-fixture 2.3"));
        assert_eq!(body, expected);
    }

    support::write(
        project,
        &format!("{CHECK_DIRECTORY}/rule.toml"),
        &CHECK_RULE.replace("'Check'", "'Updated check'"),
    );
    support::commit_all(project);
    let changed = registration_digest(project, CHECK_DIRECTORY);
    assert_ne!(changed, check_digest);
    let (output, body) = registration_exchange(
        &listener,
        project,
        200,
        json!({"outcomes": [
            {"outcome": "conflict", "digest": changed},
            {"outcome": "unchanged", "digest": review_digest}
        ]}),
    );
    assert_ne!(body["commit"], expected["commit"]);
    assert_eq!(body["rules"][0]["description"], "Updated check");
    assert_eq!(body["rules"][1], expected["rules"][1]);
    assert_output(&output, 2, "content changed without a new version");
    assert_output(&output, 2, "unchanged review-fixture 2.3");
    assert!(!project.join(".please/reports").exists());
    assert!(!project.join(".git/hooks/pre-push").exists());
}

#[test]
// @verifies REQ-0356, REQ-0376: any missing metadata or dirty rule input, including a covered file, blocks the complete request.
fn rejects_missing_metadata_and_changes_before_sending() {
    let listener = listen();
    let url = gateway_url(&listener);
    let root = registration_fixture();
    let project = root.path();
    let invoke = || cli(project, &["register", "--gateway-url", &url], Some(KEY));
    support::write(
        project,
        &format!("{REVIEW_DIRECTORY}/prompt.md"),
        "Uncommitted prompt\n",
    );
    assert_output(&invoke(), 2, "prompt.md differs from the current commit");
    assert_no_request(&listener);
    support::write(project, &format!("{REVIEW_DIRECTORY}/prompt.md"), PROMPT);
    support::write(
        project,
        &format!("{REVIEW_DIRECTORY}/script.sh"),
        "untracked\n",
    );
    assert_output(&invoke(), 2, "script.sh differs from the current commit");
    assert_no_request(&listener);
    fs::remove_file(project.join(REVIEW_DIRECTORY).join("script.sh")).unwrap();

    support::write(
        project,
        &format!("{REVIEW_DIRECTORY}/rule.toml"),
        &REVIEW_RULE.replace("version = '2.3'\n", ""),
    );
    support::commit_all(project);
    assert_output(&invoke(), 2, "rule review-fixture is missing version");
    assert_no_request(&listener);
    support::write(
        project,
        &format!("{REVIEW_DIRECTORY}/rule.toml"),
        REVIEW_RULE,
    );
    fs::remove_file(project.join(REVIEW_DIRECTORY).join("rule.yaml")).unwrap();
    support::commit_all(project);
    assert_output(
        &invoke(),
        2,
        &format!("requires a committed rule.yaml: {REVIEW_DIRECTORY}/rule.yaml is missing"),
    );
    assert_no_request(&listener);
}

#[test]
// @verifies REQ-0355, REQ-0357: delivery failures and receipt failures are distinct and redact external data.
fn registration_errors_do_not_expose_credentials_or_follow_redirects() {
    let listener = listen();
    let root = registration_fixture();
    let project = root.path();
    let url = gateway_url(&listener);
    assert_output(&cli(project, &["register"], Some(KEY)), 2, "--gateway-url");
    let invalid = format!("{url}/{KEY}");
    assert_output(
        &cli(project, &["register", "--gateway-url", &invalid], Some(KEY)),
        2,
        "must be an HTTP or HTTPS origin",
    );
    assert_output(
        &cli(project, &["register", "--gateway-url", &url], None),
        2,
        "GitHub OIDC requires ACTIONS_ID_TOKEN_REQUEST_URL",
    );
    assert_no_request(&listener);
    for (status, message) in [
        (400, "rejected the registration document"),
        (401, "rejected the API credentials"),
        (202, "registration gateway error (HTTP 202)"),
        (307, "registration gateway error (HTTP 307)"),
    ] {
        let (output, _) = registration_exchange(&listener, project, status, json!(KEY));
        assert_output(&output, 2, message);
    }
    let review_digest = registration_digest(project, REVIEW_DIRECTORY);
    let (output, _) = registration_exchange(
        &listener,
        project,
        200,
        json!({"outcomes": [
            {"outcome": "created", "digest": KEY},
            {"outcome": "created", "digest": review_digest}
        ]}),
    );
    assert_output(&output, 2, "returned digest does not match");
    let (output, _) = registration_exchange(&listener, project, 200, json!({"outcomes": []}));
    assert_output(&output, 2, "returned an invalid receipt");

    drop(listener);
    assert_output(
        &mock_delivery(project, &["register"], &url),
        2,
        "could not reach the registration gateway",
    );
}

fn assert_kept(output: &Output, url: &str) {
    let text = [&output.stdout[..], &output.stderr[..]].concat();
    let text = String::from_utf8(text).unwrap();
    let line = "Attestation accepted. The gateway passes it on to the ledger later.";
    assert_eq!(text.matches(line).count(), 1, "{text}");
    assert!(!text.contains("Warning"), "{text}");
    assert!(!text.contains(url.trim_start_matches("http://")), "{text}");
}

fn assert_output(output: &Output, code: i32, message: &str) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for credential in [KEY, TOKEN] {
        assert!(!stdout.contains(credential) && !stderr.contains(credential));
    }
    assert!(
        stdout.contains(message) || stderr.contains(message),
        "{output:?}"
    );
}

#[test]
// @verifies REQ-0349: removed authentication settings identify the migration without exposing values.
fn rejects_removed_publish_credentials_with_migration_guidance() {
    let root = fixture(Some("fixture.example/owner/repo"));
    let project = root.path();
    let config = fs::read_to_string(project.join(".please/config.toml")).unwrap();
    let listener = listen();
    let url = gateway_url(&listener);
    for field in ["auth", "key_env"] {
        support::write(
            project,
            ".please/config.toml",
            &format!("{config}\n{field} = '{KEY}'\n"),
        );
        for command in [
            &["run", "--plan", "--at", "check"][..],
            &["publish", "--gateway-url", &url],
            &["register", "--gateway-url", &url],
            &[
                "record",
                "release",
                "--version",
                "v1",
                "--commit",
                &"ab".repeat(20),
                "--gateway-url",
                &url,
            ],
            &[
                "record",
                "deployment",
                "--target",
                "prod",
                "--repository",
                "fixture.example/owner/repo",
                "--version",
                "v1",
                "--gateway-url",
                &url,
            ],
        ] {
            let output = cli(project, command, None);
            assert_output(&output, 2, &format!("unknown field `{field}` in [publish]"));
            assert_output(&output, 2, "remove auth and key_env");
            assert_output(
                &output,
                2,
                "Automatic delivery uses PLEASE_GATEWAY_KEY and explicit commands use GitHub OIDC",
            );
        }
    }
    assert_no_request(&listener);
}

#[test]
// @verifies REQ-0345, REQ-0284: the destination is required at invocation and rejected in project settings.
fn requires_a_gateway_argument_and_rejects_a_configured_gateway() {
    let listener = listen();
    let url = gateway_url(&listener);
    let root = fixture(Some("fixture.example/owner/repo"));
    support::commit_all(root.path());
    run(root.path(), 0);

    assert_output(
        &cli(root.path(), &["publish"], Some(KEY)),
        2,
        "--gateway-url <URL>",
    );
    assert_no_request(&listener);

    let config_path = root.path().join(".please/config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(config_path, format!("{config}\ngateway_url = '{url}'\n")).unwrap();
    let plan = cli(root.path(), &["run", "--plan", "--at", "check"], None);
    assert_output(&plan, 2, "unknown field `gateway_url`");
    assert_output(&publish(root.path(), &url, Some(KEY)), 2, "UNKNOWN");
    assert_no_request(&listener);
}

#[test]
// @verifies REQ-0345: the gateway flag takes precedence over the environment.
fn publishes_with_environment_origin_and_flag_precedence() {
    let listener = listen();
    let root = fixture(Some("fixture.example/owner/repo"));
    support::commit_all(root.path());
    run(root.path(), 0);

    let url = gateway_url(&listener);
    let output = cli_command(root.path(), &["publish"])
        .env("PLEASE_GATEWAY_URL", &url)
        .output()
        .unwrap();
    assert_output(
        &output,
        2,
        "GitHub OIDC requires ACTIONS_ID_TOKEN_REQUEST_URL",
    );

    let output = cli_command(root.path(), &["publish", "--gateway-url", &url])
        .env("PLEASE_GATEWAY_URL", "invalid gateway")
        .output()
        .unwrap();
    assert_output(
        &output,
        2,
        "GitHub OIDC requires ACTIONS_ID_TOKEN_REQUEST_URL",
    );
    assert_no_request(&listener);
}

#[test]
// @verifies REQ-0370, REQ-0371, REQ-0346, REQ-0348, REQ-0162, REQ-0350: selected hook points deliver their own results and keep the key out of checks.
fn delivers_selected_hook_runs_and_allows_explicit_redelivery() {
    let listener = listen();
    let project = fixture(Some("Fixture.Example/Owner/Repo"));
    let root = project.path();
    let url = gateway_url(&listener);
    let config = fs::read_to_string(root.join(".please/config.toml")).unwrap();
    support::write(
        root,
        ".please/config.toml",
        &format!("{config}\nrun_at = ['pre-commit', 'commit-msg', 'pre-push']\n"),
    );
    support::check(
        root,
        "passing",
        &["pre-commit", "pre-push"],
        "test -z \"${PLEASE_GATEWAY_KEY+x}\"\n",
    );
    support::check(root, "failing", &["commit-msg"], "exit 1\n");
    fs::remove_dir_all(root.join(".please/rules/checks/always-ok")).unwrap();
    support::commit_all(root);
    assert!(cli(root, &["sync", "--yes"], None).status.success());

    for (point, expected_code, verdict, rule) in [
        ("pre-commit", 0, "PASS", "passing"),
        ("commit-msg", 1, "FAIL", "failing"),
        ("pre-push", 0, "PASS", "passing"),
    ] {
        let mut command = cli_command(root, &["run", "--at", point]);
        command
            .env("PLEASE_GATEWAY_URL", &url)
            .env("ACTIONS_ID_TOKEN_REQUEST_URL", "https://127.0.0.1:1/token")
            .env("PLEASE_AGENT", "fixture-agent")
            .env("PLEASE_CONTEXT", "linux-x86_64");
        let (output, document) =
            exchange_command(&listener, command, 201, "/v1/attestations", |_| vec![]);
        assert_output(&output, expected_code, verdict);
        assert_eq!(document["execution_points"], json!([point]));
        assert_eq!(document["repository"], "fixture.example/owner/repo");
        let saved_report = fs::read_to_string(root.join(format!(
            ".please/reports/{}.json",
            report::read(root).unwrap().number
        )))
        .unwrap();
        assert!(!saved_report.contains(KEY));
        assert_eq!(document["agent"], "fixture-agent");
        assert_eq!(document["context"], "linux-x86_64");
        assert_eq!(document["overall"], verdict);
        assert_eq!(
            document["results"],
            json!([{
                "id": rule, "kind": "check", "status": verdict,
                "rule": {"id": rule, "path": format!(".please/rules/checks/{rule}"), "source": "fixture.example/owner/repo"}
            }])
        );
        let saved = report::read(root).unwrap();
        assert!(saved.snapshot.head.is_some());
        if point == "pre-push" {
            assert_eq!(document["commit"], json!(saved.snapshot.head));
        } else {
            assert!(document.get("commit").is_none());
        }

        let mut kept = cli_command(root, &["run", "--at", point]);
        kept.env("PLEASE_GATEWAY_URL", &url)
            .env("PLEASE_AGENT", "fixture-agent")
            .env("PLEASE_CONTEXT", "linux-x86_64");
        let (output, _) = exchange_command(&listener, kept, 202, "/v1/attestations", |_| vec![]);
        assert_output(&output, expected_code, verdict);
        assert_kept(&output, &url);

        let (output, repeated) = exchange(&listener, root, 202);
        assert_output(&output, 0, "Attestation accepted");
        assert_kept(&output, &url);
        let mut expected = document;
        expected.as_object_mut().unwrap().remove("agent");
        expected.as_object_mut().unwrap().remove("context");
        assert_eq!(repeated, expected);
    }

    for invalid_agent in [String::new(), "é".repeat(257)] {
        let mut command = cli_command(root, &["run", "--at", "pre-push"]);
        command
            .env("PLEASE_GATEWAY_URL", &url)
            .env("PLEASE_AGENT", invalid_agent);
        let (output, document) =
            exchange_command(&listener, command, 201, "/v1/attestations", |_| vec![]);
        assert_output(&output, 0, "PASS");
        assert!(document.get("agent").is_none());
    }

    for invalid_context in [String::new(), "é".repeat(129)] {
        let mut command = cli_command(root, &["run", "--at", "pre-push"]);
        command
            .env("PLEASE_GATEWAY_URL", &url)
            .env("PLEASE_CONTEXT", invalid_context);
        let (output, document) =
            exchange_command(&listener, command, 201, "/v1/attestations", |_| vec![]);
        assert_output(&output, 0, "PASS");
        assert!(document.get("context").is_none());
    }

    let output = cli(root, &["run", "--at", "pre-commit"], None);
    assert_output(&output, 0, "Warning: could not deliver run attestation");
}

#[test]
// @verifies REQ-0304, REQ-0346, REQ-0372: actual Git hooks assign attempts locally, isolate worktrees and send no commit link.
fn assigns_hook_runs_to_the_next_commit_in_their_worktree() {
    const ATTEST: (u16, &str) = (201, "/v1/attestations");

    let listener = listen();
    let project = fixture(Some("Fixture.Example/Owner/Repo"));
    let root = project.path();
    let config = fs::read_to_string(root.join(".please/config.toml")).unwrap();
    support::write(
        root,
        ".please/config.toml",
        &format!("{config}\nrun_at = ['pre-commit', 'commit-msg']\n"),
    );
    support::check(root, "first", &["pre-commit"], "exit 0\n");
    support::check(root, "second", &["commit-msg"], "test ! -e block-commit\n");
    support::commit_all(root);
    let sync = cli(root, &["sync", "--yes"], None);
    assert!(sync.status.success(), "{sync:?}");
    for hook in ["post-commit", "post-merge", "post-rewrite"] {
        assert!(root.join(".git/hooks").join(hook).exists(), "{hook}");
    }

    let checkout = tempfile::tempdir().unwrap();
    let worktree = checkout.path().join("checkout");
    git(
        root,
        &["worktree", "add", "--detach", worktree.to_str().unwrap()],
    );

    let blocked = root.join("block-commit");
    fs::write(&blocked, "").unwrap();
    let (output, failed) = commit_with_gateway(&listener, root, true, &[ATTEST, ATTEST]);
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(failed[0]["overall"], "PASS");
    assert_eq!(failed[1]["overall"], "FAIL");
    fs::remove_file(blocked).unwrap();

    let (output, linked) = commit_with_gateway(&listener, &worktree, true, &[ATTEST, ATTEST]);
    assert_commit_runs(&output, root, &worktree, &linked);

    let (output, linked) = commit_with_gateway(&listener, root, true, &[ATTEST, ATTEST]);
    let attempts: Vec<_> = failed.into_iter().chain(linked).collect();
    assert_commit_runs(&output, root, root, &attempts);

    let (output, _) = commit_with_gateway(&listener, root, false, &[]);
    assert!(output.status.success(), "{output:?}");
    assert!(!root.join(".git/please-pending-runs").exists());
    support::write(
        root,
        ".please/config.toml",
        &format!("{config}\nrun_at = ['pre-push']\n"),
    );
    let sync = cli(root, &["sync", "--yes"], None);
    assert!(sync.status.success(), "{sync:?}");
    for hook in ["post-commit", "post-merge", "post-rewrite"] {
        assert!(!root.join(".git/hooks").join(hook).exists(), "{hook}");
    }
}

/// The attempts' run IDs are well-formed, distinct and assigned to the new commit in order.
fn assert_commit_runs(output: &Output, root: &Path, checkout: &Path, attempts: &[Value]) {
    assert!(output.status.success(), "{output:?}");
    let head = support::command("git")
        .current_dir(checkout)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success(), "{head:?}");
    let ids: Vec<_> = attempts
        .iter()
        .map(|attestation| {
            assert!(attestation.get("commit").is_none());
            let id = attestation["run_id"].as_str().unwrap();
            let groups: Vec<_> = id.split('-').collect();
            assert_eq!(
                groups.iter().map(|group| group.len()).collect::<Vec<_>>(),
                [8, 4, 4, 4, 12]
            );
            assert!(
                groups
                    .iter()
                    .all(|group| group.bytes().all(|byte| byte.is_ascii_hexdigit()))
            );
            assert!(groups[2].starts_with('4') && groups[3].starts_with(['8', '9', 'a', 'b']));
            id
        })
        .collect();
    assert_eq!(
        ids.iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        ids.len()
    );
    let assigned = fs::read_to_string(root.join(".git/please-commit-runs")).unwrap();
    let line = format!(
        "{} {}",
        String::from_utf8_lossy(&head.stdout).trim(),
        ids.join(" ")
    );
    assert!(assigned.lines().any(|entry| entry == line), "{assigned}");
}

#[test]
// @verifies REQ-0372: the pending runs keep the newest 100 in order, each with the HEAD it ran on.
fn bounds_the_pending_runs() {
    let project = fixture(Some("fixture.example/owner/repo"));
    let root = project.path();
    let path = root.join(".git/please-pending-runs");
    let ids: Vec<_> = (0..=100)
        .map(|index| format!("00000000-0000-4000-8000-{index:012x} -\n"))
        .collect();
    fs::write(&path, ids[..100].concat()).unwrap();
    let settings = config::PublishSettings {
        repository: None,
        run_at: vec!["commit-msg".into()],
        retry_seconds: 0,
    };
    let run_id = ids[100].split(' ').next().unwrap();
    reconciliation::track_run(root, Some(&settings), "pre-push", run_id).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), ids[..100].concat());
    reconciliation::track_run(root, Some(&settings), "commit-msg", run_id).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), ids[1..].concat());
}

#[test]
// @verifies REQ-0370, REQ-0371: opt-in, configuration errors and delivery failures are separate from run outcomes.
fn warns_on_failed_hook_delivery_and_rejects_non_hook_points() {
    let listener = listen();
    let project = fixture(Some("fixture.example/owner/repo"));
    let root = project.path();
    let url = gateway_url(&listener);
    let config = fs::read_to_string(root.join(".please/config.toml")).unwrap();
    support::check(root, "passing", &["pre-commit"], "exit 0\n");
    support::check(root, "failing", &["pre-push"], "exit 1\n");
    support::commit_all(root);
    assert!(cli(root, &["sync", "--yes"], None).status.success());
    let invoke = |point| {
        let mut command = cli_command(root, &["run", "--at", point]);
        command.env("PLEASE_GATEWAY_URL", &url);
        command
    };

    let output = invoke("pre-commit").env(KEY_NAME, KEY).output().unwrap();
    assert_output(&output, 0, "PASS");
    assert_no_request(&listener);

    support::write(
        root,
        ".please/config.toml",
        &format!("{config}\nrun_at = ['pre-push']\n"),
    );
    let output = invoke("pre-commit").env(KEY_NAME, KEY).output().unwrap();
    assert_output(&output, 0, "PASS");
    assert_no_request(&listener);

    let output = cli(root, &["run", "--at", "pre-push"], None);
    assert_output(&output, 1, "Warning: could not deliver run attestation");
    assert_output(&output, 1, "PLEASE_GATEWAY_URL");
    let output = invoke("pre-push").output().unwrap();
    assert_output(
        &output,
        1,
        "API key environment variable PLEASE_GATEWAY_KEY is unset",
    );
    assert_no_request(&listener);

    let (output, _) = exchange_command(
        &listener,
        invoke("pre-push"),
        429,
        "/v1/attestations",
        |_| vec![],
    );
    assert_output(&output, 1, "attestation gateway rate limit exceeded");

    for point in ["check", "release", "post-commit"] {
        support::write(
            root,
            ".please/config.toml",
            &format!("{config}\nrun_at = ['{point}']\n[execution_points]\ncustom = ['release']\n"),
        );
        let output = invoke("pre-push").env(KEY_NAME, KEY).output().unwrap();
        assert_output(
            &output,
            2,
            &format!("use please publish to deliver runs at {point:?}"),
        );
        assert_no_request(&listener);
    }

    // @verifies REQ-0345: neither the run, its saved report nor its details name an unreachable gateway (why:DEC-0076).
    support::write(
        root,
        ".please/config.toml",
        &format!("{config}\nrun_at = ['pre-push']\n"),
    );
    let port = listener.local_addr().unwrap().port().to_string();
    drop(listener);
    let run = invoke("pre-push")
        .env("PLEASE_GATEWAY_URL", format!("http://localhost:{port}"))
        .env(KEY_NAME, KEY)
        .output()
        .unwrap();
    assert_output(&run, 1, "the connection was refused");
    let details = cli(root, &["status", "--details"], None);
    let mut texts = vec![
        String::from_utf8([run.stdout, run.stderr].concat()).unwrap(),
        String::from_utf8([details.stdout, details.stderr].concat()).unwrap(),
    ];
    for entry in fs::read_dir(root.join(".please/reports")).unwrap() {
        let path = entry.unwrap().path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            texts.push(fs::read_to_string(path).unwrap());
        }
    }
    assert!(texts.len() > 2);
    for text in texts {
        assert!(!text.contains(&format!("localhost:{port}")), "{text}");
    }
}

#[test]
// @verifies REQ-0345: a misplaced address is not echoed by the argument parser (why:DEC-0076).
fn argument_errors_do_not_disclose_the_gateway_address() {
    let root = tempfile::tempdir().unwrap();
    let url = "https://gateway.example.invalid";
    let dry_run = format!("--dry-run={url}");
    for args in [["publish", url], ["register", &dry_run]] {
        let output = cli(root.path(), &args, None);
        assert_output(&output, 2, "[redacted URL]");
        assert!(!stderr_of(&output).contains("gateway.example.invalid"));
    }
}

#[test]
// @verifies REQ-0345: invalid destinations are rejected without showing their values or making requests.
fn rejects_invalid_gateway_origins_without_disclosing_the_url() {
    let listener = listen();
    let address = listener.local_addr().unwrap();
    let root = fixture(Some("fixture.example/owner/repo"));
    support::commit_all(root.path());
    run(root.path(), 0);

    for url in [
        format!("http://fixture-user:fixture-password@{address}"),
        format!("http://{address}/private-path"),
        format!("http://{address}/?private-query"),
        format!("http://{address}/#private-fragment"),
        format!("ftp://{address}"),
        "http://".to_string(),
        "http://gateway.example.invalid:65536".to_string(),
    ] {
        let output = publish(root.path(), &url, Some(KEY));
        assert_output(&output, 2, "--gateway-url must be an HTTP or HTTPS origin");
        for stream in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(stream);
            assert!(!text.contains(&url), "{output:?}");
            assert!(!text.contains("fixture-password"), "{output:?}");
        }
        assert_no_request(&listener);
    }
}

#[cfg(unix)]
#[test]
// @verifies REQ-0345, REQ-0346, REQ-0363: deliver the newest failed run with no Rule Set field when no sets were bound.
fn projects_newest_failed_report_and_preserves_saved_evidence() {
    let listener = listen();
    let root = fixture(Some("fixture.example/owner/repo"));
    git(
        root.path(),
        &[
            "remote",
            "add",
            "origin",
            "git@example.invalid:other/repo.git",
        ],
    );
    support::check(root.path(), "passing", &["check"], "exit 0\n");
    support::commit_all(root.path());
    assert_eq!(run(root.path(), 0).number, 1);

    support::check(
        root.path(),
        "failing",
        &["check"],
        "echo private-output\nexit 1\n",
    );
    support::configure_adapter(root.path());
    let review_path = support::review_path(root.path(), "advisory");
    support::write_fixture(
        review_path,
        "id = 'advisory'\ndescription = 'Fixture'\nenabled = true\nblocking = false\nrun_at = ['check']\n[review]\nprompt = 'prompt.md'\n"
    ).unwrap();
    let mut report = run(root.path(), 1);
    assert_eq!(report.number, 2);
    assert_eq!(report.overall, Status::Fail);
    let (output, document) = exchange(&listener, root.path(), 201);
    assert_output(&output, 0, "Attestation accepted");
    assert_eq!(
        document,
        json!({
            "schema_version": 2,
            "repository": "fixture.example/owner/repo",
            "commit": report.snapshot.head,
            "execution_points": ["check"],
            "overall": "FAIL",
            "results": [
                {"id": "failing", "kind": "check", "status": "FAIL", "rule": {
                    "source": "fixture.example/owner/repo", "path": ".please/rules/checks/failing", "id": "failing"
                }},
                {"id": "passing", "kind": "check", "status": "PASS", "rule": {
                    "source": "fixture.example/owner/repo", "path": ".please/rules/checks/passing", "id": "passing"
                }},
                {"id": "advisory", "kind": "review", "status": "NOT_RUN", "rule": {
                    "source": "fixture.example/owner/repo", "path": ".please/rules/reviews/advisory", "id": "advisory"
                }},
            ],
        })
    );

    // Model a retained report with outcomes that are cumbersome to trigger together.
    for rule in &mut report.plan.scheduled {
        rule.rule_metadata = None;
    }
    for result in &mut report.results {
        result.rule_metadata = None;
    }
    report.results[0].status = Status::Error;
    report.results[0].exit_code = Some(2);
    report.results[1].status = Status::Cancelled;
    report.results[2].status = Status::Error;
    report.results[2].explanation = Some("private-explanation".into());
    report.results[2].findings.push(report::Finding {
        message: "private-finding".into(),
        path: Some(".please/README.md".into()),
        line: None,
    });
    report.overall = report::overall(&report.results);
    let path = root.path().join(".please/reports/2.json");
    let saved = serde_json::to_vec(&report).unwrap();
    fs::write(&path, &saved).unwrap();
    for review_status in ["ERROR", "FAIL"] {
        let mut fixture: Value = serde_json::from_slice(&saved).unwrap();
        fixture["results"][2]["status"] = json!(review_status);
        let fixture = serde_json::to_vec(&fixture).unwrap();
        fs::write(&path, &fixture).unwrap();
        let (output, document) = exchange(&listener, root.path(), 201);
        assert_output(&output, 0, "Attestation accepted");
        assert_eq!(
            document,
            json!({
                "schema_version": 2,
                "repository": "fixture.example/owner/repo",
                "commit": report.snapshot.head,
                "execution_points": ["check"],
                "overall": "ERROR",
                "results": [
                    {"id": "failing", "kind": "check", "status": "ERROR"},
                    {"id": "passing", "kind": "check", "status": "NOT_RUN"},
                    {"id": "advisory", "kind": "review", "status": "WARN"},
                ],
            })
        );
        assert_eq!(fs::read(&path).unwrap(), fixture);
        assert_eq!(report::saved(root.path()).unwrap(), [1, 2]);
    }
}

const SELECTOR: &str = "https://Rules.example.invalid:8443/Owner/Rules.git";
const DIRECTORY: &str = "sets/core/checks/source-directory";

fn imported_remote() -> (TempDir, String) {
    let remote = tempfile::tempdir().unwrap();
    git(remote.path(), &["init", "--quiet", "--initial-branch=main"]);
    support::write(
        remote.path(),
        "sets/core/ruleset.toml",
        &format!(
            "id = 'core'\nversion = '3.4.5'\ndescription = 'Fixture'\nrules = ['{DIRECTORY}']\nrun_at = ['validate']\n"
        ),
    );
    support::write(
        remote.path(),
        &format!("{DIRECTORY}/rule.toml"),
        "id = 'imported'\nversion = '2.17'\ndescription = 'Fixture'\n[check]\ncommand = 'git --version'\n",
    );
    support::write(
        remote.path(),
        &format!("{DIRECTORY}/rule.yaml"),
        "purpose: 'Fixture'\n",
    );
    support::commit_all(remote.path());
    let digest = rule_digest::from_directory(
        RuleSource::Imported { git: SELECTOR },
        remote.path(),
        Path::new(DIRECTORY),
    )
    .unwrap()
    .unwrap();
    (remote, digest)
}

fn expected_results(items: &[report::Item], published: &Value) -> Vec<Value> {
    let mut expected_results = Vec::new();
    for item in items {
        let metadata = serde_json::to_value(item.rule_metadata.as_ref().unwrap()).unwrap();
        let mut result = json!({"id": item.id, "kind": "check", "status": "PASS"});
        match item.id.as_str() {
            "unversioned" | "no-knowledge" => {
                let identity = json!({
                    "source": "project.example.invalid/owner/project",
                    "path": format!(".please/rules/checks/{}", item.id),
                    "id": item.id,
                });
                let mut expected = identity.clone();
                if item.id == "no-knowledge" {
                    expected["version"] = json!("1.0");
                }
                assert_eq!(metadata, expected);
                result["rule"] = identity;
            }
            id => {
                assert!(
                    id.starts_with("git:") && id.ends_with(":sets/core:1:imported"),
                    "{id}"
                );
                if metadata["source"].is_null() {
                    assert_eq!(
                        metadata,
                        json!({"path": DIRECTORY, "id": "imported", "version": "2.17"})
                    );
                } else {
                    assert_eq!(metadata, *published);
                    result["rule"] = published.clone();
                }
            }
        }
        expected_results.push(result);
    }
    assert_eq!(expected_results.len(), 4);
    assert_eq!(
        expected_results
            .iter()
            .filter(|result| result["rule"] == *published)
            .count(),
        1
    );
    expected_results
}

#[cfg(unix)]
#[test]
// @verifies REQ-0354, REQ-0346, REQ-0363: publish saved rule metadata and versioned local and imported set bindings.
fn publishes_versioned_import_metadata_with_the_original_run_ids() {
    let root = fixture(None);
    let cache = tempfile::tempdir().unwrap();
    let config_home = tempfile::tempdir().unwrap();
    let (remote, digest) = imported_remote();

    let project = root.path();
    git(
        project,
        &[
            "remote",
            "add",
            "origin",
            "git@Project.example.invalid:Owner/Project.git",
        ],
    );
    support::check(project, "unversioned", &["verify"], "exit 0\n");
    support::write(
        project,
        LOCAL_SET_PATH,
        "id = 'local'\nversion = '1.2'\ndescription = 'Fixture'\nrun_at = ['pre-push']\nrules = [{ id = '.please/rules/checks/unversioned', run_at = ['verify'] }]\n",
    );
    support::write(
        project,
        ".please/rulesets/other/ruleset.toml",
        "id = 'other'\nversion = '1.0'\ndescription = 'Fixture'\nrun_at = ['pre-push']\nrules = ['.please/rules/checks/unversioned']\n",
    );
    support::write(
        project,
        ".please/rules/checks/no-knowledge/rule.toml",
        "id = 'no-knowledge'\nversion = '1.0'\ndescription = 'Fixture'\nrun_at = ['verify']\n[check]\ncommand = 'git --version'\n",
    );
    let file_selector = format!("file://{}", remote.path().display());
    let config_path = project.join(".please/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str("\n[execution_points]\ncustom = ['verify']\n");
    for selector in [SELECTOR, &file_selector] {
        support::trust_location(config_home.path(), selector);
        _ = writeln!(
            config,
            "\n[[imports]]\ngit = {selector:?}\npath = 'sets/core'\nref = 'main'\nexecution_points = {{ validate = 'verify' }}"
        );
    }
    fs::write(config_path, config).unwrap();
    support::commit_all(project);

    let invoke = |args: &[&str]| {
        cli_command(project, args)
            .env("XDG_CACHE_HOME", cache.path())
            .env("XDG_CONFIG_HOME", config_home.path())
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", format!("url.{file_selector}.insteadOf"))
            .env("GIT_CONFIG_VALUE_0", SELECTOR)
            .output()
            .unwrap()
    };
    let sync = invoke(&["sync", "--yes"]);
    assert!(sync.status.success(), "{sync:?}");
    let preview = invoke(&["run", "--at", "verify", "--plan", "--json"]);
    assert!(preview.status.success(), "{preview:?}");
    let plan: Value = serde_json::from_slice(&preview.stdout).unwrap();
    support::assert_plan_contract(&plan);
    let output = invoke(&["run", "--at", "verify"]);
    assert!(output.status.success(), "{output:?}");
    let mut saved = report::read(project).unwrap();
    assert_eq!(
        plan["scheduled"],
        serde_json::to_value(&saved.plan.scheduled).unwrap()
    );

    let published = json!({
        "source": "rules.example.invalid/Owner/Rules",
        "path": DIRECTORY,
        "id": "imported",
        "version": "2.17",
        "digest": digest,
    });
    let mut expected_results = expected_results(&saved.results, &published);
    saved.results.push(report::Item::simple(
        "please-tree-stability",
        "integrity",
        Status::Error,
        "Fixture integrity error".into(),
    ));
    saved.overall = Status::Error;
    expected_results.push(json!({
        "id": "please-tree-stability", "kind": "integrity", "status": "ERROR",
    }));
    let document = serde_json::to_value(&saved).unwrap();
    support::assert_report_contract(&document);
    fs::write(
        project.join(".please/reports/1.json"),
        serde_json::to_vec(&document).unwrap(),
    )
    .unwrap();

    let (output, attestation) = exchange(&listen(), project, 201);
    assert_output(&output, 0, "Attestation accepted");
    assert_eq!(
        attestation["repository"],
        "project.example.invalid/owner/project"
    );
    assert_eq!(attestation["results"], json!(expected_results));
    assert_eq!(
        attestation["rule_sets"],
        json!([
            {
                "source": "project.example.invalid/owner/project",
                "path": ".please/rulesets/local",
                "id": "local",
                "version": "1.2",
                "execution_points": ["verify"],
            },
            {
                "source": "rules.example.invalid/Owner/Rules",
                "path": "sets/core",
                "id": "core",
                "version": "3.4.5",
                "execution_points": ["verify"],
            },
        ])
    );
    let listener = listen();
    git(
        project,
        &[
            "remote",
            "set-url",
            "origin",
            "git@new.example.invalid:Owner/Project.git",
        ],
    );
    let output = publish(project, &gateway_url(&listener), Some(KEY));
    assert_output(&output, 2, "saved report has a different local rule source");
    assert_no_request(&listener);
}

#[test]
// @verifies REQ-0348: normalize the fetch URL for origin and refuse local or missing origins without an override.
fn derives_repository_from_multiple_git_remote_forms() {
    let listener = listen();
    let root = fixture(None);
    let url = gateway_url(&listener);
    let config_path = root.path().join(".please/config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(config_path, format!("{config}\nrun_at = ['pre-push']\n")).unwrap();
    support::commit_all(root.path());
    let output = cli(root.path(), &["sync", "--yes"], None);
    assert!(output.status.success(), "{output:?}");

    for (remote, identity) in [
        ("git@GitHub.COM:Owner/Repo.git", "github.com/owner/repo"),
        (
            "git@Example.COM:Owner/Änderung.git",
            "example.com/owner/änderung",
        ),
        (
            "ssh://git@github.com:2222/Owner/Repo.git/",
            "github.com/owner/repo",
        ),
        (
            "https://user:password@github.com:8443/Owner/Repo.git",
            "github.com/owner/repo",
        ),
        (
            "git://github.com:9418/Owner/Repo.git",
            "github.com/owner/repo",
        ),
        (
            "ssh://git@[2001:db8::1]:2222/Owner/Repo.git",
            "[2001:db8::1]/owner/repo",
        ),
        (
            "git@[2001:db8::1]:Owner/Repo.git",
            "[2001:db8::1]/owner/repo",
        ),
    ] {
        git(
            root.path(),
            &["config", "--local", "remote.origin.url", remote],
        );
        run(root.path(), 0);
        let (output, body) = exchange(&listener, root.path(), 201);
        assert_output(&output, 0, "Attestation accepted");
        assert_eq!(body["repository"], identity);
        let mut command = cli_command(root.path(), &["run", "--at", "pre-push"]);
        command.env("PLEASE_GATEWAY_URL", &url);
        let (output, body) =
            exchange_command(&listener, command, 201, "/v1/attestations", |_| vec![]);
        assert_output(&output, 0, "PASS");
        assert_eq!(body["repository"], identity);
    }
    for local in [
        "/tmp/repository.git",
        "file:///tmp/repository.git",
        "../repository.git",
        "C:/repository.git",
    ] {
        git(
            root.path(),
            &["config", "--local", "remote.origin.url", local],
        );
        assert_output(
            &publish(root.path(), &url, Some(KEY)),
            2,
            "cannot determine repository identity",
        );
        assert_no_request(&listener);
    }
    git(root.path(), &["remote", "remove", "origin"]);
    assert_output(
        &publish(root.path(), &url, Some(KEY)),
        2,
        "cannot determine repository identity",
    );
    assert_no_request(&listener);
}

#[test]
// @verifies REQ-0347, REQ-0358: saved HEAD, current files and workflow credentials precede any request.
fn rejects_unavailable_or_stale_evidence_and_credentials_before_delivery() {
    let listener = listen();
    let root = fixture(Some("fixture.example/owner/repo"));
    let url = gateway_url(&listener);
    let publish = |key| publish(root.path(), &url, key);
    assert_output(&publish(Some(KEY)), 2, "no saved report");
    run(root.path(), 0);
    assert_output(&publish(Some(KEY)), 2, "has no commit");
    support::commit_all(root.path());
    run(root.path(), 0);

    assert_output(
        &publish(None),
        2,
        "GitHub OIDC requires ACTIONS_ID_TOKEN_REQUEST_URL",
    );
    assert_output(
        &publish(Some(KEY)),
        2,
        "GitHub OIDC requires ACTIONS_ID_TOKEN_REQUEST_URL",
    );

    support::write(root.path(), "untracked.txt", "changed");
    assert_output(&cli(root.path(), &["status"], None), 1, "STALE");
    assert_output(&publish(Some(KEY)), 2, "STALE; run please run again");
    fs::remove_file(root.path().join("untracked.txt")).unwrap();

    support::commit_all(root.path());
    assert_output(&cli(root.path(), &["status"], None), 1, "STALE");
    assert_output(&publish(Some(KEY)), 2, "STALE; run please run again");

    support::write(root.path(), ".please/config.toml", "[invalid");
    assert_output(&cli(root.path(), &["status"], None), 2, "UNKNOWN");
    assert_output(&publish(Some(KEY)), 2, "UNKNOWN; run please run again");
    assert_no_request(&listener);
}

#[test]
// @verifies REQ-0350: distinguish delivery failures without echoing a credential or response body.
fn reports_delivery_failures_without_exposing_credentials() {
    let listener = listen();
    let root = fixture(Some("fixture.example/owner/repo"));
    support::commit_all(root.path());
    run(root.path(), 0);
    let path = root.path().join(".please/reports/1.json");
    let saved = fs::read(&path).unwrap();
    for (status, message) in [
        (401, "rejected the API credentials"),
        (403, "rejected the API credentials"),
        (429, "rate limit exceeded"),
        (400, "rejected the attestation document"),
        (413, "rejected the attestation document"),
        (408, "gateway error (HTTP 408)"),
        (502, "gateway error (HTTP 502)"),
        (503, "gateway error (HTTP 503)"),
        (504, "gateway error (HTTP 504)"),
        (307, "gateway error (HTTP 307)"),
    ] {
        let (output, _) = exchange(&listener, root.path(), status);
        assert_output(&output, 2, message);
        assert_eq!(fs::read(&path).unwrap(), saved);
    }
    let url = gateway_url(&listener);
    drop(listener);
    let output = mock_delivery(root.path(), &["publish"], &url);
    assert_output(&output, 2, "could not reach the attestation gateway");
    assert_eq!(fs::read(&path).unwrap(), saved);
}

const REQUEST_ID: &str = "0b9d6f2e-5c1a-4e7b-9a3d-8f1c2e4d6a70";

struct Command {
    root: TempDir,
    args: Vec<&'static str>,
    endpoint: &'static str,
    receipt: Value,
}

fn gateway_commands() -> Vec<Command> {
    let published = fixture(Some("fixture.example/owner/repo"));
    support::commit_all(published.path());
    run(published.path(), 0);
    let recorded = fixture(Some("fixture.example/owner/repo"));
    support::commit_all(recorded.path());
    vec![
        Command {
            root: published,
            args: vec!["publish"],
            endpoint: "/v1/attestations",
            receipt: json!({}),
        },
        Command {
            root: registration_fixture(),
            args: vec!["register"],
            endpoint: "/v1/rule-registrations",
            receipt: json!({"outcomes": []}),
        },
        Command {
            root: recorded,
            args: vec!["record", "release", "--version", "1.0"],
            endpoint: "/v1/facts/releases",
            receipt: json!({"outcome": "bogus"}),
        },
    ]
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
// @verifies REQ-0375: a valid reason and request ID end the diagnostic of every gateway command; other header values are ignored.
fn diagnostics_end_with_the_gateway_reason_and_request_id() {
    let listener = listen();
    let long_reason: &'static str =
        Box::leak(format!("X-Reason: a{}\r\n", "b".repeat(64)).into_boxed_str());
    let hostile_value: &'static str = Box::leak(
        format!(
            "X-Reason: http://evil.example/{KEY}\r\nX-Request-Id: {}\r\n",
            "9".repeat(5000)
        )
        .into_boxed_str(),
    );
    let cases: [(u16, &'static str, String); 10] = [
        (
            403,
            "X-Reason: key_revoked\r\nX-Request-Id: 0b9d6f2e-5c1a-4e7b-9a3d-8f1c2e4d6a70\r\n",
            format!(" (reason=key_revoked request_id={REQUEST_ID})"),
        ),
        (
            403,
            "X-Reason: key_revoked\r\n",
            " (reason=key_revoked)".into(),
        ),
        (
            401,
            "X-Request-Id: 0B9D6F2E-5C1A-4E7B-9A3D-8F1C2E4D6A70\r\n",
            " (reason=unauthorized request_id=0B9D6F2E-5C1A-4E7B-9A3D-8F1C2E4D6A70)".into(),
        ),
        (
            403,
            "X-Reason: Key-Revoked\r\n",
            " (reason=gateway_rejected)".into(),
        ),
        (
            403,
            "X-Reason: 1key\r\n",
            " (reason=gateway_rejected)".into(),
        ),
        (
            403,
            "X-Reason: one\r\nX-Reason: two\r\n",
            " (reason=gateway_rejected)".into(),
        ),
        (403, long_reason, " (reason=gateway_rejected)".into()),
        (
            503,
            "X-Request-Id: 0b9d6f2e-5c1a-4e7b-9a3d-8f1c2e4d6a70\r\nX-Request-Id: 0b9d6f2e-5c1a-4e7b-9a3d-8f1c2e4d6a70\r\n",
            " (reason=gateway_error)".into(),
        ),
        (
            503,
            "X-Request-Id: not-a-uuid\r\n",
            " (reason=gateway_error)".into(),
        ),
        (503, hostile_value, " (reason=gateway_error)".into()),
    ];
    for command in gateway_commands() {
        for (status, headers, suffix) in &cases {
            let (output, _) = exchange_delivery_with_headers(
                &listener,
                command.root.path(),
                *status,
                headers,
                &command.args,
                command.endpoint,
                |_| vec![],
            );
            let stderr = stderr_of(&output);
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            assert!(
                stderr.trim_end().ends_with(suffix),
                "{} {stderr}",
                command.endpoint
            );
            for forbidden in ["evil.example", "99999", KEY, TOKEN] {
                assert!(!stderr.contains(forbidden), "{stderr}");
            }
        }
    }
}

#[test]
// @verifies REQ-0375: without a valid header the CLI classifies by status, invalid receipt or transport failure.
fn diagnostics_fall_back_to_the_codes_of_the_cli() {
    let listener = listen();
    for command in gateway_commands() {
        for (status, code) in [
            (401, "unauthorized"),
            (400, "gateway_rejected"),
            (429, "gateway_rejected"),
            (502, "gateway_error"),
        ] {
            let (output, _) = exchange_delivery(
                &listener,
                command.root.path(),
                status,
                &command.args,
                command.endpoint,
                |_| vec![],
            );
            let stderr = stderr_of(&output);
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            assert!(
                stderr.trim_end().ends_with(&format!(" (reason={code})")),
                "{stderr}"
            );
            assert!(!stderr.contains("request_id"), "{stderr}");
        }
        if command.args[0] != "publish" {
            let receipt = command.receipt.clone();
            let (output, _) = exchange_delivery_with_headers(
                &listener,
                command.root.path(),
                if command.args[0] == "record" {
                    201
                } else {
                    200
                },
                "X-Request-Id: 0b9d6f2e-5c1a-4e7b-9a3d-8f1c2e4d6a70\r\n",
                &command.args,
                command.endpoint,
                move |_| serde_json::to_vec(&receipt).unwrap(),
            );
            let stderr = stderr_of(&output);
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            assert!(
                stderr.contains("invalid receipt")
                    && stderr.trim_end().ends_with(&format!(
                        " (reason=invalid_receipt request_id={REQUEST_ID})"
                    )),
                "{stderr}"
            );
        }
    }
    let port = listener.local_addr().unwrap().port().to_string();
    let url = format!("http://localhost:{port}");
    drop(listener);
    // @verifies REQ-0345, REQ-0355, REQ-0365, REQ-0369: a failed connection never discloses the gateway address (why:DEC-0076).
    for command in gateway_commands() {
        let output = mock_delivery(command.root.path(), &command.args, &url);
        let stderr = stderr_of(&output);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(
            stderr
                .trim_end()
                .ends_with(": the connection was refused (reason=gateway_unreachable)"),
            "{stderr}"
        );
        assert!(
            !stderr.contains("request_id")
                && !stderr.contains("localhost")
                && !stderr.contains(&port),
            "{stderr}"
        );
    }
}

#[test]
// @verifies REQ-0377: registration fails for an undeclared `@source/` reference and covers declared shared paths.
fn registration_requires_declared_shared_paths_for_source_references() {
    let root = registration_fixture();
    let project = root.path();
    let rule = format!("{CHECK_DIRECTORY}/rule.toml");
    let referencing = CHECK_RULE.replace("unused-check-command", "@source/lib/util.sh");
    let dry_run = || cli(project, &["register", "--dry-run"], None);
    support::write(project, "lib/util.sh", "util\n");
    support::write(project, &rule, &referencing);
    support::commit_all(project);
    let output = dry_run();
    assert_output(&output, 2, "argument \"@source/lib/util.sh\" lies outside");
    assert_output(&output, 2, "rule check-fixture");

    support::write(
        project,
        &rule,
        &format!("shared_paths = ['lib']\n{referencing}"),
    );
    support::commit_all(project);
    assert_output(&dry_run(), 0, "Registration documents of commit ");

    support::write(project, "lib/util.sh", "changed\n");
    assert_output(&dry_run(), 2, "lib/util.sh differs from the current commit");
}

#[test]
fn format_two_registration_preserves_digest_inputs() {
    // @verifies REQ-0192, REQ-0352, REQ-0360
    let root = tempfile::tempdir().unwrap();
    let project = root.path();
    git(project, &["init", "--quiet"]);
    support::write(
        project,
        ".please/config.toml",
        &format!(
            "kind = 'please-behave/project'\nformat = 2\nproject = 'Fixture'\n[publish]\nrepository = '{REGISTRATION_REPOSITORY}'\n"
        ),
    );
    let rule = ".please/rules/checks/check-fixture";
    support::write(
        project,
        &format!("{rule}/rule.toml"),
        &format!("kind = 'please-behave/rule'\nformat = 2\n{CHECK_RULE}"),
    );
    support::write(project, &format!("{rule}/rule.yaml"), KNOWLEDGE);
    let definition = format!(
        "id = 'quality'\nversion = '1.0'\ndescription = 'Fixture'\nrun_at = ['check']\nrules = ['{rule}']\n"
    );
    let header = "kind = 'please-behave/rule-set'\nformat = 2\n";
    support::write(
        project,
        ".please/rulesets/quality/ruleset.toml",
        &format!("{header}{definition}"),
    );
    support::write(
        project,
        ".please/rulesets/quality/ruleset.yaml",
        SET_KNOWLEDGE,
    );
    support::write(project, "catalog/ruleset.yaml", SET_KNOWLEDGE);

    let exchange = |header: &str| {
        support::write(
            project,
            "catalog/ruleset.toml",
            &format!("{header}{definition}"),
        );
        support::commit_all(project);
        let listener = listen();
        let server = listener.try_clone().unwrap();
        let digest = registration_digest(project, rule);
        let worker = thread::spawn(move || {
            let rule_body = answer_delivery(&server, 200, "/v1/rule-registrations", TOKEN, |_| {
                serde_json::to_vec(&json!({"outcomes": [{"outcome": "created", "digest": digest}]}))
                    .unwrap()
            });
            let sets_body =
                answer_delivery(&server, 200, "/v1/rule-set-registrations", TOKEN, |_| {
                    let digest = format!("v2:sha256:{}", "a".repeat(64));
                    serde_json::to_vec(&json!({"outcomes": [
                        {"outcome": "created", "digest": digest},
                        {"outcome": "created", "digest": digest},
                    ]}))
                    .unwrap()
                });
            (rule_body, sets_body)
        });
        let output = mock_delivery(project, &["register"], &gateway_url(&listener));
        assert_output(&output, 0, "created Rule Set quality");
        worker.join().unwrap()
    };

    let (rules, sets) = exchange("");
    let (_, versioned_sets) = exchange(header);
    let definition = &rules["rules"][0]["definition"];
    assert!(definition.get("format").is_none() && definition.get("kind").is_none());
    assert_eq!(sets["sets"], versioned_sets["sets"]);
    let local = &sets["sets"][0];
    assert_eq!(local["path"], ".please/rulesets/quality");
    assert_eq!(local["members"][0]["path"], rule);
    assert_eq!(local["definition"], sets["sets"][1]["definition"]);
    assert!(local["definition"].get("format").is_none());
    assert!(local["definition"].get("kind").is_none());
}

#[test]
// @verifies REQ-0346: a duration within 0 to 86,400,000 ms is published per result, one outside is omitted.
fn publishes_result_durations_within_the_gateway_bound() {
    let root = fixture(Some("fixture.example/owner/repo"));
    git(
        root.path(),
        &[
            "remote",
            "add",
            "origin",
            "git@example.invalid:other/repo.git",
        ],
    );
    let durations = [0, 1234, 86_400_000, 86_400_001];
    for index in 0..durations.len() {
        support::check(
            root.path(),
            &format!("rule-{index}"),
            &["check"],
            "exit 0\n",
        );
    }
    support::commit_all(root.path());
    let mut report = run(root.path(), 0);
    for (item, duration_ms) in report.results.iter_mut().zip(durations) {
        item.duration_ms = duration_ms;
    }
    let path = root
        .path()
        .join(format!(".please/reports/{}.json", report.number));
    fs::write(&path, serde_json::to_vec(&report).unwrap()).unwrap();
    let captured = std::sync::Arc::new(std::sync::Mutex::new(Value::Null));
    let sink = captured.clone();
    let (output, _) = exchange_delivery(
        &listen(),
        root.path(),
        201,
        &["publish"],
        "/v1/attestations",
        move |document| {
            *sink.lock().unwrap() = document.clone();
            KEY.as_bytes().to_vec()
        },
    );
    assert_output(&output, 0, "Attestation accepted");
    let published = captured.lock().unwrap().clone();
    let durations: Vec<Value> = published["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| result.get("duration_ms").cloned().unwrap_or(Value::Null))
        .collect();
    assert_eq!(
        durations,
        [json!(0), json!(1234), json!(86_400_000), Value::Null]
    );
}

enum Answer {
    Status(u16, &'static str),
    None,
}

/// Answers one request after the other and returns the requests in order.
fn answer_all(server: TcpListener, answers: Vec<Answer>) -> thread::JoinHandle<Vec<String>> {
    server.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        answers
            .into_iter()
            .map(|answer| {
                let mut stream = loop {
                    if let Ok((stream, _)) = server.accept() {
                        break stream;
                    }
                    assert!(std::time::Instant::now() < deadline, "no request");
                    thread::sleep(Duration::from_millis(5));
                };
                stream.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(&mut stream);
                let (mut head, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                if let Answer::Status(status, headers) = answer {
                    write!(
                        stream,
                        "HTTP/1.1 {status} Test\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                }
                format!("{head}\n{}", String::from_utf8(body).unwrap())
            })
            .collect()
    })
}

const GATEWAY_REQUEST_ID: &str = "X-Request-Id: 00000000-0000-4000-8000-000000000001\r\n";
const REPETITION_NOTICE: &str =
    "The gateway did not take the delivery. Trying again for up to 20 s.";

fn repeating_fixture(retry_seconds: Option<u32>) -> TempDir {
    let project = fixture(Some("fixture.example/owner/repo"));
    let path = project.path().join(".please/config.toml");
    let mut config = fs::read_to_string(&path).unwrap() + "run_at = ['pre-push']\n";
    if let Some(seconds) = retry_seconds {
        writeln!(config, "retry_seconds = {seconds}").unwrap();
    }
    fs::write(path, config).unwrap();
    support::check(project.path(), "passing", &["pre-push"], "exit 0\n");
    support::commit_all(project.path());
    assert!(
        cli(project.path(), &["sync", "--yes"], None)
            .status
            .success()
    );
    project
}

fn pre_push_run(root: &Path, url: &str) -> std::process::Command {
    let mut command = cli_command(root, &["run", "--at", "pre-push"]);
    command
        .env("PLEASE_GATEWAY_URL", url)
        .env(KEY_NAME, KEY)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    command
}

#[test]
// @verifies REQ-0384, REQ-0371: a run repeats its delivery until a gateway takes it, also behind a proxy.
fn repeats_a_run_that_no_gateway_took() {
    let project = repeating_fixture(Some(20));
    let listener = listen();
    let url = gateway_url(&listener);
    let server = answer_all(
        listener,
        vec![
            Answer::Status(502, ""),
            Answer::Status(404, ""),
            Answer::Status(503, GATEWAY_REQUEST_ID),
            Answer::Status(201, GATEWAY_REQUEST_ID),
        ],
    );
    let output = pre_push_run(project.path(), &url).output().unwrap();
    let requests = server.join().unwrap();
    assert!(requests.iter().all(|request| *request == requests[0]));
    let errors = String::from_utf8(output.stderr).unwrap();
    assert_eq!(errors.matches(REPETITION_NOTICE).count(), 1, "{errors}");
    assert!(!errors.contains("Warning"), "{errors}");
    assert!(output.status.success());
}

#[test]
// @verifies REQ-0384: a run reaches a gateway that starts to listen again.
fn repeats_a_run_while_the_connection_is_refused() {
    let project = repeating_fixture(Some(20));
    let listener = listen();
    let (address, url) = (listener.local_addr().unwrap(), gateway_url(&listener));
    drop(listener);
    let mut run = pre_push_run(project.path(), &url).spawn().unwrap();
    let mut errors = BufReader::new(run.stderr.take().unwrap()).lines();
    assert!(errors.any(|line| line.unwrap().contains(REPETITION_NOTICE)));
    let server = answer_all(
        TcpListener::bind(address).unwrap(),
        vec![Answer::Status(202, GATEWAY_REQUEST_ID)],
    );
    let rest: Vec<String> = errors.map(Result::unwrap).collect();
    assert!(run.wait().unwrap().success());
    assert_eq!(server.join().unwrap().len(), 1);
    assert_eq!(
        rest,
        ["Attestation accepted. The gateway passes it on to the ledger later."]
    );
}

#[test]
// @verifies REQ-0384: a run is sent once without the setting, when it may have arrived and when a gateway answered.
fn sends_a_run_once_when_it_may_not_be_repeated() {
    for (retry_seconds, answer, warning) in [
        (None, Answer::Status(503, ""), "HTTP 503"),
        (Some(0), Answer::Status(503, ""), "HTTP 503"),
        (Some(20), Answer::None, "the connection broke"),
        (Some(20), Answer::Status(504, ""), "HTTP 504"),
        (
            Some(20),
            Answer::Status(502, GATEWAY_REQUEST_ID),
            "HTTP 502",
        ),
        (Some(20), Answer::Status(429, ""), "rate limit"),
    ] {
        let project = repeating_fixture(retry_seconds);
        let listener = listen();
        let url = gateway_url(&listener);
        let server = answer_all(listener, vec![answer]);
        let output = pre_push_run(project.path(), &url).output().unwrap();
        server.join().unwrap();
        assert_output(&output, 0, warning);
        let errors = String::from_utf8(output.stderr).unwrap();
        assert!(!errors.contains("Trying again"), "{errors}");
    }
}

#[test]
// @verifies REQ-0384: when the time ends, the last failure warns and keeps the exit status of the run.
fn stops_repeating_when_the_configured_time_ends() {
    let project = repeating_fixture(Some(1));
    let listener = listen();
    let url = gateway_url(&listener);
    drop(listener);
    let output = pre_push_run(project.path(), &url).output().unwrap();
    assert_output(&output, 0, "Trying again for up to 1 s.");
    assert_output(&output, 0, "the connection was refused");
}

#[test]
// @verifies REQ-0384: a fact is also repeated when its answer is missing.
fn repeats_a_release_without_an_answer() {
    let project = repeating_fixture(Some(20));
    let listener = listen();
    let url = gateway_url(&listener);
    let server = answer_all(
        listener,
        vec![
            Answer::None,
            Answer::Status(504, GATEWAY_REQUEST_ID),
            Answer::Status(400, GATEWAY_REQUEST_ID),
        ],
    );
    let output = mock_delivery(
        project.path(),
        &["record", "release", "--version", "1.0.0"],
        &url,
    );
    let requests = server.join().unwrap();
    assert!(requests.iter().all(|request| *request == requests[0]));
    assert_output(&output, 2, "rejected the release document");
}

#[test]
// @verifies REQ-0384: the time stays within the validity of an OIDC token.
fn rejects_a_repetition_time_out_of_bounds() {
    let project = fixture(None);
    let path = project.path().join(".please/config.toml");
    let config = fs::read_to_string(&path).unwrap();
    fs::write(path, format!("{config}retry_seconds = 241\n")).unwrap();
    assert_output(
        &cli(project.path(), &["run", "--at", "check"], None),
        2,
        "publish.retry_seconds must be between 0 and 240",
    );
}

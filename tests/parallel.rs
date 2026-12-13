//! CHK-001: bounded parallel checks retain report, snapshot and review contracts.
mod support;
use clap::Parser;
use please::{
    adapter::{Adapter, Request},
    cli::{Cli, Words},
    config, planner,
    report::{self, Status},
};
use std::fs;
use tempfile::TempDir;
struct Never;
impl Adapter for Never {
    fn review(&self, _: &Request<'_>) -> anyhow::Result<String> {
        panic!("unexpected review");
    }
}
fn project() -> TempDir {
    let root = tempfile::tempdir().unwrap();
    assert!(
        support::command("git")
            .args(["init", "--quiet"])
            .current_dir(root.path())
            .status()
            .unwrap()
            .success()
    );
    support::init_fixture(root.path());
    support::commit_all(root.path());
    support::configure_adapter(root.path());
    root
}
fn verify(root: &TempDir) -> report::Report {
    please::verify_project_at(
        config::load(root.path()).unwrap(),
        &Never,
        please::VerificationMode::AllRules,
        Some("check"),
        &mut |_| {},
    )
    .unwrap()
}
#[test]
fn defaults_overrides_validation_and_semantic_identity() {
    // @verifies REQ-0030, REQ-0032, REQ-0033: the limit is a positive integer that never changes plan identity; invalid resource names are rejected.
    let root = project();
    let mut loaded = config::load(root.path()).unwrap();
    assert_eq!(loaded.config.execution.max_parallel.get(), 4);
    let before = planner::build(&loaded, Some("check"), false)
        .unwrap()
        .plan
        .plan_id;
    loaded.config.execution.max_parallel = 1.try_into().unwrap();
    assert_eq!(
        planner::build(&loaded, Some("check"), false)
            .unwrap()
            .plan
            .plan_id,
        before
    );
    let config_path = root.path().join(".please/config.toml");
    let text = fs::read_to_string(&config_path).unwrap();
    fs::write(
        &config_path,
        text.replace("max_parallel = 4", "max_parallel = 8"),
    )
    .unwrap();
    assert_eq!(
        planner::build(&config::load(root.path()).unwrap(), Some("check"), false)
            .unwrap()
            .plan
            .plan_id,
        before
    );
    for value in ["0", "-1", "1.5", "'four'", "184467440737095516160"] {
        support::write(
            root.path(),
            ".please/config.toml",
            &format!("project = 'Example'\n[execution]\nmax_parallel = {value}\n"),
        );
        assert!(config::load(root.path()).is_err(), "accepted {value}");
    }
    support::write(
        root.path(),
        ".please/config.toml",
        "project = 'Example'\n[execution]\nmax_parallel = 2\n",
    );
    assert_eq!(
        config::load(root.path())
            .unwrap()
            .config
            .execution
            .max_parallel
            .get(),
        2
    );
    for value in ["0", "-1", "1.5", "184467440737095516160"] {
        assert!(Cli::try_parse_from(["please", "run", "--max-parallel", value]).is_err());
    }
    let cli =
        Cli::try_parse_from(["please", "run", "--at", "check", "--max-parallel", "6"]).unwrap();
    assert!(matches!(cli.command, Words::Run { max_parallel: Some(n), .. } if n.get() == 6));
    for resource in ["", " leading", "trailing ", "two\nlines", "escape\u{1b}"] {
        support::check(root.path(), "invalid", &["check"], "exit 0");
        let path = root.path().join(".please/rules/checks/invalid/rule.toml");
        let text = fs::read_to_string(&path)
            .unwrap()
            .replace("enabled = true", "enabled = false");
        fs::write(
            path,
            format!(
                "{text}resource = {}\n",
                serde_json::to_string(resource).unwrap()
            ),
        )
        .unwrap();
        assert!(
            config::load(root.path()).is_err(),
            "accepted resource {resource:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn independent_processes_overlap_and_captures_remain_attributed() {
    // @verifies REQ-0028, REQ-0029: checks run concurrently by default and their output stays available in saved details.
    let root = project();
    let signals = tempfile::tempdir().unwrap();
    for (id, other) in [("a", "b"), ("b", "a")] {
        support::check(
            root.path(),
            id,
            &["check"],
            &format!(
                "touch '{dir}/{id}'\ni=0\nwhile [ ! -f '{dir}/{other}' ]; do i=$((i+1)); [ $i -lt 500 ] || exit 2; sleep 0.01; done\nprintf '{id} stdout'\nprintf '{id} stderr' >&2\n",
                dir = signals.path().display()
            ),
        );
    }
    let report = verify(&root);
    assert_eq!(report.overall, Status::Pass);
    assert_eq!(
        report
            .results
            .iter()
            .map(|i| i.id.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    for item in &report.results {
        assert_eq!(
            item.stdout.as_ref().unwrap().text,
            format!("{} stdout", item.id)
        );
        assert_eq!(
            item.stderr.as_ref().unwrap().text,
            format!("{} stderr", item.id)
        );
    }
    let saved = report::read(root.path()).unwrap();
    assert_eq!(saved.schema_version, 2);
    assert_eq!(saved.plan.plan_schema_version, 2);
    assert!(please::terminal::render_details(&saved, false).contains("b stderr"));
    // A CLI override wins over a configured serial limit, and leaves it untouched.
    let config_path = root.path().join(".please/config.toml");
    let text = fs::read_to_string(&config_path)
        .unwrap()
        .replace("max_parallel = 4", "max_parallel = 1");
    fs::write(&config_path, &text).unwrap();
    for id in ["a", "b"] {
        fs::remove_file(signals.path().join(id)).unwrap();
    }
    let output = support::command(env!("CARGO_BIN_EXE_please"))
        .env("PLEASE_CHANGE_BASE", "HEAD")
        .args(["run", "--at", "check", "--max-parallel", "2"])
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read_to_string(config_path).unwrap(), text);
}

#[cfg(unix)]
#[test]
fn failures_timeouts_and_spawn_errors_release_resources() {
    // @verifies REQ-0025, REQ-0037: failing, timed out and unstartable checks release their resource.
    for script in ["exit 1", "exit 2", "sleep 30"] {
        let root = project();
        support::check(root.path(), "a", &["check"], script);
        support::check(root.path(), "b", &["check"], "printf recovered");
        for id in ["a", "b"] {
            let path = root
                .path()
                .join(format!(".please/rules/checks/{id}/rule.toml"));
            let text = fs::read_to_string(&path)
                .unwrap()
                .replace("timeout_seconds = 10", "timeout_seconds = 1");
            fs::write(path, format!("{text}resource = 'shared'\n")).unwrap();
        }
        let report = verify(&root);
        assert_ne!(report.results[0].status, Status::Pass);
        assert_eq!(report.results[1].status, Status::Pass);
        let path = root.path().join(".please/rules/checks/a/rule.toml");
        fs::write(
            &path,
            fs::read_to_string(&path)
                .unwrap()
                .replace("sh @rule/entrypoint", "please-missing-executable"),
        )
        .unwrap();
        let report = verify(&root);
        assert_eq!(report.results[0].status, Status::Error);
        assert_eq!(report.results[1].status, Status::Pass);
    }
}

#[cfg(unix)]
#[test]
fn cli_override_controls_serial_execution() {
    // @verifies REQ-0090: an invocation overrides a project concurrency limit of four with one.
    let root = project();
    let signals = tempfile::tempdir().unwrap();
    support::write(
        root.path(),
        ".please/config.toml",
        "project = 'Example'\n[execution]\nmax_parallel = 4\n",
    );
    support::check(
        root.path(),
        "a",
        &["check"],
        &format!("touch '{}/finished'", signals.path().display()),
    );
    support::check(
        root.path(),
        "b",
        &["check"],
        &format!("test -f '{}/finished'", signals.path().display()),
    );
    let output = support::command(env!("CARGO_BIN_EXE_please"))
        .env("PLEASE_CHANGE_BASE", "HEAD")
        .args(["run", "--at", "check", "--max-parallel", "1"])
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn a_limit_of_one_never_overlaps_checks_and_a_higher_limit_does() {
    // @verifies REQ-0030: the configured limit bounds concurrency; one runs checks serially.
    let signals = tempfile::tempdir().unwrap();
    let dir = signals.path().display();
    let script = format!("mkdir '{dir}/lock' || exit 1\nsleep 0.3\nrmdir '{dir}/lock'");
    for (limit, expected) in [(1, Status::Pass), (2, Status::Fail)] {
        let root = project();
        support::write(
            root.path(),
            ".please/config.toml",
            &format!("project = 'Example'\n[execution]\nmax_parallel = {limit}\n"),
        );
        support::check(root.path(), "a", &["check"], &script);
        support::check(root.path(), "b", &["check"], &script);
        assert_eq!(verify(&root).overall, expected, "limit {limit}");
        let _ = fs::remove_dir(signals.path().join("lock"));
    }
}

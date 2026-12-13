//! Invocation-only fail-fast retains complete results and explicit `NOT_RUN` entries.
#![cfg(unix)]
mod support;
use please::{
    Progress, VerificationMode,
    adapter::{Adapter, Request},
    config,
    report::{self, Status},
};
use std::fmt::Write as _;
use std::{fs, path::Path, sync::Mutex};
use tempfile::TempDir;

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
    support::write(root.path(), "evidence", "Test evidence\n");
    root
}

fn review(root: &Path, id: &str, adapter: &str, blocking: bool) {
    let rule = support::review_path(root, id);
    support::write_fixture(rule, format!("id = {id:?}\ndescription = 'Test review'\nblocking = {blocking}\nrun_at = ['check']\n[review]\nprompt = 'prompt.md'\nadapter = {adapter:?}\n")).unwrap();
    support::write(
        root,
        &format!(".please/adapters/{adapter}/adapter.toml"),
        "command = 'dummy-adapter'\ntimeout_seconds = 10\n",
    );
}

struct Dummy {
    status: &'static str,
    calls: Mutex<Vec<Vec<String>>>,
}
impl Adapter for Dummy {
    fn review(&self, request: &Request<'_>) -> anyhow::Result<String> {
        self.calls
            .lock()
            .unwrap()
            .push(request.reviews.iter().map(|r| r.id.clone()).collect());
        if self.status == "invalid" {
            return Ok("invalid JSON".into());
        }
        Ok(
            serde_json::json!({"reviews": request.reviews.iter().map(|r| serde_json::json!({
            "id": r.id, "status": self.status, "reason": "Fixture verdict",
            "findings": [{"message": "Read fixture", "path": "evidence", "line": 1}]
        })).collect::<Vec<_>>()} )
            .to_string(),
        )
    }
}
fn run(root: &TempDir, adapter: &Dummy, fail_fast: bool) -> (report::Report, Vec<String>) {
    let mut project = config::load(root.path()).unwrap();
    project.config.execution.max_parallel = 1.try_into().unwrap();
    let mut started = Vec::new();
    let report = please::verify_project_with_fail_fast(
        project,
        adapter,
        VerificationMode::AllRules,
        Some("check"),
        None,
        fail_fast,
        &mut |event| {
            if let Progress::RuleStarted { id, .. } = event {
                started.push(id.to_owned());
            }
        },
    )
    .unwrap();
    (report, started)
}
fn dummy(status: &'static str) -> Dummy {
    Dummy {
        status,
        calls: Mutex::new(Vec::new()),
    }
}

#[test]
fn cli_defaults_to_complete_execution_and_fail_fast_reports_unstarted_rules() {
    // @verifies REQ-0069: the default run completes the later check after a failure.
    // @verifies REQ-0086: fail-fast retains unstarted results with no output and an explicit reason.
    let root = project();
    support::check(root.path(), "a", &["check"], "printf failed-output; exit 1");
    support::check(root.path(), "b", &["check"], "printf completed-output");
    review(root.path(), "later", "one", false);
    for fail_fast in [false, true] {
        let mut command = support::command(env!("CARGO_BIN_EXE_please"));
        command.env("PLEASE_CHANGE_BASE", "HEAD").args([
            "run",
            "--at",
            "check",
            "--max-parallel",
            "1",
            "--no-color",
        ]);
        if fail_fast {
            command.arg("--fail-fast");
        }
        let output = command.current_dir(root.path()).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let saved = report::read(root.path()).unwrap();
        assert_eq!(saved.overall, Status::Fail);
        assert_eq!(
            saved.results[0].stdout.as_ref().unwrap().text,
            "failed-output"
        );
        assert_eq!(
            saved.results[1].status,
            if fail_fast {
                Status::NotRun
            } else {
                Status::Pass
            }
        );
        assert_eq!(saved.results[2].status, Status::NotRun);
        assert!(!saved.results[2].blocking);
        let progress = String::from_utf8_lossy(&output.stderr);
        if fail_fast {
            assert!(saved.results[1].reason.contains("Fail-fast"));
            assert!(saved.results[2].reason.contains("Fail-fast"));
            assert!(saved.results[1].stdout.is_none());
            assert!(saved.results[1].exit_code.is_none());
            assert!(
                !progress
                    .lines()
                    .any(|line| line.contains("RUNNING") && line.contains('b'))
            );
            assert!(progress.contains("NOT_RUN"));
            assert!(String::from_utf8_lossy(&output.stdout).contains("not executed"));
        }
        let status = support::command(env!("CARGO_BIN_EXE_please"))
            .args(["status", "--details", "--no-color"])
            .current_dir(root.path())
            .output()
            .unwrap();
        assert_eq!(status.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&status.stdout).contains("failed-output"));
    }
}

#[test]
fn check_failures_and_errors_stop_scheduling() {
    // @verifies REQ-0068: check FAIL, exit ERROR and spawn ERROR stop subsequent scheduling.
    for (script, expected) in [("exit 1", Status::Fail), ("exit 2", Status::Error)] {
        let root = project();
        support::check(root.path(), "a", &["check"], script);
        support::check(root.path(), "b", &["check"], "exit 0");
        let (report, started) = run(&root, &dummy("PASS"), true);
        assert_eq!(report.overall, expected);
        assert_eq!(report.results[0].status, expected);
        assert_eq!(report.results[1].status, Status::NotRun);
        assert_eq!(started.len(), 1);
    }
    let root = project();
    support::check(root.path(), "a", &["check"], "exit 0");
    support::check(root.path(), "b", &["check"], "exit 0");
    let path = root.path().join(".please/rules/checks/a/rule.toml");
    fs::write(
        &path,
        fs::read_to_string(&path)
            .unwrap()
            .replace("sh @rule/entrypoint", "please-missing-test-executable"),
    )
    .unwrap();
    let (report, _) = run(&root, &dummy("PASS"), true);
    assert_eq!(report.overall, Status::Error);
    assert_eq!(report.results[0].status, Status::Error);
    assert_eq!(report.results[1].status, Status::NotRun);
}

#[test]
fn only_fatal_review_results_stop_later_calls() {
    // @verifies REQ-0068: only blocking review failures and errors trigger fail-fast.
    // @verifies REQ-0084: the triggering adapter call finishes and its completed results are saved.
    // @verifies REQ-0085: no later adapter is invoked after blocking fail-fast triggers.
    // @verifies REQ-0104: advisory FAIL and ERROR remain visible while the run succeeds.
    for status in ["FAIL", "ERROR", "invalid"] {
        for blocking in [false, true] {
            for fail_fast in [false, true] {
                let root = project();
                review(root.path(), "a", "first", blocking);
                review(root.path(), "b", "first", blocking);
                review(root.path(), "c", "second", false);
                let adapter = dummy(status);
                let (report, started) = run(&root, &adapter, fail_fast);
                let stop = fail_fast && blocking;
                let calls = adapter.calls.lock().unwrap().clone();
                assert_eq!(
                    calls,
                    if stop {
                        vec![vec!["a"]]
                    } else {
                        vec![vec!["a"], vec!["b"], vec!["c"]]
                    }
                );
                assert_eq!(started, if stop { vec!["a"] } else { vec!["a", "b", "c"] });
                assert_ne!(report.results[0].status, Status::NotRun);
                assert_eq!(report.results[1].status == Status::NotRun, stop);
                assert_eq!(report.results[2].status == Status::NotRun, stop);
                assert_eq!(
                    report.overall,
                    if blocking {
                        if status == "FAIL" {
                            Status::Fail
                        } else {
                            Status::Error
                        }
                    } else {
                        Status::Pass
                    }
                );
                assert_eq!(report::read(root.path()).unwrap().overall, report.overall);
                assert_eq!(
                    serde_json::to_value(report::read(root.path()).unwrap().results).unwrap(),
                    serde_json::to_value(&report.results).unwrap()
                );
            }
        }
    }
}

#[test]
fn review_configuration_errors_stop_calls_even_for_advisory_rules() {
    // @verifies REQ-0344: a review's own inputs are configuration errors, unlike late provider prerequisites.
    // @verifies REQ-0161: missing prompts and invalid parameters are fatal configuration errors for advisory reviews.
    // @verifies REQ-0068: missing prompts and parameter errors stop review calls even for advisory rules.
    for missing_prompt in [false, true] {
        let root = project();
        review(root.path(), "a", "first", false);
        review(root.path(), "b", "second", false);
        if missing_prompt {
            fs::remove_file(root.path().join(".please/rules/reviews/a/prompt.md")).unwrap();
        } else {
            let path = root.path().join(".please/rules/reviews/a/rule.toml");
            let text = fs::read_to_string(&path).unwrap();
            fs::write(
                path,
                format!("{text}\n[parameters.required_value]\ntype = 'string'\nrequired = true\n"),
            )
            .unwrap();
        }
        let adapter = dummy("PASS");
        let (report, started) = run(&root, &adapter, true);
        assert_eq!(report.overall, Status::Error);
        assert!(report.results[0].configuration_error);
        assert_eq!(report.results[1].status, Status::NotRun);
        assert!(adapter.calls.lock().unwrap().is_empty());
        assert_eq!(started, [] as [std::string::String; 0]);
    }
}

#[test]
fn fail_fast_has_no_persistent_configuration_or_plan_selection_effect() {
    // @verifies REQ-0087: both top-level and execution-level persistent fail_fast settings are rejected.
    // @verifies REQ-0032: requesting fail-fast leaves the plan and its full selection unchanged.
    let root = project();
    support::check(root.path(), "a", &["check"], "exit 1");
    support::check(root.path(), "b", &["check"], "exit 0");
    let output = |extra: &[&str]| {
        support::command(env!("CARGO_BIN_EXE_please"))
            .env("PLEASE_CHANGE_BASE", "HEAD")
            .args(["run", "--at", "check", "--plan", "--json"])
            .args(extra)
            .current_dir(root.path())
            .output()
            .unwrap()
    };
    let normal = output(&[]);
    let fast = output(&["--fail-fast"]);
    assert!(normal.status.success());
    assert!(fast.status.success());
    assert_eq!(normal.stdout, fast.stdout);
    let plan: serde_json::Value = serde_json::from_slice(&fast.stdout).unwrap();
    assert_eq!(plan["scheduled"].as_array().unwrap().len(), 2);
    assert!(!root.path().join(".please/reports/1.json").exists());
    for text in [
        "project = 'Example'\nfail_fast = true\n",
        "project = 'Example'\n[execution]\nfail_fast = true\n",
    ] {
        support::write(root.path(), ".please/config.toml", text);
        assert!(config::load(root.path()).is_err());
    }
}

#[test]
fn termination_configuration_is_optional_strict_and_does_not_enable_fail_fast() {
    // @verifies REQ-0074: termination is configured in the project and does not enable fail-fast.
    // @verifies REQ-0075: grace defaults, integer bounds and validation with termination disabled are enforced.
    let root = project();
    let defaults = config::load(root.path()).unwrap().config.execution;
    assert!(!defaults.fail_fast_terminate_running_instances);
    assert_eq!(defaults.fail_fast_termination_grace_seconds, 5);
    for value in ["0", "3601", "-1", "1.5", "'5'", "true"] {
        support::write(
            root.path(),
            ".please/config.toml",
            &format!(
                "project = 'Example'\n[execution]\nfail_fast_termination_grace_seconds = {value}\n"
            ),
        );
        let error = config::load(root.path()).unwrap_err();
        assert!(
            format!("{error:#}").contains(".please/config.toml"),
            "{value}: {error:#}"
        );
    }
    for value in ["'true'", "1"] {
        support::write(
            root.path(),
            ".please/config.toml",
            &format!(
                "project = 'Example'\n[execution]\nfail_fast_terminate_running_instances = {value}\n"
            ),
        );
        assert!(config::load(root.path()).is_err());
    }
    support::check(root.path(), "a", &["check"], "exit 1");
    support::check(root.path(), "b", &["check"], "printf completed-output");
    for grace in [1, 3600] {
        support::write(
            root.path(),
            ".please/config.toml",
            &format!(
                "project = 'Example'\n[execution]\nmax_parallel = 1\nfail_fast_terminate_running_instances = true\nfail_fast_termination_grace_seconds = {grace}\n"
            ),
        );
        let adapter = dummy("PASS");
        let (saved, started) = run(&root, &adapter, false);
        assert_eq!(saved.overall, Status::Fail);
        assert_eq!(saved.results[1].status, Status::Pass);
        assert_eq!(started, ["a", "b"]);
        let mut project = config::load(root.path()).unwrap();
        let plan = please::planner::build(&project, Some("check"), false)
            .unwrap()
            .plan;
        project
            .config
            .execution
            .fail_fast_terminate_running_instances = false;
        project.config.execution.fail_fast_termination_grace_seconds = 5;
        assert_eq!(
            plan.plan_id,
            please::planner::build(&project, Some("check"), false)
                .unwrap()
                .plan
                .plan_id
        );
    }
}

// State files live under .git so coordination does not change the checked snapshot.
fn termination_fixture(
    root: &TempDir,
    stubborn_child: bool,
    stubborn_parent: bool,
    failure_exit: i32,
) {
    support::write(
        root.path(),
        ".please/config.toml",
        "project = 'Example'\n[execution]\nmax_parallel = 2\nfail_fast_terminate_running_instances = true\nfail_fast_termination_grace_seconds = 1\n",
    );
    support::check(
        root.path(),
        "a",
        &["check"],
        &format!(
            "i=0\nwhile [ ! -f .git/parent-ready ] || [ ! -f .git/child-ready ]; do\n i=$((i+1)); [ $i -lt 500 ] || exit 2; sleep 0.01\ndone\nprintf triggering-output\nexit {failure_exit}\n"
        ),
    );
    support::check(
        root.path(),
        "b",
        &["check"],
        "exec python3 .please/rules/checks/b/process.py",
    );
    support::write(
        root.path(),
        ".please/rules/checks/b/process.py",
        &format!(
            r"
import os, signal, sys
from pathlib import Path
stubborn = {stubborn}
stubborn_parent = {stubborn_parent}
def child_term(signum, frame):
    Path('.git/child-terminated').write_text('SIGTERM')
    print('child terminated gracefully', flush=True)
    sys.exit(0)
child = os.fork()
if child == 0:
    signal.signal(signal.SIGTERM, signal.SIG_IGN if stubborn else child_term)
    Path('.git/child-pid').write_text(str(os.getpid()))
    Path('.git/child-ready').touch()
    while True:
        signal.pause()
def parent_term(signum, frame):
    print('parent received SIGTERM', flush=True)
    print('partial stderr', file=sys.stderr, flush=True)
    if stubborn_parent:
        return
    if not stubborn:
        os.waitpid(child, 0)
    sys.exit(0)
signal.signal(signal.SIGTERM, parent_term)
print('partial stdout', flush=True)
Path('.git/parent-pid').write_text(str(os.getpid()))
Path('.git/parent-ready').touch()
while True:
    signal.pause()
",
            stubborn = if stubborn_child { "True" } else { "False" },
            stubborn_parent = if stubborn_parent { "True" } else { "False" }
        ),
    );
    support::check(root.path(), "c", &["check"], "printf should-not-start");
    for id in ["b", "c"] {
        let path = root
            .path()
            .join(format!(".please/rules/checks/{id}/rule.toml"));
        let text = fs::read_to_string(&path)
            .unwrap()
            .replace("[check]", "[check]\nresource = 'shared'");
        fs::write(path, text).unwrap();
    }
}

#[test]
fn fail_fast_terminates_groups_gracefully_and_escalates_after_the_leader_exits() {
    // @verifies REQ-0077: SIGTERM reaches descendants and SIGKILL removes stubborn groups after the leader exits.
    // @verifies REQ-0079: cancelled checks retain reasons, exit status, elapsed time and partial output.
    for (stubborn, stubborn_parent) in [(false, false), (true, false), (true, true)] {
        for failure_exit in [1, 2] {
            let root = project();
            termination_fixture(&root, stubborn, stubborn_parent, failure_exit);
            let output = support::command(env!("CARGO_BIN_EXE_please"))
                .env("PLEASE_CHANGE_BASE", "HEAD")
                .args(["run", "--at", "check", "--fail-fast", "--no-color"])
                .current_dir(root.path())
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(failure_exit),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let saved = report::read(root.path()).unwrap();
            assert_eq!(
                saved
                    .results
                    .iter()
                    .map(|i| i.id.as_str())
                    .collect::<Vec<_>>(),
                ["a", "b", "c"]
            );
            let cancelled = &saved.results[1];
            assert_eq!(cancelled.status, Status::Cancelled);
            assert!(cancelled.blocking);
            assert_eq!(
                cancelled.exit_code,
                if stubborn_parent { None } else { Some(0) }
            ); // Even a graceful exit is cancellation.
            assert!(cancelled.reason.contains("Fail-fast"));
            let stdout = &cancelled.stdout.as_ref().unwrap().text;
            assert!(stdout.contains("partial stdout"));
            assert!(stdout.contains("parent received SIGTERM"));
            assert!(
                cancelled
                    .stderr
                    .as_ref()
                    .unwrap()
                    .text
                    .contains("partial stderr")
            );
            assert_eq!(saved.results[2].status, Status::NotRun);
            assert!(saved.results[2].stdout.is_none());
            assert_eq!(
                saved.overall,
                if failure_exit == 1 {
                    Status::Fail
                } else {
                    Status::Error
                }
            );
            if stubborn {
                assert!(cancelled.duration_ms >= 1000, "grace period was skipped");
                assert!(
                    cancelled.duration_ms < 9000,
                    "check timeout used instead of cancellation"
                );
            } else {
                assert!(root.path().join(".git/child-terminated").exists());
                assert!(stdout.contains("child terminated gracefully"));
            }
            // A killed orphan may briefly remain a zombie until the OS reaps it.
            // It must never remain a live descendant after Please exits.
            for file in [".git/child-pid", ".git/parent-pid"] {
                let pid = fs::read_to_string(root.path().join(file)).unwrap();
                let state = support::command("ps")
                    .args(["-o", "stat=", "-p", pid.trim()])
                    .output()
                    .unwrap();
                let state = String::from_utf8_lossy(&state.stdout);
                assert!(
                    state.trim().is_empty() || state.trim().starts_with('Z'),
                    "descendant still running: {state}"
                );
            }
            let status = support::command(env!("CARGO_BIN_EXE_please"))
                .args(["status", "--details", "--no-color"])
                .current_dir(root.path())
                .output()
                .unwrap();
            assert_eq!(status.status.code(), Some(failure_exit));
            let text = String::from_utf8_lossy(&status.stdout);
            assert!(text.contains("CANCELLED"));
            assert!(text.contains("partial stdout"));
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 cancelled"));
            assert!(String::from_utf8_lossy(&output.stderr).contains("CANCELLED"));
        }
    }
}

#[test]
fn cancellation_cannot_pass_or_override_the_triggering_failure() {
    // @verifies REQ-0082: cancellation prevents success without replacing the triggering failure or error.
    use please::report::Item;
    let cancelled = Item::simple("cancelled", "check", Status::Cancelled, "Fail-fast".into());
    assert_eq!(report::overall(&[cancelled]), Status::Error);
    for trigger in [Status::Fail, Status::Error] {
        let cancelled = Item::simple("cancelled", "check", Status::Cancelled, "Fail-fast".into());
        assert_eq!(
            report::overall(&[
                Item::simple("trigger", "check", trigger, "triggered".into()),
                cancelled
            ]),
            trigger
        );
    }
}

#[test]
fn running_checks_finish_by_default_and_without_invocation_fail_fast() {
    // @verifies REQ-0073: an already running check finishes after fail-fast when termination is disabled.
    for (setting, fail_fast) in [(None, true), (Some(false), true), (Some(true), false)] {
        let root = project();
        let mut text = "project = 'Example'\n[execution]\nmax_parallel = 2\n".to_string();
        if let Some(setting) = setting {
            _ = writeln!(text, "fail_fast_terminate_running_instances = {setting}");
        }
        support::write(root.path(), ".please/config.toml", &text);
        support::check(
            root.path(),
            "a",
            &["check"],
            "i=0\nwhile [ ! -f .git/running ]; do i=$((i+1)); [ $i -lt 500 ] || exit 2; sleep 0.01; done\nexit 1",
        );
        support::check(
            root.path(),
            "b",
            &["check"],
            "touch .git/running\ni=0\nwhile [ ! -f .git/release ]; do i=$((i+1)); [ $i -lt 500 ] || exit 2; sleep 0.01; done\nprintf finished-normally",
        );
        let adapter = dummy("PASS");
        let result = please::verify_project_with_fail_fast(
            config::load(root.path()).unwrap(),
            &adapter,
            VerificationMode::AllRules,
            Some("check"),
            None,
            fail_fast,
            &mut |event| {
                if let Progress::RuleFinished { item, .. } = event {
                    if item.id == "a" {
                        fs::write(
                            root.path().join(".git/release"),
                            "release after known failure",
                        )
                        .unwrap();
                    }
                }
            },
        )
        .unwrap();
        assert_eq!(result.overall, Status::Fail);
        assert_eq!(result.results[1].status, Status::Pass);
        assert_eq!(
            result.results[1].stdout.as_ref().unwrap().text,
            "finished-normally"
        );
    }
}

#[test]
fn reviews_wait_for_every_successful_check_to_finish() {
    // @verifies REQ-0065: every selected check has reported completion before the adapter starts.
    struct AfterChecks {
        finished: Mutex<Vec<String>>,
        calls: Mutex<usize>,
    }
    impl Adapter for AfterChecks {
        fn review(&self, request: &Request<'_>) -> anyhow::Result<String> {
            let mut finished = self.finished.lock().unwrap().clone();
            finished.sort();
            assert_eq!(finished, ["a", "b"]);
            *self.calls.lock().unwrap() += 1;
            dummy("PASS").review(request)
        }
    }
    let root = project();
    for id in ["a", "b"] {
        support::check(root.path(), id, &["check"], "printf finished");
    }
    review(root.path(), "later", "one", true);
    let adapter = AfterChecks {
        finished: Mutex::new(Vec::new()),
        calls: Mutex::new(0),
    };
    let report = please::verify_project_at(
        config::load(root.path()).unwrap(),
        &adapter,
        VerificationMode::AllRules,
        Some("check"),
        &mut |event| {
            if let Progress::RuleFinished { item, .. } = event {
                if item.kind == "check" {
                    assert_eq!(item.status, Status::Pass);
                    adapter.finished.lock().unwrap().push(item.id.clone());
                }
            }
        },
    )
    .unwrap();
    assert_eq!(*adapter.calls.lock().unwrap(), 1);
    assert_eq!(report.overall, Status::Pass);
    assert_eq!(report.results.len(), 3);
    assert!(
        report
            .results
            .iter()
            .all(|item| item.status == Status::Pass)
    );
}

#[test]
fn interrupted_check_changes_are_left_in_place() {
    // @verifies REQ-0083: cancellation leaves an interrupted check's partially written file untouched.
    let root = project();
    termination_fixture(&root, false, false, 1);
    let script = root.path().join(".please/rules/checks/b/process.py");
    let text = fs::read_to_string(&script).unwrap().replace(
        "Path('.git/parent-ready').touch()",
        "Path('interrupted-output.txt').write_text('partial output before cancellation')\nPath('.git/parent-ready').touch()",
    );
    fs::write(script, text).unwrap();
    let report = please::verify_project_with_fail_fast(
        config::load(root.path()).unwrap(),
        &dummy("PASS"),
        VerificationMode::AllRules,
        Some("check"),
        None,
        true,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(
        report
            .results
            .iter()
            .find(|item| item.id == "b")
            .unwrap()
            .status,
        Status::Cancelled
    );
    assert_eq!(
        fs::read_to_string(root.path().join("interrupted-output.txt")).unwrap(),
        "partial output before cancellation"
    );
}

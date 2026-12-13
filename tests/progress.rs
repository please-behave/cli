//! RPT-001: readable names, interactive progress and concise execution output.
mod support;
use clap::Parser;
use please::{
    Progress,
    adapter::{Adapter, Request},
    cli::{Cli, ProgressMode},
    config,
    report::{self, Status},
    terminal,
};
use std::fs;
use tempfile::TempDir;

struct Never;
impl Adapter for Never {
    fn review(&self, _: &Request<'_>) -> anyhow::Result<String> {
        panic!("no adapter expected")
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
    support::configure_adapter(root.path());
    support::write(root.path(), ".gitignore", ".please/reports/\n");
    support::check(root.path(), "first", &["check"], "exit 0");
    support::check(root.path(), "second", &["check"], "exit 0");
    root
}
fn named(root: &TempDir, id: &str, name: &str) {
    let path = root
        .path()
        .join(format!(".please/rules/checks/{id}/rule.toml"));
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        format!("name = {}\n{text}", serde_json::to_string(name).unwrap()),
    )
    .unwrap();
}
#[test]
fn names_are_saved_without_changing_identity_and_disambiguated_consistently() {
    // @verifies REQ-0138: duplicate local names acquire origin and occurrence suffixes.
    // @verifies REQ-0139: saved labels survive configuration changes and technical IDs remain in details.
    let root = project();
    named(&root, "first", "Validation");
    named(&root, "second", "Validation");
    let report = please::verify_project_at(
        config::load(root.path()).unwrap(),
        &Never,
        please::VerificationMode::AllRules,
        Some("check"),
        &mut |_| {},
    )
    .unwrap();
    let names = report.plan.display_names();
    assert_eq!(names["first"], "Validation [local]");
    assert_eq!(names["second"], "Validation [local] #2");
    assert_eq!(report.plan.required_ids, ["first", "second"]);
    assert_eq!(
        report
            .results
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    fs::remove_dir_all(root.path().join(".please/rules/checks")).unwrap();
    let saved = report::read(root.path()).unwrap();
    assert_eq!(saved.plan.display_names(), names);
    assert!(terminal::render(&saved, false).contains("Validation [local] #2"));
    assert!(terminal::render_details(&saved, false).contains("first · PASS"));
    // Existing reports without optional display metadata remain readable.
    let path = root.path().join(".please/reports/1.json");
    let mut old: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for rule in old["plan"]["scheduled"].as_array_mut().unwrap() {
        rule.as_object_mut().unwrap().remove("name");
    }
    fs::write(path, serde_json::to_vec(&old).unwrap()).unwrap();
    assert_eq!(
        report::read(root.path()).unwrap().plan.display_names()["first"],
        "first"
    );
}
#[test]
fn invalid_names_are_rejected_including_disabled_rules() {
    // @verifies REQ-0136: invalid display names are rejected even for disabled rules.
    for name in [
        String::new(),
        " leading".into(),
        "trailing ".into(),
        "two\nlines".into(),
        "escape\u{1b}".into(),
        "x".repeat(81),
    ] {
        let root = project();
        named(&root, "first", &name);
        let path = root.path().join(".please/rules/checks/first/rule.toml");
        fs::write(
            &path,
            fs::read_to_string(&path)
                .unwrap()
                .replace("enabled = true", "enabled = false"),
        )
        .unwrap();
        assert!(config::load(root.path()).is_err(), "accepted {name:?}");
    }
}
#[test]
// @verifies REQ-0265: run accepts the three progress modes and defaults to auto.
// @verifies REQ-0266: auto redraw requires an interactive non-CI non-dumb terminal.
fn progress_modes_are_explicit_and_auto_respects_the_output_environment() {
    // @verifies REQ-0042: plain output never redraws in CI, non-terminal or plain mode.
    assert!(matches!(
        Cli::try_parse_from(["please", "run"]).unwrap().command,
        please::cli::Words::Run {
            progress: ProgressMode::Auto,
            ..
        }
    ));
    for mode in ["auto", "plain", "tty"] {
        assert!(Cli::try_parse_from(["please", "run", "--progress", mode]).is_ok());
    }
    assert!(Cli::try_parse_from(["please", "run", "--progress=unknown"]).is_err());
    assert!(Cli::try_parse_from(["please", "init", "--progress=plain"]).is_err());
    assert!(terminal::progress_redraw(
        ProgressMode::Auto,
        true,
        false,
        false
    ));
    for (tty, ci, dumb) in [
        (false, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        assert!(!terminal::progress_redraw(
            ProgressMode::Auto,
            tty,
            ci,
            dumb
        ));
    }
    assert!(!terminal::progress_redraw(
        ProgressMode::Plain,
        true,
        false,
        false
    ));
    assert!(!terminal::progress_redraw(
        ProgressMode::Tty,
        false,
        true,
        true
    ));
}
#[test]
// @verifies REQ-0264: each CLI progress mode includes the display name and description.
fn concise_cli_keeps_diagnostics_and_avoids_duplicate_results() {
    let root = project();
    named(&root, "first", "First check");
    for mode in ["auto", "plain", "tty"] {
        let output = support::command(env!("CARGO_BIN_EXE_please"))
            .args(["run", "--at", "check", "--progress", mode])
            .current_dir(root.path())
            .env("NO_COLOR", "1")
            .env("CI", "true")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let progress = String::from_utf8(output.stderr).unwrap();
        let summary = String::from_utf8(output.stdout).unwrap();
        let summary = summary.strip_prefix(&version_line()).unwrap();
        assert!(!progress.contains('\u{1b}') && !progress.contains('\r'));
        assert!(
            progress.contains("RUNNING")
                && progress.contains("First check")
                && progress.contains("Test check")
        );
        assert_eq!(progress.matches("PASS").count(), 2);
        assert_eq!(summary.lines().count(), 1);
        assert!(summary.starts_with("PASS · 2 rules ·"));
        for unwanted in [
            "Command exited",
            "exit status",
            "Saving report",
            "Working files",
            "TYPE",
            "SUMMARY",
            "Report:",
            "no adapter call",
        ] {
            assert!(
                !format!("{progress}{summary}").contains(unwanted),
                "found {unwanted}"
            );
        }
    }
    support::check(root.path(), "second", &["check"], "exit 2");
    let output = support::command(env!("CARGO_BIN_EXE_please"))
        .args(["run", "--at", "check"])
        .current_dir(root.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("status 2"));
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .strip_prefix(&version_line())
            .is_some_and(|summary| summary.starts_with("ERROR · 2 rules · 1 errors ·"))
    );
}
#[test]
// @verifies REQ-0264: redrawn results retain the status and elapsed time in a bounded row.
// @verifies REQ-0267: rendered progress rows stay narrower than the terminal.
// @verifies REQ-0268: internal phases and successful exit reasons stay hidden.
// @verifies REQ-0373: frames are written in place inside one synchronized update, never clearing a row first.
fn terminal_rows_are_bounded_and_success_replaces_running_state() {
    let mut renderer = terminal::ProgressRenderer::new(true, false, 60, 24);
    let description = "Very long description ".repeat(20);
    let start = Progress::RuleStarted {
        number: 1,
        total: 1,
        kind: "check",
        id: "id",
        name: "Friendly name",
        description: &description,
    };
    let first = renderer.render(&start);
    let mut item = report::Item::simple(
        "id",
        "check",
        Status::Pass,
        "Command exited: exit status 0".into(),
    );
    item.duration_ms = 1234;
    let finished = renderer.render(&Progress::RuleFinished {
        number: 1,
        total: 1,
        item: &item,
        name: "Friendly name",
        description: &description,
    });
    assert!(first.contains("RUNNING"));
    assert!(finished.starts_with("\u{1b}[?2026h\u{1b}[2A\r"));
    assert!(finished.ends_with("\u{1b}[?2026l"));
    assert!(!finished.contains("\u{1b}[2K"));
    assert!(finished.contains("PASS") && finished.contains("1.2 s"));
    assert!(!finished.contains("RUNNING") && !finished.contains("Command exited"));
    for text in [&first, &finished] {
        let row = text
            .trim_end_matches("\u{1b}[?2026l")
            .trim_end()
            .rsplit('\r')
            .next()
            .unwrap()
            .trim_end_matches("\u{1b}[K");
        let row = row.trim_end();
        assert!(
            row.chars()
                .map(|c| if c.is_ascii() { 1 } else { 2 })
                .sum::<usize>()
                < 60
        );
    }
    assert_eq!(renderer.render(&Progress::Phase("Saving report")), "");
}
#[test]
// @verifies REQ-0271: an empty execution explicitly says that no rules executed.
fn empty_execution_and_integrity_failures_do_not_claim_rule_success() {
    let root = project();
    let mut report = please::verify_project_at(
        config::load(root.path()).unwrap(),
        &Never,
        please::VerificationMode::AllRules,
        Some("commit-msg"),
        &mut |_| {},
    )
    .unwrap();
    assert!(terminal::render_outcome(&report, 5, false).contains("No rules executed"));
    report.results.push(report::Item::simple(
        "please-tree-stability",
        "integrity",
        Status::Error,
        "Working files changed".into(),
    ));
    report.overall = Status::Error;
    let text = terminal::render_outcome(&report, 5, false);
    assert!(text.contains("Working files changed") && text.starts_with("ERROR"));
}

#[cfg(unix)]
fn terminal_run(github_actions: bool) -> (String, String) {
    use std::{io::Read, process::Stdio};
    let root = project();
    named(&root, "first", "First check");
    // The slave is the child's stderr terminal; reading the master observes the UI.
    let (mut reader, writer) = support::open_pty(Some((24, 100)));
    let mut command = support::command(env!("CARGO_BIN_EXE_please"));
    command.args(["run", "--at", "check"]);
    if github_actions {
        command.env("GITHUB_ACTIONS", "true").arg("--progress=tty");
    } else {
        command.env_remove("GITHUB_ACTIONS");
    }
    let child = command
        .current_dir(root.path())
        .env_remove("CI")
        .env("TERM", "xterm")
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(writer)
        .spawn()
        .unwrap();
    // Command retains its configured Stdio handles after spawn. Close the
    // parent's slave descriptor so the reader can observe EOF when the child exits.
    drop(command);
    // Drain while the slave is open: macOS can discard unread terminal output
    // when its final slave descriptor closes.
    let reading = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&buffer[..n]),
                Err(error)
                    if error.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) =>
                {
                    break;
                }
                Err(error) => panic!("PTY read failed: {error}"),
            }
        }
        bytes
    });
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let bytes = reading.join().unwrap();
    let raw = String::from_utf8(bytes).unwrap();
    let summary = String::from_utf8(output.stdout).unwrap();
    let summary = summary.strip_prefix(&version_line()).unwrap();
    (raw, summary.to_string())
}
fn version_line() -> String {
    format!("Please Behave {}\n", env!("CARGO_PKG_VERSION"))
}

#[cfg(unix)]
#[test]
fn github_actions_terminal_stays_append_only_with_explicit_tty() {
    // @verifies REQ-0042: no cursor controls even with an explicit tty mode under GitHub Actions.
    let (raw, summary) = terminal_run(true);
    // A PTY translates ordinary newlines to CRLF; only escape sequences
    // or bare carriage returns would indicate interactive output here.
    assert!(!raw.contains('\u{1b}'), "{raw:?}");
    assert!(!raw.replace("\r\n", "\n").contains('\r'), "{raw:?}");
    assert!(raw.contains("RUNNING") && raw.matches("PASS").count() == 2);
    assert!(summary.starts_with("PASS · 2 rules"));
}

#[cfg(unix)]
#[test]
fn real_terminal_finishes_with_one_visible_row_per_check() {
    let (raw, summary) = terminal_run(false);
    assert!(raw.contains("\u{1b}[2A"), "{raw:?}");
    // Interpret the small cursor-control vocabulary used by progress, independently
    // of the renderer: the final screen contains two completed rows, no starts.
    let mut rows = vec![Vec::<char>::new()];
    let mut row = 0usize;
    let mut column = 0usize;
    let chars: Vec<_> = raw.chars().collect();
    let mut cursor = 0;
    while cursor < chars.len() {
        match chars[cursor] {
            '\u{1b}' => {
                assert_eq!(chars[cursor + 1], '[');
                cursor += 2;
                let mut digits = String::new();
                while chars[cursor].is_ascii_digit() || chars[cursor] == '?' {
                    digits.push(chars[cursor]);
                    cursor += 1;
                }
                match chars[cursor] {
                    'A' => row = row.saturating_sub(digits.parse().unwrap()),
                    'K' => rows[row].truncate(column),
                    'h' | 'l' => assert_eq!(digits, "?2026"),
                    other => panic!("unexpected cursor control: {other}"),
                }
            }
            '\n' => {
                row += 1;
                column = 0;
                if row == rows.len() {
                    rows.push(Vec::new());
                }
            }
            '\r' => column = 0,
            c => {
                if column < rows[row].len() {
                    rows[row][column] = c;
                } else {
                    rows[row].push(c);
                }
                column += 1;
            }
        }
        cursor += 1;
    }
    let final_rows: Vec<String> = rows
        .iter()
        .filter(|line| !line.is_empty())
        .map(|line| line.iter().collect())
        .collect();
    assert_eq!(final_rows.len(), 3, "{raw:?}");
    assert!(
        final_rows
            .iter()
            .skip(1)
            .all(|line| line.contains("PASS") && !line.contains("RUNNING"))
    );
    assert!(final_rows[1].contains("First check"));
    assert!(summary.starts_with("PASS · 2 rules"));
}

#[test]
fn large_review_runs_use_bounded_output_without_rewriting_scrollback() {
    let mut renderer = terminal::ProgressRenderer::new(true, false, 80, 10);
    let row = renderer.render(&Progress::RuleStarted {
        number: 1,
        total: 20,
        kind: "review",
        id: "review",
        name: "Review",
        description: "Inspect evidence",
    });
    assert!(row.contains("RUNNING") && row.lines().count() <= 8);
}

#[test]
fn elapsed_ticks_waiting_states_and_short_boards_are_bounded() {
    // @verifies REQ-0039: waiting and running states with completed counts are shown.
    let now = std::time::Instant::now();
    let mut renderer = terminal::ProgressRenderer::new(true, false, 80, 6);
    for number in 1..=12 {
        renderer.render_at(
            &Progress::RuleQueued {
                number,
                total: 12,
                name: "Queued check",
                description: "Inspect files",
                resource: None,
            },
            now,
        );
    }
    renderer.render_at(
        &Progress::RuleStarted {
            number: 1,
            total: 12,
            kind: "check",
            id: "first",
            name: "First",
            description: "Inspect files",
        },
        now,
    );
    renderer.render_at(
        &Progress::RuleQueued {
            number: 2,
            total: 12,
            name: "Second",
            description: "Inspect files",
            resource: Some("shared"),
        },
        now,
    );
    let frame = renderer.render_at(&Progress::Tick, now + std::time::Duration::from_secs(2));
    assert!(frame.contains("0/12 completed"));
    assert!(
        frame.contains("2.0 s") && frame.contains("WAITING"),
        "{frame}"
    );
    assert!(frame.trim_end_matches("\u{1b}[?2026l").lines().count() <= 4);
    assert_eq!(
        renderer.render_at(
            &Progress::Tick,
            now + std::time::Duration::from_millis(2050)
        ),
        ""
    );
    assert_eq!(terminal::render_progress(&Progress::Tick, false), "");
    let mut narrow = terminal::ProgressRenderer::new(true, false, 20, 2);
    let plain = narrow.render(&Progress::RuleQueued {
        number: 1,
        total: 1,
        name: "Check",
        description: "Files",
        resource: Some("shared"),
    });
    assert!(plain.contains("shared") && !plain.contains('\u{1b}'));
}

#[test]
fn start_numbers_survive_out_of_order_completion_and_unstarted_results() {
    // @verifies REQ-0039, REQ-0043: progress states and counts match the run; queued and skipped rules are not announced as started.
    for redraw in [false, true] {
        let mut renderer = terminal::ProgressRenderer::new(redraw, false, 120, 24);
        let now = std::time::Instant::now();
        for number in 1..=4 {
            let text = renderer.render_at(
                &Progress::RuleQueued {
                    number,
                    total: 4,
                    name: "Pending",
                    description: "Files",
                    resource: None,
                },
                now,
            );
            assert!(!text.contains("[1/4]"));
        }
        for (number, name) in [(3, "Third"), (1, "First")] {
            let text = renderer.render_at(
                &Progress::RuleStarted {
                    number,
                    total: 4,
                    kind: "check",
                    id: name,
                    name,
                    description: "Files",
                },
                now,
            );
            if !redraw {
                let expected = if number == 3 { 1 } else { 2 };
                assert!(
                    text.starts_with(&format!("[{expected}/4] RUNNING")),
                    "{text}"
                );
            }
        }
        let frame = renderer.render_at(&Progress::Tick, now + std::time::Duration::from_secs(1));
        if redraw {
            assert!(frame.contains("0/4 completed · 2 running"), "{frame}");
            assert!(frame.find("[1/4] RUNNING").unwrap() < frame.find("[2/4] RUNNING").unwrap());
            assert!(frame.find("Third").unwrap() < frame.find("First").unwrap());
            assert!(frame.find("First").unwrap() < frame.find("PENDING").unwrap());
        }
        let pass = report::Item::simple("first", "check", Status::Pass, String::new());
        let text = renderer.render_at(
            &Progress::RuleFinished {
                number: 1,
                total: 4,
                item: &pass,
                name: "First",
                description: "Files",
            },
            now + std::time::Duration::from_secs(2),
        );
        assert!(text.contains("[2/4] PASS"), "{text}");
        assert!(text.contains("1/4 completed · 1 running"), "{text}");
        let skipped = report::Item::simple(
            "second",
            "check",
            Status::NotRun,
            "Dependency failed".into(),
        );
        let text = renderer.render_at(
            &Progress::RuleFinished {
                number: 2,
                total: 4,
                item: &skipped,
                name: "Second",
                description: "Files",
            },
            now + std::time::Duration::from_secs(3),
        );
        assert!(text.contains("NOT_RUN"), "{text}");
        assert!(!text.contains("[3/4]"), "{text}");
        let text = renderer.render_at(
            &Progress::RuleQueued {
                number: 4,
                total: 4,
                name: "Fourth",
                description: "Files",
                resource: Some("shared"),
            },
            now + std::time::Duration::from_secs(4),
        );
        assert!(
            text.contains("WAITING") && !text.contains("[4/4]"),
            "{text}"
        );
        let text = renderer.render_at(
            &Progress::RuleFinished {
                number: 3,
                total: 4,
                item: &pass,
                name: "Third",
                description: "Files",
            },
            now + std::time::Duration::from_secs(5),
        );
        assert!(text.contains("[1/4] PASS"), "{text}");
        assert!(text.contains("3/4 completed · 0 running"), "{text}");
        if redraw {
            assert!(text.find("Third").unwrap() < text.find("First").unwrap());
        }
    }
}

#[test]
fn cli_numbers_history_order_but_preserves_saved_order() {
    let root = project();
    fs::write(
        root.path().join(".git/please-scheduling.json"),
        r#"{"estimates":{"check":{"first":1,"second":10000}}}"#,
    )
    .unwrap();
    let output = support::command(env!("CARGO_BIN_EXE_please"))
        .args([
            "run",
            "--at",
            "check",
            "--max-parallel",
            "1",
            "--progress=plain",
        ])
        .current_dir(root.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(text.contains("[1/2] RUNNING · second"), "{text}");
    assert!(text.contains("[1/2] PASS    · second"), "{text}");
    assert!(text.contains("[2/2] RUNNING · first"), "{text}");
    let saved = report::read(root.path()).unwrap();
    assert_eq!(
        saved
            .results
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(
        saved
            .plan
            .scheduled
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
}

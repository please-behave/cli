#![cfg(unix)]
mod support;
use please::{
    change_set::{self, State},
    config, git_snapshot, planner,
    review_input::PreparedReviewInput,
};
use std::{fs, path::Path};
use support::write;

fn git(root: &Path, args: &[&str]) -> String {
    let out = support::command("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}
fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "-q", "--initial-branch=main"]);
    support::init_fixture(root.path());
    support::configure_adapter(root.path());
    fs::remove_dir_all(root.path().join(".please/rules/checks")).unwrap();
    fs::remove_dir_all(root.path().join(".please/rules/reviews")).unwrap();
    root
}
fn review(root: &Path, id: &str, point: &str, extra: &str) {
    write(
        root,
        &format!(".please/rules/reviews/{id}/rule.toml"),
        &format!(
            "id = {id:?}\ndescription = 'Review'\nrun_at = [{point:?}]\n[review]\nprompt = 'prompt.md'\n{extra}"
        ),
    );
    write(
        root,
        &format!(".please/rules/reviews/{id}/prompt.md"),
        "Judge\n",
    );
}
fn files(set: &change_set::ChangeSet) -> Vec<(&str, State)> {
    set.files
        .iter()
        .map(|c| (c.path.as_str(), c.state))
        .collect()
}

#[test]
fn pre_commit_changes_are_the_staged_ones() {
    // @verifies REQ-0172: pre-commit and commit-msg change sets contain staged changes only.
    let root = fixture();
    write(root.path(), "kept", "one\n");
    write(root.path(), "gone", "two\n");
    support::commit_all(root.path());
    write(root.path(), "kept", "changed\n");
    write(root.path(), "added", "new\n");
    fs::remove_file(root.path().join("gone")).unwrap();
    write(root.path(), "unstaged", "never staged\n");
    git(root.path(), &["add", "kept", "added", "gone"]);
    for point in ["pre-commit", "commit-msg"] {
        let set = change_set::collect(root.path(), point, None).unwrap();
        assert_eq!(
            files(&set),
            [
                ("added", State::Added),
                ("gone", State::Deleted),
                ("kept", State::Modified)
            ]
        );
    }
    let set = change_set::collect(root.path(), "pre-commit", None).unwrap();
    let patch = change_set::patch(root.path(), &set.source, &["kept".into()]).unwrap();
    assert!(patch.contains("+changed") && !patch.contains("new"));
}

#[test]
fn a_direct_pre_push_run_takes_the_commits_not_on_any_remote() {
    // @verifies REQ-0172: direct pre-push selects unpushed commits and excludes working changes.
    let root = fixture();
    // An unborn branch has nothing to push.
    assert_eq!(
        change_set::collect(root.path(), "pre-push", None)
            .unwrap()
            .files,
        [] as [please::change_set::Change; 0]
    );
    write(root.path(), "pushed", "one\n");
    support::commit_all(root.path());
    let pushed = git(root.path(), &["rev-parse", "HEAD"]);
    git(
        root.path(),
        &["update-ref", "refs/remotes/origin/main", &pushed],
    );
    git(
        root.path(),
        &["remote", "add", "origin", "https://example.invalid/x.git"],
    );
    write(root.path(), "local", "two\n");
    support::commit_all(root.path());
    write(root.path(), "uncommitted", "three\n");
    let set = change_set::collect(root.path(), "pre-push", None).unwrap();
    assert_eq!(files(&set), [("local", State::Added)]);
    // A remote that has everything leaves nothing to review.
    let head = git(root.path(), &["rev-parse", "HEAD"]);
    git(
        root.path(),
        &["update-ref", "refs/remotes/origin/main", &head],
    );
    assert_eq!(
        change_set::collect(root.path(), "pre-push", None)
            .unwrap()
            .files,
        [] as [please::change_set::Change; 0]
    );
}

#[test]
fn reviews_without_changes_are_omitted_and_triggers_limit_the_scope() {
    // @verifies REQ-0170: untriggered reviews select any staged change; triggered reviews select only matching paths.
    let root = fixture();
    review(root.path(), "all", "pre-commit", "");
    review(
        root.path(),
        "docs",
        "pre-commit",
        "[review.trigger]\nchanged_files = ['docs/**']\n",
    );
    write(root.path(), "src.txt", "source\n");
    write(root.path(), "docs/a.md", "# A\n");
    support::commit_all(root.path());
    let plan = |root: &Path| {
        planner::build(&config::load(root).unwrap(), Some("pre-commit"), false).unwrap()
    };
    let prepared = plan(root.path());
    assert!(prepared.plan.scheduled.is_empty());
    assert_eq!(
        prepared
            .plan
            .omitted
            .iter()
            .map(|o| (o.rule.id.as_str(), o.reason.as_str()))
            .collect::<Vec<_>>(),
        [("all", "no_changes"), ("docs", "trigger_not_matched")]
    );
    write(root.path(), "src.txt", "changed\n");
    git(root.path(), &["add", "src.txt"]);
    let prepared = plan(root.path());
    assert_eq!(prepared.plan.scheduled.len(), 1);
    assert_eq!(prepared.plan.scheduled[0].id, "all");
    assert_eq!(prepared.plan.context.scopes[0].files, ["src.txt"]);
    write(root.path(), "docs/a.md", "# Changed\n");
    git(root.path(), &["add", "docs/a.md"]);
    let prepared = plan(root.path());
    let input = prepared.review_input.unwrap();
    assert_eq!(input.scopes["all"].files.len(), 2);
    assert_eq!(input.scopes["docs"].files.len(), 1);
    assert_eq!(input.scopes["docs"].files[0].path, "docs/a.md");
}

#[test]
fn scope_files_carry_content_unless_deleted_binary_or_switched_off() {
    let root = fixture();
    review(
        root.path(),
        "full",
        "pre-commit",
        "include_change_set = true\n",
    );
    review(
        root.path(),
        "names",
        "pre-commit",
        "include_content = false\n",
    );
    write(root.path(), "text", "old\n");
    write(root.path(), "gone", "old\n");
    support::commit_all(root.path());
    write(root.path(), "text", "new text\n");
    fs::remove_file(root.path().join("gone")).unwrap();
    fs::write(root.path().join("blob.bin"), [0u8, 159, 146, 150]).unwrap();
    support::stage_all(root.path());
    let project = config::load(root.path()).unwrap();
    let snapshot = git_snapshot::capture(root.path()).unwrap();
    let changes = change_set::collect(root.path(), "pre-commit", None).unwrap();
    let active: Vec<_> = project.reviews.iter().collect();
    let input = PreparedReviewInput::prepare(&project, &active, &snapshot, &changes).unwrap();
    let full = &input.scopes["full"];
    let by = |name: &str| full.files.iter().find(|f| f.path == name).unwrap();
    assert_eq!(by("text").content.as_deref(), Some("new text\n"));
    assert!(by("gone").content.is_none() && by("gone").change == State::Deleted);
    assert!(by("blob.bin").content.is_none() && by("blob.bin").binary);
    let patch = full.change_set.as_deref().unwrap();
    assert!(patch.contains("+new text") && patch.contains("-old"));
    let names = &input.scopes["names"];
    assert_eq!(names.files.len(), full.files.len());
    assert!(names.files.iter().all(|f| f.content.is_none()) && names.change_set.is_none());
}

#[test]
fn content_above_the_bound_ends_input_preparation_as_an_error() {
    let root = fixture();
    review(root.path(), "full", "pre-commit", "");
    write(root.path(), "big", &"x".repeat(300 * 1024));
    support::stage_all(root.path());
    let project = config::load(root.path()).unwrap();
    let snapshot = git_snapshot::capture(root.path()).unwrap();
    let changes = change_set::collect(root.path(), "pre-commit", None).unwrap();
    let active: Vec<_> = project.reviews.iter().collect();
    let error = PreparedReviewInput::prepare(&project, &active, &snapshot, &changes)
        .unwrap_err()
        .to_string();
    assert!(error.contains("exceeds"), "{error}");
}

#[test]
fn check_without_a_base_blocks_every_review() {
    // @verifies REQ-0173: enabled check-point reviews require an explicit change base.
    let root = fixture();
    review(root.path(), "all", "check", "");
    let out = support::command(env!("CARGO_BIN_EXE_please"))
        .current_dir(root.path())
        .args(["run", "--at", "check", "--plan", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stdout).contains("PLEASE_CHANGE_BASE"));
}

fn prepare_with_scope_limit(setting: Option<usize>, files: usize) -> anyhow::Result<()> {
    let root = fixture();
    review(
        root.path(),
        "names",
        "pre-commit",
        "include_content = false\n",
    );
    if let Some(limit) = setting {
        let config = root.path().join(".please/config.toml");
        let text = fs::read_to_string(&config).unwrap();
        assert!(text.contains("[review]\nmax_scope_files = 200"));
        fs::write(
            config,
            text.replace(
                "max_scope_files = 200",
                &format!("max_scope_files = {limit}"),
            ),
        )
        .unwrap();
    }
    support::commit_all(root.path());
    for i in 0..files {
        write(root.path(), &format!("f{i}"), "x\n");
    }
    support::stage_all(root.path());
    let project = config::load(root.path())?;
    let snapshot = git_snapshot::capture(root.path()).unwrap();
    let changes = change_set::collect(root.path(), "pre-commit", None).unwrap();
    let active: Vec<_> = project.reviews.iter().collect();
    PreparedReviewInput::prepare(&project, &active, &snapshot, &changes).map(|_| ())
}

#[test]
fn scope_file_limit_defaults_to_200_and_is_configurable() {
    // @verifies REQ-0097: the file bound ends a review with ERROR naming review.max_scope_files and its effective limit.
    prepare_with_scope_limit(None, 200).unwrap();
    let error = prepare_with_scope_limit(None, 201).unwrap_err().to_string();
    assert!(error.contains("review.max_scope_files") && error.contains("limit of 200"));
    prepare_with_scope_limit(Some(1000), 1000).unwrap();
    let error = prepare_with_scope_limit(Some(1000), 1001)
        .unwrap_err()
        .to_string();
    assert!(error.contains("limit of 1000"), "{error}");
}

#[test]
fn scope_file_limit_outside_its_range_is_a_configuration_error() {
    // @verifies REQ-0097: out-of-range scope file limits are configuration errors, also for disabled reviews.
    prepare_with_scope_limit(Some(2000), 1).unwrap();
    for value in [0, 2001] {
        let error = prepare_with_scope_limit(Some(value), 1)
            .unwrap_err()
            .to_string();
        assert!(error.contains("review.max_scope_files"), "{error}");
    }
}

fn triggered_check(root: &Path, id: &str, point: &str, trigger: Option<&str>, extra: &str) {
    let trigger = trigger.map_or(String::new(), |pattern| {
        format!("[check.trigger]\nchanged_files = [{pattern:?}]\n")
    });
    write(
        root,
        &format!(".please/rules/checks/{id}/rule.toml"),
        &format!(
            "id = {id:?}\ndescription = 'Check'\nrun_at = [{point:?}]\n{extra}[check]\ncommand = 'true'\n{trigger}"
        ),
    );
}
fn selection(root: &Path, point: &str) -> (Vec<String>, Vec<(String, String)>) {
    let prepared = planner::build(&config::load(root).unwrap(), Some(point), false).unwrap();
    assert!(
        prepared.plan.executable(),
        "{:?}",
        prepared.plan.blocking_reasons
    );
    (
        prepared.plan.scheduled.into_iter().map(|r| r.id).collect(),
        prepared
            .plan
            .omitted
            .into_iter()
            .map(|o| (o.rule.id, o.reason))
            .collect(),
    )
}
fn omitted(id: &str) -> Vec<(String, String)> {
    vec![(id.into(), "trigger_not_matched".into())]
}

#[test]
fn check_triggers_select_checks_by_staged_files() {
    // @verifies REQ-0374: a triggered check runs at pre-commit only when a staged file matches; untriggered checks always run.
    let root = fixture();
    triggered_check(root.path(), "src", "pre-commit", Some("src/**"), "");
    triggered_check(root.path(), "all", "pre-commit", None, "");
    support::assert_rule_contract(
        &fs::read_to_string(root.path().join(".please/rules/checks/src/rule.toml")).unwrap(),
    );
    write(root.path(), "src/a.rs", "fn a() {}\n");
    write(root.path(), "docs/a.md", "# A\n");
    support::commit_all(root.path());
    write(root.path(), "docs/a.md", "# Changed\n");
    git(root.path(), &["add", "docs/a.md"]);
    assert_eq!(
        selection(root.path(), "pre-commit"),
        (vec!["all".into()], omitted("src"))
    );
    write(root.path(), "src/a.rs", "fn b() {}\n");
    git(root.path(), &["add", "src/a.rs"]);
    assert_eq!(
        selection(root.path(), "pre-commit"),
        (vec!["all".into(), "src".into()], vec![])
    );
}

#[test]
fn check_triggers_select_checks_by_pushed_files() {
    // @verifies REQ-0374: at pre-push a triggered check runs only when a file of the pushed commits matches.
    let root = fixture();
    triggered_check(root.path(), "src", "pre-push", Some("src/**"), "");
    write(root.path(), "src/a.rs", "fn a() {}\n");
    support::commit_all(root.path());
    let pushed = git(root.path(), &["rev-parse", "HEAD"]);
    git(
        root.path(),
        &["update-ref", "refs/remotes/origin/main", &pushed],
    );
    write(root.path(), "docs/a.md", "# A\n");
    support::commit_all(root.path());
    assert_eq!(selection(root.path(), "pre-push"), (vec![], omitted("src")));
    write(root.path(), "src/a.rs", "fn b() {}\n");
    support::commit_all(root.path());
    assert_eq!(
        selection(root.path(), "pre-push"),
        (vec!["src".into()], vec![])
    );
}

#[test]
fn check_triggers_are_ignored_where_no_change_is_checked() {
    // @verifies REQ-0374: at check a triggered check runs whatever changed.
    let root = fixture();
    triggered_check(root.path(), "src", "check", Some("src/**"), "");
    write(root.path(), "docs/a.md", "# A\n");
    support::commit_all(root.path());
    assert_eq!(
        selection(root.path(), "check"),
        (vec!["src".into()], vec![])
    );
}

#[test]
fn a_triggered_check_runs_when_the_changes_cannot_be_determined() {
    // @verifies REQ-0374: an unavailable pushed range runs the check instead of blocking the plan.
    let root = fixture();
    triggered_check(root.path(), "src", "pre-push", Some("src/**"), "");
    write(root.path(), "docs/a.md", "# A\n");
    support::commit_all(root.path());
    write(
        root.path(),
        ".git/refs/remotes/origin/main",
        &format!("{}\n", "1".repeat(40)),
    );
    assert!(change_set::collect(root.path(), "pre-push", None).is_err());
    assert_eq!(
        selection(root.path(), "pre-push"),
        (vec!["src".into()], vec![])
    );
}

#[test]
fn an_invalid_check_trigger_is_a_configuration_error() {
    // @verifies REQ-0171: check trigger patterns follow the same grammar as review triggers.
    let root = fixture();
    triggered_check(
        root.path(),
        "src",
        "pre-commit",
        Some("src/../x"),
        "enabled = false\n",
    );
    let error = format!("{:#}", config::load(root.path()).unwrap_err());
    assert!(error.contains("invalid changed_files pattern"), "{error}");
}

#[test]
fn a_selected_check_selects_its_prerequisites_whatever_their_triggers() {
    // @verifies REQ-0374: a prerequisite runs whenever a check depending on it runs, also through a chain of triggered checks.
    let root = fixture();
    triggered_check(root.path(), "build", "pre-commit", Some("src/**"), "");
    triggered_check(
        root.path(),
        "smoke",
        "pre-commit",
        Some("tests/**"),
        "depends_on = ['build']\n",
    );
    write(root.path(), "docs/a.md", "# A\n");
    support::stage_all(root.path());
    assert_eq!(
        selection(root.path(), "pre-commit"),
        (vec![], [omitted("build"), omitted("smoke")].concat())
    );
    write(root.path(), "tests/a.sh", "true\n");
    support::stage_all(root.path());
    assert_eq!(
        selection(root.path(), "pre-commit"),
        (vec!["build".into(), "smoke".into()], vec![])
    );
}

#[test]
fn an_untriggered_dependent_runs_with_its_prerequisite() {
    // @verifies REQ-0374: a dependent without triggers pulls in its triggered prerequisite, and the report stays consistent with an omitted check.
    let root = fixture();
    triggered_check(root.path(), "build", "pre-commit", Some("src/**"), "");
    triggered_check(root.path(), "lone", "pre-commit", Some("src/**"), "");
    triggered_check(
        root.path(),
        "after",
        "pre-commit",
        None,
        "depends_on = ['build']\n",
    );
    write(root.path(), "docs/a.md", "# A\n");
    support::stage_all(root.path());
    assert_eq!(
        selection(root.path(), "pre-commit"),
        (vec!["after".into(), "build".into()], omitted("lone"))
    );
    let please = || {
        let mut command = support::command(env!("CARGO_BIN_EXE_please"));
        command.current_dir(root.path());
        command
    };
    assert!(please().args(["sync", "--yes"]).status().unwrap().success());
    let out = please()
        .args(["run", "--at", "pre-commit"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{:?} {} {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report = please::report::read(root.path()).unwrap();
    let ran: Vec<_> = report.results.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ran, ["after", "build"]);
    support::assert_report_contract(&serde_json::to_value(&report).unwrap());
}

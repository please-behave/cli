//! EXT-002: independently distributed named adapter packages.
#![cfg(unix)]
mod support;
use please::{
    VerificationMode,
    adapter::Configured,
    config, external, planner,
    report::{self, Status},
};
use std::fmt::Write as _;
use std::{
    fs,
    path::{Path, PathBuf},
};

fn git(root: &Path, args: &[&str]) -> String {
    let result = support::command("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}
fn commit(root: &Path) -> String {
    git(root, &["add", "."]);
    git(root, &["commit", "--quiet", "-m", "test: record fixture"]);
    git(root, &["rev-parse", "HEAD"])
}
struct Fixture {
    _temporary: tempfile::TempDir,
    rules: PathBuf,
    adapters: PathBuf,
    consumer: PathBuf,
    cache: PathBuf,
    config: PathBuf,
    rules_ref: String,
    adapter_ref: String,
}
impl Fixture {
    fn new() -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let rules = root.join("Rules Repo");
        let adapters = root.join("Adapter Repo");
        let consumer = root.join("Consumer Repo");
        for path in [&rules, &adapters, &consumer] {
            fs::create_dir(path).unwrap();
            git(path, &["init", "--quiet"]);
        }
        support::write(
            &rules,
            "policy/ruleset.toml",
            "id = 'policy'\ndescription = 'Review evidence'\nrun_at = ['check']\nrules = ['rules/reviews/evidence']\n",
        );
        support::write(
            &rules,
            "rules/reviews/evidence/rule.toml",
            "id = 'evidence'\ndescription = 'Inspect evidence'\n[review]\nadapter = 'quality'\nprompt = 'prompt.md'\n",
        );
        support::write(
            &rules,
            "rules/reviews/evidence/prompt.md",
            "Inspect the provided evidence.\n",
        );
        support::write(
            &adapters,
            "packages/quality/adapter.toml",
            "command = 'python3'\nargs = ['@adapter/adapter.py', '@source/shared message.txt']\ntimeout_seconds = 5\n[parameters]\nmodel = 'offline-fixture'\n[requirements]\nexecutables = ['python3']\n",
        );
        support::write(&adapters, "shared message.txt", "shared resource\n");
        support::write(
            &adapters,
            "packages/quality/adapter.py",
            r"import json, pathlib, sys
request = json.load(sys.stdin)
assert pathlib.Path(sys.argv[1]).read_text() == 'shared resource\n'
assert request['reviews'][0]['parameters']['model'] == 'offline-fixture'
pathlib.Path('.git/adapter-called').write_text('called')
if len(sys.argv) > 2 and sys.argv[2] == 'tamper':
    pathlib.Path(__file__).write_text('# modified during invocation\n')
print(json.dumps({'protocol_version':1, 'reason':'Evidence inspected', 'findings':[{'message':'File inspected','path':'evidence','line':1}]}))
",
        );
        let rules_ref = commit(&rules);
        let adapter_ref = commit(&adapters);
        support::init_fixture(&consumer);
        support::commit_all(&consumer);
        fs::remove_dir_all(consumer.join(".please/rules/checks")).unwrap();
        fs::remove_dir_all(consumer.join(".please/rules/reviews")).unwrap();
        support::write(&consumer, "evidence", "Verified evidence\n");
        support::write(&consumer, ".gitignore", ".please/reports/\n");
        let fixture = Self {
            _temporary: temporary,
            rules,
            adapters,
            consumer,
            cache: root.join("cache"),
            config: root.join("config"),
            rules_ref,
            adapter_ref,
        };
        fixture.configure(true, true);
        fixture
    }
    fn configure(&self, rules: bool, adapter: bool) {
        let mut text = "project = 'Adapter consumer'\n".to_owned();
        support::trust(&self.config, &self.rules);
        support::trust(&self.config, &self.adapters);
        if rules {
            _ = writeln!(
                text,
                "[[imports]]\ngit = {:?}\npath = 'policy'\nref = {:?}",
                self.rules.to_str().unwrap(),
                self.rules_ref
            );
        }
        if adapter {
            _ = writeln!(
                text,
                "[[adapter_imports]]\nid = 'quality'\ngit = {:?}\npath = 'packages/quality'\nref = {:?}",
                self.adapters.to_str().unwrap(),
                self.adapter_ref
            );
        }
        support::write(&self.consumer, ".please/config.toml", &text);
    }
    fn load(&self, refresh: bool) -> anyhow::Result<config::Project> {
        external::load(
            &self.consumer,
            refresh,
            Some(&self.cache),
            Some(&support::trust_store(&self.config)),
        )
    }
    fn cached(&self, project: &config::Project) -> PathBuf {
        let origin = &project.external_adapters["quality"].origin;
        self.cache
            .join("git")
            .join(&origin.repository)
            .join(&origin.commit)
            .join("contents")
    }
}

fn execute(project: config::Project) -> report::Report {
    please::verify_project_at(
        project,
        &Configured,
        VerificationMode::AllRules,
        Some("check"),
        &mut |_| {},
    )
    .unwrap()
}

#[test]
fn separate_adapter_and_ruleset_repositories_run_offline() {
    // @verifies REQ-0196: serialized plans and reports retain sanitized rule and adapter provenance without source selectors or cache paths.
    // @verifies REQ-0206, REQ-0208: independently imported adapters and rules execute from the offline cache.
    let f = Fixture::new();
    let project = f.load(true).unwrap();
    assert_eq!(project.adapters.len(), 1);
    let plan = planner::build(&project, Some("check"), false).unwrap().plan;
    support::assert_plan_contract(&serde_json::to_value(&plan).unwrap());
    assert_eq!(
        plan.scheduled[0].adapter_origin.as_ref().unwrap().commit,
        f.adapter_ref
    );
    assert_eq!(
        plan.scheduled[0].adapter_profile.as_ref().unwrap().args[0],
        "@adapter/adapter.py"
    );
    fs::rename(&f.rules, f.rules.with_extension("offline")).unwrap();
    fs::rename(&f.adapters, f.adapters.with_extension("offline")).unwrap();
    let report = execute(f.load(false).unwrap());
    support::assert_report_contract(&serde_json::to_value(&report).unwrap());
    assert_eq!(report.overall, Status::Pass, "{:?}", report.results);
    assert_eq!(report.plan.plan_id, plan.plan_id);
    for plan in [&plan, &report.plan] {
        let rule = &plan.scheduled[0];
        for (origin, selected_path, revision) in [
            (
                rule.origin.as_ref().unwrap().external.as_ref().unwrap(),
                "policy",
                &f.rules_ref,
            ),
            (
                rule.adapter_origin.as_ref().unwrap(),
                "packages/quality",
                &f.adapter_ref,
            ),
        ] {
            assert_eq!(origin.path, selected_path);
            assert_eq!(&origin.reference, revision);
            assert_eq!(&origin.commit, revision);
            assert_eq!(origin.repository.len(), 64);
            assert!(
                origin
                    .repository
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
            );
        }
    }
    for serialized in [
        serde_json::to_string(&plan).unwrap(),
        serde_json::to_string(&report).unwrap(),
    ] {
        assert!(!serialized.contains(f.cache.to_str().unwrap()));
        for selector in [&f.rules, &f.adapters] {
            assert!(!serialized.contains(selector.to_str().unwrap()));
        }
    }
    assert!(f.consumer.join(".git/adapter-called").is_file());
    assert!(
        !f.consumer
            .join(".please/adapters/quality/adapter.toml")
            .exists()
    );
    assert!(!f.consumer.join(".please/adapters").exists());
    assert_eq!(report::read(&f.consumer).unwrap().overall, Status::Pass);
    assert!(
        please::terminal::render_details(&report, false)
            .contains("Adapter profile source: quality")
    );
}

#[test]
fn shared_repository_and_independent_revisions_are_supported() {
    // @verifies REQ-0213: changing the selected adapter revision changes the plan identity.
    let mut f = Fixture::new();
    support::write(
        &f.rules,
        "packages/quality/adapter.toml",
        &fs::read_to_string(f.adapters.join("packages/quality/adapter.toml")).unwrap(),
    );
    support::write(
        &f.rules,
        "packages/quality/adapter.py",
        &fs::read_to_string(f.adapters.join("packages/quality/adapter.py")).unwrap(),
    );
    support::write(&f.rules, "shared message.txt", "shared resource\n");
    f.rules_ref = commit(&f.rules);
    f.adapters = f.rules.clone();
    f.adapter_ref = f.rules_ref.clone();
    f.configure(true, true);
    let before = execute(f.load(true).unwrap());
    assert_eq!(before.overall, Status::Pass);
    assert_eq!(fs::read_dir(f.cache.join("git")).unwrap().count(), 1);
    let path = f.adapters.join("packages/quality/adapter.toml");
    fs::write(
        &path,
        fs::read_to_string(&path).unwrap() + "\n# A separately selected revision\n",
    )
    .unwrap();
    f.adapter_ref = commit(&f.adapters);
    f.configure(true, true);
    let after = execute(f.load(true).unwrap());
    assert_eq!(after.overall, Status::Pass);
    assert_ne!(before.plan.plan_id, after.plan.plan_id);
    assert_ne!(
        after.plan.scheduled[0]
            .origin
            .as_ref()
            .unwrap()
            .external
            .as_ref()
            .unwrap()
            .commit,
        after.plan.scheduled[0]
            .adapter_origin
            .as_ref()
            .unwrap()
            .commit
    );
}

#[test]
fn adapter_only_imports_need_no_rules_and_never_invoke_adapters() {
    // @verifies REQ-0209: a rule cannot infer an independent adapter import from its adapter name.
    let f = Fixture::new();
    f.configure(false, true);
    let project = f.load(true).unwrap();
    assert_eq!(project.adapters.len(), 1);
    assert!(project.rule_sets.is_empty());
    assert!(project.reviews.is_empty());
    assert!(!f.consumer.join(".git/adapter-called").exists());
    f.configure(false, false);
    f.load(true).unwrap();
    assert!(
        !f.consumer
            .join(".git/please/external-rule-sets.json")
            .exists()
    );
    f.configure(true, false);
    assert!(format!("{:#}", f.load(true).unwrap_err()).contains("unknown adapter profile"));
}

#[test]
fn collisions_and_unsafe_resources_fail_without_publishing_state() {
    // @verifies REQ-0210: duplicate independent adapter imports and local-adapter collisions fail without replacing state.
    let f = Fixture::new();
    f.load(true).unwrap();
    let state = f.consumer.join(".git/please/external-rule-sets.json");
    let previous = fs::read(&state).unwrap();
    let central = f.consumer.join(".please/config.toml");
    let original = fs::read_to_string(&central).unwrap();
    let repeated = original.split_once("[[adapter_imports]]").unwrap().1;
    fs::write(
        &central,
        format!("{original}\n[[adapter_imports]]{repeated}"),
    )
    .unwrap();
    assert!(f.load(true).is_err());
    assert_eq!(fs::read(&state).unwrap(), previous);
    fs::write(&central, original).unwrap();
    support::write(
        &f.consumer,
        ".please/adapters/quality/adapter.toml",
        "command = 'unused'\ntimeout_seconds = 5\n",
    );
    assert!(format!("{:#}", f.load(true).unwrap_err()).contains("duplicate adapter"));
    fs::remove_dir_all(f.consumer.join(".please/adapters/quality")).unwrap();
    for token in [
        "@adapter/../adapter.py",
        "@source/../adapter.py",
        "@adapter//absolute",
        "@unknown/adapter.py",
        "@adapter/missing",
        "@adapter",
    ] {
        let path = f.adapters.join("packages/quality/adapter.toml");
        support::write_fixture(
            &path,
            format!("command = 'python3'\nargs = [{token:?}]\ntimeout_seconds = 5\n"),
        )
        .unwrap();
        let revision = commit(&f.adapters);
        let text = fs::read_to_string(&central)
            .unwrap()
            .replace(&f.adapter_ref, &revision);
        fs::write(&central, &text).unwrap();
        assert!(f.load(true).is_err(), "accepted {token}");
        assert_eq!(fs::read(&state).unwrap(), previous);
        fs::write(&central, text.replace(&revision, &f.adapter_ref)).unwrap();
    }
    assert!(f.load(false).is_ok());
    assert!(!f.consumer.join(".git/adapter-called").exists());
}

#[test]
fn unused_imported_adapters_still_validate_every_resource_reference() {
    // @verifies REQ-0212: malformed, missing and symlink resources fail even without a consuming review.
    for token in [
        "@unknown/adapter.py",
        "@adapter//absolute",
        "@source/../adapter.py",
        "@adapter/missing",
        "@adapter/link.py",
    ] {
        let mut f = Fixture::new();
        std::os::unix::fs::symlink("adapter.py", f.adapters.join("packages/quality/link.py"))
            .unwrap();
        support::write(
            &f.adapters,
            "packages/quality/adapter.toml",
            &format!("command = 'python3'\nargs = [{token:?}]\ntimeout_seconds = 5\n"),
        );
        f.adapter_ref = commit(&f.adapters);
        f.configure(false, true);
        assert!(
            f.load(true).is_err(),
            "accepted unused adapter reference {token}"
        );
        assert!(!f.consumer.join(".git/adapter-called").exists());
        assert!(
            !f.consumer
                .join(".git/please/external-rule-sets.json")
                .exists()
        );
    }
}

#[test]
fn cached_adapter_tampering_is_fatal_even_for_advisory_reviews() {
    // @verifies REQ-0207: cached adapter tampering after loading prevents launch even for advisory reviews.
    let f = Fixture::new();
    let project = f.load(true).unwrap();
    let path = f.cached(&project).join("packages/quality/adapter.py");
    fs::write(&path, "# changed after loading\n").unwrap();
    assert!(f.load(false).is_err());
    let mut project = project;
    project.reviews[0].blocking = false;
    let report = execute(project);
    assert_eq!(report.overall, Status::Error);
    assert!(
        report
            .results
            .iter()
            .any(|r| r.configuration_error && r.status == Status::Error)
    );
    assert!(!f.consumer.join(".git/adapter-called").exists());
}

#[test]
fn adapter_changes_during_execution_invalidate_the_verdict() {
    let mut f = Fixture::new();
    let path = f.adapters.join("packages/quality/adapter.toml");
    let text = fs::read_to_string(&path).unwrap().replace(
        "'@source/shared message.txt'",
        "'@source/shared message.txt', 'tamper'",
    );
    fs::write(path, text).unwrap();
    f.adapter_ref = commit(&f.adapters);
    f.configure(true, true);
    let mut project = f.load(true).unwrap();
    project.reviews[0].blocking = false;
    let report = execute(project);
    assert!(f.consumer.join(".git/adapter-called").exists());
    assert_eq!(report.overall, Status::Error);
    assert!(report.results.iter().any(|r| r.configuration_error));
}

#[test]
fn imported_adapter_symlinks_are_rejected() {
    let mut f = Fixture::new();
    std::os::unix::fs::symlink("adapter.py", f.adapters.join("packages/quality/link.py")).unwrap();
    let path = f.adapters.join("packages/quality/adapter.toml");
    fs::write(
        &path,
        fs::read_to_string(&path)
            .unwrap()
            .replace("@adapter/adapter.py", "@adapter/link.py"),
    )
    .unwrap();
    f.adapter_ref = commit(&f.adapters);
    f.configure(true, true);
    assert!(f.load(true).is_err());
    assert!(!f.consumer.join(".git/adapter-called").exists());
}

#[test]
fn executable_references_and_literal_arguments_preserve_token_boundaries() {
    // @verifies REQ-0211: adapter, source and repository references resolve in adapter commands, arguments and executable requirements.
    // @verifies REQ-0015: @@ arguments of an adapter stay literal with one @ removed.
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new();
    let adapter = f.adapters.join("packages/quality/adapter.py");
    let text = fs::read_to_string(&adapter).unwrap().replace(
        "request = json.load(sys.stdin)",
        "assert sys.argv[2:5] == ['@literal', '--value=@adapter/not-a-reference', '$HOME']\nassert pathlib.Path(sys.argv[5]).read_text() == 'consumer data\\n'\nrequest = json.load(sys.stdin)",
    );
    fs::write(&adapter, format!("#!/usr/bin/env python3\n{text}")).unwrap();
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o755)).unwrap();
    support::write(&f.consumer, "consumer data.txt", "consumer data\n");
    support::write(
        &f.adapters,
        "packages/quality/adapter.toml",
        "command = '@adapter/adapter.py'\nargs = ['@source/shared message.txt', '@@literal', '--value=@adapter/not-a-reference', '$HOME', '@repo/consumer data.txt']\ntimeout_seconds = 5\n[parameters]\nmodel = 'offline-fixture'\n[requirements]\nexecutables = ['@adapter/adapter.py', 'python3']\n",
    );
    f.adapter_ref = commit(&f.adapters);
    f.configure(true, true);
    let report = execute(f.load(true).unwrap());
    assert_eq!(report.overall, Status::Pass, "{:?}", report.results);
}

#[test]
fn imported_message_review_uses_an_independent_cached_adapter() {
    let mut f = Fixture::new();
    support::write(
        &f.rules,
        "policy/ruleset.toml",
        "id = 'policy'\ndescription = 'Commit wording'\nrun_at = ['commit-msg']\nrules = ['rules/reviews/evidence']\n",
    );
    support::write(
        &f.rules,
        "rules/reviews/evidence/rule.toml",
        "id = 'evidence'\ndescription = 'Inspect message'\n[review]\nadapter = 'quality'\nprompt = 'prompt.md'\n",
    );
    support::write(
        &f.adapters,
        "packages/quality/adapter.py",
        r"import json, sys
request = json.load(sys.stdin)
assert request['input']['commit_message']['lines'][0] == {'number': 1, 'text': 'fix: preserve focus'}
print(json.dumps({'protocol_version':1,'reason':'Message inspected','findings':[{'path':None,'line':3,'message':'Specific imperative summary'}]}))
",
    );
    f.rules_ref = commit(&f.rules);
    f.adapter_ref = commit(&f.adapters);
    f.configure(true, true);
    let project = f.load(true).unwrap();
    please::reconciliation::reconcile(&project, &mut |_| Ok(true)).unwrap();
    support::write(
        &f.consumer,
        ".git/message",
        "fix: preserve focus\n\nUnsent body\n",
    );
    support::write(&f.consumer, "change", "changed\n");
    support::stage_all(&f.consumer);
    let (hook, _) = please::reconciliation::prepare(
        &project,
        Some(please::reconciliation::HookInvocation {
            event: "commit-msg".into(),
            path: f.consumer.join(".git/hooks/commit-msg"),
            arguments: vec![".git/message".into()],
        }),
        Some("commit-msg"),
        false,
    )
    .unwrap();
    let report = please::verify_project_with_context(
        project,
        &Configured,
        VerificationMode::AllRules,
        Some("commit-msg"),
        hook.as_ref(),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(report.overall, Status::Pass, "{:?}", report.results);
    assert!(report.plan.scheduled[0].adapter_origin.is_some());
    assert_eq!(
        report.plan.input.commit_message.as_deref(),
        Some("fix: preserve focus\n\nUnsent body")
    );
    assert!(!f.consumer.join(".please/adapters").exists());
}

#[test]
fn independent_adapter_imports_require_a_header() {
    // @verifies REQ-0284, REQ-0331
    let mut f = Fixture::new();
    let path = "packages/quality/adapter.toml";
    let full = f.adapters.join(path);
    let definition = fs::read_to_string(&full).unwrap();
    let (_, body) = definition.split_once("format = 2\n").unwrap();
    fs::write(full, body).unwrap();
    f.adapter_ref = commit(&f.adapters);
    f.configure(true, true);

    let error = format!("{:#}", f.load(true).unwrap_err());
    assert!(
        error.contains(path) && error.contains("#migrate-from-format-1"),
        "{error}"
    );
}

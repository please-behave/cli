mod support;
use please::{
    adapter::{Adapter, Request},
    config, external, planner,
    report::{self, Status},
};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::{
    fs,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

use support::write;
fn git(root: &Path, args: &[&str]) -> String {
    let out = support::command("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}
fn project() -> TempDir {
    let d = tempfile::tempdir().unwrap();
    git(d.path(), &["init", "--quiet", "--initial-branch=main"]);
    write(
        d.path(),
        ".please/config.toml",
        "project = 'My_App'\n[execution_points]\ncustom = ['release']\n",
    );
    write(d.path(), "README.md", "# My_App\n");
    support::configure_adapter(d.path());
    support::commit_all(d.path());
    d
}
fn check(root: &Path, id: &str, attributes: &str, implementation: &str, script: &str) {
    write(
        root,
        &format!(".please/rules/checks/{id}/rule.toml"),
        &format!(
            "id = {id:?}\ndescription = 'Test check'\n{attributes}\n[check]\n{implementation}\n"
        ),
    );
    write(root, &format!(".please/rules/checks/{id}/index.sh"), script);
}
fn review(root: &Path, attributes: &str) {
    write(
        root,
        ".please/rules/reviews/design/rule.toml",
        &format!(
            "id = 'design'\ndescription = 'Review design'\n{attributes}\n[review]\nprompt = 'prompt.md'\n"
        ),
    );
    write(
        root,
        ".please/rules/reviews/design/prompt.md",
        "Inspect documented expectations.\n",
    );
}
fn error(root: &Path) -> String {
    format!("{:#}", config::load(root).unwrap_err())
}
struct Never;
impl Adapter for Never {
    fn review(&self, _: &Request<'_>) -> anyhow::Result<String> {
        panic!("unexpected adapter call")
    }
}
struct Mock(&'static str);
impl Adapter for Mock {
    fn review(&self, request: &Request<'_>) -> anyhow::Result<String> {
        assert_eq!(
            request.reviews[0].text,
            "Inspect documented expectations.\n"
        );
        if self.0 == "unavailable" {
            anyhow::bail!("adapter unavailable");
        }
        if self.0 == "invalid" {
            return Ok("invalid JSON".into());
        }
        Ok(serde_json::json!({"reviews": [{"id": request.reviews[0].id, "status": self.0,
            "reason": "Documented behavior", "findings": [{"message": "Evidence", "path": "README.md", "line": 1}]}]}).to_string())
    }
}

#[test]
// @verifies REQ-0283: unrelated TOML and supporting rule data are not parsed as configuration.
fn fixed_discovery_and_defaults() {
    let d = project();
    assert!(config::load(d.path()).unwrap().checks.is_empty());
    check(
        d.path(),
        "readme",
        "run_at = ['check']",
        "command = '@rule/index.sh'",
        "exit 0\n",
    );
    // Supporting data and unrelated TOML documents are never parsed as governance.
    write(
        d.path(),
        ".please/rules/checks/readme/gitleaks.toml",
        "arbitrary data, not TOML",
    );
    write(d.path(), ".please/arbitrary/invalid.toml", "not TOML");
    let p = config::load(d.path()).unwrap();
    assert!(p.checks[0].enabled);
    assert_eq!(p.checks[0].timeout_seconds, 30);
    let plan = planner::build(&p, Some("check"), false).unwrap().plan;
    assert_eq!(plan.plan_schema_version, 2);
    assert_eq!(plan.scheduled.len(), 1);
    assert!(plan.scheduled[0].blocking);
    write(
        d.path(),
        ".please/rules/checks/readme/gitleaks.toml",
        "changed bundled data",
    );
    let changed = config::load(d.path()).unwrap();
    assert_ne!(
        plan.plan_id,
        planner::build(&changed, Some("check"), false)
            .unwrap()
            .plan
            .plan_id
    );
}

#[test]
fn strict_configuration_and_implementation_validation() {
    // @verifies REQ-0143: an enabled rule without an effective execution point is rejected.
    // @verifies REQ-0284: unknown fields and invalid rule configuration are rejected during loading.
    for (attributes, implementation) in [
        ("run_at = ['unknown']", "command = '@rule/index.sh'"),
        (
            "run_at = ['check']\nunknown = true",
            "command = '@rule/index.sh'",
        ),
        (
            "run_at = ['check']",
            "command = '@rule/index.sh'\nunknown = true",
        ),
        ("run_at = ['check']", "command = ''"),
        (
            "run_at = ['check']",
            "command = '@rule/index.sh'\ntimeout_seconds = 0",
        ),
        ("", "command = '@rule/index.sh'"),
    ] {
        let d = project();
        check(d.path(), "readme", attributes, implementation, "exit 0");
        assert!(
            config::load(d.path()).is_err(),
            "{attributes}: {implementation}"
        );
    }
    let d = project();
    for text in [
        "version = 4\nproject = 'My_App'",
        "version = 3\nproject = 'My_App'",
        "version = 99\nproject = 'My_App'",
        "project = 'My_App'\nunknown = true",
        "project = 'My_App'\n[[checks]]\nid = 'legacy'",
    ] {
        write(d.path(), ".please/config.toml", text);
        assert!(config::load(d.path()).is_err());
    }
}

#[test]
fn definitions_are_required_but_disabled_implementations_may_be_missing() {
    let d = project();
    fs::create_dir_all(d.path().join(".please/rules/checks/readme")).unwrap();
    assert!(error(d.path()).contains("rule.toml"));
    check(
        d.path(),
        "readme",
        "enabled = false",
        "command = 'sh @rule/missing.sh'",
        "exit 0",
    );
    assert!(config::load(d.path()).is_ok());
    fs::remove_dir_all(d.path().join(".please/rules/checks")).unwrap();
    fs::create_dir_all(d.path().join(".please/rules/reviews/design")).unwrap();
    assert!(error(d.path()).contains("rule.toml"));
    review(d.path(), "enabled = false");
    fs::remove_file(d.path().join(".please/rules/reviews/design/prompt.md")).unwrap();
    assert!(config::load(d.path()).is_ok());
}

#[test]
// @verifies REQ-0286: prompt names reject empty names, separators, absolute paths and traversal.
fn resource_filenames_are_confined() {
    for name in [
        "",
        ".",
        "..",
        "../index.sh",
        "/tmp/index.sh",
        "scripts/../index.sh",
        "C:/index.sh",
        "helpers\\index.sh",
        "C:\\index.sh",
    ] {
        let d = project();
        review(d.path(), "run_at = ['check']");
        let path = d.path().join(".please/rules/reviews/design/rule.toml");
        fs::write(
            &path,
            fs::read_to_string(&path)
                .unwrap()
                .replace("'prompt.md'", &format!("{name:?}")),
        )
        .unwrap();
        assert!(config::load(d.path()).is_err(), "accepted prompt {name:?}");
    }
    let d = project();
    review(d.path(), "run_at = ['check']");
    write(
        d.path(),
        ".please/rules/reviews/design/rule.toml",
        "id = 'design'\ndescription = 'Review'\nrun_at = ['check']\n[review]\nprompt = 'scripts/prompt.md'\n",
    );
    assert!(config::load(d.path()).is_err());
}

#[test]
fn local_sets_override_union_and_validate_scope() {
    // @verifies REQ-0135: rule sets reject enabled and blocking overrides.
    let d = project();
    check(
        d.path(),
        "readme",
        "run_at = ['pre-commit']",
        "command = '@rule/index.sh'",
        "exit 0",
    );
    for (set, at) in [("repository", "check"), ("software", "release")] {
        write(
            d.path(),
            &format!(".please/rulesets/{set}/ruleset.toml"),
            &format!(
                "id = {set:?}\ndescription = 'Reusable rules'\nrules = ['.please/rules/checks/readme']\nrun_at = [{at:?}]"
            ),
        );
    }
    let p = config::load(d.path()).unwrap();
    assert_eq!(
        p.effective.rules["readme"]
            .execution_points
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["check", "release"]
    );
    assert_eq!(
        planner::build(&p, Some("check"), false)
            .unwrap()
            .plan
            .scheduled
            .len(),
        1
    );
    assert!(
        planner::build(&p, Some("pre-commit"), false)
            .unwrap()
            .plan
            .scheduled
            .is_empty()
    );
    let path = ".please/rulesets/repository/ruleset.toml";
    let original = fs::read_to_string(d.path().join(path)).unwrap();
    for attribute in [
        "enabled = true",
        "blocking = false",
        "git = 'source'",
        "path = 'source'",
        "ref = 'main'",
    ] {
        write(d.path(), path, &format!("{original}\n{attribute}"));
        assert!(config::load(d.path()).is_err(), "accepted {attribute}");
    }
    write(
        d.path(),
        path,
        &original.replace("'.please/rules/checks/readme'", "'missing'"),
    );
    assert!(config::load(d.path()).is_err());
    write(
        d.path(),
        path,
        &original.replace("'.please/rules/checks/readme'", "'software'"),
    );
    assert!(config::load(d.path()).is_err());
}

#[test]
fn duplicate_ids_and_exactly_one_implementation() {
    // @verifies REQ-0134: a rule declaring both check and review implementations is rejected.
    let d = project();
    check(
        d.path(),
        "design",
        "run_at = ['check']",
        "command = '@rule/index.sh'",
        "exit 0",
    );
    review(d.path(), "run_at = ['check']");
    assert!(error(d.path()).contains("duplicate"));
    fs::remove_dir_all(d.path().join(".please/rules/reviews")).unwrap();
    let path = ".please/rules/checks/design/rule.toml";
    let original = fs::read_to_string(d.path().join(path)).unwrap();
    write(
        d.path(),
        path,
        &format!("{original}\n[review]\nprompt = 'prompt.md'"),
    );
    assert!(config::load(d.path()).is_err());
}

#[cfg(unix)]
#[test]
fn direct_and_interpreter_execution_keep_consumer_and_resources() {
    use std::os::unix::fs::PermissionsExt;
    for interpreter in ["", "sh "] {
        let d = project();
        check(
            d.path(),
            "readme",
            "run_at = ['check']",
            &format!("command = '{interpreter}@rule/index.sh @rule/data.txt'"),
            "#!/bin/sh\ntest -s README.md || exit 1\ncat \"$1\"\n",
        );
        write(
            d.path(),
            ".please/rules/checks/readme/data.txt",
            "bundled data\n",
        );
        if interpreter.is_empty() {
            fs::set_permissions(
                d.path().join(".please/rules/checks/readme/index.sh"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let p = config::load(d.path()).unwrap();
        let result = please::verify_project_at(
            p,
            &Never,
            please::VerificationMode::AllRules,
            Some("check"),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(result.overall, Status::Pass);
        assert_eq!(
            result.results[0].stdout.as_ref().unwrap().text,
            "bundled data\n"
        );
        report::read(d.path()).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn blocking_failures_errors_and_disabled_rules() {
    // @verifies REQ-0025, REQ-0026: spawn failures and timeouts are ERROR; FAIL and ERROR prevent overall success.
    for (implementation, script, expected) in [
        ("command = 'sh @rule/index.sh'", "exit 1", Status::Fail),
        ("command = 'sh @rule/index.sh'", "exit 2", Status::Error),
        (
            "command = 'please-missing-interpreter @rule/index.sh'",
            "exit 0",
            Status::Error,
        ),
        (
            "command = 'sh @rule/index.sh'\ntimeout_seconds = 1",
            "sleep 4",
            Status::Error,
        ),
        ("command = '@rule/index.sh'", "exit 0", Status::Error),
    ] {
        let d = project();
        check(
            d.path(),
            "readme",
            "run_at = ['pre-push']",
            implementation,
            script,
        );
        let result = please::verify(d.path(), &Never).unwrap();
        assert_eq!(result.overall, expected, "{implementation} {script}");
        assert_eq!(result.results[0].status, expected);
        let saved = report::read(d.path()).unwrap();
        assert_eq!(saved.schema_version, 2);
        assert!(saved.results[0].blocking);
    }
    let d = project();
    check(
        d.path(),
        "readme",
        "enabled = false",
        "command = '@rule/index.sh'",
        "exit 1",
    );
    let p = config::load(d.path()).unwrap();
    let plan = planner::build(&p, None, false).unwrap().plan;
    assert!(plan.scheduled.is_empty());
    assert_eq!(plan.disabled_rules[0].id, "readme");
    let result = please::verify(d.path(), &Never).unwrap();
    assert!(result.results.is_empty());
}

#[test]
fn reviews_preserve_adapter_contract_and_nonblocking_failures() {
    // @verifies REQ-0102: reviews block by default and explicit advisory configuration permits success.
    for (attributes, verdict, expected) in [
        ("", "PASS", Status::Pass),
        ("", "FAIL", Status::Fail),
        ("blocking = false", "FAIL", Status::Pass),
        ("blocking = false", "ERROR", Status::Pass),
        ("blocking = false", "unavailable", Status::Pass),
        ("blocking = false", "invalid", Status::Pass),
    ] {
        let d = project();
        review(d.path(), &format!("run_at = ['pre-push']\n{attributes}"));
        let result = please::verify(d.path(), &Mock(verdict)).unwrap();
        assert_eq!(result.overall, expected, "{verdict}");
        report::read(d.path()).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn failed_check_prevents_reviews() {
    // @verifies REQ-0067: gated reviews are NOT_RUN with a check-phase reason.
    let d = project();
    check(
        d.path(),
        "readme",
        "run_at = ['pre-push']",
        "command = 'sh @rule/index.sh'",
        "exit 1",
    );
    review(d.path(), "run_at = ['pre-push']");
    let result = please::verify(d.path(), &Mock("PASS")).unwrap();
    assert_eq!(result.overall, Status::Fail);
    assert_eq!(result.results[1].status, Status::NotRun);
    assert!(result.results[1].reason.contains("check phase"));
}

#[test]
fn checks_reject_a_blocking_property() {
    // @verifies REQ-0027: a check cannot declare a blocking property.
    for attribute in ["blocking = false", "blocking = true"] {
        let d = project();
        check(
            d.path(),
            "readme",
            &format!("run_at = ['pre-push']\n{attribute}"),
            "command = '@rule/index.sh'",
            "exit 0",
        );
        let error = config::load(d.path()).unwrap_err();
        assert!(format!("{error:#}").contains("blocking"), "{attribute}");
    }
}

#[cfg(unix)]
#[test]
// @verifies REQ-0286: a review prompt symlink is rejected during configuration loading.
fn all_designated_paths_reject_symlinks() {
    use std::os::unix::fs::symlink;
    for relative in [
        "rules/checks/readme/index.sh",
        "rules/checks/readme/rule.toml",
        "rules/checks/readme",
        "rules/checks",
        "config.toml",
        "rules/reviews/design/prompt.md",
        "rules/reviews/design/rule.toml",
        "rules/reviews/design",
        "rules/reviews",
    ] {
        let d = project();
        check(
            d.path(),
            "readme",
            "run_at = ['check']",
            "command = '@rule/index.sh'",
            "exit 0",
        );
        review(d.path(), "run_at = ['check']");
        let source = d.path().join(".please").join(relative);
        let outside = d.path().join("outside");
        fs::rename(&source, &outside).unwrap();
        symlink(&outside, &source).unwrap();
        if relative == "rules/checks/readme/index.sh" {
            let p = config::load(d.path()).unwrap();
            assert_eq!(
                please::checks::execute(&p, &p.checks[0]).status,
                Status::Error
            );
        } else {
            assert!(config::load(d.path()).is_err(), "followed {relative}");
        }
    }
}

struct External {
    _temp: TempDir,
    root: PathBuf,
    remote: PathBuf,
    cache: PathBuf,
    config: TempDir,
}
impl External {
    fn new() -> Self {
        let d = project();
        let root = d.path().canonicalize().unwrap();
        let remote = root.join("remote");
        let cache = root.join("cache");
        fs::create_dir(&remote).unwrap();
        fs::create_dir(&cache).unwrap();
        git(&remote, &["init", "--quiet", "--initial-branch=main"]);
        for name in ["repository", "software"] {
            write(
                &remote,
                &format!("{name}/ruleset.toml"),
                &format!(
                    "id = {name:?}\ndescription = 'Reusable set'\nrules = ['{name}/checks/readme']\nrun_at = ['check']"
                ),
            );
            write(
                &remote,
                &format!("{name}/checks/readme/rule.toml"),
                "id = 'readme'\ndescription = 'Consumer README'\n[check]\ncommand = 'sh @rule/index.sh @rule/data.txt'\n",
            );
            write(
                &remote,
                &format!("{name}/checks/readme/index.sh"),
                "test -s README.md || exit 1\ntest -s \"$1\" || exit 1\n",
            );
            write(
                &remote,
                &format!("{name}/checks/readme/data.txt"),
                "bundled resource\n",
            );
        }
        let f = Self {
            _temp: d,
            root,
            remote,
            cache,
            config: tempfile::tempdir().unwrap(),
        };
        f.commit();
        f
    }
    fn commit(&self) -> String {
        git(&self.remote, &["add", "."]);
        git(&self.remote, &["commit", "--quiet", "-m", "fixture"]);
        git(&self.remote, &["rev-parse", "HEAD"])
    }
    fn imports(&self, selections: &[(&str, &str)]) {
        let mut text = "project = 'My_App'\n[execution_points]\ncustom = []\n".to_string();
        support::trust(self.config.path(), &self.remote);
        for (path, reference) in selections {
            _ = writeln!(
                text,
                "[[imports]]\ngit = {:?}\npath = {path:?}\nref = {reference:?}",
                self.remote.to_str().unwrap()
            );
        }
        write(&self.root, ".please/config.toml", &text);
    }
    fn load(&self, refresh: bool) -> anyhow::Result<config::Project> {
        external::load(
            &self.root,
            refresh,
            Some(&self.cache),
            Some(&support::trust_store(self.config.path())),
        )
    }
}

#[cfg(unix)]
#[test]
fn external_refs_cache_offline_isolation_and_consumer_execution() {
    let f = External::new();
    git(&f.remote, &["tag", "v1.0.0"]);
    let commit = git(&f.remote, &["rev-parse", "HEAD"]);
    // Local and two external scopes all use the same rule ID without collision.
    check(
        &f.root,
        "readme",
        "run_at = ['check']",
        "command = 'sh @rule/index.sh'",
        "exit 0",
    );
    for reference in ["main", "v1.0.0", &commit] {
        f.imports(&[("repository", reference), ("software", reference)]);
        let p = f.load(true).unwrap();
        assert_eq!(p.checks.len(), 3);
        let origins: Vec<_> = p
            .effective
            .rules
            .values()
            .filter_map(|r| r.external.as_ref())
            .collect();
        assert_eq!(origins.len(), 2);
        assert!(origins.iter().all(|o| o.commit == commit));
        assert_eq!(p.checks.len(), 3);
        let p = f.load(false).unwrap();
        assert_eq!(
            planner::build(&p, Some("check"), false)
                .unwrap()
                .plan
                .scheduled
                .len(),
            3
        );
    }
    fs::rename(&f.remote, f.root.join("offline-remote")).unwrap();
    let p = f.load(false).unwrap();
    // Keep test fixture cache/remote contents outside the consumer snapshot.
    write(&f.root, ".gitignore", "cache/\noffline-remote/\n");
    let result = please::verify_project_at(
        p,
        &Never,
        please::VerificationMode::AllRules,
        Some("check"),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(result.overall, Status::Pass);
    assert_eq!(result.results.len(), 3);
    report::read(&f.root).unwrap();
}

#[test]
fn external_invalid_roots_import_overrides_and_scope_references_fail() {
    // @verifies REQ-0185: imported rule sets reject nested imports.
    // @verifies REQ-0186: the selected import directory must contain a rule set, not a project configuration.
    let f = External::new();
    f.imports(&[("missing", "main")]);
    assert!(f.load(true).is_err());
    f.imports(&[("repository", "main")]);
    let file = f.remote.join("repository/ruleset.toml");
    let original = fs::read_to_string(&file).unwrap();
    for suffix in [
        "\nproject = 'Consumer'",
        "\nimports = []",
        "\nenabled = true",
        "\nblocking = false",
    ] {
        fs::write(&file, format!("{original}{suffix}")).unwrap();
        f.commit();
        assert!(f.load(true).is_err(), "accepted {suffix}");
    }
    fs::write(
        &file,
        original.replace("repository/checks/readme", "repository/checks/missing"),
    )
    .unwrap();
    f.commit();
    assert!(f.load(true).is_err());
    fs::write(&file, &original).unwrap();
    // A selected directory without ruleset.toml is rejected, even with a config.toml.
    fs::rename(&file, f.remote.join("repository/config.toml")).unwrap();
    f.commit();
    let error = f.load(true).err().unwrap();
    assert!(format!("{error:#}").contains("ruleset.toml"));
    fs::rename(f.remote.join("repository/config.toml"), &file).unwrap();
    fs::remove_file(f.remote.join("repository/checks/readme/rule.toml")).unwrap();
    f.commit();
    assert!(f.load(true).is_err());
    let central = f.root.join(".please/config.toml");
    let text = fs::read_to_string(&central).unwrap();
    for extra in [
        "enabled = false",
        "run_at = ['check']",
        "id = 'override'",
        "blocking = false",
        "description = 'Override'",
    ] {
        fs::write(&central, format!("{text}{extra}\n")).unwrap();
        assert!(f.load(true).is_err(), "accepted import {extra}");
    }
}

#[test]
fn initialization_is_one_time() {
    let d = tempfile::tempdir().unwrap();
    git(d.path(), &["init", "--quiet"]);
    assert_eq!(please::init::init(d.path()).unwrap(), 9);
    config::load(d.path()).unwrap();
    assert!(
        fs::read_to_string(d.path().join(".please/config.toml"))
            .unwrap()
            .contains("kind = \"please-behave/project\"\nformat = 2")
    );
    assert!(
        d.path()
            .join(".please/rules/checks/always-ok/rule.toml")
            .is_file()
    );
    assert_eq!(
        please::init::init(d.path()).unwrap_err().to_string(),
        "Already initialized (.please/ exists)."
    );
    assert_eq!(
        please::verify(d.path(), &Never).unwrap().overall,
        Status::Pass
    );
    report::read(d.path()).unwrap();
}

#[test]
fn checks_only_reports_selected_reviews_as_not_run() {
    // @verifies REQ-0158, REQ-0159, REQ-0160: checks-only skips review execution and records the restriction.
    // A blocking review, with and without a trigger: checks-only needs no change base and
    // makes no adapter call; the review is NOT_RUN and the checks decide the result.
    for trigger in [false, true] {
        let d = project();
        review(d.path(), "run_at = ['pre-push']\nblocking = true");
        if trigger {
            let path = d.path().join(".please/rules/reviews/design/rule.toml");
            let text = fs::read_to_string(&path).unwrap();
            fs::write(
                &path,
                format!("{text}\n[review.trigger]\nchanged_files = ['README.md']\n"),
            )
            .unwrap();
        }
        let p = config::load(d.path()).unwrap();
        let plan = planner::build(&p, None, true).unwrap().plan;
        assert!(plan.executable());
        assert_eq!(plan.scheduled.len(), 1);
        let report = please::verify_project_with_mode(
            p,
            &Never,
            please::VerificationMode::ChecksOnly,
            &mut |_| {},
        )
        .unwrap();
        assert!(report.checks_only);
        assert_eq!(report.overall, Status::Pass);
        let [item] = &report.results[..] else {
            panic!("one review result expected")
        };
        assert_eq!(
            (item.kind.as_str(), item.status),
            ("review", Status::NotRun)
        );
        assert!(item.reason.contains("Checks only"));
        report::read(d.path()).unwrap();
    }
}

#[test]
fn prepared_input_is_shared_without_rereading_resources() {
    // @verifies REQ-0180: prepared review input survives removal of the original context and prompt files.
    let d = project();
    review(d.path(), "run_at = ['pre-push']");
    let path = d.path().join(".please/rules/reviews/design/rule.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        format!("{text}\n[[review.context]]\npath = 'README.md'\n"),
    )
    .unwrap();
    let p = config::load(d.path()).unwrap();
    let prepared = planner::build(&p, None, false).unwrap();
    let input = prepared.review_input.as_ref().unwrap();
    assert!(input.excerpts[0].text.contains("My_App"));
    // Rendering the prepared request performs no filesystem reread.
    fs::remove_file(d.path().join("README.md")).unwrap();
    fs::remove_file(d.path().join(".please/rules/reviews/design/prompt.md")).unwrap();
    assert!(input.excerpts[0].text.contains("My_App"));
    assert_eq!(p.reviews[0].text, "Inspect documented expectations.\n");
    let rendered = please::adapter::prompt(&Request {
        execution_point: "pre-push",
        parameters: &BTreeMap::default(),
        project: &p,
        reviews: &[&p.reviews[0]],
        snapshot: &prepared.snapshot,
        input,
    })
    .unwrap();
    assert!(rendered.contains("My_App"));
}

#[test]
fn saved_reports_reject_inconsistent_metadata() {
    // @verifies REQ-0260: missing results and inconsistent plan, blocking and outcome metadata invalidate reports.
    let d = project();
    review(d.path(), "run_at = ['pre-push']\nblocking = false");
    let r = please::verify(d.path(), &Mock("FAIL")).unwrap();
    let original = serde_json::to_value(r).unwrap();
    for case in ["missing-rule", "blocking", "point", "plan", "overall"] {
        let mut value = original.clone();
        match case {
            "missing-rule" => value["results"] = serde_json::json!([]),
            "blocking" => value["results"][0]["blocking"] = true.into(),
            "point" => value["plan"]["at"] = "release".into(),
            "plan" => value["plan"] = serde_json::Value::Null,
            _ => value["overall"] = "FAIL".into(),
        }
        write(d.path(), ".please/reports/1.json", &value.to_string());
        assert!(report::read(d.path()).is_err(), "accepted {case}");
    }
}

#[cfg(unix)]
#[test]
fn local_rules_share_entrypoints_with_independent_results() {
    // @verifies REQ-0021, REQ-0023: checks sharing a script keep their own results and plans accept references to missing paths.
    use std::os::unix::fs::PermissionsExt;
    for interpreter in ["", "sh "] {
        let d = project();
        write(
            d.path(),
            "scripts/shared.sh",
            "#!/bin/sh\ntest -s README.md || exit 2\ncat \"$1\"\nexit \"$2\"\n",
        );
        fs::set_permissions(
            d.path().join("scripts/shared.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        for (id, code) in [("pass", "0"), ("fail", "1"), ("error", "2")] {
            check(
                d.path(),
                id,
                &format!(
                    "run_at = ['check']\n[parameters.code]\ntype = 'string'\nvalue = '{code}'"
                ),
                &format!(
                    "command = '{interpreter}@source/scripts/shared.sh @rule/resource @param/code'"
                ),
                "exit 2",
            );
            write(d.path(), &format!(".please/rules/checks/{id}/resource"), id);
            // A rule-relative decoy must never override a source-relative path.
            write(
                d.path(),
                &format!(".please/rules/checks/{id}/scripts/shared.sh"),
                "exit 2",
            );
        }
        for (id, attributes) in [
            ("missing", "run_at = ['check']"),
            ("disabled", "enabled = false"),
        ] {
            check(
                d.path(),
                id,
                attributes,
                "command = 'sh @source/scripts/missing.sh'",
                "exit 0",
            );
            write(
                d.path(),
                &format!(".please/rules/checks/{id}/scripts/missing.sh"),
                "exit 0",
            );
        }
        let p = config::load(d.path()).unwrap();
        let shared: Vec<_> = p
            .checks
            .iter()
            .filter(|c| matches!(c.id.as_str(), "pass" | "fail" | "error"))
            .collect();
        assert!(shared.iter().all(|c| *c.command == *shared[0].command));
        let report = please::verify_project_at(
            p,
            &Never,
            please::VerificationMode::AllRules,
            Some("check"),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(report.overall, Status::Error);
        assert_eq!(report.results.len(), 4);
        for (id, status) in [
            ("pass", Status::Pass),
            ("fail", Status::Fail),
            ("error", Status::Error),
            ("missing", Status::Error),
        ] {
            let result = report.results.iter().find(|r| r.id == id).unwrap();
            assert_eq!(result.status, status, "{id}: {}", result.reason);
            if id == "missing" {
                assert!(result.reason.contains("scripts/missing.sh"));
            } else {
                assert_eq!(result.stdout.as_ref().unwrap().text, id);
                assert!(result.blocking);
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn shared_commands_reject_symlinks_at_execution() {
    // @verifies REQ-0019: references through symbolic links are rejected before each execution.
    use std::os::unix::fs::symlink;
    for target in [
        "scripts/shared.sh",
        "scripts",
        ".please/rules/checks/readme",
    ] {
        let d = project();
        let outside = tempfile::tempdir().unwrap();
        check(
            d.path(),
            "readme",
            "run_at = ['check']",
            "command = 'sh @source/scripts/shared.sh'",
            "exit 0",
        );
        write(d.path(), "scripts/shared.sh", "exit 0");
        let p = config::load(d.path()).unwrap();
        let original = d.path().join(target);
        let moved = outside.path().join("replacement");
        fs::rename(&original, &moved).unwrap();
        symlink(&moved, &original).unwrap();
        if target == ".please/rules/checks/readme" {
            assert!(config::load(d.path()).is_err());
        } else {
            let reloaded = config::load(d.path()).unwrap();
            assert_eq!(
                please::checks::execute(&reloaded, &reloaded.checks[0]).status,
                Status::Error,
                "accepted {target}"
            );
        }
        let result = please::checks::execute(&p, &p.checks[0]);
        assert_eq!(
            result.status,
            Status::Error,
            "accepted replacement of {target}"
        );
        assert!(result.stdout.is_none());
    }
    // Disabled rules still reject unsafe paths; missing files alone are allowed.
    let d = project();
    check(
        d.path(),
        "readme",
        "enabled = false",
        "command = '@source/scripts/shared.sh'",
        "exit 0",
    );
    symlink("../outside", d.path().join("scripts")).unwrap();
    let p = config::load(d.path()).unwrap();
    assert_eq!(
        please::checks::execute(&p, &p.checks[0]).status,
        Status::Error
    );
    fs::remove_file(d.path().join("scripts")).unwrap();
    fs::create_dir_all(d.path().join("scripts/shared.sh")).unwrap();
    let p = config::load(d.path()).unwrap();
    assert_eq!(
        please::checks::execute(&p, &p.checks[0]).status,
        Status::Error
    );
}

#[test]
fn shared_entrypoints_recheck_missing_and_nonregular_files_before_execution() {
    // @verifies REQ-0020: a reference to a missing or unusable path is an ERROR without fallback.
    for replace_with_directory in [false, true] {
        let d = project();
        check(
            d.path(),
            "readme",
            "run_at = ['check']",
            "command = '@source/scripts/shared.sh'",
            "exit 0",
        );
        write(d.path(), "scripts/shared.sh", "exit 0");
        let p = config::load(d.path()).unwrap();
        fs::remove_file(d.path().join("scripts/shared.sh")).unwrap();
        if replace_with_directory {
            fs::create_dir(d.path().join("scripts/shared.sh")).unwrap();
        }
        let result = please::checks::execute(&p, &p.checks[0]);
        assert_eq!(result.status, Status::Error);
        assert!(result.stdout.is_none());
    }
}

#[test]
fn string_commands_parse_arguments_without_a_shell() {
    // @verifies REQ-0003, REQ-0005: quoting and escaping rules split a command without shell interpretation.
    for (command, expected) in [
        (
            "python3 scripts/check-docs.py",
            vec!["python3", "scripts/check-docs.py"],
        ),
        (
            r#""tools/my tool" 'path with spaces' "two words""#,
            vec!["tools/my tool", "path with spaces", "two words"],
        ),
        (
            r#"tool '' "" pre"two words"post"#,
            vec!["tool", "", "", "pretwo wordspost"],
        ),
        (
            r#"tool path\ with\ spaces "a\"b" 'a\b' a\\b"#,
            vec!["tool", "path with spaces", "a\"b", "a\\b", "a\\b"],
        ),
        (
            r#"tool '$HOME `literal`' \$HOME "\$HOME" "|&;<>()#" \; *.md ~ [ab]?"#,
            vec![
                "tool",
                "$HOME `literal`",
                "$HOME",
                "$HOME",
                "|&;<>()#",
                ";",
                "*.md",
                "~",
                "[ab]?",
            ],
        ),
        (" \ttool\targument  ", vec!["tool", "argument"]),
    ] {
        let d = project();
        check(
            d.path(),
            "parse",
            "enabled = false",
            &format!("command = {}", serde_json::to_string(command).unwrap()),
            "exit 2",
        );
        let p = config::load(d.path()).unwrap();
        assert_eq!(&*p.checks[0].command, &expected, "{command}");
    }
}

#[test]
fn string_commands_reject_invalid_syntax() {
    // @verifies REQ-0004, REQ-0005, REQ-0017: shell syntax, unbalanced quoting and malformed reference paths are rejected, even for disabled checks.
    for command in [
        "",
        " \t ",
        "''",
        "\" \"",
        "tool 'unfinished",
        "tool \"unfinished",
        r"tool \",
        "tool @unknown/file",
        "tool @rule",
        "tool @rule/",
        "tool @source//file",
        "tool @repo/../outside",
        "tool @rule/../outside",
        "tool @source/a/../../outside",
        "tool @rule/./file",
        "tool @repo/C:/file",
        "tool '@source/dir\\file'",
        "tool @source//absolute",
        "tool @literal",
        "tool | other",
        "tool || other",
        "tool && other",
        "tool &",
        "tool; other",
        "tool > output",
        "tool < input",
        "tool $(other)",
        "tool `other`",
        "tool $HOME",
        "tool \"$HOME\"",
        "tool \"`other`\"",
        "(tool)",
        "tool # comment",
        "tool\nother",
        "tool\r\nother",
        "tool\0",
        "tool '\n'",
        "tool \\\nother",
    ] {
        let d = project();
        check(
            d.path(),
            "invalid",
            "enabled = false",
            &format!("command = {}", serde_json::to_string(command).unwrap()),
            "exit 0",
        );
        let message = error(d.path());
        assert!(
            message.contains(".please/rules/checks/invalid/rule.toml"),
            "{command:?}: {message}"
        );
        assert!(message.contains("command"), "{command:?}: {message}");
    }
}

#[test]
fn invalid_references_explain_supported_tokens_and_literal_escape() {
    // @verifies REQ-0018: all four reference error categories name the supported tokens and
    // literal escape when loading configuration, including disabled checks.
    for enabled in [true, false] {
        for (reference, diagnostic) in [
            ("@unknown/file", "unsupported reference"),
            ("@", "invalid reference"),
            ("@rule", "invalid reference"),
            ("@repo", "invalid reference"),
            ("@source", "invalid reference"),
            ("@param", "invalid reference"),
            ("@context/extra", "unsupported reference"),
            ("@param/", "invalid parameter reference"),
            ("@param/1bad", "invalid parameter reference"),
            ("@param/a/b", "invalid parameter reference"),
            ("@param/absent", "command refers to undeclared parameter"),
        ] {
            let d = project();
            check(
                d.path(),
                "invalid",
                &format!("enabled = {enabled}"),
                &format!("command = 'tool {reference}'"),
                "exit 0",
            );
            let message = error(d.path());
            for expected in [
                ".please/rules/checks/invalid/rule.toml",
                diagnostic,
                "@context",
                "@param/<name>",
                "@rule/",
                "@repo/",
                "@source/",
                "@@ for a literal @",
            ] {
                assert!(
                    message.contains(expected),
                    "{reference:?}, enabled={enabled}: missing {expected:?} in {message}"
                );
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn string_command_arguments_reach_the_process_unchanged() {
    // @verifies REQ-0003: operators, expansions and globs stay literal arguments.
    let d = project();
    write(
        d.path(),
        "scripts/argument probe.sh",
        "printf '<%s>\\n' \"$@\"\n",
    );
    check(
        d.path(),
        "arguments",
        "run_at = ['check']",
        r#"command = '''sh "scripts/argument probe.sh" "" 'two words' '$HOME $(touch unwanted) *.md' escaped\ space "a\"b"'''"#,
        "exit 2",
    );
    let p = config::load(d.path()).unwrap();
    let result = please::checks::execute(&p, &p.checks[0]);
    assert_eq!(result.status, Status::Pass, "{}", result.reason);
    assert_eq!(
        result.stdout.unwrap().text,
        "<>\n<two words>\n<$HOME $(touch unwanted) *.md>\n<escaped space>\n<a\"b>\n"
    );
    assert!(!d.path().join("unwanted").exists());
}

#[cfg(unix)]
#[test]
fn command_representations_execute_equivalently() {
    // @verifies REQ-0024: direct and interpreter-based commands use the same exit-status mapping.
    use std::os::unix::fs::PermissionsExt;
    for (code, expected) in [
        (0, Status::Pass),
        (1, Status::Fail),
        (2, Status::Error),
        (7, Status::Error),
    ] {
        let d = project();
        let relative = "scripts/check with spaces.sh";
        write(
            d.path(),
            relative,
            &format!(
                "#!/bin/sh\ntest -s README.md || exit 2\ncat \"$1\"\nprintf '\\n%s' \"$2\"\nprintf diagnostic >&2\nexit {code}\n"
            ),
        );
        let executable = d.path().join(relative);
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let quoted = format!("\"{}\"", executable.display());
        let mut previous = None;
        for implementation in [
            format!(
                "command = {}",
                serde_json::to_string(&format!("{quoted} @rule/resource @param/label")).unwrap()
            ),
            format!(
                "command = {}",
                serde_json::to_string(&format!("sh {quoted} @rule/resource @param/label")).unwrap()
            ),
        ] {
            check(
                d.path(),
                "equivalent",
                "run_at = ['check']\n[parameters.label]\ntype = 'string'\nvalue = 'independent'",
                &implementation,
                "exit 2",
            );
            write(
                d.path(),
                ".please/rules/checks/equivalent/resource",
                "bundled",
            );
            let p = config::load(d.path()).unwrap();
            let result = please::checks::execute(&p, &p.checks[0]);
            assert_eq!(
                result.status, expected,
                "{implementation}: {}",
                result.reason
            );
            assert!(result.blocking);
            assert_eq!(result.exit_code, Some(code));
            let output = (
                result.reason,
                result.stdout.unwrap().text,
                result.stderr.unwrap().text,
            );
            assert_eq!(output.1, "bundled\nindependent");
            assert_eq!(output.2, "diagnostic");
            if let Some(previous) = &previous {
                assert_eq!(&output, previous, "{implementation}");
            }
            previous = Some(output);
        }
    }
}

#[test]
fn commands_validate_without_execution() {
    // @verifies REQ-0001, REQ-0007, REQ-0011: missing, blank or NUL commands are rejected at load; a missing executable is an ERROR only when the check runs.
    for implementation in [
        "",
        "command = []",
        "command = ['']",
        "command = ['   ']",
        "command = ['git', 1]",
        r#"command = ["git", "\u0000"]"#,
        "command = ['git']\nentrypoint = 'index.sh'",
        "command = ['git']\ninterpreter = 'sh'",
        "command = 'git --version'\nentrypoint = 'index.sh'",
        "command = 'git --version'\ninterpreter = 'sh'",
        "command = 'git --version'\nentrypoint = 'index.sh'\ninterpreter = 'sh'",
    ] {
        let d = project();
        check(
            d.path(),
            "invalid",
            "enabled = false",
            implementation,
            "exit 0",
        );
        assert!(config::load(d.path()).is_err(), "accepted {implementation}");
    }
    let command = "\"please-no-such-command ''\"";
    let d = project();
    check(
        d.path(),
        "missing",
        "run_at = ['check']",
        &format!("command = {command}"),
        "exit 0",
    );
    check(
        d.path(),
        "disabled",
        "enabled = false",
        &format!("command = {command}"),
        "exit 0",
    );
    let p = config::load(d.path()).unwrap();
    assert_eq!(
        planner::build(&p, Some("check"), false)
            .unwrap()
            .plan
            .scheduled
            .len(),
        1
    );
    let report = please::verify_project_at(
        p,
        &Never,
        please::VerificationMode::AllRules,
        Some("check"),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(report.results.len(), 1);
    assert_eq!(report.results[0].status, Status::Error);
}

#[cfg(unix)]
#[test]
fn commands_preserve_literal_arguments_and_rule_context() {
    for (code, expected) in [
        (0, Status::Pass),
        (1, Status::Fail),
        (2, Status::Error),
        (7, Status::Error),
    ] {
        let d = project();
        let literal = "two words; $HOME $(echo expanded) *.md";
        let script = format!(
            "test -s README.md || exit 2; cat \"$3\"; printf '\\n<%s>\\n<%s>\\n%s' \"$1\" \"$2\" \"$4\"; exit {code}"
        );
        write(d.path(), "scripts/probe.sh", &script);
        let command = serde_json::to_string(&format!(
            "sh @source/scripts/probe.sh '' '{literal}' @rule/resource @param/label"
        ))
        .unwrap();
        check(
            d.path(),
            "native",
            "run_at = ['check']\n[parameters.label]\ntype = 'string'\nvalue = 'independent'",
            &format!("command = {command}"),
            "exit 2",
        );
        write(d.path(), ".please/rules/checks/native/resource", "bundled");
        let p = config::load(d.path()).unwrap();
        let plan = planner::build(&p, Some("check"), false).unwrap().plan;
        assert_eq!(plan.scheduled.len(), 1);
        let result = please::checks::execute(&p, &p.checks[0]);
        assert_eq!(result.status, expected, "{}", result.reason);
        assert!(result.blocking);
        assert_eq!(result.exit_code, Some(code));
        assert_eq!(
            result.stdout.unwrap().text,
            format!("bundled\n<>\n<{literal}>\nindependent")
        );
    }
}

#[test]
fn check_timeouts_default_and_stay_within_their_bounds() {
    // @verifies REQ-0002: the default and the 1..3600 bounds of a check timeout are enforced when loading.
    for (setting, accepted) in [
        ("", true),
        ("timeout_seconds = 1", true),
        ("timeout_seconds = 3600", true),
        ("timeout_seconds = 0", false),
        ("timeout_seconds = 3601", false),
        ("timeout_seconds = -1", false),
        ("timeout_seconds = 1.5", false),
        ("timeout_seconds = '5'", false),
    ] {
        let d = project();
        check(
            d.path(),
            "bounded",
            "enabled = false",
            &format!("command = 'git --version'\n{setting}"),
            "exit 0",
        );
        let loaded = config::load(d.path());
        assert_eq!(loaded.is_ok(), accepted, "{setting}");
        if setting.is_empty() {
            assert_eq!(loaded.unwrap().checks[0].timeout_seconds, 30);
        }
    }
}

#[cfg(unix)]
#[test]
fn check_commands_run_at_the_repository_root_without_standard_input() {
    // @verifies REQ-0008: a check runs in the repository root and receives no input offered to the invocation.
    use std::io::Write;
    let d = project();
    check(
        d.path(),
        "context",
        "run_at = ['check']",
        "command = 'sh @rule/index.sh'",
        "pwd -P\ncat\n",
    );
    let mut child = support::command(env!("CARGO_BIN_EXE_please"))
        .env("PLEASE_CHANGE_BASE", "HEAD")
        .args(["run", "--at", "check"])
        .current_dir(d.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Data offered on the invocation's own input must never reach the check.
    let mut input = child.stdin.take().unwrap();
    let _ = input.write_all(b"offered input\n");
    drop(input);
    assert!(child.wait().unwrap().success());
    let saved = report::read(d.path()).unwrap();
    assert_eq!(
        saved.results[0].stdout.as_ref().unwrap().text,
        format!("{}\n", d.path().canonicalize().unwrap().display())
    );
}

#[cfg(unix)]
#[test]
fn executables_resolve_through_the_search_path_or_a_repository_relative_path() {
    // @verifies REQ-0010: executables are found on the search path or by a path relative to the repository root.
    use std::os::unix::fs::PermissionsExt;
    let d = project();
    write(
        d.path(),
        "please-probe/tool.sh",
        "#!/bin/sh\nprintf relative\n",
    );
    fs::set_permissions(
        d.path().join("please-probe/tool.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    // The test process does not run in the repository root, so only resolution
    // against the root can find the explicit relative path.
    for (command, expected) in [
        ("please-probe/tool.sh", "relative"),
        ("./please-probe/tool.sh", "relative"),
        ("sh -c 'printf found'", "found"),
    ] {
        check(
            d.path(),
            "lookup",
            "run_at = ['check']",
            &format!("command = {}", serde_json::to_string(command).unwrap()),
            "exit 2",
        );
        let p = config::load(d.path()).unwrap();
        let result = please::checks::execute(&p, &p.checks[0]);
        assert_eq!(result.status, Status::Pass, "{command}: {}", result.reason);
        assert_eq!(result.stdout.unwrap().text, expected, "{command}");
    }
}

#[cfg(unix)]
#[test]
fn references_may_name_directories() {
    // @verifies REQ-0013: reference tokens may point to directories.
    let d = project();
    write(d.path(), "scripts/inner.sh", "exit 0");
    write(d.path(), ".please/rules/checks/dirs/data/file", "data");
    check(
        d.path(),
        "dirs",
        "run_at = ['check']",
        "command = 'sh @rule/index.sh @rule/data @repo/scripts @source/scripts'",
        "test -d \"$1\" && test -d \"$2\" && test -d \"$3\"",
    );
    let p = config::load(d.path()).unwrap();
    let result = please::checks::execute(&p, &p.checks[0]);
    assert_eq!(result.status, Status::Pass, "{}", result.reason);
}

#[test]
fn direct_commands_use_the_existing_process_runner() {
    let d = project();
    check(
        d.path(),
        "native",
        "run_at = ['check']",
        "command = 'git --version'",
        "exit 2",
    );
    let p = config::load(d.path()).unwrap();
    let before = planner::build(&p, Some("check"), false)
        .unwrap()
        .plan
        .plan_id;
    let result = please::checks::execute(&p, &p.checks[0]);
    assert_eq!(result.status, Status::Pass);
    assert!(result.stdout.unwrap().text.starts_with("git version"));
    check(
        d.path(),
        "native",
        "run_at = ['check']",
        "command = 'git --help'",
        "exit 2",
    );
    let p = config::load(d.path()).unwrap();
    assert_ne!(
        before,
        planner::build(&p, Some("check"), false)
            .unwrap()
            .plan
            .plan_id
    );
}

#[cfg(unix)]
#[test]
fn local_path_references_execute_with_consumer_working_directory() {
    // @verifies REQ-0008, REQ-0012, REQ-0013, REQ-0014, REQ-0015, REQ-0016: rule, source and repo references resolve as single absolute arguments in any position, quoted or not, from the repository root; @@ stays literal.
    use std::os::unix::fs::PermissionsExt;
    let d = project();
    let script = "#!/bin/sh\ntest -s README.md || exit 2\nprintf '<%s>\\n' \"$PWD\" \"$@\"\n";
    write(d.path(), "scripts/shared tool.sh", script);
    write(d.path(), ".please/rules/checks/paths/rule tool.sh", script);
    for relative in [
        "scripts/shared tool.sh",
        ".please/rules/checks/paths/rule tool.sh",
    ] {
        fs::set_permissions(d.path().join(relative), fs::Permissions::from_mode(0o755)).unwrap();
    }
    for executable in [
        "@rule/rule tool.sh",
        "@source/scripts/shared tool.sh",
        "@repo/scripts/shared tool.sh",
    ] {
        let command = format!(
            "\"{executable}\" \"@rule/rule tool.sh\" @repo/README.md \"@source/scripts/shared tool.sh\" @@literal"
        );
        check(
            d.path(),
            "paths",
            "run_at = ['check']",
            &format!("command = {}", serde_json::to_string(&command).unwrap()),
            "exit 2",
        );
        let p = config::load(d.path()).unwrap();
        let result = please::checks::execute(&p, &p.checks[0]);
        assert_eq!(result.status, Status::Pass, "{}", result.reason);
        let root = d.path().canonicalize().unwrap();
        assert_eq!(
            result.stdout.unwrap().text,
            format!(
                "<{}>\n<{}>\n<{}>\n<{}>\n<@literal>\n",
                root.display(),
                root.join(".please/rules/checks/paths/rule tool.sh")
                    .display(),
                root.join("README.md").display(),
                root.join("scripts/shared tool.sh").display()
            )
        );
    }
}

#[test]
fn reference_overrides_drive_check_review_plans_and_saved_reports() {
    let d = project();
    check(
        d.path(),
        "readme",
        "run_at = ['pre-commit']",
        "command = 'git --version'",
        "",
    );
    check(d.path(), "inherited", "", "command = 'git --version'", "");
    review(d.path(), "run_at = ['pre-commit']");
    write(
        d.path(),
        ".please/rulesets/quality/ruleset.toml",
        r#"
id = "quality"
description = "Reference assignments"
run_at = ["pre-push"]
rules = [
    { id = ".please/rules/checks/readme", run_at = ["check", "release"] },
    { id = ".please/rules/reviews/design", run_at = ["check", "release"] },
    ".please/rules/checks/inherited",
]
"#,
    );
    let project = config::load(d.path()).unwrap();
    let plan = planner::build(&project, Some("check"), false).unwrap().plan;
    assert!(plan.executable());
    assert_eq!(plan.required_ids, ["readme", "design"]);
    assert_eq!(
        planner::build(&project, Some("pre-commit"), false)
            .unwrap()
            .plan
            .scheduled
            .len(),
        0
    );
    assert_eq!(
        planner::build(&project, Some("pre-push"), false)
            .unwrap()
            .plan
            .required_ids,
        ["inherited"]
    );
    // Checks-only plans keep reviews scheduled; they are reported NOT_RUN at execution.
    let checks_only = planner::build(&project, Some("check"), true).unwrap().plan;
    assert!(checks_only.executable());
    assert_eq!(checks_only.required_ids, ["readme", "design"]);
    for at in ["check", "release"] {
        let project = config::load(d.path()).unwrap();
        let report = please::verify_project_at(
            project,
            &Mock("PASS"),
            please::VerificationMode::AllRules,
            Some(at),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(report.overall, Status::Pass);
        assert_eq!(report.results.len(), 2);
        let saved = report::read(d.path()).unwrap();
        assert_eq!(saved.plan.required_ids, plan.required_ids);
        for rule in &saved.plan.scheduled {
            let origin = rule.origin.as_ref().unwrap();
            assert_eq!(
                origin.execution_points,
                ["check".into(), "release".into()].into()
            );
            assert_eq!(origin.rule_sets, ["quality".into()].into());
        }
    }
}

#[cfg(unix)]
#[test]
fn embedded_reference_tokens_reach_the_check_unchanged() {
    // @verifies REQ-0089: reference-like text inside an option is an ordinary literal argument.
    let root = project();
    check(
        root.path(),
        "literal-option",
        "run_at = ['check']",
        "command = 'sh @rule/index.sh --file=@rule/nonexistent --value=@param/undeclared email@example.test'",
        "printf '<%s>\\n' \"$@\"",
    );
    let project = config::load(root.path()).unwrap();
    let result = please::checks::execute(&project, &project.checks[0]);
    assert_eq!(result.status, Status::Pass, "{}", result.reason);
    assert_eq!(
        result.stdout.unwrap().text,
        "<--file=@rule/nonexistent>\n<--value=@param/undeclared>\n<email@example.test>\n"
    );
}

#[test]
// @verifies REQ-0326: a rule set may share a rule ID, but two local sets may not share an ID.
fn rule_set_ids_are_unique_independently_of_rule_ids() {
    let root = project();
    check(
        root.path(),
        "shared",
        "run_at = ['check']",
        "command = '@rule/index.sh'",
        "exit 0",
    );
    let definition = "id = 'shared'\ndescription = 'Shared set'\nrules = ['.please/rules/checks/shared']\nrun_at = ['check']\n";
    write(
        root.path(),
        ".please/rulesets/first/ruleset.toml",
        definition,
    );
    assert!(config::load(root.path()).is_ok());
    write(
        root.path(),
        ".please/rulesets/second/ruleset.toml",
        definition,
    );
    assert!(error(root.path()).contains("duplicate"));
}

#[test]
// @verifies REQ-0359, REQ-0362: labels and versions preserve rule selection and digests.
fn local_rule_set_name_is_display_only() {
    let root = project();
    git(
        root.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/owner/project.git",
        ],
    );
    check(
        root.path(),
        "shared",
        "version = '1.0'",
        "command = 'git --version'",
        "",
    );
    write(
        root.path(),
        ".please/rules/checks/shared/rule.yaml",
        "purpose: 'Fixture'\n",
    );
    let path = ".please/rulesets/shared/ruleset.toml";
    let definition = "id = 'shared'\ndescription = 'Shared set'\nrules = ['.please/rules/checks/shared']\nrun_at = ['check']\n";
    let load = |fields: &str, expected_name: Option<&str>, expected_version: Option<&str>| {
        write(root.path(), path, &format!("{definition}{fields}"));
        let project = config::load(root.path()).unwrap();
        assert_eq!(project.rule_sets[0].name.as_deref(), expected_name);
        assert_eq!(
            project.rule_sets[0]
                .version
                .as_ref()
                .and_then(toml::Value::as_str),
            expected_version
        );
        let plan = planner::build(&project, Some("check"), false).unwrap().plan;
        assert_eq!(plan.required_ids, ["shared"]);
        let digest = plan.scheduled[0]
            .rule_metadata
            .as_ref()
            .unwrap()
            .digest
            .clone()
            .unwrap();
        assert_eq!(
            please::checks::execute(&project, &project.checks[0]).status,
            Status::Pass
        );
        (plan.plan_id, digest)
    };
    write(
        root.path(),
        ".please/rulesets/shared/ruleset.yaml",
        "purpose: Fixture\n",
    );
    let unnamed = load("", None, None);
    let name = "é".repeat(80);
    assert_eq!(
        unnamed,
        load(
            &format!("name = '{name}'\nversion = '1.2'\n"),
            Some(&name),
            Some("1.2")
        )
    );
    for invalid in ["1.2", "'1'", "'01.2'", "'1.2.03'", "'1.2.3.4'"] {
        write(
            root.path(),
            path,
            &format!("{definition}version = {invalid}\n"),
        );
        let error = error(root.path());
        assert!(error.contains(&format!("{path}: Rule Set \"shared\": version")));
        assert!(error.contains("A.B or A.B.C"));
    }
}

#[test]
// @verifies REQ-0351, REQ-0354, REQ-0362, REQ-0363: plans and saved reports retain declared versions.
fn local_rule_and_set_versions_survive_plan_and_report() {
    let root = project();
    git(
        root.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/owner/project.git",
        ],
    );
    check(
        root.path(),
        "versioned",
        "version = '1.2.0'",
        "command = 'git --version'",
        "",
    );
    write(
        root.path(),
        ".please/rulesets/versioned/ruleset.toml",
        "id = 'versioned'\nversion = '2.3.4'\ndescription = 'Fixture'\nrun_at = ['check']\nrules = ['.please/rules/checks/versioned']\n",
    );
    let project = config::load(root.path()).unwrap();
    let plan = planner::build(&project, Some("check"), false).unwrap().plan;
    let plan = serde_json::to_value(plan).unwrap();
    support::assert_plan_contract(&plan);
    assert_eq!(plan["bound_rule_sets"][0]["version"], "2.3.4");
    assert_eq!(plan["scheduled"][0]["rule_metadata"]["version"], "1.2.0");

    please::verify_project_at(
        project,
        &Never,
        please::VerificationMode::AllRules,
        Some("check"),
        &mut |_| {},
    )
    .unwrap();
    let saved = report::read(root.path()).unwrap();
    let mut document = serde_json::to_value(&saved).unwrap();
    support::assert_report_contract(&document);
    assert_eq!(document["plan"]["bound_rule_sets"], plan["bound_rule_sets"]);
    assert_eq!(
        document["results"][0]["rule_metadata"],
        plan["scheduled"][0]["rule_metadata"]
    );

    let mut sets = saved.plan.bound_rule_sets;
    let version = |version: &str| please::rules::RuleSetIdentity {
        version: version.to_owned(),
        ..sets[0].clone()
    };
    assert_eq!(version("2.3"), version("2.3.0"));
    assert!(version("2.3.9") < version("2.3.10"));
    assert!(version("2.3.10") < version(&format!("2.3.{}", "9".repeat(60))));

    let path = root.path().join(".please/reports/1.json");
    document["results"][0]["rule_metadata"]["version"] = serde_json::json!("1.2");
    fs::write(&path, document.to_string()).unwrap();
    report::read(root.path()).unwrap();
    document["results"][0]["rule_metadata"]["version"] = serde_json::json!("1.2.1");
    fs::write(&path, document.to_string()).unwrap();
    let error = report::read(root.path()).unwrap_err();
    assert!(format!("{error:#}").contains("inconsistent report rule metadata"));

    document["results"][0]["rule_metadata"]["version"] = serde_json::json!("1.2.0");
    sets.push(sets[0].clone());
    sets[0].version = "2.3".to_owned();
    sets[1].version = "2.3.0".to_owned();
    document["plan"]["bound_rule_sets"] = serde_json::to_value(sets).unwrap();
    fs::write(path, document.to_string()).unwrap();
    let error = report::read(root.path()).unwrap_err();
    assert!(format!("{error:#}").contains("duplicate report Rule Set binding"));
}

#[test]
// @verifies REQ-0359: a set label uses the same text validation as a rule label.
fn invalid_local_rule_set_names_report_the_definition_path() {
    let root = project();
    let path = ".please/rulesets/shared/ruleset.toml";
    let definition = "id = 'shared'\ndescription = 'Shared set'\nrules = []\nrun_at = ['check']\n";
    for name in [
        "''",
        "' leading'",
        "'trailing '",
        r#""a\tb""#,
        &format!("'{}'", "é".repeat(81)),
    ] {
        write(root.path(), path, &format!("{definition}name = {name}\n"));
        assert!(
            error(root.path()).contains(&format!("{path}: name must contain 1..=80 characters")),
            "{name}"
        );
    }
    write(root.path(), path, &format!("{definition}name = 1\n"));
    assert!(error(root.path()).contains(&format!("invalid {path}: invalid type")));
}

#[test]
fn format_two_loads_rule_set_members_by_directory() {
    // @verifies REQ-0192, REQ-0283
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "--quiet"]);
    please::init::init(root.path()).unwrap();
    let set = ".please/rulesets/quality/ruleset.toml";
    let definition = "kind = 'please-behave/rule-set'\nformat = 2\nid = 'quality'\ndescription = 'Quality checks'\nrun_at = ['check']\nrules = ['.please/rules/checks/always-ok', { id = './.please/rules/checks/always-ok', run_at = ['pre-push'] }]\n";
    write(root.path(), set, definition);
    let loaded = config::load(root.path()).unwrap();
    assert_eq!(loaded.rule_sets[0].id, "quality");
    for point in ["check", "pre-push"] {
        let plan = planner::build(&loaded, Some(point), false).unwrap().plan;
        assert!(plan.scheduled.iter().any(|rule| rule.id == "always-ok"));
    }

    write(
        root.path(),
        set,
        &definition.replace(".please/rules/checks/always-ok", "always-ok"),
    );
    let error = error(root.path());
    assert!(
        error.contains(set) && error.contains("always-ok"),
        "{error}"
    );
}

#[test]
fn rejects_old_layout_with_migration_hint() {
    // @verifies REQ-0283, REQ-0284
    for path in [
        ".please/checks",
        ".please/reviews",
        ".please/rule-sets",
        ".please/adapter.toml",
        ".please/adapters/example.toml",
    ] {
        let root = tempfile::tempdir().unwrap();
        git(root.path(), &["init", "--quiet"]);
        support::init_fixture(root.path());
        write(root.path(), path, "");
        let error = error(root.path());
        assert!(
            error.contains(path) && error.contains("#migrate-from-format-1"),
            "{error}"
        );
    }
}

#[test]
fn duplicate_keys_are_named_with_their_line_and_a_remedy() {
    // @verifies REQ-0284: duplicate keys are rejected.
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "--quiet"]);
    support::init_fixture(root.path());
    for (text, expected) in [
        (
            "imports = []\n\n[[imports]]\ngit = 'x'\n",
            "duplicate key \"imports\" in line 6; remove its earlier definition, such as `imports = []`, and keep [[imports]]",
        ),
        (
            "project = 'Again'\n",
            "duplicate key \"project\" in line 4; define it only once",
        ),
    ] {
        fs::write(
            root.path().join(".please/config.toml"),
            format!("kind = 'please-behave/project'\nformat = 2\nproject = 'Example'\n{text}"),
        )
        .unwrap();
        let error = error(root.path());
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn format_two_reports_invalid_headers_at_the_document() {
    // @verifies REQ-0284, REQ-0331
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "--quiet"]);
    please::init::init(root.path()).unwrap();
    for (path, definition, kind) in [
        (".please/config.toml", "project = 'Example'\n", "project"),
        (
            ".please/rules/checks/always-ok/rule.toml",
            "id = 'always-ok'\n",
            "rule",
        ),
        (
            ".please/rulesets/quality/ruleset.toml",
            "id = 'quality'\n",
            "rule-set",
        ),
    ] {
        let full = root.path().join(path);
        let original = fs::read_to_string(&full).ok();
        for (header, expected) in [
            ("format = 2\n".to_owned(), "missing kind"),
            (
                "kind = 'please-behave/adapter'\nformat = 2\n".to_owned(),
                "expected kind",
            ),
            (
                format!("kind = 'please-behave/{kind}'\nformat = 3\n"),
                "unsupported format",
            ),
            (
                format!("kind = 'please-behave/{kind}'\nformat = 2.0\n"),
                "unsupported format",
            ),
        ] {
            write(root.path(), path, &format!("{header}{definition}"));
            let error = error(root.path());
            assert!(error.contains(path) && error.contains(expected), "{error}");
        }
        for header in [
            String::new(),
            format!("kind = 'please-behave/{kind}'\n"),
            format!("kind = 'please-behave/{kind}'\nformat = 1\n"),
        ] {
            fs::write(&full, format!("{header}{definition}")).unwrap();
            let error = error(root.path());
            assert!(
                error.contains(path) && error.contains("#migrate-from-format-1"),
                "{error}"
            );
        }
        if let Some(original) = original {
            fs::write(full, original).unwrap();
        } else {
            fs::remove_dir_all(full.parent().unwrap()).unwrap();
        }
    }
}

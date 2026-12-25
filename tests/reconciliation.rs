//! REC-001: isolated configuration, reconciliation and real Git hook execution.
#![cfg(unix)]
mod support;
use please::{
    config,
    reconciliation::{self, HookInvocation},
};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Output};
use tempfile::TempDir;

fn git(root: &Path, args: &[&str]) -> Output {
    support::command("git")
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .unwrap()
}
fn ok(output: Output) -> Output {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}
fn project(points: &[&str]) -> TempDir {
    let root = tempfile::tempdir().unwrap();
    ok(git(root.path(), &["init", "--quiet"]));
    support::init_fixture(root.path());
    support::configure_adapter(root.path());
    support::write(
        root.path(),
        ".please/config.toml",
        "project = 'My_App'\ndefault_adapter = 'default'\n[execution_points]\ncustom = ['first', 'second']\n",
    );
    assignments_write(root.path(), points);
    root
}
fn assignments_write(root: &Path, points: &[&str]) {
    let path = root.join(".please/rules/checks/always-ok/rule.toml");
    let mut rule: toml::Value = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    rule["run_at"] = toml::Value::Array(
        points
            .iter()
            .map(|point| toml::Value::String((*point).into()))
            .collect(),
    );
    fs::write(path, toml::to_string(&rule).unwrap()).unwrap();
}
fn synchronize(root: &Path) {
    reconciliation::reconcile(&config::load(root).unwrap(), &mut |_| Ok(true)).unwrap();
}
fn hook(root: &Path, event: &str) -> std::path::PathBuf {
    root.join(".git/hooks").join(event)
}
fn executable(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}
fn cli(root: &Path, args: &[&str]) -> Output {
    support::command(env!("CARGO_BIN_EXE_please"))
        .args(args)
        .current_dir(root)
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}
fn hooked_git(root: &Path, args: &[&str]) -> Output {
    let path = std::env::join_paths(
        std::iter::once(
            Path::new(env!("CARGO_BIN_EXE_please"))
                .parent()
                .unwrap()
                .to_path_buf(),
        )
        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    support::command("git")
        .args(args)
        .current_dir(root)
        .env("PATH", path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .unwrap()
}
fn checker(root: &Path, script: &str) {
    fs::write(root.join("checker.sh"), script).unwrap();
    let path = root.join(".please/rules/checks/always-ok/rule.toml");
    let rule: toml::Value = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let points: Vec<_> = rule["run_at"]
        .as_array()
        .unwrap()
        .iter()
        .map(|point| point.as_str().unwrap())
        .collect();
    support::check_args(
        root,
        "always-ok",
        &points,
        "@context",
        "exec sh checker.sh \"$1\"",
    );
}

/// Script text asserting the context names this execution point; `$1` is the context file.
fn point_is(point: &str) -> String {
    format!(
        "python3 -c 'import json,sys; assert json.load(open(sys.argv[1]))[\"execution_point\"] == sys.argv[2]' \"$1\" {point}\n"
    )
}

#[test]
fn post_write_interference_fails_verification() {
    // @verifies REQ-0301: a replaced hook changed before inspection must never report success.
    let root = project(&["pre-commit"]);
    let p = config::load(root.path()).unwrap();
    let plan = reconciliation::inspect(&p).unwrap();
    let path = hook(root.path(), "pre-commit");
    let error = reconciliation::apply_operations(&p, &plan, &mut |applied| {
        if applied == 1 {
            fs::remove_file(&path)?;
        }
        Ok(())
    })
    .unwrap_err();
    assert!(format!("{error:#}").contains("hook verification failed"));
    assert!(!reconciliation::inspect(&p).unwrap().synchronized());
}

#[test]
fn staged_and_later_hooks_are_revalidated_before_writing() {
    // @verifies REQ-0302: edits after staging and after an earlier write survive stale plans.
    for interfere_at in [0, 1] {
        let root = project(&["pre-commit", "pre-push"]);
        let p = config::load(root.path()).unwrap();
        let plan = reconciliation::inspect(&p).unwrap();
        let path = hook(
            root.path(),
            if interfere_at == 0 {
                "pre-commit"
            } else {
                "pre-push"
            },
        );
        let foreign = "#!/bin/sh\n# concurrent edit\n";
        let error = reconciliation::apply_operations(&p, &plan, &mut |applied| {
            if applied == interfere_at {
                executable(&path, foreign);
            }
            Ok(())
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("hook changed concurrently"));
        assert_eq!(fs::read_to_string(&path).unwrap(), foreign);
        if interfere_at == 1 {
            assert!(!hook(root.path(), "pre-commit").exists());
        }
    }
}

#[test]
fn failed_write_restores_every_changed_hook_and_cleans_staging() {
    // @verifies REQ-0303: restore both existing bytes/mode and the absence of a created hook.
    let root = project(&["commit-msg", "pre-commit", "pre-push"]);
    let original = "#!/bin/sh\n# original hook\n";
    let path = hook(root.path(), "commit-msg");
    executable(&path, original);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o750)).unwrap();
    let p = config::load(root.path()).unwrap();
    let plan = reconciliation::inspect(&p).unwrap();
    let error = reconciliation::apply_operations(&p, &plan, &mut |applied| {
        anyhow::ensure!(applied != 2, "injected replacement failure");
        Ok(())
    })
    .unwrap_err();
    let diagnostic = format!("{error:#}");
    assert!(
        diagnostic.contains("pre-push")
            && diagnostic.contains("2 earlier operations applied; rollback completed"),
        "{diagnostic}"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o750
    );
    assert!(!hook(root.path(), "pre-commit").exists());
    assert!(!hook(root.path(), "pre-push").exists());
    assert!(!fs::read_dir(hook(root.path(), "")).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".please-hook-")
    }));
    synchronize(root.path());
    assert!(reconciliation::inspect(&p).unwrap().synchronized());
}

#[test]
fn rollback_reports_every_unrestorable_path_and_continues_restoring() {
    // @verifies REQ-0303: report each failed restoration while still restoring other hooks.
    for blocked in [vec!["commit-msg", "pre-commit"], vec!["pre-commit"]] {
        let root = project(&["commit-msg", "pre-commit", "pre-push"]);
        let p = config::load(root.path()).unwrap();
        let plan = reconciliation::inspect(&p).unwrap();
        let error = reconciliation::apply_operations(&p, &plan, &mut |applied| {
            if applied == 2 {
                for event in &blocked {
                    executable(&hook(root.path(), event), "#!/bin/sh\n# concurrent edit\n");
                }
                anyhow::bail!("injected replacement failure");
            }
            Ok(())
        })
        .unwrap_err();
        let diagnostic = format!("{error:#}");
        for event in &blocked {
            assert!(
                diagnostic.contains(&format!(
                    "{}: concurrent edit; preserve file",
                    hook(root.path(), event).display()
                )),
                "{diagnostic}"
            );
            assert_eq!(
                fs::read_to_string(hook(root.path(), event)).unwrap(),
                "#!/bin/sh\n# concurrent edit\n"
            );
        }
        if blocked.len() == 1 {
            assert!(!hook(root.path(), "commit-msg").exists());
        }
        assert!(!hook(root.path(), "pre-push").exists());
    }
}

#[test]
fn filesystem_permission_failure_applies_no_hooks() {
    let root = project(&["pre-commit", "pre-push"]);
    let p = config::load(root.path()).unwrap();
    let plan = reconciliation::inspect(&p).unwrap();
    let directory = hook(root.path(), "");
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).unwrap();
    let result = reconciliation::apply(&p, &plan);
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    if !rustix::process::geteuid().is_root() {
        let diagnostic = format!("{:#}", result.unwrap_err());
        assert!(
            diagnostic.contains("stage hook")
                && diagnostic.contains("0 earlier operations applied")
        );
        assert!(!hook(root.path(), "pre-commit").exists());
        assert!(!hook(root.path(), "pre-push").exists());
    }
}

#[test]
fn obsolete_hooks_are_rejected_and_adapter_validation_is_preserved() {
    let root = project(&["pre-commit"]);
    let path = root.path().join(".please/config.toml");
    let original = fs::read_to_string(&path).unwrap();
    for obsolete in [
        "[hooks]",
        "[hooks.git]",
        "[hooks.git]\npre-commit = 'first'",
        "[hooks.git]\npre-commit = 'pre-commit'",
    ] {
        fs::write(&path, format!("{original}\n{obsolete}\n")).unwrap();
        let diagnostic = format!("{:#}", config::load(root.path()).unwrap_err());
        assert!(
            diagnostic.contains(".please/config.toml")
                && diagnostic.contains("unknown field `hooks`")
                && diagnostic.contains("expected"),
            "{diagnostic}"
        );
        assert_eq!(cli(root.path(), &["sync", "--yes"]).status.code(), Some(2));
        assert!(!hook(root.path(), "pre-commit").exists());
    }
    fs::write(path, original).unwrap();
    let adapter = root.path().join(".please/adapters/default/adapter.toml");
    let original = fs::read_to_string(&adapter).unwrap();
    for bad in [
        format!("{original}unsupported = true\n"),
        original.replace("180", "3601"),
        original.replace("fake-adapter", ""),
    ] {
        fs::write(&adapter, bad).unwrap();
        assert_eq!(cli(root.path(), &["sync"]).status.code(), Some(2));
    }
}

#[test]
// @verifies REQ-0297: synchronized hooks neither prompt nor change their modification time.
fn approval_updates_removals_and_idempotency() {
    // @verifies REQ-0292, REQ-0305: changes need approval; hook presence follows effective assignments.
    let root = project(&["pre-commit"]);
    let p = config::load(root.path()).unwrap();
    let mut prompted = 0;
    assert!(
        reconciliation::reconcile(&p, &mut |plan| {
            prompted += 1;
            assert!(plan.display().contains("Create hook"));
            Ok(false)
        })
        .is_err()
    );
    assert_eq!(prompted, 1);
    assert!(!hook(root.path(), "pre-commit").exists());
    synchronize(root.path());
    let path = hook(root.path(), "pre-commit");
    let metadata = fs::metadata(&path).unwrap();
    reconciliation::reconcile(&p, &mut |_| panic!("synchronized state must not prompt")).unwrap();
    assert_eq!(
        metadata.modified().unwrap(),
        fs::metadata(&path).unwrap().modified().unwrap()
    );
    assert!(metadata.permissions().mode() & 0o111 != 0);
    let output = ok(cli(root.path(), &["sync"]));
    assert_eq!(output.stdout, b"Already synchronized.\n");
    assert_eq!(output.stderr, [] as [u8; 0]);
    // Outdated managed content is restored to the fixed execution point.
    fs::write(
        &path,
        fs::read_to_string(&path)
            .unwrap()
            .replace("--at 'pre-commit'", "--at 'first'"),
    )
    .unwrap();
    assignments_write(root.path(), &["pre-commit", "pre-push"]);
    let updated = ok(cli(root.path(), &["sync", "--yes"]));
    assert_eq!(updated.stdout, b"Synchronization completed successfully.\n");
    assert!(
        String::from_utf8_lossy(&updated.stderr)
            .contains("  Update hook managed section/permissions (preserve unmanaged content): ")
    );
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains("--at 'pre-commit'")
    );
    assert!(hook(root.path(), "pre-push").exists());
    assignments_write(root.path(), &["check"]);
    synchronize(root.path());
    assert!(!path.exists());
    assert!(!hook(root.path(), "pre-push").exists());
}

#[test]
// @verifies REQ-0311: installing and removing a managed section preserves foreign bytes and permissions.
fn mixed_ownership_preserves_bytes_permissions_and_custom_exit_behavior() {
    let root = project(&["pre-commit"]);
    let path = hook(root.path(), "pre-commit");
    let original = "#!/bin/sh\n# custom behavior\nprintf 'custom ran\\n' >&2\nexit 17\n";
    executable(&path, original);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o750)).unwrap();
    synchronize(root.path());
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .ends_with(&original[10..])
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o750
    );
    let output = hooked_git(
        root.path(),
        &["commit", "--allow-empty", "-m", "test: example"],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("custom ran"));
    assignments_write(root.path(), &["check"]);
    synchronize(root.path());
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
}

#[test]
// @verifies REQ-0309: malformed and duplicated markers or non-sh scripts stop reconciliation without overwriting hooks.
fn conflicts_preserve_all_hooks_before_confirmation() {
    let root = project(&["pre-commit", "pre-push"]);
    let path = hook(root.path(), "pre-push");
    for original in [
        "#!/usr/bin/env python3\nprint('custom')\n",
        "#!/bin/sh\n# BEGIN PLEASE MANAGED\n",
        "#!/bin/sh\n# END PLEASE MANAGED\n",
        "#!/bin/sh\n# Please Behave hook wrapper\n",
        "#!/bin/sh\n# BEGIN PLEASE MANAGED\n# Please Behave repository: foreign\n# END PLEASE MANAGED\n",
    ] {
        executable(&path, original);
        assert!(
            reconciliation::reconcile(&config::load(root.path()).unwrap(), &mut |_| panic!(
                "conflict must precede approval"
            ))
            .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(!hook(root.path(), "pre-commit").exists());
    }
    fs::remove_file(&path).unwrap();
    synchronize(root.path());
    let valid = fs::read_to_string(&path).unwrap();
    for invalid in [
        format!("{valid}{valid}"),
        valid.replace("# END PLEASE MANAGED\n", ""),
        valid.replace("# BEGIN PLEASE MANAGED", "# BEGIN PLEASE MANAGED broken"),
    ] {
        fs::write(&path, &invalid).unwrap();
        assert!(reconciliation::inspect(&config::load(root.path()).unwrap()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
    }
}

#[test]
// @verifies REQ-0308: an outside hooks path is rejected without writing there.
// @verifies REQ-0309: symlinked, nonregular and foreign-owned hooks are conflicts.
fn unsafe_paths_symlinks_and_foreign_ownership_fail_safely() {
    let root = project(&["pre-commit"]);
    let outside = tempfile::tempdir().unwrap();
    ok(git(
        root.path(),
        &["config", "core.hooksPath", outside.path().to_str().unwrap()],
    ));
    assert!(reconciliation::inspect(&config::load(root.path()).unwrap()).is_err());
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    ok(git(root.path(), &["config", "--unset", "core.hooksPath"]));
    let path = hook(root.path(), "pre-commit");
    std::os::unix::fs::symlink(outside.path().join("missing"), &path).unwrap();
    assert!(reconciliation::inspect(&config::load(root.path()).unwrap()).is_err());
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(reconciliation::inspect(&config::load(root.path()).unwrap()).is_err());
    fs::remove_dir(&path).unwrap();
    synchronize(root.path());
    let other = project(&["pre-commit"]);
    fs::copy(&path, hook(other.path(), "pre-commit")).unwrap();
    assert!(reconciliation::inspect(&config::load(other.path()).unwrap()).is_err());
    ok(git(root.path(), &["config", "core.hooksPath", "linked"]));
    std::os::unix::fs::symlink(outside.path(), root.path().join("linked")).unwrap();
    assert!(reconciliation::inspect(&config::load(root.path()).unwrap()).is_err());
}

#[test]
// @verifies REQ-0299: direct Git-backed runs reject unapproved hook drift before executing checks.
fn commands_block_checks_on_noninteractive_drift_and_keep_plan_read_only() {
    // @verifies REQ-0154: previews succeed without prompting for or reconciling missing hooks.
    let root = project(&["pre-commit"]);
    support::check(
        root.path(),
        "always-ok",
        &["pre-commit", "pre-push"],
        "git config --local please.executed yes\n",
    );
    for args in [&["sync"][..], &["run", "--at", "pre-push"][..]] {
        let output = cli(root.path(), args);
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("terminal"));
        assert!(
            !git(root.path(), &["config", "--get", "please.executed"])
                .status
                .success()
        );
        assert!(!hook(root.path(), "pre-commit").exists());
    }
    ok(cli(root.path(), &["run", "--at", "pre-push", "--plan"]));
    assert!(!hook(root.path(), "pre-commit").exists());
    synchronize(root.path());
    ok(cli(root.path(), &["run", "--at", "pre-push"]));
    assert!(
        git(root.path(), &["config", "--get", "please.executed"])
            .status
            .success()
    );
}

#[test]
// @verifies REQ-0313: a drifted hook fails with sync instructions and leaves its bytes unchanged.
fn real_commit_hooks_forward_message_path_and_preserve_index_and_worktree() {
    let root = project(&["pre-commit", "commit-msg"]);
    checker(
        root.path(),
        r#"set -eu
point=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["execution_point"])' "$1")
case "$point" in
pre-commit) python3 -c 'import json,sys; assert "commit_message" not in json.load(open(sys.argv[1]))' "$1";;
commit-msg) file=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["commit_message"]["file"])' "$1"); grep -q '^test: accepted' "$file";;
*) exit 19;;
esac
"#,
    );
    fs::write(root.path().join("file"), "staged\n").unwrap();
    ok(git(root.path(), &["add", "file"]));
    fs::write(root.path().join("file"), "unstaged\n").unwrap();
    let index = git(root.path(), &["ls-files", "--stage"]).stdout;
    synchronize(root.path());
    ok(hooked_git(root.path(), &["commit", "-m", "test: accepted"]));
    assert_eq!(
        fs::read_to_string(root.path().join("file")).unwrap(),
        "unstaged\n"
    );
    assert_eq!(git(root.path(), &["ls-files", "--stage"]).stdout, index);
    assert_eq!(
        please::report::read(root.path()).unwrap().plan.at,
        "commit-msg"
    );
    assert!(
        !hooked_git(root.path(), &["commit", "--allow-empty", "-m", "invalid"])
            .status
            .success()
    );
    let before = fs::read(hook(root.path(), "pre-commit")).unwrap();
    assignments_write(root.path(), &["pre-commit"]);
    let output = hooked_git(
        root.path(),
        &["commit", "--allow-empty", "-m", "test: drift"],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("please sync"));
    assert_eq!(fs::read(hook(root.path(), "pre-commit")).unwrap(), before);
}

#[test]
// @verifies REQ-0306: a failing pre-push check blocks the push before the remote ref is created.
fn actual_push_hook_blocks_and_allows_pushes() {
    let root = project(&["pre-push"]);
    let remote = tempfile::tempdir().unwrap();
    ok(git(remote.path(), &["init", "--bare", "--quiet"]));
    ok(git(
        root.path(),
        &["commit", "--allow-empty", "-m", "test: initial"],
    ));
    checker(root.path(), "exit 23\n");
    synchronize(root.path());
    assert!(
        !hooked_git(
            root.path(),
            &[
                "push",
                remote.path().to_str().unwrap(),
                "HEAD:refs/heads/test"
            ]
        )
        .status
        .success()
    );
    assert!(
        !git(remote.path(), &["rev-parse", "--verify", "refs/heads/test"])
            .status
            .success()
    );
    checker(
        root.path(),
        &format!(
            "{}python3 -c 'import json,sys; assert json.load(open(sys.argv[1]))[\"push\"][\"remote\"]' \"$1\"\n",
            point_is("pre-push")
        ),
    );
    ok(hooked_git(
        root.path(),
        &[
            "push",
            remote.path().to_str().unwrap(),
            "HEAD:refs/heads/test",
        ],
    ));
}

#[test]
// @verifies REQ-0307: Git resolves installed hooks in configured paths and linked worktrees.
fn custom_hooks_directory_and_worktrees_use_git_resolution() {
    let root = project(&["pre-commit"]);
    ok(git(
        root.path(),
        &["config", "core.hooksPath", "custom hooks/nested"],
    ));
    synchronize(root.path());
    assert!(root.path().join("custom hooks/nested/pre-commit").exists());
    ok(hooked_git(
        root.path(),
        &["commit", "--allow-empty", "-m", "test: custom"],
    ));
    ok(git(root.path(), &["config", "--unset", "core.hooksPath"]));
    // Track configuration so the linked tree shares identical declarations.
    ok(git(root.path(), &["add", ".please"]));
    ok(git(root.path(), &["commit", "-m", "test: configuration"]));
    synchronize(root.path());
    let linked = tempfile::tempdir().unwrap();
    let path = linked.path().join("worktree");
    ok(git(
        root.path(),
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked",
            path.to_str().unwrap(),
        ],
    ));
    assert!(path.join(".git").is_file());
    assert!(
        reconciliation::inspect(&config::load(&path).unwrap())
            .unwrap()
            .synchronized()
    );
    ok(hooked_git(
        &path,
        &["commit", "--allow-empty", "-m", "test: linked"],
    ));
}

#[test]
// @verifies REQ-0306: an unavailable Please executable blocks a real Git commit.
// @verifies REQ-0312: invalid wrapper paths and mismatched execution points reject hook invocation.
fn invocation_validation_recursion_and_missing_executable_block_commits() {
    let root = project(&["pre-commit"]);
    synchronize(root.path());
    let p = config::load(root.path()).unwrap();
    assert!(
        reconciliation::prepare(
            &p,
            Some(HookInvocation {
                event: "pre-commit".into(),
                path: "checker.sh".into(),
                arguments: vec![]
            }),
            Some("pre-commit"),
            false
        )
        .is_err()
    );
    assert!(
        reconciliation::prepare(
            &p,
            Some(HookInvocation {
                event: "pre-commit".into(),
                path: hook(root.path(), "pre-commit"),
                arguments: vec![]
            }),
            Some("second"),
            false
        )
        .is_err()
    );
    checker(root.path(), "please run --at first\n");
    let output = hooked_git(
        root.path(),
        &["commit", "--allow-empty", "-m", "test: recurse"],
    );
    assert!(!output.status.success());
    let report = please::report::read(root.path()).unwrap();
    assert!(
        report.results[0]
            .stderr
            .as_ref()
            .unwrap()
            .text
            .contains("recursive Please Behave hook execution blocked")
    );
    // Invoke Git with a PATH containing Git/sh but no Please Behave.
    let bins = tempfile::tempdir().unwrap();
    let git_path = support::command("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    std::os::unix::fs::symlink(
        String::from_utf8(git_path.stdout).unwrap().trim(),
        bins.path().join("git"),
    )
    .unwrap();
    let output = support::command(bins.path().join("git"))
        .args(["commit", "--allow-empty", "-m", "test: unavailable"])
        .current_dir(root.path())
        .env("PATH", bins.path())
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("please")
            && String::from_utf8_lossy(&output.stderr).contains("not found"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn stale_approval_and_interrupted_changes_can_be_recovered() {
    let root = project(&["pre-commit", "pre-push"]);
    let p = config::load(root.path()).unwrap();
    let plan = reconciliation::inspect(&p).unwrap();
    executable(&hook(root.path(), "pre-push"), "#!/bin/sh\nexit 0\n");
    assert!(reconciliation::apply(&p, &plan).is_err());
    assert!(!hook(root.path(), "pre-commit").exists());
    synchronize(root.path());
    // Recover outdated managed content after an interrupted update.
    let path = hook(root.path(), "pre-commit");
    fs::write(
        &path,
        fs::read_to_string(&path)
            .unwrap()
            .replace("--at 'pre-commit'", "--at 'first'"),
    )
    .unwrap();
    assert!(
        !reconciliation::inspect(&config::load(root.path()).unwrap())
            .unwrap()
            .synchronized()
    );
    synchronize(root.path());
    assert!(
        fs::read_to_string(hook(root.path(), "pre-commit"))
            .unwrap()
            .contains("--at 'pre-commit'")
    );
}

#[test]
fn actual_terminal_approval_and_rejection_gate_execution() {
    use std::io::{Read, Write};
    fn terminal(root: &Path, args: &[&str], answer: &[u8]) -> std::process::ExitStatus {
        // A real PTY exercises terminal detection; pipes deliberately cannot approve.
        let (mut master, slave) = support::open_pty(None);
        let mut child = support::command(env!("CARGO_BIN_EXE_please"))
            .args(args)
            .current_dir(root)
            .env("NO_COLOR", "1")
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave)
            .spawn()
            .unwrap();
        master.write_all(answer).unwrap();
        let reader = std::thread::spawn(move || {
            let mut bytes = [0; 4096];
            while matches!(master.read(&mut bytes), Ok(n) if n > 0) {}
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                panic!("terminal reconciliation timed out");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        reader.join().unwrap();
        status
    }
    let root = project(&["pre-commit"]);
    support::check(
        root.path(),
        "always-ok",
        &["pre-commit", "pre-push"],
        "git config --local please.executed yes\n",
    );
    // @verifies REQ-0293: declined terminal approval preserves the prior report.
    let previous = root.path().join(".please/reports/1.json");
    fs::write(&previous, "prior report").unwrap();
    assert_eq!(
        terminal(root.path(), &["run", "--at", "pre-push"], b"n\n").code(),
        Some(2)
    );
    assert_eq!(fs::read_to_string(&previous).unwrap(), "prior report");
    assert!(!hook(root.path(), "pre-commit").exists());
    assert!(
        !git(root.path(), &["config", "--get", "please.executed"])
            .status
            .success()
    );
    assert!(terminal(root.path(), &["sync"], b"yes\n").success());
    assert!(hook(root.path(), "pre-commit").exists());
    fs::remove_file(hook(root.path(), "pre-commit")).unwrap();
    assert!(terminal(root.path(), &["run", "--at", "pre-push"], b"y\n").success());
    assert!(
        git(root.path(), &["config", "--get", "please.executed"])
            .status
            .success()
    );
}

#[test]
fn planned_hook_paths_cannot_inject_control_characters() {
    let root = project(&["pre-commit"]);
    let parent = tempfile::tempdir().unwrap();
    let renamed = parent.path().join("a\u{1b}[31mb");
    fs::rename(root.path(), &renamed).unwrap();
    let output = ok(cli(&renamed, &["sync", "--yes"]));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("a [31mb"), "{stderr}");
    assert!(!stderr.contains('\u{1b}'));
}

#[test]
// @verifies REQ-0282: sync installs hooks without executing the configured failing check.
// @verifies REQ-0291: hook creation and removal report changes; repeated sync reports no-op.
// @verifies REQ-0295: --yes applies the displayed hook plan without a terminal or prompt.
fn auto_approve_reconciles_noninteractively_without_executing_rules() {
    let root = project(&["pre-commit", "commit-msg", "pre-push"]);
    checker(
        root.path(),
        "git config --local please.executed yes\nexit 99\n",
    );
    let report = root.path().join(".please/reports/1.json");
    fs::write(&report, "prior report").unwrap();
    // @verifies REQ-0293: unavailable confirmation exits 2 without replacing the report.
    assert_eq!(cli(root.path(), &["sync"]).status.code(), Some(2));
    assert_eq!(fs::read_to_string(&report).unwrap(), "prior report");
    assert!(!hook(root.path(), "pre-commit").exists());
    let output = ok(cli(root.path(), &["sync", "--yes"]));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<_> = stderr.lines().collect();
    assert_eq!(lines[0], "Planned changes:");
    assert_eq!(lines.len(), 4, "{stderr}");
    assert!(
        lines[1..]
            .iter()
            .all(|line| line.starts_with("  Create hook: "))
    );
    assert!(stderr.ends_with('\n'));
    assert!(!stderr.contains("Auto-approved"));
    assert_eq!(output.stdout, b"Synchronization completed successfully.\n");
    assert!(!stderr.contains("Apply these changes?"));
    for event in ["pre-commit", "commit-msg", "pre-push"] {
        assert!(hook(root.path(), event).is_file());
    }
    assert!(
        !git(root.path(), &["config", "--get", "please.executed"])
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(&report).unwrap(), "prior report");
    assert!(!root.path().join(".editorconfig").exists());
    let before = fs::metadata(hook(root.path(), "pre-commit"))
        .unwrap()
        .modified()
        .unwrap();
    let repeated = ok(cli(root.path(), &["sync", "--yes"]));
    assert_eq!(repeated.stdout, b"Already synchronized.\n");
    assert_eq!(repeated.stderr, [] as [u8; 0]);
    assert_eq!(
        before,
        fs::metadata(hook(root.path(), "pre-commit"))
            .unwrap()
            .modified()
            .unwrap()
    );
    // A fresh CI job can execute after setup without another approval.
    let path = root.path().join(".please/rules/checks/always-ok/rule.toml");
    fs::write(
        &path,
        fs::read_to_string(&path)
            .unwrap()
            .replace("enabled = true", "enabled = false"),
    )
    .unwrap();
    ok(cli(root.path(), &["run", "--at", "first"]));
    let removed = ok(cli(root.path(), &["sync", "--yes"]));
    assert_eq!(removed.stdout, b"Synchronization completed successfully.\n");
    assert!(String::from_utf8_lossy(&removed.stderr).contains("  Remove owned hook: "));
    for event in reconciliation::GIT_EVENTS {
        assert!(!hook(root.path(), event).exists());
    }
}

#[test]
// @verifies REQ-0293: hook conflicts and invalid configuration exit 2 and preserve the prior report.
fn auto_approve_preserves_conflicts_and_full_configuration_validation() {
    let root = project(&["pre-commit", "pre-push"]);
    let path = hook(root.path(), "pre-push");
    let foreign = "#!/usr/bin/env python3\nprint('custom')\n";
    executable(&path, foreign);
    let report = root.path().join(".please/reports/1.json");
    fs::write(&report, "prior report").unwrap();
    let output = cli(root.path(), &["sync", "--yes"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(fs::read_to_string(&path).unwrap(), foreign);
    assert!(!hook(root.path(), "pre-commit").exists());
    fs::remove_file(&path).unwrap();
    assignments_write(root.path(), &["missing"]);
    assert_eq!(cli(root.path(), &["sync", "--yes"]).status.code(), Some(2));
    assert!(!hook(root.path(), "pre-commit").exists());
    assert_eq!(fs::read_to_string(&report).unwrap(), "prior report");
}

#[test]
fn auto_approve_cannot_bypass_hook_recursion_protection() {
    let root = project(&["pre-commit"]);
    checker(root.path(), "please sync --yes\n");
    ok(cli(root.path(), &["sync", "--yes"]));
    let before = fs::read(hook(root.path(), "pre-commit")).unwrap();
    // Invoking the managed wrapper directly exercises the guard without a commit.
    let output = hooked_git(root.path(), &["hook", "run", "pre-commit"]);
    assert!(!output.status.success());
    let report = please::report::read(root.path()).unwrap();
    assert!(
        report.results[0]
            .stderr
            .as_ref()
            .unwrap()
            .text
            .contains("recursive Please Behave hook execution blocked")
    );
    assert_eq!(fs::read(hook(root.path(), "pre-commit")).unwrap(), before);
}

#[test]
// @verifies REQ-0304: all three supported Git events install and execute their own rules.
fn fixed_hooks_select_only_their_own_effective_rules() {
    // @verifies REQ-0147: each managed hook runs only its own point and rejects a mismatched association.
    let root = project(&["check", "first"]);
    // A local Rule Set overrides the Rule's own custom assignment.
    support::check_args(
        root.path(),
        "set-rule",
        &["first"],
        "@context",
        &point_is("commit-msg"),
    );
    support::write(
        root.path(),
        ".please/rulesets/message/ruleset.toml",
        "id = 'message'\ndescription = 'Message checks'\nrules = ['.please/rules/checks/set-rule']\nrun_at = ['commit-msg']\n",
    );
    for event in ["pre-commit", "pre-push"] {
        support::check_args(root.path(), event, &[event], "@context", &point_is(event));
    }
    ok(cli(root.path(), &["sync", "--yes"]));
    for (event, expected) in [
        ("pre-commit", "pre-commit"),
        ("commit-msg", "set-rule"),
        ("pre-push", "pre-push"),
    ] {
        ok(hooked_git(root.path(), &["hook", "run", event]));
        let report = please::report::read(root.path()).unwrap();
        assert_eq!(report.plan.at, event);
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].id, expected);
        for point in ["check", "first"] {
            let error = reconciliation::prepare(
                &config::load(root.path()).unwrap(),
                Some(HookInvocation {
                    event: event.into(),
                    path: hook(root.path(), event),
                    arguments: vec![],
                }),
                Some(point),
                false,
            )
            .err()
            .unwrap();
            assert!(error.to_string().contains("must match its Git event"));
        }
    }
}

#[test]
// @verifies REQ-0314: checks cannot recursively start execution or synchronization in the same repository.
fn direct_execution_blocks_nested_execution_and_reconciliation() {
    for point in ["check", "first", "pre-push"] {
        for nested in [format!("run --at {point}"), "sync --yes".into()] {
            let root = project(&[point]);
            // Bound the regression case: a missing guard admits one nested run,
            // which exits successfully instead of recursively launching more runs.
            checker(
                root.path(),
                &format!(
                    "if [ \"${{TEST_RECURSION:-}}\" = 1 ]; then\n echo 'nested execution admitted'\n exit 0\nfi\nexport TEST_RECURSION=1\nexec {:?} {nested}\n",
                    env!("CARGO_BIN_EXE_please")
                ),
            );
            if point == "pre-push" {
                synchronize(root.path());
            }
            let output = cli(root.path(), &["run", "--at", point]);
            assert_eq!(output.status.code(), Some(2), "{point}: {nested}");
            let report = please::report::read(root.path()).unwrap();
            let item = &report.results[0];
            assert_eq!(item.status, please::report::Status::Error);
            assert!(
                item.stderr
                    .as_ref()
                    .unwrap()
                    .text
                    .contains("recursive Please Behave hook execution blocked")
            );
            assert!(
                !item
                    .stdout
                    .as_ref()
                    .unwrap()
                    .text
                    .contains("nested execution admitted")
            );
            assert_eq!(report.results.len(), 1);
        }
    }
}

#[test]
fn only_effective_builtin_assignments_require_hooks() {
    let root = project(&["first", "check"]);
    synchronize(root.path());
    for event in reconciliation::GIT_EVENTS {
        assert!(!hook(root.path(), event).exists());
    }
    assignments_write(root.path(), &["pre-commit"]);
    synchronize(root.path());
    assert!(hook(root.path(), "pre-commit").exists());
    assert!(!hook(root.path(), "pre-push").exists());
    assignments_write(root.path(), &["check"]);
    synchronize(root.path());
    assert!(!hook(root.path(), "pre-commit").exists());
}

#[test]
// @verifies REQ-0299: custom and check points execute without inspecting or changing missing or stale hooks.
fn explicit_points_execute_noninteractively_without_inspecting_or_changing_hooks() {
    // @verifies REQ-0148: check and custom points execute with missing, stale or unusable hook locations.
    let root = project(&["pre-commit"]);
    support::check(
        root.path(),
        "always-ok",
        &["check", "first", "pre-commit"],
        "git --version\n",
    );
    // A required hook is missing: execution must not ask to install it.
    for point in ["check", "first"] {
        let output = cli(root.path(), &["run", "--at", point]);
        ok(output);
        assert!(!hook(root.path(), "pre-commit").exists());
        assert!(!hook(root.path(), "pre-push").exists());
        assert_eq!(please::report::read(root.path()).unwrap().results.len(), 1);
    }
    ok(cli(root.path(), &["sync", "--yes"]));
    let file = hook(root.path(), "pre-commit");
    let stale = fs::read_to_string(&file)
        .unwrap()
        .replace("--at 'pre-commit'", "--at 'first'");
    fs::write(&file, &stale).unwrap();
    assert!(
        !reconciliation::inspect(&config::load(root.path()).unwrap())
            .unwrap()
            .synchronized()
    );
    let permissions = fs::metadata(&file).unwrap().permissions().mode();
    for point in ["check", "first"] {
        ok(cli(root.path(), &["run", "--at", point]));
        assert_eq!(fs::read_to_string(&file).unwrap(), stale);
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode(),
            permissions
        );
        assert!(!hook(root.path(), "pre-push").exists());
    }
    // Even hook locations that reconciliation rejects are irrelevant to direct execution.
    ok(git(
        root.path(),
        &["config", "core.hooksPath", ".please/config.toml"],
    ));
    for point in ["check", "first"] {
        ok(cli(root.path(), &["run", "--at", point]));
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), stale);
    assert!(!root.path().join(".github").exists());
}

#[test]
// @verifies REQ-0310: each installed hook has one delimited section identifying its owning repository.
fn managed_sections_identify_the_repository() {
    assert_eq!(
        reconciliation::GIT_EVENTS
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>(),
        ["pre-commit", "commit-msg", "pre-push"]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
    );
    let first = project(reconciliation::GIT_EVENTS);
    let second = project(reconciliation::GIT_EVENTS);
    synchronize(first.path());
    synchronize(second.path());
    let owner = |root: &Path| {
        let mut owners = std::collections::BTreeSet::new();
        for event in reconciliation::GIT_EVENTS {
            let text = fs::read_to_string(hook(root, event)).unwrap();
            assert_eq!(text.matches("# BEGIN PLEASE MANAGED\n").count(), 1);
            assert_eq!(text.matches("# END PLEASE MANAGED\n").count(), 1);
            let section = text
                .split_once("# BEGIN PLEASE MANAGED\n")
                .unwrap()
                .1
                .split_once("# END PLEASE MANAGED\n")
                .unwrap()
                .0;
            let values: Vec<_> = section
                .lines()
                .filter_map(|line| line.strip_prefix("# Please Behave repository: "))
                .collect();
            assert_eq!(values.len(), 1);
            assert_ne!(values[0], "");
            owners.insert(values[0].to_owned());
        }
        assert_eq!(owners.len(), 1);
        owners.into_iter().next().unwrap()
    };
    assert_ne!(owner(first.path()), owner(second.path()));
}

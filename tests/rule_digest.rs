// @verifies REQ-0352 REQ-0353 REQ-0376 REQ-0377
#[path = "../src/rule_digest/canonical.rs"]
mod canonical;
mod support;

use please::rule_digest::{RuleSource, from_directory};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;
use support::{command, hex, write};

const REMOTE: &str = "ssh://git@GitHub.COM:443/example/catalog.git";
const SOURCE: &str = "github.com/example/catalog";
const CHECK: &str = ".please/rules/checks/format";
const DEFINITION: &str = "id = 'format'\nversion = '1.0'\ndescription = 'Check formatting'\n\n[check]\ncommand = '@rule/check.sh'\ntimeout_seconds = 30\n";
const KNOWLEDGE: &str = "purpose: Keep formatting consistent.\n";
const SCRIPT: &str = "#!/bin/sh\ncargo fmt --check\n";
const REFERENCE: &str = "Formatting follows rustfmt.\n";

#[derive(Deserialize)]
struct Vector {
    name: String,
    input: Value,
    digest: String,
}

fn vectors() -> Vec<Vector> {
    // Unmodified from please-behave/ledger at 643a8d2d,
    // why/contracts/rule-digest/vectors-v2.json (ledger CON-0005).
    serde_json::from_str(include_str!("fixtures/ledger-rule-digest-vectors.json")).unwrap()
}

fn sha256(content: &[u8]) -> String {
    format!("sha256:{}", hex(&Sha256::digest(content)))
}

fn write_check(root: &Path) {
    write(root, &format!("{CHECK}/rule.toml"), DEFINITION);
    write(root, &format!("{CHECK}/rule.yaml"), KNOWLEDGE);
    write(root, &format!("{CHECK}/check.sh"), SCRIPT);
    write(root, &format!("{CHECK}/docs/reference.md"), REFERENCE);
}

fn expected_check() -> String {
    canonical::digest(json!({
        "source": SOURCE,
        "path": CHECK,
        "id": "format",
        "version": "1.0",
        "kind": "check",
        "description": "Check formatting",
        "knowledge": {"purpose": "Keep formatting consistent."},
        "definition": {
            "id": "format",
            "version": "1.0",
            "description": "Check formatting",
            "check": {"command": "@rule/check.sh", "timeout_seconds": 30}
        },
        "files": {
            "check.sh": sha256(SCRIPT.as_bytes()),
            "docs/reference.md": sha256(REFERENCE.as_bytes())
        },
        "shared_files": {}
    }))
    .unwrap()
}

fn imported(root: &Path, path: &str) -> anyhow::Result<Option<String>> {
    from_directory(RuleSource::Imported { git: REMOTE }, root, Path::new(path))
}

fn git(root: &Path, args: &[&str]) {
    assert!(
        command("git")
            .args(args)
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
}

fn repository() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "-q", "."]);
    git(root.path(), &["remote", "add", "origin", REMOTE]);
    root
}

fn local(root: &Path) -> Option<String> {
    from_directory(RuleSource::Local, root, Path::new(CHECK)).unwrap()
}

#[test]
fn matches_the_ledger_vectors() {
    for vector in vectors() {
        assert_eq!(
            canonical::digest(vector.input).unwrap(),
            vector.digest,
            "{}",
            vector.name
        );
    }
}

#[test]
fn covers_the_parsed_definition_and_the_file_manifest() {
    let root = tempfile::tempdir().unwrap();
    write_check(root.path());
    assert_eq!(
        imported(root.path(), CHECK).unwrap(),
        Some(expected_check())
    );
}

#[test]
fn local_rules_use_tracked_files_with_working_tree_content() {
    let root = repository();
    write_check(root.path());
    git(root.path(), &["add", "."]);
    let expected = Some(expected_check());
    assert_eq!(local(root.path()), expected);
    assert_eq!(
        from_directory(
            RuleSource::Imported {
                git: "https://github.com/example/catalog/"
            },
            root.path(),
            Path::new(".please//rules/checks/./format"),
        )
        .unwrap(),
        expected
    );

    write(root.path(), &format!("{CHECK}/notes.txt"), "untracked\n");
    assert_eq!(local(root.path()), expected);

    write(
        root.path(),
        &format!("{CHECK}/check.sh"),
        "#!/bin/sh\nexit 0\n",
    );
    assert_ne!(local(root.path()), expected);
}

#[test]
fn knowledge_uses_parsed_yaml_without_comments_formatting_or_line_endings() {
    let root = tempfile::tempdir().unwrap();
    write_check(root.path());
    let knowledge = format!("{CHECK}/rule.yaml");
    write(
        root.path(),
        &knowledge,
        "purpose: Fixture\nitems: [\"one\\ntwo\\n\", true]\n",
    );
    let expected = imported(root.path(), CHECK).unwrap();
    for text in [
        "# Comment\npurpose: 'Fixture'\nitems:\n  - |\n    one\n    two\n  - !!bool \"true\"\n",
        "items: [\"one\\ntwo\\n\", true]\r\npurpose: Fixture # comment\r\n",
    ] {
        write(root.path(), &knowledge, text);
        assert_eq!(imported(root.path(), CHECK).unwrap(), expected);
    }
}

#[test]
fn reordering_or_reformatting_the_definition_keeps_the_digest() {
    let root = tempfile::tempdir().unwrap();
    write_check(root.path());
    let expected = Some(expected_check());
    for text in [
        "version = '1.0'\ndescription = 'Check formatting'\nid = 'format'\n[check]\ntimeout_seconds = 30\ncommand = \"@rule/check.sh\"\n",
        "# Formatting\r\nid = \"format\"\r\nversion = \"1.0\"\r\ndescription = \"Check formatting\"\r\ncheck = { timeout_seconds = 0x1e, command = '@rule/check.sh' }\r\n",
    ] {
        write(root.path(), &format!("{CHECK}/rule.toml"), text);
        assert_eq!(imported(root.path(), CHECK).unwrap(), expected, "{text}");
    }
}

#[test]
fn every_covered_value_and_file_changes_the_digest() {
    let root = tempfile::tempdir().unwrap();
    write_check(root.path());
    let original = imported(root.path(), CHECK).unwrap();
    assert!(original.is_some());
    let definition = format!("{CHECK}/rule.toml");

    for (path, content) in [
        (definition.as_str(), DEFINITION.replace("30", "31")),
        (
            definition.as_str(),
            DEFINITION.replace("description", "enabled = false\ndescription"),
        ),
        (
            definition.as_str(),
            DEFINITION.replace("version = '1.0'", "version = '1.0.1'"),
        ),
        (
            &format!("{CHECK}/check.sh"),
            "#!/bin/sh\nexit 0\n".to_owned(),
        ),
        (
            &format!("{CHECK}/docs/reference.md"),
            "Other reference.\n".to_owned(),
        ),
        (&format!("{CHECK}/tests/check_test.sh"), "test\n".to_owned()),
        (
            &format!("{CHECK}/rule.yaml"),
            "purpose: Other purpose.\n".to_owned(),
        ),
    ] {
        write_check(root.path());
        write(root.path(), path, &content);
        assert_ne!(imported(root.path(), CHECK).unwrap(), original, "{path}");
        std::fs::remove_dir_all(root.path().join(".please")).unwrap();
    }

    write_check(root.path());
    assert_ne!(
        from_directory(
            RuleSource::Imported {
                git: "git@github.com:example/other.git"
            },
            root.path(),
            Path::new(CHECK)
        )
        .unwrap(),
        original
    );
}

#[test]
fn text_files_ignore_line_endings_and_binary_files_are_hashed_as_is() {
    let root = tempfile::tempdir().unwrap();
    write_check(root.path());
    let expected = imported(root.path(), CHECK).unwrap();
    write(
        root.path(),
        &format!("{CHECK}/check.sh"),
        &SCRIPT.replace('\n', "\r\n"),
    );
    assert_eq!(imported(root.path(), CHECK).unwrap(), expected);
    write(
        root.path(),
        &format!("{CHECK}/check.sh"),
        &SCRIPT.replace('\n', "\r"),
    );
    assert_eq!(imported(root.path(), CHECK).unwrap(), expected);

    let binary = root.path().join(CHECK).join("data.bin");
    std::fs::write(&binary, b"\xff\x00\n").unwrap();
    let lf = imported(root.path(), CHECK).unwrap();
    std::fs::write(&binary, b"\xff\x00\r\n").unwrap();
    assert_ne!(imported(root.path(), CHECK).unwrap(), lf);
}

#[test]
fn symbolic_links_and_floats_make_the_rule_ineligible() {
    let root = tempfile::tempdir().unwrap();
    write_check(root.path());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("check.sh", root.path().join(CHECK).join("link.sh")).unwrap();
        let error = imported(root.path(), CHECK).unwrap_err();
        assert!(format!("{error:#}").contains("symbolic link"), "{error:#}");
    }

    let review = ".please/rules/reviews/summary";
    write(
        root.path(),
        &format!("{review}/rule.toml"),
        "id = 'summary'\nversion = '1.0'\ndescription = 'Review'\n[review]\nprompt = 'prompt.md'\n[review.parameters]\ntemperature = 0.2\n",
    );
    write(root.path(), &format!("{review}/rule.yaml"), KNOWLEDGE);
    write(root.path(), &format!("{review}/prompt.md"), "Review.\n");
    let error = imported(root.path(), review).unwrap_err();
    assert!(
        format!("{error:#}").contains("review.parameters.temperature is a float"),
        "{error:#}"
    );
}

#[test]
fn nested_rule_and_rule_set_directories_are_excluded() {
    let root = tempfile::tempdir().unwrap();
    write_check(root.path());
    let expected = imported(root.path(), CHECK).unwrap();
    write(
        root.path(),
        &format!("{CHECK}/nested/rule.toml"),
        "id = 'nested'\n",
    );
    write(
        root.path(),
        &format!("{CHECK}/nested/script.sh"),
        "nested\n",
    );
    write(
        root.path(),
        &format!("{CHECK}/sets/core/ruleset.toml"),
        "id = 'core'\n",
    );
    write(
        root.path(),
        &format!("{CHECK}/sets/core/deep/file"),
        "set\n",
    );
    assert_eq!(imported(root.path(), CHECK).unwrap(), expected);
}

#[test]
fn unversioned_rules_have_no_digest_and_invalid_knowledge_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    write_check(root.path());
    write(
        root.path(),
        &format!("{CHECK}/rule.toml"),
        &DEFINITION.replace("version = '1.0'\n", ""),
    );
    assert_eq!(imported(root.path(), CHECK).unwrap(), None);

    write_check(root.path());
    for invalid in [
        "- item",
        "flag: 1",
        "flag: null",
        "true: value",
        "key: first\nkey: second",
        "\"\\r\\n\": first\n\"\\n\": second",
        "key: first\n---\nkey: second",
        "key: &key [*key]",
    ] {
        write(root.path(), &format!("{CHECK}/rule.yaml"), invalid);
        assert!(imported(root.path(), CHECK).is_err(), "{invalid}");
    }
}

const SHARED_DEFINITION: &str = "id = 'format'\nversion = '1.0'\ndescription = 'Check formatting'\nshared_paths = ['lib', 'tools/helper.sh']\n\n[check]\ncommand = '@rule/check.sh @source/lib/util.sh @source/tools/helper.sh'\ntimeout_seconds = 30\n";

fn write_shared(root: &Path) {
    write_check(root);
    write(root, &format!("{CHECK}/rule.toml"), SHARED_DEFINITION);
    write(root, "lib/util.sh", "util\n");
    write(root, "lib/deep/more.sh", "more\n");
    write(root, "tools/helper.sh", "helper\n");
    write(root, "tools/other.sh", "other\n");
}

fn expected_shared() -> String {
    canonical::digest(json!({
        "source": SOURCE,
        "path": CHECK,
        "id": "format",
        "version": "1.0",
        "kind": "check",
        "description": "Check formatting",
        "knowledge": {"purpose": "Keep formatting consistent."},
        "definition": {
            "id": "format",
            "version": "1.0",
            "description": "Check formatting",
            "shared_paths": ["lib", "tools/helper.sh"],
            "check": {
                "command": "@rule/check.sh @source/lib/util.sh @source/tools/helper.sh",
                "timeout_seconds": 30
            }
        },
        "files": {
            "check.sh": sha256(SCRIPT.as_bytes()),
            "docs/reference.md": sha256(REFERENCE.as_bytes())
        },
        "shared_files": {
            "lib/deep/more.sh": sha256(b"more\n"),
            "lib/util.sh": sha256(b"util\n"),
            "tools/helper.sh": sha256(b"helper\n")
        }
    }))
    .unwrap()
}

fn shared_with(root: &Path, shared: &str, command: &str) -> anyhow::Result<Option<String>> {
    write_shared(root);
    write(
        root,
        &format!("{CHECK}/rule.toml"),
        &SHARED_DEFINITION
            .replace("['lib', 'tools/helper.sh']", shared)
            .replace("@source/lib/util.sh @source/tools/helper.sh", command),
    );
    imported(root, CHECK)
}

#[test]
fn declared_directories_and_files_enter_the_digest() {
    let root = tempfile::tempdir().unwrap();
    write_shared(root.path());
    assert_eq!(
        imported(root.path(), CHECK).unwrap(),
        Some(expected_shared())
    );
}

#[test]
fn imported_rules_resolve_declared_paths_in_their_snapshot() {
    let root = repository();
    write_shared(root.path());
    git(root.path(), &["add", "."]);
    assert_eq!(local(root.path()), Some(expected_shared()));
    assert_eq!(
        imported(root.path(), CHECK).unwrap(),
        Some(expected_shared())
    );
}

#[test]
fn a_change_in_a_declared_path_changes_the_digest_of_every_rule_declaring_it() {
    let root = tempfile::tempdir().unwrap();
    write_shared(root.path());
    let second = ".please/rules/checks/second";
    write(
        root.path(),
        &format!("{second}/rule.toml"),
        &SHARED_DEFINITION
            .replace("'format'", "'second'")
            .replace("'tools/helper.sh'", "'tools/helper.sh', 'tools/other.sh'"),
    );
    write(root.path(), &format!("{second}/rule.yaml"), KNOWLEDGE);
    write(root.path(), &format!("{second}/check.sh"), SCRIPT);
    let digests = |root: &Path| {
        (
            imported(root, CHECK).unwrap(),
            imported(root, second).unwrap(),
        )
    };
    let original = digests(root.path());

    write(root.path(), "tools/other.sh", "changed\n");
    let changed = digests(root.path());
    assert_eq!(changed.0, original.0);
    assert_ne!(changed.1, original.1);

    for path in ["lib/deep/more.sh", "tools/helper.sh"] {
        write(root.path(), path, "changed\n");
        let changed = digests(root.path());
        assert_ne!(changed.0, original.0, "{path}");
        assert_ne!(changed.1, original.1, "{path}");
    }

    write_shared(root.path());
    write(root.path(), "unrelated.txt", "unrelated\n");
    assert_eq!(imported(root.path(), CHECK).unwrap(), original.0);
}

#[test]
fn adding_or_removing_a_declared_path_changes_the_digest() {
    let root = tempfile::tempdir().unwrap();
    let command = "@source/lib/util.sh";
    let one = shared_with(root.path(), "['lib']", command).unwrap();
    let two = shared_with(root.path(), "['lib', 'tools/helper.sh']", command).unwrap();
    assert_ne!(one, two);
}

#[test]
fn an_undeclared_source_reference_leaves_the_rule_without_a_digest() {
    let root = tempfile::tempdir().unwrap();
    for command in [
        "@source/tools/other.sh",
        "@source/libs/util.sh",
        "@source/lib",
    ] {
        let shared = if command.ends_with("lib") {
            "['lib/deep']"
        } else {
            "['lib']"
        };
        let error = shared_with(root.path(), shared, command).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains(&format!("{command:?}")) && message.contains("rule format"),
            "{message}"
        );
        std::fs::remove_dir_all(root.path().join(".please")).unwrap();
    }
    shared_with(
        root.path(),
        "[]",
        "@source/.please/rules/checks/format/check.sh @repo/lib/util.sh",
    )
    .unwrap();
}

#[test]
fn invalid_declarations_leave_the_rule_without_a_digest() {
    let root = tempfile::tempdir().unwrap();
    let too_long = format!("['{}']", "a".repeat(257));
    let too_many = format!(
        "[{}]",
        (0..65)
            .map(|n| format!("'lib/{n}'"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    for (shared, reason) in [
        (
            "['.please/rules/checks/format']",
            "must not lie inside .please",
        ),
        ("['.please']", "must not lie inside .please"),
        ("['lib/../tools']", "without ., .., backslashes"),
        ("['..']", "without ., .., backslashes"),
        ("['/etc']", "without ., .., backslashes"),
        ("['.']", "without ., .., backslashes"),
        ("['C:/tools']", "without ., .., backslashes"),
        ("['lib//deep']", "without ., .., backslashes"),
        ("['missing']", "does not exist or has no tracked files"),
        (too_long.as_str(), "at most 256 characters"),
        (too_many.as_str(), "at most 64 paths"),
    ] {
        let error = shared_with(root.path(), shared, "@rule/check.sh").unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains(reason) && message.contains("rule format"),
            "{shared}: {message}"
        );
        std::fs::remove_dir_all(root.path().join(".please")).unwrap();
    }

    write_shared(root.path());
    write(root.path(), "sets/core/ruleset.toml", "id = 'core'\n");
    write(root.path(), "sets/core/tool.sh", "tool\n");
    let error = shared_with(root.path(), "['sets/core']", "@rule/check.sh").unwrap_err();
    assert!(
        format!("{error:#}").contains("Rule Set directory"),
        "{error:#}"
    );
}

#[test]
fn untracked_declarations_and_links_leave_a_local_rule_without_a_digest() {
    let root = repository();
    write_shared(root.path());
    git(root.path(), &["add", "."]);
    write(root.path(), "extra/new.sh", "new\n");
    write(
        root.path(),
        &format!("{CHECK}/rule.toml"),
        &SHARED_DEFINITION
            .replace("'lib'", "'extra'")
            .replace("@source/lib/util.sh", "@source/extra/new.sh"),
    );
    git(root.path(), &["add", &format!("{CHECK}/rule.toml")]);
    let error = from_directory(RuleSource::Local, root.path(), Path::new(CHECK)).unwrap_err();
    assert!(
        format!("{error:#}")
            .contains("shared path \"extra\" does not exist or has no tracked files"),
        "{error:#}"
    );

    #[cfg(unix)]
    {
        write(
            root.path(),
            &format!("{CHECK}/rule.toml"),
            SHARED_DEFINITION,
        );
        std::os::unix::fs::symlink("util.sh", root.path().join("lib/link.sh")).unwrap();
        git(root.path(), &["add", "."]);
        for result in [
            from_directory(RuleSource::Local, root.path(), Path::new(CHECK)),
            imported(root.path(), CHECK),
        ] {
            assert!(format!("{:#}", result.unwrap_err()).contains("lib/link.sh"),);
        }
    }
}

#[test]
fn configuration_header_leaves_the_rule_digest_unchanged() {
    // @verifies REQ-0352, REQ-0353
    let root = repository();
    write_check(root.path());
    git(root.path(), &["add", "."]);
    let expected = Some(expected_check());
    write(
        root.path(),
        &format!("{CHECK}/rule.toml"),
        &format!("format = 2\nkind = \"please-behave/rule\"\n{DEFINITION}"),
    );
    assert_eq!(local(root.path()), expected);
    assert_eq!(imported(root.path(), CHECK).unwrap(), expected);
}

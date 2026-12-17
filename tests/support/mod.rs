use std::{fmt::Write as _, fs, path::Path, process::Command};

pub fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    write_fixture(path, text).unwrap();
}

pub fn write_fixture(path: impl AsRef<Path>, text: impl AsRef<str>) -> std::io::Result<()> {
    let path = path.as_ref();
    let text = text.as_ref();
    let name = path.file_name().and_then(|name| name.to_str());
    let kind = match name {
        Some("config.toml") if path.parent().is_some_and(|p| p.ends_with(".please")) => {
            Some("project")
        }
        Some("rule.toml") => Some("rule"),
        Some("ruleset.toml") => Some("rule-set"),
        Some("adapter.toml") => Some("adapter"),
        Some(_)
            if path.extension().is_some_and(|ext| ext == "toml")
                && path.parent().is_some_and(|p| p.ends_with("adapters")) =>
        {
            Some("adapter")
        }
        _ => None,
    };
    if let Some(kind) = kind {
        if !text
            .lines()
            .any(|line| line.starts_with("kind =") || line.starts_with("format ="))
        {
            return fs::write(path, configuration_text(kind, text));
        }
    }
    fs::write(path, text)
}

pub fn configuration_text(kind: &str, body: &str) -> String {
    format!("kind = 'please-behave/{kind}'\nformat = 2\n{body}")
}

pub fn init_fixture(root: &Path) {
    please::init::init(root).unwrap();
}

pub fn check(root: &Path, id: &str, at: &[&str], script: &str) {
    check_args(root, id, at, "", script);
}

/// A check whose command passes `arguments` (references such as `@context`) to its script.
pub fn check_args(root: &Path, id: &str, at: &[&str], arguments: &str, script: &str) {
    let command = format!(
        "{} @rule/entrypoint {arguments}",
        if cfg!(windows) { "cmd /C" } else { "sh" }
    );
    let command = command.trim_end();
    write(
        root,
        &format!(".please/rules/checks/{id}/rule.toml"),
        &format!(
            "id = {id:?}\ndescription = 'Test check'\nenabled = true\nrun_at = {at:?}\n[check]\ncommand = {command:?}\ntimeout_seconds = 10\n"
        ),
    );
    write(
        root,
        &format!(".please/rules/checks/{id}/entrypoint"),
        script,
    );
}

pub fn review_path(root: &Path, id: &str) -> std::path::PathBuf {
    let directory = root.join(".please/rules/reviews").join(id);
    fs::create_dir_all(&directory).unwrap();
    fs::copy(
        root.join(".please/rules/reviews/product-consistency/prompt.md"),
        directory.join("prompt.md"),
    )
    .unwrap();
    directory.join("rule.toml")
}

/// Explicit test configuration; no executable is launched by in-memory adapters.
pub fn configure_adapter(root: &Path) {
    write_default_adapter(root, "command = 'fake-adapter'\ntimeout_seconds = 180\n");
}

pub fn write_default_adapter(root: &Path, definition: &str) {
    let config = root.join(".please/config.toml");
    let text = fs::read_to_string(&config).unwrap();
    if !text
        .lines()
        .any(|line| line.starts_with("default_adapter ="))
    {
        fs::write(config, format!("default_adapter = 'default'\n{text}")).unwrap();
    }
    write(root, ".please/adapters/default/adapter.toml", definition);
}

/// Provider-neutral process fixture validating execution context.
#[cfg(unix)]
pub fn context_adapter(directory: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = directory.join("fake-adapter");
    fs::write(&script, r#"#!/usr/bin/env python3
import json, os, sys
assert not [name for name in os.environ if name.startswith("PLEASE_")]
with open(os.environ["CONTEXT_CALLS"], "a") as log:
    log.write("review\n")
request = json.load(sys.stdin)
assert request['protocol_version'] == 1
assert request['execution_point'] == os.environ["EXPECTED_EXECUTION_POINT"]
assert os.path.isfile(request['context_file'])
print(json.dumps({'protocol_version': request['protocol_version'], 'reason': 'Context delivered', 'findings': [{'message': 'Evidence inspected', 'path': 'evidence', 'line': 1}]}))
"#).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// The only way tests start processes: the harness environment must never leak into them.
///
/// Removes every `PLEASE_*` and `GIT_*` variable plus `CI` and `GITHUB_ACTIONS`, which the
/// governor, Git hooks and CI export while running this very test suite.
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if text.starts_with("PLEASE_")
            || text.starts_with("GIT_")
            || matches!(text.as_ref(), "CI" | "GITHUB_ACTIONS")
        {
            command.env_remove(name);
        }
    }
    command
}

/// The trust store of a fixture whose processes run with `XDG_CONFIG_HOME` set to `config`.
///
/// Each fixture keeps its configuration in its own temporary directory, so no store is shared or outlives it.
pub fn trust_store(config: &Path) -> std::path::PathBuf {
    config.join("please")
}

/// Trust a repository for imports in the fixture's own trust store.
pub fn trust(config: &Path, repository: &Path) {
    trust_location(config, repository.to_str().unwrap());
}

/// Like [`trust`] for a Git location that is not a local path.
pub fn trust_location(config: &Path, location: &str) {
    please::external::trust::add(&trust_store(config), location).unwrap();
}

/// Commit everything so that the unpushed history is a change set for reviews at pre-push.
pub fn commit_all(root: &Path) {
    for args in [
        vec!["add", "-A"],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "fixture",
            "--allow-empty",
        ],
    ] {
        let status = command("git")
            .current_dir(root)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }
}

/// Stage everything so that the staged changes are a change set at pre-commit and commit-msg.
pub fn stage_all(root: &Path) {
    let status = command("git")
        .current_dir(root)
        .args(["add", "-A"])
        .status()
        .unwrap();
    assert!(status.success());
}

/// Validate real plan output against the authoritative API schema.
pub fn assert_plan_contract(value: &serde_json::Value) {
    static VALIDATOR: std::sync::OnceLock<jsonschema::Validator> = std::sync::OnceLock::new();
    let validator = VALIDATOR.get_or_init(|| {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../why/contracts/plan/plan.schema.json"))
                .unwrap();
        jsonschema::validator_for(&schema).unwrap()
    });
    let errors: Vec<_> = validator
        .iter_errors(value)
        .map(|error| error.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:#?}\n{value:#}");
}

/// Resolve the embedded Plan schema from bundled source; validation stays offline.
pub fn report_contract_validator() -> &'static jsonschema::Validator {
    static VALIDATOR: std::sync::OnceLock<jsonschema::Validator> = std::sync::OnceLock::new();
    VALIDATOR.get_or_init(|| {
        let plan: serde_json::Value =
            serde_json::from_str(include_str!("../../why/contracts/plan/plan.schema.json"))
                .unwrap();
        let schema: serde_json::Value = serde_json::from_str(include_str!(
            "../../why/contracts/report/report.schema.json"
        ))
        .unwrap();
        let registry = jsonschema::Registry::new()
            .add(plan["$id"].as_str().unwrap(), plan.clone())
            .unwrap()
            .prepare()
            .unwrap();
        jsonschema::options()
            .with_registry(&registry)
            .build(&schema)
            .unwrap()
    })
}

pub fn assert_report_contract(value: &serde_json::Value) {
    let errors: Vec<_> = report_contract_validator()
        .iter_errors(value)
        .map(|error| error.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:#?}\n{value:#}");
}

/// Validate raw Rule TOML against its configuration schema without resolving inputs.
pub fn rule_contract_validator() -> &'static jsonschema::Validator {
    static VALIDATOR: std::sync::OnceLock<jsonschema::Validator> = std::sync::OnceLock::new();
    VALIDATOR.get_or_init(|| {
        let schema: serde_json::Value = serde_json::from_str(include_str!(
            "../../why/contracts/configuration/rule.schema.json"
        ))
        .unwrap();
        let parameters: serde_json::Value = serde_json::from_str(include_str!(
            "../../why/contracts/configuration/parameters.schema.json"
        ))
        .unwrap();
        let registry = jsonschema::Registry::new()
            .add(parameters["$id"].as_str().unwrap(), parameters.clone())
            .unwrap()
            .prepare()
            .unwrap();
        jsonschema::options()
            .with_registry(&registry)
            .build(&schema)
            .unwrap()
    })
}

pub fn assert_rule_contract(text: &str) {
    let parsed: toml::Value = toml::from_str(text).unwrap();
    let value = serde_json::to_value(parsed).unwrap();
    let errors: Vec<_> = rule_contract_validator()
        .iter_errors(&value)
        .map(|error| error.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:#?}\n{text}");
}

/// A pseudo-terminal pair as files: the master side and the slave side, optionally sized.
#[cfg(unix)]
pub fn open_pty(size: Option<(u16, u16)>) -> (fs::File, fs::File) {
    use rustix::{
        pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
        termios::{Winsize, tcsetwinsize},
    };
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&master).unwrap();
    unlockpt(&master).unwrap();
    let name = ptsname(&master, Vec::new()).unwrap();
    let slave = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(i32::try_from(rustix::fs::OFlags::NOCTTY.bits()).unwrap())
        .open(std::ffi::OsStr::from_bytes(name.to_bytes()))
        .unwrap();
    if let Some((rows, columns)) = size {
        let size = Winsize {
            ws_row: rows,
            ws_col: columns,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        tcsetwinsize(&slave, size).unwrap();
    }
    (fs::File::from(master), slave)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

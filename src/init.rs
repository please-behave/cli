//! One-time project initialization: scaffolds `.please/` and never touches an existing one.
use crate::{
    config::{
        self, Config, ContextSettings, Execution, ExecutionPoints, ReportSettings, ReviewSettings,
        RuleDefinition, source_path,
    },
    discovery::{Document, format_two},
    limits::MAX_DISPLAY_FILES,
};
use anyhow::{Result, ensure};
use std::{collections::BTreeMap, fs, path::Path};

/// Drop empty lists and tables: TOML rejects the first `[[imports]]` a user adds after `imports = []`.
fn starter_document<T: Document + serde::Serialize>(value: &T) -> Result<String> {
    let document = format_two(value)?;
    let tables: Vec<_> = document
        .split("\n\n")
        .map(|table| {
            table
                .lines()
                .filter(|line| !line.ends_with(" = []"))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|table| !table.starts_with('[') || table.contains('\n'))
        .collect();
    Ok(tables.join("\n\n") + "\n")
}

/// Initialize configuration only when the configuration directory is absent.
pub fn init(root: &Path) -> Result<usize> {
    use std::{fs::OpenOptions, io::Write};
    let root = root.canonicalize()?;
    match root.join(config::path("")).symlink_metadata() {
        Ok(_) => anyhow::bail!("Already initialized (.please/ exists)."),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    crate::git_snapshot::require_root(&root)?;
    for relative in [
        "",
        "rules",
        "rules/checks",
        "rules/checks/always-ok",
        "rules/checks/deliberately-failing",
        "rules/reviews",
        "rules/reviews/product-consistency",
        "reports",
    ] {
        let relative = config::path(relative);
        let full = root.join(&relative);
        if full
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            fs::create_dir(&full)?;
        }
        ensure!(
            source_path(&root, &relative)?.is_dir(),
            "expected configuration directory"
        );
    }
    let project = root.file_name().unwrap_or_default().to_string_lossy();
    let config = Config {
        project: project.into_owned(),
        default_adapter: None,
        max_display_files: MAX_DISPLAY_FILES,
        execution: Execution::default(),
        context: ContextSettings::default(),
        report: ReportSettings::default(),
        review: ReviewSettings::default(),
        execution_points: ExecutionPoints::default(),
        publish: None,
        targets: vec![],
        imports: vec![],
        adapter_imports: vec![],
    };
    let (runner, entrypoint, pass, fail) = if cfg!(windows) {
        (
            "cmd /C",
            "index.cmd",
            "@git --version\r\n",
            "@exit /b 1\r\n",
        )
    } else {
        (
            "sh",
            "index.sh",
            "#!/bin/sh\nexec git --version\n",
            "#!/bin/sh\nexit 1\n",
        )
    };
    let check = |id: &str, description: &str, enabled: bool| -> Result<String> {
        starter_document(&RuleDefinition {
            id: id.into(),
            version: None,
            depends_on: None,
            name: None,
            description: description.into(),
            enabled,
            blocking: None,
            run_at: vec!["pre-push".into()],
            shared_paths: vec![],
            parameters: BTreeMap::default(),
            check: Some(crate::config::CheckDefinition {
                resource: None,
                command: crate::check_command::Command::new(&format!(
                    "{runner} @rule/{entrypoint}"
                ))?,
                timeout_seconds: 30,
                trigger: None,
            }),
            review: None,
        })
    };
    let review = RuleDefinition {
        id: "product-consistency".into(),
        version: None,
        depends_on: None,
        name: None,
        description: "Evaluate behavior against documented expectations".into(),
        enabled: false,
        blocking: Some(true),
        run_at: vec!["pre-push".into()],
        shared_paths: vec![],
        parameters: BTreeMap::default(),
        check: None,
        review: Some(crate::config::ReviewDefinition {
            parameters: BTreeMap::default(),
            include_content: true,
            include_change_set: false,
            trigger: None,
            adapter: None,
            prompt: "prompt.md".into(),
            context: vec![],
        }),
    };
    let files = [
        ("config.toml".into(), starter_document(&config)?),
        ("rules/checks/always-ok/rule.toml".into(), check("always-ok", "Example deterministic pass", true)?),
        (format!("rules/checks/always-ok/{entrypoint}"), pass.into()),
        ("rules/checks/deliberately-failing/rule.toml".into(), check("deliberately-failing", "Disabled example demonstrating failure", false)?),
        (format!("rules/checks/deliberately-failing/{entrypoint}"), fail.into()),
        ("rules/reviews/product-consistency/rule.toml".into(), starter_document(&review)?),
        ("rules/reviews/product-consistency/prompt.md".into(), "Evaluate the current working files against documented expectations. Cite concrete file paths and lines. Report uncertainty as ERROR, grounded contradictions as FAIL, and PASS only with evidence. Customize before enabling.\n".into()),
        ("reports/.gitignore".into(), "*\n!.gitignore\n".into()),
        (
            "README.md".into(),
            "# Please Behave configuration\n\n\
             This directory holds the project's settings (`config.toml`) and Rule definitions (`rules/`).\n\
             Please writes local run reports to `reports/`.\n\n\
             See the [published CLI documentation](https://please-behave.github.io/docs/cli.html)\n\
             for configuration guidance.\n"
                .into(),
        ),
    ];
    let mut created = 0;
    for (relative, text) in files {
        let full = root.join(config::path(&relative));
        match OpenOptions::new().write(true).create_new(true).open(&full) {
            Ok(mut file) => {
                file.write_all(text.as_bytes())?;
                #[cfg(unix)]
                if Path::new(&relative).extension().is_some_and(|e| e == "sh") {
                    use std::os::unix::fs::PermissionsExt;
                    file.set_permissions(fs::Permissions::from_mode(0o755))?;
                }
                created += 1;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let existing = source_path(&root, &config::path(&relative))?;
                ensure!(
                    existing.is_file(),
                    "configuration path must be a regular file"
                );
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(created)
}

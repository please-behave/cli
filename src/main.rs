use anyhow::{Context, Result};
use clap::{
    CommandFactory, Parser,
    error::{ContextKind, ContextValue, ErrorKind},
};
use please::{
    adapter::Configured,
    cli::{Cli, Fact, ProgressMode, Words},
    config, git_snapshot,
    publish::{Delivery, Outage},
    report,
    terminal::{self, Tone},
};
use std::{
    ffi::OsString,
    io::{IsTerminal, Write},
    num::NonZeroUsize,
    path::{Path, PathBuf},
};
fn version_line() -> String {
    format!("Please Behave {}", env!("CARGO_PKG_VERSION"))
}
/// Announces the executing binary before any other `run` output. Stdout carries the line only when
/// the configuration is valid and stdout is not reserved for JSON; otherwise it precedes the error.
fn announce<T>(loaded: Result<T>, stdout: bool) -> Result<T> {
    if stdout && loaded.is_ok() {
        println!("{}", version_line());
    } else {
        eprintln!("{}", terminal::clean(&version_line()));
    }
    loaded
}
fn init(root: &Path, color: bool) -> Result<i32> {
    let created = please::init::init(root)?;
    println!(
        "{}",
        terminal::paint(
            &format!("Initialized .please/ ({created} files created)."),
            Tone::Success,
            color
        )
    );
    Ok(0)
}
fn sync(root: &Path, yes: bool, color: bool) -> Result<i32> {
    please::reconciliation::ensure_not_recursive(root)?;
    let (project, imports_changed) = config::refresh(root)?;
    print_diagnostics(&project);
    let (_, hooks_changed) = please::reconciliation::prepare(&project, None, None, yes)?;
    println!(
        "{}",
        terminal::paint(
            if imports_changed || hooks_changed {
                "Synchronization completed successfully."
            } else {
                "Already synchronized."
            },
            Tone::Success,
            color
        )
    );
    Ok(0)
}
fn print_diagnostics(project: &please::config::Project) {
    for diagnostic in &project.effective.diagnostics {
        eprintln!("Note: {}", terminal::clean(diagnostic));
    }
}
fn trust(
    root: &Path,
    repository: Option<String>,
    remove: bool,
    list: bool,
    color: bool,
) -> Result<i32> {
    use please::external::trust;
    if list {
        for repository in trust::list(&trust::directory()?)? {
            println!("{}", terminal::clean(&repository));
        }
        return Ok(0);
    }
    let selector =
        please::external::repository_selector(&repository.context("missing repository")?, root)?;
    let identity = trust::identity(&selector);
    let store = trust::directory()?;
    let changed = if remove {
        trust::remove(&store, &selector)?
    } else {
        trust::add(&store, &selector)?
    };
    let message = match (remove, changed) {
        (false, true) => format!("Trusted {identity}."),
        (false, false) => format!("Already trusted {identity}."),
        (true, true) => format!("No longer trusting {identity}."),
        (true, false) => format!("Was not trusted: {identity}."),
    };
    println!(
        "{}",
        terminal::paint(&terminal::clean(&message), Tone::Success, color)
    );
    Ok(0)
}
fn plan(root: &Path, at: Option<&str>, checks_only: bool, json: bool, color: bool) -> Result<i32> {
    let prepared = announce(config::load(root), !json)
        .and_then(|project| please::planner::build(&project, at, checks_only));
    match prepared {
        Ok(prepared) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&prepared.plan)?);
            } else {
                print!("{}", terminal::render_plan(&prepared.plan, color));
            }
            Ok(if prepared.plan.executable() { 0 } else { 2 })
        }
        Err(error) if json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "plan_schema_version": please::planner::PLAN_SCHEMA_VERSION,
                    "status": "blocked",
                    "blocking_reasons": [format!("{error:#}")]
                }))?
            );
            Ok(2)
        }
        Err(error) => Err(error),
    }
}
struct RunOptions {
    progress: ProgressMode,
    checks_only: bool,
    max_parallel: Option<NonZeroUsize>,
    fail_fast: bool,
    at: Option<String>,
    git_hook: Option<String>,
    git_hook_path: Option<PathBuf>,
    hook_arguments: Vec<OsString>,
}
fn run(root: &Path, options: RunOptions, color: bool, no_color: bool) -> Result<i32> {
    let RunOptions {
        progress,
        checks_only,
        max_parallel,
        fail_fast,
        at,
        git_hook,
        git_hook_path,
        hook_arguments,
    } = options;
    let progress_color = terminal::error_color(no_color);
    let mut stderr = std::io::stderr().lock();
    let redraw = terminal::progress_redraw(
        progress,
        stderr.is_terminal(),
        matches!(std::env::var("CI").as_deref(), Ok("true" | "1"))
            || matches!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true")),
        std::env::var("TERM").is_ok_and(|term| term == "dumb"),
    );
    let (width, height) = terminal::terminal_dimensions();
    let mut renderer = terminal::ProgressRenderer::new(redraw, progress_color, width, height);
    let started = std::time::Instant::now();
    let mut project = announce(config::load(root), true)?;
    if let Some(limit) = max_parallel {
        project.config.execution.max_parallel = limit;
    }
    print_diagnostics(&project);
    let invocation =
        git_hook
            .zip(git_hook_path)
            .map(|(event, path)| please::reconciliation::HookInvocation {
                event,
                path,
                arguments: hook_arguments,
            });
    let (hook_context, _) =
        please::reconciliation::prepare(&project, invocation, at.as_deref(), false)?;
    let no_rules = project.checks.is_empty() && project.reviews.is_empty();
    let publish = project.config.publish.clone();
    let run_id = hook_context
        .as_ref()
        .and_then(|hook| hook_run_id(root, publish.as_ref(), hook.event(), progress_color));
    let push = hook_context
        .as_ref()
        .filter(|hook| hook.event() == "pre-push")
        .map(|hook| (hook_remote(hook.arguments()), hook.push_input().to_owned()));
    let report = please::verify_project_with_fail_fast(
        project,
        &Configured,
        if checks_only {
            please::VerificationMode::ChecksOnly
        } else {
            please::VerificationMode::AllRules
        },
        at.as_deref(),
        hook_context.as_ref(),
        fail_fast,
        &mut |event| {
            // Progress must be visible before a slow command or adapter call finishes.
            // Losing the progress stream must not prevent writing the report.
            let _ = stderr.write_all(renderer.render(&event).as_bytes());
            let _ = stderr.flush();
        },
    )?;
    if no_rules {
        println!(
            "{}",
            terminal::paint("No rules defined yet.", Tone::Warning, color)
        );
    }
    print!(
        "{}",
        terminal::render_outcome(&report, report::milliseconds(started.elapsed()), color)
    );
    let outage = Outage::default();
    if let Some(settings) = publish.filter(|settings| settings.run_at.contains(&report.plan.at)) {
        match please::publish::send_run(root, &settings, &report, run_id.as_deref(), &outage) {
            Ok(Delivery::PassedOn) => {}
            Ok(kept @ Delivery::Kept) => {
                let _ = writeln!(std::io::stderr().lock(), "{}", kept.message());
            }
            Err(error) => hook_warning("deliver run attestation", &error, progress_color),
        }
    }
    let code = report.overall.exit_code();
    // Only a push that verification lets through sends its commits out.
    if let Some((remote, input)) = push.filter(|_| code == 0) {
        send_push(
            root,
            remote.as_deref(),
            &input,
            run_id.as_deref(),
            &outage,
            progress_color,
        );
    }
    Ok(code)
}

fn hook_remote(arguments: &[OsString]) -> Option<String> {
    arguments
        .first()
        .map(|name| name.to_string_lossy().into_owned())
}

fn send_push(
    root: &Path,
    remote: Option<&str>,
    input: &str,
    run_id: Option<&str>,
    outage: &Outage,
    color: bool,
) {
    if let Err(error) = please::publish::send_push(root, remote, input, run_id, outage) {
        hook_warning("deliver push record", &error, color);
    }
}

fn hook_run_id(
    root: &Path,
    settings: Option<&config::PublishSettings>,
    event: &str,
    color: bool,
) -> Option<String> {
    let run_id = match please::reconciliation::new_run_id() {
        Ok(run_id) => run_id,
        Err(error) => {
            hook_warning("generate hook run ID", &error, color);
            return None;
        }
    };
    if let Err(error) = please::reconciliation::track_run(root, settings, event, &run_id) {
        hook_warning("store hook run ID", &error, color);
    }
    Some(run_id)
}

fn hook_warning(action: &str, error: &anyhow::Error, color: bool) {
    let warning = terminal::clean(&format!("Warning: could not {action}: {error:#}"));
    let _ = writeln!(
        std::io::stderr().lock(),
        "{}",
        terminal::paint(&warning, Tone::Warning, color)
    );
}

/// Reporting hooks never block Git: failures only warn.
fn link_runs(result: Result<()>, color: bool) -> i32 {
    if let Err(error) = result {
        hook_warning("link hook runs to commits", &error, color);
    }
    0
}

fn post_rewrite(root: &Path, kind: &str) -> Result<()> {
    let input = hook_input()?;
    please::reconciliation::follow_rewrite(root, kind, &input)
}

fn pre_push(root: &Path, arguments: &[OsString], color: bool) -> i32 {
    match hook_input() {
        Ok(input) => send_push(
            root,
            hook_remote(arguments).as_deref(),
            &input,
            None,
            &Outage::default(),
            color,
        ),
        Err(error) => hook_warning("deliver push record", &error, color),
    }
    0
}

fn hook_input() -> Result<String> {
    let mut input = String::new();
    std::io::Read::read_to_string(
        &mut std::io::Read::take(std::io::stdin(), 16 * 1024 * 1024),
        &mut input,
    )
    .context("cannot read the hook input")?;
    Ok(input)
}

fn status(
    root: &Path,
    details: bool,
    selected: Option<u64>,
    color: bool,
    no_color: bool,
) -> Result<i32> {
    git_snapshot::require_root(root)?;
    let saved = report::saved(root)?;
    let Some(number) = selected
        .or(saved.last().copied())
        .filter(|number| saved.contains(number))
    else {
        eprintln!(
            "{}",
            terminal::paint(
                &match selected {
                    Some(number) => format!("No saved report {number}. Run: please status"),
                    None => "No saved report. Run: please run".to_string(),
                },
                Tone::Warning,
                terminal::error_color(no_color)
            )
        );
        return Ok(3);
    };
    let report = report::read_number(root, number)
        .with_context(|| format!("cannot read report {number}; rerun please run"))?;
    print!(
        "{}",
        if details {
            terminal::render_details(&report, color)
        } else {
            terminal::render(&report, color)
        }
    );
    match git_snapshot::compare_current(root, &report.snapshot, report.max_display_files) {
        Ok((changes, limitations)) => {
            for reason in &limitations {
                println!(
                    "{}",
                    terminal::paint(
                        &format!("  Current snapshot limitation: {}", terminal::clean(reason)),
                        Tone::Warning,
                        color
                    )
                );
            }
            print!("{}", terminal::render_changes(&changes, color));
            Ok(match changes.state.as_str() {
                "CURRENT" => report.overall.exit_code(),
                "STALE" => 1,
                _ => 2,
            })
        }
        Err(error) => {
            eprintln!(
                "{}",
                terminal::paint(
                    &terminal::clean(&format!("UNKNOWN: cannot inspect working files: {error:#}")),
                    Tone::Warning,
                    terminal::error_color(no_color)
                )
            );
            Ok(2)
        }
    }
}
fn execute(cli: Cli) -> Result<i32> {
    let root = std::env::current_dir()?.canonicalize()?;
    let color = terminal::use_color(cli.no_color);
    match cli.command {
        Words::Init => init(&root, color),
        Words::Sync { yes } => sync(&root, yes, color),
        Words::PostCommit => Ok(link_runs(
            please::reconciliation::assign_commit(&root),
            terminal::error_color(cli.no_color),
        )),
        Words::PostMerge => Ok(link_runs(
            please::reconciliation::assign_merge(&root),
            terminal::error_color(cli.no_color),
        )),
        Words::PostRewrite { kind } => Ok(link_runs(
            post_rewrite(&root, &kind),
            terminal::error_color(cli.no_color),
        )),
        Words::PrePush { hook_arguments } => Ok(pre_push(
            &root,
            &hook_arguments,
            terminal::error_color(cli.no_color),
        )),
        Words::Trust {
            repository,
            remove,
            list,
        } => trust(&root, repository, remove, list, color),
        Words::Run {
            progress,
            checks_only,
            max_parallel,
            fail_fast,
            at,
            plan: plan_only,
            json,
            git_hook,
            git_hook_path,
            hook_arguments,
        } => {
            if plan_only {
                return plan(&root, at.as_deref(), checks_only, json, color);
            }
            let options = RunOptions {
                progress,
                checks_only,
                max_parallel,
                fail_fast,
                at,
                git_hook,
                git_hook_path,
                hook_arguments,
            };
            run(&root, options, color, cli.no_color)
        }
        Words::Status {
            details,
            report: selected,
        } => status(&root, details, selected, color, cli.no_color),
        Words::Publish { gateway_url } => {
            let delivery =
                please::publish::send(&root, &please::publish::gateway_url(gateway_url)?)?;
            println!(
                "{}",
                terminal::paint(delivery.message(), Tone::Success, color)
            );
            Ok(0)
        }
        Words::Register {
            gateway_url,
            dry_run,
        } => {
            let show = |message: &str| {
                println!("{}", terminal::clean(message));
            };
            let result = if dry_run {
                please::register::dry_run(&root, show)
            } else {
                please::register::send(&root, &gateway_url.context("missing gateway URL")?, show)
            };
            match result {
                Ok(()) => Ok(0),
                Err(error) if error.is::<please::register::InvalidKnowledge>() => {
                    eprintln!(
                        "{}",
                        terminal::paint(
                            &terminal::clean(&format!("Please Behave: FAIL: {error:#}")),
                            Tone::Warning,
                            terminal::error_color(cli.no_color)
                        )
                    );
                    Ok(1)
                }
                Err(error) => Err(error),
            }
        }
        Words::Record {
            fact:
                Fact::Release {
                    gateway_url,
                    version,
                    commit,
                },
        } => {
            let message =
                please::record::release(&root, &gateway_url, &version, commit.as_deref())?;
            println!("{message}");
            Ok(0)
        }
        Words::Record {
            fact:
                Fact::Deployment {
                    gateway_url,
                    target,
                    repository,
                    version,
                    commit,
                },
        } => {
            let message = please::record::deployment(
                &root,
                &gateway_url,
                &target,
                &repository,
                version.as_deref(),
                commit.as_deref(),
            )?;
            println!("{message}");
            Ok(0)
        }
        Words::Help => {
            print!(
                "{}",
                terminal::render_help(&Cli::command().render_help().to_string(), color)
            );
            Ok(0)
        }
    }
}
/// A misplaced value can be the gateway address, which a public CI log must not show.
fn hide_misplaced_values(error: &mut clap::Error) {
    for kind in [ContextKind::InvalidArg, ContextKind::InvalidValue] {
        if matches!(error.get(kind), Some(ContextValue::String(value)) if value.contains("://")) {
            error.insert(kind, ContextValue::String("[redacted URL]".into()));
        }
    }
}
fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    let no_color = args.iter().any(|arg| arg == "--no-color");
    let code = match Cli::try_parse_from(&args) {
        Ok(cli) => match execute(cli) {
            Ok(code) => code,
            Err(error) => {
                eprintln!(
                    "{}",
                    terminal::paint(
                        &terminal::clean(&format!("Please Behave: ERROR: {error:#}")),
                        Tone::Warning,
                        terminal::error_color(no_color)
                    )
                );
                2
            }
        },
        Err(mut error) => match error.kind() {
            ErrorKind::DisplayHelp => {
                print!(
                    "{}",
                    terminal::render_help(&error.to_string(), terminal::use_color(no_color))
                );
                0
            }
            ErrorKind::DisplayVersion => {
                print!(
                    "{}",
                    terminal::paint(
                        &error.to_string(),
                        Tone::Accent,
                        terminal::use_color(no_color)
                    )
                );
                0
            }
            ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand if args.len() == 1 => {
                eprint!(
                    "{}",
                    terminal::render_help(&error.to_string(), terminal::error_color(no_color))
                );
                error.exit_code()
            }
            ErrorKind::InvalidSubcommand => {
                eprint!(
                    "{}",
                    terminal::render_help(
                        &Cli::command().render_help().to_string(),
                        terminal::error_color(no_color)
                    )
                );
                error.exit_code()
            }
            _ => {
                hide_misplaced_values(&mut error);
                eprint!("{error}");
                error.exit_code()
            }
        },
    };
    std::process::exit(code);
}

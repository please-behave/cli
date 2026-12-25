use crate::report::{Item, Report, Status};
use crate::{
    adapter, checks, config, context, git_snapshot, planner, process, reconciliation, report,
    reviews, scheduling,
};
use anyhow::Result;
use std::{collections::BTreeMap, path::Path};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VerificationMode {
    AllRules,
    ChecksOnly,
}

pub enum Progress<'a> {
    Plan {
        total: usize,
    },
    Phase(&'static str),
    RuleQueued {
        number: usize,
        total: usize,
        name: &'a str,
        description: &'a str,
        resource: Option<&'a str>,
    },
    Tick,
    RuleStarted {
        number: usize,
        total: usize,
        kind: &'static str,
        id: &'a str,
        name: &'a str,
        description: &'a str,
    },
    RuleFinished {
        number: usize,
        total: usize,
        item: &'a Item,
        name: &'a str,
        description: &'a str,
    },
}

pub fn verify(root: &Path, adapter: &dyn adapter::Adapter) -> Result<Report> {
    verify_project(config::load(root)?, adapter)
}

/// Verify an already validated project without loading configuration twice.
pub fn verify_project(project: config::Project, adapter: &dyn adapter::Adapter) -> Result<Report> {
    verify_project_with_progress(project, adapter, &mut |_| {})
}

/// Report execution events immediately, without coupling verification to terminal I/O.
pub fn verify_project_with_progress(
    project: config::Project,
    adapter: &dyn adapter::Adapter,
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<Report> {
    verify_project_with_mode(project, adapter, VerificationMode::AllRules, progress)
}

pub fn verify_project_with_mode(
    project: config::Project,
    adapter: &dyn adapter::Adapter,
    mode: VerificationMode,
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<Report> {
    verify_project_at(project, adapter, mode, None, progress)
}

pub fn verify_project_at(
    project: config::Project,
    adapter: &dyn adapter::Adapter,
    mode: VerificationMode,
    at: Option<&str>,
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<Report> {
    verify_project_with_context(project, adapter, mode, at, None, progress)
}

/// Execute rules after the command lifecycle has validated and reconciled the project.
pub fn verify_project_with_context(
    project: config::Project,
    adapter: &dyn adapter::Adapter,
    mode: VerificationMode,
    at: Option<&str>,
    hook: Option<&reconciliation::HookContext>,
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<Report> {
    verify_project_with_fail_fast(project, adapter, mode, at, hook, false, progress)
}

struct Execution<'a> {
    project: &'a config::Project,
    plan: &'a planner::Plan,
    names: &'a BTreeMap<String, String>,
    check_count: usize,
    total: usize,
    fail_fast: bool,
    hook: Option<&'a reconciliation::HookContext>,
}

fn announce_checks_only(check_count: usize, progress: &mut dyn FnMut(Progress<'_>)) {
    progress(Progress::Phase(
        "Checks only: reviews not run; no adapter call.",
    ));
    if check_count == 0 {
        progress(Progress::Phase("No active checks configured."));
    }
}

fn report_check_event(
    execution: &Execution<'_>,
    checks: &[&config::Check],
    event: &checks::Event<'_>,
    progress: &mut dyn FnMut(Progress<'_>),
) {
    let total = execution.total;
    let located = |index: &usize| {
        let check = checks[*index];
        (*index + 1, check, execution.names[&check.id].as_str())
    };
    match event {
        checks::Event::Tick => progress(Progress::Tick),
        checks::Event::Queued(index, resource) => {
            let (number, check, name) = located(index);
            progress(Progress::RuleQueued {
                number,
                total,
                name,
                description: &check.description,
                resource: *resource,
            });
        }
        checks::Event::Started(index) => {
            let (number, check, name) = located(index);
            progress(Progress::RuleStarted {
                number,
                total,
                kind: "check",
                id: &check.id,
                name,
                description: &check.description,
            });
        }
        checks::Event::Finished(index, item) => {
            let (number, check, name) = located(index);
            progress(Progress::RuleFinished {
                number,
                total,
                item,
                name,
                description: &check.description,
            });
        }
    }
}

fn run_checks(
    execution: &Execution<'_>,
    checks: &[&config::Check],
    progress: &mut dyn FnMut(Progress<'_>),
) -> Vec<Item> {
    let project = execution.project;
    let hook = execution.hook;
    if !execution.plan.executable() {
        return report_checks_not_run(execution, checks, progress);
    }
    let cancellation = (execution.fail_fast
        && project
            .config
            .execution
            .fail_fast_terminate_running_instances)
        .then(|| {
            process::Cancellation::new(std::time::Duration::from_secs(
                project.config.execution.fail_fast_termination_grace_seconds,
            ))
        });
    checks::schedule(
        checks,
        project.config.execution.max_parallel,
        execution.fail_fast,
        cancellation.as_ref(),
        &scheduling::History::load(&project.root),
        |check| checks::execute_cancellable(project, check, hook, cancellation.as_ref()),
        &mut |event| report_check_event(execution, checks, &event, progress),
    )
}

fn report_checks_not_run(
    execution: &Execution<'_>,
    checks: &[&config::Check],
    progress: &mut dyn FnMut(Progress<'_>),
) -> Vec<Item> {
    let mut items = Vec::new();
    for (offset, check) in checks.iter().enumerate() {
        let item = Item::simple(
            &check.id,
            "check",
            Status::NotRun,
            "Execution plan blocked; no command started".into(),
        );
        progress(Progress::RuleFinished {
            number: offset + 1,
            total: execution.total,
            item: &item,
            name: &execution.names[&check.id],
            description: &check.description,
        });
        items.push(item);
    }
    items
}

fn report_reviews_not_run(
    execution: &Execution<'_>,
    active: &[&config::Review],
    items: &mut Vec<Item>,
    progress: &mut dyn FnMut(Progress<'_>),
) {
    for (offset, review) in active.iter().enumerate() {
        let item = Item::simple(
            &review.id,
            "review",
            Status::NotRun,
            if execution.fail_fast && items.iter().any(report::prevents_success) {
                "Fail-fast triggered by deterministic checks or snapshot; no adapter call made"
                    .into()
            } else {
                "Deterministic check phase or snapshot failed; no adapter call made".into()
            },
        );
        progress(Progress::RuleFinished {
            number: execution.check_count + offset + 1,
            total: execution.total,
            item: &item,
            name: &execution.names[&review.id],
            description: &review.description,
        });
        items.push(item);
    }
}

fn execute_reviews(
    execution: &Execution<'_>,
    active: &[&config::Review],
    snapshot: &git_snapshot::Snapshot,
    review_input: Option<&crate::review_input::PreparedReviewInput>,
    adapter: &dyn adapter::Adapter,
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<(Vec<Item>, Option<report::TokenUsage>)> {
    let Execution {
        project,
        plan,
        names,
        check_count,
        total,
        fail_fast,
        ..
    } = *execution;
    let mut reported_reviews = std::collections::BTreeSet::new();
    let (results, usage) = reviews::execute_prepared_observed(
        project,
        active,
        snapshot,
        review_input
            .ok_or_else(|| anyhow::anyhow!("executable review plan has no prepared input"))?,
        adapter,
        &plan.at,
        &mut |review, completed| {
            // Publish the previous call before starting another one so
            // the progress board does not keep completed reviews running.
            for item in completed {
                if let Some(offset) = active.iter().position(|r| r.id == item.id)
                    && reported_reviews.insert(item.id.clone())
                {
                    progress(Progress::RuleFinished {
                        number: check_count + offset + 1,
                        total,
                        item,
                        name: &names[&item.id],
                        description: &active[offset].description,
                    });
                }
            }
            if fail_fast && completed.iter().any(report::prevents_success) {
                return false;
            }
            let Some(offset) = active.iter().position(|r| r.id == review.id) else {
                return false;
            };
            progress(Progress::RuleStarted {
                number: check_count + offset + 1,
                total,
                kind: "review",
                id: &review.id,
                name: &names[&review.id],
                description: &review.description,
            });
            true
        },
    );
    for (offset, item) in results.iter().enumerate() {
        if reported_reviews.contains(&item.id) {
            continue;
        }
        progress(Progress::RuleFinished {
            number: check_count + offset + 1,
            total,
            item,
            name: &names[&item.id],
            description: plan
                .scheduled
                .iter()
                .find(|r| r.id == item.id)
                .map_or("", |r| r.description.as_str()),
        });
    }
    Ok((results, usage))
}

fn run_reviews(
    execution: &Execution<'_>,
    active: &[&config::Review],
    prepared: &planner::PreparedPlan,
    adapter: &dyn adapter::Adapter,
    items: &mut Vec<Item>,
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<Option<report::TokenUsage>> {
    let snapshot = &prepared.snapshot;
    if report::overall(items) == Status::Pass {
        progress(Progress::Phase(
            "Comparing working files before the adapter call …",
        ));
        if let Some(error) = stability_error(&execution.project.root, snapshot) {
            items.push(error);
        }
    }
    if report::overall(items) != Status::Pass {
        report_reviews_not_run(execution, active, items, progress);
        return Ok(None);
    }
    let (results, usage) = execute_reviews(
        execution,
        active,
        snapshot,
        prepared.review_input.as_ref(),
        adapter,
        progress,
    )?;
    items.extend(results);
    Ok(usage)
}

fn finish_integrity_checks(
    root: &Path,
    snapshot: &git_snapshot::Snapshot,
    review_input: Option<&crate::review_input::PreparedReviewInput>,
    items: &mut Vec<Item>,
    progress: &mut dyn FnMut(Progress<'_>),
) {
    if snapshot.complete && !items.iter().any(|i| i.id == "please-tree-stability") {
        progress(Progress::Phase("Checking final working file state …"));
        if let Some(error) = stability_error(root, snapshot) {
            items.push(error);
        }
    }
    if let Some(input) = review_input {
        if let Err(error) = input.ensure_stable() {
            items.push(Item::simple(
                "please-commit-message-stability",
                "integrity",
                Status::Error,
                format!("Commit message unavailable or changed: {error:#}"),
            ));
        }
    }
}

fn apply_rule_metadata(plan: &planner::Plan, items: &mut [Item]) {
    for item in items {
        if let Some(rule) = plan.scheduled.iter().find(|r| r.id == item.id) {
            item.blocking = rule.blocking;
            item.rule_metadata = rule.rule_metadata.clone();
        }
    }
}

/// Execute with invocation-only fail-fast scheduling; existing entry points run all rules.
pub fn verify_project_with_fail_fast(
    mut project: config::Project,
    adapter: &dyn adapter::Adapter,
    mode: VerificationMode,
    at: Option<&str>,
    hook: Option<&reconciliation::HookContext>,
    fail_fast: bool,
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<Report> {
    let checks_only = mode == VerificationMode::ChecksOnly;
    progress(Progress::Phase(
        "Preparing execution plan and working files …",
    ));
    let prepared = planner::build_with_context(&project, at, checks_only, hook)?;
    let names = prepared.plan.display_names();
    planner::apply(&mut project, &prepared.plan);
    if prepared.plan.executable() {
        project.context = Some(context::prepare(&project, &prepared.plan.at, hook)?);
    }
    let checks: Vec<_> = project.checks.iter().filter(|c| c.enabled).collect();
    let active: Vec<_> = project
        .reviews
        .iter()
        .filter(|r| r.enabled && !checks_only)
        .collect();
    let execution = Execution {
        project: &project,
        plan: &prepared.plan,
        names: &names,
        check_count: checks.len(),
        total: checks.len() + active.len(),
        fail_fast,
        hook,
    };
    progress(Progress::Plan {
        total: execution.total,
    });
    if checks_only {
        announce_checks_only(execution.check_count, progress);
    }
    progress(Progress::Phase("Capturing working files …"));
    let mut items = Vec::new();
    if !prepared.plan.executable() {
        items.push(Item::simple(
            "please-plan",
            "integrity",
            Status::Error,
            prepared.plan.blocking_reasons.join("; "),
        ));
    }
    items.extend(run_checks(&execution, &checks, progress));
    if !prepared.snapshot.complete && !items.iter().any(|x| x.kind == "integrity") {
        items.push(Item::simple(
            "please-snapshot",
            "integrity",
            Status::Error,
            "Snapshot incomplete; verification cannot establish coverage".into(),
        ));
    }
    if checks_only {
        // Every selected review is reported as requested-not-run and never reaches an adapter.
        for review in prepared
            .plan
            .scheduled
            .iter()
            .filter(|r| r.kind == "review")
        {
            items.push(Item::simple(
                &review.id,
                "review",
                Status::NotRun,
                "Checks only requested; no adapter call made".into(),
            ));
        }
    }
    let adapter_usage = if active.is_empty() {
        None
    } else {
        run_reviews(
            &execution, &active, &prepared, adapter, &mut items, progress,
        )?
    };
    finish_integrity_checks(
        &project.root,
        &prepared.snapshot,
        prepared.review_input.as_ref(),
        &mut items,
        progress,
    );
    apply_rule_metadata(&prepared.plan, &mut items);
    let report = assemble_report(&project, prepared, items, adapter_usage, checks_only);
    progress(Progress::Phase("Saving report …"));
    scheduling::History::save_results(&project.root, &report.results);
    report::write(&project.root, &report, project.config.report.retain_runs)
        .map(|number| Report { number, ..report })
}

fn assemble_report(
    project: &config::Project,
    prepared: planner::PreparedPlan,
    items: Vec<Item>,
    adapter_usage: Option<report::TokenUsage>,
    checks_only: bool,
) -> Report {
    let planner::PreparedPlan { plan, snapshot, .. } = prepared;
    Report {
        schema_version: report::REPORT_SCHEMA_VERSION,
        timestamp: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
        repository: project.root.to_string_lossy().into_owned(),
        project: project.config.project.clone(),
        overall: report::overall_of(&items, checks_only),
        git_summary: format!(
            "{} fingerprinted; HEAD {}; {}",
            report::counted(snapshot.files.len(), "working file"),
            snapshot.head.as_deref().unwrap_or("unborn"),
            git_snapshot::working_summary(&project.root)
                .unwrap_or_else(|e| format!("Git status summary unavailable: {e}"))
        ),
        snapshot,
        results: items,
        max_display_files: project.config.max_display_files,
        token_usage: adapter_usage.and_then(report::TokenUsage::total),
        adapter_usage,
        checks_only,
        plan,
        number: 0,
    }
}

fn stability_error(root: &Path, snapshot: &git_snapshot::Snapshot) -> Option<Item> {
    let reason = match git_snapshot::capture(root) {
        Ok(end) if git_snapshot::compare(snapshot, &end, 5).state == "CURRENT" => return None,
        Ok(_) => "Working files changed during verification or snapshot is incomplete; rerun after changes stop".into(),
        Err(error) => format!("Cannot confirm final snapshot: {error:#}"),
    };
    Some(Item::simple(
        "please-tree-stability",
        "integrity",
        Status::Error,
        reason,
    ))
}

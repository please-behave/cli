use crate::{
    git_snapshot::Changes,
    report::{Report, Status},
};
use std::{fmt::Write as _, io::IsTerminal};

#[derive(Clone, Copy)]
pub enum Tone {
    Success,
    Failure,
    Warning,
    Accent,
    Muted,
    Heading,
}
#[must_use]
pub fn paint(text: &str, tone: Tone, color: bool) -> String {
    if !color {
        return text.to_owned();
    }
    let code = match tone {
        Tone::Success => 32,
        Tone::Failure => 31,
        Tone::Warning => 33,
        Tone::Accent => 36,
        Tone::Muted => 90,
        Tone::Heading => 1,
    };
    format!("\x1b[{code}m{text}\x1b[0m")
}
#[must_use]
pub fn error_color(no_color: bool) -> bool {
    !no_color && std::env::var_os("NO_COLOR").is_none() && std::io::stderr().is_terminal()
}
#[must_use]
pub fn render_help(text: &str, color: bool) -> String {
    if !color {
        return text.to_owned();
    }
    let banner = include_str!("banner.txt").trim_end();
    let mut output = text.replacen(banner, &paint(banner, Tone::Accent, true), 1);
    for heading in ["Commands:", "Options:", "Usage:"] {
        output = output.replace(heading, &paint(heading, Tone::Heading, true));
    }
    for phrase in [
        "init", "sync", "trust", "run", "status", "publish", "register", "help",
    ] {
        output = output.replace(
            &format!("  {phrase}"),
            &format!("  {}", paint(phrase, Tone::Accent, true)),
        );
    }
    for flag in [
        "--no-color",
        "--help",
        "--version",
        "--checks-only",
        "-h,",
        "-V,",
    ] {
        output = output.replace(flag, &paint(flag, Tone::Accent, true));
    }
    output
}
#[must_use]
pub fn use_color(no_color: bool) -> bool {
    !no_color && std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
}
// Repository and adapter strings cannot inject terminal escapes or forge table rows.
#[must_use]
pub fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
fn status(status: Status, color: bool) -> String {
    let tone = match status {
        Status::Pass => Tone::Success,
        Status::Fail => Tone::Failure,
        Status::Error => Tone::Warning,
        Status::NotRun | Status::Cancelled => Tone::Muted,
    };
    paint(status.label(), tone, color)
}
fn short_summary(reason: &str) -> String {
    let text = clean(reason)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.chars().count() <= crate::report::MAX_SUMMARY_CHARS {
        return text;
    }
    text.chars()
        .take(crate::report::MAX_SUMMARY_CHARS - 1)
        .chain(std::iter::once('…'))
        .collect()
}
/// Select redraw independently of color. Redirected logs never need cursor controls.
#[must_use]
pub fn progress_redraw(
    mode: crate::cli::ProgressMode,
    terminal: bool,
    ci: bool,
    dumb: bool,
) -> bool {
    match mode {
        crate::cli::ProgressMode::Auto | crate::cli::ProgressMode::Tty => terminal && !ci && !dumb,
        crate::cli::ProgressMode::Plain => false,
    }
}

#[must_use]
pub fn terminal_dimensions() -> (usize, usize) {
    #[cfg(unix)]
    {
        if let Ok(size) = rustix::termios::tcgetwinsize(std::io::stderr())
            && size.ws_col > 0
        {
            return (usize::from(size.ws_col), usize::from(size.ws_row).max(1));
        }
    }
    let dimension = |key, default| {
        std::env::var(key)
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(default)
    };
    (dimension("COLUMNS", 80), dimension("LINES", 24))
}

fn duration(milliseconds: u64) -> String {
    let tenths = milliseconds.saturating_add(50) / 100;
    format!("{}.{} s", tenths / 10, tenths % 10)
}

// Conservatively reserve two columns for non-ASCII characters, including wide
// Unicode names. This can shorten a row early, but never lets it wrap.
fn display_width(text: &str) -> usize {
    text.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}
fn fit(text: &str, width: usize) -> String {
    let text = clean(text);
    let columns = |c: char| if c.is_ascii() { 1 } else { 2 };
    if text.chars().map(columns).sum::<usize>() <= width {
        return text;
    }
    let mut result = String::new();
    let mut used = 0;
    for c in text.chars() {
        if used + columns(c) + 2 > width {
            break;
        }
        result.push(c);
        used += columns(c);
    }
    if width >= 2 {
        result.push('…');
    }
    result
}

fn progress_row(
    index: (Option<usize>, usize),
    state: (&str, Tone),
    label: (&str, &str),
    elapsed: Option<u64>,
    color: bool,
    width: Option<usize>,
) -> String {
    let (number, total) = index;
    let position = number
        .map(|n| format!("[{n}/{total}] "))
        .unwrap_or_default();
    let (state, tone) = state;
    let (name, description) = label;
    let prefix = format!("{position}{state:<7} · ");
    let suffix = elapsed
        .map(|ms| format!(" · {}", duration(ms)))
        .unwrap_or_default();
    let label = format!("{} — {}", clean(name), short_summary(description));
    let label = width
        .map(|w| {
            fit(
                &label,
                w.saturating_sub(display_width(&prefix) + display_width(&suffix) + 1),
            )
        })
        .unwrap_or(label);
    format!(
        "{position}{}{} · {label}{suffix}\n",
        paint(state, tone, color),
        " ".repeat(7usize.saturating_sub(state.chars().count()))
    )
}

fn progress_event(
    event: &crate::Progress<'_>,
    color: bool,
    width: Option<usize>,
    display_number: Option<usize>,
) -> String {
    use crate::Progress;
    match event {
        Progress::Plan { .. } | Progress::Phase(_) | Progress::Tick => String::new(),
        Progress::RuleQueued {
            number: _,
            total,
            name,
            description,
            resource,
        } => {
            // Capacity-only queueing is useful on the board, but noisy in logs.
            if let Some(resource) = resource {
                progress_row(
                    (display_number, *total),
                    ("WAITING", Tone::Muted),
                    (name, &format!("resource {}", clean(resource))),
                    None,
                    color,
                    width,
                )
            } else if width.is_some() {
                progress_row(
                    (display_number, *total),
                    ("PENDING", Tone::Muted),
                    (name, description),
                    None,
                    color,
                    width,
                )
            } else {
                String::new()
            }
        }
        Progress::RuleStarted {
            number: _,
            total,
            name,
            description,
            ..
        } => progress_row(
            (display_number, *total),
            ("RUNNING", Tone::Accent),
            (name, description),
            None,
            color,
            width,
        ),
        Progress::RuleFinished {
            number: _,
            total,
            item,
            name,
            description,
        } => {
            let tone = match item.status {
                Status::Pass => Tone::Success,
                Status::Fail => Tone::Failure,
                Status::Error => Tone::Warning,
                Status::NotRun | Status::Cancelled => Tone::Muted,
            };
            let mut row = progress_row(
                (display_number, *total),
                (item.status.label(), tone),
                (name, description),
                Some(item.duration_ms),
                color,
                width,
            );
            if item.status != Status::Pass {
                let reason = format!("  {}", short_summary(&item_reason(item)));
                row.push_str(
                    &width
                        .map(|w| fit(&reason, w.saturating_sub(1)))
                        .unwrap_or(reason),
                );
                row.push('\n');
                for finding in &item.findings {
                    let line = format!(
                        "  {}{}",
                        short_summary(&finding.message),
                        match (&finding.path, finding.line) {
                            (Some(path), line) =>
                                format!(" [{}:{}]", clean(path), line.unwrap_or(0)),
                            (None, Some(line)) => format!(" [commit-message:{line}]"),
                            (None, None) => String::new(),
                        }
                    );
                    row.push_str(
                        &width
                            .map(|w| fit(&line, w.saturating_sub(1)))
                            .unwrap_or(line),
                    );
                    row.push('\n');
                }
            }
            row
        }
    }
}

/// Render one event using its supplied position. Use `ProgressRenderer` for an
/// execution stream with start-order numbering and completion counts.
#[must_use]
pub fn render_progress(event: &crate::Progress<'_>, color: bool) -> String {
    let number = match event {
        crate::Progress::RuleStarted { number, .. } => Some(*number),
        crate::Progress::RuleFinished { number, item, .. } if item.status != Status::NotRun => {
            Some(*number)
        }
        _ => None,
    };
    progress_event(event, color, None, number)
}

/// Stateful terminal output replaces running rows, one running row per review call.
/// Plain mode is append-only and uses the same names and messages.
struct ProgressRow {
    text: String,
    started: Option<std::time::Instant>,
    finished: bool,
    waiting: bool,
    failed: bool,
}

pub struct ProgressRenderer {
    redraw: bool,
    color: bool,
    width: usize,
    rows: std::collections::BTreeMap<usize, ProgressRow>,
    start_numbers: std::collections::BTreeMap<usize, usize>,
    visible: usize,
    height: usize,
    total: usize,
    last_draw: Option<std::time::Instant>,
}
impl ProgressRenderer {
    #[must_use]
    pub fn new(redraw: bool, color: bool, width: usize, height: usize) -> Self {
        Self {
            redraw: redraw && width >= 40 && height >= 4,
            color,
            width,
            rows: std::collections::BTreeMap::default(),
            start_numbers: std::collections::BTreeMap::default(),
            visible: 0,
            height,
            total: 0,
            last_draw: None,
        }
    }
    pub fn render(&mut self, event: &crate::Progress<'_>) -> String {
        self.render_at(event, std::time::Instant::now())
    }
    /// Supply the clock explicitly for deterministic elapsed-time rendering.
    pub fn render_at(&mut self, event: &crate::Progress<'_>, now: std::time::Instant) -> String {
        use crate::Progress;
        let (number, running, finished, failed) = match event {
            Progress::Plan { total } => {
                self.total = *total;
                return String::new();
            }
            Progress::RuleQueued { number, total, .. } => {
                self.total = *total;
                (*number, false, false, false)
            }
            Progress::RuleStarted { number, total, .. } => {
                self.total = *total;
                (*number, true, false, false)
            }
            Progress::RuleFinished {
                number,
                total,
                item,
                ..
            } => {
                self.total = *total;
                (
                    *number,
                    false,
                    true,
                    matches!(item.status, Status::Fail | Status::Error),
                )
            }
            Progress::Tick => (0, false, false, false),
            Progress::Phase(_) => return String::new(),
        };
        if running && !self.start_numbers.contains_key(&number) {
            self.start_numbers
                .insert(number, self.start_numbers.len() + 1);
        }
        let display_number = self.start_numbers.get(&number).copied();
        if !self.redraw && number == 0 {
            return render_progress(event, self.color);
        }
        if number != 0 {
            let width = if running {
                self.width.saturating_sub(12)
            } else {
                self.width
            };
            self.rows.insert(
                number,
                ProgressRow {
                    text: match event {
                        Progress::RuleFinished {
                            total, item, name, ..
                        } if item.status != Status::Pass => progress_row(
                            (display_number, *total),
                            (
                                item.status.label(),
                                if failed { Tone::Failure } else { Tone::Muted },
                            ),
                            (name, &item_reason(item)),
                            Some(item.duration_ms),
                            self.color,
                            Some(width),
                        ),
                        _ => progress_event(event, self.color, Some(width), display_number),
                    },
                    started: running.then_some(now),
                    finished,
                    failed,
                    waiting: matches!(
                        event,
                        Progress::RuleQueued {
                            resource: Some(_),
                            ..
                        }
                    ),
                },
            );
        }
        let completed = self.rows.values().filter(|r| r.finished).count();
        let running_count = self.rows.values().filter(|r| r.started.is_some()).count();
        if !self.redraw {
            let mut text = progress_event(event, self.color, None, display_number);
            if finished {
                _ = writeln!(
                    text,
                    "Progress: {completed}/{} completed · {running_count} running",
                    self.total
                );
            }
            return text;
        }
        // Coalesce bursts of queue/start/completion events, but always publish
        // the final state. The coordinator sends ticks even without completions.
        if completed != self.total
            && self.last_draw.is_some_and(|last| {
                now.saturating_duration_since(last) < std::time::Duration::from_millis(100)
            })
        {
            return String::new();
        }
        self.last_draw = Some(now);
        let selected = self.visible_rows();
        let hidden = self.rows.len().saturating_sub(selected.len());
        let failures = self.rows.values().filter(|r| r.failed).count();
        let summary = format!(
            "Progress: {completed}/{} completed · {running_count} running · {failures} failed{}",
            self.total,
            if hidden > 0 {
                format!(" · {hidden} hidden; please status --details")
            } else {
                String::new()
            }
        );
        let mut lines = vec![fit(&summary, self.width.saturating_sub(1))];
        for (_, row) in selected {
            let mut text = row.text.lines().next().unwrap_or_default().to_owned();
            if let Some(started) = row.started {
                _ = write!(
                    text,
                    " · {}",
                    duration(crate::report::milliseconds(
                        now.saturating_duration_since(started)
                    ))
                );
            }
            lines.push(text);
        }
        self.draw_frame(&lines)
    }
    fn visible_rows(&self) -> Vec<(&usize, &ProgressRow)> {
        let capacity = self.height.saturating_sub(3);
        let mut selected: Vec<_> = self.rows.iter().collect();
        // Prefer running and queued rows, then failures and recent completions.
        selected.sort_by_key(|(number, row)| {
            (
                if row.started.is_some() {
                    0
                } else if row.waiting {
                    1
                } else if !row.finished {
                    2
                } else if row.failed {
                    3
                } else {
                    4
                },
                std::cmp::Reverse(**number),
            )
        });
        selected.truncate(capacity);
        selected.sort_by_key(|(number, _)| {
            (
                self.start_numbers
                    .get(number)
                    .copied()
                    .unwrap_or(usize::MAX),
                **number,
            )
        });
        selected
    }

    fn draw_frame(&mut self, lines: &[String]) -> String {
        let mut text = String::from("\x1b[?2026h");
        if self.visible > 0 {
            _ = write!(text, "\x1b[{}A", self.visible);
        }
        // Overwrite in place and erase only the remainder, so no row is ever
        // blank between two writes. Clear stale rows when the window shrinks.
        let count = lines.len().max(self.visible);
        for index in 0..count {
            text.push('\r');
            if let Some(line) = lines.get(index) {
                text.push_str(line);
            }
            text.push_str("\x1b[K\n");
        }
        text.push_str("\x1b[?2026l");
        self.visible = count;
        text
    }
}

/// Execution already printed its results. Only new integrity failures and the
/// final aggregate belong here; saved status has its own result listing.
#[must_use]
pub fn render_outcome(report: &Report, elapsed_ms: u64, color: bool) -> String {
    let mut text = String::new();
    for item in report
        .results
        .iter()
        .filter(|item| item.kind == "integrity")
    {
        _ = writeln!(
            text,
            "{} · {}",
            status(item.status, color),
            clean(&item.reason)
        );
    }
    let count = report.plan.scheduled.len();
    if count == 0 {
        _ = writeln!(
            text,
            "{} · No rules executed · {} · report {}",
            status(report.overall, color),
            duration(elapsed_ms),
            report.number
        );
    } else {
        let failed = report
            .results
            .iter()
            .filter(|r| r.status == Status::Fail)
            .count();
        let errors = report
            .results
            .iter()
            .filter(|r| r.status == Status::Error)
            .count();
        let skipped = report
            .results
            .iter()
            .filter(|r| r.status == Status::NotRun)
            .count();
        let cancelled = report
            .results
            .iter()
            .filter(|r| r.status == Status::Cancelled)
            .count();
        let mut summary = format!("{count} rules");
        if failed > 0 {
            _ = write!(summary, " · {failed} failed");
        }
        if errors > 0 {
            _ = write!(summary, " · {errors} errors");
        }
        if cancelled > 0 {
            _ = write!(summary, " · {cancelled} cancelled");
        }
        if skipped > 0 {
            _ = write!(summary, " · {skipped} not executed");
        }
        _ = writeln!(
            text,
            "{} · {summary} · {} · report {}",
            status(report.overall, color),
            duration(elapsed_ms),
            report.number
        );
    }
    text.push_str(&failure_summary(report, color));
    text
}

const FAILURE_DETAIL_LINES: usize = 3;
const FAILURE_DETAIL_CHARS: usize = 200;

/// One bounded detail block for the first rule that prevented success, so the
/// cause stays visible at the end of a long log. Integrity results are already printed.
fn failure_summary(report: &Report, color: bool) -> String {
    let failures: Vec<_> = report
        .results
        .iter()
        .filter(|item| {
            item.kind != "integrity"
                && matches!(item.status, Status::Fail | Status::Error)
                && crate::report::prevents_success(item)
        })
        .collect();
    let Some(first) = failures.first() else {
        return String::new();
    };
    let names = report.plan.display_names();
    let mut text = format!(
        "\n{} prevented success · first: {} · {}\n",
        match failures.len() {
            1 => "1 rule".to_owned(),
            n => format!("{n} rules"),
        },
        clean(names.get(&first.id).unwrap_or(&first.id)),
        status(first.status, color)
    );
    for line in failure_details(first) {
        _ = writeln!(text, "  {line}");
    }
    text.push_str("Complete output: please status --details\n");
    text
}

/// A review verdict carries its own explanation; every other result shows its
/// captured output, falling back to the reason when nothing was captured.
fn failure_details(item: &crate::report::Item) -> Vec<String> {
    let lines: Vec<String> = if item.kind == "review" && item.status == Status::Fail {
        std::iter::once(item.reason.clone())
            .chain(
                item.findings
                    .iter()
                    .map(|finding| match (&finding.path, finding.line) {
                        (Some(path), Some(line)) => format!("{} [{path}:{line}]", finding.message),
                        (Some(path), None) => format!("{} [{path}]", finding.message),
                        _ => finding.message.clone(),
                    }),
            )
            .flat_map(|text| detail_lines(&text))
            .take(FAILURE_DETAIL_LINES)
            .collect()
    } else {
        let captured = |capture: &Option<crate::process::Capture>| {
            capture
                .as_ref()
                .map(|capture| detail_lines(&capture.text))
                .unwrap_or_default()
        };
        let mut lines = captured(&item.stderr);
        if lines.is_empty() {
            lines = captured(&item.stdout);
        }
        if lines.is_empty() {
            lines = detail_lines(&item.reason);
        }
        let start = lines.len().saturating_sub(FAILURE_DETAIL_LINES);
        lines.split_off(start)
    };
    lines.into_iter().map(|line| bound_detail(&line)).collect()
}

/// Non-empty sanitized lines. A leading `::` is broken up so rule output cannot
/// inject GitHub workflow commands.
fn detail_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| clean(line).trim().to_owned())
        .filter(|line| !line.is_empty())
        .map(|line| match line.strip_prefix("::") {
            Some(rest) => format!(": :{rest}"),
            None => line,
        })
        .collect()
}

fn bound_detail(line: &str) -> String {
    if line.chars().count() <= FAILURE_DETAIL_CHARS {
        return line.to_owned();
    }
    line.chars()
        .take(FAILURE_DETAIL_CHARS - 1)
        .chain(std::iter::once('…'))
        .collect()
}

fn plan_header(plan: &crate::planner::Plan, color: bool) -> String {
    format!(
        "{} · {}\nExecution Point: {} ({}) · {} · Input: {}\nPlan-ID: {}\nHEAD: {}\nSnapshot: {} · {}\n",
        paint("Please Behave execution plan", Tone::Heading, color),
        paint(
            &plan.status.to_uppercase(),
            if plan.executable() {
                Tone::Accent
            } else {
                Tone::Warning
            },
            color
        ),
        clean(&plan.at),
        "execution point",
        "Execution point",
        clean(&plan.input.kind),
        plan.plan_id,
        plan.input.head.as_deref().unwrap_or("unborn"),
        plan.input.fingerprint,
        if plan.input.complete {
            "complete"
        } else {
            "UNKNOWN"
        }
    )
}

fn write_context_details(text: &mut String, plan: &crate::planner::Plan) {
    for scope in &plan.context.scopes {
        _ = writeln!(
            text,
            "Scope of {}: {} files · Content: {} bytes · Change set: {} bytes",
            clean(&scope.review),
            scope.files.len(),
            scope.content_bytes,
            scope.change_set_bytes
        );
    }
    _ = writeln!(
        text,
        "Review criteria: {} / {} bytes",
        plan.context.instruction_bytes, plan.context.instruction_byte_limit
    );
    for selection in &plan.context.selections {
        _ = writeln!(
            text,
            "Requirements: {} · {}",
            clean(&selection.path),
            if selection.headings.is_empty() {
                "entire file".into()
            } else {
                clean(&selection.headings.join(", "))
            }
        );
    }
    for section in &plan.context.sections {
        _ = writeln!(
            text,
            "Context section: {}:{}–{} · {} bytes",
            clean(&section.path),
            section.start_line,
            section.end_line,
            section.bytes
        );
    }
}

#[must_use]
pub fn render_plan(plan: &crate::planner::Plan, color: bool) -> String {
    let mut text = plan_header(plan, color);
    if let Some(base) = &plan.change_base {
        _ = writeln!(text, "Change base: {}", clean(base));
    }
    if plan.checks_only {
        text.push_str("Mode: Checks only · no adapter calls\n");
    }
    let names = plan.display_names();
    for (index, rule) in plan.scheduled.iter().enumerate() {
        _ = writeln!(
            text,
            "[{}] {} {} · {}\n    Selection: {}",
            index + 1,
            rule.kind,
            clean(&names[&rule.id]),
            clean(&rule.description),
            clean(&rule.selected_by.join(", "))
        );
        if !rule.depends_on.is_empty() {
            _ = writeln!(
                text,
                "    Depends on: {}",
                clean(&rule.depends_on.join(", "))
            );
        }
    }
    if plan.scheduled.is_empty() {
        text.push_str("No active rules selected; no rule PASS established.\n");
    }
    for omitted in &plan.omitted {
        _ = writeln!(
            text,
            "Omitted: {} {} · {}",
            omitted.rule.kind,
            clean(&omitted.rule.id),
            omitted.reason
        );
    }
    if !plan.required_ids.is_empty() {
        _ = writeln!(
            text,
            "Required rules: {}",
            clean(&plan.required_ids.join(", "))
        );
    }
    if let Some(message) = &plan.input.commit_message {
        text.push_str("Commit message (saved invocation input):\n");
        for line in message.lines() {
            _ = writeln!(text, "  {}", clean(line));
        }
    }
    if let Some(config) = &plan.adapter {
        _ = writeln!(
            text,
            "Default adapter: {} · Timeout: {} s",
            clean(&config.command),
            config.timeout_seconds
        );
    }
    _ = writeln!(
        text,
        "Adapter availability not checked · Planned model calls: {}\nContext: {} / {} bytes",
        plan.planned_model_calls, plan.context.selected_bytes, plan.context.byte_limit
    );
    for rule in &plan.scheduled {
        if let Some(origin) = &rule.adapter_origin {
            _ = writeln!(
                text,
                "Adapter profile source: {} · {} @ {}",
                clean(rule.adapter.as_deref().unwrap_or_default()),
                clean(&origin.path),
                clean(&origin.commit)
            );
        }
        if let (Some(id), Some(config)) = (&rule.adapter, &rule.adapter_profile) {
            _ = writeln!(
                text,
                "Review {} · Adapter profile: {} · Adapter: {} · Timeout: {} s",
                clean(&names[&rule.id]),
                clean(id),
                clean(&config.command),
                config.timeout_seconds
            );
        }
    }
    write_context_details(&mut text, plan);
    for reason in plan.blocking_reasons.iter().chain(&plan.input.limitations) {
        _ = writeln!(
            text,
            "Blocked: {}",
            paint(&clean(reason), Tone::Warning, color)
        );
    }
    text.push_str("Preview: no rules executed, no tokens consumed, no report overwritten.\n");
    text
}

#[must_use]
pub fn render(report: &Report, color: bool) -> String {
    let timestamp = chrono::DateTime::parse_from_rfc3339(&report.timestamp).map_or_else(
        |_| clean(&report.timestamp),
        |time| time.with_timezone(&chrono::Local).to_rfc3339(),
    );
    let mut text = format!(
        "{} · {} · {}\n",
        paint("Please Behave", Tone::Accent, color),
        clean(&report.project),
        paint(&timestamp, Tone::Muted, color)
    );
    {
        let plan = &report.plan;
        _ = writeln!(
            text,
            "Execution Point: {} · Input: {} · Execution point",
            clean(&plan.at),
            clean(&plan.input.kind)
        );
        if plan.scheduled.is_empty() {
            text.push_str("No active rules selected; no rule PASS established.\n");
        }
    }
    for omission in &report.plan.omitted {
        _ = writeln!(
            text,
            "Omitted: {} · {}",
            clean(omission.rule.display_name()),
            clean(&omission.reason)
        );
    }
    if report.checks_only {
        text.push_str(&paint(
            "Mode: Checks only · Reviews not run · no adapter calls\n",
            Tone::Accent,
            color,
        ));
        if !report.results.iter().any(|item| item.kind == "check") {
            text.push_str("No active checks configured.\n");
        }
    }
    if let Some(message) = &report.plan.input.commit_message {
        text.push_str("Commit message (saved invocation input):\n");
        for line in message.lines() {
            _ = writeln!(text, "  {}", clean(line));
        }
    }
    _ = writeln!(
        text,
        "\n{:<9} {:<24} {:<9} {:<9} SUMMARY",
        "TYPE", "NAME", "STATUS", "TIME"
    );
    let names = report.plan.display_names();
    for item in &report.results {
        _ = writeln!(
            text,
            "{:<9} {:<24} {}{} {:<9} {}",
            clean(&item.kind),
            clean(names.get(&item.id).unwrap_or(&item.id)),
            status(item.status, color),
            " ".repeat(9 - item.status.label().len()),
            format!("{} ms", item.duration_ms),
            if item.status == Status::Pass && item.kind == "check" {
                report
                    .plan
                    .scheduled
                    .iter()
                    .find(|r| r.id == item.id)
                    .map(|r| short_summary(&r.description))
                    .unwrap_or_default()
            } else {
                short_summary(&item_reason(item))
            }
        );
    }
    _ = writeln!(
        text,
        "\nOverall: {}\nReport: .please/reports/{}.json\nDetails: please status --report {} --details",
        status(report.overall, color),
        report.number,
        report.number
    );
    if let Some(usage) = report.adapter_usage {
        _ = writeln!(
            text,
            "Adapter tokens: {} total · {} input ({} cached) · {} output",
            count(usage.total()),
            count(usage.input_tokens),
            count(usage.cached_input_tokens),
            count(usage.output_tokens)
        );
    } else if report
        .results
        .iter()
        .any(|item| item.kind == "review" && item.status != Status::NotRun)
    {
        text.push_str("Adapter tokens: unavailable\n");
    }
    if !report.snapshot.complete {
        text.push_str("Snapshot: UNKNOWN (details in report)\n");
    }
    text
}
fn count(value: Option<u64>) -> String {
    value.map_or_else(|| "unavailable".into(), |n| n.to_string())
}
/// Render the saved report only; this never executes commands or invokes an adapter.
pub fn render_details(report: &Report, color: bool) -> String {
    let mut text = render(report, color);
    {
        let plan = &report.plan;
        _ = writeln!(text, "Plan-ID: {}", clean(&plan.plan_id));
        if !plan.required_ids.is_empty() {
            _ = writeln!(
                text,
                "Required rules: {}",
                clean(&plan.required_ids.join(", "))
            );
        }
        for omitted in &plan.omitted {
            _ = writeln!(
                text,
                "Omitted: {} · {}",
                clean(&omitted.rule.id),
                clean(&omitted.reason)
            );
        }
    }
    for rule in &report.plan.scheduled {
        if let Some(origin) = &rule.adapter_origin {
            _ = writeln!(
                text,
                "Adapter profile source: {} · {} @ {}",
                clean(rule.adapter.as_deref().unwrap_or_default()),
                clean(&origin.path),
                clean(&origin.commit)
            );
        }
        if let Some(external) = rule
            .origin
            .as_ref()
            .and_then(|origin| origin.external.as_ref())
        {
            _ = writeln!(
                text,
                "Source: {} · {} @ {}",
                clean(&rule.id),
                clean(&external.path),
                clean(&external.commit)
            );
        }
    }
    if let Some(usage) = report.adapter_usage {
        _ = writeln!(
            text,
            "Reasoning tokens (included in output): {} · Cache write tokens (included in input): {}",
            count(usage.reasoning_output_tokens),
            count(usage.cache_write_input_tokens)
        );
        text.push_str("Usage reported by adapters for the entire review call; not a billing or quota statement.\n");
    }
    _ = writeln!(
        text,
        "\n{}\nRepository: {}\nHEAD: {}\nSnapshot: {}\n{}",
        paint("Details", Tone::Heading, color),
        clean(&report.repository),
        clean(report.snapshot.head.as_deref().unwrap_or("unborn")),
        clean(&report.snapshot.fingerprint),
        clean(&report.git_summary)
    );
    for item in &report.results {
        _ = writeln!(
            text,
            "\n{} · {}\n{}",
            paint(&clean(&item.id), Tone::Accent, color),
            status(item.status, color),
            clean(&item_reason(item))
        );
        if let Some(adapter) = &item.adapter {
            _ = writeln!(text, "Adapter: {}", clean(adapter));
        }
        if let Some(explanation) = &item.explanation {
            // Keep the line breaks of the explanation; terminal control characters stay neutralized.
            let lines = explanation.lines().map(clean).collect::<Vec<_>>();
            _ = writeln!(text, "{}", lines.join("\n"));
        }
        for finding in &item.findings {
            let reference = match (&finding.path, finding.line) {
                (Some(path), line) => format!(
                    " [{}:{}]",
                    clean(path),
                    line.map_or_else(|| "?".into(), |line| line.to_string())
                ),
                (None, Some(line)) => format!(" [commit-message:{line}]"),
                (None, None) => String::new(),
            };
            _ = writeln!(text, "  - {}{}", clean(&finding.message), reference);
        }
        for (name, capture) in [("stdout", &item.stdout), ("stderr", &item.stderr)] {
            if let Some(capture) = capture {
                if capture.total_bytes == 0 {
                    continue;
                }
                _ = writeln!(
                    text,
                    "  {name}: {} bytes{}",
                    capture.total_bytes,
                    if capture.truncated {
                        " (truncated)"
                    } else {
                        ""
                    }
                );
                for line in capture.text.lines() {
                    _ = writeln!(text, "    {}", clean(line));
                }
            }
        }
    }
    for limitation in &report.snapshot.limitations {
        _ = writeln!(text, "Snapshot limitation: {}", clean(limitation));
    }
    text
}
#[must_use]
pub fn render_changes(changes: &Changes, color: bool) -> String {
    let count = changes.total_files.map_or_else(
        || "unavailable (partial snapshot)".into(),
        |n| n.to_string(),
    );
    let mut text = format!(
        "\n{} · changed files since verification: {count}\n",
        paint(
            &changes.state,
            if changes.state == "CURRENT" {
                Tone::Success
            } else {
                Tone::Warning
            },
            color
        )
    );
    if changes.head_changed {
        text.push_str("  Git HEAD changed since verification\n");
    }
    for path in &changes.sample_paths {
        _ = writeln!(text, "  {} (line counts unavailable)", clean(path));
    }
    text.push_str("Insertions/deletions since verification: unavailable (hash-only baseline)\n");
    text
}

fn item_reason(item: &crate::report::Item) -> String {
    if item.status == crate::report::Status::Fail && !item.blocking {
        format!("Non-blocking: {}", item.reason)
    } else {
        item.reason.clone()
    }
}

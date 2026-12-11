use crate::{
    config::{Check, Project},
    process,
    report::{Item, Status},
};
use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};
#[must_use]
pub fn execute(project: &Project, check: &Check) -> Item {
    execute_with_context(project, check, None)
}

#[must_use]
pub fn execute_with_context(
    project: &Project,
    check: &Check,
    hook: Option<&crate::reconciliation::HookContext>,
) -> Item {
    execute_cancellable(project, check, hook, None)
}

pub(crate) fn execute_cancellable(
    project: &Project,
    check: &Check,
    hook: Option<&crate::reconciliation::HookContext>,
    cancellation: Option<&process::Cancellation>,
) -> Item {
    let start = Instant::now();
    let mut item = Item::simple(&check.id, "check", Status::Error, String::new());
    let prepared = (|| -> anyhow::Result<_> {
        let parameters = check.parameters.resolve(&project.root, &check.id)?;
        let directory = crate::config::source_path(
            &check.source_root,
            check.rule_directory.strip_prefix(&check.source_root)?,
        )?;
        anyhow::ensure!(directory.is_dir(), "Rule directory must be a directory");
        let arguments = check.command.resolve(&crate::check_command::Locations {
            repo: &project.root,
            source: &check.source_root,
            rule: &check.rule_directory,
            context: project.context.as_deref(),
            parameters: &parameters,
        })?;
        let mut command = Command::new(&arguments[0]);
        command.args(&arguments[1..]);
        crate::environment::scrub(&mut command);
        if hook.is_none() {
            crate::reconciliation::configure_guard(project, &mut command)?;
        }
        Ok(command)
    })();
    let mut command = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            item.reason = format!("{error:#}");
            item.duration_ms = crate::report::milliseconds(start.elapsed());
            return item;
        }
    };
    command.current_dir(&project.root).stdin(Stdio::null());
    if let Some(hook) = hook {
        hook.configure(&mut command);
    }
    match process::run_cancellable(
        &mut command,
        Duration::from_secs(check.timeout_seconds),
        cancellation,
    ) {
        Ok(output) => {
            item.status = if output.cancelled {
                Status::Cancelled
            } else if output.timed_out || !matches!(output.status.code(), Some(0 | 1)) {
                Status::Error
            } else if output.status.success() {
                Status::Pass
            } else {
                Status::Fail
            };
            item.reason = if output.cancelled {
                "Fail-fast triggered; running check cancelled (SIGTERM, then SIGKILL if needed); partial output retained".into()
            } else if output.timed_out {
                "Command timed out".into()
            } else if output.status.code().is_none() {
                "Check terminated by signal; execution could not complete".into()
            } else if let Some(code) = output.status.code().filter(|code| !matches!(code, 0 | 1)) {
                format!("Check exited with status {code}; only 0 (PASS) and 1 (FAIL) are verdicts")
            } else if output.status.success() {
                String::new()
            } else {
                "Check reported a violation; inspect captured output with please status --details"
                    .into()
            };
            item.exit_code = output.status.code();
            item.stdout = Some(output.stdout);
            item.stderr = Some(output.stderr);
        }
        Err(error) => item.reason = format!("{error:#}"),
    }
    item.duration_ms = crate::report::milliseconds(start.elapsed());
    item
}

/// Events stay on the coordinator thread; workers only return their result.
pub(crate) enum Event<'a> {
    Queued(usize, Option<&'a str>),
    Started(usize),
    Finished(usize, &'a Item),
    Tick,
}

/// Notify even during unwinding. The coordinator joins every worker, so a
/// panic becomes a per-check ERROR rather than propagating out of the scope.
struct Done(std::sync::mpsc::Sender<usize>, usize);

impl Drop for Done {
    fn drop(&mut self) {
        let _ = self.0.send(self.1);
    }
}

struct DispatchPlan {
    dependencies: Vec<Vec<usize>>,
    order: Vec<usize>,
    fast_order: Vec<usize>,
}

fn dispatch_plan(checks: &[&Check], history: &crate::scheduling::History) -> DispatchPlan {
    let identities: std::collections::BTreeMap<_, _> = checks
        .iter()
        .enumerate()
        .map(|(i, c)| (c.id.as_str(), i))
        .collect();
    let dependencies: Vec<Vec<usize>> = checks
        .iter()
        .map(|c| {
            // A prerequisite omitted by its trigger is not scheduled and counts as satisfied.
            c.depends_on
                .iter()
                .filter_map(|d| identities.get(d.as_str()).copied())
                .collect()
        })
        .collect();
    let estimates: Vec<_> = checks
        .iter()
        .map(|c| history.estimate("check", &c.id))
        .collect();
    let priorities = crate::scheduling::priorities(&dependencies, &estimates);
    let mut order: Vec<_> = (0..checks.len()).collect();
    order.sort_by(|&a, &b| {
        priorities[b]
            .cmp(&priorities[a])
            .then_with(|| checks[a].id.cmp(&checks[b].id))
    });
    let mut fast_order = order.clone();
    fast_order.sort_by(|&a, &b| {
        estimates[a]
            .cmp(&estimates[b])
            .then_with(|| checks[a].id.cmp(&checks[b].id))
    });
    DispatchPlan {
        dependencies,
        order,
        fast_order,
    }
}

fn error_item(check: &Check, reason: String, elapsed: Duration) -> Item {
    let mut item = Item::simple(&check.id, "check", Status::Error, reason);
    item.duration_ms = crate::report::milliseconds(elapsed);
    item
}

fn first_blocked(
    pending: &std::collections::BTreeSet<usize>,
    dependencies: &[Vec<usize>],
    results: &[Option<Item>],
) -> Option<(usize, usize, Status)> {
    pending.iter().find_map(|&index| {
        dependencies[index].iter().find_map(|&dependency| {
            results[dependency]
                .as_ref()
                .filter(|item| item.status != Status::Pass)
                .map(|item| (index, dependency, item.status))
        })
    })
}

fn announce_resource_waiters<'a>(
    checks: &[&'a Check],
    pending: &std::collections::BTreeSet<usize>,
    resources: &std::collections::BTreeSet<&'a str>,
    waiting: &mut std::collections::BTreeSet<usize>,
    progress: &mut dyn FnMut(Event<'_>),
) {
    for &index in pending {
        let resource = checks[index]
            .resource
            .as_deref()
            .filter(|r| resources.contains(r));
        if resource.is_some() && waiting.insert(index) {
            progress(Event::Queued(index, resource));
        } else if resource.is_none() && waiting.remove(&index) {
            progress(Event::Queued(index, None));
        }
    }
}

fn stop_on_failure(
    stopped: &mut bool,
    fail_fast: bool,
    item: &Item,
    cancellation: Option<&process::Cancellation>,
) {
    *stopped |= fail_fast && crate::report::prevents_success(item);
    if *stopped {
        if let Some(cancellation) = cancellation {
            cancellation.request();
        }
    }
}

pub(crate) fn schedule(
    checks: &[&Check],
    max_parallel: std::num::NonZeroUsize,
    fail_fast: bool,
    cancellation: Option<&process::Cancellation>,
    history: &crate::scheduling::History,
    execute: impl Fn(&Check) -> Item + Sync,
    progress: &mut dyn FnMut(Event<'_>),
) -> Vec<Item> {
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::mpsc,
        thread,
    };
    let error = |index: usize, reason: String, elapsed: Duration| {
        error_item(checks[index], reason, elapsed)
    };
    let DispatchPlan {
        dependencies,
        order,
        fast_order,
    } = dispatch_plan(checks, history);
    let fast_lane = fail_fast && max_parallel.get() >= 2;
    thread::scope(|scope| {
        // Keep the lane attached to its worker until completion, independently
        // of which other slot becomes available first.
        let mut fast_worker = None;
        let (sender, receiver) = mpsc::channel();
        let mut pending: BTreeSet<_> = (0..checks.len()).collect();
        let mut running = BTreeMap::new();
        let mut resources = BTreeSet::new();
        let mut waiting = BTreeSet::new();
        let mut results: Vec<Option<Item>> = (0..checks.len()).map(|_| None).collect();
        for index in &pending {
            progress(Event::Queued(*index, None));
        }
        let mut stopped = false;
        while !pending.is_empty() || !running.is_empty() {
            // Propagate known prerequisite outcomes before fail-fast marks unrelated
            // pending work. A dependency skip inherits the originating outcome.
            loop {
                let blocked = first_blocked(&pending, &dependencies, &results);
                let Some((index, dependency, status)) = blocked else {
                    break;
                };
                let mut item = Item::simple(
                    &checks[index].id,
                    "check",
                    Status::NotRun,
                    format!(
                        "Dependency {} completed with {}; no command started",
                        checks[dependency].id,
                        status.label()
                    ),
                );
                item.blocked_by = Some(checks[dependency].id.clone());
                pending.remove(&index);
                progress(Event::Finished(index, &item));
                results[index] = Some(item);
            }
            if stopped {
                for index in std::mem::take(&mut pending) {
                    let item = Item::simple(
                        &checks[index].id,
                        "check",
                        Status::NotRun,
                        "Fail-fast triggered; no command started".into(),
                    );
                    progress(Event::Finished(index, &item));
                    results[index] = Some(item);
                }
            }
            // A blocked resource never claims a slot; scan past it.
            while !stopped && running.len() < max_parallel.get() {
                let use_fast_lane = fast_lane && fast_worker.is_none();
                let dispatch_order = if use_fast_lane { &fast_order } else { &order };
                let Some(index) = dispatch_order
                    .iter()
                    .copied()
                    .filter(|index| pending.contains(index))
                    .find(|&index| {
                        dependencies[index].iter().all(|&d| {
                            results[d]
                                .as_ref()
                                .is_some_and(|item| item.status == Status::Pass)
                        }) && checks[index]
                            .resource
                            .as_deref()
                            .is_none_or(|r| !resources.contains(r))
                    })
                else {
                    break;
                };
                pending.remove(&index);
                waiting.remove(&index);
                let started = Instant::now();
                let done = Done(sender.clone(), index);
                let execute = &execute;
                match thread::Builder::new().spawn_scoped(scope, move || {
                    let _done = done;
                    execute(checks[index])
                }) {
                    Ok(handle) => {
                        // Announce only once the worker exists (REQ-0043).
                        progress(Event::Started(index));
                        if let Some(resource) = &checks[index].resource {
                            resources.insert(resource.as_str());
                        }
                        running.insert(index, (handle, started));
                        if use_fast_lane {
                            fast_worker = Some(index);
                        }
                    }
                    Err(cause) => {
                        let item = error(
                            index,
                            format!("Cannot start check worker: {cause}"),
                            started.elapsed(),
                        );
                        stop_on_failure(&mut stopped, fail_fast, &item, cancellation);
                        progress(Event::Finished(index, &item));
                        results[index] = Some(item);
                    }
                }
            }
            announce_resource_waiters(checks, &pending, &resources, &mut waiting, progress);
            if running.is_empty() {
                continue;
            }
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(index) => {
                    // Failed thread creation can also drop its notification.
                    let Some((handle, started)) = running.remove(&index) else {
                        continue;
                    };
                    if fast_worker == Some(index) {
                        fast_worker = None;
                    }
                    let item = handle.join().unwrap_or_else(|_| {
                        error(
                            index,
                            "Check worker terminated unexpectedly".into(),
                            started.elapsed(),
                        )
                    });
                    if let Some(resource) = &checks[index].resource {
                        resources.remove(resource.as_str());
                    }
                    stop_on_failure(&mut stopped, fail_fast, &item, cancellation);
                    progress(Event::Finished(index, &item));
                    results[index] = Some(item);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => progress(Event::Tick),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    unreachable!("coordinator retains a sender")
                }
            }
        }
        results.into_iter().map(Option::unwrap).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeMap,
        path::PathBuf,
        sync::{Mutex, mpsc},
        thread,
    };

    fn check(id: &str, resource: Option<&str>) -> Check {
        Check {
            depends_on: vec![],
            id: id.into(),
            version: None,
            name: id.into(),
            description: id.into(),
            enabled: true,
            resource: resource.map(str::to_owned),
            command: crate::check_command::Command::new("true").unwrap(),
            source_root: PathBuf::new(),
            rule_directory: PathBuf::new(),
            timeout_seconds: 1,
            trigger: None,
            run_at: vec![],
            parameters: crate::parameters::Binding::local(BTreeMap::new()),
        }
    }

    #[test]
    fn scheduler_bounds_workers_skips_waiters_and_preserves_order() {
        let checks = [
            check("a", Some("shared")),
            check("b", Some("shared")),
            check("c", Some("Shared")),
            check("d", None),
        ];
        let checks: Vec<_> = checks.iter().collect();
        let (started, starts) = mpsc::channel();
        let channels: Vec<_> = (0..4).map(|_| mpsc::channel()).collect();
        let releases: Vec<_> = channels.iter().map(|(s, _)| s.clone()).collect();
        let waits: Vec<_> = channels.into_iter().map(|(_, r)| Mutex::new(r)).collect();
        thread::scope(|scope| {
            let handle = scope.spawn(|| {
                schedule(
                    &checks,
                    2.try_into().unwrap(),
                    false,
                    None,
                    &crate::scheduling::History::default(),
                    |check| {
                        let index = usize::from(check.id.as_bytes()[0] - b'a');
                        started.send(index).unwrap();
                        waits[index]
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap();
                        Item::simple(&check.id, "check", Status::Pass, String::new())
                    },
                    &mut |_| {},
                )
            });
            let mut first = [
                starts.recv_timeout(Duration::from_secs(5)).unwrap(),
                starts.recv_timeout(Duration::from_secs(5)).unwrap(),
            ];
            first.sort_unstable();
            assert_eq!(first, [0, 2]); // b cannot consume c's execution slot.
            assert!(starts.try_recv().is_err());
            releases[2].send(()).unwrap();
            assert_eq!(starts.recv_timeout(Duration::from_secs(5)).unwrap(), 3);
            releases[0].send(()).unwrap();
            assert_eq!(starts.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
            releases[1].send(()).unwrap();
            releases[3].send(()).unwrap();
            let results = handle.join().unwrap();
            assert_eq!(
                results.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
                ["a", "b", "c", "d"]
            );
        });
    }

    #[test]
    fn dependency_waiters_leave_capacity_for_independent_checks() {
        let mut checks = [
            check("a", None),
            check("b", None),
            check("c", None),
            check("z", None),
        ];
        checks[0].depends_on = vec!["z".into()];
        checks[1].depends_on = vec!["a".into()];
        let checks: Vec<_> = checks.iter().collect();
        let (started, starts) = mpsc::channel();
        let channels: Vec<_> = (0..4).map(|_| mpsc::channel()).collect();
        let releases: Vec<_> = channels.iter().map(|(s, _)| s.clone()).collect();
        let waits: Vec<_> = channels.into_iter().map(|(_, r)| Mutex::new(r)).collect();
        thread::scope(|scope| {
            let handle = scope.spawn(|| {
                schedule(
                    &checks,
                    2.try_into().unwrap(),
                    false,
                    None,
                    &crate::scheduling::History::default(),
                    |check| {
                        let index = checks.iter().position(|c| c.id == check.id).unwrap();
                        started.send(index).unwrap();
                        waits[index]
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap();
                        Item::simple(&check.id, "check", Status::Pass, String::new())
                    },
                    &mut |_| {},
                )
            });
            let mut first = [
                starts.recv_timeout(Duration::from_secs(5)).unwrap(),
                starts.recv_timeout(Duration::from_secs(5)).unwrap(),
            ];
            first.sort_unstable();
            assert_eq!(first, [2, 3]);
            releases[3].send(()).unwrap();
            assert_eq!(starts.recv_timeout(Duration::from_secs(5)).unwrap(), 0);
            releases[0].send(()).unwrap();
            assert_eq!(starts.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
            releases[1].send(()).unwrap();
            releases[2].send(()).unwrap();
            assert!(
                handle
                    .join()
                    .unwrap()
                    .iter()
                    .all(|i| i.status == Status::Pass)
            );
        });
    }

    #[test]
    fn history_prioritizes_paths_and_skips_resource_waiters() {
        let mut rules = [
            check("a", Some("shared")),
            check("b", Some("shared")),
            check("c", None),
            check("d", None),
            check("e", None),
        ];
        rules[3].depends_on = vec!["b".into()];
        let checks: Vec<_> = rules.iter().collect();
        let history =
            serde_json::from_str(r#"{"estimates":{"check":{"a":10,"b":1,"c":20,"d":100,"e":5}}}"#)
                .unwrap();
        let (started, starts) = mpsc::channel();
        let channels: Vec<_> = (0..5).map(|_| mpsc::channel()).collect();
        let releases: Vec<_> = channels.iter().map(|(s, _)| s.clone()).collect();
        let waits: Vec<_> = channels.into_iter().map(|(_, r)| Mutex::new(r)).collect();
        thread::scope(|scope| {
            let handle = scope.spawn(|| {
                schedule(
                    &checks,
                    2.try_into().unwrap(),
                    false,
                    None,
                    &history,
                    |check| {
                        let index = usize::from(check.id.as_bytes()[0] - b'a');
                        waits[index]
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap();
                        Item::simple(&check.id, "check", Status::Pass, String::new())
                    },
                    &mut |event| {
                        if let Event::Started(index) = event {
                            started.send(index).unwrap();
                        }
                    },
                )
            });
            // b's dependent path outweighs c, although b itself is short.
            assert_eq!(starts.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
            assert_eq!(starts.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
            releases[2].send(()).unwrap();
            // a has higher priority than e but cannot hold a slot for its lock.
            assert_eq!(starts.recv_timeout(Duration::from_secs(5)).unwrap(), 4);
            releases[1].send(()).unwrap();
            assert_eq!(starts.recv_timeout(Duration::from_secs(5)).unwrap(), 3);
            releases[4].send(()).unwrap();
            assert_eq!(starts.recv_timeout(Duration::from_secs(5)).unwrap(), 0);
            releases[0].send(()).unwrap();
            releases[3].send(()).unwrap();
            let results = handle.join().unwrap();
            assert_eq!(
                results.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
                ["a", "b", "c", "d", "e"]
            );
            assert!(results.iter().all(|r| r.status == Status::Pass));
        });
    }

    #[test]
    fn equal_priorities_use_id_order_and_cold_history_uses_paths() {
        let mut rules = [check("a", None), check("b", None), check("z", None)];
        rules[1].depends_on = vec!["z".into()];
        let checks: Vec<_> = rules.iter().collect();
        let mut starts = Vec::new();
        schedule(
            &checks,
            1.try_into().unwrap(),
            false,
            None,
            &crate::scheduling::History::default(),
            |check| Item::simple(&check.id, "check", Status::Pass, String::new()),
            &mut |event| {
                if let Event::Started(index) = event {
                    starts.push(index);
                }
            },
        );
        assert_eq!(starts, [2, 0, 1]);
    }

    #[test]
    fn worker_panics_release_resources_and_do_not_stop_checks() {
        let checks = [check("a", Some("shared")), check("b", Some("shared"))];
        let checks: Vec<_> = checks.iter().collect();
        let results = schedule(
            &checks,
            4.try_into().unwrap(),
            false,
            None,
            &crate::scheduling::History::default(),
            |check| {
                assert_ne!(check.id, "a", "simulated worker failure");
                Item::simple(&check.id, "check", Status::Pass, String::new())
            },
            &mut |_| {},
        );
        assert_eq!(results[0].status, Status::Error);
        assert!(results[0].reason.contains("worker terminated"));
        assert_eq!(results[1].status, Status::Pass);
    }
    #[test]
    fn fail_fast_drains_running_workers_without_starting_pending_checks() {
        for second_status in [Status::Pass, Status::Fail] {
            let checks = [
                check("a", Some("shared")),
                check("b", None),
                check("c", Some("shared")),
                check("d", None),
            ];
            let checks: Vec<_> = checks.iter().collect();
            let (started, starts) = mpsc::channel();
            let (done, finishes) = mpsc::channel();
            let channels: Vec<_> = (0..2).map(|_| mpsc::channel()).collect();
            let releases: Vec<_> = channels.iter().map(|(s, _)| s.clone()).collect();
            let waits: Vec<_> = channels.into_iter().map(|(_, r)| Mutex::new(r)).collect();
            thread::scope(|scope| {
                let handle = scope.spawn(|| {
                    schedule(
                        &checks,
                        2.try_into().unwrap(),
                        true,
                        None,
                        &crate::scheduling::History::default(),
                        |check| {
                            let index = usize::from(check.id.as_bytes()[0] - b'a');
                            started.send(index).unwrap();
                            waits[index]
                                .lock()
                                .unwrap()
                                .recv_timeout(Duration::from_secs(5))
                                .unwrap();
                            Item::simple(
                                &check.id,
                                "check",
                                if index == 0 {
                                    Status::Fail
                                } else {
                                    second_status
                                },
                                "completed".into(),
                            )
                        },
                        &mut |event| {
                            if let Event::Finished(index, _) = event {
                                done.send(index).unwrap();
                            }
                        },
                    )
                });
                let mut first = [
                    starts.recv_timeout(Duration::from_secs(5)).unwrap(),
                    starts.recv_timeout(Duration::from_secs(5)).unwrap(),
                ];
                first.sort_unstable();
                assert_eq!(first, [0, 1]);
                releases[0].send(()).unwrap();
                assert_eq!(finishes.recv_timeout(Duration::from_secs(5)).unwrap(), 0);
                // Observe the stopped pending work before allowing b to finish.
                assert_eq!(finishes.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
                assert_eq!(finishes.recv_timeout(Duration::from_secs(5)).unwrap(), 3);
                assert!(starts.try_recv().is_err());
                releases[1].send(()).unwrap();
                let results = handle.join().unwrap();
                assert_eq!(
                    results.iter().map(|r| r.status).collect::<Vec<_>>(),
                    [Status::Fail, second_status, Status::NotRun, Status::NotRun]
                );
                assert!(results[2].reason.contains("Fail-fast"));
                assert!(starts.try_recv().is_err());
            });
        }
    }
}

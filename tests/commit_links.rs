//! Commit links across Git rewrites and their delivery with the push, with real Git hooks,
//! a bare remote and a mocked gateway.
#![cfg(unix)]
mod support;

use serde_json::{Value, json};
use std::{
    fmt::Write as _,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Output,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
    thread,
};
use tempfile::TempDir;

const KEY: &str = "offline-test-bearer";
const REPOSITORY: &str = "fixture.example/owner/repo";
const ATTESTATIONS: &str = "/v1/attestations";
const PUSHES: &str = "/v1/pushes";

/// Records every request in arrival order and answers with the configured status.
struct Gateway {
    url: String,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    status: Arc<AtomicU16>,
}

impl Gateway {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let status = Arc::new(AtomicU16::new(201));
        let (recorded, answer) = (Arc::clone(&requests), Arc::clone(&status));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let request = receive(stream.unwrap(), answer.load(Ordering::SeqCst));
                recorded.lock().unwrap().push(request);
            }
        });
        Self {
            url,
            requests,
            status,
        }
    }

    fn take(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }

    /// Run IDs of the attestations since the last call; anything else fails the test.
    fn run_ids(&self) -> Vec<String> {
        self.take()
            .into_iter()
            .map(|(path, body)| {
                assert_eq!(path, ATTESTATIONS, "{body}");
                body["run_id"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    /// Push records since the last call, ignoring attestations.
    fn pushes(&self) -> Vec<Value> {
        self.take()
            .into_iter()
            .filter(|(path, _)| path == PUSHES)
            .map(|(_, body)| body)
            .collect()
    }
}

fn receive(mut stream: TcpStream, status: u16) -> (String, Value) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let path = line.split(' ').nth(1).unwrap().to_owned();
    let mut length = 0;
    loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse().unwrap(),
            "authorization" => assert_eq!(value.trim(), format!("Bearer {KEY}")),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    write!(
        stream,
        "HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    (path, serde_json::from_slice(&body).unwrap())
}

/// A clone with synchronized hooks whose `please` invocations are logged.
struct Clone {
    _directory: TempDir,
    root: PathBuf,
    remote: PathBuf,
    scripts: PathBuf,
    url: String,
}

impl Clone {
    /// `pre_push` assigns a check to pre-push and delivers its run, else no rule runs there.
    fn new(gateway: &Gateway, pre_push: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let (root, remote, scripts) =
            (base.join("work"), base.join("remote.git"), base.join("bin"));
        for path in [&root, &scripts] {
            fs::create_dir(path).unwrap();
        }
        let clone = Self {
            _directory: directory,
            root,
            remote,
            scripts,
            url: gateway.url.clone(),
        };
        let please = env!("CARGO_BIN_EXE_please");
        clone.script(
            "please",
            &format!(
                "printf '%s\\n' \"$1\" >> {:?}\nexec {please:?} \"$@\"\n",
                clone.scripts.join("please.log")
            ),
        );
        clone.script("editor", "printf 'edited\\n' > \"$1\"\n");
        clone.ok(&[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            clone.remote.to_str().unwrap(),
        ]);
        clone.ok(&["init", "-q", "-b", "main"]);
        support::init_fixture(&clone.root);
        let config = fs::read_to_string(clone.root.join(".please/config.toml")).unwrap();
        let points = if pre_push {
            "'pre-commit', 'commit-msg', 'pre-push'"
        } else {
            "'pre-commit', 'commit-msg'"
        };
        support::write(
            &clone.root,
            ".please/config.toml",
            &format!("{config}\n[publish]\nrepository = {REPOSITORY:?}\nrun_at = [{points}]\n"),
        );
        support::check(&clone.root, "always-ok", &["pre-push"], "exit 0\n");
        if !pre_push {
            let rule = clone.root.join(".please/rules/checks/always-ok/rule.toml");
            let text = fs::read_to_string(&rule).unwrap();
            fs::write(&rule, text.replace("enabled = true", "enabled = false")).unwrap();
        }
        support::check(&clone.root, "staged", &["pre-commit"], "exit 0\n");
        support::check(
            &clone.root,
            "message",
            &["commit-msg"],
            "test ! -e block-commit\n",
        );
        support::write(&clone.root, ".gitignore", "block-commit\n");
        support::commit_all(&clone.root);
        clone.ok(&["remote", "add", "origin", clone.remote.to_str().unwrap()]);
        clone.ok(&["push", "-q", "-u", "origin", "main"]);
        let sync = support::command(please)
            .current_dir(&clone.root)
            .args(["sync", "--yes"])
            .output()
            .unwrap();
        assert!(sync.status.success(), "{sync:?}");
        gateway.take();
        clone
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.scripts.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn git_in(&self, root: &Path, args: &[&str]) -> Output {
        let mut path = vec![self.scripts.clone()];
        path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let editor = self.scripts.join("editor");
        support::command("git")
            .current_dir(root)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
            .env("GIT_CONFIG_VALUE_0", "false")
            .env("GIT_CONFIG_KEY_1", "advice.detachedHead")
            .env("GIT_CONFIG_VALUE_1", "false")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .env("GIT_EDITOR", &editor)
            .env("GIT_SEQUENCE_EDITOR", self.scripts.join("todo"))
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("PLEASE_GATEWAY_URL", &self.url)
            .env("PLEASE_GATEWAY_KEY", KEY)
            .env("NO_PROXY", "*")
            .env("no_proxy", "*")
            .output()
            .unwrap()
    }

    fn git(&self, args: &[&str]) -> Output {
        self.git_in(&self.root, args)
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.git(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn head(&self) -> String {
        self.ok(&["rev-parse", "HEAD"])
    }

    /// Commit a new file with the managed hooks and return the new commit.
    fn commit(&self, name: &str) -> String {
        fs::write(self.root.join(name), name).unwrap();
        self.ok(&["add", name]);
        self.ok(&["commit", "-qm", name]);
        self.head()
    }

    fn unverified(&self, name: &str) -> String {
        self.ok(&["commit", "-q", "--allow-empty", "--no-verify", "-m", name]);
        self.head()
    }

    /// An attempt that the commit-msg check blocks.
    fn blocked(&self) {
        fs::write(self.root.join("block-commit"), "").unwrap();
        let output = self.git(&["commit", "-q", "--allow-empty", "-m", "blocked"]);
        assert!(!output.status.success(), "{output:?}");
        fs::remove_file(self.root.join("block-commit")).unwrap();
    }

    /// A second clone without hooks that pushes one commit of the named files upstream.
    fn upstream_change(&self, names: &[&str]) -> String {
        let other = self.root.parent().unwrap().join("other");
        if !other.exists() {
            self.ok(&[
                "clone",
                "-q",
                self.remote.to_str().unwrap(),
                other.to_str().unwrap(),
            ]);
        }
        for name in names {
            fs::write(other.join(name), name).unwrap();
        }
        let mut add = vec!["add"];
        add.extend(names);
        for args in [
            &add[..],
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-qm",
                "upstream",
            ],
            &["-c", "core.hooksPath=/dev/null", "pull", "-q", "--rebase"],
            &["-c", "core.hooksPath=/dev/null", "push", "-q"],
        ] {
            let output = self.git_in(&other, args);
            assert!(output.status.success(), "{args:?}: {output:?}");
        }
        String::from_utf8(self.git_in(&other, &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_owned()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.scripts.join("please.log")).unwrap_or_default()
    }

    fn assigned(&self) -> String {
        fs::read_to_string(self.root.join(".git/please-commit-runs")).unwrap_or_default()
    }
}

fn record(commits: &[Value], updates: &Value, truncated: bool) -> Value {
    json!({
        "repository": REPOSITORY,
        "ref_updates": updates,
        "commits": commits,
        "truncated": truncated,
    })
}

fn pushed(commit: &str, runs: &[String]) -> Value {
    json!({"commit": commit, "run_ids": runs})
}

fn main_update(old: &str, new: &str) -> Value {
    json!([{"ref": "refs/heads/main", "old": old, "new": new}])
}

#[test]
// @verifies REQ-0372, REQ-0381: runs of a commit, its amend and its reword end on the final commit.
fn amend_and_reword_keep_the_runs_on_the_final_commit() {
    let gateway = Gateway::start();
    let clone = Clone::new(&gateway, false);
    let base = clone.head();
    clone.commit("a");
    let mut runs = gateway.run_ids();
    clone.ok(&["commit", "-q", "--amend", "-m", "amended"]);
    runs.extend(gateway.run_ids());
    clone.script(
        "todo",
        "sed 's/^pick/reword/' \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
    );
    clone.ok(&["rebase", "-q", "-i", "origin/main"]);
    runs.extend(gateway.run_ids());
    assert_eq!(runs.len(), 6);
    let head = clone.head();
    assert_eq!(clone.ok(&["log", "-1", "--format=%s"]), "edited");

    clone.ok(&["push", "-q"]);
    assert_eq!(
        gateway.pushes(),
        [record(
            &[pushed(&head, &runs)],
            &main_update(&base, &head),
            false
        )]
    );
    assert!(!clone.root.join(".git/please-pending-runs").exists());
}

#[test]
// @verifies REQ-0372: squash and fixup merge the newest 100 runs, drop leaves them behind and a split moves them to its last part.
fn interactive_rebase_follows_squash_fixup_drop_and_split() {
    let gateway = Gateway::start();
    let clone = Clone::new(&gateway, false);
    let base = clone.head();
    let commits: Vec<String> = ["a", "b", "c", "d"]
        .iter()
        .map(|name| clone.unverified(name))
        .collect();
    for name in ["e1", "e2"] {
        fs::write(clone.root.join(name), name).unwrap();
    }
    clone.ok(&["add", "e1", "e2"]);
    clone.ok(&["commit", "-q", "--no-verify", "-m", "e"]);
    let e = clone.head();
    let ids = |start: usize, count: usize| -> Vec<String> {
        (start..start + count)
            .map(|index| format!("00000000-0000-4000-8000-{index:012x}"))
            .collect()
    };
    let sizes = [60, 50, 1, 1, 2];
    let mut start = 0;
    let mut runs = Vec::new();
    let mut text = String::new();
    for (commit, size) in commits.iter().chain([&e]).zip(sizes) {
        runs.push(ids(start, size));
        start += size;
        writeln!(text, "{commit} {}", runs.last().unwrap().join(" ")).unwrap();
    }
    fs::write(clone.root.join(".git/please-commit-runs"), text).unwrap();

    let todo = clone.scripts.join("todo.txt");
    fs::write(
        &todo,
        format!(
            "pick {} a\nsquash {} b\nfixup {} c\ndrop {} d\nedit {e} e\n",
            commits[0], commits[1], commits[2], commits[3]
        ),
    )
    .unwrap();
    clone.script("todo", &format!("cp {todo:?} \"$1\"\n"));
    clone.ok(&["rebase", "-q", "-i", "origin/main"]);
    clone.ok(&["reset", "-q", "HEAD^"]);
    for name in ["e1", "e2"] {
        clone.ok(&["add", name]);
        clone.ok(&["commit", "-q", "--no-verify", "-m", name]);
    }
    clone.ok(&["rebase", "--continue"]);
    assert_eq!(gateway.take(), []);
    let squashed = clone.ok(&["rev-parse", "HEAD~2"]);
    let (first, last) = (clone.ok(&["rev-parse", "HEAD~1"]), clone.head());
    let merged: Vec<String> = runs[0][11..]
        .iter()
        .chain(&runs[1])
        .chain(&runs[2])
        .cloned()
        .collect();
    assert_eq!(merged.len(), 100);

    clone.ok(&["push", "-q"]);
    assert_eq!(
        gateway.pushes(),
        [record(
            &[
                pushed(&squashed, &merged),
                pushed(&first, &[]),
                pushed(&last, &runs[4])
            ],
            &main_update(&base, &last),
            false
        )]
    );
    assert!(
        clone
            .assigned()
            .contains(&format!("{} {}", commits[3], runs[3][0]))
    );
}

#[test]
// @verifies REQ-0372: runs of a blocked attempt follow git pull --rebase to the next commit, not to a rebased one.
fn blocked_runs_follow_a_pull_rebase_to_the_next_commit() {
    let gateway = Gateway::start();
    let clone = Clone::new(&gateway, false);
    clone.commit("a");
    let first = gateway.run_ids();
    clone.blocked();
    let blocked = gateway.run_ids();
    assert_eq!(blocked.len(), 2);
    let upstream = clone.upstream_change(&["u"]);

    clone.ok(&["pull", "-q", "--rebase"]);
    assert_eq!(gateway.take(), []);
    let rebased = clone.head();
    clone.commit("b");
    let mut second = blocked;
    second.extend(gateway.run_ids());
    let head = clone.head();

    clone.ok(&["push", "-q"]);
    assert_eq!(
        gateway.pushes(),
        [record(
            &[pushed(&rebased, &first), pushed(&head, &second)],
            &main_update(&upstream, &head),
            false
        )]
    );
}

#[test]
// @verifies REQ-0372: runs of a blocked attempt follow a fast-forward of git pull and of git pull --rebase without local commits to the next commit.
fn blocked_runs_follow_a_fast_forward_pull_to_the_next_commit() {
    let gateway = Gateway::start();
    let clone = Clone::new(&gateway, false);
    for (index, pull) in [["pull", "-q", "--no-rebase"], ["pull", "-q", "--rebase"]]
        .iter()
        .enumerate()
    {
        clone.blocked();
        let mut runs = gateway.run_ids();
        assert_eq!(runs.len(), 2);
        let upstream = clone.upstream_change(&[&format!("u{index}")]);

        clone.ok(pull);
        assert_eq!(clone.head(), upstream);
        let head = clone.commit(&format!("c{index}"));
        runs.extend(gateway.run_ids());

        assert!(
            clone
                .assigned()
                .contains(&format!("{head} {}\n", runs.join(" "))),
            "{pull:?}: {}",
            clone.assigned()
        );
        clone.ok(&["push", "-q"]);
        gateway.take();
    }
    assert!(!clone.root.join(".git/please-pending-runs").exists());
}

#[test]
// @verifies REQ-0372: a checkout of another branch between a blocked attempt and the commit leaves the blocked runs pending.
fn blocked_runs_stay_pending_across_a_branch_checkout() {
    let gateway = Gateway::start();
    let clone = Clone::new(&gateway, false);
    let upstream = clone.upstream_change(&["u"]);
    clone.ok(&["fetch", "-q"]);
    clone.ok(&["branch", "ahead", &upstream]);
    clone.blocked();
    let blocked = gateway.run_ids();

    clone.ok(&["switch", "-q", "ahead"]);
    let head = clone.commit("c");
    let own = gateway.run_ids();

    assert!(
        clone
            .assigned()
            .contains(&format!("{head} {}\n", own.join(" "))),
        "{}",
        clone.assigned()
    );
    let pending = fs::read_to_string(clone.root.join(".git/please-pending-runs")).unwrap();
    for run in &blocked {
        assert!(pending.contains(run), "{pending}");
    }
}

#[test]
// @verifies REQ-0372, REQ-0381: a push rejected with "fetch first" sends its commits, the push after the rebase sends the rebased commits with the runs.
fn rejected_push_is_followed_by_a_record_of_the_rebased_commits() {
    let gateway = Gateway::start();
    let clone = Clone::new(&gateway, false);
    let local = clone.commit("c");
    let runs = gateway.run_ids();
    let upstream = clone.upstream_change(&["u"]);

    let rejected = clone.git(&["push"]);
    assert!(!rejected.status.success(), "{rejected:?}");
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("fetch first"));
    assert_eq!(
        gateway.pushes(),
        [record(
            &[pushed(&local, &runs)],
            &main_update(&upstream, &local),
            false
        )]
    );

    clone.ok(&["pull", "-q", "--rebase"]);
    let rebased = clone.head();
    assert_ne!(rebased, local);
    clone.ok(&["push", "-q"]);
    assert_eq!(
        gateway.pushes(),
        [record(
            &[pushed(&rebased, &runs)],
            &main_update(&upstream, &rebased),
            false
        )]
    );
}

#[test]
// @verifies REQ-0372: a rebase pair whose new commit is already upstream is ignored.
fn ignores_a_patch_that_is_already_upstream() {
    let gateway = Gateway::start();
    let clone = Clone::new(&gateway, false);
    let local = clone.commit("p");
    let runs = gateway.run_ids();
    // Not the same patch, so the rebase applies it, finds it empty and maps it to upstream.
    let upstream = clone.upstream_change(&["p", "q"]);

    clone.ok(&["pull", "-q", "--rebase"]);
    assert_eq!(clone.head(), upstream);
    let assigned = clone.assigned();
    assert!(
        assigned.contains(&format!("{local} {}", runs.join(" "))),
        "{assigned}"
    );
    assert!(!assigned.contains(&upstream), "{assigned}");
}

#[test]
// @verifies REQ-0304, REQ-0372: a merge commit takes its own commit-msg run, the next commit only its own runs.
fn merge_commit_takes_its_own_commit_msg_runs() {
    let gateway = Gateway::start();
    let clone = Clone::new(&gateway, false);
    let base = clone.head();
    clone.ok(&["switch", "-q", "-c", "feature"]);
    let feature = clone.commit("f");
    let feature_runs = gateway.run_ids();
    clone.ok(&["switch", "-q", "main"]);
    let main = clone.commit("m");
    let main_runs = gateway.run_ids();
    clone.ok(&["merge", "-q", "--no-ff", "-m", "merge", "feature"]);
    let merge = clone.head();
    let merge_runs = gateway.run_ids();
    assert_eq!(merge_runs.len(), 1);
    let next = clone.commit("n");
    let next_runs = gateway.run_ids();

    clone.ok(&["push", "-q", "origin", "main"]);
    let pushes = gateway.pushes();
    assert_eq!(pushes.len(), 1);
    let commits = pushes[0]["commits"].as_array().unwrap();
    let runs = |commit: &str| {
        commits
            .iter()
            .find(|entry| entry["commit"] == commit)
            .map(|entry| entry["run_ids"].clone())
            .unwrap()
    };
    assert_eq!(commits.len(), 4);
    assert_eq!(runs(&feature), json!(feature_runs));
    assert_eq!(runs(&main), json!(main_runs));
    assert_eq!(runs(&merge), json!(merge_runs));
    assert_eq!(runs(&next), json!(next_runs));
    assert_eq!(commits[3]["commit"], next);
    assert_eq!(pushes[0]["ref_updates"], main_update(&base, &next));
}

#[test]
// @verifies REQ-0304, REQ-0381: a verified push of two references, one new, reports both with the pre-push run ID.
fn push_of_two_references_reports_both_with_the_pre_push_run() {
    let gateway = Gateway::start();
    let clone = Clone::new(&gateway, true);
    let base = clone.head();
    let main = clone.commit("a");
    let main_runs = gateway.run_ids();
    clone.ok(&["switch", "-q", "-c", "feature"]);
    let feature = clone.commit("f");
    let feature_runs = gateway.run_ids();

    clone.ok(&["push", "-q", "origin", "main", "feature"]);
    let requests = gateway.take();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(requests[0].0, ATTESTATIONS);
    assert_eq!(requests[0].1["execution_points"], json!(["pre-push"]));
    let mut sent = requests[1].1.clone();
    assert_eq!(requests[1].0, PUSHES);
    assert_eq!(sent["run_id"], requests[0].1["run_id"]);
    sent.as_object_mut().unwrap().remove("run_id");
    let mut updates = sent["ref_updates"].as_array().unwrap().clone();
    updates.sort_by_key(|update| update["ref"].as_str().unwrap().to_owned());
    sent["ref_updates"] = json!(updates);
    assert_eq!(
        sent,
        record(
            &[pushed(&main, &main_runs), pushed(&feature, &feature_runs)],
            &json!([
                {"ref": "refs/heads/feature", "old": null, "new": feature},
                {"ref": "refs/heads/main", "old": base, "new": main},
            ]),
            false
        )
    );
}

#[test]
// @verifies REQ-0304, REQ-0372, REQ-0381: reporting hooks stay offline and skip Please Behave when nothing is pending; a large push is truncated and a failed delivery only warns.
fn reporting_hooks_stay_offline_and_delivery_never_blocks_the_push() {
    let gateway = Gateway::start();
    let clone = Clone::new(&gateway, false);
    let base = clone.head();
    clone.blocked();
    let blocked = gateway.run_ids();
    let linked = clone.unverified("linked");
    clone.ok(&[
        "commit",
        "-q",
        "--amend",
        "--allow-empty",
        "--no-verify",
        "-m",
        "amended",
    ]);
    let amended = clone.head();
    clone.ok(&["switch", "-q", "-c", "side"]);
    clone.unverified("side");
    clone.ok(&["switch", "-q", "main"]);
    clone.blocked();
    let merge_runs = gateway.run_ids();
    clone.ok(&[
        "merge",
        "-q",
        "--no-ff",
        "--no-verify",
        "-m",
        "merge",
        "side",
    ]);
    let merge = clone.head();
    let log = clone.log();
    for hook in ["post-commit", "post-rewrite", "post-merge"] {
        assert!(log.lines().any(|line| line == hook), "{hook}: {log}");
    }
    assert_eq!(gateway.take(), []);
    assert!(!clone.assigned().contains(&linked));
    assert!(
        clone
            .assigned()
            .contains(&format!("{amended} {}", blocked.join(" ")))
    );
    assert!(
        clone
            .assigned()
            .contains(&format!("{merge} {}", merge_runs.join(" ")))
    );

    fs::remove_file(clone.scripts.join("please.log")).unwrap();
    let commits: Vec<String> = (0..102)
        .map(|index| clone.unverified(&index.to_string()))
        .collect();
    assert!(clone.log().is_empty(), "{}", clone.log());

    gateway.status.store(503, Ordering::SeqCst);
    let output = clone.git(&["push", "-q"]);
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Warning: could not deliver push record"),
        "{stderr}"
    );
    assert!(stderr.contains("HTTP 503"), "{stderr}");
    let pushes = gateway.pushes();
    assert_eq!(pushes.len(), 1);
    let sent: Vec<&str> = pushes[0]["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["commit"].as_str().unwrap())
        .collect();
    assert_eq!(sent, commits[2..]);
    assert_eq!(pushes[0]["truncated"], true);
    assert_eq!(pushes[0]["ref_updates"], main_update(&base, &commits[101]));

    clone.ok(&["push", "-q", "origin", "main:refs/heads/copy"]);
    assert!(clone.log().lines().any(|line| line == "pre-push"));
    assert_eq!(gateway.take(), []);

    gateway.status.store(202, Ordering::SeqCst);
    clone.unverified("kept by the gateway");
    let output = clone.git(&["push", "-q"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(gateway.pushes().len(), 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("push record"), "{stderr}");
    assert!(!stderr.contains("accepted"), "{stderr}");
}

"""Exercise the real CLI in an isolated, uncommitted Git repository. No AI calls."""

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

PATH_LIMIT = 5


def target_directory() -> Path:
    result = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps", "--offline"], capture_output=True, text=True, check=False
    )
    return Path(json.loads(result.stdout)["target_directory"]) if result.returncode == 0 else Path("target")


def main() -> None:
    target = os.environ.get("BUILD_TARGET")
    default_binary = target_directory() / (f"{target}/release/please" if target else "release/please")
    binary = (Path(sys.argv[1]) if len(sys.argv) > 1 else default_binary).resolve()
    release_tag = os.environ.get("RELEASE_TAG")
    with tempfile.TemporaryDirectory(prefix="please-smoke-") as temporary:
        root = Path(temporary) / "repository"
        root.mkdir()
        subprocess.run(["git", "init", "--quiet", str(root)], check=True)
        environment = dict(os.environ, NO_COLOR="1")

        def run(words: str, code: int = 0) -> str:
            result = subprocess.run([str(binary), *words.split()], cwd=root, env=environment, capture_output=True, text=True, check=False)
            if result.returncode != code:
                raise AssertionError(f"{words}: expected {code}, got {result.returncode}\n{result.stdout}\n{result.stderr}")
            if "\x1b" in result.stdout:
                raise AssertionError("NO_COLOR output contains ANSI escapes")
            print(f"[{code}] please {words}")
            return result.stdout

        run("--help")
        actual_version = run("--version").strip()
        if release_tag and actual_version != f"please {release_tag.removeprefix('v')}":
            raise AssertionError("Smoke-tested binary does not match the planned release version")
        run("help")
        assert run("init") == "Initialized .please/ (9 files created).\n"
        config_path = root / ".please/config.toml"
        initial = config_path.read_bytes()
        assert b"format = 2\n" in initial
        run("init", 2)
        assert config_path.read_bytes() == initial
        run("sync --yes")
        run("sync")
        run("status", 3)
        run("publish", 2)
        run("run")
        report_path = root / ".please/reports/1.json"
        report = json.loads(report_path.read_text())
        assert report["overall"] == "PASS"
        assert [r["id"] for r in report["results"]] == ["always-ok"]
        assert "CURRENT" in run("status")
        (root / "tracked.txt").write_text("initial\n")
        subprocess.run(["git", "add", "tracked.txt"], cwd=root, check=True)
        run("run")
        (root / "tracked.txt").write_text("modified\n")
        for index in range(7):
            (root / f"untracked-{index}.txt").write_text("new\n")
        subprocess.run(["git", "add", "untracked-0.txt"], cwd=root, check=True)
        stale = run("status", 1)
        assert "STALE" in stale
        assert "changed files since verification: 8" in stale
        assert stale.count("(line counts unavailable)") == PATH_LIMIT
        check_path = root / ".please/rules/checks/deliberately-failing/rule.toml"
        check_path.write_text(check_path.read_text().replace("enabled = false", "enabled = true"))
        review_path = root / ".please/rules/reviews/product-consistency/rule.toml"
        review_path.write_text(review_path.read_text().replace("enabled = false", "enabled = true"))
        config_path.write_text("default_adapter = 'smoke'\n" + config_path.read_text())
        adapter_path = root / ".please/adapters/smoke/adapter.toml"
        adapter_path.parent.mkdir(parents=True)
        adapter_path.write_text("kind = 'please-behave/adapter'\nformat = 2\ncommand = 'missing-fake-adapter'\ntimeout_seconds = 5\n")
        # Reviews need changes: at pre-commit the staged files are the changes of the uncommitted repository.
        for rule_path in (check_path, review_path):
            rule_path.write_text(rule_path.read_text().replace('run_at = ["pre-push"]', 'run_at = ["pre-commit"]'))
        # The failed check must skip the enabled review. Any adapter call would fail this assertion.
        run("sync --yes")
        run("run --at pre-commit", 1)
        newest = max((root / ".please/reports").glob("*.json"), key=lambda path: int(path.stem))
        report = json.loads(newest.read_text())
        assert report["overall"] == "FAIL"
        assert report["results"][-1]["status"] == "NOT_RUN"
        check_path.write_text(check_path.read_text().replace("enabled = true", "enabled = false"))
        review_path.write_text(review_path.read_text().replace("enabled = true", "enabled = false"))
        run("sync --yes")
        run("run")
        assert "CURRENT" in run("status")
        assert not (root / ".git/index.lock").exists()
        commits = subprocess.run(["git", "rev-parse", "--verify", "HEAD"], cwd=root, capture_output=True, check=False)
        assert commits.returncode != 0
        print("Smoke test passed: all commands, reports, skipped reviews, CURRENT/STALE, totals and path limit. No commits or AI calls.")


if __name__ == "__main__":
    try:
        main()
    except AssertionError as error:  # A verdict about the binary under test.
        print(f"FAIL: {error}", file=sys.stderr)
        sys.exit(1)
    except Exception as error:  # A crash is a technical failure, never a FAIL verdict.
        print(f"ERROR: {type(error).__name__}: {error}", file=sys.stderr)
        sys.exit(2)

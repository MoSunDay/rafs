#!/usr/bin/env python3
"""Bounded closeout lock contention must fail before any publication mutation."""
import fcntl
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_runlib as runlib

RUN01 = "20260101T000000Z-01"
RUN02 = "20260101T000001Z-02"
README = ("# Evidence\n<!-- closeout-run-registry:start -->\nold\n"
          "<!-- closeout-run-registry:end -->\n")


def git(root, *arguments):
    subprocess.run(("git", *arguments), cwd=root, check=True,
                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def make_repo(tmp_path):
    root = tmp_path / "repo"
    history = root / "plans/evidence/closeout" / RUN01
    history.mkdir(parents=True)
    (root / "plans/evidence/README.md").write_text(README, encoding="utf-8")
    (history / "manifest.json").write_text(json.dumps({"run_id": RUN01}) + "\n")
    git(root, "init", "-q")
    git(root, "config", "user.name", "Closeout Test")
    git(root, "config", "user.email", "test@example.invalid")
    git(root, "add", "--", "plans")
    git(root, "commit", "-qm", "base")
    shutil.copytree(PROJECT / "tools", root / "tools",
                    ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
    base = subprocess.run(("git", "rev-parse", "HEAD"), cwd=root, check=True,
                          stdout=subprocess.PIPE).stdout.decode().strip()
    return root, base


def cli(root, mode, *arguments):
    command = [sys.executable, str(PROJECT / "tools/closeout_newrun.py"), mode]
    command.extend(str(item) for item in arguments)
    if mode == "new-run":
        command.extend(("--root", str(root)))
    elif mode == "reconcile-new-run":
        command.extend(("--root", str(root)))
    environment = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                   "LC_ALL": "C.UTF-8", "PYTHONDONTWRITEBYTECODE": "1",
                   "CLOSEOUT_LOCK_TIMEOUT": "999999",
                   "RAFS_CLOSEOUT_LOCK_TIMEOUT": "0"}
    return subprocess.Popen(command, cwd=root, env=environment, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, text=True)


def test_new_run_and_reconcile_lock_wait_is_bounded_and_fail_closed(tmp_path):
    root, base = make_repo(tmp_path)
    closeout = root / "plans/evidence/closeout"
    lock_path = root / ".git" / runlib.CLOSEOUT_LOCK_NAME
    descriptor = os.open(lock_path, os.O_RDWR | os.O_CREAT, 0o600)
    fcntl.flock(descriptor, fcntl.LOCK_EX)
    orphan = closeout / ".closeout-new-run-must-survive-timeout"
    orphan.mkdir()
    (orphan / "partial").write_bytes(b"not published")
    before = (root / "plans/evidence/README.md").read_bytes()
    started = time.monotonic()
    processes = [cli(root, "new-run", RUN02, "--base", base),
                 cli(root, "reconcile-new-run")]
    try:
        results = [process.communicate(timeout=10) + (process.returncode,)
                   for process in processes]
    finally:
        fcntl.flock(descriptor, fcntl.LOCK_UN)
        os.close(descriptor)
        for process in processes:
            if process.poll() is None:
                process.kill()
                process.communicate()
    elapsed = time.monotonic() - started
    assert elapsed < 9
    assert [item[2] for item in results] == [2, 2]
    for stdout, stderr, _status in results:
        assert stdout == ""
        assert "fatal=closeout_lock_timeout_after_5_seconds" in stderr
        assert "new-run/reconcile-new-run" in stderr
        assert "no publication or reconciliation was performed" in stderr
    assert not (closeout / RUN02).exists()
    assert orphan.joinpath("partial").read_bytes() == b"not published"
    assert (root / "plans/evidence/README.md").read_bytes() == before
    assert not any("lock" in path.name for path in closeout.iterdir())
    assert lock_path.is_file()

    reconciled = cli(root, "reconcile-new-run")
    stdout, stderr = reconciled.communicate(timeout=10)
    assert reconciled.returncode == 0, stdout + stderr
    assert "new_run_publication_reconciliation=cleaned" in stdout
    assert not orphan.exists()


def test_require_replay_cli_does_not_silently_initialize_fresh_origin(tmp_path):
    root, base = make_repo(tmp_path)
    process = cli(root, "new-run", RUN02, "--base", base, "--require-replay")
    stdout, stderr = process.communicate(timeout=10)
    assert process.returncode == 2
    assert "authenticated_replay_required=materialized_marker_missing" in stderr
    assert not (root / "plans/evidence/closeout" / RUN02).exists()

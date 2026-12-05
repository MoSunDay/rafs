#!/usr/bin/env python3
"""Source trees must survive the fresh-run staged whitespace gate as new adds.

A fresh-run run directory embeds byte copies of the tools/ and tests/ inputs
as newly added files, so ``git diff --cached --check`` validates every line
of those sources.  One trailing blank line at EOF aborted attempt
20261204T151538Z-08 (fresh_staged_whitespace_exit=2); keep the sources clean
so the gate never re-fires on faithful copies.
"""
from pathlib import Path
import os
import shutil
import subprocess

import pytest

ROOT = Path(__file__).resolve().parents[1]
TREES = ("tools", "tests")


def git_environment():
    environment = {name: value for name, value in os.environ.items()
                   if not name.startswith("GIT_")}
    environment.update({"GIT_CONFIG_NOSYSTEM": "1",
                        "GIT_CONFIG_GLOBAL": "/dev/null",
                        "GIT_CONFIG_SYSTEM": "/dev/null"})
    return environment


def staged_whitespace_check(repository):
    quiet = {"stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
    subprocess.run(["git", "-C", str(repository), "add", "-A"],
                   env=git_environment(), check=True, **quiet)
    return subprocess.run(["git", "-C", str(repository), "diff", "--cached", "--check"],
                          env=git_environment(), stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, text=True, check=False)


@pytest.fixture
def copied_repository(tmp_path):
    subprocess.run(["git", "init", "-q", str(tmp_path)],
                   env=git_environment(), check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for name in TREES:
        shutil.copytree(ROOT / name, tmp_path / name,
                        ignore=shutil.ignore_patterns("__pycache__"))
    root_attributes = ROOT / ".gitattributes"
    if root_attributes.exists():
        shutil.copy(root_attributes, tmp_path / ".gitattributes")
    return tmp_path


def test_source_trees_pass_git_whitespace_check_as_new_adds(copied_repository):
    completed = staged_whitespace_check(copied_repository)
    assert completed.returncode == 0, completed.stdout


def test_gate_detects_trailing_blank_line_at_eof(copied_repository):
    probe = copied_repository / "tests" / "whitespace-probe.txt"
    probe.write_bytes(b"content line\n\n")
    completed = staged_whitespace_check(copied_repository)
    assert completed.returncode != 0
    assert "new blank line at EOF" in completed.stdout

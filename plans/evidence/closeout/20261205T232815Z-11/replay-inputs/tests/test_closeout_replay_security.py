#!/usr/bin/env python3
"""H1/H5/H6/M3 regression tests; every repository and artifact is temporary."""
from hashlib import sha256
import fcntl
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
from unittest import mock

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_newrun as newrun
import closeout_replay as replay
import closeout_runlib as runlib

RUN01 = "20260101T000000Z-01"
RUN02 = "20260101T000001Z-02"
RUN03 = "20260101T000002Z-03"
README = ("# Evidence\n\n<!-- closeout-run-registry:start -->\nold\n"
          "<!-- closeout-run-registry:end -->\n")


def invoke(arguments, cwd, check=True, timeout=45):
    environment = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                   "LC_ALL": "C.UTF-8", "PYTHONDONTWRITEBYTECODE": "1"}
    result = subprocess.run([str(item) for item in arguments], cwd=cwd, env=environment,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            text=True, timeout=timeout, check=False)
    if check:
        assert result.returncode == 0, result.stdout + result.stderr
    return result


def git(root, *arguments):
    return invoke(("git", *arguments), root).stdout.strip()


def make_repo(parent, name="repo"):
    root = parent / name
    history = root / "plans/evidence/closeout" / RUN01
    history.mkdir(parents=True)
    (root / "plans/evidence/README.md").write_text(README, encoding="utf-8")
    (root / "plans/001.md").write_text("# Base plan\n", encoding="utf-8")
    (history / "manifest.json").write_text(json.dumps({
        "run_id": RUN01, "result": "pass", "repair_base": None}) + "\n", encoding="utf-8")
    (history / "report.md").write_text("historical only\n", encoding="utf-8")
    git(root, "init", "-q")
    git(root, "config", "user.name", "Closeout Test")
    git(root, "config", "user.email", "test@example.invalid")
    git(root, "add", "--", "plans")
    git(root, "commit", "-qm", "base")
    shutil.copytree(PROJECT / "tools", root / "tools",
                    ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
    return root, git(root, "rev-parse", "HEAD")


def pack_and_materialize(root, base, temporary, name="bundle"):
    bundle = temporary / name
    captured = replay.capture_bundle(root, base, bundle, ["tools", "plans"])
    workspace = temporary / (name + "-workspace")
    receipt = replay.materialize_bundle(bundle, workspace, captured["bundle_sha256"])
    return bundle, captured, workspace, receipt


def document(root, run_id=RUN02):
    return json.loads((root / "plans/evidence/closeout" / run_id /
                       "manifest.json").read_text(encoding="utf-8"))


def test_joint_workspace_marker_tamper_cannot_reauthenticate(tmp_path):
    root, base = make_repo(tmp_path)
    bundle, captured, workspace, _receipt = pack_and_materialize(root, base, tmp_path)
    digest = captured["bundle_sha256"]
    with pytest.raises(ValueError, match="original_bundle_required"):
        newrun.initialize(RUN02, workspace, base, digest)
    with pytest.raises(RuntimeError, match="digest_mismatch"):
        newrun.initialize(RUN02, workspace, base, "0" * 64, bundle)

    tool = workspace / "tools/closeout_newrun.py"
    original_tool = tool.read_bytes()
    marker_path = workspace / ".closeout-replay.json"
    original_marker = marker_path.read_bytes()
    marker = json.loads(original_marker)
    tool.write_bytes(original_tool + b"# colluding workspace edit\n")
    changed = sha256(tool.read_bytes()).hexdigest()
    marker["base_commit"] = "0" * 40
    marker["base_tree"] = "0" * 40
    for entry in marker["inputs"]:
        if entry["path"] == "tools/closeout_newrun.py":
            entry["sha256"] = changed
    marker_path.write_bytes(runlib.canonical_json(marker))
    with pytest.raises(RuntimeError, match="marker_authentication_failed"):
        newrun.initialize(RUN02, workspace, base, digest, bundle)
    assert not (workspace / "plans/evidence/closeout" / RUN02).exists()

    tool.write_bytes(original_tool)
    marker = json.loads(original_marker)
    tool.chmod(0o755)
    for group in ("inputs", "overlays"):
        for entry in marker[group]:
            if entry["path"] == "tools/closeout_newrun.py":
                entry["mode"] = 0o755
    marker_path.write_bytes(runlib.canonical_json(marker))
    with pytest.raises(RuntimeError, match="marker_authentication_failed"):
        newrun.initialize(RUN02, workspace, base, digest, bundle)
    assert not (workspace / "plans/evidence/closeout" / RUN02).exists()


def test_git_base_tree_and_base_files_are_recomputed(tmp_path):
    root, base = make_repo(tmp_path)
    original = tmp_path / "original-bundle"
    captured = replay.capture_bundle(root, base, original, ["tools", "plans"])
    assert (original / "base.git-bundle").is_file()
    heads = git(root, "bundle", "list-heads", str(original / "base.git-bundle"))
    assert heads.split()[0] == base

    wrong_tree = tmp_path / "wrong-tree-bundle"
    shutil.copytree(original, wrong_tree)
    manifest = json.loads(json.dumps(captured["manifest"]))
    manifest["base_tree"] = "0" * 40
    encoded = runlib.canonical_json(manifest)
    (wrong_tree / "replay.json").write_bytes(encoded)
    with pytest.raises(RuntimeError, match="base_tree_mismatch"):
        replay.materialize_bundle(wrong_tree, tmp_path / "wrong-tree-workspace",
                                  sha256(encoded).hexdigest())

    wrong_files = tmp_path / "wrong-files-bundle"
    shutil.copytree(original, wrong_files)
    manifest = json.loads(json.dumps(captured["manifest"]))
    entry = next(item for item in manifest["base_files"] if item["path"] == "plans/001.md")
    changed = b"# A base file not in the declared Git tree\n"
    (wrong_files / "base/plans/001.md").write_bytes(changed)
    entry["sha256"] = sha256(changed).hexdigest()
    entry["size"] = len(changed)
    encoded = runlib.canonical_json(manifest)
    (wrong_files / "replay.json").write_bytes(encoded)
    with pytest.raises(RuntimeError, match="base_files_tree_relationship_mismatch"):
        replay.materialize_bundle(wrong_files, tmp_path / "wrong-files-workspace",
                                  sha256(encoded).hexdigest())


def test_materialized_workspace_runs_stage_and_initial_final_fails_closed(tmp_path):
    root, base = make_repo(tmp_path)
    bundle, captured, workspace, receipt = pack_and_materialize(root, base, tmp_path)
    assert receipt["base_commit_verified"] and receipt["base_tree_verified"]
    assert newrun.initialize(RUN02, workspace, base,
                             captured["bundle_sha256"], bundle) == 0
    run = workspace / "plans/evidence/closeout" / RUN02
    assert git(workspace, "rev-parse", "--show-toplevel") == str(workspace)
    assert git(workspace, "rev-parse", "HEAD") == base
    assert document(workspace)["replay_base"]["base_files_verified"] is True

    environment = invoke(("bash", run / "tools/run_stage.sh", "environment"), workspace)
    environment_log = (run / "raw/01-environment.txt").read_text(encoding="utf-8")
    assert "stage=environment" in environment_log
    assert "exit_status=0" in environment_log
    initial_final = invoke(("bash", run / "tools/run_stage.sh", "stage"),
                           workspace, check=False)
    assert initial_final.returncode != 0
    assert "gate_result=FAIL" in initial_final.stdout
    assert document(workspace)["result"] == "not_run"
    assert document(workspace)["run_valid"] is False
    assert git(workspace, "diff", "--cached", "--quiet") == ""


def test_cross_process_sequence_lock_and_registry_updates(tmp_path):
    root, base = make_repo(tmp_path)
    closeout = root / "plans/evidence/closeout"
    descriptor = os.open(closeout, os.O_RDONLY | os.O_DIRECTORY)
    fcntl.flock(descriptor, fcntl.LOCK_EX)
    command = [sys.executable, PROJECT / "tools/closeout_newrun.py", "new-run",
               RUN02, "--root", root, "--base", base]
    environment = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                   "LC_ALL": "C.UTF-8", "PYTHONDONTWRITEBYTECODE": "1"}
    first = subprocess.Popen(command, cwd=root, env=environment,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    second = subprocess.Popen(command, cwd=root, env=environment,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    time.sleep(0.2)
    assert first.poll() is None and second.poll() is None
    fcntl.flock(descriptor, fcntl.LOCK_UN)
    os.close(descriptor)
    results = [process.communicate(timeout=45) + (process.returncode,) for process in (first, second)]
    assert sorted(item[2] for item in results) == [0, 2]
    assert (closeout / RUN02).is_dir()
    readme = (root / "plans/evidence/README.md").read_text(encoding="utf-8")
    assert readme.count(RUN02) == 2  # one link label and its one target

    assert newrun.initialize(RUN03, root, base) == 0
    readme = (root / "plans/evidence/README.md").read_text(encoding="utf-8")
    assert RUN01 in readme and RUN02 in readme and RUN03 in readme
    assert document(root, RUN03)["previous_run_id"] == RUN02


def test_publish_and_registry_failures_have_durable_recovery(tmp_path):
    root, base = make_repo(tmp_path)
    closeout = root / "plans/evidence/closeout"
    with mock.patch("closeout_newrun.publish_directory", side_effect=RuntimeError("injected_publish")):
        with pytest.raises(RuntimeError, match="recovery_required"):
            newrun.initialize(RUN02, root, base)
    assert newrun.transaction_path(root).is_file()
    assert not (closeout / RUN02).exists()
    assert newrun.command_reconcile_publication(root) == 0
    assert not newrun.transaction_path(root).exists()

    before = (root / "plans/evidence/README.md").read_bytes()
    with mock.patch("closeout_newrun.update_readme_registry",
                    side_effect=RuntimeError("injected_registry")):
        with pytest.raises(RuntimeError, match="recovery_required"):
            newrun.initialize(RUN02, root, base)
    assert (closeout / RUN02).is_dir()
    assert newrun.transaction_path(root).is_file()
    assert (root / "plans/evidence/README.md").read_bytes() == before
    assert newrun.command_reconcile_publication(root) == 0
    assert not newrun.transaction_path(root).exists()
    assert RUN02 in (root / "plans/evidence/README.md").read_text(encoding="utf-8")
    assert document(root)["result"] == "not_run"

    orphan = closeout / ".closeout-new-run-crash-before-journal"
    orphan.mkdir()
    (orphan / "partial").write_bytes(b"unpublished")
    newrun.transaction_path(root).with_name(newrun.TRANSACTION_TEMP_NAME).write_bytes(b"partial")
    assert newrun.command_reconcile_publication(root) == 0
    assert not orphan.exists()
    assert not newrun.transaction_path(root).with_name(newrun.TRANSACTION_TEMP_NAME).exists()


def test_registry_failure_after_rename_is_idempotently_reconciled(tmp_path):
    root, base = make_repo(tmp_path)
    real_update = newrun.update_readme_registry
    def write_then_fail(*arguments):
        real_update(*arguments)
        raise RuntimeError("injected_post_rename_fsync")
    with mock.patch("closeout_newrun.update_readme_registry", side_effect=write_then_fail):
        with pytest.raises(RuntimeError, match="recovery_required"):
            newrun.initialize(RUN02, root, base)
    assert RUN02 in (root / "plans/evidence/README.md").read_text(encoding="utf-8")
    assert newrun.command_reconcile_publication(root) == 0
    assert not newrun.transaction_path(root).exists()

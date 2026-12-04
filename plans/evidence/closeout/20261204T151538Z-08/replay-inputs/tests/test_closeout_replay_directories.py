#!/usr/bin/env python3
"""Exact replay directory-set and replay-origin fail-closed regressions."""
from hashlib import sha256
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_newrun as newrun
import closeout_replay as replay
import closeout_runlib as runlib

RUN01 = "20260101T000000Z-01"
RUN02 = "20260101T000001Z-02"
README = ("# Evidence\n<!-- closeout-run-registry:start -->\nold\n"
          "<!-- closeout-run-registry:end -->\n")


def git(root, *arguments):
    return subprocess.run(("git", *arguments), cwd=root, check=True,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE).stdout.decode().strip()


def make_repo(tmp_path):
    root = tmp_path / "repo"
    history = root / "plans/evidence/closeout" / RUN01
    history.mkdir(parents=True)
    (root / "plans/evidence/README.md").write_text(README, encoding="utf-8")
    (root / "plans/001.md").write_text("# Base\n", encoding="utf-8")
    (history / "manifest.json").write_text(json.dumps({"run_id": RUN01}) + "\n")
    (history / "report.md").write_text("historical\n", encoding="utf-8")
    git(root, "init", "-q")
    git(root, "config", "user.name", "Closeout Test")
    git(root, "config", "user.email", "test@example.invalid")
    git(root, "add", "--", "plans")
    git(root, "commit", "-qm", "base")
    shutil.copytree(PROJECT / "tools", root / "tools",
                    ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
    return root, git(root, "rev-parse", "HEAD")


def pack(root, base, tmp_path):
    (root / "plans/empty/child").mkdir(parents=True)
    bundle = tmp_path / "bundle"
    captured = replay.capture_bundle(root, base, bundle, ["tools", "plans"])
    workspace = tmp_path / "workspace"
    receipt = replay.materialize_bundle(bundle, workspace, captured["bundle_sha256"])
    return bundle, captured, workspace, receipt


def test_empty_directories_are_materialized_and_exactly_authenticated(tmp_path):
    root, base = make_repo(tmp_path)
    bundle, captured, workspace, receipt = pack(root, base, tmp_path)
    manifest = captured["manifest"]
    assert "plans/empty" in manifest["overlay_directories"]
    assert "plans/empty/child" in manifest["workspace_directories"]
    assert manifest["workspace_directories"] == receipt["workspace_directories"]
    assert (workspace / "plans/empty/child").is_dir()

    (workspace / "plans/injected-empty").mkdir()
    with pytest.raises(RuntimeError, match="exact_directory_set_mismatch"):
        replay.verify_materialized_files(workspace, manifest)
    (workspace / "plans/injected-empty").rmdir()
    replay.verify_materialized_files(workspace, manifest)
    (workspace / "plans/empty/child").rmdir()
    with pytest.raises(RuntimeError, match="exact_directory_set_mismatch"):
        replay.authenticate_materialized(workspace, bundle, captured["bundle_sha256"])


def test_joint_workspace_directory_and_marker_tamper_fails(tmp_path):
    root, base = make_repo(tmp_path)
    bundle, captured, workspace, _receipt = pack(root, base, tmp_path)
    marker_path = workspace / replay.MARKER
    original = marker_path.read_bytes()
    marker = json.loads(original)
    (workspace / "plans/colluding-empty").mkdir()
    marker["workspace_directories"].append("plans/colluding-empty")
    marker["workspace_directories"].sort()
    marker_path.write_bytes(runlib.canonical_json(marker))
    with pytest.raises(RuntimeError, match="marker_authentication_failed"):
        replay.authenticate_materialized(workspace, bundle, captured["bundle_sha256"], base)
    assert not (workspace / "plans/evidence/closeout" / RUN02).exists()

    (workspace / "plans/colluding-empty").rmdir()
    marker_path.write_bytes(original)
    replay.authenticate_materialized(workspace, bundle, captured["bundle_sha256"], base)


def test_bundle_rejects_injected_and_deleted_empty_directories(tmp_path):
    root, base = make_repo(tmp_path)
    bundle, captured, workspace, _receipt = pack(root, base, tmp_path)
    digest = captured["bundle_sha256"]
    injected = bundle / "overlay/plans/bundle-injected-empty"
    injected.mkdir()
    with pytest.raises(RuntimeError, match="bundle_exact_directory_set_mismatch"):
        replay.load_bundle(bundle, digest)
    injected.rmdir()
    replay.load_bundle(bundle, digest)
    (bundle / "overlay/plans/empty/child").rmdir()
    with pytest.raises(RuntimeError, match="bundle_exact_directory_set_mismatch"):
        replay.load_bundle(bundle, digest)
    assert workspace.is_dir()


def test_manifest_rejects_noncanonical_and_escaping_directories(tmp_path):
    root, base = make_repo(tmp_path)
    bundle, captured, _workspace, _receipt = pack(root, base, tmp_path)
    for path in ("../escape", "/absolute", "plans/./empty", "plans//empty",
                 "plans/../escape", "plans\\escape", ".git/escape"):
        with pytest.raises(ValueError):
            replay.replay_path(path)
    manifest = json.loads(json.dumps(captured["manifest"]))
    manifest["overlay_directories"].append("../escape")
    manifest["workspace_directories"].append("../escape")
    encoded = runlib.canonical_json(manifest)
    (bundle / "replay.json").write_bytes(encoded)
    with pytest.raises(ValueError, match="unsafe_relative_path"):
        replay.load_bundle(bundle, sha256(encoded).hexdigest())


def test_require_replay_prevents_marker_deletion_downgrade(tmp_path):
    root, base = make_repo(tmp_path)
    with pytest.raises(RuntimeError, match="authenticated_replay_required"):
        newrun.initialize(RUN02, root, base, require_replay=True)
    assert not (root / "plans/evidence/closeout" / RUN02).exists()

    bundle, captured, workspace, _receipt = pack(root, base, tmp_path)
    (workspace / replay.MARKER).unlink()
    with pytest.raises(RuntimeError, match="authenticated_replay_required"):
        newrun.initialize(RUN02, workspace, base, captured["bundle_sha256"], bundle,
                          require_replay=True)
    assert newrun.initialize(RUN02, workspace, base) == 0
    document = json.loads((workspace / "plans/evidence/closeout" / RUN02 /
                           "manifest.json").read_text(encoding="utf-8"))
    assert document["replay_base"]["base_source"] == \
        "verified_git_head_with_hashed_worktree_inputs"
    assert document["replay_base"]["replay_required"] is False
    assert document["replay_base"]["bundle_sha256"] is None

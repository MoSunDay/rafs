#!/usr/bin/env python3
"""WP-07 replay publication-boundary controls; all artifacts are temporary."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
from unittest import mock

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_newrun as newrun
import closeout_replay as replay
import closeout_replay_workspace as replay_workspace


def git(root, *arguments):
    return subprocess.run(("git", *arguments), cwd=root, check=True,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True).stdout.strip()


def make_bundle(tmp_path):
    root = tmp_path / "source"
    (root / "case").mkdir(parents=True)
    (root / "case/keep").write_bytes(b"authenticated\n")
    git(root, "init", "-q")
    git(root, "config", "user.name", "Replay Test")
    git(root, "config", "user.email", "replay@example.invalid")
    git(root, "add", "--", "case")
    git(root, "commit", "-qm", "base")
    base = git(root, "rev-parse", "HEAD")
    bundle = tmp_path / "bundle"
    captured = replay.capture_bundle(root, base, bundle, ["case"])
    return bundle, captured["bundle_sha256"]


def replay_arguments(bundle, workspace, digest):
    return ["replay", "--bundle", str(bundle), "--workspace", str(workspace),
            "--bundle-sha256", digest]


def test_wrapped_publisher_mutation_never_reports_materialization_pass(tmp_path, capsys):
    bundle, digest = make_bundle(tmp_path)
    workspace = tmp_path / "workspace"
    real_publish = replay_workspace.publish_directory
    published = False

    def mutate_then_publish(temporary, destination):
        nonlocal published
        target = Path(temporary) / "case/keep"
        assert target.read_bytes() == b"authenticated\n"
        target.write_bytes(b"publisher mutation\n")
        real_publish(temporary, destination)
        published = True

    with mock.patch("closeout_replay_workspace.publish_directory",
                    side_effect=mutate_then_publish):
        with pytest.raises(RuntimeError, match="materialized_replay_input_mismatch=case/keep"):
            newrun.main(replay_arguments(bundle, workspace, digest))

    assert published, "control must cross the real rename before rejection"
    assert (workspace / "case/keep").read_bytes() == b"publisher mutation\n"
    assert "replay_materialization_result=PASS" not in capsys.readouterr().out
    with pytest.raises(RuntimeError, match="materialized_replay_input_mismatch=case/keep"):
        replay.authenticate_materialized(workspace, bundle, digest)


def test_wrapped_publisher_cannot_substitute_published_generation(tmp_path, capsys):
    bundle, digest = make_bundle(tmp_path)
    workspace = tmp_path / "generation-workspace"
    retained = tmp_path / "retained-original"
    real_publish = replay_workspace.publish_directory

    def publish_then_substitute(temporary, destination):
        real_publish(temporary, destination)
        os.rename(workspace, retained)
        shutil.copytree(retained, workspace)

    with mock.patch("closeout_replay_workspace.publish_directory",
                    side_effect=publish_then_substitute):
        with pytest.raises(RuntimeError, match="published_workspace_generation_mismatch"):
            newrun.main(replay_arguments(bundle, workspace, digest))

    assert retained.is_dir() and workspace.is_dir()
    assert (workspace / "case/keep").read_bytes() == b"authenticated\n"
    assert "replay_materialization_result=PASS" not in capsys.readouterr().out


def test_authenticated_replay_marker_is_outside_content_closure(tmp_path, monkeypatch):
    import closeout_fresh_staging as staging
    root = tmp_path / "workspace"
    (root / "plans").mkdir(parents=True)
    git(root, "init", "-q")
    git(root, "config", "user.name", "Replay Test")
    git(root, "config", "user.email", "replay@example.invalid")
    (root / "plans/live.md").write_bytes(b"# live\n")
    git(root, "add", "--", "plans")
    git(root, "commit", "-qm", "base")
    base = git(root, "rev-parse", "HEAD")
    (root / ".closeout-replay.json").write_bytes(b"{}\n")
    (root / "plans/evidence").mkdir()
    (root / "plans/evidence/x.md").write_bytes(b"# new run artifact\n")
    declared = "plans/evidence/x.md"
    monkeypatch.setattr(staging, "ROOT", root)
    monkeypatch.setattr(staging, "BASE", base)
    monkeypatch.setattr(staging, "RUN_ID", "20990101T000000Z-01")
    monkeypatch.setattr(staging, "RUN_REL", Path("plans/evidence/closeout/20990101T000000Z-01"))
    monkeypatch.setattr(staging, "git_lines", lambda *a: [base])
    monkeypatch.setattr(staging, "head_tree_paths", lambda: {"plans/live.md"})
    monkeypatch.setattr(staging, "outer_staging_paths", lambda: frozenset({declared}))
    monkeypatch.setattr(staging, "replay_marker_exempt", lambda: ".closeout-replay.json")
    assert staging.fresh_staging("before") == []

    monkeypatch.setattr(staging, "replay_marker_exempt", lambda: None)
    errors = staging.fresh_staging("before")
    assert ".closeout-replay.json" in " ".join(errors)


def test_replay_marker_exempt_requires_authenticated_bundle(monkeypatch):
    import closeout_fresh_staging as staging
    monkeypatch.setattr(staging, "FRESH_MANIFEST", {
        "replay_base": {"base_commit": "a" * 40, "bundle_sha256": None}})
    assert staging.replay_marker_exempt() is None
    monkeypatch.setattr(staging, "FRESH_MANIFEST", {
        "replay_base": {"base_commit": "a" * 40, "bundle_sha256": "b" * 64}})
    assert staging.replay_marker_exempt() == ".closeout-replay.json"
    monkeypatch.setattr(staging, "FRESH_MANIFEST", {})
    assert staging.replay_marker_exempt() is None

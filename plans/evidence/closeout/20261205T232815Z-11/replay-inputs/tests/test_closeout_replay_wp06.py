#!/usr/bin/env python3
"""WP-06 replay shape, scan, race, overlap, and schema regressions."""
from hashlib import sha256
import errno
import json
import os
from pathlib import Path
import subprocess
import sys
from unittest import mock

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_replay as replay
import closeout_runlib as runlib


def git(root, *arguments):
    return subprocess.run(("git", *arguments), cwd=root, check=True,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True).stdout.strip()


def make_repo(tmp_path):
    root = tmp_path / "repo"
    (root / "case/dir-to-file").mkdir(parents=True)
    files = {
        "case/deleted": b"delete me\n",
        "case/file-to-dir": b"was a file\n",
        "case/dir-to-file/child": b"was a directory\n",
        "case/keep": b"stable\n",
    }
    for relative, data in files.items():
        (root / relative).write_bytes(data)
    git(root, "init", "-q")
    git(root, "config", "user.name", "Replay Test")
    git(root, "config", "user.email", "replay@example.invalid")
    git(root, "add", "--", "case")
    git(root, "commit", "-qm", "base")
    return root, git(root, "rev-parse", "HEAD")


def capture(root, base, tmp_path, inputs=("case",), name="bundle"):
    output = tmp_path / name
    result = replay.capture_bundle(root, base, output, list(inputs))
    return output, result


def rewrite_manifest(bundle, manifest):
    encoded = runlib.canonical_json(manifest)
    (bundle / "replay.json").write_bytes(encoded)
    return sha256(encoded).hexdigest()


def aba_write(path, replacement):
    original = path.read_bytes()
    before = path.lstat()
    path.write_bytes(replacement)
    path.write_bytes(original)
    os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns))
    assert path.read_bytes() == original


def test_tracked_delete_is_explicit_and_materialized(tmp_path):
    root, base = make_repo(tmp_path)
    (root / "case/deleted").unlink()
    bundle, captured = capture(root, base, tmp_path, ["case/deleted"])
    manifest = captured["manifest"]
    assert manifest["overlay_deletions"] == ["case/deleted"]
    assert manifest["overlay_files"] == []
    workspace = tmp_path / "workspace"
    receipt = replay.materialize_bundle(bundle, workspace, captured["bundle_sha256"])
    assert not os.path.lexists(workspace / "case/deleted")
    assert (workspace / "case/keep").read_bytes() == b"stable\n"
    assert receipt["deletions"] == ["case/deleted"]
    replay.authenticate_materialized(workspace, bundle, captured["bundle_sha256"], base)
    with pytest.raises(RuntimeError, match="replay_input_missing=case/untracked"):
        replay.capture_bundle(root, base, tmp_path / "missing", ["case/untracked"])


def test_file_directory_type_changes_round_trip_exactly(tmp_path):
    root, base = make_repo(tmp_path)
    (root / "case/deleted").unlink()
    (root / "case/file-to-dir").unlink()
    (root / "case/file-to-dir/nested").mkdir(parents=True)
    (root / "case/file-to-dir/nested/new").write_bytes(b"now a directory\n")
    (root / "case/dir-to-file/child").unlink()
    (root / "case/dir-to-file").rmdir()
    (root / "case/dir-to-file").write_bytes(b"now a file\n")
    bundle, captured = capture(root, base, tmp_path)
    manifest = captured["manifest"]
    assert set(manifest["overlay_deletions"]) == {
        "case/deleted", "case/file-to-dir", "case/dir-to-file/child"}
    assert "case/file-to-dir" in manifest["workspace_directories"]
    assert "case/file-to-dir/nested" in manifest["workspace_directories"]
    assert "case/dir-to-file" not in manifest["workspace_directories"]
    workspace = tmp_path / "workspace"
    replay.materialize_bundle(bundle, workspace, captured["bundle_sha256"])
    assert (workspace / "case/file-to-dir").is_dir()
    assert (workspace / "case/file-to-dir/nested/new").read_bytes() == b"now a directory\n"
    assert (workspace / "case/dir-to-file").is_file()
    assert (workspace / "case/dir-to-file").read_bytes() == b"now a file\n"
    replay.verify_materialized_files(workspace, manifest)


@pytest.mark.parametrize("error_number", [errno.EACCES, errno.EIO])
def test_source_scan_errors_never_publish_success(tmp_path, error_number):
    root, base = make_repo(tmp_path)
    output = tmp_path / "bundle"
    error = OSError(error_number, os.strerror(error_number))
    with mock.patch("closeout_replay_layout.os.scandir", side_effect=error):
        with pytest.raises(RuntimeError, match="replay_scan_failed="):
            replay.capture_bundle(root, base, output, ["case"])
    assert not os.path.lexists(output)


@pytest.mark.parametrize("error_number", [errno.EACCES, errno.EIO])
def test_bundle_scan_errors_never_authenticate(tmp_path, error_number):
    root, base = make_repo(tmp_path)
    bundle, captured = capture(root, base, tmp_path)
    error = OSError(error_number, os.strerror(error_number))
    with mock.patch("closeout_replay_bundle.os.scandir", side_effect=error):
        with pytest.raises(RuntimeError, match="replay_scan_failed="):
            replay.load_bundle(bundle, captured["bundle_sha256"])


def test_output_and_workspace_overlap_after_resolution(tmp_path):
    root, base = make_repo(tmp_path)
    root_alias = tmp_path / "root-alias"
    root_alias.symlink_to(root, target_is_directory=True)
    with pytest.raises(ValueError, match="replay_paths_overlap=capture_output_workspace"):
        replay.capture_bundle(root, base, root_alias / "nested-bundle", ["case"])
    bundle, captured = capture(root, base, tmp_path)
    bundle_alias = tmp_path / "bundle-alias"
    bundle_alias.symlink_to(bundle, target_is_directory=True)
    with pytest.raises(ValueError, match="replay_paths_overlap=replay_output_workspace"):
        replay.materialize_bundle(bundle_alias, bundle_alias / "workspace",
                                  captured["bundle_sha256"])
    assert not (bundle / "workspace").exists()


def test_capture_rejects_concurrent_aba_source_change(tmp_path):
    root, base = make_repo(tmp_path)
    output = tmp_path / "bundle"
    target = root / "case/keep"
    real_create = replay.create_git_bundle

    def mutate_then_create(*arguments):
        aba_write(target, b"intermediate concurrent state\n")
        return real_create(*arguments)

    with mock.patch("closeout_replay_bundle.create_git_bundle",
                    side_effect=mutate_then_create):
        with pytest.raises(RuntimeError, match="replay_source_inputs_changed"):
            replay.capture_bundle(root, base, output, ["case"])
    assert not os.path.lexists(output)


def test_materialization_rejects_concurrent_aba_bundle_change(tmp_path):
    root, base = make_repo(tmp_path)
    bundle, captured = capture(root, base, tmp_path)
    target = bundle / "overlay/case/keep"
    real_apply = replay.apply_overlays

    def mutate_then_apply(*arguments):
        aba_write(target, b"intermediate bundle state\n")
        return real_apply(*arguments)

    workspace = tmp_path / "workspace"
    with mock.patch("closeout_replay_workspace.apply_overlays",
                    side_effect=mutate_then_apply):
        with pytest.raises(RuntimeError, match="replay_bundle_inputs_changed"):
            replay.materialize_bundle(bundle, workspace, captured["bundle_sha256"])
    assert not os.path.lexists(workspace)


@pytest.mark.parametrize("location", ["manifest", "entry", "git_bundle"])
def test_unknown_manifest_fields_are_rejected(tmp_path, location):
    root, base = make_repo(tmp_path)
    bundle, captured = capture(root, base, tmp_path)
    manifest = json.loads(json.dumps(captured["manifest"]))
    if location == "manifest":
        manifest["unexpected"] = True
        expected = "unknown_replay_manifest_fields"
    elif location == "entry":
        manifest["overlay_files"][0]["unexpected"] = True
        expected = "unknown_replay_entry_fields"
    else:
        manifest["git_bundle"]["unexpected"] = True
        expected = "unknown_replay_git_bundle_fields"
    digest = rewrite_manifest(bundle, manifest)
    with pytest.raises(ValueError, match=expected):
        replay.load_bundle(bundle, digest)


@pytest.mark.parametrize("mode", [0o600, 420.0])
def test_unsupported_manifest_modes_are_not_guessed(tmp_path, mode):
    root, base = make_repo(tmp_path)
    bundle, captured = capture(root, base, tmp_path)
    manifest = json.loads(json.dumps(captured["manifest"]))
    manifest["overlay_files"][0]["mode"] = mode
    digest = rewrite_manifest(bundle, manifest)
    with pytest.raises(ValueError, match="invalid_replay_entry_identity"):
        replay.load_bundle(bundle, digest)


def test_unsupported_source_mode_fails_closed(tmp_path):
    root, base = make_repo(tmp_path)
    (root / "case/keep").chmod(0o600)
    output = tmp_path / "bundle"
    with pytest.raises(ValueError, match="unsupported_replay_source_mode=case/keep:600"):
        replay.capture_bundle(root, base, output, ["case"])
    assert not os.path.lexists(output)

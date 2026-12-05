#!/usr/bin/env python3
"""Isolated functional and negative tests; no historical evidence is mutated."""
from hashlib import sha256
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from unittest import mock

sys.dont_write_bytecode = True
PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))

import closeout_newrun as newrun
import closeout_receipt as receipts
import closeout_execution_snapshot as execution_snapshot
import closeout_replay as replay
import closeout_runlib as runlib

RUN01 = "20260101T000000Z-01"
RUN02 = "20260101T000001Z-02"
README = ("# Evidence\n\n<!-- closeout-run-registry:start -->\nold\n"
          "<!-- closeout-run-registry:end -->\n")
SUPERVISOR_HELPERS = (
    "_closeout_supervisor_decisions.py",
    "_closeout_supervisor_errors.py",
    "_closeout_supervisor_protocol.py",
)


def git(root, *arguments):
    return subprocess.run(("git", *arguments), cwd=root, check=True,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE).stdout.decode().strip()


def make_repo(tmp_path):
    root = tmp_path / "repo"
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
    (root / "tools").mkdir()
    for name in ("closeout_newrun.py", "closeout_runlib.py", "closeout_replay.py",
                 "closeout_receipt.py", "closeout_execution.py",
                 "closeout_execution_snapshot.py", "closeout_stage_supervisor.py",
                 "closeout_process_supervisor.py", "_closeout_pidfd_wait.py",
                 "_closeout_pidfd_ownership.py", *SUPERVISOR_HELPERS,
                 "_closeout_zip.py", "_closeout_finish_identity.py",
                 "closeout_launcher.sh", "_run_stage_actions.sh"):
        shutil.copy2(PROJECT / "tools" / name, root / "tools" / name)
    return root, git(root, "rev-parse", "HEAD")


def manifest(root, run_id=RUN02):
    return json.loads((root / "plans/evidence/closeout" / run_id / "manifest.json").read_text())


def expect_failure(exception, function, *args):
    try:
        function(*args)
    except exception:
        return
    raise AssertionError(f"expected {exception.__name__} from {function.__name__}")


def test_initialization(tmp_path):
    root, base = make_repo(tmp_path)
    before = runlib.history_baseline(root / "plans/evidence/closeout", [RUN01])
    synced = []
    real_fsync = runlib.fsync_directory
    def record(path):
        synced.append(Path(path).resolve())
        real_fsync(path)
    with mock.patch("closeout_runlib.fsync_directory", side_effect=record):
        assert newrun.initialize(RUN02, root, base) == 0
    document = manifest(root)
    assert document["state"] == "initialized"
    assert document["execution_state"] == "not_started"
    assert document["result"] == "not_run"
    assert document["run_valid"] is False and document["current_evidence_valid"] is False
    assert document["integrity"]["verified"] == 0
    assert document["historical_repair_claim"] is False
    assert document["previous_run_id"] == RUN01
    assert document["run_provenance"][0]["pass_inherited"] is False
    tool = next(item for item in document["starting_inputs"]["files"]
                if item["path"] == "tools/closeout_newrun.py")
    assert tool["origin"] == "previously-untracked-input"
    assert (root / "plans/evidence/closeout" / RUN02 / "tools/closeout_runlib.py").is_file()
    report = (root / "plans/evidence/closeout" / RUN02 / "report.md").read_text()
    assert "NOT RUN / INVALID / NON-PASS" in report and "Archival/tool validation: PASS" not in report
    commands = (root / "plans/evidence/closeout" / RUN02 / "commands.txt").read_text()
    assert "initialization executed none" in commands
    for stage in ("environment", "archive", "preflight", "negative", "index",
                  "verify", "review", "precommit", "stage"):
        assert f'run_stage.sh" {stage}' in commands
    assert "staged-receipt" in commands and "finish-staged" in commands
    assert runlib.reconcile_history(before, root / "plans/evidence/closeout") == []
    destination = root / "plans/evidence/closeout" / RUN02
    for required in (destination, destination.parent, root, root / "plans/evidence"):
        assert required in synced
    expect_failure(ValueError, newrun.validate_run_id, "20260101T000002Z-04",
                   root / "plans/evidence/closeout")


def test_history_immutability(tmp_path):
    root, base = make_repo(tmp_path)
    newrun.initialize(RUN02, root, base)
    closeout = root / "plans/evidence/closeout"
    baseline = manifest(root)["history_baseline"]
    target = closeout / RUN01 / "report.md"
    original = target.read_bytes()
    target.write_bytes(original + b"tamper\n")
    errors = runlib.reconcile_history(baseline, closeout)
    assert any(item.startswith("history_entries_changed=" + RUN01) for item in errors)
    target.write_bytes(original)
    assert runlib.reconcile_history(baseline, closeout) == []
    (closeout / RUN01 / "empty-added").mkdir()
    assert runlib.reconcile_history(baseline, closeout)
    (closeout / RUN01 / "empty-added").rmdir()
    (closeout / RUN01 / "added").write_text("new", encoding="utf-8")
    assert runlib.reconcile_history(baseline, closeout)
    (closeout / RUN01 / "added").unlink()
    assert newrun.command_reconcile(closeout / RUN02) == 0


def test_self_contained_replay(tmp_path):
    root, base = make_repo(tmp_path)
    (root / "plans/001.md").write_text("# Modified current plan\n", encoding="utf-8")
    (root / "plans/007-untracked.md").write_text("# Untrusted until captured\n", encoding="utf-8")
    bundle = tmp_path / "bundle"
    captured = replay.capture_bundle(root, base, bundle, ["tools", "plans"])
    digest = captured["bundle_sha256"]
    overlays = {entry["path"]: entry for entry in captured["manifest"]["overlay_files"]}
    assert overlays["tools/closeout_newrun.py"]["origin"] == "untracked"
    assert overlays["tools/closeout_launcher.sh"]["origin"] == "untracked"
    assert (bundle / "overlay/tools/closeout_launcher.sh").is_file()
    assert overlays["plans/007-untracked.md"]["origin"] == "untracked"
    assert overlays["plans/001.md"]["origin"] == "worktree-overlay"
    expect_failure(RuntimeError, replay.materialize_bundle, bundle, tmp_path / "wrong", "0" * 64)
    stored = bundle / "overlay/tools/closeout_newrun.py"
    original = stored.read_bytes()
    stored.write_bytes(original + b"corruption")
    expect_failure(RuntimeError, replay.materialize_bundle, bundle, tmp_path / "corrupt", digest)
    stored.write_bytes(original)
    workspace = tmp_path / "workspace"
    materialized = replay.materialize_bundle(bundle, workspace, digest)
    assert (workspace / ".git").is_dir()
    assert git(workspace, "rev-parse", "HEAD") == base
    assert (workspace / "tools/closeout_newrun.py").read_bytes() == (root / "tools/closeout_newrun.py").read_bytes()
    replayed_launcher = workspace / "tools/closeout_launcher.sh"
    assert replayed_launcher.read_bytes() == (root / "tools/closeout_launcher.sh").read_bytes()
    assert os.access(replayed_launcher, os.X_OK)
    assert materialized["git_required_for_replay"] is True
    expect_failure(ValueError, newrun.initialize, RUN02, workspace, base)
    expect_failure(ValueError, newrun.initialize, RUN02, workspace, base, digest)
    assert newrun.initialize(RUN02, workspace, base, digest, bundle) == 0
    document = manifest(workspace)
    assert document["replay_base"]["base_commit"] == base
    assert document["replay_base"]["base_source"] == "authenticated_self_contained_replay"
    assert document["replay_base"]["bundle_sha256"] == digest
    assert document["result"] == "not_run" and not document["run_valid"]


def stage_script(root, exit_code=0):
    path = root / "plans/evidence/closeout" / RUN02 / "tools/run_stage.sh"
    path.write_text("#!/bin/bash\nset -eu\n/usr/bin/git add -- plans/evidence/README.md "
                    f"plans/evidence/closeout/{RUN02}\n"
                    "printf '%s\\n' final_staged_result=PASS final_exact_staging_result=PASS "
                    "git_commit_invoked=false\n"
                    f"exit {exit_code}\n", encoding="utf-8")
    path.chmod(0o755)
    return path


def test_stage_supervisor_dependencies_are_sealed(tmp_path):
    root, base = make_repo(tmp_path)
    newrun.initialize(RUN02, root, base)
    script = stage_script(root)
    identities = runlib.stage_execution_identities(script)
    sealed = execution_snapshot.create_execution_snapshot(
        script, identities["run_stage"], identities["run_stage_helper"])
    try:
        members = {member["name"] for member in
                   sealed["record"]["python_zip"]["members"]}
    finally:
        execution_snapshot.close_execution_snapshot(sealed)
    assert set(SUPERVISOR_HELPERS) <= members


def test_staged_receipt(tmp_path):
    root, base = make_repo(tmp_path)
    newrun.initialize(RUN02, root, base)
    run = root / "plans/evidence/closeout" / RUN02
    output = tmp_path / "staged-final-receipt.json"
    script = stage_script(root)
    receipt, digest = receipts.execute_staged_receipt(root, run, output, ["/bin/bash", str(script), "stage"])
    payload = receipt["payload"]
    assert payload["exit_code"] == 0 and payload["post_stage_status"] == "PASS"
    assert payload["source_raw07"] is False and payload["current_evidence_valid"] is False
    assert payload["command_inputs"][0]["sha256"] == sha256(script.read_bytes()).hexdigest()
    assert payload["run_input_identity_sha256"] == payload["run_output_identity_sha256"]
    assert payload["post_stage_state"]["staged_paths"]
    assert payload["post_stage_state"]["cached_diff_check_exit_code"] == 0
    assert receipts.load_receipt(output, digest)["post_stage_status"] == "PASS"
    expect_failure(RuntimeError, receipts.load_receipt, output, "0" * 64)
    assert (run / "raw/07-final-state.txt").read_bytes() == b""
    failed_output = tmp_path / "failed-receipt.json"
    failed, _failed_digest = receipts.execute_staged_receipt(
        root, run, failed_output, ["/bin/bash", str(stage_script(root, 7)), "stage"])
    assert failed["payload"]["exit_code"] == 7
    assert failed["payload"]["post_stage_status"] == "FAIL"
    assert manifest(root)["result"] == "not_run"


def test_receipt_collection_fail_closed(tmp_path):
    root, base = make_repo(tmp_path)
    newrun.initialize(RUN02, root, base)
    run = root / "plans/evidence/closeout" / RUN02
    script = stage_script(root)
    real_post = receipts.post_stage_state(root)
    git_output = tmp_path / "git-collection-failure.json"
    with mock.patch("closeout_receipt.post_stage_state",
                    side_effect=[real_post, RuntimeError("injected_git_failure")]):
        receipt, digest = receipts.execute_staged_receipt(
            root, run, git_output, ["/bin/bash", str(script), "stage"])
    payload = receipt["payload"]
    assert payload["exit_code"] == 0 and payload["post_stage_status"] == "FAIL"
    assert "injected_git_failure" in payload["post_stage_state"]["collection_error"]
    expect_failure(RuntimeError, receipts.load_receipt, git_output, digest)

    script = stage_script(root, 9)
    real_entries = receipts.tree_entries(run)
    scan_output = tmp_path / "scan-collection-failure.json"
    with mock.patch("closeout_receipt.tree_entries",
                    side_effect=[real_entries, RuntimeError("injected_scan_failure")]):
        receipt, digest = receipts.execute_staged_receipt(
            root, run, scan_output, ["/bin/bash", str(script), "stage"])
    payload = receipt["payload"]
    assert payload["exit_code"] == 9 and payload["post_stage_status"] == "FAIL"
    assert payload["run_output_identity_sha256"] is None
    assert any("injected_scan_failure" in error for error in payload["post_stage_errors"])
    expect_failure(RuntimeError, receipts.load_receipt, scan_output, digest)


def test_cli_materialization(tmp_path):
    root, base = make_repo(tmp_path)
    bundle = tmp_path / "cli-bundle"
    packed = subprocess.run([sys.executable, str(PROJECT / "tools/closeout_newrun.py"),
        "pack-replay", "--root", str(root), "--base", base, "--output", str(bundle),
        "--input", "tools", "--input", "plans"], check=True, stdout=subprocess.PIPE, text=True)
    digest = next(line.split("=", 1)[1] for line in packed.stdout.splitlines()
                  if line.startswith("replay_bundle_sha256="))
    workspace = tmp_path / "cli-workspace"
    result = subprocess.run([sys.executable, str(PROJECT / "tools/closeout_newrun.py"),
        "replay", "--bundle", str(bundle), "--workspace", str(workspace),
        "--bundle-sha256", digest], check=True, stdout=subprocess.PIPE, text=True)
    assert "replay_execution_performed=false" in result.stdout
    assert (workspace / "plans/evidence/closeout" / RUN01 / "manifest.json").is_file()
    initialized = subprocess.run([sys.executable, str(PROJECT / "tools/closeout_newrun.py"),
        "new-run", RUN02, "--root", str(workspace), "--base", base,
        "--bundle", str(bundle), "--bundle-sha256", digest], check=True,
        stdout=subprocess.PIPE, text=True)
    assert "new_run_result=INITIALIZED" in initialized.stdout
    assert manifest(workspace)["replay_base"]["base_commit"] == base


def test_io_fail_closed(tmp_path):
    regular = tmp_path / "regular"
    regular.write_bytes(b"data")
    flags_seen = []
    real_open = os.open
    def recording_open(path, flags, *args):
        flags_seen.append(flags)
        return real_open(path, flags, *args)
    with mock.patch("closeout_runlib.os.open", side_effect=recording_open):
        assert runlib.read_regular(regular) == b"data"
    assert flags_seen[0] & os.O_NOFOLLOW and flags_seen[0] & os.O_NONBLOCK
    link = tmp_path / "link"
    link.symlink_to(regular)
    expect_failure(RuntimeError, runlib.read_regular, link)
    expect_failure(ValueError, runlib.safe_relative, "bad\npath")
    expect_failure(ValueError, runlib.safe_relative, "a/./b")
    executable = tmp_path / "executable"
    previous_umask = os.umask(0o077)
    try:
        runlib.write_new(executable, b"#!/bin/sh\n", 0o755)
    finally:
        os.umask(previous_umask)
    assert executable.stat().st_mode & 0o777 == 0o755


def main():
    tests = (test_initialization, test_history_immutability, test_self_contained_replay,
             test_stage_supervisor_dependencies_are_sealed, test_staged_receipt,
             test_receipt_collection_fail_closed, test_cli_materialization, test_io_fail_closed)
    for test in tests:
        with tempfile.TemporaryDirectory(prefix=".closeout-test-", dir=PROJECT) as temporary:
            test(Path(temporary))
        print(f"PASS {test.__name__}")
    print(f"closeout_newrun_tests=PASS count={len(tests)}")


if __name__ == "__main__":
    main()

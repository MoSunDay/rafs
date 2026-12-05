#!/usr/bin/env python3
"""Full fresh-run lifecycle controls in disposable Git repositories only."""
from hashlib import sha256
import json
import os
from pathlib import Path
import shutil
import shlex
import stat
import subprocess
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
RUN01 = "20260101T000000Z-01"
RUN02 = "20260101T000001Z-02"
RUN_REL = Path("plans/evidence/closeout") / RUN02
FINAL_ONLY = {"manifest.json", "report.md", "verify-report.md", "SHA256SUMS"}


def invoke(arguments, cwd, timeout=30):
    environment = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                   "LC_ALL": "C.UTF-8", "PYTHONDONTWRITEBYTECODE": "1"}
    return subprocess.run([str(item) for item in arguments], cwd=cwd,
                          env=environment, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, text=True, timeout=timeout,
                          check=False)


def git(root, *arguments):
    result = invoke(("git", *arguments), root)
    assert result.returncode == 0, result.stdout + result.stderr
    return result.stdout.strip()


def run_path(root):
    return root / RUN_REL


def document(root):
    return json.loads((run_path(root) / "manifest.json").read_text(encoding="utf-8"))


def assert_not_pass(root):
    data = document(root)
    assert data["state"] == "initialized"
    assert data["result"] == "not_run"
    assert data["run_valid"] is False
    assert data["current_evidence_valid"] is False


def copy_repo(source, temporary, name="repo"):
    destination = temporary / name
    shutil.copytree(source, destination)
    # Attempt ownership is deliberately keyed by the absolute run path. Re-key
    # only the disposable copy, just as a fresh repository would be keyed.
    controls = destination / ".git/closeout-attempts"
    expected = sha256(str(run_path(destination)).encode("utf-8")).hexdigest()
    for control in list(controls.iterdir()):
        if control.is_dir() and control.name != expected:
            control.rename(controls / expected)
    return destination


def capture(root, output):
    result = invoke((sys.executable, root / "tools/closeout_newrun.py",
        "staged-receipt", "--root", root, "--output", output, run_path(root),
        "--", "/bin/bash", run_path(root) / "tools/run_stage.sh", "stage"), root)
    return result, output, sha256(output.read_bytes()).hexdigest() if output.exists() else None


def copy_staged_repo(staged, temporary, name="repo"):
    """Clone a staged fixture, then capture genuine identities at the new path."""
    source, _old_receipt, _old_digest = staged
    root = copy_repo(source, temporary, name)
    # The source fixture is already staged; restore only the disposable index so
    # the real stage command can perform its own authenticated exact staging.
    git(root, "reset", "--mixed", "HEAD")
    output = temporary / f"{name}-execution-receipt.json"
    result, receipt, digest = capture(root, output)
    assert result.returncode == 0, result.stdout + result.stderr
    payload = json.loads(receipt.read_text(encoding="utf-8"))["payload"]
    assert payload["post_stage_status"] == "PASS"
    assert payload["command"][1] == str(run_path(root) / "tools/run_stage.sh")
    return root, receipt, digest


def finish(root, receipt, digest):
    return invoke((sys.executable, root / "tools/closeout_newrun.py",
        "finish-staged", run_path(root), "--root", root, "--receipt", receipt,
        "--receipt-sha256", digest), root)


@pytest.fixture(scope="module")
def ready_repo(tmp_path_factory):
    return build_ready_repo(tmp_path_factory.mktemp("closeout-ready"))


def build_ready_repo(temporary, prepare=None):
    """Build a genuine initialized run, optionally marking sources before new-run."""
    root = temporary / "repo"
    history = root / "plans/evidence/closeout" / RUN01
    history.mkdir(parents=True)
    shutil.copytree(PROJECT / "tools", root / "tools",
                    ignore=shutil.ignore_patterns("__pycache__", "*.pyc", "tests"))
    (root / "plans/001.md").write_text("# Temporary plan\n", encoding="utf-8")
    (root / "plans/evidence/README.md").write_text(
        "# Evidence\n\n<!-- closeout-run-registry:start -->\n"
        "<!-- closeout-run-registry:end -->\n", encoding="utf-8")
    (history / "manifest.json").write_text(json.dumps(
        {"run_id": RUN01, "correction_of": None, "repair_base": None}) + "\n",
        encoding="utf-8")
    (history / "report.md").write_text("# Historical report\n", encoding="utf-8")
    git(root, "init", "-q")
    git(root, "config", "user.name", "Temporary Test")
    git(root, "config", "user.email", "temporary@example.invalid")
    if prepare is not None:
        prepare(root)
    git(root, "add", ".")
    git(root, "commit", "-qm", "base")
    initialized = invoke((sys.executable, root / "tools/closeout_newrun.py",
                          "new-run", RUN02, "--root", root), root)
    assert initialized.returncode == 0, initialized.stdout + initialized.stderr
    assert_not_pass(root)
    script = run_path(root) / "tools/run_stage.sh"
    for stage in ("environment", "archive", "preflight", "negative", "index",
                  "verify", "review", "precommit"):
        result = invoke(("bash", script, stage), root)
        assert result.returncode == 0, (stage, result.stdout, result.stderr)
    assert_not_pass(root)
    return root


@pytest.fixture(scope="module")
def staged_repo(ready_repo, tmp_path_factory):
    temporary = tmp_path_factory.mktemp("closeout-staged")
    root = copy_repo(ready_repo, temporary)
    result, receipt, digest = capture(root, temporary / "receipt.json")
    assert result.returncode == 0, result.stdout + result.stderr
    payload = json.loads(receipt.read_text(encoding="utf-8"))["payload"]
    assert payload["post_stage_status"] == "PASS"
    assert payload["stage_protocol"] == "receipt-pending-v1"
    assert payload["source_raw07"] is False
    assert_not_pass(root)
    return root, receipt, digest


def test_authenticated_success_idempotence_and_attempt_lockout(staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    original_entries = json.loads(receipt.read_text())["payload"]["run_output_entries"]
    original = {entry["path"]: entry for entry in original_entries}
    completed = finish(root, receipt, digest)
    assert completed.returncode == 0, completed.stdout + completed.stderr
    data = document(root)
    assert (data["state"], data["execution_state"], data["result"]) == (
        "executed", "finished", "pass")
    assert data["run_valid"] is True and data["current_evidence_valid"] is True
    assert data["stale"] is False and data["historical_repair_claim"] is False
    assert data["publication_generation"] == digest
    visibility = data["visibility_contract"]
    assert visibility["exchange_order"] == "index_first"
    assert visibility["intermediate_state"] == "recoverable_mixed_not_current_evidence"
    assert visibility["cross_index_worktree_atomic"] is False
    assert visibility["generation_alone_is_current_evidence"] is False
    assert visibility["static_manifest_is_current_evidence"] is False
    assert visibility["git_show_index_manifest_is_current_evidence"] is False
    assert data["release_ready"] is False and data["formal_evidence"] is False
    report = (run_path(root) / "report.md").read_text(encoding="utf-8")
    assert "visibility_exchange_order=index_first" in report
    assert "visibility_intermediate_state=recoverable_mixed_not_current_evidence" in report
    assert "static_manifest_or_git_show_index_is_current_evidence=false" in report
    assert data["integrity"]["verified"] > 0
    assert data["staged_receipt"]["sha256"] == digest
    for name, entry in original.items():
        if name not in FINAL_ONLY and entry["type"] == "file":
            path = run_path(root) / name
            assert sha256(path.read_bytes()).hexdigest() == entry["sha256"]
            assert stat.S_IMODE(path.stat().st_mode) == entry["mode"]
    repeated = invoke((sys.executable, run_path(root) / "tools/closeout_check.py",
                       "final", "--staged"), root)
    assert repeated.returncode == 0, repeated.stdout + repeated.stderr
    assert "final_staged_result=PASS" in repeated.stdout.splitlines()
    raw = run_path(root) / "raw/05-final-verification.txt"
    before = raw.read_bytes()
    forbidden = invoke(("bash", run_path(root) / "tools/run_stage.sh", "verify"), root)
    assert forbidden.returncode != 0
    assert raw.read_bytes() == before


def test_generated_official_commands_execute_end_to_end(ready_repo, tmp_path):
    root = copy_repo(ready_repo, tmp_path)
    receipt = tmp_path / "official-receipt.json"
    commands_path = run_path(root) / "commands.txt"
    commands = commands_path.read_text(encoding="utf-8")
    original = 'RECEIPT="${TMPDIR:-/tmp}/closeout-receipt.json"'
    assert commands.count(original) == 1
    commands_path.write_text(commands.replace(original, "RECEIPT=" + shlex.quote(str(receipt))),
                             encoding="utf-8")
    result = invoke(("/bin/bash", commands_path), root, timeout=180)
    assert result.returncode == 0, result.stdout + result.stderr
    assert document(root)["run_valid"] is True
    payload = json.loads(receipt.read_text(encoding="utf-8"))["payload"]
    assert payload["command"] == ["/bin/bash", str(run_path(root) / "tools/run_stage.sh"),
                                  "stage"]


def test_missing_receipt_fails_without_lock_deadlock(ready_repo, tmp_path):
    root = copy_repo(ready_repo, tmp_path)
    result = finish(root, tmp_path / "absent.json", "0" * 64)
    assert result.returncode != 0
    assert "final_staged_result=FAIL" in result.stdout
    assert_not_pass(root)


@pytest.mark.parametrize("mutation", ("empty_provenance", "truncated_baseline"))
def test_persisted_history_mismatch_has_structured_public_failure(
        staged_repo, tmp_path, mutation):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    path = run_path(root) / "manifest.json"
    data = document(root)
    if mutation == "empty_provenance":
        data["run_provenance"] = []
    else:
        # Keep a non-empty path set so the public gate reaches history_errors.
        # Reauthenticating the truncated entries proves that actual RUN bytes,
        # rather than a self-consistent manifest claim, remain authoritative.
        record = data["history_baseline"]["runs"][0]
        record["entries"].pop()
        encoded = json.dumps(record["entries"], sort_keys=True, indent=2,
                             ensure_ascii=False, allow_nan=False) + "\n"
        record["identity_sha256"] = sha256(encoded.encode("utf-8")).hexdigest()
    path.write_text(json.dumps(data, sort_keys=True, separators=(",", ":")),
                    encoding="utf-8")
    result = finish(root, receipt, digest)
    assert result.returncode != 0
    marker = "fresh_history_baseline_run_set_mismatch" \
        if mutation == "empty_provenance" else f"history_entries_changed={RUN01}"
    assert marker in result.stdout
    assert "final_staged_result=FAIL" in result.stdout
    assert "final_staged_result=PASS" not in result.stdout.splitlines()
    assert "final_exact_staging_result=PASS" not in result.stdout.splitlines()
    assert_not_pass(root)


def test_receipt_tampering_is_rejected(staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    tampered = tmp_path / "tampered.json"
    tampered.write_bytes(receipt.read_bytes() + b"\n")
    result = finish(root, tampered, digest)
    assert result.returncode != 0
    assert "staged_receipt_digest_mismatch" in result.stdout
    assert_not_pass(root)


def test_failed_stage_receipt_cannot_be_promoted(ready_repo, tmp_path):
    root = copy_repo(ready_repo, tmp_path)
    undeclared = root / "undeclared-post-stage-input"
    undeclared.write_text("force exact staging to fail\n", encoding="utf-8")
    result, receipt, digest = capture(root, tmp_path / "failed-receipt.json")
    assert result.returncode != 0
    payload = json.loads(receipt.read_text())["payload"]
    assert payload["post_stage_status"] == "FAIL"
    undeclared.unlink()
    promoted = finish(root, receipt, digest)
    assert promoted.returncode != 0
    assert "staged_receipt_not_successful" in promoted.stdout
    assert_not_pass(root)


def test_nonfinal_run_bytes_cannot_change_after_receipt(staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    with (run_path(root) / "attachments.md").open("a", encoding="utf-8") as stream:
        stream.write("post-receipt mutation\n")
    result = finish(root, receipt, digest)
    assert result.returncode != 0
    assert_not_pass(root)


def test_staged_git_state_cannot_change_after_receipt(staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    git(root, "restore", "--staged", "--", str(RUN_REL / "attachments.md"))
    result = finish(root, receipt, digest)
    assert result.returncode != 0
    assert_not_pass(root)


@pytest.mark.parametrize("mutation", ("add", "delete", "mode"))
def test_history_cannot_change_after_receipt(staged_repo, tmp_path, mutation):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    target = root / "plans/evidence/closeout" / RUN01 / "report.md"
    if mutation == "add":
        target.with_name("added-after-receipt").write_text("forbidden\n", encoding="utf-8")
    elif mutation == "delete":
        target.unlink()
    else:
        target.chmod(0o600)
    result = finish(root, receipt, digest)
    assert result.returncode != 0, result.stdout + result.stderr
    assert_not_pass(root)

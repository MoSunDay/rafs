#!/usr/bin/env python3
"""Real CLI failures and SIGKILL at every index-first publication window."""
from hashlib import sha256
import json
import os
from pathlib import Path
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
from closeout_runlib import identity_digest, tree_entries

from test_closeout_e2e import (RUN_REL, assert_not_pass, copy_staged_repo, document,
                               finish, git, invoke, ready_repo, run_path, staged_repo)

DRIVER = PROJECT / "tests/atomic_finish_fault_driver.py"
POINTS = (
    ("private-write", "before"), ("private-write", "after"),
    ("index-prepare", "before"), ("index-prepare", "after"),
    ("index-exchange", "before"), ("index-exchange", "after"),
    ("run-exchange", "before"), ("run-exchange", "after"),
    ("cleanup", "before"), ("cleanup", "after"),
)


def injected_finish(root, receipt, digest, point, timing, failure):
    return invoke((sys.executable, DRIVER, "--root", root, "--receipt", receipt,
                   "--digest", digest, "--point", point, "--timing", timing,
                   "--failure", failure), root)


def run_identity(root):
    return identity_digest(tree_entries(run_path(root)))


def index_bytes(root):
    result = invoke(("git", "ls-files", "--stage", "-z"), root)
    assert result.returncode == 0, result.stdout + result.stderr
    return result.stdout.encode("utf-8")


def raw_identities(root):
    return {path.name: sha256(path.read_bytes()).hexdigest()
            for path in (run_path(root) / "raw").iterdir() if path.is_file()}


def assert_sha_index_coherent(root):
    run = run_path(root)
    lines = (run / "SHA256SUMS").read_text(encoding="utf-8").splitlines()
    assert lines
    for line in lines:
        digest, name = line.split("  ", 1)
        assert sha256((root / name).read_bytes()).hexdigest() == digest


def finish_transactions(root):
    base = root / ".git/closeout-transactions/finish"
    return [path for path in base.iterdir() if (path / "request.json").is_file()]


def authoritative_current_evidence(root):
    code = ("import sys; sys.path.insert(0, sys.argv[1]); "
            "from closeout_fresh import current_pass; "
            "print('current_evidence_valid=' + "
            "('true' if current_pass() is not None else 'false'))")
    result = invoke((sys.executable, "-c", code, run_path(root) / "tools"), root)
    assert result.returncode == 0, result.stdout + result.stderr
    lines = result.stdout.splitlines()
    assert lines[-1] in ("current_evidence_valid=true", "current_evidence_valid=false")
    return lines[-1] == "current_evidence_valid=true"


def assert_index_first_mixed_state_is_not_current(root, digest):
    """Static final PASS bytes in the index are not an evidence decision."""
    assert_not_pass(root)
    public = document(root)
    assert public["current_evidence_valid"] is False
    assert public["release_ready"] is False

    # This deliberately performs the unsafe/static read that consumers might
    # attempt.  Its PASS claim is expected, but cannot authorize GA or current
    # evidence without the public RUN + complete index/tree/receipt check.
    indexed = json.loads(git(root, "show", f":{RUN_REL.as_posix()}/manifest.json"))
    assert indexed["run_valid"] is True
    assert indexed["current_evidence_valid"] is True
    assert indexed["publication_generation"] == digest
    visibility = indexed["visibility_contract"]
    assert visibility["exchange_order"] == "index_first"
    assert visibility["intermediate_state"] == "recoverable_mixed_not_current_evidence"
    assert visibility["cross_index_worktree_atomic"] is False
    assert visibility["static_manifest_is_current_evidence"] is False
    assert visibility["git_show_index_manifest_is_current_evidence"] is False
    assert visibility["current_evidence_authority"] == "closeout_finish.bound_receipt_errors"
    assert indexed["release_ready"] is False and indexed["formal_evidence"] is False
    assert authoritative_current_evidence(root) is False

    rejected = invoke((sys.executable, run_path(root) / "tools/closeout_check.py",
                       "final", "--staged"), root)
    assert rejected.returncode != 0, rejected.stdout + rejected.stderr
    assert "final_staged_result=FAIL" in rejected.stdout.splitlines()
    assert "final_staged_result=PASS" not in rejected.stdout.splitlines()
    assert_not_pass(root)


@pytest.mark.parametrize("point,timing", (
    ("index-exchange", "after"), ("run-exchange", "before")))
def test_index_first_mixed_state_fails_closed_then_standard_finish_recovers(
        staged_repo, tmp_path, point, timing):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    old_raw = raw_identities(root)
    failed = injected_finish(root, receipt, digest, point, timing, "error")
    assert failed.returncode != 0
    assert_index_first_mixed_state_is_not_current(root, digest)
    assert raw_identities(root) == old_raw

    recovered = finish(root, receipt, digest)
    assert recovered.returncode == 0, recovered.stdout + recovered.stderr
    assert "final_staged_result=PASS" in recovered.stdout.splitlines()
    assert "controlled_finish_cross_index_worktree_atomic=false" in recovered.stdout
    completed = document(root)
    assert completed["run_valid"] is True and completed["current_evidence_valid"] is True
    assert completed["publication_generation"] == digest
    assert completed["release_ready"] is False
    assert authoritative_current_evidence(root) is True
    assert raw_identities(root) == old_raw
    assert_sha_index_coherent(root)


def test_static_public_pass_cannot_bypass_complete_index_tree_receipt_binding(
        staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    completed = finish(root, receipt, digest)
    assert completed.returncode == 0, completed.stdout + completed.stderr
    assert authoritative_current_evidence(root) is True
    old_raw = raw_identities(root)

    # Keep the public static PASS manifest intact but invalidate one non-final
    # index entry.  No static file read may override this complete-index error.
    target = RUN_REL / "attachments.md"
    replacement = tmp_path / "replacement"
    replacement.write_text("not the receipt-bound attachment\n", encoding="utf-8")
    oid = git(root, "hash-object", "-w", str(replacement))
    git(root, "update-index", "--cacheinfo", f"100644,{oid},{target.as_posix()}")
    assert document(root)["current_evidence_valid"] is True
    assert authoritative_current_evidence(root) is False
    rejected = invoke((sys.executable, run_path(root) / "tools/closeout_check.py",
                       "final", "--staged"), root)
    assert rejected.returncode != 0, rejected.stdout + rejected.stderr
    assert "full_index_entry_mismatch" in rejected.stdout
    assert "final_staged_result=FAIL" in rejected.stdout.splitlines()
    assert raw_identities(root) == old_raw


@pytest.mark.parametrize("point,timing", POINTS)
@pytest.mark.parametrize("failure", ("kill", "error"))
def test_cli_atomic_finish_every_window_recovers(staged_repo, tmp_path,
                                                 point, timing, failure):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    old_run = run_identity(root)
    old_index = index_bytes(root)
    old_raw = raw_identities(root)
    result = injected_finish(root, receipt, digest, point, timing, failure)
    if failure == "kill":
        assert result.returncode == -9, result.stdout + result.stderr
    else:
        assert result.returncode != 0
    crashed_run = run_identity(root)
    crashed_index = index_bytes(root)
    passed = document(root)["run_valid"]
    if passed:
        assert document(root)["result"] == "pass"
        assert_sha_index_coherent(root)
        no_unstaged = invoke(("git", "diff", "--exit-code", "--", str(RUN_REL)), root)
        assert no_unstaged.returncode == 0, no_unstaged.stdout + no_unstaged.stderr
        assert point in ("run-exchange", "cleanup") and timing == "after" \
            or point == "cleanup" and timing == "before"
    else:
        assert_not_pass(root)
        assert crashed_run == old_run
    assert raw_identities(root) == old_raw
    if point in ("private-write", "index-prepare") \
            or point == "index-exchange" and timing == "before":
        assert crashed_index == old_index
    else:
        assert crashed_index != old_index

    recovered = finish(root, receipt, digest)
    assert recovered.returncode == 0, recovered.stdout + recovered.stderr
    assert "final_staged_result=PASS" in recovered.stdout.splitlines()
    assert document(root)["run_valid"] is True
    assert_sha_index_coherent(root)
    assert raw_identities(root) == old_raw
    if passed:
        assert run_identity(root) == crashed_run
    repeated = finish(root, receipt, digest)
    assert repeated.returncode == 0, repeated.stdout + repeated.stderr
    transactions = finish_transactions(root)
    assert len(transactions) == 1
    retained = transactions[0] / "run"
    assert identity_digest(tree_entries(retained)) == old_run
    journal = (transactions[0] / "journal.jsonl").read_text(encoding="utf-8")
    assert '"operation":"run-exchange"' in journal
    assert '"phase":"complete"' in journal
    assert not (root / ".git/index.lock").exists()


@pytest.mark.parametrize("timing", ("before", "after"))
def test_sigkill_private_payload_is_retained_outside_run_and_attempt_control(
        staged_repo, tmp_path, timing):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    before = run_identity(root)
    result = injected_finish(root, receipt, digest, "private-write", timing, "kill")
    assert result.returncode == -9
    assert run_identity(root) == before
    assert_not_pass(root)
    atomic = root / ".git/closeout-transactions/atomic"
    payloads = list(atomic.glob("*/payload"))
    if timing == "before":
        assert payloads
        payload = payloads[-1]
        request = json.loads((payload.parent / "request.json").read_text())
        assert sha256(payload.read_bytes()).hexdigest() == request["payload_sha256"]
        assert not str(payload).startswith(str(run_path(root)))
    assert not list((root / ".git/closeout-attempts").glob("**/.owner-*"))
    assert not list(run_path(root).glob("**/.closeout-write-*"))
    assert not list(run_path(root).glob("**/*.tmp-*"))
    recovered = finish(root, receipt, digest)
    assert recovered.returncode == 0, recovered.stdout + recovered.stderr

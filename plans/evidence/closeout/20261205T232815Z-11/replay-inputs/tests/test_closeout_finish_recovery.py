#!/usr/bin/env python3
"""H2/H4 finish recovery and complete-index negative controls in temporary repos."""
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import sys

sys.dont_write_bytecode = True

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_receipt as receipt_tools
from closeout_runlib import canonical_json

from test_closeout_e2e import (RUN_REL, assert_not_pass, copy_repo, copy_staged_repo, document,
                               finish, git, invoke, ready_repo, staged_repo)

DRIVER = PROJECT / "tests/finish_fault_driver.py"


def direct_finish(root, receipt, digest, write_point=0, write_after=False, add_failure="none"):
    arguments = [sys.executable, DRIVER, "--root", root, "--receipt", receipt,
                 "--digest", digest, "--write-point", write_point,
                 "--add-failure", add_failure]
    if write_after:
        arguments.append("--write-after")
    return invoke(arguments, root)


def raw_snapshots(root):
    raw = root / RUN_REL / "raw"
    return {path.name: path.read_bytes() for path in raw.iterdir() if path.is_file()}


def test_cli_staged_without_receipt_still_fails(ready_repo, tmp_path):
    root = copy_repo(ready_repo, tmp_path)
    rejected = invoke((sys.executable, root / RUN_REL / "tools/closeout_check.py",
                       "final", "--staged"), root)
    assert rejected.returncode != 0
    assert "fresh_staged_receipt_required" in rejected.stdout
    assert_not_pass(root)


@pytest.mark.parametrize("write_point,write_after",
                         [(point, after) for point in range(1, 5) for after in (False, True)])
def test_every_write_window_has_idempotent_recovery_through_cli(staged_repo, tmp_path,
                                                                write_point, write_after):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    history = raw_snapshots(root)
    failed = direct_finish(root, receipt, digest, write_point, write_after)
    assert failed.returncode != 0
    assert_not_pass(root)
    assert raw_snapshots(root) == history
    recovered = finish(root, receipt, digest)
    assert recovered.returncode == 0, recovered.stdout + recovered.stderr
    assert "final_staged_result=PASS" in recovered.stdout.splitlines()
    assert document(root)["run_valid"] is True
    assert raw_snapshots(root) == history
    repeated = finish(root, receipt, digest)
    assert repeated.returncode == 0, repeated.stdout + repeated.stderr


@pytest.mark.parametrize("add_failure", ("before", "partial", "full"))
def test_add_failure_rebuilds_and_authenticates_index_through_cli(
        staged_repo, tmp_path, add_failure):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    failed = direct_finish(root, receipt, digest, add_failure=add_failure)
    assert failed.returncode != 0 and "git_add_failed" in failed.stdout
    assert_not_pass(root)
    recovered = finish(root, receipt, digest)
    assert recovered.returncode == 0, recovered.stdout + recovered.stderr
    assert "final_staged_result=PASS" in recovered.stdout.splitlines()
    assert document(root)["run_valid"] is True
    assert finish(root, receipt, digest).returncode == 0


def test_crash_with_final_index_and_old_run_is_recoverable_through_cli(staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    failed = direct_finish(root, receipt, digest, add_failure="crash")
    assert failed.returncode != 0
    assert_not_pass(root)
    incomplete = invoke((sys.executable, root / RUN_REL / "tools/closeout_check.py",
                         "final", "--staged"), root)
    assert incomplete.returncode != 0
    assert "fresh_staged_receipt_required" in incomplete.stdout
    recovered = finish(root, receipt, digest)
    assert recovered.returncode == 0, recovered.stdout + recovered.stderr
    assert "final_staged_result=PASS" in recovered.stdout.splitlines()
    assert finish(root, receipt, digest).returncode == 0


@pytest.mark.parametrize("mutation", ("blob", "mode"))
def test_after_rejects_nonfinal_index_mutation_with_unchanged_porcelain(
        staged_repo, tmp_path, mutation):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    completed = finish(root, receipt, digest)
    assert completed.returncode == 0, completed.stdout + completed.stderr
    target = RUN_REL / "attachments.md"
    status_before = invoke(("git", "status", "--porcelain=v1", "-z"), root).stdout
    staged_before = git(root, "diff", "--cached", "--name-only", "-z", "--no-renames")
    if mutation == "blob":
        replacement = tmp_path / "replacement"
        replacement.write_text("replacement only in the complete index\n", encoding="utf-8")
        oid = git(root, "hash-object", "-w", str(replacement))
        git(root, "update-index", "--cacheinfo", f"100644,{oid},{target.as_posix()}")
    else:
        git(root, "update-index", "--chmod=+x", "--", target.as_posix())
    git(root, "update-index", "--assume-unchanged", "--", target.as_posix())
    assert invoke(("git", "status", "--porcelain=v1", "-z"), root).stdout == status_before
    assert git(root, "diff", "--cached", "--name-only", "-z", "--no-renames") == staged_before
    rejected = invoke((sys.executable, root / RUN_REL / "tools/closeout_check.py",
                       "final", "--staged"), root)
    assert rejected.returncode != 0, rejected.stdout + rejected.stderr
    assert "full_index_entry_mismatch" in rejected.stdout


def test_exact_staged_receipt_and_unstaged_user_file_are_preserved(staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    local_receipt = root / "controlled-receipt.json"
    local_receipt.write_bytes(receipt.read_bytes())
    unstaged = root / "user-unstaged.txt"
    unstaged.write_text("must not be staged by finish\n", encoding="utf-8")
    git(root, "add", "--", local_receipt.relative_to(root).as_posix())
    completed = direct_finish(root, local_receipt, digest)
    assert completed.returncode == 0, completed.stdout + completed.stderr
    assert document(root)["run_valid"] is True
    assert git(root, "show", ":controlled-receipt.json") + "\n" == local_receipt.read_text()
    assert invoke(("git", "ls-files", "--error-unmatch", "--", unstaged.name), root).returncode != 0
    assert unstaged.read_text() == "must not be staged by finish\n"
    assert direct_finish(root, local_receipt, digest).returncode == 0


def test_cli_exact_staged_root_receipt_is_preserved(staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    local_receipt = root / "controlled-receipt.json"
    local_receipt.write_bytes(receipt.read_bytes())
    git(root, "add", "--", local_receipt.name)

    completed = finish(root, local_receipt, digest)
    assert completed.returncode == 0, completed.stdout + completed.stderr
    assert "final_staged_result=PASS" in completed.stdout.splitlines()
    assert document(root)["run_valid"] is True
    assert git(root, "show", ":controlled-receipt.json") + "\n" == local_receipt.read_text()
    assert finish(root, local_receipt, digest).returncode == 0


@pytest.mark.parametrize("mutation", ("blob", "mode"))
def test_cli_staged_receipt_index_mismatch_is_rejected(staged_repo, tmp_path, mutation):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    local_receipt = root / "controlled-receipt.json"
    local_receipt.write_bytes(receipt.read_bytes())
    git(root, "add", "--", local_receipt.name)
    if mutation == "blob":
        replacement = tmp_path / "replacement"
        replacement.write_text("wrong staged receipt blob\n", encoding="utf-8")
        oid = git(root, "hash-object", "-w", str(replacement))
        git(root, "update-index", "--cacheinfo", f"100644,{oid},{local_receipt.name}")
    else:
        git(root, "update-index", "--chmod=+x", "--", local_receipt.name)
    before = git(root, "ls-files", "--stage", "--", local_receipt.name)

    rejected = finish(root, local_receipt, digest)
    assert rejected.returncode != 0
    assert "fresh_staged_receipt_staged_blob_mismatch=controlled-receipt.json" \
        in rejected.stdout
    assert_not_pass(root)
    assert git(root, "ls-files", "--stage", "--", local_receipt.name) == before


def bind_user_stage(root, original_receipt, temporary):
    user = root / "user-staged.txt"
    user.write_text("authenticated pre-existing staged content\n", encoding="utf-8")
    git(root, "add", "--", user.name)
    state = receipt_tools.post_stage_state(root)
    payload = deepcopy(json.loads(original_receipt.read_text())["payload"])
    payload["pre_stage_state"] = deepcopy(state)
    payload["post_stage_state"] = state
    receipt = {"payload": payload,
               "payload_sha256": sha256(canonical_json(payload)).hexdigest()}
    encoded = canonical_json(receipt)
    rebound = temporary / "receipt-with-user-stage.json"
    rebound.write_bytes(encoded)
    expected = next(item for item in state["index_entries"] if item["path"] == user.name)
    return rebound, sha256(encoded).hexdigest(), expected


def test_cli_receipt_bound_existing_user_stage_survives_finish(staged_repo, tmp_path):
    root, original_receipt, _old_digest = copy_staged_repo(staged_repo, tmp_path)
    rebound, digest, expected_entry = bind_user_stage(root, original_receipt, tmp_path)
    completed = finish(root, rebound, digest)
    assert completed.returncode == 0, completed.stdout + completed.stderr
    assert "final_staged_result=PASS" in completed.stdout.splitlines()
    assert document(root)["run_valid"] is True
    final_state = receipt_tools.post_stage_state(root)
    actual_entry = next(item for item in final_state["index_entries"] if item["path"] == "user-staged.txt")
    assert actual_entry == expected_entry
    assert (root / "user-staged.txt").read_text() == "authenticated pre-existing staged content\n"


def test_cli_receipt_bound_user_stage_mismatch_is_rejected(staged_repo, tmp_path):
    root, original_receipt, _old_digest = copy_staged_repo(staged_repo, tmp_path)
    rebound, digest, expected_entry = bind_user_stage(root, original_receipt, tmp_path)
    git(root, "update-index", "--chmod=+x", "--", "user-staged.txt")
    rejected = finish(root, rebound, digest)
    assert rejected.returncode != 0
    assert "fresh_staged_receipt_entry_mismatch=user-staged.txt" in rejected.stdout
    assert_not_pass(root)
    final_state = receipt_tools.post_stage_state(root)
    actual_entry = next(item for item in final_state["index_entries"] if item["path"] == "user-staged.txt")
    assert actual_entry != expected_entry and actual_entry["mode"] == "100755"


def test_cli_unrecorded_staged_path_fails_without_restoring_user_change(staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    user = root / "post-receipt-user-stage.txt"
    user.write_text("finish must neither accept nor restore this\n", encoding="utf-8")
    git(root, "add", "--", user.name)
    rejected = finish(root, receipt, digest)
    assert rejected.returncode != 0
    assert "fresh_staged_staged_undeclared=post-receipt-user-stage.txt" in rejected.stdout
    assert_not_pass(root)
    assert user.read_text() == "finish must neither accept nor restore this\n"
    assert user.name in git(root, "diff", "--cached", "--name-only")


def test_cli_unrecorded_untracked_path_is_rejected_and_preserved(staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    user = root / "post-receipt-untracked.txt"
    user.write_text("finish must not stage this\n", encoding="utf-8")
    rejected = finish(root, receipt, digest)
    assert rejected.returncode != 0
    assert "fresh_staged_untracked_undeclared=post-receipt-untracked.txt" in rejected.stdout
    assert_not_pass(root)
    assert user.read_text() == "finish must not stage this\n"
    assert invoke(("git", "ls-files", "--error-unmatch", "--", user.name), root).returncode != 0

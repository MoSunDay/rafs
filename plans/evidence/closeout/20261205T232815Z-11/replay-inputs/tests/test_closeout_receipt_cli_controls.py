#!/usr/bin/env python3
"""Focused receipt identity, public CLI, and launcher result controls."""
import json
from pathlib import Path
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_newrun as newrun

from test_closeout_e2e import (assert_not_pass, copy_staged_repo, invoke, ready_repo,
                               run_path, staged_repo)
from test_closeout_finish_review import rebound_output_entry, rebound_receipt


def checker_finish(root, receipt, digest, *extra):
    return invoke((sys.executable, run_path(root) / "tools/closeout_check.py",
                   "final", "--staged", *extra, "--receipt", receipt,
                   "--receipt-sha256", digest), root)


def assert_argument_failure(result, returncode):
    assert result.returncode == returncode, result.stdout + result.stderr
    assert result.stdout.splitlines() == [
        "error=fresh_final_receipt_arguments",
        "final_argument_result=FAIL",
    ]
    assert "final_staged_result=PASS" not in result.stdout + result.stderr
    assert "Traceback" not in result.stdout + result.stderr


def test_stale_only_run_output_identity_is_not_a_schema_failure(staged_repo, tmp_path):
    root, original, _old_digest = staged_repo
    payload = json.loads(original.read_text(encoding="utf-8"))["payload"]
    entry = next(item for item in payload["run_output_entries"]
                 if item["type"] == "file")
    receipt, digest = rebound_output_entry(
        original, tmp_path / "stale-only-identity.json", "file", "size",
        entry["size"] + 1, repair_identity=False)
    rejected = checker_finish(root, receipt, digest)
    assert rejected.returncode == 1, rejected.stdout + rejected.stderr
    lines = rejected.stdout.splitlines()
    assert "error=fresh_controlled_finish_failed=staged_receipt_run_output_identity_invalid" \
        in lines
    assert lines[-1] == "final_staged_result=FAIL"
    assert "final_staged_result=PASS" not in lines
    assert "schema" not in rejected.stdout
    assert "entry_" not in rejected.stdout
    assert "Traceback" not in rejected.stdout + rejected.stderr
    assert_not_pass(root)


@pytest.mark.parametrize("options", (
    ("--receipt", "first.json", "--receipt", "second.json",
     "--receipt-sha256", "0" * 64),
    ("--receipt", "receipt.json", "--receipt-sha256", "0" * 64,
     "--receipt-sha256", "1" * 64),
    ("--receipt", "receipt.json", "--receipt-sha256", "0" * 64, "--unknown"),
    ("--receipt", "receipt.json", "--stage-body", "--receipt-sha256", "0" * 64),
    ("--receipt", "receipt.json", "--receipt-sha256", "0" * 64, "--stage-body"),
))
def test_checker_receipt_cli_rejects_duplicates_unknown_and_misplaced_options(
        staged_repo, options):
    root, _receipt, _digest = staged_repo
    rejected = invoke((sys.executable, run_path(root) / "tools/closeout_check.py",
                       "final", "--staged", *options), root)
    assert_argument_failure(rejected, 1)
    assert_not_pass(root)


@pytest.mark.parametrize("options", (
    ("--receipt", "first.json", "--receipt", "second.json",
     "--receipt-sha256", "0" * 64),
    ("--receipt=first.json", "--receipt=second.json", "--receipt-sha256", "0" * 64),
    ("--receipt", "receipt.json", "--receipt-sha256", "0" * 64,
     "--receipt-sha256", "1" * 64),
    ("--receipt", "receipt.json", "--receipt-sha256", "0" * 64, "--unknown"),
    ("--receipt", "receipt.json", "--receipt-sha256", "0" * 64, "--stage-body"),
    ("--receipt", "receipt.json", "--receipt-sha256"),
))
def test_newrun_finish_cli_never_leaks_argparse_system_exit(tmp_path, options):
    command = (sys.executable, PROJECT / "tools/closeout_newrun.py", "finish-staged",
               "unused-run", "--root", str(tmp_path), *options)
    rejected = invoke(command, PROJECT)
    assert_argument_failure(rejected, 2)


@pytest.mark.parametrize("digest_options", (
    ("--receipt-sha", "0" * 64, "--receipt-sha256", "1" * 64),
    ("--receipt-sha256", "0" * 64, "--receipt-sha", "1" * 64),
    ("--receipt-sha", "0" * 64, "--receipt-sha", "1" * 64),
    ("--receipt-sha=" + "0" * 64, "--receipt-sha=" + "1" * 64),
))
def test_newrun_abbreviated_digest_duplicates_stop_before_downstream_processing(
        tmp_path, monkeypatch, capfd, digest_options):
    def unexpected_processing(*_args, **_kwargs):
        pytest.fail("abbreviated digest options reached downstream finish processing")

    for name in ("sealed_fds", "load_receipt", "create_execution_snapshot"):
        monkeypatch.setattr(newrun, name, unexpected_processing)
    monkeypatch.setattr(newrun.subprocess, "run", unexpected_processing)
    result = newrun.main((
        "finish-staged", str(tmp_path / "run"), "--root", str(tmp_path),
        "--receipt", "receipt.json", *digest_options))
    captured = capfd.readouterr()
    assert result == 2, captured.out + captured.err
    assert captured.out.splitlines() == [
        "error=fresh_final_receipt_arguments",
        "final_argument_result=FAIL",
    ]
    assert "final_staged_result=PASS" not in captured.out + captured.err
    assert "Traceback" not in captured.out + captured.err


@pytest.mark.parametrize("attached", (False, True))
def test_newrun_full_digest_option_remains_valid(tmp_path, monkeypatch, attached):
    digest = "0" * 64
    digest_options = (("--receipt-sha256=" + digest,) if attached
                      else ("--receipt-sha256", digest))
    calls = []
    monkeypatch.setattr(newrun, "sealed_fds", lambda *_args, **_kwargs: ())

    def ordinary_finish(*args):
        calls.append(args)
        return 0

    monkeypatch.setattr(newrun, "_ordinary_finish", ordinary_finish)
    result = newrun.main((
        "finish-staged", str(tmp_path / "run"), "--root", str(tmp_path),
        "--receipt", "receipt.json", *digest_options))
    assert result == 0
    assert [(call[3], call[4]) for call in calls] == [("receipt.json", digest)]


def test_integrated_nested_schema_fail_and_close_failure_preserve_checker_code(
        staged_repo, tmp_path, monkeypatch, capfd):
    root, original, _old_digest = copy_staged_repo(staged_repo, tmp_path)
    receipt, digest = rebound_receipt(
        original, tmp_path / "nested-schema-close-failure.json",
        ("manifest_before", "integrity"), None)
    real_close = newrun.close_execution_snapshot

    def close_after_snapshot(sealed):
        real_close(sealed)
        raise OSError("injected integrated close failure")

    monkeypatch.setattr(newrun, "close_execution_snapshot", close_after_snapshot)
    result = newrun.main(("finish-staged", str(run_path(root)), "--root", str(root),
                          "--receipt", str(receipt), "--receipt-sha256", digest))
    captured = capfd.readouterr()
    assert result == 1, captured.out + captured.err
    assert "staged_receipt_manifest_integrity_not_object" in captured.out
    assert captured.out.splitlines().count("final_staged_result=FAIL") == 1
    assert "final_staged_result=PASS" not in captured.out + captured.err
    assert "error=close_execution_snapshot_failed=injected integrated close failure" \
        in captured.err
    assert "Traceback" not in captured.out + captured.err
    assert_not_pass(root)

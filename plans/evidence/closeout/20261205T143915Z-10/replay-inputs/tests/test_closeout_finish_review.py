#!/usr/bin/env python3
"""Direct finish schema, lock-durability, and retention review controls."""
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import shutil
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_finish as finish_module
import closeout_finish_publication as publication
import closeout_fresh as fresh
import closeout_manifest as manifest_module
from closeout_runlib import canonical_json
from closeout_transaction import encoded

from test_closeout_e2e import (assert_not_pass, copy_staged_repo, document,
                               invoke, ready_repo, run_path, staged_repo)

DRIVER = PROJECT / "tests/finish_fault_driver.py"


def direct_finish(root, receipt, digest):
    return invoke((sys.executable, DRIVER, "--root", root, "--receipt", receipt,
                   "--digest", digest), root)


def rebound_receipt(original, destination, path, value):
    receipt = json.loads(original.read_text(encoding="utf-8"))
    payload = deepcopy(receipt["payload"])
    target = payload
    for key in path[:-1]:
        target = target[key]
    target[path[-1]] = value
    receipt["payload"] = payload
    receipt["payload_sha256"] = sha256(canonical_json(payload)).hexdigest()
    data = canonical_json(receipt)
    destination.write_bytes(data)
    return destination, sha256(data).hexdigest()


def rebound_output_entry(original, destination, kind, field, value, repair_identity=True):
    """Mutate one entry and rebuild every digest that authenticates the receipt."""
    receipt = json.loads(original.read_text(encoding="utf-8"))
    payload = deepcopy(receipt["payload"])
    entries = payload["run_output_entries"]
    position = next(index for index, entry in enumerate(entries)
                    if isinstance(entry, dict) and entry.get("type") == kind)
    if field is None:
        entries[position] = value
    else:
        entry = deepcopy(entries[position])
        entry[field] = value
        entries[position] = entry
    if repair_identity:
        payload["run_output_identity_sha256"] = sha256(canonical_json(entries)).hexdigest()
    else:
        assert payload["run_output_identity_sha256"] != sha256(canonical_json(entries)).hexdigest()
    receipt["payload"] = payload
    receipt["payload_sha256"] = sha256(canonical_json(payload)).hexdigest()
    data = canonical_json(receipt)
    destination.write_bytes(data)
    return destination, sha256(data).hexdigest()


@pytest.mark.parametrize("path,value,error", (
    (("post_stage_state",), None, "staged_receipt_post_stage_state_not_object"),
    (("pre_stage_state",), [], "staged_receipt_pre_stage_state_not_object"),
    (("post_stage_state", "staged_paths"), None, "staged_receipt_staged_paths_not_list"),
    (("manifest_before", "integrity"), None,
     "staged_receipt_manifest_integrity_not_object"),
))
def test_direct_finish_nested_receipt_types_fail_closed(
        staged_repo, tmp_path, path, value, error):
    root, original, _old_digest = copy_staged_repo(staged_repo, tmp_path)
    receipt, digest = rebound_receipt(
        original, tmp_path / ("bad-" + "-".join(path) + ".json"), path, value)
    rejected = direct_finish(root, receipt, digest)
    assert rejected.returncode != 0
    assert error in rejected.stdout + rejected.stderr
    assert "AttributeError" not in rejected.stdout + rejected.stderr
    assert_not_pass(root)


@pytest.mark.parametrize("kind,field,value,error", (
    ("file", None, None, "staged_receipt_run_output_entry_not_object"),
    ("file", "path", "", "staged_receipt_run_output_entry_path_invalid"),
    ("file", "path", 1, "staged_receipt_run_output_entry_path_invalid"),
    ("file", "type", "link", "staged_receipt_run_output_entry_type_invalid"),
    ("file", "extra", 0, "staged_receipt_run_output_entry_fields_invalid"),
    ("directory", "size", 0, "staged_receipt_run_output_entry_fields_invalid"),
    ("file", "mode", True, "staged_receipt_run_output_entry_mode_invalid"),
    ("file", "mode", -1, "staged_receipt_run_output_entry_mode_invalid"),
    ("directory", "mode", 0o10000, "staged_receipt_run_output_entry_mode_invalid"),
    ("file", "size", True, "staged_receipt_run_output_entry_size_invalid"),
    ("file", "size", -1, "staged_receipt_run_output_entry_size_invalid"),
    ("file", "sha256", "A" * 64, "staged_receipt_run_output_entry_sha256_invalid"),
    ("file", "sha256", "0" * 63, "staged_receipt_run_output_entry_sha256_invalid"),
))
def test_run_output_entry_schema_failures_are_controlled(
        staged_repo, tmp_path, kind, field, value, error):
    root, original, _old_digest = staged_repo
    receipt, digest = rebound_output_entry(
        original, tmp_path / "bad-run-output-entry.json", kind, field, value)
    rejected = invoke((sys.executable, run_path(root) / "tools/closeout_check.py",
                       "final", "--staged", "--receipt", receipt,
                       "--receipt-sha256", digest), root)
    assert rejected.returncode == 1, rejected.stdout + rejected.stderr
    lines = rejected.stdout.splitlines()
    assert f"error=fresh_controlled_finish_failed={error}" in lines
    assert lines[-1] == "final_staged_result=FAIL"
    assert "final_staged_result=PASS" not in lines
    assert "Traceback" not in rejected.stdout + rejected.stderr
    assert_not_pass(root)


@pytest.mark.parametrize("kind,field,value,error", (
    ("file", None, True, "staged_receipt_run_output_entry_not_object"),
    ("file", None, None, "staged_receipt_run_output_entry_not_object"),
    ("file", "mode", True, "staged_receipt_run_output_entry_mode_invalid"),
))
def test_stale_output_identity_never_hides_entry_schema_error(
        staged_repo, tmp_path, kind, field, value, error):
    root, original, _old_digest = staged_repo
    receipt, digest = rebound_output_entry(
        original, tmp_path / "stale-output-identity.json", kind, field, value,
        repair_identity=False)
    rejected = invoke((sys.executable, run_path(root) / "tools/closeout_check.py",
                       "final", "--staged", "--receipt", receipt,
                       "--receipt-sha256", digest), root)
    assert rejected.returncode == 1, rejected.stdout + rejected.stderr
    lines = rejected.stdout.splitlines()
    assert f"error=fresh_controlled_finish_failed={error}" in lines
    assert "staged_receipt_run_output_identity_invalid" not in lines
    assert lines[-1] == "final_staged_result=FAIL"
    assert "final_staged_result=PASS" not in lines
    assert "Traceback" not in rejected.stdout + rejected.stderr
    assert_not_pass(root)


@pytest.mark.parametrize("options", (
    ("--receipt",),
    ("--receipt-sha256",),
    ("--receipt", "receipt.json", "--receipt-sha256"),
    ("--receipt", "--unknown", "--receipt-sha256", "0" * 64),
    ("--receipt", "receipt.json", "--receipt-sha256", "--unknown"),
    ("--receipt", "--receipt-sha256", "value", "extra"),
))
def test_final_receipt_option_boundaries_fail_in_real_subprocess(
        staged_repo, options):
    root, _receipt, _digest = staged_repo
    rejected = invoke((sys.executable, run_path(root) / "tools/closeout_check.py",
                       "final", "--staged", *options), root)
    assert rejected.returncode == 1, rejected.stdout + rejected.stderr
    assert rejected.stdout.splitlines() == [
        "error=fresh_final_receipt_arguments",
        "final_argument_result=FAIL",
    ]
    assert "Traceback" not in rejected.stdout + rejected.stderr
    assert_not_pass(root)


@pytest.mark.parametrize("reverse", (False, True))
@pytest.mark.parametrize("stage_body", (False, True))
def test_final_receipt_either_option_order_reaches_receipt_authentication(
        staged_repo, tmp_path, reverse, stage_body):
    root, _receipt, _digest = staged_repo
    missing = tmp_path / "missing-receipt.json"
    receipt_options = ("--receipt", missing, "--receipt-sha256", "0" * 64)
    if reverse:
        receipt_options = ("--receipt-sha256", "0" * 64, "--receipt", missing)
    optional = ("--stage-body",) if stage_body else ()
    rejected = invoke((sys.executable, run_path(root) / "tools/closeout_check.py",
                       "final", "--staged", *optional, *receipt_options), root)
    assert rejected.returncode == 1, rejected.stdout + rejected.stderr
    assert "fresh_final_receipt_arguments" not in rejected.stdout
    assert "error=fresh_staged_receipt_invalid=" in rejected.stdout
    assert rejected.stdout.splitlines()[-1] == "final_staged_result=FAIL"
    assert "Traceback" not in rejected.stdout + rejected.stderr
    assert_not_pass(root)


def test_direct_sealed_checker_rejects_malformed_receipts_without_traceback(
        staged_repo, tmp_path):
    root, original, _old_digest = copy_staged_repo(staged_repo, tmp_path)
    malformed = [("array", canonical_json([]), "staged_receipt_format_mismatch"),
                 ("null", canonical_json(None), "staged_receipt_format_mismatch")]
    command_receipt, command_digest = rebound_receipt(
        original, tmp_path / "bad-command-inputs.json", ("command_inputs",), None)
    malformed.append(("command-inputs", command_receipt.read_bytes(),
                      "staged_receipt_command_inputs_not_list"))
    for name, data, error in malformed:
        receipt = tmp_path / f"direct-{name}.json"
        receipt.write_bytes(data)
        digest = command_digest if name == "command-inputs" else sha256(data).hexdigest()
        rejected = invoke((sys.executable, run_path(root) / "tools/closeout_check.py",
                           "final", "--staged", "--receipt", receipt,
                           "--receipt-sha256", digest), root)
        assert rejected.returncode == 1, rejected.stdout + rejected.stderr
        assert rejected.stdout.splitlines() == [
            f"error=fresh_staged_receipt_invalid={error}",
            "final_staged_result=FAIL",
        ]
        assert "Traceback" not in rejected.stdout + rejected.stderr
        assert_not_pass(root)


def current_claim(member, value):
    return {"state": "executed", "result": "pass", "run_valid": True,
            "current_evidence_valid": True, "stale": False, member: value}


def test_bound_receipt_rejects_non_object_binding_before_preparation(monkeypatch):
    monkeypatch.setattr(finish_module, "load_manifest",
                        lambda: current_claim("staged_receipt", None))

    def forbidden_preparation(*_arguments):
        raise AssertionError("receipt preparation must not dereference a null binding")

    monkeypatch.setattr(finish_module, "prepare_finish", forbidden_preparation)
    assert finish_module.bound_receipt_errors() == [
        "fresh_bound_receipt_invalid=fresh_manifest_staged_receipt_not_object"]


@pytest.mark.parametrize("member,value,error", (
    ("integrity", None, "fresh_manifest_integrity_not_object"),
    ("integrity", [], "fresh_manifest_integrity_not_object"),
    ("staged_receipt", None, "fresh_manifest_staged_receipt_not_object"),
    ("finish_binding", [], "fresh_manifest_finish_binding_not_object"),
    ("replay_base", None, "fresh_manifest_replay_base_not_object"),
))
def test_fresh_manifest_nested_types_return_structured_errors(
        monkeypatch, member, value, error):
    data = current_claim(member, value)
    data.update(artifact_refs=[], integrity=data.get("integrity", {}),
                replay_base=data.get("replay_base", {}))
    monkeypatch.setattr(fresh, "load_manifest", lambda: deepcopy(data))
    monkeypatch.setattr(fresh, "input_entries", lambda _manifest: {})
    monkeypatch.setattr(fresh, "index_paths", lambda: set())
    monkeypatch.setattr(manifest_module, "pass_finish_errors", lambda _manifest: [])
    errors = fresh.check_fresh_manifest()
    assert error in errors
    assert not any("AttributeError" in item for item in errors)


def test_starting_inputs_and_history_containers_fail_closed(monkeypatch):
    with pytest.raises(ValueError, match="fresh_starting_inputs_format_mismatch"):
        fresh.input_entries({"starting_inputs": None})
    monkeypatch.setattr(fresh, "load_manifest", lambda: {
        "history_baseline": None, "run_provenance": []})
    errors = fresh.history_errors()
    assert errors == ["fresh_history_baseline_invalid=fresh_history_baseline_not_object"]


def configure_lock_tree(tmp_path, monkeypatch):
    root = tmp_path / "root"
    directory = root / ".git/closeout-transactions/finish/transaction"
    directory.mkdir(parents=True)
    monkeypatch.setattr(publication, "ROOT", root)
    return root, directory


def journal_events(events):
    def record(_path, operation, phase, **_details):
        events.append(("journal", operation, phase))
    return record


def test_release_moves_lock_then_fsyncs_both_parents_before_cleanup_after(
        tmp_path, monkeypatch):
    root, directory = configure_lock_tree(tmp_path, monkeypatch)
    public = root / ".git/index.lock"
    token = b"owned-lock\n"
    public.write_bytes(token)
    events = []
    monkeypatch.setattr(publication, "append_journal", journal_events(events))
    monkeypatch.setattr(publication, "fsync_directory",
                        lambda path: events.append(("fsync", Path(path))))
    publication.release_final_index(directory, directory / "journal.jsonl", token)
    assert events == [
        ("journal", "index-lock-cleanup", "before"),
        ("fsync", root / ".git"),
        ("fsync", directory),
        ("journal", "index-lock-cleanup", "after"),
    ]
    assert not public.exists()
    assert len(list(directory.glob("released-index-lock-*"))) == 1


@pytest.mark.parametrize("failed_parent", ("source", "target"))
def test_release_fsync_failure_has_no_cleanup_after_and_retry_repeats_barriers(
        tmp_path, monkeypatch, failed_parent):
    root, directory = configure_lock_tree(tmp_path, monkeypatch)
    public = root / ".git/index.lock"
    token = b"owned-lock\n"
    public.write_bytes(token)
    events = []
    monkeypatch.setattr(publication, "append_journal", journal_events(events))
    failed = root / ".git" if failed_parent == "source" else directory

    def failing_fsync(path):
        events.append(("fsync", Path(path)))
        if Path(path) == failed:
            raise OSError("injected_" + failed_parent + "_fsync")

    monkeypatch.setattr(publication, "fsync_directory", failing_fsync)
    with pytest.raises(OSError, match="injected_"):
        publication.release_final_index(directory, directory / "journal.jsonl", token)
    assert ("journal", "index-lock-cleanup", "after") not in events
    assert not public.exists()

    events.clear()
    monkeypatch.setattr(publication, "fsync_directory",
                        lambda path: events.append(("fsync", Path(path))))
    publication.release_final_index(directory, directory / "journal.jsonl", token)
    assert events == [("fsync", root / ".git"), ("fsync", directory)]


def test_recovery_fsyncs_git_and_transaction_before_retained_journal(
        tmp_path, monkeypatch):
    root = tmp_path / "root"
    (root / ".git").mkdir(parents=True)
    monkeypatch.setattr(publication, "ROOT", root)
    external = tmp_path / "receipt.json"
    digest = "0" * 64
    directory = publication.finish_transaction_directory(external, digest)
    directory.mkdir()
    token = encoded({"format": "closeout-atomic-finish-lock-v1",
                     "transaction": directory.name})
    (directory / "index-lock.token").write_bytes(token)
    (root / ".git/index.lock").write_bytes(token)
    events = []
    monkeypatch.setattr(publication, "append_journal", journal_events(events))
    monkeypatch.setattr(publication, "fsync_directory",
                        lambda path: events.append(("fsync", Path(path))))
    publication.recover_final_index_lock(external, digest)
    assert events == [
        ("fsync", root / ".git"),
        ("fsync", directory),
        ("journal", "index-lock-recovery", "retained"),
    ]


def test_after_without_transaction_is_reentrant_without_retention_claim(
        staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    first = direct_finish(root, receipt, digest)
    assert first.returncode == 0, first.stdout + first.stderr
    assert "old_run_retained=true" in first.stdout
    base = root / ".git/closeout-transactions/finish"
    transactions = [path for path in base.iterdir() if path.is_dir()]
    assert len(transactions) == 1

    repeated = direct_finish(root, receipt, digest)
    assert repeated.returncode == 0, repeated.stdout + repeated.stderr
    assert "old_run_retained=true" in repeated.stdout
    shutil.rmtree(transactions[0])
    without_transaction = direct_finish(root, receipt, digest)
    assert without_transaction.returncode == 0, (
        without_transaction.stdout + without_transaction.stderr)
    assert "old_run_retained=false" in without_transaction.stdout
    assert "old_run_retained=true" not in without_transaction.stdout
    assert document(root)["run_valid"] is True

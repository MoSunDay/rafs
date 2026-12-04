#!/usr/bin/env python3
"""Fail-closed finish controls for authenticated execution identities."""
from copy import deepcopy
from hashlib import sha256
import json
import os
from pathlib import Path
import stat
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
from closeout_runlib import canonical_json, stage_execution_identities

from test_closeout_e2e import (assert_not_pass, copy_staged_repo, document,
                               finish, invoke, ready_repo, run_path, staged_repo)

FIELDS = ("requested_path", "realpath", "sha256", "size", "dev", "inode", "mode",
          "mtime_ns", "ctime_ns")
NAMES = ("python", "bash", "run_stage", "run_stage_helper", "git", "sha256sum")


def authentic_clone(staged, temporary):
    """Every control starts with a newly executed receipt, never a synthetic PASS."""
    root, receipt, digest = copy_staged_repo(staged, temporary)
    payload = json.loads(receipt.read_text(encoding="utf-8"))["payload"]
    assert payload["post_stage_status"] == "PASS" and payload["exit_code"] == 0
    return root, receipt, digest, payload


def rewrite_payload(source, destination, original, mutate):
    """Reauthenticate a deliberately malformed negative-control receipt."""
    payload = deepcopy(original)
    mutate(payload)
    receipt = {"payload": payload,
               "payload_sha256": sha256(canonical_json(payload)).hexdigest()}
    encoded = canonical_json(receipt)
    destination.write_bytes(encoded)
    return destination, sha256(encoded).hexdigest()


def rejected(root, receipt, digest, marker):
    result = finish(root, receipt, digest)
    assert result.returncode != 0, result.stdout + result.stderr
    assert marker in result.stdout
    assert_not_pass(root)


def direct_rejected(root, receipt, digest, marker):
    program = '''import sys
from pathlib import Path
root = Path(sys.argv[1]).resolve()
sys.path.insert(0, str(root / "tools"))
import closeout_finish as finish
try:
    finish.apply_controlled_finish(sys.argv[2], sys.argv[3])
except (OSError, RuntimeError, ValueError) as error:
    print(str(error))
    raise SystemExit(23)
raise SystemExit(0)
'''
    result = invoke((sys.executable, "-c", program, root, receipt, digest), root)
    assert result.returncode == 23, result.stdout + result.stderr
    assert marker in result.stdout
    assert_not_pass(root)


def test_genuine_receipt_replay_and_post_exchange_identities(staged_repo, tmp_path):
    root, receipt, digest, payload = authentic_clone(staged_repo, tmp_path)
    script = run_path(root) / "tools/run_stage.sh"
    expected = stage_execution_identities(script)
    assert payload["execution_identities"] == expected
    assert expected["python"]["requested_path"] == "/usr/bin/python3"
    assert expected["bash"]["requested_path"] == "/bin/bash"
    assert expected["git"]["requested_path"] == "/usr/bin/git"
    assert expected["sha256sum"]["requested_path"] == "/usr/bin/sha256sum"
    assert payload["command"] == ["/bin/bash", str(script), "stage"]
    completed = finish(root, receipt, digest)
    assert completed.returncode == 0, completed.stdout + completed.stderr
    assert document(root)["run_valid"] is True
    assert stage_execution_identities(script) == expected
    repeated = finish(root, receipt, digest)
    assert repeated.returncode == 0, repeated.stdout + repeated.stderr


@pytest.mark.parametrize("name", NAMES)
def test_each_required_identity_is_mandatory(staged_repo, tmp_path, name):
    root, source, _digest, payload = authentic_clone(staged_repo, tmp_path)
    def mutate(candidate):
        del candidate["execution_identities"][name]
    receipt, digest = rewrite_payload(source, tmp_path / "missing.json", payload, mutate)
    rejected(root, receipt, digest, "execution_identities_keys_invalid")


@pytest.mark.parametrize("field", FIELDS)
def test_every_identity_field_is_mandatory(staged_repo, tmp_path, field):
    root, source, _digest, payload = authentic_clone(staged_repo, tmp_path)
    name = ("python", "bash", "git", "sha256sum")[FIELDS.index(field) % 4]
    def mutate(candidate):
        del candidate["execution_identities"][name][field]
    receipt, digest = rewrite_payload(source, tmp_path / "field.json", payload, mutate)
    rejected(root, receipt, digest, "execution_identity_fields_invalid")


@pytest.mark.parametrize("mutation", ("format", "extra_identity", "extra_field", "wrong_type"))
def test_identity_schema_rejects_unknown_or_malformed_data(staged_repo, tmp_path, mutation):
    root, source, _digest, payload = authentic_clone(staged_repo, tmp_path)
    def mutate(candidate):
        identities = candidate["execution_identities"]
        if mutation == "format":
            identities["format"] = "closeout-execution-identities-v3"
        elif mutation == "extra_identity":
            identities["shell"] = deepcopy(identities["bash"])
        elif mutation == "extra_field":
            identities["git"]["ctime"] = 0
        else:
            identities["python"]["inode"] = True
    receipt, digest = rewrite_payload(source, tmp_path / "schema.json", payload, mutate)
    rejected(root, receipt, digest, "execution_identit")


@pytest.mark.parametrize("name,field", (
    ("python", "sha256"), ("run_stage", "sha256"),
    ("bash", "requested_path"), ("git", "realpath"),
    ("python", "inode"), ("run_stage", "dev"), ("run_stage_helper", "sha256"),
    ("bash", "mode"), ("git", "size"), ("run_stage_helper", "mode"),
    ("sha256sum", "sha256"), ("python", "ctime_ns"), ("git", "mtime_ns"),
))
def test_identity_content_path_and_metadata_tampering_fails(
        staged_repo, tmp_path, name, field):
    root, source, _digest, payload = authentic_clone(staged_repo, tmp_path)
    def mutate(candidate):
        identity = candidate["execution_identities"][name]
        if field == "sha256":
            identity[field] = "0" * 64
        elif field == "requested_path":
            identity[field] = "/usr/bin/not-the-requested-bash"
        elif field == "realpath":
            identity[field] = "/usr/bin/not-the-real-git"
        elif field == "mode":
            identity[field] ^= stat.S_IXOTH
        else:
            identity[field] += 1
    receipt, digest = rewrite_payload(source, tmp_path / "tampered.json", payload, mutate)
    rejected(root, receipt, digest, "execution_identities_mismatch")


@pytest.mark.parametrize("position,value", (
    (0, "/usr/bin/bash"), (2, "verify"),
))
def test_command_must_use_canonical_bash_and_stage(staged_repo, tmp_path, position, value):
    root, source, _digest, payload = authentic_clone(staged_repo, tmp_path)
    def mutate(candidate):
        candidate["command"][position] = value
        candidate["command_sha256"] = sha256(canonical_json(candidate["command"])).hexdigest()
    receipt, digest = rewrite_payload(source, tmp_path / "command.json", payload, mutate)
    rejected(root, receipt, digest, "command_identity_mismatch")


def test_command_digest_and_current_script_path_are_authenticated(staged_repo, tmp_path):
    root, source, _digest, payload = authentic_clone(staged_repo, tmp_path)
    def mutate(candidate):
        candidate["command"][1] += ".old"
        candidate["command_sha256"] = sha256(canonical_json(candidate["command"])).hexdigest()
    receipt, digest = rewrite_payload(source, tmp_path / "path.json", payload, mutate)
    rejected(root, receipt, digest, "command_identity_mismatch")


@pytest.mark.parametrize("name", NAMES)
def test_system_identity_change_after_execution_fails_closed(
        staged_repo, tmp_path, name):
    root, receipt, digest, _payload = authentic_clone(staged_repo, tmp_path)
    program = '''import json, sys
from pathlib import Path
root = Path(sys.argv[1]).resolve()
sys.path.insert(0, str(root / "tools"))
import closeout_finish as finish
real = finish.stage_execution_identities
name = sys.argv[4]
def changed(script):
    identities = real(script)
    identities[name]["sha256"] = "0" * 64
    return identities
finish.stage_execution_identities = changed
try:
    finish.apply_controlled_finish(sys.argv[2], sys.argv[3])
except RuntimeError as error:
    print(str(error))
    raise SystemExit(23)
raise SystemExit(0)
'''
    result = invoke((sys.executable, "-c", program, root, receipt, digest, name), root)
    assert result.returncode == 23, result.stdout + result.stderr
    assert "execution_identities_mismatch" in result.stdout
    assert_not_pass(root)


def test_real_run_stage_content_and_mode_changes(staged_repo, tmp_path):
    root, receipt, digest, payload = authentic_clone(staged_repo, tmp_path)
    script = run_path(root) / "tools/run_stage.sh"
    original = script.read_bytes()
    original_mode = stat.S_IMODE(script.stat().st_mode)
    script.write_bytes(original + b"\n# post-receipt mutation\n")
    direct_rejected(root, receipt, digest, "execution_identities_mismatch")
    script.write_bytes(original)
    script.chmod(original_mode ^ stat.S_IXOTH)
    rejected(root, receipt, digest, "execution_identities_mismatch")
    script.chmod(original_mode)
    completed = finish(root, receipt, digest)
    assert completed.returncode == 0, completed.stdout + completed.stderr
    assert stage_execution_identities(script) == payload["execution_identities"]


def test_real_helper_content_mode_and_missing_changes_fail_finish(staged_repo, tmp_path):
    root, receipt, digest, payload = authentic_clone(staged_repo, tmp_path)
    helper = run_path(root) / "tools/_run_stage_actions.sh"
    original = helper.read_bytes()
    original_mode = stat.S_IMODE(helper.stat().st_mode)
    assert payload["execution_identities"]["run_stage_helper"]["sha256"] == sha256(original).hexdigest()
    helper.write_bytes(original + b"\n# post-receipt helper mutation\n")
    direct_rejected(root, receipt, digest, "execution_identities_mismatch")
    helper.write_bytes(original)
    helper.chmod(original_mode ^ stat.S_IXOTH)
    changed_mode = finish(root, receipt, digest)
    assert changed_mode.returncode != 0
    assert_not_pass(root)
    helper.chmod(original_mode)
    backup = tmp_path / "missing-helper-backup"
    os.replace(helper, backup)
    missing = finish(root, receipt, digest)
    assert missing.returncode != 0
    assert_not_pass(root)
    os.replace(backup, helper)
    completed = finish(root, receipt, digest)
    assert completed.returncode == 0, completed.stdout + completed.stderr


@pytest.mark.parametrize("mutation", ("missing", "digest", "seals", "proc_path"))
def test_sealed_helper_is_independently_bound(staged_repo, tmp_path, mutation):
    root, source, _digest, payload = authentic_clone(staged_repo, tmp_path)
    def mutate(candidate):
        sealed = candidate["sealed_execution"]
        if mutation == "missing":
            del sealed["helper"]
        elif mutation == "digest":
            sealed["helper"]["sha256"] = "0" * 64
        elif mutation == "seals":
            sealed["helper"]["seals"] = sealed["helper"]["seals"][:-1]
        else:
            sealed["helper"]["proc_path"] = sealed["proc_path"]
    receipt, digest = rewrite_payload(source, tmp_path / f"sealed-helper-{mutation}.json",
                                      payload, mutate)
    rejected(root, receipt, digest,
             "sealed_execution_fields_invalid" if mutation == "missing" else "sealed_helper")


@pytest.mark.parametrize("mutation,marker", (
    ("missing", "sealed_execution_fields_invalid"),
    ("format", "sealed_execution_format_invalid"),
    ("digest", "sealed_execution_source_mismatch"),
    ("seals", "sealed_execution_seals_invalid"),
    ("proc_path", "sealed_execution_command_mismatch"),
))
def test_sealed_execution_is_bound_to_source_and_command(
        staged_repo, tmp_path, mutation, marker):
    root, source, _digest, payload = authentic_clone(staged_repo, tmp_path)
    def mutate(candidate):
        sealed = candidate.get("sealed_execution")
        if mutation == "missing":
            del candidate["sealed_execution"]
        elif mutation == "format":
            sealed["format"] = "closeout-sealed-run-stage-execution-v2"
        elif mutation == "digest":
            sealed["sha256"] = "0" * 64
        elif mutation == "seals":
            sealed["seals"] = sealed["seals"][:-1]
        else:
            sealed["proc_path"] = str(run_path(root) / "tools/run_stage.sh")
    receipt, digest = rewrite_payload(source, tmp_path / f"sealed-{mutation}.json",
                                      payload, mutate)
    rejected(root, receipt, digest, marker)

#!/usr/bin/env python3
"""WP-04 public-input and primary-exception regressions in disposable trees."""
import ast
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from unittest import mock

import pytest

sys.dont_write_bytecode = True
PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))

import _closeout_zip as zip_tools
import closeout_attempt_store as attempt_store
import closeout_config as config
import closeout_execution_snapshot as snapshot
import closeout_runlib as runlib
import closeout_transaction as transaction
from closeout_check import cli as checker_cli

RUN_ID = "20261201T000000Z-04"
MALFORMED_MANIFESTS = (
    b"null\n",
    b"[]\n",
    b"{}\n",
    b'{"schema_version":',
    b"[" * 1100 + b"]" * 1100,
    (b'{"schema_version":"closeout-fresh-run-v2",'
     b'"artifact_refs":"not-a-list","starting_inputs":[]}'),
)


def _installed_tree(tmp_path, manifest=None):
    root = tmp_path / "repo"
    run = root / "plans/evidence/closeout" / RUN_ID
    tools = run / "tools"
    shutil.copytree(PROJECT / "tools", tools,
                    ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
    if manifest is not None:
        (run / "manifest.json").write_bytes(manifest)
    return root, run, tools


def _valid_manifest():
    return json.dumps({
        "schema_version": "closeout-fresh-run-v2",
        "artifact_refs": ["manifest.json"],
        "starting_inputs": {"files": []},
        "state": "initialized",
        "result": "not_run",
        "run_valid": False,
        "current_evidence_valid": False,
    }).encode("ascii") + b"\n"


def _public(root, tools, script, *arguments):
    environment = {"PATH": "/usr/bin:/bin", "LC_ALL": "C.UTF-8",
                   "PYTHONDONTWRITEBYTECODE": "1"}
    return subprocess.run((str(tools / "closeout_launcher.sh"),
                           str(tools / script), *arguments), cwd=root, env=environment,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, timeout=20, check=False)


def _assert_public_failure(result, label):
    output = result.stdout + result.stderr
    assert result.returncode != 0, output
    assert f"{label}=FAIL" in output, output
    assert "Traceback" not in output, output
    assert re.search(r"(?m)^[a-z][a-z0-9_]*=PASS$", output) is None, output


def _assert_secondary(primary, secondary, operation):
    notes = getattr(primary, "__notes__", [])
    assert any(operation in note and repr(secondary) in note for note in notes), notes


@pytest.mark.parametrize("manifest", MALFORMED_MANIFESTS)
def test_launcher_turns_malformed_manifest_imports_into_structured_failures(
        tmp_path, manifest):
    root, _run, tools = _installed_tree(tmp_path, manifest)
    result = _public(root, tools, "closeout_config.py", "fresh-run")
    _assert_public_failure(result, "fresh_run_result")


def test_launcher_rejects_missing_and_unknown_checker_modes(tmp_path):
    root, _run, tools = _installed_tree(tmp_path, _valid_manifest())
    for arguments in ((), ("not-a-checker-mode",)):
        result = _public(root, tools, "closeout_check.py", *arguments)
        _assert_public_failure(result, "closeout_result")


@pytest.mark.parametrize("arguments", (None, {}, [None], ["verify\0"], [b"verify"]))
def test_checker_cli_rejects_non_string_public_containers(arguments):
    assert checker_cli(arguments) == 2


def test_launcher_rejects_truncated_attempt_header_without_traceback(tmp_path):
    root, run, tools = _installed_tree(tmp_path, _valid_manifest())
    raw = run / "raw/01-environment.txt"
    raw.parent.mkdir()
    raw.write_bytes(b"attempt=1\nstage=environment\nstarted_at_utc=")
    result = _public(root, tools, "closeout_check.py", "gate",
                     "raw/01-environment.txt")
    _assert_public_failure(result, "gate_result")
    assert json.loads((run / "manifest.json").read_text())["result"] == "not_run"


def _make_sealed(run):
    tools = run / "tools"
    identities = runlib.stage_execution_identities(tools / "run_stage.sh")
    sealed = snapshot.create_execution_snapshot(
        tools / "run_stage.sh", identities["run_stage"],
        identities["run_stage_helper"])
    environment = snapshot.launch_environment(runlib.public_environment(), sealed, run)
    return sealed, environment


def _run_sealed(root, run, environment, script, descriptors):
    command = runlib.python_command(run / "tools" / script, environment=environment)
    return subprocess.run(command, cwd=root, env=environment, pass_fds=descriptors,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, timeout=20, check=False)


@pytest.mark.parametrize("damage", ("missing-fd", "bad-zip"))
def test_sealed_fd_and_zip_failures_are_bounded_and_have_no_traceback(tmp_path, damage):
    root, run, _tools = _installed_tree(tmp_path)
    sealed, environment = _make_sealed(run)
    replacement = None
    try:
        descriptors = snapshot.snapshot_fds(sealed)
        if damage == "missing-fd":
            environment["CLOSEOUT_RUN_STAGE_ZIP_FD"] = "99999"
        else:
            replacement = snapshot._create_component(
                b"not a ZIP archive", zip_tools.ZIP_MEMFD_NAME)
            environment["CLOSEOUT_RUN_STAGE_ZIP_FD"] = str(replacement["fd"])
            environment["CLOSEOUT_RUN_STAGE_ZIP_SHA256"] = replacement["record"]["sha256"]
            descriptors = (descriptors[0], descriptors[1], replacement["fd"])
        result = _run_sealed(root, run, environment, "closeout_check.py", descriptors)
        output = result.stdout + result.stderr
        assert result.returncode == 2, output
        assert "fatal=sealed_python_bootstrap_failed=" in output, output
        assert "closeout_result=FAIL" in output, output
        assert "Traceback" not in output, output
        assert max(map(len, output.splitlines()), default=0) <= 600, output
    finally:
        if replacement is not None:
            os.close(replacement["fd"])
        snapshot.close_execution_snapshot(sealed)


def test_partial_sealed_context_emits_structured_failure(tmp_path):
    root, run, tools = _installed_tree(tmp_path)
    environment = runlib.public_environment()
    environment["CLOSEOUT_RUN_STAGE_ZIP_FD"] = "99999"
    result = subprocess.run(("/bin/bash", str(tools / "run_stage.sh"), "not-a-stage"),
                            cwd=root, env=environment, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, text=True, timeout=20, check=False)
    _assert_public_failure(result, "closeout_result")
    assert "controlled_run_stage_origin_required" in result.stderr


@pytest.mark.parametrize("damage", ("missing-fd", "bad-zip"))
def test_real_sealed_run_stage_has_no_verifier_or_bootstrap_traceback(tmp_path, damage):
    root, run, _tools = _installed_tree(tmp_path)
    sealed, environment = _make_sealed(run)
    replacement = None
    try:
        descriptors = snapshot.snapshot_fds(sealed)
        if damage == "missing-fd":
            environment["CLOSEOUT_RUN_STAGE_ZIP_FD"] = "99999"
        else:
            replacement = snapshot._create_component(
                b"not a ZIP archive", zip_tools.ZIP_MEMFD_NAME)
            environment["CLOSEOUT_RUN_STAGE_ZIP_FD"] = str(replacement["fd"])
            environment["CLOSEOUT_RUN_STAGE_ZIP_SHA256"] = replacement["record"]["sha256"]
            descriptors = (descriptors[0], descriptors[1], replacement["fd"])
        result = subprocess.run(snapshot.launch_command(sealed, "not-a-stage"), cwd=root,
                                env=environment, pass_fds=descriptors,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                text=True, timeout=20, check=False)
        output = result.stdout + result.stderr
        assert result.returncode == 2, output
        assert "closeout_result=FAIL" in output, output
        assert "Traceback" not in output, output
        assert max(map(len, output.splitlines()), default=0) <= 600, output
    finally:
        if replacement is not None:
            os.close(replacement["fd"])
        snapshot.close_execution_snapshot(sealed)


@pytest.mark.parametrize("status", (0, 23))
def test_sealed_runner_preserves_checker_system_exit(tmp_path, status):
    root, run, tools = _installed_tree(tmp_path)
    (tools / "closeout_probe.py").write_text(
        f"raise SystemExit({status})\n", encoding="ascii")
    sealed, environment = _make_sealed(run)
    try:
        result = _run_sealed(root, run, environment, "closeout_probe.py",
                             snapshot.snapshot_fds(sealed))
        assert result.returncode == status, result.stdout + result.stderr
        assert "sealed_python_bootstrap_failed" not in result.stderr
        assert "Traceback" not in result.stdout + result.stderr
    finally:
        snapshot.close_execution_snapshot(sealed)


def test_shell_and_archive_sealed_bootstraps_remain_identical():
    shell = (PROJECT / "tools/run_stage.sh").read_text(encoding="ascii")
    match = re.search(r"SEALED_PYTHON_RUNNER='(.*?)'\nCONTROLLED_FD", shell, re.S)
    assert match is not None
    assert match.group(1) == zip_tools.ZIP_PYTHON_RUNNER
    compile(match.group(1), "<shell-sealed-bootstrap>", "exec")


def test_raw_log_fsync_failure_survives_close_failure(tmp_path, monkeypatch):
    path = tmp_path / "raw.log"
    path.write_bytes(b"")
    descriptor = os.open(path, os.O_WRONLY | os.O_APPEND)
    api = mock.Mock()
    api.raw_path.return_value = path
    api.open_append.return_value = descriptor
    primary = OSError("injected raw fsync failure")
    secondary = OSError("injected raw close failure")
    real_close = attempt_store.os.close

    def close_fd(number):
        real_close(number)
        if number == descriptor:
            raise secondary

    monkeypatch.setattr(attempt_store.os, "fsync", mock.Mock(side_effect=primary))
    monkeypatch.setattr(attempt_store.os, "close", close_fd)
    with pytest.raises(OSError) as raised:
        attempt_store.append_attempt("environment", b"record\n", _api=api)
    assert raised.value is primary
    _assert_secondary(primary, secondary, "raw_log_append_close")


def test_atomic_primary_failure_survives_failure_journal_failure(tmp_path, monkeypatch):
    root = tmp_path / "repo"
    (root / ".git").mkdir(parents=True)
    primary = OSError("injected atomic write failure")
    secondary = RuntimeError("injected failure journal error")
    monkeypatch.setattr(transaction, "fsync_directory", lambda _path: None)
    monkeypatch.setattr(transaction, "durable_create", mock.Mock(side_effect=primary))
    monkeypatch.setattr(transaction, "append_journal", mock.Mock(side_effect=secondary))
    with pytest.raises(OSError) as raised:
        transaction.atomic_replace(root, root / "manifest.json", b"{}\n")
    assert raised.value is primary
    _assert_secondary(primary, secondary, "transaction_failure_journal")


def test_config_read_failure_survives_close_failure(tmp_path, monkeypatch):
    path = tmp_path / "input.json"
    path.write_bytes(b"{}")
    primary = OSError("injected config fstat failure")
    secondary = OSError("injected config close failure")
    real_close = config.os.close

    def close_fd(number):
        real_close(number)
        raise secondary

    monkeypatch.setattr(config.os, "fstat", mock.Mock(side_effect=primary))
    monkeypatch.setattr(config.os, "close", close_fd)
    with pytest.raises(OSError) as raised:
        config.read_regular(path)
    assert raised.value is primary
    _assert_secondary(primary, secondary, "config_read_close")

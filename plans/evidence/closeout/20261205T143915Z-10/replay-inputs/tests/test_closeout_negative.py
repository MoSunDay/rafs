#!/usr/bin/env python3
"""Regression tests for isolated closeout negative controls."""
import json
from pathlib import Path
import subprocess
import sys
from unittest import mock

import pytest

sys.dont_write_bytecode = True
PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))

import closeout_negative as negative
import closeout_runlib as runlib


def rejected_missing_receipt(arguments):
    missing = negative.ROOT / ".closeout-missing-receipt.json"
    return subprocess.CompletedProcess(
        arguments, 1,
        stdout=(f"error=fresh_staged_receipt_invalid=[Errno 2] "
                f"No such file or directory: '{missing}'\n"
                "final_staged_result=FAIL\n").encode("utf-8"))


def generic_failure(arguments):
    return subprocess.CompletedProcess(
        arguments, 1, stdout=b"final_staged_result=FAIL\n")


def enable_control(monkeypatch):
    monkeypatch.setattr(negative, "FRESH_RUN", True)
    monkeypatch.setattr(negative, "run_control", rejected_missing_receipt)


def test_generic_fail_stub_cannot_pass_missing_receipt_control(monkeypatch, capsys):
    enable_control(monkeypatch)
    monkeypatch.setattr(negative, "run_control", generic_failure)
    monkeypatch.setattr(negative, "history_control", lambda: True)

    assert negative.negative_controls() == 1
    assert capsys.readouterr().out == (
        "negative_control_missing_receipt=FAIL\n"
        "negative_control_history=PASS\n"
        "negative_control_harness_result=FAIL\n")


def test_empty_history_baseline_is_not_a_vacuous_pass(monkeypatch, capsys):
    enable_control(monkeypatch)
    monkeypatch.setattr(runlib, "history_baseline", lambda *args: {
        "format": runlib.HISTORY_FORMAT, "runs": []})

    assert negative.negative_controls() == 1
    assert capsys.readouterr().out == (
        "negative_control_missing_receipt=PASS\n"
        "negative_control_history=FAIL\n"
        "negative_control_harness_result=FAIL\n")


def test_synthetic_history_mutations_drive_real_reconciliation(monkeypatch, capsys):
    enable_control(monkeypatch)
    reconcile = runlib.reconcile_history
    observed = []

    def recording_reconcile(baseline, history):
        errors = reconcile(baseline, history)
        observed.append((baseline, Path(history), errors))
        return errors

    monkeypatch.setattr(runlib, "reconcile_history", recording_reconcile)
    assert negative.negative_controls() == 42
    assert capsys.readouterr().out == (
        "negative_control_missing_receipt=PASS\n"
        "negative_control_history=PASS\n"
        "negative_control_harness_result=PASS\n")

    assert [history.name for _, history, _ in observed] == [
        "pristine", "mutated-add", "mutated-modify", "mutated-delete", "mutated-mode"]
    assert observed[0][2] == []
    assert len(observed[0][0]["runs"]) == 1
    assert observed[0][0]["runs"][0]["run_id"] == negative.SYNTHETIC_RUN_ID
    for _, _, errors in observed[1:]:
        assert any(error.startswith(
            f"history_entries_changed={negative.SYNTHETIC_RUN_ID}") for error in errors)
    assert not observed[0][1].parent.exists()


def test_undetected_synthetic_mutation_is_a_nonzero_failure(monkeypatch, capsys):
    enable_control(monkeypatch)
    monkeypatch.setattr(runlib, "reconcile_history", lambda *args: [])

    assert negative.negative_controls() == 1
    assert capsys.readouterr().out == (
        "negative_control_missing_receipt=PASS\n"
        "negative_control_history=FAIL\n"
        "negative_control_harness_result=FAIL\n")


def python_minor(interpreter):
    completed = subprocess.run(
        (interpreter, "-I", "-c",
         "import sys; print(str(sys.version_info[0]) + '.' + str(sys.version_info[1]))"),
        env=runlib.public_environment(), stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, check=True, text=True)
    return completed.stdout.strip()


def test_nonsealed_control_ignores_hostile_user_site(tmp_path, monkeypatch):
    root, run = tmp_path / "repo", tmp_path / "repo/run"
    tools = run / "tools"
    tools.mkdir(parents=True)
    (tools / "sibling.py").write_text("origin = 'controlled'\n", encoding="utf-8")
    (tools / "closeout_check.py").write_text(
        "import json, sibling, sys\n"
        "print(json.dumps({'origin': sibling.origin, "
        "'isolated': sys.flags.isolated, 'no_user_site': sys.flags.no_user_site, "
        "'no_bytecode': sys.dont_write_bytecode}))\n", encoding="utf-8")
    marker = tmp_path / "usercustomize-executed"
    userbase = tmp_path / "userbase"
    injection = (
        "from pathlib import Path\n"
        f"Path({str(marker)!r}).write_text('injected', encoding='utf-8')\n"
        "print('negative_control_harness_result=PASS')\n")
    interpreters = {sys.executable, runlib.trusted_executable("python3")}
    for interpreter in interpreters:
        site_packages = userbase / (
            "lib/python" + python_minor(interpreter) + "/site-packages")
        site_packages.mkdir(parents=True, exist_ok=True)
        (site_packages / "usercustomize.py").write_text(injection, encoding="utf-8")

    monkeypatch.setattr(negative, "ROOT", root)
    monkeypatch.setattr(negative, "RUN", run)
    monkeypatch.setattr(negative, "sealed_context", lambda _environment: None)
    real_run = subprocess.run
    observed = {}

    def hostile_run(command, **kwargs):
        observed["command"] = command
        observed["environment"] = dict(kwargs["env"])
        kwargs["env"] = dict(kwargs["env"], PYTHONUSERBASE=str(userbase))
        return real_run(command, **kwargs)

    monkeypatch.setattr(negative.subprocess, "run", hostile_run)
    completed = negative.run_control(("probe",))
    assert completed.returncode == 0, completed.stdout
    assert json.loads(completed.stdout) == {
        "origin": "controlled", "isolated": 1,
        "no_user_site": 1, "no_bytecode": 1}
    assert observed["environment"]["PYTHONNOUSERSITE"] == "1"
    assert "PYTHONUSERBASE" not in observed["environment"]
    assert "PYTHONPATH" not in observed["environment"]
    assert "-I" in observed["command"]
    assert not marker.exists()


def test_broken_exception_repr_and_stderr_cannot_pseudo_pass(monkeypatch, capsys):
    monkeypatch.setattr(negative, "FRESH_RUN", True)
    primary = subprocess.SubprocessError("injected control failure")
    native_repr = type(primary).__repr__
    repr_calls = []

    def broken_repr(error):
        if error is primary:
            repr_calls.append(error)
            raise BaseException("injected exception repr failure")
        return native_repr(error)

    def fail_controls():
        raise primary

    monkeypatch.setattr(type(primary), "__repr__", broken_repr)
    monkeypatch.setattr(negative, "fresh_controls", fail_controls)
    stderr = mock.Mock()
    stderr.write.side_effect = OSError("injected stderr failure")
    monkeypatch.setattr(negative.sys, "stderr", stderr)

    assert negative.negative_controls() == 1
    assert repr_calls == [primary]
    assert capsys.readouterr().out == "negative_control_harness_result=FAIL\n"


def test_exception_diagnostic_cannot_inject_a_success_line(monkeypatch, capsys):
    monkeypatch.setattr(negative, "FRESH_RUN", True)
    primary = subprocess.SubprocessError("injected multiline diagnostic")
    native_repr = type(primary).__repr__

    def multiline_repr(error):
        if error is primary:
            return "diagnostic\nnegative_control_harness_result=PASS"
        return native_repr(error)

    def fail_controls():
        raise primary

    monkeypatch.setattr(type(primary), "__repr__", multiline_repr)
    monkeypatch.setattr(negative, "fresh_controls", fail_controls)
    assert negative.negative_controls() == 1
    captured = capsys.readouterr()
    assert captured.out == "negative_control_harness_result=FAIL\n"
    assert captured.err == (
        "negative_control_exception=diagnostic\\n"
        "negative_control_harness_result=PASS\n")
    assert "negative_control_harness_result=PASS" not in captured.err.splitlines()


def test_non_boolean_control_result_cannot_pass(monkeypatch, capsys):
    monkeypatch.setattr(negative, "FRESH_RUN", True)
    monkeypatch.setattr(negative, "fresh_controls", lambda: "PASS")
    assert negative.negative_controls() == 1
    assert capsys.readouterr().out == "negative_control_harness_result=FAIL\n"


def test_stderr_failure_does_not_replace_active_execution_exception(monkeypatch):
    primary = subprocess.SubprocessError("injected execution failure")
    stderr = mock.Mock()
    stderr.write.side_effect = OSError("injected stderr failure")
    monkeypatch.setattr(negative.sys, "stderr", stderr)

    with pytest.raises(subprocess.SubprocessError) as raised:
        try:
            raise primary
        except subprocess.SubprocessError:
            negative.report_control_exception(primary)
            raise
    assert raised.value is primary

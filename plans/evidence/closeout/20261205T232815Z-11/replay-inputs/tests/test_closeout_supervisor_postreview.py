"""Post-review supervisor diagnostics, retry bounds, and harness cleanup."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import traceback

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_process_supervisor as common
import closeout_stage_supervisor as stage
import test_closeout_supervisor_ownership as ownership


def _rendered(error):
    return "".join(traceback.format_exception(
        type(error), error, error.__traceback__))


def _chained_text(error):
    values = []
    seen = set()
    while error is not None and id(error) not in seen:
        seen.add(id(error))
        values.extend((repr(error), *getattr(error, "__notes__", ())))
        error = error.__cause__ or error.__context__
    return "\n".join(values)


def _assert_original_and_cleanup(raised, original, cleanup, operation_calls):
    assert raised.value.__cause__ is cleanup
    assert operation_calls == 1
    assert any(repr(original) in note for note in raised.value.__notes__)
    for text in (_rendered(raised.value), _chained_text(raised.value)):
        assert str(original) in text
        assert str(cleanup) in text


def _fake_prebind(state, pid, *_args, **_kwargs):
    return {**state, "numeric_pid": pid, "pidfd": os.open(os.devnull, os.O_RDONLY),
            "diagnostic_identity": ("fake", pid), "pidfd_prebound": True,
            "raw_pid_wait_allowed": True}


def _outer_state(pid=321):
    state = common.pidfd_wait.initial_outer_state()
    state.update({"numeric_pid": pid, "pidfd": 99,
                  "pidfd_prebound": True, "raw_pid_wait_allowed": True})
    return state


def test_body_abort_cleanup_rendering_preserves_one_shot_operation_fault(
        monkeypatch, tmp_path):
    original = LookupError("distinct-body-operation-fault")
    cleanup = OSError("distinct-body-cleanup-fault")
    operation_calls = []
    backup_calls = []

    def fail_operation_once(*_args):
        operation_calls.append(1)
        if len(operation_calls) == 1:
            raise original
        raise AssertionError("body operation fault was not one-shot")

    monkeypatch.setattr(common.pidfd_wait, "prebind_outer", _fake_prebind)
    monkeypatch.setattr(common.os, "fork", lambda: 321)
    monkeypatch.setattr(common, "_wait_outer_until", fail_operation_once)
    monkeypatch.setattr(common, "_reap_outer",
                        lambda _pid: (_ for _ in ()).throw(cleanup))
    monkeypatch.setattr(common, "_backup_reap_outer",
                        lambda state: backup_calls.append(state["numeric_pid"]))
    with tempfile.TemporaryFile() as captured:
        with pytest.raises(RuntimeError, match="run_body_helper_cleanup_failed") as raised:
            common.run_supervised(("/bin/true",), tmp_path, 1, {}, captured.fileno())
    _assert_original_and_cleanup(raised, original, cleanup, len(operation_calls))
    assert backup_calls == [321]


def test_stage_abort_cleanup_rendering_preserves_one_shot_operation_fault(
        monkeypatch, tmp_path):
    original = LookupError("distinct-stage-operation-fault")
    cleanup = OSError("distinct-stage-cleanup-fault")
    operation_calls = []
    backup_calls = []

    def fail_operation_once(*_args, **_kwargs):
        operation_calls.append(1)
        if len(operation_calls) == 1:
            raise original
        raise AssertionError("stage operation fault was not one-shot")

    monkeypatch.setattr(common.pidfd_wait, "prebind_outer", _fake_prebind)
    monkeypatch.setattr(stage.os, "fork", lambda: 321)
    monkeypatch.setattr(stage, "_collect", fail_operation_once)
    monkeypatch.setattr(common, "_reap_outer",
                        lambda _pid: (_ for _ in ()).throw(cleanup))
    monkeypatch.setattr(common, "_backup_reap_outer",
                        lambda state: backup_calls.append(state["numeric_pid"]))
    with pytest.raises(RuntimeError, match="stage_supervisor_helper_cleanup_failed") as raised:
        stage.run_stage_supervised(("/bin/true",), tmp_path, 1, {})
    _assert_original_and_cleanup(raised, original, cleanup, len(operation_calls))
    assert backup_calls == [321]


def test_process_cleanup_caps_many_fault_diagnostics(monkeypatch):
    calls = []
    total_faults = common.MAX_CLEANUP_ERRORS * 2 + 16

    def faulty_reap(*_args):
        number = len(calls)
        calls.append(number)
        if number >= total_faults:
            return None, True
        if number % 3 == 0:
            raise OSError(f"bounded-process-fault-{number}")
        if number % 3 == 1:
            raise KeyboardInterrupt(f"bounded-process-interrupt-{number}")
        raise SystemExit(f"bounded-process-exit-{number}")

    monkeypatch.setattr(common, "_reap", faulty_reap)
    monkeypatch.setattr(common, "_track_direct_children", lambda *_args: None)
    monkeypatch.setattr(common, "_signal_children", lambda *_args: None)
    monkeypatch.setattr(common.time, "sleep", lambda _seconds: None)
    with pytest.raises(RuntimeError, match="bounded_process_cleanup") as raised:
        common._cleanup_children(123, {}, "bounded_process_cleanup", False)

    assert len(calls) == total_faults + 1
    assert isinstance(raised.value.__cause__, OSError)
    assert len(raised.value.__notes__) == common.MAX_CLEANUP_ERRORS - 1
    text = _rendered(raised.value)
    assert "bounded-process-fault-0" in text
    assert "bounded-process-interrupt-31" in text
    assert "bounded-process-exit-32" not in text


@pytest.mark.parametrize("failure", (
    KeyboardInterrupt("post-reap-keyboard-interrupt"),
    SystemExit("post-reap-system-exit"),
))
def test_stage_post_reap_persistent_collect_interrupt_exits(monkeypatch, failure):
    calls = []

    def interrupted(*_args, **_kwargs):
        calls.append(1)
        raise failure

    monkeypatch.setattr(stage, "_collect", interrupted)
    monkeypatch.setattr(common, "_reap_outer",
                        lambda _pid: pytest.fail("reaped outer must not be waited again"))
    with pytest.raises(RuntimeError, match="stage_supervisor_helper_cleanup_failed") as raised:
        stage._abort_helper(_outer_state(321), -1, -1, -1, -1, outer_status=0, recover=True)
    assert calls == [1]
    assert raised.value.__cause__ is failure


def test_stage_unknown_status_persistent_interrupt_settles_before_raising(monkeypatch):
    failure = KeyboardInterrupt("persistent-unknown-status-interrupt")
    calls = []
    reaped = []

    def interrupted(*_args, **_kwargs):
        calls.append(1)
        raise failure

    monkeypatch.setattr(stage, "_collect", interrupted)
    monkeypatch.setattr(common, "_reap_outer",
                        lambda state: reaped.append(state["numeric_pid"]) or 0)
    with pytest.raises(RuntimeError, match="stage_supervisor_helper_cleanup_failed") as raised:
        stage._abort_helper(_outer_state(321), -1, -1, -1, -1)
    assert len(calls) == common.MAX_CLEANUP_ERRORS
    assert reaped == [321]
    assert raised.value.__cause__ is failure
    assert len(raised.value.__notes__) == common.MAX_CLEANUP_ERRORS - 1


@pytest.mark.parametrize("kind", ("body", "stage"))
def test_permanent_harness_communicate_timeout_cleans_whole_tree(tmp_path, kind):
    process = ownership.launch(tmp_path, kind, "wait", "permanent")
    tracked = []
    try:
        entered = tmp_path / "backup-entered"
        deadline = time.monotonic() + 8
        while not entered.exists() and process.poll() is None and time.monotonic() < deadline:
            time.sleep(0.01)
        assert entered.exists(), "permanent backup was not entered"
        value = json.loads(entered.read_text())
        api_identity = ownership.identity(value["api"])
        assert api_identity is not None
        tracked.append((value["api"], api_identity[0]))
        for name in ("outer", "inner", "leader", "parent", "child"):
            tracked.append(ownership.read_identity(tmp_path / name))
        with pytest.raises(subprocess.TimeoutExpired):
            process.communicate(timeout=0.01)
    finally:
        ownership.cleanup(process, tmp_path)
    assert process.returncode is not None
    for pid, start in tracked:
        ownership.wait_gone(pid, start)


@pytest.mark.parametrize("kind", ("body", "stage"))
@pytest.mark.parametrize("fault", ("sigcont", "wait"))
def test_backup_reaps_real_outer_after_primary_and_consecutive_faults(
        tmp_path, kind, fault):
    process = ownership.launch(tmp_path, kind, fault, "recover")
    try:
        stdout, stderr = process.communicate(timeout=15)
        assert process.returncode == 0, stderr.decode("utf-8", "replace")
        counts = json.loads((tmp_path / "done").read_text())
        assert counts["primary"] > 0
        assert counts["backup"] >= 4
        for name in ("outer", "inner", "leader", "parent", "child"):
            ownership.wait_gone(*ownership.read_identity(tmp_path / name))
    finally:
        ownership.cleanup(process, tmp_path)

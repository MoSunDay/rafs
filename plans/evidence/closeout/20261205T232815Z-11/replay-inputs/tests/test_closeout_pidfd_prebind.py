"""P0-1 admission and pre-wait outer pidfd binding controls."""
import os
from pathlib import Path
import signal
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import _closeout_pidfd_wait as pidfd_wait
import closeout_process_supervisor as body
import closeout_stage_supervisor as stage


GOOD_RESULT = b'{"returncode":0,"timed_out":false}\n'


def _invoke(kind, tmp_path):
    if kind == "body":
        return body.run_supervised(("/bin/true",), tmp_path, 1, {}, -1)
    return stage.run_stage_supervised(("/bin/true",), tmp_path, 1, {})


def _fake_successful_prebind(monkeypatch, kind, events, states):
    module = body if kind == "body" else stage
    real_prebind = pidfd_wait.prebind_outer

    def fork():
        events.append("fork")
        return 321

    def pidfd_open(pid):
        events.append("pidfd_open")
        assert pid == 321
        return os.open(os.devnull, os.O_RDONLY)

    def prebind(state, *args, **kwargs):
        bound = real_prebind(state, *args, **kwargs)
        states.append(bound)
        return bound

    monkeypatch.setattr(module.os, "fork", fork)
    monkeypatch.setattr(pidfd_wait.os, "pidfd_open", pidfd_open)
    monkeypatch.setattr(pidfd_wait, "prebind_outer", prebind)
    monkeypatch.setattr(body, "_proc_identity",
                        lambda pid: ("diagnostic", pid))


@pytest.mark.parametrize("kind", ("body", "stage"))
def test_missing_waitid_prevents_spawn_and_normal_execution(kind, tmp_path,
                                                             monkeypatch):
    module = body if kind == "body" else stage
    monkeypatch.setattr(pidfd_wait.os, "waitid", None)
    monkeypatch.setattr(module.os, "fork",
                        lambda: pytest.fail("outer spawned without waitid"))
    monkeypatch.setattr(body, "_open_pipes",
                        lambda _count: pytest.fail("pipes opened without waitid"))
    with pytest.raises(RuntimeError, match="capability_unavailable=waitid"):
        _invoke(kind, tmp_path)


@pytest.mark.parametrize("namespace,name", (
    (os, "pidfd_open"), (signal, "pidfd_send_signal"), (os, "waitid"),
    (os, "P_PIDFD"), (os, "WEXITED"), (os, "WNOHANG"),
    (os, "WUNTRACED"),
))
def test_capability_admission_covers_every_required_api(namespace, name,
                                                         monkeypatch):
    monkeypatch.setattr(namespace, name, None)
    with pytest.raises(RuntimeError, match=f"capability_unavailable={name}"):
        pidfd_wait.require_linux_capabilities()


@pytest.mark.parametrize("kind", ("body", "stage"))
def test_outer_pidfd_is_bound_before_first_wait_and_state_is_explicit(
        kind, tmp_path, monkeypatch):
    events, states = [], []
    _fake_successful_prebind(monkeypatch, kind, events, states)
    def waitpid(pid, options):
        events.append("wait")
        assert pid == 321
        assert options == os.WNOHANG | os.WUNTRACED
        return pid, 0

    monkeypatch.setattr(body, "_waitpid", waitpid)
    if kind == "body":
        monkeypatch.setattr(body, "_read_result", lambda _fd: GOOD_RESULT)
    else:
        monkeypatch.setattr(stage, "_decode_result", lambda _data: (0, False))

    result = _invoke(kind, tmp_path)
    if kind == "body":
        assert result == (0, False)
    else:
        assert (result.returncode, result.stdout, result.stderr) == (0, b"", b"")
    assert events == ["fork", "pidfd_open", "wait"]
    assert len(states) == 1
    state = states[0]
    assert state["numeric_pid"] == 321
    assert type(state["pidfd"]) is int and state["pidfd"] >= 0
    assert state["diagnostic_identity"] == ("diagnostic", 321)
    assert state["pidfd_prebound"] is True
    assert state["raw_pid_wait_allowed"] is True
    with pytest.raises(OSError):
        os.fstat(state["pidfd"])  # The retained descriptor closes with the call.


@pytest.mark.parametrize("kind", ("body", "stage"))
def test_prebind_failure_retains_ownership_and_never_enters_normal_wait(
        kind, tmp_path, monkeypatch):
    module = body if kind == "body" else stage
    retained = []
    before = set(os.listdir("/proc/self/fd"))

    def fail_open(_pid):
        raise OSError("injected prebind failure")

    def retain(state, cause):
        retained.append((state, cause))

    monkeypatch.setattr(module.os, "fork", lambda: 321)
    monkeypatch.setattr(pidfd_wait.os, "pidfd_open", fail_open)
    monkeypatch.setattr(pidfd_wait, "_retain_for_external_cleanup", retain)
    monkeypatch.setattr(body, "_waitpid",
                        lambda *_args: pytest.fail("raw wait after prebind failure"))
    monkeypatch.setattr(body, "_backup_reap_outer",
                        lambda *_args: pytest.fail("raw recovery after prebind failure"))
    if kind == "body":
        monkeypatch.setattr(body, "_wait_outer_until",
                            lambda *_args: pytest.fail("normal body wait entered"))
        monkeypatch.setattr(body, "_abort_outer",
                            lambda *_args: pytest.fail("body cleanup wait entered"))
    else:
        monkeypatch.setattr(stage, "_collect",
                            lambda *_args: pytest.fail("normal stage wait entered"))
        monkeypatch.setattr(stage, "_abort_helper",
                            lambda *_args: pytest.fail("stage cleanup wait entered"))

    with pytest.raises(RuntimeError, match="prebind_retention_failed") as raised:
        _invoke(kind, tmp_path)
    assert isinstance(raised.value.__cause__, OSError)
    assert len(retained) == 1
    state, cause = retained[0]
    assert isinstance(cause, OSError)
    assert state == {
        "numeric_pid": 321,
        "pidfd": None,
        "diagnostic_identity": None,
        "pidfd_prebound": False,
        "raw_pid_wait_allowed": False,
        "terminal_status": None,
        "prebind_error": cause,
    }
    assert set(os.listdir("/proc/self/fd")) == before


def test_unbound_state_forbids_numeric_pid_waiting():
    state = pidfd_wait.initial_outer_state()
    assert state["numeric_pid"] is None
    assert state["pidfd"] is None
    assert state["diagnostic_identity"] is None
    assert state["raw_pid_wait_allowed"] is False
    with pytest.raises(RuntimeError, match="numeric_pid_wait_forbidden"):
        pidfd_wait.require_numeric_wait(state)

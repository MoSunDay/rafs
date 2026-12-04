#!/usr/bin/env python3
"""Snapshot cleanup preserves primary failures and unique descriptor ownership."""
import errno
import os
from pathlib import Path
import subprocess
import sys
from unittest import mock

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_execution_snapshot as snapshot
import closeout_receipt as receipts
import closeout_runlib as runlib


def runner(tmp_path):
    tools = tmp_path / "tools"
    tools.mkdir()
    script = tools / "run_stage.sh"
    helper = tools / snapshot.HELPER_FILENAME
    script.write_bytes(b"#!/bin/bash\nexit 0\n")
    helper.write_bytes(b"#!/bin/bash\nexit 0\n")
    script.chmod(0o755)
    helper.chmod(0o755)
    identities = runlib.stage_execution_identities(script)
    return script, identities


def assert_close_diagnostic(primary, close_failure, broken_repr=False):
    if primary.__cause__ is close_failure:
        return
    detail = snapshot.CLOSE_FAILURE_FALLBACK if broken_repr else repr(close_failure)
    notes = getattr(primary, "__notes__", ())
    assert any("close_execution_snapshot failed after primary error" in note
               and detail in note for note in notes)


def inject_broken_repr(monkeypatch, close_failure, enabled):
    """Give the actual close exception type a faulting __repr__ method."""
    if not enabled:
        return []
    calls = []
    error_type = type(close_failure)
    native_repr = error_type.__repr__

    def broken_repr(error):
        if error is close_failure:
            calls.append(error)
            raise BaseException("injected close failure __repr__")
        return native_repr(error)

    monkeypatch.setattr(error_type, "__repr__", broken_repr)
    return calls


def assert_repr_injected(calls, close_failure, enabled):
    if enabled:
        assert len(calls) == 1 and calls[0] is close_failure


def assert_closed(descriptors):
    for descriptor in descriptors:
        with pytest.raises(OSError) as failure:
            os.fstat(descriptor)
        assert failure.value.errno == errno.EBADF


@pytest.mark.parametrize("target", (
    snapshot.HELPER_MEMFD_NAME, snapshot.ZIP_MEMFD_NAME, "verify"))
@pytest.mark.parametrize("primary_type", (RuntimeError, KeyboardInterrupt, SystemExit))
@pytest.mark.parametrize("broken_repr", (False, True))
def test_component_and_verification_failures_survive_close_failures(
        tmp_path, monkeypatch, target, primary_type, broken_repr):
    script, identities = runner(tmp_path)
    primary = primary_type(f"injected primary {target} failure")
    close_failure = KeyboardInterrupt("injected close interrupt") \
        if primary_type is RuntimeError else OSError("injected close failure")
    if broken_repr:
        close_failure = subprocess.SubprocessError("injected broken-repr close failure")
    repr_calls = inject_broken_repr(monkeypatch, close_failure, broken_repr)
    created, components, attempts = [], [], []
    real_create = snapshot._create_component
    real_memfd = snapshot.os.memfd_create
    real_close = snapshot.os.close

    def create_fd(name, flags=0):
        descriptor = real_memfd(name, flags=flags)
        created.append(descriptor)
        return descriptor

    def create_component(data, name, *args, **kwargs):
        component = real_create(data, name, *args, **kwargs)
        components.append((component, kwargs.get("owner"), kwargs.get("owner_key")))
        if name == target:
            raise primary
        return component

    def verify(sealed):
        if target == "verify":
            raise primary
        return sealed["record"]

    def close_fd(descriptor):
        owned = descriptor in created
        if owned:
            attempts.append(descriptor)
        real_close(descriptor)
        if owned and descriptor == created[-1]:
            raise close_failure

    monkeypatch.setattr(snapshot.os, "memfd_create", create_fd)
    monkeypatch.setattr(snapshot.os, "close", close_fd)
    monkeypatch.setattr(snapshot, "_create_component", create_component)
    monkeypatch.setattr(snapshot, "verify_execution_snapshot", verify)
    with pytest.raises(primary_type) as raised:
        snapshot.create_execution_snapshot(
            script, identities["run_stage"], identities["run_stage_helper"],
            archive=(b"unused archive", []))
    assert raised.value is primary
    assert_close_diagnostic(primary, close_failure, broken_repr)
    assert_repr_injected(repr_calls, close_failure, broken_repr)
    expected = 2 if target == snapshot.HELPER_MEMFD_NAME else 3
    assert len(created) == expected
    assert len(components) == expected
    assert attempts == created
    assert all((owner if owner_key is None else owner[owner_key])["fd"] is None
               for _component, owner, owner_key in components)
    assert_closed(created)


def test_unattached_component_close_failure_preserves_creation_error(
        tmp_path, monkeypatch):
    created, attempts = [], []
    primary = KeyboardInterrupt("injected seal interrupt")
    close_failure = OSError("injected local close failure")
    real_memfd = snapshot.os.memfd_create
    real_close = snapshot.os.close

    def create_fd(name, flags=0):
        descriptor = real_memfd(name, flags=flags)
        created.append(descriptor)
        return descriptor

    def fail_seal(*_args):
        raise primary

    def close_fd(descriptor):
        attempts.append(descriptor)
        real_close(descriptor)
        raise close_failure

    monkeypatch.setattr(snapshot.os, "memfd_create", create_fd)
    monkeypatch.setattr(snapshot.os, "close", close_fd)
    monkeypatch.setattr(snapshot.fcntl, "fcntl", fail_seal)
    with pytest.raises(KeyboardInterrupt) as raised:
        snapshot._create_component(b"component", "closeout-primary-test")
    assert raised.value is primary
    assert_close_diagnostic(primary, close_failure)
    assert attempts == created
    assert_closed(created)


def test_direct_close_raises_first_failure_after_single_attempt_per_fd(monkeypatch):
    descriptors = tuple(os.memfd_create(f"closeout-direct-close-{index}")
                        for index in range(3))
    sealed = {"fd": descriptors[0],
              "helper": {"fd": descriptors[1]},
              "python_zip": {"fd": descriptors[2]}}
    failures = {descriptors[0]: OSError("first close failure"),
                descriptors[2]: RuntimeError("second close failure")}
    attempts = []
    real_close = snapshot.os.close

    def close_fd(descriptor):
        attempts.append(descriptor)
        real_close(descriptor)
        if descriptor in failures:
            raise failures[descriptor]

    monkeypatch.setattr(snapshot.os, "close", close_fd)
    with pytest.raises(OSError) as raised:
        snapshot.close_execution_snapshot(sealed)
    assert raised.value is failures[descriptors[0]]
    assert_close_diagnostic(raised.value, failures[descriptors[2]])
    assert attempts == list(descriptors)
    assert [sealed["fd"], sealed["helper"]["fd"], sealed["python_zip"]["fd"]] == [None] * 3
    assert_closed(descriptors)
    assert snapshot.close_execution_snapshot(sealed) is None
    assert attempts == list(descriptors)


def test_close_diagnostic_falls_back_when_add_note_is_unavailable_or_invalid():
    close_failure = OSError("injected close failure")
    without_notes = mock.Mock(spec=[])
    snapshot.attach_close_failure(without_notes, close_failure)
    assert without_notes.__cause__ is close_failure

    incompatible = mock.Mock()
    incompatible.__cause__ = None
    incompatible.add_note.side_effect = TypeError("incompatible add_note")
    snapshot.attach_close_failure(incompatible, close_failure)
    assert incompatible.__cause__ is close_failure


def install_receipt_boundary(tmp_path, monkeypatch, execute, close):
    """Install instrumented receipt execution and cleanup injections."""
    run = tmp_path / "run"
    run.mkdir()
    runner(run)
    command = receipts.canonical_stage_command(tmp_path, run)
    sealed = {"injected": "snapshot"}
    creations = []

    def create(*args):
        creations.append(args)
        return sealed

    monkeypatch.setattr(receipts, "create_execution_snapshot", create)
    monkeypatch.setattr(receipts, "_execute_sealed_receipt", execute)
    monkeypatch.setattr(receipts, "close_execution_snapshot", close)
    return run, command, tmp_path / "receipt.json", sealed, creations


@pytest.mark.parametrize("primary_type", (Exception, KeyboardInterrupt, SystemExit))
@pytest.mark.parametrize("note_mode", ("native", "unavailable", "broken"))
@pytest.mark.parametrize("broken_repr", (False, True))
def test_staged_receipt_preserves_primary_when_close_fails(
        tmp_path, monkeypatch, capsys, primary_type, note_mode, broken_repr):
    primary = primary_type(f"injected staged receipt {primary_type.__name__}")
    close_failure = subprocess.SubprocessError(f"injected close after {primary_type.__name__}") \
        if broken_repr else OSError(f"injected close after {primary_type.__name__}")
    repr_calls = inject_broken_repr(monkeypatch, close_failure, broken_repr)
    original_cause = ValueError("original primary cause")
    primary.__cause__ = original_cause
    note_calls = []
    if note_mode == "unavailable":
        primary.add_note = None
    elif note_mode == "broken":
        def broken_add_note(detail):
            note_calls.append(detail)
            raise TypeError("injected incompatible add_note")
        primary.add_note = broken_add_note
    executions, closes = [], []

    def execute(*args):
        executions.append(args)
        raise primary

    def close(sealed):
        closes.append(sealed)
        raise close_failure

    run, command, output, sealed, creations = install_receipt_boundary(
        tmp_path, monkeypatch, execute, close)
    with pytest.raises(primary_type) as raised:
        receipts.execute_staged_receipt(tmp_path, run, output, command)

    assert raised.value is primary
    assert len(creations) == 1
    assert len(executions) == 1 and executions[0][5] is sealed
    assert closes == [sealed]
    assert_close_diagnostic(primary, close_failure, broken_repr)
    detail = snapshot.CLOSE_FAILURE_FALLBACK if broken_repr else \
        f"close_execution_snapshot failed after primary error: {close_failure!r}"
    if note_mode == "native":
        assert detail in primary.__notes__
        assert primary.__cause__ is original_cause
    else:
        assert primary.__cause__ is close_failure
    if note_mode == "broken":
        assert note_calls == [detail]
    assert_repr_injected(repr_calls, close_failure, broken_repr)
    assert not output.exists()
    assert "final_staged_result=PASS" not in capsys.readouterr().out


def test_staged_receipt_success_propagates_close_failure_after_one_close(
        tmp_path, monkeypatch, capsys):
    result = ({"payload": {"injected": "receipt"}}, "injected-digest")
    close_failure = OSError("injected success-path close failure")
    executions, closes = [], []

    def execute(*args):
        executions.append(args)
        return result

    def close(sealed):
        closes.append(sealed)
        raise close_failure

    run, command, output, sealed, creations = install_receipt_boundary(
        tmp_path, monkeypatch, execute, close)
    with pytest.raises(OSError) as raised:
        receipts.execute_staged_receipt(tmp_path, run, output, command)

    assert raised.value is close_failure
    assert len(creations) == 1
    assert len(executions) == 1 and executions[0][5] is sealed
    assert closes == [sealed]
    assert not output.exists()
    captured = capsys.readouterr()
    assert "final_staged_result=PASS" not in captured.out + captured.err


@pytest.mark.parametrize("renderer_name, method_name", (
    ("safe_exception_text", "__str__"), ("safe_exception_repr", "__repr__")))
def test_safe_exception_rendering_contains_secondary_failures(
        monkeypatch, renderer_name, method_name):
    error = subprocess.SubprocessError("injected unprintable error")
    native = getattr(type(error), method_name)
    calls = []

    def broken_render(candidate):
        if candidate is error:
            calls.append(candidate)
            raise BaseException("injected " + method_name + " failure")
        return native(candidate)

    monkeypatch.setattr(type(error), method_name, broken_render)
    renderer = getattr(snapshot, renderer_name)
    assert renderer(error) == snapshot.UNPRINTABLE_EXCEPTION
    assert calls == [error]


def test_source_read_failure_survives_close_and_broken_rendering(tmp_path, monkeypatch):
    source = tmp_path / "run_stage.sh"
    source.write_bytes(b"#!/bin/bash\n")
    primary = RuntimeError("injected source read failure")
    close_failure = subprocess.SubprocessError("injected source close failure")
    repr_calls = inject_broken_repr(monkeypatch, close_failure, True)
    real_close = snapshot.os.close
    attempts = []

    def fail_read(*_args):
        raise primary

    def close_fd(descriptor):
        attempts.append(descriptor)
        real_close(descriptor)
        raise close_failure

    monkeypatch.setattr(snapshot.os, "read", fail_read)
    monkeypatch.setattr(snapshot.os, "close", close_fd)
    with pytest.raises(RuntimeError) as raised:
        snapshot._read_source(source)
    assert raised.value is primary
    assert len(attempts) == 1
    assert_close_diagnostic(primary, close_failure, broken_repr=True)
    assert_repr_injected(repr_calls, close_failure, True)
    assert_closed(attempts)


def test_proc_verification_failure_survives_local_close_failure(monkeypatch):
    component = snapshot._create_component(b"component", "closeout-proc-primary-test")
    primary = RuntimeError("injected proc verification failure")
    close_failure = OSError("injected proc close failure")
    real_fstat = snapshot.os.fstat
    real_close = snapshot.os.close
    attempts = []

    def fstat(descriptor):
        if descriptor != component["fd"]:
            raise primary
        return real_fstat(descriptor)

    def close_fd(descriptor):
        if descriptor == component["fd"]:
            return real_close(descriptor)
        attempts.append(descriptor)
        real_close(descriptor)
        raise close_failure

    monkeypatch.setattr(snapshot.os, "fstat", fstat)
    monkeypatch.setattr(snapshot.os, "close", close_fd)
    try:
        with pytest.raises(RuntimeError) as raised:
            snapshot._verify_proc_path(component, "closeout-proc-primary-test")
        assert raised.value is primary
        assert len(attempts) == 1
        assert_close_diagnostic(primary, close_failure)
        monkeypatch.setattr(snapshot.os, "fstat", real_fstat)
        assert_closed(attempts)
    finally:
        snapshot.os.close(component["fd"])
        component["fd"] = None

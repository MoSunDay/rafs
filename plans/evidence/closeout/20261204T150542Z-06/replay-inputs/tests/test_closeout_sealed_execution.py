"""The staged runner executes its sealed capture, not a later path occupant."""
from hashlib import sha256
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_execution_snapshot as snapshot
import closeout_receipt as receipts
import closeout_runlib as runlib

from test_closeout_execution_environment import MARKERS, RUN_REL, git, stage_repo


def variant(script, generation, marker, backup, required):
    quoted = tuple(shlex.quote(str(value)) for value in (marker, backup, script))
    restore = f"/usr/bin/cp -- {quoted[1]} {quoted[2]}\n"
    data = ("#!/bin/bash\nset -eu\n"
            f"/usr/bin/printf '%s' {generation} > {quoted[0]}\n" + restore +
            f"/usr/bin/git add -- {required}\n" +
            "".join(f"printf '{item}\\n'\n" for item in MARKERS)).encode()
    script.write_bytes(data)
    script.chmod(0o755)
    return data


@pytest.mark.parametrize("mutation", ("replace", "write"))
def test_source_aba_cannot_replace_the_sealed_execution(tmp_path, monkeypatch, mutation):
    root, run, script = stage_repo(tmp_path)
    marker = tmp_path / f"executed-{mutation}"
    backup = tmp_path / f"original-{mutation}"
    required = " ".join(str(RUN_REL / name) for name in
                        ("manifest.json", "artifact-paths.txt", "SHA256SUMS"))
    original = variant(script, "A", marker, backup, required)
    replacement = tmp_path / "replacement"
    alternate = variant(replacement, "B", marker, backup, required)
    assert original != alternate
    observed = {}
    real_run = receipts.run_stage_supervised

    def aba_run(command, *args, **kwargs):
        if len(command) != 3 or command[0] != "/bin/bash" or command[2] != "stage":
            return real_run(command, *args, **kwargs)
        if mutation == "replace":
            os.replace(script, backup)
            os.replace(replacement, script)
        else:
            backup.write_bytes(original)
            backup.chmod(script.stat().st_mode)
            script.write_bytes(alternate)
        try:
            completed = real_run(command, *args, **kwargs)
            observed.update(returncode=completed.returncode, stdout=completed.stdout,
                            stderr=completed.stderr)
            return completed
        finally:
            if mutation == "replace":
                os.replace(backup, script)
            else:
                script.write_bytes(original)

    monkeypatch.setattr(receipts, "run_stage_supervised", aba_run)
    output = tmp_path / f"receipt-{mutation}.json"
    receipt, digest = receipts.execute_staged_receipt(
        root, run, output, ["/bin/bash", str(script), "stage"])
    payload = receipt["payload"]
    assert marker.read_bytes() == b"A"
    assert payload["post_stage_status"] == "PASS", payload["post_stage_errors"]
    assert payload["sealed_execution"]["sha256"] == sha256(original).hexdigest()
    assert payload["sealed_execution"]["size"] == len(original)
    assert payload["command_inputs"][0]["sha256"] == sha256(original).hexdigest()
    assert script.read_bytes() == original
    assert runlib.stage_execution_identities(script) == payload["execution_identities"]
    assert payload["exit_code"] == observed["returncode"] == 0
    assert payload["stdout_sha256"] == sha256(observed["stdout"]).hexdigest()
    assert payload["stderr_sha256"] == sha256(observed["stderr"]).hexdigest()
    assert payload["stdout_bytes"] == len(observed["stdout"])
    assert payload["stderr_bytes"] == len(observed["stderr"])
    assert sha256(output.read_bytes()).hexdigest() == digest


def test_run_stage_origin_requires_the_matching_sealed_proc_fd(tmp_path):
    root = tmp_path / "repo"
    run = root / RUN_REL
    shutil.copytree(PROJECT / "tools", run / "tools",
                    ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
    script = run / "tools/run_stage.sh"
    identity = runlib.executable_identity(script, require_executable=False)
    sealed = snapshot.create_execution_snapshot(script, identity)
    try:
        environment = snapshot.launch_environment(runlib.public_environment(), sealed, run)
        controlled = subprocess.run(snapshot.launch_command(sealed, "not-a-stage"), cwd=root,
            env=environment, pass_fds=snapshot.snapshot_fds(sealed), stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, check=False)
        assert controlled.returncode == 2
        assert b"usage:" in controlled.stderr
        assert b"controlled_sealed_run_stage_rejected" not in controlled.stderr

        public = subprocess.run(("/bin/bash", str(script), "not-a-stage"), cwd=root,
            env=environment, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
        assert public.returncode != 0
        assert b"controlled_sealed_run_stage_rejected" in public.stderr
        assert b"usage:" not in public.stderr

        wrong = dict(environment, CLOSEOUT_RUN_STAGE_SHA256="0" * 64)
        mismatch = subprocess.run(snapshot.launch_command(sealed, "not-a-stage"), cwd=root,
            env=wrong, pass_fds=snapshot.snapshot_fds(sealed), stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, check=False)
        assert mismatch.returncode != 0
        assert b"controlled_sealed_run_stage_rejected" in mismatch.stderr
        assert b"usage:" not in mismatch.stderr
    finally:
        snapshot.close_execution_snapshot(sealed)


def test_memfd_or_seal_support_failure_happens_before_execution(tmp_path, monkeypatch):
    root, run, script = stage_repo(tmp_path)
    command = ["/bin/bash", str(script), "stage"]
    monkeypatch.delattr(snapshot.os, "memfd_create")
    with pytest.raises(RuntimeError, match="sealed_memfd_unsupported"):
        receipts.execute_staged_receipt(root, run, tmp_path / "unsupported.json", command)
    assert not (tmp_path / "unsupported.json").exists()
    assert git(root, "diff", "--cached", "--name-only") == ""


def test_seal_failure_happens_before_execution(tmp_path, monkeypatch):
    root, run, script = stage_repo(tmp_path)
    real_fcntl = snapshot.fcntl.fcntl

    def fail_add_seals(descriptor, operation, *arguments):
        if operation == snapshot.fcntl.F_ADD_SEALS:
            raise OSError("injected seal failure")
        return real_fcntl(descriptor, operation, *arguments)

    monkeypatch.setattr(snapshot.fcntl, "fcntl", fail_add_seals)
    output = tmp_path / "seal-failure.json"
    with pytest.raises(OSError, match="injected seal failure"):
        receipts.execute_staged_receipt(
            root, run, output, ["/bin/bash", str(script), "stage"])
    assert not output.exists()
    assert git(root, "diff", "--cached", "--name-only") == ""


def real_runner(tmp_path):
    root = tmp_path / "controlled-repo"
    run = root / RUN_REL
    shutil.copytree(PROJECT / "tools", run / "tools",
                    ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
    return root, run, run / "tools/run_stage.sh", run / "tools/_run_stage_actions.sh"


def controlled_launch(root, run, sealed):
    environment = snapshot.launch_environment(runlib.public_environment(), sealed, run)
    return subprocess.run(snapshot.launch_command(sealed, "not-a-stage"), cwd=root,
        env=environment, pass_fds=snapshot.snapshot_fds(sealed), stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, check=False)


@pytest.mark.parametrize("mutation", ("replace", "write"))
def test_helper_aba_still_sources_the_sealed_bytes(tmp_path, mutation):
    root, run, script, helper = real_runner(tmp_path)
    marker = tmp_path / f"helper-executed-{mutation}"
    backup = tmp_path / f"helper-original-{mutation}"
    replacement = tmp_path / f"helper-replacement-{mutation}"
    original = helper.read_bytes()
    helper_a = f"/usr/bin/printf A > {shlex.quote(str(marker))}\n".encode() + original
    helper_b = f"/usr/bin/printf B > {shlex.quote(str(marker))}\n".encode() + original
    helper.write_bytes(helper_a)
    replacement.write_bytes(helper_b)
    identities = runlib.stage_execution_identities(script)
    sealed = snapshot.create_execution_snapshot(
        script, identities["run_stage"], identities["run_stage_helper"])
    try:
        if mutation == "replace":
            os.replace(helper, backup)
            os.replace(replacement, helper)
        else:
            backup.write_bytes(helper_a)
            helper.write_bytes(helper_b)
        try:
            completed = controlled_launch(root, run, sealed)
        finally:
            if mutation == "replace":
                os.replace(backup, helper)
            else:
                helper.write_bytes(helper_a)
        assert completed.returncode == 2
        assert b"usage:" in completed.stderr
        assert marker.read_bytes() == b"A"
        assert sealed["record"]["helper"]["sha256"] == sha256(helper_a).hexdigest()
        snapshot.verify_execution_snapshot(sealed)
    finally:
        snapshot.close_execution_snapshot(sealed)


@pytest.mark.parametrize("mutation", ("replace", "missing", "mode"))
def test_helper_source_path_changes_before_launch_cannot_change_execution(tmp_path, mutation):
    root, run, script, helper = real_runner(tmp_path)
    marker = tmp_path / f"helper-path-executed-{mutation}"
    backup = tmp_path / f"helper-backup-{mutation}"
    original = helper.read_bytes()
    original_mode = helper.stat().st_mode
    identities = runlib.stage_execution_identities(script)
    sealed = snapshot.create_execution_snapshot(
        script, identities["run_stage"], identities["run_stage_helper"])
    try:
        if mutation == "replace":
            os.replace(helper, backup)
            helper.write_bytes(f"/usr/bin/printf B > {shlex.quote(str(marker))}\n".encode() + original)
        elif mutation == "missing":
            os.replace(helper, backup)
        else:
            helper.chmod(original_mode ^ 0o100)
        completed = controlled_launch(root, run, sealed)
        assert completed.returncode == 2
        assert b"usage:" in completed.stderr
        assert b"controlled_sealed_run_stage_rejected" not in completed.stderr
        assert not marker.exists()
        snapshot.verify_execution_snapshot(sealed)
    finally:
        if mutation in ("replace", "missing") and backup.exists():
            os.replace(backup, helper)
        if mutation == "mode":
            helper.chmod(original_mode)
        snapshot.close_execution_snapshot(sealed)


def test_missing_helper_fails_before_receipt_execution(tmp_path):
    root, run, script = stage_repo(tmp_path)
    (run / "tools/_run_stage_actions.sh").unlink()
    output = tmp_path / "missing-helper.json"
    with pytest.raises(OSError):
        receipts.execute_staged_receipt(root, run, output, ["/bin/bash", str(script), "stage"])
    assert not output.exists()
    assert git(root, "diff", "--cached", "--name-only") == ""


@pytest.mark.parametrize("failure", ("create", "seal"))
def test_helper_snapshot_faults_close_every_already_created_fd(tmp_path, monkeypatch, failure):
    root, run, script = stage_repo(tmp_path)
    created = []
    real_create = snapshot.os.memfd_create
    real_fcntl = snapshot.fcntl.fcntl

    def create_fd(name, flags=0):
        if failure == "create" and name == snapshot.HELPER_MEMFD_NAME:
            raise OSError("injected helper create failure")
        descriptor = real_create(name, flags=flags)
        created.append(descriptor)
        return descriptor

    def faulting_fcntl(descriptor, operation, *arguments):
        if failure == "seal" and operation == snapshot.fcntl.F_ADD_SEALS and \
                os.readlink(f"/proc/self/fd/{descriptor}") == \
                f"/memfd:{snapshot.HELPER_MEMFD_NAME} (deleted)":
            raise OSError("injected helper seal failure")
        return real_fcntl(descriptor, operation, *arguments)

    monkeypatch.setattr(snapshot.os, "memfd_create", create_fd)
    monkeypatch.setattr(snapshot.fcntl, "fcntl", faulting_fcntl)
    output = tmp_path / f"helper-{failure}-failure.json"
    with pytest.raises(OSError, match=f"injected helper {failure} failure"):
        receipts.execute_staged_receipt(root, run, output, ["/bin/bash", str(script), "stage"])
    assert len(created) == (1 if failure == "create" else 2)
    for descriptor in created:
        with pytest.raises(OSError):
            os.fstat(descriptor)
    assert not output.exists()
    assert git(root, "diff", "--cached", "--name-only") == ""


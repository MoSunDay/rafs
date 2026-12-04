#!/usr/bin/env python3
"""Controlled launcher and internal process-boundary regression tests."""
import json
import errno
from hashlib import sha256
import os
from pathlib import Path
import stat
import subprocess
import sys
from unittest import mock

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))

import closeout_attempt_runtime as attempt_runtime
import closeout_checks as checks
from closeout_execution_snapshot import CLOSE_FAILURE_FALLBACK
import closeout_finish_prepare as prepare
import closeout_initialization as initialization
import closeout_newrun as newrun
import closeout_process_supervisor as supervisor
import closeout_receipt as receipts
import closeout_runlib as runlib
from test_closeout_newrun import RUN02, make_repo
from test_closeout_snapshot_cleanup import assert_repr_injected, inject_broken_repr


def hostile_environment(tmp_path):
    marker = tmp_path / "injection-executed"
    injected = tmp_path / "injected"
    injected.mkdir()
    (injected / "sitecustomize.py").write_text(
        f"from pathlib import Path\nPath({str(marker)!r}).write_text('sitecustomize')\n",
        encoding="utf-8")
    startup = tmp_path / "bash-startup.sh"
    startup.write_text(f"/usr/bin/touch {str(marker)!r}\n", encoding="utf-8")
    fake = tmp_path / "fake-bin"
    fake.mkdir()
    for name in ("python3", "git", "env", "bash"):
        path = fake / name
        path.write_text(f"#!/bin/bash\n/usr/bin/touch {str(marker)!r}\n", encoding="utf-8")
        path.chmod(0o755)
    environment = dict(os.environ, PATH=str(fake), BASH_ENV=str(startup), ENV=str(startup),
                       PYTHONPATH=str(injected), PYTHONHOME=str(injected),
                       GIT_DIR=str(tmp_path / "injected.git"),
                       GIT_WORK_TREE=str(tmp_path / "injected-tree"),
                       GIT_CONFIG_COUNT="1", GIT_CONFIG_KEY_0="core.worktree",
                       GIT_CONFIG_VALUE_0="/injected",
                       GIT_CONFIG_PARAMETERS="'core.worktree=/injected'")
    return environment, injected, marker


def assert_close_diagnostic(primary, close_failure):
    """Accept both native exception notes and the no-add_note fallback."""
    notes = getattr(primary, "__notes__", ())
    assert primary.__cause__ is close_failure or any(
        "close_execution_snapshot failed after primary error" in note
        and repr(close_failure) in note for note in notes)


@pytest.mark.parametrize("option", ([], ["--python"]))
def test_direct_launcher_clears_shell_python_and_git_injection(tmp_path, option):
    environment, injected, marker = hostile_environment(tmp_path)
    tools = tmp_path / "controlled/tools"
    tools.mkdir(parents=True)
    (tools / "sibling.py").write_text("origin = 'controlled'\n", encoding="utf-8")
    (injected / "sibling.py").write_text("origin = 'injected'\n", encoding="utf-8")
    probe = tools / "probe.py"
    probe.write_text(
        "import json, os, sibling, sys\n"
        "print(json.dumps({'argv': sys.argv, 'env': dict(os.environ), "
        "'origin': sibling.origin, 'isolated': sys.flags.isolated, "
        "'no_user_site': sys.flags.no_user_site, "
        "'dont_write_bytecode': sys.dont_write_bytecode}))\n", encoding="utf-8")
    launcher = PROJECT / "tools/closeout_launcher.sh"
    result = subprocess.run((str(launcher), *option, str(probe), "expected-argument"),
                            cwd=tmp_path, env=environment, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, text=True, check=False, timeout=20)
    assert result.returncode == 0, result.stdout + result.stderr
    assert not marker.exists()
    payload = json.loads(result.stdout)
    assert payload["argv"] == [str(probe.resolve()), "expected-argument"]
    assert payload["origin"] == "controlled"
    assert payload["isolated"] == 1 and payload["no_user_site"] == 1
    assert payload["dont_write_bytecode"] is True
    assert payload["env"] == runlib.public_environment()
    assert not (tools / "__pycache__").exists()


def test_launcher_bash_mode_also_clears_bash_env_before_startup(tmp_path):
    environment, _injected, marker = hostile_environment(tmp_path)
    body = tmp_path / "body.sh"
    body.write_text("printf 'BASH_ENV=%s ENV=%s PYTHONPATH=%s GIT_DIR=%s\\n' "
                    '"${BASH_ENV-unset}" "${ENV-unset}" '
                    '"${PYTHONPATH-unset}" "${GIT_DIR-unset}"\n', encoding="utf-8")
    result = subprocess.run((str(PROJECT / "tools/closeout_launcher.sh"), "--bash", str(body)),
                            env=environment, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            text=True, check=False, timeout=20)
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stdout == "BASH_ENV=unset ENV=unset PYTHONPATH=unset GIT_DIR=unset\n"
    assert not marker.exists()


def test_new_run_contains_launcher_and_generated_commands_are_canonical(tmp_path):
    root, base = make_repo(tmp_path)
    assert newrun.initialize(RUN02, root, base) == 0
    run = root / "plans/evidence/closeout" / RUN02
    launcher = run / "tools/closeout_launcher.sh"
    assert launcher.is_file() and os.access(launcher, os.X_OK)
    manifest = json.loads((run / "manifest.json").read_text(encoding="utf-8"))
    entries = {item["path"]: item for item in manifest["starting_inputs"]["files"]}
    assert "tools/closeout_launcher.sh" in entries
    assert stat.S_IMODE(launcher.stat().st_mode) == entries["tools/closeout_launcher.sh"]["mode"]
    assert "tools/closeout_launcher.sh" in (run / "artifact-paths.txt").read_text().splitlines()
    commands_path = run / "commands.txt"
    commands = commands_path.read_text(encoding="utf-8")
    syntax = subprocess.run(("/bin/bash", "-n", str(commands_path)), cwd=root,
                            env=runlib.public_environment(), check=False)
    assert syntax.returncode == 0
    assert "set -euo pipefail" in commands
    assert '"$LAUNCHER" "$RUN/tools/closeout_newrun.py" reconcile-history "$RUN"' in commands
    assert '"$LAUNCHER" --bash "$RUN/tools/run_stage.sh" environment' in commands
    assert '-- /bin/bash "$RUN/tools/run_stage.sh" stage' in commands
    assert '/usr/bin/sha256sum -- "$RECEIPT"' in commands
    assert "python3 " not in commands and " -- bash " not in commands
    assert not any(line.startswith(("bash ", "git ", "sha256sum "))
                   for line in commands.splitlines())


def test_source_files_requires_an_executable_launcher(tmp_path):
    root, _base = make_repo(tmp_path)
    launcher = root / "tools/closeout_launcher.sh"
    launcher.chmod(0o644)
    with pytest.raises(RuntimeError, match="controlled_launcher_not_executable"):
        initialization.source_files(root)
    launcher.unlink()
    with pytest.raises(RuntimeError, match="controlled_launcher_missing"):
        initialization.source_files(root)


def completed(stdout=b""):
    return subprocess.CompletedProcess((), 0, stdout=stdout, stderr=b"")


def assert_controlled_call(invoke, expected):
    assert invoke.call_args.args[0] == expected
    assert invoke.call_args.kwargs["env"] == runlib.public_environment()


def test_initialization_git_has_no_environment_bypass(tmp_path):
    with mock.patch.object(initialization.subprocess, "run", return_value=completed()) as invoke:
        initialization.git(tmp_path, "status", "--short")
    assert_controlled_call(invoke, runlib.git_command("status", "--short"))
    assert invoke.call_args.kwargs["cwd"] == tmp_path


def fake_finish_snapshot(descriptors=(101, 102, 103)):
    runner, helper, archive = descriptors
    return {
        "fd": runner, "record": {"sha256": "a" * 64},
        "helper": {"fd": helper, "record": {"sha256": "b" * 64}},
        "python_zip": {"fd": archive, "record": {"sha256": "c" * 64}},
    }


def finish_identity_payload():
    return {"command_inputs": [], "execution_identities": {
        "run_stage": {"authenticated": "runner"},
        "run_stage_helper": {"authenticated": "helper"},
    }}


def write_receipt(path, value):
    data = runlib.canonical_json(value)
    path.write_bytes(data)
    return sha256(data).hexdigest()


def test_receipt_path_rejects_explicit_nondefault_run(tmp_path, monkeypatch):
    target = tmp_path / "target-run"
    global_run = tmp_path / "global-run"
    monkeypatch.setattr(prepare, "RUN", global_run)
    with pytest.raises(ValueError, match="independent_of_run"):
        prepare.receipt_path(target / "receipt.json", run=target)
    with pytest.raises(ValueError, match="independent_of_run"):
        prepare.receipt_path(global_run / "receipt.json")
    outside = tmp_path / "receipt.json"
    assert prepare.receipt_path(outside, run=target) == outside


def test_authenticate_receipt_uses_explicit_nondefault_paths(tmp_path, monkeypatch):
    root = tmp_path / "target-root"
    run = root / "plans/evidence/closeout/20261129T000000Z-09"
    monkeypatch.setattr(prepare, "ROOT", tmp_path / "wrong-root")
    monkeypatch.setattr(prepare, "RUN", tmp_path / "wrong-run")
    command = ["/bin/bash", "run_stage.sh", "stage"]
    identities = {"run_stage": {"name": "runner"},
                  "run_stage_helper": {"name": "helper"}}
    payload = {"command": ["untrusted"], "execution_identities": identities,
               "command_sha256": sha256(runlib.canonical_json(command)).hexdigest(),
               "sealed_execution": {"recorded": True}}
    sealed = {"proc_path": "/proc/self/fd/10",
              "helper": {"proc_path": "/proc/self/fd/11"}, "python_zip": {}}

    def validate_command(actual_root, actual_run, value):
        assert (actual_root, actual_run, value) == (root, run, ["untrusted"])
        return command

    def collect(script):
        assert script == run / "tools/run_stage.sh"
        return identities

    def build(tools):
        assert tools == run / "tools"
        return b"authenticated ZIP", []

    monkeypatch.setattr(prepare, "validate_stage_command", validate_command)
    monkeypatch.setattr(prepare, "validate_execution_identity_schema", lambda value: value)
    monkeypatch.setattr(prepare, "validate_sealed_execution", lambda *args: sealed)
    monkeypatch.setattr(prepare, "inspect_python_archive", lambda data: [])
    monkeypatch.setattr(prepare, "validate_sealed_python_archive",
                        lambda *_args: {"proc_path": "/proc/self/fd/12"})
    assert prepare.authenticate_execution_receipt(
        payload, identity_collector=collect, archive_builder=build,
        root=root, run=run) == (b"authenticated ZIP", [])


def test_git_receipt_rejects_null_command_inputs_before_iteration(tmp_path, monkeypatch):
    state = {"head": prepare.BASE}
    payload = {"pre_stage_state": state, "post_stage_state": state,
               "command_inputs": None}
    monkeypatch.setattr(prepare, "receipt_index_entries", lambda *_args: [])
    monkeypatch.setattr(prepare, "post_stage_state", lambda _root: state)
    monkeypatch.setattr(prepare, "new_paths", set)
    with pytest.raises(ValueError, match="^staged_receipt_command_inputs_not_list$"):
        prepare.validate_git_receipt(payload, {}, tmp_path / "receipt.json", "a" * 64)


def inherited_finish_environment(run):
    return dict(runlib.public_environment(), **{
        "CLOSEOUT_RUN_STAGE_ORIGIN": str(run),
        "CLOSEOUT_RUN_STAGE_FD": "101",
        "CLOSEOUT_RUN_STAGE_SHA256": "a" * 64,
        "CLOSEOUT_RUN_STAGE_HELPER_FD": "102",
        "CLOSEOUT_RUN_STAGE_HELPER_SHA256": "b" * 64,
        "CLOSEOUT_RUN_STAGE_ZIP_FD": "103",
        "CLOSEOUT_RUN_STAGE_ZIP_SHA256": "c" * 64,
        "CLOSEOUT_SEALED_TOOLS_DIR": str(run / "tools"),
    })


def standard_run(root, sequence="09"):
    return root / "plans/evidence/closeout" / f"20261129T000000Z-{sequence}"


def test_inherited_finish_binds_origin_without_disk_checker(tmp_path):
    root = tmp_path / "repo"
    run = standard_run(root)
    run.mkdir(parents=True)
    environment = inherited_finish_environment(run)
    receipt = tmp_path / "receipt.json"
    with mock.patch.object(newrun, "public_environment", return_value=environment), \
            mock.patch.object(newrun.subprocess, "run", return_value=completed()) as invoke:
        assert newrun.main(("finish-staged", str(run), "--root", str(root),
                            "--receipt", str(receipt),
                            "--receipt-sha256", "d" * 64)) == 0
    assert invoke.call_args.kwargs["pass_fds"] == (101, 102, 103)
    assert invoke.call_args.kwargs["env"] is environment
    assert invoke.call_args.args[0][-6:] == (
        "final", "--staged", "--receipt", str(receipt), "--receipt-sha256", "d" * 64)


def test_inherited_finish_spawn_failure_is_structured_without_disk_fallback(
        tmp_path, capsys):
    root = tmp_path / "repo"
    run = standard_run(root)
    run.mkdir(parents=True)
    environment = inherited_finish_environment(run)
    receipt = tmp_path / "receipt.json"
    with mock.patch.object(newrun, "public_environment", return_value=environment), \
            mock.patch.object(newrun.subprocess, "run",
                              side_effect=OSError("injected inherited spawn failure")) as invoke, \
            mock.patch.object(newrun, "_ordinary_finish") as fallback:
        assert newrun.main(("finish-staged", str(run), "--root", str(root),
                            "--receipt", str(receipt),
                            "--receipt-sha256", "d" * 64)) == 2
    assert capsys.readouterr().out.splitlines() == [
        "error=fresh_controlled_finish_failed=injected inherited spawn failure",
        "final_staged_result=FAIL",
    ]
    invoke.assert_called_once()
    fallback.assert_not_called()


@pytest.mark.parametrize("damage", ("cross-run", "tools", "layout"))
def test_inherited_finish_rejects_unbound_origin_before_spawn(tmp_path, damage):
    root = tmp_path / "repo"
    run = standard_run(root)
    environment = inherited_finish_environment(run)
    if damage == "cross-run":
        environment["CLOSEOUT_RUN_STAGE_ORIGIN"] = str(standard_run(root, "10"))
    elif damage == "tools":
        environment["CLOSEOUT_SEALED_TOOLS_DIR"] = str(standard_run(root, "10") / "tools")
    else:
        run = root / "elsewhere" / run.name
        environment = inherited_finish_environment(run)
    run.mkdir(parents=True)
    (run / "tools").mkdir()
    (run / "tools/closeout_check.py").write_bytes(b"# disk decoy\n")
    with mock.patch.object(newrun, "public_environment", return_value=environment), \
            mock.patch.object(newrun.subprocess, "run") as invoke:
        assert newrun.main(("finish-staged", str(run), "--root", str(root),
                            "--receipt", str(tmp_path / "receipt.json"),
                            "--receipt-sha256", "d" * 64)) == 2
    invoke.assert_not_called()


def test_newrun_finish_staged_uses_isolated_python(tmp_path):
    root = tmp_path / "repo"
    run = root / "run"
    run.mkdir(parents=True)
    checker = run / "tools/closeout_check.py"
    checker.parent.mkdir()
    checker.write_bytes(b"# controlled\n")
    receipt = tmp_path / "receipt.json"
    digest = "a" * 64
    payload = finish_identity_payload()
    rebuilt = (b"authenticated ZIP bytes", [{"name": "closeout_check.py"}])
    sealed = fake_finish_snapshot()
    events = []

    def load(path, expected):
        events.append("receipt")
        assert (path, expected) == (receipt, digest)
        return payload

    def authenticate(candidate, **paths):
        events.append("authenticate")
        assert candidate is payload
        assert paths == {"root": root, "run": run}
        return rebuilt

    def create(*args, **kwargs):
        events.append("snapshot")
        assert kwargs["archive"] is rebuilt
        return sealed

    def spawn(*_args, **_kwargs):
        events.append("spawn")
        return completed()

    with mock.patch.object(newrun, "receipt_path", return_value=receipt) as locate, \
            mock.patch.object(newrun, "load_receipt", load), \
            mock.patch.object(newrun, "authenticate_execution_receipt", authenticate), \
            mock.patch.object(newrun, "create_execution_snapshot", create), \
            mock.patch.object(newrun, "close_execution_snapshot") as close, \
            mock.patch.object(newrun.subprocess, "run", side_effect=spawn) as invoke:
        assert newrun.main(("finish-staged", str(run), "--root", str(root),
                            "--receipt", str(receipt), "--receipt-sha256", digest)) == 0
    controlled = newrun.launch_environment(runlib.public_environment(), sealed, run)
    expected = runlib.python_command(checker, "final", "--staged", "--receipt", str(receipt),
                                     "--receipt-sha256", digest, environment=controlled)
    assert invoke.call_args.args[0] == expected
    assert invoke.call_args.kwargs["env"] == controlled
    assert invoke.call_args.kwargs["pass_fds"] == (101, 102, 103)
    locate.assert_called_once_with(str(receipt), run=run)
    assert events == ["receipt", "authenticate", "snapshot", "spawn"]
    close.assert_called_once_with(sealed)


@pytest.mark.parametrize("checker_returncode", (0, 1))
def test_plain_finish_close_failure_preserves_completed_checker_result(
        tmp_path, capsys, checker_returncode):
    root, run = tmp_path / "repo", tmp_path / "repo/run"
    run.mkdir(parents=True)
    receipt = tmp_path / "receipt.json"
    sealed = fake_finish_snapshot()
    completed_result = subprocess.CompletedProcess((), checker_returncode)
    with mock.patch.object(newrun, "receipt_path", return_value=receipt), \
            mock.patch.object(newrun, "load_receipt",
                              return_value=finish_identity_payload()), \
            mock.patch.object(newrun, "authenticate_execution_receipt",
                              return_value=(b"authenticated ZIP bytes", [])), \
            mock.patch.object(newrun, "create_execution_snapshot", return_value=sealed), \
            mock.patch.object(newrun, "close_execution_snapshot",
                              side_effect=OSError("injected close failure")) as close, \
            mock.patch.object(newrun.subprocess, "run",
                              return_value=completed_result) as invoke:
        assert newrun.main(("finish-staged", str(run), "--root", str(root),
                            "--receipt", str(receipt),
                            "--receipt-sha256", "a" * 64)) == checker_returncode
    close.assert_called_once_with(sealed)
    invoke.assert_called_once()
    captured = capsys.readouterr()
    assert captured.out == ""
    assert "final_staged_result=PASS" not in captured.out + captured.err
    assert "error=close_execution_snapshot_failed=injected close failure" in captured.err


@pytest.mark.parametrize("checker_returncode,marker", (
    (0, "final_staged_result=PASS"),
    (7, "checker_result=FAIL"),
))
def test_plain_finish_real_child_result_survives_close_and_stderr_failures(
        tmp_path, capfd, checker_returncode, marker):
    root, run = tmp_path / "repo", tmp_path / "repo/run"
    run.mkdir(parents=True)
    receipt = tmp_path / "receipt.json"
    sealed = fake_finish_snapshot()
    real_run = subprocess.run
    child = (sys.executable, "-I", "-B", "-c",
             f"print({marker!r}); raise SystemExit({checker_returncode})")

    def spawn(*_args, **kwargs):
        return real_run(child, cwd=kwargs["cwd"], env=kwargs["env"], check=False)

    broken_stderr = mock.Mock()
    broken_stderr.write.side_effect = BrokenPipeError("injected stderr failure")
    with mock.patch.object(newrun, "receipt_path", return_value=receipt), \
            mock.patch.object(newrun, "load_receipt",
                              return_value=finish_identity_payload()), \
            mock.patch.object(newrun, "authenticate_execution_receipt",
                              return_value=(b"authenticated ZIP bytes", [])), \
            mock.patch.object(newrun, "create_execution_snapshot", return_value=sealed), \
            mock.patch.object(newrun, "close_execution_snapshot",
                              side_effect=OSError("injected close failure")), \
            mock.patch.object(newrun.subprocess, "run", side_effect=spawn), \
            mock.patch.object(newrun.sys, "stderr", broken_stderr):
        assert newrun.main(("finish-staged", str(run), "--root", str(root),
                            "--receipt", str(receipt),
                            "--receipt-sha256", "a" * 64)) == checker_returncode
    captured = capfd.readouterr()
    assert captured.out.splitlines() == [marker]
    assert captured.err == ""
    if checker_returncode == 0:
        assert "final_staged_result=FAIL" not in captured.out + captured.err
    broken_stderr.write.assert_called()


def test_plain_finish_base_exception_close_preserves_checker_result(tmp_path, capsys):
    root, run = tmp_path / "repo", tmp_path / "repo/run"
    run.mkdir(parents=True)
    receipt = tmp_path / "receipt.json"
    sealed = fake_finish_snapshot()
    with mock.patch.object(newrun, "receipt_path", return_value=receipt), \
            mock.patch.object(newrun, "load_receipt",
                              return_value=finish_identity_payload()), \
            mock.patch.object(newrun, "authenticate_execution_receipt",
                              return_value=(b"authenticated ZIP bytes", [])), \
            mock.patch.object(newrun, "create_execution_snapshot", return_value=sealed), \
            mock.patch.object(newrun, "close_execution_snapshot",
                              side_effect=KeyboardInterrupt("injected close interrupt")), \
            mock.patch.object(newrun.subprocess, "run",
                              return_value=subprocess.CompletedProcess((), 0)):
        assert newrun.main(("finish-staged", str(run), "--root", str(root),
                            "--receipt", str(receipt),
                            "--receipt-sha256", "a" * 64)) == 0
    captured = capsys.readouterr()
    assert captured.out == ""
    assert "final_staged_result=FAIL" not in captured.out + captured.err
    assert "error=close_execution_snapshot_failed=injected close interrupt" in captured.err


def test_plain_finish_primary_and_cleanup_failures_are_structured_at_main(
        tmp_path, capsys):
    root, run = tmp_path / "repo", tmp_path / "repo/run"
    run.mkdir(parents=True)
    receipt = tmp_path / "receipt.json"
    sealed = fake_finish_snapshot()
    primary = OSError("injected primary spawn failure")
    close_failure = RuntimeError("injected cleanup failure")
    with mock.patch.object(newrun, "receipt_path", return_value=receipt), \
            mock.patch.object(newrun, "load_receipt",
                              return_value=finish_identity_payload()), \
            mock.patch.object(newrun, "authenticate_execution_receipt",
                              return_value=(b"authenticated ZIP bytes", [])), \
            mock.patch.object(newrun, "create_execution_snapshot", return_value=sealed), \
            mock.patch.object(newrun, "close_execution_snapshot",
                              side_effect=close_failure), \
            mock.patch.object(newrun.subprocess, "run", side_effect=primary):
        assert newrun.main(("finish-staged", str(run), "--root", str(root),
                            "--receipt", str(receipt),
                            "--receipt-sha256", "a" * 64)) == 2
    assert capsys.readouterr().out.splitlines() == [
        "error=fresh_controlled_finish_failed=injected primary spawn failure",
        "final_staged_result=FAIL",
    ]
    assert_close_diagnostic(primary, close_failure)


@pytest.mark.parametrize("broken_repr", (False, True))
def test_plain_finish_primary_base_exception_survives_close_base_exception(
        tmp_path, monkeypatch, capsys, broken_repr):
    root, run = tmp_path / "repo", tmp_path / "repo/run"
    run.mkdir(parents=True)
    receipt = tmp_path / "receipt.json"
    sealed = fake_finish_snapshot()
    primary = KeyboardInterrupt("injected primary interrupt")
    close_failure = subprocess.SubprocessError("injected broken-repr close exception") \
        if broken_repr else BaseException("injected close base exception")
    repr_calls = inject_broken_repr(monkeypatch, close_failure, broken_repr)
    with mock.patch.object(newrun, "receipt_path", return_value=receipt), \
            mock.patch.object(newrun, "load_receipt",
                              return_value=finish_identity_payload()), \
            mock.patch.object(newrun, "authenticate_execution_receipt",
                              return_value=(b"authenticated ZIP bytes", [])), \
            mock.patch.object(newrun, "create_execution_snapshot", return_value=sealed), \
            mock.patch.object(newrun, "close_execution_snapshot",
                              side_effect=close_failure) as close, \
            mock.patch.object(newrun.subprocess, "run", side_effect=primary):
        with pytest.raises(KeyboardInterrupt) as raised:
            newrun._ordinary_finish(root, run, run / "tools/closeout_check.py",
                                    str(receipt), "a" * 64, runlib.public_environment())
    assert raised.value is primary
    close.assert_called_once_with(sealed)
    if broken_repr:
        assert primary.__notes__ == [CLOSE_FAILURE_FALLBACK]
    else:
        assert_close_diagnostic(primary, close_failure)
    assert_repr_injected(repr_calls, close_failure, broken_repr)
    assert "final_staged_result=PASS" not in capsys.readouterr().out


def test_plain_finish_primary_spawn_failure_survives_close_failure(tmp_path, capsys):
    root, run = tmp_path / "repo", tmp_path / "repo/run"
    run.mkdir(parents=True)
    receipt = tmp_path / "receipt.json"
    sealed = fake_finish_snapshot()
    primary = OSError("injected spawn failure")
    close_failure = RuntimeError("injected close failure")
    with mock.patch.object(newrun, "receipt_path", return_value=receipt), \
            mock.patch.object(newrun, "load_receipt",
                              return_value=finish_identity_payload()), \
            mock.patch.object(newrun, "authenticate_execution_receipt",
                              return_value=(b"authenticated ZIP bytes", [])), \
            mock.patch.object(newrun, "create_execution_snapshot", return_value=sealed), \
            mock.patch.object(newrun, "close_execution_snapshot",
                              side_effect=close_failure), \
            mock.patch.object(newrun.subprocess, "run", side_effect=primary):
        with pytest.raises(OSError) as raised:
            newrun._ordinary_finish(root, run, run / "tools/closeout_check.py",
                                    str(receipt), "a" * 64, runlib.public_environment())
    assert raised.value is primary
    assert_close_diagnostic(raised.value, close_failure)
    assert "final_staged_result=PASS" not in capsys.readouterr().out


def test_plain_finish_missing_receipt_reports_receipt_failure_without_spawn(tmp_path, capsys):
    root, run = tmp_path / "repo", tmp_path / "repo/run"
    run.mkdir(parents=True)
    receipt = tmp_path / "missing.json"
    with mock.patch.object(newrun.subprocess, "run") as invoke:
        assert newrun.main(("finish-staged", str(run), "--root", str(root),
                            "--receipt", str(receipt), "--receipt-sha256", "a" * 64)) == 2
    assert capsys.readouterr().out.splitlines() == [
        f"error=fresh_staged_receipt_invalid=[Errno 2] No such file or directory: '{receipt}'",
        "final_staged_result=FAIL",
    ]
    invoke.assert_not_called()


@pytest.mark.parametrize("value", ([], None))
def test_plain_finish_non_object_receipt_never_spawns_checker(
        tmp_path, capsys, value):
    root, run = tmp_path / "repo", tmp_path / "repo/run"
    run.mkdir(parents=True)
    receipt = tmp_path / "receipt.json"
    digest = write_receipt(receipt, value)
    with mock.patch.object(newrun, "authenticate_execution_receipt") as authenticate, \
            mock.patch.object(newrun, "create_execution_snapshot") as create, \
            mock.patch.object(newrun.subprocess, "run") as invoke:
        assert newrun.main(("finish-staged", str(run), "--root", str(root),
                            "--receipt", str(receipt),
                            "--receipt-sha256", digest)) == 2
    assert capsys.readouterr().out.splitlines() == [
        "error=fresh_staged_receipt_invalid=staged_receipt_format_mismatch",
        "final_staged_result=FAIL",
    ]
    authenticate.assert_not_called()
    create.assert_not_called()
    invoke.assert_not_called()


def test_plain_finish_null_command_inputs_never_spawns_checker(tmp_path, capsys):
    root, run = tmp_path / "repo", tmp_path / "repo/run"
    run.mkdir(parents=True)
    payload = {"format": receipts.RECEIPT_FORMAT, "post_stage_status": "PASS",
               "exit_code": 0, "post_stage_errors": [], "source_raw07": False,
               "command_inputs": None}
    receipt = tmp_path / "receipt.json"
    digest = write_receipt(receipt, {
        "payload": payload,
        "payload_sha256": sha256(runlib.canonical_json(payload)).hexdigest(),
    })
    with mock.patch.object(newrun, "authenticate_execution_receipt") as authenticate, \
            mock.patch.object(newrun, "create_execution_snapshot") as create, \
            mock.patch.object(newrun.subprocess, "run") as invoke:
        assert newrun.main(("finish-staged", str(run), "--root", str(root),
                            "--receipt", str(receipt),
                            "--receipt-sha256", digest)) == 2
    assert capsys.readouterr().out.splitlines() == [
        "error=fresh_staged_receipt_invalid=staged_receipt_command_inputs_not_list",
        "final_staged_result=FAIL",
    ]
    authenticate.assert_not_called()
    create.assert_not_called()
    invoke.assert_not_called()


def test_plain_finish_authentication_failure_never_spawns_checker(tmp_path):
    root, run = tmp_path / "repo", tmp_path / "repo/run"
    run.mkdir(parents=True)
    receipt = tmp_path / "receipt.json"
    with mock.patch.object(newrun, "receipt_path", return_value=receipt), \
            mock.patch.object(newrun, "load_receipt", return_value=finish_identity_payload()), \
            mock.patch.object(newrun, "authenticate_execution_receipt",
                              side_effect=RuntimeError("invalid execution identity")), \
            mock.patch.object(newrun, "create_execution_snapshot") as create, \
            mock.patch.object(newrun.subprocess, "run") as invoke:
        assert newrun.main(("finish-staged", str(run), "--root", str(root),
                            "--receipt", str(receipt), "--receipt-sha256", "a" * 64)) == 2
    create.assert_not_called()
    invoke.assert_not_called()


def test_plain_finish_snapshot_failure_never_spawns_checker(tmp_path, capsys):
    root, run = tmp_path / "repo", tmp_path / "repo/run"
    run.mkdir(parents=True)
    receipt = tmp_path / "receipt.json"
    with mock.patch.object(newrun, "receipt_path", return_value=receipt), \
            mock.patch.object(newrun, "load_receipt", return_value=finish_identity_payload()), \
            mock.patch.object(newrun, "authenticate_execution_receipt",
                              return_value=(b"authenticated ZIP", [])), \
            mock.patch.object(newrun, "create_execution_snapshot",
                              side_effect=RuntimeError("injected snapshot failure")) as create, \
            mock.patch.object(newrun.subprocess, "run") as invoke:
        assert newrun.main(("finish-staged", str(run), "--root", str(root),
                            "--receipt", str(receipt), "--receipt-sha256", "a" * 64)) == 2
    create.assert_called_once()
    invoke.assert_not_called()
    assert capsys.readouterr().out.splitlines() == [
        "error=fresh_controlled_finish_failed=injected snapshot failure",
        "final_staged_result=FAIL",
    ]


def test_plain_finish_spawn_failure_closes_every_snapshot_fd(tmp_path):
    root, run = tmp_path / "repo", tmp_path / "repo/run"
    run.mkdir(parents=True)
    descriptors = tuple(os.memfd_create(f"finish-spawn-failure-{index}")
                        for index in range(3))
    sealed = fake_finish_snapshot(descriptors)
    receipt = tmp_path / "receipt.json"
    try:
        with mock.patch.object(newrun, "receipt_path", return_value=receipt), \
                mock.patch.object(newrun, "load_receipt",
                                  return_value=finish_identity_payload()), \
                mock.patch.object(newrun, "authenticate_execution_receipt",
                                  return_value=(b"ZIP", [])), \
                mock.patch.object(newrun, "create_execution_snapshot", return_value=sealed), \
                mock.patch.object(newrun.subprocess, "run",
                                  side_effect=OSError("injected spawn failure")) as invoke:
            assert newrun.main(("finish-staged", str(run), "--root", str(root),
                                "--receipt", str(receipt),
                                "--receipt-sha256", "a" * 64)) == 2
        assert invoke.call_args.kwargs["pass_fds"] == descriptors
        for descriptor in descriptors:
            with pytest.raises(OSError) as failure:
                os.fstat(descriptor)
            assert failure.value.errno == errno.EBADF
    finally:
        for component in (sealed, sealed["helper"], sealed["python_zip"]):
            if component["fd"] is not None:
                os.close(component["fd"])


def test_checks_git_show_and_markdown_use_controlled_commands(tmp_path):
    name = "plans/evidence/closeout/archived/report.md"
    with mock.patch.multiple(checks, FRESH_RUN=False, ARCHIVES={"archived": "a" * 40},
                             baseline_entries=mock.Mock(return_value={}),
                             archive_paths=mock.Mock(return_value={name}),
                             archive_ids=mock.Mock(return_value=["archived"]),
                             scan_archive=mock.Mock(return_value=({name}, [])),
                             read_regular=mock.Mock(return_value=b"archive\n"),
                             git=mock.Mock(return_value=completed())):
        with mock.patch.object(checks.subprocess, "run",
                               return_value=completed(b"archive\n")) as invoke:
            assert checks.check_archives() == []
    assert_controlled_call(invoke, runlib.git_command("show", "a" * 40 + ":" + str(name)))

    required = [f"--require={name}" for name in sorted(checks.MARKDOWN_PASS_INPUTS)]
    with mock.patch.object(checks.subprocess, "run", return_value=completed()) as invoke:
        assert checks.markdown() == []
    expected = runlib.python_command(checks.RUN / "tools/markdown_check.py", *required)
    assert_controlled_call(invoke, expected)


def test_attempt_and_supervisor_use_fixed_bash_and_python(tmp_path):
    body = tmp_path / "body.sh"
    with mock.patch.object(attempt_runtime, "run_supervised", return_value=(0, False)) as invoke:
        assert attempt_runtime.execute_body(body, "environment", tmp_path, 2.0) == (0, b"", False)
    command = invoke.call_args.args[0]
    assert command == ("/bin/bash", str(body), "--body", "environment")
    assert "BASH_ENV" not in invoke.call_args.args[3]

    body.write_text("printf supervised-body", encoding="utf-8")
    recorded = tmp_path / "inner-command.json"
    real_popen = supervisor.subprocess.Popen

    def recording_popen(*args, **kwargs):
        recorded.write_text(json.dumps({"args": args[0], "env": kwargs["env"]}),
                            encoding="utf-8")
        return real_popen(*args, **kwargs)

    with mock.patch.object(supervisor.subprocess, "Popen", recording_popen):
        with (tmp_path / "capture").open("w+b") as captured:
            assert supervisor.run_supervised(("/bin/bash", str(body)), tmp_path, 2.0,
                                             runlib.public_environment(),
                                             captured.fileno()) == (0, False)
            captured.seek(0)
            assert captured.read() == b"supervised-body"
    invocation = json.loads(recorded.read_text(encoding="utf-8"))
    helper = str(Path(supervisor.__file__).resolve(strict=True))
    assert invocation["args"][:5] == [runlib.TRUSTED_PYTHON, "-I", "-B", "-c",
                                     runlib.PYTHON_RUNNER]
    assert invocation["args"][5] == helper
    assert invocation["args"][-3:] == ["--", "/bin/bash", str(body)]
    assert invocation["env"] == runlib.public_environment()

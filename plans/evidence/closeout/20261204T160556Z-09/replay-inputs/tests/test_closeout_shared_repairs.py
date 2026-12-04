#!/usr/bin/env python3
"""Regression controls for head reconciliation, lifecycle, binding, and FIFOs."""
from hashlib import sha256
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
from types import SimpleNamespace

import pytest

sys.dont_write_bytecode = True
PROJECT = Path(__file__).resolve().parents[1]
TOOLS = PROJECT / "tools"
PARSERS = PROJECT / "plans/evidence/closeout/20261128T073900Z-05/tools"
sys.path.insert(0, str(TOOLS))
sys.path.append(str(PARSERS))

import closeout_checks as checks
import closeout_config as config
import closeout_fresh as fresh
import closeout_fresh_staging
import closeout_heads as heads
import closeout_manifest as manifest_checks
import closeout_state as state
import markdown_check as markdown

EXPECTED_MARKDOWN = frozenset({
    "plans/003-resilience-and-recovery.md",
    "plans/005-performance-and-release.md",
    "plans/006-delivery-assurance.md",
    "plans/007-production-equivalence-and-rollout.md",
    "plans/README.md",
    "plans/TODO.md",
    "plans/adr/006-performance-and-release-gates.md",
})


FRESH_MARKDOWN = frozenset({
    "plans/001-requirements-and-contracts.md",
    "plans/002-architecture-and-journal.md",
    "plans/003-resilience-and-recovery.md",
    "plans/004-snapshot-and-time-travel.md",
    "plans/005-performance-and-release.md",
    "plans/006-delivery-assurance.md",
    "plans/007-production-equivalence-and-rollout.md",
    "plans/README.md",
    "plans/TODO.md",
    "plans/adr/001-linux-native-and-fuse.md",
    "plans/adr/002-on-disk-format-and-wal.md",
    "plans/adr/003-resilience-and-recovery.md",
    "plans/adr/004-cow-snapshot-lifecycle.md",
    "plans/adr/005-time-travel-and-rollback.md",
    "plans/adr/006-performance-and-release-gates.md",
    "plans/evidence/README.md",
})


def expected_markdown():
    """Markdown closure of whichever manifest generation config binds to."""
    return FRESH_MARKDOWN if config.FRESH_RUN else EXPECTED_MARKDOWN


def test_common_ignores_public_active_stage(monkeypatch):
    calls = []
    monkeypatch.setenv("CLOSEOUT_ACTIVE_STAGE", "preflight")
    for name in ("check_paths", "check_archives", "check_manifest", "check_text",
                 "markdown"):
        monkeypatch.setattr(checks, name, lambda: [])
    def reconcile(**kwargs):
        calls.append(kwargs)
        return []
    monkeypatch.setattr(checks, "validate_heads", reconcile)
    monkeypatch.setattr(fresh, "check_starting_inputs", lambda: [])
    monkeypatch.setattr(fresh, "pass_claim", lambda: None)
    monkeypatch.setattr(fresh, "unexecuted_errors", lambda allow=False: [])
    assert checks.common() == []
    assert calls == [{}]


def test_gate_cli_ignores_public_active_stage(monkeypatch):
    import closeout_check as cli
    calls = []
    monkeypatch.setenv("CLOSEOUT_ACTIVE_STAGE", "verify")
    monkeypatch.setattr(cli, "validate_log", lambda _name: ({}, []))
    def reconcile(**kwargs):
        calls.append(kwargs)
        return []
    monkeypatch.setattr(cli, "validate_heads", reconcile)
    assert cli.main(["gate", config.STAGE_LOGS["verify"]]) == 0
    assert calls == [{}]


def test_stale_stage_cannot_be_hidden(monkeypatch):
    expected = {"format": config.HEAD_FORMAT, "trust": config.HEAD_TRUST_NOTE,
                "stages": {stage: {"attempt": 1} for stage in config.STAGE_LOGS}}
    actual = json.loads(json.dumps(expected))
    actual["stages"]["verify"]["attempt"] = 0
    monkeypatch.setattr(heads, "heads_exist", lambda: True)
    monkeypatch.setattr(heads, "read_regular", lambda _path: heads.head_bytes(actual))
    monkeypatch.setattr(heads, "build_heads", lambda: expected)
    monkeypatch.setenv("CLOSEOUT_ACTIVE_STAGE", "verify")
    errors = heads.validate_heads()
    assert "execution_heads_stale=verify" in errors


def test_active_suffix_does_not_hide_sealed_prefix_damage():
    name = config.STAGE_LOGS["environment"]
    header = (b"attempt=1\nstage=environment\nstarted_at_utc=2099-01-01T00:00:00Z\n"
              b"content_snapshot_sha256=" + b"0" * 64 + b"\n"
              b"previous_attempt_sha256=none\ninputs=-\nindex_sha256=-\n")
    sealed, parsed = heads.sealed_head_input(name, header)
    assert sealed == b"" and parsed["errors"] == []
    damaged = b"unverified legacy prefix\n" + header
    sealed, parsed = heads.sealed_head_input(name, damaged)
    assert sealed == damaged and parsed["errors"]


def test_initial_failure_and_interruption_states_are_not_pass():
    assert state.manifest_state_errors(state.planned_manifest_state()) == []
    assert state.manifest_state_errors(state.initialized_manifest_state()) == []
    assert state.manifest_state_errors(state.failed_manifest_state()) == []
    interrupted = state.failed_manifest_state(interrupted=True)
    assert state.manifest_state_errors(interrupted) == []
    for document in (state.planned_manifest_state(), state.initialized_manifest_state(),
                     state.failed_manifest_state(), interrupted):
        assert not state.is_current_pass(document)
        assert document["run_valid"] is False
        assert document["current_evidence_valid"] is False
        assert document["stale"] is True
    bad_initial = state.planned_manifest_state() | {"stale": False}
    assert state.manifest_state_errors(bad_initial)


def test_pass_requires_successful_sealed_finish():
    passed = state.passed_manifest_state()
    assert state.finish_proof_errors(passed, ()) == []
    assert state.finish_proof_errors(passed) == ["manifest_pass_finish_proof_missing"]
    failed = state.finish_proof_errors(passed, ("raw_latest_not_zero=raw/07",))
    assert failed == ["manifest_pass_without_successful_finish=raw_latest_not_zero=raw/07"]
    interrupted = state.finish_proof_errors(passed, ("raw_missing_sealed_attempt=raw/07",))
    assert interrupted


def test_manifest_pass_invokes_final_finish_proof(monkeypatch):
    document = json.dumps(state.passed_manifest_state()).encode() + b"\n"
    calls = []
    monkeypatch.setattr(manifest_checks, "archive_ids", lambda *args: ())
    monkeypatch.setattr(manifest_checks, "read_regular", lambda _path: document)
    monkeypatch.setattr(manifest_checks, "check_manifest_semantics", lambda _data: [])
    monkeypatch.setattr(manifest_checks, "outer_staging_paths", lambda: frozenset())
    def validate(name, current=False):
        calls.append((name, current))
        return {}, ["raw_latest_not_zero=raw/07-final-state.txt"]
    monkeypatch.setattr(manifest_checks, "validate_log", validate)
    if config.FRESH_RUN:
        errors = manifest_checks.pass_finish_errors(state.passed_manifest_state())
    else:
        errors = manifest_checks.check_manifest()
    assert calls == [(config.STAGE_LOGS["precommit"], True)]
    assert any(error.startswith("manifest_pass_without_successful_finish=")
               for error in errors)


def test_final_gate_rejects_planned_manifest(monkeypatch):
    document = json.dumps(state.planned_manifest_state()).encode() + b"\n"
    monkeypatch.setattr(manifest_checks, "read_regular", lambda _path: document)
    assert manifest_checks.require_current_pass() == ["manifest_final_state_not_valid_pass"]


def test_final_gate_pass_invokes_final_finish_proof(monkeypatch):
    document = json.dumps(state.passed_manifest_state()).encode() + b"\n"
    calls = []
    monkeypatch.setattr(manifest_checks, "read_regular", lambda _path: document)
    def validate(name, current=False):
        calls.append((name, current))
        return {}, ["raw_latest_not_zero=raw/07-final-state.txt"]
    monkeypatch.setattr(manifest_checks, "validate_log", validate)
    assert manifest_checks.require_current_pass() == [
        "manifest_pass_without_successful_finish="
        "raw_latest_not_zero=raw/07-final-state.txt"
    ]
    assert calls == [(config.STAGE_LOGS["precommit"], True)]


def write_required_documents(root):
    for name in EXPECTED_MARKDOWN:
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"# {Path(name).stem}\n", encoding="utf-8")


def test_all_markdown_inputs_are_indexed_snapshotted_and_staged(monkeypatch):
    expected = expected_markdown()
    assert config.MARKDOWN_PASS_INPUTS == expected
    monkeypatch.setattr(config, "archive_paths", lambda: frozenset())
    assert expected <= config.index_paths()
    assert expected <= config.snapshot_paths()
    monkeypatch.setattr(config, "head_tree_paths", lambda: frozenset())
    monkeypatch.setattr(config, "git_lines", lambda *args: [])
    assert expected <= config.outer_staging_paths()


def test_markdown_content_change_changes_snapshot(tmp_path):
    write_required_documents(tmp_path)
    before = config.digest_file_set(EXPECTED_MARKDOWN, root=tmp_path)
    target = tmp_path / "plans/TODO.md"
    target.write_bytes(target.read_bytes() + b"bound change\n")
    after = config.digest_file_set(EXPECTED_MARKDOWN, root=tmp_path)
    assert before != after
    encoded = str(target.relative_to(tmp_path)).encode()
    assert len(encoded) > 0 and sha256(target.read_bytes()).hexdigest() != sha256(b"").hexdigest()


def test_common_markdown_command_binds_required_paths(monkeypatch):
    commands = []
    def run(command, cwd=None, env=None, pass_fds=()):
        assert pass_fds == ()
        commands.append((command, cwd, env))
        return SimpleNamespace(returncode=0)
    monkeypatch.setattr(checks.subprocess, "run", run)
    assert checks.markdown() == []
    command, cwd, environment = commands[0]
    required = {item[len("--require="):] for item in command
                if item.startswith("--require=")}
    assert required == expected_markdown()
    assert command[:2] == ("/usr/bin/python3", "-I")
    assert cwd == checks.ROOT and environment == checks.public_environment()


def test_exact_staging_requires_all_markdown_inputs(monkeypatch):
    new = frozenset({str(config.RUN_REL / "manifest.json")})
    outer = frozenset({str(config.README)}) | new | expected_markdown()
    monkeypatch.setattr(config, "BASE", config.BASE)
    monkeypatch.setattr(checks, "new_paths", lambda: new)
    monkeypatch.setattr(checks, "outer_staging_paths", lambda: outer)
    def lines(*args):
        if args[:2] == ("rev-parse", "HEAD"):
            return [config.BASE]
        if args[:1] == ("ls-tree",):
            return []
        raise AssertionError(args)
    def git(*args, cwd=None):
        del cwd
        if args[:3] == ("diff", "--cached", "--name-only"):
            output = "\0".join(sorted(outer)) + "\0"
        elif args[:2] in (("diff", "--name-only"), ("ls-files", "--others")):
            output = ""
        elif args[:2] == ("diff", "--cached"):
            output = ""
        else:
            raise AssertionError(args)
        return SimpleNamespace(returncode=0, stdout=output)
    def git_bytes(*args, **kwargs):
        del kwargs
        if args[1:7] == ("--no-optional-locks", "diff", "--cached",
                         "--name-only", "-z", "--no-renames"):
            output = ("\0".join(sorted(outer)) + "\0").encode()
        elif args[1:3] in (("--no-optional-locks", "diff"),
                           ("--no-optional-locks", "ls-files")):
            output = b""
        else:
            raise AssertionError(args)
        return SimpleNamespace(returncode=0, stdout=output, stderr=b"")
    monkeypatch.setattr(checks, "git_lines", lines)
    monkeypatch.setattr(checks, "git", git)
    monkeypatch.setattr(closeout_fresh_staging, "git_lines", lines)
    monkeypatch.setattr(closeout_fresh_staging, "git", git)
    monkeypatch.setattr(closeout_fresh_staging, "head_tree_paths",
                        lambda: frozenset())
    monkeypatch.setattr(closeout_fresh_staging, "outer_staging_paths",
                        lambda: outer)
    monkeypatch.setattr(closeout_fresh_staging, "git_bytes", git_bytes)
    assert checks.staging("staged") == []


def test_markdown_pass_requires_the_exact_bound_documents(tmp_path, capsys):
    write_required_documents(tmp_path)
    assert markdown.check(tmp_path, sorted(EXPECTED_MARKDOWN)) == 0
    missing = tmp_path / "plans/TODO.md"
    missing.unlink()
    assert markdown.check(tmp_path, sorted(EXPECTED_MARKDOWN)) == 1
    assert "markdown_required_input_missing=plans/TODO.md" in capsys.readouterr().out


def test_regular_open_has_nofollow_and_nonblocking(tmp_path, monkeypatch):
    path = tmp_path / "regular"
    path.write_bytes(b"data")
    observed = []
    real_open = os.open
    def recording_open(file, flags, *args):
        observed.append(flags)
        return real_open(file, flags, *args)
    monkeypatch.setattr(config.os, "open", recording_open)
    assert config.read_regular(path) == b"data"
    assert observed and observed[0] & os.O_NOFOLLOW
    assert observed[0] & os.O_NONBLOCK


def test_lstat_open_fifo_race_fails_without_blocking(tmp_path):
    fifo = tmp_path / "race-fifo"
    os.mkfifo(fifo)
    program = r'''
import os, stat, sys
from pathlib import Path
from types import SimpleNamespace
from unittest import mock
sys.path.insert(0, sys.argv[2])
import closeout_config as config
regular = SimpleNamespace(st_mode=stat.S_IFREG)
with mock.patch.object(Path, "lstat", return_value=regular):
    try:
        config.read_regular(Path(sys.argv[1]))
    except RuntimeError as exc:
        raise SystemExit(0 if "not_a_regular_file" in str(exc) else 3)
raise SystemExit(4)
'''
    result = subprocess.run((sys.executable, "-c", program, str(fifo), str(TOOLS)),
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=3)
    assert result.returncode == 0, result.stderr.decode("utf-8", "replace")

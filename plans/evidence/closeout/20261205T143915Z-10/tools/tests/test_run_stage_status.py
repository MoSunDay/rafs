"""Shell-level status preservation and owner propagation controls."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess

import pytest

SOURCE = Path(__file__).resolve().parents[2]
CHECKER = r'''#!/usr/bin/env python3
import json
import os
from pathlib import Path
import sys

mode = sys.argv[1] if len(sys.argv) > 1 else "missing"
event = {"mode": mode, "args": sys.argv[2:],
         "owner": os.environ.get("CLOSEOUT_ATTEMPT_OWNER"),
         "run": os.environ.get("CLOSEOUT_RUN"), "cwd": os.getcwd(),
         "check": str(Path(__file__).resolve()),
         "recover_orphan": os.environ.get("CLOSEOUT_ATTEMPT_RECOVER_ORPHAN"),
         "body_status": os.environ.get("CLOSEOUT_RUN_BODY_STATUS")}
with open(os.environ["CHECK_EVENTS"], "a", encoding="utf-8") as stream:
    stream.write(json.dumps(event, sort_keys=True) + "\n")
if mode == "prepare":
    raw = Path(os.environ["CLOSEOUT_RUN"]) / "raw/01-environment.txt"
    raw.parent.mkdir(parents=True, exist_ok=True)
    raw.touch()
if mode == "run-body" and os.environ.get("DELETE_CHECK"):
    Path(__file__).unlink()
raise SystemExit(int(os.environ.get({
    "begin": "BEGIN_RC", "recover-begin": "RECOVER_RC",
    "run-body": "BODY_RC", "finish": "FINISH_RC"}.get(mode, "OTHER_RC"), "0")))
'''

STAGE_CHECKER = r'''#!/usr/bin/env python3
import json
import os
from pathlib import Path
import signal
import sys

mode = sys.argv[1] if len(sys.argv) > 1 else "missing"
with open(os.environ["CHECK_EVENTS"], "a", encoding="utf-8") as stream:
    stream.write(json.dumps({"mode": mode, "args": sys.argv[2:]}) + "\n")
behavior = os.environ.get("POST_STAGE_MODE", "")
if mode == "stage-paths":
    counter = Path(os.environ["STAGE_PATH_CALLS"])
    calls = int(counter.read_text(encoding="utf-8")) if counter.exists() else 0
    counter.write_text(str(calls + 1), encoding="utf-8")
    if behavior == "drift" and calls:
        print("drift.txt")
    else:
        print("alpha.txt")
        print("space name.txt")
if mode == "final" and "--staged" in sys.argv[2:]:
    if behavior == "trap-corrupt":
        os.kill(os.getppid(), signal.SIGTERM)
        Path(__file__).write_text("not valid python", encoding="utf-8")
        raise SystemExit(0)
    if behavior == "corrupt":
        Path(__file__).write_text("not valid python", encoding="utf-8")
    raise SystemExit(23)
raise SystemExit(0)
'''


def _harness(tmp_path):
    root = tmp_path / "repo"
    subprocess.run(("git", "init", "-q", str(root)), check=True)
    run = root / "plans/evidence/closeout/20990101T000000Z-99"
    tools = run / "tools"
    tools.mkdir(parents=True)
    for name in ("run_stage.sh", "_run_stage_actions.sh", "closeout_launcher.sh",
                 "closeout_config.py", "closeout_execution_snapshot.py", "_closeout_zip.py"):
        shutil.copy2(SOURCE / "tools" / name, tools / name)
    (tools / "closeout_check.py").write_text(CHECKER, encoding="utf-8")
    events = tmp_path / "events.jsonl"
    return tools / "run_stage.sh", run, events


def _invoke(script, run, events, **overrides):
    env = dict(os.environ, CLOSEOUT_RUN=str(run), CHECK_EVENTS=str(events),
               PYTHONDONTWRITEBYTECODE="1")
    env.update({key: str(value) for key, value in overrides.items()})
    result = subprocess.run(("bash", str(script), "environment"), env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            text=True, timeout=15)
    records = ([json.loads(line) for line in events.read_text().splitlines()]
               if events.exists() else [])
    return result, records


def _assert_owner_chain(records):
    owners = {record["owner"] for record in records}
    assert len(owners) == 1
    owner = owners.pop()
    assert re.fullmatch(r"[0-9a-f]{64}", owner)


def test_cross_run_override_is_rejected_before_any_checker(tmp_path):
    script, run, events = _harness(tmp_path)
    other = tmp_path / "other-repo/plans/evidence/closeout/20990101T000000Z-99"
    other.mkdir(parents=True)
    result, records = _invoke(script, run, events, CLOSEOUT_RUN=str(other))
    assert result.returncode == 2
    assert "fatal=closeout_run_override_mismatch" in result.stderr
    assert str(run.resolve()) in result.stderr
    assert records == []
    assert not (other / "raw/01-environment.txt").exists()


def test_shell_checker_and_python_share_the_canonical_run_and_root(tmp_path):
    script, run, events = _harness(tmp_path)
    result, records = _invoke(script, run, events)
    assert result.returncode == 0, result.stdout + result.stderr
    assert records
    assert {record["run"] for record in records} == {str(run.resolve())}
    assert {record["check"] for record in records} == {
        str((run / "tools/closeout_check.py").resolve())}
    assert {record["cwd"] for record in records} == {
        str(script.resolve().parents[5])}
    begin = next(record for record in records if record["mode"] == "begin")
    assert begin["recover_orphan"] == "1"


def test_nonzero_body_is_not_masked_by_successful_finish(tmp_path):
    script, run, events = _harness(tmp_path)
    result, records = _invoke(script, run, events, BODY_RC=23, FINISH_RC=0)
    assert result.returncode == 23
    assert [record["mode"] for record in records] == [
        "prepare", "begin", "run-body", "finish"]
    assert records[-1]["body_status"] == "23"
    assert "nonzero_run_body_status_preserved=23" in result.stderr
    _assert_owner_chain(records)


def test_successful_body_still_requires_successful_finish(tmp_path):
    script, run, events = _harness(tmp_path)
    result, records = _invoke(script, run, events, BODY_RC=0, FINISH_RC=9)
    assert result.returncode == 9
    assert records[-1]["body_status"] == "0"
    _assert_owner_chain(records)


def test_begin_status_survives_failed_recovery(tmp_path):
    script, run, events = _harness(tmp_path)
    result, records = _invoke(script, run, events, BEGIN_RC=31, RECOVER_RC=7)
    assert result.returncode == 31
    assert [record["mode"] for record in records] == [
        "prepare", "begin", "recover-begin"]
    size, digest = records[-1]["args"][1:]
    assert size == "0"
    assert re.fullmatch(r"[0-9a-f]{64}", digest)
    _assert_owner_chain(records)


def test_body_infrastructure_error_survives_missing_finish_checker(tmp_path):
    script, run, events = _harness(tmp_path)
    result, records = _invoke(script, run, events, BODY_RC=74, DELETE_CHECK=1)
    assert result.returncode == 74
    assert [record["mode"] for record in records] == [
        "prepare", "begin", "run-body"]
    assert "finish_exit_status=2" in result.stderr
    assert "nonzero_run_body_status_preserved=74" in result.stderr
    _assert_owner_chain(records)


def _invoke_rollback(tmp_path, behavior):
    script, run, events = _harness(tmp_path)
    root = run.parents[3]
    (script.parent / "closeout_check.py").write_text(STAGE_CHECKER, encoding="utf-8")
    for name in ("alpha.txt", "space name.txt", "drift.txt"):
        (root / name).write_text(name + "\n", encoding="utf-8")
    subprocess.run(("git", "-C", str(root), "-c", "user.name=Test",
                    "-c", "user.email=test@example.invalid", "commit", "--allow-empty",
                    "-qm", "initial"), check=True)
    calls = tmp_path / "stage-path-calls.txt"
    env = dict(os.environ, CLOSEOUT_RUN=str(run), CHECK_EVENTS=str(events),
               POST_STAGE_MODE=behavior, STAGE_PATH_CALLS=str(calls),
               PYTHONDONTWRITEBYTECODE="1")
    result = subprocess.run(("bash", str(script), "stage"), env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            text=True, timeout=15)
    staged = subprocess.run(("git", "-C", str(root), "diff", "--cached", "--name-only"),
                            check=True, stdout=subprocess.PIPE, text=True).stdout
    records = [json.loads(line) for line in events.read_text().splitlines()]
    return result, records, staged, calls.read_text(encoding="utf-8")


@pytest.mark.parametrize(("behavior", "expected_status"), (
    ("drift", 23), ("corrupt", 23), ("trap-corrupt", 143),
))
def test_rollback_reuses_initial_paths_and_preserves_failure_status(
        tmp_path, behavior, expected_status):
    result, records, staged, calls = _invoke_rollback(tmp_path, behavior)
    assert result.returncode == expected_status, result.stdout + result.stderr
    assert calls == "1"
    assert staged == ""
    assert [record["mode"] for record in records] == [
        "gate", "final", "stage-paths", "final"]
    assert "rollback_complete=true" in result.stdout
    assert "rollback_exit_status=0" in result.stdout

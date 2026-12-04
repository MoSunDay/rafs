"""Negative controls for launch-program drift and same-path identity ABA."""
from pathlib import Path
import sys
import time

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))

import closeout_execution as execution
from _closeout_finish_identity import validate_execution_identity_schema


def identity_harness(tmp_path):
    tools = tmp_path / "tools"
    tools.mkdir()
    script = tools / "run_stage.sh"
    script.write_text("# sealed source\n", encoding="ascii")
    (tools / "_run_stage_actions.sh").write_text("# sealed helper\n", encoding="ascii")
    targets = {name: tmp_path / name for name in ("python", "bash", "git", "sha256sum")}
    for target in targets.values():
        target.write_bytes(b"generation-A\n")
        target.chmod(0o755)
    resolved = {"python3": targets["python"], "git": targets["git"]}

    def resolver(name):
        return str(resolved[name])

    def collect():
        return execution.stage_execution_identities(
            script, resolver=resolver, bash_path=str(targets["bash"]),
            sha256sum_path=str(targets["sha256sum"]))

    return targets, collect


def test_sha256sum_drift_changes_the_authenticated_identity(tmp_path):
    targets, collect = identity_harness(tmp_path)
    before = collect()
    validate_execution_identity_schema(before)
    targets["sha256sum"].write_bytes(b"generation-B-drift\n")
    after = collect()
    validate_execution_identity_schema(after)
    assert before["sha256sum"]["requested_path"] == str(targets["sha256sum"])
    assert before["sha256sum"]["sha256"] != after["sha256sum"]["sha256"]
    assert before != after


@pytest.mark.parametrize("name", ("python", "bash", "git"))
def test_launch_program_aba_does_not_reuse_an_identity(tmp_path, name):
    targets, collect = identity_harness(tmp_path)
    before = collect()
    target = targets[name]
    original = target.read_bytes()
    # Keep path, inode, size and eventually content unchanged. Only the actual
    # file generation passes through B before A is restored.
    time.sleep(0.01)
    target.write_bytes(b"generation-B\n")
    target.write_bytes(original)
    after = collect()
    validate_execution_identity_schema(after)
    for field in ("requested_path", "realpath", "sha256", "size", "dev", "inode"):
        assert after[name][field] == before[name][field]
    assert after[name]["ctime_ns"] != before[name]["ctime_ns"]
    assert after[name] != before[name]
    assert after != before

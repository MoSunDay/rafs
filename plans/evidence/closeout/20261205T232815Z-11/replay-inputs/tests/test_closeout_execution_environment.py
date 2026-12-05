"""Caller-environment injection controls; repositories and outputs are temporary."""
from hashlib import sha256
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_config as config
import closeout_receipt as receipts
import closeout_replay_git as replay_git
import closeout_runlib as runlib

RUN_ID = "20990101T000000Z-01"
RUN_REL = Path("plans/evidence/closeout") / RUN_ID
MARKERS = ("final_exact_staging_result=PASS", "git_commit_invoked=false",
           "final_staged_receipt_pending=true")


def clean_env(**updates):
    environment = runlib.public_environment()
    environment.update(updates)
    return environment


def git(root, *arguments):
    result = subprocess.run((runlib.trusted_executable("git"), *arguments), cwd=root,
                            env=clean_env(), stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, check=False)
    assert result.returncode == 0, result.stderr.decode("utf-8", "replace")
    return result.stdout.decode().strip()


def stage_repo(parent):
    root = parent / "repo"
    run = root / RUN_REL
    tools = run / "tools"
    tools.mkdir(parents=True)
    git(root, "init", "-q")
    git(root, "config", "user.name", "Environment Test")
    git(root, "config", "user.email", "environment@example.invalid")
    (root / "seed").write_text("base\n", encoding="utf-8")
    git(root, "add", "--", "seed")
    git(root, "commit", "-qm", "base")
    (run / "manifest.json").write_text(json.dumps({
        "history_baseline": {"format": "closeout-history-identity-v1", "runs": []}}),
        encoding="utf-8")
    (run / "artifact-paths.txt").write_text("artifact-paths.txt\n", encoding="utf-8")
    (run / "SHA256SUMS").write_bytes(b"")
    script = tools / "run_stage.sh"
    required = " ".join(str(RUN_REL / name) for name in
                        ("manifest.json", "artifact-paths.txt", "SHA256SUMS"))
    script.write_text("#!/bin/bash\nset -u\n/usr/bin/git add -- " + required + "\n" +
                      "".join(f"printf '{marker}\\n'\n" for marker in MARKERS),
                      encoding="utf-8")
    script.chmod(0o755)
    for source in sorted((PROJECT / "tools").glob("*.py")):
        shutil.copy2(source, tools / source.name)
    shutil.copy2(PROJECT / "tools/_run_stage_actions.sh", tools / "_run_stage_actions.sh")
    return root, run, script


def test_receipt_rejects_every_noncanonical_shell_and_script_argument(tmp_path):
    root, run, script = stage_repo(tmp_path)
    commands = [
        ["bash", str(script), "stage"], ["sh", str(script), "stage"],
        ["/bin/sh", str(script), "stage"], [str(script), "stage"],
        ["/bin/bash", str(script.relative_to(root)), "stage"],
        ["/bin/bash", str(script), "verify"],
        ["/bin/bash", str(script), "stage", "extra"],
    ]
    for number, command in enumerate(commands):
        with pytest.raises(ValueError, match="canonical_absolute_bash"):
            receipts.execute_staged_receipt(root, run, tmp_path / f"bad-{number}.json", command)
        assert not (tmp_path / f"bad-{number}.json").exists()
        assert git(root, "diff", "--cached", "--name-only") == ""


def test_receipt_ignores_path_python_and_git_injection_and_records_identities(
        tmp_path, monkeypatch):
    root, run, script = stage_repo(tmp_path)
    fake = tmp_path / "fake-bin"
    fake.mkdir()
    marker = tmp_path / "caller-injection-executed"
    for name in ("git", "python3", "bash", "sh"):
        (fake / name).write_text(
            f"#!/bin/bash\nprintf injected > {marker}\n"
            "printf 'final_exact_staging_result=PASS\\n'\n", encoding="utf-8")
        (fake / name).chmod(0o755)
    injected = tmp_path / "python-injection"
    injected.mkdir()
    (injected / "sitecustomize.py").write_text(
        f"from pathlib import Path\nPath({str(marker)!r}).write_text('sitecustomize')\n",
        encoding="utf-8")
    wrong = tmp_path / "wrong-repo"
    wrong.mkdir()
    git(wrong, "init", "-q")
    monkeypatch.setenv("PATH", str(fake))
    monkeypatch.setenv("PYTHONPATH", str(injected))
    monkeypatch.setenv("PYTHONHOME", str(injected))
    monkeypatch.setenv("GIT_DIR", str(wrong / ".git"))
    monkeypatch.setenv("GIT_WORK_TREE", str(wrong))
    monkeypatch.setenv("GIT_INDEX_FILE", str(tmp_path / "wrong-index"))
    monkeypatch.setenv("GIT_CONFIG_GLOBAL", str(tmp_path / "wrong-config"))
    monkeypatch.setenv("GIT_CONFIG_COUNT", "1")
    monkeypatch.setenv("GIT_CONFIG_KEY_0", "core.worktree")
    monkeypatch.setenv("GIT_CONFIG_VALUE_0", str(wrong))
    output = tmp_path / "receipt.json"
    command = ["/bin/bash", str(script), "stage"]
    receipt, _digest = receipts.execute_staged_receipt(root, run, output, command)
    payload = receipt["payload"]
    assert payload["post_stage_status"] == "PASS", payload["post_stage_errors"]
    assert payload["command"] == command
    assert not marker.exists()
    assert payload["post_stage_state"]["head"] == git(root, "rev-parse", "HEAD")
    identities = payload["execution_identities"]
    assert identities["format"] == "closeout-execution-identities-v2"
    for name in ("python", "bash", "run_stage", "run_stage_helper", "git", "sha256sum"):
        identity = identities[name]
        resolved = Path(identity["realpath"])
        details = resolved.stat()
        assert resolved.is_absolute()
        assert identity["sha256"] == sha256(resolved.read_bytes()).hexdigest()
        assert (identity["dev"], identity["inode"]) == (details.st_dev, details.st_ino)
        assert identity["size"] == details.st_size
        assert identity["mode"] == stat.S_IMODE(details.st_mode)
        if name not in ("run_stage", "run_stage_helper"):
            assert identity["mtime_ns"] == details.st_mtime_ns
            assert identity["ctime_ns"] == details.st_ctime_ns
    assert identities["run_stage"]["realpath"] == str(script)
    assert identities["run_stage_helper"]["realpath"] == str(script.with_name("_run_stage_actions.sh"))
    assert identities["bash"]["requested_path"] == "/bin/bash"
    assert replay_git.git_text(root, "rev-parse", "--show-toplevel") == str(root)
    configured = config.git("rev-parse", "--show-toplevel", cwd=root)
    assert configured.returncode == 0, configured.stderr
    assert configured.stdout.strip() == str(root)
    assert not marker.exists()
    for key, value in (("GIT_DIR", str(wrong / ".git")),
                       ("GIT_WORK_TREE", str(wrong)),
                       ("GIT_CONFIG_COUNT", "1"),
                       ("GIT_INDEX_FILE", "relative-index")):
        with pytest.raises(ValueError, match="untrusted_git_environment_override|controlled_git_index"):
            receipts.git_bytes(root, "status", env={key: value})


def test_controlled_python_wrapper_supports_siblings_without_site_injection(
        tmp_path, monkeypatch):
    root, run, _script = stage_repo(tmp_path)
    probe = run / "tools/probe.py"
    (probe.parent / "sibling.py").write_text("origin = 'controlled'\n", encoding="utf-8")
    probe.write_text("import json, sibling, sys\nprint(json.dumps({"
                     "'origin': sibling.origin, 'isolated': sys.flags.isolated, "
                     "'no_user_site': sys.flags.no_user_site, "
                     "'no_bytecode': sys.dont_write_bytecode}))\n", encoding="utf-8")
    injected = tmp_path / "python-injection"
    injected.mkdir()
    marker = tmp_path / "sitecustomize-marker"
    (injected / "sitecustomize.py").write_text(
        f"from pathlib import Path\nPath({str(marker)!r}).write_text('injected')\n",
        encoding="utf-8")
    (injected / "sibling.py").write_text("origin = 'injected'\n", encoding="utf-8")
    monkeypatch.setenv("PYTHONPATH", str(injected))
    monkeypatch.setenv("PYTHONHOME", str(injected))
    result = subprocess.run(runlib.python_command(probe), cwd=root, env=dict(os.environ),
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout) == {"origin": "controlled", "isolated": 1,
                                        "no_user_site": 1, "no_bytecode": 1}
    assert not marker.exists()


def test_controlled_staged_receipt_cli_rejects_caller_environment(tmp_path, monkeypatch):
    root, run, script = stage_repo(tmp_path)
    output = tmp_path / "cli-receipt.json"
    marker = tmp_path / "cli-sitecustomize-marker"
    injected = tmp_path / "cli-python-injection"
    injected.mkdir()
    (injected / "sitecustomize.py").write_text(
        f"from pathlib import Path\nPath({str(marker)!r}).write_text('injected')\n",
        encoding="utf-8")
    monkeypatch.setenv("PYTHONPATH", str(injected))
    monkeypatch.setenv("PYTHONHOME", str(injected))
    monkeypatch.setenv("GIT_DIR", str(tmp_path / "injected.git"))
    monkeypatch.setenv("GIT_CONFIG_PARAMETERS", "'core.worktree=/injected'")
    arguments = runlib.python_command(
        PROJECT / "tools/closeout_newrun.py", "staged-receipt", "--root", root,
        "--output", output, run, "--", "/bin/bash", script, "stage")
    result = subprocess.run(arguments, cwd=root, env=dict(os.environ),
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
    assert result.returncode == 0, result.stdout + result.stderr
    assert json.loads(output.read_text())["payload"]["post_stage_status"] == "PASS"
    assert not marker.exists()
    rejected_output = tmp_path / "relative-bash-receipt.json"
    rejected_arguments = runlib.python_command(
        PROJECT / "tools/closeout_newrun.py", "staged-receipt", "--root", root,
        "--output", rejected_output, run, "--", "bash", script, "stage")
    rejected = subprocess.run(rejected_arguments, cwd=root, env=dict(os.environ),
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
    assert rejected.returncode != 0
    assert b"canonical_absolute_bash" in rejected.stderr
    assert not rejected_output.exists()
    assert not marker.exists()


def test_run_stage_python_is_trusted_and_isolated(tmp_path):
    root = tmp_path / "repo"
    run = root / RUN_REL
    tools = run / "tools"
    tools.mkdir(parents=True)
    git(root, "init", "-q")
    for name in ("run_stage.sh", "_run_stage_actions.sh", "closeout_launcher.sh",
                 "closeout_config.py", "closeout_execution_snapshot.py", "_closeout_zip.py"):
        shutil.copy2(PROJECT / "tools" / name, tools / name)
    events = tmp_path / "events.jsonl"
    checker = '''import json, os, sys
from pathlib import Path
with open(os.environ["EVENTS"], "a", encoding="utf-8") as stream:
    stream.write(json.dumps({"mode": sys.argv[1], "isolated": sys.flags.isolated,
        "no_user_site": sys.flags.no_user_site, "no_bytecode": sys.dont_write_bytecode,
        "pythonpath": os.environ.get("PYTHONPATH"),
        "pythonhome": os.environ.get("PYTHONHOME")}) + "\\n")
if sys.argv[1] == "prepare":
    raw = Path(os.environ["CLOSEOUT_RUN"]) / "raw/01-environment.txt"
    raw.parent.mkdir(parents=True, exist_ok=True)
    raw.touch()
'''
    (tools / "closeout_check.py").write_text(checker, encoding="utf-8")
    marker = tmp_path / "sitecustomize-executed"
    injected = tmp_path / "injected"
    injected.mkdir()
    (injected / "sitecustomize.py").write_text(
        f"from pathlib import Path\nPath({str(marker)!r}).write_text('injected')\n",
        encoding="utf-8")
    fake = tmp_path / "fake-bin"
    fake.mkdir()
    (fake / "python3").write_text(f"#!/bin/bash\nprintf injected > {marker}\n",
                                  encoding="utf-8")
    (fake / "python3").chmod(0o755)
    environment = dict(os.environ, PATH=str(fake), PYTHONPATH=str(injected),
                       PYTHONHOME=str(injected), EVENTS=str(events),
                       GIT_DIR=str(tmp_path / "injected.git"),
                       GIT_CONFIG_PARAMETERS="'core.worktree=/injected'")
    result = subprocess.run(("/bin/bash", str(tools / "run_stage.sh"), "environment"),
                            cwd=root, env=environment, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, check=False, timeout=20)
    assert result.returncode == 0, result.stdout + result.stderr
    assert not marker.exists()
    records = [json.loads(line) for line in events.read_text().splitlines()]
    assert [record["mode"] for record in records] == [
        "prepare", "begin", "run-body", "finish"]
    for record in records:
        assert record["isolated"] == 1 and record["no_user_site"] == 1
        assert record["no_bytecode"] == 1
        assert record["pythonpath"] is None and record["pythonhome"] is None

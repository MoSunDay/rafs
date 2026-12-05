"""WP-07 fail-closed initialization scans and public history schema controls."""
import errno
import json
import os
from pathlib import Path
import subprocess
import sys
from unittest import mock

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))

import closeout_initialization as initialization
import closeout_newrun as newrun
from test_closeout_newrun import RUN02, make_repo


@pytest.mark.parametrize("error_number", (errno.EACCES, errno.EIO))
@pytest.mark.parametrize("failed_scan", (1, 2))
def test_nested_source_scan_errors_never_initialize_or_publish(
        tmp_path, capsys, error_number, failed_scan):
    root, base = make_repo(tmp_path)
    nested = root / "tools/nested"
    nested.mkdir()
    (nested / "authenticated-input.py").write_text("value = 1\n", encoding="utf-8")
    closeout = root / "plans/evidence/closeout"
    readme = root / "plans/evidence/README.md"
    original_readme = readme.read_bytes()
    real_scandir = os.scandir
    nested_visits = 0

    def fail_nested_scan(path="."):
        nonlocal nested_visits
        if isinstance(path, (str, os.PathLike)) and Path(path) == nested:
            nested_visits += 1
            if nested_visits == failed_scan:
                raise OSError(error_number, os.strerror(error_number), str(nested))
        return real_scandir(path)

    with mock.patch.object(initialization.os, "scandir", side_effect=fail_nested_scan), \
            mock.patch.object(newrun, "publish_directory") as publish, \
            mock.patch.object(newrun, "update_readme_registry") as registry_update:
        with pytest.raises(RuntimeError, match=f"source_scan_failed=.*errno={error_number}"):
            newrun.initialize(RUN02, root, base)

    assert nested_visits == failed_scan
    publish.assert_not_called()
    registry_update.assert_not_called()
    assert not (closeout / RUN02).exists()
    assert list(closeout.glob(".closeout-new-run-*")) == []
    assert readme.read_bytes() == original_readme
    output = capsys.readouterr()
    assert "INITIALIZED" not in output.out
    assert "PASS" not in output.out + output.err


@pytest.mark.parametrize("manifest", (
    [],
    {},
    None,
    {"history_baseline": []},
    {"history_baseline": {}},
    {"history_baseline": None},
    {"history_baseline": {"format": "closeout-history-identity-v1", "runs": {}}},
    {"history_baseline": {"format": "closeout-history-identity-v1", "runs": [None]}},
))
def test_public_history_reconcile_rejects_malformed_schema(tmp_path, manifest):
    run = tmp_path / "closeout" / RUN02
    run.mkdir(parents=True)
    (run / "manifest.json").write_text(json.dumps(manifest) + "\n", encoding="utf-8")
    result = subprocess.run((
        str(PROJECT / "tools/closeout_launcher.sh"),
        str(PROJECT / "tools/closeout_newrun.py"), "reconcile-history", str(run),
    ), cwd=tmp_path, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
       text=True, check=False, timeout=20)

    assert result.returncode == 2
    assert result.stdout.splitlines()[-1] == "history_identity_result=FAIL"
    assert result.stdout.splitlines()[0].startswith("error=history_identity_invalid=")
    assert "PASS" not in result.stdout + result.stderr
    assert "Traceback" not in result.stdout + result.stderr
    assert result.stderr == ""

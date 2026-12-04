"""Isolated installed-run fixture; never executes against archived evidence."""
from pathlib import Path
import os
import shutil
import sys

import pytest

SOURCE = Path(__file__).resolve().parents[2]
PARSER_ARCHIVE = (SOURCE / "plans/evidence/closeout/20261128T073900Z-05" /
                  "tools")
ATTEMPT_MODULES = (
    "closeout_attempts", "closeout_attempt_runtime",
    "_closeout_pidfd_ownership", "_closeout_pidfd_wait",
    "_closeout_supervisor_decisions", "_closeout_supervisor_errors",
    "_closeout_supervisor_protocol", "closeout_process_supervisor",
    "closeout_execution_snapshot", "closeout_attempt_store",
    "closeout_attempt_recovery", "closeout_attempt_lifecycle")
MODULE_NAMES = ATTEMPT_MODULES + ("_closeout_zip", "closeout_body", "closeout_config",
                                  "closeout_execution", "closeout_heads", "closeout_logs",
                                  "closeout_runlib", "closeout_transaction")


@pytest.fixture
def attempt_env(tmp_path, monkeypatch):
    run = tmp_path / "plans/evidence/closeout/20990101T000000Z-99"
    installed = run / "tools"
    installed.mkdir(parents=True)
    (tmp_path / ".git").mkdir()
    for name in ATTEMPT_MODULES + ("_closeout_zip", "closeout_config", "closeout_execution",
                                   "closeout_heads", "closeout_runlib", "closeout_transaction"):
        shutil.copy2(SOURCE / "tools" / (name + ".py"), installed / (name + ".py"))
    shutil.copy2(SOURCE / "tools/run_stage.sh", installed / "run_stage.sh")
    shutil.copy2(SOURCE / "tools/_run_stage_actions.sh", installed / "_run_stage_actions.sh")
    shutil.copy2(SOURCE / "tools/closeout_launcher.sh", installed / "closeout_launcher.sh")
    for name in ("closeout_body.py", "closeout_logs.py"):
        shutil.copy2(PARSER_ARCHIVE / name, installed / name)
    # Evict shared modules for isolated installed-run imports, but remember the
    # pre-fixture objects so test modules that already imported them keep one
    # identity; re-imports would otherwise fork module state and silently
    # detach monkeypatch/mock.patch targets from runtime code paths.
    restored_modules = {
        name: sys.modules.pop(name) for name in MODULE_NAMES if name in sys.modules
    }
    monkeypatch.syspath_prepend(str(installed))
    import closeout_attempts as attempts
    from closeout_config import STAGE_LOGS
    for name in STAGE_LOGS.values():
        path = run / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b"")
    monkeypatch.setattr(attempts, "content_snapshot", lambda: "0" * 64)
    monkeypatch.setenv(attempts.OWNER_ENV, "a" * 64)
    monkeypatch.delenv(attempts.BODY_STATUS_ENV, raising=False)
    yield attempts, run
    for name in MODULE_NAMES:
        sys.modules.pop(name, None)
    sys.modules.update(restored_modules)

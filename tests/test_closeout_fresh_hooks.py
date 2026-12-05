#!/usr/bin/env python3
"""Direct unit coverage for the closeout_fresh hook gates.

``closeout_checks.common`` neutralizes these hooks in the shared-repair
controls, and the only other exercise is the fresh-run transcript itself.
These tests bind synthetic runs so the hook logic stays covered in editable
checkouts regardless of which archive ``closeout_config`` binds to.
"""
from hashlib import sha256
from pathlib import Path
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_finish as finish_module
import closeout_fresh as fresh
import closeout_newrun
import closeout_publication
from closeout_runlib import canonical_json

REGISTRY_START = closeout_publication.REGISTRY_START
REGISTRY_END = closeout_publication.REGISTRY_END
NEW_REGISTRY = f"{REGISTRY_START}\nsealed registration\n{REGISTRY_END}"
COPY_README = f"head\n{REGISTRY_START}\nstale\n{REGISTRY_END}\ntail\n".encode()
CURRENT_README = f"head\n{NEW_REGISTRY}\ntail\n".encode()
PROBE = "tests/probe_a.py"
README_NAME = "plans/evidence/README.md"


def input_entry(name, payload, mode=0o644):
    return {"path": name, "sha256": sha256(payload).hexdigest(),
            "size": len(payload), "mode": mode}


def synthetic_manifest():
    return {"schema_version": "closeout-fresh-run-v2",
            "starting_inputs": {
                "format": "closeout-authenticated-inputs-v1",
                "files": [input_entry(README_NAME, COPY_README),
                          input_entry(PROBE, b"probe\n")],
            }}


@pytest.fixture
def bound_run(tmp_path, monkeypatch):
    run = tmp_path / "run"
    checkout = tmp_path / "checkout"
    (run / "replay-inputs/plans/evidence").mkdir(parents=True)
    (run / "replay-inputs/tests").mkdir()
    (checkout / "plans/evidence").mkdir(parents=True)
    (checkout / "tests").mkdir()
    (run / "replay-inputs" / README_NAME).write_bytes(COPY_README)
    (run / "replay-inputs" / PROBE).write_bytes(b"probe\n")
    (checkout / README_NAME).write_bytes(CURRENT_README)
    (checkout / PROBE).write_bytes(b"probe\n")
    manifest = synthetic_manifest()
    (run / "replay-inputs.json").write_bytes(
        canonical_json(manifest["starting_inputs"]))
    monkeypatch.setattr(fresh, "ROOT", checkout)
    monkeypatch.setattr(fresh, "RUN", run)
    monkeypatch.setattr(fresh, "load_manifest", lambda: manifest)
    monkeypatch.setattr(closeout_newrun, "registry_text",
                        lambda value: NEW_REGISTRY)
    return checkout


def patch_sources(monkeypatch, checkout, names=(README_NAME, PROBE)):
    mapping = {name: checkout / name for name in names}
    monkeypatch.setattr(closeout_newrun, "source_files", lambda root: mapping)


def test_check_starting_inputs_accepts_sealed_registry_refresh(
        bound_run, monkeypatch, capsys):
    patch_sources(monkeypatch, bound_run)
    assert fresh.check_starting_inputs() == []
    assert "fresh_authenticated_inputs=2 input_errors=0" in capsys.readouterr().out


def test_check_starting_inputs_flags_changed_copy(bound_run, monkeypatch):
    patch_sources(monkeypatch, bound_run)
    (fresh.RUN / "replay-inputs" / PROBE).write_bytes(b"tampered\n")
    assert fresh.check_starting_inputs() == [
        f"fresh_starting_input_copy_changed={PROBE}"]


def test_check_starting_inputs_flags_registry_mismatch(bound_run, monkeypatch):
    patch_sources(monkeypatch, bound_run)
    (bound_run / README_NAME).write_bytes(COPY_README)
    assert fresh.check_starting_inputs() == ["fresh_readme_registry_mismatch"]


def test_check_starting_inputs_flags_mode_drift(bound_run, monkeypatch):
    patch_sources(monkeypatch, bound_run)
    (bound_run / PROBE).chmod(0o755)
    assert fresh.check_starting_inputs() == [
        f"fresh_starting_input_mode_changed={PROBE}"]


def test_check_starting_inputs_flags_replay_inputs_corruption(
        bound_run, monkeypatch):
    patch_sources(monkeypatch, bound_run)
    (fresh.RUN / "replay-inputs.json").write_bytes(b"{}")
    assert fresh.check_starting_inputs() == ["fresh_replay_inputs_file_mismatch"]


def test_check_starting_inputs_flags_missing_current_sources(
        bound_run, monkeypatch):
    patch_sources(monkeypatch, bound_run, names=())
    assert fresh.check_starting_inputs() == [
        f"fresh_starting_input_set_mismatch={README_NAME}",
        f"fresh_starting_input_set_mismatch={PROBE}"]


def test_expected_readme_substitutes_only_registry_block(monkeypatch):
    monkeypatch.setattr(closeout_newrun, "registry_text",
                        lambda value: NEW_REGISTRY)
    original = f"a\n{REGISTRY_START}\nold\n{REGISTRY_END}\nb\n".encode()
    assert fresh.expected_readme({"schema_version": "closeout-fresh-run-v2"},
                                 original) == f"a\n{NEW_REGISTRY}\nb\n".encode()


def test_expected_readme_rejects_missing_registry_markers():
    with pytest.raises(ValueError):
        fresh.expected_readme({}, b"no markers here\n")


def test_expected_readme_rejects_duplicate_registry_markers():
    text = f"{REGISTRY_START}\n{REGISTRY_START}".encode()
    with pytest.raises(ValueError):
        fresh.expected_readme({}, text)


def test_unexecuted_errors_refuses_unproven_pass(monkeypatch):
    monkeypatch.setattr(fresh, "FRESH_RUN", True)
    monkeypatch.setattr(fresh, "current_pass", lambda: None)
    assert fresh.unexecuted_errors() == ["fresh_run_not_current_pass"]
    assert fresh.unexecuted_errors(allow=True) == []


def test_unexecuted_errors_honors_binding_and_proof(monkeypatch):
    monkeypatch.setattr(fresh, "FRESH_RUN", False)
    assert fresh.unexecuted_errors() == []
    monkeypatch.setattr(fresh, "FRESH_RUN", True)
    monkeypatch.setattr(fresh, "current_pass", lambda: {"state": "executed"})
    assert fresh.unexecuted_errors() == []


def test_pass_claim_requires_structural_predicate(monkeypatch):
    def broken():
        raise OSError("manifest unavailable")
    monkeypatch.setattr(fresh, "load_manifest", broken)
    assert fresh.pass_claim() is None
    data = {"state": "executed"}
    monkeypatch.setattr(fresh, "load_manifest", lambda: data)
    monkeypatch.setattr(fresh, "is_current_pass", lambda value: value is data)
    assert fresh.pass_claim() is data
    monkeypatch.setattr(fresh, "is_current_pass", lambda value: False)
    assert fresh.pass_claim() is None


def test_current_pass_requires_bound_receipt(monkeypatch):
    data = {"state": "executed"}
    monkeypatch.setattr(fresh, "pass_claim", lambda: None)
    assert fresh.current_pass() is None
    monkeypatch.setattr(fresh, "pass_claim", lambda: data)
    monkeypatch.setattr(finish_module, "bound_receipt_errors",
                        lambda: ["receipt_gap=1"])
    assert fresh.current_pass() is None
    monkeypatch.setattr(finish_module, "bound_receipt_errors", lambda: [])
    assert fresh.current_pass() is data

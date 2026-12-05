"""Focused controls for reconciling manifests with persisted RUN history."""
from copy import deepcopy
import json
from pathlib import Path
import shutil
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))

import closeout_fresh as fresh
import closeout_runlib as runlib

RUN01 = "20260101T000000Z-01"
RUN02 = "20260101T000001Z-02"
CURRENT = "20260101T000002Z-03"


def persisted_history(tmp_path, monkeypatch):
    closeout = tmp_path / "closeout"
    for run_id in (RUN01, RUN02):
        run = closeout / run_id
        run.mkdir(parents=True)
        (run / "manifest.json").write_text(
            json.dumps({"run_id": run_id}) + "\n", encoding="utf-8")
        (run / "report.md").write_text(run_id + "\n", encoding="utf-8")
    current = closeout / CURRENT
    current.mkdir()
    baseline = runlib.history_baseline(closeout, [RUN01, RUN02])
    manifest = {
        "previous_run_id": RUN02,
        "history_baseline": baseline,
        "run_provenance": [
            {"run_id": run_id, "current_evidence_valid": False,
             "pass_inherited": False}
            for run_id in (RUN01, RUN02)
        ],
    }
    monkeypatch.setattr(fresh, "RUN", current)
    monkeypatch.setattr(fresh, "RUN_ID", CURRENT)
    monkeypatch.setattr(fresh, "load_manifest", lambda: deepcopy(manifest))
    return closeout, manifest


def test_persisted_history_is_the_authority(tmp_path, monkeypatch):
    persisted_history(tmp_path, monkeypatch)
    assert fresh.history_errors() == []


@pytest.mark.parametrize("mutation", ("empty", "missing", "missing_runs"))
def test_empty_or_deleted_baseline_is_rejected(tmp_path, monkeypatch, mutation):
    _closeout, manifest = persisted_history(tmp_path, monkeypatch)
    if mutation == "empty":
        manifest["history_baseline"]["runs"] = []
    elif mutation == "missing":
        del manifest["history_baseline"]
    else:
        del manifest["history_baseline"]["runs"]
    errors = fresh.history_errors()
    if mutation == "empty":
        assert "fresh_history_baseline_empty" in errors
        assert "fresh_history_baseline_run_set_mismatch" in errors
    else:
        assert errors[0].startswith("fresh_history_baseline_invalid=")
    assert not any(error.endswith("=PASS") for error in errors)


def test_truncated_baseline_and_provenance_cannot_agree_to_pass(
        tmp_path, monkeypatch):
    _closeout, manifest = persisted_history(tmp_path, monkeypatch)
    manifest["history_baseline"]["runs"].pop()
    manifest["run_provenance"].pop()
    manifest["previous_run_id"] = RUN01
    errors = fresh.history_errors()
    assert "fresh_history_baseline_run_set_mismatch" in errors
    assert "fresh_history_previous_run_id_mismatch" in errors


@pytest.mark.parametrize("previous", (None, ""))
def test_continuity_requires_a_non_empty_previous_run_id(
        tmp_path, monkeypatch, previous):
    _closeout, manifest = persisted_history(tmp_path, monkeypatch)
    manifest["previous_run_id"] = previous
    errors = fresh.history_errors()
    assert "fresh_history_previous_run_id_required" in errors


def test_deleted_persisted_run_is_a_structured_failure(tmp_path, monkeypatch):
    closeout, _manifest = persisted_history(tmp_path, monkeypatch)
    shutil.rmtree(closeout / RUN02)
    errors = fresh.history_errors()
    assert len(errors) == 1
    assert errors[0].startswith("fresh_history_baseline_invalid=")
    assert "run_sequence_gap_or_duplicate" in errors[0]

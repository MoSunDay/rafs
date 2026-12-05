#!/usr/bin/env python3
"""Manifest coverage equations and pure lifecycle consistency checks."""
import json

from closeout_config import (ARCHIVES, BASE, CONCURRENT_TRACKED, CONCURRENT_UNTRACKED,
                             EXCLUDED_REL, FRESH_RUN, MARKDOWN_PASS_INPUTS, NEW_REL, ORIGINAL_COMMIT,
                             README, ROOT, RUN, RUN_ID, RUN_REL, STAGE_LOGS, TESTED, archive_ids,
                             archive_paths, index_paths, outer_staging_paths, read_regular)
from closeout_logs import validate_log
from closeout_state import finish_proof_errors, is_current_pass, manifest_state_errors

MANIFEST_MODULE_EXCLUSIONS = frozenset({"tools/closeout_check.py", "tools/markdown_check.py"})

def manifest_module_paths():
    return [name for name in NEW_REL if name.startswith("tools/") and name.endswith(".py")
            and name not in MANIFEST_MODULE_EXCLUSIONS]

def manifest_count_expectations():
    archives = archive_paths()
    def archive_count(run_id):
        prefix = f"plans/evidence/closeout/{run_id}/"
        return sum(name.startswith(prefix) for name in archives)
    return {
        "readme_count": int(str(README) in index_paths()),
        "historical_archive_count": len(archives),
        "original_archive_count": archive_count("20261127T122912Z-01"),
        "previous_correction_count": archive_count("20261127T133742Z-02"),
        "captured_archive_count": len(archives) - archive_count("20261127T122912Z-01")
            - archive_count("20261127T133742Z-02"),
        "new_record_file_count": len(NEW_REL),
        "exclusion_count": len(EXCLUDED_REL),
        "covered_new_count": len(NEW_REL) - len(EXCLUDED_REL),
        "bound_main_plan_count": len(MARKDOWN_PASS_INPUTS),
        "expected": len(index_paths()),
        "verified": len(index_paths()),
    }

def check_manifest_semantics(data):
    errors = manifest_state_errors(data)
    refs = data.get("artifact_refs")
    if refs != list(NEW_REL):
        errors.append("manifest_artifact_refs_mismatch")
        actual = [name for name in refs if isinstance(name, str)] if isinstance(refs, list) else []
        for name in sorted(set(NEW_REL) - set(actual)):
            errors.append(f"manifest_artifact_refs_missing={name}")
        for name in sorted(set(actual) - set(NEW_REL)):
            errors.append(f"manifest_artifact_refs_unexpected={name}")
    modules = data.get("closeout_modules")
    module_paths = [entry.get("path") for entry in modules
                    if isinstance(entry, dict)] if isinstance(modules, list) else []
    expected_modules = manifest_module_paths()
    if module_paths != expected_modules:
        errors.append("manifest_closeout_modules_mismatch")
        for name in sorted(set(expected_modules) - set(module_paths)):
            errors.append(f"manifest_closeout_modules_missing={name}")
        for name in sorted(set(module_paths) - set(expected_modules)):
            errors.append(f"manifest_closeout_modules_unexpected={name}")
    integrity = data.get("integrity", {})
    if not isinstance(integrity, dict):
        return errors + ["manifest_integrity_not_object"]
    expected_counts = manifest_count_expectations()
    archives = archive_paths()
    expected_archive_counts = {run_id: sum(name.startswith(
        f"plans/evidence/closeout/{run_id}/") for name in archives) for run_id in archive_ids(archives)}
    if integrity.get("archive_counts") != expected_archive_counts:
        errors.append("manifest_integrity_archive_counts_mismatch")
    for key, expected in expected_counts.items():
        if integrity.get(key) != expected:
            errors.append(f"manifest_integrity_{key}={integrity.get(key)!r}_expected_{expected}")
    expected_exclusions = [str(RUN_REL / name) for name in EXCLUDED_REL]
    if integrity.get("exclusions") != expected_exclusions:
        errors.append("manifest_integrity_exclusions_mismatch")
    counts = {key: integrity.get(key) for key in expected_counts}
    if all(type(value) is int for value in counts.values()):
        if (counts["readme_count"] + counts["historical_archive_count"]
                + counts["covered_new_count"] + counts["bound_main_plan_count"]
                != counts["expected"]):
            errors.append("manifest_integrity_index_equation_mismatch")
        if counts["original_archive_count"] + counts["previous_correction_count"] + counts["captured_archive_count"] != counts["historical_archive_count"]:
            errors.append("manifest_integrity_archive_equation_mismatch")
        if counts["new_record_file_count"] - counts["exclusion_count"] != counts["covered_new_count"]:
            errors.append("manifest_integrity_new_coverage_equation_mismatch")
    checks = data.get("checks", {})
    c04 = checks.get("C04_negative_control_and_index", {}) if isinstance(checks, dict) else {}
    verified = c04.get("verified_index_entries") if isinstance(c04, dict) else None
    if verified != len(index_paths()):
        errors.append(f"manifest_verified_index_entries={verified!r}_expected_{len(index_paths())}")
    return errors


def pass_finish_errors(data):
    if not is_current_pass(data):
        return []
    try:
        _parsed, finish_errors = validate_log(STAGE_LOGS["precommit"], True)
    except (OSError, RuntimeError, ValueError) as exc:
        finish_errors = [str(exc)]
    return finish_proof_errors(data, finish_errors)


def check_manifest():
    if FRESH_RUN:
        from closeout_fresh import check_fresh_manifest
        return check_fresh_manifest()
    errors = []
    for run_id in archive_ids():
        path = RUN_REL.parent / run_id / "manifest.json"
        try:
            json.loads(read_regular(ROOT / path).decode("utf-8"))
        except (ValueError, UnicodeError) as exc:
            errors.append(f"historical_json={path}:{exc}")
    try:
        data = json.loads(read_regular(RUN / "manifest.json").decode("utf-8"))
    except (ValueError, UnicodeError) as exc:
        return [f"repair_json={exc}"]
    if not isinstance(data, dict):
        return ["repair_json_top_level_not_object"]
    errors.extend(check_manifest_semantics(data))
    if data.get("artifact_refs_file") != "artifact-paths.txt":
        errors.append("manifest_artifact_refs_file_mismatch")
    expected = {"run_id": RUN_ID, "tested_snapshot": TESTED,
                "original_archive_commit": ORIGINAL_COMMIT, "previous_correction_commit": BASE,
                "repair_base": BASE, "repair_commit": None,
                "repair_commit_status": "pending_outer_commit", "repair_tree": None,
                "repair_tree_status": "pending_outer_commit", "external_trust_anchor": None,
                "external_trust_anchor_status": "pending_outer", "formal_evidence": False,
                "historical_current_evidence": False, "g0_status": "blocked", "release_ready": False}
    for key, value in expected.items():
        if data.get(key) != value:
            errors.append(f"manifest_{key}={data.get(key)!r}")
    if is_current_pass(data):
        errors.extend(pass_finish_errors(data))
    if data.get("historical_raw05", {}).get("fully_recoverable") is not False:
        errors.append("manifest_historical_raw05_recovery_not_false")
    independence = data.get("independence", {})
    concurrent = data.get("concurrent_preservation", {})
    if concurrent.get("tracked_unstaged") != sorted(CONCURRENT_TRACKED):
        errors.append("manifest_concurrent_tracked_mismatch")
    if concurrent.get("untracked") != sorted(CONCURRENT_UNTRACKED):
        errors.append("manifest_concurrent_untracked_mismatch")
    if independence.get("external_independent_review_performed") is not False:
        errors.append("manifest_external_review_not_false")
    if independence.get("external_independent_review_status") != "pending_outer":
        errors.append("manifest_external_review_status_not_pending")
    if independence.get("self_certification") is not False:
        errors.append("manifest_self_certification_not_false")
    history = data.get("historical_archives", [])
    if not isinstance(history, list) or {item.get("run_id") for item in history if isinstance(item, dict)} != set(archive_ids()):
        errors.append("manifest_historical_archive_set_mismatch")
    for item in history if isinstance(history, list) else []:
        if not isinstance(item, dict) or item.get("current_evidence_valid") is not False \
                or item.get("old_pass_is_current_evidence") is not False or item.get("stale") is not True:
            errors.append("manifest_historical_pass_current_evidence_forbidden")
    source = data.get("correction_of")
    source_items = [item for item in history if isinstance(item, dict) and item.get("run_id") == source]
    if len(source_items) != 1 or source_items[0].get("status") != "stale_invalid_historical_source":
        errors.append("manifest_source_stale_status_mismatch")
    outer = data.get("outer_review_scope", {})
    if outer.get("staging_paths") != sorted(outer_staging_paths()) \
            or outer.get("staging_path_count") != len(outer_staging_paths()):
        errors.append("manifest_outer_staging_scope_mismatch")
    if outer.get("evidence_readme") != str(README) \
            or outer.get("bound_main_plan_documents") != sorted(MARKDOWN_PASS_INPUTS) \
            or "excluded_main_plan_documents" in outer:
        errors.append("manifest_outer_review_scope_mismatch")
    product = data.get("product_verification", {})
    for key in ("build_executed", "tests_executed", "m0_evidence"):
        if product.get(key) is not False:
            errors.append(f"manifest_product_{key}_not_false")
    for key in ("build_passed", "tests_passed"):
        if product.get(key) is not None:
            errors.append(f"manifest_product_{key}_not_null")
    print(f"json_manifests={len(archive_ids()) + 1} manifest_errors={len(errors)}")
    return errors


def require_current_pass():
    """Final gates require both a valid PASS state and sealed finish proof."""
    try:
        data = json.loads(read_regular(RUN / "manifest.json").decode("utf-8"))
    except (OSError, RuntimeError, ValueError, UnicodeError) as exc:
        return [f"manifest_final_state_unreadable={exc}"]
    if not is_current_pass(data):
        return ["manifest_final_state_not_valid_pass"]
    return pass_finish_errors(data)

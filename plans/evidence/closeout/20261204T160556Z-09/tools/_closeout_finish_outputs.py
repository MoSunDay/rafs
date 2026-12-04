#!/usr/bin/env python3
"""Pure publication contracts and receipt-bound final output construction."""
from copy import deepcopy
from hashlib import sha256
import re

from closeout_config import RUN_ID, RUN_REL, STAGE_LOGS, index_paths
from closeout_logs import validate_log
from closeout_runlib import canonical_json, identity_digest

FINAL_DOCUMENTS = ("manifest.json", "report.md", "verify-report.md")
FINAL_PATHS = FINAL_DOCUMENTS + ("SHA256SUMS",)
WRITE_ORDER = ("report.md", "verify-report.md", "SHA256SUMS", "manifest.json")
PUBLICATION_VISIBILITY_FORMAT = "closeout-publication-visibility-v1"
PUBLICATION_EXCHANGE_ORDER = "index_first"
PUBLICATION_MIXED_STATE = "recoverable_mixed_not_current_evidence"
CURRENT_EVIDENCE_AUTHORITY = "closeout_finish.bound_receipt_errors"
RECEIPT_GENERATION_FORMAT = "closeout-finish-receipt-generation-v1"
RUN_INDEX_SNAPSHOT_FORMAT = "closeout-run-index-snapshot-v1"
RECEIPT_PIN_FORMAT = "closeout-run-receipt-pin-v1"
PUBLICATION_SNAPSHOT_FORMAT = "closeout-run-publication-snapshot-v1"


def visibility_contract():
    """Describe, rather than deny, the two-exchange publication boundary.

    A manifest is only a static claim.  In particular, an index-only manifest
    visible between the exchanges must never be promoted to current evidence.
    """
    return {
        "format": PUBLICATION_VISIBILITY_FORMAT,
        "exchange_order": PUBLICATION_EXCHANGE_ORDER,
        "intermediate_state": PUBLICATION_MIXED_STATE,
        "cross_index_worktree_atomic": False,
        "current_evidence_authority": CURRENT_EVIDENCE_AUTHORITY,
        "current_evidence_requires": [
            "public_run_authenticated", "complete_public_index_authenticated",
            "public_index_tree_authenticated", "staged_receipt_authenticated",
            "consistent_run_index_object_snapshot", "exact_durable_receipt_pin",
            "exact_durable_publication_snapshot"],
        "generation_source": "staged_receipt_sha256",
        "receipt_generation_format": RECEIPT_GENERATION_FORMAT,
        "run_index_snapshot_format": RUN_INDEX_SNAPSHOT_FORMAT,
        "receipt_pin_format": RECEIPT_PIN_FORMAT,
        "publication_snapshot_format": PUBLICATION_SNAPSHOT_FORMAT,
        "receipt_identity_v2_fields_required": True,
        "receipt_object_identity_required": True,
        "content_equivalence_is_object_generation_equivalence": False,
        "recovery_requires_exact_durable_receipt_pin": True,
        "cross_prepare_snapshot_continuation_required": True,
        "generation_alone_is_current_evidence": False,
        "static_manifest_is_current_evidence": False,
        "git_show_index_manifest_is_current_evidence": False,
    }



def receipt_object(payload, key):
    """Return a receipt member only after establishing its JSON object type."""
    value = payload.get(key)
    if not isinstance(value, dict):
        raise ValueError(f"staged_receipt_{key}_not_object")
    return value


def finish_proof():
    # Structural/sealed validation is stable across authorized finish subsets.
    # The receipt's complete run entries authenticate these bytes; current=True
    # would instead compare raw07 with a moving, partially finished worktree.
    parsed, errors = validate_log(STAGE_LOGS["precommit"], False)
    if errors:
        raise RuntimeError("controlled_finish_raw07=" + ";".join(errors))
    records = parsed["records"]
    if not records:
        raise RuntimeError("controlled_finish_missing_precommit_record")
    latest = records[-1]
    execution = latest["execution"]
    if latest["status"] != 0 or not execution["valid"] or execution["status"] != 0:
        raise RuntimeError("controlled_finish_body_not_successful")
    return {"content_snapshot_sha256": latest["snapshot"],
            "index_sha256": latest["index"],
            "precommit_attempt_sha256": latest["digest"]}


def expected_outputs(payload, external_path, digest):
    before = payload.get("manifest_before")
    if not isinstance(before, dict) or before.get("schema_version") != "closeout-fresh-run-v2" \
            or before.get("run_id") != RUN_ID:
        raise ValueError("staged_receipt_manifest_identity_mismatch")
    pre_state = receipt_object(payload, "pre_stage_state")
    post_state = receipt_object(payload, "post_stage_state")
    initial = {"state": "initialized", "execution_state": "not_started",
               "result": "not_run", "run_valid": False,
               "current_evidence_valid": False, "stale": True}
    if any(before.get(key) != value for key, value in initial.items()):
        raise RuntimeError("staged_receipt_source_manifest_not_initialized")
    proof = finish_proof()
    manifest = deepcopy(before)
    manifest.update(state="executed", execution_state="finished", result="pass",
                    run_valid=True, current_evidence_valid=True, stale=False)
    integrity = manifest.get("integrity", {})
    if not isinstance(integrity, dict):
        raise ValueError("staged_receipt_manifest_integrity_not_object")
    manifest["integrity"] = dict(integrity, verified=len(index_paths()))
    manifest["staged_receipt"] = {
        "path": str(external_path), "sha256": digest,
        "payload_sha256": sha256(canonical_json(payload)).hexdigest(),
        "run_output_identity_sha256": payload.get("run_output_identity_sha256"),
        "post_stage_index_sha256": post_state.get("index_sha256"),
        "pre_stage_index_sha256": pre_state.get("index_sha256"),
        "pre_stage_index_tree": pre_state.get("index_tree"),
        "post_stage_index_tree": post_state.get("index_tree"),
    }
    # This identifies one receipt-bound finish generation; it is not a claim
    # that Git's index and the public worktree commit as one generation.
    manifest["publication_generation"] = digest
    manifest["visibility_contract"] = visibility_contract()
    manifest["finish_binding"] = proof
    outputs = {"manifest.json": canonical_json(manifest)}
    boundary = ("Controlled execution and exact staging passed. This is not product "
                "release evidence; formal evidence, Gates, GA and release remain unadvanced.\n")
    publication = (
        f"publication_generation={digest}\n"
        "visibility_exchange_order=index_first\n"
        "visibility_intermediate_state=recoverable_mixed_not_current_evidence\n"
        "cross_index_worktree_atomic=false\n"
        f"current_evidence_authority={CURRENT_EVIDENCE_AUTHORITY}\n"
        "static_manifest_or_git_show_index_is_current_evidence=false\n")
    outputs["report.md"] = (f"# Controlled closeout replay {RUN_ID}\n\n"
        f"**CONTROLLED RUN PASS.**\n{boundary}{publication}"
        f"staged_receipt_sha256={digest}\n").encode("utf-8")
    outputs["verify-report.md"] = (f"# Controlled verification {RUN_ID}\n\n"
        f"**SEALED STAGES AND AUTHENTICATED STAGED RECEIPT: PASS.**\n"
        f"{boundary}{publication}").encode("utf-8")
    encoded_index = payload.get("index_before")
    if not isinstance(encoded_index, str):
        raise ValueError("staged_receipt_index_before_missing")
    replacements = {str(RUN_REL / name): sha256(data).hexdigest()
                    for name, data in outputs.items()}
    found = set()
    lines = []
    for line in encoded_index.splitlines():
        match = re.fullmatch(r"([0-9a-f]{64})  ([^\n]+)", line)
        if not match:
            raise ValueError("staged_receipt_index_before_malformed")
        old_digest, name = match.groups()
        if name in replacements:
            found.add(name)
            old_digest = replacements[name]
        lines.append(f"{old_digest}  {name}\n")
    if found != set(replacements):
        raise ValueError("staged_receipt_index_path_set_mismatch")
    outputs["SHA256SUMS"] = "".join(lines).encode("utf-8")
    return outputs


def validate_run_output_entry(entry):
    """Validate the exact tree_entries schema before any entry is indexed."""
    if not isinstance(entry, dict):
        raise ValueError("staged_receipt_run_output_entry_not_object")
    kind = entry.get("type")
    if kind not in ("file", "directory"):
        raise ValueError("staged_receipt_run_output_entry_type_invalid")
    fields = {"path", "type", "mode"}
    if kind == "file":
        fields.update(("size", "sha256"))
    if set(entry) != fields:
        raise ValueError("staged_receipt_run_output_entry_fields_invalid")
    if type(entry["path"]) is not str or not entry["path"]:
        raise ValueError("staged_receipt_run_output_entry_path_invalid")
    mode = entry["mode"]
    if type(mode) is not int or not 0 <= mode <= 0o7777:
        raise ValueError("staged_receipt_run_output_entry_mode_invalid")
    if kind == "file":
        size = entry["size"]
        if type(size) is not int or size < 0:
            raise ValueError("staged_receipt_run_output_entry_size_invalid")
        digest = entry["sha256"]
        if type(digest) is not str or not re.fullmatch(r"[0-9a-f]{64}", digest):
            raise ValueError("staged_receipt_run_output_entry_sha256_invalid")


def expected_entries(payload, outputs):
    entries = payload.get("run_output_entries")
    if not isinstance(entries, list):
        raise ValueError("staged_receipt_run_output_identity_invalid")
    for original in entries:
        validate_run_output_entry(original)
    if identity_digest(entries) != payload.get("run_output_identity_sha256"):
        raise ValueError("staged_receipt_run_output_identity_invalid")
    replacements = {name: (sha256(data).hexdigest(), len(data))
                    for name, data in outputs.items()}
    found = set()
    result = []
    for original in entries:
        entry = deepcopy(original)
        if entry["type"] == "file" and entry["path"] in replacements:
            name = entry["path"]
            digest, size = replacements[name]
            entry.update(sha256=digest, size=size)
            found.add(name)
        result.append(entry)
    if found != set(FINAL_PATHS):
        raise ValueError("staged_receipt_run_path_set_mismatch")
    return result

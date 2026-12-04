#!/usr/bin/env python3
"""One durable exact-receipt generation pin for each public RUN."""
from hashlib import sha256
import json
import os
from pathlib import Path

from closeout_config import ROOT, RUN_ID, RUN_REL
from _closeout_finish_snapshot import (RECEIPT_IDENTITY_FIELDS, authenticate_receipt_object,
                                      snapshot_binding, snapshot_digest)
from closeout_runlib import canonical_json
from closeout_transaction import (durable_create, encoded, fsync_directory, read_file,
                                  transaction_area)

PIN_FORMAT = "closeout-run-receipt-pin-v1"
GENERATION_FORMAT = "closeout-finish-receipt-generation-v1"
PUBLICATION_FORMAT = "closeout-run-publication-snapshot-v1"


def _run_key():
    return sha256(f"{RUN_ID}\0{RUN_REL}".encode("utf-8")).hexdigest()


def _create_immutable(path, data):
    """Expose only complete fsynced bytes; retain crash temps for later audit."""
    temporary = path.with_name(f".{path.name}.tmp-{os.getpid()}-{os.urandom(8).hex()}")
    try:
        durable_create(temporary, data)
        os.link(temporary, path, follow_symlinks=False)
        fsync_directory(path.parent)
    finally:
        if os.path.lexists(temporary):
            os.unlink(temporary)
            fsync_directory(path.parent)


def finish_pin_path(root=None):
    root = ROOT if root is None else Path(root)
    return root / ".git" / "closeout-transactions" / "finish" / f"run-{_run_key()}.pin.json"


def finish_publication_path(root=None):
    root = ROOT if root is None else Path(root)
    return root / ".git" / "closeout-transactions" / "finish" / \
        f"run-{_run_key()}.publication.json"


def receipt_generation(external, digest, payload, snapshot):
    """Bind every receipt field through its payload digest and exact object identity."""
    if not isinstance(payload, dict) or not isinstance(snapshot, dict):
        raise ValueError("controlled_finish_receipt_generation_containers_invalid")
    identity = snapshot.get("receipt_identity")
    if not isinstance(identity, dict) or set(identity) != set(RECEIPT_IDENTITY_FIELDS):
        raise ValueError("controlled_finish_receipt_identity_invalid")
    payload_digest = sha256(canonical_json(payload)).hexdigest()
    return {
        "format": GENERATION_FORMAT, "run_id": RUN_ID, "run_path": str(RUN_REL),
        "receipt_path": str(external), "receipt_sha256": digest,
        "receipt_payload_sha256": payload_digest,
        "receipt_identity": identity,
        "command_sha256": payload.get("command_sha256"),
        "execution_identities_sha256": sha256(canonical_json(
            payload.get("execution_identities"))).hexdigest(),
        "sealed_execution_sha256": sha256(canonical_json(
            payload.get("sealed_execution"))).hexdigest(),
        "run_output_identity_sha256": payload.get("run_output_identity_sha256"),
        "pre_stage_index_sha256": payload.get("pre_stage_state", {}).get("index_sha256"),
        "pre_stage_index_tree": payload.get("pre_stage_state", {}).get("index_tree"),
        "post_stage_index_sha256": payload.get("post_stage_state", {}).get("index_sha256"),
        "post_stage_index_tree": payload.get("post_stage_state", {}).get("index_tree"),
    }


def _decode_pin(path):
    data = read_file(path)
    if data != data.strip() + b"\n":
        raise ValueError("controlled_finish_receipt_pin_encoding_invalid")
    record = json.loads(data.decode("ascii"))
    if not isinstance(record, dict) or set(record) != {
            "format", "generation", "generation_sha256", "initial_snapshot_sha256"}:
        raise ValueError("controlled_finish_receipt_pin_fields_invalid")
    if record.get("format") != PIN_FORMAT or not isinstance(record.get("generation"), dict):
        raise ValueError("controlled_finish_receipt_pin_format_invalid")
    if data != encoded(record) or record.get("generation_sha256") != sha256(
            canonical_json(record["generation"])).hexdigest():
        raise RuntimeError("controlled_finish_receipt_pin_digest_mismatch")
    return record


def load_finish_pin(external, digest, required=False, root=None):
    """Load only the pin for this RUN; another receipt can never recover it."""
    path = finish_pin_path(root)
    if not os.path.lexists(path):
        if required:
            raise RuntimeError("controlled_finish_receipt_pin_missing")
        return None
    record = _decode_pin(path)
    generation = record["generation"]
    if generation.get("run_id") != RUN_ID or generation.get("run_path") != str(RUN_REL) \
            or generation.get("receipt_path") != str(external) \
            or generation.get("receipt_sha256") != digest:
        raise RuntimeError("controlled_finish_receipt_pin_mismatch")
    return record


def require_pinned_generation(record, generation):
    if not isinstance(record, dict) or record.get("generation") != generation \
            or record.get("generation_sha256") != sha256(canonical_json(generation)).hexdigest():
        raise RuntimeError("controlled_finish_receipt_pin_generation_mismatch")
    return record


def authenticate_finish_pin(external, digest, required=False, root=None):
    """Validate the exact receipt object before recovering any interrupted lock."""
    record = load_finish_pin(external, digest, required=required, root=root)
    if record is None:
        return None
    from closeout_receipt import load_receipt
    payload = load_receipt(external, digest)
    snapshot = {"receipt_identity": authenticate_receipt_object(external, digest)}
    return require_pinned_generation(record, receipt_generation(
        Path(external).resolve(), digest, payload, snapshot))


def pin_finish_receipt(external, digest, payload, snapshot, root=None):
    """Durably create the RUN pin before any finish publication artifact."""
    path = finish_pin_path(root)
    generation = receipt_generation(external, digest, payload, snapshot)
    existing = load_finish_pin(external, digest, root=root)
    if existing is not None:
        return require_pinned_generation(existing, generation)
    transaction_area(ROOT if root is None else root, "finish")
    record = {
        "format": PIN_FORMAT, "generation": generation,
        "generation_sha256": sha256(canonical_json(generation)).hexdigest(),
        "initial_snapshot_sha256": snapshot_digest(snapshot),
    }
    try:
        _create_immutable(path, encoded(record))
    except FileExistsError:
        existing = load_finish_pin(external, digest, required=True, root=root)
        return require_pinned_generation(existing, generation)
    fsync_directory(path.parent)
    return record


def _publication_record(receipt_pin, snapshot):
    binding = snapshot_binding(snapshot)
    return {
        "format": PUBLICATION_FORMAT, "run_id": RUN_ID, "run_path": str(RUN_REL),
        "generation_sha256": receipt_pin["generation_sha256"],
        "snapshot_sha256": sha256(canonical_json(binding)).hexdigest(),
        "snapshot": binding,
    }


def _decode_publication(path, receipt_pin):
    data = read_file(path)
    record = json.loads(data.decode("ascii"))
    if not isinstance(record, dict) or set(record) != {
            "format", "run_id", "run_path", "generation_sha256", "snapshot_sha256",
            "snapshot"} or data != encoded(record):
        raise ValueError("controlled_finish_publication_record_invalid")
    if record["format"] != PUBLICATION_FORMAT or record["run_id"] != RUN_ID \
            or record["run_path"] != str(RUN_REL) \
            or record["generation_sha256"] != receipt_pin["generation_sha256"] \
            or not isinstance(record["snapshot"], dict):
        raise RuntimeError("controlled_finish_publication_generation_mismatch")
    if record["snapshot_sha256"] != sha256(canonical_json(record["snapshot"])).hexdigest():
        raise RuntimeError("controlled_finish_publication_snapshot_digest_mismatch")
    return record


def pin_published_snapshot(receipt_pin, snapshot, root=None):
    """Durably name the only exact public snapshot allowed as current evidence."""
    path = finish_publication_path(root)
    record = _publication_record(receipt_pin, snapshot)
    if os.path.lexists(path):
        existing = _decode_publication(path, receipt_pin)
        if existing != record:
            raise RuntimeError("controlled_finish_published_object_generation_mismatch")
        return existing
    transaction_area(ROOT if root is None else root, "finish")
    try:
        _create_immutable(path, encoded(record))
    except FileExistsError:
        existing = _decode_publication(path, receipt_pin)
        if existing != record:
            raise RuntimeError("controlled_finish_published_object_generation_mismatch")
        return existing
    fsync_directory(path.parent)
    return record


def require_published_snapshot(receipt_pin, snapshot, root=None):
    path = finish_publication_path(root)
    if not os.path.lexists(path):
        raise RuntimeError("controlled_finish_publication_record_missing")
    record = _decode_publication(path, receipt_pin)
    if record != _publication_record(receipt_pin, snapshot):
        raise RuntimeError("controlled_finish_current_object_generation_mismatch")
    return record

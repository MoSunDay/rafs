#!/usr/bin/env python3
"""WP-05 snapshot, durable receipt-pin, and recovery fault controls."""
from copy import deepcopy
from hashlib import sha256
import json
import os
from pathlib import Path
import sys

sys.dont_write_bytecode = True

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
from closeout_runlib import canonical_json

from test_closeout_e2e import (assert_not_pass, copy_staged_repo, document, finish,
                               invoke, ready_repo, run_path, staged_repo)
from test_closeout_atomic_finish import (
    assert_index_first_mixed_state_is_not_current,
    authoritative_current_evidence, injected_finish)

DRIVER = PROJECT / "tests/finish_consistency_fault_driver.py"
DIRECT_DRIVER = PROJECT / "tests/finish_fault_driver.py"


def apply_finish(root, receipt, digest):
    return invoke((sys.executable, DIRECT_DRIVER, "--root", root,
                   "--receipt", receipt, "--digest", digest), root)


def consistency_finish(root, receipt, digest, point):
    return invoke((sys.executable, DRIVER, "--root", root, "--receipt", receipt,
                   "--digest", digest, "--point", point), root)


def rebound_receipt(original, destination):
    receipt = json.loads(original.read_text(encoding="utf-8"))
    payload = deepcopy(receipt["payload"])
    payload["started_at_utc"] = "2000-01-01T00:00:00+00:00"
    receipt["payload"] = payload
    receipt["payload_sha256"] = sha256(canonical_json(payload)).hexdigest()
    data = canonical_json(receipt)
    destination.write_bytes(data)
    return destination, sha256(data).hexdigest()


def test_concurrent_equivalent_rollback_cannot_splice_prepare_and_publish(
        staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    rejected = consistency_finish(root, receipt, digest, "rollback-before-publish")
    assert rejected.returncode != 0
    assert "controlled_finish_publish_source_snapshot_changed" in rejected.stdout
    assert_not_pass(root)
    assert authoritative_current_evidence(root) is False

    recovered = finish(root, receipt, digest)
    assert recovered.returncode == 0, recovered.stdout + recovered.stderr
    assert authoritative_current_evidence(root) is True


def test_equivalent_mutation_between_prepares_never_becomes_current(
        staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    rejected = consistency_finish(root, receipt, digest, "replace-between-prepares")
    assert rejected.returncode != 0
    assert "controlled_finish_post_publication_snapshot_changed" in rejected.stdout
    assert document(root)["run_valid"] is True
    assert authoritative_current_evidence(root) is False

    # The immutable published generation cannot be reauthorized merely because
    # the replacement has identical RUN and index content.
    repeated = finish(root, receipt, digest)
    assert repeated.returncode != 0
    assert "controlled_finish_current_object_generation_mismatch" in repeated.stdout
    assert authoritative_current_evidence(root) is False


def test_receipt_a_interruption_cannot_be_recovered_by_receipt_b(
        staged_repo, tmp_path):
    root, receipt_a, digest_a = copy_staged_repo(staged_repo, tmp_path)
    failed = injected_finish(root, receipt_a, digest_a,
                             "index-exchange", "after", "error")
    assert failed.returncode != 0
    assert_index_first_mixed_state_is_not_current(root, digest_a)
    receipt_b, digest_b = rebound_receipt(receipt_a, tmp_path / "receipt-b.json")

    rejected = apply_finish(root, receipt_b, digest_b)
    assert rejected.returncode != 0
    assert "controlled_finish_receipt_pin_mismatch" in rejected.stdout
    assert_index_first_mixed_state_is_not_current(root, digest_a)

    recovered = finish(root, receipt_a, digest_a)
    assert recovered.returncode == 0, recovered.stdout + recovered.stderr
    assert authoritative_current_evidence(root) is True


def test_identical_replacement_receipt_object_is_not_pinned_generation(
        staged_repo, tmp_path):
    root, receipt_a, digest_a = copy_staged_repo(staged_repo, tmp_path)
    failed = injected_finish(root, receipt_a, digest_a,
                             "index-exchange", "after", "error")
    assert failed.returncode != 0
    replacement = tmp_path / "same-bytes-new-object.json"
    replacement.write_bytes(receipt_a.read_bytes())
    os.replace(replacement, receipt_a)

    rejected = apply_finish(root, receipt_a, digest_a)
    assert rejected.returncode != 0
    assert "controlled_finish_receipt_pin_generation_mismatch" in rejected.stdout
    assert_index_first_mixed_state_is_not_current(root, digest_a)


def test_interrupted_complete_exchanges_require_durable_publication_binding(
        staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    failed = injected_finish(root, receipt, digest, "run-exchange", "after", "error")
    assert failed.returncode != 0
    assert document(root)["run_valid"] is True
    assert authoritative_current_evidence(root) is False

    recovered = finish(root, receipt, digest)
    assert recovered.returncode == 0, recovered.stdout + recovered.stderr
    assert authoritative_current_evidence(root) is True


def assert_durable_object_generation_rejected(root):
    assert authoritative_current_evidence(root) is False
    rejected = invoke((sys.executable, run_path(root) / "tools/closeout_check.py",
                       "final", "--staged"), root)
    assert rejected.returncode != 0, rejected.stdout + rejected.stderr
    assert "fresh_bound_receipt_invalid=controlled_finish_current_object_generation_mismatch" \
        in rejected.stdout
    assert "final_staged_result=FAIL" in rejected.stdout.splitlines()


def test_post_finish_identical_index_replacement_invalidates_publication(
        staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    completed = finish(root, receipt, digest)
    assert completed.returncode == 0, completed.stdout + completed.stderr
    assert authoritative_current_evidence(root) is True

    index = root / ".git/index"
    original = index.read_bytes()
    before = index.stat()
    replacement = root / ".git/index.replacement"
    replacement.write_bytes(original)
    os.chmod(replacement, before.st_mode)
    os.utime(replacement, ns=(before.st_atime_ns, before.st_mtime_ns))
    replacement_inode = replacement.stat().st_ino
    assert replacement_inode != before.st_ino
    os.replace(replacement, index)

    after = index.stat()
    assert index.read_bytes() == original
    assert after.st_ino == replacement_inode != before.st_ino
    assert (after.st_size, after.st_mtime_ns) == (before.st_size, before.st_mtime_ns)
    assert_durable_object_generation_rejected(root)


def test_post_finish_run_in_place_aba_invalidates_publication(
        staged_repo, tmp_path):
    root, receipt, digest = copy_staged_repo(staged_repo, tmp_path)
    completed = finish(root, receipt, digest)
    assert completed.returncode == 0, completed.stdout + completed.stderr
    assert authoritative_current_evidence(root) is True

    target = run_path(root) / "report.md"
    original = target.read_bytes()
    before = target.stat()
    index = root / ".git/index"
    index_before = index.stat()
    mutation = bytes([original[0] ^ 1]) * len(original)
    assert mutation != original and len(mutation) == len(original)
    with target.open("r+b") as stream:
        stream.write(mutation)
        stream.flush()
        os.fsync(stream.fileno())
        stream.seek(0)
        stream.write(original)
        stream.flush()
        os.fsync(stream.fileno())
    os.utime(target, ns=(before.st_atime_ns, before.st_mtime_ns))

    after = target.stat()
    assert target.read_bytes() == original
    assert after.st_ino == before.st_ino
    assert (after.st_size, after.st_mtime_ns) == (before.st_size, before.st_mtime_ns)
    assert after.st_ctime_ns != before.st_ctime_ns
    index_after = index.stat()
    assert (index_after.st_ino, index_after.st_ctime_ns) == \
        (index_before.st_ino, index_before.st_ctime_ns)
    assert_durable_object_generation_rejected(root)

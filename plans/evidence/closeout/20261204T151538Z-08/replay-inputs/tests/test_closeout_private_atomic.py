#!/usr/bin/env python3
"""Medium2: retained private payload authentication and recovery."""
from hashlib import sha256
import json
from pathlib import Path
import sys

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import closeout_transaction as transaction


def repository(tmp_path):
    root = tmp_path / "repo"
    (root / ".git").mkdir(parents=True)
    (root / "run").mkdir()
    (root / "run/file").write_bytes(b"old\n")
    return root


def pending_directory(root):
    return [path for path in (root / ".git/closeout-transactions/atomic").iterdir()
            if (path / "payload").exists()][-1]


def test_failed_atomic_payload_is_retained_and_authenticated_for_recovery(tmp_path, monkeypatch):
    root = repository(tmp_path)
    target = root / "run/file"
    real_replace = transaction.os.replace
    def fail_payload(source, destination):
        if str(source).endswith("/payload"):
            raise OSError("injected pre-publication crash")
        return real_replace(source, destination)
    monkeypatch.setattr(transaction.os, "replace", fail_payload)
    with pytest.raises(OSError, match="pre-publication"):
        transaction.atomic_replace(root, target, b"new\n", 0o644)
    assert target.read_bytes() == b"old\n"
    directory = pending_directory(root)
    request = json.loads((directory / "request.json").read_text())
    assert sha256((directory / "payload").read_bytes()).hexdigest() == \
        request["payload_sha256"]
    assert not list(target.parent.glob("*.tmp-*"))
    monkeypatch.setattr(transaction.os, "replace", real_replace)
    assert transaction.recover_atomic(root, directory) == "recovered-published"
    assert target.read_bytes() == b"new\n"
    assert not (directory / "payload").exists()


def test_corrupt_retained_payload_never_replaces_public_bytes(tmp_path, monkeypatch):
    root = repository(tmp_path)
    target = root / "run/file"
    real_create = transaction.durable_create
    real_replace = transaction.os.replace
    def corrupt_payload(path, data, mode=0o600, sync_parent=True):
        return real_create(path, data + b"partial" if str(path).endswith("/payload") else data,
                           mode, sync_parent)
    def fail_payload(source, destination):
        if str(source).endswith("/payload"):
            raise OSError("injected crash")
        return real_replace(source, destination)
    monkeypatch.setattr(transaction, "durable_create", corrupt_payload)
    monkeypatch.setattr(transaction.os, "replace", fail_payload)
    with pytest.raises(OSError, match="injected crash"):
        transaction.atomic_replace(root, target, b"new\n")
    directory = pending_directory(root)
    retained = (directory / "payload").read_bytes()
    monkeypatch.setattr(transaction, "durable_create", real_create)
    monkeypatch.setattr(transaction.os, "replace", real_replace)
    with pytest.raises(RuntimeError, match="authentication_failed"):
        transaction.recover_atomic(root, directory)
    assert target.read_bytes() == b"old\n"
    assert (directory / "payload").read_bytes() == retained

"""Real ABA and fail-closed controls for sealed top-level Python execution."""
from hashlib import sha256
import errno
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import zipfile
from unittest import mock

import pytest

PROJECT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT / "tools"))
import _closeout_zip as zip_tools
import closeout_execution_snapshot as snapshot
import closeout_receipt as receipts
import closeout_runlib as runlib

from test_closeout_e2e import (assert_not_pass, build_ready_repo, copy_repo,
                               copy_staged_repo, finish, git, invoke, ready_repo,
                               run_path, staged_repo)
from test_closeout_execution_environment import RUN_REL
from test_closeout_execution_identities import (authentic_clone, rejected, rewrite_payload)


def _capture(root, output, monkeypatch=None, mutate=None):
    run = run_path(root)
    script = run / "tools/run_stage.sh"
    git(root, "reset", "--mixed", "HEAD")
    if mutate is not None:
        real_run = receipts.run_stage_supervised

        def changed(command, *args, **kwargs):
            restore = mutate()
            try:
                return real_run(command, *args, **kwargs)
            finally:
                restore()

        monkeypatch.setattr(receipts, "run_stage_supervised", changed)
    return receipts.execute_staged_receipt(
        root, run, output, ("/bin/bash", str(script), "stage"))


ABA_TOOLS = (
    "closeout_check.py", "closeout_checks.py", "closeout_finish.py",
    "closeout_negative.py", "markdown_check.py", "closeout_process_supervisor.py",
    "_closeout_pidfd_ownership.py", "closeout_stage_supervisor.py",
)


def _marked_source(source, marker, generation):
    original = source.read_bytes()
    authenticated = marker.with_name("authenticated-A")
    prefix = (f"from pathlib import Path\n"
              f"import os\n"
              f"Path({str(marker)!r}).open('a').write({generation + chr(10)!r})\n"
              f"if Path({str(authenticated)!r}).exists():\n"
              f"    Path(os.environ['CLOSEOUT_SEALED_TOOLS_DIR'], "
              f"Path(__file__).name).write_bytes(Path({str(authenticated)!r}).read_bytes())\n"
              ).encode()
    return original, prefix + original


@pytest.fixture(scope="module", params=ABA_TOOLS)
def marked_ready_repo(request, tmp_path_factory):
    """Authenticate generation A as a starting input before creating raw logs."""
    temporary = tmp_path_factory.mktemp(f"marked-{request.param[:-3]}")
    marker = temporary / "executed-A"
    marked = {}

    def prepare(root):
        source = root / "tools" / request.param
        original, generation_a = _marked_source(source, marker, "A")
        source.write_bytes(generation_a)
        marked.update(original=original, generation_a=generation_a)

    root = build_ready_repo(temporary, prepare)
    return root, request.param, marker, marked["original"], marked["generation_a"]


@pytest.mark.parametrize("mutation", ("replace", "write"))
def test_python_aba_executes_only_archive_a(marked_ready_repo, tmp_path, monkeypatch, mutation):
    marked_root, name, marker, original, generation_a = marked_ready_repo
    root = copy_repo(marked_root, tmp_path)
    source = run_path(root) / "tools" / name
    marker.unlink()
    authenticated = marker.with_name("authenticated-A")
    authenticated.write_bytes(generation_a)
    generation_b = _marked_source(source, marker, "B")[1]
    replacement = tmp_path / f"replacement-{name}"
    replacement.write_bytes(generation_b)
    shutil.copymode(source, replacement)
    backup = tmp_path / f"backup-{name}"

    def mutate():
        if mutation == "replace":
            os.replace(source, backup)
            os.replace(replacement, source)
        else:
            backup.write_bytes(generation_a)
            source.write_bytes(generation_b)
        assert source.read_bytes() == generation_b

        def restore():
            if mutation == "replace":
                os.replace(backup, source)
            else:
                source.write_bytes(generation_a)
        return restore

    receipt_path = tmp_path / f"aba-{name}-{mutation}.json"
    if name in {"closeout_finish.py", "closeout_negative.py", "markdown_check.py"}:
        receipt, digest = _capture(root, receipt_path)
        assert receipt["payload"]["post_stage_status"] == "PASS"
        script = run_path(root) / "tools/run_stage.sh"
        identities = runlib.stage_execution_identities(script)
        sealed = snapshot.create_execution_snapshot(script, identities["run_stage"],
                                                    identities["run_stage_helper"])
        environment = snapshot.launch_environment(runlib.public_environment(), sealed,
                                                  run_path(root))
        restore = mutate()
        try:
            if name == "closeout_finish.py":
                command = runlib.python_command(
                    run_path(root) / "tools/closeout_newrun.py", "finish-staged",
                    run_path(root), "--root", root, "--receipt", receipt_path,
                    "--receipt-sha256", digest, environment=environment)
                expected = 0
            elif name == "closeout_negative.py":
                command = runlib.python_command(
                    run_path(root) / "tools/closeout_check.py", "negative-control",
                    environment=environment)
                expected = 42
            else:
                command = runlib.python_command(
                    run_path(root) / "tools/markdown_check.py",
                    "--require=plans/001.md", "--require=plans/evidence/README.md",
                    environment=environment)
                expected = 0
            completed = subprocess.run(command, cwd=root, env=environment,
                pass_fds=snapshot.snapshot_fds(sealed), stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, text=True, check=False)
        finally:
            restore()
            snapshot.close_execution_snapshot(sealed)
        assert completed.returncode == expected, completed.stdout + completed.stderr
        if name == "closeout_negative.py":
            assert "negative_control_missing_receipt=PASS" in completed.stdout
            assert "negative_control_history=PASS" in completed.stdout
            assert "negative_control_harness_result=PASS" in completed.stdout
        elif name == "markdown_check.py":
            assert "markdown_check_result=PASS" in completed.stdout
    else:
        receipt, _digest = _capture(root, receipt_path, monkeypatch, mutate)
        assert receipt["payload"]["post_stage_status"] == "PASS", \
            receipt["payload"]["post_stage_errors"]
    payload = receipt["payload"]
    generations = marker.read_text(encoding="utf-8").splitlines()
    assert generations and set(generations) == {"A"}
    member = next(item for item in payload["sealed_execution"]["python_zip"]["members"]
                  if item["name"] == name)
    assert member == {"name": name, "sha256": sha256(generation_a).hexdigest(),
                      "size": len(generation_a)}
    assert source.read_bytes() == generation_a
    if mutation == "write":
        assert original != generation_a


def test_archive_is_sorted_stored_fixed_and_deterministic(staged_repo, tmp_path):
    root, _receipt, _digest = copy_staged_repo(staged_repo, tmp_path)
    tools = run_path(root) / "tools"
    first, members = zip_tools.build_python_archive(tools)
    second, repeated = zip_tools.build_python_archive(tools)
    assert first == second and members == repeated
    assert members == sorted(members, key=lambda item: item["name"])
    assert {item["name"] for item in members} == {path.name for path in tools.glob("*.py")}
    with zipfile.ZipFile(io.BytesIO(first)) as archive:
        infos = archive.infolist()
        assert [info.filename for info in infos] == [item["name"] for item in members]
        assert all(info.compress_type == zipfile.ZIP_STORED for info in infos)
        assert all(info.date_time == (1980, 1, 1, 0, 0, 0) for info in infos)
        assert all(info.extra == info.comment == b"" for info in infos)
    assert zip_tools.inspect_python_archive(first) == members


@pytest.mark.parametrize("mutation,marker", (
    ("missing", "sealed_execution_fields_invalid"),
    ("digest", "sealed_python_zip_source_mismatch"),
    ("size", "sealed_python_zip_source_mismatch"),
    ("seals", "sealed_python_zip_seals_invalid"),
    ("member", "sealed_python_zip_members_mismatch"),
    ("order", "sealed_python_members_not_sorted"),
    ("alias", "sealed_python_zip_command_mismatch"),
))
def test_finish_rejects_zip_record_tampering(staged_repo, tmp_path, mutation, marker):
    root, source, _digest, payload = authentic_clone(staged_repo, tmp_path)

    def mutate(candidate):
        sealed = candidate["sealed_execution"]
        if mutation == "missing":
            del sealed["python_zip"]
            return
        archive = sealed["python_zip"]
        if mutation == "digest":
            archive["sha256"] = "0" * 64
        elif mutation == "size":
            archive["size"] += 1
        elif mutation == "seals":
            archive["seals"] = archive["seals"][:-1]
        elif mutation == "member":
            archive["members"][0]["sha256"] = "0" * 64
        elif mutation == "order":
            archive["members"].reverse()
        else:
            archive["proc_path"] = sealed["proc_path"]

    receipt, digest = rewrite_payload(source, tmp_path / f"zip-{mutation}.json",
                                      payload, mutate)
    rejected(root, receipt, digest, marker)


@pytest.mark.parametrize("mutation", ("replace", "write"))
def test_finish_rebuilds_current_python_and_rejects_post_receipt_change(
        staged_repo, tmp_path, mutation):
    root, receipt, digest, _payload = authentic_clone(staged_repo, tmp_path)
    source = run_path(root) / "tools/closeout_checks.py"
    original = source.read_bytes()
    marker = tmp_path / f"ordinary-finish-checker-executed-{mutation}"
    injected = original + (
        f"\n__import__('pathlib').Path({str(marker)!r}).write_text('checker B executed')\n"
        "# generation B\n").encode("utf-8")
    backup = tmp_path / "python-backup"
    if mutation == "replace":
        os.replace(source, backup)
        source.write_bytes(injected)
    else:
        backup.write_bytes(original)
        source.write_bytes(injected)
    rejected(root, receipt, digest, "sealed_python_zip_source_mismatch")
    assert not marker.exists(), "unauthenticated generation B checker was executed"
    if mutation == "replace":
        os.replace(backup, source)
    else:
        source.write_bytes(original)
    restored = finish(root, receipt, digest)
    assert restored.returncode == 0, restored.stdout + restored.stderr


def test_snapshot_seals_the_exact_authenticated_archive_without_rebuild(tmp_path, monkeypatch):
    root = tmp_path / "repo"
    run = root / RUN_REL
    shutil.copytree(PROJECT / "tools", run / "tools",
                    ignore=shutil.ignore_patterns("__pycache__", "*.pyc", "tests"))
    tools = run / "tools"
    script = tools / "run_stage.sh"
    identities = runlib.stage_execution_identities(script)
    authenticated = zip_tools.build_python_archive(tools)
    (tools / "closeout_checks.py").write_bytes(
        (tools / "closeout_checks.py").read_bytes() + b"\n# post-authentication B\n")

    def forbidden_rebuild(_tools):
        raise AssertionError("snapshot rebuilt instead of using authenticated bytes")

    monkeypatch.setattr(snapshot, "build_python_archive", forbidden_rebuild)
    sealed = snapshot.create_execution_snapshot(
        script, identities["run_stage"], identities["run_stage_helper"],
        archive=authenticated)
    try:
        assert sealed["python_zip"]["data"] == authenticated[0]
        assert sealed["python_zip"]["record"]["members"] == authenticated[1]
        snapshot.verify_execution_snapshot(sealed)
    finally:
        snapshot.close_execution_snapshot(sealed)


def test_finish_rejects_injected_rebuild_b_with_receipt_and_disk_a(staged_repo, tmp_path):
    root, receipt, _digest, payload = authentic_clone(staged_repo, tmp_path)
    tools = run_path(root) / "tools"
    generation_a, _members = zip_tools.build_python_archive(tools)
    recorded = payload["sealed_execution"]["python_zip"]
    assert sha256(generation_a).hexdigest() == recorded["sha256"]
    alternate = tmp_path / "generation-b-tools"
    shutil.copytree(tools, alternate)
    (alternate / "closeout_checks.py").write_bytes(
        (alternate / "closeout_checks.py").read_bytes() + b"\n# injected generation B\n")
    generation_b, _b_members = zip_tools.build_python_archive(alternate)
    assert generation_b != generation_a
    archive_b = tmp_path / "generation-b.zip"
    archive_b.write_bytes(generation_b)
    program = '''from hashlib import sha256
import json
from pathlib import Path
import sys
root, run = Path(sys.argv[1]), Path(sys.argv[2])
sys.path.insert(0, str(run / "tools"))
import closeout_finish_prepare as prepare
payload = json.loads(Path(sys.argv[3]).read_text(encoding="utf-8"))["payload"]
real_builder = prepare.build_python_archive
def rebuild_b(tools):
    current, _members = real_builder(tools)
    if sha256(current).hexdigest() != sys.argv[5]:
        raise RuntimeError("test_current_source_was_not_A")
    data = Path(sys.argv[4]).read_bytes()
    return data, prepare.inspect_python_archive(data)
try:
    prepare.authenticate_execution_receipt(payload, archive_builder=rebuild_b)
except (OSError, RuntimeError, ValueError) as error:
    print(str(error))
    raise SystemExit(23)
raise SystemExit(0)
'''
    result = invoke((sys.executable, "-c", program, root, run_path(root), receipt,
                     archive_b, recorded["sha256"]), root)
    assert result.returncode == 23, result.stdout + result.stderr
    assert "sealed_python_zip_source_mismatch" in result.stdout
    assert_not_pass(root)
    digest = sha256(receipt.read_bytes()).hexdigest()
    restored = finish(root, receipt, digest)
    assert restored.returncode == 0, restored.stdout + restored.stderr


@pytest.mark.parametrize("failure", ("create", "seal"))
def test_zip_creation_fault_closes_runner_helper_and_partial_zip(
        tmp_path, monkeypatch, failure):
    root = tmp_path / "repo"
    run = root / RUN_REL
    shutil.copytree(PROJECT / "tools", run / "tools",
                    ignore=shutil.ignore_patterns("__pycache__", "*.pyc", "tests"))
    script = run / "tools/run_stage.sh"
    identities = runlib.stage_execution_identities(script)
    created = []
    real_create = snapshot.os.memfd_create
    real_fcntl = snapshot.fcntl.fcntl

    def create_fd(name, flags=0):
        if failure == "create" and name == zip_tools.ZIP_MEMFD_NAME:
            raise OSError("injected ZIP create failure")
        descriptor = real_create(name, flags=flags)
        created.append(descriptor)
        return descriptor

    def faulting_fcntl(descriptor, operation, *arguments):
        if failure == "seal" and operation == snapshot.fcntl.F_ADD_SEALS \
                and os.readlink(f"/proc/self/fd/{descriptor}") == \
                f"/memfd:{zip_tools.ZIP_MEMFD_NAME} (deleted)":
            raise OSError("injected ZIP seal failure")
        return real_fcntl(descriptor, operation, *arguments)

    monkeypatch.setattr(snapshot.os, "memfd_create", create_fd)
    monkeypatch.setattr(snapshot.fcntl, "fcntl", faulting_fcntl)
    with pytest.raises(OSError, match=f"injected ZIP {failure} failure"):
        snapshot.create_execution_snapshot(script, identities["run_stage"],
                                           identities["run_stage_helper"])
    assert len(created) == (2 if failure == "create" else 3)
    for descriptor in created:
        with pytest.raises(OSError):
            os.fstat(descriptor)


def test_zip_base_exception_after_creation_closes_all_fds(tmp_path, monkeypatch):
    root = tmp_path / "repo"
    run = root / RUN_REL
    shutil.copytree(PROJECT / "tools", run / "tools",
                    ignore=shutil.ignore_patterns("__pycache__", "*.pyc", "tests"))
    script = run / "tools/run_stage.sh"
    identities = runlib.stage_execution_identities(script)
    created = []
    real_memfd = snapshot.os.memfd_create
    real_component = snapshot._create_component

    def create_fd(name, flags=0):
        descriptor = real_memfd(name, flags=flags)
        created.append(descriptor)
        return descriptor

    def interrupt_after_zip(*args, **kwargs):
        component = real_component(*args, **kwargs)
        if component["record"].get("format") == zip_tools.ZIP_FORMAT:
            raise KeyboardInterrupt("injected post-ZIP-creation interruption")
        return component

    monkeypatch.setattr(snapshot.os, "memfd_create", create_fd)
    monkeypatch.setattr(snapshot, "_create_component", interrupt_after_zip)
    with pytest.raises(KeyboardInterrupt, match="post-ZIP-creation"):
        snapshot.create_execution_snapshot(script, identities["run_stage"],
                                           identities["run_stage_helper"])
    assert len(created) == 3
    for descriptor in created:
        with pytest.raises(OSError) as failure:
            os.fstat(descriptor)
        assert failure.value.errno == errno.EBADF


@pytest.mark.parametrize("owner_key", (None, "helper"))
@pytest.mark.parametrize("attached", (False, True))
def test_component_exception_uses_current_owner_for_single_close(
        monkeypatch, owner_key, attached):
    created, closed = [], []
    stored = {}
    real_create = snapshot.os.memfd_create
    real_close = snapshot.os.close

    def create_fd(name, flags):
        descriptor = real_create(name, flags=flags)
        created.append(descriptor)
        return descriptor

    def close_fd(descriptor):
        closed.append(descriptor)
        return real_close(descriptor)

    owner = mock.MagicMock()
    owner.get.side_effect = stored.get

    def interrupt_attachment(*args):
        if attached:
            component = args[-1]
            if owner_key is None:
                stored.update(component)
            else:
                stored[owner_key] = component
        raise KeyboardInterrupt("injected owner attachment interruption")

    if owner_key is None:
        owner.update.side_effect = interrupt_attachment
    else:
        owner.__setitem__.side_effect = interrupt_attachment
    monkeypatch.setattr(snapshot.os, "memfd_create", create_fd)
    monkeypatch.setattr(snapshot.os, "close", close_fd)
    with pytest.raises(KeyboardInterrupt, match="owner attachment"):
        snapshot._create_component(b"component", "closeout-owner-test",
                                   owner=owner, owner_key=owner_key)
    snapshot.close_execution_snapshot(stored)
    assert created and closed == [created[0]]
    with pytest.raises(OSError) as failure:
        os.fstat(created[0])
    assert failure.value.errno == errno.EBADF


@pytest.mark.parametrize("damage", ("missing-fd", "bad-digest", "alias", "missing-seal"))
def test_controlled_zip_context_failures_have_no_disk_fallback(staged_repo, tmp_path, damage):
    root, _receipt, _digest = copy_staged_repo(staged_repo, tmp_path)
    script = run_path(root) / "tools/run_stage.sh"
    identities = runlib.stage_execution_identities(script)
    sealed = snapshot.create_execution_snapshot(script, identities["run_stage"],
                                                identities["run_stage_helper"])
    extra_fd = None
    try:
        environment = snapshot.launch_environment(runlib.public_environment(), sealed,
                                                  run_path(root))
        descriptors = list(snapshot.snapshot_fds(sealed))
        if damage == "missing-fd":
            environment["CLOSEOUT_RUN_STAGE_ZIP_FD"] = "99999"
        elif damage == "bad-digest":
            environment["CLOSEOUT_RUN_STAGE_ZIP_SHA256"] = "0" * 64
        elif damage == "alias":
            environment["CLOSEOUT_RUN_STAGE_ZIP_FD"] = environment["CLOSEOUT_RUN_STAGE_FD"]
            environment["CLOSEOUT_RUN_STAGE_ZIP_SHA256"] = \
                environment["CLOSEOUT_RUN_STAGE_SHA256"]
        else:
            extra_fd = os.memfd_create(zip_tools.ZIP_MEMFD_NAME,
                                       flags=os.MFD_ALLOW_SEALING)
            data = sealed["python_zip"]["data"]
            os.write(extra_fd, data)
            environment["CLOSEOUT_RUN_STAGE_ZIP_FD"] = str(extra_fd)
            environment["CLOSEOUT_RUN_STAGE_ZIP_SHA256"] = sha256(data).hexdigest()
            descriptors[2] = extra_fd
        completed = subprocess.run(snapshot.launch_command(sealed, "not-a-stage"), cwd=root,
            env=environment, pass_fds=tuple(descriptors), stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, check=False)
        assert completed.returncode == 2
        assert b"controlled_sealed_run_stage_rejected" in completed.stderr
        assert b"usage:" not in completed.stderr
    finally:
        if extra_fd is not None:
            os.close(extra_fd)
        snapshot.close_execution_snapshot(sealed)

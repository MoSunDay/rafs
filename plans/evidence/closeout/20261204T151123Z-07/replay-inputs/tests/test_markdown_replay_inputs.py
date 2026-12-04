#!/usr/bin/env python3
"""Authenticated replay-input copies must not break markdown link checks."""
from pathlib import Path
import subprocess
import sys

sys.dont_write_bytecode = True
TOOLS = Path(__file__).resolve().parents[1] / "tools"

README = """# Evidence register

- [report](closeout/20990101T000000Z-01/report.md)
- [plan](../006-delivery-assurance.md)
"""
COPY = """# Evidence register (authenticated copy)

- [report](closeout/20990101T000000Z-01/report.md)
"""


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def check(root):
    return subprocess.run(
        (sys.executable, "-I", "-B", str(TOOLS / "markdown_check.py")),
        cwd=root, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        text=True, check=False)


def test_live_register_links_resolve(tmp_path):
    write(tmp_path / "plans/evidence/README.md", README)
    write(tmp_path / "plans/evidence/closeout/20990101T000000Z-01/report.md",
          "# report\n")
    write(tmp_path / "plans/006-delivery-assurance.md", "# contract\n")
    completed = check(tmp_path)
    assert completed.returncode == 0, completed.stdout
    assert "markdown_replay_input_copies_skipped=0" in completed.stdout
    assert "markdown_check_result=PASS" in completed.stdout


def test_authenticated_copy_is_not_link_checked(tmp_path):
    write(tmp_path / "plans/evidence/README.md", README)
    write(tmp_path / "plans/evidence/closeout/20990101T000000Z-01/report.md",
          "# report\n")
    write(tmp_path / "plans/006-delivery-assurance.md", "# contract\n")
    copied = ("plans/evidence/closeout/20990101T000000Z-99/replay-inputs/"
              "plans/evidence/README.md")
    write(tmp_path / copied, COPY)
    completed = check(tmp_path)
    assert completed.returncode == 0, completed.stdout
    assert "markdown_replay_input_copies_skipped=1" in completed.stdout
    assert ("markdown_replay_input_copy_skipped=plans/evidence/closeout/"
            "20990101T000000Z-99/replay-inputs") in completed.stdout
    assert "markdown_check_result=PASS" in completed.stdout


def test_replay_inputs_outside_run_directory_is_still_checked(tmp_path):
    write(tmp_path / "plans/evidence/README.md", README)
    write(tmp_path / "plans/evidence/closeout/20990101T000000Z-01/report.md",
          "# report\n")
    write(tmp_path / "plans/006-delivery-assurance.md", "# contract\n")
    write(tmp_path / "plans/evidence/closeout/replay-inputs/README.md", COPY)
    completed = check(tmp_path)
    assert completed.returncode != 0
    assert "markdown_replay_input_copies_skipped=0" in completed.stdout
    assert "missing link target: closeout/20990101T000000Z-01/report.md" \
        in completed.stdout
    assert "markdown_check_result=FAIL" in completed.stdout


def test_copy_bytes_stay_exact_for_authentication(tmp_path):
    copied = ("plans/evidence/closeout/20990101T000000Z-99/replay-inputs/"
              "plans/evidence/README.md")
    write(tmp_path / copied, COPY)
    write(tmp_path / "plans/evidence/README.md", README)
    completed = check(tmp_path)
    assert (tmp_path / copied).read_bytes() == COPY.encode("utf-8")
    assert completed.returncode != 0

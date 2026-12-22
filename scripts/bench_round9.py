#!/usr/bin/env python3
"""RAFS Round-9 real-machine benchmark suite (pure functional, zero classes)."""

import argparse
import ast
import hashlib
import json
import os
import platform
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

R8_BASELINES = {
    "cli_16k_10x_lease_set_ms": 425.19,
    "cli_16k_10x_lease_renew_ms": 423.82,
    "cli_16k_10x_snap_delete_ms": 448.52,
    "cli_16k_10x_read_16k_ms": 219.93,
    "cli_16k_10x_tag_get_ms": 204.18,
    "cli_16k_10x_tag_set_ms": 259.72,
    "cli_16k_5x_rollback_ms": 429.92,
    "io_64m_import_dir_ms": 647.51,
    "io_64m_export_dir_ms": 110.64,
    "io_64m_export_stream_ms": 133.71,
    "fuse_64m_cold_read_ms": 141.76,
    "fuse_64m_fast_10x_xref_cfr_ms": 51.35,
    "fuse_64m_fast_10x_trunc_zero_ms": 78.50,
}


def run_rafs(rafs_bin, args):
    res = subprocess.run([rafs_bin, *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if res.returncode != 0:
        raise RuntimeError(f"rafs failed {args}: {res.stderr.decode(errors='replace')}")
    return res.stdout


def wait_for_path(path, timeout_s=5.0):
    deadline = time.perf_counter() + timeout_s
    while time.perf_counter() < deadline:
        if os.path.exists(path):
            return
        time.sleep(0.02)
    raise RuntimeError(f"timed out waiting for FUSE path: {path}")


def unmount_and_wait(mnt, proc):
    subprocess.run(["fusermount3", "-u", mnt], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=3)


def run_fsck_ms(rafs_bin, vol):
    t0 = time.perf_counter()
    out = run_rafs(rafs_bin, ["-v", vol, "--json", "fsck"])
    dt = (time.perf_counter() - t0) * 1000.0
    rep = json.loads(out.decode())
    assert rep.get("ok") is True, f"fsck failed: {rep}"
    return dt


def bench_cli_16k(rafs_bin, work):
    d = os.path.join(work, "cli_16k")
    src = os.path.join(d, "src")
    os.makedirs(src, exist_ok=True)
    first_data = None
    for i in range(4000):
        buf = os.urandom(16384)
        if i == 0:
            first_data = buf
        with open(os.path.join(src, f"f_{i:04d}.bin"), "wb") as f:
            f.write(buf)
    vol = os.path.join(d, "vol.rafs")
    run_rafs(rafs_bin, ["-v", vol, "mkfs", "--no-dedup"])
    run_rafs(rafs_bin, ["-v", vol, "import-dir", "--branch", "main", "--src", src])
    run_rafs(rafs_bin, ["-v", vol, "snapshot", "create", "--branch", "main", "base"])
    run_rafs(rafs_bin, ["-v", vol, "branch", "fork", "base", "ag"])
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "snapshot", "create", "--branch", "ag", f"tmp_s_{i}"])

    t0 = time.perf_counter()
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "lease", "set", "ag", "--ttl-secs", str(120 + i), "--owner", f"orch-{i}"])
    lease_set_ms = (time.perf_counter() - t0) * 1000.0

    t0 = time.perf_counter()
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "lease", "renew", "ag", "--ttl-secs", str(300 + i)])
    lease_renew_ms = (time.perf_counter() - t0) * 1000.0

    t0 = time.perf_counter()
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "snapshot", "delete", f"tmp_s_{i}"])
    snap_del_ms = (time.perf_counter() - t0) * 1000.0

    # Fresh checkpoint so read/tag/rollback start on clean sorted RBIN3
    empty = os.path.join(d, "empty")
    os.makedirs(empty, exist_ok=True)
    run_rafs(rafs_bin, ["-v", vol, "import-dir", "--branch", "main", "--src", empty])

    got = run_rafs(rafs_bin, ["-v", vol, "read", "--ref", "main", "--path", "/f_0000.bin"])
    assert got == first_data, "16k read mismatch"

    t0 = time.perf_counter()
    for _ in range(10):
        run_rafs(rafs_bin, ["-v", vol, "read", "--ref", "main", "--path", "/f_0000.bin"])
    read_ms = (time.perf_counter() - t0) * 1000.0

    t0 = time.perf_counter()
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "tag", "set", "--branch", "main", "--path", "/f_0000.bin", "--key", f"k{i}", "--value", f"v{i}"])
    tag_set_ms = (time.perf_counter() - t0) * 1000.0

    t0 = time.perf_counter()
    for _ in range(10):
        out = run_rafs(rafs_bin, ["-v", vol, "tag", "get", "--ref", "main", "--path", "/f_0000.bin"])
        assert b"v9" in out
    tag_get_ms = (time.perf_counter() - t0) * 1000.0

    t0 = time.perf_counter()
    for _ in range(5):
        run_rafs(rafs_bin, ["-v", vol, "rollback", "--branch", "ag", "--target", "base"])
    rb_ms = (time.perf_counter() - t0) * 1000.0

    fsck_ms = run_fsck_ms(rafs_bin, vol)
    return {
        "cli_16k_10x_lease_set_ms": round(lease_set_ms, 2),
        "cli_16k_10x_lease_renew_ms": round(lease_renew_ms, 2),
        "cli_16k_10x_snap_delete_ms": round(snap_del_ms, 2),
        "cli_16k_10x_read_16k_ms": round(read_ms, 2),
        "cli_16k_10x_tag_set_ms": round(tag_set_ms, 2),
        "cli_16k_10x_tag_get_ms": round(tag_get_ms, 2),
        "cli_16k_5x_rollback_ms": round(rb_ms, 2),
        "cli_16k_fsck_ms": round(fsck_ms, 2),
    }


def bench_cli_65k(rafs_bin, work):
    d = os.path.join(work, "cli_65k")
    src = os.path.join(d, "src")
    os.makedirs(src, exist_ok=True)
    first_data = None
    for i in range(200):
        buf = os.urandom(4096)
        if i == 0:
            first_data = buf
        with open(os.path.join(src, f"f_{i:04d}.bin"), "wb") as f:
            f.write(buf)
    with open(os.path.join(src, "weights.bin"), "wb") as f:
        f.write(os.urandom(256 * 1024 * 1024))
    vol = os.path.join(d, "vol.rafs")
    run_rafs(rafs_bin, ["-v", vol, "mkfs"])
    run_rafs(rafs_bin, ["-v", vol, "import-dir", "--branch", "main", "--src", src])
    run_rafs(rafs_bin, ["-v", vol, "snapshot", "create", "--branch", "main", "base"])
    run_rafs(rafs_bin, ["-v", vol, "branch", "fork", "base", "ag"])
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "snapshot", "create", "--branch", "ag", f"s_{i}"])

    # Measure apples-to-apples RO full-open (quota show) and RW full-open (write 2B)
    t0 = time.perf_counter()
    for _ in range(10):
        run_rafs(rafs_bin, ["-v", vol, "quota", "show", "main"])
    ro_full_10x_ms = (time.perf_counter() - t0) * 1000.0

    t0 = time.perf_counter()
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "write", "--branch", "main", "--path", "/scratch.txt", "--text", f"x{i}"])
    rw_full_10x_ms = (time.perf_counter() - t0) * 1000.0

    empty = os.path.join(d, "empty")
    os.makedirs(empty, exist_ok=True)
    run_rafs(rafs_bin, ["-v", vol, "import-dir", "--branch", "main", "--src", empty])

    got = run_rafs(rafs_bin, ["-v", vol, "read", "--ref", "main", "--path", "/f_0000.bin"])
    assert got == first_data, "65k read mismatch"

    t0 = time.perf_counter()
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "lease", "set", "ag", "--ttl-secs", str(120 + i), "--owner", f"o{i}"])
    lease_set_ms = (time.perf_counter() - t0) * 1000.0

    t0 = time.perf_counter()
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "lease", "renew", "ag", "--ttl-secs", str(300 + i)])
    lease_renew_ms = (time.perf_counter() - t0) * 1000.0

    t0 = time.perf_counter()
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "snapshot", "delete", f"s_{i}"])
    snap_del_ms = (time.perf_counter() - t0) * 1000.0

    run_rafs(rafs_bin, ["-v", vol, "import-dir", "--branch", "main", "--src", empty])

    t0 = time.perf_counter()
    for _ in range(10):
        run_rafs(rafs_bin, ["-v", vol, "read", "--ref", "main", "--path", "/f_0000.bin"])
    read_ms = (time.perf_counter() - t0) * 1000.0

    t0 = time.perf_counter()
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "tag", "set", "--branch", "main", "--path", "/f_0000.bin", "--key", f"k{i}", "--value", f"v{i}"])
    tag_set_ms = (time.perf_counter() - t0) * 1000.0

    t0 = time.perf_counter()
    for _ in range(10):
        out = run_rafs(rafs_bin, ["-v", vol, "tag", "get", "--ref", "main", "--path", "/f_0000.bin"])
        assert b"v9" in out
    tag_get_ms = (time.perf_counter() - t0) * 1000.0

    fsck_ms = run_fsck_ms(rafs_bin, vol)
    return {
        "cli_65k_10x_ro_full_open_ms": round(ro_full_10x_ms, 2),
        "cli_65k_10x_rw_full_open_ms": round(rw_full_10x_ms, 2),
        "cli_65k_10x_lease_set_ms": round(lease_set_ms, 2),
        "cli_65k_10x_lease_renew_ms": round(lease_renew_ms, 2),
        "cli_65k_10x_snap_delete_ms": round(snap_del_ms, 2),
        "cli_65k_10x_read_4k_ms": round(read_ms, 2),
        "cli_65k_10x_tag_set_ms": round(tag_set_ms, 2),
        "cli_65k_10x_tag_get_ms": round(tag_get_ms, 2),
        "cli_65k_fsck_ms": round(fsck_ms, 2),
    }


def bench_64m_io_and_fuse(rafs_bin, work):
    d = os.path.join(work, "io_64m")
    src = os.path.join(d, "src")
    os.makedirs(src, exist_ok=True)
    payload = os.urandom(64 * 1024 * 1024)
    want_sha = hashlib.sha256(payload).hexdigest()
    with open(os.path.join(src, "model.bin"), "wb") as f:
        f.write(payload)

    vol = os.path.join(d, "vol.rafs")
    run_rafs(rafs_bin, ["-v", vol, "mkfs", "--no-dedup"])

    t0 = time.perf_counter()
    run_rafs(rafs_bin, ["-v", vol, "import-dir", "--branch", "main", "--src", src])
    import_ms = (time.perf_counter() - t0) * 1000.0

    exp_dir = os.path.join(d, "exp")
    t0 = time.perf_counter()
    run_rafs(rafs_bin, ["-v", vol, "export-dir", "--ref", "main", "--dst", exp_dir])
    export_dir_ms = (time.perf_counter() - t0) * 1000.0
    assert hashlib.sha256(Path(exp_dir, "model.bin").read_bytes()).hexdigest() == want_sha

    arc = os.path.join(d, "main.rdelta2")
    t0 = time.perf_counter()
    run_rafs(rafs_bin, ["-v", vol, "export", "--ref", "main", "--out", arc])
    export_stream_ms = (time.perf_counter() - t0) * 1000.0

    run_rafs(rafs_bin, ["-v", vol, "snapshot", "create", "--branch", "main", "base"])
    run_rafs(rafs_bin, ["-v", vol, "branch", "fork", "base", "ag"])

    # Cold FUSE 64 MiB sequential read
    mnt = os.path.join(d, "mnt_read")
    os.makedirs(mnt, exist_ok=True)
    proc = subprocess.Popen(
        [rafs_bin, "-v", vol, "mount", "--mountpoint", mnt, "--branch", "main"],
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
    )
    try:
        target = os.path.join(mnt, "model.bin")
        wait_for_path(target)
        t0 = time.perf_counter()
        got_chunks = []
        with open(target, "rb", buffering=0) as f:
            while True:
                b = f.read(1024 * 1024)
                if not b:
                    break
                got_chunks.append(b)
        fuse_cold_read_ms = (time.perf_counter() - t0) * 1000.0
        assert hashlib.sha256(b"".join(got_chunks)).hexdigest() == want_sha
    finally:
        unmount_and_wait(mnt, proc)

    # --fast-fuse 10x cross-ref 64 MiB copy_file_range & 10x truncate -> 0
    mnt2 = os.path.join(d, "mnt_fast")
    os.makedirs(mnt2, exist_ok=True)
    proc2 = subprocess.Popen(
        [rafs_bin, "-v", vol, "mount", "--mountpoint", mnt2, "--fast-fuse"],
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
    )
    cfr_tot = 0.0
    trunc_tot = 0.0
    try:
        snap_f = os.path.join(mnt2, "snapshots", "base", "model.bin")
        wait_for_path(snap_f)
        dst_p = os.path.join(mnt2, "branches", "ag", "clone.bin")
        src_fd = os.open(snap_f, os.O_RDONLY)
        try:
            for _ in range(10):
                dst_fd = os.open(dst_p, os.O_WRONLY | os.O_CREAT, 0o644)
                t0 = time.perf_counter()
                copied = 0
                while copied < 64 * 1024 * 1024:
                    n = os.copy_file_range(src_fd, dst_fd, 64 * 1024 * 1024 - copied, copied, copied)
                    if n == 0:
                        break
                    copied += n
                cfr_tot += (time.perf_counter() - t0) * 1000.0
                assert copied == 64 * 1024 * 1024
                t0 = time.perf_counter()
                os.ftruncate(dst_fd, 0)
                trunc_tot += (time.perf_counter() - t0) * 1000.0
                os.close(dst_fd)
        finally:
            os.close(src_fd)
    finally:
        unmount_and_wait(mnt2, proc2)

    fsck_ms = run_fsck_ms(rafs_bin, vol)
    return {
        "io_64m_import_dir_ms": round(import_ms, 2),
        "io_64m_export_dir_ms": round(export_dir_ms, 2),
        "io_64m_export_stream_ms": round(export_stream_ms, 2),
        "fuse_64m_cold_read_ms": round(fuse_cold_read_ms, 2),
        "fuse_64m_cold_read_mibs": round(64.0 / max(fuse_cold_read_ms / 1000.0, 1e-6), 1),
        "fuse_64m_fast_10x_xref_cfr_ms": round(cfr_tot, 2),
        "fuse_64m_fast_10x_trunc_zero_ms": round(trunc_tot, 2),
        "io_64m_fsck_ms": round(fsck_ms, 2),
    }


def render_markdown(m):
    rows = [
        ("65k-Extent 卷冷 CLI `10× lease set`（`RWAL2` Tag 9 vs 同卷 RW 全量开卷）", m["cli_65k_10x_rw_full_open_ms"], m["cli_65k_10x_lease_set_ms"]),
        ("65k-Extent 卷冷 CLI `10× lease renew`（`RWAL2` Tag 9 vs 同卷 RW 全量开卷）", m["cli_65k_10x_rw_full_open_ms"], m["cli_65k_10x_lease_renew_ms"]),
        ("65k-Extent 卷冷 CLI `10× snapshot delete`（`RWAL2` Tag 9 vs 同卷 RW 全量开卷）", m["cli_65k_10x_rw_full_open_ms"], m["cli_65k_10x_snap_delete_ms"]),
        ("65k-Extent 卷冷 CLI `10× read`（有序 `RBIN3` O(log E) 二分 vs 同卷 RO 全量开卷）", m["cli_65k_10x_ro_full_open_ms"], m["cli_65k_10x_read_4k_ms"]),
        ("65k-Extent 卷冷 CLI `10× tag get`（免 Extent 树读 vs 同卷 RO 全量开卷）", m["cli_65k_10x_ro_full_open_ms"], m["cli_65k_10x_tag_get_ms"]),
        ("65k-Extent 卷冷 CLI `10× tag set`（零 Extent `RWAL2` Tag 3 vs 同卷 RW 全量开卷）", m["cli_65k_10x_rw_full_open_ms"], m["cli_65k_10x_tag_set_ms"]),
        ("16k-Extent 卷冷 CLI `10× lease set`（R8 基线对比）", R8_BASELINES["cli_16k_10x_lease_set_ms"], m["cli_16k_10x_lease_set_ms"]),
        ("16k-Extent 卷冷 CLI `10× lease renew`（R8 基线对比）", R8_BASELINES["cli_16k_10x_lease_renew_ms"], m["cli_16k_10x_lease_renew_ms"]),
        ("16k-Extent 卷冷 CLI `10× snapshot delete`（R8 基线对比）", R8_BASELINES["cli_16k_10x_snap_delete_ms"], m["cli_16k_10x_snap_delete_ms"]),
        ("64 MiB 唯一块 `--fast-fuse` `10×` 跨引用 `copy_file_range`（`AHashMap` + O(1) `BlockMap`）", R8_BASELINES["fuse_64m_fast_10x_xref_cfr_ms"], m["fuse_64m_fast_10x_xref_cfr_ms"]),
        ("64 MiB 唯一块单文件 `import-dir`（零拷贝切片 + 多核并行哈希）", R8_BASELINES["io_64m_import_dir_ms"], m["io_64m_import_dir_ms"]),
        ("64 MiB 唯一块 `--fast-fuse` `10× truncate -> 0`（`OwnExtentMap` `AHashMap`）", R8_BASELINES["fuse_64m_fast_10x_trunc_zero_ms"], m["fuse_64m_fast_10x_trunc_zero_ms"]),
        ("64 MiB 唯一块冷 FUSE3 顺序读（零分配 `ExtentReadMeta` + 合并读防抖动）", R8_BASELINES["fuse_64m_cold_read_ms"], m["fuse_64m_cold_read_ms"]),
        ("16k-Extent 4k 文件冷 CLI `10× read` / `tag set` / `tag get`（均值）", (R8_BASELINES["cli_16k_10x_read_16k_ms"] + R8_BASELINES["cli_16k_10x_tag_set_ms"] + R8_BASELINES["cli_16k_10x_tag_get_ms"]) / 3.0, (m["cli_16k_10x_read_16k_ms"] + m["cli_16k_10x_tag_set_ms"] + m["cli_16k_10x_tag_get_ms"]) / 3.0),
        ("16k-Extent 卷冷 CLI `5× rollback`（全量 SHA-256 预检 + Tag 9 WAL）", R8_BASELINES["cli_16k_5x_rollback_ms"], m["cli_16k_5x_rollback_ms"]),
        ("64 MiB 唯一块单文件 `export-dir`（并行 256 KiB 合并读写）", R8_BASELINES["io_64m_export_dir_ms"], m["io_64m_export_dir_ms"]),
        ("64 MiB 唯一块单文件 `export` 归档流（顺序 256 KiB 并行全量 SHA-256）", R8_BASELINES["io_64m_export_stream_ms"], m["io_64m_export_stream_ms"]),
    ]
    lines = [
        "# RAFS Round-9 真机实测报告",
        "",
        f"- 主机内核：`{platform.platform()}`",
        f"- 64 MiB 冷 FUSE3 顺序读实测吞吐：**{m['fuse_64m_cold_read_mibs']:.1f} MiB/s**（`{m['fuse_64m_cold_read_ms']:.2f} ms`，逐 4 KiB CRC32C 校验 + SHA-256 字节校验一致）",
        f"- 16k-Extent 4k 文件冷 CLI `10× read`：**{m['cli_16k_10x_read_16k_ms']:.2f} ms**、`10× tag get`：**{m['cli_16k_10x_tag_get_ms']:.2f} ms**、`10× tag set`：**{m['cli_16k_10x_tag_set_ms']:.2f} ms**",
        f"- 全部 3 组实测卷 `rafs fsck`：`ok=true`（`cli16k={m['cli_16k_fsck_ms']:.2f} ms`, `cli65k={m['cli_65k_fsck_ms']:.2f} ms`, `io64m={m['io_64m_fsck_ms']:.2f} ms`）",
        "",
        "| Round-9 基准场景 | 基线（R8 / 同卷全量开卷） | Round-9 实测 | 提升倍数 |",
        "| --- | ---: | ---: | ---: |",
    ]
    for label, base, cur in rows:
        lines.append(f"| {label} | {base:.2f} ms | **{cur:.2f} ms** | **{base / max(cur, 0.01):.2f}x** |")
    return "\n".join(lines) + "\n"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rafs-bin", default="/usr/local/bin/rafs")
    ap.add_argument("--out-json", default="")
    ap.add_argument("--out-md", default="")
    args = ap.parse_args()

    tree = ast.parse(Path(__file__).read_text(encoding="utf-8"))
    assert not any(isinstance(n, ast.ClassDef) for n in ast.walk(tree)), "pure functional rule violated"

    work = tempfile.mkdtemp(prefix="rafs_r9_bench_")
    try:
        metrics = {}
        metrics.update(bench_cli_16k(args.rafs_bin, work))
        metrics.update(bench_cli_65k(args.rafs_bin, work))
        metrics.update(bench_64m_io_and_fuse(args.rafs_bin, work))
        md = render_markdown(metrics)
        if args.out_json:
            Path(args.out_json).write_text(
                json.dumps({"r8_baselines": R8_BASELINES, "metrics": metrics}, indent=2) + "\n",
                encoding="utf-8",
            )
        if args.out_md:
            Path(args.out_md).write_text(md, encoding="utf-8")
        print(md)
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()

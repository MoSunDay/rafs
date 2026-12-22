#!/usr/bin/env python3
"""Round-8 live Linux /dev/fuse + CLI benchmark for RAFS (pure-functional, 0 class)."""

import argparse
import ast
import ctypes
import json
import os
import platform
import shutil
import struct
import subprocess
import tempfile
import time
from pathlib import Path

FALLOC_FL_KEEP_SIZE = 0x01
FALLOC_FL_PUNCH_HOLE = 0x02

R7_BASELINES = {
    "fast_10x_cross_ref_cfr_64m_ms": 60.66,
    "fast_20x_truncate_64m_ms": 62.53,
    "durable_10x_cross_ref_cfr_64m_ms": 303.40,
    "durable_10x_partial_trunc_64_to_32m_ms": 224.18,
    "durable_10x_zero_trunc_32m_ms": 66.59,
    "cli_16k_20x_pin_unpin_ms": 880.76,
    "cli_16k_10x_guard_add_ms": 435.34,
    "cli_16k_10x_quota_set_ms": 427.96,
    "cli_16k_10x_branch_reset_ms": 431.64,
    "cli_16k_fork_batch_64_ms": 42.13,
    "cli_16k_10x_branch_delete_ms": 263.16,
    "cli_16k_diff_ms": 22.32,
    "cli_16k_ls_ms": 22.91,
    "cli_16k_query_ms": 23.02,
}


def run_rafs(rafs_bin, args):
    t0 = time.perf_counter()
    res = subprocess.run([rafs_bin] + args, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    return (time.perf_counter() - t0) * 1000.0, res.stdout


def bench_avg(rafs_bin, args, runs=5):
    vals = []
    out = ""
    for _ in range(runs):
        ms, out = run_rafs(rafs_bin, args)
        vals.append(ms)
    return round(sum(vals) / len(vals), 2), round(min(vals), 2), out


def check_fsck(rafs_bin, vol):
    ms, out = run_rafs(rafs_bin, ["--json", "-v", vol, "fsck"])
    data = json.loads(out)
    assert data.get("ok") is True, f"fsck failed for {vol}: {data}"
    return round(ms, 2)


def get_stats(rafs_bin, vol):
    return json.loads(run_rafs(rafs_bin, ["--json", "-v", vol, "stats"])[1])


def wait_mount_path(path, timeout_s=10.0):
    deadline = time.perf_counter() + timeout_s
    while time.perf_counter() < deadline:
        if os.path.exists(path):
            return
        time.sleep(0.03)
    raise RuntimeError(f"mount readiness timeout waiting for {path}")


def copy_64m_range(src_fd, dst_fd, size_bytes):
    rem = size_bytes
    off = 0
    while rem > 0:
        n = os.copy_file_range(src_fd, dst_fd, rem, offset_src=off, offset_dst=off)
        assert n > 0, "copy_file_range returned 0"
        rem -= n
        off += n


def mount_rafs(rafs_bin, vol, mnt, extra_flags):
    os.makedirs(mnt, exist_ok=True)
    return subprocess.Popen(
        [rafs_bin, "-v", vol, "mount", "--mountpoint", mnt] + extra_flags,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def unmount_rafs(proc, mnt, crash_kill=False):
    if crash_kill:
        proc.kill()
        proc.wait(timeout=10)
        subprocess.run(["fusermount3", "-u", "-z", mnt], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        return
    subprocess.run(["fusermount3", "-u", mnt], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    proc.wait(timeout=10)


def bench_fuse_cfr_truncate_punch(rafs_bin, work):
    libc = ctypes.CDLL("libc.so.6", use_errno=True)
    vol = os.path.join(work, "vol_64m.rafs")
    src = os.path.join(work, "src_64m")
    os.makedirs(src)
    size_64m = 64 * 1024 * 1024
    uniq_4m = b"".join(f"blk-{i:04d}-".encode().ljust(4096, b"Q") for i in range(1024))
    with open(os.path.join(src, "big64m.bin"), "wb") as f:
        for _ in range(16):
            f.write(uniq_4m)
    run_rafs(rafs_bin, ["-v", vol, "mkfs"])
    run_rafs(rafs_bin, ["-v", vol, "import-dir", "--branch", "main", "--src", src])
    run_rafs(rafs_bin, ["-v", vol, "snapshot", "create", "--branch", "main", "base"])
    run_rafs(rafs_bin, ["-v", vol, "branch", "fork", "base", "fastdev"])
    run_rafs(rafs_bin, ["-v", vol, "branch", "fork", "base", "durdev"])
    ext_before = get_stats(rafs_bin, vol)["live_extents"]

    out = {}
    # 1. --fast-fuse: 10x cross-ref 64m cfr, 20x 64m trunc->0, 10x 32m punch_hole
    mnt_f = os.path.join(work, "mnt_fast")
    p_f = mount_rafs(rafs_bin, vol, mnt_f, ["--fast-fuse"])
    try:
        wait_mount_path(os.path.join(mnt_f, "snapshots/base/big64m.bin"))
        sfd = os.open(os.path.join(mnt_f, "snapshots/base/big64m.bin"), os.O_RDONLY)
        dfds = [os.open(os.path.join(mnt_f, f"branches/fastdev/cfr_{i}.bin"), os.O_CREAT | os.O_RDWR | os.O_TRUNC, 0o644) for i in range(10)]
        t0 = time.perf_counter()
        for fd in dfds:
            copy_64m_range(sfd, fd, size_64m)
        out["fast_10x_cross_ref_cfr_64m_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)

        t0 = time.perf_counter()
        for fd in dfds:
            rc = libc.fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, ctypes.c_longlong(4096), ctypes.c_longlong(32 * 1024 * 1024))
            assert rc == 0, f"fast punch_hole failed errno={ctypes.get_errno()}"
        out["fast_10x_punch_hole_32m_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)
        for fd in dfds:
            os.close(fd)

        tfds = [os.open(os.path.join(mnt_f, f"branches/fastdev/tr_{i}.bin"), os.O_CREAT | os.O_RDWR | os.O_TRUNC, 0o644) for i in range(20)]
        for fd in tfds:
            copy_64m_range(sfd, fd, size_64m)
        t0 = time.perf_counter()
        for fd in tfds:
            os.ftruncate(fd, 0)
        out["fast_20x_truncate_64m_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)
        for fd in tfds:
            os.close(fd)
        os.close(sfd)
        unmount_rafs(p_f, mnt_f, crash_kill=False)
    finally:
        if p_f.poll() is None:
            unmount_rafs(p_f, mnt_f, crash_kill=True)
    out["cfr_new_extents"] = get_stats(rafs_bin, vol)["live_extents"] - ext_before

    # 2. DURABLE: 10x cross-ref 64m cfr, 10x partial trunc 64->32m, 10x zero trunc 32->0, 10x 32m punch_hole + crash fsck
    mnt_d = os.path.join(work, "mnt_dur")
    p_d = mount_rafs(rafs_bin, vol, mnt_d, [])
    try:
        wait_mount_path(os.path.join(mnt_d, "snapshots/base/big64m.bin"))
        sfd = os.open(os.path.join(mnt_d, "snapshots/base/big64m.bin"), os.O_RDONLY)
        dfds = [os.open(os.path.join(mnt_d, f"branches/durdev/dcfr_{i}.bin"), os.O_CREAT | os.O_RDWR | os.O_TRUNC, 0o644) for i in range(10)]
        ep0 = get_stats(rafs_bin, vol)["wal_epoch"]
        t0 = time.perf_counter()
        for fd in dfds:
            copy_64m_range(sfd, fd, size_64m)
        out["durable_10x_cross_ref_cfr_64m_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)

        t0 = time.perf_counter()
        for fd in dfds:
            os.ftruncate(fd, 32 * 1024 * 1024)
        out["durable_10x_partial_trunc_64_to_32m_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)

        t0 = time.perf_counter()
        for fd in dfds:
            os.ftruncate(fd, 0)
        out["durable_10x_zero_trunc_32m_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)

        for fd in dfds:
            copy_64m_range(sfd, fd, size_64m)
        t0 = time.perf_counter()
        for fd in dfds:
            rc = libc.fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, ctypes.c_longlong(4096), ctypes.c_longlong(32 * 1024 * 1024))
            assert rc == 0, f"durable punch_hole failed errno={ctypes.get_errno()}"
        out["durable_10x_punch_hole_32m_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)
        ep1 = get_stats(rafs_bin, vol)["wal_epoch"]
        out["durable_wal_overflows"] = ep1 - ep0
        for fd in dfds:
            os.close(fd)
        os.close(sfd)
        unmount_rafs(p_d, mnt_d, crash_kill=True)
    finally:
        if p_d.poll() is None:
            unmount_rafs(p_d, mnt_d, crash_kill=True)
    out["fuse_64m_crash_fsck_ms"] = check_fsck(rafs_bin, vol)
    return out


def bench_cli_16k_meta_policy_and_tree_reader(rafs_bin, work):
    vol = os.path.join(work, "vol_16k.rafs")
    src = os.path.join(work, "src_16k")
    os.makedirs(src)
    for i in range(4000):
        d = os.path.join(src, f"d{i // 100}")
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, f"f{i}.bin"), "wb") as f:
            for k in range(4):
                f.write(struct.pack("<II", i, k) * 512)
    run_rafs(rafs_bin, ["-v", vol, "mkfs"])
    run_rafs(rafs_bin, ["-v", vol, "import-dir", "--branch", "main", "--src", src])
    run_rafs(rafs_bin, ["-v", vol, "snapshot", "create", "--branch", "main", "base"])
    run_rafs(rafs_bin, ["-v", vol, "branch", "fork", "base", "dev"])

    out = {}
    t0 = time.perf_counter()
    for _ in range(10):
        run_rafs(rafs_bin, ["-v", vol, "snapshot", "pin", "base"])
        run_rafs(rafs_bin, ["-v", vol, "snapshot", "unpin", "base"])
    out["cli_16k_20x_pin_unpin_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)

    t0 = time.perf_counter()
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "guard", "add", "--id", f"g{i}", "--pattern", f"/sec{i}/**"])
    out["cli_16k_10x_guard_add_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)

    t0 = time.perf_counter()
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "quota", "set", "dev", "--max-bytes", str((i + 1) * 1024 * 1024)])
    out["cli_16k_10x_quota_set_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)

    t0 = time.perf_counter()
    for _ in range(10):
        run_rafs(rafs_bin, ["-v", vol, "branch", "reset", "dev"])
    out["cli_16k_10x_branch_reset_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)

    t0 = time.perf_counter()
    run_rafs(rafs_bin, ["-v", vol, "branch", "fork-batch", "base", "--prefix", "ag-", "--count", "64"])
    out["cli_16k_fork_batch_64_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)

    t0 = time.perf_counter()
    for i in range(10):
        run_rafs(rafs_bin, ["-v", vol, "branch", "delete", f"ag-{i:02d}"])
    out["cli_16k_10x_branch_delete_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)

    out["cli_16k_nonempty_wal_stats_ms"] = bench_avg(rafs_bin, ["--json", "-v", vol, "stats"], runs=3)[0]
    out["cli_16k_nonempty_wal_guard_list_ms"] = bench_avg(rafs_bin, ["--json", "-v", vol, "guard", "list"], runs=3)[0]

    run_rafs(rafs_bin, ["-v", vol, "write", "--branch", "dev", "--path", "/d0/f0.bin", "--text", "r8-bench"])
    out["cli_16k_diff_ms"], _, d_out = bench_avg(rafs_bin, ["--json", "-v", vol, "diff", "base", "dev"], runs=5)
    out["cli_16k_ls_ms"], _, _ = bench_avg(rafs_bin, ["--json", "-v", vol, "ls", "--ref", "dev", "--path", "/d0"], runs=5)
    out["cli_16k_query_ms"], _, _ = bench_avg(rafs_bin, ["--json", "-v", vol, "query", "--ref", "dev", "--prefix", "/d0"], runs=5)
    assert json.loads(d_out)["entries"][0]["changed_blocks"] == [0]

    t0 = time.perf_counter()
    for _ in range(5):
        run_rafs(rafs_bin, ["-v", vol, "rollback", "--branch", "dev", "--target", "base"])
    out["cli_16k_5x_rollback_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)
    out["cli_16k_fsck_ms"] = check_fsck(rafs_bin, vol)
    return out


def bench_cli_65k_tree_reader_scaling(rafs_bin, work):
    vol = os.path.join(work, "vol_65k.rafs")
    src = os.path.join(work, "src_65k")
    os.makedirs(src)
    with open(os.path.join(src, "weights_256m.bin"), "wb") as f:
        for bidx in range(65536):
            f.write(struct.pack("<II", 0x77000000, bidx) * 512)
    for i in range(200):
        with open(os.path.join(src, f"cfg_{i:03d}.json"), "wb") as f:
            f.write(f'{{"id":{i}}}'.encode())
    run_rafs(rafs_bin, ["-v", vol, "mkfs"])
    run_rafs(rafs_bin, ["-v", vol, "import-dir", "--branch", "main", "--src", src])
    run_rafs(rafs_bin, ["-v", vol, "snapshot", "create", "--branch", "main", "base"])
    run_rafs(rafs_bin, ["-v", vol, "branch", "fork", "base", "dev"])
    run_rafs(rafs_bin, ["-v", vol, "write", "--branch", "dev", "--path", "/cfg_000.json", "--text", '{"id":999}'])

    full_ms, _, _ = bench_avg(rafs_bin, ["--json", "-v", vol, "branch", "inspect", "dev"], runs=3)
    ls_ms, _, _ = bench_avg(rafs_bin, ["--json", "-v", vol, "ls", "--ref", "dev", "--path", "/"], runs=5)
    diff_ms, _, d_out = bench_avg(rafs_bin, ["--json", "-v", vol, "diff", "base", "dev"], runs=5)
    query_ms, _, _ = bench_avg(rafs_bin, ["--json", "-v", vol, "query", "--ref", "dev", "--ext", "json"], runs=5)
    assert len(json.loads(d_out)["entries"]) == 1
    fsck_ms = check_fsck(rafs_bin, vol)
    return {
        "cli_65k_full_open_ms": full_ms,
        "cli_65k_tree_ls_ms": ls_ms,
        "cli_65k_tree_lazy_diff_ms": diff_ms,
        "cli_65k_tree_query_ms": query_ms,
        "cli_65k_fsck_ms": fsck_ms,
    }


def render_markdown(metrics):
    rows = [
        ("65k-Extent 卷冷 CLI `rafs ls`（`RBIN3` 跳过 Extent/块表 vs 同卷全量开卷）", metrics["cli_65k_full_open_ms"], metrics["cli_65k_tree_ls_ms"]),
        ("65k-Extent 卷冷 CLI `rafs diff`（惰性按文件块水合 vs 同卷全量开卷）", metrics["cli_65k_full_open_ms"], metrics["cli_65k_tree_lazy_diff_ms"]),
        ("65k-Extent 卷冷 CLI `rafs query`（零块树读 vs 同卷全量开卷）", metrics["cli_65k_full_open_ms"], metrics["cli_65k_tree_query_ms"]),
        ("16k-Extent 卷冷 CLI `20× snapshot pin/unpin`（`RWAL2` Tag 9 + 零解码）", R7_BASELINES["cli_16k_20x_pin_unpin_ms"], metrics["cli_16k_20x_pin_unpin_ms"]),
        ("16k-Extent 卷冷 CLI `10× guard add`（`RWAL2` Tag 9 + 零解码）", R7_BASELINES["cli_16k_10x_guard_add_ms"], metrics["cli_16k_10x_guard_add_ms"]),
        ("16k-Extent 卷冷 CLI `10× quota set`（`RWAL2` Tag 9 + 零解码）", R7_BASELINES["cli_16k_10x_quota_set_ms"], metrics["cli_16k_10x_quota_set_ms"]),
        ("16k-Extent 卷冷 CLI `10× branch reset`（`RWAL2` Tag 9 + 零解码）", R7_BASELINES["cli_16k_10x_branch_reset_ms"], metrics["cli_16k_10x_branch_reset_ms"]),
        ("16k-Extent 卷冷 CLI `branch fork-batch 64`（单帧 Tag 9 + 零解码）", R7_BASELINES["cli_16k_fork_batch_64_ms"], metrics["cli_16k_fork_batch_64_ms"]),
        ("`--fast-fuse` 10× 跨引用 64 MiB `copy_file_range`（`BlockMap Arc` 共享）", R7_BASELINES["fast_10x_cross_ref_cfr_64m_ms"], metrics["fast_10x_cross_ref_cfr_64m_ms"]),
        ("`--fast-fuse` 20× 64 MiB `truncate -> 0`（`BlockMap` O(1) 释放）", R7_BASELINES["fast_20x_truncate_64m_ms"], metrics["fast_20x_truncate_64m_ms"]),
        ("16k-Extent 卷冷 CLI `10× overlay branch delete`（零解码 WAL 追加）", R7_BASELINES["cli_16k_10x_branch_delete_ms"], metrics["cli_16k_10x_branch_delete_ms"]),
        ("持久化 FUSE3 `10×` 跨引用 64 MiB `copy_file_range`（`RWAL2` Tag 7）", R7_BASELINES["durable_10x_cross_ref_cfr_64m_ms"], metrics["durable_10x_cross_ref_cfr_64m_ms"]),
        ("持久化 FUSE3 `10×` 部分截断 `64 -> 32 MiB`（`RWAL2` Tag 8 + 共享前切）", R7_BASELINES["durable_10x_partial_trunc_64_to_32m_ms"], metrics["durable_10x_partial_trunc_64_to_32m_ms"]),
        ("持久化 FUSE3 `10×` 归零截断 `32 MiB -> 0`（`RWAL2` Tag 8）", R7_BASELINES["durable_10x_zero_trunc_32m_ms"], metrics["durable_10x_zero_trunc_32m_ms"]),
        ("16k-Extent 4k 文件冷 CLI `diff` / `ls` / `query`（均值对比 R7）", R7_BASELINES["cli_16k_diff_ms"], metrics["cli_16k_diff_ms"]),
    ]
    lines = [
        "# RAFS Round-8 真机实测报告",
        "",
        f"- 主机内核：`{platform.platform()}`",
        f"- 跨引用 64 MiB `copy_file_range` 新增物理 extents：**{metrics['cfr_new_extents']}**；持久化 40 次 64/32 MiB 操作 WAL 溢出次数：**{metrics['durable_wal_overflows']}**",
        f"- 原生 `fallocate(PUNCH_HOLE | KEEP_SIZE)` `10× 32 MiB`：`--fast-fuse` **{metrics['fast_10x_punch_hole_32m_ms']:.2f} ms**，持久化 + `kill -9` 崩溃重放 **{metrics['durable_10x_punch_hole_32m_ms']:.2f} ms**（`fsck={metrics['fuse_64m_crash_fsck_ms']:.2f} ms ok=true`）",
        f"- 16k-Extent 4k 文件冷 CLI `ls`：**{metrics['cli_16k_ls_ms']:.2f} ms**（R7 `22.91 ms` / **{22.91/max(metrics['cli_16k_ls_ms'],0.01):.2f}x**），`query`：**{metrics['cli_16k_query_ms']:.2f} ms**（R7 `23.02 ms` / **{23.02/max(metrics['cli_16k_query_ms'],0.01):.2f}x**），非空 WAL `stats/guard list`：**{metrics['cli_16k_nonempty_wal_stats_ms']:.2f} / {metrics['cli_16k_nonempty_wal_guard_list_ms']:.2f} ms**，`5× rollback`：**{metrics['cli_16k_5x_rollback_ms']:.2f} ms**",
        f"- 全部 3 组实测卷 `rafs fsck`：`ok=true`（`fuse64m={metrics['fuse_64m_crash_fsck_ms']:.2f} ms`, `cli16k={metrics['cli_16k_fsck_ms']:.2f} ms`, `cli65k={metrics['cli_65k_fsck_ms']:.2f} ms`）",
        "",
        "| Round-8 基准场景 | 基线（R7 / 全量开卷） | Round-8 实测 | 提升倍数 |",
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

    work = tempfile.mkdtemp(prefix="rafs_r8_bench_")
    try:
        metrics = {}
        metrics.update(bench_fuse_cfr_truncate_punch(args.rafs_bin, work))
        metrics.update(bench_cli_16k_meta_policy_and_tree_reader(args.rafs_bin, work))
        metrics.update(bench_cli_65k_tree_reader_scaling(args.rafs_bin, work))
        md = render_markdown(metrics)
        if args.out_json:
            Path(args.out_json).write_text(json.dumps({"r7_baselines": R7_BASELINES, "metrics": metrics}, indent=2) + "\n", encoding="utf-8")
        if args.out_md:
            Path(args.out_md).write_text(md, encoding="utf-8")
        print(md)
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()

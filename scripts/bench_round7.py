#!/usr/bin/env python3
"""Round-7 live Linux /dev/fuse + CLI benchmark for RAFS (pure-functional, 0 class)."""

import argparse
import ast
import json
import os
import platform
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

R6_BASELINES = {
    "fast_500_write_flush_ms": 166.45,
    "fast_2000_64b_write_ms": 718.65,
    "fast_1024_4k_write_ms": 354.41,
    "durable_cold_4k_snap_stat_ms": 359.83,
    "durable_cold_4k_snap_total_ms": 374.10,
    "durable_cold_30x50_walk_stat_ms": 174.13,
    "fast_10x_cross_ref_cfr_64m_ms": 1249.05,
    "fast_10x_same_branch_cfr_64m_ms": 355.58,
    "fast_20x_truncate_64m_ms": 159.41,
    "fast_3k_snap_open_read_p2_ms": 807.20,
    "fast_3k_branch_open_read_p2_ms": 762.67,
    "fast_200_create_write4k_close_ms": 137.96,
    "cli_16k_20x_checkpoint_create_ms": 434.05,
    "cli_16k_nonempty_wal_stats_ms": 15.15,
    "cli_16k_nonempty_wal_branch_list_ms": 14.32,
    "cli_16k_nonempty_wal_snapshot_list_ms": 13.37,
    "cli_16k_nonempty_wal_checkpoint_list_ms": 14.33,
}


def run_rafs(rafs_bin, args):
    t0 = time.perf_counter()
    res = subprocess.run([rafs_bin] + args, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    return (time.perf_counter() - t0) * 1000.0, res.stdout


def check_fsck(rafs_bin, vol):
    ms, out = run_rafs(rafs_bin, ["--json", "-v", vol, "fsck"])
    data = json.loads(out)
    assert data.get("ok") is True, f"fsck failed for {vol}: {data}"
    return round(ms, 2)


def get_stats(rafs_bin, vol):
    return json.loads(run_rafs(rafs_bin, ["--json", "-v", vol, "stats"])[1])


def mount_unified(rafs_bin, vol, mnt, fast=False):
    os.makedirs(mnt, exist_ok=True)
    cmd = [rafs_bin, "-v", vol, "mount", "--mountpoint", mnt] + (["--fast-fuse"] if fast else [])
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    deadline = time.time() + 10.0
    while time.time() < deadline:
        if os.path.ismount(mnt) and os.path.isdir(os.path.join(mnt, "branches")):
            return proc
        time.sleep(0.02)
    proc.kill()
    raise RuntimeError(f"mount timed out for {vol}")


def umount_fuse(proc, mnt):
    if proc is None:
        return
    subprocess.run(["fusermount3", "-u", mnt], check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def time_ms(fn):
    t0 = time.perf_counter()
    fn()
    return round((time.perf_counter() - t0) * 1000.0, 2)


def bench_fast_fuse_writeback_and_open(rafs_bin, work):
    seed = os.path.join(work, "seed3k")
    big = os.path.join(seed, "big")
    os.makedirs(big, exist_ok=True)
    for i in range(3000):
        with open(os.path.join(big, f"f_{i:04d}.txt"), "wb") as f:
            f.write(f"file-{i:04d}-payload".encode())
    img = os.path.join(work, "wb3k.rafs")
    run_rafs(rafs_bin, ["-v", img, "mkfs"])
    run_rafs(rafs_bin, ["-v", img, "import-dir", "--src", seed, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, ["-v", img, "snapshot", "create", "base", "--branch", "main"])
    run_rafs(rafs_bin, ["-v", img, "branch", "fork", "base", "dev"])

    mnt = os.path.join(work, "mnt_wb")
    proc = mount_unified(rafs_bin, img, mnt, fast=True)
    try:
        dev_dir = os.path.join(mnt, "branches", "dev")
        snap_big = os.path.join(mnt, "snapshots", "base", "big")
        dev_big = os.path.join(dev_dir, "big")
        p64, p4k = b"A" * 64, b"B" * 4096

        def run_500_wf():
            with open(os.path.join(dev_dir, "wf500.bin"), "wb") as f:
                for _ in range(500):
                    f.write(p64)
                    f.flush()

        def run_raw_writes(name, payload, count):
            fd = os.open(os.path.join(dev_dir, name), os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o644)
            try:
                for _ in range(count):
                    os.write(fd, payload)
            finally:
                os.close(fd)

        def read_all_3k(root_dir):
            total = 0
            for i in range(3000):
                fd = os.open(os.path.join(root_dir, f"f_{i:04d}.txt"), os.O_RDONLY)
                try:
                    total += len(os.read(fd, 64))
                finally:
                    os.close(fd)
            assert total > 0

        def run_200_create():
            for i in range(200):
                fd = os.open(os.path.join(dev_big, f"c_{i:03d}.bin"), os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o644)
                try:
                    os.write(fd, p4k)
                finally:
                    os.close(fd)

        m_500_wf = time_ms(run_500_wf)
        m_2000_64b = time_ms(lambda: run_raw_writes("w2000.bin", p64, 2000))
        m_1024_4k = time_ms(lambda: run_raw_writes("w4m.bin", p4k, 1024))
        assert os.path.getsize(os.path.join(dev_dir, "wf500.bin")) == 500 * 64
        assert os.path.getsize(os.path.join(dev_dir, "w2000.bin")) == 2000 * 64
        assert os.path.getsize(os.path.join(dev_dir, "w4m.bin")) == 1024 * 4096

        read_all_3k(snap_big)
        m_snap_p2 = time_ms(lambda: read_all_3k(snap_big))
        read_all_3k(dev_big)
        m_br_p2 = time_ms(lambda: read_all_3k(dev_big))
        m_200_create = time_ms(run_200_create)
    finally:
        umount_fuse(proc, mnt)

    return {
        "fast_500_write_flush_ms": m_500_wf,
        "fast_2000_64b_write_ms": m_2000_64b,
        "fast_1024_4k_write_ms": m_1024_4k,
        "fast_3k_snap_open_read_p2_ms": m_snap_p2,
        "fast_3k_branch_open_read_p2_ms": m_br_p2,
        "fast_200_create_write4k_close_ms": m_200_create,
        "wb3k_fsck_ms": check_fsck(rafs_bin, img),
    }


def bench_durable_readdirplus(rafs_bin, work):
    seed = os.path.join(work, "seed_rdp")
    flat = os.path.join(seed, "flat4k")
    os.makedirs(flat, exist_ok=True)
    for i in range(4000):
        with open(os.path.join(flat, f"f_{i:04d}.txt"), "wb") as f:
            f.write(b"x")
    tree = os.path.join(seed, "tree30x50")
    for d in range(30):
        dd = os.path.join(tree, f"d_{d:02d}")
        os.makedirs(dd, exist_ok=True)
        for i in range(50):
            with open(os.path.join(dd, f"n_{i:02d}.txt"), "wb") as f:
                f.write(b"y")

    img = os.path.join(work, "rdplus.rafs")
    run_rafs(rafs_bin, ["-v", img, "mkfs"])
    run_rafs(rafs_bin, ["-v", img, "import-dir", "--src", seed, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, ["-v", img, "snapshot", "create", "s1", "--branch", "main"])

    mnt = os.path.join(work, "mnt_rdp")
    proc = mount_unified(rafs_bin, img, mnt, fast=False)
    try:
        snap_flat = os.path.join(mnt, "snapshots", "s1", "flat4k")
        t0 = time.perf_counter()
        entries = list(os.scandir(snap_flat))
        t1 = time.perf_counter()
        assert sum(1 for e in entries if e.stat(follow_symlinks=False).st_size == 1) == 4000
        t2 = time.perf_counter()

        snap_tree = os.path.join(mnt, "snapshots", "s1", "tree30x50")
        t3 = time.perf_counter()
        walk_count = sum(
            1
            for root, _, files in os.walk(snap_tree)
            for fn in files
            if os.lstat(os.path.join(root, fn)).st_size == 1
        )
        t4 = time.perf_counter()
        assert walk_count == 1500
    finally:
        umount_fuse(proc, mnt)

    return {
        "durable_cold_4k_snap_scandir_ms": round((t1 - t0) * 1000.0, 2),
        "durable_cold_4k_snap_stat_ms": round((t2 - t1) * 1000.0, 2),
        "durable_cold_4k_snap_total_ms": round((t2 - t0) * 1000.0, 2),
        "durable_cold_30x50_walk_stat_ms": round((t4 - t3) * 1000.0, 2),
        "rdplus_fsck_ms": check_fsck(rafs_bin, img),
    }


def bench_fast_fuse_cfr_and_truncate(rafs_bin, work):
    seed = os.path.join(work, "seed_cfr")
    os.makedirs(seed, exist_ok=True)
    size_64m = 64 * 1024 * 1024
    uniq_4m = b"".join(f"blk-{i:04d}-".encode().ljust(4096, b"Q") for i in range(1024))
    with open(os.path.join(seed, "big64m.bin"), "wb") as f:
        for _ in range(16):
            f.write(uniq_4m)

    img = os.path.join(work, "cfr64m.rafs")
    run_rafs(rafs_bin, ["-v", img, "mkfs"])
    run_rafs(rafs_bin, ["-v", img, "import-dir", "--src", seed, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, ["-v", img, "snapshot", "create", "base", "--branch", "main"])
    run_rafs(rafs_bin, ["-v", img, "branch", "fork", "base", "dev"])
    ext_before = get_stats(rafs_bin, img)["live_extents"]

    mnt = os.path.join(work, "mnt_cfr")
    proc = mount_unified(rafs_bin, img, mnt, fast=True)
    try:
        snap_src = os.path.join(mnt, "snapshots", "base", "big64m.bin")
        br_src = os.path.join(mnt, "branches", "dev", "big64m.bin")
        dev_dir = os.path.join(mnt, "branches", "dev")

        def cfr_batch(src_path, prefix, count):
            sfd = os.open(src_path, os.O_RDONLY)
            try:
                for i in range(count):
                    dfd = os.open(os.path.join(dev_dir, f"{prefix}_{i:02d}.bin"), os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o644)
                    try:
                        copied = 0
                        while copied < size_64m:
                            n = os.copy_file_range(sfd, dfd, size_64m - copied, copied, copied)
                            assert n > 0
                            copied += n
                    finally:
                        os.close(dfd)
            finally:
                os.close(sfd)

        m_cross = time_ms(lambda: cfr_batch(snap_src, "xr", 10))
        m_same = time_ms(lambda: cfr_batch(br_src, "sb", 10))
        targets = [os.path.join(dev_dir, f"{p}_{i:02d}.bin") for p in ("xr", "sb") for i in range(10)]
        m_trunc = time_ms(lambda: [os.truncate(p, 0) for p in targets])
    finally:
        umount_fuse(proc, mnt)

    ext_after = get_stats(rafs_bin, img)["live_extents"]
    assert ext_after == ext_before, f"expected 0 new extents, before={ext_before} after={ext_after}"
    return {
        "fast_10x_cross_ref_cfr_64m_ms": m_cross,
        "fast_10x_same_branch_cfr_64m_ms": m_same,
        "fast_20x_truncate_64m_ms": m_trunc,
        "cfr_new_extents": ext_after - ext_before,
        "cfr_fsck_ms": check_fsck(rafs_bin, img),
    }


def bench_16k_ext_cli_wal_summary(rafs_bin, work):
    seed = os.path.join(work, "seed16k")
    for d in range(40):
        dd = os.path.join(seed, f"d{d:02d}")
        os.makedirs(dd, exist_ok=True)
        for i in range(100):
            idx = d * 100 + i
            with open(os.path.join(dd, f"f{i:03d}.bin"), "wb") as f:
                f.write(b"".join(f"f{idx:05d}-b{b}-".encode().ljust(4096, b"Z") for b in range(4)))
    img = os.path.join(work, "cli16k.rafs")
    run_rafs(rafs_bin, ["-v", img, "mkfs"])
    run_rafs(rafs_bin, ["-v", img, "import-dir", "--src", seed, "--branch", "main", "--prefix", "/"])

    m_20_snap = time_ms(lambda: [run_rafs(rafs_bin, ["-v", img, "snapshot", "create", f"s{i:02d}", "--branch", "main"]) for i in range(20)])
    m_20_ckpt = time_ms(
        lambda: [
            run_rafs(rafs_bin, ["-v", img, "checkpoint", "create", "--branch", "main", "--agent", "ag", "--task", "t1", "--step", str(i + 1), "--tool", "edit", "--reason", f"step-{i}"])
            for i in range(20)
        ]
    )
    m_20_fork = time_ms(lambda: [run_rafs(rafs_bin, ["-v", img, "branch", "fork", "s00", f"b{i:02d}"]) for i in range(20)])

    def med_cli(args, runs=20):
        out = ""
        for _ in range(3):
            _, out = run_rafs(rafs_bin, ["--json", "-v", img] + args)
        ts = sorted(run_rafs(rafs_bin, ["--json", "-v", img] + args)[0] for _ in range(runs))
        return round(ts[len(ts) // 2], 2), json.loads(out)

    m_stats, st_val = med_cli(["stats"])
    m_bl, bl_val = med_cli(["branch", "list"])
    m_sl, sl_val = med_cli(["snapshot", "list"])
    m_cl, cl_val = med_cli(["checkpoint", "list"])
    assert st_val["live_extents"] == 16000 and st_val["recovery"]["replayed_wal_frames"] == 60
    assert len(bl_val) == 21 and len(sl_val) == 40 and len(cl_val) == 20
    return {
        "cli_16k_20x_snapshot_create_ms": m_20_snap,
        "cli_16k_20x_checkpoint_create_ms": m_20_ckpt,
        "cli_16k_20x_branch_fork_ms": m_20_fork,
        "cli_16k_nonempty_wal_stats_ms": m_stats,
        "cli_16k_nonempty_wal_branch_list_ms": m_bl,
        "cli_16k_nonempty_wal_snapshot_list_ms": m_sl,
        "cli_16k_nonempty_wal_checkpoint_list_ms": m_cl,
        "cli_16k_fsck_ms": check_fsck(rafs_bin, img),
    }


def render_markdown(metrics):
    rows = [
        ("`--fast-fuse` `2,000× 64B os.write`（Writeback + `KILLPRIV_V2`）", "fast_2000_64b_write_ms"),
        ("`--fast-fuse` `500× 64B write+flush`（FUSE3 Writeback Cache）", "fast_500_write_flush_ms"),
        ("持久化 FUSE3 冷 4k 快照 `scandir` 后 `stat`（`FUSE_READDIRPLUS`）", "durable_cold_4k_snap_stat_ms"),
        ("`--fast-fuse` 10× 跨引用（snapshot->branch）64 MiB `copy_file_range`", "fast_10x_cross_ref_cfr_64m_ms"),
        ("`--fast-fuse` `1,024× 4 KiB os.write`（4 MiB 小写合并）", "fast_1024_4k_write_ms"),
        ("持久化 FUSE3 冷 4k 快照 `scandir + stat` 总耗时（`FUSE_READDIRPLUS`）", "durable_cold_4k_snap_total_ms"),
        ("持久化 FUSE3 冷 `30×50` 多目录 `walk + stat`（`FUSE_READDIRPLUS`）", "durable_cold_30x50_walk_stat_ms"),
        ("16k-Extent 卷 `20× rafs checkpoint create`（`RWAL2` Tag 6 + 零解码快写）", "cli_16k_20x_checkpoint_create_ms"),
        ("16k-Extent 非空 WAL（60 帧）冷 CLI `rafs stats`（`RBIN3`+WAL 叠加）", "cli_16k_nonempty_wal_stats_ms"),
        ("16k-Extent 非空 WAL（60 帧）冷 CLI `rafs branch list`", "cli_16k_nonempty_wal_branch_list_ms"),
        ("16k-Extent 非空 WAL（60 帧）冷 CLI `rafs checkpoint list`", "cli_16k_nonempty_wal_checkpoint_list_ms"),
        ("16k-Extent 非空 WAL（60 帧）冷 CLI `rafs snapshot list`", "cli_16k_nonempty_wal_snapshot_list_ms"),
        ("`--fast-fuse` 10× 同分支 64 MiB `copy_file_range`（批量 Refcount）", "fast_10x_same_branch_cfr_64m_ms"),
        ("`--fast-fuse` `open+read+close` 3k 快照（零锁 `fh=0` + `KEEP_CACHE`）", "fast_3k_snap_open_read_p2_ms"),
        ("`--fast-fuse` `open+read+close` 3k 分支（`KEEP_CACHE`）", "fast_3k_branch_open_read_p2_ms"),
        ("`--fast-fuse` 20× 64 MiB `truncate -> 0`（O(1) 截断 + 批量释放）", "fast_20x_truncate_64m_ms"),
        ("`--fast-fuse` `200× create+write4k+close`（3k 目录，Writeback）", "fast_200_create_write4k_close_ms"),
    ]
    lines = [
        "# RAFS Round-7 真机实测报告",
        "",
        f"- 主机内核：`{platform.platform()}`",
        f"- 跨引用 64 MiB `copy_file_range` 新增物理 extents：**{metrics['cfr_new_extents']}**（100% 零拷贝）",
        f"- 16k-Extent 冷 CLI `20× snapshot create`：**{metrics['cli_16k_20x_snapshot_create_ms']:.2f} ms**；`20× branch fork`：**{metrics['cli_16k_20x_branch_fork_ms']:.2f} ms**",
        f"- 全部 4 组实测卷卸载后 `rafs fsck`：`ok=true`（`wb3k={metrics['wb3k_fsck_ms']:.2f} ms`, `rdplus={metrics['rdplus_fsck_ms']:.2f} ms`, `cfr={metrics['cfr_fsck_ms']:.2f} ms`, `cli16k={metrics['cli_16k_fsck_ms']:.2f} ms`）",
        "",
        "| Round-7 基准场景 | Round-6 基线 | Round-7 实测 | 提升倍数 |",
        "| --- | ---: | ---: | ---: |",
    ]
    for label, key in rows:
        base, cur = R6_BASELINES[key], metrics[key]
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

    work = tempfile.mkdtemp(prefix="rafs_r7_bench_")
    try:
        metrics = {}
        metrics.update(bench_fast_fuse_writeback_and_open(args.rafs_bin, work))
        metrics.update(bench_durable_readdirplus(args.rafs_bin, work))
        metrics.update(bench_fast_fuse_cfr_and_truncate(args.rafs_bin, work))
        metrics.update(bench_16k_ext_cli_wal_summary(args.rafs_bin, work))
        md = render_markdown(metrics)
        if args.out_json:
            Path(args.out_json).write_text(json.dumps({"r6_baselines": R6_BASELINES, "metrics": metrics}, indent=2) + "\n", encoding="utf-8")
        if args.out_md:
            Path(args.out_md).write_text(md, encoding="utf-8")
        print(md)
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()

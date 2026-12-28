#!/usr/bin/env python3
"""RAFS Round-13 real-machine 65k-ext benchmark (pure functional, 0 classes)."""

import argparse
import json
import os
import platform
import shutil
import statistics
import struct
import subprocess
import tempfile
import time
from pathlib import Path

R12_BASELINES_65K = {
    "nested_child_lease_reap_ms": 306.74,
    "dirty_overlay_retention_ms": 259.34,
    "quota_branch_import_dir_ms": 235.00,
    "dirty_overlay_snap_inspect_ms": 91.41,
    "post_dedup_branch_inspect_ms": 81.13,
    "dirty_wal_snapshot_list_ms": 80.37,
    "nested_child_quota_write_ms": 80.00,
    "dirty_child_snap_inspect_ms": 79.52,
    "nested_child_quota_show_ms": 76.76,
    "post_dedup_quota_show_ms": 76.69,
    "nested_child_branch_inspect_ms": 71.47,
    "dirty_wal_log_ms": 70.95,
    "dirty_wal_branch_list_ms": 70.00,
    "dirty_wal_guard_list_ms": 70.00,
    "dirty_wal_stats_ms": 69.05,
    "dirty_wal_snapshot_at_ms": 68.46,
    "dirty_wal_checkpoint_list_ms": 66.20,
}

LABELS = {
    "nested_child_lease_reap_ms": "65k-ext nested dirty child `rafs lease reap` (`ag_child`)",
    "dirty_overlay_retention_ms": "65k-ext dirty overlay `rafs snapshot retention` (delete dirty snap)",
    "quota_branch_import_dir_ms": "65k-ext `--max-bytes` quota `rafs import-dir` (5 small files)",
    "dirty_overlay_snap_inspect_ms": "65k-ext dirty overlay `rafs snapshot inspect` (`s_ag1_dirty`)",
    "post_dedup_branch_inspect_ms": "65k-ext post-dedup-hit `rafs branch inspect` (`ag_a`)",
    "dirty_wal_snapshot_list_ms": "65k-ext dirty-WAL `rafs snapshot list`",
    "nested_child_quota_write_ms": "65k-ext nested dirty child `--max-bytes` `rafs write`",
    "dirty_child_snap_inspect_ms": "65k-ext nested dirty child `rafs snapshot inspect` (`s_c`)",
    "nested_child_quota_show_ms": "65k-ext nested dirty child `rafs quota show` (`ag_child`)",
    "post_dedup_quota_show_ms": "65k-ext post-dedup-hit `rafs quota show` (`ag_a`)",
    "nested_child_branch_inspect_ms": "65k-ext nested dirty child `rafs branch inspect` (`ag_child`)",
    "dirty_wal_log_ms": "65k-ext dirty-WAL `rafs log`",
    "dirty_wal_branch_list_ms": "65k-ext dirty-WAL `rafs branch list`",
    "dirty_wal_guard_list_ms": "65k-ext dirty-WAL `rafs guard list`",
    "dirty_wal_stats_ms": "65k-ext dirty-WAL `rafs stats`",
    "dirty_wal_snapshot_at_ms": "65k-ext dirty-WAL `rafs snapshot at --seq 1`",
    "dirty_wal_checkpoint_list_ms": "65k-ext dirty-WAL `rafs checkpoint list`",
}


def run_rafs(rafs_bin, vol, args, parse_json=True):
    cmd = [rafs_bin, "--volume", vol] + (["--json"] if parse_json else []) + args
    t0 = time.perf_counter()
    p = subprocess.run(cmd, capture_output=True, text=True)
    dt_ms = (time.perf_counter() - t0) * 1000.0
    if p.returncode != 0:
        raise RuntimeError(
            f"rafs failed ({p.returncode}): {cmd}\nstdout={p.stdout}\nstderr={p.stderr}"
        )
    payload = json.loads(p.stdout) if parse_json else p.stdout
    return dt_ms, payload


def build_unique_256m_seed(seed_dir, weight_mb=256, num_json=200):
    os.makedirs(seed_dir, exist_ok=True)
    wpath = os.path.join(seed_dir, "weights.bin")
    blocks = (weight_mb * 1024 * 1024) // 4096
    chunk = bytearray(4096 * 256)
    with open(wpath, "wb") as f:
        b = 0
        while b < blocks:
            n = min(256, blocks - b)
            for i in range(n):
                idx = b + i
                off = i * 4096
                struct.pack_into("<QQ", chunk, off, idx, idx ^ 0xA5A55A5AF0F00F0F)
                chunk[off + 16 : off + 24] = struct.pack("<Q", idx * 2654435761 & 0xFFFFFFFFFFFFFFFF)
            f.write(memoryview(chunk)[: n * 4096])
            b += n
    meta_dir = os.path.join(seed_dir, "meta")
    os.makedirs(meta_dir, exist_ok=True)
    for i in range(num_json):
        with open(os.path.join(meta_dir, f"cfg_{i:04d}.json"), "w") as f:
            json.dump({"id": i, "tag": f"item-{i:04d}", "active": True}, f)


def build_small_import_dir(small_dir, tag_seed):
    os.makedirs(os.path.join(small_dir, "sub"), exist_ok=True)
    for i in range(5):
        p = os.path.join(small_dir, "sub" if i >= 3 else "", f"f_{i}.txt")
        with open(p, "wb") as f:
            f.write(f"r13-quota-import-{tag_seed}-{i}-".encode() + bytes([((tag_seed + i) & 0xFF)] * 1024))


def median_ms(fn, iters=5):
    samples = []
    last = None
    for _ in range(iters):
        dt, payload = fn()
        samples.append(dt)
        last = payload
    return statistics.median(samples), last


def run_benchmark(rafs_bin, iters):
    tmp = tempfile.mkdtemp(prefix="rafs_r13_bench_")
    try:
        seed_dir = os.path.join(tmp, "seed")
        build_unique_256m_seed(seed_dir, weight_mb=256, num_json=200)
        vol = os.path.join(tmp, "vol65k.rafs")

        run_rafs(rafs_bin, vol, ["mkfs", "--wal-mb", "32"])
        run_rafs(rafs_bin, vol, ["import-dir", "--branch", "main", "--src", seed_dir, "--prefix", "/"])
        run_rafs(rafs_bin, vol, ["snapshot", "create", "--branch", "main", "s_base"])
        run_rafs(rafs_bin, vol, ["guard", "add", "--id", "g-eval", "--pattern", "/eval/**"])
        run_rafs(
            rafs_bin,
            vol,
            ["checkpoint", "create", "--branch", "main", "--agent", "bench", "--task", "t0", "--step", "1", "--tool", "seed"],
        )
        run_rafs(rafs_bin, vol, ["branch", "fork", "s_base", "ag1"])
        run_rafs(rafs_bin, vol, ["branch", "fork", "s_base", "ag_a"])
        run_rafs(rafs_bin, vol, ["branch", "fork", "s_base", "ag_q", "--max-bytes", str(16 * 1024 * 1024)])
        # Trigger a clean RBIN3 checkpoint via slow retention (no-op won't checkpoint, so snapshot+delete on main forces checkpoint)
        run_rafs(rafs_bin, vol, ["snapshot", "create", "--branch", "main", "s_ckpt_tmp"])
        run_rafs(rafs_bin, vol, ["snapshot", "retention", "--keep-last", "100"])
        # Force a real checkpoint so s_base & ag* are checkpointed cleanly in RBIN3 with BinRefMetrics
        run_rafs(rafs_bin, vol, ["snapshot", "delete", "s_ckpt_tmp"])
        # Create a clean RBIN3 checkpoint by importing a tiny file onto main? Even simpler: rollback or just use Python/CLI!
        # Wait: import-dir on main already persisted a checkpoint before our WAL ops! Let's check:
        # snapshot create s_base was in WAL if not checkpointed. Let's force checkpoint via `rafs snapshot retention` on a non-overlay snap!
        run_rafs(rafs_bin, vol, ["snapshot", "create", "--branch", "main", "s_force_ckpt"])
        run_rafs(rafs_bin, vol, ["snapshot", "retention", "--keep-last", "2"])

        # Prepare payload files: unique 4 KiB + dedup-hit 4 KiB (exact first block of weights.bin)
        dedup_blk_path = os.path.join(tmp, "dedup_blk.bin")
        with open(os.path.join(seed_dir, "weights.bin"), "rb") as wf:
            first_4k = wf.read(4096)
        with open(dedup_blk_path, "wb") as df:
            df.write(first_4k)
        uniq_paths = []
        for k in range(iters + 4):
            up = os.path.join(tmp, f"uniq_{k}.bin")
            with open(up, "wb") as uf:
                uf.write(struct.pack("<Q", 0xBEEF0000 + k) + bytes([(k * 37 + 11) & 0xFF] * 4088))
            uniq_paths.append(up)

        # Build dirty WAL state:
        # 1) ag1: unique write -> dirty overlay snapshot s_ag1_dirty
        run_rafs(rafs_bin, vol, ["write", "--branch", "ag1", "--path", "/ag1_u.bin", "--input-file", uniq_paths[0]])
        run_rafs(rafs_bin, vol, ["snapshot", "create", "--branch", "ag1", "s_ag1_dirty"])
        # 2) ag_a: unique write + DEDUP-HIT write (first block of weights.bin) -> snapshot s_ag_a -> fork nested child ag_child
        run_rafs(rafs_bin, vol, ["write", "--branch", "ag_a", "--path", "/aga_u.bin", "--input-file", uniq_paths[1]])
        run_rafs(rafs_bin, vol, ["write", "--branch", "ag_a", "--path", "/aga_dup.bin", "--input-file", dedup_blk_path])
        run_rafs(rafs_bin, vol, ["snapshot", "create", "--branch", "ag_a", "s_ag_a"])
        run_rafs(
            rafs_bin,
            vol,
            ["branch", "fork", "s_ag_a", "ag_child", "--max-bytes", str(8 * 1024 * 1024), "--ttl-secs", "1"],
        )
        run_rafs(rafs_bin, vol, ["write", "--branch", "ag_child", "--path", "/child_u.bin", "--input-file", uniq_paths[2]])
        run_rafs(rafs_bin, vol, ["snapshot", "create", "--branch", "ag_child", "s_c"])

        results = {}
        # 1-7: Dirty WAL summary commands (all 7!)
        results["dirty_wal_snapshot_list_ms"], sl = median_ms(lambda: run_rafs(rafs_bin, vol, ["snapshot", "list"]), iters)
        assert any(s["name"] == "s_c" for s in sl)
        results["dirty_wal_log_ms"], lg = median_ms(lambda: run_rafs(rafs_bin, vol, ["log", "--limit", "50"]), iters)
        assert len(lg) > 0
        results["dirty_wal_stats_ms"], st = median_ms(lambda: run_rafs(rafs_bin, vol, ["stats"]), iters)
        assert st["live_extents"] >= 65536
        results["dirty_wal_snapshot_at_ms"], sa = median_ms(lambda: run_rafs(rafs_bin, vol, ["snapshot", "at", "--seq", "1"]), iters)
        assert sa["name"] == "s_base"
        results["dirty_wal_checkpoint_list_ms"], cl = median_ms(lambda: run_rafs(rafs_bin, vol, ["checkpoint", "list"]), iters)
        assert len(cl) >= 1
        results["dirty_wal_branch_list_ms"], bl = median_ms(lambda: run_rafs(rafs_bin, vol, ["branch", "list"]), iters)
        assert any(b["name"] == "ag_child" for b in bl)
        results["dirty_wal_guard_list_ms"], gl = median_ms(lambda: run_rafs(rafs_bin, vol, ["guard", "list"]), iters)
        assert len(gl) == 1

        # 8-9: Dirty overlay snapshot inspect (s_ag1_dirty & nested s_c)
        results["dirty_overlay_snap_inspect_ms"], si1 = median_ms(
            lambda: run_rafs(rafs_bin, vol, ["snapshot", "inspect", "s_ag1_dirty"]), iters
        )
        assert si1["unique_extents"] >= 65537
        results["dirty_child_snap_inspect_ms"], sic = median_ms(
            lambda: run_rafs(rafs_bin, vol, ["snapshot", "inspect", "s_c"]), iters
        )
        assert sic["unique_extents"] >= 65538

        # 10-11: Post-dedup-hit branch inspect & quota show (Pigeonhole #2 on ag_a)
        results["post_dedup_branch_inspect_ms"], bia = median_ms(
            lambda: run_rafs(rafs_bin, vol, ["branch", "inspect", "ag_a"]), iters
        )
        assert bia["unique_extents"] == si1["unique_extents"]
        results["post_dedup_quota_show_ms"], qsa = median_ms(
            lambda: run_rafs(rafs_bin, vol, ["quota", "show", "ag_a"]), iters
        )
        assert qsa["exclusive_cow_bytes"] == 0

        # 12-13: Nested dirty child branch inspect & quota show (ag_child)
        results["nested_child_branch_inspect_ms"], bic = median_ms(
            lambda: run_rafs(rafs_bin, vol, ["branch", "inspect", "ag_child"]), iters
        )
        assert bic["unique_extents"] == sic["unique_extents"]
        results["nested_child_quota_show_ms"], qsc = median_ms(
            lambda: run_rafs(rafs_bin, vol, ["quota", "show", "ag_child"]), iters
        )
        assert qsc["branch"] == "ag_child"

        # 14: Nested dirty child --max-bytes quota write
        wr_samples = []
        for k in range(iters):
            dt, _ = run_rafs(
                rafs_bin,
                vol,
                ["write", "--branch", "ag_child", "--path", f"/cw_{k}.bin", "--input-file", uniq_paths[3 + k]],
            )
            wr_samples.append(dt)
        results["nested_child_quota_write_ms"] = statistics.median(wr_samples)

        # 15: --max-bytes quota branch import-dir (5 small files)
        imp_samples = []
        for k in range(iters):
            sdir = os.path.join(tmp, f"imp_{k}")
            build_small_import_dir(sdir, k)
            dt, irep = run_rafs(
                rafs_bin,
                vol,
                ["import-dir", "--branch", "ag_q", "--src", sdir, "--prefix", f"/imp_{k}"],
            )
            assert irep["files_imported"] == 5
            imp_samples.append(dt)
        results["quota_branch_import_dir_ms"] = statistics.median(imp_samples)

        # 16: Dirty overlay snapshot retention (delete dirty overlay snap)
        ret_samples = []
        for k in range(iters):
            sname = f"s_ret_{k}"
            run_rafs(rafs_bin, vol, ["snapshot", "create", "--branch", "ag1", sname])
            dt, rrep = run_rafs(rafs_bin, vol, ["snapshot", "retention", "--keep-last", "0"])
            assert sname in rrep["deleted_snapshots"]
            ret_samples.append(dt)
        results["dirty_overlay_retention_ms"] = statistics.median(ret_samples)

        # 17: Nested dirty child lease reap (expired ag_child)
        reap_samples = []
        for k in range(iters):
            cname = f"ag_cexp_{k}"
            run_rafs(rafs_bin, vol, ["branch", "fork", "s_ag_a", cname, "--ttl-secs", "1"])
            run_rafs(rafs_bin, vol, ["write", "--branch", cname, "--path", "/exp.bin", "--input-file", uniq_paths[0]])
            time.sleep(1.15)
            dt, reap_rep = run_rafs(rafs_bin, vol, ["lease", "reap"])
            assert cname in reap_rep["reaped_branches"]
            reap_samples.append(dt)
        results["nested_child_lease_reap_ms"] = statistics.median(reap_samples)

        # Final fsck integrity check on the 65k-ext volume!
        fsck_dt, fsck = run_rafs(rafs_bin, vol, ["fsck"])
        assert fsck["ok"] is True, f"fsck failed: {fsck}"

        return {
            "host": platform.node(),
            "extents": st["live_extents"],
            "iters": iters,
            "fsck_ok": fsck["ok"],
            "fsck_ms": round(fsck_dt, 2),
            "results_ms": {k: round(v, 2) for k, v in results.items()},
            "speedups": {
                k: round(R12_BASELINES_65K[k] / max(v, 0.01), 2)
                for k, v in results.items()
            },
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser(description="RAFS Round-13 65k-ext real-machine benchmark")
    ap.add_argument("--rafs-bin", default="/usr/local/bin/rafs")
    ap.add_argument("--iters", type=int, default=5)
    ap.add_argument("--json-out", default=None)
    args = ap.parse_args()

    out = run_benchmark(args.rafs_bin, args.iters)
    print(f"=== RAFS Round-13 Real-Machine 65k-ext Benchmark ({out['host']}, iters={args.iters}) ===")
    print(f"{'Workload':<64} {'R12 (ms)':>9} {'R13 (ms)':>9} {'Speedup':>9}")
    print("-" * 95)
    for k in R12_BASELINES_65K:
        b = R12_BASELINES_65K[k]
        r = out["results_ms"][k]
        sp = out["speedups"][k]
        print(f"{LABELS[k]:<64} {b:9.2f} {r:9.2f} {sp:8.2f}x")
    print("-" * 95)
    print(f"fsck ok={out['fsck_ok']} ({out['fsck_ms']} ms)")
    if args.json_out:
        Path(args.json_out).write_text(json.dumps(out, indent=2) + "\n")


if __name__ == "__main__":
    main()

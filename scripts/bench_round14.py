#!/usr/bin/env python3
"""RAFS Round-14 real-machine 65k-ext benchmark (pure functional, 0 classes)."""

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

R13_BASELINES_65K = {
    "post_merge_dirty_retention_ms": 254.08,
    "post_promote_dirty_reap_ms": 244.74,
    "nodedup_export_delta3_ms": 132.53,
    "nodedup_import_delta3_snap_ms": 130.00,
    "nodedup_import_delta3_branch_ms": 130.00,
    "post_clone_write_overwrite_ms": 103.29,
    "post_merge_branch_inspect_main_ms": 88.82,
    "post_merge_quota_show_main_ms": 88.14,
    "post_clone_quota_show_ag1_ms": 87.27,
    "post_merge_branch_inspect_ag1_ms": 85.24,
    "post_promote_branch_inspect_main_ms": 85.04,
    "post_clone_branch_inspect_ag1_ms": 84.28,
    "post_promote_snap_inspect_sbase_ms": 84.17,
    "post_dirty_reset_quota_show_ag1_ms": 84.16,
    "post_merge_snap_inspect_sbase_ms": 84.15,
    "post_clone_snap_inspect_sbase_ms": 83.21,
    "post_dirty_reset_branch_inspect_ag1_ms": 81.10,
    "post_write_quota_show_main_ms": 80.23,
    "post_write_branch_inspect_main_ms": 79.00,
    "post_promote_quota_show_main_ms": 77.43,
    "post_merge_stats_ms": 76.92,
    "post_dirty_reset_snap_inspect_sbase_ms": 76.03,
    "post_clone_stats_ms": 75.60,
    "post_promote_quota_show_ag1_ms": 73.91,
    "post_promote_branch_inspect_ag1_ms": 70.12,
    "post_promote_stats_ms": 69.86,
}

LABELS = {
    "post_merge_dirty_retention_ms": "65k-ext post-merge dirty `rafs snapshot retention`",
    "post_promote_dirty_reap_ms": "65k-ext post-promote dirty `rafs lease reap` (`ag_q`)",
    "nodedup_export_delta3_ms": "65k-ext `--no-dedup` incremental `rafs export` (`RAFSDELTA3`)",
    "nodedup_import_delta3_snap_ms": "65k-ext `--no-dedup` `rafs import` (`RAFSDELTA3` snapshot)",
    "nodedup_import_delta3_branch_ms": "65k-ext `--no-dedup` `rafs import --as-branch` (`RAFSDELTA3`)",
    "post_clone_write_overwrite_ms": "65k-ext post-clone `rafs write` overwrite (`/meta/cfg_0002.json`)",
    "post_merge_branch_inspect_main_ms": "65k-ext post-merge full-branch `rafs branch inspect main`",
    "post_merge_quota_show_main_ms": "65k-ext post-merge full-branch `rafs quota show main`",
    "post_clone_quota_show_ag1_ms": "65k-ext post-clone `rafs quota show ag1`",
    "post_merge_branch_inspect_ag1_ms": "65k-ext post-merge `rafs branch inspect ag1`",
    "post_promote_branch_inspect_main_ms": "65k-ext post-promote full-branch `rafs branch inspect main`",
    "post_clone_branch_inspect_ag1_ms": "65k-ext post-clone `rafs branch inspect ag1`",
    "post_promote_snap_inspect_sbase_ms": "65k-ext post-promote `rafs snapshot inspect s_base`",
    "post_dirty_reset_quota_show_ag1_ms": "65k-ext post-dirty-reset `rafs quota show ag1`",
    "post_merge_snap_inspect_sbase_ms": "65k-ext post-merge `rafs snapshot inspect s_base`",
    "post_clone_snap_inspect_sbase_ms": "65k-ext post-clone `rafs snapshot inspect s_base`",
    "post_dirty_reset_branch_inspect_ag1_ms": "65k-ext post-dirty-reset `rafs branch inspect ag1`",
    "post_write_quota_show_main_ms": "65k-ext post-write full-branch `rafs quota show main`",
    "post_write_branch_inspect_main_ms": "65k-ext post-write full-branch `rafs branch inspect main`",
    "post_promote_quota_show_main_ms": "65k-ext post-promote full-branch `rafs quota show main`",
    "post_merge_stats_ms": "65k-ext post-merge `rafs stats`",
    "post_dirty_reset_snap_inspect_sbase_ms": "65k-ext post-dirty-reset `rafs snapshot inspect s_base`",
    "post_clone_stats_ms": "65k-ext post-clone `rafs stats`",
    "post_promote_quota_show_ag1_ms": "65k-ext post-promote `rafs quota show ag1`",
    "post_promote_branch_inspect_ag1_ms": "65k-ext post-promote `rafs branch inspect ag1`",
    "post_promote_stats_ms": "65k-ext post-promote `rafs stats`",
}


def run_rafs(rafs_bin, vol, args, parse_json=True):
    cmd = [rafs_bin, "--volume", vol] + (["--json"] if parse_json else []) + args
    t0 = time.perf_counter()
    p = subprocess.run(cmd, capture_output=True, text=True)
    dt_ms = (time.perf_counter() - t0) * 1000.0
    if p.returncode != 0:
        raise RuntimeError(f"rafs failed ({p.returncode}): {cmd}\n{p.stderr}")
    payload = json.loads(p.stdout) if (parse_json and p.stdout.strip()) else p.stdout
    return dt_ms, payload


def median_ms(fn, iters=5):
    samples = []
    last = None
    for _ in range(iters):
        dt, out = fn()
        samples.append(dt)
        last = out
    return statistics.median(samples), last


def build_unique_256m_seed(seed_dir, weight_mb=256, num_json=200):
    os.makedirs(os.path.join(seed_dir, "meta"), exist_ok=True)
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
                struct.pack_into("<Q", chunk, off + 16, (idx * 2654435761) & 0xFFFFFFFFFFFFFFFF)
            f.write(memoryview(chunk)[: n * 4096])
            b += n
    for i in range(num_json):
        with open(os.path.join(seed_dir, "meta", f"cfg_{i:04d}.json"), "w") as f:
            json.dump({"id": i, "tag": f"item-{i:04d}", "pad": "x" * 128}, f)


def force_clean_ckpt(rafs_bin, vol):
    run_rafs(rafs_bin, vol, ["branch", "fork", "s_base", "_b_ckpt"])
    run_rafs(rafs_bin, vol, ["write", "--branch", "_b_ckpt", "--path", "/_ckpt_tmp", "--text", "__rafs_ckpt_1__"])
    fbig = vol + ".ckpt257k.tmp"; open(fbig, "wb").write(b"Z" * (256 * 1024 + 1))
    run_rafs(rafs_bin, vol, ["write", "--branch", "_b_ckpt", "--path", "/_ckpt_tmp", "--input-file", fbig]); os.remove(fbig)
    run_rafs(rafs_bin, vol, ["clone", "--branch", "_b_ckpt", "--src", "/_ckpt_tmp", "--dst", "/_ckpt_c"])
    run_rafs(rafs_bin, vol, ["branch", "delete", "_b_ckpt"])
    run_rafs(rafs_bin, vol, ["snapshot", "create", "--branch", "main", "s_force_ckpt"])
    run_rafs(rafs_bin, vol, ["snapshot", "retention", "--keep-last", "0"])


def clone_file_fast(src, dst):
    subprocess.run(["cp", "--reflink=auto", src, dst], check=True)
    with open(dst, "r+b") as f:
        os.fsync(f.fileno())


def run_benchmark(rafs_bin, iters):
    tmp = tempfile.mkdtemp(prefix="rafs_r14_bench_")
    try:
        seed_dir = os.path.join(tmp, "seed")
        build_unique_256m_seed(seed_dir, weight_mb=256, num_json=200)
        base_vol = os.path.join(tmp, "base65k.rafs")

        run_rafs(rafs_bin, base_vol, ["mkfs", "--wal-mb", "32"])
        run_rafs(rafs_bin, base_vol, ["import-dir", "--branch", "main", "--src", seed_dir, "--prefix", "/"])
        run_rafs(rafs_bin, base_vol, ["snapshot", "create", "--branch", "main", "s_base"])
        run_rafs(rafs_bin, base_vol, ["branch", "fork", "s_base", "ag1"])
        run_rafs(rafs_bin, base_vol, ["branch", "fork", "s_base", "ag2"])
        run_rafs(rafs_bin, base_vol, ["branch", "fork", "s_base", "ag_q", "--ttl-secs", "1"])
        force_clean_ckpt(rafs_bin, base_vol)

        f1 = os.path.join(tmp, "f1.bin"); open(f1, "wb").write(os.urandom(8192))
        f2 = os.path.join(tmp, "f2.bin"); open(f2, "wb").write(os.urandom(8192))
        fq = os.path.join(tmp, "fq.bin"); open(fq, "wb").write(os.urandom(8192))
        fov = os.path.join(tmp, "fov.json"); open(fov, "w").write(json.dumps({"overwritten": True, "round": 14}))

        results = {}

        # Group A: Full-branch main post-write + overwrite
        vol_mw = os.path.join(tmp, "main_w.rafs")
        clone_file_fast(base_vol, vol_mw)
        run_rafs(rafs_bin, vol_mw, ["write", "--branch", "main", "--path", "/main_delta.bin", "--input-file", f1])
        run_rafs(rafs_bin, vol_mw, ["write", "--branch", "main", "--path", "/meta/cfg_0001.json", "--input-file", fov])
        results["post_write_branch_inspect_main_ms"], bi_mw = median_ms(lambda: run_rafs(rafs_bin, vol_mw, ["branch", "inspect", "main"]), iters)
        results["post_write_quota_show_main_ms"], qs_mw = median_ms(lambda: run_rafs(rafs_bin, vol_mw, ["quota", "show", "main"]), iters)
        assert bi_mw["exclusive_cow_bytes"] == qs_mw["exclusive_cow_bytes"] > 0
        assert run_rafs(rafs_bin, vol_mw, ["fsck"])[1]["ok"] is True

        # Shared dirty WAL base for Merge & Promote scenarios
        dirty_mp = os.path.join(tmp, "dirty_mp.rafs")
        clone_file_fast(base_vol, dirty_mp)
        run_rafs(rafs_bin, dirty_mp, ["write", "--branch", "ag1", "--path", "/ag1_delta.bin", "--input-file", f1])
        run_rafs(rafs_bin, dirty_mp, ["write", "--branch", "ag2", "--path", "/ag2_delta.bin", "--input-file", f2])
        run_rafs(rafs_bin, dirty_mp, ["snapshot", "create", "--branch", "ag2", "s_tmp"])
        run_rafs(rafs_bin, dirty_mp, ["write", "--branch", "ag_q", "--path", "/agq_delta.bin", "--input-file", fq])
        time.sleep(1.1)

        # Group B: Post-Merge (stats, s_base, ag1, main, dirty retention)
        vol_m = os.path.join(tmp, "merge.rafs")
        clone_file_fast(dirty_mp, vol_m)
        run_rafs(rafs_bin, vol_m, ["merge", "ag1"])
        results["post_merge_stats_ms"], _ = median_ms(lambda: run_rafs(rafs_bin, vol_m, ["stats"]), iters)
        results["post_merge_snap_inspect_sbase_ms"], _ = median_ms(lambda: run_rafs(rafs_bin, vol_m, ["snapshot", "inspect", "s_base"]), iters)
        results["post_merge_branch_inspect_ag1_ms"], bi_am = median_ms(lambda: run_rafs(rafs_bin, vol_m, ["branch", "inspect", "ag1"]), iters)
        results["post_merge_branch_inspect_main_ms"], bi_mm = median_ms(lambda: run_rafs(rafs_bin, vol_m, ["branch", "inspect", "main"]), iters)
        results["post_merge_quota_show_main_ms"], qs_mm = median_ms(lambda: run_rafs(rafs_bin, vol_m, ["quota", "show", "main"]), iters)
        assert bi_am["exclusive_cow_bytes"] == 0 and bi_mm["exclusive_cow_bytes"] == 0 and qs_mm["exclusive_cow_bytes"] == 0
        ret_samples = []
        for k in range(min(iters, 3)):
            vmk = os.path.join(tmp, f"merge_ret_{k}.rafs")
            clone_file_fast(vol_m, vmk)
            run_rafs(rafs_bin, vmk, ["stats"])  # warm page cache for the copy
            dt_r, ret_j = run_rafs(rafs_bin, vmk, ["snapshot", "retention", "--keep-last", "0"])
            assert "s_tmp" in ret_j["deleted_snapshots"]
            ret_samples.append(dt_r)
            if k == 0:
                assert run_rafs(rafs_bin, vmk, ["fsck"])[1]["ok"] is True
        results["post_merge_dirty_retention_ms"] = statistics.median(ret_samples)

        # Group C: Post-Promote (stats, s_base, ag1, main, dirty lease reap)
        vol_p = os.path.join(tmp, "promote.rafs")
        clone_file_fast(dirty_mp, vol_p)
        run_rafs(rafs_bin, vol_p, ["branch", "promote", "ag1"])
        results["post_promote_stats_ms"], _ = median_ms(lambda: run_rafs(rafs_bin, vol_p, ["stats"]), iters)
        results["post_promote_snap_inspect_sbase_ms"], _ = median_ms(lambda: run_rafs(rafs_bin, vol_p, ["snapshot", "inspect", "s_base"]), iters)
        results["post_promote_branch_inspect_ag1_ms"], bi_ap = median_ms(lambda: run_rafs(rafs_bin, vol_p, ["branch", "inspect", "ag1"]), iters)
        results["post_promote_quota_show_ag1_ms"], qs_ap = median_ms(lambda: run_rafs(rafs_bin, vol_p, ["quota", "show", "ag1"]), iters)
        results["post_promote_branch_inspect_main_ms"], bi_mp = median_ms(lambda: run_rafs(rafs_bin, vol_p, ["branch", "inspect", "main"]), iters)
        results["post_promote_quota_show_main_ms"], qs_mp = median_ms(lambda: run_rafs(rafs_bin, vol_p, ["quota", "show", "main"]), iters)
        assert bi_ap["exclusive_cow_bytes"] == 0 and qs_ap["exclusive_cow_bytes"] == 0
        assert bi_mp["exclusive_cow_bytes"] == 0 and qs_mp["exclusive_cow_bytes"] == 0
        reap_samples = []
        for k in range(min(iters, 3)):
            vpk = os.path.join(tmp, f"prom_reap_{k}.rafs")
            clone_file_fast(vol_p, vpk)
            run_rafs(rafs_bin, vpk, ["stats"])
            dt_rp, reap_j = run_rafs(rafs_bin, vpk, ["lease", "reap"])
            assert reap_j["reaped_branches"] == ["ag_q"]
            reap_samples.append(dt_rp)
            if k == 0:
                assert run_rafs(rafs_bin, vpk, ["fsck"])[1]["ok"] is True
        results["post_promote_dirty_reap_ms"] = statistics.median(reap_samples)

        # Group D: Post-Clone (stats, branch inspect, quota show, snap inspect, overwrite)
        vol_c = os.path.join(tmp, "clone.rafs")
        clone_file_fast(base_vol, vol_c)
        run_rafs(rafs_bin, vol_c, ["write", "--branch", "ag1", "--path", "/ag1_u.bin", "--input-file", f1])
        run_rafs(rafs_bin, vol_c, ["clone", "--branch", "ag1", "--src", "/meta/cfg_0001.json", "--dst", "/meta/cfg_0001_copy.json"])
        run_rafs(rafs_bin, vol_c, ["clone", "--branch", "ag1", "--src", "/ag1_u.bin", "--dst", "/ag1_u_copy.bin"])
        results["post_clone_stats_ms"], _ = median_ms(lambda: run_rafs(rafs_bin, vol_c, ["stats"]), iters)
        results["post_clone_branch_inspect_ag1_ms"], bi_c = median_ms(lambda: run_rafs(rafs_bin, vol_c, ["branch", "inspect", "ag1"]), iters)
        results["post_clone_quota_show_ag1_ms"], qs_c = median_ms(lambda: run_rafs(rafs_bin, vol_c, ["quota", "show", "ag1"]), iters)
        results["post_clone_snap_inspect_sbase_ms"], _ = median_ms(lambda: run_rafs(rafs_bin, vol_c, ["snapshot", "inspect", "s_base"]), iters)
        assert bi_c["exclusive_cow_bytes"] == 8192 and qs_c["exclusive_cow_bytes"] == 8192
        ov_samples = []
        for k in range(iters):
            dt_ov, _ = run_rafs(rafs_bin, vol_c, ["write", "--branch", "ag1", "--path", f"/meta/cfg_{k+2:04d}.json", "--input-file", fov])
            ov_samples.append(dt_ov)
        results["post_clone_write_overwrite_ms"] = statistics.median(ov_samples)
        assert run_rafs(rafs_bin, vol_c, ["fsck"])[1]["ok"] is True

        # Group E: Post-Dirty-Reset (branch inspect, quota show, snap inspect)
        vol_r = os.path.join(tmp, "reset.rafs")
        clone_file_fast(base_vol, vol_r)
        run_rafs(rafs_bin, vol_r, ["write", "--branch", "ag1", "--path", "/tmp_reset.bin", "--input-file", f1])
        run_rafs(rafs_bin, vol_r, ["branch", "reset", "ag1"])
        results["post_dirty_reset_branch_inspect_ag1_ms"], bi_r = median_ms(lambda: run_rafs(rafs_bin, vol_r, ["branch", "inspect", "ag1"]), iters)
        results["post_dirty_reset_quota_show_ag1_ms"], qs_r = median_ms(lambda: run_rafs(rafs_bin, vol_r, ["quota", "show", "ag1"]), iters)
        results["post_dirty_reset_snap_inspect_sbase_ms"], _ = median_ms(lambda: run_rafs(rafs_bin, vol_r, ["snapshot", "inspect", "s_base"]), iters)
        assert bi_r["exclusive_cow_bytes"] == 0 and qs_r["exclusive_cow_bytes"] == 0
        assert run_rafs(rafs_bin, vol_r, ["fsck"])[1]["ok"] is True

        # Group F: --no-dedup RAFSDELTA3 export & import (snap + branch)
        nd_src = os.path.join(tmp, "nd_src.rafs")
        nd_dst = os.path.join(tmp, "nd_dst.rafs")
        run_rafs(rafs_bin, nd_src, ["mkfs", "--wal-mb", "32", "--no-dedup"])
        run_rafs(rafs_bin, nd_src, ["import-dir", "--branch", "main", "--src", seed_dir, "--prefix", "/"])
        run_rafs(rafs_bin, nd_src, ["snapshot", "create", "--branch", "main", "s_base"])
        run_rafs(rafs_bin, nd_src, ["branch", "fork", "s_base", "ag1"])
        force_clean_ckpt(rafs_bin, nd_src)
        clone_file_fast(nd_src, nd_dst)
        run_rafs(rafs_bin, nd_dst, ["stats"])  # warm dst page cache
        run_rafs(rafs_bin, nd_src, ["write", "--branch", "ag1", "--path", "/ag1_nd.bin", "--input-file", f1])
        d3_path = os.path.join(tmp, "nd.rafsdelta")
        results["nodedup_export_delta3_ms"], exp_j = median_ms(
            lambda: run_rafs(rafs_bin, nd_src, ["export", "--ref", "ag1", "--from", "s_base", "--out", d3_path]),
            iters,
        )
        assert exp_j["exported_extents"] == 2
        imp_snap_s, imp_br_s = [], []
        for k in range(iters):
            dt_s, ij = run_rafs(rafs_bin, nd_dst, ["import", "--file", d3_path, "--name", f"s_imp_{k}"])
            assert ij["imported_extents"] == 2
            imp_snap_s.append(dt_s)
            dt_b, ib = run_rafs(rafs_bin, nd_dst, ["import", "--file", d3_path, "--name", f"br_imp_{k}", "--as-branch"])
            assert ib["imported_extents"] == 2
            imp_br_s.append(dt_b)
        results["nodedup_import_delta3_snap_ms"] = statistics.median(imp_snap_s)
        results["nodedup_import_delta3_branch_ms"] = statistics.median(imp_br_s)
        assert run_rafs(rafs_bin, nd_dst, ["fsck"])[1]["ok"] is True

        return {
            "host": platform.node(),
            "kernel": platform.release(),
            "cpu_count": os.cpu_count(),
            "iters": iters,
            "metrics_ms": results,
            "baselines_r13_ms": R13_BASELINES_65K,
            "speedups": {k: round(R13_BASELINES_65K[k] / max(results[k], 1e-6), 2) for k in results},
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rafs-bin", default="/root/rafs/target/release/rafs")
    ap.add_argument("--iters", type=int, default=5)
    ap.add_argument("--json-out", default="")
    args = ap.parse_args()
    report = run_benchmark(args.rafs_bin, args.iters)
    print(f"=== RAFS Round-14 Benchmark ({report['host']} / {report['kernel']} / {report['cpu_count']} vCPU, iters={args.iters}) ===")
    for k, base in R13_BASELINES_65K.items():
        cur = report["metrics_ms"][k]
        sp = report["speedups"][k]
        print(f"  {LABELS[k]:66s} | {base:7.2f} ms -> {cur:6.2f} ms | {sp:5.1f}x")
    if args.json_out:
        with open(args.json_out, "w", encoding="utf-8") as f:
            json.dump(report, f, indent=2)
    print("BENCH_ROUND14_OK")


if __name__ == "__main__":
    main()

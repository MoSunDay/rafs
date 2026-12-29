#!/usr/bin/env python3
"""RAFS Round-15 real-machine 65k-ext benchmark (pure functional, 0 classes)."""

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

R14_BASELINES_65K = {
    "post_rollback_dirty_retention_ms": 231.02,
    "post_main_rollback_dirty_reap_ms": 210.71,
    "main_quota_import_dir_ms": 195.70,
    "quota_merge_ag1_to_main_ms": 107.07,
    "quota_promote_ag1_to_main_ms": 92.40,
    "quota_promote_ag1_to_ag2_ms": 92.02,
    "quota_merge_ag1_to_ag2_ms": 86.57,
    "main_quota_write_ms": 85.74,
    "post_merge_into_ag2_inspect_ms": 85.67,
    "post_2nd_merge_inspect_main_ms": 85.13,
    "post_rollback_snap_inspect_sbase_ms": 84.15,
    "post_2nd_merge_quota_main_ms": 77.28,
    "post_import_d3_branch_quota_write_ms": 77.19,
    "post_rollback_write_ag1_ms": 77.02,
    "post_main_rollback_inspect_main_ms": 76.58,
    "post_import_d3_branch_inspect_ms": 75.68,
    "post_import_d3_branch_quota_ms": 74.49,
    "merge_plus_write_main_inspect_ms": 73.45,
    "write_main_plus_merge_inspect_ms": 73.02,
    "post_main_rollback_stats_ms": 72.83,
    "write_main_plus_merge_quota_ms": 70.98,
    "post_rollback_inspect_ag1_ms": 70.60,
    "post_rollback_quota_ag1_ms": 66.66,
    "post_rollback_stats_ms": 55.82,
}

LABELS = {
    "post_rollback_dirty_retention_ms": "65k-ext post-rollback dirty `rafs snapshot retention`",
    "post_main_rollback_dirty_reap_ms": "65k-ext post-main-rollback dirty `rafs lease reap` (`ag_q`)",
    "main_quota_import_dir_ms": "65k-ext `rafs import-dir` on `main` WITH `--max-bytes` quota",
    "quota_merge_ag1_to_main_ms": "65k-ext `rafs merge ag1` -> `main` WITH `--max-bytes` quota",
    "quota_promote_ag1_to_main_ms": "65k-ext `rafs branch promote ag1` -> `main` WITH `--max-bytes`",
    "quota_promote_ag1_to_ag2_ms": "65k-ext `rafs branch promote ag1 --into ag2` WITH `--max-bytes`",
    "quota_merge_ag1_to_ag2_ms": "65k-ext `rafs merge ag1 --into ag2` WITH `--max-bytes` quota",
    "main_quota_write_ms": "65k-ext `rafs write` on `main` WITH `--max-bytes` quota",
    "post_merge_into_ag2_inspect_ms": "65k-ext post-merge-into-ag2 `rafs branch inspect ag2`",
    "post_2nd_merge_inspect_main_ms": "65k-ext post-2nd-merge `rafs branch inspect main`",
    "post_rollback_snap_inspect_sbase_ms": "65k-ext post-rollback `rafs snapshot inspect s_base`",
    "post_2nd_merge_quota_main_ms": "65k-ext post-2nd-merge `rafs quota show main`",
    "post_import_d3_branch_quota_write_ms": "65k-ext post-import-delta3-branch `rafs write` WITH quota",
    "post_rollback_write_ag1_ms": "65k-ext post-rollback `rafs write` on `ag1`",
    "post_main_rollback_inspect_main_ms": "65k-ext post-main-rollback `rafs branch inspect main`",
    "post_import_d3_branch_inspect_ms": "65k-ext post-import-delta3-branch `rafs branch inspect br_d3`",
    "post_import_d3_branch_quota_ms": "65k-ext post-import-delta3-branch `rafs quota show br_d3`",
    "merge_plus_write_main_inspect_ms": "65k-ext merge + write-main `rafs branch inspect main`",
    "write_main_plus_merge_inspect_ms": "65k-ext write-main + merge `rafs branch inspect main`",
    "post_main_rollback_stats_ms": "65k-ext post-main-rollback `rafs stats`",
    "write_main_plus_merge_quota_ms": "65k-ext write-main + merge `rafs quota show main`",
    "post_rollback_inspect_ag1_ms": "65k-ext post-rollback `rafs branch inspect ag1`",
    "post_rollback_quota_ag1_ms": "65k-ext post-rollback `rafs quota show ag1`",
    "post_rollback_stats_ms": "65k-ext post-rollback `rafs stats`",
}


def run_rafs(rafs_bin, vol, args, parse_json=True, expect_fail=False):
    cmd = [rafs_bin, "--volume", vol] + (["--json"] if parse_json else []) + args
    t0 = time.perf_counter()
    p = subprocess.run(cmd, capture_output=True, text=True)
    dt_ms = (time.perf_counter() - t0) * 1000.0
    if expect_fail:
        if p.returncode == 0:
            raise RuntimeError(f"expected failure but succeeded: {cmd}")
        return dt_ms, p.stderr
    if p.returncode != 0:
        raise RuntimeError(f"rafs failed ({p.returncode}): {cmd}\n{p.stderr}")
    payload = json.loads(p.stdout) if (parse_json and p.stdout.strip()) else p.stdout
    return dt_ms, payload


def median_ro(rafs_bin, vol, args, iters=5):
    _, out0 = run_rafs(rafs_bin, vol, args)
    samples = [run_rafs(rafs_bin, vol, args)[0] for _ in range(iters)]
    return statistics.median(samples), out0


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


def bench_mut_copies(rafs_bin, src_vol, tmp, prefix, args, iters, verify_fn=None):
    samples = []
    for k in range(iters):
        vk = os.path.join(tmp, f"{prefix}_{k}.rafs")
        clone_file_fast(src_vol, vk)
        run_rafs(rafs_bin, vk, ["stats"])
        dt, out = run_rafs(rafs_bin, vk, args)
        samples.append(dt)
        if k == 0:
            if verify_fn:
                verify_fn(vk, out)
            assert run_rafs(rafs_bin, vk, ["fsck"])[1]["ok"] is True
        os.remove(vk)
    return statistics.median(samples)


def run_benchmark(rafs_bin, iters):
    tmp = tempfile.mkdtemp(prefix="rafs_r15_bench_")
    try:
        seed_dir = os.path.join(tmp, "seed")
        build_unique_256m_seed(seed_dir, weight_mb=256, num_json=200)
        base_vol = os.path.join(tmp, "base65k.rafs")
        run_rafs(rafs_bin, base_vol, ["mkfs", "--wal-mb", "32"])
        run_rafs(rafs_bin, base_vol, ["import-dir", "--branch", "main", "--src", seed_dir, "--prefix", "/"])
        run_rafs(rafs_bin, base_vol, ["snapshot", "create", "--branch", "main", "s_base"])
        run_rafs(rafs_bin, base_vol, ["branch", "fork", "s_base", "ag1"])
        run_rafs(rafs_bin, base_vol, ["branch", "fork", "s_base", "ag2"])
        run_rafs(rafs_bin, base_vol, ["branch", "fork", "s_base", "ag3"])
        run_rafs(rafs_bin, base_vol, ["branch", "fork", "s_base", "ag_q", "--ttl-secs", "1"])
        force_clean_ckpt(rafs_bin, base_vol)
        shutil.rmtree(seed_dir)

        f1 = os.path.join(tmp, "f1.bin"); open(f1, "wb").write(os.urandom(8192))
        f2 = os.path.join(tmp, "f2.bin"); open(f2, "wb").write(os.urandom(8192))
        f3 = os.path.join(tmp, "f3.bin"); open(f3, "wb").write(os.urandom(8192))
        f4 = os.path.join(tmp, "f4.bin"); open(f4, "wb").write(os.urandom(4096))
        f_over = os.path.join(tmp, "f_over.bin"); open(f_over, "wb").write(os.urandom(40960))
        imp_ok = os.path.join(tmp, "imp_ok")
        os.makedirs(os.path.join(imp_ok, "sub"), exist_ok=True)
        open(os.path.join(imp_ok, "a.bin"), "wb").write(os.urandom(4096))
        open(os.path.join(imp_ok, "sub", "b.bin"), "wb").write(os.urandom(4096))

        results = {}

        # Group A (12-1): Post-Rollback dirty WAL chain (overlay ag1 & full main)
        dirty_rb = os.path.join(tmp, "dirty_rb.rafs")
        clone_file_fast(base_vol, dirty_rb)
        run_rafs(rafs_bin, dirty_rb, ["write", "--branch", "ag1", "--path", "/a1.bin", "--input-file", f1])
        run_rafs(rafs_bin, dirty_rb, ["snapshot", "create", "--branch", "ag1", "s_ag1"])
        run_rafs(rafs_bin, dirty_rb, ["write", "--branch", "ag1", "--path", "/a1_extra.bin", "--input-file", f2])
        run_rafs(rafs_bin, dirty_rb, ["write", "--branch", "ag2", "--path", "/a2.bin", "--input-file", f2])
        run_rafs(rafs_bin, dirty_rb, ["snapshot", "create", "--branch", "ag2", "s_tmp"])
        run_rafs(rafs_bin, dirty_rb, ["write", "--branch", "ag_q", "--path", "/aq.bin", "--input-file", f3])
        run_rafs(rafs_bin, dirty_rb, ["write", "--branch", "main", "--path", "/m_tmp.bin", "--input-file", f3])
        time.sleep(1.1)

        vol_rb1 = os.path.join(tmp, "rb_ag1.rafs")
        clone_file_fast(dirty_rb, vol_rb1)
        run_rafs(rafs_bin, vol_rb1, ["rollback", "--target", "s_ag1", "--branch", "ag1"])
        results["post_rollback_stats_ms"], _ = median_ro(rafs_bin, vol_rb1, ["stats"], iters)
        results["post_rollback_snap_inspect_sbase_ms"], _ = median_ro(rafs_bin, vol_rb1, ["snapshot", "inspect", "s_base"], iters)
        results["post_rollback_inspect_ag1_ms"], _ = median_ro(rafs_bin, vol_rb1, ["branch", "inspect", "ag1"], iters)
        results["post_rollback_quota_ag1_ms"], _ = median_ro(rafs_bin, vol_rb1, ["quota", "show", "ag1"], iters)
        results["post_rollback_write_ag1_ms"] = bench_mut_copies(
            rafs_bin, vol_rb1, tmp, "rb1_w", ["write", "--branch", "ag1", "--path", "/post_rb.bin", "--input-file", f4], iters,
        )
        results["post_rollback_dirty_retention_ms"] = bench_mut_copies(
            rafs_bin, vol_rb1, tmp, "rb1_ret", ["snapshot", "retention", "--keep-last", "0"], min(iters, 3),
            lambda _, out: assert_true("s_tmp" in out["deleted_snapshots"]),
        )
        os.remove(vol_rb1)

        vol_rbm = os.path.join(tmp, "rb_main.rafs")
        clone_file_fast(dirty_rb, vol_rbm)
        run_rafs(rafs_bin, vol_rbm, ["rollback", "--target", "s_base", "--branch", "main"])
        results["post_main_rollback_stats_ms"], _ = median_ro(rafs_bin, vol_rbm, ["stats"], iters)
        results["post_main_rollback_inspect_main_ms"], _ = median_ro(rafs_bin, vol_rbm, ["branch", "inspect", "main"], iters)
        results["post_main_rollback_dirty_reap_ms"] = bench_mut_copies(
            rafs_bin, vol_rbm, tmp, "rbm_reap", ["lease", "reap"], min(iters, 3),
            lambda _, out: assert_true(out["reaped_branches"] == ["ag_q"]),
        )
        os.remove(vol_rbm)
        os.remove(dirty_rb)

        # Group B (12-2): Multi-merge, write+merge, merge+write, merge->ag2, import-delta3 branch
        v_2m = os.path.join(tmp, "m2.rafs")
        clone_file_fast(base_vol, v_2m)
        run_rafs(rafs_bin, v_2m, ["write", "--branch", "ag1", "--path", "/ag1.bin", "--input-file", f1])
        run_rafs(rafs_bin, v_2m, ["write", "--branch", "ag2", "--path", "/ag2.bin", "--input-file", f2])
        run_rafs(rafs_bin, v_2m, ["merge", "ag1"])
        run_rafs(rafs_bin, v_2m, ["merge", "ag2"])
        results["post_2nd_merge_inspect_main_ms"], _ = median_ro(rafs_bin, v_2m, ["branch", "inspect", "main"], iters)
        results["post_2nd_merge_quota_main_ms"], _ = median_ro(rafs_bin, v_2m, ["quota", "show", "main"], iters)
        assert run_rafs(rafs_bin, v_2m, ["fsck"])[1]["ok"] is True
        os.remove(v_2m)

        v_wm = os.path.join(tmp, "wm.rafs")
        clone_file_fast(base_vol, v_wm)
        run_rafs(rafs_bin, v_wm, ["write", "--branch", "main", "--path", "/mw.bin", "--input-file", f3])
        run_rafs(rafs_bin, v_wm, ["write", "--branch", "ag1", "--path", "/ag1.bin", "--input-file", f1])
        run_rafs(rafs_bin, v_wm, ["merge", "ag1"])
        results["write_main_plus_merge_inspect_ms"], _ = median_ro(rafs_bin, v_wm, ["branch", "inspect", "main"], iters)
        results["write_main_plus_merge_quota_ms"], _ = median_ro(rafs_bin, v_wm, ["quota", "show", "main"], iters)
        run_rafs(rafs_bin, v_wm, ["write", "--branch", "main", "--path", "/mw2.bin", "--input-file", f4])
        results["merge_plus_write_main_inspect_ms"], _ = median_ro(rafs_bin, v_wm, ["branch", "inspect", "main"], iters)
        assert run_rafs(rafs_bin, v_wm, ["fsck"])[1]["ok"] is True
        os.remove(v_wm)

        v_ag2 = os.path.join(tmp, "mag2.rafs")
        clone_file_fast(base_vol, v_ag2)
        run_rafs(rafs_bin, v_ag2, ["write", "--branch", "ag1", "--path", "/ag1.bin", "--input-file", f1])
        run_rafs(rafs_bin, v_ag2, ["merge", "ag1", "--into", "ag2"])
        results["post_merge_into_ag2_inspect_ms"], _ = median_ro(rafs_bin, v_ag2, ["branch", "inspect", "ag2"], iters)
        assert run_rafs(rafs_bin, v_ag2, ["fsck"])[1]["ok"] is True
        os.remove(v_ag2)

        d3_src = os.path.join(tmp, "d3_src.rafs")
        clone_file_fast(base_vol, d3_src)
        run_rafs(rafs_bin, d3_src, ["write", "--branch", "ag3", "--path", "/d3_a.bin", "--input-file", f1])
        run_rafs(rafs_bin, d3_src, ["write", "--branch", "ag3", "--path", "/d3_b.bin", "--input-file", f2])
        d3_file = os.path.join(tmp, "ag3.rafsdelta")
        run_rafs(rafs_bin, d3_src, ["export", "--ref", "ag3", "--from", "s_base", "--out", d3_file])
        os.remove(d3_src)

        v_d3 = os.path.join(tmp, "imp_d3.rafs")
        clone_file_fast(base_vol, v_d3)
        run_rafs(rafs_bin, v_d3, ["import", "--file", d3_file, "--name", "br_d3", "--as-branch"])
        run_rafs(rafs_bin, v_d3, ["quota", "set", "br_d3", "--max-bytes", "65536"])
        results["post_import_d3_branch_inspect_ms"], _ = median_ro(rafs_bin, v_d3, ["branch", "inspect", "br_d3"], iters)
        results["post_import_d3_branch_quota_ms"], _ = median_ro(rafs_bin, v_d3, ["quota", "show", "br_d3"], iters)
        results["post_import_d3_branch_quota_write_ms"] = bench_mut_copies(
            rafs_bin, v_d3, tmp, "d3_w", ["write", "--branch", "br_d3", "--path", "/d3_w.bin", "--input-file", f4], iters,
        )
        os.remove(v_d3)

        # Group C (13-1 & 13-2): Full-branch main & overlay ag2 --max-bytes quota write/import-dir/merge/promote
        q_base = os.path.join(tmp, "q_base.rafs")
        clone_file_fast(base_vol, q_base)
        run_rafs(rafs_bin, q_base, ["quota", "set", "main", "--max-bytes", "32768"])
        run_rafs(rafs_bin, q_base, ["quota", "set", "ag2", "--max-bytes", "32768"])
        force_clean_ckpt(rafs_bin, q_base)

        results["main_quota_write_ms"] = bench_mut_copies(
            rafs_bin, q_base, tmp, "qm_w", ["write", "--branch", "main", "--path", "/qm.bin", "--input-file", f1], iters,
            lambda vk, _: run_rafs(rafs_bin, vk, ["write", "--branch", "main", "--path", "/qover.bin", "--input-file", f_over], expect_fail=True),
        )
        results["main_quota_import_dir_ms"] = bench_mut_copies(
            rafs_bin, q_base, tmp, "qm_id", ["import-dir", "--branch", "main", "--src", imp_ok, "--prefix", "/qimp"], iters,
        )

        run_rafs(rafs_bin, q_base, ["write", "--branch", "ag1", "--path", "/ag1_q.bin", "--input-file", f1])
        run_rafs(rafs_bin, q_base, ["write", "--branch", "ag3", "--path", "/ag3_over.bin", "--input-file", f_over])
        results["quota_merge_ag1_to_main_ms"] = bench_mut_copies(
            rafs_bin, q_base, tmp, "q_mm", ["merge", "ag1"], iters,
        )
        results["quota_promote_ag1_to_main_ms"] = bench_mut_copies(
            rafs_bin, q_base, tmp, "q_pm", ["branch", "promote", "ag1"], iters,
        )
        results["quota_merge_ag1_to_ag2_ms"] = bench_mut_copies(
            rafs_bin, q_base, tmp, "q_ma", ["merge", "ag1", "--into", "ag2"], iters,
        )
        results["quota_promote_ag1_to_ag2_ms"] = bench_mut_copies(
            rafs_bin, q_base, tmp, "q_pa", ["branch", "promote", "ag1", "--into", "ag2"], iters,
        )

        return {
            "host": platform.node(),
            "kernel": platform.release(),
            "cpu_count": os.cpu_count(),
            "iters": iters,
            "metrics_ms": results,
            "baselines_r14_ms": R14_BASELINES_65K,
            "speedups": {k: round(R14_BASELINES_65K[k] / max(results[k], 1e-6), 2) for k in results},
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def assert_true(cond):
    if not cond:
        raise AssertionError("benchmark assertion failed")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rafs-bin", default="/root/rafs/target/release/rafs")
    ap.add_argument("--iters", type=int, default=5)
    ap.add_argument("--json-out", default="")
    args = ap.parse_args()
    report = run_benchmark(args.rafs_bin, args.iters)
    print(f"=== RAFS Round-15 Benchmark ({report['host']} / {report['kernel']} / {report['cpu_count']} vCPU, iters={args.iters}) ===")
    for k, base in R14_BASELINES_65K.items():
        cur = report["metrics_ms"][k]
        sp = report["speedups"][k]
        print(f"  {LABELS[k]:66s} | {base:7.2f} ms -> {cur:6.2f} ms | {sp:5.1f}x")
    if args.json_out:
        with open(args.json_out, "w", encoding="utf-8") as f:
            json.dump(report, f, indent=2)
    print("BENCH_ROUND15_OK")


if __name__ == "__main__":
    main()

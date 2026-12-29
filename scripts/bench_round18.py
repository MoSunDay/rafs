#!/usr/bin/env python3
"""RAFS Round-18 real-machine 65k-ext benchmark (pure functional, 0 classes)."""

import argparse
import hashlib
import json
import os
import platform
import shutil
import statistics
import struct
import subprocess
import tempfile
import time

R17_BASELINES_65K = {
    "T2b_clean_clone_inspect_ag1_ms": 91.26,
    "T2c_clean_clone_quota_ag1_ms": 97.45,
    "T2d_clean_clone_stats_ms": 85.97,
    "T2e_clean_clone_ret_keep10_ms": 271.79,
    "T2f_clean_clone_export_tag2_ms": 229.47,
    "T2j_clean_clone_merge_stats_ms": 140.08,
    "T2k_clean_clone_merge_ret_ms": 139.96,
    "T2l_clean_clone_merge_inspect_main_ms": 169.00,
    "A11_pw_clone_inspect_ag1_ms": 109.41,
    "A12_pw_clone_stats_ms": 85.30,
    "A13_pw_clone_ret_keep10_ms": 282.83,
    "A16_pw_clone_export_tag2_ms": 348.10,
    "A18_clone_reset_stats_ms": 115.78,
    "A19_clone_reset_ret_keep10_ms": 114.82,
    "C13_merge_snap_del_ret_keep10_ms": 323.11,
    "T3e_merge_snap_del_ret_safety_ms": 301.94,
    "T3f_merge_snap_del_ret_both_ms": 301.94,
    "G05a_main_pw_inspect_sbase_4096_ms": 84.33,
    "G05b_main_pw_inspect_sbase_cov0_ms": 84.33,
    "B09_ov2ov_export_bimp_simp_ms": 214.00,
    "F04_ov2ov_export_ag2_ag1_ms": 206.32,
    "T5a_nodedup_export_ag1_ms": 192.64,
    "E04_nodedup_export_snd1_ms": 163.52,
    "A01_diff_sbase_ag1_ms": 38.49,
    "D2F_diff_ag1_ag2_2x256m_ms": 78.00,
    "CK_changed_since_main_ms": 39.50,
}

LABELS = {
    "T2b_clean_clone_inspect_ag1_ms": "65k-ext post-clean-clone `branch inspect ag1`",
    "T2c_clean_clone_quota_ag1_ms": "65k-ext post-clean-clone `quota show ag1`",
    "T2d_clean_clone_stats_ms": "65k-ext post-clean-clone `stats`",
    "T2e_clean_clone_ret_keep10_ms": "65k-ext post-clean-clone `retention --keep-last 10`",
    "T2f_clean_clone_export_tag2_ms": "65k-ext post-clean-clone `export` (Tag 2)",
    "T2j_clean_clone_merge_stats_ms": "65k-ext post-clean-clone+merge `stats`",
    "T2k_clean_clone_merge_ret_ms": "65k-ext post-clean-clone+merge `retention`",
    "T2l_clean_clone_merge_inspect_main_ms": "65k-ext post-clean-clone+merge `branch inspect main`",
    "A11_pw_clone_inspect_ag1_ms": "65k-ext post-256M-pw+clone `branch inspect ag1`",
    "A12_pw_clone_stats_ms": "65k-ext post-256M-pw+clone `stats`",
    "A13_pw_clone_ret_keep10_ms": "65k-ext post-256M-pw+clone `retention --keep-last 10`",
    "A16_pw_clone_export_tag2_ms": "65k-ext post-256M-pw+clone `export` (Tag 2)",
    "A18_clone_reset_stats_ms": "65k-ext post-clone+reset `stats`",
    "A19_clone_reset_ret_keep10_ms": "65k-ext post-clone+reset `retention --keep-last 10`",
    "C13_merge_snap_del_ret_keep10_ms": "65k-ext post-merge+snap+del-ag1 `retention (keep 10)`",
    "T3e_merge_snap_del_ret_safety_ms": "65k-ext post-merge+snap+del-ag1 `retention (del safety)`",
    "T3f_merge_snap_del_ret_both_ms": "65k-ext post-merge+snap+del-ag1 `retention (del BOTH)`",
    "G05a_main_pw_inspect_sbase_4096_ms": "65k-ext post-main-pw `snapshot inspect s_base` (excl=4096)",
    "G05b_main_pw_inspect_sbase_cov0_ms": "65k-ext post-main-pw `snapshot inspect s_base` (cov=0)",
    "B09_ov2ov_export_bimp_simp_ms": "65k-ext Ov->Ov `export b_imp from s_imp` (Tag 2)",
    "F04_ov2ov_export_ag2_ag1_ms": "65k-ext diverged Ov->Ov `export ag2 from ag1` (Tag 2)",
    "T5a_nodedup_export_ag1_ms": "65k-ext `--no-dedup` `export ag1 from s_base` (Tag 2)",
    "E04_nodedup_export_snd1_ms": "65k-ext `--no-dedup` `export s_nd1 from s_base` (Tag 2)",
    "A01_diff_sbase_ag1_ms": "65k-ext zero-hydration `diff s_base ag1` (1-blk mod)",
    "D2F_diff_ag1_ag2_2x256m_ms": "65k-ext zero-hydration `diff ag1 ag2` (2x256M Ov vs Ov)",
    "CK_changed_since_main_ms": "65k-ext zero-hydration `checkpoint changed-since main`",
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


def sha256_read(rafs_bin, vol, ref_name, path):
    p = subprocess.run([rafs_bin, "--volume", vol, "read", "--ref", ref_name, "--path", path], capture_output=True)
    if p.returncode != 0:
        raise RuntimeError(f"rafs read failed: {p.stderr.decode('utf-8', 'replace')}")
    return len(p.stdout), hashlib.sha256(p.stdout).hexdigest()


def median_ro(rafs_bin, vol, args, iters=5):
    _, out0 = run_rafs(rafs_bin, vol, args)
    samples = [run_rafs(rafs_bin, vol, args)[0] for _ in range(iters)]
    return statistics.median(samples), out0


def median_export(rafs_bin, vol, ref_name, base_ref, out_path, iters=5):
    args = ["export", "--ref", ref_name, "--from", base_ref, "--out", out_path]
    _, out0 = run_rafs(rafs_bin, vol, args)
    samples = [run_rafs(rafs_bin, vol, args)[0] for _ in range(iters)]
    return statistics.median(samples), out0, os.path.getsize(out_path)


def build_unique_256m_seed(seed_dir, weight_mb=256, num_json=50):
    os.makedirs(os.path.join(seed_dir, "meta"), exist_ok=True)
    blocks = (weight_mb * 1024 * 1024) // 4096
    chunk = bytearray(4096 * 256)
    with open(os.path.join(seed_dir, "weights.bin"), "wb") as f:
        b = 0
        while b < blocks:
            n = min(256, blocks - b)
            for i in range(n):
                idx = b + i
                off = i * 4096
                struct.pack_into("<QQ", chunk, off, idx + 1, (idx + 1) ^ 0xA5A55A5AF0F00F0F)
                struct.pack_into("<Q", chunk, off + 16, ((idx + 1) * 2654435761) & 0xFFFFFFFFFFFFFFFF)
            f.write(memoryview(chunk)[: n * 4096])
            b += n
    for i in range(num_json):
        with open(os.path.join(seed_dir, "meta", f"cfg_{i:04d}.json"), "w") as f:
            json.dump({"id": i, "tag": f"r18-{i:04d}", "pad": "x" * 64}, f)


def clone_file_fast(src, dst):
    subprocess.run(["cp", "--reflink=auto", src, dst], check=True)
    with open(dst, "r+b") as f:
        os.fsync(f.fileno())


def force_clean_ckpt(rafs_bin, vol):
    run_rafs(rafs_bin, vol, ["branch", "fork", "s_base", "_b_ckpt"])
    run_rafs(rafs_bin, vol, ["write", "--branch", "_b_ckpt", "--path", "/_ckpt_tmp", "--text", "__rafs_ckpt_1__"])
    fbig = vol + ".ckpt257k.tmp"; open(fbig, "wb").write(b"Z" * (256 * 1024 + 1))
    run_rafs(rafs_bin, vol, ["write", "--branch", "_b_ckpt", "--path", "/_ckpt_tmp", "--input-file", fbig]); os.remove(fbig)
    run_rafs(rafs_bin, vol, ["clone", "--branch", "_b_ckpt", "--src", "/_ckpt_tmp", "--dst", "/_ckpt_c"])
    run_rafs(rafs_bin, vol, ["branch", "delete", "_b_ckpt"])
    run_rafs(rafs_bin, vol, ["snapshot", "create", "--branch", "main", "_s_ckpt"])
    run_rafs(rafs_bin, vol, ["snapshot", "retention", "--keep-last", "0"])
    st = run_rafs(rafs_bin, vol, ["stats"])[1]
    if st["recovery"]["replayed_wal_frames"] != 0:
        raise AssertionError(f"expected 0 WAL frames, got {st['recovery']}")


def assert_true(cond, msg):
    if not cond:
        raise AssertionError(msg)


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
            assert_true(run_rafs(rafs_bin, vk, ["fsck"])[1]["ok"] is True, f"{prefix} fsck")
        os.remove(vk)
    return statistics.median(samples)


def seed_65k_vol(rafs_bin, seed_dir, vol_path, no_dedup=False):
    mkfs_args = ["mkfs", "--wal-mb", "32"] + (["--no-dedup"] if no_dedup else [])
    run_rafs(rafs_bin, vol_path, mkfs_args)
    run_rafs(rafs_bin, vol_path, ["import-dir", "--branch", "main", "--src", seed_dir, "--prefix", "/"])
    run_rafs(rafs_bin, vol_path, ["snapshot", "create", "--branch", "main", "--pin", "s_base"])
    run_rafs(rafs_bin, vol_path, ["branch", "fork", "s_base", "ag1"])
    run_rafs(rafs_bin, vol_path, ["branch", "fork", "s_base", "ag2"])
    force_clean_ckpt(rafs_bin, vol_path)


def run_benchmark(rafs_bin, iters):
    tmp = tempfile.mkdtemp(prefix="rafs_r18_bench_")
    try:
        seed_dir = os.path.join(tmp, "seed")
        build_unique_256m_seed(seed_dir, weight_mb=256, num_json=50)
        base_vol = os.path.join(tmp, "base65k.rafs")
        seed_65k_vol(rafs_bin, seed_dir, base_vol, no_dedup=False)
        nd_vol = os.path.join(tmp, "nd65k.rafs")
        seed_65k_vol(rafs_bin, seed_dir, nd_vol, no_dedup=True)
        shutil.rmtree(seed_dir)

        p1 = os.path.join(tmp, "p1.bin"); open(p1, "wb").write(b"R1" * 2048)
        p2 = os.path.join(tmp, "p2.bin"); open(p2, "wb").write(b"R2" * 2048)
        p3 = os.path.join(tmp, "p3.bin"); open(p3, "wb").write(b"R3" * 2048)
        res = {}

        # Group 27-1 (clean clone + merge + Tag 2 export)
        v_cc = os.path.join(tmp, "v_cc.rafs")
        clone_file_fast(base_vol, v_cc)
        run_rafs(rafs_bin, v_cc, ["clone", "--branch", "ag1", "--src", "/weights.bin", "--dst", "/w2.bin"])
        res["T2b_clean_clone_inspect_ag1_ms"], bi = median_ro(rafs_bin, v_cc, ["branch", "inspect", "ag1"], iters)
        res["T2c_clean_clone_quota_ag1_ms"], qi = median_ro(rafs_bin, v_cc, ["quota", "show", "ag1"], iters)
        res["T2d_clean_clone_stats_ms"], _ = median_ro(rafs_bin, v_cc, ["stats"], iters)
        res["T2e_clean_clone_ret_keep10_ms"], _ = median_ro(rafs_bin, v_cc, ["snapshot", "retention", "--keep-last", "10"], iters)
        assert_true(bi["exclusive_cow_bytes"] == 0 and qi["exclusive_cow_bytes"] == 0, "T2b/c excl==0")
        arc_cc = os.path.join(tmp, "cc.delta3")
        res["T2f_clean_clone_export_tag2_ms"], _, sz_cc = median_export(rafs_bin, v_cc, "ag1", "s_base", arc_cc, iters)
        assert_true(sz_cc < 64 * 1024, f"T2f archive too large: {sz_cc}")
        run_rafs(rafs_bin, v_cc, ["merge", "ag1"])
        res["T2j_clean_clone_merge_stats_ms"], _ = median_ro(rafs_bin, v_cc, ["stats"], iters)
        res["T2k_clean_clone_merge_ret_ms"], _ = median_ro(rafs_bin, v_cc, ["snapshot", "retention", "--keep-last", "10"], iters)
        res["T2l_clean_clone_merge_inspect_main_ms"], _ = median_ro(rafs_bin, v_cc, ["branch", "inspect", "main"], iters)
        assert_true(run_rafs(rafs_bin, v_cc, ["fsck"])[1]["ok"] is True, "v_cc fsck")
        os.remove(v_cc)

        # Group 27-1 + 28-1 (256M pw + clone + Tag 2 export + reset)
        v_pc = os.path.join(tmp, "v_pc.rafs")
        clone_file_fast(base_vol, v_pc)
        run_rafs(rafs_bin, v_pc, ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1])
        run_rafs(rafs_bin, v_pc, ["clone", "--branch", "ag1", "--src", "/weights.bin", "--dst", "/w_clone.bin"])
        res["A11_pw_clone_inspect_ag1_ms"], bi_pc = median_ro(rafs_bin, v_pc, ["branch", "inspect", "ag1"], iters)
        assert_true(bi_pc["exclusive_cow_bytes"] == 4096, f"A11 excl={bi_pc['exclusive_cow_bytes']}")
        res["A12_pw_clone_stats_ms"], _ = median_ro(rafs_bin, v_pc, ["stats"], iters)
        res["A13_pw_clone_ret_keep10_ms"], _ = median_ro(rafs_bin, v_pc, ["snapshot", "retention", "--keep-last", "10"], iters)
        arc_pc = os.path.join(tmp, "pc.delta3")
        res["A16_pw_clone_export_tag2_ms"], _, sz_pc = median_export(rafs_bin, v_pc, "ag1", "s_base", arc_pc, iters)
        assert_true(sz_pc < 64 * 1024, f"A16 archive too large: {sz_pc}")
        v_imp = os.path.join(tmp, "v_imp.rafs")
        clone_file_fast(base_vol, v_imp)
        run_rafs(rafs_bin, v_imp, ["import", "--file", arc_pc, "--name", "b_imp", "--as-branch"])
        run_rafs(rafs_bin, v_imp, ["import", "--file", arc_pc, "--name", "s_imp"])
        assert_true(sha256_read(rafs_bin, v_pc, "ag1", "/w_clone.bin") == sha256_read(rafs_bin, v_imp, "b_imp", "/w_clone.bin"), "A16 sha")
        # Group 28-1 B09: Ov->Ov b_imp from s_imp
        run_rafs(rafs_bin, v_imp, ["write", "--branch", "b_imp", "--path", "/weights.bin", "--offset", "4096", "--input-file", p2])
        arc_b09 = os.path.join(tmp, "b09.delta3")
        res["B09_ov2ov_export_bimp_simp_ms"], _, sz_b09 = median_export(rafs_bin, v_imp, "b_imp", "s_imp", arc_b09, iters)
        assert_true(sz_b09 < 64 * 1024 and run_rafs(rafs_bin, v_imp, ["fsck"])[1]["ok"], "B09")
        os.remove(v_imp)

        run_rafs(rafs_bin, v_pc, ["branch", "reset", "ag1"])
        res["A18_clone_reset_stats_ms"], _ = median_ro(rafs_bin, v_pc, ["stats"], iters)
        res["A19_clone_reset_ret_keep10_ms"], _ = median_ro(rafs_bin, v_pc, ["snapshot", "retention", "--keep-last", "10"], iters)
        assert_true(run_rafs(rafs_bin, v_pc, ["fsck"])[1]["ok"] is True, "v_pc fsck")
        os.remove(v_pc)

        # Group 27-2: post-merge+snap+del-ag1 retention (keep 10, del safety, del BOTH)
        v_ms = os.path.join(tmp, "v_ms.rafs")
        clone_file_fast(base_vol, v_ms)
        run_rafs(rafs_bin, v_ms, ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1])
        sm_name = run_rafs(rafs_bin, v_ms, ["merge", "ag1"])[1]["safety_snapshot"]
        run_rafs(rafs_bin, v_ms, ["snapshot", "create", "--branch", "main", "s_m2"])
        run_rafs(rafs_bin, v_ms, ["branch", "delete", "ag1"])
        res["C13_merge_snap_del_ret_keep10_ms"], _ = median_ro(rafs_bin, v_ms, ["snapshot", "retention", "--keep-last", "10"], iters)
        run_rafs(rafs_bin, v_ms, ["snapshot", "unpin", sm_name])
        res["T3e_merge_snap_del_ret_safety_ms"] = bench_mut_copies(
            rafs_bin, v_ms, tmp, "t3e", ["snapshot", "retention", "--keep-last", "1"], iters,
            lambda _vk, out: assert_true(sm_name in out["deleted_snapshots"], "T3e del safety"),
        )
        res["T3f_merge_snap_del_ret_both_ms"] = bench_mut_copies(
            rafs_bin, v_ms, tmp, "t3f", ["snapshot", "retention", "--keep-last", "0"], iters,
            lambda _vk, out: assert_true(sm_name in out["deleted_snapshots"] and "s_m2" in out["deleted_snapshots"], "T3f del both"),
        )
        os.remove(v_ms)

        # Group 27-2 G05a & G05b: post-main-pw snapshot inspect s_base (excl=4096 vs covered excl=0)
        v_g05 = os.path.join(tmp, "v_g05.rafs")
        clone_file_fast(base_vol, v_g05)
        run_rafs(rafs_bin, v_g05, ["snapshot", "create", "--branch", "main", "s_cov"])
        run_rafs(rafs_bin, v_g05, ["write", "--branch", "main", "--path", "/weights.bin", "--offset", "0", "--input-file", p1])
        res["G05b_main_pw_inspect_sbase_cov0_ms"], sb0 = median_ro(rafs_bin, v_g05, ["snapshot", "inspect", "s_base"], iters)
        assert_true(sb0["exclusive_bytes"] == 0, f"G05b excl={sb0['exclusive_bytes']}")
        run_rafs(rafs_bin, v_g05, ["snapshot", "delete", "s_cov"])
        res["G05a_main_pw_inspect_sbase_4096_ms"], sb4 = median_ro(rafs_bin, v_g05, ["snapshot", "inspect", "s_base"], iters)
        assert_true(sb4["exclusive_bytes"] == 4096, f"G05a excl={sb4['exclusive_bytes']}")
        assert_true(run_rafs(rafs_bin, v_g05, ["fsck"])[1]["ok"] is True, "v_g05 fsck")
        os.remove(v_g05)

        # Group 28-1 F04 + Group 28-2 Diff & Checkpoint Changed-Since
        v_df = os.path.join(tmp, "v_df.rafs")
        clone_file_fast(base_vol, v_df)
        run_rafs(rafs_bin, v_df, ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1])
        res["A01_diff_sbase_ag1_ms"], d_a01 = median_ro(rafs_bin, v_df, ["diff", "s_base", "ag1"], iters)
        assert_true(len(d_a01["entries"]) == 1 and d_a01["entries"][0]["changed_blocks"] == [0], "A01 diff")
        run_rafs(rafs_bin, v_df, ["write", "--branch", "ag2", "--path", "/weights.bin", "--offset", "4096", "--input-file", p2])
        arc_f04 = os.path.join(tmp, "f04.delta3")
        res["F04_ov2ov_export_ag2_ag1_ms"], _, sz_f04 = median_export(rafs_bin, v_df, "ag2", "ag1", arc_f04, iters)
        assert_true(sz_f04 < 64 * 1024, f"F04 archive too large: {sz_f04}")
        ck_id = run_rafs(rafs_bin, v_df, ["checkpoint", "create", "--branch", "main", "--agent", "b", "--task", "t", "--step", "1", "--tool", "sh"])[1]["id"]
        run_rafs(rafs_bin, v_df, ["write", "--branch", "main", "--path", "/weights.bin", "--offset", "8192", "--input-file", p3])
        res["CK_changed_since_main_ms"], d_ck = median_ro(rafs_bin, v_df, ["checkpoint", "changed-since", "--branch", "main", ck_id], iters)
        assert_true(d_ck["entries"][0]["changed_blocks"] == [2], f"CK diff: {d_ck}")
        run_rafs(rafs_bin, v_df, ["clone", "--branch", "ag1", "--src", "/weights.bin", "--dst", "/w_clone.bin"])
        run_rafs(rafs_bin, v_df, ["clone", "--branch", "ag2", "--src", "/weights.bin", "--dst", "/w_clone.bin"])
        run_rafs(rafs_bin, v_df, ["write", "--branch", "ag1", "--path", "/w_clone.bin", "--offset", "16384", "--input-file", p2])
        run_rafs(rafs_bin, v_df, ["write", "--branch", "ag2", "--path", "/w_clone.bin", "--offset", "20480", "--input-file", p3])
        res["D2F_diff_ag1_ag2_2x256m_ms"], d_2f = median_ro(rafs_bin, v_df, ["diff", "ag1", "ag2"], iters)
        assert_true(len(d_2f["entries"]) == 2 and run_rafs(rafs_bin, v_df, ["fsck"])[1]["ok"], "D2F diff")
        os.remove(v_df)

        # Group 28-1 T5a & E04: --no-dedup Tag 2 export
        run_rafs(rafs_bin, nd_vol, ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1])
        run_rafs(rafs_bin, nd_vol, ["snapshot", "create", "--branch", "ag1", "s_nd1"])
        arc_t5a = os.path.join(tmp, "t5a.delta3")
        arc_e04 = os.path.join(tmp, "e04.delta3")
        res["T5a_nodedup_export_ag1_ms"], _, sz_t5a = median_export(rafs_bin, nd_vol, "ag1", "s_base", arc_t5a, iters)
        res["E04_nodedup_export_snd1_ms"], _, sz_e04 = median_export(rafs_bin, nd_vol, "s_nd1", "s_base", arc_e04, iters)
        assert_true(sz_t5a < 64 * 1024 and sz_e04 < 64 * 1024 and run_rafs(rafs_bin, nd_vol, ["fsck"])[1]["ok"], "no-dedup export")
        return res
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser(description="RAFS Round-18 65k-ext real-machine benchmark")
    ap.add_argument("--rafs-bin", default="/root/rafs/target/release/rafs")
    ap.add_argument("--iters", type=int, default=5)
    ap.add_argument("--json-out", default="")
    args = ap.parse_args()

    res = run_benchmark(args.rafs_bin, args.iters)
    print(f"Host: {platform.node()} ({platform.machine()}) | iters={args.iters}")
    print(f"{'Workload':62s} | {'R17 (ms)':>9s} | {'R18 (ms)':>9s} | {'Speedup':>8s}")
    print("-" * 98)
    speedups = []
    for k, base_ms in R17_BASELINES_65K.items():
        cur_ms = res[k]
        sp = base_ms / cur_ms
        speedups.append(sp)
        print(f"{LABELS[k]:62s} | {base_ms:9.2f} | {cur_ms:9.2f} | {sp:7.1f}x")
    print("-" * 98)
    med = statistics.median(speedups)
    print(f"Workloads: {len(speedups)}/26 | Min: {min(speedups):.1f}x | Median: {med:.1f}x | Max: {max(speedups):.1f}x")
    assert_true(med >= 20.0, f"median speedup {med:.1f}x < 20.0x")
    if args.json_out:
        with open(args.json_out, "w") as f:
            json.dump({"baselines": R17_BASELINES_65K, "results": res, "min_speedup": min(speedups), "median_speedup": med, "max_speedup": max(speedups)}, f, indent=2)


if __name__ == "__main__":
    main()

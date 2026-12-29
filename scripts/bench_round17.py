#!/usr/bin/env python3
"""RAFS Round-17 real-machine 65k-ext benchmark (pure functional, 0 classes)."""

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

R16_BASELINES_65K = {
    "post_256m_pw_import_delta3_branch_ms": 397.17,
    "dirty_ret_del_safety_promote_ms": 271.65,
    "post_256m_pw_export_delta3_ms": 256.70,
    "dirty_ret_del_safety_merge_ms": 244.80,
    "post_main_ow_snap_dirty_ret_ms": 238.19,
    "post_del_full_ag2_dirty_ret_ms": 238.01,
    "post_256m_pw_merge_inspect_main_ms": 163.95,
    "second_256m_pw_ag1_ms": 128.19,
    "second_256m_pw_main_ms": 117.11,
    "post_256m_pw_main_inspect_main_ms": 110.12,
    "post_256m_pw_ag1_inspect_ag1_ms": 107.58,
    "post_256m_pw_main_quota_main_ms": 105.98,
    "post_256m_pw_ag1_quota_ag1_ms": 96.30,
    "post_del_full_ag2_inspect_s_base_ms": 82.41,
    "post_del_full_ag2_inspect_main_ms": 79.63,
    "post_del_safety_merge_inspect_main_ms": 78.59,
    "post_main_ow_del_snap_inspect_main_ms": 78.09,
    "post_main_ow_del_snap_inspect_s_base_ms": 75.98,
    "post_del_full_ag2_stats_ms": 72.63,
    "post_del_safety_merge_stats_ms": 72.43,
    "post_main_ow_del_snap_stats_ms": 72.11,
}

LABELS = {
    "post_256m_pw_import_delta3_branch_ms": "65k-ext post-256M-pw `rafs import --as-branch` (Tag 2)",
    "dirty_ret_del_safety_promote_ms": "65k-ext dirty `rafs snapshot retention` del safety-promote",
    "post_256m_pw_export_delta3_ms": "65k-ext post-256M-pw `rafs export --from s_base` (Tag 2)",
    "dirty_ret_del_safety_merge_ms": "65k-ext dirty `rafs snapshot retention` del safety-merge",
    "post_main_ow_snap_dirty_ret_ms": "65k-ext post-main-ow-snap dirty `rafs snapshot retention`",
    "post_del_full_ag2_dirty_ret_ms": "65k-ext post-del-FULL-ag2 dirty `rafs snapshot retention`",
    "post_256m_pw_merge_inspect_main_ms": "65k-ext post-256M-pw-merge `rafs branch inspect main`",
    "second_256m_pw_ag1_ms": "65k-ext 2nd 256M partial write `ag1` (WAL-on-WAL)",
    "second_256m_pw_main_ms": "65k-ext 2nd 256M partial write `main` (WAL-on-WAL)",
    "post_256m_pw_main_inspect_main_ms": "65k-ext post-256M-pw-main `rafs branch inspect main`",
    "post_256m_pw_ag1_inspect_ag1_ms": "65k-ext post-256M-pw `rafs branch inspect ag1`",
    "post_256m_pw_main_quota_main_ms": "65k-ext post-256M-pw-main `rafs quota show main`",
    "post_256m_pw_ag1_quota_ag1_ms": "65k-ext post-256M-pw `rafs quota show ag1`",
    "post_del_full_ag2_inspect_s_base_ms": "65k-ext post-del-FULL-ag2 `rafs snapshot inspect s_base`",
    "post_del_full_ag2_inspect_main_ms": "65k-ext post-del-FULL-ag2 `rafs branch inspect main`",
    "post_del_safety_merge_inspect_main_ms": "65k-ext post-del-safety-merge `rafs branch inspect main`",
    "post_main_ow_del_snap_inspect_main_ms": "65k-ext post-main-ow-del-snap `rafs branch inspect main`",
    "post_main_ow_del_snap_inspect_s_base_ms": "65k-ext post-main-ow-del-snap `rafs snapshot inspect s_base`",
    "post_del_full_ag2_stats_ms": "65k-ext post-del-FULL-ag2 `rafs stats`",
    "post_del_safety_merge_stats_ms": "65k-ext post-del-safety-merge `rafs stats`",
    "post_main_ow_del_snap_stats_ms": "65k-ext post-main-ow-del-snap `rafs stats`",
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


def build_unique_256m_seed(seed_dir, weight_mb=256, num_json=200):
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
                struct.pack_into("<QQ", chunk, off, idx, idx ^ 0xA5A55A5AF0F00F0F)
                struct.pack_into("<Q", chunk, off + 16, (idx * 2654435761) & 0xFFFFFFFFFFFFFFFF)
            f.write(memoryview(chunk)[: n * 4096])
            b += n
    for i in range(num_json):
        with open(os.path.join(seed_dir, "meta", f"cfg_{i:04d}.json"), "w") as f:
            json.dump({"id": i, "tag": f"item-{i:04d}", "pad": "x" * 128}, f)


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


def assert_true(cond, msg="assertion failed"):
    if not cond:
        raise AssertionError(msg)


def assert_parity(rafs_bin, vol, tmp, tag, branches=(), snaps=()):
    assert_true(run_rafs(rafs_bin, vol, ["fsck"])[1]["ok"] is True, f"{tag} fsck")
    st_d = run_rafs(rafs_bin, vol, ["stats"])[1]
    br_d = [(b, run_rafs(rafs_bin, vol, ["branch", "inspect", b])[1], run_rafs(rafs_bin, vol, ["quota", "show", b])[1]) for b in branches]
    sn_d = [(s, run_rafs(rafs_bin, vol, ["snapshot", "inspect", s])[1]) for s in snaps]
    gt = os.path.join(tmp, f"{tag}_gt.rafs")
    clone_file_fast(vol, gt)
    sn_list = run_rafs(gt, ["snapshot", "list"])[1] if False else run_rafs(rafs_bin, gt, ["snapshot", "list"])[1]
    for item in (sn_list if isinstance(sn_list, list) else sn_list.get("snapshots", [])):
        if isinstance(item, dict) and not item.get("pinned", False):
            run_rafs(rafs_bin, gt, ["snapshot", "pin", item["name"]])
    force_clean_ckpt(rafs_bin, gt)
    st_g = run_rafs(rafs_bin, gt, ["stats"])[1]
    assert_true(st_d["live_extents"] == st_g["live_extents"], f"{tag} live_extents")
    assert_true(st_d["live_extent_bytes"] == st_g["live_extent_bytes"], f"{tag} live_extent_bytes")
    for b, bd, qd in br_d:
        bg = run_rafs(rafs_bin, gt, ["branch", "inspect", b])[1]
        qg = run_rafs(rafs_bin, gt, ["quota", "show", b])[1]
        for k in ["inode_count", "logical_bytes", "shared_bytes", "exclusive_cow_bytes", "unique_extents"]:
            assert_true(bd[k] == bg[k], f"{tag} br({b}).{k}: {bd[k]} != {bg[k]}")
        for k in ["inode_count", "logical_bytes", "shared_bytes", "exclusive_cow_bytes"]:
            assert_true(qd[k] == qg[k], f"{tag} q({b}).{k}: {qd[k]} != {qg[k]}")
    for s, sd in sn_d:
        sg = run_rafs(rafs_bin, gt, ["snapshot", "inspect", s])[1]
        for k in ["file_blocks", "unique_extents", "logical_bytes", "exclusive_bytes"]:
            assert_true(sd[k] == sg[k], f"{tag} sn({s}).{k}: {sd[k]} != {sg[k]}")
    os.remove(gt)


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


def run_benchmark(rafs_bin, iters):
    tmp = tempfile.mkdtemp(prefix="rafs_r17_bench_")
    try:
        seed_dir = os.path.join(tmp, "seed")
        build_unique_256m_seed(seed_dir, weight_mb=256, num_json=200)
        base_vol = os.path.join(tmp, "base65k.rafs")
        run_rafs(rafs_bin, base_vol, ["mkfs", "--wal-mb", "32"])
        run_rafs(rafs_bin, base_vol, ["import-dir", "--branch", "main", "--src", seed_dir, "--prefix", "/"])
        run_rafs(rafs_bin, base_vol, ["snapshot", "create", "--branch", "main", "--pin", "s_base"])
        run_rafs(rafs_bin, base_vol, ["branch", "fork", "s_base", "ag1"])
        run_rafs(rafs_bin, base_vol, ["branch", "fork", "s_base", "ag2"])
        force_clean_ckpt(rafs_bin, base_vol)
        shutil.rmtree(seed_dir)

        p1 = os.path.join(tmp, "p1.bin"); open(p1, "wb").write(b"P1" * 2048)
        p2 = os.path.join(tmp, "p2.bin"); open(p2, "wb").write(b"P2" * 2048)
        f1 = os.path.join(tmp, "f1.bin"); open(f1, "wb").write(os.urandom(8192))
        ow = os.path.join(tmp, "ow.json")
        open(ow, "w").write(json.dumps({"id": 1, "tag": "overwritten-r17", "pad": "z" * 128}))

        res = {}

        # Group 22-1 & 22-2: 256 MiB WAL-on-WAL partial writes, inspect/quota/merge, and RAFSDELTA3 Tag 2
        v_pw1 = os.path.join(tmp, "v_pw1.rafs")
        clone_file_fast(base_vol, v_pw1)
        run_rafs(rafs_bin, v_pw1, ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", str(4096 * 10), "--input-file", p1])
        res["post_256m_pw_ag1_inspect_ag1_ms"], _ = median_ro(rafs_bin, v_pw1, ["branch", "inspect", "ag1"], iters)
        res["post_256m_pw_ag1_quota_ag1_ms"], _ = median_ro(rafs_bin, v_pw1, ["quota", "show", "ag1"], iters)
        assert_parity(rafs_bin, v_pw1, tmp, "pw1_ag1", branches=("ag1",), snaps=("s_base",))

        res["second_256m_pw_ag1_ms"] = bench_mut_copies(
            rafs_bin, v_pw1, tmp, "pw2_ag1",
            ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", str(4096 * 500), "--input-file", p2],
            iters, lambda vk, _: assert_parity(rafs_bin, vk, tmp, "pw2_ag1_p", branches=("ag1",)),
        )

        # Export Tag 2 delta3 + import --as-branch + 256 MiB SHA-256 verification
        arc = os.path.join(tmp, "ag1_pw.delta3")
        run_rafs(rafs_bin, v_pw1, ["export", "--ref", "ag1", "--from", "s_base", "--out", arc])
        exp_times = []
        for k in range(iters):
            ak = os.path.join(tmp, f"exp_{k}.delta3")
            dt, rep = run_rafs(rafs_bin, v_pw1, ["export", "--ref", "ag1", "--from", "s_base", "--out", ak])
            exp_times.append(dt)
            assert_true(rep["exported_extents"] == 1 and os.path.getsize(ak) < 8192, f"bad Tag 2 export: {rep}")
            os.remove(ak)
        res["post_256m_pw_export_delta3_ms"] = statistics.median(exp_times)

        src_sz, src_h = sha256_read(rafs_bin, v_pw1, "ag1", "/weights.bin")
        def verify_imp(vk, irep):
            assert_true(irep["imported_extents"] == 1, f"import {irep}")
            isz, ih = sha256_read(rafs_bin, vk, "imp_br", "/weights.bin")
            assert_true(isz == src_sz and ih == src_h, "256 MiB Tag 2 import SHA-256 mismatch")
            assert_parity(rafs_bin, vk, tmp, "imp_br_p", branches=("imp_br",), snaps=("s_base",))
        res["post_256m_pw_import_delta3_branch_ms"] = bench_mut_copies(
            rafs_bin, base_vol, tmp, "imp_d3",
            ["import", "--file", arc, "--name", "imp_br", "--as-branch"], iters, verify_imp,
        )
        os.remove(arc)

        # post-256M-pw-merge branch inspect main
        run_rafs(rafs_bin, v_pw1, ["merge", "ag1"])
        res["post_256m_pw_merge_inspect_main_ms"], _ = median_ro(rafs_bin, v_pw1, ["branch", "inspect", "main"], iters)
        assert_parity(rafs_bin, v_pw1, tmp, "pw_merge", branches=("main", "ag1"), snaps=("s_base",))
        os.remove(v_pw1)

        # 256M partial write on main
        v_pwm = os.path.join(tmp, "v_pwm.rafs")
        clone_file_fast(base_vol, v_pwm)
        run_rafs(rafs_bin, v_pwm, ["write", "--branch", "main", "--path", "/weights.bin", "--offset", str(4096 * 10), "--input-file", p1])
        res["post_256m_pw_main_inspect_main_ms"], _ = median_ro(rafs_bin, v_pwm, ["branch", "inspect", "main"], iters)
        res["post_256m_pw_main_quota_main_ms"], _ = median_ro(rafs_bin, v_pwm, ["quota", "show", "main"], iters)
        assert_parity(rafs_bin, v_pwm, tmp, "pwm", branches=("main",), snaps=("s_base",))
        res["second_256m_pw_main_ms"] = bench_mut_copies(
            rafs_bin, v_pwm, tmp, "pw2_m",
            ["write", "--branch", "main", "--path", "/weights.bin", "--offset", str(4096 * 500), "--input-file", p2],
            iters, lambda vk, _: assert_parity(rafs_bin, vk, tmp, "pw2_m_p", branches=("main",)),
        )
        os.remove(v_pwm)

        # Group 23-1: safety-promote, safety-merge, FULL ag2 deletion
        v_sp = os.path.join(tmp, "v_sp.rafs")
        clone_file_fast(base_vol, v_sp)
        run_rafs(rafs_bin, v_sp, ["write", "--branch", "ag1", "--path", "/p.bin", "--input-file", f1])
        sp_out = run_rafs(rafs_bin, v_sp, ["branch", "promote", "ag1"])[1]
        sp_sn = sp_out["safety_snapshot"] if isinstance(sp_out, dict) else sp_out
        run_rafs(rafs_bin, v_sp, ["snapshot", "unpin", sp_sn])
        res["dirty_ret_del_safety_promote_ms"] = bench_mut_copies(
            rafs_bin, v_sp, tmp, "ret_sp", ["snapshot", "retention", "--keep-last", "0"], iters,
            lambda vk, out: (assert_true(sp_sn in out["deleted_snapshots"], "sp del"), assert_parity(rafs_bin, vk, tmp, "sp_p", ("main", "ag1"), ("s_base",))),
        )
        os.remove(v_sp)

        v_sm = os.path.join(tmp, "v_sm.rafs")
        clone_file_fast(base_vol, v_sm)
        run_rafs(rafs_bin, v_sm, ["write", "--branch", "ag1", "--path", "/m.bin", "--input-file", f1])
        sm_sn = run_rafs(rafs_bin, v_sm, ["merge", "ag1"])[1]["safety_snapshot"]
        run_rafs(rafs_bin, v_sm, ["snapshot", "unpin", sm_sn])
        res["dirty_ret_del_safety_merge_ms"] = bench_mut_copies(
            rafs_bin, v_sm, tmp, "ret_sm", ["snapshot", "retention", "--keep-last", "0"], iters,
            lambda vk, out: (assert_true(sm_sn in out["deleted_snapshots"], "sm del"), assert_parity(rafs_bin, vk, tmp, "sm_p", ("main", "ag1"), ("s_base",))),
        )
        run_rafs(rafs_bin, v_sm, ["snapshot", "delete", sm_sn])
        res["post_del_safety_merge_inspect_main_ms"], _ = median_ro(rafs_bin, v_sm, ["branch", "inspect", "main"], iters)
        res["post_del_safety_merge_stats_ms"], _ = median_ro(rafs_bin, v_sm, ["stats"], iters)
        assert_parity(rafs_bin, v_sm, tmp, "sm_del", ("main", "ag1"), ("s_base",))
        os.remove(v_sm)

        v_f2 = os.path.join(tmp, "v_f2.rafs")
        clone_file_fast(base_vol, v_f2)
        run_rafs(rafs_bin, v_f2, ["write", "--branch", "ag1", "--path", "/a1.bin", "--input-file", f1])
        run_rafs(rafs_bin, v_f2, ["snapshot", "create", "--branch", "ag1", "s_tmp_ag1"])
        run_rafs(rafs_bin, v_f2, ["merge", "ag1", "--into", "ag2"])
        run_rafs(rafs_bin, v_f2, ["branch", "delete", "ag2"])
        res["post_del_full_ag2_inspect_s_base_ms"], _ = median_ro(rafs_bin, v_f2, ["snapshot", "inspect", "s_base"], iters)
        res["post_del_full_ag2_inspect_main_ms"], _ = median_ro(rafs_bin, v_f2, ["branch", "inspect", "main"], iters)
        res["post_del_full_ag2_stats_ms"], _ = median_ro(rafs_bin, v_f2, ["stats"], iters)
        assert_parity(rafs_bin, v_f2, tmp, "f2_p", ("main", "ag1"), ("s_base",))
        res["post_del_full_ag2_dirty_ret_ms"] = bench_mut_copies(
            rafs_bin, v_f2, tmp, "ret_f2", ["snapshot", "retention", "--keep-last", "0"], iters,
            lambda vk, out: (assert_true("s_tmp_ag1" in out["deleted_snapshots"], "f2 del"), assert_parity(rafs_bin, vk, tmp, "f2_ret_p", ("main", "ag1"), ("s_base",))),
        )
        os.remove(v_f2)

        # Group 23-2: main overwrite pre-ckpt -> snap -> retention delete -> inspect/stats
        v_ow = os.path.join(tmp, "v_ow.rafs")
        clone_file_fast(base_vol, v_ow)
        run_rafs(rafs_bin, v_ow, ["write", "--branch", "main", "--path", "/meta/cfg_0001.json", "--input-file", ow])
        run_rafs(rafs_bin, v_ow, ["snapshot", "create", "--branch", "main", "s_after_ow"])
        res["post_main_ow_snap_dirty_ret_ms"] = bench_mut_copies(
            rafs_bin, v_ow, tmp, "ret_ow", ["snapshot", "retention", "--keep-last", "0"], iters,
            lambda vk, out: (assert_true("s_after_ow" in out["deleted_snapshots"], "ow del"), assert_parity(rafs_bin, vk, tmp, "ow_ret_p", ("main", "ag1"), ("s_base",))),
        )
        run_rafs(rafs_bin, v_ow, ["snapshot", "delete", "s_after_ow"])
        res["post_main_ow_del_snap_inspect_main_ms"], _ = median_ro(rafs_bin, v_ow, ["branch", "inspect", "main"], iters)
        res["post_main_ow_del_snap_inspect_s_base_ms"], _ = median_ro(rafs_bin, v_ow, ["snapshot", "inspect", "s_base"], iters)
        res["post_main_ow_del_snap_stats_ms"], _ = median_ro(rafs_bin, v_ow, ["stats"], iters)
        assert_parity(rafs_bin, v_ow, tmp, "ow_del_p", ("main", "ag1"), ("s_base",))
        os.remove(v_ow)

        return res
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser(description="RAFS Round-17 65k-ext real-machine benchmark")
    ap.add_argument("--rafs-bin", default="/root/rafs/target/release/rafs")
    ap.add_argument("--iters", type=int, default=5)
    ap.add_argument("--json-out", default="")
    args = ap.parse_args()

    res = run_benchmark(args.rafs_bin, args.iters)
    print(f"Host: {platform.node()} ({platform.machine()}) | iters={args.iters}")
    print(f"{'Workload':62s} | {'R16 (ms)':>9s} | {'R17 (ms)':>9s} | {'Speedup':>8s}")
    print("-" * 98)
    speedups = []
    for k, base_ms in R16_BASELINES_65K.items():
        cur_ms = res[k]
        sp = base_ms / cur_ms
        speedups.append(sp)
        print(f"{LABELS[k]:62s} | {base_ms:9.2f} | {cur_ms:9.2f} | {sp:7.1f}x")
    print("-" * 98)
    print(f"Workloads: {len(speedups)}/21 | Min: {min(speedups):.1f}x | Median: {statistics.median(speedups):.1f}x | Max: {max(speedups):.1f}x")
    if args.json_out:
        with open(args.json_out, "w") as f:
            json.dump({"baselines": R16_BASELINES_65K, "results": res, "min_speedup": min(speedups), "median_speedup": statistics.median(speedups), "max_speedup": max(speedups)}, f, indent=2)


if __name__ == "__main__":
    main()

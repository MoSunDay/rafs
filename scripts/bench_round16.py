#!/usr/bin/env python3
"""RAFS Round-16 real-machine 65k-ext benchmark (pure functional, 0 classes)."""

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

R15_BASELINES_65K = {
    "post_snap_main_dirty_retention_ms": 256.78,
    "post_del_s_main_new_dirty_reap_ms": 239.48,
    "post_del_s_main_new_dirty_retention_ms": 234.69,
    "import_dir_overwrite_ag1_ms": 219.10,
    "import_dir_overwrite_main_ms": 211.48,
    "large_256m_partial_write_ag1_ms": 130.40,
    "large_256m_partial_write_main_ms": 127.80,
    "quota_merge_full_main_to_full_ag2_ms": 107.86,
    "quota_merge_full_main_to_ov_ag2_ms": 105.47,
    "post_snap_main_inspect_s_main_new_ms": 82.13,
    "post_snap_main_inspect_ckpt_snap_ms": 81.44,
    "post_del_s_main_new_inspect_ag1_ms": 81.18,
    "post_del_s_main_new_inspect_s_base_ms": 80.80,
    "post_fork_s_main_new_inspect_br_ms": 80.04,
    "post_del_s_main_new_inspect_main_ms": 76.99,
    "post_main_rollback_inspect_safety_ms": 74.39,
    "post_merge_inspect_safety_ms": 74.37,
    "post_fork_s_main_new_quota_br_ms": 74.16,
    "post_promote_inspect_safety_ms": 73.18,
    "post_del_s_main_new_stats_ms": 68.04,
}

LABELS = {
    "post_snap_main_dirty_retention_ms": "65k-ext post-snap-on-main dirty `rafs snapshot retention`",
    "post_del_s_main_new_dirty_reap_ms": "65k-ext post-delete-s_main_new dirty `rafs lease reap`",
    "post_del_s_main_new_dirty_retention_ms": "65k-ext post-delete-s_main_new dirty `rafs snapshot retention`",
    "import_dir_overwrite_ag1_ms": "65k-ext `rafs import-dir` overwrite existing `/meta/cfg_0001.json` (`ag1`)",
    "import_dir_overwrite_main_ms": "65k-ext `rafs import-dir` overwrite existing `/meta/cfg_0001.json` (`main`)",
    "large_256m_partial_write_ag1_ms": "65k-ext `rafs write` 4 KiB partial write to 256 MiB `/weights.bin` (`ag1`)",
    "large_256m_partial_write_main_ms": "65k-ext `rafs write` 4 KiB partial write to 256 MiB `/weights.bin` (`main`)",
    "quota_merge_full_main_to_full_ag2_ms": "65k-ext `rafs merge main --into ag2` (FULL->FULL) WITH `--max-bytes`",
    "quota_merge_full_main_to_ov_ag2_ms": "65k-ext `rafs merge main --into ag2` (FULL->overlay) WITH `--max-bytes`",
    "post_snap_main_inspect_s_main_new_ms": "65k-ext post-snap-on-main `rafs snapshot inspect s_main_new`",
    "post_snap_main_inspect_ckpt_snap_ms": "65k-ext post-snap-on-main `rafs snapshot inspect s_base`",
    "post_del_s_main_new_inspect_ag1_ms": "65k-ext post-delete-s_main_new `rafs branch inspect ag1`",
    "post_del_s_main_new_inspect_s_base_ms": "65k-ext post-delete-s_main_new `rafs snapshot inspect s_base`",
    "post_fork_s_main_new_inspect_br_ms": "65k-ext post-fork-from-s_main_new `rafs branch inspect br_from_m`",
    "post_del_s_main_new_inspect_main_ms": "65k-ext post-delete-s_main_new `rafs branch inspect main`",
    "post_main_rollback_inspect_safety_ms": "65k-ext post-main-rollback `rafs snapshot inspect safety-rollback-main`",
    "post_merge_inspect_safety_ms": "65k-ext post-merge `rafs snapshot inspect safety-merge-main`",
    "post_fork_s_main_new_quota_br_ms": "65k-ext post-fork-from-s_main_new `rafs quota show br_from_m`",
    "post_promote_inspect_safety_ms": "65k-ext post-promote `rafs snapshot inspect safety-promote-main`",
    "post_del_s_main_new_stats_ms": "65k-ext post-delete-s_main_new `rafs stats`",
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
    run_rafs(rafs_bin, vol, ["snapshot", "create", "--branch", "main", "_s_ckpt"])
    run_rafs(rafs_bin, vol, ["snapshot", "retention", "--keep-last", "0"])
    st = run_rafs(rafs_bin, vol, ["stats"])[1]
    assert st["recovery"]["replayed_wal_frames"] == 0, f"expected clean ckpt, got {st['recovery']}"


def clone_file_fast(src, dst):
    subprocess.run(["cp", "--reflink=auto", src, dst], check=True)
    with open(dst, "r+b") as f:
        os.fsync(f.fileno())


def assert_true(cond, msg="assertion failed"):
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


def assert_parity(rafs_bin, vol, tmp, tag, branches=(), snaps=()):
    assert_true(run_rafs(rafs_bin, vol, ["fsck"])[1]["ok"] is True, f"{tag} fsck")
    st_d = run_rafs(rafs_bin, vol, ["stats"])[1]
    br_d = [(b, run_rafs(rafs_bin, vol, ["branch", "inspect", b])[1], run_rafs(rafs_bin, vol, ["quota", "show", b])[1]) for b in branches]
    sn_d = [(s, run_rafs(rafs_bin, vol, ["snapshot", "inspect", s])[1]) for s in snaps]
    gt = os.path.join(tmp, f"{tag}_gt.rafs")
    clone_file_fast(vol, gt)
    sn_list = run_rafs(rafs_bin, gt, ["snapshot", "list"])[1]
    for item in (sn_list if isinstance(sn_list, list) else sn_list.get("snapshots", [])):
        nm = item["name"] if isinstance(item, dict) else item
        if isinstance(item, dict) and not item.get("pinned", False):
            run_rafs(rafs_bin, gt, ["snapshot", "pin", nm])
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
        for k in sd:
            if k not in ("pinned", "meta"):
                assert_true(sd[k] == sg[k], f"{tag} sn({s}).{k}: {sd[k]} != {sg[k]}")
    os.remove(gt)


def run_benchmark(rafs_bin, iters):
    tmp = tempfile.mkdtemp(prefix="rafs_r16_bench_")
    try:
        seed_dir = os.path.join(tmp, "seed")
        build_unique_256m_seed(seed_dir, weight_mb=256, num_json=200)
        base_vol = os.path.join(tmp, "base65k.rafs")
        run_rafs(rafs_bin, base_vol, ["mkfs", "--wal-mb", "32"])
        run_rafs(rafs_bin, base_vol, ["import-dir", "--branch", "main", "--src", seed_dir, "--prefix", "/"])
        run_rafs(rafs_bin, base_vol, ["snapshot", "create", "--branch", "main", "--pin", "s_base"])
        run_rafs(rafs_bin, base_vol, ["branch", "fork", "s_base", "ag1"])
        run_rafs(rafs_bin, base_vol, ["branch", "fork", "s_base", "ag2"])
        run_rafs(rafs_bin, base_vol, ["branch", "fork", "s_base", "ag_exp", "--ttl-secs", "1"])
        run_rafs(rafs_bin, base_vol, ["quota", "set", "ag2", "--max-bytes", "65536"])
        force_clean_ckpt(rafs_bin, base_vol)
        shutil.rmtree(seed_dir)

        f1 = os.path.join(tmp, "f1.bin"); open(f1, "wb").write(os.urandom(8192))
        f2 = os.path.join(tmp, "f2.bin"); open(f2, "wb").write(os.urandom(8192))
        f3 = os.path.join(tmp, "f3.bin"); open(f3, "wb").write(os.urandom(4096))
        f_over = os.path.join(tmp, "f_over.bin"); open(f_over, "wb").write(os.urandom(81920))
        imp_ow = os.path.join(tmp, "imp_ow")
        os.makedirs(os.path.join(imp_ow, "meta"), exist_ok=True)
        with open(os.path.join(imp_ow, "meta", "cfg_0001.json"), "w") as f:
            json.dump({"id": 1, "tag": "overwritten-r16", "pad": "y" * 128}, f)
        with open(os.path.join(imp_ow, "meta", "extra_r16.json"), "w") as f:
            json.dump({"extra": True}, f)

        results = {}

        # Group A & B (17-1 & 17-2): Post-ckpt full snapshots, safety snaps, forked branch & paired delete
        v_sn = os.path.join(tmp, "v_sn.rafs")
        clone_file_fast(base_vol, v_sn)
        run_rafs(rafs_bin, v_sn, ["write", "--branch", "main", "--path", "/m_post.bin", "--input-file", f1])
        run_rafs(rafs_bin, v_sn, ["write", "--branch", "ag1", "--path", "/a1_post.bin", "--input-file", f2])
        run_rafs(rafs_bin, v_sn, ["write", "--branch", "ag_exp", "--path", "/exp_post.bin", "--input-file", f3])
        run_rafs(rafs_bin, v_sn, ["snapshot", "create", "--branch", "main", "s_main_new"])
        results["post_snap_main_inspect_s_main_new_ms"], _ = median_ro(rafs_bin, v_sn, ["snapshot", "inspect", "s_main_new"], iters)
        results["post_snap_main_inspect_ckpt_snap_ms"], _ = median_ro(rafs_bin, v_sn, ["snapshot", "inspect", "s_base"], iters)
        assert_parity(rafs_bin, v_sn, tmp, "g_sn", branches=("main", "ag1"), snaps=("s_base", "s_main_new"))

        results["post_snap_main_dirty_retention_ms"] = bench_mut_copies(
            rafs_bin, v_sn, tmp, "sn_ret", ["snapshot", "retention", "--keep-last", "0"], iters,
            lambda _, out: assert_true("s_main_new" in out["deleted_snapshots"], "expected s_main_new deleted"),
        )

        # Fork from s_main_new
        v_fk = os.path.join(tmp, "v_fk.rafs")
        clone_file_fast(v_sn, v_fk)
        run_rafs(rafs_bin, v_fk, ["branch", "fork", "s_main_new", "br_from_m"])
        run_rafs(rafs_bin, v_fk, ["write", "--branch", "br_from_m", "--path", "/bfm.bin", "--input-file", f3])
        results["post_fork_s_main_new_inspect_br_ms"], _ = median_ro(rafs_bin, v_fk, ["branch", "inspect", "br_from_m"], iters)
        results["post_fork_s_main_new_quota_br_ms"], _ = median_ro(rafs_bin, v_fk, ["quota", "show", "br_from_m"], iters)
        assert_parity(rafs_bin, v_fk, tmp, "g_fk", branches=("br_from_m",), snaps=("s_main_new",))
        os.remove(v_fk)

        # Safety snapshots: main rollback, merge, promote
        for key, tag, cmd in [
            ("post_main_rollback_inspect_safety_ms", "s_rb", ["rollback", "--target", "s_base", "--branch", "main"]),
            ("post_merge_inspect_safety_ms", "s_mg", ["merge", "ag1"]),
            ("post_promote_inspect_safety_ms", "s_pr", ["branch", "promote", "ag1"]),
        ]:
            vc = os.path.join(tmp, f"{tag}.rafs")
            clone_file_fast(v_sn, vc)
            sname = run_rafs(rafs_bin, vc, cmd)[1]["safety_snapshot"]
            results[key], _ = median_ro(rafs_bin, vc, ["snapshot", "inspect", sname], iters)
            assert_parity(rafs_bin, vc, tmp, tag, snaps=(sname,))
            os.remove(vc)

        # Post-delete s_main_new paired cancellation (stats, inspect, dirty retention, dirty reap)
        v_del = os.path.join(tmp, "v_del.rafs")
        clone_file_fast(v_sn, v_del)
        run_rafs(rafs_bin, v_del, ["snapshot", "delete", "s_main_new"])
        results["post_del_s_main_new_stats_ms"], _ = median_ro(rafs_bin, v_del, ["stats"], iters)
        results["post_del_s_main_new_inspect_ag1_ms"], _ = median_ro(rafs_bin, v_del, ["branch", "inspect", "ag1"], iters)
        results["post_del_s_main_new_inspect_main_ms"], _ = median_ro(rafs_bin, v_del, ["branch", "inspect", "main"], iters)
        results["post_del_s_main_new_inspect_s_base_ms"], _ = median_ro(rafs_bin, v_del, ["snapshot", "inspect", "s_base"], iters)
        assert_parity(rafs_bin, v_del, tmp, "g_del", branches=("main", "ag1"), snaps=("s_base",))

        v_del_r = os.path.join(tmp, "v_del_r.rafs")
        clone_file_fast(v_del, v_del_r)
        run_rafs(rafs_bin, v_del_r, ["snapshot", "create", "--branch", "ag1", "s_ag1_tmp"])
        results["post_del_s_main_new_dirty_retention_ms"] = bench_mut_copies(
            rafs_bin, v_del_r, tmp, "del_ret", ["snapshot", "retention", "--keep-last", "0"], iters,
            lambda _, out: assert_true("s_ag1_tmp" in out["deleted_snapshots"], "expected s_ag1_tmp deleted"),
        )
        os.remove(v_del_r)

        time.sleep(1.1)
        results["post_del_s_main_new_dirty_reap_ms"] = bench_mut_copies(
            rafs_bin, v_del, tmp, "del_reap", ["lease", "reap"], iters,
            lambda _, out: assert_true("ag_exp" in out["reaped_branches"], "expected ag_exp reaped"),
        )
        os.remove(v_del)
        os.remove(v_sn)

        # Group C (18-1): import-dir overwrite & FULL-source quota merge (overlay + FULL target)
        results["import_dir_overwrite_ag1_ms"] = bench_mut_copies(
            rafs_bin, base_vol, tmp, "imp_ag1", ["import-dir", "--branch", "ag1", "--src", imp_ow, "--prefix", "/"], iters,
        )
        results["import_dir_overwrite_main_ms"] = bench_mut_copies(
            rafs_bin, base_vol, tmp, "imp_main", ["import-dir", "--branch", "main", "--src", imp_ow, "--prefix", "/"], iters,
        )

        v_qm = os.path.join(tmp, "v_qm.rafs")
        clone_file_fast(base_vol, v_qm)
        run_rafs(rafs_bin, v_qm, ["write", "--branch", "main", "--path", "/m_ok.bin", "--input-file", f1])
        results["quota_merge_full_main_to_ov_ag2_ms"] = bench_mut_copies(
            rafs_bin, v_qm, tmp, "qm_ov", ["merge", "main", "--into", "ag2"], iters,
            lambda vk, _: assert_parity(rafs_bin, vk, tmp, "qm_ov_p", branches=("ag2",)),
        )
        run_rafs(rafs_bin, v_qm, ["merge", "main", "--into", "ag2"])
        run_rafs(rafs_bin, v_qm, ["write", "--branch", "main", "--path", "/m_ok2.bin", "--input-file", f2])
        results["quota_merge_full_main_to_full_ag2_ms"] = bench_mut_copies(
            rafs_bin, v_qm, tmp, "qm_full", ["merge", "main", "--into", "ag2"], iters,
            lambda vk, _: assert_parity(rafs_bin, vk, tmp, "qm_full_p", branches=("ag2",)),
        )
        # Verify atomic QuotaExceeded rejection on FULL-source quota merge
        run_rafs(rafs_bin, v_qm, ["write", "--branch", "main", "--path", "/m_over.bin", "--input-file", f_over])
        run_rafs(rafs_bin, v_qm, ["merge", "main", "--into", "ag2"], expect_fail=True)
        assert_true(run_rafs(rafs_bin, v_qm, ["fsck"])[1]["ok"] is True, "qm_over fsck")
        os.remove(v_qm)

        # Group D (18-2): 256 MiB /weights.bin 4 KiB partial writes (RCH1 fast path)
        results["large_256m_partial_write_ag1_ms"] = bench_mut_copies(
            rafs_bin, base_vol, tmp, "pw_ag1",
            ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "4096", "--input-file", f3], iters,
        )
        results["large_256m_partial_write_main_ms"] = bench_mut_copies(
            rafs_bin, base_vol, tmp, "pw_main",
            ["write", "--branch", "main", "--path", "/weights.bin", "--offset", "4096", "--input-file", f3], iters,
        )

        return results
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def print_table(results):
    print(f"Host: {platform.node()} ({platform.machine()}, {os.cpu_count()} CPUs)")
    print(f"{'Workload':<76} | {'R15 ms':>8} | {'R16 ms':>8} | {'Speedup':>8}")
    print("-" * 110)
    speedups = []
    for k, base_ms in R15_BASELINES_65K.items():
        cur_ms = results[k]
        sp = base_ms / max(cur_ms, 0.001)
        speedups.append(sp)
        print(f"{LABELS[k]:<76} | {base_ms:8.2f} | {cur_ms:8.2f} | {sp:7.1f}x")
    print("-" * 110)
    print(f"Total workloads: {len(speedups)}, min={min(speedups):.1f}x, median={statistics.median(speedups):.1f}x, max={max(speedups):.1f}x")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rafs-bin", default="/root/rafs/target/release/rafs")
    ap.add_argument("--iters", type=int, default=5)
    ap.add_argument("--json-out", default="")
    args = ap.parse_args()
    results = run_benchmark(args.rafs_bin, args.iters)
    print_table(results)
    if args.json_out:
        with open(args.json_out, "w") as f:
            json.dump(results, f, indent=2)


if __name__ == "__main__":
    main()

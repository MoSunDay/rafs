#!/usr/bin/env python3
"""RAFS Round-19 65k-ext (256 MiB / 65,536 unique 4 KiB blocks) real-machine benchmark.
Pure functional (0 classes): validates Ov->Ov Tag 2 fast import, post-clone FULL retention,
post-promote / 2nd-merge safety-snap delete inspect/quota, compacted cross-slice Tag 2 export,
and --no-dedup / compacted zero-hydration diff with exact ground-truth parity, SHA-256, and fsck.
"""
import argparse, copy, hashlib, json, os, platform, shutil, statistics, subprocess, tempfile, time

R18_BASELINES_65K = {
    "E3_import_ov2ov_branch_ms": 539.03,
    "E4_import_ov2ov_snap_ms": 615.66,
    "HOP2_import_ov2ov_overwrite_ms": 539.03,
    "ND_import_ov2ov_nodedup_ms": 539.03,
    "B7_post_clone_ret_del_smc_ms": 255.60,
    "P2a_post_clone_merge_ret_del_safety_ms": 351.40,
    "P2b_post_clone_merge_ret_del_sm2_ms": 356.91,
    "P3b_post_promote_del_safety_inspect_main_ms": 161.10,
    "P3b_post_promote_del_safety_quota_main_ms": 130.99,
    "P3b_post_promote_del_safety_inspect_sbase_ms": 161.10,
    "P4b_2nd_merge_del_safeties_inspect_main_ms": 145.87,
    "P4b_2nd_merge_del_safeties_quota_main_ms": 130.99,
    "P8b_post_clone_compacted_export_ms": 242.63,
    "C1_compacted_256m_pw_export_ms": 197.69,
    "A7_nodedup_pw_diff_ms": 95.40,
    "A7b_nodedup_ckpt_changed_since_ms": 95.40,
    "C2_compacted_256m_pw_diff_ms": 43.16,
    "C3_compacted_nodedup_pw_diff_ms": 95.40,
}

LABELS = {
    "E3_import_ov2ov_branch_ms": "E3 import Ov->Ov Tag 2 --as-branch (65k ext)",
    "E4_import_ov2ov_snap_ms": "E4 import Ov->Ov Tag 2 snapshot (65k ext)",
    "HOP2_import_ov2ov_overwrite_ms": "HOP2 2-hop Ov->Ov overwrite blk0 + del interm",
    "ND_import_ov2ov_nodedup_ms": "ND --no-dedup Ov->Ov Tag 2 import (65k ext)",
    "B7_post_clone_ret_del_smc_ms": "B7 post-main-clone retention del WAL FULL s_mc",
    "P2a_post_clone_merge_ret_del_safety_ms": "P2a post-clone+merge retention del safety snap",
    "P2b_post_clone_merge_ret_del_sm2_ms": "P2b post-clone+merge retention del s_m2",
    "P3b_post_promote_del_safety_inspect_main_ms": "P3b post-promote del safety -> inspect main",
    "P3b_post_promote_del_safety_quota_main_ms": "P3b post-promote del safety -> quota main",
    "P3b_post_promote_del_safety_inspect_sbase_ms": "P3b post-promote del safety -> inspect s_base",
    "P4b_2nd_merge_del_safeties_inspect_main_ms": "P4b 2nd-merge del 2 safeties -> inspect main",
    "P4b_2nd_merge_del_safeties_quota_main_ms": "P4b 2nd-merge del 2 safeties -> quota main",
    "P8b_post_clone_compacted_export_ms": "P8b post-main-clone COMPACTED Tag 2 export",
    "C1_compacted_256m_pw_export_ms": "C1 compacted 256M pw Tag 2 export (4.6KB vs 2.88MB)",
    "A7_nodedup_pw_diff_ms": "A7 --no-dedup 256M pw zero-hydration diff",
    "A7b_nodedup_ckpt_changed_since_ms": "A7b --no-dedup checkpoint changed-since",
    "C2_compacted_256m_pw_diff_ms": "C2 compacted 256M pw cross-slice diff",
    "C3_compacted_nodedup_pw_diff_ms": "C3 compacted --no-dedup 256M cross-slice diff",
}


def assert_true(cond, msg):
    if not cond:
        raise AssertionError(msg)


def run_rafs(rafs_bin, vol, args):
    cmd = [rafs_bin, "--volume", vol, "--json"] + args
    t0 = time.perf_counter()
    p = subprocess.run(cmd, capture_output=True, text=True)
    dt = (time.perf_counter() - t0) * 1000.0
    if p.returncode != 0:
        raise RuntimeError(f"CMD FAILED: {cmd}\nstdout={p.stdout}\nstderr={p.stderr}")
    out = json.loads(p.stdout) if p.stdout.strip().startswith(("{", "[")) else p.stdout.strip()
    return dt, out


def sha256_read(rafs_bin, vol, ref_name, path):
    p = subprocess.run([rafs_bin, "--volume", vol, "read", "--ref", ref_name, "--path", path], capture_output=True, check=True)
    return hashlib.sha256(p.stdout).hexdigest()


def clone_file_fast(src, dst):
    subprocess.run(["cp", "--reflink=auto", src, dst], check=True)
    with open(dst, "r+b") as f:
        os.fsync(f.fileno())


def force_clean_ckpt(rafs_bin, vol):
    snaps = run_rafs(rafs_bin, vol, ["snapshot", "list"])[1]
    for s in snaps:
        if not s.get("pinned", False):
            run_rafs(rafs_bin, vol, ["snapshot", "pin", s["name"]])
    run_rafs(rafs_bin, vol, ["branch", "fork", "s_base", "_b_ckpt"])
    run_rafs(rafs_bin, vol, ["write", "--branch", "_b_ckpt", "--path", "/_ckpt_tmp", "--text", "__rafs_ckpt_1__"])
    fbig = vol + ".ckpt257k.tmp"; open(fbig, "wb").write(b"Z" * (256 * 1024 + 1))
    run_rafs(rafs_bin, vol, ["write", "--branch", "_b_ckpt", "--path", "/_ckpt_tmp", "--input-file", fbig]); os.remove(fbig)
    run_rafs(rafs_bin, vol, ["clone", "--branch", "_b_ckpt", "--src", "/_ckpt_tmp", "--dst", "/_ckpt_c"])
    run_rafs(rafs_bin, vol, ["branch", "delete", "_b_ckpt"])
    run_rafs(rafs_bin, vol, ["snapshot", "create", "--branch", "main", "_s_ckpt"])
    run_rafs(rafs_bin, vol, ["snapshot", "retention", "--keep-last", "0"])
    st = run_rafs(rafs_bin, vol, ["stats"])[1]
    assert_true(st["recovery"]["replayed_wal_frames"] == 0, f"expected 0 WAL frames: {st['recovery']}")


def strip_pinned(d):
    x = copy.deepcopy(d)
    if isinstance(x.get("meta"), dict):
        x["meta"].pop("pinned", None)
    return x


def check_parity_vs_compacted(rafs_bin, vol, tmp, tag, branches, snaps):
    assert_true(run_rafs(rafs_bin, vol, ["fsck"])[1]["ok"] is True, f"{tag} fsck")
    gt = os.path.join(tmp, f"gt_{tag}.rafs")
    clone_file_fast(vol, gt)
    force_clean_ckpt(rafs_bin, gt)
    for b in branches:
        assert_true(run_rafs(rafs_bin, vol, ["branch", "inspect", b])[1] == run_rafs(rafs_bin, gt, ["branch", "inspect", b])[1], f"{tag} bi({b})")
        assert_true(run_rafs(rafs_bin, vol, ["quota", "show", b])[1] == run_rafs(rafs_bin, gt, ["quota", "show", b])[1], f"{tag} q({b})")
    for s in snaps:
        assert_true(strip_pinned(run_rafs(rafs_bin, vol, ["snapshot", "inspect", s])[1]) == strip_pinned(run_rafs(rafs_bin, gt, ["snapshot", "inspect", s])[1]), f"{tag} si({s})")
    os.remove(gt)


def median_ro(rafs_bin, vol, args, iters):
    run_rafs(rafs_bin, vol, args)
    samples, last = [], None
    for _ in range(iters):
        dt, out = run_rafs(rafs_bin, vol, args)
        samples.append(dt)
        last = out
    return statistics.median(samples), last


def median_export(rafs_bin, vol, ref_name, from_ref, out_path, iters):
    samples, last = [], None
    for _ in range(iters):
        if os.path.exists(out_path):
            os.remove(out_path)
        dt, rep = run_rafs(rafs_bin, vol, ["export", "--ref", ref_name, "--from", from_ref, "--out", out_path])
        samples.append(dt)
        last = rep
    return statistics.median(samples), last, os.path.getsize(out_path)


def bench_mut_copies(rafs_bin, src_vol, tmp, tag, args, iters, verify_fn=None):
    samples = []
    for k in range(iters):
        vk = os.path.join(tmp, f"{tag}_{k}.rafs")
        clone_file_fast(src_vol, vk)
        run_rafs(rafs_bin, vk, ["stats"])
        dt, out = run_rafs(rafs_bin, vk, args)
        samples.append(dt)
        if k == 0 and verify_fn:
            verify_fn(vk, out)
        os.remove(vk)
    return statistics.median(samples)


def build_seed_256m(seed_dir):
    os.makedirs(os.path.join(seed_dir, "meta"))
    blk0_orig = bytearray(4096)
    blk0_orig[0:8] = (0).to_bytes(8, "little")
    blk0_orig[8:16] = (0 ^ 0xA5A55A5A12345678).to_bytes(8, "little")
    with open(os.path.join(seed_dir, "weights.bin"), "wb") as f:
        chunk = bytearray(4096 * 256)
        for g in range(256):
            b0 = g * 256
            for i in range(256):
                idx = b0 + i
                off = i * 4096
                chunk[off:off+8] = idx.to_bytes(8, "little")
                chunk[off+8:off+16] = (idx ^ 0xA5A55A5A12345678).to_bytes(8, "little")
            f.write(chunk)
    for i in range(20):
        open(os.path.join(seed_dir, "meta", f"cfg_{i:04d}.json"), "w").write(json.dumps({"i": i}))
    return bytes(blk0_orig)


def seed_65k_vol(rafs_bin, seed_dir, vol_path, no_dedup=False):
    run_rafs(rafs_bin, vol_path, ["mkfs", "--wal-mb", "32"] + (["--no-dedup"] if no_dedup else []))
    run_rafs(rafs_bin, vol_path, ["import-dir", "--branch", "main", "--src", seed_dir, "--prefix", "/"])
    run_rafs(rafs_bin, vol_path, ["snapshot", "create", "--branch", "main", "--pin", "s_base"])
    run_rafs(rafs_bin, vol_path, ["branch", "fork", "s_base", "ag1"])
    run_rafs(rafs_bin, vol_path, ["branch", "fork", "s_base", "ag2"])
    force_clean_ckpt(rafs_bin, vol_path)


def run_benchmark(rafs_bin, iters):
    tmp = tempfile.mkdtemp(prefix="rafs_r19_bench_")
    try:
        seed_dir = os.path.join(tmp, "seed")
        blk0_orig = build_seed_256m(seed_dir)
        base_vol = os.path.join(tmp, "base65k.rafs")
        nd_vol = os.path.join(tmp, "nd65k.rafs")
        seed_65k_vol(rafs_bin, seed_dir, base_vol, False)
        seed_65k_vol(rafs_bin, seed_dir, nd_vol, True)
        shutil.rmtree(seed_dir)

        p0_same = os.path.join(tmp, "p0_same.bin"); open(p0_same, "wb").write(blk0_orig)
        p1 = os.path.join(tmp, "p1.bin"); open(p1, "wb").write(b"R1" * 2048)
        p2 = os.path.join(tmp, "p2.bin"); open(p2, "wb").write(b"R2" * 2048)
        p3 = os.path.join(tmp, "p3.bin"); open(p3, "wb").write(b"R3" * 2048)
        res = {}

        # Group 32-1: Ov->Ov Tag 2 fast import (E3, E4, 2-hop overwrite, --no-dedup)
        v_ov = os.path.join(tmp, "ov_src.rafs")
        clone_file_fast(base_vol, v_ov)
        run_rafs(rafs_bin, v_ov, ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1])
        run_rafs(rafs_bin, v_ov, ["clone", "--branch", "ag1", "--src", "/weights.bin", "--dst", "/wc.bin"])
        a1 = os.path.join(tmp, "a1.delta3")
        run_rafs(rafs_bin, v_ov, ["export", "--ref", "ag1", "--from", "s_base", "--out", a1])
        run_rafs(rafs_bin, v_ov, ["import", "--file", a1, "--name", "s_c"])
        run_rafs(rafs_bin, v_ov, ["import", "--file", a1, "--name", "b_c", "--as-branch"])
        run_rafs(rafs_bin, v_ov, ["write", "--branch", "b_c", "--path", "/weights.bin", "--offset", "4096", "--input-file", p2])
        a2 = os.path.join(tmp, "a2.delta3")
        run_rafs(rafs_bin, v_ov, ["export", "--ref", "b_c", "--from", "s_c", "--out", a2])
        sha_bc = sha256_read(rafs_bin, v_ov, "b_c", "/weights.bin")

        res["E3_import_ov2ov_branch_ms"] = bench_mut_copies(
            rafs_bin, v_ov, tmp, "e3", ["import", "--file", a2, "--name", "b_ov", "--as-branch"], iters,
            lambda vk, _: (assert_true(sha256_read(rafs_bin, vk, "b_ov", "/weights.bin") == sha_bc, "E3 sha"),
                           check_parity_vs_compacted(rafs_bin, vk, tmp, "e3", ["main", "b_ov"], ["s_base", "s_c"])),
        )
        res["E4_import_ov2ov_snap_ms"] = bench_mut_copies(
            rafs_bin, v_ov, tmp, "e4", ["import", "--file", a2, "--name", "s_ov"], iters,
            lambda vk, _: (assert_true(sha256_read(rafs_bin, vk, "s_ov", "/weights.bin") == sha_bc, "E4 sha"),
                           assert_true(run_rafs(rafs_bin, vk, ["fsck"])[1]["ok"] is True, "E4 fsck")),
        )
        run_rafs(rafs_bin, v_ov, ["import", "--file", a2, "--name", "s_ov"])
        run_rafs(rafs_bin, v_ov, ["import", "--file", a2, "--name", "b_ov", "--as-branch"])
        run_rafs(rafs_bin, v_ov, ["write", "--branch", "b_ov", "--path", "/weights.bin", "--offset", "0", "--input-file", p3])
        a3 = os.path.join(tmp, "a3.delta3")
        run_rafs(rafs_bin, v_ov, ["export", "--ref", "b_ov", "--from", "s_ov", "--out", a3])
        sha_bov = sha256_read(rafs_bin, v_ov, "b_ov", "/weights.bin")
        res["HOP2_import_ov2ov_overwrite_ms"] = bench_mut_copies(
            rafs_bin, v_ov, tmp, "hop2", ["import", "--file", a3, "--name", "b_ov2", "--as-branch"], iters,
            lambda vk, _: (
                run_rafs(rafs_bin, vk, ["snapshot", "delete", "s_c"]),
                run_rafs(rafs_bin, vk, ["snapshot", "delete", "s_ov"]),
                assert_true(sha256_read(rafs_bin, vk, "b_ov2", "/weights.bin") == sha_bov, "HOP2 sha"),
                check_parity_vs_compacted(rafs_bin, vk, tmp, "hop2", ["main", "b_ov2"], ["s_base"]),
            ),
        )
        os.remove(v_ov)

        v_nd_ov = os.path.join(tmp, "nd_ov.rafs")
        clone_file_fast(nd_vol, v_nd_ov)
        run_rafs(rafs_bin, v_nd_ov, ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1])
        and1 = os.path.join(tmp, "and1.delta3")
        run_rafs(rafs_bin, v_nd_ov, ["export", "--ref", "ag1", "--from", "s_base", "--out", and1])
        run_rafs(rafs_bin, v_nd_ov, ["import", "--file", and1, "--name", "s_c"])
        run_rafs(rafs_bin, v_nd_ov, ["import", "--file", and1, "--name", "b_c", "--as-branch"])
        run_rafs(rafs_bin, v_nd_ov, ["write", "--branch", "b_c", "--path", "/weights.bin", "--offset", "4096", "--input-file", p2])
        and2 = os.path.join(tmp, "and2.delta3")
        run_rafs(rafs_bin, v_nd_ov, ["export", "--ref", "b_c", "--from", "s_c", "--out", and2])
        sha_nd = sha256_read(rafs_bin, v_nd_ov, "b_c", "/weights.bin")
        res["ND_import_ov2ov_nodedup_ms"] = bench_mut_copies(
            rafs_bin, v_nd_ov, tmp, "nd_e3", ["import", "--file", and2, "--name", "b_nd_ov", "--as-branch"], iters,
            lambda vk, _: (assert_true(sha256_read(rafs_bin, vk, "b_nd_ov", "/weights.bin") == sha_nd, "ND sha"),
                           assert_true(run_rafs(rafs_bin, vk, ["fsck"])[1]["ok"] is True, "ND fsck")),
        )
        os.remove(v_nd_ov)

        # Group 32-2: Post-clone FULL retention (B7, P2a, P2b) & promote/2nd-merge safety delete (P3b, P4b)
        v_b7 = os.path.join(tmp, "b7.rafs")
        clone_file_fast(base_vol, v_b7)
        run_rafs(rafs_bin, v_b7, ["clone", "--branch", "main", "--src", "/weights.bin", "--dst", "/mc.bin"])
        run_rafs(rafs_bin, v_b7, ["snapshot", "create", "--branch", "main", "s_mc"])
        run_rafs(rafs_bin, v_b7, ["snapshot", "create", "--branch", "main", "s_keep"])
        res["B7_post_clone_ret_del_smc_ms"] = bench_mut_copies(
            rafs_bin, v_b7, tmp, "b7", ["snapshot", "retention", "--keep-last", "1"], iters,
            lambda vk, out: (assert_true("s_mc" in out["deleted_snapshots"], "B7 del s_mc"),
                             check_parity_vs_compacted(rafs_bin, vk, tmp, "b7", ["main"], ["s_base", "s_keep"])),
        )
        os.remove(v_b7)

        v_p2 = os.path.join(tmp, "p2.rafs")
        clone_file_fast(base_vol, v_p2)
        run_rafs(rafs_bin, v_p2, ["clone", "--branch", "ag1", "--src", "/weights.bin", "--dst", "/wc.bin"])
        run_rafs(rafs_bin, v_p2, ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1])
        s_m1 = run_rafs(rafs_bin, v_p2, ["merge", "ag1"])[1]["safety_snapshot"]
        run_rafs(rafs_bin, v_p2, ["snapshot", "create", "--branch", "main", "s_m2"])
        run_rafs(rafs_bin, v_p2, ["branch", "delete", "ag1"])
        v_p2a = os.path.join(tmp, "p2a.rafs"); clone_file_fast(v_p2, v_p2a)
        run_rafs(rafs_bin, v_p2a, ["snapshot", "unpin", s_m1])
        res["P2a_post_clone_merge_ret_del_safety_ms"] = bench_mut_copies(
            rafs_bin, v_p2a, tmp, "p2a", ["snapshot", "retention", "--keep-last", "1"], iters,
            lambda vk, out: (assert_true(s_m1 in out["deleted_snapshots"], "P2a del safety"),
                             check_parity_vs_compacted(rafs_bin, vk, tmp, "p2a", ["main"], ["s_base", "s_m2"])),
        )
        run_rafs(rafs_bin, v_p2, ["snapshot", "create", "--branch", "main", "s_m3"])
        res["P2b_post_clone_merge_ret_del_sm2_ms"] = bench_mut_copies(
            rafs_bin, v_p2, tmp, "p2b", ["snapshot", "retention", "--keep-last", "1"], iters,
            lambda vk, out: (assert_true("s_m2" in out["deleted_snapshots"], "P2b del s_m2"),
                             check_parity_vs_compacted(rafs_bin, vk, tmp, "p2b", ["main"], ["s_base", s_m1, "s_m3"])),
        )
        os.remove(v_p2); os.remove(v_p2a)

        v_p3 = os.path.join(tmp, "p3b.rafs")
        clone_file_fast(base_vol, v_p3)
        run_rafs(rafs_bin, v_p3, ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1])
        sp3 = run_rafs(rafs_bin, v_p3, ["branch", "promote", "ag1"])[1]["safety_snapshot"]
        run_rafs(rafs_bin, v_p3, ["snapshot", "unpin", sp3])
        run_rafs(rafs_bin, v_p3, ["snapshot", "delete", sp3])
        res["P3b_post_promote_del_safety_inspect_main_ms"], _ = median_ro(rafs_bin, v_p3, ["branch", "inspect", "main"], iters)
        res["P3b_post_promote_del_safety_quota_main_ms"], _ = median_ro(rafs_bin, v_p3, ["quota", "show", "main"], iters)
        res["P3b_post_promote_del_safety_inspect_sbase_ms"], _ = median_ro(rafs_bin, v_p3, ["snapshot", "inspect", "s_base"], iters)
        check_parity_vs_compacted(rafs_bin, v_p3, tmp, "p3b", ["main", "ag1"], ["s_base"])
        os.remove(v_p3)

        v_p4 = os.path.join(tmp, "p4b.rafs")
        clone_file_fast(base_vol, v_p4)
        run_rafs(rafs_bin, v_p4, ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1])
        s4_1 = run_rafs(rafs_bin, v_p4, ["merge", "ag1"])[1]["safety_snapshot"]
        run_rafs(rafs_bin, v_p4, ["write", "--branch", "ag2", "--path", "/meta/cfg_0001.json", "--offset", "0", "--input-file", p2])
        s4_2 = run_rafs(rafs_bin, v_p4, ["merge", "ag2"])[1]["safety_snapshot"]
        for sn in (s4_1, s4_2):
            run_rafs(rafs_bin, v_p4, ["snapshot", "unpin", sn])
            run_rafs(rafs_bin, v_p4, ["snapshot", "delete", sn])
        res["P4b_2nd_merge_del_safeties_inspect_main_ms"], _ = median_ro(rafs_bin, v_p4, ["branch", "inspect", "main"], iters)
        res["P4b_2nd_merge_del_safeties_quota_main_ms"], _ = median_ro(rafs_bin, v_p4, ["quota", "show", "main"], iters)
        check_parity_vs_compacted(rafs_bin, v_p4, tmp, "p4b", ["main", "ag1", "ag2"], ["s_base"])
        os.remove(v_p4)

        # Group 33-1 + 33-2: Compacted cross-slice Tag 2 export (P8b, C1) & zero-hydration diff (A7, A7b, C2, C3)
        v_p8 = os.path.join(tmp, "p8b.rafs")
        clone_file_fast(base_vol, v_p8)
        run_rafs(rafs_bin, v_p8, ["clone", "--branch", "main", "--src", "/weights.bin", "--dst", "/w_clone.bin"])
        run_rafs(rafs_bin, v_p8, ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1])
        force_clean_ckpt(rafs_bin, v_p8)
        arc_p8 = os.path.join(tmp, "p8b.delta3")
        res["P8b_post_clone_compacted_export_ms"], rp8, sz_p8 = median_export(rafs_bin, v_p8, "main", "s_base", arc_p8, iters)
        assert_true(rp8["exported_extents"] == 0 and sz_p8 < 16384, f"P8b export: {rp8}, sz={sz_p8}")
        arc_c1 = os.path.join(tmp, "c1.delta3")
        res["C1_compacted_256m_pw_export_ms"], rc1, sz_c1 = median_export(rafs_bin, v_p8, "ag1", "s_base", arc_c1, iters)
        assert_true(rc1["exported_extents"] == 1 and sz_c1 < 16384, f"C1 export: {rc1}, sz={sz_c1}")
        res["C2_compacted_256m_pw_diff_ms"], dc2 = median_ro(rafs_bin, v_p8, ["diff", "s_base", "ag1"], iters)
        wc2 = [e for e in dc2["entries"] if e["path"] == "/weights.bin"][0]
        assert_true(wc2["changed_blocks"] == [0], f"C2 diff: {wc2}")
        v_dst = os.path.join(tmp, "dst.rafs"); clone_file_fast(base_vol, v_dst)
        run_rafs(rafs_bin, v_dst, ["import", "--file", arc_c1, "--name", "b_c1", "--as-branch"])
        assert_true(sha256_read(rafs_bin, v_p8, "ag1", "/weights.bin") == sha256_read(rafs_bin, v_dst, "b_c1", "/weights.bin"), "C1 sha")
        assert_true(run_rafs(rafs_bin, v_dst, ["fsck"])[1]["ok"] is True, "C1 dst fsck")
        os.remove(v_p8); os.remove(v_dst)

        v_a7 = os.path.join(tmp, "a7.rafs")
        clone_file_fast(nd_vol, v_a7)
        ck_id = run_rafs(rafs_bin, v_a7, ["checkpoint", "create", "--branch", "ag1", "--agent", "r19", "--task", "t1", "--step", "1", "--tool", "b", "--reason", "r"])[1]["id"]
        run_rafs(rafs_bin, v_a7, ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p0_same])
        run_rafs(rafs_bin, v_a7, ["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", str(3 * 4096), "--input-file", p2])
        res["A7_nodedup_pw_diff_ms"], da7 = median_ro(rafs_bin, v_a7, ["diff", "s_base", "ag1"], iters)
        res["A7b_nodedup_ckpt_changed_since_ms"], dck = median_ro(rafs_bin, v_a7, ["checkpoint", "changed-since", "--branch", "ag1", ck_id], iters)
        wa7 = [e for e in da7["entries"] if e["path"] == "/weights.bin"][0]
        assert_true(wa7["changed_blocks"] == [3] and dck["entries"] == da7["entries"], f"A7 R18-BUG-06 diff: {wa7}")
        force_clean_ckpt(rafs_bin, v_a7)
        res["C3_compacted_nodedup_pw_diff_ms"], dc3 = median_ro(rafs_bin, v_a7, ["diff", "s_base", "ag1"], iters)
        assert_true(dc3["entries"] == da7["entries"] and run_rafs(rafs_bin, v_a7, ["fsck"])[1]["ok"] is True, "C3 parity")
        os.remove(v_a7)
        return res
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser(description="RAFS Round-19 65k-ext real-machine benchmark")
    ap.add_argument("--rafs-bin", default="/root/rafs/target/release/rafs")
    ap.add_argument("--iters", type=int, default=5)
    ap.add_argument("--json-out", default="")
    args = ap.parse_args()

    res = run_benchmark(args.rafs_bin, args.iters)
    print(f"Host: {platform.node()} ({platform.machine()}) | iters={args.iters}")
    print(f"{'Workload':58s} | {'R18 (ms)':>9s} | {'R19 (ms)':>9s} | {'Speedup':>8s}")
    print("-" * 94)
    speedups = []
    for k, base_ms in R18_BASELINES_65K.items():
        cur_ms = res[k]
        sp = base_ms / cur_ms
        speedups.append(sp)
        print(f"{LABELS[k]:58s} | {base_ms:9.2f} | {cur_ms:9.2f} | {sp:7.1f}x")
    print("-" * 94)
    med = statistics.median(speedups)
    print(f"Workloads: {len(speedups)}/18 | Min: {min(speedups):.1f}x | Median: {med:.1f}x | Max: {max(speedups):.1f}x")
    assert_true(med >= 20.0, f"median speedup {med:.1f}x < 20.0x")
    if args.json_out:
        with open(args.json_out, "w") as f:
            json.dump({"baselines": R18_BASELINES_65K, "results": res, "min_speedup": min(speedups), "median_speedup": med, "max_speedup": max(speedups)}, f, indent=2)


if __name__ == "__main__":
    main()

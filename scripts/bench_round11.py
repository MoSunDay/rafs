#!/usr/bin/env python3
"""RAFS Round-11 real-machine benchmark suite (pure functional, zero classes)."""

import argparse
import ast
import json
import os
import platform
import shutil
import struct
import subprocess
import tempfile
import time
from pathlib import Path

R10_BASELINES_65K = {
    "retention_idle_ms": 181.87,
    "retention_del1_empty_overlay_ms": 190.40,
    "branch_fork_from_branch_ms": 156.76,
    "branch_fork_from_branch_autobase_ms": 156.76,
    "active_wal_branch_fork_ms": 99.55,
    "active_wal_branch_fork_from_branch_ms": 104.65,
    "active_wal_branch_delete_ms": 94.95,
    "active_wal_lease_set_ms": 90.74,
    "active_wal_lease_renew_ms": 92.63,
    "active_wal_quota_set_ms": 87.37,
    "active_wal_snap_pin_ms": 90.61,
    "write_4k_dedup_miss_ms": 94.95,
    "write_4k_dedup_hit_ms": 86.23,
    "write_overwrite_small_file_ms": 93.11,
    "export_incremental_65k_ms": 118.77,
}


def run_rafs(rafs_bin, vol, args):
    t0 = time.perf_counter()
    proc = subprocess.run(
        [rafs_bin, "-v", vol, "--json", *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    dt_ms = (time.perf_counter() - t0) * 1000.0
    if proc.returncode != 0:
        raise RuntimeError(f"rafs failed {args}: {proc.stderr}\n{proc.stdout}")
    return dt_ms, json.loads(proc.stdout)


def median_ms(fn, n):
    vals = [fn(i) for i in range(n)]
    ordered = sorted(vals)
    return round(ordered[len(ordered) // 2], 2), [round(v, 2) for v in vals]


def build_stage_65k(stage_dir):
    os.makedirs(stage_dir, exist_ok=True)
    wpath = os.path.join(stage_dir, "weights.bin")
    with open(wpath, "wb") as f:
        for m in range(256):
            buf = bytearray(256 * 4096)
            for b in range(256):
                idx = m * 256 + b
                struct.pack_into("<QQ", buf, b * 4096, idx, idx ^ 0xA5A55A5A12345678)
            f.write(buf)
    for i in range(200):
        with open(os.path.join(stage_dir, f"cfg_{i:03d}.json"), "w", encoding="utf-8") as f:
            f.write(json.dumps({"id": i, "val": f"item-{i}"}))


def assert_fsck(rafs_bin, vol):
    _, rep = run_rafs(rafs_bin, vol, ["fsck"])
    if not rep.get("ok"):
        raise RuntimeError(f"fsck failed on {vol}: {rep}")


def bench_retention_and_b2b(rafs_bin, tmp_dir, stage_dir):
    vol = os.path.join(tmp_dir, "vol65k_ret.rafs")
    run_rafs(rafs_bin, vol, ["mkfs"])
    run_rafs(rafs_bin, vol, ["import-dir", "--src", stage_dir, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, vol, ["snapshot", "create", "base", "--branch", "main"])
    run_rafs(rafs_bin, vol, ["branch", "fork", "base", "ag1"])
    for k in range(5):
        run_rafs(rafs_bin, vol, ["snapshot", "create", f"ov_{k}", "--branch", "ag1"])

    ret_idle, _ = median_ms(lambda _: run_rafs(rafs_bin, vol, ["snapshot", "retention", "--keep-last", "20"])[0], 5)

    del_vals = []
    for keep in (4, 3, 2, 1):
        dt, out = run_rafs(rafs_bin, vol, ["snapshot", "retention", "--keep-last", str(keep)])
        if len(out["deleted_snapshots"]) != 1:
            raise RuntimeError(f"expected 1 deleted snap, got {out}")
        del_vals.append(dt)
    ret_del1 = round(sorted(del_vals)[len(del_vals) // 2], 2)

    b2b_reuse, _ = median_ms(lambda i: run_rafs(rafs_bin, vol, ["branch", "fork", "main", f"b2b_{i}"])[0], 5)
    assert_fsck(rafs_bin, vol)

    vol_fresh = os.path.join(tmp_dir, "vol65k_fresh.rafs")
    run_rafs(rafs_bin, vol_fresh, ["mkfs"])
    run_rafs(rafs_bin, vol_fresh, ["import-dir", "--src", stage_dir, "--branch", "main", "--prefix", "/"])
    b2b_auto, out_auto = run_rafs(rafs_bin, vol_fresh, ["branch", "fork", "main", "first_b2b"])
    if out_auto.get("parent_branch") != "main":
        raise RuntimeError(f"unexpected auto-base fork: {out_auto}")
    b2b_batch, out_batch = run_rafs(
        rafs_bin, vol_fresh, ["branch", "fork-batch", "first_b2b", "--prefix", "w", "--count", "8"]
    )
    if out_batch.get("count") != 8:
        raise RuntimeError(f"unexpected batch fork: {out_batch}")
    assert_fsck(rafs_bin, vol_fresh)

    return {
        "retention_idle_ms": ret_idle,
        "retention_del1_empty_overlay_ms": ret_del1,
        "branch_fork_from_branch_ms": b2b_reuse,
        "branch_fork_from_branch_autobase_ms": round(b2b_auto, 2),
        "branch_fork_batch_from_branch_ms": round(b2b_batch, 2),
    }


def bench_active_wal_ctrl(rafs_bin, tmp_dir, stage_dir):
    vol = os.path.join(tmp_dir, "vol65k_active_wal.rafs")
    run_rafs(rafs_bin, vol, ["mkfs"])
    run_rafs(rafs_bin, vol, ["import-dir", "--src", stage_dir, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, vol, ["snapshot", "create", "base", "--branch", "main"])
    run_rafs(rafs_bin, vol, ["branch", "fork", "base", "ag_dirty"])
    for k in range(5):
        run_rafs(rafs_bin, vol, ["branch", "fork", "base", f"del_t_{k}"])
    run_rafs(rafs_bin, vol, ["write", "--branch", "ag_dirty", "--path", "/dirty.txt", "--text", "active-wal-r11"])

    aw_fork, _ = median_ms(lambda i: run_rafs(rafs_bin, vol, ["branch", "fork", "base", f"aw_f_{i}"])[0], 5)
    aw_b2b, _ = median_ms(lambda i: run_rafs(rafs_bin, vol, ["branch", "fork", "main", f"aw_m_{i}"])[0], 5)
    aw_del, _ = median_ms(lambda i: run_rafs(rafs_bin, vol, ["branch", "delete", f"del_t_{i}"])[0], 5)
    aw_lset, _ = median_ms(
        lambda i: run_rafs(rafs_bin, vol, ["lease", "set", "ag_dirty", "--ttl-secs", str(100 + i), "--owner", "bot"])[0],
        5,
    )
    aw_lren, _ = median_ms(
        lambda i: run_rafs(rafs_bin, vol, ["lease", "renew", "ag_dirty", "--ttl-secs", str(200 + i)])[0], 5
    )
    aw_qset, _ = median_ms(
        lambda i: run_rafs(rafs_bin, vol, ["quota", "set", "ag_dirty", "--max-inodes", str(5000 + i)])[0], 5
    )
    aw_pin, _ = median_ms(
        lambda i: run_rafs(rafs_bin, vol, ["snapshot", "pin" if i % 2 == 0 else "unpin", "base"])[0], 5
    )
    assert_fsck(rafs_bin, vol)
    return {
        "active_wal_branch_fork_ms": aw_fork,
        "active_wal_branch_fork_from_branch_ms": aw_b2b,
        "active_wal_branch_delete_ms": aw_del,
        "active_wal_lease_set_ms": aw_lset,
        "active_wal_lease_renew_ms": aw_lren,
        "active_wal_quota_set_ms": aw_qset,
        "active_wal_snap_pin_ms": aw_pin,
    }


def bench_dedup_write_and_export(rafs_bin, tmp_dir, stage_dir):
    vol = os.path.join(tmp_dir, "vol65k_dedup_w.rafs")
    run_rafs(rafs_bin, vol, ["mkfs"])
    run_rafs(rafs_bin, vol, ["import-dir", "--src", stage_dir, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, vol, ["snapshot", "create", "base", "--branch", "main"])
    run_rafs(rafs_bin, vol, ["branch", "fork", "base", "ag1"])

    miss_paths = []
    for k in range(5):
        p = os.path.join(tmp_dir, f"miss_{k}.bin")
        Path(p).write_bytes(bytes([0xD0 + k]) * 4096)
        miss_paths.append(p)

    hit_path = os.path.join(tmp_dir, "hit_blk.bin")
    with open(os.path.join(stage_dir, "weights.bin"), "rb") as f:
        f.seek(1000 * 4096)
        Path(hit_path).write_bytes(f.read(4096))

    def do_miss(i):
        dt, out = run_rafs(rafs_bin, vol, ["write", "--branch", "ag1", "--path", f"/miss_{i}.bin", "--input-file", miss_paths[i]])
        if out["dedup_hits"] != 0:
            raise RuntimeError(f"expected miss, got {out}")
        return dt

    def do_hit(i):
        dt, out = run_rafs(rafs_bin, vol, ["write", "--branch", "ag1", "--path", f"/hit_{i}.bin", "--input-file", hit_path])
        if out["dedup_hits"] != 1:
            raise RuntimeError(f"expected dedup hit, got {out}")
        return dt

    def do_ov(i):
        dt, _ = run_rafs(
            rafs_bin, vol, ["write", "--branch", "ag1", "--path", "/cfg_001.json", "--text", json.dumps({"id": 1, "val": f"upd-{i}"})]
        )
        return dt

    w_miss, _ = median_ms(do_miss, 5)
    w_hit, _ = median_ms(do_hit, 5)
    w_ov, _ = median_ms(do_ov, 5)
    _, st = run_rafs(rafs_bin, vol, ["stats"])
    if st.get("dedup_hits", 0) < 5:
        raise RuntimeError(f"dedup_hits mismatch: {st}")
    assert_fsck(rafs_bin, vol)

    vol_exp = os.path.join(tmp_dir, "vol65k_exp.rafs")
    run_rafs(rafs_bin, vol_exp, ["mkfs"])
    run_rafs(rafs_bin, vol_exp, ["import-dir", "--src", stage_dir, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, vol_exp, ["snapshot", "create", "base", "--branch", "main"])
    run_rafs(rafs_bin, vol_exp, ["branch", "fork", "base", "ag2"])
    run_rafs(rafs_bin, vol_exp, ["write", "--branch", "ag2", "--path", "/note.txt", "--text", "hello-r11-rafsdelta3!"])

    exp_vals = []
    last_rep = None
    last_out = None
    for k in range(5):
        out_p = os.path.join(tmp_dir, f"inc_{k}.delta")
        dt, rep = run_rafs(rafs_bin, vol_exp, ["export", "--ref", "ag2", "--from", "base", "--out", out_p])
        if not rep.get("is_incremental") or rep.get("exported_extents") != 1:
            raise RuntimeError(f"unexpected export rep: {rep}")
        exp_vals.append(dt)
        last_rep = rep
        last_out = out_p
    exp_med = round(sorted(exp_vals)[len(exp_vals) // 2], 2)
    if Path(last_out).read_bytes()[:10] != b"RAFSDELTA3":
        raise RuntimeError("expected RAFSDELTA3 archive header")

    vol_dst = os.path.join(tmp_dir, "vol65k_imp_dst.rafs")
    shutil.copy2(vol_exp, vol_dst)
    run_rafs(rafs_bin, vol_dst, ["branch", "delete", "ag2"])
    imp_ms, imp_rep = run_rafs(rafs_bin, vol_dst, ["import", "--file", last_out, "--name", "ag2_imp", "--as-branch"])
    if not imp_rep.get("is_incremental"):
        raise RuntimeError(f"unexpected import rep: {imp_rep}")
    assert_fsck(rafs_bin, vol_exp)
    assert_fsck(rafs_bin, vol_dst)

    return {
        "write_4k_dedup_miss_ms": w_miss,
        "write_4k_dedup_hit_ms": w_hit,
        "write_overwrite_small_file_ms": w_ov,
        "export_incremental_65k_ms": exp_med,
        "export_archive_bytes": last_rep["archive_bytes"],
        "export_archive_reduction_vs_v2": round(2921181 / last_rep["archive_bytes"], 1),
        "export_import_roundtrip_ms": round(imp_ms, 2),
    }


def render_markdown(report):
    rows = [
        ("65k-ext `rafs snapshot retention` (idle / 0 deleted)", "retention_idle_ms"),
        ("65k-ext `rafs snapshot retention` (delete 1 empty-overlay snap)", "retention_del1_empty_overlay_ms"),
        ("65k-ext `rafs branch fork main <NEW>` (reuse base snap)", "branch_fork_from_branch_ms"),
        ("65k-ext `rafs branch fork main <NEW>` (fresh 2-frame auto-base)", "branch_fork_from_branch_autobase_ms"),
        ("65k-ext active-WAL `rafs branch fork <BRANCH>`", "active_wal_branch_fork_from_branch_ms"),
        ("65k-ext active-WAL `rafs branch delete`", "active_wal_branch_delete_ms"),
        ("65k-ext active-WAL `rafs lease renew`", "active_wal_lease_renew_ms"),
        ("65k-ext active-WAL `rafs lease set`", "active_wal_lease_set_ms"),
        ("65k-ext active-WAL `rafs branch fork <SNAP>`", "active_wal_branch_fork_ms"),
        ("65k-ext active-WAL `rafs snapshot pin/unpin`", "active_wal_snap_pin_ms"),
        ("65k-ext active-WAL `rafs quota set`", "active_wal_quota_set_ms"),
        ("65k-ext `rafs export --from base` (`RAFSDELTA3` incremental)", "export_incremental_65k_ms"),
        ("65k-ext `--dedup` `rafs write` overwrite small `/cfg_001.json`", "write_overwrite_small_file_ms"),
        ("65k-ext `--dedup` `rafs write` (4 KiB dedup-hit)", "write_4k_dedup_hit_ms"),
        ("65k-ext `--dedup` `rafs write` (4 KiB dedup-miss)", "write_4k_dedup_miss_ms"),
    ]
    lines = [
        "# RAFS Round-11 Real-Machine Benchmark Report",
        "",
        f"- Host: `{report['host']}` (`{report['kernel']}`)",
        f"- Binary: `{report['rafs_bin']}`",
        "- All 6 benchmark volumes `rafs fsck`: **`ok=true`**",
        "",
        "| Round-11 基准场景 (65k-ext 256 MiB 唯一块卷) | Round-10 基线 | Round-11 实测 | 提升倍数 |",
        "| --- | ---: | ---: | ---: |",
    ]
    m = report["metrics"]
    sp = report["speedups_vs_r10"]
    for label, key in rows:
        lines.append(f"| {label} | {R10_BASELINES_65K[key]:.2f} ms | **{m[key]:.2f} ms** | **{sp[key]:.2f}x** |")
    lines.append("")
    lines.append(
        f"- `RAFSDELTA3` 增量归档体积：`{m['export_archive_bytes']}` B（相对 `RAFSDELTA2` 2,921,181 B 缩减 **{m['export_archive_reduction_vs_v2']:.1f}x**），目标 65k 卷实机 `import` 回放 `{m['export_import_roundtrip_ms']:.2f} ms` 且 `fsck ok=true`；分支到分支 `fork-batch`（8 分支自动建 base）：`{m['branch_fork_batch_from_branch_ms']:.2f} ms`。"
    )
    return "\n".join(lines) + "\n"


def verify_zero_classes(script_path):
    tree = ast.parse(Path(script_path).read_text(encoding="utf-8"))
    classes = [n.name for n in ast.walk(tree) if isinstance(n, ast.ClassDef)]
    if classes:
        raise RuntimeError(f"forbidden classes found: {classes}")


def main():
    verify_zero_classes(__file__)
    ap = argparse.ArgumentParser(description="RAFS Round-11 real-machine benchmark suite")
    ap.add_argument("--rafs-bin", default="/usr/local/bin/rafs")
    ap.add_argument("--json-out", default="/tmp/rafs_round11_bench.json")
    ap.add_argument("--md-out", default="/tmp/rafs_round11_bench.md")
    args = ap.parse_args()

    tmp_dir = tempfile.mkdtemp(prefix="rafs_bench_r11_")
    try:
        stage_dir = os.path.join(tmp_dir, "stage65k")
        build_stage_65k(stage_dir)
        m1 = bench_retention_and_b2b(args.rafs_bin, tmp_dir, stage_dir)
        m2 = bench_active_wal_ctrl(args.rafs_bin, tmp_dir, stage_dir)
        m3 = bench_dedup_write_and_export(args.rafs_bin, tmp_dir, stage_dir)
        metrics = {**m1, **m2, **m3}
        speedups = {k: round(R10_BASELINES_65K[k] / metrics[k], 2) for k in R10_BASELINES_65K}
        report = {
            "round": 11,
            "host": platform.node(),
            "kernel": platform.release(),
            "rafs_bin": args.rafs_bin,
            "r10_baselines": R10_BASELINES_65K,
            "metrics": metrics,
            "speedups_vs_r10": speedups,
            "all_fsck_ok": True,
        }
        Path(args.json_out).write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        md = render_markdown(report)
        Path(args.md_out).write_text(md, encoding="utf-8")
        print(md)
        print(json.dumps(report, indent=2, ensure_ascii=False))
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


if __name__ == "__main__":
    main()

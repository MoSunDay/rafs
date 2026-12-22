#!/usr/bin/env python3
"""RAFS Round-10 real-machine benchmark suite (pure functional, zero classes)."""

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

R9_BASELINES_65K = {
    "clone_256m_ms": 248.66,
    "clone_small_ms": 172.23,
    "branch_promote_ms": 234.84,
    "merge_clean_ms": 262.30,
    "lease_reap_idle_ms": 182.82,
    "lease_reap_1exp_ms": 261.89,
    "quota_show_overlay_ms": 192.16,
    "quota_show_main_ms": 160.01,
    "branch_inspect_overlay_ms": 166.93,
    "snapshot_inspect_base_ms": 166.43,
    "write_4k_nodedup_ms": 90.51,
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


def bench_cow_and_gov_65k(rafs_bin, tmp_dir, stage_dir):
    vol = os.path.join(tmp_dir, "vol65k_dedup.rafs")
    run_rafs(rafs_bin, vol, ["mkfs"])
    run_rafs(rafs_bin, vol, ["import-dir", "--src", stage_dir, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, vol, ["snapshot", "create", "base", "--branch", "main"])
    run_rafs(rafs_bin, vol, ["branch", "fork", "base", "ag1"])
    run_rafs(rafs_bin, vol, ["branch", "fork", "base", "ag2"])
    run_rafs(rafs_bin, vol, ["write", "--branch", "ag2", "--path", "/note.txt", "--text", "hello-r10"])

    vol_ckpt = os.path.join(tmp_dir, "vol65k_ckpt.rafs")
    run_rafs(rafs_bin, vol_ckpt, ["mkfs"])
    run_rafs(rafs_bin, vol_ckpt, ["import-dir", "--src", stage_dir, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, vol_ckpt, ["snapshot", "create", "base", "--branch", "main"])
    run_rafs(rafs_bin, vol_ckpt, ["branch", "fork", "base", "ag1"])
    tiny = os.path.join(tmp_dir, "tiny_stamp")
    os.makedirs(tiny, exist_ok=True)
    with open(os.path.join(tiny, "stamp.txt"), "w", encoding="utf-8") as f:
        f.write("r10")
    run_rafs(rafs_bin, vol_ckpt, ["import-dir", "--src", tiny, "--branch", "main", "--prefix", "/stamp"])

    q_main, _ = median_ms(lambda _: run_rafs(rafs_bin, vol_ckpt, ["quota", "show", "main"])[0], 5)
    s_base, _ = median_ms(lambda _: run_rafs(rafs_bin, vol_ckpt, ["snapshot", "inspect", "base"])[0], 5)

    q_ov, _ = median_ms(lambda _: run_rafs(rafs_bin, vol, ["quota", "show", "ag1"])[0], 5)
    b_ov, _ = median_ms(lambda _: run_rafs(rafs_bin, vol, ["branch", "inspect", "ag1"])[0], 5)
    reap_idle, _ = median_ms(lambda _: run_rafs(rafs_bin, vol, ["lease", "reap"])[0], 5)

    run_rafs(rafs_bin, vol, ["branch", "fork", "base", "exp1"])
    run_rafs(rafs_bin, vol, ["lease", "set", "exp1", "--ttl-secs", "1"])
    time.sleep(1.1)
    reap_1exp_ms, reap_out = run_rafs(rafs_bin, vol, ["lease", "reap"])
    assert reap_out["reaped_branches"] == ["exp1"], reap_out

    c256, _ = median_ms(
        lambda i: run_rafs(rafs_bin, vol, ["clone", "--branch", "ag1", "--src", "/weights.bin", "--dst", f"/w_clone_{i}.bin"])[0],
        5,
    )
    csm, _ = median_ms(
        lambda i: run_rafs(rafs_bin, vol, ["clone", "--branch", "ag1", "--src", "/cfg_001.json", "--dst", f"/c_clone_{i}.json"])[0],
        5,
    )

    vol_pm = os.path.join(tmp_dir, "vol65k_pm.rafs")
    shutil.copy2(vol_ckpt, vol_pm)
    run_rafs(rafs_bin, vol_pm, ["branch", "fork", "base", "ag_prom"])
    run_rafs(rafs_bin, vol_pm, ["write", "--branch", "ag_prom", "--path", "/prom.txt", "--text", "ok"])
    prom, _ = median_ms(lambda _: run_rafs(rafs_bin, vol_pm, ["branch", "promote", "ag_prom", "--into", "main"])[0], 5)

    vol_mrg = os.path.join(tmp_dir, "vol65k_mrg.rafs")
    shutil.copy2(vol_ckpt, vol_mrg)
    mrg_runs = []
    for i in range(5):
        run_rafs(rafs_bin, vol_mrg, ["branch", "fork", "base", f"m_{i}"])
        run_rafs(rafs_bin, vol_mrg, ["write", "--branch", f"m_{i}", "--path", f"/mf_{i}.txt", "--text", f"m-{i}"])
        dt, rep = run_rafs(rafs_bin, vol_mrg, ["merge", f"m_{i}", "--into", "main"])
        assert rep["committed"] is True, rep
        mrg_runs.append(dt)
    mrg_med = round(sorted(mrg_runs)[len(mrg_runs) // 2], 2)

    for v in (vol, vol_ckpt, vol_pm, vol_mrg):
        _, f_rep = run_rafs(rafs_bin, v, ["fsck"])
        assert f_rep["ok"] is True, f"fsck failed on {v}: {f_rep}"

    return {
        "clone_256m_ms": c256,
        "clone_small_ms": csm,
        "branch_promote_ms": prom,
        "merge_clean_ms": mrg_med,
        "merge_clean_first_ms": round(mrg_runs[0], 2),
        "lease_reap_idle_ms": reap_idle,
        "lease_reap_1exp_ms": round(reap_1exp_ms, 2),
        "quota_show_overlay_ms": q_ov,
        "quota_show_main_ms": q_main,
        "branch_inspect_overlay_ms": b_ov,
        "snapshot_inspect_base_ms": s_base,
    }


def bench_nodedup_write_65k(rafs_bin, tmp_dir, stage_dir):
    vol_nd = os.path.join(tmp_dir, "vol65k_nodedup.rafs")
    run_rafs(rafs_bin, vol_nd, ["mkfs", "--no-dedup"])
    run_rafs(rafs_bin, vol_nd, ["import-dir", "--src", stage_dir, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, vol_nd, ["snapshot", "create", "base", "--branch", "main"])
    run_rafs(rafs_bin, vol_nd, ["branch", "fork", "base", "ag1"])

    w_fast, _ = median_ms(
        lambda i: run_rafs(rafs_bin, vol_nd, ["write", "--branch", "ag1", "--path", f"/w_{i}.txt", "--text", "x" * 4096])[0],
        7,
    )
    w_full, _ = median_ms(
        lambda _: run_rafs(rafs_bin, vol_nd, ["write", "--branch", "ag1", "--path", "/w_0.txt", "--text", "y" * 4096])[0],
        5,
    )
    _, rd = run_rafs(rafs_bin, vol_nd, ["read", "--ref", "ag1", "--path", "/w_0.txt"])
    assert rd["size"] == 4096
    _, f_rep = run_rafs(rafs_bin, vol_nd, ["fsck"])
    assert f_rep["ok"] is True, f_rep
    return {
        "write_4k_nodedup_ms": w_fast,
        "write_4k_nodedup_full_open_ms": w_full,
        "write_4k_nodedup_speedup_vs_full_open": round(w_full / w_fast, 2),
    }


def render_markdown(report):
    rows = [
        ("65k-ext `rafs lease reap` (idle / 0 expired)", "lease_reap_idle_ms"),
        ("65k-ext `rafs quota show` (overlay, active WAL)", "quota_show_overlay_ms"),
        ("65k-ext `rafs lease reap` (1 expired overlay)", "lease_reap_1exp_ms"),
        ("65k-ext `rafs quota show` (`main`, ckpt)", "quota_show_main_ms"),
        ("65k-ext `rafs snapshot inspect` (`base`, ckpt)", "snapshot_inspect_base_ms"),
        ("65k-ext `rafs branch inspect` (overlay, active WAL)", "branch_inspect_overlay_ms"),
        ("65k-ext `rafs clone` (256 MiB 65k-blk `weights.bin`)", "clone_256m_ms"),
        ("65k-ext `rafs branch promote` (`ag_prom -> main`)", "branch_promote_ms"),
        ("65k-ext `rafs merge` (clean disjoint `m_i -> main`)", "merge_clean_ms"),
        ("65k-ext `rafs clone` (small `cfg_001.json`)", "clone_small_ms"),
        ("65k-ext `--no-dedup` `rafs write` (4 KiB new file)", "write_4k_nodedup_ms"),
    ]
    lines = [
        "# RAFS Round-10 Real-Machine Benchmark Report",
        "",
        f"- Host: `{report['host']}` (`{report['kernel']}`)",
        f"- Binary: `{report['rafs_bin']}`",
        "- All 5 benchmark volumes `rafs fsck`: **`ok=true`**",
        "",
        "| Round-10 基准场景 (65k-ext 256 MiB 唯一块卷) | Round-9 基线 | Round-10 实测 | 提升倍数 |",
        "| --- | ---: | ---: | ---: |",
    ]
    m = report["metrics"]
    sp = report["speedups_vs_r9"]
    for label, key in rows:
        lines.append(f"| {label} | {R9_BASELINES_65K[key]:.2f} ms | **{m[key]:.2f} ms** | **{sp[key]:.2f}x** |")
    lines.append("")
    lines.append(
        f"- `--no-dedup` 4 KiB 写入同卷 full-open 对照：`{m['write_4k_nodedup_full_open_ms']:.2f} ms` -> **`{m['write_4k_nodedup_ms']:.2f} ms`**（**`{m['write_4k_nodedup_speedup_vs_full_open']:.2f}x`**）；首轮 clean merge：`{m['merge_clean_first_ms']:.2f} ms`。"
    )
    return "\n".join(lines) + "\n"


def verify_zero_classes(script_path):
    tree = ast.parse(Path(script_path).read_text(encoding="utf-8"))
    classes = [n.name for n in ast.walk(tree) if isinstance(n, ast.ClassDef)]
    if classes:
        raise RuntimeError(f"forbidden classes found: {classes}")


def main():
    verify_zero_classes(__file__)
    ap = argparse.ArgumentParser(description="RAFS Round-10 real-machine benchmark suite")
    ap.add_argument("--rafs-bin", default="/usr/local/bin/rafs")
    ap.add_argument("--json-out", default="/tmp/rafs_round10_bench.json")
    ap.add_argument("--md-out", default="/tmp/rafs_round10_bench.md")
    args = ap.parse_args()

    tmp_dir = tempfile.mkdtemp(prefix="rafs_bench_r10_")
    try:
        stage_dir = os.path.join(tmp_dir, "stage65k")
        build_stage_65k(stage_dir)
        m1 = bench_cow_and_gov_65k(args.rafs_bin, tmp_dir, stage_dir)
        m2 = bench_nodedup_write_65k(args.rafs_bin, tmp_dir, stage_dir)
        metrics = {**m1, **m2}
        speedups = {k: round(R9_BASELINES_65K[k] / metrics[k], 2) for k in R9_BASELINES_65K}
        report = {
            "round": 10,
            "host": platform.node(),
            "kernel": platform.release(),
            "rafs_bin": args.rafs_bin,
            "r9_baselines": R9_BASELINES_65K,
            "metrics": metrics,
            "speedups_vs_r9": speedups,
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

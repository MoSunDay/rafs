#!/usr/bin/env python3
"""RAFS Round-12 real-machine 65k-ext benchmark (pure functional, 0 classes)."""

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

R11_BASELINES_65K = {
    "import_delta3_snap_ms": 258.03,
    "import_delta3_branch_ms": 298.99,
    "import_dir_small_ms": 233.63,
    "dirty_wal_snapshot_create_ms": 102.40,
    "dirty_wal_checkpoint_create_ms": 94.91,
    "dirty_wal_branch_reset_ms": 98.26,
    "dirty_wal_branch_delete_ms": 104.54,
    "dirty_wal_branch_fork_ms": 80.64,
    "dirty_wal_branch_fork_batch8_ms": 96.40,
    "post_merge_clone_ms": 115.75,
    "dirty_overlay_lease_reap_ms": 306.74,
    "dirty_overlay_branch_inspect_ms": 101.51,
    "post_wal_snapshot_inspect_ms": 89.01,
    "dirty_overlay_quota_show_ms": 87.72,
    "quota_branch_write_dedup_hit_ms": 79.43,
    "quota_branch_write_ordered_miss_ms": 79.43,
}

LABELS = {
    "dirty_overlay_lease_reap_ms": "65k-ext dirty overlay `rafs lease reap` (1 expired)",
    "import_dir_small_ms": "65k-ext `rafs import-dir` (5 small files -> `/added`)",
    "import_delta3_branch_ms": "65k-ext `rafs import` (`RAFSDELTA3 --as-branch`)",
    "import_delta3_snap_ms": "65k-ext `rafs import` (`RAFSDELTA3` snapshot)",
    "post_wal_snapshot_inspect_ms": "65k-ext post-WAL `rafs snapshot inspect` (base)",
    "dirty_wal_snapshot_create_ms": "65k-ext dirty-WAL `rafs snapshot create`",
    "dirty_wal_checkpoint_create_ms": "65k-ext dirty-WAL `rafs checkpoint create`",
    "dirty_wal_branch_reset_ms": "65k-ext dirty-WAL `rafs branch reset`",
    "dirty_overlay_branch_inspect_ms": "65k-ext dirty-WAL `rafs branch inspect`",
    "post_merge_clone_ms": "65k-ext post-WAL-merge `rafs clone`",
    "dirty_wal_branch_delete_ms": "65k-ext dirty-WAL `rafs branch delete`",
    "dirty_overlay_quota_show_ms": "65k-ext dirty-WAL `rafs quota show`",
    "dirty_wal_branch_fork_batch8_ms": "65k-ext dirty-WAL `rafs branch fork-batch` (8x)",
    "dirty_wal_branch_fork_ms": "65k-ext dirty-WAL `rafs branch fork`",
    "quota_branch_write_dedup_hit_ms": "65k-ext `--max-bytes` quota `rafs write` (4 KiB dedup-hit)",
    "quota_branch_write_ordered_miss_ms": "65k-ext `--max-bytes` quota `rafs write` (miss + data=ordered)",
}


def run_rafs(rafs_bin, vol, args, parse_json=True):
    cmd = [rafs_bin, "--volume", vol] + (["--json"] if parse_json else []) + args
    t0 = time.perf_counter()
    p = subprocess.run(cmd, capture_output=True, text=True)
    dt_ms = (time.perf_counter() - t0) * 1000.0
    if p.returncode != 0:
        raise RuntimeError(f"rafs failed ({p.returncode}): {cmd}\nstdout={p.stdout}\nstderr={p.stderr}")
    payload = json.loads(p.stdout) if parse_json else p.stdout
    return dt_ms, payload


def median_ms(fn, n=5):
    samples = [fn(i) for i in range(n)]
    return round(statistics.median(samples), 2), [round(x, 2) for x in samples]


def build_stage_65k(stage_dir):
    os.makedirs(stage_dir, exist_ok=True)
    with open(os.path.join(stage_dir, "weights.bin"), "wb") as f:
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


def seed_base_volume(rafs_bin, vol, stage_dir):
    run_rafs(rafs_bin, vol, ["mkfs", "--wal-mb", "32"])
    run_rafs(rafs_bin, vol, ["import-dir", "--src", stage_dir, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, vol, ["snapshot", "create", "base", "--branch", "main"])
    os.sync()


def bench_import_and_import_dir(rafs_bin, tmp_dir, stage_dir):
    src_vol = os.path.join(tmp_dir, "r12_src.rafs")
    dst_vol = os.path.join(tmp_dir, "r12_dst.rafs")
    seed_base_volume(rafs_bin, src_vol, stage_dir)
    run_rafs(rafs_bin, src_vol, ["branch", "fork", "base", "ag_delta"])
    run_rafs(rafs_bin, src_vol, ["write", "--branch", "ag_delta", "--path", "/cfg_001.json", "--text", "{\"id\":1,\"v\":\"r12\"}"])
    run_rafs(rafs_bin, src_vol, ["write", "--branch", "ag_delta", "--path", "/agent_out.txt", "--text", "delta3-payload-" + "X" * 2048])
    delta_arc = os.path.join(tmp_dir, "inc.rfsdelta")
    run_rafs(rafs_bin, src_vol, ["export", "--ref", "ag_delta", "--from", "base", "--out", delta_arc])

    shutil.copyfile(src_vol, dst_vol)
    small_dir = os.path.join(tmp_dir, "small_add")
    os.makedirs(small_dir, exist_ok=True)
    for k in range(5):
        with open(os.path.join(small_dir, f"f_{k}.txt"), "w", encoding="utf-8") as f:
            f.write(f"small-added-file-{k}-" + "Z" * 512)
    os.sync()
    time.sleep(0.25)

    imp_snap_ms, _ = median_ms(
        lambda i: run_rafs(rafs_bin, dst_vol, ["import", "--file", delta_arc, "--name", f"imp_s_{i}"])[0], 5
    )
    imp_br_ms, _ = median_ms(
        lambda i: run_rafs(rafs_bin, dst_vol, ["import", "--file", delta_arc, "--name", f"imp_b_{i}", "--as-branch"])[0], 5
    )
    run_rafs(rafs_bin, dst_vol, ["branch", "fork", "base", "ag_impdir"])
    imp_dir_ms, _ = median_ms(
        lambda i: run_rafs(rafs_bin, dst_vol, ["import-dir", "--src", small_dir, "--branch", "ag_impdir", "--prefix", f"/added_{i}"])[0], 5
    )
    assert_fsck(rafs_bin, src_vol)
    assert_fsck(rafs_bin, dst_vol)
    return {
        "import_delta3_snap_ms": imp_snap_ms,
        "import_delta3_branch_ms": imp_br_ms,
        "import_dir_small_ms": imp_dir_ms,
    }


def bench_dirty_wal_control_plane(rafs_bin, tmp_dir, stage_dir):
    vol = os.path.join(tmp_dir, "r12_ctrl.rafs")
    seed_base_volume(rafs_bin, vol, stage_dir)
    run_rafs(rafs_bin, vol, ["branch", "fork", "base", "ag_dirty"])
    run_rafs(rafs_bin, vol, ["write", "--branch", "ag_dirty", "--path", "/work.txt", "--text", "dirty-ctrl-payload"])
    for k in range(5):
        run_rafs(rafs_bin, vol, ["branch", "fork", "base", f"rst_{k}"])
        run_rafs(rafs_bin, vol, ["write", "--branch", f"rst_{k}", "--path", "/t.txt", "--text", f"rst-{k}"])
        run_rafs(rafs_bin, vol, ["branch", "fork", "base", f"del_{k}"])
        run_rafs(rafs_bin, vol, ["write", "--branch", f"del_{k}", "--path", "/t.txt", "--text", f"del-{k}"])
    os.sync()
    time.sleep(0.25)

    snap_ms, _ = median_ms(
        lambda i: run_rafs(rafs_bin, vol, ["snapshot", "create", f"ds_{i}", "--branch", "ag_dirty"])[0], 5
    )
    ckpt_ms, _ = median_ms(
        lambda i: run_rafs(
            rafs_bin, vol,
            ["checkpoint", "create", "--branch", "ag_dirty", "--agent", "a1", "--task", "t1", "--step", str(i + 1), "--tool", "edit", "--reason", "r12"],
        )[0],
        5,
    )
    rst_ms, _ = median_ms(lambda i: run_rafs(rafs_bin, vol, ["branch", "reset", f"rst_{i}"])[0], 5)
    del_ms, _ = median_ms(lambda i: run_rafs(rafs_bin, vol, ["branch", "delete", f"del_{i}"])[0], 5)
    fork_ms, _ = median_ms(lambda i: run_rafs(rafs_bin, vol, ["branch", "fork", "ag_dirty", f"dfk_{i}"])[0], 5)
    fbatch_ms, _ = median_ms(
        lambda i: run_rafs(rafs_bin, vol, ["branch", "fork-batch", "ag_dirty", "--prefix", f"dfb_{i}_", "--count", "8"])[0], 5
    )
    run_rafs(rafs_bin, vol, ["branch", "fork", "base", "ag_m"])
    run_rafs(rafs_bin, vol, ["write", "--branch", "ag_m", "--path", "/merged.txt", "--text", "merged-val"])
    run_rafs(rafs_bin, vol, ["merge", "ag_m", "--into", "main"])
    clone_ms, _ = median_ms(
        lambda i: run_rafs(rafs_bin, vol, ["clone", "--branch", "main", "--src", "/weights.bin", "--dst", f"/w_clone_{i}.bin"])[0], 5
    )
    assert_fsck(rafs_bin, vol)
    return {
        "dirty_wal_snapshot_create_ms": snap_ms,
        "dirty_wal_checkpoint_create_ms": ckpt_ms,
        "dirty_wal_branch_reset_ms": rst_ms,
        "dirty_wal_branch_delete_ms": del_ms,
        "dirty_wal_branch_fork_ms": fork_ms,
        "dirty_wal_branch_fork_batch8_ms": fbatch_ms,
        "post_merge_clone_ms": clone_ms,
    }


def bench_quota_inspect_reap(rafs_bin, tmp_dir, stage_dir):
    vol = os.path.join(tmp_dir, "r12_qir.rafs")
    seed_base_volume(rafs_bin, vol, stage_dir)
    run_rafs(rafs_bin, vol, ["branch", "fork", "base", "ag_dirty"])
    run_rafs(rafs_bin, vol, ["branch", "fork", "base", "ag_quota", "--max-bytes", "1048576"])
    run_rafs(rafs_bin, vol, ["write", "--branch", "ag_dirty", "--path", "/out.txt", "--text", "dirty-overlay-data-r12"])
    run_rafs(rafs_bin, vol, ["write", "--branch", "ag_dirty", "--path", "/cfg_000.json", "--text", "{\"id\":0,\"v\":2}"])

    dup_blk = os.path.join(tmp_dir, "dup4k.bin")
    with open(os.path.join(stage_dir, "weights.bin"), "rb") as sf, open(dup_blk, "wb") as df:
        df.write(sf.read(4096))
    os.sync()
    time.sleep(0.25)

    br_insp_ms, _ = median_ms(lambda _: run_rafs(rafs_bin, vol, ["branch", "inspect", "ag_dirty"])[0], 5)
    q_show_ms, _ = median_ms(lambda _: run_rafs(rafs_bin, vol, ["quota", "show", "ag_dirty"])[0], 5)
    sn_insp_ms, _ = median_ms(lambda _: run_rafs(rafs_bin, vol, ["snapshot", "inspect", "base"])[0], 5)
    q_hit_ms, _ = median_ms(
        lambda i: run_rafs(rafs_bin, vol, ["write", "--branch", "ag_quota", "--path", f"/dh_{i}.bin", "--input-file", dup_blk])[0], 5
    )
    q_miss_ms, _ = median_ms(
        lambda i: run_rafs(rafs_bin, vol, ["write", "--branch", "ag_quota", "--path", f"/qm_{i}.txt", "--text", f"qm-{i}-" + "Q" * 2048])[0], 5
    )

    reap_samples = []
    for k in range(3):
        bn = f"exp_dirty_{k}"
        run_rafs(rafs_bin, vol, ["branch", "fork", "base", bn, "--ttl-secs", "1"])
        run_rafs(rafs_bin, vol, ["write", "--branch", bn, "--path", "/tmp.bin", "--text", f"reap-{k}-" + "R" * 4096])
        time.sleep(1.1)
        dt, rep = run_rafs(rafs_bin, vol, ["lease", "reap"])
        if bn not in rep.get("reaped_branches", []):
            raise RuntimeError(f"expected {bn} reaped, got {rep}")
        reap_samples.append(dt)
    reap_ms = round(statistics.median(reap_samples), 2)
    assert_fsck(rafs_bin, vol)
    return {
        "dirty_overlay_lease_reap_ms": reap_ms,
        "dirty_overlay_branch_inspect_ms": br_insp_ms,
        "post_wal_snapshot_inspect_ms": sn_insp_ms,
        "dirty_overlay_quota_show_ms": q_show_ms,
        "quota_branch_write_dedup_hit_ms": q_hit_ms,
        "quota_branch_write_ordered_miss_ms": q_miss_ms,
    }


def render_markdown(report):
    lines = [
        "# RAFS Round-12 Real-Machine Benchmark Report",
        "",
        "- Host: `" + report["host"] + "` (`" + report["kernel"] + "`)",
        "- Binary: `" + report["rafs_bin"] + "`",
        "- All benchmark volumes `rafs fsck`: **`ok=true`**",
        "",
        "| Round-12 基准场景 (65k-ext 256 MiB 唯一块 + 200 JSON) | Round-11 基线 | Round-12 实测 | 提升倍数 |",
        "| --- | ---: | ---: | ---: |",
    ]
    ordered = sorted(R11_BASELINES_65K.keys(), key=lambda k: -report["speedups_vs_r11"][k])
    for k in ordered:
        b = R11_BASELINES_65K[k]
        m = report["metrics"][k]
        sp = report["speedups_vs_r11"][k]
        lines.append(f"| {LABELS[k]} | {b:.2f} ms | **{m:.2f} ms** | **{sp:.2f}x** |")
    lines.append("")
    return "\n".join(lines)


def main():
    ap = argparse.ArgumentParser(description="RAFS Round-12 real-machine 65k-ext benchmark")
    ap.add_argument("--rafs-bin", default="/usr/local/bin/rafs")
    ap.add_argument("--json-out", default="/tmp/rafs_round12_bench.json")
    ap.add_argument("--md-out", default="/tmp/rafs_round12_bench.md")
    args = ap.parse_args()

    tmp_dir = tempfile.mkdtemp(prefix="rafs_bench_r12_")
    try:
        stage_dir = os.path.join(tmp_dir, "stage65k")
        build_stage_65k(stage_dir)
        m1 = bench_import_and_import_dir(args.rafs_bin, tmp_dir, stage_dir)
        m2 = bench_dirty_wal_control_plane(args.rafs_bin, tmp_dir, stage_dir)
        m3 = bench_quota_inspect_reap(args.rafs_bin, tmp_dir, stage_dir)
        metrics = {**m1, **m2, **m3}
        speedups = {k: round(R11_BASELINES_65K[k] / metrics[k], 2) for k in R11_BASELINES_65K}
        report = {
            "round": 12,
            "host": platform.node(),
            "kernel": platform.release(),
            "rafs_bin": args.rafs_bin,
            "r11_baselines": R11_BASELINES_65K,
            "metrics": metrics,
            "speedups_vs_r11": speedups,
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

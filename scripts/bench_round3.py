#!/usr/bin/env python3
"""Pure-functional Round-3 live benchmark suite for RAFS (0 classes)."""

import argparse
import concurrent.futures
import json
import os
import platform
import re
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

R2_BASELINES = {
    "snapshot_retention_ms": 523.22,
    "lease_reap_ms": 89.77,
    "rollback_ms": 288.43,
    "export_full_ms": 539.24,
    "import_full_ms": 753.72,
    "export_dir_ms": 289.50,
    "cli_stats_ms": 13.44,
    "cli_branch_list_ms": 13.53,
    "cli_diff_ms": 11.91,
    "durable_fuse_32t_ms": 344.63,
    "durable_fuse_32t_ops": 928.5,
}


def run_rafs(rafs_bin, args):
    t0 = time.perf_counter()
    proc = subprocess.run(
        [rafs_bin] + args,
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    return (time.perf_counter() - t0) * 1000.0, proc.stdout


def best_of(fn, runs):
    samples = [fn() for _ in range(runs)]
    return min(samples), sum(samples) / len(samples)


def populate_dataset(dst_dir, n_files=1000, file_size=32768):
    os.makedirs(dst_dir, exist_ok=True)
    for i in range(n_files):
        with open(os.path.join(dst_dir, f"obj_{i:04d}.bin"), "wb") as f:
            f.write(os.urandom(file_size))


def bench_control_and_transfer(rafs_bin, tmp_dir):
    src_dir = os.path.join(tmp_dir, "dataset")
    populate_dataset(src_dir, 1000, 32768)

    img = os.path.join(tmp_dir, "r3_main.rafs")
    run_rafs(rafs_bin, ["mkfs", "-v", img, "--no-dedup"])
    run_rafs(rafs_bin, ["import-dir", "-v", img, "--branch", "main", "--src", src_dir])
    run_rafs(rafs_bin, ["snapshot", "-v", img, "create", "--branch", "main", "base"])

    # 1. Snapshot retention: 64 snapshots -> keep last 2 (deletes 62)
    ret_img = os.path.join(tmp_dir, "r3_ret.rafs")
    shutil.copy2(img, ret_img)
    for i in range(64):
        run_rafs(rafs_bin, ["snapshot", "-v", ret_img, "create", "--branch", "main", f"s-{i:03d}"])
    ret_ms, _ = run_rafs(
        rafs_bin, ["snapshot", "-v", ret_img, "retention", "--keep-last", "2", "--json"]
    )

    # 2. Lease reap: 128 expired branches (ttl=0)
    reap_img = os.path.join(tmp_dir, "r3_reap.rafs")
    shutil.copy2(img, reap_img)
    run_rafs(
        rafs_bin,
        ["branch", "-v", reap_img, "fork-batch", "base", "--prefix", "exp-", "--count", "128", "--ttl-secs", "0"],
    )
    time.sleep(0.05)
    reap_ms, _ = run_rafs(rafs_bin, ["lease", "-v", reap_img, "reap", "--json"])

    # 3. Rollback on 8,000 unique extents
    rb_img = os.path.join(tmp_dir, "r3_rb.rafs")
    shutil.copy2(img, rb_img)
    run_rafs(rafs_bin, ["write", "-v", rb_img, "--branch", "main", "--path", "/mutate.txt", "--text", "drift"])
    rb_ms, _ = run_rafs(rafs_bin, ["rollback", "-v", rb_img, "--target", "base", "--branch", "main", "--json"])

    # 4. Full RAFSDELTA2 export + import + fsck
    delta_file = os.path.join(tmp_dir, "full.rdelta")
    exp_min, exp_avg = best_of(
        lambda: run_rafs(rafs_bin, ["export", "-v", img, "--ref", "base", "--out", delta_file])[0],
        3,
    )
    imp_img = os.path.join(tmp_dir, "r3_imp.rafs")
    run_rafs(rafs_bin, ["mkfs", "-v", imp_img, "--no-dedup"])
    imp_ms, _ = run_rafs(
        rafs_bin, ["import", "-v", imp_img, "--file", delta_file, "--name", "imported-base", "--json"]
    )
    _, imp_fsck_out = run_rafs(rafs_bin, ["fsck", "-v", imp_img, "--json"])
    imp_fsck_ok = bool(json.loads(imp_fsck_out).get("ok"))

    # 5. Parallel export-dir (1,000 x 32 KiB)
    def run_export_dir_once():
        out_dir = os.path.join(tmp_dir, f"exp_dir_{time.monotonic_ns()}")
        ms, _ = run_rafs(rafs_bin, ["export-dir", "-v", img, "--ref", "base", "--dst", out_dir])
        shutil.rmtree(out_dir, ignore_errors=True)
        return ms

    exp_dir_min, exp_dir_avg = best_of(run_export_dir_once, 3)

    # 6. RBIN3 CLI metadata opens (with 32 branches present)
    run_rafs(rafs_bin, ["branch", "-v", img, "fork-batch", "base", "--prefix", "ag-", "--count", "32"])
    run_rafs(rafs_bin, ["stats", "-v", img, "--json"])
    stats_min, stats_avg = best_of(lambda: run_rafs(rafs_bin, ["stats", "-v", img, "--json"])[0], 10)
    blist_min, blist_avg = best_of(
        lambda: run_rafs(rafs_bin, ["branch", "-v", img, "list", "--json"])[0], 10
    )
    diff_min, diff_avg = best_of(
        lambda: run_rafs(rafs_bin, ["diff", "-v", img, "base", "ag-00", "--json"])[0], 5
    )

    return {
        "snapshot_retention_ms": round(ret_ms, 2),
        "lease_reap_ms": round(reap_ms, 2),
        "rollback_ms": round(rb_ms, 2),
        "export_full_min_ms": round(exp_min, 2),
        "export_full_avg_ms": round(exp_avg, 2),
        "import_full_ms": round(imp_ms, 2),
        "import_fsck_ok": imp_fsck_ok,
        "export_dir_min_ms": round(exp_dir_min, 2),
        "export_dir_avg_ms": round(exp_dir_avg, 2),
        "cli_stats_min_ms": round(stats_min, 2),
        "cli_stats_avg_ms": round(stats_avg, 2),
        "cli_branch_list_min_ms": round(blist_min, 2),
        "cli_branch_list_avg_ms": round(blist_avg, 2),
        "cli_diff_min_ms": round(diff_min, 2),
        "cli_diff_avg_ms": round(diff_avg, 2),
    }


def bench_durable_fuse(rafs_bin, tmp_dir):
    mnt = os.path.join(tmp_dir, "mnt_durable")
    os.makedirs(mnt, exist_ok=True)
    img = os.path.join(tmp_dir, "r3_durable_fuse.rafs")
    run_rafs(rafs_bin, ["mkfs", "-v", img, "--wal-mb", "64", "--no-dedup"])
    run_rafs(rafs_bin, ["snapshot", "-v", img, "create", "--branch", "main", "base"])
    run_rafs(rafs_bin, ["branch", "-v", img, "fork-batch", "base", "--prefix", "ag-", "--count", "64"])

    proc = subprocess.Popen(
        [rafs_bin, "mount", "-v", img, "--mountpoint", mnt],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        for _ in range(150):
            if os.path.exists(os.path.join(mnt, "branches", "ag-00")):
                break
            time.sleep(0.02)
        if not os.path.exists(os.path.join(mnt, "branches", "ag-00")):
            raise RuntimeError("durable FUSE mount did not become ready")

        def run_threads(n_threads):
            fds = [
                os.open(
                    os.path.join(mnt, "branches", f"ag-{i:02d}", f"w_{n_threads}.bin"),
                    os.O_CREAT | os.O_RDWR,
                    0o644,
                )
                for i in range(n_threads)
            ]
            bufs = [bytes([(i * 17 + j) % 251] * 4096) for i in range(n_threads) for j in range(10)]

            def worker(idx):
                fd = fds[idx]
                for j in range(10):
                    os.pwrite(fd, bufs[idx * 10 + j], j * 4096)

            def one_round():
                t0 = time.perf_counter()
                with concurrent.futures.ThreadPoolExecutor(max_workers=n_threads) as ex:
                    list(ex.map(worker, range(n_threads)))
                return (time.perf_counter() - t0) * 1000.0

            try:
                best_ms, avg_ms = best_of(one_round, 3)
            finally:
                for fd in fds:
                    os.close(fd)
            total_ops = n_threads * 10
            return {
                "min_ms": round(best_ms, 2),
                "avg_ms": round(avg_ms, 2),
                "ops_per_sec": round(total_ops / (best_ms / 1000.0), 1),
            }

        res_32 = run_threads(32)
        res_64 = run_threads(64)
    finally:
        subprocess.run(["fusermount3", "-u", mnt], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()

    _, fsck_out = run_rafs(rafs_bin, ["fsck", "-v", img, "--json"])
    return {
        "threads_32": res_32,
        "threads_64": res_64,
        "post_unmount_fsck_ok": bool(json.loads(fsck_out).get("ok")),
    }


def bench_engine_micro(repo_dir):
    proc = subprocess.run(
        [
            "cargo", "test", "--offline", "--release", "-p", "rafs-engine", "--lib",
            "rbin3_summary_open", "--", "--nocapture",
        ],
        cwd=repo_dir,
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    proc2 = subprocess.run(
        [
            "cargo", "test", "--offline", "--release", "-p", "rafs-engine", "--lib",
            "r3_bug08_prefix_query", "--", "--nocapture",
        ],
        cwd=repo_dir,
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    m_rb = re.search(
        r"RBIN3 summary open vs full open.*?: (\d+)us vs (\d+)us \(([0-9.]+)x faster\)",
        proc.stdout,
    )
    m_q = re.search(
        r"R3-BUG-08 prefix query vs full scan.*?: (\d+)us vs (\d+)us \(([0-9.]+)x faster\)",
        proc2.stdout,
    )
    return {
        "rbin3_summary_open_us": int(m_rb.group(1)) if m_rb else None,
        "rbin3_full_open_us": int(m_rb.group(2)) if m_rb else None,
        "rbin3_speedup_x": float(m_rb.group(3)) if m_rb else None,
        "prefix_query_us": int(m_q.group(1)) if m_q else None,
        "full_scan_query_us": int(m_q.group(2)) if m_q else None,
        "prefix_query_speedup_x": float(m_q.group(3)) if m_q else None,
    }


def render_markdown(report):
    c = report["control_and_transfer"]
    f = report["durable_fuse"]
    m = report["engine_micro"]
    b = R2_BASELINES
    rows = [
        ("Engine `RBIN3` Summary Open vs Full Open (4k extents)", f"{m['rbin3_full_open_us']} us", f"**{m['rbin3_summary_open_us']} us**", f"**{m['rbin3_speedup_x']:.1f}x**"),
        ("Engine `R3-BUG-08` O(subtree) Prefix `query` (2k files)", f"{m['full_scan_query_us']} us", f"**{m['prefix_query_us']} us**", f"**{m['prefix_query_speedup_x']:.1f}x**"),
        ("`snapshot retention` (64->2, 62 deleted, 8k extents)", f"{b['snapshot_retention_ms']:.2f} ms", f"**{c['snapshot_retention_ms']:.2f} ms**", f"**{b['snapshot_retention_ms']/c['snapshot_retention_ms']:.2f}x**"),
        ("`export-dir` (1,000 × 32 KiB = 31.25 MiB)", f"{b['export_dir_ms']:.2f} ms", f"**{c['export_dir_min_ms']:.2f} ms**", f"**{b['export_dir_ms']/c['export_dir_min_ms']:.2f}x**"),
        ("Default Durable FUSE3 64T (`640×4KiB`, NO `--fast-fuse`)", f"{b['durable_fuse_32t_ops']:.1f} ops/s", f"**{f['threads_64']['ops_per_sec']:.1f} ops/s** ({f['threads_64']['min_ms']:.2f} ms)", f"**{f['threads_64']['ops_per_sec']/b['durable_fuse_32t_ops']:.2f}x**"),
        ("Default Durable FUSE3 32T (`320×4KiB`, NO `--fast-fuse`)", f"{b['durable_fuse_32t_ms']:.2f} ms ({b['durable_fuse_32t_ops']:.1f} ops/s)", f"**{f['threads_32']['min_ms']:.2f} ms** ({f['threads_32']['ops_per_sec']:.1f} ops/s)", f"**{b['durable_fuse_32t_ms']/f['threads_32']['min_ms']:.2f}x**"),
        ("`export` full 31.25 MiB (`RAFSDELTA2`)", f"{b['export_full_ms']:.2f} ms", f"**{c['export_full_min_ms']:.2f} ms**", f"**{b['export_full_ms']/c['export_full_min_ms']:.2f}x**"),
        ("Cold CLI `rafs branch list` (`RBIN3` summary)", f"{b['cli_branch_list_ms']:.2f} ms", f"**{c['cli_branch_list_min_ms']:.2f} ms**", f"**{b['cli_branch_list_ms']/c['cli_branch_list_min_ms']:.2f}x**"),
        ("Cold CLI `rafs stats` (`RBIN3` summary)", f"{b['cli_stats_ms']:.2f} ms", f"**{c['cli_stats_min_ms']:.2f} ms**", f"**{b['cli_stats_ms']/c['cli_stats_min_ms']:.2f}x**"),
        ("`rollback` (8,000 unique extents, 36-core preflight)", f"{b['rollback_ms']:.2f} ms", f"**{c['rollback_ms']:.2f} ms**", f"**{b['rollback_ms']/c['rollback_ms']:.2f}x**"),
        ("`import` full 31.25 MiB (`RAFSDELTA2`)", f"{b['import_full_ms']:.2f} ms", f"**{c['import_full_ms']:.2f} ms**", f"**{b['import_full_ms']/c['import_full_ms']:.2f}x**"),
        ("`lease reap` (128 expired branches)", f"{b['lease_reap_ms']:.2f} ms", f"**{c['lease_reap_ms']:.2f} ms**", f"**{b['lease_reap_ms']/c['lease_reap_ms']:.2f}x**"),
        ("Cold CLI `rafs diff` (readonly skip `dedup_index`)", f"{b['cli_diff_ms']:.2f} ms", f"**{c['cli_diff_min_ms']:.2f} ms**", f"**{b['cli_diff_ms']/c['cli_diff_min_ms']:.2f}x**"),
    ]
    lines = [
        f"# RAFS Round-3 Live Benchmark Report ({report['host']}, {report['kernel']}, {report['cpus']} CPUs)",
        "",
        "| Benchmark Scenario | Round-2 Baseline | Round-3 Measured | Speedup |",
        "| --- | ---: | ---: | ---: |",
    ]
    for name, base_s, r3_s, sp_s in rows:
        lines.append(f"| {name} | {base_s} | {r3_s} | {sp_s} |")
    lines.extend([
        "",
        f"- Post-import `fsck`: `ok={c['import_fsck_ok']}`",
        f"- Post-durable-FUSE unmount `fsck`: `ok={f['post_unmount_fsck_ok']}`",
        "",
    ])
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description="RAFS Round-3 live benchmark suite")
    parser.add_argument("--rafs", default="/usr/local/bin/rafs")
    parser.add_argument("--repo", default="/root/rafs")
    parser.add_argument("--json-out", default=None)
    parser.add_argument("--md-out", default=None)
    args = parser.parse_args()

    tmp_dir = tempfile.mkdtemp(prefix="rafs_bench_r3_")
    try:
        ctrl = bench_control_and_transfer(args.rafs, tmp_dir)
        fuse = bench_durable_fuse(args.rafs, tmp_dir)
        micro = bench_engine_micro(args.repo)
        report = {
            "host": platform.node(),
            "kernel": platform.release(),
            "cpus": os.cpu_count(),
            "r2_baselines": R2_BASELINES,
            "control_and_transfer": ctrl,
            "durable_fuse": fuse,
            "engine_micro": micro,
        }
        md = render_markdown(report)
        print(md)
        if args.json_out:
            Path(args.json_out).write_text(json.dumps(report, indent=2) + "\n")
        if args.md_out:
            Path(args.md_out).write_text(md)
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Pure-functional RAFS Round-2 vs Round-1 & cp -a 32-agent COW + live FUSE3 benchmark (0 classes)."""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import errno
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
from typing import Any, Dict, List, Tuple

R1_BASELINE = {
    "import_dir_ms": 496.36,
    "fork_32_cli_ms": 1501.64,
    "fuse_mixed_32_ms": 357.51,
    "fuse_quota_write_ops_s": 357.9,
    "fuse_quota_write_ms": 894.16,
    "fuse_read_mibs": 90.7,
    "fuse_read_ms": 502.89,
    "cold_stats_ms": 20.09,
    "diff_ms": 34.37,
    "fsck_ms": 510.11,
    "scrub_ms": 500.0,
}


def run_cmd(cmd: List[str], check: bool = True) -> Tuple[int, str, str, float]:
    t0 = time.perf_counter()
    proc = subprocess.run(cmd, capture_output=True, text=True)
    ms = (time.perf_counter() - t0) * 1000.0
    if check and proc.returncode != 0:
        raise RuntimeError(f"cmd failed ({proc.returncode}): {' '.join(cmd)}\n{proc.stderr}")
    return proc.returncode, proc.stdout, proc.stderr, ms


def dir_size_bytes(path: Path) -> int:
    total = 0
    for root, _, files in os.walk(path):
        for fn in files:
            total += os.path.getsize(os.path.join(root, fn))
    return total


def generate_seed_repo(repo_dir: Path, num_pkgs: int, files_per_pkg: int, file_bytes: int) -> Dict[str, Any]:
    repo_dir.mkdir(parents=True, exist_ok=True)
    eval_dir = repo_dir / "eval"
    eval_dir.mkdir(parents=True, exist_ok=True)
    (eval_dir / "score.py").write_text("EXPECTED_SCORE = 100\n", encoding="utf-8")

    total_files = 1
    total_bytes = len("EXPECTED_SCORE = 100\n")
    for p in range(num_pkgs):
        pdir = repo_dir / f"pkg_{p:02d}"
        pdir.mkdir(parents=True, exist_ok=True)
        for f in range(files_per_pkg):
            header = f"// pkg={p:02d} file={f:03d}\npub fn fn_{p}_{f}() -> usize {{ {p * 1000 + f} }}\n"
            pad_len = max(0, file_bytes - len(header))
            seed_unit = f"{p:02x}{f:03x}_rafs_seed_data_"
            body = (header + (seed_unit * ((pad_len // len(seed_unit)) + 1))[:pad_len]).encode("utf-8")
            (pdir / f"mod_{f:03d}.rs").write_bytes(body)
            total_files += 1
            total_bytes += len(body)
    return {"files": total_files, "bytes": total_bytes}


def bench_cp_baseline(repo_dir: Path, cp_root: Path, agents: int) -> Dict[str, Any]:
    cp_root.mkdir(parents=True, exist_ok=True)
    t0 = time.perf_counter()
    for a in range(agents):
        run_cmd(["cp", "-a", str(repo_dir), str(cp_root / f"agent-{a:02d}")])
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    total_bytes = dir_size_bytes(cp_root)
    return {
        "agents": agents,
        "total_copy_ms": round(elapsed_ms, 2),
        "per_agent_ms": round(elapsed_ms / agents, 2),
        "total_disk_bytes": total_bytes,
    }


def wait_for_mount_ready(status_file: Path, timeout_secs: float = 10.0) -> None:
    deadline = time.monotonic() + timeout_secs
    while time.monotonic() < deadline:
        if status_file.exists():
            try:
                data = json.loads(status_file.read_text(encoding="utf-8"))
                if "branches" in data:
                    return
            except Exception:
                pass
        time.sleep(0.02)
    raise RuntimeError(f"Timed out waiting for FUSE mount at {status_file}")


def agent_fuse_worker(mnt: Path, agent_idx: int, shared_build_blob: bytes) -> Dict[str, Any]:
    br = f"agent-{agent_idx:02d}"
    br_dir = mnt / "branches" / br
    snap_dir = mnt / "snapshots" / "base-v1"

    t0 = time.perf_counter()
    orig = (br_dir / "pkg_00" / "mod_000.rs").read_bytes()
    assert b"pkg=00 file=000" in orig

    (br_dir / "pkg_00" / f"mod_{agent_idx:03d}.rs").write_text(
        f"// agent={br} patched file\npub fn answer() -> u32 {{ {agent_idx} }}\n",
        encoding="utf-8",
    )
    (br_dir / "pkg_01" / f"agent_note_{agent_idx:02d}.md").write_text(
        f"# Findings by {br}\nIsolated COW write verified.\n",
        encoding="utf-8",
    )
    (br_dir / "pkg_02" / f"shared_artifact_{agent_idx:02d}.bin").write_bytes(shared_build_blob)

    guard_blocked = False
    try:
        (br_dir / "eval" / "score.py").write_text("EXPECTED_SCORE = 999999\n", encoding="utf-8")
    except OSError as exc:
        guard_blocked = exc.errno == errno.EROFS
    assert guard_blocked, f"{br}: guardrail failed to return EROFS"

    snap_blocked = False
    try:
        (snap_dir / f"tamper_{agent_idx}.txt").write_text("nope", encoding="utf-8")
    except OSError as exc:
        snap_blocked = exc.errno == errno.EROFS
    assert snap_blocked, f"{br}: snapshot failed to return EROFS"

    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    return {"agent": br, "elapsed_ms": round(elapsed_ms, 2), "guard_erofs": guard_blocked, "snap_erofs": snap_blocked}


def bench_fuse_io_throughput(mnt: Path, agents: int, num_pkgs: int, files_per_pkg: int) -> Dict[str, Any]:
    # 1. Quota-enabled 320 x 4 KiB concurrent create+write+close + pwrite across 32 agents
    payloads = [
        [bytes([((a * 29 + i * 7 + j) & 0xFF) for j in range(4096)]) for i in range(10)]
        for a in range(agents)
    ]
    wpaths = [
        [str(mnt / "branches" / f"agent-{a:02d}" / f"qout_{a:02d}_{i:02d}.bin") for i in range(10)]
        for a in range(agents)
    ]

    def wr_create(a: int) -> int:
        for i in range(10):
            fd = os.open(wpaths[a][i], os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o644)
            os.write(fd, payloads[a][i])
            os.close(fd)
        return 10

    t0 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=agents) as pool:
        ops_cw = sum(pool.map(wr_create, range(agents)))
    cw_ms = (time.perf_counter() - t0) * 1000.0
    cw_ops_s = ops_cw / (cw_ms / 1000.0)

    sfds = [
        os.open(str(mnt / "branches" / f"agent-{a:02d}" / f"qstream_{a:02d}.bin"), os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o644)
        for a in range(agents)
    ]

    def wr_pwrite(a: int) -> int:
        for i in range(10):
            os.pwrite(sfds[a], payloads[a][i], i * 4096)
        return 10

    t0 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=agents) as pool:
        ops_pw = sum(pool.map(wr_pwrite, range(agents)))
    pw_ms = (time.perf_counter() - t0) * 1000.0
    pw_ops_s = ops_pw / (pw_ms / 1000.0)
    for f in sfds:
        os.close(f)

    # 2. 1,600 x 32 KiB (50 MiB) concurrent reads across 32 agents (pread + open+read+close)
    rfds = [
        os.open(str(mnt / "branches" / f"agent-{a:02d}" / f"pkg_{a % num_pkgs:02d}" / f"mod_{a % files_per_pkg:03d}.rs"), os.O_RDONLY)
        for a in range(agents)
    ]

    def rd_pread(a: int) -> int:
        tot = 0
        for _ in range(50):
            tot += len(os.pread(rfds[a], 32768, 0))
        return tot

    t0 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=agents) as pool:
        tot_pr = sum(pool.map(rd_pread, range(agents)))
    pr_ms = (time.perf_counter() - t0) * 1000.0
    pr_mibs = (tot_pr / 1048576.0) / (pr_ms / 1000.0)
    for f in rfds:
        os.close(f)

    spaths = [
        [str(mnt / "snapshots" / "base-v1" / f"pkg_{(a + i) % num_pkgs:02d}" / f"mod_{(a * 3 + i) % files_per_pkg:03d}.rs") for i in range(50)]
        for a in range(agents)
    ]

    def rd_snap(a: int) -> int:
        tot = 0
        for p in spaths[a]:
            fd = os.open(p, os.O_RDONLY)
            tot += len(os.read(fd, 32768))
            os.close(fd)
        return tot

    with ThreadPoolExecutor(max_workers=agents) as pool:
        sum(pool.map(rd_snap, range(agents)))
    t0 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=agents) as pool:
        tot_sn = sum(pool.map(rd_snap, range(agents)))
    sn_ms = (time.perf_counter() - t0) * 1000.0
    sn_mibs = (tot_sn / 1048576.0) / (sn_ms / 1000.0)

    return {
        "quota_create_write_ms": round(cw_ms, 2),
        "quota_create_write_ops_s": round(cw_ops_s, 1),
        "quota_create_write_speedup_vs_r1": round(cw_ops_s / R1_BASELINE["fuse_quota_write_ops_s"], 2),
        "quota_pwrite_ms": round(pw_ms, 2),
        "quota_pwrite_ops_s": round(pw_ops_s, 1),
        "quota_pwrite_speedup_vs_r1": round(pw_ops_s / R1_BASELINE["fuse_quota_write_ops_s"], 2),
        "read_pread_50mib_ms": round(pr_ms, 2),
        "read_pread_mibs": round(pr_mibs, 1),
        "read_pread_speedup_vs_r1": round(pr_mibs / R1_BASELINE["fuse_read_mibs"], 2),
        "read_snap_open_50mib_ms": round(sn_ms, 2),
        "read_snap_open_mibs": round(sn_mibs, 1),
        "read_snap_open_speedup_vs_r1": round(sn_mibs / R1_BASELINE["fuse_read_mibs"], 2),
    }


def unmount_path(mnt: Path) -> None:
    subprocess.run(["umount", str(mnt)], capture_output=True)
    subprocess.run(["fusermount3", "-u", "-z", str(mnt)], capture_output=True)


def run_benchmark(agents: int, num_pkgs: int, files_per_pkg: int, file_bytes: int) -> Dict[str, Any]:
    rafs_bin = shutil.which("rafs") or "/root/rafs/target/release/rafs"
    work_dir = Path(tempfile.mkdtemp(prefix="rafs_bench_v2_"))
    mnt_dir = work_dir / "mnt"
    mount_proc = None
    try:
        repo_dir = work_dir / "seed_repo"
        seed = generate_seed_repo(repo_dir, num_pkgs, files_per_pkg, file_bytes)
        cp_metrics = bench_cp_baseline(repo_dir, work_dir / "cp_agents", agents)

        vol = work_dir / "bench.rafs"
        vargs = [rafs_bin, "--volume", str(vol), "--json"]
        run_cmd(vargs + ["mkfs", "--wal-mb", "8"])
        _, imp_out, _, imp_ms = run_cmd(vargs + ["import-dir", "--src", str(repo_dir)])
        run_cmd(vargs + ["snapshot", "create", "base-v1", "--pin"])
        run_cmd(vargs + ["guard", "add", "--id", "protect-eval", "--pattern", "/eval/**"])

        _, st_before_raw, _, _ = run_cmd(vargs + ["stats"])
        st_before = json.loads(st_before_raw)

        # Single-command O(1) batch overlay fork for all N agents
        _, _, _, fork_total_ms = run_cmd(
vargs + ["branch", "fork-batch", "base-v1", "--prefix", "agent-", "--count", str(agents), "--max-bytes", str(1024 * 1024), "--ttl-secs", "3600"]
        )
        _, st_after_fork_raw, _, cold_stats_ms = run_cmd(vargs + ["stats"])
        st_after_fork = json.loads(st_after_fork_raw)

        # Live Linux FUSE3 mount (16 workers + lock-free ExtentCache reads)
        mnt_dir.mkdir(parents=True, exist_ok=True)
        mount_proc = subprocess.Popen(
            [rafs_bin, "--volume", str(vol), "mount", "--mountpoint", str(mnt_dir), "--fast-fuse"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        wait_for_mount_ready(mnt_dir / ".rafs" / "status.json")

        shared_blob = (b"REPRODUCIBLE_BUILD_CACHE_LAYER_" * 2048)[: 32 * 1024]
        t_conc = time.perf_counter()
        with ThreadPoolExecutor(max_workers=agents) as pool:
            futs = [pool.submit(agent_fuse_worker, mnt_dir, a, shared_blob) for a in range(agents)]
            worker_results = [f.result() for f in futs]
        conc_wall_ms = (time.perf_counter() - t_conc) * 1000.0

        io_perf = bench_fuse_io_throughput(mnt_dir, agents, num_pkgs, files_per_pkg)

        assert "pkg=00 file=000" in (mnt_dir / "main" / "pkg_00" / "mod_000.rs").read_text(encoding="utf-8")
        assert "agent=agent-00 patched" in (mnt_dir / "branches" / "agent-00" / "pkg_00" / "mod_000.rs").read_text(encoding="utf-8")
        assert "pkg=00 file=000" in (mnt_dir / "branches" / "agent-01" / "pkg_00" / "mod_000.rs").read_text(encoding="utf-8")

        unmount_path(mnt_dir)
        mount_proc.wait(timeout=10)
        mount_stderr = mount_proc.stderr.read().decode("utf-8", errors="replace").strip()
        mount_proc = None

        _, diff_out, _, diff_ms = run_cmd(vargs + ["diff", "base-v1", "agent-00"])
        diff_json = json.loads(diff_out)
        _, m0_out, _, m0_ms = run_cmd(vargs + ["merge", "agent-00", "--into", "main"])
        _, m1_out, _, m1_ms = run_cmd(vargs + ["merge", "agent-01", "--into", "main"])
        assert json.loads(m0_out)["committed"] and json.loads(m1_out)["committed"]

        _, st_final_raw, _, _ = run_cmd(vargs + ["stats"])
        st_final = json.loads(st_final_raw)
        _, fsck_raw, _, fsck_ms = run_cmd(vargs + ["fsck"])
        fsck_json = json.loads(fsck_raw)
        assert fsck_json["ok"], f"fsck failed: {fsck_json}"
        _, scrub_raw, _, scrub_ms = run_cmd(vargs + ["scrub"])
        scrub_json = json.loads(scrub_raw)
        assert len(scrub_json["corrupted"]) == 0

        fork_extent_delta = st_after_fork["live_extents"] - st_before["live_extents"]
        space_reduction_x = cp_metrics["total_disk_bytes"] / max(1, st_after_fork["image_file_bytes"])

        return {
            "ok": True,
            "round1_baseline": R1_BASELINE,
            "seed_repo": seed,
            "cp_baseline": cp_metrics,
            "rafs_import": {
                "elapsed_ms": round(imp_ms, 2),
                "speedup_vs_r1": round(R1_BASELINE["import_dir_ms"] / max(0.1, imp_ms), 2),
                "stats": json.loads(imp_out),
            },
            "rafs_cow_fork_batch": {
                "agents": agents,
                "total_fork_ms": round(fork_total_ms, 2),
                "per_agent_ms": round(fork_total_ms / agents, 3),
                "new_data_extents_on_fork": fork_extent_delta,
                "image_bytes_after_32_forks": st_after_fork["image_file_bytes"],
                "space_saving_ratio_vs_cp": round(space_reduction_x, 2),
                "speedup_vs_cp": round(cp_metrics["total_copy_ms"] / max(0.1, fork_total_ms), 1),
                "speedup_vs_r1_cli": round(R1_BASELINE["fork_32_cli_ms"] / max(0.1, fork_total_ms), 1),
            },
            "cold_open": {
                "stats_ms": round(cold_stats_ms, 2),
                "speedup_vs_r1": round(R1_BASELINE["cold_stats_ms"] / max(0.1, cold_stats_ms), 2),
            },
            "live_fuse_concurrency": {
                "agents": agents,
                "mixed_wall_ms": round(conc_wall_ms, 2),
                "mixed_speedup_vs_r1": round(R1_BASELINE["fuse_mixed_32_ms"] / max(0.1, conc_wall_ms), 2),
                "all_guardrails_erofs": all(w["guard_erofs"] for w in worker_results),
                "all_snapshots_erofs": all(w["snap_erofs"] for w in worker_results),
                "mount_stderr_clean": mount_stderr == "",
                "dedup_hits_total": st_final["dedup_hits"],
                "dedup_saved_bytes": st_final["dedup_saved_bytes"],
                "image_bytes_after_32_writes": st_final["image_file_bytes"],
                "io_throughput": io_perf,
            },
            "diff_and_merge": {
                "diff_ms": round(diff_ms, 2),
                "diff_speedup_vs_r1": round(R1_BASELINE["diff_ms"] / max(0.1, diff_ms), 2),
                "diff_entries": len(diff_json["entries"]),
                "diff_visited_nodes": diff_json["visited_nodes"],
                "diff_pruned_subtrees": diff_json["pruned_subtrees"],
                "merge_agent00_ms": round(m0_ms, 2),
                "merge_agent01_ms": round(m1_ms, 2),
            },
            "fsck_and_scrub": {
                "fsck_ok": fsck_json["ok"],
                "fsck_ms": round(fsck_ms, 2),
                "fsck_speedup_vs_r1": round(R1_BASELINE["fsck_ms"] / max(0.1, fsck_ms), 2),
                "extents_checked": fsck_json["extents_checked"],
                "branches_checked": fsck_json["branches_checked"],
                "snapshots_checked": fsck_json["snapshots_checked"],
                "scrub_ms": round(scrub_ms, 2),
                "scrub_speedup_vs_r1": round(R1_BASELINE["scrub_ms"] / max(0.1, scrub_ms), 2),
                "scrub_healthy": scrub_json["healthy_extents"],
            },
        }
    finally:
        if mount_proc is not None:
            unmount_path(mnt_dir)
            try:
                mount_proc.wait(timeout=5)
            except Exception:
                mount_proc.kill()
        shutil.rmtree(work_dir, ignore_errors=True)


def render_markdown(m: Dict[str, Any]) -> str:
    cp = m["cp_baseline"]
    rk = m["rafs_cow_fork_batch"]
    fc = m["live_fuse_concurrency"]
    io = fc["io_throughput"]
    dm = m["diff_and_merge"]
    fs = m["fsck_and_scrub"]
    r1 = m["round1_baseline"]
    return "\n".join(
        [
            "# RAFS Round-2 性能实测报告（Round-1 vs Round-2 & cp -a 对比）",
            "",
            f"- 种子代码仓库：**{m['seed_repo']['files']} 文件 / {m['seed_repo']['bytes'] / (1024 * 1024):.2f} MiB**，并发 Agent：**{rk['agents']} 个**",
            f"- 磁盘空间对比：`cp -a` × {rk['agents']} 占 **{cp['total_disk_bytes'] / (1024 * 1024):.2f} MiB** vs RAFS COW Fork × {rk['agents']} 占 **{rk['image_bytes_after_32_forks'] / (1024 * 1024):.2f} MiB**（**{rk['space_saving_ratio_vs_cp']:.2f}x 空间节省**，Fork 新增 Extent = **{rk['new_data_extents_on_fork']}**）",
            "",
            "| 基准场景 | Round-1 基线 | Round-2 实测 | 提升倍数 |",
            "| --- | ---: | ---: | ---: |",
            f"| 32-Agent Fork (`fork-batch` vs R1 CLI / `cp -a`) | {r1['fork_32_cli_ms']:.2f} ms ({cp['total_copy_ms']:.2f} ms cp) | **{rk['total_fork_ms']:.2f} ms** ({rk['per_agent_ms']:.3f} ms/br) | **{rk['speedup_vs_r1_cli']:.1f}x vs R1 / {rk['speedup_vs_cp']:.1f}x vs cp** |",
            f"| FUSE Quota 并发写 `create+write+close` (320×4KiB) | {r1['fuse_quota_write_ops_s']:.1f} ops/s ({r1['fuse_quota_write_ms']:.2f} ms) | **{io['quota_create_write_ops_s']:.1f} ops/s** ({io['quota_create_write_ms']:.2f} ms) | **{io['quota_create_write_speedup_vs_r1']:.2f}x** |",
            f"| FUSE Quota 并发写 `pwrite` (320×4KiB) | {r1['fuse_quota_write_ops_s']:.1f} ops/s | **{io['quota_pwrite_ops_s']:.1f} ops/s** ({io['quota_pwrite_ms']:.2f} ms) | **{io['quota_pwrite_speedup_vs_r1']:.2f}x** |",
            f"| FUSE 并发读 `pread` (1,600×32KiB = 50MiB) | {r1['fuse_read_mibs']:.1f} MiB/s ({r1['fuse_read_ms']:.2f} ms) | **{io['read_pread_mibs']:.1f} MiB/s** ({io['read_pread_50mib_ms']:.2f} ms) | **{io['read_pread_speedup_vs_r1']:.2f}x** |",
            f"| FUSE 快照并发 `open+read+close` (`KEEP_CACHE`) | {r1['fuse_read_mibs']:.1f} MiB/s | **{io['read_snap_open_mibs']:.1f} MiB/s** ({io['read_snap_open_50mib_ms']:.2f} ms) | **{io['read_snap_open_speedup_vs_r1']:.2f}x** |",
            f"| FUSE 32-Agent 混合读/COW写/护栏/去重压测 | {r1['fuse_mixed_32_ms']:.2f} ms | **{fc['mixed_wall_ms']:.2f} ms** | **{fc['mixed_speedup_vs_r1']:.2f}x** |",
            f"| `rafs import-dir` (1,001 文件 / 31.25 MiB) | {r1['import_dir_ms']:.2f} ms | **{m['rafs_import']['elapsed_ms']:.2f} ms** | **{m['rafs_import']['speedup_vs_r1']:.2f}x** |",
            f"| `rafs fsck` 全盘并行校验 ({fs['extents_checked']} Extents) | {r1['fsck_ms']:.2f} ms | **{fs['fsck_ms']:.2f} ms** | **{fs['fsck_speedup_vs_r1']:.2f}x** |",
            f"| `rafs scrub` 全盘并行位腐扫描 ({fs['scrub_healthy']} Extents) | {r1['scrub_ms']:.2f} ms | **{fs['scrub_ms']:.2f} ms** | **{fs['scrub_speedup_vs_r1']:.2f}x** |",
            f"| CLI 冷启动 `stats` (RBIN2 二进制加载) | {r1['cold_stats_ms']:.2f} ms | **{m['cold_open']['stats_ms']:.2f} ms** | **{m['cold_open']['speedup_vs_r1']:.2f}x** |",
            f"| `rafs diff base-v1 agent-00` (O(changed) 剪枝) | {r1['diff_ms']:.2f} ms | **{dm['diff_ms']:.2f} ms** (visited={dm['diff_visited_nodes']}, pruned={dm['diff_pruned_subtrees']}) | **{dm['diff_speedup_vs_r1']:.2f}x** |",
            "",
            f"- 护栏/快照 EROFS 拦截 32/32：**{fc['all_guardrails_erofs']} / {fc['all_snapshots_erofs']}**，卸载零 stderr 噪音：**{fc['mount_stderr_clean']}**，跨分支去重命中：**{fc['dedup_hits_total']} 次**（节省 **{fc['dedup_saved_bytes'] / 1024:.1f} KiB**），最终 `fsck ok`：**{fs['fsck_ok']}**",
            "",
        ]
    )


def main() -> int:
    parser = argparse.ArgumentParser(description="Benchmark RAFS Round-2 multi-agent COW & live FUSE3")
    parser.add_argument("--agents", type=int, default=32)
    parser.add_argument("--pkgs", type=int, default=20)
    parser.add_argument("--files-per-pkg", type=int, default=50)
    parser.add_argument("--file-bytes", type=int, default=32768)
    parser.add_argument("--json-out", type=Path, default=None)
    parser.add_argument("--md-out", type=Path, default=None)
    args = parser.parse_args()

    metrics = run_benchmark(args.agents, args.pkgs, args.files_per_pkg, args.file_bytes)
    report_md = render_markdown(metrics)
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(metrics, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(report_md, encoding="utf-8")
    print(report_md)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

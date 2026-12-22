#!/usr/bin/env python3
"""Pure-functional Round-4 live benchmark suite for RAFS (0 classes)."""

import argparse
import concurrent.futures
import json
import os
import platform
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

R3_BASELINES = {
    "branch_delete_8k_ms": 488.33,
    "snapshot_delete_8k_ms": 441.83,
    "lease_reap_8k_ms": 453.23,
    "salvage_8k_ms": 304.50,
    "durable_50x_pure_fsync_ms": 525.95,
    "durable_50x_pwrite_fsync_ms": 842.65,
    "durable_16m_write_ms": 975.77,
    "fast_fuse_16m_write_ms": 483.20,
    "fast_fuse_1024x4k_0_4m_ms": 957.25,
    "fast_fuse_1024x4k_4_8m_ms": 2404.37,
    "cold_read_16m_ms": 48.26,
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
    return (time.perf_counter() - t0) * 1000.0, proc.stdout.strip()


def check_fsck(rafs_bin, vol):
    _, out = run_rafs(rafs_bin, ["--json", "fsck", "-v", vol])
    return bool(json.loads(out)["ok"])


def populate_8k_dataset(dst_dir, n_files=1000):
    os.makedirs(dst_dir, exist_ok=True)
    for i in range(n_files):
        buf = bytearray(32768)
        for blk in range(8):
            seed = (i * 8 + blk) & 0xFFFFFFFF
            off = blk * 4096
            buf[off : off + 8] = seed.to_bytes(8, "little")
            buf[off + 8 : off + 16] = (seed ^ 0xA5A55A5A).to_bytes(8, "little")
        with open(os.path.join(dst_dir, f"f_{i:04d}.bin"), "wb") as f:
            f.write(buf)


def mount_branch(rafs_bin, vol, mnt, fast=False):
    os.makedirs(mnt, exist_ok=True)
    cmd = [rafs_bin, "mount", "-v", vol, "--mountpoint", mnt, "--branch", "main"]
    if fast:
        cmd.append("--fast-fuse")
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    deadline = time.time() + 5.0
    while time.time() < deadline:
        if os.path.ismount(mnt):
            return proc
        time.sleep(0.02)
    proc.kill()
    raise RuntimeError(f"mount timed out for {vol}")


def umount_branch(proc, mnt):
    if proc is None:
        return
    subprocess.run(["fusermount3", "-u", mnt], check=False)
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        subprocess.run(["fusermount3", "-u", "-z", mnt], check=False)
        proc.kill()
        proc.wait(timeout=5)


def bench_gc_and_salvage(rafs_bin, tmp_dir):
    src = os.path.join(tmp_dir, "src1000")
    populate_8k_dataset(src, 1000)

    bdel_runs, sdel_runs, reap_runs, reimp_runs = [], [], [], []
    fsck_results = []

    for r in range(3):
        v = os.path.join(tmp_dir, f"gc_bdel_{r}.rafs")
        run_rafs(rafs_bin, ["mkfs", "-v", v])
        run_rafs(rafs_bin, ["branch", "fork", "-v", v, "main", "w1"])
        run_rafs(rafs_bin, ["import-dir", "-v", v, "--branch", "w1", "--src", src, "--prefix", "/d"])
        dt_bd, _ = run_rafs(rafs_bin, ["branch", "delete", "-v", v, "w1"])
        bdel_runs.append(dt_bd)
        run_rafs(rafs_bin, ["branch", "fork", "-v", v, "main", "w2"])
        dt_ri, _ = run_rafs(rafs_bin, ["import-dir", "-v", v, "--branch", "w2", "--src", src, "--prefix", "/d2"])
        reimp_runs.append(dt_ri)
        fsck_results.append(check_fsck(rafs_bin, v))

        vs = os.path.join(tmp_dir, f"gc_sdel_{r}.rafs")
        run_rafs(rafs_bin, ["mkfs", "-v", vs])
        run_rafs(rafs_bin, ["branch", "fork", "-v", vs, "main", "sw"])
        run_rafs(rafs_bin, ["import-dir", "-v", vs, "--branch", "sw", "--src", src, "--prefix", "/d"])
        run_rafs(rafs_bin, ["snapshot", "create", "-v", vs, "--branch", "sw", "s1"])
        run_rafs(rafs_bin, ["branch", "delete", "-v", vs, "sw"])
        dt_sd, _ = run_rafs(rafs_bin, ["snapshot", "delete", "-v", vs, "s1"])
        sdel_runs.append(dt_sd)
        fsck_results.append(check_fsck(rafs_bin, vs))

    reap_vols = []
    for r in range(3):
        vr = os.path.join(tmp_dir, f"gc_reap_{r}.rafs")
        run_rafs(rafs_bin, ["mkfs", "-v", vr])
        run_rafs(rafs_bin, ["branch", "fork", "-v", vr, "main", "lw"])
        run_rafs(rafs_bin, ["lease", "set", "-v", vr, "--ttl-secs", "1", "lw"])
        run_rafs(rafs_bin, ["import-dir", "-v", vr, "--branch", "lw", "--src", src, "--prefix", "/d"])
        reap_vols.append(vr)
    time.sleep(1.2)
    for vr in reap_vols:
        dt_rp, _ = run_rafs(rafs_bin, ["lease", "reap", "-v", vr])
        reap_runs.append(dt_rp)
        fsck_results.append(check_fsck(rafs_bin, vr))

    v_sal = os.path.join(tmp_dir, "salv8k.rafs")
    run_rafs(rafs_bin, ["mkfs", "-v", v_sal])
    run_rafs(rafs_bin, ["import-dir", "-v", v_sal, "--branch", "main", "--src", src, "--prefix", "/data"])
    run_rafs(rafs_bin, ["snapshot", "create", "-v", v_sal, "--branch", "main", "s1"])
    salv_runs = []
    for r in range(3):
        out_dir = os.path.join(tmp_dir, f"salv_out_{r}")
        dt_sv, out_j = run_rafs(rafs_bin, ["--json", "salvage", "-v", v_sal, "--ref", "main", "--out", out_dir])
        rep = json.loads(out_j)
        assert len(rep["salvaged_files"]) == 1000 and len(rep["skipped_corrupted"]) == 0
        salv_runs.append(dt_sv)
    bi_ms = min(run_rafs(rafs_bin, ["--json", "branch", "inspect", "-v", v_sal, "main"])[0] for _ in range(3))
    si_ms = min(run_rafs(rafs_bin, ["--json", "snapshot", "inspect", "-v", v_sal, "s1"])[0] for _ in range(3))
    fsck_results.append(check_fsck(rafs_bin, v_sal))

    return {
        "vol_8k_path": v_sal,
        "branch_delete_8k_min_ms": round(min(bdel_runs), 2),
        "snapshot_delete_8k_min_ms": round(min(sdel_runs), 2),
        "lease_reap_8k_min_ms": round(min(reap_runs), 2),
        "reimport_8k_freed_min_ms": round(min(reimp_runs), 2),
        "salvage_8k_min_ms": round(min(salv_runs), 2),
        "branch_inspect_8k_min_ms": round(bi_ms, 2),
        "snapshot_inspect_8k_min_ms": round(si_ms, 2),
        "all_fsck_ok": all(fsck_results),
    }


def write_all_1m(fd, payload):
    mv = memoryview(payload)
    written = 0
    while written < len(payload):
        written += os.write(fd, mv[written : written + 1024 * 1024])


def bench_fuse_io(rafs_bin, tmp_dir, vol_8k_path):
    mnt = os.path.join(tmp_dir, "mnt")
    payload16m = os.urandom(16 * 1024 * 1024)
    chunk4k = os.urandom(4096)
    fsck_results = []

    # 1. Durable 50x pure fsync & 50x (4KiB pwrite + fsync) on 8,000-extent volume
    v_fsync = os.path.join(tmp_dir, "fsync8k.rafs")
    shutil.copy2(vol_8k_path, v_fsync)
    proc = mount_branch(rafs_bin, v_fsync, mnt, fast=False)
    try:
        fd = os.open(os.path.join(mnt, "fsync_target.bin"), os.O_CREAT | os.O_RDWR | os.O_TRUNC, 0o644)
        os.pwrite(fd, chunk4k, 0)
        os.fsync(fd)
        pure_runs = []
        for _ in range(3):
            t0 = time.perf_counter()
            for _ in range(50):
                os.fsync(fd)
            pure_runs.append((time.perf_counter() - t0) * 1000.0)
        t0 = time.perf_counter()
        for i in range(50):
            os.pwrite(fd, chunk4k, i * 4096)
            os.fsync(fd)
        pwrite_fsync_ms = (time.perf_counter() - t0) * 1000.0
        os.close(fd)
    finally:
        umount_branch(proc, mnt)
    fsck_results.append(check_fsck(rafs_bin, v_fsync))

    # 2. Durable 16 MiB sequential write (best of 3)
    dur16_runs = []
    for r in range(3):
        v = os.path.join(tmp_dir, f"dur16_{r}.rafs")
        run_rafs(rafs_bin, ["mkfs", "-v", v, "--no-dedup"])
        proc = mount_branch(rafs_bin, v, mnt, fast=False)
        try:
            fd = os.open(os.path.join(mnt, "seq16m.bin"), os.O_CREAT | os.O_RDWR | os.O_TRUNC, 0o644)
            t0 = time.perf_counter()
            write_all_1m(fd, payload16m)
            dur16_runs.append((time.perf_counter() - t0) * 1000.0)
            os.close(fd)
        finally:
            umount_branch(proc, mnt)
        fsck_results.append(check_fsck(rafs_bin, v))

    # 3. --fast-fuse 16 MiB sequential write (best of 3) + cold-cache 16 MiB sequential read
    fast16_runs = []
    v_read = None
    for r in range(3):
        v = os.path.join(tmp_dir, f"fast16_{r}.rafs")
        run_rafs(rafs_bin, ["mkfs", "-v", v, "--no-dedup"])
        proc = mount_branch(rafs_bin, v, mnt, fast=True)
        try:
            fd = os.open(os.path.join(mnt, "seq16m.bin"), os.O_CREAT | os.O_RDWR | os.O_TRUNC, 0o644)
            t0 = time.perf_counter()
            write_all_1m(fd, payload16m)
            fast16_runs.append((time.perf_counter() - t0) * 1000.0)
            os.close(fd)
        finally:
            umount_branch(proc, mnt)
        fsck_results.append(check_fsck(rafs_bin, v))
        v_read = v

    cold_read_runs = []
    for _ in range(3):
        proc = mount_branch(rafs_bin, v_read, mnt, fast=False)
        try:
            t0 = time.perf_counter()
            with open(os.path.join(mnt, "seq16m.bin"), "rb") as f:
                got = f.read()
            cold_read_runs.append((time.perf_counter() - t0) * 1000.0)
            assert got == payload16m
        finally:
            umount_branch(proc, mnt)

    # 4. --fast-fuse 1,024 x 4 KiB streaming writes (0->4 MiB and 4->8 MiB)
    v_str = os.path.join(tmp_dir, "stream4k.rafs")
    run_rafs(rafs_bin, ["mkfs", "-v", v_str, "--no-dedup"])
    proc = mount_branch(rafs_bin, v_str, mnt, fast=True)
    try:
        fd = os.open(os.path.join(mnt, "stream.bin"), os.O_CREAT | os.O_RDWR | os.O_TRUNC, 0o644)
        t0 = time.perf_counter()
        for i in range(1024):
            os.pwrite(fd, chunk4k, i * 4096)
        dt_0_4m = (time.perf_counter() - t0) * 1000.0
        t0 = time.perf_counter()
        for i in range(1024, 2048):
            os.pwrite(fd, chunk4k, i * 4096)
        dt_4_8m = (time.perf_counter() - t0) * 1000.0
        os.close(fd)
    finally:
        umount_branch(proc, mnt)
    fsck_results.append(check_fsck(rafs_bin, v_str))

    # 5. Durable 32-thread concurrent streaming writes (32 x 64 x 4 KiB = 2,048 writes)
    v_32 = os.path.join(tmp_dir, "dur32t.rafs")
    run_rafs(rafs_bin, ["mkfs", "-v", v_32, "--no-dedup"])
    proc = mount_branch(rafs_bin, v_32, mnt, fast=False)
    try:
        def worker(tid):
            p = os.path.join(mnt, f"ag_{tid:02d}.bin")
            fd_w = os.open(p, os.O_CREAT | os.O_RDWR | os.O_TRUNC, 0o644)
            for i in range(64):
                os.pwrite(fd_w, chunk4k, i * 4096)
            os.close(fd_w)

        t0 = time.perf_counter()
        with concurrent.futures.ThreadPoolExecutor(max_workers=32) as ex:
            list(ex.map(worker, range(32)))
        dur_32t_ms = (time.perf_counter() - t0) * 1000.0
    finally:
        umount_branch(proc, mnt)
    fsck_results.append(check_fsck(rafs_bin, v_32))

    return {
        "durable_50x_pure_fsync_min_ms": round(min(pure_runs), 2),
        "durable_50x_pwrite_fsync_ms": round(pwrite_fsync_ms, 2),
        "durable_16m_write_min_ms": round(min(dur16_runs), 2),
        "durable_16m_write_mibs": round(16.0 / (min(dur16_runs) / 1000.0), 1),
        "fast_fuse_16m_write_min_ms": round(min(fast16_runs), 2),
        "fast_fuse_16m_write_mibs": round(16.0 / (min(fast16_runs) / 1000.0), 1),
        "fast_fuse_1024x4k_0_4m_ms": round(dt_0_4m, 2),
        "fast_fuse_1024x4k_4_8m_ms": round(dt_4_8m, 2),
        "durable_32t_2048x4k_ms": round(dur_32t_ms, 2),
        "durable_32t_writes_per_sec": round(2048.0 / (dur_32t_ms / 1000.0), 1),
        "cold_read_16m_min_ms": round(min(cold_read_runs), 2),
        "cold_read_16m_mibs": round(16.0 / (min(cold_read_runs) / 1000.0), 1),
        "all_fsck_ok": all(fsck_results),
    }


def render_markdown(report):
    b = report["r3_baselines"]
    g = report["gc_and_salvage"]
    f = report["fuse_io"]
    rows = [
        ("Durable FUSE3 `50× pure fsync(fd)` (8k-extent vol)", f"{b['durable_50x_pure_fsync_ms']:.2f} ms", f"**{f['durable_50x_pure_fsync_min_ms']:.2f} ms**", f"**{b['durable_50x_pure_fsync_ms']/f['durable_50x_pure_fsync_min_ms']:.2f}x**"),
        ("`branch delete` (free 8,000 unique extents)", f"{b['branch_delete_8k_ms']:.2f} ms", f"**{g['branch_delete_8k_min_ms']:.2f} ms**", f"**{b['branch_delete_8k_ms']/g['branch_delete_8k_min_ms']:.2f}x**"),
        ("`snapshot delete` (free 8,000 unique extents)", f"{b['snapshot_delete_8k_ms']:.2f} ms", f"**{g['snapshot_delete_8k_min_ms']:.2f} ms**", f"**{b['snapshot_delete_8k_ms']/g['snapshot_delete_8k_min_ms']:.2f}x**"),
        ("`lease reap` (free 8,000 unique extents)", f"{b['lease_reap_8k_ms']:.2f} ms", f"**{g['lease_reap_8k_min_ms']:.2f} ms**", f"**{b['lease_reap_8k_ms']/g['lease_reap_8k_min_ms']:.2f}x**"),
        ("Durable FUSE3 `50× (4 KiB pwrite + fsync)` (8k vol)", f"{b['durable_50x_pwrite_fsync_ms']:.2f} ms", f"**{f['durable_50x_pwrite_fsync_ms']:.2f} ms**", f"**{b['durable_50x_pwrite_fsync_ms']/f['durable_50x_pwrite_fsync_ms']:.2f}x**"),
        ("Durable FUSE3 `16 MiB` sequential write (`RWAL2`)", f"{b['durable_16m_write_ms']:.2f} ms", f"**{f['durable_16m_write_min_ms']:.2f} ms** ({f['durable_16m_write_mibs']:.1f} MiB/s)", f"**{b['durable_16m_write_ms']/f['durable_16m_write_min_ms']:.2f}x**"),
        ("`--fast-fuse` `1,024×4 KiB` streaming (`4->8 MiB`)", f"{b['fast_fuse_1024x4k_4_8m_ms']:.2f} ms", f"**{f['fast_fuse_1024x4k_4_8m_ms']:.2f} ms**", f"**{b['fast_fuse_1024x4k_4_8m_ms']/f['fast_fuse_1024x4k_4_8m_ms']:.2f}x**"),
        ("`rafs salvage` (1,000×32 KiB / 8,000 extents)", f"{b['salvage_8k_ms']:.2f} ms", f"**{g['salvage_8k_min_ms']:.2f} ms**", f"**{b['salvage_8k_ms']/g['salvage_8k_min_ms']:.2f}x**"),
        ("`--fast-fuse` `16 MiB` sequential write (1 MiB FUSE)", f"{b['fast_fuse_16m_write_ms']:.2f} ms", f"**{f['fast_fuse_16m_write_min_ms']:.2f} ms** ({f['fast_fuse_16m_write_mibs']:.1f} MiB/s)", f"**{b['fast_fuse_16m_write_ms']/f['fast_fuse_16m_write_min_ms']:.2f}x**"),
        ("`--fast-fuse` `1,024×4 KiB` streaming (`0->4 MiB`)", f"{b['fast_fuse_1024x4k_0_4m_ms']:.2f} ms", f"**{f['fast_fuse_1024x4k_0_4m_ms']:.2f} ms**", f"**{b['fast_fuse_1024x4k_0_4m_ms']/f['fast_fuse_1024x4k_0_4m_ms']:.2f}x**"),
        ("Cold-cache `16 MiB` FUSE3 sequential read", f"{b['cold_read_16m_ms']:.2f} ms", f"**{f['cold_read_16m_min_ms']:.2f} ms** ({f['cold_read_16m_mibs']:.1f} MiB/s)", f"**{b['cold_read_16m_ms']/f['cold_read_16m_min_ms']:.2f}x**"),
        ("Durable FUSE3 32T streaming (`2,048×4 KiB`, `RWAL2`)", "—", f"**{f['durable_32t_2048x4k_ms']:.2f} ms** ({f['durable_32t_writes_per_sec']:.1f} writes/s)", "—"),
    ]
    lines = [
        f"# RAFS Round-4 Live Benchmark Report ({report['host']}, {report['kernel']}, {report['cpus']} CPUs)",
        "",
        "| Benchmark Scenario | Round-3 Baseline | Round-4 Measured | Speedup |",
        "| --- | ---: | ---: | ---: |",
    ]
    for name, b_s, r4_s, sp_s in rows:
        lines.append(f"| {name} | {b_s} | {r4_s} | {sp_s} |")
    lines.extend([
        "",
        f"- `branch inspect` / `snapshot inspect` (8,000 extents): `{g['branch_inspect_8k_min_ms']:.2f} ms` / `{g['snapshot_inspect_8k_min_ms']:.2f} ms`",
        f"- Re-import 8,000 extents onto coalesced freed slots: `{g['reimport_8k_freed_min_ms']:.2f} ms`",
        f"- All post-benchmark `fsck` checks: `gc_and_salvage={g['all_fsck_ok']}`, `fuse_io={f['all_fsck_ok']}`",
        "",
    ])
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description="RAFS Round-4 live benchmark suite")
    parser.add_argument("--rafs", default="/usr/local/bin/rafs")
    parser.add_argument("--json-out", default=None)
    parser.add_argument("--md-out", default=None)
    args = parser.parse_args()

    tmp_dir = tempfile.mkdtemp(prefix="rafs_bench_r4_")
    try:
        gc = bench_gc_and_salvage(args.rafs, tmp_dir)
        vol_8k = gc.pop("vol_8k_path")
        fuse = bench_fuse_io(args.rafs, tmp_dir, vol_8k)
        report = {
            "host": platform.node(),
            "kernel": platform.release(),
            "cpus": os.cpu_count(),
            "r3_baselines": R3_BASELINES,
            "gc_and_salvage": gc,
            "fuse_io": fuse,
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

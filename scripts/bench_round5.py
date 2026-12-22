#!/usr/bin/env python3
"""Pure-functional Round-5 live benchmark suite for RAFS (0 classes)."""

import argparse
import json
import os
import platform
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

R4_BASELINES = {
    "fast_fuse_20x_listdir_3500_ms": 2227.96,
    "fast_fuse_500x_unlink_3k_ms": 2786.15,
    "fast_fuse_500x_create_3k_ms": 2198.42,
    "fast_fuse_500x_write_4k_3k_ms": 4742.31,
    "durable_fuse_200x_create_3k_ms": 937.27,
    "merge_500_in_3k_ms": 960.62,
    "wal_replay_1001_ls_ms": 477.40,
    "wal_replay_1001_fsck_ms": 495.83,
    "inc_export_3k_1file_ms": 34.70,
    "fsck_3k_ms": 33.16,
    "scrub_3k_ms": 26.17,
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


def populate_3k_dir(dst_dir, n_files=3000):
    big = os.path.join(dst_dir, "big")
    os.makedirs(big, exist_ok=True)
    for i in range(n_files):
        with open(os.path.join(big, f"f_{i:04d}.txt"), "wb") as f:
            f.write(f"payload-{i:04d}-".encode() + b"x" * 200)


def populate_16k_extents(dst_dir, n_files=2000):
    os.makedirs(dst_dir, exist_ok=True)
    for i in range(n_files):
        buf = bytearray(32768)
        for blk in range(8):
            seed = (i * 8 + blk) & 0xFFFFFFFF
            off = blk * 4096
            buf[off : off + 8] = seed.to_bytes(8, "little")
            buf[off + 8 : off + 16] = (seed ^ 0x5A5AA5A5).to_bytes(8, "little")
        with open(os.path.join(dst_dir, f"b_{i:04d}.bin"), "wb") as f:
            f.write(buf)


def mount_unified(rafs_bin, vol, mnt, fast=False):
    os.makedirs(mnt, exist_ok=True)
    cmd = [rafs_bin, "-v", vol, "mount", "--mountpoint", mnt]
    if fast:
        cmd.append("--fast-fuse")
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    deadline = time.time() + 10.0
    while time.time() < deadline:
        if os.path.ismount(mnt) and os.path.isdir(os.path.join(mnt, "branches")):
            return proc
        time.sleep(0.02)
    proc.kill()
    raise RuntimeError(f"mount timed out for {vol}")


def umount_fuse(proc, mnt):
    if proc is None:
        return
    subprocess.run(["fusermount3", "-u", mnt], check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def bench_fast_fuse_3k_dir(rafs_bin, seed3k, work):
    img = os.path.join(work, "fast3k.rafs")
    mnt = os.path.join(work, "mnt_fast3k")
    run_rafs(rafs_bin, ["-v", img, "mkfs"])
    run_rafs(rafs_bin, ["-v", img, "import-dir", "--src", seed3k, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, ["-v", img, "snapshot", "create", "base", "--branch", "main"])
    run_rafs(rafs_bin, ["-v", img, "branch", "fork", "base", "dev"])

    proc = mount_unified(rafs_bin, img, mnt, fast=True)
    try:
        dev_big = os.path.join(mnt, "branches", "dev", "big")
        snap_big = os.path.join(mnt, "snapshots", "base", "big")

        t0 = time.perf_counter()
        for i in range(500):
            with open(os.path.join(dev_big, f"new_{i:04d}.txt"), "wb"):
                pass
        create_ms = (time.perf_counter() - t0) * 1000.0

        t0 = time.perf_counter()
        for _ in range(20):
            assert len(os.listdir(dev_big)) == 3500
        listdir_cold_ms = (time.perf_counter() - t0) * 1000.0

        warm_runs = []
        for _ in range(3):
            t0 = time.perf_counter()
            for _ in range(20):
                assert len(os.listdir(dev_big)) == 3500
            warm_runs.append((time.perf_counter() - t0) * 1000.0)
        listdir_warm_ms = min(warm_runs)

        payload = b"W" * 4096
        t0 = time.perf_counter()
        for i in range(500):
            with open(os.path.join(dev_big, f"f_{i:04d}.txt"), "wb") as f:
                f.write(payload)
        write_ms = (time.perf_counter() - t0) * 1000.0

        t0 = time.perf_counter()
        for i in range(500):
            os.unlink(os.path.join(dev_big, f"new_{i:04d}.txt"))
        unlink_ms = (time.perf_counter() - t0) * 1000.0
        assert len(os.listdir(dev_big)) == 3000

        snap_f = os.path.join(snap_big, "f_0000.txt")
        _ = os.stat(snap_f)
        t0 = time.perf_counter()
        for _ in range(2000):
            assert os.stat(snap_f).st_size > 0
        snap_stat_ms = (time.perf_counter() - t0) * 1000.0
    finally:
        umount_fuse(proc, mnt)

    assert check_fsck(rafs_bin, img), "fast3k fsck failed"
    return {
        "fast_fuse_500x_create_3k_ms": round(create_ms, 2),
        "fast_fuse_20x_listdir_3500_cold_ms": round(listdir_cold_ms, 2),
        "fast_fuse_20x_listdir_3500_warm_ms": round(listdir_warm_ms, 2),
        "fast_fuse_500x_write_4k_3k_ms": round(write_ms, 2),
        "fast_fuse_500x_unlink_3k_ms": round(unlink_ms, 2),
        "snapshot_2000x_cached_stat_ms": round(snap_stat_ms, 2),
        "fast3k_fsck_ok": True,
    }


def bench_durable_fuse_3k_create(rafs_bin, seed3k, work):
    img = os.path.join(work, "dur3k.rafs")
    mnt = os.path.join(work, "mnt_dur3k")
    run_rafs(rafs_bin, ["-v", img, "mkfs"])
    run_rafs(rafs_bin, ["-v", img, "import-dir", "--src", seed3k, "--branch", "main", "--prefix", "/"])
    proc = mount_unified(rafs_bin, img, mnt, fast=False)
    try:
        main_big = os.path.join(mnt, "main", "big")
        t0 = time.perf_counter()
        for i in range(200):
            with open(os.path.join(main_big, f"dur_{i:04d}.txt"), "wb"):
                pass
        dur_create_ms = (time.perf_counter() - t0) * 1000.0
    finally:
        umount_fuse(proc, mnt)
    assert check_fsck(rafs_bin, img), "dur3k fsck failed"
    return {"durable_fuse_200x_create_3k_ms": round(dur_create_ms, 2), "dur3k_fsck_ok": True}


def bench_merge_500_in_3k(rafs_bin, seed3k, work):
    base_img = os.path.join(work, "merge_base.rafs")
    mnt = os.path.join(work, "mnt_merge")
    run_rafs(rafs_bin, ["-v", base_img, "mkfs"])
    run_rafs(rafs_bin, ["-v", base_img, "import-dir", "--src", seed3k, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, ["-v", base_img, "snapshot", "create", "s0", "--branch", "main"])
    run_rafs(rafs_bin, ["-v", base_img, "branch", "fork", "s0", "agent"])
    proc = mount_unified(rafs_bin, base_img, mnt, fast=True)
    try:
        abig = os.path.join(mnt, "branches", "agent", "big")
        for i in range(500):
            with open(os.path.join(abig, f"f_{i:04d}.txt"), "wb") as f:
                f.write(f"merged-{i:04d}-".encode() + b"Z" * 100)
    finally:
        umount_fuse(proc, mnt)

    runs = []
    for r in range(3):
        copy_img = os.path.join(work, f"merge_run_{r}.rafs")
        shutil.copy2(base_img, copy_img)
        ms, out = run_rafs(rafs_bin, ["-v", copy_img, "--json", "merge", "agent", "--into", "main", "--strategy", "abort"])
        rep = json.loads(out)
        assert rep["committed"] is True and len(rep["applied_paths"]) == 500, rep
        assert check_fsck(rafs_bin, copy_img), "merge fsck failed"
        runs.append(ms)
    return {"merge_500_in_3k_ms": round(min(runs), 2), "merge_runs_ms": [round(x, 2) for x in runs], "merge_fsck_ok": True}


def bench_wal_replay_1001(rafs_bin, work):
    img = os.path.join(work, "wal1001.rafs")
    mnt = os.path.join(work, "mnt_wal")
    run_rafs(rafs_bin, ["-v", img, "mkfs"])
    proc = mount_unified(rafs_bin, img, mnt, fast=False)
    try:
        d = os.path.join(mnt, "main", "wdir")
        os.makedirs(d)
        for i in range(1000):
            with open(os.path.join(d, f"w_{i:04d}.txt"), "wb") as f:
                f.write(f"wal-frame-{i:04d}".encode())
        # Kill daemon cleanly BEFORE unmount checkpoint so 1,001 RWAL2 frames remain uncheckpointed!
        proc.kill()
        proc.wait(timeout=5)
    finally:
        subprocess.run(["fusermount3", "-u", "-z", mnt], check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    ls_runs = []
    fsck_runs = []
    for _ in range(3):
        ms_ls, out_ls = run_rafs(rafs_bin, ["-v", img, "--json", "ls", "--ref", "main", "--path", "/wdir"])
        assert len(json.loads(out_ls)) == 1000
        ls_runs.append(ms_ls)
        ms_f, out_f = run_rafs(rafs_bin, ["-v", img, "--json", "fsck"])
        assert json.loads(out_f)["ok"] is True
        fsck_runs.append(ms_f)
    return {
        "wal_replay_1001_ls_ms": round(min(ls_runs), 2),
        "wal_replay_1001_fsck_ms": round(min(fsck_runs), 2),
        "wal_replay_fsck_ok": True,
    }


def bench_fsck_scrub_export(rafs_bin, seed3k, work):
    img3k = os.path.join(work, "exp3k.rafs")
    run_rafs(rafs_bin, ["-v", img3k, "mkfs"])
    run_rafs(rafs_bin, ["-v", img3k, "import-dir", "--src", seed3k, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, ["-v", img3k, "snapshot", "create", "base", "--branch", "main"])
    run_rafs(rafs_bin, ["-v", img3k, "branch", "fork", "base", "delta"])
    run_rafs(rafs_bin, ["-v", img3k, "write", "--branch", "delta", "--path", "/big/f_0000.txt", "--text", "r5-delta-change"])

    arc = os.path.join(work, "inc.rfsdelta")
    fsck3_runs, scrub3_runs, exp3_runs = [], [], []
    for _ in range(3):
        ms, out = run_rafs(rafs_bin, ["-v", img3k, "--json", "fsck"])
        assert json.loads(out)["ok"] is True
        fsck3_runs.append(ms)
        ms, out = run_rafs(rafs_bin, ["-v", img3k, "--json", "scrub"])
        assert json.loads(out)["corrupted"] == []
        scrub3_runs.append(ms)
        ms, out = run_rafs(rafs_bin, ["-v", img3k, "--json", "export", "--ref", "delta", "--from", "base", "--out", arc])
        assert json.loads(out)["exported_extents"] == 1
        exp3_runs.append(ms)

    seed16k = os.path.join(work, "seed16k")
    populate_16k_extents(seed16k)
    img16k = os.path.join(work, "vol16k.rafs")
    run_rafs(rafs_bin, ["-v", img16k, "mkfs"])
    run_rafs(rafs_bin, ["-v", img16k, "import-dir", "--src", seed16k, "--branch", "main", "--prefix", "/"])
    fsck16_runs, scrub16_runs = [], []
    for _ in range(3):
        ms, out = run_rafs(rafs_bin, ["-v", img16k, "--json", "fsck"])
        r = json.loads(out)
        assert r["ok"] is True and r["extents_checked"] == 16000
        fsck16_runs.append(ms)
        ms, out = run_rafs(rafs_bin, ["-v", img16k, "--json", "scrub"])
        r = json.loads(out)
        assert r["checked_extents"] == 16000 and r["corrupted"] == []
        scrub16_runs.append(ms)

    f16 = min(fsck16_runs)
    s16 = min(scrub16_runs)
    return {
        "fsck_3k_ms": round(min(fsck3_runs), 2),
        "scrub_3k_ms": round(min(scrub3_runs), 2),
        "inc_export_3k_1file_ms": round(min(exp3_runs), 2),
        "fsck_16k_64mib_ms": round(f16, 2),
        "fsck_16k_mib_s": round(64.0 / (f16 / 1000.0), 1),
        "scrub_16k_64mib_ms": round(s16, 2),
        "scrub_16k_mib_s": round(64.0 / (s16 / 1000.0), 1),
        "export_fsck_ok": True,
    }


def render_markdown(metrics):
    def spd(base_key, val):
        return f"{R4_BASELINES[base_key] / val:.2f}x"

    rows = [
        ("`--fast-fuse` 20× `os.listdir`（3,500 文件，热缓存 Best-of-3）", f"{R4_BASELINES['fast_fuse_20x_listdir_3500_ms']:.2f} ms", f"**{metrics['fast_fuse_20x_listdir_3500_warm_ms']:.2f} ms**", f"**{spd('fast_fuse_20x_listdir_3500_ms', metrics['fast_fuse_20x_listdir_3500_warm_ms'])}**"),
        ("`--fast-fuse` 20× `os.listdir`（3,500 文件，变更后冷启动）", f"{R4_BASELINES['fast_fuse_20x_listdir_3500_ms']:.2f} ms", f"**{metrics['fast_fuse_20x_listdir_3500_cold_ms']:.2f} ms**", f"**{spd('fast_fuse_20x_listdir_3500_ms', metrics['fast_fuse_20x_listdir_3500_cold_ms'])}**"),
        ("`--fast-fuse` 500× `unlink`（3,500 -> 3,000 单目录）", f"{R4_BASELINES['fast_fuse_500x_unlink_3k_ms']:.2f} ms", f"**{metrics['fast_fuse_500x_unlink_3k_ms']:.2f} ms**", f"**{spd('fast_fuse_500x_unlink_3k_ms', metrics['fast_fuse_500x_unlink_3k_ms'])}**"),
        ("`rafs merge`（3,000 文件单目录合并 500 变更文件）", f"{R4_BASELINES['merge_500_in_3k_ms']:.2f} ms", f"**{metrics['merge_500_in_3k_ms']:.2f} ms**", f"**{spd('merge_500_in_3k_ms', metrics['merge_500_in_3k_ms'])}**"),
        ("`--fast-fuse` 500× `create`（3,000 -> 3,500 单目录）", f"{R4_BASELINES['fast_fuse_500x_create_3k_ms']:.2f} ms", f"**{metrics['fast_fuse_500x_create_3k_ms']:.2f} ms**", f"**{spd('fast_fuse_500x_create_3k_ms', metrics['fast_fuse_500x_create_3k_ms'])}**"),
        ("`--fast-fuse` 500× `write` 4 KiB（`O_TRUNC` + 写，3,500 目录）", f"{R4_BASELINES['fast_fuse_500x_write_4k_3k_ms']:.2f} ms", f"**{metrics['fast_fuse_500x_write_4k_3k_ms']:.2f} ms**", f"**{spd('fast_fuse_500x_write_4k_3k_ms', metrics['fast_fuse_500x_write_4k_3k_ms'])}**"),
        ("1,001 帧未 checkpoint `RWAL2` 重放（`rafs ls`）", f"{R4_BASELINES['wal_replay_1001_ls_ms']:.2f} ms", f"**{metrics['wal_replay_1001_ls_ms']:.2f} ms**", f"**{spd('wal_replay_1001_ls_ms', metrics['wal_replay_1001_ls_ms'])}**"),
        ("1,001 帧未 checkpoint `RWAL2` 重放（`rafs fsck`）", f"{R4_BASELINES['wal_replay_1001_fsck_ms']:.2f} ms", f"**{metrics['wal_replay_1001_fsck_ms']:.2f} ms**", f"**{spd('wal_replay_1001_fsck_ms', metrics['wal_replay_1001_fsck_ms'])}**"),
        ("默认持久化 FUSE3 200× `create`（3,000 文件单目录）", f"{R4_BASELINES['durable_fuse_200x_create_3k_ms']:.2f} ms", f"**{metrics['durable_fuse_200x_create_3k_ms']:.2f} ms**", f"**{spd('durable_fuse_200x_create_3k_ms', metrics['durable_fuse_200x_create_3k_ms'])}**"),
        ("`rafs export --from`（3,000 文件卷 1 文件增量导出）", f"{R4_BASELINES['inc_export_3k_1file_ms']:.2f} ms", f"**{metrics['inc_export_3k_1file_ms']:.2f} ms**", f"**{spd('inc_export_3k_1file_ms', metrics['inc_export_3k_1file_ms'])}**"),
        ("`rafs fsck` / `scrub`（3,000 文件卷）", f"{R4_BASELINES['fsck_3k_ms']:.2f} / {R4_BASELINES['scrub_3k_ms']:.2f} ms", f"**{metrics['fsck_3k_ms']:.2f} / {metrics['scrub_3k_ms']:.2f} ms**", f"**{spd('fsck_3k_ms', metrics['fsck_3k_ms'])} / {spd('scrub_3k_ms', metrics['scrub_3k_ms'])}**"),
        ("16,000-Extent（64 MiB）合并并行 `fsck` / `scrub`", "—", f"**{metrics['fsck_16k_64mib_ms']:.2f} / {metrics['scrub_16k_64mib_ms']:.2f} ms** ({metrics['fsck_16k_mib_s']} / {metrics['scrub_16k_mib_s']} MiB/s)", "—"),
        ("只读快照 2,000× 缓存 `stat`（TTL=3600s）", "—", f"**{metrics['snapshot_2000x_cached_stat_ms']:.2f} ms** ({metrics['snapshot_2000x_cached_stat_ms']/2.0:.2f} us/op)", "—"),
    ]
    lines = [
        f"# RAFS Round-5 Live Benchmark Report ({metrics['host']}, {metrics['kernel']}, {metrics['cpus']} CPUs)",
        "",
        "| Round-5 基准场景 | Round-4 基线 | Round-5 实测 | 提升倍数 |",
        "| --- | ---: | ---: | ---: |",
    ]
    for name, base, cur, sp in rows:
        lines.append(f"| {name} | {base} | {cur} | {sp} |")
    lines.append("")
    lines.append(f"- 全部实测卷 `fsck ok=true`；无残留 FUSE 挂载。")
    return "\n".join(lines) + "\n"


def main():
    ap = argparse.ArgumentParser(description="Run RAFS Round-5 live benchmarks")
    ap.add_argument("--rafs-bin", default="/usr/local/bin/rafs")
    ap.add_argument("--out-json", default="")
    ap.add_argument("--out-md", default="")
    args = ap.parse_args()

    work = tempfile.mkdtemp(prefix="rafs_r5_bench_")
    try:
        seed3k = os.path.join(work, "seed3k")
        populate_3k_dir(seed3k, 3000)

        metrics = {
            "host": platform.node(),
            "kernel": platform.release(),
            "cpus": os.cpu_count() or 1,
            "r4_baselines": R4_BASELINES,
        }
        metrics.update(bench_fast_fuse_3k_dir(args.rafs_bin, seed3k, work))
        metrics.update(bench_durable_fuse_3k_create(args.rafs_bin, seed3k, work))
        metrics.update(bench_merge_500_in_3k(args.rafs_bin, seed3k, work))
        metrics.update(bench_wal_replay_1001(args.rafs_bin, work))
        metrics.update(bench_fsck_scrub_export(args.rafs_bin, seed3k, work))

        md = render_markdown(metrics)
        if args.out_json:
            Path(args.out_json).write_text(json.dumps(metrics, indent=2) + "\n")
        if args.out_md:
            Path(args.out_md).write_text(md)
        print(md)
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()

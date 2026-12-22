#!/usr/bin/env python3
"""Pure-functional Round-6 live benchmark suite for RAFS (0 classes)."""

import argparse
import json
import os
import platform
import shutil
import struct
import subprocess
import tempfile
import time
from pathlib import Path

R5_BASELINES = {
    "durable_50x_hardlink_ms": 1503.17,
    "durable_50x_rename_ms": 1268.04,
    "durable_50x_setxattr_dir_ms": 657.28,
    "durable_50x_chmod_dir_ms": 679.46,
    "durable_50x_mkdir_ms": 589.43,
    "durable_50x_copy_file_range_ms": 158.80,
    "durable_50x_rmdir_ms": 84.03,
    "durable_50x_symlink_ms": 90.76,
    "durable_50x_chmod_file_ms": 86.57,
    "fast_500x_rmdir_ms": 836.66,
    "fast_500x_setxattr_ms": 627.83,
    "fast_500x_utime_ms": 571.57,
    "fast_500x_rename_ms": 1233.32,
    "fast_500x_removexattr_ms": 564.64,
    "fast_100x_hardlink_ms": 284.28,
    "fast_500x_mkdir_ms": 839.38,
    "fast_500x_chmod_ms": 614.15,
    "fast_500x_symlink_ms": 732.12,
    "fast_100x_copy_file_range_ms": 222.87,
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
    ms, out = run_rafs(rafs_bin, ["--json", "fsck", "-v", vol])
    return bool(json.loads(out)["ok"]), ms


def populate_3k_dir(dst_dir, n_files=3000):
    big = os.path.join(dst_dir, "big")
    os.makedirs(big, exist_ok=True)
    for i in range(n_files):
        with open(os.path.join(big, f"f_{i:04d}.txt"), "wb") as f:
            f.write(f"payload-{i:04d}-".encode() + b"x" * 200)


def init_3k_volume(rafs_bin, seed3k, img):
    run_rafs(rafs_bin, ["-v", img, "mkfs"])
    run_rafs(rafs_bin, ["-v", img, "import-dir", "--src", seed3k, "--branch", "main", "--prefix", "/"])
    run_rafs(rafs_bin, ["-v", img, "snapshot", "create", "base", "--branch", "main"])
    run_rafs(rafs_bin, ["-v", img, "branch", "fork", "base", "dev"])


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


def time_ms(fn):
    t0 = time.perf_counter()
    fn()
    return round((time.perf_counter() - t0) * 1000.0, 2)


def inspect_embedded_wal(img_path):
    with open(img_path, "rb") as f:
        sb_a = f.read(4096)
        sb_b = f.read(4096)
        gen_a = struct.unpack_from("<Q", sb_a, 32)[0]
        gen_b = struct.unpack_from("<Q", sb_b, 32)[0] if sb_b[:8] == sb_a[:8] else 0
        sb = sb_b if gen_b > gen_a else sb_a
        wal_epoch = struct.unpack_from("<Q", sb, 40)[0]
        wal_off = struct.unpack_from("<Q", sb, 80)[0]
        wal_size = struct.unpack_from("<Q", sb, 88)[0]
        cursor = wal_off
        wal_end = wal_off + wal_size
        frames = 0
        while cursor + 48 <= wal_end:
            f.seek(cursor)
            hdr = f.read(48)
            if len(hdr) < 48 or hdr[:4] != b"RWAL":
                break
            epoch = struct.unpack_from("<Q", hdr, 8)[0]
            if epoch != wal_epoch:
                break
            payload_len = struct.unpack_from("<I", hdr, 32)[0]
            cursor += 48 + payload_len + 4
            frames += 1
        return frames, cursor - wal_off


def bench_fast_fuse_3k(rafs_bin, base_img, work):
    img = os.path.join(work, "fast3k.rafs")
    mnt = os.path.join(work, "mnt_fast3k")
    shutil.copy2(base_img, img)

    proc = mount_unified(rafs_bin, img, mnt, fast=True)
    try:
        d = os.path.join(mnt, "branches", "dev", "big")

        chmod_ms = time_ms(lambda: [os.chmod(os.path.join(d, f"f_{i:04d}.txt"), 0o600) for i in range(500)])
        utime_ms = time_ms(
            lambda: [os.utime(os.path.join(d, f"f_{i:04d}.txt"), (1700000000, 1700000000 + i)) for i in range(500)]
        )
        setx_ms = time_ms(
            lambda: [os.setxattr(os.path.join(d, f"f_{i:04d}.txt"), "user.tag", b"agent-v1") for i in range(500)]
        )
        remx_ms = time_ms(
            lambda: [os.removexattr(os.path.join(d, f"f_{i:04d}.txt"), "user.tag") for i in range(500)]
        )
        rename_ms = time_ms(
            lambda: [os.rename(os.path.join(d, f"f_{i:04d}.txt"), os.path.join(d, f"r_{i:04d}.txt")) for i in range(500)]
        )
        symlink_ms = time_ms(
            lambda: [os.symlink(f"r_{i:04d}.txt", os.path.join(d, f"sym_{i:04d}")) for i in range(500)]
        )
        hardlink_ms = time_ms(
            lambda: [os.link(os.path.join(d, f"r_{i:04d}.txt"), os.path.join(d, f"hl_{i:04d}.txt")) for i in range(100)]
        )
        mkdir_ms = time_ms(lambda: [os.mkdir(os.path.join(d, f"sub_{i:04d}")) for i in range(500)])
        rmdir_ms = time_ms(lambda: [os.rmdir(os.path.join(d, f"sub_{i:04d}")) for i in range(500)])

        def run_cfr():
            for i in range(100):
                with open(os.path.join(d, f"r_{i:04d}.txt"), "rb") as sf, open(
                    os.path.join(d, f"cfr_{i:04d}.txt"), "wb"
                ) as df:
                    os.copy_file_range(sf.fileno(), df.fileno(), 216)

        cfr_ms = time_ms(run_cfr)
    finally:
        umount_fuse(proc, mnt)

    ok, _ = check_fsck(rafs_bin, img)
    assert ok, "fsck failed on fast3k.rafs"
    return {
        "fast_500x_chmod_ms": chmod_ms,
        "fast_500x_utime_ms": utime_ms,
        "fast_500x_setxattr_ms": setx_ms,
        "fast_500x_removexattr_ms": remx_ms,
        "fast_500x_rename_ms": rename_ms,
        "fast_500x_symlink_ms": symlink_ms,
        "fast_100x_hardlink_ms": hardlink_ms,
        "fast_500x_mkdir_ms": mkdir_ms,
        "fast_500x_rmdir_ms": rmdir_ms,
        "fast_100x_copy_file_range_ms": cfr_ms,
        "fast_fsck_ok": ok,
    }


def bench_durable_fuse_3k(rafs_bin, base_img, work):
    img = os.path.join(work, "dur3k.rafs")
    mnt = os.path.join(work, "mnt_dur3k")
    shutil.copy2(base_img, img)

    proc = mount_unified(rafs_bin, img, mnt, fast=False)
    try:
        d = os.path.join(mnt, "branches", "dev", "big")

        rename_ms = time_ms(
            lambda: [os.rename(os.path.join(d, f"f_{i:04d}.txt"), os.path.join(d, f"d_{i:04d}.txt")) for i in range(50)]
        )
        hardlink_ms = time_ms(
            lambda: [os.link(os.path.join(d, f"d_{i:04d}.txt"), os.path.join(d, f"dhl_{i:04d}.txt")) for i in range(50)]
        )

        def run_cfr():
            for i in range(50):
                with open(os.path.join(d, f"d_{i:04d}.txt"), "rb") as sf, open(
                    os.path.join(d, f"dcfr_{i:04d}.txt"), "wb"
                ) as df:
                    os.copy_file_range(sf.fileno(), df.fileno(), 216)

        cfr_ms = time_ms(run_cfr)
        mkdir_ms = time_ms(lambda: [os.mkdir(os.path.join(d, f"md_{i:04d}")) for i in range(50)])
        rmdir_ms = time_ms(lambda: [os.rmdir(os.path.join(d, f"md_{i:04d}")) for i in range(50)])
        chmod_dir_ms = time_ms(lambda: [os.chmod(d, 0o750 if i % 2 == 0 else 0o755) for i in range(50)])
        setx_dir_ms = time_ms(lambda: [os.setxattr(d, "user.ver", str(i).encode()) for i in range(50)])
        chmod_file_ms = time_ms(lambda: [os.chmod(os.path.join(d, f"d_{i:04d}.txt"), 0o600) for i in range(50)])
        symlink_ms = time_ms(
            lambda: [os.symlink(f"d_{i:04d}.txt", os.path.join(d, f"dsym_{i:04d}")) for i in range(50)]
        )

        crash_img = os.path.join(work, "crash_replay.rafs")
        shutil.copy2(img, crash_img)
    finally:
        umount_fuse(proc, mnt)

    wal_frames, wal_bytes = inspect_embedded_wal(crash_img)
    crash_ok, crash_fsck_ms = check_fsck(rafs_bin, crash_img)
    assert crash_ok, "uncheckpointed RWAL2 crash replay fsck failed"
    assert wal_frames >= 450 and wal_bytes > 0, (
        f"expected >=450 uncheckpointed RWAL2 frames, got frames={wal_frames} bytes={wal_bytes}"
    )
    dur_ok, _ = check_fsck(rafs_bin, img)
    assert dur_ok, "fsck failed on dur3k.rafs"
    return {
        "durable_50x_hardlink_ms": hardlink_ms,
        "durable_50x_rename_ms": rename_ms,
        "durable_50x_setxattr_dir_ms": setx_dir_ms,
        "durable_50x_chmod_dir_ms": chmod_dir_ms,
        "durable_50x_mkdir_ms": mkdir_ms,
        "durable_50x_copy_file_range_ms": cfr_ms,
        "durable_50x_rmdir_ms": rmdir_ms,
        "durable_50x_symlink_ms": symlink_ms,
        "durable_50x_chmod_file_ms": chmod_file_ms,
        "durable_mixed_450ops_wal_frames": wal_frames,
        "durable_mixed_450ops_wal_bytes": wal_bytes,
        "durable_crash_replay_fsck_ms": round(crash_fsck_ms, 2),
        "durable_crash_replay_fsck_ok": crash_ok,
        "durable_fsck_ok": dur_ok,
    }


def render_markdown(metrics):
    def spd(key):
        return f"{R5_BASELINES[key] / metrics[key]:.2f}x"

    rows = [
        ("持久化 FUSE3 `50× hardlink`（3k 目录，`RWAL2` Tag 5）", "durable_50x_hardlink_ms"),
        ("持久化 FUSE3 `50× rename`（3k 目录，`RWAL2` Tag 4）", "durable_50x_rename_ms"),
        ("持久化 FUSE3 `50× setxattr`（3k 目录本身，`RWAL2` Tag 3）", "durable_50x_setxattr_dir_ms"),
        ("持久化 FUSE3 `50× chmod`（3k 目录本身，`RWAL2` Tag 3）", "durable_50x_chmod_dir_ms"),
        ("持久化 FUSE3 `50× mkdir`（3k 目录，零克隆 + `RWAL2`）", "durable_50x_mkdir_ms"),
        ("`--fast-fuse` `500× rmdir`（3k 目录，O(1) Detach）", "fast_500x_rmdir_ms"),
        ("`--fast-fuse` `500× setxattr`（3k 目录，就地元数据）", "fast_500x_setxattr_ms"),
        ("`--fast-fuse` `500× utime`（3k 目录，就地元数据）", "fast_500x_utime_ms"),
        ("`--fast-fuse` `500× rename`（3k 目录，O(1) Rebind）", "fast_500x_rename_ms"),
        ("`--fast-fuse` `500× removexattr`（3k 目录，就地元数据）", "fast_500x_removexattr_ms"),
        ("`--fast-fuse` `100× hardlink`（3k 目录，零克隆就地）", "fast_100x_hardlink_ms"),
        ("`--fast-fuse` `500× mkdir`（3k 目录，零克隆 + TTL=1s）", "fast_500x_mkdir_ms"),
        ("`--fast-fuse` `500× chmod`（3k 目录，就地元数据）", "fast_500x_chmod_ms"),
        ("`--fast-fuse` `500× symlink`（3k 目录，零克隆 + TTL=1s）", "fast_500x_symlink_ms"),
        ("`--fast-fuse` `100× copy_file_range`（3k 目录，零克隆 Reflink）", "fast_100x_copy_file_range_ms"),
        ("持久化 FUSE3 `50× rmdir`（3k 目录）", "durable_50x_rmdir_ms"),
        ("持久化 FUSE3 `50× symlink`（3k 目录）", "durable_50x_symlink_ms"),
        ("持久化 FUSE3 `50× chmod`（文件，3k 目录）", "durable_50x_chmod_file_ms"),
        ("持久化 FUSE3 `50× copy_file_range`（3k 目录）", "durable_50x_copy_file_range_ms"),
    ]
    lines = [
        f"# RAFS Round-6 Live Benchmark Report ({metrics['host']}, {metrics['kernel']}, {metrics['cpus']} CPUs)",
        "",
        "| Round-6 基准场景 | Round-5 基线 | Round-6 实测 | 提升倍数 |",
        "| --- | ---: | ---: | ---: |",
    ]
    for label, key in rows:
        lines.append(f"| {label} | {R5_BASELINES[key]:.2f} ms | **{metrics[key]:.2f} ms** | **{spd(key)}** |")
    lines.append("")
    wal_frames = metrics["durable_mixed_450ops_wal_frames"]
    wal_kib = metrics["durable_mixed_450ops_wal_bytes"] / 1024.0
    lines.append(
        f"- 未 checkpoint {wal_frames} 帧持久化混合 `RWAL2` 操作（含 100× 3k 目录 `chmod`/`setxattr` + `rename`/`hardlink`/`mkdir`/`rmdir`/`symlink`/`copy_file_range`）WAL 仅 **{wal_kib:.1f} KiB**（均帧 **{metrics['durable_mixed_450ops_wal_bytes'] / wal_frames:.0f} B**），冷崩溃快照重放 `rafs fsck` **{metrics['durable_crash_replay_fsck_ms']:.2f} ms**（`ok=true`）。"
    )
    lines.append("- 全部实测卷 `fsck ok=true`；无残留 FUSE 挂载。")
    return "\n".join(lines) + "\n"


def main():
    ap = argparse.ArgumentParser(description="Run RAFS Round-6 live benchmarks")
    ap.add_argument("--rafs-bin", default="/usr/local/bin/rafs")
    ap.add_argument("--out-json", default="")
    ap.add_argument("--out-md", default="")
    args = ap.parse_args()

    work = tempfile.mkdtemp(prefix="rafs_r6_bench_")
    try:
        seed3k = os.path.join(work, "seed3k")
        populate_3k_dir(seed3k, 3000)
        base_img = os.path.join(work, "base3k.rafs")
        init_3k_volume(args.rafs_bin, seed3k, base_img)

        metrics = {
            "host": platform.node(),
            "kernel": platform.release(),
            "cpus": os.cpu_count() or 1,
            "r5_baselines": R5_BASELINES,
        }
        metrics.update(bench_fast_fuse_3k(args.rafs_bin, base_img, work))
        metrics.update(bench_durable_fuse_3k(args.rafs_bin, base_img, work))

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

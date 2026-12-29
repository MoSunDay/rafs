use rafs_engine::{open_volume_handle, vol_hardlink, vol_sync_checkpoint, vol_unlink};
use serde_json::Value;
use std::fs;
use std::process::Command;
use std::thread;
use std::time::Duration;
use tempfile::tempdir;

fn rafs(args: &[&str]) -> (i32, Vec<u8>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rafs")).args(args).output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        out.stdout,
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn rafs_ok_bytes(args: &[&str]) -> Vec<u8> {
    let (code, out, err) = rafs(args);
    assert_eq!(
        code,
        0,
        "cmd {args:?} failed (code={code})\nstdout: {}\nstderr: {err}",
        String::from_utf8_lossy(&out)
    );
    out
}

fn rafs_json(args: &[&str]) -> Value {
    let out = rafs_ok_bytes(args);
    let s = String::from_utf8_lossy(&out);
    serde_json::from_str(&s).unwrap_or_else(|e| panic!("bad json for {args:?}: {e}\nraw: {s}"))
}

fn make_block(seed: u8, blocks: usize) -> Vec<u8> {
    (0..blocks * 4096)
        .map(|i| seed.wrapping_add(((i / 4096) as u8).wrapping_mul(17)).wrapping_add((i % 251) as u8))
        .collect()
}

#[test]
fn cli_e2e_small_wal_rollover_and_multigen_compaction() {
    let dir = tempdir().unwrap();
    let vol = dir.path().join("wal_rollover.rafs");
    let v = vol.to_str().unwrap();

    // Small 1 MiB WAL so 50+ mixed operations trigger multiple 75% WAL->RBIN3 compaction cycles!
    let mk = rafs_json(&["--volume", v, "--json", "mkfs", "--wal-mb", "1"]);
    assert_eq!(mk["ok"], true);

    let seed_file = dir.path().join("seed.bin");
    let seed_bytes = make_block(7, 2);
    fs::write(&seed_file, &seed_bytes).unwrap();
    rafs_ok_bytes(&[
        "--volume", v, "write", "--branch", "main", "--path", "/base.bin",
        "--input-file", seed_file.to_str().unwrap(),
    ]);
    rafs_json(&["--volume", v, "--json", "snapshot", "create", "--branch", "main", "s_base"]);
    rafs_json(&["--volume", v, "--json", "guard", "add", "--id", "ro-cfg", "--pattern", "/cfg/**"]);
    rafs_json(&[
        "--volume", v, "--json", "checkpoint", "create",
        "--branch", "main", "--agent", "ci", "--task", "t0", "--step", "1", "--tool", "init",
    ]);

    let st0 = rafs_json(&["--volume", v, "--json", "stats"]);
    let gen0 = st0["generation"].as_u64().unwrap();

    // 55+ mixed CLI operations (large writes + overwrites + forks + snapshots + dirty retention)
    let tmp_blob = dir.path().join("iter.bin");
    for i in 0..48u8 {
        // 48 KiB unique payload each round -> pushes > 1 MiB WAL metadata + extents across generations
        let payload = make_block(i.wrapping_add(10), 112);
        fs::write(&tmp_blob, &payload).unwrap();
        let bname = format!("ag_{i}");
        rafs_json(&["--volume", v, "--json", "branch", "fork", "s_base", &bname]);
        let fpath = format!("/work_{i}.bin");
        rafs_ok_bytes(&[
            "--volume", v, "write", "--branch", &bname, "--path", &fpath,
            "--input-file", tmp_blob.to_str().unwrap(),
        ]);
        // Overwrite same path to exercise extent freeing & free-slot recycling
        let payload2 = make_block(i.wrapping_add(100), 4);
        fs::write(&tmp_blob, &payload2).unwrap();
        rafs_ok_bytes(&[
            "--volume", v, "write", "--branch", &bname, "--path", &fpath,
            "--input-file", tmp_blob.to_str().unwrap(),
        ]);
        let sname = format!("snap_{i}");
        rafs_json(&["--volume", v, "--json", "snapshot", "create", "--branch", &bname, &sname]);
        if i >= 2 {
            // Reclaim older branch + run dirty retention
            let old_b = format!("ag_{}", i - 2);
            rafs_json(&["--volume", v, "--json", "branch", "delete", &old_b]);
            rafs_json(&["--volume", v, "--json", "snapshot", "retention", "--keep-last", "3"]);
        }
    }

    // Verify all 7 summary read commands succeed cleanly and agree on counts!
    let st = rafs_json(&["--volume", v, "--json", "stats"]);
    let snaps = rafs_json(&["--volume", v, "--json", "snapshot", "list"]);
    let branches = rafs_json(&["--volume", v, "--json", "branch", "list"]);
    let ckpts = rafs_json(&["--volume", v, "--json", "checkpoint", "list"]);
    let guards = rafs_json(&["--volume", v, "--json", "guard", "list"]);
    let logs = rafs_json(&["--volume", v, "--json", "log", "--limit", "500"]);
    let snap_at = rafs_json(&["--volume", v, "--json", "snapshot", "at", "--seq", "1"]);

    assert!(
        st["generation"].as_u64().unwrap() > gen0,
        "expected WAL 75% auto-checkpoint rollover (gen0={gen0}, gen={})",
        st["generation"]
    );
    assert_eq!(st["snapshots"].as_u64().unwrap(), snaps.as_array().unwrap().len() as u64);
    assert_eq!(st["branches"].as_u64().unwrap(), branches.as_array().unwrap().len() as u64);
    assert_eq!(st["checkpoints"].as_u64().unwrap(), ckpts.as_array().unwrap().len() as u64);
    assert_eq!(st["guardrails"].as_u64().unwrap(), guards.as_array().unwrap().len() as u64);
    assert!(!logs.as_array().unwrap().is_empty());
    assert_eq!(snap_at["name"], "s_base");

    // Verify surviving data integrity & bounded image growth (24*64KiB written, old extents reclaimed)
    let file_len = fs::metadata(&vol).unwrap().len();
    assert!(file_len < 6 * 1024 * 1024, "unexpected unbounded file bloat: {file_len} bytes");
    let got_base = rafs_ok_bytes(&["--volume", v, "read", "--ref", "main", "--path", "/base.bin"]);
    assert_eq!(got_base, seed_bytes);
    let got_last = rafs_ok_bytes(&["--volume", v, "read", "--ref", "ag_47", "--path", "/work_47.bin"]);
    let mut exp_last = make_block(57, 112);
    exp_last[..16384].copy_from_slice(&make_block(147, 4));
    assert_eq!(got_last, exp_last);

    let fsck = rafs_json(&["--volume", v, "--json", "fsck"]);
    assert_eq!(fsck["ok"], true, "fsck failed: {fsck}");
}

#[test]
fn cli_e2e_multilevel_dirty_overlay_chain_and_force_materialization() {
    let dir = tempdir().unwrap();
    let vol = dir.path().join("nested_overlay.rafs");
    let v = vol.to_str().unwrap();

    rafs_json(&["--volume", v, "--json", "mkfs", "--wal-mb", "8"]);
    let base_bytes = make_block(1, 2); // 8 KiB (2 unique extents)
    let base_f = dir.path().join("base.bin");
    fs::write(&base_f, &base_bytes).unwrap();
    rafs_ok_bytes(&[
        "--volume", v, "write", "--branch", "main", "--path", "/base.bin",
        "--input-file", base_f.to_str().unwrap(),
    ]);
    rafs_json(&["--volume", v, "--json", "snapshot", "create", "--branch", "main", "s_base"]);
    {
        let (h, _) = open_volume_handle(&vol).unwrap();
        vol_sync_checkpoint(&h).unwrap();
    }

    // Level-1 dirty overlay branch ag_a: 1 unique block + 1 dedup-hit block
    rafs_json(&["--volume", v, "--json", "branch", "fork", "s_base", "ag_a"]);
    let uniq_a = make_block(51, 1);
    let uniq_a_f = dir.path().join("uniq_a.bin");
    fs::write(&uniq_a_f, &uniq_a).unwrap();
    rafs_ok_bytes(&[
        "--volume", v, "write", "--branch", "ag_a", "--path", "/a_uniq.bin",
        "--input-file", uniq_a_f.to_str().unwrap(),
    ]);
    rafs_ok_bytes(&[
        "--volume", v, "write", "--branch", "ag_a", "--path", "/a_dup.bin",
        "--input-file", base_f.to_str().unwrap(),
    ]);
    rafs_json(&["--volume", v, "--json", "snapshot", "create", "--branch", "ag_a", "s_ag_a"]);

    // Level-2 nested dirty child ag_child with --max-bytes 12288 & --ttl-secs 1
    rafs_json(&[
        "--volume", v, "--json", "branch", "fork", "s_ag_a", "ag_child",
        "--max-bytes", "12288", "--ttl-secs", "1", "--agent", "worker-c",
    ]);

    // import-dir 2 unique 4 KiB files (8 KiB <= 12 KiB) -> succeeds
    let imp_ok = dir.path().join("imp_ok");
    fs::create_dir_all(&imp_ok).unwrap();
    fs::write(imp_ok.join("c1.bin"), make_block(61, 1)).unwrap();
    fs::write(imp_ok.join("c2.bin"), make_block(62, 1)).unwrap();
    let imp_res = rafs_json(&[
        "--volume", v, "--json", "import-dir", "--branch", "ag_child",
        "--src", imp_ok.to_str().unwrap(), "--prefix", "/sub",
    ]);
    assert_eq!(imp_res["files_imported"], 2);

    // import-dir 2 more unique 4 KiB files (16 KiB > 12 KiB) -> MUST fail quota!
    let imp_over = dir.path().join("imp_over");
    fs::create_dir_all(&imp_over).unwrap();
    fs::write(imp_over.join("o1.bin"), make_block(71, 1)).unwrap();
    fs::write(imp_over.join("o2.bin"), make_block(72, 1)).unwrap();
    let (code_over, _, _) = rafs(&[
        "--volume", v, "import-dir", "--branch", "ag_child",
        "--src", imp_over.to_str().unwrap(), "--prefix", "/over",
    ]);
    assert_ne!(code_over, 0, "over-quota import-dir must fail");

    // Create dirty nested snapshot s_c of ag_child
    rafs_json(&["--volume", v, "--json", "snapshot", "create", "--branch", "ag_child", "s_c"]);

    // Inspect all 4 dirty overlay refs (exercising R13 fast paths!)
    let insp_a = rafs_json(&["--volume", v, "--json", "branch", "inspect", "ag_a"]);
    let quota_a = rafs_json(&["--volume", v, "--json", "quota", "show", "ag_a"]);
    let insp_c = rafs_json(&["--volume", v, "--json", "branch", "inspect", "ag_child"]);
    let quota_c = rafs_json(&["--volume", v, "--json", "quota", "show", "ag_child"]);
    let snap_a = rafs_json(&["--volume", v, "--json", "snapshot", "inspect", "s_ag_a"]);
    let snap_c = rafs_json(&["--volume", v, "--json", "snapshot", "inspect", "s_c"]);

    assert_eq!(insp_a["unique_extents"], 3); // 2 base + 1 uniq_a (dedup hit added 0!)
    assert_eq!(quota_a["exclusive_cow_bytes"], 0); // shared with s_ag_a & ag_child
    assert_eq!(insp_c["unique_extents"], 5); // 2 base + 1 uniq_a + 2 imp_ok
    assert_eq!(quota_c["exclusive_cow_bytes"], 0); // shared with s_c
    assert_eq!(snap_a["unique_extents"], 3);
    assert_eq!(snap_c["unique_extents"], 5);

    // Dirty snapshot retention deleting s_c (s_base & s_ag_a are active ancestors of ag_a & ag_child!)
    let ret = rafs_json(&["--volume", v, "--json", "snapshot", "retention", "--keep-last", "0"]);
    assert_eq!(ret["deleted_snapshots"], serde_json::json!(["s_c"]));

    // Now ag_child holds the 2 imported extents exclusively -> quota_show reports 8192!
    let quota_c2 = rafs_json(&["--volume", v, "--json", "quota", "show", "ag_child"]);
    assert_eq!(quota_c2["exclusive_cow_bytes"], 8192);

    // Wait for ag_child 1s TTL -> lease reap deletes dirty ag_child and reclaims its 2 extents!
    thread::sleep(Duration::from_millis(1200));
    let reap = rafs_json(&["--volume", v, "--json", "lease", "reap"]);
    assert_eq!(reap["reaped_branches"], serde_json::json!(["ag_child"]));

    // Delete s_ag_a, then force-delete s_base (materializing surviving overlay branch ag_a!)
    rafs_json(&["--volume", v, "--json", "snapshot", "delete", "s_ag_a"]);
    rafs_json(&["--volume", v, "--json", "snapshot", "delete", "s_base", "--force"]);

    assert_eq!(rafs_ok_bytes(&["--volume", v, "read", "--ref", "ag_a", "--path", "/base.bin"]), base_bytes);
    assert_eq!(rafs_ok_bytes(&["--volume", v, "read", "--ref", "ag_a", "--path", "/a_uniq.bin"]), uniq_a);
    assert_eq!(rafs_ok_bytes(&["--volume", v, "read", "--ref", "ag_a", "--path", "/a_dup.bin"]), base_bytes);
    let fsck = rafs_json(&["--volume", v, "--json", "fsck"]);
    assert_eq!(fsck["ok"], true, "fsck failed after force materialization: {fsck}");
}

#[test]
fn cli_e2e_hardlink_tag_set_and_sibling_read_no_corruption() {
    let dir = tempdir().unwrap();
    let vol = dir.path().join("hl_tag_cli.rafs");
    let v = vol.to_str().unwrap();

    rafs_json(&["--volume", v, "--json", "mkfs", "--wal-mb", "8"]);
    let payload = make_block(88, 4); // 16 KiB
    let src_f = dir.path().join("hl.bin");
    fs::write(&src_f, &payload).unwrap();
    rafs_ok_bytes(&[
        "--volume", v, "write", "--branch", "main", "--path", "/orig.bin",
        "--input-file", src_f.to_str().unwrap(),
    ]);

    // Create hardlink and persist RBIN3 checkpoint (lazy blocks)
    {
        let (handle, _) = open_volume_handle(&vol).unwrap();
        vol_hardlink(&handle, "main", "/orig.bin", "/sibling.bin", None).unwrap();
        vol_sync_checkpoint(&handle).unwrap();
    }

    // R13-BUG-07 CLI E2E: tag set (SetNodeMeta in WAL) on /orig.bin -> reading /sibling.bin MUST NOT return empty!
    rafs_json(&[
        "--volume", v, "--json", "tag", "set",
        "--branch", "main", "--path", "/orig.bin", "--key", "tier", "--value", "gold",
    ]);
    let got_a = rafs_ok_bytes(&["--volume", v, "read", "--ref", "main", "--path", "/orig.bin"]);
    let got_b = rafs_ok_bytes(&["--volume", v, "read", "--ref", "main", "--path", "/sibling.bin"]);
    assert_eq!(got_a, payload);
    assert_eq!(got_b, payload, "CLI read of hardlink sibling returned corrupted/empty data after tag set!");
    let tags = rafs_json(&["--volume", v, "--json", "tag", "get", "--ref", "main", "--path", "/sibling.bin"]);
    assert_eq!(tags["tier"], "gold");

    // Unlink /orig.bin in WAL -> CLI read of surviving /sibling.bin MUST still return full 16 KiB!
    {
        let (handle, _) = open_volume_handle(&vol).unwrap();
        vol_unlink(&handle, "main", "/orig.bin", None).unwrap();
    }
    let got_after = rafs_ok_bytes(&["--volume", v, "read", "--ref", "main", "--path", "/sibling.bin"]);
    assert_eq!(got_after, payload);

    let fsck = rafs_json(&["--volume", v, "--json", "fsck"]);
    assert_eq!(fsck["ok"], true);
}

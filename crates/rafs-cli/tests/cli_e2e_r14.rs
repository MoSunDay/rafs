use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

fn rafs_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rafs")
}

fn mk_tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rafs_cli_e2e_r14_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_json(vol: &Path, args: &[&str]) -> Value {
    let out = Command::new(rafs_bin())
        .arg("--volume")
        .arg(vol)
        .arg("--json")
        .args(args)
        .output()
        .expect("spawn rafs");
    assert!(
        out.status.success(),
        "rafs {args:?} failed:
stdout={}
stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid json stdout")
}

fn run_raw(vol: &Path, args: &[&str]) -> std::process::Output {
    Command::new(rafs_bin())
        .arg("--volume")
        .arg(vol)
        .args(args)
        .output()
        .expect("spawn rafs")
}

fn force_ckpt(vol: &Path) {
    run_json(vol, &["snapshot", "create", "--branch", "main", "s_ckpt_tmp"]);
    run_json(vol, &["snapshot", "retention", "--keep-last", "0"]);
}

fn seed_dir_files(dir: &Path) {
    std::fs::create_dir_all(dir.join("meta")).unwrap();
    let mut big = Vec::with_capacity(4096 * 4);
    for blk in 0..4u8 {
        big.extend(std::iter::repeat_n(blk + 0x10, 4096));
    }
    std::fs::write(dir.join("base.bin"), &big).unwrap();
    for i in 0..4 {
        std::fs::write(
            dir.join("meta").join(format!("cfg_{i}.json")),
            format!(r#"{{"id":{i},"ver":"v0","pad":"aaaaaaaaaaaaaaaaaaaaaaaa"}}"#),
        )
        .unwrap();
    }
}

#[test]
fn cli_e2e_r14_post_merge_and_post_promote_dirty_wal_chain() {
    let td = mk_tmp_dir("merge_prom");
    let seed = td.join("seed");
    seed_dir_files(&seed);
    let vol = td.join("base.rafs");

    run_json(&vol, &["mkfs", "--wal-mb", "16"]);
    run_json(&vol, &["import-dir", "--branch", "main", "--src", seed.to_str().unwrap(), "--prefix", "/"]);
    run_json(&vol, &["snapshot", "create", "--branch", "main", "s_base"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag1"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag2"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag_q", "--ttl-secs", "1"]);
    force_ckpt(&vol);

    let f1 = td.join("f1.bin");
    let f2 = td.join("f2.bin");
    let fq = td.join("fq.bin");
    let d1: Vec<u8> = (0..8192).map(|i| ((i * 7 + 3) & 0xFF) as u8).collect();
    let d2: Vec<u8> = (0..4096).map(|i| ((i * 11 + 5) & 0xFF) as u8).collect();
    let dq: Vec<u8> = (0..8192).map(|i| ((i * 13 + (i / 4096) * 53 + 9) & 0xFF) as u8).collect();
    std::fs::write(&f1, &d1).unwrap();
    std::fs::write(&f2, &d2).unwrap();
    std::fs::write(&fq, &dq).unwrap();

    run_json(&vol, &["write", "--branch", "ag1", "--path", "/ag1_delta.bin", "--input-file", f1.to_str().unwrap()]);
    run_json(&vol, &["write", "--branch", "ag2", "--path", "/ag2_delta.bin", "--input-file", f2.to_str().unwrap()]);
    run_json(&vol, &["snapshot", "create", "--branch", "ag2", "s_tmp"]);
    run_json(&vol, &["write", "--branch", "ag_q", "--path", "/agq_delta.bin", "--input-file", fq.to_str().unwrap()]);
    std::thread::sleep(std::time::Duration::from_millis(1150));

    // A) Post-Merge chain
    let vol_m = td.join("merge.rafs");
    std::fs::copy(&vol, &vol_m).unwrap();
    let mrep = run_json(&vol_m, &["merge", "ag1"]);
    assert_eq!(mrep["committed"], true);
    let safety_m = mrep["safety_snapshot"].as_str().unwrap().to_string();

    let st_m = run_json(&vol_m, &["stats"]);
    let bi_main_m = run_json(&vol_m, &["branch", "inspect", "main"]);
    let qs_main_m = run_json(&vol_m, &["quota", "show", "main"]);
    let bi_ag1_m = run_json(&vol_m, &["branch", "inspect", "ag1"]);
    let qs_ag1_m = run_json(&vol_m, &["quota", "show", "ag1"]);
    let si_base_m = run_json(&vol_m, &["snapshot", "inspect", "s_base"]);
    assert_eq!(bi_main_m["exclusive_cow_bytes"], 0);
    assert_eq!(qs_main_m["exclusive_cow_bytes"], 0);
    assert_eq!(bi_main_m["shared_bytes"], qs_main_m["shared_bytes"]);
    assert_eq!(bi_ag1_m["exclusive_cow_bytes"], 0);
    assert_eq!(qs_ag1_m["exclusive_cow_bytes"], 0);
    assert_eq!(si_base_m["exclusive_bytes"], 0);

    let ret = run_json(&vol_m, &["snapshot", "retention", "--keep-last", "0"]);
    let del_snaps = ret["deleted_snapshots"].as_array().unwrap();
    assert!(del_snaps.iter().any(|v| v == "s_tmp"));
    let kept_snaps = ret["kept_snapshots"].as_array().unwrap();
    assert!(kept_snaps.iter().any(|v| v == safety_m.as_str()));
    let st_m2 = run_json(&vol_m, &["stats"]);
    assert_eq!(st_m2["live_extents"], ret["gc"]["live_extents"]);
    assert!(st_m["live_extents"].as_u64().unwrap() >= st_m2["live_extents"].as_u64().unwrap());

    let read_out = run_raw(&vol_m, &["read", "--ref", "main", "--path", "/ag1_delta.bin"]);
    assert!(read_out.status.success());
    assert_eq!(read_out.stdout, d1);
    assert_eq!(run_json(&vol_m, &["fsck"])["ok"], true);

    // B) Post-Promote chain
    let vol_p = td.join("promote.rafs");
    std::fs::copy(&vol, &vol_p).unwrap();
    run_json(&vol_p, &["branch", "promote", "ag1"]);
    let st_p = run_json(&vol_p, &["stats"]);
    let bi_main_p = run_json(&vol_p, &["branch", "inspect", "main"]);
    let qs_main_p = run_json(&vol_p, &["quota", "show", "main"]);
    let bi_ag1_p = run_json(&vol_p, &["branch", "inspect", "ag1"]);
    assert_eq!(bi_main_p["exclusive_cow_bytes"], 0);
    assert_eq!(qs_main_p["exclusive_cow_bytes"], 0);
    assert_eq!(bi_ag1_p["exclusive_cow_bytes"], 0);
    assert_eq!(bi_main_p["logical_bytes"], bi_main_m["logical_bytes"]);

    let reap = run_json(&vol_p, &["lease", "reap"]);
    assert_eq!(reap["reaped_branches"], serde_json::json!(["ag_q"]));
    let st_p2 = run_json(&vol_p, &["stats"]);
    assert_eq!(st_p2["live_extents"], reap["gc"]["live_extents"]);
    assert_eq!(st_p2["live_extents"].as_u64().unwrap(), st_p["live_extents"].as_u64().unwrap() - 2);
    assert_eq!(run_json(&vol_p, &["fsck"])["ok"], true);

    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn cli_e2e_r14_post_clone_and_post_dirty_reset_chain() {
    let td = mk_tmp_dir("clone_reset");
    let seed = td.join("seed");
    seed_dir_files(&seed);
    let vol = td.join("cr.rafs");

    run_json(&vol, &["mkfs", "--wal-mb", "16"]);
    run_json(&vol, &["import-dir", "--branch", "main", "--src", seed.to_str().unwrap(), "--prefix", "/"]);
    run_json(&vol, &["snapshot", "create", "--branch", "main", "s_base"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag1"]);
    force_ckpt(&vol);

    let f_new = td.join("new.bin");
    let f_ov = td.join("ov.json");
    let d_new = vec![0x7Au8; 4096];
    let d_ov = br#"{"updated":true,"tag":"r14-clone"}"#;
    std::fs::write(&f_new, &d_new).unwrap();
    std::fs::write(&f_ov, d_ov).unwrap();

    run_json(&vol, &["write", "--branch", "ag1", "--path", "/u.bin", "--input-file", f_new.to_str().unwrap()]);
    run_json(&vol, &["clone", "--branch", "ag1", "--src", "/meta/cfg_0.json", "--dst", "/meta/cfg_0_clone.json"]);
    run_json(&vol, &["clone", "--branch", "ag1", "--src", "/u.bin", "--dst", "/u_clone.bin"]);
    run_json(&vol, &["write", "--branch", "ag1", "--path", "/meta/cfg_1.json", "--input-file", f_ov.to_str().unwrap()]);
    // Clone overwriting an existing file on ag1
    run_json(&vol, &["clone", "--branch", "ag1", "--src", "/u.bin", "--dst", "/meta/cfg_2.json"]);

    let st_c = run_json(&vol, &["stats"]);
    let bi_c = run_json(&vol, &["branch", "inspect", "ag1"]);
    let qs_c = run_json(&vol, &["quota", "show", "ag1"]);
    let si_c = run_json(&vol, &["snapshot", "inspect", "s_base"]);
    assert!(st_c["live_extents"].as_u64().unwrap() > 0);
    assert_eq!(bi_c["exclusive_cow_bytes"], qs_c["exclusive_cow_bytes"]);
    assert_eq!(si_c["exclusive_bytes"], 0);
    let cloned_rd = run_raw(&vol, &["read", "--ref", "ag1", "--path", "/meta/cfg_2.json"]);
    assert!(cloned_rd.status.success());
    assert_eq!(cloned_rd.stdout, d_new);
    assert_eq!(run_json(&vol, &["fsck"])["ok"], true);

    // Dirty reset ag1 -> verify clean state + post-reset write
    run_json(&vol, &["branch", "reset", "ag1"]);
    let bi_r = run_json(&vol, &["branch", "inspect", "ag1"]);
    let qs_r = run_json(&vol, &["quota", "show", "ag1"]);
    let si_r = run_json(&vol, &["snapshot", "inspect", "s_base"]);
    assert_eq!(bi_r["exclusive_cow_bytes"], 0);
    assert_eq!(qs_r["exclusive_cow_bytes"], 0);
    assert_eq!(si_r["exclusive_bytes"], 0);
    assert!(!run_raw(&vol, &["read", "--ref", "ag1", "--path", "/u_clone.bin"]).status.success());
    run_json(&vol, &["write", "--branch", "ag1", "--path", "/post_reset.bin", "--input-file", f_new.to_str().unwrap()]);
    assert_eq!(run_json(&vol, &["branch", "inspect", "ag1"])["exclusive_cow_bytes"], 4096);
    assert_eq!(run_json(&vol, &["fsck"])["ok"], true);

    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn cli_e2e_r14_no_dedup_import_dir_write_and_delta3_roundtrip() {
    let td = mk_tmp_dir("nodedup_sync");
    let seed = td.join("seed");
    seed_dir_files(&seed);
    let extra = td.join("extra_dir");
    std::fs::create_dir_all(&extra).unwrap();
    let imp_bytes = vec![0x55u8; 4096];
    std::fs::write(extra.join("imported.bin"), &imp_bytes).unwrap();

    let src_vol = td.join("src_nd.rafs");
    let dst_vol = td.join("dst_nd.rafs");
    run_json(&src_vol, &["mkfs", "--wal-mb", "16", "--no-dedup"]);
    run_json(&src_vol, &["import-dir", "--branch", "main", "--src", seed.to_str().unwrap(), "--prefix", "/"]);
    run_json(&src_vol, &["snapshot", "create", "--branch", "main", "s_base"]);
    run_json(&src_vol, &["branch", "fork", "s_base", "ag1"]);
    force_ckpt(&src_vol);
    std::fs::copy(&src_vol, &dst_vol).unwrap();

    // R14-BUG-04 CLI E2E: import-dir + fast write on --no-dedup without ExtentId/offset collision!
    run_json(&src_vol, &["import-dir", "--branch", "ag1", "--src", extra.to_str().unwrap(), "--prefix", "/imp"]);
    let fresh_f = td.join("fresh.bin");
    let mut fresh_bytes = vec![0x91u8; 4096];
    fresh_bytes.extend_from_slice(&[0x92u8; 4096]);
    std::fs::write(&fresh_f, &fresh_bytes).unwrap();
    run_json(&src_vol, &["write", "--branch", "ag1", "--path", "/fresh.bin", "--input-file", fresh_f.to_str().unwrap()]);
    // Also write a block identical to s_base /base.bin block 0 to test cross-ExtentId SHA reuse!
    let same_f = td.join("same.bin");
    let same_bytes = vec![0x10u8; 4096];
    std::fs::write(&same_f, &same_bytes).unwrap();
    run_json(&src_vol, &["write", "--branch", "ag1", "--path", "/same_as_base.bin", "--input-file", same_f.to_str().unwrap()]);

    let archive = td.join("delta3_nd.rafsdelta");
    let exp = run_json(&src_vol, &["export", "--ref", "ag1", "--from", "s_base", "--out", archive.to_str().unwrap()]);
    assert_eq!(exp["is_incremental"], true);
    assert_eq!(exp["exported_extents"], 3); // imported.bin (1) + fresh.bin (2); same_as_base skipped!

    let imp_s = run_json(&dst_vol, &["import", "--file", archive.to_str().unwrap(), "--name", "s_synced"]);
    let imp_b = run_json(&dst_vol, &["import", "--file", archive.to_str().unwrap(), "--name", "br_synced", "--as-branch"]);
    assert_eq!(imp_s["root_hash"], imp_b["root_hash"]);

    assert_eq!(run_raw(&dst_vol, &["read", "--ref", "br_synced", "--path", "/imp/imported.bin"]).stdout, imp_bytes);
    assert_eq!(run_raw(&dst_vol, &["read", "--ref", "br_synced", "--path", "/fresh.bin"]).stdout, fresh_bytes);
    assert_eq!(run_raw(&dst_vol, &["read", "--ref", "br_synced", "--path", "/same_as_base.bin"]).stdout, same_bytes);
    assert_eq!(run_json(&src_vol, &["fsck"])["ok"], true);
    assert_eq!(run_json(&dst_vol, &["fsck"])["ok"], true);

    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn cli_e2e_r14_error_codes_guardrail_and_dedup_quota_parity() {
    let td = mk_tmp_dir("errors");
    let vol = td.join("err.rafs");
    run_json(&vol, &["mkfs", "--wal-mb", "8"]);
    let f_seed = td.join("seed_blk.bin");
    std::fs::write(&f_seed, vec![0xABu8; 4096]).unwrap();
    run_json(&vol, &["write", "--branch", "main", "--path", "/seed_blk.bin", "--input-file", f_seed.to_str().unwrap()]);
    run_json(&vol, &["snapshot", "create", "--branch", "main", "s0"]);
    run_json(&vol, &["branch", "fork", "s0", "ag_q", "--max-bytes", "4096"]);
    run_json(&vol, &["guard", "add", "--id", "g1", "--pattern", "/locked/**"]);
    force_ckpt(&vol);

    // Error exit codes: nonexistent branch, deleting main, self-merge, guardrail block
    assert!(!run_raw(&vol, &["branch", "inspect", "no_such_branch"]).status.success());
    assert!(!run_raw(&vol, &["branch", "delete", "main"]).status.success());
    assert!(!run_raw(&vol, &["merge", "main"]).status.success());

    let f_rep = td.join("rep.bin");
    std::fs::write(&f_rep, vec![0xABu8; 4096 * 4]).unwrap();
    // Guardrail rejects /locked/a.bin
    assert!(!run_raw(&vol, &["write", "--branch", "ag_q", "--path", "/locked/a.bin", "--input-file", f_rep.to_str().unwrap()]).status.success());
    // Existing dedup block repeated 4x (16 KiB) charges 0 exclusive bytes -> succeeds under 4096B quota!
    run_json(&vol, &["write", "--branch", "ag_q", "--path", "/ok_dedup.bin", "--input-file", f_rep.to_str().unwrap()]);
    assert_eq!(run_json(&vol, &["quota", "show", "ag_q"])["exclusive_cow_bytes"], 0);
    // New 8 KiB write exceeds 4096B quota (strict fast/slow parity with quota.rs) -> fails cleanly!
    let f_over = td.join("over.bin");
    std::fs::write(&f_over, vec![0xCDu8; 8192]).unwrap();
    assert!(!run_raw(&vol, &["write", "--branch", "ag_q", "--path", "/over.bin", "--input-file", f_over.to_str().unwrap()]).status.success());
    // New 4 KiB write fits exactly within 4096B quota -> succeeds!
    let f_fit = td.join("fit.bin");
    std::fs::write(&f_fit, vec![0xEFu8; 4096]).unwrap();
    run_json(&vol, &["write", "--branch", "ag_q", "--path", "/fit.bin", "--input-file", f_fit.to_str().unwrap()]);
    assert_eq!(run_json(&vol, &["quota", "show", "ag_q"])["exclusive_cow_bytes"], 4096);
    assert_eq!(run_json(&vol, &["fsck"])["ok"], true);

    let _ = std::fs::remove_dir_all(&td);
}

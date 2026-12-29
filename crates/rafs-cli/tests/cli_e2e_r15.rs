use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

fn rafs_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rafs")
}

fn mk_tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rafs_cli_e2e_r15_{tag}_{}_{}",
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
        "rafs {args:?} failed:\nstdout={}\nstderr={}",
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

fn unique_blocks(seed: u8, n: usize) -> Vec<u8> {
    let mut out = vec![seed; n * 4096];
    for b in 0..n {
        out[b * 4096] = seed;
        out[b * 4096 + 1] = b as u8;
        out[b * 4096 + 2] = (b >> 8) as u8;
    }
    out
}

fn seed_base(td: &Path) -> PathBuf {
    let seed = td.join("seed");
    std::fs::create_dir_all(seed.join("meta")).unwrap();
    std::fs::write(seed.join("base.bin"), unique_blocks(0x11, 4)).unwrap();
    for i in 0..4 {
        std::fs::write(
            seed.join("meta").join(format!("cfg_{i}.json")),
            format!(r#"{{"id":{i},"ver":"v0","pad":"aaaaaaaaaaaaaaaaaaaaaaaa"}}"#),
        )
        .unwrap();
    }
    let vol = td.join("base.rafs");
    run_json(&vol, &["mkfs", "--wal-mb", "16"]);
    run_json(&vol, &["import-dir", "--branch", "main", "--src", seed.to_str().unwrap(), "--prefix", "/"]);
    run_json(&vol, &["snapshot", "create", "--branch", "main", "s_base"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag1"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag2"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag3"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag_q", "--ttl-secs", "1"]);
    force_ckpt(&vol);
    vol
}

fn assert_branch_matches_compacted(vol: &Path, branch: &str, td: &Path, tag: &str) {
    assert_eq!(run_json(vol, &["fsck"])["ok"], Value::Bool(true));
    let bi_dirty = run_json(vol, &["branch", "inspect", branch]);
    let qs_dirty = run_json(vol, &["quota", "show", branch]);
    let st_dirty = run_json(vol, &["stats"]);
    let gt = td.join(format!("{tag}_gt.rafs"));
    std::fs::copy(vol, &gt).unwrap();
    force_ckpt(&gt);
    let bi_gt = run_json(&gt, &["branch", "inspect", branch]);
    let qs_gt = run_json(&gt, &["quota", "show", branch]);
    let st_gt = run_json(&gt, &["stats"]);
    let _ = std::fs::remove_file(&gt);
    for k in ["inode_count", "logical_bytes", "shared_bytes", "exclusive_cow_bytes", "unique_extents"] {
        assert_eq!(bi_dirty[k], bi_gt[k], "{tag} inspect.{k} mismatch");
    }
    for k in ["inode_count", "logical_bytes", "shared_bytes", "exclusive_cow_bytes"] {
        assert_eq!(qs_dirty[k], qs_gt[k], "{tag} quota.{k} mismatch");
    }
    assert_eq!(st_dirty["live_extents"], st_gt["live_extents"], "{tag} stats.live_extents mismatch");
    assert_eq!(st_dirty["live_extent_bytes"], st_gt["live_extent_bytes"], "{tag} stats.live_extent_bytes mismatch");
}

#[test]
fn cli_e2e_r15_rollback_and_checkpoint_restore_dirty_wal_chain() {
    let td = mk_tmp_dir("rollback_chain");
    let base = seed_base(&td);
    let f1 = td.join("f1.bin");
    let f2 = td.join("f2.bin");
    let f3 = td.join("f3.bin");
    let f4 = td.join("f4.bin");
    std::fs::write(&f1, unique_blocks(0x21, 2)).unwrap();
    std::fs::write(&f2, unique_blocks(0x22, 1)).unwrap();
    std::fs::write(&f3, unique_blocks(0x23, 1)).unwrap();
    std::fs::write(&f4, unique_blocks(0x24, 1)).unwrap();

    run_json(&base, &["write", "--branch", "ag1", "--path", "/a1.bin", "--input-file", f1.to_str().unwrap()]);
    let cp = run_json(
        &base,
        &["checkpoint", "create", "--branch", "ag1", "--agent", "a1", "--task", "t1", "--step", "1", "--tool", "edit"],
    );
    let cp_id = cp["id"].as_str().expect("id").to_string();
    run_json(&base, &["write", "--branch", "ag1", "--path", "/a1_extra.bin", "--input-file", f2.to_str().unwrap()]);
    run_json(&base, &["write", "--branch", "ag2", "--path", "/a2.bin", "--input-file", f2.to_str().unwrap()]);
    run_json(&base, &["snapshot", "create", "--branch", "ag2", "s_tmp"]);
    run_json(&base, &["write", "--branch", "ag_q", "--path", "/aq.bin", "--input-file", f3.to_str().unwrap()]);
    run_json(&base, &["write", "--branch", "main", "--path", "/m_tmp.bin", "--input-file", f3.to_str().unwrap()]);

    // 1. checkpoint restore on overlay ag1 -> inspect/quota/stats/write/dirty retention
    let v_ov = td.join("rb_ov.rafs");
    std::fs::copy(&base, &v_ov).unwrap();
    run_json(&v_ov, &["checkpoint", "restore", &cp_id, "--agent", "a1"]);
    assert_branch_matches_compacted(&v_ov, "ag1", &td, "rb_ov");
    run_json(&v_ov, &["write", "--branch", "ag1", "--path", "/post_rb.bin", "--input-file", f4.to_str().unwrap()]);
    assert_branch_matches_compacted(&v_ov, "ag1", &td, "rb_ov_w");
    let ret = run_json(&v_ov, &["snapshot", "retention", "--keep-last", "0"]);
    let deleted = ret["deleted_snapshots"].as_array().unwrap();
    assert!(deleted.iter().any(|v| v.as_str() == Some("s_tmp")));
    assert_eq!(run_json(&v_ov, &["fsck"])["ok"], Value::Bool(true));

    // 2. rollback main -> s_base -> inspect/quota/stats + dirty lease reap
    let v_main = td.join("rb_main.rafs");
    std::fs::copy(&base, &v_main).unwrap();
    run_json(&v_main, &["rollback", "--target", "s_base", "--branch", "main"]);
    assert_branch_matches_compacted(&v_main, "main", &td, "rb_main");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let reap = run_json(&v_main, &["lease", "reap"]);
    assert_eq!(reap["reaped_branches"], serde_json::json!(["ag_q"]));
    assert_eq!(run_json(&v_main, &["fsck"])["ok"], Value::Bool(true));

    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn cli_e2e_r15_multimerge_writemerge_and_merge_into_overlay() {
    let td = mk_tmp_dir("multimerge");
    let base = seed_base(&td);
    let f1 = td.join("f1.bin");
    let f2 = td.join("f2.bin");
    let f3 = td.join("f3.bin");
    let f4 = td.join("f4.bin");
    std::fs::write(&f1, unique_blocks(0x31, 2)).unwrap();
    std::fs::write(&f2, unique_blocks(0x32, 1)).unwrap();
    std::fs::write(&f3, unique_blocks(0x33, 1)).unwrap();
    std::fs::write(&f4, unique_blocks(0x34, 1)).unwrap();

    run_json(&base, &["write", "--branch", "ag1", "--path", "/ag1.bin", "--input-file", f1.to_str().unwrap()]);
    run_json(&base, &["write", "--branch", "ag2", "--path", "/ag2.bin", "--input-file", f2.to_str().unwrap()]);

    // 1. 2nd merge on main
    let v1 = td.join("m2.rafs");
    std::fs::copy(&base, &v1).unwrap();
    run_json(&v1, &["merge", "ag1"]);
    run_json(&v1, &["merge", "ag2"]);
    assert_branch_matches_compacted(&v1, "main", &td, "m2");

    // 2. write main + merge + write main
    let v2 = td.join("wmw.rafs");
    std::fs::copy(&base, &v2).unwrap();
    run_json(&v2, &["write", "--branch", "main", "--path", "/mw1.bin", "--input-file", f3.to_str().unwrap()]);
    run_json(&v2, &["merge", "ag1"]);
    assert_branch_matches_compacted(&v2, "main", &td, "wm");
    run_json(&v2, &["write", "--branch", "main", "--path", "/mw2.bin", "--input-file", f4.to_str().unwrap()]);
    assert_branch_matches_compacted(&v2, "main", &td, "wmw");

    // 3. merge ag1 -> overlay ag2
    let v3 = td.join("mag2.rafs");
    std::fs::copy(&base, &v3).unwrap();
    run_json(&v3, &["merge", "ag1", "--into", "ag2"]);
    assert_branch_matches_compacted(&v3, "ag2", &td, "mag2");

    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn cli_e2e_r15_full_and_overlay_quota_lifecycle_and_guardrail_inodes() {
    let td = mk_tmp_dir("quota_life");
    let base = seed_base(&td);
    run_json(&base, &["quota", "set", "main", "--max-bytes", "12288"]);
    run_json(&base, &["quota", "set", "ag2", "--max-bytes", "12288"]);
    force_ckpt(&base);

    let f4k = td.join("f4k.bin");
    let f8k = td.join("f8k.bin");
    let f16k = td.join("f16k.bin");
    std::fs::write(&f4k, unique_blocks(0x41, 1)).unwrap();
    std::fs::write(&f8k, unique_blocks(0x42, 2)).unwrap();
    std::fs::write(&f16k, unique_blocks(0x43, 4)).unwrap();

    // 1. main write + overwrite + import-dir pass and atomic QuotaExceeded reject
    let vw = td.join("q_write.rafs");
    std::fs::copy(&base, &vw).unwrap();
    run_json(&vw, &["write", "--branch", "main", "--path", "/q1.bin", "--input-file", f4k.to_str().unwrap()]);
    run_json(&vw, &["write", "--branch", "main", "--path", "/meta/cfg_0.json", "--input-file", f4k.to_str().unwrap()]);
    let rej_w = run_raw(&vw, &["write", "--branch", "main", "--path", "/over.bin", "--input-file", f16k.to_str().unwrap()]);
    assert!(!rej_w.status.success(), "expected quota reject on write");
    assert_eq!(run_json(&vw, &["quota", "show", "main"])["exclusive_cow_bytes"], 4096);

    let imp_ok = td.join("imp_ok");
    let imp_over = td.join("imp_over");
    std::fs::create_dir_all(imp_ok.join("sub")).unwrap();
    std::fs::create_dir_all(&imp_over).unwrap();
    std::fs::write(imp_ok.join("sub/x.bin"), unique_blocks(0x44, 1)).unwrap();
    std::fs::write(imp_over.join("big.bin"), unique_blocks(0x45, 3)).unwrap();
    run_json(&vw, &["import-dir", "--branch", "main", "--src", imp_ok.to_str().unwrap(), "--prefix", "/imp"]);
    let rej_id = run_raw(&vw, &["import-dir", "--branch", "main", "--src", imp_over.to_str().unwrap(), "--prefix", "/imp2"]);
    assert!(!rej_id.status.success(), "expected quota reject on import-dir");
    assert_branch_matches_compacted(&vw, "main", &td, "q_write");

    // 2. Quota merge & promote on main and overlay ag2
    let vmp = td.join("q_mp.rafs");
    std::fs::copy(&base, &vmp).unwrap();
    run_json(&vmp, &["write", "--branch", "ag1", "--path", "/ok8k.bin", "--input-file", f8k.to_str().unwrap()]);
    run_json(&vmp, &["write", "--branch", "ag3", "--path", "/over16k.bin", "--input-file", f16k.to_str().unwrap()]);
    for bad in [
        vec!["merge", "ag3"],
        vec!["branch", "promote", "ag3"],
        vec!["merge", "ag3", "--into", "ag2"],
        vec!["branch", "promote", "ag3", "--into", "ag2"],
    ] {
        let out = run_raw(&vmp, &bad);
        assert!(!out.status.success(), "expected quota reject for {bad:?}");
    }
    for (tag, target, cmd) in [
        ("mm", "main", vec!["merge", "ag1"]),
        ("pm", "main", vec!["branch", "promote", "ag1"]),
        ("ma", "ag2", vec!["merge", "ag1", "--into", "ag2"]),
        ("pa", "ag2", vec!["branch", "promote", "ag1", "--into", "ag2"]),
    ] {
        let vc = td.join(format!("q_{tag}.rafs"));
        std::fs::copy(&vmp, &vc).unwrap();
        run_json(&vc, &cmd);
        assert_branch_matches_compacted(&vc, target, &td, tag);
    }

    // 3. R15-BUG-04: ancestor guardrail + intermediate parent dir max-inodes on import-dir
    let vg = td.join("guard_ino.rafs");
    std::fs::copy(&base, &vg).unwrap();
    run_json(&vg, &["guard", "add", "--id", "g_lock", "--pattern", "/locked", "--branch", "main"]);
    let rej_g = run_raw(&vg, &["import-dir", "--branch", "main", "--src", imp_ok.to_str().unwrap(), "--prefix", "/locked/sub"]);
    assert!(!rej_g.status.success(), "ancestor guardrail must deny /locked/sub");
    let cur_inodes = run_json(&vg, &["quota", "show", "main"])["inode_count"].as_u64().unwrap();
    run_json(&vg, &["quota", "set", "main", "--max-inodes", &(cur_inodes + 2).to_string()]);
    let rej_ino = run_raw(&vg, &["import-dir", "--branch", "main", "--src", imp_ok.to_str().unwrap(), "--prefix", "/deep/a/b"]);
    assert!(!rej_ino.status.success(), "intermediate parent dirs must count toward max-inodes");
    assert_eq!(run_json(&vg, &["fsck"])["ok"], Value::Bool(true));

    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn cli_e2e_r15_delta3_import_branch_multiref_and_wal_dec_dedup() {
    let td = mk_tmp_dir("delta3_dedup");
    let base = seed_base(&td);

    // 1. Export RAFSDELTA3 with a multi-ref shared block (same content as /base.bin block 0) + unique block
    let vsrc = td.join("d3_src.rafs");
    std::fs::copy(&base, &vsrc).unwrap();
    let shared_blk = unique_blocks(0x11, 1);
    let mut multi_ref = Vec::with_capacity(8192);
    multi_ref.extend_from_slice(&shared_blk);
    multi_ref.extend_from_slice(&shared_blk);
    let f_mr = td.join("mr.bin");
    let f_u = td.join("u.bin");
    std::fs::write(&f_mr, &multi_ref).unwrap();
    std::fs::write(&f_u, unique_blocks(0x55, 1)).unwrap();
    run_json(&vsrc, &["write", "--branch", "ag3", "--path", "/mr.bin", "--input-file", f_mr.to_str().unwrap()]);
    run_json(&vsrc, &["write", "--branch", "ag3", "--path", "/u.bin", "--input-file", f_u.to_str().unwrap()]);
    let d3 = td.join("ag3.rafsdelta");
    run_json(&vsrc, &["export", "--ref", "ag3", "--from", "s_base", "--out", d3.to_str().unwrap()]);

    let vdst = td.join("d3_dst.rafs");
    std::fs::copy(&base, &vdst).unwrap();
    let imp = run_json(&vdst, &["import", "--file", d3.to_str().unwrap(), "--name", "br_d3", "--as-branch"]);
    assert_eq!(imp["imported_extents"], 1);
    assert_eq!(imp["reused_extents"], 2, "R15-BUG-05: multi-ref base-reused block must count per reference");
    assert_branch_matches_compacted(&vdst, "br_d3", &td, "br_d3");
    run_json(&vdst, &["quota", "set", "br_d3", "--max-bytes", "32768"]);
    let f_more = td.join("more.bin");
    std::fs::write(&f_more, unique_blocks(0x56, 1)).unwrap();
    run_json(&vdst, &["write", "--branch", "br_d3", "--path", "/more.bin", "--input-file", f_more.to_str().unwrap()]);
    assert_branch_matches_compacted(&vdst, "br_d3", &td, "br_d3_w");

    // 2. R15-BUG-06 & R15-BUG-07: live WAL 2->1 dec dedup survival + partial-block RMW
    let vded = td.join("wal_dec.rafs");
    std::fs::copy(&base, &vded).unwrap();
    let f_dup = td.join("dup.bin");
    let dup_data = unique_blocks(0x77, 1);
    std::fs::write(&f_dup, &dup_data).unwrap();
    run_json(&vded, &["write", "--branch", "ag1", "--path", "/d.bin", "--input-file", f_dup.to_str().unwrap()]);
    run_json(&vded, &["write", "--branch", "ag2", "--path", "/d.bin", "--input-file", f_dup.to_str().unwrap()]);
    run_json(&vded, &["branch", "delete", "ag2"]);
    let hits_before = run_json(&vded, &["stats"])["dedup_hits"].as_u64().unwrap();
    run_json(&vded, &["write", "--branch", "main", "--path", "/d_main.bin", "--input-file", f_dup.to_str().unwrap()]);
    let hits_after = run_json(&vded, &["stats"])["dedup_hits"].as_u64().unwrap();
    assert!(hits_after > hits_before, "R15-BUG-06: live WAL extent must survive 2->1 dec for dedup");

    let patch = td.join("patch.bin");
    std::fs::write(&patch, b"PATCHED_R15").unwrap();
    run_json(&vded, &["write", "--branch", "main", "--path", "/d_main.bin", "--offset", "100", "--input-file", patch.to_str().unwrap()]);
    let cat_out = run_raw(&vded, &["read", "--ref", "main", "--path", "/d_main.bin"]);
    assert!(cat_out.status.success());
    let mut expected = dup_data.clone();
    expected[100..111].copy_from_slice(b"PATCHED_R15");
    assert_eq!(cat_out.stdout, expected, "R15-BUG-07: partial-block RMW mismatch");
    assert_eq!(run_json(&vded, &["fsck"])["ok"], Value::Bool(true));

    let _ = std::fs::remove_dir_all(&td);
}

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

fn rafs_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rafs")
}

fn mk_tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rafs_cli_e2e_r16_{tag}_{}_{}",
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

fn read_bytes(vol: &Path, ref_name: &str, path: &str) -> Vec<u8> {
    let out = Command::new(rafs_bin())
        .arg("--volume")
        .arg(vol)
        .args(["read", "--ref", ref_name, "--path", path])
        .output()
        .expect("spawn rafs read");
    assert!(
        out.status.success(),
        "read {ref_name}:{path} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn unique_blocks(seed: u8, n: usize) -> Vec<u8> {
    let mut out = vec![seed; n * 4096];
    for b in 0..n {
        out[b * 4096] = seed;
        out[b * 4096 + 1] = b as u8;
        out[b * 4096 + 2] = (b >> 8) as u8;
        out[b * 4096 + 3] = (b >> 16) as u8;
    }
    out
}

fn force_clean_ckpt(vol: &Path) {
    run_json(vol, &["branch", "fork", "s_base", "_r16_ckpt_b"]);
    run_json(vol, &["write", "--branch", "_r16_ckpt_b", "--path", "/_ckpt_tmp", "--text", "__rafs_ckpt_1__"]);
    let fbig = vol.with_extension("ckpt257k.tmp");
    std::fs::write(&fbig, vec![b'Z'; 256 * 1024 + 1]).unwrap();
    run_json(vol, &["write", "--branch", "_r16_ckpt_b", "--path", "/_ckpt_tmp", "--input-file", fbig.to_str().unwrap()]);
    let _ = std::fs::remove_file(&fbig);
    run_json(vol, &["clone", "--branch", "_r16_ckpt_b", "--src", "/_ckpt_tmp", "--dst", "/_ckpt_c"]);
    run_json(vol, &["branch", "delete", "_r16_ckpt_b"]);
    run_json(vol, &["snapshot", "create", "--branch", "main", "_r16_ckpt_s"]);
    run_json(vol, &["snapshot", "retention", "--keep-last", "0"]);
    let st = run_json(vol, &["stats"]);
    assert_eq!(st["recovery"]["replayed_wal_frames"], 0, "expected 0-WAL clean checkpoint");
}

fn seed_base(td: &Path, big_blocks: usize) -> PathBuf {
    let seed = td.join("seed");
    std::fs::create_dir_all(seed.join("meta")).unwrap();
    std::fs::write(seed.join("base.bin"), unique_blocks(0x11, 4)).unwrap();
    if big_blocks > 0 {
        std::fs::write(seed.join("weights.bin"), unique_blocks(0x77, big_blocks)).unwrap();
    }
    for i in 0..4 {
        std::fs::write(
            seed.join("meta").join(format!("cfg_{i}.json")),
            format!(r#"{{"id":{i},"ver":"v0","pad":"aaaaaaaaaaaaaaaaaaaaaaaa"}}"#),
        )
        .unwrap();
    }
    let vol = td.join("base.rafs");
    run_json(&vol, &["mkfs", "--wal-mb", "16"]);
    run_json(
        &vol,
        &["import-dir", "--branch", "main", "--src", seed.to_str().unwrap(), "--prefix", "/"],
    );
    run_json(&vol, &["snapshot", "create", "--branch", "main", "--pin", "s_base"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag1"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag2"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag_exp", "--ttl-secs", "1"]);
    force_clean_ckpt(&vol);
    vol
}

fn assert_parity(vol: &Path, branches: &[&str], snaps: &[&str], td: &Path, tag: &str) {
    assert_eq!(run_json(vol, &["fsck"])["ok"], Value::Bool(true), "{tag} fsck failed");
    let st_d = run_json(vol, &["stats"]);
    let br_d: Vec<_> = branches
        .iter()
        .map(|b| (*b, run_json(vol, &["branch", "inspect", b]), run_json(vol, &["quota", "show", b])))
        .collect();
    let sn_d: Vec<_> = snaps
        .iter()
        .map(|s| (*s, run_json(vol, &["snapshot", "inspect", s])))
        .collect();

    let gt = td.join(format!("{tag}_gt.rafs"));
    std::fs::copy(vol, &gt).unwrap();
    force_clean_ckpt(&gt);
    let st_g = run_json(&gt, &["stats"]);
    assert_eq!(st_d["live_extents"], st_g["live_extents"], "{tag} stats.live_extents");
    assert_eq!(st_d["live_extent_bytes"], st_g["live_extent_bytes"], "{tag} stats.live_extent_bytes");
    for (b, bi_d, qs_d) in br_d {
        let bi_g = run_json(&gt, &["branch", "inspect", b]);
        let qs_g = run_json(&gt, &["quota", "show", b]);
        for k in ["inode_count", "logical_bytes", "shared_bytes", "exclusive_cow_bytes", "unique_extents"] {
            assert_eq!(bi_d[k], bi_g[k], "{tag} branch({b}).{k}");
        }
        for k in ["inode_count", "logical_bytes", "shared_bytes", "exclusive_cow_bytes"] {
            assert_eq!(qs_d[k], qs_g[k], "{tag} quota({b}).{k}");
        }
    }
    for (s, si_d) in sn_d {
        let si_g = run_json(&gt, &["snapshot", "inspect", s]);
        for k in ["file_blocks", "unique_extents", "logical_bytes", "exclusive_bytes"] {
            assert!(!si_d[k].is_null(), "{tag} snap({s}).{k} null");
            assert_eq!(si_d[k], si_g[k], "{tag} snap({s}).{k}");
        }
    }
    let _ = std::fs::remove_file(&gt);
}

#[test]
fn cli_e2e_r16_post_ckpt_full_snaps_safety_snaps_and_forked_branch() {
    let td = mk_tmp_dir("17_1");
    let vol = seed_base(&td, 0);
    let f1 = td.join("f1.bin");
    let f2 = td.join("f2.bin");
    let f3 = td.join("f3.bin");
    std::fs::write(&f1, unique_blocks(0x21, 2)).unwrap();
    std::fs::write(&f2, unique_blocks(0x22, 1)).unwrap();
    std::fs::write(&f3, unique_blocks(0x23, 2)).unwrap();

    run_json(&vol, &["write", "--branch", "main", "--path", "/m_post.bin", "--input-file", f1.to_str().unwrap()]);
    run_json(&vol, &["snapshot", "create", "--branch", "main", "--pin", "s_main_new"]);
    assert_parity(&vol, &["main", "ag1"], &["s_base", "s_main_new"], &td, "snap_main");

    run_json(&vol, &["branch", "fork", "s_main_new", "br_from_m"]);
    run_json(&vol, &["write", "--branch", "br_from_m", "--path", "/bfm.bin", "--input-file", f2.to_str().unwrap()]);
    assert_parity(&vol, &["main", "ag1", "br_from_m"], &["s_base", "s_main_new"], &td, "fork_m");

    // Safety snapshots from main rollback, merge, and promote
    let v_rb = td.join("rb.rafs");
    std::fs::copy(&vol, &v_rb).unwrap();
    let rb = run_json(&v_rb, &["rollback", "--target", "s_base", "--branch", "main"]);
    let rb_snap = rb["safety_snapshot"].as_str().unwrap().to_string();
    assert_parity(&v_rb, &["main", "br_from_m"], &["s_base", "s_main_new", &rb_snap], &td, "rb_main");

    let v_mg = td.join("mg.rafs");
    std::fs::copy(&vol, &v_mg).unwrap();
    run_json(&v_mg, &["write", "--branch", "ag1", "--path", "/ag1_m.bin", "--input-file", f3.to_str().unwrap()]);
    let mg = run_json(&v_mg, &["merge", "ag1"]);
    let mg_snap = mg["safety_snapshot"].as_str().unwrap().to_string();
    assert_parity(&v_mg, &["main", "ag1"], &["s_base", "s_main_new", &mg_snap], &td, "mg_main");

    let v_pr = td.join("pr.rafs");
    std::fs::copy(&vol, &v_pr).unwrap();
    run_json(&v_pr, &["write", "--branch", "ag1", "--path", "/ag1_p.bin", "--input-file", f3.to_str().unwrap()]);
    let pr = run_json(&v_pr, &["branch", "promote", "ag1"]);
    let pr_snap = pr["safety_snapshot"].as_str().unwrap().to_string();
    assert_parity(&v_pr, &["main", "ag1"], &["s_base", "s_main_new", &pr_snap], &td, "pr_main");

    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn cli_e2e_r16_paired_full_snap_delete_retention_reap_and_reclaim() {
    let td = mk_tmp_dir("17_2");
    let vol = seed_base(&td, 0);
    let f1 = td.join("f1.bin");
    let f2 = td.join("f2.bin");
    let f3 = td.join("f3.bin");
    std::fs::write(&f1, unique_blocks(0x31, 2)).unwrap();
    std::fs::write(&f2, unique_blocks(0x32, 1)).unwrap();
    std::fs::write(&f3, unique_blocks(0x33, 1)).unwrap();

    run_json(&vol, &["write", "--branch", "main", "--path", "/pm.bin", "--input-file", f1.to_str().unwrap()]);
    run_json(&vol, &["write", "--branch", "ag1", "--path", "/a1.bin", "--input-file", f2.to_str().unwrap()]);
    run_json(&vol, &["write", "--branch", "ag_exp", "--path", "/ex.bin", "--input-file", f3.to_str().unwrap()]);
    run_json(&vol, &["snapshot", "create", "--branch", "main", "s_main_new"]);

    // Case A: retention deletes post-ckpt full snapshot s_main_new cleanly
    let v_ret = td.join("ret.rafs");
    std::fs::copy(&vol, &v_ret).unwrap();
    let ret = run_json(&v_ret, &["snapshot", "retention", "--keep-last", "0"]);
    assert_eq!(ret["deleted_snapshots"], serde_json::json!(["s_main_new"]));
    assert_parity(&v_ret, &["main", "ag1", "ag_exp"], &["s_base"], &td, "ret_del");

    // Case B: explicit snapshot delete s_main_new + dirty lease reap + stats/inspect parity
    let v_del = td.join("del.rafs");
    std::fs::copy(&vol, &v_del).unwrap();
    run_json(&v_del, &["snapshot", "delete", "s_main_new"]);
    assert_parity(&v_del, &["main", "ag1", "ag_exp"], &["s_base"], &td, "post_del");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let reap = run_json(&v_del, &["lease", "reap"]);
    assert_eq!(reap["reaped_branches"], serde_json::json!(["ag_exp"]));
    assert_parity(&v_del, &["main", "ag1"], &["s_base"], &td, "post_reap");

    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn cli_e2e_r16_import_dir_overwrite_and_full_source_quota_merge() {
    let td = mk_tmp_dir("18_1");
    let vol = seed_base(&td, 0);
    run_json(&vol, &["quota", "set", "ag2", "--max-bytes", "24576"]);
    force_clean_ckpt(&vol);

    // 1. import-dir overwriting existing /meta/cfg_0.json on BOTH overlay ag1 and FULL main
    let imp = td.join("imp_ow");
    std::fs::create_dir_all(imp.join("meta")).unwrap();
    let new_cfg = br#"{"id":0,"ver":"v2-overwritten","ok":true}"#;
    std::fs::write(imp.join("meta/cfg_0.json"), new_cfg).unwrap();
    std::fs::write(imp.join("meta/extra.json"), br#"{"extra":1}"#).unwrap();

    run_json(&vol, &["import-dir", "--branch", "ag1", "--src", imp.to_str().unwrap(), "--prefix", "/"]);
    run_json(&vol, &["import-dir", "--branch", "main", "--src", imp.to_str().unwrap(), "--prefix", "/"]);
    assert_eq!(read_bytes(&vol, "ag1", "/meta/cfg_0.json"), new_cfg);
    assert_eq!(read_bytes(&vol, "main", "/meta/cfg_0.json"), new_cfg);
    assert_parity(&vol, &["main", "ag1", "ag2"], &["s_base"], &td, "imp_ow");

    // 2. FULL main -> overlay ag2 WITH --max-bytes quota (pass + atomic reject)
    let f16k = td.join("f16k.bin");
    let f20k = td.join("f20k.bin");
    std::fs::write(&f16k, unique_blocks(0x41, 4)).unwrap();
    std::fs::write(&f20k, unique_blocks(0x42, 5)).unwrap();
    run_json(&vol, &["write", "--branch", "main", "--path", "/m16k.bin", "--input-file", f16k.to_str().unwrap()]);

    let v_rej = td.join("q_rej.rafs");
    std::fs::copy(&vol, &v_rej).unwrap();
    run_json(&v_rej, &["quota", "set", "ag2", "--max-bytes", "8192"]);
    let rej1 = run_raw(&v_rej, &["merge", "main", "--into", "ag2"]);
    assert!(!rej1.status.success(), "expected atomic QuotaExceeded for FULL main -> overlay ag2");
    assert_eq!(run_json(&v_rej, &["fsck"])["ok"], Value::Bool(true));

    run_json(&vol, &["merge", "main", "--into", "ag2"]);
    assert_parity(&vol, &["main", "ag1", "ag2"], &["s_base"], &td, "full_to_ov");

    // 3. FULL main -> FULL ag2 WITH --max-bytes quota (atomic reject + pass after quota raise)
    run_json(&vol, &["write", "--branch", "main", "--path", "/m20k.bin", "--input-file", f20k.to_str().unwrap()]);
    let rej2 = run_raw(&vol, &["merge", "main", "--into", "ag2"]);
    assert!(!rej2.status.success(), "expected atomic QuotaExceeded for FULL main -> FULL ag2");
    assert_eq!(run_json(&vol, &["fsck"])["ok"], Value::Bool(true));

    run_json(&vol, &["quota", "set", "ag2", "--max-bytes", "65536"]);
    run_json(&vol, &["merge", "main", "--into", "ag2"]);
    assert_parity(&vol, &["main", "ag1", "ag2"], &["s_base"], &td, "full_to_full");

    let _ = std::fs::remove_dir_all(&td);
}

#[test]
fn cli_e2e_r16_large_file_rch1_partial_write_and_bug_regressions() {
    let td = mk_tmp_dir("18_2_bugs");
    // 768 blocks = 3 MiB >= 512 blocks so RCH1 trailer is emitted into RBIN3 checkpoint
    let vol = seed_base(&td, 768);
    let patch_a = unique_blocks(0xAA, 1);
    let patch_m = unique_blocks(0xBB, 1);
    let pa = td.join("pa.bin");
    let pm = td.join("pm.bin");
    std::fs::write(&pa, &patch_a).unwrap();
    std::fs::write(&pm, &patch_m).unwrap();

    // 1. RCH1 partial write at offset 4096 on BOTH ag1 and main
    run_json(
        &vol,
        &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "4096", "--input-file", pa.to_str().unwrap()],
    );
    run_json(
        &vol,
        &["write", "--branch", "main", "--path", "/weights.bin", "--offset", "4096", "--input-file", pm.to_str().unwrap()],
    );
    let rd_a = read_bytes(&vol, "ag1", "/weights.bin");
    let rd_m = read_bytes(&vol, "main", "/weights.bin");
    assert_eq!(rd_a.len(), 768 * 4096);
    assert_eq!(rd_m.len(), 768 * 4096);
    assert_eq!(&rd_a[4096..8192], patch_a.as_slice());
    assert_eq!(&rd_m[4096..8192], patch_m.as_slice());
    assert_eq!(&rd_a[0..4096], &rd_m[0..4096]);
    assert_parity(&vol, &["main", "ag1", "ag2"], &["s_base"], &td, "rch1_pw");

    // 2. R16-BUG-04 (clone on FULL main) + R16-BUG-05 (reset onto overlay snap) + R16-BUG-08 (checkpoint+free_slot)
    run_json(&vol, &["clone", "--branch", "main", "--src", "/base.bin", "--dst", "/base_cloned.bin"]);
    run_json(&vol, &["snapshot", "create", "--branch", "ag1", "s_ag1_ov"]);
    run_json(&vol, &["branch", "fork", "s_ag1_ov", "ag_ov_child"]);
    run_json(&vol, &["write", "--branch", "ag_ov_child", "--path", "/tmp_reset.bin", "--input-file", pm.to_str().unwrap()]);
    run_json(&vol, &["branch", "reset", "ag_ov_child"]);
    assert_eq!(read_bytes(&vol, "ag_ov_child", "/weights.bin")[4096..8192], patch_a[..]);
    assert_parity(&vol, &["main", "ag1", "ag_ov_child"], &["s_base", "s_ag1_ov"], &td, "r16_bug04_05");
    force_clean_ckpt(&vol);
    run_json(&vol, &["write", "--branch", "ag1", "--path", "/post_r16_bug08.bin", "--input-file", pa.to_str().unwrap()]);
    assert_eq!(run_json(&vol, &["fsck"])["ok"], Value::Bool(true));

    let _ = std::fs::remove_dir_all(&td);
}

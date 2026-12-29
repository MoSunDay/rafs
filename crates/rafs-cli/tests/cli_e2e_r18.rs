use serde_json::Value;
use std::os::unix::fs::symlink as unix_symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

fn rafs_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rafs")
}

fn mk_tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rafs_cli_e2e_r18_{tag}_{}_{}",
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
    run_json(vol, &["branch", "fork", "s_base", "_r18_ckpt_b"]);
    run_json(vol, &["write", "--branch", "_r18_ckpt_b", "--path", "/_ckpt_tmp", "--text", "__rafs_ckpt_1__"]);
    let fbig = vol.with_extension("ckpt257k.tmp");
    std::fs::write(&fbig, vec![b'Z'; 256 * 1024 + 1]).unwrap();
    run_json(vol, &["write", "--branch", "_r18_ckpt_b", "--path", "/_ckpt_tmp", "--input-file", fbig.to_str().unwrap()]);
    let _ = std::fs::remove_file(&fbig);
    run_json(vol, &["clone", "--branch", "_r18_ckpt_b", "--src", "/_ckpt_tmp", "--dst", "/_ckpt_c"]);
    run_json(vol, &["branch", "delete", "_r18_ckpt_b"]);
    run_json(vol, &["snapshot", "create", "--branch", "main", "_r18_ckpt_s"]);
    run_json(vol, &["snapshot", "retention", "--keep-last", "0"]);
    let st = run_json(vol, &["stats"]);
    assert_eq!(st["recovery"]["replayed_wal_frames"], 0, "expected 0-WAL clean ckpt");
}

fn assert_compacted_parity(vol: &Path, dir: &Path, tag: &str, branches: &[&str], snaps: &[&str]) {
    assert_eq!(run_json(vol, &["fsck"])["ok"], Value::Bool(true), "{tag} fsck");
    let st_f = run_json(vol, &["stats"]);
    let br_f: Vec<_> = branches
        .iter()
        .map(|&b| (b, run_json(vol, &["branch", "inspect", b]), run_json(vol, &["quota", "show", b])))
        .collect();
    let sn_f: Vec<_> = snaps
        .iter()
        .map(|&s| (s, run_json(vol, &["snapshot", "inspect", s])))
        .collect();

    let gt = dir.join(format!("{tag}_gt.rafs"));
    std::fs::copy(vol, &gt).unwrap();
    if let Some(arr) = run_json(&gt, &["snapshot", "list"]).as_array() {
        for item in arr {
            if !item["pinned"].as_bool().unwrap_or(false) {
                if let Some(nm) = item["name"].as_str() {
                    run_json(&gt, &["snapshot", "pin", nm]);
                }
            }
        }
    }
    force_clean_ckpt(&gt);
    let st_g = run_json(&gt, &["stats"]);
    assert_eq!(st_f["live_extents"], st_g["live_extents"], "{tag} live_extents");
    assert_eq!(st_f["live_extent_bytes"], st_g["live_extent_bytes"], "{tag} live_extent_bytes");
    for (b, bf, qf) in br_f {
        let bg = run_json(&gt, &["branch", "inspect", b]);
        let qg = run_json(&gt, &["quota", "show", b]);
        for k in ["exclusive_cow_bytes", "shared_bytes", "logical_bytes", "unique_extents", "inode_count"] {
            assert_eq!(bf[k], bg[k], "{tag} br({b}).{k}");
        }
        for k in ["exclusive_cow_bytes", "shared_bytes", "logical_bytes", "inode_count"] {
            assert_eq!(qf[k], qg[k], "{tag} quota({b}).{k}");
        }
    }
    for (s, sf) in sn_f {
        let sg = run_json(&gt, &["snapshot", "inspect", s]);
        for k in ["file_blocks", "unique_extents", "logical_bytes", "exclusive_bytes"] {
            assert_eq!(sf[k], sg[k], "{tag} sn({s}).{k}");
        }
    }
    let _ = std::fs::remove_file(&gt);
}

fn seed_r18_vol(dir: &Path, name: &str, no_dedup: bool, big_blocks: usize) -> (PathBuf, Vec<u8>) {
    let seed = dir.join(format!("seed_{name}"));
    std::fs::create_dir_all(seed.join("meta")).unwrap();
    let big = unique_blocks(0x41, big_blocks);
    std::fs::write(seed.join("weights.bin"), &big).unwrap();
    let small = unique_blocks(0x22, 4);
    std::fs::write(seed.join("small.bin"), &small).unwrap();
    for i in 0..4 {
        std::fs::write(
            seed.join("meta").join(format!("cfg_{i}.json")),
            format!("{{\"id\":{i},\"tag\":\"r18-{i}\"}}"),
        )
        .unwrap();
    }
    unix_symlink("/small.bin", seed.join("link.bin")).unwrap();

    let vol = dir.join(format!("{name}.rafs"));
    if no_dedup {
        run_json(&vol, &["mkfs", "--wal-mb", "16", "--no-dedup"]);
    } else {
        run_json(&vol, &["mkfs", "--wal-mb", "16"]);
    }
    run_json(&vol, &["import-dir", "--branch", "main", "--src", seed.to_str().unwrap(), "--prefix", "/"]);
    run_json(&vol, &["snapshot", "create", "--branch", "main", "--pin", "s_base"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag1"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag2"]);
    force_clean_ckpt(&vol);
    let _ = std::fs::remove_dir_all(&seed);
    (vol, big)
}

#[test]
fn cli_e2e_r18_1_bug04_bug06_bug07_merkle_nodedup_and_symlink_errors() {
    let dir = mk_tmp_dir("bugs");

    let (vol, _) = seed_r18_vol(&dir, "dedup", false, 32);
    let orig_small = read_bytes(&vol, "main", "/small.bin");
    run_json(&vol, &["tag", "set", "--branch", "ag1", "--path", "/small.bin", "--key", "stage", "--value", "r18"]);
    let patch = vec![0xEEu8; 256];
    let pf = dir.join("patch.bin");
    std::fs::write(&pf, &patch).unwrap();
    run_json(
        &vol,
        &["write", "--branch", "ag1", "--path", "/small.bin", "--offset", "4096", "--input-file", pf.to_str().unwrap()],
    );
    let mut expect_small = orig_small.clone();
    expect_small[4096..4096 + 256].copy_from_slice(&patch);
    assert_eq!(read_bytes(&vol, "ag1", "/small.bin"), expect_small);
    let tags = run_json(&vol, &["tag", "get", "--ref", "ag1", "--path", "/small.bin"]);
    assert_eq!(tags["stage"], "r18");
    assert_eq!(run_json(&vol, &["fsck"])["ok"], Value::Bool(true));

    for args in [
        vec!["write", "--branch", "ag1", "--path", "/link.bin", "--offset", "0", "--input-file", pf.to_str().unwrap()],
        vec!["read", "--ref", "ag1", "--path", "/link.bin"],
        vec!["clone", "--branch", "ag1", "--src", "/link.bin", "--dst", "/link_copy.bin"],
    ] {
        let out = run_raw(&vol, &args);
        assert!(!out.status.success(), "symlink op {args:?} must fail");
        let err = String::from_utf8_lossy(&out.stderr).to_lowercase();
        assert!(!err.contains("is a directory") && !err.contains("isadirectory"), "unexpected EISDIR for {args:?}: {err}");
    }
    assert_eq!(run_json(&vol, &["fsck"])["ok"], Value::Bool(true));

    let (vnd, _) = seed_r18_vol(&dir, "nodedup", true, 32);
    let same_blk = read_bytes(&vnd, "main", "/small.bin")[4096..8192].to_vec();
    let sf = dir.join("same_blk.bin");
    std::fs::write(&sf, &same_blk).unwrap();
    run_json(
        &vnd,
        &["write", "--branch", "ag1", "--path", "/small.bin", "--offset", "4096", "--input-file", sf.to_str().unwrap()],
    );
    let d_same = run_json(&vnd, &["diff", "s_base", "ag1"]);
    assert_eq!(d_same["entries"].as_array().unwrap().len(), 0, "identical no-dedup overwrite must have 0 diff entries");

    run_json(
        &vnd,
        &["write", "--branch", "ag1", "--path", "/small.bin", "--offset", "4096", "--input-file", pf.to_str().unwrap()],
    );
    let d_mod = run_json(&vnd, &["diff", "s_base", "ag1"]);
    let entries = d_mod["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["path"], "/small.bin");
    assert_eq!(entries[0]["changed_blocks"], serde_json::json!([1]));
    assert_eq!(run_json(&vnd, &["fsck"])["ok"], Value::Bool(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_e2e_r18_2_post_clone_full_lifecycle_and_compacted_parity() {
    let dir = mk_tmp_dir("post_clone");
    let (vol, orig_big) = seed_r18_vol(&dir, "clone", false, 520);

    let p1 = vec![0x7Au8; 4096];
    let p2 = vec![0x8Bu8; 4096];
    let pf1 = dir.join("p1.bin");
    let pf2 = dir.join("p2.bin");
    std::fs::write(&pf1, &p1).unwrap();
    std::fs::write(&pf2, &p2).unwrap();

    run_json(&vol, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "40960", "--input-file", pf1.to_str().unwrap()]);
    run_json(&vol, &["clone", "--branch", "ag1", "--src", "/weights.bin", "--dst", "/w_clone.bin"]);

    assert_compacted_parity(&vol, &dir, "clone_init", &["main", "ag1", "ag2"], &["s_base"]);
    let ret = run_json(&vol, &["snapshot", "retention", "--keep-last", "10"]);
    assert_eq!(ret["deleted_snapshots"].as_array().unwrap().len(), 0);
    let diff = run_json(&vol, &["diff", "s_base", "ag1"]);
    let paths: Vec<&str> = diff["entries"].as_array().unwrap().iter().map(|e| e["path"].as_str().unwrap()).collect();
    assert_eq!(paths, vec!["/w_clone.bin", "/weights.bin"]);

    run_json(&vol, &["write", "--branch", "ag1", "--path", "/w_clone.bin", "--offset", "81920", "--input-file", pf2.to_str().unwrap()]);
    let mut expect_w = orig_big.clone();
    expect_w[40960..45056].copy_from_slice(&p1);
    let mut expect_c = expect_w.clone();
    expect_c[81920..86016].copy_from_slice(&p2);
    assert_eq!(read_bytes(&vol, "ag1", "/weights.bin"), expect_w);
    assert_eq!(read_bytes(&vol, "ag1", "/w_clone.bin"), expect_c);
    assert_compacted_parity(&vol, &dir, "clone_write", &["main", "ag1", "ag2"], &["s_base"]);

    run_json(&vol, &["merge", "ag1", "--into", "ag2"]);
    assert_eq!(read_bytes(&vol, "ag2", "/w_clone.bin"), expect_c);
    assert_compacted_parity(&vol, &dir, "clone_merge", &["main", "ag1", "ag2"], &["s_base"]);

    run_json(&vol, &["branch", "reset", "ag2"]);
    assert_eq!(read_bytes(&vol, "ag2", "/weights.bin"), orig_big);
    assert_compacted_parity(&vol, &dir, "clone_reset", &["main", "ag1", "ag2"], &["s_base"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_e2e_r18_3_merge_del_retention_and_covering_snap_inspect_parity() {
    let dir = mk_tmp_dir("merge_snap");
    let (vol, _) = seed_r18_vol(&dir, "ms", false, 520);

    let p1 = vec![0x9Cu8; 4096];
    let pf1 = dir.join("p1.bin");
    std::fs::write(&pf1, &p1).unwrap();

    run_json(&vol, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", pf1.to_str().unwrap()]);
    let m = run_json(&vol, &["merge", "ag1"]);
    let sm = m["safety_snapshot"].as_str().unwrap().to_string();
    run_json(&vol, &["snapshot", "create", "--branch", "main", "s_m2"]);
    run_json(&vol, &["branch", "delete", "ag1"]);

    let ret_keep = run_json(&vol, &["snapshot", "retention", "--keep-last", "10"]);
    assert_eq!(ret_keep["deleted_snapshots"].as_array().unwrap().len(), 0);
    assert_compacted_parity(&vol, &dir, "ms_keep", &["main", "ag2"], &["s_base", &sm, "s_m2"]);

    run_json(&vol, &["snapshot", "unpin", &sm]);
    let ret_del = run_json(&vol, &["snapshot", "retention", "--keep-last", "0"]);
    let dels = ret_del["deleted_snapshots"].as_array().unwrap();
    assert!(dels.iter().any(|v| v.as_str() == Some(sm.as_str())));
    assert!(dels.iter().any(|v| v.as_str() == Some("s_m2")));
    assert_compacted_parity(&vol, &dir, "ms_del", &["main", "ag2"], &["s_base"]);

    let (v_cov, _) = seed_r18_vol(&dir, "cov", false, 520);
    let p2 = vec![0xADu8; 4096];
    let pf2 = dir.join("p2.bin");
    std::fs::write(&pf2, &p2).unwrap();
    // Case B (covered): FULL snapshot s_cov on main covers block 0 before main overwrites it -> s_base excl == 0
    run_json(&v_cov, &["snapshot", "create", "--branch", "main", "s_cov"]);
    run_json(&v_cov, &["write", "--branch", "main", "--path", "/weights.bin", "--offset", "0", "--input-file", pf2.to_str().unwrap()]);
    let sb_cov = run_json(&v_cov, &["snapshot", "inspect", "s_base"]);
    assert_eq!(sb_cov["exclusive_bytes"], 0, "covered s_base must have 0 exclusive_bytes");
    assert_compacted_parity(&v_cov, &dir, "cov_zero", &["main", "ag1", "ag2"], &["s_base", "s_cov"]);

    // Case A (uncovered): deleting s_cov leaves only s_base holding old block 0 -> s_base excl == 4096
    run_json(&v_cov, &["snapshot", "delete", "s_cov"]);
    let sb_uncov = run_json(&v_cov, &["snapshot", "inspect", "s_base"]);
    assert_eq!(sb_uncov["exclusive_bytes"], 4096, "uncovered s_base must have 4096 exclusive_bytes");
    assert_compacted_parity(&v_cov, &dir, "cov_4096", &["main", "ag1", "ag2"], &["s_base"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_e2e_r18_4_delta3_tag2_clone_overlay_to_overlay_and_nodedup_matrix() {
    let dir = mk_tmp_dir("delta3");
    let (vol, orig_big) = seed_r18_vol(&dir, "src", false, 520);
    let dst = dir.join("dst.rafs");
    std::fs::copy(&vol, &dst).unwrap();

    let p1 = vec![0xB1u8; 4096];
    let p2 = vec![0xC2u8; 4096];
    let p3 = vec![0xD3u8; 4096];
    let (pf1, pf2, pf3) = (dir.join("p1.bin"), dir.join("p2.bin"), dir.join("p3.bin"));
    std::fs::write(&pf1, &p1).unwrap();
    std::fs::write(&pf2, &p2).unwrap();
    std::fs::write(&pf3, &p3).unwrap();

    run_json(&vol, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "4096", "--input-file", pf1.to_str().unwrap()]);
    run_json(&vol, &["clone", "--branch", "ag1", "--src", "/weights.bin", "--dst", "/w_clone.bin"]);
    let arc_clone = dir.join("clone.delta3");
    run_json(&vol, &["export", "--ref", "ag1", "--from", "s_base", "--out", arc_clone.to_str().unwrap()]);
    assert!(std::fs::metadata(&arc_clone).unwrap().len() < 64 * 1024, "clone Tag 2 archive must stay compact");
    run_json(&dst, &["import", "--file", arc_clone.to_str().unwrap(), "--name", "b_clone", "--as-branch"]);
    run_json(&dst, &["import", "--file", arc_clone.to_str().unwrap(), "--name", "s_imp"]);
    let mut expect_ag1 = orig_big.clone();
    expect_ag1[4096..8192].copy_from_slice(&p1);
    assert_eq!(read_bytes(&dst, "b_clone", "/weights.bin"), expect_ag1);
    assert_eq!(read_bytes(&dst, "b_clone", "/w_clone.bin"), expect_ag1);

    run_json(&dst, &["write", "--branch", "b_clone", "--path", "/weights.bin", "--offset", "8192", "--input-file", pf2.to_str().unwrap()]);
    let arc_ov1 = dir.join("ov_imp.delta3");
    run_json(&dst, &["export", "--ref", "b_clone", "--from", "s_imp", "--out", arc_ov1.to_str().unwrap()]);
    assert!(std::fs::metadata(&arc_ov1).unwrap().len() < 64 * 1024, "Ov->Ov b_clone from s_imp must stay compact");
    run_json(&dst, &["import", "--file", arc_ov1.to_str().unwrap(), "--name", "b_ov1", "--as-branch"]);
    let mut expect_ov1 = expect_ag1.clone();
    expect_ov1[8192..12288].copy_from_slice(&p2);
    assert_eq!(read_bytes(&dst, "b_ov1", "/weights.bin"), expect_ov1);

    run_json(&vol, &["write", "--branch", "ag2", "--path", "/weights.bin", "--offset", "12288", "--input-file", pf3.to_str().unwrap()]);
    let arc_ov2 = dir.join("ov_div.delta3");
    run_json(&vol, &["export", "--ref", "ag2", "--from", "ag1", "--out", arc_ov2.to_str().unwrap()]);
    assert!(std::fs::metadata(&arc_ov2).unwrap().len() < 64 * 1024, "diverged Ov->Ov ag2 from ag1 must stay compact");
    run_json(&vol, &["import", "--file", arc_ov2.to_str().unwrap(), "--name", "b_ov2", "--as-branch"]);
    let mut expect_ag2 = orig_big.clone();
    expect_ag2[12288..16384].copy_from_slice(&p3);
    assert_eq!(read_bytes(&vol, "b_ov2", "/weights.bin"), expect_ag2);
    assert_compacted_parity(&vol, &dir, "ov_div", &["main", "ag1", "ag2", "b_ov2"], &["s_base"]);
    assert_compacted_parity(&dst, &dir, "ov_dst", &["main", "b_clone", "b_ov1"], &["s_base", "s_imp"]);

    let (vnd, orig_nd) = seed_r18_vol(&dir, "nd_src", true, 520);
    let vnd_dst = dir.join("nd_dst.rafs");
    std::fs::copy(&vnd, &vnd_dst).unwrap();
    run_json(&vnd, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "16384", "--input-file", pf1.to_str().unwrap()]);
    let arc_nd = dir.join("nodedup.delta3");
    run_json(&vnd, &["export", "--ref", "ag1", "--from", "s_base", "--out", arc_nd.to_str().unwrap()]);
    assert!(std::fs::metadata(&arc_nd).unwrap().len() < 64 * 1024, "no-dedup Tag 2 archive must stay compact");
    run_json(&vnd_dst, &["import", "--file", arc_nd.to_str().unwrap(), "--name", "b_nd", "--as-branch"]);
    let mut expect_nd = orig_nd.clone();
    expect_nd[16384..20480].copy_from_slice(&p1);
    assert_eq!(read_bytes(&vnd_dst, "b_nd", "/weights.bin"), expect_nd);
    assert_compacted_parity(&vnd_dst, &dir, "nd_dst", &["main", "b_nd"], &["s_base"]);
    let _ = std::fs::remove_dir_all(&dir);
}

use serde_json::Value;
use std::os::unix::fs::symlink as unix_symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

fn rafs_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rafs")
}

fn mk_tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rafs_cli_e2e_r19_{tag}_{}_{}",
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
        .arg("--volume").arg(vol).arg("--json").args(args)
        .output().expect("spawn rafs");
    assert!(
        out.status.success(),
        "rafs {args:?} failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid json stdout")
}

fn run_raw(vol: &Path, args: &[&str]) -> std::process::Output {
    Command::new(rafs_bin()).arg("--volume").arg(vol).args(args).output().expect("spawn rafs")
}

fn read_bytes(vol: &Path, ref_name: &str, path: &str) -> Vec<u8> {
    let out = Command::new(rafs_bin())
        .arg("--volume").arg(vol)
        .args(["read", "--ref", ref_name, "--path", path])
        .output().expect("spawn rafs read");
    assert!(out.status.success(), "read {ref_name}:{path} failed: {}", String::from_utf8_lossy(&out.stderr));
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
    let snaps = run_json(vol, &["snapshot", "list"]);
    if let Some(arr) = snaps.as_array() {
        for s in arr {
            if !s["pinned"].as_bool().unwrap_or(false) {
                if let Some(name) = s["name"].as_str() {
                    run_json(vol, &["snapshot", "pin", name]);
                }
            }
        }
    }
    run_json(vol, &["branch", "fork", "s_base", "_r19_ckpt_b"]);
    run_json(vol, &["write", "--branch", "_r19_ckpt_b", "--path", "/_ckpt_tmp", "--text", "__rafs_ckpt_1__"]);
    let fbig = vol.with_extension("ckpt257k.tmp");
    std::fs::write(&fbig, vec![b'Z'; 256 * 1024 + 1]).unwrap();
    run_json(vol, &["write", "--branch", "_r19_ckpt_b", "--path", "/_ckpt_tmp", "--input-file", fbig.to_str().unwrap()]);
    let _ = std::fs::remove_file(&fbig);
    run_json(vol, &["clone", "--branch", "_r19_ckpt_b", "--src", "/_ckpt_tmp", "--dst", "/_ckpt_c"]);
    run_json(vol, &["branch", "delete", "_r19_ckpt_b"]);
    run_json(vol, &["snapshot", "create", "--branch", "main", "_r19_ckpt_s"]);
    run_json(vol, &["snapshot", "retention", "--keep-last", "0"]);
    let st = run_json(vol, &["stats"]);
    assert_eq!(st["recovery"]["replayed_wal_frames"], 0, "expected 0-WAL clean ckpt");
}

fn seed_vol(dir: &Path, name: &str, no_dedup: bool, blocks: usize, seed: u8) -> (PathBuf, Vec<u8>) {
    let seed_dir = dir.join(format!("seed_{name}"));
    std::fs::create_dir_all(seed_dir.join("meta")).unwrap();
    let big = unique_blocks(seed, blocks);
    std::fs::write(seed_dir.join("weights.bin"), &big).unwrap();
    for i in 0..4 {
        std::fs::write(seed_dir.join("meta").join(format!("cfg_{i}.json")), format!("{{\"i\":{i}}}")).unwrap();
    }
    let vol = dir.join(format!("{name}.rafs"));
    let mut mkfs = vec!["mkfs", "--wal-mb", "16"];
    if no_dedup { mkfs.push("--no-dedup"); }
    run_json(&vol, &mkfs);
    run_json(&vol, &["import-dir", "--branch", "main", "--src", seed_dir.to_str().unwrap(), "--prefix", "/"]);
    run_json(&vol, &["snapshot", "create", "--branch", "main", "--pin", "s_base"]);
    force_clean_ckpt(&vol);
    (vol, big)
}

fn strip_pinned(mut v: Value) -> Value {
    if let Some(m) = v.get_mut("meta").and_then(|x| x.as_object_mut()) {
        m.remove("pinned");
    }
    v
}

fn assert_parity_against_compacted(vol: &Path, dir: &Path, tag: &str, branches: &[&str], snaps: &[&str]) {
    assert_eq!(run_json(vol, &["fsck"])["ok"], true, "{tag}: fsck failed");
    let gt = dir.join(format!("gt_{tag}.rafs"));
    std::fs::copy(vol, &gt).unwrap();
    force_clean_ckpt(&gt);
    for &b in branches {
        assert_eq!(run_json(vol, &["branch", "inspect", b]), run_json(&gt, &["branch", "inspect", b]), "{tag}: branch inspect({b})");
        assert_eq!(run_json(vol, &["quota", "show", b]), run_json(&gt, &["quota", "show", b]), "{tag}: quota({b})");
    }
    for &s in snaps {
        assert_eq!(
            strip_pinned(run_json(vol, &["snapshot", "inspect", s])),
            strip_pinned(run_json(&gt, &["snapshot", "inspect", s])),
            "{tag}: snap inspect({s})"
        );
    }
    let _ = std::fs::remove_file(&gt);
}

#[test]
fn cli_e2e_r19_1_bug06_bug07_and_nodedup_zero_hydration_diff() {
    let dir = mk_tmp_dir("1");
    let (vol, big) = seed_vol(&dir, "nd", true, 768, 0x31);

    // R19-BUG-06: import-dir rejects missing host path & non-dir file
    let missing = dir.join("does_not_exist");
    assert!(!run_raw(&vol, &["import-dir", "--branch", "main", "--src", missing.to_str().unwrap(), "--prefix", "/x"]).status.success());
    let reg = dir.join("not_a_dir.txt");
    std::fs::write(&reg, b"plain").unwrap();
    assert!(!run_raw(&vol, &["import-dir", "--branch", "main", "--src", reg.to_str().unwrap(), "--prefix", "/x"]).status.success());

    // R19-BUG-06: import-dir symlink overwriting existing exclusive file credits quota accurately
    run_json(&vol, &["branch", "fork", "s_base", "ag_imp"]);
    let payload = dir.join("solo.bin");
    std::fs::write(&payload, vec![0xABu8; 8192]).unwrap();
    run_json(&vol, &["write", "--branch", "ag_imp", "--path", "/replace_me", "--offset", "0", "--input-file", payload.to_str().unwrap()]);
    let sym_dir = dir.join("sym_import");
    std::fs::create_dir_all(&sym_dir).unwrap();
    unix_symlink("/meta/cfg_0.json", sym_dir.join("replace_me")).unwrap();
    run_json(&vol, &["import-dir", "--branch", "ag_imp", "--src", sym_dir.to_str().unwrap(), "--prefix", "/"]);
    assert_eq!(run_json(&vol, &["quota", "show", "ag_imp"])["exclusive_cow_bytes"], 0);

    // R19-BUG-07: empty tag key rejected on both fast WAL path and slow path
    assert!(!run_raw(&vol, &["tag", "set", "--branch", "main", "--path", "/meta/cfg_0.json", "--key", "", "--value", "v"]).status.success());
    assert!(!run_raw(&vol, &["tag", "set", "--branch", "ag_imp", "--path", "/meta/cfg_0.json", "--key", "", "--value", "v"]).status.success());

    // --no-dedup zero-hydration diff & checkpoint changed-since (with R18-BUG-06 identical-content blk 0)
    run_json(&vol, &["branch", "fork", "s_base", "ag1"]);
    let ck = run_json(&vol, &["checkpoint", "create", "--branch", "ag1", "--agent", "r19", "--task", "t1", "--step", "1", "--tool", "cli", "--reason", "pre"]);
    let ck_id = ck["id"].as_str().unwrap().to_string();
    let p_same0 = dir.join("same0.bin");
    let p_new3 = dir.join("new3.bin");
    std::fs::write(&p_same0, &big[0..4096]).unwrap();
    std::fs::write(&p_new3, vec![0x99u8; 4096]).unwrap();
    run_json(&vol, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p_same0.to_str().unwrap()]);
    run_json(&vol, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "12288", "--input-file", p_new3.to_str().unwrap()]);

    let d_wal = run_json(&vol, &["diff", "s_base", "ag1"]);
    let w_wal = d_wal["entries"].as_array().unwrap().iter().find(|e| e["path"] == "/weights.bin").unwrap();
    assert_eq!(w_wal["changed_blocks"], serde_json::json!([3]));
    let ck_wal = run_json(&vol, &["checkpoint", "changed-since", "--branch", "ag1", &ck_id]);
    assert_eq!(ck_wal["entries"], d_wal["entries"]);

    // Compact and verify cross-slice --no-dedup diff + changed-since parity
    force_clean_ckpt(&vol);
    assert_eq!(run_json(&vol, &["diff", "s_base", "ag1"])["entries"], d_wal["entries"]);
    assert_eq!(run_json(&vol, &["checkpoint", "changed-since", "--branch", "ag1", &ck_id])["entries"], d_wal["entries"]);
    assert_eq!(run_json(&vol, &["fsck"])["ok"], true);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_e2e_r19_2_ov2ov_tag2_2hop_delete_intermediate_and_nodedup() {
    let dir = mk_tmp_dir("2");
    for (tag, no_dedup) in [("dedup", false), ("nodedup", true)] {
        let (vol, mut big) = seed_vol(&dir, tag, no_dedup, 768, 0x42);
        run_json(&vol, &["branch", "fork", "s_base", "ag1"]);
        let b0 = dir.join(format!("{tag}_b0.bin"));
        let b1 = dir.join(format!("{tag}_b1.bin"));
        let b0v2 = dir.join(format!("{tag}_b0v2.bin"));
        std::fs::write(&b0, vec![0x11u8; 4096]).unwrap();
        std::fs::write(&b1, vec![0x22u8; 4096]).unwrap();
        std::fs::write(&b0v2, vec![0x33u8; 4096]).unwrap();

        run_json(&vol, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", b0.to_str().unwrap()]);
        run_json(&vol, &["clone", "--branch", "ag1", "--src", "/weights.bin", "--dst", "/wc.bin"]);
        let a1 = dir.join(format!("{tag}_1.delta3"));
        let r1 = run_json(&vol, &["export", "--ref", "ag1", "--from", "s_base", "--out", a1.to_str().unwrap()]);
        assert!(r1["archive_bytes"].as_u64().unwrap() < 32 * 1024);
        run_json(&vol, &["import", "--file", a1.to_str().unwrap(), "--name", "s_c"]);
        run_json(&vol, &["import", "--file", a1.to_str().unwrap(), "--name", "b_c", "--as-branch"]);

        run_json(&vol, &["write", "--branch", "b_c", "--path", "/weights.bin", "--offset", "4096", "--input-file", b1.to_str().unwrap()]);
        let a2 = dir.join(format!("{tag}_2.delta3"));
        let r2 = run_json(&vol, &["export", "--ref", "b_c", "--from", "s_c", "--out", a2.to_str().unwrap()]);
        assert!(r2["archive_bytes"].as_u64().unwrap() < 32 * 1024);
        run_json(&vol, &["import", "--file", a2.to_str().unwrap(), "--name", "s_ov"]);
        run_json(&vol, &["import", "--file", a2.to_str().unwrap(), "--name", "b_ov", "--as-branch"]);

        run_json(&vol, &["write", "--branch", "b_ov", "--path", "/weights.bin", "--offset", "0", "--input-file", b0v2.to_str().unwrap()]);
        let a3 = dir.join(format!("{tag}_3.delta3"));
        let r3 = run_json(&vol, &["export", "--ref", "b_ov", "--from", "s_ov", "--out", a3.to_str().unwrap()]);
        assert!(r3["archive_bytes"].as_u64().unwrap() < 32 * 1024);
        run_json(&vol, &["import", "--file", a3.to_str().unwrap(), "--name", "b_ov2", "--as-branch"]);
        run_json(&vol, &["import", "--file", a3.to_str().unwrap(), "--name", "s_ov2"]);

        run_json(&vol, &["snapshot", "delete", "s_c"]);
        run_json(&vol, &["snapshot", "delete", "s_ov"]);

        big[0..4096].fill(0x33);
        big[4096..8192].fill(0x22);
        assert_eq!(read_bytes(&vol, "b_ov2", "/weights.bin"), big);
        assert_eq!(read_bytes(&vol, "s_ov2", "/weights.bin"), big);
        assert_parity_against_compacted(&vol, &dir, &format!("ov2ov_{tag}"), &["main", "ag1", "b_c", "b_ov", "b_ov2"], &["s_base", "s_ov2"]);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_e2e_r19_3_post_clone_full_retention_and_promote_2nd_merge_safety_delete() {
    let dir = mk_tmp_dir("3");
    let (base, _) = seed_vol(&dir, "base", false, 768, 0x53);
    let p1 = dir.join("p1.bin");
    let p2 = dir.join("p2.bin");
    std::fs::write(&p1, vec![0xA1u8; 4096]).unwrap();
    std::fs::write(&p2, vec![0xB2u8; 4096]).unwrap();

    // B7: post-main-clone retention deletes WAL FULL snap s_mc
    let v1 = dir.join("b7.rafs");
    std::fs::copy(&base, &v1).unwrap();
    run_json(&v1, &["clone", "--branch", "main", "--src", "/weights.bin", "--dst", "/mc.bin"]);
    run_json(&v1, &["snapshot", "create", "--branch", "main", "s_mc"]);
    run_json(&v1, &["snapshot", "create", "--branch", "main", "s_keep"]);
    let r_b7 = run_json(&v1, &["snapshot", "retention", "--keep-last", "1"]);
    assert!(r_b7["deleted_snapshots"].as_array().unwrap().iter().any(|x| x == "s_mc"));
    assert_parity_against_compacted(&v1, &dir, "b7", &["main"], &["s_base", "s_keep"]);

    // P2a + P2b: post-clone + merge -> retention delete safety & s_m2
    let v2 = dir.join("p2.rafs");
    std::fs::copy(&base, &v2).unwrap();
    run_json(&v2, &["branch", "fork", "s_base", "ag1"]);
    run_json(&v2, &["clone", "--branch", "ag1", "--src", "/weights.bin", "--dst", "/wc.bin"]);
    run_json(&v2, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1.to_str().unwrap()]);
    let safety2 = run_json(&v2, &["merge", "ag1"])["safety_snapshot"].as_str().unwrap().to_string();
    run_json(&v2, &["snapshot", "create", "--branch", "main", "s_m2"]);
    run_json(&v2, &["branch", "delete", "ag1"]);
    run_json(&v2, &["snapshot", "unpin", &safety2]);
    let r_p2a = run_json(&v2, &["snapshot", "retention", "--keep-last", "1"]);
    assert!(r_p2a["deleted_snapshots"].as_array().unwrap().iter().any(|x| x == safety2.as_str()));
    assert_parity_against_compacted(&v2, &dir, "p2a", &["main"], &["s_base", "s_m2"]);

    // P3b: post-promote delete safety snap
    let v3 = dir.join("p3b.rafs");
    std::fs::copy(&base, &v3).unwrap();
    run_json(&v3, &["branch", "fork", "s_base", "ag1"]);
    run_json(&v3, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1.to_str().unwrap()]);
    let safety3 = run_json(&v3, &["branch", "promote", "ag1"])["safety_snapshot"].as_str().unwrap().to_string();
    run_json(&v3, &["snapshot", "unpin", &safety3]);
    run_json(&v3, &["snapshot", "delete", &safety3]);
    assert_parity_against_compacted(&v3, &dir, "p3b", &["main", "ag1"], &["s_base"]);

    // P4b: 2nd merge + delete BOTH safety snaps
    let v4 = dir.join("p4b.rafs");
    std::fs::copy(&base, &v4).unwrap();
    run_json(&v4, &["branch", "fork", "s_base", "ag1"]);
    run_json(&v4, &["branch", "fork", "s_base", "ag2"]);
    run_json(&v4, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1.to_str().unwrap()]);
    let s4_1 = run_json(&v4, &["merge", "ag1"])["safety_snapshot"].as_str().unwrap().to_string();
    run_json(&v4, &["write", "--branch", "ag2", "--path", "/meta/cfg_1.json", "--offset", "0", "--input-file", p2.to_str().unwrap()]);
    let s4_2 = run_json(&v4, &["merge", "ag2"])["safety_snapshot"].as_str().unwrap().to_string();
    for s in [&s4_1, &s4_2] {
        run_json(&v4, &["snapshot", "unpin", s]);
        run_json(&v4, &["snapshot", "delete", s]);
    }
    assert_parity_against_compacted(&v4, &dir, "p4b", &["main", "ag1", "ag2"], &["s_base"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_e2e_r19_4_compacted_cross_slice_clone_pw_tag2_export_import_and_diff() {
    let dir = mk_tmp_dir("4");
    for (tag, no_dedup) in [("dedup", false), ("nodedup", true)] {
        let (src, big) = seed_vol(&dir, &format!("src_{tag}"), no_dedup, 768, 0x64);
        let dst = dir.join(format!("dst_{tag}.rafs"));
        std::fs::copy(&src, &dst).unwrap();

        let p1 = dir.join(format!("{tag}_p1.bin"));
        let p2 = dir.join(format!("{tag}_p2.bin"));
        std::fs::write(&p1, vec![0x71u8; 4096]).unwrap();
        std::fs::write(&p2, vec![0x72u8; 4096]).unwrap();

        run_json(&src, &["clone", "--branch", "main", "--src", "/weights.bin", "--dst", "/w_clone.bin"]);
        run_json(&src, &["branch", "fork", "s_base", "ag1"]);
        run_json(&src, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", "0", "--input-file", p1.to_str().unwrap()]);
        run_json(&src, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", &(768 * 4096).to_string(), "--input-file", p2.to_str().unwrap()]);
        force_clean_ckpt(&src);

        let arc_c = dir.join(format!("{tag}_clone.delta3"));
        let rc = run_json(&src, &["export", "--ref", "main", "--from", "s_base", "--out", arc_c.to_str().unwrap()]);
        assert_eq!(rc["exported_extents"], 0);
        assert!(rc["archive_bytes"].as_u64().unwrap() < 8192);

        let arc_pw = dir.join(format!("{tag}_pw.delta3"));
        let rpw = run_json(&src, &["export", "--ref", "ag1", "--from", "s_base", "--out", arc_pw.to_str().unwrap()]);
        assert_eq!(rpw["exported_extents"], 2);
        assert!(rpw["archive_bytes"].as_u64().unwrap() < 24 * 1024);

        let d = run_json(&src, &["diff", "s_base", "ag1"]);
        let we = d["entries"].as_array().unwrap().iter().find(|e| e["path"] == "/weights.bin").unwrap();
        assert_eq!(we["changed_blocks"], serde_json::json!([0, 768]));

        run_json(&dst, &["import", "--file", arc_c.to_str().unwrap(), "--name", "b_clone", "--as-branch"]);
        run_json(&dst, &["import", "--file", arc_pw.to_str().unwrap(), "--name", "b_pw", "--as-branch"]);
        assert_eq!(read_bytes(&dst, "b_clone", "/w_clone.bin"), big);
        let mut expected = big.clone();
        expected[0..4096].fill(0x71);
        expected.extend_from_slice(&vec![0x72u8; 4096]);
        assert_eq!(read_bytes(&dst, "b_pw", "/weights.bin"), expected);
        assert_eq!(run_json(&dst, &["fsck"])["ok"], true);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

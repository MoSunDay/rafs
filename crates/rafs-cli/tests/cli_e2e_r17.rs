use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

fn rafs_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rafs")
}

fn mk_tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rafs_cli_e2e_r17_{tag}_{}_{}",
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
    run_json(vol, &["branch", "fork", "s_base", "_r17_ckpt_b"]);
    run_json(vol, &["write", "--branch", "_r17_ckpt_b", "--path", "/_ckpt_tmp", "--text", "__rafs_ckpt_1__"]);
    let fbig = vol.with_extension("ckpt257k.tmp");
    std::fs::write(&fbig, vec![b'Z'; 256 * 1024 + 1]).unwrap();
    run_json(vol, &["write", "--branch", "_r17_ckpt_b", "--path", "/_ckpt_tmp", "--input-file", fbig.to_str().unwrap()]);
    let _ = std::fs::remove_file(&fbig);
    run_json(vol, &["clone", "--branch", "_r17_ckpt_b", "--src", "/_ckpt_tmp", "--dst", "/_ckpt_c"]);
    run_json(vol, &["branch", "delete", "_r17_ckpt_b"]);
    run_json(vol, &["snapshot", "create", "--branch", "main", "_r17_ckpt_s"]);
    run_json(vol, &["snapshot", "retention", "--keep-last", "0"]);
    let st = run_json(vol, &["stats"]);
    assert_eq!(st["recovery"]["replayed_wal_frames"], 0, "expected 0-WAL clean ckpt");
}

fn assert_compacted_parity(vol: &Path, dir: &Path, tag: &str, branches: &[&str], snaps: &[&str]) {
    assert_eq!(run_json(vol, &["fsck"])["ok"], Value::Bool(true));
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

fn seed_large_cli_vol(dir: &Path) -> (PathBuf, Vec<u8>) {
    let seed = dir.join("seed");
    std::fs::create_dir_all(seed.join("meta")).unwrap();
    let big = unique_blocks(0x41, 520);
    std::fs::write(seed.join("weights.bin"), &big).unwrap();
    for i in 0..4 {
        std::fs::write(
            seed.join("meta").join(format!("cfg_{i}.json")),
            format!("{{\"id\":{i},\"tag\":\"seed-{i}\"}}"),
        )
        .unwrap();
    }
    let vol = dir.join("vol.rafs");
    run_json(&vol, &["mkfs", "--wal-mb", "16"]);
    run_json(&vol, &["import-dir", "--branch", "main", "--src", seed.to_str().unwrap(), "--prefix", "/"]);
    run_json(&vol, &["snapshot", "create", "--branch", "main", "--pin", "s_base"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag1"]);
    run_json(&vol, &["branch", "fork", "s_base", "ag2"]);
    force_clean_ckpt(&vol);
    (vol, big)
}

#[test]
fn cli_e2e_r17_1_large_file_wal_on_wal_writes_inspect_quota_and_merge() {
    let dir = mk_tmp_dir("wal_on_wal");
    let (vol, mut exp_ag1) = seed_large_cli_vol(&dir);
    let mut exp_main = exp_ag1.clone();

    run_json(&vol, &["quota", "set", "main", "--max-bytes", "65536"]);
    force_clean_ckpt(&vol);

    let p1 = dir.join("p1.bin");
    let p2 = dir.join("p2.bin");
    let p3 = dir.join("p3.bin");
    let d1 = vec![0x91u8; 4096];
    let d2 = vec![0x92u8; 4096];
    let d3 = vec![0x93u8; 512];
    std::fs::write(&p1, &d1).unwrap();
    std::fs::write(&p2, &d2).unwrap();
    std::fs::write(&p3, &d3).unwrap();

    // 3 consecutive WAL-on-WAL partial writes on ag1
    let o1 = (4096 * 10).to_string();
    let o2 = (4096 * 320).to_string();
    let o3 = (4096 * 10 + 256).to_string();
    run_json(&vol, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", &o1, "--input-file", p1.to_str().unwrap()]);
    run_json(&vol, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", &o2, "--input-file", p2.to_str().unwrap()]);
    run_json(&vol, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", &o3, "--input-file", p3.to_str().unwrap()]);
    exp_ag1[4096 * 10..4096 * 11].copy_from_slice(&d1);
    exp_ag1[4096 * 320..4096 * 321].copy_from_slice(&d2);
    exp_ag1[4096 * 10 + 256..4096 * 10 + 768].copy_from_slice(&d3);
    assert_eq!(read_bytes(&vol, "ag1", "/weights.bin"), exp_ag1);
    assert_compacted_parity(&vol, &dir, "ag1_3pw", &["ag1", "main"], &["s_base"]);

    // 2 consecutive WAL-on-WAL partial writes on main WITH --max-bytes
    run_json(&vol, &["write", "--branch", "main", "--path", "/weights.bin", "--offset", &o1, "--input-file", p1.to_str().unwrap()]);
    run_json(&vol, &["write", "--branch", "main", "--path", "/weights.bin", "--offset", &o2, "--input-file", p2.to_str().unwrap()]);
    exp_main[4096 * 10..4096 * 11].copy_from_slice(&d1);
    exp_main[4096 * 320..4096 * 321].copy_from_slice(&d2);
    assert_eq!(read_bytes(&vol, "main", "/weights.bin"), exp_main);
    assert_compacted_parity(&vol, &dir, "main_2pw", &["ag1", "main"], &["s_base"]);

    // Merge ag1 into ag2 -> inspect ag2
    run_json(&vol, &["merge", "ag1", "--into", "ag2"]);
    assert_eq!(read_bytes(&vol, "ag2", "/weights.bin"), exp_ag1);
    assert_compacted_parity(&vol, &dir, "ag2_m", &["ag1", "ag2", "main"], &["s_base"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_e2e_r17_2_delta3_tag2_block_patch_export_import_and_tamper_guard() {
    let dir = mk_tmp_dir("delta3_tag2");
    let (vol_src, mut expected) = seed_large_cli_vol(&dir);
    let vol_dst = dir.join("dst.rafs");
    std::fs::copy(&vol_src, &vol_dst).unwrap();

    let p1 = dir.join("p1.bin");
    let d1 = vec![0xA7u8; 4096];
    std::fs::write(&p1, &d1).unwrap();
    let off = (4096 * 250).to_string();
    run_json(&vol_src, &["write", "--branch", "ag1", "--path", "/weights.bin", "--offset", &off, "--input-file", p1.to_str().unwrap()]);
    expected[4096 * 250..4096 * 251].copy_from_slice(&d1);

    let arc = dir.join("patch.delta3");
    let erep = run_json(&vol_src, &["export", "--ref", "ag1", "--from", "s_base", "--out", arc.to_str().unwrap()]);
    assert_eq!(erep["exported_extents"], 1);
    let arc_sz = std::fs::metadata(&arc).unwrap().len();
    assert!(arc_sz < 10_000, "expected compact Tag 2 archive < 10 KiB, got {arc_sz}B");

    // Import as branch AND as snapshot
    let ib = run_json(&vol_dst, &["import", "--file", arc.to_str().unwrap(), "--name", "imp_br", "--as-branch"]);
    assert_eq!(ib["imported_extents"], 1);
    assert_eq!(read_bytes(&vol_dst, "imp_br", "/weights.bin"), expected);
    assert_compacted_parity(&vol_dst, &dir, "imp_br", &["imp_br", "main"], &["s_base"]);

    let is = run_json(&vol_dst, &["import", "--file", arc.to_str().unwrap(), "--name", "imp_sn"]);
    assert_eq!(is["as_branch"], Value::Bool(false));
    assert_eq!(read_bytes(&vol_dst, "imp_sn", "/weights.bin"), expected);
    assert_compacted_parity(&vol_dst, &dir, "imp_sn", &["imp_br", "main"], &["s_base", "imp_sn"]);

    // Tamper 1 byte -> must fail non-zero
    let bad = dir.join("bad.delta3");
    let mut raw = std::fs::read(&arc).unwrap();
    let idx = raw.len() - 8;
    raw[idx] ^= 0x55;
    std::fs::write(&bad, &raw).unwrap();
    let out = run_raw(&vol_dst, &["import", "--file", bad.to_str().unwrap(), "--name", "bad_br", "--as-branch"]);
    assert!(!out.status.success(), "tampered Tag 2 archive must be rejected");
    assert_eq!(run_json(&vol_dst, &["fsck"])["ok"], Value::Bool(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_e2e_r17_3_safety_snap_full_ag2_and_main_overwrite_retention_parity() {
    let dir = mk_tmp_dir("full_cancel");
    let (vol, _) = seed_large_cli_vol(&dir);

    let f1 = dir.join("f1.bin");
    std::fs::write(&f1, vec![0x66u8; 4096]).unwrap();
    run_json(&vol, &["write", "--branch", "ag1", "--path", "/new.bin", "--input-file", f1.to_str().unwrap()]);
    run_json(&vol, &["snapshot", "create", "--branch", "ag1", "s_ag1_tmp"]);
    run_json(&vol, &["merge", "ag1", "--into", "ag2"]);
    run_json(&vol, &["branch", "delete", "ag2"]);
    assert_compacted_parity(&vol, &dir, "del_ag2", &["main", "ag1"], &["s_base"]);

    let sm = run_json(&vol, &["merge", "ag1"]);
    let sm_name = sm["safety_snapshot"].as_str().unwrap().to_string();
    run_json(&vol, &["snapshot", "unpin", &sm_name]);
    let ret = run_json(&vol, &["snapshot", "retention", "--keep-last", "0"]);
    let dels = ret["deleted_snapshots"].as_array().unwrap();
    assert!(dels.iter().any(|v| v.as_str() == Some(sm_name.as_str())));
    assert!(dels.iter().any(|v| v.as_str() == Some("s_ag1_tmp")));
    assert_compacted_parity(&vol, &dir, "del_sm", &["main", "ag1"], &["s_base"]);

    // Main overwrites pre-ckpt /meta/cfg_1.json -> snapshot -> retention deletes it -> exact exclusive_bytes on both s_base and main!
    let vol2 = dir.join("vol2.rafs");
    std::fs::copy(&vol, &vol2).unwrap();
    force_clean_ckpt(&vol2);
    let ow = dir.join("ow.json");
    std::fs::write(&ow, "{\"id\":1,\"tag\":\"overwritten-r17\"}").unwrap();
    run_json(&vol2, &["write", "--branch", "main", "--path", "/meta/cfg_1.json", "--input-file", ow.to_str().unwrap()]);
    run_json(&vol2, &["snapshot", "create", "--branch", "main", "s_after_ow"]);
    let ret2 = run_json(&vol2, &["snapshot", "retention", "--keep-last", "0"]);
    assert!(ret2["deleted_snapshots"].as_array().unwrap().iter().any(|v| v.as_str() == Some("s_after_ow")));
    let sb = run_json(&vol2, &["snapshot", "inspect", "s_base"]);
    let bm = run_json(&vol2, &["branch", "inspect", "main"]);
    assert!(sb["exclusive_bytes"].as_u64().unwrap() > 0);
    assert!(bm["exclusive_cow_bytes"].as_u64().unwrap() > 0);
    assert_compacted_parity(&vol2, &dir, "ow_del", &["main", "ag1"], &["s_base"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_e2e_r17_4_bugfix_overflow_and_import_dir_overwrite_quota_cli() {
    let dir = mk_tmp_dir("bugfixes");
    let (vol, _) = seed_large_cli_vol(&dir);

    // R17-BUG-04: CLI write at i64::MAX offset rejected cleanly without corrupting volume
    let tiny = dir.join("tiny.bin");
    std::fs::write(&tiny, b"abcd").unwrap();
    let max_off = (i64::MAX as u64).to_string();
    let ovf_out = run_raw(&vol, &["write", "--branch", "ag1", "--path", "/ovf.bin", "--offset", &max_off, "--input-file", tiny.to_str().unwrap()]);
    assert!(!ovf_out.status.success(), "i64::MAX offset write must fail");

    // R17-BUG-05: import-dir overwrite on --max-bytes branch credits freed solo bytes
    run_json(&vol, &["quota", "set", "ag1", "--max-bytes", "8192"]);
    force_clean_ckpt(&vol);
    let mut init_8k = vec![0x31u8; 8192];
    init_8k[4096] = 0x32;
    let f8 = dir.join("init8k.bin");
    std::fs::write(&f8, &init_8k).unwrap();
    run_json(&vol, &["write", "--branch", "ag1", "--path", "/solo.bin", "--input-file", f8.to_str().unwrap()]);

    let imp_dir = dir.join("imp_ow");
    std::fs::create_dir_all(&imp_dir).unwrap();
    let new_4k = vec![0x44u8; 4096];
    std::fs::write(imp_dir.join("solo.bin"), &new_4k).unwrap();
    run_json(&vol, &["import-dir", "--branch", "ag1", "--src", imp_dir.to_str().unwrap(), "--prefix", "/"]);
    assert_eq!(read_bytes(&vol, "ag1", "/solo.bin"), new_4k);
    let bi = run_json(&vol, &["branch", "inspect", "ag1"]);
    assert_eq!(bi["exclusive_cow_bytes"], 4096);
    assert_compacted_parity(&vol, &dir, "imp_ow_q", &["ag1", "main"], &["s_base"]);
    let _ = std::fs::remove_dir_all(&dir);
}

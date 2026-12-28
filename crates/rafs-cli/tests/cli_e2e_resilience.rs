use rafs_core::{compute_sha256, EXTENT_HEADER_SIZE};
use rafs_engine::{open_volume_image_readonly, NodeKind};
use rafs_storage::{open_storage_rw_header, scan_wal_records, write_all_at};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::process::Command;
use tempfile::tempdir;

fn rafs(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rafs")).args(args).output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn rafs_ok(args: &[&str]) -> String {
    let (code, out, err) = rafs(args);
    assert_eq!(code, 0, "cmd {args:?} failed (code={code})\nstdout: {out}\nstderr: {err}");
    out
}

fn rafs_json(args: &[&str]) -> Value {
    let out = rafs_ok(args);
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad json for {args:?}: {e}\nraw: {out}"))
}

#[test]
fn cli_e2e_bitrot_scrub_degraded_ro_fsck_and_salvage() {
    let dir = tempdir().unwrap();
    let vol = dir.path().join("bitrot.rafs");
    let v = vol.to_str().unwrap();

    rafs_ok(&["--volume", v, "mkfs"]);
    let bseed = dir.path().join("bseed");
    fs::create_dir_all(&bseed).unwrap();
    fs::write(bseed.join("healthy.txt"), "intact-file-payload").unwrap();
    fs::write(bseed.join("victim.txt"), "corrupt-me-payload-12345").unwrap();
    rafs_ok(&["--volume", v, "import-dir", "--branch", "main", "--src", bseed.to_str().unwrap(), "--prefix", "/"]);
    // Persist full RBIN3 checkpoint so /healthy.txt & /victim.txt are checkpointed extents,
    // then add /wal_healthy.txt in uncheckpointed WAL to also test R12-BUG-12 salvage!
    {
        let (mut store, state, _) = rafs_engine::open_volume_image(&vol).unwrap();
        rafs_engine::persist_full_checkpoint(&mut store, &state).unwrap();
    }
    rafs_ok(&["--volume", v, "write", "--branch", "main", "--path", "/wal_healthy.txt", "--text", "uncheckpointed-wal-intact"]);

    // Healthy scrub & fsck exit 0
    let (sc_ok, sc_out, _) = rafs(&["--volume", v, "--json", "scrub"]);
    assert_eq!(sc_ok, 0, "clean scrub failed: {sc_out}");
    assert_eq!(rafs_json(&["--volume", v, "--json", "fsck"])["ok"], true);

    // Flip 1 byte in /victim.txt extent payload on disk
    let (store, state, _) = open_volume_image_readonly(&vol).unwrap();
    let victim_node = rafs_engine::lookup_node(&state.branches["main"].tree, "/victim.txt").unwrap();
    let eid = match &victim_node.kind {
        NodeKind::File { blocks, .. } => blocks.values().next().unwrap().extent_id,
        _ => panic!("expected file"),
    };
    let rec = &store.extents[&eid];
    let flip_pos = rec.offset + EXTENT_HEADER_SIZE as u64 + 2;
    drop(store);

    let mut f = OpenOptions::new().read(true).write(true).open(&vol).unwrap();
    let mut b = [0u8; 1];
    f.seek(SeekFrom::Start(flip_pos)).unwrap();
    f.read_exact(&mut b).unwrap();
    b[0] ^= 0xFF;
    f.seek(SeekFrom::Start(flip_pos)).unwrap();
    f.write_all(&b).unwrap();
    f.sync_all().unwrap();
    drop(f);

    // scrub MUST exit 1, detect corruption, and transition volume to DegradedReadOnly
    let (sc_code, sc_json_s, _) = rafs(&["--volume", v, "--json", "scrub"]);
    assert_eq!(sc_code, 1, "scrub must exit 1 on bitrot: {sc_json_s}");
    let sc_j: Value = serde_json::from_str(&sc_json_s).unwrap();
    assert!(!sc_j["corrupted"].as_array().unwrap().is_empty());

    // Subsequent write MUST be rejected (DegradedReadOnly)
    let (w_code, _, w_err) = rafs(&["--volume", v, "write", "--branch", "main", "--path", "/blocked.txt", "--text", "nope"]);
    assert_ne!(w_code, 0, "write must fail in DegradedReadOnly");
    assert!(w_err.to_lowercase().contains("degraded") || w_err.to_lowercase().contains("read-only"), "got: {w_err}");

    // fsck MUST exit 1 and report ok=false
    let (fk_code, fk_out, _) = rafs(&["--volume", v, "--json", "fsck"]);
    assert_eq!(fk_code, 1, "fsck must exit 1 on bitrot: {fk_out}");
    let fk_j: Value = serde_json::from_str(&fk_out).unwrap();
    assert_eq!(fk_j["ok"], false);

    // salvage MUST recover /healthy.txt byte-for-byte and skip /victim.txt!
    let salv_dir = dir.path().join("salvaged");
    let salv_j = rafs_json(&[
        "--volume", v, "--json", "salvage", "--ref", "main", "--out", salv_dir.to_str().unwrap(),
    ]);
    assert_eq!(salv_j["salvaged_files"].as_array().unwrap().len(), 2);
    assert!(!salv_j["skipped_corrupted"].as_array().unwrap().is_empty());
    assert_eq!(fs::read_to_string(salv_dir.join("healthy.txt")).unwrap(), "intact-file-payload");
    assert_eq!(fs::read_to_string(salv_dir.join("wal_healthy.txt")).unwrap(), "uncheckpointed-wal-intact");
    assert!(!salv_dir.join("victim.txt").exists());
}

#[test]
fn cli_e2e_torn_wal_readonly_fsck_and_epoch_seal_recovery() {
    let dir = tempdir().unwrap();
    let vol = dir.path().join("torn_wal.rafs");
    let v = vol.to_str().unwrap();

    rafs_ok(&["--volume", v, "mkfs"]);
    rafs_ok(&["--volume", v, "write", "--branch", "main", "--path", "/before.txt", "--text", "committed-before-crash"]);

    // Inject torn WAL tail directly at valid_end_offset
    {
        let (file, sb) = open_storage_rw_header(&vol).unwrap();
        let scan = scan_wal_records(&file, &sb).unwrap();
        write_all_at(&file, scan.valid_end_offset, b"RWAL\x00\xFF\xDE\xADtorn_tail").unwrap();
        file.sync_all().unwrap();
    }

    // fsck MUST be strictly read-only (volume bytes SHA-256 unchanged!) and report bad_wal_tail_detected
    let sha_before = compute_sha256(&fs::read(&vol).unwrap());
    let (_, fk1_out, _) = rafs(&["--volume", v, "--json", "fsck"]);
    let fk1_j: Value = serde_json::from_str(&fk1_out).unwrap();
    assert_eq!(fk1_j["bad_wal_tail_detected"], true, "expected bad_wal_tail_detected: {fk1_out}");
    let sha_after = compute_sha256(&fs::read(&vol).unwrap());
    assert_eq!(sha_before, sha_after, "CLI fsck MUST NOT mutate disk image on torn WAL!");

    // RW CLI operation heals & seals WAL to epoch P+1 -> fsck returns exit code 0 (ok=true)
    rafs_ok(&["--volume", v, "write", "--branch", "main", "--path", "/after.txt", "--text", "healed-epoch"]);
    let (fk2_code, fk2_out, _) = rafs(&["--volume", v, "--json", "fsck"]);
    assert_eq!(fk2_code, 0, "post-heal fsck failed: {fk2_out}");
    let fk2_j: Value = serde_json::from_str(&fk2_out).unwrap();
    assert_eq!(fk2_j["ok"], true);
    assert_eq!(fk2_j["bad_wal_tail_detected"], false);
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "main", "--path", "/before.txt"]), "committed-before-crash");
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "main", "--path", "/after.txt"]), "healed-epoch");
}

#[test]
fn cli_e2e_multihop_transfer_dedup_nodedup_and_tamper_rejection() {
    let dir = tempdir().unwrap();
    let src_vol = dir.path().join("src.rafs");
    let dst_dedup = dir.path().join("dst_dedup.rafs");
    let dst_nodedup = dir.path().join("dst_nodedup.rafs");
    let sv = src_vol.to_str().unwrap();
    let dd = dst_dedup.to_str().unwrap();
    let dn = dst_nodedup.to_str().unwrap();

    // Seed source volume with 2 hops: base -> hop1 -> hop2
    rafs_ok(&["--volume", sv, "mkfs"]);
    rafs_ok(&["--volume", sv, "write", "--branch", "main", "--path", "/a.txt", "--text", "base-a"]);
    rafs_ok(&["--volume", sv, "write", "--branch", "main", "--path", "/b.txt", "--text", "base-b"]);
    rafs_ok(&["--volume", sv, "snapshot", "create", "s0", "--branch", "main"]);
    rafs_ok(&["--volume", sv, "write", "--branch", "main", "--path", "/b.txt", "--text", "hop1-b"]);
    rafs_ok(&["--volume", sv, "write", "--branch", "main", "--path", "/c.txt", "--text", "hop1-c"]);
    rafs_ok(&["--volume", sv, "snapshot", "create", "s1", "--branch", "main"]);
    rafs_ok(&["--volume", sv, "branch", "fork", "s1", "feat"]);
    rafs_ok(&["--volume", sv, "write", "--branch", "feat", "--path", "/d.txt", "--text", "hop2-feat-d"]);

    let a0 = dir.path().join("s0.rfsdelta");
    let a1 = dir.path().join("s0_to_s1.rfsdelta");
    let a2 = dir.path().join("s1_to_feat.rfsdelta");
    rafs_ok(&["--volume", sv, "export", "--ref", "s0", "--out", a0.to_str().unwrap()]);
    rafs_ok(&["--volume", sv, "export", "--ref", "s1", "--from", "s0", "--out", a1.to_str().unwrap()]);
    rafs_ok(&["--volume", sv, "export", "--ref", "feat", "--from", "s1", "--out", a2.to_str().unwrap()]);

    // Replay multi-hop chain onto BOTH --dedup and --no-dedup destination volumes!
    for (dst, mk_args) in [
        (dd, vec!["--volume", dd, "mkfs"]),
        (dn, vec!["--volume", dn, "mkfs", "--no-dedup"]),
    ] {
        rafs_ok(&mk_args);
        // Broken chain (importing a1 before a0) MUST fail
        let (bc_code, _, _) = rafs(&["--volume", dst, "import", "--file", a1.to_str().unwrap(), "--name", "s1"]);
        assert_ne!(bc_code, 0, "broken incremental chain must be rejected");

        rafs_ok(&["--volume", dst, "import", "--file", a0.to_str().unwrap(), "--name", "s0"]);
        rafs_ok(&["--volume", dst, "import", "--file", a1.to_str().unwrap(), "--name", "s1"]);
        rafs_ok(&["--volume", dst, "import", "--file", a2.to_str().unwrap(), "--name", "feat_br", "--as-branch"]);

        assert_eq!(rafs_ok(&["--volume", dst, "read", "--ref", "feat_br", "--path", "/a.txt"]), "base-a");
        assert_eq!(rafs_ok(&["--volume", dst, "read", "--ref", "feat_br", "--path", "/b.txt"]), "hop1-b");
        assert_eq!(rafs_ok(&["--volume", dst, "read", "--ref", "feat_br", "--path", "/c.txt"]), "hop1-c");
        assert_eq!(rafs_ok(&["--volume", dst, "read", "--ref", "feat_br", "--path", "/d.txt"]), "hop2-feat-d");
        assert_eq!(rafs_json(&["--volume", dst, "--json", "fsck"])["ok"], true);
    }

    // Tampered archive byte-flip MUST be rejected!
    let tampered = dir.path().join("tampered.rfsdelta");
    let mut bytes = fs::read(&a1).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x5A;
    fs::write(&tampered, &bytes).unwrap();
    let (t_code, _, _) = rafs(&["--volume", dd, "import", "--file", tampered.to_str().unwrap(), "--name", "bad_s1"]);
    assert_ne!(t_code, 0, "tampered delta archive must be rejected");
    assert_eq!(rafs_json(&["--volume", dd, "--json", "fsck"])["ok"], true);
}

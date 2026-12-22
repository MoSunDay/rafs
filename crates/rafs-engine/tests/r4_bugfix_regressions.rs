use rafs_core::{error_to_errno, GuardRule, GuardScope, MergeStrategy, QuotaPolicy};
use rafs_engine::{
    add_guardrail, create_snapshot, create_step_checkpoint, create_volume_handle, fork_branch,
    merge_branches, promote_branch, reset_branch, restore_step_checkpoint, run_fsck_image,
    vol_chmod, vol_import_host_dir, vol_mkdir, vol_read_file, vol_stat, vol_write_file,
    BranchForkOpts, CheckpointRequest, SnapshotCreateOpts, VolumeInner,
};
use tempfile::tempdir;

#[test]
fn r4_bug01_intermediate_branch_merge_lca_preserves_ancestry_and_dir_type_metadata_changes() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r4_lca_merge.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    // Base on main
    vol_write_file(&vol, "main", "/base.txt", 0, b"v0", true, None).unwrap();
    vol_mkdir(&vol, "main", "/cfg", 0o755, true, None).unwrap();
    vol_write_file(&vol, "main", "/morph", 0, b"was-file", true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "snap1", SnapshotCreateOpts::default()).unwrap();
        fork_branch(store, state, "snap1", "br-a", BranchForkOpts::default()).unwrap();
    }

    // br-a adds /from_a.txt and creates snap2, then br-b forks from snap2 and adds /from_b.txt
    vol_write_file(&vol, "br-a", "/from_a.txt", 0, b"alpha", true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "br-a", "snap2", SnapshotCreateOpts::default()).unwrap();
        fork_branch(store, state, "snap2", "br-b", BranchForkOpts::default()).unwrap();
    }
    vol_write_file(&vol, "br-b", "/from_b.txt", 0, b"beta", true, None).unwrap();
    // Directory MetadataChanged on /cfg (0o755 -> 0o700)
    vol_chmod(&vol, "br-b", "/cfg", 0o700, None).unwrap();
    // Directory TypeChanged: replace file /morph with directory /morph/child.txt
    rafs_engine::vol_unlink(&vol, "br-b", "/morph", None).unwrap();
    vol_mkdir(&vol, "br-b", "/morph", 0o750, false, None).unwrap();
    vol_write_file(&vol, "br-b", "/morph/child.txt", 0, b"inside-dir", true, None).unwrap();

    // Merge br-b directly into main: LCA MUST be snap1 (NOT snap2!), so BOTH /from_a.txt & /from_b.txt merge cleanly!
    let rep = {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        merge_branches(store, state, "br-b", "main", MergeStrategy::Theirs, None).unwrap()
    };
    assert!(rep.committed, "merge must commit cleanly: {:?}", rep);
    assert_eq!(rep.lca_snapshot_seq, 1, "LCA must be snap1 (seq=1), not snap2!");
    assert_eq!(vol_read_file(&vol, "main", "/from_a.txt").unwrap(), b"alpha");
    assert_eq!(vol_read_file(&vol, "main", "/from_b.txt").unwrap(), b"beta");
    assert_eq!(vol_stat(&vol, "main", "/cfg").unwrap().mode, 0o700);
    assert_eq!(vol_read_file(&vol, "main", "/morph/child.txt").unwrap(), b"inside-dir");
    assert_eq!(vol_stat(&vol, "main", "/morph").unwrap().mode, 0o750);

    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r4_bug01_promote_and_r4_bug04_import_dir_enforce_guardrails_and_quota() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r4_guard_quota.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_mkdir(&vol, "main", "/eval", 0o755, true, None).unwrap();
    vol_write_file(&vol, "main", "/eval/gold.txt", 0, b"immutable", true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "base", SnapshotCreateOpts::default()).unwrap();
        fork_branch(store, state, "base", "sneaky", BranchForkOpts::default()).unwrap();
        fork_branch(
            store,
            state,
            "base",
            "capped",
            BranchForkOpts {
                quota: QuotaPolicy {
                    max_exclusive_bytes: Some(4096),
                    max_inodes: Some(5),
                },
                ..Default::default()
            },
        )
        .unwrap();
        // Add branch-scoped guardrail ONLY on main (so sneaky can edit /eval/gold.txt, then try promote -> main)
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "protect-main-eval".into(),
                pattern: "/eval/**".into(),
                scope: GuardScope::Branch("main".into()),
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }

    vol_write_file(&vol, "sneaky", "/eval/gold.txt", 0, b"tampered", false, None).unwrap();
    let promo_err = {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        promote_branch(store, state, "sneaky", "main", None).unwrap_err()
    };
    assert_eq!(error_to_errno(&promo_err), libc::EROFS, "promote must enforce target branch guardrails");
    assert_eq!(vol_read_file(&vol, "main", "/eval/gold.txt").unwrap(), b"immutable");

    // R4-BUG-04: import-dir onto guarded /eval MUST fail with EROFS without mutating main
    let host_evil = dir.path().join("host_evil");
    std::fs::create_dir_all(host_evil.join("eval")).unwrap();
    std::fs::write(host_evil.join("eval/gold.txt"), b"evil").unwrap();
    let imp_guard_err = vol_import_host_dir(&vol, "main", &host_evil, "/").unwrap_err();
    assert_eq!(error_to_errno(&imp_guard_err), libc::EROFS);
    assert_eq!(vol_read_file(&vol, "main", "/eval/gold.txt").unwrap(), b"immutable");

    // R4-BUG-04: import-dir onto capped branch exceeding 4 KiB exclusive quota MUST fail with EDQUOT
    let host_big = dir.path().join("host_big");
    std::fs::create_dir_all(&host_big).unwrap();
    let unique_16k: Vec<u8> = (0..16384usize).map(|i| ((i.wrapping_mul(31) ^ (i >> 12)) & 0xFF) as u8).collect();
    std::fs::write(host_big.join("big.bin"), &unique_16k).unwrap();
    let imp_quota_err = vol_import_host_dir(&vol, "capped", &host_big, "/").unwrap_err();
    assert_eq!(error_to_errno(&imp_quota_err), libc::EDQUOT);
    assert!(vol_read_file(&vol, "capped", "/big.bin").is_err());

    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r4_bug05_reset_bumps_content_seq_and_restore_checkpoint_persists_once() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r4_bug05.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_write_file(&vol, "main", "/a.txt", 0, b"v1", true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "base", SnapshotCreateOpts::default()).unwrap();
        fork_branch(store, state, "base", "ag", BranchForkOpts::default()).unwrap();
    }
    vol_write_file(&vol, "ag", "/a.txt", 0, b"v2", false, None).unwrap();
    let ck = {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_step_checkpoint(
            store,
            state,
            CheckpointRequest {
                branch: "ag".into(),
                agent_id: "a1".into(),
                task_id: "t1".into(),
                step: 1,
                tool_name: "edit".into(),
                reason: "snap".into(),
                pinned: false,
            },
        )
        .unwrap()
    };
    vol_write_file(&vol, "ag", "/a.txt", 0, b"v3-bad", false, None).unwrap();

    // restore_step_checkpoint must persist in a single atomic commit (1 WAL frame, 0 full checkpoints!)
    let gen_before = vol.read().store.superblock.generation;
    let seq_before = vol.read().store.superblock.commit_seq;
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        restore_step_checkpoint(store, state, &ck.id, Some("a1".into())).unwrap();
    }
    let gen_after = vol.read().store.superblock.generation;
    let seq_after = vol.read().store.superblock.commit_seq;
    assert!(gen_after <= gen_before + 1, "restore_step_checkpoint must not double-checkpoint");
    assert_eq!(seq_after, seq_before + 1, "restore_step_checkpoint must persist in exactly 1 commit");
    assert_eq!(vol_read_file(&vol, "ag", "/a.txt").unwrap(), b"v2");

    // reset_branch must bump content_seq
    let cseq_before = vol.read().state.content_seq;
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        reset_branch(store, state, "ag").unwrap();
    }
    assert!(vol.read().state.content_seq > cseq_before, "reset_branch must bump content_seq");

    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r4_bug02_zero_byte_write_and_r4_bug03_hardlink_nlink_sync() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r4_bug02_03.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    // R4-BUG-02: 0-byte pwrite at high offset MUST NOT extend file size!
    vol_write_file(&vol, "main", "/zero.bin", 0, b"abc", true, None).unwrap();
    let sum = vol_write_file(&vol, "main", "/zero.bin", 99_999, b"", false, None).unwrap();
    assert_eq!(sum.new_size, 3, "0-byte write must preserve file size");
    assert_eq!(vol_stat(&vol, "main", "/zero.bin").unwrap().size, 3);

    // R4-BUG-03: 3-way hardlink nlink increments ALL siblings to 3, and unlink decrements surviving siblings to 2 -> 1!
    rafs_engine::vol_hardlink(&vol, "main", "/zero.bin", "/hl1.bin", None).unwrap();
    rafs_engine::vol_hardlink(&vol, "main", "/zero.bin", "/hl2.bin", None).unwrap();
    assert_eq!(vol_stat(&vol, "main", "/zero.bin").unwrap().nlink, 3);
    assert_eq!(vol_stat(&vol, "main", "/hl1.bin").unwrap().nlink, 3);
    assert_eq!(vol_stat(&vol, "main", "/hl2.bin").unwrap().nlink, 3);

    rafs_engine::vol_unlink(&vol, "main", "/zero.bin", None).unwrap();
    assert_eq!(vol_stat(&vol, "main", "/hl1.bin").unwrap().nlink, 2);
    assert_eq!(vol_stat(&vol, "main", "/hl2.bin").unwrap().nlink, 2);

    // Reopen from disk to confirm nlink persisted cleanly!
    drop(vol);
    let (vol2, _) = rafs_engine::open_volume_handle(&img).unwrap();
    assert_eq!(vol_stat(&vol2, "main", "/hl1.bin").unwrap().nlink, 2);
    assert_eq!(vol_stat(&vol2, "main", "/hl2.bin").unwrap().nlink, 2);
    rafs_engine::vol_unlink(&vol2, "main", "/hl1.bin", None).unwrap();
    assert_eq!(vol_stat(&vol2, "main", "/hl2.bin").unwrap().nlink, 1);
    drop(vol2);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r4_13_2_rwal2_delta_wal_chunked_merkle_json_compat_and_reordered_tail_rejection() {
    use rafs_engine::{
        decode_wal_mutation, encode_wal_mutation, open_volume_handle, vol_fork_branch,
        vol_read_file, BranchForkOpts, NodeKind, WalMutation, RWAL2_MAGIC,
    };
    use std::io::{Seek, SeekFrom, Write};

    let tmp = tempfile::tempdir().unwrap();
    let img = tmp.path().join("rwal2.rafs");
    let h = create_volume_handle(&img, None, false).unwrap();

    // 1. Streaming 200 x 4 KiB writes + 256 KiB aligned write + partial overwrite (no checkpoint!)
    let mut expected = vec![0u8; 200 * 4096 + 256 * 1024];
    for i in 0..200usize {
        let mut blk = vec![((i * 17 + 3) & 0xFF) as u8; 4096];
        blk[0..4].copy_from_slice(&(i as u32).to_le_bytes());
        expected[i * 4096..(i + 1) * 4096].copy_from_slice(&blk);
        vol_write_file(&h, "main", "/stream.bin", (i * 4096) as u64, &blk, true, None).unwrap();
    }
    let big_off = 200 * 4096;
    let mut big = vec![0x5Au8; 256 * 1024];
    for i in 0..64usize {
        big[i * 4096..i * 4096 + 4].copy_from_slice(&((1000 + i) as u32).to_le_bytes());
    }
    expected[big_off..big_off + big.len()].copy_from_slice(&big);
    vol_write_file(&h, "main", "/stream.bin", big_off as u64, &big, false, None).unwrap();

    // Partial mid-block overwrite
    let patch = b"PATCHED-RWAL2-MIDBLOCK";
    expected[4096 + 137..4096 + 137 + patch.len()].copy_from_slice(patch);
    vol_write_file(&h, "main", "/stream.bin", 4096 + 137, patch, false, None).unwrap();

    // Verify incremental chunked Merkle content_hash matches fresh full computation bit-for-bit!
    {
        let g = h.read();
        let node = rafs_engine::lookup_node(&g.state.branches["main"].tree, "/stream.bin").unwrap();
        let NodeKind::File { size, blocks, content_hash } = &node.kind else { panic!() };
        assert_eq!(*size, expected.len() as u64);
        assert_eq!(blocks.len(), 264);
        assert_eq!(content_hash, &rafs_engine::tree::compute_file_content_hash(*size, blocks));
    }

    // Verify overlay branch write also survives RWAL2 delta replay!
    vol_fork_branch(&h, "main", "agent-w", BranchForkOpts::default()).unwrap();
    vol_write_file(&h, "agent-w", "/stream.bin", 0, b"AGENT_OV", false, None).unwrap();

    // Verify WAL uses compact RWAL2 frames (< 800 B for a 1-block write to a 264-block file!)
    let last_ext_off = {
        let g = h.read();
        let mut disk_sb = g.store.superblock.clone();
        disk_sb.commit_seq = 0;
        let scan = rafs_storage::scan_wal_records(&g.store.file, &disk_sb).unwrap();
        assert!(!scan.records.is_empty());
        let last_rec = scan.records.last().unwrap();
        assert!(last_rec.payload.starts_with(RWAL2_MAGIC));
        assert!(last_rec.payload.len() < 800, "expected compact RWAL2 frame, got {}", last_rec.payload.len());
        // Legacy JSON WAL compatibility check
        let decoded = decode_wal_mutation(&last_rec.payload).unwrap();
        let json_bytes = serde_json::to_vec(&decoded).unwrap();
        let from_json = decode_wal_mutation(&json_bytes).unwrap();
        let reencoded = encode_wal_mutation(&from_json).unwrap();
        assert_eq!(reencoded, last_rec.payload);
        match decoded {
            WalMutation::WriteFileBlocks { storage_delta: Some(d), .. } => {
                d.upserted_extents.last().unwrap().offset
            }
            other => panic!("expected WriteFileBlocks, got {other:?}"),
        }
    };
    drop(h);

    // 2. Reopen without checkpoint -> full RWAL2 replay -> byte-exact + fsck clean!
    let (h2, rep2) = open_volume_handle(&img).unwrap();
    assert!(!rep2.bad_tail_detected);
    assert_eq!(vol_read_file(&h2, "main", "/stream.bin").unwrap(), expected);
    let ag = vol_read_file(&h2, "agent-w", "/stream.bin").unwrap();
    assert_eq!(&ag[..8], b"AGENT_OV");
    assert_eq!(&ag[8..], &expected[8..]);
    drop(h2);
    assert!(run_fsck_image(&img).unwrap().ok);

    // 3. Simulate crash-reordered uncommitted extent on final WriteFileBlocks frame -> rejected as torn tail!
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(&img).unwrap();
    f.seek(SeekFrom::Start(last_ext_off + 64)).unwrap();
    f.write_all(&[0xFF; 16]).unwrap();
    f.sync_all().unwrap();
    drop(f);

    let (h3, rep3) = open_volume_handle(&img).unwrap();
    assert!(rep3.bad_tail_detected, "reordered uncommitted WriteFileBlocks extent must trigger bad_tail_detected");
    assert_eq!(vol_read_file(&h3, "main", "/stream.bin").unwrap(), expected);
    drop(h3);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r4_bug09_no_dedup_identical_files_keep_distinct_extents_and_inodes_across_rbin3() {
    use rafs_engine::{open_volume_handle, vol_sync_checkpoint, NodeKind};
    use std::collections::BTreeSet;
    let tmp = tempfile::tempdir().unwrap();
    let img = tmp.path().join("r4_bug09.rafs");
    let h = create_volume_handle(&img, None, false).unwrap();
    for i in 0..20usize {
        vol_write_file(&h, "main", &format!("/dup_{i:02}.bin"), 0, b"IDENTICAL-64B-PAYLOAD", true, None).unwrap();
    }
    vol_sync_checkpoint(&h).unwrap();
    drop(h);
    assert!(run_fsck_image(&img).unwrap().ok);
    let (h2, _) = open_volume_handle(&img).unwrap();
    let g = h2.read();
    let mut inodes = BTreeSet::new();
    let mut eids = BTreeSet::new();
    for i in 0..20usize {
        let n = rafs_engine::lookup_node(&g.state.branches["main"].tree, &format!("/dup_{i:02}.bin")).unwrap();
        inodes.insert(n.inode_id);
        let NodeKind::File { blocks, .. } = &n.kind else { panic!() };
        eids.insert(blocks[&0].extent_id);
    }
    assert_eq!(inodes.len(), 20);
    assert_eq!(eids.len(), 20);
}

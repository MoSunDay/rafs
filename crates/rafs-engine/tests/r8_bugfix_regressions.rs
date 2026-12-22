use rafs_core::{error_to_errno, MergeStrategy, QuotaPolicy};
use rafs_engine::{
    create_volume_handle, merge_branches, promote_branch, run_fsck_image, vol_export_to_host_dir,
    vol_fork_branch, vol_hardlink, vol_import_host_dir, vol_mkdir, vol_read_file,
    vol_reflink_range_cross_ref, vol_snapshot, vol_stat, vol_truncate, vol_unlink, vol_write_file,
    BranchForkOpts, SnapshotCreateOpts, VolumeInner,
};
use std::fs;
use tempfile::tempdir;

#[test]
fn r8_bug02_import_overwriting_hardlink_updates_nlink_and_sparse_export_avoids_oom() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r8_bug02.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    // Create a hardlink pair /a.txt <-> /b.txt (nlink=2)
    vol_write_file(&vol, "main", "/a.txt", 0, b"ORIG_HL", true, None).unwrap();
    vol_hardlink(&vol, "main", "/a.txt", "/b.txt", None).unwrap();
    assert_eq!(vol_stat(&vol, "main", "/b.txt").unwrap().nlink, 2);

    // Import host dir overwriting /a.txt -> /b.txt must drop to nlink=1!
    let src_dir = dir.path().join("host_in");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("a.txt"), b"IMPORTED_NEW").unwrap();
    vol_import_host_dir(&vol, "main", &src_dir, "/").unwrap();

    assert_eq!(vol_read_file(&vol, "main", "/a.txt").unwrap(), b"IMPORTED_NEW");
    assert_eq!(vol_read_file(&vol, "main", "/b.txt").unwrap(), b"ORIG_HL");
    assert_eq!(vol_stat(&vol, "main", "/a.txt").unwrap().nlink, 1);
    assert_eq!(vol_stat(&vol, "main", "/b.txt").unwrap().nlink, 1);

    // Create a 256 MiB sparse file (only 2 real blocks: offset 0 and offset 128 MiB) and export-dir!
    vol_write_file(&vol, "main", "/sparse.bin", 0, b"HEAD", true, None).unwrap();
    vol_write_file(&vol, "main", "/sparse.bin", 128 * 1024 * 1024, b"TAIL", false, None).unwrap();
    vol_truncate(&vol, "main", "/sparse.bin", 256 * 1024 * 1024, None).unwrap();

    let out_dir = dir.path().join("host_out");
    vol_export_to_host_dir(&vol, "main", &out_dir).unwrap();
    let sp = out_dir.join("sparse.bin");
    let meta = fs::metadata(&sp).unwrap();
    assert_eq!(meta.len(), 256 * 1024 * 1024);
    use std::os::unix::fs::FileExt;
    let f = fs::File::open(&sp).unwrap();
    let mut b0 = [0u8; 4];
    let mut bm = [0u8; 4];
    let mut bt = [0u8; 4];
    f.read_exact_at(&mut b0, 0).unwrap();
    f.read_exact_at(&mut bm, 64 * 1024 * 1024).unwrap();
    f.read_exact_at(&mut bt, 128 * 1024 * 1024).unwrap();
    assert_eq!(&b0, b"HEAD");
    assert_eq!(&bm, &[0u8; 4]);
    assert_eq!(&bt, b"TAIL");

    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r8_bug03_and_bug04_partial_tail_reflink_and_promote_branch_enforce_exclusive_quota() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r8_quota.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    // Base files: 500-byte src (partial tail) and 8192-byte dst
    vol_write_file(&vol, "main", "/small.bin", 0, &vec![b'S'; 500], true, None).unwrap();
    vol_write_file(&vol, "main", "/dst.bin", 0, &vec![b'D'; 8192], true, None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();

    // Branch with tight 2048-byte exclusive quota: partial tail RMW on dst (dst_off+500 < 8192)
    // allocates a new 4096-byte extent -> MUST fail with EDQUOT!
    vol_fork_branch(
        &vol,
        "base",
        "capped",
        BranchForkOpts {
            quota: QuotaPolicy { max_exclusive_bytes: Some(2048), max_inodes: None },
            ..Default::default()
        },
    )
    .unwrap();
    let err = vol_reflink_range_cross_ref(&vol, "base", "/small.bin", 0, "capped", "/dst.bin", 0, 500, None)
        .unwrap_err();
    assert_eq!(error_to_errno(&err), libc::EDQUOT, "partial-tail RMW reflink must enforce max_exclusive_bytes");

    // R8-BUG-04: promote_branch from heavy source into quota-capped target must fail with EDQUOT!
    vol_fork_branch(&vol, "base", "heavy", BranchForkOpts::default()).unwrap();
    let mut payload = vec![0u8; 16384];
    for b in 0..4u32 {
        payload[(b as usize) * 4096..(b as usize) * 4096 + 4].copy_from_slice(&b.to_le_bytes());
    }
    vol_write_file(&vol, "heavy", "/big.bin", 0, &payload, true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let perr = promote_branch(store, state, "heavy", "capped", None).unwrap_err();
        assert_eq!(error_to_errno(&perr), libc::EDQUOT, "promote_branch must enforce target max_exclusive_bytes");
    }

    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r8_bug08_merge_remaps_file_to_dir_children_and_recalibrates_hardlink_nlinks() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r8_merge.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    // LCA: /orig.txt + /slot (file)
    vol_write_file(&vol, "main", "/orig.txt", 0, b"BASE", true, None).unwrap();
    vol_write_file(&vol, "main", "/slot", 0, b"OLD_FILE", true, None).unwrap();
    vol_snapshot(&vol, "main", "lca", SnapshotCreateOpts::default()).unwrap();

    vol_fork_branch(&vol, "lca", "src", BranchForkOpts::default()).unwrap();
    vol_fork_branch(&vol, "lca", "tgt", BranchForkOpts::default()).unwrap();

    // On tgt: create new files that advance inode_ids into the exact range src will allocate!
    vol_write_file(&vol, "tgt", "/tgt_a.txt", 0, b"TA", true, None).unwrap();
    vol_write_file(&vol, "tgt", "/tgt_b.txt", 0, b"TB", true, None).unwrap();
    vol_write_file(&vol, "tgt", "/tgt_c.txt", 0, b"TC", true, None).unwrap();

    // On src: (1) create hardlink /alias.txt -> /orig.txt (nlink becomes 2 on src);
    //         (2) replace file /slot with directory /slot/child.txt (File -> Dir TypeChanged!).
    vol_hardlink(&vol, "src", "/orig.txt", "/alias.txt", None).unwrap();
    vol_unlink(&vol, "src", "/slot", None).unwrap();
    vol_mkdir(&vol, "src", "/slot", 0o755, false, None).unwrap();
    vol_write_file(&vol, "src", "/slot/child.txt", 0, b"CHILD_IN_DIR", true, None).unwrap();

    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        let rep = merge_branches(store, state, "src", "tgt", MergeStrategy::Theirs, None).unwrap();
        assert!(rep.committed);
    }

    // Verify /slot/child.txt exists AND its inode_id does NOT collide with any tgt_* file!
    assert_eq!(vol_read_file(&vol, "tgt", "/slot/child.txt").unwrap(), b"CHILD_IN_DIR");
    let c_ino = vol_stat(&vol, "tgt", "/slot/child.txt").unwrap().inode_id;
    let ta_ino = vol_stat(&vol, "tgt", "/tgt_a.txt").unwrap().inode_id;
    let tb_ino = vol_stat(&vol, "tgt", "/tgt_b.txt").unwrap().inode_id;
    let tc_ino = vol_stat(&vol, "tgt", "/tgt_c.txt").unwrap().inode_id;
    assert_ne!(c_ino, ta_ino);
    assert_ne!(c_ino, tb_ino);
    assert_ne!(c_ino, tc_ino);

    // Verify zero orphan nlink > 1: /orig.txt and /alias.txt must have exact nlink matching their actual link count!
    let orig_st = vol_stat(&vol, "tgt", "/orig.txt").unwrap();
    let alias_st = vol_stat(&vol, "tgt", "/alias.txt").unwrap();
    if orig_st.inode_id == alias_st.inode_id {
        assert_eq!(orig_st.nlink, 2);
        assert_eq!(alias_st.nlink, 2);
    } else {
        assert_eq!(orig_st.nlink, 1, "remapped distinct inode must have nlink=1, not orphan nlink=2");
        assert_eq!(alias_st.nlink, 1, "remapped distinct inode must have nlink=1, not orphan nlink=2");
    }

    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r8_28_1_compact_rwal2_reflink_range_and_truncate_survive_crash_replay() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r8_28_1.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    // Seed an 8 MiB file (2,048 blocks, 512 unique 4 KiB blocks repeated 4x)
    let mut big = vec![0u8; 8 * 1024 * 1024];
    for b in 0..2048u32 {
        let key = b % 512;
        let off = (b as usize) * 4096;
        big[off..off + 4].copy_from_slice(&key.to_le_bytes());
        big[off + 4..off + 8].copy_from_slice(&(key ^ 0xDEAD_BEEF).to_le_bytes());
    }
    vol_write_file(&vol, "main", "/big8m.bin", 0, &big, true, None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "dev", BranchForkOpts::default()).unwrap();
    // Force full checkpoint so WAL starts empty
    rafs_engine::vol_sync_checkpoint(&vol).unwrap();

    // Execute 5x cross-ref 8 MiB reflink + partial-aligned truncate (8 MiB -> 4 MiB) + partial-unaligned truncate (4 MiB -> 2 MiB + 17B) + zero truncate + hardlink truncate!
    for i in 0..5 {
        let p = format!("/xr_{i}.bin");
        vol_reflink_range_cross_ref(&vol, "base", "/big8m.bin", 0, "dev", &p, 0, big.len() as u64, None).unwrap();
    }
    vol_hardlink(&vol, "dev", "/xr_0.bin", "/xr_0_hl.bin", None).unwrap();
    vol_truncate(&vol, "dev", "/xr_0.bin", 4 * 1024 * 1024, None).unwrap();
    vol_truncate(&vol, "dev", "/xr_1.bin", 2 * 1024 * 1024 + 17, None).unwrap();
    vol_truncate(&vol, "dev", "/xr_2.bin", 0, None).unwrap();
    vol_truncate(&vol, "dev", "/xr_3.bin", 12 * 1024 * 1024, None).unwrap();

    // Drop WITHOUT checkpoint compaction (simulating crash with uncheckpointed RWAL2 Tag 7/8 frames!)
    drop(vol);

    // Reopen readonly & verify WAL frames stayed tiny (no checkpoint compaction overflow!) and fsck passes 100%!
    let (st, vs, rep) = rafs_engine::open_volume_image_readonly(&img).unwrap();
    assert_eq!(rep.replayed_wal_frames, 10, "expected 10 uncheckpointed RWAL2 frames without overflow");
    assert_eq!(st.superblock.commit_seq, 13);
    let _ = vs;
    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck failed after Tag 7/8 crash replay: {fsck:?}");

    let (reopened, _) = rafs_engine::open_volume_handle_readonly(&img).unwrap();
    assert_eq!(vol_stat(&reopened, "dev", "/xr_0.bin").unwrap().size, 4 * 1024 * 1024);
    assert_eq!(vol_stat(&reopened, "dev", "/xr_0_hl.bin").unwrap().size, 4 * 1024 * 1024);
    assert_eq!(vol_stat(&reopened, "dev", "/xr_1.bin").unwrap().size, 2 * 1024 * 1024 + 17);
    assert_eq!(vol_stat(&reopened, "dev", "/xr_2.bin").unwrap().size, 0);
    assert_eq!(vol_stat(&reopened, "dev", "/xr_3.bin").unwrap().size, 12 * 1024 * 1024);
    assert_eq!(vol_stat(&reopened, "dev", "/xr_4.bin").unwrap().size, 8 * 1024 * 1024);
    let tail_chk = rafs_engine::vol_read_file_range(&reopened, "dev", "/xr_1.bin", 2 * 1024 * 1024, 17).unwrap();
    assert_eq!(tail_chk, &big[2 * 1024 * 1024..2 * 1024 * 1024 + 17]);
}

#[test]
fn r8_28_2_durable_punch_hole_rwal2_survives_crash_replay_with_hardlink() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r8_28_2_ph.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    let mut data = vec![0u8; 64 * 1024];
    for (i, b) in data.iter_mut().enumerate() {
        *b = ((i * 13 + 7) & 0xFF) as u8;
    }
    vol_write_file(&vol, "main", "/ph.bin", 0, &data, true, None).unwrap();
    vol_snapshot(&vol, "main", "base", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "base", "dev", BranchForkOpts::default()).unwrap();
    rafs_engine::vol_sync_checkpoint(&vol).unwrap();

    vol_hardlink(&vol, "dev", "/ph.bin", "/ph_hl.bin", None).unwrap();
    // Unaligned punch hole [2048..22528] + aligned punch hole [32768..49152]
    rafs_engine::vol_punch_hole(&vol, "dev", "/ph.bin", 2048, 20480, None).unwrap();
    rafs_engine::vol_punch_hole(&vol, "dev", "/ph.bin", 32768, 16384, None).unwrap();
    drop(vol);

    let (_, _, rep) = rafs_engine::open_volume_image_readonly(&img).unwrap();
    assert_eq!(rep.replayed_wal_frames, 3);
    assert!(run_fsck_image(&img).unwrap().ok);

    let (reopened, _) = rafs_engine::open_volume_handle_readonly(&img).unwrap();
    let got_a = vol_read_file(&reopened, "dev", "/ph.bin").unwrap();
    let got_b = vol_read_file(&reopened, "dev", "/ph_hl.bin").unwrap();
    assert_eq!(got_a, got_b);
    assert_eq!(got_a.len(), 64 * 1024);
    assert_eq!(&got_a[..2048], &data[..2048]);
    assert!(got_a[2048..22528].iter().all(|&x| x == 0));
    assert_eq!(&got_a[22528..32768], &data[22528..32768]);
    assert!(got_a[32768..49152].iter().all(|&x| x == 0));
    assert_eq!(&got_a[49152..], &data[49152..]);
}

#[test]
fn r8_29_1_meta_policy_rwal2_fast_cli_and_summary_parity() {
    use rafs_core::{GuardRule, GuardScope};
    use rafs_engine::{
        create_snapshot, create_volume_image, fork_branch, open_volume_handle,
        open_volume_image_readonly, open_volume_summary_readonly, persist_full_checkpoint,
        reset_branch, try_fast_add_guardrail, try_fast_delete_branch,
        try_fast_fork_branch_batch, try_fast_remove_guardrail, try_fast_reset_branch,
        try_fast_set_branch_quota, try_fast_set_snapshot_pin, write_file_cow,
    };
    let dir = tempdir().unwrap();
    let img = dir.path().join("r8_29_1.rafs");
    let (mut store, mut state) = create_volume_image(&img, None, true).unwrap();
    let (t, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/a.bin", 0, &[7u8; 8192], true, false, 1).unwrap();
    state.branches.get_mut("main").unwrap().tree = t;
    persist_full_checkpoint(&mut store, &mut state).unwrap();
    create_snapshot(&mut store, &mut state, "main", "base", SnapshotCreateOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "base", "dev", BranchForkOpts::default()).unwrap();
    persist_full_checkpoint(&mut store, &mut state).unwrap();
    drop((store, state));

    let m1 = try_fast_set_snapshot_pin(&img, "base", true).unwrap().expect("fast pin");
    assert!(m1.pinned);
    let m2 = try_fast_set_snapshot_pin(&img, "base", false).unwrap().expect("fast unpin");
    assert!(!m2.pinned);
    let rule = GuardRule {
        id: "g1".into(),
        pattern: "/protected/**".into(),
        scope: GuardScope::Volume,
        deny_write: true,
        deny_delete: true,
        deny_rename: true,
    };
    assert!(try_fast_add_guardrail(&img, rule.clone()).unwrap().is_some());
    let q = QuotaPolicy { max_exclusive_bytes: Some(1024 * 1024), max_inodes: Some(100) };
    let bm = try_fast_set_branch_quota(&img, "dev", q.clone()).unwrap().expect("fast quota");
    assert_eq!(bm.quota, q);
    let batch_names: Vec<String> = (0..8).map(|i| format!("w{i:02}")).collect();
    let batch = try_fast_fork_branch_batch(&img, "base", &batch_names, BranchForkOpts::default())
        .unwrap()
        .expect("fast fork-batch");
    assert_eq!(batch.len(), 8);
    assert!(try_fast_reset_branch(&img, "dev").unwrap().is_some());
    assert!(try_fast_delete_branch(&img, "w07", false).unwrap().is_some());
    assert!(try_fast_remove_guardrail(&img, "g1").unwrap().is_some());
    assert!(try_fast_add_guardrail(&img, rule.clone()).unwrap().is_some());

    let sum = open_volume_summary_readonly(&img).unwrap();
    let (full_store, full_state, full_rep) = open_volume_image_readonly(&img).unwrap();
    assert_eq!(sum.branches, full_state.branches.iter().map(|(k, v)| (k.clone(), v.meta.clone())).collect());
    assert_eq!(sum.snapshots, full_state.snapshots.iter().map(|(k, v)| (k.clone(), v.meta.clone())).collect());
    assert_eq!(sum.guardrails, full_state.guardrails);
    assert_eq!(sum.live_extents, full_store.extents.len());
    assert_eq!(sum.live_extent_bytes, full_store.live_extent_bytes);
    assert_eq!(sum.audit_log.len(), full_state.audit_log.len());
    assert!(full_rep.replayed_wal_frames >= 9);
    assert!(sum.branches.contains_key("w00") && !sum.branches.contains_key("w07"));
    assert_eq!(sum.branches["dev"].quota, q);
    assert_eq!(sum.guardrails.len(), 1);
    drop((full_store, full_state));

    let (vol, _) = open_volume_handle(&img).unwrap();
    rafs_engine::vol_create_file(&vol, "dev", "/exclusive.bin", 0o644, None).unwrap();
    vol_write_file(&vol, "dev", "/exclusive.bin", 0, &[9u8; 4096], false, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        reset_branch(store, state, "dev").unwrap();
    }
    drop(vol);
    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck failed after MetaPolicy + dirty reset replay: {fsck:?}");
}

#[test]
fn r8_29_2_tree_only_reader_parity_clean_and_wal() {
    use rafs_engine::{
        create_snapshot, create_volume_image, diff_refs, find_duplicate_files, fork_branch,
        open_volume_handle, open_volume_image_readonly, open_volume_trees_readonly,
        persist_full_checkpoint, query_ref_files, readdir_entries, resolve_ref_tree,
        vol_chmod, vol_create_file, write_file_cow, QueryFilter,
    };
    let dir = tempdir().unwrap();
    let img = dir.path().join("r8_29_2.rafs");
    let (mut store, mut state) = create_volume_image(&img, None, true).unwrap();
    let mut t = state.branches["main"].tree.clone();
    for i in 0..20u8 {
        let (nt, _) = write_file_cow(&t, &mut store, &format!("/f{i:02}.bin"), 0, &[i; 8192], true, false, 1).unwrap();
        t = nt;
    }
    let (nt, _) = write_file_cow(&t, &mut store, "/dup.bin", 0, &[0u8; 8192], true, false, 1).unwrap();
    state.branches.get_mut("main").unwrap().tree = nt;
    persist_full_checkpoint(&mut store, &mut state).unwrap();
    create_snapshot(&mut store, &mut state, "main", "base", SnapshotCreateOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "base", "dev", BranchForkOpts::default()).unwrap();
    persist_full_checkpoint(&mut store, &mut state).unwrap();
    drop((store, state));

    // Mutate via WAL (WriteFileBlocks + SetNodeMeta + CreateFile) without flushing checkpoint
    let (vol, _) = open_volume_handle(&img).unwrap();
    vol_write_file(&vol, "dev", "/f00.bin", 4096, &[99u8; 4096], false, None).unwrap();
    vol_chmod(&vol, "dev", "/f01.bin", 0o755, None).unwrap();
    vol_create_file(&vol, "dev", "/added.txt", 0o644, None).unwrap();
    vol_write_file(&vol, "dev", "/added.txt", 0, b"hello", false, None).unwrap();
    drop(vol);

    let (tree_nob, rep_nob) = open_volume_trees_readonly(&img, false).unwrap();
    let (tree_blk, rep_blk) = open_volume_trees_readonly(&img, true).unwrap();
    let (_, full_state, full_rep) = open_volume_image_readonly(&img).unwrap();
    assert_eq!(rep_nob.replayed_wal_frames, full_rep.replayed_wal_frames);
    assert_eq!(rep_blk.replayed_wal_frames, full_rep.replayed_wal_frames);

    assert_eq!(
        readdir_entries(resolve_ref_tree(&tree_nob, "dev").unwrap(), "/").unwrap(),
        readdir_entries(resolve_ref_tree(&full_state, "dev").unwrap(), "/").unwrap()
    );
    assert_eq!(
        find_duplicate_files(&tree_nob, "main").unwrap(),
        find_duplicate_files(&full_state, "main").unwrap()
    );
    let qf = QueryFilter { changed_since_ref: Some("base".into()), ..Default::default() };
    assert_eq!(
        query_ref_files(&tree_nob, "dev", &qf).unwrap(),
        query_ref_files(&full_state, "dev", &qf).unwrap()
    );
    let d_fast = diff_refs(&tree_blk, "base", "dev").unwrap();
    let d_lazy = rafs_engine::diff_refs_fast(&img, "base", "dev").unwrap();
    let d_full = diff_refs(&full_state, "base", "dev").unwrap();
    assert_eq!(d_fast, d_full);
    assert_eq!(d_lazy, d_full);
    let mod_f00 = d_fast.entries.iter().find(|e| e.path == "/f00.bin").unwrap();
    assert_eq!(mod_f00.changed_blocks, vec![1]);
}

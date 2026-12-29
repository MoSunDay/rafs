use rafs_core::RafsError;
use rafs_engine::{
    create_snapshot, create_volume_image, diff_refs, diff_refs_fast, fork_branch,
    open_volume_handle, open_volume_image_readonly, read_file_fast, run_fsck_image,
    persist_full_checkpoint, try_fast_clone_file, try_fast_set_tag, try_fast_write_file_v2,
    vol_append_file, vol_reflink, vol_hardlink, vol_mkdir, vol_read_file, vol_read_file_range,
    vol_reflink_range_cross_ref, vol_symlink, vol_truncate, vol_write_file, BranchForkOpts,
    SnapshotCreateOpts, VolumeInner,
};
use std::path::PathBuf;

fn tmp_vol(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rafs_r18_eng_{tag}_{}.img", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

#[test]
fn r18_bug04_small_checkpointed_file_partial_overwrite_keeps_merkle_and_fsck_valid() {
    let p = tmp_vol("bug04");
    create_volume_image(&p, Some(16 * 1024 * 1024), true).unwrap();
    // 64 KiB multi-block file (16 blocks, both identical-dedup and distinct variants)
    let ident: Vec<u8> = b"HELLO_WORLD_1234".iter().copied().cycle().take(65536).collect();
    let mut distinct = vec![0u8; 65536];
    for i in 0..16usize {
        distinct[i * 4096..i * 4096 + 8].copy_from_slice(&(i as u64).to_le_bytes());
    }
    {
        let (vol, _) = open_volume_handle(&p).unwrap();
        vol_write_file(&vol, "main", "/ident.bin", 0, &ident, true, None).unwrap();
        vol_write_file(&vol, "main", "/dist.bin", 0, &distinct, true, None).unwrap();
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            create_snapshot(store, state, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
            fork_branch(store, state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
            persist_full_checkpoint(store, state).unwrap();
        }
    }

    // Tag set + fast partial overwrite on both <= 64 KiB checkpointed files
    assert!(try_fast_set_tag(&p, "ag1", "/ident.bin", "env", "r18", None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&p, "ag1", "/ident.bin", 0, b"ZZZZ", true, None).unwrap().is_some());
    assert!(try_fast_write_file_v2(&p, "ag1", "/dist.bin", 4096, b"YYYY", true, None).unwrap().is_some());

    // FSCK MUST pass with 0 tree_hash/content_hash errors!
    let rep = run_fsck_image(&p).unwrap();
    assert!(rep.ok, "fsck failed: {:?}", rep.tree_hash_errors);
    assert!(rep.tree_hash_errors.is_empty());

    // Byte-exact parity between fast read and slow read
    let mut exp_ident = ident.clone();
    exp_ident[0..4].copy_from_slice(b"ZZZZ");
    let mut exp_dist = distinct.clone();
    exp_dist[4096..4100].copy_from_slice(b"YYYY");
    assert_eq!(read_file_fast(&p, "ag1", "/ident.bin").unwrap(), exp_ident);
    assert_eq!(read_file_fast(&p, "ag1", "/dist.bin").unwrap(), exp_dist);

    let _ = std::fs::remove_file(&p);
}

#[test]
fn r18_bug05_hardlink_lazy_write_rebinds_sibling_slices_on_fast_replay() {
    let p = tmp_vol("bug05");
    create_volume_image(&p, Some(16 * 1024 * 1024), true).unwrap();
    // Create a >64 KiB file so it uses LazyBlockRef::Slice / Overlay on RBIN3 replay
    let mut data = vec![0u8; 128 * 1024];
    for blk in 0..32usize {
        data[blk * 4096..blk * 4096 + 8].copy_from_slice(&(blk as u64 + 100).to_le_bytes());
    }
    {
        let (vol, _) = open_volume_handle(&p).unwrap();
        vol_write_file(&vol, "main", "/a.bin", 0, &data, true, None).unwrap();
        vol_hardlink(&vol, "main", "/a.bin", "/b.bin", None).unwrap();
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            create_snapshot(store, state, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
            persist_full_checkpoint(store, state).unwrap();
        }
        // Write 4 KiB to /a.bin through the handle -> commits WAL WriteFileBlocks with nlink=2
        vol_write_file(&vol, "main", "/a.bin", 4096, &[0xAB; 4096], false, None).unwrap();
    }

    let mut expected = data.clone();
    expected[4096..8192].fill(0xAB);

    // Fast lazy read of BOTH /a.bin AND hardlink sibling /b.bin must return full exact bytes (not zeros!)
    let got_a = read_file_fast(&p, "main", "/a.bin").unwrap();
    let got_b = read_file_fast(&p, "main", "/b.bin").unwrap();
    assert_eq!(got_a, expected);
    assert_eq!(got_b, expected);

    // diff_refs_fast must match slow diff_refs on both hardlink paths
    let fast_d = diff_refs_fast(&p, "s_base", "main").unwrap();
    let (_, slow_st, _) = open_volume_image_readonly(&p).unwrap();
    let slow_d = diff_refs(&slow_st, "s_base", "main").unwrap();
    assert_eq!(fast_d, slow_d);
    assert!(run_fsck_image(&p).unwrap().ok);
    let _ = std::fs::remove_file(&p);
}

#[test]
fn r18_bug06_nodedup_identical_block_overwrite_diff_matches_slow_path() {
    let p = tmp_vol("bug06");
    // --no-dedup volume so rewriting identical bytes allocates a new ExtentId with same SHA-256
    create_volume_image(&p, Some(16 * 1024 * 1024), false).unwrap();
    let mut data = vec![0u8; 32 * 1024];
    for blk in 0..8usize {
        data[blk * 4096..blk * 4096 + 8].copy_from_slice(&(blk as u64 + 1).to_le_bytes());
    }
    let same_blk1 = data[4096..8192].to_vec();
    {
        let (vol, _) = open_volume_handle(&p).unwrap();
        vol_write_file(&vol, "main", "/f.bin", 0, &data, true, None).unwrap();
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            create_snapshot(store, state, "main", "s_base", SnapshotCreateOpts::default()).unwrap();
            fork_branch(store, state, "s_base", "ag1", BranchForkOpts::default()).unwrap();
            persist_full_checkpoint(store, state).unwrap();
        }
        // Rewrite block 1 with IDENTICAL bytes, and block 2 with DIFFERENT bytes
        vol_write_file(&vol, "ag1", "/f.bin", 4096, &same_blk1, false, None).unwrap();
        vol_write_file(&vol, "ag1", "/f.bin", 8192, &[0xCC; 4096], false, None).unwrap();
    }

    let fast_d = diff_refs_fast(&p, "s_base", "ag1").unwrap();
    let (_, slow_st, _) = open_volume_image_readonly(&p).unwrap();
    let slow_d = diff_refs(&slow_st, "s_base", "ag1").unwrap();
    assert_eq!(fast_d, slow_d);
    assert_eq!(fast_d.entries.len(), 1);
    assert_eq!(fast_d.entries[0].changed_blocks, vec![2]);
    assert!(run_fsck_image(&p).unwrap().ok);
    let _ = std::fs::remove_file(&p);
}

#[test]
fn r18_bug07_symlink_file_ops_return_invalid_argument_not_eisdir() {
    let p = tmp_vol("bug07");
    create_volume_image(&p, Some(16 * 1024 * 1024), true).unwrap();
    {
        let (vol, _) = open_volume_handle(&p).unwrap();
        vol_write_file(&vol, "main", "/real.txt", 0, b"hello", true, None).unwrap();
        vol_mkdir(&vol, "main", "/dir", 0o755, false, None).unwrap();
        vol_symlink(&vol, "main", "/sym", "/real.txt", None).unwrap();

        // Symlink must yield InvalidArgument (EINVAL), NOT IsADirectory (EISDIR)
        assert!(matches!(vol_truncate(&vol, "main", "/sym", 0, None), Err(RafsError::InvalidArgument(_))));
        assert!(matches!(vol_append_file(&vol, "main", "/sym", b"x", false, None), Err(RafsError::InvalidArgument(_))));
        assert!(matches!(vol_read_file(&vol, "main", "/sym"), Err(RafsError::InvalidArgument(_))));
        assert!(matches!(vol_read_file_range(&vol, "main", "/sym", 0, 4), Err(RafsError::InvalidArgument(_))));
        assert!(matches!(vol_reflink(&vol, "main", "/sym", "/c1", None), Err(RafsError::InvalidArgument(_))));
        assert!(matches!(vol_reflink_range_cross_ref(&vol, "main", "/sym", 0, "main", "/real.txt", 0, 4, None), Err(RafsError::InvalidArgument(_))));
        assert!(matches!(vol_reflink_range_cross_ref(&vol, "main", "/real.txt", 0, "main", "/sym", 0, 4, None), Err(RafsError::InvalidArgument(_))));

        // Directories must still return IsADirectory (EISDIR)
        assert!(matches!(vol_truncate(&vol, "main", "/dir", 0, None), Err(RafsError::IsADirectory(_))));
        assert!(matches!(vol_read_file(&vol, "main", "/dir"), Err(RafsError::IsADirectory(_))));
        assert!(matches!(vol_reflink(&vol, "main", "/dir", "/c2", None), Err(RafsError::IsADirectory(_))));

        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        persist_full_checkpoint(store, state).unwrap();
    }

    // Fast CLI read & clone paths must also return InvalidArgument on symlink
    assert!(matches!(read_file_fast(&p, "main", "/sym"), Err(RafsError::InvalidArgument(_))));
    assert!(matches!(try_fast_clone_file(&p, "main", "/sym", "/c3", None), Err(RafsError::InvalidArgument(_))));
    assert!(matches!(read_file_fast(&p, "main", "/dir"), Err(RafsError::IsADirectory(_))));
    assert!(run_fsck_image(&p).unwrap().ok);
    let _ = std::fs::remove_file(&p);
}

use rafs_engine::{
    create_snapshot, create_volume_handle, fork_branch, open_volume_image, persist_full_checkpoint,
    read_file_fast, run_fsck_image, try_fast_write_file_v2, vol_write_file, BranchForkOpts,
    SnapshotCreateOpts, VolumeInner,
};
use tempfile::tempdir;

#[test]
fn r11_41_1_dedup_index_fast_write_miss_hit_overwrite_partial_rmw_and_overlay() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r11_dedup_write.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    let blk_a = vec![0xAAu8; 4096];
    let blk_b = vec![0xBBu8; 4096];
    vol_write_file(&vol, "main", "/seed_a.bin", 0, &blk_a, true, None).unwrap();
    vol_write_file(&vol, "main", "/cfg.json", 0, b"{\"v\":1,\"msg\":\"initial-payload\"}", true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "base", SnapshotCreateOpts::default()).unwrap();
        fork_branch(store, state, "base", "ag1", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }
    drop(vol);

    // 1) --dedup MISS write on ag1 (brand new block blk_b)
    let w_miss = try_fast_write_file_v2(&img, "ag1", "/new_miss.bin", 0, &blk_b, true, Some("ag1".into()))
        .unwrap()
        .expect("fast dedup miss");
    assert_eq!(w_miss.dedup_hits, 0);
    assert_eq!(w_miss.cow_blocks_written, 1);

    // 2) --dedup HIT against checkpoint RBIN3 on-disk sorted dedup index (blk_a)
    let w_hit_disk = try_fast_write_file_v2(&img, "ag1", "/new_hit_disk.bin", 0, &blk_a, true, None)
        .unwrap()
        .expect("fast dedup disk hit");
    assert_eq!(w_hit_disk.dedup_hits, 1);

    // 3) --dedup HIT against earlier WAL write (blk_b)
    let w_hit_wal = try_fast_write_file_v2(&img, "ag1", "/new_hit_wal.bin", 0, &blk_b, true, None)
        .unwrap()
        .expect("fast dedup wal hit");
    assert_eq!(w_hit_wal.dedup_hits, 1);

    // 4) Overwrite existing small file inherited from base snapshot on overlay branch (must NOT dec_ref base extent!)
    let w_ov_base = try_fast_write_file_v2(&img, "ag1", "/cfg.json", 0, b"{\"v\":2,\"msg\":\"ag1-updated-ok!\"}", true, None)
        .unwrap()
        .expect("fast overwrite overlay inherited file");
    assert_eq!(w_ov_base.dedup_hits, 0);

    // 5) Overwrite AGAIN on ag1 (now owned by ag1 -> releases previous ag1-only extent!) + partial offset RMW
    let w_rmw = try_fast_write_file_v2(&img, "ag1", "/cfg.json", 5, b"3", true, None)
        .unwrap()
        .expect("fast partial RMW overwrite");
    assert_eq!(w_rmw.new_size, 31);

    // 6) Overwrite existing small file on full branch "main" (releases old extent if refcount==1, or decrements if shared with base!)
    let w_main_ov = try_fast_write_file_v2(&img, "main", "/cfg.json", 0, b"{\"v\":99}", true, None)
        .unwrap()
        .expect("fast overwrite on main");
    assert_eq!(w_main_ov.new_size, 31);

    // 7) Overwrite a unique main-only file with identical data (dedup hit against self: must NOT drop refcount to 0!)
    let unique_blk = vec![0x77u8; 4096];
    let _ = try_fast_write_file_v2(&img, "main", "/solo.bin", 0, &unique_blk, true, None).unwrap().unwrap();
    let w_self = try_fast_write_file_v2(&img, "main", "/solo.bin", 0, &unique_blk, true, None).unwrap().unwrap();
    assert_eq!(w_self.dedup_hits, 1);

    // Verify all reads + fsck + exact dedup counters on full reopen!
    assert_eq!(read_file_fast(&img, "ag1", "/new_miss.bin").unwrap(), blk_b);
    assert_eq!(read_file_fast(&img, "ag1", "/new_hit_disk.bin").unwrap(), blk_a);
    assert_eq!(read_file_fast(&img, "ag1", "/new_hit_wal.bin").unwrap(), blk_b);
    assert_eq!(read_file_fast(&img, "ag1", "/cfg.json").unwrap(), b"{\"v\":3,\"msg\":\"ag1-updated-ok!\"}");
    assert_eq!(read_file_fast(&img, "base", "/cfg.json").unwrap(), b"{\"v\":1,\"msg\":\"initial-payload\"}");
    assert_eq!(read_file_fast(&img, "main", "/solo.bin").unwrap(), unique_blk);

    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck failed after fast dedup/overwrite writes: {fsck:?}");

    let (store, _, _) = open_volume_image(&img).unwrap();
    assert_eq!(store.dedup_hits, 3, "expected 3 dedup hits (disk, wal, self-overwrite)");
    assert_eq!(store.dedup_saved_bytes, 3 * 4096);
}


#[test]
fn r11_41_1_uncheckpointed_wal_snapshot_plus_fast_dedup_hit_and_overwrite_fsck_clean() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("r11_unckpt_snap_dedup.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();
    let blk = vec![0x55u8; 4096];
    vol_write_file(&vol, "main", "/w.bin", 0, &blk, true, None).unwrap();
    vol_write_file(&vol, "main", "/cfg.json", 0, b"{\"k\":0}", true, None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        persist_full_checkpoint(store, state).unwrap();
    }
    drop(vol);

    // Create snapshot + fork via WAL WITHOUT checkpointing (CreateSnapshot bumps refcount 1->2 in WAL!)
    assert!(rafs_engine::try_fast_create_snapshot(&img, "main", "base", SnapshotCreateOpts::default()).unwrap().is_some());
    assert!(rafs_engine::try_fast_fork_branch(&img, "base", "ag1", BranchForkOpts::default()).unwrap().is_some());

    // 5 dedup hits against w.bin + 5 consecutive overwrites of /cfg.json
    for k in 0..5 {
        let hit = try_fast_write_file_v2(&img, "ag1", &format!("/h{k}.bin"), 0, &blk, true, None)
            .unwrap()
            .expect("fast dedup hit with uncheckpointed snap");
        assert_eq!(hit.dedup_hits, 1);
        let ov = try_fast_write_file_v2(&img, "ag1", "/cfg.json", 0, format!("{{\"k\":{}}}", k + 1).as_bytes(), true, None)
            .unwrap()
            .expect("fast overwrite with uncheckpointed snap");
        assert_eq!(ov.new_size, 7);
    }

    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck failed with uncheckpointed snapshot + dedup hits: {fsck:?}");
    let (store, _, _) = open_volume_image(&img).unwrap();
    assert_eq!(store.dedup_hits, 5);
    assert_eq!(read_file_fast(&img, "ag1", "/cfg.json").unwrap(), b"{\"k\":5}");
    assert_eq!(read_file_fast(&img, "base", "/cfg.json").unwrap(), b"{\"k\":0}");
}


#[test]
fn r11_41_2_fast_incremental_export_bit_exact_parity_and_import_roundtrip() {
    let dir = tempdir().unwrap();
    let src_img = dir.path().join("src_exp.rafs");
    let dst_img = dir.path().join("dst_imp.rafs");
    let full_base_out = dir.path().join("base_full.delta");
    let inc_legacy = dir.path().join("inc_legacy.delta");
    let inc_fast = dir.path().join("inc_fast.delta");

    let vol = create_volume_handle(&src_img, None, true).unwrap();
    let big_seed = vec![0x3Cu8; 32768];
    vol_write_file(&vol, "main", "/big.bin", 0, &big_seed, true, None).unwrap();
    vol_write_file(&vol, "main", "/cfg.json", 0, b"{\"v\":1}", true, None).unwrap();
    rafs_engine::vol_symlink(&vol, "main", "/sym", "/cfg.json", None).unwrap();
    rafs_engine::vol_set_xattr(&vol, "main", "/cfg.json", "user.role", b"seed".to_vec(), None).unwrap();
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        create_snapshot(store, state, "main", "base", SnapshotCreateOpts::default()).unwrap();
        fork_branch(store, state, "base", "ag2", BranchForkOpts::default()).unwrap();
        persist_full_checkpoint(store, state).unwrap();
    }
    // Mutate ag2 via WAL (1 new file + 1 modified file + 1 dedup-hit copy of big.bin block!)
    vol_write_file(&vol, "ag2", "/note.txt", 0, b"hello-fast-export!", true, None).unwrap();
    vol_write_file(&vol, "ag2", "/cfg.json", 0, b"{\"v\":2,\"ok\":true}", true, None).unwrap();
    vol_write_file(&vol, "ag2", "/dup_of_big.bin", 0, &big_seed[..4096], true, None).unwrap();
    drop(vol);

    // Compare legacy export_stream vs fast try_export_stream_fast byte-for-byte!
    let (store, mut state, _) = open_volume_image(&src_img).unwrap();
    let rep_full_base = rafs_engine::export_stream(&store, &mut state, "base", None, &full_base_out).unwrap();
    assert!(!rep_full_base.is_incremental);
    let rep_legacy = rafs_engine::export_stream(&store, &mut state, "ag2", Some("base"), &inc_legacy).unwrap();
    drop((store, state));

    let rep_fast = rafs_engine::try_export_stream_fast(&src_img, "ag2", Some("base"), &inc_fast)
        .unwrap()
        .expect("fast incremental export");

    assert_eq!(rep_fast.exported_extents, rep_legacy.exported_extents);
    assert!(rep_fast.archive_bytes < rep_legacy.archive_bytes, "RAFSDELTA3 must prune unchanged base nodes");
    let raw_fast = std::fs::read(&inc_fast).unwrap();
    assert!(raw_fast.starts_with(b"RAFSDELTA3"));

    // Import base + fast RAFSDELTA3 archive into fresh destination volume & verify 100% identical Merkle root_hash, files, symlink, xattr, fsck!
    let (mut dstore, mut dstate) = rafs_engine::create_volume_image(&dst_img, None, true).unwrap();
    rafs_engine::import_stream(&mut dstore, &mut dstate, &full_base_out, "base", false).unwrap();
    let imp_fast = rafs_engine::import_stream(&mut dstore, &mut dstate, &inc_fast, "ag2_fast", true).unwrap();
    let imp_legacy = rafs_engine::import_stream(&mut dstore, &mut dstate, &inc_legacy, "ag2_legacy", true).unwrap();
    assert!(imp_fast.is_incremental);
    assert_eq!(imp_fast.root_hash, imp_legacy.root_hash, "RAFSDELTA3 imported root_hash must equal RAFSDELTA2");

    // Tampered RAFSDELTA3 archive MUST be rejected!
    let mut tampered = raw_fast.clone();
    tampered[20] ^= 0xFF;
    let tam_path = dir.path().join("tampered.delta");
    std::fs::write(&tam_path, &tampered).unwrap();
    assert!(rafs_engine::import_stream(&mut dstore, &mut dstate, &tam_path, "ag2_bad", true).is_err());
    drop((dstore, dstate));

    assert_eq!(read_file_fast(&dst_img, "ag2_fast", "/big.bin").unwrap(), big_seed);
    assert_eq!(read_file_fast(&dst_img, "ag2_fast", "/note.txt").unwrap(), b"hello-fast-export!");
    assert_eq!(read_file_fast(&dst_img, "ag2_fast", "/cfg.json").unwrap(), b"{\"v\":2,\"ok\":true}");
    assert_eq!(read_file_fast(&dst_img, "ag2_fast", "/dup_of_big.bin").unwrap(), &big_seed[..4096]);
    let (dvol, _) = rafs_engine::open_volume_handle(&dst_img).unwrap();
    assert_eq!(rafs_engine::vol_readlink(&dvol, "ag2_fast", "/sym").unwrap(), "/cfg.json");
    assert_eq!(rafs_engine::lookup_node(rafs_engine::resolve_ref_tree(&dvol.read().state, "ag2_fast").unwrap(), "/cfg.json").unwrap().xattrs.get("user.role").map(|v| v.as_slice()), Some(b"seed".as_slice()));
    drop(dvol);
    assert!(run_fsck_image(&dst_img).unwrap().ok);
}

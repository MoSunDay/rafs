use rafs_core::RafsError;
use rafs_engine::{
    create_volume_handle, export_stream, import_stream, run_fsck_image, vol_fork_branch,
    vol_read_file, vol_snapshot, vol_sync_checkpoint, vol_write_file, BranchForkOpts,
    SnapshotCreateOpts, VolumeInner,
};
use tempfile::tempdir;

#[test]
fn full_and_incremental_delta_export_import_with_tamper_and_broken_chain_rejection() {
    let dir = tempdir().unwrap();
    let src_img = dir.path().join("src.rafs");
    let dst_img = dir.path().join("dst.rafs");
    let full_arc = dir.path().join("full.rfsdelta");
    let inc_arc = dir.path().join("inc.rfsdelta");

    let src = create_volume_handle(&src_img, None, true).unwrap();
    // Seed 64 KiB baseline across 8 files
    for i in 0..8u8 {
        let data = vec![b'A' + i; 8192];
        vol_write_file(&src, "main", &format!("/f{i}.bin"), 0, &data, true, None).unwrap();
    }
    vol_snapshot(&src, "main", "base-s1", SnapshotCreateOpts::default()).unwrap();

    // Fork agent branch and change ONLY 1 file (/f0.bin)
    vol_fork_branch(&src, "base-s1", "agent-delta", BranchForkOpts::default()).unwrap();
    vol_write_file(&src, "agent-delta", "/f0.bin", 0, b"ONLY-ONE-SMALL-CHANGE", false, None).unwrap();
    vol_sync_checkpoint(&src).unwrap();

    // Export full base-s1 AND incremental delta (base-s1 -> agent-delta)
    let full_rep = {
        let mut g = src.write();
        let VolumeInner { store, state, .. } = &mut *g;
        export_stream(store, state, "base-s1", None, &full_arc).unwrap()
    };
    let inc_rep = {
        let mut g = src.write();
        let VolumeInner { store, state, .. } = &mut *g;
        export_stream(store, state, "agent-delta", Some("base-s1"), &inc_arc).unwrap()
    };
    assert_eq!(full_rep.exported_extents, 8);
    assert_eq!(inc_rep.exported_extents, 1);
    assert_eq!(inc_rep.skipped_base_extents, 8);
    assert!(inc_rep.archive_bytes < full_rep.archive_bytes / 4);

    // Destination volume: importing incremental BEFORE base MUST fail closed (broken chain)
    let dst = create_volume_handle(&dst_img, None, true).unwrap();
    let broken = {
        let mut g = dst.write();
        let VolumeInner { store, state, .. } = &mut *g;
        import_stream(store, state, &inc_arc, "should-fail", true)
    };
    assert!(matches!(broken, Err(RafsError::Conflict(_))));
    assert!(!dst.read().state.branches.contains_key("should-fail"));

    // Import full base-s1 as snapshot, then incremental delta as writable branch!
    let imp_full = {
        let mut g = dst.write();
        let VolumeInner { store, state, .. } = &mut *g;
        import_stream(store, state, &full_arc, "base-s1", false).unwrap()
    };
    assert_eq!(imp_full.imported_extents, 8);

    let imp_inc = {
        let mut g = dst.write();
        let VolumeInner { store, state, .. } = &mut *g;
        import_stream(store, state, &inc_arc, "agent-restored", true).unwrap()
    };
    assert_eq!(imp_inc.imported_extents, 1);
    assert!(imp_inc.reused_extents >= 14);
    assert_eq!(vol_read_file(&dst, "agent-restored", "/f0.bin").unwrap()[..21], *b"ONLY-ONE-SMALL-CHANGE");
    assert_eq!(vol_read_file(&dst, "agent-restored", "/f7.bin").unwrap(), vec![b'H'; 8192]);

    // Tamper 1 byte in archive -> rejected with Corruption
    let mut bad_bytes = std::fs::read(&inc_arc).unwrap();
    let mid = bad_bytes.len() / 2;
    bad_bytes[mid] ^= 0xAA;
    let bad_arc = dir.path().join("tampered.rfsdelta");
    std::fs::write(&bad_arc, bad_bytes).unwrap();
    let tamper_err = {
        let mut g = dst.write();
        let VolumeInner { store, state, .. } = &mut *g;
        import_stream(store, state, &bad_arc, "tampered-br", true)
    };
    assert!(matches!(tamper_err, Err(RafsError::Corruption(_))));

    drop(dst);
    let fsck = run_fsck_image(&dst_img).unwrap();
    assert!(fsck.ok, "destination fsck failed: {:?}", fsck);
}

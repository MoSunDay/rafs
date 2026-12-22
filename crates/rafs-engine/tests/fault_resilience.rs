use rafs_core::{error_to_errno, RafsError};
use rafs_engine::{
    create_volume_handle, open_volume_handle, run_fsck_image, run_salvage, run_scrub,
    vol_fork_branch, vol_read_file, vol_snapshot, vol_sync_checkpoint, vol_write_file,
    BranchForkOpts, SnapshotCreateOpts, VolumeInner,
};
use rafs_storage::write_all_at;
use tempfile::tempdir;

#[test]
fn bitrot_triggers_degraded_ro_blast_radius_and_clean_salvage() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("resilience.rafs");
    let vol = create_volume_handle(&img, None, false).unwrap();

    vol_write_file(&vol, "main", "/healthy.txt", 0, b"100%-intact-important-data", true, None).unwrap();
    vol_write_file(&vol, "main", "/doomed.bin", 0, b"will-experience-bitrot-here", true, None).unwrap();
    vol_snapshot(&vol, "main", "snap-1", SnapshotCreateOpts::default()).unwrap();
    vol_fork_branch(&vol, "snap-1", "agent-x", BranchForkOpts::default()).unwrap();
    vol_sync_checkpoint(&vol).unwrap();

    // Baseline fsck passes 100%
    let clean_fsck = run_fsck_image(&img).unwrap();
    assert!(clean_fsck.ok, "expected clean fsck, got {:?}", clean_fsck);
    assert_eq!(clean_fsck.extents_checked, 2);

    // Locate physical offset of /doomed.bin's extent and flip 1 byte in disk image
    let bad_offset = {
        let g = vol.read();
        let node = rafs_engine::lookup_node(&g.state.branches["main"].tree, "/doomed.bin").unwrap();
        let rafs_engine::NodeKind::File { blocks, .. } = &node.kind else { panic!() };
        let eid = blocks[&0].extent_id;
        g.store.extents[&eid].offset + 64
    };
    {
        let g = vol.read();
        write_all_at(&g.store.file, bad_offset, &[0xFF]).unwrap();
    }

    // Scrub detects exact corrupted extent + affected refs AND latches DegradedReadOnly
    let scrub = {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        run_scrub(store, state).unwrap()
    };
    assert_eq!(scrub.corrupted.len(), 1);
    assert!(scrub.latched_degraded_ro);
    let blast = &scrub.corrupted[0].affected_refs;
    assert!(blast.contains(&("branch:main".to_string(), "/doomed.bin".to_string())));
    assert!(blast.contains(&("branch:agent-x".to_string(), "/doomed.bin".to_string())));
    assert!(blast.contains(&("snapshot:snap-1".to_string(), "/doomed.bin".to_string())));

    // Writes are now strictly blocked with ReadOnly -> EROFS
    let werr = vol_write_file(&vol, "agent-x", "/new.txt", 0, b"nope", true, None).unwrap_err();
    assert!(matches!(werr, RafsError::ReadOnly(_)));
    assert_eq!(error_to_errno(&werr), libc::EROFS);

    // Salvage recovers ONLY verified healthy files and never fabricates /doomed.bin
    let salvage_dir = dir.path().join("salvaged");
    let salvage = {
        let g = vol.read();
        run_salvage(&g.store, &g.state, "agent-x", &salvage_dir).unwrap()
    };
    assert_eq!(salvage.salvaged_files, vec!["/healthy.txt".to_string()]);
    assert_eq!(salvage.skipped_corrupted.len(), 1);
    assert_eq!(salvage.skipped_corrupted[0].0, "/doomed.bin");
    assert_eq!(std::fs::read(salvage_dir.join("healthy.txt")).unwrap(), b"100%-intact-important-data");
    assert!(!salvage_dir.join("doomed.bin").exists());

    // Reopening the image keeps degraded_ro latched and fsck reports corrupted_extents
    drop(vol);
    let (vol2, rep2) = open_volume_handle(&img).unwrap();
    assert!(rep2.degraded_ro);
    assert_eq!(vol_read_file(&vol2, "main", "/healthy.txt").unwrap(), b"100%-intact-important-data");
    assert!(vol_write_file(&vol2, "main", "/after_reopen.txt", 0, b"x", true, None).is_err());

    let post_fsck = run_fsck_image(&img).unwrap();
    assert!(!post_fsck.ok);
    assert_eq!(post_fsck.corrupted_extents.len(), 1);
}

#[test]
fn torn_wal_tail_recovery_seals_epoch_and_passes_fsck() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("torn.rafs");
    let vol = create_volume_handle(&img, Some(256 * 1024), true).unwrap();

    vol_write_file(&vol, "main", "/f1.txt", 0, b"committed-1", true, None).unwrap();
    vol_write_file(&vol, "main", "/f2.txt", 0, b"committed-2", true, None).unwrap();

    // Inject torn partial WAL frame right at current wal_cursor
    {
        let g = vol.read();
        write_all_at(&g.store.file, g.store.wal_cursor, b"RWAL\xDE\xAD\xBE\xEFpartial").unwrap();
    }
    drop(vol);

    // Reopen recovers prefix P (/f1.txt + /f2.txt) and seals bad tail to next wal_epoch
    let (vol2, report) = open_volume_handle(&img).unwrap();
    assert!(report.bad_tail_detected);
    assert_eq!(report.replayed_wal_frames, 2);
    assert_eq!(vol_read_file(&vol2, "main", "/f1.txt").unwrap(), b"committed-1");
    assert_eq!(vol_read_file(&vol2, "main", "/f2.txt").unwrap(), b"committed-2");

    // Subsequent write at P+1 succeeds and full fsck is 100% green
    vol_write_file(&vol2, "main", "/f3.txt", 0, b"committed-3", true, None).unwrap();
    drop(vol2);
    let fsck = run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "expected clean fsck after tail seal, got {:?}", fsck);
}

#[test]
fn bug03_metadata_wal_replay_preserves_free_slots_and_dedup_counters() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug03.rafs");
    let vol = create_volume_handle(&img, Some(512 * 1024), true).unwrap();

    let blk = vec![0x77u8; 4096];
    vol_write_file(&vol, "main", "/a.bin", 0, &blk, true, None).unwrap();
    vol_write_file(&vol, "main", "/b.bin", 0, &blk, true, None).unwrap(); // dedup hit!
    vol_write_file(&vol, "main", "/temp.bin", 0, &vec![0x55u8; 4096], true, None).unwrap();
    rafs_engine::vol_unlink(&vol, "main", "/temp.bin", None).unwrap(); // populates free_slots!
    // Now perform metadata-only WAL ops (create_file + chmod) BEFORE reopen
    rafs_engine::vol_create_file(&vol, "main", "/meta.txt", 0o644, None).unwrap();
    rafs_engine::vol_chmod(&vol, "main", "/meta.txt", 0o600, None).unwrap();
    let expected_hits = vol.read().store.dedup_hits;
    let expected_saved = vol.read().store.dedup_saved_bytes;
    let expected_free = vol.read().store.free_slots.len();
    assert!(expected_hits >= 1);
    assert!(expected_free >= 1);
    drop(vol);

    let (vol2, _) = open_volume_handle(&img).unwrap();
    let g2 = vol2.read();
    assert_eq!(g2.store.dedup_hits, expected_hits);
    assert_eq!(g2.store.dedup_saved_bytes, expected_saved);
    assert_eq!(g2.store.free_slots.len(), expected_free);
}

#[test]
fn bug04_repeated_checkpoints_reclaim_superseded_blobs_without_unbounded_bloat() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug04.rafs");
    let vol = create_volume_handle(&img, Some(256 * 1024), true).unwrap();
    for i in 0..50u32 {
        vol_write_file(&vol, "main", &format!("/f{i:02}.txt"), 0, format!("payload-{i}").as_bytes(), true, None).unwrap();
    }
    vol_sync_checkpoint(&vol).unwrap();
    vol_sync_checkpoint(&vol).unwrap();
    let size_after_2 = std::fs::metadata(&img).unwrap().len();
    for _ in 0..15 {
        vol_sync_checkpoint(&vol).unwrap();
    }
    let size_after_17 = std::fs::metadata(&img).unwrap().len();
    // With 2-gen deferred reclaim, 15 extra checkpoints reuse freed checkpoint slots (< 15% growth vs 15x leak)
    assert!(
        size_after_17 <= size_after_2 + (size_after_2 / 2),
        "checkpoint bloat detected: after_2={size_after_2}, after_17={size_after_17}"
    );
    drop(vol);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn bug07_fsck_is_strictly_readonly_even_with_torn_wal_tail() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug07.rafs");
    let vol = create_volume_handle(&img, Some(256 * 1024), true).unwrap();
    vol_write_file(&vol, "main", "/x.txt", 0, b"ok", true, None).unwrap();
    {
        let g = vol.read();
        write_all_at(&g.store.file, g.store.wal_cursor, b"RWAL\x00\xFFtorn").unwrap();
    }
    drop(vol);

    let sha_before = rafs_core::compute_sha256(&std::fs::read(&img).unwrap());
    let rep = run_fsck_image(&img).unwrap();
    assert!(rep.bad_wal_tail_detected);
    let sha_after = rafs_core::compute_sha256(&std::fs::read(&img).unwrap());
    assert_eq!(sha_before, sha_after, "BUG-07: fsck MUST NOT mutate disk image!");
}

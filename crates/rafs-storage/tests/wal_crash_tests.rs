use rafs_core::{RafsError, DEFAULT_WAL_REGION_SIZE, SUPERBLOCK_A_OFFSET, SUPERBLOCK_B_OFFSET};
use rafs_storage::{
    append_wal_record, create_container, dec_ref, export_storage_catalog, get_extent, inc_ref,
    put_extent, recover_storage, restore_storage_catalog, seal_recovered_tail, write_all_at,
    write_checkpoint_blob,
};
use tempfile::tempdir;

#[test]
fn extent_dedup_refcount_and_freelist_reuse() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("vol.rafs");
    let mut store = create_container(&img, DEFAULT_WAL_REGION_SIZE).unwrap();

    let payload = vec![0xABu8; 4096];
    let (id1, hit1) = put_extent(&mut store, &payload, true).unwrap();
    let (id2, hit2) = put_extent(&mut store, &payload, true).unwrap();
    assert!(!hit1);
    assert!(hit2);
    assert_eq!(id1, id2);
    assert_eq!(store.dedup_hits, 1);
    assert_eq!(store.extents[&id1].refcount, 2);
    assert_eq!(get_extent(&store, id1).unwrap(), payload);

    inc_ref(&mut store, id1).unwrap();
    assert_eq!(store.extents[&id1].refcount, 3);
    assert!(!dec_ref(&mut store, id1).unwrap());
    assert!(!dec_ref(&mut store, id1).unwrap());
    assert!(dec_ref(&mut store, id1).unwrap());
    assert!(!store.extents.contains_key(&id1));
    assert!(!store.free_slots.is_empty());

    let prev_end = store.superblock.next_write_offset;
    let payload2 = vec![0xCDu8; 4096];
    let (id3, hit3) = put_extent(&mut store, &payload2, true).unwrap();
    assert!(!hit3);
    assert_eq!(store.superblock.next_write_offset, prev_end);
    assert_eq!(get_extent(&store, id3).unwrap(), payload2);
}

#[test]
fn detects_extent_bitrot_and_recovers_from_corrupt_superblock_slots() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("corrupt.rafs");
    let mut store = create_container(&img, DEFAULT_WAL_REGION_SIZE).unwrap();

    let data = b"agent-immutable-checkpoint-payload".to_vec();
    let (eid, _) = put_extent(&mut store, &data, true).unwrap();
    let cat_bytes = serde_json::to_vec(&export_storage_catalog(&store)).unwrap();
    // Slot A -> gen 2, then Slot B -> gen 3
    write_checkpoint_blob(&mut store, &cat_bytes, true).unwrap();
    write_checkpoint_blob(&mut store, &cat_bytes, true).unwrap();
    assert_eq!(store.active_slot, 1);

    let ext_offset = store.extents[&eid].offset;

    // Corrupt Slot B (latest gen=3) -> must cleanly fall back to Slot A (gen=2)
    write_all_at(&store.file, SUPERBLOCK_B_OFFSET, &[0xFFu8; 64]).unwrap();
    let (mut rec_a, ckpt_a, _wal_a, rep_a) = recover_storage(&img).unwrap();
    assert_eq!(rep_a.active_slot, 0);
    assert_eq!(rep_a.recovered_generation, 2);
    let cat_a = serde_json::from_slice(&ckpt_a.unwrap()).unwrap();
    restore_storage_catalog(&mut rec_a, cat_a);
    assert_eq!(get_extent(&rec_a, eid).unwrap(), data);

    // Restore both slots via new checkpoint (Slot B gen=3), then corrupt Slot A -> recover Slot B
    write_checkpoint_blob(&mut rec_a, &cat_bytes, true).unwrap();
    write_all_at(&rec_a.file, SUPERBLOCK_A_OFFSET, &[0xEEu8; 64]).unwrap();
    let (mut rec_b, ckpt_b, _wal_b, rep_b) = recover_storage(&img).unwrap();
    assert_eq!(rep_b.active_slot, 1);
    let cat_b = serde_json::from_slice(&ckpt_b.unwrap()).unwrap();
    restore_storage_catalog(&mut rec_b, cat_b);
    assert_eq!(get_extent(&rec_b, eid).unwrap(), data);

    // Flip 1 byte in extent payload -> must return Corruption (never silent garbage)
    write_all_at(&rec_b.file, ext_offset + 64, &[0x00u8]).unwrap();
    let err = get_extent(&rec_b, eid).unwrap_err();
    assert!(matches!(err, RafsError::Corruption(_)));
}

#[test]
fn wal_torn_tail_fences_and_seals_to_p_plus_1() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("wal.rafs");
    let mut store = create_container(&img, 128 * 1024).unwrap();

    let s1 = append_wal_record(&mut store, b"tx-one").unwrap();
    let s2 = append_wal_record(&mut store, b"tx-two").unwrap();
    assert_eq!((s1, s2), (1, 2));

    let torn_offset = store.wal_cursor;
    write_all_at(&store.file, torn_offset, b"RWAL\x01\x02\x03\x04torn-tail").unwrap();

    let (mut rec, _ckpt, wal, report) = recover_storage(&img).unwrap();
    assert!(report.bad_tail_detected);
    assert_eq!(report.replayed_wal_frames, 2);
    assert_eq!(report.final_commit_seq, 2);
    assert_eq!(wal[0].payload, b"tx-one");
    assert_eq!(wal[1].payload, b"tx-two");

    let fenced = append_wal_record(&mut rec, b"should-block").unwrap_err();
    assert!(matches!(fenced, RafsError::WalFence(_)));

    let old_epoch = rec.superblock.wal_epoch;
    seal_recovered_tail(&mut rec, b"{}").unwrap();
    assert_eq!(rec.superblock.wal_epoch, old_epoch + 1);
    assert!(!rec.superblock.wal_fenced);

    let s3 = append_wal_record(&mut rec, b"tx-three").unwrap();
    assert_eq!(s3, 3);
}

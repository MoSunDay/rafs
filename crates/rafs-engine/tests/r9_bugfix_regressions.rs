use rafs_core::RafsError;
use rafs_engine::fsck::run_fsck_on_state;
use rafs_engine::reflink::{clone_file_cow_in_place, clone_range_cow_in_place};
use rafs_engine::scrub_salvage::run_salvage;
use rafs_engine::transfer::{export_stream, import_stream};
use rafs_engine::{
    create_step_checkpoint, fork_branch, get_tags_fast, open_volume_summary_readonly,
    open_volume_trees_readonly, restore_step_checkpoint, rollback_branch_to_snapshot, CheckpointRequest,
    read_file_fast, try_fast_set_tag,
    try_fast_create_snapshot, try_fast_delete_snapshot, try_fast_renew_branch_lease,
    try_fast_set_branch_lease, BranchForkOpts,
    create_snapshot, create_volume_image, lookup_node, open_volume_handle, open_volume_image,
    set_durable_writes, vol_export_to_host_dir, vol_import_host_dir, vol_mkdir, vol_read_file,
    vol_set_attrs, vol_sync_checkpoint, vol_truncate, vol_write_file, SnapshotCreateOpts,
};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn tmp_dir(tag: &str) -> PathBuf {
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let d = std::env::temp_dir().join(format!("rafs_r9_bugfix_{tag}_{ns}"));
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn r9_bug04_sparse_salvage_streams_without_oom_and_cleans_corrupt_partial() {
    let dir = tmp_dir("bug04");
    let vol = dir.join("v.rafs");
    create_volume_image(&vol, None, true).unwrap();
    let (handle, _) = open_volume_handle(&vol).unwrap();

    // 32 MiB sparse file with only head + tail blocks allocated.
    let sparse_sz = 32 * 1024 * 1024u64;
    vol_write_file(&handle, "main", "/sparse.bin", 0, b"HEAD_MAGIC_R9", true, None).unwrap();
    vol_write_file(
        &handle,
        "main",
        "/sparse.bin",
        sparse_sz - 12,
        b"TAIL_MAGIC99",
        true,
        None,
    )
    .unwrap();
    vol_sync_checkpoint(&handle).unwrap();
    drop(handle);

    let out_ok = dir.join("salvage_ok");
    let (store, state, _) = open_volume_image(&vol).unwrap();
    let rep = run_salvage(&store, &state, "main", &out_ok).unwrap();
    assert_eq!(rep.skipped_corrupted.len(), 0);
    assert_eq!(rep.salvaged_files.len(), 1);
    let salvaged = out_ok.join("sparse.bin");
    let meta = fs::metadata(&salvaged).unwrap();
    assert_eq!(meta.len(), sparse_sz);
    let f = fs::File::open(&salvaged).unwrap();
    let mut head = [0u8; 13];
    let mut mid = [0u8; 4096];
    let mut tail = [0u8; 12];
    f.read_exact_at(&mut head, 0).unwrap();
    f.read_exact_at(&mut mid, 16 * 1024 * 1024).unwrap();
    f.read_exact_at(&mut tail, sparse_sz - 12).unwrap();
    assert_eq!(&head, b"HEAD_MAGIC_R9");
    assert!(mid.iter().all(|&b| b == 0));
    assert_eq!(&tail, b"TAIL_MAGIC99");

    // Corrupt one extent on disk and verify salvage fails that file and removes partial output.
    let rec = store.extents.values().next().unwrap().clone();
    drop(store);
    let vf = OpenOptions::new().read(true).write(true).open(&vol).unwrap();
    vf.write_all_at(&[0xFF, 0xAA, 0x55], rec.offset + 4).unwrap();
    drop(vf);

    let out_bad = dir.join("salvage_bad");
    let (store2, state2, _) = open_volume_image(&vol).unwrap();
    let rep2 = run_salvage(&store2, &state2, "main", &out_bad).unwrap();
    assert_eq!(rep2.skipped_corrupted.len(), 1);
    assert_eq!(rep2.salvaged_files.len(), 0);
    assert!(!out_bad.join("sparse.bin").exists(), "partial corrupted file must be removed");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r9_bug05_import_preserves_dir_uid_gid_and_export_handles_readonly_dir() {
    let dir = tmp_dir("bug05");
    let vol = dir.join("v.rafs");
    create_volume_image(&vol, None, true).unwrap();
    let (handle, _) = open_volume_handle(&vol).unwrap();
    vol_mkdir(&handle, "main", "/ro_dir", 0o555, true, None).unwrap();
    vol_set_attrs(&handle, "main", "/ro_dir", None, Some(1234), Some(5678), None, None).unwrap();

    let src = dir.join("src");
    fs::create_dir_all(src.join("ro_dir")).unwrap();
    fs::write(src.join("ro_dir/hello.txt"), b"inside-readonly").unwrap();
    vol_import_host_dir(&handle, "main", &src, "/").unwrap();
    vol_sync_checkpoint(&handle).unwrap();
    drop(handle);

    let (store, state, _) = open_volume_image(&vol).unwrap();
    let node = lookup_node(&state.branches["main"].tree, "/ro_dir").unwrap();
    assert_eq!(node.uid, 1234);
    assert_eq!(node.gid, 5678);
    assert!(run_fsck_on_state(&store, &state, None).ok);
    drop(store);

    let (handle2, _) = open_volume_handle(&vol).unwrap();
    let exp = dir.join("exported");
    vol_export_to_host_dir(&handle2, "main", &exp).unwrap();
    assert_eq!(fs::read(exp.join("ro_dir/hello.txt")).unwrap(), b"inside-readonly");
    let _ = fs::set_permissions(exp.join("ro_dir"), fs::Permissions::from_mode(0o755));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r9_bug06_nondurable_fast_handle_does_not_leak_dirty_extents() {
    let dir = tmp_dir("bug06");
    let vol = dir.join("v.rafs");
    create_volume_image(&vol, None, true).unwrap();
    let (handle, _) = open_volume_handle(&vol).unwrap();
    set_durable_writes(&handle, false);
    for i in 0..32u32 {
        let p = format!("/f_{i}.bin");
        vol_write_file(&handle, "main", &p, 0, &vec![(i & 0xff) as u8; 8192], true, None).unwrap();
    }
    vol_truncate(&handle, "main", "/f_0.bin", 0, None).unwrap();
    {
        let g = handle.read();
        assert!(!g.store.tracking_delta);
        assert!(g.store.dirty_extents.is_empty(), "dirty_extents leaked in non-durable mode");
        assert!(g.store.removed_extents.is_empty(), "removed_extents leaked in non-durable mode");
    }
    vol_sync_checkpoint(&handle).unwrap();
    drop(handle);
    let (store, state, _) = open_volume_image(&vol).unwrap();
    assert!(run_fsck_on_state(&store, &state, None).ok);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r9_bug07_nodedup_volume_full_and_incremental_transfer_v2() {
    let dir = tmp_dir("bug07");
    let src_vol = dir.join("src.rafs");
    let dst_vol = dir.join("dst.rafs");
    create_volume_image(&src_vol, None, false).unwrap();
    create_volume_image(&dst_vol, None, false).unwrap();

    let (h_src, _) = open_volume_handle(&src_vol).unwrap();
    let blk = vec![0x42u8; 4096];
    vol_write_file(&h_src, "main", "/a.bin", 0, &blk, true, None).unwrap();
    vol_write_file(&h_src, "main", "/b.bin", 0, &blk, true, None).unwrap();
    vol_sync_checkpoint(&h_src).unwrap();
    drop(h_src);

    let (mut s_store, mut s_state, _) = open_volume_image(&src_vol).unwrap();
    create_snapshot(&mut s_store, &mut s_state, "main", "s1", SnapshotCreateOpts::default()).unwrap();
    drop(s_store);

    let (h_src2, _) = open_volume_handle(&src_vol).unwrap();
    vol_write_file(&h_src2, "main", "/c.bin", 0, b"delta-added-r9", true, None).unwrap();
    vol_sync_checkpoint(&h_src2).unwrap();
    drop(h_src2);

    let (mut s_store, mut s_state, _) = open_volume_image(&src_vol).unwrap();
    create_snapshot(&mut s_store, &mut s_state, "main", "s2", SnapshotCreateOpts::default()).unwrap();

    let full_arc = dir.join("s1.rdelta2");
    let inc_arc = dir.join("s1_to_s2.rdelta2");
    export_stream(&s_store, &mut s_state, "s1", None, &full_arc).unwrap();
    export_stream(&s_store, &mut s_state, "s2", Some("s1"), &inc_arc).unwrap();

    // Pre-write an identical block into dst_vol main; full import on --no-dedup must NOT dedup against it.
    let (h_dst_pre, _) = open_volume_handle(&dst_vol).unwrap();
    vol_write_file(&h_dst_pre, "main", "/pre.bin", 0, &blk, true, None).unwrap();
    vol_sync_checkpoint(&h_dst_pre).unwrap();
    drop(h_dst_pre);

    let (mut d_store, mut d_state, _) = open_volume_image(&dst_vol).unwrap();
    assert!(!d_state.dedup_enabled);
    import_stream(&mut d_store, &mut d_state, &full_arc, "s1", false).unwrap();
    assert_eq!(d_store.dedup_hits, 0, "non-dedup full import must not hit dedup_index");
    // Even with dedup_index empty, incremental import resolves base extents from store.extents.
    d_store.dedup_index.clear();
    let rep_inc = import_stream(&mut d_store, &mut d_state, &inc_arc, "s2", true).unwrap();
    assert!(rep_inc.reused_extents >= 2, "incremental import should reuse base extents on non-dedup volume");
    assert!(run_fsck_on_state(&d_store, &d_state, None).ok);
    drop(d_store);

    let (h_dst, _) = open_volume_handle(&dst_vol).unwrap();
    assert_eq!(vol_read_file(&h_dst, "s2", "/a.bin").unwrap(), blk);
    assert_eq!(vol_read_file(&h_dst, "s2", "/c.bin").unwrap(), b"delta-added-r9");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r9_bug08_reflink_missing_parent_rejects_before_touching_store() {
    let dir = tmp_dir("bug08");
    let vol = dir.join("v.rafs");
    create_volume_image(&vol, None, true).unwrap();
    let (handle, _) = open_volume_handle(&vol).unwrap();
    vol_write_file(&handle, "main", "/src.bin", 0, &vec![0x77u8; 8192], true, None).unwrap();
    vol_sync_checkpoint(&handle).unwrap();
    drop(handle);

    let (mut store, mut state, _) = open_volume_image(&vol).unwrap();
    rafs_storage::begin_delta_tracking(&mut store);
    let br = state.branches.get_mut("main").unwrap();
    let err1 = clone_file_cow_in_place(&mut br.tree, &mut store, None, "/src.bin", "/missing/dst.bin", 1).unwrap_err();
    assert!(matches!(err1, RafsError::NotFound(_)));
    assert!(store.dirty_extents.is_empty(), "clone_file must not dirty extents before parent validation");

    let err2 = clone_range_cow_in_place(
        &mut br.tree, &mut store, None, "/src.bin", 0, "/missing/dst2.bin", 0, 8192, true, 1,
    )
    .unwrap_err();
    assert!(matches!(err2, RafsError::NotFound(_)));
    assert!(store.dirty_extents.is_empty(), "clone_range must not dirty extents before parent validation");
    assert!(run_fsck_on_state(&store, &state, None).ok);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r9_32_1_fast_wal_lease_and_snapshot_delete_parity_and_overlay_force_replay() {
    let dir = tmp_dir("32_1");
    let vol = dir.join("v.rafs");
    create_volume_image(&vol, None, true).unwrap();
    let (h, _) = open_volume_handle(&vol).unwrap();
    vol_write_file(&h, "main", "/payload.bin", 0, &vec![0xABu8; 16384], true, None).unwrap();
    vol_sync_checkpoint(&h).unwrap();
    drop(h);

    let (mut store, mut state, _) = open_volume_image(&vol).unwrap();
    create_snapshot(&mut store, &mut state, "main", "base", SnapshotCreateOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "base", "agent-a", BranchForkOpts::default()).unwrap();
    rafs_engine::persist_full_checkpoint(&mut store, &state).unwrap();
    drop(store);

    // Zero-decode fast lease set & renew
    let l1 = try_fast_set_branch_lease(&vol, "agent-a", 120, "orch-1".into()).unwrap().unwrap();
    assert_eq!(l1.ttl_secs, 120);
    assert_eq!(l1.owner, "orch-1");
    let l2 = try_fast_renew_branch_lease(&vol, "agent-a", Some(300)).unwrap().unwrap();
    assert_eq!(l2.ttl_secs, 300);
    assert_eq!(l2.owner, "orch-1");

    // Fast summary & tree reader reflect renewed lease without full checkpoint
    let sum1 = open_volume_summary_readonly(&vol).unwrap();
    assert_eq!(sum1.branches["agent-a"].lease.as_ref().unwrap().ttl_secs, 300);
    let (tstate1, _) = open_volume_trees_readonly(&vol, false).unwrap();
    assert_eq!(tstate1.branches["agent-a"].meta.lease.as_ref().unwrap().ttl_secs, 300);

    // Zero-decode fast snapshot create + delete (empty overlay snapshot from agent-a)
    try_fast_create_snapshot(&vol, "agent-a", "ov_snap", SnapshotCreateOpts::default()).unwrap().unwrap();
    let del_ov = try_fast_delete_snapshot(&vol, "ov_snap", false).unwrap().unwrap();
    assert_eq!(del_ov.name, "ov_snap");
    let sum2 = open_volume_summary_readonly(&vol).unwrap();
    assert!(!sum2.snapshots.contains_key("ov_snap"));

    // Protected base snapshot rejects non-force fast delete (falls back -> None), accepts force delete!
    assert!(try_fast_delete_snapshot(&vol, "base", false).unwrap().is_none());
    let del_base = try_fast_delete_snapshot(&vol, "base", true).unwrap().unwrap();
    assert_eq!(del_base.name, "base");

    // Full reopen replays all Tag 9 frames, materializes agent-a overlay, and passes fsck cleanly!
    let (store_f, state_f, rep) = open_volume_image(&vol).unwrap();
    assert!(rep.replayed_wal_frames >= 4);
    assert_eq!(state_f.branches["agent-a"].meta.lease.as_ref().unwrap().ttl_secs, 300);
    assert!(!state_f.snapshots.contains_key("base"));
    assert!(!state_f.snapshots.contains_key("ov_snap"));
    assert!(state_f.branches["agent-a"].overlay_base_snap.is_none());
    assert!(run_fsck_on_state(&store_f, &state_f, None).ok);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r9_32_2_sorted_rbin3_read_file_fast_and_zero_extent_tag_set_get_parity() {
    let dir = tmp_dir("32_2");
    let vol = dir.join("v.rafs");
    create_volume_image(&vol, None, true).unwrap();
    let (h, _) = open_volume_handle(&vol).unwrap();
    let payload_a: Vec<u8> = (0..16384u32).map(|i| ((i * 31) & 0xff) as u8).collect();
    vol_write_file(&h, "main", "/alpha.bin", 0, &payload_a, true, None).unwrap();
    vol_write_file(&h, "main", "/sparse.bin", 0, b"S0", true, None).unwrap();
    vol_write_file(&h, "main", "/sparse.bin", 65536, b"S1", true, None).unwrap();
    vol_sync_checkpoint(&h).unwrap();

    // Uncheckpointed WAL overwrite on middle block of /alpha.bin
    vol_write_file(&h, "main", "/alpha.bin", 4096, &[0xEEu8; 4096], false, None).unwrap();
    let expected_a = vol_read_file(&h, "main", "/alpha.bin").unwrap();
    let expected_s = vol_read_file(&h, "main", "/sparse.bin").unwrap();
    drop(h);

    assert_eq!(read_file_fast(&vol, "main", "/alpha.bin").unwrap(), expected_a);
    assert_eq!(read_file_fast(&vol, "main", "/sparse.bin").unwrap(), expected_s);

    // Zero-extent tag set & get over uncheckpointed WAL + fsck parity
    assert!(try_fast_set_tag(&vol, "main", "/alpha.bin", "stage", "verified", Some("ag1".into())).unwrap().is_some());
    assert!(try_fast_set_tag(&vol, "main", "/alpha.bin", "tier", "gold", None).unwrap().is_some());
    let tags = get_tags_fast(&vol, "main", "/alpha.bin").unwrap();
    assert_eq!(tags.get("stage").map(String::as_str), Some("verified"));
    assert_eq!(tags.get("tier").map(String::as_str), Some("gold"));

    let (store, state, rep) = open_volume_image(&vol).unwrap();
    assert!(rep.replayed_wal_frames >= 3);
    assert!(run_fsck_on_state(&store, &state, None).ok);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn r9_33_2_rollback_and_restore_checkpoint_rwal2_crash_replay_and_tree_parity() {
    let dir = tmp_dir("33_2");
    let vol = dir.join("v.rafs");
    create_volume_image(&vol, None, true).unwrap();
    let (h, _) = open_volume_handle(&vol).unwrap();
    vol_write_file(&h, "main", "/cfg.txt", 0, b"v1-clean", true, None).unwrap();
    vol_sync_checkpoint(&h).unwrap();
    drop(h);

    let (mut store, mut state, _) = open_volume_image(&vol).unwrap();
    create_snapshot(&mut store, &mut state, "main", "s1", SnapshotCreateOpts::default()).unwrap();
    fork_branch(&mut store, &mut state, "s1", "ag", BranchForkOpts::default()).unwrap();
    rafs_engine::persist_full_checkpoint(&mut store, &state).unwrap();
    drop(store);

    let (h2, _) = open_volume_handle(&vol).unwrap();
    vol_write_file(&h2, "ag", "/cfg.txt", 0, b"v2-step", false, None).unwrap();
    let ck = {
        let mut g = h2.write();
        let rafs_engine::VolumeInner { store, state, .. } = &mut *g;
        create_step_checkpoint(store, state, CheckpointRequest {
            branch: "ag".into(), agent_id: "a1".into(), task_id: "t1".into(),
            step: 1, tool_name: "edit".into(), reason: "good".into(), pinned: false,
        }).unwrap()
    };
    vol_write_file(&h2, "ag", "/cfg.txt", 0, b"v3-bad-hallucination", false, None).unwrap();
    let gen_before = h2.read().store.superblock.generation;
    let rep_restore = {
        let mut g = h2.write();
        let rafs_engine::VolumeInner { store, state, .. } = &mut *g;
        restore_step_checkpoint(store, state, &ck.id, Some("a1".into())).unwrap()
    };
    assert_eq!(h2.read().store.superblock.generation, gen_before, "restore must use WAL Tag 9 without full checkpoint");
    let rep_rb = {
        let mut g = h2.write();
        let rafs_engine::VolumeInner { store, state, .. } = &mut *g;
        rollback_branch_to_snapshot(store, state, "ag", "s1", Some("a1".into())).unwrap()
    };
    assert_eq!(h2.read().store.superblock.generation, gen_before, "rollback must use WAL Tag 9 without full checkpoint");
    drop(h2);

    let (store_f, state_f, rec) = open_volume_image(&vol).unwrap();
    assert!(rec.replayed_wal_frames >= 4);
    assert!(state_f.snapshots.contains_key(&rep_restore.safety_snapshot));
    assert!(state_f.snapshots.contains_key(&rep_rb.safety_snapshot));
    assert_eq!(read_file_fast(&vol, "ag", "/cfg.txt").unwrap(), b"v1-clean");
    assert!(run_fsck_on_state(&store_f, &state_f, None).ok);
    let _ = fs::remove_dir_all(&dir);
}

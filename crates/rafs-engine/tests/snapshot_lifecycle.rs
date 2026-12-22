use rafs_core::{now_ms, RafsError, RetentionPolicy};
use rafs_engine::{
    apply_retention, create_snapshot, create_volume_image, delete_snapshot, inspect_snapshot,
    list_snapshots, open_volume_image, persist_full_checkpoint, read_file_all, read_snapshot_file,
    rollback_volume_offline, set_snapshot_pin, snapshot_at_seq, snapshot_at_time, write_file_cow,
    SnapshotCreateOpts,
};
use tempfile::tempdir;

#[test]
fn snapshot_create_time_index_pin_retention_gc_and_safe_rollback() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("snap.rafs");
    let (mut store, mut state) = create_volume_image(&img, None, true).unwrap();

    // Write v1 and take snapshot s1 (pinned)
    let (t1, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/app.txt", 0, b"version-1", true, true, now_ms()).unwrap();
    state.branches.get_mut("main").unwrap().tree = t1;
    state.content_seq += 1;
    let s1 = create_snapshot(
        &mut store,
        &mut state,
        "main",
        "s1",
        SnapshotCreateOpts { pinned: true, ..Default::default() },
    )
    .unwrap();
    let t_after_s1 = s1.created_at_ms;

    // Write v2 and take snapshot s2 (unpinned)
    std::thread::sleep(std::time::Duration::from_millis(5));
    let (t2, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/app.txt", 0, b"version-2-longer", false, true, now_ms()).unwrap();
    state.branches.get_mut("main").unwrap().tree = t2;
    state.content_seq += 1;
    let s2 = create_snapshot(&mut store, &mut state, "main", "s2", SnapshotCreateOpts::default()).unwrap();

    // Write v3 and take snapshot s3
    std::thread::sleep(std::time::Duration::from_millis(5));
    let (t3, _) = write_file_cow(&state.branches["main"].tree, &mut store, "/app.txt", 0, b"version-3-latest", false, true, now_ms()).unwrap();
    state.branches.get_mut("main").unwrap().tree = t3;
    state.content_seq += 1;
    let s3 = create_snapshot(&mut store, &mut state, "main", "s3", SnapshotCreateOpts::default()).unwrap();
    persist_full_checkpoint(&mut store, &state).unwrap();

    // Verify time index, sequence index, and immutable historical views
    assert_eq!(snapshot_at_time(&state, t_after_s1).unwrap().name, "s1");
    assert_eq!(snapshot_at_seq(&state, s2.snapshot_seq).unwrap().name, "s2");
    assert_eq!(read_snapshot_file(&store, &state, "s1", "/app.txt").unwrap(), b"version-1");
    assert_eq!(read_snapshot_file(&store, &state, "s2", "/app.txt").unwrap(), b"version-2-longer");
    assert_eq!(read_snapshot_file(&store, &state, "s3", "/app.txt").unwrap(), b"version-3-latest");

    // Pinned snapshot cannot be deleted without unpin
    assert!(matches!(
        delete_snapshot(&mut store, &mut state, "s1", false),
        Err(RafsError::Pinned(_))
    ));

    // Retention keep_last_n=1 keeps s3 AND pinned s1, deletes s2 and reclaims its exclusive extent
    let s2_info = inspect_snapshot(&store, &state, "s2").unwrap();
    assert!(s2_info.exclusive_bytes > 0);
    let ret = apply_retention(
        &mut store,
        &mut state,
        &RetentionPolicy { keep_last_n: Some(1), max_age_secs: None },
        None,
    )
    .unwrap();
    assert_eq!(ret.deleted_snapshots, vec!["s2".to_string()]);
    assert!(ret.kept_snapshots.contains(&"s1".to_string()));
    assert!(ret.kept_snapshots.contains(&"s3".to_string()));
    assert_eq!(s3.snapshot_seq, 3);

    // Rollback main to s1 -> auto-creates pinned safety snapshot preserving v3
    let rb = rollback_volume_offline(&mut store, &mut state, "s1").unwrap();
    assert_eq!(read_file_all(&state.branches["main"].tree, &store, "/app.txt").unwrap(), b"version-1");
    assert_eq!(
        read_snapshot_file(&store, &state, &rb.safety_snapshot, "/app.txt").unwrap(),
        b"version-3-latest"
    );

    // Unpin works and reopen persists everything cleanly
    set_snapshot_pin(&mut store, &mut state, "s1", false).unwrap();
    drop(store);
    let (store2, state2, report) = open_volume_image(&img).unwrap();
    assert!(!report.bad_tail_detected);
    assert_eq!(read_file_all(&state2.branches["main"].tree, &store2, "/app.txt").unwrap(), b"version-1");
    assert!(list_snapshots(&state2).iter().any(|m| m.name == rb.safety_snapshot));
}

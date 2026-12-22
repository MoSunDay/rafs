use rafs_engine::{
    create_volume_handle, inspect_branch, open_volume_handle, promote_branch, reset_branch,
    set_durable_writes, vol_delete_branch, vol_fork_branch, vol_mkdir, vol_read_file, vol_reflink,
    vol_snapshot, vol_sync_checkpoint, vol_unlink, vol_write_file, BranchForkOpts,
    SnapshotCreateOpts,
};
use std::sync::Arc;
use std::thread;
use std::time::Instant;
use tempfile::tempdir;

#[test]
fn thirty_two_concurrent_agents_zero_copy_fork_isolated_cow_and_clean_reclaim() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("agents32.rafs");
    let vol = create_volume_handle(&img, Some(8 * 1024 * 1024), true).unwrap();

    // Seed realistic 1,000-file repository baseline on main (batch mode for fast seeding)
    set_durable_writes(&vol, false);
    for d in 0..20 {
        vol_mkdir(&vol, "main", &format!("/pkg_{d:02}"), 0o755, true, None).unwrap();
    }
    for i in 0..1000u32 {
        let pkg = i % 20;
        let payload = format!("// file {i:04}\npub fn f_{i}() -> u32 {{ {i} }}\n{}", "x".repeat(256));
        vol_write_file(
            &vol,
            "main",
            &format!("/pkg_{pkg:02}/mod_{i:04}.rs"),
            0,
            payload.as_bytes(),
            true,
            None,
        )
        .unwrap();
    }
    vol_sync_checkpoint(&vol).unwrap();
    vol_snapshot(&vol, "main", "baseline-v1", SnapshotCreateOpts { pinned: true, ..Default::default() }).unwrap();
    set_durable_writes(&vol, true);

    let baseline_extents = vol.read().store.extents.len();
    assert_eq!(baseline_extents, 1000);

    // Fork 32 agent branches from baseline-v1 and verify ZERO new data extents created
    let t0 = Instant::now();
    for a in 0..32 {
        vol_fork_branch(
            &vol,
            "baseline-v1",
            &format!("agent-{a:02}"),
            BranchForkOpts { agent_id: Some(format!("agent-{a:02}")), ..Default::default() },
        )
        .unwrap();
    }
    let fork_32_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(vol.read().store.extents.len(), baseline_extents);
    println!("32-agent O(1) fork elapsed: {fork_32_ms:.2} ms (extents unchanged={baseline_extents})");

    // 32 threads concurrently mutate their own COW branches + reflink + delete
    let mut handles = Vec::new();
    for a in 0..32usize {
        let v = Arc::clone(&vol);
        handles.push(thread::spawn(move || {
            let br = format!("agent-{a:02}");
            let aid = Some(br.clone());
            // Overwrite 2 shared files via COW
            for k in 0..2 {
                let path = format!("/pkg_00/mod_{:04}.rs", k * 20);
                let body = format!("// modified by {br} iter {k}\n");
                vol_write_file(&v, &br, &path, 0, body.as_bytes(), false, aid.clone()).unwrap();
            }
            // Create 1 new agent-private file
            let priv_path = format!("/pkg_01/private_{a:02}.rs");
            vol_write_file(&v, &br, &priv_path, 0, format!("agent-{a:02}-secret").as_bytes(), true, aid.clone()).unwrap();
            // Reflink a shared baseline file inside branch (0 data bytes copied)
            vol_reflink(&v, &br, "/pkg_02/mod_0002.rs", &format!("/pkg_02/reflink_{a:02}.rs"), aid.clone()).unwrap();
            // Delete 1 file inside branch only
            vol_unlink(&v, &br, "/pkg_03/mod_0003.rs", aid).unwrap();
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // Verify 100% isolation across all 32 branches, main, and baseline-v1
    let main_mod0 = String::from_utf8(vol_read_file(&vol, "main", "/pkg_00/mod_0000.rs").unwrap()).unwrap();
    assert!(main_mod0.starts_with("// file 0000"));
    assert!(vol_read_file(&vol, "main", "/pkg_03/mod_0003.rs").is_ok());

    for a in 0..32usize {
        let br = format!("agent-{a:02}");
        let mod0 = String::from_utf8(vol_read_file(&vol, &br, "/pkg_00/mod_0000.rs").unwrap()).unwrap();
        assert!(mod0.contains(&format!("modified by {br}")));
        assert!(vol_read_file(&vol, &br, "/pkg_03/mod_0003.rs").is_err());
        let rl = vol_read_file(&vol, &br, &format!("/pkg_02/reflink_{a:02}.rs")).unwrap();
        assert_eq!(rl, vol_read_file(&vol, "baseline-v1", "/pkg_02/mod_0002.rs").unwrap());
        let g = vol.read();
        let info = inspect_branch(&g.store, &g.state, &br).unwrap();
        assert!(info.shared_bytes > 200_000);
        assert!(info.exclusive_cow_bytes < 4_096);
    }

    // Nested branch DAG: agent-00 -> agent-00-trial -> reset & promote
    vol_fork_branch(&vol, "agent-00", "agent-00-trial", BranchForkOpts::default()).unwrap();
    vol_write_file(&vol, "agent-00-trial", "/pkg_00/mod_0000.rs", 0, b"trial-exp", false, None).unwrap();
    {
        let mut g = vol.write();
        let rafs_engine::VolumeInner { store, state, .. } = &mut *g;
        reset_branch(store, state, "agent-00-trial").unwrap();
    }
    let after_reset = String::from_utf8(vol_read_file(&vol, "agent-00-trial", "/pkg_00/mod_0000.rs").unwrap()).unwrap();
    assert!(after_reset.contains("modified by agent-00"));

    vol_delete_branch(&vol, "agent-00-trial", false).unwrap();

    // Promote agent-01 onto main, then delete all 32 agent branches & verify clean reclaim + reopen
    {
        let mut g = vol.write();
        let rafs_engine::VolumeInner { store, state, .. } = &mut *g;
        let safety = promote_branch(store, state, "agent-01", "main", Some("orch".into())).unwrap();
        assert!(state.snapshots.contains_key(&safety));
    }
    for a in 0..32 {
        vol_delete_branch(&vol, &format!("agent-{a:02}"), false).unwrap();
    }
    vol_sync_checkpoint(&vol).unwrap();
    drop(vol);

    let (vol2, report) = open_volume_handle(&img).unwrap();
    assert!(!report.bad_tail_detected);
    let promoted = String::from_utf8(vol_read_file(&vol2, "main", "/pkg_00/mod_0000.rs").unwrap()).unwrap();
    assert!(promoted.contains("modified by agent-01"));
    let orig = String::from_utf8(vol_read_file(&vol2, "baseline-v1", "/pkg_00/mod_0000.rs").unwrap()).unwrap();
    assert!(orig.starts_with("// file 0000"));
    drop(vol2);
    let fsck = rafs_engine::run_fsck_image(&img).unwrap();
    assert!(fsck.ok, "fsck failed after 32-agent overlay test: {:?}", fsck);
}

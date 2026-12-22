use rafs_core::{GuardRule, GuardScope, QuotaPolicy, RafsError};
use rafs_engine::{
    add_guardrail, create_volume_handle, open_volume_handle, run_fsck_image, set_branch_quota,
    vol_create_file, vol_hardlink, vol_mkdir, vol_read_file, vol_reflink, vol_reflink_range,
    vol_rename, vol_rename_with_flags, vol_set_attrs, vol_stat, vol_sync_checkpoint, vol_truncate,
    vol_write_file, VolumeInner,
};
use tempfile::tempdir;

#[test]
fn r5_bug01_reflink_range_preserves_dst_tail_bytes_and_metadata() {
    let tmp = tempdir().unwrap();
    let img = tmp.path().join("r5_bug01.rafs");
    let h = create_volume_handle(&img, None, false).unwrap();

    // src: 5,000 bytes (1 full 4KiB block + 904-byte tail)
    let src_data: Vec<u8> = (0..5000usize).map(|i| ((i * 7 + 13) & 0xFF) as u8).collect();
    vol_write_file(&h, "main", "/src.bin", 0, &src_data, true, None).unwrap();
    vol_set_attrs(&h, "main", "/src.bin", Some(0o640), Some(1001), Some(2002), None, None).unwrap();

    // dst: 8,192 bytes filled with 0xCC, owned by uid=3003, gid=4004
    let dst_orig = vec![0xCCu8; 8192];
    vol_write_file(&h, "main", "/dst.bin", 0, &dst_orig, true, None).unwrap();
    vol_set_attrs(&h, "main", "/dst.bin", Some(0o600), Some(3003), Some(4004), None, None).unwrap();

    // Aligned copy_file_range of 5,000 bytes (full src) into start of 8,192-byte dst!
    let stats = vol_reflink_range(&h, "main", "/src.bin", 0, "/dst.bin", 0, 5000, None).unwrap();
    assert_eq!(stats.cloned_bytes, 5000);
    assert_eq!(stats.shared_blocks, 1);
    assert_eq!(stats.copied_edge_bytes, 904);

    let dst_after = vol_read_file(&h, "main", "/dst.bin").unwrap();
    assert_eq!(dst_after.len(), 8192);
    assert_eq!(&dst_after[..5000], &src_data[..], "copied range must match src");
    assert_eq!(
        &dst_after[5000..8192],
        &dst_orig[5000..8192],
        "R5-BUG-01: dst tail bytes after copied partial block must NEVER be zeroed"
    );

    let st_dst = vol_stat(&h, "main", "/dst.bin").unwrap();
    assert_eq!((st_dst.uid, st_dst.gid, st_dst.mode), (3003, 4004, 0o600));

    // Whole-file clone preserves src uid/gid with nlink=1
    vol_reflink(&h, "main", "/src.bin", "/clone.bin", None).unwrap();
    let st_cl = vol_stat(&h, "main", "/clone.bin").unwrap();
    assert_eq!((st_cl.uid, st_cl.gid, st_cl.nlink), (1001, 2002, 1));

    vol_sync_checkpoint(&h).unwrap();
    drop(h);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r5_bug02_truncate_preserves_uid_gid_nlink_and_rename_syncs_hardlink_nlink() {
    let tmp = tempdir().unwrap();
    let img = tmp.path().join("r5_bug02.rafs");
    let h = create_volume_handle(&img, None, false).unwrap();

    vol_write_file(&h, "main", "/a.bin", 0, &vec![0x55u8; 6000], true, None).unwrap();
    vol_set_attrs(&h, "main", "/a.bin", Some(0o640), Some(501), Some(601), None, None).unwrap();
    vol_hardlink(&h, "main", "/a.bin", "/b.bin", None).unwrap();
    assert_eq!(vol_stat(&h, "main", "/a.bin").unwrap().nlink, 2);
    assert_eq!(vol_stat(&h, "main", "/b.bin").unwrap().nlink, 2);

    // Truncate must preserve uid, gid, nlink!
    vol_truncate(&h, "main", "/a.bin", 2048, None).unwrap();
    let st_a = vol_stat(&h, "main", "/a.bin").unwrap();
    assert_eq!(st_a.size, 2048);
    assert_eq!((st_a.uid, st_a.gid, st_a.nlink), (501, 601, 2));

    // Rename overwriting hardlinked /a.bin must decrement surviving /b.bin nlink from 2 -> 1!
    vol_write_file(&h, "main", "/repl.bin", 0, b"replacement", true, None).unwrap();
    vol_rename(&h, "main", "/repl.bin", "/a.bin", None).unwrap();
    assert_eq!(vol_stat(&h, "main", "/b.bin").unwrap().nlink, 1);
    assert_eq!(vol_read_file(&h, "main", "/a.bin").unwrap(), b"replacement");

    vol_sync_checkpoint(&h).unwrap();
    drop(h);
    let (h2, _) = open_volume_handle(&img).unwrap();
    assert_eq!(vol_stat(&h2, "main", "/b.bin").unwrap().nlink, 1);
    drop(h2);
    assert!(run_fsck_image(&img).unwrap().ok);
}

#[test]
fn r5_bug06_create_existing_returns_already_exists_even_at_max_inodes_or_guardrailed() {
    let tmp = tempdir().unwrap();
    let img = tmp.path().join("r5_bug06.rafs");
    let h = create_volume_handle(&img, None, false).unwrap();

    vol_mkdir(&h, "main", "/eval", 0o755, false, None).unwrap();
    vol_write_file(&h, "main", "/eval/secret.txt", 0, b"readonly", true, None).unwrap();
    {
        let mut g = h.write();
        let VolumeInner { store, state, .. } = &mut *g;
        // Branch currently has 3 inodes: /, /eval, /eval/secret.txt
        set_branch_quota(
            store,
            state,
            "main",
            QuotaPolicy { max_exclusive_bytes: None, max_inodes: Some(3) },
        )
        .unwrap();
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "ro-eval".into(),
                scope: GuardScope::Volume,
                pattern: "/eval/**".into(),
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }

    // Existing file at max_inodes + under write guardrail must return AlreadyExists, NOT QuotaExceeded/PermissionDenied!
    let err = vol_create_file(&h, "main", "/eval/secret.txt", 0o644, None).unwrap_err();
    assert!(matches!(err, RafsError::AlreadyExists(_)), "expected AlreadyExists, got {err:?}");

    // New file at max_inodes must still be blocked by QuotaExceeded!
    let err_new = vol_create_file(&h, "main", "/new.txt", 0o644, None).unwrap_err();
    assert!(matches!(err_new, RafsError::QuotaExceeded { .. }), "expected QuotaExceeded, got {err_new:?}");
}

#[test]
fn r5_bug07_recursive_mkdir_enforces_total_inodes_and_rename_enforces_delete_guardrail() {
    let tmp = tempdir().unwrap();
    let img = tmp.path().join("r5_bug07.rafs");
    let h = create_volume_handle(&img, None, false).unwrap();

    vol_mkdir(&h, "main", "/prot", 0o755, false, None).unwrap();
    vol_write_file(&h, "main", "/prot/keep.txt", 0, b"keep", true, None).unwrap();
    vol_write_file(&h, "main", "/tmp.txt", 0, b"tmp", true, None).unwrap();

    {
        let mut g = h.write();
        let VolumeInner { store, state, .. } = &mut *g;
        // Currently 4 inodes: /, /prot, /prot/keep.txt, /tmp.txt -> allow only 2 more (max=6)
        set_branch_quota(
            store,
            state,
            "main",
            QuotaPolicy { max_exclusive_bytes: None, max_inodes: Some(6) },
        )
        .unwrap();
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "nodelete-keep".into(),
                scope: GuardScope::Volume,
                pattern: "/prot/keep.txt".into(),
                deny_write: false,
                deny_delete: true,
                deny_rename: false,
            },
        )
        .unwrap();
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "nowrite-ex".into(),
                scope: GuardScope::Volume,
                pattern: "/prot/nowrite.txt".into(),
                deny_write: true,
                deny_delete: false,
                deny_rename: false,
            },
        )
        .unwrap();
    }

    // mkdir -p /a/b/c needs 3 new inodes (4+3=7 > 6) -> MUST fail with QuotaExceeded!
    let e_mk = vol_mkdir(&h, "main", "/a/b/c", 0o755, true, None).unwrap_err();
    assert!(matches!(e_mk, RafsError::QuotaExceeded { .. }), "expected QuotaExceeded, got {e_mk:?}");

    // rename overwriting /prot/keep.txt must trigger deny_delete guardrail (PermissionDenied)!
    let e_ren = vol_rename(&h, "main", "/tmp.txt", "/prot/keep.txt", None).unwrap_err();
    assert!(matches!(e_ren, RafsError::GuardrailDenied { .. }), "expected GuardrailDenied, got {e_ren:?}");

    // RENAME_EXCHANGE involving /prot/nowrite.txt (deny_write=true, deny_rename=false) must be blocked!
    vol_write_file(&h, "main", "/other.txt", 0, b"o", true, None).unwrap();
    {
        let mut g = h.write();
        let VolumeInner { store, state, .. } = &mut *g;
        set_branch_quota(store, state, "main", QuotaPolicy::default()).unwrap();
    }
    // Create /prot/nowrite.txt by temporarily lifting guardrail isn't needed: test exchange against /prot/keep.txt?
    // Wait: /prot/nowrite.txt has deny_write=true, so create it on a path before adding rule, or test directly:
    let e_ex = vol_rename_with_flags(&h, "main", "/other.txt", "/prot/nowrite.txt", false, true, None).unwrap_err();
    assert!(matches!(e_ex, RafsError::GuardrailDenied { .. }), "expected GuardrailDenied on exchange, got {e_ex:?}");

    vol_sync_checkpoint(&h).unwrap();
    drop(h);
    assert!(run_fsck_image(&img).unwrap().ok);
}

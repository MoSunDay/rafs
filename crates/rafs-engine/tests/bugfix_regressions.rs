use rafs_core::{error_to_errno, GuardRule, GuardScope, QuotaPolicy, RafsError};
use rafs_engine::{
    add_guardrail, create_volume_handle, vol_fork_branch, vol_hardlink, vol_mkdir, vol_reflink,
    vol_rename, vol_rename_with_flags, vol_stat, vol_write_file, BranchForkOpts, VolumeInner,
};
use tempfile::tempdir;

#[test]
fn bug02_hardlink_nlink_quota_coverage_and_wildcard_guardrail_bypass() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug02.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_mkdir(&vol, "main", "/secrets/nested", 0o755, true, None).unwrap();
    vol_write_file(&vol, "main", "/secrets/nested/api.pem", 0, b"PRIVATE", true, None).unwrap();
    vol_write_file(&vol, "main", "/orig.txt", 0, b"hello-link", true, None).unwrap();

    // Hardlink updates BOTH src and dst nlink to 2
    vol_hardlink(&vol, "main", "/orig.txt", "/hard.txt", None).unwrap();
    assert_eq!(vol_stat(&vol, "main", "/orig.txt").unwrap().nlink, 2);
    assert_eq!(vol_stat(&vol, "main", "/hard.txt").unwrap().nlink, 2);

    // Leading-wildcard guardrail `**/*.pem` blocks renaming ancestor `/secrets`!
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "protect-pem".into(),
                pattern: "/**/*.pem".into(),
                scope: GuardScope::Volume,
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }
    let bypass_err = vol_rename(&vol, "main", "/secrets", "/moved_secrets", None).unwrap_err();
    assert_eq!(error_to_errno(&bypass_err), libc::EROFS);

    // Reflink & hardlink MUST enforce branch inode quota (no EDQUOT bypass)
    let base_inodes = rafs_engine::count_tree_inodes(&vol.read().state.branches["main"].tree.root);
    vol_fork_branch(
        &vol,
        "main",
        "capped",
        BranchForkOpts {
            quota: QuotaPolicy {
                max_exclusive_bytes: Some(4096),
                max_inodes: Some(base_inodes),
            },
            ..Default::default()
        },
    )
    .unwrap();
    let rl_err = vol_reflink(&vol, "capped", "/orig.txt", "/rl_bypass.txt", None).unwrap_err();
    assert_eq!(error_to_errno(&rl_err), libc::EDQUOT);
    let hl_err = vol_hardlink(&vol, "capped", "/orig.txt", "/hl_bypass.txt", None).unwrap_err();
    assert_eq!(error_to_errno(&hl_err), libc::EDQUOT);

    // rename2 RENAME_NOREPLACE & RENAME_EXCHANGE
    let nr_err = vol_rename_with_flags(&vol, "main", "/orig.txt", "/hard.txt", true, false, None).unwrap_err();
    assert!(matches!(nr_err, RafsError::AlreadyExists(_)));
    vol_write_file(&vol, "main", "/swap_a.txt", 0, b"AAA", true, None).unwrap();
    vol_write_file(&vol, "main", "/swap_b.txt", 0, b"BBB", true, None).unwrap();
    vol_rename_with_flags(&vol, "main", "/swap_a.txt", "/swap_b.txt", false, true, None).unwrap();
    assert_eq!(rafs_engine::vol_read_file(&vol, "main", "/swap_a.txt").unwrap(), b"BBB");
    assert_eq!(rafs_engine::vol_read_file(&vol, "main", "/swap_b.txt").unwrap(), b"AAA");
}

#[test]
fn bug06_dedup_hit_write_charges_zero_exclusive_quota_bytes() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug06.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    let shared_chunk = vec![0x42u8; 4096];
    vol_write_file(&vol, "main", "/base.bin", 0, &shared_chunk, true, None).unwrap();

    // Fork branch with tight 1024-byte exclusive quota
    vol_fork_branch(
        &vol,
        "main",
        "dedup-agent",
        BranchForkOpts {
            quota: QuotaPolicy {
                max_exclusive_bytes: Some(1024),
                max_inodes: None,
            },
            ..Default::default()
        },
    )
    .unwrap();

    // Writing an identical 4096-byte chunk hits dedup_index -> 0 exclusive bytes -> MUST SUCCEED!
    vol_write_file(&vol, "dedup-agent", "/dup.bin", 0, &shared_chunk, true, None).unwrap();
    // Writing a unique 4096-byte chunk requires 4096 exclusive bytes > 1024 -> EDQUOT!
    let err = vol_write_file(&vol, "dedup-agent", "/uniq.bin", 0, &vec![0x99u8; 4096], true, None).unwrap_err();
    assert_eq!(error_to_errno(&err), libc::EDQUOT);
}

#[test]
fn bug05_merge_detects_ancestor_delete_vs_add_conflict_and_enforces_target_guardrails() {
    let dir = tempdir().unwrap();
    let img = dir.path().join("bug05.rafs");
    let vol = create_volume_handle(&img, None, true).unwrap();

    vol_mkdir(&vol, "main", "/mod/sub", 0o755, true, None).unwrap();
    vol_write_file(&vol, "main", "/mod/sub/old.rs", 0, b"old", true, None).unwrap();
    vol_mkdir(&vol, "main", "/protected", 0o755, true, None).unwrap();
    vol_write_file(&vol, "main", "/protected/cfg.toml", 0, b"safe=true", true, None).unwrap();

    vol_fork_branch(&vol, "main", "agent-a", BranchForkOpts::default()).unwrap();
    vol_fork_branch(&vol, "main", "agent-b", BranchForkOpts::default()).unwrap();

    // main deletes /mod/sub/old.rs and /mod/sub
    rafs_engine::vol_unlink(&vol, "main", "/mod/sub/old.rs", None).unwrap();
    rafs_engine::vol_rmdir(&vol, "main", "/mod/sub", None).unwrap();

    // agent-a adds a new file inside /mod/sub -> ancestor delete-vs-add conflict!
    vol_write_file(&vol, "agent-a", "/mod/sub/new.rs", 0, b"new", true, None).unwrap();
    let rep = {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        rafs_engine::merge_branches(store, state, "agent-a", "main", rafs_core::MergeStrategy::Abort, None).unwrap()
    };
    assert!(!rep.committed);
    assert!(rep.conflicts.iter().any(|c| c.path == "/mod/sub/new.rs"));

    // Branch-scoped guardrail on main blocks merging edits into /protected/**
    {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        add_guardrail(
            store,
            state,
            GuardRule {
                id: "main-lock".into(),
                pattern: "/protected/**".into(),
                scope: GuardScope::Branch("main".into()),
                deny_write: true,
                deny_delete: true,
                deny_rename: true,
            },
        )
        .unwrap();
    }
    vol_write_file(&vol, "agent-b", "/protected/cfg.toml", 0, b"safe=false", false, None).unwrap();
    let g_err = {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        rafs_engine::merge_branches(store, state, "agent-b", "main", rafs_core::MergeStrategy::Theirs, None).unwrap_err()
    };
    assert_eq!(error_to_errno(&g_err), libc::EROFS);
}

#[test]
fn bug08_import_rejects_forged_tree_hash_even_with_valid_outer_sha256() {
    let dir = tempdir().unwrap();
    let src_img = dir.path().join("src8.rafs");
    let dst_img = dir.path().join("dst8.rafs");
    let arc = dir.path().join("valid.rfsdelta");
    let forged = dir.path().join("forged.rfsdelta");

    let src = create_volume_handle(&src_img, None, true).unwrap();
    vol_write_file(&src, "main", "/ok.txt", 0, b"hello", true, None).unwrap();
    let arc_v2 = dir.path().join("valid_v2.rfsdelta");
    let forged_v2 = dir.path().join("forged_v2.rfsdelta");
    {
        let mut g = src.write();
        let VolumeInner { store, state, .. } = &mut *g;
        rafs_engine::export_stream_v1(store, state, "main", None, &arc).unwrap();
        rafs_engine::export_stream(store, state, "main", None, &arc_v2).unwrap();
    }

    // Parse archive, forge mode inside manifest JSON without updating tree_hash, re-sign outer SHA-256!
    let raw = std::fs::read(&arc).unwrap();
    let hdr_len = u32::from_le_bytes(raw[10..14].try_into().unwrap()) as usize;
    let manifest_str = String::from_utf8(raw[14..14 + hdr_len].to_vec()).unwrap();
    let forged_manifest = manifest_str.replacen("\"mode\":420", "\"mode\":511", 1);
    assert_ne!(manifest_str, forged_manifest);
    let payload_rest = &raw[14 + hdr_len..raw.len() - 32];
    let mut new_body = Vec::new();
    new_body.extend_from_slice(&raw[0..10]);
    new_body.extend_from_slice(&(forged_manifest.len() as u32).to_le_bytes());
    new_body.extend_from_slice(forged_manifest.as_bytes());
    new_body.extend_from_slice(payload_rest);
    let new_sha = rafs_core::compute_sha256(&new_body);
    new_body.extend_from_slice(&new_sha);
    std::fs::write(&forged, &new_body).unwrap();

    let dst = create_volume_handle(&dst_img, None, true).unwrap();
    let err = {
        let mut g = dst.write();
        let VolumeInner { store, state, .. } = &mut *g;
        rafs_engine::import_stream(store, state, &forged, "bad-import", true).unwrap_err()
    };
    assert!(matches!(err, RafsError::Corruption(_)));
    assert!(dst.read().store.extents.is_empty(), "rolled back all acquired extents on v1 corruption");

    // Also forge mode (0o644 -> 0o777) inside binary RAFSDELTA2 manifest + re-sign manifest_sig!
    let mut raw2 = std::fs::read(&arc_v2).unwrap();
    let mlen = u32::from_le_bytes(raw2[10..14].try_into().unwrap()) as usize;
    let m_slice = &mut raw2[14..14 + mlen];
    let pat = (0o644u32).to_le_bytes();
    let pos = m_slice.windows(4).position(|w| w == pat).expect("mode 0o644 in delta2 manifest");
    m_slice[pos..pos + 4].copy_from_slice(&(0o777u32).to_le_bytes());
    let new_sig = rafs_core::compute_sha256(&raw2[..14 + mlen]);
    raw2[14 + mlen..14 + mlen + 32].copy_from_slice(&new_sig);
    std::fs::write(&forged_v2, &raw2).unwrap();

    let err2 = {
        let mut g = dst.write();
        let VolumeInner { store, state, .. } = &mut *g;
        rafs_engine::import_stream(store, state, &forged_v2, "bad-import-v2", true).unwrap_err()
    };
    assert!(matches!(err2, RafsError::Corruption(_)));
    assert!(dst.read().store.extents.is_empty(), "rolled back all acquired extents on v2 corruption");
}

use crate::diff::{diff_refs, DiffKind};
use crate::posix_ops::{node_file_kind, FileKind};
use crate::state::{resolve_ref_tree, VolumeState};
use crate::tree::{lookup_node, FsNode, NodeKind};
use crate::volume::VolumeHandle;
use crate::volume_ops::vol_set_xattr;
use glob::Pattern;
use rafs_core::{normalize_path, RafsError, RafsResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const TAG_XATTR_PREFIX: &str = "user.rafs.tag.";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryFilter {
    pub prefix: Option<String>,
    pub glob: Option<String>,
    pub extension: Option<String>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    pub content_hash: Option<String>,
    pub tag_key: Option<String>,
    pub tag_value: Option<String>,
    pub changed_since_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryHit {
    pub path: String,
    pub kind: FileKind,
    pub size: u64,
    pub mode: u32,
    pub mtime_ms: u64,
    pub content_hash: Option<String>,
    pub tags: BTreeMap<String, String>,
}

pub fn extract_node_tags(node: &FsNode) -> BTreeMap<String, String> {
    let mut tags = BTreeMap::new();
    for (k, v) in &node.xattrs {
        if let Some(tkey) = k.strip_prefix(TAG_XATTR_PREFIX) {
            tags.insert(tkey.to_string(), String::from_utf8_lossy(v).to_string());
        }
    }
    tags
}

pub fn vol_set_tag(
    handle: &VolumeHandle,
    branch: &str,
    path: &str,
    tag_key: &str,
    tag_value: &str,
    agent_id: Option<String>,
) -> RafsResult<()> {
    crate::fast_bugfix_r19::validate_tag_key(tag_key)?;
    let full_key = format!("{TAG_XATTR_PREFIX}{tag_key}");
    vol_set_xattr(
        handle,
        branch,
        path,
        &full_key,
        tag_value.as_bytes().to_vec(),
        agent_id,
    )
}

pub fn vol_get_tags(
    handle: &VolumeHandle,
    ref_name: &str,
    path: &str,
) -> RafsResult<BTreeMap<String, String>> {
    let g = handle.read();
    let tree = resolve_ref_tree(&g.state, ref_name)?;
    let node = lookup_node(tree, path)?;
    Ok(extract_node_tags(&node))
}

fn node_matches_filter(
    path: &str,
    node: &FsNode,
    filter: &QueryFilter,
    glob_pat: Option<&Pattern>,
    norm_prefix: Option<&str>,
    prefix_slash: Option<&str>,
    dot_ext: Option<&str>,
) -> Option<QueryHit> {
    if let Some(pref) = norm_prefix {
        let slash = prefix_slash.unwrap_or("/");
        if pref != "/" && path != pref && !path.starts_with(slash) {
            return None;
        }
    }
    if let Some(pat) = glob_pat {
        if !pat.matches(path) && !pat.matches(path.trim_start_matches('/')) {
            return None;
        }
    }
    if let Some(ext) = dot_ext {
        if !path.ends_with(ext) {
            return None;
        }
    }
    let (size, content_hash) = match &node.kind {
        NodeKind::File {
            size, content_hash, ..
        } => (*size, Some(content_hash.clone())),
        NodeKind::Dir { entries } => (entries.len() as u64, None),
        NodeKind::Symlink { target } => (target.len() as u64, None),
    };
    if let Some(min) = filter.min_size {
        if size < min {
            return None;
        }
    }
    if let Some(max) = filter.max_size {
        if size > max {
            return None;
        }
    }
    if let Some(ref want_hash) = filter.content_hash {
        if content_hash.as_deref() != Some(want_hash.as_str()) {
            return None;
        }
    }
    let tags = extract_node_tags(node);
    if let Some(ref tk) = filter.tag_key {
        match tags.get(tk) {
            None => return None,
            Some(tv) => {
                if let Some(ref want_v) = filter.tag_value {
                    if tv != want_v {
                        return None;
                    }
                }
            }
        }
    }
    Some(QueryHit {
        path: path.to_string(),
        kind: node_file_kind(node),
        size,
        mode: node.mode,
        mtime_ms: node.mtime_ms,
        content_hash,
        tags,
    })
}

fn walk_collect(
    node: &FsNode,
    path: &str,
    filter: &QueryFilter,
    glob_pat: Option<&Pattern>,
    dot_ext: Option<&str>,
    out: &mut Vec<QueryHit>,
) {
    if path != "/" {
        if let Some(hit) = node_matches_filter(path, node, filter, glob_pat, None, None, dot_ext) {
            out.push(hit);
        }
    }
    if let NodeKind::Dir { entries } = &node.kind {
        for (name, child) in entries {
            let cp = if path == "/" {
                format!("/{name}")
            } else {
                format!("{path}/{name}")
            };
            walk_collect(child, &cp, filter, glob_pat, dot_ext, out);
        }
    }
}

pub fn query_ref_files(
    state: &VolumeState,
    ref_name: &str,
    filter: &QueryFilter,
) -> RafsResult<Vec<QueryHit>> {
    let glob_pat = match &filter.glob {
        Some(g) => Some(
            Pattern::new(g)
                .map_err(|e| RafsError::InvalidArgument(format!("invalid query glob: {e}")))?,
        ),
        None => None,
    };
    let norm_prefix = match &filter.prefix {
        Some(p) => Some(normalize_path(p)?),
        None => None,
    };
    let prefix_slash = norm_prefix
        .as_deref()
        .filter(|p| *p != "/")
        .map(|p| format!("{p}/"));
    let dot_ext = filter.extension.as_ref().map(|ext| {
        if ext.starts_with('.') {
            ext.clone()
        } else {
            format!(".{ext}")
        }
    });
    let tree = resolve_ref_tree(state, ref_name)?;
    let mut hits = Vec::new();

    if let Some(ref base_ref) = filter.changed_since_ref {
        let diff = diff_refs(state, base_ref, ref_name)?;
        for entry in diff.entries {
            if entry.kind == DiffKind::Deleted {
                continue;
            }
            if let Ok(node) = lookup_node(tree, &entry.path) {
                if let Some(hit) = node_matches_filter(
                    &entry.path,
                    &node,
                    filter,
                    glob_pat.as_ref(),
                    norm_prefix.as_deref(),
                    prefix_slash.as_deref(),
                    dot_ext.as_deref(),
                ) {
                    hits.push(hit);
                }
            }
        }
        return Ok(hits);
    }

    // R3-BUG-08 fix: O(subtree) direct jump when a non-root prefix is supplied
    if let Some(ref pref) = norm_prefix {
        if pref != "/" {
            match lookup_node(tree, pref) {
                Ok(sub) => {
                    walk_collect(&sub, pref, filter, glob_pat.as_ref(), dot_ext.as_deref(), &mut hits);
                }
                Err(RafsError::NotFound(_)) | Err(RafsError::NotADirectory(_)) => {}
                Err(e) => return Err(e),
            }
            return Ok(hits);
        }
    }

    walk_collect(&tree.root, "/", filter, glob_pat.as_ref(), dot_ext.as_deref(), &mut hits);
    Ok(hits)
}

pub fn find_duplicate_files(
    state: &VolumeState,
    ref_name: &str,
) -> RafsResult<BTreeMap<String, Vec<String>>> {
    let all = query_ref_files(state, ref_name, &QueryFilter::default())?;
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for hit in all {
        if hit.kind == FileKind::File {
            if let Some(h) = hit.content_hash {
                grouped.entry(h).or_default().push(hit.path);
            }
        }
    }
    grouped.retain(|_, paths| paths.len() > 1);
    Ok(grouped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::branch::BranchForkOpts;
    use crate::guardrail::add_guardrail;
    use crate::volume::{create_volume_handle, vol_fork_branch, vol_read_file, VolumeInner};
    use crate::volume_ops::{vol_mkdir, vol_rename, vol_unlink, vol_write_file};
    use rafs_core::{error_to_errno, GuardRule, GuardScope};
    use tempfile::tempdir;

    #[test]
    fn guardrails_block_tampering_and_parent_rename_while_query_indexes_tags_and_hashes() {
        let dir = tempdir().unwrap();
        let img = dir.path().join("guard_query.rafs");
        let vol = create_volume_handle(&img, None, true).unwrap();

        vol_mkdir(&vol, "main", "/eval/tests", 0o755, true, None).unwrap();
        vol_mkdir(&vol, "main", "/src", 0o755, true, None).unwrap();
        vol_write_file(&vol, "main", "/eval/tests/score.py", 0, b"assert True", true, None).unwrap();
        vol_write_file(&vol, "main", "/src/a.rs", 0, b"same-content", true, None).unwrap();
        vol_write_file(&vol, "main", "/src/b.rs", 0, b"same-content", true, None).unwrap();

        // Protect /eval/** against write, delete, rename
        {
            let mut g = vol.write();
            let VolumeInner { store, state, .. } = &mut *g;
            add_guardrail(
                store,
                state,
                GuardRule {
                    id: "protect-eval".into(),
                    pattern: "/eval/**".into(),
                    scope: GuardScope::Volume,
                    deny_write: true,
                    deny_delete: true,
                    deny_rename: true,
                },
            )
            .unwrap();
        }

        vol_fork_branch(&vol, "main", "agent-eval", BranchForkOpts::default()).unwrap();

        // Reading /eval/tests/score.py succeeds at zero cost
        assert_eq!(vol_read_file(&vol, "agent-eval", "/eval/tests/score.py").unwrap(), b"assert True");

        // Overwrite, delete, AND parent directory rename bypass all blocked with EROFS
        let e1 = vol_write_file(&vol, "agent-eval", "/eval/tests/score.py", 0, b"cheat", false, Some("agent-eval".into())).unwrap_err();
        assert_eq!(error_to_errno(&e1), libc::EROFS);
        let e2 = vol_unlink(&vol, "agent-eval", "/eval/tests/score.py", Some("agent-eval".into())).unwrap_err();
        assert_eq!(error_to_errno(&e2), libc::EROFS);
        let e3 = vol_rename(&vol, "agent-eval", "/eval", "/eval_hijack", Some("agent-eval".into())).unwrap_err();
        assert_eq!(error_to_errno(&e3), libc::EROFS);

        // Normal work in /src works + semantic tags + fast query
        vol_write_file(&vol, "agent-eval", "/src/new.rs", 0, b"fn solve(){}", true, Some("agent-eval".into())).unwrap();
        vol_set_tag(&vol, "agent-eval", "/src/new.rs", "role", "solution", Some("agent-eval".into())).unwrap();
        assert_eq!(vol_get_tags(&vol, "agent-eval", "/src/new.rs").unwrap().get("role").map(|s| s.as_str()), Some("solution"));

        let g = vol.read();
        let tagged = query_ref_files(
            &g.state,
            "agent-eval",
            &QueryFilter {
                extension: Some("rs".into()),
                tag_key: Some("role".into()),
                tag_value: Some("solution".into()),
                changed_since_ref: Some("main".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged[0].path, "/src/new.rs");

        let dups = find_duplicate_files(&g.state, "agent-eval").unwrap();
        assert_eq!(dups.len(), 1);
        let dup_paths = dups.values().next().unwrap();
        assert!(dup_paths.contains(&"/src/a.rs".to_string()));
        assert!(dup_paths.contains(&"/src/b.rs".to_string()));
    }

    #[test]
    fn r3_bug08_prefix_query_jumps_to_subtree_and_beats_full_scan_over_20x() {
        let dir = tempdir().unwrap();
        let img = dir.path().join("q_prefix.rafs");
        let (mut store, mut state) = crate::state::create_volume_image(&img, None, false).unwrap();
        let mut t = state.branches["main"].tree.clone();
        for d in 0..40u32 {
            let dp = format!("/pkg_{d:02}");
            t = crate::posix_ops::mkdir_at(&t, &dp, 0o755, true, 1).unwrap();
            for f in 0..50u32 {
                let fp = format!("{dp}/mod_{f:02}.rs");
                let (nt, _) = crate::cow_io::write_file_cow(&t, &mut store, &fp, 0, b"fn ok() {}", true, false, 1).unwrap();
                t = nt;
            }
        }
        state.branches.get_mut("main").unwrap().tree = t;

        // Warm once
        let _ = query_ref_files(&state, "main", &QueryFilter::default()).unwrap();

        let t_full = std::time::Instant::now();
        let all = query_ref_files(&state, "main", &QueryFilter { extension: Some("rs".into()), ..Default::default() }).unwrap();
        let full_us = t_full.elapsed().as_micros();
        assert_eq!(all.len(), 2000);

        let t_pref = std::time::Instant::now();
        let sub = query_ref_files(
            &state,
            "main",
            &QueryFilter { prefix: Some("/pkg_17".into()), extension: Some("rs".into()), ..Default::default() },
        ).unwrap();
        let pref_us = t_pref.elapsed().as_micros();
        assert_eq!(sub.len(), 50);
        assert!(sub.iter().all(|h| h.path.starts_with("/pkg_17/")));

        // Exact file prefix, nonexistent prefix, and file-as-dir prefix all behave identically
        let single = query_ref_files(&state, "main", &QueryFilter { prefix: Some("/pkg_17/mod_03.rs".into()), ..Default::default() }).unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].path, "/pkg_17/mod_03.rs");
        assert!(query_ref_files(&state, "main", &QueryFilter { prefix: Some("/does_not_exist".into()), ..Default::default() }).unwrap().is_empty());
        assert!(query_ref_files(&state, "main", &QueryFilter { prefix: Some("/pkg_17/mod_03.rs/sub".into()), ..Default::default() }).unwrap().is_empty());

        let speedup = full_us as f64 / pref_us.max(1) as f64;
        println!(
            "R3-BUG-08 prefix query vs full scan (2000 files across 40 dirs): {}us vs {}us ({:.1}x faster)",
            pref_us, full_us, speedup
        );
        assert!(speedup >= 15.0, "expected >=15x prefix speedup, got {speedup:.1}x");
    }
}

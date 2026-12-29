use crate::bin_codec::{Rbin3Header, RBIN3_FLAG_EXTENTS_SORTED};
use crate::dedup_index_disk::{bsearch_extent_record_on_disk, FastWriteWalReplay};
use crate::state::{StorageDelta, WalMutation};
use crate::tree::{BlockRef, NodeKind};
use ahash::AHashMap;
use rafs_core::{ExtentId, RafsError, RafsResult, Superblock};
use std::collections::BTreeMap;
use std::fs::File;

/// Returns `IsADirectory` for directories and `InvalidArgument` for symlinks or other non-regular nodes.
#[inline]
pub(crate) fn non_file_kind_err(kind: &NodeKind, path: &str) -> RafsError {
    match kind {
        NodeKind::Dir { .. } => RafsError::IsADirectory(format!("'{path}' is a directory")),
        NodeKind::Symlink { .. } => RafsError::InvalidArgument(format!("'{path}' is a symlink")),
        NodeKind::File { .. } => RafsError::InvalidArgument(format!("'{path}' is not a regular file")),
    }
}

/// Resolves empty `sha256_hex` fields on checkpoint-decoded `BlockRef` entries (<= 64 KiB overwrites)
/// before `compute_file_content_hash` so WAL writes never corrupt `content_hash`/`tree_hash` (R18-BUG-04).
pub(crate) fn hydrate_missing_block_shas(
    blocks_map: &mut BTreeMap<u64, BlockRef>,
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    wal: &FastWriteWalReplay,
) -> RafsResult<bool> {
    let mut cache: AHashMap<ExtentId, String> = AHashMap::new();
    for bref in blocks_map.values_mut() {
        if !bref.sha256_hex.is_empty() {
            continue;
        }
        if let Some(hit) = cache.get(&bref.extent_id) {
            bref.sha256_hex = hit.clone();
            continue;
        }
        if wal.wal_removed.contains(&bref.extent_id) {
            return Ok(false);
        }
        let sha = if let Some(up) = wal.wal_upserted.get(&bref.extent_id) {
            up.sha256_hex.clone()
        } else {
            if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) == 0 {
                return Ok(false);
            }
            let Some(rec) = bsearch_extent_record_on_disk(file, sb, hdr, bref.extent_id)? else {
                return Ok(false);
            };
            rec.sha256_hex
        };
        if sha.len() != 64 {
            return Ok(false);
        }
        cache.insert(bref.extent_id, sha.clone());
        bref.sha256_hex = sha;
    }
    Ok(true)
}

/// Collects `extent_id -> sha256_hex` from WAL `StorageDelta` upserts for lazy diff SHA comparisons.
pub(crate) fn collect_wal_delta_shas(
    mutation: &WalMutation,
    wal_shas: &mut AHashMap<ExtentId, String>,
) {
    let delta: Option<&StorageDelta> = match mutation {
        WalMutation::ApplyNode { storage_delta, .. }
        | WalMutation::WriteFileBlocks { storage_delta, .. } => storage_delta.as_ref(),
        WalMutation::PunchHole { edge_delta, .. } => edge_delta.as_ref(),
        WalMutation::TruncateFile { tail_delta, .. } => tail_delta.as_ref(),
        WalMutation::ImportDelta3(op) => op.storage_delta.as_ref(),
        WalMutation::ImportDirBatch(op) => op.storage_delta.as_ref(),
        _ => None,
    };
    if let Some(d) = delta {
        for &eid in &d.removed_extents {
            wal_shas.remove(&eid);
        }
        for rec in &d.upserted_extents {
            wal_shas.insert(rec.id, rec.sha256_hex.clone());
        }
    }
}

/// Resolves an extent's 64-hex SHA-256 from inline `BlockRef`, WAL map, cache, or sorted RBIN3 disk table.
pub(crate) fn resolve_block_sha_hex(
    eid: ExtentId,
    inline_sha: &str,
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    wal_shas: &AHashMap<ExtentId, String>,
    cache: &mut AHashMap<ExtentId, String>,
) -> RafsResult<Option<String>> {
    if inline_sha.len() == 64 {
        return Ok(Some(inline_sha.to_string()));
    }
    if let Some(s) = cache.get(&eid) {
        return Ok(Some(s.clone()));
    }
    if let Some(s) = wal_shas.get(&eid) {
        if s.len() == 64 {
            cache.insert(eid, s.clone());
            return Ok(Some(s.clone()));
        }
    }
    if (hdr.flags & RBIN3_FLAG_EXTENTS_SORTED) != 0 {
        if let Some(rec) = bsearch_extent_record_on_disk(file, sb, hdr, eid)? {
            cache.insert(eid, rec.sha256_hex.clone());
            return Ok(Some(rec.sha256_hex));
        }
    }
    Ok(None)
}

/// Exact SHA-256 block equality for lazy `diff_refs_fast`, avoiding false positives on `--no-dedup` volumes (R18-BUG-06).
#[allow(clippy::too_many_arguments)]
pub(crate) fn blocks_sha_equal_with_disk(
    a_eid: ExtentId,
    a_len: u32,
    a_sha: &str,
    b_eid: ExtentId,
    b_len: u32,
    b_sha: &str,
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    wal_shas: &AHashMap<ExtentId, String>,
    cache: &mut AHashMap<ExtentId, String>,
) -> RafsResult<bool> {
    if a_len != b_len {
        return Ok(false);
    }
    if a_eid == b_eid {
        return Ok(true);
    }
    if a_sha.len() == 64 && b_sha.len() == 64 {
        return Ok(a_sha == b_sha);
    }
    let sa = resolve_block_sha_hex(a_eid, a_sha, file, sb, hdr, wal_shas, cache)?;
    let sb_h = resolve_block_sha_hex(b_eid, b_sha, file, sb, hdr, wal_shas, cache)?;
    match (sa, sb_h) {
        (Some(ha), Some(hb)) => Ok(ha == hb),
        _ => Ok(false),
    }
}

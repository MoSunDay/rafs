use crate::bin_codec::{parse_rbin3_header, BinTailV2, Rbin3Header, RBIN3_HEADER_SIZE, RBIN3_MAGIC};
use crate::bin_wire::read_bytes;
use crate::dir_hash::DirAccCache;
use crate::state::{BranchRecord, SnapshotRecord, VolumeState};
use crate::tree::{BlockMap, ChunkHashCache, FsNode, FsTree, NodeKind};
use crate::tree_reader::{try_replay_wal_tree_only, BlkSliceMap};
use crate::wal_codec::decode_wal_mutation;
use rafs_core::{compute_crc32c, hash_to_hex, RafsError, RafsResult, Superblock};
use rafs_storage::{read_exact_at, scan_wal_records};
use std::collections::BTreeMap;
use std::fs::File;
use std::sync::Arc;

const SKIP_WIN: usize = 64 * 1024;

struct WinCursor<'a> {
    file: &'a File,
    abs: u64,
    end: u64,
    buf: Vec<u8>,
    buf_base: u64,
}

fn wc_new(file: &File, start: u64, end: u64) -> WinCursor<'_> {
    WinCursor { file, abs: start, end, buf: Vec::new(), buf_base: 0 }
}

fn wc_read_slice<'a>(c: &'a mut WinCursor<'_>, n: usize) -> RafsResult<&'a [u8]> {
    let n64 = n as u64;
    if c.abs.saturating_add(n64) > c.end {
        return Err(RafsError::Corruption("rbin3 skip-reader unexpected EOF".into()));
    }
    if c.abs < c.buf_base || c.abs + n64 > c.buf_base + c.buf.len() as u64 {
        let want = (c.end - c.abs).min((SKIP_WIN as u64).max(n64)) as usize;
        c.buf.resize(want, 0);
        read_exact_at(c.file, c.abs, &mut c.buf)?;
        c.buf_base = c.abs;
    }
    let rel = (c.abs - c.buf_base) as usize;
    c.abs += n64;
    Ok(&c.buf[rel..rel + n])
}

fn wc_u8(c: &mut WinCursor<'_>) -> RafsResult<u8> { Ok(wc_read_slice(c, 1)?[0]) }
fn wc_u32(c: &mut WinCursor<'_>) -> RafsResult<u32> { Ok(u32::from_le_bytes(wc_read_slice(c, 4)?.try_into().unwrap())) }
fn wc_u64(c: &mut WinCursor<'_>) -> RafsResult<u64> { Ok(u64::from_le_bytes(wc_read_slice(c, 8)?.try_into().unwrap())) }
fn wc_hash_hex(c: &mut WinCursor<'_>) -> RafsResult<String> {
    let mut raw = [0u8; 32];
    raw.copy_from_slice(wc_read_slice(c, 32)?);
    Ok(hash_to_hex(&raw))
}
fn wc_bytes(c: &mut WinCursor<'_>) -> RafsResult<Vec<u8>> {
    let n = wc_u32(c)? as usize;
    Ok(wc_read_slice(c, n)?.to_vec())
}
fn wc_string(c: &mut WinCursor<'_>) -> RafsResult<String> {
    String::from_utf8(wc_bytes(c)?).map_err(|_| RafsError::Corruption("rbin3 invalid utf8".into()))
}

fn read_node_skip_blocks(c: &mut WinCursor<'_>, nodes: &[Arc<FsNode>]) -> RafsResult<FsNode> {
    let tree_hash = wc_hash_hex(c)?;
    let inode_id = wc_u64(c)?;
    let mode = wc_u32(c)?;
    let uid = wc_u32(c)?;
    let gid = wc_u32(c)?;
    let ctime_ms = wc_u64(c)?;
    let mtime_ms = wc_u64(c)?;
    let nlink = wc_u32(c)?;
    let xattr_count = wc_u32(c)? as usize;
    let mut xattrs = BTreeMap::new();
    for _ in 0..xattr_count {
        let k = wc_string(c)?;
        let v = wc_bytes(c)?;
        xattrs.insert(k, v);
    }
    let kind = match wc_u8(c)? {
        0 => {
            let size = wc_u64(c)?;
            let content_hash = wc_hash_hex(c)?;
            let blk_count = wc_u32(c)?;
            let skip = (blk_count as u64)
                .checked_mul(20)
                .ok_or_else(|| RafsError::Corruption("rbin3 block count overflow".into()))?;
            if c.abs.saturating_add(skip) > c.end {
                return Err(RafsError::Corruption("rbin3 blocks exceed nodes section".into()));
            }
            // Zero-copy skip: advance offset without preading megabytes of BlockRefs!
            c.abs += skip;
            NodeKind::File { size, blocks: BlockMap::new(), content_hash }
        }
        1 => {
            let ent_count = wc_u32(c)? as usize;
            let mut entries = BTreeMap::new();
            for _ in 0..ent_count {
                let name = wc_string(c)?;
                let cidx = wc_u32(c)? as usize;
                let child = nodes
                    .get(cidx)
                    .ok_or_else(|| RafsError::Corruption(format!("rbin3 child idx {cidx} out of bounds")))?;
                entries.insert(name, Arc::clone(child));
            }
            NodeKind::Dir { entries }
        }
        2 => NodeKind::Symlink { target: wc_string(c)? },
        other => return Err(RafsError::Corruption(format!("unknown rbin3 kind {other}"))),
    };
    Ok(FsNode {
        inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink, xattrs, kind, tree_hash,
        chunk_hashes: ChunkHashCache::default(), dir_acc: DirAccCache::default(),
    })
}

/// Fast RBIN3 tree loader that skips large file BlockRef arrays via cursor seek instead of
/// allocating/preading megabytes of unused BlockRef wire bytes.
pub(crate) fn read_rbin3_trees_skip_blocks(
    file: &File,
    sb: &Superblock,
) -> RafsResult<Option<(Rbin3Header, VolumeState, (u64, u64, u64))>> {
    if sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 { return Ok(None); }
    let mut hdr_buf = [0u8; RBIN3_HEADER_SIZE];
    read_exact_at(file, sb.checkpoint_offset, &mut hdr_buf)?;
    if &hdr_buf[..5] != RBIN3_MAGIC { return Ok(None); }
    let hdr = parse_rbin3_header(&hdr_buf)?;
    if hdr.nodes_off < hdr.extents_off || hdr.nodes_off > hdr.tail_off {
        return Err(RafsError::Corruption("rbin3 nodes_off out of order".into()));
    }
    let tail_end = (hdr.tail_off as u64)
        .checked_add(hdr.tail_byte_len as u64)
        .ok_or_else(|| RafsError::Corruption("rbin3 tail offset overflow".into()))?;
    if tail_end > sb.checkpoint_len || hdr.tail_byte_len < 4 {
        return Err(RafsError::Corruption("rbin3 tail out of checkpoint bounds".into()));
    }
    let mut tail_buf = vec![0u8; hdr.tail_byte_len as usize];
    read_exact_at(file, sb.checkpoint_offset + hdr.tail_off as u64, &mut tail_buf)?;
    if compute_crc32c(&tail_buf) != hdr.tail_crc32c {
        return Err(RafsError::Corruption("rbin3 tail crc mismatch".into()));
    }
    let mut tpos = 0usize;
    let tail: BinTailV2 = serde_json::from_slice(read_bytes(&tail_buf, &mut tpos)?)?;

    let nodes_abs = sb.checkpoint_offset + hdr.nodes_off as u64;
    let tail_abs = sb.checkpoint_offset + hdr.tail_off as u64;
    let mut cur = wc_new(file, nodes_abs, tail_abs);
    let node_count = wc_u32(&mut cur)? as usize;
    let mut nodes: Vec<Arc<FsNode>> = Vec::with_capacity(node_count);
    for _ in 0..node_count {
        nodes.push(Arc::new(read_node_skip_blocks(&mut cur, &nodes)?));
    }
    if cur.abs != tail_abs {
        return Err(RafsError::Corruption("rbin3 skip-reader nodes length mismatch".into()));
    }
    let mut branches = BTreeMap::new();
    for (name, pb) in tail.branches {
        let root = nodes.get(pb.root_idx as usize)
            .ok_or_else(|| RafsError::Corruption("rbin3 branch root_idx out of bounds".into()))?;
        branches.insert(name, BranchRecord {
            meta: pb.meta,
            tree: FsTree { root: Arc::clone(root), next_inode_id: pb.next_inode_id },
            ancestor_snapshots: pb.ancestor_snapshots,
            overlay_base_snap: pb.overlay_base_snap,
            own_extents: pb.own_extents.into_iter().collect(),
            usage_cache: None,
        });
    }
    let mut snapshots = BTreeMap::new();
    for (name, ps) in tail.snapshots {
        let root = nodes.get(ps.root_idx as usize)
            .ok_or_else(|| RafsError::Corruption("rbin3 snapshot root_idx out of bounds".into()))?;
        snapshots.insert(name, SnapshotRecord {
            meta: ps.meta,
            tree: FsTree { root: Arc::clone(root), next_inode_id: ps.next_inode_id },
            overlay_base_snap: ps.overlay_base_snap,
            own_extents: ps.own_extents.into_iter().collect(),
            cached_inode_count: ps.cached_inode_count,
        });
    }
    let head = (tail.next_extent_id, tail.dedup_hits, tail.dedup_saved_bytes);
    Ok(Some((
        hdr,
        VolumeState {
            branches, snapshots, checkpoints: tail.checkpoints, guardrails: tail.guardrails,
            audit_log: tail.audit_log, health: tail.health,
            next_snapshot_seq: tail.next_snapshot_seq, next_audit_seq: tail.next_audit_seq,
            content_seq: tail.content_seq, dedup_enabled: tail.dedup_enabled,
        },
        head,
    )))
}

/// Resolve a branch's current Merkle root hash via zero-copy block-skipping RBIN3 + WAL replay.
pub(crate) fn resolve_branch_root_hash_from_tree(
    file: &File,
    sb: &Superblock,
    branch: &str,
) -> RafsResult<Option<String>> {
    if sb.wal_fenced {
        return Ok(None);
    }
    let Some((_, mut state, _)) = read_rbin3_trees_skip_blocks(file, sb)? else {
        return Ok(None);
    };
    let scan = scan_wal_records(file, sb)?;
    if scan.bad_tail_detected {
        return Ok(None);
    }
    for rec in scan.records {
        let Ok(mutation) = decode_wal_mutation(&rec.payload) else {
            return Ok(None);
        };
        if !try_replay_wal_tree_only(&mut state, mutation, None)? {
            return Ok(None);
        }
    }
    Ok(state.branches.get(branch).map(|b| b.tree.root.tree_hash.clone()))
}

/// Collect lazy RBIN3 block-slice entries for a subtree before cloning it into another tree.
pub(crate) fn collect_subtree_blk_slices(
    node: &Arc<FsNode>,
    prefix: &str,
    slices: &BlkSliceMap,
    out: &mut Vec<(String, crate::tree_reader::LazyBlockRef)>,
) {
    if let Some(sl) = slices.get(&Arc::as_ptr(node)) {
        out.push((prefix.to_string(), sl.clone()));
    }
    if let NodeKind::Dir { entries } = &node.kind {
        for (name, child) in entries {
            let cp = if prefix == "/" {
                format!("/{name}")
            } else {
                format!("{prefix}/{name}")
            };
            collect_subtree_blk_slices(child, &cp, slices, out);
        }
    }
}

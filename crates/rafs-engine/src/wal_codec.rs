use crate::dir_hash::DirAccCache;
use crate::bin_wire::{
    push_bytes, push_hash32, push_u32, push_u64, read_bytes, read_extent_wire, read_hash32_hex,
    read_string, read_u32, read_u64, read_u8, write_extent_wire,
};
use crate::state::{MetaPolicyOp, StorageDelta, WalMutation};
use crate::tree::{BlockRef, ChunkHashCache, FsNode, NodeKind};
use rafs_core::{AuditEvent, AuditOp, CheckpointMeta, ExtentId, RafsError, RafsResult, SnapshotMeta};
use rafs_storage::FreeSlot;
use std::collections::BTreeMap;
use std::sync::Arc;

pub const RWAL2_MAGIC: &[u8; 5] = b"RWAL2";
const TAG_WRITE_FILE_BLOCKS: u8 = 1;
const TAG_APPLY_NODE: u8 = 2;
const TAG_SET_NODE_META: u8 = 3;
const TAG_RENAME_PATH: u8 = 4;
const TAG_HARDLINK: u8 = 5;
const TAG_CREATE_CHECKPOINT: u8 = 6;
const TAG_REFLINK_RANGE: u8 = 7;
const TAG_TRUNCATE_FILE: u8 = 8;
const TAG_META_POLICY: u8 = 9;
const TAG_PUNCH_HOLE: u8 = 10;
const TAG_IMPORT_DELTA3: u8 = 11;
const TAG_IMPORT_DIR_BATCH: u8 = 12;

const AUDIT_OPS: [AuditOp; 28] = [
    AuditOp::Write, AuditOp::Create, AuditOp::Truncate, AuditOp::Mkdir, AuditOp::Unlink,
    AuditOp::Rmdir, AuditOp::Rename, AuditOp::Symlink, AuditOp::Hardlink, AuditOp::Chmod,
    AuditOp::SetXattr, AuditOp::Reflink, AuditOp::SnapshotCreate, AuditOp::SnapshotDelete,
    AuditOp::BranchFork, AuditOp::BranchDelete, AuditOp::BranchReset, AuditOp::BranchPromote,
    AuditOp::Merge, AuditOp::Rollback, AuditOp::CheckpointCreate, AuditOp::CheckpointRestore,
    AuditOp::QuotaExceeded, AuditOp::GuardrailDenied, AuditOp::LeaseExpiredReap,
    AuditOp::ScrubCorruption, AuditOp::Export, AuditOp::Import,
];

fn audit_op_to_u8(op: &AuditOp) -> u8 {
    AUDIT_OPS.iter().position(|x| x == op).unwrap_or(0) as u8
}

fn u8_to_audit_op(b: u8) -> RafsResult<AuditOp> {
    AUDIT_OPS
        .get(b as usize)
        .cloned()
        .ok_or_else(|| RafsError::Corruption(format!("invalid rwal2 audit op {b}")))
}

fn push_opt_str(out: &mut Vec<u8>, s: &Option<String>) {
    match s {
        Some(v) => { out.push(1); push_bytes(out, v.as_bytes()); }
        None => out.push(0),
    }
}

fn read_opt_str(buf: &[u8], pos: &mut usize) -> RafsResult<Option<String>> {
    match read_u8(buf, pos)? {
        0 => Ok(None),
        1 => Ok(Some(read_string(buf, pos)?)),
        x => Err(RafsError::Corruption(format!("invalid rwal2 opt flag {x}"))),
    }
}

fn push_xattrs(out: &mut Vec<u8>, xattrs: &BTreeMap<String, Vec<u8>>) {
    push_u32(out, xattrs.len() as u32);
    for (k, v) in xattrs {
        push_bytes(out, k.as_bytes());
        push_bytes(out, v);
    }
}

fn read_xattrs(buf: &[u8], pos: &mut usize) -> RafsResult<BTreeMap<String, Vec<u8>>> {
    let n = read_u32(buf, pos)? as usize;
    let mut out = BTreeMap::new();
    for _ in 0..n {
        out.insert(read_string(buf, pos)?, read_bytes(buf, pos)?.to_vec());
    }
    Ok(out)
}

fn push_block_ref(out: &mut Vec<u8>, idx: u64, bref: &BlockRef) -> RafsResult<()> {
    push_u64(out, idx);
    push_u64(out, bref.extent_id);
    push_u32(out, bref.len);
    push_hash32(out, &bref.sha256_hex)
}

fn read_block_ref(buf: &[u8], pos: &mut usize) -> RafsResult<(u64, BlockRef)> {
    let idx = read_u64(buf, pos)?;
    let extent_id = read_u64(buf, pos)?;
    let len = read_u32(buf, pos)?;
    let sha256_hex = read_hash32_hex(buf, pos)?;
    Ok((idx, BlockRef { extent_id, len, sha256_hex }))
}

fn push_audit_opt(out: &mut Vec<u8>, audit: &Option<AuditEvent>) {
    let Some(ev) = audit else { out.push(0); return; };
    out.push(1);
    push_u64(out, ev.seq);
    push_u64(out, ev.ts_ms);
    push_bytes(out, ev.branch.as_bytes());
    push_opt_str(out, &ev.agent_id);
    out.push(audit_op_to_u8(&ev.op));
    push_opt_str(out, &ev.path);
    push_opt_str(out, &ev.old_hash);
    push_opt_str(out, &ev.new_hash);
    push_bytes(out, ev.detail.as_bytes());
}

fn read_audit_opt(buf: &[u8], pos: &mut usize) -> RafsResult<Option<AuditEvent>> {
    match read_u8(buf, pos)? {
        0 => Ok(None),
        1 => Ok(Some(AuditEvent {
            seq: read_u64(buf, pos)?,
            ts_ms: read_u64(buf, pos)?,
            branch: read_string(buf, pos)?,
            agent_id: read_opt_str(buf, pos)?,
            op: u8_to_audit_op(read_u8(buf, pos)?)?,
            path: read_opt_str(buf, pos)?,
            old_hash: read_opt_str(buf, pos)?,
            new_hash: read_opt_str(buf, pos)?,
            detail: read_string(buf, pos)?,
        })),
        x => Err(RafsError::Corruption(format!("invalid rwal2 audit flag {x}"))),
    }
}

fn push_storage_delta_opt(out: &mut Vec<u8>, delta: &Option<StorageDelta>) -> RafsResult<()> {
    let Some(d) = delta else { out.push(0); return Ok(()); };
    out.push(if d.refcount_deltas.is_empty() { 1 } else { 2 });
    push_u32(out, d.upserted_extents.len() as u32);
    for rec in &d.upserted_extents { write_extent_wire(out, rec)?; }
    push_u32(out, d.removed_extents.len() as u32);
    for &eid in &d.removed_extents { push_u64(out, eid); }
    match &d.free_slots {
        None => out.push(0),
        Some(slots) => {
            out.push(1);
            push_u32(out, slots.len() as u32);
            for s in slots { push_u64(out, s.offset); push_u64(out, s.alloc_len); }
        }
    }
    push_u64(out, d.next_extent_id);
    push_u64(out, d.dedup_hits);
    push_u64(out, d.dedup_saved_bytes);
    if !d.refcount_deltas.is_empty() {
        push_u32(out, d.refcount_deltas.len() as u32);
        for &(eid, delta) in &d.refcount_deltas {
            push_u64(out, eid);
            push_u64(out, delta as u64);
        }
    }
    Ok(())
}

fn read_storage_delta_opt(buf: &[u8], pos: &mut usize) -> RafsResult<Option<StorageDelta>> {
    match read_u8(buf, pos)? {
        0 => Ok(None),
        tag @ (1 | 2) => {
            let n_up = read_u32(buf, pos)? as usize;
            let mut upserted_extents = Vec::with_capacity(n_up);
            for _ in 0..n_up { upserted_extents.push(read_extent_wire(buf, pos)?); }
            let n_rm = read_u32(buf, pos)? as usize;
            let mut removed_extents = Vec::with_capacity(n_rm);
            for _ in 0..n_rm { removed_extents.push(read_u64(buf, pos)?); }
            let free_slots = match read_u8(buf, pos)? {
                0 => None,
                1 => {
                    let n_fs = read_u32(buf, pos)? as usize;
                    let mut slots = Vec::with_capacity(n_fs);
                    for _ in 0..n_fs {
                        slots.push(FreeSlot { offset: read_u64(buf, pos)?, alloc_len: read_u64(buf, pos)? });
                    }
                    Some(slots)
                }
                x => return Err(RafsError::Corruption(format!("invalid rwal2 free_slots flag {x}"))),
            };
            Ok(Some(StorageDelta {
                upserted_extents,
                removed_extents,
                free_slots,
                next_extent_id: read_u64(buf, pos)?,
                dedup_hits: read_u64(buf, pos)?,
                dedup_saved_bytes: read_u64(buf, pos)?,
                refcount_deltas: if tag == 2 {
                    let n = read_u32(buf, pos)? as usize;
                    let mut v = Vec::with_capacity(n);
                    for _ in 0..n {
                        v.push((read_u64(buf, pos)?, read_u64(buf, pos)? as i64));
                    }
                    v
                } else {
                    Vec::new()
                },
            }))
        }
        x => Err(RafsError::Corruption(format!("invalid rwal2 delta flag {x}"))),
    }
}

fn push_own_delta(out: &mut Vec<u8>, delta: &[(ExtentId, i64)]) {
    push_u32(out, delta.len() as u32);
    for &(eid, diff) in delta {
        push_u64(out, eid);
        out.extend_from_slice(&diff.to_le_bytes());
    }
}

fn read_own_delta(buf: &[u8], pos: &mut usize) -> RafsResult<Vec<(ExtentId, i64)>> {
    let n = read_u32(buf, pos)? as usize;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push((read_u64(buf, pos)?, read_u64(buf, pos)? as i64));
    }
    Ok(out)
}

fn push_node_rec(out: &mut Vec<u8>, node: &FsNode) -> RafsResult<()> {
    push_u64(out, node.inode_id);
    push_u32(out, node.mode);
    push_u32(out, node.uid);
    push_u32(out, node.gid);
    push_u64(out, node.ctime_ms);
    push_u64(out, node.mtime_ms);
    push_u32(out, node.nlink);
    push_xattrs(out, &node.xattrs);
    push_hash32(out, &node.tree_hash)?;
    match &node.kind {
        NodeKind::File { size, blocks, content_hash } => {
            out.push(1);
            push_u64(out, *size);
            push_hash32(out, content_hash)?;
            push_u32(out, blocks.len() as u32);
            for (&idx, bref) in blocks { push_block_ref(out, idx, bref)?; }
        }
        NodeKind::Dir { entries } => {
            out.push(2);
            push_u32(out, entries.len() as u32);
            for (name, child) in entries {
                push_bytes(out, name.as_bytes());
                push_node_rec(out, child)?;
            }
        }
        NodeKind::Symlink { target } => {
            out.push(3);
            push_bytes(out, target.as_bytes());
        }
    }
    Ok(())
}

fn read_node_rec(buf: &[u8], pos: &mut usize) -> RafsResult<Arc<FsNode>> {
    let inode_id = read_u64(buf, pos)?;
    let mode = read_u32(buf, pos)?;
    let uid = read_u32(buf, pos)?;
    let gid = read_u32(buf, pos)?;
    let ctime_ms = read_u64(buf, pos)?;
    let mtime_ms = read_u64(buf, pos)?;
    let nlink = read_u32(buf, pos)?;
    let xattrs = read_xattrs(buf, pos)?;
    let tree_hash = read_hash32_hex(buf, pos)?;
    let kind = match read_u8(buf, pos)? {
        1 => {
            let size = read_u64(buf, pos)?;
            let content_hash = read_hash32_hex(buf, pos)?;
            let n = read_u32(buf, pos)? as usize;
            let mut blocks = BTreeMap::new();
            for _ in 0..n {
                let (idx, bref) = read_block_ref(buf, pos)?;
                blocks.insert(idx, bref);
            }
            NodeKind::File { size, blocks: crate::tree::BlockMap::from(blocks), content_hash }
        }
        2 => {
            let n = read_u32(buf, pos)? as usize;
            let mut entries = BTreeMap::new();
            for _ in 0..n { entries.insert(read_string(buf, pos)?, read_node_rec(buf, pos)?); }
            NodeKind::Dir { entries }
        }
        3 => NodeKind::Symlink { target: read_string(buf, pos)? },
        k => return Err(RafsError::Corruption(format!("invalid rwal2 node kind {k}"))),
    };
    Ok(Arc::new(FsNode {
        inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink, xattrs, kind, tree_hash,
        chunk_hashes: ChunkHashCache::default(), dir_acc: DirAccCache::default(),
    }))
}

pub fn encode_wal_mutation(mutation: &WalMutation) -> RafsResult<Vec<u8>> {
    match mutation {
        WalMutation::WriteFileBlocks {
            branch, path, inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink, xattrs, size,
            updated_blocks, content_hash, tree_hash, next_inode_id, updated_at_ms, content_seq,
            audit, storage_delta, own_extents_delta,
        } => {
            let mut out = Vec::with_capacity(256 + updated_blocks.len() * 128);
            out.extend_from_slice(RWAL2_MAGIC);
            out.push(TAG_WRITE_FILE_BLOCKS);
            push_bytes(&mut out, branch.as_bytes());
            push_bytes(&mut out, path.as_bytes());
            push_u64(&mut out, *inode_id);
            push_u32(&mut out, *mode);
            push_u32(&mut out, *uid);
            push_u32(&mut out, *gid);
            push_u64(&mut out, *ctime_ms);
            push_u64(&mut out, *mtime_ms);
            push_u32(&mut out, *nlink);
            push_xattrs(&mut out, xattrs);
            push_u64(&mut out, *size);
            push_u32(&mut out, updated_blocks.len() as u32);
            for (idx, bref) in updated_blocks { push_block_ref(&mut out, *idx, bref)?; }
            push_hash32(&mut out, content_hash)?;
            push_hash32(&mut out, tree_hash)?;
            push_u64(&mut out, *next_inode_id);
            push_u64(&mut out, *updated_at_ms);
            push_u64(&mut out, *content_seq);
            push_audit_opt(&mut out, audit);
            push_storage_delta_opt(&mut out, storage_delta)?;
            push_own_delta(&mut out, own_extents_delta);
            Ok(out)
        }
        WalMutation::ApplyNode {
            branch, path, node, next_inode_id, updated_at_ms, content_seq,
            audit, storage_delta, own_extents_delta,
        } => {
            let mut out = Vec::with_capacity(256);
            out.extend_from_slice(RWAL2_MAGIC);
            out.push(TAG_APPLY_NODE);
            push_bytes(&mut out, branch.as_bytes());
            push_bytes(&mut out, path.as_bytes());
            match node {
                None => out.push(0),
                Some(n) => { out.push(1); push_node_rec(&mut out, n)?; }
            }
            push_u64(&mut out, *next_inode_id);
            push_u64(&mut out, *updated_at_ms);
            push_u64(&mut out, *content_seq);
            push_audit_opt(&mut out, audit);
            push_storage_delta_opt(&mut out, storage_delta)?;
            push_own_delta(&mut out, own_extents_delta);
            Ok(out)
        }
        WalMutation::SetNodeMeta {
            branch, path, mode, uid, gid, ctime_ms, mtime_ms, xattrs, tree_hash,
            updated_at_ms, content_seq, audit,
        } => {
            let mut out = Vec::with_capacity(192);
            out.extend_from_slice(RWAL2_MAGIC);
            out.push(TAG_SET_NODE_META);
            push_bytes(&mut out, branch.as_bytes());
            push_bytes(&mut out, path.as_bytes());
            push_u32(&mut out, *mode);
            push_u32(&mut out, *uid);
            push_u32(&mut out, *gid);
            push_u64(&mut out, *ctime_ms);
            push_u64(&mut out, *mtime_ms);
            push_xattrs(&mut out, xattrs);
            push_hash32(&mut out, tree_hash)?;
            push_u64(&mut out, *updated_at_ms);
            push_u64(&mut out, *content_seq);
            push_audit_opt(&mut out, audit);
            Ok(out)
        }
        WalMutation::RenamePath {
            branch, from, to, exchange, updated_at_ms, content_seq, audit, storage_delta, own_extents_delta,
        } => {
            let mut out = Vec::with_capacity(192);
            out.extend_from_slice(RWAL2_MAGIC);
            out.push(TAG_RENAME_PATH);
            push_bytes(&mut out, branch.as_bytes());
            push_bytes(&mut out, from.as_bytes());
            push_bytes(&mut out, to.as_bytes());
            out.push(u8::from(*exchange));
            push_u64(&mut out, *updated_at_ms);
            push_u64(&mut out, *content_seq);
            push_audit_opt(&mut out, audit);
            push_storage_delta_opt(&mut out, storage_delta)?;
            push_own_delta(&mut out, own_extents_delta);
            Ok(out)
        }
        WalMutation::Hardlink {
            branch, src, dst, updated_at_ms, content_seq, audit, storage_delta, own_extents_delta,
        } => {
            let mut out = Vec::with_capacity(192);
            out.extend_from_slice(RWAL2_MAGIC);
            out.push(TAG_HARDLINK);
            push_bytes(&mut out, branch.as_bytes());
            push_bytes(&mut out, src.as_bytes());
            push_bytes(&mut out, dst.as_bytes());
            push_u64(&mut out, *updated_at_ms);
            push_u64(&mut out, *content_seq);
            push_audit_opt(&mut out, audit);
            push_storage_delta_opt(&mut out, storage_delta)?;
            push_own_delta(&mut out, own_extents_delta);
            Ok(out)
        }
        WalMutation::CreateCheckpoint { meta, snap_meta, source_branch, snap_audit, ckpt_audit } => {
            let mut out = Vec::with_capacity(256);
            out.extend_from_slice(RWAL2_MAGIC);
            out.push(TAG_CREATE_CHECKPOINT);
            push_bytes(&mut out, source_branch.as_bytes());
            let sm_json = serde_json::to_vec(snap_meta)?;
            push_bytes(&mut out, &sm_json);
            let cm_json = serde_json::to_vec(meta)?;
            push_bytes(&mut out, &cm_json);
            push_audit_opt(&mut out, snap_audit);
            push_audit_opt(&mut out, ckpt_audit);
            Ok(out)
        }
        WalMutation::ReflinkRange {
            src_ref, src_path, src_off, dst_branch, dst_path, dst_off, len,
            updated_at_ms, content_seq, audit,
        } => {
            let mut out = Vec::with_capacity(256);
            out.extend_from_slice(RWAL2_MAGIC);
            out.push(TAG_REFLINK_RANGE);
            push_bytes(&mut out, src_ref.as_bytes());
            push_bytes(&mut out, src_path.as_bytes());
            push_u64(&mut out, *src_off);
            push_bytes(&mut out, dst_branch.as_bytes());
            push_bytes(&mut out, dst_path.as_bytes());
            push_u64(&mut out, *dst_off);
            push_u64(&mut out, *len);
            push_u64(&mut out, *updated_at_ms);
            push_u64(&mut out, *content_seq);
            push_audit_opt(&mut out, audit);
            Ok(out)
        }
        WalMutation::TruncateFile {
            branch, path, new_size, updated_at_ms, content_seq, audit, tail_block, tail_delta,
        } => {
            let mut out = Vec::with_capacity(256);
            out.extend_from_slice(RWAL2_MAGIC);
            out.push(TAG_TRUNCATE_FILE);
            push_bytes(&mut out, branch.as_bytes());
            push_bytes(&mut out, path.as_bytes());
            push_u64(&mut out, *new_size);
            push_u64(&mut out, *updated_at_ms);
            push_u64(&mut out, *content_seq);
            push_audit_opt(&mut out, audit);
            match tail_block {
                None => out.push(0),
                Some((idx, bref)) => {
                    out.push(1);
                    push_block_ref(&mut out, *idx, bref)?;
                }
            }
            push_storage_delta_opt(&mut out, tail_delta)?;
            Ok(out)
        }
        WalMutation::PunchHole {
            branch, path, offset, length, updated_at_ms, content_seq, audit, edge_blocks, edge_delta,
        } => {
            let mut out = Vec::with_capacity(256);
            out.extend_from_slice(RWAL2_MAGIC);
            out.push(TAG_PUNCH_HOLE);
            push_bytes(&mut out, branch.as_bytes());
            push_bytes(&mut out, path.as_bytes());
            push_u64(&mut out, *offset);
            push_u64(&mut out, *length);
            push_u64(&mut out, *updated_at_ms);
            push_u64(&mut out, *content_seq);
            push_audit_opt(&mut out, audit);
            push_u32(&mut out, edge_blocks.len() as u32);
            for (idx, bref_opt) in edge_blocks {
                match bref_opt {
                    None => {
                        out.push(0);
                        push_u64(&mut out, *idx);
                    }
                    Some(bref) => {
                        out.push(1);
                        push_block_ref(&mut out, *idx, bref)?;
                    }
                }
            }
            push_storage_delta_opt(&mut out, edge_delta)?;
            Ok(out)
        }
        WalMutation::MetaPolicy { op, updated_at_ms, content_seq, audit } => {
            let op_bytes = serde_json::to_vec(op)?;
            let mut out = Vec::with_capacity(64 + op_bytes.len());
            out.extend_from_slice(RWAL2_MAGIC);
            out.push(TAG_META_POLICY);
            push_bytes(&mut out, &op_bytes);
            push_u64(&mut out, *updated_at_ms);
            push_u64(&mut out, *content_seq);
            push_audit_opt(&mut out, audit);
            Ok(out)
        }
        WalMutation::ImportDelta3(op) => {
            let meta_bytes = serde_json::to_vec(&(
                &op.import_name, op.as_branch, &op.base_snap_name, &op.base_root_hash,
                &op.sha_bindings, &op.own_extents, &op.branch_meta, &op.snapshot_meta,
                op.cached_inode_count, op.updated_at_ms, op.content_seq,
            ))?;
            let mut out = Vec::with_capacity(64 + meta_bytes.len() + op.tree_delta_bytes.len());
            out.extend_from_slice(RWAL2_MAGIC);
            out.push(TAG_IMPORT_DELTA3);
            push_bytes(&mut out, &meta_bytes);
            push_bytes(&mut out, &op.tree_delta_bytes);
            push_audit_opt(&mut out, &op.audit);
            push_storage_delta_opt(&mut out, &op.storage_delta)?;
            Ok(out)
        }
        WalMutation::ImportDirBatch(op) => {
            let body = serde_json::to_vec(&(
                &op.branch, &op.dirs, &op.files, &op.symlinks, op.next_inode_id, op.updated_at_ms, op.content_seq,
            ))?;
            let mut out = Vec::with_capacity(64 + body.len());
            out.extend_from_slice(RWAL2_MAGIC);
            out.push(TAG_IMPORT_DIR_BATCH);
            push_bytes(&mut out, &body);
            push_storage_delta_opt(&mut out, &op.storage_delta)?;
            push_own_delta(&mut out, &op.own_extents_delta);
            Ok(out)
        }
        _ => Ok(serde_json::to_vec(mutation)?),
    }
}

pub fn decode_wal_mutation(bytes: &[u8]) -> RafsResult<WalMutation> {
    if !bytes.starts_with(RWAL2_MAGIC) {
        return Ok(serde_json::from_slice(bytes)?);
    }
    let mut pos = RWAL2_MAGIC.len();
    let mutation = match read_u8(bytes, &mut pos)? {
        TAG_WRITE_FILE_BLOCKS => {
            let branch = read_string(bytes, &mut pos)?;
            let path = read_string(bytes, &mut pos)?;
            let inode_id = read_u64(bytes, &mut pos)?;
            let mode = read_u32(bytes, &mut pos)?;
            let uid = read_u32(bytes, &mut pos)?;
            let gid = read_u32(bytes, &mut pos)?;
            let ctime_ms = read_u64(bytes, &mut pos)?;
            let mtime_ms = read_u64(bytes, &mut pos)?;
            let nlink = read_u32(bytes, &mut pos)?;
            let xattrs = read_xattrs(bytes, &mut pos)?;
            let size = read_u64(bytes, &mut pos)?;
            let n_blks = read_u32(bytes, &mut pos)? as usize;
            let mut updated_blocks = Vec::with_capacity(n_blks);
            for _ in 0..n_blks { updated_blocks.push(read_block_ref(bytes, &mut pos)?); }
            WalMutation::WriteFileBlocks {
                branch, path, inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink, xattrs, size,
                updated_blocks,
                content_hash: read_hash32_hex(bytes, &mut pos)?,
                tree_hash: read_hash32_hex(bytes, &mut pos)?,
                next_inode_id: read_u64(bytes, &mut pos)?,
                updated_at_ms: read_u64(bytes, &mut pos)?,
                content_seq: read_u64(bytes, &mut pos)?,
                audit: read_audit_opt(bytes, &mut pos)?,
                storage_delta: read_storage_delta_opt(bytes, &mut pos)?,
                own_extents_delta: read_own_delta(bytes, &mut pos)?,
            }
        }
        TAG_APPLY_NODE => WalMutation::ApplyNode {
            branch: read_string(bytes, &mut pos)?,
            path: read_string(bytes, &mut pos)?,
            node: match read_u8(bytes, &mut pos)? {
                0 => None,
                1 => Some(read_node_rec(bytes, &mut pos)?),
                x => return Err(RafsError::Corruption(format!("invalid rwal2 node flag {x}"))),
            },
            next_inode_id: read_u64(bytes, &mut pos)?,
            updated_at_ms: read_u64(bytes, &mut pos)?,
            content_seq: read_u64(bytes, &mut pos)?,
            audit: read_audit_opt(bytes, &mut pos)?,
            storage_delta: read_storage_delta_opt(bytes, &mut pos)?,
            own_extents_delta: read_own_delta(bytes, &mut pos)?,
        },
        TAG_SET_NODE_META => WalMutation::SetNodeMeta {
            branch: read_string(bytes, &mut pos)?,
            path: read_string(bytes, &mut pos)?,
            mode: read_u32(bytes, &mut pos)?,
            uid: read_u32(bytes, &mut pos)?,
            gid: read_u32(bytes, &mut pos)?,
            ctime_ms: read_u64(bytes, &mut pos)?,
            mtime_ms: read_u64(bytes, &mut pos)?,
            xattrs: read_xattrs(bytes, &mut pos)?,
            tree_hash: read_hash32_hex(bytes, &mut pos)?,
            updated_at_ms: read_u64(bytes, &mut pos)?,
            content_seq: read_u64(bytes, &mut pos)?,
            audit: read_audit_opt(bytes, &mut pos)?,
        },
        TAG_RENAME_PATH => WalMutation::RenamePath {
            branch: read_string(bytes, &mut pos)?,
            from: read_string(bytes, &mut pos)?,
            to: read_string(bytes, &mut pos)?,
            exchange: read_u8(bytes, &mut pos)? != 0,
            updated_at_ms: read_u64(bytes, &mut pos)?,
            content_seq: read_u64(bytes, &mut pos)?,
            audit: read_audit_opt(bytes, &mut pos)?,
            storage_delta: read_storage_delta_opt(bytes, &mut pos)?,
            own_extents_delta: read_own_delta(bytes, &mut pos)?,
        },
        TAG_HARDLINK => WalMutation::Hardlink {
            branch: read_string(bytes, &mut pos)?,
            src: read_string(bytes, &mut pos)?,
            dst: read_string(bytes, &mut pos)?,
            updated_at_ms: read_u64(bytes, &mut pos)?,
            content_seq: read_u64(bytes, &mut pos)?,
            audit: read_audit_opt(bytes, &mut pos)?,
            storage_delta: read_storage_delta_opt(bytes, &mut pos)?,
            own_extents_delta: read_own_delta(bytes, &mut pos)?,
        },
        TAG_CREATE_CHECKPOINT => {
            let source_branch = read_string(bytes, &mut pos)?;
            let sm_bytes = read_bytes(bytes, &mut pos)?;
            let snap_meta: SnapshotMeta = serde_json::from_slice(&sm_bytes)?;
            let cm_bytes = read_bytes(bytes, &mut pos)?;
            let meta: CheckpointMeta = serde_json::from_slice(&cm_bytes)?;
            let snap_audit = read_audit_opt(bytes, &mut pos)?;
            let ckpt_audit = read_audit_opt(bytes, &mut pos)?;
            WalMutation::CreateCheckpoint { meta, snap_meta, source_branch, snap_audit, ckpt_audit }
        }
        TAG_REFLINK_RANGE => WalMutation::ReflinkRange {
            src_ref: read_string(bytes, &mut pos)?,
            src_path: read_string(bytes, &mut pos)?,
            src_off: read_u64(bytes, &mut pos)?,
            dst_branch: read_string(bytes, &mut pos)?,
            dst_path: read_string(bytes, &mut pos)?,
            dst_off: read_u64(bytes, &mut pos)?,
            len: read_u64(bytes, &mut pos)?,
            updated_at_ms: read_u64(bytes, &mut pos)?,
            content_seq: read_u64(bytes, &mut pos)?,
            audit: read_audit_opt(bytes, &mut pos)?,
        },
        TAG_TRUNCATE_FILE => {
            let branch = read_string(bytes, &mut pos)?;
            let path = read_string(bytes, &mut pos)?;
            let new_size = read_u64(bytes, &mut pos)?;
            let updated_at_ms = read_u64(bytes, &mut pos)?;
            let content_seq = read_u64(bytes, &mut pos)?;
            let audit = read_audit_opt(bytes, &mut pos)?;
            let tail_block = match read_u8(bytes, &mut pos)? {
                0 => None,
                1 => Some(read_block_ref(bytes, &mut pos)?),
                x => return Err(RafsError::Corruption(format!("invalid truncate tail flag {x}"))),
            };
            let tail_delta = read_storage_delta_opt(bytes, &mut pos)?;
            WalMutation::TruncateFile {
                branch, path, new_size, updated_at_ms, content_seq, audit, tail_block, tail_delta,
            }
        }
        TAG_PUNCH_HOLE => {
            let branch = read_string(bytes, &mut pos)?;
            let path = read_string(bytes, &mut pos)?;
            let offset = read_u64(bytes, &mut pos)?;
            let length = read_u64(bytes, &mut pos)?;
            let updated_at_ms = read_u64(bytes, &mut pos)?;
            let content_seq = read_u64(bytes, &mut pos)?;
            let audit = read_audit_opt(bytes, &mut pos)?;
            let n_eb = read_u32(bytes, &mut pos)? as usize;
            let mut edge_blocks = Vec::with_capacity(n_eb);
            for _ in 0..n_eb {
                match read_u8(bytes, &mut pos)? {
                    0 => edge_blocks.push((read_u64(bytes, &mut pos)?, None)),
                    1 => {
                        let (idx, bref) = read_block_ref(bytes, &mut pos)?;
                        edge_blocks.push((idx, Some(bref)));
                    }
                    x => return Err(RafsError::Corruption(format!("invalid punch_hole edge flag {x}"))),
                }
            }
            let edge_delta = read_storage_delta_opt(bytes, &mut pos)?;
            WalMutation::PunchHole {
                branch, path, offset, length, updated_at_ms, content_seq, audit, edge_blocks, edge_delta,
            }
        }
        TAG_META_POLICY => {
            let op_bytes = read_bytes(bytes, &mut pos)?;
            let op: MetaPolicyOp = serde_json::from_slice(op_bytes)?;
            let updated_at_ms = read_u64(bytes, &mut pos)?;
            let content_seq = read_u64(bytes, &mut pos)?;
            let audit = read_audit_opt(bytes, &mut pos)?;
            WalMutation::MetaPolicy { op, updated_at_ms, content_seq, audit }
        }
        TAG_IMPORT_DELTA3 => {
            let meta_bytes = read_bytes(bytes, &mut pos)?;
            let (
                import_name, as_branch, base_snap_name, base_root_hash, sha_bindings, own_extents,
                branch_meta, snapshot_meta, cached_inode_count, updated_at_ms, content_seq,
            ) = serde_json::from_slice(meta_bytes)?;
            let tree_delta_bytes = read_bytes(bytes, &mut pos)?.to_vec();
            let audit = read_audit_opt(bytes, &mut pos)?;
            let storage_delta = read_storage_delta_opt(bytes, &mut pos)?;
            WalMutation::ImportDelta3(Box::new(crate::wal_replay_r12::ImportDelta3WalOp {
                import_name, as_branch, base_snap_name, base_root_hash, tree_delta_bytes,
                sha_bindings, own_extents, branch_meta, snapshot_meta, cached_inode_count,
                updated_at_ms, content_seq, audit, storage_delta,
            }))
        }
        TAG_IMPORT_DIR_BATCH => {
            let body = read_bytes(bytes, &mut pos)?;
            let (branch, dirs, files, symlinks, next_inode_id, updated_at_ms, content_seq) =
                serde_json::from_slice(body)?;
            let storage_delta = read_storage_delta_opt(bytes, &mut pos)?;
            let own_extents_delta = read_own_delta(bytes, &mut pos)?;
            WalMutation::ImportDirBatch(Box::new(crate::wal_replay_r12::ImportDirBatchWalOp {
                branch, dirs, files, symlinks, next_inode_id, updated_at_ms, content_seq,
                storage_delta, own_extents_delta,
            }))
        }
        other => return Err(RafsError::Corruption(format!("unknown rwal2 tag {other}"))),
    };
    if pos != bytes.len() {
        return Err(RafsError::Corruption(format!(
            "rwal2 trailing bytes: consumed {pos}, total {}",
            bytes.len()
        )));
    }
    Ok(mutation)
}

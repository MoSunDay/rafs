use crate::dir_hash::DirAccCache;
use crate::tree::{BlockRef, ChunkHashCache, FsNode, NodeKind};
use ahash::AHashMap;
use rafs_core::{hash_to_hex, hex_to_hash, ExtentId, RafsError, RafsResult};
use rafs_storage::ExtentRecord;
use std::collections::BTreeMap;
use std::sync::Arc;

#[inline]
pub fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
pub fn push_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
pub fn push_bytes(out: &mut Vec<u8>, b: &[u8]) {
    push_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

#[inline]
pub fn push_hash32(out: &mut Vec<u8>, hex: &str) -> RafsResult<()> {
    out.extend_from_slice(&hex_to_hash(hex)?);
    Ok(())
}

#[inline]
pub fn take<'a>(buf: &'a [u8], pos: &mut usize, n: usize) -> RafsResult<&'a [u8]> {
    let end = pos
        .checked_add(n)
        .ok_or_else(|| RafsError::Corruption("rbin2 overflow".into()))?;
    if end > buf.len() {
        return Err(RafsError::Corruption("truncated rbin2 stream".into()));
    }
    let slice = &buf[*pos..end];
    *pos = end;
    Ok(slice)
}

#[inline]
pub fn read_u8(buf: &[u8], pos: &mut usize) -> RafsResult<u8> {
    Ok(take(buf, pos, 1)?[0])
}

#[inline]
pub fn read_u32(buf: &[u8], pos: &mut usize) -> RafsResult<u32> {
    Ok(u32::from_le_bytes(take(buf, pos, 4)?.try_into().unwrap()))
}

#[inline]
pub fn read_u64(buf: &[u8], pos: &mut usize) -> RafsResult<u64> {
    Ok(u64::from_le_bytes(take(buf, pos, 8)?.try_into().unwrap()))
}

#[inline]
pub fn read_bytes<'a>(buf: &'a [u8], pos: &mut usize) -> RafsResult<&'a [u8]> {
    let len = read_u32(buf, pos)? as usize;
    take(buf, pos, len)
}

#[inline]
pub fn read_string(buf: &[u8], pos: &mut usize) -> RafsResult<String> {
    let b = read_bytes(buf, pos)?;
    std::str::from_utf8(b)
        .map(|s| s.to_string())
        .map_err(|e| RafsError::Corruption(format!("invalid utf8 in rbin2: {e}")))
}

#[inline]
pub fn read_hash32_hex(buf: &[u8], pos: &mut usize) -> RafsResult<String> {
    let raw: [u8; 32] = take(buf, pos, 32)?.try_into().unwrap();
    Ok(hash_to_hex(&raw))
}

pub fn write_extent_wire(out: &mut Vec<u8>, rec: &ExtentRecord) -> RafsResult<()> {
    push_u64(out, rec.id);
    push_u64(out, rec.offset);
    push_u64(out, rec.alloc_len);
    push_u32(out, rec.payload_len);
    push_u32(out, rec.crc32c);
    push_hash32(out, &rec.sha256_hex)?;
    push_u64(out, rec.refcount);
    Ok(())
}

pub fn read_extent_wire(buf: &[u8], pos: &mut usize) -> RafsResult<ExtentRecord> {
    Ok(ExtentRecord {
        id: read_u64(buf, pos)?,
        offset: read_u64(buf, pos)?,
        alloc_len: read_u64(buf, pos)?,
        payload_len: read_u32(buf, pos)?,
        crc32c: read_u32(buf, pos)?,
        sha256_hex: read_hash32_hex(buf, pos)?,
        refcount: read_u64(buf, pos)?,
    })
}

pub fn write_node_wire(out: &mut Vec<u8>, node: &FsNode, children: &[(&str, u32)]) -> RafsResult<()> {
    push_hash32(out, &node.tree_hash)?;
    push_u64(out, node.inode_id);
    push_u32(out, node.mode);
    push_u32(out, node.uid);
    push_u32(out, node.gid);
    push_u64(out, node.ctime_ms);
    push_u64(out, node.mtime_ms);
    push_u32(out, node.nlink);
    push_u32(out, node.xattrs.len() as u32);
    for (k, v) in &node.xattrs {
        push_bytes(out, k.as_bytes());
        push_bytes(out, v);
    }
    match &node.kind {
        NodeKind::File { size, blocks, content_hash } => {
            out.push(0);
            push_u64(out, *size);
            push_hash32(out, content_hash)?;
            push_u32(out, blocks.len() as u32);
            for (&blk_idx, bref) in blocks {
                push_u64(out, blk_idx);
                push_u64(out, bref.extent_id);
                push_u32(out, bref.len);
            }
        }
        NodeKind::Dir { .. } => {
            out.push(1);
            push_u32(out, children.len() as u32);
            for &(name, cidx) in children {
                push_bytes(out, name.as_bytes());
                push_u32(out, cidx);
            }
        }
        NodeKind::Symlink { target } => {
            out.push(2);
            push_bytes(out, target.as_bytes());
        }
    }
    Ok(())
}

pub fn read_node_wire(
    buf: &[u8],
    pos: &mut usize,
    extents: &AHashMap<ExtentId, ExtentRecord>,
    nodes: &[Arc<FsNode>],
) -> RafsResult<FsNode> {
    let tree_hash = read_hash32_hex(buf, pos)?;
    let inode_id = read_u64(buf, pos)?;
    let mode = read_u32(buf, pos)?;
    let uid = read_u32(buf, pos)?;
    let gid = read_u32(buf, pos)?;
    let ctime_ms = read_u64(buf, pos)?;
    let mtime_ms = read_u64(buf, pos)?;
    let nlink = read_u32(buf, pos)?;
    let xattr_count = read_u32(buf, pos)? as usize;
    let mut xattrs = BTreeMap::new();
    for _ in 0..xattr_count {
        let k = read_string(buf, pos)?;
        let v = read_bytes(buf, pos)?.to_vec();
        xattrs.insert(k, v);
    }
    let kind = match read_u8(buf, pos)? {
        0 => {
            let size = read_u64(buf, pos)?;
            let content_hash = read_hash32_hex(buf, pos)?;
            let blk_count = read_u32(buf, pos)? as usize;
            let mut blocks = BTreeMap::new();
            for _ in 0..blk_count {
                let blk_idx = read_u64(buf, pos)?;
                let extent_id = read_u64(buf, pos)?;
                let len = read_u32(buf, pos)?;
                let sha256_hex = extents.get(&extent_id).map(|e| e.sha256_hex.clone()).unwrap_or_default();
                blocks.insert(blk_idx, BlockRef { extent_id, len, sha256_hex });
            }
            NodeKind::File { size, blocks: crate::tree::BlockMap::from(blocks), content_hash }
        }
        1 => {
            let ent_count = read_u32(buf, pos)? as usize;
            let mut entries = BTreeMap::new();
            for _ in 0..ent_count {
                let name = read_string(buf, pos)?;
                let cidx = read_u32(buf, pos)? as usize;
                let child = nodes
                    .get(cidx)
                    .ok_or_else(|| RafsError::Corruption(format!("rbin2 child idx {cidx} out of bounds")))?;
                entries.insert(name, Arc::clone(child));
            }
            NodeKind::Dir { entries }
        }
        2 => NodeKind::Symlink { target: read_string(buf, pos)? },
        other => return Err(RafsError::Corruption(format!("unknown rbin2 kind {other}"))),
    };
    Ok(FsNode { inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink, xattrs, kind, tree_hash, chunk_hashes: ChunkHashCache::default(), dir_acc: DirAccCache::default() })
}

pub fn decode_blocks_slice(buf: &[u8], off: usize, blk_count: u32) -> RafsResult<BTreeMap<u64, BlockRef>> {
    let mut pos = off;
    let mut m = BTreeMap::new();
    for _ in 0..blk_count {
        let blk_idx = read_u64(buf, &mut pos)?;
        let extent_id = read_u64(buf, &mut pos)?;
        let len = read_u32(buf, &mut pos)?;
        m.insert(blk_idx, BlockRef { extent_id, len, sha256_hex: String::new() });
    }
    Ok(m)
}

pub fn read_node_wire_tree_only(
    buf: &[u8],
    pos: &mut usize,
    nodes: &[Arc<FsNode>],
    include_blocks: bool,
) -> RafsResult<(FsNode, Option<(usize, u32)>)> {
    let tree_hash = read_hash32_hex(buf, pos)?;
    let inode_id = read_u64(buf, pos)?;
    let mode = read_u32(buf, pos)?;
    let uid = read_u32(buf, pos)?;
    let gid = read_u32(buf, pos)?;
    let ctime_ms = read_u64(buf, pos)?;
    let mtime_ms = read_u64(buf, pos)?;
    let nlink = read_u32(buf, pos)?;
    let xattr_count = read_u32(buf, pos)? as usize;
    let mut xattrs = BTreeMap::new();
    for _ in 0..xattr_count {
        let k = read_string(buf, pos)?;
        let v = read_bytes(buf, pos)?.to_vec();
        xattrs.insert(k, v);
    }
    let mut blk_slice = None;
    let kind = match read_u8(buf, pos)? {
        0 => {
            let size = read_u64(buf, pos)?;
            let content_hash = read_hash32_hex(buf, pos)?;
            let blk_count = read_u32(buf, pos)?;
            let blk_off = *pos;
            let blocks = if include_blocks {
                let m = decode_blocks_slice(buf, blk_off, blk_count)?;
                *pos = blk_off + (blk_count as usize) * 20;
                crate::tree::BlockMap::from(m)
            } else {
                let skip = (blk_count as usize)
                    .checked_mul(20)
                    .ok_or_else(|| RafsError::Corruption("rbin3 block count overflow".into()))?;
                let _ = take(buf, pos, skip)?;
                if blk_count > 0 {
                    blk_slice = Some((blk_off, blk_count));
                }
                crate::tree::BlockMap::new()
            };
            NodeKind::File { size, blocks, content_hash }
        }
        1 => {
            let ent_count = read_u32(buf, pos)? as usize;
            let mut entries = BTreeMap::new();
            for _ in 0..ent_count {
                let name = read_string(buf, pos)?;
                let cidx = read_u32(buf, pos)? as usize;
                let child = nodes
                    .get(cidx)
                    .ok_or_else(|| RafsError::Corruption(format!("rbin3 child idx {cidx} out of bounds")))?;
                entries.insert(name, Arc::clone(child));
            }
            NodeKind::Dir { entries }
        }
        2 => NodeKind::Symlink { target: read_string(buf, pos)? },
        other => return Err(RafsError::Corruption(format!("unknown rbin3 kind {other}"))),
    };
    Ok((
        FsNode { inode_id, mode, uid, gid, ctime_ms, mtime_ms, nlink, xattrs, kind, tree_hash, chunk_hashes: ChunkHashCache::default(), dir_acc: DirAccCache::default() },
        blk_slice,
    ))
}

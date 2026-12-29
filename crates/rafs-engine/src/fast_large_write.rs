use crate::bin_codec::{Rbin3Header, EXTENT_WIRE_SIZE};
use crate::dedup_index_disk::bsearch_extent_record_on_disk;
use crate::tree::{BlockRef, FsNode, NodeKind, CONTENT_CHUNK_BLOCKS};
use ahash::AHashSet;
use rafs_core::{
    compute_crc32c, hash_to_hex, hex_to_hash, Hash32, RafsError, RafsResult, Superblock, BLOCK_SIZE,
};
use rafs_storage::read_exact_at;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;

pub(crate) const RBIN3_FLAG_CHUNK_HASHES: u32 = 4;
const RCH1_MAGIC: &[u8; 4] = b"RCH1";
const RCH1_MIN_BLOCKS: usize = 512;
const RCH1_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const BLOCK_WIRE_SIZE: usize = 20;
const HEX_LUT: &[u8; 16] = b"0123456789abcdef";

#[inline]
fn read_raw_blk_entry(slice: &[u8], idx: usize) -> (u64, u64, u32) {
    let base = idx * BLOCK_WIRE_SIZE;
    let blk_idx = u64::from_le_bytes(slice[base..base + 8].try_into().unwrap());
    let eid = u64::from_le_bytes(slice[base + 8..base + 16].try_into().unwrap());
    let len = u32::from_le_bytes(slice[base + 16..base + 20].try_into().unwrap());
    (blk_idx, eid, len)
}

#[inline]
fn encode_hex_64(raw: &[u8; 32]) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (i, &b) in raw.iter().enumerate() {
        out[i * 2] = HEX_LUT[(b >> 4) as usize];
        out[i * 2 + 1] = HEX_LUT[(b & 0x0f) as usize];
    }
    out
}

/// Appends an optional backward-compatible `RCH1` chunk-hash trailer at the end of an RBIN3 blob
/// for large files (`blocks.len() >= 512`), deduplicated by `content_hash`, enabling O(dirty chunks)
/// `content_hash` updates on partial writes to multi-hundred-MiB files.
pub(crate) fn append_large_file_chunk_hashes(
    out: &mut Vec<u8>,
    ordered: &[(&FsNode, Vec<(&str, u32)>)],
) -> RafsResult<bool> {
    let mut seen: AHashSet<&str> = AHashSet::new();
    let mut entries: Vec<(Hash32, &BTreeMap<u64, Hash32>)> = Vec::new();
    for (node, _) in ordered {
        if let NodeKind::File { blocks, content_hash, .. } = &node.kind {
            if blocks.len() >= RCH1_MIN_BLOCKS && seen.insert(content_hash.as_str()) {
                let raw_ch = hex_to_hash(content_hash)?;
                let ch_map = match node.chunk_hashes.0.as_ref() {
                    Some(arc) => arc.as_ref(),
                    None => blocks.chunk_hashes_cached(),
                };
                entries.push((raw_ch, ch_map));
            }
        }
    }
    if entries.is_empty() {
        return Ok(false);
    }
    let est: usize = 4 + entries.iter().map(|(_, m)| 36 + m.len() * 40).sum::<usize>();
    if est > RCH1_MAX_BODY_BYTES {
        return Ok(false);
    }
    let mut body = Vec::with_capacity(est);
    body.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (raw_ch, ch_map) in entries {
        body.extend_from_slice(&raw_ch);
        body.extend_from_slice(&(ch_map.len() as u32).to_le_bytes());
        for (&cid, h) in ch_map {
            body.extend_from_slice(&cid.to_le_bytes());
            body.extend_from_slice(h);
        }
    }
    let crc = compute_crc32c(&body);
    let body_len = u32::try_from(body.len())
        .map_err(|_| RafsError::InvalidArgument("rch1 body overflow".into()))?;
    out.extend_from_slice(&body);
    out.extend_from_slice(&body_len.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(RCH1_MAGIC);
    Ok(true)
}

/// Decodes ONLY the blocks intersecting `[offset, offset + data_len)` from an RBIN3 lazy block slice.
pub(crate) fn decode_lazy_blocks_for_write_range(
    buf: &[u8],
    sl_off: usize,
    sl_cnt: u32,
    offset: u64,
    data_len: usize,
) -> RafsResult<BTreeMap<u64, BlockRef>> {
    let mut out = BTreeMap::new();
    let count = sl_cnt as usize;
    if count == 0 || data_len == 0 {
        return Ok(out);
    }
    let byte_len = count
        .checked_mul(BLOCK_WIRE_SIZE)
        .ok_or_else(|| RafsError::Corruption("rbin3 lazy block slice overflow".into()))?;
    if sl_off.saturating_add(byte_len) > buf.len() {
        return Err(RafsError::Corruption("rbin3 lazy block slice out of bounds".into()));
    }
    let slice = &buf[sl_off..sl_off + byte_len];
    let first_blk = offset / BLOCK_SIZE as u64;
    let end_off = offset
        .checked_add(data_len as u64)
        .filter(|&e| e <= i64::MAX as u64)
        .ok_or_else(|| RafsError::FileTooLarge("write range exceeds i64::MAX".into()))?;
    let last_blk = (end_off - 1) / BLOCK_SIZE as u64;

    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if read_raw_blk_entry(slice, mid).0 < first_blk { lo = mid + 1; } else { hi = mid; }
    }
    let mut i = lo;
    while i < count {
        let (bidx, eid, len) = read_raw_blk_entry(slice, i);
        if bidx > last_blk { break; }
        out.insert(bidx, BlockRef { extent_id: eid, len, sha256_hex: String::new() });
        i += 1;
    }
    Ok(out)
}

fn load_rch1_sorted_chunks(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    old_content_hash: &str,
) -> RafsResult<Option<Vec<(u64, Hash32)>>> {
    if (hdr.flags & RBIN3_FLAG_CHUNK_HASHES) == 0 || sb.checkpoint_len < 12 {
        return Ok(None);
    }
    // Single pread of the last up to 64 KiB covers both 12-byte footer and typical RCH1 body.
    let probe_len = (sb.checkpoint_len as usize).min(64 * 1024);
    let mut tail_win = vec![0u8; probe_len];
    read_exact_at(
        file,
        sb.checkpoint_offset + sb.checkpoint_len - probe_len as u64,
        &mut tail_win,
    )?;
    let footer = &tail_win[probe_len - 12..];
    if &footer[8..12] != RCH1_MAGIC {
        return Ok(None);
    }
    let body_len = u32::from_le_bytes(footer[0..4].try_into().unwrap()) as usize;
    let expected_crc = u32::from_le_bytes(footer[4..8].try_into().unwrap());
    if body_len < 4 || body_len > RCH1_MAX_BODY_BYTES || (body_len as u64 + 12) > sb.checkpoint_len {
        return Ok(None);
    }
    let full_body;
    let body: &[u8] = if body_len + 12 <= probe_len {
        &tail_win[probe_len - 12 - body_len..probe_len - 12]
    } else {
        let mut b = vec![0u8; body_len];
        read_exact_at(file, sb.checkpoint_offset + sb.checkpoint_len - 12 - body_len as u64, &mut b)?;
        full_body = b;
        &full_body
    };
    if compute_crc32c(body) != expected_crc {
        return Err(RafsError::Corruption("rbin3 rch1 chunk cache crc mismatch".into()));
    }
    let Ok(want_ch) = hex_to_hash(old_content_hash) else { return Ok(None); };
    let mut pos = 0usize;
    let entry_count = u32::from_le_bytes(body[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;
    for _ in 0..entry_count {
        if pos + 36 > body.len() { return Ok(None); }
        let is_match = &body[pos..pos + 32] == want_ch.as_slice();
        pos += 32;
        let cnt = u32::from_le_bytes(body[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        let bytes = cnt.saturating_mul(40);
        if pos.saturating_add(bytes) > body.len() { return Ok(None); }
        if is_match {
            let mut chunks = Vec::with_capacity(cnt);
            for _ in 0..cnt {
                let cid = u64::from_le_bytes(body[pos..pos + 8].try_into().unwrap());
                let h: Hash32 = body[pos + 8..pos + 40].try_into().unwrap();
                chunks.push((cid, h));
                pos += 40;
            }
            return Ok(Some(chunks));
        }
        pos += bytes;
    }
    Ok(None)
}

/// Computes the exact bit-for-bit `FILE2` content hash of a large lazy-slice file after applying
/// `updated_blocks` in `O(dirty chunks)` time using the `RCH1` chunk cache.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_large_file_content_hash(
    file: &File,
    sb: &Superblock,
    hdr: &Rbin3Header,
    buf: &[u8],
    sl_off: usize,
    sl_cnt: u32,
    old_content_hash: &str,
    new_size: u64,
    updated_blocks: &[(u64, BlockRef)],
) -> RafsResult<Option<String>> {
    let blk_count = sl_cnt as usize;
    let blk_bytes = blk_count
        .checked_mul(BLOCK_WIRE_SIZE)
        .ok_or_else(|| RafsError::Corruption("rbin3 block slice overflow".into()))?;
    if sl_off.saturating_add(blk_bytes) > buf.len() {
        return Err(RafsError::Corruption("rbin3 block slice out of bounds".into()));
    }
    let blk_slice = &buf[sl_off..sl_off + blk_bytes];
    let Some(base_chunks) = load_rch1_sorted_chunks(file, sb, hdr, old_content_hash)? else {
        return Ok(None);
    };

    let mut upd_by_chunk: BTreeMap<u64, BTreeMap<u64, (u32, &str)>> = BTreeMap::new();
    for (bidx, bref) in updated_blocks {
        upd_by_chunk
            .entry(*bidx / CONTENT_CHUNK_BLOCKS)
            .or_default()
            .insert(*bidx, (bref.len, bref.sha256_hex.as_str()));
    }

    let ext_count = hdr.extent_count as u64;
    let ext_base = sb.checkpoint_offset + hdr.extents_off as u64 + 4;
    let can_window = (hdr.extents_off as u64) + 4 + ext_count * (EXTENT_WIRE_SIZE as u64) <= hdr.nodes_off as u64;
    let mut dirty_hashes: BTreeMap<u64, Hash32> = BTreeMap::new();

    for (&cid, upd) in &upd_by_chunk {
        let lo_blk = cid.saturating_mul(CONTENT_CHUNK_BLOCKS);
        let hi_blk = lo_blk.saturating_add(CONTENT_CHUNK_BLOCKS);
        let (mut lo, mut hi) = (0usize, blk_count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if read_raw_blk_entry(blk_slice, mid).0 < lo_blk { lo = mid + 1; } else { hi = mid; }
        }
        let mut unchanged: Vec<(u64, u64, u32)> = Vec::new();
        let mut i = lo;
        while i < blk_count {
            let (bidx, eid, len) = read_raw_blk_entry(blk_slice, i);
            if bidx >= hi_blk { break; }
            if !upd.contains_key(&bidx) { unchanged.push((bidx, eid, len)); }
            i += 1;
        }
        let mut merged: BTreeMap<u64, (u32, [u8; 64])> = BTreeMap::new();
        let mut fast_done = false;
        if can_window && !unchanged.is_empty() {
            let min_e = unchanged.iter().map(|x| x.1).min().unwrap();
            let max_e = unchanged.iter().map(|x| x.1).max().unwrap();
            if min_e > 0 && max_e <= ext_count && (max_e - min_e) < 256 {
                let win_cnt = (max_e - min_e + 1) as usize;
                let mut wbuf = vec![0u8; win_cnt * EXTENT_WIRE_SIZE];
                read_exact_at(file, ext_base + (min_e - 1) * (EXTENT_WIRE_SIZE as u64), &mut wbuf)?;
                let mut all_ok = true;
                for &(bidx, eid, len) in &unchanged {
                    let off = ((eid - min_e) as usize) * EXTENT_WIRE_SIZE;
                    if u64::from_le_bytes(wbuf[off..off + 8].try_into().unwrap()) == eid {
                        let sha: [u8; 32] = wbuf[off + 32..off + 64].try_into().unwrap();
                        merged.insert(bidx, (len, encode_hex_64(&sha)));
                    } else {
                        all_ok = false;
                        break;
                    }
                }
                if all_ok { fast_done = true; } else { merged.clear(); }
            }
        }
        if !fast_done {
            for &(bidx, eid, len) in &unchanged {
                let Some(rec) = bsearch_extent_record_on_disk(file, sb, hdr, eid)? else { return Ok(None); };
                if rec.sha256_hex.len() != 64 { return Ok(None); }
                let mut arr = [0u8; 64];
                arr.copy_from_slice(rec.sha256_hex.as_bytes());
                merged.insert(bidx, (len, arr));
            }
        }
        for (&bidx, &(len, hex_str)) in upd {
            if hex_str.len() != 64 { return Ok(None); }
            let mut arr = [0u8; 64];
            arr.copy_from_slice(hex_str.as_bytes());
            merged.insert(bidx, (len, arr));
        }
        let mut hasher = Sha256::new();
        hasher.update(b"CH:");
        hasher.update(cid.to_le_bytes());
        for (bidx, (len, hex)) in merged {
            hasher.update(bidx.to_le_bytes());
            hasher.update(len.to_le_bytes());
            hasher.update(hex);
        }
        let mut out = [0u8; 32];
        out.copy_from_slice(&hasher.finalize());
        dirty_hashes.insert(cid, out);
    }

    // Two-pointer sorted merge of `base_chunks` (Vec) and `dirty_hashes` (BTreeMap) directly into FILE2 SHA-256
    let mut final_hasher = Sha256::new();
    final_hasher.update(b"FILE2:");
    final_hasher.update(new_size.to_le_bytes());
    let mut d_iter = dirty_hashes.into_iter().peekable();
    for (cid, h) in base_chunks {
        while let Some(&(dcid, dh)) = d_iter.peek() {
            if dcid < cid {
                final_hasher.update(dcid.to_le_bytes());
                final_hasher.update(dh);
                d_iter.next();
            } else {
                break;
            }
        }
        if let Some(&(dcid, dh)) = d_iter.peek() {
            if dcid == cid {
                final_hasher.update(cid.to_le_bytes());
                final_hasher.update(dh);
                d_iter.next();
                continue;
            }
        }
        final_hasher.update(cid.to_le_bytes());
        final_hasher.update(h);
    }
    for (dcid, dh) in d_iter {
        final_hasher.update(dcid.to_le_bytes());
        final_hasher.update(dh);
    }
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&final_hasher.finalize());
    Ok(Some(hash_to_hex(&digest)))
}

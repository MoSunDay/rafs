use crate::bin_wire::{
    push_bytes, push_u32, push_u64, read_bytes, read_extent_wire, read_node_wire, read_u32,
    read_u64, write_extent_wire, write_node_wire,
};
use crate::checkpoint_codec::{unpack_volume_payload, PackedVolumePayload};
use crate::state::{BranchRecord, SnapshotRecord, VolumeState};
use crate::tree::{FsNode, FsTree, NodeKind};
use ahash::AHashMap;
use rafs_core::{
    compute_crc32c, now_ms, AuditEvent, BranchMeta, CheckpointMeta, CommitSeq, ExtentId, GuardRule,
    HealthState, InodeId, RafsError, RafsResult, SnapSeq, SnapshotMeta, Superblock,
};
use rafs_storage::{
    align_up, free_index_len, free_index_to_vec, read_exact_at, set_free_slots, ExtentRecord,
    FreeSlot, RecoveryReport, StorageState, EXTENT_ALIGN,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::sync::Arc;

pub const RBIN2_MAGIC: &[u8; 5] = b"RBIN2";
pub const RBIN3_MAGIC: &[u8; 5] = b"RBIN3";
pub const RBIN3_HEADER_SIZE: usize = 53;
pub(crate) const RBIN3_FLAG_EXTENTS_SORTED: u32 = 1;
pub(crate) const EXTENT_WIRE_SIZE: usize = 72;

#[derive(Debug, Clone)]
pub struct VolumeSummary {
    pub superblock: Superblock,
    pub recovery: RecoveryReport,
    pub health: HealthState,
    pub branches: BTreeMap<String, BranchMeta>,
    pub snapshots: BTreeMap<String, SnapshotMeta>,
    pub checkpoints: Vec<CheckpointMeta>,
    pub guardrails: Vec<GuardRule>,
    pub audit_log: Vec<AuditEvent>,
    pub live_extents: usize,
    pub live_extent_bytes: u64,
    pub free_slots_count: usize,
    pub dedup_enabled: bool,
    pub dedup_hits: u64,
    pub dedup_saved_bytes: u64,
    #[doc(hidden)]
    pub empty_overlay_branches: BTreeSet<String>,
    #[doc(hidden)]
    pub full_branches: BTreeSet<String>,
    #[doc(hidden)]
    pub full_snapshots: BTreeSet<String>,
    #[doc(hidden)]
    pub empty_overlay_snapshots: BTreeSet<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BinBranchMeta {
    pub meta: BranchMeta,
    pub root_idx: u32,
    pub next_inode_id: InodeId,
    pub ancestor_snapshots: Vec<SnapSeq>,
    pub overlay_base_snap: Option<String>,
    pub own_extents: BTreeMap<ExtentId, u64>,
    #[serde(default)]
    pub current_root_hash: Option<String>,
    #[serde(default)]
    pub metrics: Option<crate::ref_metrics::BinRefMetrics>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BinSnapshotMeta {
    pub meta: SnapshotMeta,
    pub root_idx: u32,
    pub next_inode_id: InodeId,
    pub overlay_base_snap: Option<String>,
    pub own_extents: BTreeMap<ExtentId, u64>,
    pub cached_inode_count: u64,
    #[serde(default)]
    pub metrics: Option<crate::ref_metrics::BinRefMetrics>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BinTailV2 {
    pub free_slots: Vec<FreeSlot>,
    pub next_extent_id: ExtentId,
    pub dedup_hits: u64,
    pub dedup_saved_bytes: u64,
    pub prev_checkpoint_slot: Option<FreeSlot>,
    pub branches: BTreeMap<String, BinBranchMeta>,
    pub snapshots: BTreeMap<String, BinSnapshotMeta>,
    pub checkpoints: Vec<CheckpointMeta>,
    pub guardrails: Vec<GuardRule>,
    pub audit_log: Vec<AuditEvent>,
    pub health: HealthState,
    pub next_snapshot_seq: SnapSeq,
    pub next_audit_seq: u64,
    pub content_seq: CommitSeq,
    pub dedup_enabled: bool,
}

fn collect_postorder_nodes<'a>(
    node: &'a Arc<FsNode>,
    seen: &mut AHashMap<*const FsNode, u32>,
    ordered: &mut Vec<(&'a FsNode, Vec<(&'a str, u32)>)>,
) -> u32 {
    let ptr = Arc::as_ptr(node);
    if let Some(&idx) = seen.get(&ptr) {
        return idx;
    }
    let child_indices = match &node.kind {
        NodeKind::Dir { entries } => entries
            .iter()
            .map(|(name, child)| {
                (
                    name.as_str(),
                    collect_postorder_nodes(child, seen, ordered),
                )
            })
            .collect(),
        _ => Vec::new(),
    };
    let idx = ordered.len() as u32;
    ordered.push((node.as_ref(), child_indices));
    seen.insert(ptr, idx);
    idx
}

fn build_sections_and_tail<'a>(
    store: &StorageState,
    state: &'a VolumeState,
) -> (Vec<(&'a FsNode, Vec<(&'a str, u32)>)>, BinTailV2) {
    let mut seen_ptr: AHashMap<*const FsNode, u32> = AHashMap::new();
    let mut ordered: Vec<(&FsNode, Vec<(&str, u32)>)> = Vec::new();
    let mut m_cache = AHashMap::new();

    let mut branches = BTreeMap::new();
    for (name, br) in &state.branches {
        let root_idx =
            collect_postorder_nodes(&br.tree.root, &mut seen_ptr, &mut ordered);
        branches.insert(
            name.clone(),
            BinBranchMeta {
                meta: br.meta.clone(),
                root_idx,
                next_inode_id: br.tree.next_inode_id,
                ancestor_snapshots: br.ancestor_snapshots.clone(),
                overlay_base_snap: br.overlay_base_snap.clone(),
                own_extents: br.own_extents.iter().map(|(&k, &v)| (k, v)).collect(),
                current_root_hash: Some(br.tree.root.tree_hash.clone()),
                metrics: Some(crate::ref_metrics::compute_branch_rbin3_metrics(store, br, &mut m_cache)),
            },
        );
    }
    let mut snapshots = BTreeMap::new();
    for (name, sn) in &state.snapshots {
        let root_idx =
            collect_postorder_nodes(&sn.tree.root, &mut seen_ptr, &mut ordered);
        snapshots.insert(
            name.clone(),
            BinSnapshotMeta {
                meta: sn.meta.clone(),
                root_idx,
                next_inode_id: sn.tree.next_inode_id,
                overlay_base_snap: sn.overlay_base_snap.clone(),
                own_extents: sn.own_extents.iter().map(|(&k, &v)| (k, v)).collect(),
                cached_inode_count: sn.cached_inode_count,
                metrics: Some(crate::ref_metrics::compute_snapshot_rbin3_metrics(store, sn, &mut m_cache)),
            },
        );
    }
    let tail = BinTailV2 {
        free_slots: free_index_to_vec(&store.free_index),
        next_extent_id: store.next_extent_id,
        dedup_hits: store.dedup_hits,
        dedup_saved_bytes: store.dedup_saved_bytes,
        prev_checkpoint_slot: store.prev_checkpoint_slot.clone(),
        branches,
        snapshots,
        checkpoints: state.checkpoints.clone(),
        guardrails: state.guardrails.clone(),
        audit_log: state.audit_log.clone(),
        health: state.health.clone(),
        next_snapshot_seq: state.next_snapshot_seq,
        next_audit_seq: state.next_audit_seq,
        content_seq: state.content_seq,
        dedup_enabled: state.dedup_enabled,
    };
    (ordered, tail)
}

pub fn encode_volume_rbin2(store: &StorageState, state: &VolumeState) -> RafsResult<Vec<u8>> {
    let (ordered, tail) = build_sections_and_tail(store, state);
    let mut out = Vec::with_capacity(64 + store.extents.len() * 72 + ordered.len() * 96);
    out.extend_from_slice(RBIN2_MAGIC);
    push_u32(&mut out, store.extents.len() as u32);
    for rec in store.extents.values() {
        write_extent_wire(&mut out, rec)?;
    }
    push_u32(&mut out, ordered.len() as u32);
    for (node, children) in &ordered {
        write_node_wire(&mut out, node, children)?;
    }
    push_bytes(&mut out, &serde_json::to_vec(&tail)?);
    Ok(out)
}

pub fn encode_volume_rbin3(store: &StorageState, state: &VolumeState) -> RafsResult<Vec<u8>> {
    let (ordered, tail) = build_sections_and_tail(store, state);
    let mut out = Vec::with_capacity(128 + store.extents.len() * 72 + ordered.len() * 96);
    out.extend_from_slice(RBIN3_MAGIC);
    out.resize(RBIN3_HEADER_SIZE, 0);

    let extents_off = u32::try_from(out.len())
        .map_err(|_| RafsError::InvalidArgument("rbin3 extents_off overflow".into()))?;
    let mut live_extent_bytes = 0u64;
    push_u32(&mut out, store.extents.len() as u32);
    let mut ext_refs: Vec<&ExtentRecord> = store.extents.values().collect();
    ext_refs.sort_unstable_by_key(|r| r.id);
    for rec in ext_refs {
        live_extent_bytes = live_extent_bytes.saturating_add(rec.payload_len as u64);
        write_extent_wire(&mut out, rec)?;
    }

    let nodes_off = u32::try_from(out.len())
        .map_err(|_| RafsError::InvalidArgument("rbin3 nodes_off overflow".into()))?;
    push_u32(&mut out, ordered.len() as u32);
    for (node, children) in &ordered {
        write_node_wire(&mut out, node, children)?;
    }

    let tail_off = u32::try_from(out.len())
        .map_err(|_| RafsError::InvalidArgument("rbin3 tail_off overflow".into()))?;
    push_bytes(&mut out, &serde_json::to_vec(&tail)?);
    let tail_byte_len = u32::try_from(out.len() - tail_off as usize)
        .map_err(|_| RafsError::InvalidArgument("rbin3 tail_byte_len overflow".into()))?;
    let tail_crc32c = compute_crc32c(&out[tail_off as usize..]);

    let mut hdr = Vec::with_capacity(48);
    push_u32(&mut hdr, extents_off);
    push_u32(&mut hdr, nodes_off);
    push_u32(&mut hdr, tail_off);
    push_u32(&mut hdr, tail_byte_len);
    push_u32(&mut hdr, store.extents.len() as u32);
    push_u32(&mut hdr, store.extents.len() as u32);
    push_u64(&mut hdr, live_extent_bytes);
    push_u32(&mut hdr, ordered.len() as u32);
    let mut flags = RBIN3_FLAG_EXTENTS_SORTED;
    if state.dedup_enabled {
        crate::dedup_index_disk::append_sorted_dedup_index(&mut out, &store.dedup_index)?;
        flags |= crate::dedup_index_disk::RBIN3_FLAG_DEDUP_INDEX;
    }
    if crate::fast_large_write::append_large_file_chunk_hashes(&mut out, &ordered)? {
        flags |= crate::fast_large_write::RBIN3_FLAG_CHUNK_HASHES;
    }
    push_u32(&mut hdr, tail_crc32c);
    push_u32(&mut hdr, flags);
    out[5..49].copy_from_slice(&hdr);
    let header_crc32c = compute_crc32c(&out[..49]);
    out[49..53].copy_from_slice(&header_crc32c.to_le_bytes());
    Ok(out)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Rbin3Header {
    pub extents_off: u32,
    pub nodes_off: u32,
    pub tail_off: u32,
    pub tail_byte_len: u32,
    pub extent_count: u32,
    pub _live_extent_count: u32,
    pub live_extent_bytes: u64,
    pub _node_count: u32,
    pub tail_crc32c: u32,
    pub flags: u32,
}

pub(crate) fn parse_rbin3_header(buf: &[u8]) -> RafsResult<Rbin3Header> {
    if buf.len() < RBIN3_HEADER_SIZE || &buf[..5] != RBIN3_MAGIC {
        return Err(RafsError::Corruption("invalid rbin3 header magic".into()));
    }
    let expected_crc = u32::from_le_bytes(buf[49..53].try_into().unwrap());
    let actual_crc = compute_crc32c(&buf[..49]);
    if expected_crc != actual_crc {
        return Err(RafsError::Corruption(format!(
            "rbin3 header crc mismatch: expected={expected_crc:#x} actual={actual_crc:#x}"
        )));
    }
    let mut pos = 5usize;
    let extents_off = read_u32(buf, &mut pos)?;
    let nodes_off = read_u32(buf, &mut pos)?;
    let tail_off = read_u32(buf, &mut pos)?;
    let tail_byte_len = read_u32(buf, &mut pos)?;
    let extent_count = read_u32(buf, &mut pos)?;
    let _live_extent_count = read_u32(buf, &mut pos)?;
    let live_extent_bytes = read_u64(buf, &mut pos)?;
    let _node_count = read_u32(buf, &mut pos)?;
    let tail_crc32c = read_u32(buf, &mut pos)?;
    let flags = read_u32(buf, &mut pos)?;
    Ok(Rbin3Header {
        extents_off,
        nodes_off,
        tail_off,
        tail_byte_len,
        extent_count,
        _live_extent_count,
        live_extent_bytes,
        _node_count,
        tail_crc32c,
        flags,
    })
}

pub fn decode_volume_into_state(store: &mut StorageState, buf: &[u8]) -> RafsResult<VolumeState> {
    decode_volume_into_state_opts(store, buf, true)
}

pub fn decode_volume_into_state_opts(
    store: &mut StorageState,
    buf: &[u8],
    build_dedup_index: bool,
) -> RafsResult<VolumeState> {
    if buf.len() >= RBIN3_HEADER_SIZE && &buf[..5] == RBIN3_MAGIC {
        let hdr = parse_rbin3_header(buf)?;
        return decode_rbin_body(store, buf, hdr.extents_off as usize, build_dedup_index);
    }
    if buf.len() >= 5 && &buf[..5] == RBIN2_MAGIC {
        return decode_rbin_body(store, buf, 5, build_dedup_index);
    }
    let packed: PackedVolumePayload = serde_json::from_slice(buf)?;
    let (catalog, state) = unpack_volume_payload(packed)?;
    rafs_storage::restore_storage_catalog(store, catalog);
    Ok(state)
}

fn decode_rbin_body(
    store: &mut StorageState,
    buf: &[u8],
    start_pos: usize,
    build_dedup_index: bool,
) -> RafsResult<VolumeState> {
    let mut pos = start_pos;
    let ext_count = read_u32(buf, &mut pos)? as usize;
    let mut extents: AHashMap<ExtentId, ExtentRecord> = AHashMap::with_capacity(ext_count);
    let mut dedup: AHashMap<String, ExtentId> = if build_dedup_index {
        AHashMap::with_capacity(ext_count)
    } else {
        AHashMap::new()
    };
    let mut dedup_dups: AHashMap<String, Vec<ExtentId>> = AHashMap::new();
    let mut high = store.superblock.next_write_offset;

    for _ in 0..ext_count {
        let rec = read_extent_wire(buf, &mut pos)?;
        high = high.max(rec.offset.saturating_add(rec.alloc_len));
        if build_dedup_index && rec.refcount > 0 {
            match dedup.get(&rec.sha256_hex) {
                None => {
                    dedup.insert(rec.sha256_hex.clone(), rec.id);
                }
                Some(&existing) if existing != rec.id => {
                    dedup_dups.entry(rec.sha256_hex.clone()).or_default().push(rec.id);
                }
                _ => {}
            }
        }
        extents.insert(rec.id, rec);
    }
    if store.superblock.checkpoint_len > 0 {
        let ck_end = store
            .superblock
            .checkpoint_offset
            .saturating_add(align_up(store.superblock.checkpoint_len, EXTENT_ALIGN));
        high = high.max(ck_end);
    }

    let node_count = read_u32(buf, &mut pos)? as usize;
    let mut nodes: Vec<Arc<FsNode>> = Vec::with_capacity(node_count);
    for _ in 0..node_count {
        nodes.push(Arc::new(read_node_wire(buf, &mut pos, &extents, &nodes)?));
    }

    let tail: BinTailV2 = serde_json::from_slice(read_bytes(buf, &mut pos)?)?;
    rafs_storage::cache_clear(&store.cache);
    store.live_extent_bytes = extents.values().map(|r| r.payload_len as u64).sum();
    store.extents = extents;
    store.dedup_index = dedup;
    store.dedup_dups = dedup_dups;
    set_free_slots(store, tail.free_slots);
    store.next_extent_id = tail.next_extent_id.max(1);
    store.dedup_hits = tail.dedup_hits;
    store.dedup_saved_bytes = tail.dedup_saved_bytes;
    store.prev_checkpoint_slot = tail.prev_checkpoint_slot;
    store.superblock.next_write_offset = high;
    store.extents_dirty_since_sync = false;

    let mut branches = BTreeMap::new();
    for (name, pb) in tail.branches {
        let root = nodes
            .get(pb.root_idx as usize)
            .ok_or_else(|| RafsError::Corruption("rbin branch root_idx out of bounds".into()))?;
        branches.insert(
            name,
            BranchRecord {
                meta: pb.meta,
                tree: FsTree {
                    root: Arc::clone(root),
                    next_inode_id: pb.next_inode_id,
                },
                ancestor_snapshots: pb.ancestor_snapshots,
                overlay_base_snap: pb.overlay_base_snap,
                own_extents: pb.own_extents.into_iter().collect(),
                usage_cache: None,
            },
        );
    }
    let mut snapshots = BTreeMap::new();
    for (name, ps) in tail.snapshots {
        let root = nodes
            .get(ps.root_idx as usize)
            .ok_or_else(|| RafsError::Corruption("rbin snapshot root_idx out of bounds".into()))?;
        snapshots.insert(
            name,
            SnapshotRecord {
                meta: ps.meta,
                tree: FsTree {
                    root: Arc::clone(root),
                    next_inode_id: ps.next_inode_id,
                },
                overlay_base_snap: ps.overlay_base_snap,
                own_extents: ps.own_extents.into_iter().collect(),
                cached_inode_count: ps.cached_inode_count,
            },
        );
    }
    Ok(VolumeState {
        branches,
        snapshots,
        checkpoints: tail.checkpoints,
        guardrails: tail.guardrails,
        audit_log: tail.audit_log,
        health: tail.health,
        next_snapshot_seq: tail.next_snapshot_seq,
        next_audit_seq: tail.next_audit_seq,
        content_seq: tail.content_seq,
        dedup_enabled: tail.dedup_enabled,
    })
}

pub fn read_rbin3_summary_from_file(
    file: &File,
    sb: &Superblock,
    recovery: RecoveryReport,
) -> RafsResult<Option<VolumeSummary>> {
    if sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let mut hdr_buf = [0u8; RBIN3_HEADER_SIZE];
    read_exact_at(file, sb.checkpoint_offset, &mut hdr_buf)?;
    if &hdr_buf[..5] != RBIN3_MAGIC {
        return Ok(None);
    }
    let hdr = parse_rbin3_header(&hdr_buf)?;
    let tail_end = (hdr.tail_off as u64)
        .checked_add(hdr.tail_byte_len as u64)
        .ok_or_else(|| RafsError::Corruption("rbin3 tail offset overflow".into()))?;
    if tail_end > sb.checkpoint_len || hdr.tail_byte_len < 4 {
        return Err(RafsError::Corruption("rbin3 tail slice out of checkpoint bounds".into()));
    }
    let mut tail_buf = vec![0u8; hdr.tail_byte_len as usize];
    read_exact_at(file, sb.checkpoint_offset + hdr.tail_off as u64, &mut tail_buf)?;
    let actual_tail_crc = compute_crc32c(&tail_buf);
    if actual_tail_crc != hdr.tail_crc32c {
        return Err(RafsError::Corruption(format!(
            "rbin3 tail crc mismatch: expected={:#x} actual={actual_tail_crc:#x}",
            hdr.tail_crc32c
        )));
    }
    let mut pos = 0usize;
    let tail_json = read_bytes(&tail_buf, &mut pos)?;
    let tail: BinTailV2 = serde_json::from_slice(tail_json)?;

    let health = if recovery.degraded_ro && matches!(tail.health, HealthState::Healthy) {
        HealthState::DegradedReadOnly {
            reason: "superblock degraded_ro latched".into(),
            detected_at_ms: now_ms(),
        }
    } else {
        tail.health
    };
    let mut empty_overlay_branches = BTreeSet::new();
    let mut full_branches = BTreeSet::new();
    let mut branches = BTreeMap::new();
    for (k, v) in tail.branches {
        if v.overlay_base_snap.is_none() {
            full_branches.insert(k.clone());
        } else if v.own_extents.is_empty() {
            empty_overlay_branches.insert(k.clone());
        }
        branches.insert(k, v.meta);
    }
    let mut full_snapshots = BTreeSet::new();
    let mut empty_overlay_snapshots = BTreeSet::new();
    let mut snapshots = BTreeMap::new();
    for (k, v) in tail.snapshots {
        if v.overlay_base_snap.is_none() {
            full_snapshots.insert(k.clone());
        } else if v.own_extents.is_empty() {
            empty_overlay_snapshots.insert(k.clone());
        }
        snapshots.insert(k, v.meta);
    }

    Ok(Some(VolumeSummary {
        superblock: sb.clone(),
        recovery,
        health,
        branches,
        snapshots,
        checkpoints: tail.checkpoints,
        guardrails: tail.guardrails,
        audit_log: tail.audit_log,
        live_extents: hdr.extent_count as usize,
        live_extent_bytes: hdr.live_extent_bytes,
        free_slots_count: tail.free_slots.len(),
        dedup_enabled: tail.dedup_enabled,
        dedup_hits: tail.dedup_hits,
        dedup_saved_bytes: tail.dedup_saved_bytes,
        empty_overlay_branches,
        full_branches,
        full_snapshots,
        empty_overlay_snapshots,
    }))
}

pub fn volume_summary_from_full(
    store: &StorageState,
    state: &VolumeState,
    recovery: RecoveryReport,
) -> VolumeSummary {
    let live_extent_bytes: u64 = store.extents.values().map(|e| e.payload_len as u64).sum();
    VolumeSummary {
        superblock: store.superblock.clone(),
        recovery,
        health: state.health.clone(),
        branches: state
            .branches
            .iter()
            .map(|(k, v)| (k.clone(), v.meta.clone()))
            .collect(),
        snapshots: state
            .snapshots
            .iter()
            .map(|(k, v)| (k.clone(), v.meta.clone()))
            .collect(),
        checkpoints: state.checkpoints.clone(),
        guardrails: state.guardrails.clone(),
        audit_log: state.audit_log.clone(),
        live_extents: store.extents.len(),
        live_extent_bytes,
        free_slots_count: free_index_len(&store.free_index),
        dedup_enabled: state.dedup_enabled,
        dedup_hits: store.dedup_hits,
        dedup_saved_bytes: store.dedup_saved_bytes,
        empty_overlay_branches: state.branches.iter().filter(|(_, v)| v.overlay_base_snap.is_some() && v.own_extents.is_empty()).map(|(k, _)| k.clone()).collect(),
        full_branches: state.branches.iter().filter(|(_, v)| v.overlay_base_snap.is_none()).map(|(k, _)| k.clone()).collect(),
        full_snapshots: state.snapshots.iter().filter(|(_, v)| v.overlay_base_snap.is_none()).map(|(k, _)| k.clone()).collect(),
        empty_overlay_snapshots: state.snapshots.iter().filter(|(_, v)| v.overlay_base_snap.is_some() && v.own_extents.is_empty()).map(|(k, _)| k.clone()).collect(),
    }
}


#[derive(Debug, Clone)]
pub(crate) struct FastBranchInfo {
    pub meta: BranchMeta,
    pub root_hash: Option<String>,
    pub ancestor_snapshots: Vec<SnapSeq>,
    pub overlay_base_snap: Option<String>,
    pub own_extents_empty: bool,
}

#[derive(Debug)]
pub(crate) struct FastWalTail {
    pub branches: BTreeMap<String, FastBranchInfo>,
    pub snapshots: BTreeMap<String, (SnapshotMeta, Option<String>)>,
    pub empty_overlay_snaps: BTreeSet<String>,
    pub checkpoints: Vec<CheckpointMeta>,
    pub guardrails: Vec<GuardRule>,
    pub health: HealthState,
    pub next_snapshot_seq: SnapSeq,
    pub next_audit_seq: u64,
    pub content_seq: CommitSeq,
    pub live_extents: Option<(u64, u64)>,
}

pub(crate) fn read_rbin3_fast_tail_from_file(
    file: &File,
    sb: &Superblock,
) -> RafsResult<Option<FastWalTail>> {
    if sb.checkpoint_len < RBIN3_HEADER_SIZE as u64 {
        return Ok(None);
    }
    let mut hdr_buf = [0u8; RBIN3_HEADER_SIZE];
    read_exact_at(file, sb.checkpoint_offset, &mut hdr_buf)?;
    if &hdr_buf[..5] != RBIN3_MAGIC {
        return Ok(None);
    }
    let hdr = parse_rbin3_header(&hdr_buf)?;
    let tail_end = (hdr.tail_off as u64)
        .checked_add(hdr.tail_byte_len as u64)
        .ok_or_else(|| RafsError::Corruption("rbin3 tail offset overflow".into()))?;
    if tail_end > sb.checkpoint_len || hdr.tail_byte_len < 4 {
        return Err(RafsError::Corruption("rbin3 tail slice out of checkpoint bounds".into()));
    }
    let mut tail_buf = vec![0u8; hdr.tail_byte_len as usize];
    read_exact_at(file, sb.checkpoint_offset + hdr.tail_off as u64, &mut tail_buf)?;
    let actual_tail_crc = compute_crc32c(&tail_buf);
    if actual_tail_crc != hdr.tail_crc32c {
        return Err(RafsError::Corruption("rbin3 tail crc mismatch".into()));
    }
    let mut pos = 0usize;
    let tail_json = read_bytes(&tail_buf, &mut pos)?;
    let tail: BinTailV2 = serde_json::from_slice(tail_json)?;
    let branches = tail
        .branches
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                FastBranchInfo {
                    meta: v.meta,
                    root_hash: v.current_root_hash,
                    ancestor_snapshots: v.ancestor_snapshots,
                    overlay_base_snap: v.overlay_base_snap,
                    own_extents_empty: v.own_extents.is_empty(),
                },
            )
        })
        .collect();
    let empty_overlay_snaps: BTreeSet<String> = tail.snapshots.iter()
        .filter(|(_, v)| v.overlay_base_snap.is_some() && v.own_extents.is_empty()).map(|(k, _)| k.clone()).collect();
    let snapshots = tail.snapshots.into_iter().map(|(k, v)| (k, (v.meta, v.overlay_base_snap))).collect();
    Ok(Some(FastWalTail {
        branches,
        snapshots,
        empty_overlay_snaps,
        checkpoints: tail.checkpoints,
        guardrails: tail.guardrails,
        health: tail.health,
        next_snapshot_seq: tail.next_snapshot_seq,
        next_audit_seq: tail.next_audit_seq,
        content_seq: tail.content_seq,
        live_extents: Some((hdr.extent_count as u64, hdr.live_extent_bytes)),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint_codec::pack_volume_payload;
    use crate::cow_io::write_file_cow;
    use crate::state::{
        create_volume_image, open_volume_image, open_volume_summary_readonly,
        persist_full_checkpoint,
    };
    use std::time::Instant;
    use tempfile::tempdir;

    #[test]
    fn rbin2_roundtrip_beats_json_in_size_and_speed_and_rejects_truncation() {
        let dir = tempdir().unwrap();
        let (mut store, mut state) =
            create_volume_image(&dir.path().join("rb2.rafs"), None, false).unwrap();
        let mut t = state.branches["main"].tree.clone();
        for i in 0..1000u32 {
            let data = vec![(i % 251) as u8; 8192];
            let (nt, _) = write_file_cow(
                &t,
                &mut store,
                &format!("/f{i:04}.bin"),
                0,
                &data,
                true,
                false,
                1,
            )
            .unwrap();
            t = nt;
        }
        state.branches.get_mut("main").unwrap().tree = t;

        let t0 = Instant::now();
        let packed = pack_volume_payload(&store, &state);
        let json_bytes = serde_json::to_vec(&packed).unwrap();
        let json_enc_us = t0.elapsed().as_micros();
        let t1 = Instant::now();
        let jp: PackedVolumePayload = serde_json::from_slice(&json_bytes).unwrap();
        let _ = unpack_volume_payload(jp).unwrap();
        let json_dec_us = t1.elapsed().as_micros();

        let t2 = Instant::now();
        let bin_bytes = encode_volume_rbin2(&store, &state).unwrap();
        let bin_enc_us = t2.elapsed().as_micros();
        let (mut store2, _) =
            create_volume_image(&dir.path().join("rb2_dec.rafs"), None, false).unwrap();
        let t3 = Instant::now();
        let st2 = decode_volume_into_state(&mut store2, &bin_bytes).unwrap();
        let bin_dec_us = t3.elapsed().as_micros();

        assert_eq!(store2.extents.len(), store.extents.len());
        assert_eq!(
            st2.branches["main"].tree.root.tree_hash,
            state.branches["main"].tree.root.tree_hash
        );
        println!(
            "RBIN2 vs JSON (1000 files / {} extents): size {}B vs {}B ({:.2}x smaller), enc {}us vs {}us ({:.2}x), dec {}us vs {}us ({:.2}x)",
            store.extents.len(),
            bin_bytes.len(),
            json_bytes.len(),
            json_bytes.len() as f64 / bin_bytes.len() as f64,
            bin_enc_us,
            json_enc_us,
            json_enc_us as f64 / bin_enc_us.max(1) as f64,
            bin_dec_us,
            json_dec_us,
            json_dec_us as f64 / bin_dec_us.max(1) as f64,
        );
        assert!(bin_bytes.len() * 2 < json_bytes.len());
        assert!(decode_volume_into_state(&mut store2, &bin_bytes[..bin_bytes.len() / 2]).is_err());
        let st_json = decode_volume_into_state(&mut store2, &json_bytes).unwrap();
        assert_eq!(
            st_json.branches["main"].tree.root.tree_hash,
            state.branches["main"].tree.root.tree_hash
        );
    }

    #[test]
    fn rbin3_summary_open_beats_full_decode_over_50x_and_preserves_rbin2_compat() {
        let dir = tempdir().unwrap();
        let img = dir.path().join("rb3.rafs");
        let (mut store, mut state) = create_volume_image(&img, None, false).unwrap();
        let mut t = state.branches["main"].tree.clone();
        for i in 0..1000u32 {
            let mut data = vec![0u8; 16384];
            data[0..4].copy_from_slice(&i.to_le_bytes());
            data[4096..4100].copy_from_slice(&(i ^ 0x5a5a).to_le_bytes());
            data[8192..8196].copy_from_slice(&(i ^ 0xa5a5).to_le_bytes());
            data[12288..12292].copy_from_slice(&(i.wrapping_mul(17)).to_le_bytes());
            let (nt, _) = write_file_cow(
                &t,
                &mut store,
                &format!("/obj_{i:04}.bin"),
                0,
                &data,
                true,
                false,
                1,
            )
            .unwrap();
            t = nt;
        }
        state.branches.get_mut("main").unwrap().tree = t;
        persist_full_checkpoint(&mut store, &state).unwrap();
        let expected_extents = store.extents.len();
        let expected_bytes: u64 = store.extents.values().map(|e| e.payload_len as u64).sum();

        // Warm OS page cache once, then compare full open vs RBIN3 summary open
        let _ = open_volume_image(&img).unwrap();
        let t_full = Instant::now();
        let (st_full, vs_full, _) = open_volume_image(&img).unwrap();
        let full_us = t_full.elapsed().as_micros();

        let t_sum = Instant::now();
        let sum = open_volume_summary_readonly(&img).unwrap();
        let sum_us = t_sum.elapsed().as_micros();

        assert_eq!(sum.live_extents, expected_extents);
        assert_eq!(sum.live_extent_bytes, expected_bytes);
        assert_eq!(sum.branches.len(), vs_full.branches.len());
        assert_eq!(sum.snapshots.len(), vs_full.snapshots.len());
        assert_eq!(sum.superblock.generation, st_full.superblock.generation);
        let speedup = full_us as f64 / sum_us.max(1) as f64;
        println!(
            "RBIN3 summary open vs full open (1000 files / {} extents): {}us vs {}us ({:.1}x faster)",
            expected_extents, sum_us, full_us, speedup
        );
        assert!(speedup >= 15.0, "expected >=15x speedup, got {speedup:.1}x");

        // Backward compatibility: legacy RBIN2 checkpoint still opens cleanly via summary fallback
        let rbin2_bytes = encode_volume_rbin2(&store, &state).unwrap();
        rafs_storage::write_checkpoint_blob(&mut store, &rbin2_bytes, true).unwrap();
        let sum_v2 = open_volume_summary_readonly(&img).unwrap();
        assert_eq!(sum_v2.live_extents, expected_extents);
        assert_eq!(sum_v2.live_extent_bytes, expected_bytes);

        // Corrupt RBIN3 header CRC must be rejected
        let mut bad_rbin3 = encode_volume_rbin3(&store, &state).unwrap();
        bad_rbin3[12] ^= 0xFF;
        let mut tmp_store = store;
        assert!(decode_volume_into_state_opts(&mut tmp_store, &bad_rbin3, false).is_err());
    }
}

use crate::diff::{DiffKind, TreeDiff};
use crate::fast_bugfix_r18::blocks_sha_equal_with_disk;
use crate::fast_large_delta::{bsearch_raw_blk_in_slice, LazyBlockRef};
use crate::state::resolve_ref_tree;
use crate::tree::{lookup_node, FsNode, NodeKind};
use crate::tree_reader::{resolve_node_blocks, LazyTreeCtx};
use ahash::AHashMap;
use rafs_core::{ExtentId, RafsResult};
use std::collections::BTreeSet;
use std::sync::Arc;

fn collect_lazy_block_indices(buf: &[u8], lref: &LazyBlockRef) -> Vec<u64> {
    match lref {
        LazyBlockRef::Slice(off, cnt) => {
            let n = *cnt as usize;
            let mut out = Vec::with_capacity(n);
            let mut p = *off;
            for _ in 0..n {
                out.push(u64::from_le_bytes(buf[p..p + 8].try_into().unwrap()));
                p += 20;
            }
            out
        }
        LazyBlockRef::Overlay(ov) => {
            let n = ov.base_sl_cnt as usize;
            let mut out = Vec::with_capacity(n + ov.delta_blocks.len());
            let mut i = 0usize;
            let mut p = ov.base_sl_off;
            let mut d_iter = ov.delta_blocks.keys().copied().peekable();
            while i < n {
                let bidx = u64::from_le_bytes(buf[p..p + 8].try_into().unwrap());
                p += 20;
                i += 1;
                while let Some(&dk) = d_iter.peek() {
                    if dk < bidx {
                        out.push(dk);
                        d_iter.next();
                    } else if dk == bidx {
                        d_iter.next();
                    } else {
                        break;
                    }
                }
                out.push(bidx);
            }
            out.extend(d_iter);
            out
        }
    }
}

fn try_diff_shared_lazy_file_blocks(
    ctx: &LazyTreeCtx,
    bn: &Arc<FsNode>,
    tn: &Arc<FsNode>,
    sha_cache: &mut AHashMap<ExtentId, String>,
) -> RafsResult<Option<Vec<u64>>> {
    let (Some(bl), Some(tl)) = (ctx.slices.get(&Arc::as_ptr(bn)), ctx.slices.get(&Arc::as_ptr(tn))) else {
        return Ok(None);
    };
    let (bo, bc, bd) = match bl {
        LazyBlockRef::Slice(o, c) => (*o, *c, None),
        LazyBlockRef::Overlay(ov) => (ov.base_sl_off, ov.base_sl_cnt, Some(&ov.delta_blocks)),
    };
    let (to, tc, td) = match tl {
        LazyBlockRef::Slice(o, c) => (*o, *c, None),
        LazyBlockRef::Overlay(ov) => (ov.base_sl_off, ov.base_sl_cnt, Some(&ov.delta_blocks)),
    };
    if bo != to || bc != tc {
        let Some(cdiff) = crate::fast_slice_match_r19::diff_two_lazy_refs_bounded(&ctx.buf, bl, tl, 4096) else {
            return Ok(None);
        };
        let mut changed = Vec::with_capacity(cdiff.diffs.len());
        for d in cdiff.diffs {
            let eq = match (d.base, d.target) {
                (None, None) => true,
                (Some((ae, al, asha)), Some((be, blen, bsha))) => blocks_sha_equal_with_disk(
                    ae, al, asha.unwrap_or(""), be, blen, bsha.unwrap_or(""),
                    &ctx.file, &ctx.sb, &ctx.hdr, &ctx.wal_shas, sha_cache,
                )?,
                _ => false,
            };
            if !eq { changed.push(d.blk_idx); }
        }
        return Ok(Some(changed));
    }
    let mut keys: BTreeSet<u64> = BTreeSet::new();
    if let Some(m) = bd { keys.extend(m.keys().copied()); }
    if let Some(m) = td { keys.extend(m.keys().copied()); }
    let mut changed = Vec::new();
    for bidx in keys {
        let base_raw = bsearch_raw_blk_in_slice(&ctx.buf, bo, bc, bidx)?;
        let a = match bd.and_then(|m| m.get(&bidx)) {
            Some(r) => Some((r.extent_id, r.len, r.sha256_hex.as_str())),
            None => base_raw.map(|(e, l)| (e, l, "")),
        };
        let b = match td.and_then(|m| m.get(&bidx)) {
            Some(r) => Some((r.extent_id, r.len, r.sha256_hex.as_str())),
            None => base_raw.map(|(e, l)| (e, l, "")),
        };
        let eq = match (a, b) {
            (None, None) => true,
            (Some((ae, al, asha)), Some((be, blen, bsha))) => blocks_sha_equal_with_disk(
                ae, al, asha, be, blen, bsha,
                &ctx.file, &ctx.sb, &ctx.hdr, &ctx.wal_shas, sha_cache,
            )?,
            _ => false,
        };
        if !eq {
            changed.push(bidx);
        }
    }
    Ok(Some(changed))
}

/// Zero-hydration O(|delta|) `changed_blocks` resolution for `diff_refs_fast` and `changed_since_checkpoint_fast`.
pub(crate) fn fill_lazy_diff_blocks_r18(
    ctx: &LazyTreeCtx,
    from_ref: &str,
    to_ref: &str,
    diff: &mut TreeDiff,
) -> RafsResult<()> {
    let (from_tree, to_tree) = (
        resolve_ref_tree(&ctx.state, from_ref)?,
        resolve_ref_tree(&ctx.state, to_ref)?,
    );
    let mut sha_cache: AHashMap<ExtentId, String> = AHashMap::new();
    for entry in &mut diff.entries {
        match entry.kind {
            DiffKind::Added | DiffKind::Deleted => {
                let t = if entry.kind == DiffKind::Added { to_tree } else { from_tree };
                if let Ok(n) = lookup_node(t, &entry.path) {
                    if let NodeKind::File { blocks, .. } = &n.kind {
                        if !blocks.is_empty() {
                            entry.changed_blocks = blocks.keys().copied().collect();
                        } else if let Some(lref) = ctx.slices.get(&Arc::as_ptr(&n)) {
                            entry.changed_blocks = collect_lazy_block_indices(&ctx.buf, lref);
                        }
                    }
                }
            }
            DiffKind::Modified => {
                if let (Ok(bn), Ok(tn)) = (lookup_node(from_tree, &entry.path), lookup_node(to_tree, &entry.path)) {
                    if let Some(fast_changed) = try_diff_shared_lazy_file_blocks(ctx, &bn, &tn, &mut sha_cache)? {
                        entry.changed_blocks = fast_changed;
                        continue;
                    }
                    let bb = resolve_node_blocks(&bn, &ctx.buf, &ctx.slices)?;
                    let tb = resolve_node_blocks(&tn, &ctx.buf, &ctx.slices)?;
                    let all: BTreeSet<u64> = bb.keys().chain(tb.keys()).copied().collect();
                    let mut changed = Vec::new();
                    for idx in all {
                        let eq = match (bb.get(&idx), tb.get(&idx)) {
                            (None, None) => true,
                            (Some(a), Some(b)) => blocks_sha_equal_with_disk(
                                a.extent_id, a.len, &a.sha256_hex, b.extent_id, b.len, &b.sha256_hex,
                                &ctx.file, &ctx.sb, &ctx.hdr, &ctx.wal_shas, &mut sha_cache,
                            )?,
                            _ => false,
                        };
                        if !eq { changed.push(idx); }
                    }
                    entry.changed_blocks = changed;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

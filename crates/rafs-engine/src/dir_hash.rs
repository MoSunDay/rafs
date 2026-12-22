use crate::tree::FsNode;
use rafs_core::hash_to_hex;
use sha2::{Digest, Sha256, Sha512};
use std::collections::BTreeMap;
use std::sync::Arc;

/// 512-bit Bellare-Micciancio / LtHash512 multiset accumulator for O(1) incremental directory hashing.
/// Forms an abelian group under lane-wise wrapping addition/subtraction mod 2^64, guaranteeing
/// bit-for-bit identical tree hashes regardless of insertion/update/deletion order.
pub type DirAcc = [u64; 8];

#[derive(Debug, Clone, Copy, Default)]
pub struct DirAccCache(pub Option<DirAcc>);

impl PartialEq for DirAccCache {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for DirAccCache {}

#[inline]
pub fn dir_entry_lt_hash(name: &str, child_tree_hash: &str) -> DirAcc {
    let mut hasher = Sha512::new();
    hasher.update(b"DE2:");
    hasher.update((name.len() as u32).to_le_bytes());
    hasher.update(name.as_bytes());
    hasher.update(child_tree_hash.as_bytes());
    let digest = hasher.finalize();
    let mut lanes = [0u64; 8];
    for i in 0..8 {
        lanes[i] = u64::from_le_bytes(digest[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    lanes
}

#[inline]
pub fn dir_acc_add(acc: &mut DirAcc, delta: &DirAcc) {
    for i in 0..8 {
        acc[i] = acc[i].wrapping_add(delta[i]);
    }
}

#[inline]
pub fn dir_acc_sub(acc: &mut DirAcc, delta: &DirAcc) {
    for i in 0..8 {
        acc[i] = acc[i].wrapping_sub(delta[i]);
    }
}

pub fn compute_dir_acc_full(entries: &BTreeMap<String, Arc<FsNode>>) -> DirAcc {
    let mut acc = [0u64; 8];
    for (name, child) in entries {
        let lane = dir_entry_lt_hash(name, &child.tree_hash);
        dir_acc_add(&mut acc, &lane);
    }
    acc
}

pub fn compute_dir_tree_hash_from_acc_with_owner(
    mode: u32,
    uid: u32,
    gid: u32,
    xattrs: &BTreeMap<String, Vec<u8>>,
    entry_count: u64,
    acc: &DirAcc,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(mode.to_le_bytes());
    if uid != 0 || gid != 0 {
        hasher.update(b"UG:");
        hasher.update(uid.to_le_bytes());
        hasher.update(gid.to_le_bytes());
    }
    for (k, v) in xattrs {
        hasher.update(b"X:");
        hasher.update((k.len() as u32).to_le_bytes());
        hasher.update(k.as_bytes());
        hasher.update((v.len() as u32).to_le_bytes());
        hasher.update(v);
    }
    hasher.update(b"D2:");
    hasher.update(entry_count.to_le_bytes());
    for lane in acc {
        hasher.update(lane.to_le_bytes());
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&hasher.finalize());
    hash_to_hex(&out)
}

pub fn compute_dir_tree_hash_from_acc(
    mode: u32,
    xattrs: &BTreeMap<String, Vec<u8>>,
    entry_count: u64,
    acc: &DirAcc,
) -> String {
    compute_dir_tree_hash_from_acc_with_owner(mode, 0, 0, xattrs, entry_count, acc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{build_file_node, compute_node_tree_hash, NodeKind};

    #[test]
    fn incremental_lthash512_matches_full_recompute_across_inserts_updates_deletes() {
        let mut entries: BTreeMap<String, Arc<FsNode>> = BTreeMap::new();
        let mut acc: DirAcc = [0u64; 8];
        let xattrs = BTreeMap::new();

        for i in 0..200u64 {
            let name = format!("f_{i:04}.txt");
            let child = build_file_node(i + 2, 0o644, i * 13, BTreeMap::new(), BTreeMap::new(), 1);
            dir_acc_add(&mut acc, &dir_entry_lt_hash(&name, &child.tree_hash));
            entries.insert(name, child);
        }
        let kind = NodeKind::Dir { entries: entries.clone() };
        assert_eq!(
            compute_dir_tree_hash_from_acc(0o755, &xattrs, entries.len() as u64, &acc),
            compute_node_tree_hash(0o755, &xattrs, &kind)
        );

        // Update 50 entries and delete 50 entries incrementally
        for i in 0..50u64 {
            let name = format!("f_{i:04}.txt");
            let old = entries.get(&name).unwrap().tree_hash.clone();
            let updated = build_file_node(i + 2, 0o600, i * 99 + 7, BTreeMap::new(), BTreeMap::new(), 2);
            dir_acc_sub(&mut acc, &dir_entry_lt_hash(&name, &old));
            dir_acc_add(&mut acc, &dir_entry_lt_hash(&name, &updated.tree_hash));
            entries.insert(name, updated);
        }
        for i in 100..150u64 {
            let name = format!("f_{i:04}.txt");
            let old = entries.remove(&name).unwrap();
            dir_acc_sub(&mut acc, &dir_entry_lt_hash(&name, &old.tree_hash));
        }
        let kind2 = NodeKind::Dir { entries: entries.clone() };
        assert_eq!(
            compute_dir_tree_hash_from_acc(0o755, &xattrs, entries.len() as u64, &acc),
            compute_node_tree_hash(0o755, &xattrs, &kind2)
        );
    }
}

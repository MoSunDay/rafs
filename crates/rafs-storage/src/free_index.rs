use crate::container::FreeSlot;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default)]
pub struct FreeSlotIndex {
    pub by_offset: BTreeMap<u64, u64>,
    pub by_len: BTreeSet<(u64, u64)>,
}

pub fn free_index_insert(idx: &mut FreeSlotIndex, offset: u64, alloc_len: u64) {
    if alloc_len == 0 {
        return;
    }
    let mut new_off = offset;
    let mut new_len = alloc_len;

    if let Some((&prev_off, &prev_len)) = idx.by_offset.range(..new_off).next_back() {
        if prev_off.saturating_add(prev_len) == new_off {
            idx.by_offset.remove(&prev_off);
            idx.by_len.remove(&(prev_len, prev_off));
            new_off = prev_off;
            new_len = new_len.saturating_add(prev_len);
        }
    }

    let end_off = new_off.saturating_add(new_len);
    if let Some((&next_off, &next_len)) = idx.by_offset.range(end_off..).next() {
        if next_off == end_off {
            idx.by_offset.remove(&next_off);
            idx.by_len.remove(&(next_len, next_off));
            new_len = new_len.saturating_add(next_len);
        }
    }

    idx.by_offset.insert(new_off, new_len);
    idx.by_len.insert((new_len, new_off));
}

pub fn free_index_from_slots(slots: &[FreeSlot]) -> FreeSlotIndex {
    let mut idx = FreeSlotIndex::default();
    for s in slots {
        free_index_insert(&mut idx, s.offset, s.alloc_len);
    }
    idx
}

pub fn free_index_alloc(
    idx: &mut FreeSlotIndex,
    aligned: u64,
    min_remainder: u64,
) -> Option<(u64, u64)> {
    let (slot_len, slot_off) = idx.by_len.range((aligned, 0)..).next().copied()?;
    idx.by_len.remove(&(slot_len, slot_off));
    idx.by_offset.remove(&slot_off);
    let remainder = slot_len.saturating_sub(aligned);
    if remainder >= min_remainder {
        let rem_off = slot_off.saturating_add(aligned);
        idx.by_offset.insert(rem_off, remainder);
        idx.by_len.insert((remainder, rem_off));
        Some((slot_off, aligned))
    } else {
        Some((slot_off, slot_len))
    }
}

pub fn free_index_to_vec(idx: &FreeSlotIndex) -> Vec<FreeSlot> {
    idx.by_offset
        .iter()
        .map(|(&offset, &alloc_len)| FreeSlot { offset, alloc_len })
        .collect()
}

pub fn free_index_len(idx: &FreeSlotIndex) -> usize {
    idx.by_offset.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_slot_index_coalesces_adjacent_and_allocates_best_fit_in_o_log_f() {
        let mut idx = FreeSlotIndex::default();
        // Insert 4,000 alternating slots then fill gaps to coalesce into 1 single range!
        for i in (0..4000u64).step_by(2) {
            free_index_insert(&mut idx, i * 4096, 4096);
        }
        assert_eq!(free_index_len(&idx), 2000);
        for i in (1..4000u64).step_by(2) {
            free_index_insert(&mut idx, i * 4096, 4096);
        }
        assert_eq!(free_index_len(&idx), 1);
        let slots = free_index_to_vec(&idx);
        assert_eq!(slots[0], FreeSlot { offset: 0, alloc_len: 4000 * 4096 });

        // Best-fit picks smallest suitable slot
        let mut idx2 = FreeSlotIndex::default();
        free_index_insert(&mut idx2, 0, 16384);
        free_index_insert(&mut idx2, 32768, 4096);
        free_index_insert(&mut idx2, 65536, 8192);
        assert_eq!(free_index_alloc(&mut idx2, 4096, 128), Some((32768, 4096)));
        assert_eq!(free_index_alloc(&mut idx2, 4096, 128), Some((65536, 4096)));
        assert_eq!(free_index_len(&idx2), 2);
    }
}

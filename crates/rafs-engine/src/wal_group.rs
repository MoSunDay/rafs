use parking_lot::{Condvar, Mutex};
use rafs_core::{CommitSeq, RafsError, RafsResult};
use rafs_storage::{sync_container, write_all_at, PreparedWalFrame};
use std::fs::File;
use std::sync::Arc;

#[derive(Debug)]
struct WalGroupState {
    staged: Vec<PreparedWalFrame>,
    synced_seq: CommitSeq,
    syncing: bool,
    total_waves: u64,
    total_frames: u64,
    last_err: Option<String>,
}

#[derive(Debug)]
pub struct WalGroupCommitter {
    state: Mutex<WalGroupState>,
    done_cvar: Condvar,
}

pub fn new_wal_group_committer(initial_seq: CommitSeq) -> Arc<WalGroupCommitter> {
    Arc::new(WalGroupCommitter {
        state: Mutex::new(WalGroupState {
            staged: Vec::new(),
            synced_seq: initial_seq,
            syncing: false,
            total_waves: 0,
            total_frames: 0,
            last_err: None,
        }),
        done_cvar: Condvar::new(),
    })
}

pub fn group_commit_stats(gc: &WalGroupCommitter) -> (u64, u64) {
    let st = gc.state.lock();
    (st.total_waves, st.total_frames)
}

pub fn group_commit_enqueue(gc: &WalGroupCommitter, frame: PreparedWalFrame) -> CommitSeq {
    let seq = frame.commit_seq;
    let mut st = gc.state.lock();
    st.staged.push(frame);
    seq
}

fn flush_batch_single_sync(file: &File, batch: &[PreparedWalFrame]) -> RafsResult<CommitSeq> {
    if batch.is_empty() {
        return Ok(0);
    }
    // Coalesce contiguous staged WAL runs into single pwrite syscalls + trailing [0u8; 4] sentinel.
    // All extent payloads for this batch were already pwrite'd into the same container fd.
    // A single fdatasync flushes both extents and WAL frames before any caller returns Ok;
    // crash recovery verifies live WAL-referenced extent CRCs to reject any unacknowledged reordered tail.
    let mut idx = 0usize;
    let mut max_seq = 0u64;
    while idx < batch.len() {
        let start_off = batch[idx].wal_offset;
        let mut expected_next = start_off;
        let mut total_bytes = 0usize;
        let mut end = idx;
        while end < batch.len() && batch[end].wal_offset == expected_next {
            total_bytes += batch[end].bytes.len();
            expected_next += batch[end].bytes.len() as u64;
            max_seq = max_seq.max(batch[end].commit_seq);
            end += 1;
        }
        let mut buf = Vec::with_capacity(total_bytes + 4);
        for f in &batch[idx..end] {
            buf.extend_from_slice(&f.bytes);
        }
        buf.extend_from_slice(&[0u8; 4]);
        write_all_at(file, start_off, &buf)?;
        idx = end;
    }

    sync_container(file)?;
    Ok(max_seq)
}

pub fn group_commit_wait(
    gc: &WalGroupCommitter,
    file: &File,
    target_seq: CommitSeq,
) -> RafsResult<()> {
    loop {
        let batch = {
            let mut st = gc.state.lock();
            if st.synced_seq >= target_seq {
                return Ok(());
            }
            if let Some(ref err) = st.last_err {
                return Err(RafsError::Io(format!("wal group commit failed: {err}")));
            }
            if st.syncing {
                gc.done_cvar.wait(&mut st);
                continue;
            }
            if st.staged.is_empty() {
                if st.synced_seq >= target_seq {
                    return Ok(());
                }
                return Err(RafsError::Io(format!(
                    "wal group commit missing staged seq {target_seq} (synced={})",
                    st.synced_seq
                )));
            }
            st.syncing = true;
            std::mem::take(&mut st.staged)
        };

        let batch_len = batch.len();
        let flush_res = flush_batch_single_sync(file, &batch);
        let mut st = gc.state.lock();
        st.syncing = false;
        st.total_waves = st.total_waves.saturating_add(1);
        st.total_frames = st.total_frames.saturating_add(batch_len as u64);
        match flush_res {
            Ok(max_seq) => {
                st.synced_seq = st.synced_seq.max(max_seq);
                gc.done_cvar.notify_all();
                if st.synced_seq >= target_seq {
                    return Ok(());
                }
            }
            Err(e) => {
                st.last_err = Some(e.to_string());
                gc.done_cvar.notify_all();
                return Err(e);
            }
        }
    }
}

pub fn group_commit_drain(gc: &WalGroupCommitter, file: &File) -> RafsResult<()> {
    loop {
        let batch = {
            let mut st = gc.state.lock();
            if st.syncing {
                gc.done_cvar.wait(&mut st);
                continue;
            }
            if st.staged.is_empty() {
                if let Some(ref err) = st.last_err {
                    return Err(RafsError::Io(format!("wal group commit failed: {err}")));
                }
                return Ok(());
            }
            st.syncing = true;
            std::mem::take(&mut st.staged)
        };

        let batch_len = batch.len();
        let flush_res = flush_batch_single_sync(file, &batch);
        let mut st = gc.state.lock();
        st.syncing = false;
        st.total_waves = st.total_waves.saturating_add(1);
        st.total_frames = st.total_frames.saturating_add(batch_len as u64);
        match flush_res {
            Ok(max_seq) => {
                st.synced_seq = st.synced_seq.max(max_seq);
                gc.done_cvar.notify_all();
            }
            Err(e) => {
                st.last_err = Some(e.to_string());
                gc.done_cvar.notify_all();
                return Err(e);
            }
        }
    }
}

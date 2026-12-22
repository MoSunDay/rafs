use rafs_core::{RafsError, RafsResult};
use rafs_engine::{
    create_volume_handle, open_volume_handle, open_volume_handle_readonly,
    open_volume_summary_readonly, open_volume_trees_readonly, read_file_fast, readdir_entries, try_fast_clone_file, try_fast_write_file_v2,
    resolve_ref_tree, set_durable_writes, vol_export_to_host_dir, vol_import_host_dir, vol_reflink,
    vol_sync_checkpoint, vol_write_file,
};
use rafs_fuse::{run_fuse_foreground, MountMode};
use serde::Serialize;
use std::io::Write;
use std::path::Path;

fn format_scalar(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => "-".to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(arr) => {
            if arr.is_empty() {
                "[]".to_string()
            } else if arr.len() <= 8 && arr.iter().all(|x| !x.is_object() && !x.is_array()) {
                arr.iter().map(format_scalar).collect::<Vec<_>>().join(", ")
            } else {
                format!("[{} items]", arr.len())
            }
        }
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                "{}".to_string()
            } else {
                map.iter()
                    .take(6)
                    .map(|(k, val)| format!("{k}={}", format_scalar(val)))
                    .collect::<Vec<_>>()
                    .join(" ")
            }
        }
    }
}

fn format_human_value(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::Object(map) => {
            let width = map.keys().map(|k| k.len()).max().unwrap_or(0);
            map.iter()
                .map(|(k, v)| format!("{k:<width$} : {}", format_scalar(v)))
                .collect::<Vec<_>>()
                .join("\n")
        }
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                return "(empty)".to_string();
            }
            items
                .iter()
                .enumerate()
                .map(|(i, item)| match item {
                    serde_json::Value::Object(map) => {
                        let cols: Vec<String> = map
                            .iter()
                            .filter(|(_, v)| !v.is_null())
                            .take(6)
                            .map(|(k, v)| format!("{k}={}", format_scalar(v)))
                            .collect();
                        format!("[{i:02}] {}", cols.join("  "))
                    }
                    other => format_scalar(other),
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        other => format_scalar(other),
    }
}

pub fn emit_output<T: Serialize>(value: &T, as_json: bool) -> RafsResult<()> {
    if as_json {
        println!("{}", serde_json::to_string_pretty(value)?);
    } else {
        let v = serde_json::to_value(value)?;
        println!("{}", format_human_value(&v));
    }
    Ok(())
}

pub fn run_mkfs(volume: &Path, wal_mb: u64, no_dedup: bool, as_json: bool) -> RafsResult<()> {
    let wal_bytes = wal_mb.max(1) * 1024 * 1024;
    let vol = create_volume_handle(volume, Some(wal_bytes), !no_dedup)?;
    let g = vol.read();
    let info = serde_json::json!({
        "ok": true,
        "volume": volume.display().to_string(),
        "wal_bytes": wal_bytes,
        "dedup_enabled": g.state.dedup_enabled,
        "generation": g.store.superblock.generation,
    });
    emit_output(&info, as_json)
}

pub fn run_import_dir(
    volume: &Path,
    branch: &str,
    src: &Path,
    prefix: &str,
    as_json: bool,
) -> RafsResult<()> {
    let (vol, _) = open_volume_handle(volume)?;
    let stats = vol_import_host_dir(&vol, branch, src, prefix)?;
    emit_output(&stats, as_json)
}

pub fn run_export_dir(
    volume: &Path,
    ref_name: &str,
    dst: &Path,
    as_json: bool,
) -> RafsResult<()> {
    let (vol, _) = open_volume_handle_readonly(volume)?;
    let files = vol_export_to_host_dir(&vol, ref_name, dst)?;
    emit_output(
        &serde_json::json!({ "ok": true, "ref": ref_name, "dst": dst.display().to_string(), "files_exported": files }),
        as_json,
    )
}

pub fn run_mount(
    volume: &Path,
    mountpoint: &Path,
    branch: Option<String>,
    fast_fuse: bool,
) -> RafsResult<()> {
    let (vol, _) = open_volume_handle(volume)?;
    if fast_fuse {
        set_durable_writes(&vol, false);
    }
    let mode = match branch {
        Some(b) => MountMode::SingleBranch(b),
        None => MountMode::MultiBranch,
    };
    let res = run_fuse_foreground(vol.clone(), mountpoint, mode);
    let _ = vol_sync_checkpoint(&vol);
    res
}

pub fn run_write(
    volume: &Path,
    branch: &str,
    path: &str,
    text: Option<String>,
    input_file: Option<&Path>,
    offset: u64,
    agent: Option<String>,
    as_json: bool,
) -> RafsResult<()> {
    let payload = match (text, input_file) {
        (Some(t), _) => t.into_bytes(),
        (None, Some(f)) => std::fs::read(f)?,
        (None, None) => {
            return Err(RafsError::InvalidArgument(
                "provide --text or --input-file".into(),
            ))
        }
    };
    let sum = if let Some(s) = try_fast_write_file_v2(volume, branch, path, offset, &payload, true, agent.clone())? {
        s
    } else {
        let (vol, _) = open_volume_handle(volume)?;
        vol_write_file(&vol, branch, path, offset, &payload, true, agent)?
    };
    emit_output(
        &serde_json::json!({
            "ok": true,
            "branch": branch,
            "path": path,
            "bytes_written": sum.bytes_written,
            "new_size": sum.new_size,
            "cow_blocks_written": sum.cow_blocks_written,
            "dedup_hits": sum.dedup_hits,
            "content_hash": sum.content_hash,
        }),
        as_json,
    )
}

pub fn run_read(volume: &Path, ref_name: &str, path: &str, as_json: bool) -> RafsResult<()> {
    let bytes = read_file_fast(volume, ref_name, path)?;
    if as_json {
        emit_output(
            &serde_json::json!({
                "ref": ref_name,
                "path": path,
                "size": bytes.len(),
                "content_utf8": String::from_utf8_lossy(&bytes),
            }),
            true,
        )
    } else {
        std::io::stdout().write_all(&bytes)?;
        Ok(())
    }
}

pub fn run_ls(volume: &Path, ref_name: &str, path: &str, as_json: bool) -> RafsResult<()> {
    let (state, _) = open_volume_trees_readonly(volume, false)?;
    let entries = readdir_entries(resolve_ref_tree(&state, ref_name)?, path)?;
    emit_output(&entries, as_json)
}

pub fn run_clone(
    volume: &Path,
    branch: &str,
    src: &str,
    dst: &str,
    agent: Option<String>,
    as_json: bool,
) -> RafsResult<()> {
    if let Some(stats) = try_fast_clone_file(volume, branch, src, dst, agent.clone())? {
        return emit_output(&stats, as_json);
    }
    let (vol, _) = open_volume_handle(volume)?;
    let stats = vol_reflink(&vol, branch, src, dst, agent)?;
    emit_output(&stats, as_json)
}

pub fn run_stats(volume: &Path, as_json: bool) -> RafsResult<()> {
    let sum = open_volume_summary_readonly(volume)?;
    let file_size = std::fs::metadata(volume).map(|m| m.len()).unwrap_or(0);
    let info = serde_json::json!({
        "volume": volume.display().to_string(),
        "image_file_bytes": file_size,
        "health": sum.health,
        "generation": sum.superblock.generation,
        "wal_epoch": sum.superblock.wal_epoch,
        "commit_seq": sum.superblock.commit_seq,
        "branches": sum.branches.len(),
        "snapshots": sum.snapshots.len(),
        "checkpoints": sum.checkpoints.len(),
        "guardrails": sum.guardrails.len(),
        "audit_events": sum.audit_log.len(),
        "live_extents": sum.live_extents,
        "live_extent_bytes": sum.live_extent_bytes,
        "free_slots": sum.free_slots_count,
        "dedup_enabled": sum.dedup_enabled,
        "dedup_hits": sum.dedup_hits,
        "dedup_saved_bytes": sum.dedup_saved_bytes,
        "recovery": sum.recovery,
    });
    emit_output(&info, as_json)
}

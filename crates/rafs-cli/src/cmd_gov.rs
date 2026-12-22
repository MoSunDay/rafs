use crate::cli::{GuardCmd, LeaseCmd, QuotaCmd, TagCmd};
use crate::cmd_core::emit_output;
use rafs_core::{GuardRule, GuardScope, QuotaPolicy, RafsResult};
use rafs_engine::{
    add_guardrail, compute_branch_usage_fast, try_fast_add_guardrail, try_fast_reap_expired_branches, try_fast_remove_guardrail,
    get_tags_fast, try_fast_renew_branch_lease, try_fast_set_branch_lease,
    try_fast_set_branch_quota, try_fast_set_tag, export_stream_fast, find_duplicate_files, import_stream,
    open_volume_handle, open_volume_handle_readonly, open_volume_summary_readonly,
    open_volume_trees_readonly, query_ref_files,
    reap_expired_branches, remove_guardrail, renew_branch_lease, run_fsck_image, run_salvage,
    run_scrub, set_branch_lease, set_branch_quota, vol_set_tag, QueryFilter,
    VolumeInner,
};
use std::path::Path;

pub fn run_quota(volume: &Path, action: QuotaCmd, as_json: bool) -> RafsResult<()> {
    match action {
        QuotaCmd::Set { branch, max_bytes, max_inodes } => {
            let policy = QuotaPolicy { max_exclusive_bytes: max_bytes, max_inodes };
            if let Some(m) = try_fast_set_branch_quota(volume, &branch, policy.clone())? {
                return emit_output(&m, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let m = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                set_branch_quota(store, state, &branch, policy)?
            };
            emit_output(&m, as_json)
        }
        QuotaCmd::Show { branch } => {
            emit_output(&compute_branch_usage_fast(volume, &branch)?, as_json)
        }
    }
}

pub fn run_lease(volume: &Path, action: LeaseCmd, as_json: bool) -> RafsResult<()> {
    match action {
        LeaseCmd::Set { branch, ttl_secs, owner } => {
            if let Some(l) = try_fast_set_branch_lease(volume, &branch, ttl_secs, owner.clone())? {
                return emit_output(&l, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let l = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                set_branch_lease(store, state, &branch, ttl_secs, owner)?
            };
            emit_output(&l, as_json)
        }
        LeaseCmd::Renew { branch, ttl_secs } => {
            if let Some(l) = try_fast_renew_branch_lease(volume, &branch, ttl_secs)? {
                return emit_output(&l, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let l = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                renew_branch_lease(store, state, &branch, ttl_secs)?
            };
            emit_output(&l, as_json)
        }
        LeaseCmd::Reap => {
            if let Some(r) = try_fast_reap_expired_branches(volume, None)? {
                return emit_output(&r, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let r = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                reap_expired_branches(store, state, None)?
            };
            emit_output(&r, as_json)
        }
    }
}

pub fn run_guard(volume: &Path, action: GuardCmd, as_json: bool) -> RafsResult<()> {
    match action {
        GuardCmd::Add { id, pattern, branch } => {
            let scope = match branch {
                Some(b) => GuardScope::Branch(b),
                None => GuardScope::Volume,
            };
            let rule_in = GuardRule { id, pattern, scope, deny_write: true, deny_delete: true, deny_rename: true };
            if let Some(rule) = try_fast_add_guardrail(volume, rule_in.clone())? {
                return emit_output(&rule, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let rule = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                add_guardrail(store, state, rule_in)?
            };
            emit_output(&rule, as_json)
        }
        GuardCmd::List { branch } => {
            let sum = open_volume_summary_readonly(volume)?;
            let rules: Vec<GuardRule> = sum
                .guardrails
                .into_iter()
                .filter(|r| match (&r.scope, branch.as_deref()) {
                    (GuardScope::Volume, _) => true,
                    (GuardScope::Branch(b), Some(target)) => b == target,
                    (GuardScope::Branch(_), None) => true,
                })
                .collect();
            emit_output(&rules, as_json)
        }
        GuardCmd::Remove { id } => {
            if let Some(rule) = try_fast_remove_guardrail(volume, &id)? {
                return emit_output(&rule, as_json);
            }
            let (vol, _) = open_volume_handle(volume)?;
            let rule = {
                let mut g = vol.write();
                let VolumeInner { store, state, .. } = &mut *g;
                remove_guardrail(store, state, &id)?
            };
            emit_output(&rule, as_json)
        }
    }
}

pub fn run_query(
    volume: &Path,
    ref_name: &str,
    prefix: Option<String>,
    glob: Option<String>,
    ext: Option<String>,
    tag_key: Option<String>,
    tag_value: Option<String>,
    changed_since: Option<String>,
    duplicates: bool,
    as_json: bool,
) -> RafsResult<()> {
    let (state, _) = open_volume_trees_readonly(volume, false)?;
    if duplicates {
        return emit_output(&find_duplicate_files(&state, ref_name)?, as_json);
    }
    let hits = query_ref_files(
        &state,
        ref_name,
        &QueryFilter {
            prefix,
            glob,
            extension: ext,
            min_size: None,
            max_size: None,
            content_hash: None,
            tag_key,
            tag_value,
            changed_since_ref: changed_since,
        },
    )?;
    emit_output(&hits, as_json)
}

pub fn run_tag(volume: &Path, action: TagCmd, as_json: bool) -> RafsResult<()> {
    match action {
        TagCmd::Set { branch, path, key, value, agent } => {
            if try_fast_set_tag(volume, &branch, &path, &key, &value, agent.clone())?.is_none() {
                let (vol, _) = open_volume_handle(volume)?;
                vol_set_tag(&vol, &branch, &path, &key, &value, agent)?;
            }
            emit_output(
                &serde_json::json!({ "ok": true, "branch": branch, "path": path, "key": key, "value": value }),
                as_json,
            )
        }
        TagCmd::Get { ref_name, path } => {
            emit_output(&get_tags_fast(volume, &ref_name, &path)?, as_json)
        }
    }
}

pub fn run_fsck(volume: &Path, as_json: bool) -> RafsResult<bool> {
    let rep = run_fsck_image(volume)?;
    emit_output(&rep, as_json)?;
    Ok(rep.ok)
}

pub fn run_scrub_cmd(volume: &Path, as_json: bool) -> RafsResult<bool> {
    let (vol, _) = open_volume_handle(volume)?;
    let rep = {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        run_scrub(store, state)?
    };
    emit_output(&rep, as_json)?;
    Ok(rep.corrupted.is_empty())
}

pub fn run_salvage_cmd(volume: &Path, ref_name: &str, out: &Path, as_json: bool) -> RafsResult<()> {
    let (vol, _) = open_volume_handle_readonly(volume)?;
    let g = vol.read();
    let rep = run_salvage(&g.store, &g.state, ref_name, out)?;
    emit_output(&rep, as_json)
}

pub fn run_export_cmd(
    volume: &Path,
    ref_name: &str,
    from: Option<&str>,
    out: &Path,
    as_json: bool,
) -> RafsResult<()> {
    let rep = export_stream_fast(volume, ref_name, from, out)?;
    emit_output(&rep, as_json)
}

pub fn run_import_cmd(
    volume: &Path,
    file: &Path,
    name: &str,
    as_branch: bool,
    as_json: bool,
) -> RafsResult<()> {
    let (vol, _) = open_volume_handle(volume)?;
    let rep = {
        let mut g = vol.write();
        let VolumeInner { store, state, .. } = &mut *g;
        import_stream(store, state, file, name, as_branch)?
    };
    emit_output(&rep, as_json)
}

use crate::state::{append_wal_mutation, ensure_writable, push_audit, MetaPolicyOp, VolumeState, WalMutation};
use crate::tree::{lookup_node, FsNode, FsTree, NodeKind};
use glob::Pattern;
use rafs_core::{normalize_path, AuditOp, GuardRule, GuardScope, RafsError, RafsResult};
use rafs_storage::StorageState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardOp {
    Write,
    Delete,
    Rename,
}

pub fn add_guardrail(
    store: &mut StorageState,
    state: &mut VolumeState,
    rule: GuardRule,
) -> RafsResult<GuardRule> {
    ensure_writable(store, state)?;
    if rule.id.is_empty() || rule.pattern.is_empty() {
        return Err(RafsError::InvalidArgument(
            "guardrail id and pattern must be non-empty".into(),
        ));
    }
    let _ = Pattern::new(&canonical_pattern(&rule.pattern))
        .map_err(|e| RafsError::InvalidArgument(format!("invalid glob pattern: {e}")))?;
    state.guardrails.retain(|r| r.id != rule.id);
    state.guardrails.push(rule.clone());
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::AddGuardrail { rule: rule.clone() },
        updated_at_ms: rafs_core::now_ms(),
        content_seq: state.content_seq,
        audit: None,
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(rule)
}

pub fn remove_guardrail(
    store: &mut StorageState,
    state: &mut VolumeState,
    rule_id: &str,
) -> RafsResult<GuardRule> {
    ensure_writable(store, state)?;
    let pos = state
        .guardrails
        .iter()
        .position(|r| r.id == rule_id)
        .ok_or_else(|| RafsError::NotFound(format!("guardrail '{rule_id}' not found")))?;
    let removed = state.guardrails.remove(pos);
    let wal_mut = WalMutation::MetaPolicy {
        op: MetaPolicyOp::RemoveGuardrail { rule_id: rule_id.to_string() },
        updated_at_ms: rafs_core::now_ms(),
        content_seq: state.content_seq,
        audit: None,
    };
    append_wal_mutation(store, state, &wal_mut)?;
    Ok(removed)
}

pub fn list_guardrails(state: &VolumeState, branch: Option<&str>) -> Vec<GuardRule> {
    state
        .guardrails
        .iter()
        .filter(|r| match (&r.scope, branch) {
            (GuardScope::Volume, _) => true,
            (GuardScope::Branch(b), Some(target)) => b == target,
            (GuardScope::Branch(_), None) => true,
        })
        .cloned()
        .collect()
}

pub(crate) fn canonical_pattern(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

fn static_prefix(pattern: &str) -> String {
    let mut parts = Vec::new();
    for seg in pattern.trim_start_matches('/').split('/') {
        if seg.contains('*') || seg.contains('?') || seg.contains('[') {
            break;
        }
        if !seg.is_empty() {
            parts.push(seg);
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

pub fn matches_guard_pattern(pattern: &str, norm_path: &str, op: GuardOp) -> bool {
    // zero-alloc fast path for common `/prefix/**` write checks
    if matches!(op, GuardOp::Write) && pattern.starts_with('/') {
        if let Some(prefix) = pattern.strip_suffix("/**") {
            if !prefix.contains('*') && !prefix.contains('?') && !prefix.contains('[') {
                return norm_path == prefix
                    || (norm_path.len() > prefix.len()
                        && norm_path.starts_with(prefix)
                        && norm_path.as_bytes()[prefix.len()] == b'/');
            }
        }
    }
    let canon = canonical_pattern(pattern);
    if let Ok(pat) = Pattern::new(&canon) {
        if pat.matches(norm_path) {
            return true;
        }
        // Handle `/eval/**` matching `/eval` itself or nested paths
        if let Some(base) = canon.strip_suffix("/**") {
            if norm_path == base || norm_path.starts_with(&format!("{base}/")) {
                return true;
            }
        }
    }
    // Anti-bypass: block deleting or renaming any ancestor directory of a protected prefix
    if matches!(op, GuardOp::Delete | GuardOp::Rename) {
        let prefix = static_prefix(&canon);
        if prefix != "/"
            && (norm_path == prefix || prefix.starts_with(&format!("{norm_path}/")))
        {
            return true;
        }
    }
    false
}

pub fn enforce_guardrails(
    state: &mut VolumeState,
    branch: &str,
    op: GuardOp,
    raw_path: &str,
    agent_id: Option<String>,
) -> RafsResult<()> {
    if !state.branches.contains_key(branch) {
        return Err(RafsError::NotFound(format!("branch '{branch}' not found")));
    }
    if state.guardrails.is_empty() {
        return Ok(());
    }
    let norm = normalize_path(raw_path)?;
    let hit = state.guardrails.iter().find(|r| {
        let scope_ok = match &r.scope {
            GuardScope::Volume => true,
            GuardScope::Branch(b) => b == branch,
        };
        if !scope_ok {
            return false;
        }
        let op_denied = match op {
            GuardOp::Write => r.deny_write,
            GuardOp::Delete => r.deny_delete,
            GuardOp::Rename => r.deny_rename,
        };
        op_denied && matches_guard_pattern(&r.pattern, &norm, op)
    });
    if let Some(rule) = hit {
        let rule_id = rule.id.clone();
        push_audit(
            state,
            branch,
            agent_id,
            AuditOp::GuardrailDenied,
            Some(norm.clone()),
            None,
            None,
            format!("guardrail '{rule_id}' blocked {op:?} on '{norm}'"),
        );
        return Err(RafsError::GuardrailDenied {
            path: norm,
            rule_id,
        });
    }
    Ok(())
}

fn find_protected_descendant(
    state: &VolumeState,
    branch: &str,
    op: GuardOp,
    node: &FsNode,
    cur_path: &str,
) -> Option<(String, String)> {
    let NodeKind::Dir { entries } = &node.kind else {
        return None;
    };
    for (name, child) in entries {
        let cp = if cur_path == "/" { format!("/{name}") } else { format!("{cur_path}/{name}") };
        if let Some(rule) = state.guardrails.iter().find(|r| {
            let scope_ok = match &r.scope {
                GuardScope::Volume => true,
                GuardScope::Branch(b) => b == branch,
            };
            let op_denied = match op {
                GuardOp::Write => r.deny_write,
                GuardOp::Delete => r.deny_delete,
                GuardOp::Rename => r.deny_rename,
            };
            scope_ok && op_denied && matches_guard_pattern(&r.pattern, &cp, op)
        }) {
            return Some((cp, rule.id.clone()));
        }
        if let Some(hit) = find_protected_descendant(state, branch, op, child, &cp) {
            return Some(hit);
        }
    }
    None
}

pub fn enforce_guardrails_with_tree(
    state: &mut VolumeState,
    tree: &FsTree,
    branch: &str,
    op: GuardOp,
    raw_path: &str,
    agent_id: Option<String>,
) -> RafsResult<()> {
    enforce_guardrails(state, branch, op, raw_path, agent_id.clone())?;
    if state.guardrails.is_empty() || !matches!(op, GuardOp::Delete | GuardOp::Rename) {
        return Ok(());
    }
    let norm = normalize_path(raw_path)?;
    if let Ok(node) = lookup_node(tree, &norm) {
        if let Some((desc_path, rule_id)) = find_protected_descendant(state, branch, op, &node, &norm) {
            push_audit(
                state,
                branch,
                agent_id,
                AuditOp::GuardrailDenied,
                Some(norm.clone()),
                None,
                None,
                format!("guardrail '{rule_id}' blocked {op:?} on '{norm}' (contains protected '{desc_path}')"),
            );
            return Err(RafsError::GuardrailDenied { path: norm, rule_id });
        }
    }
    Ok(())
}

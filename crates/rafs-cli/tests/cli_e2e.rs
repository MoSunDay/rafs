use std::fs;
use std::process::Command;
use tempfile::tempdir;

fn run_rafs(args: &[&str]) -> (bool, String, String) {
    let bin = env!("CARGO_BIN_EXE_rafs");
    let out = Command::new(bin).args(args).output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn end_to_end_ai_multi_agent_cli_workflow() {
    let dir = tempdir().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("eval")).unwrap();
    fs::write(repo.join("src/main.rs"), "fn main() { println!(\"v0\"); }\n").unwrap();
    fs::write(repo.join("eval/test.py"), "assert 1 + 1 == 2\n").unwrap();

    let vol = dir.path().join("ai.rafs");
    let vol_s = vol.to_str().unwrap();

    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "mkfs"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "import-dir", "--src", repo.to_str().unwrap()]);
    assert!(ok, "{err}");
    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "snapshot", "create", "base-v0", "--pin"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "guard", "add", "--id", "lock-eval", "--pattern", "/eval/**"]);
    assert!(ok, "{err}");

    // Fork 2 agent branches with exclusive quota & TTL
    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "branch", "fork", "base-v0", "agent-1", "--max-bytes", "65536", "--ttl-secs", "3600", "--agent", "agent-1"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "branch", "fork", "base-v0", "agent-2", "--agent", "agent-2"]);
    assert!(ok, "{err}");

    // Guardrail blocks agent-1 from tampering with /eval/test.py
    let (ok_cheat, _, err_cheat) = run_rafs(&["--volume", vol_s, "write", "--branch", "agent-1", "--path", "/eval/test.py", "--text", "cheat"]);
    assert!(!ok_cheat);
    assert!(err_cheat.contains("guardrail"));

    // Agent-1 edits src/main.rs, tags it, takes semantic checkpoint
    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "write", "--branch", "agent-1", "--path", "/src/main.rs", "--text", "fn main() { println!(\"v1-agent1\"); }\n", "--agent", "agent-1"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "tag", "set", "--branch", "agent-1", "--path", "/src/main.rs", "--key", "owner", "--value", "agent-1"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "checkpoint", "create", "--branch", "agent-1", "--agent", "agent-1", "--task", "t1", "--step", "1", "--tool", "edit", "--reason", "impl v1"]);
    assert!(ok, "{err}");

    // Agent-2 adds /src/helper.rs (disjoint from agent-1)
    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "write", "--branch", "agent-2", "--path", "/src/helper.rs", "--text", "pub fn help() {}\n", "--agent", "agent-2"]);
    assert!(ok, "{err}");

    // O(changed) diff + query + 3-way merge of both agents into main
    let (ok, diff_out, err) = run_rafs(&["--volume", vol_s, "--json", "diff", "base-v0", "agent-1"]);
    assert!(ok, "{err}");
    assert!(diff_out.contains("/src/main.rs"));

    let (ok, q_out, err) = run_rafs(&["--volume", vol_s, "--json", "query", "--ref", "agent-1", "--tag-key", "owner", "--tag-value", "agent-1", "--changed-since", "base-v0"]);
    assert!(ok, "{err}");
    assert!(q_out.contains("/src/main.rs"));

    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "merge", "agent-1", "--into", "main"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "merge", "agent-2", "--into", "main"]);
    assert!(ok, "{err}");

    let (ok, read_out, err) = run_rafs(&["--volume", vol_s, "read", "--ref", "main", "--path", "/src/main.rs"]);
    assert!(ok, "{err}");
    assert!(read_out.contains("v1-agent1"));
    let (ok, help_out, err) = run_rafs(&["--volume", vol_s, "read", "--ref", "main", "--path", "/src/helper.rs"]);
    assert!(ok, "{err}");
    assert!(help_out.contains("pub fn help"));

    // Incremental delta export -> import into fresh replica volume -> fsck both
    let full_arc = dir.path().join("base.rfsdelta");
    let inc_arc = dir.path().join("delta.rfsdelta");
    let vol2 = dir.path().join("replica.rafs");
    let vol2_s = vol2.to_str().unwrap();

    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "export", "--ref", "base-v0", "--out", full_arc.to_str().unwrap()]);
    assert!(ok, "{err}");
    let (ok, _, err) = run_rafs(&["--volume", vol_s, "--json", "export", "--ref", "main", "--from", "base-v0", "--out", inc_arc.to_str().unwrap()]);
    assert!(ok, "{err}");

    let (ok, _, err) = run_rafs(&["--volume", vol2_s, "--json", "mkfs"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run_rafs(&["--volume", vol2_s, "--json", "import", "--file", full_arc.to_str().unwrap(), "--name", "base-v0"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run_rafs(&["--volume", vol2_s, "--json", "import", "--file", inc_arc.to_str().unwrap(), "--name", "replicated-main", "--as-branch"]);
    assert!(ok, "{err}");

    let (ok, fsck1, err) = run_rafs(&["--volume", vol_s, "--json", "fsck"]);
    assert!(ok, "{err}\n{fsck1}");
    let (ok, fsck2, err) = run_rafs(&["--volume", vol2_s, "--json", "fsck"]);
    assert!(ok, "{err}\n{fsck2}");
}

#[test]
fn cli_fork_batch_and_bug09_human_vs_json_output() {
    let dir = tempdir().unwrap();
    let vol = dir.path().join("batch.rafs");
    let vol_s = vol.to_str().unwrap();

    let (ok, mk_human, err) = run_rafs(&["--volume", vol_s, "mkfs"]);
    assert!(ok, "{err}");
    // BUG-09: Default (non-JSON) output must be human-readable key: value, NOT raw JSON braces
    assert!(!mk_human.trim_start().starts_with('{'), "expected human output, got JSON: {mk_human}");
    assert!(mk_human.contains("ok") && mk_human.contains("true"));

    let (ok, _, err) = run_rafs(&["--volume", vol_s, "write", "--branch", "main", "--path", "/seed.txt", "--text", "hello-batch"]);
    assert!(ok, "{err}");
    let (ok, _, err) = run_rafs(&["--volume", vol_s, "snapshot", "create", "base-v1", "--pin"]);
    assert!(ok, "{err}");

    // Single-command batch fork of 32 overlay branches
    let (ok, fb_json, err) = run_rafs(&[
        "--volume", vol_s, "--json", "branch", "fork-batch", "base-v1",
        "--prefix", "agent-", "--count", "32", "--max-bytes", "65536", "--ttl-secs", "3600",
    ]);
    assert!(ok, "{err}");
    let parsed: serde_json::Value = serde_json::from_str(&fb_json).unwrap();
    assert_eq!(parsed["count"], 32);
    assert_eq!(parsed["branches"][0], "agent-00");
    assert_eq!(parsed["branches"][31], "agent-31");

    // Verify stats human vs --json output distinction
    let (ok, st_human, err) = run_rafs(&["--volume", vol_s, "stats"]);
    assert!(ok, "{err}");
    assert!(!st_human.trim_start().starts_with('{'));
    assert!(st_human.contains("branches"));

    let (ok, st_json, err) = run_rafs(&["--volume", vol_s, "--json", "stats"]);
    assert!(ok, "{err}");
    let st_v: serde_json::Value = serde_json::from_str(&st_json).unwrap();
    assert_eq!(st_v["branches"], 33); // main + 32 agents

    let (ok, fsck_out, err) = run_rafs(&["--volume", vol_s, "--json", "fsck"]);
    assert!(ok, "{err}\n{fsck_out}");
    let fv: serde_json::Value = serde_json::from_str(&fsck_out).unwrap();
    assert_eq!(fv["ok"], true);
}

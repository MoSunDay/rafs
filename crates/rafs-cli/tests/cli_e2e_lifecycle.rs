use serde_json::Value;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::process::Command;
use tempfile::tempdir;

fn rafs(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rafs")).args(args).output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn rafs_ok(args: &[&str]) -> String {
    let (code, out, err) = rafs(args);
    assert_eq!(code, 0, "cmd {args:?} failed (code={code})\nstdout: {out}\nstderr: {err}");
    out
}

fn rafs_json(args: &[&str]) -> Value {
    let out = rafs_ok(args);
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad json for {args:?}: {e}\nraw: {out}"))
}

#[test]
fn cli_e2e_core_cow_snapshot_branch_merge_rollback_and_export_dir() {
    let dir = tempdir().unwrap();
    let vol = dir.path().join("lifecycle.rafs");
    let v = vol.to_str().unwrap();

    // 1. mkfs + import-dir (with mode 0o755 executable & symlink)
    let mk = rafs_json(&["--volume", v, "--json", "mkfs", "--wal-mb", "8"]);
    assert_eq!(mk["ok"], true);

    let seed = dir.path().join("seed");
    fs::create_dir_all(seed.join("bin")).unwrap();
    fs::create_dir_all(seed.join("docs")).unwrap();
    fs::write(seed.join("bin/run.sh"), "#!/bin/sh\necho ok\n").unwrap();
    fs::set_permissions(seed.join("bin/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(seed.join("docs/readme.txt"), "hello rafs v0").unwrap();
    symlink("../bin/run.sh", seed.join("docs/link_run")).unwrap();

    let imp = rafs_json(&[
        "--volume", v, "--json", "import-dir", "--branch", "main",
        "--src", seed.to_str().unwrap(), "--prefix", "/app",
    ]);
    assert!(imp["files_imported"].as_u64().unwrap() >= 2);

    // 2. ls, read (raw & --json), write (--text, --input-file, --offset), clone, stats (human vs --json)
    let ls_j = rafs_json(&["--volume", v, "--json", "ls", "--ref", "main", "--path", "/app/docs"]);
    assert!(ls_j.to_string().contains("readme.txt"));
    let raw_read = rafs_ok(&["--volume", v, "read", "--ref", "main", "--path", "/app/docs/readme.txt"]);
    assert_eq!(raw_read, "hello rafs v0");
    let json_read = rafs_json(&["--volume", v, "--json", "read", "--ref", "main", "--path", "/app/docs/readme.txt"]);
    assert_eq!(json_read["size"], 13);

    let payload_file = dir.path().join("blob.bin");
    fs::write(&payload_file, b"ABCDEFGH12345678").unwrap();
    rafs_ok(&[
        "--volume", v, "write", "--branch", "main", "--path", "/app/blob.bin",
        "--input-file", payload_file.to_str().unwrap(), "--agent", "builder",
    ]);
    rafs_ok(&[
        "--volume", v, "write", "--branch", "main", "--path", "/app/blob.bin",
        "--text", "ZZZZ", "--offset", "4", "--agent", "builder",
    ]);
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "main", "--path", "/app/blob.bin"]), "ABCDZZZZ12345678");
    rafs_ok(&[
        "--volume", v, "clone", "--branch", "main", "--src", "/app/blob.bin",
        "--dst", "/app/blob_clone.bin", "--agent", "builder",
    ]);
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "main", "--path", "/app/blob_clone.bin"]), "ABCDZZZZ12345678");

    let stats_human = rafs_ok(&["--volume", v, "stats"]);
    assert!(!stats_human.trim_start().starts_with('{') && stats_human.contains("branches"));
    let stats_j = rafs_json(&["--volume", v, "--json", "stats"]);
    assert_eq!(stats_j["branches"], 1);

    // 3. snapshot create/list/inspect/pin/unpin/at(--seq & --ts-ms)/retention/delete(--force)
    let s1 = rafs_json(&["--volume", v, "--json", "snapshot", "create", "s1", "--branch", "main", "--pin", "--agent", "ops"]);
    let s1_seq = s1["snapshot_seq"].as_u64().unwrap();
    let s1_ts = s1["created_at_ms"].as_u64().unwrap();
    rafs_ok(&["--volume", v, "write", "--branch", "main", "--path", "/app/v2.txt", "--text", "v2"]);
    let s2 = rafs_json(&["--volume", v, "--json", "snapshot", "create", "s2", "--branch", "main"]);
    let _s2_seq = s2["snapshot_seq"].as_u64().unwrap();
    rafs_ok(&["--volume", v, "write", "--branch", "main", "--path", "/app/v3.txt", "--text", "v3"]);
    rafs_ok(&["--volume", v, "snapshot", "create", "s3", "--branch", "main"]);

    let slist = rafs_json(&["--volume", v, "--json", "snapshot", "list"]);
    assert_eq!(slist.as_array().unwrap().len(), 3);
    let sinsp = rafs_json(&["--volume", v, "--json", "snapshot", "inspect", "s1"]);
    assert_eq!(sinsp["meta"]["pinned"], true);
    let sat_seq = rafs_json(&["--volume", v, "--json", "snapshot", "at", "--seq", &s1_seq.to_string()]);
    assert_eq!(sat_seq["name"], "s1");
    let sat_ts = rafs_json(&["--volume", v, "--json", "snapshot", "at", "--ts-ms", &(s1_ts + 1).to_string()]);
    assert!(sat_ts["snapshot_seq"].as_u64().unwrap() >= s1_seq);

    // Unpin + pin roundtrip, then retention keeps pinned s1 + last 1 (s3) and deletes s2!
    rafs_ok(&["--volume", v, "snapshot", "unpin", "s1"]);
    rafs_ok(&["--volume", v, "snapshot", "pin", "s1"]);
    let ret = rafs_json(&["--volume", v, "--json", "snapshot", "retention", "--keep-last", "1"]);
    assert!(ret["deleted_snapshots"].as_array().unwrap().iter().any(|x| x == "s2"));
    assert!(ret["kept_snapshots"].as_array().unwrap().iter().any(|x| x == "s1"));
    assert!(ret["kept_snapshots"].as_array().unwrap().iter().any(|x| x == "s3"));
    rafs_ok(&["--volume", v, "snapshot", "delete", "s3", "--force"]);

    // 4. branch fork (snap & branch), fork-batch --width, list, inspect, reset, promote, delete
    rafs_ok(&["--volume", v, "branch", "fork", "s1", "ag_a", "--agent", "a"]);
    rafs_ok(&["--volume", v, "branch", "fork", "main", "ag_b", "--agent", "b"]);
    let fb = rafs_json(&[
        "--volume", v, "--json", "branch", "fork-batch", "s1",
        "--prefix", "worker-", "--count", "3", "--width", "3", "--max-bytes", "65536",
        "--max-inodes", "50", "--ttl-secs", "3600", "--agent", "orch",
    ]);
    assert_eq!(fb["branches"][0], "worker-000");
    assert_eq!(fb["branches"][2], "worker-002");

    let blist = rafs_json(&["--volume", v, "--json", "branch", "list"]);
    assert!(blist.as_array().unwrap().len() >= 6);
    rafs_ok(&["--volume", v, "write", "--branch", "ag_a", "--path", "/app/docs/readme.txt", "--text", "ag_a-edit"]);
    let binsp = rafs_json(&["--volume", v, "--json", "branch", "inspect", "ag_a"]);
    assert!(binsp["exclusive_cow_bytes"].as_u64().unwrap() > 0);
    let diff_j = rafs_json(&["--volume", v, "--json", "diff", "s1", "ag_a"]);
    assert!(diff_j.to_string().contains("/app/docs/readme.txt"));

    // Reset ag_a back to s1 -> edit gone
    rafs_ok(&["--volume", v, "branch", "reset", "ag_a"]);
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "ag_a", "--path", "/app/docs/readme.txt"]), "hello rafs v0");

    // 5. 3-way merge: abort conflict (exit code 2 + zero mutation!), ours, theirs
    rafs_ok(&["--volume", v, "branch", "fork", "s1", "m_target"]);
    rafs_ok(&["--volume", v, "branch", "fork", "s1", "m_src"]);
    rafs_ok(&["--volume", v, "write", "--branch", "m_target", "--path", "/app/conflict.txt", "--text", "ours-val"]);
    rafs_ok(&["--volume", v, "write", "--branch", "m_src", "--path", "/app/conflict.txt", "--text", "theirs-val"]);
    rafs_ok(&["--volume", v, "write", "--branch", "m_src", "--path", "/app/only_src.txt", "--text", "clean-add"]);

    let (m_code, m_out, _) = rafs(&["--volume", v, "--json", "merge", "m_src", "--into", "m_target", "--strategy", "abort", "--agent", "merger"]);
    assert_eq!(m_code, 2, "abort conflict must exit 2, stdout={m_out}");
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "m_target", "--path", "/app/conflict.txt"]), "ours-val");
    assert_ne!(rafs(&["--volume", v, "read", "--ref", "m_target", "--path", "/app/only_src.txt"]).0, 0);

    rafs_ok(&["--volume", v, "merge", "m_src", "--into", "m_target", "--strategy", "ours", "--agent", "merger"]);
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "m_target", "--path", "/app/conflict.txt"]), "ours-val");
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "m_target", "--path", "/app/only_src.txt"]), "clean-add");

    rafs_ok(&["--volume", v, "write", "--branch", "m_src", "--path", "/app/conflict.txt", "--text", "theirs-v02"]);
    rafs_ok(&["--volume", v, "merge", "m_src", "--into", "m_target", "--strategy", "theirs", "--agent", "merger"]);
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "m_target", "--path", "/app/conflict.txt"]), "theirs-v02");

    // 6. promote + rollback (with safety snapshot) + delete branch
    rafs_ok(&["--volume", v, "branch", "promote", "m_target", "--into", "main", "--agent", "release"]);
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "main", "--path", "/app/conflict.txt"]), "theirs-v02");

    let rb = rafs_json(&["--volume", v, "--json", "rollback", "--target", "s1", "--branch", "main", "--agent", "sre"]);
    let safety = rb["safety_snapshot"].as_str().unwrap().to_string();
    assert!(!safety.is_empty());
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "main", "--path", "/app/docs/readme.txt"]), "hello rafs v0");
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", &safety, "--path", "/app/conflict.txt"]), "theirs-v02");

    rafs_ok(&["--volume", v, "branch", "delete", "worker-000", "--force"]);

    // 7. export-dir preserves bytes, 0o755 executable bit, and symlink target
    let exp = dir.path().join("exported");
    rafs_ok(&["--volume", v, "export-dir", "--ref", "main", "--dst", exp.to_str().unwrap()]);
    assert_eq!(fs::read_to_string(exp.join("app/docs/readme.txt")).unwrap(), "hello rafs v0");
    let run_mode = fs::metadata(exp.join("app/bin/run.sh")).unwrap().permissions().mode() & 0o777;
    assert_eq!(run_mode, 0o755);
    assert_eq!(fs::read_link(exp.join("app/docs/link_run")).unwrap().to_str().unwrap(), "../bin/run.sh");

    let fsck = rafs_json(&["--volume", v, "--json", "fsck"]);
    assert_eq!(fsck["ok"], true);
}

#[test]
fn cli_e2e_governance_checkpoint_log_quota_lease_guard_tag_and_query() {
    let dir = tempdir().unwrap();
    let vol = dir.path().join("gov.rafs");
    let v = vol.to_str().unwrap();

    rafs_ok(&["--volume", v, "mkfs", "--wal-mb", "8"]);
    let gseed = dir.path().join("gseed");
    fs::create_dir_all(gseed.join("src")).unwrap();
    fs::create_dir_all(gseed.join("eval")).unwrap();
    fs::write(gseed.join("src/lib.rs"), "pub fn a() {}").unwrap();
    fs::write(gseed.join("src/dup.rs"), "pub fn a() {}").unwrap();
    fs::write(gseed.join("eval/bench.py"), "assert True").unwrap();
    rafs_ok(&["--volume", v, "import-dir", "--branch", "main", "--src", gseed.to_str().unwrap(), "--prefix", "/"]);
    rafs_ok(&["--volume", v, "snapshot", "create", "base", "--branch", "main"]);

    // 1. checkpoint create / list (filtered) / changed-since / restore
    let ck1 = rafs_json(&[
        "--volume", v, "--json", "checkpoint", "create", "--branch", "main",
        "--agent", "agent-x", "--task", "task-42", "--step", "1",
        "--tool", "edit", "--reason", "before-refactor", "--pin",
    ]);
    let ck1_id = ck1["id"].as_str().unwrap().to_string();
    rafs_ok(&["--volume", v, "write", "--branch", "main", "--path", "/src/lib.rs", "--text", "pub fn broken() {}", "--agent", "agent-x"]);
    let ck_list = rafs_json(&[
        "--volume", v, "--json", "checkpoint", "list", "--branch", "main", "--agent", "agent-x", "--task", "task-42",
    ]);
    assert_eq!(ck_list.as_array().unwrap().len(), 1);
    let changed = rafs_json(&["--volume", v, "--json", "checkpoint", "changed-since", "--branch", "main", &ck1_id]);
    assert!(changed.to_string().contains("/src/lib.rs"));
    rafs_ok(&["--volume", v, "checkpoint", "restore", &ck1_id, "--agent", "agent-x"]);
    assert_eq!(rafs_ok(&["--volume", v, "read", "--ref", "main", "--path", "/src/lib.rs"]), "pub fn a() {}");

    // 2. log with filters (--branch, --agent, --path-prefix, --limit)
    let log_j = rafs_json(&[
        "--volume", v, "--json", "log", "--branch", "main", "--agent", "agent-x", "--path-prefix", "/src", "--limit", "5",
    ]);
    assert!(!log_j.as_array().unwrap().is_empty());

    // 3. quota set / show + EDQUOT enforcement
    rafs_ok(&["--volume", v, "branch", "fork", "base", "ag_q"]);
    rafs_ok(&["--volume", v, "quota", "set", "ag_q", "--max-bytes", "4096", "--max-inodes", "20"]);
    let q0 = rafs_json(&["--volume", v, "--json", "quota", "show", "ag_q"]);
    assert_eq!(q0["exclusive_cow_bytes"], 0);
    assert_eq!(q0["policy"]["max_exclusive_bytes"], 4096);
    let big_file = dir.path().join("over.bin");
    fs::write(&big_file, vec![b'Q'; 8192]).unwrap();
    let (q_code, _, q_err) = rafs(&[
        "--volume", v, "write", "--branch", "ag_q", "--path", "/over.bin", "--input-file", big_file.to_str().unwrap(),
    ]);
    assert_ne!(q_code, 0);
    assert!(q_err.to_lowercase().contains("quota"), "expected quota error, got: {q_err}");

    // 4. lease set / renew / reap (dirty overlay reaped + live kept)
    rafs_ok(&["--volume", v, "branch", "fork", "base", "ag_exp"]);
    rafs_ok(&["--volume", v, "branch", "fork", "base", "ag_live"]);
    rafs_ok(&["--volume", v, "write", "--branch", "ag_exp", "--path", "/scratch.txt", "--text", "ephemeral-dirty"]);
    rafs_ok(&["--volume", v, "lease", "set", "ag_exp", "--ttl-secs", "1", "--owner", "bot1"]);
    rafs_ok(&["--volume", v, "lease", "set", "ag_live", "--ttl-secs", "1", "--owner", "bot2"]);
    rafs_ok(&["--volume", v, "lease", "renew", "ag_live", "--ttl-secs", "3600"]);
    std::thread::sleep(std::time::Duration::from_millis(1150));
    let reap = rafs_json(&["--volume", v, "--json", "lease", "reap"]);
    assert!(reap["reaped_branches"].as_array().unwrap().iter().any(|x| x == "ag_exp"));
    let bl = rafs_json(&["--volume", v, "--json", "branch", "list"]);
    assert!(!bl.to_string().contains("\"ag_exp\"") && bl.to_string().contains("\"ag_live\""));

    // 5. guard add (volume-wide & branch-scoped) / list / remove + EROFS + R12-BUG-08 nonexistent branch
    rafs_ok(&["--volume", v, "guard", "add", "--id", "g_eval", "--pattern", "/eval/**"]);
    rafs_ok(&["--volume", v, "guard", "add", "--id", "g_src", "--pattern", "/src/**", "--branch", "ag_live"]);
    let gl = rafs_json(&["--volume", v, "--json", "guard", "list", "--branch", "ag_live"]);
    assert!(gl.to_string().contains("g_eval") && gl.to_string().contains("g_src"));
    let (g_code, _, g_err) = rafs(&["--volume", v, "write", "--branch", "ag_live", "--path", "/eval/bench.py", "--text", "hacked"]);
    assert_ne!(g_code, 0);
    assert!(g_err.to_lowercase().contains("guardrail"), "expected guardrail error, got: {g_err}");
    let (nf_code, _, nf_err) = rafs(&["--volume", v, "write", "--branch", "no_such_br", "--path", "/eval/bench.py", "--text", "x"]);
    assert_ne!(nf_code, 0);
    assert!(nf_err.to_lowercase().contains("not found"), "R12-BUG-08 expected not found, got: {nf_err}");
    rafs_ok(&["--volume", v, "guard", "remove", "g_src"]);
    rafs_ok(&["--volume", v, "write", "--branch", "ag_live", "--path", "/src/new.rs", "--text", "pub fn ok() {}"]);

    // 6. tag set / get + query (--prefix, --glob, --ext, --tag-key, --tag-value, --changed-since, --duplicates)
    rafs_ok(&[
        "--volume", v, "tag", "set", "--branch", "ag_live", "--path", "/src/new.rs",
        "--key", "owner", "--value", "bot2", "--agent", "bot2",
    ]);
    let tg = rafs_json(&["--volume", v, "--json", "tag", "get", "--ref", "ag_live", "--path", "/src/new.rs"]);
    assert_eq!(tg["owner"], "bot2");

    let q_pfx = rafs_json(&["--volume", v, "--json", "query", "--ref", "ag_live", "--prefix", "/src", "--ext", "rs"]);
    assert!(q_pfx.as_array().unwrap().len() >= 3);
    let q_glob = rafs_json(&["--volume", v, "--json", "query", "--ref", "ag_live", "--glob", "*/bench.py"]);
    assert_eq!(q_glob.as_array().unwrap().len(), 1);
    let q_tag = rafs_json(&[
        "--volume", v, "--json", "query", "--ref", "ag_live",
        "--tag-key", "owner", "--tag-value", "bot2", "--changed-since", "base",
    ]);
    assert_eq!(q_tag.as_array().unwrap().len(), 1);
    let q_dup = rafs_json(&["--volume", v, "--json", "query", "--ref", "main", "--duplicates"]);
    assert!(!q_dup.as_object().unwrap().is_empty(), "expected duplicate /src/lib.rs & /src/dup.rs: {q_dup}");

    assert_eq!(rafs_json(&["--volume", v, "--json", "fsck"])["ok"], true);
}

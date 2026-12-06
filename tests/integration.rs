use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

use grok_rewind::diff::{diff_against_live, diff_snapshots, DiffKind, DiffOptions};
use grok_rewind::hook::{install_hooks, percent_encode_path, read_grok_sessions, run_hook};
use grok_rewind::mcp::run_stdio_with;
use grok_rewind::scan::{validate_rel_path, ScanOptions};
use grok_rewind::store::{GcOptions, RestoreOptions, SnapshotRequest, Store};
use serde_json::{json, Value};
use tempfile::TempDir;

fn write_file(root: &Path, rel: &str, data: &[u8]) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, data).unwrap();
}

#[test]
fn snapshot_diff_restore_roundtrip_and_undo_backup() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join(".git/info")).unwrap();
    fs::write(root.join(".git/info/exclude"), "# git exclude\n").unwrap();

    write_file(root, "src/app.rs", b"fn main() { println!(\"v1\"); }\n");
    write_file(root, "notes.txt", b"untracked note\n");
    write_file(root, "bin.dat", &[0, 1, 2, 0, 255, 42]);
    write_file(root, "run.sh", b"#!/bin/sh\necho ok\n");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    let store = Store::open_at(root.to_path_buf(), root.join(".grok-rewind")).unwrap();
    let s1 = store
        .take_snapshot(SnapshotRequest {
            label: Some("initial".into()),
            event: Some("manual".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(s1.created);
    assert_eq!(s1.meta.file_count, 4);

    let exclude = fs::read_to_string(root.join(".git/info/exclude")).unwrap();
    assert!(exclude.contains(".grok-rewind/"));

    write_file(root, "src/app.rs", b"fn main() { println!(\"v2\"); }\n");
    fs::remove_file(root.join("notes.txt")).unwrap();
    write_file(root, "bin.dat", &[0, 9, 9, 0]);
    write_file(root, "extra/nested/junk.txt", b"agent garbage\n");

    let diff = diff_against_live(
        &store,
        &s1.meta.id,
        &DiffOptions {
            include_patch: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(diff.changes.len(), 4);
    let by_path: std::collections::HashMap<_, _> =
        diff.changes.iter().map(|c| (c.path.as_str(), c)).collect();
    assert_eq!(by_path["src/app.rs"].kind, DiffKind::Modified);
    assert!(by_path["src/app.rs"]
        .patch
        .as_deref()
        .unwrap()
        .contains("-fn main() { println!(\"v1\"); }"));
    assert_eq!(by_path["notes.txt"].kind, DiffKind::Deleted);
    assert_eq!(by_path["extra/nested/junk.txt"].kind, DiffKind::Added);
    assert!(by_path["bin.dat"].binary);
    assert!(by_path["bin.dat"].patch.is_none());

    let dry = store
        .restore(
            &s1.meta.id,
            RestoreOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(dry.dry_run);
    assert!(dry.backup_id.is_none());
    assert_eq!(dry.restored.len(), 3);
    assert_eq!(dry.deleted, vec!["extra/nested/junk.txt"]);
    assert!(root.join("extra/nested/junk.txt").exists());

    let res = store
        .restore(&s1.meta.id, RestoreOptions::default())
        .unwrap();
    assert!(!res.dry_run);
    let backup_id = res
        .backup_id
        .expect("expected automatic pre-restore backup");
    assert_eq!(
        fs::read_to_string(root.join("src/app.rs")).unwrap(),
        "fn main() { println!(\"v1\"); }\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("notes.txt")).unwrap(),
        "untracked note\n"
    );
    assert_eq!(
        fs::read(root.join("bin.dat")).unwrap(),
        vec![0, 1, 2, 0, 255, 42]
    );
    assert!(!root.join("extra/nested/junk.txt").exists());
    assert!(!root.join("extra").exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(root.join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
    }

    let undo_restore = store
        .restore(
            &backup_id,
            RestoreOptions {
                no_backup: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(undo_restore.backup_id.is_none());
    assert_eq!(
        fs::read_to_string(root.join("src/app.rs")).unwrap(),
        "fn main() { println!(\"v2\"); }\n"
    );
    assert!(root.join("extra/nested/junk.txt").exists());
}

#[test]
fn partial_file_restore_and_keep_extra() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write_file(root, "a.txt", b"a1");
    write_file(root, "b.txt", b"b1");

    let store = Store::open_at(root.to_path_buf(), root.join(".grok-rewind")).unwrap();
    let s1 = store.take_snapshot(SnapshotRequest::default()).unwrap();

    write_file(root, "a.txt", b"a2");
    write_file(root, "b.txt", b"b2");
    write_file(root, "c.txt", b"c2");

    let partial = store
        .restore(
            &s1.meta.id,
            RestoreOptions {
                files: vec!["a.txt".into()],
                no_backup: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(partial.restored, vec!["a.txt"]);
    assert!(partial.deleted.is_empty());
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a1");
    assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "b2");
    assert_eq!(fs::read_to_string(root.join("c.txt")).unwrap(), "c2");

    let keep = store
        .restore(
            &s1.meta.id,
            RestoreOptions {
                keep_extra: true,
                no_backup: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(keep.restored, vec!["b.txt"]);
    assert!(keep.deleted.is_empty());
    assert!(root.join("c.txt").exists());
}

#[test]
fn dedup_corruption_guard_and_gc() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write_file(root, "f.txt", b"alpha");

    let store = Store::open_at(root.to_path_buf(), root.join(".grok-rewind")).unwrap();
    let s1 = store
        .take_snapshot(SnapshotRequest {
            dedup: true,
            ..Default::default()
        })
        .unwrap();
    assert!(s1.created);

    let s1_dup = store
        .take_snapshot(SnapshotRequest {
            dedup: true,
            ..Default::default()
        })
        .unwrap();
    assert!(!s1_dup.created);
    assert_eq!(s1_dup.meta.id, s1.meta.id);

    write_file(root, "f.txt", b"beta");
    let s2 = store
        .take_snapshot(SnapshotRequest {
            dedup: true,
            prompt_id: Some("turn-2".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(s2.created);

    write_file(root, "f.txt", b"gamma");
    let s3 = store
        .take_snapshot(SnapshotRequest {
            dedup: true,
            ..Default::default()
        })
        .unwrap();
    assert!(s3.created);

    assert_eq!(store.resolve_id("latest").unwrap(), s3.meta.id);
    assert_eq!(store.resolve_id("~1").unwrap(), s2.meta.id);
    assert_eq!(store.resolve_id("1").unwrap(), s1.meta.id);
    assert_eq!(store.resolve_id("prompt:turn-2").unwrap(), s2.meta.id);
    assert_eq!(store.resolve_id("s0002").unwrap(), s2.meta.id);

    let snap_diff =
        diff_snapshots(&store, &s1.meta.id, &s2.meta.id, &DiffOptions::default()).unwrap();
    assert_eq!(snap_diff.changes.len(), 1);
    assert_eq!(snap_diff.changes[0].kind, DiffKind::Modified);

    let gc_dry = store
        .gc(GcOptions {
            keep_last: 1,
            max_age_secs: None,
            dry_run: true,
        })
        .unwrap();
    assert_eq!(gc_dry.snapshots_removed, 2);
    assert_eq!(gc_dry.blobs_removed, 2);
    assert_eq!(store.list().unwrap().len(), 3);

    let gc_real = store
        .gc(GcOptions {
            keep_last: 1,
            max_age_secs: None,
            dry_run: false,
        })
        .unwrap();
    assert_eq!(gc_real.snapshots_removed, 2);
    assert_eq!(gc_real.snapshots_kept, 1);
    assert_eq!(gc_real.blobs_removed, 2);
    assert!(gc_real.bytes_reclaimed > 0);
    assert_eq!(store.list().unwrap().len(), 1);

    let s3_manifest = store.load_manifest(&s3.meta.id).unwrap();
    let hash = &s3_manifest.entries["f.txt"].hash;
    let blob_path = store
        .dir()
        .join("objects")
        .join(&hash[..2])
        .join(format!("{}.zst", &hash[2..]));
    let bad = zstd::stream::encode_all(&b"tampered"[..], 3).unwrap();
    fs::write(&blob_path, bad).unwrap();

    write_file(root, "f.txt", b"live-untouched");
    let err = store.restore(&s3.meta.id, RestoreOptions::default());
    assert!(err.is_err());
    assert_eq!(
        fs::read_to_string(root.join("f.txt")).unwrap(),
        "live-untouched"
    );
}

#[test]
fn gitignore_large_files_and_path_safety() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write_file(root, ".gitignore", b"ignored.log\nbuild/\n");
    write_file(root, "ignored.log", b"secret log");
    write_file(root, "build/out.o", b"obj");
    write_file(root, "keep.txt", b"ok");
    write_file(root, "huge.bin", &[7u8; 4096]);

    let store = Store::open_at(root.to_path_buf(), root.join(".grok-rewind")).unwrap();
    let s1 = store
        .take_snapshot(SnapshotRequest {
            scan: ScanOptions {
                include_ignored: false,
                max_file_bytes: 1024,
            },
            ..Default::default()
        })
        .unwrap();
    assert_eq!(s1.meta.file_count, 2);
    assert_eq!(s1.skipped_large_paths, vec!["huge.bin"]);

    assert!(validate_rel_path("../outside").is_err());
    assert!(validate_rel_path("/etc/passwd").is_err());
    assert!(validate_rel_path(".git/config").is_err());
    assert!(validate_rel_path(".grok-rewind/index.jsonl").is_err());
    assert!(validate_rel_path("src/main.rs").is_ok());
}

#[cfg(unix)]
#[test]
fn symlink_preserved_and_escape_blocked() {
    let tmp = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let root = tmp.path();

    write_file(root, "real.txt", b"hello");
    std::os::unix::fs::symlink("real.txt", root.join("link.txt")).unwrap();
    write_file(root, "sub/file.txt", b"inside");

    let store = Store::open_at(root.to_path_buf(), root.join(".grok-rewind")).unwrap();
    let s1 = store.take_snapshot(SnapshotRequest::default()).unwrap();

    fs::remove_file(root.join("link.txt")).unwrap();
    store
        .restore(
            &s1.meta.id,
            RestoreOptions {
                no_backup: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        fs::read_link(root.join("link.txt"))
            .unwrap()
            .to_string_lossy(),
        "real.txt"
    );

    fs::remove_dir_all(root.join("sub")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("sub")).unwrap();
    let dry_err = store.restore(
        &s1.meta.id,
        RestoreOptions {
            dry_run: true,
            no_backup: true,
            ..Default::default()
        },
    );
    assert!(dry_err.is_err());
    let err = store.restore(
        &s1.meta.id,
        RestoreOptions {
            no_backup: true,
            ..Default::default()
        },
    );
    assert!(err.is_err());
    assert!(!outside.path().join("file.txt").exists());
}

#[test]
fn hooks_grok_and_claude_and_install() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write_file(root, "main.rs", b"fn main() {}\n");

    let prompt_payload = json!({
        "hookEventName": "user_prompt_submit",
        "hook_event_name": "UserPromptSubmit",
        "sessionId": "sess-001",
        "promptId": "p-001",
        "workspaceRoot": root.to_string_lossy(),
        "prompt": "fix parser bug"
    })
    .to_string();
    let r1 = run_hook(None, None, Cursor::new(prompt_payload));
    assert_eq!(r1.action, "snapshot_created");
    assert!(r1.stdout_json.is_none());

    let readonly_payload = json!({
        "hookEventName": "pre_tool_use",
        "sessionId": "sess-001",
        "cwd": root.to_string_lossy(),
        "toolName": "read_file"
    })
    .to_string();
    let r_read = run_hook(None, None, Cursor::new(readonly_payload));
    assert_eq!(r_read.action, "skipped_readonly_tool");
    assert!(r_read.stdout_json.is_none());

    write_file(root, "main.rs", b"fn main() { let x = 1; }\n");
    let pre_tool_payload = json!({
        "hook_event_name": "PreToolUse",
        "session_id": "sess-001",
        "prompt_id": "p-002",
        "cwd": root.to_string_lossy(),
        "tool_name": "search_replace",
        "tool_input": { "path": "src/main.rs" }
    })
    .to_string();
    let r2 = run_hook(None, None, Cursor::new(pre_tool_payload));
    assert_eq!(r2.action, "snapshot_created");
    assert!(r2.stdout_json.is_none());

    let subagent_payload = json!({
        "hookEventName": "user_prompt_submit",
        "cwd": root.to_string_lossy(),
        "subagentType": "explore"
    })
    .to_string();
    let r_sub = run_hook(None, None, Cursor::new(subagent_payload));
    assert_eq!(r_sub.action, "skipped_subagent");

    let stop_cont = json!({
        "hookEventName": "stop",
        "cwd": root.to_string_lossy(),
        "stopHookActive": true
    })
    .to_string();
    let r_stop = run_hook(None, None, Cursor::new(stop_cont));
    assert_eq!(r_stop.action, "skipped_stop_continuation");

    let grok_path = install_hooks("grok", root).unwrap();
    let grok_json: Value = serde_json::from_str(&fs::read_to_string(grok_path).unwrap()).unwrap();
    assert!(grok_json["hooks"]["UserPromptSubmit"].is_array());
    assert!(grok_json["hooks"]["PreToolUse"].is_array());
    assert!(grok_json["hooks"]["Stop"].is_array());

    write_file(root, ".claude/settings.json", br#"{"model":"opus"}"#);
    let claude_path = install_hooks("claude", root).unwrap();
    install_hooks("claude", root).unwrap();
    let claude_json: Value =
        serde_json::from_str(&fs::read_to_string(claude_path).unwrap()).unwrap();
    assert_eq!(claude_json["model"], "opus");
    assert_eq!(
        claude_json["hooks"]["PreToolUse"].as_array().unwrap().len(),
        1
    );
}

#[test]
fn grok_sessions_reader_matches_encoded_cwd() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let grok_home = tmp.path().join("grok_home");
    fs::create_dir_all(&repo).unwrap();
    write_file(&repo, "lib.rs", b"pub fn x() {}\n");

    let canonical_repo = fs::canonicalize(&repo).unwrap();
    let encoded = percent_encode_path(&canonical_repo.to_string_lossy());
    let sdir = grok_home.join("sessions").join(&encoded).join("sess-abc");
    fs::create_dir_all(&sdir).unwrap();
    fs::write(
        sdir.join("summary.json"),
        r#"{"generated_title":"fix rewind","updated_at":"2026-12-06T04:00:00Z"}"#,
    )
    .unwrap();
    fs::write(
        sdir.join("rewind_points.jsonl"),
        "{\"turn\":1}\n{\"turn\":2}\n{\"turn\":3}\n",
    )
    .unwrap();

    let store =
        Store::open_at(canonical_repo.clone(), canonical_repo.join(".grok-rewind")).unwrap();
    store
        .take_snapshot(SnapshotRequest {
            session_id: Some("sess-abc".into()),
            ..Default::default()
        })
        .unwrap();

    let _env_guard = ENV_LOCK.lock().unwrap();
    let prev = std::env::var("GROK_HOME").ok();
    std::env::set_var("GROK_HOME", &grok_home);
    let found = read_grok_sessions(&canonical_repo, &store).unwrap();
    match prev {
        Some(v) => std::env::set_var("GROK_HOME", v),
        None => std::env::remove_var("GROK_HOME"),
    }

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].session_id, "sess-abc");
    assert_eq!(found[0].title.as_deref(), Some("fix rewind"));
    assert_eq!(found[0].rewind_points, 3);
    assert_eq!(found[0].linked_snapshots, 1);
}

#[test]
fn mcp_stdio_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write_file(root, "hello.txt", b"before\n");

    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}).to_string(),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
        json!({"jsonrpc":"2.0","id":2,"method":"ping"}).to_string(),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}).to_string(),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"snapshot","arguments":{"label":"mcp-snap"}}}).to_string(),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"status","arguments":{}}}).to_string(),
        json!({"jsonrpc":"2.0","id":6,"method":"unknown/method"}).to_string(),
        "not-json".to_string(),
    ]
    .join("\n")
        + "\n";

    let mut out = Vec::new();
    run_stdio_with(root, Cursor::new(requests), &mut out).unwrap();
    let lines: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    assert_eq!(lines.len(), 7);
    assert_eq!(lines[0]["id"], 1);
    assert_eq!(lines[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(lines[1]["id"], 2);

    let tools = lines[2]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 6);
    for t in tools {
        let name = t["name"].as_str().unwrap();
        assert!(!name.is_empty());
        assert!(name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
        assert!(!name.contains("__"));
    }

    assert_eq!(lines[3]["result"]["isError"], false);
    assert_eq!(lines[4]["result"]["isError"], false);
    assert_eq!(lines[5]["error"]["code"], -32601);
    assert_eq!(lines[6]["error"]["code"], -32700);

    write_file(root, "hello.txt", b"broken\n");
    let restore_req = json!({
        "jsonrpc": "2.0",
        "id": 9,
        "method": "tools/call",
        "params": { "name": "restore", "arguments": { "id": "latest" } }
    })
    .to_string()
        + "\n";
    let mut out2 = Vec::new();
    run_stdio_with(root, Cursor::new(restore_req), &mut out2).unwrap();
    let r: Value = serde_json::from_str(String::from_utf8(out2).unwrap().trim()).unwrap();
    assert_eq!(r["result"]["isError"], false);
    assert_eq!(
        fs::read_to_string(root.join("hello.txt")).unwrap(),
        "before\n"
    );
}

#[test]
fn compiled_binary_cli_hook_and_mcp() {
    let bin = env!("CARGO_BIN_EXE_grok-rewind");
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write_file(root, "code.rs", b"fn x() -> i32 { 1 }\n");

    let snap = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--json",
            "snap",
            "-m",
            "v1",
        ])
        .output()
        .unwrap();
    assert!(
        snap.status.success(),
        "{}",
        String::from_utf8_lossy(&snap.stderr)
    );
    let snap_json: Value = serde_json::from_slice(&snap.stdout).unwrap();
    let id = snap_json["meta"]["id"].as_str().unwrap().to_string();

    write_file(root, "code.rs", b"fn x() -> i32 { 999 }\n");

    let diff = Command::new(bin)
        .args(["--root", root.to_str().unwrap(), "diff", &id])
        .output()
        .unwrap();
    assert!(diff.status.success());
    let diff_out = String::from_utf8_lossy(&diff.stdout);
    assert!(diff_out.contains("M code.rs"));
    assert!(diff_out.contains("-fn x() -> i32 { 1 }"));

    let restore = Command::new(bin)
        .args(["--root", root.to_str().unwrap(), "restore", &id])
        .output()
        .unwrap();
    assert!(restore.status.success());
    assert_eq!(
        fs::read_to_string(root.join("code.rs")).unwrap(),
        "fn x() -> i32 { 1 }\n"
    );

    let mut hook_child = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "hook",
            "--event",
            "PreToolUse",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    hook_child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(br#"{"toolName":"Edit","toolInput":{"file_path":"code.rs"}}"#)
        .unwrap();
    let hook_out = hook_child.wait_with_output().unwrap();
    assert!(hook_out.status.success());
    assert!(String::from_utf8_lossy(&hook_out.stdout).trim().is_empty());

    let mut mcp_child = Command::new(bin)
        .args(["--root", root.to_str().unwrap(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    mcp_child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
        .unwrap();
    let mcp_out = mcp_child.wait_with_output().unwrap();
    assert!(mcp_out.status.success());
    let mcp_val: Value = serde_json::from_slice(&mcp_out.stdout).unwrap();
    assert_eq!(mcp_val["result"]["serverInfo"]["name"], "grok-rewind");
}

#[test]
fn plugin_manifests_and_configs_valid() {
    let manifest_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for rel in [
        ".grok-plugin/plugin.json",
        ".grok-plugin/marketplace.json",
        ".claude-plugin/plugin.json",
        ".claude-plugin/marketplace.json",
        "hooks/hooks.json",
        ".mcp.json",
    ] {
        let p = manifest_root.join(rel);
        let raw = fs::read_to_string(&p).unwrap_or_else(|e| panic!("missing {}: {}", rel, e));
        let v: Value =
            serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid json in {}: {}", rel, e));
        assert!(v.is_object(), "{} must be json object", rel);
    }

    let mcp: Value =
        serde_json::from_str(&fs::read_to_string(manifest_root.join(".mcp.json")).unwrap())
            .unwrap();
    let srv = &mcp["mcpServers"]["grok-rewind"];
    assert_eq!(srv["command"], "grok-rewind");
    assert_eq!(srv["args"], json!(["mcp"]));
}

#[test]
fn rapid_same_size_edit_not_missed_by_stat_cache() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write_file(root, "same.txt", b"aaaa");

    let store = Store::open_at(root.to_path_buf(), root.join(".grok-rewind")).unwrap();
    let s1 = store
        .take_snapshot(SnapshotRequest {
            dedup: true,
            ..Default::default()
        })
        .unwrap();
    assert!(s1.created);

    write_file(root, "same.txt", b"bbbb");
    let s2 = store
        .take_snapshot(SnapshotRequest {
            dedup: true,
            ..Default::default()
        })
        .unwrap();
    assert!(s2.created);
    assert_ne!(s1.meta.tree_hash, s2.meta.tree_hash);

    let diff = diff_snapshots(&store, &s1.meta.id, &s2.meta.id, &DiffOptions::default()).unwrap();
    assert_eq!(diff.changes.len(), 1);
    assert_eq!(diff.changes[0].kind, DiffKind::Modified);

    store
        .restore(
            &s1.meta.id,
            RestoreOptions {
                no_backup: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(fs::read_to_string(root.join("same.txt")).unwrap(), "aaaa");
}

#[test]
fn file_and_dir_swap_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write_file(root, "swap/nested.txt", b"inside dir\n");
    write_file(root, "item", b"plain file\n");

    let store = Store::open_at(root.to_path_buf(), root.join(".grok-rewind")).unwrap();
    let s1 = store.take_snapshot(SnapshotRequest::default()).unwrap();

    fs::remove_dir_all(root.join("swap")).unwrap();
    write_file(root, "swap", b"now a regular file\n");

    fs::remove_file(root.join("item")).unwrap();
    write_file(root, "item/child.txt", b"now a directory\n");

    let rep = store
        .restore(&s1.meta.id, RestoreOptions::default())
        .unwrap();
    assert!(rep.backup_id.is_some());
    assert!(root.join("swap").is_dir());
    assert_eq!(
        fs::read_to_string(root.join("swap/nested.txt")).unwrap(),
        "inside dir\n"
    );
    assert!(root.join("item").is_file());
    assert_eq!(
        fs::read_to_string(root.join("item")).unwrap(),
        "plain file\n"
    );
}

#[test]
fn home_git_not_escaped_by_find_root() {
    let bin = env!("CARGO_BIN_EXE_grok-rewind");
    let fake_home = TempDir::new().unwrap();
    fs::create_dir_all(fake_home.path().join(".git")).unwrap();
    write_file(fake_home.path(), "private.txt", b"do not touch\n");

    let sub = fake_home.path().join("scratch/plain");
    fs::create_dir_all(&sub).unwrap();
    write_file(&sub, "hello.rs", b"fn main() {}\n");

    let out = Command::new(bin)
        .args(["--json", "snap", "-m", "local"])
        .current_dir(&sub)
        .env("HOME", fake_home.path())
        .env_remove("GROK_REWIND_DIR")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["meta"]["file_count"], 1);
    assert!(sub.join(".grok-rewind").is_dir());
    assert!(!fake_home.path().join(".grok-rewind").exists());
}

#[test]
fn invalid_hook_json_fails_open_without_snapshotting() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write_file(root, "a.rs", b"fn a() {}\n");

    let r1 = run_hook(Some("PreToolUse"), Some(root), Cursor::new("{broken json"));
    assert_eq!(r1.action, "invalid_json_fail_open");
    assert!(r1.stdout_json.is_none());
    assert!(!root.join(".grok-rewind").exists());

    let r2 = run_hook(Some("Stop"), Some(root), Cursor::new("[1, 2, 3]"));
    assert_eq!(r2.action, "invalid_json_fail_open");
    assert!(r2.stdout_json.is_none());
    assert!(!root.join(".grok-rewind").exists());
}

#[test]
fn grok_rewind_dir_env_override_isolates_store() {
    let bin = env!("CARGO_BIN_EXE_grok-rewind");
    let repo = TempDir::new().unwrap();
    let ext_store = TempDir::new().unwrap();
    write_file(repo.path(), "app.txt", b"v1\n");

    let snap = Command::new(bin)
        .args(["--root", repo.path().to_str().unwrap(), "--json", "snap"])
        .env("GROK_REWIND_DIR", ext_store.path())
        .output()
        .unwrap();
    assert!(
        snap.status.success(),
        "{}",
        String::from_utf8_lossy(&snap.stderr)
    );
    assert!(!repo.path().join(".grok-rewind").exists());

    write_file(repo.path(), "app.txt", b"v2\n");
    let restore = Command::new(bin)
        .args(["--root", repo.path().to_str().unwrap(), "restore", "latest"])
        .env("GROK_REWIND_DIR", ext_store.path())
        .output()
        .unwrap();
    assert!(
        restore.status.success(),
        "{}",
        String::from_utf8_lossy(&restore.stderr)
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("app.txt")).unwrap(),
        "v1\n"
    );

    let status = Command::new(bin)
        .args(["--root", repo.path().to_str().unwrap(), "--json", "status"])
        .env("GROK_REWIND_DIR", ext_store.path())
        .output()
        .unwrap();
    assert!(status.status.success());
    let st: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert!(st["store_dir"]
        .as_str()
        .unwrap()
        .starts_with(ext_store.path().to_str().unwrap()));
    assert_eq!(st["snapshots"], 2);
}

#[test]
fn concurrent_hooks_handle_lock_contention() {
    let bin = env!("CARGO_BIN_EXE_grok-rewind");
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write_file(root, "work.rs", b"pub const N: usize = 1;\n");

    let mut handles = Vec::new();
    for i in 0..8 {
        let bin = bin.to_string();
        let root_str = root.to_str().unwrap().to_string();
        handles.push(std::thread::spawn(move || {
            let mut child = Command::new(bin)
                .args(["--root", &root_str, "hook", "--event", "PreToolUse"])
                .env_remove("GROK_REWIND_DIR")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let payload = json!({
                "hookEventName": "pre_tool_use",
                "hook_event_name": "PreToolUse",
                "sessionId": "parallel-sess",
                "promptId": format!("p-{}", i),
                "workspaceRoot": root_str,
                "toolName": "Edit",
                "toolInput": { "file_path": "work.rs" }
            })
            .to_string();
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(payload.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        }));
    }

    for h in handles {
        let out = h.join().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty());
    }

    let store = Store::open_at(root.to_path_buf(), root.join(".grok-rewind")).unwrap();
    let snaps = store.list().unwrap();
    assert_eq!(snaps.len(), 1);
    let m = store.load_manifest("latest").unwrap();
    assert_eq!(m.meta.file_count, 1);
}

#[test]
fn real_git_repo_workflow_and_path_normalization() {
    let bin = env!("CARGO_BIN_EXE_grok-rewind");
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    git(&["init"]);
    write_file(root, "src/lib.rs", b"pub fn ver() -> u32 { 1 }\n");
    git(&["add", "."]);
    git(&["commit", "-m", "init"]);
    let head_before = git(&["rev-parse", "HEAD"]);

    write_file(root, "src/lib.rs", b"pub fn ver() -> u32 { 2 }\n");
    write_file(root, "draft.rs", b"// untracked work\n");

    let snap = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--json",
            "snap",
            "-m",
            "wip",
        ])
        .env_remove("GROK_REWIND_DIR")
        .output()
        .unwrap();
    assert!(snap.status.success());
    let snap_id = serde_json::from_slice::<Value>(&snap.stdout).unwrap()["meta"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let git_status_after_snap = git(&["status", "--porcelain"]);
    assert!(!git_status_after_snap.contains(".grok-rewind"));

    write_file(root, "src/lib.rs", b"broken!\n");
    fs::remove_file(root.join("draft.rs")).unwrap();
    write_file(root, "trash/junk.tmp", b"bad\n");

    let diff_norm = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--json",
            "diff",
            &snap_id,
            "--file",
            "./src/./lib.rs",
        ])
        .env_remove("GROK_REWIND_DIR")
        .output()
        .unwrap();
    assert!(diff_norm.status.success());
    let dval: Value = serde_json::from_slice(&diff_norm.stdout).unwrap();
    assert_eq!(dval["changes"].as_array().unwrap().len(), 1);
    assert_eq!(dval["changes"][0]["path"], "src/lib.rs");

    let partial = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "restore",
            &snap_id,
            "--no-backup",
            "--file",
            "./src/./lib.rs",
        ])
        .env_remove("GROK_REWIND_DIR")
        .output()
        .unwrap();
    assert!(
        partial.status.success(),
        "{}",
        String::from_utf8_lossy(&partial.stderr)
    );
    assert_eq!(
        fs::read_to_string(root.join("src/lib.rs")).unwrap(),
        "pub fn ver() -> u32 { 2 }\n"
    );
    assert!(!root.join("draft.rs").exists());

    let full = Command::new(bin)
        .args(["--root", root.to_str().unwrap(), "restore", &snap_id])
        .env_remove("GROK_REWIND_DIR")
        .output()
        .unwrap();
    assert!(full.status.success());
    assert_eq!(
        fs::read_to_string(root.join("draft.rs")).unwrap(),
        "// untracked work\n"
    );
    assert!(!root.join("trash").exists());
    assert_eq!(git(&["rev-parse", "HEAD"]), head_before);
}

#[test]
fn cli_subcommands_error_codes_and_help() {
    let bin = env!("CARGO_BIN_EXE_grok-rewind");
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    write_file(root, "a.txt", b"hello\n");

    let ver = Command::new(bin).arg("version").output().unwrap();
    assert!(ver.status.success());
    assert!(String::from_utf8_lossy(&ver.stdout).starts_with("grok-rewind "));

    let sub_help = Command::new(bin)
        .args(["restore", "--help"])
        .output()
        .unwrap();
    assert!(sub_help.status.success());
    assert!(String::from_utf8_lossy(&sub_help.stdout).contains("usage:"));

    let literal_label = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--json",
            "snap",
            "-m",
            "--json",
        ])
        .env_remove("GROK_REWIND_DIR")
        .output()
        .unwrap();
    assert!(literal_label.status.success());
    let lv: Value = serde_json::from_slice(&literal_label.stdout).unwrap();
    assert_eq!(lv["meta"]["label"], "--json");

    let show_ok = Command::new(bin)
        .args(["--root", root.to_str().unwrap(), "show", "latest"])
        .env_remove("GROK_REWIND_DIR")
        .output()
        .unwrap();
    assert!(show_ok.status.success());
    assert!(String::from_utf8_lossy(&show_ok.stdout).contains("a.txt"));

    for bad_args in [
        vec!["--root", root.to_str().unwrap(), "status", "--bogus"],
        vec![
            "--root",
            root.to_str().unwrap(),
            "show",
            "latest",
            "--extra",
        ],
        vec!["--root", root.to_str().unwrap(), "unknowncmd"],
        vec!["--root", root.to_str().unwrap(), "restore", "nonexistent"],
        vec!["--root", root.to_str().unwrap(), "diff", "--badflag"],
        vec!["--root", root.to_str().unwrap(), "install", "grok", "extra"],
    ] {
        let out = Command::new(bin)
            .args(&bad_args)
            .env_remove("GROK_REWIND_DIR")
            .output()
            .unwrap();
        assert!(!out.status.success(), "expected failure for {:?}", bad_args);
    }
}

#[test]
fn grok_sessions_cwd_marker_and_lowercase_hex() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("my repo");
    let grok_home = tmp.path().join("ghome");
    fs::create_dir_all(&repo).unwrap();
    write_file(&repo, "x.rs", b"fn x() {}\n");

    let canon = fs::canonicalize(&repo).unwrap();
    let encoded_lower = percent_encode_path(&canon.to_string_lossy()).to_ascii_lowercase();
    let s1 = grok_home
        .join("sessions")
        .join(&encoded_lower)
        .join("s-lower");
    fs::create_dir_all(&s1).unwrap();
    fs::write(
        s1.join("summary.json"),
        r#"{"session_summary":"lower hex","created_at":"2026-12-06T01:00:00Z"}"#,
    )
    .unwrap();

    let s2_group = grok_home.join("sessions").join("custom-group");
    let s2 = s2_group.join("s-cwd");
    fs::create_dir_all(&s2).unwrap();
    fs::write(s2_group.join(".cwd"), format!("{}\n", canon.display())).unwrap();
    fs::write(
        s2.join("summary.json"),
        r#"{"generated_title":"cwd marker","updated_at":"2026-12-06T02:00:00Z"}"#,
    )
    .unwrap();

    let store = Store::open_at(canon.clone(), canon.join(".grok-rewind")).unwrap();
    let _env_guard = ENV_LOCK.lock().unwrap();
    let prev = std::env::var("GROK_HOME").ok();
    std::env::set_var("GROK_HOME", &grok_home);
    let found = read_grok_sessions(&canon, &store).unwrap();
    match prev {
        Some(v) => std::env::set_var("GROK_HOME", v),
        None => std::env::remove_var("GROK_HOME"),
    }

    assert_eq!(found.len(), 2);
    assert_eq!(found[0].session_id, "s-cwd");
    assert_eq!(found[1].session_id, "s-lower");
}

#[test]
fn mcp_all_tools_and_output_cap() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let big_v1 = "alpha line for testing mcp truncation\n".repeat(900);
    let big_v2 = "beta changed line for testing mcp truncation\n".repeat(900);
    write_file(root, "big.txt", big_v1.as_bytes());

    let req1 = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"snapshot","arguments":{"label":"big1"}}}).to_string(),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list","arguments":{"limit":5}}}).to_string(),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"unknown_tool","arguments":{}}}).to_string(),
    ]
    .join("\n")
        + "\n";
    let mut out1 = Vec::new();
    run_stdio_with(root, Cursor::new(req1), &mut out1).unwrap();
    let lines1: Vec<Value> = String::from_utf8(out1)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines1[0]["result"]["isError"], false);
    assert_eq!(lines1[1]["result"]["isError"], false);
    assert_eq!(lines1[2]["result"]["isError"], true);

    write_file(root, "big.txt", big_v2.as_bytes());
    let req2 = [
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"diff","arguments":{"from":"latest"}}}).to_string(),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"gc","arguments":{"keep_last":1,"dry_run":true}}}).to_string(),
    ]
    .join("\n")
        + "\n";
    let mut out2 = Vec::new();
    run_stdio_with(root, Cursor::new(req2), &mut out2).unwrap();
    let lines2: Vec<Value> = String::from_utf8(out2)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines2[0]["result"]["isError"], false);
    let diff_text = lines2[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(diff_text.len() <= 16_384);
    assert!(diff_text.ends_with("... [truncated]"));
    assert_eq!(lines2[1]["result"]["isError"], false);
}

#[test]
fn hook_falls_back_to_workspace_env_vars() {
    let bin = env!("CARGO_BIN_EXE_grok-rewind");
    let workspace = TempDir::new().unwrap();
    let other_cwd = TempDir::new().unwrap();
    write_file(workspace.path(), "app.rs", b"fn main() {}\n");

    let mut child = Command::new(bin)
        .args(["hook", "--event", "PreToolUse"])
        .current_dir(other_cwd.path())
        .env("GROK_WORKSPACE_ROOT", workspace.path())
        .env_remove("CLAUDE_PROJECT_DIR")
        .env_remove("GROK_REWIND_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(br#"{"toolName":"Edit","toolInput":{"file_path":"app.rs"}}"#)
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).trim().is_empty());
    assert!(workspace.path().join(".grok-rewind/index.jsonl").is_file());
    assert!(!other_cwd.path().join(".grok-rewind").exists());
}

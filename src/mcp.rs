use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

use crate::diff::{diff_against_live, diff_snapshots, DiffOptions};
use crate::scan::{find_root, ScanOptions};
use crate::store::{GcOptions, RestoreOptions, SnapshotRequest, Store};

const PROTOCOL_VERSION: &str = "2024-11-05";
const MAX_TOOL_OUTPUT_BYTES: usize = 16_384;

pub fn run_stdio(default_root: PathBuf) -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    run_stdio_with(&default_root, stdin.lock(), stdout.lock())
}

pub fn run_stdio_with<R: BufRead, W: Write>(
    default_root: &Path,
    mut reader: R,
    mut writer: W,
) -> Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                write_response(
                    &mut writer,
                    error_response(Value::Null, -32700, &format!("parse error: {}", e)),
                )?;
                continue;
            }
        };

        if let Some(resp) = handle_request(default_root, &req) {
            write_response(&mut writer, resp)?;
        }
    }
    Ok(())
}

fn handle_request(default_root: &Path, req: &Value) -> Option<Value> {
    let method = req.get("method").and_then(Value::as_str);
    let id = req.get("id").cloned();

    let Some(method) = method else {
        return Some(error_response(
            id.unwrap_or(Value::Null),
            -32600,
            "missing method",
        ));
    };

    if method.starts_with("notifications/") {
        return None;
    }
    let id = id?;
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => {
            let client_ver = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION);
            let version = match client_ver {
                "2024-11-05" | "2025-03-26" | "2025-06-18" => client_ver,
                _ => PROTOCOL_VERSION,
            };
            Some(ok_response(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "grok-rewind",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ))
        }
        "ping" => Some(ok_response(id, json!({}))),
        "tools/list" => Some(ok_response(id, json!({ "tools": tool_definitions() }))),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(error_response(id, -32602, "missing tool name"));
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = dispatch_tool(default_root, name, &args);
            match result {
                Ok(val) => {
                    let mut text = serde_json::to_string_pretty(&val).unwrap_or_default();
                    cap_utf8(&mut text, MAX_TOOL_OUTPUT_BYTES);
                    Some(ok_response(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        }),
                    ))
                }
                Err(e) => Some(ok_response(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": format!("error: {}", e) }],
                        "isError": true
                    }),
                )),
            }
        }
        _ => Some(error_response(
            id,
            -32601,
            &format!("method not found: {}", method),
        )),
    }
}

fn dispatch_tool(default_root: &Path, name: &str, args: &Value) -> Result<Value> {
    let target_root = match args.get("root").and_then(Value::as_str) {
        Some(r) if !r.trim().is_empty() => find_root(Path::new(r))?,
        _ => find_root(default_root)?,
    };
    let store = Store::open(target_root)?;

    match name {
        "snapshot" => {
            let label = args
                .get("label")
                .and_then(Value::as_str)
                .map(str::to_string);
            let dedup = args.get("dedup").and_then(Value::as_bool).unwrap_or(false);
            let include_ignored = args
                .get("include_ignored")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let outcome = store.take_snapshot(SnapshotRequest {
                label,
                event: Some("mcp".to_string()),
                dedup,
                scan: ScanOptions {
                    include_ignored,
                    ..Default::default()
                },
                ..Default::default()
            })?;
            Ok(serde_json::to_value(outcome)?)
        }
        "list" => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(20)
                .clamp(1, 500) as usize;
            let session = args.get("session_id").and_then(Value::as_str);
            let mut items = store.list()?;
            if let Some(sid) = session {
                items.retain(|m| m.session_id.as_deref() == Some(sid));
            }
            items.reverse();
            items.truncate(limit);
            Ok(json!({ "snapshots": items }))
        }
        "diff" => {
            let from = args.get("from").and_then(Value::as_str).unwrap_or("latest");
            let to = args.get("to").and_then(Value::as_str);
            let include_patch = args
                .get("include_patch")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let files = string_array(args.get("files"));
            let opts = DiffOptions {
                include_patch,
                files,
                scan: ScanOptions::default(),
            };
            let report = match to {
                Some(t) if !t.trim().is_empty() => diff_snapshots(&store, from, t, &opts)?,
                _ => diff_against_live(&store, from, &opts)?,
            };
            Ok(serde_json::to_value(report)?)
        }
        "restore" => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or("latest");
            let dry_run = args
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let keep_extra = args
                .get("keep_extra")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let no_backup = args
                .get("no_backup")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let files = string_array(args.get("files"));
            let report = store.restore(
                id,
                RestoreOptions {
                    dry_run,
                    no_backup,
                    keep_extra,
                    files,
                    scan: ScanOptions::default(),
                },
            )?;
            Ok(serde_json::to_value(report)?)
        }
        "status" => Ok(serde_json::to_value(store.status()?)?),
        "gc" => {
            let keep_last = args.get("keep_last").and_then(Value::as_u64).unwrap_or(50) as usize;
            let max_age_secs = args
                .get("max_age_days")
                .and_then(Value::as_u64)
                .map(|d| d.saturating_mul(86_400));
            let dry_run = args
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let report = store.gc(GcOptions {
                keep_last,
                max_age_secs,
                dry_run,
            })?;
            Ok(serde_json::to_value(report)?)
        }
        _ => Err(anyhow!("unknown tool: {}", name)),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "snapshot",
            "description": "Save a point-in-time checkpoint of workspace files.",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "root": { "type": "string", "description": "Workspace directory (defaults to server cwd)." },
                    "label": { "type": "string", "description": "Optional checkpoint label." },
                    "dedup": { "type": "boolean", "description": "Skip creating a new snapshot if unchanged." },
                    "include_ignored": { "type": "boolean", "description": "Include gitignored files." }
                }
            }
        },
        {
            "name": "list",
            "description": "List saved file checkpoints newest first.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "root": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "session_id": { "type": "string" }
                }
            }
        },
        {
            "name": "diff",
            "description": "Show file changes between a snapshot and workspace or between two snapshots.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "root": { "type": "string" },
                    "from": { "type": "string", "description": "Snapshot ID, prefix, sequence number, latest, or ~N." },
                    "to": { "type": "string", "description": "Optional target snapshot ID (omit to diff against workspace)." },
                    "include_patch": { "type": "boolean" },
                    "files": { "type": "array", "items": { "type": "string" } }
                }
            }
        },
        {
            "name": "restore",
            "description": "Restore workspace files to a saved snapshot (automatically saves a pre-restore backup first).",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "root": { "type": "string" },
                    "id": { "type": "string", "description": "Snapshot ID, prefix, seq, latest, ~N, or prompt:<id>." },
                    "files": { "type": "array", "items": { "type": "string" } },
                    "dry_run": { "type": "boolean" },
                    "keep_extra": { "type": "boolean" },
                    "no_backup": { "type": "boolean" }
                }
            }
        },
        {
            "name": "status",
            "description": "Show checkpoint count, deduplicated blob count, and disk usage.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "root": { "type": "string" }
                }
            }
        },
        {
            "name": "gc",
            "description": "Prune old checkpoints and unreferenced compressed blobs.",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "root": { "type": "string" },
                    "keep_last": { "type": "integer", "minimum": 0 },
                    "max_age_days": { "type": "integer", "minimum": 0 },
                    "dry_run": { "type": "boolean" }
                }
            }
        }
    ])
}

fn string_array(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn cap_utf8(s: &mut String, max_bytes: usize) {
    const SUFFIX: &str = "\n... [truncated]";
    if s.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes.saturating_sub(SUFFIX.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s.push_str(SUFFIX);
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn write_response<W: Write>(writer: &mut W, resp: Value) -> Result<()> {
    serde_json::to_writer(&mut *writer, &resp)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

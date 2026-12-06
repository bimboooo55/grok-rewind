use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};

use crate::scan::{find_root, ScanOptions};
use crate::store::{SnapshotRequest, Store};

#[derive(Debug, Default)]
struct HookInput {
    event: Option<String>,
    session_id: Option<String>,
    prompt_id: Option<String>,
    workspace_root: Option<String>,
    cwd: Option<String>,
    tool_name: Option<String>,
    tool_input: Option<Value>,
    prompt: Option<String>,
    subagent_type: Option<String>,
    stop_hook_active: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HookRunResult {
    pub event: String,
    pub action: String,
    pub snapshot_id: Option<String>,
    pub stdout_json: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GrokSessionInfo {
    pub session_id: String,
    pub title: Option<String>,
    pub updated_at: Option<String>,
    pub rewind_points: usize,
    pub linked_snapshots: usize,
}

fn parse_hook_input(raw: &str) -> Result<HookInput> {
    if raw.trim().is_empty() {
        return Ok(HookInput::default());
    }
    let val: Value = serde_json::from_str(raw)?;
    let Some(obj) = val.as_object() else {
        bail!("hook payload must be a json object");
    };
    Ok(HookInput {
        event: first_str(obj, &["hookEventName", "hook_event_name", "event"]),
        session_id: first_str(obj, &["sessionId", "session_id"]),
        prompt_id: first_str(obj, &["promptId", "prompt_id"]),
        workspace_root: first_str(obj, &["workspaceRoot", "workspace_root"]),
        cwd: first_str(obj, &["cwd"]),
        tool_name: first_str(obj, &["toolName", "tool_name"]),
        tool_input: obj
            .get("toolInput")
            .or_else(|| obj.get("tool_input"))
            .cloned(),
        prompt: first_str(obj, &["prompt"]),
        subagent_type: first_str(obj, &["subagentType", "subagent_type"]),
        stop_hook_active: obj
            .get("stopHookActive")
            .or_else(|| obj.get("stop_hook_active"))
            .and_then(Value::as_bool),
    })
}

fn first_str(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = obj.get(*k).and_then(Value::as_str) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

pub fn run_hook<R: Read>(
    event_override: Option<&str>,
    root_override: Option<&Path>,
    reader: R,
) -> HookRunResult {
    let mut raw = String::new();
    let _ = reader.take(1024 * 1024).read_to_string(&mut raw);

    let input = match parse_hook_input(&raw) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("grok-rewind hook: {}", e);
            let norm_event = normalize_event(event_override.unwrap_or_default());
            let allow_out = if norm_event == "pre_tool_use" {
                Some(r#"{"decision":"allow"}"#.to_string())
            } else {
                None
            };
            return HookRunResult {
                event: norm_event,
                action: "invalid_json_fail_open".to_string(),
                snapshot_id: None,
                stdout_json: allow_out,
            };
        }
    };

    let raw_event = event_override
        .map(str::to_string)
        .or(input.event.clone())
        .unwrap_or_default();
    let norm_event = normalize_event(&raw_event);
    let is_pre_tool = norm_event == "pre_tool_use";
    let allow_out = if is_pre_tool {
        Some(r#"{"decision":"allow"}"#.to_string())
    } else {
        None
    };

    if input
        .subagent_type
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        return HookRunResult {
            event: norm_event,
            action: "skipped_subagent".to_string(),
            snapshot_id: None,
            stdout_json: allow_out,
        };
    }

    if norm_event == "stop" && input.stop_hook_active == Some(true) {
        return HookRunResult {
            event: norm_event,
            action: "skipped_stop_continuation".to_string(),
            snapshot_id: None,
            stdout_json: allow_out,
        };
    }

    if is_pre_tool {
        if let Some(ref tool) = input.tool_name {
            if !is_mutating_tool(tool) {
                return HookRunResult {
                    event: norm_event,
                    action: "skipped_readonly_tool".to_string(),
                    snapshot_id: None,
                    stdout_json: allow_out,
                };
            }
        }
    }

    let start_dir = root_override
        .map(Path::to_path_buf)
        .or_else(|| input.workspace_root.as_deref().map(PathBuf::from))
        .or_else(|| input.cwd.as_deref().map(PathBuf::from))
        .or_else(|| std::env::current_dir().ok());

    let Some(start_dir) = start_dir else {
        return HookRunResult {
            event: norm_event,
            action: "no_workspace".to_string(),
            snapshot_id: None,
            stdout_json: allow_out,
        };
    };

    let root = match find_root(&start_dir) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("grok-rewind hook: {}", e);
            return HookRunResult {
                event: norm_event,
                action: "error_fail_open".to_string(),
                snapshot_id: None,
                stdout_json: allow_out,
            };
        }
    };

    let store = match Store::open(root) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("grok-rewind hook: {}", e);
            return HookRunResult {
                event: norm_event,
                action: "error_fail_open".to_string(),
                snapshot_id: None,
                stdout_json: allow_out,
            };
        }
    };

    let label = build_hook_label(&norm_event, &input);
    let req = SnapshotRequest {
        label,
        event: Some(norm_event.clone()),
        session_id: input.session_id,
        prompt_id: input.prompt_id,
        tool_name: input.tool_name,
        dedup: true,
        is_pre_restore: false,
        scan: ScanOptions::default(),
    };

    match store.take_snapshot(req) {
        Ok(outcome) => HookRunResult {
            event: norm_event,
            action: if outcome.created {
                "snapshot_created".to_string()
            } else {
                "unchanged_dedup".to_string()
            },
            snapshot_id: Some(outcome.meta.id),
            stdout_json: allow_out,
        },
        Err(e) => {
            eprintln!("grok-rewind hook: {}", e);
            HookRunResult {
                event: norm_event,
                action: "error_fail_open".to_string(),
                snapshot_id: None,
                stdout_json: allow_out,
            }
        }
    }
}

pub fn read_grok_sessions(root: &Path, store: &Store) -> Result<Vec<GrokSessionInfo>> {
    let grok_home = resolve_grok_home()?;
    let sessions_root = grok_home.join("sessions");
    if !sessions_root.is_dir() {
        return Ok(Vec::new());
    }

    let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let root_str = canonical_root.to_string_lossy().into_owned();
    let encoded = percent_encode_path(&root_str);

    let mut group_dirs = Vec::new();
    if let Ok(read_dir) = fs::read_dir(&sessions_root) {
        for entry in read_dir.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.eq_ignore_ascii_case(&encoded) {
                group_dirs.push(p);
                continue;
            }
            let cwd_marker = p.join(".cwd");
            if let Ok(text) = fs::read_to_string(&cwd_marker) {
                let candidate = PathBuf::from(text.trim());
                let cand_canon = fs::canonicalize(&candidate).unwrap_or(candidate);
                if cand_canon == canonical_root {
                    group_dirs.push(p);
                }
            }
        }
    }

    let snapshots = store.list().unwrap_or_default();
    let mut out = Vec::new();

    for group in group_dirs {
        let Ok(entries) = fs::read_dir(&group) else {
            continue;
        };
        for entry in entries.flatten() {
            let sdir = entry.path();
            if !sdir.is_dir() {
                continue;
            }
            let session_id = entry.file_name().to_string_lossy().into_owned();
            if session_id.starts_with('.') {
                continue;
            }

            let (title, updated_at) = read_summary_json(&sdir.join("summary.json"));
            let rewind_points = count_non_empty_lines(&sdir.join("rewind_points.jsonl"));
            let linked_snapshots = snapshots
                .iter()
                .filter(|m| m.session_id.as_deref() == Some(session_id.as_str()))
                .count();

            out.push(GrokSessionInfo {
                session_id,
                title,
                updated_at,
                rewind_points,
                linked_snapshots,
            });
        }
    }

    out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(out)
}

pub fn install_hooks(target: &str, root: &Path) -> Result<PathBuf> {
    let bin = "grok-rewind";
    match target {
        "grok" => {
            let path = root.join(".grok").join("hooks").join("grok-rewind.json");
            write_grok_hook_file(&path, bin)?;
            Ok(path)
        }
        "grok-global" => {
            let path = resolve_grok_home()?.join("hooks").join("grok-rewind.json");
            write_grok_hook_file(&path, bin)?;
            Ok(path)
        }
        "claude" => {
            let path = root.join(".claude").join("settings.json");
            merge_claude_settings(&path, bin)?;
            Ok(path)
        }
        _ => bail!(
            "unknown install target {} (use: grok, grok-global, claude)",
            target
        ),
    }
}

fn write_grok_hook_file(path: &Path, bin: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let payload = json!({
        "hooks": {
            "UserPromptSubmit": [
                {
                    "hooks": [
                        {
                            "type": "command",
                            "command": format!("{} hook --event UserPromptSubmit", bin),
                            "timeout": 5
                        }
                    ]
                }
            ],
            "PreToolUse": [
                {
                    "matcher": "Write|Edit|MultiEdit|NotebookEdit|Bash|search_replace|write_file|run_terminal_command",
                    "hooks": [
                        {
                            "type": "command",
                            "command": format!("{} hook --event PreToolUse", bin),
                            "timeout": 5
                        }
                    ]
                }
            ],
            "Stop": [
                {
                    "hooks": [
                        {
                            "type": "command",
                            "command": format!("{} hook --event Stop", bin),
                            "timeout": 5
                        }
                    ]
                }
            ]
        }
    });
    let pretty = serde_json::to_string_pretty(&payload)?;
    fs::write(path, format!("{}\n", pretty))
        .with_context(|| format!("failed to write {}", path.display()))
}

fn merge_claude_settings(path: &Path, bin: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut doc: Value = if path.is_file() {
        let content = fs::read_to_string(path)?;
        serde_json::from_str(&content)
            .with_context(|| format!("invalid json in {}", path.display()))?
    } else {
        json!({})
    };

    let Some(obj) = doc.as_object_mut() else {
        bail!("expected json object in {}", path.display());
    };
    let hooks = obj
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("hooks field is not a json object"))?;

    let specs = [
        (
            "UserPromptSubmit",
            None,
            format!("{} hook --event UserPromptSubmit", bin),
        ),
        (
            "PreToolUse",
            Some("Write|Edit|MultiEdit|NotebookEdit|Bash"),
            format!("{} hook --event PreToolUse", bin),
        ),
        ("Stop", None, format!("{} hook --event Stop", bin)),
    ];

    for (event, matcher, cmd) in specs {
        let arr = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| anyhow::anyhow!("hooks.{} is not an array", event))?;

        let already = arr.iter().any(|group| {
            group
                .get("hooks")
                .and_then(Value::as_array)
                .is_some_and(|hs| {
                    hs.iter()
                        .any(|h| h.get("command").and_then(Value::as_str) == Some(cmd.as_str()))
                })
        });

        if !already {
            let mut group = serde_json::Map::new();
            if let Some(m) = matcher {
                group.insert("matcher".to_string(), json!(m));
            }
            group.insert(
                "hooks".to_string(),
                json!([{ "type": "command", "command": cmd, "timeout": 5 }]),
            );
            arr.push(Value::Object(group));
        }
    }

    let pretty = serde_json::to_string_pretty(&doc)?;
    fs::write(path, format!("{}\n", pretty))
        .with_context(|| format!("failed to write {}", path.display()))
}

fn normalize_event(raw: &str) -> String {
    match raw.trim() {
        "UserPromptSubmit" | "user_prompt_submit" | "beforeSubmitPrompt" => {
            "user_prompt_submit".to_string()
        }
        "PreToolUse" | "pre_tool_use" | "beforeShellExecution" => "pre_tool_use".to_string(),
        "PostToolUse" | "post_tool_use" | "afterFileEdit" | "afterShellExecution" => {
            "post_tool_use".to_string()
        }
        "Stop" | "stop" => "stop".to_string(),
        other if !other.is_empty() => other.to_ascii_lowercase(),
        _ => "hook".to_string(),
    }
}

fn is_mutating_tool(tool: &str) -> bool {
    let lower = tool.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "write"
            | "edit"
            | "multiedit"
            | "notebookedit"
            | "bash"
            | "search_replace"
            | "write_file"
            | "edit_file"
            | "create_file"
            | "delete_file"
            | "run_terminal_command"
            | "run_command"
            | "apply_patch"
            | "shell"
            | "execute_command"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "patch_file"
            | "str_replace_editor"
            | "str_replace_based_edit_tool"
            | "rm_file"
            | "remove_file"
    )
}

fn build_hook_label(event: &str, input: &HookInput) -> Option<String> {
    if event == "user_prompt_submit" {
        if let Some(ref p) = input.prompt {
            let cleaned: String = p
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(72)
                .collect();
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
        return Some("turn start".to_string());
    }
    if event == "pre_tool_use" {
        if let Some(ref tool) = input.tool_name {
            if let Some(target_file) = extract_safe_filename(input.tool_input.as_ref()) {
                return Some(format!("pre {} ({})", tool, target_file));
            }
            return Some(format!("pre {}", tool));
        }
    }
    if event == "stop" {
        return Some("turn end".to_string());
    }
    None
}

fn extract_safe_filename(tool_input: Option<&Value>) -> Option<String> {
    let obj = tool_input?.as_object()?;
    for key in ["file_path", "path", "target_file", "filename"] {
        if let Some(val) = obj.get(key).and_then(Value::as_str) {
            if let Some(name) = Path::new(val).file_name().and_then(|n| n.to_str()) {
                if !name.is_empty() {
                    return Some(name.to_string());
                }
            }
        }
    }
    None
}

fn resolve_grok_home() -> Result<PathBuf> {
    if let Ok(v) = std::env::var("GROK_HOME") {
        let t = v.trim();
        if !t.is_empty() {
            return Ok(PathBuf::from(t));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return Ok(PathBuf::from(home).join(".grok"));
    }
    bail!("cannot determine GROK_HOME or HOME")
}

pub fn percent_encode_path(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn read_summary_json(path: &Path) -> (Option<String>, Option<String>) {
    let Ok(raw) = fs::read(path) else {
        return (None, None);
    };
    let Ok(val) = serde_json::from_slice::<Value>(&raw) else {
        return (None, None);
    };
    let title = val
        .get("generated_title")
        .or_else(|| val.get("session_summary"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let updated_at = val
        .get("updated_at")
        .or_else(|| val.get("created_at"))
        .and_then(Value::as_str)
        .map(str::to_string);
    (title, updated_at)
}

fn count_non_empty_lines(path: &Path) -> usize {
    let Ok(f) = fs::File::open(path) else {
        return 0;
    };
    BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .count()
}

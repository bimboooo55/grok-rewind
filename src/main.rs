use std::env;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Result};
use grok_rewind::diff::{diff_against_live, diff_snapshots, DiffKind, DiffOptions};
use grok_rewind::hook::{install_hooks, read_grok_sessions, run_hook};
use grok_rewind::mcp::run_stdio;
use grok_rewind::scan::{find_root, ScanOptions};
use grok_rewind::store::{GcOptions, RestoreOptions, SnapshotRequest, Store};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {:#}", e);
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    if raw_args.is_empty() {
        print_usage();
        return Ok(());
    }

    let mut json_out = false;
    let mut root_arg: Option<PathBuf> = None;
    let mut rest: Vec<String> = Vec::new();

    let mut i = 0;
    while i < raw_args.len() {
        let arg = raw_args[i].as_str();
        if takes_value(arg) {
            rest.push(raw_args[i].clone());
            if let Some(next) = raw_args.get(i + 1) {
                rest.push(next.clone());
                i += 1;
            }
        } else if arg == "--json" {
            json_out = true;
        } else if arg == "--root" {
            i += 1;
            let Some(val) = raw_args.get(i) else {
                bail!("--root requires a path");
            };
            root_arg = Some(PathBuf::from(val));
        } else {
            rest.push(raw_args[i].clone());
        }
        i += 1;
    }

    if rest.is_empty() {
        print_usage();
        return Ok(());
    }

    let cmd = rest[0].as_str();
    let args = &rest[1..];

    if cmd != "hook" && has_help_flag(args) {
        print_usage();
        return Ok(());
    }

    match cmd {
        "help" | "-h" | "--help" => {
            print_usage();
            Ok(())
        }
        "version" | "-V" | "--version" => {
            if !args.is_empty() {
                bail!("unexpected argument {}", args[0]);
            }
            println!("grok-rewind {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "snap" | "save" => cmd_snap(root_arg, args, json_out),
        "list" | "ls" => cmd_list(root_arg, args, json_out),
        "show" => cmd_show(root_arg, args, json_out),
        "diff" => cmd_diff(root_arg, args, json_out),
        "restore" | "undo" => cmd_restore(root_arg, args, json_out),
        "status" => cmd_status(root_arg, args, json_out),
        "gc" => cmd_gc(root_arg, args, json_out),
        "sessions" => cmd_sessions(root_arg, args, json_out),
        "hook" => cmd_hook(root_arg, args),
        "mcp" => cmd_mcp(root_arg, args),
        "install" => cmd_install(root_arg, args, json_out),
        _ => bail!("unknown command '{}' (run 'grok-rewind help')", cmd),
    }
}

fn takes_value(arg: &str) -> bool {
    matches!(
        arg,
        "-m" | "--label"
            | "-n"
            | "--limit"
            | "--session"
            | "-f"
            | "--file"
            | "--keep"
            | "--max-age-days"
            | "--event"
    )
}

fn has_help_flag(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if takes_value(arg) {
            i += 2;
            continue;
        }
        if arg == "-h" || arg == "--help" {
            return true;
        }
        i += 1;
    }
    false
}

fn open_store(root_arg: Option<PathBuf>) -> Result<Store> {
    let start = match root_arg {
        Some(p) => p,
        None => env::current_dir()?,
    };
    let root = find_root(&start)?;
    Store::open(root)
}

fn cmd_snap(root_arg: Option<PathBuf>, args: &[String], json_out: bool) -> Result<()> {
    let mut label: Option<String> = None;
    let mut dedup = false;
    let mut include_ignored = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-m" | "--label" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    bail!("--label requires a value");
                };
                label = Some(val.clone());
            }
            "--dedup" => dedup = true,
            "--include-ignored" => include_ignored = true,
            flag if flag.starts_with('-') => bail!("unknown flag {}", flag),
            pos => {
                if label.is_none() {
                    label = Some(pos.to_string());
                } else {
                    bail!("unexpected argument {}", pos);
                }
            }
        }
        i += 1;
    }

    let store = open_store(root_arg)?;
    let outcome = store.take_snapshot(SnapshotRequest {
        label,
        event: Some("manual".to_string()),
        dedup,
        scan: ScanOptions {
            include_ignored,
            ..Default::default()
        },
        ..Default::default()
    })?;

    if json_out {
        println!("{}", serde_json::to_string_pretty(&outcome)?);
    } else if outcome.created {
        println!(
            "{}  {} files  {}  (+{} new, {} reused blobs)",
            outcome.meta.id,
            outcome.meta.file_count,
            fmt_bytes(outcome.meta.total_bytes),
            outcome.new_blobs,
            outcome.reused_blobs
        );
    } else {
        println!("{}  unchanged (dedup)", outcome.meta.id);
    }
    Ok(())
}

fn cmd_list(root_arg: Option<PathBuf>, args: &[String], json_out: bool) -> Result<()> {
    let mut limit: usize = 20;
    let mut session_filter: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-n" | "--limit" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    bail!("--limit requires a number");
                };
                limit = val.parse()?;
            }
            "--session" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    bail!("--session requires an id");
                };
                session_filter = Some(val.clone());
            }
            other => bail!("unknown argument {}", other),
        }
        i += 1;
    }

    let store = open_store(root_arg)?;
    let mut items = store.list()?;
    if let Some(ref sid) = session_filter {
        items.retain(|m| m.session_id.as_deref() == Some(sid.as_str()));
    }
    items.reverse();
    items.truncate(limit);

    if json_out {
        println!("{}", serde_json::to_string_pretty(&items)?);
        return Ok(());
    }
    if items.is_empty() {
        println!("no snapshots");
        return Ok(());
    }

    for m in items {
        let ev = m.event.as_deref().unwrap_or("-");
        let lbl = m.label.as_deref().unwrap_or("");
        println!(
            "{:<16} {:<18} {:>5} files {:>9}  {}",
            m.id,
            ev,
            m.file_count,
            fmt_bytes(m.total_bytes),
            lbl
        );
    }
    Ok(())
}

fn cmd_show(root_arg: Option<PathBuf>, args: &[String], json_out: bool) -> Result<()> {
    let query = match args {
        [] => "latest",
        [flag] if flag.starts_with('-') => bail!("unknown flag {}", flag),
        [id] => id.as_str(),
        [_, extra, ..] => bail!("unexpected argument {}", extra),
    };
    let store = open_store(root_arg)?;
    let manifest = store.load_manifest(query)?;

    if json_out {
        println!("{}", serde_json::to_string_pretty(&manifest)?);
        return Ok(());
    }

    let m = &manifest.meta;
    println!("id:      {}", m.id);
    println!("tree:    {}", m.tree_hash);
    println!("files:   {} ({})", m.file_count, fmt_bytes(m.total_bytes));
    if let Some(ref ev) = m.event {
        println!("event:   {}", ev);
    }
    if let Some(ref lbl) = m.label {
        println!("label:   {}", lbl);
    }
    if let Some(ref sid) = m.session_id {
        println!("session: {}", sid);
    }
    if let Some(ref pid) = m.prompt_id {
        println!("prompt:  {}", pid);
    }
    for (path, entry) in &manifest.entries {
        println!("  {:>9}  {}", fmt_bytes(entry.size), path);
    }
    Ok(())
}

fn cmd_diff(root_arg: Option<PathBuf>, args: &[String], json_out: bool) -> Result<()> {
    let mut stat_only = false;
    let mut include_ignored = false;
    let mut files = Vec::new();
    let mut positional = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--stat" => stat_only = true,
            "--include-ignored" => include_ignored = true,
            "-f" | "--file" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    bail!("--file requires a path");
                };
                files.push(val.clone());
            }
            flag if flag.starts_with('-') => bail!("unknown flag {}", flag),
            pos => positional.push(pos.to_string()),
        }
        i += 1;
    }

    let store = open_store(root_arg)?;
    let opts = DiffOptions {
        include_patch: !stat_only,
        files,
        scan: ScanOptions {
            include_ignored,
            ..Default::default()
        },
    };

    let report = match positional.as_slice() {
        [] => diff_against_live(&store, "latest", &opts)?,
        [from] => diff_against_live(&store, from, &opts)?,
        [from, to] => diff_snapshots(&store, from, to, &opts)?,
        _ => bail!("usage: grok-rewind diff [from] [to] [--stat] [--file path]"),
    };

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    if report.changes.is_empty() {
        println!("no differences ({} -> {})", report.from, report.to);
        return Ok(());
    }

    for ch in &report.changes {
        let tag = match ch.kind {
            DiffKind::Added => "A",
            DiffKind::Modified => "M",
            DiffKind::Deleted => "D",
            DiffKind::ModeChanged => "T",
        };
        if ch.binary {
            println!("{} {} (binary)", tag, ch.path);
        } else {
            println!("{} {}", tag, ch.path);
        }
        if let Some(ref patch) = ch.patch {
            print!("{}", patch);
        }
    }
    Ok(())
}

fn cmd_restore(root_arg: Option<PathBuf>, args: &[String], json_out: bool) -> Result<()> {
    let mut target: Option<String> = None;
    let mut opts = RestoreOptions::default();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => opts.dry_run = true,
            "--no-backup" => opts.no_backup = true,
            "--keep-extra" => opts.keep_extra = true,
            "--include-ignored" => opts.scan.include_ignored = true,
            "-f" | "--file" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    bail!("--file requires a path");
                };
                opts.files.push(val.clone());
            }
            flag if flag.starts_with('-') => bail!("unknown flag {}", flag),
            pos => {
                if target.is_none() {
                    target = Some(pos.to_string());
                } else {
                    bail!("unexpected argument {}", pos);
                }
            }
        }
        i += 1;
    }

    let query = target.as_deref().unwrap_or("latest");
    let store = open_store(root_arg)?;
    let report = store.restore(query, opts)?;

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let prefix = if report.dry_run { "dry-run " } else { "" };
    println!(
        "{}restore {}: {} restored, {} deleted, {} unchanged",
        prefix,
        report.target_id,
        report.restored.len(),
        report.deleted.len(),
        report.unchanged
    );
    if let Some(ref b) = report.backup_id {
        println!("backup: {}", b);
    }
    for p in &report.restored {
        println!("  R {}", p);
    }
    for p in &report.deleted {
        println!("  D {}", p);
    }
    Ok(())
}

fn cmd_status(root_arg: Option<PathBuf>, args: &[String], json_out: bool) -> Result<()> {
    if let Some(extra) = args.first() {
        bail!("unexpected argument {}", extra);
    }
    let store = open_store(root_arg)?;
    let st = store.status()?;

    if json_out {
        println!("{}", serde_json::to_string_pretty(&st)?);
        return Ok(());
    }

    println!("root:       {}", st.root);
    println!("store:      {}", st.store_dir);
    println!("snapshots:  {}", st.snapshots);
    println!("blobs:      {}", st.unique_blobs);
    println!(
        "disk usage: {} compressed ({} logical)",
        fmt_bytes(st.compressed_bytes),
        fmt_bytes(st.logical_bytes)
    );
    if let Some(ref latest) = st.latest {
        println!("latest:     {}", latest.id);
    }
    Ok(())
}

fn cmd_gc(root_arg: Option<PathBuf>, args: &[String], json_out: bool) -> Result<()> {
    let mut opts = GcOptions::default();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--keep" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    bail!("--keep requires a number");
                };
                opts.keep_last = val.parse()?;
            }
            "--max-age-days" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    bail!("--max-age-days requires a number");
                };
                let days: u64 = val.parse()?;
                opts.max_age_secs = Some(days.saturating_mul(86_400));
            }
            "--dry-run" => opts.dry_run = true,
            other => bail!("unknown argument {}", other),
        }
        i += 1;
    }

    let store = open_store(root_arg)?;
    let report = store.gc(opts)?;

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let prefix = if report.dry_run { "dry-run " } else { "" };
    println!(
        "{}gc: removed {} snapshots (kept {}), {} blobs, reclaimed {}",
        prefix,
        report.snapshots_removed,
        report.snapshots_kept,
        report.blobs_removed,
        fmt_bytes(report.bytes_reclaimed)
    );
    Ok(())
}

fn cmd_sessions(root_arg: Option<PathBuf>, args: &[String], json_out: bool) -> Result<()> {
    if let Some(extra) = args.first() {
        bail!("unexpected argument {}", extra);
    }
    let store = open_store(root_arg)?;
    let sessions = read_grok_sessions(store.root(), &store)?;

    if json_out {
        println!("{}", serde_json::to_string_pretty(&sessions)?);
        return Ok(());
    }
    if sessions.is_empty() {
        println!(
            "no grok-build sessions found for {}",
            store.root().display()
        );
        return Ok(());
    }
    for s in sessions {
        println!(
            "{}  rewind_points={}  snapshots={}  {}",
            s.session_id,
            s.rewind_points,
            s.linked_snapshots,
            s.title.as_deref().unwrap_or("")
        );
    }
    Ok(())
}

fn cmd_hook(root_arg: Option<PathBuf>, args: &[String]) -> Result<()> {
    let mut event: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--event" => {
                i += 1;
                event = args.get(i).cloned();
            }
            _ => {}
        }
        i += 1;
    }

    let res = run_hook(event.as_deref(), root_arg.as_deref(), io::stdin().lock());
    if let Some(out) = res.stdout_json {
        println!("{}", out);
    }
    Ok(())
}

fn cmd_mcp(root_arg: Option<PathBuf>, args: &[String]) -> Result<()> {
    if let Some(extra) = args.first() {
        bail!("unexpected argument {}", extra);
    }
    let start = match root_arg {
        Some(p) => p,
        None => env::current_dir()?,
    };
    let root = find_root(&start)?;
    run_stdio(root)
}

fn cmd_install(root_arg: Option<PathBuf>, args: &[String], json_out: bool) -> Result<()> {
    let target = match args {
        [] => "grok",
        [flag] if flag.starts_with('-') => bail!("unknown flag {}", flag),
        [t] => t.as_str(),
        [_, extra, ..] => bail!("unexpected argument {}", extra),
    };
    let start = match root_arg {
        Some(p) => p,
        None => env::current_dir()?,
    };
    let root = find_root(&start)?;
    let written = install_hooks(target, &root)?;

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "target": target,
                "path": written.display().to_string()
            }))?
        );
    } else {
        println!("installed {} hooks -> {}", target, written.display());
    }
    Ok(())
}

fn fmt_bytes(n: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let f = n as f64;
    if f >= GB {
        format!("{:.1} GiB", f / GB)
    } else if f >= MB {
        format!("{:.1} MiB", f / MB)
    } else if f >= KB {
        format!("{:.1} KiB", f / KB)
    } else {
        format!("{} B", n)
    }
}

fn print_usage() {
    println!(
        "grok-rewind {}

usage:
  grok-rewind [--root DIR] [--json] <command> [args]

commands:
  snap [--label TEXT] [--dedup] [--include-ignored]
  list [--limit N] [--session ID]
  show [ID]
  diff [FROM] [TO] [--stat] [--file PATH]
  restore [ID] [--dry-run] [--no-backup] [--keep-extra] [--file PATH]
  status
  gc [--keep N] [--max-age-days N] [--dry-run]
  sessions
  hook [--event NAME]
  mcp
  install <grok|grok-global|claude>
  version",
        env!("CARGO_PKG_VERSION")
    );
}

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{bail, Context, Result};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    File,
    Symlink,
}

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub include_ignored: bool,
    pub max_file_bytes: u64,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            include_ignored: false,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScannedEntry {
    pub rel_path: String,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub ctime_sec: i64,
    pub ctime_nsec: u32,
    pub ino: u64,
    pub mode: u32,
}

#[derive(Debug, Clone)]
pub struct ScanResult {
    pub entries: Vec<ScannedEntry>,
    pub skipped_large: Vec<String>,
}

pub fn find_root(start: &Path) -> Result<PathBuf> {
    let base = fs::canonicalize(start)
        .with_context(|| format!("cannot resolve path {}", start.display()))?;
    let start_dir = if base.is_file() {
        base.parent().unwrap_or(&base).to_path_buf()
    } else {
        base
    };
    let home = std::env::var_os("HOME").and_then(|h| fs::canonicalize(h).ok());

    let mut cur = start_dir.clone();
    loop {
        let is_start = cur == start_dir;
        let is_home = home.as_deref() == Some(cur.as_path());
        let is_fs_root = cur.parent().is_none();

        if (is_start || (!is_home && !is_fs_root))
            && (cur.join(".git").exists() || cur.join(".grok-rewind").exists())
        {
            return Ok(cur);
        }
        if is_home || is_fs_root {
            return Ok(start_dir);
        }
        match cur.parent() {
            Some(parent) => cur = parent.to_path_buf(),
            None => return Ok(start_dir),
        }
    }
}

pub fn normalize_rel_path(rel: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("non-utf8 path component"))?;
                if s.is_empty() || s.contains('\0') {
                    bail!("invalid path component");
                }
                parts.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("unsafe path component in {}", rel.display());
            }
        }
    }
    if parts.is_empty() {
        bail!("empty relative path");
    }
    Ok(parts.join("/"))
}

pub fn validate_rel_path(rel: &str) -> Result<PathBuf> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\0') {
        bail!("invalid relative path: {}", rel);
    }
    let mut out = PathBuf::new();
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains('\\') {
            bail!("unsafe path segment in {}", rel);
        }
        out.push(part);
    }
    if let Some(first) = out.components().next() {
        if let Component::Normal(seg) = first {
            if seg == ".git" || seg == ".grok-rewind" {
                bail!("refusing to touch reserved path {}", rel);
            }
        }
    }
    Ok(out)
}

pub fn scan_workspace(root: &Path, opts: &ScanOptions) -> Result<ScanResult> {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .follow_links(false)
        .parents(true)
        .ignore(!opts.include_ignored)
        .git_ignore(!opts.include_ignored)
        .git_global(!opts.include_ignored)
        .git_exclude(!opts.include_ignored)
        .require_git(false)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name();
            name != ".git" && name != ".grok-rewind"
        });

    let mut entries = Vec::new();
    let mut skipped_large = Vec::new();

    for item in builder.build() {
        let entry = match item {
            Ok(e) => e,
            Err(_) => continue,
        };
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let ft = meta.file_type();
        let kind = if ft.is_symlink() {
            EntryKind::Symlink
        } else if ft.is_file() {
            EntryKind::File
        } else {
            continue;
        };

        let rel = match path.strip_prefix(root) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let rel_path = match normalize_rel_path(rel) {
            Ok(p) => p,
            Err(_) => continue,
        };

        let size = meta.len();
        if kind == EntryKind::File && size > opts.max_file_bytes {
            skipped_large.push(rel_path);
            continue;
        }

        let (mtime_sec, mtime_nsec) = extract_mtime(&meta);
        let (ctime_sec, ctime_nsec, ino, mode) = extract_unix_stat(&meta);

        entries.push(ScannedEntry {
            rel_path,
            kind,
            size,
            mtime_sec,
            mtime_nsec,
            ctime_sec,
            ctime_nsec,
            ino,
            mode,
        });
    }

    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    skipped_large.sort();

    Ok(ScanResult {
        entries,
        skipped_large,
    })
}

fn extract_mtime(meta: &fs::Metadata) -> (i64, u32) {
    match meta.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => {
                let d = e.duration();
                (-(d.as_secs() as i64), d.subsec_nanos())
            }
        },
        Err(_) => (0, 0),
    }
}

#[cfg(unix)]
fn extract_unix_stat(meta: &fs::Metadata) -> (i64, u32, u64, u32) {
    use std::os::unix::fs::MetadataExt;
    (
        meta.ctime(),
        meta.ctime_nsec() as u32,
        meta.ino(),
        meta.mode() & 0o777,
    )
}

#[cfg(not(unix))]
fn extract_unix_stat(_meta: &fs::Metadata) -> (i64, u32, u64, u32) {
    (0, 0, 0, 0o644)
}

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;
use similar::TextDiff;

use crate::scan::{normalize_rel_path, scan_workspace, EntryKind, ScanOptions};
use crate::store::{ManifestEntry, Store};

const MAX_PATCH_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffKind {
    Added,
    Modified,
    Deleted,
    ModeChanged,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileChange {
    pub path: String,
    pub kind: DiffKind,
    pub old_bytes: Option<u64>,
    pub new_bytes: Option<u64>,
    pub binary: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffReport {
    pub from: String,
    pub to: String,
    pub changes: Vec<FileChange>,
}

#[derive(Debug, Clone, Default)]
pub struct DiffOptions {
    pub include_patch: bool,
    pub files: Vec<String>,
    pub scan: ScanOptions,
}

pub fn diff_against_live(
    store: &Store,
    from_query: &str,
    opts: &DiffOptions,
) -> Result<DiffReport> {
    let manifest = store.load_manifest(from_query)?;
    let scanned = scan_workspace(store.root(), &opts.scan)?;

    let mut live_entries: BTreeMap<String, ManifestEntry> = BTreeMap::new();
    let mut live_bytes: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    let filter = build_filter(&opts.files);

    for item in scanned.entries {
        if let Some(ref flt) = filter {
            if !flt.contains(&item.rel_path) {
                continue;
            }
        }
        let abs = store.root().join(&item.rel_path);
        match item.kind {
            EntryKind::Symlink => {
                if let Ok(t) = fs::read_link(&abs) {
                    let s = t.to_string_lossy().into_owned();
                    let hash = blake3::hash(s.as_bytes()).to_hex().to_string();
                    live_entries.insert(
                        item.rel_path,
                        ManifestEntry {
                            kind: EntryKind::Symlink,
                            hash,
                            size: s.len() as u64,
                            mode: item.mode,
                            link_target: Some(s),
                        },
                    );
                }
            }
            EntryKind::File => {
                if let Ok(data) = fs::read(&abs) {
                    let hash = blake3::hash(&data).to_hex().to_string();
                    let changed = manifest
                        .entries
                        .get(&item.rel_path)
                        .is_none_or(|e| e.kind != EntryKind::File || e.hash != hash);
                    live_entries.insert(
                        item.rel_path.clone(),
                        ManifestEntry {
                            kind: EntryKind::File,
                            hash,
                            size: data.len() as u64,
                            mode: item.mode,
                            link_target: None,
                        },
                    );
                    if opts.include_patch && changed {
                        live_bytes.insert(item.rel_path, data);
                    }
                }
            }
        }
    }

    let changes = compute_changes(
        &manifest.entries,
        &live_entries,
        filter.as_ref(),
        opts.include_patch,
        |e| load_manifest_bytes(store, e),
        |path, e| {
            if e.kind == EntryKind::Symlink {
                return Ok(format_symlink_bytes(e.link_target.as_deref().unwrap_or("")));
            }
            if let Some(b) = live_bytes.get(path) {
                return Ok(b.clone());
            }
            Ok(fs::read(store.root().join(path)).unwrap_or_default())
        },
    )?;

    Ok(DiffReport {
        from: manifest.meta.id,
        to: "workspace".to_string(),
        changes,
    })
}

pub fn diff_snapshots(
    store: &Store,
    from_query: &str,
    to_query: &str,
    opts: &DiffOptions,
) -> Result<DiffReport> {
    let from = store.load_manifest(from_query)?;
    let to = store.load_manifest(to_query)?;
    let filter = build_filter(&opts.files);

    let changes = compute_changes(
        &from.entries,
        &to.entries,
        filter.as_ref(),
        opts.include_patch,
        |e| load_manifest_bytes(store, e),
        |_, e| load_manifest_bytes(store, e),
    )?;

    Ok(DiffReport {
        from: from.meta.id,
        to: to.meta.id,
        changes,
    })
}

fn load_manifest_bytes(store: &Store, entry: &ManifestEntry) -> Result<Vec<u8>> {
    match entry.kind {
        EntryKind::Symlink => Ok(format_symlink_bytes(
            entry.link_target.as_deref().unwrap_or(""),
        )),
        EntryKind::File => store.read_blob(&entry.hash),
    }
}

fn format_symlink_bytes(target: &str) -> Vec<u8> {
    format!("symlink -> {}\n", target).into_bytes()
}

fn compute_changes<F1, F2>(
    old_map: &BTreeMap<String, ManifestEntry>,
    new_map: &BTreeMap<String, ManifestEntry>,
    filter: Option<&HashSet<String>>,
    include_patch: bool,
    read_old: F1,
    read_new: F2,
) -> Result<Vec<FileChange>>
where
    F1: Fn(&ManifestEntry) -> Result<Vec<u8>>,
    F2: Fn(&str, &ManifestEntry) -> Result<Vec<u8>>,
{
    let mut keys: BTreeSet<&String> = BTreeSet::new();
    keys.extend(old_map.keys());
    keys.extend(new_map.keys());

    let mut out = Vec::new();
    for path in keys {
        if let Some(flt) = filter {
            if !flt.contains(path) {
                continue;
            }
        }
        match (old_map.get(path), new_map.get(path)) {
            (None, Some(new_e)) => {
                let (binary, patch) = if include_patch {
                    let bytes = read_new(path, new_e)?;
                    build_patch(path, &[], &bytes)
                } else {
                    (false, None)
                };
                out.push(FileChange {
                    path: path.clone(),
                    kind: DiffKind::Added,
                    old_bytes: None,
                    new_bytes: Some(new_e.size),
                    binary,
                    patch,
                });
            }
            (Some(old_e), None) => {
                let (binary, patch) = if include_patch {
                    let bytes = read_old(old_e)?;
                    build_patch(path, &bytes, &[])
                } else {
                    (false, None)
                };
                out.push(FileChange {
                    path: path.clone(),
                    kind: DiffKind::Deleted,
                    old_bytes: Some(old_e.size),
                    new_bytes: None,
                    binary,
                    patch,
                });
            }
            (Some(old_e), Some(new_e)) => {
                if old_e.kind != new_e.kind || old_e.hash != new_e.hash {
                    let (binary, patch) = if include_patch {
                        let a = read_old(old_e)?;
                        let b = read_new(path, new_e)?;
                        build_patch(path, &a, &b)
                    } else {
                        (false, None)
                    };
                    out.push(FileChange {
                        path: path.clone(),
                        kind: DiffKind::Modified,
                        old_bytes: Some(old_e.size),
                        new_bytes: Some(new_e.size),
                        binary,
                        patch,
                    });
                } else if old_e.mode != new_e.mode {
                    out.push(FileChange {
                        path: path.clone(),
                        kind: DiffKind::ModeChanged,
                        old_bytes: Some(old_e.size),
                        new_bytes: Some(new_e.size),
                        binary: false,
                        patch: None,
                    });
                }
            }
            (None, None) => {}
        }
    }
    Ok(out)
}

fn build_patch(path: &str, old: &[u8], new: &[u8]) -> (bool, Option<String>) {
    if is_binary(old) || is_binary(new) {
        return (true, None);
    }
    let (Ok(a), Ok(b)) = (std::str::from_utf8(old), std::str::from_utf8(new)) else {
        return (true, None);
    };
    let diff = TextDiff::from_lines(a, b);
    let mut rendered = diff
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{}", path), &format!("b/{}", path))
        .to_string();
    if rendered.len() > MAX_PATCH_BYTES {
        let mut end = MAX_PATCH_BYTES;
        while !rendered.is_char_boundary(end) {
            end -= 1;
        }
        rendered.truncate(end);
        rendered.push_str("\n... [diff truncated]\n");
    }
    (false, Some(rendered))
}

fn is_binary(data: &[u8]) -> bool {
    let check_len = data.len().min(8192);
    data[..check_len].contains(&0)
}

fn build_filter(files: &[String]) -> Option<HashSet<String>> {
    if files.is_empty() {
        return None;
    }
    Some(
        files
            .iter()
            .map(|f| {
                let replaced = f.replace('\\', "/");
                normalize_rel_path(Path::new(&replaced))
                    .unwrap_or_else(|_| replaced.trim_start_matches("./").to_string())
            })
            .collect(),
    )
}

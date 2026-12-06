use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::scan::{normalize_rel_path, scan_workspace, validate_rel_path, EntryKind, ScanOptions};

const ZSTD_LEVEL: i32 = 3;
const LOCK_STALE_SECS: u64 = 30;
const LOCK_WAIT_MS: u64 = 5000;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub kind: EntryKind,
    pub hash: String,
    pub size: u64,
    pub mode: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub id: String,
    pub seq: u64,
    pub created_at: u64,
    pub tree_hash: String,
    pub file_count: usize,
    pub total_bytes: u64,
    #[serde(default)]
    pub skipped_large: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub is_pre_restore: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub meta: SnapshotMeta,
    pub entries: BTreeMap<String, ManifestEntry>,
}

#[derive(Debug, Clone, Default)]
pub struct SnapshotRequest {
    pub label: Option<String>,
    pub event: Option<String>,
    pub session_id: Option<String>,
    pub prompt_id: Option<String>,
    pub tool_name: Option<String>,
    pub dedup: bool,
    pub is_pre_restore: bool,
    pub scan: ScanOptions,
}

#[derive(Debug, Clone, Serialize)]
pub struct SnapshotOutcome {
    pub meta: SnapshotMeta,
    pub created: bool,
    pub new_blobs: usize,
    pub reused_blobs: usize,
    pub skipped_large_paths: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RestoreOptions {
    pub dry_run: bool,
    pub no_backup: bool,
    pub keep_extra: bool,
    pub files: Vec<String>,
    pub scan: ScanOptions,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreReport {
    pub target_id: String,
    pub backup_id: Option<String>,
    pub restored: Vec<String>,
    pub deleted: Vec<String>,
    pub unchanged: usize,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct GcOptions {
    pub keep_last: usize,
    pub max_age_secs: Option<u64>,
    pub dry_run: bool,
}

impl Default for GcOptions {
    fn default() -> Self {
        Self {
            keep_last: 50,
            max_age_secs: None,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct GcReport {
    pub snapshots_removed: usize,
    pub snapshots_kept: usize,
    pub blobs_removed: usize,
    pub bytes_reclaimed: u64,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreStatus {
    pub root: String,
    pub store_dir: String,
    pub snapshots: usize,
    pub unique_blobs: usize,
    pub compressed_bytes: u64,
    pub logical_bytes: u64,
    pub latest: Option<SnapshotMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StatCacheEntry {
    size: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    #[serde(default)]
    ctime_sec: i64,
    #[serde(default)]
    ctime_nsec: u32,
    #[serde(default)]
    ino: u64,
    hash: String,
}

#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    dir: PathBuf,
}

struct LockGuard {
    path: PathBuf,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Store {
    pub fn open(root: PathBuf) -> Result<Self> {
        let canonical = fs::canonicalize(&root).unwrap_or(root);
        let dir = resolve_store_dir(&canonical);
        Ok(Self {
            root: canonical,
            dir,
        })
    }

    pub fn open_at(root: PathBuf, dir: PathBuf) -> Result<Self> {
        let canonical = fs::canonicalize(&root).unwrap_or(root);
        Ok(Self {
            root: canonical,
            dir,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn objects_dir(&self) -> PathBuf {
        self.dir.join("objects")
    }

    fn snapshots_dir(&self) -> PathBuf {
        self.dir.join("snapshots")
    }

    fn index_path(&self) -> PathBuf {
        self.dir.join("index.jsonl")
    }

    fn stat_cache_path(&self) -> PathBuf {
        self.dir.join("stat_cache.json")
    }

    fn blob_path(&self, hash: &str) -> Result<PathBuf> {
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("invalid blake3 hash: {}", hash);
        }
        Ok(self
            .objects_dir()
            .join(&hash[..2])
            .join(format!("{}.zst", &hash[2..])))
    }

    fn ensure_layout(&self) -> Result<()> {
        fs::create_dir_all(self.objects_dir())?;
        fs::create_dir_all(self.snapshots_dir())?;
        self.ensure_git_exclude();
        Ok(())
    }

    fn ensure_git_exclude(&self) {
        if self.dir != self.root.join(".grok-rewind") {
            return;
        }
        let git_dir = self.root.join(".git");
        if !git_dir.is_dir() {
            return;
        }
        let info_dir = git_dir.join("info");
        if fs::create_dir_all(&info_dir).is_err() {
            return;
        }
        let exclude = info_dir.join("exclude");
        let content = fs::read_to_string(&exclude).unwrap_or_default();
        if content
            .lines()
            .any(|l| l.trim() == ".grok-rewind/" || l.trim() == ".grok-rewind")
        {
            return;
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&exclude) {
            if !content.is_empty() && !content.ends_with('\n') {
                let _ = writeln!(f);
            }
            let _ = writeln!(f, ".grok-rewind/");
        }
    }

    fn lock(&self) -> Result<LockGuard> {
        fs::create_dir_all(&self.dir)?;
        let lock_path = self.dir.join(".lock");
        let start = SystemTime::now();
        loop {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut f) => {
                    let _ = writeln!(f, "{}", std::process::id());
                    return Ok(LockGuard { path: lock_path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if is_stale_lock(&lock_path) {
                        let _ = fs::remove_file(&lock_path);
                        continue;
                    }
                    let waited = SystemTime::now()
                        .duration_since(start)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    if waited >= LOCK_WAIT_MS {
                        bail!("timed out waiting for store lock {}", lock_path.display());
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(e).context("failed to acquire store lock"),
            }
        }
    }

    pub fn take_snapshot(&self, req: SnapshotRequest) -> Result<SnapshotOutcome> {
        let _guard = self.lock()?;
        self.take_snapshot_locked(req)
    }

    fn take_snapshot_locked(&self, req: SnapshotRequest) -> Result<SnapshotOutcome> {
        self.ensure_layout()?;
        let cache = self.load_stat_cache();
        let mut next_cache: HashMap<String, StatCacheEntry> = HashMap::new();

        let scanned = scan_workspace(&self.root, &req.scan)?;
        let now_sec = (now_millis() / 1000) as i64;
        let mut entries = BTreeMap::new();
        let mut new_blobs = 0usize;
        let mut reused_blobs = 0usize;
        let mut total_bytes = 0u64;

        for item in &scanned.entries {
            let abs = self.root.join(&item.rel_path);
            match item.kind {
                EntryKind::Symlink => {
                    let target = match fs::read_link(&abs) {
                        Ok(t) => t.to_string_lossy().into_owned(),
                        Err(_) => continue,
                    };
                    let hash = blake3::hash(target.as_bytes()).to_hex().to_string();
                    entries.insert(
                        item.rel_path.clone(),
                        ManifestEntry {
                            kind: EntryKind::Symlink,
                            hash,
                            size: target.len() as u64,
                            mode: item.mode,
                            link_target: Some(target),
                        },
                    );
                }
                EntryKind::File => {
                    let not_racy = (now_sec - item.mtime_sec).abs() > 2;
                    let cached_hit = if not_racy {
                        cache.get(&item.rel_path).and_then(|c| {
                            if c.size == item.size
                                && c.mtime_sec == item.mtime_sec
                                && c.mtime_nsec == item.mtime_nsec
                                && c.ctime_sec == item.ctime_sec
                                && c.ctime_nsec == item.ctime_nsec
                                && c.ino == item.ino
                            {
                                if let Ok(bp) = self.blob_path(&c.hash) {
                                    if bp.is_file() {
                                        return Some(c.hash.clone());
                                    }
                                }
                            }
                            None
                        })
                    } else {
                        None
                    };

                    let (hash, actual_size, cache_valid) = if let Some(h) = cached_hit {
                        reused_blobs += 1;
                        (h, item.size, true)
                    } else {
                        let data = match fs::read(&abs) {
                            Ok(d) => d,
                            Err(_) => continue,
                        };
                        let len = data.len() as u64;
                        let h = blake3::hash(&data).to_hex().to_string();
                        if self.write_blob(&h, &data)? {
                            new_blobs += 1;
                        } else {
                            reused_blobs += 1;
                        }
                        (h, len, len == item.size)
                    };

                    total_bytes += actual_size;

                    if cache_valid {
                        next_cache.insert(
                            item.rel_path.clone(),
                            StatCacheEntry {
                                size: item.size,
                                mtime_sec: item.mtime_sec,
                                mtime_nsec: item.mtime_nsec,
                                ctime_sec: item.ctime_sec,
                                ctime_nsec: item.ctime_nsec,
                                ino: item.ino,
                                hash: hash.clone(),
                            },
                        );
                    }

                    entries.insert(
                        item.rel_path.clone(),
                        ManifestEntry {
                            kind: EntryKind::File,
                            hash,
                            size: actual_size,
                            mode: item.mode,
                            link_target: None,
                        },
                    );
                }
            }
        }

        let _ = self.save_stat_cache(&next_cache);
        let tree_hash = compute_tree_hash(&entries);
        let existing = self.list_index_internal()?;

        if req.dedup {
            if let Some(last) = existing.last() {
                if last.tree_hash == tree_hash {
                    return Ok(SnapshotOutcome {
                        meta: last.clone(),
                        created: false,
                        new_blobs,
                        reused_blobs,
                        skipped_large_paths: scanned.skipped_large,
                    });
                }
            }
        }

        let mut seq = existing.iter().map(|m| m.seq).max().unwrap_or(0) + 1;
        let mut id = format!("s{:04}-{}", seq, &tree_hash[..8]);
        while self.snapshots_dir().join(format!("{}.json", id)).exists() {
            seq += 1;
            id = format!("s{:04}-{}", seq, &tree_hash[..8]);
        }

        let meta = SnapshotMeta {
            id: id.clone(),
            seq,
            created_at: now_millis(),
            tree_hash,
            file_count: entries.len(),
            total_bytes,
            skipped_large: scanned.skipped_large.len(),
            label: req.label,
            event: req.event,
            session_id: req.session_id,
            prompt_id: req.prompt_id,
            tool_name: req.tool_name,
            parent_id: existing.last().map(|m| m.id.clone()),
            is_pre_restore: req.is_pre_restore,
        };

        let manifest = SnapshotManifest {
            meta: meta.clone(),
            entries,
        };

        let manifest_bytes = serde_json::to_vec(&manifest)?;
        let manifest_path = self.snapshots_dir().join(format!("{}.json", id));
        atomic_write(&manifest_path, &manifest_bytes)?;
        self.append_index(&meta)?;

        Ok(SnapshotOutcome {
            meta,
            created: true,
            new_blobs,
            reused_blobs,
            skipped_large_paths: scanned.skipped_large,
        })
    }

    pub fn list(&self) -> Result<Vec<SnapshotMeta>> {
        self.list_index_internal()
    }

    pub fn resolve_id(&self, query: &str) -> Result<String> {
        let list = self.list_index_internal()?;
        if list.is_empty() {
            bail!("no snapshots found");
        }
        let q = query.trim();
        if q.is_empty() || q == "latest" || q == "head" || q == "HEAD" {
            let Some(last) = list.last() else {
                bail!("no snapshots found");
            };
            return Ok(last.id.clone());
        }
        if let Some(rest) = q.strip_prefix('~') {
            let offset: usize = rest
                .parse()
                .with_context(|| format!("invalid relative selector {}", q))?;
            if offset >= list.len() {
                bail!("selector {} out of range ({} snapshots)", q, list.len());
            }
            return Ok(list[list.len() - 1 - offset].id.clone());
        }
        if let Some(pid) = q.strip_prefix("prompt:") {
            if let Some(found) = list
                .iter()
                .rev()
                .find(|m| m.prompt_id.as_deref() == Some(pid))
            {
                return Ok(found.id.clone());
            }
            bail!("no snapshot found for prompt {}", pid);
        }
        if let Ok(seq_num) = q.parse::<u64>() {
            if let Some(found) = list.iter().find(|m| m.seq == seq_num) {
                return Ok(found.id.clone());
            }
        }
        if let Some(found) = list.iter().find(|m| m.id == q) {
            return Ok(found.id.clone());
        }
        let matches: Vec<&SnapshotMeta> = list.iter().filter(|m| m.id.starts_with(q)).collect();
        match matches.len() {
            1 => Ok(matches[0].id.clone()),
            0 => bail!("snapshot not found: {}", q),
            _ => bail!("ambiguous snapshot prefix: {}", q),
        }
    }

    pub fn load_manifest(&self, query: &str) -> Result<SnapshotManifest> {
        let id = self.resolve_id(query)?;
        let path = self.snapshots_dir().join(format!("{}.json", id));
        let data = fs::read(&path)
            .with_context(|| format!("failed to read manifest {}", path.display()))?;
        let manifest: SnapshotManifest = serde_json::from_slice(&data)
            .with_context(|| format!("corrupt manifest {}", path.display()))?;
        Ok(manifest)
    }

    pub fn read_blob(&self, hash: &str) -> Result<Vec<u8>> {
        let path = self.blob_path(hash)?;
        let file = File::open(&path)
            .with_context(|| format!("missing object blob {} ({})", hash, path.display()))?;
        let mut decoder = zstd::stream::Decoder::new(file)?;
        let mut out = Vec::new();
        decoder.read_to_end(&mut out)?;
        let actual = blake3::hash(&out).to_hex().to_string();
        if actual != hash {
            bail!("blob integrity mismatch for {} (got {})", hash, actual);
        }
        Ok(out)
    }

    pub fn restore(&self, query: &str, opts: RestoreOptions) -> Result<RestoreReport> {
        let _guard = self.lock()?;
        let target = self.load_manifest(query)?;

        let filter: Option<HashSet<String>> = if opts.files.is_empty() {
            None
        } else {
            let mut set = HashSet::new();
            for f in &opts.files {
                let replaced = f.replace('\\', "/");
                let norm = normalize_rel_path(Path::new(&replaced))?;
                validate_rel_path(&norm)?;
                set.insert(norm);
            }
            Some(set)
        };

        let mut desired: BTreeMap<String, ManifestEntry> = BTreeMap::new();
        for (rel, entry) in &target.entries {
            if let Some(ref flt) = filter {
                if !flt.contains(rel) {
                    continue;
                }
            }
            validate_rel_path(rel)?;
            desired.insert(rel.clone(), entry.clone());
        }

        if let Some(ref flt) = filter {
            for wanted in flt {
                if !desired.contains_key(wanted) {
                    let abs = self.root.join(wanted);
                    if !abs.exists() && fs::symlink_metadata(&abs).is_err() {
                        bail!(
                            "file {} not in snapshot {} and not on disk",
                            wanted,
                            target.meta.id
                        );
                    }
                }
            }
        }

        let live = scan_workspace(&self.root, &opts.scan)?;
        let mut live_map: BTreeMap<String, EntryKind> = BTreeMap::new();
        for item in &live.entries {
            if let Some(ref flt) = filter {
                if !flt.contains(&item.rel_path) {
                    continue;
                }
            }
            live_map.insert(item.rel_path.clone(), item.kind);
        }

        let mut to_restore: Vec<(String, ManifestEntry)> = Vec::new();
        let mut unchanged = 0usize;

        for (rel, entry) in &desired {
            let abs = self.root.join(rel);
            if self.matches_disk(&abs, entry) {
                unchanged += 1;
            } else {
                to_restore.push((rel.clone(), entry.clone()));
            }
        }

        let mut to_delete: Vec<String> = Vec::new();
        if !opts.keep_extra {
            for rel in live_map.keys() {
                if !desired.contains_key(rel) {
                    validate_rel_path(rel)?;
                    to_delete.push(rel.clone());
                }
            }
        }

        for (rel, _) in &to_restore {
            let abs = self.root.join(rel);
            ensure_no_symlink_parent(&self.root, &abs)?;
        }
        for rel in &to_delete {
            let abs = self.root.join(rel);
            ensure_no_symlink_parent(&self.root, &abs)?;
        }

        if opts.dry_run {
            return Ok(RestoreReport {
                target_id: target.meta.id,
                backup_id: None,
                restored: to_restore.into_iter().map(|(p, _)| p).collect(),
                deleted: to_delete,
                unchanged,
                dry_run: true,
            });
        }

        let mut verified_blobs: HashMap<String, Vec<u8>> = HashMap::new();
        for (_, entry) in &to_restore {
            if entry.kind == EntryKind::File && !verified_blobs.contains_key(&entry.hash) {
                let bytes = self.read_blob(&entry.hash)?;
                verified_blobs.insert(entry.hash.clone(), bytes);
            }
        }

        let backup_id = if !opts.no_backup && (!to_restore.is_empty() || !to_delete.is_empty()) {
            let outcome = self.take_snapshot_locked(SnapshotRequest {
                label: Some(format!("pre-restore -> {}", target.meta.id)),
                event: Some("pre_restore".to_string()),
                dedup: false,
                is_pre_restore: true,
                scan: opts.scan.clone(),
                ..Default::default()
            })?;
            Some(outcome.meta.id)
        } else {
            None
        };

        let mut deleted_paths = Vec::new();
        for rel in &to_delete {
            let abs = self.root.join(rel);
            ensure_no_symlink_parent(&self.root, &abs)?;
            if let Ok(m) = fs::symlink_metadata(&abs) {
                if !m.file_type().is_dir() {
                    fs::remove_file(&abs)?;
                    prune_empty_parents(&self.root, abs.parent());
                    deleted_paths.push(rel.clone());
                }
            }
        }

        let mut restored_paths = Vec::new();
        for (rel, entry) in &to_restore {
            let abs = self.root.join(rel);
            ensure_safe_parent(&self.root, &abs)?;
            match entry.kind {
                EntryKind::File => {
                    if let Ok(m) = fs::symlink_metadata(&abs) {
                        if m.file_type().is_dir() {
                            fs::remove_dir_all(&abs)?;
                        }
                    }
                    let data = verified_blobs
                        .get(&entry.hash)
                        .ok_or_else(|| anyhow!("missing preloaded blob {}", entry.hash))?;
                    atomic_write_with_mode(&abs, data, entry.mode)?;
                }
                EntryKind::Symlink => {
                    let link_target = entry
                        .link_target
                        .as_deref()
                        .ok_or_else(|| anyhow!("missing symlink target for {}", rel))?;
                    if let Ok(m) = fs::symlink_metadata(&abs) {
                        if m.file_type().is_dir() {
                            fs::remove_dir_all(&abs)?;
                        } else {
                            fs::remove_file(&abs)?;
                        }
                    }
                    create_symlink(link_target, &abs)?;
                }
            }
            restored_paths.push(rel.clone());
        }

        let _ = fs::remove_file(self.stat_cache_path());

        Ok(RestoreReport {
            target_id: target.meta.id,
            backup_id,
            restored: restored_paths,
            deleted: deleted_paths,
            unchanged,
            dry_run: false,
        })
    }

    pub fn gc(&self, opts: GcOptions) -> Result<GcReport> {
        let _guard = self.lock()?;
        if !self.dir.exists() {
            return Ok(GcReport {
                snapshots_removed: 0,
                snapshots_kept: 0,
                blobs_removed: 0,
                bytes_reclaimed: 0,
                dry_run: opts.dry_run,
            });
        }

        let list = self.list_index_internal()?;
        let now_ms = now_millis();
        let total = list.len();
        let mut keep_ids: HashSet<String> = HashSet::new();

        for (idx, meta) in list.iter().enumerate() {
            let from_end = total - 1 - idx;
            let keep_by_count = from_end < opts.keep_last;
            let keep_by_age = match opts.max_age_secs {
                Some(max_s) => {
                    let age_ms = now_ms.saturating_sub(meta.created_at);
                    age_ms <= max_s.saturating_mul(1000)
                }
                None => false,
            };
            if keep_by_count || keep_by_age {
                keep_ids.insert(meta.id.clone());
            }
        }

        let mut kept_metas = Vec::new();
        let mut removed_snaps = Vec::new();
        for meta in list {
            if keep_ids.contains(&meta.id) {
                kept_metas.push(meta);
            } else {
                removed_snaps.push(meta);
            }
        }

        let mut live_hashes: HashSet<String> = HashSet::new();
        for meta in &kept_metas {
            let path = self.snapshots_dir().join(format!("{}.json", meta.id));
            if let Ok(bytes) = fs::read(&path) {
                if let Ok(manifest) = serde_json::from_slice::<SnapshotManifest>(&bytes) {
                    for entry in manifest.entries.values() {
                        if entry.kind == EntryKind::File {
                            live_hashes.insert(entry.hash.clone());
                        }
                    }
                }
            }
        }

        let mut blobs_removed = 0usize;
        let mut bytes_reclaimed = 0u64;

        for meta in &removed_snaps {
            let path = self.snapshots_dir().join(format!("{}.json", meta.id));
            if let Ok(m) = fs::metadata(&path) {
                bytes_reclaimed += m.len();
            }
            if !opts.dry_run {
                let _ = fs::remove_file(&path);
            }
        }

        if let Ok(prefixes) = fs::read_dir(self.objects_dir()) {
            for p_entry in prefixes.flatten() {
                let prefix_name = p_entry.file_name().to_string_lossy().into_owned();
                if prefix_name.len() != 2 {
                    continue;
                }
                if let Ok(files) = fs::read_dir(p_entry.path()) {
                    for f_entry in files.flatten() {
                        let fname = f_entry.file_name().to_string_lossy().into_owned();
                        if fname.starts_with(".tmp-") {
                            if !opts.dry_run {
                                let _ = fs::remove_file(f_entry.path());
                            }
                            continue;
                        }
                        let Some(rest) = fname.strip_suffix(".zst") else {
                            continue;
                        };
                        let full_hash = format!("{}{}", prefix_name, rest);
                        if !live_hashes.contains(&full_hash) {
                            let sz = f_entry.metadata().map(|m| m.len()).unwrap_or(0);
                            bytes_reclaimed += sz;
                            blobs_removed += 1;
                            if !opts.dry_run {
                                let _ = fs::remove_file(f_entry.path());
                            }
                        }
                    }
                }
                if !opts.dry_run {
                    let _ = fs::remove_dir(p_entry.path());
                }
            }
        }

        if !opts.dry_run {
            if let Ok(snaps) = fs::read_dir(self.snapshots_dir()) {
                for s_entry in snaps.flatten() {
                    let sname = s_entry.file_name().to_string_lossy().into_owned();
                    if sname.starts_with(".tmp-") {
                        let _ = fs::remove_file(s_entry.path());
                    }
                }
            }
            self.rewrite_index(&kept_metas)?;
            if blobs_removed > 0 {
                let _ = fs::remove_file(self.stat_cache_path());
            }
        }

        Ok(GcReport {
            snapshots_removed: removed_snaps.len(),
            snapshots_kept: kept_metas.len(),
            blobs_removed,
            bytes_reclaimed,
            dry_run: opts.dry_run,
        })
    }

    pub fn status(&self) -> Result<StoreStatus> {
        let list = self.list_index_internal()?;
        let logical_bytes: u64 = list.iter().map(|m| m.total_bytes).sum();
        let mut unique_blobs = 0usize;
        let mut compressed_bytes = 0u64;

        if let Ok(prefixes) = fs::read_dir(self.objects_dir()) {
            for p_entry in prefixes.flatten() {
                if let Ok(files) = fs::read_dir(p_entry.path()) {
                    for f_entry in files.flatten() {
                        if f_entry.file_name().to_string_lossy().ends_with(".zst") {
                            unique_blobs += 1;
                            compressed_bytes += f_entry.metadata().map(|m| m.len()).unwrap_or(0);
                        }
                    }
                }
            }
        }

        Ok(StoreStatus {
            root: self.root.display().to_string(),
            store_dir: self.dir.display().to_string(),
            snapshots: list.len(),
            unique_blobs,
            compressed_bytes,
            logical_bytes,
            latest: list.last().cloned(),
        })
    }

    fn matches_disk(&self, abs: &Path, entry: &ManifestEntry) -> bool {
        let Ok(meta) = fs::symlink_metadata(abs) else {
            return false;
        };
        match entry.kind {
            EntryKind::Symlink => {
                if !meta.file_type().is_symlink() {
                    return false;
                }
                match fs::read_link(abs) {
                    Ok(t) => Some(t.to_string_lossy().into_owned()) == entry.link_target,
                    Err(_) => false,
                }
            }
            EntryKind::File => {
                if !meta.file_type().is_file() || meta.len() != entry.size {
                    return false;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if (meta.permissions().mode() & 0o777) != entry.mode {
                        return false;
                    }
                }
                match fs::read(abs) {
                    Ok(data) => blake3::hash(&data).to_hex().as_str() == entry.hash,
                    Err(_) => false,
                }
            }
        }
    }

    fn write_blob(&self, hash: &str, data: &[u8]) -> Result<bool> {
        let dest = self.blob_path(hash)?;
        if dest.is_file() {
            return Ok(false);
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let compressed = zstd::stream::encode_all(data, ZSTD_LEVEL)?;
        atomic_write(&dest, &compressed)?;
        Ok(true)
    }

    fn list_index_internal(&self) -> Result<Vec<SnapshotMeta>> {
        let path = self.index_path();
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let file = File::open(&path)?;
        let reader = BufReader::new(file);
        let mut out = Vec::new();
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(meta) = serde_json::from_str::<SnapshotMeta>(trimmed) {
                out.push(meta);
            }
        }
        out.sort_by_key(|m| m.seq);
        Ok(out)
    }

    fn append_index(&self, meta: &SnapshotMeta) -> Result<()> {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.index_path())?;
        let line = serde_json::to_string(meta)?;
        writeln!(f, "{}", line)?;
        f.flush()?;
        Ok(())
    }

    fn rewrite_index(&self, metas: &[SnapshotMeta]) -> Result<()> {
        let mut buf = Vec::new();
        for m in metas {
            serde_json::to_writer(&mut buf, m)?;
            buf.push(b'\n');
        }
        atomic_write(&self.index_path(), &buf)
    }

    fn load_stat_cache(&self) -> HashMap<String, StatCacheEntry> {
        fs::read(self.stat_cache_path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save_stat_cache(&self, cache: &HashMap<String, StatCacheEntry>) -> Result<()> {
        let bytes = serde_json::to_vec(cache)?;
        atomic_write(&self.stat_cache_path(), &bytes)
    }
}

fn resolve_store_dir(root: &Path) -> PathBuf {
    if let Ok(custom) = std::env::var("GROK_REWIND_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            let key = blake3::hash(root.to_string_lossy().as_bytes()).to_hex();
            return PathBuf::from(trimmed).join(&key[..16]);
        }
    }
    root.join(".grok-rewind")
}

fn compute_tree_hash(entries: &BTreeMap<String, ManifestEntry>) -> String {
    let mut hasher = blake3::Hasher::new();
    for (path, e) in entries {
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update(match e.kind {
            EntryKind::File => b"F",
            EntryKind::Symlink => b"L",
        });
        hasher.update(b"\0");
        hasher.update(e.hash.as_bytes());
        hasher.update(b"\0");
        hasher.update(&e.mode.to_le_bytes());
        if let Some(ref lt) = e.link_target {
            hasher.update(b"\0");
            hasher.update(lt.as_bytes());
        }
        hasher.update(b"\n");
    }
    hasher.finalize().to_hex().to_string()
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn is_stale_lock(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let age = SystemTime::now()
        .duration_since(modified)
        .unwrap_or_default()
        .as_secs();
    if age >= LOCK_STALE_SECS {
        return true;
    }
    #[cfg(target_os = "linux")]
    if age >= 1 {
        if let Ok(text) = fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                if pid > 0 && !Path::new(&format!("/proc/{}", pid)).exists() {
                    return true;
                }
            }
        }
    }
    false
}

fn ensure_no_symlink_parent(root: &Path, abs: &Path) -> Result<()> {
    let Some(parent) = abs.parent() else {
        return Ok(());
    };
    let rel = parent
        .strip_prefix(root)
        .map_err(|_| anyhow!("target escapes workspace root"))?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(m) = fs::symlink_metadata(&cur) {
            if m.file_type().is_symlink() {
                bail!("refusing to traverse symlink directory {}", cur.display());
            }
        }
    }
    Ok(())
}

fn ensure_safe_parent(root: &Path, abs: &Path) -> Result<()> {
    let Some(parent) = abs.parent() else {
        return Ok(());
    };
    let rel = parent
        .strip_prefix(root)
        .map_err(|_| anyhow!("target escapes workspace root"))?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(m) = fs::symlink_metadata(&cur) {
            if m.file_type().is_symlink() {
                bail!(
                    "refusing to write through symlink directory {}",
                    cur.display()
                );
            }
            if !m.file_type().is_dir() {
                fs::remove_file(&cur)?;
                fs::create_dir(&cur)?;
            }
        } else {
            fs::create_dir(&cur)?;
        }
    }
    Ok(())
}

fn prune_empty_parents(root: &Path, start: Option<&Path>) {
    let mut cur = match start {
        Some(p) => p.to_path_buf(),
        None => return,
    };
    while cur != root && cur.starts_with(root) {
        match fs::remove_dir(&cur) {
            Ok(()) => match cur.parent() {
                Some(p) => cur = p.to_path_buf(),
                None => break,
            },
            Err(_) => break,
        }
    }
}

fn atomic_write(dest: &Path, data: &[u8]) -> Result<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("no parent for {}", dest.display()))?;
    fs::create_dir_all(parent)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".tmp-{}-{}", std::process::id(), seq));
    let res = (|| -> Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(&tmp, dest)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn atomic_write_with_mode(dest: &Path, data: &[u8], mode: u32) -> Result<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("no parent for {}", dest.display()))?;
    fs::create_dir_all(parent)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".tmp-{}-{}", std::process::id(), seq));
    let res = (|| -> Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let safe_mode = if mode == 0 { 0o644 } else { mode & 0o777 };
            f.set_permissions(fs::Permissions::from_mode(safe_mode))?;
        }
        f.sync_all()?;
        fs::rename(&tmp, dest)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

#[cfg(unix)]
fn create_symlink(target: &str, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link)?;
    Ok(())
}

#[cfg(not(unix))]
fn create_symlink(target: &str, link: &Path) -> Result<()> {
    fs::write(link, target.as_bytes())?;
    Ok(())
}

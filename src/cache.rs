use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::SystemTime;

use log::info;
use log::warn;
use normpath::PathExt;
use once_cell::sync::Lazy;
use serde::Deserialize;
use serde::Serialize;

pub(crate) const CACHE_FILE_NAME: &str = "search_cache.ron";
const CACHE_TMP_PREFIX: &str = "search_cache.ron.tmp.";
const CACHE_VERSION: u32 = 1;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static MEMORY_CACHE: Lazy<Mutex<HashMap<PathBuf, CachedDiskState>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
}

struct CachedDiskState {
    fingerprint: Option<FileFingerprint>,
    cache: SearchCache,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DirectoryIndex {
    /// Maps ASCII-lowercased file stem -> relative paths from the indexed search directory,
    /// preserving WalkDir traversal order so tie-breaking matches uncached scans.
    entries_by_stem: BTreeMap<String, Vec<PathBuf>>,
}

impl DirectoryIndex {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn insert(&mut self, full_path: &Path, search_dir: &Path) {
        let Some(stem) = full_path.file_stem() else {
            return;
        };
        let Ok(rel_path) = full_path.strip_prefix(search_dir) else {
            return;
        };
        let stem_key = stem.to_string_lossy().to_ascii_lowercase();
        self.entries_by_stem
            .entry(stem_key)
            .or_default()
            .push(rel_path.to_path_buf());
    }

    pub(crate) fn candidates(&self, search_dir: &Path, base_name_lower: &str) -> Vec<PathBuf> {
        self.entries_by_stem
            .get(base_name_lower)
            .map(|rel_paths| {
                rel_paths
                    .iter()
                    .map(|rel| {
                        if rel.as_os_str().is_empty() {
                            search_dir.to_path_buf()
                        } else {
                            search_dir.join(rel)
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn utf8_filtered(&self) -> Self {
        let mut entries_by_stem = BTreeMap::new();
        for (stem, paths) in &self.entries_by_stem {
            let valid: Vec<PathBuf> = paths
                .iter()
                .filter(|p| p.to_str().is_some())
                .cloned()
                .collect();
            if !valid.is_empty() {
                entries_by_stem.insert(stem.clone(), valid);
            }
        }
        Self { entries_by_stem }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SearchCache {
    version: u32,
    dirs: BTreeMap<PathBuf, DirectoryIndex>,
}

impl Default for SearchCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchCache {
    pub(crate) fn new() -> Self {
        Self {
            version: CACHE_VERSION,
            dirs: BTreeMap::new(),
        }
    }

    fn utf8_filtered(&self) -> Self {
        let mut dirs = BTreeMap::new();
        for (dir, index) in &self.dirs {
            if dir.to_str().is_some() {
                dirs.insert(dir.clone(), index.utf8_filtered());
            }
        }
        Self {
            version: self.version,
            dirs,
        }
    }
}

pub(crate) enum CacheLookup {
    DirNotCached,
    Candidates(Vec<PathBuf>),
}

pub(crate) fn default_cache_path() -> Option<PathBuf> {
    let dir = crate::doom_dir().ok()?;
    let dir = crate::util::absolute_path(&dir).unwrap_or(dir);
    let dir = dir
        .normalize()
        .map(|n| n.into_path_buf())
        .unwrap_or(dir);
    Some(dir.join(CACHE_FILE_NAME))
}

pub(crate) fn is_cache_artifact(path: &Path, cache_path: Option<&Path>) -> bool {
    let Some(cache_path) = cache_path else {
        return false;
    };
    if path == cache_path {
        return true;
    }
    if path.parent() == cache_path.parent() {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.starts_with(CACHE_TMP_PREFIX) {
                return true;
            }
        }
    }
    false
}

fn read_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(FileFingerprint {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

fn load_from_disk(path: &Path) -> SearchCache {
    let contents = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!(
                    "Failed to read search cache '{}', falling back to directory scan: {}",
                    path.display(),
                    e
                );
            }
            return SearchCache::new();
        }
    };

    match ron::from_str::<SearchCache>(&contents) {
        Ok(cache) if cache.version == CACHE_VERSION => cache,
        Ok(cache) => {
            info!(
                "Ignoring search cache '{}' with unsupported version {}",
                path.display(),
                cache.version
            );
            SearchCache::new()
        }
        Err(e) => {
            warn!(
                "Search cache '{}' is corrupted, ignoring and rebuilding: {}",
                path.display(),
                e
            );
            SearchCache::new()
        }
    }
}

fn ensure_loaded<'a>(
    map: &'a mut HashMap<PathBuf, CachedDiskState>,
    cache_path: &Path,
) -> &'a mut CachedDiskState {
    let disk_fp = read_fingerprint(cache_path);
    let needs_reload = match map.get(cache_path) {
        None => true,
        Some(state) => state.fingerprint != disk_fp,
    };

    if needs_reload {
        let cache = if disk_fp.is_some() {
            load_from_disk(cache_path)
        } else {
            SearchCache::new()
        };
        map.insert(
            cache_path.to_path_buf(),
            CachedDiskState {
                fingerprint: disk_fp,
                cache,
            },
        );
    }

    map.get_mut(cache_path).unwrap()
}

pub(crate) fn lookup_candidates(
    cache_path: Option<&Path>,
    search_dir: &Path,
    base_name_lower: &str,
) -> CacheLookup {
    let Some(cache_path) = cache_path else {
        return CacheLookup::DirNotCached;
    };

    let mut map = MEMORY_CACHE.lock().unwrap();
    let state = ensure_loaded(&mut map, cache_path);
    match state.cache.dirs.get(search_dir) {
        None => CacheLookup::DirNotCached,
        Some(dir_index) => {
            CacheLookup::Candidates(dir_index.candidates(search_dir, base_name_lower))
        }
    }
}

pub(crate) fn update_directories(
    cache_path: Option<&Path>,
    updates: Vec<(PathBuf, DirectoryIndex)>,
) {
    if updates.is_empty() {
        return;
    }
    let Some(cache_path) = cache_path else {
        return;
    };

    let serialized = {
        let mut map = MEMORY_CACHE.lock().unwrap();
        let state = ensure_loaded(&mut map, cache_path);
        for (dir, index) in updates {
            state.cache.dirs.insert(dir, index);
        }
        let persistable = state.cache.utf8_filtered();
        ron::to_string(&persistable)
    };

    let serialized = match serialized {
        Ok(s) => s,
        Err(e) => {
            warn!("Failed to serialize search cache: {}", e);
            return;
        }
    };

    if let Err(e) = write_cache_atomically(cache_path, &serialized) {
        warn!(
            "Failed to persist search cache to '{}': {}",
            cache_path.display(),
            e
        );
        return;
    }

    let new_fp = read_fingerprint(cache_path);
    let mut map = MEMORY_CACHE.lock().unwrap();
    if let Some(state) = map.get_mut(cache_path) {
        state.fingerprint = new_fp;
    }
}

fn write_cache_atomically(cache_path: &Path, contents: &str) -> std::io::Result<()> {
    let parent = cache_path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "cache path has no parent")
    })?;

    if !parent.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("cache directory '{}' does not exist", parent.display()),
        ));
    }

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!("{}{}.{}", CACHE_TMP_PREFIX, std::process::id(), seq));

    fs::write(&tmp_path, contents)?;
    match fs::rename(&tmp_path, cache_path) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            let _ = fs::remove_file(&tmp_path);
            fs::write(cache_path, contents).map_err(|_| rename_err)
        }
    }
}

#[cfg(test)]
pub(crate) fn clear_memory_cache_for(cache_path: &Path) {
    MEMORY_CACHE.lock().unwrap().remove(cache_path);
}

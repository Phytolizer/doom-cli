use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::Path;
use std::path::PathBuf;

use itertools::Itertools;
use log::info;
use log::trace;
use normpath::PathExt;
use walkdir::WalkDir;

use crate::cache;
use crate::cache::CacheLookup;
use crate::cache::DirectoryIndex;
use crate::error::Error;
use crate::score::score_entry;
use crate::util::absolute_path;
use crate::FileType;

pub(crate) fn search_files(list: &[String], ty: FileType) -> Result<Vec<PathBuf>, Error> {
    list.iter()
        .map(move |i| {
            search_file_in_dirs_by(PathBuf::from(i), ty.get_search_dirs()?, |p| {
                ["wad", "deh", "bex", "pk3", "pk7", "pke", "zip"].contains(
                    &p.extension()
                        .map(|ext| ext.to_string_lossy())
                        .unwrap_or(Cow::Borrowed(""))
                        .as_ref(),
                ) || p.is_dir()
            })
        })
        .map(|rr| rr.map(|r| r.into_iter().next().unwrap()))
        .collect()
}

pub(crate) fn search_file(name: impl AsRef<Path>, ty: FileType) -> Result<Vec<PathBuf>, Error> {
    search_file_in_dirs_by(name.as_ref().into(), ty.get_search_dirs()?, |_| true)
}

pub(crate) fn search_path_by(
    name: impl AsRef<Path>,
    ty: FileType,
    predicate: impl Fn(&Path) -> bool,
) -> Result<Vec<PathBuf>, Error> {
    search_file_in_dirs_by(name.as_ref().into(), ty.get_search_dirs()?, predicate)
}

pub(crate) fn search_file_in_dirs_by(
    name: PathBuf,
    search_dirs: Vec<PathBuf>,
    predicate: impl Fn(&Path) -> bool,
) -> Result<Vec<PathBuf>, Error> {
    let cache_path = cache::default_cache_path();
    search_file_in_dirs_with_cache(name, search_dirs, predicate, cache_path.as_deref())
}

struct BestMatch {
    path: PathBuf,
    score: usize,
    extension_matched: bool,
}

enum CandidateCheck {
    Matched(BestMatch),
    NoMatch,
    Stale,
}

fn normalize_search_dir(search_dir: &Path) -> Result<Option<PathBuf>, Error> {
    let abs = match absolute_path(search_dir) {
        Ok(path) => path,
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };

    if let Ok(normalized) = abs.normalize() {
        Ok(Some(normalized.into_path_buf()))
    } else {
        Ok(Some(abs))
    }
}

fn scan_directory(search_dir: &Path, cache_path: Option<&Path>) -> (DirectoryIndex, bool) {
    #[cfg(test)]
    test_metrics::record_walkdir_scan();

    let mut index = DirectoryIndex::new();
    let mut complete = true;

    for entry in WalkDir::new(search_dir).follow_links(true) {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                if let Some(io) = e.io_error() {
                    if io.kind() == std::io::ErrorKind::PermissionDenied
                        || io.kind() == std::io::ErrorKind::NotFound
                    {
                        continue;
                    }
                }
                info!("Stopping search due to an error: {}", e);
                complete = false;
                break;
            }
        };

        #[cfg(test)]
        test_metrics::record_walkdir_entry();

        if cache::is_cache_artifact(entry.path(), cache_path) {
            continue;
        }

        index.insert(entry.path(), search_dir);
    }

    (index, complete)
}

fn evaluate_candidates(
    candidates: &[PathBuf],
    base_name: &OsStr,
    extension: Option<&OsStr>,
    ancestors: &[PathBuf],
    predicate: &impl Fn(&Path) -> bool,
    verify_exists: bool,
) -> Result<CandidateCheck, Error> {
    let mut best: Option<BestMatch> = None;

    for path in candidates {
        if verify_exists && !path.exists() {
            return Ok(CandidateCheck::Stale);
        }

        if !predicate(path) {
            continue;
        }

        let entry_extension = path
            .extension()
            .map(|e| {
                e.to_str()
                    .ok_or_else(|| Error::NonUtf8Path(path.to_string_lossy().into_owned()))
            })
            .transpose()?
            .unwrap_or("");

        let entry_score = score_entry(path, base_name, extension, entry_extension, ancestors)?;
        let is_better = match &best {
            None => entry_score > 1,
            Some(current) => entry_score > current.score,
        };
        if is_better {
            let extension_matched = extension
                .map(|ext| ext.to_string_lossy().eq_ignore_ascii_case(entry_extension))
                .unwrap_or(true);
            best = Some(BestMatch {
                path: path.clone(),
                score: entry_score,
                extension_matched,
            });
        }
    }

    Ok(match best {
        Some(m) => CandidateCheck::Matched(m),
        None => CandidateCheck::NoMatch,
    })
}

fn log_and_return(path: PathBuf) -> Result<Vec<PathBuf>, Error> {
    let results = vec![path];
    trace!(
        "Results: [{}]",
        results
            .iter()
            .map(|r| r.to_string_lossy())
            .collect_vec()
            .join(", ")
    );
    Ok(results)
}

pub(crate) fn search_file_in_dirs_with_cache(
    name: PathBuf,
    search_dirs: Vec<PathBuf>,
    predicate: impl Fn(&Path) -> bool,
    cache_path: Option<&Path>,
) -> Result<Vec<PathBuf>, Error> {
    #[cfg(test)]
    test_metrics::record_search_call();

    search_file_in_dirs_inner(name, search_dirs, &predicate, cache_path)
}

fn search_file_in_dirs_inner(
    name: PathBuf,
    search_dirs: Vec<PathBuf>,
    predicate: &impl Fn(&Path) -> bool,
    cache_path: Option<&Path>,
) -> Result<Vec<PathBuf>, Error> {
    if name.is_absolute() {
        let mut parent = name.clone();
        parent.pop();
        return search_file_in_dirs_inner(
            PathBuf::from(
                name.file_stem()
                    .ok_or_else(|| Error::NoFileStem(name.to_string_lossy().into_owned()))?,
            ),
            vec![parent],
            predicate,
            cache_path,
        );
    }

    if search_dirs.is_empty() {
        return Err(Error::FileNotFound(name.to_string_lossy().into_owned()));
    }

    let base_name = name
        .file_stem()
        .ok_or_else(|| Error::NoFileStem(name.to_string_lossy().into_owned()))?;
    let base_name_lower = base_name.to_string_lossy().to_ascii_lowercase();
    let extension = name.extension();
    let ancestors = name
        .ancestors()
        .skip(1)
        .map(|p| p.to_path_buf())
        .collect_vec();

    let mut normalized_dirs = Vec::with_capacity(search_dirs.len());
    for dir in search_dirs {
        if let Some(norm) = normalize_search_dir(&dir)? {
            normalized_dirs.push(norm);
        }
    }

    let mut fresh = vec![false; normalized_dirs.len()];
    let mut dirty_updates: Vec<(PathBuf, DirectoryIndex)> = Vec::new();

    // Pass 1: consult cached directory indexes first; scan immediately if a directory is uncached
    // or if cached candidates are detected to be stale.
    for (idx, search_dir) in normalized_dirs.iter().enumerate() {
        info!(
            "Searching for '{}' in '{}'",
            name.to_string_lossy(),
            search_dir.to_string_lossy()
        );

        let needs_immediate_scan = match cache::lookup_candidates(cache_path, search_dir, &base_name_lower) {
            CacheLookup::DirNotCached => true,
            CacheLookup::Candidates(candidates) => {
                match evaluate_candidates(
                    &candidates,
                    base_name,
                    extension,
                    &ancestors,
                    predicate,
                    true,
                )? {
                    CandidateCheck::Matched(best) if best.extension_matched => {
                        trace!(
                            "Cache hit for '{}' in '{}'",
                            name.to_string_lossy(),
                            search_dir.to_string_lossy()
                        );
                        cache::update_directories(cache_path, dirty_updates);
                        return log_and_return(best.path);
                    }
                    CandidateCheck::Matched(_) => {
                        // Explicit extension requested but only a different-extension match was
                        // cached; refresh this directory so a newly added exact match isn't missed.
                        true
                    }
                    CandidateCheck::Stale => {
                        info!(
                            "Cached entry stale in '{}', rescanning directory",
                            search_dir.to_string_lossy()
                        );
                        true
                    }
                    CandidateCheck::NoMatch => false,
                }
            }
        };

        if needs_immediate_scan {
            let (index, complete) = scan_directory(search_dir, cache_path);
            fresh[idx] = true;
            let candidates = index.candidates(search_dir, &base_name_lower);
            if complete {
                dirty_updates.push((search_dir.clone(), index));
            }
            if let CandidateCheck::Matched(best) = evaluate_candidates(
                &candidates,
                base_name,
                extension,
                &ancestors,
                predicate,
                false,
            )? {
                cache::update_directories(cache_path, dirty_updates);
                return log_and_return(best.path);
            }
        }
    }

    // Pass 2: cache miss across all directories; refresh any directories that haven't been
    // rescanned yet so newly added files are discovered and cached.
    for (idx, search_dir) in normalized_dirs.iter().enumerate() {
        if fresh[idx] {
            continue;
        }
        info!(
            "Cache miss for '{}'; rescanning '{}'",
            name.to_string_lossy(),
            search_dir.to_string_lossy()
        );
        let (index, complete) = scan_directory(search_dir, cache_path);
        let candidates = index.candidates(search_dir, &base_name_lower);
        if complete {
            dirty_updates.push((search_dir.clone(), index));
        }
        if let CandidateCheck::Matched(best) = evaluate_candidates(
            &candidates,
            base_name,
            extension,
            &ancestors,
            predicate,
            false,
        )? {
            cache::update_directories(cache_path, dirty_updates);
            return log_and_return(best.path);
        }
    }

    cache::update_directories(cache_path, dirty_updates);
    Err(Error::FileNotFound(name.to_string_lossy().into_owned()))
}

#[cfg(test)]
pub(crate) mod test_metrics {
    use std::cell::Cell;

    thread_local! {
        static WALKDIR_SCANS: Cell<usize> = const { Cell::new(0) };
        static WALKDIR_ENTRIES: Cell<usize> = const { Cell::new(0) };
        static SEARCH_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn record_walkdir_scan() {
        WALKDIR_SCANS.with(|c| c.set(c.get() + 1));
    }

    pub(crate) fn record_walkdir_entry() {
        WALKDIR_ENTRIES.with(|c| c.set(c.get() + 1));
    }

    pub(crate) fn record_search_call() {
        SEARCH_CALLS.with(|c| c.set(c.get() + 1));
    }

    pub(crate) fn walkdir_scans() -> usize {
        WALKDIR_SCANS.with(Cell::get)
    }

    pub(crate) fn walkdir_entries() -> usize {
        WALKDIR_ENTRIES.with(Cell::get)
    }

    pub(crate) fn search_calls() -> usize {
        SEARCH_CALLS.with(Cell::get)
    }

    pub(crate) fn reset() {
        WALKDIR_SCANS.with(|c| c.set(0));
        WALKDIR_ENTRIES.with(|c| c.set(0));
        SEARCH_CALLS.with(|c| c.set(0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pwads::parse_arg_pwads;
    use crate::pwads::Pwads;
    use std::fs;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;
    use std::time::Instant;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    static CUSTOM_DOOM_DIR_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "playdoom_test_{}_{}_{}",
                prefix,
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn cache_path(&self) -> PathBuf {
            self.path.join(cache::CACHE_FILE_NAME)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct CustomDoomDirGuard {
        prev: Option<PathBuf>,
    }

    impl CustomDoomDirGuard {
        fn set(dir: PathBuf) -> Self {
            let mut guard = crate::CUSTOM_DOOM_DIR.lock().unwrap();
            let prev = guard.clone();
            *guard = Some(dir);
            Self { prev }
        }
    }

    impl Drop for CustomDoomDirGuard {
        fn drop(&mut self) {
            *crate::CUSTOM_DOOM_DIR.lock().unwrap() = self.prev.take();
        }
    }

    fn populate_large_tree(root: &Path) {
        for dir_idx in 0..120 {
            let sub = root
                .join(format!("pack_{:03}", dir_idx / 10))
                .join(format!("mod_{:03}", dir_idx));
            fs::create_dir_all(&sub).unwrap();
            for file_idx in 0..25 {
                fs::write(
                    sub.join(format!("asset_{:03}_{:02}.txt", dir_idx, file_idx)),
                    b"x",
                )
                .unwrap();
            }
        }
        let iwad_dir = root.join("iwad");
        let pwad_dir = root.join("pwad").join("megawads");
        let demo_dir = root.join("demo");
        fs::create_dir_all(&iwad_dir).unwrap();
        fs::create_dir_all(&pwad_dir).unwrap();
        fs::create_dir_all(&demo_dir).unwrap();

        fs::write(iwad_dir.join("DOOM2.WAD"), b"iwad").unwrap();
        fs::write(pwad_dir.join("sunder.wad"), b"pwad").unwrap();
        fs::write(pwad_dir.join("eviternity.wad"), b"pwad").unwrap();
        fs::write(pwad_dir.join("brutal.pk3"), b"pk3").unwrap();
        fs::write(pwad_dir.join("valiant.deh"), b"deh").unwrap();
        fs::write(demo_dir.join("uvmax.lmp"), b"lmp").unwrap();
    }

    fn uncached_reference_search(
        name: &Path,
        search_dirs: &[PathBuf],
        predicate: impl Fn(&Path) -> bool,
    ) -> Result<Vec<PathBuf>, Error> {
        search_file_in_dirs_with_cache(name.to_path_buf(), search_dirs.to_vec(), predicate, None)
    }

    #[test]
    fn cold_start_builds_cache_and_hot_hits_skip_walkdir() {
        let dir = TempDir::new("cold_and_hot");
        populate_large_tree(dir.path());
        let cache_path = dir.cache_path();

        assert!(!cache_path.exists());

        // Cold search builds the cache with a single WalkDir scan
        test_metrics::reset();
        let res = search_file_in_dirs_with_cache(
            PathBuf::from("DOOM2.WAD"),
            vec![dir.path().to_path_buf()],
            |_| true,
            Some(&cache_path),
        )
        .unwrap();
        assert_eq!(res, vec![dir.path().join("iwad").join("DOOM2.WAD")]);
        assert_eq!(test_metrics::walkdir_scans(), 1);
        assert!(cache_path.exists());

        // Hot hit in same process skips WalkDir completely
        test_metrics::reset();
        let res2 = search_file_in_dirs_with_cache(
            PathBuf::from("sunder.wad"),
            vec![dir.path().to_path_buf()],
            |_| true,
            Some(&cache_path),
        )
        .unwrap();
        assert_eq!(
            res2,
            vec![dir.path().join("pwad").join("megawads").join("sunder.wad")]
        );
        assert_eq!(test_metrics::walkdir_scans(), 0);

        // Simulated new process (clear in-memory cache) loads RON from disk and still skips WalkDir
        cache::clear_memory_cache_for(&cache_path);
        test_metrics::reset();
        let res3 = search_file_in_dirs_with_cache(
            PathBuf::from("brutal.pk3"),
            vec![dir.path().to_path_buf()],
            |_| true,
            Some(&cache_path),
        )
        .unwrap();
        assert_eq!(
            res3,
            vec![dir.path().join("pwad").join("megawads").join("brutal.pk3")]
        );
        assert_eq!(test_metrics::walkdir_scans(), 0);
    }

    #[test]
    fn cached_results_match_uncached_fuzzy_scoring_equivalently() {
        let dir = TempDir::new("scoring_equiv");
        let cache_path = dir.cache_path();

        fs::create_dir_all(dir.path().join("iwad")).unwrap();
        fs::create_dir_all(dir.path().join("other")).unwrap();
        fs::create_dir_all(dir.path().join("doom2")).unwrap(); // directory with same stem
        fs::write(dir.path().join("other").join("doom2.txt"), b"txt").unwrap();
        fs::write(dir.path().join("other").join("doom2.wad"), b"lower").unwrap();
        fs::write(dir.path().join("iwad").join("DOOM2.WAD"), b"upper").unwrap();
        fs::write(dir.path().join("other").join("my.mod.wad"), b"dots").unwrap();
        fs::write(dir.path().join("other").join("valiant.deh"), b"deh").unwrap();

        let search_dirs = vec![dir.path().to_path_buf()];

        // Prime cache
        let _ = search_file_in_dirs_with_cache(
            PathBuf::from("DOOM2.WAD"),
            search_dirs.clone(),
            |_| true,
            Some(&cache_path),
        )
        .unwrap();

        let cases = [
            "DOOM2.WAD",
            "doom2.wad",
            "doom2",
            "DOOM2",
            "iwad/DOOM2.WAD",
            "iwad/doom2",
            "my.mod.wad",
            "valiant",
        ];

        for query in cases {
            let expected = uncached_reference_search(Path::new(query), &search_dirs, |_| true)
                .unwrap();

            test_metrics::reset();
            let cached = search_file_in_dirs_with_cache(
                PathBuf::from(query),
                search_dirs.clone(),
                |_| true,
                Some(&cache_path),
            )
            .unwrap();
            assert_eq!(
                cached, expected,
                "cached result mismatch for query '{}'",
                query
            );
            assert_eq!(
                test_metrics::walkdir_scans(),
                0,
                "expected 0 walkdir scans for cached query '{}'",
                query
            );
        }

        // Predicate filtering should match uncached behavior identically
        let wad_only = |p: &Path| {
            p.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("wad"))
                .unwrap_or(false)
        };
        let expected_pred =
            uncached_reference_search(Path::new("doom2.txt"), &search_dirs, wad_only).unwrap();
        let cached_pred = search_file_in_dirs_with_cache(
            PathBuf::from("doom2.txt"),
            search_dirs,
            wad_only,
            Some(&cache_path),
        )
        .unwrap();
        assert_eq!(cached_pred, expected_pred);
    }

    #[test]
    fn deleted_file_invalidates_cache_and_rebuilds() {
        let dir = TempDir::new("deleted_invalidation");
        let cache_path = dir.cache_path();

        let primary = dir.path().join("iwad").join("DOOM2.WAD");
        let backup = dir.path().join("backup").join("doom2.wad");
        fs::create_dir_all(primary.parent().unwrap()).unwrap();
        fs::create_dir_all(backup.parent().unwrap()).unwrap();
        fs::write(&primary, b"primary").unwrap();
        fs::write(&backup, b"backup").unwrap();

        let search_dirs = vec![dir.path().to_path_buf()];

        // Build cache -> prefers exact case DOOM2.WAD
        let first = search_file_in_dirs_with_cache(
            PathBuf::from("DOOM2.WAD"),
            search_dirs.clone(),
            |_| true,
            Some(&cache_path),
        )
        .unwrap();
        assert_eq!(first, vec![primary.clone()]);

        // Delete primary -> cache detects missing path, rescans, falls back to backup
        fs::remove_file(&primary).unwrap();
        test_metrics::reset();
        let second = search_file_in_dirs_with_cache(
            PathBuf::from("DOOM2.WAD"),
            search_dirs.clone(),
            |_| true,
            Some(&cache_path),
        )
        .unwrap();
        assert_eq!(second, vec![backup.clone()]);
        assert_eq!(test_metrics::walkdir_scans(), 1);

        // Subsequent query hits the rebuilt cache without rescanning
        test_metrics::reset();
        let third = search_file_in_dirs_with_cache(
            PathBuf::from("DOOM2.WAD"),
            search_dirs.clone(),
            |_| true,
            Some(&cache_path),
        )
        .unwrap();
        assert_eq!(third, vec![backup.clone()]);
        assert_eq!(test_metrics::walkdir_scans(), 0);

        // Delete backup too -> cache invalidates, rescans, returns FileNotFound
        fs::remove_file(&backup).unwrap();
        test_metrics::reset();
        let err = search_file_in_dirs_with_cache(
            PathBuf::from("DOOM2.WAD"),
            search_dirs,
            |_| true,
            Some(&cache_path),
        )
        .unwrap_err();
        assert!(matches!(err, Error::FileNotFound(_)));
        assert_eq!(test_metrics::walkdir_scans(), 1);
    }

    #[test]
    fn newly_added_file_triggers_miss_refresh_and_caches_it() {
        let dir = TempDir::new("new_file_refresh");
        let cache_path = dir.cache_path();

        let existing = dir.path().join("doom2.wad");
        fs::write(&existing, b"iwad").unwrap();

        let search_dirs = vec![dir.path().to_path_buf()];

        // Prime cache
        let _ = search_file_in_dirs_with_cache(
            PathBuf::from("doom2.wad"),
            search_dirs.clone(),
            |_| true,
            Some(&cache_path),
        )
        .unwrap();

        // Add a brand new PWAD after cache was created
        let added = dir.path().join("pwad").join("sunlust.wad");
        fs::create_dir_all(added.parent().unwrap()).unwrap();
        fs::write(&added, b"pwad").unwrap();

        // Cache miss triggers 1 rescan and finds the new file
        test_metrics::reset();
        let found = search_file_in_dirs_with_cache(
            PathBuf::from("sunlust.wad"),
            search_dirs.clone(),
            |_| true,
            Some(&cache_path),
        )
        .unwrap();
        assert_eq!(found, vec![added.clone()]);
        assert_eq!(test_metrics::walkdir_scans(), 1);

        // Next lookup (even after clearing in-memory cache) hits disk cache with 0 scans
        cache::clear_memory_cache_for(&cache_path);
        test_metrics::reset();
        let found_again = search_file_in_dirs_with_cache(
            PathBuf::from("sunlust.wad"),
            search_dirs,
            |_| true,
            Some(&cache_path),
        )
        .unwrap();
        assert_eq!(found_again, vec![added]);
        assert_eq!(test_metrics::walkdir_scans(), 0);
    }

    #[test]
    fn corrupted_cache_and_unwritable_cache_degrade_gracefully() {
        let dir = TempDir::new("corrupt_and_unwritable");
        let wad = dir.path().join("plutonia.wad");
        fs::write(&wad, b"iwad").unwrap();
        let search_dirs = vec![dir.path().to_path_buf()];

        // 1) Corrupted RON file -> silently falls back to scan and overwrites with valid cache
        let corrupt_cache = dir.cache_path();
        fs::write(&corrupt_cache, "{{{ not valid ron !!!").unwrap();

        test_metrics::reset();
        let found = search_file_in_dirs_with_cache(
            PathBuf::from("plutonia.wad"),
            search_dirs.clone(),
            |_| true,
            Some(&corrupt_cache),
        )
        .unwrap();
        assert_eq!(found, vec![wad.clone()]);
        assert_eq!(test_metrics::walkdir_scans(), 1);

        // Rebuilt cache file is now valid and serves subsequent queries from disk
        cache::clear_memory_cache_for(&corrupt_cache);
        test_metrics::reset();
        let found_cached = search_file_in_dirs_with_cache(
            PathBuf::from("plutonia.wad"),
            search_dirs.clone(),
            |_| true,
            Some(&corrupt_cache),
        )
        .unwrap();
        assert_eq!(found_cached, vec![wad.clone()]);
        assert_eq!(test_metrics::walkdir_scans(), 0);

        // 2) Unsupported cache version -> ignored and rebuilt gracefully
        fs::write(&corrupt_cache, "(version: 999, dirs: {})").unwrap();
        cache::clear_memory_cache_for(&corrupt_cache);
        test_metrics::reset();
        let found_ver = search_file_in_dirs_with_cache(
            PathBuf::from("plutonia.wad"),
            search_dirs.clone(),
            |_| true,
            Some(&corrupt_cache),
        )
        .unwrap();
        assert_eq!(found_ver, vec![wad.clone()]);
        assert_eq!(test_metrics::walkdir_scans(), 1);

        // 3) Unwritable cache path (parent directory does not exist) -> still returns result without error
        let unwritable_cache = dir
            .path()
            .join("nonexistent_parent_dir")
            .join("search_cache.ron");
        let found_unwritable = search_file_in_dirs_with_cache(
            PathBuf::from("plutonia.wad"),
            search_dirs.clone(),
            |_| true,
            Some(&unwritable_cache),
        )
        .unwrap();
        assert_eq!(found_unwritable, vec![wad.clone()]);
        assert!(!unwritable_cache.exists());

        // 4) Cache path points to an existing directory -> cannot write, degrades silently
        let dir_as_cache = dir.path().join("cache_is_a_dir");
        fs::create_dir_all(&dir_as_cache).unwrap();
        let found_dir_cache = search_file_in_dirs_with_cache(
            PathBuf::from("plutonia.wad"),
            search_dirs,
            |_| true,
            Some(&dir_as_cache),
        )
        .unwrap();
        assert_eq!(found_dir_cache, vec![wad]);
    }

    #[test]
    fn search_directory_changes_are_isolated() {
        let dir_a = TempDir::new("dir_a");
        let dir_b = TempDir::new("dir_b");
        let shared_cache = dir_a.cache_path();

        let wad_a = dir_a.path().join("common.wad");
        let wad_b = dir_b.path().join("common.wad");
        let only_b = dir_b.path().join("exclusive.wad");
        fs::write(&wad_a, b"a").unwrap();
        fs::write(&wad_b, b"b").unwrap();
        fs::write(&only_b, b"only_b").unwrap();

        // Search in [dir_a]
        let res_a = search_file_in_dirs_with_cache(
            PathBuf::from("common.wad"),
            vec![dir_a.path().to_path_buf()],
            |_| true,
            Some(&shared_cache),
        )
        .unwrap();
        assert_eq!(res_a, vec![wad_a.clone()]);

        // Switch search_dirs to [dir_b] while using the same cache file: must not return dir_a's file!
        let res_b = search_file_in_dirs_with_cache(
            PathBuf::from("common.wad"),
            vec![dir_b.path().to_path_buf()],
            |_| true,
            Some(&shared_cache),
        )
        .unwrap();
        assert_eq!(res_b, vec![wad_b.clone()]);

        // Order sensitivity: [dir_b, dir_a] returns wad_b, [dir_a, dir_b] returns wad_a, both with 0 scans
        test_metrics::reset();
        let res_ba = search_file_in_dirs_with_cache(
            PathBuf::from("common.wad"),
            vec![dir_b.path().to_path_buf(), dir_a.path().to_path_buf()],
            |_| true,
            Some(&shared_cache),
        )
        .unwrap();
        assert_eq!(res_ba, vec![wad_b]);

        let res_ab = search_file_in_dirs_with_cache(
            PathBuf::from("common.wad"),
            vec![dir_a.path().to_path_buf(), dir_b.path().to_path_buf()],
            |_| true,
            Some(&shared_cache),
        )
        .unwrap();
        assert_eq!(res_ab, vec![wad_a]);

        // Multi-dir cache hit in second dir does not rescan first dir
        let res_second = search_file_in_dirs_with_cache(
            PathBuf::from("exclusive.wad"),
            vec![dir_a.path().to_path_buf(), dir_b.path().to_path_buf()],
            |_| true,
            Some(&shared_cache),
        )
        .unwrap();
        assert_eq!(res_second, vec![only_b]);
        assert_eq!(test_metrics::walkdir_scans(), 0);
    }

    #[test]
    fn parse_arg_pwads_searches_each_pwad_once_and_reuses_cache() {
        let _lock = CUSTOM_DOOM_DIR_TEST_LOCK.lock().unwrap();
        let dir = TempDir::new("pwads_no_dup");
        populate_large_tree(dir.path());
        let _guard = CustomDoomDirGuard::set(dir.path().to_path_buf());

        test_metrics::reset();
        let mut viddump_folder_name = vec![];
        let mut pwads = Pwads::new();
        let arg_pwads = vec![
            PathBuf::from("sunder.wad"),
            PathBuf::from("brutal.pk3"),
            PathBuf::from("valiant.deh"),
        ];
        parse_arg_pwads(&arg_pwads, &mut viddump_folder_name, &mut pwads).unwrap();

        assert_eq!(
            test_metrics::search_calls(),
            3,
            "each of the 3 PWADs must be searched only once"
        );
        assert_eq!(
            test_metrics::walkdir_scans(),
            1,
            "first PWAD scans doom_dir once; remaining 2 PWADs hit cache"
        );
        assert_eq!(pwads.wads().len(), 2);
        assert_eq!(pwads.dehs().len(), 1);
        assert_eq!(viddump_folder_name, vec!["sunder", "brutal", "valiant"]);
        assert!(dir.cache_path().exists());
    }

    #[test]
    fn benchmark_after_fix_search_and_pwads() {
        let _lock = CUSTOM_DOOM_DIR_TEST_LOCK.lock().unwrap();
        let dir = TempDir::new("bench_after");
        populate_large_tree(dir.path());
        let cache_path = dir.cache_path();

        let queries = [
            "DOOM2.WAD",
            "sunder.wad",
            "eviternity",
            "brutal.pk3",
            "valiant.deh",
        ];

        // 1) Round 1 (cold start on query 1, cached on queries 2..5)
        test_metrics::reset();
        let cold_start = Instant::now();
        for q in &queries {
            let res = search_file_in_dirs_with_cache(
                PathBuf::from(q),
                vec![dir.path().to_path_buf()],
                |_| true,
                Some(&cache_path),
            )
            .unwrap();
            assert_eq!(res.len(), 1);
        }
        let cold_elapsed = cold_start.elapsed();
        let cold_scans = test_metrics::walkdir_scans();
        let cold_entries = test_metrics::walkdir_entries();

        // 2) 20 repeated hot queries (in-memory cache warm)
        test_metrics::reset();
        let hot_start = Instant::now();
        for _ in 0..4 {
            for q in &queries {
                let res = search_file_in_dirs_with_cache(
                    PathBuf::from(q),
                    vec![dir.path().to_path_buf()],
                    |_| true,
                    Some(&cache_path),
                )
                .unwrap();
                assert_eq!(res.len(), 1);
            }
        }
        let hot_elapsed = hot_start.elapsed();
        let hot_scans = test_metrics::walkdir_scans();
        let hot_entries = test_metrics::walkdir_entries();

        // 3) 20 repeated queries simulating a fresh process (cold disk-cache read on first, then warm)
        cache::clear_memory_cache_for(&cache_path);
        test_metrics::reset();
        let disk_start = Instant::now();
        for _ in 0..4 {
            for q in &queries {
                let res = search_file_in_dirs_with_cache(
                    PathBuf::from(q),
                    vec![dir.path().to_path_buf()],
                    |_| true,
                    Some(&cache_path),
                )
                .unwrap();
                assert_eq!(res.len(), 1);
            }
        }
        let disk_elapsed = disk_start.elapsed();
        let disk_scans = test_metrics::walkdir_scans();

        // 4) parse_arg_pwads (3 pwads) on fresh process with warm disk cache
        let _guard = CustomDoomDirGuard::set(dir.path().to_path_buf());
        if let Some(default_cache) = cache::default_cache_path() {
            cache::clear_memory_cache_for(&default_cache);
        }
        test_metrics::reset();
        let pwad_start = Instant::now();
        let mut viddump_folder_name = vec![];
        let mut pwads = Pwads::new();
        let arg_pwads = vec![
            PathBuf::from("sunder.wad"),
            PathBuf::from("brutal.pk3"),
            PathBuf::from("valiant.deh"),
        ];
        parse_arg_pwads(&arg_pwads, &mut viddump_folder_name, &mut pwads).unwrap();
        let pwad_elapsed = pwad_start.elapsed();
        let pwad_search_calls = test_metrics::search_calls();
        let pwad_scans = test_metrics::walkdir_scans();
        let pwad_entries = test_metrics::walkdir_entries();

        println!(
            "[AFTER] 5 queries (round 1 cold->warm): {:?} (avg {:?}/query), walkdir_scans={}, entries_visited={}",
            cold_elapsed,
            cold_elapsed / 5,
            cold_scans,
            cold_entries
        );
        println!(
            "[AFTER] 20 repeated queries (in-memory warm): {:?} (avg {:?}/query), walkdir_scans={}, entries_visited={}",
            hot_elapsed,
            hot_elapsed / 20,
            hot_scans,
            hot_entries
        );
        println!(
            "[AFTER] 20 repeated queries (fresh process disk cache): {:?} (avg {:?}/query), walkdir_scans={}",
            disk_elapsed,
            disk_elapsed / 20,
            disk_scans
        );
        println!(
            "[AFTER] parse_arg_pwads (3 pwads, fresh process disk cache): {:?}, search_calls={}, walkdir_scans={}, entries_visited={}, wads={}, dehs={}, viddump={:?}",
            pwad_elapsed,
            pwad_search_calls,
            pwad_scans,
            pwad_entries,
            pwads.wads().len(),
            pwads.dehs().len(),
            viddump_folder_name
        );

        assert_eq!(cold_scans, 1);
        assert_eq!(hot_scans, 0);
        assert_eq!(disk_scans, 0);
        assert_eq!(pwad_search_calls, 3);
        assert_eq!(pwad_scans, 0);
    }

    #[test]
    fn switching_doom_dir_and_search_files_use_isolated_caches() {
        let _lock = CUSTOM_DOOM_DIR_TEST_LOCK.lock().unwrap();
        let dir1 = TempDir::new("doom_dir_1");
        let dir2 = TempDir::new("doom_dir_2");

        let wad1 = dir1.path().join("mod.wad");
        let wad2 = dir2.path().join("mod.wad");
        let extra2 = dir2.path().join("extra.pk3");
        fs::write(&wad1, b"1").unwrap();
        fs::write(&wad2, b"2").unwrap();
        fs::write(&extra2, b"e2").unwrap();

        {
            let _guard = CustomDoomDirGuard::set(dir1.path().to_path_buf());
            let found = search_files(&["mod.wad".to_string()], FileType::Pwad).unwrap();
            assert_eq!(found, vec![wad1]);
            assert!(dir1.cache_path().exists());
        }

        {
            let _guard = CustomDoomDirGuard::set(dir2.path().to_path_buf());
            let found = search_files(
                &["mod.wad".to_string(), "extra.pk3".to_string()],
                FileType::Pwad,
            )
            .unwrap();
            assert_eq!(found, vec![wad2, extra2]);
            assert!(dir2.cache_path().exists());
        }
    }

    #[test]
    fn moving_file_between_dirs_and_adding_exact_extension_refreshes_cache() {
        let dir_a = TempDir::new("move_a");
        let dir_b = TempDir::new("move_b");
        let shared_cache = dir_a.cache_path();

        // 1) File starts in dir_b, then moves to dir_a
        let in_b = dir_b.path().join("relocated.wad");
        let in_a = dir_a.path().join("relocated.wad");
        fs::write(&in_b, b"wad").unwrap();

        let search_dirs = vec![dir_a.path().to_path_buf(), dir_b.path().to_path_buf()];
        let first = search_file_in_dirs_with_cache(
            PathBuf::from("relocated.wad"),
            search_dirs.clone(),
            |_| true,
            Some(&shared_cache),
        )
        .unwrap();
        assert_eq!(first, vec![in_b.clone()]);

        fs::rename(&in_b, &in_a).unwrap();
        let moved = search_file_in_dirs_with_cache(
            PathBuf::from("relocated.wad"),
            search_dirs.clone(),
            |_| true,
            Some(&shared_cache),
        )
        .unwrap();
        assert_eq!(moved, vec![in_a]);

        // 2) Originally only foo.txt exists; later foo.wad is added; querying foo.wad discovers foo.wad
        let txt = dir_a.path().join("foo.txt");
        let wad = dir_a.path().join("foo.wad");
        fs::write(&txt, b"txt").unwrap();

        let res_txt = search_file_in_dirs_with_cache(
            PathBuf::from("foo.wad"),
            vec![dir_a.path().to_path_buf()],
            |_| true,
            Some(&shared_cache),
        )
        .unwrap();
        assert_eq!(res_txt, vec![txt]);

        fs::write(&wad, b"wad").unwrap();
        let res_wad = search_file_in_dirs_with_cache(
            PathBuf::from("foo.wad"),
            vec![dir_a.path().to_path_buf()],
            |_| true,
            Some(&shared_cache),
        )
        .unwrap();
        assert_eq!(res_wad, vec![wad]);
    }

    #[test]
    fn absolute_path_query_and_cache_file_exclusion() {
        let dir = TempDir::new("abs_and_excl");
        let cache_path = dir.cache_path();
        let target = dir.path().join("sub").join("special.wad");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"wad").unwrap();

        // Absolute path search works and populates cache
        let found = search_file_in_dirs_with_cache(
            target.clone(),
            vec![dir.path().to_path_buf()],
            |_| true,
            Some(&cache_path),
        )
        .unwrap();
        assert_eq!(found, vec![target]);
        assert!(cache_path.exists());

        // Cache file itself must never be indexed or returned as a search hit
        let err = search_file_in_dirs_with_cache(
            PathBuf::from("search_cache.ron"),
            vec![dir.path().to_path_buf()],
            |_| true,
            Some(&cache_path),
        )
        .unwrap_err();
        assert!(matches!(err, Error::FileNotFound(_)));
    }
}

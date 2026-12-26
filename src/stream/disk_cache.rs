//! Persistent on-disk segment cache for YouTube VOD streams.
//!
//! Segments are stored under `%LOCALAPPDATA%\Laterna\media-cache\<video_id>\<seg_key>`
//! and retained until the user clears them or removes the video from Watch History.

use std::collections::HashMap;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use parking_lot::Mutex;

type RangesMap = HashMap<String, Vec<(f64, f64)>>;

static RANGES_CACHE: Mutex<Option<RangesMap>> = Mutex::new(None);
/// Serializes `ranges.json` persistence and cache clears to prevent lost updates / clear races.
static RANGES_IO_LOCK: Mutex<()> = Mutex::new(());
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static WRITE_COUNT: AtomicU64 = AtomicU64::new(0);
static WRITE_BYTES: AtomicU64 = AtomicU64::new(0);
static TMP_SWEPT: AtomicBool = AtomicBool::new(false);
/// When each video's [`LAST_USED_FILE`] was last touched by this process.
static LAST_TOUCHED: Mutex<Option<HashMap<String, std::time::Instant>>> = Mutex::new(None);

/// Touched whenever a video's segments are read back. A folder's own modification time changes
/// only when files are added or removed, so without it a video that is watched again from the
/// cache would look old and be evicted first.
const LAST_USED_FILE: &str = "last-used";
/// How often a video's [`LAST_USED_FILE`] is touched at most.
const TOUCH_INTERVAL: Duration = Duration::from_secs(60);

/// Maximum persistent on-disk media cache size (2 GiB) before LRU eviction.
const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Check cache budget every N segment writes.
const EVICT_CHECK_INTERVAL: u64 = 64;

const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
}

fn replace_file_atomic(src: &Path, dst: &Path) -> std::io::Result<()> {
    let src_w: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    for attempt in 0..4 {
        // SAFETY: Both pointers are valid null-terminated UTF-16 strings living for the call.
        let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), MOVEFILE_REPLACE_EXISTING) };
        if ok != 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        // Retry briefly on ERROR_SHARING_VIOLATION (32) or ERROR_ACCESS_DENIED (5).
        if matches!(err.raw_os_error(), Some(5 | 32)) && attempt < 3 {
            std::thread::sleep(Duration::from_millis(10 * (attempt + 1)));
            continue;
        }
        return Err(err);
    }
    Err(std::io::Error::last_os_error())
}

fn is_reserved_windows_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn is_valid_video_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && !is_reserved_windows_name(id)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_seg_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && !key.contains("..")
        && !key.starts_with('.')
        && !is_reserved_windows_name(key)
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// Root directory for persistent media segments: `%LOCALAPPDATA%\Laterna\media-cache`.
pub fn cache_root() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|base| PathBuf::from(base).join("Laterna").join("media-cache"))
}

fn video_dir_in(root: &Path, video_id: &str) -> Option<PathBuf> {
    is_valid_video_id(video_id).then(|| root.join(video_id))
}

fn segment_path_in(root: &Path, video_id: &str, seg_key: &str) -> Option<PathBuf> {
    if !is_valid_seg_key(seg_key) {
        return None;
    }
    Some(video_dir_in(root, video_id)?.join(seg_key))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp = path.with_file_name(format!(".tmp.{pid}.{seq}"));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        if path.file_name().is_some_and(|n| n == "ranges.json") {
            f.sync_data()?;
        }
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = replace_file_atomic(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Removes orphaned `.tmp.*` files left behind by previous crashes. Those of this process may be
/// being written right now, so they stay.
fn sweep_stale_tmp_in(root: &Path) {
    let own = format!(".tmp.{}.", std::process::id());
    let stale = |name: &std::ffi::OsStr| {
        let name = name.to_string_lossy();
        name.starts_with(".tmp.") && !name.starts_with(&own)
    };
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Ok(sub) = fs::read_dir(&path) {
                for f in sub.flatten() {
                    if stale(&f.file_name()) {
                        let _ = fs::remove_file(f.path());
                    }
                }
            }
        } else if stale(&entry.file_name()) {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Evicts oldest video cache directories (excluding `keep_video_id`) until total size <= `max_bytes`.
fn evict_if_over_budget(root: &Path, keep_video_id: &str, max_bytes: u64) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<(String, PathBuf, SystemTime, u64)> = Vec::new();
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let size = dir_size(&path);
        total = total.saturating_add(size);
        let modified = |p: &Path| {
            fs::metadata(p)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH)
        };
        let mtime = modified(&path).max(modified(&path.join(LAST_USED_FILE)));
        dirs.push((name, path, mtime, size));
    }
    if total <= max_bytes {
        return;
    }
    // Evict oldest directories first, never evicting the active video.
    dirs.sort_by_key(|(_, _, mtime, _)| *mtime);
    for (name, path, _, size) in dirs {
        if total <= max_bytes {
            break;
        }
        if name == keep_video_id {
            continue;
        }
        let _io_guard = RANGES_IO_LOCK.lock();
        let _ = fs::remove_dir_all(&path);
        if let Some(map) = RANGES_CACHE.lock().as_mut() {
            map.remove(&name);
        }
        if let Some(touched) = LAST_TOUCHED.lock().as_mut() {
            touched.remove(&name);
        }
        total = total.saturating_sub(size);
    }
}

pub fn read_segment(video_id: &str, seg_key: &str) -> Option<Vec<u8>> {
    let root = cache_root()?;
    read_segment_in(&root, video_id, seg_key)
}

fn read_segment_in(root: &Path, video_id: &str, seg_key: &str) -> Option<Vec<u8>> {
    let path = segment_path_in(root, video_id, seg_key)?;
    let bytes = fs::read(path).ok().filter(|b| !b.is_empty())?;
    touch_last_used(root, video_id);
    Some(bytes)
}

/// Marks `video_id` as just used, for eviction, at most once per [`TOUCH_INTERVAL`].
fn touch_last_used(root: &Path, video_id: &str) {
    {
        let mut guard = LAST_TOUCHED.lock();
        let map = guard.get_or_insert_with(HashMap::new);
        let now = std::time::Instant::now();
        if map
            .get(video_id)
            .is_some_and(|at| now.duration_since(*at) < TOUCH_INTERVAL)
        {
            return;
        }
        map.insert(video_id.to_owned(), now);
    }
    if let Some(dir) = video_dir_in(root, video_id) {
        // Creating truncates and so updates the modification time.
        let _ = fs::File::create(dir.join(LAST_USED_FILE));
    }
}

pub fn write_segment(video_id: &str, seg_key: &str, bytes: &[u8]) {
    let Some(root) = cache_root() else {
        return;
    };
    write_segment_in(&root, video_id, seg_key, bytes);
}

fn write_segment_in(root: &Path, video_id: &str, seg_key: &str, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let Some(path) = segment_path_in(root, video_id, seg_key) else {
        return;
    };
    if atomic_write(&path, bytes).is_ok() {
        const EVICT_CHECK_BYTES: u64 = 32 * 1024 * 1024;
        let count_due = WRITE_COUNT
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(EVICT_CHECK_INTERVAL);
        let prev_bytes = WRITE_BYTES.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        let bytes_due = prev_bytes / EVICT_CHECK_BYTES
            != prev_bytes.saturating_add(bytes.len() as u64) / EVICT_CHECK_BYTES;
        if count_due || bytes_due {
            clean_up_in_background(root.to_owned(), video_id.to_owned());
        }
    }
}

/// Keeps the cache within its budget on another thread. That walks the whole cache, up to
/// gigabytes of files, which playback must not wait for.
fn clean_up_in_background(root: PathBuf, keep_video_id: String) {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let work = move || {
        if !TMP_SWEPT.swap(true, Ordering::AcqRel) {
            sweep_stale_tmp_in(&root);
        }
        evict_if_over_budget(&root, &keep_video_id, MAX_CACHE_BYTES);
        RUNNING.store(false, Ordering::Release);
    };
    if std::thread::Builder::new()
        .name("laterna-cache-cleanup".into())
        .spawn(work)
        .is_err()
    {
        RUNNING.store(false, Ordering::Release);
    }
}

fn merge_ranges(existing: &[(f64, f64)], start: f64, end: f64) -> Vec<(f64, f64)> {
    let mut all: Vec<(f64, f64)> = existing
        .iter()
        .copied()
        .chain(std::iter::once((start, end)))
        .filter(|&(a, b)| a.is_finite() && b.is_finite() && a >= 0.0 && b > a)
        .collect();
    all.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(all.len());
    for (s, e) in all {
        if let Some(last) = merged.last_mut()
            && s <= last.1 + 1.0
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    merged
}

fn load_ranges_from_disk(root: &Path, video_id: &str) -> Vec<(f64, f64)> {
    let Some(dir) = video_dir_in(root, video_id) else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(dir.join("ranges.json")) else {
        return Vec::new();
    };
    let Ok(pairs) = serde_json::from_str::<Vec<[f64; 2]>>(&text) else {
        return Vec::new();
    };
    pairs
        .into_iter()
        .filter_map(|[s, e]| {
            (s.is_finite() && e.is_finite() && s >= 0.0 && e > s).then_some((s, e))
        })
        .collect()
}

pub fn load_time_ranges(video_id: &str) -> Vec<(f64, f64)> {
    let Some(root) = cache_root() else {
        return Vec::new();
    };
    load_time_ranges_in(&root, video_id)
}

fn load_time_ranges_in(root: &Path, video_id: &str) -> Vec<(f64, f64)> {
    if !is_valid_video_id(video_id) {
        return Vec::new();
    }
    let mut guard = RANGES_CACHE.lock();
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some(existing) = map.get(video_id) {
        return existing.clone();
    }
    let loaded = load_ranges_from_disk(root, video_id);
    map.insert(video_id.to_owned(), loaded.clone());
    loaded
}

pub fn record_time_range(video_id: &str, start: f64, end: f64) {
    let Some(root) = cache_root() else {
        return;
    };
    record_time_range_in(&root, video_id, start, end);
}

fn record_time_range_in(root: &Path, video_id: &str, start: f64, end: f64) {
    if !is_valid_video_id(video_id) || !start.is_finite() || !end.is_finite() || end <= start {
        return;
    }
    let _io_guard = RANGES_IO_LOCK.lock();
    let updated = {
        let mut guard = RANGES_CACHE.lock();
        let map = guard.get_or_insert_with(HashMap::new);
        let entry = map
            .entry(video_id.to_owned())
            .or_insert_with(|| load_ranges_from_disk(root, video_id));
        *entry = merge_ranges(entry, start, end);
        entry.clone()
    };
    if let Some(dir) = video_dir_in(root, video_id) {
        let pairs: Vec<[f64; 2]> = updated.iter().map(|&(s, e)| [s, e]).collect();
        if let Ok(json) = serde_json::to_vec(&pairs) {
            let _ = atomic_write(&dir.join("ranges.json"), &json);
        }
    }
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() {
            let name = entry.file_name();
            if name != "ranges.json" && !name.to_string_lossy().starts_with(".tmp.") {
                total = total.saturating_add(meta.len());
            }
        } else if meta.is_dir() {
            total = total.saturating_add(dir_size(&entry.path()));
        }
    }
    total
}

pub fn video_cache_bytes(video_id: &str) -> u64 {
    let Some(root) = cache_root() else {
        return 0;
    };
    video_cache_bytes_in(&root, video_id)
}

fn video_cache_bytes_in(root: &Path, video_id: &str) -> u64 {
    let Some(dir) = video_dir_in(root, video_id) else {
        return 0;
    };
    dir_size(&dir)
}

pub fn total_cache_bytes() -> u64 {
    let Some(root) = cache_root() else {
        return 0;
    };
    total_cache_bytes_in(&root)
}

fn total_cache_bytes_in(root: &Path) -> u64 {
    dir_size(root)
}

pub fn clear_video_cache(video_id: &str) {
    let Some(root) = cache_root() else {
        return;
    };
    clear_video_cache_in(&root, video_id);
}

fn clear_video_cache_in(root: &Path, video_id: &str) {
    let _io_guard = RANGES_IO_LOCK.lock();
    if let Some(dir) = video_dir_in(root, video_id) {
        let _ = fs::remove_dir_all(dir);
    }
    if let Some(map) = RANGES_CACHE.lock().as_mut() {
        map.remove(video_id);
    }
    if let Some(touched) = LAST_TOUCHED.lock().as_mut() {
        touched.remove(video_id);
    }
}

pub fn clear_all_cache() {
    let Some(root) = cache_root() else {
        return;
    };
    clear_all_cache_in(&root);
}

fn clear_all_cache_in(root: &Path) {
    let _io_guard = RANGES_IO_LOCK.lock();
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let _ = fs::remove_dir_all(path);
            } else {
                let _ = fs::remove_file(path);
            }
        }
    }
    if let Some(map) = RANGES_CACHE.lock().as_mut() {
        map.clear();
    }
    if let Some(touched) = LAST_TOUCHED.lock().as_mut() {
        touched.clear();
    }
}

/// Formats a byte count into a compact label (`""` when 0).
pub fn format_bytes(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    if bytes < MB {
        let kb = (bytes / KB).max(1);
        format!("{kb} KB")
    } else if bytes < GB {
        let mb = (bytes / MB).max(1);
        format!("{mb} MB")
    } else {
        let gb = bytes as f64 / GB as f64;
        format!("{gb:.1} GB")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_cache_round_trip_ranges_and_clear() {
        *RANGES_CACHE.lock() = None;
        let root =
            std::env::temp_dir().join(format!("laterna_disk_cache_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);

        write_segment_in(&root, "dQw4w9WgXcQ", "v1080_s00000.m4s", b"hello_video");
        assert_eq!(
            read_segment_in(&root, "dQw4w9WgXcQ", "v1080_s00000.m4s").as_deref(),
            Some(b"hello_video".as_slice())
        );
        assert_eq!(video_cache_bytes_in(&root, "dQw4w9WgXcQ"), 11);
        assert_eq!(total_cache_bytes_in(&root), 11);

        record_time_range_in(&root, "dQw4w9WgXcQ", 0.0, 5.0);
        record_time_range_in(&root, "dQw4w9WgXcQ", 5.2, 10.0);
        record_time_range_in(&root, "dQw4w9WgXcQ", 40.0, 45.0);
        assert_eq!(
            load_time_ranges_in(&root, "dQw4w9WgXcQ"),
            vec![(0.0, 10.0), (40.0, 45.0)]
        );

        // Reload from disk after clearing in-memory map
        *RANGES_CACHE.lock() = None;
        assert_eq!(
            load_time_ranges_in(&root, "dQw4w9WgXcQ"),
            vec![(0.0, 10.0), (40.0, 45.0)]
        );

        clear_video_cache_in(&root, "dQw4w9WgXcQ");
        assert_eq!(video_cache_bytes_in(&root, "dQw4w9WgXcQ"), 0);
        assert!(read_segment_in(&root, "dQw4w9WgXcQ", "v1080_s00000.m4s").is_none());
        assert!(load_time_ranges_in(&root, "dQw4w9WgXcQ").is_empty());

        let _ = fs::remove_dir_all(&root);
        *RANGES_CACHE.lock() = None;
    }

    #[test]
    fn eviction_keeps_videos_read_recently() {
        let root =
            std::env::temp_dir().join(format!("laterna_disk_lru_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (old, new) = ("AAAAAAAAAAA", "BBBBBBBBBBB");
        write_segment_in(&root, old, "v720_s00000.m4s", &[1u8; 10]);
        std::thread::sleep(Duration::from_millis(50));
        write_segment_in(&root, new, "v720_s00000.m4s", &[2u8; 10]);
        std::thread::sleep(Duration::from_millis(50));
        // Watching `old` again from the cache makes it the most recently used.
        assert!(read_segment_in(&root, old, "v720_s00000.m4s").is_some());
        evict_if_over_budget(&root, "CCCCCCCCCCC", 15);
        assert!(read_segment_in(&root, old, "v720_s00000.m4s").is_some());
        assert!(read_segment_in(&root, new, "v720_s00000.m4s").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_invalid_ids_and_keys() {
        assert!(!is_valid_video_id("../etc"));
        assert!(!is_valid_seg_key("../../secret"));
        assert!(!is_valid_seg_key(".hidden"));
        assert!(is_valid_video_id("dQw4w9WgXcQ"));
        assert!(is_valid_seg_key("v1080_s00001.m4s"));
    }
}

//! Persistent on-disk segment cache for YouTube VOD streams.
//!
//! Segments are stored under `%LOCALAPPDATA%\Laterna\media-cache\<video_id>\<seg_key>`
//! and retained until the user clears them or removes the video from Watch History.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

static RANGES_CACHE: Mutex<Option<HashMap<String, Vec<(f64, f64)>>>> = Mutex::new(None);
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn is_valid_video_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_seg_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && !key.contains("..")
        && !key.starts_with('.')
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// Root directory for persistent media segments: `%LOCALAPPDATA%\Laterna\media-cache`.
pub fn cache_root() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("Laterna").join("media-cache"))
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
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp = path.with_file_name(format!(".tmp.{pid}.{seq}"));
    if let Err(err) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        // On Windows, rename fails if target already exists in some cases; remove & retry once.
        let _ = fs::remove_file(path);
        if fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
    }
    Ok(())
}

pub fn read_segment(video_id: &str, seg_key: &str) -> Option<Vec<u8>> {
    let root = cache_root()?;
    read_segment_in(&root, video_id, seg_key)
}

fn read_segment_in(root: &Path, video_id: &str, seg_key: &str) -> Option<Vec<u8>> {
    let path = segment_path_in(root, video_id, seg_key)?;
    fs::read(path).ok().filter(|b| !b.is_empty())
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
    let _ = atomic_write(&path, bytes);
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
        .filter_map(|[s, e]| (s.is_finite() && e.is_finite() && s >= 0.0 && e > s).then_some((s, e)))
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
    if let Some(dir) = video_dir_in(root, video_id) {
        let _ = fs::remove_dir_all(dir);
    }
    if let Some(map) = RANGES_CACHE.lock().as_mut() {
        map.remove(video_id);
    }
}

pub fn clear_all_cache() {
    let Some(root) = cache_root() else {
        return;
    };
    clear_all_cache_in(&root);
}

fn clear_all_cache_in(root: &Path) {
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
        let root = std::env::temp_dir().join(format!("laterna_disk_cache_test_{}", std::process::id()));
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
    fn rejects_invalid_ids_and_keys() {
        assert!(!is_valid_video_id("../etc"));
        assert!(!is_valid_seg_key("../../secret"));
        assert!(!is_valid_seg_key(".hidden"));
        assert!(is_valid_video_id("dQw4w9WgXcQ"));
        assert!(is_valid_seg_key("v1080_s00001.m4s"));
    }
}

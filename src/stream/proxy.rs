//! Authenticated local streaming proxy for YouTube HLS and googlevideo URLs.
//!
//! 1. Strips HLS master playlists down to the single selected video + audio variant so FFmpeg
//!    doesn't probe 30+ rendition playlists on startup.
//! 2. Parallel-prefetches the opening playlists, init section, and first 3 segments (`prefetch_opening`).
//! 3. Translates mpv's open-ended range requests on `googlevideo.com` URLs into bounded chunks
//!    (`1 MiB` first chunk, then `8 MiB`) and pipelines the next chunk in the background.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use tracing::debug;

use super::http::{BROWSER_UA, proxy_agent, urldecode, urlencode};
use super::youtube::{hls_attr, quality_class};

const FIRST_CHUNK: u64 = 1 << 20;
const CHUNK: u64 = 8 << 20;
const FRESH_URL_WAIT: Duration = Duration::from_secs(6);
const MAX_PROXY_CONNS: usize = 64;
const OPENING_SEGMENTS: usize = 3;
/// How long a client may leave a response unread before its connection is dropped.
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(120);
const OPENING_LIMIT: usize = 32 << 20;
const SEGMENT_CACHE_MAX_BYTES: usize = 48 << 20;
const SEGMENT_CACHE_MAX_ITEM: usize = 16 << 20;

const HLS: &str = "#hls";
const PASS: &str = "#pass";

const PLAYLIST_CACHE_TTL: Duration = Duration::from_secs(2 * 3600);

type PlaylistCache = VecDeque<(String, Arc<str>, Instant)>;
static PLAYLISTS: Mutex<PlaylistCache> = Mutex::new(VecDeque::new());
static ACTIVE_CONNS: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
struct SegmentCache {
    entries: HashMap<String, (Arc<[u8]>, String, u64)>,
    bytes: usize,
    seq: u64,
}

static SEGMENT_CACHE: Mutex<Option<SegmentCache>> = Mutex::new(None);

fn segment_cache_get(url: &str) -> Option<(Arc<[u8]>, String)> {
    let mut guard = SEGMENT_CACHE.lock();
    let cache = guard.as_mut()?;
    cache.seq += 1;
    let seq = cache.seq;
    let (body, mime, last_used) = cache.entries.get_mut(url)?;
    *last_used = seq;
    Some((body.clone(), mime.clone()))
}

fn segment_cache_put(url: &str, body: Arc<[u8]>, mime: String) {
    segment_cache_put_with_limit(url, body, mime, SEGMENT_CACHE_MAX_BYTES);
}

fn segment_cache_put_with_limit(url: &str, body: Arc<[u8]>, mime: String, max_bytes: usize) {
    if body.is_empty() || body.len() > SEGMENT_CACHE_MAX_ITEM || body.len() > max_bytes {
        return;
    }
    let mut guard = SEGMENT_CACHE.lock();
    let cache = guard.get_or_insert_with(SegmentCache::default);
    if let Some((old, _, _)) = cache.entries.remove(url) {
        cache.bytes = cache.bytes.saturating_sub(old.len());
    }
    while cache.bytes + body.len() > max_bytes {
        let Some(oldest_key) = cache
            .entries
            .iter()
            .min_by_key(|(_, (_, _, seq))| *seq)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        if let Some((removed, _, _)) = cache.entries.remove(&oldest_key) {
            cache.bytes = cache.bytes.saturating_sub(removed.len());
        }
    }
    cache.seq += 1;
    let seq = cache.seq;
    cache.bytes += body.len();
    cache.entries.insert(url.to_owned(), (body, mime, seq));
}

pub(crate) fn remember_vod_playlist(url: &str, text: Arc<str>) {
    const MAX_BYTES: usize = 2 << 20;
    if text.len() > MAX_BYTES / 2 || !text.starts_with("#EXTM3U") {
        return;
    }
    let mut cache = PLAYLISTS.lock();
    cache.retain(|(_, _, at)| at.elapsed() < PLAYLIST_CACHE_TTL);
    if cache.iter().any(|(key, _, _)| key == url) {
        return;
    }
    let mut bytes = text.len() + cache.iter().map(|(_, p, _)| p.len()).sum::<usize>();
    while cache.len() >= 8 || bytes > MAX_BYTES {
        let Some((_, old, _)) = cache.pop_front() else {
            break;
        };
        bytes -= old.len();
    }
    cache.push_back((url.to_owned(), text, Instant::now()));
}

#[derive(Clone)]
struct DiskKey {
    video_id: String,
    key: String,
    time_range: Option<(f64, f64)>,
}

pub fn clear_memory_cache() {
    *SEGMENT_CACHE.lock() = None;
}

struct Entry {
    url: String,
    len: Option<u64>,
    mime: String,
    added: Instant,
    disk_key: Option<DiskKey>,
}

/// What makes two registrations the same stream: the URL and, if any, its disk-cache identity.
type StreamKey = (String, Option<(String, String)>);

#[derive(Default)]
struct Streams {
    entries: HashMap<u64, Entry>,
    /// Reverse index of `entries`, so registering a URL again is a lookup and not a scan.
    index: HashMap<StreamKey, u64>,
}

fn stream_key(url: &str, disk_key: Option<&DiskKey>) -> StreamKey {
    (
        url.to_owned(),
        disk_key.map(|d| (d.video_id.clone(), d.key.clone())),
    )
}

struct Proxy {
    port: u16,
    token: String,
    streams: Mutex<Streams>,
    next: Mutex<u64>,
}

struct ConnGuard;
impl ConnGuard {
    fn acquire() -> Option<Self> {
        let prev = ACTIVE_CONNS.fetch_add(1, Ordering::Relaxed);
        if prev >= MAX_PROXY_CONNS {
            ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
            None
        } else {
            Some(Self)
        }
    }
}
impl Drop for ConnGuard {
    fn drop(&mut self) {
        ACTIVE_CONNS.fetch_sub(1, Ordering::Relaxed);
    }
}

fn proxy() -> Option<&'static Proxy> {
    static P: OnceLock<Option<Proxy>> = OnceLock::new();
    P.get_or_init(|| {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        std::thread::Builder::new()
            .name("stream-proxy".into())
            .spawn(move || {
                for mut conn in listener.incoming().flatten() {
                    let Some(guard) = ConnGuard::acquire() else {
                        let _ = conn.write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        continue;
                    };
                    let spawn_res = std::thread::Builder::new()
                        .name("stream-proxy-conn".into())
                        .spawn(move || {
                            let _guard = guard;
                            let _ = serve(conn);
                        });
                    if spawn_res.is_err() {
                        // Guard was dropped when spawn failed.
                    }
                }
            })
            .ok()?;
        let token = {
            use rand::Rng;
            let mut rng = rand::rng();
            (0..24)
                .map(|_| format!("{:02x}", rng.random::<u8>()))
                .collect()
        };
        Some(Proxy {
            port,
            token,
            streams: Mutex::new(Streams::default()),
            next: Mutex::new(0),
        })
    })
    .as_ref()
}

impl Proxy {
    fn base(&self) -> String {
        format!("http://127.0.0.1:{}/{}", self.port, self.token)
    }
}

fn strip_token<'a>(path: &'a str, token: &str) -> Option<&'a str> {
    let rest = path.strip_prefix('/')?;
    let given = rest.get(..token.len())?;
    let same = given
        .bytes()
        .zip(token.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0;
    let rest = &rest[token.len()..];
    (same && rest.starts_with('/')).then_some(rest)
}

fn sanitize_header_val(s: &str) -> String {
    s.chars().filter(|&c| c != '\r' && c != '\n').collect()
}

pub fn is_googlevideo_url(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    if u.scheme() != "https" {
        return false;
    }
    let Some(host) = u.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "googlevideo.com" || host.ends_with(".googlevideo.com")
}

fn is_disallowed_host(u: &url::Url) -> bool {
    let Some(host) = u.host_str() else {
        return true;
    };
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") || lower == "0.0.0.0" {
        return true;
    }
    let ip_str = lower.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = ip_str.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => {
                return v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified();
            }
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return v4.is_loopback()
                        || v4.is_private()
                        || v4.is_link_local()
                        || v4.is_unspecified();
                }
                return v6.is_loopback()
                    || v6.is_unspecified()
                    || (v6.segments()[0] & 0xfe00 == 0xfc00)
                    || (v6.segments()[0] & 0xffc0 == 0xfe80);
            }
        }
    }
    false
}

fn register(p: &Proxy, url: &str, len: Option<u64>, mime: &str, disk_key: Option<DiskKey>) -> u64 {
    let mut s = p.streams.lock();
    // Deduplicate identical `(url, disk_key)` entries and refresh their timestamp so active
    // playlists/segments aren't needlessly duplicated or evicted on long VODs.
    let key = stream_key(url, disk_key.as_ref());
    if let Some(&existing_id) = s.index.get(&key)
        && let Some(existing) = s.entries.get_mut(&existing_id)
    {
        existing.added = Instant::now();
        return existing_id;
    }
    let id = {
        let mut n = p.next.lock();
        *n += 1;
        *n
    };
    if s.entries.len() > 20_000 {
        // Evict the oldest half by `added` timestamp rather than raw ID so recently-used entries
        // stay alive.
        let mut by_age: Vec<(u64, Instant)> =
            s.entries.iter().map(|(&k, v)| (k, v.added)).collect();
        by_age.sort_by_key(|&(_, at)| at);
        for (old_id, _) in by_age.into_iter().take(10_000) {
            if let Some(old) = s.entries.remove(&old_id) {
                s.index.remove(&stream_key(&old.url, old.disk_key.as_ref()));
            }
        }
    }
    s.index.insert(key, id);
    s.entries.insert(
        id,
        Entry {
            url: url.to_owned(),
            len,
            mime: sanitize_header_val(mime),
            added: Instant::now(),
            disk_key,
        },
    );
    id
}

/// The `itag` YouTube puts in a stream URL's path (`/itag/137/`) or query (`itag=137`).
fn uri_itag(uri: &str) -> Option<&str> {
    let rest = uri
        .split_once("/itag/")
        .or_else(|| uri.split_once("itag="))?
        .1;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

/// A disk-cache tag for a rendition that survives resolving the video again. Signed URLs carry
/// `expire`, `sig` and `ip` parts that change every time, so the tag comes from the tag line's
/// attributes (without its `URI`) and the URL's `itag`, never from the whole URL.
fn stable_tag(attributes: &str, uri: &str) -> u32 {
    let mut attrs = attributes.to_owned();
    if let Some(i) = attrs.find("URI=\"")
        && let Some(j) = attrs[i + 5..].find('"')
    {
        attrs.replace_range(i..i + 5 + j + 1, "");
    }
    let itag = uri_itag(uri).unwrap_or("");
    short_hash(&format!("{attrs}|{itag}")) & 0xffff
}

fn short_hash(s: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in s.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// Returns a local URL that serves `url` via chunked range pipelining. Non-googlevideo URLs pass through.
pub fn local_url(url: &str, len: Option<u64>, mime: &str) -> String {
    if !is_googlevideo_url(url) {
        return url.to_owned();
    }
    let Some(p) = proxy() else {
        return url.to_owned();
    };
    let id = register(p, url, len, mime, None);
    format!("{}/s/{id}", p.base())
}

/// Builds an mpv EDL URI combining separate video & audio streams.
pub fn edl_source(video_url: &str, audio_url: &str) -> String {
    let part = |u: &str| format!("%{}%{u}", u.len());
    format!(
        "edl://!no_clip;!no_chapters;{};!new_stream;!no_clip;!no_chapters;{}",
        part(video_url),
        part(audio_url)
    )
}

/// Serves an HLS master playlist to mpv through the local proxy, selecting only the chosen variant.
pub fn local_hls(
    url: &str,
    max_height: u32,
    audio: Option<&str>,
    video_id: Option<&str>,
) -> String {
    let Some(p) = proxy() else {
        return url.to_owned();
    };
    let disk_key = video_id.map(|vid| DiskKey {
        video_id: vid.to_owned(),
        key: String::new(),
        time_range: None,
    });
    let id = register(p, url, None, HLS, disk_key);
    let mut out = format!("{}/h/{id}.m3u8?max={max_height}", p.base());
    if let Some(audio) = audio {
        out.push_str("&audio=");
        out.push_str(&urlencode(audio));
    }
    out
}

/// Strips a master playlist down to one video variant (`<= max_height`) and its default/requested audio rendition.
pub fn select_master(text: &str, max_height: u32, audio_name: Option<&str>) -> Option<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut header = Vec::new();
    let mut medias = Vec::new();
    let mut variants: Vec<(&str, &str)> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        if l.starts_with("#EXT-X-STREAM-INF") {
            if let Some(u) = lines.get(i + 1).filter(|u| !u.starts_with('#')) {
                variants.push((l, u));
                i += 2;
                continue;
            }
        } else if l.starts_with("#EXT-X-MEDIA") {
            medias.push(l);
        } else if l.starts_with("#EXT-X-I-FRAME-STREAM-INF") || !l.starts_with('#') {
            // Skip i-frame playlists
        } else {
            header.push(l);
        }
        i += 1;
    }

    let class = |l: &str| -> u32 {
        hls_attr(l, "RESOLUTION")
            .and_then(|r| {
                let (w, h) = r.split_once('x')?;
                Some(quality_class(w.parse().ok()?, h.parse().ok()?))
            })
            .unwrap_or(0)
    };
    let fps = |l: &str| -> u32 {
        hls_attr(l, "FRAME-RATE")
            .and_then(|f| f.parse::<f64>().ok())
            .unwrap_or(0.0)
            .round() as u32
    };
    let bw = |l: &str| {
        hls_attr(l, "BANDWIDTH")
            .and_then(|b| b.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let fits: Vec<&(&str, &str)> = variants
        .iter()
        .filter(|(l, _)| max_height == 0 || class(l) <= max_height)
        .collect();
    let chosen = if fits.is_empty() {
        variants.iter().min_by_key(|(l, _)| (class(l), bw(l)))
    } else {
        fits.into_iter()
            .max_by_key(|(l, _)| (class(l), fps(l), bw(l)))
    };
    let (inf, uri) = chosen?;

    let mut out = String::new();
    for h in header {
        out.push_str(h);
        out.push('\n');
    }
    if let Some(group) = hls_attr(inf, "AUDIO") {
        let in_group: Vec<&&str> = medias
            .iter()
            .filter(|m| {
                hls_attr(m, "TYPE").as_deref() == Some("AUDIO")
                    && hls_attr(m, "GROUP-ID").as_deref() == Some(group.as_str())
            })
            .collect();
        let audio = audio_name
            .and_then(|want| {
                in_group
                    .iter()
                    .find(|m| hls_attr(m, "NAME").as_deref() == Some(want))
            })
            .or_else(|| {
                in_group
                    .iter()
                    .find(|m| m.contains("acont=original") || m.contains("acont%3Doriginal"))
            })
            .or_else(|| {
                in_group
                    .iter()
                    .find(|m| hls_attr(m, "DEFAULT").as_deref() == Some("YES"))
            })
            .or_else(|| in_group.first())
            .copied();
        if let Some(m) = audio {
            out.push_str(m);
            out.push('\n');
        }
    }
    out.push_str(inf);
    out.push('\n');
    out.push_str(uri);
    out.push('\n');
    Some(out)
}

fn rewrite_playlist(
    p: &Proxy,
    base: &str,
    text: &str,
    max_height: u32,
    disk_key: Option<&DiskKey>,
) -> String {
    let fragmented_mp4 = text
        .lines()
        .any(|line| line.trim_start().starts_with("#EXT-X-MAP:"));
    let is_master = text.contains("#EXT-X-STREAM-INF");
    let is_vod_media = !is_master && text.lines().any(|l| l.trim() == "#EXT-X-ENDLIST");
    let local = |u: &str, playlist: bool, seg_disk: Option<DiskKey>| -> String {
        let Some(url) = playlist_url(base, u) else {
            return format!("{}/invalid", p.base());
        };
        if playlist {
            format!(
                "{}/h/{}.m3u8?max=0",
                p.base(),
                register(p, &url, None, HLS, seg_disk)
            )
        } else {
            let path = url.split(['?', '#']).next().unwrap_or(&url);
            let extension = path
                .rsplit('/')
                .next()
                .and_then(|s| s.rsplit_once('.'))
                .map(|(_, ext)| ext);
            let ext = match extension {
                Some(ext)
                    if !ext.is_empty()
                        && ext.len() <= 8
                        && ext.bytes().all(|c| c.is_ascii_alphanumeric()) =>
                {
                    ext
                }
                _ if fragmented_mp4 => "m4s",
                _ => "ts",
            };
            format!(
                "{}/p/{}.{ext}",
                p.base(),
                register(p, &url, None, PASS, seg_disk)
            )
        }
    };

    let lines: Vec<&str> = text.lines().collect();
    let height_of = |l: &str| -> Option<u32> {
        let r = l.split("RESOLUTION=").nth(1)?.split(',').next()?;
        let (w, h) = r.split_once('x')?;
        Some(quality_class(w.parse().ok()?, h.parse().ok()?))
    };
    let any_fits = max_height == 0
        || lines.iter().any(|l| {
            l.starts_with("#EXT-X-STREAM-INF")
                && height_of(l).map(|h| h <= max_height).unwrap_or(true)
        });
    let mut out = String::with_capacity(text.len());
    let mut skip_next_uri = false;
    let mut next_is_playlist = false;
    let mut next_playlist_height: Option<u32> = None;
    let mut next_playlist_inf: &str = "";
    let mut pending_extinf: Option<f64> = None;
    let mut cursor_secs = 0.0f64;
    let mut seg_index = 0usize;
    let media_dk = disk_key.filter(|dk| is_vod_media && !dk.key.is_empty());

    for line in lines {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with("#EXTINF:") {
            pending_extinf = t
                .strip_prefix("#EXTINF:")
                .and_then(|rest| rest.split(',').next())
                .and_then(|d| d.trim().parse::<f64>().ok())
                .filter(|d| d.is_finite() && *d > 0.0);
        }
        if t.starts_with("#EXT-X-STREAM-INF") {
            let h = height_of(t);
            if any_fits && max_height > 0 && h.is_some_and(|h| h > max_height) {
                skip_next_uri = true;
                continue;
            }
            next_is_playlist = true;
            next_playlist_height = h;
            next_playlist_inf = t;
        }
        if !t.starts_with('#') {
            if skip_next_uri {
                skip_next_uri = false;
                continue;
            }
            let seg_disk = if next_is_playlist {
                disk_key.map(|dk| {
                    let h = next_playlist_height.unwrap_or(max_height);
                    // Fingerprint the variant so 1080p vs 1080p60 / HDR / codecs never collide,
                    // from what stays the same when the video is resolved again.
                    let tag = stable_tag(next_playlist_inf, t);
                    DiskKey {
                        video_id: dk.video_id.clone(),
                        key: format!("v{h}_{tag:04x}"),
                        time_range: None,
                    }
                })
            } else if let Some(dk) = media_dk {
                let dur = pending_extinf.take().unwrap_or(0.0);
                let time_range = (dk.key.starts_with('v') && dur > 0.0)
                    .then_some((cursor_secs, cursor_secs + dur));
                cursor_secs += dur;
                let idx = seg_index;
                seg_index += 1;
                let ext = if fragmented_mp4 { "m4s" } else { "ts" };
                Some(DiskKey {
                    video_id: dk.video_id.clone(),
                    key: format!("{}_s{idx:05}.{ext}", dk.key),
                    time_range,
                })
            } else {
                None
            };
            out.push_str(&local(t, next_is_playlist, seg_disk));
            next_is_playlist = false;
            next_playlist_height = None;
            next_playlist_inf = "";
            out.push('\n');
            continue;
        }
        if let Some(i) = t.find("URI=\"") {
            let rest = &t[i + 5..];
            if let Some(j) = rest.find('"') {
                let u = &rest[..j];
                let playlist =
                    t.starts_with("#EXT-X-MEDIA") || t.starts_with("#EXT-X-I-FRAME-STREAM-INF");
                let seg_disk =
                    if playlist && t.starts_with("#EXT-X-MEDIA") && t.contains("TYPE=AUDIO") {
                        let tag = stable_tag(t, u);
                        disk_key.map(|dk| DiskKey {
                            video_id: dk.video_id.clone(),
                            key: format!("a_{tag:04x}"),
                            time_range: None,
                        })
                    } else if !playlist && t.starts_with("#EXT-X-MAP:") {
                        media_dk.map(|dk| DiskKey {
                            video_id: dk.video_id.clone(),
                            key: format!("{}_init.mp4", dk.key),
                            time_range: None,
                        })
                    } else {
                        None
                    };
                out.push_str(&t[..i + 5]);
                out.push_str(&local(u, playlist, seg_disk));
                out.push_str(&rest[j..]);
                out.push('\n');
                continue;
            }
        }
        out.push_str(t);
        out.push('\n');
    }
    out
}

pub(crate) fn playlist_url(base: &str, uri: &str) -> Option<String> {
    let resolved = if uri.starts_with("https://") || uri.starts_with("http://") {
        url::Url::parse(uri).ok()?
    } else {
        url::Url::parse(base).ok()?.join(uri).ok()?
    };
    let allowed_scheme = if cfg!(test) {
        matches!(resolved.scheme(), "https" | "http")
    } else {
        resolved.scheme() == "https"
    };
    if !allowed_scheme {
        return None;
    }
    if !cfg!(test) && is_disallowed_host(&resolved) {
        return None;
    }
    Some(resolved.into())
}

fn serve_playlist(
    conn: &mut TcpStream,
    p: &Proxy,
    url: &str,
    max_height: u32,
    audio: Option<&str>,
    disk_key: Option<&DiskKey>,
) -> std::io::Result<()> {
    let mut text = {
        let mut cache = PLAYLISTS.lock();
        cache.retain(|(_, _, at)| at.elapsed() < PLAYLIST_CACHE_TTL);
        cache
            .iter()
            .find(|(key, _, _)| key == url)
            .map(|(_, text, _)| text.clone())
    };
    if text.is_none() {
        text =
            take_opening(url).and_then(|(body, _)| std::str::from_utf8(&body).ok().map(Arc::from));
    }
    for attempt in 0..3u64 {
        if text.is_some() {
            break;
        }
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(300 * attempt));
        }
        if let Ok(mut r) = proxy_agent()
            .get(url)
            .header("User-Agent", BROWSER_UA)
            .call()
            && r.status().as_u16() < 400
            && let Ok(body) = r.body_mut().with_config().limit(16 << 20).read_to_string()
        {
            let body: Arc<str> = body.into();
            if body.lines().any(|l| l.trim() == "#EXT-X-ENDLIST") {
                remember_vod_playlist(url, body.clone());
            }
            text = Some(body);
            break;
        }
    }
    let Some(text) = text else {
        conn.write_all(
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?;
        return Ok(());
    };
    let selected = text
        .contains("#EXT-X-STREAM-INF")
        .then(|| select_master(&text, max_height, audio))
        .flatten();
    let body = rewrite_playlist(
        p,
        url,
        selected.as_deref().unwrap_or(&text),
        max_height,
        disk_key,
    );
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    conn.write_all(head.as_bytes())?;
    conn.write_all(body.as_bytes())?;
    conn.flush()
}

fn serve_pass(
    conn: &mut TcpStream,
    url: &str,
    disk_key: Option<&DiskKey>,
    range: Option<(u64, Option<u64>)>,
    head_only: bool,
) -> std::io::Result<()> {
    if matches!(range, None | Some((0, None))) && !head_only {
        if let Some((body, mime)) = segment_cache_get(url) {
            let mime = sanitize_header_val(&mime);
            write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )?;
            conn.write_all(&body)?;
            return conn.flush();
        }
        if let Some(dk) = disk_key
            && let Some(bytes) = super::disk_cache::read_segment(&dk.video_id, &dk.key)
        {
            let mime = if dk.key.ends_with(".ts") {
                "video/MP2T"
            } else {
                "video/mp4"
            };
            let bytes: Arc<[u8]> = bytes.into();
            segment_cache_put(url, bytes.clone(), mime.to_owned());
            write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            )?;
            conn.write_all(&bytes)?;
            return conn.flush();
        }
        if let Some((body, mime)) = take_opening(url) {
            segment_cache_put(url, body.clone(), mime.to_string());
            let mime = sanitize_header_val(&mime);
            write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )?;
            let sent = conn.write_all(&body).and_then(|()| conn.flush());
            // Playback is waiting for this segment, so the disk comes after it.
            if let Some(dk) = disk_key {
                super::disk_cache::write_segment(&dk.video_id, &dk.key, &body);
                if let Some((s, e)) = dk.time_range {
                    super::disk_cache::record_time_range(&dk.video_id, s, e);
                }
            }
            return sent;
        }
    }

    let Some(r) = open_pass(url, range) else {
        conn.write_all(
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?;
        return Ok(());
    };
    let status = r.status().as_u16();
    let hdr = |k: &str| {
        r.headers()
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(sanitize_header_val)
    };
    let content_type = hdr("content-type").unwrap_or_else(|| "application/octet-stream".into());
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nConnection: close\r\n",
        reason_phrase(status),
    );
    let length = hdr("content-length");
    let expected_len: Option<u64> = length.as_deref().and_then(|l| l.parse::<u64>().ok());
    let can_have_body = status >= 200 && status != 204 && status != 304;
    let chunked = length.is_none() && can_have_body;
    let capture_limit_ok = status == 200
        && can_have_body
        && matches!(range, None | Some((0, None)))
        && expected_len.is_none_or(|l| l <= SEGMENT_CACHE_MAX_ITEM as u64);
    let (req_start, req_end) = range.unwrap_or((0, None));
    let stream_base = if status == 200 { 0 } else { req_start };
    let end = if status == 200 {
        expected_len.filter(|l| *l > 0).map(|l| l - 1)
    } else {
        req_end.or_else(|| expected_len.filter(|l| *l > 0).map(|l| stream_base + l - 1))
    };
    if let Some(l) = length {
        head.push_str(&format!("Content-Length: {l}\r\n"));
    } else if chunked {
        head.push_str("Transfer-Encoding: chunked\r\n");
    }
    if let Some(cr) = hdr("content-range") {
        head.push_str(&format!("Content-Range: {cr}\r\n"));
    }
    head.push_str("\r\n");
    conn.write_all(head.as_bytes())?;
    if head_only || !can_have_body {
        return Ok(());
    }

    let mut body = r.into_body().into_reader();
    let mut sent = 0u64;
    let mut consecutive_resumes = 0u32;
    let mut total_resumes = 0u32;
    let mut buf = [0u8; 32 * 1024];
    let mut writer = std::io::BufWriter::with_capacity(buf.len() + 32, conn);
    let mut captured = capture_limit_ok.then(Vec::new);
    loop {
        if let Some(exp) = expected_len
            && sent >= exp
        {
            break;
        }
        let max_read = match expected_len {
            Some(exp) => buf.len().min((exp - sent) as usize),
            None => buf.len(),
        };
        let resume_err: Option<std::io::Error> = match body.read(&mut buf[..max_read]) {
            Ok(0) => {
                if expected_len.is_some_and(|exp| sent < exp) {
                    Some(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "premature upstream EOF",
                    ))
                } else {
                    break;
                }
            }
            Ok(n) => {
                consecutive_resumes = 0;
                if chunked {
                    write!(writer, "{n:x}\r\n")?;
                    writer.write_all(&buf[..n])?;
                    writer.write_all(b"\r\n")?;
                } else {
                    writer.write_all(&buf[..n])?;
                }
                writer.flush()?;
                sent += n as u64;
                if let Some(buf_cap) = captured.as_mut() {
                    if buf_cap.len() + n <= SEGMENT_CACHE_MAX_ITEM {
                        buf_cap.extend_from_slice(&buf[..n]);
                    } else {
                        captured = None;
                    }
                }
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => Some(e),
        };
        if let Some(e) = resume_err {
            consecutive_resumes += 1;
            total_resumes += 1;
            if consecutive_resumes > 5 || total_resumes > 16 {
                return Err(e);
            }
            let Some(r) = open_pass(url, Some((stream_base + sent, end))) else {
                return Err(e);
            };
            let whole = r.status().as_u16() == 200;
            body = r.into_body().into_reader();
            if whole {
                let skip = stream_base + sent;
                if std::io::copy(&mut (&mut body).take(skip), &mut std::io::sink())? < skip {
                    return Err(e);
                }
            }
        }
    }
    if chunked {
        writer.write_all(b"0\r\n\r\n")?;
    }
    writer.flush()?;
    if let Some(bytes) = captured
        && !bytes.is_empty()
        && expected_len.is_some_and(|exp| bytes.len() as u64 == exp)
    {
        if let Some(dk) = disk_key {
            super::disk_cache::write_segment(&dk.video_id, &dk.key, &bytes);
            if let Some((s, e)) = dk.time_range {
                super::disk_cache::record_time_range(&dk.video_id, s, e);
            }
        }
        segment_cache_put(url, Arc::from(bytes), content_type);
    }
    Ok(())
}

/// The reason phrase for a status line. Clients ignore it, but it should match the code.
fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        206 => "Partial Content",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        _ => "Unknown",
    }
}

fn open_pass(
    url: &str,
    range: Option<(u64, Option<u64>)>,
) -> Option<ureq::http::Response<ureq::Body>> {
    for attempt in 0..3u64 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(300 * attempt));
        }
        let mut req = proxy_agent().get(url).header("User-Agent", BROWSER_UA);
        let rg;
        if let Some((a, b)) = range {
            rg = match b {
                Some(b) => format!("bytes={a}-{b}"),
                None => format!("bytes={a}-"),
            };
            req = req.header("Range", &rg);
        }
        if let Ok(r) = req.call()
            && r.status().as_u16() < 400
        {
            return Some(r);
        }
    }
    None
}

fn probe_len(url: &str) -> Option<u64> {
    let r = proxy_agent()
        .get(url)
        .header("User-Agent", BROWSER_UA)
        .header("Range", "bytes=0-0")
        .call()
        .ok()?;
    let cr = r.headers().get("content-range")?.to_str().ok()?;
    cr.rsplit('/').next()?.trim().parse().ok()
}

fn fetch_range(
    url: &str,
    start: u64,
    end: u64,
) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    proxy_agent()
        .get(url)
        .header("User-Agent", BROWSER_UA)
        .header("Range", &format!("bytes={start}-{end}"))
        .call()
}

fn serve(mut conn: TcpStream) -> std::io::Result<()> {
    conn.set_nodelay(true).ok();
    conn.set_read_timeout(Some(Duration::from_secs(5))).ok();
    // A client that stops reading without closing would otherwise hold this thread, and one of
    // the `MAX_PROXY_CONNS` slots, forever. mpv reconnects with a range if this cuts it off.
    conn.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT)).ok();
    let cloned = conn.try_clone()?;
    let mut reader = BufReader::new(cloned.take(16 * 1024));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 || !request_line.ends_with('\n') {
        let _ = conn.write_all(
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return Ok(());
    }
    let mut range: Option<(u64, Option<u64>)> = None;
    let mut header_count = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        header_count += 1;
        if !line.ends_with('\n') || header_count > 64 {
            let _ = conn.write_all(
                b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return Ok(());
        }
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("range:")
            && let Some(spec) = v.trim().strip_prefix("bytes=")
            && !spec.contains(',')
        {
            let (a, b) = spec.split_once('-').unwrap_or((spec, ""));
            if let Ok(a) = a.trim().parse::<u64>() {
                range = Some((a, b.trim().parse::<u64>().ok()));
            }
        }
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let Some(p) = proxy() else {
        return Ok(());
    };
    let Some(path) = strip_token(path, &p.token) else {
        return conn.write_all(
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    };
    let lookup = |rest: &str| -> Option<(String, Option<DiskKey>)> {
        let id: u64 = rest.split(['?', '.']).next()?.parse().ok()?;
        p.streams
            .lock()
            .entries
            .get(&id)
            .map(|e| (e.url.clone(), e.disk_key.clone()))
    };
    if let Some(rest) = path.strip_prefix("/h/") {
        let query = rest.split_once('?').map(|q| q.1).unwrap_or("");
        let param = |k: &str| {
            query
                .split('&')
                .find_map(|kv| kv.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
        };
        let max = param("max").and_then(|m| m.parse().ok()).unwrap_or(0);
        let audio = param("audio").map(urldecode);
        return match lookup(rest) {
            Some((url, dk)) => {
                serve_playlist(&mut conn, p, &url, max, audio.as_deref(), dk.as_ref())
            }
            None => conn.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ),
        };
    }
    if let Some(rest) = path.strip_prefix("/p/") {
        return match lookup(rest) {
            Some((url, dk)) => serve_pass(&mut conn, &url, dk.as_ref(), range, method == "HEAD"),
            None => conn.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ),
        };
    }

    let id: Option<u64> = path.strip_prefix("/s/").and_then(|s| s.parse().ok());
    let entry = id.and_then(|id| {
        p.streams
            .lock()
            .entries
            .get(&id)
            .map(|e| (e.url.clone(), e.len, e.mime.clone(), e.added))
    });
    let Some((url, mut len, mime, added)) = entry else {
        conn.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?;
        return Ok(());
    };
    if len.is_none() {
        len = probe_len(&url);
        if let (Some(id), Some(l)) = (id, len)
            && let Some(e) = p.streams.lock().entries.get_mut(&id)
        {
            e.len = Some(l);
        }
    }
    let Some(total) = len else {
        conn.write_all(
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?;
        return Ok(());
    };
    let (start, end) = match range {
        Some((a, b)) => (
            a.min(total),
            b.unwrap_or(total.saturating_sub(1))
                .min(total.saturating_sub(1)),
        ),
        None => (0, total.saturating_sub(1)),
    };
    if start >= total || end < start {
        let h = format!(
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        conn.write_all(h.as_bytes())?;
        return Ok(());
    }
    let body_len = end - start + 1;
    let head = if range.is_some() {
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
        )
    };
    conn.write_all(head.as_bytes())?;
    if method == "HEAD" {
        return Ok(());
    }

    let mut pos = start;
    let mut first = true;
    let mut stalls = 0u32;
    let mut buf = vec![0u8; 64 * 1024];
    let mut upcoming: Option<(u64, std::thread::JoinHandle<_>)> = None;
    while pos <= end {
        let chunk_start = pos;
        let size = if first { FIRST_CHUNK } else { CHUNK };
        first = false;
        let chunk_end = pos.saturating_add(size - 1).min(end);
        let mut attempt = 0u64;
        loop {
            let resp = upcoming
                .take()
                .filter(|(s, _)| *s == pos)
                .and_then(|(_, task)| task.join().ok())
                .unwrap_or_else(|| fetch_range(&url, pos, chunk_end));
            let status = resp.as_ref().ok().map(|r| r.status().as_u16());
            match resp {
                Ok(r) if r.status().as_u16() == 206 || r.status().as_u16() == 200 => {
                    let upstream_status = r.status().as_u16();
                    if upstream_status == 206 && chunk_end < end {
                        let next_start = chunk_end + 1;
                        let stop = chunk_end.saturating_add(CHUNK).min(end);
                        let url = url.clone();
                        upcoming = std::thread::Builder::new()
                            .spawn(move || fetch_range(&url, next_start, stop))
                            .ok()
                            .map(|task| (next_start, task));
                    }
                    let mut body = r.into_body().into_reader();
                    if upstream_status == 200
                        && pos > 0
                        && std::io::copy(&mut (&mut body).take(pos), &mut std::io::sink())? < pos
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "short 200 skip",
                        ));
                    }
                    loop {
                        if pos > end {
                            break;
                        }
                        let remaining = (end - pos + 1) as usize;
                        let cap = buf.len().min(remaining);
                        let n = match body.read(&mut buf[..cap]) {
                            Ok(n) => n,
                            Err(_) => break,
                        };
                        if n == 0 {
                            break;
                        }
                        conn.write_all(&buf[..n])?;
                        pos += n as u64;
                    }
                    break;
                }
                _ if status == Some(403) && added.elapsed() < FRESH_URL_WAIT => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                _ if attempt < 3 => {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(300 * attempt));
                }
                _ => return Ok(()),
            }
        }
        if pos > chunk_start {
            stalls = 0;
        } else {
            stalls += 1;
            if stalls > 5 {
                return Ok(());
            }
        }
    }
    conn.flush()
}

// ---- Opening prefetch ----------------------------------------------------

type Body = (Arc<[u8]>, Arc<str>);

enum Slot {
    Pending,
    Ready(Body),
    Failed,
}

#[derive(Default)]
struct Opening {
    generation: u64,
    slots: HashMap<String, Slot>,
    bytes: usize,
    created_at: Option<Instant>,
}

struct SlotFinishGuard {
    generation: u64,
    url: String,
    done: bool,
}

impl Drop for SlotFinishGuard {
    fn drop(&mut self) {
        if !self.done {
            finish(self.generation, &self.url, None);
        }
    }
}

static OPENING: Mutex<Option<Opening>> = Mutex::new(None);
static OPENING_READY: Condvar = Condvar::new();

/// Starts parallel-fetching the rendition playlists, init section, and first 3 segments
/// around `start` seconds when an HLS VOD stream begins loading.
pub fn prefetch_opening(master_url: &str, max_height: u32, audio: Option<&str>, start: f64) {
    let generation = {
        let mut o = OPENING.lock();
        let o = o.get_or_insert_with(Opening::default);
        o.generation += 1;
        o.slots.clear();
        o.bytes = 0;
        o.created_at = Some(Instant::now());
        o.generation
    };
    OPENING_READY.notify_all();

    let master_url = master_url.to_owned();
    let audio = audio.map(str::to_owned);
    let is_stale = |generation: u64| {
        OPENING
            .lock()
            .as_ref()
            .is_none_or(|o| o.generation != generation)
    };
    let _ = std::thread::Builder::new()
        .name("prefetch-opening".into())
        .spawn(move || {
            if is_stale(generation) {
                return;
            }
            let master = {
                let mut cache = PLAYLISTS.lock();
                cache.retain(|(_, _, at)| at.elapsed() < PLAYLIST_CACHE_TTL);
                cache
                    .iter()
                    .find(|(key, _, _)| *key == master_url)
                    .map(|(_, t, _)| t.clone())
            }
            .or_else(|| fetch_text(&master_url));
            let Some(master) = master else {
                return;
            };
            if is_stale(generation) {
                return;
            }
            let Some(selected) = select_master(&master, max_height, audio.as_deref()) else {
                return;
            };
            for uri in rendition_uris(&selected) {
                if is_stale(generation) {
                    return;
                }
                let Some(url) = playlist_url(&master_url, &uri) else {
                    continue;
                };
                if !claim(generation, &url) {
                    continue;
                }
                let _ = std::thread::Builder::new()
                    .name("prefetch-rendition".into())
                    .spawn(move || {
                        let mut guard = SlotFinishGuard {
                            generation,
                            url: url.clone(),
                            done: false,
                        };
                        if is_stale(generation) {
                            return;
                        }
                        let text = fetch_text(&url);
                        guard.done = true;
                        finish(
                            generation,
                            &url,
                            text.as_ref().map(|t| {
                                (
                                    Arc::<[u8]>::from(t.as_bytes()),
                                    Arc::from("application/vnd.apple.mpegurl"),
                                )
                            }),
                        );
                        let Some(text) = text else {
                            return;
                        };
                        if text.contains("#EXT-X-BYTERANGE")
                            || !text.lines().any(|l| l.trim() == "#EXT-X-ENDLIST")
                        {
                            return;
                        }
                        for media in opening_media(&text, start)
                            .into_iter()
                            .filter_map(|u| playlist_url(&url, &u))
                        {
                            if is_stale(generation) {
                                return;
                            }
                            if !claim(generation, &media) {
                                continue;
                            }
                            let _ = std::thread::Builder::new()
                                .name("prefetch-media".into())
                                .spawn(move || {
                                    let mut guard = SlotFinishGuard {
                                        generation,
                                        url: media.clone(),
                                        done: false,
                                    };
                                    if is_stale(generation) {
                                        return;
                                    }
                                    let body = fetch_bytes(&media);
                                    guard.done = true;
                                    finish(generation, &media, body);
                                });
                        }
                    });
            }
        });
}

fn opening_media(text: &str, start: f64) -> Vec<String> {
    let mut out = Vec::new();
    let mut segments = 0usize;
    let mut first = true;
    let mut at = 0.0;
    let mut duration = 0.0;
    for line in text.lines().map(str::trim) {
        if line.starts_with("#EXT-X-MAP:") {
            out.extend(hls_attr(line, "URI"));
        } else if let Some(d) = line.strip_prefix("#EXTINF:") {
            duration = d
                .split(',')
                .next()
                .and_then(|d| d.trim().parse::<f64>().ok())
                .unwrap_or(0.0);
        } else if !line.is_empty() && !line.starts_with('#') {
            let end = at + duration;
            at = end;
            if end <= start {
                if std::mem::take(&mut first) {
                    out.push(line.to_owned());
                }
                continue;
            }
            first = false;
            out.push(line.to_owned());
            segments += 1;
            if segments == OPENING_SEGMENTS {
                break;
            }
        }
    }
    out
}

fn rendition_uris(selected: &str) -> Vec<String> {
    selected
        .lines()
        .filter_map(|line| {
            if line.starts_with("#EXT-X-MEDIA:") {
                hls_attr(line, "URI")
            } else if !line.is_empty() && !line.starts_with('#') {
                Some(line.trim().to_owned())
            } else {
                None
            }
        })
        .collect()
}

fn claim(generation: u64, url: &str) -> bool {
    let mut o = OPENING.lock();
    let Some(o) = o
        .as_mut()
        .filter(|o| o.generation == generation && o.bytes < OPENING_LIMIT)
    else {
        return false;
    };
    if o.slots.contains_key(url) {
        return false;
    }
    o.slots.insert(url.to_owned(), Slot::Pending);
    true
}

fn finish(generation: u64, url: &str, body: Option<Body>) {
    let mut o = OPENING.lock();
    if let Some(o) = o.as_mut().filter(|o| o.generation == generation) {
        let slot = match body {
            Some(b) if o.bytes + b.0.len() <= OPENING_LIMIT => {
                o.bytes += b.0.len();
                Slot::Ready(b)
            }
            _ => Slot::Failed,
        };
        o.slots.insert(url.to_owned(), slot);
    }
    drop(o);
    OPENING_READY.notify_all();
}

fn take_opening(url: &str) -> Option<Body> {
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut o = OPENING.lock();
    loop {
        let state = o.as_mut()?;
        if state
            .created_at
            .is_some_and(|t| t.elapsed() > Duration::from_secs(60))
        {
            state.slots.retain(|_, slot| matches!(slot, Slot::Pending));
            state.bytes = 0;
            state.created_at = None;
        }
        match state.slots.get(url)? {
            Slot::Pending => {}
            Slot::Failed => return None,
            Slot::Ready(_) => {
                let Some(Slot::Ready(body)) = state.slots.remove(url) else {
                    return None;
                };
                state.bytes = state.bytes.saturating_sub(body.0.len());
                debug!(bytes = body.0.len(), "proxy opening prefetch hit");
                return Some(body);
            }
        }
        if OPENING_READY.wait_until(&mut o, deadline).timed_out() {
            return None;
        }
    }
}

fn fetch_text(url: &str) -> Option<Arc<str>> {
    let (body, _) = fetch_bytes(url)?;
    let text: Arc<str> = std::str::from_utf8(&body).ok()?.into();
    if text.lines().any(|l| l.trim() == "#EXT-X-ENDLIST") {
        remember_vod_playlist(url, text.clone());
    }
    Some(text)
}

fn fetch_bytes(url: &str) -> Option<Body> {
    for attempt in 0..3u64 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(300 * attempt));
        }
        let Ok(mut r) = proxy_agent()
            .get(url)
            .header("User-Agent", BROWSER_UA)
            .call()
        else {
            continue;
        };
        if r.status().as_u16() >= 400 {
            continue;
        }
        let mime: Arc<str> = r
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .into();
        if let Ok(body) = r.body_mut().with_config().limit(32 << 20).read_to_vec() {
            return Some((body.into(), mime));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_and_url_validation() {
        let t = "0123abcd";
        assert_eq!(strip_token("/0123abcd/s/5", t), Some("/s/5"));
        assert_eq!(strip_token("/s/5", t), None);
        assert_eq!(strip_token("/0123abce/s/5", t), None);
        assert!(is_googlevideo_url(
            "https://rr1---sn-abc.googlevideo.com/videoplayback?id=1"
        ));
        assert!(!is_googlevideo_url(
            "http://rr1---sn-abc.googlevideo.com/videoplayback"
        ));
        assert!(!is_googlevideo_url("https://evil.com/googlevideo.com"));
        assert!(
            playlist_url("https://manifest.googlevideo.com/a/b", "file:///etc/passwd").is_none()
        );
        assert_eq!(
            sanitize_header_val("video/mp4\r\nX-Injected: 1"),
            "video/mp4X-Injected: 1"
        );
    }

    #[test]
    fn opening_media_takes_init_and_segments() {
        let pl = "#EXTM3U\n\
            #EXT-X-MAP:URI=\"init.mp4\"\n\
            #EXTINF:5.0,\ns0.ts\n\
            #EXTINF:5.0,\ns1.ts\n\
            #EXTINF:5.0,\ns2.ts\n\
            #EXTINF:5.0,\ns3.ts\n\
            #EXTINF:5.0,\ns4.ts\n\
            #EXT-X-ENDLIST\n";
        assert_eq!(
            opening_media(pl, 0.0),
            ["init.mp4", "s0.ts", "s1.ts", "s2.ts"]
        );
        assert_eq!(
            opening_media(pl, 12.0),
            ["init.mp4", "s0.ts", "s2.ts", "s3.ts", "s4.ts"]
        );
    }

    #[test]
    fn select_master_picks_single_variant_and_audio() {
        let master = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",DEFAULT=YES,URI=\"audio_en.m3u8\"\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Spanish\",DEFAULT=NO,URI=\"audio_es.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=1280x720,AUDIO=\"a\"\n\
            720.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=4000,RESOLUTION=1920x1080,AUDIO=\"a\"\n\
            1080.m3u8\n";
        let out = select_master(master, 720, None).unwrap_or_default();
        assert!(out.contains("720.m3u8"));
        assert!(!out.contains("1080.m3u8"));
        assert!(out.contains("audio_en.m3u8"));
        assert!(!out.contains("audio_es.m3u8"));
    }

    #[test]
    fn requests_the_next_range_before_the_first_body_finishes() {
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("{e}"));
        let total = FIRST_CHUNK + 3;
        let p = proxy().unwrap_or_else(|| panic!("proxy"));
        let addr = upstream.local_addr().unwrap_or_else(|e| panic!("{e}"));
        let url = format!("http://{addr}/data");
        let id = register(p, &url, Some(total), "application/octet-stream", None);
        let server = std::thread::spawn(move || {
            let (mut first, _) = upstream.accept().unwrap_or_else(|e| panic!("{e}"));
            first.set_read_timeout(Some(Duration::from_secs(3))).ok();
            let mut req1 = String::new();
            let mut r1 = BufReader::new(&first);
            while !req1.ends_with("\r\n\r\n") {
                let _ = r1.read_line(&mut req1);
            }
            assert!(
                req1.to_ascii_lowercase()
                    .contains(&format!("range: bytes=0-{}", FIRST_CHUNK - 1))
            );
            let _ = write!(
                first,
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {FIRST_CHUNK}\r\nConnection: close\r\n\r\n"
            );
            upstream.set_nonblocking(true).ok();
            let deadline = Instant::now() + Duration::from_secs(3);
            let second = loop {
                match upstream.accept() {
                    Ok((socket, _)) => break Some(socket),
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break None,
                }
            };
            let Some(mut second) = second else {
                return false;
            };
            let _ = write!(
                second,
                "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nConnection: close\r\n\r\nend"
            );
            let _ = first.write_all(&vec![b'a'; FIRST_CHUNK as usize]);
            true
        });
        let mut client =
            TcpStream::connect(("127.0.0.1", p.port)).unwrap_or_else(|e| panic!("{e}"));
        client.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let _ = write!(
            client,
            "GET /{}/s/{id} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            p.token
        );
        let mut result = Vec::new();
        let _ = client.read_to_end(&mut result);
        assert!(server.join().unwrap_or(false));
        let body = result
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|i| i + 4)
            .unwrap_or(0);
        assert_eq!(result.len() - body, total as usize);
        assert!(result.ends_with(b"end"));
    }

    #[test]
    fn cache_tags_ignore_signed_url_parts() {
        let inf = "#EXT-X-STREAM-INF:BANDWIDTH=4000,RESOLUTION=1920x1080,CODECS=\"avc1\"";
        let a = "https://manifest.googlevideo.com/api/manifest/hls_playlist/expire/111/ei/x/ip/1.2.3.4/itag/137/sig/AAA/file/index.m3u8";
        let b = "https://manifest.googlevideo.com/api/manifest/hls_playlist/expire/222/ei/y/ip/5.6.7.8/itag/137/sig/BBB/file/index.m3u8";
        let c = "https://manifest.googlevideo.com/api/manifest/hls_playlist/expire/222/ei/y/ip/5.6.7.8/itag/299/sig/BBB/file/index.m3u8";
        assert_eq!(stable_tag(inf, a), stable_tag(inf, b));
        assert_ne!(stable_tag(inf, a), stable_tag(inf, c));
        let media = |u: &str| {
            format!("#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",URI=\"{u}\"")
        };
        assert_eq!(stable_tag(&media(a), a), stable_tag(&media(b), b));
        assert_eq!(
            uri_itag("https://x/videoplayback?itag=140&sig=1"),
            Some("140")
        );
        assert_eq!(uri_itag("https://x/a.m3u8"), None);
    }

    #[test]
    fn register_reuses_ids_per_url_and_disk_key() {
        let p = proxy().unwrap_or_else(|| panic!("proxy"));
        let a = register(p, "https://example.com/reuse.m3u8", None, HLS, None);
        let b = register(p, "https://example.com/reuse.m3u8", None, HLS, None);
        let dk = DiskKey {
            video_id: "dQw4w9WgXcQ".into(),
            key: "v720_0001".into(),
            time_range: None,
        };
        let c = register(p, "https://example.com/reuse.m3u8", None, HLS, Some(dk));
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn segment_cache_retains_and_evicts_lru() {
        *SEGMENT_CACHE.lock() = None;
        let a = Arc::<[u8]>::from(vec![1u8; 6]);
        let b = Arc::<[u8]>::from(vec![2u8; 6]);
        let c = Arc::<[u8]>::from(vec![3u8; 6]);
        segment_cache_put_with_limit("https://example.com/a.m4s", a, "video/mp4".into(), 12);
        segment_cache_put_with_limit("https://example.com/b.m4s", b, "video/mp4".into(), 12);
        // Touch `a` so `b` becomes least-recently-used.
        assert!(segment_cache_get("https://example.com/a.m4s").is_some());
        segment_cache_put_with_limit("https://example.com/c.m4s", c, "video/mp4".into(), 12);
        assert!(segment_cache_get("https://example.com/a.m4s").is_some());
        assert!(segment_cache_get("https://example.com/b.m4s").is_none());
        assert!(segment_cache_get("https://example.com/c.m4s").is_some());
        *SEGMENT_CACHE.lock() = None;
    }

    #[test]
    fn pass_resumes_on_premature_eof_and_caches_complete_segment() {
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("{e}"));
        let addr = upstream.local_addr().unwrap_or_else(|e| panic!("{e}"));
        let url = format!("http://{addr}/premature-eof-resume.m4s");
        let p = proxy().unwrap_or_else(|| panic!("proxy"));
        let id = register(p, &url, None, PASS, None);

        let server = std::thread::spawn(move || {
            // First request: advertise 10 bytes, close after 5 bytes.
            let (mut c1, _) = upstream.accept().unwrap_or_else(|e| panic!("{e}"));
            let mut req1 = String::new();
            let mut r1 = BufReader::new(&c1);
            while !req1.ends_with("\r\n\r\n") {
                let _ = r1.read_line(&mut req1);
            }
            let _ = write!(
                c1,
                "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhello"
            );
            drop(c1);

            // Second request: Range bytes=5-9, send remaining 5 bytes.
            let (mut c2, _) = upstream.accept().unwrap_or_else(|e| panic!("{e}"));
            let mut req2 = String::new();
            let mut r2 = BufReader::new(&c2);
            while !req2.ends_with("\r\n\r\n") {
                let _ = r2.read_line(&mut req2);
            }
            assert!(req2.to_ascii_lowercase().contains("range: bytes=5-9"));
            let _ = write!(
                c2,
                "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes 5-9/10\r\nContent-Length: 5\r\nConnection: close\r\n\r\nworld"
            );
        });

        let mut client =
            TcpStream::connect(("127.0.0.1", p.port)).unwrap_or_else(|e| panic!("{e}"));
        client.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let _ = write!(
            client,
            "GET /{}/p/{id}.m4s HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            p.token
        );
        let mut result = Vec::new();
        let _ = client.read_to_end(&mut result);
        let _ = server.join();
        let body_start = result
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|i| i + 4)
            .unwrap_or(0);
        assert_eq!(&result[body_start..], b"helloworld");
        let cached = segment_cache_get(&url);
        assert_eq!(
            cached.as_ref().map(|(b, _)| b.as_ref()),
            Some(b"helloworld".as_slice())
        );
    }

    #[test]
    fn pass_does_not_cache_truncated_segment_on_permanent_failure() {
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("{e}"));
        let addr = upstream.local_addr().unwrap_or_else(|e| panic!("{e}"));
        let url = format!("http://{addr}/premature-eof-fail.m4s");
        let p = proxy().unwrap_or_else(|| panic!("proxy"));
        let id = register(p, &url, None, PASS, None);

        let server = std::thread::spawn(move || {
            // First request: advertise 10 bytes, close after 5 bytes.
            if let Ok((mut c1, _)) = upstream.accept() {
                let mut req = String::new();
                let mut r = BufReader::new(&c1);
                while !req.ends_with("\r\n\r\n") {
                    let _ = r.read_line(&mut req);
                }
                let _ = write!(
                    c1,
                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 10\r\nConnection: close\r\n\r\nhello"
                );
            }
            // All 3 retry attempts in open_pass return 500.
            for _ in 0..3 {
                if let Ok((mut c, _)) = upstream.accept() {
                    let mut req = String::new();
                    let mut r = BufReader::new(&c);
                    while !req.ends_with("\r\n\r\n") {
                        let _ = r.read_line(&mut req);
                    }
                    let _ = write!(
                        c,
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                }
            }
        });

        let mut client =
            TcpStream::connect(("127.0.0.1", p.port)).unwrap_or_else(|e| panic!("{e}"));
        client.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let _ = write!(
            client,
            "GET /{}/p/{id}.m4s HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            p.token
        );
        let mut result = Vec::new();
        let _ = client.read_to_end(&mut result);
        let _ = server.join();
        assert!(segment_cache_get(&url).is_none());
    }
}

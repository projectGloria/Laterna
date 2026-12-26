//! Native YouTube Innertube resolver (visionOS -> iOS -> Android),
//! returning playable HLS/muxed streams, storyboards, and captions in ~150-300 ms
//! without spawning yt-dlp.

use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Value, json};
use url::Url;

use super::http;
use super::info::{Quality, QualityKind, Storyboard, StreamInfo, Subtitle};
use super::proxy;

const WEB_VERSION: &str = "2.20251120.01.00";
const VISION_VERSION: &str = "1.02";
const VISION_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const IOS_VERSION: &str = "20.10.4";
const IOS_UA: &str =
    "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";
const ANDROID_VERSION: &str = "20.10.38";
const ANDROID_UA: &str = "com.google.android.youtube/20.10.38 (Linux; U; Android 11) gzip";

static VISITOR_DATA: Mutex<Option<(String, Instant)>> = Mutex::new(None);
static IOS_VISITOR: Mutex<String> = Mutex::new(String::new());

/// Extracts an 11-character YouTube video ID from standard watch, short, live, embed, or Shorts URLs.
pub fn extract_video_id(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let host = host
        .strip_prefix("www.")
        .or_else(|| host.strip_prefix("m."))
        .or_else(|| host.strip_prefix("music."))
        .unwrap_or(&host);

    let candidate = if host == "youtu.be" {
        parsed.path_segments()?.find(|seg| !seg.is_empty())?
    } else if host == "youtube.com" || host == "youtube-nocookie.com" {
        let mut segments = parsed.path_segments()?;
        let first = segments.next().unwrap_or("");
        if first == "watch" || first.is_empty() {
            return parsed
                .query_pairs()
                .find(|(k, _)| k == "v")
                .map(|(_, v)| v.into_owned())
                .filter(|id| is_valid_video_id(id));
        } else if matches!(first, "shorts" | "live" | "embed" | "v") {
            segments.find(|seg| !seg.is_empty())?
        } else {
            return None;
        }
    } else {
        return None;
    };

    is_valid_video_id(candidate).then(|| candidate.to_owned())
}

fn is_valid_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Canonical YouTube watch URL used as the cache & history key.
pub fn canonical_url(video_id: &str) -> String {
    format!("https://www.youtube.com/watch?v={video_id}")
}

fn visitor_data() -> Option<String> {
    if let Some((cached, at)) = VISITOR_DATA.lock().clone()
        && at.elapsed() < Duration::from_secs(6 * 3600)
    {
        return Some(cached);
    }
    let body = json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": WEB_VERSION,
                "hl": "en",
                "gl": "US"
            }
        }
    });
    let resp = http::post_json(
        "https://www.youtube.com/youtubei/v1/visitor_id?prettyPrint=false",
        &body,
        &[],
    )
    .ok()?;
    let vd = resp
        .pointer("/responseContext/visitorData")
        .and_then(Value::as_str)?
        .to_owned();
    *VISITOR_DATA.lock() = Some((vd.clone(), Instant::now()));
    Some(vd)
}

/// Resolves a YouTube video via native Innertube clients: visionOS -> iOS -> Android.
pub fn resolve_youtube(video_id: &str, original_url: &str) -> Result<StreamInfo, String> {
    let mut errors = Vec::new();
    match visionos(video_id, original_url) {
        Ok(info) => return Ok(info),
        Err(err) => errors.push(err),
    }
    match ios(video_id, original_url) {
        Ok(info) => return Ok(info),
        Err(err) => errors.push(err),
    }
    match android(video_id, original_url) {
        Ok(info) => return Ok(info),
        Err(err) => errors.push(err),
    }
    Err(errors.join(" | "))
}

struct HlsClient {
    label: &'static str,
    source: &'static str,
    id: &'static str,
    version: &'static str,
    ua: &'static str,
    client: Value,
    use_visitor: bool,
}

fn visionos(video_id: &str, original_url: &str) -> Result<StreamInfo, String> {
    hls_client(
        video_id,
        original_url,
        HlsClient {
            label: "visionOS",
            source: "visionos",
            id: "101",
            version: VISION_VERSION,
            ua: VISION_UA,
            client: json!({
                "clientName": "VISIONOS",
                "clientVersion": VISION_VERSION,
                "deviceMake": "Apple",
                "deviceModel": "RealityDevice17,1",
                "osName": "visionOS",
                "osVersion": "26.5.23O471",
            }),
            use_visitor: true,
        },
    )
}

fn ios(video_id: &str, original_url: &str) -> Result<StreamInfo, String> {
    hls_client(
        video_id,
        original_url,
        HlsClient {
            label: "iOS",
            source: "ios",
            id: "5",
            version: IOS_VERSION,
            ua: IOS_UA,
            client: json!({
                "clientName": "IOS",
                "clientVersion": IOS_VERSION,
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "osName": "iPhone",
                "osVersion": "18.3.2.22D82",
            }),
            use_visitor: false,
        },
    )
}

fn hls_client(video_id: &str, original_url: &str, c: HlsClient) -> Result<StreamInfo, String> {
    let call = |vd: &str| -> Result<Value, String> {
        let mut client = c.client.clone();
        client["userAgent"] = json!(c.ua);
        client["hl"] = json!("en");
        client["gl"] = json!("US");
        if !vd.is_empty() {
            client["visitorData"] = json!(vd);
        }
        let body = json!({
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true,
            "context": { "client": client }
        });
        let mut headers = vec![
            ("User-Agent", c.ua),
            ("X-YouTube-Client-Name", c.id),
            ("X-YouTube-Client-Version", c.version),
            ("Origin", "https://www.youtube.com"),
        ];
        if !vd.is_empty() {
            headers.push(("X-Goog-Visitor-Id", vd));
        }
        let resp = http::post_json(
            "https://www.youtube.com/youtubei/v1/player?prettyPrint=false",
            &body,
            &headers,
        )?;
        if let Some(err) = playability_error(&resp, c.label) {
            return Err(err);
        }
        Ok(resp)
    };

    let resp = if c.use_visitor {
        call(&visitor_data().unwrap_or_default())?
    } else {
        let kept = IOS_VISITOR.lock().clone();
        let candidates = if kept.is_empty() {
            vec![String::new(), String::new(), String::new()]
        } else {
            vec![kept, String::new(), String::new()]
        };
        let mut chosen = None;
        let mut last_err: Option<String> = None;
        for vd in candidates {
            let r = match call(&vd) {
                Ok(r) => r,
                Err(err) => {
                    if !vd.is_empty() {
                        IOS_VISITOR.lock().clear();
                    }
                    // Deterministic playability errors (private, unavailable, age-restricted)
                    // won't succeed on retry.
                    let is_playability = err.contains("UNPLAYABLE")
                        || err.contains("LOGIN_REQUIRED")
                        || err.contains("ERROR:")
                        || err.contains("unavailable")
                        || err.contains("private");
                    last_err = Some(err);
                    if is_playability {
                        break;
                    }
                    continue;
                }
            };
            if r.pointer("/streamingData/hlsManifestUrl").is_some() {
                if vd.is_empty()
                    && let Some(new_vd) = r
                        .pointer("/responseContext/visitorData")
                        .and_then(Value::as_str)
                {
                    *IOS_VISITOR.lock() = new_vd.to_owned();
                }
                chosen = Some(r);
                break;
            }
            if !vd.is_empty() {
                IOS_VISITOR.lock().clear();
            }
            chosen = Some(r);
        }
        chosen.ok_or_else(|| last_err.unwrap_or_else(|| format!("{}: no response", c.label)))?
    };

    let hls_url = resp
        .pointer("/streamingData/hlsManifestUrl")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("{}: no HLS manifest", c.label))?;

    let is_live = resp
        .pointer("/videoDetails/isLive")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let master_text = http::get_text(&hls_url)?;
    if !is_live && master_text.contains("#EXT-X-STREAM-INF:") {
        proxy::remember_vod_playlist(&hls_url, master_text.as_str().into());
    }
    let has_audio_rendition = master_text
        .lines()
        .any(|l| l.trim_start().starts_with("#EXT-X-MEDIA") && l.contains("TYPE=AUDIO"));
    let (mut qualities, audio_tracks) = parse_hls_master(&master_text, &hls_url);
    if qualities.is_empty() {
        return Err(format!("{}: empty HLS master playlist", c.label));
    }
    if has_audio_rendition {
        qualities.push(Quality {
            label: "Audio only".to_owned(),
            height: None,
            url: hls_url.clone(),
            kind: QualityKind::AudioOnly,
            content_length: None,
            mime: Some("audio/hls".to_owned()),
            codecs: None,
        });
    }

    Ok(build_stream_info(
        &resp,
        video_id,
        original_url,
        qualities,
        None,
        None,
        None,
        Some(hls_url),
        audio_tracks,
        c.source,
    ))
}

fn android(video_id: &str, original_url: &str) -> Result<StreamInfo, String> {
    let vd = visitor_data().unwrap_or_default();
    let body = json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "context": {
            "client": {
                "clientName": "ANDROID",
                "clientVersion": ANDROID_VERSION,
                "androidSdkVersion": 30,
                "osName": "Android",
                "osVersion": "11",
                "hl": "en",
                "gl": "US",
                "visitorData": vd
            }
        }
    });
    let resp = http::post_json(
        "https://www.youtube.com/youtubei/v1/player?prettyPrint=false",
        &body,
        &[
            ("User-Agent", ANDROID_UA),
            ("X-YouTube-Client-Name", "3"),
            ("X-YouTube-Client-Version", ANDROID_VERSION),
            ("X-Goog-Visitor-Id", &vd),
        ],
    )?;
    if let Some(err) = playability_error(&resp, "Android") {
        return Err(err);
    }

    let mut qualities = Vec::new();
    if let Some(formats) = resp
        .pointer("/streamingData/formats")
        .and_then(Value::as_array)
    {
        for f in formats {
            let Some(url) = f.get("url").and_then(Value::as_str) else {
                continue;
            };
            let height = f.get("height").and_then(Value::as_u64).map(|h| h as u32);
            let fps = f.get("fps").and_then(Value::as_u64).unwrap_or(0);
            let label = match height {
                Some(h) if fps > 30 => format!("{h}p{fps}"),
                Some(h) => format!("{h}p"),
                None => "Default".to_owned(),
            };
            let content_length = f
                .get("contentLength")
                .and_then(Value::as_str)
                .and_then(|s| s.parse().ok());
            qualities.push(Quality {
                label,
                height,
                url: url.to_owned(),
                kind: QualityKind::Muxed,
                content_length,
                mime: Some("video/mp4".to_owned()),
                codecs: None,
            });
        }
    }
    qualities.sort_by_key(|q| std::cmp::Reverse(q.height));
    if qualities.is_empty() {
        return Err("Android: no playable muxed formats".to_owned());
    }

    Ok(build_stream_info(
        &resp,
        video_id,
        original_url,
        qualities,
        None,
        None,
        None,
        None,
        Vec::new(),
        "android",
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_stream_info(
    resp: &Value,
    video_id: &str,
    original_url: &str,
    qualities: Vec<Quality>,
    audio: Option<String>,
    audio_content_length: Option<u64>,
    audio_mime: Option<String>,
    hls_master_url: Option<String>,
    hls_audio_tracks: Vec<String>,
    source: &'static str,
) -> StreamInfo {
    let vd = resp.get("videoDetails");
    let title = vd
        .and_then(|v| v.get("title"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(original_url)
        .to_owned();
    let channel = vd
        .and_then(|v| v.get("author"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let channel_id = vd
        .and_then(|v| v.get("channelId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let is_live = vd
        .and_then(|v| v.get("isLive"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let length_secs = vd
        .and_then(|v| v.get("lengthSeconds"))
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);

    let subtitles = parse_captions(resp);
    let storyboard = resp
        .pointer("/storyboards/playerStoryboardSpecRenderer/spec")
        .and_then(Value::as_str)
        .and_then(|spec| parse_storyboard(spec, length_secs));
    let thumbnail = Some(format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"));

    StreamInfo {
        page_url: canonical_url(video_id),
        title,
        channel,
        channel_id,
        is_live,
        qualities,
        audio,
        audio_content_length,
        audio_mime,
        subtitles,
        storyboard,
        thumbnail,
        user_agent: None,
        referer: None,
        hls_master_url,
        hls_audio_tracks,
        best_height: best_height(resp),
        source,
    }
}

/// The largest of the separate files, which go beyond what the playlists offer.
fn best_height(resp: &Value) -> Option<u32> {
    let side = |format: &Value, name: &str| u32::try_from(format.get(name)?.as_u64()?).ok();
    resp.pointer("/streamingData/adaptiveFormats")?
        .as_array()?
        .iter()
        .filter_map(|format| {
            Some(quality_class(
                side(format, "width")?,
                side(format, "height")?,
            ))
        })
        .max()
}

fn playability_error(resp: &Value, label: &str) -> Option<String> {
    let status = resp
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if status == "OK" {
        return None;
    }
    let reason = resp
        .pointer("/playabilityStatus/reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let detail = match (status.is_empty(), reason.is_empty()) {
        (_, true) => status.to_owned(),
        (true, false) => reason.to_owned(),
        (false, false) if reason.eq_ignore_ascii_case(status) => reason.to_owned(),
        (false, false) => format!("{reason} ({status})"),
    };
    Some(format!("{label}: {detail}"))
}

fn parse_captions(resp: &Value) -> Vec<Subtitle> {
    let mut out = Vec::new();
    let Some(tracks) = resp
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
    else {
        return out;
    };
    for t in tracks {
        let Some(base_url) = t.get("baseUrl").and_then(Value::as_str) else {
            continue;
        };
        if base_url.is_empty() {
            continue;
        }
        let lang = t
            .get("languageCode")
            .and_then(Value::as_str)
            .unwrap_or("und")
            .to_owned();
        let automatic = t.get("kind").and_then(Value::as_str) == Some("asr");
        let name = t
            .pointer("/name/simpleText")
            .and_then(Value::as_str)
            .or_else(|| t.pointer("/name/runs/0/text").and_then(Value::as_str))
            .unwrap_or(&lang)
            .to_owned();
        let url = format!("{}&fmt=vtt", base_url.replace("&fmt=srv3", ""));
        out.push(Subtitle {
            language: lang,
            name: if automatic {
                format!("{name} (automatic)")
            } else {
                name
            },
            url,
            automatic,
        });
    }
    out
}

/// Parses `base|w#h#count#cols#rows#interval#name#sigh|...` into Laterna's `Storyboard`.
pub fn parse_storyboard(spec: &str, duration_secs: f64) -> Option<Storyboard> {
    let mut parts = spec.split('|');
    let base = parts.next()?;
    let levels: Vec<&str> = parts.collect();
    let (level_idx, level) = levels.iter().enumerate().next_back()?;
    let fields: Vec<&str> = level.split('#').collect();
    if fields.len() < 8 {
        return None;
    }
    let tile_width: u32 = fields[0].parse().ok()?;
    let tile_height: u32 = fields[1].parse().ok()?;
    let count: u32 = fields[2].parse().ok()?;
    let columns: u32 = fields[3].parse().ok()?;
    let rows: u32 = fields[4].parse().ok()?;
    let interval_ms: u64 = fields[5].parse().ok()?;
    if tile_width == 0
        || tile_height == 0
        || tile_width > 1024
        || tile_height > 1024
        || columns == 0
        || rows == 0
        || count == 0
    {
        return None;
    }
    let tile_seconds = if interval_ms > 0 {
        interval_ms as f64 / 1000.0
    } else if duration_secs > 0.0 {
        duration_secs / f64::from(count)
    } else {
        2.0
    };
    let per_fragment = columns.checked_mul(rows).filter(|&n| n > 0 && n <= 1024)?;
    let fragment_count = count.div_ceil(per_fragment).max(1);
    if fragment_count > 2000 {
        return None;
    }
    let expanded = base
        .replace("$L", &level_idx.to_string())
        .replace("$N", fields[6]);
    let sep = if expanded.contains('?') { '&' } else { '?' };
    let template = format!("{expanded}{sep}sigh={}", fields[7]);
    let fragments = (0..fragment_count)
        .map(|m| template.replace("$M", &m.to_string()))
        .collect();
    Some(Storyboard {
        tile_width,
        tile_height,
        columns,
        rows,
        tile_seconds,
        fragments,
    })
}

/// Maps `(width, height)` to standard YouTube quality tiers (`1080`, `720`, etc.).
pub fn quality_class(width: u32, height: u32) -> u32 {
    if width == 0 && height == 0 {
        return 0;
    }
    const LADDER: [u32; 9] = [144, 240, 360, 480, 720, 1080, 1440, 2160, 4320];
    let (short, long) = (width.min(height), width.max(height));
    let eq = if width == 0 {
        height
    } else {
        short.max(long * 9 / 16)
    };
    LADDER
        .iter()
        .copied()
        .min_by_key(|l| (*l as i64 - eq as i64).abs())
        .unwrap_or(eq)
}

/// Parses an HLS master playlist into Laterna's `Quality` list (keeping HDR variants)
/// and audio rendition names.
pub fn parse_hls_master(text: &str, master_url: &str) -> (Vec<Quality>, Vec<String>) {
    let mut best_by_tier: Vec<(u32, u32, u64, Quality)> = Vec::new();
    let mut audio_tracks: Vec<String> = Vec::new();
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());

    while let Some(line) = lines.next() {
        if line.starts_with("#EXT-X-MEDIA") && line.contains("TYPE=AUDIO") {
            if let Some(name) = hls_attr(line, "NAME")
                && !audio_tracks.iter().any(|existing| existing == &name)
            {
                audio_tracks.push(name);
            }
            continue;
        }
        if !line.starts_with("#EXT-X-STREAM-INF") {
            continue;
        }
        let Some(uri) = lines.next() else {
            break;
        };
        if uri.starts_with('#') {
            continue;
        }
        let (w, h) = hls_attr(line, "RESOLUTION")
            .and_then(|r| {
                let (w, h) = r.split_once('x')?;
                Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
            })
            .unwrap_or((0, 0));
        let fps = hls_attr(line, "FRAME-RATE")
            .and_then(|f| f.parse::<f64>().ok())
            .unwrap_or(0.0)
            .round() as u32;
        let bandwidth = hls_attr(line, "BANDWIDTH")
            .and_then(|b| b.parse::<u64>().ok())
            .unwrap_or(0);
        let codecs = hls_attr(line, "CODECS");
        let class = quality_class(w, h);
        if class == 0 {
            continue;
        }
        let label = if fps > 30 {
            format!("{class}p{fps}")
        } else {
            format!("{class}p")
        };
        let resolved_uri = Url::parse(master_url)
            .ok()
            .and_then(|base| base.join(uri).ok())
            .map(String::from)
            .unwrap_or_else(|| uri.to_owned());

        let quality = Quality {
            label,
            height: Some(class),
            url: resolved_uri,
            kind: QualityKind::Muxed,
            content_length: None,
            mime: Some("application/vnd.apple.mpegurl".to_owned()),
            codecs,
        };

        if let Some(existing) = best_by_tier.iter_mut().find(|(c, _, _, _)| *c == class) {
            if (fps, bandwidth) > (existing.1, existing.2) {
                *existing = (class, fps, bandwidth, quality);
            }
        } else {
            best_by_tier.push((class, fps, bandwidth, quality));
        }
    }

    best_by_tier.sort_by_key(|(class, _, _, _)| std::cmp::Reverse(*class));
    let qualities = best_by_tier.into_iter().map(|(_, _, _, q)| q).collect();
    if audio_tracks.len() < 2 {
        audio_tracks.clear();
    }
    (qualities, audio_tracks)
}

pub(crate) fn hls_attr(line: &str, key: &str) -> Option<String> {
    let mut search = line;
    let needle = format!("{key}=");
    loop {
        let i = search.find(&needle)?;
        let before = search[..i].chars().last();
        let rest = &search[i + needle.len()..];
        if matches!(before, Some(':') | Some(',')) {
            return Some(match rest.strip_prefix('"') {
                Some(quoted) => quoted.split('"').next()?.to_owned(),
                None => rest.split(',').next()?.to_owned(),
            });
        }
        search = rest;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChannelVideo {
    pub id: String,
    pub title: String,
    pub url: String,
    pub thumbnail: String,
    pub duration_text: String,
    pub published_text: String,
    pub views_text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChannelPage {
    pub name: String,
    pub avatar_url: Option<String>,
    pub videos: Vec<ChannelVideo>,
}

fn channel_request(endpoint: &str, mut body: Value) -> Result<Value, String> {
    body["context"] = json!({
            "client": {
                "clientName": "WEB",
                "clientVersion": WEB_VERSION,
                "hl": "en",
                "gl": "US"
            }
    });
    http::post_json(
        &format!("https://www.youtube.com/youtubei/v1/{endpoint}?prettyPrint=false"),
        &body,
        &[
            ("X-YouTube-Client-Name", "1"),
            ("X-YouTube-Client-Version", WEB_VERSION),
            ("Origin", "https://www.youtube.com"),
        ],
    )
}

pub fn is_channel_id(id: &str) -> bool {
    id.len() == 24
        && id.starts_with("UC")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Normalizes a channel ID, handle, or YouTube channel URL for the saved list.
pub fn channel_reference(input: &str) -> Option<String> {
    let input = input.trim();
    if input.chars().any(char::is_whitespace) {
        return None;
    }
    if is_channel_id(input) {
        return Some(input.to_owned());
    }
    let handle = input.strip_prefix('@').unwrap_or(input);
    let url = if !handle.is_empty()
        && handle
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '·'))
        && !input.eq_ignore_ascii_case("youtube.com")
    {
        Url::parse(&format!("https://www.youtube.com/@{handle}")).ok()?
    } else if input.contains("://") {
        Url::parse(input).ok()?
    } else {
        Url::parse(&format!("https://{input}")).ok()?
    };
    if !matches!(url.scheme(), "http" | "https")
        || !matches!(
            url.host_str(),
            Some("youtube.com" | "www.youtube.com" | "m.youtube.com")
        )
    {
        return None;
    }
    let mut segments = url.path_segments()?;
    let first = segments.next()?;
    if first == "channel" {
        return segments
            .next()
            .filter(|id| is_channel_id(id))
            .map(str::to_owned);
    }
    if let Some(handle) = first.strip_prefix('@').filter(|handle| !handle.is_empty()) {
        return Some(format!("@{}", handle.to_ascii_lowercase()));
    }
    if matches!(first, "c" | "user") {
        let name = segments.next().filter(|name| !name.is_empty())?;
        return Some(format!("/{first}/{name}"));
    }
    None
}

pub fn resolve_channel_id(channel: &str) -> Result<String, String> {
    if is_channel_id(channel) {
        return Ok(channel.to_owned());
    }
    if let Some(video_id) = extract_video_id(channel) {
        let response = channel_request("next", json!({ "videoId": video_id }))?;
        return response
            .pointer("/contents/twoColumnWatchNextResults/results/results/contents")
            .and_then(Value::as_array)
            .and_then(|items| items.iter().find_map(|item| {
                item.pointer("/videoSecondaryInfoRenderer/owner/videoOwnerRenderer/navigationEndpoint/browseEndpoint/browseId")
                    .and_then(Value::as_str)
                    .filter(|id| is_channel_id(id))
            }))
            .map(str::to_owned)
            .ok_or_else(|| "Could not find the channel for this YouTube video".to_owned());
    }
    let url = format!(
        "https://www.youtube.com/{}",
        channel.trim_start_matches('/')
    );
    let response = channel_request("navigation/resolve_url", json!({ "url": url }))?;
    response
        .pointer("/endpoint/browseEndpoint/browseId")
        .and_then(Value::as_str)
        .filter(|id| is_channel_id(id))
        .map(str::to_owned)
        .ok_or_else(|| "YouTube channel not found".to_owned())
}

/// Fetches the latest videos from the Videos tab via Innertube.
pub fn fetch_channel_videos(channel: &str) -> Result<ChannelPage, String> {
    let id = resolve_channel_id(channel)?;
    let response = channel_request(
        "browse",
        json!({
            "browseId": id,
            "params": "EgZ2aWRlb3PyBgQKAjoA"
        }),
    )?;
    Ok(parse_channel_videos(&response))
}

pub fn fetch_channel_profile(id: &str) -> Result<(String, Option<String>), String> {
    let response = channel_request("browse", json!({ "browseId": id }))?;
    let title = channel_title(&response).ok_or("YouTube returned no channel title")?;
    Ok((title.to_owned(), extract_avatar_url(&response)))
}

fn channel_title(resp: &Value) -> Option<&str> {
    resp.pointer("/metadata/channelMetadataRenderer/title")
        .and_then(Value::as_str)
        .or_else(|| {
            resp.pointer("/header/pageHeaderRenderer/pageTitle")
                .and_then(Value::as_str)
        })
        .or_else(|| {
            resp.pointer("/header/c4TabbedHeaderRenderer/title")
                .and_then(Value::as_str)
        })
        .filter(|title| !title.is_empty())
}

pub fn parse_channel_videos(resp: &Value) -> ChannelPage {
    let name = channel_title(resp).unwrap_or("Channel").to_owned();
    let avatar_url = extract_avatar_url(resp);

    let mut videos = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Some(contents) = resp.get("contents") {
        collect_channel_videos(contents, &mut videos, &mut seen);
    }
    ChannelPage {
        name,
        avatar_url,
        videos,
    }
}

fn extract_avatar_url(resp: &Value) -> Option<String> {
    let sources = [
        "/metadata/channelMetadataRenderer/avatar/thumbnails",
        "/header/pageHeaderRenderer/content/pageHeaderViewModel/image/decoratedAvatarViewModel/avatar/avatarViewModel/image/sources",
        "/header/c4TabbedHeaderRenderer/avatar/thumbnails",
    ]
    .into_iter()
    .find_map(|ptr| {
        resp.pointer(ptr)
            .and_then(Value::as_array)
            .filter(|arr| !arr.is_empty())
    })?;

    let mut best_ge_64: Option<(u64, &str)> = None;
    let mut fallback: Option<&str> = None;
    for entry in sources {
        let Some(url) = entry.get("url").and_then(Value::as_str) else {
            continue;
        };
        if url.is_empty() {
            continue;
        }
        fallback = Some(url);
        if let Some(w) = entry.get("width").and_then(Value::as_u64)
            && w >= 64
            && best_ge_64.is_none_or(|(best_w, _)| w < best_w)
        {
            best_ge_64 = Some((w, url));
        }
    }
    let chosen = best_ge_64.map(|(_, url)| url).or(fallback)?;
    Some(if chosen.starts_with("//") {
        format!("https:{chosen}")
    } else {
        chosen.to_owned()
    })
}

fn collect_channel_videos(
    value: &Value,
    out: &mut Vec<ChannelVideo>,
    seen: &mut std::collections::HashSet<String>,
) {
    if out.len() >= 30 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if out.len() >= 30 {
                    return;
                }
                if k == "videoRenderer" || k == "gridVideoRenderer" {
                    if let Some(video) = parse_channel_video_renderer(v)
                        && seen.insert(video.id.clone())
                    {
                        out.push(video);
                    }
                } else if k == "lockupViewModel" {
                    if let Some(video) = parse_lockup_view_model(v)
                        && seen.insert(video.id.clone())
                    {
                        out.push(video);
                    }
                } else if !matches!(
                    k.as_str(),
                    "frameworkUpdates"
                        | "topbar"
                        | "header"
                        | "menu"
                        | "onResponseReceivedCommands"
                ) {
                    collect_channel_videos(v, out, seen);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if out.len() >= 30 {
                    return;
                }
                collect_channel_videos(item, out, seen);
            }
        }
        _ => {}
    }
}

fn parse_channel_video_renderer(r: &Value) -> Option<ChannelVideo> {
    let id = r.get("videoId").and_then(Value::as_str)?.to_owned();
    if !is_valid_video_id(&id) {
        return None;
    }
    let title = extract_yt_text(r.get("title")?)?;
    let duration_text = r
        .get("lengthText")
        .and_then(extract_yt_text)
        .unwrap_or_default();
    let published_text = r
        .get("publishedTimeText")
        .and_then(extract_yt_text)
        .unwrap_or_default();
    let views_text = r
        .get("shortViewCountText")
        .or_else(|| r.get("viewCountText"))
        .and_then(extract_yt_text)
        .unwrap_or_default();
    Some(ChannelVideo {
        url: canonical_url(&id),
        thumbnail: format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"),
        id,
        title,
        duration_text,
        published_text,
        views_text,
    })
}

fn parse_lockup_view_model(v: &Value) -> Option<ChannelVideo> {
    if let Some(ct) = v.get("contentType").and_then(Value::as_str)
        && ct != "LOCKUP_CONTENT_TYPE_VIDEO"
    {
        return None;
    }

    let id = v.get("contentId").and_then(Value::as_str)?.to_owned();
    if !is_valid_video_id(&id) {
        return None;
    }

    let title = v
        .pointer("/metadata/lockupMetadataViewModel/title/content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();

    let duration_text = v
        .pointer("/contentImage/thumbnailViewModel/overlays")
        .and_then(Value::as_array)
        .and_then(|overlays| {
            overlays.iter().find_map(|overlay| {
                overlay
                    .pointer("/thumbnailBottomOverlayViewModel/badges")
                    .and_then(Value::as_array)?
                    .iter()
                    .find_map(|badge| {
                        badge
                            .pointer("/thumbnailBadgeViewModel/text")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    })
            })
        })
        .unwrap_or_default();

    let mut views_text = String::new();
    let mut published_text = String::new();
    if let Some(rows) = v
        .pointer("/metadata/lockupMetadataViewModel/metadata/contentMetadataViewModel/metadataRows")
        .and_then(Value::as_array)
    {
        for row in rows {
            let Some(parts) = row.get("metadataParts").and_then(Value::as_array) else {
                continue;
            };
            for part in parts {
                let Some(text) = part
                    .pointer("/text/content")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let lower = text.to_ascii_lowercase();
                if lower.contains("view") || lower.contains("watching") {
                    if views_text.is_empty() {
                        views_text = text.to_owned();
                    }
                } else if lower.contains("ago")
                    || lower.contains("streamed")
                    || lower.contains("premiered")
                    || lower.contains("scheduled")
                {
                    if published_text.is_empty() {
                        published_text = text.to_owned();
                    }
                } else if views_text.is_empty() {
                    views_text = text.to_owned();
                } else if published_text.is_empty() {
                    published_text = text.to_owned();
                }
            }
        }
    }

    Some(ChannelVideo {
        url: canonical_url(&id),
        thumbnail: format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"),
        id,
        title,
        duration_text,
        published_text,
        views_text,
    })
}

fn extract_yt_text(v: &Value) -> Option<String> {
    if let Some(s) = v.get("simpleText").and_then(Value::as_str) {
        return Some(s.to_owned());
    }
    if let Some(runs) = v.get("runs").and_then(Value::as_array) {
        let joined: String = runs
            .iter()
            .filter_map(|r| r.get("text").and_then(Value::as_str))
            .collect();
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    v.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_saved_channel_references() {
        let id = "UCK8sQmJBp8GCxrOtXWBpyEA";
        assert_eq!(channel_reference(id).as_deref(), Some(id));
        assert_eq!(
            channel_reference(&format!("https://m.youtube.com/channel/{id}/videos")).as_deref(),
            Some(id)
        );
        for input in ["Google", " @Google ", "youtube.com/@Google/videos?view=0"] {
            assert_eq!(channel_reference(input).as_deref(), Some("@google"));
        }
        assert_eq!(
            channel_reference("https://www.youtube.com/c/Google/about").as_deref(),
            Some("/c/Google")
        );
        for input in [
            "",
            "@",
            "@bad handle",
            "https://example.com/@google",
            "youtube.com/watch?v=foo",
        ] {
            assert_eq!(channel_reference(input), None, "{input}");
        }
    }

    #[test]
    fn extracts_youtube_video_ids() {
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("https://youtu.be/dQw4w9WgXcQ?si=abc").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("https://youtube.com/shorts/bvMPTXaLq5k").as_deref(),
            Some("bvMPTXaLq5k")
        );
        assert_eq!(
            extract_video_id("https://music.youtube.com/watch?v=dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(extract_video_id("https://www.twitch.tv/shroud"), None);
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?v=invalid"),
            None
        );
    }

    #[test]
    fn parses_storyboard_spec() {
        let spec = "https://i.ytimg.com/sb/abc/storyboard3_L$L/$N.jpg?sqp=1|48#27#100#10#10#2000#default#sig0|160#90#55#5#5#2000#M$M#sig1";
        let board = parse_storyboard(spec, 110.0).unwrap_or_else(|| panic!("no board"));
        assert_eq!((board.tile_width, board.tile_height), (160, 90));
        assert_eq!((board.columns, board.rows), (5, 5));
        assert!((board.tile_seconds - 2.0).abs() < f64::EPSILON);
        assert_eq!(board.fragments.len(), 3);
        assert_eq!(
            board.fragments[0],
            "https://i.ytimg.com/sb/abc/storyboard3_L1/M0.jpg?sqp=1&sigh=sig1"
        );
        assert_eq!(
            board.fragments[2],
            "https://i.ytimg.com/sb/abc/storyboard3_L1/M2.jpg?sqp=1&sigh=sig1"
        );
    }

    #[test]
    fn parses_hls_master_variants_and_keeps_hdr() {
        let master = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English (original)\",DEFAULT=YES\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Spanish\",DEFAULT=NO\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1200000,RESOLUTION=1280x720,FRAME-RATE=30,CODECS=\"avc1.4d401f\",AUDIO=\"a\"\n\
            https://manifest.googlevideo.com/720.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=6500000,RESOLUTION=3840x2160,FRAME-RATE=60,CODECS=\"vp09.02.51.10\",AUDIO=\"a\"\n\
            https://manifest.googlevideo.com/2160hdr.m3u8\n";
        let (qualities, audio) =
            parse_hls_master(master, "https://manifest.googlevideo.com/master.m3u8");
        assert_eq!(qualities.len(), 2);
        assert_eq!(qualities[0].label, "2160p60");
        assert_eq!(qualities[0].height, Some(2160));
        assert_eq!(qualities[1].label, "720p");
        assert_eq!(audio, vec!["English (original)", "Spanish"]);
    }

    #[test]
    fn parses_channel_videos_browse_json() {
        let json = serde_json::json!({
            "metadata": { "channelMetadataRenderer": { "title": "Nihil" } },
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "richGridRenderer": {
                                    "contents": [{
                                        "richItemRenderer": {
                                            "content": {
                                                "videoRenderer": {
                                                    "videoId": "dQw4w9WgXcQ",
                                                    "title": { "runs": [{ "text": "Latest Video" }] },
                                                    "lengthText": { "simpleText": "12:34" },
                                                    "publishedTimeText": { "simpleText": "2 hours ago" },
                                                    "shortViewCountText": { "simpleText": "42K views" }
                                                }
                                            }
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });
        let page = parse_channel_videos(&json);
        assert_eq!(page.name, "Nihil");
        assert_eq!(page.videos.len(), 1);
        assert_eq!(page.videos[0].title, "Latest Video");
        assert_eq!(page.videos[0].duration_text, "12:34");
        assert_eq!(page.videos[0].published_text, "2 hours ago");
        assert_eq!(page.videos[0].views_text, "42K views");
    }

    #[test]
    fn parses_channel_videos_lockup_view_model_json() {
        let json = serde_json::json!({
            "metadata": { "channelMetadataRenderer": { "title": "King Takes King" } },
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "richGridRenderer": {
                                    "contents": [
                                        {
                                            "richItemRenderer": {
                                                "content": {
                                                    "lockupViewModel": {
                                                        "contentId": "GaPpzKrdoLk",
                                                        "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                                                        "contentImage": {
                                                            "thumbnailViewModel": {
                                                                "overlays": [{
                                                                    "thumbnailBottomOverlayViewModel": {
                                                                        "badges": [{
                                                                            "thumbnailBadgeViewModel": {
                                                                                "text": "1:28"
                                                                            }
                                                                        }]
                                                                    }
                                                                }]
                                                            }
                                                        },
                                                        "metadata": {
                                                            "lockupMetadataViewModel": {
                                                                "title": { "content": "How doctors and developers are using MedGemma" },
                                                                "metadata": {
                                                                    "contentMetadataViewModel": {
                                                                        "metadataRows": [{
                                                                            "metadataParts": [
                                                                                { "text": { "content": "12K views" } },
                                                                                { "text": { "content": "3 days ago" } }
                                                                            ]
                                                                        }]
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        },
                                        {
                                            "richItemRenderer": {
                                                "content": {
                                                    "lockupViewModel": {
                                                        "contentId": "PL1234567890",
                                                        "contentType": "LOCKUP_CONTENT_TYPE_PLAYLIST",
                                                        "metadata": {
                                                            "lockupMetadataViewModel": {
                                                                "title": { "content": "Some Playlist" }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        });
        let page = parse_channel_videos(&json);
        assert_eq!(page.name, "King Takes King");
        assert_eq!(page.videos.len(), 1);
        assert_eq!(page.videos[0].id, "GaPpzKrdoLk");
        assert_eq!(
            page.videos[0].title,
            "How doctors and developers are using MedGemma"
        );
        assert_eq!(page.videos[0].duration_text, "1:28");
        assert_eq!(page.videos[0].views_text, "12K views");
        assert_eq!(page.videos[0].published_text, "3 days ago");
    }

    #[test]
    fn extracts_channel_avatar_url_smallest_ge_64_and_normalizes_scheme() {
        let json = serde_json::json!({
            "metadata": {
                "channelMetadataRenderer": {
                    "title": "Nihil",
                    "avatar": {
                        "thumbnails": [
                            { "url": "//yt3.googleusercontent.com/tiny=s48", "width": 48 },
                            { "url": "//yt3.googleusercontent.com/med=s88", "width": 88 },
                            { "url": "//yt3.googleusercontent.com/big=s900", "width": 900 }
                        ]
                    }
                }
            }
        });
        let page = parse_channel_videos(&json);
        assert_eq!(
            page.avatar_url.as_deref(),
            Some("https://yt3.googleusercontent.com/med=s88")
        );

        let fallback_json = serde_json::json!({
            "header": {
                "pageHeaderRenderer": {
                    "pageTitle": "Channel",
                    "content": {
                        "pageHeaderViewModel": {
                            "image": {
                                "decoratedAvatarViewModel": {
                                    "avatar": {
                                        "avatarViewModel": {
                                            "image": {
                                                "sources": [
                                                    { "url": "https://yt3.googleusercontent.com/a=s48", "width": 48 }
                                                ]
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
        let fallback_page = parse_channel_videos(&fallback_json);
        assert_eq!(
            fallback_page.avatar_url.as_deref(),
            Some("https://yt3.googleusercontent.com/a=s48")
        );
    }
}

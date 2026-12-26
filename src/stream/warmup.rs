//! Loads the next parts of a video in another quality while the current one goes on playing, so
//! that playback can move over without a wait.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tracing::{debug, error};

use super::http::proxy_agent;
use super::proxy::{BLOCK, PlayerFirst, fetch_bytes, rendition_uris};
use super::youtube::hls_attr;
use crate::core::mailbox::{Inbox, Outbox, mailbox};
use crate::platform::win32::{HostNotifier, Notice};

/// How much has to be ready, in seconds, beyond where playback is by then.
const LEAD: f64 = 10.0;
/// A connection that isn't ahead of playback after this never will be.
const LIMIT: Duration = Duration::from_secs(60);

/// Counts up with every start and stop. Only the latest one is wanted.
static CURRENT: AtomicU64 = AtomicU64::new(0);
static RESULTS: OnceLock<Outbox<Warmed>> = OnceLock::new();

/// The end of a warmup.
pub struct Warmed {
    pub id: u64,
    pub start: f64,
    /// Up to where everything is ready, or `None` if the connection is too slow for it.
    pub until: Option<f64>,
}

pub fn results(notifier: HostNotifier) -> Inbox<Warmed> {
    let (outbox, inbox) = mailbox(notifier, Notice::Stream);
    let _ = RESULTS.set(outbox);
    inbox
}

/// Has the proxy fetch what the player will ask of these addresses from `start` on. Returns the
/// id that the result will have.
pub fn start(urls: Vec<String>, start: f64, duration: Option<f64>) -> u64 {
    static ACTIVE_WARMUPS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    let id = CURRENT.fetch_add(1, Ordering::Relaxed) + 1;
    if ACTIVE_WARMUPS.load(Ordering::Relaxed) >= 4 {
        return id;
    }
    ACTIVE_WARMUPS.fetch_add(1, Ordering::Relaxed);
    let spawned = std::thread::Builder::new()
        .name("stream-warmup".into())
        .spawn(move || {
            let until = {
                let _first = PlayerFirst::new();
                warm(&urls, start, duration, &|| {
                    CURRENT.load(Ordering::Relaxed) == id
                })
            };
            ACTIVE_WARMUPS.fetch_sub(1, Ordering::Relaxed);
            debug!(start, ?until, "warmed up");
            if let Some(results) = RESULTS.get() {
                results.send(Warmed { id, start, until });
            }
        });
    if let Err(err) = spawned {
        ACTIVE_WARMUPS.fetch_sub(1, Ordering::Relaxed);
        error!(%err, "could not start the warmup thread");
    }
    id
}

pub fn stop() {
    CURRENT.fetch_add(1, Ordering::Relaxed);
}

fn warm(
    urls: &[String],
    start: f64,
    duration: Option<f64>,
    wanted: &dyn Fn() -> bool,
) -> Option<f64> {
    let began = Instant::now();
    let mut parts = Vec::new();
    for url in urls {
        let Some(text) = playlist(url)? else {
            let blocks = |duration| Some(blocks(url, file_size(url)?, start, duration));
            parts.extend(duration.and_then(blocks).unwrap_or_default());
            continue;
        };
        if text.contains("#EXT-X-STREAM-INF") {
            for uri in rendition_uris(&text) {
                parts.extend(needed(&playlist(&uri)??, start));
            }
        } else {
            parts.extend(needed(&text, start));
        }
    }
    // Everything that plays at the same time, one after the other.
    parts.sort_by(|a, b| a.start.total_cmp(&b.start));
    for part in &parts {
        // All parts that end earlier are there.
        let position = start + began.elapsed().as_secs_f64();
        if part.start >= position + LEAD {
            return Some(part.start);
        }
        if !wanted() || began.elapsed() > LIMIT {
            return None;
        }
        match part.range {
            // A slow site's block can take longer than a request may. The proxy still gets it.
            Some(range) => (0..3).find_map(|_| {
                if !wanted() || began.elapsed() > LIMIT {
                    return None;
                }
                read(&part.url, range)
            })?,
            None => drop(fetch_bytes(&part.url)?),
        }
    }
    Some(f64::INFINITY)
}

/// The text at a proxy's address, or `Some(None)` if it isn't a playlist's.
fn playlist(url: &str) -> Option<Option<String>> {
    let path = url.split('?').next()?;
    if !path.ends_with(".m3u8") {
        return Some(None);
    }
    let (body, _) = fetch_bytes(url)?;
    Some(String::from_utf8(body.to_vec()).ok())
}

#[derive(Debug, PartialEq)]
struct Part {
    /// When it is played. What the player needs to open the stream comes before everything.
    start: f64,
    url: String,
    /// Which bytes of it, if not all.
    range: Option<(u64, u64)>,
}

/// Has the proxy fetch these bytes of a file.
fn read(url: &str, (first, last): (u64, u64)) -> Option<()> {
    let response = proxy_agent()
        .get(url)
        .header("Range", format!("bytes={first}-{last}"))
        .call()
        .ok()?;
    if response.status().as_u16() != 206 {
        return None;
    }
    let mut body = response.into_body().into_reader();
    let read = std::io::copy(&mut body, &mut std::io::sink()).ok()?;
    (read == last - first + 1).then_some(())
}

fn file_size(url: &str) -> Option<u64> {
    let response = proxy_agent()
        .get(url)
        .header("Range", "bytes=0-0")
        .call()
        .ok()?;
    if response.status().as_u16() != 206 {
        return None;
    }
    let range = response.headers().get("content-range")?.to_str().ok()?;
    range.rsplit('/').next()?.parse().ok()
}

/// The blocks of a plain file that are played from about `start` on. Its beginning and end tell
/// the player what is where.
fn blocks(url: &str, size: u64, start: f64, duration: f64) -> Vec<Part> {
    if size == 0 || !duration.is_finite() || duration <= 0.0 {
        return Vec::new();
    }
    let count = size.div_ceil(BLOCK);
    let per_block = duration * BLOCK as f64 / size as f64;
    // The bitrate varies, so it may be a bit earlier.
    let from = ((start / per_block) as u64).saturating_sub(1);
    (0..count)
        .filter(|&index| index == 0 || index + 1 == count || index >= from)
        .map(|index| Part {
            start: if index + 1 == count {
                0.0
            } else {
                index as f64 * per_block
            },
            url: url.to_owned(),
            range: Some((index * BLOCK, ((index + 1) * BLOCK).min(size) - 1)),
        })
        .collect()
}

/// The parts of a media playlist that are played from `start` on, and those that opening takes.
fn needed(text: &str, start: f64) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut at = 0.0;
    let mut duration = 0.0;
    let mut first = true;
    for line in text.lines().map(str::trim) {
        if line.starts_with("#EXT-X-MAP:") {
            parts.extend(hls_attr(line, "URI").map(|url| Part {
                start: 0.0,
                url,
                range: None,
            }));
        } else if let Some(length) = line.strip_prefix("#EXTINF:") {
            duration = length
                .split(',')
                .next()
                .and_then(|length| length.trim().parse().ok())
                .unwrap_or(0.0);
        } else if !line.is_empty() && !line.starts_with('#') {
            if std::mem::take(&mut first) || at + duration > start {
                parts.push(Part {
                    start: at,
                    url: line.to_owned(),
                    range: None,
                });
            }
            at += duration;
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_playback_needs() {
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"init\"\n#EXTINF:5.0,\na\n#EXTINF:5.0,\nb\n\
                    #EXTINF:5.0,\nc\n#EXTINF:2.5,\nd\n#EXT-X-ENDLIST";
        let found: Vec<_> = needed(text, 11.0)
            .into_iter()
            .map(|part| (part.start, part.url))
            .collect();
        let expected = [(0.0, "init"), (0.0, "a"), (10.0, "c"), (15.0, "d")];
        assert_eq!(found, expected.map(|(at, url)| (at, url.to_owned())));
    }

    #[test]
    fn finds_the_blocks_that_playback_needs() {
        // 10 seconds a block.
        let size = 5 * BLOCK + 7;
        let found: Vec<_> = blocks("u", size, 35.0, 50.0 + 1e-5)
            .into_iter()
            .map(|part| (part.start.round() as u64, part.range))
            .collect();
        let whole = |index| Some((index * BLOCK, (index + 1) * BLOCK - 1));
        assert_eq!(
            found,
            [
                (0, whole(0)),
                (20, whole(2)),
                (30, whole(3)),
                (40, whole(4)),
                (0, Some((5 * BLOCK, size - 1))),
            ]
        );
    }
}

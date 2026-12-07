//! Smart Search (`Ctrl+F`) ranking engine over watch history.
//!
//! Ranking order:
//! - Tier 0: Channel name (or live-stream handle like `twitch.tv/<name>`) starts with query.
//!           Both live streams and YouTube/other videos from that channel appear at the top.
//! - Tier 1: Channel name / live handle contains query.
//! - Tier 2: Title starts with query or any word in title starts with query.
//! - Tier 3: Title or URL contains query.

use std::cmp::Reverse;
use std::collections::HashSet;

use super::storage::HistoryEntry;
use crate::stream::info::channel_from_live_url;

/// Ranks and filters `entries` for `query`, returning at most `limit` results.
pub fn rank_history(entries: &[HistoryEntry], query: &str, limit: usize) -> Vec<HistoryEntry> {
    let q = query.trim().to_ascii_lowercase();
    let mut seen_live: HashSet<String> = HashSet::new();

    if q.is_empty() {
        let mut out = Vec::with_capacity(entries.len().min(limit));
        for entry in entries {
            if let Some(norm) = normalized_live_key(&entry.path)
                && !seen_live.insert(norm)
            {
                continue;
            }
            out.push(entry.clone());
            if out.len() >= limit {
                break;
            }
        }
        return out;
    }

    let mut scored: Vec<(u8, u8, Reverse<i64>, usize)> = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        let live_handle = channel_from_live_url(&entry.path);
        let effective_channel = entry
            .channel
            .as_deref()
            .filter(|c| !c.trim().is_empty())
            .or(live_handle.as_deref());

        let title = entry.title.as_deref().unwrap_or("");
        let title_low = title.to_ascii_lowercase();
        let path_low = entry.path.to_ascii_lowercase();

        let score = if let Some(ch) = effective_channel {
            let ch_low = ch.to_ascii_lowercase();
            if ch_low.starts_with(&q) {
                let exact = u8::from(ch_low != q);
                Some((0u8, exact))
            } else if live_handle
                .as_deref()
                .is_some_and(|h| h.to_ascii_lowercase().starts_with(&q))
            {
                Some((0u8, 1))
            } else if ch_low.contains(&q) {
                Some((1u8, 0))
            } else if title_word_starts_with(&title_low, &q) {
                Some((2u8, 0))
            } else if title_low.contains(&q) || path_low.contains(&q) {
                Some((3u8, 0))
            } else {
                None
            }
        } else if title_word_starts_with(&title_low, &q) {
            Some((2u8, 0))
        } else if title_low.contains(&q) || path_low.contains(&q) {
            Some((3u8, 0))
        } else {
            None
        };

        if let Some((tier, exact_bonus)) = score {
            scored.push((tier, exact_bonus, Reverse(entry.last_played), idx));
        }
    }

    scored.sort_unstable();

    let mut out = Vec::with_capacity(scored.len().min(limit));
    for (_, _, _, idx) in scored {
        let entry = &entries[idx];
        if let Some(norm) = normalized_live_key(&entry.path)
            && !seen_live.insert(norm)
        {
            continue;
        }
        out.push(entry.clone());
        if out.len() >= limit {
            break;
        }
    }
    out
}

fn title_word_starts_with(title_low: &str, q: &str) -> bool {
    title_low.starts_with(q)
        || title_low
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| !word.is_empty() && word.starts_with(q))
}

fn normalized_live_key(raw_url: &str) -> Option<String> {
    let parsed = url::Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    if host != "twitch.tv" && host != "kick.com" {
        return None;
    }
    let handle = channel_from_live_url(raw_url)?;
    Some(format!("{host}/{}", handle.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, title: &str, channel: Option<&str>, last_played: i64) -> HistoryEntry {
        HistoryEntry {
            path: path.into(),
            title: Some(title.into()),
            channel: channel.map(str::to_owned),
            channel_id: None,
            position: None,
            duration: None,
            last_played,
            is_personal: false,
        }
    }

    #[test]
    fn channel_prefix_and_live_streams_rank_above_title_matches() {
        let entries = vec![
            entry(
                "https://www.youtube.com/watch?v=1",
                "Nihilism explained in 10 minutes",
                Some("Philosophy Channel"),
                1000,
            ),
            entry(
                "https://www.youtube.com/watch?v=2",
                "Rust performance tips",
                Some("Nihil"),
                800,
            ),
            entry(
                "https://www.twitch.tv/nihil",
                "nihil - Live Stream",
                None,
                900,
            ),
        ];

        let results = rank_history(&entries, "nih", 10);
        assert_eq!(results.len(), 3);
        // Twitch live stream & YouTube channel "Nihil" both rank ahead of title match.
        assert_ne!(results[0].path, "https://www.youtube.com/watch?v=1");
        assert_ne!(results[1].path, "https://www.youtube.com/watch?v=1");
        assert_eq!(results[2].path, "https://www.youtube.com/watch?v=1");
    }

    #[test]
    fn deduplicates_duplicate_live_channel_urls() {
        let entries = vec![
            entry("https://www.twitch.tv/nihil", "Twitch", None, 200),
            entry("https://twitch.tv/Nihil/", "Twitch", None, 100),
        ];
        let results = rank_history(&entries, "nihi", 10);
        assert_eq!(results.len(), 1);
    }
}

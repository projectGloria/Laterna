//! Sponsored parts of YouTube videos, as marked by the SponsorBlock community, and when to skip
//! them.
//!
//! SponsorBlock is only told the start of the video ID's hash, which many videos share.

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::http;

const API: &str = "https://sponsor.ajay.app/api/skipSegments";
/// How much of the hash is sent. SponsorBlock accepts 4 to 32 digits and recommends 4.
const HASH_PREFIX_BYTES: usize = 2;
/// Segments shorter than this aren't worth the interruption of a seek.
const MIN_SECONDS: f64 = 1.0;
/// Positions this close to a segment's end are left alone.
const END_MARGIN: f64 = 0.3;

#[derive(Deserialize)]
struct Video {
    #[serde(rename = "videoID")]
    id: String,
    segments: Vec<Marked>,
}

#[derive(Deserialize)]
struct Marked {
    segment: (f64, f64),
    category: String,
    #[serde(rename = "actionType")]
    action: String,
}

/// The sponsored parts of a video in seconds, in order and without overlaps.
pub fn fetch(video_id: &str) -> Result<Vec<(f64, f64)>, String> {
    let hash = Sha256::digest(video_id.as_bytes());
    let prefix: String = hash
        .iter()
        .take(HASH_PREFIX_BYTES)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let categories = http::urlencode(r#"["sponsor"]"#);
    match http::get_bytes(&format!("{API}/{prefix}?categories={categories}"), &[]) {
        Ok(body) => parse(&body, video_id),
        // No video with this prefix has segments.
        Err(err) if err.starts_with("HTTP 404") => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

fn parse(body: &[u8], video_id: &str) -> Result<Vec<(f64, f64)>, String> {
    let videos: Vec<Video> =
        serde_json::from_slice(body).map_err(|err| format!("bad SponsorBlock JSON: {err}"))?;
    let mut found: Vec<(f64, f64)> = videos
        .into_iter()
        .filter(|video| video.id == video_id)
        .flat_map(|video| video.segments)
        .filter(|marked| marked.category == "sponsor" && marked.action == "skip")
        .map(|marked| marked.segment)
        .filter(|(start, end)| *start >= 0.0 && end - start >= MIN_SECONDS)
        .collect();
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(found.len());
    for (start, end) in found {
        match merged.last_mut() {
            Some(last) if start <= last.1 + END_MARGIN => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    Ok(merged)
}

struct Segment {
    start: f64,
    end: f64,
    /// Cleared by a skip, so that seeking back into the segment plays it. Set again once
    /// playback is before the segment, for example when the video repeats.
    armed: bool,
}

/// Decides when to skip in the current video.
#[derive(Default)]
pub struct Skipper {
    video_id: String,
    segments: Vec<Segment>,
}

impl Skipper {
    pub fn new(video_id: String) -> Self {
        Self {
            video_id,
            segments: Vec::new(),
        }
    }

    pub fn video_id(&self) -> &str {
        &self.video_id
    }

    pub fn set_segments(&mut self, segments: Vec<(f64, f64)>) {
        self.segments = segments
            .into_iter()
            .map(|(start, end)| Segment {
                start,
                end,
                armed: true,
            })
            .collect();
    }

    /// Where the segments start and end, in seconds.
    pub fn ranges(&self) -> impl Iterator<Item = (f64, f64)> {
        self.segments
            .iter()
            .map(|segment| (segment.start, segment.end))
    }

    /// Where to continue, and how many seconds that skips, if `position` is in a segment that is
    /// to be skipped.
    pub fn advance(&mut self, position: f64) -> Option<(f64, f64)> {
        let mut skip = None;
        for segment in &mut self.segments {
            // Nothing is before a segment at the very start, so its first moment counts too.
            if position < segment.start.max(0.5) {
                segment.armed = true;
            }
            if segment.armed && position >= segment.start && position < segment.end - END_MARGIN {
                segment.armed = false;
                skip = Some((segment.end, segment.end - position));
            }
        }
        skip
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_this_videos_sponsors_merged_in_order() {
        let body = br#"[
            {"videoID":"other","segments":[
                {"category":"sponsor","actionType":"skip","segment":[1,50],"UUID":"a"}]},
            {"videoID":"mine","segments":[
                {"category":"sponsor","actionType":"skip","segment":[100.5,130],"votes":3},
                {"category":"sponsor","actionType":"skip","segment":[10,20]},
                {"category":"sponsor","actionType":"skip","segment":[15,32.5]},
                {"category":"sponsor","actionType":"mute","segment":[40,50]},
                {"category":"intro","actionType":"skip","segment":[60,70]},
                {"category":"sponsor","actionType":"skip","segment":[80,80.2]}]}]"#;
        assert_eq!(parse(body, "mine"), Ok(vec![(10.0, 32.5), (100.5, 130.0)]));
        assert_eq!(parse(body, "missing"), Ok(Vec::new()));
        assert!(parse(b"nonsense", "mine").is_err());
    }

    #[test]
    fn skips_once_until_playback_is_before_the_segment_again() {
        let mut skipper = Skipper::new("mine".into());
        skipper.set_segments(vec![(10.0, 30.0)]);
        assert_eq!(skipper.advance(9.9), None);
        assert_eq!(skipper.advance(10.1), Some((30.0, 30.0 - 10.1)));
        // A late position, or the user seeking back in.
        assert_eq!(skipper.advance(10.3), None);
        assert_eq!(skipper.advance(30.0), None);
        assert_eq!(skipper.advance(25.0), None);
        assert_eq!(skipper.advance(5.0), None);
        assert!(skipper.advance(12.0).is_some());
    }

    #[test]
    fn skips_a_segment_at_the_start_again_when_the_video_repeats() {
        let mut skipper = Skipper::new("mine".into());
        skipper.set_segments(vec![(0.0, 20.0)]);
        assert!(skipper.advance(0.0).is_some());
        assert_eq!(skipper.advance(15.0), None);
        assert_eq!(skipper.advance(60.0), None);
        assert!(skipper.advance(0.1).is_some());
    }

    #[test]
    #[ignore = "asks SponsorBlock"]
    fn live_fetches_segments() {
        // A video without segments must not be an error either.
        let result = fetch("dQw4w9WgXcQ");
        assert!(result.is_ok(), "{result:?}");
        let found = fetch("aQp-iM0bCs4").unwrap_or_else(|err| panic!("{err}"));
        assert!(!found.is_empty());
    }
}

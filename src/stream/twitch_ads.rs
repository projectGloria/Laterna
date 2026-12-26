//! Removes the ads Twitch stitches into its live playlists.
//!
//! While an ad runs, Twitch announces it with a `stitched-ad` date range and lists the ad's
//! segments in place of the stream's. The stream's own segments are titled `live`.

struct Segment<'a> {
    /// The segment's tags and URI.
    lines: Vec<&'a str>,
    ad: bool,
    /// The `EXT-X-MAP` in force.
    map: Option<&'a str>,
    /// The `EXT-X-KEY` in force.
    key: Option<&'a str>,
}

/// The playlist without ads: `text` as it is if there are none, or `None` if nothing else is left.
///
/// Only the segments after an ad are kept once the stream is back. That way the kept ones are
/// always consecutive, and keep the sequence numbers by which the player tells them apart.
pub fn strip(text: &str) -> Option<String> {
    if !text.contains("stitched-ad") {
        return Some(text.to_owned());
    }
    let mut header = Vec::new();
    let mut segments: Vec<Segment> = Vec::new();
    let mut lines = Vec::new();
    let mut map = None;
    let mut key = None;
    let mut ad = false;
    let mut ended = false;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if !line.starts_with('#') {
            lines.push(line);
            segments.push(Segment {
                lines: std::mem::take(&mut lines),
                ad,
                map,
                key,
            });
            ad = false;
        } else if line == "#EXT-X-ENDLIST" {
            ended = true;
        } else if line.starts_with("#EXT-X-DATERANGE") && line.contains("stitched-ad") {
            // Announces an ad that is being removed.
        } else {
            if let Some(info) = line.strip_prefix("#EXTINF:") {
                ad = info.split_once(',').map(|(_, title)| title.trim()) != Some("live");
            } else if line.starts_with("#EXT-X-MAP:") {
                map = Some(line);
            } else if line.starts_with("#EXT-X-KEY:") {
                key = Some(line);
            }
            let belongs_to_segment = line.starts_with("#EXTINF:")
                || line.starts_with("#EXT-X-MAP:")
                || line.starts_with("#EXT-X-PROGRAM-DATE-TIME")
                || line.starts_with("#EXT-X-KEY")
                || line == "#EXT-X-DISCONTINUITY";
            if belongs_to_segment || !segments.is_empty() {
                lines.push(line);
            } else {
                header.push(line);
            }
        }
    }
    let end = segments.iter().rposition(|segment| !segment.ad)? + 1;
    let start = segments[..end]
        .iter()
        .rposition(|segment| segment.ad)
        .map_or(0, |last_ad| last_ad + 1);

    let mut out = String::with_capacity(text.len());
    let mut push = |line: &str| {
        out.push_str(line);
        out.push('\n');
    };
    for line in header {
        let sequence = line
            .strip_prefix("#EXT-X-MEDIA-SEQUENCE:")
            .and_then(|number| number.trim().parse::<u64>().ok());
        match sequence {
            Some(first) => push(&format!(
                "#EXT-X-MEDIA-SEQUENCE:{}",
                first.saturating_add(start as u64)
            )),
            None => push(line),
        }
    }
    let kept = &segments[start..end];
    if let Some(first) = kept.first() {
        if let Some(key) = first.key
            && !first.lines.contains(&key)
        {
            push(key);
        }
        if let Some(map) = first.map
            && !first.lines.contains(&map)
        {
            push(map);
        }
    }
    for line in kept.iter().flat_map(|segment| &segment.lines) {
        push(line);
    }
    if ended {
        push("#EXT-X-ENDLIST");
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::strip;

    const HEADER: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n";
    const AD_RANGE: &str =
        "#EXT-X-DATERANGE:ID=\"stitched-ad-1\",CLASS=\"twitch-stitched-ad\",DURATION=15.0\n";

    fn playlist(first: u64, segments: &[(&str, &str)]) -> String {
        let mut text = format!("{HEADER}#EXT-X-MEDIA-SEQUENCE:{first}\n{AD_RANGE}");
        for (title, uri) in segments {
            text.push_str(&format!("#EXTINF:2.000,{title}\n{uri}\n"));
        }
        text
    }

    fn expected(first: u64, uris: &[&str]) -> Option<String> {
        let mut text = format!("{HEADER}#EXT-X-MEDIA-SEQUENCE:{first}\n");
        for uri in uris {
            text.push_str(&format!("#EXTINF:2.000,live\n{uri}\n"));
        }
        Some(text)
    }

    #[test]
    fn leaves_playlists_without_ads_alone() {
        let text = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:5\n#EXTINF:2.000,\na.ts\n";
        assert_eq!(strip(text).as_deref(), Some(text));
    }

    #[test]
    fn keeps_sequence_numbers_through_an_ad_break() {
        let (l, ad) = ("live", "Amazon|123");
        // The break begins, …
        let text = playlist(10, &[(l, "10"), (l, "11"), (ad, "a"), (ad, "b")]);
        assert_eq!(strip(&text), expected(10, &["10", "11"]));
        // … fills the playlist, …
        assert_eq!(strip(&playlist(12, &[(ad, "a"), (ad, "b")])), None);
        // … and ends.
        let text = playlist(11, &[(l, "11"), (ad, "a"), (ad, "b"), (l, "14"), (l, "15")]);
        assert_eq!(strip(&text), expected(14, &["14", "15"]));
        // The next one begins while the last is still listed.
        let text = playlist(13, &[(ad, "b"), (l, "14"), (l, "15"), (ad, "c")]);
        assert_eq!(strip(&text), expected(14, &["14", "15"]));
    }

    #[test]
    fn keeps_the_init_section_and_the_end() {
        let text = format!(
            "{HEADER}#EXT-X-MEDIA-SEQUENCE:1\n{AD_RANGE}#EXT-X-MAP:URI=\"ad.mp4\"\n\
             #EXTINF:2.0,Ad\na\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"live.mp4\"\n\
             #EXTINF:2.0,live\nb\n#EXT-X-ENDLIST\n"
        );
        let out = strip(&text).unwrap_or_default();
        assert!(!out.contains("ad.mp4"));
        assert_eq!(out.matches("live.mp4").count(), 1);
        assert!(out.contains("#EXT-X-MEDIA-SEQUENCE:2\n"));
        assert!(out.ends_with("b\n#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn preserves_key_and_saturates_max_sequence() {
        let text = format!(
            "{HEADER}#EXT-X-MEDIA-SEQUENCE:{}\n{AD_RANGE}#EXT-X-KEY:METHOD=AES-128,URI=\"k.key\"\n\
             #EXTINF:2.0,Ad\na\n#EXTINF:2.0,live\nb\n",
            u64::MAX
        );
        let out = strip(&text).unwrap_or_default();
        assert!(out.contains("#EXT-X-KEY:METHOD=AES-128,URI=\"k.key\"\n"));
        assert!(out.contains(&format!("#EXT-X-MEDIA-SEQUENCE:{}\n", u64::MAX)));
    }
}

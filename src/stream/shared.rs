//! Lets a download and the player use the same parts of a video. Both get them from the local
//! proxy, which fetches each part once and keeps it in the disk cache.

use std::sync::Arc;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::info::{QualityKind, StreamInfo};
use super::proxy::{self, Headers};
use super::youtube;

/// What to download of a video.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Best,
    /// A [`super::info::Quality::height`].
    Height(u32),
    AudioOnly,
}

impl Choice {
    /// How it is remembered. [`Self::from_name`] reads it.
    pub fn name(self) -> String {
        match self {
            Self::Best => "best".to_owned(),
            Self::Height(height) => height.to_string(),
            Self::AudioOnly => "audio".to_owned(),
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "best" => Some(Self::Best),
            "audio" => Some(Self::AudioOnly),
            height => height.parse().ok().map(Self::Height),
        }
    }

    /// Index into the qualities of `info`.
    pub fn quality(self, info: &StreamInfo) -> Option<usize> {
        let audio = |kind| kind == QualityKind::AudioOnly;
        info.qualities.iter().position(|quality| match self {
            Self::Best => true,
            Self::Height(height) => quality.height == Some(height) && !audio(quality.kind),
            Self::AudioOnly => audio(quality.kind),
        })
    }
}

/// What the disk cache keeps the parts of a page's video under. `None` if it isn't a page.
pub fn cache_id(page_url: &str) -> Option<String> {
    if let Some(id) = youtube::extract_video_id(page_url) {
        return Some(id);
    }
    if !page_url.starts_with("https://") && !page_url.starts_with("http://") {
        return None;
    }
    // Longer than YouTube's IDs, so it can't be mistaken for one.
    Some(format!("web-{}", short_hash(page_url)))
}

pub fn short_hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// A file or playlist at the site, and the name of its parts in the cache.
#[derive(Clone, Debug, PartialEq)]
struct Media {
    url: String,
    playlist: bool,
    extension: String,
    key: String,
}

#[derive(Clone, Debug, PartialEq)]
enum Parts {
    /// One of the qualities of an HLS master playlist.
    Master {
        url: String,
        height: u32,
        audio_only: bool,
    },
    Separate {
        video: Option<Media>,
        audio: Option<Media>,
    },
}

/// One quality of a video that can be served by the proxy.
pub struct Source {
    cache_id: String,
    headers: Arc<Headers>,
    parts: Parts,
    muxed: bool,
}

impl Source {
    /// `None` for what the proxy can't share: live streams and unusual kinds of addresses.
    pub fn new(info: &StreamInfo, quality: usize) -> Option<Self> {
        let chosen = info.qualities.get(quality)?;
        if info.is_live {
            return None;
        }
        let audio_only = chosen.kind == QualityKind::AudioOnly;
        let media = |url: &str, mime: Option<&str>, name: &str| {
            let path = url.split(['?', '#']).next()?.to_ascii_lowercase();
            if !url.starts_with("https://") || path.contains(".mpd") || path.contains(".ism") {
                return None;
            }
            let playlist = path.contains(".m3u8");
            let extension = mime
                .and_then(|mime| mime.rsplit('/').next())
                .filter(|ext| !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric()))
                .unwrap_or("mp4");
            Some(Media {
                url: url.to_owned(),
                playlist,
                extension: extension.to_owned(),
                key: format!("{name}_{}", &short_hash(extension)[..4]),
            })
        };
        let parts = if let Some(master) = &info.hls_master_url {
            Parts::Master {
                url: master.clone(),
                height: chosen.height.unwrap_or(360),
                audio_only,
            }
        } else if audio_only {
            Parts::Separate {
                video: None,
                audio: Some(media(&chosen.url, chosen.mime.as_deref(), "a")?),
            }
        } else {
            // Labels tell apart qualities of the same height, codecs a changed choice of format.
            let codecs = chosen.codecs.as_deref().unwrap_or("");
            let tag = short_hash(&format!("{}|{codecs}", chosen.label));
            let name = format!("v{}_{}", chosen.height.unwrap_or(0), &tag[..8]);
            let audio = match (&info.audio, chosen.kind) {
                (Some(audio), QualityKind::VideoOnly) => {
                    Some(media(audio, info.audio_mime.as_deref(), "a")?)
                }
                _ => None,
            };
            Parts::Separate {
                video: Some(media(&chosen.url, chosen.mime.as_deref(), &name)?),
                audio,
            }
        };
        Some(Self {
            cache_id: cache_id(&info.page_url)?,
            headers: Arc::new(Headers {
                user_agent: info.user_agent.clone(),
                referer: info.referer.clone(),
            }),
            parts,
            muxed: chosen.kind == QualityKind::Muxed,
        })
    }

    fn local(&self, media: &Media, download: bool) -> Option<String> {
        let kind = if media.key == "a"
            || matches!(
                media.extension.as_str(),
                "m4a" | "aac" | "opus" | "ogg" | "mp3" | "flac" | "weba"
            ) {
            "audio"
        } else {
            "video"
        };
        proxy::shared_url(
            &media.url,
            media.playlist,
            &format!("{kind}/{}", media.extension),
            &self.cache_id,
            &media.key,
            &self.headers,
            download,
        )
    }

    /// Addresses of the video, or what there is, and its separate audio for the player. A master
    /// playlist isn't covered: the player always gets those from the proxy.
    pub fn for_player(&self) -> Option<(String, Option<String>)> {
        let Parts::Separate { video, audio } = &self.parts else {
            return None;
        };
        let local = |media: &Option<Media>| media.as_ref().map(|media| self.local(media, false));
        match (local(video), local(audio)) {
            (Some(video), audio) => Some((video?, audio.map_or(Some(None), |url| url.map(Some))?)),
            (None, Some(audio)) => Some((audio?, None)),
            (None, None) => None,
        }
    }

    /// What `yt-dlp --load-info-json` takes, with the formats `video` and `audio` as far as they
    /// exist, and what to ask of it. May read playlists from the site.
    pub fn for_download(&self, info: &StreamInfo) -> Option<(Value, &'static str)> {
        let (video, audio) = match &self.parts {
            Parts::Master {
                url,
                height,
                audio_only,
            } => {
                let (video, audio) = proxy::hls_parts(url, *height, &self.cache_id, &self.headers)?;
                let part = |url, ext: &str| (url, true, ext.to_owned());
                match (audio_only, audio) {
                    (true, audio) => (None, Some((audio?, true, "m4a".to_owned()))),
                    (false, audio) => (Some(part(video, "mp4")), audio.map(|u| part(u, "m4a"))),
                }
            }
            Parts::Separate { video, audio } => {
                let part = |media: &Option<Media>| match media {
                    Some(media) => Some(Some((
                        self.local(media, true)?,
                        media.playlist,
                        media.extension.clone(),
                    ))),
                    None => Some(None),
                };
                (part(video)?, part(audio)?)
            }
        };
        let muxed = self.muxed && audio.is_none();
        let mut formats = Vec::new();
        let mut add = |id: &str, part: &(String, bool, String), vcodec: &str, acodec: &str| {
            formats.push(json!({
                "format_id": id,
                "url": part.0,
                "protocol": if part.1 { "m3u8_native" } else { "http" },
                "ext": part.2,
                "vcodec": vcodec,
                "acodec": acodec,
            }));
        };
        if let Some(audio) = &audio {
            add("audio", audio, "none", "unknown");
        }
        if let Some(video) = &video {
            add(
                "video",
                video,
                "unknown",
                if muxed { "unknown" } else { "none" },
            );
        }
        let format = match (&video, &audio) {
            (Some(_), Some(_)) => "video+audio",
            (Some(_), None) => "video",
            _ => "audio",
        };
        let value = json!({
            "id": page_id(&info.page_url),
            "title": info.title,
            "webpage_url": info.page_url,
            "extractor": "laterna",
            "extractor_key": "Generic",
            "formats": formats,
        });
        Some((value, format))
    }
}

/// Goes into the file's name, as yt-dlp's own ID does: YouTube's, or the end of the address.
fn page_id(page_url: &str) -> String {
    if let Some(id) = youtube::extract_video_id(page_url) {
        return id;
    }
    let id: String = page_url
        .split(['?', '#'])
        .next()
        .and_then(|path| path.trim_end_matches('/').rsplit('/').next())
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(40)
        .collect();
    if id.is_empty() {
        short_hash(page_url)
    } else {
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(formats: Value) -> StreamInfo {
        let json = json!({
            "webpage_url": "https://example.com/watch/abc-1?x=2",
            "title": "T",
            "formats": formats,
        });
        StreamInfo::parse(&json.to_string(), "").unwrap_or_else(|err| panic!("{err}"))
    }

    fn separate() -> StreamInfo {
        info(json!([
            {"format_id": "a", "url": "https://e.com/a.m4a?sig=1", "ext": "m4a",
             "vcodec": "none", "acodec": "aac", "protocol": "https"},
            {"format_id": "l", "url": "https://e.com/l.mp4", "ext": "mp4", "height": 480,
             "vcodec": "avc1", "acodec": "none", "protocol": "https"},
            {"format_id": "h", "url": "https://e.com/h.mp4", "ext": "mp4", "height": 1080,
             "vcodec": "avc1", "acodec": "none", "protocol": "https"},
        ]))
    }

    #[test]
    fn choices_name_qualities() {
        let info = separate();
        let label = |choice: Choice| {
            choice
                .quality(&info)
                .map(|index| info.qualities[index].label.as_str())
        };
        assert_eq!(label(Choice::Best), Some("1080p"));
        assert_eq!(label(Choice::Height(480)), Some("480p"));
        assert_eq!(label(Choice::Height(720)), None);
        assert_eq!(label(Choice::AudioOnly), Some("Audio only"));
    }

    #[test]
    fn player_and_download_share_the_cache_names() {
        let mut info = separate();
        let key = |info: &StreamInfo| match Source::new(info, 0).map(|source| source.parts) {
            Some(Parts::Separate { video, audio }) => {
                (video.map(|media| media.key), audio.map(|media| media.key))
            }
            _ => panic!("separate parts"),
        };
        let before = key(&info);
        assert!(before.0.is_some() && before.1.is_some());
        // Addresses change every time a page is asked for.
        info.qualities[0].url = "https://cdn2.e.com/h.mp4?sig=2".into();
        assert_eq!(key(&info), before);

        let source = Source::new(&info, 0).unwrap_or_else(|| panic!("shareable"));
        let (value, format) = source
            .for_download(&info)
            .unwrap_or_else(|| panic!("formats"));
        assert_eq!(format, "video+audio");
        assert_eq!(value["id"], "abc-1");
        assert_eq!(value["formats"][1]["protocol"], "http");
        let url = value["formats"][1]["url"].as_str().unwrap_or("");
        assert!(url.starts_with("http://127.0.0.1:") && url.contains("/d/"));
        let (video, audio) = source.for_player().unwrap_or_else(|| panic!("addresses"));
        assert!(!video.contains("/d/") && audio.is_some());
    }

    #[test]
    fn leaves_out_what_cannot_be_shared() {
        let mut info = separate();
        info.qualities[0].url = "http://e.com/h.mp4".into();
        assert!(Source::new(&info, 0).is_none());
        info.qualities[0].url = "https://e.com/manifest.mpd".into();
        assert!(Source::new(&info, 0).is_none());
        assert!(Source::new(&info, 1).is_some());
        info.is_live = true;
        assert!(Source::new(&info, 1).is_none());
    }

    #[test]
    fn cache_ids_are_stable_and_distinct() {
        let youtube = cache_id("https://youtu.be/DkFJE8ZdeG8");
        assert_eq!(youtube.as_deref(), Some("DkFJE8ZdeG8"));
        let a = cache_id("https://example.com/a");
        assert_eq!(a, cache_id("https://example.com/a"));
        assert_ne!(a, cache_id("https://example.com/b"));
        assert_eq!(a.map(|id| id.len()), Some(20));
        assert_eq!(cache_id(r"C:\Videos\a.mp4"), None);
    }
}

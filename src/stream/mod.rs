//! Turns links to web pages into URLs mpv can play, by asking yt-dlp on a thread of its own.

pub mod disk_cache;
pub mod download;
pub mod http;
pub mod info;
pub mod proxy;
pub mod shared;
pub mod sponsor;
mod twitch_ads;
pub mod warmup;
pub mod youtube;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::process::Command;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle as TaskHandle;
use tracing::{debug, error, info, warn};

use self::info::StreamInfo;
use crate::core::mailbox::{Inbox, Outbox, mailbox};
use crate::platform::win32::{HostNotifier, Notice};

/// yt-dlp needs a few seconds for most sites; longer means it is stuck.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(30);
/// `CREATE_NO_WINDOW`: yt-dlp is a console program, and Laterna has no console.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// `CREATE_SUSPENDED`: yt-dlp is put in a Job Object before it runs.
const CREATE_SUSPENDED: u32 = 0x0000_0004;
/// Errors longer than this are cut, as they are shown in a toast.
const ERROR_LIMIT: usize = 160;

/// Whether `text` is a link to resolve rather than a file.
pub fn is_link(text: &str) -> bool {
    let b = text.as_bytes();
    (b.len() >= 7 && b[..7].eq_ignore_ascii_case(b"http://"))
        || (b.len() >= 8 && b[..8].eq_ignore_ascii_case(b"https://"))
}

/// Known streaming sites that get a branded icon in the title bar and loading overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Site {
    #[default]
    None,
    YouTube,
    Twitch,
    Kick,
    X,
    Vimeo,
    Reddit,
    TikTok,
    Bilibili,
    Dailymotion,
    Generic,
}

impl Site {
    pub fn from_url(url: &str) -> Self {
        if !is_link(url) {
            return Self::None;
        }
        let Some(host) = extract_host(url) else {
            return Self::Generic;
        };
        let host = host
            .strip_prefix("www.")
            .or_else(|| host.strip_prefix("m."))
            .or_else(|| host.strip_prefix("mobile."))
            .unwrap_or(&host);
        if matches_domain(host, "youtube.com")
            || matches_domain(host, "youtu.be")
            || matches_domain(host, "youtube-nocookie.com")
        {
            Self::YouTube
        } else if matches_domain(host, "twitch.tv") {
            Self::Twitch
        } else if matches_domain(host, "kick.com") {
            Self::Kick
        } else if matches_domain(host, "x.com") || matches_domain(host, "twitter.com") {
            Self::X
        } else if matches_domain(host, "vimeo.com") {
            Self::Vimeo
        } else if matches_domain(host, "reddit.com") || matches_domain(host, "redd.it") {
            Self::Reddit
        } else if matches_domain(host, "tiktok.com") {
            Self::TikTok
        } else if matches_domain(host, "bilibili.com") || matches_domain(host, "b23.tv") {
            Self::Bilibili
        } else if matches_domain(host, "dailymotion.com") || matches_domain(host, "dai.ly") {
            Self::Dailymotion
        } else {
            Self::Generic
        }
    }

    pub fn id(self) -> i32 {
        match self {
            Self::None => 0,
            Self::YouTube => 1,
            Self::Twitch => 2,
            Self::Kick => 3,
            Self::X => 4,
            Self::Vimeo => 5,
            Self::Reddit => 6,
            Self::TikTok => 7,
            Self::Bilibili => 8,
            Self::Dailymotion => 9,
            Self::Generic => 10,
        }
    }

    pub fn name(self, url: &str) -> String {
        match self {
            Self::YouTube => "YouTube".into(),
            Self::Twitch => "Twitch".into(),
            Self::Kick => "Kick".into(),
            Self::X => "X".into(),
            Self::Vimeo => "Vimeo".into(),
            Self::Reddit => "Reddit".into(),
            Self::TikTok => "TikTok".into(),
            Self::Bilibili => "Bilibili".into(),
            Self::Dailymotion => "Dailymotion".into(),
            Self::Generic | Self::None => match extract_host(url) {
                Some(host) => host.strip_prefix("www.").unwrap_or(&host).to_owned(),
                None => "link".into(),
            },
        }
    }

    pub fn opening_label(self, url: &str) -> String {
        format!("Opening {}", self.name(url))
    }

    pub fn opened_label(self, url: &str) -> String {
        format!("{} opened", self.name(url))
    }

    pub fn failed_label(self, url: &str) -> String {
        format!("Failed to open {}", self.name(url))
    }
}

fn extract_host(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?.trim_end_matches('.');
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

fn matches_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

pub struct Resolved {
    /// Which [`Resolver::resolve`] this answers.
    pub request: u64,
    /// What was asked for.
    pub url: String,
    pub result: Result<StreamInfo, ResolveError>,
}

#[derive(Debug)]
pub enum ResolveError {
    /// There is no yt-dlp to ask.
    Missing,
    Failed(String),
}

pub struct ChannelVideosOutcome {
    pub request: u64,
    pub result: Result<(String, Vec<youtube::ChannelVideo>), String>,
}

pub struct ChannelOwnerOutcome {
    pub page_url: String,
    pub name: Option<String>,
    pub avatar: Option<(u32, u32, Vec<u8>)>,
}

pub struct YouTubeChannelProfile {
    pub id: String,
    pub title: String,
    pub avatar: Option<AvatarPixels>,
}

pub enum ChannelDetails {
    Owner(ChannelOwnerOutcome),
    YouTube {
        reference: String,
        result: Result<YouTubeChannelProfile, String>,
    },
}

/// The parts of a YouTube video to skip.
pub struct SponsorOutcome {
    pub video_id: String,
    pub segments: Vec<(f64, f64)>,
}

enum Job {
    Resolve {
        request: u64,
        url: String,
    },
    ResolveYtDlp {
        request: u64,
        url: String,
    },
    Prefetch {
        url: String,
    },
    ChannelVideos {
        request: u64,
        channel_id: String,
    },
    YouTubeChannelProfile {
        reference: String,
    },
    FetchChannelOwner {
        page_url: String,
        site: Site,
        channel_id: Option<String>,
        channel_handle: Option<String>,
        fallback_name: Option<String>,
    },
    SponsorSegments {
        video_id: String,
    },
    Cancel,
}

/// The main thread's side.
pub struct Resolver {
    jobs: Option<UnboundedSender<Job>>,
    inbox: Inbox<Resolved>,
    channel_inbox: Inbox<ChannelVideosOutcome>,
    owner_inbox: Inbox<ChannelDetails>,
    sponsor_inbox: Inbox<SponsorOutcome>,
    ad_breaks: Inbox<()>,
    thread: Option<JoinHandle<()>>,
    next: std::cell::Cell<u64>,
    next_channel: std::cell::Cell<u64>,
}

impl Resolver {
    pub fn spawn(notifier: HostNotifier) -> std::io::Result<Self> {
        let (jobs, receiver) = unbounded_channel();
        let (outbox, inbox) = mailbox(notifier, Notice::Stream);
        let (ch_outbox, channel_inbox) = mailbox(notifier, Notice::Stream);
        let (owner_outbox, owner_inbox) = mailbox(notifier, Notice::Stream);
        let (sponsor_outbox, sponsor_inbox) = mailbox(notifier, Notice::Stream);
        let thread = thread::Builder::new()
            .name("net".into())
            .spawn(move || net_thread(receiver, outbox, ch_outbox, owner_outbox, sponsor_outbox))?;
        Ok(Self {
            jobs: Some(jobs),
            inbox,
            channel_inbox,
            owner_inbox,
            sponsor_inbox,
            ad_breaks: proxy::ad_breaks(notifier),
            thread: Some(thread),
            next: std::cell::Cell::new(0),
            next_channel: std::cell::Cell::new(0),
        })
    }

    /// Starts resolving `url`, giving up on the link resolved before. Returns the request's
    /// number, or `None` if the thread is gone.
    pub fn resolve(&self, url: String) -> Option<u64> {
        let request = self.next.get() + 1;
        self.next.set(request);
        let sent = self
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(Job::Resolve { request, url }).is_ok());
        sent.then_some(request)
    }

    /// Forces resolution via yt-dlp (e.g. when a fast Innertube stream fails in mpv).
    pub fn resolve_ytdlp(&self, url: String) -> Option<u64> {
        let request = self.next.get() + 1;
        self.next.set(request);
        let sent = self
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(Job::ResolveYtDlp { request, url }).is_ok());
        sent.then_some(request)
    }

    /// Low-priority background prefetch (does not cancel active playback resolution).
    pub fn prefetch(&self, url: String) {
        if let Some(jobs) = self.jobs.as_ref() {
            let _ = jobs.send(Job::Prefetch { url });
        }
    }

    /// Cancels any in-flight resolution and marks already-queued outcomes as stale.
    pub fn cancel(&self) {
        self.next.set(self.next.get() + 1);
        if let Some(jobs) = self.jobs.as_ref() {
            let _ = jobs.send(Job::Cancel);
        }
    }

    /// The latest request's number, if any.
    pub fn latest(&self) -> u64 {
        self.next.get()
    }

    /// Fetches a YouTube channel's latest videos in the background.
    pub fn fetch_channel_videos(&self, channel_id: String) -> Option<u64> {
        let request = self.next_channel.get() + 1;
        self.next_channel.set(request);
        let sent = self.jobs.as_ref().is_some_and(|jobs| {
            jobs.send(Job::ChannelVideos {
                request,
                channel_id,
            })
            .is_ok()
        });
        sent.then_some(request)
    }

    pub fn drain_channel_videos(&self) -> Vec<ChannelVideosOutcome> {
        self.channel_inbox.drain()
    }

    /// Fetches channel name and avatar picture in the background after playback has started.
    pub fn fetch_channel_owner(
        &self,
        page_url: String,
        site: Site,
        channel_id: Option<String>,
        channel_handle: Option<String>,
        fallback_name: Option<String>,
    ) {
        if let Some(jobs) = self.jobs.as_ref() {
            let _ = jobs.send(Job::FetchChannelOwner {
                page_url,
                site,
                channel_id,
                channel_handle,
                fallback_name,
            });
        }
    }

    pub fn fetch_youtube_channel_profile(&self, reference: String) -> bool {
        self.jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(Job::YouTubeChannelProfile { reference }).is_ok())
    }

    pub fn drain_channel_owner(&self) -> Vec<ChannelDetails> {
        self.owner_inbox.drain()
    }

    /// Asks SponsorBlock for the sponsored parts of a YouTube video in the background.
    pub fn fetch_sponsor_segments(&self, video_id: String) {
        if let Some(jobs) = self.jobs.as_ref() {
            let _ = jobs.send(Job::SponsorSegments { video_id });
        }
    }

    pub fn drain_sponsor_segments(&self) -> Vec<SponsorOutcome> {
        self.sponsor_inbox.drain()
    }

    /// Whether playback has begun to wait for an ad break to end since the last call.
    pub fn ad_break_started(&self) -> bool {
        !self.ad_breaks.drain().is_empty()
    }

    pub fn drain(&self) -> Vec<Resolved> {
        self.inbox.drain()
    }

    /// Stops the thread, killing yt-dlp if it is running.
    pub fn stop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            error!("the net thread panicked");
        }
    }
}

fn net_thread(
    jobs: UnboundedReceiver<Job>,
    outbox: Outbox<Resolved>,
    ch_outbox: Outbox<ChannelVideosOutcome>,
    owner_outbox: Outbox<ChannelDetails>,
    sponsor_outbox: Outbox<SponsorOutcome>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            error!(%err, "could not start the net thread's runtime");
            return;
        }
    };
    runtime.block_on(serve(jobs, outbox, ch_outbox, owner_outbox, sponsor_outbox));
    // Don't block app shutdown waiting for stalled `spawn_blocking` network calls (up to 75s+).
    runtime.shutdown_timeout(Duration::from_millis(200));
    debug!("net thread finished");
}

async fn serve(
    mut jobs: UnboundedReceiver<Job>,
    outbox: Outbox<Resolved>,
    ch_outbox: Outbox<ChannelVideosOutcome>,
    owner_outbox: Outbox<ChannelDetails>,
    sponsor_outbox: Outbox<SponsorOutcome>,
) {
    let outbox = std::rc::Rc::new(outbox);
    let ch_outbox = std::rc::Rc::new(ch_outbox);
    let owner_outbox = std::rc::Rc::new(owner_outbox);
    let tasks = tokio::task::LocalSet::new();
    tasks
        .run_until(async move {
            let mut current: Option<TaskHandle<()>> = None;
            let prefetch_inflight = std::rc::Rc::new(std::cell::RefCell::new(
                std::collections::HashSet::<String>::new(),
            ));
            while let Some(job) = jobs.recv().await {
                match job {
                    Job::Cancel => {
                        if let Some(task) = current.take() {
                            task.abort();
                        }
                    }
                    Job::Resolve { request, url } => {
                        if let Some(task) = current.take() {
                            task.abort();
                        }
                        let outbox = std::rc::Rc::clone(&outbox);
                        current = Some(tokio::task::spawn_local(async move {
                            let result = resolve(&url, false).await;
                            outbox.send(Resolved {
                                request,
                                url,
                                result,
                            });
                        }));
                    }
                    Job::ResolveYtDlp { request, url } => {
                        if let Some(task) = current.take() {
                            task.abort();
                        }
                        let outbox = std::rc::Rc::clone(&outbox);
                        current = Some(tokio::task::spawn_local(async move {
                            let result = resolve(&url, true).await;
                            outbox.send(Resolved {
                                request,
                                url,
                                result,
                            });
                        }));
                    }
                    Job::Prefetch { url } => {
                        let mut inflight = prefetch_inflight.borrow_mut();
                        if inflight.len() < 2 && inflight.insert(url.clone()) {
                            drop(inflight);
                            let inflight_ref = std::rc::Rc::clone(&prefetch_inflight);
                            tokio::task::spawn_local(async move {
                                let _ = resolve(&url, false).await;
                                inflight_ref.borrow_mut().remove(&url);
                            });
                        }
                    }
                    Job::ChannelVideos {
                        request,
                        channel_id,
                    } => {
                        if let Some(cached) = channel_cache_get(&channel_id) {
                            ch_outbox.send(ChannelVideosOutcome {
                                request,
                                result: Ok((cached.name, cached.videos)),
                            });
                            continue;
                        }
                        let ch_outbox = std::rc::Rc::clone(&ch_outbox);
                        tokio::task::spawn_local(async move {
                            let id_clone = channel_id.clone();
                            let result = tokio::task::spawn_blocking(move || {
                                youtube::fetch_channel_videos(&id_clone)
                            })
                            .await
                            .unwrap_or_else(|err| Err(format!("channel task failed: {err}")));
                            let projected = match result {
                                Ok(page) => {
                                    channel_cache_put(&channel_id, page.clone());
                                    Ok((page.name, page.videos))
                                }
                                Err(err) => Err(err),
                            };
                            ch_outbox.send(ChannelVideosOutcome {
                                request,
                                result: projected,
                            });
                        });
                    }
                    Job::SponsorSegments { video_id } => {
                        let outbox = sponsor_outbox.clone();
                        tokio::task::spawn_blocking(move || match sponsor::fetch(&video_id) {
                            Ok(segments) => {
                                debug!(%video_id, count = segments.len(), "sponsor segments");
                                outbox.send(SponsorOutcome { video_id, segments });
                            }
                            Err(err) => warn!(%video_id, "no sponsor segments: {err}"),
                        });
                    }
                    Job::YouTubeChannelProfile { reference } => {
                        let owner_outbox = std::rc::Rc::clone(&owner_outbox);
                        tokio::task::spawn_local(async move {
                            let target = reference.clone();
                            let result = tokio::task::spawn_blocking(move || {
                                youtube_channel_profile(&target)
                            })
                            .await
                            .unwrap_or_else(|err| Err(format!("channel task failed: {err}")));
                            owner_outbox.send(ChannelDetails::YouTube { reference, result });
                        });
                    }
                    Job::FetchChannelOwner {
                        page_url,
                        site,
                        channel_id,
                        channel_handle,
                        fallback_name,
                    } => {
                        let owner_outbox = std::rc::Rc::clone(&owner_outbox);
                        tokio::task::spawn_local(async move {
                            let outcome = tokio::task::spawn_blocking(move || {
                                fetch_channel_owner_blocking(
                                    page_url,
                                    site,
                                    channel_id.as_deref(),
                                    channel_handle,
                                    fallback_name,
                                )
                            })
                            .await;
                            if let Ok(outcome) = outcome {
                                owner_outbox.send(ChannelDetails::Owner(outcome));
                            }
                        });
                    }
                }
            }
            if let Some(task) = current {
                task.abort();
            }
        })
        .await;
}

const YOUTUBE_STREAM_CACHE_TTL: Duration = Duration::from_secs(2 * 3600);
const OTHER_STREAM_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const STREAM_CACHE_MAX: usize = 128;

fn stream_cache_ttl(info: &StreamInfo) -> Duration {
    if Site::from_url(&info.page_url) == Site::YouTube {
        YOUTUBE_STREAM_CACHE_TTL
    } else {
        OTHER_STREAM_CACHE_TTL
    }
}

fn shared_cache()
-> &'static parking_lot::Mutex<std::collections::HashMap<String, (StreamInfo, Instant)>> {
    static CACHE: std::sync::OnceLock<
        parking_lot::Mutex<std::collections::HashMap<String, (StreamInfo, Instant)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub fn cache_get(key: &str) -> Option<StreamInfo> {
    let cache = shared_cache().lock();
    cache
        .get(key)
        .filter(|(info, at)| at.elapsed() < stream_cache_ttl(info))
        .map(|(info, _)| info.clone())
}

pub fn cache_put(key: &str, info: &StreamInfo) {
    if info.is_live {
        return;
    }
    let mut cache = shared_cache().lock();
    cache.retain(|_, (entry, at)| at.elapsed() < stream_cache_ttl(entry));
    if cache.len() >= STREAM_CACHE_MAX
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (_, at))| *at)
            .map(|(k, _)| k.clone())
    {
        cache.remove(&oldest);
    }
    let now = Instant::now();
    cache.insert(key.to_owned(), (info.clone(), now));
    if info.page_url != key {
        cache.insert(info.page_url.clone(), (info.clone(), now));
    }
}

pub fn cache_invalidate(key: &str) {
    let mut cache = shared_cache().lock();
    let removed_page = cache.remove(key).map(|(info, _)| info.page_url);
    if let Some(ref page_url) = removed_page {
        cache.remove(page_url);
    }
    let canonical = youtube::extract_video_id(key).map(|id| youtube::canonical_url(&id));
    if let Some(ref canon) = canonical {
        cache.remove(canon);
    }
    cache.retain(|_, (info, _)| {
        info.page_url != key
            && removed_page.as_deref() != Some(info.page_url.as_str())
            && canonical.as_deref() != Some(info.page_url.as_str())
    });
}

pub fn clear_cache() {
    shared_cache().lock().clear();
}

const CHANNEL_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const CHANNEL_CACHE_MAX: usize = 32;
const AVATAR_CACHE_MAX: usize = 64;
const AVATAR_SIZE: u32 = 64;

type ChannelCacheMap = std::collections::HashMap<String, (youtube::ChannelPage, Instant)>;
type AvatarPixels = (u32, u32, Vec<u8>);
type AvatarCacheMap = std::collections::HashMap<String, (AvatarPixels, Instant)>;

fn shared_channel_cache() -> &'static parking_lot::Mutex<ChannelCacheMap> {
    static CACHE: std::sync::OnceLock<parking_lot::Mutex<ChannelCacheMap>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub fn channel_cache_get(channel_id: &str) -> Option<youtube::ChannelPage> {
    let cache = shared_channel_cache().lock();
    cache
        .get(channel_id)
        .filter(|(_, at)| at.elapsed() < CHANNEL_CACHE_TTL)
        .map(|(page, _)| page.clone())
}

pub fn channel_cache_put(channel_id: &str, page: youtube::ChannelPage) {
    let mut cache = shared_channel_cache().lock();
    cache.retain(|_, (_, at)| at.elapsed() < CHANNEL_CACHE_TTL);
    if cache.len() >= CHANNEL_CACHE_MAX
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (_, at))| *at)
            .map(|(k, _)| k.clone())
    {
        cache.remove(&oldest);
    }
    cache.insert(channel_id.to_owned(), (page, Instant::now()));
}

fn shared_avatar_cache() -> &'static parking_lot::Mutex<AvatarCacheMap> {
    static CACHE: std::sync::OnceLock<parking_lot::Mutex<AvatarCacheMap>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub fn channel_avatar_cache_get(channel_id: &str) -> Option<AvatarPixels> {
    let cache = shared_avatar_cache().lock();
    cache
        .get(channel_id)
        .filter(|(_, at)| at.elapsed() < CHANNEL_CACHE_TTL)
        .map(|(pixels, _)| pixels.clone())
}

fn channel_avatar_cache_put(channel_id: &str, pixels: AvatarPixels) {
    let mut cache = shared_avatar_cache().lock();
    cache.retain(|_, (_, at)| at.elapsed() < CHANNEL_CACHE_TTL);
    if cache.len() >= AVATAR_CACHE_MAX
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (_, at))| *at)
            .map(|(k, _)| k.clone())
    {
        cache.remove(&oldest);
    }
    cache.insert(channel_id.to_owned(), (pixels, Instant::now()));
}

fn download_and_decode_avatar(url: &str) -> Option<AvatarPixels> {
    if http::validate_public_url(url).is_err() {
        return None;
    }
    let bytes = match http::get_bytes_with_fallback(url, &[]) {
        Ok(bytes) => bytes,
        Err(err) => {
            debug!(url, %err, "avatar download failed");
            return None;
        }
    };
    let decoded = match http::decode_image_bounded(&bytes) {
        Ok(img) => img,
        Err(err) => {
            debug!(url, %err, "avatar image decode failed");
            return None;
        }
    };
    let rgba = decoded
        .resize_to_fill(
            AVATAR_SIZE,
            AVATAR_SIZE,
            image::imageops::FilterType::Triangle,
        )
        .to_rgba8();
    Some((rgba.width(), rgba.height(), rgba.into_raw()))
}

fn extract_og_image(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let mut twitter_fallback: Option<String> = None;
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("<meta") {
        let start = pos + rel;
        let Some(end_rel) = html[start..].find('>') else {
            break;
        };
        let tag = &html[start..start + end_rel + 1];
        let tag_lower = &lower[start..start + end_rel + 1];
        if (tag_lower.contains("property=\"og:image\"")
            || tag_lower.contains("property='og:image'"))
            && let Some(content) = extract_meta_content(tag, tag_lower)
        {
            return Some(content);
        }
        if twitter_fallback.is_none()
            && (tag_lower.contains("name=\"twitter:image\"")
                || tag_lower.contains("name='twitter:image'"))
            && let Some(content) = extract_meta_content(tag, tag_lower)
        {
            twitter_fallback = Some(content);
        }
        pos = start + end_rel + 1;
    }
    twitter_fallback
}

fn extract_meta_content(tag: &str, tag_lower: &str) -> Option<String> {
    for (needle, quote) in [("content=\"", '"'), ("content='", '\'')] {
        if let Some(idx) = tag_lower.find(needle) {
            let rest = &tag[idx + needle.len()..];
            if let Some(end) = rest.find(quote) {
                let value = rest[..end].trim();
                if !value.is_empty() {
                    return Some(value.to_owned());
                }
            }
        }
    }
    None
}

fn youtube_channel_profile(reference: &str) -> Result<YouTubeChannelProfile, String> {
    let id = youtube::resolve_channel_id(reference)?;
    let (title, avatar_url) = match channel_cache_get(&id) {
        Some(page) if page.name != "Channel" && page.avatar_url.is_some() => {
            (page.name, page.avatar_url)
        }
        _ => youtube::fetch_channel_profile(&id)?,
    };
    let avatar = channel_avatar_cache_get(&id).or_else(|| {
        let pixels = download_and_decode_avatar(avatar_url.as_deref()?)?;
        channel_avatar_cache_put(&id, pixels.clone());
        Some(pixels)
    });
    Ok(YouTubeChannelProfile { id, title, avatar })
}

fn fetch_channel_owner_blocking(
    page_url: String,
    site: Site,
    channel_id: Option<&str>,
    channel_handle: Option<String>,
    fallback_name: Option<String>,
) -> ChannelOwnerOutcome {
    match site {
        Site::YouTube => {
            let Some(channel_id) = channel_id else {
                return ChannelOwnerOutcome {
                    page_url,
                    name: fallback_name,
                    avatar: None,
                };
            };
            let page = channel_cache_get(channel_id).or_else(|| {
                let fetched = youtube::fetch_channel_videos(channel_id).ok()?;
                channel_cache_put(channel_id, fetched.clone());
                Some(fetched)
            });
            let name = page
                .as_ref()
                .map(|p| p.name.clone())
                .filter(|s| !s.is_empty())
                .or(fallback_name);
            let avatar = channel_avatar_cache_get(channel_id).or_else(|| {
                let avatar_url = page.as_ref()?.avatar_url.as_deref()?;
                let pixels = download_and_decode_avatar(avatar_url)?;
                channel_avatar_cache_put(channel_id, pixels.clone());
                Some(pixels)
            });
            ChannelOwnerOutcome {
                page_url,
                name,
                avatar,
            }
        }
        Site::Twitch => {
            let Some(login) = info::channel_from_live_url(&page_url)
                .or(channel_handle)
                .map(|s| s.to_ascii_lowercase())
            else {
                return ChannelOwnerOutcome {
                    page_url,
                    name: fallback_name,
                    avatar: None,
                };
            };
            let cache_key = format!("twitch:{login}");
            let avatar = channel_avatar_cache_get(&cache_key).or_else(|| {
                let img_url = fetch_twitch_avatar_gql(&login).or_else(|| {
                    let url = format!("https://www.twitch.tv/{login}");
                    let html = match http::get_text_with_fallback(&url, &[("Accept", "text/html")])
                    {
                        Ok(html) => html,
                        Err(err) => {
                            debug!(%login, %err, "twitch channel page fetch failed");
                            return None;
                        }
                    };
                    let Some(img_url) = extract_og_image(&html) else {
                        debug!(%login, len = html.len(), "twitch og:image not found");
                        return None;
                    };
                    if !img_url.contains("jtv_user_pictures") && !img_url.contains("profile_image")
                    {
                        debug!(%login, %img_url, "twitch og:image is not a user avatar");
                        return None;
                    }
                    Some(img_url)
                })?;
                let pixels = download_and_decode_avatar(&img_url)?;
                channel_avatar_cache_put(&cache_key, pixels.clone());
                Some(pixels)
            });
            ChannelOwnerOutcome {
                page_url,
                name: fallback_name,
                avatar,
            }
        }
        Site::Kick => {
            let Some(slug) = info::channel_from_live_url(&page_url)
                .or(channel_handle)
                .map(|s| s.to_ascii_lowercase())
            else {
                return ChannelOwnerOutcome {
                    page_url,
                    name: fallback_name,
                    avatar: None,
                };
            };
            let cache_key = format!("kick:{slug}");
            let mut name = fallback_name;
            let mut avatar = channel_avatar_cache_get(&cache_key);
            if avatar.is_none() {
                let url = format!("https://kick.com/api/v2/channels/{slug}");
                match http::get_bytes_with_fallback(&url, &[("Accept", "application/json")]) {
                    Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                        Ok(json) => {
                            if let Some(username) = json
                                .pointer("/user/username")
                                .and_then(serde_json::Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                name = Some(username.to_owned());
                            }
                            if let Some(pic_url) = json
                                .pointer("/user/profile_pic")
                                .or_else(|| json.pointer("/user/profilepic"))
                                .and_then(serde_json::Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                if let Some(pixels) = download_and_decode_avatar(pic_url) {
                                    channel_avatar_cache_put(&cache_key, pixels.clone());
                                    avatar = Some(pixels);
                                }
                            } else {
                                debug!(%slug, "kick channel JSON missing user profile_pic");
                            }
                        }
                        Err(err) => debug!(%slug, %err, "kick channel JSON parse failed"),
                    },
                    Err(err) => debug!(%slug, %err, "kick channel API fetch failed"),
                }
            }
            ChannelOwnerOutcome {
                page_url,
                name,
                avatar,
            }
        }
        _ => ChannelOwnerOutcome {
            page_url,
            name: fallback_name,
            avatar: None,
        },
    }
}

fn fetch_twitch_avatar_gql(login: &str) -> Option<String> {
    let body = serde_json::json!({
        "query": "query($login: String!) { user(login: $login) { profileImageURL(width: 70) } }",
        "variables": { "login": login }
    });
    let resp = http::post_json(
        "https://gql.twitch.tv/gql",
        &body,
        &[("Client-Id", "kimne78kx3ncx6brgo4mv6wki5h1ko")],
    )
    .ok()?;
    resp.pointer("/data/user/profileImageURL")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn force_ytdlp() -> bool {
    crate::config::environment("LATERNA_FORCE_YTDLP").is_some_and(|v| !v.is_empty() && v != "0")
}

async fn resolve(url: &str, only_ytdlp: bool) -> Result<StreamInfo, ResolveError> {
    if !only_ytdlp {
        if let Some(info) = cache_get(url) {
            return Ok(info);
        }
        if Site::from_url(url) == Site::YouTube
            && !force_ytdlp()
            && let Some(video_id) = youtube::extract_video_id(url)
        {
            let canonical = youtube::canonical_url(&video_id);
            if let Some(info) = cache_get(&canonical) {
                return Ok(info);
            }
            let started = Instant::now();
            let owned_url = url.to_owned();
            let owned_id = video_id.clone();
            let native = tokio::task::spawn_blocking(move || {
                youtube::resolve_youtube(&owned_id, &owned_url)
            })
            .await;
            match native {
                Ok(Ok(info)) => {
                    let elapsed = started.elapsed().as_secs_f64();
                    info!(
                        "resolved YouTube via {} in {:.0} ms: {:?}, {} qualities, {} subtitles, storyboard: {}, live: {}",
                        info.source,
                        elapsed * 1000.0,
                        info.title,
                        info.qualities.len(),
                        info.subtitles.len(),
                        info.storyboard.is_some(),
                        info.is_live,
                    );
                    cache_put(url, &info);
                    return Ok(info);
                }
                Ok(Err(err)) => {
                    warn!(%video_id, "native YouTube resolver failed ({err}), falling back to yt-dlp");
                }
                Err(err) => {
                    warn!(%video_id, "native YouTube task failed ({err}), falling back to yt-dlp");
                }
            }
        }
    }

    let info = resolve_ytdlp(url).await?;
    cache_put(url, &info);
    Ok(info)
}

async fn resolve_ytdlp(url: &str) -> Result<StreamInfo, ResolveError> {
    let Some(program) = find_ytdlp() else {
        warn!("yt-dlp not found");
        return Err(ResolveError::Missing);
    };
    info!("resolving {url} with {}", program.display());
    let started = Instant::now();
    let site = Site::from_url(url);
    let (mut command, _cookies) = ytdlp_command(&program, site);
    command.args([
        "--ignore-config",
        "-J",
        "--no-playlist",
        "--no-warnings",
        "--no-progress",
        "--no-check-formats",
        "--socket-timeout",
        "10",
    ]);
    if site == Site::YouTube {
        command.args(["--extractor-args", "youtube:skip=translated_subs"]);
    }
    command
        .arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, _job) = spawn_ytdlp(&mut command).map_err(failed)?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read_capped = |pipe: Option<tokio::process::ChildStdout>, limit: usize| async move {
        let Some(mut pipe) = pipe else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        while out.len() < limit {
            match tokio::io::AsyncReadExt::read(&mut pipe, &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let keep = n.min(limit - out.len());
                    out.extend_from_slice(&buf[..keep]);
                }
            }
        }
        out
    };
    let read_err_capped = |pipe: Option<tokio::process::ChildStderr>, limit: usize| async move {
        let Some(mut pipe) = pipe else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while out.len() < limit {
            match tokio::io::AsyncReadExt::read(&mut pipe, &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let keep = n.min(limit - out.len());
                    out.extend_from_slice(&buf[..keep]);
                }
            }
        }
        out
    };
    let output_fut = async {
        let (out_bytes, err_bytes, status) = tokio::join!(
            read_capped(stdout, 16 * 1024 * 1024),
            read_err_capped(stderr, 64 * 1024),
            child.wait()
        );
        status.map(|s| (s, out_bytes, err_bytes))
    };
    let (status, out_bytes, err_bytes) = tokio::time::timeout(RESOLVE_TIMEOUT, output_fut)
        .await
        .map_err(|_| failed("yt-dlp took too long".into()))?
        .map_err(|err| failed(format!("yt-dlp failed: {err}")))?;
    let elapsed = started.elapsed().as_secs_f64();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&err_bytes);
        warn!(
            "yt-dlp failed after {elapsed:.1} s ({}): {}",
            status,
            stderr.trim()
        );
        return Err(failed(error_line(&stderr)));
    }
    let json = String::from_utf8_lossy(&out_bytes);
    let info = StreamInfo::parse(&json, url).map_err(failed)?;
    info!(
        "resolved in {elapsed:.1} s: {:?}, {} qualities, audio: {}, {} subtitles, storyboard: {}, live: {}",
        info.title,
        info.qualities.len(),
        info.audio.is_some(),
        info.subtitles.len(),
        info.storyboard.is_some(),
        info.is_live,
    );
    Ok(info)
}

/// yt-dlp with the account the user is signed in to on `site`, if any. The cookies are deleted
/// when the second value is dropped.
fn ytdlp_command(program: &Path, site: Site) -> (Command, Option<impl Drop>) {
    let mut command = Command::new(program);
    let cookies = crate::auth::Platform::from_site(site)
        .and_then(|platform| crate::auth::global().temp_cookie_file(platform));
    if let Some(cookies) = &cookies {
        command.arg("--cookies").arg(cookies.path());
    }
    if site == Site::Kick
        && let Some(agent) = crate::auth::global().user_agent(crate::auth::Platform::Kick)
    {
        command.arg("--user-agent").arg(agent);
    }
    (command, cookies)
}

/// Starts yt-dlp without a window. It and everything it starts ends when the job is dropped.
fn spawn_ytdlp(command: &mut Command) -> Result<(tokio::process::Child, Option<ChildJob>), String> {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
        .spawn()
        .map_err(|err| format!("could not run yt-dlp: {err}"))?;
    // Assign yt-dlp to a Job Object that terminates the entire process tree if the job is
    // dropped. It starts suspended, so it is in the job before it can start its
    // PyInstaller inner child, which then inherits the job too.
    let pid = child.id();
    let job = pid.and_then(ChildJob::attach_pid);
    if !pid.is_some_and(resume_suspended) {
        // `kill_on_drop` ends the suspended process.
        return Err("could not start yt-dlp".into());
    }
    Ok((child, job))
}

fn failed(text: String) -> ResolveError {
    ResolveError::Failed(text)
}

/// What yt-dlp said went wrong, for a toast.
fn error_line(stderr: &str) -> String {
    let line = stderr
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix("ERROR:"))
        .or_else(|| stderr.lines().rev().find(|line| !line.trim().is_empty()))
        .unwrap_or("yt-dlp failed")
        .trim();
    // "[youtube] abc: Video unavailable" → "Video unavailable"
    let line = match line.strip_prefix('[') {
        Some(rest) => rest.split_once("] ").map_or(line, |(_, message)| {
            message.split_once(": ").map_or(message, |(_, text)| text)
        }),
        None => line,
    };
    let mut text: String = line.chars().take(ERROR_LIMIT).collect();
    if text.len() < line.len() {
        text.push('…');
    }
    text
}

/// RAII Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so that PyInstaller
/// `yt-dlp.exe` child trees are terminated cleanly when the resolve future is cancelled or times out.
struct ChildJob(usize);

impl ChildJob {
    fn attach_pid(pid: u32) -> Option<Self> {
        use std::ffi::c_void;

        const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
        const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
        const PROCESS_SET_QUOTA: u32 = 0x0100;
        const PROCESS_TERMINATE: u32 = 0x0001;

        #[repr(C)]
        #[derive(Default)]
        struct JobObjectBasicLimitInformation {
            per_process_user_time_limit: i64,
            per_job_user_time_limit: i64,
            limit_flags: u32,
            minimum_working_set_size: usize,
            maximum_working_set_size: usize,
            active_process_limit: u32,
            affinity: usize,
            priority_class: u32,
            scheduling_class: u32,
        }

        #[repr(C)]
        #[derive(Default)]
        struct IoCounters {
            read_operation_count: u64,
            write_operation_count: u64,
            other_operation_count: u64,
            read_transfer_count: u64,
            write_transfer_count: u64,
            other_transfer_count: u64,
        }

        #[repr(C)]
        #[derive(Default)]
        struct JobObjectExtendedLimitInformation {
            basic_limit_information: JobObjectBasicLimitInformation,
            io_info: IoCounters,
            process_memory_limit: usize,
            job_memory_limit: usize,
            peak_process_memory_used: usize,
            peak_job_memory_used: usize,
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateJobObjectW(attrs: *const c_void, name: *const u16) -> *mut c_void;
            fn SetInformationJobObject(
                job: *mut c_void,
                class: u32,
                info: *const c_void,
                len: u32,
            ) -> i32;
            fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }

        // SAFETY: All Win32 pointers and struct sizes match `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&raw const info).cast(),
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                let _ = CloseHandle(job);
                return None;
            }
            let proc = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if proc.is_null() {
                let _ = CloseHandle(job);
                return None;
            }
            let assigned = AssignProcessToJobObject(job, proc);
            let _ = CloseHandle(proc);
            if assigned == 0 {
                let _ = CloseHandle(job);
                return None;
            }
            Some(Self(job as usize))
        }
    }
}

/// Resumes a process started with `CREATE_SUSPENDED`. Returns whether it now runs.
fn resume_suspended(pid: u32) -> bool {
    use std::ffi::c_void;
    const PROCESS_SUSPEND_RESUME: u32 = 0x0800;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtResumeProcess(process: *mut c_void) -> i32;
    }
    // SAFETY: the handle is checked for null, used for one call, and closed exactly once.
    unsafe {
        let process = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
        if process.is_null() {
            return false;
        }
        let status = NtResumeProcess(process);
        let _ = CloseHandle(process);
        status >= 0
    }
}

impl Drop for ChildJob {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        // SAFETY: `self.0` is a valid Job Object handle owned exclusively by `ChildJob`.
        unsafe {
            let _ = CloseHandle(self.0 as *mut std::ffi::c_void);
        }
    }
}

/// `LATERNA_YTDLP`, then next to Laterna, then on PATH.
fn find_ytdlp() -> Option<PathBuf> {
    find_tool("LATERNA_YTDLP", "yt-dlp.exe")
}

/// The program that `variable` names, or `file_name` next to Laterna or on PATH.
fn find_tool(variable: &str, file_name: &str) -> Option<PathBuf> {
    if let Some(path) = crate::config::environment(variable) {
        let path = PathBuf::from(path);
        if is_file(&path) {
            return Some(path);
        }
        warn!("{variable} is not a file: {}", path.display());
        return None;
    }
    let beside = std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name(file_name));
    let path = std::env::var_os("PATH").unwrap_or_default();
    beside
        .into_iter()
        .chain(std::env::split_paths(&path).map(|dir| dir.join(file_name)))
        .find(|candidate| is_file(candidate))
}

fn is_file(path: &Path) -> bool {
    path.metadata().is_ok_and(|meta| meta.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_links_from_paths() {
        assert!(is_link("https://youtu.be/x"));
        assert!(is_link("HTTP://example.com"));
        assert!(!is_link("C:\\videos\\a.mkv"));
        assert!(!is_link("http"));
        assert!(!is_link("ftp://example.com"));
    }

    #[test]
    fn detects_known_sites_from_urls() {
        assert_eq!(
            Site::from_url("https://www.youtube.com/watch?v=abc"),
            Site::YouTube
        );
        assert_eq!(Site::from_url("https://youtu.be/abc"), Site::YouTube);
        assert_eq!(
            Site::from_url("https://music.youtube.com/watch?v=abc"),
            Site::YouTube
        );
        assert_eq!(Site::from_url("https://www.twitch.tv/shroud"), Site::Twitch);
        assert_eq!(Site::from_url("https://kick.com/xqc"), Site::Kick);
        assert_eq!(Site::from_url("https://x.com/user/status/1"), Site::X);
        assert_eq!(Site::from_url("https://vimeo.com/12345"), Site::Vimeo);
        assert_eq!(
            Site::from_url("https://www.reddit.com/r/videos/"),
            Site::Reddit
        );
        assert_eq!(
            Site::from_url("https://www.tiktok.com/@a/video/1"),
            Site::TikTok
        );
        assert_eq!(
            Site::from_url("https://www.bilibili.com/video/BV1"),
            Site::Bilibili
        );
        assert_eq!(
            Site::from_url("https://www.dailymotion.com/video/x1"),
            Site::Dailymotion
        );
        assert_eq!(Site::from_url("https://streamable.com/abc"), Site::Generic);
        assert_eq!(Site::from_url("C:\\videos\\a.mkv"), Site::None);
        assert_eq!(
            Site::YouTube.opening_label("https://youtu.be/abc"),
            "Opening YouTube"
        );
        assert_eq!(
            Site::Generic.opening_label("https://www.streamable.com/abc"),
            "Opening streamable.com"
        );
    }

    #[test]
    fn keeps_only_the_error() {
        let stderr = "WARNING: something\nERROR: [youtube] abc123: Video unavailable\n";
        assert_eq!(error_line(stderr), "Video unavailable");
        assert_eq!(
            error_line("ERROR: Unsupported URL: x"),
            "Unsupported URL: x"
        );
        assert_eq!(error_line("Traceback\n  boom\n"), "boom");
        assert_eq!(error_line(""), "yt-dlp failed");
        assert_eq!(
            error_line(&"x".repeat(300)).chars().count(),
            ERROR_LIMIT + 1
        );
    }

    #[test]
    fn extracts_og_image_regardless_of_attribute_order() {
        let html1 = r#"<html><head><meta property="og:image" content="https://static-cdn.jtvnw.net/jtv_user_pictures/abc-profile_image-300x300.png"></head></html>"#;
        assert_eq!(
            extract_og_image(html1).as_deref(),
            Some("https://static-cdn.jtvnw.net/jtv_user_pictures/abc-profile_image-300x300.png")
        );

        let html2 = r#"<html><head><META content='https://static-cdn.jtvnw.net/jtv_user_pictures/xyz-profile_image-300x300.png' PROPERTY='og:image' /></head></html>"#;
        assert_eq!(
            extract_og_image(html2).as_deref(),
            Some("https://static-cdn.jtvnw.net/jtv_user_pictures/xyz-profile_image-300x300.png")
        );
    }

    #[test]
    #[ignore]
    fn live_fetches_twitch_and_kick_avatars() {
        let tw = fetch_channel_owner_blocking(
            "https://www.twitch.tv/coopertv".into(),
            Site::Twitch,
            None,
            Some("coopertv".into()),
            Some("coopertv".into()),
        );
        let (tw_w, tw_h, tw_raw) = tw
            .avatar
            .unwrap_or_else(|| panic!("expected Twitch avatar for coopertv"));
        assert_eq!((tw_w, tw_h, tw_raw.len()), (64, 64, 64 * 64 * 4));

        let kk = fetch_channel_owner_blocking(
            "https://kick.com/eslcs".into(),
            Site::Kick,
            None,
            Some("eslcs".into()),
            Some("eslcs".into()),
        );
        let (kk_w, kk_h, kk_raw) = kk
            .avatar
            .unwrap_or_else(|| panic!("expected Kick avatar for eslcs"));
        assert_eq!((kk_w, kk_h, kk_raw.len()), (64, 64, 64 * 64 * 4));
    }
}

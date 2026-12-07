//! Turns links to web pages into URLs mpv can play, by asking yt-dlp on a thread of its own.

pub mod disk_cache;
pub mod http;
pub mod info;
pub mod proxy;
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
/// Errors longer than this are cut, as they are shown in a toast.
const ERROR_LIMIT: usize = 160;

/// Whether `text` is a link to resolve rather than a file.
pub fn is_link(text: &str) -> bool {
    let lower = text.get(..8).unwrap_or(text).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Known streaming sites that get a branded icon in the title bar and loading overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let host = host_port.split(':').next()?;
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

enum Job {
    Resolve { request: u64, url: String },
    ResolveYtDlp { request: u64, url: String },
    Prefetch { url: String },
    ChannelVideos { request: u64, channel_id: String },
    PrefetchChannelVideos { channel_id: String },
    Cancel,
}

/// The main thread's side.
pub struct Resolver {
    jobs: Option<UnboundedSender<Job>>,
    inbox: Inbox<Resolved>,
    channel_inbox: Inbox<ChannelVideosOutcome>,
    thread: Option<JoinHandle<()>>,
    next: std::cell::Cell<u64>,
    next_channel: std::cell::Cell<u64>,
}

impl Resolver {
    pub fn spawn(notifier: HostNotifier) -> std::io::Result<Self> {
        let (jobs, receiver) = unbounded_channel();
        let (outbox, inbox) = mailbox(notifier, Notice::Stream);
        let (ch_outbox, channel_inbox) = mailbox(notifier, Notice::Stream);
        let thread = thread::Builder::new()
            .name("net".into())
            .spawn(move || net_thread(receiver, outbox, ch_outbox))?;
        Ok(Self {
            jobs: Some(jobs),
            inbox,
            channel_inbox,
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
        let sent = self
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(Job::ChannelVideos { request, channel_id }).is_ok());
        sent.then_some(request)
    }

    /// Low-priority background prefetch for a YouTube channel's latest videos.
    pub fn prefetch_channel_videos(&self, channel_id: String) {
        if channel_cache_get(&channel_id).is_some() {
            return;
        }
        if let Some(jobs) = self.jobs.as_ref() {
            let _ = jobs.send(Job::PrefetchChannelVideos { channel_id });
        }
    }

    pub fn drain_channel_videos(&self) -> Vec<ChannelVideosOutcome> {
        self.channel_inbox.drain()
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
    runtime.block_on(serve(jobs, outbox, ch_outbox));
    debug!("net thread finished");
}

async fn serve(
    mut jobs: UnboundedReceiver<Job>,
    outbox: Outbox<Resolved>,
    ch_outbox: Outbox<ChannelVideosOutcome>,
) {
    let outbox = std::rc::Rc::new(outbox);
    let ch_outbox = std::rc::Rc::new(ch_outbox);
    let tasks = tokio::task::LocalSet::new();
    tasks
        .run_until(async move {
            let mut current: Option<TaskHandle<()>> = None;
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
                        tokio::task::spawn_local(async move {
                            let _ = resolve(&url, false).await;
                        });
                    }
                    Job::ChannelVideos {
                        request,
                        channel_id,
                    } => {
                        if let Some(cached) = channel_cache_get(&channel_id) {
                            ch_outbox.send(ChannelVideosOutcome {
                                request,
                                result: Ok(cached),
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
                            if let Ok((ref name, ref videos)) = result {
                                channel_cache_put(&channel_id, name.clone(), videos.clone());
                            }
                            ch_outbox.send(ChannelVideosOutcome {
                                request,
                                result,
                            });
                        });
                    }
                    Job::PrefetchChannelVideos { channel_id } => {
                        if channel_cache_get(&channel_id).is_some() {
                            continue;
                        }
                        tokio::task::spawn_local(async move {
                            let id_clone = channel_id.clone();
                            let result = tokio::task::spawn_blocking(move || {
                                youtube::fetch_channel_videos(&id_clone)
                            })
                            .await;
                            if let Ok(Ok((name, videos))) = result {
                                channel_cache_put(&channel_id, name, videos);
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

const STREAM_CACHE_TTL: Duration = Duration::from_secs(4 * 3600);
const STREAM_CACHE_MAX: usize = 128;

fn shared_cache() -> &'static parking_lot::Mutex<std::collections::HashMap<String, (StreamInfo, Instant)>> {
    static CACHE: std::sync::OnceLock<
        parking_lot::Mutex<std::collections::HashMap<String, (StreamInfo, Instant)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub fn cache_get(key: &str) -> Option<StreamInfo> {
    let cache = shared_cache().lock();
    cache
        .get(key)
        .filter(|(_, at)| at.elapsed() < STREAM_CACHE_TTL)
        .map(|(info, _)| info.clone())
}

pub fn cache_put(key: &str, info: &StreamInfo) {
    if info.is_live {
        return;
    }
    let mut cache = shared_cache().lock();
    cache.retain(|_, (_, at)| at.elapsed() < STREAM_CACHE_TTL);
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
    shared_cache().lock().remove(key);
}

const CHANNEL_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const CHANNEL_CACHE_MAX: usize = 32;

type ChannelCacheMap =
    std::collections::HashMap<String, (String, Vec<youtube::ChannelVideo>, Instant)>;

fn shared_channel_cache() -> &'static parking_lot::Mutex<ChannelCacheMap> {
    static CACHE: std::sync::OnceLock<parking_lot::Mutex<ChannelCacheMap>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub fn channel_cache_get(channel_id: &str) -> Option<(String, Vec<youtube::ChannelVideo>)> {
    let cache = shared_channel_cache().lock();
    cache
        .get(channel_id)
        .filter(|(_, _, at)| at.elapsed() < CHANNEL_CACHE_TTL)
        .map(|(name, videos, _)| (name.clone(), videos.clone()))
}

pub fn channel_cache_put(channel_id: &str, name: String, videos: Vec<youtube::ChannelVideo>) {
    let mut cache = shared_channel_cache().lock();
    cache.retain(|_, (_, _, at)| at.elapsed() < CHANNEL_CACHE_TTL);
    if cache.len() >= CHANNEL_CACHE_MAX
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (_, _, at))| *at)
            .map(|(k, _)| k.clone())
    {
        cache.remove(&oldest);
    }
    cache.insert(channel_id.to_owned(), (name, videos, Instant::now()));
}

fn force_ytdlp() -> bool {
    std::env::var_os("LATERNA_FORCE_YTDLP").is_some_and(|v| !v.is_empty() && v != "0")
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
    let mut command = Command::new(&program);
    command.args([
        "-J",
        "--no-playlist",
        "--no-warnings",
        "--no-progress",
        "--no-check-formats",
        "--socket-timeout",
        "10",
    ]);
    if Site::from_url(url) == Site::YouTube {
        command.args(["--extractor-args", "youtube:skip=translated_subs"]);
    }
    let child = command
        .arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|err| failed(format!("could not run yt-dlp: {err}")))?;
    let output = tokio::time::timeout(RESOLVE_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| failed("yt-dlp took too long".into()))?
        .map_err(|err| failed(format!("yt-dlp failed: {err}")))?;
    let elapsed = started.elapsed().as_secs_f64();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!(
            "yt-dlp failed after {elapsed:.1} s ({}): {}",
            output.status,
            stderr.trim()
        );
        return Err(failed(error_line(&stderr)));
    }
    let json = String::from_utf8_lossy(&output.stdout);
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

/// `LATERNA_YTDLP`, then next to Laterna, then on PATH.
fn find_ytdlp() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("LATERNA_YTDLP") {
        let path = PathBuf::from(path);
        if is_file(&path) {
            return Some(path);
        }
        warn!("LATERNA_YTDLP is not a file: {}", path.display());
        return None;
    }
    let beside = std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name("yt-dlp.exe"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    beside
        .into_iter()
        .chain(std::env::split_paths(&path).map(|dir| dir.join("yt-dlp.exe")))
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
        assert_eq!(Site::from_url("https://www.youtube.com/watch?v=abc"), Site::YouTube);
        assert_eq!(Site::from_url("https://youtu.be/abc"), Site::YouTube);
        assert_eq!(Site::from_url("https://music.youtube.com/watch?v=abc"), Site::YouTube);
        assert_eq!(Site::from_url("https://www.twitch.tv/shroud"), Site::Twitch);
        assert_eq!(Site::from_url("https://kick.com/xqc"), Site::Kick);
        assert_eq!(Site::from_url("https://x.com/user/status/1"), Site::X);
        assert_eq!(Site::from_url("https://vimeo.com/12345"), Site::Vimeo);
        assert_eq!(Site::from_url("https://www.reddit.com/r/videos/"), Site::Reddit);
        assert_eq!(Site::from_url("https://www.tiktok.com/@a/video/1"), Site::TikTok);
        assert_eq!(Site::from_url("https://www.bilibili.com/video/BV1"), Site::Bilibili);
        assert_eq!(Site::from_url("https://www.dailymotion.com/video/x1"), Site::Dailymotion);
        assert_eq!(Site::from_url("https://streamable.com/abc"), Site::Generic);
        assert_eq!(Site::from_url("C:\\videos\\a.mkv"), Site::None);
        assert_eq!(Site::YouTube.opening_label("https://youtu.be/abc"), "Opening YouTube");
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
}

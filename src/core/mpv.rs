//! The mpv thread and the main thread's client for it.
//!
//! The mpv thread owns the `mpv_handle` and is the only thread that issues commands or reads
//! properties. The main thread only ever calls `mpv_wakeup`, through [`WakeHandle`].

use std::cell::{Cell, RefCell};
use std::convert::Infallible;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TryRecvError, unbounded};
use tracing::{debug, error, info, warn};

use super::ffi::{self, MpvApi};
use super::storage::{Progress, Storage};
use crate::platform::win32::{HostNotifier, VideoWindowId};

/// mpv reports `time-pos` for every frame.
const TIME_POS_INTERVAL: Duration = Duration::from_millis(250);
/// How often cache duration updates are forwarded while buffering.
const CACHE_INTERVAL: Duration = Duration::from_millis(500);
/// How often progress is saved during playback, in case Laterna doesn't get to save it on exit.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(10);

const MEDIA_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "webm", "avi", "mov", "wmv", "flv", "ts", "m2ts", "mts", "mpg", "mpeg",
    "ogv", "3gp", "mp3", "m4a", "flac", "wav", "ogg", "opus", "aac", "wma",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RepeatMode {
    #[default]
    Off,
    Current,
    Playlist,
}

impl RepeatMode {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Current,
            Self::Current => Self::Playlist,
            Self::Playlist => Self::Off,
        }
    }

    pub fn as_i32(self) -> i32 {
        match self {
            Self::Off => 0,
            Self::Current => 1,
            Self::Playlist => 2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Repeat: Off",
            Self::Current => "Repeat: Current",
            Self::Playlist => "Repeat: Playlist",
        }
    }
}

pub enum PlayerCommand {
    LoadFile(String),
    /// Plays the silent looping launch intro without recording it to history.
    LoadIntro(String),
    /// A resolved link. Its page stands in for it in the watch history.
    LoadStream(StreamLoad),
    /// Stops the current playback immediately (e.g. before resolving the next video).
    Stop,
    /// Picks an audio or subtitle track by mpv's ID; `None` turns it off.
    SetTrack(TrackKind, Option<i64>),
    /// Adds a subtitle file or URL, and shows it.
    AddSubtitle {
        url: String,
        title: String,
        language: String,
    },
    TogglePause,
    SetPaused(bool),
    SeekRelative(i32),
    /// In seconds from the start.
    SeekAbsolute(f64),
    /// Like `SeekAbsolute`, but never lands on a keyframe before the target.
    SeekExact(f64),
    /// Parts of the current media that something else has put into the cache.
    AddCacheRanges(Vec<(f64, f64)>),
    /// Asks for a [`PlayerEvent::TimePos`] right away.
    RefreshTimePos,
    /// From 0 to 100.
    /// From 0 to [`MAX_VOLUME`].
    SetVolume(f64),
    /// Added to the volume, which stays between 0 and [`MAX_VOLUME`]. Without `may_boost` it
    /// doesn't pass 100 on the way up.
    AdjustVolume {
        change: f64,
        may_boost: bool,
    },
    ToggleMute,
    SetMute(bool),
    PlaylistPrev,
    PlaylistNext,
    SetSpeed(f64),
    /// Adjusts subtitle delay in seconds, or resets it to zero with `None`.
    AdjustSubtitleDelay(Option<f64>),
    CycleRepeat,
    SetPersonalMode(bool),
    SetBuffer {
        forward_secs: u32,
        backward_secs: u32,
    },
    TakeScreenshot {
        dest: std::path::PathBuf,
        include_subtitles: bool,
    },
    Quit,
}

pub struct StreamLoad {
    pub page_url: String,
    pub video_url: String,
    /// Played next to a video-only `video_url`.
    pub audio_url: Option<String>,
    pub title: String,
    pub channel: Option<String>,
    pub channel_id: Option<String>,
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    /// Where to start. `None` resumes from the history, unless the stream is live.
    pub start: Option<f64>,
    pub live: bool,
    /// Single-variant HLS VOD: limit lavf probe duration for faster startup.
    pub is_hls_vod: bool,
    /// Audio-only quality selected on an HLS stream (disables video track).
    pub audio_only: bool,
    pub is_personal: bool,
    pub initial_cache_ranges: Vec<(f64, f64)>,
    pub load_id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    Subtitle,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    pub id: i64,
    pub kind: TrackKind,
    /// A title and language as mpv knows them, for the menu.
    pub label: String,
    pub selected: bool,
    /// For a subtitle that was added from a URL.
    pub external: Option<String>,
}

pub enum PlayerEvent {
    /// `mpv_initialize` succeeded. Carries the main thread's only access to the handle.
    Ready(WakeHandle),
    /// A file was loaded (`true`) or has ended (`false`).
    FileLoaded(bool),
    /// The loaded file, sent just before `FileLoaded(true)`. Absent if mpv can't say.
    Path(String),
    /// Video output is (re)configured, so mpv's inner window exists.
    VideoConfigured,
    /// Width divided by height as displayed. `None` without video.
    VideoAspect(Option<f64>),
    /// Active output video dimensions `(width, height)`. `None` without video.
    VideoResolution(Option<(u32, u32)>),
    /// Sent a few times per second, and at once after a seek or when pausing or resuming.
    TimePos(Option<f64>),
    Duration(Option<f64>),
    Paused(Option<bool>),
    /// From 0 to 100.
    /// From 0 to [`MAX_VOLUME`].
    Volume(f64),
    Muted(Option<bool>),
    /// The file's title, or its name if it has none.
    Title(Option<String>),
    /// The audio and subtitle tracks, after any change to them.
    Tracks(Vec<Track>),
    /// The loaded file starts where it was left, at this many seconds.
    Resumed(f64),
    /// Playback speed multiplier (e.g. 1.0, 1.5, 2.0).
    Speed(Option<f64>),
    /// The updated subtitle delay in seconds.
    SubtitleDelay(f64),
    /// Active repeat mode.
    Repeat(RepeatMode),
    /// Network demuxer cache duration in seconds, or `None` for local/uncached media.
    CacheDuration(Option<f64>),
    /// Merged cached time ranges `(start, end)` in seconds across the current media.
    CacheRanges(Vec<(f64, f64)>),
    /// Whether the playlist has more than one item (enables prev/next buttons).
    HasPlaylist(bool),
    /// Opening or playing a file/stream failed.
    LoadFailed { load_id: u64, reason: String },
    /// A screenshot was saved to disk.
    ScreenshotSaved(std::path::PathBuf),
    /// Taking a screenshot failed.
    ScreenshotFailed(String),
    /// The mpv thread wants to destroy its handle and waits for the [`WakeHandle`] to be dropped.
    Exiting,
}

/// Lets the main thread interrupt `mpv_wait_event`, and nothing else.
///
/// The mpv thread doesn't destroy the handle until this is dropped, which disconnects `_release`.
/// Without that, a `Quit` picked up early could free the handle just before `mpv_wakeup` uses it.
pub struct WakeHandle {
    ctx: *mut ffi::MpvHandle,
    wakeup: unsafe extern "C" fn(*mut ffi::MpvHandle),
    _release: Sender<Infallible>,
}

// SAFETY: the pointer is only passed to `mpv_wakeup`, which is thread-safe, and it stays valid
// until this value is dropped (see the type's docs).
unsafe impl Send for WakeHandle {}

impl WakeHandle {
    /// Creates a [`WakeHandle`] for `ctx`.
    ///
    /// # Safety
    /// `ctx` must be a valid, non-null `mpv_handle` that remains alive until the returned
    /// `Receiver<Infallible>` disconnects (when this [`WakeHandle`] is dropped).
    pub(crate) unsafe fn new(api: MpvApi, ctx: *mut ffi::MpvHandle) -> (Self, Receiver<Infallible>) {
        let (release, released) = unbounded();
        let wake = Self {
            ctx,
            wakeup: api.wakeup,
            _release: release,
        };
        (wake, released)
    }

    pub(crate) fn wake(&self) {
        // SAFETY: the mpv thread waits for `self` to be dropped before destroying `ctx`.
        unsafe { (self.wakeup)(self.ctx) }
    }
}

/// Sends events to the main thread, with at most one window message pending at a time.
struct EventSender {
    events: Sender<PlayerEvent>,
    wakeup_pending: Arc<AtomicBool>,
    notifier: HostNotifier,
}

impl EventSender {
    fn send(&self, event: PlayerEvent) {
        if self.events.send(event).is_err() {
            debug!("player event dropped: the main thread no longer listens");
            return;
        }
        if !self.wakeup_pending.swap(true, Ordering::AcqRel)
            && let Err(err) = self.notifier.post_player_event()
        {
            self.wakeup_pending.store(false, Ordering::Release);
            error!(%err, "could not post WM_APP_PLAYER_EVENT");
        }
    }
}

/// The main thread's side of the player.
pub struct PlayerClient {
    commands: Sender<PlayerCommand>,
    events: RefCell<Option<Receiver<PlayerEvent>>>,
    wakeup_pending: Arc<AtomicBool>,
    wake: RefCell<Option<WakeHandle>>,
    thread: RefCell<Option<JoinHandle<()>>>,
}

impl PlayerClient {
    pub fn spawn(
        api: MpvApi,
        video: VideoWindowId,
        notifier: HostNotifier,
        storage: Storage,
    ) -> std::io::Result<Self> {
        let (command_tx, command_rx) = unbounded();
        let (event_tx, event_rx) = unbounded();
        let wakeup_pending = Arc::new(AtomicBool::new(false));
        let sender = EventSender {
            events: event_tx,
            wakeup_pending: Arc::clone(&wakeup_pending),
            notifier,
        };
        let thread = thread::Builder::new()
            .name("mpv".into())
            .spawn(move || mpv_thread(command_rx, api, video, sender, storage))?;
        Ok(Self {
            commands: command_tx,
            events: RefCell::new(Some(event_rx)),
            wakeup_pending,
            wake: RefCell::new(None),
            thread: RefCell::new(Some(thread)),
        })
    }

    /// Returns `false` if the mpv thread has exited and can't receive the command.
    pub fn send(&self, command: PlayerCommand) -> bool {
        if self.commands.send(command).is_err() {
            return false;
        }
        // Before `Ready` there is nothing to wake; `attach_wake` covers commands sent until then.
        if let Some(wake) = self.wake.borrow().as_ref() {
            wake.wake();
        }
        true
    }

    /// Takes the wake handle from [`PlayerEvent::Ready`], and wakes the mpv thread for any command
    /// sent before it arrived.
    pub fn attach_wake(&self, wake: WakeHandle) {
        wake.wake();
        self.wake.replace(Some(wake));
    }

    /// Allows the mpv thread to destroy its handle.
    pub fn release_wake(&self) {
        self.wake.replace(None);
    }

    /// Must be called before draining with [`Self::next_event`], so that an event sent meanwhile
    /// posts a new message.
    pub fn clear_wakeup_flag(&self) {
        self.wakeup_pending.swap(false, Ordering::AcqRel);
    }

    pub fn next_event(&self) -> Option<PlayerEvent> {
        self.events.borrow().as_ref()?.try_recv().ok()
    }

    pub fn is_finished(&self) -> bool {
        self.thread
            .borrow()
            .as_ref()
            .is_none_or(JoinHandle::is_finished)
    }

    /// Waits for the mpv thread. Only for use after the message loop has ended.
    pub fn join(&self) {
        // Drop both `wake` and `events` so an unread `PlayerEvent::Ready(wake)` cannot keep
        // `WakeHandle` alive and deadlock `Mpv::drop` on cold-start shutdown.
        self.wake.replace(None);
        self.events.replace(None);
        let thread = self.thread.take();
        if let Some(thread) = thread
            && thread.join().is_err()
        {
            error!("the mpv thread panicked");
        }
    }
}

/// Tells the host that mpv is gone, however the mpv thread ends.
struct NotifyDestroyed(HostNotifier);

impl Drop for NotifyDestroyed {
    fn drop(&mut self) {
        if let Err(err) = self.0.post_mpv_destroyed() {
            error!(%err, "could not post WM_APP_MPV_DESTROYED");
        }
    }
}

// `commands` is a parameter so that it outlives every local: while mpv is being destroyed, sending
// must still succeed, or the host would take the thread for dead and destroy the window too early.
fn mpv_thread(
    commands: Receiver<PlayerCommand>,
    api: MpvApi,
    video: VideoWindowId,
    events: EventSender,
    storage: Storage,
) {
    // Declared first, so dropped last: after the handle inside `run`, even when unwinding.
    let _notify = NotifyDestroyed(events.notifier);
    match run(&commands, api, video, &events, storage) {
        Ok(()) => debug!("mpv thread finished"),
        Err(err) => error!("player stopped: {err}"),
    }
}

fn run(
    commands: &Receiver<PlayerCommand>,
    api: MpvApi,
    video: VideoWindowId,
    events: &EventSender,
    storage: Storage,
) -> Result<(), String> {
    // `wake` is declared after `mpv` and therefore dropped before it, which an early return relies
    // on: dropping `mpv` waits for the wake handle to be gone.
    let (mpv, wake) = Mpv::create(api, events, storage)?;
    mpv.configure(video)?;
    mpv.check("mpv_initialize", mpv.initialize())?;
    match mpv.get_string(c"mpv-version") {
        Some(version) => info!("mpv-version: {version}"),
        None => error!("could not read mpv-version"),
    }
    mpv.observe_properties();
    events.send(PlayerEvent::Ready(wake));
    events.send(PlayerEvent::Volume(mpv.volume.get()));
    let repeat = crate::config::get().repeat;
    if repeat != RepeatMode::Off {
        mpv.set_repeat(repeat);
    }

    loop {
        let mut pending = Vec::new();
        loop {
            match commands.try_recv() {
                Ok(PlayerCommand::Quit) | Err(TryRecvError::Disconnected) => {
                    mpv.save_progress();
                    mpv.save_volume();
                    return Ok(());
                }
                Ok(command) => pending.push(command),
                Err(TryRecvError::Empty) => break,
            }
        }
        for command in coalesce_commands(pending) {
            mpv.execute(command);
        }
        let mut event = mpv.wait_event(-1.0);
        while !matches!(event, Event::None) {
            if matches!(event, Event::Shutdown) {
                warn!("mpv shut down on its own");
                return Ok(());
            }
            mpv.handle_event(event);
            event = mpv.wait_event(0.0);
        }
    }
}

const ID_TIME_POS: u64 = 1;
const ID_DURATION: u64 = 2;
const ID_PAUSE: u64 = 3;
const ID_MUTE: u64 = 5;
const ID_MEDIA_TITLE: u64 = 6;
const ID_TRACK_LIST: u64 = 7;
const ID_SPEED: u64 = 8;
const ID_CACHE_DURATION: u64 = 9;
const ID_CACHE_TIME: u64 = 10;
const ID_CACHE_STATE: u64 = 11;

/// Twice as loud as 100, to the ear.
pub const MAX_VOLUME: f64 = 200.0;
/// A boost of 100 volume points, in decibels.
const MAX_BOOST_DB: f64 = 10.0;
/// The filter that boosts.
const BOOST: &str = "boost";
const BOOST_REPLY_ID: u64 = 0xB005;
const BOOST_RETRIES: u32 = 5;
const VOLUME_KEY: &str = "volume";
const MUTE_KEY: &str = "mute";
pub const BUFFER_FORWARD_KEY: &str = "buffer_forward_secs";
pub const BUFFER_BACKWARD_KEY: &str = "buffer_backward_secs";
pub const DEFAULT_BUFFER_FORWARD_SECS: u32 = 45;
pub const DEFAULT_BUFFER_BACKWARD_SECS: u32 = 20;

pub fn forward_max_bytes_mib(secs: u32) -> u32 {
    secs.saturating_mul(2).clamp(32, 512)
}

pub fn backward_max_bytes_mib(secs: u32) -> u32 {
    if secs == 0 {
        0
    } else {
        (secs.saturating_mul(3) / 2).clamp(16, 384)
    }
}

/// An `mpv_event` with everything we use copied out of mpv's memory.
enum Event {
    None,
    Shutdown,
    Log {
        level: c_int,
        prefix: String,
        text: String,
    },
    FileLoaded,
    EndFile {
        reason: c_int,
        error: c_int,
    },
    VideoReconfig,
    AudioReconfig,
    PlaybackRestart,
    CommandReply {
        userdata: u64,
        error: c_int,
    },
    TracksChanged,
    CacheTime(Option<f64>),
    CacheState {
        ranges: Vec<(f64, f64)>,
    },
    Property(PlayerEvent),
    QueueOverflow,
    Other,
}

struct StreamMeta {
    video_url: String,
    page_url: String,
    channel: Option<String>,
    channel_id: Option<String>,
    is_personal: bool,
}

/// Owns the `mpv_handle`. Dropping it destroys the player.
struct Mpv<'a> {
    api: MpvApi,
    ctx: *mut ffi::MpvHandle,
    events: &'a EventSender,
    released: Receiver<Infallible>,
    file_loaded: Cell<bool>,
    output_checked: Cell<bool>,
    thumb_captured: Cell<bool>,
    /// From a seek command until playback restarts (with timeout fallback). Positions in between
    /// are outdated.
    seeking_since: Cell<Option<Instant>>,
    /// Target timestamp of the most recent in-flight seek so rapid relative seeks accumulate.
    seek_target: Cell<Option<f64>>,
    time_pos_sent: Cell<Option<Instant>>,
    cache_sent: Cell<Option<Instant>>,
    repeat: Cell<RepeatMode>,
    storage: Storage,
    /// The file that is loaded, for the watch history.
    current: RefCell<Option<Current>>,
    /// Where the file being loaded resumes, reported once it has loaded.
    resuming: Cell<Option<f64>>,
    /// The stream being loaded or played.
    stream: RefCell<Option<StreamMeta>>,
    /// Whether newly opened items should be recorded to Personal History.
    personal_mode: Cell<bool>,
    /// Local file path whose folder playlist should be populated once playback starts.
    pending_playlist: RefCell<Option<String>>,
    /// Timing for `LATERNA_PERF=1` (`("open"|"seek", Instant)`).
    perf_timing: Cell<Option<(&'static str, Instant)>>,
    current_pos: Cell<f64>,
    cache_time: Cell<f64>,
    cache_ranges: RefCell<Vec<(f64, f64)>>,
    cached_ranges_union: RefCell<Vec<(f64, f64)>>,
    /// As shown, from 0 to [`MAX_VOLUME`].
    volume: Cell<f64>,
    /// Whether the boosting filter has been added.
    can_boost: Cell<bool>,
    /// How often in a row boosting has failed.
    boost_failures: Cell<u32>,
    cache_ranges_sent: Cell<Option<Instant>>,
    is_network_stream: Cell<bool>,
    is_live_stream: Cell<bool>,
    /// mpv's `demuxer-via-network` for the loaded file.
    via_network: Cell<bool>,
    /// Path of the launch intro clip, so it is never recorded to Watch History even if another
    /// file is queued while the intro is loading.
    intro_path: RefCell<Option<String>>,
    /// Whether a `loadfile` is currently in flight (between `load()` and `FileLoaded`/`EndFile`).
    pending_load: Cell<bool>,
    /// Number of superseded `EndFile` events expected from replaced files.
    pending_replace_ends: Cell<u32>,
    current_load_id: Cell<u64>,
    buffer_forward_secs: Cell<u32>,
    buffer_backward_secs: Cell<u32>,
}

struct Current {
    path: String,
    title: Option<String>,
    channel: Option<String>,
    channel_id: Option<String>,
    is_personal: bool,
    /// The last known position. `None` until playback has started.
    position: Option<f64>,
    duration: Option<f64>,
    saved: Instant,
}

impl Drop for Mpv<'_> {
    fn drop(&mut self) {
        // If the main thread didn't ask for this, it still holds the wake handle. `recv` returns
        // once that is dropped, as nothing can ever be sent.
        self.events.send(PlayerEvent::Exiting);
        let _ = self.released.recv();
        info!("destroying mpv");
        // SAFETY: `ctx` is valid, this is its only owner, and the wake handle is gone.
        unsafe { (self.api.terminate_destroy)(self.ctx) };
        info!("mpv destroyed");
    }
}

impl<'a> Mpv<'a> {
    fn create(
        api: MpvApi,
        events: &'a EventSender,
        storage: Storage,
    ) -> Result<(Self, WakeHandle), String> {
        // SAFETY: `LC_NUMERIC` was set to `"C"` on the main thread at startup.
        let ctx = unsafe { (api.create)() };
        if ctx.is_null() {
            return Err("mpv_create returned NULL".into());
        }
        // SAFETY: `ctx` is a valid newly created handle and `released` is waited on before `terminate_destroy`.
        let (wake, released) = unsafe { WakeHandle::new(api.clone(), ctx) };
        let mpv = Self {
            api,
            ctx,
            events,
            released,
            file_loaded: Cell::new(false),
            output_checked: Cell::new(false),
            thumb_captured: Cell::new(false),
            seeking_since: Cell::new(None),
            seek_target: Cell::new(None),
            time_pos_sent: Cell::new(None),
            cache_sent: Cell::new(None),
            repeat: Cell::new(RepeatMode::Off),
            storage,
            current: RefCell::new(None),
            resuming: Cell::new(None),
            stream: RefCell::new(None),
            personal_mode: Cell::new(false),
            pending_playlist: RefCell::new(None),
            perf_timing: Cell::new(None),
            current_pos: Cell::new(0.0),
            cache_time: Cell::new(0.0),
            cache_ranges: RefCell::new(Vec::new()),
            cached_ranges_union: RefCell::new(Vec::new()),
            volume: Cell::new(100.0),
            can_boost: Cell::new(false),
            boost_failures: Cell::new(0),
            cache_ranges_sent: Cell::new(None),
            is_network_stream: Cell::new(false),
            is_live_stream: Cell::new(false),
            via_network: Cell::new(false),
            intro_path: RefCell::new(None),
            pending_load: Cell::new(false),
            pending_replace_ends: Cell::new(0),
            current_load_id: Cell::new(0),
            buffer_forward_secs: Cell::new(DEFAULT_BUFFER_FORWARD_SECS),
            buffer_backward_secs: Cell::new(DEFAULT_BUFFER_BACKWARD_SECS),
        };
        Ok((mpv, wake))
    }

    fn error_text(&self, code: c_int) -> String {
        // SAFETY: mpv_error_string accepts any code and returns a static string.
        unsafe { copy_str((self.api.error_string)(code)) }
    }

    /// Logs a failed call together with what it was about.
    fn check(&self, what: &str, code: c_int) -> Result<(), String> {
        if code >= 0 {
            return Ok(());
        }
        let message = format!("{what} failed: {} ({code})", self.error_text(code));
        error!("{message}");
        Err(message)
    }

    fn initialize(&self) -> c_int {
        // SAFETY: `ctx` is valid and not initialised yet.
        unsafe { (self.api.initialize)(self.ctx) }
    }

    /// Sets every option. Fails only for those the video pipeline can't exist without.
    fn configure(&self, video: VideoWindowId) -> Result<(), String> {
        // SAFETY: `ctx` is valid and the level is a C string.
        let code = unsafe { (self.api.request_log_messages)(self.ctx, c"warn".as_ptr()) };
        // Already logged, and not worth giving up playback for.
        let _ = self.check("mpv_request_log_messages(warn)", code);

        let mut wid = video.as_wid();
        // SAFETY: the data pointer refers to an i64, as MPV_FORMAT_INT64 requires, and mpv copies
        // it during the call.
        let code = unsafe {
            (self.api.set_option)(
                self.ctx,
                c"wid".as_ptr(),
                ffi::MPV_FORMAT_INT64,
                (&raw mut wid).cast(),
            )
        };
        self.check(&format!("option wid={wid}"), code)?;

        for (name, value) in [(c"vo", c"gpu-next"), (c"gpu-api", c"d3d11")] {
            self.set_option(name, value)?;
        }
        for (name, value) in [
            (c"d3d11-flip", c"yes"),
            (c"hwdec", c"d3d11va"),
            (c"target-colorspace-hint", c"auto"),
            (c"osc", c"no"),
            (c"osd-bar", c"no"),
            (c"input-default-bindings", c"no"),
            (c"keepaspect-window", c"no"),
            (c"input-vo-keyboard", c"no"),
            (c"input-cursor", c"no"),
            (c"cursor-autohide", c"no"),
            (c"keep-open", c"yes"),
            // A filter does what is beyond.
            (c"volume-max", c"100"),
            // Laterna asks yt-dlp itself, and only for links.
            (c"ytdl", c"no"),
            (c"cache", c"yes"),
            (c"hr-seek", c"yes"),
            (c"force-seekable", c"yes"),
            (c"audio-client-name", c"Laterna"),
            (c"network-timeout", c"20"),
            (
                c"stream-lavf-o",
                c"reconnect=1,reconnect_streamed=1,reconnect_on_network_error=1,reconnect_on_http_error=5xx,reconnect_delay_max=5",
            ),
            (c"sub-font", c"Montserrat"),
            (c"sub-bold", c"yes"),
            (c"osd-font", c"Montserrat"),
            (c"osd-bold", c"yes"),
        ] {
            // Already logged at ERROR; startup continues without the option.
            let _ = self.set_option(name, value);
        }
        let config = crate::config::get();
        if config.fast_render {
            info!("fast_render: using mpv's fast profile");
            let _ = self.set_option(c"profile", c"fast");
        } else if config.quality_render {
            info!("quality_render: using mpv's own scaling defaults");
        } else {
            // mpv's defaults add several full-size GPU passes to every frame, which an integrated
            // GPU can't keep up with in 4K at 60 fps. These settings let it decode, scale and
            // dither in one pass. Upscaling the picture keeps mpv's sharper filter.
            for (name, value) in [
                (c"cscale", c"bilinear"),
                (c"dscale", c"bilinear"),
                (c"correct-downscaling", c"no"),
                (c"linear-downscaling", c"no"),
            ] {
                let _ = self.set_option(name, value);
            }
        }
        // libmpv keeps no shader cache unless told where, and would compile them at every start.
        if let Some(dir) = shader_cache_dir()
            && let Some(dir) = dir.to_str()
            && let Ok(dir) = CString::new(dir)
        {
            let _ = self.set_option(c"gpu-shader-cache-dir", &dir);
        }
        let forward_secs = crate::config::startup_preference(&self.storage, BUFFER_FORWARD_KEY)
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(DEFAULT_BUFFER_FORWARD_SECS)
            .clamp(5, 300);
        let backward_secs = crate::config::startup_preference(&self.storage, BUFFER_BACKWARD_KEY)
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(DEFAULT_BUFFER_BACKWARD_SECS)
            .clamp(0, 300);
        self.buffer_forward_secs.set(forward_secs);
        self.buffer_backward_secs.set(backward_secs);
        let fwd_mib = forward_max_bytes_mib(forward_secs);
        let bwd_mib = backward_max_bytes_mib(backward_secs);
        if let Ok(v) = CString::new(format!("{fwd_mib}MiB")) {
            let _ = self.set_option(c"demuxer-max-bytes", &v);
        }
        let bwd_str = if bwd_mib == 0 {
            "0".to_owned()
        } else {
            format!("{bwd_mib}MiB")
        };
        if let Ok(v) = CString::new(bwd_str) {
            let _ = self.set_option(c"demuxer-max-back-bytes", &v);
        }
        if let Ok(v) = CString::new(forward_secs.to_string()) {
            let _ = self.set_option(c"demuxer-readahead-secs", &v);
        }
        let cache_dir = playback_cache_dir();
        if let Some(cache_str) = cache_dir.to_str()
            && let Ok(c_cache) = CString::new(cache_str)
        {
            let _ = self.set_option(c"demuxer-cache-dir", &c_cache);
        }
        if let Ok(speed) = CString::new(config.initial_speed.to_string()) {
            let _ = self.set_option(c"speed", &speed);
        }
        if let Ok(delay) = CString::new(config.initial_subtitle_delay.to_string()) {
            let _ = self.set_option(c"sub-delay", &delay);
        }
        self.restore_volume();
        Ok(())
    }

    fn set_repeat(&self, repeat: RepeatMode) {
        self.repeat.set(repeat);
        let (loop_file, loop_playlist) = match repeat {
            RepeatMode::Off => ("no", "no"),
            RepeatMode::Current => ("inf", "no"),
            RepeatMode::Playlist => ("no", "inf"),
        };
        let _ = self.command_async(&["set", "loop-file", loop_file]);
        let _ = self.command_async(&["set", "loop-playlist", loop_playlist]);
        self.events.send(PlayerEvent::Repeat(repeat));
    }

    /// Applies the volume and mute saved by [`Self::save_volume`].
    fn restore_volume(&self) {
        let volume = crate::config::startup_preference(&self.storage, VOLUME_KEY)
            .and_then(|text| text.parse::<f64>().ok())
            .filter(|volume| (0.0..=200.0).contains(volume));
        if let Some(volume) = volume {
            if let Ok(value) = CString::new(format!("{:.1}", volume.min(100.0))) {
                let _ = self.set_option(c"volume", &value);
            }
            self.volume.set(volume);
            if volume > 100.0 && !self.can_boost.replace(true) {
                let filter = format!(
                    "@{BOOST}:lavfi=[volume=volume={:.4},alimiter=limit=0.98:level=disabled]",
                    boost_factor(volume)
                );
                let _ = self.command_async_with_id(BOOST_REPLY_ID, &["af", "add", &filter]);
            }
        }
        if crate::config::startup_preference(&self.storage, MUTE_KEY).as_deref() == Some("yes") {
            let _ = self.set_option(c"mute", c"yes");
        }
    }

    fn set_volume(&self, volume: f64) {
        let before = self.volume.replace(volume);
        if volume.min(100.0) != before.min(100.0) {
            let volume = format!("{:.1}", volume.min(100.0));
            let _ = self.command_async(&["set", "volume", &volume]);
        }
        if volume > 100.0 && !self.can_boost.replace(true) {
            // It stays until Laterna closes: adding or removing it interrupts the sound. The
            // limiter keeps loud parts from being cut off, which would crackle.
            let filter = format!(
                "@{BOOST}:lavfi=[volume=volume={:.4},alimiter=limit=0.98:level=disabled]",
                boost_factor(volume)
            );
            let _ = self.command_async_with_id(BOOST_REPLY_ID, &["af", "add", &filter]);
        } else if volume.max(100.0) != before.max(100.0) {
            self.apply_boost();
        }
        self.events.send(PlayerEvent::Volume(volume));
    }

    /// Tells the filter how much to boost. mpv makes a new one for each file, as it was at first.
    fn apply_boost(&self) {
        if self.can_boost.get() && self.get_string(c"audio-params/format").is_some() {
            let factor = format!("{:.4}", boost_factor(self.volume.get()));
            let _ = self.command_async_with_id(
                BOOST_REPLY_ID,
                &["af-command", BOOST, "volume", &factor, "volume"],
            );
        }
    }

    fn save_volume(&self) {
        // A boost doesn't come back as a surprise at the next start.
        let volume = self.volume.get().min(100.0);
        self.storage
            .set_preference(VOLUME_KEY, format!("{volume:.1}"));
        if let Some(muted) = self.get_flag(c"mute") {
            let muted = if muted { "yes" } else { "no" };
            self.storage.set_preference(MUTE_KEY, muted.to_owned());
        }
    }

    fn set_option(&self, name: &CStr, value: &CStr) -> Result<(), String> {
        // SAFETY: `ctx` is valid and both strings live for the whole call.
        let code = unsafe { (self.api.set_option_string)(self.ctx, name.as_ptr(), value.as_ptr()) };
        self.check(
            &format!(
                "option {}={}",
                name.to_string_lossy(),
                value.to_string_lossy()
            ),
            code,
        )
    }

    fn observe_properties(&self) {
        for (id, name, format) in [
            (ID_TIME_POS, c"time-pos", ffi::MPV_FORMAT_DOUBLE),
            (ID_DURATION, c"duration", ffi::MPV_FORMAT_DOUBLE),
            (ID_PAUSE, c"pause", ffi::MPV_FORMAT_FLAG),
            (ID_MUTE, c"mute", ffi::MPV_FORMAT_FLAG),
            (ID_MEDIA_TITLE, c"media-title", ffi::MPV_FORMAT_STRING),
            // Read with `track-list/…` when it changes.
            (ID_TRACK_LIST, c"track-list", ffi::MPV_FORMAT_NONE),
            (ID_SPEED, c"speed", ffi::MPV_FORMAT_DOUBLE),
            (
                ID_CACHE_DURATION,
                c"demuxer-cache-duration",
                ffi::MPV_FORMAT_DOUBLE,
            ),
            (ID_CACHE_TIME, c"demuxer-cache-time", ffi::MPV_FORMAT_DOUBLE),
            (ID_CACHE_STATE, c"demuxer-cache-state", ffi::MPV_FORMAT_NODE),
        ] {
            // SAFETY: `ctx` is valid and `name` is a C string.
            let code = unsafe { (self.api.observe_property)(self.ctx, id, name.as_ptr(), format) };
            let _ = self.check(&format!("observing {}", name.to_string_lossy()), code);
        }
    }

    fn command(&self, args: &[&str]) -> Result<(), String> {
        let what = format!("command {args:?}");
        let args = args
            .iter()
            .map(|arg| CString::new(*arg))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| {
                error!("{what} contains a NUL byte");
                err.to_string()
            })?;
        let mut pointers: Vec<*const c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
        pointers.push(ptr::null());
        // SAFETY: the array is null-terminated, and `args` keeps its strings alive for the call.
        let code = unsafe { (self.api.command)(self.ctx, pointers.as_mut_ptr()) };
        self.check(&what, code)
    }

    fn command_async(&self, args: &[&str]) -> Result<(), String> {
        self.command_async_with_id(0, args)
    }

    fn command_async_with_id(&self, reply_userdata: u64, args: &[&str]) -> Result<(), String> {
        let what = format!("command_async {args:?}");
        let args = args
            .iter()
            .map(|arg| CString::new(*arg))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| {
                error!("{what} contains a NUL byte");
                err.to_string()
            })?;
        let mut pointers: Vec<*const c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
        pointers.push(ptr::null());
        // SAFETY: the array is null-terminated, `args` keeps its strings alive for the call,
        // and mpv copies async command arguments before returning.
        let code =
            unsafe { (self.api.command_async)(self.ctx, reply_userdata, pointers.as_mut_ptr()) };
        self.check(&what, code)
    }

    /// Reads a property into `out`. `None` means unavailable or failed; failures are logged.
    ///
    /// # Safety
    /// `out` must point to the type that `format` stands for.
    unsafe fn get_property(
        &self,
        name: &CStr,
        format: ffi::MpvFormat,
        out: *mut c_void,
    ) -> Option<()> {
        // SAFETY: `ctx` and `name` are valid, and the caller guarantees `out`.
        let code = unsafe { (self.api.get_property)(self.ctx, name.as_ptr(), format, out) };
        if code == ffi::MPV_ERROR_PROPERTY_UNAVAILABLE {
            return None;
        }
        self.check(&format!("property {}", name.to_string_lossy()), code)
            .ok()
    }

    fn get_string(&self, name: &CStr) -> Option<String> {
        let mut value: *mut c_char = ptr::null_mut();
        // SAFETY: MPV_FORMAT_STRING writes a `char *`.
        unsafe { self.get_property(name, ffi::MPV_FORMAT_STRING, (&raw mut value).cast())? };
        if value.is_null() {
            return None;
        }
        // SAFETY: on success `value` is a C string allocated by mpv, which we copy and then free
        // exactly once.
        unsafe {
            let copy = copy_str(value);
            (self.api.free)(value.cast());
            Some(copy)
        }
    }

    fn get_flag(&self, name: &CStr) -> Option<bool> {
        let mut value: c_int = 0;
        // SAFETY: MPV_FORMAT_FLAG writes an `int`.
        unsafe { self.get_property(name, ffi::MPV_FORMAT_FLAG, (&raw mut value).cast())? };
        Some(value != 0)
    }

    fn get_int(&self, name: &CStr) -> Option<i64> {
        let mut value: i64 = 0;
        // SAFETY: MPV_FORMAT_INT64 writes an `int64_t`.
        unsafe { self.get_property(name, ffi::MPV_FORMAT_INT64, (&raw mut value).cast())? };
        Some(value)
    }

    fn get_double(&self, name: &CStr) -> Option<f64> {
        let mut value: f64 = 0.0;
        // SAFETY: MPV_FORMAT_DOUBLE writes a `double`.
        unsafe { self.get_property(name, ffi::MPV_FORMAT_DOUBLE, (&raw mut value).cast())? };
        Some(value)
    }

    fn set_paused(&self, paused: bool) {
        let mut value = c_int::from(paused);
        // SAFETY: MPV_FORMAT_FLAG reads an `int`, which mpv copies during the call.
        let code = unsafe {
            (self.api.set_property_async)(
                self.ctx,
                0,
                c"pause".as_ptr(),
                ffi::MPV_FORMAT_FLAG,
                (&raw mut value).cast(),
            )
        };
        let _ = self.check(&format!("property pause={paused}"), code);
    }

    // Failures of the calls below are logged by `check`; playback simply carries on.
    fn execute(&self, command: PlayerCommand) {
        match command {
            PlayerCommand::LoadFile(path) => {
                self.current_load_id.set(0);
                // Reopening the same file picks up where it is now.
                self.save_progress();
                self.reset_stream_cache_state(false, false);
                let resume = self.storage.resume_point(&path);
                let options = start_option(resume);
                self.stream.replace(None);
                info!("loading {path}{}", resume_text(resume));
                if self.load(&path, &options, resume) {
                    self.pending_playlist.replace(Some(path));
                } else {
                    self.pending_playlist.replace(None);
                }
            }
            PlayerCommand::LoadIntro(path) => {
                self.current_load_id.set(0);
                self.pending_playlist.replace(None);
                self.stream.replace(None);
                self.current.replace(None);
                self.intro_path.replace(Some(path.clone()));
                self.reset_stream_cache_state(false, false);
                info!("loading intro {path}");
                self.load(&path, "aid=no,loop-file=inf", None);
            }
            PlayerCommand::LoadStream(stream) => {
                self.current_load_id.set(stream.load_id);
                self.pending_playlist.replace(None);
                self.save_progress();
                self.reset_stream_cache_state(true, stream.live);
                if !stream.live && !stream.initial_cache_ranges.is_empty() {
                    *self.cached_ranges_union.borrow_mut() = stream.initial_cache_ranges.clone();
                    self.events
                        .send(PlayerEvent::CacheRanges(stream.initial_cache_ranges));
                }
                let resume = match stream.start {
                    _ if stream.live => None,
                    Some(start) => Some(start),
                    None => self.storage.resume_point(&stream.page_url),
                };
                let mut options = vec![start_option(resume)];
                if let Some(audio) = &stream.audio_url {
                    options.push(option("audio-files-append", audio));
                }
                options.push(option("force-media-title", &stream.title));
                if let Some(agent) = &stream.user_agent {
                    options.push(option("user-agent", agent));
                }
                if let Some(referer) = &stream.referer {
                    options.push(option("referrer", referer));
                }
                if !stream.live {
                    options.push(format!("cache-secs={}", self.buffer_forward_secs.get()));
                    options.push("cache-on-disk=yes".to_owned());
                } else {
                    options.push("cache-on-disk=no".to_owned());
                }
                if stream.is_hls_vod {
                    options.push("demuxer-lavf-analyzeduration=0.8".to_owned());
                }
                options.push(if stream.audio_only {
                    "vid=no".to_owned()
                } else {
                    "vid=auto".to_owned()
                });
                options.retain(|option| !option.is_empty());
                info!(
                    "loading the stream of {}{}",
                    stream.page_url,
                    resume_text(resume)
                );
                self.stream.replace(Some(StreamMeta {
                    video_url: stream.video_url.clone(),
                    page_url: stream.page_url,
                    channel: stream.channel,
                    channel_id: stream.channel_id,
                    is_personal: stream.is_personal || self.personal_mode.get(),
                }));
                // Only a resume from the history is announced, not a change of quality.
                let announce = if stream.start.is_some() { None } else { resume };
                self.load(&stream.video_url, &options.join(","), announce);
            }
            PlayerCommand::Stop => {
                self.pending_playlist.replace(None);
                self.pending_load.set(false);
                self.pending_replace_ends.set(0);
                self.save_progress();
                self.reset_stream_cache_state(false, false);
                let _ = self.command_async(&["stop"]);
            }
            PlayerCommand::SetTrack(kind, id) => {
                let property = match kind {
                    TrackKind::Audio => "aid",
                    TrackKind::Subtitle => "sid",
                };
                let value = id.map_or_else(|| "no".to_owned(), |id| id.to_string());
                let _ = self.command_async(&["set", property, &value]);
            }
            PlayerCommand::AddSubtitle {
                url,
                title,
                language,
            } => {
                info!("adding subtitles {title:?} from {url}");
                let _ = self.command_async(&["sub-add", &url, "select", &title, &language]);
            }
            PlayerCommand::TogglePause
            | PlayerCommand::SetPaused(_)
            | PlayerCommand::SeekRelative(_)
            | PlayerCommand::SeekAbsolute(_)
            | PlayerCommand::SeekExact(_)
                if !self.file_loaded.get() =>
            {
                debug!("ignoring a playback command: no file is loaded");
            }
            PlayerCommand::TogglePause => {
                if self.get_flag(c"eof-reached") == Some(true) {
                    // Unpausing here would reach the end again and pause at once.
                    if self.seek("0", "absolute").is_ok() {
                        self.set_paused(false);
                    }
                } else {
                    let _ = self.command_async(&["cycle", "pause"]);
                }
            }
            PlayerCommand::SetPaused(true) => self.set_paused(true),
            PlayerCommand::SetPaused(false) => {
                // As with `TogglePause`: resuming at the end starts over.
                if self.get_flag(c"eof-reached") == Some(true) {
                    if self.seek("0", "absolute").is_ok() {
                        self.set_paused(false);
                    }
                } else {
                    self.set_paused(false);
                }
            }
            PlayerCommand::SeekRelative(seconds) => {
                let base = self
                    .seek_target
                    .get()
                    .unwrap_or_else(|| self.current_pos.get());
                let target = (base + f64::from(seconds)).max(0.0);
                let mode = self.seek_mode_for(target);
                if self.seek(&format!("{target:.3}"), mode).is_ok() {
                    self.seek_target.set(Some(target));
                    self.current_pos.set(target);
                }
            }
            PlayerCommand::SeekAbsolute(seconds) => {
                let target = seconds.max(0.0);
                let mode = self.seek_mode_for(target);
                if self.seek(&format!("{target:.3}"), mode).is_ok() {
                    self.seek_target.set(Some(target));
                    self.current_pos.set(target);
                }
            }
            PlayerCommand::SeekExact(seconds) => {
                let target = seconds.max(0.0);
                if self.seek(&format!("{target:.3}"), "absolute+exact").is_ok() {
                    self.seek_target.set(Some(target));
                    self.current_pos.set(target);
                }
            }
            PlayerCommand::AddCacheRanges(ranges) => {
                let merged = merge_cache_ranges(&self.cached_ranges_union.borrow(), &ranges);
                if merged != *self.cached_ranges_union.borrow() {
                    self.cached_ranges_union.replace(merged.clone());
                    self.events.send(PlayerEvent::CacheRanges(merged));
                }
            }
            PlayerCommand::RefreshTimePos => self.refresh_time_pos(),
            PlayerCommand::SetVolume(volume) => {
                self.set_volume(volume.clamp(0.0, MAX_VOLUME));
            }
            PlayerCommand::AdjustVolume { change, may_boost } => {
                self.set_volume(step_volume(self.volume.get(), change, may_boost));
            }
            PlayerCommand::ToggleMute => {
                let _ = self.command_async(&["cycle", "mute"]);
            }
            PlayerCommand::SetMute(muted) => {
                let _ = self.command_async(&["set", "mute", if muted { "yes" } else { "no" }]);
            }
            PlayerCommand::PlaylistPrev => {
                let _ = self.command_async(&["playlist-prev", "weak"]);
            }
            PlayerCommand::PlaylistNext => {
                let _ = self.command_async(&["playlist-next", "weak"]);
            }
            PlayerCommand::SetSpeed(speed) => {
                let clamped = speed.clamp(0.25, 4.0);
                let _ = self.command_async(&["set", "speed", &format!("{clamped:.2}")]);
            }
            PlayerCommand::AdjustSubtitleDelay(change) => {
                let result = match change {
                    Some(seconds) => self.command(&["add", "sub-delay", &seconds.to_string()]),
                    None => self.command(&["set", "sub-delay", "0"]),
                };
                if result.is_ok()
                    && let Some(delay) = self.get_double(c"sub-delay")
                {
                    self.events.send(PlayerEvent::SubtitleDelay(delay));
                }
            }
            PlayerCommand::CycleRepeat => {
                self.set_repeat(self.repeat.get().next());
            }
            PlayerCommand::SetPersonalMode(on) => {
                self.personal_mode.set(on);
            }
            PlayerCommand::SetBuffer {
                forward_secs,
                backward_secs,
            } => {
                let fwd = forward_secs.clamp(5, 300);
                let bwd = backward_secs.clamp(0, 300);
                self.buffer_forward_secs.set(fwd);
                self.buffer_backward_secs.set(bwd);
                let fwd_mib = forward_max_bytes_mib(fwd);
                let bwd_mib = backward_max_bytes_mib(bwd);
                let bwd_str = if bwd_mib == 0 {
                    "0".to_owned()
                } else {
                    format!("{bwd_mib}MiB")
                };
                let _ = self.command_async(&["set", "demuxer-readahead-secs", &fwd.to_string()]);
                let _ = self.command_async(&["set", "cache-secs", &fwd.to_string()]);
                let _ = self.command_async(&["set", "demuxer-max-bytes", &format!("{fwd_mib}MiB")]);
                let _ = self.command_async(&["set", "demuxer-max-back-bytes", &bwd_str]);
            }
            PlayerCommand::TakeScreenshot {
                dest,
                include_subtitles,
            } => {
                let result = (|| -> Result<(), String> {
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|err| format!("could not create folder: {err}"))?;
                    }
                    let dest_str = dest
                        .to_str()
                        .ok_or_else(|| "screenshot path is not valid UTF-8".to_owned())?;
                    let mode = if include_subtitles {
                        "subtitles"
                    } else {
                        "video"
                    };
                    self.command(&["screenshot-to-file", dest_str, mode])
                })();
                match result {
                    Ok(()) => self.events.send(PlayerEvent::ScreenshotSaved(dest)),
                    Err(err) => self.events.send(PlayerEvent::ScreenshotFailed(err)),
                }
            }
            // Ends the thread's loop before it gets here.
            PlayerCommand::Quit => {}
        }
    }

    /// Adds sibling media files in the same folder to mpv's playlist in natural order.
    fn populate_folder_playlist(&self, path: &str) {
        const MAX_PLAYLIST_FILES: usize = 200;

        let current = std::path::Path::new(path);
        if !current.is_absolute() {
            self.events.send(PlayerEvent::HasPlaylist(false));
            return;
        }
        let Some(dir) = current.parent() else {
            self.events.send(PlayerEvent::HasPlaylist(false));
            return;
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            self.events.send(PlayerEvent::HasPlaylist(false));
            return;
        };
        let mut files: Vec<std::path::PathBuf> = entries
            .filter_map(|entry| entry.ok())
            // The name first, and the type as the listing already gave it: asking the disk about
            // every file takes long in a big or remote folder. Only links have to be followed.
            .filter(|entry| is_media_file(std::path::Path::new(&entry.file_name())))
            .filter(|entry| {
                entry.file_type().is_ok_and(|kind| {
                    kind.is_file() || (kind.is_symlink() && entry.path().is_file())
                })
            })
            .map(|entry| entry.path())
            .collect();
        if files.len() <= 1 {
            self.events.send(PlayerEvent::HasPlaylist(false));
            return;
        }
        files.sort_by(|a, b| {
            let a_name = a.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            let b_name = b.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            natural_cmp(a_name, b_name)
        });
        let current_name = current.file_name().map(|n| n.to_ascii_lowercase());
        let Some(index) = files
            .iter()
            .position(|p| p.file_name().map(|n| n.to_ascii_lowercase()) == current_name)
        else {
            self.events.send(PlayerEvent::HasPlaylist(false));
            return;
        };
        let (window, local_index) = playlist_window(files.len(), index, MAX_PLAYLIST_FILES);
        let files = &files[window];
        let mut count: usize = 1;
        // Append files after the current item asynchronously so `wait_event` isn't blocked.
        for file in &files[local_index + 1..] {
            if let Some(s) = file.to_str()
                && self.command_async(&["loadfile", s, "append"]).is_ok()
            {
                count += 1;
            }
        }
        // Prepend files before the current item, preserving their natural order.
        let mut inserted = 0usize;
        for file in &files[..local_index] {
            if let Some(s) = file.to_str()
                && self.command_async(&["loadfile", s, "append"]).is_ok()
            {
                let from = count.to_string();
                let to = inserted.to_string();
                let _ = self.command_async(&["playlist-move", &from, &to]);
                count += 1;
                inserted += 1;
            }
        }
        self.events.send(PlayerEvent::HasPlaylist(count > 1));
    }

    /// Replaces the file. `resume` is reported once it has loaded.
    fn load(&self, url: &str, options: &str, resume: Option<f64>) -> bool {
        if crate::core::perf::enabled() {
            self.perf_timing.set(Some(("load", Instant::now())));
        }
        // The index is only used by other flags; the options apply to this file only.
        match self.command_async(&["loadfile", url, "replace", "-1", options]) {
            Ok(()) => {
                if self.file_loaded.get() || self.pending_load.get() {
                    self.pending_replace_ends
                        .set(self.pending_replace_ends.get().saturating_add(1));
                }
                self.pending_load.set(true);
                self.resuming.set(resume);
                self.current_pos.set(resume.unwrap_or(0.0));
                self.seek_target.set(None);
                // `keep-open` leaves the player paused at the end of the previous file.
                self.set_paused(false);
                true
            }
            Err(err) => {
                self.events.send(PlayerEvent::LoadFailed {
                    load_id: self.current_load_id.get(),
                    reason: err,
                });
                false
            }
        }
    }

    /// The audio and subtitle tracks.
    fn tracks(&self) -> Vec<Track> {
        let count = self.get_int(c"track-list/count").unwrap_or(0);
        (0..count)
            .filter_map(|index| {
                let read = |field: &str| {
                    CString::new(format!("track-list/{index}/{field}"))
                        .ok()
                        .and_then(|name| self.get_string(&name))
                };
                let kind = match read("type")?.as_str() {
                    "audio" => TrackKind::Audio,
                    "sub" => TrackKind::Subtitle,
                    _ => return None,
                };
                let id = read("id")?.parse().ok()?;
                let title = read("title");
                let language = read("lang");
                let label = match (title, language) {
                    (Some(title), Some(language)) if !title.contains(&language) => {
                        format!("{title} ({language})")
                    }
                    (Some(title), _) => title,
                    (None, Some(language)) => language,
                    (None, None) => format!("Track {id}"),
                };
                Some(Track {
                    id,
                    kind,
                    label,
                    selected: read("selected").as_deref() == Some("yes"),
                    external: read("external-filename"),
                })
            })
            .collect()
    }

    fn is_seeking(&self) -> bool {
        match self.seeking_since.get() {
            Some(since) if since.elapsed() < Duration::from_secs(3) => true,
            Some(_) => {
                self.seeking_since.set(None);
                self.seek_target.set(None);
                false
            }
            None => false,
        }
    }

    fn seek(&self, target: &str, mode: &str) -> Result<(), String> {
        if crate::core::perf::enabled() {
            let label = if mode.contains("keyframes") {
                "seek(keyframes)"
            } else {
                "seek(exact)"
            };
            self.perf_timing.set(Some((label, Instant::now())));
        }
        const SEEK_REPLY_ID: u64 = 0x5EED;
        self.command_async_with_id(SEEK_REPLY_ID, &["seek", target, mode])?;
        self.seeking_since.set(Some(Instant::now()));
        Ok(())
    }

    fn reset_stream_cache_state(&self, is_network: bool, is_live: bool) {
        self.current_pos.set(0.0);
        self.cache_time.set(0.0);
        self.cache_ranges.borrow_mut().clear();
        self.cached_ranges_union.borrow_mut().clear();
        self.cache_ranges_sent.set(None);
        self.is_network_stream.set(is_network);
        self.is_live_stream.set(is_live);
        self.events.send(PlayerEvent::CacheRanges(Vec::new()));
    }

    fn seek_mode_for(&self, target: f64) -> &'static str {
        let ranges = self.cache_ranges.borrow();
        choose_seek_mode(
            target,
            self.current_pos.get(),
            self.is_network_stream.get(),
            self.is_live_stream.get(),
            self.cache_time.get(),
            &ranges,
        )
    }

    fn on_time_pos(&self, position: Option<f64>) {
        if let Some(position) = position {
            self.current_pos.set(position);
            let due = self.current.borrow_mut().as_mut().is_some_and(|current| {
                current.position = Some(position);
                current.saved.elapsed() >= PROGRESS_INTERVAL
            });
            if due {
                self.save_progress();
            }
        }
        let due = self
            .time_pos_sent
            .get()
            .is_none_or(|sent| sent.elapsed() >= TIME_POS_INTERVAL);
        if position.is_none() || (due && !self.is_seeking()) {
            self.send_time_pos(position);
        }
    }

    /// Records where the loaded file stands, if playback has started.
    fn save_progress(&self) {
        let ended = self.get_flag(c"eof-reached") == Some(true);
        self.save_progress_ended(ended);
    }

    fn save_progress_ended(&self, ended: bool) {
        let progress = {
            let mut current = self.current.borrow_mut();
            let Some(current) = current.as_mut() else {
                return;
            };
            let Some(position) = current.position else {
                return;
            };
            current.saved = Instant::now();
            Progress {
                path: current.path.clone(),
                title: current.title.clone(),
                channel: current.channel.clone(),
                channel_id: current.channel_id.clone(),
                position,
                duration: current.duration,
                ended: false,
                is_personal: current.is_personal,
            }
        };
        self.storage.save_progress(Progress { ended, ..progress });
    }

    fn refresh_time_pos(&self) {
        if !self.is_seeking() {
            self.send_time_pos(self.get_double(c"time-pos"));
        }
    }

    fn send_time_pos(&self, position: Option<f64>) {
        self.time_pos_sent.set(Some(Instant::now()));
        self.events.send(PlayerEvent::TimePos(position));
    }

    fn on_cache_duration(&self, duration: Option<f64>) {
        // Read once per file: asking mpv takes its playback lock, and this runs many times a second.
        if !self.via_network.get() {
            if self.cache_sent.replace(None).is_some() {
                self.events.send(PlayerEvent::CacheDuration(None));
            }
            return;
        }
        let due = self
            .cache_sent
            .get()
            .is_none_or(|sent| sent.elapsed() >= CACHE_INTERVAL);
        if duration.is_none() || due {
            self.cache_sent.set(duration.map(|_| Instant::now()));
            self.events.send(PlayerEvent::CacheDuration(duration));
        }
    }

    fn wait_event(&self, timeout: f64) -> Event {
        // SAFETY: `ctx` is valid and only this thread waits on it. The event and its data stay
        // valid until the next call, and everything returned is copied. Each `data` cast matches
        // the struct client.h documents for that event ID.
        unsafe {
            let Some(event) = (self.api.wait_event)(self.ctx, timeout).as_ref() else {
                return Event::None;
            };
            match event.event_id {
                ffi::MPV_EVENT_NONE => Event::None,
                ffi::MPV_EVENT_SHUTDOWN => Event::Shutdown,
                ffi::MPV_EVENT_LOG_MESSAGE => {
                    match event.data.cast::<ffi::MpvEventLogMessage>().as_ref() {
                        Some(message) => Event::Log {
                            level: message.log_level,
                            prefix: copy_str(message.prefix),
                            text: copy_str(message.text),
                        },
                        None => Event::Other,
                    }
                }
                ffi::MPV_EVENT_FILE_LOADED => Event::FileLoaded,
                ffi::MPV_EVENT_END_FILE => {
                    match event.data.cast::<ffi::MpvEventEndFile>().as_ref() {
                        Some(end) => Event::EndFile {
                            reason: end.reason,
                            error: end.error,
                        },
                        None => Event::Other,
                    }
                }
                ffi::MPV_EVENT_VIDEO_RECONFIG => Event::VideoReconfig,
                ffi::MPV_EVENT_AUDIO_RECONFIG => Event::AudioReconfig,
                ffi::MPV_EVENT_PLAYBACK_RESTART => Event::PlaybackRestart,
                ffi::MPV_EVENT_COMMAND_REPLY => Event::CommandReply {
                    userdata: event.reply_userdata,
                    error: event.error,
                },
                ffi::MPV_EVENT_PROPERTY_CHANGE => {
                    match event.data.cast::<ffi::MpvEventProperty>().as_ref() {
                        Some(property) => property_event(event.reply_userdata, property),
                        None => Event::Other,
                    }
                }
                ffi::MPV_EVENT_QUEUE_OVERFLOW => Event::QueueOverflow,
                _ => Event::Other,
            }
        }
    }

    fn handle_event(&self, event: Event) {
        match event {
            Event::Log {
                level,
                prefix,
                text,
            } => {
                let text = text.trim_end();
                if level <= ffi::MPV_LOG_LEVEL_ERROR {
                    error!(target: "mpv", "[{prefix}] {text}");
                } else if level <= ffi::MPV_LOG_LEVEL_WARN {
                    warn!(target: "mpv", "[{prefix}] {text}");
                } else {
                    info!(target: "mpv", "[{prefix}] {text}");
                }
            }
            Event::FileLoaded => {
                self.pending_load.set(false);
                self.file_loaded.set(true);
                let raw_path = self.get_string(c"path");
                let is_intro = raw_path
                    .as_deref()
                    .is_some_and(|p| self.intro_path.borrow().as_deref() == Some(p));
                let (path, channel, channel_id, is_personal) = match raw_path {
                    Some(path) => match &*self.stream.borrow() {
                        Some(meta) if meta.video_url == path => (
                            Some(meta.page_url.clone()),
                            meta.channel.clone(),
                            meta.channel_id.clone(),
                            meta.is_personal,
                        ),
                        _ => (Some(path), None, None, self.personal_mode.get()),
                    },
                    None => (None, None, None, false),
                };
                match path {
                    Some(path) if !is_intro => {
                        let title = self.get_string(c"media-title");
                        self.events.send(PlayerEvent::Path(path.clone()));
                        self.current.replace(Some(Current {
                            path: path.clone(),
                            title: title.clone(),
                            channel: channel.clone(),
                            channel_id: channel_id.clone(),
                            is_personal,
                            position: None,
                            duration: None,
                            saved: Instant::now(),
                        }));
                        // Record immediately so newly opened videos appear in Watch History right
                        // away without wiping an existing resume position.
                        self.storage.touch_history(Progress {
                            path,
                            title,
                            channel,
                            channel_id,
                            position: self.resuming.get().unwrap_or(0.0),
                            duration: self.get_double(c"duration"),
                            ended: false,
                            is_personal,
                        });
                    }
                    Some(path) => {
                        self.current.replace(None);
                        self.events.send(PlayerEvent::Path(path));
                    }
                    None => error!("could not read the path of the loaded file"),
                }
                self.events.send(PlayerEvent::FileLoaded(true));
                let count = self.get_int(c"playlist-count").unwrap_or(0);
                self.events.send(PlayerEvent::HasPlaylist(count > 1));
                self.cache_sent.set(None);
                self.via_network
                    .set(self.get_flag(c"demuxer-via-network") == Some(true));
                self.on_cache_duration(self.get_double(c"demuxer-cache-duration"));
                if let Some(position) = self.resuming.take() {
                    self.events.send(PlayerEvent::Resumed(position));
                }
                self.output_checked.set(false);
                self.thumb_captured.set(false);
                info!("file loaded");
            }
            Event::EndFile { reason, error } => {
                // Save progress for the outgoing file before clearing `current`.
                self.save_progress_ended(reason == ffi::MPV_END_FILE_REASON_EOF);
                self.current.replace(None);
                self.file_loaded.set(false);
                self.via_network.set(false);
                self.seeking_since.set(None);
                self.seek_target.set(None);
                self.cache_sent.set(None);
                self.events.send(PlayerEvent::CacheDuration(None));
                self.events.send(PlayerEvent::VideoResolution(None));
                self.events.send(PlayerEvent::FileLoaded(false));

                // If a newer `loadfile replace` already queued state (`resuming`,
                // `cached_ranges_union`, `pending_playlist`), don't let the superseded file's
                // `EndFile` wipe it or emit a misattributed `LoadFailed`.
                let pending_replaces = self.pending_replace_ends.get();
                if pending_replaces > 0 {
                    self.pending_replace_ends.set(pending_replaces - 1);
                    debug!(reason, error, "superseded file ended");
                } else {
                    self.pending_load.set(false);
                    // A file that failed to load doesn't resume.
                    self.resuming.set(None);
                    self.cached_ranges_union.borrow_mut().clear();
                    self.cache_ranges_sent.set(None);
                    self.events.send(PlayerEvent::CacheRanges(Vec::new()));
                    if reason == ffi::MPV_END_FILE_REASON_ERROR {
                        self.pending_playlist.replace(None);
                        let message = self.error_text(error);
                        error!("playback failed: {message} ({error})");
                        self.events.send(PlayerEvent::LoadFailed {
                            load_id: self.current_load_id.get(),
                            reason: message,
                        });
                    } else {
                        debug!(reason, "file ended");
                    }
                }
            }
            Event::AudioReconfig => self.apply_boost(),
            Event::VideoReconfig => {
                self.events
                    .send(PlayerEvent::VideoAspect(self.video_aspect()));
                self.events
                    .send(PlayerEvent::VideoResolution(self.video_resolution()));
                self.log_pipeline();
            }
            Event::TracksChanged => self.events.send(PlayerEvent::Tracks(self.tracks())),
            Event::CommandReply { userdata, error } => {
                const SEEK_REPLY_ID: u64 = 0x5EED;
                if userdata == BOOST_REPLY_ID {
                    if error < 0 {
                        // It isn't ready right after it was added.
                        let failures = self.boost_failures.get() + 1;
                        self.boost_failures.set(failures);
                        if failures <= BOOST_RETRIES {
                            self.apply_boost();
                        } else {
                            debug!(error, "could not boost the volume yet");
                        }
                    } else {
                        self.boost_failures.set(0);
                        debug!(volume = self.volume.get(), "volume boost applied");
                    }
                }
                if userdata == SEEK_REPLY_ID && error < 0 {
                    self.seeking_since.set(None);
                    self.seek_target.set(None);
                    self.refresh_time_pos();
                }
            }
            Event::PlaybackRestart => {
                // The filter takes no changes during a seek.
                self.apply_boost();
                if crate::core::perf::enabled()
                    && let Some((action, started)) = self.perf_timing.take()
                {
                    info!(
                        "[perf] {action} -> PlaybackRestart: {} ms",
                        started.elapsed().as_millis()
                    );
                }
                self.seeking_since.set(None);
                self.seek_target.set(None);
                self.refresh_time_pos();
                self.check_video_output();
                self.capture_history_thumbnail();
                if let Some(path) = self.pending_playlist.take() {
                    self.populate_folder_playlist(&path);
                }
            }
            Event::Property(PlayerEvent::TimePos(position)) => self.on_time_pos(position),
            Event::Property(PlayerEvent::CacheDuration(duration)) => {
                self.on_cache_duration(duration);
            }
            Event::CacheTime(time) => {
                self.cache_time.set(time.unwrap_or(0.0));
            }
            Event::CacheState { ranges } => {
                if self.is_network_stream.get() {
                    let merged = if self.is_live_stream.get() {
                        merge_cache_ranges(&[], &ranges)
                    } else {
                        merge_cache_ranges(&self.cached_ranges_union.borrow(), &ranges)
                    };
                    let due = self
                        .cache_ranges_sent
                        .get()
                        .is_none_or(|sent| sent.elapsed() >= CACHE_INTERVAL);
                    if due {
                        self.cache_ranges_sent.set(Some(Instant::now()));
                        self.events.send(PlayerEvent::CacheRanges(merged.clone()));
                    }
                    self.cached_ranges_union.replace(merged);
                }
                self.cache_ranges.replace(ranges);
            }
            Event::Property(event) => {
                let paused = match &event {
                    PlayerEvent::Paused(paused) => Some(*paused == Some(true)),
                    PlayerEvent::Duration(duration) => {
                        if let Some(current) = self.current.borrow_mut().as_mut() {
                            current.duration = *duration;
                        }
                        None
                    }
                    PlayerEvent::Title(title) => {
                        if let Some(current) = self.current.borrow_mut().as_mut() {
                            current.title = title.clone();
                        }
                        None
                    }
                    _ => None,
                };
                self.events.send(event);
                if let Some(paused) = paused {
                    self.refresh_time_pos();
                    // Pausing at the end, which `keep-open` does, saves the file as finished.
                    if paused {
                        self.save_progress();
                    }
                }
            }
            Event::QueueOverflow => warn!("mpv's event queue overflowed, events were lost"),
            Event::None | Event::Shutdown | Event::Other => {}
        }
    }

    fn video_resolution(&self) -> Option<(u32, u32)> {
        let dims = |w_prop: &CStr, h_prop: &CStr| -> Option<(u32, u32)> {
            let w = self.get_int(w_prop)?;
            let h = self.get_int(h_prop)?;
            (w > 0 && h > 0).then_some((w as u32, h as u32))
        };
        dims(c"video-out-params/w", c"video-out-params/h")
            .or_else(|| dims(c"video-params/w", c"video-params/h"))
    }

    fn video_aspect(&self) -> Option<f64> {
        let aspect = self
            .get_double(c"video-out-params/aspect")
            .filter(|aspect| aspect.is_finite() && *aspect > 0.0)?;
        // The output applies the rotation, so `aspect` doesn't include it.
        let rotation = self.get_int(c"video-out-params/rotate").unwrap_or(0);
        Some(if rotation.rem_euclid(180) == 90 {
            1.0 / aspect
        } else {
            aspect
        })
    }

    fn log_pipeline(&self) {
        // mpv also sends this event while tearing video down, when there is nothing to verify.
        let Some(vo) = self.get_string(c"current-vo") else {
            debug!("video reconfigured without a video output");
            return;
        };
        // The output outlives a file, but its parameters don't: no parameters, no decoded video.
        let Some(colormatrix) = self.get_string(c"video-params/colormatrix") else {
            debug!("video reconfigured without decoded video");
            return;
        };
        let read = |name| self.get_string(name).unwrap_or_default();
        let context = read(c"current-gpu-context");
        let hwdec = read(c"hwdec-current");
        info!(
            "video pipeline: hwdec-current={hwdec} current-vo={vo} current-gpu-context={context} \
             gpu-api={} colormatrix={colormatrix} primaries={} gamma={}",
            read(c"gpu-api"),
            read(c"video-params/primaries"),
            read(c"video-params/gamma"),
        );
        if vo != "gpu-next" || context != "d3d11" {
            error!(
                "wrong video pipeline: current-vo={vo} (expected gpu-next), \
                 current-gpu-context={context} (expected d3d11)"
            );
        }
        if hwdec.is_empty() || hwdec == "no" {
            warn!("software decoding: hwdec-current={hwdec:?}");
        }
        self.events.send(PlayerEvent::VideoConfigured);
    }

    /// Once per file, reports a video track that plays without any video output.
    fn check_video_output(&self) {
        if self.output_checked.replace(true) || self.get_string(c"current-vo").is_some() {
            return;
        }
        let has_video = (0..self.get_int(c"track-list/count").unwrap_or(0)).any(|index| {
            let read = |field: &str| {
                CString::new(format!("track-list/{index}/{field}"))
                    .ok()
                    .and_then(|name| self.get_string(&name))
            };
            read("type").as_deref() == Some("video") && read("albumart").as_deref() != Some("yes")
        });
        if has_video {
            error!("the file has video, but there is no video output");
        }
    }

    /// Saves a JPEG thumbnail for the current video into `%LOCALAPPDATA%\Laterna\thumbs\` once per
    /// file, if not already cached (e.g. downloaded from yt-dlp for web streams).
    fn capture_history_thumbnail(&self) {
        if self.thumb_captured.get() || self.get_string(c"current-vo").is_none() {
            return;
        }
        let path = self
            .current
            .borrow()
            .as_ref()
            .map(|current| current.path.clone());
        let Some(path) = path else {
            return;
        };
        let Some(dest) = super::storage::history_thumb_path(&path) else {
            self.thumb_captured.set(true);
            return;
        };
        self.thumb_captured.set(true);
        if dest.exists() {
            return;
        }
        if let Some(dir) = dest.parent()
            && let Err(err) = std::fs::create_dir_all(dir)
        {
            warn!(%err, "could not create thumbs directory");
            return;
        }
        if let Some(dest_str) = dest.to_str() {
            debug!("capturing history thumbnail -> {dest_str}");
            let _ = self.command_async(&["screenshot-to-file", dest_str, "video"]);
        }
    }
}

/// A bounded window of at most `limit` items centered around `index`, returning the slice range
/// and `index` relative to that window.
fn playlist_window(len: usize, index: usize, limit: usize) -> (std::ops::Range<usize>, usize) {
    if len <= limit || limit == 0 {
        return (0..len, index);
    }
    let half = limit / 2;
    let start = index.saturating_sub(half).min(len - limit);
    let end = start + limit;
    (start..end, index - start)
}

fn is_media_file(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| MEDIA_EXTENSIONS.iter().any(|m| ext.eq_ignore_ascii_case(m)))
}

/// Natural filename comparison so `ep2.mkv` sorts before `ep10.mkv`.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.as_bytes().iter().peekable();
    let mut bi = b.as_bytes().iter().peekable();
    loop {
        match (ai.peek(), bi.peek()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(&&ac), Some(&&bc)) if ac.is_ascii_digit() && bc.is_ascii_digit() => {
                let mut an: u64 = 0;
                while let Some(&&c) = ai.peek() {
                    if !c.is_ascii_digit() {
                        break;
                    }
                    an = an.saturating_mul(10).saturating_add(u64::from(c - b'0'));
                    ai.next();
                }
                let mut bn: u64 = 0;
                while let Some(&&c) = bi.peek() {
                    if !c.is_ascii_digit() {
                        break;
                    }
                    bn = bn.saturating_mul(10).saturating_add(u64::from(c - b'0'));
                    bi.next();
                }
                match an.cmp(&bn) {
                    std::cmp::Ordering::Equal => {}
                    other => return other,
                }
            }
            (Some(&&ac), Some(&&bc)) => {
                ai.next();
                bi.next();
                match ac.to_ascii_lowercase().cmp(&bc.to_ascii_lowercase()) {
                    std::cmp::Ordering::Equal => {}
                    other => return other,
                }
            }
        }
    }
}

/// A per-file option for `loadfile`, quoted so that the value may hold commas and the like.
fn option(name: &str, value: &str) -> String {
    format!("{name}=%{}%{value}", value.len())
}

fn start_option(start: Option<f64>) -> String {
    start.map_or_else(String::new, |start| format!("start={start:.3}"))
}

fn resume_text(resume: Option<f64>) -> String {
    resume.map_or_else(String::new, |position| {
        format!(", resuming at {position:.1} s")
    })
}

/// # Safety
/// `property` must come from an `MPV_EVENT_PROPERTY_CHANGE` that is still current.
unsafe fn property_event(id: u64, property: &ffi::MpvEventProperty) -> Event {
    // MPV_FORMAT_NONE means that the property is currently unavailable.
    let available = property.format != ffi::MPV_FORMAT_NONE && !property.data.is_null();
    let double = || {
        (available && property.format == ffi::MPV_FORMAT_DOUBLE)
            // SAFETY: with this format `data` points to a double.
            .then(|| unsafe { *property.data.cast::<f64>() })
    };
    let flag = || {
        (available && property.format == ffi::MPV_FORMAT_FLAG)
            // SAFETY: with this format `data` points to an int.
            .then(|| unsafe { *property.data.cast::<c_int>() } != 0)
    };
    match id {
        ID_TIME_POS => Event::Property(PlayerEvent::TimePos(double())),
        ID_DURATION => Event::Property(PlayerEvent::Duration(double())),
        ID_PAUSE => Event::Property(PlayerEvent::Paused(flag())),
        ID_MUTE => Event::Property(PlayerEvent::Muted(flag())),
        ID_TRACK_LIST => Event::TracksChanged,
        ID_SPEED => Event::Property(PlayerEvent::Speed(double())),
        ID_CACHE_DURATION => Event::Property(PlayerEvent::CacheDuration(double())),
        ID_CACHE_TIME => Event::CacheTime(double()),
        ID_CACHE_STATE => {
            if available && property.format == ffi::MPV_FORMAT_NODE {
                // SAFETY: with MPV_FORMAT_NODE, `data` points to a valid `MpvNode` for this event.
                let node = unsafe { &*property.data.cast::<ffi::MpvNode>() };
                // SAFETY: `node` belongs to the current `MPV_EVENT_PROPERTY_CHANGE` event.
                unsafe { parse_cache_state(node) }.unwrap_or(Event::Other)
            } else {
                Event::Other
            }
        }
        ID_MEDIA_TITLE => {
            let title = (available && property.format == ffi::MPV_FORMAT_STRING)
                // SAFETY: with this format `data` points to a C string pointer.
                .then(|| unsafe { copy_str(*property.data.cast::<*const c_char>()) });
            Event::Property(PlayerEvent::Title(title))
        }
        _ => Event::Other,
    }
}

/// # Safety
/// `text` must be null or a valid C string.
pub(crate) unsafe fn copy_str(text: *const c_char) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: not null, and the caller guarantees a valid C string.
    unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

/// Where compiled shaders are kept between runs.
fn shader_cache_dir() -> Option<std::path::PathBuf> {
    let dir = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
        .join("Laterna")
        .join("shader-cache");
    if let Err(err) = std::fs::create_dir_all(&dir) {
        warn!(%err, "could not create the shader cache directory");
        return None;
    }
    Some(dir)
}

fn playback_cache_dir() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(|d| {
            std::path::PathBuf::from(d)
                .join("Laterna")
                .join("playback-cache")
        })
        .unwrap_or_else(|| std::env::temp_dir().join("laterna-playback-cache"));
    if std::fs::create_dir_all(&base).is_err() {
        return std::env::temp_dir();
    }
    base
}

fn is_global_state_command(cmd: &PlayerCommand) -> bool {
    matches!(
        cmd,
        PlayerCommand::SetPersonalMode(_)
            | PlayerCommand::SetVolume(_)
            | PlayerCommand::AdjustVolume { .. }
            | PlayerCommand::SetMute(_)
            | PlayerCommand::ToggleMute
            | PlayerCommand::SetSpeed(_)
            | PlayerCommand::CycleRepeat
            | PlayerCommand::SetBuffer { .. }
            | PlayerCommand::AdjustSubtitleDelay(_)
    )
}

/// The volume after a step. On the way up it stops at 100, unless it is there already and may go
/// on.
fn step_volume(current: f64, change: f64, may_boost: bool) -> f64 {
    let stops = change > 0.0 && (current < 100.0 || (current == 100.0 && !may_boost));
    let max = if stops { 100.0 } else { MAX_VOLUME };
    (current + change).clamp(0.0, max)
}

/// What the signal is multiplied by for a volume above 100.
fn boost_factor(volume: f64) -> f64 {
    let db = (volume - 100.0).max(0.0) / (MAX_VOLUME - 100.0) * MAX_BOOST_DB;
    10f64.powf(db / 20.0)
}

/// Coalesces queued commands before sending them to mpv:
/// - Drops any commands before the latest `LoadFile`/`LoadStream`/`Stop`.
/// - Collapses consecutive `SeekAbsolute` to the last one.
/// - Sums consecutive `SeekRelative` deltas.
/// - Collapses consecutive `SetVolume` to the last one.
fn coalesce_commands(commands: Vec<PlayerCommand>) -> Vec<PlayerCommand> {
    let start = commands
        .iter()
        .rposition(|c| {
            matches!(
                c,
                PlayerCommand::LoadFile(_)
                    | PlayerCommand::LoadIntro(_)
                    | PlayerCommand::LoadStream(_)
                    | PlayerCommand::Stop
            )
        })
        .unwrap_or(0);
    let mut out: Vec<PlayerCommand> = Vec::with_capacity(commands.len());
    for (idx, cmd) in commands.into_iter().enumerate() {
        if idx < start && !is_global_state_command(&cmd) {
            continue;
        }
        match (out.last_mut(), &cmd) {
            (Some(PlayerCommand::SeekAbsolute(prev)), PlayerCommand::SeekAbsolute(next)) => {
                *prev = *next;
            }
            (Some(PlayerCommand::SeekRelative(prev)), PlayerCommand::SeekRelative(next)) => {
                *prev = prev.saturating_add(*next);
            }
            (Some(PlayerCommand::SetVolume(prev)), PlayerCommand::SetVolume(next)) => {
                *prev = *next;
            }
            _ => out.push(cmd),
        }
    }
    out
}

/// Chooses `"absolute+exact"` for local files, live streams, buffered targets, or short jumps,
/// and `"absolute+keyframes"` for unbuffered remote jumps (`>= 8.0` s) so distant seeks respond
/// immediately without decoding an extra GOP.
fn choose_seek_mode(
    target: f64,
    current: f64,
    is_network: bool,
    is_live: bool,
    cache_time: f64,
    ranges: &[(f64, f64)],
) -> &'static str {
    if !is_network || is_live {
        return "absolute+exact";
    }
    let in_ranges = ranges
        .iter()
        .any(|&(start, end)| target >= start && target <= end);
    let in_forward_cache = target >= current && target <= cache_time;
    if in_ranges || in_forward_cache || (target - current).abs() < 8.0 {
        "absolute+exact"
    } else {
        "absolute+keyframes"
    }
}

/// # Safety
/// `node` must be a valid `MpvNode` from the current `MPV_EVENT_PROPERTY_CHANGE` event.
unsafe fn parse_cache_state(node: &ffi::MpvNode) -> Option<Event> {
    // SAFETY: `node` is valid for the current event; helpers check format tags and pointers.
    unsafe {
        let ranges_node = node_map_field(node, b"seekable-ranges")?;
        let (_, range_items) = node_entries(ranges_node, ffi::MPV_FORMAT_NODE_ARRAY)?;
        let ranges = range_items
            .iter()
            .filter_map(|entry| {
                let start = node_double(node_map_field(entry, b"start")?)?;
                let end = node_double(node_map_field(entry, b"end")?)?;
                (start.is_finite() && end.is_finite() && end > start).then_some((start, end))
            })
            .collect();
        Some(Event::CacheState { ranges })
    }
}

fn merge_cache_ranges(existing: &[(f64, f64)], incoming: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut all: Vec<(f64, f64)> = existing
        .iter()
        .chain(incoming.iter())
        .copied()
        .filter(|&(a, b)| a.is_finite() && b.is_finite() && a >= 0.0 && b > a)
        .collect();
    all.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(all.len());
    for (start, end) in all {
        if let Some(last) = merged.last_mut()
            && start <= last.1 + 1.0
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

/// # Safety
/// `node` must be a valid `MpvNode`, and `format` must be `MPV_FORMAT_NODE_ARRAY` or
/// `MPV_FORMAT_NODE_MAP`.
unsafe fn node_entries(
    node: &ffi::MpvNode,
    format: ffi::MpvFormat,
) -> Option<(&ffi::MpvNodeList, &[ffi::MpvNode])> {
    if !matches!(format, ffi::MPV_FORMAT_NODE_ARRAY | ffi::MPV_FORMAT_NODE_MAP)
        || node.format != format
    {
        return None;
    }
    // SAFETY: when `format` is `NODE_ARRAY` or `NODE_MAP`, `u.list` points to `MpvNodeList`.
    let list = unsafe { node.u.list.as_ref()? };
    let values = if list.num <= 0 || list.values.is_null() {
        &[]
    } else {
        // SAFETY: `list.values` has `list.num` elements when `list.num > 0`.
        unsafe { std::slice::from_raw_parts(list.values, list.num as usize) }
    };
    Some((list, values))
}

/// # Safety
/// `node` must be a valid `MpvNode`.
unsafe fn node_map_field<'a>(node: &'a ffi::MpvNode, key: &[u8]) -> Option<&'a ffi::MpvNode> {
    // SAFETY: `node_entries` validates `MPV_FORMAT_NODE_MAP` and `list.num`.
    let (list, values) = unsafe { node_entries(node, ffi::MPV_FORMAT_NODE_MAP)? };
    if list.keys.is_null() {
        return None;
    }
    values.iter().enumerate().find_map(|(i, value)| {
        // SAFETY: for `MPV_FORMAT_NODE_MAP`, `list.keys` has `list.num` C-string pointers.
        let key_ptr = unsafe { *list.keys.add(i) };
        if key_ptr.is_null() {
            return None;
        }
        // SAFETY: `key_ptr` is a valid C string from mpv.
        let name = unsafe { CStr::from_ptr(key_ptr) };
        (name.to_bytes() == key).then_some(value)
    })
}

fn node_double(node: &ffi::MpvNode) -> Option<f64> {
    if node.format == ffi::MPV_FORMAT_DOUBLE {
        // SAFETY: `u.double` is active when `format == MPV_FORMAT_DOUBLE`.
        Some(unsafe { node.u.double })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_quoted_by_length() {
        assert_eq!(option("referrer", "a,b"), "referrer=%3%a,b");
        assert_eq!(
            option("force-media-title", "Ünï"),
            "force-media-title=%5%Ünï"
        );
        assert_eq!(start_option(Some(1.5)), "start=1.500");
        assert_eq!(start_option(None), "");
    }

    #[test]
    fn playlist_window_centers_around_current_index() {
        assert_eq!(playlist_window(5, 2, 200), (0..5, 2));
        assert_eq!(playlist_window(10, 0, 4), (0..4, 0));
        assert_eq!(playlist_window(10, 5, 4), (3..7, 2));
        assert_eq!(playlist_window(10, 9, 4), (6..10, 3));
    }

    #[test]
    fn passes_full_volume_only_with_a_new_press() {
        // Held from 90: it stops at 100.
        let mut volume = 90.0;
        for repeat in 0..5 {
            volume = step_volume(volume, 5.0, repeat == 0);
        }
        assert_eq!(volume, 100.0);
        assert_eq!(step_volume(98.0, 5.0, true), 100.0);
        // A new press, held on.
        for repeat in 0..50 {
            volume = step_volume(volume, 5.0, repeat == 0);
            assert!(volume > 100.0);
        }
        assert_eq!(volume, 200.0);
        // Down doesn't stop on the way.
        for _ in 0..50 {
            volume = step_volume(volume, -5.0, false);
        }
        assert_eq!(volume, 0.0);
    }

    #[test]
    fn boosts_up_to_ten_decibels() {
        assert_eq!(boost_factor(40.0), 1.0);
        assert_eq!(boost_factor(100.0), 1.0);
        assert!((boost_factor(200.0) - 3.1623).abs() < 1e-3);
    }

    #[test]
    fn coalesces_queued_seeks_volumes_and_loads() {
        let cmds = vec![
            PlayerCommand::LoadFile("old.mp4".into()),
            PlayerCommand::SeekAbsolute(10.0),
            PlayerCommand::LoadFile("new.mp4".into()),
            PlayerCommand::SeekAbsolute(20.0),
            PlayerCommand::SeekAbsolute(35.0),
            PlayerCommand::SeekRelative(5),
            PlayerCommand::SeekRelative(5),
            PlayerCommand::SetVolume(40.0),
            PlayerCommand::SetVolume(75.0),
        ];
        let out = coalesce_commands(cmds);
        assert_eq!(out.len(), 4);
        assert!(matches!(&out[0], PlayerCommand::LoadFile(p) if p == "new.mp4"));
        assert!(
            matches!(out[1], PlayerCommand::SeekAbsolute(t) if (t - 35.0).abs() < f64::EPSILON)
        );
        assert!(matches!(out[2], PlayerCommand::SeekRelative(10)));
        assert!(matches!(out[3], PlayerCommand::SetVolume(v) if (v - 75.0).abs() < f64::EPSILON));
    }

    #[test]
    fn chooses_adaptive_seek_mode() {
        // Local files & live streams always exact
        assert_eq!(
            choose_seek_mode(300.0, 10.0, false, false, 0.0, &[]),
            "absolute+exact"
        );
        assert_eq!(
            choose_seek_mode(300.0, 10.0, true, true, 0.0, &[]),
            "absolute+exact"
        );
        // Short network jumps (< 8s) are exact
        assert_eq!(
            choose_seek_mode(15.0, 10.0, true, false, 12.0, &[]),
            "absolute+exact"
        );
        // Buffered network jumps are exact
        assert_eq!(
            choose_seek_mode(
                120.0,
                10.0,
                true,
                false,
                30.0,
                &[(0.0, 30.0), (100.0, 150.0)]
            ),
            "absolute+exact"
        );
        // Unbuffered distant network jumps use keyframes
        assert_eq!(
            choose_seek_mode(300.0, 10.0, true, false, 30.0, &[(0.0, 30.0)]),
            "absolute+keyframes"
        );
    }

    #[test]
    fn merges_overlapping_and_disjoint_cache_ranges() {
        let existing = vec![(0.0, 45.0), (120.0, 160.0)];
        let incoming = vec![(45.5, 90.0), (150.0, 180.0), (300.0, 320.0)];
        let merged = merge_cache_ranges(&existing, &incoming);
        assert_eq!(merged, vec![(0.0, 90.0), (120.0, 180.0), (300.0, 320.0)]);
    }

    #[test]
    fn buffer_byte_limits_scale_and_clamp() {
        assert_eq!(forward_max_bytes_mib(5), 32);
        assert_eq!(forward_max_bytes_mib(45), 90);
        assert_eq!(forward_max_bytes_mib(300), 512);
        assert_eq!(backward_max_bytes_mib(0), 0);
        assert_eq!(backward_max_bytes_mib(5), 16);
        assert_eq!(backward_max_bytes_mib(20), 30);
        assert_eq!(backward_max_bytes_mib(300), 384);
    }
}

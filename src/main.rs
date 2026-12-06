#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod core;
mod platform;
mod plugins;
mod stream;
mod ui;

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::error::Error;
use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use libloading::os::windows::Library;
use tracing::level_filters::LevelFilter;
use tracing::{debug, error, info, trace, warn};
use windows::Win32::Foundation::{HWND, RECT};

use crate::core::ffi::{self, MpvApi};
use crate::core::mpv::{PlayerClient, PlayerCommand, PlayerEvent, StreamLoad, Track, TrackKind};
use crate::core::storage::{self, HistoryEntry, Storage};
use crate::core::thumbs::{Source, Thumbnailer};
use crate::platform::win32::{self, Awake, Clipboard, HostEvent, HostWindow, Layout};
use crate::plugins::{PluginButton, PluginEvent, PluginHost, Request};
use crate::stream::info::{QualityKind, StreamInfo};
use crate::stream::{ResolveError, Resolver};
use crate::ui::{HistoryItem, MenuRow};
use crate::ui::overlay::{Callbacks, Overlay};

fn main() -> ExitCode {
    let level = std::env::var("LATERNA_LOG")
        .ok()
        .and_then(|level| level.parse().ok())
        .unwrap_or(LevelFilter::INFO);
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(std::io::stdout().is_terminal())
        .init();

    // Declared before everything that uses its function pointers, so it is unloaded last. `run`
    // joins the mpv thread before it returns.
    let Some((_library, api)) = load_mpv() else {
        return ExitCode::FAILURE;
    };
    run(api)
}

fn show_startup_error(message: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::PCWSTR;

    let title: Vec<u16> = OsStr::new("Laterna")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let body: Vec<u16> = OsStr::new(message)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `title` and `body` are valid null-terminated UTF-16 buffers, and HWND(null) is valid.
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(body.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn load_mpv() -> Option<(Library, MpvApi)> {
    let path = match std::env::current_exe() {
        Ok(exe) => exe.with_file_name("libmpv-2.dll"),
        Err(err) => {
            error!(%err, "could not determine the executable's directory");
            show_startup_error(&format!(
                "Could not determine the executable's directory:\n{err}"
            ));
            return None;
        }
    };
    let library = match ffi::load_library(&path) {
        Ok(library) => library,
        Err(err) => {
            let reason = describe(&err);
            error!("could not load {}: {}", path.display(), reason);
            show_startup_error(&format!(
                "Could not load {}.\n\n{reason}",
                path.display()
            ));
            return None;
        }
    };
    let api = match MpvApi::resolve(&library) {
        Ok(api) => api,
        Err(err) => {
            let reason = describe(&err);
            error!("{} is not usable: {}", path.display(), reason);
            show_startup_error(&format!(
                "{} is not usable.\n\n{reason}",
                path.display()
            ));
            return None;
        }
    };
    // SAFETY: this function has no preconditions, and `library` is loaded.
    let version = unsafe { (api.client_api_version)() };
    let (major, minor) = (version >> 16, version & 0xffff);
    let header = format!("{}.{}", ffi::MPV_MAJOR_VERSION, ffi::MPV_MINOR_VERSION);
    if major != ffi::MPV_MAJOR_VERSION {
        error!("libmpv client API mismatch: DLL {major}.{minor}, header {header}");
        show_startup_error(&format!(
            "libmpv client API mismatch: DLL {major}.{minor}, expected {header}."
        ));
        return None;
    }
    info!(
        "loaded {} (client API {major}.{minor}, header {header})",
        path.display()
    );
    Some((library, api))
}

/// An error with its causes, which is where libloading keeps the OS error.
fn describe(err: &dyn Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        text = format!("{text}: {cause}");
        source = cause.source();
    }
    text
}

fn run(api: MpvApi) -> ExitCode {
    let (storage, storage_thread) = match Storage::spawn() {
        Ok(storage) => storage,
        Err(err) => {
            error!(%err, "could not start the storage thread");
            show_startup_error(&format!("Could not start the storage thread:\n{err}"));
            return ExitCode::FAILURE;
        }
    };
    let layout = load_layout(&storage);
    let app = Rc::new(App::default());
    app.storage.get_or_init(|| storage.clone());
    app.stream_height.set(
        storage
            .preference(STREAM_HEIGHT_KEY)
            .and_then(|text| text.parse().ok()),
    );
    let handler = {
        let app = Rc::clone(&app);
        Box::new(move |host, event| app.handle(host, event))
    };
    let window = match HostWindow::create(handler) {
        Ok(window) => window,
        Err(err) => {
            error!(%err, "could not create the window");
            show_startup_error(&format!("Could not create the window:\n{err}"));
            return ExitCode::FAILURE;
        }
    };
    // Weak, because the app owns the overlay.
    let weak = Rc::downgrade(&app);
    let callbacks = Callbacks {
        send: {
            let app = weak.clone();
            Box::new(move |command| {
                if let Some(app) = app.upgrade() {
                    app.send(command);
                }
            })
        },
        plugin_click: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.click_plugin_button(index);
                }
            })
        },
        menu_pick: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.pick_menu_row(index);
                }
            })
        },
        preview: {
            let app = weak.clone();
            Box::new(move |fraction| {
                if let Some(app) = app.upgrade() {
                    app.preview(fraction);
                }
            })
        },
        history_toggle: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.toggle_history();
                }
            })
        },
        history_pick: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.pick_history(index);
                }
            })
        },
        history_remove: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.remove_history(index);
                }
            })
        },
        history_hover: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.hover_history(index);
                }
            })
        },
    };
    let overlay = match Overlay::create(window.hwnd(), callbacks) {
        Ok(overlay) => overlay,
        Err(err) => {
            error!(%err, "could not set up the overlay");
            return ExitCode::FAILURE;
        }
    };
    app.overlay.get_or_init(|| overlay);
    let player =
        match PlayerClient::spawn(api, window.video_id(), window.notifier(), storage.clone()) {
            Ok(player) => app.player.get_or_init(|| player),
            Err(err) => {
                error!(%err, "could not start the mpv thread");
                return ExitCode::FAILURE;
            }
        };
    // Without plugins, Laterna still plays.
    match PluginHost::spawn(window.notifier(), storage.clone()) {
        Ok(plugins) => {
            app.plugins.get_or_init(|| plugins);
        }
        Err(err) => error!(%err, "could not start the plugin thread"),
    }
    // Without these, Laterna still plays files.
    match Resolver::spawn(window.notifier()) {
        Ok(resolver) => {
            app.resolver.replace(Some(resolver));
        }
        Err(err) => error!(%err, "could not start the net thread"),
    }
    match Thumbnailer::spawn(api, window.notifier()) {
        Ok(thumbs) => {
            app.thumbs.replace(Some(thumbs));
        }
        Err(err) => error!(%err, "could not start the thumbnail thread"),
    }
    if let Some(target) = file_argument() {
        app.open(target);
    }
    window.show(layout);

    if let Err(err) = slint::run_event_loop() {
        error!(%err, "the event loop failed");
        app.failed.set(true);
    }
    // Normally the window is gone by now. If the loop ended early, mpv still needs it and its
    // messages until it has shut down.
    if win32::is_window(window.hwnd()) {
        app.close(window.hwnd());
        win32::run_until_destroyed(window.hwnd());
    }

    if let Some(plugins) = app.plugins.get() {
        plugins.stop();
    }
    if let Some(mut resolver) = app.resolver.take() {
        resolver.stop();
    }
    // Before mpv's library is unloaded, which happens after `run`.
    if let Some(mut thumbs) = app.thumbs.take() {
        thumbs.stop();
    }
    // Normally mpv is gone too. This keeps `join` from waiting forever if a message got lost.
    player.send(PlayerCommand::Quit);
    player.release_wake();
    while player.next_event().is_some() {}
    player.join();
    // After the mpv thread, which saves the last progress as it ends.
    storage.close();
    storage_thread.join();
    info!("exiting");
    if app.failed.get() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The file or link given on the command line. A file's path is made absolute.
fn file_argument() -> Option<String> {
    let mut args = std::env::args_os().skip(1);
    let file = args.next()?;
    let ignored = args.count();
    if ignored > 0 {
        warn!("opening the first file, ignoring {ignored} more argument(s)");
    }
    if let Some(link) = file.to_str().filter(|text| stream::is_link(text)) {
        return Some(link.to_owned());
    }
    let path = std::path::absolute(Path::new(&file)).unwrap_or(PathBuf::from(file));
    OsString::from(path)
        .into_string()
        .inspect_err(|path| {
            error!(
                "skipping a file whose path isn't valid Unicode: {}",
                path.display()
            );
        })
        .ok()
}

const WINDOW_KEY: &str = "window";
const PIP_KEY: &str = "pip";
/// The height of the stream quality picked last.
const STREAM_HEIGHT_KEY: &str = "stream_height";
const ERROR_TOAST: Duration = Duration::from_secs(8);

fn load_layout(storage: &Storage) -> Layout {
    let window = storage
        .preference(WINDOW_KEY)
        .and_then(|text| storage::decode_ints::<5>(&text))
        .and_then(|[left, top, right, bottom, maximized]| {
            Some((rect(left, top, right, bottom)?, maximized != 0))
        });
    let pip = storage
        .preference(PIP_KEY)
        .and_then(|text| storage::decode_ints::<4>(&text))
        .and_then(|[left, top, right, bottom]| rect(left, top, right, bottom));
    debug!(?window, ?pip, "restoring the layout");
    Layout { window, pip }
}

fn save_layout(storage: &Storage, layout: Layout) {
    debug!(?layout, "saving the layout");
    if let Some((rect, maximized)) = layout.window {
        let values = [
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            i32::from(maximized),
        ];
        storage.set_preference(WINDOW_KEY, storage::encode_ints(&values));
    }
    if let Some(rect) = layout.pip {
        let values = [rect.left, rect.top, rect.right, rect.bottom];
        storage.set_preference(PIP_KEY, storage::encode_ints(&values));
    }
}

/// A rect that isn't empty.
fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Option<RECT> {
    (right > left && bottom > top).then_some(RECT {
        left,
        top,
        right,
        bottom,
    })
}

/// Connects the host window to the player. Lives on the main thread.
#[derive(Default)]
struct App {
    player: OnceCell<PlayerClient>,
    overlay: OnceCell<Overlay>,
    storage: OnceCell<Storage>,
    plugins: OnceCell<PluginHost>,
    /// As the bar shows them.
    plugin_buttons: RefCell<Vec<PluginButton>>,
    closing: Cell<bool>,
    failed: Cell<bool>,
    video_windows_logged: Cell<bool>,
    playback: Cell<Playback>,
    awake: Cell<Option<Awake>>,
    resolver: RefCell<Option<Resolver>>,
    thumbs: RefCell<Option<Thumbnailer>>,
    /// The stream that is playing or being loaded.
    stream: RefCell<Option<Stream>>,
    /// Preferred stream height, cached in memory to avoid a storage round-trip per switch.
    stream_height: Cell<Option<u32>>,
    /// Whether the current link already fell back from Innertube to yt-dlp after a playback error.
    stream_fallback_tried: Cell<bool>,
    /// The link currently being opened, for transitioning Opening → Opened / Failed.
    pending_link: RefCell<Option<PendingLink>>,
    tracks: RefCell<Vec<Track>>,
    /// What each row of the menu does.
    menu: RefCell<Vec<MenuAction>>,
    /// The watch history entries currently shown in the History overlay.
    history: RefCell<Vec<HistoryEntry>>,
    /// Cached Slint images for history entries, keyed by history `path`.
    history_thumbs: RefCell<HashMap<String, slint::Image>>,
    /// Loads uncached history thumbnails one per tick after the panel opens so Ctrl+H is instant.
    history_thumb_timer: slint::Timer,
    /// Debounces Watch History hover prefetching.
    history_hover_timer: slint::Timer,
    /// When the current link started opening, for `LATERNA_PERF` timing.
    open_started: Cell<Option<Instant>>,
    position: Cell<Option<f64>>,
    duration: Cell<Option<f64>>,
    preview: RefCell<Preview>,
}

enum PendingLink {
    Resolving { site: stream::Site, url: String },
    LoadingStream { site: stream::Site, url: String },
}

impl PendingLink {
    fn into_parts(self) -> (stream::Site, String) {
        match self {
            Self::Resolving { site, url } | Self::LoadingStream { site, url } => (site, url),
        }
    }
}

struct Stream {
    info: StreamInfo,
    /// Index into `info.qualities`.
    quality: usize,
}

#[derive(Clone, Copy)]
enum MenuAction {
    Heading,
    Quality(usize),
    Track(TrackKind, Option<i64>),
    /// Index into the stream's subtitles.
    StreamSubtitle(usize),
}

/// The seekbar previews of the loaded file.
#[derive(Default)]
struct Preview {
    /// Counts the files, so that previews of an earlier one are recognised.
    generation: u64,
    /// Seconds between storyboard tiles; `None` for a file's frames.
    tile_seconds: Option<f64>,
    available: bool,
    images: HashMap<u32, slint::Image>,
    /// The preview under the pointer.
    hovered: Option<u32>,
    /// The preview asked for last.
    requested: Option<u32>,
}

impl Preview {
    fn spacing(&self, duration: f64) -> f64 {
        match self.tile_seconds {
            Some(seconds) => seconds,
            None => Source::File(String::new()).spacing(duration),
        }
    }
}

/// What decides whether the computer has to stay awake.
#[derive(Clone, Copy, Default)]
struct Playback {
    loaded: bool,
    paused: bool,
    video: bool,
}

impl Playback {
    fn awake(self) -> Awake {
        // At the end of a file, mpv pauses (`keep-open`).
        if !self.loaded || self.paused {
            Awake::Nothing
        } else if self.video {
            Awake::Display
        } else {
            Awake::System
        }
    }
}

impl App {
    fn handle(self: &Rc<Self>, host: HWND, event: HostEvent) {
        match event {
            HostEvent::MoveFinished => {
                if let Some(overlay) = self.overlay.get() {
                    overlay.release_pointer(host);
                }
            }
            HostEvent::CloseRequested => self.close(host),
            HostEvent::PlayerEvent => self.drain_player_events(host),
            HostEvent::PluginRequest => self.drain_plugin_requests(host),
            HostEvent::PluginKey { key, repeat } => {
                if let Some(plugins) = self.plugins.get() {
                    plugins.key(key, repeat);
                }
            }
            HostEvent::MpvDestroyed => {
                if !self.closing.replace(true) {
                    error!("the player stopped unexpectedly, closing");
                    self.failed.set(true);
                }
                self.finish(host);
            }
            HostEvent::TogglePause => self.send(PlayerCommand::TogglePause),
            HostEvent::SeekRelative(seconds) => self.send(PlayerCommand::SeekRelative(seconds)),
            HostEvent::OpenFile(path) => self.open_file(path),
            HostEvent::Paste => self.paste(host),
            HostEvent::ToggleHistory => self.toggle_history(),
            HostEvent::ClosePopups => {
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().close_popups();
                }
            }
            HostEvent::StreamOutcome => self.drain_resolved(),
            HostEvent::Thumbnail => self.drain_thumbnails(),
            HostEvent::AdjustVolume(change) => {
                self.send(PlayerCommand::AdjustVolume(change));
                self.wake_hud();
            }
            HostEvent::ToggleMute => {
                self.send(PlayerCommand::ToggleMute);
                self.wake_hud();
            }
            HostEvent::WindowMode(mode) => {
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_window_mode(mode);
                }
            }
        }
    }

    fn send(&self, command: PlayerCommand) {
        if self.closing.get() {
            return;
        }
        if !self.player.get().is_some_and(|player| player.send(command)) {
            warn!("command dropped: the player isn't running");
        }
    }

    /// Asks the mpv thread to quit. The window is destroyed once mpv is, on `MpvDestroyed`.
    fn close(&self, host: HWND) {
        let Some(player) = self.player.get() else {
            self.finish(host);
            return;
        };
        if self.closing.replace(true) {
            // Only if `WM_APP_MPV_DESTROYED` got lost: never leave a window that can't be closed.
            if player.is_finished() {
                self.finish(host);
            }
            return;
        }
        info!("closing");
        if !player.send(PlayerCommand::Quit) {
            self.finish(host);
            return;
        }
        player.release_wake();
    }

    /// The end of the shutdown, with mpv gone.
    fn finish(&self, host: HWND) {
        self.update_awake(Playback::default());
        if let Some(storage) = self.storage.get() {
            save_layout(storage, win32::layout(host));
        }
        if let Some(overlay) = self.overlay.get() {
            overlay.close(host);
        }
        win32::destroy_host(host);
        if let Err(err) = slint::quit_event_loop() {
            error!(%err, "could not quit the event loop");
        }
    }

    fn drain_plugin_requests(&self, host: HWND) {
        let Some(plugins) = self.plugins.get() else {
            return;
        };
        plugins.clear_wakeup_flag();
        while let Some(request) = plugins.next_request() {
            match request {
                Request::Player(PlayerCommand::LoadFile(target)) => self.open(target),
                Request::Player(command) => self.send(command),
                Request::Keys(keys) => win32::set_plugin_keys(host, keys),
                Request::Toast(toast) => {
                    info!(target: "plugin", "[{}] toast: {}", toast.plugin, toast.text);
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().show_toast(&toast.text, toast.duration);
                    }
                }
                Request::Buttons(buttons) => {
                    debug!(count = buttons.len(), "plugin buttons");
                    if let Some(overlay) = self.overlay.get() {
                        let labels = buttons.iter().map(|button| button.label.as_str().into());
                        overlay.hud().set_plugin_buttons(labels.collect());
                    }
                    self.plugin_buttons.replace(buttons);
                }
            }
        }
    }

    fn click_plugin_button(&self, index: usize) {
        let Some(plugins) = self.plugins.get() else {
            return;
        };
        if let Some(button) = self.plugin_buttons.borrow().get(index) {
            debug!(
                plugin = button.plugin,
                id = button.id,
                "plugin button clicked"
            );
            plugins.click(button);
        }
    }

    /// Passes an event on to the plugins.
    fn forward(&self, event: PluginEvent) {
        if let Some(plugins) = self.plugins.get() {
            plugins.notify(event);
        }
    }

    /// Shows the controls, so that a change made with the keyboard can be seen.
    fn wake_hud(&self) {
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().wake();
        }
    }

    fn drain_player_events(&self, host: HWND) {
        let Some(player) = self.player.get() else {
            return;
        };
        player.clear_wakeup_flag();
        let mut playback = self.playback.get();
        while let Some(event) = player.next_event() {
            if self.closing.get() {
                // Even now a late `Ready` has to wake the mpv thread, so that it sees `Quit`.
                // Letting go of the handle right after allows it to destroy mpv.
                if let PlayerEvent::Ready(wake) = event {
                    player.attach_wake(wake);
                    player.release_wake();
                }
                continue;
            }
            match event {
                PlayerEvent::Ready(wake) => {
                    player.attach_wake(wake);
                    win32::log_child_windows(host, "after mpv_initialize");
                }
                PlayerEvent::VideoConfigured => {
                    if !self.video_windows_logged.replace(true) {
                        win32::log_child_windows(host, "after the first video reconfig");
                    }
                }
                PlayerEvent::FileLoaded(loaded) => {
                    playback.loaded = loaded;
                    self.playback.set(playback);
                    if let Some(overlay) = self.overlay.get() {
                        if loaded {
                            let is_loading_stream = matches!(
                                *self.pending_link.borrow(),
                                Some(PendingLink::LoadingStream { .. })
                            );
                            if is_loading_stream {
                                if let Some(pending) = self.pending_link.take() {
                                    let (site, url) = pending.into_parts();
                                    overlay
                                        .hud()
                                        .show_loading_opened(site, &site.opened_label(&url));
                                }
                            } else if self.pending_link.borrow().is_none() {
                                overlay.hud().hide_loading();
                            }
                        } else {
                            overlay.hud().hide_resumed();
                            overlay.hud().set_site(stream::Site::None);
                        }
                    }
                    if !loaded {
                        self.forward(PluginEvent::End);
                    }
                    self.update_menu();
                }
                PlayerEvent::Path(path) => {
                    self.loaded(&path);
                    self.forward(PluginEvent::Load(path));
                }
                PlayerEvent::Tracks(tracks) => {
                    debug!(count = tracks.len(), "tracks");
                    self.tracks.replace(tracks);
                    self.update_menu();
                }
                PlayerEvent::VideoAspect(aspect) => {
                    debug!(?aspect);
                    playback.video = aspect.is_some();
                    win32::set_video_aspect(host, aspect);
                }
                PlayerEvent::VideoResolution(resolution) => {
                    debug!(?resolution);
                    let label = resolution
                        .map(|(w, h)| ui::hud::format_quality(w, h))
                        .unwrap_or_default();
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_quality_label(label);
                    }
                }
                PlayerEvent::Exiting => {
                    error!("the player is stopping unexpectedly, closing");
                    self.failed.set(true);
                    self.closing.set(true);
                    player.release_wake();
                }
                PlayerEvent::Paused(paused) => {
                    debug!(?paused);
                    playback.paused = paused.unwrap_or(false);
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_paused(paused.unwrap_or(false));
                    }
                    if let Some(paused) = paused {
                        self.forward(PluginEvent::Pause(paused));
                    }
                }
                PlayerEvent::Duration(duration) => {
                    debug!(?duration);
                    self.duration.set(duration);
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_duration(duration);
                    }
                    self.forward(PluginEvent::Duration(duration));
                }
                PlayerEvent::TimePos(position) => {
                    trace!(?position);
                    self.position.set(position);
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_position(position);
                    }
                    self.forward(PluginEvent::Time(position));
                }
                PlayerEvent::Volume(volume) => {
                    debug!(?volume);
                    if let Some(volume) = volume {
                        if let Some(overlay) = self.overlay.get() {
                            overlay.hud().set_volume(volume);
                        }
                        self.forward(PluginEvent::Volume(volume));
                    }
                }
                PlayerEvent::Muted(muted) => {
                    debug!(?muted);
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_muted(muted.unwrap_or(false));
                    }
                    if let Some(muted) = muted {
                        self.forward(PluginEvent::Mute(muted));
                    }
                }
                PlayerEvent::Title(title) => {
                    debug!(?title);
                    let title = title.unwrap_or_default();
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_title(title.clone());
                    }
                    self.forward(PluginEvent::Title(title));
                }
                PlayerEvent::Resumed(position) => {
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().show_resumed(position);
                    }
                }
                PlayerEvent::Speed(speed) => {
                    debug!(?speed);
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_speed(speed.unwrap_or(1.0));
                    }
                }
                PlayerEvent::Repeat(mode) => {
                    debug!(?mode);
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_repeat(mode);
                    }
                    self.toast(mode.label(), Duration::from_secs(2));
                }
                PlayerEvent::CacheDuration(seconds) => {
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_cache_duration(seconds);
                    }
                }
                PlayerEvent::HasPlaylist(has) => {
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_has_playlist(has);
                    }
                }
                PlayerEvent::LoadFailed(reason) => {
                    let is_loading_stream = matches!(
                        *self.pending_link.borrow(),
                        Some(PendingLink::LoadingStream { .. })
                    );
                    if is_loading_stream && let Some(pending) = self.pending_link.take() {
                        let (site, url) = pending.into_parts();
                        let (page_url, source) = self
                            .stream
                            .borrow()
                            .as_ref()
                            .map(|s| (s.info.page_url.clone(), s.info.source))
                            .unwrap_or_default();
                        stream::cache_invalidate(&url);
                        if !page_url.is_empty() {
                            stream::cache_invalidate(&page_url);
                        }
                        if source != "yt-dlp"
                            && !self.stream_fallback_tried.replace(true)
                            && let Some(resolver) = self.resolver.borrow().as_ref()
                            && resolver.resolve_ytdlp(url.clone()).is_some()
                        {
                            warn!(%url, %reason, "fast stream failed in mpv, falling back to yt-dlp");
                            self.pending_link.replace(Some(PendingLink::Resolving { site, url }));
                            continue;
                        }
                        if let Some(overlay) = self.overlay.get() {
                            overlay
                                .hud()
                                .show_loading_failed(site, &site.failed_label(&url));
                        }
                        self.toast(&format!("Could not open stream: {reason}"), ERROR_TOAST);
                    } else {
                        self.toast(&format!("Could not open video: {reason}"), ERROR_TOAST);
                    }
                }
            }
        }
        if !self.closing.get() {
            self.update_awake(playback);
        }
    }

    fn toast(&self, text: &str, duration: Duration) {
        info!("toast: {text}");
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().show_toast(text, duration);
        }
    }

    /// Opens a file or a link, as pasted, given on the command line or by a plugin.
    fn open(&self, target: String) {
        let target = target.trim().trim_matches('"').trim();
        if target.is_empty() {
            return;
        }
        if stream::is_link(target) {
            self.open_link(target.to_owned());
            return;
        }
        let path = Path::new(target);
        if path.is_absolute() && path.exists() {
            self.open_file(target.to_owned());
        } else {
            warn!("not a file nor a link: {target}");
            self.toast("Not a file or a link", ERROR_TOAST);
        }
    }

    fn open_file(&self, path: String) {
        if let Some(resolver) = self.resolver.borrow().as_ref() {
            resolver.cancel();
        }
        self.pending_link.take();
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().hide_loading();
        }
        self.send(PlayerCommand::LoadFile(path));
    }

    fn open_link(&self, url: String) {
        if self.playback.get().loaded {
            self.send(PlayerCommand::Stop);
        }
        self.stream_fallback_tried.set(false);
        self.open_started.set(Some(Instant::now()));
        let site = stream::Site::from_url(&url);
        let cached = stream::cache_get(&url).or_else(|| {
            (site == stream::Site::YouTube)
                .then(|| stream::youtube::extract_video_id(&url))
                .flatten()
                .and_then(|id| stream::cache_get(&stream::youtube::canonical_url(&id)))
        });
        if let Some(info) = cached {
            debug!(url, "using cached stream info");
            if let Some(resolver) = self.resolver.borrow().as_ref() {
                resolver.cancel();
            }
            if let Some(overlay) = self.overlay.get() {
                overlay.hud().show_loading(site, &site.opening_label(&url));
            }
            self.apply_resolved_stream(url, info);
            return;
        }
        let request = self
            .resolver
            .borrow()
            .as_ref()
            .and_then(|resolver| resolver.resolve(url.clone()));
        if request.is_some() {
            self.pending_link.replace(Some(PendingLink::Resolving {
                site,
                url: url.clone(),
            }));
            if let Some(overlay) = self.overlay.get() {
                overlay.hud().show_loading(site, &site.opening_label(&url));
            }
        } else {
            self.pending_link.take();
            // Without the net thread, mpv may still manage a direct link.
            self.send(PlayerCommand::LoadFile(url));
        }
    }

    fn paste(&self, host: HWND) {
        match win32::clipboard(host) {
            Some(Clipboard::File(path)) => self.open(path),
            Some(Clipboard::Text(text)) => {
                debug!(length = text.len(), "pasted text");
                self.open(text);
            }
            None => self.toast("Nothing to paste", ERROR_TOAST),
        }
    }

    fn drain_resolved(&self) {
        let (outcomes, latest) = match self.resolver.borrow().as_ref() {
            Some(resolver) => (resolver.drain(), resolver.latest()),
            None => return,
        };
        for resolved in outcomes {
            if resolved.request != latest {
                debug!(
                    request = resolved.request,
                    "a link resolved too late, ignoring it"
                );
                continue;
            }
            match resolved.result {
                Ok(info) => {
                    stream::cache_put(&resolved.url, &info);
                    self.apply_resolved_stream(resolved.url, info);
                }
                Err(ResolveError::Missing) => {
                    let site = self
                        .pending_link
                        .take()
                        .map(|pending| pending.into_parts().0)
                        .unwrap_or_else(|| stream::Site::from_url(&resolved.url));
                    if let Some(overlay) = self.overlay.get() {
                        overlay
                            .hud()
                            .show_loading_failed(site, &site.failed_label(&resolved.url));
                    }
                    self.send(PlayerCommand::LoadFile(resolved.url));
                }
                Err(ResolveError::Failed(text)) => {
                    warn!("failed to open {}: {text}", resolved.url);
                    let site = self
                        .pending_link
                        .take()
                        .map(|pending| pending.into_parts().0)
                        .unwrap_or_else(|| stream::Site::from_url(&resolved.url));
                    if let Some(overlay) = self.overlay.get() {
                        overlay
                            .hud()
                            .show_loading_failed(site, &site.failed_label(&resolved.url));
                    }
                }
            }
        }
    }

    fn apply_resolved_stream(&self, requested_url: String, info: StreamInfo) {
        if crate::core::perf::enabled()
            && let Some(started) = self.open_started.take()
        {
            info!(
                "[perf] open -> resolved ({}): {} ms",
                info.source,
                started.elapsed().as_millis()
            );
        }
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().hide_toast();
            overlay.hud().set_site(stream::Site::from_url(&info.page_url));
        }
        if let Some(thumb_url) = info.thumbnail.clone() {
            download_history_thumbnail(info.page_url.clone(), thumb_url);
        }
        let quality = info.pick_quality(self.stream_height.get());
        self.pending_link.replace(Some(PendingLink::LoadingStream {
            site: stream::Site::from_url(&requested_url),
            url: requested_url,
        }));
        self.stream.replace(Some(Stream { info, quality }));
        self.load_stream(None);
    }

    /// Loads the stream in its current quality.
    fn load_stream(&self, start: Option<f64>) {
        let load = {
            let stream = self.stream.borrow();
            let Some(Stream { info, quality }) = stream.as_ref() else {
                return;
            };
            let Some(chosen) = info.qualities.get(*quality) else {
                return;
            };
            info!("stream quality: {} (via {})", chosen.label, info.source);
            let mut is_hls_vod = false;
            let mut audio_only = false;
            let (video_url, audio_url) = if let Some(master) = info.hls_master_url.as_deref() {
                if chosen.kind == QualityKind::AudioOnly {
                    audio_only = true;
                    is_hls_vod = !info.is_live;
                    (stream::proxy::local_hls(master, 360, None), None)
                } else {
                    let max_height = chosen.height.unwrap_or(0);
                    is_hls_vod = !info.is_live;
                    if is_hls_vod {
                        let resume_at = start
                            .or_else(|| {
                                self.storage
                                    .get()
                                    .and_then(|s| s.resume_point(&info.page_url))
                            })
                            .unwrap_or(0.0);
                        stream::proxy::prefetch_opening(master, max_height, None, resume_at);
                    }
                    (stream::proxy::local_hls(master, max_height, None), None)
                }
            } else if chosen.kind == QualityKind::VideoOnly
                && let Some(audio) = info.audio.as_deref()
            {
                if stream::proxy::is_googlevideo_url(&chosen.url)
                    && stream::proxy::is_googlevideo_url(audio)
                {
                    let v = stream::proxy::local_url(
                        &chosen.url,
                        chosen.content_length,
                        chosen.mime.as_deref().unwrap_or("video/mp4"),
                    );
                    let a = stream::proxy::local_url(
                        audio,
                        info.audio_content_length,
                        info.audio_mime.as_deref().unwrap_or("audio/mp4"),
                    );
                    (stream::proxy::edl_source(&v, &a), None)
                } else {
                    (chosen.url.clone(), Some(audio.to_owned()))
                }
            } else if stream::proxy::is_googlevideo_url(&chosen.url) {
                let proxied = stream::proxy::local_url(
                    &chosen.url,
                    chosen.content_length,
                    chosen.mime.as_deref().unwrap_or("video/mp4"),
                );
                (proxied, None)
            } else {
                (chosen.url.clone(), None)
            };
            StreamLoad {
                page_url: info.page_url.clone(),
                video_url,
                audio_url,
                title: info.title.clone(),
                user_agent: info.user_agent.clone(),
                referer: info.referer.clone(),
                start,
                live: info.is_live,
                is_hls_vod,
                audio_only,
            }
        };
        self.send(PlayerCommand::LoadStream(load));
        self.update_menu();
    }

    /// A file or stream has loaded, known by its path or page.
    fn loaded(&self, path: &str) {
        let board = {
            let mut stream = self.stream.borrow_mut();
            if stream
                .as_ref()
                .is_some_and(|stream| stream.info.page_url != path)
            {
                stream.take();
            }
            stream
                .as_ref()
                .and_then(|stream| stream.info.storyboard.clone())
        };
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_site(stream::Site::from_url(path));
        }
        self.update_menu();
        let source = match board {
            Some(board) => Some(Source::Storyboard(board)),
            None if !stream::is_link(path) && Path::new(path).is_absolute() => {
                Some(Source::File(path.to_owned()))
            }
            None => None,
        };
        let generation = {
            let mut preview = self.preview.borrow_mut();
            let generation = preview.generation + 1;
            *preview = Preview {
                generation,
                tile_seconds: match &source {
                    Some(Source::Storyboard(board)) => Some(board.tile_seconds),
                    _ => None,
                },
                available: source.is_some(),
                ..Preview::default()
            };
            generation
        };
        debug!(available = source.is_some(), "seekbar previews");
        if let Some(thumbs) = self.thumbs.borrow().as_ref() {
            thumbs.open(generation, source);
        }
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_preview(None);
        }
    }

    /// The pointer is over the seekbar, at `fraction` of it.
    fn preview(&self, fraction: f64) {
        let Some(duration) = self.duration.get().filter(|duration| *duration > 0.0) else {
            return;
        };
        let (image, request) = {
            let mut preview = self.preview.borrow_mut();
            if !preview.available {
                return;
            }
            let spacing = preview.spacing(duration);
            let key = (fraction.clamp(0.0, 1.0) * duration / spacing) as u32;
            if preview.hovered == Some(key) {
                return;
            }
            preview.hovered = Some(key);
            let image = preview.images.get(&key).cloned();
            let request = (image.is_none() && preview.requested != Some(key)).then(|| {
                preview.requested = Some(key);
                (preview.generation, key, f64::from(key) * spacing)
            });
            (image, request)
        };
        trace!(cached = image.is_some(), "seekbar hovered");
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_preview(image);
        }
        if let Some((generation, key, seconds)) = request
            && let Some(thumbs) = self.thumbs.borrow().as_ref()
        {
            thumbs.request(generation, key, seconds);
        }
    }

    fn drain_thumbnails(&self) {
        let thumbnails = match self.thumbs.borrow().as_ref() {
            Some(thumbs) => thumbs.drain(),
            None => return,
        };
        let shown = {
            let mut preview = self.preview.borrow_mut();
            let mut shown = None;
            for thumbnail in thumbnails {
                if thumbnail.generation != preview.generation {
                    continue;
                }
                let pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    &thumbnail.rgba,
                    thumbnail.width,
                    thumbnail.height,
                );
                let image = slint::Image::from_rgba8(pixels);
                if preview.hovered == Some(thumbnail.key) {
                    debug!(key = thumbnail.key, "showing a seekbar preview");
                    shown = Some(image.clone());
                }
                preview.images.insert(thumbnail.key, image);
            }
            // The next request for the same preview has to be sent again.
            preview.requested = None;
            shown
        };
        if let Some(image) = shown
            && let Some(overlay) = self.overlay.get()
        {
            overlay.hud().set_preview(Some(image));
        }
    }

    /// Rebuilds the menu from the stream's qualities and the tracks.
    fn update_menu(&self) {
        let mut rows = Vec::new();
        let mut actions = Vec::new();
        let mut push = |label: String, checked: bool, action: MenuAction| {
            rows.push(MenuRow {
                label: label.into(),
                heading: matches!(action, MenuAction::Heading),
                checked,
            });
            actions.push(action);
        };
        let tracks = self.tracks.borrow();
        let stream = self.stream.borrow();
        let loaded = self.playback.get().loaded || !tracks.is_empty() || stream.is_some();
        if let Some(stream) = stream.as_ref()
            && !stream.info.qualities.is_empty()
        {
            push("QUALITY".into(), false, MenuAction::Heading);
            for (index, quality) in stream.info.qualities.iter().enumerate() {
                push(
                    quality.label.clone(),
                    index == stream.quality,
                    MenuAction::Quality(index),
                );
            }
        }
        let audio: Vec<&Track> = tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Audio)
            .collect();
        if loaded {
            push("AUDIO".into(), false, MenuAction::Heading);
            if audio.is_empty() {
                push("None".into(), false, MenuAction::Heading);
            } else {
                let off = !audio.iter().any(|track| track.selected);
                push("Off".into(), off, MenuAction::Track(TrackKind::Audio, None));
                for track in audio {
                    push(
                        track.label.clone(),
                        track.selected,
                        MenuAction::Track(TrackKind::Audio, Some(track.id)),
                    );
                }
            }
        }
        let subtitles: Vec<&Track> = tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Subtitle)
            .collect();
        // The stream's subtitles that haven't been added yet.
        let offered: Vec<(usize, String)> = stream
            .as_ref()
            .map(|stream| {
                stream
                    .info
                    .subtitles
                    .iter()
                    .enumerate()
                    .filter(|(_, subtitle)| {
                        !subtitles
                            .iter()
                            .any(|track| track.external.as_deref() == Some(&subtitle.url))
                    })
                    .map(|(index, subtitle)| (index, subtitle.name.clone()))
                    .collect()
            })
            .unwrap_or_default();
        if loaded {
            push("SUBTITLES".into(), false, MenuAction::Heading);
            let off = !subtitles.iter().any(|track| track.selected);
            push(
                "Off".into(),
                off,
                MenuAction::Track(TrackKind::Subtitle, None),
            );
            for track in subtitles {
                push(
                    track.label.clone(),
                    track.selected,
                    MenuAction::Track(TrackKind::Subtitle, Some(track.id)),
                );
            }
            for (index, name) in offered {
                push(name, false, MenuAction::StreamSubtitle(index));
            }
        }
        drop((tracks, stream));
        self.menu.replace(actions);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_menu(rows);
        }
    }

    fn pick_menu_row(&self, index: usize) {
        let Some(action) = self.menu.borrow().get(index).copied() else {
            return;
        };
        debug!(index, "menu row picked");
        match action {
            MenuAction::Heading => {}
            MenuAction::Quality(quality) => {
                let height = {
                    let mut stream = self.stream.borrow_mut();
                    let Some(stream) = stream.as_mut() else {
                        return;
                    };
                    if stream.quality == quality {
                        return;
                    }
                    stream.quality = quality;
                    stream.info.qualities.get(quality).and_then(|q| q.height)
                };
                if let Some(height) = height {
                    self.stream_height.set(Some(height));
                    if let Some(storage) = self.storage.get() {
                        storage.set_preference(STREAM_HEIGHT_KEY, height.to_string());
                    }
                }
                // Where it is now, unless nothing has played yet.
                self.load_stream(self.position.get());
            }
            MenuAction::Track(kind, id) => self.send(PlayerCommand::SetTrack(kind, id)),
            MenuAction::StreamSubtitle(index) => {
                let subtitle = self
                    .stream
                    .borrow()
                    .as_ref()
                    .and_then(|stream| stream.info.subtitles.get(index).cloned());
                if let Some(subtitle) = subtitle {
                    self.send(PlayerCommand::AddSubtitle {
                        url: subtitle.url,
                        title: subtitle.name,
                        language: subtitle.language,
                    });
                }
            }
        }
    }

    fn toggle_history(self: &Rc<Self>) {
        let Some(overlay) = self.overlay.get() else {
            return;
        };
        if overlay.hud().is_history_open() {
            self.history_thumb_timer.stop();
            self.history_hover_timer.stop();
            overlay.hud().set_history_open(false);
        } else {
            self.refresh_history();
            overlay.hud().set_history_open(true);
            overlay.hud().wake();
        }
    }

    fn refresh_history(self: &Rc<Self>) {
        self.history_thumb_timer.stop();
        let entries = self
            .storage
            .get()
            .map(|storage| storage.recent_history(50))
            .unwrap_or_default();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let thumb_cache = self.history_thumbs.borrow();
        let mut pending: Vec<(usize, String)> = Vec::new();
        let items: Vec<HistoryItem> = entries
            .iter()
            .enumerate()
            .map(|(idx, entry)| {
                let thumb = thumb_cache.get(&entry.path).cloned();
                if thumb.is_none()
                    && storage::history_thumb_path(&entry.path).is_some_and(|p| p.is_file())
                {
                    pending.push((idx, entry.path.clone()));
                }
                format_history_item(entry, now, thumb)
            })
            .collect();
        drop(thumb_cache);
        self.history.replace(entries);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_history(items);
        }
        if !pending.is_empty() {
            let weak = Rc::downgrade(self);
            let queue = RefCell::new(pending);
            self.history_thumb_timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(16),
                move || {
                    let Some(app) = weak.upgrade() else {
                        return;
                    };
                    let next = {
                        let mut q = queue.borrow_mut();
                        if q.is_empty() { None } else { Some(q.remove(0)) }
                    };
                    let Some((idx, path)) = next else {
                        app.history_thumb_timer.stop();
                        return;
                    };
                    if let Some(file) = storage::history_thumb_path(&path)
                        && file.is_file()
                    {
                        match slint::Image::load_from_path(&file) {
                            Ok(image) => {
                                app.history_thumbs.borrow_mut().insert(path, image.clone());
                                if let (Some(entry), Some(overlay)) =
                                    (app.history.borrow().get(idx), app.overlay.get())
                                {
                                    overlay.hud().update_history_item(
                                        idx,
                                        format_history_item(entry, now, Some(image)),
                                    );
                                }
                            }
                            Err(_) => {
                                let _ = std::fs::remove_file(&file);
                            }
                        }
                    }
                },
            );
        }
    }

    fn hover_history(self: &Rc<Self>, index: usize) {
        let Some(path) = self
            .history
            .borrow()
            .get(index)
            .map(|entry| entry.path.clone())
        else {
            return;
        };
        if stream::Site::from_url(&path) != stream::Site::YouTube
            || stream::cache_get(&path).is_some()
        {
            return;
        }
        let weak = Rc::downgrade(self);
        self.history_hover_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(350),
            move || {
                let Some(app) = weak.upgrade() else {
                    return;
                };
                if let Some(resolver) = app.resolver.borrow().as_ref() {
                    resolver.prefetch(path.clone());
                }
            },
        );
    }

    fn pick_history(&self, index: usize) {
        self.history_hover_timer.stop();
        let path = self
            .history
            .borrow()
            .get(index)
            .map(|entry| entry.path.clone());
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_history_open(false);
        }
        if let Some(path) = path {
            self.open(path);
        }
    }

    fn remove_history(self: &Rc<Self>, index: usize) {
        let path = self
            .history
            .borrow()
            .get(index)
            .map(|entry| entry.path.clone());
        if let (Some(path), Some(storage)) = (path, self.storage.get()) {
            storage.remove_history(&path);
            self.history_thumbs.borrow_mut().remove(&path);
            if let Some(thumb) = storage::history_thumb_path(&path) {
                let _ = std::fs::remove_file(thumb);
            }
            self.refresh_history();
        }
    }

    fn update_awake(&self, playback: Playback) {
        self.playback.set(playback);
        let awake = playback.awake();
        if self.awake.replace(Some(awake)) != Some(awake) {
            info!("staying awake for playback: {awake:?}");
            win32::keep_awake(awake);
        }
    }
}

fn format_history_item(
    entry: &HistoryEntry,
    now_unix: i64,
    thumbnail: Option<slint::Image>,
) -> HistoryItem {
    let site = stream::Site::from_url(&entry.path);
    let title = entry
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            if site == stream::Site::None {
                Path::new(&entry.path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&entry.path)
                    .to_owned()
            } else {
                entry.path.clone()
            }
        });
    let source = if site == stream::Site::None {
        "Local".to_owned()
    } else {
        site.name(&entry.path)
    };
    let ago = format_relative_time(now_unix.saturating_sub(entry.last_played));
    let subtitle = format!("{source} · {ago}");
    let (time_text, progress) = match (entry.position, entry.duration.filter(|d| *d > 0.0)) {
        (Some(pos), Some(dur)) => (
            format!(
                "{} / {}",
                ui::hud::format_time(pos as f32),
                ui::hud::format_time(dur as f32)
            ),
            (pos / dur).clamp(0.0, 1.0) as f32,
        ),
        (Some(pos), None) => (ui::hud::format_time(pos as f32), 0.0),
        (None, Some(dur)) => (ui::hud::format_time(dur as f32), 0.0),
        (None, None) => (String::new(), 0.0),
    };
    let has_thumbnail = thumbnail.is_some();
    HistoryItem {
        title: title.into(),
        subtitle: subtitle.into(),
        time_text: time_text.into(),
        progress,
        site_id: site.id(),
        thumbnail: thumbnail.unwrap_or_default(),
        has_thumbnail,
    }
}

/// Downloads a stream's cover thumbnail in the background via the pooled HTTP client.
fn download_history_thumbnail(page_url: String, thumb_url: String) {
    let Some(dest) = storage::history_thumb_path(&page_url) else {
        return;
    };
    if dest.exists() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("history-thumb".into())
        .spawn(move || {
            if let Some(dir) = dest.parent()
                && std::fs::create_dir_all(dir).is_err()
            {
                return;
            }
            let Ok(bytes) = stream::http::get_bytes(&thumb_url, &[]) else {
                return;
            };
            let valid_image = bytes.starts_with(&[0xFF, 0xD8])
                || bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]);
            if !valid_image {
                return;
            }
            let tmp = dest.with_extension("tmp");
            if std::fs::write(&tmp, &bytes).is_ok() {
                if std::fs::rename(&tmp, &dest).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
        });
}

fn format_relative_time(elapsed_secs: i64) -> String {
    let secs = elapsed_secs.max(0);
    if secs < 60 {
        "Just now".into()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else if secs < 172_800 {
        "Yesterday".into()
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

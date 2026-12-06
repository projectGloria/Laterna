mod core;
mod platform;
mod plugins;
mod ui;

use std::cell::{Cell, OnceCell, RefCell};
use std::error::Error;
use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;

use libloading::os::windows::Library;
use tracing::level_filters::LevelFilter;
use tracing::{debug, error, info, trace, warn};
use windows::Win32::Foundation::{HWND, RECT};

use crate::core::ffi::{self, MpvApi};
use crate::core::mpv::{PlayerClient, PlayerCommand, PlayerEvent};
use crate::core::storage::{self, Storage};
use crate::platform::win32::{self, Awake, HostEvent, HostWindow, Layout};
use crate::plugins::{PluginButton, PluginEvent, PluginHost, Request};
use crate::ui::overlay::Overlay;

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

fn load_mpv() -> Option<(Library, MpvApi)> {
    let path = match std::env::current_exe() {
        Ok(exe) => exe.with_file_name("libmpv-2.dll"),
        Err(err) => {
            error!(%err, "could not determine the executable's directory");
            return None;
        }
    };
    let library = match ffi::load_library(&path) {
        Ok(library) => library,
        Err(err) => {
            error!("could not load {}: {}", path.display(), describe(&err));
            return None;
        }
    };
    let api = match MpvApi::resolve(&library) {
        Ok(api) => api,
        Err(err) => {
            error!("{} is not usable: {}", path.display(), describe(&err));
            return None;
        }
    };
    // SAFETY: this function has no preconditions, and `library` is loaded.
    let version = unsafe { (api.client_api_version)() };
    let (major, minor) = (version >> 16, version & 0xffff);
    let header = format!("{}.{}", ffi::MPV_MAJOR_VERSION, ffi::MPV_MINOR_VERSION);
    if major != ffi::MPV_MAJOR_VERSION {
        error!("libmpv client API mismatch: DLL {major}.{minor}, header {header}");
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
            return ExitCode::FAILURE;
        }
    };
    let layout = load_layout(&storage);
    let app = Rc::new(App::default());
    app.storage.get_or_init(|| storage.clone());
    let handler = {
        let app = Rc::clone(&app);
        Box::new(move |host, event| app.handle(host, event))
    };
    let window = match HostWindow::create(handler) {
        Ok(window) => window,
        Err(err) => {
            error!(%err, "could not create the window");
            return ExitCode::FAILURE;
        }
    };
    let send = {
        // Weak, because the app owns the overlay.
        let app = Rc::downgrade(&app);
        Box::new(move |command| {
            if let Some(app) = app.upgrade() {
                app.send(command);
            }
        })
    };
    let click = {
        let app = Rc::downgrade(&app);
        Box::new(move |index| {
            if let Some(app) = app.upgrade() {
                app.click_plugin_button(index);
            }
        })
    };
    let overlay = match Overlay::create(window.hwnd(), send, click) {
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
    if let Some(path) = file_argument() {
        player.send(PlayerCommand::LoadFile(path));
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

/// The file given on the command line, as an absolute UTF-8 path.
fn file_argument() -> Option<String> {
    let mut args = std::env::args_os().skip(1);
    let file = args.next()?;
    let ignored = args.count();
    if ignored > 0 {
        warn!("opening the first file, ignoring {ignored} more argument(s)");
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
    fn handle(&self, host: HWND, event: HostEvent) {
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
            HostEvent::OpenFile(path) => self.send(PlayerCommand::LoadFile(path)),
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
                    if !loaded {
                        if let Some(overlay) = self.overlay.get() {
                            overlay.hud().hide_resumed();
                        }
                        self.forward(PluginEvent::End);
                    }
                }
                PlayerEvent::Path(path) => self.forward(PluginEvent::Load(path)),
                PlayerEvent::VideoAspect(aspect) => {
                    debug!(?aspect);
                    playback.video = aspect.is_some();
                    win32::set_video_aspect(host, aspect);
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
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_duration(duration);
                    }
                    self.forward(PluginEvent::Duration(duration));
                }
                PlayerEvent::TimePos(position) => {
                    trace!(?position);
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
            }
        }
        if !self.closing.get() {
            self.update_awake(playback);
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

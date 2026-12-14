#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod auth;
mod config;
mod core;
mod platform;
mod plugins;
mod points;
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

use crate::auth::{AuthController, AuthEvent, Platform};
use crate::core::ffi::{self, MpvApi};
use crate::core::mpv::{PlayerClient, PlayerCommand, PlayerEvent, StreamLoad, Track, TrackKind};
use crate::core::storage::{self, HistoryEntry, Storage};
use crate::core::thumbs::{Source, Thumbnailer};
use crate::platform::win32::{self, Awake, Clipboard, HostEvent, HostWindow, Layout};
use crate::plugins::{PluginButton, PluginEvent, PluginHost, Request};
use crate::points::{PointsEvent, PointsWatcher, WatchHealth};
use crate::stream::info::{QualityKind, StreamInfo};
use crate::stream::{ResolveError, Resolver};
use crate::ui::{AccountRow, HistoryItem, MenuRow, SessionPointsItem, UserBadgeItem, WatchChannelRow};
use crate::ui::overlay::{Callbacks, Overlay};

fn main() -> ExitCode {
    let settings = config::get();
    let level = config::environment("LATERNA_LOG")
        .and_then(|level| level.into_string().ok())
        .and_then(|level| level.parse().ok())
        .unwrap_or(LevelFilter::INFO);
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    for warning in &settings.warnings {
        warn!("{warning}");
    }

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
    auth::global().load_all();
    let layout = load_layout(&storage);
    let app = Rc::new(App::default());
    app.storage.get_or_init(|| storage.clone());
    if let Some(json) = storage.preference(YOUTUBE_CHANNELS_KEY) {
        *app.saved_channels.borrow_mut() = serde_json::from_str(&json).unwrap_or_else(|_| {
            serde_json::from_str::<Vec<String>>(&json)
                .unwrap_or_default()
                .into_iter()
                .map(|reference| SavedChannel { reference, id: None, title: None })
                .collect()
        });
    }
    app.stream_height.set(
        config::startup_preference(&storage, STREAM_HEIGHT_KEY)
            .and_then(|text| text.parse().ok()),
    );
    let auto_claim = config::startup_preference(&storage, AUTO_CLAIM_POINTS_KEY)
        .is_none_or(|val| val != "0");
    app.auto_claim_points.set(auto_claim);
    let buffer_fwd = config::startup_preference(&storage, core::mpv::BUFFER_FORWARD_KEY)
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(core::mpv::DEFAULT_BUFFER_FORWARD_SECS)
        .clamp(5, 300);
    let buffer_bwd = config::startup_preference(&storage, core::mpv::BUFFER_BACKWARD_KEY)
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(core::mpv::DEFAULT_BUFFER_BACKWARD_SECS)
        .clamp(0, 300);
    app.buffer_forward_secs.set(buffer_fwd);
    app.buffer_backward_secs.set(buffer_bwd);
    app.badges_minimal.set(
        config::startup_preference(&storage, BADGE_STYLE_KEY)
            .as_deref()
            == Some("minimal"),
    );
    app.intro_enabled.set(
        config::startup_preference(&storage, ENABLE_INTRO_KEY)
            .is_none_or(|val| val != "0"),
    );
    *app.twitch_watch_order.borrow_mut() = config::startup_preference(&storage, TWITCH_WATCH_ORDER_KEY)
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default();
    *app.kick_watch_order.borrow_mut() = config::startup_preference(&storage, KICK_WATCH_ORDER_KEY)
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default();
    let handler = {
        let app = Rc::clone(&app);
        Box::new(move |host, event| app.handle(host, event))
    };
    let window = match HostWindow::create(handler) {
        Ok(window) => window,
        Err(err) => {
            error!(%err, "could not create the window");
            show_startup_error(&format!("Could not create the window:\n{err}"));
            storage.close();
            storage_thread.join();
            return ExitCode::FAILURE;
        }
    };
    app.host_hwnd.set(Some(window.hwnd().0 as isize));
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
                    app.toggle_history(false);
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
        history_edit: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.open_edit_history(index);
                }
            })
        },
        history_move_personal: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.move_history_to_personal(index);
                }
            })
        },
        history_toggle_private_mode: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.toggle_private_mode();
                }
            })
        },
        history_clear_cache: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.clear_history_cache(index);
                }
            })
        },
        history_clear_all_cache: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.clear_all_cache();
                }
            })
        },
        history_close: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.close_modals();
                }
            })
        },
        search_pick: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.pick_search(index);
                }
            })
        },
        search_close: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.close_modals();
                }
            })
        },
        channel_pick: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.pick_channel_video(index);
                }
            })
        },
        channel_hover: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.hover_channel_video(index);
                }
            })
        },
        channel_close: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.close_modals();
                }
            })
        },
        saved_channel_add: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.add_saved_channel();
                }
            })
        },
        saved_channel_remove: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.remove_saved_channel(index);
                }
            })
        },
        saved_channel_pick: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.pick_saved_channel(index);
                }
            })
        },
        save_video_channel: {
            let app = weak.clone();
            Box::new(move |index, from_search| {
                if let Some(app) = app.upgrade() {
                    app.save_video_channel(index, from_search);
                }
            })
        },
        password_close: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.close_modals();
                }
            })
        },
        edit_pick_thumb: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.edit_pick_thumb();
                }
            })
        },
        edit_reset_thumb: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.edit_reset_thumb();
                }
            })
        },
        edit_save: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.edit_save();
                }
            })
        },
        edit_cancel: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.edit_cancel();
                }
            })
        },
        accounts_toggle: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.toggle_accounts();
                }
            })
        },
        account_action: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.account_action(index);
                }
            })
        },
        account_pin: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.toggle_account_pin(index);
                }
            })
        },
        toggle_auto_claim: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.toggle_auto_claim();
                }
            })
        },
        accounts_close: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.close_modals();
                }
            })
        },
        options_close: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.close_modals();
                }
            })
        },
        options_buffer_forward: {
            let app = weak.clone();
            Box::new(move |delta| {
                if let Some(app) = app.upgrade() {
                    app.adjust_buffer_forward(delta);
                }
            })
        },
        options_buffer_backward: {
            let app = weak.clone();
            Box::new(move |delta| {
                if let Some(app) = app.upgrade() {
                    app.adjust_buffer_backward(delta);
                }
            })
        },
        options_toggle_minimal_badges: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.toggle_minimal_badges();
                }
            })
        },
        options_toggle_intro: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.toggle_enable_intro();
                }
            })
        },
        options_focus_input: {
            let app = weak.clone();
            Box::new(move |target| {
                if let Some(app) = app.upgrade() {
                    app.focus_options_input(target);
                }
            })
        },
        options_add_channel: {
            let app = weak.clone();
            Box::new(move |site| {
                if let Some(app) = app.upgrade() {
                    app.add_watch_channel(site);
                }
            })
        },
        options_reorder_channel: {
            let app = weak.clone();
            Box::new(move |site, from, to| {
                if let Some(app) = app.upgrade() {
                    app.reorder_watch_channel(site, from, to);
                }
            })
        },
        options_remove_channel: {
            let app = weak.clone();
            Box::new(move |site, index| {
                if let Some(app) = app.upgrade() {
                    app.remove_watch_channel(site, index);
                }
            })
        },
        options_toggle_history: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.toggle_options_history();
                }
            })
        },
        options_add_from_history: {
            let app = weak.clone();
            Box::new(move |site_id, channel| {
                if let Some(app) = app.upgrade() {
                    app.add_channel_from_history(site_id, channel);
                }
            })
        },
    };
    let overlay = match Overlay::create(window.hwnd(), callbacks) {
        Ok(overlay) => overlay,
        Err(err) => {
            error!(%err, "could not set up the overlay");
            show_startup_error(&format!("Could not set up the overlay:\n{err}"));
            storage.close();
            storage_thread.join();
            return ExitCode::FAILURE;
        }
    };
    app.overlay.get_or_init(|| overlay);
    app.auth.replace(Some(AuthController::new(window.notifier())));
    app.refresh_accounts_hud();
    if let Some(overlay) = app.overlay.get() {
        overlay.hud().set_auto_claim_points(auto_claim);
        overlay.hud().set_badges_minimal(app.badges_minimal.get());
        overlay.hud().set_enable_intro(app.intro_enabled.get());
        overlay.hud().set_options_buffer(
            app.buffer_forward_secs.get(),
            app.buffer_backward_secs.get(),
        );
    }
    app.refresh_options_lists();
    for platform in Platform::ALL {
        if auth::global().is_signed_in(platform) {
            app.request_user_profile(platform);
        }
    }
    {
        let app_auto = Rc::downgrade(&app);
        app.auto_watch_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_secs(15),
            move || {
                if let Some(app) = app_auto.upgrade() {
                    app.start_background_auto_watch();
                }
            },
        );
    }
    {
        let app_tick = Rc::downgrade(&app);
        app.watch_tick_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(30),
            move || {
                if let Some(app) = app_tick.upgrade()
                    && !app.watch_states.borrow().is_empty()
                {
                    app.flush_watch_time();
                    app.update_user_badges();
                    if matches!(*app.modal.borrow(), ActiveModal::Accounts) {
                        app.refresh_session_points_hud();
                    } else if matches!(*app.modal.borrow(), ActiveModal::Options) {
                        app.refresh_options_lists();
                    }
                }
            },
        );
    }
    let player =
        match PlayerClient::spawn(api, window.video_id(), window.notifier(), storage.clone()) {
            Ok(player) => app.player.get_or_init(|| player),
            Err(err) => {
                error!(%err, "could not start the mpv thread");
                show_startup_error(&format!("Could not start the video player:\n{err}"));
                storage.close();
                storage_thread.join();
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
    match PointsWatcher::spawn(window.notifier(), auto_claim) {
        Ok(points) => {
            app.points.replace(Some(points));
        }
        Err(err) => error!(%err, "could not start the points watcher thread"),
    }
    if let Some(target) = file_argument() {
        app.open(target);
    } else if app.intro_enabled.get() {
        app.start_intro();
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
    if let Some(mut points) = app.points.take() {
        points.stop();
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
const PERSONAL_PW_KEY: &str = "personal_pw_hash";
const AUTO_CLAIM_POINTS_KEY: &str = "auto_claim_points";
const LAST_TWITCH_CHANNEL_KEY: &str = "last_twitch_channel";
const LAST_KICK_CHANNEL_KEY: &str = "last_kick_channel";
const TWITCH_WATCH_ORDER_KEY: &str = "twitch_watch_order";
const KICK_WATCH_ORDER_KEY: &str = "kick_watch_order";
const BADGE_STYLE_KEY: &str = "badge_style";
const ENABLE_INTRO_KEY: &str = "enable_intro";
const YOUTUBE_CHANNELS_KEY: &str = "youtube_channels";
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
    auth: RefCell<Option<AuthController>>,
    points: RefCell<Option<PointsWatcher>>,
    auto_claim_points: Cell<bool>,
    session_earned: RefCell<HashMap<(Platform, String), u32>>,
    user_avatars: RefCell<HashMap<Platform, slint::Image>>,
    user_avatar_requested: RefCell<std::collections::HashSet<Platform>>,
    watch_states: RefCell<HashMap<Platform, WatchTrackState>>,
    watch_tick_timer: slint::Timer,
    auto_watch_timer: slint::Timer,
    buffer_forward_secs: Cell<u32>,
    buffer_backward_secs: Cell<u32>,
    badges_minimal: Cell<bool>,
    intro_enabled: Cell<bool>,
    intro_active: Cell<bool>,
    twitch_watch_order: RefCell<Vec<String>>,
    kick_watch_order: RefCell<Vec<String>>,
    options_input_target: Cell<i32>,
    options_twitch_input: RefCell<String>,
    options_kick_input: RefCell<String>,
    options_history_view: Cell<bool>,
    channel_avatars: RefCell<HashMap<String, slint::Image>>,
    channel_avatar_requested: RefCell<std::collections::HashSet<String>>,
    /// The stream that is playing or being loaded.
    stream: RefCell<Option<Stream>>,
    /// Preferred stream height, cached in memory to avoid a storage round-trip per switch.
    stream_height: Cell<Option<u32>>,
    /// Whether the current link already fell back from Innertube to yt-dlp after a playback error.
    stream_fallback_tried: Cell<bool>,
    /// Position (in seconds) to resume at after an automatic mid-playback stream recovery.
    stream_recover_start: Cell<Option<f64>>,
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
    /// Host window handle for switching Win32 keyboard input modes and opening file dialogs.
    host_hwnd: Cell<Option<isize>>,
    /// Currently open modal overlay (at most one at a time).
    modal: RefCell<ActiveModal>,
    /// Whether Personal History private recording mode is active.
    private_mode: Cell<bool>,
    /// Keyboard-selected row in History / Personal History.
    history_selected: Cell<usize>,
    /// Smart Search (`Ctrl+F`) state.
    search_query: RefCell<String>,
    search_results: RefCell<Vec<HistoryEntry>>,
    search_selected: Cell<usize>,
    /// Channel Latest Videos (`Ctrl+G`) state.
    channel_videos: RefCell<Vec<stream::youtube::ChannelVideo>>,
    channel_thumbs: RefCell<HashMap<String, slint::Image>>,
    channel_thumb_timer: slint::Timer,
    channel_selected: Cell<usize>,
    channel_request: Cell<u64>,
    saved_channels: RefCell<Vec<SavedChannel>>,
    /// True for lookups refreshing an existing entry, false for new additions.
    saved_channel_lookups: RefCell<HashMap<String, bool>>,
    saved_channel_input: RefCell<String>,
    saved_channel_selected: Cell<usize>,
    /// When the current link started opening, for `LATERNA_PERF` timing.
    open_started: Cell<Option<Instant>>,
    position: Cell<Option<f64>>,
    duration: Cell<Option<f64>>,
    speed: Cell<Option<f64>>,
    preview: RefCell<Preview>,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct SavedChannel {
    reference: String,
    id: Option<String>,
    title: Option<String>,
}

struct WatchTrackState {
    channel: String,
    balance: Option<u32>,
    initial_balance: Option<u32>,
    earned: u32,
    persisted_earned: u32,
    persisted_watch_secs: u64,
    health: Option<WatchHealth>,
    pinned: bool,
    started_at: Instant,
}

#[derive(Default)]
enum ActiveModal {
    #[default]
    None,
    History {
        personal: bool,
    },
    Search,
    ChannelVideos,
    SavedChannels,
    Password(PasswordState),
    EditItem(EditState),
    Accounts,
    Options,
}

enum PasswordMode {
    SetupFirst,
    SetupConfirm(String),
    Unlock,
}

struct PasswordState {
    mode: PasswordMode,
    input: String,
}

struct EditState {
    path: String,
    personal: bool,
    title: String,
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
            HostEvent::TogglePause => {
                if !self.intro_active.get() {
                    self.send(PlayerCommand::TogglePause);
                }
            }
            HostEvent::SeekRelative(seconds) => {
                if !self.intro_active.get() {
                    self.send(PlayerCommand::SeekRelative(seconds));
                }
            }
            HostEvent::SeekPercent(percent) => {
                if !self.intro_active.get() {
                    self.seek_percent(percent);
                }
            }
            HostEvent::OpenFile(path) => self.open_file(path),
            HostEvent::ImagePicked(path) => self.apply_picked_thumb(path),
            HostEvent::Paste => self.paste(host),
            HostEvent::ToggleHistory => self.toggle_history(false),
            HostEvent::ToggleSearch => self.toggle_search(),
            HostEvent::ToggleChannelVideos => self.toggle_channel_videos(),
            HostEvent::ToggleYouTubeChannels => self.toggle_saved_channels(),
            HostEvent::TogglePersonalHistory => self.toggle_personal_history(),
            HostEvent::ToggleAccounts => self.toggle_accounts(),
            HostEvent::ToggleOptions => self.toggle_options(),
            HostEvent::AuthOutcome => self.drain_auth_events(),
            HostEvent::PointsOutcome => self.drain_points_events(),
            HostEvent::NavMove(delta) => self.nav_move(delta),
            HostEvent::NavConfirm => self.nav_confirm(),
            HostEvent::TextChar(ch) => self.text_char(ch),
            HostEvent::TextBackspace => self.text_backspace(),
            HostEvent::ClosePopups => self.close_modals(),
            HostEvent::StreamOutcome => {
                self.drain_resolved();
                self.drain_channel_videos();
                self.drain_channel_owner();
            }
            HostEvent::Thumbnail => self.drain_thumbnails(),
            HostEvent::AdjustVolume(change) => {
                self.send(PlayerCommand::AdjustVolume(change));
                self.wake_hud();
            }
            HostEvent::ToggleMute => {
                self.send(PlayerCommand::ToggleMute);
                self.wake_hud();
            }
            HostEvent::SetSpeed(speed) => {
                if !self.intro_active.get() {
                    self.send(PlayerCommand::SetSpeed(speed));
                    self.wake_hud();
                }
            }
            HostEvent::AdjustSubtitleDelay(change) => {
                if self.playback.get().loaded && !self.intro_active.get() {
                    self.send(PlayerCommand::AdjustSubtitleDelay(change));
                }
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
        self.flush_watch_time();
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

    /// Seeks to `percent` (0–100) of the current media duration, if known.
    fn seek_percent(&self, percent: u8) {
        let Some(target) = self
            .duration
            .get()
            .and_then(|d| percent_to_seconds(d, percent))
        else {
            return;
        };
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_position(Some(target));
            overlay.hud().wake();
        }
        self.send(PlayerCommand::SeekAbsolute(target));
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
                            self.stream_fallback_tried.set(false);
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
                            self.start_owner_fetch();
                            self.update_points_watcher();
                            self.update_user_badges();
                        } else {
                            overlay.hud().hide_resumed();
                            overlay.hud().set_site(stream::Site::None);
                            overlay.hud().clear_owner();
                            self.flush_watch_time();
                            self.watch_states.borrow_mut().retain(|_, st| st.pinned);
                            self.update_user_badges();
                            if let Some(points) = self.points.borrow().as_ref() {
                                points.stop_unpinned();
                            }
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
                    let prev_paused = playback.paused;
                    playback.paused = paused.unwrap_or(false);
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_paused(paused.unwrap_or(false));
                        if let Some(paused) = paused
                            && playback.loaded
                            && paused != prev_paused
                        {
                            overlay.hud().show_play_pause_indicator(paused);
                        }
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
                PlayerEvent::SubtitleDelay(delay) => {
                    // Normalize floating-point residue when opposite adjustments cancel out.
                    let delay = if delay.abs() < 0.05 { 0.0 } else { delay };
                    self.toast(
                        &format!("Subtitle delay {delay:+.1}s"),
                        Duration::from_secs(2),
                    );
                }
                PlayerEvent::Speed(speed) => {
                    debug!(?speed);
                    let prev_speed = self.speed.get();
                    if let Some(speed) = speed {
                        self.speed.set(Some(speed));
                        if let Some(overlay) = self.overlay.get() {
                            overlay.hud().set_speed(speed);
                            if playback.loaded
                                && let Some(prev) = prev_speed
                                && (speed - prev).abs() > 0.005
                            {
                                overlay.hud().show_speed_indicator(speed, prev);
                            }
                        }
                    } else if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_speed(1.0);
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
                PlayerEvent::CacheRanges(ranges) => {
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_cache_ranges(&ranges);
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
                        let recover = self.pending_link.borrow().is_none().then(|| {
                            self.stream
                                .borrow()
                                .as_ref()
                                .map(|s| (s.info.page_url.clone(), s.info.source, s.info.is_live))
                        }).flatten();
                        if let Some((page_url, source, is_live)) = recover
                            && !self.stream_fallback_tried.replace(true)
                        {
                            stream::cache_invalidate(&page_url);
                            let sent = self.resolver.borrow().as_ref().is_some_and(|resolver| {
                                if source != "yt-dlp" {
                                    resolver.resolve_ytdlp(page_url.clone()).is_some()
                                } else {
                                    resolver.resolve(page_url.clone()).is_some()
                                }
                            });
                            if sent {
                                warn!(%page_url, %reason, "stream failed mid-playback, re-resolving");
                                self.stream_recover_start.set(
                                    self.position.get().filter(|&p| !is_live && p > 0.0),
                                );
                                self.pending_link.replace(Some(PendingLink::Resolving {
                                    site: stream::Site::from_url(&page_url),
                                    url: page_url,
                                }));
                                self.toast("Stream interrupted — reconnecting…", Duration::from_secs(3));
                                continue;
                            }
                        }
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
        let subtitle = Path::new(&path);
        if subtitle
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("srt"))
        {
            if self.playback.get().loaded && !self.intro_active.get() {
                let title = subtitle
                    .file_name()
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
                self.send(PlayerCommand::AddSubtitle {
                    url: path,
                    title,
                    language: String::new(),
                });
            } else {
                self.toast("Open a video before adding subtitles", ERROR_TOAST);
            }
            return;
        }
        if let Some(resolver) = self.resolver.borrow().as_ref() {
            resolver.cancel();
        }
        self.pending_link.take();
        self.stream.borrow_mut().take();
        self.stream_fallback_tried.set(false);
        self.stream_recover_start.set(None);
        self.intro_active.set(false);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_intro_mode(false);
            overlay.hud().hide_loading();
            overlay.hud().clear_owner();
        }
        self.send(PlayerCommand::LoadFile(path));
    }

    fn open_link(&self, url: String) {
        self.stream_fallback_tried.set(false);
        self.stream_recover_start.set(None);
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
            self.intro_active.set(false);
            if let Some(overlay) = self.overlay.get() {
                overlay.hud().set_intro_mode(false);
            }
            // Without the net thread, mpv may still manage a direct link.
            self.send(PlayerCommand::LoadFile(url));
        }
    }

    fn paste(&self, host: HWND) {
        if let Some(Clipboard::Text(text)) = win32::clipboard(host) {
            if self.paste_into_modal(&text) {
                return;
            }
            debug!(length = text.len(), "pasted text");
            self.open(text);
            return;
        }
        if let Some(Clipboard::File(path)) = win32::clipboard(host) {
            self.open(path);
        } else {
            self.toast("Nothing to paste", ERROR_TOAST);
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
                    self.intro_active.set(false);
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_intro_mode(false);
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
        let start = self.stream_recover_start.take();
        self.load_stream(start);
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
            let yt_video_id = (!info.is_live)
                .then(|| stream::youtube::extract_video_id(&info.page_url))
                .flatten();
            let mut is_hls_vod = false;
            let mut audio_only = false;
            let (video_url, audio_url) = if let Some(master) = info.hls_master_url.as_deref() {
                if chosen.kind == QualityKind::AudioOnly {
                    audio_only = true;
                    is_hls_vod = !info.is_live;
                    (
                        stream::proxy::local_hls(master, 360, None, yt_video_id.as_deref()),
                        None,
                    )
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
                    (
                        stream::proxy::local_hls(
                            master,
                            max_height,
                            None,
                            yt_video_id.as_deref(),
                        ),
                        None,
                    )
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
                channel: info.channel.clone(),
                channel_id: info.channel_id.clone(),
                user_agent: info.user_agent.clone(),
                referer: info.referer.clone(),
                start,
                live: info.is_live,
                is_hls_vod,
                audio_only,
                is_personal: self.private_mode.get(),
                initial_cache_ranges: yt_video_id
                    .as_deref()
                    .map(stream::disk_cache::load_time_ranges)
                    .unwrap_or_default(),
            }
        };
        self.intro_active.set(false);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_intro_mode(false);
            overlay.hud().clear_owner();
        }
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
        if !stream::is_link(path) {
            self.flush_watch_time();
            self.watch_states.borrow_mut().retain(|_, st| st.pinned);
            if let Some(points) = self.points.borrow().as_ref() {
                points.stop_unpinned();
            }
        }
        self.update_user_badges();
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

    fn set_input_mode(&self, mode: win32::InputMode) {
        if let Some(raw) = self.host_hwnd.get() {
            win32::set_input_mode(HWND(raw as *mut std::ffi::c_void), mode);
        }
    }

    fn close_modals(&self) {
        self.history_thumb_timer.stop();
        self.history_hover_timer.stop();
        self.channel_thumb_timer.stop();
        self.channel_request.set(0);
        *self.modal.borrow_mut() = ActiveModal::None;
        self.options_input_target.set(0);
        self.set_input_mode(win32::InputMode::Normal);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_options_inputs(
                0,
                &self.options_twitch_input.borrow(),
                &self.options_kick_input.borrow(),
            );
            overlay.hud().close_popups();
        }
    }

    fn toggle_history(self: &Rc<Self>, personal: bool) {
        let already_same = matches!(
            *self.modal.borrow(),
            ActiveModal::History { personal: p } if p == personal
        );
        if already_same {
            self.close_modals();
            return;
        }
        self.close_modals();
        *self.modal.borrow_mut() = ActiveModal::History { personal };
        self.set_input_mode(win32::InputMode::PopupNav);
        self.history_selected.set(0);
        self.refresh_history(personal);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_history_selected(0);
            overlay
                .hud()
                .set_history_open(true, personal, self.private_mode.get());
            overlay.hud().wake();
        }
    }

    fn toggle_personal_history(self: &Rc<Self>) {
        if matches!(*self.modal.borrow(), ActiveModal::History { personal: true }) {
            self.close_modals();
            return;
        }
        if matches!(*self.modal.borrow(), ActiveModal::Password(_)) {
            self.close_modals();
            return;
        }
        self.close_modals();
        let has_pw = self
            .storage
            .get()
            .and_then(|s| s.preference(PERSONAL_PW_KEY))
            .is_some();
        let mode = if has_pw {
            PasswordMode::Unlock
        } else {
            PasswordMode::SetupFirst
        };
        let title = if has_pw {
            "PERSONAL HISTORY"
        } else {
            "CREATE PASSWORD"
        };
        *self.modal.borrow_mut() = ActiveModal::Password(PasswordState {
            mode,
            input: String::new(),
        });
        self.set_input_mode(win32::InputMode::TextInput);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_password_prompt(true, title, "", "");
        }
    }

    fn toggle_search(&self) {
        if matches!(*self.modal.borrow(), ActiveModal::Search) {
            self.close_modals();
            return;
        }
        self.close_modals();
        *self.modal.borrow_mut() = ActiveModal::Search;
        self.set_input_mode(win32::InputMode::TextInput);
        self.search_query.borrow_mut().clear();
        self.search_selected.set(0);
        self.refresh_search();
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_search_query("");
            overlay.hud().set_search_selected(0);
            overlay.hud().set_search_open(true);
        }
    }

    fn refresh_search(&self) {
        let query = self.search_query.borrow().clone();
        let all = self
            .storage
            .get()
            .map(|s| s.all_history(self.private_mode.get()))
            .unwrap_or_default();
        let ranked = core::search::rank_history(&all, &query, 40);
        let now = unix_now();
        let mut thumb_cache = self.history_thumbs.borrow_mut();
        let items: Vec<HistoryItem> = ranked
            .iter()
            .map(|entry| {
                let thumb = thumb_cache.get(&entry.path).cloned().or_else(|| {
                    storage::history_thumb_path(&entry.path)
                        .filter(|p| p.is_file())
                        .and_then(|p| slint::Image::load_from_path(&p).ok())
                        .inspect(|img| {
                            if thumb_cache.len() >= 200 {
                                thumb_cache.clear();
                            }
                            thumb_cache.insert(entry.path.clone(), img.clone());
                        })
                });
                format_history_item_with_cache(entry, now, thumb, false)
            })
            .collect();
        drop(thumb_cache);
        let count = items.len();
        *self.search_results.borrow_mut() = ranked;
        let sel = if count == 0 {
            0
        } else {
            self.search_selected.get().min(count - 1)
        };
        self.search_selected.set(sel);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_search_items(items);
            overlay.hud().set_search_selected(sel);
        }
    }

    fn toggle_channel_videos(self: &Rc<Self>) {
        if matches!(*self.modal.borrow(), ActiveModal::ChannelVideos) {
            self.close_modals();
            return;
        }
        let channel_id = self
            .stream
            .borrow()
            .as_ref()
            .and_then(|s| s.info.channel_id.clone())
            .or_else(|| {
                let page_url = self
                    .stream
                    .borrow()
                    .as_ref()
                    .map(|s| s.info.page_url.clone())?;
                self.storage
                    .get()
                    .and_then(|st| st.history_entry(&page_url))
                    .and_then(|e| e.channel_id)
            });
        let Some(channel_id) = channel_id else {
            self.toast("Open a YouTube video first", Duration::from_secs(3));
            return;
        };
        let channel_name = self
            .stream
            .borrow()
            .as_ref()
            .and_then(|s| s.info.channel.clone())
            .unwrap_or_default();
        self.open_channel_videos(channel_id, channel_name);
    }

    fn toggle_saved_channels(&self) {
        let was_open = matches!(*self.modal.borrow(), ActiveModal::SavedChannels);
        self.close_modals();
        if was_open {
            return;
        }
        self.edit_saved_channel_input(String::clear);
        self.saved_channel_selected.set(0);
        *self.modal.borrow_mut() = ActiveModal::SavedChannels;
        self.set_input_mode(win32::InputMode::TextInput);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().open_saved_channels();
        }
        self.refresh_saved_channels();
        for channel in self.saved_channels.borrow().iter() {
            if channel.title.is_none()
                || self.saved_channel_avatar(channel.id.as_deref()).is_none()
            {
                self.request_saved_channel(channel.reference.clone(), true);
            }
        }
    }

    fn refresh_saved_channels(&self) {
        if let Some(overlay) = self.overlay.get() {
            let rows = self.saved_channels.borrow().iter().map(|channel| {
                let avatar = self.saved_channel_avatar(channel.id.as_deref());
                ui::SavedChannelRow {
                    title: channel.title.as_deref().unwrap_or(&channel.reference).into(),
                    has_avatar: avatar.is_some(),
                    avatar: avatar.unwrap_or_default(),
                }
            }).collect();
            overlay.hud().set_saved_channels(rows, self.saved_channel_selected.get());
        }
    }

    fn saved_channel_avatar(&self, id: Option<&str>) -> Option<slint::Image> {
        let key = format!("channel:youtube:{}", id?);
        if let Some(image) = self.channel_avatars.borrow().get(&key) {
            return Some(image.clone());
        }
        let cached = self.storage.get()?.cached_image(&key)?;
        let image = rgba_to_slint_image(cached.width, cached.height, &cached.rgba)?;
        self.channel_avatars.borrow_mut().insert(key, image.clone());
        Some(image)
    }

    fn edit_saved_channel_input(&self, edit: impl FnOnce(&mut String)) {
        let mut input = self.saved_channel_input.borrow_mut();
        edit(&mut input);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_saved_channel_input(&input, "");
        }
    }

    fn save_channels(&self) {
        if let Some(storage) = self.storage.get()
            && let Ok(json) = serde_json::to_string(&*self.saved_channels.borrow())
        {
            storage.set_preference(YOUTUBE_CHANNELS_KEY, json);
        }
        self.refresh_saved_channels();
    }

    fn add_saved_channel(&self) {
        let reference = stream::youtube::channel_reference(&self.saved_channel_input.borrow());
        if let Some(reference) = reference {
            if self.queue_saved_channel(reference) {
                self.edit_saved_channel_input(String::clear);
            }
        } else if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_saved_channel_input(
                &self.saved_channel_input.borrow(),
                "Enter a YouTube channel URL, handle, or channel ID",
            );
        }
    }

    fn queue_saved_channel(&self, reference: String) -> bool {
        if self.saved_channels.borrow().iter().any(|channel| {
            channel.reference == reference || channel.id.as_deref() == Some(&reference)
        }) {
            self.toast("This YouTube channel is already saved", Duration::from_secs(3));
            return false;
        }
        if self.request_saved_channel(reference, false) {
            self.toast("Looking up YouTube channel…", Duration::from_secs(3));
            true
        } else {
            false
        }
    }

    fn save_video_channel(&self, index: usize, from_search: bool) {
        let entries = if from_search { &self.search_results } else { &self.history };
        let entries = entries.borrow();
        let Some(entry) = entries.get(index) else {
            return;
        };
        let Some(video_id) = stream::youtube::extract_video_id(&entry.path) else {
            return;
        };
        let reference = entry.channel_id.as_deref()
            .filter(|id| stream::youtube::is_channel_id(id))
            .map(str::to_owned)
            .unwrap_or_else(|| stream::youtube::canonical_url(&video_id));
        drop(entries);
        self.queue_saved_channel(reference);
    }

    fn request_saved_channel(&self, reference: String, refresh: bool) -> bool {
        let mut pending = self.saved_channel_lookups.borrow_mut();
        if pending.contains_key(&reference) {
            return false;
        }
        let started = self.resolver.borrow().as_ref().is_some_and(|resolver| {
            resolver.fetch_youtube_channel_profile(reference.clone())
        });
        if started {
            pending.insert(reference, refresh);
        } else if !refresh {
            self.toast("Could not start the YouTube channel lookup", ERROR_TOAST);
        }
        started
    }

    fn apply_saved_channel_profile(
        &self,
        reference: String,
        result: Result<stream::YouTubeChannelProfile, String>,
    ) {
        let Some(refresh) = self.saved_channel_lookups.borrow_mut().remove(&reference) else {
            return;
        };
        let profile = match result {
            Ok(profile) => profile,
            Err(error) => {
                if !refresh {
                    self.toast(&format!("Could not add YouTube channel: {error}"), ERROR_TOAST);
                }
                return;
            }
        };
        let mut channels = self.saved_channels.borrow_mut();
        let existing = channels.iter().position(|channel| channel.reference == reference);
        if refresh && existing.is_none() {
            return;
        }
        let duplicate = channels.iter().enumerate().any(|(index, channel)| {
            Some(index) != existing && channel.id.as_deref() == Some(&profile.id)
        });
        if duplicate {
            drop(channels);
            if let Some(index) = existing {
                self.remove_saved_channel(index);
            } else {
                self.toast("This YouTube channel is already saved", Duration::from_secs(3));
            }
            return;
        }
        if let Some((width, height, rgba)) = profile.avatar {
            let key = format!("channel:youtube:{}", profile.id);
            if let Some(image) = rgba_to_slint_image(width, height, &rgba) {
                if let Some(storage) = self.storage.get() {
                    storage.save_cached_image(&key, width, height, rgba);
                }
                self.channel_avatars.borrow_mut().insert(key, image);
            }
        }
        let channel = SavedChannel {
            reference,
            id: Some(profile.id),
            title: Some(profile.title),
        };
        if let Some(index) = existing {
            channels[index] = channel;
        } else {
            self.saved_channel_selected.set(channels.len());
            self.toast(
                &format!("Added {} to channels", channel.title.as_deref().unwrap_or(&channel.reference)),
                Duration::from_secs(3),
            );
            channels.push(channel);
        }
        drop(channels);
        self.save_channels();
    }

    fn remove_saved_channel(&self, index: usize) {
        let mut channels = self.saved_channels.borrow_mut();
        if index >= channels.len() {
            return;
        }
        channels.remove(index);
        let selected = self.saved_channel_selected.get();
        self.saved_channel_selected.set(
            (selected - usize::from(index < selected)).min(channels.len().saturating_sub(1)),
        );
        drop(channels);
        self.save_channels();
    }

    fn pick_saved_channel(self: &Rc<Self>, index: usize) {
        let target = self.saved_channels.borrow().get(index).map(|channel| {
            (
                channel.id.as_ref().unwrap_or(&channel.reference).clone(),
                channel.title.as_ref().unwrap_or(&channel.reference).clone(),
            )
        });
        if let Some((id, title)) = target {
            self.open_channel_videos(id, title);
        }
    }

    fn open_channel_videos(self: &Rc<Self>, channel_id: String, channel_name: String) {
        let from_saved = matches!(*self.modal.borrow(), ActiveModal::SavedChannels);
        self.close_modals();
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_channel_from_saved(from_saved);
        }
        *self.modal.borrow_mut() = ActiveModal::ChannelVideos;
        self.set_input_mode(win32::InputMode::PopupNav);
        self.channel_videos.borrow_mut().clear();
        self.channel_selected.set(0);
        if let Some(cached) = stream::channel_cache_get(&channel_id) {
            self.present_channel_videos(cached.name, cached.videos);
            return;
        }
        let req = self
            .resolver
            .borrow()
            .as_ref()
            .and_then(|r| r.fetch_channel_videos(channel_id))
            .unwrap_or(0);
        self.channel_request.set(req);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_channel_items(Vec::new());
            overlay.hud().set_channel_selected(0);
            let error = if req == 0 { "Could not start the channel lookup" } else { "" };
            overlay.hud().set_channel_open(true, &channel_name, req != 0, error);
        }
    }

    fn present_channel_videos(
        self: &Rc<Self>,
        name: String,
        videos: Vec<stream::youtube::ChannelVideo>,
    ) {
        self.channel_thumb_timer.stop();
        let thumbs = self.channel_thumbs.borrow();
        let mut pending = Vec::new();
        let items: Vec<HistoryItem> = videos
            .iter()
            .enumerate()
            .map(|(idx, v)| {
                let thumb = thumbs.get(&v.id).cloned();
                if thumb.is_none() {
                    pending.push((idx, v.id.clone(), v.thumbnail.clone()));
                }
                format_channel_video_item(v, &name, thumb)
            })
            .collect();
        drop(thumbs);
        *self.channel_videos.borrow_mut() = videos;
        self.channel_selected.set(0);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_channel_items(items);
            overlay.hud().set_channel_selected(0);
            overlay.hud().set_channel_open(true, &name, false, "");
        }
        self.start_channel_thumb_loader(pending, name);
    }

    fn drain_channel_videos(self: &Rc<Self>) {
        let outcomes = match self.resolver.borrow().as_ref() {
            Some(r) => r.drain_channel_videos(),
            None => return,
        };
        let latest = self.channel_request.get();
        for outcome in outcomes {
            if outcome.request != latest
                || !matches!(*self.modal.borrow(), ActiveModal::ChannelVideos)
            {
                continue;
            }
            match outcome.result {
                Ok((name, videos)) => {
                    self.present_channel_videos(name, videos);
                }
                Err(err) => {
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_channel_open(
                            true,
                            "",
                            false,
                            &format!("Could not load channel videos: {err}"),
                        );
                    }
                }
            }
        }
    }

    /// Starts fetching the channel name and avatar picture after the video has started playing.
    fn start_owner_fetch(&self) {
        let Some((page_url, channel_name, channel_id)) = self
            .stream
            .borrow()
            .as_ref()
            .map(|s| (s.info.page_url.clone(), s.info.channel.clone(), s.info.channel_id.clone()))
        else {
            return;
        };
        let site = stream::Site::from_url(&page_url);
        let avatar_cache_key = match site {
            stream::Site::YouTube => channel_id.clone(),
            stream::Site::Twitch => stream::info::channel_from_live_url(&page_url)
                .or_else(|| channel_name.clone())
                .map(|s| format!("twitch:{}", s.to_ascii_lowercase())),
            stream::Site::Kick => stream::info::channel_from_live_url(&page_url)
                .or_else(|| channel_name.clone())
                .map(|s| format!("kick:{}", s.to_ascii_lowercase())),
            _ => None,
        };
        let cached_page = (site == stream::Site::YouTube)
            .then(|| channel_id.as_deref().and_then(stream::channel_cache_get))
            .flatten();
        let cached_avatar = avatar_cache_key
            .as_deref()
            .and_then(stream::channel_avatar_cache_get);
        let display_name = cached_page
            .as_ref()
            .map(|p| p.name.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| channel_name.clone());

        if let Some(overlay) = self.overlay.get() {
            let avatar_img = cached_avatar
                .as_ref()
                .and_then(|(w, h, raw)| rgba_to_slint_image(*w, *h, raw));
            if let Some(name) = display_name.as_deref() {
                overlay.hud().set_owner(name, avatar_img);
            } else if avatar_img.is_some() {
                overlay.hud().set_owner("", avatar_img);
            }
        }

        if avatar_cache_key.is_some()
            && (cached_avatar.is_none()
                || (site == stream::Site::YouTube && cached_page.is_none()))
            && let Some(resolver) = self.resolver.borrow().as_ref()
        {
            resolver.fetch_channel_owner(
                page_url,
                site,
                channel_id,
                channel_name.clone(),
                channel_name,
            );
        }
    }

    fn toggle_accounts(&self) {
        if matches!(*self.modal.borrow(), ActiveModal::Accounts) {
            self.close_modals();
            return;
        }
        self.close_modals();
        *self.modal.borrow_mut() = ActiveModal::Accounts;
        self.set_input_mode(win32::InputMode::PopupNav);
        for platform in Platform::ALL {
            if auth::global().is_signed_in(platform)
                && !self.user_avatars.borrow().contains_key(&platform)
            {
                self.request_user_profile(platform);
            }
        }
        self.refresh_accounts_hud();
        self.refresh_session_points_hud();
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_accounts_open(true);
            overlay.hud().wake();
        }
    }

    fn toggle_options(&self) {
        if matches!(*self.modal.borrow(), ActiveModal::Options) {
            self.close_modals();
            return;
        }
        self.close_modals();
        *self.modal.borrow_mut() = ActiveModal::Options;
        self.options_input_target.set(0);
        self.options_history_view.set(false);
        self.set_input_mode(win32::InputMode::PopupNav);
        if let Some(overlay) = self.overlay.get() {
            let hud = overlay.hud();
            hud.set_options_buffer(
                self.buffer_forward_secs.get(),
                self.buffer_backward_secs.get(),
            );
            hud.set_badges_minimal(self.badges_minimal.get());
            hud.set_options_inputs(
                0,
                &self.options_twitch_input.borrow(),
                &self.options_kick_input.borrow(),
            );
            hud.set_options_open(true);
            hud.wake();
        }
        self.refresh_options_lists();
    }

    fn adjust_buffer_forward(&self, delta: i32) {
        let next = (self.buffer_forward_secs.get() as i32 + delta).clamp(5, 300) as u32;
        self.buffer_forward_secs.set(next);
        if let Some(storage) = self.storage.get() {
            storage.set_preference(core::mpv::BUFFER_FORWARD_KEY, next.to_string());
        }
        let bwd = self.buffer_backward_secs.get();
        self.send(PlayerCommand::SetBuffer {
            forward_secs: next,
            backward_secs: bwd,
        });
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_options_buffer(next, bwd);
        }
    }

    fn adjust_buffer_backward(&self, delta: i32) {
        let next = (self.buffer_backward_secs.get() as i32 + delta).clamp(0, 300) as u32;
        self.buffer_backward_secs.set(next);
        if let Some(storage) = self.storage.get() {
            storage.set_preference(core::mpv::BUFFER_BACKWARD_KEY, next.to_string());
        }
        let fwd = self.buffer_forward_secs.get();
        self.send(PlayerCommand::SetBuffer {
            forward_secs: fwd,
            backward_secs: next,
        });
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_options_buffer(fwd, next);
        }
    }

    fn toggle_minimal_badges(&self) {
        let next = !self.badges_minimal.get();
        self.badges_minimal.set(next);
        if let Some(storage) = self.storage.get() {
            storage.set_preference(
                BADGE_STYLE_KEY,
                if next { "minimal" } else { "full" }.to_owned(),
            );
        }
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_badges_minimal(next);
        }
        self.update_user_badges();
    }

    fn toggle_enable_intro(&self) {
        let next = !self.intro_enabled.get();
        self.intro_enabled.set(next);
        if let Some(storage) = self.storage.get() {
            storage.set_preference(ENABLE_INTRO_KEY, if next { "1" } else { "0" }.to_owned());
        }
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_enable_intro(next);
        }
        if !next && self.intro_active.get() {
            self.stop_intro();
        } else if next && !self.playback.get().loaded && !self.intro_active.get() {
            self.start_intro();
        }
    }

    fn start_intro(&self) {
        let Some(path) = find_intro_video() else {
            warn!("Laterna.mp4 intro video not found");
            return;
        };
        info!(%path, "starting launch intro");
        self.intro_active.set(true);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_intro_mode(true);
        }
        self.send(PlayerCommand::LoadIntro(path));
    }

    fn stop_intro(&self) {
        if self.intro_active.replace(false) {
            if let Some(overlay) = self.overlay.get() {
                overlay.hud().set_intro_mode(false);
            }
            self.send(PlayerCommand::Stop);
        }
    }

    fn focus_options_input(&self, target: i32) {
        self.options_input_target.set(target);
        self.set_input_mode(if target == 0 {
            win32::InputMode::PopupNav
        } else {
            win32::InputMode::TextInput
        });
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_options_inputs(
                target,
                &self.options_twitch_input.borrow(),
                &self.options_kick_input.borrow(),
            );
        }
    }

    fn add_watch_channel(&self, site_idx: i32) {
        let raw = if site_idx == 0 {
            self.options_twitch_input.borrow_mut().drain(..).collect::<String>()
        } else {
            self.options_kick_input.borrow_mut().drain(..).collect::<String>()
        };
        if let Some(handle) = normalize_channel_handle(&raw) {
            let list_ref = if site_idx == 0 {
                &self.twitch_watch_order
            } else {
                &self.kick_watch_order
            };
            {
                let mut list = list_ref.borrow_mut();
                if !list.iter().any(|c| c.eq_ignore_ascii_case(&handle)) {
                    list.push(handle);
                }
            }
            self.persist_watch_orders(site_idx);
        }
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_options_inputs(
                self.options_input_target.get(),
                &self.options_twitch_input.borrow(),
                &self.options_kick_input.borrow(),
            );
        }
    }

    fn reorder_watch_channel(&self, site_idx: i32, from: usize, to: usize) {
        let list_ref = if site_idx == 0 {
            &self.twitch_watch_order
        } else {
            &self.kick_watch_order
        };
        {
            let mut list = list_ref.borrow_mut();
            if from < list.len() && to < list.len() && from != to {
                let item = list.remove(from);
                list.insert(to, item);
            }
        }
        self.persist_watch_orders(site_idx);
    }

    fn toggle_options_history(&self) {
        self.options_history_view.set(!self.options_history_view.get());
        self.refresh_options_lists();
    }

    fn add_channel_from_history(&self, site_id: i32, channel: String) {
        let Some(handle) = normalize_channel_handle(&channel) else {
            return;
        };
        let (site_idx, list_ref) = if site_id == stream::Site::Twitch.id() {
            (0, &self.twitch_watch_order)
        } else if site_id == stream::Site::Kick.id() {
            (1, &self.kick_watch_order)
        } else {
            return;
        };
        let added = {
            let mut list = list_ref.borrow_mut();
            if list.iter().any(|c| c.eq_ignore_ascii_case(&handle)) {
                false
            } else {
                list.push(handle.clone());
                true
            }
        };
        if added {
            self.persist_watch_orders(site_idx);
            self.toast(&format!("Added {handle} to watch order"), Duration::from_secs(2));
        } else {
            self.toast(&format!("{handle} is already in watch order"), Duration::from_secs(2));
        }
    }

    fn load_or_request_channel_avatar(&self, site: stream::Site, handle: &str) -> Option<slint::Image> {
        let site_slug = match site {
            stream::Site::Twitch => "twitch",
            stream::Site::Kick => "kick",
            _ => return None,
        };
        let norm = handle.to_ascii_lowercase();
        let key = format!("channel:{site_slug}:{norm}");
        if let Some(img) = self.channel_avatars.borrow().get(&key).cloned() {
            return Some(img);
        }
        if let Some(storage) = self.storage.get()
            && let Some(cached) = storage.cached_image(&key)
            && let Some(img) = rgba_to_slint_image(cached.width, cached.height, &cached.rgba)
        {
            self.channel_avatars.borrow_mut().insert(key, img.clone());
            return Some(img);
        }
        if let Some(resolver) = self.resolver.borrow().as_ref()
            && self.channel_avatar_requested.borrow_mut().insert(key)
        {
            let page_url = match site {
                stream::Site::Twitch => format!("https://www.twitch.tv/{norm}"),
                stream::Site::Kick => format!("https://kick.com/{norm}"),
                _ => return None,
            };
            resolver.fetch_channel_owner(
                page_url,
                site,
                None,
                Some(norm.clone()),
                Some(norm),
            );
        }
        None
    }

    fn flush_watch_time(&self) {
        let Some(storage) = self.storage.get() else {
            return;
        };
        let mut states = self.watch_states.borrow_mut();
        for (platform, entry) in states.iter_mut() {
            if entry.health == Some(WatchHealth::Active) && !entry.channel.is_empty() {
                let elapsed = entry.started_at.elapsed().as_secs();
                if elapsed > entry.persisted_watch_secs {
                    let delta = elapsed - entry.persisted_watch_secs;
                    entry.persisted_watch_secs = elapsed;
                    storage.add_channel_watch_secs(platform.site_id(), &entry.channel, delta);
                }
            }
        }
    }

    fn build_watch_channel_row(
        &self,
        site: stream::Site,
        handle: &str,
        pts: u32,
        total_watch_secs: u64,
    ) -> WatchChannelRow {
        let avatar = self.load_or_request_channel_avatar(site, handle);
        let has_avatar = avatar.is_some();
        let points_text = if pts > 0 {
            format!("+{pts} pts")
        } else {
            "0 pts".to_owned()
        };
        let active_secs = Platform::from_site(site).and_then(|platform| {
            let states = self.watch_states.borrow();
            states
                .get(&platform)
                .filter(|ws| ws.channel.eq_ignore_ascii_case(handle))
                .map(|ws| ws.started_at.elapsed().as_secs())
        });
        let watch_time_text = match (active_secs, total_watch_secs) {
            (Some(now), tot) => {
                let combined = tot.max(now);
                format!(
                    "Now {} · Total {}",
                    ui::hud::format_watch_duration(now),
                    ui::hud::format_watch_duration(combined)
                )
            }
            (None, tot) if tot > 0 => format!("Total {}", ui::hud::format_watch_duration(tot)),
            (None, _) => String::new(),
        };
        WatchChannelRow {
            site_id: site.id(),
            channel: handle.into(),
            points_text: points_text.into(),
            watch_time_text: watch_time_text.into(),
            avatar: avatar.unwrap_or_default(),
            has_avatar,
        }
    }

    fn refresh_options_lists(&self) {
        let Some(overlay) = self.overlay.get() else {
            return;
        };
        self.flush_watch_time();
        let storage = self.storage.get();
        let all_records = storage.map(Storage::all_channel_points).unwrap_or_default();

        let session_total_secs: u64 = self
            .watch_states
            .borrow()
            .values()
            .filter(|ws| !ws.channel.is_empty())
            .map(|ws| ws.started_at.elapsed().as_secs())
            .sum();
        let lifetime_total_secs: u64 = all_records
            .iter()
            .map(|r| r.watch_secs)
            .sum::<u64>()
            .max(session_total_secs);
        overlay.hud().set_options_watch_summary(&format!(
            "Session: {} · Total: {}",
            ui::hud::format_watch_duration(session_total_secs),
            ui::hud::format_watch_duration(lifetime_total_secs),
        ));

        let stats_map: HashMap<(i32, String), (u32, u64)> = all_records
            .iter()
            .map(|r| ((r.site_id, r.channel.to_ascii_lowercase()), (r.total_points, r.watch_secs)))
            .collect();
        let twitch_rows: Vec<WatchChannelRow> = self
            .twitch_watch_order
            .borrow()
            .iter()
            .map(|ch| {
                let (pts, watch_secs) = stats_map
                    .get(&(stream::Site::Twitch.id(), ch.to_ascii_lowercase()))
                    .copied()
                    .unwrap_or((0, 0));
                self.build_watch_channel_row(stream::Site::Twitch, ch, pts, watch_secs)
            })
            .collect();
        let kick_rows: Vec<WatchChannelRow> = self
            .kick_watch_order
            .borrow()
            .iter()
            .map(|ch| {
                let (pts, watch_secs) = stats_map
                    .get(&(stream::Site::Kick.id(), ch.to_ascii_lowercase()))
                    .copied()
                    .unwrap_or((0, 0));
                self.build_watch_channel_row(stream::Site::Kick, ch, pts, watch_secs)
            })
            .collect();
        overlay.hud().set_options_watch_orders(twitch_rows, kick_rows);

        let history_open = self.options_history_view.get();
        let history_rows = if history_open {
            all_records
                .into_iter()
                .filter_map(|rec| {
                    let site = match rec.site_id {
                        2 => stream::Site::Twitch,
                        3 => stream::Site::Kick,
                        _ => return None,
                    };
                    Some(self.build_watch_channel_row(
                        site,
                        &rec.channel,
                        rec.total_points,
                        rec.watch_secs,
                    ))
                })
                .collect()
        } else {
            Vec::new()
        };
        overlay.hud().set_options_history(history_open, history_rows);
    }

    fn remove_watch_channel(&self, site_idx: i32, index: usize) {
        let list_ref = if site_idx == 0 {
            &self.twitch_watch_order
        } else {
            &self.kick_watch_order
        };
        {
            let mut list = list_ref.borrow_mut();
            if index < list.len() {
                list.remove(index);
            }
        }
        self.persist_watch_orders(site_idx);
    }

    fn persist_watch_orders(&self, site_idx: i32) {
        let (key, site, last_key, list) = if site_idx == 0 {
            (
                TWITCH_WATCH_ORDER_KEY,
                stream::Site::Twitch,
                LAST_TWITCH_CHANNEL_KEY,
                self.twitch_watch_order.borrow().clone(),
            )
        } else {
            (
                KICK_WATCH_ORDER_KEY,
                stream::Site::Kick,
                LAST_KICK_CHANNEL_KEY,
                self.kick_watch_order.borrow().clone(),
            )
        };
        if let Some(storage) = self.storage.get()
            && let Ok(json) = serde_json::to_string(&list)
        {
            storage.set_preference(key, json);
        }
        self.refresh_options_lists();
        let last = self
            .storage
            .get()
            .and_then(|s| s.preference(last_key));
        let candidates = build_watch_candidates(last.as_deref(), &list);
        if let Some(points) = self.points.borrow().as_ref() {
            points.update_fallback_order(site, candidates);
        }
    }

    fn start_background_auto_watch(&self) {
        if !self.auto_claim_points.get() {
            return;
        }
        let store = auth::global();
        let history = self
            .storage
            .get()
            .map(|s| s.recent_history(50))
            .unwrap_or_default();

        for (platform, site, last_key, order) in [
            (
                Platform::Twitch,
                stream::Site::Twitch,
                LAST_TWITCH_CHANNEL_KEY,
                self.twitch_watch_order.borrow().clone(),
            ),
            (
                Platform::Kick,
                stream::Site::Kick,
                LAST_KICK_CHANNEL_KEY,
                self.kick_watch_order.borrow().clone(),
            ),
        ] {
            if !store.is_signed_in(platform) || self.watch_states.borrow().contains_key(&platform) {
                continue;
            }
            let last_channel = self
                .storage
                .get()
                .and_then(|s| s.preference(last_key))
                .or_else(|| {
                    history.iter().find_map(|entry| {
                        if stream::Site::from_url(&entry.path) == site {
                            stream::info::channel_from_live_url(&entry.path)
                                .or_else(|| entry.channel.clone())
                                .and_then(|c| normalize_channel_handle(&c))
                        } else {
                            None
                        }
                    })
                });
            let candidates = build_watch_candidates(last_channel.as_deref(), &order);
            if !candidates.is_empty()
                && let Some(points) = self.points.borrow().as_ref()
            {
                points.auto_watch(site, candidates);
            }
        }
    }

    fn account_action(&self, index: usize) {
        let Some(&platform) = Platform::ALL.get(index) else {
            return;
        };
        if auth::global().is_signed_in(platform) {
            self.flush_watch_time();
            if let Some(points) = self.points.borrow().as_ref() {
                points.stop_site(platform.site());
            }
            if let Err(err) = auth::global().sign_out(platform) {
                self.toast(&err, ERROR_TOAST);
            } else {
                self.user_avatars.borrow_mut().remove(&platform);
                self.user_avatar_requested.borrow_mut().remove(&platform);
                self.watch_states.borrow_mut().remove(&platform);
                stream::clear_cache();
                if let Some(points) = self.points.borrow().as_ref() {
                    points.refresh_auth();
                }
                self.toast(
                    &format!("Signed out of {}", platform.display_name()),
                    Duration::from_secs(3),
                );
            }
            self.refresh_accounts_hud();
            self.update_user_badges();
            return;
        }
        if let Some(auth) = self.auth.borrow_mut().as_mut() {
            auth.start_sign_in(platform, self.host_hwnd.get());
        }
        self.refresh_accounts_hud();
    }

    fn toggle_account_pin(&self, index: usize) {
        let Some(&platform) = Platform::ALL.get(index) else {
            return;
        };
        if !matches!(platform, Platform::Twitch | Platform::Kick) {
            return;
        }
        let site = platform.site();
        let currently_playing = self.active_live_target().is_some_and(|(p, _)| p == platform);
        self.flush_watch_time();
        let next_pinned = {
            let mut states = self.watch_states.borrow_mut();
            let Some(st) = states.get_mut(&platform) else {
                return;
            };
            st.pinned = !st.pinned;
            let next = st.pinned;
            if !next && !currently_playing {
                states.remove(&platform);
            }
            next
        };
        if let Some(points) = self.points.borrow().as_ref() {
            points.set_pinned(site, next_pinned, currently_playing);
        }
        self.refresh_accounts_hud();
        self.refresh_session_points_hud();
        self.update_user_badges();
    }

    fn toggle_auto_claim(&self) {
        let next = !self.auto_claim_points.get();
        self.auto_claim_points.set(next);
        if let Some(storage) = self.storage.get() {
            storage.set_preference(AUTO_CLAIM_POINTS_KEY, if next { "1" } else { "0" }.to_owned());
        }
        if let Some(points) = self.points.borrow().as_ref() {
            points.set_enabled(next);
        }
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_auto_claim_points(next);
        }
    }

    fn refresh_accounts_hud(&self) {
        let store = auth::global();
        let auth_guard = self.auth.borrow();
        let mut any_signed_in = false;
        let rows: Vec<AccountRow> = Platform::ALL
            .iter()
            .map(|&platform| {
                let signed_in = store.is_signed_in(platform);
                let busy = auth_guard
                    .as_ref()
                    .is_some_and(|a| a.is_signing_in(platform));
                if signed_in {
                    any_signed_in = true;
                }
                let avatar = self.user_avatars.borrow().get(&platform).cloned();
                let has_avatar = avatar.is_some();
                let watch = self.watch_states.borrow().get(&platform).map(|w| (w.channel.clone(), w.pinned));
                let can_pin = signed_in
                    && matches!(platform, Platform::Twitch | Platform::Kick)
                    && watch.is_some();
                let pinned = watch.as_ref().is_some_and(|(_, p)| *p);
                let status = if busy {
                    "Signing in...".to_owned()
                } else if signed_in {
                    let base = match store.username(platform) {
                        Some(user) => format!("Signed in as {user}"),
                        None => "Signed in".to_owned(),
                    };
                    if let Some((ch, is_pinned)) = &watch
                        && *is_pinned
                    {
                        format!("{base} · Pinned ({ch})")
                    } else {
                        base
                    }
                } else {
                    "Not signed in".to_owned()
                };
                AccountRow {
                    platform_id: platform.site_id(),
                    name: platform.display_name().into(),
                    status: status.into(),
                    signed_in,
                    busy,
                    avatar: avatar.unwrap_or_default(),
                    has_avatar,
                    can_pin,
                    pinned,
                    pin_label: if pinned { "Pinned" } else { "Pin" }.into(),
                }
            })
            .collect();
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_accounts(rows, any_signed_in);
        }
    }

    fn drain_auth_events(&self) {
        let events = {
            let mut auth = self.auth.borrow_mut();
            auth.as_mut().map(AuthController::drain).unwrap_or_default()
        };
        if events.is_empty() {
            return;
        }
        for event in events {
            match event {
                AuthEvent::SignedIn { platform, username } => {
                    stream::clear_cache();
                    self.request_user_profile(platform);
                    if let Some(points) = self.points.borrow().as_ref() {
                        points.refresh_auth();
                    }
                    let msg = match username {
                        Some(user) => {
                            format!("Signed in to {} as {user}", platform.display_name())
                        }
                        None => format!("Signed in to {}", platform.display_name()),
                    };
                    self.toast(&msg, Duration::from_secs(4));
                }
                AuthEvent::Cancelled { platform } => {
                    debug!(platform = platform.slug(), "sign-in cancelled");
                }
                AuthEvent::Failed { platform, error } => {
                    self.toast(
                        &format!("{} sign-in failed: {error}", platform.display_name()),
                        ERROR_TOAST,
                    );
                }
                AuthEvent::ProfileLoaded { platform, avatar } => {
                    if let Some((w, h, raw)) = avatar
                        && let Some(img) = rgba_to_slint_image(w, h, &raw)
                    {
                        if let Some(storage) = self.storage.get() {
                            storage.save_cached_image(
                                &format!("user:{}", platform.slug()),
                                w,
                                h,
                                raw,
                            );
                        }
                        self.user_avatars.borrow_mut().insert(platform, img);
                    }
                }
            }
        }
        self.refresh_accounts_hud();
        self.refresh_session_points_hud();
        self.update_user_badges();
    }

    fn drain_points_events(&self) {
        let events = self
            .points
            .borrow()
            .as_ref()
            .map(PointsWatcher::drain)
            .unwrap_or_default();
        for event in events {
            match event {
                PointsEvent::AutoStarted { site, channel } => {
                    if let Some(platform) = Platform::from_site(site)
                        && auth::global().is_signed_in(platform)
                    {
                        self.flush_watch_time();
                        {
                            let mut states = self.watch_states.borrow_mut();
                            states.insert(
                                platform,
                                WatchTrackState {
                                    channel: channel.clone(),
                                    balance: None,
                                    initial_balance: None,
                                    earned: 0,
                                    persisted_earned: 0,
                                    persisted_watch_secs: 0,
                                    health: Some(WatchHealth::Connecting),
                                    pinned: true,
                                    started_at: Instant::now(),
                                },
                            );
                        }
                        if let Some(storage) = self.storage.get() {
                            let key = match site {
                                stream::Site::Twitch => Some(LAST_TWITCH_CHANNEL_KEY),
                                stream::Site::Kick => Some(LAST_KICK_CHANNEL_KEY),
                                _ => None,
                            };
                            if let Some(k) = key {
                                storage.set_preference(k, channel);
                            }
                        }
                        self.refresh_accounts_hud();
                        self.update_user_badges();
                        if let Some(overlay) = self.overlay.get() {
                            overlay.hud().trigger_badge_reveal();
                        }
                    }
                }
                PointsEvent::Balance {
                    site,
                    channel,
                    balance,
                } => {
                    if let Some(platform) = Platform::from_site(site)
                        && auth::global().is_signed_in(platform)
                    {
                        let matched = {
                            let mut states = self.watch_states.borrow_mut();
                            if let Some(entry) = states.get_mut(&platform)
                                && (entry.channel.is_empty()
                                    || entry.channel.eq_ignore_ascii_case(&channel))
                            {
                                if entry.channel.is_empty() && !channel.is_empty() {
                                    entry.channel = channel.clone();
                                }
                                if entry.initial_balance.is_none() {
                                    entry.initial_balance = Some(balance);
                                }
                                if let Some(init) = entry.initial_balance {
                                    entry.earned = entry.earned.max(balance.saturating_sub(init));
                                }
                                entry.balance = Some(balance);
                                if entry.earned > entry.persisted_earned
                                    && !entry.channel.is_empty()
                                    && let Some(storage) = self.storage.get()
                                {
                                    let delta = entry.earned - entry.persisted_earned;
                                    entry.persisted_earned = entry.earned;
                                    storage.add_channel_points(site.id(), &entry.channel, delta);
                                }
                                if entry.earned > 0 && !entry.channel.is_empty() {
                                    let mut sess = self.session_earned.borrow_mut();
                                    let prev = sess
                                        .entry((platform, entry.channel.to_ascii_lowercase()))
                                        .or_insert(0);
                                    *prev = (*prev).max(entry.earned);
                                }
                                true
                            } else {
                                false
                            }
                        };
                        if matched {
                            self.refresh_session_points_hud();
                            if matches!(*self.modal.borrow(), ActiveModal::Options) {
                                self.refresh_options_lists();
                            }
                            self.update_user_badges();
                        }
                    }
                }
                PointsEvent::Health {
                    site,
                    channel,
                    health,
                    detail,
                } => {
                    let mut auth_error_new = false;
                    let mut became_active = false;
                    let mut matched = false;
                    if let Some(platform) = Platform::from_site(site)
                        && auth::global().is_signed_in(platform)
                    {
                        let mut states = self.watch_states.borrow_mut();
                        if let Some(entry) = states.get_mut(&platform)
                            && (channel.is_empty()
                                || entry.channel.is_empty()
                                || entry.channel.eq_ignore_ascii_case(&channel))
                        {
                            if entry.channel.is_empty() && !channel.is_empty() {
                                entry.channel = channel.clone();
                            }
                            let prev = entry.health.replace(health);
                            auth_error_new = health == WatchHealth::AuthError
                                && prev != Some(WatchHealth::AuthError);
                            became_active =
                                health == WatchHealth::Active && prev != Some(WatchHealth::Active);
                            matched = true;
                        }
                    }
                    if matched {
                        self.refresh_session_points_hud();
                        self.update_user_badges();
                        if became_active && let Some(overlay) = self.overlay.get() {
                            overlay.hud().trigger_badge_reveal();
                        }
                        if auth_error_new {
                            let site_name = match site {
                                stream::Site::Twitch => "Twitch",
                                stream::Site::Kick => "Kick",
                                _ => "Stream",
                            };
                            let suffix = detail
                                .as_deref()
                                .map(|d| format!(" ({d})"))
                                .unwrap_or_default();
                            self.toast(
                                &format!(
                                    "{site_name}: Session expired{suffix} — press Ctrl+U to sign in again"
                                ),
                                ERROR_TOAST,
                            );
                        }
                    }
                }
                PointsEvent::Claimed {
                    site,
                    channel,
                    amount,
                    total_balance,
                } => {
                    let mut matched = false;
                    if let Some(platform) = Platform::from_site(site)
                        && auth::global().is_signed_in(platform)
                    {
                        {
                            let mut states = self.watch_states.borrow_mut();
                            if let Some(entry) = states.get_mut(&platform)
                                && (entry.channel.is_empty()
                                    || entry.channel.eq_ignore_ascii_case(&channel))
                            {
                                if entry.channel.is_empty() && !channel.is_empty() {
                                    entry.channel = channel.clone();
                                }
                                if let Some(bal) = total_balance {
                                    if entry.initial_balance.is_none() {
                                        entry.initial_balance = Some(bal);
                                    }
                                    entry.balance = Some(bal);
                                    if let Some(init) = entry.initial_balance {
                                        entry.earned = entry.earned.max(bal.saturating_sub(init));
                                    }
                                } else if let Some(added) = amount {
                                    entry.earned = entry.earned.saturating_add(added);
                                }
                                if entry.earned > entry.persisted_earned
                                    && !entry.channel.is_empty()
                                    && let Some(storage) = self.storage.get()
                                {
                                    let delta = entry.earned - entry.persisted_earned;
                                    entry.persisted_earned = entry.earned;
                                    storage.add_channel_points(site.id(), &entry.channel, delta);
                                }
                                if entry.earned > 0 && !entry.channel.is_empty() {
                                    let mut sess = self.session_earned.borrow_mut();
                                    let prev = sess
                                        .entry((platform, entry.channel.to_ascii_lowercase()))
                                        .or_insert(0);
                                    *prev = (*prev).max(entry.earned);
                                }
                                matched = true;
                            }
                        }
                        if matched {
                            self.refresh_session_points_hud();
                            self.update_user_badges();
                            if matches!(*self.modal.borrow(), ActiveModal::Options) {
                                self.refresh_options_lists();
                            }
                        }
                    }
                    if matched {
                        let site_name = match site {
                            stream::Site::Twitch => "Twitch",
                            stream::Site::Kick => "Kick",
                            _ => "Stream",
                        };
                        let msg = match (amount, total_balance) {
                            (Some(added), Some(bal)) => format!(
                                "{site_name} ({channel}): Claimed +{added} pts (Balance: {bal})"
                            ),
                            (None, Some(bal)) => {
                                format!("{site_name} ({channel}): Claimed bonus (Balance: {bal})")
                            }
                            (Some(added), None) => {
                                format!("{site_name} ({channel}): Claimed +{added} channel points")
                            }
                            (None, None) => {
                                format!("{site_name} ({channel}): Claimed bonus channel points")
                            }
                        };
                        self.toast(&msg, Duration::from_secs(4));
                    }
                }
            }
        }
    }

    fn load_cached_user_avatar(&self, platform: Platform) -> bool {
        if self.user_avatars.borrow().contains_key(&platform) {
            return true;
        }
        if let Some(storage) = self.storage.get()
            && let Some(cached) = storage.cached_image(&format!("user:{}", platform.slug()))
            && let Some(img) = rgba_to_slint_image(cached.width, cached.height, &cached.rgba)
        {
            self.user_avatars.borrow_mut().insert(platform, img);
            return true;
        }
        false
    }

    fn request_user_profile(&self, platform: Platform) {
        if self.load_cached_user_avatar(platform) {
            self.refresh_accounts_hud();
            self.update_user_badges();
            return;
        }
        if !self.user_avatar_requested.borrow_mut().insert(platform) {
            return;
        }
        if let Some(auth) = self.auth.borrow().as_ref() {
            auth.fetch_profile(platform);
        }
    }

    fn active_stream_platform(&self) -> Option<Platform> {
        let stream = self.stream.borrow();
        let s = stream.as_ref()?;
        let site = stream::Site::from_url(&s.info.page_url);
        Platform::from_site(site)
    }

    fn active_live_target(&self) -> Option<(Platform, String)> {
        let stream = self.stream.borrow();
        let s = stream.as_ref()?;
        if !s.info.is_live {
            return None;
        }
        let site = stream::Site::from_url(&s.info.page_url);
        let platform = Platform::from_site(site)
            .filter(|p| matches!(p, Platform::Twitch | Platform::Kick))?;
        let handle = stream::info::channel_from_live_url(&s.info.page_url)
            .or_else(|| s.info.channel.clone())?;
        Some((platform, handle))
    }

    fn update_user_badges(&self) {
        let Some(overlay) = self.overlay.get() else {
            return;
        };
        if !self.playback.get().loaded && self.watch_states.borrow().is_empty() {
            overlay.hud().set_user_badges(Vec::new());
            return;
        }
        let store = auth::global();
        let active_platform = self.active_stream_platform();
        let mut platforms: Vec<Platform> = Vec::new();
        for p in [Platform::Twitch, Platform::Kick] {
            if store.is_signed_in(p)
                && (self.watch_states.borrow().contains_key(&p) || active_platform == Some(p))
            {
                platforms.push(p);
            }
        }
        if let Some(active) = active_platform
            && store.is_signed_in(active)
            && !platforms.contains(&active)
        {
            platforms.push(active);
        }

        let mut items = Vec::with_capacity(platforms.len());
        let states = self.watch_states.borrow();
        for platform in platforms {
            if !self.load_cached_user_avatar(platform)
                && self.user_avatar_requested.borrow_mut().insert(platform)
                && let Some(auth) = self.auth.borrow().as_ref()
            {
                auth.fetch_profile(platform);
            }
            let name = store
                .username(platform)
                .unwrap_or_else(|| platform.display_name().to_owned());
            let avatar = self.user_avatars.borrow().get(&platform).cloned();
            let has_avatar = avatar.is_some();
            let state = states.get(&platform);
            let health = state.and_then(|s| s.health);
            let health_code = match health {
                Some(WatchHealth::Active) => 1,
                Some(WatchHealth::Connecting | WatchHealth::Reconnecting) => 2,
                Some(WatchHealth::AuthError | WatchHealth::Offline) => 3,
                None => 0,
            };
            if self.badges_minimal.get() && health_code == 3 {
                continue;
            }
            let pts_text = state.and_then(|s| s.balance).map(|bal| {
                let base = ui::hud::format_points(bal);
                if state.is_some_and(|s| s.earned > 0) {
                    let gained = state.map_or(0, |s| s.earned);
                    format!("{base} (+{gained})")
                } else {
                    base
                }
            });
            let elapsed = state.map(|s| ui::hud::format_watch_duration(s.started_at.elapsed().as_secs()));
            let base_status = match health {
                Some(WatchHealth::AuthError) => Some("Session expired".to_owned()),
                Some(WatchHealth::Offline) => Some("Offline".to_owned()),
                Some(WatchHealth::Reconnecting) => Some(
                    pts_text
                        .or_else(|| elapsed.clone())
                        .unwrap_or_else(|| "Reconnecting...".to_owned()),
                ),
                Some(WatchHealth::Connecting) => Some(
                    pts_text.unwrap_or_else(|| "Connecting...".to_owned()),
                ),
                Some(WatchHealth::Active) => {
                    match (pts_text, elapsed) {
                        (Some(p), Some(t)) => Some(format!("{p} · {t}")),
                        (Some(p), None) => Some(p),
                        (None, Some(t)) => Some(format!("Active · {t}")),
                        (None, None) => Some("Watch time active".to_owned()),
                    }
                }
                None => pts_text,
            };
            let subtitle = match (base_status, state) {
                (Some(st_text), Some(ws))
                    if ws.pinned && active_platform != Some(platform) =>
                {
                    format!("{st_text} · {}", ws.channel)
                }
                (Some(st_text), _) => st_text,
                (None, _) => String::new(),
            };
            let channel_name = if let Some(ws) = state {
                ws.channel.clone()
            } else if platform == Platform::YouTube {
                self.stream
                    .borrow()
                    .as_ref()
                    .and_then(|s| s.info.channel.clone())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            items.push(UserBadgeItem {
                site_id: platform.site_id(),
                name: name.into(),
                subtitle: subtitle.into(),
                channel: channel_name.into(),
                avatar: avatar.unwrap_or_default(),
                has_avatar,
                health: health_code,
            });
        }
        overlay.hud().set_user_badges(items);
    }

    fn refresh_session_points_hud(&self) {
        let Some(overlay) = self.overlay.get() else {
            return;
        };
        let sess = self.session_earned.borrow();
        let states = self.watch_states.borrow();
        let mut by_key: HashMap<(Platform, String), (u32, u64, Option<u32>)> = HashMap::new();
        for (platform, ws) in states.iter() {
            if ws.channel.is_empty() {
                continue;
            }
            let ch = ws.channel.to_ascii_lowercase();
            let pts = sess
                .get(&(*platform, ch.clone()))
                .copied()
                .unwrap_or(0)
                .max(ws.earned);
            by_key.insert(
                (*platform, ch),
                (pts, ws.started_at.elapsed().as_secs(), ws.balance),
            );
        }
        for ((platform, ch), pts) in sess.iter() {
            if *pts > 0 {
                by_key.entry((*platform, ch.clone())).or_insert((*pts, 0, None));
            }
        }
        drop(states);
        drop(sess);

        let mut entries: Vec<(Platform, String, u32, u64, Option<u32>)> = by_key
            .into_iter()
            .map(|((platform, ch), (pts, secs, bal))| (platform, ch, pts, secs, bal))
            .collect();
        entries.sort_by(|a, b| (a.0.site_id(), &a.1).cmp(&(b.0.site_id(), &b.1)));
        let items: Vec<SessionPointsItem> = entries
            .into_iter()
            .filter_map(|(platform, ch, pts, secs, bal)| {
                let site = match platform {
                    Platform::Twitch => stream::Site::Twitch,
                    Platform::Kick => stream::Site::Kick,
                    _ => return None,
                };
                let avatar = self.load_or_request_channel_avatar(site, &ch);
                let has_avatar = avatar.is_some();
                let points_text = match bal {
                    Some(b) if pts > 0 => format!("{} (+{pts})", ui::hud::format_points(b)),
                    Some(b) => ui::hud::format_points(b),
                    None => format!("+{pts} pts"),
                };
                Some(SessionPointsItem {
                    site_id: platform.site_id(),
                    channel: ch.into(),
                    points_text: points_text.into(),
                    watch_time_text: ui::hud::format_watch_duration(secs).into(),
                    avatar: avatar.unwrap_or_default(),
                    has_avatar,
                })
            })
            .collect();
        overlay.hud().set_session_points(items);
    }

    fn update_points_watcher(&self) {
        let target = self.stream.borrow().as_ref().and_then(|s| {
            if !s.info.is_live {
                return None;
            }
            let site = stream::Site::from_url(&s.info.page_url);
            if !matches!(site, stream::Site::Twitch | stream::Site::Kick) {
                return None;
            }
            let handle = stream::info::channel_from_live_url(&s.info.page_url)
                .or_else(|| s.info.channel.clone())?;
            Some((site, s.info.page_url.clone(), handle))
        });

        self.flush_watch_time();
        match target {
            Some((site, page_url, handle)) => {
                if let Some(platform) = Platform::from_site(site) {
                    let mut states = self.watch_states.borrow_mut();
                    states.retain(|&p, st| p == platform || st.pinned);
                    let keep_pinned = states
                        .get(&platform)
                        .is_some_and(|st| st.pinned && st.channel.eq_ignore_ascii_case(&handle));
                    let same_channel = states
                        .get(&platform)
                        .is_some_and(|st| st.channel.eq_ignore_ascii_case(&handle));
                    let prev_balance = if same_channel {
                        states.get(&platform).and_then(|st| st.balance)
                    } else {
                        None
                    };
                    let prev_initial = if same_channel {
                        states.get(&platform).and_then(|st| st.initial_balance)
                    } else {
                        None
                    };
                    let prev_earned = if same_channel {
                        states.get(&platform).map_or(0, |st| st.earned)
                    } else {
                        0
                    };
                    let prev_persisted_watch = if same_channel {
                        states.get(&platform).map_or(0, |st| st.persisted_watch_secs)
                    } else {
                        0
                    };
                    let prev_health = if same_channel {
                        states.get(&platform).and_then(|st| st.health)
                    } else {
                        None
                    };
                    let prev_started = if same_channel {
                        states
                            .get(&platform)
                            .map_or_else(Instant::now, |st| st.started_at)
                    } else {
                        Instant::now()
                    };
                    states.insert(
                        platform,
                        WatchTrackState {
                            channel: handle.clone(),
                            balance: prev_balance,
                            initial_balance: prev_initial,
                            earned: prev_earned,
                            persisted_earned: prev_earned,
                            persisted_watch_secs: prev_persisted_watch,
                            health: prev_health,
                            pinned: keep_pinned,
                            started_at: prev_started,
                        },
                    );
                }
                if let Some(storage) = self.storage.get() {
                    let key = match site {
                        stream::Site::Twitch => Some(LAST_TWITCH_CHANNEL_KEY),
                        stream::Site::Kick => Some(LAST_KICK_CHANNEL_KEY),
                        _ => None,
                    };
                    if let Some(k) = key
                        && let Some(norm) = normalize_channel_handle(&handle)
                    {
                        storage.set_preference(k, norm);
                    }
                }
                if let Some(points) = self.points.borrow().as_ref() {
                    points.watch_live(site, page_url, handle);
                }
            }
            None => {
                self.watch_states.borrow_mut().retain(|_, st| st.pinned);
                if let Some(points) = self.points.borrow().as_ref() {
                    points.stop_unpinned();
                }
            }
        }
        self.refresh_accounts_hud();
        self.refresh_session_points_hud();
        self.update_user_badges();
    }

    fn drain_channel_owner(&self) {
        let outcomes = match self.resolver.borrow().as_ref() {
            Some(r) => r.drain_channel_owner(),
            None => return,
        };
        let current_url = self
            .stream
            .borrow()
            .as_ref()
            .map(|s| s.info.page_url.clone());
        let mut any_channel_cached = false;
        for outcome in outcomes {
            let outcome = match outcome {
                stream::ChannelDetails::Owner(outcome) => outcome,
                stream::ChannelDetails::YouTube { reference, result } => {
                    self.apply_saved_channel_profile(reference, result);
                    continue;
                }
            };
            if let Some((w, h, raw)) = outcome.avatar.as_ref() {
                let site = stream::Site::from_url(&outcome.page_url);
                if matches!(site, stream::Site::Twitch | stream::Site::Kick)
                    && let Some(handle) = stream::info::channel_from_live_url(&outcome.page_url)
                {
                    let site_slug = if site == stream::Site::Twitch {
                        "twitch"
                    } else {
                        "kick"
                    };
                    let key = format!("channel:{site_slug}:{}", handle.to_ascii_lowercase());
                    if let Some(img) = rgba_to_slint_image(*w, *h, raw) {
                        if let Some(storage) = self.storage.get() {
                            storage.save_cached_image(&key, *w, *h, raw.clone());
                        }
                        self.channel_avatars.borrow_mut().insert(key, img);
                        any_channel_cached = true;
                    }
                }
            }
            if current_url.as_deref() != Some(outcome.page_url.as_str()) {
                continue;
            }
            let name = outcome.name.as_deref().unwrap_or("");
            let avatar = outcome
                .avatar
                .as_ref()
                .and_then(|(w, h, raw)| rgba_to_slint_image(*w, *h, raw));
            if (!name.is_empty() || avatar.is_some())
                && let Some(overlay) = self.overlay.get()
            {
                overlay.hud().set_owner(name, avatar);
            }
        }
        if any_channel_cached {
            if matches!(*self.modal.borrow(), ActiveModal::Options) {
                self.refresh_options_lists();
            }
            if matches!(*self.modal.borrow(), ActiveModal::Accounts) {
                self.refresh_session_points_hud();
            }
        }
    }

    fn start_channel_thumb_loader(
        self: &Rc<Self>,
        pending: Vec<(usize, String, String)>,
        channel_name: String,
    ) {
        if pending.is_empty() {
            return;
        }
        let workers = pending.len().min(6);
        let queue = std::sync::Arc::new(parking_lot::Mutex::new(
            std::collections::VecDeque::from(pending),
        ));
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = crossbeam_channel::unbounded::<(usize, String, u32, u32, Vec<u8>)>();
        for i in 0..workers {
            let queue = std::sync::Arc::clone(&queue);
            let cancelled = std::sync::Arc::clone(&cancelled);
            let tx = tx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("channel-thumbs-{i}"))
                .spawn(move || {
                    loop {
                        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                            break;
                        }
                        let next = queue.lock().pop_front();
                        let Some((idx, id, url)) = next else {
                            break;
                        };
                        if let Ok(bytes) = stream::http::get_bytes(&url, &[])
                            && !cancelled.load(std::sync::atomic::Ordering::Acquire)
                            && let Ok(decoded) = image::load_from_memory(&bytes)
                        {
                            let rgba = decoded.to_rgba8();
                            let w = rgba.width();
                            let h = rgba.height();
                            if tx.send((idx, id, w, h, rgba.into_raw())).is_err() {
                                break;
                            }
                        }
                    }
                });
        }
        drop(tx);
        let weak = Rc::downgrade(self);
        self.channel_thumb_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(16),
            move || {
                let Some(app) = weak.upgrade() else {
                    cancelled.store(true, std::sync::atomic::Ordering::Release);
                    return;
                };
                if !matches!(*app.modal.borrow(), ActiveModal::ChannelVideos) {
                    cancelled.store(true, std::sync::atomic::Ordering::Release);
                    app.channel_thumb_timer.stop();
                    return;
                }
                loop {
                    match rx.try_recv() {
                        Ok((idx, id, w, h, raw)) => {
                            let Some(img) = rgba_to_slint_image(w, h, &raw) else {
                                continue;
                            };
                            {
                                let mut cache = app.channel_thumbs.borrow_mut();
                                if cache.len() >= 200 {
                                    cache.clear();
                                }
                                cache.insert(id, img.clone());
                            }
                            if let (Some(v), Some(overlay)) = (
                                app.channel_videos.borrow().get(idx),
                                app.overlay.get(),
                            ) {
                                overlay.hud().update_channel_item(
                                    idx,
                                    format_channel_video_item(v, &channel_name, Some(img)),
                                );
                            }
                        }
                        Err(crossbeam_channel::TryRecvError::Empty) => break,
                        Err(crossbeam_channel::TryRecvError::Disconnected) => {
                            app.channel_thumb_timer.stop();
                            break;
                        }
                    }
                }
            },
        );
    }

    fn nav_move(&self, delta: i32) {
        let (len, cell) = match *self.modal.borrow() {
            ActiveModal::History { .. } => (self.history.borrow().len(), &self.history_selected),
            ActiveModal::Search => (self.search_results.borrow().len(), &self.search_selected),
            ActiveModal::ChannelVideos => (self.channel_videos.borrow().len(), &self.channel_selected),
            ActiveModal::SavedChannels => (self.saved_channels.borrow().len(), &self.saved_channel_selected),
            _ => return,
        };
        if len == 0 {
            return;
        }
        let next = (cell.get() as isize + delta as isize).clamp(0, len as isize - 1) as usize;
        cell.set(next);
        if let Some(overlay) = self.overlay.get() {
            match *self.modal.borrow() {
                ActiveModal::History { .. } => overlay.hud().set_history_selected(next),
                ActiveModal::Search => overlay.hud().set_search_selected(next),
                ActiveModal::ChannelVideos => overlay.hud().set_channel_selected(next),
                ActiveModal::SavedChannels => overlay.hud().set_saved_channel_selected(next),
                _ => {}
            }
        }
    }

    fn nav_confirm(self: &Rc<Self>) {
        enum ConfirmAction {
            PickHistory(usize),
            PickSearch(usize),
            PickChannel(usize),
            PickSavedChannel(usize),
            AddSavedChannel,
            SubmitPassword,
            SaveEdit,
            None,
        }
        let action = match *self.modal.borrow() {
            ActiveModal::History { .. } => ConfirmAction::PickHistory(self.history_selected.get()),
            ActiveModal::Search => ConfirmAction::PickSearch(self.search_selected.get()),
            ActiveModal::ChannelVideos => ConfirmAction::PickChannel(self.channel_selected.get()),
            ActiveModal::SavedChannels if self.saved_channel_input.borrow().trim().is_empty() => {
                ConfirmAction::PickSavedChannel(self.saved_channel_selected.get())
            }
            ActiveModal::SavedChannels => ConfirmAction::AddSavedChannel,
            ActiveModal::Password(_) => ConfirmAction::SubmitPassword,
            ActiveModal::EditItem(_) => ConfirmAction::SaveEdit,
            ActiveModal::Options => {
                let target = self.options_input_target.get();
                if target == 1 {
                    self.add_watch_channel(0);
                } else if target == 2 {
                    self.add_watch_channel(1);
                }
                return;
            }
            ActiveModal::Accounts | ActiveModal::None => ConfirmAction::None,
        };
        match action {
            ConfirmAction::PickHistory(idx) => self.pick_history(idx),
            ConfirmAction::PickSearch(idx) => self.pick_search(idx),
            ConfirmAction::PickChannel(idx) => self.pick_channel_video(idx),
            ConfirmAction::PickSavedChannel(idx) => self.pick_saved_channel(idx),
            ConfirmAction::AddSavedChannel => self.add_saved_channel(),
            ConfirmAction::SubmitPassword => self.submit_password(),
            ConfirmAction::SaveEdit => self.edit_save(),
            ConfirmAction::None => {}
        }
    }

    fn text_char(&self, ch: char) {
        let mut modal = self.modal.borrow_mut();
        match &mut *modal {
            ActiveModal::SavedChannels => self.edit_saved_channel_input(|input| {
                if input.len() < 512 {
                    input.push(ch);
                }
            }),
            ActiveModal::Search => {
                self.search_query.borrow_mut().push(ch);
                let q = self.search_query.borrow().clone();
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_search_query(&q);
                }
                self.search_selected.set(0);
                self.refresh_search();
            }
            ActiveModal::Password(pw) => {
                if pw.input.chars().count() < 64 {
                    pw.input.push(ch);
                }
                let masked = "•".repeat(pw.input.chars().count());
                let title = password_title(&pw.mode);
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_password_prompt(true, title, &masked, "");
                }
            }
            ActiveModal::EditItem(edit) => {
                if edit.title.chars().count() < 200 {
                    edit.title.push(ch);
                }
                let title = edit.title.clone();
                let thumb = self.history_thumbs.borrow().get(&edit.path).cloned();
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_edit_modal(true, &title, thumb);
                }
            }
            ActiveModal::Options => {
                let target = self.options_input_target.get();
                if target == 1 {
                    let mut input = self.options_twitch_input.borrow_mut();
                    if input.chars().count() < 80 {
                        input.push(ch);
                    }
                } else if target == 2 {
                    let mut input = self.options_kick_input.borrow_mut();
                    if input.chars().count() < 80 {
                        input.push(ch);
                    }
                }
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_options_inputs(
                        target,
                        &self.options_twitch_input.borrow(),
                        &self.options_kick_input.borrow(),
                    );
                }
            }
            _ => {}
        }
    }

    fn text_backspace(&self) {
        let mut modal = self.modal.borrow_mut();
        match &mut *modal {
            ActiveModal::SavedChannels => self.edit_saved_channel_input(|input| {
                input.pop();
            }),
            ActiveModal::Search => {
                self.search_query.borrow_mut().pop();
                let q = self.search_query.borrow().clone();
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_search_query(&q);
                }
                self.search_selected.set(0);
                self.refresh_search();
            }
            ActiveModal::Password(pw) => {
                pw.input.pop();
                let masked = "•".repeat(pw.input.chars().count());
                let title = password_title(&pw.mode);
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_password_prompt(true, title, &masked, "");
                }
            }
            ActiveModal::EditItem(edit) => {
                edit.title.pop();
                let title = edit.title.clone();
                let thumb = self.history_thumbs.borrow().get(&edit.path).cloned();
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_edit_modal(true, &title, thumb);
                }
            }
            ActiveModal::Options => {
                let target = self.options_input_target.get();
                if target == 1 {
                    self.options_twitch_input.borrow_mut().pop();
                } else if target == 2 {
                    self.options_kick_input.borrow_mut().pop();
                }
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_options_inputs(
                        target,
                        &self.options_twitch_input.borrow(),
                        &self.options_kick_input.borrow(),
                    );
                }
            }
            _ => {}
        }
    }

    fn paste_into_modal(&self, text: &str) -> bool {
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        let mut modal = self.modal.borrow_mut();
        match &mut *modal {
            ActiveModal::SavedChannels => {
                self.edit_saved_channel_input(|input| {
                    input.clear();
                    input.extend(clean.chars().take(512));
                });
                true
            }
            ActiveModal::Search => {
                self.search_query.borrow_mut().push_str(&clean);
                let q = self.search_query.borrow().clone();
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_search_query(&q);
                }
                self.search_selected.set(0);
                self.refresh_search();
                true
            }
            ActiveModal::Password(pw) => {
                pw.input.push_str(&clean);
                let masked = "•".repeat(pw.input.chars().count());
                let title = password_title(&pw.mode);
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_password_prompt(true, title, &masked, "");
                }
                true
            }
            ActiveModal::EditItem(edit) => {
                edit.title.push_str(&clean);
                let title = edit.title.clone();
                let thumb = self.history_thumbs.borrow().get(&edit.path).cloned();
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_edit_modal(true, &title, thumb);
                }
                true
            }
            ActiveModal::Options => {
                let target = self.options_input_target.get();
                if target == 1 {
                    self.options_twitch_input.borrow_mut().push_str(&clean);
                } else if target == 2 {
                    self.options_kick_input.borrow_mut().push_str(&clean);
                } else {
                    return false;
                }
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_options_inputs(
                        target,
                        &self.options_twitch_input.borrow(),
                        &self.options_kick_input.borrow(),
                    );
                }
                true
            }
            _ => false,
        }
    }

    fn submit_password(self: &Rc<Self>) {
        let mut modal = self.modal.borrow_mut();
        let ActiveModal::Password(pw) = &mut *modal else {
            return;
        };
        let input = std::mem::take(&mut pw.input);
        match &pw.mode {
            PasswordMode::SetupFirst => {
                if input.is_empty() {
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_password_prompt(
                            true,
                            "CREATE PASSWORD",
                            "",
                            "Password cannot be empty",
                        );
                    }
                    return;
                }
                pw.mode = PasswordMode::SetupConfirm(input);
                if let Some(overlay) = self.overlay.get() {
                    overlay
                        .hud()
                        .set_password_prompt(true, "CONFIRM PASSWORD", "", "");
                }
            }
            PasswordMode::SetupConfirm(first) => {
                if &input != first {
                    pw.mode = PasswordMode::SetupFirst;
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_password_prompt(
                            true,
                            "CREATE PASSWORD",
                            "",
                            "Passwords did not match, try again",
                        );
                    }
                    return;
                }
                let hashed = core::vault::hash_password(&input);
                if let Some(storage) = self.storage.get() {
                    storage.set_preference(PERSONAL_PW_KEY, hashed);
                }
                drop(modal);
                self.toggle_history(true);
            }
            PasswordMode::Unlock => {
                let stored = self
                    .storage
                    .get()
                    .and_then(|s| s.preference(PERSONAL_PW_KEY))
                    .unwrap_or_default();
                if core::vault::verify_password(&input, &stored) {
                    drop(modal);
                    self.toggle_history(true);
                } else if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_password_prompt(
                        true,
                        "PERSONAL HISTORY",
                        "",
                        "Incorrect password",
                    );
                }
            }
        }
    }

    fn toggle_private_mode(&self) {
        let next = !self.private_mode.get();
        self.private_mode.set(next);
        self.send(PlayerCommand::SetPersonalMode(next));
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_private_mode_active(next);
        }
        self.toast(
            if next {
                "Private Mode ON (saving to Personal History)"
            } else {
                "Private Mode OFF"
            },
            Duration::from_secs(2),
        );
    }

    fn refresh_history(self: &Rc<Self>, personal: bool) {
        self.history_thumb_timer.stop();
        let entries = self
            .storage
            .get()
            .map(|storage| {
                if personal {
                    storage.recent_personal_history(100)
                } else {
                    storage.recent_history(100)
                }
            })
            .unwrap_or_default();
        let now = unix_now();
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
        let total_cache = stream::disk_cache::total_cache_bytes();
        let total_cache_text = if total_cache > 0 {
            format!("Clear cache ({})", stream::disk_cache::format_bytes(total_cache))
        } else {
            String::new()
        };
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_total_cache_text(&total_cache_text);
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
        let path = self
            .history
            .borrow()
            .get(index)
            .map(|entry| entry.path.clone());
        self.close_modals();
        if let Some(path) = path {
            self.open(path);
        }
    }

    fn pick_search(&self, index: usize) {
        let path = self
            .search_results
            .borrow()
            .get(index)
            .map(|entry| entry.path.clone());
        self.close_modals();
        if let Some(path) = path {
            self.open(path);
        }
    }

    fn pick_channel_video(&self, index: usize) {
        let url = self
            .channel_videos
            .borrow()
            .get(index)
            .map(|v| v.url.clone());
        self.close_modals();
        if let Some(url) = url {
            self.open(url);
        }
    }

    fn hover_channel_video(self: &Rc<Self>, index: usize) {
        let Some(url) = self
            .channel_videos
            .borrow()
            .get(index)
            .map(|v| v.url.clone())
        else {
            return;
        };
        if stream::cache_get(&url).is_some() {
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
                    resolver.prefetch(url.clone());
                }
            },
        );
    }

    fn move_history_to_personal(self: &Rc<Self>, index: usize) {
        let path = self
            .history
            .borrow()
            .get(index)
            .map(|entry| entry.path.clone());
        if let (Some(path), Some(storage)) = (path, self.storage.get()) {
            storage.set_history_personal(&path, true);
            self.refresh_history(false);
            self.toast("Moved to Personal History", Duration::from_secs(2));
        }
    }

    fn clear_history_cache(self: &Rc<Self>, index: usize) {
        let personal = matches!(*self.modal.borrow(), ActiveModal::History { personal: true });
        let path = self
            .history
            .borrow()
            .get(index)
            .map(|entry| entry.path.clone());
        if let Some(path) = path
            && let Some(vid) = stream::youtube::extract_video_id(&path)
        {
            stream::disk_cache::clear_video_cache(&vid);
            stream::proxy::clear_memory_cache();
            self.refresh_history(personal);
            self.toast("Cleared video cache", Duration::from_secs(2));
        }
    }

    fn clear_all_cache(self: &Rc<Self>) {
        let personal = matches!(*self.modal.borrow(), ActiveModal::History { personal: true });
        stream::disk_cache::clear_all_cache();
        stream::proxy::clear_memory_cache();
        self.refresh_history(personal);
        self.toast("Cleared all video cache", Duration::from_secs(2));
    }

    fn remove_history(self: &Rc<Self>, index: usize) {
        let personal = matches!(*self.modal.borrow(), ActiveModal::History { personal: true });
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
            if let Some(vid) = stream::youtube::extract_video_id(&path) {
                stream::disk_cache::clear_video_cache(&vid);
                stream::proxy::clear_memory_cache();
            }
            self.refresh_history(personal);
        }
    }

    fn open_edit_history(&self, index: usize) {
        let personal = matches!(*self.modal.borrow(), ActiveModal::History { personal: true });
        let Some(entry) = self.history.borrow().get(index).cloned() else {
            return;
        };
        let title = entry.title.clone().unwrap_or_default();
        let thumb = self.history_thumbs.borrow().get(&entry.path).cloned();
        *self.modal.borrow_mut() = ActiveModal::EditItem(EditState {
            path: entry.path,
            personal,
            title: title.clone(),
        });
        self.set_input_mode(win32::InputMode::TextInput);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_edit_modal(true, &title, thumb);
        }
    }

    fn edit_pick_thumb(&self) {
        if !matches!(*self.modal.borrow(), ActiveModal::EditItem(_)) {
            return;
        }
        let Some(raw) = self.host_hwnd.get() else {
            return;
        };
        // Post asynchronously so `GetOpenFileNameW` never spins a modal loop inside a Slint callback.
        win32::request(
            HWND(raw as *mut std::ffi::c_void),
            win32::WindowAction::PickImageFile,
        );
    }

    fn apply_picked_thumb(&self, picked: String) {
        let (path, title) = match &*self.modal.borrow() {
            ActiveModal::EditItem(edit) => (edit.path.clone(), edit.title.clone()),
            _ => return,
        };
        let Some(dest) = storage::history_thumb_path(&path) else {
            return;
        };
        let Ok(img) = image::open(&picked) else {
            self.toast("Could not read that image", ERROR_TOAST);
            return;
        };
        let resized = if img.width() > 480 || img.height() > 270 {
            img.resize(480, 270, image::imageops::FilterType::Triangle)
        } else {
            img
        };
        if let Some(dir) = dest.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if resized.to_rgb8().save_with_format(&dest, image::ImageFormat::Jpeg).is_err() {
            self.toast("Could not save thumbnail", ERROR_TOAST);
            return;
        }
        if let Ok(slint_img) = slint::Image::load_from_path(&dest) {
            self.history_thumbs
                .borrow_mut()
                .insert(path, slint_img.clone());
            if let Some(overlay) = self.overlay.get() {
                overlay.hud().set_edit_modal(true, &title, Some(slint_img));
            }
        }
    }

    fn edit_reset_thumb(&self) {
        let (path, title) = match &*self.modal.borrow() {
            ActiveModal::EditItem(edit) => (edit.path.clone(), edit.title.clone()),
            _ => return,
        };
        self.history_thumbs.borrow_mut().remove(&path);
        if let Some(dest) = storage::history_thumb_path(&path) {
            let _ = std::fs::remove_file(dest);
        }
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_edit_modal(true, &title, None);
        }
    }

    fn edit_save(self: &Rc<Self>) {
        let (path, personal, title) = match &*self.modal.borrow() {
            ActiveModal::EditItem(edit) => (edit.path.clone(), edit.personal, edit.title.clone()),
            _ => return,
        };
        if let Some(storage) = self.storage.get() {
            storage.update_history_item(&path, Some(title), None, true);
        }
        self.close_modals();
        self.toggle_history(personal);
    }

    fn edit_cancel(self: &Rc<Self>) {
        let personal = match &*self.modal.borrow() {
            ActiveModal::EditItem(edit) => edit.personal,
            _ => return,
        };
        self.close_modals();
        self.toggle_history(personal);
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

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn password_title(mode: &PasswordMode) -> &'static str {
    match mode {
        PasswordMode::SetupFirst => "CREATE PASSWORD",
        PasswordMode::SetupConfirm(_) => "CONFIRM PASSWORD",
        PasswordMode::Unlock => "PERSONAL HISTORY",
    }
}

fn format_channel_video_item(
    video: &stream::youtube::ChannelVideo,
    channel_name: &str,
    thumbnail: Option<slint::Image>,
) -> HistoryItem {
    let mut parts = vec!["YouTube".to_owned()];
    if !channel_name.is_empty() {
        parts.push(channel_name.to_owned());
    }
    if !video.views_text.is_empty() {
        parts.push(video.views_text.clone());
    }
    if !video.published_text.is_empty() {
        parts.push(video.published_text.clone());
    }
    let has_thumbnail = thumbnail.is_some();
    HistoryItem {
        title: video.title.as_str().into(),
        subtitle: parts.join(" · ").into(),
        time_text: video.duration_text.as_str().into(),
        progress: 0.0,
        site_id: stream::Site::YouTube.id(),
        thumbnail: thumbnail.unwrap_or_default(),
        has_thumbnail,
        cache_size: "".into(),
    }
}

fn format_history_item(
    entry: &HistoryEntry,
    now_unix: i64,
    thumbnail: Option<slint::Image>,
) -> HistoryItem {
    format_history_item_with_cache(entry, now_unix, thumbnail, true)
}

fn format_history_item_with_cache(
    entry: &HistoryEntry,
    now_unix: i64,
    thumbnail: Option<slint::Image>,
    include_cache_size: bool,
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
    let channel = entry
        .channel
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
        .or_else(|| stream::info::channel_from_live_url(&entry.path));
    let ago = format_relative_time(now_unix.saturating_sub(entry.last_played));
    let subtitle = match channel {
        Some(ch) => format!("{source} · {ch} · {ago}"),
        None => format!("{source} · {ago}"),
    };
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
    let cache_size = if include_cache_size {
        stream::youtube::extract_video_id(&entry.path)
            .map(|vid| stream::disk_cache::format_bytes(stream::disk_cache::video_cache_bytes(&vid)))
            .unwrap_or_default()
    } else {
        String::new()
    };
    HistoryItem {
        title: title.into(),
        subtitle: subtitle.into(),
        time_text: time_text.into(),
        progress,
        site_id: site.id(),
        thumbnail: thumbnail.unwrap_or_default(),
        has_thumbnail,
        cache_size: cache_size.into(),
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
            static THUMB_TMP_SEQ: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(1);
            let seq = THUMB_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp = dest.with_extension(format!("tmp.{}.{seq}", std::process::id()));
            if std::fs::write(&tmp, &bytes).is_ok() {
                if std::fs::rename(&tmp, &dest).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
        });
}

fn rgba_to_slint_image(width: u32, height: u32, raw: &[u8]) -> Option<slint::Image> {
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(4))?;
    if width == 0 || height == 0 || raw.len() != expected {
        return None;
    }
    let pixels =
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(raw, width, height);
    Some(slint::Image::from_rgba8(pixels))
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

fn find_intro_video() -> Option<String> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("Laterna.mp4")));
    if let Some(p) = exe_dir
        && p.is_file()
    {
        return Some(p.to_string_lossy().into_owned());
    }
    let cwd = std::env::current_dir().ok().map(|d| d.join("Laterna.mp4"));
    if let Some(p) = cwd
        && p.is_file()
    {
        return Some(p.to_string_lossy().into_owned());
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Laterna.mp4");
    if manifest.is_file() {
        return Some(manifest.to_string_lossy().into_owned());
    }
    None
}

fn normalize_channel_handle(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    for prefix in [
        "https://",
        "http://",
        "www.",
        "twitch.tv/",
        "kick.com/",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest;
        }
    }
    let s = s.trim_start_matches('@').trim_start_matches('/');
    let handle = s.split(['/', '?', '#']).next().unwrap_or("").trim();
    if handle.is_empty()
        || !handle
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }
    Some(handle.to_ascii_lowercase())
}

fn build_watch_candidates(last: Option<&str>, order: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(order.len() + 1);
    if let Some(last) = last.and_then(normalize_channel_handle) {
        out.push(last);
    }
    for ch in order {
        if let Some(norm) = normalize_channel_handle(ch)
            && !out.iter().any(|existing| existing == &norm)
        {
            out.push(norm);
        }
    }
    out
}

fn percent_to_seconds(duration: f64, percent: u8) -> Option<f64> {
    if !duration.is_finite() || duration <= 0.0 {
        return None;
    }
    Some(duration * (f64::from(percent.min(100)) / 100.0))
}

#[cfg(test)]
mod tests {
    use super::{build_watch_candidates, normalize_channel_handle, percent_to_seconds};

    #[test]
    fn percent_to_seconds_computes_targets() {
        assert_eq!(percent_to_seconds(200.0, 0), Some(0.0));
        assert_eq!(percent_to_seconds(200.0, 10), Some(20.0));
        assert_eq!(percent_to_seconds(200.0, 50), Some(100.0));
        assert_eq!(percent_to_seconds(200.0, 90), Some(180.0));
        assert_eq!(percent_to_seconds(0.0, 50), None);
        assert_eq!(percent_to_seconds(-1.0, 50), None);
        assert_eq!(percent_to_seconds(f64::NAN, 50), None);
        assert_eq!(percent_to_seconds(f64::INFINITY, 50), None);
    }

    #[test]
    fn normalizes_handles_and_urls() {
        assert_eq!(
            normalize_channel_handle("https://www.twitch.tv/Dkradd?ref=1"),
            Some("dkradd".into())
        );
        assert_eq!(
            normalize_channel_handle("https://kick.com/hawkyshun/videos"),
            Some("hawkyshun".into())
        );
        assert_eq!(normalize_channel_handle("  @Some_User  "), Some("some_user".into()));
        assert_eq!(normalize_channel_handle("   "), None);
        assert_eq!(normalize_channel_handle("bad space"), None);
    }

    #[test]
    fn builds_deduplicated_watch_candidates() {
        let order = vec!["Alpha".into(), "dkradd".into(), "Beta".into(), "alpha".into()];
        let candidates = build_watch_candidates(Some("https://twitch.tv/dkradd"), &order);
        assert_eq!(candidates, vec!["dkradd", "alpha", "beta"]);
    }
}

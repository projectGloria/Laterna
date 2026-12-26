#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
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
use crate::stream::download::Downloads;
use crate::stream::info::{QualityKind, StreamInfo};
use crate::stream::{ResolveError, Resolver};
use crate::ui::overlay::{Callbacks, Overlay};
use crate::ui::{
    AccountRow, HistoryItem, MenuRow, SessionPointsItem, UserBadgeItem, WatchChannelRow,
};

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
    if !ffi::set_c_numeric_locale() {
        error!("setlocale(LC_NUMERIC, \"C\") failed");
    }
    platform::win32::disable_power_throttling();

    let Some(api) = load_mpv() else {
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

fn load_mpv() -> Option<MpvApi> {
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
        Ok(library) => std::sync::Arc::new(library),
        Err(err) => {
            let reason = describe(&err);
            error!("could not load {}: {}", path.display(), reason);
            show_startup_error(&format!("Could not load {}.\n\n{reason}", path.display()));
            return None;
        }
    };
    let api = match MpvApi::resolve(library) {
        Ok(api) => api,
        Err(err) => {
            let reason = describe(&err);
            error!("{} is not usable: {}", path.display(), reason);
            show_startup_error(&format!("{} is not usable.\n\n{reason}", path.display()));
            return None;
        }
    };
    // SAFETY: this function has no preconditions, and `api` holds `Arc<Library>`.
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
    Some(api)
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
    stream::download::cleanup_stale_info_files();
    let layout = load_layout(&storage);
    let app = Rc::new(App::default());
    app.storage.get_or_init(|| storage.clone());
    if let Some(json) = storage.preference(YOUTUBE_CHANNELS_KEY) {
        *app.saved_channels.borrow_mut() = serde_json::from_str(&json).unwrap_or_else(|_| {
            serde_json::from_str::<Vec<String>>(&json)
                .unwrap_or_default()
                .into_iter()
                .map(|reference| SavedChannel {
                    reference,
                    id: None,
                    title: None,
                })
                .collect()
        });
    }
    app.stream_height.set(
        config::startup_preference(&storage, STREAM_HEIGHT_KEY).and_then(|text| text.parse().ok()),
    );
    let auto_claim =
        config::startup_preference(&storage, AUTO_CLAIM_POINTS_KEY).is_some_and(|val| val == "1");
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
    app.badges_minimal
        .set(config::startup_preference(&storage, BADGE_STYLE_KEY).as_deref() == Some("minimal"));
    app.intro_enabled
        .set(config::startup_preference(&storage, ENABLE_INTRO_KEY).is_none_or(|val| val != "0"));
    app.skip_sponsors
        .set(config::startup_preference(&storage, SKIP_SPONSORS_KEY).is_none_or(|val| val != "0"));
    app.download_dir.replace(app::downloads::configured_folder(
        config::startup_preference(&storage, DOWNLOAD_DIR_KEY),
    ));
    app.screenshot_dir.replace(app::downloads::configured_folder(
        config::startup_preference(&storage, SCREENSHOT_DIR_KEY),
    ));
    app.block_ads
        .set(config::startup_preference(&storage, BLOCK_ADS_KEY).is_none_or(|val| val != "0"));
    *app.twitch_watch_order.borrow_mut() =
        config::startup_preference(&storage, TWITCH_WATCH_ORDER_KEY)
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
        created: {
            let app = Rc::downgrade(&app);
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.release_held();
                }
            })
        },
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
        options_toggle_sponsors: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.toggle_skip_sponsors();
                }
            })
        },
        options_toggle_ads: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.toggle_block_ads();
                }
            })
        },
        download_menu_open: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.open_download_menu();
                }
            })
        },
        download_pick: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.pick_download(index);
                }
            })
        },
        download_pause: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.toggle_download_pause(index);
                }
            })
        },
        download_action: {
            let app = weak.clone();
            Box::new(move |index| {
                if let Some(app) = app.upgrade() {
                    app.download_action(index);
                }
            })
        },
        downloads_clear: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.clear_downloads();
                }
            })
        },
        downloads_close: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.set_downloads_open(false);
                }
            })
        },
        download_folder_reset: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.set_download_folder(None);
                }
            })
        },
        take_screenshot: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.take_screenshot();
                }
            })
        },
        screenshot_folder_reset: {
            let app = weak.clone();
            Box::new(move || {
                if let Some(app) = app.upgrade() {
                    app.set_screenshot_folder(None);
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
    app.auth
        .replace(Some(AuthController::new(window.notifier())));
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
    app.show_blocking();
    app.show_download_folder();
    app.show_screenshot_folder();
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
        match PlayerClient::spawn(api.clone(), window.video_id(), window.notifier(), storage.clone()) {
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
    app.warmups
        .replace(Some(stream::warmup::results(window.notifier())));
    // Without these, Laterna still plays files.
    match Resolver::spawn(window.notifier()) {
        Ok(resolver) => {
            app.resolver.replace(Some(resolver));
        }
        Err(err) => error!(%err, "could not start the net thread"),
    }
    match Downloads::spawn(window.notifier()) {
        Ok(downloads) => {
            app.downloads.replace(Some(downloads));
        }
        Err(err) => error!(%err, "could not start the download thread"),
    }
    match Thumbnailer::spawn(api.clone(), window.notifier()) {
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
    app.hold_player_until_overlay_ready();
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
    if let Some(mut downloads) = app.downloads.take() {
        downloads.stop();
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
const SKIP_SPONSORS_KEY: &str = "skip_sponsors";
const BLOCK_ADS_KEY: &str = "block_ads";
const DOWNLOAD_DIR_KEY: &str = "download_dir";
const SCREENSHOT_DIR_KEY: &str = "screenshot_dir";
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
    /// Commands kept back while the overlay starts up. See
    /// [`App::hold_player_until_overlay_ready`].
    held: RefCell<Option<Vec<PlayerCommand>>>,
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
    skip_sponsors: Cell<bool>,
    block_ads: Cell<bool>,
    downloads: RefCell<Option<Downloads>>,
    downloads_open: Cell<bool>,
    /// The window is hidden, and only downloads go on.
    in_tray: Cell<bool>,
    /// A download has failed since.
    tray_failed: Cell<bool>,
    /// Until Laterna closes itself.
    tray_timer: slint::Timer,
    /// The page whose video plays from the parts of its download, though the site is one that
    /// otherwise isn't shared.
    sharing: RefCell<Option<String>>,
    /// Hosts of pages whose videos could not be played through the proxy.
    unshared_hosts: RefCell<std::collections::HashSet<String>>,
    /// Whether what is loaded goes through the proxy, so that its parts are kept.
    playing_shared: Cell<bool>,
    /// Where that was to start.
    shared_start: Cell<Option<f64>>,
    ranges_shown: Cell<Option<Instant>>,
    /// The move to the download's quality that is being prepared.
    switching: Cell<Option<app::downloads::Switch>>,
    /// Whether the parts that the next load needs are in the cache already.
    warmed: Cell<bool>,
    warmups: RefCell<Option<core::mailbox::Inbox<stream::warmup::Warmed>>>,
    /// Where downloads go, unless it is the default.
    download_dir: RefCell<Option<PathBuf>>,
    /// Where screenshots go, unless it is the default.
    screenshot_dir: RefCell<Option<PathBuf>>,
    /// Title of the currently loaded media.
    media_title: RefCell<String>,
    /// Downloaded copies of the open video.
    saved: RefCell<Vec<app::downloads::Copy>>,
    /// The sponsored parts of the current stream.
    sponsors: RefCell<stream::sponsor::Skipper>,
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
    /// Takes in what the history worker found (thumbnails, cache sizes) after the panel opens,
    /// so that Ctrl+H is instant and the disk is never read on the UI thread.
    history_thumb_timer: slint::Timer,
    /// The same for the search panel's thumbnails.
    search_thumb_timer: slint::Timer,
    /// Cached history snapshot while the Search modal is open.
    search_history_cache: RefCell<Vec<HistoryEntry>>,
    /// Cancels in-flight channel-videos thumbnail workers when a new batch starts.
    channel_thumb_cancel: RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>>,
    /// Monotonic ID for player load commands to ignore stale `LoadFailed` events.
    next_load_id: Cell<u64>,
    /// Waits for a cache clear running on another thread to finish.
    cache_clear_timer: slint::Timer,
    /// The last known size of each history item's video cache, as shown, keyed by its `path`.
    history_cache_sizes: RefCell<HashMap<String, String>>,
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
    /// Whether to quit while something is being downloaded.
    Quit,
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
    /// When `info` was found out. Its addresses expire.
    resolved: Instant,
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
            HostEvent::CloseRequested => self.request_close(host),
            HostEvent::QuitAnswered(win32::Answer::Stay) => self.close_modals(),
            HostEvent::QuitAnswered(win32::Answer::Tray) => self.keep_in_tray(),
            HostEvent::QuitAnswered(win32::Answer::Quit) => self.quit_now(),
            HostEvent::TrayOpened => self.open_from_tray(),
            HostEvent::TrayLost => self.restore_tray_icon(),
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
            HostEvent::CopyLink => self.copy_link(host),
            HostEvent::Download => self.download_watched(),
            HostEvent::ToggleDownloads => self.toggle_downloads(),
            HostEvent::DownloadFolderPicked(path) => self.set_download_folder(Some(path)),
            HostEvent::TakeScreenshot => self.take_screenshot(),
            HostEvent::ScreenshotFolderPicked(path) => self.set_screenshot_folder(Some(path)),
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
            HostEvent::ClosePopups => {
                self.close_modals();
                self.set_downloads_open(false);
            }
            HostEvent::StreamOutcome => {
                self.drain_resolved();
                self.drain_channel_videos();
                self.drain_channel_owner();
                self.drain_sponsors();
                self.drain_downloads();
                self.drain_warmups();
            }
            HostEvent::Thumbnail => self.drain_thumbnails(),
            HostEvent::AdjustVolume { change, may_boost } => {
                self.send(PlayerCommand::AdjustVolume { change, may_boost });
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

    /// Keeps player commands back until the overlay has its GPU device.
    ///
    /// mpv creates its own device on another thread as soon as it has video. Intel's driver isn't
    /// safe against that: when it happens while the overlay is still trying out the GPUs, the
    /// process can crash in `ControlLib.dll`.
    fn hold_player_until_overlay_ready(self: &Rc<Self>) {
        self.held.replace(Some(Vec::new()));
        // In case the overlay never says so: a video without controls is better than none.
        let app = Rc::downgrade(self);
        slint::Timer::single_shot(Duration::from_secs(3), move || {
            if let Some(app) = app.upgrade() {
                app.release_held();
            }
        });
    }

    fn release_held(&self) {
        let held = self.held.take();
        for command in held.into_iter().flatten() {
            self.send(command);
        }
    }

    fn send(&self, mut command: PlayerCommand) {
        if self.closing.get() {
            return;
        }
        if let PlayerCommand::LoadStream(stream) = &mut command {
            let id = self.next_load_id.get().wrapping_add(1).max(1);
            self.next_load_id.set(id);
            stream.load_id = id;
        } else if matches!(
            command,
            PlayerCommand::LoadFile(_) | PlayerCommand::LoadIntro(_) | PlayerCommand::Stop
        ) {
            let id = self.next_load_id.get().wrapping_add(1).max(1);
            self.next_load_id.set(id);
        }
        if let Some(held) = self.held.borrow_mut().as_mut() {
            held.push(command);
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
        if self.in_tray.get() {
            // The layout was saved before the window was hidden.
            platform::tray::remove(host);
        } else if let Some(storage) = self.storage.get() {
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
                    let position =
                        position.map(|position| self.skip_sponsor(position).unwrap_or(position));
                    self.position.set(position);
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_position(position);
                    }
                    self.forward(PluginEvent::Time(position));
                }
                PlayerEvent::Volume(volume) => {
                    debug!(?volume);
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_volume(volume);
                    }
                    self.forward(PluginEvent::Volume(volume));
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
                    *self.media_title.borrow_mut() = title.clone();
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
                    self.update_player_starving(seconds);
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
                PlayerEvent::ScreenshotSaved(path) => {
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("screenshot.png");
                    self.toast(&format!("Screenshot saved: {name}"), Duration::from_secs(3));
                }
                PlayerEvent::ScreenshotFailed(err) => {
                    self.toast(&format!("Screenshot failed: {err}"), ERROR_TOAST);
                }
                PlayerEvent::LoadFailed { load_id, reason } => {
                    if load_id != 0 && load_id != self.next_load_id.get() {
                        debug!(load_id, current = self.next_load_id.get(), "ignoring stale LoadFailed");
                        continue;
                    }
                    stream::proxy::set_player_starving(false);
                    if self.stop_sharing() {
                        continue;
                    }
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
                            self.pending_link
                                .replace(Some(PendingLink::Resolving { site, url }));
                            continue;
                        }
                        if let Some(overlay) = self.overlay.get() {
                            overlay
                                .hud()
                                .show_loading_failed(site, &site.failed_label(&url));
                        }
                        self.toast(&format!("Could not open stream: {reason}"), ERROR_TOAST);
                    } else {
                        let recover = self
                            .pending_link
                            .borrow()
                            .is_none()
                            .then(|| {
                                self.stream.borrow().as_ref().map(|s| {
                                    (s.info.page_url.clone(), s.info.source, s.info.is_live)
                                })
                            })
                            .flatten();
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
                                self.stream_recover_start
                                    .set(self.position.get().filter(|&p| !is_live && p > 0.0));
                                self.pending_link.replace(Some(PendingLink::Resolving {
                                    site: stream::Site::from_url(&page_url),
                                    url: page_url,
                                }));
                                self.toast(
                                    "Stream interrupted — reconnecting…",
                                    Duration::from_secs(3),
                                );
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

    fn update_awake(&self, playback: Playback) {
        self.playback.set(playback);
        if let Some(overlay) = self.overlay.get() {
            overlay
                .hud()
                .set_can_screenshot(playback.loaded && !self.intro_active.get());
        }
        // The looping intro is only a backdrop: it must not keep the display on.
        let awake = if self.in_tray.get() {
            // Not left to playback, which is paused.
            if self.is_downloading() {
                Awake::System
            } else {
                Awake::Nothing
            }
        } else if self.intro_active.get() {
            Awake::Nothing
        } else {
            playback.awake()
        };
        if self.awake.replace(Some(awake)) != Some(awake) {
            info!("staying awake for playback: {awake:?}");
            win32::keep_awake(awake);
            win32::set_playback_priority(awake != Awake::Nothing && !self.in_tray.get());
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

/// Builds a history row. Reads nothing from disk: `cache_size` is the size of the item's video
/// cache as the history worker last measured it, or empty.
fn format_history_item(
    entry: &HistoryEntry,
    now_unix: i64,
    thumbnail: Option<slint::Image>,
    cache_size: &str,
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    static ACTIVE_THUMBS: AtomicUsize = AtomicUsize::new(0);
    if ACTIVE_THUMBS.load(Ordering::Relaxed) >= 4 {
        return;
    }
    let Some(dest) = storage::history_thumb_path(&page_url) else {
        return;
    };
    if dest.exists() {
        return;
    }
    ACTIVE_THUMBS.fetch_add(1, Ordering::Relaxed);
    if std::thread::Builder::new()
        .name("history-thumb".into())
        .spawn(move || {
            let _guard = scopeguard_decrement(&ACTIVE_THUMBS);
            if let Some(dir) = dest.parent()
                && std::fs::create_dir_all(dir).is_err()
            {
                return;
            }
            let Ok(bytes) = stream::http::get_bytes(&thumb_url, &[]) else {
                return;
            };
            let valid_image =
                bytes.starts_with(&[0xFF, 0xD8]) || bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]);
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
        })
        .is_err()
    {
        ACTIVE_THUMBS.fetch_sub(1, Ordering::Relaxed);
    }
}

fn scopeguard_decrement(counter: &'static std::sync::atomic::AtomicUsize) -> impl Drop {
    struct Guard(&'static std::sync::atomic::AtomicUsize);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    Guard(counter)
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
    for prefix in ["https://", "http://", "www.", "twitch.tv/", "kick.com/"] {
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
        assert_eq!(
            normalize_channel_handle("  @Some_User  "),
            Some("some_user".into())
        );
        assert_eq!(normalize_channel_handle("   "), None);
        assert_eq!(normalize_channel_handle("bad space"), None);
    }

    #[test]
    fn builds_deduplicated_watch_candidates() {
        let order = vec![
            "Alpha".into(),
            "dkradd".into(),
            "Beta".into(),
            "alpha".into(),
        ];
        let candidates = build_watch_candidates(Some("https://twitch.tv/dkradd"), &order);
        assert_eq!(candidates, vec!["dkradd", "alpha", "beta"]);
    }
}

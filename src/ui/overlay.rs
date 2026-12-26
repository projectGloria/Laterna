//! The Slint side of the overlay window. Its Win32 side is in `platform::overlay`.

use std::ffi::c_void;
use std::rc::Rc;

use slint::platform::{PointerEventButton, WindowEvent};
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::dpi::PhysicalPosition;
use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::winit::window::Window as WinitWindow;
use slint::{
    BackendSelector, CloseRequestResponse, ComponentHandle, LogicalPosition, PhysicalSize,
    PlatformError,
};
use tracing::{error, warn};
use windows::Win32::Foundation::HWND;

use super::generated::OverlayWindow;
use super::hud::Hud;
use crate::core::mpv::PlayerCommand;
use crate::platform::win32::WindowAction;
use crate::platform::{overlay as platform, win32};

/// What the overlay's controls do beyond the window itself.
pub struct Callbacks {
    /// Called once the overlay has its window and GPU device, or failed to get them.
    pub created: Box<dyn FnOnce()>,
    /// Controls the player.
    pub send: Box<dyn Fn(PlayerCommand)>,
    /// Gets the index of a plugin's button.
    pub plugin_click: Box<dyn Fn(usize)>,
    /// Gets the index of the menu row that was picked.
    pub menu_pick: Box<dyn Fn(usize)>,
    /// Gets the fraction of the seekbar the pointer is over.
    pub preview: Box<dyn Fn(f64)>,
    /// Toggles the watch history overlay.
    pub history_toggle: Box<dyn Fn()>,
    /// Opens the history entry at this index.
    pub history_pick: Box<dyn Fn(usize)>,
    /// Removes the history entry at this index.
    pub history_remove: Box<dyn Fn(usize)>,
    /// Hovers the history entry at this index (used for stream prefetching).
    pub history_hover: Box<dyn Fn(usize)>,
    /// Opens the edit modal for the history entry at this index.
    pub history_edit: Box<dyn Fn(usize)>,
    /// Moves the history entry at this index to Personal History.
    pub history_move_personal: Box<dyn Fn(usize)>,
    /// Toggles Private Mode inside Personal History.
    pub history_toggle_private_mode: Box<dyn Fn()>,
    /// Clears cached segments for the history item at this index.
    pub history_clear_cache: Box<dyn Fn(usize)>,
    /// Clears all persisted video segment caches.
    pub history_clear_all_cache: Box<dyn Fn()>,
    /// Closes the History / Personal History overlay.
    pub history_close: Box<dyn Fn()>,
    /// Picks a Smart Search result.
    pub search_pick: Box<dyn Fn(usize)>,
    /// Closes Smart Search.
    pub search_close: Box<dyn Fn()>,
    /// Picks a Channel Videos result.
    pub channel_pick: Box<dyn Fn(usize)>,
    /// Hovers a Channel Videos result.
    pub channel_hover: Box<dyn Fn(usize)>,
    /// Closes Channel Videos.
    pub channel_close: Box<dyn Fn()>,
    pub saved_channel_add: Box<dyn Fn()>,
    pub saved_channel_remove: Box<dyn Fn(usize)>,
    pub saved_channel_pick: Box<dyn Fn(usize)>,
    pub save_video_channel: Box<dyn Fn(usize, bool)>,
    /// Closes the Password prompt.
    pub password_close: Box<dyn Fn()>,
    /// Picks a custom thumbnail image for the item being edited.
    pub edit_pick_thumb: Box<dyn Fn()>,
    /// Resets the thumbnail for the item being edited.
    pub edit_reset_thumb: Box<dyn Fn()>,
    /// Saves edits to the history item.
    pub edit_save: Box<dyn Fn()>,
    /// Cancels editing the history item.
    pub edit_cancel: Box<dyn Fn()>,
    /// Toggles the Accounts overlay.
    pub accounts_toggle: Box<dyn Fn()>,
    /// Signs in or out of a platform row (0=YouTube, 1=Twitch, 2=Kick).
    pub account_action: Box<dyn Fn(usize)>,
    /// Pins or unpins a platform's background watch-time tracker (0=YouTube, 1=Twitch, 2=Kick).
    pub account_pin: Box<dyn Fn(usize)>,
    /// Toggles auto-claiming channel points.
    pub toggle_auto_claim: Box<dyn Fn()>,
    /// Closes the Accounts overlay.
    pub accounts_close: Box<dyn Fn()>,
    /// Closes the Options overlay.
    pub options_close: Box<dyn Fn()>,
    /// Adjusts forward buffer duration by delta seconds.
    pub options_buffer_forward: Box<dyn Fn(i32)>,
    /// Adjusts backward buffer duration by delta seconds.
    pub options_buffer_backward: Box<dyn Fn(i32)>,
    /// Toggles Full vs Minimal profile badge banners.
    pub options_toggle_minimal_badges: Box<dyn Fn()>,
    /// Toggles the silent looping Laterna intro video on launch.
    pub options_toggle_intro: Box<dyn Fn()>,
    pub options_toggle_sponsors: Box<dyn Fn()>,
    pub options_toggle_ads: Box<dyn Fn()>,
    /// Offers the qualities to download, or shows the running download.
    pub download_menu_open: Box<dyn Fn()>,
    /// Downloads the quality of that row.
    pub download_pick: Box<dyn Fn(usize)>,
    /// Pauses or continues a download.
    pub download_pause: Box<dyn Fn(usize)>,
    /// Cancels, retries or shows a download, whichever applies.
    pub download_action: Box<dyn Fn(usize)>,
    /// Removes the downloads that are over from the panel.
    pub downloads_clear: Box<dyn Fn()>,
    pub downloads_close: Box<dyn Fn()>,
    /// Goes back to the default download folder.
    pub download_folder_reset: Box<dyn Fn()>,
    /// Takes a screenshot of the current video.
    pub take_screenshot: Box<dyn Fn()>,
    /// Goes back to the default screenshot folder.
    pub screenshot_folder_reset: Box<dyn Fn()>,
    /// Focuses one of the channel input fields (1=Twitch, 2=Kick).
    pub options_focus_input: Box<dyn Fn(i32)>,
    /// Adds the typed channel to Twitch (0) or Kick (1) watch order.
    pub options_add_channel: Box<dyn Fn(i32)>,
    /// Reorders a channel from `from_index` to `to_index` in Twitch (0) or Kick (1) watch order.
    pub options_reorder_channel: Box<dyn Fn(i32, usize, usize)>,
    /// Removes a channel at `index` from Twitch (0) or Kick (1) watch order.
    pub options_remove_channel: Box<dyn Fn(i32, usize)>,
    /// Toggles the Points History view inside Options.
    pub options_toggle_history: Box<dyn Fn()>,
    /// Adds a channel from Points History back into its watch order.
    pub options_add_from_history: Box<dyn Fn(i32, String)>,
}

pub struct Overlay {
    component: OverlayWindow,
    hud: Rc<Hud>,
}

impl Overlay {
    /// Sets up Slint and the overlay above `host`. Its window only gets created once the event loop
    /// runs.
    pub fn create(host: HWND, callbacks: Callbacks) -> Result<Self, PlatformError> {
        let Callbacks {
            created,
            send,
            plugin_click,
            menu_pick,
            preview,
            history_toggle,
            history_pick,
            history_remove,
            history_hover,
            history_edit,
            history_move_personal,
            history_toggle_private_mode,
            history_clear_cache,
            history_clear_all_cache,
            history_close,
            search_pick,
            search_close,
            channel_pick,
            channel_hover,
            channel_close,
            saved_channel_add,
            saved_channel_remove,
            saved_channel_pick,
            save_video_channel,
            password_close,
            edit_pick_thumb,
            edit_reset_thumb,
            edit_save,
            edit_cancel,
            accounts_toggle,
            account_action,
            account_pin,
            toggle_auto_claim,
            accounts_close,
            options_close,
            options_buffer_forward,
            options_buffer_backward,
            options_toggle_minimal_badges,
            options_toggle_intro,
            options_toggle_sponsors,
            options_toggle_ads,
            download_menu_open,
            download_pick,
            download_pause,
            download_action,
            downloads_clear,
            downloads_close,
            download_folder_reset,
            take_screenshot,
            screenshot_folder_reset,
            options_focus_input,
            options_add_channel,
            options_reorder_channel,
            options_remove_channel,
            options_toggle_history,
            options_add_from_history,
        } = callbacks;
        let bounds = win32::overlay_bounds(host);
        let owner = host.0 as isize;
        BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("skia".into())
            .require_d3d()
            .with_winit_window_attributes_hook(move |attributes| {
                let attributes = attributes
                    .with_active(false)
                    .with_owner_window(owner)
                    // winit's OLE drop target would keep WM_DROPFILES from arriving.
                    .with_drag_and_drop(false);
                match bounds {
                    Some(rect) => {
                        attributes.with_position(PhysicalPosition::new(rect.left, rect.top))
                    }
                    None => attributes,
                }
            })
            .select()?;

        let component = OverlayWindow::new()?;
        use crate::config::{self, Shortcut};
        let shortcut = |action| config::get().shortcut_label(action).into();
        component.set_history_shortcut(shortcut(Shortcut::History));
        component.set_personal_history_shortcut(shortcut(Shortcut::PersonalHistory));
        component.set_search_shortcut(shortcut(Shortcut::Search));
        component.set_channel_videos_shortcut(shortcut(Shortcut::ChannelVideos));
        component.set_youtube_channels_shortcut(shortcut(Shortcut::YouTubeChannels));
        component.set_accounts_shortcut(shortcut(Shortcut::Accounts));
        component.set_options_shortcut(shortcut(Shortcut::Options));
        component.set_downloads_shortcut(shortcut(Shortcut::Downloads));
        let confirm = config::get().menu_shortcut_label(Shortcut::MenuConfirm);
        let close = config::get().menu_shortcut_label(Shortcut::MenuClose);
        let hint = match (confirm.is_empty(), close.is_empty()) {
            (false, false) => format!("{confirm} to confirm · {close} to cancel"),
            (false, true) => format!("{confirm} to confirm"),
            (true, false) => format!("{close} to cancel"),
            (true, true) => String::new(),
        };
        component.set_password_shortcut_hint(hint.into());
        if let Some(rect) = bounds {
            // Without a size of its own, the window would first appear at its preferred size.
            component.window().set_size(PhysicalSize::new(
                (rect.right - rect.left) as u32,
                (rect.bottom - rect.top) as u32,
            ));
        }
        component.window().on_close_requested(move || {
            win32::request_close(host);
            CloseRequestResponse::KeepWindowShown
        });
        request_moves(&component, host);
        // Posted, as the overlay must not be resized, and no modal loop run, while Slint is
        // handling one of its events.
        component
            .on_toggle_fullscreen(move || win32::request(host, WindowAction::ToggleFullscreen));
        component.on_toggle_pip(move || win32::request(host, WindowAction::TogglePip));
        component.on_minimize_window(move || win32::request(host, WindowAction::Minimize));
        component.on_toggle_maximize(move || win32::request(host, WindowAction::ToggleMaximize));
        component.on_open_file(move || win32::request(host, WindowAction::OpenFile));
        component.on_close_window(move || win32::request_close(host));
        component.on_plugin_button_clicked(move |index| {
            if let Ok(index) = usize::try_from(index) {
                plugin_click(index);
            }
        });
        component.on_menu_picked(move |index| {
            if let Ok(index) = usize::try_from(index) {
                menu_pick(index);
            }
        });
        component.on_seek_hovered(move |fraction| preview(f64::from(fraction)));
        component.on_toggle_history(history_toggle);
        component.on_history_picked(move |index| {
            if let Ok(index) = usize::try_from(index) {
                history_pick(index);
            }
        });
        component.on_history_removed(move |index| {
            if let Ok(index) = usize::try_from(index) {
                history_remove(index);
            }
        });
        component.on_history_hovered(move |index| {
            if let Ok(index) = usize::try_from(index) {
                history_hover(index);
            }
        });
        component.on_history_edited(move |index| {
            if let Ok(index) = usize::try_from(index) {
                history_edit(index);
            }
        });
        component.on_history_moved_personal(move |index| {
            if let Ok(index) = usize::try_from(index) {
                history_move_personal(index);
            }
        });
        component.on_history_toggle_private_mode(history_toggle_private_mode);
        component.on_history_clear_cache(move |index| {
            if let Ok(index) = usize::try_from(index) {
                history_clear_cache(index);
            }
        });
        component.on_history_clear_all_cache(history_clear_all_cache);
        component.on_history_closed(history_close);
        component.on_search_picked(move |index| {
            if let Ok(index) = usize::try_from(index) {
                search_pick(index);
            }
        });
        component.on_search_closed(search_close);
        component.on_channel_picked(move |index| {
            if let Ok(index) = usize::try_from(index) {
                channel_pick(index);
            }
        });
        component.on_channel_hovered(move |index| {
            if let Ok(index) = usize::try_from(index) {
                channel_hover(index);
            }
        });
        component.on_channel_closed(channel_close);
        component.on_saved_channel_add(saved_channel_add);
        component.on_saved_channel_remove(move |index| {
            if let Ok(index) = usize::try_from(index) {
                saved_channel_remove(index);
            }
        });
        component.on_saved_channel_pick(move |index| {
            if let Ok(index) = usize::try_from(index) {
                saved_channel_pick(index);
            }
        });
        component.on_save_video_channel(move |index, from_search| {
            if let Ok(index) = usize::try_from(index) {
                save_video_channel(index, from_search);
            }
        });
        component.on_password_closed(password_close);
        component.on_edit_pick_thumb(edit_pick_thumb);
        component.on_edit_reset_thumb(edit_reset_thumb);
        component.on_edit_save(edit_save);
        component.on_edit_cancel(edit_cancel);
        component.on_toggle_accounts(accounts_toggle);
        component.on_account_action(move |index| {
            if let Ok(index) = usize::try_from(index) {
                account_action(index);
            }
        });
        component.on_account_pin(move |index| {
            if let Ok(index) = usize::try_from(index) {
                account_pin(index);
            }
        });
        component.on_toggle_auto_claim(toggle_auto_claim);
        component.on_accounts_closed(accounts_close);
        component.on_options_closed(options_close);
        component.on_options_buffer_forward(options_buffer_forward);
        component.on_options_buffer_backward(options_buffer_backward);
        component.on_options_toggle_minimal_badges(options_toggle_minimal_badges);
        component.on_options_toggle_intro(options_toggle_intro);
        component.on_options_toggle_sponsors(options_toggle_sponsors);
        component.on_options_toggle_ads(options_toggle_ads);
        component.on_download_clicked(download_menu_open);
        component.on_download_picked(move |index| {
            if let Ok(index) = usize::try_from(index) {
                download_pick(index);
            }
        });
        component.on_download_pause(move |index| {
            if let Ok(index) = usize::try_from(index) {
                download_pause(index);
            }
        });
        component.on_download_action(move |index| {
            if let Ok(index) = usize::try_from(index) {
                download_action(index);
            }
        });
        component.on_downloads_clear(downloads_clear);
        component.on_downloads_closed(downloads_close);
        component.on_download_folder_reset(download_folder_reset);
        component.on_download_folder_change(move || {
            win32::request(host, WindowAction::PickDownloadFolder);
        });
        component.on_take_screenshot(take_screenshot);
        component.on_screenshot_folder_reset(screenshot_folder_reset);
        component.on_screenshot_folder_change(move || {
            win32::request(host, WindowAction::PickScreenshotFolder);
        });
        component.on_quit_answered(move |answer| {
            let answer = match answer {
                1 => win32::Answer::Tray,
                2 => win32::Answer::Quit,
                _ => win32::Answer::Stay,
            };
            win32::answer_quit(host, answer);
        });
        component.on_options_focus_input(options_focus_input);
        component.on_options_add_channel(options_add_channel);
        component.on_options_reorder_channel(move |site, from, to| {
            if let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to)) {
                options_reorder_channel(site, from, to);
            }
        });
        component.on_options_remove_channel(move |site, index| {
            if let Ok(index) = usize::try_from(index) {
                options_remove_channel(site, index);
            }
        });
        component.on_options_toggle_history(options_toggle_history);
        component.on_options_add_from_history(move |site, channel| {
            options_add_from_history(site, channel.to_string());
        });
        let hud = Hud::create(&component, send);
        hud.set_window_mode(win32::window_mode(host));
        attach_when_created(&component, host, created)?;
        component.show()?;
        Ok(Self { component, hud })
    }

    pub fn hud(&self) -> &Hud {
        &self.hud
    }

    /// Tells Slint that the button is up. The system's move loop swallowed the real release.
    pub fn release_pointer(&self, host: HWND) {
        // Outside the window, so that the end of a drag doesn't count as a click. This has to come
        // first: the real message below would release inside the window.
        let released = WindowEvent::PointerReleased {
            position: LogicalPosition::new(-1.0, -1.0),
            button: PointerEventButton::Left,
        };
        if let Err(err) = self.component.window().dispatch_event_with_result(released) {
            warn!(%err, "could not release the pointer after a drag");
        }
        win32::release_overlay_button(host);
        // The host got all the movement so far.
        self.hud.wake();
    }

    /// Takes the window off the screen. Call before destroying the host, which owns it.
    pub fn close(&self, host: HWND) {
        platform::detach(host);
        if let Err(err) = self.component.hide() {
            error!(%err, "could not hide the overlay");
        }
    }
}

/// Asks the host to move once the pointer is dragged beyond the system's threshold.
fn request_moves(component: &OverlayWindow, host: HWND) {
    let window = component.as_weak();
    component.on_pointer_dragged(move |dx, dy| {
        let Some(component) = window.upgrade() else {
            return;
        };
        let scale = component.window().scale_factor();
        let (limit_x, limit_y) = win32::drag_threshold(host);
        if (dx * scale).abs() > limit_x as f32 || (dy * scale).abs() > limit_y as f32 {
            // The move loop is modal, so it must not start in here, inside a Slint callback.
            win32::request_move(host);
        }
    });
}

/// Slint creates the GPU device along with the window, so both exist when `created` is called.
fn attach_when_created(
    component: &OverlayWindow,
    host: HWND,
    created: Box<dyn FnOnce()>,
) -> Result<(), PlatformError> {
    let window = component.as_weak();
    slint::spawn_local(async move {
        let Some(component) = window.upgrade() else {
            return;
        };
        match component.window().winit_window().await {
            Ok(window) => attach(&window, host),
            Err(err) => error!(%err, "the overlay window wasn't created"),
        }
        created();
    })
    .map_err(|err| PlatformError::Other(err.to_string()))?;
    Ok(())
}

fn attach(window: &WinitWindow, host: HWND) {
    match window.window_handle().map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => {
            platform::attach(host, HWND(handle.hwnd.get() as *mut c_void));
        }
        Ok(other) => error!(?other, "the overlay isn't a Win32 window"),
        Err(err) => error!(%err, "the overlay has no window handle"),
    }
}

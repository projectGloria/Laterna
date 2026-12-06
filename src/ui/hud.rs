//! The controls over the video: what they show, and when they hide.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use slint::platform::WindowEvent;
use slint::winit_030::winit::event::WindowEvent as WinitEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{
    ComponentHandle, Image, LogicalPosition, ModelRc, SharedString, Timer, TimerMode, VecModel,
};
use tracing::{debug, warn};

use super::generated::{HistoryItem, MenuRow, OverlayWindow};
use crate::core::mpv::{PlayerCommand, RepeatMode};
use crate::platform::win32::{self, WindowMode};
use crate::stream::Site;

const IDLE_TIMEOUT: Duration = Duration::from_secs(2);
/// Short grace period before fading out after the cursor leaves the window.
const LEAVE_TIMEOUT: Duration = Duration::from_millis(600);
/// How long a toast stays at most, as plugins ask for longer ones.
const TOAST_LIMIT: Duration = Duration::from_secs(10);
/// How long "Resumed at …" stays.
const RESUMED_TIMEOUT: Duration = Duration::from_secs(5);
/// How long "YouTube opened" stays before hiding.
const OPENED_TIMEOUT: Duration = Duration::from_millis(1600);
/// How long "Failed to open …" stays before hiding.
const FAILED_TIMEOUT: Duration = Duration::from_millis(3500);
/// What one notch of the mouse wheel changes the volume by.
const VOLUME_PER_NOTCH: f64 = 5.0;
/// Slint's distance for one notch.
const NOTCH: f32 = 60.0;

/// Holds the playback state while the HUD is hidden, so that nothing has to be repainted then.
pub struct Hud {
    component: slint::Weak<OverlayWindow>,
    send: Box<dyn Fn(PlayerCommand)>,
    idle: Timer,
    /// Short delay before hiding after the cursor leaves the window.
    leave: Timer,
    /// Hides "Resumed at …".
    resumed: Timer,
    /// Hides the toast.
    toast: Timer,
    /// Hides the link-status card after "Opened" or "Failed".
    loading_timer: Timer,
    /// The last known cursor position on the screen.
    cursor: Cell<Option<(i32, i32)>>,
    position: Cell<Option<f64>>,
    duration: Cell<Option<f64>>,
    paused: Cell<bool>,
    speed: Cell<f64>,
    history_model: RefCell<Option<Rc<VecModel<HistoryItem>>>>,
}

impl Hud {
    pub fn create(component: &OverlayWindow, send: Box<dyn Fn(PlayerCommand)>) -> Rc<Self> {
        let hud = Rc::new(Self {
            component: component.as_weak(),
            send,
            idle: Timer::default(),
            leave: Timer::default(),
            resumed: Timer::default(),
            toast: Timer::default(),
            loading_timer: Timer::default(),
            cursor: Cell::new(None),
            position: Cell::new(None),
            duration: Cell::new(None),
            paused: Cell::new(false),
            speed: Cell::new(1.0),
            history_model: RefCell::new(None),
        });

        let weak = Rc::downgrade(&hud);
        hud.idle.start(TimerMode::Repeated, IDLE_TIMEOUT, move || {
            if let Some(hud) = weak.upgrade() {
                hud.hide();
            }
        });

        // Called before Slint handles the event, so the cursor reappears with the first movement.
        let weak = Rc::downgrade(&hud);
        component.window().on_winit_window_event(move |_, event| {
            if let Some(hud) = weak.upgrade() {
                match event {
                    WinitEvent::CursorMoved { .. } => hud.on_cursor_moved(),
                    WinitEvent::CursorLeft { .. } => hud.on_cursor_left(),
                    // Shows the volume that the wheel changes.
                    WinitEvent::MouseWheel { .. } => hud.wake(),
                    // Only keeps the HUD from hiding. Showing it here would put it under a click
                    // that was meant for the video.
                    WinitEvent::MouseInput { .. } if hud.idle.running() => {
                        hud.leave.stop();
                        hud.idle.restart();
                    }
                    _ => {}
                }
            }
            EventResult::Propagate
        });

        let weak = Rc::downgrade(&hud);
        component.on_toggle_pause(move || {
            if let Some(hud) = weak.upgrade() {
                (hud.send)(PlayerCommand::TogglePause);
            }
        });
        let weak = Rc::downgrade(&hud);
        component.on_seek_to(move |seconds| {
            if let Some(hud) = weak.upgrade() {
                // Shown at once, instead of going back to the old position until mpv gets there.
                hud.set_position(Some(f64::from(seconds)));
                (hud.send)(PlayerCommand::SeekAbsolute(f64::from(seconds)));
            }
        });
        let weak = Rc::downgrade(&hud);
        component.on_toggle_mute(move || {
            if let Some(hud) = weak.upgrade() {
                (hud.send)(PlayerCommand::ToggleMute);
            }
        });
        let weak = Rc::downgrade(&hud);
        component.on_set_volume(move |volume| {
            if let Some(hud) = weak.upgrade() {
                (hud.send)(PlayerCommand::SetVolume(f64::from(volume)));
            }
        });
        let weak = Rc::downgrade(&hud);
        component.on_volume_scrolled(move |delta| {
            if let Some(hud) = weak.upgrade() {
                let change = f64::from(delta / NOTCH) * VOLUME_PER_NOTCH;
                (hud.send)(PlayerCommand::AdjustVolume(change));
            }
        });
        let weak = Rc::downgrade(&hud);
        component.on_start_over(move || {
            if let Some(hud) = weak.upgrade() {
                hud.hide_resumed();
                hud.set_position(Some(0.0));
                (hud.send)(PlayerCommand::SeekAbsolute(0.0));
            }
        });
        let weak = Rc::downgrade(&hud);
        component.on_playlist_prev(move || {
            if let Some(hud) = weak.upgrade() {
                (hud.send)(PlayerCommand::PlaylistPrev);
            }
        });
        let weak = Rc::downgrade(&hud);
        component.on_playlist_next(move || {
            if let Some(hud) = weak.upgrade() {
                (hud.send)(PlayerCommand::PlaylistNext);
            }
        });
        let weak = Rc::downgrade(&hud);
        component.on_cycle_repeat(move || {
            if let Some(hud) = weak.upgrade() {
                (hud.send)(PlayerCommand::CycleRepeat);
            }
        });
        let weak = Rc::downgrade(&hud);
        component.on_cycle_speed(move || {
            if let Some(hud) = weak.upgrade() {
                let next = next_speed(hud.speed.get());
                (hud.send)(PlayerCommand::SetSpeed(next));
            }
        });
        let weak = Rc::downgrade(&hud);
        component.on_reset_speed(move || {
            if let Some(hud) = weak.upgrade() {
                (hud.send)(PlayerCommand::SetSpeed(1.0));
            }
        });
        component.on_format_time(|seconds| format_time(seconds).into());
        hud
    }

    // Unlike the position, these rarely change, so they are set even while the HUD is hidden.

    pub fn set_volume(&self, volume: f64) {
        if let Some(component) = self.component.upgrade() {
            component.set_volume(volume as f32);
        }
    }

    pub fn set_muted(&self, muted: bool) {
        if let Some(component) = self.component.upgrade() {
            component.set_muted(muted);
        }
    }

    pub fn set_title(&self, title: String) {
        if let Some(component) = self.component.upgrade() {
            component.set_file_title(title.into());
        }
    }

    pub fn set_site(&self, site: Site) {
        if let Some(component) = self.component.upgrade() {
            component.set_site_id(site.id());
        }
    }

    pub fn show_loading(&self, site: Site, label: &str) {
        self.loading_timer.stop();
        if let Some(component) = self.component.upgrade() {
            component.set_loading_site(site.id());
            component.set_loading_state(1);
            component.set_loading_text(label.into());
            component.set_loading_visible(true);
        }
    }

    pub fn show_loading_opened(&self, site: Site, label: &str) {
        let Some(component) = self.component.upgrade() else {
            return;
        };
        component.set_loading_site(site.id());
        component.set_loading_state(2);
        component.set_loading_text(label.into());
        component.set_loading_visible(true);
        let weak = self.component.clone();
        self.loading_timer
            .start(TimerMode::SingleShot, OPENED_TIMEOUT, move || {
                if let Some(component) = weak.upgrade() {
                    component.set_loading_visible(false);
                }
            });
    }

    pub fn show_loading_failed(&self, site: Site, label: &str) {
        let Some(component) = self.component.upgrade() else {
            return;
        };
        component.set_loading_site(site.id());
        component.set_loading_state(3);
        component.set_loading_text(label.into());
        component.set_loading_visible(true);
        let weak = self.component.clone();
        self.loading_timer
            .start(TimerMode::SingleShot, FAILED_TIMEOUT, move || {
                if let Some(component) = weak.upgrade() {
                    component.set_loading_visible(false);
                }
            });
    }

    pub fn hide_loading(&self) {
        self.loading_timer.stop();
        if let Some(component) = self.component.upgrade() {
            component.set_loading_visible(false);
        }
    }

    pub fn set_quality_label(&self, label: String) {
        if let Some(component) = self.component.upgrade() {
            component.set_quality_label(label.into());
        }
    }

    pub fn set_speed(&self, speed: f64) {
        self.speed.set(speed);
        if let Some(component) = self.component.upgrade() {
            component.set_speed_label(format_speed(speed).into());
            component.set_speed_active((speed - 1.0).abs() > 0.01);
        }
    }

    pub fn set_repeat(&self, mode: RepeatMode) {
        if let Some(component) = self.component.upgrade() {
            component.set_repeat_mode(mode.as_i32());
        }
    }

    pub fn set_cache_duration(&self, seconds: Option<f64>) {
        if let Some(component) = self.component.upgrade() {
            let text = seconds.map(format_cache).unwrap_or_default();
            component.set_cache_text(text.into());
            component.set_cache_duration(seconds.unwrap_or(0.0).max(0.0) as f32);
        }
    }

    pub fn set_has_playlist(&self, has_playlist: bool) {
        if let Some(component) = self.component.upgrade() {
            component.set_has_playlist(has_playlist);
        }
    }

    pub fn set_window_mode(&self, mode: WindowMode) {
        if let Some(component) = self.component.upgrade() {
            component.set_fullscreen(mode.fullscreen);
            component.set_pip(mode.pip);
            component.set_window_maximized(mode.maximized);
        }
    }

    /// Offers to start over for a while, whether or not the rest of the HUD is showing.
    pub fn show_resumed(&self, position: f64) {
        let Some(component) = self.component.upgrade() else {
            return;
        };
        component.set_resumed_text(format!("Resumed at {}", format_time(position as f32)).into());
        component.set_resumed_visible(true);
        let weak = self.component.clone();
        self.resumed
            .start(TimerMode::SingleShot, RESUMED_TIMEOUT, move || {
                if let Some(component) = weak.upgrade() {
                    component.set_resumed_visible(false);
                }
            });
    }

    /// Shows a plugin's message, in place of the one before.
    pub fn show_toast(&self, text: &str, duration: Duration) {
        let Some(component) = self.component.upgrade() else {
            return;
        };
        component.set_toast_text(text.into());
        component.set_toast_visible(true);
        let weak = self.component.clone();
        self.toast.start(
            TimerMode::SingleShot,
            duration.min(TOAST_LIMIT),
            move || {
                if let Some(component) = weak.upgrade() {
                    component.set_toast_visible(false);
                }
            },
        );
    }

    pub fn set_plugin_buttons(&self, labels: Vec<SharedString>) {
        if let Some(component) = self.component.upgrade() {
            component.set_plugin_buttons(ModelRc::new(VecModel::from(labels)));
        }
    }

    /// Hides the toast at once, if it is showing.
    pub fn hide_toast(&self) {
        self.toast.stop();
        if let Some(component) = self.component.upgrade() {
            component.set_toast_visible(false);
        }
    }

    /// The menu's rows. An empty menu closes, and its button goes away.
    pub fn set_menu(&self, rows: Vec<MenuRow>) {
        if let Some(component) = self.component.upgrade() {
            if rows.is_empty() {
                component.set_menu_open(false);
            }
            component.set_menu_rows(ModelRc::new(VecModel::from(rows)));
        }
    }

    pub fn is_history_open(&self) -> bool {
        self.component
            .upgrade()
            .is_some_and(|component| component.get_history_open())
    }

    pub fn set_history(&self, items: Vec<HistoryItem>) {
        if let Some(component) = self.component.upgrade() {
            let model = Rc::new(VecModel::from(items));
            self.history_model.replace(Some(Rc::clone(&model)));
            component.set_history_items(ModelRc::from(model));
        }
    }

    pub fn update_history_item(&self, index: usize, item: HistoryItem) {
        if let Some(model) = self.history_model.borrow().as_ref() {
            slint::Model::set_row_data(model.as_ref(), index, item);
        }
    }

    pub fn set_history_open(&self, open: bool) {
        if let Some(component) = self.component.upgrade() {
            if open {
                component.set_menu_open(false);
            }
            component.set_history_open(open);
        }
    }

    pub fn close_popups(&self) {
        if let Some(component) = self.component.upgrade() {
            component.set_history_open(false);
            component.set_menu_open(false);
        }
    }

    /// The seekbar's preview, or none while it is being made.
    pub fn set_preview(&self, image: Option<Image>) {
        if let Some(component) = self.component.upgrade() {
            component.set_preview_ready(image.is_some());
            if let Some(image) = image {
                component.set_preview_image(image);
            }
        }
    }

    pub fn hide_resumed(&self) {
        self.resumed.stop();
        if let Some(component) = self.component.upgrade() {
            component.set_resumed_visible(false);
        }
    }

    pub fn set_position(&self, position: Option<f64>) {
        self.position.set(position);
        self.update();
    }

    pub fn set_duration(&self, duration: Option<f64>) {
        self.duration.set(duration);
        self.update();
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.set(paused);
        self.update();
    }

    /// Shows the HUD and the cursor until the mouse has been idle for a while.
    pub fn wake(&self) {
        self.leave.stop();
        self.idle.restart();
        let Some(component) = self.component.upgrade() else {
            return;
        };
        if !component.get_hud_visible() {
            debug!("showing the HUD");
            component.set_hud_visible(true);
            self.update();
            (self.send)(PlayerCommand::RefreshTimePos);
        }
    }

    fn on_cursor_left(self: &Rc<Self>) {
        let Some(component) = self.component.upgrade() else {
            return;
        };
        if component.get_hud_visible() {
            let weak = Rc::downgrade(self);
            self.leave
                .start(TimerMode::SingleShot, LEAVE_TIMEOUT, move || {
                    if let Some(hud) = weak.upgrade() {
                        hud.hide();
                    }
                });
        }
    }

    /// The overlay also gets told about movement when it is the one that moved, for example into
    /// fullscreen, and by `hide`.
    fn on_cursor_moved(&self) {
        let cursor = win32::cursor_position();
        if cursor.is_none() || self.cursor.replace(cursor) != cursor {
            self.wake();
        }
    }

    fn hide(&self) {
        let Some(component) = self.component.upgrade() else {
            return;
        };
        // Not in the middle of dragging the seekbar or the window, nor while a popup is open.
        if component.get_pressed() || component.get_menu_open() || component.get_history_open() {
            return;
        }
        self.idle.stop();
        self.leave.stop();
        debug!("hiding the HUD");
        component.set_hud_visible(false);
        if component.get_pointer_inside() {
            // Slint only updates the cursor when it handles a pointer event.
            let moved = WindowEvent::PointerMoved {
                position: LogicalPosition::new(
                    component.get_pointer_x(),
                    component.get_pointer_y(),
                ),
            };
            if let Err(err) = component.window().dispatch_event_with_result(moved) {
                warn!(%err, "could not hide the cursor");
            }
        }
    }

    fn update(&self) {
        let Some(component) = self.component.upgrade() else {
            return;
        };
        if !component.get_hud_visible() {
            return;
        }
        let position = self.position.get();
        component.set_position(position.unwrap_or(0.0) as f32);
        component.set_duration(self.duration.get().unwrap_or(0.0) as f32);
        // Without a file, mpv isn't paused either.
        component.set_playing(position.is_some() && !self.paused.get());
    }
}

pub fn format_quality(width: u32, height: u32) -> String {
    if width == 0 || height == 0 {
        return String::new();
    }
    let long = width.max(height);
    let short = width.min(height);
    if long >= 3600 || short >= 2000 {
        "4K".into()
    } else if long >= 2400 || short >= 1400 {
        "2K".into()
    } else if long >= 1800 || short >= 1000 {
        "1080p".into()
    } else if long >= 1200 || short >= 700 {
        "720p".into()
    } else {
        format!("{short}p")
    }
}

const SPEED_PRESETS: &[f64] = &[0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];

fn next_speed(current: f64) -> f64 {
    SPEED_PRESETS
        .iter()
        .copied()
        .find(|&preset| preset > current + 0.01)
        .unwrap_or(SPEED_PRESETS[0])
}

fn format_speed(speed: f64) -> String {
    let rounded = (speed * 100.0).round() / 100.0;
    if (rounded - rounded.round()).abs() < 0.005 {
        format!("{}×", rounded.round() as i64)
    } else if ((rounded * 10.0) - (rounded * 10.0).round()).abs() < 0.05 {
        format!("{rounded:.1}×")
    } else {
        format!("{rounded:.2}×")
    }
}

fn format_cache(seconds: f64) -> String {
    let total = seconds.max(0.0).floor() as u64;
    let mins = total / 60;
    let secs = total % 60;
    if mins > 0 {
        format!("Cache: {mins}m {secs:02}s")
    } else {
        format!("Cache: {secs}s")
    }
}

pub fn format_time(seconds: f32) -> String {
    let seconds = seconds.max(0.0) as u32;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_show_hours_only_when_needed() {
        assert_eq!(format_time(-0.1), "0:00");
        assert_eq!(format_time(59.99), "0:59");
        assert_eq!(format_time(754.0), "12:34");
        assert_eq!(format_time(3600.0), "1:00:00");
        assert_eq!(format_time(36_061.0), "10:01:01");
    }

    #[test]
    fn quality_labels_match_standard_tiers() {
        assert_eq!(format_quality(0, 0), "");
        assert_eq!(format_quality(3840, 2160), "4K");
        assert_eq!(format_quality(3840, 1600), "4K");
        assert_eq!(format_quality(2560, 1440), "2K");
        assert_eq!(format_quality(1920, 1080), "1080p");
        assert_eq!(format_quality(1080, 1920), "1080p");
        assert_eq!(format_quality(1920, 800), "1080p");
        assert_eq!(format_quality(1280, 720), "720p");
        assert_eq!(format_quality(854, 480), "480p");
        assert_eq!(format_quality(640, 360), "360p");
    }

    #[test]
    fn speed_and_cache_labels_format_cleanly() {
        assert_eq!(format_speed(1.0), "1×");
        assert_eq!(format_speed(1.5), "1.5×");
        assert_eq!(format_speed(1.25), "1.25×");
        assert_eq!(format_speed(2.0), "2×");
        assert_eq!(next_speed(1.0), 1.25);
        assert_eq!(next_speed(2.0), 0.5);
        assert_eq!(format_cache(0.0), "Cache: 0s");
        assert_eq!(format_cache(45.9), "Cache: 45s");
        assert_eq!(format_cache(125.4), "Cache: 2m 05s");
    }
}

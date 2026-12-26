//! The controls over the video: what they show, and when they hide.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::platform::WindowEvent;
use slint::winit_030::winit::event::{ElementState, WindowEvent as WinitEvent};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{
    ComponentHandle, Image, LogicalPosition, Model, ModelRc, SharedString, Timer, TimerMode,
    VecModel,
};
use tracing::{debug, warn};

use super::generated::{
    AccountRow, CacheRange, DownloadRow, HistoryItem, MenuRow, OverlayWindow, SavedChannelRow,
    SessionPointsItem, UserBadgeItem, WatchChannelRow,
};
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
/// Centered Play/Pause and Speed indicator animation duration.
const INDICATOR_DURATION: Duration = Duration::from_millis(600);
/// Frame interval (~60 fps) for the centered indicator animation.
const INDICATOR_FRAME: Duration = Duration::from_millis(16);
/// How often the slow badge pulses are redrawn. Each step repaints the overlay above the video,
/// and connecting can take minutes.
const PULSE_FRAME: Duration = Duration::from_millis(66);
/// Slint's distance for one notch.
const NOTCH: f32 = 60.0;
/// After this long, turning the wheel again may take the volume beyond 100.
const WHEEL_PAUSE: Duration = Duration::from_millis(400);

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
    /// Drives the centered Play/Pause and Speed indicator animation.
    indicator_timer: Rc<Timer>,
    /// Drives the bottom-right auto-watch reveal & pulse animation.
    badge_reveal_timer: Rc<Timer>,
    /// Drives smooth pulsing for connecting minimal badges.
    connecting_pulse_timer: Rc<Timer>,
    /// The last known cursor position on the screen.
    cursor: Cell<Option<(i32, i32)>>,
    position: Cell<Option<f64>>,
    duration: Cell<Option<f64>>,
    paused: Cell<bool>,
    speed: Cell<f64>,
    /// mpv reports these twice a second; they are shown only while the HUD is visible.
    cache_duration: Cell<Option<f64>>,
    cache_ranges: RefCell<Vec<(f64, f64)>>,
    /// Whether the cache duration or ranges changed since last given to the component.
    cache_duration_dirty: Cell<bool>,
    cache_ranges_dirty: Cell<bool>,
    history_model: RefCell<Option<Rc<VecModel<HistoryItem>>>>,
    search_model: RefCell<Option<Rc<VecModel<HistoryItem>>>>,
    channel_model: RefCell<Option<Rc<VecModel<HistoryItem>>>>,
    downloads_model: Rc<VecModel<DownloadRow>>,
    /// When the wheel last changed the volume.
    scrolled: Cell<Option<Instant>>,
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
            indicator_timer: Rc::new(Timer::default()),
            badge_reveal_timer: Rc::new(Timer::default()),
            connecting_pulse_timer: Rc::new(Timer::default()),
            cursor: Cell::new(None),
            position: Cell::new(None),
            duration: Cell::new(None),
            paused: Cell::new(false),
            speed: Cell::new(1.0),
            cache_duration: Cell::new(None),
            cache_ranges: RefCell::new(Vec::new()),
            cache_duration_dirty: Cell::new(false),
            cache_ranges_dirty: Cell::new(false),
            history_model: RefCell::new(None),
            search_model: RefCell::new(None),
            channel_model: RefCell::new(None),
            downloads_model: Rc::default(),
            scrolled: Cell::new(None),
        });
        component.set_downloads(ModelRc::from(Rc::clone(&hud.downloads_model)));

        let weak = Rc::downgrade(&hud);
        hud.idle.start(TimerMode::Repeated, IDLE_TIMEOUT, move || {
            if let Some(hud) = weak.upgrade() {
                hud.hide();
            }
        });
        hud.idle.stop();

        // Called before Slint handles the event, so the cursor reappears with the first movement.
        let weak = Rc::downgrade(&hud);
        component.window().on_winit_window_event(move |_, event| {
            if let Some(hud) = weak.upgrade() {
                match event {
                    WinitEvent::CursorMoved { .. } => hud.on_cursor_moved(),
                    WinitEvent::CursorLeft { .. } => hud.on_cursor_left(),
                    WinitEvent::MouseInput {
                        state: ElementState::Pressed,
                        ..
                    } => hud.on_pressed(),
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
                let change = f64::from(delta / NOTCH) * crate::config::get().volume_step;
                let last = hud.scrolled.replace(Some(Instant::now()));
                let may_boost = last.is_none_or(|last| last.elapsed() > WHEEL_PAUSE);
                (hud.send)(PlayerCommand::AdjustVolume { change, may_boost });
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

    pub fn set_owner(&self, name: &str, avatar: Option<Image>) {
        if let Some(component) = self.component.upgrade() {
            component.set_owner_name(name.into());
            component.set_owner_has_avatar(avatar.is_some());
            component.set_owner_avatar(avatar.unwrap_or_default());
        }
    }

    pub fn clear_owner(&self) {
        self.set_owner("", None);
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

    pub fn show_play_pause_indicator(&self, paused: bool) {
        self.show_center_indicator(if paused { 2 } else { 1 }, "");
    }

    pub fn show_speed_indicator(&self, speed: f64, previous: f64) {
        let kind = if (speed - 1.0).abs() < 0.005 {
            5
        } else if speed > previous {
            3
        } else if speed < previous {
            4
        } else if speed >= 1.0 {
            3
        } else {
            4
        };
        self.show_center_indicator(kind, &format_speed(speed));
    }

    fn show_center_indicator(&self, kind: i32, text: &str) {
        self.indicator_timer.stop();
        let Some(component) = self.component.upgrade() else {
            return;
        };
        component.set_indicator_kind(kind);
        component.set_indicator_text(text.into());
        component.set_indicator_progress(0.0);

        let started = Instant::now();
        let weak_comp = self.component.clone();
        let weak_timer = Rc::downgrade(&self.indicator_timer);
        self.indicator_timer
            .start(TimerMode::Repeated, INDICATOR_FRAME, move || {
                let p =
                    (started.elapsed().as_secs_f32() / INDICATOR_DURATION.as_secs_f32()).min(1.0);
                if p >= 1.0 {
                    if let Some(component) = weak_comp.upgrade() {
                        component.set_indicator_kind(0);
                        component.set_indicator_progress(0.0);
                    }
                    if let Some(timer) = weak_timer.upgrade() {
                        timer.stop();
                    }
                    return;
                }
                if let Some(component) = weak_comp.upgrade() {
                    component.set_indicator_progress(p);
                }
            });
    }

    pub fn set_repeat(&self, mode: RepeatMode) {
        if let Some(component) = self.component.upgrade() {
            component.set_repeat_mode(mode.as_i32());
        }
    }

    // Like the position, the cache is only shown in the bars, and changes often: it is kept here
    // while the HUD is hidden, so that the overlay isn't repainted for nothing.
    pub fn set_cache_duration(&self, seconds: Option<f64>) {
        if self.cache_duration.replace(seconds) != seconds {
            self.cache_duration_dirty.set(true);
            self.update();
        }
    }

    pub fn set_cache_ranges(&self, ranges: &[(f64, f64)]) {
        if self.cache_ranges.borrow().as_slice() != ranges {
            *self.cache_ranges.borrow_mut() = ranges.to_vec();
            self.cache_ranges_dirty.set(true);
            self.update();
        }
    }

    /// Marks the sponsored parts of the video on the seekbar.
    pub fn set_sponsor_ranges(&self, ranges: impl Iterator<Item = (f64, f64)>) {
        if let Some(component) = self.component.upgrade() {
            let items: Vec<CacheRange> = ranges
                .map(|(start, end)| CacheRange {
                    start: start as f32,
                    end: end as f32,
                })
                .collect();
            component.set_sponsor_ranges(ModelRc::new(VecModel::from(items)));
        }
    }

    fn apply_cache(&self, component: &OverlayWindow) {
        if self.cache_duration_dirty.replace(false) {
            let seconds = self.cache_duration.get();
            let text = seconds.map(format_cache).unwrap_or_default();
            component.set_cache_text(text.into());
            component.set_cache_duration(seconds.unwrap_or(0.0).max(0.0) as f32);
        }
        if self.cache_ranges_dirty.replace(false) {
            let items: Vec<CacheRange> = self
                .cache_ranges
                .borrow()
                .iter()
                .map(|&(start, end)| CacheRange {
                    start: start as f32,
                    end: end as f32,
                })
                .collect();
            component.set_cache_ranges(ModelRc::new(VecModel::from(items)));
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
                component.set_download_menu_open(false);
            }
            component.set_menu_rows(ModelRc::new(VecModel::from(rows)));
        }
    }

    pub fn set_history(&self, items: Vec<HistoryItem>) {
        if let Some(component) = self.component.upgrade() {
            let model = Rc::new(VecModel::from(items));
            self.history_model.replace(Some(Rc::clone(&model)));
            component.set_history_items(ModelRc::from(model));
        }
    }

    pub fn update_history_item(&self, index: usize, item: HistoryItem) {
        if let Some(model) = self.history_model.borrow().as_ref()
            && index < slint::Model::row_count(model.as_ref())
        {
            slint::Model::set_row_data(model.as_ref(), index, item);
        }
    }

    pub fn set_history_open(&self, open: bool, personal: bool, private_mode: bool) {
        if let Some(component) = self.component.upgrade() {
            if open {
                component.set_menu_open(false);
                component.set_download_menu_open(false);
                component.set_history_is_personal(personal);
                component.set_private_mode_active(private_mode);
            }
            component.set_history_open(open);
        }
    }

    pub fn set_private_mode_active(&self, active: bool) {
        if let Some(component) = self.component.upgrade() {
            component.set_private_mode_active(active);
        }
    }

    pub fn set_total_cache_text(&self, text: &str) {
        if let Some(component) = self.component.upgrade() {
            component.set_total_cache_text(text.into());
        }
    }

    pub fn set_history_selected(&self, index: usize) {
        if let Some(component) = self.component.upgrade() {
            component.set_history_selected(index as i32);
            let scroll = ensure_visible_scroll(
                index,
                component.get_history_scroll_y(),
                &component,
                0.84,
                780.0,
                46.0,
            );
            component.set_history_scroll_y(scroll);
        }
    }

    pub fn set_search_open(&self, open: bool) {
        if let Some(component) = self.component.upgrade() {
            if open {
                component.set_menu_open(false);
                component.set_download_menu_open(false);
            }
            component.set_search_open(open);
        }
    }

    pub fn set_accounts_open(&self, open: bool) {
        if let Some(component) = self.component.upgrade() {
            if open {
                component.set_menu_open(false);
                component.set_download_menu_open(false);
            }
            component.set_accounts_open(open);
        }
    }

    pub fn set_accounts(&self, rows: Vec<AccountRow>, any_signed_in: bool) {
        if let Some(component) = self.component.upgrade() {
            let model = Rc::new(VecModel::from(rows));
            component.set_account_rows(ModelRc::from(model));
            component.set_any_account_signed_in(any_signed_in);
        }
    }

    pub fn set_auto_claim_points(&self, enabled: bool) {
        if let Some(component) = self.component.upgrade() {
            component.set_auto_claim_points(enabled);
        }
    }

    pub fn set_session_points(&self, items: Vec<SessionPointsItem>) {
        if let Some(component) = self.component.upgrade() {
            let model = Rc::new(VecModel::from(items));
            component.set_session_points_items(ModelRc::from(model));
        }
    }

    pub fn set_user_badges(&self, items: Vec<UserBadgeItem>) {
        if let Some(component) = self.component.upgrade() {
            let any_connecting = items.iter().any(|b| b.health == 2);
            component.set_any_badge_connecting(any_connecting);
            let model = Rc::new(VecModel::from(items));
            component.set_user_badges(ModelRc::from(model));
            self.sync_connecting_pulse(&component, any_connecting);
        }
    }

    pub fn set_badges_minimal(&self, minimal: bool) {
        if let Some(component) = self.component.upgrade() {
            component.set_badges_minimal(minimal);
            let any_connecting = component.get_any_badge_connecting();
            self.sync_connecting_pulse(&component, any_connecting);
        }
    }

    fn sync_connecting_pulse(&self, component: &OverlayWindow, any_connecting: bool) {
        if any_connecting && component.get_badges_minimal() {
            if !self.connecting_pulse_timer.running() {
                let started = Instant::now();
                let weak = self.component.clone();
                let timer = Rc::downgrade(&self.connecting_pulse_timer);
                self.connecting_pulse_timer
                    .start(TimerMode::Repeated, PULSE_FRAME, move || {
                        let Some(component) = weak.upgrade() else {
                            if let Some(t) = timer.upgrade() {
                                t.stop();
                            }
                            return;
                        };
                        let pulse = 0.615 + 0.335 * (started.elapsed().as_secs_f32() * 3.8).cos();
                        component.set_connecting_pulse(pulse);
                    });
            }
        } else {
            self.connecting_pulse_timer.stop();
            component.set_connecting_pulse(1.0);
        }
    }

    pub fn trigger_badge_reveal(&self) {
        let Some(component) = self.component.upgrade() else {
            return;
        };
        let started = Instant::now();
        component.set_badge_reveal_progress(0.01);
        component.set_badge_pulse(0.0);
        let weak = self.component.clone();
        let timer = Rc::downgrade(&self.badge_reveal_timer);
        self.badge_reveal_timer
            .start(TimerMode::Repeated, INDICATOR_FRAME, move || {
                let Some(component) = weak.upgrade() else {
                    if let Some(t) = timer.upgrade() {
                        t.stop();
                    }
                    return;
                };
                let elapsed = started.elapsed().as_secs_f32();
                // 0.0..0.30s slide/fade in, 0.30..4.50s hold + pulse, 4.50..5.00s fade out.
                if elapsed >= 5.0 {
                    component.set_badge_reveal_progress(0.0);
                    component.set_badge_pulse(0.0);
                    if let Some(t) = timer.upgrade() {
                        t.stop();
                    }
                    return;
                }
                let progress = if elapsed < 0.30 {
                    let t = (elapsed / 0.30).clamp(0.0, 1.0);
                    1.0 - (1.0 - t) * (1.0 - t)
                } else if elapsed < 4.50 {
                    1.0
                } else {
                    let t = ((elapsed - 4.50) / 0.50).clamp(0.0, 1.0);
                    1.0 - t * t
                };
                // 3 gentle pulses over the hold window.
                let pulse = if (0.25..=4.25).contains(&elapsed) {
                    ((elapsed - 0.25) * 1.1).fract()
                } else {
                    0.0
                };
                component.set_badge_reveal_progress(progress);
                // Only the full badges show the pulse; the others need no repaint for it.
                if !component.get_badges_minimal() {
                    component.set_badge_pulse(pulse);
                }
            });
    }

    pub fn set_options_open(&self, open: bool) {
        if let Some(component) = self.component.upgrade() {
            if open {
                component.set_menu_open(false);
                component.set_download_menu_open(false);
            }
            component.set_options_open(open);
        }
    }

    pub fn set_options_buffer(&self, forward_secs: u32, backward_secs: u32) {
        if let Some(component) = self.component.upgrade() {
            component.set_buffer_forward_secs(forward_secs as i32);
            component.set_buffer_backward_secs(backward_secs as i32);
        }
    }

    pub fn set_options_watch_orders(
        &self,
        twitch: Vec<WatchChannelRow>,
        kick: Vec<WatchChannelRow>,
    ) {
        if let Some(component) = self.component.upgrade() {
            component.set_twitch_watch_order(ModelRc::from(Rc::new(VecModel::from(twitch))));
            component.set_kick_watch_order(ModelRc::from(Rc::new(VecModel::from(kick))));
        }
    }

    pub fn set_options_history(&self, open: bool, rows: Vec<WatchChannelRow>) {
        if let Some(component) = self.component.upgrade() {
            component.set_options_history_view(open);
            component.set_points_history_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
        }
    }

    pub fn set_options_watch_summary(&self, text: &str) {
        if let Some(component) = self.component.upgrade() {
            component.set_options_watch_summary(text.into());
        }
    }

    pub fn set_intro_mode(&self, active: bool) {
        if let Some(component) = self.component.upgrade() {
            component.set_intro_mode(active);
        }
    }

    pub fn set_enable_intro(&self, enabled: bool) {
        if let Some(component) = self.component.upgrade() {
            component.set_enable_intro(enabled);
        }
    }

    /// Updates rows in place where possible: a new row would forget that its button is pressed.
    pub fn set_downloads(&self, rows: Vec<DownloadRow>) {
        let model = &self.downloads_model;
        if model.row_count() != rows.len() {
            model.set_vec(rows);
            return;
        }
        for (index, row) in rows.into_iter().enumerate() {
            if model.row_data(index).as_ref() != Some(&row) {
                model.set_row_data(index, row);
            }
        }
    }

    pub fn set_downloads_open(&self, open: bool) {
        if let Some(component) = self.component.upgrade() {
            if open {
                component.set_menu_open(false);
                component.set_download_menu_open(false);
            }
            component.set_downloads_open(open);
        }
    }

    /// Called with every progress update, most of which change nothing here. Only different rows
    /// close the menu, as the pointer may be on one of them.
    pub fn set_download_menu(&self, rows: Vec<MenuRow>) {
        if let Some(component) = self.component.upgrade() {
            if component
                .get_download_rows()
                .iter()
                .eq(rows.iter().cloned())
            {
                return;
            }
            component.set_download_menu_open(false);
            component.set_download_rows(ModelRc::new(VecModel::from(rows)));
        }
    }

    pub fn toggle_download_menu(&self) {
        if let Some(component) = self.component.upgrade() {
            let open = component.get_download_menu_open();
            component.set_menu_open(false);
            component.set_download_menu_open(!open);
        }
    }

    /// See `download-state` in overlay.slint.
    pub fn set_download_button(&self, state: i32, percent: i32) {
        if let Some(component) = self.component.upgrade() {
            // While the open video is being downloaded, the button shows that instead of the menu.
            if matches!(state, 1 | 2) {
                component.set_download_menu_open(false);
            }
            component.set_download_state(state);
            component.set_download_percent(percent);
        }
    }

    /// An arrow from the center to the download button, instead of a message.
    pub fn fly_to_download_button(&self) {
        self.wake();
        if let Some(component) = self.component.upgrade() {
            component.set_download_flying(true);
        }
    }

    pub fn set_can_download(&self, can_download: bool) {
        if let Some(component) = self.component.upgrade() {
            component.set_can_download(can_download);
        }
    }

    pub fn set_download_folder(&self, folder: &str, custom: bool) {
        if let Some(component) = self.component.upgrade() {
            component.set_download_folder(folder.into());
            component.set_download_folder_custom(custom);
        }
    }

    pub fn set_can_screenshot(&self, can_screenshot: bool) {
        if let Some(component) = self.component.upgrade() {
            component.set_can_screenshot(can_screenshot);
        }
    }

    pub fn set_screenshot_folder(&self, folder: &str, custom: bool) {
        if let Some(component) = self.component.upgrade() {
            component.set_screenshot_folder(folder.into());
            component.set_screenshot_folder_custom(custom);
        }
    }

    pub fn set_blocking(&self, skip_sponsors: bool, block_ads: bool) {
        if let Some(component) = self.component.upgrade() {
            component.set_skip_sponsors(skip_sponsors);
            component.set_block_ads(block_ads);
        }
    }

    pub fn set_options_inputs(&self, target: i32, twitch_input: &str, kick_input: &str) {
        if let Some(component) = self.component.upgrade() {
            component.set_options_input_target(target);
            component.set_options_twitch_input(twitch_input.into());
            component.set_options_kick_input(kick_input.into());
        }
    }

    pub fn set_search_query(&self, query: &str) {
        if let Some(component) = self.component.upgrade() {
            component.set_search_query(query.into());
        }
    }

    pub fn set_search_items(&self, items: Vec<HistoryItem>) {
        if let Some(component) = self.component.upgrade() {
            let model = Rc::new(VecModel::from(items));
            self.search_model.replace(Some(Rc::clone(&model)));
            component.set_search_items(ModelRc::from(model));
        }
    }

    pub fn update_search_item(&self, index: usize, item: HistoryItem) {
        if let Some(model) = self.search_model.borrow().as_ref()
            && index < slint::Model::row_count(model.as_ref())
        {
            slint::Model::set_row_data(model.as_ref(), index, item);
        }
    }

    pub fn set_search_selected(&self, index: usize) {
        if let Some(component) = self.component.upgrade() {
            component.set_search_selected(index as i32);
            let scroll = ensure_visible_scroll(
                index,
                component.get_search_scroll_y(),
                &component,
                0.76,
                680.0,
                62.0,
            );
            component.set_search_scroll_y(scroll);
        }
    }

    pub fn set_channel_open(&self, open: bool, name: &str, loading: bool, error: &str) {
        if let Some(component) = self.component.upgrade() {
            if open {
                component.set_menu_open(false);
                component.set_download_menu_open(false);
            }
            component.set_channel_name(name.into());
            component.set_channel_loading(loading);
            component.set_channel_error(error.into());
            component.set_channel_open(open);
        }
    }

    pub fn set_channel_from_saved(&self, from_saved: bool) {
        if let Some(component) = self.component.upgrade() {
            component.set_channel_from_saved(from_saved);
        }
    }

    pub fn open_saved_channels(&self) {
        if let Some(component) = self.component.upgrade() {
            component.set_menu_open(false);
            component.set_download_menu_open(false);
            component.set_saved_channels_scroll_y(0.0);
            component.set_saved_channels_open(true);
        }
    }

    pub fn set_saved_channels(&self, rows: Vec<SavedChannelRow>, selected: usize) {
        if let Some(component) = self.component.upgrade() {
            component.set_saved_channels(ModelRc::from(Rc::new(VecModel::from(rows))));
            self.set_saved_channel_selected(selected);
        }
    }

    pub fn set_saved_channel_selected(&self, selected: usize) {
        if let Some(component) = self.component.upgrade() {
            component.set_saved_channel_selected(selected as i32);
            let row_height = component.get_saved_channel_row_height();
            let viewport = component.get_saved_channel_viewport_height();
            let top = selected as f32 * row_height;
            let bottom = top + row_height;
            let scroll = -component.get_saved_channels_scroll_y();
            let max_scroll = (component.get_saved_channels().row_count() as f32 * row_height
                - viewport)
                .max(0.0);
            let scroll = scroll
                .max(bottom - viewport)
                .min(top)
                .clamp(0.0, max_scroll);
            component.set_saved_channels_scroll_y(-scroll);
        }
    }

    pub fn set_saved_channel_input(&self, input: &str, error: &str) {
        if let Some(component) = self.component.upgrade() {
            component.set_saved_channel_input(input.into());
            component.set_saved_channel_error(error.into());
        }
    }

    pub fn set_channel_items(&self, items: Vec<HistoryItem>) {
        if let Some(component) = self.component.upgrade() {
            let model = Rc::new(VecModel::from(items));
            self.channel_model.replace(Some(Rc::clone(&model)));
            component.set_channel_items(ModelRc::from(model));
        }
    }

    pub fn update_channel_item(&self, index: usize, item: HistoryItem) {
        if let Some(model) = self.channel_model.borrow().as_ref()
            && index < slint::Model::row_count(model.as_ref())
        {
            slint::Model::set_row_data(model.as_ref(), index, item);
        }
    }

    pub fn set_channel_selected(&self, index: usize) {
        if let Some(component) = self.component.upgrade() {
            component.set_channel_selected(index as i32);
            let scroll = ensure_visible_scroll(
                index,
                component.get_channel_scroll_y(),
                &component,
                0.84,
                780.0,
                46.0,
            );
            component.set_channel_scroll_y(scroll);
        }
    }

    pub fn set_password_prompt(&self, open: bool, title: &str, masked: &str, error: &str) {
        if let Some(component) = self.component.upgrade() {
            if open {
                component.set_menu_open(false);
                component.set_download_menu_open(false);
            }
            component.set_password_title(title.into());
            component.set_password_masked(masked.into());
            component.set_password_error(error.into());
            component.set_password_open(open);
        }
    }

    pub fn set_edit_modal(&self, open: bool, title: &str, thumb: Option<Image>) {
        if let Some(component) = self.component.upgrade() {
            component.set_edit_title(title.into());
            component.set_edit_has_thumb(thumb.is_some());
            component.set_edit_thumb(thumb.unwrap_or_default());
            component.set_edit_open(open);
        }
    }

    /// Asks whether to quit, with what is being downloaded.
    pub fn set_quit_prompt(&self, downloading: Option<&str>) {
        if let Some(component) = self.component.upgrade() {
            component.set_quit_text(downloading.unwrap_or_default().into());
            component.set_quit_open(downloading.is_some());
        }
    }

    pub fn close_popups(&self) {
        if let Some(component) = self.component.upgrade() {
            component.set_history_open(false);
            component.set_search_open(false);
            component.set_channel_open(false);
            component.set_saved_channels_open(false);
            component.set_password_open(false);
            component.set_edit_open(false);
            component.set_accounts_open(false);
            component.set_options_open(false);
            component.set_downloads_open(false);
            component.set_quit_open(false);
            component.set_menu_open(false);
            component.set_download_menu_open(false);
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

    fn on_pressed(&self) {
        if self.idle.running() {
            self.leave.stop();
            self.idle.restart();
        }
        // A click elsewhere closes the panel, and still does what it is for.
        if let Some(component) = self.component.upgrade()
            && component.get_outside_downloads()
        {
            component.invoke_downloads_closed();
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
        // Not in the middle of dragging the seekbar or the window, nor while any popup/modal is open.
        if component.get_pressed()
            || component.get_menu_open()
            || component.get_download_menu_open()
            || component.get_history_open()
            || component.get_search_open()
            || component.get_channel_open()
            || component.get_saved_channels_open()
            || component.get_password_open()
            || component.get_edit_open()
            || component.get_accounts_open()
            || component.get_options_open()
            || component.get_downloads_open()
            || component.get_quit_open()
        {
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
        self.apply_cache(&component);
    }
}

fn ensure_visible_scroll(
    index: usize,
    current_viewport_y: f32,
    component: &OverlayWindow,
    card_height_frac: f32,
    card_max_height: f32,
    header_px: f32,
) -> f32 {
    let scale = component.window().scale_factor().max(1.0);
    let phys = component.window().size();
    let win_w = phys.width as f32 / scale;
    let win_h = phys.height as f32 / scale;
    let ui_scale = (win_w / 1280.0).min(win_h / 720.0).clamp(0.72, 1.25);
    let card_h = (win_h * card_height_frac)
        .max((win_h - 40.0).min(280.0))
        .min(card_max_height);
    let viewport_h = (card_h - (header_px + 20.0) * ui_scale).max(76.0);
    let row_step = 82.0 * ui_scale; // 76px row + 6px spacing
    let item_top = index as f32 * row_step;
    let item_bottom = item_top + 76.0 * ui_scale;
    // Slint Flickable.viewport-y is <= 0 (negative scroll offset).
    let scroll_top = -current_viewport_y;
    if item_top < scroll_top {
        -item_top
    } else if item_bottom > scroll_top + viewport_h {
        -(item_bottom - viewport_h)
    } else {
        current_viewport_y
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

pub fn format_points(balance: u32) -> String {
    let digits = balance.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 4);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out.push_str(" pts");
    out
}

pub fn format_watch_duration(secs: u64) -> String {
    if secs < 60 {
        "<1m".to_owned()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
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
        assert_eq!(format_points(0), "0 pts");
        assert_eq!(format_points(450), "450 pts");
        assert_eq!(format_points(1450), "1,450 pts");
        assert_eq!(format_points(1_234_567), "1,234,567 pts");
        assert_eq!(format_watch_duration(0), "<1m");
        assert_eq!(format_watch_duration(59), "<1m");
        assert_eq!(format_watch_duration(60), "1m");
        assert_eq!(format_watch_duration(840), "14m");
        assert_eq!(format_watch_duration(3665), "1h 01m");
    }
}

//! The controls over the video: what they show, and when they hide.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use slint::platform::WindowEvent;
use slint::winit_030::winit::event::WindowEvent as WinitEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, LogicalPosition, Timer, TimerMode};
use tracing::{debug, warn};

use super::generated::OverlayWindow;
use crate::core::mpv::PlayerCommand;
use crate::platform::win32;

const IDLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Holds the playback state while the HUD is hidden, so that nothing has to be repainted then.
pub struct Hud {
    component: slint::Weak<OverlayWindow>,
    send: Box<dyn Fn(PlayerCommand)>,
    idle: Timer,
    /// The last known cursor position on the screen.
    cursor: Cell<Option<(i32, i32)>>,
    position: Cell<Option<f64>>,
    duration: Cell<Option<f64>>,
    paused: Cell<bool>,
}

impl Hud {
    pub fn create(component: &OverlayWindow, send: Box<dyn Fn(PlayerCommand)>) -> Rc<Self> {
        let hud = Rc::new(Self {
            component: component.as_weak(),
            send,
            idle: Timer::default(),
            cursor: Cell::new(None),
            position: Cell::new(None),
            duration: Cell::new(None),
            paused: Cell::new(false),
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
                    // Only keeps the HUD from hiding. Showing it here would put it under a click
                    // that was meant for the video.
                    WinitEvent::MouseInput { .. } if hud.idle.running() => hud.idle.restart(),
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
        component.on_format_time(|seconds| format_time(seconds).into());
        hud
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
        // Not in the middle of dragging the seekbar or the window.
        if component.get_pressed() {
            return;
        }
        self.idle.stop();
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

fn format_time(seconds: f32) -> String {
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
}

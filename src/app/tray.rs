//! Closing the window while something is being downloaded: Laterna asks, and may go on in the tray
//! until that is done.

use crate::platform::tray;
use crate::stream::download::{Request, State};
use crate::*;

/// Between the last download's end and Laterna's. Its notification goes away with the icon.
const LINGER: Duration = Duration::from_secs(8);

impl App {
    fn host(&self) -> Option<HWND> {
        let raw = self.host_hwnd.get()?;
        Some(HWND(raw as *mut std::ffi::c_void))
    }

    /// The title and progress of each download that would stop if Laterna closed.
    fn running_downloads(&self) -> Vec<(String, f64)> {
        let downloads = self.downloads.borrow();
        let items = downloads.as_ref().map(|downloads| downloads.items());
        items
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let fraction = match &item.state {
                    State::Running(progress) => progress.fraction,
                    State::Merging => 1.0,
                    state if state.is_active() => 0.0,
                    _ => return None,
                };
                Some((item.title().to_owned(), fraction))
            })
            .collect()
    }

    pub(crate) fn is_downloading(&self) -> bool {
        !self.running_downloads().is_empty()
    }

    /// The window is to be closed. Asks first if that would stop a download.
    pub(crate) fn request_close(&self, host: HWND) {
        let running = self.running_downloads();
        let Some(overlay) = self.overlay.get() else {
            self.close(host);
            return;
        };
        if running.is_empty() || self.in_tray.get() || self.closing.get() {
            self.close(host);
            return;
        }
        // It may be closed from the taskbar.
        win32::unminimize(host);
        self.close_modals();
        *self.modal.borrow_mut() = ActiveModal::Quit;
        self.set_input_mode(win32::InputMode::PopupNav);
        overlay.hud().set_quit_prompt(Some(&summary(&running)));
    }

    /// Hides the window. Playback pauses, and downloads go on.
    pub(crate) fn keep_in_tray(&self) {
        let Some(host) = self.host() else {
            return;
        };
        self.close_modals();
        let running = self.running_downloads();
        if running.is_empty() {
            self.close(host);
            return;
        }
        if !win32::add_tray_icon(host, &tip(&running)) {
            self.toast("Windows didn't show the tray icon", ERROR_TOAST);
            return;
        }
        info!("going on in the tray");
        self.in_tray.set(true);
        self.tray_failed.set(false);
        self.flush_watch_time();
        // Hidden windows have no useful placement.
        if let Some(storage) = self.storage.get() {
            save_layout(storage, win32::layout(host));
        }
        self.send(PlayerCommand::SetPaused(true));
        win32::set_hidden(host, true);
        self.update_awake(self.playback.get());
    }

    pub(crate) fn open_from_tray(&self) {
        let Some(host) = self.host() else {
            return;
        };
        if self.closing.get() || !self.in_tray.replace(false) {
            return;
        }
        info!("back from the tray");
        self.tray_timer.stop();
        tray::remove(host);
        win32::set_hidden(host, false);
        if self.intro_active.get() {
            self.send(PlayerCommand::SetPaused(false));
        }
        self.update_awake(self.playback.get());
        self.set_downloads_open(true);
    }

    pub(crate) fn quit_now(&self) {
        if let Some(host) = self.host() {
            self.close_modals();
            self.close(host);
        }
    }

    /// The taskbar has started again, without our icon.
    pub(crate) fn restore_tray_icon(&self) {
        let Some(host) = self.host().filter(|_| self.in_tray.get()) else {
            return;
        };
        // The same message comes when the display's scale changes, with the icon still there.
        tray::remove(host);
        if !win32::add_tray_icon(host, &tip(&self.running_downloads())) {
            // There would be no other way back.
            self.open_from_tray();
        }
    }

    /// Follows the downloads after an update, with those that have just ended.
    pub(crate) fn update_tray(self: &Rc<Self>, ended: &[(Request, State)]) {
        let Some(host) = self.host() else {
            return;
        };
        let running = self.running_downloads();
        if matches!(*self.modal.borrow(), ActiveModal::Quit)
            && let Some(overlay) = self.overlay.get()
            && !running.is_empty()
        {
            overlay.hud().set_quit_prompt(Some(&summary(&running)));
        } else if matches!(*self.modal.borrow(), ActiveModal::Quit) {
            // Nothing is left to ask about.
            let failed = ended
                .iter()
                .any(|(_, state)| matches!(state, State::Failed(_)));
            win32::answer_quit(
                host,
                if failed {
                    win32::Answer::Stay
                } else {
                    win32::Answer::Quit
                },
            );
        }
        if !self.in_tray.get() || self.closing.get() {
            return;
        }
        for (request, state) in ended {
            let title = &request.info.title;
            match state {
                State::Done(_) => tray::notify(host, "Download finished", title, false),
                State::Failed(reason) => {
                    self.tray_failed.set(true);
                    let text = format!("{title}\n{reason}");
                    tray::notify(host, "Download failed", &text, true);
                }
                _ => {}
            }
        }
        if !running.is_empty() {
            tray::set_tip(host, &tip(&running));
            return;
        }
        // After a failure it stays, so that the download can be tried again.
        tray::set_tip(host, "Laterna");
        self.update_awake(self.playback.get());
        if !self.tray_failed.get() {
            let weak = Rc::downgrade(self);
            self.tray_timer
                .start(slint::TimerMode::SingleShot, LINGER, move || {
                    if let Some(app) = weak.upgrade()
                        && app.in_tray.get()
                    {
                        app.quit_now();
                    }
                });
        }
    }
}

fn percent(running: &[(String, f64)]) -> f64 {
    let sum: f64 = running.iter().map(|(_, fraction)| fraction).sum();
    (sum / running.len().max(1) as f64 * 100.0).floor()
}

/// For the question.
fn summary(running: &[(String, f64)]) -> String {
    match running {
        [(title, _)] => format!("{title} · {:.0}%", percent(running)),
        _ => format!("{} downloads · {:.0}%", running.len(), percent(running)),
    }
}

/// For the icon. The number comes first, as long titles are cut off.
fn tip(running: &[(String, f64)]) -> String {
    match running {
        [] => "Laterna".to_owned(),
        [(title, _)] => format!("Laterna · {:.0}% · {title}", percent(running)),
        _ => format!(
            "Laterna · {:.0}% · {} downloads",
            percent(running),
            running.len()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_what_is_running() {
        let one = [("A video".to_owned(), 0.456)];
        assert_eq!(summary(&one), "A video · 45%");
        assert_eq!(tip(&one), "Laterna · 45% · A video");
        let two = [("A".to_owned(), 0.5), ("B".to_owned(), 0.0)];
        assert_eq!(summary(&two), "2 downloads · 25%");
        assert_eq!(tip(&two), "Laterna · 25% · 2 downloads");
        assert_eq!(tip(&[]), "Laterna");
    }
}

//! The track and quality menu, and closing modals.

use crate::*;

impl App {
    /// Rebuilds the menu from the stream's qualities and the tracks.
    pub(crate) fn update_menu(&self) {
        self.show_downloads();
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

    pub(crate) fn pick_menu_row(&self, index: usize) {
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

    pub(crate) fn set_input_mode(&self, mode: win32::InputMode) {
        if let Some(raw) = self.host_hwnd.get() {
            win32::set_input_mode(HWND(raw as *mut std::ffi::c_void), mode);
        }
    }

    pub(crate) fn close_modals(&self) {
        self.history_thumb_timer.stop();
        self.search_thumb_timer.stop();
        self.history_hover_timer.stop();
        self.channel_thumb_timer.stop();
        self.channel_request.set(0);
        self.downloads_open.set(false);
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
}

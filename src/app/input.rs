//! Keyboard navigation and text input in modals, and the Personal History password.

use crate::*;

impl App {
    pub(crate) fn nav_move(&self, delta: i32) {
        let (len, cell) = match *self.modal.borrow() {
            ActiveModal::History { .. } => (self.history.borrow().len(), &self.history_selected),
            ActiveModal::Search => (self.search_results.borrow().len(), &self.search_selected),
            ActiveModal::ChannelVideos => {
                (self.channel_videos.borrow().len(), &self.channel_selected)
            }
            ActiveModal::SavedChannels => (
                self.saved_channels.borrow().len(),
                &self.saved_channel_selected,
            ),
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

    pub(crate) fn nav_confirm(self: &Rc<Self>) {
        enum ConfirmAction {
            PickHistory(usize),
            PickSearch(usize),
            PickChannel(usize),
            PickSavedChannel(usize),
            AddSavedChannel,
            SubmitPassword,
            SaveEdit,
            AddWatchChannel(i32),
            KeepDownloading,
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
            ActiveModal::Options => ConfirmAction::AddWatchChannel(self.options_input_target.get()),
            ActiveModal::Quit => ConfirmAction::KeepDownloading,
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
            ConfirmAction::AddWatchChannel(target) => {
                if target == 1 {
                    self.add_watch_channel(0);
                } else if target == 2 {
                    self.add_watch_channel(1);
                }
            }
            ConfirmAction::KeepDownloading => self.keep_in_tray(),
            ConfirmAction::None => {}
        }
    }

    pub(crate) fn text_char(self: &Rc<Self>, ch: char) {
        let mut modal = self.modal.borrow_mut();
        match &mut *modal {
            ActiveModal::SavedChannels => {
                drop(modal);
                self.edit_saved_channel_input(|input| {
                    if input.chars().count() < 512 {
                        input.push(ch);
                    }
                });
            }
            ActiveModal::Search => {
                let mut sq = self.search_query.borrow_mut();
                if sq.chars().count() < 200 {
                    sq.push(ch);
                }
                let q = sq.clone();
                drop(sq);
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

    pub(crate) fn text_backspace(self: &Rc<Self>) {
        let mut modal = self.modal.borrow_mut();
        match &mut *modal {
            ActiveModal::SavedChannels => {
                drop(modal);
                self.edit_saved_channel_input(|input| {
                    input.pop();
                });
            }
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

    pub(crate) fn paste_into_modal(self: &Rc<Self>, text: &str) -> bool {
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        let mut modal = self.modal.borrow_mut();
        match &mut *modal {
            ActiveModal::SavedChannels => {
                drop(modal);
                self.edit_saved_channel_input(|input| {
                    input.clear();
                    input.extend(clean.chars().take(512));
                });
                true
            }
            ActiveModal::Search => {
                let mut sq = self.search_query.borrow_mut();
                let room = 200usize.saturating_sub(sq.chars().count());
                sq.extend(clean.chars().take(room));
                let q = sq.clone();
                drop(sq);
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_search_query(&q);
                }
                self.search_selected.set(0);
                self.refresh_search();
                true
            }
            ActiveModal::Password(pw) => {
                let room = 64usize.saturating_sub(pw.input.chars().count());
                pw.input.extend(clean.chars().take(room));
                let masked = "•".repeat(pw.input.chars().count());
                let title = password_title(&pw.mode);
                drop(modal);
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_password_prompt(true, title, &masked, "");
                }
                true
            }
            ActiveModal::EditItem(edit) => {
                let room = 200usize.saturating_sub(edit.title.chars().count());
                edit.title.extend(clean.chars().take(room));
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
                    let mut input = self.options_twitch_input.borrow_mut();
                    let room = 80usize.saturating_sub(input.chars().count());
                    input.extend(clean.chars().take(room));
                } else if target == 2 {
                    let mut input = self.options_kick_input.borrow_mut();
                    let room = 80usize.saturating_sub(input.chars().count());
                    input.extend(clean.chars().take(room));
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

    pub(crate) fn submit_password(self: &Rc<Self>) {
        let mut modal = self.modal.borrow_mut();
        let ActiveModal::Password(pw) = &mut *modal else {
            return;
        };
        let input = std::mem::take(&mut pw.input);
        enum PwOutcome {
            Prompt(&'static str, &'static str),
            Done,
        }
        let outcome = match &pw.mode {
            PasswordMode::SetupFirst => {
                if input.is_empty() {
                    PwOutcome::Prompt("CREATE PASSWORD", "Password cannot be empty")
                } else {
                    pw.mode = PasswordMode::SetupConfirm(input);
                    PwOutcome::Prompt("CONFIRM PASSWORD", "")
                }
            }
            PasswordMode::SetupConfirm(first) => {
                if &input != first {
                    pw.mode = PasswordMode::SetupFirst;
                    PwOutcome::Prompt("CREATE PASSWORD", "Passwords did not match, try again")
                } else {
                    let hashed = core::vault::hash_password(&input);
                    if let Some(storage) = self.storage.get() {
                        storage.set_preference(PERSONAL_PW_KEY, hashed);
                    }
                    PwOutcome::Done
                }
            }
            PasswordMode::Unlock => {
                let stored = self
                    .storage
                    .get()
                    .and_then(|s| s.preference(PERSONAL_PW_KEY))
                    .unwrap_or_default();
                if core::vault::verify_password(&input, &stored) {
                    // Hashes from older versions are moved to the current scheme on unlock.
                    if core::vault::needs_rehash(&stored)
                        && let Some(storage) = self.storage.get()
                    {
                        storage.set_preference(PERSONAL_PW_KEY, core::vault::hash_password(&input));
                    }
                    PwOutcome::Done
                } else {
                    PwOutcome::Prompt("PERSONAL HISTORY", "Incorrect password")
                }
            }
        };
        drop(modal);
        match outcome {
            PwOutcome::Prompt(title, error) => {
                if let Some(overlay) = self.overlay.get() {
                    overlay.hud().set_password_prompt(true, title, "", error);
                }
            }
            PwOutcome::Done => self.toggle_history(true),
        }
    }
}

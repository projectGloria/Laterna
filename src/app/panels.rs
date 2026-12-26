//! The history, search, channel-videos and saved-channels panels.

use crate::*;

impl App {
    pub(crate) fn toggle_history(self: &Rc<Self>, personal: bool) {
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

    pub(crate) fn toggle_personal_history(self: &Rc<Self>) {
        if matches!(
            *self.modal.borrow(),
            ActiveModal::History { personal: true }
        ) {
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

    pub(crate) fn toggle_search(self: &Rc<Self>) {
        if matches!(*self.modal.borrow(), ActiveModal::Search) {
            self.close_modals();
            return;
        }
        self.close_modals();
        *self.modal.borrow_mut() = ActiveModal::Search;
        self.set_input_mode(win32::InputMode::TextInput);
        self.search_query.borrow_mut().clear();
        self.search_selected.set(0);
        let all = self
            .storage
            .get()
            .map(|s| s.all_history(self.private_mode.get()))
            .unwrap_or_default();
        *self.search_history_cache.borrow_mut() = all;
        self.refresh_search();
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_search_query("");
            overlay.hud().set_search_selected(0);
            overlay.hud().set_search_open(true);
        }
    }

    pub(crate) fn refresh_search(self: &Rc<Self>) {
        let query = self.search_query.borrow().clone();
        let ranked = {
            let all = self.search_history_cache.borrow();
            core::search::rank_history(&all, &query, 40)
        };
        let now = unix_now();
        let thumbs = self.history_thumbs.borrow();
        let mut missing = Vec::new();
        let items: Vec<HistoryItem> = ranked
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let thumb = thumbs.get(&entry.path).cloned();
                if thumb.is_none() {
                    missing.push(super::history::LoadRow {
                        index,
                        path: entry.path.clone(),
                        thumb: true,
                    });
                }
                format_history_item(entry, now, thumb, "")
            })
            .collect();
        drop(thumbs);
        // Read on another thread, so that typing never waits for the disk.
        self.search_thumb_timer.stop();
        if !missing.is_empty() {
            let loads = super::history::spawn_loader(missing, false);
            let weak = Rc::downgrade(self);
            self.search_thumb_timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(16),
                move || {
                    if let Some(app) = weak.upgrade() {
                        app.take_search_thumbs(&loads, now);
                    }
                },
            );
        }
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

    fn take_search_thumbs(
        &self,
        loads: &std::sync::mpsc::Receiver<super::history::Load>,
        now: i64,
    ) {
        use std::sync::mpsc::TryRecvError;
        for _ in 0..4 {
            match loads.try_recv() {
                Ok(super::history::Load::Thumb {
                    index,
                    path,
                    width,
                    height,
                    pixels,
                }) => {
                    let Some(image) = rgba_to_slint_image(width, height, &pixels) else {
                        continue;
                    };
                    self.remember_thumb(path.clone(), image.clone());
                    let results = self.search_results.borrow();
                    if let Some(entry) = results.get(index).filter(|entry| entry.path == path)
                        && let Some(overlay) = self.overlay.get()
                    {
                        overlay.hud().update_search_item(
                            index,
                            format_history_item(entry, now, Some(image), ""),
                        );
                    }
                }
                Ok(_) => {}
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.search_thumb_timer.stop();
                    return;
                }
            }
        }
    }

    pub(crate) fn toggle_channel_videos(self: &Rc<Self>) {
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

    pub(crate) fn toggle_saved_channels(&self) {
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
            if channel.title.is_none() || self.saved_channel_avatar(channel.id.as_deref()).is_none()
            {
                self.request_saved_channel(channel.reference.clone(), true);
            }
        }
    }

    pub(crate) fn refresh_saved_channels(&self) {
        if let Some(overlay) = self.overlay.get() {
            let rows = self
                .saved_channels
                .borrow()
                .iter()
                .map(|channel| {
                    let avatar = self.saved_channel_avatar(channel.id.as_deref());
                    ui::SavedChannelRow {
                        title: channel
                            .title
                            .as_deref()
                            .unwrap_or(&channel.reference)
                            .into(),
                        has_avatar: avatar.is_some(),
                        avatar: avatar.unwrap_or_default(),
                    }
                })
                .collect();
            overlay
                .hud()
                .set_saved_channels(rows, self.saved_channel_selected.get());
        }
    }

    pub(crate) fn saved_channel_avatar(&self, id: Option<&str>) -> Option<slint::Image> {
        let key = format!("channel:youtube:{}", id?);
        if let Some(image) = self.channel_avatars.borrow().get(&key) {
            return Some(image.clone());
        }
        let cached = self.storage.get()?.cached_image(&key)?;
        let image = rgba_to_slint_image(cached.width, cached.height, &cached.rgba)?;
        self.channel_avatars.borrow_mut().insert(key, image.clone());
        Some(image)
    }

    pub(crate) fn edit_saved_channel_input(&self, edit: impl FnOnce(&mut String)) {
        let mut input = self.saved_channel_input.borrow_mut();
        edit(&mut input);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_saved_channel_input(&input, "");
        }
    }

    pub(crate) fn save_channels(&self) {
        if let Some(storage) = self.storage.get()
            && let Ok(json) = serde_json::to_string(&*self.saved_channels.borrow())
        {
            storage.set_preference(YOUTUBE_CHANNELS_KEY, json);
        }
        self.refresh_saved_channels();
    }

    pub(crate) fn add_saved_channel(&self) {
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

    pub(crate) fn queue_saved_channel(&self, reference: String) -> bool {
        if self.saved_channels.borrow().iter().any(|channel| {
            channel.reference == reference || channel.id.as_deref() == Some(&reference)
        }) {
            self.toast(
                "This YouTube channel is already saved",
                Duration::from_secs(3),
            );
            return false;
        }
        if self.request_saved_channel(reference, false) {
            self.toast("Looking up YouTube channel…", Duration::from_secs(3));
            true
        } else {
            false
        }
    }

    pub(crate) fn save_video_channel(&self, index: usize, from_search: bool) {
        let entries = if from_search {
            &self.search_results
        } else {
            &self.history
        };
        let entries = entries.borrow();
        let Some(entry) = entries.get(index) else {
            return;
        };
        let Some(video_id) = stream::youtube::extract_video_id(&entry.path) else {
            return;
        };
        let reference = entry
            .channel_id
            .as_deref()
            .filter(|id| stream::youtube::is_channel_id(id))
            .map(str::to_owned)
            .unwrap_or_else(|| stream::youtube::canonical_url(&video_id));
        drop(entries);
        self.queue_saved_channel(reference);
    }

    pub(crate) fn request_saved_channel(&self, reference: String, refresh: bool) -> bool {
        let mut pending = self.saved_channel_lookups.borrow_mut();
        if pending.contains_key(&reference) {
            return false;
        }
        let started = self
            .resolver
            .borrow()
            .as_ref()
            .is_some_and(|resolver| resolver.fetch_youtube_channel_profile(reference.clone()));
        if started {
            pending.insert(reference, refresh);
        } else if !refresh {
            self.toast("Could not start the YouTube channel lookup", ERROR_TOAST);
        }
        started
    }

    pub(crate) fn apply_saved_channel_profile(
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
                    self.toast(
                        &format!("Could not add YouTube channel: {error}"),
                        ERROR_TOAST,
                    );
                }
                return;
            }
        };
        let mut channels = self.saved_channels.borrow_mut();
        let existing = channels
            .iter()
            .position(|channel| channel.reference == reference);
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
                self.toast(
                    "This YouTube channel is already saved",
                    Duration::from_secs(3),
                );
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
                &format!(
                    "Added {} to channels",
                    channel.title.as_deref().unwrap_or(&channel.reference)
                ),
                Duration::from_secs(3),
            );
            channels.push(channel);
        }
        drop(channels);
        self.save_channels();
    }

    pub(crate) fn remove_saved_channel(&self, index: usize) {
        let mut channels = self.saved_channels.borrow_mut();
        if index >= channels.len() {
            return;
        }
        channels.remove(index);
        let selected = self.saved_channel_selected.get();
        self.saved_channel_selected
            .set((selected - usize::from(index < selected)).min(channels.len().saturating_sub(1)));
        drop(channels);
        self.save_channels();
    }

    pub(crate) fn pick_saved_channel(self: &Rc<Self>, index: usize) {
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

    pub(crate) fn open_channel_videos(self: &Rc<Self>, channel_id: String, channel_name: String) {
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
            let error = if req == 0 {
                "Could not start the channel lookup"
            } else {
                ""
            };
            overlay
                .hud()
                .set_channel_open(true, &channel_name, req != 0, error);
        }
    }

    pub(crate) fn present_channel_videos(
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

    pub(crate) fn drain_channel_videos(self: &Rc<Self>) {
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
    pub(crate) fn start_owner_fetch(&self) {
        let Some((page_url, channel_name, channel_id)) = self.stream.borrow().as_ref().map(|s| {
            (
                s.info.page_url.clone(),
                s.info.channel.clone(),
                s.info.channel_id.clone(),
            )
        }) else {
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
            && (cached_avatar.is_none() || (site == stream::Site::YouTube && cached_page.is_none()))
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
}

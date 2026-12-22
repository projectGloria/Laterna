//! The options panel: buffers, badges, intro, and watched channels.

use crate::*;

impl App {
    pub(crate) fn toggle_accounts(&self) {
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

    pub(crate) fn toggle_options(&self) {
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

    pub(crate) fn adjust_buffer_forward(&self, delta: i32) {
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

    pub(crate) fn adjust_buffer_backward(&self, delta: i32) {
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

    pub(crate) fn toggle_minimal_badges(&self) {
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

    pub(crate) fn toggle_enable_intro(&self) {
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

    pub(crate) fn toggle_skip_sponsors(&self) {
        let next = !self.skip_sponsors.get();
        self.skip_sponsors.set(next);
        self.save_blocking(SKIP_SPONSORS_KEY, next);
        self.update_sponsors();
    }

    pub(crate) fn toggle_block_ads(&self) {
        let next = !self.block_ads.get();
        self.block_ads.set(next);
        self.save_blocking(BLOCK_ADS_KEY, next);
        let playing_twitch = self.stream.borrow().as_ref().is_some_and(|stream| {
            stream.info.is_live
                && stream::Site::from_url(&stream.info.page_url) == stream::Site::Twitch
        });
        if playing_twitch && self.pending_link.borrow().is_none() {
            self.load_stream(None);
        }
    }

    fn save_blocking(&self, key: &'static str, enabled: bool) {
        if let Some(storage) = self.storage.get() {
            storage.set_preference(key, if enabled { "1" } else { "0" }.to_owned());
        }
        self.show_blocking();
    }

    pub(crate) fn show_blocking(&self) {
        if let Some(overlay) = self.overlay.get() {
            overlay
                .hud()
                .set_blocking(self.skip_sponsors.get(), self.block_ads.get());
        }
    }

    pub(crate) fn start_intro(&self) {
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

    pub(crate) fn stop_intro(&self) {
        if self.intro_active.replace(false) {
            if let Some(overlay) = self.overlay.get() {
                overlay.hud().set_intro_mode(false);
            }
            self.send(PlayerCommand::Stop);
        }
    }

    pub(crate) fn focus_options_input(&self, target: i32) {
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

    pub(crate) fn add_watch_channel(&self, site_idx: i32) {
        let raw = if site_idx == 0 {
            self.options_twitch_input
                .borrow_mut()
                .drain(..)
                .collect::<String>()
        } else {
            self.options_kick_input
                .borrow_mut()
                .drain(..)
                .collect::<String>()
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

    pub(crate) fn reorder_watch_channel(&self, site_idx: i32, from: usize, to: usize) {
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

    pub(crate) fn toggle_options_history(&self) {
        self.options_history_view
            .set(!self.options_history_view.get());
        self.refresh_options_lists();
    }

    pub(crate) fn add_channel_from_history(&self, site_id: i32, channel: String) {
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
            self.toast(
                &format!("Added {handle} to watch order"),
                Duration::from_secs(2),
            );
        } else {
            self.toast(
                &format!("{handle} is already in watch order"),
                Duration::from_secs(2),
            );
        }
    }

    pub(crate) fn load_or_request_channel_avatar(
        &self,
        site: stream::Site,
        handle: &str,
    ) -> Option<slint::Image> {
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
            resolver.fetch_channel_owner(page_url, site, None, Some(norm.clone()), Some(norm));
        }
        None
    }

    pub(crate) fn flush_watch_time(&self) {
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

    pub(crate) fn build_watch_channel_row(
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

    pub(crate) fn refresh_options_lists(&self) {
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
            .map(|r| {
                (
                    (r.site_id, r.channel.to_ascii_lowercase()),
                    (r.total_points, r.watch_secs),
                )
            })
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
        overlay
            .hud()
            .set_options_watch_orders(twitch_rows, kick_rows);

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
        overlay
            .hud()
            .set_options_history(history_open, history_rows);
    }

    pub(crate) fn remove_watch_channel(&self, site_idx: i32, index: usize) {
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

    pub(crate) fn persist_watch_orders(&self, site_idx: i32) {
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
        let last = self.storage.get().and_then(|s| s.preference(last_key));
        let candidates = build_watch_candidates(last.as_deref(), &list);
        if let Some(points) = self.points.borrow().as_ref() {
            points.update_fallback_order(site, candidates);
        }
    }

    pub(crate) fn start_background_auto_watch(&self) {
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
}

//! Accounts, user badges, channel points, and the points watcher.

use crate::*;

impl App {
    pub(crate) fn account_action(&self, index: usize) {
        let Some(&platform) = Platform::ALL.get(index) else {
            return;
        };
        if auth::global().is_signed_in(platform) {
            self.flush_watch_time();
            if let Some(points) = self.points.borrow().as_ref() {
                points.stop_site(platform.site());
            }
            if let Err(err) = auth::global().sign_out(platform) {
                self.toast(&err, ERROR_TOAST);
            } else {
                self.user_avatars.borrow_mut().remove(&platform);
                self.user_avatar_requested.borrow_mut().remove(&platform);
                self.watch_states.borrow_mut().remove(&platform);
                stream::clear_cache();
                if let Some(points) = self.points.borrow().as_ref() {
                    points.refresh_auth();
                }
                self.toast(
                    &format!("Signed out of {}", platform.display_name()),
                    Duration::from_secs(3),
                );
            }
            self.refresh_accounts_hud();
            self.update_user_badges();
            return;
        }
        if let Some(auth) = self.auth.borrow_mut().as_mut() {
            auth.start_sign_in(platform, self.host_hwnd.get());
        }
        self.refresh_accounts_hud();
    }

    pub(crate) fn toggle_account_pin(&self, index: usize) {
        let Some(&platform) = Platform::ALL.get(index) else {
            return;
        };
        if !matches!(platform, Platform::Twitch | Platform::Kick) {
            return;
        }
        let site = platform.site();
        let currently_playing = self
            .active_live_target()
            .is_some_and(|(p, _)| p == platform);
        self.flush_watch_time();
        let next_pinned = {
            let mut states = self.watch_states.borrow_mut();
            let Some(st) = states.get_mut(&platform) else {
                return;
            };
            st.pinned = !st.pinned;
            let next = st.pinned;
            if !next && !currently_playing {
                states.remove(&platform);
            }
            next
        };
        if let Some(points) = self.points.borrow().as_ref() {
            points.set_pinned(site, next_pinned, currently_playing);
        }
        self.refresh_accounts_hud();
        self.refresh_session_points_hud();
        self.update_user_badges();
    }

    pub(crate) fn toggle_auto_claim(&self) {
        let next = !self.auto_claim_points.get();
        self.auto_claim_points.set(next);
        if let Some(storage) = self.storage.get() {
            storage.set_preference(
                AUTO_CLAIM_POINTS_KEY,
                if next { "1" } else { "0" }.to_owned(),
            );
        }
        if let Some(points) = self.points.borrow().as_ref() {
            points.set_enabled(next);
        }
        if next {
            self.start_background_auto_watch();
        }
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_auto_claim_points(next);
        }
    }

    pub(crate) fn refresh_accounts_hud(&self) {
        let store = auth::global();
        let auth_guard = self.auth.borrow();
        let mut any_signed_in = false;
        let rows: Vec<AccountRow> = Platform::ALL
            .iter()
            .map(|&platform| {
                let signed_in = store.is_signed_in(platform);
                let busy = auth_guard
                    .as_ref()
                    .is_some_and(|a| a.is_signing_in(platform));
                if signed_in {
                    any_signed_in = true;
                }
                let avatar = self.user_avatars.borrow().get(&platform).cloned();
                let has_avatar = avatar.is_some();
                let watch = self
                    .watch_states
                    .borrow()
                    .get(&platform)
                    .map(|w| (w.channel.clone(), w.pinned));
                let can_pin = signed_in
                    && matches!(platform, Platform::Twitch | Platform::Kick)
                    && watch.is_some();
                let pinned = watch.as_ref().is_some_and(|(_, p)| *p);
                let status = if busy {
                    "Signing in...".to_owned()
                } else if signed_in {
                    let base = match store.username(platform) {
                        Some(user) => format!("Signed in as {user}"),
                        None => "Signed in".to_owned(),
                    };
                    if let Some((ch, is_pinned)) = &watch
                        && *is_pinned
                    {
                        format!("{base} · Pinned ({ch})")
                    } else {
                        base
                    }
                } else {
                    "Not signed in".to_owned()
                };
                AccountRow {
                    platform_id: platform.site_id(),
                    name: platform.display_name().into(),
                    status: status.into(),
                    signed_in,
                    busy,
                    avatar: avatar.unwrap_or_default(),
                    has_avatar,
                    can_pin,
                    pinned,
                    pin_label: if pinned { "Pinned" } else { "Pin" }.into(),
                }
            })
            .collect();
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_accounts(rows, any_signed_in);
        }
    }

    pub(crate) fn drain_auth_events(&self) {
        let events = {
            let mut auth = self.auth.borrow_mut();
            auth.as_mut().map(AuthController::drain).unwrap_or_default()
        };
        if events.is_empty() {
            return;
        }
        for event in events {
            match event {
                AuthEvent::SignedIn { platform, username } => {
                    stream::clear_cache();
                    self.request_user_profile(platform);
                    if let Some(points) = self.points.borrow().as_ref() {
                        points.refresh_auth();
                    }
                    let msg = match username {
                        Some(user) => {
                            format!("Signed in to {} as {user}", platform.display_name())
                        }
                        None => format!("Signed in to {}", platform.display_name()),
                    };
                    self.toast(&msg, Duration::from_secs(4));
                }
                AuthEvent::Cancelled { platform } => {
                    debug!(platform = platform.slug(), "sign-in cancelled");
                }
                AuthEvent::Failed { platform, error } => {
                    self.toast(
                        &format!("{} sign-in failed: {error}", platform.display_name()),
                        ERROR_TOAST,
                    );
                }
                AuthEvent::ProfileLoaded { platform, avatar } => {
                    if let Some((w, h, raw)) = avatar
                        && let Some(img) = rgba_to_slint_image(w, h, &raw)
                    {
                        if let Some(storage) = self.storage.get() {
                            storage.save_cached_image(
                                &format!("user:{}", platform.slug()),
                                w,
                                h,
                                raw,
                            );
                        }
                        self.user_avatars.borrow_mut().insert(platform, img);
                    }
                }
            }
        }
        self.refresh_accounts_hud();
        self.refresh_session_points_hud();
        self.update_user_badges();
    }

    pub(crate) fn drain_points_events(&self) {
        let events = self
            .points
            .borrow()
            .as_ref()
            .map(PointsWatcher::drain)
            .unwrap_or_default();
        for event in events {
            match event {
                PointsEvent::AutoStarted { site, channel } => {
                    if let Some(platform) = Platform::from_site(site)
                        && auth::global().is_signed_in(platform)
                    {
                        self.flush_watch_time();
                        {
                            let mut states = self.watch_states.borrow_mut();
                            states.insert(
                                platform,
                                WatchTrackState {
                                    channel: channel.clone(),
                                    balance: None,
                                    initial_balance: None,
                                    earned: 0,
                                    persisted_earned: 0,
                                    persisted_watch_secs: 0,
                                    health: Some(WatchHealth::Connecting),
                                    pinned: true,
                                    started_at: Instant::now(),
                                },
                            );
                        }
                        if let Some(storage) = self.storage.get() {
                            let key = match site {
                                stream::Site::Twitch => Some(LAST_TWITCH_CHANNEL_KEY),
                                stream::Site::Kick => Some(LAST_KICK_CHANNEL_KEY),
                                _ => None,
                            };
                            if let Some(k) = key {
                                storage.set_preference(k, channel);
                            }
                        }
                        self.refresh_accounts_hud();
                        self.update_user_badges();
                        if let Some(overlay) = self.overlay.get() {
                            overlay.hud().trigger_badge_reveal();
                        }
                    }
                }
                PointsEvent::Balance {
                    site,
                    channel,
                    balance,
                } => {
                    if let Some(platform) = Platform::from_site(site)
                        && auth::global().is_signed_in(platform)
                    {
                        let matched = {
                            let mut states = self.watch_states.borrow_mut();
                            if let Some(entry) = states.get_mut(&platform)
                                && (entry.channel.is_empty()
                                    || entry.channel.eq_ignore_ascii_case(&channel))
                            {
                                if entry.channel.is_empty() && !channel.is_empty() {
                                    entry.channel = channel.clone();
                                }
                                if entry.initial_balance.is_none() {
                                    entry.initial_balance = Some(balance);
                                }
                                if let Some(init) = entry.initial_balance {
                                    entry.earned = entry.earned.max(balance.saturating_sub(init));
                                }
                                entry.balance = Some(balance);
                                if entry.earned > entry.persisted_earned
                                    && !entry.channel.is_empty()
                                {
                                    let delta = entry.earned - entry.persisted_earned;
                                    entry.persisted_earned = entry.earned;
                                    if let Some(storage) = self.storage.get() {
                                        storage.add_channel_points(site.id(), &entry.channel, delta);
                                    }
                                    let mut sess = self.session_earned.borrow_mut();
                                    let prev = sess
                                        .entry((platform, entry.channel.to_ascii_lowercase()))
                                        .or_insert(0);
                                    *prev = prev.saturating_add(delta);
                                }
                                true
                            } else {
                                false
                            }
                        };
                        if matched {
                            self.refresh_session_points_hud();
                            if matches!(*self.modal.borrow(), ActiveModal::Options) {
                                self.refresh_options_lists();
                            }
                            self.update_user_badges();
                        }
                    }
                }
                PointsEvent::Health {
                    site,
                    channel,
                    health,
                    detail,
                } => {
                    let mut auth_error_new = false;
                    let mut became_active = false;
                    let mut matched = false;
                    if let Some(platform) = Platform::from_site(site)
                        && auth::global().is_signed_in(platform)
                    {
                        let mut states = self.watch_states.borrow_mut();
                        if let Some(entry) = states.get_mut(&platform)
                            && (channel.is_empty()
                                || entry.channel.is_empty()
                                || entry.channel.eq_ignore_ascii_case(&channel))
                        {
                            if entry.channel.is_empty() && !channel.is_empty() {
                                entry.channel = channel.clone();
                            }
                            let prev = entry.health.replace(health);
                            auth_error_new = health == WatchHealth::AuthError
                                && prev != Some(WatchHealth::AuthError);
                            became_active =
                                health == WatchHealth::Active && prev != Some(WatchHealth::Active);
                            matched = true;
                        }
                    }
                    if matched {
                        self.refresh_session_points_hud();
                        self.update_user_badges();
                        if became_active && let Some(overlay) = self.overlay.get() {
                            overlay.hud().trigger_badge_reveal();
                        }
                        if auth_error_new {
                            let site_name = match site {
                                stream::Site::Twitch => "Twitch",
                                stream::Site::Kick => "Kick",
                                _ => "Stream",
                            };
                            let suffix = detail
                                .as_deref()
                                .map(|d| format!(" ({d})"))
                                .unwrap_or_default();
                            self.toast(
                                &format!(
                                    "{site_name}: Session expired{suffix} — press Ctrl+U to sign in again"
                                ),
                                ERROR_TOAST,
                            );
                        }
                    }
                }
                PointsEvent::Claimed {
                    site,
                    channel,
                    amount,
                    total_balance,
                } => {
                    let mut matched = false;
                    if let Some(platform) = Platform::from_site(site)
                        && auth::global().is_signed_in(platform)
                    {
                        {
                            let mut states = self.watch_states.borrow_mut();
                            if let Some(entry) = states.get_mut(&platform)
                                && (entry.channel.is_empty()
                                    || entry.channel.eq_ignore_ascii_case(&channel))
                            {
                                if entry.channel.is_empty() && !channel.is_empty() {
                                    entry.channel = channel.clone();
                                }
                                if let Some(bal) = total_balance {
                                    if entry.initial_balance.is_none() {
                                        entry.initial_balance = Some(bal);
                                    }
                                    entry.balance = Some(bal);
                                    if let Some(init) = entry.initial_balance {
                                        entry.earned = entry.earned.max(bal.saturating_sub(init));
                                    }
                                } else if let Some(added) = amount {
                                    entry.earned = entry.earned.saturating_add(added);
                                }
                                if entry.earned > entry.persisted_earned
                                    && !entry.channel.is_empty()
                                {
                                    let delta = entry.earned - entry.persisted_earned;
                                    entry.persisted_earned = entry.earned;
                                    if let Some(storage) = self.storage.get() {
                                        storage.add_channel_points(site.id(), &entry.channel, delta);
                                    }
                                    let mut sess = self.session_earned.borrow_mut();
                                    let prev = sess
                                        .entry((platform, entry.channel.to_ascii_lowercase()))
                                        .or_insert(0);
                                    *prev = prev.saturating_add(delta);
                                }
                                matched = true;
                            }
                        }
                        if matched {
                            self.refresh_session_points_hud();
                            self.update_user_badges();
                            if matches!(*self.modal.borrow(), ActiveModal::Options) {
                                self.refresh_options_lists();
                            }
                        }
                    }
                    if matched {
                        let site_name = match site {
                            stream::Site::Twitch => "Twitch",
                            stream::Site::Kick => "Kick",
                            _ => "Stream",
                        };
                        let msg = match (amount, total_balance) {
                            (Some(added), Some(bal)) => format!(
                                "{site_name} ({channel}): Claimed +{added} pts (Balance: {bal})"
                            ),
                            (None, Some(bal)) => {
                                format!("{site_name} ({channel}): Claimed bonus (Balance: {bal})")
                            }
                            (Some(added), None) => {
                                format!("{site_name} ({channel}): Claimed +{added} channel points")
                            }
                            (None, None) => {
                                format!("{site_name} ({channel}): Claimed bonus channel points")
                            }
                        };
                        self.toast(&msg, Duration::from_secs(4));
                    }
                }
            }
        }
    }

    pub(crate) fn load_cached_user_avatar(&self, platform: Platform) -> bool {
        if self.user_avatars.borrow().contains_key(&platform) {
            return true;
        }
        if let Some(storage) = self.storage.get()
            && let Some(cached) = storage.cached_image(&format!("user:{}", platform.slug()))
            && let Some(img) = rgba_to_slint_image(cached.width, cached.height, &cached.rgba)
        {
            self.user_avatars.borrow_mut().insert(platform, img);
            return true;
        }
        false
    }

    pub(crate) fn request_user_profile(&self, platform: Platform) {
        if self.load_cached_user_avatar(platform) {
            self.refresh_accounts_hud();
            self.update_user_badges();
            return;
        }
        if !self.user_avatar_requested.borrow_mut().insert(platform) {
            return;
        }
        if let Some(auth) = self.auth.borrow().as_ref() {
            auth.fetch_profile(platform);
        }
    }

    pub(crate) fn active_stream_platform(&self) -> Option<Platform> {
        let stream = self.stream.borrow();
        let s = stream.as_ref()?;
        let site = stream::Site::from_url(&s.info.page_url);
        Platform::from_site(site)
    }

    pub(crate) fn active_live_target(&self) -> Option<(Platform, String)> {
        let stream = self.stream.borrow();
        let s = stream.as_ref()?;
        if !s.info.is_live {
            return None;
        }
        let site = stream::Site::from_url(&s.info.page_url);
        let platform =
            Platform::from_site(site).filter(|p| matches!(p, Platform::Twitch | Platform::Kick))?;
        let handle = stream::info::channel_from_live_url(&s.info.page_url)
            .or_else(|| s.info.channel.clone())?;
        Some((platform, handle))
    }

    pub(crate) fn update_user_badges(&self) {
        let Some(overlay) = self.overlay.get() else {
            return;
        };
        if !self.playback.get().loaded && self.watch_states.borrow().is_empty() {
            overlay.hud().set_user_badges(Vec::new());
            return;
        }
        let store = auth::global();
        let active_platform = self.active_stream_platform();
        let mut platforms: Vec<Platform> = Vec::new();
        for p in [Platform::Twitch, Platform::Kick] {
            if store.is_signed_in(p)
                && (self.watch_states.borrow().contains_key(&p) || active_platform == Some(p))
            {
                platforms.push(p);
            }
        }
        if let Some(active) = active_platform
            && store.is_signed_in(active)
            && !platforms.contains(&active)
        {
            platforms.push(active);
        }

        let mut items = Vec::with_capacity(platforms.len());
        let states = self.watch_states.borrow();
        for platform in platforms {
            if !self.load_cached_user_avatar(platform)
                && self.user_avatar_requested.borrow_mut().insert(platform)
                && let Some(auth) = self.auth.borrow().as_ref()
            {
                auth.fetch_profile(platform);
            }
            let name = store
                .username(platform)
                .unwrap_or_else(|| platform.display_name().to_owned());
            let avatar = self.user_avatars.borrow().get(&platform).cloned();
            let has_avatar = avatar.is_some();
            let state = states.get(&platform);
            let health = state.and_then(|s| s.health);
            let health_code = match health {
                Some(WatchHealth::Active) => 1,
                Some(WatchHealth::Connecting | WatchHealth::Reconnecting) => 2,
                Some(WatchHealth::AuthError | WatchHealth::Offline) => 3,
                None => 0,
            };
            if self.badges_minimal.get() && health_code == 3 {
                continue;
            }
            let pts_text = state.and_then(|s| s.balance).map(|bal| {
                let base = ui::hud::format_points(bal);
                if state.is_some_and(|s| s.earned > 0) {
                    let gained = state.map_or(0, |s| s.earned);
                    format!("{base} (+{gained})")
                } else {
                    base
                }
            });
            let elapsed =
                state.map(|s| ui::hud::format_watch_duration(s.started_at.elapsed().as_secs()));
            let base_status = match health {
                Some(WatchHealth::AuthError) => Some("Session expired".to_owned()),
                Some(WatchHealth::Offline) => Some("Offline".to_owned()),
                Some(WatchHealth::Reconnecting) => Some(
                    pts_text
                        .or_else(|| elapsed.clone())
                        .unwrap_or_else(|| "Reconnecting...".to_owned()),
                ),
                Some(WatchHealth::Connecting) => {
                    Some(pts_text.unwrap_or_else(|| "Connecting...".to_owned()))
                }
                Some(WatchHealth::Active) => match (pts_text, elapsed) {
                    (Some(p), Some(t)) => Some(format!("{p} · {t}")),
                    (Some(p), None) => Some(p),
                    (None, Some(t)) => Some(format!("Active · {t}")),
                    (None, None) => Some("Watch time active".to_owned()),
                },
                None => pts_text,
            };
            let subtitle = match (base_status, state) {
                (Some(st_text), Some(ws)) if ws.pinned && active_platform != Some(platform) => {
                    format!("{st_text} · {}", ws.channel)
                }
                (Some(st_text), _) => st_text,
                (None, _) => String::new(),
            };
            let channel_name = if let Some(ws) = state {
                ws.channel.clone()
            } else if platform == Platform::YouTube {
                self.stream
                    .borrow()
                    .as_ref()
                    .and_then(|s| s.info.channel.clone())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            items.push(UserBadgeItem {
                site_id: platform.site_id(),
                name: name.into(),
                subtitle: subtitle.into(),
                channel: channel_name.into(),
                avatar: avatar.unwrap_or_default(),
                has_avatar,
                health: health_code,
            });
        }
        overlay.hud().set_user_badges(items);
    }

    pub(crate) fn refresh_session_points_hud(&self) {
        let Some(overlay) = self.overlay.get() else {
            return;
        };
        let sess = self.session_earned.borrow();
        let states = self.watch_states.borrow();
        let mut by_key: HashMap<(Platform, String), (u32, u64, Option<u32>)> = HashMap::new();
        for (platform, ws) in states.iter() {
            if ws.channel.is_empty() {
                continue;
            }
            let ch = ws.channel.to_ascii_lowercase();
            let pts = sess
                .get(&(*platform, ch.clone()))
                .copied()
                .unwrap_or(0)
                .max(ws.earned);
            by_key.insert(
                (*platform, ch),
                (pts, ws.started_at.elapsed().as_secs(), ws.balance),
            );
        }
        for ((platform, ch), pts) in sess.iter() {
            if *pts > 0 {
                by_key
                    .entry((*platform, ch.clone()))
                    .or_insert((*pts, 0, None));
            }
        }
        drop(states);
        drop(sess);

        let mut entries: Vec<(Platform, String, u32, u64, Option<u32>)> = by_key
            .into_iter()
            .map(|((platform, ch), (pts, secs, bal))| (platform, ch, pts, secs, bal))
            .collect();
        entries.sort_by(|a, b| (a.0.site_id(), &a.1).cmp(&(b.0.site_id(), &b.1)));
        let items: Vec<SessionPointsItem> = entries
            .into_iter()
            .filter_map(|(platform, ch, pts, secs, bal)| {
                let site = match platform {
                    Platform::Twitch => stream::Site::Twitch,
                    Platform::Kick => stream::Site::Kick,
                    _ => return None,
                };
                let avatar = self.load_or_request_channel_avatar(site, &ch);
                let has_avatar = avatar.is_some();
                let points_text = match bal {
                    Some(b) if pts > 0 => format!("{} (+{pts})", ui::hud::format_points(b)),
                    Some(b) => ui::hud::format_points(b),
                    None => format!("+{pts} pts"),
                };
                Some(SessionPointsItem {
                    site_id: platform.site_id(),
                    channel: ch.into(),
                    points_text: points_text.into(),
                    watch_time_text: ui::hud::format_watch_duration(secs).into(),
                    avatar: avatar.unwrap_or_default(),
                    has_avatar,
                })
            })
            .collect();
        overlay.hud().set_session_points(items);
    }

    pub(crate) fn update_points_watcher(&self) {
        let target = self.stream.borrow().as_ref().and_then(|s| {
            if !s.info.is_live {
                return None;
            }
            let site = stream::Site::from_url(&s.info.page_url);
            if !matches!(site, stream::Site::Twitch | stream::Site::Kick) {
                return None;
            }
            let handle = stream::info::channel_from_live_url(&s.info.page_url)
                .or_else(|| s.info.channel.clone())?;
            Some((site, s.info.page_url.clone(), handle))
        });

        self.flush_watch_time();
        match target {
            Some((site, page_url, handle)) => {
                if let Some(platform) = Platform::from_site(site) {
                    let mut states = self.watch_states.borrow_mut();
                    states.retain(|&p, st| p == platform || st.pinned);
                    let keep_pinned = states
                        .get(&platform)
                        .is_some_and(|st| st.pinned && st.channel.eq_ignore_ascii_case(&handle));
                    let same_channel = states
                        .get(&platform)
                        .is_some_and(|st| st.channel.eq_ignore_ascii_case(&handle));
                    let prev_balance = if same_channel {
                        states.get(&platform).and_then(|st| st.balance)
                    } else {
                        None
                    };
                    let prev_initial = if same_channel {
                        states.get(&platform).and_then(|st| st.initial_balance)
                    } else {
                        None
                    };
                    let prev_earned = if same_channel {
                        states.get(&platform).map_or(0, |st| st.earned)
                    } else {
                        0
                    };
                    let prev_persisted_watch = if same_channel {
                        states
                            .get(&platform)
                            .map_or(0, |st| st.persisted_watch_secs)
                    } else {
                        0
                    };
                    let prev_health = if same_channel {
                        states.get(&platform).and_then(|st| st.health)
                    } else {
                        None
                    };
                    let prev_started = if same_channel {
                        states
                            .get(&platform)
                            .map_or_else(Instant::now, |st| st.started_at)
                    } else {
                        Instant::now()
                    };
                    states.insert(
                        platform,
                        WatchTrackState {
                            channel: handle.clone(),
                            balance: prev_balance,
                            initial_balance: prev_initial,
                            earned: prev_earned,
                            persisted_earned: prev_earned,
                            persisted_watch_secs: prev_persisted_watch,
                            health: prev_health,
                            pinned: keep_pinned,
                            started_at: prev_started,
                        },
                    );
                }
                if let Some(storage) = self.storage.get() {
                    let key = match site {
                        stream::Site::Twitch => Some(LAST_TWITCH_CHANNEL_KEY),
                        stream::Site::Kick => Some(LAST_KICK_CHANNEL_KEY),
                        _ => None,
                    };
                    if let Some(k) = key
                        && let Some(norm) = normalize_channel_handle(&handle)
                    {
                        storage.set_preference(k, norm);
                    }
                }
                if let Some(points) = self.points.borrow().as_ref() {
                    points.watch_live(site, page_url, handle);
                }
            }
            None => {
                self.watch_states.borrow_mut().retain(|_, st| st.pinned);
                if let Some(points) = self.points.borrow().as_ref() {
                    points.stop_unpinned();
                }
            }
        }
        self.refresh_accounts_hud();
        self.refresh_session_points_hud();
        self.update_user_badges();
    }

    pub(crate) fn drain_channel_owner(&self) {
        let outcomes = match self.resolver.borrow().as_ref() {
            Some(r) => r.drain_channel_owner(),
            None => return,
        };
        let current_url = self
            .stream
            .borrow()
            .as_ref()
            .map(|s| s.info.page_url.clone());
        let mut any_channel_cached = false;
        for outcome in outcomes {
            let outcome = match outcome {
                stream::ChannelDetails::Owner(outcome) => outcome,
                stream::ChannelDetails::YouTube { reference, result } => {
                    self.apply_saved_channel_profile(reference, result);
                    continue;
                }
            };
            if let Some((w, h, raw)) = outcome.avatar.as_ref() {
                let site = stream::Site::from_url(&outcome.page_url);
                if matches!(site, stream::Site::Twitch | stream::Site::Kick)
                    && let Some(handle) = stream::info::channel_from_live_url(&outcome.page_url)
                {
                    let site_slug = if site == stream::Site::Twitch {
                        "twitch"
                    } else {
                        "kick"
                    };
                    let key = format!("channel:{site_slug}:{}", handle.to_ascii_lowercase());
                    if let Some(img) = rgba_to_slint_image(*w, *h, raw) {
                        if let Some(storage) = self.storage.get() {
                            storage.save_cached_image(&key, *w, *h, raw.clone());
                        }
                        self.channel_avatars.borrow_mut().insert(key, img);
                        any_channel_cached = true;
                    }
                }
            }
            if current_url.as_deref() != Some(outcome.page_url.as_str()) {
                continue;
            }
            let name = outcome.name.as_deref().unwrap_or("");
            let avatar = outcome
                .avatar
                .as_ref()
                .and_then(|(w, h, raw)| rgba_to_slint_image(*w, *h, raw));
            if (!name.is_empty() || avatar.is_some())
                && let Some(overlay) = self.overlay.get()
            {
                overlay.hud().set_owner(name, avatar);
            }
        }
        if any_channel_cached {
            if matches!(*self.modal.borrow(), ActiveModal::Options) {
                self.refresh_options_lists();
            }
            if matches!(*self.modal.borrow(), ActiveModal::Accounts) {
                self.refresh_session_points_hud();
            }
        }
    }

    pub(crate) fn start_channel_thumb_loader(
        self: &Rc<Self>,
        pending: Vec<(usize, String, String)>,
        channel_name: String,
    ) {
        if pending.is_empty() {
            return;
        }
        if let Some(prev) = self.channel_thumb_cancel.borrow_mut().take() {
            prev.store(true, std::sync::atomic::Ordering::Release);
        }
        let workers = pending.len().min(6);
        let queue = std::sync::Arc::new(parking_lot::Mutex::new(std::collections::VecDeque::from(
            pending,
        )));
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        *self.channel_thumb_cancel.borrow_mut() = Some(std::sync::Arc::clone(&cancelled));
        let (tx, rx) = crossbeam_channel::unbounded::<(usize, String, u32, u32, Vec<u8>)>();
        for i in 0..workers {
            let queue = std::sync::Arc::clone(&queue);
            let cancelled = std::sync::Arc::clone(&cancelled);
            let tx = tx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("channel-thumbs-{i}"))
                .spawn(move || {
                    loop {
                        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                            break;
                        }
                        let next = queue.lock().pop_front();
                        let Some((idx, id, url)) = next else {
                            break;
                        };
                        if stream::http::validate_public_url(&url).is_ok()
                            && let Ok(bytes) = stream::http::get_bytes(&url, &[])
                            && !cancelled.load(std::sync::atomic::Ordering::Acquire)
                            && let Ok(decoded) = stream::http::decode_image_bounded(&bytes)
                        {
                            let rgba = decoded.to_rgba8();
                            let w = rgba.width();
                            let h = rgba.height();
                            if tx.send((idx, id, w, h, rgba.into_raw())).is_err() {
                                break;
                            }
                        }
                    }
                });
        }
        drop(tx);
        let weak = Rc::downgrade(self);
        self.channel_thumb_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(16),
            move || {
                let Some(app) = weak.upgrade() else {
                    cancelled.store(true, std::sync::atomic::Ordering::Release);
                    return;
                };
                if !matches!(*app.modal.borrow(), ActiveModal::ChannelVideos) {
                    cancelled.store(true, std::sync::atomic::Ordering::Release);
                    app.channel_thumb_timer.stop();
                    return;
                }
                loop {
                    match rx.try_recv() {
                        Ok((idx, id, w, h, raw)) => {
                            let Some(img) = rgba_to_slint_image(w, h, &raw) else {
                                continue;
                            };
                            {
                                let mut cache = app.channel_thumbs.borrow_mut();
                                if cache.len() >= 200
                                    && !cache.contains_key(&id)
                                    && let Some(evict) = cache.keys().next().cloned()
                                {
                                    cache.remove(&evict);
                                }
                                cache.insert(id, img.clone());
                            }
                            if let (Some(v), Some(overlay)) =
                                (app.channel_videos.borrow().get(idx), app.overlay.get())
                            {
                                overlay.hud().update_channel_item(
                                    idx,
                                    format_channel_video_item(v, &channel_name, Some(img)),
                                );
                            }
                        }
                        Err(crossbeam_channel::TryRecvError::Empty) => break,
                        Err(crossbeam_channel::TryRecvError::Disconnected) => {
                            app.channel_thumb_timer.stop();
                            break;
                        }
                    }
                }
            },
        );
    }
}

//! Opening files and links, resolving streams, and seekbar previews.

use crate::*;

impl App {
    pub(crate) fn toast(&self, text: &str, duration: Duration) {
        info!("toast: {text}");
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().show_toast(text, duration);
        }
    }

    /// Opens a file or a link, as pasted, given on the command line or by a plugin.
    pub(crate) fn open(&self, target: String) {
        let target = target.trim().trim_matches('"').trim();
        if target.is_empty() {
            return;
        }
        if stream::is_link(target) {
            self.open_link(target.to_owned());
            return;
        }
        let path = Path::new(target);
        if path.is_absolute() && path.exists() {
            self.open_file(target.to_owned());
        } else {
            warn!("not a file nor a link: {target}");
            self.toast("Not a file or a link", ERROR_TOAST);
        }
    }

    pub(crate) fn open_file(&self, path: String) {
        let subtitle = Path::new(&path);
        if subtitle
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("srt"))
        {
            if self.playback.get().loaded && !self.intro_active.get() {
                let title = subtitle
                    .file_name()
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
                self.send(PlayerCommand::AddSubtitle {
                    url: path,
                    title,
                    language: String::new(),
                });
            } else {
                self.toast("Open a video before adding subtitles", ERROR_TOAST);
            }
            return;
        }
        if let Some(resolver) = self.resolver.borrow().as_ref() {
            resolver.cancel();
        }
        self.pending_link.take();
        self.stream.borrow_mut().take();
        self.stop_switching();
        stream::proxy::set_open_video(None);
        self.stream_fallback_tried.set(false);
        self.stream_recover_start.set(None);
        self.intro_active.set(false);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_intro_mode(false);
            overlay.hud().hide_loading();
            overlay.hud().clear_owner();
        }
        self.send(PlayerCommand::LoadFile(path));
    }

    pub(crate) fn open_link(&self, url: String) {
        self.stream_fallback_tried.set(false);
        self.stream_recover_start.set(None);
        self.open_started.set(Some(Instant::now()));
        let site = stream::Site::from_url(&url);
        let cached = stream::cache_get(&url).or_else(|| {
            (site == stream::Site::YouTube)
                .then(|| stream::youtube::extract_video_id(&url))
                .flatten()
                .and_then(|id| stream::cache_get(&stream::youtube::canonical_url(&id)))
        });
        if let Some(info) = cached {
            debug!(url, "using cached stream info");
            if let Some(resolver) = self.resolver.borrow().as_ref() {
                resolver.cancel();
            }
            if let Some(overlay) = self.overlay.get() {
                overlay.hud().show_loading(site, &site.opening_label(&url));
            }
            self.apply_resolved_stream(url, info);
            return;
        }
        let request = self
            .resolver
            .borrow()
            .as_ref()
            .and_then(|resolver| resolver.resolve(url.clone()));
        if request.is_some() {
            self.pending_link.replace(Some(PendingLink::Resolving {
                site,
                url: url.clone(),
            }));
            if let Some(overlay) = self.overlay.get() {
                overlay.hud().show_loading(site, &site.opening_label(&url));
            }
        } else {
            self.pending_link.take();
            self.intro_active.set(false);
            if let Some(overlay) = self.overlay.get() {
                overlay.hud().set_intro_mode(false);
            }
            // Without the net thread, mpv may still manage a direct link.
            self.send(PlayerCommand::LoadFile(url));
        }
    }

    pub(crate) fn paste(self: &Rc<Self>, host: HWND) {
        if let Some(Clipboard::Text(text)) = win32::clipboard(host) {
            if self.paste_into_modal(&text) {
                return;
            }
            debug!(length = text.len(), "pasted text");
            self.open(text);
            return;
        }
        if let Some(Clipboard::File(path)) = win32::clipboard(host) {
            self.open(path);
        } else {
            self.toast("Nothing to paste", ERROR_TOAST);
        }
    }

    /// Copies the link of what is playing, or of what is being opened.
    pub(crate) fn copy_link(&self, host: HWND) {
        let opening = self.pending_link.borrow().as_ref().map(|link| match link {
            PendingLink::Resolving { url, .. } | PendingLink::LoadingStream { url, .. } => {
                url.clone()
            }
        });
        let link = opening.or_else(|| {
            let stream = self.stream.borrow();
            stream.as_ref().map(|stream| stream.info.page_url.clone())
        });
        let Some(link) = link else {
            self.toast("No video link to copy", Duration::from_secs(2));
            return;
        };
        if win32::set_clipboard_text(host, &link) {
            self.toast("Link copied", Duration::from_secs(2));
        } else {
            self.toast("Could not copy the link", ERROR_TOAST);
        }
    }

    /// Asks for the sponsored parts of the current stream, unless they are known already.
    pub(crate) fn update_sponsors(&self) {
        let video_id = self
            .stream
            .borrow()
            .as_ref()
            .filter(|stream| self.skip_sponsors.get() && !stream.info.is_live)
            .and_then(|stream| stream::youtube::extract_video_id(&stream.info.page_url));
        let Some(video_id) = video_id else {
            self.sponsors.take();
            self.show_sponsors();
            return;
        };
        if self.sponsors.borrow().video_id() == video_id {
            return;
        }
        self.sponsors
            .replace(stream::sponsor::Skipper::new(video_id.clone()));
        self.show_sponsors();
        if let Some(resolver) = self.resolver.borrow().as_ref() {
            resolver.fetch_sponsor_segments(video_id);
        }
    }

    fn show_sponsors(&self) {
        if let Some(overlay) = self.overlay.get() {
            overlay
                .hud()
                .set_sponsor_ranges(self.sponsors.borrow().ranges());
        }
    }

    pub(crate) fn drain_sponsors(&self) {
        let (outcomes, ad_break) = match self.resolver.borrow().as_ref() {
            Some(resolver) => (
                resolver.drain_sponsor_segments(),
                resolver.ad_break_started(),
            ),
            None => return,
        };
        for outcome in outcomes {
            if self.sponsors.borrow().video_id() == outcome.video_id {
                self.sponsors.borrow_mut().set_segments(outcome.segments);
                self.show_sponsors();
            }
        }
        if ad_break {
            self.toast(
                "Twitch ad break — waiting for the stream",
                Duration::from_secs(8),
            );
        }
    }

    /// Skips the sponsored part at `position`, if there is one. Returns where to.
    pub(crate) fn skip_sponsor(&self, position: f64) -> Option<f64> {
        // While a link opens, positions may still be those of the video before.
        if self.pending_link.borrow().is_some() {
            return None;
        }
        let (target, skipped) = self.sponsors.borrow_mut().advance(position)?;
        self.send(PlayerCommand::SeekExact(target));
        self.toast(
            &format!("Skipped sponsor ({})", ui::hud::format_time(skipped as f32)),
            Duration::from_secs(3),
        );
        Some(target)
    }

    pub(crate) fn drain_resolved(&self) {
        let (outcomes, latest) = match self.resolver.borrow().as_ref() {
            Some(resolver) => (resolver.drain(), resolver.latest()),
            None => return,
        };
        for resolved in outcomes {
            if resolved.request != latest {
                debug!(
                    request = resolved.request,
                    "a link resolved too late, ignoring it"
                );
                continue;
            }
            match resolved.result {
                Ok(info) => {
                    stream::cache_put(&resolved.url, &info);
                    self.apply_resolved_stream(resolved.url, info);
                }
                Err(ResolveError::Missing) => {
                    let site = self
                        .pending_link
                        .take()
                        .map(|pending| pending.into_parts().0)
                        .unwrap_or_else(|| stream::Site::from_url(&resolved.url));
                    self.intro_active.set(false);
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_intro_mode(false);
                        overlay
                            .hud()
                            .show_loading_failed(site, &site.failed_label(&resolved.url));
                    }
                    self.send(PlayerCommand::LoadFile(resolved.url));
                }
                Err(ResolveError::Failed(text)) => {
                    warn!("failed to open {}: {text}", resolved.url);
                    let site = self
                        .pending_link
                        .take()
                        .map(|pending| pending.into_parts().0)
                        .unwrap_or_else(|| stream::Site::from_url(&resolved.url));
                    if let Some(overlay) = self.overlay.get() {
                        overlay
                            .hud()
                            .show_loading_failed(site, &site.failed_label(&resolved.url));
                    }
                }
            }
        }
    }

    pub(crate) fn apply_resolved_stream(&self, requested_url: String, info: StreamInfo) {
        if crate::core::perf::enabled()
            && let Some(started) = self.open_started.take()
        {
            info!(
                "[perf] open -> resolved ({}): {} ms",
                info.source,
                started.elapsed().as_millis()
            );
        }
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().hide_toast();
            overlay
                .hud()
                .set_site(stream::Site::from_url(&info.page_url));
        }
        if let Some(thumb_url) = info.thumbnail.clone() {
            download_history_thumbnail(info.page_url.clone(), thumb_url);
        }
        let quality = self
            .downloading_quality(&info)
            .unwrap_or_else(|| info.pick_quality(self.stream_height.get()));
        self.pending_link.replace(Some(PendingLink::LoadingStream {
            site: stream::Site::from_url(&requested_url),
            url: requested_url,
        }));
        self.stream.replace(Some(Stream {
            info,
            quality,
            resolved: Instant::now(),
        }));
        let start = self.stream_recover_start.take();
        self.load_stream(start);
    }

    /// Loads the stream in its current quality.
    pub(crate) fn load_stream(&self, start: Option<f64>) {
        self.stop_switching();
        let warmed = self.warmed.take();
        let load = {
            let stream = self.stream.borrow();
            let Some(Stream { info, quality, .. }) = stream.as_ref() else {
                return;
            };
            let Some(chosen) = info.qualities.get(*quality) else {
                return;
            };
            info!("stream quality: {} (via {})", chosen.label, info.source);
            let yt_video_id = (!info.is_live)
                .then(|| stream::youtube::extract_video_id(&info.page_url))
                .flatten();
            let mut is_hls_vod = false;
            let mut audio_only = false;
            let cache_id = (!info.is_live)
                .then(|| stream::shared::cache_id(&info.page_url))
                .flatten();
            stream::proxy::set_open_video(cache_id.clone());
            // Opening comes before any download.
            stream::proxy::set_player_starving(!info.is_live);
            let shared = self.shared_urls(info, *quality);
            self.playing_shared.set(shared.is_some());
            self.shared_start.set(start);
            let (video_url, audio_url) = if let Some(shared) = shared {
                audio_only = chosen.kind == QualityKind::AudioOnly;
                shared
            } else if let Some(master) = info.hls_master_url.as_deref() {
                if chosen.kind == QualityKind::AudioOnly {
                    audio_only = true;
                    is_hls_vod = !info.is_live;
                    (
                        stream::proxy::local_hls(master, 360, None, yt_video_id.as_deref()),
                        None,
                    )
                } else {
                    let max_height = chosen.height.unwrap_or(0);
                    is_hls_vod = !info.is_live;
                    if is_hls_vod && !warmed {
                        let resume_at = start
                            .or_else(|| {
                                self.storage
                                    .get()
                                    .and_then(|s| s.resume_point(&info.page_url))
                            })
                            .unwrap_or(0.0);
                        stream::proxy::prefetch_opening(master, max_height, None, resume_at);
                    }
                    (
                        stream::proxy::local_hls(master, max_height, None, yt_video_id.as_deref()),
                        None,
                    )
                }
            } else if chosen.kind == QualityKind::VideoOnly
                && let Some(audio) = info.audio.as_deref()
            {
                if stream::proxy::is_googlevideo_url(&chosen.url)
                    && stream::proxy::is_googlevideo_url(audio)
                {
                    let v = stream::proxy::local_url(
                        &chosen.url,
                        chosen.content_length,
                        chosen.mime.as_deref().unwrap_or("video/mp4"),
                    );
                    let a = stream::proxy::local_url(
                        audio,
                        info.audio_content_length,
                        info.audio_mime.as_deref().unwrap_or("audio/mp4"),
                    );
                    (stream::proxy::edl_source(&v, &a), None)
                } else {
                    (chosen.url.clone(), Some(audio.to_owned()))
                }
            } else if stream::proxy::is_googlevideo_url(&chosen.url) {
                let proxied = stream::proxy::local_url(
                    &chosen.url,
                    chosen.content_length,
                    chosen.mime.as_deref().unwrap_or("video/mp4"),
                );
                (proxied, None)
            } else if info.is_live
                && self.block_ads.get()
                && stream::Site::from_url(&info.page_url) == stream::Site::Twitch
            {
                (stream::proxy::local_twitch(&chosen.url), None)
            } else {
                (chosen.url.clone(), None)
            };
            StreamLoad {
                page_url: info.page_url.clone(),
                video_url,
                audio_url,
                title: info.title.clone(),
                channel: info.channel.clone(),
                channel_id: info.channel_id.clone(),
                user_agent: info.user_agent.clone(),
                referer: info.referer.clone(),
                start,
                live: info.is_live,
                is_hls_vod,
                audio_only,
                is_personal: self.private_mode.get(),
                initial_cache_ranges: cache_id
                    .as_deref()
                    .map(stream::disk_cache::load_time_ranges)
                    .unwrap_or_default(),
                load_id: 0,
            }
        };
        self.intro_active.set(false);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_intro_mode(false);
            overlay.hud().clear_owner();
        }
        self.send(PlayerCommand::LoadStream(load));
        self.update_sponsors();
        self.find_saved();
        self.update_menu();
    }

    /// A file or stream has loaded, known by its path or page.
    pub(crate) fn loaded(&self, path: &str) {
        let board = {
            let mut stream = self.stream.borrow_mut();
            if stream
                .as_ref()
                .is_some_and(|stream| stream.info.page_url != path)
            {
                stream.take();
            }
            stream
                .as_ref()
                .and_then(|stream| stream.info.storyboard.clone())
        };
        self.update_sponsors();
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_site(stream::Site::from_url(path));
        }
        if !stream::is_link(path) {
            self.flush_watch_time();
            self.watch_states.borrow_mut().retain(|_, st| st.pinned);
            if let Some(points) = self.points.borrow().as_ref() {
                points.stop_unpinned();
            }
        }
        self.update_user_badges();
        self.update_menu();
        let source = match board {
            Some(board) => Some(Source::Storyboard(board)),
            None if !stream::is_link(path) && Path::new(path).is_absolute() => {
                Some(Source::File(path.to_owned()))
            }
            None => None,
        };
        let generation = {
            let mut preview = self.preview.borrow_mut();
            let generation = preview.generation + 1;
            *preview = Preview {
                generation,
                tile_seconds: match &source {
                    Some(Source::Storyboard(board)) => Some(board.tile_seconds),
                    _ => None,
                },
                available: source.is_some(),
                ..Preview::default()
            };
            generation
        };
        debug!(available = source.is_some(), "seekbar previews");
        if let Some(thumbs) = self.thumbs.borrow().as_ref() {
            thumbs.open(generation, source);
        }
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_preview(None);
        }
    }

    /// The pointer is over the seekbar, at `fraction` of it.
    pub(crate) fn preview(&self, fraction: f64) {
        let Some(duration) = self.duration.get().filter(|duration| *duration > 0.0) else {
            return;
        };
        let (image, request) = {
            let mut preview = self.preview.borrow_mut();
            if !preview.available {
                return;
            }
            let spacing = preview.spacing(duration);
            if !spacing.is_finite() || spacing <= 0.0 {
                return;
            }
            let key = (fraction.clamp(0.0, 1.0) * duration / spacing) as u32;
            if preview.hovered == Some(key) {
                return;
            }
            preview.hovered = Some(key);
            let image = preview.images.get(&key).cloned();
            let request = (image.is_none() && preview.requested != Some(key)).then(|| {
                preview.requested = Some(key);
                (preview.generation, key, f64::from(key) * spacing)
            });
            (image, request)
        };
        trace!(cached = image.is_some(), "seekbar hovered");
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_preview(image);
        }
        if let Some((generation, key, seconds)) = request
            && let Some(thumbs) = self.thumbs.borrow().as_ref()
        {
            thumbs.request(generation, key, seconds);
        }
    }

    pub(crate) fn drain_thumbnails(&self) {
        let thumbnails = match self.thumbs.borrow().as_ref() {
            Some(thumbs) => thumbs.drain(),
            None => return,
        };
        let shown = {
            let mut preview = self.preview.borrow_mut();
            let mut shown = None;
            for thumbnail in thumbnails {
                if thumbnail.generation != preview.generation {
                    continue;
                }
                let Some(image) =
                    rgba_to_slint_image(thumbnail.width, thumbnail.height, &thumbnail.rgba)
                else {
                    continue;
                };
                if preview.hovered == Some(thumbnail.key) {
                    debug!(key = thumbnail.key, "showing a seekbar preview");
                    shown = Some(image.clone());
                }
                if preview.requested == Some(thumbnail.key) {
                    preview.requested = None;
                }
                if preview.images.len() >= 200
                    && !preview.images.contains_key(&thumbnail.key)
                    && let Some(&evict_key) = preview
                        .images
                        .keys()
                        .find(|&&k| preview.hovered != Some(k))
                {
                    preview.images.remove(&evict_key);
                }
                preview.images.insert(thumbnail.key, image);
            }
            shown
        };
        if let Some(image) = shown
            && let Some(overlay) = self.overlay.get()
        {
            overlay.hud().set_preview(Some(image));
        }
    }

    pub(crate) fn screenshot_folder(&self) -> PathBuf {
        if let Some(custom) = self.screenshot_dir.borrow().as_ref() {
            return custom.clone();
        }
        default_screenshot_folder()
    }

    pub(crate) fn set_screenshot_folder(&self, folder: Option<String>) {
        let folder = folder
            .map(|f| f.trim().to_owned())
            .filter(|f| !f.is_empty());
        if let Some(storage) = self.storage.get() {
            storage.set_preference(SCREENSHOT_DIR_KEY, folder.clone().unwrap_or_default());
        }
        self.screenshot_dir.replace(folder.map(PathBuf::from));
        self.show_screenshot_folder();
    }

    pub(crate) fn show_screenshot_folder(&self) {
        let folder = self.screenshot_folder();
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_screenshot_folder(
                &folder.to_string_lossy(),
                self.screenshot_dir.borrow().is_some(),
            );
        }
    }

    pub(crate) fn take_screenshot(&self) {
        if !self.playback.get().loaded || self.intro_active.get() {
            self.toast("Nothing playing to screenshot", Duration::from_secs(2));
            return;
        }
        let dir = self.screenshot_folder();
        let title = self
            .stream
            .borrow()
            .as_ref()
            .map(|s| s.info.title.clone())
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                let t = self.media_title.borrow();
                let trimmed = t.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            })
            .unwrap_or_else(|| "Laterna".to_owned());
        let is_live = self.stream.borrow().as_ref().is_some_and(|s| s.info.is_live);
        let pos = if is_live { None } else { self.position.get() };
        let dest = build_screenshot_path(&dir, &title, pos, unix_now());
        self.send(PlayerCommand::TakeScreenshot {
            dest,
            include_subtitles: true,
        });
    }
}

fn default_screenshot_folder() -> PathBuf {
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(profile).join("Pictures").join("Laterna");
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local).join("Laterna").join("screenshots");
    }
    std::env::temp_dir().join("Laterna").join("screenshots")
}

fn sanitize_screenshot_stem(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.chars() {
        if out.chars().count() >= 64 {
            break;
        }
        if matches!(
            ch,
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
        ) || ch.is_control()
        {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim_matches(|c: char| c == ' ' || c == '.');
    if trimmed.is_empty() {
        "Laterna".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn build_screenshot_path(
    dir: &Path,
    title: &str,
    position: Option<f64>,
    unix_secs: i64,
) -> PathBuf {
    let stem = sanitize_screenshot_stem(title);
    let stamp = match position.filter(|p| p.is_finite() && *p >= 0.0) {
        Some(secs) => {
            let total = secs.round() as u64;
            let h = total / 3600;
            let m = (total % 3600) / 60;
            let s = total % 60;
            format!("{h:02}-{m:02}-{s:02}")
        }
        None => format!("live_{}", unix_secs.max(0)),
    };
    let base = format!("{stem}_{stamp}");
    let first = dir.join(format!("{base}.png"));
    if !first.exists() {
        return first;
    }
    for n in 2..10_000 {
        let candidate = dir.join(format!("{base}_{n}.png"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{base}_{}.png", unix_secs.max(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_path_sanitizes_and_avoids_collisions() {
        let dir = std::env::temp_dir().join(format!("laterna_ss_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);

        let p1 = build_screenshot_path(&dir, "My: Video / Test?*", Some(3661.0), 1000);
        assert_eq!(
            p1.file_name().and_then(|n| n.to_str()),
            Some("My_ Video _ Test___01-01-01.png")
        );
        let _ = std::fs::write(&p1, b"png");
        let p2 = build_screenshot_path(&dir, "My: Video / Test?*", Some(3661.0), 1000);
        assert_eq!(
            p2.file_name().and_then(|n| n.to_str()),
            Some("My_ Video _ Test___01-01-01_2.png")
        );
        let p_live = build_screenshot_path(&dir, "...", None, 12345);
        assert_eq!(
            p_live.file_name().and_then(|n| n.to_str()),
            Some("Laterna_live_12345.png")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

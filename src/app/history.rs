//! Watch History items: listing, picking, editing, removing, and cache clearing.

use std::sync::mpsc;

use crate::*;

impl App {
    pub(crate) fn toggle_private_mode(&self) {
        let next = !self.private_mode.get();
        self.private_mode.set(next);
        self.send(PlayerCommand::SetPersonalMode(next));
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_private_mode_active(next);
        }
        self.toast(
            if next {
                "Private Mode ON (saving to Personal History)"
            } else {
                "Private Mode OFF"
            },
            Duration::from_secs(2),
        );
    }

    pub(crate) fn refresh_history(self: &Rc<Self>, personal: bool) {
        self.history_thumb_timer.stop();
        let entries = self
            .storage
            .get()
            .map(|storage| {
                if personal {
                    storage.recent_personal_history(100)
                } else {
                    storage.recent_history(100)
                }
            })
            .unwrap_or_default();
        let now = unix_now();
        let thumbs = self.history_thumbs.borrow();
        let sizes = self.history_cache_sizes.borrow();
        let mut rows = Vec::with_capacity(entries.len());
        // Shown at once from what is already known; the worker fills in the rest.
        let items: Vec<HistoryItem> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let thumb = thumbs.get(&entry.path).cloned();
                rows.push(LoadRow {
                    index,
                    path: entry.path.clone(),
                    thumb: thumb.is_none(),
                });
                let size = sizes.get(&entry.path).map_or("", String::as_str);
                format_history_item(entry, now, thumb, size)
            })
            .collect();
        drop(thumbs);
        drop(sizes);
        self.history.replace(entries);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_history(items);
        }
        let loads = spawn_loader(rows, true);
        let weak = Rc::downgrade(self);
        self.history_thumb_timer
            .start(slint::TimerMode::Repeated, LOAD_POLL, move || {
                if let Some(app) = weak.upgrade() {
                    app.take_history_loads(&loads, now);
                }
            });
    }

    /// Takes in a few of the history worker's results, so that no tick takes long.
    fn take_history_loads(&self, loads: &mpsc::Receiver<Load>, now: i64) {
        for _ in 0..LOADS_PER_TICK {
            let load = match loads.try_recv() {
                Ok(load) => load,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.history_thumb_timer.stop();
                    return;
                }
            };
            match load {
                Load::Thumb {
                    index,
                    path,
                    width,
                    height,
                    pixels,
                } => {
                    let Some(image) = rgba_to_slint_image(width, height, &pixels) else {
                        continue;
                    };
                    self.remember_thumb(path.clone(), image);
                    self.update_history_row(index, &path, now);
                }
                Load::CacheSize { index, path, text } => {
                    let previous = self
                        .history_cache_sizes
                        .borrow_mut()
                        .insert(path.clone(), text.clone());
                    if previous.as_deref().unwrap_or("") != text {
                        self.update_history_row(index, &path, now);
                    }
                }
                Load::TotalCache(bytes) => {
                    let text = if bytes > 0 {
                        format!("Clear cache ({})", stream::disk_cache::format_bytes(bytes))
                    } else {
                        String::new()
                    };
                    if let Some(overlay) = self.overlay.get() {
                        overlay.hud().set_total_cache_text(&text);
                    }
                }
            }
        }
    }

    /// Rebuilds one history row from what is known about it, if it still shows `path`.
    fn update_history_row(&self, index: usize, path: &str, now: i64) {
        let history = self.history.borrow();
        let Some(entry) = history.get(index).filter(|entry| entry.path == path) else {
            return;
        };
        let thumb = self.history_thumbs.borrow().get(path).cloned();
        let sizes = self.history_cache_sizes.borrow();
        let size = sizes.get(path).map_or("", String::as_str);
        if let Some(overlay) = self.overlay.get() {
            overlay
                .hud()
                .update_history_item(index, format_history_item(entry, now, thumb, size));
        }
    }

    /// Keeps a decoded thumbnail for the next time its row is shown.
    pub(crate) fn remember_thumb(&self, path: String, image: slint::Image) {
        let mut thumbs = self.history_thumbs.borrow_mut();
        if thumbs.len() >= MAX_REMEMBERED_THUMBS
            && !thumbs.contains_key(&path)
            && let Some(evict) = thumbs.keys().next().cloned()
        {
            thumbs.remove(&evict);
        }
        thumbs.insert(path, image);
    }

    /// Clears video caches on another thread, since that deletes up to gigabytes of files, then
    /// shows the new sizes if Watch History is still open.
    fn clear_cache_in_background(
        self: &Rc<Self>,
        clear: impl FnOnce() + Send + 'static,
        done: Option<&'static str>,
    ) {
        let work = move || {
            clear();
            stream::proxy::clear_memory_cache();
        };
        let handle = match std::thread::Builder::new()
            .name("laterna-cache-clear".into())
            .spawn(work)
        {
            Ok(handle) => handle,
            Err(err) => {
                warn!(%err, "could not start clearing the cache");
                self.toast("Could not clear the cache", ERROR_TOAST);
                return;
            }
        };
        let weak = Rc::downgrade(self);
        let handle = RefCell::new(Some(handle));
        self.cache_clear_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(50),
            move || {
                let Some(app) = weak.upgrade() else {
                    return;
                };
                if handle.borrow().as_ref().is_some_and(|h| !h.is_finished()) {
                    return;
                }
                app.cache_clear_timer.stop();
                if let Some(handle) = handle.borrow_mut().take()
                    && handle.join().is_err()
                {
                    warn!("clearing the cache failed");
                }
                let personal = match *app.modal.borrow() {
                    ActiveModal::History { personal } => Some(personal),
                    _ => None,
                };
                if let Some(personal) = personal {
                    app.refresh_history(personal);
                }
                if let Some(text) = done {
                    app.toast(text, Duration::from_secs(2));
                }
            },
        );
    }

    pub(crate) fn hover_history(self: &Rc<Self>, index: usize) {
        let Some(path) = self
            .history
            .borrow()
            .get(index)
            .map(|entry| entry.path.clone())
        else {
            return;
        };
        if stream::Site::from_url(&path) != stream::Site::YouTube
            || stream::cache_get(&path).is_some()
        {
            return;
        }
        let weak = Rc::downgrade(self);
        self.history_hover_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(350),
            move || {
                let Some(app) = weak.upgrade() else {
                    return;
                };
                if let Some(resolver) = app.resolver.borrow().as_ref() {
                    resolver.prefetch(path.clone());
                }
            },
        );
    }

    pub(crate) fn pick_history(&self, index: usize) {
        let path = self
            .history
            .borrow()
            .get(index)
            .map(|entry| entry.path.clone());
        self.close_modals();
        if let Some(path) = path {
            self.open(path);
        }
    }

    pub(crate) fn pick_search(&self, index: usize) {
        let path = self
            .search_results
            .borrow()
            .get(index)
            .map(|entry| entry.path.clone());
        self.close_modals();
        if let Some(path) = path {
            self.open(path);
        }
    }

    pub(crate) fn pick_channel_video(&self, index: usize) {
        let url = self
            .channel_videos
            .borrow()
            .get(index)
            .map(|v| v.url.clone());
        self.close_modals();
        if let Some(url) = url {
            self.open(url);
        }
    }

    pub(crate) fn hover_channel_video(self: &Rc<Self>, index: usize) {
        let Some(url) = self
            .channel_videos
            .borrow()
            .get(index)
            .map(|v| v.url.clone())
        else {
            return;
        };
        if stream::cache_get(&url).is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.history_hover_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(350),
            move || {
                let Some(app) = weak.upgrade() else {
                    return;
                };
                if let Some(resolver) = app.resolver.borrow().as_ref() {
                    resolver.prefetch(url.clone());
                }
            },
        );
    }

    pub(crate) fn move_history_to_personal(self: &Rc<Self>, index: usize) {
        let path = self
            .history
            .borrow()
            .get(index)
            .map(|entry| entry.path.clone());
        if let (Some(path), Some(storage)) = (path, self.storage.get()) {
            storage.set_history_personal(&path, true);
            self.refresh_history(false);
            self.toast("Moved to Personal History", Duration::from_secs(2));
        }
    }

    pub(crate) fn clear_history_cache(self: &Rc<Self>, index: usize) {
        let path = self
            .history
            .borrow()
            .get(index)
            .map(|entry| entry.path.clone());
        if let Some(path) = path
            && let Some(vid) = stream::shared::cache_id(&path)
        {
            self.history_cache_sizes.borrow_mut().remove(&path);
            self.clear_cache_in_background(
                move || stream::disk_cache::clear_video_cache(&vid),
                Some("Cleared video cache"),
            );
        }
    }

    pub(crate) fn clear_all_cache(self: &Rc<Self>) {
        self.history_cache_sizes.borrow_mut().clear();
        self.clear_cache_in_background(
            stream::disk_cache::clear_all_cache,
            Some("Cleared all video cache"),
        );
    }

    pub(crate) fn remove_history(self: &Rc<Self>, index: usize) {
        let personal = matches!(
            *self.modal.borrow(),
            ActiveModal::History { personal: true }
        );
        let path = self
            .history
            .borrow()
            .get(index)
            .map(|entry| entry.path.clone());
        if let (Some(path), Some(storage)) = (path, self.storage.get()) {
            storage.remove_history(&path);
            self.history_thumbs.borrow_mut().remove(&path);
            self.history_cache_sizes.borrow_mut().remove(&path);
            if let Some(thumb) = storage::history_thumb_path(&path) {
                let _ = std::fs::remove_file(thumb);
            }
            // The row goes at once; the total cache size follows once its files are gone.
            self.refresh_history(personal);
            if let Some(vid) = stream::shared::cache_id(&path) {
                self.clear_cache_in_background(
                    move || stream::disk_cache::clear_video_cache(&vid),
                    None,
                );
            }
        }
    }

    pub(crate) fn open_edit_history(&self, index: usize) {
        let personal = matches!(
            *self.modal.borrow(),
            ActiveModal::History { personal: true }
        );
        let Some(entry) = self.history.borrow().get(index).cloned() else {
            return;
        };
        let title = entry.title.clone().unwrap_or_default();
        let thumb = self.history_thumbs.borrow().get(&entry.path).cloned();
        *self.modal.borrow_mut() = ActiveModal::EditItem(EditState {
            path: entry.path,
            personal,
            title: title.clone(),
        });
        self.set_input_mode(win32::InputMode::TextInput);
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_edit_modal(true, &title, thumb);
        }
    }

    pub(crate) fn edit_pick_thumb(&self) {
        if !matches!(*self.modal.borrow(), ActiveModal::EditItem(_)) {
            return;
        }
        let Some(raw) = self.host_hwnd.get() else {
            return;
        };
        // Post asynchronously so `GetOpenFileNameW` never spins a modal loop inside a Slint callback.
        win32::request(
            HWND(raw as *mut std::ffi::c_void),
            win32::WindowAction::PickImageFile,
        );
    }

    pub(crate) fn apply_picked_thumb(&self, picked: String) {
        let (path, title) = match &*self.modal.borrow() {
            ActiveModal::EditItem(edit) => (edit.path.clone(), edit.title.clone()),
            _ => return,
        };
        let Some(dest) = storage::history_thumb_path(&path) else {
            return;
        };
        let Ok(meta) = std::fs::metadata(&picked) else {
            self.toast("Could not read that image", ERROR_TOAST);
            return;
        };
        if meta.len() > 16 * 1024 * 1024 {
            self.toast("Image file is too large", ERROR_TOAST);
            return;
        }
        let Ok(bytes) = std::fs::read(&picked) else {
            self.toast("Could not read that image", ERROR_TOAST);
            return;
        };
        let Ok(img) = crate::stream::http::decode_image_bounded(&bytes) else {
            self.toast("Could not read that image", ERROR_TOAST);
            return;
        };
        let resized = if img.width() > 480 || img.height() > 270 {
            img.resize(480, 270, image::imageops::FilterType::Triangle)
        } else {
            img
        };
        if let Some(dir) = dest.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if resized
            .to_rgb8()
            .save_with_format(&dest, image::ImageFormat::Jpeg)
            .is_err()
        {
            self.toast("Could not save thumbnail", ERROR_TOAST);
            return;
        }
        // Built from the pixels at hand instead of reading the file back.
        let rgba = resized.to_rgba8();
        if let Some(slint_img) = rgba_to_slint_image(rgba.width(), rgba.height(), rgba.as_raw()) {
            self.remember_thumb(path, slint_img.clone());
            if let Some(overlay) = self.overlay.get() {
                overlay.hud().set_edit_modal(true, &title, Some(slint_img));
            }
        }
    }

    pub(crate) fn edit_reset_thumb(&self) {
        let (path, title) = match &*self.modal.borrow() {
            ActiveModal::EditItem(edit) => (edit.path.clone(), edit.title.clone()),
            _ => return,
        };
        self.history_thumbs.borrow_mut().remove(&path);
        if let Some(dest) = storage::history_thumb_path(&path) {
            let _ = std::fs::remove_file(dest);
        }
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_edit_modal(true, &title, None);
        }
    }

    pub(crate) fn edit_save(self: &Rc<Self>) {
        let (path, personal, title) = match &*self.modal.borrow() {
            ActiveModal::EditItem(edit) => (edit.path.clone(), edit.personal, edit.title.clone()),
            _ => return,
        };
        if let Some(storage) = self.storage.get() {
            storage.update_history_item(&path, Some(title), None, true);
        }
        self.close_modals();
        self.toggle_history(personal);
    }

    pub(crate) fn edit_cancel(self: &Rc<Self>) {
        let personal = match &*self.modal.borrow() {
            ActiveModal::EditItem(edit) => edit.personal,
            _ => return,
        };
        self.close_modals();
        self.toggle_history(personal);
    }
}

/// How often the UI thread looks for the worker's results.
const LOAD_POLL: Duration = Duration::from_millis(16);
/// How many results one tick takes in, so a burst of thumbnails can't stall a frame.
const LOADS_PER_TICK: usize = 4;
/// The decoded thumbnails kept between panel openings, so memory stays bounded.
const MAX_REMEMBERED_THUMBS: usize = 200;

/// Thumbnails are shrunk to just cover this. Rows show them smaller still, but mpv captures local
/// videos in their full resolution, which would take up to 33 MB of memory each.
const THUMB_WIDTH: u32 = 480;
const THUMB_HEIGHT: u32 = 270;

/// A row the worker loads for.
pub(crate) struct LoadRow {
    pub(crate) index: usize,
    pub(crate) path: String,
    /// Whether to read its thumbnail: false when it is already remembered.
    pub(crate) thumb: bool,
}

/// What the worker found. Pixels instead of a `slint::Image`, which can't leave the UI thread.
pub(crate) enum Load {
    Thumb {
        index: usize,
        path: String,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
    CacheSize {
        index: usize,
        path: String,
        text: String,
    },
    TotalCache(u64),
}

/// Reads thumbnails and, with `cache_sizes`, measures video caches on its own thread, in row
/// order. It stops as soon as the receiver is dropped: when the panel closes or is refreshed.
pub(crate) fn spawn_loader(rows: Vec<LoadRow>, cache_sizes: bool) -> mpsc::Receiver<Load> {
    let (send, receive) = mpsc::channel();
    let work = move || {
        for row in rows {
            if row.thumb
                && let Some(load) = read_thumb(row.index, &row.path)
                && send.send(load).is_err()
            {
                return;
            }
            if cache_sizes && let Some(vid) = stream::shared::cache_id(&row.path) {
                let bytes = stream::disk_cache::video_cache_bytes(&vid);
                let load = Load::CacheSize {
                    index: row.index,
                    path: row.path,
                    text: stream::disk_cache::format_bytes(bytes),
                };
                if send.send(load).is_err() {
                    return;
                }
            }
        }
        if cache_sizes {
            // Last, since it walks the whole cache.
            let _ = send.send(Load::TotalCache(stream::disk_cache::total_cache_bytes()));
        }
    };
    if let Err(err) = std::thread::Builder::new()
        .name("laterna-history-loader".into())
        .spawn(work)
    {
        // The rows then simply keep what was already known.
        warn!(%err, "could not start loading history thumbnails");
    }
    receive
}

fn read_thumb(index: usize, path: &str) -> Option<Load> {
    let file = storage::history_thumb_path(path)?;
    // Most items have no thumbnail of their own.
    let modified = modified_at(&file);
    let bytes = std::fs::read(&file).ok()?;
    match crate::stream::http::decode_image_bounded(&bytes) {
        Ok(mut image) => {
            if let Some((width, height)) = shrunk_size(image.width(), image.height()) {
                image = image.resize_exact(width, height, image::imageops::FilterType::Triangle);
                replace_thumb(&file, &image, modified);
            }
            let rgba = image.into_rgba8();
            Some(Load::Thumb {
                index,
                path: path.to_owned(),
                width: rgba.width(),
                height: rgba.height(),
                pixels: rgba.into_raw(),
            })
        }
        Err(err) => {
            debug!(%err, file = %file.display(), "removing an unreadable thumbnail");
            let _ = std::fs::remove_file(&file);
            None
        }
    }
}

/// The size that just covers a thumbnail's box, or `None` if the image is no bigger than that.
fn shrunk_size(width: u32, height: u32) -> Option<(u32, u32)> {
    if width <= THUMB_WIDTH || height <= THUMB_HEIGHT {
        return None;
    }
    let scale = (f64::from(THUMB_WIDTH) / f64::from(width))
        .max(f64::from(THUMB_HEIGHT) / f64::from(height));
    let scaled = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
    Some((scaled(width), scaled(height)))
}

fn modified_at(file: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(file)
        .and_then(|meta| meta.modified())
        .ok()
}

/// Saves the shrunk thumbnail, so that the big one is only decoded once. Leaves the file alone if
/// it was changed or removed since `modified`.
fn replace_thumb(
    file: &Path,
    image: &image::DynamicImage,
    modified: Option<std::time::SystemTime>,
) {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = file.with_extension(format!("small.{}.{seq}", std::process::id()));
    let saved = image
        .to_rgb8()
        .save_with_format(&tmp, image::ImageFormat::Jpeg)
        .is_ok();
    let unchanged = modified.is_some() && modified_at(file) == modified;
    if !(saved && unchanged && std::fs::rename(&tmp, file).is_ok()) {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrinks_only_big_thumbnails() {
        assert_eq!(shrunk_size(3840, 2160), Some((480, 270)));
        assert_eq!(shrunk_size(1080, 1920), Some((480, 853)));
        assert_eq!(shrunk_size(1920, 816), Some((635, 270)));
        assert_eq!(shrunk_size(480, 360), None);
        assert_eq!(shrunk_size(480, 270), None);
    }

    #[test]
    fn replaces_a_thumbnail_unless_it_changed() {
        let file = std::env::temp_dir().join(format!("laterna_thumb_{}.jpg", std::process::id()));
        let size = || image::image_dimensions(&file).ok();
        let big = image::DynamicImage::new_rgb8(960, 540);
        assert!(
            big.save_with_format(&file, image::ImageFormat::Jpeg)
                .is_ok()
        );
        let small = image::DynamicImage::new_rgb8(480, 270);
        replace_thumb(&file, &small, Some(std::time::UNIX_EPOCH));
        assert_eq!(size(), Some((960, 540)));
        replace_thumb(&file, &small, modified_at(&file));
        assert_eq!(size(), Some((480, 270)));
        let _ = std::fs::remove_file(&file);
        replace_thumb(&file, &small, None);
        assert!(!file.exists());
    }
}

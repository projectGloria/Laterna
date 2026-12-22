//! Downloading the current video, and the panel that shows how far downloads are.

use std::sync::Arc;

use crate::stream::download::{self, Progress, Request, State};
use crate::stream::shared::{self, Choice};
use crate::ui::{DownloadRow, MenuRow};
use crate::*;

/// Long enough to read, short enough not to be in the way.
const NOTE_TOAST: Duration = Duration::from_secs(4);
/// How often the seekbar is told what a download has added to the cache.
const RANGES_INTERVAL: Duration = Duration::from_secs(1);
/// With less than this buffered, in seconds, downloads wait for the player.
const PLAYER_SHORT: f64 = 8.0;
/// How often moving to the download's quality is prepared again after seeking.
const SWITCH_ATTEMPTS: u32 = 3;

/// A downloaded copy of a video.
#[derive(Clone, Debug, PartialEq)]
pub struct Copy {
    choice: Choice,
    file: PathBuf,
}

/// Playback is about to move to the quality of the download.
#[derive(Clone, Copy)]
pub struct Switch {
    warmup: u64,
    quality: usize,
    attempts: u32,
}

impl App {
    /// Whether the open video can be downloaded. Otherwise tells why.
    fn can_download(&self) -> bool {
        let live = self
            .stream
            .borrow()
            .as_ref()
            .map(|stream| stream.info.is_live);
        let Some(live) = live else {
            self.toast("Open a video from a website to download it", NOTE_TOAST);
            return false;
        };
        if live {
            self.toast("Live streams can't be downloaded", NOTE_TOAST);
            return false;
        }
        true
    }

    /// Whether the open video is being downloaded, or waits for that.
    fn is_open_unfinished(&self) -> bool {
        let stream = self.stream.borrow();
        let downloads = self.downloads.borrow();
        stream
            .as_ref()
            .zip(downloads.as_ref())
            .is_some_and(|(stream, downloads)| {
                downloads.unfinished(&stream.info.page_url).is_some()
            })
    }

    /// The button: shows or hides a download under way, and otherwise offers the qualities.
    pub(crate) fn open_download_menu(&self) {
        if !self.can_download() {
            return;
        }
        if self.is_open_unfinished() {
            self.toggle_downloads();
            return;
        }
        // A file may have been deleted meanwhile.
        self.find_saved();
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().toggle_download_menu();
        }
    }

    /// Looks up which copies of the open video there are.
    pub(crate) fn find_saved(&self) {
        let page = self
            .stream
            .borrow()
            .as_ref()
            .map(|stream| stream.info.page_url.clone());
        let mut copies: Vec<Copy> = Vec::new();
        if let Some(page) = &page {
            let remembered = self
                .storage
                .get()
                .map(|storage| storage.downloads(page))
                .unwrap_or_default();
            let remembered = remembered.into_iter().filter_map(|(quality, file)| {
                let choice = Choice::from_name(&quality)?;
                let file = PathBuf::from(file);
                file.is_file().then_some((choice, file))
            });
            // Those from before Laterna remembered them.
            let named = stream::youtube::extract_video_id(page)
                .zip(self.download_folder())
                .map(|(id, folder)| download::find_copies(&folder, &id))
                .unwrap_or_default();
            for (choice, file) in remembered.chain(named) {
                if copies.iter().all(|copy| copy.choice != choice) {
                    copies.push(Copy { choice, file });
                }
            }
        }
        self.saved.replace(copies);
        self.show_downloads();
    }

    /// Puts the open video's download on the button, and its saved qualities in the menu.
    fn show_download_button(&self) {
        let Some(overlay) = self.overlay.get() else {
            return;
        };
        let stream = self.stream.borrow();
        let saved = self.saved.borrow();
        let downloads = self.downloads.borrow();
        let rows = stream
            .as_ref()
            .map(|stream| menu_rows(&stream.info, &saved))
            .unwrap_or_default();
        let running = stream
            .as_ref()
            .zip(downloads.as_ref())
            .and_then(|(stream, downloads)| downloads.unfinished(&stream.info.page_url))
            .map(|item| &item.state);
        let (state, percent) = button(running, !saved.is_empty());
        overlay.hud().set_can_download(stream.is_some());
        overlay.hud().set_download_menu(rows);
        overlay.hud().set_download_button(state, percent);
    }

    pub(crate) fn pick_download(&self, index: usize) {
        let choice = self
            .stream
            .borrow()
            .as_ref()
            .and_then(|stream| choices(&stream.info).get(index).map(|(choice, _)| *choice));
        let Some(choice) = choice else {
            return;
        };
        let saved = {
            let stream = self.stream.borrow();
            let saved = self.saved.borrow();
            stream
                .as_ref()
                .and_then(|stream| saved_copy(&stream.info, &saved, choice).cloned())
        };
        match saved {
            Some(copy) => {
                let folder = copy.file.parent().unwrap_or(&copy.file);
                win32::show_in_folder(Some(&copy.file), folder);
            }
            None => self.start_download(choice),
        }
    }

    /// The shortcut: saves the quality that is being watched, as much of it is there already. A
    /// video that is saved, or about to be, is only shown.
    pub(crate) fn download_watched(&self) {
        if !self.can_download() {
            return;
        }
        if self.is_open_unfinished() {
            self.set_downloads_open(true);
            return;
        }
        self.find_saved();
        if !self.saved.borrow().is_empty() {
            self.list_saved();
            self.set_downloads_open(true);
            return;
        }
        let choice = self
            .stream
            .borrow()
            .as_ref()
            .map(|stream| watched_choice(&stream.info, stream.quality));
        if let Some(choice) = choice {
            self.start_download(choice);
        }
    }

    /// Puts the open video's copies into the panel.
    fn list_saved(&self) {
        let stream = self.stream.borrow();
        let mut downloads = self.downloads.borrow_mut();
        let (Some(stream), Some(downloads)) = (stream.as_ref(), downloads.as_mut()) else {
            return;
        };
        let info = Arc::new(stream.info.clone());
        for copy in self.saved.borrow().iter().rev() {
            let folder = copy.file.parent().unwrap_or(&copy.file).to_path_buf();
            let request = Request {
                choice: copy.choice,
                info: Arc::clone(&info),
                resolved: stream.resolved,
                folder,
            };
            downloads.show_saved(request, copy.file.clone());
        }
    }

    /// Downloads the open video, and has the player use the same parts.
    pub(crate) fn start_download(&self, choice: Choice) {
        if !self.can_download() || self.is_open_unfinished() {
            return;
        }
        let Some(folder) = self.download_folder() else {
            self.toast("Choose a download folder in Options first", ERROR_TOAST);
            return;
        };
        let request = self.stream.borrow().as_ref().map(|stream| Request {
            choice,
            info: Arc::new(stream.info.clone()),
            resolved: stream.resolved,
            folder,
        });
        let Some(request) = request else {
            return;
        };
        let started = self
            .downloads
            .borrow_mut()
            .as_mut()
            .is_some_and(|downloads| downloads.start(request));
        if !started {
            self.toast("Downloads are not available", ERROR_TOAST);
            return;
        }
        if download::find_ffmpeg().is_none() {
            self.toast(
                "Downloading without ffmpeg, so the quality may be lower",
                NOTE_TOAST,
            );
        }
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().fly_to_download_button();
        }
        self.show_downloads();
        self.share_playback();
    }

    /// The quality that the video is being downloaded in, if the player can use the download's
    /// parts. From then on it gets them from the proxy.
    pub(crate) fn downloading_quality(&self, info: &StreamInfo) -> Option<usize> {
        let choice = {
            let downloads = self.downloads.borrow();
            let item = downloads.as_ref()?.unfinished(&info.page_url)?;
            if item.is_direct() {
                return None;
            }
            item.request.choice
        };
        if choice == Choice::AudioOnly
            || (choice == Choice::Best && download::exceeds_playlists(info))
            || download::find_ffmpeg().is_none()
        {
            return None;
        }
        let quality = choice.quality(info)?;
        shared::Source::new(info, quality)?;
        self.sharing.replace(Some(info.page_url.clone()));
        Some(quality)
    }

    /// Moves playback to the parts of the download that has just started, unless they are the same
    /// already. That takes a reload, so the parts it needs are fetched first.
    fn share_playback(&self) {
        let quality = {
            let stream = self.stream.borrow();
            let Some(stream) = stream.as_ref() else {
                return;
            };
            let current = stream.info.qualities.get(stream.quality);
            // Whoever only listens keeps doing so.
            if current.is_none_or(|quality| quality.kind == QualityKind::AudioOnly) {
                return;
            }
            let Some(quality) = self.downloading_quality(&stream.info) else {
                return;
            };
            let through_proxy = stream.info.hls_master_url.is_some() || self.playing_shared.get();
            if through_proxy && stream.quality == quality {
                return;
            }
            quality
        };
        self.prepare_switch(quality, 1);
    }

    fn prepare_switch(&self, quality: usize, attempts: u32) {
        let Some(position) = self.position.get() else {
            // Nothing plays yet that could be interrupted.
            self.switch_quality(quality);
            return;
        };
        let urls = self.stream.borrow().as_ref().and_then(|stream| {
            let info = &stream.info;
            if let Some(master) = &info.hls_master_url {
                let height = info.qualities.get(quality)?.height?;
                let id = shared::cache_id(&info.page_url);
                let url = stream::proxy::local_hls(master, height, None, id.as_deref());
                return Some(vec![url]);
            }
            let (video, audio) = self.shared_urls(info, quality)?;
            Some(std::iter::once(video).chain(audio).collect())
        });
        let Some(urls) = urls else {
            return;
        };
        info!(quality, position, "preparing to play from the download");
        self.switching.set(Some(Switch {
            warmup: stream::warmup::start(urls, position, self.duration.get()),
            quality,
            attempts,
        }));
    }

    pub(crate) fn stop_switching(&self) {
        if self.switching.take().is_some() {
            stream::warmup::stop();
        }
    }

    pub(crate) fn drain_warmups(&self) {
        let warmed = self.warmups.borrow().as_ref().map(|inbox| inbox.drain());
        for warmed in warmed.into_iter().flatten() {
            let Some(switch) = self.switching.get() else {
                continue;
            };
            if switch.warmup != warmed.id {
                continue;
            }
            self.switching.set(None);
            // It may have been cancelled meanwhile.
            let wanted = self.stream.borrow().as_ref().is_some_and(|stream| {
                self.downloads.borrow().as_ref().is_some_and(|downloads| {
                    downloads
                        .unfinished(&stream.info.page_url)
                        .is_some_and(|item| !item.is_direct())
                })
            });
            let (Some(until), true) = (warmed.until, wanted) else {
                info!(wanted, "keeping the current quality");
                continue;
            };
            let ready = self
                .position
                .get()
                .is_none_or(|position| position >= warmed.start - 1.0 && position + 4.0 < until);
            if ready {
                self.warmed.set(true);
                self.switch_quality(switch.quality);
            } else if switch.attempts < SWITCH_ATTEMPTS {
                self.prepare_switch(switch.quality, switch.attempts + 1);
            }
        }
    }

    fn switch_quality(&self, quality: usize) {
        if let Some(stream) = self.stream.borrow_mut().as_mut() {
            stream.quality = quality;
        }
        info!("playing from the download");
        self.load_stream(self.position.get());
    }

    /// Addresses at the proxy, which keeps what is watched so that a download needn't fetch it
    /// again. `None` if the video is played another way: YouTube's playlists always go through
    /// the proxy, and its separate files only for a download.
    pub(crate) fn shared_urls(
        &self,
        info: &StreamInfo,
        quality: usize,
    ) -> Option<(String, Option<String>)> {
        let sharing = self.sharing.borrow().as_deref() == Some(info.page_url.as_str());
        let url = &info.qualities.get(quality)?.url;
        if info.hls_master_url.is_some()
            || (stream::proxy::is_googlevideo_url(url) && !sharing)
            || page_host(&info.page_url)
                .is_some_and(|host| self.unshared_hosts.borrow().contains(host))
        {
            return None;
        }
        shared::Source::new(info, quality)?.for_player()
    }

    /// Goes back to the site's own addresses if playing through the proxy has failed. Returns
    /// `false` if that isn't what failed.
    pub(crate) fn stop_sharing(&self) -> bool {
        if !self.playing_shared.replace(false) {
            return false;
        }
        warn!("could not play through the proxy, playing directly");
        self.sharing.replace(None);
        if let Some(stream) = self.stream.borrow().as_ref()
            && let Some(host) = page_host(&stream.info.page_url)
        {
            self.unshared_hosts.borrow_mut().insert(host.to_owned());
        }
        let start = self.position.get().or(self.shared_start.get());
        self.load_stream(start);
        true
    }

    /// Has downloads wait while the player is short of data that is still to come.
    pub(crate) fn update_player_starving(&self, buffered: Option<f64>) {
        let short = match (buffered, self.position.get(), self.duration.get()) {
            (Some(buffered), Some(position), Some(duration)) => {
                buffered < PLAYER_SHORT && position + buffered < duration - 2.0
            }
            // Still opening. A live stream may never tell its duration.
            (_, _, None) => self
                .stream
                .borrow()
                .as_ref()
                .is_some_and(|stream| !stream.info.is_live),
            _ => false,
        };
        stream::proxy::set_player_starving(short);
    }

    /// Shows on the seekbar what the download of the open video has put into the cache.
    fn show_downloaded_ranges(&self) {
        if self
            .ranges_shown
            .get()
            .is_some_and(|shown| shown.elapsed() < RANGES_INTERVAL)
        {
            return;
        }
        let id = {
            let stream = self.stream.borrow();
            let downloads = self.downloads.borrow();
            stream
                .as_ref()
                .zip(downloads.as_ref())
                .map(|(stream, downloads)| (&stream.info.page_url, downloads))
                .filter(|(url, downloads)| downloads.items().iter().any(|item| item.url() == *url))
                .and_then(|(url, _)| shared::cache_id(url))
        };
        if let Some(id) = id {
            self.ranges_shown.set(Some(Instant::now()));
            let ranges = stream::disk_cache::load_time_ranges(&id);
            self.send(PlayerCommand::AddCacheRanges(ranges));
        }
    }

    pub(crate) fn toggle_downloads(&self) {
        self.set_downloads_open(!self.downloads_open.get());
    }

    pub(crate) fn set_downloads_open(&self, open: bool) {
        self.downloads_open.set(open);
        self.show_downloads();
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_downloads_open(open);
        }
    }

    /// A row's button: stops a download, tries it again, or shows its file.
    pub(crate) fn download_action(&self, index: usize) {
        let item = self.downloads.borrow().as_ref().and_then(|downloads| {
            let item = downloads.items().get(index)?;
            Some((item.request.folder.clone(), item.state.clone()))
        });
        let Some((folder, state)) = item else {
            return;
        };
        if let State::Done(file) = state {
            win32::show_in_folder(file.as_deref(), &folder);
            return;
        }
        if let Some(downloads) = self.downloads.borrow_mut().as_mut() {
            if state.is_unfinished() {
                downloads.cancel(index);
            } else {
                downloads.retry(index);
            }
        }
        self.show_downloads();
    }

    pub(crate) fn toggle_download_pause(&self, index: usize) {
        if let Some(downloads) = self.downloads.borrow_mut().as_mut() {
            downloads.toggle_pause(index);
        }
        self.show_downloads();
    }

    pub(crate) fn clear_downloads(&self) {
        if let Some(downloads) = self.downloads.borrow_mut().as_mut() {
            downloads.clear_finished();
        }
        self.show_downloads();
    }

    pub(crate) fn drain_downloads(self: &Rc<Self>) {
        let ended = self
            .downloads
            .borrow_mut()
            .as_mut()
            .and_then(|downloads| downloads.update());
        let Some(ended) = ended else {
            return;
        };
        for (request, state) in &ended {
            if let (State::Done(Some(file)), Some(storage)) = (state, self.storage.get())
                && let Some(file) = file.to_str()
            {
                let page = &request.info.page_url;
                storage.add_download(page, request.choice.name(), file.to_owned());
            }
        }
        if !ended.is_empty() {
            self.find_saved();
        }
        self.show_downloads();
        self.show_downloaded_ranges();
        self.update_tray(&ended);
        for (request, state) in ended {
            let title = shorten(&request.info.title);
            match state {
                State::Done(_) => self.toast(&format!("Downloaded {title}"), NOTE_TOAST),
                State::Failed(reason) => {
                    self.toast(
                        &format!("Could not download {title}: {reason}"),
                        ERROR_TOAST,
                    );
                }
                _ => {}
            }
        }
    }

    /// The rows are only kept up to date while they can be seen.
    pub(crate) fn show_downloads(&self) {
        self.show_download_button();
        if !self.downloads_open.get() {
            return;
        }
        let stream = self.stream.borrow();
        let open = stream.as_ref().map(|stream| stream.info.page_url.as_str());
        let rows = match self.downloads.borrow().as_ref() {
            Some(downloads) => downloads
                .items()
                .iter()
                .map(|item| {
                    let current = open == Some(item.url());
                    let info = &item.request.info;
                    row(info, item.request.choice, &item.state, current)
                })
                .collect(),
            None => Vec::new(),
        };
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_downloads(rows);
        }
    }

    /// The folder chosen in Options, or `Laterna` in the user's Downloads.
    fn download_folder(&self) -> Option<PathBuf> {
        self.download_dir
            .borrow()
            .clone()
            .or_else(|| Some(win32::downloads_folder()?.join("Laterna")))
    }

    /// `None` goes back to the default.
    pub(crate) fn set_download_folder(&self, folder: Option<String>) {
        if let Some(storage) = self.storage.get() {
            storage.set_preference(DOWNLOAD_DIR_KEY, folder.clone().unwrap_or_default());
        }
        self.download_dir.replace(folder.map(PathBuf::from));
        self.show_download_folder();
        self.find_saved();
    }

    pub(crate) fn show_download_folder(&self) {
        let folder = self.download_folder().unwrap_or_default();
        if let Some(overlay) = self.overlay.get() {
            overlay.hud().set_download_folder(
                &folder.to_string_lossy(),
                self.download_dir.borrow().is_some(),
            );
        }
    }
}

/// A folder as configured. Empty or relative ones don't count.
pub(crate) fn configured_folder(text: Option<String>) -> Option<PathBuf> {
    text.map(|text| PathBuf::from(text.trim()))
        .filter(|path| path.is_absolute())
}

/// Titles can be long, and a toast is one line.
fn shorten(title: &str) -> String {
    const LIMIT: usize = 48;
    if title.chars().count() <= LIMIT {
        return title.to_owned();
    }
    let start: String = title.chars().take(LIMIT - 1).collect();
    format!("{}…", start.trim_end())
}

fn page_host(page_url: &str) -> Option<&str> {
    page_url.split_once("://")?.1.split('/').next()
}

/// The choice that downloads this quality.
fn watched_choice(info: &StreamInfo, quality: usize) -> Choice {
    match info.qualities.get(quality) {
        Some(watched) if watched.kind == QualityKind::AudioOnly => Choice::AudioOnly,
        Some(watched) if quality > 0 || download::exceeds_playlists(info) => {
            watched.height.map_or(Choice::Best, Choice::Height)
        }
        _ => Choice::Best,
    }
}

/// What the download menu offers for a video.
fn choices(info: &StreamInfo) -> Vec<(Choice, String)> {
    let mut choices = Vec::new();
    let more = download::exceeds_playlists(info)
        .then_some(info.best_height)
        .flatten();
    if let Some(best) = info.qualities.first()
        && best.kind != QualityKind::AudioOnly
    {
        let label = match more {
            Some(height) => format!("Best ({height}p)"),
            None => format!("Best ({})", best.label),
        };
        choices.push((Choice::Best, label));
    }
    let skipped = usize::from(!choices.is_empty() && more.is_none());
    for quality in info.qualities.iter().skip(skipped) {
        match (quality.kind, quality.height) {
            (QualityKind::AudioOnly, _) => choices.push((Choice::AudioOnly, "Audio only".into())),
            (_, Some(height)) => choices.push((Choice::Height(height), quality.label.clone())),
            _ => {}
        }
    }
    choices
}

/// The copy of a quality, whether it was chosen by its height or as the best.
fn saved_copy<'a>(info: &StreamInfo, saved: &'a [Copy], choice: Choice) -> Option<&'a Copy> {
    // The best isn't always among the qualities.
    let quality = |choice: Choice| {
        (choice != Choice::Best || !download::exceeds_playlists(info))
            .then(|| choice.quality(info))
            .flatten()
    };
    saved.iter().find(|copy| {
        copy.choice == choice
            || quality(choice).is_some_and(|index| quality(copy.choice) == Some(index))
    })
}

/// The rows of the download menu.
fn menu_rows(info: &StreamInfo, saved: &[Copy]) -> Vec<MenuRow> {
    choices(info)
        .into_iter()
        .map(|(choice, label)| {
            let checked = saved_copy(info, saved, choice).is_some();
            MenuRow {
                label: if checked {
                    format!("{label} · Saved").into()
                } else {
                    label.into()
                },
                heading: false,
                checked,
            }
        })
        .collect()
}

/// What the button shows: 0 its arrow, 1 a percentage, 2 the same while paused, 3 that there is a
/// copy.
fn button(unfinished: Option<&State>, saved: bool) -> (i32, i32) {
    let percent = |progress: &Progress| (progress.fraction * 100.0).floor() as i32;
    match unfinished {
        Some(State::Running(progress)) => (1, percent(progress)),
        Some(State::Paused(progress)) => (2, percent(progress)),
        Some(State::Merging) => (1, 100),
        Some(_) => (1, 0),
        None => (if saved { 3 } else { 0 }, 0),
    }
}

/// What a choice comes to for this video.
fn quality_label(info: &StreamInfo, choice: Choice) -> String {
    if choice == Choice::Best
        && download::exceeds_playlists(info)
        && let Some(height) = info.best_height
    {
        return format!("{height}p");
    }
    match (
        choice,
        choice.quality(info).map(|index| &info.qualities[index]),
    ) {
        (Choice::AudioOnly, _) => "Audio".to_owned(),
        (_, Some(quality)) if quality.kind == QualityKind::AudioOnly => "Audio".to_owned(),
        (_, Some(quality)) => quality.label.clone(),
        (Choice::Height(height), None) => format!("{height}p"),
        (Choice::Best, None) => String::new(),
    }
}

fn row(info: &StreamInfo, choice: Choice, state: &State, current: bool) -> DownloadRow {
    let (kind, fraction, status) = match state {
        State::Queued => (0, 0.0, "Waiting".to_owned()),
        State::Running(progress) => (1, progress.fraction, describe_progress(progress)),
        State::Merging => (6, 1.0, "Merging video and audio…".to_owned()),
        State::Paused(progress) => (
            5,
            progress.fraction,
            format!("Paused · {:.0}%", (progress.fraction * 100.0).floor()),
        ),
        State::Done(_) => (2, 1.0, "Done".to_owned()),
        State::Failed(reason) => (3, 0.0, reason.clone()),
        State::Cancelled => (4, 0.0, "Cancelled".to_owned()),
    };
    DownloadRow {
        title: info.title.as_str().into(),
        quality: quality_label(info, choice).into(),
        current,
        status: status.into(),
        progress: fraction as f32,
        state: kind,
    }
}

fn describe_progress(progress: &Progress) -> String {
    if *progress == Progress::default() {
        return "Starting…".to_owned();
    }
    let mut parts = vec![format!("{:.0}%", (progress.fraction * 100.0).floor())];
    if let Some(total) = progress.total {
        parts.push(format_size(total));
    }
    if let Some(speed) = progress.speed {
        parts.push(format!("{}/s", format_size(speed)));
    }
    if let Some(eta) = progress.eta {
        parts.push(format!("{} left", ui::hud::format_time(eta as f32)));
    }
    parts.join(" · ")
}

fn format_size(bytes: f64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    if bytes >= 1024.0 * MB {
        format!("{:.2} GB", bytes / (1024.0 * MB))
    } else if bytes >= MB {
        format!("{:.1} MB", bytes / MB)
    } else {
        format!("{:.0} KB", bytes / 1024.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_what_is_known() {
        assert_eq!(describe_progress(&Progress::default()), "Starting…");
        let progress = Progress {
            fraction: 0.429,
            total: Some(29.1 * 1024.0 * 1024.0),
            speed: Some(900.0 * 1024.0),
            eta: Some(68.0),
        };
        assert_eq!(
            describe_progress(&progress),
            "42% · 29.1 MB · 900 KB/s · 1:08 left"
        );
        let unknown = Progress {
            fraction: 0.5,
            ..Progress::default()
        };
        assert_eq!(describe_progress(&unknown), "50%");
    }

    #[test]
    fn menu_offers_the_best_once() {
        let json = r#"{"webpage_url":"https://e.com/a","title":"T","formats":[
            {"url":"https://e.com/a.m4a","vcodec":"none","acodec":"aac"},
            {"url":"https://e.com/l.mp4","height":480,"vcodec":"avc1","acodec":"none"},
            {"url":"https://e.com/h.mp4","height":1080,"vcodec":"avc1","acodec":"none"}]}"#;
        let mut info = StreamInfo::parse(json, "").unwrap_or_else(|err| panic!("{err}"));
        let labels = |info: &StreamInfo| -> Vec<String> {
            choices(info).into_iter().map(|(_, label)| label).collect()
        };
        assert_eq!(labels(&info), ["Best (1080p)", "480p", "Audio only"]);
        info.best_height = Some(4320);
        assert_eq!(
            labels(&info),
            ["Best (4320p)", "1080p", "480p", "Audio only"]
        );
    }

    #[test]
    fn best_and_its_height_are_the_same_copy() {
        let json = r#"{"webpage_url":"https://e.com/a","title":"T","formats":[
            {"url":"https://e.com/a.m4a","vcodec":"none","acodec":"aac"},
            {"url":"https://e.com/l.mp4","height":480,"vcodec":"avc1","acodec":"none"},
            {"url":"https://e.com/h.mp4","height":1080,"vcodec":"avc1","acodec":"none"}]}"#;
        let mut info = StreamInfo::parse(json, "").unwrap_or_else(|err| panic!("{err}"));
        let copy = |choice| Copy {
            choice,
            file: PathBuf::new(),
        };
        let saved = [copy(Choice::Height(1080))];
        assert!(saved_copy(&info, &saved, Choice::Best).is_some());
        assert!(saved_copy(&info, &saved, Choice::Height(480)).is_none());
        let rows = menu_rows(&info, &saved);
        assert_eq!(rows[0].label, "Best (1080p) · Saved");
        assert!(rows[0].checked && !rows[1].checked);
        assert_eq!(quality_label(&info, Choice::Best), "1080p");
        assert_eq!(quality_label(&info, Choice::Height(480)), "480p");
        assert_eq!(quality_label(&info, Choice::Height(720)), "720p");
        assert_eq!(quality_label(&info, Choice::AudioOnly), "Audio");
        // Here the best is one that isn't listed.
        info.best_height = Some(4320);
        assert_eq!(quality_label(&info, Choice::Best), "4320p");
        assert!(saved_copy(&info, &saved, Choice::Best).is_none());
        assert!(saved_copy(&info, &saved, Choice::Height(1080)).is_some());
    }

    #[test]
    fn button_shows_the_open_download() {
        let progress = Progress {
            fraction: 0.459,
            ..Progress::default()
        };
        assert_eq!(button(None, false), (0, 0));
        assert_eq!(button(None, true), (3, 0));
        assert_eq!(button(Some(&State::Queued), true), (1, 0));
        assert_eq!(button(Some(&State::Running(progress)), false), (1, 45));
        assert_eq!(button(Some(&State::Paused(progress)), false), (2, 45));
        assert_eq!(button(Some(&State::Merging), false), (1, 100));
    }

    #[test]
    fn shortcut_takes_the_watched_quality() {
        let json = r#"{"webpage_url":"https://e.com/a","title":"T","formats":[
            {"url":"https://e.com/a.m4a","vcodec":"none","acodec":"aac"},
            {"url":"https://e.com/l.mp4","height":480,"vcodec":"avc1","acodec":"none"},
            {"url":"https://e.com/h.mp4","height":1080,"vcodec":"avc1","acodec":"none"}]}"#;
        let mut info = StreamInfo::parse(json, "").unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(watched_choice(&info, 0), Choice::Best);
        assert_eq!(watched_choice(&info, 1), Choice::Height(480));
        assert_eq!(watched_choice(&info, 2), Choice::AudioOnly);
        for quality in 0..3 {
            let choice = watched_choice(&info, quality);
            assert_eq!(choice.quality(&info), Some(quality));
        }
        // The best that is played isn't the best there is.
        info.best_height = Some(4320);
        assert_eq!(watched_choice(&info, 0), Choice::Height(1080));
    }

    #[test]
    fn only_absolute_folders_count() {
        assert_eq!(configured_folder(None), None);
        assert_eq!(configured_folder(Some(String::new())), None);
        assert_eq!(configured_folder(Some("Videos".into())), None);
        assert_eq!(
            configured_folder(Some(r" D:\Videos ".into())),
            Some(PathBuf::from(r"D:\Videos"))
        );
    }
}

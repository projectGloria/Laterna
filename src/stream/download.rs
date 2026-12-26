//! Saves videos to disk with yt-dlp, a few at a time, on a thread of its own.
//!
//! [`Downloads`] is the main thread's side: the list as the panel shows it. The thread only runs
//! yt-dlp and reports what it says.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::AbortHandle;
use tracing::{debug, error, info, warn};

use super::info::StreamInfo;
use super::shared::{Choice, Source, short_hash};
use super::{
    Site, error_line, find_tool, find_ytdlp, resolve_ytdlp, spawn_ytdlp, youtube, ytdlp_command,
};
use crate::core::mailbox::{Inbox, Outbox, mailbox};
use crate::platform::win32::{HostNotifier, Notice};

/// More at once mostly compete for the same connection, and sites throttle them.
const PARALLEL: usize = 2;
const UPDATE_INTERVAL: Duration = Duration::from_millis(250);
/// The share of the video when the sizes of the video and its audio aren't known.
const VIDEO_SHARE: f64 = 0.9;
/// Sites' addresses expire, so older ones are asked for again.
const FRESH: Duration = Duration::from_secs(30 * 60);
/// The most that YouTube's playlists offer. Above it, only its separate files do.
const SHARED_MAX_HEIGHT: u32 = 2160;
/// Where unfinished files are, inside the download folder.
const UNFINISHED: &str = "Unfinished";
/// Leaves room for the folder within what Windows allows for a path.
const NAME_LIMIT: &str = "150";

// How yt-dlp's lines that are meant for Laterna begin.
const PLAN: &str = "LATERNA-PLAN ";
const PROGRESS: &str = "LATERNA-PROGRESS ";
const STEP: &str = "LATERNA-STEP ";
const FILE: &str = "LATERNA-FILE ";

/// Best video with the best audio, or the best file that has both. YouTube also offers versions
/// upscaled by AI, whose IDs end in `-sr`; those are only taken if there is nothing else.
const BEST: &str = "bv*[format_id!$=-sr]+ba/b[format_id!$=-sr]/bv*+ba/b";
const BEST_AUDIO: &str = "ba[ext=m4a]/ba/b";
/// Without ffmpeg, video and audio can't be put together.
const BEST_SINGLE_FILE: &str = "b[format_id!$=-sr]/b";

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Progress {
    /// Of everything there is to download, from 0 to 1.
    pub fraction: f64,
    /// All bytes, if known.
    pub total: Option<f64>,
    /// Bytes per second.
    pub speed: Option<f64>,
    /// Seconds left for the current file.
    pub eta: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Queued,
    Running(Progress),
    /// Putting video and audio together.
    Merging,
    Paused(Progress),
    /// With the file, if yt-dlp named it.
    Done(Option<PathBuf>),
    Failed(String),
    Cancelled,
}

impl State {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Queued | Self::Running(_) | Self::Merging)
    }

    pub fn is_unfinished(&self) -> bool {
        self.is_active() || matches!(self, Self::Paused(_))
    }
}

/// What to download, and where to.
#[derive(Clone)]
pub struct Request {
    pub choice: Choice,
    /// As resolved for playback, at `resolved`.
    pub info: Arc<StreamInfo>,
    pub resolved: Instant,
    pub folder: PathBuf,
}

pub struct Item {
    pub request: Request,
    pub state: State,
    /// Tells updates of this attempt from those of a cancelled one.
    job: u64,
    /// How far it was when it was paused. It doesn't go back behind that.
    reached: f64,
    /// Whether sharing with the player has failed, so that yt-dlp talks to the site itself.
    direct: bool,
}

impl Item {
    pub fn url(&self) -> &str {
        &self.request.info.page_url
    }

    /// Whether sharing with the player has failed.
    pub fn is_direct(&self) -> bool {
        self.direct
    }

    pub fn title(&self) -> &str {
        &self.request.info.title
    }
}

enum Event {
    State(State),
    /// Sharing has failed. It starts over without.
    Direct,
}

struct Update {
    job: u64,
    event: Event,
}

enum Job {
    Start {
        job: u64,
        request: Request,
        direct: bool,
    },
    Stop(u64),
}

/// The main thread's side.
pub struct Downloads {
    jobs: Option<UnboundedSender<Job>>,
    inbox: Inbox<Update>,
    thread: Option<JoinHandle<()>>,
    list: List,
}

impl Downloads {
    pub fn spawn(notifier: HostNotifier) -> std::io::Result<Self> {
        let (jobs, receiver) = unbounded_channel();
        let (outbox, inbox) = mailbox(notifier, Notice::Stream);
        let thread = thread::Builder::new()
            .name("downloads".into())
            .spawn(move || download_thread(receiver, outbox))?;
        Ok(Self {
            jobs: Some(jobs),
            inbox,
            thread: Some(thread),
            list: List::default(),
        })
    }

    /// Newest first.
    pub fn items(&self) -> &[Item] {
        &self.list.items
    }

    /// The download of a page's video that is running, waiting or paused.
    pub fn unfinished(&self, page_url: &str) -> Option<&Item> {
        self.list.unfinished(page_url)
    }

    /// Returns `false` if this video is being downloaded already.
    pub fn start(&mut self, request: Request) -> bool {
        let job = self.list.add(request);
        self.send(job)
    }

    /// Lists a copy that was saved earlier, first and as done.
    pub fn show_saved(&mut self, request: Request, file: PathBuf) {
        self.list.show_saved(request, file);
    }

    pub fn cancel(&mut self, index: usize) {
        let job = self.list.cancel(index);
        self.send(job);
    }

    /// Tries a failed or cancelled download again.
    pub fn retry(&mut self, index: usize) {
        let job = self.list.retry(index);
        self.send(job);
    }

    /// Pauses a download, or continues a paused one.
    pub fn toggle_pause(&mut self, index: usize) {
        let job = self.list.toggle_pause(index);
        self.send(job);
    }

    /// Forgets the downloads that are over. Their files stay.
    pub fn clear_finished(&mut self) {
        self.list.items.retain(|item| item.state.is_unfinished());
    }

    /// Takes in what happened since the last call. Returns the requests and states of the downloads
    /// that ended, or `None` if nothing changed.
    pub fn update(&mut self) -> Option<Vec<(Request, State)>> {
        let updates = self.inbox.drain();
        if updates.is_empty() {
            return None;
        }
        Some(
            updates
                .into_iter()
                .filter_map(|update| self.list.apply(update))
                .collect(),
        )
    }

    fn send(&self, job: Option<Job>) -> bool {
        let Some(job) = job else {
            return false;
        };
        if !self
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(job).is_ok())
        {
            error!("the download thread is gone");
        }
        true
    }

    /// Stops the thread and every yt-dlp it runs. What they wrote so far stays, and is picked up
    /// when the same video is downloaded again.
    pub fn stop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            error!("the download thread panicked");
        }
    }
}

#[derive(Default)]
struct List {
    items: Vec<Item>,
    last_job: u64,
}

impl List {
    fn unfinished(&self, page_url: &str) -> Option<&Item> {
        self.items
            .iter()
            .find(|item| item.url() == page_url && item.state.is_unfinished())
    }

    /// Puts a download first. An earlier one of the same makes way for it. Nothing happens if the
    /// video is still being downloaded.
    fn add(&mut self, request: Request) -> Option<Job> {
        let url = &request.info.page_url;
        if self.unfinished(url).is_some() {
            return None;
        }
        self.items
            .retain(|item| item.url() != url || item.request.choice != request.choice);
        self.items.insert(
            0,
            Item {
                request,
                state: State::Queued,
                job: 0,
                reached: 0.0,
                direct: false,
            },
        );
        self.launch(0)
    }

    fn show_saved(&mut self, request: Request, file: PathBuf) {
        let url = &request.info.page_url;
        let same = |item: &Item| item.url() == url && item.request.choice == request.choice;
        let mut item = match self.items.iter().position(same) {
            Some(index) => self.items.remove(index),
            None => Item {
                request,
                state: State::Queued,
                job: 0,
                reached: 0.0,
                direct: false,
            },
        };
        if !item.state.is_unfinished() || item.job == 0 {
            item.state = State::Done(Some(file));
        }
        self.items.insert(0, item);
    }

    /// Queues a new attempt at the item.
    fn launch(&mut self, index: usize) -> Option<Job> {
        self.last_job += 1;
        let item = self.items.get_mut(index)?;
        item.job = self.last_job;
        item.state = State::Queued;
        Some(Job::Start {
            job: item.job,
            request: item.request.clone(),
            direct: item.direct,
        })
    }

    fn cancel(&mut self, index: usize) -> Option<Job> {
        let item = self.items.get_mut(index)?;
        if !item.state.is_unfinished() {
            return None;
        }
        item.state = State::Cancelled;
        Some(Job::Stop(item.job))
    }

    fn retry(&mut self, index: usize) -> Option<Job> {
        // Not next to another quality of the same video.
        let url = self.items.get(index)?.url();
        if self.unfinished(url).is_some() {
            return None;
        }
        let item = self.items.get_mut(index)?;
        item.direct = false;
        item.reached = 0.0;
        self.launch(index)
    }

    fn toggle_pause(&mut self, index: usize) -> Option<Job> {
        let item = self.items.get_mut(index)?;
        let progress = match item.state {
            State::Paused(_) => return self.launch(index),
            State::Running(progress) => progress,
            State::Queued => Progress {
                fraction: item.reached,
                ..Progress::default()
            },
            // Merging takes moments, and would have to start over.
            _ => return None,
        };
        item.reached = progress.fraction;
        item.state = State::Paused(progress);
        Some(Job::Stop(item.job))
    }

    /// Returns the title and state if this ended the download.
    fn apply(&mut self, update: Update) -> Option<(Request, State)> {
        let item = self
            .items
            .iter_mut()
            .find(|item| item.job == update.job && item.state.is_active())?;
        match update.event {
            Event::Direct => {
                item.direct = true;
                item.reached = 0.0;
                item.state = State::Running(Progress::default());
            }
            Event::State(State::Running(mut progress)) => {
                progress.fraction = progress.fraction.max(item.reached);
                item.state = State::Running(progress);
            }
            Event::State(state) => item.state = state,
        }
        (!item.state.is_active()).then(|| (item.request.clone(), item.state.clone()))
    }
}

fn download_thread(jobs: UnboundedReceiver<Job>, outbox: Outbox<Update>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            error!(%err, "could not start the download thread's runtime");
            return;
        }
    };
    // Dropping the tasks kills their yt-dlp.
    tokio::task::LocalSet::new().block_on(&runtime, serve(jobs, outbox));
    // Closing the app must not wait for a request that is still under way.
    runtime.shutdown_background();
    debug!("download thread finished");
}

async fn serve(mut jobs: UnboundedReceiver<Job>, outbox: Outbox<Update>) {
    let slots = Rc::new(Semaphore::new(PARALLEL));
    let mut tasks: Vec<(u64, AbortHandle)> = Vec::new();
    while let Some(job) = jobs.recv().await {
        tasks.retain(|(_, task)| !task.is_finished());
        match job {
            Job::Start {
                job,
                request,
                direct,
            } => {
                let slots = Rc::clone(&slots);
                let outbox = outbox.clone();
                let task = tokio::task::spawn_local(async move {
                    // Waits its turn; the semaphore is fair and never closed.
                    let _slot = slots.acquire().await;
                    let report = |event| {
                        outbox.send(Update { job, event });
                    };
                    let url = &request.info.page_url;
                    report(Event::State(State::Running(Progress::default())));
                    let state = match download(&request, direct, &report).await {
                        Ok(file) => {
                            info!(url, ?file, "downloaded");
                            State::Done(file)
                        }
                        Err(err) => {
                            warn!(url, "download failed: {err}");
                            State::Failed(err)
                        }
                    };
                    report(Event::State(state));
                });
                tasks.push((job, task.abort_handle()));
            }
            Job::Stop(job) => {
                for (_, task) in tasks.iter().filter(|(id, _)| *id == job) {
                    task.abort();
                }
            }
        }
    }
    for (_, task) in tasks {
        task.abort();
    }
}

/// Downloads the parts that the player uses too, if there are such, or else what yt-dlp finds.
/// Returns the file.
async fn download(
    request: &Request,
    direct: bool,
    report: &impl Fn(Event),
) -> Result<Option<PathBuf>, String> {
    let folder = &request.folder;
    std::fs::create_dir_all(folder)
        .map_err(|err| format!("could not create {}: {err}", folder.display()))?;
    let program = find_ytdlp().ok_or("yt-dlp not found")?;
    let ffmpeg = find_ffmpeg();
    let page = &request.info.page_url;

    if !direct && ffmpeg.is_some() {
        if let Some((info, format)) = shared_info(request).await {
            info!(page, choice = ?request.choice, folder = %folder.display(), "downloading, shared");
            let info = InfoFile::write(&info)?;
            let unfinished = Unfinished::new(request, "shared");
            let mut command = Command::new(&program);
            command.args(arguments(
                request,
                &unfinished.0,
                ffmpeg.as_deref(),
                Some(format),
            ));
            command.arg("--load-info-json").arg(&info.0);
            match run(command, ffmpeg.is_some(), report).await {
                Ok(file) => return Ok(file),
                Err(err) => warn!(page, "shared download failed, asking the site: {err}"),
            }
        }
        report(Event::Direct);
    }

    info!(page, choice = ?request.choice, folder = %folder.display(), "downloading");
    let unfinished = Unfinished::new(request, "direct");
    let (mut command, _cookies) = ytdlp_command(&program, Site::from_url(page));
    command.args(arguments(request, &unfinished.0, ffmpeg.as_deref(), None));
    command.arg("--").arg(page);
    run(command, ffmpeg.is_some(), report).await
}

/// What yt-dlp is to load and choose, for a video that the proxy can share.
async fn shared_info(request: &Request) -> Option<(serde_json::Value, &'static str)> {
    let page = request.info.page_url.clone();
    let info = if let Some(id) = youtube::extract_video_id(&page) {
        // Fast, and a paused download needs fresh addresses.
        tokio::task::spawn_blocking(move || youtube::resolve_youtube(&id, &page))
            .await
            .ok()?
            .inspect_err(|err| warn!("could not resolve again: {err}"))
            .ok()?
    } else if request.resolved.elapsed() > FRESH {
        resolve_ytdlp(&page).await.ok()?
    } else {
        StreamInfo::clone(&request.info)
    };
    let quality = request.choice.quality(&info)?;
    if request.choice == Choice::Best && exceeds_playlists(&info) {
        return None;
    }
    let source = Source::new(&info, quality)?;
    tokio::task::spawn_blocking(move || source.for_download(&info))
        .await
        .ok()?
}

/// Whether the site has more than Laterna plays, as YouTube does with 8K.
pub fn exceeds_playlists(info: &StreamInfo) -> bool {
    info.best_height
        .is_some_and(|height| height > SHARED_MAX_HEIGHT)
}

/// The file for `--load-info-json`, deleted when it is dropped.
struct InfoFile(PathBuf);

impl InfoFile {
    fn write(info: &serde_json::Value) -> Result<Self, String> {
        use std::io::Write as _;
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let rand_tag: u64 = rand::random();
        let name = format!(
            "laterna_download_{}_{number}_{rand_tag:016x}.json",
            std::process::id()
        );
        let path = std::env::temp_dir().join(name);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|err| format!("could not create {}: {err}", path.display()))?;
        if let Err(err) = f.write_all(info.to_string().as_bytes()) {
            drop(f);
            let _ = std::fs::remove_file(&path);
            return Err(format!("could not write {}: {err}", path.display()));
        }
        Ok(Self(path))
    }
}

/// Removes orphaned `laterna_download_*.json` files left behind by prior crashes.
pub fn cleanup_stale_info_files() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let my_pid = std::process::id();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(rest) = name.strip_prefix("laterna_download_")
            && name.ends_with(".json")
            && let Some(pid_str) = rest.split('_').next()
            && let Ok(pid) = pid_str.parse::<u32>()
            && pid != my_pid
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

impl Drop for InfoFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The folder of a download's partial files. Each quality has its own, as the partial files of
/// two would otherwise be mistaken for each other. Goes away once it is empty.
struct Unfinished(PathBuf);

impl Unfinished {
    fn new(request: &Request, kind: &str) -> Self {
        let name = format!("{}|{:?}|{kind}", request.info.page_url, request.choice);
        Self(request.folder.join(UNFINISHED).join(short_hash(&name)))
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        // Neither is removed while there is something in it.
        let _ = std::fs::remove_dir(&self.0);
        if let Some(parent) = self.0.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// Runs yt-dlp to its end. Returns the file.
async fn run(
    mut command: Command,
    has_ffmpeg: bool,
    report: &impl Fn(Event),
) -> Result<Option<PathBuf>, String> {
    command.stdin(Stdio::null());
    let (mut child, _job) = spawn_ytdlp(&mut command)?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err("could not read from yt-dlp".into());
    };

    let mut tracker = Tracker::default();
    let mut file = None;
    let mut errors = String::new();
    let mut reported: Option<Instant> = None;
    let mut stdout = Some(lines(stdout));
    let mut stderr = Some(lines(stderr));
    while stdout.is_some() || stderr.is_some() {
        let line = tokio::select! {
            line = next_line(&mut stdout) => line,
            line = next_line(&mut stderr) => line,
        };
        let Some(line) = line else { continue };
        if let Some(plan) = line.strip_prefix(PLAN) {
            tracker = Tracker::new(parse(plan).unwrap_or_default());
        } else if let Some(now) = line.strip_prefix(PROGRESS) {
            let Some(progress) = parse(now).map(|now| tracker.update(&now)) else {
                debug!(line, "unexpected progress");
                continue;
            };
            if reported.is_none_or(|at| at.elapsed() >= UPDATE_INTERVAL) {
                reported = Some(Instant::now());
                report(Event::State(State::Running(progress)));
            }
        } else if let Some(step) = line.strip_prefix(STEP) {
            if step == "started Merger" {
                report(Event::State(State::Merging));
            }
        } else if let Some(path) = line.strip_prefix(FILE) {
            file = parse::<PathBuf>(path);
        } else if line.starts_with("ERROR:") {
            if errors.len() < 16 * 1024 {
                errors.push_str(&line);
                errors.push('\n');
            }
        } else {
            debug!("yt-dlp: {line}");
        }
    }
    let status = child
        .wait()
        .await
        .map_err(|err| format!("yt-dlp failed: {err}"))?;
    if status.success() {
        Ok(file)
    } else {
        Err(explain(error_line(&errors), has_ffmpeg))
    }
}

/// Some sites, YouTube among them, may have no file with both video and sound.
fn explain(error: String, has_ffmpeg: bool) -> String {
    if !has_ffmpeg && error.contains("Requested format is not available") {
        return "this video needs ffmpeg, which was not found".into();
    }
    error
}

type Lines<R> = tokio::io::Split<BufReader<R>>;

fn lines<R: AsyncRead + Unpin>(pipe: R) -> Lines<R> {
    BufReader::new(pipe).split(b'\n')
}

/// The next line, or `None` with `pipe` cleared at its end. Never returns for a cleared one.
/// Nothing is lost if this is dropped while it waits.
async fn next_line<R: AsyncRead + Unpin>(pipe: &mut Option<Lines<R>>) -> Option<String> {
    const MAX_LINE_BYTES: usize = 64 * 1024;
    let Some(lines) = pipe.as_mut() else {
        return std::future::pending().await;
    };
    match lines.next_segment().await {
        Ok(Some(line)) => {
            let capped = if line.len() > MAX_LINE_BYTES {
                &line[..MAX_LINE_BYTES]
            } else {
                &line[..]
            };
            Some(String::from_utf8_lossy(capped).trim_end().to_owned())
        }
        _ => {
            *pipe = None;
            None
        }
    }
}

/// `LATERNA_FFMPEG`, then next to Laterna, then on PATH.
pub fn find_ffmpeg() -> Option<PathBuf> {
    find_tool("LATERNA_FFMPEG", "ffmpeg.exe")
}

/// `shared` is the format to take from an info file. Without it, yt-dlp asks the site.
fn arguments(
    request: &Request,
    unfinished: &Path,
    ffmpeg: Option<&Path>,
    shared: Option<&str>,
) -> Vec<std::ffi::OsString> {
    let choice = request.choice;
    // Names what isn't the best, so that several qualities can be next to each other.
    let suffix = match choice {
        Choice::Best => String::new(),
        Choice::Height(height) => format!(" {height}p"),
        Choice::AudioOnly => " audio".into(),
    };
    let format = shared.unwrap_or(match (choice, ffmpeg) {
        (Choice::AudioOnly, _) => BEST_AUDIO,
        (_, Some(_)) => BEST,
        (_, None) => BEST_SINGLE_FILE,
    });
    let mut args: Vec<std::ffi::OsString> = [
        "--ignore-config",
        "--encoding",
        "utf-8",
        "--no-playlist",
        // A page with several videos: the first, which is also the one Laterna plays.
        "--playlist-items",
        "1",
        "--no-warnings",
        // The proxy may hold a request back for the player for a while.
        "--socket-timeout",
        "60",
        "--newline",
        "--progress",
        "--no-simulate",
        "--windows-filenames",
        "--trim-filenames",
        NAME_LIMIT,
        "--merge-output-format",
        "mp4/mkv",
        "--format",
        format,
        "--print",
    ]
    .map(Into::into)
    .to_vec();
    args.push(
        format!("before_dl:{PLAN}%(requested_formats.:.{{vcodec,filesize,filesize_approx}})j")
            .into(),
    );
    args.push("--print".into());
    args.push(format!("after_move:{FILE}%(filepath)j").into());
    args.push("--progress-template".into());
    args.push(
        format!(
            "download:{PROGRESS}{{\"finished\":%(progress.downloaded_bytes)j,\
             \"total\":%(progress.total_bytes)j,\"estimate\":%(progress.total_bytes_estimate)j,\
             \"speed\":%(progress.speed)j,\"eta\":%(progress.eta)j,\"file\":%(info.format_id)j}}"
        )
        .into(),
    );
    args.push("--progress-template".into());
    args.push(format!("postprocess:{STEP}%(progress.status)s %(progress.postprocessor)s").into());
    args.push("--output".into());
    args.push(format!("%(title)s [%(id)s]{suffix}.%(ext)s").into());
    args.push("--paths".into());
    args.push(request.folder.clone().into());
    args.push("--paths".into());
    let mut temporary = std::ffi::OsString::from("temp:");
    temporary.push(unfinished);
    args.push(temporary);
    if shared.is_some() {
        // Everything comes from the proxy on this computer.
        args.extend(["--proxy", "", "--concurrent-fragments", "4"].map(Into::into));
    } else if let Choice::Height(height) = choice {
        // YouTube's qualities go by the shorter side, others by the height.
        let youtube = youtube::extract_video_id(&request.info.page_url).is_some();
        let field = if youtube { "res" } else { "height" };
        args.push("--format-sort".into());
        args.push(format!("{field}:{height}").into());
    }
    if let Some(ffmpeg) = ffmpeg {
        args.push("--ffmpeg-location".into());
        args.push(ffmpeg.into());
    }
    args
}

/// Finds copies of a video by their names, as [`arguments`] has yt-dlp write them.
pub fn find_copies(folder: &Path, id: &str) -> Vec<(Choice, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let choice = named_choice(entry.file_name().to_str()?, id)?;
            Some((choice, entry.path()))
        })
        .collect()
}

fn named_choice(name: &str, id: &str) -> Option<Choice> {
    let (_, rest) = name.rsplit_once(&format!("[{id}]"))?;
    // Unfinished files have more than one.
    let (suffix, extension) = rest.split_once('.')?;
    if extension.is_empty() || extension.contains('.') || extension == "part" {
        return None;
    }
    match suffix {
        "" => Some(Choice::Best),
        " audio" => Some(Choice::AudioOnly),
        _ => {
            let height = suffix.strip_prefix(' ')?.strip_suffix('p')?.parse().ok()?;
            Some(Choice::Height(height))
        }
    }
}

/// Reads JSON as yt-dlp's templates write it, with a bare `NA` for what it doesn't know.
fn parse<T: DeserializeOwned>(text: &str) -> Option<T> {
    serde_json::from_str(text)
        .or_else(|_| serde_json::from_str(&text.replace(":NA", ":null")))
        .ok()
}

/// One of the files that make up the video.
#[derive(Deserialize)]
struct Part {
    vcodec: Option<String>,
    filesize: Option<f64>,
    filesize_approx: Option<f64>,
}

#[derive(Deserialize)]
struct Now {
    finished: Option<f64>,
    total: Option<f64>,
    estimate: Option<f64>,
    speed: Option<f64>,
    eta: Option<f64>,
    file: Option<String>,
}

/// Adds the progress of the video's and the audio's file up to one that never goes back.
#[derive(Default)]
struct Tracker {
    /// How much of the whole each file is. Empty if there is only one.
    shares: Vec<f64>,
    total: Option<f64>,
    /// The file being downloaded, and how many came before it.
    file: Option<String>,
    index: usize,
    fraction: f64,
}

impl Tracker {
    fn new(parts: Vec<Part>) -> Self {
        let sizes: Option<Vec<f64>> = parts
            .iter()
            .map(|part| {
                part.filesize
                    .or(part.filesize_approx)
                    .filter(|size| *size > 0.0)
            })
            .collect();
        let total: Option<f64> = sizes
            .as_ref()
            .filter(|sizes| !sizes.is_empty())
            .map(|sizes| sizes.iter().sum());
        let shares = match (sizes, total) {
            (Some(sizes), Some(total)) => sizes.iter().map(|size| size / total).collect(),
            _ if parts.len() == 2 => parts
                .iter()
                .map(|part| match part.vcodec.as_deref() {
                    Some("none") => 1.0 - VIDEO_SHARE,
                    _ => VIDEO_SHARE,
                })
                .collect(),
            _ => vec![1.0 / parts.len().max(1) as f64; parts.len()],
        };
        Self {
            shares,
            total,
            ..Self::default()
        }
    }

    fn update(&mut self, now: &Now) -> Progress {
        if self.file.is_some() && self.file != now.file {
            self.index += 1;
        }
        self.file.clone_from(&now.file);
        let size = now.total.or(now.estimate).filter(|size| *size > 0.0);
        let part = match (now.finished, size) {
            (Some(finished), Some(size)) => (finished / size).clamp(0.0, 1.0),
            _ => 0.0,
        };
        let before: f64 = self.shares.iter().take(self.index).sum();
        let share = match self.shares.get(self.index) {
            Some(share) => *share,
            None if self.shares.is_empty() => 1.0,
            None => 0.0,
        };
        self.fraction = self.fraction.max(before + share * part).min(1.0);
        Progress {
            fraction: self.fraction,
            total: self.total.or(size.filter(|_| self.shares.is_empty())),
            speed: now.speed.filter(|speed| *speed > 0.0),
            eta: now.eta.filter(|eta| *eta >= 0.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now(file: &str, finished: f64, total: f64) -> Now {
        Now {
            finished: Some(finished),
            total: Some(total),
            estimate: None,
            speed: None,
            eta: None,
            file: Some(file.into()),
        }
    }

    #[test]
    fn reads_yt_dlps_lines() {
        let now: Now = parse(
            r#"{"finished":1024,"total":NA,"estimate":2048.0,"speed":NA,"eta":15,"file":"397"}"#,
        )
        .unwrap_or_else(|| panic!("progress"));
        assert_eq!(now.finished, Some(1024.0));
        assert_eq!((now.total, now.estimate), (None, Some(2048.0)));
        assert_eq!(now.eta, Some(15.0));
        assert!(parse::<Vec<Part>>("NA").is_none());
        assert_eq!(
            parse::<PathBuf>(r#""C:\\Videos\\Latinoam\u00e9rica :NA [x].mkv""#),
            Some(PathBuf::from(r"C:\Videos\Latinoamérica :NA [x].mkv"))
        );
    }

    #[test]
    fn adds_up_video_and_audio_by_size() {
        let parts = r#"[{"vcodec":"av01","filesize":750,"filesize_approx":749},
            {"vcodec":"none","filesize":null,"filesize_approx":250}]"#;
        let mut tracker = Tracker::new(parse(parts).unwrap_or_default());
        assert_eq!(tracker.update(&now("397", 375.0, 750.0)).fraction, 0.375);
        assert_eq!(tracker.update(&now("397", 750.0, 750.0)).fraction, 0.75);
        // The audio starts from nothing, but the whole doesn't.
        let progress = tracker.update(&now("251", 0.0, 250.0));
        assert_eq!((progress.fraction, progress.total), (0.75, Some(1000.0)));
        assert_eq!(tracker.update(&now("251", 250.0, 250.0)).fraction, 1.0);
    }

    #[test]
    fn progress_never_goes_back() {
        // Playlists only have estimates, which change.
        let mut tracker =
            Tracker::new(parse(r#"[{"vcodec":"avc1"},{"vcodec":"none"}]"#).unwrap_or_default());
        assert_eq!(tracker.update(&now("v", 50.0, 100.0)).fraction, 0.45);
        assert_eq!(tracker.update(&now("v", 60.0, 200.0)).fraction, 0.45);
        assert_eq!(tracker.update(&now("a", 0.0, 10.0)).fraction, 0.9);

        let mut single = Tracker::default();
        let progress = single.update(&now("18", 25.0, 100.0));
        assert_eq!((progress.fraction, progress.total), (0.25, Some(100.0)));
    }

    fn request(url: &str, choice: Choice) -> Request {
        let json = format!(
            r#"{{"webpage_url":"{url}","title":"{url}","formats":[{{"url":"https://e.com/v.mp4"}}]}}"#
        );
        Request {
            choice,
            info: Arc::new(StreamInfo::parse(&json, url).unwrap_or_else(|err| panic!("{err}"))),
            resolved: Instant::now(),
            folder: PathBuf::from(r"C:\Videos"),
        }
    }

    #[test]
    fn arguments_follow_the_choice() {
        let ffmpeg = Some(Path::new(r"C:\ffmpeg.exe"));
        let args = |choice, ffmpeg, shared| {
            let request = request("https://e.com/a", choice);
            let args = arguments(&request, Path::new(r"C:\Videos\x"), ffmpeg, shared);
            args.into_iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let has = |args: &[String], wanted: &str| args.iter().any(|arg| arg == wanted);

        let best = args(Choice::Best, ffmpeg, None);
        assert!(has(&best, BEST) && has(&best, r"C:\ffmpeg.exe"));
        assert!(has(&best, "%(title)s [%(id)s].%(ext)s") && has(&best, r"temp:C:\Videos\x"));
        let without = args(Choice::Best, None, None);
        assert!(has(&without, BEST_SINGLE_FILE) && !has(&without, "--ffmpeg-location"));
        let low = args(Choice::Height(720), ffmpeg, None);
        assert!(has(&low, "height:720") && has(&low, "%(title)s [%(id)s] 720p.%(ext)s"));
        let shared = args(Choice::Height(720), ffmpeg, Some("video+audio"));
        assert!(has(&shared, "video+audio") && !has(&shared, "--format-sort"));
        assert!(has(&args(Choice::AudioOnly, ffmpeg, None), BEST_AUDIO));
    }

    #[test]
    fn explains_a_missing_ffmpeg() {
        let error = || "Requested format is not available. Use --list-formats".to_owned();
        assert!(explain(error(), false).contains("ffmpeg"));
        assert_eq!(explain(error(), true), error());
        assert_eq!(explain("Private video".into(), false), "Private video");
    }

    fn update(list: &mut List, job: u64, state: State) -> Option<(String, State)> {
        let event = Event::State(state);
        list.apply(Update { job, event })
            .map(|(request, state)| (request.info.title.clone(), state))
    }

    fn started(job: Option<Job>) -> Option<u64> {
        match job {
            Some(Job::Start { job, .. }) => Some(job),
            _ => None,
        }
    }

    #[test]
    fn recognizes_copies_by_name() {
        let choice = |name| named_choice(name, "dMLrHPOzJaQ");
        assert_eq!(choice("A [b] c [dMLrHPOzJaQ].mkv"), Some(Choice::Best));
        assert_eq!(
            choice("A [dMLrHPOzJaQ] 720p.mp4"),
            Some(Choice::Height(720))
        );
        assert_eq!(choice("A [dMLrHPOzJaQ] audio.m4a"), Some(Choice::AudioOnly));
        for other in [
            "A [dMLrHPOzJaQ].mp4.part",
            "A [dMLrHPOzJaQ].fvideo.mp4",
            "A [dMLrHPOzJaQ].part",
            "A [dMLrHPOzJaQ] copy.mp4",
            "A [aaaaaaaaaaa].mp4",
        ] {
            assert_eq!(choice(other), None, "{other}");
        }
        for choice in [Choice::Best, Choice::Height(1080), Choice::AudioOnly] {
            assert_eq!(Choice::from_name(&choice.name()), Some(choice));
        }
    }

    #[test]
    fn lists_a_saved_copy_once() {
        let mut list = List::default();
        let file = || PathBuf::from(r"C:\Videos\a.mp4");
        for _ in 0..2 {
            list.show_saved(request("https://e.com/a", Choice::Best), file());
        }
        assert_eq!(list.items.len(), 1);
        assert_eq!(list.items[0].state, State::Done(Some(file())));
        assert!(list.unfinished("https://e.com/a").is_none());
    }

    #[test]
    fn list_tracks_each_attempt() {
        let mut list = List::default();
        let a = || request("https://e.com/a", Choice::Best);
        assert_eq!(started(list.add(a())), Some(1));
        assert!(list.add(a()).is_none());
        assert!(
            list.add(request("https://e.com/a", Choice::AudioOnly))
                .is_none()
        );
        assert_eq!(
            started(list.add(request("https://e.com/b", Choice::Best))),
            Some(2)
        );
        assert_eq!(list.items[0].url(), "https://e.com/b");

        // "a" is cancelled and tried again. Its first attempt no longer counts.
        assert!(matches!(list.cancel(1), Some(Job::Stop(1))));
        assert!(list.cancel(1).is_none());
        assert!(update(&mut list, 1, State::Done(None)).is_none());
        assert_eq!(list.items[1].state, State::Cancelled);
        assert_eq!(started(list.add(a())), Some(3));
        assert_eq!(list.items.len(), 2);
        assert!(update(&mut list, 3, State::Merging).is_none());
        assert!(list.toggle_pause(0).is_none());
        let failed = State::Failed("no".into());
        assert_eq!(
            update(&mut list, 3, failed.clone()),
            Some(("https://e.com/a".into(), failed))
        );
        // Another quality of a finished one doesn't replace it.
        list.add(request("https://e.com/a", Choice::Height(480)));
        assert_eq!(list.items.len(), 3);
    }

    #[test]
    fn continues_a_paused_download_where_it_was() {
        let at = |fraction| Progress {
            fraction,
            ..Progress::default()
        };
        let mut list = List::default();
        list.add(request("https://e.com/a", Choice::Best));
        update(&mut list, 1, State::Running(at(0.4)));
        assert!(matches!(list.toggle_pause(0), Some(Job::Stop(1))));
        assert_eq!(list.items[0].state, State::Paused(at(0.4)));
        assert!(list.unfinished("https://e.com/a").is_some());
        // Too late to count.
        update(&mut list, 1, State::Running(at(0.5)));
        assert_eq!(list.items[0].state, State::Paused(at(0.4)));

        assert_eq!(started(list.toggle_pause(0)), Some(2));
        update(&mut list, 2, State::Running(at(0.0)));
        assert_eq!(list.items[0].state, State::Running(at(0.4)));
        update(&mut list, 2, State::Running(at(0.6)));
        assert_eq!(list.items[0].state, State::Running(at(0.6)));

        // Without sharing it starts over, and stays that way.
        let event = Event::Direct;
        list.apply(Update { job: 2, event });
        update(&mut list, 2, State::Running(at(0.1)));
        assert_eq!(list.items[0].state, State::Running(at(0.1)));
        list.toggle_pause(0);
        assert!(matches!(
            list.toggle_pause(0),
            Some(Job::Start { direct: true, .. })
        ));
    }
}

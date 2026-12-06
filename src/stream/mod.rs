//! Turns links to web pages into URLs mpv can play, by asking yt-dlp on a thread of its own.

pub mod info;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::process::Command;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle as TaskHandle;
use tracing::{debug, error, info, warn};

use self::info::StreamInfo;
use crate::core::mailbox::{Inbox, Outbox, mailbox};
use crate::platform::win32::{HostNotifier, Notice};

/// yt-dlp needs a few seconds for most sites; longer means it is stuck.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(45);
/// `CREATE_NO_WINDOW`: yt-dlp is a console program, and Laterna has no console.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Errors longer than this are cut, as they are shown in a toast.
const ERROR_LIMIT: usize = 160;

/// Whether `text` is a link to resolve rather than a file.
pub fn is_link(text: &str) -> bool {
    let lower = text.get(..8).unwrap_or(text).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

pub struct Resolved {
    /// Which [`Resolver::resolve`] this answers.
    pub request: u64,
    /// What was asked for.
    pub url: String,
    pub result: Result<StreamInfo, ResolveError>,
}

#[derive(Debug)]
pub enum ResolveError {
    /// There is no yt-dlp to ask.
    Missing,
    Failed(String),
}

struct Job {
    request: u64,
    url: String,
}

/// The main thread's side.
pub struct Resolver {
    jobs: Option<UnboundedSender<Job>>,
    inbox: Inbox<Resolved>,
    thread: Option<JoinHandle<()>>,
    next: std::cell::Cell<u64>,
}

impl Resolver {
    pub fn spawn(notifier: HostNotifier) -> std::io::Result<Self> {
        let (jobs, receiver) = unbounded_channel();
        let (outbox, inbox) = mailbox(notifier, Notice::Stream);
        let thread = thread::Builder::new()
            .name("net".into())
            .spawn(move || net_thread(receiver, outbox))?;
        Ok(Self {
            jobs: Some(jobs),
            inbox,
            thread: Some(thread),
            next: std::cell::Cell::new(0),
        })
    }

    /// Starts resolving `url`, giving up on the link resolved before. Returns the request's
    /// number, or `None` if the thread is gone.
    pub fn resolve(&self, url: String) -> Option<u64> {
        let request = self.next.get() + 1;
        self.next.set(request);
        let sent = self
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(Job { request, url }).is_ok());
        sent.then_some(request)
    }

    /// The latest request's number, if any.
    pub fn latest(&self) -> u64 {
        self.next.get()
    }

    pub fn drain(&self) -> Vec<Resolved> {
        self.inbox.drain()
    }

    /// Stops the thread, killing yt-dlp if it is running.
    pub fn stop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            error!("the net thread panicked");
        }
    }
}

fn net_thread(jobs: UnboundedReceiver<Job>, outbox: Outbox<Resolved>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            error!(%err, "could not start the net thread's runtime");
            return;
        }
    };
    runtime.block_on(serve(jobs, outbox));
    debug!("net thread finished");
}

async fn serve(mut jobs: UnboundedReceiver<Job>, outbox: Outbox<Resolved>) {
    let outbox = std::rc::Rc::new(outbox);
    let tasks = tokio::task::LocalSet::new();
    tasks
        .run_until(async move {
            let mut current: Option<TaskHandle<()>> = None;
            while let Some(job) = jobs.recv().await {
                // Dropping yt-dlp's future kills it.
                if let Some(task) = current.take() {
                    task.abort();
                }
                let outbox = std::rc::Rc::clone(&outbox);
                current = Some(tokio::task::spawn_local(async move {
                    let result = resolve(&job.url).await;
                    outbox.send(Resolved {
                        request: job.request,
                        url: job.url,
                        result,
                    });
                }));
            }
            if let Some(task) = current {
                task.abort();
            }
        })
        .await;
}

async fn resolve(url: &str) -> Result<StreamInfo, ResolveError> {
    let Some(program) = find_ytdlp() else {
        warn!("yt-dlp not found");
        return Err(ResolveError::Missing);
    };
    info!("resolving {url} with {}", program.display());
    let started = Instant::now();
    let child = Command::new(&program)
        .args([
            "-J",
            "--no-playlist",
            "--no-warnings",
            "--no-progress",
            "--",
        ])
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|err| failed(format!("could not run yt-dlp: {err}")))?;
    let output = tokio::time::timeout(RESOLVE_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| failed("yt-dlp took too long".into()))?
        .map_err(|err| failed(format!("yt-dlp failed: {err}")))?;
    let elapsed = started.elapsed().as_secs_f64();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!(
            "yt-dlp failed after {elapsed:.1} s ({}): {}",
            output.status,
            stderr.trim()
        );
        return Err(failed(error_line(&stderr)));
    }
    let json = String::from_utf8_lossy(&output.stdout);
    let info = StreamInfo::parse(&json, url).map_err(failed)?;
    info!(
        "resolved in {elapsed:.1} s: {:?}, {} qualities, audio: {}, {} subtitles, storyboard: {}, live: {}",
        info.title,
        info.qualities.len(),
        info.audio.is_some(),
        info.subtitles.len(),
        info.storyboard.is_some(),
        info.is_live,
    );
    Ok(info)
}

fn failed(text: String) -> ResolveError {
    ResolveError::Failed(text)
}

/// What yt-dlp said went wrong, for a toast.
fn error_line(stderr: &str) -> String {
    let line = stderr
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix("ERROR:"))
        .or_else(|| stderr.lines().rev().find(|line| !line.trim().is_empty()))
        .unwrap_or("yt-dlp failed")
        .trim();
    // "[youtube] abc: Video unavailable" → "Video unavailable"
    let line = match line.strip_prefix('[') {
        Some(rest) => rest.split_once("] ").map_or(line, |(_, message)| {
            message.split_once(": ").map_or(message, |(_, text)| text)
        }),
        None => line,
    };
    let mut text: String = line.chars().take(ERROR_LIMIT).collect();
    if text.len() < line.len() {
        text.push('…');
    }
    text
}

/// `LATERNA_YTDLP`, then next to Laterna, then on PATH.
fn find_ytdlp() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("LATERNA_YTDLP") {
        let path = PathBuf::from(path);
        if is_file(&path) {
            return Some(path);
        }
        warn!("LATERNA_YTDLP is not a file: {}", path.display());
        return None;
    }
    let beside = std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name("yt-dlp.exe"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    beside
        .into_iter()
        .chain(std::env::split_paths(&path).map(|dir| dir.join("yt-dlp.exe")))
        .find(|candidate| is_file(candidate))
}

fn is_file(path: &Path) -> bool {
    path.metadata().is_ok_and(|meta| meta.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_links_from_paths() {
        assert!(is_link("https://youtu.be/x"));
        assert!(is_link("HTTP://example.com"));
        assert!(!is_link("C:\\videos\\a.mkv"));
        assert!(!is_link("http"));
        assert!(!is_link("ftp://example.com"));
    }

    #[test]
    fn keeps_only_the_error() {
        let stderr = "WARNING: something\nERROR: [youtube] abc123: Video unavailable\n";
        assert_eq!(error_line(stderr), "Video unavailable");
        assert_eq!(
            error_line("ERROR: Unsupported URL: x"),
            "Unsupported URL: x"
        );
        assert_eq!(error_line("Traceback\n  boom\n"), "boom");
        assert_eq!(error_line(""), "yt-dlp failed");
        assert_eq!(
            error_line(&"x".repeat(300)).chars().count(),
            ERROR_LIMIT + 1
        );
    }
}

//! Seekbar previews, made by a second, hidden mpv on a thread of its own: frames of local files,
//! and tiles of the storyboards YouTube serves for streams.

use std::convert::Infallible;
use std::ffi::{CString, c_char};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use tracing::{debug, error, info, warn};

use super::ffi::{self, MpvApi};
use super::mailbox::{Inbox, Outbox, mailbox};
use super::mpv::{WakeHandle, copy_str};
use crate::platform::win32::{HostNotifier, Notice};
use crate::stream::info::Storyboard;

/// How wide frames of local files are made.
const FRAME_WIDTH: u32 = 240;
/// Longer than this, and a frame is given up on.
const FRAME_TIMEOUT: Duration = Duration::from_secs(4);
/// A file gets at most about this many previews.
const FILE_PREVIEWS: f64 = 300.0;

/// What previews are made of.
pub enum Source {
    File(String),
    Storyboard(Storyboard),
}

impl Source {
    /// The seconds between two previews.
    pub fn spacing(&self, duration: f64) -> f64 {
        match self {
            Self::File(_) => (duration / FILE_PREVIEWS).max(1.0),
            Self::Storyboard(board) => board.tile_seconds,
        }
    }
}

pub struct Thumbnail {
    pub generation: u64,
    /// The preview's number: it shows `key * spacing` seconds.
    pub key: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub enum Outcome {
    /// The thread's mpv is running; dropping this lets it be destroyed.
    Ready(WakeHandle),
    Thumbnail(Thumbnail),
}

enum Request {
    Open {
        generation: u64,
        source: Option<Source>,
    },
    At {
        generation: u64,
        key: u32,
        seconds: f64,
    },
}

/// The main thread's side.
pub struct Thumbnailer {
    requests: Option<Sender<Request>>,
    /// Dropped on `stop`, which also drops a wake handle still on its way.
    inbox: Option<Inbox<Outcome>>,
    stop: Arc<AtomicBool>,
    wake: std::cell::RefCell<Option<WakeHandle>>,
    thread: Option<JoinHandle<()>>,
}

impl Thumbnailer {
    pub fn spawn(api: MpvApi, notifier: HostNotifier) -> std::io::Result<Self> {
        let (requests, receiver) = unbounded();
        let (outbox, inbox) = mailbox(notifier, Notice::Thumbnail);
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("thumbnails".into())
                .spawn(move || thumbnail_thread(api, &receiver, &outbox, &stop))?
        };
        Ok(Self {
            requests: Some(requests),
            inbox: Some(inbox),
            stop,
            wake: std::cell::RefCell::new(None),
            thread: Some(thread),
        })
    }

    /// Previews from now on are of `source`, or of nothing.
    pub fn open(&self, generation: u64, source: Option<Source>) {
        self.send(Request::Open { generation, source });
    }

    /// Asks for one preview. Older requests that haven't been started are dropped.
    pub fn request(&self, generation: u64, key: u32, seconds: f64) {
        self.send(Request::At {
            generation,
            key,
            seconds,
        });
    }

    fn send(&self, request: Request) {
        if let Some(requests) = &self.requests
            && requests.send(request).is_err()
        {
            debug!("thumbnail request dropped: the thread is gone");
        }
    }

    /// The previews made so far.
    pub fn drain(&self) -> Vec<Thumbnail> {
        let mut thumbnails = Vec::new();
        let outcomes = self.inbox.as_ref().map(Inbox::drain).unwrap_or_default();
        for outcome in outcomes {
            match outcome {
                Outcome::Ready(wake) => {
                    self.wake.replace(Some(wake));
                }
                Outcome::Thumbnail(thumbnail) => thumbnails.push(thumbnail),
            }
        }
        thumbnails
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.requests = None;
        // Take `inbox` before draining so no late `Outcome::Ready(wake)` can arrive after the
        // drain and before the channel is dropped.
        if let Some(inbox) = self.inbox.take() {
            for outcome in inbox.drain() {
                if let Outcome::Ready(wake) = outcome {
                    self.wake.replace(Some(wake));
                }
            }
        }
        // Ends a wait for a frame early.
        if let Some(wake) = self.wake.take() {
            wake.wake();
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            error!("the thumbnail thread panicked");
        }
    }
}

impl Drop for Thumbnailer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn thumbnail_thread(
    api: MpvApi,
    requests: &Receiver<Request>,
    outbox: &Outbox<Outcome>,
    stop: &AtomicBool,
) {
    let mut worker = Worker {
        api,
        outbox,
        mpv: None,
        released: None,
        stop,
        generation: 0,
        source: None,
        loaded: None,
    };
    while let Ok(first) = requests.recv() {
        let mut wanted = None;
        for request in std::iter::once(first).chain(requests.try_iter()) {
            match request {
                Request::Open { generation, source } => {
                    worker.generation = generation;
                    worker.source = source;
                    worker.loaded = None;
                    wanted = None;
                    worker.unload();
                }
                Request::At {
                    generation,
                    key,
                    seconds,
                } if generation == worker.generation => wanted = Some((key, seconds)),
                Request::At { .. } => {}
            }
        }
        if let Some((key, seconds)) = wanted {
            let started = Instant::now();
            let thumbnails = worker.make(key, seconds);
            debug!(
                key,
                count = thumbnails.len(),
                ms = started.elapsed().as_millis(),
                "previews made"
            );
            for thumbnail in thumbnails {
                if !outbox.send(Outcome::Thumbnail(thumbnail)) {
                    return;
                }
            }
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
    }
    debug!("thumbnail thread finished");
}

struct Worker<'a> {
    api: MpvApi,
    outbox: &'a Outbox<Outcome>,
    mpv: Option<HiddenMpv>,
    /// Disconnects when the main thread drops the wake handle.
    released: Option<Receiver<Infallible>>,
    stop: &'a AtomicBool,
    generation: u64,
    source: Option<Source>,
    /// What the hidden mpv has loaded: the file, or the storyboard's fragment.
    loaded: Option<usize>,
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        // The wake handle must be gone before the handle is destroyed.
        if let Some(released) = &self.released {
            let _ = released.recv();
        }
    }
}

impl Worker<'_> {
    fn ensure_mpv(&mut self) -> bool {
        if self.mpv.is_none() {
            match HiddenMpv::create(self.api.clone()) {
                Ok(mpv) => {
                    // SAFETY: `mpv.ctx` is a valid handle and `self.released` is waited on before `terminate_destroy`.
                    let (wake, released) = unsafe { WakeHandle::new(self.api.clone(), mpv.ctx) };
                    if !self.outbox.send(Outcome::Ready(wake)) {
                        return false;
                    }
                    info!("thumbnail player ready (lazy)");
                    self.released = Some(released);
                    self.mpv = Some(mpv);
                }
                Err(err) => {
                    error!("no local seekbar previews: {err}");
                    return false;
                }
            }
        }
        true
    }

    fn unload(&self) {
        if let Some(mpv) = &self.mpv {
            let _ = mpv.command(&["stop"]);
        }
    }

    fn make(&mut self, key: u32, seconds: f64) -> Vec<Thumbnail> {
        let generation = self.generation;
        match &self.source {
            None => Vec::new(),
            Some(Source::File(path)) => {
                let path = path.clone();
                let was_loaded = self.loaded.is_some();
                if !self.ensure_mpv() {
                    return Vec::new();
                }
                let Some(mpv) = self.mpv.as_ref() else {
                    return Vec::new();
                };
                let ready = if was_loaded {
                    mpv.seek(seconds)
                } else {
                    let options = format!("start={seconds:.3},vf=scale={FRAME_WIDTH}:-2");
                    let loaded = mpv.load(&path, &options);
                    self.loaded = loaded.then_some(0);
                    loaded
                };
                if !ready || !mpv.wait_for_frame(self.stop) {
                    self.loaded = None;
                    return Vec::new();
                }
                mpv.screenshot()
                    .map(|frame| {
                        let (width, height) = (frame.width, frame.height);
                        vec![Thumbnail {
                            generation,
                            key,
                            width,
                            height,
                            rgba: frame.crop(0, 0, width, height),
                        }]
                    })
                    .unwrap_or_default()
            }
            Some(Source::Storyboard(board)) => {
                let Some(per_fragment) = board
                    .columns
                    .checked_mul(board.rows)
                    .filter(|&n| n > 0 && n <= 1024)
                else {
                    return Vec::new();
                };
                let (columns, tile_width, tile_height) =
                    (board.columns, board.tile_width, board.tile_height);
                if tile_width == 0 || tile_height == 0 || tile_width > 1024 || tile_height > 1024 {
                    return Vec::new();
                }
                let fragment = (key / per_fragment) as usize;
                let Some(url) = board.fragments.get(fragment).cloned() else {
                    return Vec::new();
                };
                if self.loaded == Some(fragment) {
                    // Already cut; the main thread has them all unless the request is stale.
                    return Vec::new();
                }
                let Ok(bytes) = crate::stream::http::get_bytes_short(&url, 10 * 1024 * 1024) else {
                    self.loaded = None;
                    return Vec::new();
                };
                if self.stop.load(Ordering::Acquire) {
                    return Vec::new();
                }
                let Ok(decoded) = crate::stream::http::decode_image_bounded(&bytes) else {
                    self.loaded = None;
                    return Vec::new();
                };
                let rgba_img = decoded.to_rgba8();
                let frame = Frame {
                    width: rgba_img.width(),
                    height: rgba_img.height(),
                    rgba: rgba_img.into_raw(),
                };
                self.loaded = Some(fragment);
                let Some(base_key) =
                    u32::try_from(fragment).ok().and_then(|f| f.checked_mul(per_fragment))
                else {
                    return Vec::new();
                };
                (0..per_fragment)
                    .filter_map(|index| {
                        let x = (index % columns).checked_mul(tile_width)?;
                        let y = (index / columns).checked_mul(tile_height)?;
                        let x_end = x.checked_add(tile_width)?;
                        let y_end = y.checked_add(tile_height)?;
                        let out_key = base_key.checked_add(index)?;
                        (x_end <= frame.width && y_end <= frame.height).then(|| Thumbnail {
                            generation,
                            key: out_key,
                            width: tile_width,
                            height: tile_height,
                            rgba: frame.crop(x, y, tile_width, tile_height),
                        })
                    })
                    .collect()
            }
        }
    }
}

/// An image mpv took, as RGBA.
struct Frame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl Frame {
    fn crop(&self, x: u32, y: u32, width: u32, height: u32) -> Vec<u8> {
        let stride = self.width as usize * 4;
        let row_bytes = width as usize * 4;
        let mut out = Vec::with_capacity(row_bytes.saturating_mul(height as usize));
        for row in y..y.saturating_add(height) {
            let Some(start) = (row as usize)
                .checked_mul(stride)
                .and_then(|r| r.checked_add(x as usize * 4))
            else {
                break;
            };
            let Some(end) = start.checked_add(row_bytes) else {
                break;
            };
            if end > self.rgba.len() {
                break;
            }
            out.extend_from_slice(&self.rgba[start..end]);
        }
        out
    }
}

/// An mpv without a window or sound, owned by the thumbnail thread.
struct HiddenMpv {
    api: MpvApi,
    ctx: *mut ffi::MpvHandle,
}

impl Drop for HiddenMpv {
    fn drop(&mut self) {
        // SAFETY: `ctx` is valid, and this is its only owner. The worker waits for the wake
        // handle to be dropped before this runs.
        unsafe { (self.api.terminate_destroy)(self.ctx) };
        debug!("thumbnail player destroyed");
    }
}

impl HiddenMpv {
    fn create(api: MpvApi) -> Result<Self, String> {
        // SAFETY: no preconditions besides LC_NUMERIC, which the player thread already set.
        let ctx = unsafe { (api.create)() };
        if ctx.is_null() {
            return Err("mpv_create returned NULL".into());
        }
        let mpv = Self { api: api.clone(), ctx };
        for (name, value) in [
            (c"vo", c"null"),
            (c"ao", c"null"),
            (c"aid", c"no"),
            (c"sid", c"no"),
            (c"pause", c"yes"),
            (c"idle", c"yes"),
            (c"keep-open", c"yes"),
            (c"hwdec", c"no"),
            (c"ytdl", c"no"),
            (c"config", c"no"),
            (c"load-scripts", c"no"),
            (c"osc", c"no"),
            (c"input-default-bindings", c"no"),
            (c"image-display-duration", c"inf"),
            (c"vd-lavc-fast", c"yes"),
            (c"vd-lavc-skiploopfilter", c"all"),
            (c"vd-lavc-threads", c"2"),
            (c"cache", c"no"),
            (c"demuxer-readahead-secs", c"0"),
        ] {
            // SAFETY: `ctx` is valid and both strings live for the call.
            let code = unsafe { (api.set_option_string)(ctx, name.as_ptr(), value.as_ptr()) };
            if code < 0 {
                warn!(
                    "thumbnail option {}={} failed: {}",
                    name.to_string_lossy(),
                    value.to_string_lossy(),
                    mpv.error_text(code)
                );
            }
        }
        // SAFETY: `ctx` is valid and not initialised yet.
        let code = unsafe { (api.initialize)(ctx) };
        if code < 0 {
            return Err(format!("mpv_initialize failed: {}", mpv.error_text(code)));
        }
        Ok(mpv)
    }

    fn error_text(&self, code: i32) -> String {
        // SAFETY: mpv_error_string accepts any code and returns a static string.
        unsafe { copy_str((self.api.error_string)(code)) }
    }

    /// The arguments as C strings, and a null-terminated array of pointers to them.
    fn arguments(args: &[&str]) -> Option<(Vec<CString>, Vec<*const c_char>)> {
        let args: Vec<CString> = args
            .iter()
            .map(|arg| CString::new(*arg))
            .collect::<Result<_, _>>()
            .ok()?;
        let mut pointers: Vec<*const c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
        pointers.push(ptr::null());
        Some((args, pointers))
    }

    fn command(&self, args: &[&str]) -> bool {
        let Some((_strings, mut pointers)) = Self::arguments(args) else {
            warn!("thumbnail command {args:?} contains a NUL byte");
            return false;
        };
        // SAFETY: the array is null-terminated, and `_strings` keeps its strings alive.
        let code = unsafe { (self.api.command)(self.ctx, pointers.as_mut_ptr()) };
        if code < 0 {
            warn!(
                "thumbnail command {:?} failed: {}",
                args.first(),
                self.error_text(code)
            );
        }
        code >= 0
    }

    /// Drops events left over from earlier commands, so they aren't mistaken for new ones.
    fn drain_events(&self) {
        // SAFETY: `ctx` is valid and only this thread waits on it.
        while unsafe { (self.api.wait_event)(self.ctx, 0.0).as_ref() }
            .is_some_and(|event| event.event_id != ffi::MPV_EVENT_NONE)
        {}
    }

    fn load(&self, url: &str, options: &str) -> bool {
        self.drain_events();
        self.command(&["loadfile", url, "replace", "-1", options])
    }

    fn seek(&self, seconds: f64) -> bool {
        self.drain_events();
        self.command(&["seek", &format!("{seconds:.3}"), "absolute+keyframes"])
    }

    /// Waits until the frame that was loaded or sought to has been decoded.
    fn wait_for_frame(&self, stop: &AtomicBool) -> bool {
        let deadline = Instant::now() + FRAME_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                warn!("no preview frame within {FRAME_TIMEOUT:?}");
                return false;
            }
            // SAFETY: `ctx` is valid and only this thread waits on it. The event's data is
            // read before the next call, and matches what client.h documents for its ID.
            let (id, reason) = unsafe {
                match (self.api.wait_event)(self.ctx, left.as_secs_f64()).as_ref() {
                    Some(event) => {
                        let reason = (event.event_id == ffi::MPV_EVENT_END_FILE)
                            .then(|| event.data.cast::<ffi::MpvEventEndFile>().as_ref())
                            .flatten()
                            .map(|end| (end.reason, end.error));
                        (event.event_id, reason)
                    }
                    None => (ffi::MPV_EVENT_NONE, None),
                }
            };
            if stop.load(Ordering::Acquire) {
                return false;
            }
            match id {
                ffi::MPV_EVENT_PLAYBACK_RESTART => return true,
                ffi::MPV_EVENT_SHUTDOWN => return false,
                // The previous file ends with another reason when it is replaced.
                ffi::MPV_EVENT_END_FILE => match reason {
                    Some((ffi::MPV_END_FILE_REASON_ERROR, error)) => {
                        warn!(
                            "could not open the preview source: {}",
                            self.error_text(error)
                        );
                        return false;
                    }
                    Some((ffi::MPV_END_FILE_REASON_EOF, _)) => return false,
                    _ => {}
                },
                _ => {}
            }
        }
    }

    /// The current frame, through `screenshot-raw`.
    fn screenshot(&self) -> Option<Frame> {
        let (_strings, mut pointers) = Self::arguments(&["screenshot-raw", "video"])?;
        let mut node = ffi::MpvNode::empty();
        // SAFETY: the array is null-terminated and its strings are alive; `node` is written by
        // mpv on success only.
        let code =
            unsafe { (self.api.command_ret)(self.ctx, pointers.as_mut_ptr(), &raw mut node) };
        if code < 0 {
            warn!("screenshot-raw failed: {}", self.error_text(code));
            return None;
        }
        // SAFETY: on success `node` holds what mpv returned, which is freed exactly once below,
        // after its last use.
        let frame = unsafe { read_frame(&node) };
        // SAFETY: as above.
        unsafe { (self.api.free_node_contents)(&raw mut node) };
        if frame.is_none() {
            warn!("screenshot-raw returned an image Laterna can't read");
        }
        frame
    }
}

/// Reads `screenshot-raw`'s map: `w`, `h`, `stride`, `format` and `data`.
///
/// # Safety
/// `node` must be a node mpv returned and hasn't freed.
unsafe fn read_frame(node: &ffi::MpvNode) -> Option<Frame> {
    if node.format != ffi::MPV_FORMAT_NODE_MAP {
        return None;
    }
    // SAFETY: with this format, `list` points to a list with `num` keys and values.
    let (keys, values) = unsafe {
        let list = node.u.list.as_ref()?;
        let num = usize::try_from(list.num).ok()?;
        if num == 0 {
            return None;
        }
        if list.keys.is_null() || list.values.is_null() {
            return None;
        }
        (
            std::slice::from_raw_parts(list.keys, num),
            std::slice::from_raw_parts(list.values, num),
        )
    };
    let (mut width, mut height, mut stride, mut format, mut data) = (0, 0, 0, None, None);
    for (key, value) in keys.iter().zip(values) {
        // SAFETY: keys are C strings, and each value's union field matches its format.
        unsafe {
            let int = (value.format == ffi::MPV_FORMAT_INT64).then_some(value.u.int64);
            match copy_str(*key).as_str() {
                "w" => width = int?,
                "h" => height = int?,
                "stride" => stride = int?,
                "format" if value.format == ffi::MPV_FORMAT_STRING => {
                    format = Some(copy_str(value.u.string));
                }
                "data" if value.format == ffi::MPV_FORMAT_BYTE_ARRAY => {
                    let array = value.u.ba.as_ref()?;
                    if array.data.is_null() || array.size == 0 {
                        return None;
                    }
                    data = Some(std::slice::from_raw_parts(
                        array.data.cast::<u8>(),
                        array.size,
                    ));
                }
                _ => {}
            }
        }
    }
    let (width, height) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
    let stride = usize::try_from(stride).ok()?;
    convert(width, height, stride, format.as_deref()?, data?)
}

/// Converts mpv's 4-byte pixels into RGBA.
fn convert(width: u32, height: u32, stride: usize, format: &str, data: &[u8]) -> Option<Frame> {
    let row = width as usize * 4;
    if width == 0
        || height == 0
        || stride < row
        || data.len() < stride * (height as usize - 1) + row
    {
        return None;
    }
    let order: [usize; 3] = match format {
        "bgr0" | "bgra" => [2, 1, 0],
        "rgb0" | "rgba" => [0, 1, 2],
        _ => return None,
    };
    let mut rgba = Vec::with_capacity(row * height as usize);
    for line in 0..height as usize {
        for pixel in data[line * stride..line * stride + row].as_chunks::<4>().0 {
            rgba.extend_from_slice(&[pixel[order[0]], pixel[order[1]], pixel[order[2]], 255]);
        }
    }
    Some(Frame {
        width,
        height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_and_crops() {
        // 2x2 bgr0 with one byte of padding per row.
        let data = [
            1, 2, 3, 0, 4, 5, 6, 0, 99, //
            7, 8, 9, 0, 10, 11, 12, 0, 99,
        ];
        let frame = convert(2, 2, 9, "bgr0", &data).unwrap_or_else(|| panic!("no frame"));
        assert_eq!(frame.rgba[..8], [3, 2, 1, 255, 6, 5, 4, 255]);
        assert_eq!(frame.crop(1, 1, 1, 1), [12, 11, 10, 255]);
        assert!(convert(2, 2, 9, "yuv420p", &data).is_none());
        assert!(convert(2, 3, 9, "bgr0", &data).is_none());
    }

    #[test]
    fn spaces_previews() {
        let file = Source::File(String::new());
        assert!((file.spacing(60.0) - 1.0).abs() < f64::EPSILON);
        assert!((file.spacing(6000.0) - 20.0).abs() < f64::EPSILON);
    }
}

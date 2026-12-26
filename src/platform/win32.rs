//! The frameless host window and its video child.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::ffi::c_void;
use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use tracing::{debug, error, info, warn};

use super::keys::KeyChord;
use super::tray;
use windows::Win32::Foundation::ERROR_CANCELLED;
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::Foundation::{
    GlobalFree, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND, DWMWINDOWATTRIBUTE,
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, BeginPaint, ClientToScreen, EndPaint, FillRect, GetMonitorInfoW, GetStockObject,
    HBRUSH, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromRect,
    MonitorFromWindow, PAINTSTRUCT,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Controls::Dialogs::{
    CommDlgExtendedError, GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY,
    OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetAsyncKeyState, GetFocus, GetKeyState, IsWindowEnabled, ReleaseCapture,
    VIRTUAL_KEY, VK_CONTROL, VK_LBUTTON, VK_MENU, VK_RBUTTON, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    ABE_BOTTOM, ABE_LEFT, ABE_RIGHT, ABE_TOP, ABM_GETAUTOHIDEBAREX, APPBARDATA, DragAcceptFiles,
    DragFinish, DragQueryFileW, FOLDERID_Downloads, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS,
    FileOpenDialog, HDROP, IFileOpenDialog, KF_FLAG_DEFAULT, SHAppBarMessage, SHGetKnownFolderPath,
    SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR, PWSTR, Result, w};

pub const WM_APP_PLAYER_EVENT: u32 = WM_APP + 1;
pub const WM_APP_MPV_DESTROYED: u32 = WM_APP + 2;
/// The overlay asks for the window to follow the mouse.
const WM_APP_DRAG_MOVE: u32 = WM_APP + 3;
/// `wparam` is a [`WindowAction`].
const WM_APP_WINDOW_ACTION: u32 = WM_APP + 4;
/// Plugins have requests waiting.
const WM_APP_PLUGIN_REQUEST: u32 = WM_APP + 5;
/// A link was resolved, or couldn't be.
const WM_APP_STREAM: u32 = WM_APP + 6;
/// Seekbar previews are ready.
const WM_APP_THUMBNAIL: u32 = WM_APP + 7;
/// An account sign-in event arrived.
const WM_APP_AUTH: u32 = WM_APP + 8;
/// A channel points auto-claim event arrived.
const WM_APP_POINTS: u32 = WM_APP + 9;
/// Something happened to the tray icon.
const WM_APP_TRAY: u32 = WM_APP + 10;
/// `wparam` is an [`Answer`].
const WM_APP_QUIT_ANSWER: u32 = WM_APP + 11;

const HOST_CLASS: PCWSTR = w!("NativePlayerHost");
const VIDEO_CLASS: PCWSTR = w!("NativePlayerVideoChild");

const INITIAL_WIDTH_DIP: i32 = 1280;
const INITIAL_HEIGHT_DIP: i32 = 720;
const RESIZE_BORDER_DIP: i32 = 8;
/// The longer side of a new picture-in-picture window.
const PIP_SIZE_DIP: i32 = 480;
/// Between a new picture-in-picture window and the edges of the work area.
const PIP_MARGIN_DIP: i32 = 16;

/// What the file dialog offers first. Anything else can be picked under "All files".
const MEDIA_FILTER: PCWSTR = w!(
    "Media files\0*.mkv;*.mp4;*.m4v;*.webm;*.avi;*.mov;*.wmv;*.flv;*.ts;*.m2ts;*.mts;*.mpg;*.mpeg;*.ogv;*.3gp;*.mp3;*.m4a;*.flac;*.wav;*.ogg;*.opus;*.aac;*.wma\0All files\0*.*\0"
);

const IMAGE_FILTER: PCWSTR = w!("Images\0*.jpg;*.jpeg;*.png;*.webp\0All files\0*.*\0");

/// Controls how `win32` routes keyboard input when overlays/inputs are open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputMode {
    #[default]
    Normal,
    PopupNav,
    TextInput,
}

/// The answer to whether to quit while something is being downloaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Stay,
    Tray,
    Quit,
}

/// What the host window reports to the application.
pub enum HostEvent {
    TogglePause,
    SeekRelative(i32),
    /// Percentage `0..=90` from pressing `0`–`9`.
    SeekPercent(u8),
    OpenFile(String),
    /// A thumbnail image picked asynchronously via `WindowAction::PickImageFile`.
    ImagePicked(String),
    /// A folder for downloads, picked via `WindowAction::PickDownloadFolder`.
    DownloadFolderPicked(String),
    /// A folder for screenshots, picked via `WindowAction::PickScreenshotFolder`.
    ScreenshotFolderPicked(String),
    /// A move requested through [`request_move`] is over.
    MoveFinished,
    CloseRequested,
    QuitAnswered(Answer),
    /// The tray icon was clicked.
    TrayOpened,
    /// The taskbar has lost the tray icon.
    TrayLost,
    PlayerEvent,
    MpvDestroyed,
    /// Plugins have requests waiting.
    PluginRequest,
    /// Links have been resolved, or have failed to.
    StreamOutcome,
    /// Seekbar previews are waiting.
    Thumbnail,
    /// Account sign-in events are waiting.
    AuthOutcome,
    /// Channel points events are waiting.
    PointsOutcome,
    /// Ctrl+V.
    Paste,
    CopyLink,
    /// Ctrl+D.
    Download,
    /// S.
    TakeScreenshot,
    /// Ctrl+J.
    ToggleDownloads,
    /// Ctrl+H.
    ToggleHistory,
    /// Ctrl+F.
    ToggleSearch,
    /// Ctrl+G.
    ToggleChannelVideos,
    ToggleYouTubeChannels,
    /// Ctrl+N.
    TogglePersonalHistory,
    /// Ctrl+U.
    ToggleAccounts,
    /// Ctrl+O.
    ToggleOptions,
    /// Up (-1) or Down (+1) inside a popup overlay.
    NavMove(i32),
    /// Enter inside a popup overlay or text input.
    NavConfirm,
    /// Printable character typed while in `InputMode::TextInput`.
    TextChar(char),
    /// Backspace pressed while in `InputMode::TextInput`.
    TextBackspace,
    /// Esc (to close popups like watch history).
    ClosePopups,
    /// A key that a plugin has bound.
    PluginKey {
        key: KeyChord,
        repeat: bool,
    },
    /// Added to the volume. It goes beyond 100 only with a new press.
    AdjustVolume {
        change: f64,
        may_boost: bool,
    },
    ToggleMute,
    /// Playback speed multiplier.
    SetSpeed(f64),
    AdjustSubtitleDelay(Option<f64>),
    /// Fullscreen, picture-in-picture or maximized changed.
    WindowMode(WindowMode),
}

/// How the host window is shown, which decides the controls the overlay offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowMode {
    pub fullscreen: bool,
    pub pip: bool,
    pub maximized: bool,
}

/// What the overlay's buttons ask the host to do. The host does it later, from its own message,
/// because these may resize the window or run a modal loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAction {
    ToggleFullscreen = 1,
    TogglePip,
    Minimize,
    ToggleMaximize,
    OpenFile,
    PickImageFile,
    PickDownloadFolder,
    PickScreenshotFolder,
}

impl WindowAction {
    fn from_wparam(wparam: WPARAM) -> Option<Self> {
        [
            Self::ToggleFullscreen,
            Self::TogglePip,
            Self::Minimize,
            Self::ToggleMaximize,
            Self::OpenFile,
            Self::PickImageFile,
            Self::PickDownloadFolder,
            Self::PickScreenshotFolder,
        ]
        .into_iter()
        .find(|action| *action as usize == wparam.0)
    }
}

/// Posts the player's and the plugins' messages to the host window from any thread.
#[derive(Clone, Copy)]
pub struct HostNotifier(isize);

/// What worker threads tell the host about, through [`HostNotifier::notify`].
#[derive(Clone, Copy, Debug)]
pub enum Notice {
    Stream,
    Thumbnail,
    Auth,
    Points,
}

impl HostNotifier {
    pub fn post_player_event(self) -> Result<()> {
        self.post(WM_APP_PLAYER_EVENT)
    }

    pub fn post_mpv_destroyed(self) -> Result<()> {
        self.post(WM_APP_MPV_DESTROYED)
    }

    pub fn post_plugin_request(self) -> Result<()> {
        self.post(WM_APP_PLUGIN_REQUEST)
    }

    pub fn notify(self, notice: Notice) -> Result<()> {
        self.post(match notice {
            Notice::Stream => WM_APP_STREAM,
            Notice::Thumbnail => WM_APP_THUMBNAIL,
            Notice::Auth => WM_APP_AUTH,
            Notice::Points => WM_APP_POINTS,
        })
    }

    fn post(self, message: u32) -> Result<()> {
        let host = HWND(self.0 as *mut c_void);
        // SAFETY: PostMessageW may be called from any thread, and reports a stale handle as an
        // error.
        unsafe { PostMessageW(Some(host), message, WPARAM(0), LPARAM(0)) }
    }
}

/// The video child window, in the form mpv's `wid` option takes.
#[derive(Clone, Copy)]
pub struct VideoWindowId(u32);

impl VideoWindowId {
    /// Zero-extended: mpv rejects the negative number that sign extension could produce.
    pub fn as_wid(self) -> i64 {
        i64::from(self.0)
    }
}

type EventHandler = Box<dyn Fn(HWND, HostEvent)>;

/// Window state, reached through `GWLP_USERDATA` and only ever by shared reference, because the
/// window procedure is re-entered from inside many Win32 calls.
struct HostState {
    video: Cell<HWND>,
    overlay: Cell<Option<HWND>>,
    /// The corner preference the overlay was last given, so that it isn't set again at every step
    /// of a drag.
    overlay_corners: Cell<Option<DWM_WINDOW_CORNER_PREFERENCE>>,
    /// `Some` while in fullscreen: the style and placement to go back to.
    fullscreen: Cell<Option<(isize, WINDOWPLACEMENT)>>,
    /// `Some` while in picture-in-picture: the placement to go back to, and whether to go back to
    /// fullscreen.
    pip: Cell<Option<(WINDOWPLACEMENT, bool)>>,
    /// Where picture-in-picture was last left, to open there again.
    last_pip: Cell<Option<RECT>>,
    /// Width / height that resizing keeps. `None` without video, when resizing is free.
    video_aspect: Cell<Option<f64>>,
    /// The mode last reported through [`HostEvent::WindowMode`].
    mode: Cell<WindowMode>,
    /// While the file dialog is open, the overlay's buttons do nothing.
    dialog_open: Cell<bool>,
    /// The keys plugins have bound.
    plugin_keys: RefCell<BTreeSet<KeyChord>>,
    /// A plugin handled an Alt key, so the character it makes isn't a menu shortcut.
    swallow_sys_char: Cell<bool>,
    /// Current keyboard routing mode for overlays/text inputs.
    input_mode: Cell<InputMode>,
    handler: EventHandler,
}

thread_local! {
    static ACTIVE_HOST: RefCell<Option<(isize, Rc<HostState>)>> = const { RefCell::new(None) };
}

/// The host window. Windows owns the actual window; this keeps its state alive.
pub struct HostWindow {
    hwnd: HWND,
    state: Rc<HostState>,
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        ACTIVE_HOST.with(|slot| {
            let mut guard = slot.borrow_mut();
            if guard.as_ref().is_some_and(|(h, _)| *h == self.hwnd.0 as isize) {
                *guard = None;
            }
        });
        // SAFETY: `hwnd` is our window or already destroyed, which IsWindow detects. Clearing the
        // pointer and destroying the window makes sure it can't outlive `self`.
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

impl HostWindow {
    /// Creates the host and its video child. The host stays hidden until [`Self::show`].
    pub fn create(handler: EventHandler) -> Result<Self> {
        // SAFETY: asks for the module of the running executable.
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None)? }.into();
        register_class(instance, HOST_CLASS, host_proc)?;
        register_class(instance, VIDEO_CLASS, video_proc)?;

        let state = Rc::new(HostState {
            video: Cell::new(HWND::default()),
            overlay: Cell::new(None),
            overlay_corners: Cell::new(None),
            fullscreen: Cell::new(None),
            pip: Cell::new(None),
            last_pip: Cell::new(None),
            video_aspect: Cell::new(None),
            mode: Cell::new(WindowMode::default()),
            dialog_open: Cell::new(false),
            plugin_keys: RefCell::new(BTreeSet::new()),
            swallow_sys_char: Cell::new(false),
            input_mode: Cell::new(InputMode::Normal),
            handler,
        });
        // SAFETY: the class is registered. `state` outlives the window's use of the pointer, since
        // HostWindow clears it before releasing the state.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                HOST_CLASS,
                w!("Laterna"),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                INITIAL_WIDTH_DIP,
                INITIAL_HEIGHT_DIP,
                None,
                None,
                Some(instance),
                Some(Rc::as_ptr(&state).cast()),
            )?
        };
        let window = Self { hwnd, state };
        ACTIVE_HOST.with(|slot| {
            *slot.borrow_mut() = Some((hwnd.0 as isize, Rc::clone(&window.state)));
        });

        // SAFETY: plain window creation, with a parent that was just created on this thread.
        let video = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                VIDEO_CLASS,
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN,
                0,
                0,
                0,
                0,
                Some(hwnd),
                None,
                Some(instance),
                None,
            )?
        };
        // SAFETY: both windows are valid and belong to this thread.
        unsafe {
            // Mouse input over the video, including mpv's window inside this one, goes to the host,
            // and keyboard focus stays there.
            let _ = EnableWindow(video, false);
            DragAcceptFiles(hwnd, true);
        }
        window.state.video.set(video);

        extend_frame(hwnd);
        set_dwm_attribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND.0 as u32);
        set_dwm_attribute(hwnd, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE);
        window.place_initially()?;
        Ok(window)
    }

    /// Centres the window on its monitor at the initial size, or smaller if that doesn't fit.
    fn place_initially(&self) -> Result<()> {
        let dpi = window_dpi(self.hwnd);
        let work = window_monitor(self.hwnd).map_or(RECT::default(), |info| info.rcWork);
        let (work_width, work_height) = (work.right - work.left, work.bottom - work.top);
        let mut width = scale(INITIAL_WIDTH_DIP, dpi);
        let mut height = scale(INITIAL_HEIGHT_DIP, dpi);
        if work_width > 0 && work_height > 0 {
            width = width.min(work_width);
            height = height.min(work_height);
        }
        // SAFETY: `hwnd` is valid. SWP_FRAMECHANGED applies our WM_NCCALCSIZE.
        unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                work.left + (work_width - width).max(0) / 2,
                work.top + (work_height - height).max(0) / 2,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            )
        }
    }

    /// Shows the window where `layout` says, or where it was created.
    pub fn show(&self, layout: Layout) {
        self.state.last_pip.set(layout.pip);
        if let Some((rect, maximized)) = layout.window
            && let Some(mut placement) = window_placement(self.hwnd)
        {
            placement.rcNormalPosition = rect;
            placement.showCmd = if maximized {
                SW_SHOWMAXIMIZED
            } else {
                SW_SHOWNORMAL
            }
            .0 as u32;
            // SAFETY: `hwnd` is valid and `placement` was read from it. A rect that is off every
            // screen now is moved onto one.
            match unsafe { SetWindowPlacement(self.hwnd, &placement) } {
                Ok(()) => return,
                Err(err) => error!(%err, "could not restore the window's placement"),
            }
        }
        // SAFETY: `hwnd` is valid.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNORMAL);
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn notifier(&self) -> HostNotifier {
        HostNotifier(self.hwnd.0 as isize)
    }

    pub fn video_id(&self) -> VideoWindowId {
        // Window handles only use their low 32 bits.
        VideoWindowId(self.state.video.get().0 as usize as u32)
    }
}

pub fn is_window(hwnd: HWND) -> bool {
    // SAFETY: accepts any handle.
    unsafe { IsWindow(Some(hwnd)) }.as_bool()
}

/// Finishes a shutdown without Slint's event loop: runs until the host window is destroyed.
pub fn run_until_destroyed(host: HWND) {
    let mut message = MSG::default();
    // SAFETY: `message` is a valid MSG, and it was filled in whenever it is dispatched.
    unsafe {
        while is_window(host) {
            if GetMessageW(&mut message, None, 0, 0).0 == -1 {
                error!(err = %windows::core::Error::from_thread(), "GetMessageW failed");
                return;
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

pub fn destroy_host(host: HWND) {
    // SAFETY: called on the window's own thread. A stale handle is reported as an error.
    if let Err(err) = unsafe { DestroyWindow(host) } {
        error!(%err, "DestroyWindow failed");
    }
}

/// The host's state. `None` before its creation, after its destruction, or for foreign HWNDs.
fn host_state(host: HWND) -> Option<Rc<HostState>> {
    if host.0.is_null() {
        return None;
    }
    ACTIVE_HOST.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|(h, _)| *h == host.0 as isize)
            .map(|(_, state)| Rc::clone(state))
    })
}

/// Where the window is, to open there next time.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Layout {
    /// The window when neither fullscreen nor in picture-in-picture, as `WINDOWPLACEMENT` gives it
    /// (in workspace coordinates), and whether it is maximized.
    pub window: Option<(RECT, bool)>,
    /// Picture-in-picture, in screen coordinates.
    pub pip: Option<RECT>,
}

pub fn layout(host: HWND) -> Layout {
    let Some(state) = host_state(host) else {
        return Layout::default();
    };
    let placement = state
        .pip
        .get()
        .map(|(placement, _)| placement)
        .or(state.fullscreen.get().map(|(_, placement)| placement))
        .or_else(|| window_placement(host));
    let window = placement.map(|placement| {
        let shown = placement.showCmd as i32;
        let maximized = shown == SW_SHOWMAXIMIZED.0
            || (shown == SW_SHOWMINIMIZED.0 && placement.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0);
        (placement.rcNormalPosition, maximized)
    });
    let mut pip = state.last_pip.get();
    if state.pip.get().is_some() {
        let mut rect = RECT::default();
        // SAFETY: `host` is valid and `rect` is writable.
        let placed = unsafe {
            !IsZoomed(host).as_bool()
                && !IsIconic(host).as_bool()
                && GetWindowRect(host, &mut rect).is_ok()
        };
        if placed {
            pip = Some(rect);
        }
    }
    Layout { window, pip }
}

pub fn set_input_mode(host: HWND, mode: InputMode) {
    if let Some(state) = host_state(host) {
        state.input_mode.set(mode);
    }
}

/// Sets the aspect ratio that resizing by the edges keeps. Call on the window's own thread.
pub fn set_video_aspect(host: HWND, aspect: Option<f64>) {
    if let Some(state) = host_state(host) {
        state.video_aspect.set(aspect);
    }
}

/// Sets the window that is kept above the host, and returns the previous one.
pub fn set_overlay(host: HWND, overlay: Option<HWND>) -> Option<HWND> {
    let state = host_state(host)?;
    let previous = state.overlay.replace(overlay);
    state.overlay_corners.set(None);
    sync_overlay(host);
    previous
}

/// Puts the overlay right above the host. Changing the host's topmost state reorders its owned
/// windows, and can leave the overlay underneath.
fn raise_overlay(host: HWND, state: &HostState) {
    let Some(overlay) = state.overlay.get() else {
        return;
    };
    // SAFETY: both windows are valid; a stale handle is reported as an error.
    unsafe {
        let above = GetWindow(host, GW_HWNDPREV).ok();
        if above == Some(overlay) {
            return;
        }
        debug!("putting the overlay back above the host");
        // Below the window that is above the host, or at the top of its band.
        if let Err(err) = SetWindowPos(
            overlay,
            Some(above.unwrap_or(HWND_TOP)),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        ) {
            warn!(%err, "could not raise the overlay");
        }
    }
}

/// Moves the overlay to where the host is now.
pub fn sync_overlay(host: HWND) {
    let Some(state) = host_state(host) else {
        return;
    };
    let Some(overlay) = state.overlay.get() else {
        return;
    };
    // Match the host's corner rounding: rounded when windowed, square in fullscreen or maximized.
    // SAFETY: `host` is valid.
    let square = state.fullscreen.get().is_some() || unsafe { IsZoomed(host) }.as_bool();
    let corners = if square {
        DWMWCP_DONOTROUND
    } else {
        DWMWCP_ROUND
    };
    if state.overlay_corners.replace(Some(corners)) != Some(corners) {
        set_dwm_attribute(overlay, DWMWA_WINDOW_CORNER_PREFERENCE, corners.0 as u32);
    }
    if let Some(bounds) = overlay_bounds(host) {
        move_window(
            overlay,
            bounds,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
        );
    }
}

/// The overlay's bounds in screen coordinates: the full client area of the host. Resize borders
/// are passed through to the host via `WM_NCHITTEST` (`HTTRANSPARENT`). `None` while the host is
/// minimized, when there is nothing sensible to return.
pub fn overlay_bounds(host: HWND) -> Option<RECT> {
    let mut client = RECT::default();
    let mut origin = POINT::default();
    // SAFETY: `host` is valid, and both structs are writable.
    unsafe {
        if IsIconic(host).as_bool() {
            return None;
        }
        GetClientRect(host, &mut client).ok()?;
        ClientToScreen(host, &mut origin).ok().ok()?;
    }
    client_rect(origin, client.right, client.bottom)
}

/// Whether the screen point in `lparam` falls on one of the host's resize borders.
pub fn is_resize_border(host: HWND, lparam: LPARAM) -> bool {
    let Some(state) = host_state(host) else {
        return false;
    };
    !matches!(hit_test(host, &state, lparam), HTCLIENT | HTCAPTION)
}

/// A rect at `origin` with the given `width` and `height`. `None` if empty.
fn client_rect(origin: POINT, width: i32, height: i32) -> Option<RECT> {
    (width > 0 && height > 0).then_some(RECT {
        left: origin.x,
        top: origin.y,
        right: origin.x + width,
        bottom: origin.y + height,
    })
}

/// How far the mouse may move with the button held, in pixels, before it counts as dragging.
pub fn drag_threshold(host: HWND) -> (i32, i32) {
    let dpi = window_dpi(host);
    // SAFETY: no preconditions.
    unsafe {
        (
            GetSystemMetricsForDpi(SM_CXDRAG, dpi),
            GetSystemMetricsForDpi(SM_CYDRAG, dpi),
        )
    }
}

/// Lets the host follow the mouse until the button is released. [`HostEvent::MoveFinished`] follows.
pub fn request_move(host: HWND) {
    post(host, WM_APP_DRAG_MOVE);
}

pub fn request(host: HWND, action: WindowAction) {
    // SAFETY: a stale handle is reported as an error.
    let posted = unsafe {
        PostMessageW(
            Some(host),
            WM_APP_WINDOW_ACTION,
            WPARAM(action as usize),
            LPARAM(0),
        )
    };
    if let Err(err) = posted {
        error!(%err, ?action, "PostMessageW failed");
    }
}

/// Replaces the keys that go to plugins.
pub fn set_plugin_keys(host: HWND, keys: BTreeSet<KeyChord>) {
    if let Some(state) = host_state(host) {
        debug!(count = keys.len(), "plugin keys");
        state.plugin_keys.replace(keys);
    }
}

pub fn window_mode(host: HWND) -> WindowMode {
    host_state(host).map_or_else(WindowMode::default, |state| current_mode(host, &state))
}

fn current_mode(hwnd: HWND, state: &HostState) -> WindowMode {
    // SAFETY: no preconditions; a stale handle reads as not maximized.
    let zoomed = unsafe { IsZoomed(hwnd) }.as_bool();
    let fullscreen = state.fullscreen.get().is_some();
    WindowMode {
        fullscreen,
        pip: state.pip.get().is_some() && !fullscreen,
        maximized: zoomed && !fullscreen,
    }
}

/// Tells the handler when the mode differs from what it last heard.
fn notify_mode(hwnd: HWND, state: &HostState) {
    let mode = current_mode(hwnd, state);
    if state.mode.replace(mode) != mode {
        debug!(?mode, "window mode");
        (state.handler)(hwnd, HostEvent::WindowMode(mode));
    }
}

/// Delivers the button release that the move loop swallowed. Without it, winit and Slint's adapter
/// keep treating the button as held, and the pointer never counts as having left the overlay.
pub fn release_overlay_button(host: HWND) {
    if let Some(overlay) = host_state(host).and_then(|state| state.overlay.get()) {
        post(overlay, WM_LBUTTONUP);
    }
}

/// In screen coordinates. `None` while there is no access to the cursor.
pub fn cursor_position() -> Option<(i32, i32)> {
    let mut cursor = POINT::default();
    // SAFETY: `cursor` is writable.
    unsafe { GetCursorPos(&mut cursor) }.ok()?;
    Some((cursor.x, cursor.y))
}

/// What playback needs to stay on while nobody touches the computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Awake {
    Nothing,
    /// Audio keeps playing, but the screen may turn off.
    System,
    Display,
}

/// Lasts until the next call, or until the calling thread ends.
pub fn keep_awake(awake: Awake) {
    let flags = match awake {
        Awake::Nothing => ES_CONTINUOUS,
        Awake::System => ES_CONTINUOUS | ES_SYSTEM_REQUIRED,
        Awake::Display => ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED,
    };
    // SAFETY: takes only flags.
    let previous = unsafe { SetThreadExecutionState(flags) };
    if previous.0 == 0 {
        warn!(?awake, "could not change the execution state");
    } else {
        debug!("execution state 0x{:08x} -> 0x{:08x}", previous.0, flags.0);
    }
}

/// Stops Windows 11 from running Laterna in its power-saving mode (EcoQoS) when another window has
/// the focus. Throttled, its threads run slower or only on efficiency cores, and playback
/// stutters as soon as the computer is busy with something else.
pub fn disable_power_throttling() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        // Laterna controls both; turned off in `StateMask`, so neither applies.
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: `state` is a valid PROCESS_POWER_THROTTLING_STATE and its size is passed with it.
    let result = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    match result {
        Ok(()) => info!("power throttling disabled"),
        // Windows before 10 1709 has no such setting; nothing is lost there.
        Err(err) => warn!(%err, "could not disable power throttling"),
    }
}

/// Runs Laterna above normal priority while it plays, so that a busy computer takes time from
/// other programs before it takes it from decoding and presenting video and audio.
pub fn set_playback_priority(playing: bool) {
    use windows::Win32::System::Threading::{
        ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, NORMAL_PRIORITY_CLASS, SetPriorityClass,
    };
    let class = if playing {
        ABOVE_NORMAL_PRIORITY_CLASS
    } else {
        NORMAL_PRIORITY_CLASS
    };
    // SAFETY: takes the current process's pseudo handle and a priority class.
    if let Err(err) = unsafe { SetPriorityClass(GetCurrentProcess(), class) } {
        warn!(%err, playing, "could not change the process priority");
    } else {
        debug!(playing, "process priority changed");
    }
}

pub fn request_close(host: HWND) {
    post(host, WM_CLOSE);
}

/// [`HostEvent::QuitAnswered`] follows.
pub fn answer_quit(host: HWND, answer: Answer) {
    // SAFETY: a stale handle is reported as an error.
    let posted = unsafe {
        PostMessageW(
            Some(host),
            WM_APP_QUIT_ANSWER,
            WPARAM(answer as usize),
            LPARAM(0),
        )
    };
    if let Err(err) = posted {
        error!(%err, ?answer, "PostMessageW failed");
    }
}

pub fn add_tray_icon(host: HWND, tip: &str) -> bool {
    tray::add(host, WM_APP_TRAY, tip)
}

pub fn unminimize(host: HWND) {
    // SAFETY: a stale handle makes the calls fail.
    unsafe {
        if IsIconic(host).as_bool() {
            let _ = ShowWindow(host, SW_RESTORE);
        }
    }
}

/// Hides the window and its overlay, or shows them again as they were, in front.
pub fn set_hidden(host: HWND, hidden: bool) {
    let overlay = host_state(host).and_then(|state| state.overlay.get());
    // SAFETY: a stale handle makes the calls fail.
    unsafe {
        // The host first when showing: the overlay is placed over it.
        if !hidden {
            let _ = ShowWindow(host, SW_SHOW);
            sync_overlay(host);
        }
        if let Some(overlay) = overlay {
            let _ = ShowWindow(overlay, if hidden { SW_HIDE } else { SW_SHOWNOACTIVATE });
        }
        if hidden {
            let _ = ShowWindow(host, SW_HIDE);
        } else if !SetForegroundWindow(host).as_bool() {
            debug!("SetForegroundWindow was refused");
        }
    }
}

fn post(hwnd: HWND, message: u32) {
    // SAFETY: a stale handle is reported as an error.
    if let Err(err) = unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0)) } {
        error!(%err, message, "PostMessageW failed");
    }
}

/// Logs every window below the host, which shows who would receive input over the video.
pub fn log_child_windows(host: HWND, when: &str) {
    let mut children: Vec<HWND> = Vec::new();
    // SAFETY: the callback gets a pointer to `children`, which outlives this synchronous call.
    unsafe {
        let _ = EnumChildWindows(
            Some(host),
            Some(collect_window),
            LPARAM(&raw mut children as isize),
        );
    }
    // SAFETY: no preconditions.
    let ui_thread = unsafe { GetCurrentThreadId() };
    info!(
        "child windows {when}: {} below host {:?} (main thread {ui_thread})",
        children.len(),
        host.0
    );
    for child in children {
        let mut class = [0u16; 256];
        // SAFETY: these accept any handle and fail harmlessly if the window is gone by now.
        let (length, thread, parent, enabled) = unsafe {
            (
                GetClassNameW(child, &mut class),
                GetWindowThreadProcessId(child, None),
                GetAncestor(child, GA_PARENT),
                IsWindowEnabled(child).as_bool(),
            )
        };
        let class = String::from_utf16_lossy(class.get(..length as usize).unwrap_or_default());
        info!(
            "  {:?} class={class} thread={thread} parent={:?} enabled={enabled}",
            child.0, parent.0
        );
    }
}

unsafe extern "system" fn collect_window(hwnd: HWND, list: LPARAM) -> BOOL {
    let ok = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `list` is the Vec that `log_child_windows` passed, and nothing else uses it
        // during the enumeration.
        if let Some(vec) = unsafe { (list.0 as *mut Vec<HWND>).as_mut() } {
            vec.push(hwnd);
            true
        } else {
            false
        }
    }));
    ok.unwrap_or(false).into()
}

type WindowProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

fn register_class(instance: HINSTANCE, name: PCWSTR, proc: WindowProc) -> Result<()> {
    // Load the embedded app icon (resource ID 1) for the taskbar and Alt+Tab.
    // SAFETY: `instance` is our module handle; resource ID 1 is optional if absent (e.g. tests).
    let (hicon, hicon_sm) = unsafe {
        let id = PCWSTR(std::ptr::without_provenance::<u16>(1));
        let big = LoadImageW(
            Some(instance),
            id,
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        )
        .ok()
        .map(|h| HICON(h.0))
        .unwrap_or_default();
        let small = LoadImageW(
            Some(instance),
            id,
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_SHARED,
        )
        .ok()
        .map(|h| HICON(h.0))
        .unwrap_or(big);
        (big, small)
    };
    // No CS_HREDRAW/CS_VREDRAW and no background brush: both make resizing flicker.
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(proc),
        hInstance: instance,
        hIcon: hicon,
        hIconSm: hicon_sm,
        // SAFETY: loads a system cursor.
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
        hbrBackground: HBRUSH::default(),
        lpszClassName: name,
        ..Default::default()
    };
    // SAFETY: `class` is fully initialised and its name is a static string.
    if unsafe { RegisterClassExW(&class) } == 0 {
        return Err(windows::core::Error::from_thread());
    }
    Ok(())
}

unsafe extern "system" fn video_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let handled = catch_unwind(AssertUnwindSafe(|| match message {
        WM_ERASEBKGND => Some(LRESULT(1)),
        WM_PAINT => {
            paint_black(hwnd);
            Some(LRESULT(0))
        }
        _ => None,
    }));
    match handled {
        Ok(Some(res)) => res,
        // SAFETY: forwards the arguments this procedure was called with.
        Ok(None) => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
        Err(_) => {
            error!(message, "the video window procedure panicked");
            LRESULT(0)
        }
    }
}

unsafe extern "system" fn host_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let handled = catch_unwind(AssertUnwindSafe(|| {
        handle_message(hwnd, message, wparam, lparam)
    }));
    match handled {
        Ok(Some(result)) => result,
        // SAFETY: forwards the arguments this procedure was called with.
        Ok(None) => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
        Err(_) => {
            error!(message, "the host window procedure panicked");
            LRESULT(0)
        }
    }
}

/// Returns `None` for messages that `DefWindowProcW` should handle.
fn handle_message(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    if message == WM_NCCREATE {
        // SAFETY: for WM_NCCREATE `lparam` is a CREATESTRUCTW, whose lpCreateParams is the
        // HostState pointer given to CreateWindowExW.
        unsafe {
            if let Some(create) = (lparam.0 as *const CREATESTRUCTW).as_ref() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            }
        }
        return None;
    }

    let state_rc = host_state(hwnd)?;
    let state = &*state_rc;

    match message {
        WM_NCCALCSIZE => {
            // SAFETY: `lparam` is a RECT, or an NCCALCSIZE_PARAMS that starts with that RECT.
            let rect = unsafe { (lparam.0 as *mut RECT).as_mut()? };
            *rect = client_area(hwnd, state, *rect);
            Some(LRESULT(0))
        }
        WM_NCHITTEST => Some(LRESULT(hit_test(hwnd, state, lparam) as isize)),
        // -1 keeps DefWindowProcW from drawing a classic caption over the client area.
        // SAFETY: forwards the message with the documented "don't repaint" lparam.
        WM_NCACTIVATE => Some(unsafe { DefWindowProcW(hwnd, message, wparam, LPARAM(-1)) }),
        WM_ERASEBKGND => Some(LRESULT(1)),
        WM_PAINT => {
            paint_black(hwnd);
            Some(LRESULT(0))
        }
        WM_SIZE => {
            if wparam.0 as u32 != SIZE_MINIMIZED {
                let width = (lparam.0 & 0xffff) as i32;
                let height = ((lparam.0 >> 16) & 0xffff) as i32;
                resize_video(state, width, height);
            }
            Some(LRESULT(0))
        }
        WM_WINDOWPOSCHANGED => {
            sync_overlay(hwnd);
            notify_mode(hwnd, state);
            // DefWindowProcW sends WM_SIZE and WM_MOVE from here.
            None
        }
        WM_SIZING => {
            let aspect = state.video_aspect.get()?;
            // SAFETY: `lparam` points to the proposed window rect, which we may change.
            let rect = unsafe { (lparam.0 as *mut RECT).as_mut()? };
            *rect = on_sizing(hwnd, wparam.0 as u32, aspect, *rect);
            Some(LRESULT(1))
        }
        WM_DPICHANGED => {
            if state.fullscreen.get().is_some() {
                cover_monitor(hwnd);
            } else {
                // SAFETY: `lparam` points to the suggested window rect.
                let suggested = *unsafe { (lparam.0 as *const RECT).as_ref()? };
                move_window(hwnd, suggested, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            // The resize border scales too, even if the window stays where it is.
            sync_overlay(hwnd);
            Some(LRESULT(0))
        }
        WM_DISPLAYCHANGE => {
            if state.fullscreen.get().is_some() {
                cover_monitor(hwnd);
            }
            None
        }
        WM_DWMCOMPOSITIONCHANGED => {
            extend_frame(hwnd);
            Some(LRESULT(0))
        }
        // Alt and F10 come as system keys. Those no plugin wants go on to DefWindowProcW, for
        // Alt+F4 and the window menu.
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let repeated = lparam.0 & (1 << 30) != 0;
            // On Windows, `Ctrl+Alt+<key>` arrives as `WM_KEYDOWN` rather than `WM_SYSKEYDOWN`,
            // so also check `VK_MENU` to detect Alt in combination with Ctrl.
            let alt =
                (message == WM_SYSKEYDOWN && lparam.0 & (1 << 29) != 0) || is_key_down(VK_MENU);
            let key = VIRTUAL_KEY(wparam.0 as u16);
            let handled = on_key(hwnd, state, key, alt, repeated);
            if message == WM_SYSKEYDOWN {
                state.swallow_sys_char.set(handled);
            }
            handled.then_some(LRESULT(0))
        }
        // Otherwise DefWindowProcW looks for a menu shortcut, and beeps.
        WM_SYSCHAR => state.swallow_sys_char.replace(false).then_some(LRESULT(0)),
        WM_CHAR if state.input_mode.get() == InputMode::TextInput => {
            if let Some(ch) = char::from_u32(wparam.0 as u32)
                && ch >= ' '
                && ch != '\u{7f}'
            {
                (state.handler)(hwnd, HostEvent::TextChar(ch));
            }
            Some(LRESULT(0))
        }
        // Only the resize borders get here, because the overlay covers the rest.
        WM_LBUTTONDOWN | WM_NCLBUTTONDOWN => {
            // SAFETY: no preconditions.
            let focus = unsafe { GetFocus() };
            debug!(
                "click on the host: it has keyboard focus: {}",
                focus == hwnd
            );
            None
        }
        WM_DROPFILES => {
            if let Some(path) = dropped_file(HDROP(wparam.0 as *mut c_void)) {
                (state.handler)(hwnd, HostEvent::OpenFile(path));
            }
            Some(LRESULT(0))
        }
        // DefWindowProcW would destroy the window while mpv still renders into it.
        WM_CLOSE => {
            (state.handler)(hwnd, HostEvent::CloseRequested);
            Some(LRESULT(0))
        }
        WM_APP_TRAY => {
            match tray::click(hwnd, wparam, lparam) {
                Some(tray::Click::Open) => (state.handler)(hwnd, HostEvent::TrayOpened),
                Some(tray::Click::Quit) => {
                    (state.handler)(hwnd, HostEvent::QuitAnswered(Answer::Quit));
                }
                None => {}
            }
            Some(LRESULT(0))
        }
        WM_APP_QUIT_ANSWER => {
            let answer = [Answer::Stay, Answer::Tray, Answer::Quit]
                .into_iter()
                .find(|answer| *answer as usize == wparam.0)?;
            (state.handler)(hwnd, HostEvent::QuitAnswered(answer));
            Some(LRESULT(0))
        }
        _ if {
            let msg = tray::taskbar_created();
            msg != 0 && message == msg
        } => {
            (state.handler)(hwnd, HostEvent::TrayLost);
            None
        }
        WM_APP_PLAYER_EVENT => {
            (state.handler)(hwnd, HostEvent::PlayerEvent);
            Some(LRESULT(0))
        }
        WM_APP_MPV_DESTROYED => {
            (state.handler)(hwnd, HostEvent::MpvDestroyed);
            Some(LRESULT(0))
        }
        WM_APP_PLUGIN_REQUEST => {
            (state.handler)(hwnd, HostEvent::PluginRequest);
            Some(LRESULT(0))
        }
        WM_APP_STREAM => {
            (state.handler)(hwnd, HostEvent::StreamOutcome);
            Some(LRESULT(0))
        }
        WM_APP_THUMBNAIL => {
            (state.handler)(hwnd, HostEvent::Thumbnail);
            Some(LRESULT(0))
        }
        WM_APP_AUTH => {
            (state.handler)(hwnd, HostEvent::AuthOutcome);
            Some(LRESULT(0))
        }
        WM_APP_POINTS => {
            (state.handler)(hwnd, HostEvent::PointsOutcome);
            Some(LRESULT(0))
        }
        WM_APP_DRAG_MOVE => {
            if state.fullscreen.get().is_none() && is_primary_button_down() {
                move_with_mouse(hwnd);
                // The window may be gone by now, but its state isn't before the event loop ends.
                (state.handler)(hwnd, HostEvent::MoveFinished);
            }
            Some(LRESULT(0))
        }
        WM_APP_WINDOW_ACTION => {
            if let Some(action) = WindowAction::from_wparam(wparam)
                && !state.dialog_open.get()
            {
                run_action(hwnd, state, action);
            }
            Some(LRESULT(0))
        }
        WM_NCDESTROY => {
            // SAFETY: this is the window's last message, so the state isn't needed any more.
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
            None
        }
        _ => None,
    }
}

/// Asks the hardware: a posted message overtakes queued input, so for `GetKeyState` a button that
/// was just released could still be down.
fn is_primary_button_down() -> bool {
    // SAFETY: no preconditions.
    unsafe {
        let button = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
            VK_RBUTTON
        } else {
            VK_LBUTTON
        };
        GetAsyncKeyState(i32::from(button.0)) < 0
    }
}

/// Runs the system's move loop, as if the caption had been pressed. Returns when it ends.
fn move_with_mouse(hwnd: HWND) {
    let mut cursor = POINT::default();
    // SAFETY: `cursor` is writable and `hwnd` is valid. No state is borrowed mutably while the
    // modal loop dispatches messages.
    unsafe {
        if let Err(err) = GetCursorPos(&mut cursor) {
            error!(%err, "GetCursorPos failed");
            return;
        }
        // winit captured the mouse for the overlay when the button went down.
        if let Err(err) = ReleaseCapture() {
            warn!(%err, "ReleaseCapture failed");
        }
        SendMessageW(
            hwnd,
            WM_NCLBUTTONDOWN,
            Some(WPARAM(HTCAPTION as usize)),
            Some(pack_point(cursor)),
        );
    }
}

/// Screen coordinates in the form mouse messages carry them, which may be negative.
fn pack_point(point: POINT) -> LPARAM {
    LPARAM(((point.y as u16 as u32) << 16 | point.x as u16 as u32) as i32 as isize)
}

/// Returns whether the key is one of ours or a plugin's.
fn on_key(hwnd: HWND, state: &HostState, key: VIRTUAL_KEY, alt: bool, repeated: bool) -> bool {
    let chord = KeyChord {
        ctrl: is_key_down(VK_CONTROL),
        alt,
        shift: is_key_down(VK_SHIFT),
        key: key.0,
    };
    use crate::config::{self, Shortcut::*};

    let config = config::get();
    let mode = state.input_mode.get();
    let normal = mode == InputMode::Normal;
    let menu_mod = if mode == InputMode::TextInput {
        chord.ctrl || chord.alt
    } else {
        chord.has_modifiers()
    };
    let configured = config.shortcut(chord);
    let action =
        if normal || configured.is_some_and(|action| action.available_in_menu() && menu_mod) {
            configured
        } else {
            let writes_text = matches!(chord.key, 0x20 | 0x30..=0x39 | 0x41..=0x5A | 0x60..=0x69);
            if mode == InputMode::TextInput && writes_text && !chord.ctrl && !chord.alt {
                None
            } else {
                config.menu_shortcut(chord)
            }
        };
    let Some(action) = action else {
        if (normal || menu_mod) && state.plugin_keys.borrow().contains(&chord) {
            (state.handler)(
                hwnd,
                HostEvent::PluginKey {
                    key: chord,
                    repeat: repeated,
                },
            );
            return true;
        }
        return mode == InputMode::PopupNav && !chord.has_modifiers();
    };
    if repeated
        && !matches!(
            action,
            VolumeUp
                | VolumeDown
                | SeekBackward
                | SeekForward
                | LeaveFullscreenOrPip
                | MenuPrevious
                | MenuNext
                | MenuBackspace
        )
    {
        return true;
    }
    let event = match action {
        Paste => HostEvent::Paste,
        CopyLink => HostEvent::CopyLink,
        Download => HostEvent::Download,
        Downloads => HostEvent::ToggleDownloads,
        History => HostEvent::ToggleHistory,
        Search => HostEvent::ToggleSearch,
        ChannelVideos => HostEvent::ToggleChannelVideos,
        YouTubeChannels => HostEvent::ToggleYouTubeChannels,
        PersonalHistory => HostEvent::TogglePersonalHistory,
        Accounts => HostEvent::ToggleAccounts,
        Options => HostEvent::ToggleOptions,
        PlayPause => HostEvent::TogglePause,
        Quit => HostEvent::CloseRequested,
        VolumeUp => HostEvent::AdjustVolume {
            change: config.volume_step,
            may_boost: !repeated,
        },
        VolumeDown => HostEvent::AdjustVolume {
            change: -config.volume_step,
            may_boost: false,
        },
        Mute => HostEvent::ToggleMute,
        SeekBackward => HostEvent::SeekRelative(-config.seek_step),
        SeekForward => HostEvent::SeekRelative(config.seek_step),
        Speed(slot) => HostEvent::SetSpeed(config.speeds[slot]),
        SubtitleLater => HostEvent::AdjustSubtitleDelay(Some(config.subtitle_delay_step)),
        SubtitleEarlier => HostEvent::AdjustSubtitleDelay(Some(-config.subtitle_delay_step)),
        SubtitleReset => HostEvent::AdjustSubtitleDelay(None),
        SeekPercent(percent) => HostEvent::SeekPercent(percent),
        MenuClose => HostEvent::ClosePopups,
        MenuPrevious => HostEvent::NavMove(-1),
        MenuNext => HostEvent::NavMove(1),
        MenuConfirm => HostEvent::NavConfirm,
        MenuBackspace if mode == InputMode::TextInput => HostEvent::TextBackspace,
        MenuBackspace => return true,
        Fullscreen => {
            toggle_fullscreen(hwnd, state);
            return true;
        }
        PictureInPicture => {
            toggle_pip(hwnd, state);
            return true;
        }
        Screenshot => HostEvent::TakeScreenshot,
        LeaveFullscreenOrPip => {
            (state.handler)(hwnd, HostEvent::ClosePopups);
            if state.fullscreen.get().is_some() {
                leave_fullscreen(hwnd, state);
            } else {
                leave_pip(hwnd, state);
            }
            return true;
        }
    };
    (state.handler)(hwnd, event);
    true
}

/// As of the message being handled.
fn is_key_down(key: VIRTUAL_KEY) -> bool {
    // SAFETY: no preconditions.
    unsafe { GetKeyState(i32::from(key.0)) < 0 }
}

fn run_action(hwnd: HWND, state: &HostState, action: WindowAction) {
    debug!(?action);
    match action {
        WindowAction::ToggleFullscreen => toggle_fullscreen(hwnd, state),
        WindowAction::TogglePip => toggle_pip(hwnd, state),
        WindowAction::Minimize => {
            // SAFETY: `hwnd` is valid.
            unsafe {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
        }
        WindowAction::ToggleMaximize => {
            if state.fullscreen.get().is_some() || state.pip.get().is_some() {
                return;
            }
            // SAFETY: `hwnd` is valid.
            unsafe {
                let command = if IsZoomed(hwnd).as_bool() {
                    SW_RESTORE
                } else {
                    SW_MAXIMIZE
                };
                let _ = ShowWindow(hwnd, command);
            }
        }
        WindowAction::OpenFile => {
            if let Some(path) = pick_file(hwnd, state) {
                (state.handler)(hwnd, HostEvent::OpenFile(path));
            }
        }
        WindowAction::PickImageFile => {
            if let Some(path) = pick_with_filter(hwnd, state, IMAGE_FILTER, w!("Choose Thumbnail"))
            {
                (state.handler)(hwnd, HostEvent::ImagePicked(path));
            }
        }
        WindowAction::PickDownloadFolder => {
            if let Some(path) = pick_folder(hwnd, state) {
                (state.handler)(hwnd, HostEvent::DownloadFolderPicked(path));
            }
        }
        WindowAction::PickScreenshotFolder => {
            if let Some(path) = pick_folder(hwnd, state) {
                (state.handler)(hwnd, HostEvent::ScreenshotFolderPicked(path));
            }
        }
    }
}

/// Runs the system's file dialog, owned by the host. `None` if it was cancelled.
fn pick_file(hwnd: HWND, state: &HostState) -> Option<String> {
    pick_with_filter(hwnd, state, MEDIA_FILTER, w!("Open"))
}

fn pick_with_filter(
    hwnd: HWND,
    state: &HostState,
    filter: PCWSTR,
    title: PCWSTR,
) -> Option<String> {
    run_dialog(state, || {
        let mut buffer = vec![0u16; 32 * 1024];
        let mut dialog = OPENFILENAMEW {
            lStructSize: size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: hwnd,
            lpstrFilter: filter,
            nFilterIndex: 1,
            lpstrFile: PWSTR(buffer.as_mut_ptr()),
            nMaxFile: buffer.len() as u32,
            lpstrTitle: title,
            Flags: OFN_EXPLORER
                | OFN_FILEMUSTEXIST
                | OFN_PATHMUSTEXIST
                | OFN_HIDEREADONLY
                | OFN_NOCHANGEDIR,
            ..Default::default()
        };
        // SAFETY: `dialog` and the buffer it points to live through the call, which runs a modal
        // loop; no state is borrowed mutably meanwhile.
        let picked = unsafe { GetOpenFileNameW(&mut dialog) }.as_bool();
        let failure = if picked {
            None
        } else {
            // SAFETY: no preconditions.
            Some(unsafe { CommDlgExtendedError() })
        };

        match failure {
            None => {
                let length = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
                Some(String::from_utf16_lossy(&buffer[..length]))
            }
            Some(code) if code.0 == 0 => None,
            Some(code) => {
                error!("the file dialog failed: 0x{:x}", code.0);
                None
            }
        }
    })
}

/// Lets the user choose a folder. `None` if that was cancelled.
fn pick_folder(hwnd: HWND, state: &HostState) -> Option<String> {
    run_dialog(state, || {
        // SAFETY: COM is initialized while this runs. `Show` runs a modal loop, during which no
        // state is borrowed mutably. The name is freed once, after its last use.
        let picked = unsafe {
            CoCreateInstance::<_, IFileOpenDialog>(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
                .and_then(|dialog| {
                    dialog
                        .SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
                    dialog.SetTitle(w!("Choose Download Folder"))?;
                    dialog.Show(Some(hwnd))?;
                    let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
                    Ok(take_com_string(name))
                })
        };
        match picked {
            Ok(path) => path,
            Err(err) if err.code() == ERROR_CANCELLED.to_hresult() => None,
            Err(err) => {
                error!(%err, "the folder dialog failed");
                None
            }
        }
    })
}

/// Reads a string that COM allocated, and frees it.
///
/// # Safety
/// `text` must be a NUL-terminated string from the COM allocator that nothing else frees.
unsafe fn take_com_string(text: PWSTR) -> Option<String> {
    // SAFETY: guaranteed by the caller.
    unsafe {
        let string = text.to_string().ok();
        CoTaskMemFree(Some(text.0.cast_const().cast()));
        string
    }
}

/// The user's Downloads folder, wherever they moved it.
pub fn downloads_folder() -> Option<std::path::PathBuf> {
    // SAFETY: the returned string is ours to free, which happens once.
    let path = unsafe {
        SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None)
            .map(|path| take_com_string(path))
    };
    path.inspect_err(|err| warn!(%err, "could not find the Downloads folder"))
        .ok()
        .flatten()
        .map(Into::into)
}

/// Opens Explorer with `file` selected, or `folder` if the file is unknown or gone.
pub fn show_in_folder(file: Option<&std::path::Path>, folder: &std::path::Path) {
    use std::os::windows::process::CommandExt;
    let mut explorer = std::process::Command::new("explorer.exe");
    match file.filter(|file| file.is_file()) {
        // Explorer parses its command line itself: only the path may be quoted. Paths can't
        // contain quotes.
        Some(file) => explorer.raw_arg(format!("/select,\"{}\"", file.display())),
        None => explorer.arg(folder),
    };
    if let Err(err) = explorer.spawn() {
        warn!(%err, "could not open Explorer");
    }
}

struct DialogGuard<'a> {
    state: &'a HostState,
    overlay: Option<HWND>,
    com_initialized: bool,
}

impl Drop for DialogGuard<'_> {
    fn drop(&mut self) {
        if self.com_initialized {
            // SAFETY: balances the `CoInitializeEx` in `run_dialog`.
            unsafe { CoUninitialize() };
        }
        if let Some(overlay) = self.overlay {
            // SAFETY: `overlay` is our window; a stale handle is ignored.
            unsafe {
                let _ = EnableWindow(overlay, true);
            }
        }
        self.state.dialog_open.set(false);
    }
}

/// Runs one of the system's modal dialogs with COM initialized, unless one is open already.
fn run_dialog<T>(state: &HostState, dialog: impl FnOnce() -> Option<T>) -> Option<T> {
    if state.dialog_open.replace(true) {
        return None;
    }
    // The dialog disables its owner, but the overlay is a window of its own.
    let overlay = state.overlay.get();
    if let Some(overlay) = overlay {
        // SAFETY: `overlay` is our window; a stale handle is ignored.
        unsafe {
            let _ = EnableWindow(overlay, false);
        }
    }
    // The dialog uses the shell, which wants COM on this thread. S_FALSE means that it already
    // was, which still has to be balanced; another apartment type is left alone.
    // SAFETY: balanced by `DialogGuard::drop` when it succeeded.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let _guard = DialogGuard {
        state,
        overlay,
        com_initialized: com.is_ok(),
    };
    dialog()
}

/// The first dropped file. Always releases the drop handle.
fn dropped_file(drop: HDROP) -> Option<String> {
    let path = first_file(drop, "dropped");
    // SAFETY: `drop` comes from WM_DROPFILES and is released exactly once, after its last use.
    unsafe { DragFinish(drop) };
    path
}

/// The first file of a list of files, as dragged or copied.
fn first_file(files: HDROP, what: &str) -> Option<String> {
    // SAFETY: `files` is a valid HDROP, and the buffer is as long as the call is told.
    let path = unsafe {
        let count = DragQueryFileW(files, u32::MAX, None);
        if count == 0 {
            return None;
        }
        if count > 1 {
            warn!("{count} files {what}: opening the first, ignoring the others");
        }
        let mut buffer = vec![0u16; DragQueryFileW(files, 0, None) as usize + 1];
        let length = DragQueryFileW(files, 0, Some(&mut buffer)) as usize;
        buffer.truncate(length);
        buffer
    };
    if path.is_empty() {
        error!("could not read the path of the file {what}");
        return None;
    }
    String::from_utf16(&path)
        .inspect_err(|_| {
            error!(
                "skipping a file {what} whose path isn't valid Unicode: {}",
                String::from_utf16_lossy(&path)
            );
        })
        .ok()
}

/// What the clipboard holds that could be opened.
#[derive(Debug)]
pub enum Clipboard {
    /// The first of the files copied, for example in Explorer.
    File(String),
    Text(String),
}

/// Opens the clipboard, trying again if another program has it open just now. The caller closes it.
fn open_clipboard(host: HWND) -> bool {
    // SAFETY: `host` is ours.
    let open = || unsafe { OpenClipboard(Some(host)) };
    let mut opened = open();
    for _ in 0..2 {
        if opened.is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        opened = open();
    }
    opened
        .inspect_err(|err| warn!(%err, "could not open the clipboard"))
        .is_ok()
}

/// Replaces what the clipboard holds. Returns whether that worked.
pub fn set_clipboard_text(host: HWND, text: &str) -> bool {
    if !open_clipboard(host) {
        return false;
    }
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: the clipboard is open for `host`. The block is as large as `units`, unlocked before
    // the clipboard takes it over, and freed with `GlobalFree` if locking or `SetClipboardData` fails.
    let result = unsafe {
        EmptyClipboard()
            .and_then(|()| GlobalAlloc(GMEM_MOVEABLE, units.len() * size_of::<u16>()))
            .and_then(|memory| {
                let data = GlobalLock(memory).cast::<u16>();
                if data.is_null() {
                    let err = windows::core::Error::from_thread();
                    let _ = GlobalFree(Some(memory));
                    return Err(err);
                }
                data.copy_from_nonoverlapping(units.as_ptr(), units.len());
                // Returns false once the lock count is zero, which isn't an error.
                let _ = GlobalUnlock(memory);
                let set = SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(memory.0)));
                if set.is_err() {
                    let _ = GlobalFree(Some(memory));
                }
                set
            })
    };
    // SAFETY: opened above.
    if let Err(err) = unsafe { CloseClipboard() } {
        warn!(%err, "could not close the clipboard");
    }
    result
        .inspect_err(|err| warn!(%err, "could not write to the clipboard"))
        .is_ok()
}

/// Reads the clipboard. `None` if it holds neither files nor text, or can't be opened.
pub fn clipboard(host: HWND) -> Option<Clipboard> {
    // SAFETY: the clipboard is opened for `host`, which is ours, and closed before returning.
    // Handles from GetClipboardData belong to the clipboard and are only read while it is open.
    unsafe {
        if !open_clipboard(host) {
            return None;
        }
        let contents = if IsClipboardFormatAvailable(u32::from(CF_HDROP.0)).is_ok() {
            GetClipboardData(u32::from(CF_HDROP.0))
                .ok()
                .and_then(|data| first_file(HDROP(data.0), "copied"))
                .map(Clipboard::File)
        } else if IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT.0)).is_ok() {
            GetClipboardData(u32::from(CF_UNICODETEXT.0))
                .ok()
                .and_then(|data| global_text(HGLOBAL(data.0)))
                .map(Clipboard::Text)
        } else {
            None
        };
        if let Err(err) = CloseClipboard() {
            warn!(%err, "could not close the clipboard");
        }
        contents
    }
}

/// The text in a global memory block, up to its first NUL.
///
/// # Safety
/// `memory` must hold UTF-16 text, and stay valid during the call.
unsafe fn global_text(memory: HGLOBAL) -> Option<String> {
    // SAFETY: the caller guarantees `memory`; we scan via raw pointer reads up to the NUL
    // terminator within `size` so uninitialized trailing bytes are never part of `&[u16]`.
    unsafe {
        let size = GlobalSize(memory) / 2;
        let data = GlobalLock(memory).cast::<u16>();
        if data.is_null() {
            return None;
        }
        let mut length = 0;
        while length < size && *data.add(length) != 0 {
            length += 1;
        }
        let units = std::slice::from_raw_parts(data, length);
        let text = String::from_utf16_lossy(units);
        // Returns false once the lock count is zero, which isn't an error.
        let _ = GlobalUnlock(memory);
        Some(text)
    }
}

/// The client area for a proposed window rect: all of it, except where a maximized window reaches
/// beyond the work area.
fn client_area(hwnd: HWND, state: &HostState, window: RECT) -> RECT {
    // SAFETY: `hwnd` is valid.
    if state.fullscreen.get().is_some() || !unsafe { IsZoomed(hwnd) }.as_bool() {
        return window;
    }
    let dpi = window_dpi(hwnd);
    // SAFETY: no preconditions.
    let (frame_x, frame_y) = unsafe {
        let padding = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
        (
            GetSystemMetricsForDpi(SM_CXFRAME, dpi) + padding,
            GetSystemMetricsForDpi(SM_CYFRAME, dpi) + padding,
        )
    };
    let mut client = RECT {
        left: window.left + frame_x,
        top: window.top + frame_y,
        right: window.right - frame_x,
        bottom: window.bottom - frame_y,
    };

    // SAFETY: `client` is a valid rect. The window's own monitor may not be up to date yet.
    let monitor = unsafe { MonitorFromRect(&client, MONITOR_DEFAULTTONEAREST) };
    if let Some(info) = monitor_info(monitor) {
        // Without a gap, an auto-hidden taskbar never notices the mouse at the screen edge.
        for (edge, side, gap) in [
            (ABE_LEFT, &mut client.left, 1),
            (ABE_TOP, &mut client.top, 1),
            (ABE_RIGHT, &mut client.right, -1),
            (ABE_BOTTOM, &mut client.bottom, -1),
        ] {
            if has_auto_hide_taskbar(edge, info.rcMonitor) {
                *side += gap;
            }
        }
    }
    client
}

fn has_auto_hide_taskbar(edge: u32, monitor: RECT) -> bool {
    let mut data = APPBARDATA {
        cbSize: size_of::<APPBARDATA>() as u32,
        uEdge: edge,
        rc: monitor,
        ..Default::default()
    };
    // SAFETY: `data` is initialised as ABM_GETAUTOHIDEBAREX requires.
    unsafe { SHAppBarMessage(ABM_GETAUTOHIDEBAREX, &mut data) != 0 }
}

fn hit_test(hwnd: HWND, state: &HostState, lparam: LPARAM) -> u32 {
    if state.fullscreen.get().is_some() {
        return HTCLIENT;
    }
    let mut window = RECT::default();
    // SAFETY: `hwnd` is valid and `window` is writable.
    if unsafe { GetWindowRect(hwnd, &mut window) }.is_err() {
        return HTCLIENT;
    }
    // Screen coordinates, which are negative on monitors left of or above the primary one.
    let point = POINT {
        x: i32::from(lparam.0 as i16),
        y: i32::from((lparam.0 >> 16) as i16),
    };
    // SAFETY: `hwnd` is valid.
    let border = if unsafe { IsZoomed(hwnd) }.as_bool() {
        0
    } else {
        scale(RESIZE_BORDER_DIP, window_dpi(hwnd))
    };
    zone_at(window, point, border)
}

/// Which part of a frameless window `point` is on. Everything inside the borders drags it.
fn zone_at(window: RECT, point: POINT, border: i32) -> u32 {
    let left = point.x < window.left + border;
    let right = point.x >= window.right - border;
    let top = point.y < window.top + border;
    let bottom = point.y >= window.bottom - border;
    match (left, right, top, bottom) {
        (true, _, true, _) => HTTOPLEFT,
        (_, true, true, _) => HTTOPRIGHT,
        (true, _, _, true) => HTBOTTOMLEFT,
        (_, true, _, true) => HTBOTTOMRIGHT,
        (true, ..) => HTLEFT,
        (_, true, ..) => HTRIGHT,
        (_, _, true, _) => HTTOP,
        (.., true) => HTBOTTOM,
        _ => HTCAPTION,
    }
}

/// Reshapes the rect proposed by WM_SIZING to the video's aspect ratio.
fn on_sizing(hwnd: HWND, edge: u32, aspect: f64, rect: RECT) -> RECT {
    let dpi = window_dpi(hwnd);
    // Windows enforces these limits afterwards, on each axis separately, which would break the
    // ratio if we didn't stay within them.
    // SAFETY: no preconditions.
    let (min, max) = unsafe {
        (
            (
                GetSystemMetricsForDpi(SM_CXMINTRACK, dpi),
                GetSystemMetricsForDpi(SM_CYMINTRACK, dpi),
            ),
            (
                GetSystemMetricsForDpi(SM_CXMAXTRACK, dpi),
                GetSystemMetricsForDpi(SM_CYMAXTRACK, dpi),
            ),
        )
    };
    lock_aspect(rect, edge, aspect, min, max)
}

/// Fits `rect` to `aspect` (width / height), keeping the sides opposite to the dragged `edge`.
/// `min` and `max` are (width, height).
fn lock_aspect(rect: RECT, edge: u32, aspect: f64, min: (i32, i32), max: (i32, i32)) -> RECT {
    let width = f64::from(rect.right - rect.left);
    let width_for_height = f64::from(rect.bottom - rect.top) * aspect;
    let wanted = match edge {
        WMSZ_LEFT | WMSZ_RIGHT => width,
        WMSZ_TOP | WMSZ_BOTTOM => width_for_height,
        _ => width.max(width_for_height),
    };
    let smallest = f64::from(min.0).max(f64::from(min.1) * aspect);
    let largest = f64::from(max.0).min(f64::from(max.1) * aspect);
    let width = wanted.min(largest).max(smallest);
    let height = (width / aspect).round() as i32;
    let width = width.round() as i32;

    let mut fitted = rect;
    if matches!(edge, WMSZ_LEFT | WMSZ_TOPLEFT | WMSZ_BOTTOMLEFT) {
        fitted.left = rect.right - width;
    } else {
        fitted.right = rect.left + width;
    }
    if matches!(edge, WMSZ_TOP | WMSZ_TOPLEFT | WMSZ_TOPRIGHT) {
        fitted.top = rect.bottom - height;
    } else {
        fitted.bottom = rect.top + height;
    }
    fitted
}

fn toggle_fullscreen(hwnd: HWND, state: &HostState) {
    if state.fullscreen.get().is_some() {
        leave_fullscreen(hwnd, state);
    } else {
        enter_fullscreen(hwnd, state);
    }
}

fn enter_fullscreen(hwnd: HWND, state: &HostState) {
    // Fullscreen goes back to the window as it was before picture-in-picture.
    leave_pip(hwnd, state);
    // That may have gone back to fullscreen already.
    if state.fullscreen.get().is_some() {
        return;
    }
    let Some(placement) = window_placement(hwnd) else {
        return;
    };
    // SAFETY: `hwnd` is valid.
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
    // Set first, because the calls below re-enter the window procedure.
    state.fullscreen.set(Some((style, placement)));

    set_dwm_attribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        DWMWCP_DONOTROUND.0 as u32,
    );
    let windowed = (WS_OVERLAPPEDWINDOW | WS_MAXIMIZE).0 as isize;
    // SAFETY: `hwnd` is valid, and cover_monitor applies the new style.
    unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, (style & !windowed) | WS_POPUP.0 as isize) };
    cover_monitor(hwnd);
}

fn leave_fullscreen(hwnd: HWND, state: &HostState) {
    let Some((style, placement)) = state.fullscreen.take() else {
        return;
    };
    // This order matters: passing coordinates to SetWindowPos after SetWindowPlacement would
    // unmaximize a window that was maximized before.
    // SAFETY: `hwnd` is valid, and both values were read from it.
    unsafe {
        SetWindowLongPtrW(hwnd, GWL_STYLE, style);
        if let Err(err) = SetWindowPlacement(hwnd, &placement) {
            error!(%err, "SetWindowPlacement failed");
        }
        if let Err(err) = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
        ) {
            error!(%err, "SetWindowPos failed");
        }
    }
    set_dwm_attribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND.0 as u32);
}

fn toggle_pip(hwnd: HWND, state: &HostState) {
    if state.pip.get().is_some() {
        leave_pip(hwnd, state);
    } else {
        enter_pip(hwnd, state);
    }
}

fn enter_pip(hwnd: HWND, state: &HostState) {
    let was_fullscreen = state.fullscreen.get().is_some();
    leave_fullscreen(hwnd, state);
    let Some(mut placement) = window_placement(hwnd) else {
        return;
    };
    let rect = match state.last_pip.get() {
        // SAFETY: `rect` is a valid rect.
        Some(rect) if !unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) }.is_invalid() => {
            rect
        }
        _ => {
            let Some(info) = window_monitor(hwnd) else {
                return;
            };
            let dpi = window_dpi(hwnd);
            let aspect = state.video_aspect.get().unwrap_or(16.0 / 9.0);
            pip_rect(
                info.rcWork,
                aspect,
                scale(PIP_SIZE_DIP, dpi),
                scale(PIP_MARGIN_DIP, dpi),
            )
        }
    };
    state.pip.set(Some((placement, was_fullscreen)));
    info!("entering picture-in-picture");

    // SAFETY: `hwnd` is valid, and `placement` was read from it.
    unsafe {
        if IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            // Moving a maximized window would leave it marked as maximized.
            placement.showCmd = SW_SHOWNORMAL.0 as u32;
            if let Err(err) = SetWindowPlacement(hwnd, &placement) {
                error!(%err, "SetWindowPlacement failed");
            }
        }
        // Owned windows, like the overlay, become topmost along with their owner.
        if let Err(err) = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOACTIVATE,
        ) {
            error!(%err, "could not move the window into picture-in-picture");
        }
    }
    raise_overlay(hwnd, state);
}

fn leave_pip(hwnd: HWND, state: &HostState) {
    let Some((placement, was_fullscreen)) = state.pip.take() else {
        return;
    };
    info!("leaving picture-in-picture");
    let mut rect = RECT::default();
    // SAFETY: `hwnd` is valid, `rect` is writable, and `placement` was read from the window.
    unsafe {
        if !IsZoomed(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
            && GetWindowRect(hwnd, &mut rect).is_ok()
        {
            state.last_pip.set(Some(rect));
        }
        if let Err(err) = SetWindowPos(
            hwnd,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        ) {
            error!(%err, "could not take the window out of topmost");
        }
        if let Err(err) = SetWindowPlacement(hwnd, &placement) {
            error!(%err, "SetWindowPlacement failed");
        }
    }
    raise_overlay(hwnd, state);
    if was_fullscreen {
        enter_fullscreen(hwnd, state);
    }
}

/// A window for `aspect` (width / height) whose longer side is `size`, in the bottom-right corner
/// of `work`, `margin` away from its edges.
fn pip_rect(work: RECT, aspect: f64, size: i32, margin: i32) -> RECT {
    let (width, height) = if aspect >= 1.0 {
        (size, (f64::from(size) / aspect).round() as i32)
    } else {
        ((f64::from(size) * aspect).round() as i32, size)
    };
    RECT {
        left: work.right - margin - width,
        top: work.bottom - margin - height,
        right: work.right - margin,
        bottom: work.bottom - margin,
    }
}

fn window_placement(hwnd: HWND) -> Option<WINDOWPLACEMENT> {
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: `hwnd` is valid and `placement.length` is set.
    unsafe { GetWindowPlacement(hwnd, &mut placement) }
        .inspect_err(|err| error!(%err, "GetWindowPlacement failed"))
        .ok()?;
    Some(placement)
}

fn cover_monitor(hwnd: HWND) {
    if let Some(info) = window_monitor(hwnd) {
        move_window(
            hwnd,
            info.rcMonitor,
            SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
        );
    }
}

fn move_window(hwnd: HWND, rect: RECT, flags: SET_WINDOW_POS_FLAGS) {
    // SAFETY: a stale handle is reported as an error.
    let moved = unsafe {
        SetWindowPos(
            hwnd,
            None,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            flags,
        )
    };
    if let Err(err) = moved {
        error!(%err, "SetWindowPos failed");
    }
}

/// mpv's own window follows this one by itself.
fn resize_video(state: &HostState, width: i32, height: i32) {
    let video = state.video.get();
    if !video.is_invalid() {
        let rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        move_window(video, rect, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// Covers whatever mpv doesn't draw on, such as the whole window before the first file.
fn paint_black(hwnd: HWND) {
    let mut paint = PAINTSTRUCT::default();
    // SAFETY: called for WM_PAINT of this window, with BeginPaint and EndPaint paired. The stock
    // brush must not be freed.
    unsafe {
        let dc = BeginPaint(hwnd, &mut paint);
        FillRect(dc, &paint.rcPaint, HBRUSH(GetStockObject(BLACK_BRUSH).0));
        let _ = EndPaint(hwnd, &paint);
    }
}

/// One pixel of DWM frame is enough to keep the window's shadow.
fn extend_frame(hwnd: HWND) {
    let margins = MARGINS {
        cyTopHeight: 1,
        ..Default::default()
    };
    // SAFETY: `hwnd` is valid and `margins` lives for the call.
    if let Err(err) = unsafe { DwmExtendFrameIntoClientArea(hwnd, &margins) } {
        warn!(%err, "DwmExtendFrameIntoClientArea failed, the window has no shadow");
    }
}

/// For the cosmetic Windows 11 attributes, which all take a 32-bit value.
pub fn set_dwm_attribute(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: u32) {
    // SAFETY: the pointer and size describe `value`.
    let result = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            attribute,
            (&raw const value).cast(),
            size_of::<u32>() as u32,
        )
    };
    if let Err(err) = result {
        warn!(%err, attribute = attribute.0, "DwmSetWindowAttribute failed");
    }
}

fn window_monitor(hwnd: HWND) -> Option<MONITORINFO> {
    // SAFETY: `hwnd` is valid, and the flag makes this always return a monitor.
    monitor_info(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })
}

fn monitor_info(monitor: windows::Win32::Graphics::Gdi::HMONITOR) -> Option<MONITORINFO> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info.cbSize` is set. A stale monitor is reported as a failure.
    if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        Some(info)
    } else {
        error!("GetMonitorInfoW failed");
        None
    }
}

fn window_dpi(hwnd: HWND) -> u32 {
    // SAFETY: returns 0 for an invalid window.
    match unsafe { GetDpiForWindow(hwnd) } {
        0 => USER_DEFAULT_SCREEN_DPI,
        dpi => dpi,
    }
}

fn scale(dip: i32, dpi: u32) -> i32 {
    let base = USER_DEFAULT_SCREEN_DPI as i32;
    (dip * dpi as i32 + base / 2) / base
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs in a window station of its own, whose clipboard isn't the user's.
    #[test]
    fn clipboard_text_round_trip() {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn CreateWindowStationW(
                name: *const u16,
                flags: u32,
                access: u32,
                security: *const c_void,
            ) -> *mut c_void;
            fn GetProcessWindowStation() -> *mut c_void;
            fn SetProcessWindowStation(station: *mut c_void) -> i32;
            fn CreateDesktopW(
                name: *const u16,
                device: *const u16,
                mode: *const c_void,
                flags: u32,
                access: u32,
                security: *const c_void,
            ) -> *mut c_void;
            fn SetThreadDesktop(desktop: *mut c_void) -> i32;
        }
        const GENERIC_ALL: u32 = 0x1000_0000;
        let link = "https://www.youtube.com/watch?v=dQw4w9WgXcQ&n=ü";
        // SAFETY: all pointers are null or NUL-terminated strings, and the window is used and
        // destroyed on this thread. The process gets its window station back.
        let copied = unsafe {
            let original = GetProcessWindowStation();
            let station = CreateWindowStationW(std::ptr::null(), 0, GENERIC_ALL, std::ptr::null());
            assert!(!station.is_null());
            assert_ne!(SetProcessWindowStation(station), 0);
            let desktop = CreateDesktopW(
                w!("LaternaTest").0,
                std::ptr::null(),
                std::ptr::null(),
                0,
                GENERIC_ALL,
                std::ptr::null(),
            );
            let entered = !desktop.is_null() && SetThreadDesktop(desktop) != 0;
            let window = entered.then(|| {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    w!(""),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    None,
                    None,
                )
            });
            let copied = window.and_then(|window| window.ok()).map(|window| {
                let copied = set_clipboard_text(window, link);
                let read = clipboard(window);
                let _ = DestroyWindow(window);
                (copied, read)
            });
            SetProcessWindowStation(original);
            copied
        };
        assert!(
            matches!(&copied, Some((true, Some(Clipboard::Text(text)))) if text == link),
            "{copied:?}"
        );
    }

    const WINDOW: RECT = RECT {
        left: -100,
        top: 50,
        right: 900,
        bottom: 650,
    };

    fn zone(x: i32, y: i32, border: i32) -> u32 {
        zone_at(WINDOW, POINT { x, y }, border)
    }

    #[test]
    fn edges_and_corners_resize() {
        assert_eq!(zone(-100, 50, 8), HTTOPLEFT);
        assert_eq!(zone(899, 50, 8), HTTOPRIGHT);
        assert_eq!(zone(-100, 649, 8), HTBOTTOMLEFT);
        assert_eq!(zone(899, 649, 8), HTBOTTOMRIGHT);
        assert_eq!(zone(-93, 300, 8), HTLEFT);
        assert_eq!(zone(892, 300, 8), HTRIGHT);
        assert_eq!(zone(400, 57, 8), HTTOP);
        assert_eq!(zone(400, 642, 8), HTBOTTOM);
    }

    #[test]
    fn everything_inside_the_borders_drags() {
        assert_eq!(zone(400, 58, 8), HTCAPTION);
        assert_eq!(zone(400, 350, 8), HTCAPTION);
        assert_eq!(zone(891, 641, 8), HTCAPTION);
    }

    #[test]
    fn without_a_border_nothing_resizes() {
        assert_eq!(zone(-100, 50, 0), HTCAPTION);
        assert_eq!(zone(899, 649, 0), HTCAPTION);
    }

    fn lock(edge: u32, aspect: f64) -> (i32, i32, i32, i32) {
        // 1000x600, sized within 100x50 to 2000x1000.
        let rect = lock_aspect(WINDOW, edge, aspect, (100, 50), (2000, 1000));
        (rect.left, rect.top, rect.right, rect.bottom)
    }

    #[test]
    fn resizing_keeps_the_aspect_and_the_opposite_sides() {
        assert_eq!(lock(WMSZ_RIGHT, 2.0), (-100, 50, 900, 550));
        assert_eq!(lock(WMSZ_LEFT, 2.0), (-100, 50, 900, 550));
        assert_eq!(lock(WMSZ_BOTTOM, 2.0), (-100, 50, 1100, 650));
        assert_eq!(lock(WMSZ_TOP, 2.0), (-100, 50, 1100, 650));
        assert_eq!(lock(WMSZ_BOTTOMRIGHT, 2.0), (-100, 50, 1100, 650));
        assert_eq!(lock(WMSZ_TOPLEFT, 2.0), (-300, 50, 900, 650));
        assert_eq!(lock(WMSZ_TOPRIGHT, 1.0), (-100, -350, 900, 650));
        assert_eq!(lock(WMSZ_BOTTOMLEFT, 1.0), (-100, 50, 900, 1050));
    }

    #[test]
    fn pip_sits_in_the_corner_with_its_longer_side_fixed() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let wide = pip_rect(work, 16.0 / 9.0, 480, 16);
        assert_eq!(
            (wide.left, wide.top, wide.right, wide.bottom),
            (1424, 754, 1904, 1024)
        );
        let tall = pip_rect(work, 0.5, 480, 16);
        assert_eq!(
            (tall.left, tall.top, tall.right, tall.bottom),
            (1664, 544, 1904, 1024)
        );
    }

    #[test]
    fn size_limits_keep_the_aspect() {
        // Full width would need a height of 2000.
        assert_eq!(lock(WMSZ_RIGHT, 0.5), (-100, 50, 400, 1050));
        let tiny = RECT {
            left: 0,
            top: 0,
            right: 20,
            bottom: 10,
        };
        let rect = lock_aspect(tiny, WMSZ_RIGHT, 4.0, (100, 50), (2000, 1000));
        assert_eq!((rect.right, rect.bottom), (200, 50));
    }

    #[test]
    fn overlay_covers_the_client_area() {
        let origin = POINT { x: -100, y: 50 };
        let bounds = |width, height| {
            client_rect(origin, width, height)
                .map(|rect| (rect.left, rect.top, rect.right, rect.bottom))
        };
        assert_eq!(bounds(1000, 600), Some((-100, 50, 900, 650)));
        assert_eq!(bounds(0, 600), None);
        assert_eq!(bounds(1000, 0), None);
    }

    #[test]
    fn packed_points_keep_their_sign() {
        let packed = pack_point(POINT { x: -5, y: -300 }).0;
        assert_eq!((packed as i16, (packed >> 16) as i16), (-5, -300));
        let packed = pack_point(POINT { x: 1900, y: 7 }).0;
        assert_eq!((packed as i16, (packed >> 16) as i16), (1900, 7));
    }

    #[test]
    fn dips_scale_with_rounding() {
        assert_eq!(scale(32, 96), 32);
        assert_eq!(scale(32, 120), 40);
        assert_eq!(scale(1280, 144), 1920);
    }
}

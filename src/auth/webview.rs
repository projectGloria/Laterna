//! Native Windows WebView2 login popup for YouTube, Twitch, and Kick.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::rc::Rc;
use std::thread;

use tracing::{debug, error, info, warn};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COOKIE_SAME_SITE_KIND, CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2,
    ICoreWebView2_2, ICoreWebView2Controller, ICoreWebView2Cookie, ICoreWebView2CookieList,
    ICoreWebView2Environment, ICoreWebView2Settings2,
};
use webview2_com::{
    CoTaskMemPWSTR, CoTaskMemRef, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, ExecuteScriptCompletedHandler,
    GetCookiesCompletedHandler, NavigationCompletedEventHandler,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    GetMessageW, GetWindowRect, KillTimer, MSG, PostQuitMessage, RegisterClassW, SW_SHOW, SetTimer,
    ShowWindow, TranslateMessage, WM_CLOSE, WM_DESTROY, WM_SIZE, WM_TIMER, WNDCLASSW,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows::core::{HSTRING, PCWSTR, w};
use windows_core::{BOOL as WvBool, Interface as WvInterface, PWSTR as WvPwstr};

use super::cookies::StoredCookie;
use super::{AuthEvent, Platform, StoredAccount, global, now_unix_secs, webview_profile_dir};
use crate::core::mailbox::Outbox;

const AUTH_CLASS: PCWSTR = w!("LaternaAuthWebView");
const CHECK_TIMER_ID: usize = 1;
const CHECK_INTERVAL_MS: u32 = 1500;
const POPUP_WIDTH_DIP: i32 = 520;
const POPUP_HEIGHT_DIP: i32 = 740;

/// RAII guard for a COM-allocated `PWSTR` out-parameter, ensuring `CoTaskMemFree` on all paths.
struct OwnedPwstr(WvPwstr);

impl OwnedPwstr {
    fn null() -> Self {
        Self(WvPwstr::null())
    }

    fn as_mut_ptr(&mut self) -> *mut WvPwstr {
        &raw mut self.0
    }

    fn into_string(mut self) -> String {
        if self.0.is_null() {
            return String::new();
        }
        let ptr = std::mem::replace(&mut self.0, WvPwstr::null());
        webview2_com::take_pwstr(ptr)
    }
}

impl Drop for OwnedPwstr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let ptr = std::mem::replace(&mut self.0, WvPwstr::null());
            let _ = webview2_com::take_pwstr(ptr);
        }
    }
}

struct PopupState {
    platform: Platform,
    hwnd: HWND,
    outbox: Outbox<AuthEvent>,
    controller: RefCell<Option<ICoreWebView2Controller>>,
    webview: RefCell<Option<ICoreWebView2>>,
    nav_token: Cell<Option<i64>>,
    checking: Cell<bool>,
    finished: Cell<bool>,
    closed: Cell<bool>,
    kick_login_clicked: Cell<bool>,
    user_agent: RefCell<Option<String>>,
}

thread_local! {
    static POPUP_STATE: RefCell<Option<Rc<PopupState>>> = const { RefCell::new(None) };
}

/// Spawns a dedicated STA thread that opens a WebView2 sign-in window for `platform`.
pub fn launch_login(platform: Platform, parent_hwnd: Option<isize>, outbox: Outbox<AuthEvent>) {
    let outbox_err = outbox.clone();
    if let Err(err) = thread::Builder::new()
        .name(format!("auth-{}", platform.slug()))
        .spawn(move || {
            run_popup_thread(platform, parent_hwnd, outbox);
        })
    {
        error!(platform = platform.slug(), %err, "could not spawn WebView2 login thread");
        outbox_err.send(AuthEvent::Failed {
            platform,
            error: format!("could not start login window: {err}"),
        });
    }
}

fn run_popup_thread(platform: Platform, parent_hwnd: Option<isize>, outbox: Outbox<AuthEvent>) {
    // SAFETY: Standard STA COM initialization for this dedicated UI thread; paired with
    // `CoUninitialize` before the thread exits.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    if hr.is_err() {
        error!(platform = platform.slug(), ?hr, "CoInitializeEx failed");
        outbox.send(AuthEvent::Failed {
            platform,
            error: format!("COM initialization failed: {hr:?}"),
        });
        return;
    }

    if let Err(err) = run_popup_inner(platform, parent_hwnd, &outbox) {
        error!(platform = platform.slug(), %err, "WebView2 login failed");
        outbox.send(AuthEvent::Failed {
            platform,
            error: err,
        });
    }

    POPUP_STATE.with(|slot| {
        *slot.borrow_mut() = None;
    });

    // SAFETY: `CoInitializeEx` succeeded on this thread.
    unsafe { CoUninitialize() };

    if let Some(wv_dir) = webview_profile_dir(platform)
        && wv_dir.exists()
    {
        let _ = std::fs::remove_dir_all(&wv_dir);
    }
}

struct PopupHwndGuard(Option<HWND>);

impl Drop for PopupHwndGuard {
    fn drop(&mut self) {
        if let Some(hwnd) = self.0.take() {
            // SAFETY: `hwnd` was created on this thread and not yet handed to the message loop.
            unsafe {
                let _ = KillTimer(Some(hwnd), CHECK_TIMER_ID);
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

fn run_popup_inner(
    platform: Platform,
    parent_hwnd: Option<isize>,
    outbox: &Outbox<AuthEvent>,
) -> Result<(), String> {
    // SAFETY: `GetModuleHandleW(None)` returns the current executable's HINSTANCE.
    let hinstance = unsafe { GetModuleHandleW(None) }
        .map_err(|err| format!("GetModuleHandleW failed: {err}"))?;

    let wc = WNDCLASSW {
        lpfnWndProc: Some(popup_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: AUTH_CLASS,
        ..Default::default()
    };
    // SAFETY: `wc` is valid for the duration of `RegisterClassW`. Repeated registrations of
    // the same class name return 0 (ERROR_CLASS_ALREADY_EXISTS), which is safe to ignore.
    unsafe { RegisterClassW(&wc) };

    let title = HSTRING::from(format!("Laterna — Sign in to {}", platform.display_name()));
    let owner = parent_hwnd
        .filter(|&h| h != 0)
        .map(|h| HWND(h as *mut c_void));

    // Pass `None` as `hwndParent` to avoid cross-thread `AttachThreadInput` deadlocks with the
    // main UI thread; `owner` is only used to center the popup over the host window.
    // SAFETY: `AUTH_CLASS` is registered and `title` is a valid null-terminated UTF-16 string.
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            AUTH_CLASS,
            &title,
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            POPUP_WIDTH_DIP,
            POPUP_HEIGHT_DIP,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
    }
    .map_err(|err| format!("CreateWindowExW failed: {err}"))?;

    let mut hwnd_guard = PopupHwndGuard(Some(hwnd));
    center_popup(hwnd, owner);
    // SAFETY: `hwnd` is a valid window handle we just created.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        if SetTimer(Some(hwnd), CHECK_TIMER_ID, CHECK_INTERVAL_MS, None) == 0 {
            warn!(platform = platform.slug(), "SetTimer failed for WebView2 popup");
        }
    }

    let state = Rc::new(PopupState {
        platform,
        hwnd,
        outbox: outbox.clone(),
        controller: RefCell::new(None),
        webview: RefCell::new(None),
        nav_token: Cell::new(None),
        checking: Cell::new(false),
        finished: Cell::new(false),
        closed: Cell::new(false),
        kick_login_clicked: Cell::new(false),
        user_agent: RefCell::new(None),
    });

    POPUP_STATE.with(|slot| {
        *slot.borrow_mut() = Some(Rc::clone(&state));
    });

    init_webview2(Rc::clone(&state))?;
    hwnd_guard.0 = None;

    let mut msg = MSG::default();
    loop {
        // SAFETY: Standard Win32 message loop for the popup window on this thread.
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) }.0;
        if ret <= 0 {
            if ret == -1 {
                error!(
                    platform = platform.slug(),
                    err = %windows::core::Error::from_thread(),
                    "GetMessageW failed in WebView2 popup"
                );
            }
            break;
        }
        // SAFETY: `msg` was populated by a successful `GetMessageW` call.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if !state.finished.get() {
        outbox.send(AuthEvent::Cancelled { platform });
    }

    Ok(())
}

fn center_popup(hwnd: HWND, owner: Option<HWND>) {
    // SAFETY: `GetDpiForWindow` returns the DPI for `hwnd` (96 if unavailable).
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
    let w = (POPUP_WIDTH_DIP * dpi) / 96;
    let h = (POPUP_HEIGHT_DIP * dpi) / 96;

    let mut target_rect = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    if let Some(parent) = owner {
        let mut r = RECT::default();
        // SAFETY: `parent` is a valid HWND or `GetWindowRect` fails harmlessly.
        if unsafe { GetWindowRect(parent, &mut r) }.is_ok() {
            target_rect = r;
        }
    } else {
        // SAFETY: `MonitorFromWindow` with `MONITOR_DEFAULTTONEAREST` always returns a monitor.
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `mi.cbSize` is initialized to `size_of::<MONITORINFO>()`.
        if unsafe { GetMonitorInfoW(monitor, &mut mi) }.as_bool() {
            target_rect = mi.rcWork;
        }
    }

    let x = target_rect.left + ((target_rect.right - target_rect.left - w) / 2);
    let y = target_rect.top + ((target_rect.bottom - target_rect.top - h) / 2);
    // SAFETY: `hwnd` is a valid window handle.
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            None,
            x,
            y,
            w,
            h,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
        );
    }
}

fn init_webview2(state: Rc<PopupState>) -> Result<(), String> {
    let profile_dir =
        webview_profile_dir(state.platform).ok_or_else(|| "LOCALAPPDATA is not set".to_owned())?;
    std::fs::create_dir_all(&profile_dir)
        .map_err(|err| format!("could not create WebView2 profile dir: {err}"))?;
    let user_data_str = profile_dir.to_string_lossy();
    let user_data = CoTaskMemPWSTR::from(user_data_str.as_ref());
    let user_data_ref = CoTaskMemRef::from(&user_data);

    let state_for_env = Rc::clone(&state);
    let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |res, env: Option<ICoreWebView2Environment>| {
            if let Err(err) = res {
                let msg = format!(
                    "WebView2 runtime unavailable ({err}). Install Microsoft Edge WebView2 Runtime."
                );
                error!(platform = state_for_env.platform.slug(), %msg);
                if !state_for_env.finished.replace(true) {
                    state_for_env.outbox.send(AuthEvent::Failed {
                        platform: state_for_env.platform,
                        error: msg,
                    });
                }
                // SAFETY: `state_for_env.hwnd` is valid on this UI thread.
                unsafe {
                    let _ = DestroyWindow(state_for_env.hwnd);
                }
                return Ok(());
            }
            if state_for_env.closed.get() {
                return Ok(());
            }
            let Some(env) = env else {
                if !state_for_env.finished.replace(true) {
                    state_for_env.outbox.send(AuthEvent::Failed {
                        platform: state_for_env.platform,
                        error: "WebView2 environment was null".to_owned(),
                    });
                }
                // SAFETY: `state_for_env.hwnd` is valid on this UI thread.
                unsafe {
                    let _ = DestroyWindow(state_for_env.hwnd);
                }
                return Ok(());
            };
            let state_for_ctrl = Rc::clone(&state_for_env);
            let hwnd_ptr = state_for_env.hwnd.0;
            let ctrl_handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                move |res, controller: Option<ICoreWebView2Controller>| {
                    if state_for_ctrl.closed.get() {
                        if let Some(ctrl) = controller {
                            // SAFETY: Closing orphaned controller after popup window closed.
                            let _ = unsafe { ctrl.Close() };
                        }
                        return Ok(());
                    }
                    if let Err(err) = res {
                        let msg = format!("WebView2 controller failed: {err}");
                        error!(platform = state_for_ctrl.platform.slug(), %msg);
                        if !state_for_ctrl.finished.replace(true) {
                            state_for_ctrl.outbox.send(AuthEvent::Failed {
                                platform: state_for_ctrl.platform,
                                error: msg,
                            });
                        }
                        // SAFETY: `state_for_ctrl.hwnd` is valid on this UI thread.
                        unsafe {
                            let _ = DestroyWindow(state_for_ctrl.hwnd);
                        }
                        return Ok(());
                    }
                    let Some(controller) = controller else {
                        if !state_for_ctrl.finished.replace(true) {
                            state_for_ctrl.outbox.send(AuthEvent::Failed {
                                platform: state_for_ctrl.platform,
                                error: "WebView2 controller was null".to_owned(),
                            });
                        }
                        // SAFETY: `state_for_ctrl.hwnd` is valid on this UI thread.
                        unsafe {
                            let _ = DestroyWindow(state_for_ctrl.hwnd);
                        }
                        return Ok(());
                    };
                    on_controller_created(Rc::clone(&state_for_ctrl), controller);
                    Ok(())
                },
            ));
            // SAFETY: `hwnd_ptr` is the valid HWND created on this STA thread, and `webview2-com`'s
            // `HWND` is `#[repr(transparent)]` over `*mut c_void`.
            #[allow(clippy::missing_transmute_annotations)]
            if let Err(err) = unsafe {
                env.CreateCoreWebView2Controller(std::mem::transmute(hwnd_ptr), &ctrl_handler)
            } {
                let msg = format!("CreateCoreWebView2Controller failed: {err}");
                error!(platform = state_for_env.platform.slug(), %msg);
                if !state_for_env.finished.replace(true) {
                    state_for_env.outbox.send(AuthEvent::Failed {
                        platform: state_for_env.platform,
                        error: msg,
                    });
                }
                // SAFETY: `state_for_env.hwnd` is valid on this UI thread.
                unsafe {
                    let _ = DestroyWindow(state_for_env.hwnd);
                }
            }
            Ok(())
        },
    ));

    let empty_browser_dir = CoTaskMemPWSTR::from("");
    let empty_ref = CoTaskMemRef::from(&empty_browser_dir);

    // SAFETY: `empty_ref` and `user_data_ref` are valid PCWSTRs for this call, and `env_handler`
    // is a valid COM callback.
    unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            *empty_ref.as_pcwstr(),
            *user_data_ref.as_pcwstr(),
            None,
            &env_handler,
        )
    }
    .map_err(|err| {
        format!(
            "WebView2 failed to start ({err}). Ensure Microsoft Edge WebView2 Runtime is installed."
        )
    })?;

    Ok(())
}

fn on_controller_created(state: Rc<PopupState>, controller: ICoreWebView2Controller) {
    if state.closed.get() {
        // SAFETY: Closing controller because window was destroyed before callback ran.
        let _ = unsafe { controller.Close() };
        return;
    }
    resize_controller(&controller, state.hwnd);
    // SAFETY: `controller` is a valid ICoreWebView2Controller on this STA thread.
    let webview = match unsafe { controller.CoreWebView2() } {
        Ok(wv) => wv,
        Err(err) => {
            let msg = format!("CoreWebView2 failed: {err}");
            error!(platform = state.platform.slug(), %msg);
            if !state.finished.replace(true) {
                state.outbox.send(AuthEvent::Failed {
                    platform: state.platform,
                    error: msg,
                });
            }
            // SAFETY: Closing controller and destroying popup window on STA thread.
            unsafe {
                let _ = controller.Close();
                let _ = DestroyWindow(state.hwnd);
            }
            return;
        }
    };

    // SAFETY: `webview` is a valid ICoreWebView2 on this STA thread.
    if let Ok(settings) = unsafe { webview.Settings() } {
        // SAFETY: Setting standard WebView2 settings on the STA thread.
        unsafe {
            let _ = settings.SetIsScriptEnabled(true);
            let _ = settings.SetAreDefaultContextMenusEnabled(true);
            let _ = settings.SetAreDevToolsEnabled(false);
            let _ = settings.SetIsWebMessageEnabled(false);
        }
        if let Ok(settings2) = settings.cast::<ICoreWebView2Settings2>() {
            let mut ua = OwnedPwstr::null();
            // SAFETY: `UserAgent` writes a CoTaskMemAlloc PWSTR.
            if unsafe { settings2.UserAgent(ua.as_mut_ptr()) }.is_ok() {
                let text = ua.into_string();
                if !text.is_empty() {
                    *state.user_agent.borrow_mut() = Some(text);
                }
            }
        }
    }

    let state_for_nav = Rc::clone(&state);
    let mut token = 0i64;
    let nav_handler = NavigationCompletedEventHandler::create(Box::new(move |_, _| {
        if !state_for_nav.closed.get() {
            maybe_open_kick_login_modal(&state_for_nav);
            trigger_cookie_check(Rc::clone(&state_for_nav));
        }
        Ok(())
    }));
    // SAFETY: `webview` is valid on this STA thread.
    if unsafe { webview.add_NavigationCompleted(&nav_handler, &mut token) }.is_ok() {
        state.nav_token.set(Some(token));
    }

    let url = CoTaskMemPWSTR::from(state.platform.login_url());
    let url_ref = CoTaskMemRef::from(&url);
    // SAFETY: `url_ref` is a valid PCWSTR and `webview` is initialized.
    let _ = unsafe { webview.Navigate(*url_ref.as_pcwstr()) };

    *state.controller.borrow_mut() = Some(controller);
    *state.webview.borrow_mut() = Some(webview);
}

fn maybe_open_kick_login_modal(state: &Rc<PopupState>) {
    if state.platform != Platform::Kick || state.finished.get() || state.kick_login_clicked.get() {
        return;
    }
    let Some(webview) = state.webview.borrow().clone() else {
        return;
    };
    state.kick_login_clicked.set(true);
    let script = CoTaskMemPWSTR::from(
        "(function(){try{var tries=0,iconClicked=false,loginClicked=false;var t=setInterval(function(){tries++;if(document.querySelector('input[type=\"password\"],input[name=\"emailOrUsername\"],input[name=\"email\"]')){clearInterval(t);return;}var b=document.querySelector('button[data-testid=\"login\"],[data-testid=\"login-button\"]')||Array.from(document.querySelectorAll('button,a,[role=\"menuitem\"]')).find(function(el){var s=(el.textContent||'').trim().toLowerCase();return s==='log in'||s==='sign in'||s==='giriş yap'||s==='oturum aç';});if(b&&!loginClicked){loginClicked=true;b.click();return;}if(!iconClicked){var btns=Array.from(document.querySelectorAll('nav button,header button')).filter(function(el){var r=el.getBoundingClientRect();return r.width>0&&r.height>0&&r.top<90&&r.right>window.innerWidth-80;});if(btns.length){btns.sort(function(a,b){return b.getBoundingClientRect().right-a.getBoundingClientRect().right;});iconClicked=true;btns[0].click();return;}}if(tries>32){clearInterval(t);}},250);}catch(e){}})()",
    );
    let script_ref = CoTaskMemRef::from(&script);
    let handler = ExecuteScriptCompletedHandler::create(Box::new(move |_, _| Ok(())));
    // SAFETY: `webview`, `script_ref`, and `handler` are valid on this STA thread.
    let _ = unsafe { webview.ExecuteScript(*script_ref.as_pcwstr(), &handler) };
}

fn resize_controller(controller: &ICoreWebView2Controller, hwnd: HWND) {
    let mut rc = RECT::default();
    // SAFETY: `hwnd` is valid; `GetClientRect` populates `rc`.
    if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok() {
        // SAFETY: `windows::Win32::Foundation::RECT` and `webview2-com`'s `RECT` are both
        // `#[repr(C)]` with identical `{ left, top, right, bottom: i32 }` layout.
        #[allow(clippy::missing_transmute_annotations)]
        let _ = unsafe { controller.SetBounds(std::mem::transmute(rc)) };
    }
}

fn trigger_cookie_check(state: Rc<PopupState>) {
    if state.closed.get() || state.finished.get() || state.checking.get() {
        return;
    }
    let Some(webview) = state.webview.borrow().clone() else {
        return;
    };
    let Ok(webview2) = webview.cast::<ICoreWebView2_2>() else {
        return;
    };
    // SAFETY: `webview2` is a valid ICoreWebView2_2 on this STA thread.
    let Ok(cookie_mgr) = (unsafe { webview2.CookieManager() }) else {
        return;
    };

    let current_url = {
        let mut raw = OwnedPwstr::null();
        // SAFETY: `Source` writes a CoTaskMemAlloc PWSTR.
        if unsafe { webview.Source(raw.as_mut_ptr()) }.is_ok() {
            raw.into_string()
        } else {
            String::new()
        }
    };

    let urls = state.platform.cookie_query_urls();
    state.checking.set(true);

    type CookieMap = Rc<RefCell<HashMap<(String, String, String), StoredCookie>>>;
    let collected: CookieMap = Rc::new(RefCell::new(HashMap::new()));
    let remaining = Rc::new(Cell::new(urls.len()));

    for &query_url in urls {
        let collected = Rc::clone(&collected);
        let remaining = Rc::clone(&remaining);
        let remaining_cb = Rc::clone(&remaining);
        let state_cb = Rc::clone(&state);
        let url_snapshot = current_url.clone();
        let webview_cb = webview.clone();

        let handler = GetCookiesCompletedHandler::create(Box::new(
            move |res, list: Option<ICoreWebView2CookieList>| {
                if res.is_ok()
                    && let Some(list) = list
                {
                    collect_cookie_list(&list, &mut collected.borrow_mut());
                }
                let left = remaining_cb.get().saturating_sub(1);
                remaining_cb.set(left);
                if left == 0 {
                    let cookies: Vec<StoredCookie> = collected.borrow().values().cloned().collect();
                    evaluate_login(state_cb, webview_cb, &url_snapshot, cookies);
                }
                Ok(())
            },
        ));

        let q = CoTaskMemPWSTR::from(query_url);
        let q_ref = CoTaskMemRef::from(&q);
        // SAFETY: `cookie_mgr`, `q_ref`, and `handler` are valid on this STA thread.
        if unsafe { cookie_mgr.GetCookies(*q_ref.as_pcwstr(), &handler) }.is_err() {
            let left = remaining.get().saturating_sub(1);
            remaining.set(left);
            if left == 0 {
                state.checking.set(false);
            }
        }
    }
}

fn collect_cookie_list(
    list: &ICoreWebView2CookieList,
    out: &mut HashMap<(String, String, String), StoredCookie>,
) {
    let mut count = 0u32;
    // SAFETY: `list` is a valid ICoreWebView2CookieList.
    if unsafe { list.Count(&mut count) }.is_err() {
        return;
    }
    for idx in 0..count {
        // SAFETY: `idx < count` and `list` is a valid ICoreWebView2CookieList.
        let Ok(cookie) = (unsafe { list.GetValueAtIndex(idx) }) else {
            continue;
        };
        if let Some(stored) = read_cookie(&cookie) {
            let key = (
                stored.domain.clone(),
                stored.path.clone(),
                stored.name.clone(),
            );
            out.insert(key, stored);
        }
    }
}

fn read_cookie(cookie: &ICoreWebView2Cookie) -> Option<StoredCookie> {
    let mut name_ptr = OwnedPwstr::null();
    let mut val_ptr = OwnedPwstr::null();
    let mut dom_ptr = OwnedPwstr::null();
    let mut path_ptr = OwnedPwstr::null();
    let mut expires = 0.0f64;
    let mut is_secure = WvBool::from(false);
    let mut _same_site = COREWEBVIEW2_COOKIE_SAME_SITE_KIND::default();

    // SAFETY: All out-params are null-initialized stack variables wrapped in `OwnedPwstr` so
    // any COM-allocated string is freed even on early `?` returns.
    unsafe {
        cookie.Name(name_ptr.as_mut_ptr()).ok()?;
        cookie.Value(val_ptr.as_mut_ptr()).ok()?;
        cookie.Domain(dom_ptr.as_mut_ptr()).ok()?;
        cookie.Path(path_ptr.as_mut_ptr()).ok()?;
        let _ = cookie.Expires(&mut expires);
        let _ = cookie.IsSecure(&mut is_secure);
        let _ = cookie.SameSite(&mut _same_site);
    }

    let name = name_ptr.into_string();
    let value = val_ptr.into_string();
    let domain = dom_ptr.into_string();
    let path = path_ptr.into_string();
    if name.is_empty() || domain.is_empty() {
        return None;
    }
    let include_subdomains = domain.starts_with('.');
    let expires_i64 = if expires.is_finite() && expires > 0.0 {
        expires as i64
    } else {
        0
    };

    Some(StoredCookie {
        domain,
        include_subdomains,
        path,
        secure: is_secure.as_bool(),
        expires: expires_i64,
        name,
        value,
    })
}

fn evaluate_login(
    state: Rc<PopupState>,
    webview: ICoreWebView2,
    current_url: &str,
    cookies: Vec<StoredCookie>,
) {
    if state.closed.get() || state.finished.get() {
        state.checking.set(false);
        return;
    }

    let cookie_names: Vec<&str> = cookies.iter().map(|c| c.name.as_str()).collect();
    debug!(
        platform = state.platform.slug(),
        url = current_url,
        ?cookie_names,
        "evaluating WebView2 login state"
    );

    match state.platform {
        Platform::Twitch => {
            let on_twitch = url::Url::parse(current_url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
                .is_some_and(|h| h == "twitch.tv" || h.ends_with(".twitch.tv"));
            let auth_token = cookie_val(&cookies, "auth-token");
            let login = cookie_val(&cookies, "login")
                .or_else(|| cookie_val(&cookies, "name"))
                .map(str::to_owned)
                .or_else(|| cookie_val(&cookies, "twilight-user").and_then(parse_twilight_login));
            let off_login_page = on_twitch && !current_url.contains("/login");
            if auth_token.is_some_and(|v| !v.is_empty()) && (login.is_some() || off_login_page) {
                finish_login(
                    state,
                    cookies,
                    login.or_else(|| Some("Twitch Account".to_owned())),
                    None,
                );
                return;
            }
            state.checking.set(false);
        }
        Platform::YouTube => {
            let on_youtube = url::Url::parse(current_url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
                .is_some_and(|h| h == "www.youtube.com" || h == "youtube.com");
            let has_sid = cookie_val(&cookies, "SID").is_some_and(|v| !v.is_empty());
            let has_sapisid = cookie_val(&cookies, "SAPISID")
                .or_else(|| cookie_val(&cookies, "__Secure-3PAPISID"))
                .is_some_and(|v| !v.is_empty());

            if on_youtube && has_sid && has_sapisid {
                let script = CoTaskMemPWSTR::from(
                    "(function(){try{var u=(window.ytcfg&&ytcfg.get)?ytcfg.get('USER_DISPLAY_NAME'):null;var img=document.querySelector('#avatar-btn img');var a=img&&img.src?img.src:null;return JSON.stringify({u:u||null,a:a});}catch(e){return null;}})()",
                );
                let script_ref = CoTaskMemRef::from(&script);
                let state_cb = Rc::clone(&state);
                let handler =
                    ExecuteScriptCompletedHandler::create(Box::new(move |_, json_res| {
                        if state_cb.closed.get() {
                            return Ok(());
                        }
                        let (u, a) = parse_js_profile_result(&json_res);
                        finish_login(
                            state_cb,
                            cookies,
                            u.or_else(|| Some("YouTube Account".to_owned())),
                            a,
                        );
                        Ok(())
                    }));
                // SAFETY: `webview`, `script_ref`, and `handler` are valid on this STA thread.
                if unsafe { webview.ExecuteScript(*script_ref.as_pcwstr(), &handler) }.is_err() {
                    state.checking.set(false);
                }
                return;
            }
            state.checking.set(false);
        }
        Platform::Kick => {
            let has_session_token =
                cookie_val(&cookies, "session_token").is_some_and(|v| !v.is_empty());
            let has_kick_session =
                cookie_val(&cookies, "kick_session").is_some_and(|v| !v.is_empty());
            let on_kick = url::Url::parse(current_url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
                .is_some_and(|h| h == "kick.com" || h == "www.kick.com");

            if on_kick && has_session_token {
                // Do not inject the HttpOnly `session_token` into page JS; `auth::fetch_platform_profile`
                // fetches the Kick username and avatar directly from Rust.
                finish_login(state, cookies, Some("Kick Account".to_owned()), None);
                return;
            }
            if on_kick && has_kick_session {
                let script = CoTaskMemPWSTR::from(
                    "(function(){try{var x=new XMLHttpRequest();x.open('GET','/api/v1/user',false);x.withCredentials=true;x.setRequestHeader('Accept','application/json');x.send(null);if(x.status===200){var d=JSON.parse(x.responseText);var u=(d&&(d.username||(d.data&&d.data.username)))||null;var a=(d&&(d.profilepic||d.profile_pic||(d.data&&(d.data.profilepic||d.data.profile_pic))))||null;return JSON.stringify({u:u,a:a});}return null;}catch(e){return null;}})()",
                );
                let script_ref = CoTaskMemRef::from(&script);
                let state_cb = Rc::clone(&state);
                let cookies_cb = cookies.clone();
                let handler =
                    ExecuteScriptCompletedHandler::create(Box::new(move |_, json_res| {
                        if state_cb.closed.get() {
                            return Ok(());
                        }
                        let (u, a) = parse_js_profile_result(&json_res);
                        if let Some(username) = u {
                            finish_login(state_cb, cookies_cb, Some(username), a);
                        } else {
                            state_cb.checking.set(false);
                        }
                        Ok(())
                    }));
                // SAFETY: `webview`, `script_ref`, and `handler` are valid on this STA thread.
                if unsafe { webview.ExecuteScript(*script_ref.as_pcwstr(), &handler) }.is_err() {
                    state.checking.set(false);
                }
                return;
            }
            state.checking.set(false);
        }
    }
}

fn finish_login(
    state: Rc<PopupState>,
    cookies: Vec<StoredCookie>,
    username: Option<String>,
    avatar_url: Option<String>,
) {
    state.checking.set(false);
    if state.finished.replace(true) {
        return;
    }
    let platform = state.platform;
    let account = StoredAccount {
        platform,
        username: username.clone(),
        avatar_url,
        cookies,
        user_agent: state.user_agent.borrow().clone(),
        updated_at: now_unix_secs(),
    };
    match global().save_account(account) {
        Ok(()) => {
            info!(
                platform = platform.slug(),
                user = username.as_deref().unwrap_or(""),
                "WebView2 sign-in complete"
            );
            state
                .outbox
                .send(AuthEvent::SignedIn { platform, username });
        }
        Err(err) => {
            warn!(platform = platform.slug(), %err, "failed to save account");
            state.outbox.send(AuthEvent::Failed {
                platform,
                error: err,
            });
        }
    }
    // SAFETY: `state.hwnd` is valid on this UI thread.
    unsafe {
        let _ = DestroyWindow(state.hwnd);
    }
}

fn cookie_val<'a>(cookies: &'a [StoredCookie], name: &str) -> Option<&'a str> {
    cookies
        .iter()
        .find(|c| c.name == name)
        .map(|c| c.value.as_str())
}

fn parse_twilight_login(raw: &str) -> Option<String> {
    let decoded = crate::stream::http::urldecode(raw);
    let val: serde_json::Value = serde_json::from_str(&decoded).ok()?;
    val.get("login")
        .or_else(|| val.get("displayName"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_js_profile_result(raw: &str) -> (Option<String>, Option<String>) {
    let Ok(outer) = serde_json::from_str::<serde_json::Value>(raw) else {
        return (None, None);
    };
    let inner = match outer.as_str() {
        Some(s) => serde_json::from_str::<serde_json::Value>(s).ok(),
        None => Some(outer),
    };
    let Some(obj) = inner else {
        return (None, None);
    };
    let u = obj
        .get("u")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let a = obj
        .get("a")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (u, a)
}

unsafe extern "system" fn popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        popup_wnd_proc_inner(hwnd, msg, wparam, lparam)
    }));
    match result {
        Ok(lresult) => lresult,
        Err(_) => {
            error!("panic caught in WebView2 popup_wnd_proc");
            LRESULT(0)
        }
    }
}

fn popup_wnd_proc_inner(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_SIZE => {
            // Clone the COM pointer out of `POPUP_STATE`/`RefCell` before calling `SetBounds` so
            // any re-entrant Win32 message cannot panic on a borrowed `RefCell`.
            let ctrl = POPUP_STATE.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .and_then(|state| state.controller.borrow().clone())
            });
            if let Some(ctrl) = ctrl {
                resize_controller(&ctrl, hwnd);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == CHECK_TIMER_ID {
                let maybe_state = POPUP_STATE.with(|slot| slot.borrow().clone());
                if let Some(state) = maybe_state {
                    debug!(platform = state.platform.slug(), "polling WebView2 cookies");
                    trigger_cookie_check(state);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: `hwnd` is the popup window receiving `WM_CLOSE`.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: `hwnd` is being destroyed on its owning thread.
            unsafe {
                let _ = KillTimer(Some(hwnd), CHECK_TIMER_ID);
            }
            let state = POPUP_STATE.with(|slot| slot.borrow().clone());
            if let Some(state) = state {
                state.closed.set(true);
                let webview = state.webview.borrow_mut().take();
                if let Some(wv) = webview
                    && let Some(token) = state.nav_token.take()
                {
                    // SAFETY: Unregistering NavigationCompleted breaks the `Rc<PopupState>` cycle.
                    let _ = unsafe { wv.remove_NavigationCompleted(token) };
                }
                if let Some(ctrl) = state.controller.borrow_mut().take() {
                    // SAFETY: Closing the WebView2 controller on its owning STA thread.
                    let _ = unsafe { ctrl.Close() };
                }
            }
            // SAFETY: Ends the popup thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: Standard default window procedure forwarding.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

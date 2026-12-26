//! The Win32 side of the overlay window, which winit creates and owns.

use std::panic::{AssertUnwindSafe, catch_unwind};

use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE};
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows::Win32::UI::Shell::{
    DefSubclassProc, DragAcceptFiles, DragFinish, HDROP, RemoveWindowSubclass, SetWindowSubclass,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::win32;

const SUBCLASS_ID: usize = 1;

/// Turns winit's window into the host's overlay and puts it in place.
pub fn attach(host: HWND, overlay: HWND) {
    // SAFETY: both windows belong to this thread, and `subclass_proc` is a static function that
    // only uses the host's handle. A stale one would be reported as an error.
    unsafe {
        if !SetWindowSubclass(overlay, Some(subclass_proc), SUBCLASS_ID, host.0 as usize).as_bool()
        {
            error!("SetWindowSubclass failed, the overlay won't work properly");
        }
        // The subclass adds our styles, here and whenever winit writes its own.
        let style = GetWindowLongPtrW(overlay, GWL_EXSTYLE);
        SetWindowLongPtrW(overlay, GWL_EXSTYLE, style);
        if let Err(err) = SetWindowPos(
            overlay,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        ) {
            error!(%err, "SetWindowPos failed");
        }
        DragAcceptFiles(overlay, true);
    }
    win32::set_dwm_attribute(overlay, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE);
    win32::set_overlay(host, Some(overlay));

    // SAFETY: `overlay` is valid.
    let (style, owner) = unsafe {
        (
            GetWindowLongPtrW(overlay, GWL_EXSTYLE) as u32,
            GetWindow(overlay, GW_OWNER).unwrap_or_default(),
        )
    };
    info!(
        "overlay {:?}: owner {:?}, extended styles {style:#010x} (NOACTIVATE={} TOOLWINDOW={} \
         LAYERED={} NOREDIRECTIONBITMAP={})",
        overlay.0,
        owner.0,
        style & WS_EX_NOACTIVATE.0 != 0,
        style & WS_EX_TOOLWINDOW.0 != 0,
        style & WS_EX_LAYERED.0 != 0,
        style & WS_EX_NOREDIRECTIONBITMAP.0 != 0,
    );
}

/// Hides the overlay and releases it from its owner. winit destroys its window later, and must not
/// find that Windows already did so together with the host.
pub fn detach(host: HWND) {
    let Some(overlay) = win32::set_overlay(host, None) else {
        return;
    };
    // SAFETY: the host clears the handle when the overlay is destroyed, so it is still valid.
    unsafe {
        let _ = RemoveWindowSubclass(overlay, Some(subclass_proc), SUBCLASS_ID);
        let _ = ShowWindow(overlay, SW_HIDE);
        SetWindowLongPtrW(overlay, GWLP_HWNDPARENT, 0);
    }
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    host: usize,
) -> LRESULT {
    let host = HWND(host as *mut _);
    let handled = catch_unwind(AssertUnwindSafe(|| {
        handle_message(hwnd, message, wparam, lparam, host)
    }));
    match handled {
        Ok(Some(result)) => result,
        // SAFETY: forwards the arguments this procedure was called with.
        Ok(None) => unsafe { DefSubclassProc(hwnd, message, wparam, lparam) },
        Err(_) => {
            error!(message, "the overlay's subclass procedure panicked");
            LRESULT(0)
        }
    }
}

/// Returns `None` for messages that only winit should handle.
fn handle_message(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    host: HWND,
) -> Option<LRESULT> {
    match message {
        // winit rewrites all extended styles whenever one of its own flags changes.
        WM_STYLECHANGING if wparam.0 as i32 == GWL_EXSTYLE.0 => {
            // SAFETY: `lparam` is a STYLESTRUCT whose new style may be changed.
            if let Some(styles) = unsafe { (lparam.0 as *mut STYLESTRUCT).as_mut() } {
                styles.styleNew |= (WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW).0;
                styles.styleNew &= !WS_EX_APPWINDOW.0;
            }
            None
        }
        // Let the host handle resizing along its outer edges even though the overlay covers the
        // full client area.
        WM_NCHITTEST => {
            win32::is_resize_border(host, lparam).then_some(LRESULT(HTTRANSPARENT as isize))
        }
        WM_MOUSEACTIVATE => {
            activate_host(host);
            Some(LRESULT(MA_NOACTIVATE as isize))
        }
        WM_LBUTTONDOWN => {
            // SAFETY: no preconditions.
            let focus = unsafe { GetFocus() };
            debug!(
                "click on the overlay: host has keyboard focus: {}",
                focus == host
            );
            None
        }
        WM_DROPFILES => {
            // SAFETY: the host takes over the drop handle, unless the message can't be posted.
            unsafe {
                if let Err(err) = PostMessageW(Some(host), WM_DROPFILES, wparam, lparam) {
                    error!(%err, "could not forward the dropped files");
                    DragFinish(HDROP(wparam.0 as *mut _));
                }
            }
            Some(LRESULT(0))
        }
        WM_DPICHANGED => {
            // SAFETY: forwards the arguments this procedure was called with.
            let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
            // winit picks a size of its own here, but the host decides.
            win32::sync_overlay(host);
            Some(result)
        }
        WM_NCDESTROY => {
            win32::set_overlay(host, None);
            // SAFETY: this removes the subclass that is being called, with the same arguments.
            unsafe {
                if !RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID).as_bool() {
                    warn!("RemoveWindowSubclass failed");
                }
            }
            None
        }
        _ => None,
    }
}

/// The overlay never becomes active, so a click on it has to bring the player forward like a click
/// on any other window would.
fn activate_host(host: HWND) {
    // SAFETY: no preconditions, and a stale handle makes the call fail.
    unsafe {
        if GetForegroundWindow() != host && !SetForegroundWindow(host).as_bool() {
            debug!("SetForegroundWindow was refused");
        }
    }
}

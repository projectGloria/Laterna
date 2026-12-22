//! The icon next to the clock, for while Laterna only finishes downloads.

use std::sync::OnceLock;

use tracing::warn;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_ERROR, NIIF_NONE, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONUSERCLICK, NIN_SELECT, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const ICON_ID: u32 = 1;
const OPEN: usize = 1;
const QUIT: usize = 2;
/// Enter on the icon. The `windows` crate leaves it out.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;

/// What the user wants of the icon.
pub enum Click {
    Open,
    Quit,
}

fn data(host: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: host,
        uID: ICON_ID,
        ..Default::default()
    }
}

/// Copies as much of the text as fits, with the zero that ends it.
fn fill(target: &mut [u16], text: &str) {
    let mut length = 0;
    for ch in text.chars() {
        let mut units = [0; 2];
        let units = ch.encode_utf16(&mut units);
        if length + units.len() >= target.len() {
            break;
        }
        target[length..length + units.len()].copy_from_slice(units);
        length += units.len();
    }
    target[length..].fill(0);
}

/// Shows the icon. Clicks arrive as `message`. Returns `false` if there is no icon, and so no way
/// back to a hidden window.
pub fn add(host: HWND, message: u32, tip: &str) -> bool {
    // SAFETY: loads the icon that is embedded in the program, if it is. Shared icons are never
    // destroyed.
    let icon = unsafe {
        GetModuleHandleW(None)
            .and_then(|module| {
                LoadImageW(
                    Some(module.into()),
                    PCWSTR(std::ptr::without_provenance::<u16>(1)),
                    IMAGE_ICON,
                    GetSystemMetrics(SM_CXSMICON),
                    GetSystemMetrics(SM_CYSMICON),
                    LR_SHARED,
                )
            })
            .map(|icon| HICON(icon.0))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default()
    };
    let mut data = data(host);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = message;
    data.hIcon = icon;
    fill(&mut data.szTip, tip);
    // SAFETY: `data` is fully initialised.
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool();
    if !added {
        warn!("could not add the tray icon");
        return false;
    }
    data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    // SAFETY: as above.
    if !unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) }.as_bool() {
        // Clicks would come in another form, and not be understood.
        warn!("the tray icon's version was refused");
        remove(host);
        return false;
    }
    true
}

pub fn set_tip(host: HWND, tip: &str) {
    let mut data = data(host);
    data.uFlags = NIF_TIP | NIF_SHOWTIP;
    fill(&mut data.szTip, tip);
    // SAFETY: `data` is fully initialised.
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
}

/// Shows a Windows notification.
pub fn notify(host: HWND, title: &str, text: &str, failed: bool) {
    let mut data = data(host);
    data.uFlags = NIF_INFO;
    data.dwInfoFlags = if failed { NIIF_ERROR } else { NIIF_NONE };
    fill(&mut data.szInfoTitle, title);
    fill(&mut data.szInfo, text);
    // SAFETY: `data` is fully initialised.
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
}

pub fn remove(host: HWND) {
    // SAFETY: only the window and the ID are used.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data(host)) };
}

/// Sent to every window when the taskbar has started again, and has forgotten all icons.
pub fn taskbar_created() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    // SAFETY: the name is a static string.
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
}

/// Understands the icon's message. Shows the menu for a right click, until something is chosen.
pub fn click(host: HWND, wparam: WPARAM, lparam: LPARAM) -> Option<Click> {
    match lparam.0 as u32 & 0xffff {
        NIN_SELECT | NIN_KEYSELECT | NIN_BALLOONUSERCLICK => Some(Click::Open),
        WM_CONTEXTMENU => {
            let point = POINT {
                x: i32::from(wparam.0 as u16 as i16),
                y: i32::from((wparam.0 >> 16) as u16 as i16),
            };
            menu(host, point)
        }
        _ => None,
    }
}

fn menu(host: HWND, at: POINT) -> Option<Click> {
    // SAFETY: the menu is ours, and destroyed at the end. The strings are static.
    let chosen = unsafe {
        let menu = CreatePopupMenu().ok()?;
        let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open Laterna"));
        let _ = AppendMenuW(menu, MF_STRING, QUIT, w!("Quit and stop downloading"));
        let _ = SetMenuDefaultItem(menu, OPEN as u32, 0);
        // Otherwise the menu wouldn't close with a click elsewhere.
        let _ = SetForegroundWindow(host);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            at.x,
            at.y,
            None,
            host,
            None,
        );
        let _ = DestroyMenu(menu);
        chosen.0 as usize
    };
    match chosen {
        OPEN => Some(Click::Open),
        QUIT => Some(Click::Quit),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_only_whole_characters() {
        let mut target = [9u16; 4];
        fill(&mut target, "ab");
        assert_eq!(target, [97, 98, 0, 0]);
        fill(&mut target, "abcdef");
        assert_eq!(target, [97, 98, 99, 0]);
        // The emoji takes two, and only one is left.
        fill(&mut target, "ab😀");
        assert_eq!(target, [97, 98, 0, 0]);
    }
}

pub mod hud;
pub mod overlay;

// Slint's generated code calls `unwrap`. It stays disallowed everywhere else.
#[allow(clippy::unwrap_used)]
mod generated {
    slint::include_modules!();
}

pub use generated::{
    AccountRow, DownloadRow, HistoryItem, MenuRow, SavedChannelRow, SessionPointsItem,
    UserBadgeItem, WatchChannelRow,
};

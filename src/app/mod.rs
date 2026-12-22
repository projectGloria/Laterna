//! The parts of [`crate::App`] that each concern one area of the UI. The window event handling,
//! the player event loop and the app state itself stay in `main.rs`.

mod accounts;
pub(crate) mod downloads;
mod history;
mod input;
mod media;
mod menus;
mod options;
mod panels;
mod tray;

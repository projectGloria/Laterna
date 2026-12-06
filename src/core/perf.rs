//! Lightweight opt-in performance timing (`LATERNA_PERF=1`).

use std::sync::OnceLock;

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("LATERNA_PERF").is_some_and(|v| !v.is_empty() && v != "0")
    })
}

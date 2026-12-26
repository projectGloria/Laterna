//! Startup configuration. The installer and the executable use the same default file.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::sync::OnceLock;

use toml::{Table, Value};

use crate::core::{mpv::RepeatMode, storage::Storage};
use crate::platform::keys::KeyChord;

const DEFAULT_TEXT: &str = include_str!("../Laterna.cfg");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shortcut {
    Paste,
    CopyLink,
    Download,
    Downloads,
    History,
    Search,
    ChannelVideos,
    YouTubeChannels,
    PersonalHistory,
    Accounts,
    Options,
    PlayPause,
    Fullscreen,
    PictureInPicture,
    Screenshot,
    LeaveFullscreenOrPip,
    Quit,
    VolumeUp,
    VolumeDown,
    Mute,
    SeekBackward,
    SeekForward,
    Speed(usize),
    SubtitleLater,
    SubtitleReset,
    SubtitleEarlier,
    SeekPercent(u8),
    MenuClose,
    MenuPrevious,
    MenuNext,
    MenuConfirm,
    MenuBackspace,
}

impl Shortcut {
    /// These actions remain available while a menu has focus when invoked with modifiers.
    pub fn available_in_menu(self) -> bool {
        matches!(
            self,
            Self::Paste
                | Self::History
                | Self::Search
                | Self::ChannelVideos
                | Self::YouTubeChannels
                | Self::PersonalHistory
                | Self::Accounts
                | Self::Options
        )
    }
}

type Bindings = BTreeMap<KeyChord, Shortcut>;

pub struct Config {
    values: Table,
    keys: Bindings,
    menu_keys: Bindings,
    pub warnings: Vec<String>,
    pub seek_step: i32,
    pub volume_step: f64,
    pub subtitle_delay_step: f64,
    pub initial_speed: f64,
    pub initial_subtitle_delay: f64,
    pub repeat: RepeatMode,
    pub speeds: [f64; 3],
    /// mpv's `fast` profile: cheaper scaling, for a GPU that is busy or weak.
    pub fast_render: bool,
    pub quality_render: bool,
}

pub fn get() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(Config::load)
}

pub fn environment(name: &str) -> Option<OsString> {
    std::env::var_os(name).or_else(|| {
        match get().values.get("environment")?.as_table()?.get(name)? {
            Value::String(text) => Some(text.into()),
            Value::Boolean(value) => Some(if *value { "1" } else { "0" }.into()),
            _ => None,
        }
    })
}

/// Explicit file settings take precedence for startup; unset settings retain the user's last value.
pub fn startup_preference(storage: &Storage, key: &'static str) -> Option<String> {
    let value = get()
        .values
        .get("preferences")
        .and_then(Value::as_table)
        .and_then(|preferences| preferences.get(key));
    value
        .and_then(|value| match (key, value) {
            ("mute", Value::Boolean(value)) => Some(if *value { "yes" } else { "no" }.into()),
            (
                "enable_intro" | "auto_claim_points" | "skip_sponsors" | "block_ads",
                Value::Boolean(value),
            ) => Some(if *value { "1" } else { "0" }.into()),
            ("download_dir" | "screenshot_dir", Value::String(value)) if !value.trim().is_empty() => {
                Some(value.clone())
            }
            ("volume", value) => number(value)
                .filter(|value| (0.0..=200.0).contains(value))
                .map(|value| value.to_string()),
            ("buffer_forward_secs", Value::Integer(value)) if (5..=300).contains(value) => {
                Some(value.to_string())
            }
            ("buffer_backward_secs", Value::Integer(value)) if (0..=300).contains(value) => {
                Some(value.to_string())
            }
            ("stream_height", Value::Integer(value)) if (1..=4320).contains(value) => {
                Some(value.to_string())
            }
            ("badge_style", Value::String(value))
                if matches!(value.as_str(), "full" | "minimal") =>
            {
                Some(value.clone())
            }
            ("twitch_watch_order" | "kick_watch_order", Value::Array(items)) => {
                let channels: Option<Vec<&str>> = items.iter().map(Value::as_str).collect();
                serde_json::to_string(&channels?).ok()
            }
            _ => None,
        })
        .or_else(|| storage.preference(key))
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_float()
        .or_else(|| value.as_integer().map(|value| value as f64))
}

impl Config {
    fn load() -> Self {
        let mut warnings = Vec::new();
        let cfg_result = std::env::current_exe().and_then(|path| {
            let exe_cfg = path.with_file_name("Laterna.cfg");
            match read_or_create(&exe_cfg) {
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    if let Some(appdata) = std::env::var_os("APPDATA") {
                        let fallback = std::path::PathBuf::from(appdata)
                            .join("Laterna")
                            .join("Laterna.cfg");
                        if let Some(parent) = fallback.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        read_or_create(&fallback)
                    } else {
                        Err(err)
                    }
                }
                other => other,
            }
        });
        let values = match cfg_result {
            Ok(text) => match text.trim_start_matches('﻿').parse() {
                Ok(table) => table,
                Err(error) => {
                    warnings.push(format!("Could not parse Laterna.cfg: {error}"));
                    Table::new()
                }
            },
            Err(error) => {
                warnings.push(format!("Could not open Laterna.cfg: {error}"));
                Table::new()
            }
        };
        Self::from_values(values, warnings)
    }

    fn from_values(values: Table, mut warnings: Vec<String>) -> Self {
        let defaults = DEFAULT_TEXT.parse::<Table>().unwrap_or_default();
        let keys = configured_bindings(&defaults, &values, "keys", &mut warnings);
        let menu_keys = configured_bindings(&defaults, &values, "menu_keys", &mut warnings);
        let mut setting = |name, min, max| {
            let default = defaults
                .get("playback")
                .and_then(|v| v.get(name))
                .and_then(number)
                .unwrap_or(min);
            match values.get("playback").and_then(|v| v.get(name)) {
                Some(value) => match number(value).filter(|value| (min..=max).contains(value)) {
                    Some(value) => value,
                    None => {
                        warnings.push(format!("Invalid playback setting {name} in Laterna.cfg"));
                        default
                    }
                },
                None => default,
            }
        };
        let seek_step = setting("seek_step_seconds", 1.0, 3600.0).round() as i32;
        let volume_step = setting("volume_step", 0.1, 100.0);
        let subtitle_delay_step = setting("subtitle_delay_step_seconds", 0.01, 60.0);
        let initial_speed = setting("initial_speed", 0.25, 4.0);
        let initial_subtitle_delay = setting("initial_subtitle_delay_seconds", -60.0, 60.0);
        let speeds = ["speed_1", "speed_2", "speed_3"].map(|key| setting(key, 0.25, 4.0));
        let repeat = match values.get("playback").and_then(|v| v.get("repeat")) {
            None => RepeatMode::Off,
            Some(value) => match value.as_str() {
                Some("current") => RepeatMode::Current,
                Some("playlist") => RepeatMode::Playlist,
                Some("off") => RepeatMode::Off,
                _ => {
                    warnings.push("Invalid playback repeat setting in Laterna.cfg".into());
                    RepeatMode::Off
                }
            },
        };
        let mut switch = |name| match values.get("playback").and_then(|v| v.get(name)) {
            None => false,
            Some(Value::Boolean(value)) => *value,
            Some(_) => {
                warnings.push(format!("Invalid playback setting {name} in Laterna.cfg"));
                false
            }
        };
        let fast_render = switch("fast_render");
        let quality_render = switch("quality_render");
        if fast_render && quality_render {
            warnings.push(
                "Both fast_render and quality_render are enabled in Laterna.cfg; fast_render will take precedence"
                    .into(),
            );
        }
        validate_config_tables(&values, &mut warnings);
        Self {
            fast_render,
            quality_render,
            values,
            keys,
            menu_keys,
            warnings,
            seek_step,
            volume_step,
            subtitle_delay_step,
            initial_speed,
            initial_subtitle_delay,
            repeat,
            speeds,
        }
    }

    pub fn shortcut(&self, chord: KeyChord) -> Option<Shortcut> {
        self.keys.get(&chord).copied()
    }

    pub fn menu_shortcut(&self, chord: KeyChord) -> Option<Shortcut> {
        self.menu_keys.get(&chord).copied()
    }

    pub fn shortcut_label(&self, action: Shortcut) -> String {
        binding_label(&self.keys, action)
    }

    pub fn menu_shortcut_label(&self, action: Shortcut) -> String {
        binding_label(&self.menu_keys, action)
    }
}

fn validate_config_tables(values: &Table, warnings: &mut Vec<String>) {
    const KNOWN_SECTIONS: &[&str] = &["preferences", "playback", "environment", "keys", "menu_keys"];
    const KNOWN_PLAYBACK: &[&str] = &[
        "seek_step_seconds",
        "volume_step",
        "subtitle_delay_step_seconds",
        "initial_speed",
        "initial_subtitle_delay_seconds",
        "repeat",
        "fast_render",
        "quality_render",
        "speed_1",
        "speed_2",
        "speed_3",
    ];
    const KNOWN_PREFS: &[&str] = &[
        "volume",
        "mute",
        "buffer_forward_secs",
        "buffer_backward_secs",
        "stream_height",
        "enable_intro",
        "badge_style",
        "skip_sponsors",
        "block_ads",
        "download_dir",
        "screenshot_dir",
        "auto_claim_points",
        "twitch_watch_order",
        "kick_watch_order",
    ];
    for key in values.keys() {
        if !KNOWN_SECTIONS.contains(&key.as_str()) {
            warnings.push(format!("Unknown section [{key}] in Laterna.cfg"));
        }
    }
    if let Some(playback) = values.get("playback").and_then(Value::as_table) {
        for key in playback.keys() {
            if !KNOWN_PLAYBACK.contains(&key.as_str()) {
                warnings.push(format!("Unknown playback setting {key} in Laterna.cfg"));
            }
        }
    }
    if let Some(prefs) = values.get("preferences").and_then(Value::as_table) {
        for (key, val) in prefs {
            if !KNOWN_PREFS.contains(&key.as_str()) {
                warnings.push(format!("Unknown preference {key} in Laterna.cfg"));
                continue;
            }
            let valid = match (key.as_str(), val) {
                ("mute" | "enable_intro" | "auto_claim_points" | "skip_sponsors" | "block_ads", Value::Boolean(_)) => true,
                ("download_dir" | "screenshot_dir", Value::String(s)) => !s.trim().is_empty(),
                ("volume", v) => number(v).is_some_and(|n| (0.0..=200.0).contains(&n)),
                ("buffer_forward_secs", Value::Integer(v)) => (5..=300).contains(v),
                ("buffer_backward_secs", Value::Integer(v)) => (0..=300).contains(v),
                ("stream_height", Value::Integer(v)) => (1..=4320).contains(v),
                ("badge_style", Value::String(s)) => matches!(s.as_str(), "full" | "minimal"),
                ("twitch_watch_order" | "kick_watch_order", Value::Array(items)) => items.iter().all(|i| i.is_str()),
                _ => false,
            };
            if !valid {
                warnings.push(format!("Invalid preference {key} in Laterna.cfg"));
            }
        }
    }
}

fn binding_label(bindings: &Bindings, action: Shortcut) -> String {
    bindings
        .iter()
        .find(|(_, binding)| **binding == action)
        .map_or_else(String::new, |(chord, _)| chord.name())
}

fn read_or_create(path: &std::path::Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let tmp = path.with_extension(format!("cfg.tmp.{}", std::process::id()));
            if let Err(err) = fs::write(&tmp, DEFAULT_TEXT.as_bytes()) {
                let _ = fs::remove_file(&tmp);
                return Err(err);
            }
            match fs::rename(&tmp, path) {
                Ok(()) => Ok(DEFAULT_TEXT.to_owned()),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let _ = fs::remove_file(&tmp);
                    let existing = fs::read_to_string(path)?;
                    if existing.trim().is_empty() {
                        Ok(DEFAULT_TEXT.to_owned())
                    } else {
                        Ok(existing)
                    }
                }
                Err(error) => {
                    let _ = fs::remove_file(&tmp);
                    Err(error)
                }
            }
        }
        result => result,
    }
}

fn configured_bindings(
    defaults: &Table,
    values: &Table,
    section: &str,
    warnings: &mut Vec<String>,
) -> Bindings {
    let mut merged = defaults
        .get(section)
        .and_then(Value::as_table)
        .cloned()
        .unwrap_or_default();
    if let Some(overrides) = values.get(section) {
        if let Some(overrides) = overrides.as_table() {
            merged.extend(overrides.clone());
        } else {
            warnings.push(format!("[{section}] must be a table in Laterna.cfg"));
        }
    }
    match parse_bindings(&merged, section == "menu_keys") {
        Ok(bindings) => bindings,
        Err(error) => {
            warnings.push(format!("Using default [{section}] bindings: {error}"));
            defaults
                .get(section)
                .and_then(Value::as_table)
                .and_then(|table| parse_bindings(table, section == "menu_keys").ok())
                .unwrap_or_default()
        }
    }
}

fn parse_bindings(table: &Table, menu: bool) -> Result<Bindings, String> {
    let mut bindings = BTreeMap::new();
    for (name, value) in table {
        let action = shortcut_action(name, menu).ok_or_else(|| format!("unknown action {name}"))?;
        let keys = value
            .as_str()
            .ok_or_else(|| format!("{name} must be a string"))?;
        for key in keys.split(',').map(str::trim).filter(|key| !key.is_empty()) {
            let chord = KeyChord::parse(key)?;
            if chord.is_system_reserved() || bindings.insert(chord, action).is_some() {
                return Err(format!(
                    "{} is reserved or assigned more than once",
                    chord.name()
                ));
            }
        }
    }
    Ok(bindings)
}

fn shortcut_action(name: &str, menu: bool) -> Option<Shortcut> {
    use Shortcut::*;
    if menu {
        return Some(match name {
            "close" => MenuClose,
            "previous" => MenuPrevious,
            "next" => MenuNext,
            "confirm" => MenuConfirm,
            "backspace" => MenuBackspace,
            _ => return None,
        });
    }
    Some(match name {
        "paste" => Paste,
        "copy_link" => CopyLink,
        "download" => Download,
        "downloads" => Downloads,
        "watch_history" => History,
        "search" => Search,
        "channel_videos" => ChannelVideos,
        "youtube_channels" => YouTubeChannels,
        "personal_history" => PersonalHistory,
        "accounts" => Accounts,
        "options" => Options,
        "play_pause" => PlayPause,
        "fullscreen" => Fullscreen,
        "picture_in_picture" => PictureInPicture,
        "screenshot" => Screenshot,
        "leave_fullscreen_or_pip" => LeaveFullscreenOrPip,
        "quit" => Quit,
        "volume_up" => VolumeUp,
        "volume_down" => VolumeDown,
        "mute" => Mute,
        "seek_backward" => SeekBackward,
        "seek_forward" => SeekForward,
        "speed_1" => Speed(0),
        "speed_2" => Speed(1),
        "speed_3" => Speed(2),
        "subtitle_later" => SubtitleLater,
        "subtitle_reset" => SubtitleReset,
        "subtitle_earlier" => SubtitleEarlier,
        name => {
            let percent = name.strip_prefix("seek_")?.parse::<u8>().ok()?;
            if percent > 90 || percent % 10 != 0 {
                return None;
            }
            SeekPercent(percent)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(key: &str) -> KeyChord {
        KeyChord::parse(key).unwrap_or_else(|err| panic!("{err}"))
    }

    #[test]
    fn shipped_config_matches_default_shortcuts() {
        let config = Config::from_values(
            DEFAULT_TEXT.parse().unwrap_or_else(|err| panic!("{err}")),
            Vec::new(),
        );
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        assert_eq!(config.keys.len(), 49);
        assert_eq!(config.shortcut(chord("S")), Some(Shortcut::Screenshot));
        assert_eq!(config.shortcut(chord("Ctrl+C")), Some(Shortcut::CopyLink));
        assert_eq!(config.shortcut(chord("C")), Some(Shortcut::SubtitleEarlier));
        assert_eq!(
            config.shortcut(chord("Ctrl+Y")),
            Some(Shortcut::YouTubeChannels)
        );
        assert_eq!(config.shortcut(chord("Enter")), Some(Shortcut::Fullscreen));
        assert_eq!(
            config.menu_shortcut(chord("Enter")),
            Some(Shortcut::MenuConfirm)
        );
        assert_eq!(
            config.shortcut(chord("Num9")),
            Some(Shortcut::SeekPercent(90))
        );
    }

    #[test]
    fn remaps_shortcuts_and_keeps_unset_defaults() {
        let values = r#"
            [keys]
            play_pause = "K, Ctrl+Space"
            youtube_channels = ""

            [menu_keys]
            close = "F8"

            [playback]
            volume_step = 3
            repeat = "playlist"
            fast_render = true
            quality_render = "yes"
        "#
        .parse()
        .unwrap_or_else(|err| panic!("{err}"));
        let config = Config::from_values(values, Vec::new());
        assert_eq!(
            config.warnings,
            ["Invalid playback setting quality_render in Laterna.cfg"]
        );
        assert!(!config.quality_render);
        assert_eq!(config.shortcut(chord("K")), Some(Shortcut::PlayPause));
        assert_eq!(
            config.shortcut(chord("Ctrl+Space")),
            Some(Shortcut::PlayPause)
        );
        assert_eq!(config.shortcut(chord("Space")), None);
        assert_eq!(config.shortcut(chord("Ctrl+Y")), None);
        assert_eq!(config.menu_shortcut(chord("F8")), Some(Shortcut::MenuClose));
        assert_eq!(config.shortcut(chord("Ctrl+V")), Some(Shortcut::Paste));
        assert_eq!(config.volume_step, 3.0);
        assert_eq!(config.repeat, RepeatMode::Playlist);
        assert!(config.fast_render);
    }

    #[test]
    fn rejects_conflicts_without_disabling_other_sections() {
        for invalid_binding in ["Ctrl+H", "Alt+F4", "InvalidKey"] {
            let text =
                format!("[keys]\nplay_pause = {invalid_binding:?}\n[menu_keys]\nclose = \"F8\"");
            let config = Config::from_values(
                text.parse().unwrap_or_else(|err| panic!("{err}")),
                Vec::new(),
            );
            assert_eq!(config.warnings.len(), 1);
            assert_eq!(config.shortcut(chord("Space")), Some(Shortcut::PlayPause));
            assert_eq!(config.menu_shortcut(chord("F8")), Some(Shortcut::MenuClose));
        }
    }
}

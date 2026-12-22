<div align="center">

<img src="Laterna.png" width="110" alt="Laterna icon" />

# Laterna

Frameless Windows media player built with Rust, libmpv, and Slint.

<img src="https://img.shields.io/badge/Rust-2024-E70000?style=flat-square" alt="Rust 2024" />
<img src="https://img.shields.io/badge/version-0.9.10-2b2d34?style=flat-square" alt="Version 0.9.10" />
<img src="https://img.shields.io/badge/platform-Windows-2b2d34?style=flat-square" alt="Platform Windows" />
<img src="https://img.shields.io/github/last-commit/projectGloria/Laterna?style=flat-square&color=E70000" alt="Last commit" />

<br /><br />

<img src="docs/assets/banner.svg" alt="Laterna banner" width="100%" />

<br /><br />

[Features](#features) • [Screenshots](#screenshots) • [How it works](#how-it-works) • [Installation](#installation) • [Usage](#usage) • [Configuration](#configuration) • [Troubleshooting](#troubleshooting)

</div>

## About

Laterna is a Windows desktop media player written in Rust that pairs a frameless Win32 host window and an owned Slint (Skia) HUD overlay with a runtime-loaded `libmpv-2.dll` playback engine. It resolves web stream URLs via `yt-dlp`, stores playback positions, watch history, and 16:9 thumbnails in SQLite under `%LOCALAPPDATA%\Laterna`, and runs sandboxed QuickJS (`rquickjs`) plugins hot-reloaded from `%APPDATA%\Laterna\plugins` without filesystem or network access.

## Features

- **Frameless Win32 overlay** — Edge-to-edge HUD covering the full client area in windowed and fullscreen modes, with `WM_NCHITTEST` border resizing and matched DWM corner rounding (`DWMWCP_ROUND` when windowed, sharp when fullscreen or maximized).
- **Playback controls & track menu** — Live output resolution badge (`4K`, `2K`, `1080p`, `720p`, `480p`), always-available Audio/Subtitle/Quality menu, clickable Total/Remaining time (`-M:SS`), speed selector (`0.5×`–`2×`, right-click resets to `1×`), repeat mode cycling (`Off` → `Repeat Current` → `Repeat Playlist`), and Previous/Next transport buttons with natural-sorted sibling folder autoload.
- **Web streaming via `yt-dlp`** — Open links via `Ctrl+V` or drag-and-drop with branded site icons (YouTube, Twitch, Kick, X, Vimeo, Reddit, TikTok, Bilibili, Dailymotion), a corner-bracket link status card (`Opening`, `Opened`, `Failed`), and seekbar network cache visualization (`demuxer-cache-duration`).
- **Watch History (`Ctrl+H`)** — Corner-bracket overlay accessible via `Ctrl+H` or the bottom-bar clock button, displaying 16:9 cached thumbnails, site badges, playback progress bars, relative timestamps, click-to-play, and per-item removal.
- **Responsive HUD & animations** — Scales top/bottom bars, seekbar, preview thumbnails, status card, and history overlay from Picture-in-Picture through windowed to fullscreen, with asymmetric hover/idle fade transitions and Montserrat Bold typography.
- **Sandboxed QuickJS plugins** — Hot-reloads `*.js` scripts from `%APPDATA%\Laterna\plugins` with custom keybindings, bottom-bar buttons, toasts, and isolated per-plugin SQLite storage. Plugins can open local files and web links, but not network (UNC) paths.
- **Personal History (`Ctrl+N`)** — A password-locked view of private watch history. The password (PBKDF2-HMAC-SHA256) only locks the view: the history itself is stored unencrypted with the rest of the database.
- **Channel points (opt-in)** — When turned on in the Accounts panel, Laterna claims Twitch and Kick channel-point bonuses for signed-in accounts. It is off by default.

## Screenshots

<!-- Silent Win32 PrintWindow capture produced a blank frame because Laterna renders video into an owned child HWND (NativePlayerVideoChild) behind a separate Skia/wgpu overlay window. Add a manually captured screenshot here. -->

## How it works

```mermaid
flowchart LR
    A["Input (Local File / URL / Ctrl+V)"] --> B["Win32 Host Window & Slint HUD"]
    B --> C{"Web URL?"}
    C -- "Yes" --> D["yt-dlp Resolver"]
    C -- "No" --> E["Direct Path & Folder Autoload"]
    D --> F["libmpv Playback Engine (libmpv-2.dll)"]
    E --> F
    F --> G["SQLite History & QuickJS Plugins"]
```

## Installation

### Installer (Windows)

Download `Laterna_0.9.12_x64-setup.exe` from the [GitHub Releases](https://github.com/projectGloria/Laterna/releases) page and run it. The installer bundles `libmpv-2.dll` and `yt-dlp.exe`, so local playback works out of the box without an internet connection.

### Build from source

Requires the Rust toolchain (2024 edition), Windows SDK (`rc.exe` for embedding `Laterna.ico` and version resources), and `libmpv-2.dll` placed next to the compiled `laterna.exe`:

```powershell
cargo build --release
```

For web stream playback, place `yt-dlp.exe` next to `laterna.exe`, on `PATH`, or point `LATERNA_YTDLP` to it.

## Usage

Open media by passing a file path or URL on the command line, dragging and dropping a file onto the window, or pressing `Ctrl+V` to open a URL or path from the clipboard.

Drop an `.srt` file onto Laterna while a video is open to load and select it as a subtitle track.

| Key | Action |
| --- | --- |
| `Space` | Play / Pause |
| `Left` / `Right` | Seek backward / forward |
| `0`–`9` | Seek to 0%–90% of the video |
| `Up` / `Down` | Adjust volume |
| `M` | Toggle mute |
| `F1` / `F2` / `F3` | Set playback speed to 1× / 1.5× / 2× |
| `Z` / `X` / `C` | Add 0.1 s to subtitle delay, reset to zero, or subtract 0.1 s |
| `F` | Toggle fullscreen |
| `P` | Toggle Picture-in-Picture |
| `Ctrl+V` | Open URL or path from clipboard |
| `Ctrl+H` | Toggle Watch History overlay |
| `Ctrl+Y` | Add, remove, and browse saved YouTube channels by handle or URL |
| `Esc` | Close popups, or exit fullscreen / PiP |
| `Q` | Quit |

## Configuration

The installer places [Laterna.cfg](Laterna.cfg) next to `laterna.exe`. Laterna reads it on startup and creates a default copy if it is missing. Edit the file in a text editor and restart Laterna to apply changes.

- `[preferences]` contains startup overrides for the options Laterna normally remembers. Leave an option commented out to use your saved value.
- `[playback]` controls the initial playback settings, seek and volume increments, speed presets, and subtitle delay step. By default video scaling is balanced so that integrated GPUs keep up with 4K at 60 fps; `quality_render = true` uses mpv's heavier defaults on strong GPUs, and `fast_render = true` (which wins if both are set) uses mpv's `fast` profile on very weak ones.
- `[keys]` and `[menu_keys]` list the built-in shortcuts. Use commas for alternate keys and an empty string to disable a shortcut. Invalid or duplicate shortcuts restore the defaults for that section.
- `[environment]` configures diagnostics and custom paths. An environment variable takes precedence over the corresponding file entry.

The installer replaces the packaged configuration during upgrades. Keep a copy of your edited file if you want to restore it after updating.

Laterna stores its SQLite database at `%LOCALAPPDATA%\Laterna\laterna.db`, cached thumbnails at `%LOCALAPPDATA%\Laterna\thumbs\`, and user plugins at `%APPDATA%\Laterna\plugins\`.

| Environment Variable | Purpose | Default |
| --- | --- | --- |
| `LATERNA_LOG` | Log verbosity (`error`, `warn`, `info`, `debug`, `trace`) | `info` |
| `LATERNA_YTDLP` | Explicit path to `yt-dlp.exe` | Next to `laterna.exe`, then `PATH` |
| `LATERNA_DB` | Custom SQLite database file path | `%LOCALAPPDATA%\Laterna\laterna.db` |
| `LATERNA_PLUGINS` | Custom QuickJS plugins directory | `%APPDATA%\Laterna\plugins` |

## Troubleshooting

- **`libmpv-2.dll` fails to load or reports an API mismatch** — Ensure `libmpv-2.dll` is in the same directory as `laterna.exe` and matches libmpv client API major version `2`.
- **Web links fail to open (`yt-dlp not found`)** — Place `yt-dlp.exe` next to `laterna.exe`, add it to `PATH`, or set `LATERNA_YTDLP`.
- **Plugins do not appear or reload** — Confirm `*.js` files are in `%APPDATA%\Laterna\plugins` (or `LATERNA_PLUGINS`) and run with `LATERNA_LOG=debug` to inspect plugin load errors.

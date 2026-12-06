# Laterna — Customization & Feature Progress

Summary of all changes made to bring custom MPV/Tethys workflows and a cohesive cyber-minimal UI into **Laterna**.

---

## 1. Window & Frameless Overlay Polish
- **Removed windowed UI gap**: `overlay_bounds` now covers the full client area of the host window in both windowed and fullscreen modes (`src/platform/win32.rs`).
- **Seamless edge resizing**: Added `WM_NCHITTEST` (`HTTRANSPARENT`) pass-through on the overlay's outer resize borders so dragging window edges/corners still resizes the host cleanly (`src/platform/overlay.rs`).
- **Matched DWM corner rounding**: Synced the overlay's `DWMWA_WINDOW_CORNER_PREFERENCE` with the host (`DWMWCP_ROUND` when windowed, `DWMWCP_DONOTROUND` when fullscreen or maximized).

## 2. Typography & Title Bar
- **Montserrat Bold everywhere**: Configured `default-font-family: "Montserrat"` and `default-font-weight: 700` across the Slint HUD (`ui/overlay.slint`) and set `sub-font=Montserrat`, `sub-bold=yes`, `osd-font=Montserrat`, `osd-bold=yes` in mpv (`src/core/mpv.rs`).
- **Larger title bar**: Enlarged the title header (`18px` base font inside a `60px` gradient) with automatic site icon placement at the start of the title for web streams.

## 3. Bottom Control Bar & Playback Controls
- **Live Quality badge**: Replaced the options/sliders icon with the active output resolution (`4K`, `2K`, `1080p`, `720p`, `480p`, etc.) using the same resolution tiers as your Tethys config (`src/core/mpv.rs`, `src/ui/hud.rs`, `ui/overlay.slint`).
- **Always-available Audio & Subtitle menu**: Clicking the quality badge now always shows `AUDIO` (including single-track + `Off`) and `SUBTITLES` (`Off` + available tracks), plus `QUALITY` for web streams (`src/main.rs`).
- **Clickable Total / Remaining time**: Clicking the duration toggles between total length and remaining time (`-M:SS`).
- **Previous / Next buttons + Folder Autoload**: Added Prev/Next buttons beside Play/Pause and automatic natural-sorted sibling media playlist loading when opening a local file (`src/core/mpv.rs`).
- **Repeat button**: Cycles **Off → Repeat Current (`1`) → Repeat Playlist/Directory (`∞`) → Off** with distinct active icon states and brief toast feedback.
- **Playback Speed button**: Displays current speed (`1×`, `1.25×`, `1.5×`, `2×`, etc.); left-click cycles presets (`0.5×`–`2×`) and right-click resets to `1×`.
- **Network Cache indicator (text + seekbar)**:
  - Displays `Cache: Xm YYs` / `Cache: Xs` beside the duration for network streams via `demuxer-cache-duration`.
  - Renders the buffered/cached range ahead of playback directly inside the seekbar track.

## 4. Branded Site Icons & Link-Opening Status Card
- **Bundled SVG brand icons** (`ui/icons/`): Added vector icons for **YouTube**, **Twitch**, **Kick**, **X**, **Vimeo**, **Reddit**, **TikTok**, **Bilibili**, **Dailymotion**, and a generic **link** icon, with URL detection in `src/stream/mod.rs`.
- **Title bar site icon**: Shows the source website's icon before the video title for web streams (hidden for local files).
- **Corner-bracket status card**: Replaced the plain `"Opening https://..."` toast with a compact, responsive `#0d0e11f2` card framed by 4 sharp L-shaped corner brackets with 3 states:
  - **Opening**: Brand-colored brackets + smooth sliding progress bar (`Opening YouTube`).
  - **Opened**: Mint green brackets + emerald checkmark circle (`YouTube opened`, auto-hides after 1.6s).
  - **Failed**: Soft red brackets + cross circle (`Failed to open YouTube`, auto-hides after 3.5s).

## 5. Responsive Scaling & HUD Fade Animations
- **Responsive UI**: Scaled the top bar, bottom bar, buttons, seekbar, preview thumbnails, status card, and history overlay smoothly across window sizes (from PiP through 720p windowed up to fullscreen).
- **Smooth HUD fade-in / fade-out**: Added asymmetric opacity transitions (`140ms ease-out` fade-in, `320ms ease-out` fade-out) on hover/idle, plus a `600ms` grace delay when hovering out of the window (`src/ui/hud.rs`, `ui/overlay.slint`).

## 6. Watch History (`Ctrl+H`) with 16:9 Thumbnails
- **SQLite v3 schema** (`src/core/storage.rs`): Added `title` column to `history`, immediate history recording on file load, `recent_history`, and `remove_history`.
- **Matching corner-bracket overlay** (`ui/overlay.slint`): Opens via **`Ctrl+H`** or the bottom-bar clock button (`Esc` or backdrop click closes). Displays brand accent stripes, 16:9 thumbnails with top-left site badge overlays, bottom progress bars, relative timestamps (`Just now`, `5m ago`, `Yesterday`), click-to-play, and per-item removal.
- **Thumbnail caching**:
  - Web streams: Picks compact `≤ 480px` JPEG thumbnails from `yt-dlp`, verifies JPEG magic bytes (`FF D8`), and downloads asynchronously to `%LOCALAPPDATA%\Laterna\thumbs\`.
  - Local files / fallback: Captures JPEG frames via mpv's `screenshot-to-file`.
  - In-place `VecModel::set_row_data` incremental loading keeps `Ctrl+H` snappy.

## 7. Official App Icon
- **Embedded `Laterna.ico`** (`build.rs`, `src/platform/win32.rs`): Compiled `Laterna.ico` into a Windows `.res` resource (ID `1`) via `rc.exe` and loaded it into `WNDCLASSEXW` (`hIcon` / `hIconSm`) for Explorer, Taskbar, Alt+Tab, and Task Manager.

---

## Git Status Summary
- `93c6c51` — HUD polish: frameless edge-to-edge overlay, responsive bars, branded link status, and transport controls
- `8bd9e0d` — Add Watch History overlay (Ctrl+H) with 16:9 thumbnails
- **Uncommitted**: App icon integration (`build.rs`, `src/platform/win32.rs`, `Laterna.ico`, `Laterna.png`) and this summary (`CHANGES.md`).

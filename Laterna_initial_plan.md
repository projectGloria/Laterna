# Objective

Build a fast, scriptable native video player for Windows 11 in Rust (`x86_64-pc-windows-msvc`, stable toolchain).

Work in strict, gated phases. Do NOT build ahead. Follow every constraint below. After each phase, STOP and wait for my manual test confirmation.

---

# Environment

- You build and run on Windows 11 x64 with the MSVC toolchain. If your environment cannot run `cargo` for this target on Windows, say so at the start of Phase 0, then STOP and write nothing further until I tell you how to proceed. Never report a build, warning count, or test result that you did not actually run.
- **libmpv source:** unless I provide another build, use shinchiro's `mpv-winbuild-cmake` "mpv-dev-x86_64" package (not the `-v3` variant). In Phase 0, pin the exact build date/tag you target and explain why it supports the options below.

---

# Tech Stack & Target

- **Playback engine:** `libmpv-2.dll`, loaded dynamically at runtime via `libloading`. Do not link against `mpv.lib` at build time.
  - Load it by **full path** from the executable's directory, with `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS` (`libloading::os::windows::Library::load_with_flags`). Never rely on the default DLL search order.
  - If `libmpv-2.dll` is missing or fails to load, log the exact full path attempted along with the OS error and exit cleanly with a non-zero exit code.
  - **`Library` ownership & fn-pointer lifetime:** the main thread owns the `libloading::Library` and drops it **only after** `mpv_thread.join()` returns. This guarantees every `mpv_*` function pointer held by either thread remains valid for the entire lifetime of both threads.
  - At startup, check that `(mpv_client_api_version() >> 16) == MPV_MAJOR_VERSION` matching the `client.h` your bindings were written from. On a mismatch, log the full `major.minor` of both DLL and header and exit cleanly without creating the player. Log the `mpv-version` property (if reading `mpv-version` fails, log `ERROR` and continue).
- **UI framework (Phase 1b onward):** `Slint`, native backend. No WebView, no Electron, no HTML/CSS. Enable Slint's raw-window-handle support so the overlay's `HWND` can be obtained.
  - When accessing `winit` types/traits in Phase 1b, import `winit` through Slint's own re-export (e.g. `slint::winit_030`) rather than adding a separate `winit` crate dependency, to avoid semver/trait mismatches.
- **OS integration:** official `windows` crate (Win32, DWM, OLE as needed).
- **Phase 1a crates only:** `windows`, `libloading`, `crossbeam-channel`, `tracing`, `tracing-subscriber`. No build-dependencies.
- **Phase 1b build-dependency:** `slint-build` is allowed in 1b for compiling `.slint` files. Keep the UI in `.slint` files, not inline `slint!` macros.
- **Manifest embedding:** use a `build.rs` with no extra crates.
  - Pass `cargo:rustc-link-arg-bins=/MANIFEST:EMBED` and `cargo:rustc-link-arg-bins=/MANIFESTINPUT:<path>` **without** wrapping `<path>` in extra literal double quotes (Cargo quotes individual linker arguments automatically; embedded quotes break `link.exe`). Build `<path>` as an absolute path from `CARGO_MANIFEST_DIR`, never relative to the working directory, and make sure a path containing spaces still works.
  - Print `cargo:rerun-if-changed=<manifest path>` and `cargo:rerun-if-changed=build.rs`.
  - The manifest must declare per-monitor v2 DPI awareness and, from Phase 1a, the `supportedOS` GUIDs for Windows 8 `{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}` and Windows 10/11 `{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}`. The Windows 8 entry keeps the layered-child-window fallback available.
  - Verify the embedded manifest by extracting it from the built `.exe` (e.g. `mt.exe -inputresource:target\release\<app>.exe;#1 -out:extracted.manifest`) and show me the result. If `mt.exe` is not on `PATH`, locate it under `C:\Program Files (x86)\Windows Kits\10\bin\*\x64\mt.exe`.
- **Do NOT add yet:** `slint` (before 1b), `rusqlite`, `rquickjs`, `tokio`. These are for later phases.
- **Versions:** do not invent version numbers. Use `cargo add` / `cargo search` to resolve versions, then report the resolved versions from `Cargo.lock` and the exact `windows` crate feature flags you enable.

---

# Hard Architectural Constraints

## 1. Zero-Copy Video Pipeline

- Do NOT use `mpv_render_context` or any OpenGL/software offscreen rendering into a UI texture.
- Embed `libmpv` into a dedicated native Win32 child `HWND` via mpv's `wid` property.
- Configure mpv with:
  - `vo=gpu-next`, `gpu-api=d3d11`, `d3d11-flip=yes`, `hwdec=d3d11va`, `target-colorspace-hint=auto` (use `auto` rather than forcing `yes`, to avoid washed-out colors on SDR displays)
  - `osc=no`, `osd-bar=no`, `input-default-bindings=no`, `keepaspect-window=no`
  - `input-vo-keyboard=no`, `input-cursor=no`, `cursor-autohide=no`
  - `keep-open=yes`, so the last frame stays on screen at end of file and `Space`/seek still work there.
- Enable mpv diagnostic logging via `mpv_request_log_messages(handle, "warn")` and forward `MPV_EVENT_LOG_MESSAGE` into `tracing`, so any runtime `hwdec` or `gpu-next` fallback explains why it occurred.
- Check the return code of **every** `mpv_*` call that returns one. On `< 0`, log `mpv_error_string(err)` along with the option or command involved.
  - If `wid`, `vo`, `gpu-api`, or `mpv_initialize` is rejected, log the error and exit cleanly: the pipeline under test would not exist.
  - Note that `vo` and `gpu-api` driver resolution may be deferred until `mpv_initialize` or the first video load (`MPV_EVENT_VIDEO_RECONFIG`). On every `MPV_EVENT_VIDEO_RECONFIG`, verify that `current-vo` is `gpu-next` and `current-gpu-context` is `d3d11`; log `ERROR` if either does not match.
  - Any other rejected option is logged at `ERROR` level and startup continues, but it counts as a failed test (see checklist).
- **FFI contract:**
  - Transcribe every `#[repr(C)]` struct, enum and function signature you use from the `client.h` shipped in the same mpv-dev package as the DLL, e.g. `mpv_event`, `mpv_event_property`, `mpv_event_end_file`, `mpv_event_log_message`, `mpv_format`, `mpv_event_id`. Do not write them from memory. Note the header's version in a comment.
  - Ensure the C runtime's `LC_NUMERIC` locale is `"C"` before calling `mpv_create()` (this matters especially once Slint/UI libraries are loaded in 1b).
  - Set every option, including `wid`, before `mpv_initialize`. Set `wid` with `mpv_set_option` using `MPV_FORMAT_INT64` and zero-extend the child `HWND` via `hwnd.0 as usize as u32 as i64` (never sign-extend a 32-bit `HWND` with bit 31 set). `mpv_set_option_string` is allowed for string options because it returns a `c_int` error code.
  - Data returned by `mpv_wait_event` is only valid until the next `mpv_wait_event` call. Copy anything you keep into owned Rust values first.
  - Don't use `mpv_get_property_string`, which returns a pointer and no error code. Use `mpv_get_property` with `MPV_FORMAT_STRING`, check the return code, copy the result, then `mpv_free` it.
  - `mpv_command` takes a null-terminated array of C strings. Keep the `CString`s alive for the whole call.
  - Observed properties and their formats: `time-pos` and `duration` as `MPV_FORMAT_DOUBLE`, `pause` as `MPV_FORMAT_FLAG`. Assign small fixed integer `reply_userdata` constants for each observed property so `MPV_EVENT_PROPERTY_CHANGE` routes without string matching. Handle `MPV_FORMAT_NONE`, which means the property is currently unavailable.
- **mpv creates its own window inside `wid`, on its own thread.** Your child `HWND` is that window's parent, not the surface mpv draws on. Because of this:
  - `HTTRANSPARENT` will not forward hit-testing from mpv's window to the host (it only works within one thread).
  - Parent/child windows on different threads have their input queues attached, which can affect focus.
  - Enumerate the child-window tree (`EnumChildWindows`) and log each window's class name and owning thread ID. Do it after `mpv_initialize` and again after the first `MPV_EVENT_VIDEO_RECONFIG`, because mpv may create its window only once video output starts. This tells us exactly which `HWND` receives input.
- A transparent overlay forces DWM composition, so Independent Flip / direct scanout is likely lost in 1b. Decode and present stay GPU-side on the child HWND. Note this tradeoff in your plan and do not try to work around it.

## 2. Frameless Win32 Host

- No default title bar, no default scrollbars anywhere.
- Window class names: `NativePlayerHost` (host) and `NativePlayerVideoChild` (video child). Initial host size: `1280×720` DIP (scaled for the target monitor's DPI).
- Host window styles: `WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN`. That keeps `WS_CAPTION`, `WS_THICKFRAME`, `WS_SYSMENU`, `WS_MINIMIZEBOX` and `WS_MAXIMIZEBOX`, which Aero Snap, `Win+Up`/`Win+Down`, taskbar click-to-minimize and the shadow all depend on.
- Video child styles: `WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN`.
- Shadow: call `DwmExtendFrameIntoClientArea` with a 1 px margin (e.g. `cyTopHeight = 1`), so the DWM shadow survives removing the frame in `WM_NCCALCSIZE`. Re-apply it if DWM composition settings change. Verify on a pure black frame that no 1px light hairline appears along the top edge.
- **Hit-testing must work over the video.** The host's `WM_NCHITTEST` only runs for points not covered by a child window. Default approach: disable the video child (section 3), so hit-testing over the video area falls through to the host. (Note: Win32 does not copy `WS_DISABLED` onto child windows; rather, a disabled ancestor blocks mouse/keyboard hit-testing from reaching its descendants.) Then `WM_NCHITTEST` handles resize edges and the drag area everywhere.
  - Verify that this also holds for mpv's inner window.
  - If it does not, use this fallback: in `WM_NCCALCSIZE`, keep the invisible left/right/bottom frame and remove only the top caption, and inset the child from the top by the top resize band. Note that this fallback restores resize borders and the top drag strip, not middle-of-video drag in 1a (which is acceptable for 1a and irrelevant in 1b). Report which approach you ended up with.
- `WM_NCCALCSIZE`:
  - Remove the visible title bar and frame.
  - When maximized, compensate for the overshoot so the client area matches the monitor's work area (`rcWork`), using DPI-aware metrics (`GetSystemMetricsForDpi`: `SM_CXFRAME`/`SM_CYFRAME` + `SM_CXPADDEDBORDER`).
  - If the taskbar is set to auto-hide on that monitor, leave a `1 px` gap on its edge so it can still pop up. Detect this with `SHAppBarMessage(ABM_GETAUTOHIDEBAREX)` for each of the four `ABE_*` edges against that monitor's rect. Do not use `ABM_GETTASKBARPOS`, which only reports the primary taskbar.
  - Do not apply maximize compensation or the auto-hide taskbar gap in fullscreen.
- `WM_NCHITTEST`: edge/corner resize borders (sized in DIPs, scaled per monitor DPI), plus a drag area covering the top 32 DIP of the window, which returns `HTCAPTION`.
  - When maximized, return no resize borders. Dragging the top area must still restore the window, as standard title bars do.
  - In fullscreen, return `HTCLIENT` everywhere.
  - The 32 DIP strip applies to 1a. From 1b, pointer input over the overlay is handled by the overlay (see Phases 1b-i and 1b-ii), and the host only sees the exposed resize borders.
- `WM_ERASEBKGND`: return 1 and use a null background brush (`HBRUSH::default()`) on **both** the host and the video child `HWND`. Omit `CS_HREDRAW | CS_VREDRAW` from both window classes. Resize the child video window in `WM_SIZE` with `SetWindowPos`/`MoveWindow`. These prevent resize flicker.
- DWM: rounded corners via `DWMWA_WINDOW_CORNER_PREFERENCE`, and no 1px outline via `DWMWA_BORDER_COLOR = DWMWA_COLOR_NONE`. Treat non-`S_OK` results from these Windows 11 attributes as non-fatal (log at `WARN`/`DEBUG`).
- DPI: per-monitor awareness v2 via the embedded manifest. Handle `WM_DPICHANGED` by applying the suggested rect, and recompute DIP-based metrics.
- Fullscreen: separate code path.
  - Save `WINDOWPLACEMENT`, switch to `WS_POPUP`, and cover the current monitor's `rcMonitor` (do not leave an auto-hide taskbar gap).
  - Set `DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_DONOTROUND` on entry, and restore `DWMWCP_ROUND` on exit.
  - On exit, restore in this exact order: `SetWindowLongPtrW(GWL_STYLE, saved_style)` → `SetWindowPlacement(host, &saved_placement)` → `SetWindowPos(host, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED)`. Do not pass explicit coordinates to `SetWindowPos` after `SetWindowPlacement`, or a previously maximized window will unmaximize. Geometry must come back exactly, including the maximized state.
  - Aero Snap does not apply in fullscreen.
  - Closing while fullscreen goes straight into the shutdown sequence. No restore is needed first.

## 3. Keyboard Focus

- `WM_KEYDOWN` must reach the host's window procedure even after the user clicks on the video.
- Default choice: `EnableWindow(videoChild, FALSE)`, so mouse input falls through to the host and focus stays there. It also fixes hit-testing (section 2).
- Alternative: `SetFocus(host)` on activation and on `WM_PARENTNOTIFY`. Use it only if the default fails, and explain why.
- Verify against mpv's **inner** window, not only your child. Test it explicitly: click the video, then press Space.

## 4. Concurrency

- No `Arc<Mutex<...>>` for player or UI state. Small atomics (`AtomicBool` etc.) for wakeup flags are allowed.
- Freeze custom message constants across all phases:
  - `WM_APP_PLAYER_EVENT = WM_APP + 1`
  - `WM_APP_MPV_DESTROYED = WM_APP + 2`
  - `WM_APP_DRAG_MOVE = WM_APP + 3`
- Use `crossbeam-channel` with `PlayerCommand` / `PlayerEvent` enums between the Win32/UI main thread and a dedicated mpv thread. The mpv thread owns the `mpv_handle` and is the only thread that issues mpv commands or reads properties.
- No busy-polling and no short-timeout loops. Wakeups must be explicit:
  - **mpv thread:** block in `mpv_wait_event(handle, -1.0)`. After sending a `PlayerCommand`, the sender calls `mpv_wakeup(handle)` (documented as thread-safe). To do this, the UI side may hold a `Send` newtype around the raw handle + `mpv_wakeup` fn pointer, used for `mpv_wakeup` only. After each wakeup, the mpv thread drains the command channel, then the event queue.
  - **UI direction:** after sending a `PlayerEvent`, call `PostMessageW(host, WM_APP_PLAYER_EVENT, ...)` only if no wakeup is already pending. Use an `AtomicBool` that the UI thread clears before draining, so bursts of events don't flood the message queue. If `PostMessageW` fails, reset the flag and log the error.
- Use `mpv_observe_property` for state the UI needs. Do not use synchronous property reads driven by the UI.
- **Shutdown sequence (mandatory):**
  1. On `WM_CLOSE` (or `Q`), set an `is_closing` flag, send `Quit`, and return 0. Never block the message loop or join the mpv thread from it. While `is_closing` is set, further `WM_CLOSE`/`Q` return 0 without sending another `Quit` and never fall through to `DefWindowProcW`, which would call `DestroyWindow` too early. If sending `Quit` fails because the mpv thread has already exited, call `DestroyWindow` immediately so the window can never become unclosable.
  2. The UI side drops its wakeup handle so `mpv_wakeup` is never called after destruction.
  3. While `is_closing` is set, the host drains and discards `PlayerEvent`s instead of acting on them, except `WM_APP_MPV_DESTROYED` in step 4.
  4. On the mpv thread, wrap `*mut mpv_handle` in an owned RAII struct whose `Drop` logs before/after and calls `mpv_terminate_destroy`, and place a `PostMessageW(host, WM_APP_MPV_DESTROYED, ...)` drop guard **outermost** so drop order is strictly: destroy mpv first → notify host second, even on an unexpected unwind. Log an error if that post fails.
  5. Only on `WM_APP_MPV_DESTROYED` does the host call `DestroyWindow`. After the message loop exits, join the mpv thread, and only then drop `libloading::Library`.
     - In 1b: register `on_close_requested` on the Slint overlay to return `CloseRequestResponse::KeepWindowShown` and forward `WM_CLOSE` to the host. On `WM_APP_MPV_DESTROYED`, hide/drop the Slint overlay cleanly before `DestroyWindow(host)` → `slint::quit_event_loop()`, so Win32 does not destroy the owned overlay `HWND` out from under winit.
  6. Closing during playback must never hang.
- This design is required from Phase 1a. Do not call mpv from the UI thread, even in the spike, so the threading and shutdown are proven before Slint arrives.
- **Event loop ownership:** the host `HWND` and (from 1b) the Slint overlay both live on the main thread. In 1a you run your own `GetMessageW`/`DispatchMessageW` loop. In 1b, `slint::run_event_loop()` replaces it. That loop still dispatches messages to the host's window procedure, including `WM_APP_*`. Shutdown in 1b ends with `slint::quit_event_loop()`, not `PostQuitMessage`. Never run Slint on a second thread.
- No blocking I/O or blocking waits in the message loop.

## 5. Code Quality

- No `.unwrap()` or `.expect()` in runtime or playback paths. Handle errors explicitly and log them with `tracing`.
- **FFI boundaries:** the window procedure and all `extern "C"` callbacks must not panic. A panic across an FFI boundary aborts the process. Keep them panic-free, and wrap their bodies in `catch_unwind` where non-trivial code runs.
- Every `unsafe` block gets a `// SAFETY:` comment.
- **Window state and re-entrancy:** the window procedure is re-entered (e.g. `SetWindowPos` inside `WM_SIZE`, `DestroyWindow`, `DefWindowProcW`, `ShowWindow`).
  - State reached through `GWLP_USERDATA` must never be handed out as `&mut`. Use `Cell`/`RefCell`.
  - Never hold a borrow across a Win32 call that can dispatch messages.
- **Paths:** take CLI paths with `std::env::args_os` and dropped files with `DragQueryFileW`. Convert to UTF-8 for `loadfile`, and log and skip paths that fail conversion instead of panicking.
- Modules small and decoupled: `src/core/mpv.rs`, `src/platform/win32.rs`, and `src/ui/` (added in 1b). Create a module only when it has real code. No empty stubs.
- Every phase must pass `cargo build --release` and `cargo clippy --release -- -D warnings` with zero warnings. If code generated by Slint trips a lint, allow that lint only on the module that includes the generated code, and tell me which lint and why.

---

# Phased Execution Plan

## Phase 0: Plan Only (do this first, write no code)

1. Confirm your build environment (see Environment). Report the crates you will add, how you will resolve versions, and the exact shinchiro mpv build date/tag you target.
2. Outline your approach for:
   - `WM_NCCALCSIZE` / `WM_NCHITTEST`, including how hit-testing reaches the host over the video area
   - the `libloading` FFI surface: which `mpv_*` functions and structs you bind, their signatures, `Library` ownership/lifetime, and the option-setting order (see FFI contract)
   - the keyboard-focus approach (section 3) and how you will verify it against mpv's inner window
   - the threading/wakeup design (section 4), including event coalescing and `WM_APP_*` constants
   - the shutdown sequence, including the `is_closing` guard, dead-thread fallback, and RAII drop order
   - how the 1a message loop is handed over to `slint::run_event_loop()` in 1b
   - how window state is stored and kept safe under re-entrancy
3. 1b preview (no decision yet): briefly compare an owned top-level overlay with a layered child window above the video (`WS_EX_LAYERED` children need Windows 8+ and the matching `supportedOS` manifest entry). Name the main risk of each: move/resize lag, transparency, click-through, focus. Also pick the primary Slint renderer you will try first in 1b-i (comparing `renderer-skia` vs `renderer-femtovg-wgpu` with `require_d3d()` against the resolved Slint version) and name its feature flags.
4. **API feasibility unknowns:** for each item below, say whether it exists in the Slint/winit versions you would use, and name the exact API or feature flag. Check the crate docs or source; if you could not verify an item, mark it "unverified" rather than guessing.
   - getting the overlay's raw `HWND` (raw-window-handle feature name)
   - setting the owner window and `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW` at creation (window-attributes hook and its feature flag, vs. post-creation `SetWindowLongPtrW` + `WM_MOUSEACTIVATE`)
   - `with_drag_and_drop(false)`
   - `with_no_redirection_bitmap(true)` (`WS_EX_NOREDIRECTIONBITMAP`)
   - transparent window support in the chosen Slint renderer on Windows 11 (specifically verifying no opaque-black background)
   - injecting a synthetic pointer release into a Slint window (`Window::dispatch_event`)
   - `mouse-cursor: none`
   - `slint::run_event_loop()` dispatching messages to a foreign `HWND` on the same thread
5. **Drag-and-drop decision:** pick the 1b drop strategy (see Phase 1b-i), with one fallback.
6. Wait for my "go".

## Phase 1a: Bare-Metal Video Spike (NO SLINT)

1. Initialize the Cargo project, `build.rs`, and the embedded manifest (DPI awareness).
2. Build the frameless host window per section 2.
3. Create the child video `HWND`, load `libmpv-2.dll` dynamically, and attach mpv with all required options. Log the child-window tree (section 1).
4. Open a local video via CLI argument or `WM_DROPFILES` (`DragAcceptFiles` on the host). If multiple files are dropped at once, load index `0` and log a warning that additional files were ignored.
5. Win32 keyboard shortcuts:
   - `Space`: play/pause. Ignore auto-repeat (`lParam` bit 30).
   - `F`: fullscreen toggle. Ignore auto-repeat.
   - `Esc`: exit fullscreen.
   - `Left` / `Right`: `seek -5 relative` / `seek 5 relative`. Repeat is allowed while held, but send one seek per `WM_KEYDOWN`.
   - `Q`: quit, using the shutdown sequence.
6. Pipeline logging:
   - At startup: `mpv-version`.
   - On every `MPV_EVENT_VIDEO_RECONFIG` (not at `FILE_LOADED`, when these may not be set yet): `hwdec-current`, `current-vo`, `current-gpu-context`, the `gpu-api` option value, `video-params/colormatrix`, `video-params/primaries`, `video-params/gamma`.
   - Log `ERROR` if `current-vo != "gpu-next"` or `current-gpu-context != "d3d11"`.
   - Log `WARN` if `hwdec-current` is `no` or empty (software fallback).
7. Cursor stays visible in 1a. Cursor hiding is decided in 1b.
8. STOP. Give exact build and run instructions, including where `libmpv-2.dll` must be placed, and a sample of the expected log output. Wait for my test results.

## Phase 1b-i: Overlay Feasibility (ONLY AFTER 1a IS CONFIRMED)

Goal: prove the overlay window itself works before any HUD is built on it. In this phase the overlay shows only a simple semi-transparent test rectangle.

1. Add `slint` and create a separate, owned, top-level transparent Slint window floating over the host.
   - Extended styles: `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`, so clicking the HUD never steals keyboard focus from the host. Because `winit` does not expose raw `WS_EX_TOOLWINDOW` bitmasks directly and Slint can override some attributes after the hook, apply `SetWindowLongPtrW(GWL_EXSTYLE)` + `SetWindowPos(..., SWP_FRAMECHANGED | SWP_NOACTIVATE)` after creation if needed, and intercept `WM_MOUSEACTIVATE` -> `MA_NOACTIVATE` in the overlay's subclass procedure.
   - Report how you set the owner and the extended styles, which Slint renderer you use, whether `with_no_redirection_bitmap(true)` was required, which transparency mechanism results (DirectComposition / DWM blur-behind / per-pixel-alpha layered window), and whether fully transparent pixels are click-through.
   - Sync bounds to the host on `WM_WINDOWPOSCHANGED` with `SetWindowPos(overlay, ..., SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER)`. It must track move, resize, maximize, and fullscreen.
   - Always pass `WM_WINDOWPOSCHANGED` on to `DefWindowProcW` after the overlay sync. `WM_SIZE` and `WM_MOVE` are generated there, and the video child's resize depends on `WM_SIZE`.
   - **Resize borders:** in the normal (restored) state, inset the overlay from the host's edges by the DPI-scaled resize border width, so the host's `WM_NCHITTEST` and resize cursors keep working at the edges. When maximized or fullscreen, the overlay covers the full client rect.
   - **Minimize:** while the host is iconic (`IsIconic`), skip the bounds sync entirely and never pass a 0×0 or off-screen (−32000) rect to the overlay. Owned windows are hidden and re-shown automatically with their owner, so don't add manual `SW_HIDE`/`SW_SHOW` that fights this. If testing shows it doesn't happen, report it.
   - Expected failure mode: during a live drag the system's move loop moves the host, so the overlay can only follow afterwards, and about one frame of lag is likely. Measure and report what you see; do not hide it. See the Fallback Rule.
2. **Event loop handover:** switch from the 1a message loop to `slint::run_event_loop()` (section 4). Confirm that all 1a keys, `WM_APP_*` player events, and the full shutdown sequence (including `on_close_requested` forwarding) still work, with `slint::quit_event_loop()` at the end.
3. **Input model:** the overlay receives all pointer input over its area. The host's `WM_NCHITTEST` only sees the exposed resize borders. In this phase, confirm that clicking the test rectangle does not take keyboard focus from the host.
4. **Drag-and-drop:** files dropped will land on the overlay, since it is above the host. Implement the strategy chosen in Phase 0:
   - By default, winit registers its own OLE drop target on the overlay. Preferred: prevent that at creation with winit's Windows-specific `with_drag_and_drop(false)` through the window-attributes hook. Then subclass the overlay (`SetWindowSubclass`, requires `Win32_UI_Shell` / `comctl32`; clean up with `RemoveWindowSubclass` on `WM_NCDESTROY`), call `DragAcceptFiles` on it, and forward `WM_DROPFILES` to the host. This path needs no COM.
   - `DragAcceptFiles` has no effect while an OLE drop target is registered on the window. If `with_drag_and_drop(false)` is unavailable, call `RevokeDragDrop` on the overlay first.
   - Fallback: your own `IDropTarget` registered on the overlay (requires `OleInitialize` on the main thread) that forwards file paths to the host.
   - Report which approach you used and why.
5. **DPI:** on host `WM_DPICHANGED`, recompute the overlay inset and every DIP-based threshold. (The overlay also receives its own `WM_DPICHANGED` for Slint layout scaling, while the host owns the border-inset calculation.)
6. STOP. Wait for my test results.

## Phase 1b-ii: HUD & Interaction (ONLY AFTER 1b-i IS CONFIRMED)

1. Minimal HUD replacing the test rectangle: play/pause button, seekbar with current time / duration.
2. **Auto-hide:** the overlay *window* stays shown at all times, so it keeps receiving mouse movement. After 2 seconds of mouse inactivity:
   - the HUD *elements* hide
   - the cursor hides while over the video, via Slint's `mouse-cursor: none` on the overlay's root `TouchArea` (not `ShowCursor`, whose per-thread counter easily drifts)
   - nothing repaints until the mouse moves again, which shows both again
3. Click handling: the overlay receives the clicks. Empty-area actions work anywhere on the video, not just in a top strip, and are forwarded via Slint callbacks to host actions:
   - **Single left-click:** intentionally does nothing on empty video (avoids double-click disambiguation delay).
   - **Drag-to-move (empty area):** start the move only after the pointer has moved past the system drag threshold (`SM_CXDRAG`/`SM_CYDRAG`, DPI-aware) with the primary button held. Plain clicks never leave Slint, so its double-click detection keeps working.
     - Once the threshold is crossed, do NOT start the move loop from inside the Slint callback. The move loop is modal and pumps messages, so running it inside a winit/Slint event handler re-enters them. Instead, `PostMessageW(host, WM_APP_DRAG_MOVE, ...)`.
     - In the host's handler, first check that the primary button is still physically held: `GetAsyncKeyState`, mapped to the physical button using `GetSystemMetrics(SM_SWAPBUTTON)`. Do not use `GetKeyState`: posted messages are delivered before queued input, so the release may still be waiting in the queue and `GetKeyState` would report the button as down. If the button is no longer held, do nothing. Otherwise: call `ReleaseCapture()`, then `SendMessageW(host, WM_NCLBUTTONDOWN, HTCAPTION, lParam)`, where `lParam` packs the cursor's **screen** coordinates (`GetCursorPos`). Never pass client coordinates or 0.
     - The move loop consumes the button release, so when `SendMessageW` returns, send the Slint window a synthetic pointer-release (`window.dispatch_event(slint::platform::WindowEvent::PointerReleased { ... })`). Note that `ReleaseCapture()` / `WM_CAPTURECHANGED` may already clear winit's pressed state; treat the synthetic release as defensive and verify it causes no unwanted side effects.
   - **Double-click:** fullscreen toggle.
   - **Right-click:** play/pause.
4. Idle behavior:
   - UI repaints only on state change: no UI-driven redraws while the HUD is hidden and playback state is unchanged. The baseline cost of DWM composition doesn't count.
   - Throttle `time-pos` updates on the mpv thread to at most 4–5 Hz, and do NOT push them to Slint while the HUD is hidden.
   - Bypass the throttle immediately after any seek command, pause/unpause transition, or HUD reveal so the seekbar is never stale.
5. STOP. Wait for my test results.

## Fallback Rule (Phases 1b-i and 1b-ii)

If the transparent overlay flickers, desyncs during move/resize, or breaks focus or input, do NOT patch around it silently. Tell me what you observed, name the failing layer (Win32 positioning, DWM composition, winit, Slint renderer), and propose the alternative (for example, a Slint window parented as a child above the video HWND, or a layered window with per-pixel alpha). Wait for my decision before switching.

---

# Manual Test Checklist (I will verify after 1a and 1b)

- [ ] Logs show `gpu-next`, `current-gpu-context` = `d3d11`, and `hwdec-current` = `d3d11va`, with no software-fallback warning (test with a codec your GPU decodes in hardware, e.g. 8-bit H.264 or 8/10-bit HEVC)
- [ ] No `mpv_*` errors in the log at startup or file load (any rejected option fails this item)
- [ ] Log shows the child-window tree, including mpv's inner window and its thread
- [ ] At end of file the last frame stays visible, and seeking back or pressing `Space` works
- [ ] Window drags, resizes from all edges (including over the video area), and Aero Snaps cleanly; maximize doesn't overshoot the monitor; an auto-hide taskbar can still be revealed while maximized
- [ ] Minimize, restore, and `F` fullscreen toggle work without flicker or desync; `Esc` exits fullscreen; exiting fullscreen restores exact geometry (including maximized state)
- [ ] Works correctly on a scaled (125%/150%) display and when moved between monitors with different DPI
- [ ] `Space`, `Left`/`Right`, `Q` work reliably, including right after clicking the video; holding `Space` does not toggle repeatedly
- [ ] Closing via `Q`, the window close, or Alt+F4 during playback exits promptly with no hang, including when pressed twice quickly
- [ ] Window has a shadow and no 1px white/gray top hairline on a pure black frame; snap-to-top maximizes; `Win+Up`/`Win+Down` and taskbar click-to-minimize work
- [ ] Dropping a video file onto the window loads it (note: drag-and-drop from Explorer is blocked if the app runs elevated; test non-elevated)
- [ ] Paths with non-ASCII characters load
- [ ] (1b-i) Overlay tracks the host during move/resize with at most about one frame of lag during a live drag, sits flush the moment the drag ends, and never flickers or stays out of sync (if the lag is visibly jarring, apply the Fallback Rule)
- [ ] (1b-i) Resizing from all edges still works with the overlay present, including after moving to a monitor with different DPI
- [ ] (1b-i) Minimize/restore: overlay disappears and comes back correctly, with no ghost window and no errors
- [ ] (1b-i) All 1a keys and the shutdown sequence still work under Slint's event loop
- [ ] (1b-i) Clicking the overlay does not steal keyboard focus
- [ ] (1b-i) Dropping a file onto the overlay loads it
- [ ] (1b-ii) HUD and cursor auto-hide after 2s, `time-pos` repaints stop while hidden, and the correct time shows immediately when it reappears
- [ ] (1b-ii) Click, double-click, and right-click on empty video behave as specified; a quick double-click never starts a drag; dragging empty video while maximized cleanly unmaximizes; and the HUD doesn't stay in a pressed/hover state after a drag-move
- [ ] (1b-ii) Clicking HUD controls does not steal keyboard focus

---

# Future Phases (Interface Awareness Only. Do NOT implement or add crates)

- **Phase 2:** Full custom HUD, native Win32 Picture-in-Picture (always-on-top, exact geometry restore), display-sleep prevention (`SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED)` during active playback), SQLite (`rusqlite`, WAL) watch history and preferences.
- **Phase 3:** QuickJS (`rquickjs`) plugin runtime on its own dedicated thread (the runtime is not `Send`), exposing `player.*`, `ui.*`, `keys.*`, `storage.*`, with hot-reload from a `plugins/` folder.
- **Phase 4:** `yt-dlp` streaming integration (`tokio` subprocesses), quality/track picker, clipboard paste, seekbar thumbnail previews.

---

# Immediate Action

Execute **Phase 0 only**: confirm the environment, report crates and the version-resolution method, outline every approach listed there, give the 1b preview comparison, the API feasibility report, and the drag-and-drop decision, and wait for my "go". Write no code yet.
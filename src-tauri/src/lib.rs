// Public so `examples/` can drive the real sampling path when diagnosing
// rate-smoothness regressions.
pub mod monitor;
pub mod netproc;

use monitor::{MonitorState, SharedState};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::menu::{
    CheckMenuItem, CheckMenuItemBuilder, MenuBuilder, MenuItem, MenuItemBuilder, Submenu,
    SubmenuBuilder,
};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, RunEvent, State, WebviewWindow,
    WindowEvent, Wry,
};
use tauri_plugin_autostart::ManagerExt;

/// How often both displays are sampled.
const SAMPLE_INTERVAL: Duration = Duration::from_millis(1000);

/// Compact logical size of the main widget. We strip `WS_CAPTION` / `WS_SYSMENU`
/// on Windows (making it a `WS_POPUP` widget) so Windows never clamps the width
/// up to `SM_CXMIN` (131-136 logical px).
/// Width 100 matches CSS: border(2) + padding(14) + arrow(12) + gap(4) +
/// value(36, fits "999.9" @ 13px) + gap(4) + unit(28, fits "MB/s" @ 11px).
/// Height 52 matches CSS: border(2) + padding(10) + rows(19 + 2 + 19).
const MAIN_LOGICAL_W: f64 = 100.0;
const MAIN_LOGICAL_H: f64 = 52.0;
const DETAIL_LOGICAL_W: f64 = 230.0;
const DETAIL_DEFAULT_H: f64 = 120.0;
const FULLSCREEN_POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
struct WindowPos {
    x: i32,
    y: i32,
}

/// Persisted main-window position (physical pixels) with debounced saving.
struct WindowPosStore {
    path: Option<PathBuf>,
    latest: Mutex<Option<WindowPos>>,
    restored: AtomicBool,
    save_gen: AtomicU64,
}

/// Last known logical size of the detail popup, so `show_detail` can size it
/// accurately for the main widget's monitor DPI before showing it.
struct DetailSize(Mutex<(f64, f64)>);

/// Visibility & fullscreen auto-hide state.
/// Tracking `user_hidden` separately from `auto_hidden` ensures leaving a
/// fullscreen game or video never overrides a manual tray "Hide".
struct FullscreenState {
    enabled: AtomicBool,
    user_hidden: AtomicBool,
    auto_hidden: AtomicBool,
}

/// Remove `WS_CAPTION`, `WS_SYSMENU`, `WS_THICKFRAME`, and min/max box flags
/// from the widget window and mark it `WS_POPUP` so Windows does not enforce
/// `SM_CXMIN` (minimum caption width of ~131-136 logical px).
fn make_borderless_popup(w: &WebviewWindow) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongW, SetWindowLongW, SetWindowPos, GWL_STYLE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_CAPTION, WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
        WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
    };

    let Ok(raw) = w.hwnd() else {
        return;
    };
    let hwnd = HWND(raw.0);
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let strip = WS_CAPTION.0 | WS_SYSMENU.0 | WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0;
        let new_style = (style & !strip) | WS_POPUP.0;
        if new_style != style {
            SetWindowLongW(hwnd, GWL_STYLE, new_style as i32);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

/// Returns true when a foreign foreground window is running fullscreen on the
/// same monitor as `main_hwnd` (covering borderless/exclusive games and video
/// players while ignoring desktop, taskbar, and normal maximized windows).
fn is_foreground_fullscreen(main_hwnd_raw: *mut core::ffi::c_void) -> bool {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, IsZoomed,
    };

    let main_hwnd = HWND(main_hwnd_raw);
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return false;
        }
        let mut fg_pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut fg_pid));
        if fg_pid == std::process::id() {
            return false;
        }
        if !IsWindowVisible(fg).as_bool() || IsIconic(fg).as_bool() {
            return false;
        }

        // Ignore desktop and taskbar shell surfaces.
        let mut class_buf = [0u16; 64];
        let len = GetClassNameW(fg, &mut class_buf) as usize;
        if len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..len]);
            if matches!(
                class_name.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                return false;
            }
        }

        // Only hide when the fullscreen window occupies the widget's monitor.
        let main_mon = MonitorFromWindow(main_hwnd, MONITOR_DEFAULTTONEAREST);
        let fg_mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        if main_mon.0.is_null() || main_mon != fg_mon {
            return false;
        }

        // Direct3D exclusive fullscreen games.
        if let Ok(state) = SHQueryUserNotificationState() {
            if state == QUNS_RUNNING_D3D_FULL_SCREEN {
                return true;
            }
        }

        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(main_mon, &mut mi).as_bool() {
            return false;
        }
        let rc_mon = mi.rcMonitor;
        let rc_work = mi.rcWork;

        let mut fg_rect = RECT::default();
        if GetWindowRect(fg, &mut fg_rect).is_err() {
            return false;
        }

        let covers_monitor = fg_rect.left <= rc_mon.left + 1
            && fg_rect.top <= rc_mon.top + 1
            && fg_rect.right >= rc_mon.right - 1
            && fg_rect.bottom >= rc_mon.bottom - 1;
        if !covers_monitor {
            return false;
        }

        // If the taskbar is auto-hidden, a normal maximized window also fills
        // rcMonitor — distinguish it by checking IsZoomed.
        let work_fills_monitor = rc_work.left <= rc_mon.left + 2
            && rc_work.top <= rc_mon.top + 2
            && rc_work.right >= rc_mon.right - 2
            && rc_work.bottom >= rc_mon.bottom - 2;
        if work_fills_monitor && IsZoomed(fg).as_bool() {
            return false;
        }

        true
    }
}

/// Poll the foreground window lightly and auto-hide/restore the widget when a
/// fullscreen game or video covers the widget's monitor.
fn spawn_fullscreen_watcher(app: AppHandle) {
    std::thread::Builder::new()
        .name("fullscreen-watch".into())
        .spawn(move || loop {
            std::thread::sleep(FULLSCREEN_POLL_INTERVAL);

            let Some(fs) = app.try_state::<FullscreenState>() else {
                continue;
            };
            if !fs.enabled.load(Ordering::Relaxed) {
                if fs.auto_hidden.swap(false, Ordering::AcqRel)
                    && !fs.user_hidden.load(Ordering::Acquire)
                {
                    let app_main = app.clone();
                    let _ = app.run_on_main_thread(move || {
                        if let Some(w) = app_main.get_webview_window("main") {
                            let _ = w.show();
                        }
                    });
                }
                continue;
            }
            if fs.user_hidden.load(Ordering::Acquire) {
                continue;
            }

            let Some(main) = app.get_webview_window("main") else {
                continue;
            };
            let Ok(raw_hwnd) = main.hwnd() else {
                continue;
            };
            let fullscreen = is_foreground_fullscreen(raw_hwnd.0);
            let was_auto_hidden = fs.auto_hidden.load(Ordering::Acquire);

            if fullscreen && !was_auto_hidden {
                fs.auto_hidden.store(true, Ordering::Release);
                let app_main = app.clone();
                let _ = app.run_on_main_thread(move || {
                    if let Some(d) = app_main.get_webview_window("detail") {
                        let _ = d.hide();
                    }
                    if let Some(w) = app_main.get_webview_window("main") {
                        let _ = w.hide();
                    }
                });
            } else if !fullscreen && was_auto_hidden {
                fs.auto_hidden.store(false, Ordering::Release);
                let app_main = app.clone();
                let _ = app.run_on_main_thread(move || {
                    let still_user_hidden = app_main
                        .try_state::<FullscreenState>()
                        .map(|s| s.user_hidden.load(Ordering::Acquire))
                        .unwrap_or(false);
                    if !still_user_hidden {
                        if let Some(w) = app_main.get_webview_window("main") {
                            let _ = w.show();
                        }
                    }
                });
            }
        })
        .ok();
}

fn is_valid_window_pos(pos: PhysicalPosition<i32>) -> bool {
    pos.x > -10_000 && pos.y > -10_000
}

fn load_window_pos(path: &Path) -> Option<WindowPos> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<WindowPos>(&text).ok()
}

fn write_window_pos(path: &Path, pos: WindowPos) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(json) = serde_json::to_string(&pos) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, json.as_bytes()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    } else {
        let _ = std::fs::write(path, json.as_bytes());
    }
}

/// Record the main window position and flush it to disk after a short debounce
/// so dragging doesn't spam disk writes.
fn schedule_save_window_pos(app: &AppHandle, pos: PhysicalPosition<i32>) {
    if !is_valid_window_pos(pos) {
        return;
    }
    let Some(store) = app.try_state::<WindowPosStore>() else {
        return;
    };
    if !store.restored.load(Ordering::Relaxed) {
        return;
    }
    let Some(path) = store.path.clone() else {
        return;
    };
    let wp = WindowPos { x: pos.x, y: pos.y };
    *store.latest.lock().unwrap() = Some(wp);
    let my_gen = store.save_gen.fetch_add(1, Ordering::AcqRel) + 1;

    let app_handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let Some(store) = app_handle.try_state::<WindowPosStore>() else {
            return;
        };
        if store.save_gen.load(Ordering::Acquire) == my_gen {
            write_window_pos(&path, wp);
        }
    });
}

/// Synchronously persist the current (or last recorded) main-window position.
fn flush_window_pos(app: &AppHandle) {
    let Some(store) = app.try_state::<WindowPosStore>() else {
        return;
    };
    let Some(path) = store.path.clone() else {
        return;
    };
    let current = app.get_webview_window("main").and_then(|w| {
        if w.is_visible().unwrap_or(false) {
            w.outer_position()
                .ok()
                .filter(|p| is_valid_window_pos(*p))
                .map(|p| WindowPos { x: p.x, y: p.y })
        } else {
            None
        }
    });
    let pos = current.or_else(|| *store.latest.lock().unwrap());
    if let Some(wp) = pos {
        *store.latest.lock().unwrap() = Some(wp);
        write_window_pos(&path, wp);
    }
}

/// Squared distance from point `(px, py)` to rect `[rx, rx+rw] x [ry, ry+rh]`.
fn dist_sq_to_rect(px: i64, py: i64, rx: i64, ry: i64, rw: i64, rh: i64) -> i64 {
    let cx = px.clamp(rx, rx + rw);
    let cy = py.clamp(ry, ry + rh);
    let dx = px - cx;
    let dy = py - cy;
    dx * dx + dy * dy
}

/// Clamp a saved physical position into the best matching monitor's work area
/// (so an unplugged monitor never leaves the widget stranded off-screen), and
/// return the clamped position plus that monitor's scale factor.
fn resolve_restored_pos(w: &WebviewWindow, saved: WindowPos) -> (PhysicalPosition<i32>, f64) {
    let monitors = w.available_monitors().unwrap_or_default();
    if monitors.is_empty() {
        let scale = w.scale_factor().unwrap_or(1.0);
        return (PhysicalPosition::new(saved.x, saved.y), scale);
    }

    let best = monitors
        .iter()
        .min_by_key(|m| {
            let wa = m.work_area();
            let scale = m.scale_factor();
            let win_w = (MAIN_LOGICAL_W * scale).round() as i64;
            let win_h = (MAIN_LOGICAL_H * scale).round() as i64;
            // Center of the saved widget rect.
            let cx = saved.x as i64 + win_w / 2;
            let cy = saved.y as i64 + win_h / 2;
            dist_sq_to_rect(
                cx,
                cy,
                wa.position.x as i64,
                wa.position.y as i64,
                wa.size.width as i64,
                wa.size.height as i64,
            )
        })
        .unwrap();

    let wa = best.work_area();
    let scale = best.scale_factor();
    let win_w = (MAIN_LOGICAL_W * scale).round() as i32;
    let win_h = (MAIN_LOGICAL_H * scale).round() as i32;
    let max_x = (wa.position.x + wa.size.width as i32 - win_w).max(wa.position.x);
    let max_y = (wa.position.y + wa.size.height as i32 - win_h).max(wa.position.y);
    let x = saved.x.clamp(wa.position.x, max_x);
    let y = saved.y.clamp(wa.position.y, max_y);
    (PhysicalPosition::new(x, y), scale)
}

/// Enforce the main widget's exact physical size for `scale` so its aspect
/// ratio never drifts across monitors or DPI changes.
fn enforce_main_size(w: &WebviewWindow, scale: f64) {
    let target = PhysicalSize::new(
        (MAIN_LOGICAL_W * scale).round() as u32,
        (MAIN_LOGICAL_H * scale).round() as u32,
    );
    if w.outer_size().ok() != Some(target) {
        let _ = w.set_size(target);
    }
}

/// Sample on a Rust-owned cadence and push the results to both windows.
///
/// The frontend used to drive this with `setTimeout`, but Chromium throttles
/// timers in windows that are unfocused (the widget) or hidden (the popup, most
/// of the time) and then fires the backlog in a burst. Byte deltas landed in
/// clumps, so the reading alternated between near-zero and a multi-second spike.
/// Sampling here keeps the interval steady, and `MonitorState` divides each
/// delta by the interval actually measured, so any residual jitter cancels out.
fn spawn_sampler(app: AppHandle) {
    std::thread::Builder::new()
        .name("sampler".into())
        .spawn(move || loop {
            // Absolute deadlines: a sample that runs long (the process scan can
            // take hundreds of ms) must not push the whole cadence back.
            let deadline = Instant::now() + SAMPLE_INTERVAL;

            let stats = app.state::<SharedState>().lock().unwrap().refresh_net();
            let _ = app.emit("net-stats", stats);

            let procs = app
                .state::<SharedState>()
                .lock()
                .unwrap()
                .refresh_net_processes();
            let _ = app.emit("net-procs", procs);

            // Floor the sleep so a sample that overruns the interval can't turn
            // this into a busy loop.
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.max(Duration::from_millis(100)));
        })
        .ok();
}

#[tauri::command]
fn set_interface(name: String, state: State<'_, SharedState>) {
    state.lock().unwrap().set_interface(name);
}

/// Include or exclude traffic that never reached a NIC. Called by the frontend
/// on startup to restore the persisted choice (and so the tray tick matches),
/// and by the tray entry itself.
#[tauri::command]
fn set_include_loopback(app: AppHandle, enabled: bool) {
    app.state::<SharedState>()
        .lock()
        .unwrap()
        .set_include_loopback(enabled);
    if let Some(ui) = app.try_state::<TrayUi>() {
        let _ = ui.loopback.set_checked(enabled);
    }
}

/// Enable or disable auto-hiding during fullscreen games and videos. Called by
/// the frontend on startup to restore the persisted preference and sync the
/// tray tick.
#[tauri::command]
fn set_auto_hide_fullscreen(app: AppHandle, enabled: bool) {
    if let Some(fs) = app.try_state::<FullscreenState>() {
        fs.enabled.store(enabled, Ordering::Release);
        if !enabled
            && fs.auto_hidden.swap(false, Ordering::AcqRel)
            && !fs.user_hidden.load(Ordering::Acquire)
        {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
            }
        }
    }
    if let Some(ui) = app.try_state::<TrayUi>() {
        let _ = ui.auto_hide.set_checked(enabled);
    }
}

/// Position the detail popup adjacent to the main widget, picking the side with
/// room so a corner-docked widget still shows its panel fully on-screen.
/// `panel_w`/`panel_h` are physical pixels.
fn place_detail_window(app: &AppHandle, panel_w: i32, panel_h: i32) {
    let (Some(detail), Some(main)) =
        (app.get_webview_window("detail"), app.get_webview_window("main"))
    else {
        return;
    };
    let (Ok(mpos), Ok(msize)) = (main.outer_position(), main.outer_size()) else {
        return;
    };
    let scale = main.scale_factor().unwrap_or(1.0);
    let gap = (4.0 * scale).round() as i32;

    // Work area excludes the taskbar; fall back to a generous rect.
    let (wx, wy, ww, wh) = match main.current_monitor() {
        Ok(Some(m)) => {
            let wa = m.work_area();
            (wa.position.x, wa.position.y, wa.size.width as i32, wa.size.height as i32)
        }
        _ => (mpos.x, mpos.y, 1 << 20, 1 << 20),
    };
    let (work_right, work_bottom) = (wx + ww, wy + wh);
    let main_h = msize.height as i32;

    // Vertical: fit below if it fits, else above, else whichever side is roomier.
    let space_below = work_bottom - (mpos.y + main_h) - gap;
    let space_above = mpos.y - wy - gap;
    let open_below = if panel_h <= space_below {
        true
    } else if panel_h <= space_above {
        false
    } else {
        space_below >= space_above
    };
    let y = if open_below {
        mpos.y + main_h + gap
    } else {
        mpos.y - panel_h - gap
    }
    .clamp(wy, (work_bottom - panel_h).max(wy));

    // Horizontal: align the panel's left edge with the widget, then pull it back
    // on-screen if it spills past either work-area edge.
    let mut x = mpos.x;
    if x + panel_w > work_right {
        x = work_right - panel_w;
    }
    x = x.clamp(wx, (work_right - panel_w).max(wx));

    // Move onto the target monitor first so any WM_DPICHANGED fires before we
    // enforce the exact physical size for the main widget's monitor DPI.
    let _ = detail.set_position(PhysicalPosition::new(x, y));
    let target_size = PhysicalSize::new(panel_w.max(1) as u32, panel_h.max(1) as u32);
    if detail.outer_size().ok() != Some(target_size) {
        let _ = detail.set_size(target_size);
    }
}

/// Show the detail popup, sized and positioned for the main widget's monitor
/// DPI so it never flashes at the wrong scale on mixed-DPI setups.
#[tauri::command]
fn show_detail(app: AppHandle) {
    let Some(main) = app.get_webview_window("main") else { return };
    if !main.is_visible().unwrap_or(false) {
        return;
    }
    let Some(detail) = app.get_webview_window("detail") else { return };
    let (logical_w, logical_h) = app
        .try_state::<DetailSize>()
        .map(|s| *s.0.lock().unwrap())
        .unwrap_or((DETAIL_LOGICAL_W, DETAIL_DEFAULT_H));
    let scale = app
        .get_webview_window("main")
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    place_detail_window(
        &app,
        (logical_w * scale).round() as i32,
        (logical_h * scale).round() as i32,
    );
    let _ = detail.set_ignore_cursor_events(true);
    let _ = detail.show();
}

/// Resize and reposition the detail popup for its current content size (logical
/// pixels) using the main widget's monitor DPI.
#[tauri::command]
fn place_detail(app: AppHandle, width: f64, height: f64) {
    if let Some(s) = app.try_state::<DetailSize>() {
        *s.0.lock().unwrap() = (width, height);
    }
    let scale = app
        .get_webview_window("main")
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    place_detail_window(&app, (width * scale).round() as i32, (height * scale).round() as i32);
}

#[tauri::command]
fn hide_detail(app: AppHandle) {
    if let Some(detail) = app.get_webview_window("detail") {
        let _ = detail.hide();
    }
}

/// Whether this process has an elevated (Administrator) token.
fn is_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

/// Relaunch the current executable elevated (UAC), then exit this instance.
/// Uses ShellExecuteW("runas") so the elevated process is created by the system
/// UAC service — it survives this process exiting (unlike a spawned child, which
/// WebView2's job object would kill when we exit).
fn relaunch_as_admin(app: &AppHandle) {
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    if let Ok(exe) = std::env::current_exe() {
        let file = HSTRING::from(exe.as_os_str());
        unsafe {
            ShellExecuteW(
                None,
                w!("runas"),
                PCWSTR(file.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
        app.exit(0);
    }
}

/// Show a native "About" dialog with author, version and repository. Runs on
/// its own thread so the modal box doesn't block the tray event loop.
fn show_about(en: bool) {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};

    let (title, body) = if en {
        (
            "About trafmon".to_string(),
            format!(
                "trafmon  v{}\n\nAuthor: Schweik7\nRepository: https://github.com/Schweik7/trafmon",
                env!("CARGO_PKG_VERSION")
            ),
        )
    } else {
        (
            "关于 trafmon".to_string(),
            format!(
                "trafmon  v{}\n\n作者：Schweik7\n仓库：https://github.com/Schweik7/trafmon",
                env!("CARGO_PKG_VERSION")
            ),
        )
    };

    std::thread::spawn(move || {
        let title = HSTRING::from(title);
        let body = HSTRING::from(body);
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(body.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    });
}

/// Tray menu handles plus the current language, so the labels can be re-titled
/// live when the user switches language (and so the About box matches).
struct TrayUi {
    toggle: MenuItem<Wry>,
    theme: MenuItem<Wry>,
    about: MenuItem<Wry>,
    quit: MenuItem<Wry>,
    /// Always present. Label depends on `is_elevated`: when not elevated, prompts
    /// the user to relaunch as admin; when elevated, offers a plain restart
    /// (useful when the long-running ETW session degrades).
    relaunch: MenuItem<Wry>,
    is_elevated: bool,
    nic: Submenu<Wry>,
    opacity: Submenu<Wry>,
    language: Submenu<Wry>,
    lang_zh: CheckMenuItem<Wry>,
    lang_en: CheckMenuItem<Wry>,
    autostart: CheckMenuItem<Wry>,
    loopback: CheckMenuItem<Wry>,
    auto_hide: CheckMenuItem<Wry>,
    is_en: AtomicBool,
}

/// Re-title every translatable tray label for the chosen language and tick the
/// matching language entry.
fn apply_language(ui: &TrayUi, en: bool) {
    let _ = ui
        .toggle
        .set_text(if en { "Show / Hide" } else { "显示 / 隐藏" });
    let _ = ui
        .theme
        .set_text(if en { "Toggle theme" } else { "切换主题" });
    let _ = ui.about.set_text(if en { "About" } else { "关于" });
    let _ = ui.quit.set_text(if en { "Quit" } else { "退出" });
    let _ = ui.relaunch.set_text(match (ui.is_elevated, en) {
        (false, false) => "显示详情（需以管理员身份运行）",
        (false, true) => "Show details (run as Administrator)",
        (true, false) => "重启程序",
        (true, true) => "Restart",
    });
    let _ = ui.nic.set_text(if en { "Network card" } else { "网卡" });
    let _ = ui.opacity.set_text(if en { "Opacity" } else { "不透明度" });
    let _ = ui.language.set_text(if en { "Language" } else { "语言" });
    let _ = ui.autostart.set_text(if en {
        "Launch at startup"
    } else {
        "开机启动"
    });
    let _ = ui.loopback.set_text(if en {
        "Count loopback traffic"
    } else {
        "计入本地回环流量"
    });
    let _ = ui.auto_hide.set_text(if en {
        "Auto-hide in fullscreen"
    } else {
        "全屏时自动隐藏"
    });
    let _ = ui.lang_zh.set_checked(!en);
    let _ = ui.lang_en.set_checked(en);
    ui.is_en.store(en, Ordering::Relaxed);
}

/// Set the UI language. Called by the frontend on startup (to sync the tray with
/// the persisted preference) and whenever the language entry is clicked.
#[tauri::command]
fn set_language(app: AppHandle, lang: String) {
    if let Some(ui) = app.try_state::<TrayUi>() {
        apply_language(ui.inner(), lang == "en");
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_autostart::Builder::new().build())
        .manage(Mutex::new(MonitorState::new()) as SharedState)
        .manage(DetailSize(Mutex::new((DETAIL_LOGICAL_W, DETAIL_DEFAULT_H))))
        .manage(FullscreenState {
            enabled: AtomicBool::new(true),
            user_hidden: AtomicBool::new(false),
            auto_hidden: AtomicBool::new(false),
        })
        .invoke_handler(tauri::generate_handler![
            set_interface,
            set_include_loopback,
            set_auto_hide_fullscreen,
            show_detail,
            hide_detail,
            place_detail,
            set_language,
        ])
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            match event {
                WindowEvent::Moved(pos) => {
                    if window.is_visible().unwrap_or(false) {
                        schedule_save_window_pos(window.app_handle(), *pos);
                    }
                }
                WindowEvent::ScaleFactorChanged { .. } => {
                    // Defer slightly so Win32 finishes applying WM_DPICHANGED
                    // before we correct any aspect-ratio drift.
                    let app = window.app_handle().clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(20));
                        let app_main = app.clone();
                        let _ = app.run_on_main_thread(move || {
                            if let Some(w) = app_main.get_webview_window("main") {
                                if let Ok(scale) = w.scale_factor() {
                                    enforce_main_size(&w, scale);
                                }
                            }
                        });
                    });
                }
                _ => {}
            }
        })
        .setup(|app| {
            // Initialize window-position persistence and restore saved spot.
            let state_path = app
                .path()
                .app_config_dir()
                .ok()
                .map(|d| d.join("window-state.json"));
            let saved_pos = state_path.as_deref().and_then(load_window_pos);
            app.manage(WindowPosStore {
                path: state_path,
                latest: Mutex::new(saved_pos),
                restored: AtomicBool::new(false),
                save_gen: AtomicU64::new(0),
            });

            if let Some(main) = app.get_webview_window("main") {
                // Convert to a borderless WS_POPUP window before sizing so
                // Windows does not clamp width up to SM_CXMIN.
                make_borderless_popup(&main);
                if let Some(saved) = saved_pos {
                    let (pos, target_scale) = resolve_restored_pos(&main, saved);
                    let _ = main.set_position(pos);
                    enforce_main_size(&main, target_scale);
                } else if let Ok(scale) = main.scale_factor() {
                    enforce_main_size(&main, scale);
                }
                if let Some(store) = app.try_state::<WindowPosStore>() {
                    store.restored.store(true, Ordering::Release);
                }
            }

            // Snapshot interfaces for the tray submenu.
            let (ifaces, current) = {
                let st = app.state::<SharedState>();
                let g = st.lock().unwrap();
                (g.interface_list(), g.current_interface())
            };

            let elevated = is_elevated();

            let toggle = MenuItemBuilder::with_id("toggle", "显示 / 隐藏").build(app)?;
            let theme = MenuItemBuilder::with_id("theme", "切换主题").build(app)?;
            let about = MenuItemBuilder::with_id("about", "关于").build(app)?;
            let quit = MenuItemBuilder::with_id("quit", "退出").build(app)?;
            // Always present. Non-elevated: relaunches via UAC so per-process
            // speed works. Elevated: plain restart, useful when the long-running
            // ETW session stops emitting events (see `relaunch_as_admin`:
            // ShellExecuteW("runas") from an already-elevated process re-launches
            // elevated without an extra UAC prompt).
            let relaunch_label = if elevated {
                "重启程序"
            } else {
                "显示详情（需以管理员身份运行）"
            };
            let relaunch = MenuItemBuilder::with_id("relaunch", relaunch_label).build(app)?;

            // Network-card submenu (checkable, current one ticked).
            let mut nic_items = Vec::new();
            for name in &ifaces {
                let it = CheckMenuItemBuilder::with_id(format!("nic:{name}"), name)
                    .checked(name == &current)
                    .build(app)?;
                nic_items.push(it);
            }
            let mut nic_builder = SubmenuBuilder::new(app, "网卡");
            for it in &nic_items {
                nic_builder = nic_builder.item(it);
            }
            let nic_menu = nic_builder.build()?;

            // Opacity submenu.
            let levels = [
                ("opacity:100", "100%", true),
                ("opacity:85", "85%", false),
                ("opacity:70", "70%", false),
                ("opacity:50", "50%", false),
            ];
            let mut op_items = Vec::new();
            for (id, label, checked) in levels {
                op_items.push(
                    CheckMenuItemBuilder::with_id(id, label)
                        .checked(checked)
                        .build(app)?,
                );
            }
            let mut op_builder = SubmenuBuilder::new(app, "不透明度");
            for it in &op_items {
                op_builder = op_builder.item(it);
            }
            let opacity_menu = op_builder.build()?;

            // Language submenu (default 中文; the frontend re-syncs on startup
            // from its persisted preference).
            let lang_zh = CheckMenuItemBuilder::with_id("lang:zh", "中文")
                .checked(true)
                .build(app)?;
            let lang_en = CheckMenuItemBuilder::with_id("lang:en", "English")
                .checked(false)
                .build(app)?;
            let lang_menu = SubmenuBuilder::new(app, "语言")
                .item(&lang_zh)
                .item(&lang_en)
                .build()?;

            // Auto-start at boot. Reflects the current HKCU Run entry.
            let autostart_enabled = app.autolaunch().is_enabled().unwrap_or(false);
            let autostart = CheckMenuItemBuilder::with_id("autostart", "开机启动")
                .checked(autostart_enabled)
                .build(app)?;

            // Off by default; the frontend restores the persisted choice on
            // startup via `set_include_loopback`.
            let loopback = CheckMenuItemBuilder::with_id("loopback", "计入本地回环流量")
                .checked(false)
                .build(app)?;

            // On by default; hides the widget while games or fullscreen videos
            // occupy its monitor.
            let auto_hide = CheckMenuItemBuilder::with_id("auto_hide", "全屏时自动隐藏")
                .checked(true)
                .build(app)?;

            let menu = MenuBuilder::new(app)
                .item(&toggle)
                .item(&nic_menu)
                .item(&opacity_menu)
                .item(&theme)
                .item(&lang_menu)
                .item(&autostart)
                .item(&auto_hide)
                .item(&loopback)
                .separator()
                .item(&relaunch)
                .separator()
                .item(&about)
                .item(&quit)
                .build()?;

            app.manage(TrayUi {
                toggle: toggle.clone(),
                theme: theme.clone(),
                about: about.clone(),
                quit: quit.clone(),
                relaunch: relaunch.clone(),
                is_elevated: elevated,
                nic: nic_menu.clone(),
                opacity: opacity_menu.clone(),
                language: lang_menu.clone(),
                lang_zh: lang_zh.clone(),
                lang_en: lang_en.clone(),
                autostart: autostart.clone(),
                loopback: loopback.clone(),
                auto_hide: auto_hide.clone(),
                is_en: AtomicBool::new(false),
            });

            let nic_cb = nic_items.clone();
            let op_cb = op_items.clone();

            TrayIconBuilder::new()
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("trafmon")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, event| {
                    let id = event.id().as_ref();
                    if id == "quit" {
                        flush_window_pos(app);
                        app.exit(0);
                    } else if id == "about" {
                        let en = app
                            .try_state::<TrayUi>()
                            .map(|ui| ui.is_en.load(Ordering::Relaxed))
                            .unwrap_or(false);
                        show_about(en);
                    } else if id == "lang:zh" || id == "lang:en" {
                        let en = id == "lang:en";
                        if let Some(ui) = app.try_state::<TrayUi>() {
                            apply_language(ui.inner(), en);
                        }
                        let _ = app.emit("set-lang", if en { "en" } else { "zh" });
                    } else if id == "autostart" {
                        let mgr = app.autolaunch();
                        let target = !mgr.is_enabled().unwrap_or(false);
                        let _ = if target {
                            mgr.enable()
                        } else {
                            mgr.disable()
                        };
                        if let Some(ui) = app.try_state::<TrayUi>() {
                            let _ = ui
                                .autostart
                                .set_checked(mgr.is_enabled().unwrap_or(target));
                        }
                    } else if id == "loopback" {
                        // The tick was toggled by the click itself; follow it.
                        let enabled = app
                            .try_state::<TrayUi>()
                            .and_then(|ui| ui.loopback.is_checked().ok())
                            .unwrap_or(false);
                        app.state::<SharedState>()
                            .lock()
                            .unwrap()
                            .set_include_loopback(enabled);
                        let _ = app.emit("set-loopback", enabled);
                    } else if id == "auto_hide" {
                        let enabled = app
                            .try_state::<TrayUi>()
                            .and_then(|ui| ui.auto_hide.is_checked().ok())
                            .unwrap_or(true);
                        if let Some(fs) = app.try_state::<FullscreenState>() {
                            fs.enabled.store(enabled, Ordering::Release);
                            if !enabled
                                && fs.auto_hidden.swap(false, Ordering::AcqRel)
                                && !fs.user_hidden.load(Ordering::Acquire)
                            {
                                if let Some(w) = app.get_webview_window("main") {
                                    let _ = w.show();
                                }
                            }
                        }
                        let _ = app.emit("set-auto-hide", enabled);
                    } else if id == "relaunch" {
                        flush_window_pos(app);
                        relaunch_as_admin(app);
                    } else if id == "toggle" {
                        if let Some(w) = app.get_webview_window("main") {
                            if w.is_visible().unwrap_or(true) {
                                if let Some(fs) = app.try_state::<FullscreenState>() {
                                    fs.user_hidden.store(true, Ordering::Release);
                                    fs.auto_hidden.store(false, Ordering::Release);
                                }
                                if let Some(d) = app.get_webview_window("detail") {
                                    let _ = d.hide();
                                }
                                let _ = w.hide();
                            } else {
                                if let Some(fs) = app.try_state::<FullscreenState>() {
                                    fs.user_hidden.store(false, Ordering::Release);
                                    fs.auto_hidden.store(false, Ordering::Release);
                                }
                                let _ = w.show();
                                let _ = w.set_focus();
                            }
                        }
                    } else if id == "theme" {
                        let _ = app.emit("toggle-theme", ());
                    } else if let Some(name) = id.strip_prefix("nic:") {
                        app.state::<SharedState>()
                            .lock()
                            .unwrap()
                            .set_interface(name.to_string());
                        for it in &nic_cb {
                            let _ = it.set_checked(it.id().as_ref() == id);
                        }
                    } else if let Some(pct) = id.strip_prefix("opacity:") {
                        if let Ok(p) = pct.parse::<f64>() {
                            let _ = app.emit("set-opacity", p / 100.0);
                            for it in &op_cb {
                                let _ = it.set_checked(it.id().as_ref() == id);
                            }
                        }
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(fs) = app.try_state::<FullscreenState>() {
                            fs.user_hidden.store(false, Ordering::Release);
                            fs.auto_hidden.store(false, Ordering::Release);
                        }
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                })
                .build(app)?;

            spawn_sampler(app.handle().clone());
            spawn_fullscreen_watcher(app.handle().clone());

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|app_handle, event| {
        if let RunEvent::Exit = event {
            flush_window_pos(app_handle);
        }
    });
}

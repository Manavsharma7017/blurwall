//! blurwall — blurs the desktop wallpaper while app windows are open.
//!
//! main.rs owns: logging macro, shared message/timer ids, single-instance mutex, the hidden
//! top-level controller window (NOT HWND_MESSAGE — it must receive broadcasts), the tray icon and
//! its menu, app state, and the message loop. See docs/architecture.md.
//!
//! Controller responsibilities:
//! - startup: mutex "Local\\blurwall-single-instance" (exit quietly if it already exists),
//!   Config::load, register TaskbarCreated (RegisterWindowMessageW), create controller window,
//!   add tray icon (NIF_MESSAGE|NIF_ICON|NIF_TIP, uCallbackMessage = WM_APP_TRAY, custom
//!   icon from resources (id 1 enabled / 2 disabled, LoadIconMetric), tip "blurwall"), attach (desktop::find_target + overlay::create),
//!   overlay::set_animation, install detect hooks, request a frame (wallpaper::spawn_build), evaluate once.
//! - WM_APP_TRAY: left click (WM_LBUTTONUP) opens/focuses the settings window (settings.rs);
//!   WM_RBUTTONUP/WM_CONTEXTMENU: popup menu `✓ Enabled | Settings… | ── | Exit`
//!   (SetForegroundWindow before TrackPopupMenu, PostMessage WM_NULL after.) Blur mode, intensity,
//!   dim, animation and autostart live in the settings window, which calls `apply_settings`
//!   (save, re-evaluate, overlay::set_animation, debounced frame rebuild via TIMER_REBUILD).
//! - TIMER_DEBOUNCE: KillTimer, then apply(detect::evaluate(mode, own)).
//!   Effective visibility = enabled && result (None → keep last). overlay::set_visible.
//! - WM_APP_FRAME_READY: Box::from_raw the Frame; drop it if wParam generation < latest requested;
//!   else overlay::set_frame.
//! - WM_SETTINGCHANGE with wParam == SPI_SETDESKWALLPAPER → new frame request (+ reattach if
//!   !overlay::is_alive()).
//! - WM_DISPLAYCHANGE / WM_DPICHANGED → find_target again, overlay::reposition (or create if dead),
//!   new frame request.
//! - TaskbarCreated → re-add tray icon, find_target + overlay::create, new frame request,
//!   re-evaluate.
//! - Attach failure: log the error (desktop::find_target already dumped the tree); keep running;
//!   retry on the next display/settings/TaskbarCreated event.
//! - Exit (menu): drop Hooks, overlay::destroy, remove tray icon, DestroyWindow → PostQuitMessage.
//!   Also clean up on WM_ENDSESSION.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// Log to stderr in debug builds; compiled out in release.
macro_rules! log {
    ($($arg:tt)*) => {
        if cfg!(debug_assertions) {
            eprintln!("[blurwall] {}", format_args!($($arg)*));
        }
    };
}

mod autostart;
mod config;
mod desktop;
mod detect;
mod overlay;
mod settings;
mod wallpaper;

use std::cell::{Cell, RefCell};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::{LoadIconMetric, LIM_SMALL};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, NOTIFY_ICON_MESSAGE,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use config::{Animation, Config};

const ID_ENABLED: usize = 100;
const ID_SETTINGS: usize = 110;
const ID_EXIT: usize = 900;

/// Tray icon callback message.
pub const WM_APP_TRAY: u32 = WM_APP + 1;

/// Blur worker → controller: wParam = generation (u64 as usize), lParam = *mut wallpaper::Frame.
pub const WM_APP_FRAME_READY: u32 = WM_APP + 2;

/// Controller timer: debounce after window events.
pub const TIMER_DEBOUNCE: usize = 1;
pub const DEBOUNCE_MS: u32 = 100;
/// Overlay timer: fade/crossfade animation tick.
pub const TIMER_FADE: usize = 2;
pub const FADE_TICK_MS: u32 = 16;
/// Controller timer: debounced wallpaper rebuild after blur/dim slider changes.
pub const TIMER_REBUILD: usize = 3;
pub const REBUILD_MS: u32 = 150;

/// Number of blur levels built in Smooth mode (other modes build one).
const SMOOTH_LEVELS: usize = 5;

/// Resource ids of the tray icons (see blurwall.rc).
const ICON_ID: u16 = 1;
const ICON_DISABLED_ID: u16 = 2;

/// Tray icon id (NOTIFYICONDATAW::uID).
pub const TRAY_ID: u32 = 1;

struct App {
    config: Config,
    hooks: Option<detect::Hooks>,
    target: Option<desktop::Target>,
    controller: HWND,
    generation: u64,
    last_visible: bool,
    /// A fullscreen app is in front and `pause_fullscreen` is on: blur state is frozen.
    paused: bool,
    /// A frame was requested while paused; build it on resume.
    pending_frame: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
    static ICONS: Cell<(HICON, HICON)> = const { Cell::new((HICON(std::ptr::null_mut()), HICON(std::ptr::null_mut()))) };
    static CLEANED: Cell<bool> = const { Cell::new(false) };
}

/// Run `f` with the app state borrowed. Never call Win32 / overlay / desktop inside `f`.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn controller() -> Option<HWND> {
    with_app(|a| a.controller)
}

fn tray_data(hwnd: HWND, enabled: bool) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_APP_TRAY,
        ..Default::default()
    };
    let (on, off) = ICONS.with(|c| c.get());
    nid.hIcon = if enabled { on } else { off };
    let tip = if enabled {
        "blurwall"
    } else {
        "blurwall (disabled)"
    };
    for (i, c) in tip.encode_utf16().take(127).enumerate() {
        nid.szTip[i] = c;
    }
    nid
}

/// Load one icon resource at the small-icon size for the current DPI (falls back to the stock icon).
fn load_icon(hinstance: HINSTANCE, id: u16) -> HICON {
    // SAFETY: MAKEINTRESOURCE-style id; the returned handle is owned by us (destroyed in
    // `free_icons`).
    let r = unsafe {
        LoadIconMetric(
            Some(hinstance),
            PCWSTR(id as usize as *const u16),
            LIM_SMALL,
        )
    };
    match r {
        Ok(i) => i,
        Err(e) => {
            log!("LoadIconMetric({id}) failed: {e}");
            // SAFETY: stock icon load; shared handle (DestroyIcon on it is a harmless no-op failure).
            unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default()
        }
    }
}

fn free_icons() {
    let (a, b) = ICONS.with(|c| c.replace((HICON::default(), HICON::default())));
    for h in [a, b] {
        if !h.is_invalid() {
            // SAFETY: handle was loaded by us and is no longer referenced (callers re-set the tray icon after).
            let _ = unsafe { DestroyIcon(h) };
        }
    }
}

/// (Re)load both icons; the old ones are destroyed after the new ones are cached.
fn load_icons() {
    // SAFETY: null module name = current exe.
    let Ok(h) = (unsafe { GetModuleHandleW(None) }) else {
        return;
    };
    let hinstance = HINSTANCE(h.0);
    let new = (
        load_icon(hinstance, ICON_ID),
        load_icon(hinstance, ICON_DISABLED_ID),
    );
    let old = ICONS.with(|c| c.replace(new));
    for h in [old.0, old.1] {
        if !h.is_invalid() {
            // SAFETY: old handles were loaded by us; the tray is updated with the new ones next.
            let _ = unsafe { DestroyIcon(h) };
        }
    }
}

fn tray_op(op: NOTIFY_ICON_MESSAGE) {
    let Some((hwnd, enabled)) = with_app(|a| (a.controller, a.config.enabled)) else {
        return;
    };
    let nid = tray_data(hwnd, enabled);
    // SAFETY: nid is fully initialised and outlives the call.
    let ok = unsafe { Shell_NotifyIconW(op, &nid) };
    if !ok.as_bool() {
        log!("Shell_NotifyIconW failed");
    }
}

fn attach() {
    let screen = desktop::virtual_screen_rect();
    match desktop::find_target() {
        Ok(t) => {
            log!(
                "attaching ({:?} layout) parent={:?} below={:?}",
                t.layout,
                t.parent,
                t.insert_after
            );
            let same_parent = with_app(|a| a.target.as_ref().map(|o| o.parent == t.parent))
                .flatten()
                == Some(true);
            if overlay::is_alive() && same_parent {
                overlay::reposition(&t, screen);
            } else if let Err(e) = overlay::create(&t, screen) {
                log!("overlay::create failed: {e}");
            }
            with_app(|a| a.target = Some(t));
        }
        Err(e) => log!("find_target failed: {e}"),
    }
}

fn request_frame() {
    let Some((hwnd, generation, cfg)) = with_app(|a| {
        if a.paused {
            a.pending_frame = true;
            return None;
        }
        a.generation += 1;
        Some((a.controller, a.generation, a.config.clone()))
    })
    .flatten() else {
        return;
    };
    let levels = if cfg.animation == Animation::Smooth {
        SMOOTH_LEVELS
    } else {
        1
    };
    wallpaper::spawn_build(
        hwnd,
        generation,
        wallpaper::BuildParams {
            blur: cfg.blur,
            levels,
            dim: cfg.dim,
        },
    );
}

fn reevaluate() {
    let Some((mode, ignore, pause_fs)) = with_app(|a| {
        (
            a.config.mode,
            a.config.ignore.clone(),
            a.config.pause_fullscreen,
        )
    }) else {
        return;
    };
    if pause_fs && detect::fullscreen_app_active() {
        let newly = with_app(|a| !std::mem::replace(&mut a.paused, true)).unwrap_or(false);
        if newly {
            log!("paused (fullscreen app)");
        }
        return;
    }
    let resumed = with_app(|a| {
        if std::mem::replace(&mut a.paused, false) {
            Some(std::mem::replace(&mut a.pending_frame, false))
        } else {
            None
        }
    })
    .flatten();
    if let Some(pending) = resumed {
        log!("resumed");
        if pending {
            request_frame();
        }
    }
    let own = own_windows();
    let result = detect::evaluate(mode, &own, &ignore);
    let visible = with_app(|a| {
        if let Some(v) = result {
            a.last_visible = v;
        }
        a.config.enabled && a.last_visible
    });
    if let Some(v) = visible {
        overlay::set_visible(v);
    }
}

/// Our own windows (controller, overlay), excluded from detection.
pub fn own_windows() -> Vec<HWND> {
    let mut own = Vec::new();
    if let Some(c) = controller() {
        own.push(c);
    }
    if let Some(o) = overlay::hwnd() {
        own.push(o);
    }
    own
}

fn cleanup() {
    if CLEANED.with(|c| c.replace(true)) {
        return;
    }
    let hooks = with_app(|a| a.hooks.take()).flatten();
    drop(hooks);
    settings::close();
    save_config();
    overlay::destroy();
    tray_op(NIM_DELETE);
    free_icons();
    if let Some(h) = controller() {
        // SAFETY: destroying our own window from its own thread.
        let _ = unsafe { DestroyWindow(h) };
    }
}

fn save_config() {
    if let Some(c) = with_app(|a| a.config.clone()) {
        c.save();
    }
}

fn show_menu() {
    let Some((hwnd, cfg)) = with_app(|a| (a.controller, a.config.clone())) else {
        return;
    };
    // SAFETY: all handles are created here or owned by us; no app borrow is held.
    let cmd = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let flags = if cfg.enabled {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(menu, flags, ID_ENABLED, w!("Enabled"));
        let _ = AppendMenuW(menu, MF_STRING, ID_SETTINGS, w!("Settings…"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_EXIT, w!("Exit"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let r = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        r.0 as usize
    };
    handle_command(cmd);
}

fn toggle_enabled() {
    with_app(|a| a.config.enabled = !a.config.enabled);
    save_config();
    tray_op(NIM_MODIFY);
    reevaluate();
    settings::refresh();
}

fn handle_command(id: usize) {
    match id {
        ID_ENABLED => toggle_enabled(),
        ID_SETTINGS => {
            if let Some(h) = controller() {
                settings::open(h);
            }
        }
        ID_EXIT => cleanup(),
        _ => {}
    }
}

/// Current configuration (for the settings window).
pub fn current_config() -> Option<Config> {
    with_app(|a| a.config.clone())
}

/// Apply a new config from the settings window: save it; if enabled/mode changed → re-evaluate
/// and update the tray tip/icon; animation changed → overlay::set_animation + new frame;
/// blur or dim changed → (re)arm a 150 ms TIMER_REBUILD so slider drags don't spam rebuilds.
pub fn apply_settings(new: Config) {
    let Some((old, hwnd)) = with_app(|a| {
        let old = std::mem::replace(&mut a.config, new.clone());
        (old, a.controller)
    }) else {
        return;
    };
    let enabled_changed = old.enabled != new.enabled;
    let mode_changed = old.mode != new.mode;
    let anim_changed = old.animation != new.animation;
    let strength_changed = old.blur != new.blur || old.dim != new.dim;
    let ignore_changed = old.ignore != new.ignore;
    let pause_changed = old.pause_fullscreen != new.pause_fullscreen;
    if !(enabled_changed
        || mode_changed
        || anim_changed
        || strength_changed
        || ignore_changed
        || pause_changed)
    {
        return;
    }
    if strength_changed && !(enabled_changed || mode_changed || anim_changed) {
        // Saved when the rebuild timer fires (avoids a file write per slider tick).
    } else {
        save_config();
    }
    if enabled_changed {
        tray_op(NIM_MODIFY);
    }
    if enabled_changed || mode_changed || ignore_changed || pause_changed {
        reevaluate();
    }
    if anim_changed {
        overlay::set_animation(new.animation);
        request_frame();
    }
    if strength_changed {
        // SAFETY: (re)arming a timer on our own controller window.
        let _ = unsafe { SetTimer(Some(hwnd), TIMER_REBUILD, REBUILD_MS, None) };
    }
}

fn on_frame_ready(wparam: WPARAM, lparam: LPARAM) {
    let ptr = lparam.0 as *mut wallpaper::Frame;
    if ptr.is_null() {
        return;
    }
    // SAFETY: the worker sent ownership of a Box<Frame> via lParam; we free it exactly once here.
    let frame = unsafe { Box::from_raw(ptr) };
    let latest = with_app(|a| a.generation).unwrap_or(0);
    if (wparam.0 as u64) < latest {
        return; // stale; dropped
    }
    // Show it anyway (better than nothing), but if the virtual screen moved/resized since the
    // worker started (display change raced the build), ask for a frame that matches.
    let vs = desktop::virtual_screen_rect();
    let mismatched = frame.origin_x != vs.left
        || frame.origin_y != vs.top
        || frame.width as i32 != vs.right - vs.left
        || frame.height as i32 != vs.bottom - vs.top;
    log!(
        "frame {} ready: {}x{} at ({},{}){}",
        wparam.0,
        frame.width,
        frame.height,
        frame.origin_x,
        frame.origin_y,
        if mismatched {
            " — virtual screen changed, rebuilding"
        } else {
            ""
        }
    );
    overlay::set_frame(*frame);
    if mismatched {
        request_frame();
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let tb = TASKBAR_CREATED.with(|c| c.get());
    if tb != 0 && msg == tb {
        load_icons();
        tray_op(NIM_ADD);
        attach();
        request_frame();
        reevaluate();
        return LRESULT(0);
    }
    match msg {
        WM_APP_TRAY => {
            let ev = (lparam.0 as u32) & 0xFFFF;
            match ev {
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(),
                WM_LBUTTONUP => settings::open(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_DEBOUNCE {
                // SAFETY: killing our own timer.
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_DEBOUNCE) };
                reevaluate();
                LRESULT(0)
            } else if wparam.0 == TIMER_REBUILD {
                // SAFETY: killing our own timer.
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_REBUILD) };
                save_config();
                request_frame();
                LRESULT(0)
            } else {
                // SAFETY: default processing.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_APP_FRAME_READY => {
            on_frame_ready(wparam, lparam);
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            if wparam.0 == SPI_SETDESKWALLPAPER.0 as usize {
                if !overlay::is_alive() {
                    attach();
                }
                request_frame();
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            if msg == WM_DPICHANGED {
                load_icons();
                tray_op(NIM_MODIFY);
            }
            attach();
            request_frame();
            LRESULT(0)
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                cleanup();
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: ends the message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: default processing.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn create_controller(hinstance: HINSTANCE) -> Option<HWND> {
    let class = w!("blurwall_controller");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: hinstance,
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: wc is fully initialised; wndproc has the right ABI.
    if unsafe { RegisterClassExW(&wc) } == 0 {
        log!("RegisterClassExW failed");
        return None;
    }
    // SAFETY: class registered above; top-level hidden window.
    match unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class,
            w!("blurwall"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
    } {
        Ok(h) => Some(h),
        Err(e) => {
            log!("CreateWindowExW failed: {e}");
            None
        }
    }
}

fn main() {
    log!("starting");

    // SAFETY: named mutex for single-instance; handle intentionally kept until process exit.
    let _mutex = unsafe { CreateMutexW(None, true, w!("Local\\blurwall-single-instance")) };
    // SAFETY: reads thread-local last error immediately after the call.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        log!("already running");
        return;
    }

    let config = Config::load();
    let animation = config.animation;
    // SAFETY: registering a window message by name.
    let tb = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED.with(|c| c.set(tb));

    // SAFETY: null module name = current exe.
    let hinstance = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => HINSTANCE(h.0),
        Err(e) => {
            log!("GetModuleHandleW failed: {e}");
            return;
        }
    };
    let Some(hwnd) = create_controller(hinstance) else {
        return;
    };

    APP.with(|c| {
        *c.borrow_mut() = Some(App {
            config,
            hooks: None,
            target: None,
            controller: hwnd,
            generation: 0,
            last_visible: false,
            paused: false,
            pending_frame: false,
        });
    });

    // SAFETY: allow TaskbarCreated through UIPI when elevated; failure is harmless.
    let _ = unsafe { ChangeWindowMessageFilterEx(hwnd, tb, MSGFLT_ALLOW, None) };

    load_icons();
    tray_op(NIM_ADD);
    attach();
    match detect::install(hwnd) {
        Ok(h) => {
            with_app(|a| a.hooks = Some(h));
        }
        Err(e) => log!("detect::install failed: {e}"),
    }
    overlay::set_animation(animation);
    request_frame();
    reevaluate();

    let mut msg = MSG::default();
    loop {
        // SAFETY: standard message loop on the thread that owns the windows.
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if r.0 <= 0 {
            break; // 0 = WM_QUIT, -1 = error
        }
        // SAFETY: msg was filled by GetMessageW.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    cleanup();
}

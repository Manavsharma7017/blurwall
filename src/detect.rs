//! Watching for window changes (WinEvent hooks) and deciding whether the blur should show.
//!
//! Hooks: SetWinEventHook(WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS) for
//! EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZESTART..=EVENT_SYSTEM_MINIMIZEEND,
//! EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE, EVENT_OBJECT_DESTROY, EVENT_OBJECT_LOCATIONCHANGE,
//! EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED.
//! The callback ignores events with idObject != OBJID_WINDOW or idChild != CHILDID_SELF, and
//! otherwise calls SetTimer(controller, crate::TIMER_DEBOUNCE, crate::DEBOUNCE_MS, None)
//! (re-arming restarts the countdown = debounce). The controller hwnd is kept in a thread_local.
//! Callbacks arrive on the thread that installed the hooks (it must pump messages).

use crate::config::BlurMode;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed, SetTimer,
    CHILDID_SELF, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED,
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, GA_ROOT,
    GA_ROOTOWNER, GWL_EXSTYLE, GWL_STYLE, OBJID_WINDOW, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};

thread_local! {
    /// Controller window (as isize) that receives the debounce timer.
    static CONTROLLER: Cell<isize> = const { Cell::new(0) };
    /// Last (mode, decision) logged by `evaluate`.
    static LAST_LOGGED: Cell<Option<(BlurMode, Option<bool>)>> = const { Cell::new(None) };
    /// pid -> lowercase exe file name cache (cleared when it grows past `PID_CACHE_MAX`).
    static PID_NAMES: RefCell<HashMap<u32, String>> = RefCell::new(HashMap::new());
}

const PID_CACHE_MAX: usize = 256;

/// Lowercase exe file name of the process owning `hwnd` (cached per pid).
fn process_name(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    // SAFETY: valid out-pointer; tolerates stale handles (pid stays 0).
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    if let Some(n) = PID_NAMES.with(|c| c.borrow().get(&pid).cloned()) {
        return Some(n);
    }
    // SAFETY: OpenProcess returns an owned handle that is closed below.
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` is valid for `len` UTF-16 units; `len` is updated to the length written.
    let r = unsafe {
        QueryFullProcessImageNameW(h, PROCESS_NAME_FORMAT(0), PWSTR(buf.as_mut_ptr()), &mut len)
    };
    // SAFETY: `h` was opened above and is closed exactly once.
    let _ = unsafe { CloseHandle(h) };
    r.ok()?;
    let path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
    let name = path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if name.is_empty() {
        return None;
    }
    PID_NAMES.with(|c| {
        let mut m = c.borrow_mut();
        if m.len() >= PID_CACHE_MAX {
            m.clear();
        }
        m.insert(pid, name.clone());
    });
    Some(name)
}

/// True when `ignore` is non-empty and the window's process exe is listed in it.
fn is_ignored(hwnd: HWND, ignore: &[String]) -> bool {
    !ignore.is_empty() && process_name(hwnd).is_some_and(|n| ignore.contains(&n))
}

/// Owns the installed hooks; unhooks all of them on Drop.
pub struct Hooks {
    hooks: Vec<HWINEVENTHOOK>,
}

/// Event ranges we subscribe to (min, max).
const EVENT_RANGES: [(u32, u32); 6] = [
    (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
    (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
    (EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE), // SHOW (0x8002) and HIDE (0x8003)
    (EVENT_OBJECT_DESTROY, EVENT_OBJECT_DESTROY),
    (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
    (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
];

/// Install all hooks; events will re-arm the debounce timer on `controller`.
pub fn install(controller: HWND) -> Result<Hooks, String> {
    CONTROLLER.with(|c| c.set(controller.0 as isize));
    let mut hooks = Hooks { hooks: Vec::new() };
    for (min, max) in EVENT_RANGES {
        // SAFETY: the callback is a valid `extern "system"` fn that lives for the whole process;
        // out-of-context hooks need no module handle.
        let h = unsafe {
            SetWinEventHook(
                min,
                max,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if h.0.is_null() {
            // `hooks` drops here and unhooks the ones already installed.
            return Err(format!(
                "SetWinEventHook failed for events {min:#x}..={max:#x}"
            ));
        }
        hooks.hooks.push(h);
    }
    log!("detect: installed {} win event hooks", hooks.hooks.len());
    Ok(hooks)
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for h in self.hooks.drain(..) {
            // SAFETY: `h` was returned by SetWinEventHook and is unhooked exactly once.
            let ok = unsafe { UnhookWinEvent(h) }.as_bool();
            log!("detect: UnhookWinEvent -> {ok}");
        }
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 {
        return;
    }
    if event == EVENT_OBJECT_LOCATIONCHANGE {
        if hwnd.0.is_null() {
            return;
        }
        // SAFETY: GetAncestor tolerates stale/invalid handles (returns null).
        let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
        if root != hwnd {
            return;
        }
    }
    let ctrl = CONTROLLER.with(|c| c.get());
    if ctrl == 0 {
        return;
    }
    // SAFETY: plain Win32 call; re-arming an existing timer id restarts it (debounce).
    unsafe {
        SetTimer(
            Some(HWND(ctrl as *mut c_void)),
            crate::TIMER_DEBOUNCE,
            crate::DEBOUNCE_MS,
            None,
        );
    }
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: buffer is valid for its length.
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: buffer is valid for its length.
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn is_desktop_class(class: &str) -> bool {
    class == "Progman" || class == "WorkerW"
}

/// Decide whether the blur should be shown for `mode` right now.
/// `own` = our own window handles to exclude (controller, overlay).
/// Returns `None` for "no change" (Focused mode when the foreground is the taskbar / Start /
/// Alt-Tab / tray / null — i.e. not a real app and not the desktop).
/// - Always → Some(true)
/// - Focused → foreground is real app → Some(true); foreground is desktop (Progman / WorkerW /
///   SHELLDLL_DefView's root) → Some(false); otherwise None.
/// - AnyWindow → Some(any real app window, via EnumWindows)
/// - MaximizedOnly → Some(any real app window that IsZoomed or whose rect covers its monitor's rect
///   (MonitorFromWindow + GetMonitorInfoW))
pub fn evaluate(mode: BlurMode, own: &[HWND], ignore: &[String]) -> Option<bool> {
    let mut matched: Option<HWND> = None;
    let mut skipped: Option<HWND> = None;
    let result = match mode {
        BlurMode::Always => Some(true),
        BlurMode::Focused => {
            // SAFETY: no preconditions.
            let fg = unsafe { GetForegroundWindow() };
            if fg.0.is_null() {
                None
            } else {
                // SAFETY: GetAncestor tolerates stale handles.
                let root = unsafe { GetAncestor(fg, GA_ROOT) };
                if is_desktop_class(&class_name(fg))
                    || (!root.0.is_null() && is_desktop_class(&class_name(root)))
                {
                    Some(false)
                } else if is_real_app_window(fg, own) {
                    if is_ignored(fg, ignore) {
                        skipped = Some(fg);
                        None
                    } else {
                        matched = Some(fg);
                        Some(true)
                    }
                } else {
                    None
                }
            }
        }
        BlurMode::AnyWindow => {
            (matched, skipped) = find_window(own, ignore, false);
            Some(matched.is_some())
        }
        BlurMode::MaximizedOnly => {
            (matched, skipped) = find_window(own, ignore, true);
            Some(matched.is_some())
        }
    };
    // Only log when the decision changes, so the debug console stays readable.
    let changed = LAST_LOGGED.with(|c| c.replace(Some((mode, result))) != Some((mode, result)));
    if cfg!(debug_assertions) && changed {
        if let Some(h) = skipped {
            log!(
                "detect: ignoring app window class={:?} title={:?}",
                class_name(h),
                window_title(h)
            );
        }
        match matched {
            Some(h) => log!(
                "detect: {mode:?} -> {result:?} (match class={:?} title={:?})",
                class_name(h),
                window_title(h)
            ),
            None => log!("detect: {mode:?} -> {result:?}"),
        }
    }
    result
}

struct EnumCtx<'a> {
    own: &'a [HWND],
    ignore: &'a [String],
    maximized_only: bool,
    found: Option<HWND>,
    /// First ignored window that would otherwise have matched (for logging).
    skipped: Option<HWND>,
}

/// First real app window (optionally also maximized / monitor-covering), via EnumWindows.
fn find_window(
    own: &[HWND],
    ignore: &[String],
    maximized_only: bool,
) -> (Option<HWND>, Option<HWND>) {
    let mut ctx = EnumCtx {
        own,
        ignore,
        maximized_only,
        found: None,
        skipped: None,
    };
    // SAFETY: `ctx` outlives the synchronous EnumWindows call; the callback only casts the
    // LPARAM back to `*mut EnumCtx`. An early FALSE return makes EnumWindows report an error,
    // which is expected and ignored.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut EnumCtx as isize));
    }
    (ctx.found, ctx.skipped)
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is the pointer to the EnumCtx owned by find_window, valid during the call.
    let ctx = unsafe { &mut *(lparam.0 as *mut EnumCtx) };
    if is_real_app_window(hwnd, ctx.own)
        && (!ctx.maximized_only || is_maximized_or_fullscreen(hwnd))
    {
        if is_ignored(hwnd, ctx.ignore) {
            ctx.skipped.get_or_insert(hwnd);
            return BOOL(1);
        }
        ctx.found = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
}

struct NamesCtx<'a> {
    own: &'a [HWND],
    names: Vec<String>,
}

unsafe extern "system" fn names_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is the pointer to the NamesCtx owned by open_app_names, valid during the call.
    let ctx = unsafe { &mut *(lparam.0 as *mut NamesCtx) };
    if is_real_app_window(hwnd, ctx.own) {
        if let Some(n) = process_name(hwnd) {
            ctx.names.push(n);
        }
    }
    BOOL(1)
}

/// Sorted, unique, lowercase exe file names of currently open real app windows, excluding `own`.
pub fn open_app_names(own: &[HWND]) -> Vec<String> {
    let mut ctx = NamesCtx {
        own,
        names: Vec::new(),
    };
    // SAFETY: `ctx` outlives the synchronous EnumWindows call; the callback only casts the LPARAM
    // back to `*mut NamesCtx`.
    unsafe {
        let _ = EnumWindows(Some(names_proc), LPARAM(&mut ctx as *mut NamesCtx as isize));
    }
    ctx.names.sort();
    ctx.names.dedup();
    ctx.names
}

/// True when a fullscreen app (game / video / presentation) is in front: the shell reports
/// D3D-fullscreen, presentation mode or busy, or the foreground window is a real app window that
/// covers its whole monitor without being a merely maximized captioned window.
pub fn fullscreen_app_active() -> bool {
    // SAFETY: plain query with no arguments.
    if let Ok(state) = unsafe { SHQueryUserNotificationState() } {
        if state == QUNS_RUNNING_D3D_FULL_SCREEN
            || state == QUNS_PRESENTATION_MODE
            || state == QUNS_BUSY
        {
            return true;
        }
    }
    // SAFETY: no preconditions.
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() || !is_real_app_window(fg, &[]) {
        return false;
    }
    // SAFETY: plain Win32 queries with valid out-pointers on a possibly stale handle.
    unsafe {
        let mut wr = RECT::default();
        if GetWindowRect(fg, &mut wr).is_err() {
            return false;
        }
        let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        if mon.is_invalid() {
            return false;
        }
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        let m = mi.rcMonitor;
        let covers =
            wr.left <= m.left && wr.top <= m.top && wr.right >= m.right && wr.bottom >= m.bottom;
        let style = GetWindowLongPtrW(fg, GWL_STYLE) as u32;
        let has_caption = style & WS_CAPTION.0 == WS_CAPTION.0;
        covers && (!has_caption || !IsZoomed(fg).as_bool())
    }
}

fn is_maximized_or_fullscreen(hwnd: HWND) -> bool {
    // SAFETY: plain Win32 calls with valid out-pointers.
    unsafe {
        if IsZoomed(hwnd).as_bool() {
            return true;
        }
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_err() {
            return false;
        }
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if mon.is_invalid() {
            return false;
        }
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        let m = mi.rcMonitor;
        wr.left <= m.left && wr.top <= m.top && wr.right >= m.right && wr.bottom >= m.bottom
    }
}

/// The "real app window" filter (see docs/architecture.md): top-level, visible, not iconic,
/// not DWM-cloaked (DwmGetWindowAttribute DWMWA_CLOAKED), no WS_EX_TOOLWINDOW, non-zero size,
/// root owner is itself (GetAncestor GA_ROOTOWNER) or has WS_EX_APPWINDOW, not in `own`,
/// class not excluded by `is_excluded_class`.
pub fn is_real_app_window(hwnd: HWND, own: &[HWND]) -> bool {
    if hwnd.0.is_null() || own.contains(&hwnd) {
        return false;
    }
    // SAFETY: all calls below are plain Win32 queries that tolerate stale handles and use valid
    // out-pointers.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 {
            return false;
        }
        let app = ex & WS_EX_APPWINDOW.0 != 0;
        // My call: non-activating windows (overlays, notification toasts) are not real apps
        // unless they explicitly ask for a taskbar button.
        if ex & WS_EX_NOACTIVATE.0 != 0 && !app {
            return false;
        }
        if !app && GetAncestor(hwnd, GA_ROOTOWNER) != hwnd {
            return false;
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() || r.right - r.left <= 0 || r.bottom - r.top <= 0 {
            return false;
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            4,
        )
        .is_ok()
            && cloaked != 0
        {
            return false;
        }
    }
    !is_excluded_class(&class_name(hwnd))
}

/// Pure: true for shell/system classes that never count as apps:
/// Progman, WorkerW, Shell_TrayWnd, Shell_SecondaryTrayWnd, Windows.UI.Core.CoreWindow,
/// blurwall_controller, blurwall_overlay. Exact, case-sensitive match.
pub fn is_excluded_class(class: &str) -> bool {
    matches!(
        class,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | "blurwall_controller"
            | "blurwall_overlay"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excluded_classes() {
        for c in [
            "Progman",
            "WorkerW",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "Windows.UI.Core.CoreWindow",
            "blurwall_controller",
            "blurwall_overlay",
        ] {
            assert!(is_excluded_class(c), "{c}");
        }
        for c in [
            "",
            "progman",
            "Notepad",
            "Chrome_WidgetWin_1",
            "Progman ",
            "ApplicationFrameWindow",
        ] {
            assert!(!is_excluded_class(c), "{c}");
        }
    }

    unsafe extern "system" fn print_proc(hwnd: HWND, _l: LPARAM) -> BOOL {
        if is_real_app_window(hwnd, &[]) {
            println!(
                "REAL hwnd={:?} class={:?} title={:?} zoomed_or_full={}",
                hwnd.0,
                class_name(hwnd),
                window_title(hwnd),
                is_maximized_or_fullscreen(hwnd)
            );
        }
        BOOL(1)
    }

    #[test]
    #[ignore]
    fn dump_real_windows() {
        // SAFETY: callback is valid; lparam unused.
        unsafe {
            let _ = EnumWindows(Some(print_proc), LPARAM(0));
        }
        for m in [
            BlurMode::Always,
            BlurMode::Focused,
            BlurMode::AnyWindow,
            BlurMode::MaximizedOnly,
        ] {
            println!("{m:?} => {:?}", evaluate(m, &[], &[]));
        }
    }

    #[test]
    #[ignore]
    fn print_apps_and_fullscreen() {
        println!("open_app_names = {:?}", open_app_names(&[]));
        println!("fullscreen_app_active = {}", fullscreen_app_active());
    }
}

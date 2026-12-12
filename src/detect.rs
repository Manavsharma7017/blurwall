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
use std::cell::Cell;
use std::ffi::c_void;
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, IsIconic, IsWindowVisible, IsZoomed, SetTimer, CHILDID_SELF,
    EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE,
    EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, GA_ROOT, GA_ROOTOWNER, GWL_EXSTYLE, OBJID_WINDOW,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WS_EX_APPWINDOW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW,
};

thread_local! {
    /// Controller window (as isize) that receives the debounce timer.
    static CONTROLLER: Cell<isize> = const { Cell::new(0) };
    /// Last (mode, decision) logged by `evaluate`.
    static LAST_LOGGED: Cell<Option<(BlurMode, Option<bool>)>> = const { Cell::new(None) };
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
            return Err(format!("SetWinEventHook failed for events {min:#x}..={max:#x}"));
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
pub fn evaluate(mode: BlurMode, own: &[HWND]) -> Option<bool> {
    let mut matched: Option<HWND> = None;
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
                    matched = Some(fg);
                    Some(true)
                } else {
                    None
                }
            }
        }
        BlurMode::AnyWindow => {
            matched = find_window(own, false);
            Some(matched.is_some())
        }
        BlurMode::MaximizedOnly => {
            matched = find_window(own, true);
            Some(matched.is_some())
        }
    };
    // Only log when the decision changes, so the debug console stays readable.
    let changed = LAST_LOGGED.with(|c| c.replace(Some((mode, result))) != Some((mode, result)));
    if cfg!(debug_assertions) && changed {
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
    maximized_only: bool,
    found: Option<HWND>,
}

/// First real app window (optionally also maximized / monitor-covering), via EnumWindows.
fn find_window(own: &[HWND], maximized_only: bool) -> Option<HWND> {
    let mut ctx = EnumCtx { own, maximized_only, found: None };
    // SAFETY: `ctx` outlives the synchronous EnumWindows call; the callback only casts the
    // LPARAM back to `*mut EnumCtx`. An early FALSE return makes EnumWindows report an error,
    // which is expected and ignored.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut EnumCtx as isize));
    }
    ctx.found
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is the pointer to the EnumCtx owned by find_window, valid during the call.
    let ctx = unsafe { &mut *(lparam.0 as *mut EnumCtx) };
    if is_real_app_window(hwnd, ctx.own)
        && (!ctx.maximized_only || is_maximized_or_fullscreen(hwnd))
    {
        ctx.found = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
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
        if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4)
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
        for c in ["", "progman", "Notepad", "Chrome_WidgetWin_1", "Progman ", "ApplicationFrameWindow"] {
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
            println!("{m:?} => {:?}", evaluate(m, &[]));
        }
    }
}

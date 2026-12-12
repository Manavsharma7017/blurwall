//! Finding where to attach the blur overlay: between the wallpaper and the desktop icons.
//!
//! See docs/architecture.md "Desktop window layouts". Detection is structural, not by OS version.

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, FindWindowW, GetClassNameW, GetSystemMetrics, GetWindowRect,
    IsWindowVisible, SendMessageTimeoutW, SMTO_NORMAL, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

/// Which Explorer desktop layout was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Pre-24H2: top-level WorkerW holding SHELLDLL_DefView, next top-level WorkerW draws wallpaper.
    Legacy,
    /// 24H2+: WorkerW (wallpaper) and SHELLDLL_DefView (icons, optional) are children of Progman.
    Modern,
}

/// Where and how to place the overlay.
#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub layout: Layout,
    /// Window the overlay is created as a WS_CHILD of.
    pub parent: HWND,
    /// Sibling to place the overlay directly *below* in z-order (`SetWindowPos` hWndInsertAfter).
    /// `None` → HWND_TOP within `parent`.
    /// Modern: Some(SHELLDLL_DefView) if present. Legacy: None.
    pub insert_after: Option<HWND>,
}

/// Sends 0x052C to Progman (SendMessageTimeoutW, SMTO_NORMAL, ~1000 ms; wParam 0xD, lParam 0x1),
/// then detects the layout. Tries Modern first (Progman has a WorkerW child), then Legacy.
/// On failure, calls `dump_tree()` and returns `Err` with a short description.
pub fn find_target() -> Result<Target, String> {
    // SAFETY: plain FindWindowW call with a static NUL-terminated class name.
    let progman = match unsafe { FindWindowW(w!("Progman"), PCWSTR::null()) } {
        Ok(h) if !h.0.is_null() => h,
        _ => {
            log!("desktop: Progman not found");
            dump_tree();
            return Err("Progman window not found".to_string());
        }
    };

    // Known variants of the "spawn WorkerW" message; send both.
    for (wp, lp) in [(0usize, 0isize), (0xD, 0x1)] {
        let mut result = 0usize;
        // SAFETY: progman is a valid window handle; result outlives the call.
        unsafe {
            SendMessageTimeoutW(
                progman,
                0x052C,
                WPARAM(wp),
                LPARAM(lp),
                SMTO_NORMAL,
                1000,
                Some(&mut result),
            );
        }
    }

    let defview_in_progman = child(Some(progman), None, w!("SHELLDLL_DefView"));

    // Modern: WorkerW is a child of Progman.
    if let Some(worker) = child(Some(progman), None, w!("WorkerW")) {
        log!(
            "desktop: Modern layout, Progman={:?} WorkerW={:?} DefView={:?}",
            progman,
            worker,
            defview_in_progman
        );
        if cfg!(debug_assertions) {
            dump_tree();
        }
        return Ok(Target {
            layout: Layout::Modern,
            parent: progman,
            insert_after: defview_in_progman,
        });
    }

    // Legacy: top-level window holding SHELLDLL_DefView, wallpaper WorkerW is its next sibling.
    if let Some(holder) = find_defview_holder() {
        if let Some(wallpaper) = child(None, Some(holder), w!("WorkerW")) {
            log!(
                "desktop: Legacy layout, DefView holder={:?} wallpaper WorkerW={:?}",
                holder,
                wallpaper
            );
            if cfg!(debug_assertions) {
                dump_tree();
            }
            return Ok(Target {
                layout: Layout::Legacy,
                parent: wallpaper,
                insert_after: None,
            });
        }
    }

    log!(
        "desktop: WARNING no WorkerW found anywhere; falling back to Modern on Progman={:?} DefView={:?}",
        progman,
        defview_in_progman
    );
    dump_tree();
    Ok(Target {
        layout: Layout::Modern,
        parent: progman,
        insert_after: defview_in_progman,
    })
}

/// FindWindowExW wrapper: Some(hwnd) if found and non-null.
fn child(parent: Option<HWND>, after: Option<HWND>, class: PCWSTR) -> Option<HWND> {
    // SAFETY: class is a valid NUL-terminated wide string; handles come from the OS.
    unsafe { FindWindowExW(parent, after, class, PCWSTR::null()) }
        .ok()
        .filter(|h| !h.0.is_null())
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: buf is a valid writable slice.
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

struct DefViewSearch {
    found: Option<HWND>,
}

unsafe extern "system" fn defview_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is a pointer to a live DefViewSearch owned by find_defview_holder.
    let state = unsafe { &mut *(lparam.0 as *mut DefViewSearch) };
    if child(Some(hwnd), None, w!("SHELLDLL_DefView")).is_some() {
        state.found = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
}

fn find_defview_holder() -> Option<HWND> {
    let mut state = DefViewSearch { found: None };
    // SAFETY: state outlives the synchronous EnumWindows call.
    // EnumWindows returns Err when the callback stops enumeration; that is expected.
    let _ = unsafe { EnumWindows(Some(defview_cb), LPARAM(&mut state as *mut _ as isize)) };
    state.found
}

fn dump_window(hwnd: HWND, depth: usize) {
    let mut r = RECT::default();
    // SAFETY: r is a valid out pointer.
    let _ = unsafe { GetWindowRect(hwnd, &mut r) };
    // SAFETY: plain query on a handle.
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    log!(
        "{}{} hwnd={:?} visible={} rect=({},{},{},{})",
        "  ".repeat(depth),
        class_name(hwnd),
        hwnd,
        visible,
        r.left,
        r.top,
        r.right,
        r.bottom
    );
}

/// Logs `hwnd` and its children down to `max_depth` levels below it.
fn dump_subtree(hwnd: HWND, depth: usize, max_depth: usize) {
    dump_window(hwnd, depth);
    if depth >= max_depth {
        return;
    }
    let mut prev: Option<HWND> = None;
    while let Some(c) = child(Some(hwnd), prev, PCWSTR::null()) {
        dump_subtree(c, depth + 1, max_depth);
        prev = Some(c);
    }
}

unsafe extern "system" fn dump_cb(hwnd: HWND, _lparam: LPARAM) -> BOOL {
    let class = class_name(hwnd);
    if class == "WorkerW" || class == "Progman" {
        dump_subtree(hwnd, 1, 3);
    }
    BOOL(1)
}

/// Logs (via `log!`) the class names + hwnd values + visibility of: Progman and its descendants
/// (2 levels), and every top-level window of class WorkerW / Progman along with their children.
pub fn dump_tree() {
    log!("desktop: --- window tree ---");
    // SAFETY: static class name.
    if let Ok(progman) = unsafe { FindWindowW(w!("Progman"), PCWSTR::null()) } {
        log!("desktop: Progman and descendants:");
        dump_subtree(progman, 0, 2);
    } else {
        log!("desktop: Progman not found");
    }
    log!("desktop: top-level WorkerW / Progman windows:");
    // SAFETY: callback takes no state.
    let _ = unsafe { EnumWindows(Some(dump_cb), LPARAM(0)) };
    log!("desktop: --- end tree ---");
}

/// Virtual-screen rect in physical pixels (SM_X/Y/CX/CYVIRTUALSCREEN), as left/top/right/bottom.
pub fn virtual_screen_rect() -> RECT {
    // SAFETY: GetSystemMetrics has no preconditions.
    let (x, y, cx, cy) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    RECT {
        left: x,
        top: y,
        right: x + cx,
        bottom: y + cy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn smoke() {
        let t = find_target();
        eprintln!("find_target -> {:?}", t);
        dump_tree();
        let r = virtual_screen_rect();
        eprintln!(
            "virtual screen: {},{},{},{}",
            r.left, r.top, r.right, r.bottom
        );
    }
}

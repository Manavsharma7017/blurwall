//! The blur window: a WS_CHILD | WS_EX_LAYERED window living inside Explorer's desktop,
//! painted with GDI, animated with SetLayeredWindowAttributes(LWA_ALPHA) and per-level blends.
//!
//! State lives in a `thread_local! RefCell<Option<State>>` (UI thread only). Observe the
//! re-entrancy rule in docs/architecture.md.
//!
//! Behaviour:
//! - Window class "blurwall_overlay", own wndproc. WM_ERASEBKGND → 1. WM_NCHITTEST → HTTRANSPARENT.
//!   Styles: WS_CHILD | WS_CLIPSIBLINGS, ex: WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT.
//! - Starts hidden with progress 0.
//! - Progress `p` (0..1) moves toward the target (1 = blurred, 0 = sharp) on a 16 ms timer
//!   (TIMER_FADE), time-based and eased. Duration: Smooth 250 ms, Fade FADE_MS; Off jumps
//!   instantly (no timer). The window is shown (SW_SHOWNOACTIVATE) when leaving 0 and hidden
//!   (SW_HIDE) when p reaches 0.
//! - Frames hold several blur levels (lightest -> strongest), each a 32-bit top-down DIB section
//!   in its own memory DC. Rendering for progress p, n levels:
//!   * Fade, or n == 1: window alpha = p, paint the strongest level.
//!   * Smooth: x = p*n. x <= 1: window alpha = x, paint level 0. Otherwise window alpha = 1,
//!     seg = x-1, lo = min(floor(seg), n-2), f = seg-lo; BitBlt level[lo] then AlphaBlend
//!     level[lo+1] with SourceConstantAlpha = f*255. The window is invalidated every tick.
//! - `set_frame` while fully shown (p == 1, not Off) keeps the previous *strongest* level and
//!   crossfades it to the new strongest over FADE_MS. Otherwise it just swaps.
//! - Until the first frame arrives, `set_visible(true)` records the target but does not show.

use crate::config::Animation;
use crate::desktop::Target;
use crate::wallpaper::Frame;
use crate::{FADE_TICK_MS, TIMER_FADE};
use std::cell::RefCell;
use std::time::Instant;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    AlphaBlend, BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject,
    EndPaint, InvalidateRect, ScreenToClient, SelectObject, AC_SRC_OVER, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, PAINTSTRUCT,
    SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, IsWindow, KillTimer, RegisterClassW,
    SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, HTTRANSPARENT, HWND_TOP,
    LWA_ALPHA, SWP_NOACTIVATE, SW_HIDE, SW_SHOWNOACTIVATE, WM_DESTROY, WM_ERASEBKGND, WM_NCHITTEST,
    WM_PAINT, WM_TIMER, WNDCLASSW, WS_CHILD, WS_CLIPSIBLINGS, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TRANSPARENT,
};

/// Fade / crossfade duration.
pub const FADE_MS: u32 = 200;
/// Duration of the progressive ("Smooth") build-up.
pub const SMOOTH_MS: u32 = 250;

/// A 32-bit top-down DIB section selected into its own memory DC. Independent of the window.
struct Dib {
    bmp: HBITMAP,
    dc: HDC,
    old: HGDIOBJ,
    width: i32,
    height: i32,
}

impl Dib {
    /// Build one DIB from a level's BGRA pixels.
    fn from_level(frame: &Frame, bgra: &[u8]) -> Option<Dib> {
        let (w, h) = (frame.width as i32, frame.height as i32);
        if w <= 0 || h <= 0 || bgra.len() < (w as usize) * (h as usize) * 4 {
            return None;
        }
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: bi is a valid BITMAPINFO; bits receives the pixel pointer.
        let bmp =
            unsafe { CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0) }.ok()?;
        if bits.is_null() {
            // SAFETY: bmp was just created by us.
            unsafe {
                let _ = DeleteObject(bmp.into());
            }
            return None;
        }
        // SAFETY: the DIB has w*h*4 bytes at `bits`; bgra has at least that many (checked).
        unsafe {
            std::ptr::copy_nonoverlapping(
                bgra.as_ptr(),
                bits as *mut u8,
                (w as usize) * (h as usize) * 4,
            );
        }
        // SAFETY: creating a memory DC and selecting our own bitmap into it.
        let (dc, old) = unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                let _ = DeleteObject(bmp.into());
                return None;
            }
            (dc, SelectObject(dc, bmp.into()))
        };
        Some(Dib {
            bmp,
            dc,
            old,
            width: w,
            height: h,
        })
    }

    /// All levels of a frame, or None (freeing any partial result) if one fails.
    fn from_frame(frame: &Frame) -> Option<Vec<Dib>> {
        if frame.levels.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(frame.levels.len());
        for l in &frame.levels {
            match Dib::from_level(frame, l) {
                Some(d) => out.push(d),
                None => {
                    out.into_iter().for_each(Dib::free);
                    return None;
                }
            }
        }
        Some(out)
    }

    fn free(self) {
        // SAFETY: we own these GDI objects; deselect before deleting.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

struct State {
    hwnd: Option<HWND>,
    /// Blur levels of the current frame, lightest -> strongest (empty = no frame yet).
    cur: Vec<Dib>,
    /// Previous strongest level, only while crossfading an intensity change.
    prev: Option<Dib>,
    animation: Animation,
    /// Current progress 0..1 (0 = sharp, 1 = fully blurred).
    p: f32,
    fade_from: f32,
    fade_to: f32,
    fade_start: Instant,
    target_visible: bool,
    /// Window is shown (ShowWindow SW_SHOWNOACTIVATE issued, not yet hidden).
    shown: bool,
    crossfade_start: Option<Instant>,
    timer_running: bool,
}

impl State {
    fn new() -> State {
        State {
            hwnd: None,
            cur: Vec::new(),
            prev: None,
            animation: Animation::Smooth,
            p: 0.0,
            fade_from: 0.0,
            fade_to: 0.0,
            fade_start: Instant::now(),
            target_visible: false,
            shown: false,
            crossfade_start: None,
            timer_running: false,
        }
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::new());
}

fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Fraction (0..1) of `ms` elapsed since `since`.
fn frac_ms(since: Instant, ms: u32) -> f32 {
    (since.elapsed().as_secs_f32() * 1000.0 / ms.max(1) as f32).clamp(0.0, 1.0)
}

/// Crossfade fraction (FADE_MS).
fn frac(since: Instant) -> f32 {
    frac_ms(since, FADE_MS)
}

/// Progress animation duration; None = jump instantly.
fn duration_ms(a: Animation) -> Option<u32> {
    match a {
        Animation::Smooth => Some(SMOOTH_MS),
        Animation::Fade => Some(FADE_MS),
        Animation::Off => None,
    }
}

/// True when progress is rendered by blending several levels.
fn is_progressive(a: Animation, levels: usize) -> bool {
    a == Animation::Smooth && levels > 1
}

/// Window opacity (0..1) for progress `p`.
fn window_alpha(p: f32, a: Animation, levels: usize) -> f32 {
    if is_progressive(a, levels) {
        (p * levels as f32).clamp(0.0, 1.0)
    } else {
        p.clamp(0.0, 1.0)
    }
}

/// What to draw for progress `p` with `n` levels: (base level, optional (blend level, fraction)).
fn level_plan(p: f32, a: Animation, n: usize) -> (usize, Option<(usize, f32)>) {
    if !is_progressive(a, n) {
        return (n.saturating_sub(1), None);
    }
    let x = p.clamp(0.0, 1.0) * n as f32;
    if x <= 1.0 {
        return (0, None);
    }
    let seg = x - 1.0;
    let lo = (seg.floor() as usize).min(n - 2);
    (lo, Some((lo + 1, (seg - lo as f32).clamp(0.0, 1.0))))
}

fn alpha_byte(a: f32) -> u8 {
    (a.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Create the overlay as a child of `target.parent`, covering `screen_rect` (virtual-screen rect in
/// physical *screen* coordinates; convert to parent client coords with ScreenToClient), z-placed
/// below `target.insert_after` (or HWND_TOP), hidden, alpha 0. Destroys any existing overlay first.
/// Keeps the current frame (if any) and target visibility so a re-create after an Explorer restart
/// resumes seamlessly.
pub fn create(target: &Target, screen_rect: RECT) -> Result<(), String> {
    destroy_window_only();
    let class = w!("blurwall_overlay");
    // SAFETY: plain Win32 calls with valid arguments.
    let hinstance =
        unsafe { GetModuleHandleW(None) }.map_err(|e| format!("GetModuleHandleW: {e}"))?;
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinstance.into(),
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: wc is fully initialised; registering twice just fails with ERROR_CLASS_ALREADY_EXISTS.
    unsafe {
        RegisterClassW(&wc);
    }
    let (x, y, w, h) = client_rect(target, screen_rect);
    // SAFETY: valid class name, parent hwnd supplied by desktop::find_target.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            class,
            PCWSTR::null(),
            WS_CHILD | WS_CLIPSIBLINGS,
            x,
            y,
            w,
            h,
            Some(target.parent),
            None,
            Some(hinstance.into()),
            None,
        )
    };
    let hwnd = match hwnd {
        Ok(h) => h,
        Err(e) => {
            // SAFETY: trivial.
            let code = unsafe { GetLastError() };
            log!("overlay: CreateWindowExW failed: {e} (GetLastError {code:?})");
            return Err(format!("CreateWindowExW failed: {e}"));
        }
    };
    // SAFETY: hwnd is the layered window we just created.
    if let Err(e) = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA) } {
        // SAFETY: trivial.
        let code = unsafe { GetLastError() };
        log!("overlay: SetLayeredWindowAttributes failed: {e} (GetLastError {code:?})");
        // SAFETY: destroying our own window.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return Err(format!("SetLayeredWindowAttributes failed: {e}"));
    }
    // SAFETY: valid hwnds.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(target.insert_after.unwrap_or(HWND_TOP)),
            x,
            y,
            w,
            h,
            SWP_NOACTIVATE,
        );
    }
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.hwnd = Some(hwnd);
        s.p = 0.0;
        s.fade_from = 0.0;
        s.fade_to = 0.0;
        s.fade_start = Instant::now();
        s.shown = false;
        s.timer_running = false;
        s.crossfade_start = None;
    });
    update_visibility();
    Ok(())
}

fn client_rect(target: &Target, r: RECT) -> (i32, i32, i32, i32) {
    let mut p = POINT {
        x: r.left,
        y: r.top,
    };
    // SAFETY: parent is a window handle; p is a valid POINT.
    unsafe {
        let _ = ScreenToClient(target.parent, &mut p);
    }
    (p.x, p.y, r.right - r.left, r.bottom - r.top)
}

/// Destroy only the window (if alive), keeping DIBs and target visibility.
fn destroy_window_only() {
    let hwnd = STATE.with(|s| s.borrow_mut().hwnd.take());
    if let Some(hwnd) = hwnd {
        // SAFETY: IsWindow validates the handle; DestroyWindow runs WM_DESTROY, which borrows
        // STATE, so no borrow is held here.
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.hwnd = None;
        s.timer_running = false;
        s.shown = false;
        s.p = 0.0;
        s.fade_from = 0.0;
        s.fade_to = 0.0;
        s.crossfade_start = None;
    });
}

/// Destroy the window (if alive) and free GDI objects. Safe to call twice.
pub fn destroy() {
    destroy_window_only();
    let (a, b) = STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.crossfade_start = None;
        (std::mem::take(&mut s.cur), s.prev.take())
    });
    for d in a.into_iter().chain(b) {
        d.free();
    }
}

/// True if the overlay window exists (`IsWindow`). It dies with Explorer.
pub fn is_alive() -> bool {
    match hwnd() {
        // SAFETY: IsWindow accepts any handle value.
        Some(h) => unsafe { IsWindow(Some(h)).as_bool() },
        None => false,
    }
}

/// The overlay hwnd, if created.
pub fn hwnd() -> Option<HWND> {
    STATE.with(|s| s.borrow().hwnd)
}

/// Install a new frame (see module docs for crossfade behaviour). Takes ownership.
pub fn set_frame(frame: Frame) {
    let Some(new) = Dib::from_frame(&frame) else {
        log!(
            "overlay: invalid frame {}x{} ({} levels)",
            frame.width,
            frame.height,
            frame.levels.len()
        );
        return;
    };
    let (dead, crossfading, hwnd) = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let mut dead = Vec::new();
        let mut old = std::mem::replace(&mut s.cur, new);
        let fully_shown = s.shown && s.p >= 1.0 && s.animation != Animation::Off;
        if fully_shown && !old.is_empty() {
            dead.extend(s.prev.take());
            s.prev = old.pop(); // strongest level of the old frame
            dead.extend(old);
            s.crossfade_start = Some(Instant::now());
        } else {
            dead.extend(old);
            dead.extend(s.prev.take());
            s.crossfade_start = None;
        }
        (dead, s.crossfade_start.is_some(), s.hwnd)
    });
    for d in dead {
        d.free();
    }
    if let Some(h) = hwnd {
        // SAFETY: invalidating our own window.
        unsafe {
            let _ = InvalidateRect(Some(h), None, false);
        }
    }
    update_visibility();
    if crossfading {
        ensure_timer();
    }
}

/// Choose the animation style. Takes effect on the next progress change; the caller should also
/// request a frame with the matching level count (`wallpaper::build_frame`).
pub fn set_animation(a: Animation) {
    STATE.with(|s| s.borrow_mut().animation = a);
    update_visibility();
}

/// Set the fade target: true = fade in to opaque, false = fade out and hide.
pub fn set_visible(visible: bool) {
    STATE.with(|s| s.borrow_mut().target_visible = visible);
    update_visibility();
}

/// Retarget the fade according to target_visible / frame presence, show the window if needed,
/// and make sure the timer runs (or, with animation Off, jump straight to the target).
fn update_visibility() {
    let (hwnd, show, alpha, animating, off, dead) = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(hwnd) = s.hwnd else {
            return (None, false, 0.0, false, false, None);
        };
        let to = if s.target_visible && !s.cur.is_empty() {
            1.0
        } else {
            0.0
        };
        let mut dead = None;
        if to != s.fade_to {
            s.fade_from = s.p;
            s.fade_to = to;
            s.fade_start = Instant::now();
            if to == 0.0 && s.crossfade_start.is_some() {
                // Hiding: abandon the intensity crossfade.
                s.crossfade_start = None;
                dead = s.prev.take();
            }
        }
        let show = s.fade_to > 0.0 && !s.shown;
        if show {
            s.shown = true;
        }
        let alpha = window_alpha(s.p, s.animation, s.cur.len());
        let off = s.animation == Animation::Off;
        (Some(hwnd), show, alpha, s.p != s.fade_to, off, dead)
    });
    if let Some(d) = dead {
        d.free();
    }
    let Some(hwnd) = hwnd else { return };
    // SAFETY: our own window; no STATE borrow is held.
    unsafe {
        if show {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha_byte(alpha), LWA_ALPHA);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }
    if animating {
        if off {
            advance();
        } else {
            ensure_timer();
        }
    }
}

fn ensure_timer() {
    let hwnd = STATE.with(|s| {
        let mut s = s.borrow_mut();
        if s.timer_running {
            None
        } else {
            s.hwnd.inspect(|_| s.timer_running = true)
        }
    });
    if let Some(hwnd) = hwnd {
        // SAFETY: our own window.
        let id = unsafe { SetTimer(Some(hwnd), TIMER_FADE, FADE_TICK_MS, None) };
        if id == 0 {
            STATE.with(|s| s.borrow_mut().timer_running = false);
        }
    }
}

fn tick() {
    advance();
}

/// Advance progress/crossfade one step and apply it to the window.
fn advance() {
    struct Out {
        hwnd: HWND,
        alpha: f32,
        hide: bool,
        settled: bool,
        invalidate: bool,
        dead: Option<Dib>,
    }
    let out = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let hwnd = s.hwnd?;
        let before = s.p;
        s.p = match duration_ms(s.animation) {
            None => s.fade_to,
            Some(ms) => {
                let f = frac_ms(s.fade_start, ms);
                if f >= 1.0 {
                    s.fade_to
                } else {
                    s.fade_from + (s.fade_to - s.fade_from) * ease(f)
                }
            }
        };
        let mut invalidate = is_progressive(s.animation, s.cur.len()) && s.p != before;
        let mut dead = None;
        if let Some(cs) = s.crossfade_start {
            invalidate = true;
            if frac(cs) >= 1.0 {
                s.crossfade_start = None;
                dead = s.prev.take();
            }
        }
        let mut hide = false;
        if s.p <= 0.0 && s.fade_to == 0.0 && s.shown {
            s.shown = false;
            hide = true;
        }
        let settled = s.p == s.fade_to && s.crossfade_start.is_none();
        if settled {
            s.timer_running = false;
        }
        let alpha = window_alpha(s.p, s.animation, s.cur.len());
        Some(Out {
            hwnd,
            alpha,
            hide,
            settled,
            invalidate,
            dead,
        })
    });
    let Some(o) = out else { return };
    if let Some(d) = o.dead {
        d.free();
    }
    // SAFETY: our own window; no STATE borrow is held.
    unsafe {
        if o.hide {
            let _ = ShowWindow(o.hwnd, SW_HIDE);
        } else {
            let _ = SetLayeredWindowAttributes(o.hwnd, COLORREF(0), alpha_byte(o.alpha), LWA_ALPHA);
        }
        if o.invalidate && !o.hide {
            let _ = InvalidateRect(Some(o.hwnd), None, false);
        }
        if o.settled {
            let _ = KillTimer(Some(o.hwnd), TIMER_FADE);
        }
    }
}

fn paint(hwnd: HWND) {
    // Copy what we need out of the state; do not hold the borrow across GDI/paint calls.
    let (base, blend, prev, t) = STATE.with(|s| {
        let s = s.borrow();
        let layer = |d: &Dib| (d.dc, d.width, d.height);
        let n = s.cur.len();
        let strongest = s.cur.last().map(layer);
        match (s.prev.as_ref(), s.crossfade_start) {
            (Some(p), Some(c)) => (strongest, None, Some(layer(p)), Some(ease(frac(c)))),
            _ if n == 0 => (None, None, None, None),
            _ => {
                let (lo, b) = level_plan(s.p, s.animation, n);
                let blend = b.map(|(i, f)| (layer(&s.cur[i]), f));
                (Some(layer(&s.cur[lo])), blend, None, None)
            }
        }
    });
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: BeginPaint/EndPaint pair on our window; memory DCs stay alive (single UI thread,
    // DIBs are only freed from this thread outside of painting).
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        if let Some((cdc, cw, ch)) = base {
            let r = ps.rcPaint;
            let x = r.left.max(0);
            let y = r.top.max(0);
            let (w, h) = ((r.right - x).min(cw - x), (r.bottom - y).min(ch - y));
            if w > 0 && h > 0 {
                let blend_over = |src: HDC, w: i32, h: i32, a: f32| {
                    let alpha = alpha_byte(a);
                    if w > 0 && h > 0 && alpha > 0 {
                        let bf = BLENDFUNCTION {
                            BlendOp: AC_SRC_OVER as u8,
                            BlendFlags: 0,
                            SourceConstantAlpha: alpha,
                            AlphaFormat: 0,
                        };
                        let _ = AlphaBlend(hdc, x, y, w, h, src, x, y, w, h, bf);
                    }
                };
                match (prev, t, blend) {
                    (Some((pdc, pw, ph)), Some(t), _) => {
                        let (w2, h2) = (w.min(pw - x), h.min(ph - y));
                        if w2 > 0 && h2 > 0 {
                            let _ = BitBlt(hdc, x, y, w2, h2, Some(pdc), x, y, SRCCOPY);
                        }
                        blend_over(cdc, w, h, t);
                    }
                    (_, _, Some(((bdc, bw, bh), f))) => {
                        let _ = BitBlt(hdc, x, y, w, h, Some(cdc), x, y, SRCCOPY);
                        blend_over(bdc, w.min(bw - x), h.min(bh - y), f);
                    }
                    _ => {
                        let _ = BitBlt(hdc, x, y, w, h, Some(cdc), x, y, SRCCOPY);
                    }
                }
            }
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_FADE => {
            tick();
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: our own window.
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_FADE);
            }
            STATE.with(|s| {
                if let Ok(mut s) = s.try_borrow_mut() {
                    if s.hwnd == Some(hwnd) {
                        s.hwnd = None;
                    }
                    s.timer_running = false;
                }
            });
            LRESULT(0)
        }
        // SAFETY: default processing for messages we don't handle.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Move/resize to a new virtual-screen rect (display change) and re-apply z-order below
/// `target.insert_after`.
pub fn reposition(target: &Target, screen_rect: RECT) {
    let Some(hwnd) = hwnd() else { return };
    let (x, y, w, h) = client_rect(target, screen_rect);
    // SAFETY: our own window; no STATE borrow is held.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(target.insert_after.unwrap_or(HWND_TOP)),
            x,
            y,
            w,
            h,
            SWP_NOACTIVATE,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, FindWindowW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

    fn pump(ms: u128) {
        let t = Instant::now();
        while t.elapsed().as_millis() < ms {
            let mut m = MSG::default();
            // SAFETY: standard message pump on the test thread.
            unsafe {
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&m);
                    DispatchMessageW(&m);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn frame(shift: u32, levels: usize) -> Frame {
        let (w, h) = (400u32, 300u32);
        let levels = (0..levels)
            .map(|k| {
                let mut bgra = Vec::with_capacity((w * h * 4) as usize);
                for y in 0..h {
                    for x in 0..w {
                        bgra.extend_from_slice(&[
                            ((x + shift) % 256) as u8,
                            (y % 256) as u8,
                            (40 * k as u32 % 256) as u8,
                            255,
                        ]);
                    }
                }
                bgra
            })
            .collect();
        Frame {
            origin_x: 0,
            origin_y: 0,
            width: w,
            height: h,
            levels,
        }
    }

    #[test]
    fn plan_and_alpha() {
        use Animation::*;
        // Fade / single level: strongest, alpha = p.
        assert_eq!(level_plan(0.5, Fade, 5), (4, None));
        assert_eq!(level_plan(0.5, Smooth, 1), (0, None));
        assert_eq!(window_alpha(0.5, Fade, 5), 0.5);
        // Smooth, 5 levels.
        assert_eq!(window_alpha(0.1, Smooth, 5), 0.5);
        assert_eq!(window_alpha(0.2, Smooth, 5), 1.0);
        assert_eq!(level_plan(0.1, Smooth, 5), (0, None));
        assert_eq!(level_plan(0.0, Smooth, 5), (0, None));
        let (lo, b) = level_plan(0.6, Smooth, 5); // x = 3, seg = 2
        assert_eq!(lo, 2);
        assert!((b.unwrap().1 - 0.0).abs() < 1e-5 && b.unwrap().0 == 3);
        let (lo, b) = level_plan(1.0, Smooth, 5); // clamp to n-2, f = 1
        assert_eq!((lo, b.map(|b| b.0)), (3, Some(4)));
        assert!((b.unwrap().1 - 1.0).abs() < 1e-5);
    }

    #[test]
    #[ignore]
    fn fade_on_progman() {
        // SAFETY: plain lookup.
        let parent = unsafe { FindWindowW(w!("Progman"), PCWSTR::null()) }.expect("Progman");
        let target = Target {
            layout: crate::desktop::Layout::Modern,
            parent,
            insert_after: None,
        };
        let r = RECT {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        };
        let p = || STATE.with(|s| s.borrow().p);
        create(&target, r).expect("create");
        assert!(is_alive());
        set_visible(true);
        for anim in [Animation::Smooth, Animation::Fade, Animation::Off] {
            set_animation(anim);
            set_frame(frame(0, if anim == Animation::Smooth { 5 } else { 1 }));
            pump(if anim == Animation::Off { 50 } else { 120 });
            if anim != Animation::Off {
                let mid = p();
                assert!(mid > 0.0 && mid < 1.0, "{anim:?} mid-progress {mid}");
            }
            pump(400);
            assert_eq!(p(), 1.0, "{anim:?} reached 1");
            // Intensity change while fully shown crossfades (not in Off).
            set_frame(frame(100, if anim == Animation::Smooth { 5 } else { 1 }));
            pump(400);
            assert!(
                STATE.with(|s| s.borrow().prev.is_none()),
                "{anim:?} crossfade finished"
            );
            set_visible(false);
            if anim == Animation::Off {
                pump(20);
            } else {
                pump(450);
            }
            assert_eq!(p(), 0.0);
            assert!(!STATE.with(|s| s.borrow().shown), "{anim:?} hidden");
            set_visible(true);
        }
        set_visible(false);
        pump(100);
        destroy();
        destroy();
        assert!(!is_alive());
    }
}

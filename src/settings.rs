//! The settings window: a custom-painted, dark-themed, single-instance top-level window.
//!
//! Opened by a left click on the tray icon (or tray menu ▸ Settings…). Controls (in focus order):
//! Blur slider, Dim slider, "Blur when" dropdown, "Animation" dropdown, "Enabled" toggle,
//! "Start with Windows" toggle, "Pause during fullscreen apps" toggle, then an "Ignored apps"
//! section: an "Add ▾" button (lists open apps) and one removable row per ignored exe name
//! (up to 6 rows visible, the mouse wheel scrolls longer lists). Every change is sent straight to `crate::apply_settings`
//! (main debounces the wallpaper rebuild).
//!
//! Painting is fully custom: a memory DC + bitmap per WM_PAINT (double buffered), anti-aliased
//! shapes via GDI+ (flat API), text via GDI (Segoe UI Variable Text, falling back to Segoe UI).
//! `paint()` is a pure function of `State`, which lets the `settings_render_snapshot` test render
//! the UI offscreen.
//!
//! Re-entrancy rule (docs/architecture.md): the `STATE` borrow is never held across
//! `apply_settings`, `TrackPopupMenu`, `SetCapture`, `DestroyWindow`, `SetWindowPos`, ….

use std::cell::RefCell;
use std::sync::OnceLock;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, GetMonitorInfoW,
    GetTextFaceW, InvalidateRect, MonitorFromPoint, MonitorFromWindow, ScreenToClient,
    SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DRAW_TEXT_FORMAT, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
    HDC, HFONT, MONITORINFO, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, TRANSPARENT,
};
use windows::Win32::Graphics::GdiPlus::{
    FillModeAlternate, GdipAddPathArc, GdipClosePathFigure, GdipCreateFromHDC, GdipCreatePath,
    GdipCreatePen1, GdipCreateSolidFill, GdipDeleteBrush, GdipDeleteGraphics, GdipDeletePath,
    GdipDeletePen, GdipDrawLine, GdipDrawPath, GdipFillEllipse, GdipFillPath, GdipSetSmoothingMode,
    GdiplusStartup, GdiplusStartupInput, GdiplusStartupOutput, GpBrush, GpGraphics, GpPath, GpPen,
    GpSolidFill, SmoothingModeAntiAlias, UnitPixel,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{LoadIconMetric, LIM_LARGE, LIM_SMALL, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    VIRTUAL_KEY, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_NEXT, VK_PRIOR,
    VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::autostart;
use crate::config::{Animation, BlurMode, Config};
use crate::detect;

// ---------------------------------------------------------------- palette

type Rgb = (u8, u8, u8);
// User palette: #2E2C2F #475B63 #729B79 #BACDB0 #F3E8EE.
const BG: Rgb = (0x2E, 0x2C, 0x2F); // charcoal
const PANEL: Rgb = (0x34, 0x38, 0x3C); // charcoal tinted 25% toward #475B63
const TRACK: Rgb = (0x47, 0x5B, 0x63); // slate
const ACCENT: Rgb = (0x72, 0x9B, 0x79); // sage
const ACCENT_HI: Rgb = (0xBA, 0xCD, 0xB0); // light sage (hover / active)
const TEXT: Rgb = (0xF3, 0xE8, 0xEE); // off-white
const TEXT2: Rgb = (0xBA, 0xCD, 0xB0); // light sage (secondary text)
const DIVIDER: Rgb = (0x3A, 0x43, 0x49); // charcoal/slate 50% mix

fn cref(c: Rgb) -> COLORREF {
    COLORREF(u32::from(c.0) | (u32::from(c.1) << 8) | (u32::from(c.2) << 16))
}

fn argb(c: Rgb, a: u8) -> u32 {
    (u32::from(a) << 24) | (u32::from(c.0) << 16) | (u32::from(c.1) << 8) | u32::from(c.2)
}

// ---------------------------------------------------------------- layout (logical px @ 96 DPI)

const CLIENT_W: i32 = 400;
const CARD_MARGIN: i32 = 12;
const PAD: i32 = 16;
const SCREEN_MARGIN: i32 = 12;
const THUMB_R: f32 = 7.0;
const PILL_W: i32 = 36;
const PILL_H: i32 = 20;
const DROP_W: i32 = 264;
const DROP_H: i32 = 28;
/// Top of the ignored-apps list and height of one row (logical px).
const LIST_TOP: i32 = 344;
const ROW_H: i32 = 26;
const MAX_ROWS: usize = 6;

const NCTL: usize = 8;
const C_BLUR: usize = 0;
const C_DIM: usize = 1;
const C_MODE: usize = 2;
const C_ANIM: usize = 3;
const C_ENABLED: usize = 4;
const C_AUTOSTART: usize = 5;
const C_PAUSE: usize = 6;
const C_ADD: usize = 7;
/// Focus / hit ids from here on are the ✕ buttons of the visible list rows (`FIRST_X + row`).
const FIRST_X: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Slider,
    Dropdown,
    Toggle,
    Button,
    Remove,
}

const KINDS: [Kind; NCTL] = [
    Kind::Slider,
    Kind::Slider,
    Kind::Dropdown,
    Kind::Dropdown,
    Kind::Toggle,
    Kind::Toggle,
    Kind::Toggle,
    Kind::Button,
];

const LABELS: [&str; NCTL] = [
    "Blur",
    "Dim",
    "Blur when",
    "Animation",
    "Enabled",
    "Start with Windows",
    "Pause during fullscreen apps",
    "Ignored apps",
];

fn kind_of(id: usize) -> Kind {
    KINDS.get(id).copied().unwrap_or(Kind::Remove)
}

/// Number of list rows shown for a list of `len` entries.
fn visible_rows(len: usize) -> usize {
    len.min(MAX_ROWS)
}

#[derive(Clone, Copy, Default)]
struct Ctl {
    label: RECT,
    value: RECT,
    /// Mouse-interactive area.
    hit: RECT,
    /// Where the focus ring goes.
    ring: RECT,
}

#[derive(Clone, Copy, Default)]
struct Row {
    name: RECT,
    x: RECT,
}

#[derive(Clone, Copy, Default)]
struct Layout {
    client: (i32, i32),
    card: RECT,
    ctl: [Ctl; NCTL],
    dividers: [i32; 3],
    /// Visible list rows (`n_rows` of them are valid), and the area the wheel scrolls.
    rows: [Row; MAX_ROWS],
    n_rows: usize,
    list: RECT,
}

fn scale(v: i32, dpi: u32) -> i32 {
    (v * dpi as i32 + 48) / 96
}

fn rc(l: i32, t: i32, r: i32, b: i32, dpi: u32) -> RECT {
    RECT {
        left: scale(l, dpi),
        top: scale(t, dpi),
        right: scale(r, dpi),
        bottom: scale(b, dpi),
    }
}

fn compute_layout(dpi: u32, n_rows: usize) -> Layout {
    let x0 = CARD_MARGIN + PAD;
    let x1 = CLIENT_W - CARD_MARGIN - PAD;
    let n_rows = n_rows.min(MAX_ROWS);
    let list_bottom = LIST_TOP + n_rows.max(1) as i32 * ROW_H;
    let client_h = list_bottom + PAD + CARD_MARGIN;
    let mut l = Layout {
        client: (scale(CLIENT_W, dpi), scale(client_h, dpi)),
        card: rc(
            CARD_MARGIN,
            CARD_MARGIN,
            CLIENT_W - CARD_MARGIN,
            client_h - CARD_MARGIN,
            dpi,
        ),
        ctl: [Ctl::default(); NCTL],
        dividers: [scale(123, dpi), scale(200, dpi), scale(304, dpi)],
        rows: [Row::default(); MAX_ROWS],
        n_rows,
        list: rc(x0, LIST_TOP, x1, list_bottom, dpi),
    };
    for (i, y) in [(C_BLUR, 28), (C_DIM, 76)] {
        let hit = rc(x0, y + 22, x1, y + 42, dpi);
        l.ctl[i] = Ctl {
            label: rc(x0, y, x0 + 160, y + 20, dpi),
            value: rc(x1 - 80, y, x1, y + 20, dpi),
            hit,
            ring: RECT {
                left: hit.left - scale(3, dpi),
                top: hit.top - scale(2, dpi),
                right: hit.right + scale(3, dpi),
                bottom: hit.bottom + scale(2, dpi),
            },
        };
    }
    for (i, y) in [(C_MODE, 128), (C_ANIM, 164)] {
        let hit = rc(x1 - DROP_W, y, x1, y + DROP_H, dpi);
        l.ctl[i] = Ctl {
            label: rc(x0, y, x1 - DROP_W - 8, y + DROP_H, dpi),
            value: hit,
            hit,
            ring: hit,
        };
    }
    for (i, y) in [(C_ENABLED, 208), (C_AUTOSTART, 240), (C_PAUSE, 272)] {
        let row_h = 24;
        let pill = rc(
            x1 - PILL_W,
            y + (row_h - PILL_H) / 2,
            x1,
            y + (row_h - PILL_H) / 2 + PILL_H,
            dpi,
        );
        l.ctl[i] = Ctl {
            label: rc(x0, y, x1 - PILL_W - 8, y + row_h, dpi),
            value: pill,
            hit: rc(x0, y, x1, y + row_h, dpi),
            ring: pill,
        };
    }
    let add = rc(x1 - 64, 314, x1, 338, dpi);
    l.ctl[C_ADD] = Ctl {
        label: rc(x0, 314, x1 - 72, 338, dpi),
        value: add,
        hit: add,
        ring: add,
    };
    for (k, row) in l.rows.iter_mut().enumerate().take(n_rows) {
        let y = LIST_TOP + k as i32 * ROW_H;
        *row = Row {
            name: rc(x0, y, x1 - 40, y + ROW_H, dpi),
            x: rc(x1 - 26, y + 2, x1 - 2, y + ROW_H - 2, dpi),
        };
    }
    l
}

// ---------------------------------------------------------------- state

struct State {
    hwnd: HWND,
    dpi: u32,
    font: HFONT,
    font_semi: HFONT,
    icons: [HICON; 2],
    layout: Layout,
    cfg: Config,
    autostart: bool,
    /// Index of the first visible ignored-app row.
    scroll: usize,
    hover: Option<usize>,
    focus: usize,
    /// Draw the focus ring (set by keyboard use, cleared by mouse use).
    kbd: bool,
    drag: Option<usize>,
    tracking: bool,
    popup: bool,
}

impl State {
    fn new(dpi: u32, cfg: Config, autostart: bool) -> State {
        let (font, font_semi) = make_fonts(dpi);
        State {
            hwnd: HWND::default(),
            dpi,
            font,
            font_semi,
            icons: [HICON::default(); 2],
            layout: compute_layout(dpi, visible_rows(cfg.ignore.len())),
            cfg,
            autostart,
            scroll: 0,
            hover: None,
            focus: 0,
            kbd: false,
            drag: None,
            tracking: false,
            popup: false,
        }
    }

    fn set_dpi(&mut self, dpi: u32) {
        free_fonts(self.font, self.font_semi);
        (self.font, self.font_semi) = make_fonts(dpi);
        self.dpi = dpi;
        self.layout = compute_layout(dpi, visible_rows(self.cfg.ignore.len()));
    }

    /// Number of focusable ids (static controls + visible ✕ buttons).
    fn n_focus(&self) -> usize {
        FIRST_X + self.layout.n_rows
    }
}

impl Drop for State {
    fn drop(&mut self) {
        free_fonts(self.font, self.font_semi);
        for h in self.icons {
            if !h.is_invalid() {
                // SAFETY: icons were loaded by us with LoadIconMetric and the window is gone.
                let _ = unsafe { DestroyIcon(h) };
            }
        }
    }
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn invalidate(hwnd: HWND) {
    // SAFETY: plain invalidate of our own window; no synchronous message dispatch.
    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
}

fn same_cfg(a: &Config, b: &Config) -> bool {
    a.enabled == b.enabled
        && a.mode == b.mode
        && a.animation == b.animation
        && a.blur == b.blur
        && a.dim == b.dim
        && a.pause_fullscreen == b.pause_fullscreen
        && a.ignore == b.ignore
}

// ---------------------------------------------------------------- fonts

fn free_fonts(a: HFONT, b: HFONT) {
    for f in [a, b] {
        if !f.is_invalid() {
            // SAFETY: fonts were created by make_fonts and are not selected into a live DC.
            let _ = unsafe { DeleteObject(f.into()) };
        }
    }
}

fn make_font(dpi: u32, weight: i32, face: &str) -> HFONT {
    let height = -((10 * dpi as i32 + 36) / 72);
    let face = HSTRING::from(face);
    // SAFETY: plain font creation; `face` outlives the call.
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            PCWSTR(face.as_ptr()),
        )
    }
}

/// Does the font that GDI actually picked carry `face` as its face name?
fn font_has_face(font: HFONT, face: &str) -> bool {
    // SAFETY: temporary memory DC, font selected and deselected before the DC is deleted.
    unsafe {
        let dc = CreateCompatibleDC(None);
        let old = SelectObject(dc, font.into());
        let mut buf = [0u16; 64];
        let n = GetTextFaceW(dc, Some(&mut buf)) as usize;
        SelectObject(dc, old);
        let _ = DeleteDC(dc);
        let got = String::from_utf16_lossy(&buf[..n.saturating_sub(1).min(buf.len())]);
        got.eq_ignore_ascii_case(face)
    }
}

fn make_fonts(dpi: u32) -> (HFONT, HFONT) {
    const PREFERRED: &str = "Segoe UI Variable Text";
    let mut regular = make_font(dpi, 400, PREFERRED);
    let face = if font_has_face(regular, PREFERRED) {
        PREFERRED
    } else {
        free_fonts(regular, HFONT::default());
        regular = make_font(dpi, 400, "Segoe UI");
        "Segoe UI"
    };
    (regular, make_font(dpi, 600, face))
}

// ---------------------------------------------------------------- GDI+ helpers

fn gdip_init() {
    static TOKEN: OnceLock<usize> = OnceLock::new();
    TOKEN.get_or_init(|| {
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            ..Default::default()
        };
        let mut out = GdiplusStartupOutput::default();
        let mut token = 0usize;
        // SAFETY: valid in/out pointers; the token is intentionally never shut down (process lifetime).
        let _ = unsafe { GdiplusStartup(&mut token, &input, &mut out) };
        token
    });
}

type RectF = (f32, f32, f32, f32); // x, y, w, h

fn rf(r: &RECT) -> RectF {
    (
        r.left as f32,
        r.top as f32,
        (r.right - r.left) as f32,
        (r.bottom - r.top) as f32,
    )
}

fn inset(r: RectF, d: f32) -> RectF {
    (r.0 + d, r.1 + d, r.2 - 2.0 * d, r.3 - 2.0 * d)
}

struct Gfx(*mut GpGraphics);

impl Gfx {
    fn new(hdc: HDC) -> Option<Gfx> {
        gdip_init();
        let mut g: *mut GpGraphics = std::ptr::null_mut();
        // SAFETY: valid HDC and out pointer; the graphics object is freed in Drop.
        let st = unsafe { GdipCreateFromHDC(hdc, &mut g) };
        if st.0 != 0 || g.is_null() {
            return None;
        }
        // SAFETY: g is a valid graphics object.
        let _ = unsafe { GdipSetSmoothingMode(g, SmoothingModeAntiAlias) };
        Some(Gfx(g))
    }

    fn with_brush(&self, color: u32, f: impl FnOnce(*mut GpGraphics, *mut GpBrush)) {
        let mut b: *mut GpSolidFill = std::ptr::null_mut();
        // SAFETY: creating, using and deleting a solid brush; null-checked.
        unsafe {
            let _ = GdipCreateSolidFill(color, &mut b);
            if !b.is_null() {
                f(self.0, b as *mut GpBrush);
                let _ = GdipDeleteBrush(b as *mut GpBrush);
            }
        }
    }

    fn with_pen(&self, color: u32, width: f32, f: impl FnOnce(*mut GpGraphics, *mut GpPen)) {
        let mut p: *mut GpPen = std::ptr::null_mut();
        // SAFETY: creating, using and deleting a pen; null-checked.
        unsafe {
            let _ = GdipCreatePen1(color, width, UnitPixel, &mut p);
            if !p.is_null() {
                f(self.0, p);
                let _ = GdipDeletePen(p);
            }
        }
    }

    fn with_round_path(&self, r: RectF, rad: f32, f: impl FnOnce(*mut GpGraphics, *mut GpPath)) {
        let (x, y, w, h) = r;
        let rad = rad.min(w / 2.0).min(h / 2.0).max(0.0);
        let d = rad * 2.0;
        let mut p: *mut GpPath = std::ptr::null_mut();
        // SAFETY: path built, used and deleted here; null-checked.
        unsafe {
            let _ = GdipCreatePath(FillModeAlternate, &mut p);
            if p.is_null() {
                return;
            }
            let _ = GdipAddPathArc(p, x, y, d, d, 180.0, 90.0);
            let _ = GdipAddPathArc(p, x + w - d, y, d, d, 270.0, 90.0);
            let _ = GdipAddPathArc(p, x + w - d, y + h - d, d, d, 0.0, 90.0);
            let _ = GdipAddPathArc(p, x, y + h - d, d, d, 90.0, 90.0);
            let _ = GdipClosePathFigure(p);
            f(self.0, p);
            let _ = GdipDeletePath(p);
        }
    }

    fn fill_rrect(&self, r: RectF, rad: f32, c: u32) {
        self.with_round_path(r, rad, |g, p| {
            self.with_brush(c, |_, b| {
                // SAFETY: valid graphics, brush and path.
                let _ = unsafe { GdipFillPath(g, b, p) };
            })
        });
    }

    /// Outline drawn inside `r`.
    fn stroke_rrect(&self, r: RectF, rad: f32, width: f32, c: u32) {
        self.with_round_path(
            inset(r, width / 2.0),
            (rad - width / 2.0).max(0.0),
            |g, p| {
                self.with_pen(c, width, |_, pen| {
                    // SAFETY: valid graphics, pen and path.
                    let _ = unsafe { GdipDrawPath(g, pen, p) };
                })
            },
        );
    }

    fn fill_circle(&self, cx: f32, cy: f32, r: f32, c: u32) {
        self.with_brush(c, |g, b| {
            // SAFETY: valid graphics and brush.
            let _ = unsafe { GdipFillEllipse(g, b, cx - r, cy - r, 2.0 * r, 2.0 * r) };
        });
    }

    fn line(&self, a: (f32, f32), b: (f32, f32), width: f32, c: u32) {
        self.with_pen(c, width, |g, pen| {
            // SAFETY: valid graphics and pen.
            let _ = unsafe { GdipDrawLine(g, pen, a.0, a.1, b.0, b.1) };
        });
    }
}

impl Drop for Gfx {
    fn drop(&mut self) {
        // SAFETY: created by GdipCreateFromHDC and freed exactly once.
        let _ = unsafe { GdipDeleteGraphics(self.0) };
    }
}

// ---------------------------------------------------------------- painting

fn slider_value(cfg: &Config, i: usize) -> u8 {
    if i == C_BLUR {
        cfg.blur
    } else {
        cfg.dim
    }
}

fn toggle_value(st: &State, i: usize) -> bool {
    match i {
        C_ENABLED => st.cfg.enabled,
        C_PAUSE => st.cfg.pause_fullscreen,
        _ => st.autostart,
    }
}

fn dropdown_text(cfg: &Config, i: usize) -> &'static str {
    if i == C_MODE {
        cfg.mode.label()
    } else {
        cfg.animation.label()
    }
}

/// x range the thumb centre travels over for slider `i`.
fn slider_span(st: &State, i: usize) -> (f32, f32) {
    let r = scale_f(THUMB_R, st.dpi);
    let h = &st.layout.ctl[i].hit;
    (h.left as f32 + r, h.right as f32 - r)
}

fn scale_f(v: f32, dpi: u32) -> f32 {
    v * dpi as f32 / 96.0
}

fn draw_text(hdc: HDC, font: HFONT, color: Rgb, r: &RECT, flags: DRAW_TEXT_FORMAT, s: &str) {
    let mut buf: Vec<u16> = s.encode_utf16().collect();
    let mut r = *r;
    // SAFETY: font selected for the duration of the call and restored; buf/r are valid.
    unsafe {
        let old = SelectObject(hdc, font.into());
        SetTextColor(hdc, cref(color));
        DrawTextW(
            hdc,
            &mut buf,
            &mut r,
            flags | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        SelectObject(hdc, old);
    }
}

/// Paint the whole settings UI into `hdc` (a memory DC of `size` pixels).
fn paint(hdc: HDC, st: &State, size: (i32, i32)) {
    let dpi = st.dpi;
    let sf = |v: f32| scale_f(v, dpi);
    // SAFETY: brush created and deleted here; hdc is a valid DC.
    unsafe {
        let br = CreateSolidBrush(cref(BG));
        FillRect(
            hdc,
            &RECT {
                left: 0,
                top: 0,
                right: size.0,
                bottom: size.1,
            },
            br,
        );
        let _ = DeleteObject(br.into());
        SetBkMode(hdc, TRANSPARENT);
    }

    // Pass 1: shapes.
    if let Some(g) = Gfx::new(hdc) {
        g.fill_rrect(rf(&st.layout.card), sf(10.0), argb(PANEL, 255));
        for y in st.layout.dividers {
            let x0 = st.layout.ctl[0].hit.left as f32;
            let x1 = st.layout.ctl[0].hit.right as f32;
            g.line(
                (x0, y as f32),
                (x1, y as f32),
                1.0_f32.max(sf(1.0)),
                argb(DIVIDER, 255),
            );
        }
        let hair = 1.0_f32.max(sf(1.0));
        for (i, (c, kind)) in st
            .layout
            .ctl
            .iter()
            .zip(KINDS.iter())
            .enumerate()
            .take(NCTL)
        {
            let hot = st.hover == Some(i) || st.drag == Some(i);
            match *kind {
                Kind::Button => {
                    let b = rf(&c.hit);
                    g.fill_rrect(b, sf(6.0), argb(BG, 255));
                    g.stroke_rrect(
                        b,
                        sf(6.0),
                        hair,
                        argb(if hot { ACCENT } else { TRACK }, 255),
                    );
                    let cx = b.0 + b.2 - sf(14.0);
                    let cy = b.1 + b.3 / 2.0;
                    let d = sf(3.0);
                    let w = hair.max(sf(1.5));
                    g.line(
                        (cx - d, cy - d / 2.0),
                        (cx, cy + d / 2.0),
                        w,
                        argb(TEXT2, 255),
                    );
                    g.line(
                        (cx, cy + d / 2.0),
                        (cx + d, cy - d / 2.0),
                        w,
                        argb(TEXT2, 255),
                    );
                }
                Kind::Remove => {}
                Kind::Slider => {
                    let (x0, x1) = slider_span(st, i);
                    let cy = (c.hit.top + c.hit.bottom) as f32 / 2.0;
                    let th = sf(4.0);
                    let v = f32::from(slider_value(&st.cfg, i)) / 100.0;
                    let tx = x0 + (x1 - x0) * v;
                    let track = (
                        c.hit.left as f32 + sf(THUMB_R) - th / 2.0,
                        cy - th / 2.0,
                        x1 - x0 + th,
                        th,
                    );
                    g.fill_rrect(track, th / 2.0, argb(TRACK, 255));
                    let fill = (track.0, track.1, tx - track.0 + th / 2.0, th);
                    g.fill_rrect(fill, th / 2.0, argb(ACCENT, 255));
                    let r = sf(if hot { THUMB_R + 1.5 } else { THUMB_R });
                    g.fill_circle(tx, cy, r + sf(2.0), argb(BG, 255));
                    g.fill_circle(tx, cy, r, argb(if hot { ACCENT_HI } else { ACCENT }, 255));
                }
                Kind::Dropdown => {
                    let b = rf(&c.hit);
                    g.fill_rrect(b, sf(6.0), argb(BG, 255));
                    g.stroke_rrect(
                        b,
                        sf(6.0),
                        hair,
                        argb(if hot { ACCENT } else { TRACK }, 255),
                    );
                    // chevron
                    let cx = b.0 + b.2 - sf(16.0);
                    let cy = b.1 + b.3 / 2.0;
                    let d = sf(3.5);
                    let w = hair.max(sf(1.5));
                    g.line(
                        (cx - d, cy - d / 2.0),
                        (cx, cy + d / 2.0),
                        w,
                        argb(TEXT2, 255),
                    );
                    g.line(
                        (cx, cy + d / 2.0),
                        (cx + d, cy - d / 2.0),
                        w,
                        argb(TEXT2, 255),
                    );
                }
                Kind::Toggle => {
                    let on = toggle_value(st, i);
                    let p = rf(&c.value);
                    let rad = p.3 / 2.0;
                    g.fill_rrect(p, rad, argb(if on { ACCENT } else { TRACK }, 255));
                    if hot {
                        g.stroke_rrect(
                            p,
                            rad,
                            hair,
                            argb(if on { ACCENT_HI } else { ACCENT }, 255),
                        );
                    }
                    let kr = sf(7.0);
                    let kx = if on { p.0 + p.2 - rad } else { p.0 + rad };
                    g.fill_circle(kx, p.1 + rad, kr, argb(if on { TEXT } else { TEXT2 }, 255));
                }
            }
        }
        // Ignored-app rows: ✕ buttons and the scrollbar.
        for k in 0..st.layout.n_rows {
            let x = rf(&st.layout.rows[k].x);
            let hot = st.hover == Some(FIRST_X + k);
            if hot {
                g.fill_rrect(x, sf(6.0), argb(TRACK, 255));
            }
            let (cx, cy, d) = (x.0 + x.2 / 2.0, x.1 + x.3 / 2.0, sf(3.5));
            let col = argb(if hot { ACCENT_HI } else { TEXT2 }, 255);
            let w = hair.max(sf(1.5));
            g.line((cx - d, cy - d), (cx + d, cy + d), w, col);
            g.line((cx - d, cy + d), (cx + d, cy - d), w, col);
        }
        let len = st.cfg.ignore.len();
        if len > MAX_ROWS {
            let l = st.layout.list;
            let (h, top) = ((l.bottom - l.top) as f32, l.top as f32);
            let th = (h * MAX_ROWS as f32 / len as f32).max(sf(12.0));
            let off = (h - th) * st.scroll as f32 / (len - MAX_ROWS) as f32;
            let sx = l.right as f32 + sf(7.0);
            g.fill_rrect((sx, top, sf(3.0), h), sf(1.5), argb(TRACK, 255));
            g.fill_rrect((sx, top + off, sf(3.0), th), sf(1.5), argb(ACCENT, 255));
        }
        if st.kbd && st.focus < st.n_focus() {
            let ring = if st.focus >= FIRST_X {
                st.layout.rows[st.focus - FIRST_X].x
            } else {
                st.layout.ctl[st.focus].ring
            };
            let rr = (
                ring.left as f32 - sf(2.0),
                ring.top as f32 - sf(2.0),
                (ring.right - ring.left) as f32 + sf(4.0),
                (ring.bottom - ring.top) as f32 + sf(4.0),
            );
            let rad = match kind_of(st.focus) {
                Kind::Toggle => rr.3 / 2.0,
                Kind::Remove => sf(8.0),
                _ => sf(8.0),
            };
            g.stroke_rrect(rr, rad, hair, argb(ACCENT, 255));
        }
    }

    // Pass 2: text.
    for i in 0..NCTL {
        let c = &st.layout.ctl[i];
        draw_text(hdc, st.font_semi, TEXT, &c.label, DT_LEFT, LABELS[i]);
        match KINDS[i] {
            Kind::Slider => {
                let t = format!("{}%", slider_value(&st.cfg, i));
                draw_text(hdc, st.font, TEXT2, &c.value, DT_RIGHT, &t);
            }
            Kind::Dropdown => {
                let mut r = c.hit;
                r.left += scale(10, dpi);
                r.right -= scale(26, dpi);
                draw_text(
                    hdc,
                    st.font,
                    TEXT,
                    &r,
                    DT_LEFT | DT_END_ELLIPSIS,
                    dropdown_text(&st.cfg, i),
                );
            }
            Kind::Button => {
                let mut r = c.hit;
                r.left += scale(12, dpi);
                r.right -= scale(22, dpi);
                draw_text(hdc, st.font, TEXT, &r, DT_LEFT, "Add");
            }
            Kind::Toggle | Kind::Remove => {}
        }
    }
    let first = st.scroll.min(st.cfg.ignore.len());
    for (k, name) in st
        .cfg
        .ignore
        .iter()
        .skip(first)
        .take(st.layout.n_rows)
        .enumerate()
    {
        draw_text(
            hdc,
            st.font,
            TEXT,
            &st.layout.rows[k].name,
            DT_LEFT | DT_END_ELLIPSIS,
            name,
        );
    }
    if st.cfg.ignore.is_empty() {
        let mut r = st.layout.list;
        r.bottom = r.top + scale(ROW_H, dpi);
        draw_text(
            hdc,
            st.font,
            TEXT2,
            &r,
            DT_LEFT,
            "Apps you add here never trigger the blur.",
        );
    }
}

// ---------------------------------------------------------------- hit testing & actions

fn pt_in(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn hit_test(st: &State, x: i32, y: i32) -> Option<usize> {
    let slop = scale(4, st.dpi);
    let ctl = (0..NCTL).find(|&i| {
        let mut r = st.layout.ctl[i].hit;
        if KINDS[i] == Kind::Slider {
            r.top -= slop;
            r.bottom += slop;
        }
        pt_in(&r, x, y)
    });
    ctl.or_else(|| {
        (0..st.layout.n_rows)
            .find(|&k| pt_in(&st.layout.rows[k].x, x, y))
            .map(|k| FIRST_X + k)
    })
}

/// Mutate the cached config; if it changed, repaint and hand it to main (borrow released first).
fn update_cfg(f: impl FnOnce(&mut Config)) {
    let r = with_state(|st| {
        let mut c = st.cfg.clone();
        f(&mut c);
        if same_cfg(&c, &st.cfg) {
            None
        } else {
            st.cfg = c.clone();
            Some((c, st.hwnd))
        }
    })
    .flatten();
    if let Some((c, h)) = r {
        invalidate(h);
        crate::apply_settings(c);
        sync_size();
    }
}

/// Recompute the layout for the current list length (clamping the scroll offset and focus) and,
/// if the client height changed, resize the window keeping its bottom edge fixed.
fn sync_size() {
    let r = with_state(|st| {
        st.scroll = st.scroll.min(st.cfg.ignore.len().saturating_sub(MAX_ROWS));
        let new = compute_layout(st.dpi, visible_rows(st.cfg.ignore.len()));
        let changed = new.client != st.layout.client;
        st.layout = new;
        if st.focus >= st.n_focus() {
            st.focus = if st.layout.n_rows == 0 {
                C_ADD
            } else {
                st.n_focus() - 1
            };
        }
        (st.hwnd, st.dpi, new.client, changed)
    });
    let Some((hwnd, dpi, client, changed)) = r else {
        return;
    };
    if hwnd.is_invalid() {
        return;
    }
    invalidate(hwnd);
    if !changed {
        return;
    }
    // SAFETY: operating on our own window; no state borrow is held (SetWindowPos sends WM_SIZE etc.).
    unsafe {
        let style = WINDOW_STYLE(GetWindowLongW(hwnd, GWL_STYLE) as u32);
        let mut frame = RECT {
            left: 0,
            top: 0,
            right: client.0,
            bottom: client.1,
        };
        let _ = AdjustWindowRectExForDpi(&mut frame, style, false, WINDOW_EX_STYLE(0), dpi);
        let (ww, wh) = (frame.right - frame.left, frame.bottom - frame.top);
        let mut cur = RECT::default();
        if GetWindowRect(hwnd, &mut cur).is_err() {
            return;
        }
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let top = if GetMonitorInfoW(mon, &mut mi).as_bool() {
            (cur.bottom - wh).max(mi.rcWork.top)
        } else {
            cur.bottom - wh
        };
        let _ = SetWindowPos(
            hwnd,
            None,
            cur.left,
            top,
            ww,
            wh,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

fn scroll_by(delta: i32) {
    let h = with_state(|st| {
        let max = st.cfg.ignore.len().saturating_sub(MAX_ROWS) as i32;
        let n = (st.scroll as i32 + delta).clamp(0, max) as usize;
        let changed = n != st.scroll;
        st.scroll = n;
        st.hover = None;
        changed.then_some(st.hwnd)
    })
    .flatten();
    if let Some(h) = h {
        invalidate(h);
    }
}

fn set_slider(i: usize, v: i32) {
    let v = v.clamp(0, 100) as u8;
    update_cfg(|c| {
        if i == C_BLUR {
            c.blur = v;
        } else {
            c.dim = v;
        }
    });
}

fn nudge_slider(i: usize, delta: i32) {
    let cur = with_state(|st| i32::from(slider_value(&st.cfg, i))).unwrap_or(0);
    set_slider(i, cur + delta);
}

fn slider_from_x(i: usize, x: i32) {
    let v = with_state(|st| {
        let (x0, x1) = slider_span(st, i);
        (((x as f32 - x0) / (x1 - x0)).clamp(0.0, 1.0) * 100.0).round() as i32
    });
    if let Some(v) = v {
        set_slider(i, v);
    }
}

fn toggle(i: usize) {
    if i == C_ENABLED {
        update_cfg(|c| c.enabled = !c.enabled);
    } else if i == C_PAUSE {
        update_cfg(|c| c.pause_fullscreen = !c.pause_fullscreen);
    } else {
        let Some(want) = with_state(|st| !st.autostart) else {
            return;
        };
        if let Err(e) = autostart::set_enabled(want) {
            log!("autostart: {e}");
        }
        // Re-read the real state: a failed write reverts the switch.
        let actual = autostart::is_enabled();
        if let Some(h) = with_state(|st| {
            st.autostart = actual;
            st.hwnd
        }) {
            invalidate(h);
        }
    }
}

fn open_dropdown(i: usize) {
    let Some((hwnd, cfg, hit)) = with_state(|st| {
        if st.popup {
            return None;
        }
        st.popup = true;
        Some((st.hwnd, st.cfg.clone(), st.layout.ctl[i].hit))
    })
    .flatten() else {
        return;
    };
    let mut pt = POINT {
        x: hit.left,
        y: hit.bottom + 2,
    };
    // SAFETY: converting a client point of our own window; menu built, tracked and destroyed here
    // with no state borrow held (TrackPopupMenu pumps messages into our wndproc).
    let chosen = unsafe {
        let _ = ClientToScreen(hwnd, &mut pt);
        let Ok(menu) = CreatePopupMenu() else {
            with_state(|st| st.popup = false);
            return;
        };
        if i == C_MODE {
            for (n, m) in BlurMode::ALL.iter().enumerate() {
                let f = if *m == cfg.mode {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(menu, f, n + 1, &HSTRING::from(m.label()));
            }
        } else {
            for (n, a) in Animation::ALL.iter().enumerate() {
                let f = if *a == cfg.animation {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(menu, f, n + 1, &HSTRING::from(a.label()));
            }
        }
        let r = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN,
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
    with_state(|st| {
        st.popup = false;
        st.hover = None;
    });
    if chosen > 0 {
        if i == C_MODE {
            if let Some(m) = BlurMode::ALL.get(chosen - 1) {
                update_cfg(|c| c.mode = *m);
            }
        } else if let Some(a) = Animation::ALL.get(chosen - 1) {
            update_cfg(|c| c.animation = *a);
        }
    }
    invalidate(hwnd);
}

/// "Add ▾": pick one of the currently open apps to ignore.
fn open_add() {
    let Some((hwnd, ignore, hit)) = with_state(|st| {
        if st.popup {
            return None;
        }
        st.popup = true;
        Some((st.hwnd, st.cfg.ignore.clone(), st.layout.ctl[C_ADD].hit))
    })
    .flatten() else {
        return;
    };
    let mut own = crate::own_windows();
    own.push(hwnd);
    let names: Vec<String> = detect::open_app_names(&own)
        .into_iter()
        .filter(|n| !ignore.contains(n))
        .collect();
    // Right-align the menu with the button.
    let mut pt = POINT {
        x: hit.right,
        y: hit.bottom + 2,
    };
    // SAFETY: converting a client point of our own window; menu built, tracked and destroyed here
    // with no state borrow held (TrackPopupMenu pumps messages into our wndproc).
    let chosen = unsafe {
        let _ = ClientToScreen(hwnd, &mut pt);
        let Ok(menu) = CreatePopupMenu() else {
            with_state(|st| st.popup = false);
            return;
        };
        if names.is_empty() {
            let _ = AppendMenuW(
                menu,
                MF_STRING | MF_GRAYED,
                0,
                &HSTRING::from("No other apps open"),
            );
        }
        for (n, name) in names.iter().enumerate() {
            let _ = AppendMenuW(menu, MF_STRING, n + 1, &HSTRING::from(name.as_str()));
        }
        let r = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTALIGN | TPM_TOPALIGN,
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
    with_state(|st| {
        st.popup = false;
        st.hover = None;
    });
    if let Some(name) = chosen.checked_sub(1).and_then(|n| names.get(n)) {
        let name = name.clone();
        update_cfg(|c| {
            c.ignore.push(name);
            c.ignore.sort();
            c.ignore.dedup();
        });
    }
    invalidate(hwnd);
}

/// Remove the ignored app shown in visible row `k`.
fn remove_row(k: usize) {
    let Some(idx) = with_state(|st| st.scroll + k) else {
        return;
    };
    update_cfg(|c| {
        if idx < c.ignore.len() {
            c.ignore.remove(idx);
        }
    });
}

fn activate(i: usize) {
    match kind_of(i) {
        Kind::Dropdown => open_dropdown(i),
        Kind::Toggle => toggle(i),
        Kind::Button => open_add(),
        Kind::Remove => remove_row(i - FIRST_X),
        Kind::Slider => {}
    }
}

// ---------------------------------------------------------------- window procedure

fn lo_i16(l: LPARAM) -> i32 {
    i32::from(l.0 as i16)
}

fn hi_i16(l: LPARAM) -> i32 {
    i32::from((l.0 >> 16) as i16)
}

fn on_paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: BeginPaint/EndPaint pair on our window; the memory DC/bitmap are created and freed
    // here. The state borrow covers GDI drawing only, which never dispatches messages to us.
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        let (w, h) = (client.right - client.left, client.bottom - client.top);
        if w > 0 && h > 0 {
            let mem = CreateCompatibleDC(Some(hdc));
            let bmp = CreateCompatibleBitmap(hdc, w, h);
            let old = SelectObject(mem, bmp.into());
            if with_state(|st| paint(mem, st, (w, h))).is_some() {
                let _ = BitBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
            }
            SelectObject(mem, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem);
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

fn on_key(hwnd: HWND, vk: u16) {
    let key = VIRTUAL_KEY(vk);
    if key == VK_ESCAPE {
        // SAFETY: destroying our own window from its own thread; no borrow held.
        let _ = unsafe { DestroyWindow(hwnd) };
        return;
    }
    let (focus, kind) = match with_state(|st| {
        let f = st.focus.min(st.n_focus() - 1);
        (f, kind_of(f))
    }) {
        Some(v) => v,
        None => return,
    };
    if key == VK_TAB {
        // SAFETY: reading key state.
        let shift = unsafe { GetKeyState(i32::from(VK_SHIFT.0)) } < 0;
        with_state(|st| {
            let n = st.n_focus();
            st.focus = if shift {
                (st.focus + n - 1) % n
            } else {
                (st.focus + 1) % n
            };
            st.kbd = true;
        });
    } else {
        with_state(|st| st.kbd = true);
        match kind {
            Kind::Slider => match key {
                VK_LEFT | VK_DOWN => nudge_slider(focus, -1),
                VK_RIGHT | VK_UP => nudge_slider(focus, 1),
                VK_PRIOR => nudge_slider(focus, 10),
                VK_NEXT => nudge_slider(focus, -10),
                VK_HOME => set_slider(focus, 0),
                VK_END => set_slider(focus, 100),
                _ => {}
            },
            Kind::Remove => match key {
                VK_SPACE | VK_RETURN | VK_DELETE => activate(focus),
                VK_DOWN => {
                    let k = focus - FIRST_X;
                    let more = with_state(|st| k + 1 < st.layout.n_rows).unwrap_or(false);
                    if more {
                        with_state(|st| st.focus = focus + 1);
                    } else {
                        scroll_by(1);
                    }
                }
                VK_UP => {
                    if focus > FIRST_X {
                        with_state(|st| st.focus = focus - 1);
                    } else {
                        scroll_by(-1);
                    }
                }
                _ => {}
            },
            _ => {
                if key == VK_SPACE || key == VK_RETURN {
                    activate(focus);
                }
            }
        }
    }
    invalidate(hwnd);
}

fn on_mouse_move(hwnd: HWND, x: i32, y: i32) {
    let drag = with_state(|st| st.drag).flatten();
    if let Some(i) = drag {
        slider_from_x(i, x);
        return;
    }
    let need_track = with_state(|st| {
        let h = hit_test(st, x, y);
        let mut changed = false;
        if h != st.hover {
            st.hover = h;
            changed = true;
        }
        let t = !st.tracking;
        st.tracking = true;
        (changed, t)
    });
    if let Some((changed, track)) = need_track {
        if changed {
            invalidate(hwnd);
        }
        if track {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            // SAFETY: tme fully initialised.
            let _ = unsafe { TrackMouseEvent(&mut tme) };
        }
    }
}

fn on_dpi_changed(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
    let dpi = (wparam.0 & 0xFFFF) as u32;
    // SAFETY: for WM_DPICHANGED lParam points at the suggested RECT.
    let r = unsafe { (lparam.0 as *const RECT).as_ref() }.copied();
    if let Some(r) = r {
        // SAFETY: resizing our own window; no borrow held (this sends WM_SIZE etc.).
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
    }
    with_state(|st| st.set_dpi(dpi.max(48)));
    invalidate(hwnd);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            on_paint(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            on_mouse_move(hwnd, lo_i16(lparam), hi_i16(lparam));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if with_state(|st| {
                st.tracking = false;
                st.hover = None;
            })
            .is_some()
            {
                invalidate(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = (lo_i16(lparam), hi_i16(lparam));
            let hit = with_state(|st| {
                let h = hit_test(st, x, y);
                if let Some(i) = h {
                    st.focus = i;
                    st.kbd = false;
                    if kind_of(i) == Kind::Slider {
                        st.drag = Some(i);
                    }
                }
                h
            })
            .flatten();
            if let Some(i) = hit {
                match kind_of(i) {
                    Kind::Slider => {
                        slider_from_x(i, x);
                        // SAFETY: capturing the mouse for our own window.
                        let _ = unsafe { SetCapture(hwnd) };
                    }
                    _ => activate(i),
                }
                invalidate(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let was_drag = with_state(|st| st.drag.take().is_some()).unwrap_or(false);
            if was_drag {
                // SAFETY: releasing our own capture (sends WM_CAPTURECHANGED; no borrow held).
                let _ = unsafe { ReleaseCapture() };
                invalidate(hwnd);
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            with_state(|st| st.drag = None);
            invalidate(hwnd);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let notches = i32::from((wparam.0 >> 16) as i16) / 120;
            let mut pt = POINT {
                x: lo_i16(lparam),
                y: hi_i16(lparam),
            };
            // SAFETY: converting a screen point to our client space.
            let _ = unsafe { ScreenToClient(hwnd, &mut pt) };
            let target = with_state(|st| hit_test(st, pt.x, pt.y)).flatten();
            let in_list = with_state(|st| pt_in(&st.layout.list, pt.x, pt.y)).unwrap_or(false);
            if let Some(i) = target.filter(|&i| kind_of(i) == Kind::Slider) {
                if notches != 0 {
                    nudge_slider(i, notches * 5);
                }
            } else if in_list && notches != 0 {
                scroll_by(-notches);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            on_key(hwnd, wparam.0 as u16);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            if (lparam.0 & 0xFFFF) as u32 == HTCLIENT {
                let mut pt = POINT::default();
                // SAFETY: reading the cursor position and converting to client space.
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                    let _ = ScreenToClient(hwnd, &mut pt);
                }
                let over = with_state(|st| hit_test(st, pt.x, pt.y))
                    .flatten()
                    .is_some();
                if over {
                    // SAFETY: loading and setting a stock cursor.
                    unsafe {
                        if let Ok(c) = LoadCursorW(None, IDC_HAND) {
                            SetCursor(Some(c));
                        }
                    }
                    return LRESULT(1);
                }
            }
            // SAFETY: default processing.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_DPICHANGED => {
            on_dpi_changed(hwnd, wparam, lparam);
            LRESULT(0)
        }
        WM_DESTROY => {
            // Take the state out first; its Drop frees fonts and icons.
            let st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.take()));
            drop(st);
            LRESULT(0)
        }
        // SAFETY: default processing.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ---------------------------------------------------------------- public API

pub fn is_open() -> bool {
    with_state(|st| !st.hwnd.is_invalid()).unwrap_or(false)
}

/// Re-read the config (e.g. after the tray menu toggled "Enabled") and repaint.
pub fn refresh() {
    if !is_open() {
        return;
    }
    let Some(cfg) = crate::current_config() else {
        return;
    };
    if let Some(h) = with_state(|st| {
        st.cfg = cfg;
        st.hwnd
    }) {
        if !h.is_invalid() {
            invalidate(h);
            sync_size();
        }
    }
}

pub fn close() {
    if let Some(h) = with_state(|st| st.hwnd) {
        if !h.is_invalid() {
            // SAFETY: destroying our own window from its own thread; no borrow held.
            let _ = unsafe { DestroyWindow(h) };
        }
    }
}

fn dwm_set<T>(hwnd: HWND, attr: windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE, v: &T) {
    // SAFETY: `v` points at a value of the size we pass; failures (older Windows) are ignored.
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            attr,
            v as *const T as *const core::ffi::c_void,
            std::mem::size_of::<T>() as u32,
        )
    };
}

/// Create the settings window, or bring the existing one to the front.
pub fn open(owner_hint: HWND) {
    if let Some(h) = with_state(|st| st.hwnd) {
        if !h.is_invalid() {
            // SAFETY: operating on our own window.
            unsafe {
                if IsIconic(h).as_bool() {
                    let _ = ShowWindow(h, SW_RESTORE);
                }
                let _ = SetForegroundWindow(h);
            }
            return;
        }
    }
    let Some(cfg) = crate::current_config() else {
        return;
    };
    // SAFETY: null module name = current exe.
    let Ok(hm) = (unsafe { GetModuleHandleW(None) }) else {
        return;
    };
    let hinstance = HINSTANCE(hm.0);

    // Primary monitor work area + DPI (the window is placed there, bottom-right).
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mut dpi = 96u32;
    // SAFETY: valid out pointers.
    unsafe {
        let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let _ = GetMonitorInfoW(mon, &mut mi);
        let (mut dx, mut dy) = (0u32, 0u32);
        if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0 {
            dpi = dx;
        }
    }
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
    let client = compute_layout(dpi, visible_rows(cfg.ignore.len())).client;
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: client.0,
        bottom: client.1,
    };
    // SAFETY: valid RECT.
    let _ = unsafe { AdjustWindowRectExForDpi(&mut frame, style, false, WINDOW_EX_STYLE(0), dpi) };
    let (ww, wh) = (frame.right - frame.left, frame.bottom - frame.top);
    let margin = scale(SCREEN_MARGIN, dpi);
    let x = mi.rcWork.right - ww - margin;
    let y = mi.rcWork.bottom - wh - margin;

    gdip_init();
    STATE.with(|c| *c.borrow_mut() = Some(State::new(dpi, cfg.clone(), autostart::is_enabled())));

    let class = w!("blurwall_settings");
    // SAFETY: stock cursor; class registration fails harmlessly when already registered.
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: hinstance,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: wc fully initialised.
    let _ = unsafe { RegisterClassExW(&wc) };

    let owner = if owner_hint.is_invalid() {
        None
    } else {
        Some(owner_hint)
    };
    // SAFETY: class registered above. No state borrow is held (creation sends messages to wndproc).
    let created = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("blurwall settings"),
            style,
            x,
            y,
            ww,
            wh,
            owner,
            None,
            Some(hinstance),
            None,
        )
    };
    let Ok(hwnd) = created else {
        log!("settings window creation failed");
        STATE.with(|c| *c.borrow_mut() = None);
        return;
    };

    // Dark title bar (Win10 20H1+/Win11) and Win11 caption/border colours and rounded corners.
    dwm_set(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &1i32);
    dwm_set(hwnd, DWMWA_CAPTION_COLOR, &cref(BG).0);
    dwm_set(hwnd, DWMWA_TEXT_COLOR, &cref(TEXT).0);
    dwm_set(hwnd, DWMWA_BORDER_COLOR, &cref(TRACK).0);
    dwm_set(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_ROUND.0);

    // Icons (resource id 1).
    let mut icons = [HICON::default(); 2];
    for (n, (lim, which)) in [(LIM_SMALL, ICON_SMALL), (LIM_LARGE, ICON_BIG)]
        .into_iter()
        .enumerate()
    {
        // SAFETY: MAKEINTRESOURCE id 1; icons are owned by State and destroyed in its Drop.
        // (Integer resource id disguised as a pointer, by Win32 convention — not a dangling ptr.)
        #[allow(clippy::manual_dangling_ptr)]
        if let Ok(icon) =
            unsafe { LoadIconMetric(Some(hinstance), PCWSTR(1usize as *const u16), lim) }
        {
            icons[n] = icon;
            // SAFETY: icon handle stays alive as long as the window.
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(which as usize)),
                    Some(LPARAM(icon.0 as isize)),
                );
            }
        }
    }
    let real_dpi = unsafe { GetDpiForWindow(hwnd) };
    with_state(|st| {
        st.hwnd = hwnd;
        st.icons = icons;
        if real_dpi != 0 && real_dpi != st.dpi {
            st.set_dpi(real_dpi);
        }
    });

    // SAFETY: showing/activating our own window.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    invalidate(hwnd);
}

// ---------------------------------------------------------------- offscreen snapshot test

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BLUR_DEFAULT;
    use windows::Win32::Graphics::Gdi::{
        CreateDIBSection, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };

    fn render(st: &State, path: &str) {
        let (w, h) = st.layout.client;
        let bmi = BITMAPINFO {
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
        // SAFETY: offscreen DIB + DC created and freed here; `bits` is valid for w*h*4 bytes
        // while the bitmap lives.
        let rgba = unsafe {
            let dc = CreateCompatibleDC(None);
            let bmp =
                CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).expect("dib");
            let old = SelectObject(dc, bmp.into());
            paint(dc, st, (w, h));
            let src = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
            let mut out = Vec::with_capacity(src.len());
            for px in src.chunks_exact(4) {
                out.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
            SelectObject(dc, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(dc);
            out
        };
        image::save_buffer(path, &rgba, w as u32, h as u32, image::ColorType::Rgba8).expect("png");
    }

    #[test]
    #[ignore]
    fn settings_render_snapshot() {
        let cfg = Config {
            enabled: true,
            mode: BlurMode::AnyWindow,
            animation: Animation::Smooth,
            blur: BLUR_DEFAULT,
            dim: 0,
            ignore: Vec::new(),
            pause_fullscreen: false,
        };
        let st = State::new(96, cfg.clone(), false);
        render(&st, "target/settings_preview.png");

        let cfg2 = Config {
            blur: 72,
            dim: 25,
            mode: BlurMode::MaximizedOnly,
            pause_fullscreen: true,
            ignore: ["rainmeter.exe", "spotify.exe", "yasb.exe"]
                .map(String::from)
                .to_vec(),
            ..cfg
        };
        let mut st2 = State::new(144, cfg2, true);
        st2.hover = Some(FIRST_X + 1);
        st2.focus = C_ENABLED;
        st2.kbd = true;
        render(&st2, "target/settings_preview_150.png");
    }
}

//! Loading each monitor's wallpaper, blurring it, and composing a virtual-screen frame.
//!
//! Pipeline per monitor (IDesktopWallpaper):
//!   path = GetWallpaper(monitor_id); if empty/unreadable → %APPDATA%\Microsoft\Windows\Themes\TranscodedWallpaper
//!   rect = GetMonitorRECT(monitor_id) (physical px)
//!   position = GetPosition(): Center/Tile/Stretch/Fit/Fill/Span; each monitor gets a full-res
//!   "monitor canvas" matching what Windows draws (Span: one canvas for the union of all monitors,
//!   cut per monitor). Then per blur level k of n:
//!   target full-res sigma s_k = blur_sigma(blur) * 8 * k / n; downscale by
//!   d = clamp(round(s_k / 2), 1, 8) (Triangle), Gaussian blur with sigma s_k / d, upscale to
//!   monitor size (CatmullRom); write into level k's buffer at (rect.left - vx, rect.top - vy).
//!   n = 1 gives the single strongest image. blur == 0 skips blurring entirely (every level is
//!   the unblurred canvas).
//! After blurring, level k of n is darkened by dim*k/n percent.
//! Area not covered by any monitor = GetBackgroundColor().
//! If IDesktopWallpaper fails entirely, use TranscodedWallpaper for the whole virtual screen.

use crate::config::blur_sigma;
use image::imageops::{self, FilterType};
use image::{Rgba, RgbaImage};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::UI::Shell::{
    DesktopWallpaper, IDesktopWallpaper, DESKTOP_WALLPAPER_POSITION, DWPOS_CENTER, DWPOS_FILL,
    DWPOS_FIT, DWPOS_SPAN, DWPOS_STRETCH, DWPOS_TILE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, PostMessageW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

/// A composed, blurred image covering the whole virtual screen.
pub struct Frame {
    /// Virtual-screen origin this frame was built for (physical px).
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
    /// One buffer per blur level, ordered lightest -> strongest (the last level is the full
    /// blur strength). Each is top-down BGRA, 4 bytes per pixel, alpha = 255, len = width*height*4
    /// (ready to copy into a 32-bit top-down DIB section). Never empty.
    pub levels: Vec<Vec<u8>>,
}

/// Everything a frame build needs.
#[derive(Clone, Copy, Debug)]
pub struct BuildParams {
    /// Blur strength percent (0..=100); 0 = no blur.
    pub blur: u8,
    /// Number of blur levels (>= 1), lightest -> strongest.
    pub levels: usize,
    /// Darkening of the strongest level in percent (0..=100). Level k of n is darkened by dim*k/n %.
    pub dim: u8,
}

/// Spawn a worker thread that calls `build_frame(params)` and posts the result:
/// `PostMessageW(notify, crate::WM_APP_FRAME_READY, WPARAM(generation as usize), LPARAM(Box::into_raw(Box<Frame>) as isize))`.
/// On build failure: logs and posts nothing. If PostMessageW fails, the Box is reclaimed and dropped.
/// The receiver must take ownership with `Box::from_raw`.
pub fn spawn_build(notify: HWND, generation: u64, params: BuildParams) {
    // HWND wraps a raw pointer and is not Send; carry it as an integer.
    let raw = notify.0 as isize;
    let spawned = std::thread::Builder::new()
        .name("blurwall-blur".into())
        .spawn(move || {
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            match build_frame(params) {
                Ok(frame) => {
                    let ptr = Box::into_raw(Box::new(frame));
                    // SAFETY: PostMessageW is safe to call from any thread with any HWND value;
                    // on success ownership of `ptr` passes to the receiver.
                    let res = unsafe {
                        PostMessageW(
                            Some(hwnd),
                            crate::WM_APP_FRAME_READY,
                            WPARAM(generation as usize),
                            LPARAM(ptr as isize),
                        )
                    };
                    if let Err(e) = res {
                        log!("wallpaper: PostMessageW failed: {e}");
                        // SAFETY: the post failed, so nobody else holds `ptr`; it came from
                        // Box::into_raw above.
                        drop(unsafe { Box::from_raw(ptr) });
                    }
                }
                Err(e) => log!("wallpaper: build_frame failed: {e}"),
            }
        });
    if let Err(e) = spawned {
        log!("wallpaper: failed to spawn blur thread: {e}");
    }
}

/// COM apartment guard: uninitialises only if this guard initialised COM.
struct ComGuard(bool);

impl ComGuard {
    fn new() -> ComGuard {
        // SAFETY: plain COM initialisation for the current thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // S_OK and S_FALSE both need a matching CoUninitialize; RPC_E_CHANGED_MODE does not.
        ComGuard(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful CoInitializeEx in `new` on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

fn transcoded_wallpaper_path() -> Option<String> {
    let appdata = std::env::var("APPDATA").ok()?;
    Some(format!(
        r"{appdata}\Microsoft\Windows\Themes\TranscodedWallpaper"
    ))
}

fn load_image(path: &str) -> Result<RgbaImage, String> {
    let img = image::ImageReader::open(path)
        .map_err(|e| format!("open {path}: {e}"))?
        .with_guessed_format()
        .map_err(|e| format!("guess format {path}: {e}"))?
        .decode()
        .map_err(|e| format!("decode {path}: {e}"))?;
    Ok(img.to_rgba8())
}

/// Decode-once cache keyed by path.
#[derive(Default)]
struct ImageCache(HashMap<String, Option<Arc<RgbaImage>>>);

impl ImageCache {
    fn get(&mut self, path: &str) -> Option<Arc<RgbaImage>> {
        if let Some(hit) = self.0.get(path) {
            return hit.clone();
        }
        let t = Instant::now();
        let loaded = match load_image(path) {
            Ok(img) => {
                log!(
                    "wallpaper: decoded {path} ({}x{}) in {:?}",
                    img.width(),
                    img.height(),
                    t.elapsed()
                );
                Some(Arc::new(img))
            }
            Err(e) => {
                log!("wallpaper: {e}");
                None
            }
        };
        self.0.insert(path.to_string(), loaded.clone());
        loaded
    }
}

/// Downscale factor and small-image sigma for level `k` (1..=n) of `n`.
/// Target full-resolution sigma s = sigma * 8 * k / n; d = clamp(round(s / 2), 1, 8).
/// sigma <= 0 gives (1, 0.0).
pub fn level_params(sigma: f32, k: usize, n: usize) -> (u32, f32) {
    if sigma <= 0.0 {
        return (1, 0.0);
    }
    let s = sigma * 8.0 * k as f32 / n.max(1) as f32;
    let d = ((s / 2.0).round() as i64).clamp(1, 8) as u32;
    (d, s / d as f32)
}

/// How Windows lays the wallpaper out on a monitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Center,
    Tile,
    Stretch,
    Fit,
    Fill,
    Span,
}

impl Layout {
    fn from_pos(pos: DESKTOP_WALLPAPER_POSITION) -> Layout {
        match pos {
            p if p == DWPOS_CENTER => Layout::Center,
            p if p == DWPOS_TILE => Layout::Tile,
            p if p == DWPOS_STRETCH => Layout::Stretch,
            p if p == DWPOS_FIT => Layout::Fit,
            p if p == DWPOS_SPAN => Layout::Span,
            p if p == DWPOS_FILL => Layout::Fill,
            other => {
                log!("wallpaper: unknown position {}, treating as Fill", other.0);
                Layout::Fill
            }
        }
    }
}

/// Placement (x, y, w, h) in the destination of the source scaled uniformly to fit inside it,
/// centered ("Fit").
pub fn fit_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> (u32, u32, u32, u32) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return (0, 0, dst_w.max(1), dst_h.max(1));
    }
    let (sw, sh, dw, dh) = (src_w as u64, src_h as u64, dst_w as u64, dst_h as u64);
    let (w, h) = if sw * dh > dw * sh {
        (dw, ((sh * dw) as f64 / sw as f64).round() as u64)
    } else {
        (((sw * dh) as f64 / sh as f64).round() as u64, dh)
    };
    let (w, h) = (w.clamp(1, dw), h.clamp(1, dh));
    (
        ((dw - w) / 2) as u32,
        ((dh - h) / 2) as u32,
        w as u32,
        h as u32,
    )
}

/// Placement (x, y, w, h) of the source at native size centered in the destination ("Center").
/// x/y are negative when the source is larger than the destination (it is then cropped).
pub fn center_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> (i64, i64, u32, u32) {
    (
        (dst_w as i64 - src_w as i64).div_euclid(2),
        (dst_h as i64 - src_h as i64).div_euclid(2),
        src_w,
        src_h,
    )
}

/// Bounding rect (left, top, right, bottom) of a set of monitor rects.
pub fn union_rect(rects: &[(i32, i32, i32, i32)]) -> Option<(i32, i32, i32, i32)> {
    rects
        .iter()
        .copied()
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))
}

/// A monitor's sub-rectangle (x, y, w, h) inside the span canvas whose origin is `union`'s top-left.
pub fn span_sub_rect(
    union: (i32, i32, i32, i32),
    rect: (i32, i32, i32, i32),
) -> (u32, u32, u32, u32) {
    (
        (rect.0 - union.0) as u32,
        (rect.1 - union.1) as u32,
        (rect.2 - rect.0) as u32,
        (rect.3 - rect.1) as u32,
    )
}

/// Fill: scale to cover and center-crop, producing exactly (w, h).
fn fill_canvas(src: &RgbaImage, w: u32, h: u32) -> RgbaImage {
    let (cx, cy, cw, ch) = fill_crop(src.width(), src.height(), w, h);
    let view = imageops::crop_imm(src, cx, cy, cw, ch);
    if (cw, ch) == (w, h) {
        view.to_image()
    } else {
        imageops::resize(&*view, w, h, FilterType::Triangle)
    }
}

/// Build the full-resolution (w, h) canvas Windows would draw for one monitor (non-Span modes;
/// Span is treated as Fill of the given size).
fn monitor_canvas(src: &RgbaImage, w: u32, h: u32, layout: Layout, bg: Rgba<u8>) -> RgbaImage {
    match layout {
        Layout::Fill | Layout::Span => fill_canvas(src, w, h),
        Layout::Stretch => imageops::resize(src, w, h, FilterType::Triangle),
        Layout::Fit => {
            let mut canvas = RgbaImage::from_pixel(w, h, bg);
            let (x, y, fw, fh) = fit_rect(src.width(), src.height(), w, h);
            let scaled = imageops::resize(src, fw, fh, FilterType::Triangle);
            imageops::replace(&mut canvas, &scaled, x as i64, y as i64);
            canvas
        }
        Layout::Center => {
            let mut canvas = RgbaImage::from_pixel(w, h, bg);
            let (x, y, _, _) = center_rect(src.width(), src.height(), w, h);
            imageops::replace(&mut canvas, src, x, y);
            canvas
        }
        Layout::Tile => {
            let mut canvas = RgbaImage::from_pixel(w, h, bg);
            let (sw, sh) = (src.width().max(1) as usize, src.height().max(1) as usize);
            for y in (0..h as usize).step_by(sh) {
                for x in (0..w as usize).step_by(sw) {
                    imageops::replace(&mut canvas, src, x as i64, y as i64);
                }
            }
            canvas
        }
    }
}

/// Blur an already laid-out canvas at one level: downscale by `d`, blur with `small_sigma`,
/// upscale to (w, h).
fn blur_level(canvas: &RgbaImage, w: u32, h: u32, d: u32, small_sigma: f32) -> RgbaImage {
    let sw = w.div_ceil(d).max(1);
    let sh = h.div_ceil(d).max(1);
    let small = imageops::resize(canvas, sw, sh, FilterType::Triangle);
    let blurred = imageops::blur(&small, small_sigma);
    if (sw, sh) == (w, h) {
        return blurred;
    }
    imageops::resize(&blurred, w, h, FilterType::CatmullRom)
}

/// Render every level (lightest -> strongest) for one monitor canvas of size (w, h).
fn render_levels(canvas: &RgbaImage, w: u32, h: u32, blur: u8, levels: usize) -> Vec<RgbaImage> {
    if blur == 0 {
        return (0..levels).map(|_| canvas.clone()).collect();
    }
    (1..=levels)
        .map(|k| {
            let t = Instant::now();
            let (d, sigma) = level_params(blur_sigma(blur), k, levels);
            let img = blur_level(canvas, w, h, d, sigma);
            log!(
                "wallpaper: level {k}/{levels} {w}x{h} (d={d}, sigma={sigma:.2}) in {:?}",
                t.elapsed()
            );
            img
        })
        .collect()
}

/// Brightness multiplier (0..=256, 256 = unchanged) for level `k` (1..=n) of `n` with `dim`
/// percent darkening on the strongest level: 256 * (1 - dim/100 * k/n), rounded.
pub fn dim_factor(dim: u8, k: usize, n: usize) -> u32 {
    let n = n.max(1) as u64;
    let dim = dim.min(100) as u64;
    let num = 256 * (100 * n - dim * (k as u64).min(n)) + 50 * n;
    (num / (100 * n)) as u32
}

/// Multiply B, G, R of a BGRA buffer by `factor / 256` (alpha untouched).
fn apply_dim(buf: &mut [u8], factor: u32) {
    if factor >= 256 {
        return;
    }
    for px in buf.chunks_exact_mut(4) {
        for c in &mut px[..3] {
            *c = ((*c as u32 * factor + 128) >> 8) as u8;
        }
    }
}

/// Copy `img` (RGBA) into the BGRA frame at (dx, dy), clipped to the frame bounds.
fn blit_bgra(frame: &mut [u8], fw: u32, fh: u32, img: &RgbaImage, dx: i64, dy: i64) {
    for y in 0..img.height() as i64 {
        let fy = dy + y;
        if fy < 0 || fy >= fh as i64 {
            continue;
        }
        for x in 0..img.width() as i64 {
            let fx = dx + x;
            if fx < 0 || fx >= fw as i64 {
                continue;
            }
            let p = img.get_pixel(x as u32, y as u32).0;
            let o = ((fy as usize) * fw as usize + fx as usize) * 4;
            frame[o] = p[2];
            frame[o + 1] = p[1];
            frame[o + 2] = p[0];
            frame[o + 3] = 255;
        }
    }
}

/// Build a frame synchronously on the calling thread (initialises COM MTA itself).
/// `params.levels` >= 1 (clamped); 1 yields just the strongest image.
pub fn build_frame(params: BuildParams) -> Result<Frame, String> {
    let levels = params.levels.max(1);
    let blur = params.blur.min(100);
    let total = Instant::now();
    let _com = ComGuard::new();

    // SAFETY: GetSystemMetrics has no preconditions.
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    if vw <= 0 || vh <= 0 {
        return Err(format!("invalid virtual screen size {vw}x{vh}"));
    }
    let (fw, fh) = (vw as u32, vh as u32);
    log!(
        "wallpaper: virtual screen origin ({vx},{vy}) size {fw}x{fh}, sigma {}, {levels} level(s), dim {}%",
        blur_sigma(blur),
        params.dim
    );

    let mut cache = ImageCache::default();
    let fallback_path = transcoded_wallpaper_path();

    // SAFETY: COM was initialised above; CLSCTX_ALL with the documented CLSID.
    let created: windows::core::Result<IDesktopWallpaper> =
        unsafe { CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL) };

    let mut frame = match created {
        Ok(dw) => compose_monitors(
            &dw,
            &mut cache,
            fallback_path.as_deref(),
            (vx, vy, fw, fh),
            blur,
            levels,
        ),
        Err(e) => {
            log!("wallpaper: IDesktopWallpaper unavailable: {e}");
            None
        }
    };

    if frame.is_none() {
        log!("wallpaper: falling back to TranscodedWallpaper for the whole virtual screen");
        let src = fallback_path
            .as_deref()
            .and_then(|p| cache.get(p))
            .ok_or_else(|| {
                "no usable wallpaper image (IDesktopWallpaper and TranscodedWallpaper both failed)"
                    .to_string()
            })?;
        let canvas = fill_canvas(&src, fw, fh);
        let bufs = render_levels(&canvas, fw, fh, blur, levels)
            .iter()
            .map(|img| {
                let mut buf = vec![0u8; fw as usize * fh as usize * 4];
                blit_bgra(&mut buf, fw, fh, img, 0, 0);
                buf
            })
            .collect();
        frame = Some(bufs);
    }

    let mut levels_buf = frame.unwrap_or_default();
    let n = levels_buf.len();
    if params.dim > 0 {
        for (i, buf) in levels_buf.iter_mut().enumerate() {
            apply_dim(buf, dim_factor(params.dim, i + 1, n));
        }
    }
    log!(
        "wallpaper: frame ({n} levels) built in {:?}",
        total.elapsed()
    );
    Ok(Frame {
        origin_x: vx,
        origin_y: vy,
        width: fw,
        height: fh,
        levels: levels_buf,
    })
}

/// One monitor as reported by IDesktopWallpaper.
struct Mon {
    index: u32,
    /// (left, top, right, bottom) in physical px.
    rect: (i32, i32, i32, i32),
    /// Wallpaper path, possibly empty.
    path: String,
}

/// Compose all monitors via IDesktopWallpaper. Returns None if there were no usable monitors.
fn compose_monitors(
    dw: &IDesktopWallpaper,
    cache: &mut ImageCache,
    fallback_path: Option<&str>,
    (vx, vy, fw, fh): (i32, i32, u32, u32),
    blur: u8,
    levels: usize,
) -> Option<Vec<Vec<u8>>> {
    // SAFETY: `dw` is a valid COM interface; these calls take no pointers from us.
    let count = unsafe { dw.GetMonitorDevicePathCount() }
        .map_err(|e| log!("wallpaper: monitor count: {e}"))
        .ok()?;
    // SAFETY: as above.
    let bg = unsafe { dw.GetBackgroundColor() }.map(|c| c.0).unwrap_or(0);
    // COLORREF is 0x00BBGGRR; frame is BGRA.
    let (r, g, b) = (
        (bg & 0xFF) as u8,
        ((bg >> 8) & 0xFF) as u8,
        ((bg >> 16) & 0xFF) as u8,
    );
    let bg_rgba = Rgba([r, g, b, 255]);
    let mut base = Vec::with_capacity(fw as usize * fh as usize * 4);
    for _ in 0..(fw as usize * fh as usize) {
        base.extend_from_slice(&[b, g, r, 255]);
    }
    let mut bufs: Vec<Vec<u8>> = (0..levels).map(|_| base.clone()).collect();
    drop(base);

    // SAFETY: as above.
    let layout = match unsafe { dw.GetPosition() } {
        Ok(pos) => Layout::from_pos(pos),
        Err(e) => {
            log!("wallpaper: GetPosition failed ({e}), assuming Fill");
            Layout::Fill
        }
    };
    log!("wallpaper: position mode {layout:?}");

    // Gather monitors first (Span needs the union of all rects).
    let mut mons: Vec<Mon> = Vec::new();
    for i in 0..count {
        // SAFETY: returns a CoTaskMem-allocated PWSTR that we free below.
        let id = match unsafe { dw.GetMonitorDevicePathAt(i) } {
            Ok(id) => id,
            Err(e) => {
                log!("wallpaper: monitor {i}: GetMonitorDevicePathAt: {e}");
                continue;
            }
        };
        let id_pcwstr = PCWSTR(id.0);
        // SAFETY: `id_pcwstr` is a valid NUL-terminated string until freed below.
        let rect = unsafe { dw.GetMonitorRECT(id_pcwstr) };
        // SAFETY: as above.
        let path = unsafe { dw.GetWallpaper(id_pcwstr) }
            .map(|p| {
                // SAFETY: p is a valid NUL-terminated string from COM; freed right after copying.
                let s = unsafe { p.to_string() }.unwrap_or_default();
                // SAFETY: allocated by COM with CoTaskMemAlloc.
                unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
                s
            })
            .unwrap_or_default();
        // SAFETY: `id` was allocated by COM and is no longer used.
        unsafe { CoTaskMemFree(Some(id.0 as *const _)) };

        let rect = match rect {
            Ok(r) => r,
            Err(e) => {
                log!("wallpaper: monitor {i}: GetMonitorRECT: {e}");
                continue;
            }
        };
        if rect.right - rect.left <= 0 || rect.bottom - rect.top <= 0 {
            log!("wallpaper: monitor {i}: empty rect, skipping");
            continue;
        }
        mons.push(Mon {
            index: i,
            rect: (rect.left, rect.top, rect.right, rect.bottom),
            path,
        });
    }

    // Resolve a monitor's source image, falling back to TranscodedWallpaper.
    let mut resolve = |path: &str| -> Option<(String, Arc<RgbaImage>)> {
        if !path.is_empty() {
            if let Some(img) = cache.get(path) {
                return Some((path.to_string(), img));
            }
        }
        let fb = fallback_path?;
        cache.get(fb).map(|img| (fb.to_string(), img))
    };

    // Span: one canvas over the union of all monitors, from the first monitor's image.
    let rects: Vec<_> = mons.iter().map(|m| m.rect).collect();
    let union = union_rect(&rects);
    let span_canvas = if layout == Layout::Span {
        let t = Instant::now();
        let canvas = union.and_then(|u| {
            let first = &mons[0];
            resolve(&first.path)
                .map(|(_, src)| fill_canvas(&src, (u.2 - u.0) as u32, (u.3 - u.1) as u32))
        });
        if canvas.is_some() {
            log!("wallpaper: span canvas built in {:?}", t.elapsed());
        }
        canvas
    } else {
        None
    };

    let mut drawn = 0;
    for m in &mons {
        let t = Instant::now();
        let (mw, mh) = ((m.rect.2 - m.rect.0) as u32, (m.rect.3 - m.rect.1) as u32);
        let (canvas, used) = if layout == Layout::Span {
            let (Some(span), Some(u)) = (&span_canvas, union) else {
                log!(
                    "wallpaper: monitor {}: no usable span image, leaving background color",
                    m.index
                );
                continue;
            };
            let (x, y, w, h) = span_sub_rect(u, m.rect);
            (
                imageops::crop_imm(span, x, y, w, h).to_image(),
                "span canvas".to_string(),
            )
        } else {
            let Some((used, src)) = resolve(&m.path) else {
                log!(
                    "wallpaper: monitor {}: no usable image, leaving background color",
                    m.index
                );
                continue;
            };
            (monitor_canvas(&src, mw, mh, layout, bg_rgba), used)
        };

        let imgs = render_levels(&canvas, mw, mh, blur, levels);
        for (buf, img) in bufs.iter_mut().zip(&imgs) {
            blit_bgra(
                buf,
                fw,
                fh,
                img,
                (m.rect.0 - vx) as i64,
                (m.rect.1 - vy) as i64,
            );
        }
        drawn += 1;
        log!(
            "wallpaper: monitor {} {mw}x{mh} at ({},{}) mode {layout:?} from {used} in {:?}",
            m.index,
            m.rect.0,
            m.rect.1,
            t.elapsed()
        );
    }
    if drawn == 0 {
        None
    } else {
        Some(bufs)
    }
}

/// Pure helper: for a source image of (src_w, src_h) and a destination of (dst_w, dst_h),
/// return the centered crop rect (x, y, w, h) in *source* pixels with the destination's aspect
/// ratio ("Fill" = scale-to-cover + center crop).
pub fn fill_crop(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> (u32, u32, u32, u32) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return (0, 0, src_w.max(1), src_h.max(1));
    }
    let (sw, sh, dw, dh) = (src_w as u64, src_h as u64, dst_w as u64, dst_h as u64);
    // Compare aspect ratios exactly: sw/sh vs dw/dh.
    let (cw, ch) = if sw * dh > dw * sh {
        // Source is wider: keep full height, crop width.
        let cw = ((sh * dw) as f64 / dh as f64).round() as u64;
        (cw.clamp(1, sw), sh)
    } else {
        let ch = ((sw * dh) as f64 / dw as f64).round() as u64;
        (sw, ch.clamp(1, sh))
    };
    let x = (sw - cw) / 2;
    let y = (sh - ch) / 2;
    (x as u32, y as u32, cw as u32, ch as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_wider_source() {
        assert_eq!(fill_crop(4000, 1000, 1000, 1000), (1500, 0, 1000, 1000));
        assert_eq!(fill_crop(3840, 1080, 1920, 1080), (960, 0, 1920, 1080));
    }

    #[test]
    fn crop_taller_source() {
        assert_eq!(fill_crop(1000, 4000, 1000, 1000), (0, 1500, 1000, 1000));
        assert_eq!(fill_crop(1080, 3840, 1920, 1080), (0, 1616, 1080, 608));
    }

    #[test]
    fn crop_same_aspect() {
        assert_eq!(fill_crop(1920, 1080, 960, 540), (0, 0, 1920, 1080));
        assert_eq!(fill_crop(1920, 1080, 1920, 1080), (0, 0, 1920, 1080));
    }

    #[test]
    fn crop_tiny_and_bounds() {
        assert_eq!(fill_crop(1, 1, 1920, 1080), (0, 0, 1, 1));
        let (x, y, w, h) = fill_crop(10_000, 3, 1, 1000);
        assert!(w >= 1 && h >= 1 && x + w <= 10_000 && y + h <= 3);
        let (x, y, w, h) = fill_crop(u32::MAX, u32::MAX, u32::MAX, 1);
        assert!(
            w >= 1
                && h >= 1
                && x as u64 + w as u64 <= u32::MAX as u64
                && y as u64 + h as u64 <= u32::MAX as u64
        );
    }

    #[test]
    fn fit_rects() {
        // Wide source in a 16:9 box: full width, letterboxed vertically.
        assert_eq!(fit_rect(4000, 1000, 1920, 1080), (0, 300, 1920, 480));
        // Tall source: full height, pillarboxed.
        assert_eq!(fit_rect(1000, 2000, 1920, 1080), (690, 0, 540, 1080));
        assert_eq!(fit_rect(1920, 1080, 1920, 1080), (0, 0, 1920, 1080));
        // Small source is upscaled to fit.
        assert_eq!(fit_rect(960, 540, 1920, 1080), (0, 0, 1920, 1080));
        let (x, y, w, h) = fit_rect(10_000, 3, 100, 100);
        assert!(w >= 1 && h >= 1 && x + w <= 100 && y + h <= 100);
    }

    #[test]
    fn center_rects() {
        assert_eq!(center_rect(100, 50, 1920, 1080), (910, 515, 100, 50));
        assert_eq!(center_rect(2000, 1200, 1920, 1080), (-40, -60, 2000, 1200));
        assert_eq!(center_rect(1920, 1080, 1920, 1080), (0, 0, 1920, 1080));
    }

    #[test]
    fn canvases() {
        let bg = Rgba([1, 2, 3, 255]);
        let mut src = RgbaImage::from_pixel(4, 2, Rgba([200, 0, 0, 255]));
        src.put_pixel(0, 0, Rgba([0, 200, 0, 255]));
        // Center: native size in the middle, background around.
        let c = monitor_canvas(&src, 8, 6, Layout::Center, bg);
        assert_eq!(c.dimensions(), (8, 6));
        assert_eq!(*c.get_pixel(0, 0), bg);
        assert_eq!(*c.get_pixel(2, 2), Rgba([0, 200, 0, 255]));
        // Center crop when larger than the monitor.
        let c = monitor_canvas(&src, 2, 2, Layout::Center, bg);
        assert_eq!(*c.get_pixel(0, 0), Rgba([200, 0, 0, 255]));
        // Tile restarts at the top-left.
        let c = monitor_canvas(&src, 9, 5, Layout::Tile, bg);
        assert_eq!(*c.get_pixel(0, 0), Rgba([0, 200, 0, 255]));
        assert_eq!(*c.get_pixel(4, 0), Rgba([0, 200, 0, 255]));
        assert_eq!(*c.get_pixel(8, 4), Rgba([0, 200, 0, 255]));
        // Fit: 4x2 into 8x8 -> 8x4 band centered, bars are background.
        let c = monitor_canvas(&src, 8, 8, Layout::Fit, bg);
        assert_eq!(*c.get_pixel(4, 0), bg);
        assert_eq!(*c.get_pixel(7, 7), bg);
        assert_ne!(*c.get_pixel(7, 4), bg);
        // Stretch / Fill give exact sizes.
        assert_eq!(
            monitor_canvas(&src, 7, 9, Layout::Stretch, bg).dimensions(),
            (7, 9)
        );
        assert_eq!(
            monitor_canvas(&src, 7, 9, Layout::Fill, bg).dimensions(),
            (7, 9)
        );
    }

    #[test]
    fn span_sub_rects() {
        let a = (0, 0, 1920, 1080);
        let b = (1920, -200, 1920 + 2560, -200 + 1440);
        let u = union_rect(&[a, b]).unwrap();
        assert_eq!(u, (0, -200, 4480, 1240));
        assert_eq!(span_sub_rect(u, a), (0, 200, 1920, 1080));
        assert_eq!(span_sub_rect(u, b), (1920, 0, 2560, 1440));
        assert_eq!(union_rect(&[]), None);
    }

    #[test]
    fn dim_levels() {
        assert_eq!(dim_factor(0, 3, 5), 256);
        // Strongest level of 5 with 40%: 0.6 * 256 = 153.6 -> 154.
        assert_eq!(dim_factor(40, 5, 5), 154);
        // Level 1 of 5 with 20%: 1 - 0.04 = 0.96 -> 245.76 -> 246.
        assert_eq!(dim_factor(20, 1, 5), 246);
        assert_eq!(dim_factor(40, 1, 1), 154);
        // 100% dim: black at the strongest level, half at the middle.
        assert_eq!(dim_factor(100, 5, 5), 0);
        assert_eq!(dim_factor(100, 1, 1), 0);
        assert_eq!(dim_factor(100, 1, 2), 128);
        assert_eq!(dim_factor(100, 1, 5), 205);
        let mut black = vec![200u8, 100, 50, 255];
        apply_dim(&mut black, dim_factor(100, 3, 3));
        assert_eq!(black, vec![0, 0, 0, 255]);
        let mut buf = vec![200u8, 100, 50, 255, 255, 0, 10, 255];
        apply_dim(&mut buf, dim_factor(40, 1, 1));
        assert_eq!(buf, vec![120, 60, 30, 255, 153, 0, 6, 255]);
        let mut same = vec![9u8, 8, 7, 255];
        apply_dim(&mut same, 256);
        assert_eq!(same, vec![9, 8, 7, 255]);
    }

    #[test]
    fn level_schedule() {
        // Single level, sigma 4: 1/8-scale pipeline.
        assert_eq!(level_params(4.0, 1, 1), (8, 4.0));
        // Zero sigma: no division by zero, d = 1.
        assert_eq!(level_params(0.0, 1, 1), (1, 0.0));
        assert_eq!(level_params(0.0, 3, 5), (1, 0.0));
        // Medium, 5 levels: s = 6.4, 12.8, 19.2, 25.6, 32.
        let ps: Vec<_> = (1..=5).map(|k| level_params(4.0, k, 5)).collect();
        assert_eq!(ps[0].0, 3);
        assert!((ps[0].1 - 6.4 / 3.0).abs() < 1e-4);
        assert_eq!(ps[4], (8, 4.0));
        // Downscale factor is monotonic and always within 1..=8.
        for sigma in [1.0f32, 2.0, 4.0, 7.0, 11.0, 14.0] {
            for n in [1usize, 5] {
                let mut last = 0;
                for k in 1..=n {
                    let (d, s) = level_params(sigma, k, n);
                    assert!((1..=8).contains(&d) && d >= last && s > 0.0);
                    last = d;
                }
            }
        }
        // Tiny sigma never goes below d = 1.
        assert_eq!(level_params(1.0, 1, 5).0, 1);
    }

    #[test]
    fn render_levels_get_blurrier() {
        // Checkerboard: blur reduces contrast, so the variance falls as levels increase.
        let mut src = RgbaImage::new(128, 96);
        for (x, y, p) in src.enumerate_pixels_mut() {
            let v = if (x / 8 + y / 8) % 2 == 0 { 255 } else { 0 };
            *p = image::Rgba([v, v, v, 255]);
        }
        let imgs = render_levels(&src, 128, 96, 14, 3);
        assert_eq!(imgs.len(), 3);
        let var = |im: &RgbaImage| {
            let n = (im.width() * im.height()) as f64;
            let mean = im.pixels().map(|p| p.0[0] as f64).sum::<f64>() / n;
            im.pixels()
                .map(|p| (p.0[0] as f64 - mean).powi(2))
                .sum::<f64>()
                / n
        };
        assert!(imgs.iter().all(|i| i.dimensions() == (128, 96)));
        assert!(var(&imgs[0]) > var(&imgs[1]) && var(&imgs[1]) > var(&imgs[2]));
        assert_eq!(render_levels(&src, 128, 96, 30, 1).len(), 1);
    }

    #[test]
    fn zero_blur_returns_canvas_unchanged() {
        let mut src = RgbaImage::new(16, 8);
        for (x, y, p) in src.enumerate_pixels_mut() {
            *p = Rgba([(x * 16) as u8, (y * 30) as u8, (x + y) as u8, 255]);
        }
        let imgs = render_levels(&src, 16, 8, 0, 3);
        assert_eq!(imgs.len(), 3);
        assert!(imgs.iter().all(|i| *i == src));
        // dim 0 leaves the BGRA buffer untouched at every level.
        let mut buf = vec![10u8, 20, 30, 255];
        apply_dim(&mut buf, dim_factor(0, 3, 3));
        assert_eq!(buf, vec![10, 20, 30, 255]);
    }

    #[test]
    #[ignore]
    fn smoke_build_frame() {
        let t = Instant::now();
        let n = 5;
        let frame = build_frame(BuildParams {
            blur: 30,
            levels: n,
            dim: 20,
        })
        .expect("build_frame");
        println!(
            "frame {}x{} origin ({},{}) levels {} in {:?}",
            frame.width,
            frame.height,
            frame.origin_x,
            frame.origin_y,
            frame.levels.len(),
            t.elapsed()
        );
        assert_eq!(frame.levels.len(), n);
        std::fs::create_dir_all("target").unwrap();
        for (idx, name) in [
            (n - 1, "target/blurwall_frame_test.png"),
            (0, "target/blurwall_frame_level1.png"),
        ] {
            let mut rgba = frame.levels[idx].clone();
            assert_eq!(rgba.len(), frame.width as usize * frame.height as usize * 4);
            for px in rgba.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
            RgbaImage::from_raw(frame.width, frame.height, rgba)
                .unwrap()
                .save(name)
                .unwrap();
        }
    }
}

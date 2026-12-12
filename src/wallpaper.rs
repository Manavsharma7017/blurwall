//! Loading each monitor's wallpaper, blurring it, and composing a virtual-screen frame.
//!
//! Pipeline per monitor (IDesktopWallpaper):
//!   path = GetWallpaper(monitor_id); if empty/unreadable → %APPDATA%\Microsoft\Windows\Themes\TranscodedWallpaper
//!   rect = GetMonitorRECT(monitor_id) (physical px)
//!   position = GetPosition(): Fill handled; other modes treated as Fill (TODO)
//!   decode + cover-scale/center-crop to the monitor size once, then per blur level k of n:
//!   target full-res sigma s_k = intensity.sigma() * 8 * k / n; downscale by
//!   d = clamp(round(s_k / 2), 1, 8) (Triangle), Gaussian blur with sigma s_k / d, upscale to
//!   monitor size (CatmullRom); write into level k's buffer at (rect.left - vx, rect.top - vy).
//!   n = 1 gives the single strongest image (Medium: d = 8, sigma 4).
//! Area not covered by any monitor = GetBackgroundColor().
//! If IDesktopWallpaper fails entirely, use TranscodedWallpaper for the whole virtual screen.

use crate::config::Intensity;
use image::imageops::{self, FilterType};
use image::RgbaImage;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::UI::Shell::{DesktopWallpaper, IDesktopWallpaper, DWPOS_FILL};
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
    /// intensity). Each is top-down BGRA, 4 bytes per pixel, alpha = 255, len = width*height*4
    /// (ready to copy into a 32-bit top-down DIB section). Never empty.
    pub levels: Vec<Vec<u8>>,
}

/// Spawn a worker thread that calls `build_frame(intensity, levels)` and posts the result:
/// `PostMessageW(notify, crate::WM_APP_FRAME_READY, WPARAM(generation as usize), LPARAM(Box::into_raw(Box<Frame>) as isize))`.
/// On build failure: logs and posts nothing. If PostMessageW fails, the Box is reclaimed and dropped.
/// The receiver must take ownership with `Box::from_raw`.
pub fn spawn_build(notify: HWND, generation: u64, intensity: Intensity, levels: usize) {
    // HWND wraps a raw pointer and is not Send; carry it as an integer.
    let raw = notify.0 as isize;
    let spawned = std::thread::Builder::new()
        .name("blurwall-blur".into())
        .spawn(move || {
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            match build_frame(intensity, levels) {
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
    Some(format!(r"{appdata}\Microsoft\Windows\Themes\TranscodedWallpaper"))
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
                log!("wallpaper: decoded {path} ({}x{}) in {:?}", img.width(), img.height(), t.elapsed());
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
/// Target full-resolution sigma s = intensity_sigma * 8 * k / n; d = clamp(round(s / 2), 1, 8).
pub fn level_params(intensity_sigma: f32, k: usize, n: usize) -> (u32, f32) {
    let s = intensity_sigma * 8.0 * k as f32 / n.max(1) as f32;
    let d = ((s / 2.0).round() as i64).clamp(1, 8) as u32;
    (d, s / d as f32)
}

/// Fill-crop `src` to the destination aspect (once, shared by all levels).
fn crop_fill(src: &RgbaImage, w: u32, h: u32) -> RgbaImage {
    let (cx, cy, cw, ch) = fill_crop(src.width(), src.height(), w, h);
    imageops::crop_imm(src, cx, cy, cw, ch).to_image()
}

/// Blur an already cropped image at one level: downscale by `d`, blur with `small_sigma`,
/// upscale to (w, h).
fn blur_level(cropped: &RgbaImage, w: u32, h: u32, d: u32, small_sigma: f32) -> RgbaImage {
    let sw = w.div_ceil(d).max(1);
    let sh = h.div_ceil(d).max(1);
    let small = imageops::resize(cropped, sw, sh, FilterType::Triangle);
    let blurred = imageops::blur(&small, small_sigma);
    if (sw, sh) == (w, h) {
        return blurred;
    }
    imageops::resize(&blurred, w, h, FilterType::CatmullRom)
}

/// Render every level (lightest -> strongest) for one monitor.
fn render_levels(src: &RgbaImage, w: u32, h: u32, intensity: Intensity, levels: usize) -> Vec<RgbaImage> {
    let cropped = crop_fill(src, w, h);
    (1..=levels)
        .map(|k| {
            let t = Instant::now();
            let (d, sigma) = level_params(intensity.sigma(), k, levels);
            let img = blur_level(&cropped, w, h, d, sigma);
            log!("wallpaper: level {k}/{levels} {w}x{h} (d={d}, sigma={sigma:.2}) in {:?}", t.elapsed());
            img
        })
        .collect()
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
/// `levels` >= 1 (clamped); 1 yields just the strongest image.
pub fn build_frame(intensity: Intensity, levels: usize) -> Result<Frame, String> {
    let levels = levels.max(1);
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
    log!("wallpaper: virtual screen origin ({vx},{vy}) size {fw}x{fh}, sigma {}, {levels} level(s)", intensity.sigma());

    let mut cache = ImageCache::default();
    let fallback_path = transcoded_wallpaper_path();

    // SAFETY: COM was initialised above; CLSCTX_ALL with the documented CLSID.
    let created: windows::core::Result<IDesktopWallpaper> =
        unsafe { CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL) };

    let mut frame = match created {
        Ok(dw) => compose_monitors(&dw, &mut cache, fallback_path.as_deref(), (vx, vy, fw, fh), intensity, levels),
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
            .ok_or_else(|| "no usable wallpaper image (IDesktopWallpaper and TranscodedWallpaper both failed)".to_string())?;
        let bufs = render_levels(&src, fw, fh, intensity, levels)
            .iter()
            .map(|img| {
                let mut buf = vec![0u8; fw as usize * fh as usize * 4];
                blit_bgra(&mut buf, fw, fh, img, 0, 0);
                buf
            })
            .collect();
        frame = Some(bufs);
    }

    let levels = frame.unwrap_or_default();
    log!("wallpaper: frame ({} levels) built in {:?}", levels.len(), total.elapsed());
    Ok(Frame { origin_x: vx, origin_y: vy, width: fw, height: fh, levels })
}

/// Compose all monitors via IDesktopWallpaper. Returns None if there were no usable monitors.
fn compose_monitors(
    dw: &IDesktopWallpaper,
    cache: &mut ImageCache,
    fallback_path: Option<&str>,
    (vx, vy, fw, fh): (i32, i32, u32, u32),
    intensity: Intensity,
    levels: usize,
) -> Option<Vec<Vec<u8>>> {
    // SAFETY: `dw` is a valid COM interface; these calls take no pointers from us.
    let count = unsafe { dw.GetMonitorDevicePathCount() }.map_err(|e| log!("wallpaper: monitor count: {e}")).ok()?;
    // SAFETY: as above.
    let bg = unsafe { dw.GetBackgroundColor() }.map(|c| c.0).unwrap_or(0);
    // COLORREF is 0x00BBGGRR; frame is BGRA.
    let (r, g, b) = ((bg & 0xFF) as u8, ((bg >> 8) & 0xFF) as u8, ((bg >> 16) & 0xFF) as u8);
    let mut base = Vec::with_capacity(fw as usize * fh as usize * 4);
    for _ in 0..(fw as usize * fh as usize) {
        base.extend_from_slice(&[b, g, r, 255]);
    }
    let mut bufs: Vec<Vec<u8>> = (0..levels).map(|_| base.clone()).collect();
    drop(base);

    // SAFETY: as above.
    if let Ok(pos) = unsafe { dw.GetPosition() } {
        if pos != DWPOS_FILL {
            // TODO: honour Center/Tile/Fit/Stretch/Span; for now every mode is treated as Fill.
            log!("wallpaper: position mode {} not supported, treating as Fill", pos.0);
        }
    }

    let mut drawn = 0;
    for i in 0..count {
        let t = Instant::now();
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
        let (mw, mh) = (rect.right - rect.left, rect.bottom - rect.top);
        if mw <= 0 || mh <= 0 {
            log!("wallpaper: monitor {i}: empty rect, skipping");
            continue;
        }

        let mut used = path.clone();
        let mut src = if path.is_empty() { None } else { cache.get(&path) };
        if src.is_none() {
            if let Some(fb) = fallback_path {
                used = fb.to_string();
                src = cache.get(fb);
            }
        }
        let Some(src) = src else {
            log!("wallpaper: monitor {i}: no usable image, leaving background color");
            continue;
        };

        let imgs = render_levels(&src, mw as u32, mh as u32, intensity, levels);
        for (buf, img) in bufs.iter_mut().zip(&imgs) {
            blit_bgra(buf, fw, fh, img, (rect.left - vx) as i64, (rect.top - vy) as i64);
        }
        drawn += 1;
        log!(
            "wallpaper: monitor {i} {mw}x{mh} at ({},{}) from {used} in {:?}",
            rect.left, rect.top, t.elapsed()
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
        assert!(w >= 1 && h >= 1 && x as u64 + w as u64 <= u32::MAX as u64 && y as u64 + h as u64 <= u32::MAX as u64);
    }

    #[test]
    fn level_schedule() {
        // Single level, Medium: same as the old 1/8-scale pipeline.
        assert_eq!(level_params(Intensity::Medium.sigma(), 1, 1), (8, 4.0));
        // Medium, 5 levels: s = 6.4, 12.8, 19.2, 25.6, 32.
        let ps: Vec<_> = (1..=5).map(|k| level_params(4.0, k, 5)).collect();
        assert_eq!(ps[0].0, 3);
        assert!((ps[0].1 - 6.4 / 3.0).abs() < 1e-4);
        assert_eq!(ps[4], (8, 4.0));
        // Downscale factor is monotonic and always within 1..=8.
        for i in Intensity::ALL {
            for n in [1usize, 5] {
                let mut last = 0;
                for k in 1..=n {
                    let (d, s) = level_params(i.sigma(), k, n);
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
        let imgs = render_levels(&src, 128, 96, Intensity::Light, 3);
        assert_eq!(imgs.len(), 3);
        let var = |im: &RgbaImage| {
            let n = (im.width() * im.height()) as f64;
            let mean = im.pixels().map(|p| p.0[0] as f64).sum::<f64>() / n;
            im.pixels().map(|p| (p.0[0] as f64 - mean).powi(2)).sum::<f64>() / n
        };
        assert!(imgs.iter().all(|i| i.dimensions() == (128, 96)));
        assert!(var(&imgs[0]) > var(&imgs[1]) && var(&imgs[1]) > var(&imgs[2]));
        assert_eq!(render_levels(&src, 128, 96, Intensity::Medium, 1).len(), 1);
    }

    #[test]
    #[ignore]
    fn smoke_build_frame() {
        let t = Instant::now();
        let n = 5;
        let frame = build_frame(Intensity::Medium, n).expect("build_frame");
        println!("frame {}x{} origin ({},{}) levels {} in {:?}", frame.width, frame.height, frame.origin_x, frame.origin_y, frame.levels.len(), t.elapsed());
        assert_eq!(frame.levels.len(), n);
        std::fs::create_dir_all("target").unwrap();
        for (idx, name) in [(n - 1, "target/blurwall_frame_test.png"), (0, "target/blurwall_frame_level1.png")] {
            let mut rgba = frame.levels[idx].clone();
            assert_eq!(rgba.len(), frame.width as usize * frame.height as usize * 4);
            for px in rgba.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
            RgbaImage::from_raw(frame.width, frame.height, rgba).unwrap().save(name).unwrap();
        }
    }
}

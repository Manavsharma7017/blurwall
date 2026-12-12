//! Generates the blurwall icons into `assets/`.
//!
//! Run with `cargo run --example gen_icon`. Writes:
//! - `assets/blurwall.ico`          normal tray/exe icon (16..256 px)
//! - `assets/blurwall-disabled.ico` greyed-out variant for the paused state
//! - `assets/blurwall-256.png`      256 px normal icon for the README
//!
//! The ICO container is written by hand with PNG-compressed entries, which
//! Windows Vista and later accept.

use image::{ImageFormat, Rgba, RgbaImage};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

const SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];
const SUPERSAMPLE: u32 = 4;

// Palette (hex -> RGB).
const SLATE: [f32; 3] = [71.0, 91.0, 99.0]; // #475B63
const CHARCOAL: [f32; 3] = [46.0, 44.0, 47.0]; // #2E2C2F
const SAGE: [f32; 3] = [114.0, 155.0, 121.0]; // #729B79
const LIGHT_SAGE: [f32; 3] = [186.0, 205.0, 176.0]; // #BACDB0
const OFF_WHITE: [f32; 3] = [243.0, 232.0, 238.0]; // #F3E8EE
const GREY: [f32; 3] = [143.0, 138.0, 141.0]; // desaturated, for the disabled icon

/// How one icon variant is painted.
struct Style {
    /// Diagonal gradient, top-left -> bottom-right.
    from: [f32; 3],
    to: [f32; 3],
    /// Soft glow blob: alpha = glow_peak * exp(-(d/r)^4).
    glow: [f32; 3],
    glow_peak: f32,
    /// Optional brighter core at the centre: (colour, peak alpha).
    core: Option<([f32; 3], f32)>,
    /// Optional inner border: (colour, alpha).
    border: Option<([f32; 3], f32)>,
}

const NORMAL: Style = Style {
    from: SLATE,
    to: CHARCOAL,
    glow: SAGE,
    glow_peak: 0.95,
    core: Some((OFF_WHITE, 0.75)),
    border: Some((LIGHT_SAGE, 0.22)),
};

const DISABLED: Style = Style {
    from: SLATE,
    to: CHARCOAL,
    glow: GREY,
    glow_peak: 0.50,
    core: None,
    border: None,
};

fn in_rounded_rect(x: f32, y: f32, s: f32, r: f32) -> bool {
    if x < 0.0 || y < 0.0 || x > s || y > s {
        return false;
    }
    let cx = x.clamp(r, s - r);
    let cy = y.clamp(r, s - r);
    let dx = x - cx;
    let dy = y - cy;
    dx * dx + dy * dy <= r * r
}

/// Signed distance to the rounded square (negative inside).
fn rounded_rect_sdf(x: f32, y: f32, s: f32, r: f32) -> f32 {
    let half = s / 2.0;
    let b = half - r;
    let qx = (x - half).abs() - b;
    let qy = (y - half).abs() - b;
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

fn mix(c: &mut [f32; 3], to: [f32; 3], a: f32) {
    for k in 0..3 {
        c[k] = c[k] * (1.0 - a) + to[k] * a;
    }
}

/// Draws one icon at `size` px. Each pixel is averaged over a 4x4 grid of
/// subsamples; coverage of the rounded square becomes the alpha channel.
fn render(size: u32, style: &Style) -> RgbaImage {
    let s = size as f32;
    let corner = 0.22 * s;
    // Small sizes get a larger, brighter blob so it still reads at 16-24 px.
    let small = size <= 24;
    let (blob_r, peak) = if small {
        (0.36 * s, (style.glow_peak + 0.05).min(1.0))
    } else {
        (0.28 * s, style.glow_peak)
    };
    let core_r = 0.13 * s;
    // Inner border about 1 px wide at 256 px, scaled down with the icon.
    let border_w = (s / 256.0).max(0.5);
    let center = s / 2.0;
    let samples = (SUPERSAMPLE * SUPERSAMPLE) as f32;

    let mut img = RgbaImage::new(size, size);
    for py in 0..size {
        for px in 0..size {
            let (mut sum_r, mut sum_g, mut sum_b) = (0.0f32, 0.0f32, 0.0f32);
            let mut inside = 0u32;
            for sy in 0..SUPERSAMPLE {
                for sx in 0..SUPERSAMPLE {
                    let x = px as f32 + (sx as f32 + 0.5) / SUPERSAMPLE as f32;
                    let y = py as f32 + (sy as f32 + 0.5) / SUPERSAMPLE as f32;
                    if !in_rounded_rect(x, y, s, corner) {
                        continue;
                    }
                    inside += 1;

                    // Diagonal gradient.
                    let t = ((x + y) / (2.0 * s)).clamp(0.0, 1.0);
                    let mut c: [f32; 3] =
                        std::array::from_fn(|k| style.from[k] + (style.to[k] - style.from[k]) * t);

                    // Soft teal glow blob.
                    let dx = x - center;
                    let dy = y - center;
                    let d = (dx * dx + dy * dy).sqrt() / blob_r;
                    let a = peak * (-(d.powi(4))).exp();
                    mix(&mut c, style.glow, a);

                    // Smaller, brighter core blended toward white.
                    if let Some((core_color, core_peak)) = style.core {
                        let dc = (dx * dx + dy * dy).sqrt() / core_r;
                        let ac = core_peak * (-(dc.powi(4))).exp();
                        mix(&mut c, core_color, ac);
                    }

                    // Thin inner border for definition on dark taskbars.
                    if let Some((border_color, border_alpha)) = style.border {
                        let sdf = rounded_rect_sdf(x, y, s, corner);
                        if sdf > -border_w {
                            mix(&mut c, border_color, border_alpha);
                        }
                    }

                    sum_r += c[0];
                    sum_g += c[1];
                    sum_b += c[2];
                }
            }
            if inside > 0 {
                let n = inside as f32;
                let coverage = (n / samples * 255.0).round().clamp(0.0, 255.0) as u8;
                img.put_pixel(
                    px,
                    py,
                    Rgba([
                        (sum_r / n).round().clamp(0.0, 255.0) as u8,
                        (sum_g / n).round().clamp(0.0, 255.0) as u8,
                        (sum_b / n).round().clamp(0.0, 255.0) as u8,
                        coverage,
                    ]),
                );
            }
        }
    }
    img
}

fn encode_png(img: &RgbaImage) -> Vec<u8> {
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .expect("PNG encode failed");
    buf
}

/// ICONDIR (6 bytes) + one ICONDIRENTRY (16 bytes) per image + PNG payloads.
fn write_ico(path: &Path, images: &[RgbaImage]) -> usize {
    let pngs: Vec<Vec<u8>> = images.iter().map(encode_png).collect();

    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type 1 = icon
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());

    let mut offset = 6 + 16 * images.len() as u32;
    for (img, png) in images.iter().zip(&pngs) {
        // Width/height byte: 0 means 256.
        let w = if img.width() >= 256 {
            0
        } else {
            img.width() as u8
        };
        let h = if img.height() >= 256 {
            0
        } else {
            img.height() as u8
        };
        out.push(w);
        out.push(h);
        out.push(0); // colour count (0 = no palette)
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // colour planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for png in &pngs {
        out.extend_from_slice(png);
    }

    fs::write(path, &out).unwrap_or_else(|e| panic!("writing {}: {e}", path.display()));
    out.len()
}

fn main() {
    let assets: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets");
    fs::create_dir_all(&assets).expect("creating assets/");

    let normal: Vec<RgbaImage> = SIZES.iter().map(|&s| render(s, &NORMAL)).collect();
    let disabled: Vec<RgbaImage> = SIZES.iter().map(|&s| render(s, &DISABLED)).collect();

    let normal_path = assets.join("blurwall.ico");
    let disabled_path = assets.join("blurwall-disabled.ico");
    let png_path = assets.join("blurwall-256.png");

    let normal_len = write_ico(&normal_path, &normal);
    let disabled_len = write_ico(&disabled_path, &disabled);
    normal
        .last()
        .expect("256 px image")
        .save_with_format(&png_path, ImageFormat::Png)
        .expect("writing 256 px PNG");

    println!("wrote {} ({} bytes)", normal_path.display(), normal_len);
    println!("wrote {} ({} bytes)", disabled_path.display(), disabled_len);
    println!("wrote {}", png_path.display());
}

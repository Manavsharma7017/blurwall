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

/// Normal: #3B82F6 (top-left) -> #8B5CF6 (bottom-right), circle peak 0.95.
const BLUE: [f32; 3] = [59.0, 130.0, 246.0];
const VIOLET: [f32; 3] = [139.0, 92.0, 246.0];
/// Disabled: #9CA3AF -> #6B7280, circle peak 0.60.
const GREY_LIGHT: [f32; 3] = [156.0, 163.0, 175.0];
const GREY_DARK: [f32; 3] = [107.0, 114.0, 128.0];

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

/// Draws one icon at `size` px. Each pixel is averaged over a 4x4 grid of
/// subsamples; coverage of the rounded square becomes the alpha channel.
fn render(size: u32, from: [f32; 3], to: [f32; 3], circle_peak: f32) -> RgbaImage {
    let s = size as f32;
    let corner = 0.22 * s;
    // Small sizes get a larger, brighter blob so it still reads at 16-24 px.
    let small = size <= 24;
    let (blob_r, peak) = if small {
        (0.36 * s, (circle_peak + 0.05).min(1.0))
    } else {
        (0.28 * s, circle_peak)
    };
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

                    // Diagonal gradient, top-left -> bottom-right.
                    let t = ((x + y) / (2.0 * s)).clamp(0.0, 1.0);
                    let mut c = [0.0f32; 3];
                    for k in 0..3 {
                        c[k] = from[k] + (to[k] - from[k]) * t;
                    }

                    // Soft "blurred" white blob: alpha = peak * exp(-(d/r)^4).
                    let dx = x - center;
                    let dy = y - center;
                    let d = (dx * dx + dy * dy).sqrt() / blob_r;
                    let a = peak * (-(d.powi(4))).exp();
                    for k in 0..3 {
                        c[k] = c[k] * (1.0 - a) + 255.0 * a;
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
        let w = if img.width() >= 256 { 0 } else { img.width() as u8 };
        let h = if img.height() >= 256 { 0 } else { img.height() as u8 };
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

    let normal: Vec<RgbaImage> = SIZES
        .iter()
        .map(|&s| render(s, BLUE, VIOLET, 0.95))
        .collect();
    let disabled: Vec<RgbaImage> = SIZES
        .iter()
        .map(|&s| render(s, GREY_LIGHT, GREY_DARK, 0.60))
        .collect();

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

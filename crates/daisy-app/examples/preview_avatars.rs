//! Writes demo profile pictures for the `--preview` placeholder people into `<data dir>\avatars\`, so the preview
//! can show real image avatars without touching the network:
//!
//! ```text
//! cargo run -p daisy-app --example preview_avatars -- %TEMP%\daisy-demo
//! set DAISY_DATA_DIR=%TEMP%\daisy-demo && target\debug\daisy-app.exe --preview
//! ```
//!
//! Some people are left without one on purpose (halcyon.rx, nullbyte, Oaken, Sable), so the initial-tile fallback
//! shows next to the pictures.

use std::path::PathBuf;

use daisy_app::avatars::DiskCache;
use daisy_app::capture::{encode_png, RgbImage};

const SIDE: u32 = 146;

type Rgb = [u8; 3];
/// Profile id, gradient start, gradient end, silhouette.
type Person = (&'static str, Rgb, Rgb, Rgb);

/// A 146×146 avatar: a diagonal two-tone gradient with a head-and-shoulders silhouette, 4× supersampled.
fn portrait(bg_a: Rgb, bg_b: Rgb, fg: Rgb) -> RgbImage {
    let s = SIDE as f32;
    let mut pixels = Vec::with_capacity((SIDE * SIDE * 3) as usize);
    for y in 0..SIDE {
        for x in 0..SIDE {
            let mut acc = [0f32; 3];
            for sy in 0..4 {
                for sx in 0..4 {
                    let (px, py) = (x as f32 + (sx as f32 + 0.5) / 4.0, y as f32 + (sy as f32 + 0.5) / 4.0);
                    let t = ((px + py) / (2.0 * s)).clamp(0.0, 1.0);
                    let head = (px - s * 0.5).powi(2) + (py - s * 0.40).powi(2) <= (s * 0.18).powi(2);
                    let body = ((px - s * 0.5) / (s * 0.36)).powi(2) + ((py - s * 1.02) / (s * 0.38)).powi(2) <= 1.0;
                    for c in 0..3 {
                        let bg = bg_a[c] as f32 * (1.0 - t) + bg_b[c] as f32 * t;
                        acc[c] += if head || body { fg[c] as f32 } else { bg };
                    }
                }
            }
            pixels.extend(acc.map(|v| (v / 16.0).round() as u8));
        }
    }
    RgbImage { width: SIDE, height: SIDE, pixels }
}

fn main() {
    let Some(dir) = std::env::args_os().nth(1).map(PathBuf::from) else {
        eprintln!("usage: preview_avatars <data dir>   (writes <data dir>\\avatars\\*.img)");
        std::process::exit(2);
    };
    let cache = DiskCache::new(dir.join("avatars"));
    let people: [Person; 7] = [
        ("me", [0x6d, 0x5d, 0xf0], [0x2b, 0x1f, 0x6b], [0xf4, 0xd9, 0xa8]),
        ("k", [0x2f, 0x8f, 0x6a], [0x0f, 0x3b, 0x2c], [0xe8, 0xf1, 0xea]),
        ("m", [0xc0, 0x4b, 0x8a], [0x4a, 0x14, 0x3a], [0xf7, 0xd6, 0xe6]),
        ("v", [0x3d, 0x7c, 0xd9], [0x12, 0x2a, 0x55], [0xd7, 0xe6, 0xfb]),
        ("l", [0xe0, 0x8a, 0x3c], [0x6a, 0x2c, 0x0e], [0xfb, 0xe9, 0xd3]),
        ("b", [0x9a, 0xa5, 0x3a], [0x3a, 0x40, 0x12], [0xf1, 0xf3, 0xd6]),
        ("c", [0x4f, 0x5b, 0x6e], [0x1a, 0x1f, 0x29], [0xc9, 0xd3, 0xe2]),
    ];
    for (id, a, b, fg) in people {
        let png = encode_png(&portrait(a, b, fg));
        match cache.store(id, &png) {
            Ok(p) => println!("{}", p.display()),
            Err(e) => {
                eprintln!("{id}: {e}");
                std::process::exit(1);
            }
        }
    }
}

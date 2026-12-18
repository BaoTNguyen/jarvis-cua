//! Portable frame post-processing shared by every OS capture backend:
//! BGRA/BGRX → privacy mask → bounded downscale → JPEG.

use std::io::Cursor;

use image::{RgbImage, codecs::jpeg::JpegEncoder};
use jarvis_core::backend::Frame;

pub const MAX_EDGE: u32 = 1280;
pub const JPEG_QUALITY: u8 = 80;

/// Converts a raw `width`×`height` BGRA/BGRX buffer (`bpp` bytes per pixel, rows tightly packed)
/// whose top-left pixel sits at global screen point `(origin_x, origin_y)` into a JPEG [`Frame`].
///
/// Pixels outside every rect in `keep` (global screen coordinates, `[x, y, w, h]`) stay black, so a
/// Private-mode capture never leaks pixels from other windows. The output is downscaled so its
/// longest edge is at most [`MAX_EDGE`].
pub fn encode_bgra(
    raw: &[u8],
    width: u32,
    height: u32,
    bpp: usize,
    origin: (f64, f64),
    keep: Option<&[[f64; 4]]>,
) -> Result<Frame, String> {
    if width == 0 || height == 0 || bpp < 3 {
        return Err("empty frame".into());
    }
    if raw.len() < width as usize * height as usize * bpp {
        return Err(format!(
            "frame buffer too small: {} < {}",
            raw.len(),
            width as usize * height as usize * bpp
        ));
    }
    let (out_w, out_h) = if width > MAX_EDGE || height > MAX_EDGE {
        let scale = MAX_EDGE as f64 / width.max(height) as f64;
        (
            ((width as f64 * scale).round() as u32).max(1),
            ((height as f64 * scale).round() as u32).max(1),
        )
    } else {
        (width, height)
    };

    let mut img = RgbImage::new(out_w, out_h);
    let buf = img.as_mut();
    for oy in 0..out_h {
        let sy = ((oy as u64 * height as u64) / out_h as u64) as u32;
        let gy = origin.1 + sy as f64;
        for ox in 0..out_w {
            let sx = ((ox as u64 * width as u64) / out_w as u64) as u32;
            if let Some(keep) = keep {
                let gx = origin.0 + sx as f64;
                if !keep.iter().any(|r| gx >= r[0] && gx < r[0] + r[2] && gy >= r[1] && gy < r[1] + r[3]) {
                    continue;
                }
            }
            let src = (sy as usize * width as usize + sx as usize) * bpp;
            let dst = (oy as usize * out_w as usize + ox as usize) * 3;
            buf[dst] = raw[src + 2];
            buf[dst + 1] = raw[src + 1];
            buf[dst + 2] = raw[src];
        }
    }

    let mut jpeg = Vec::with_capacity(64 * 1024);
    JpegEncoder::new_with_quality(Cursor::new(&mut jpeg), JPEG_QUALITY)
        .encode_image(&img)
        .map_err(|e| format!("JPEG encode failed: {e}"))?;
    Ok(Frame { jpeg, width: out_w, height: out_h, owner: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, b: u8, g: u8, r: u8) -> Vec<u8> {
        (0..w * h).flat_map(|_| [b, g, r, 255]).collect()
    }

    fn decode(f: &Frame) -> RgbImage {
        image::load_from_memory(&f.jpeg).unwrap().to_rgb8()
    }

    #[test]
    fn small_frames_keep_size_and_swap_bgr_to_rgb() {
        let f = encode_bgra(&solid(64, 32, 0, 0, 255), 64, 32, 4, (0.0, 0.0), None).unwrap();
        assert_eq!((f.width, f.height), (64, 32));
        let p = decode(&f).get_pixel(10, 10).0;
        assert!(p[0] > 200 && p[1] < 40 && p[2] < 40, "expected red, got {p:?}");
    }

    #[test]
    fn large_frames_are_bounded_to_max_edge() {
        let f = encode_bgra(&solid(2560, 1440, 10, 10, 10), 2560, 1440, 4, (0.0, 0.0), None).unwrap();
        assert_eq!(f.width, 1280);
        assert_eq!(f.height, 720);
    }

    #[test]
    fn keep_mask_blacks_out_everything_else() {
        // White frame at global origin (100,100); keep only the left half.
        let raw = solid(100, 100, 255, 255, 255);
        let keep = [[100.0, 100.0, 50.0, 100.0]];
        let f = encode_bgra(&raw, 100, 100, 4, (100.0, 100.0), Some(&keep)).unwrap();
        let img = decode(&f);
        assert!(img.get_pixel(10, 50).0[0] > 200, "kept area should be white");
        assert!(img.get_pixel(90, 50).0[0] < 40, "masked area must be black");
    }

    #[test]
    fn rejects_bad_buffers() {
        assert!(encode_bgra(&[0; 8], 100, 100, 4, (0.0, 0.0), None).is_err());
        assert!(encode_bgra(&[], 0, 0, 4, (0.0, 0.0), None).is_err());
    }
}

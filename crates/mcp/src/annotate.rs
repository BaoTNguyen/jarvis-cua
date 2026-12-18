//! Pure-Rust visual annotation for outgoing VLM screenshots:
//! - High-contrast last-action crosshair marker (so the VLM sees where its last click/stroke landed)
//! - Set-of-Mark (SoM) numbered bounding boxes from the live AT-SPI2 accessibility tree

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::{ImageFormat, Rgb, RgbImage};

/// 3x5 bitmap glyphs for digits '0'..'9' (each row is 3 bits MSB..LSB).
const DIGITS_3X5: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111], // 0
    [0b010, 0b110, 0b010, 0b010, 0b111], // 1
    [0b111, 0b001, 0b111, 0b100, 0b111], // 2
    [0b111, 0b001, 0b111, 0b001, 0b111], // 3
    [0b101, 0b101, 0b111, 0b001, 0b001], // 4
    [0b111, 0b100, 0b111, 0b001, 0b111], // 5
    [0b111, 0b100, 0b111, 0b101, 0b111], // 6
    [0b111, 0b001, 0b010, 0b010, 0b010], // 7
    [0b111, 0b101, 0b111, 0b101, 0b111], // 8
    [0b111, 0b101, 0b111, 0b001, 0b111], // 9
];

const SOM_PALETTE: [Rgb<u8>; 4] = [
    Rgb([0, 210, 255]),   // cyan
    Rgb([255, 165, 0]),   // orange
    Rgb([80, 235, 110]),  // lime
    Rgb([255, 95, 160]),  // pink
];

#[inline]
fn put_px(img: &mut RgbImage, x: i32, y: i32, color: Rgb<u8>) {
    if x >= 0 && y >= 0 && (x as u32) < img.width() && (y as u32) < img.height() {
        img.put_pixel(x as u32, y as u32, color);
    }
}

fn fill_rect(img: &mut RgbImage, x: i32, y: i32, w: i32, h: i32, color: Rgb<u8>) {
    for yy in y..(y + h) {
        for xx in x..(x + w) {
            put_px(img, xx, yy, color);
        }
    }
}

fn draw_rect_outline(img: &mut RgbImage, x: i32, y: i32, w: i32, h: i32, color: Rgb<u8>) {
    if w < 2 || h < 2 {
        return;
    }
    for xx in x..(x + w) {
        put_px(img, xx, y, color);
        put_px(img, xx, y + h - 1, color);
    }
    for yy in y..(y + h) {
        put_px(img, x, yy, color);
        put_px(img, x + w - 1, yy, color);
    }
}

fn draw_number_badge(img: &mut RgbImage, x: i32, y: i32, num: u32, accent: Rgb<u8>) {
    let s = num.to_string();
    let scale = 2i32;
    let char_w = 3 * scale;
    let gap = scale;
    let text_w = (s.len() as i32) * (char_w + gap) - gap;
    let pad = 2i32;
    let box_w = text_w + pad * 2;
    let box_h = 5 * scale + pad * 2;
    let bx = x.clamp(0, (img.width() as i32 - box_w).max(0));
    let by = y.clamp(0, (img.height() as i32 - box_h).max(0));

    fill_rect(img, bx, by, box_w, box_h, Rgb([18, 20, 28]));
    draw_rect_outline(img, bx, by, box_w, box_h, accent);

    let mut cx = bx + pad;
    let cy = by + pad;
    for ch in s.bytes() {
        if (b'0'..=b'9').contains(&ch) {
            let glyph = DIGITS_3X5[(ch - b'0') as usize];
            for (row_idx, &bits) in glyph.iter().enumerate() {
                for col_idx in 0..3 {
                    if (bits >> (2 - col_idx)) & 1 == 1 {
                        fill_rect(
                            img,
                            cx + col_idx * scale,
                            cy + (row_idx as i32) * scale,
                            scale,
                            scale,
                            Rgb([255, 255, 255]),
                        );
                    }
                }
            }
            cx += char_w + gap;
        }
    }
}

/// Draws a high-contrast magenta/white crosshair + ring at `(cx, cy)` on `img`.
pub fn draw_crosshair(img: &mut RgbImage, cx: i32, cy: i32) {
    let white = Rgb([255, 255, 255]);
    let magenta = Rgb([255, 0, 220]);
    let arm = 14i32;

    // White halo for contrast on dark backgrounds
    for d in -arm..=arm {
        if d.abs() >= 4 {
            put_px(img, cx + d, cy - 2, white);
            put_px(img, cx + d, cy + 2, white);
            put_px(img, cx - 2, cy + d, white);
            put_px(img, cx + 2, cy + d, white);
        }
    }
    // 3px-thick magenta crosshair arms (survives JPEG 4:2:0 chroma subsampling crisply)
    for d in -arm..=arm {
        if d.abs() >= 4 {
            for off in -1..=1 {
                put_px(img, cx + d, cy + off, magenta);
                put_px(img, cx + off, cy + d, magenta);
            }
        }
    }
    // 5px ring around center
    for dy in -6..=6 {
        for dx in -6..=6 {
            let r2 = dx * dx + dy * dy;
            if (20..=30).contains(&r2) {
                put_px(img, cx + dx, cy + dy, magenta);
            } else if (31..=38).contains(&r2) {
                put_px(img, cx + dx, cy + dy, white);
            }
        }
    }
}

/// Computes the changed bounding box `[nx1, ny1, nx2, ny2]` in normalized `0..1000`
/// coordinates and changed area percentage (`0.0..100.0`) between two JPEGs using a
/// fast 16x16 block luma diff.
pub fn compute_changed_bbox(before_jpeg: &[u8], after_jpeg: &[u8]) -> Option<([u32; 4], f64)> {
    let img_a = image::load_from_memory_with_format(before_jpeg, ImageFormat::Jpeg)
        .ok()?
        .into_rgb8();
    let img_b = image::load_from_memory_with_format(after_jpeg, ImageFormat::Jpeg)
        .ok()?
        .into_rgb8();
    let w = img_a.width().min(img_b.width());
    let h = img_a.height().min(img_b.height());
    if w < 16 || h < 16 {
        return None;
    }
    let cols = 32u32;
    let rows = 18u32;
    let bw = (w / cols).max(1);
    let bh = (h / rows).max(1);

    let mut min_c = cols;
    let mut max_c = 0u32;
    let mut min_r = rows;
    let mut max_r = 0u32;
    let mut changed_blocks = 0u32;
    let total_blocks = cols * rows;

    for r in 0..rows {
        let y0 = r * bh;
        let y1 = ((r + 1) * bh).min(h);
        for c in 0..cols {
            let x0 = c * bw;
            let x1 = ((c + 1) * bw).min(w);
            let mut diff_sum: u64 = 0;
            let mut count: u64 = 0;
            let step_y = ((y1 - y0) / 4).max(1);
            let step_x = ((x1 - x0) / 4).max(1);
            let mut y = y0;
            while y < y1 {
                let mut x = x0;
                while x < x1 {
                    let pa = img_a.get_pixel(x, y);
                    let pb = img_b.get_pixel(x, y);
                    let d = (pa[0] as i32 - pb[0] as i32).abs()
                        + (pa[1] as i32 - pb[1] as i32).abs()
                        + (pa[2] as i32 - pb[2] as i32).abs();
                    diff_sum += d as u64;
                    count += 1;
                    x += step_x;
                }
                y += step_y;
            }
            if count > 0 && (diff_sum / count) >= 22 {
                changed_blocks += 1;
                min_c = min_c.min(c);
                max_c = max_c.max(c);
                min_r = min_r.min(r);
                max_r = max_r.max(r);
            }
        }
    }

    if changed_blocks == 0 {
        return None;
    }
    let nx1 = (min_c * 1000) / cols;
    let ny1 = (min_r * 1000) / rows;
    let nx2 = (((max_c + 1) * 1000) / cols).min(1000);
    let ny2 = (((max_r + 1) * 1000) / rows).min(1000);
    let area_pct = (changed_blocks as f64 / total_blocks as f64) * 100.0;
    Some(([nx1, ny1, nx2, ny2], (area_pct * 10.0).round() / 10.0))
}

fn draw_dashed_rect(img: &mut RgbImage, x: i32, y: i32, w: i32, h: i32, color: Rgb<u8>) {
    if w < 4 || h < 4 {
        return;
    }
    for xx in x..(x + w) {
        if ((xx - x) / 6) % 2 == 0 {
            put_px(img, xx, y, color);
            put_px(img, xx, y + 1, color);
            put_px(img, xx, y + h - 1, color);
            put_px(img, xx, y + h - 2, color);
        }
    }
    for yy in y..(y + h) {
        if ((yy - y) / 6) % 2 == 0 {
            put_px(img, x, yy, color);
            put_px(img, x + 1, yy, color);
            put_px(img, x + w - 1, yy, color);
            put_px(img, x + w - 2, yy, color);
        }
    }
}

fn draw_trail(img: &mut RgbImage, pts: &[(u32, u32)]) {
    if pts.len() < 2 {
        return;
    }
    let cyan = Rgb([0, 235, 255]);
    for win in pts.windows(2) {
        let (x0, y0) = (win[0].0 as f64, win[0].1 as f64);
        let (x1, y1) = (win[1].0 as f64, win[1].1 as f64);
        let dist = ((x1 - x0).hypot(y1 - y0)).ceil().max(1.0) as i32;
        for s in 0..=dist {
            if (s / 5) % 2 == 0 {
                let t = s as f64 / dist as f64;
                let px = (x0 + (x1 - x0) * t).round() as i32;
                let py = (y0 + (y1 - y0) * t).round() as i32;
                put_px(img, px, py, cyan);
                put_px(img, px + 1, py, cyan);
            }
        }
    }
}

/// Annotates an encoded JPEG with Set-of-Mark numbered bounding boxes, optional changed-region
/// dashed outline, optional last drag/stroke trail, and/or a last-action crosshair.
pub fn annotate_jpeg(
    jpeg: &[u8],
    crosshair: Option<(u32, u32)>,
    som_boxes: &[(u32, [u32; 4])],
    changed_box_px: Option<[u32; 4]>,
    trail_px: &[(u32, u32)],
) -> Result<Vec<u8>, String> {
    if crosshair.is_none()
        && som_boxes.is_empty()
        && changed_box_px.is_none()
        && trail_px.len() < 2
    {
        return Ok(jpeg.to_vec());
    }
    let mut img = image::load_from_memory_with_format(jpeg, ImageFormat::Jpeg)
        .map_err(|e| format!("jpeg decode failed: {e}"))?
        .into_rgb8();

    if let Some([x, y, w, h]) = changed_box_px {
        draw_dashed_rect(&mut img, x as i32, y as i32, w as i32, h as i32, Rgb([60, 240, 120]));
    }

    for &(id, [x, y, w, h]) in som_boxes {
        let color = SOM_PALETTE[(id as usize) % SOM_PALETTE.len()];
        draw_rect_outline(&mut img, x as i32, y as i32, w as i32, h as i32, color);
        draw_number_badge(&mut img, x as i32, y as i32, id, color);
    }

    draw_trail(&mut img, trail_px);

    if let Some((cx, cy)) = crosshair {
        draw_crosshair(&mut img, cx as i32, cy as i32);
    }

    let mut out = Vec::with_capacity(jpeg.len());
    let mut enc = JpegEncoder::new_with_quality(Cursor::new(&mut out), 82);
    enc.encode_image(&img)
        .map_err(|e| format!("jpeg encode failed: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_crosshair_and_som_boxes_on_jpeg() {
        let img = RgbImage::from_pixel(320, 180, Rgb([24, 24, 30]));
        let mut raw = Vec::new();
        JpegEncoder::new_with_quality(Cursor::new(&mut raw), 80)
            .encode_image(&img)
            .unwrap();

        let annotated = annotate_jpeg(
            &raw,
            Some((170, 90)),
            &[(1, [20, 20, 80, 30]), (14, [290, 160, 25, 18])],
            Some([10, 10, 100, 50]),
            &[(120, 90), (170, 90)],
        )
        .expect("annotate_jpeg");
        assert!(annotated.len() > 200);
        let decoded = image::load_from_memory_with_format(&annotated, ImageFormat::Jpeg)
            .expect("valid annotated jpeg")
            .into_rgb8();
        // Crosshair arm at (180, 90) (d=10, outside the 6px ring) should be strongly magenta
        let p = decoded.get_pixel(180, 90);
        assert!(p[0] > 180 && p[2] > 150 && p[1] < 120, "expected magenta crosshair, got {p:?}");

        // Diff between raw and annotated should detect the changed region cleanly
        let (bbox, pct) = compute_changed_bbox(&raw, &annotated).expect("diff bbox");
        assert!(bbox[2] > bbox[0] && bbox[3] > bbox[1] && pct > 0.0);
    }
}

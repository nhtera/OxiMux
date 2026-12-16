//! Cheap, model-free looks at a frame: which tiles changed, and how big the
//! picture is once it is shrunk and encoded for a model.
use anyhow::Result;
use fast_image_resize as fir;
use image::codecs::jpeg::JpegEncoder;

use crate::Frame;

pub const TILE: usize = 64;

/// Result of comparing two frames tile by tile.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Diff {
    pub changed_tiles: usize,
    pub total_tiles: usize,
    /// Bounding box of everything that changed, in pixels: x, y, w, h.
    pub bbox: Option<(usize, usize, usize, usize)>,
}

impl Diff {
    pub fn fraction(&self) -> f64 {
        self.changed_tiles as f64 / self.total_tiles.max(1) as f64
    }
}

/// Exact tile diff: a tile changed if any of its row segments differs. The
/// comparison is a memcmp per segment, so it stops at the first difference.
pub fn tile_diff(a: &Frame, b: &Frame) -> Diff {
    let (w, h) = (a.w, a.h);
    let (tx, ty) = (w.div_ceil(TILE), h.div_ceil(TILE));
    if a.w != b.w || a.h != b.h {
        return Diff { changed_tiles: tx * ty, total_tiles: tx * ty, bbox: Some((0, 0, w, h)) };
    }
    let mut changed = vec![false; tx * ty];
    for y in 0..h {
        let row = y * w * 4;
        // Fast path: most rows of a mostly static screen are identical.
        if a.data[row..row + w * 4] == b.data[row..row + w * 4] {
            continue;
        }
        let trow = (y / TILE) * tx;
        for t in 0..tx {
            if changed[trow + t] {
                continue;
            }
            let (x0, x1) = (t * TILE, ((t + 1) * TILE).min(w));
            if a.data[row + x0 * 4..row + x1 * 4] != b.data[row + x0 * 4..row + x1 * 4] {
                changed[trow + t] = true;
            }
        }
    }
    let (mut n, mut minx, mut miny, mut maxx, mut maxy) = (0, usize::MAX, usize::MAX, 0, 0);
    for (i, c) in changed.iter().enumerate() {
        if *c {
            n += 1;
            let (cx, cy) = (i % tx, i / tx);
            minx = minx.min(cx);
            miny = miny.min(cy);
            maxx = maxx.max(cx);
            maxy = maxy.max(cy);
        }
    }
    let bbox = (n > 0).then(|| {
        let (x, y) = (minx * TILE, miny * TILE);
        (x, y, ((maxx + 1) * TILE).min(w) - x, ((maxy + 1) * TILE).min(h) - y)
    });
    Diff { changed_tiles: n, total_tiles: tx * ty, bbox }
}

/// The 48x30 grey thumbnail open-skydive compares (mean absolute difference),
/// here by point-sampling a 4x4 grid inside each cell.
pub fn fingerprint(f: &Frame) -> Vec<u8> {
    const FW: usize = 48;
    const FH: usize = 30;
    let (r, b) = if f.bgra { (2, 0) } else { (0, 2) };
    let mut out = Vec::with_capacity(FW * FH);
    for cy in 0..FH {
        for cx in 0..FW {
            let mut sum = 0u32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let x = (cx * 4 + sx) * f.w / (FW * 4);
                    let y = (cy * 4 + sy) * f.h / (FH * 4);
                    let p = &f.data[(y * f.w + x) * 4..];
                    sum += (p[r] as u32 * 3 + p[1] as u32 * 6 + p[b] as u32) / 10;
                }
            }
            out.push((sum / 16) as u8);
        }
    }
    out
}

pub fn fingerprint_mad(a: &[u8], b: &[u8]) -> f32 {
    let s: u32 = a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u32).sum();
    s as f32 / a.len().max(1) as f32
}

/// Crop (x, y, w, h), shrink to at most `max_w` wide, encode as JPEG.
pub fn encode_jpeg(f: &Frame, crop: Option<(usize, usize, usize, usize)>, max_w: usize, quality: u8) -> Result<Vec<u8>> {
    let (x0, y0, cw, ch) = crop.unwrap_or((0, 0, f.w, f.h));
    let mut rgba = Vec::with_capacity(cw * ch * 4);
    for y in y0..y0 + ch {
        let row = &f.data[(y * f.w + x0) * 4..(y * f.w + x0 + cw) * 4];
        if f.bgra {
            for p in row.chunks_exact(4) {
                rgba.extend_from_slice(&[p[2], p[1], p[0], 255]);
            }
        } else {
            rgba.extend_from_slice(row);
        }
    }
    let (dw, dh) = if cw > max_w { (max_w, (ch * max_w / cw).max(1)) } else { (cw, ch) };
    let src = fir::images::Image::from_vec_u8(cw as u32, ch as u32, rgba, fir::PixelType::U8x4)?;
    let small = if (dw, dh) == (cw, ch) {
        src
    } else {
        let mut dst = fir::images::Image::new(dw as u32, dh as u32, fir::PixelType::U8x4);
        let opts = fir::ResizeOptions::new().resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Bilinear));
        fir::Resizer::new().resize(&src, &mut dst, &opts)?;
        dst
    };
    let rgb: Vec<u8> = small.buffer().chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    let mut out = Vec::with_capacity(64 * 1024);
    JpegEncoder::new_with_quality(&mut out, quality).encode(&rgb, dw as u32, dh as u32, image::ExtendedColorType::Rgb8)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: usize, h: usize, v: u8) -> Frame {
        Frame { w, h, data: vec![v; w * h * 4], bgra: true }
    }

    #[test]
    fn identical_frames_have_no_diff() {
        let d = tile_diff(&frame(200, 130, 7), &frame(200, 130, 7));
        assert_eq!((d.changed_tiles, d.bbox), (0, None));
        assert_eq!(d.total_tiles, 4 * 3);
    }

    #[test]
    fn one_pixel_marks_one_tile_and_its_box() {
        let a = frame(200, 130, 7);
        let mut b = frame(200, 130, 7);
        b.data[(70 * 200 + 130) * 4] = 9; // x 130, y 70: tile (2, 1)
        let d = tile_diff(&a, &b);
        assert_eq!(d.changed_tiles, 1);
        assert_eq!(d.bbox, Some((128, 64, 64, 64)));
    }

    #[test]
    fn edge_tiles_are_clipped_to_the_frame() {
        let a = frame(200, 130, 7);
        let mut b = frame(200, 130, 7);
        b.data[(129 * 200 + 199) * 4 + 1] = 0; // last pixel
        assert_eq!(tile_diff(&a, &b).bbox, Some((192, 128, 8, 2)));
    }

    #[test]
    fn fingerprint_sees_a_large_change_only() {
        let a = frame(960, 600, 10);
        let mut b = frame(960, 600, 10);
        assert_eq!(fingerprint_mad(&fingerprint(&a), &fingerprint(&b)), 0.0);
        for p in b.data[..960 * 300 * 4].iter_mut() {
            *p = 200;
        }
        assert!(fingerprint_mad(&fingerprint(&a), &fingerprint(&b)) > 50.0);
    }

    #[test]
    fn jpeg_of_a_crop_is_smaller_than_the_frame() {
        let mut f = frame(640, 400, 0);
        for (i, p) in f.data.iter_mut().enumerate() {
            *p = (i * 31 % 251) as u8;
        }
        let full = encode_jpeg(&f, None, 320, 60).unwrap();
        let crop = encode_jpeg(&f, Some((64, 64, 128, 64)), 320, 60).unwrap();
        assert!(crop.len() < full.len());
        assert_eq!(&full[..2], &[0xFF, 0xD8]);
    }
}

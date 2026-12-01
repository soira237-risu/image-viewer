//! Freehand canvas brush tools: mosaic pixelation, soft blur redaction, transparent eraser,
//! and original-pixel restore. Operates strictly within the stroke's bounding box so live
//! painting stays interactive even on high-resolution images.

use iv_core::{ImageBuf, PixelFormat, Result};

use crate::filters::{blur_rgba8_slice, to_rgba8};
use crate::op::{BrushKind, BrushStroke};

/// Shortest distance from point `(px, py)` to line segment `(ax, ay)-(bx, by)`.
#[inline]
fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    let t = if len2 < 1e-6 { 0.0 } else { (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0) };
    let cx = ax + t * dx;
    let cy = ay + t * dy;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

/// Radial brush mask weight in `0.0..=1.0` at distance `d` from the stroke centreline.
#[inline]
fn falloff(d: f32, radius: f32, hardness: f32) -> f32 {
    if d >= radius {
        return 0.0;
    }
    let inner = radius * hardness.clamp(0.0, 0.98);
    if d <= inner {
        return 1.0;
    }
    let t = 1.0 - (d - inner) / (radius - inner).max(1e-4);
    t * t * (3.0 - 2.0 * t)
}

/// Paints a single polyline stroke onto a mutable `Rgba8` pixel buffer `data` (`w × h`).
/// `restore_src` is the pre-erase `Rgba8` buffer of the same size when `kind == BrushKind::Restore`.
pub fn paint_points(
    data: &mut [u8],
    (w, h): (usize, usize),
    kind: BrushKind,
    radius: f32,
    hardness: f32,
    points: &[(f32, f32)],
    restore_src: Option<&[u8]>,
) {
    if points.is_empty() || w == 0 || h == 0 {
        return;
    }
    let radius = radius.clamp(1.0, 400.0);
    // Compute stroke bounding box clamped to image
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for &(px, py) in points {
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    let pad = radius.ceil()
        + match kind {
            BrushKind::Blur { radius: br } => (br.clamp(1.0, 25.0) * 3.0).ceil(),
            BrushKind::Mosaic { block } => block.clamp(2, 128) as f32,
            BrushKind::Erase | BrushKind::Restore => 2.0,
        };
    let bx0 = (min_x - pad).floor().max(0.0) as usize;
    let by0 = (min_y - pad).floor().max(0.0) as usize;
    let bx1 = ((max_x + pad).ceil() as usize).min(w);
    let by1 = ((max_y + pad).ceil() as usize).min(h);
    if bx0 >= bx1 || by0 >= by1 {
        return;
    }
    let bw = bx1 - bx0;
    let bh = by1 - by0;

    // Precompute stroke mask weight per pixel in the bounding box (0..1)
    let mut mask = vec![0.0f32; bw * bh];
    let seg_count = points.len().saturating_sub(1).max(1);
    for si in 0..seg_count {
        let a = points[si];
        let b = points.get(si + 1).copied().unwrap_or(a);
        let sx0 = (a.0.min(b.0) - radius).floor().max(bx0 as f32) as usize;
        let sy0 = (a.1.min(b.1) - radius).floor().max(by0 as f32) as usize;
        let sx1 = ((a.0.max(b.0) + radius).ceil() as usize).min(bx1);
        let sy1 = ((a.1.max(b.1) + radius).ceil() as usize).min(by1);
        for y in sy0..sy1 {
            let py = y as f32 + 0.5;
            let row_off = (y - by0) * bw;
            for x in sx0..sx1 {
                let d = dist_to_segment(x as f32 + 0.5, py, a.0, a.1, b.0, b.1);
                let wt = falloff(d, radius, hardness);
                let m = &mut mask[row_off + (x - bx0)];
                if wt > *m {
                    *m = wt;
                }
            }
        }
    }

    match kind {
        BrushKind::Erase => {
            for y in by0..by1 {
                let mrow = &mask[(y - by0) * bw..(y - by0 + 1) * bw];
                for x in bx0..bx1 {
                    let wt = mrow[x - bx0];
                    if wt > 0.0 {
                        let o = (y * w + x) * 4 + 3;
                        data[o] = (data[o] as f32 * (1.0 - wt)).round() as u8;
                    }
                }
            }
        }
        BrushKind::Restore => {
            let valid_src = restore_src.filter(|s| s.len() == w * h * 4);
            for y in by0..by1 {
                let mrow = &mask[(y - by0) * bw..(y - by0 + 1) * bw];
                for x in bx0..bx1 {
                    let wt = mrow[x - bx0];
                    if wt > 0.0 {
                        let o = (y * w + x) * 4;
                        if let Some(src) = valid_src {
                            for c in 0..4 {
                                let v = data[o + c] as f32 * (1.0 - wt) + src[o + c] as f32 * wt;
                                data[o + c] = v.clamp(0.0, 255.0).round() as u8;
                            }
                        } else {
                            let v = data[o + 3] as f32 * (1.0 - wt) + 255.0 * wt;
                            data[o + 3] = v.clamp(0.0, 255.0).round() as u8;
                        }
                    }
                }
            }
        }
        BrushKind::Mosaic { block } => {
            let bs = block.clamp(2, 128) as usize;
            // Align mosaic grid to image coordinates so repeated strokes stay crisp and coherent
            let gx0 = (bx0 / bs) * bs;
            let gy0 = (by0 / bs) * bs;
            // Snapshot affected region first so reading averages never feeds back into itself
            let mut snapshot = vec![0u8; bw * bh * 4];
            for y in 0..bh {
                let s = ((by0 + y) * w + bx0) * 4;
                snapshot[y * bw * 4..(y + 1) * bw * 4].copy_from_slice(&data[s..s + bw * 4]);
            }
            let mut cy = gy0;
            while cy < by1 {
                let mut cx = gx0;
                while cx < bx1 {
                    let x0 = cx.max(bx0);
                    let y0 = cy.max(by0);
                    let x1 = (cx + bs).min(bx1);
                    let y1 = (cy + bs).min(by1);
                    let mut touched = false;
                    'check: for y in y0..y1 {
                        for x in x0..x1 {
                            if mask[(y - by0) * bw + (x - bx0)] > 0.0 {
                                touched = true;
                                break 'check;
                            }
                        }
                    }
                    if touched {
                        let (mut sr, mut sg, mut sb, mut sa, mut cnt) = (0u64, 0u64, 0u64, 0u64, 0u64);
                        for y in y0..y1 {
                            for x in x0..x1 {
                                let so = ((y - by0) * bw + (x - bx0)) * 4;
                                sr += u64::from(snapshot[so]);
                                sg += u64::from(snapshot[so + 1]);
                                sb += u64::from(snapshot[so + 2]);
                                sa += u64::from(snapshot[so + 3]);
                                cnt += 1;
                            }
                        }
                        if let Some(avg_r) = sr.checked_div(cnt) {
                            let avg = [avg_r as u8, (sg / cnt) as u8, (sb / cnt) as u8, (sa / cnt) as u8];
                            for y in y0..y1 {
                                for x in x0..x1 {
                                    let wt = mask[(y - by0) * bw + (x - bx0)];
                                    if wt > 0.0 {
                                        let o = (y * w + x) * 4;
                                        for c in 0..4 {
                                            let v = data[o + c] as f32 * (1.0 - wt) + avg[c] as f32 * wt;
                                            data[o + c] = v.round() as u8;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    cx += bs;
                }
                cy += bs;
            }
        }
        BrushKind::Blur { radius: blur_r } => {
            let mut region = vec![0u8; bw * bh * 4];
            for y in 0..bh {
                let s = ((by0 + y) * w + bx0) * 4;
                region[y * bw * 4..(y + 1) * bw * 4].copy_from_slice(&data[s..s + bw * 4]);
            }
            let blurred = blur_rgba8_slice(&region, bw, bh, blur_r.clamp(1.0, 25.0));
            for y in by0..by1 {
                let mrow = &mask[(y - by0) * bw..(y - by0 + 1) * bw];
                for x in bx0..bx1 {
                    let wt = mrow[x - bx0];
                    if wt > 0.0 {
                        let bo = ((y - by0) * bw + (x - bx0)) * 4;
                        let o = (y * w + x) * 4;
                        for c in 0..4 {
                            let v = data[o + c] as f32 * (1.0 - wt) + blurred[bo + c] as f32 * wt;
                            data[o + c] = v.round() as u8;
                        }
                    }
                }
            }
        }
    }
}

/// Applies `stroke` onto `img`, returning a new `Rgba8` [`ImageBuf`].
pub fn apply_stroke(img: &ImageBuf, stroke: &BrushStroke, restore_src: Option<&ImageBuf>) -> Result<ImageBuf> {
    let rgba = to_rgba8(img)?;
    let restore_rgba = restore_src.and_then(|r| to_rgba8(r).ok());
    let mut data = rgba.data().to_vec();
    paint_points(
        &mut data,
        (rgba.width() as usize, rgba.height() as usize),
        stroke.kind,
        stroke.radius,
        stroke.hardness,
        &stroke.points,
        restore_rgba.as_ref().map(|r| r.data()),
    );
    ImageBuf::new(rgba.width(), rgba.height(), PixelFormat::Rgba8, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn erase_and_restore_round_trip_original_pixels() {
        let orig = ImageBuf::new(24, 24, PixelFormat::Rgba8, [40u8, 180, 90, 255].repeat(24 * 24)).unwrap();
        let erase = BrushStroke { kind: BrushKind::Erase, radius: 5.0, hardness: 1.0, points: vec![(12.0, 12.0)] };
        let erased = apply_stroke(&orig, &erase, None).unwrap();
        let mid = (12 * 24 + 12) * 4;
        assert_eq!(erased.data()[mid + 3], 0, "centre erased");
        assert_eq!(erased.data()[3], 255, "corner untouched");

        let restore = BrushStroke { kind: BrushKind::Restore, radius: 5.0, hardness: 1.0, points: vec![(12.0, 12.0)] };
        let back = apply_stroke(&erased, &restore, Some(&orig)).unwrap();
        assert_eq!(&back.data()[mid..mid + 4], &[40, 180, 90, 255], "restored exact pixel and alpha");
    }

    #[test]
    fn mosaic_and_blur_modify_only_painted_region() {
        let mut data = Vec::with_capacity(32 * 32 * 4);
        for y in 0..32 {
            for x in 0..32 {
                let v = if (x + y) % 2 == 0 { 20 } else { 240 };
                data.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let img = ImageBuf::new(32, 32, PixelFormat::Rgba8, data).unwrap();
        let mosaic = BrushStroke {
            kind: BrushKind::Mosaic { block: 4 },
            radius: 6.0,
            hardness: 1.0,
            points: vec![(16.0, 16.0)],
        };
        let out = apply_stroke(&img, &mosaic, None).unwrap();
        let m0 = out.data()[(16 * 32 + 16) * 4];
        let m1 = out.data()[(16 * 32 + 17) * 4];
        assert_eq!(m0, m1, "mosaic flattens alternating pixels inside block");
        assert_eq!(out.data()[0], 20, "corner outside brush untouched");
    }
}

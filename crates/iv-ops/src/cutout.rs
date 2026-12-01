//! Pure-Rust background removal ("cutout") with zero external models:
//! - [`remove_bg_border`]: samples dominant perimeter colours, flood-fills connected background
//!   pixels in perceptual redmean colour space, applies smooth multi-ring alpha feathering, and
//!   optionally decontaminates background colour fringe on semi-transparent edges.
//! - [`magic_wand_erase`]: erases a clicked colour region (contiguous flood-fill or global match)
//!   with the same smooth feathering and fringe decontamination.

use std::collections::VecDeque;

use iv_core::{ImageBuf, PixelFormat, Result};

use crate::filters::to_rgba8;

/// Perceptual redmean colour distance in `0.0..=765.0` (normalized later to `0..=100` tolerance).
#[inline]
fn color_dist(a: [u8; 3], b: [u8; 3]) -> f32 {
    let r_mean = (a[0] as f32 + b[0] as f32) * 0.5;
    let dr = a[0] as f32 - b[0] as f32;
    let dg = a[1] as f32 - b[1] as f32;
    let db = a[2] as f32 - b[2] as f32;
    let wr = 2.0 + r_mean / 256.0;
    let wb = 2.0 + (255.0 - r_mean) / 256.0;
    (wr * dr * dr + 4.0 * dg * dg + wb * db * db).sqrt()
}

/// Converts a user tolerance (`1..=100`) into a redmean distance threshold.
/// Tuned so low-to-mid values (`10..=30`) cleanly isolate solid/soft studio backgrounds without
/// bleeding into light hair or pastel highlights.
#[inline]
fn threshold_for(tolerance: u8) -> f32 {
    let t = tolerance.clamp(1, 100) as f32 / 100.0;
    (t * 0.35 + t * t * 0.65) * 320.0
}

/// Representative background colours sampled along the perimeter.
///
/// Portraits and illustrations commonly touch the bottom edge, so we track which edges (top,
/// left, right, bottom) each colour cluster appears on. The dominant perimeter cluster is always
/// selected; an additional cluster is kept only when it spans at least 20 % of the perimeter AND
/// appears on at least two edges (handling two-tone or gradient studio backdrops without mistaking
/// a subject touching the bottom edge for background).
fn border_palette(data: &[u8], w: usize, h: usize, merge_dist: f32) -> Vec<[u8; 3]> {
    let step = ((w + h) / 256).max(1);
    let mut samples: Vec<([u8; 3], u8)> = Vec::new();
    let mut push = |x: usize, y: usize, edge_bit: u8| {
        let o = (y * w + x) * 4;
        if data[o + 3] > 16 {
            samples.push(([data[o], data[o + 1], data[o + 2]], edge_bit));
        }
    };
    let mut x = 0;
    while x < w {
        push(x, 0, 1); // top
        if h > 1 {
            push(x, h - 1, 2); // bottom
        }
        x += step;
    }
    let mut y = 0;
    while y < h {
        push(0, y, 4); // left
        if w > 1 {
            push(w - 1, y, 8); // right
        }
        y += step;
    }
    if samples.is_empty() {
        return Vec::new();
    }
    // Greedy clustering: (sum_rgb, count, edge_mask)
    let mut clusters: Vec<([f64; 3], usize, u8)> = Vec::new();
    for &(c, edge_bit) in &samples {
        let mut merged = false;
        for (sum, count, mask) in &mut clusters {
            let mean = [(sum[0] / *count as f64) as u8, (sum[1] / *count as f64) as u8, (sum[2] / *count as f64) as u8];
            if color_dist(c, mean) <= merge_dist {
                sum[0] += c[0] as f64;
                sum[1] += c[1] as f64;
                sum[2] += c[2] as f64;
                *count += 1;
                *mask |= edge_bit;
                merged = true;
                break;
            }
        }
        if !merged && clusters.len() < 12 {
            clusters.push(([c[0] as f64, c[1] as f64, c[2] as f64], 1, edge_bit));
        }
    }
    clusters.sort_by_key(|a| std::cmp::Reverse(a.1));
    let secondary_min = (samples.len() as f32 * 0.20).max(2.0) as usize;
    let mut out: Vec<[u8; 3]> = Vec::new();
    for (idx, (sum, count, mask)) in clusters.into_iter().enumerate() {
        let on_multiple_edges = mask.count_ones() >= 2;
        if idx == 0 || (count >= secondary_min && on_multiple_edges && out.len() < 3) {
            out.push([
                (sum[0] / count as f64).round() as u8,
                (sum[1] / count as f64).round() as u8,
                (sum[2] / count as f64).round() as u8,
            ]);
        }
    }
    out
}

/// Applies the binary `erased` mask (`1` = background, `0` = foreground) with multi-ring distance
/// feathering and optional background-colour decontamination on semi-transparent edge pixels.
fn apply_cutout_mask(
    data: &mut [u8],
    (w, h): (usize, usize),
    erased: &[u8],
    bg_refs: &[[u8; 3]],
    thresh: f32,
    feather: u8,
    decontaminate: bool,
) {
    let n = w * h;
    let feather_r = feather.min(10) as u16;
    // 1. Multi-source BFS distance from erased pixels into foreground (up to feather_r + 1)
    let mut dist = vec![u16::MAX; n];
    let mut queue = VecDeque::new();
    let max_ring = feather_r + 1;
    for idx in 0..n {
        if erased[idx] != 0 {
            dist[idx] = 0;
            // Only enqueue boundary erased pixels that touch at least one foreground pixel
            let (x, y) = (idx % w, idx / w);
            let touches_fg = (x > 0 && erased[idx - 1] == 0)
                || (x + 1 < w && erased[idx + 1] == 0)
                || (y > 0 && erased[idx - w] == 0)
                || (y + 1 < h && erased[idx + w] == 0);
            if touches_fg {
                queue.push_back(idx);
            }
        }
    }
    while let Some(idx) = queue.pop_front() {
        let d = dist[idx];
        if d >= max_ring {
            continue;
        }
        let nd = d + 1;
        let (x, y) = (idx % w, idx / w);
        let mut visit = |ni: usize| {
            if dist[ni] > nd {
                dist[ni] = nd;
                if nd < max_ring {
                    queue.push_back(ni);
                }
            }
        };
        if x > 0 {
            visit(idx - 1);
        }
        if x + 1 < w {
            visit(idx + 1);
        }
        if y > 0 {
            visit(idx - w);
        }
        if y + 1 < h {
            visit(idx + w);
        }
    }

    // 2. Write alpha & decontaminate semi-transparent edge pixels
    let soft_band = (thresh * 1.45).max(thresh + 18.0);
    for idx in 0..n {
        let o = idx * 4;
        if erased[idx] != 0 {
            data[o + 3] = 0;
            continue;
        }
        let d = dist[idx];
        if d == u16::MAX || (feather_r == 0 && d > 1) {
            continue;
        }
        let rgb = [data[o], data[o + 1], data[o + 2]];
        let (nearest_bg, min_d) = bg_refs
            .iter()
            .map(|&bg| (bg, color_dist(rgb, bg)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap_or(([255, 255, 255], f32::MAX));

        // Combine geometric distance ramp with perceptual colour closeness at the 1px transition
        let mut factor = 1.0f32;
        if feather_r > 0 && d <= feather_r {
            let geo = d as f32 / (feather_r as f32 + 1.0);
            // Smoothstep curve for natural anti-aliasing
            let smooth = geo * geo * (3.0 - 2.0 * geo);
            // If pixel colour is close to the background, let the smooth ramp soften it;
            // if pixel colour is strongly distinct from background, preserve crisp foreground edges
            let bg_closeness = if min_d < soft_band {
                1.0 - ((min_d - thresh).max(0.0) / (soft_band - thresh).max(1.0)).clamp(0.0, 1.0)
            } else {
                0.25
            };
            factor = 1.0 - (1.0 - smooth) * bg_closeness;
        } else if d == 1 && min_d < soft_band {
            // Even with feather=0, gently anti-alias pixels sitting right on the colour threshold
            let t = ((min_d - thresh) / (soft_band - thresh).max(1.0)).clamp(0.0, 1.0);
            factor = 0.35 + 0.65 * t;
        }

        if factor < 0.995 {
            let old_a = data[o + 3] as f32 / 255.0;
            let new_a = (old_a * factor).clamp(0.0, 1.0);
            data[o + 3] = (new_a * 255.0).round() as u8;
            if decontaminate && new_a > 0.08 && new_a < 0.98 {
                // Undo premultiplied background bleed: fg = (c - (1 - factor) * bg) / factor
                let f = factor.max(0.25);
                for c in 0..3 {
                    let fg = (rgb[c] as f32 - (1.0 - f) * nearest_bg[c] as f32) / f;
                    data[o + c] = fg.clamp(0.0, 255.0).round() as u8;
                }
            }
        }
    }
}

/// One-click pure-Rust border-seeded background removal.
/// Samples dominant colours around the perimeter, flood-fills connected background pixels,
/// softens the edge with `feather` px anti-aliasing, and optionally decontaminates edge halos.
pub fn remove_bg_border(img: &ImageBuf, tolerance: u8, feather: u8, decontaminate: bool) -> Result<ImageBuf> {
    let rgba = to_rgba8(img)?;
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    if w == 0 || h == 0 {
        return Ok(rgba);
    }
    let thresh = threshold_for(tolerance);
    let palette = border_palette(rgba.data(), w, h, (thresh * 0.6).max(20.0));
    if palette.is_empty() {
        return Ok(rgba);
    }
    let src = rgba.data();
    let n = w * h;
    let mut erased = vec![0u8; n];
    // Keep track of which palette colour seeded each erased pixel so gradients stay bounded
    let mut seed_idx = vec![0u8; n];
    let mut queue = VecDeque::new();

    let match_palette = |rgb: [u8; 3]| -> Option<usize> {
        palette
            .iter()
            .enumerate()
            .filter_map(|(i, &bg)| {
                let d = color_dist(rgb, bg);
                (d <= thresh).then_some((i, d))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    };

    // Seed from all 4 edges
    let mut try_seed = |x: usize, y: usize| {
        let idx = y * w + x;
        if erased[idx] != 0 {
            return;
        }
        let o = idx * 4;
        if src[o + 3] <= 16 {
            erased[idx] = 1;
            seed_idx[idx] = 0;
            queue.push_back(idx);
            return;
        }
        if let Some(pi) = match_palette([src[o], src[o + 1], src[o + 2]]) {
            erased[idx] = 1;
            seed_idx[idx] = pi as u8;
            queue.push_back(idx);
        }
    };
    for x in 0..w {
        try_seed(x, 0);
        if h > 1 {
            try_seed(x, h - 1);
        }
    }
    for y in 0..h {
        try_seed(0, y);
        if w > 1 {
            try_seed(w - 1, y);
        }
    }

    let local_step = (thresh * 0.35).max(8.0);
    let max_drift = thresh * 1.12;
    while let Some(idx) = queue.pop_front() {
        let (x, y) = (idx % w, idx / w);
        let o = idx * 4;
        let cur_rgb = [src[o], src[o + 1], src[o + 2]];
        let si = seed_idx[idx];
        let seed_rgb = palette[si as usize];
        let mut try_neighbor = |ni: usize| {
            if erased[ni] != 0 {
                return;
            }
            let no = ni * 4;
            if src[no + 3] <= 16 {
                erased[ni] = 1;
                seed_idx[ni] = si;
                queue.push_back(ni);
                return;
            }
            let nrgb = [src[no], src[no + 1], src[no + 2]];
            let d_seed = color_dist(nrgb, seed_rgb);
            let ok = d_seed <= thresh || (d_seed <= max_drift && color_dist(nrgb, cur_rgb) <= local_step);
            if ok {
                erased[ni] = 1;
                seed_idx[ni] = si;
                queue.push_back(ni);
            }
        };
        if x > 0 {
            try_neighbor(idx - 1);
        }
        if x + 1 < w {
            try_neighbor(idx + 1);
        }
        if y > 0 {
            try_neighbor(idx - w);
        }
        if y + 1 < h {
            try_neighbor(idx + w);
        }
    }

    let mut out = src.to_vec();
    apply_cutout_mask(&mut out, (w, h), &erased, &palette, thresh, feather, decontaminate);
    ImageBuf::new(rgba.width(), rgba.height(), PixelFormat::Rgba8, out)
}

/// Magic-wand background/colour removal seeded at `(x, y)` in image pixels.
pub fn magic_wand_erase(
    img: &ImageBuf,
    x: u32,
    y: u32,
    tolerance: u8,
    contiguous: bool,
    feather: u8,
    decontaminate: bool,
) -> Result<ImageBuf> {
    let rgba = to_rgba8(img)?;
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    if w == 0 || h == 0 || x as usize >= w || y as usize >= h {
        return Ok(rgba);
    }
    let src = rgba.data();
    let start_idx = y as usize * w + x as usize;
    let so = start_idx * 4;
    if src[so + 3] <= 8 {
        return Ok(rgba);
    }
    let target = [src[so], src[so + 1], src[so + 2]];
    let thresh = threshold_for(tolerance);
    let n = w * h;
    let mut erased = vec![0u8; n];

    if contiguous {
        let mut queue = VecDeque::new();
        erased[start_idx] = 1;
        queue.push_back(start_idx);
        let local_step = (thresh * 0.35).max(8.0);
        let max_drift = thresh * 1.10;
        while let Some(idx) = queue.pop_front() {
            let (cx, cy) = (idx % w, idx / w);
            let o = idx * 4;
            let cur_rgb = [src[o], src[o + 1], src[o + 2]];
            let mut visit = |ni: usize| {
                if erased[ni] != 0 {
                    return;
                }
                let no = ni * 4;
                if src[no + 3] <= 8 {
                    return;
                }
                let nrgb = [src[no], src[no + 1], src[no + 2]];
                let dt = color_dist(nrgb, target);
                if dt <= thresh || (dt <= max_drift && color_dist(nrgb, cur_rgb) <= local_step) {
                    erased[ni] = 1;
                    queue.push_back(ni);
                }
            };
            if cx > 0 {
                visit(idx - 1);
            }
            if cx + 1 < w {
                visit(idx + 1);
            }
            if cy > 0 {
                visit(idx - w);
            }
            if cy + 1 < h {
                visit(idx + w);
            }
        }
    } else {
        for (idx, cell) in erased.iter_mut().enumerate() {
            let o = idx * 4;
            if src[o + 3] > 8 && color_dist([src[o], src[o + 1], src[o + 2]], target) <= thresh {
                *cell = 1;
            }
        }
    }

    let mut out = src.to_vec();
    apply_cutout_mask(&mut out, (w, h), &erased, &[target], thresh, feather, decontaminate);
    ImageBuf::new(rgba.width(), rgba.height(), PixelFormat::Rgba8, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// White background with a centred coloured square (subject).
    fn subject_on_white(w: u32, h: u32) -> ImageBuf {
        let mut data = vec![255u8; (w * h * 4) as usize];
        for y in h / 4..(3 * h / 4) {
            for x in w / 4..(3 * w / 4) {
                let o = ((y * w + x) * 4) as usize;
                data[o..o + 4].copy_from_slice(&[210, 40, 80, 255]);
            }
        }
        ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap()
    }

    #[test]
    fn remove_bg_border_erases_outer_background_and_preserves_subject() {
        let img = subject_on_white(32, 32);
        let out = remove_bg_border(&img, 25, 2, true).unwrap();
        // Corner is transparent
        assert_eq!(out.data()[3], 0);
        // Centre of subject is fully opaque and retains its colour
        let mid = ((16 * 32 + 16) * 4) as usize;
        assert_eq!(&out.data()[mid..mid + 4], &[210, 40, 80, 255]);
    }

    #[test]
    fn magic_wand_contiguous_vs_global_respects_enclosed_islands() {
        // White background + dark box containing an enclosed white island in the centre
        let mut data = vec![255u8; 32 * 32 * 4];
        for y in 6..26 {
            for x in 6..26 {
                let is_island = (12..20).contains(&x) && (12..20).contains(&y);
                let c = if is_island { [255, 255, 255, 255] } else { [30, 30, 60, 255] };
                let o = (y * 32 + x) * 4;
                data[o..o + 4].copy_from_slice(&c);
            }
        }
        let img = ImageBuf::new(32, 32, PixelFormat::Rgba8, data).unwrap();
        let center = (16 * 32 + 16) * 4 + 3;

        let contig = magic_wand_erase(&img, 0, 0, 20, true, 0, false).unwrap();
        assert_eq!(contig.data()[3], 0, "outer white erased");
        assert_eq!(contig.data()[center], 255, "enclosed white island kept when contiguous");

        let global = magic_wand_erase(&img, 0, 0, 20, false, 0, false).unwrap();
        assert_eq!(global.data()[3], 0);
        assert_eq!(global.data()[center], 0, "enclosed white island also erased when non-contiguous");
    }
}

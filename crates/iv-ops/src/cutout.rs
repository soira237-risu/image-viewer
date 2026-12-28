//! Pure-Rust background removal ("cutout") with zero external models:
//! - [`remove_bg_border`]: samples dominant perimeter colours, flood-fills connected background
//!   pixels in perceptual redmean colour space, applies smooth multi-ring alpha feathering, and
//!   optionally decontaminates background colour fringe on semi-transparent edges.
//! - [`magic_wand_erase`]: erases a clicked colour region (contiguous flood-fill or global match)
//!   with the same smooth feathering and fringe decontamination.

use std::collections::VecDeque;

use iv_core::{ImageBuf, PixelFormat, Result};
use rayon::prelude::*;

use crate::filters::to_rgba8;

/// Squared perceptual redmean colour distance (the value before [`color_dist`]'s square root).
#[inline]
fn color_dist_sq(a: [u8; 3], b: [u8; 3]) -> f32 {
    let r_mean = (a[0] as f32 + b[0] as f32) * 0.5;
    let dr = a[0] as f32 - b[0] as f32;
    let dg = a[1] as f32 - b[1] as f32;
    let db = a[2] as f32 - b[2] as f32;
    let wr = 2.0 + r_mean / 256.0;
    let wb = 2.0 + (255.0 - r_mean) / 256.0;
    wr * dr * dr + 4.0 * dg * dg + wb * db * db
}

/// Perceptual redmean colour distance in `0.0..=765.0` (normalized later to `0..=100` tolerance).
#[inline]
fn color_dist(a: [u8; 3], b: [u8; 3]) -> f32 {
    color_dist_sq(a, b).sqrt()
}

/// Whether `d_sq.sqrt() <= thresh` without taking the square root on the common path.
///
/// Outside a narrow rounding band around `thresh * thresh` the squared comparison is exact;
/// inside it we fall back to the original `sqrt` comparison so boundary decisions are identical.
#[inline]
fn within_sq(d_sq: f32, thresh: f32, thresh_sq: f32) -> bool {
    if (d_sq - thresh_sq).abs() <= thresh_sq * 1e-4 { d_sq.sqrt() <= thresh } else { d_sq <= thresh_sq }
}

/// Whether `color_dist(a, b) <= thresh`, using [`within_sq`].
#[inline]
fn within_dist(a: [u8; 3], b: [u8; 3], thresh: f32, thresh_sq: f32) -> bool {
    within_sq(color_dist_sq(a, b), thresh, thresh_sq)
}

/// Packs pixel coordinates into the BFS queue so pops never need `idx % w` or `idx / w`.
#[inline]
fn pack_xy(x: usize, y: usize) -> u64 {
    ((y as u64) << 32) | x as u64
}

#[inline]
fn unpack_xy(p: u64) -> (usize, usize) {
    ((p as u32) as usize, ((p >> 32) as u32) as usize)
}

/// Below this many pixels the final mask pass runs sequentially, avoiding Rayon overhead on
/// tiny images and on one-thread pools.
const PARALLEL_MASK_MIN_PIXELS: usize = 64 * 1024;

/// Flood-fill pixel classes. `T` pixels match the background/target unconditionally, `D` pixels
/// are within the drift band and need a local colour step from an accepted neighbour.
const STATE_BLOCKED: u8 = 0;
const STATE_T: u8 = 1;
const STATE_D: u8 = 2;
const STATE_ERASED: u8 = 3;

/// Parameters shared by the classified scanline flood fill.
#[derive(Clone, Copy)]
struct FloodSpec {
    baseline: [u8; 3],
    thresh: f32,
    thresh_sq: f32,
    max_drift: f32,
    max_drift_sq: f32,
    local_step: f32,
    local_step_sq: f32,
    alpha_cut: u8,
    accept_transparent: bool,
}

impl FloodSpec {
    fn new(
        baseline: [u8; 3],
        thresh: f32,
        max_drift: f32,
        local_step: f32,
        alpha_cut: u8,
        accept_transparent: bool,
    ) -> Self {
        Self {
            baseline,
            thresh,
            thresh_sq: thresh * thresh,
            max_drift,
            max_drift_sq: max_drift * max_drift,
            local_step,
            local_step_sq: local_step * local_step,
            alpha_cut,
            accept_transparent,
        }
    }
}

/// Classifies one row for the scanline flood fill.
#[inline]
fn classify_flood_row(srow: &[u8], strow: &mut [u8], spec: FloodSpec) {
    for (x, cell) in strow.iter_mut().enumerate() {
        let o = x * 4;
        let a = srow[o + 3];
        *cell = if a <= spec.alpha_cut {
            if spec.accept_transparent { STATE_T } else { STATE_BLOCKED }
        } else {
            let rgb = [srow[o], srow[o + 1], srow[o + 2]];
            if rgb == spec.baseline {
                STATE_T
            } else {
                let d_sq = color_dist_sq(rgb, spec.baseline);
                if within_sq(d_sq, spec.thresh, spec.thresh_sq) {
                    STATE_T
                } else if within_sq(d_sq, spec.max_drift, spec.max_drift_sq) {
                    STATE_D
                } else {
                    STATE_BLOCKED
                }
            }
        };
    }
}

/// Classification pass of the scanline flood fill: parallel per row when large and multi-threaded.
fn classify_flood(src: &[u8], (w, h): (usize, usize), spec: FloodSpec, parallel: bool) -> Vec<u8> {
    let mut state = vec![0u8; w * h];
    let row_bytes = w * 4;
    if parallel {
        state.par_chunks_mut(w).zip(src.par_chunks(row_bytes)).for_each(|(strow, srow)| {
            classify_flood_row(srow, strow, spec);
        });
    } else {
        for (strow, srow) in state.chunks_mut(w).zip(src.chunks(row_bytes)) {
            classify_flood_row(srow, strow, spec);
        }
    }
    state
}

/// Accepts a `D` neighbour if the local colour step from the accepted parent pixel is small enough.
#[inline]
#[allow(clippy::too_many_arguments)]
fn try_accept_d(
    state: &mut [u8],
    src: &[u8],
    (nx, ny): (usize, usize),
    (px, py): (usize, usize),
    w: usize,
    spec: FloodSpec,
    d_stack: &mut Vec<u64>,
) {
    let ni = ny * w + nx;
    if state[ni] == STATE_D {
        let no = ni * 4;
        let po = (py * w + px) * 4;
        let a = [src[no], src[no + 1], src[no + 2]];
        let b = [src[po], src[po + 1], src[po + 2]];
        if within_sq(color_dist_sq(a, b), spec.local_step, spec.local_step_sq) {
            state[ni] = STATE_ERASED;
            d_stack.push(pack_xy(nx, ny));
        }
    }
}

/// Flood-fills one unconditionally-matching (`T`) component from a seed pixel using horizontal
/// spans; every accepted span also checks its `D` boundary and queues any pixel that links locally.
#[allow(clippy::too_many_arguments)]
fn fill_t_component(
    seed_x: usize,
    seed_y: usize,
    state: &mut [u8],
    src: &[u8],
    (w, h): (usize, usize),
    spec: FloodSpec,
    d_stack: &mut Vec<u64>,
) {
    let mut stack = vec![pack_xy(seed_x, seed_y)];
    while let Some(p) = stack.pop() {
        let (sx, sy) = unpack_xy(p);
        let row = sy * w;
        if state[row + sx] != STATE_T {
            continue;
        }
        let mut left = sx;
        while left > 0 && state[row + left - 1] == STATE_T {
            left -= 1;
        }
        let mut right = sx;
        while right + 1 < w && state[row + right + 1] == STATE_T {
            right += 1;
        }
        for x in left..=right {
            state[row + x] = STATE_ERASED;
        }
        if left > 0 {
            try_accept_d(state, src, (left - 1, sy), (left, sy), w, spec, d_stack);
        }
        if right + 1 < w {
            try_accept_d(state, src, (right + 1, sy), (right, sy), w, spec, d_stack);
        }
        for ny in [sy.wrapping_sub(1), sy + 1] {
            if ny >= h {
                continue;
            }
            let nrow = ny * w;
            let mut run_start: Option<usize> = None;
            for x in left..=right {
                let ni = nrow + x;
                let s = state[ni];
                if s == STATE_T {
                    if run_start.is_none() {
                        run_start = Some(x);
                    }
                } else {
                    if let Some(rs) = run_start.take() {
                        stack.push(pack_xy(rs, ny));
                    }
                    if s == STATE_D {
                        try_accept_d(state, src, (x, ny), (x, sy), w, spec, d_stack);
                    }
                }
            }
            if let Some(rs) = run_start {
                stack.push(pack_xy(rs, ny));
            }
        }
    }
}

/// Continues the scanline flood from one accepted `D` neighbour.
#[allow(clippy::too_many_arguments)]
fn explore_from_d(
    (nx, ny): (usize, usize),
    cur_rgb: [u8; 3],
    state: &mut [u8],
    src: &[u8],
    (w, h): (usize, usize),
    spec: FloodSpec,
    d_stack: &mut Vec<u64>,
) {
    let ni = ny * w + nx;
    match state[ni] {
        STATE_T => fill_t_component(nx, ny, state, src, (w, h), spec, d_stack),
        STATE_D => {
            let no = ni * 4;
            let nrgb = [src[no], src[no + 1], src[no + 2]];
            if within_sq(color_dist_sq(nrgb, cur_rgb), spec.local_step, spec.local_step_sq) {
                state[ni] = STATE_ERASED;
                d_stack.push(pack_xy(nx, ny));
            }
        }
        _ => {}
    }
}

/// Runs the scanline flood from `seeds` and maps `state` back to a binary erased mask.
#[allow(clippy::too_many_arguments)]
fn finish_flood(
    mut state: Vec<u8>,
    src: &[u8],
    (w, h): (usize, usize),
    spec: FloodSpec,
    seeds: &[(usize, usize)],
    parallel: bool,
) -> Vec<u8> {
    let mut d_stack: Vec<u64> = Vec::new();
    for &(sx, sy) in seeds {
        if state[sy * w + sx] == STATE_T {
            fill_t_component(sx, sy, &mut state, src, (w, h), spec, &mut d_stack);
        }
    }
    while let Some(p) = d_stack.pop() {
        let (dx, dy) = unpack_xy(p);
        let cur_o = (dy * w + dx) * 4;
        let cur_rgb = [src[cur_o], src[cur_o + 1], src[cur_o + 2]];
        if dx > 0 {
            explore_from_d((dx - 1, dy), cur_rgb, &mut state, src, (w, h), spec, &mut d_stack);
        }
        if dx + 1 < w {
            explore_from_d((dx + 1, dy), cur_rgb, &mut state, src, (w, h), spec, &mut d_stack);
        }
        if dy > 0 {
            explore_from_d((dx, dy - 1), cur_rgb, &mut state, src, (w, h), spec, &mut d_stack);
        }
        if dy + 1 < h {
            explore_from_d((dx, dy + 1), cur_rgb, &mut state, src, (w, h), spec, &mut d_stack);
        }
    }
    if parallel {
        state.par_chunks_mut(w).for_each(|row| {
            for v in row {
                *v = u8::from(*v == STATE_ERASED);
            }
        });
    } else {
        for v in &mut state {
            *v = u8::from(*v == STATE_ERASED);
        }
    }
    state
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

/// Applies the mask's alpha and optional decontamination for one row of pixels.
#[allow(clippy::too_many_arguments)]
fn apply_mask_row(
    data_row: &mut [u8],
    erased_row: &[u8],
    dist_row: &[u16],
    bg_refs: &[[u8; 3]],
    thresh: f32,
    soft_band: f32,
    feather_r: u16,
    decontaminate: bool,
) {
    for x in 0..erased_row.len() {
        let o = x * 4;
        if erased_row[x] != 0 {
            data_row[o + 3] = 0;
            continue;
        }
        let d = dist_row[x];
        if d == u16::MAX || (feather_r == 0 && d > 1) {
            continue;
        }
        let rgb = [data_row[o], data_row[o + 1], data_row[o + 2]];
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
            let old_a = data_row[o + 3] as f32 / 255.0;
            let new_a = (old_a * factor).clamp(0.0, 1.0);
            data_row[o + 3] = (new_a * 255.0).round() as u8;
            if decontaminate && new_a > 0.08 && new_a < 0.98 {
                // Undo premultiplied background bleed: fg = (c - (1 - factor) * bg) / factor
                let f = factor.max(0.25);
                for c in 0..3 {
                    let fg = (rgb[c] as f32 - (1.0 - f) * nearest_bg[c] as f32) / f;
                    data_row[o + c] = fg.clamp(0.0, 255.0).round() as u8;
                }
            }
        }
    }
}

/// Applies the binary `erased` mask (`1` = background, `0` = foreground) with multi-ring distance
/// feathering and optional background-colour decontamination on semi-transparent edge pixels,
/// copying `src` into the returned buffer as each row is processed.
fn apply_cutout_mask(
    src: &[u8],
    (w, h): (usize, usize),
    erased: &[u8],
    bg_refs: &[[u8; 3]],
    thresh: f32,
    feather: u8,
    decontaminate: bool,
) -> Vec<u8> {
    let n = w * h;
    let feather_r = feather.min(10) as u16;
    let parallel = n >= PARALLEL_MASK_MIN_PIXELS && rayon::current_num_threads() > 1;
    // 1. Multi-source BFS distance from erased pixels into foreground (up to feather_r + 1).
    // The distance values are unique regardless of seed order, so the boundary-seed scan can run
    // in parallel across rows.
    let mut dist = vec![u16::MAX; n];
    let max_ring = feather_r + 1;
    let seeds: Vec<u64> = if parallel {
        dist.par_chunks_mut(w)
            .enumerate()
            .fold(Vec::new, |mut seeds, (y, dist_row)| {
                let row = y * w;
                for (x, cell) in dist_row.iter_mut().enumerate() {
                    let idx = row + x;
                    if erased[idx] == 0 {
                        continue;
                    }
                    *cell = 0;
                    // Only enqueue boundary erased pixels that touch at least one foreground pixel
                    let touches_fg = (x > 0 && erased[idx - 1] == 0)
                        || (x + 1 < w && erased[idx + 1] == 0)
                        || (y > 0 && erased[idx - w] == 0)
                        || (y + 1 < h && erased[idx + w] == 0);
                    if touches_fg {
                        seeds.push(pack_xy(x, y));
                    }
                }
                seeds
            })
            .reduce(Vec::new, |mut a, b| {
                a.extend(b);
                a
            })
    } else {
        let mut seeds = Vec::new();
        for y in 0..h {
            let row = y * w;
            let dist_row = &mut dist[row..row + w];
            for (x, cell) in dist_row.iter_mut().enumerate() {
                let idx = row + x;
                if erased[idx] == 0 {
                    continue;
                }
                *cell = 0;
                let touches_fg = (x > 0 && erased[idx - 1] == 0)
                    || (x + 1 < w && erased[idx + 1] == 0)
                    || (y > 0 && erased[idx - w] == 0)
                    || (y + 1 < h && erased[idx + w] == 0);
                if touches_fg {
                    seeds.push(pack_xy(x, y));
                }
            }
        }
        seeds
    };
    let mut queue = seeds;
    let mut head = 0;
    while head < queue.len() {
        let p = queue[head];
        head += 1;
        let (x, y) = unpack_xy(p);
        let idx = y * w + x;
        let d = dist[idx];
        if d >= max_ring {
            continue;
        }
        let nd = d + 1;
        let mut visit = |ni: usize, nx: usize, ny: usize| {
            if dist[ni] > nd {
                dist[ni] = nd;
                if nd < max_ring {
                    queue.push(pack_xy(nx, ny));
                }
            }
        };
        if x > 0 {
            visit(idx - 1, x - 1, y);
        }
        if x + 1 < w {
            visit(idx + 1, x + 1, y);
        }
        if y > 0 {
            visit(idx - w, x, y - 1);
        }
        if y + 1 < h {
            visit(idx + w, x, y + 1);
        }
    }

    // 2. Copy each row and write alpha / decontaminate semi-transparent edge pixels (rows are
    // independent, and copying in the same pass keeps the row hot in cache).
    let soft_band = (thresh * 1.45).max(thresh + 18.0);
    let row_bytes = w * 4;
    let mut out = vec![0u8; n * 4];
    if parallel {
        out.par_chunks_mut(row_bytes).enumerate().for_each(|(y, row)| {
            let s = y * row_bytes;
            row.copy_from_slice(&src[s..s + row_bytes]);
            let start = y * w;
            apply_mask_row(
                row,
                &erased[start..start + w],
                &dist[start..start + w],
                bg_refs,
                thresh,
                soft_band,
                feather_r,
                decontaminate,
            );
        });
    } else {
        for (y, row) in out.chunks_mut(row_bytes).enumerate() {
            let s = y * row_bytes;
            row.copy_from_slice(&src[s..s + row_bytes]);
            let start = y * w;
            apply_mask_row(
                row,
                &erased[start..start + w],
                &dist[start..start + w],
                bg_refs,
                thresh,
                soft_band,
                feather_r,
                decontaminate,
            );
        }
    }
    out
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
    let local_step = (thresh * 0.35).max(8.0);
    let max_drift = thresh * 1.12;
    let parallel = n >= PARALLEL_MASK_MIN_PIXELS && rayon::current_num_threads() > 1;
    let erased = if palette.len() == 1 {
        // With one background colour every pixel's class and the drift edges are independent of
        // traversal order, so the connected background is filled with classified horizontal spans.
        let spec = FloodSpec::new(palette[0], thresh, max_drift, local_step, 16, true);
        let state = classify_flood(src, (w, h), spec, parallel);
        let mut seeds = Vec::with_capacity(2 * (w + h));
        for x in 0..w {
            seeds.push((x, 0));
            if h > 1 {
                seeds.push((x, h - 1));
            }
        }
        for y in 0..h {
            seeds.push((0, y));
            if w > 1 {
                seeds.push((w - 1, y));
            }
        }
        finish_flood(state, src, (w, h), spec, &seeds, parallel)
    } else {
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
                queue.push_back(pack_xy(x, y));
                return;
            }
            if let Some(pi) = match_palette([src[o], src[o + 1], src[o + 2]]) {
                erased[idx] = 1;
                seed_idx[idx] = pi as u8;
                queue.push_back(pack_xy(x, y));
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

        let thresh_sq = thresh * thresh;
        let max_drift_sq = max_drift * max_drift;
        let local_step_sq = local_step * local_step;
        while let Some(p) = queue.pop_front() {
            let (x, y) = unpack_xy(p);
            let idx = y * w + x;
            let si = seed_idx[idx];
            let seed_rgb = palette[si as usize];
            let mut try_neighbor = |ni: usize, nx: usize, ny: usize| {
                if erased[ni] != 0 {
                    return;
                }
                let no = ni * 4;
                if src[no + 3] <= 16 {
                    erased[ni] = 1;
                    seed_idx[ni] = si;
                    queue.push_back(pack_xy(nx, ny));
                    return;
                }
                let nrgb = [src[no], src[no + 1], src[no + 2]];
                let ok = nrgb == seed_rgb || {
                    let d_seed_sq = color_dist_sq(nrgb, seed_rgb);
                    within_sq(d_seed_sq, thresh, thresh_sq)
                        || (within_sq(d_seed_sq, max_drift, max_drift_sq) && {
                            let o = idx * 4;
                            let cur_rgb = [src[o], src[o + 1], src[o + 2]];
                            within_sq(color_dist_sq(nrgb, cur_rgb), local_step, local_step_sq)
                        })
                };
                if ok {
                    erased[ni] = 1;
                    seed_idx[ni] = si;
                    queue.push_back(pack_xy(nx, ny));
                }
            };
            if x > 0 {
                try_neighbor(idx - 1, x - 1, y);
            }
            if x + 1 < w {
                try_neighbor(idx + 1, x + 1, y);
            }
            if y > 0 {
                try_neighbor(idx - w, x, y - 1);
            }
            if y + 1 < h {
                try_neighbor(idx + w, x, y + 1);
            }
        }
        erased
    };

    let out = apply_cutout_mask(src, (w, h), &erased, &palette, thresh, feather, decontaminate);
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
    let thresh_sq = thresh * thresh;
    let n = w * h;
    let parallel = n >= PARALLEL_MASK_MIN_PIXELS && rayon::current_num_threads() > 1;
    let erased = if contiguous {
        // The connected-region condition only depends on pixel classes and symmetric local colour
        // steps, so reachability is independent of traversal order: fill classified spans.
        let local_step = (thresh * 0.35).max(8.0);
        let max_drift = thresh * 1.10;
        let spec = FloodSpec::new(target, thresh, max_drift, local_step, 8, false);
        let state = classify_flood(src, (w, h), spec, parallel);
        finish_flood(state, src, (w, h), spec, &[(x as usize, y as usize)], parallel)
    } else if parallel {
        let mut erased = vec![0u8; n];
        erased.par_chunks_mut(w).zip(src.par_chunks(w * 4)).for_each(|(erow, srow)| {
            for (x, cell) in erow.iter_mut().enumerate() {
                let o = x * 4;
                if srow[o + 3] > 8 {
                    let rgb = [srow[o], srow[o + 1], srow[o + 2]];
                    if rgb == target || within_dist(rgb, target, thresh, thresh_sq) {
                        *cell = 1;
                    }
                }
            }
        });
        erased
    } else {
        let mut erased = vec![0u8; n];
        for (idx, cell) in erased.iter_mut().enumerate() {
            let o = idx * 4;
            if src[o + 3] > 8 {
                let rgb = [src[o], src[o + 1], src[o + 2]];
                if rgb == target || within_dist(rgb, target, thresh, thresh_sq) {
                    *cell = 1;
                }
            }
        }
        erased
    };

    let out = apply_cutout_mask(src, (w, h), &erased, &[target], thresh, feather, decontaminate);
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

    /// The original per-pixel BFS for a contiguous magic wand, kept as the reference.
    fn reference_wand_erased(data: &[u8], w: usize, h: usize, x: usize, y: usize, tolerance: u8) -> Vec<u8> {
        let start_idx = y * w + x;
        let so = start_idx * 4;
        let target = [data[so], data[so + 1], data[so + 2]];
        let thresh = threshold_for(tolerance);
        let local_step = (thresh * 0.35).max(8.0);
        let max_drift = thresh * 1.10;
        let mut erased = vec![0u8; w * h];
        let mut queue = VecDeque::new();
        erased[start_idx] = 1;
        queue.push_back(start_idx);
        while let Some(idx) = queue.pop_front() {
            let (cx, cy) = (idx % w, idx / w);
            let o = idx * 4;
            let cur_rgb = [data[o], data[o + 1], data[o + 2]];
            let mut visit = |ni: usize| {
                if erased[ni] != 0 {
                    return;
                }
                let no = ni * 4;
                if data[no + 3] <= 8 {
                    return;
                }
                let nrgb = [data[no], data[no + 1], data[no + 2]];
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
        erased
    }

    fn smooth_image(w: usize, h: usize) -> Vec<u8> {
        let mut data = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                let base = 250usize.saturating_sub(x / 8 + y / 10);
                let mut rgb = [base as u8, base.saturating_sub(x % 3) as u8, 255];
                if (w / 3..2 * w / 3).contains(&x) && (h / 4..3 * h / 4).contains(&y) {
                    rgb = [30, 40, 50];
                }
                if w >= 5 && h >= 5 && (w / 2 - 2..w / 2 + 2).contains(&x) && (h / 2 - 2..h / 2 + 2).contains(&y) {
                    rgb = [250, 250, 255];
                }
                let alpha = if (x * 7 + y * 13 + 1) % 53 == 0 { 0 } else { 255 };
                data[o..o + 4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], alpha]);
            }
        }
        data
    }

    #[test]
    fn scanline_contiguous_magic_wand_matches_reference_bfs() {
        for &(w, h) in &[(37usize, 29usize), (1, 40), (40, 1), (1, 1), (65, 33)] {
            let data = smooth_image(w, h);
            for &(x, y) in &[(0usize, 0usize), (w / 2, h / 2), (w - 1, h - 1)] {
                let idx = y * w + x;
                if data[idx * 4 + 3] <= 8 {
                    continue;
                }
                let target = [data[idx * 4], data[idx * 4 + 1], data[idx * 4 + 2]];
                for tolerance in [1u8, 10, 25, 60, 100] {
                    let thresh = threshold_for(tolerance);
                    let local_step = (thresh * 0.35).max(8.0);
                    let max_drift = thresh * 1.10;
                    let spec = FloodSpec::new(target, thresh, max_drift, local_step, 8, false);
                    let state = classify_flood(&data, (w, h), spec, false);
                    let got = finish_flood(state, &data, (w, h), spec, &[(x, y)], false);
                    let want = reference_wand_erased(&data, w, h, x, y, tolerance);
                    assert_eq!(got, want, "{w}x{h} seed ({x},{y}) tol {tolerance}");
                }
            }
        }
    }

    /// The original per-pixel BFS for border removal with a single palette colour.
    fn reference_border_erased(
        data: &[u8],
        w: usize,
        h: usize,
        seed_rgb: [u8; 3],
        thresh: f32,
        max_drift: f32,
        local_step: f32,
    ) -> Vec<u8> {
        let mut erased = vec![0u8; w * h];
        let mut queue = VecDeque::new();
        let mut try_seed = |x: usize, y: usize| {
            let idx = y * w + x;
            if erased[idx] != 0 {
                return;
            }
            let o = idx * 4;
            if data[o + 3] <= 16 {
                erased[idx] = 1;
                queue.push_back(idx);
                return;
            }
            if color_dist([data[o], data[o + 1], data[o + 2]], seed_rgb) <= thresh {
                erased[idx] = 1;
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
        while let Some(idx) = queue.pop_front() {
            let (cx, cy) = (idx % w, idx / w);
            let o = idx * 4;
            let cur_rgb = [data[o], data[o + 1], data[o + 2]];
            let mut visit = |ni: usize| {
                if erased[ni] != 0 {
                    return;
                }
                let no = ni * 4;
                if data[no + 3] <= 16 {
                    erased[ni] = 1;
                    queue.push_back(ni);
                    return;
                }
                let nrgb = [data[no], data[no + 1], data[no + 2]];
                let d_seed = color_dist(nrgb, seed_rgb);
                if d_seed <= thresh || (d_seed <= max_drift && color_dist(nrgb, cur_rgb) <= local_step) {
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
        erased
    }

    #[test]
    fn scanline_border_flood_matches_reference_bfs_for_single_palette() {
        for &(w, h) in &[(41usize, 33usize), (1, 20), (20, 1), (1, 1), (65, 37)] {
            let mut data = smooth_image(w, h);
            // Make the perimeter white so a single-palette background exists.
            for x in 0..w {
                for y in [0, h - 1] {
                    let o = (y * w + x) * 4;
                    data[o..o + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
            for y in 0..h {
                for x in [0, w - 1] {
                    let o = (y * w + x) * 4;
                    data[o..o + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
            let thresh = threshold_for(25);
            let local_step = (thresh * 0.35).max(8.0);
            let max_drift = thresh * 1.12;
            let spec = FloodSpec::new([255, 255, 255], thresh, max_drift, local_step, 16, true);
            let state = classify_flood(&data, (w, h), spec, false);
            let mut seeds = Vec::new();
            for x in 0..w {
                seeds.push((x, 0));
                if h > 1 {
                    seeds.push((x, h - 1));
                }
            }
            for y in 0..h {
                seeds.push((0, y));
                if w > 1 {
                    seeds.push((w - 1, y));
                }
            }
            let got = finish_flood(state, &data, (w, h), spec, &seeds, false);
            let want = reference_border_erased(&data, w, h, [255, 255, 255], thresh, max_drift, local_step);
            assert_eq!(got, want, "{w}x{h}");
        }
    }

    #[test]
    fn magic_wand_edge_cases_and_single_pixel_islands() {
        // 1x1000 line: dark divider at x = 500 splits two white halves.
        let mut data = vec![255u8; 1000 * 4];
        data[500 * 4..500 * 4 + 4].copy_from_slice(&[30, 30, 60, 255]);
        let line = ImageBuf::new(1000, 1, PixelFormat::Rgba8, data.clone()).unwrap();
        let contig = magic_wand_erase(&line, 0, 0, 20, true, 0, false).unwrap();
        for x in 0..1000usize {
            let a = contig.data()[x * 4 + 3];
            if x < 500 {
                assert_eq!(a, 0);
            } else if x == 500 {
                assert_eq!(a, 255);
            } else {
                assert_eq!(a, 255, "contiguous does not cross the divider");
            }
        }
        let global = magic_wand_erase(&line, 0, 0, 20, false, 0, false).unwrap();
        for x in 0..1000usize {
            let a = global.data()[x * 4 + 3];
            let want = if x == 500 { 255 } else { 0 };
            assert_eq!(a, want, "global erases isolated matching pixels at x={x}");
        }

        // 1x1: matching opaque pixel erases; transparent start is returned unchanged.
        let one = ImageBuf::new(1, 1, PixelFormat::Rgba8, vec![10, 20, 30, 255]).unwrap();
        for contiguous in [true, false] {
            let out = magic_wand_erase(&one, 0, 0, 25, contiguous, 0, false).unwrap();
            assert_eq!(out.data()[3], 0);
        }
        let clear = ImageBuf::new(1, 1, PixelFormat::Rgba8, vec![10, 20, 30, 0]).unwrap();
        let out = magic_wand_erase(&clear, 0, 0, 25, true, 0, false).unwrap();
        assert_eq!(out.data(), clear.data());

        // All-transparent image: start has alpha <= 8 so nothing changes.
        let all_clear = vec![0u8; 7 * 5 * 4];
        let clear_img = ImageBuf::new(7, 5, PixelFormat::Rgba8, all_clear.clone()).unwrap();
        let out = magic_wand_erase(&clear_img, 3, 2, 25, false, 10, true).unwrap();
        assert_eq!(out.data(), all_clear.as_slice());

        // Out-of-bounds click returns the image unchanged.
        let out = magic_wand_erase(&one, 5, 5, 25, true, 0, false).unwrap();
        assert_eq!(out.data(), one.data());

        // Uniform opaque image: both modes erase everything.
        let flat = ImageBuf::new(7, 5, PixelFormat::Rgba8, [200, 100, 50, 255].repeat(7 * 5)).unwrap();
        for contiguous in [true, false] {
            let out = magic_wand_erase(&flat, 0, 0, 25, contiguous, 0, false).unwrap();
            assert!(out.data().as_chunks::<4>().0.iter().all(|p| p[3] == 0));
        }
    }

    #[test]
    fn remove_bg_border_edge_cases() {
        // All-transparent: no perimeter palette, unchanged.
        let clear = vec![0u8; 6 * 4 * 4];
        let img = ImageBuf::new(6, 4, PixelFormat::Rgba8, clear.clone()).unwrap();
        assert_eq!(remove_bg_border(&img, 25, 3, true).unwrap().data(), clear.as_slice());

        // 1x1 opaque: dominant perimeter colour matches the only pixel, so it erases.
        let one = ImageBuf::new(1, 1, PixelFormat::Rgba8, vec![12, 34, 56, 255]).unwrap();
        let out = remove_bg_border(&one, 25, 0, false).unwrap();
        assert_eq!(out.data()[3], 0);

        // Uniform opaque image: whole image is background.
        let flat = ImageBuf::new(9, 5, PixelFormat::Rgba8, [220, 220, 220, 255].repeat(9 * 5)).unwrap();
        let out = remove_bg_border(&flat, 25, 10, true).unwrap();
        assert!(out.data().as_chunks::<4>().0.iter().all(|p| p[3] == 0));
    }

    #[test]
    fn apply_cutout_mask_parallel_matches_sequential_rows() {
        let (w, h) = (256usize, 257usize);
        let n = w * h;
        let mut src = vec![0u8; n * 4];
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                src[o] = ((x * 5 + y * 3) & 0xff) as u8;
                src[o + 1] = ((x * 7 + y * 11) & 0xff) as u8;
                src[o + 2] = ((x + y * 13) & 0xff) as u8;
                src[o + 3] = if x < 160 { 0 } else { 255 };
            }
        }
        let mut erased = vec![0u8; n];
        for y in 0..h {
            for x in 0..w {
                if x < 64 || (x + y) % 17 == 0 {
                    erased[y * w + x] = 1;
                }
            }
        }
        let bg_refs = [[255, 255, 255], [240, 250, 245]];
        let thresh = threshold_for(25);
        let feather = 5u8;
        let decontaminate = true;
        let got = apply_cutout_mask(&src, (w, h), &erased, &bg_refs, thresh, feather, decontaminate);

        // Reference: sequential distance BFS + row-by-row mask application.
        let feather_r = feather.min(10) as u16;
        let max_ring = feather_r + 1;
        let mut dist = vec![u16::MAX; n];
        let mut queue = VecDeque::new();
        for y in 0..h {
            for x in 0..w {
                let idx = y * w + x;
                if erased[idx] == 0 {
                    continue;
                }
                dist[idx] = 0;
                let touches = (x > 0 && erased[idx - 1] == 0)
                    || (x + 1 < w && erased[idx + 1] == 0)
                    || (y > 0 && erased[idx - w] == 0)
                    || (y + 1 < h && erased[idx + w] == 0);
                if touches {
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
        let soft_band = (thresh * 1.45).max(thresh + 18.0);
        let mut want = vec![0u8; n * 4];
        for y in 0..h {
            let s = y * w * 4;
            want[s..s + w * 4].copy_from_slice(&src[s..s + w * 4]);
            apply_mask_row(
                &mut want[s..s + w * 4],
                &erased[y * w..(y + 1) * w],
                &dist[y * w..(y + 1) * w],
                &bg_refs,
                thresh,
                soft_band,
                feather_r,
                decontaminate,
            );
        }
        assert_eq!(got, want);
    }

    #[test]
    fn squared_threshold_comparison_matches_sqrt_around_the_boundary() {
        for thresh in [threshold_for(1), threshold_for(10), threshold_for(25), threshold_for(100), 8.0, 14.88] {
            let thresh_sq = thresh * thresh;
            for k in [-2000i32, -1000, -100, -10, -5, -1, 0, 1, 5, 10, 100, 1000, 2000] {
                let d_sq = thresh_sq * (1.0 + k as f32 * 1e-6);
                assert_eq!(within_sq(d_sq, thresh, thresh_sq), d_sq.sqrt() <= thresh, "thresh {thresh} k {k}");
            }
            // Values exactly at and around the squared threshold by ulps.
            let mut x = thresh_sq;
            for _ in 0..4 {
                x = f32::from_bits(x.to_bits() + 1);
                assert_eq!(within_sq(x, thresh, thresh_sq), x.sqrt() <= thresh);
            }
            let mut x = thresh_sq;
            for _ in 0..4 {
                x = f32::from_bits(x.to_bits() - 1);
                assert_eq!(within_sq(x, thresh, thresh_sq), x.sqrt() <= thresh);
            }
        }
    }
}

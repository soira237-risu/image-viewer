//! Pure-Rust image filters and pixel transforms: Gaussian blur, unsharp mask sharpening,
//! arbitrary-angle rotation (straighten), transparent margin trimming, and auto-enhance.

use iv_core::{ImageBuf, PixelFormat, Result};
use rayon::prelude::*;

use crate::op::{Adjust, Rect};

/// Converts any [`ImageBuf`] pixel format to `Rgba8`, returning a cheap clone if already `Rgba8`.
pub fn to_rgba8(img: &ImageBuf) -> Result<ImageBuf> {
    match img.format() {
        PixelFormat::Rgba8 => Ok(img.clone()),
        PixelFormat::Rgba16 => {
            let src: &[u16] = bytemuck::cast_slice(img.data());
            let mut out = vec![0u8; src.len()];
            out.par_chunks_mut(16 * 1024).zip(src.par_chunks(16 * 1024)).for_each(|(o, s)| {
                for (o, &s) in o.iter_mut().zip(s) {
                    *o = ((u32::from(s) * 255 + 32768) / 65535) as u8;
                }
            });
            ImageBuf::new(img.width(), img.height(), PixelFormat::Rgba8, out)
        }
        PixelFormat::RgbaF32 => {
            let src: &[f32] = bytemuck::cast_slice(img.data());
            let mut out = vec![0u8; src.len()];
            out.par_chunks_mut(16 * 1024).zip(src.par_chunks(16 * 1024)).for_each(|(o, s)| {
                for (o, &s) in o.iter_mut().zip(s) {
                    *o = (s.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            });
            ImageBuf::new(img.width(), img.height(), PixelFormat::Rgba8, out)
        }
    }
}

/// How far (in pixels) a blur of `sigma` reads around each pixel: its kernel's half-width.
pub(crate) fn blur_reach(sigma: f32) -> usize {
    (sigma.clamp(0.25, 30.0) * 3.0).ceil() as usize
}

/// Builds a normalized 1D Gaussian kernel for `sigma` (half-width [`blur_reach`]).
fn gaussian_kernel(sigma: f32) -> Vec<f32> {
    let sigma = sigma.clamp(0.25, 30.0);
    let r = blur_reach(sigma) as i32;
    let inv2s2 = 1.0 / (2.0 * sigma * sigma);
    let mut k = Vec::with_capacity((2 * r + 1) as usize);
    let mut sum = 0.0f32;
    for i in -r..=r {
        let w = (-(i * i) as f32 * inv2s2).exp();
        k.push(w);
        sum += w;
    }
    for w in &mut k {
        *w /= sum;
    }
    k
}

/// One blurred pixel back to `Rgba8`: premultiplied colour (0..255) and alpha (0..1).
#[inline]
fn unpremultiply([pr, pg, pb, pa]: [f32; 4]) -> [u8; 4] {
    if pa > 1e-4 {
        let inv = 1.0 / pa;
        [
            (pr * inv).clamp(0.0, 255.0).round() as u8,
            (pg * inv).clamp(0.0, 255.0).round() as u8,
            (pb * inv).clamp(0.0, 255.0).round() as u8,
            (pa * 255.0).clamp(0.0, 255.0).round() as u8,
        ]
    } else {
        [0; 4]
    }
}

/// Column tile width for the ring-buffered blur: fewer threads use wider tiles (less horizontal
/// overlap, still plenty of tasks), while many threads use narrower tiles so every core has work.
fn blur_tile_width(threads: usize) -> usize {
    if threads <= 2 { 128 } else { 64 }
}

/// Blurs one column tile `x0..x0+tw` across every row, writing directly into the output buffer.
/// When `sharpen_amount` is `Some`, the unsharp mask is fused into the final unpremultiply step
/// so the blurred image never needs its own buffer.
///
/// The horizontal pass is computed once per source row into a rolling ring of `kernel.len()`
/// (rounded up to a power of two) premultiplied rows, and the vertical pass reads only that ring,
/// so the full-image f32 temporary never reaches DRAM. Every pixel still accumulates its taps in
/// ascending kernel order, so the bytes match the unblocked reference exactly.
#[allow(clippy::too_many_arguments)]
fn blur_column_tile(
    src: &[u8],
    out_ptr: *mut u8,
    w: usize,
    h: usize,
    kernel: &[f32],
    r: usize,
    x0: usize,
    tw: usize,
    sharpen_amount: Option<f32>,
) {
    let k = kernel.len();
    let cap = k.next_power_of_two();
    let mask = cap - 1;
    let tlen = tw * 4;
    let slen = tw + 2 * r;
    let mut strip = vec![0.0f32; slen * 4];
    let mut ring = vec![0.0f32; cap * tlen];
    let mut acc = vec![0.0f32; tlen];
    let mut next_row = 0usize;
    for y in 0..h {
        let last = (y + r).min(h - 1);
        while next_row <= last {
            let src_row = &src[next_row * w * 4..(next_row + 1) * w * 4];
            for (i, px) in strip.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let s = &src_row[(x0 + i).saturating_sub(r).min(w - 1) * 4..][..4];
                let a = s[3] as f32 / 255.0;
                *px = [s[0] as f32 * a, s[1] as f32 * a, s[2] as f32 * a, a];
            }
            let slot = (next_row & mask) * tlen;
            let dst = &mut ring[slot..slot + tlen];
            dst.fill(0.0);
            for (ki, &kw) in kernel.iter().enumerate() {
                for (o, &tap) in dst.iter_mut().zip(&strip[ki * 4..(ki + tw) * 4]) {
                    *o += tap * kw;
                }
            }
            next_row += 1;
        }
        acc.fill(0.0);
        let interior = y >= r && y + r < h;
        for (ki, &kw) in kernel.iter().enumerate() {
            let sy = if interior { y + ki - r } else { (y + ki).saturating_sub(r).min(h - 1) };
            let slot = (sy & mask) * tlen;
            for (a, &tap) in acc.iter_mut().zip(&ring[slot..slot + tlen]) {
                *a += tap * kw;
            }
        }
        // SAFETY: each tile writes only columns `x0..x0+tw` of every row, so tiles write disjoint
        // regions of the output buffer, which stays alive until the parallel pass finishes.
        let out_row = unsafe { std::slice::from_raw_parts_mut(out_ptr.add(y * w * 4 + x0 * 4), tlen) };
        if let Some(amount) = sharpen_amount {
            let srow = &src[y * w * 4 + x0 * 4..y * w * 4 + x0 * 4 + tlen];
            for (lx, p) in acc.as_chunks::<4>().0.iter().enumerate() {
                let b = unpremultiply(*p);
                let s = &srow[lx * 4..lx * 4 + 4];
                let o = lx * 4;
                for c in 0..3 {
                    let v = s[c] as f32 + amount * (s[c] as f32 - b[c] as f32);
                    out_row[o + c] = v.clamp(0.0, 255.0).round() as u8;
                }
                out_row[o + 3] = s[3];
            }
        } else {
            for (o, p) in out_row.as_chunks_mut::<4>().0.iter_mut().zip(acc.as_chunks::<4>().0) {
                *o = unpremultiply(*p);
            }
        }
    }
}

/// Below this many pixels (or on one-thread pools) the blur runs its tiles sequentially.
const PARALLEL_BLUR_MIN_PIXELS: usize = 32 * 1024;

/// Row-at-a-time two-pass blur used on one-thread pools for small kernels, where the rolling
/// ring's per-tile overhead outweighs its cache savings.
fn blur_rowwise(src: &[u8], w: usize, h: usize, kernel: &[f32], r: usize) -> Vec<u8> {
    let mut tmp = vec![0.0f32; w * h * 4];
    for y in 0..h {
        let src_row = &src[y * w * 4..(y + 1) * w * 4];
        let mut strip = vec![0.0f32; (w + 2 * r) * 4];
        for (i, px) in strip.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let s = &src_row[i.saturating_sub(r).min(w - 1) * 4..][..4];
            let a = s[3] as f32 / 255.0;
            *px = [s[0] as f32 * a, s[1] as f32 * a, s[2] as f32 * a, a];
        }
        let out_row = &mut tmp[y * w * 4..(y + 1) * w * 4];
        for (ki, &kw) in kernel.iter().enumerate() {
            for (o, &tap) in out_row.iter_mut().zip(&strip[ki * 4..(ki + w) * 4]) {
                *o += tap * kw;
            }
        }
    }
    let mut out = vec![0u8; w * h * 4];
    let mut acc = vec![0.0f32; w * 4];
    for y in 0..h {
        acc.fill(0.0);
        for (ki, &kw) in kernel.iter().enumerate() {
            let sy = (y + ki).saturating_sub(r).min(h - 1);
            for (a, &tap) in acc.iter_mut().zip(&tmp[sy * w * 4..(sy + 1) * w * 4]) {
                *a += tap * kw;
            }
        }
        let out_row = &mut out[y * w * 4..(y + 1) * w * 4];
        for (o, p) in out_row.as_chunks_mut::<4>().0.iter_mut().zip(acc.as_chunks::<4>().0) {
            *o = unpremultiply(*p);
        }
    }
    out
}

/// Alpha-premultiplied separable Gaussian blur on `Rgba8` bytes (`w × h`), optionally fused with
/// the unsharp-mask pass at the final unpremultiply step.
///
/// Both passes add whole rows, one kernel tap at a time, which the compiler turns into vector
/// code: each pixel still gets its taps in kernel order, so the result is the plain per-pixel
/// sum, edges repeated. The work is cache-blocked by column tiles with a rolling horizontal row
/// ring, without changing that tap order, so the bytes are identical to the unblocked reference.
fn blur_rgba8_apply(src: &[u8], w: usize, h: usize, radius: f32, sharpen_amount: Option<f32>) -> Vec<u8> {
    if radius < 0.25 || w == 0 || h == 0 {
        return src.to_vec();
    }
    let kernel = gaussian_kernel(radius);
    let r = kernel.len() / 2;
    let threads = rayon::current_num_threads();
    if threads == 1 && kernel.len() <= 64 {
        let blurred = blur_rowwise(src, w, h, &kernel, r);
        if let Some(amount) = sharpen_amount {
            let mut out = vec![0u8; src.len()];
            for i in 0..w * h {
                let o = i * 4;
                for c in 0..3 {
                    let s = src[o + c] as f32;
                    let v = s + amount * (s - blurred[o + c] as f32);
                    out[o + c] = v.clamp(0.0, 255.0).round() as u8;
                }
                out[o + 3] = src[o + 3];
            }
            return out;
        }
        return blurred;
    }
    let tile = blur_tile_width(threads);
    let parallel = w * h >= PARALLEL_BLUR_MIN_PIXELS && threads > 1;
    let mut out = vec![0u8; w * h * 4];
    let out_addr = out.as_mut_ptr() as usize;
    let run_tile = |x0: usize| {
        let tw = (w - x0).min(tile);
        blur_column_tile(src, out_addr as *mut u8, w, h, &kernel, r, x0, tw, sharpen_amount);
    };
    if parallel {
        (0..w).step_by(tile).collect::<Vec<_>>().par_iter().for_each(|&x0| run_tile(x0));
    } else {
        let mut x0 = 0;
        while x0 < w {
            run_tile(x0);
            x0 += tile;
        }
    }
    out
}

/// Alpha-premultiplied separable Gaussian blur on `Rgba8` bytes (`w × h`).
pub(crate) fn blur_rgba8_slice(src: &[u8], w: usize, h: usize, radius: f32) -> Vec<u8> {
    blur_rgba8_apply(src, w, h, radius, None)
}

/// Separable alpha-aware Gaussian blur (`radius` in pixels, clamped to `0..=25`).
pub fn gaussian_blur(img: &ImageBuf, radius: f32) -> Result<ImageBuf> {
    let radius = radius.clamp(0.0, 25.0);
    if radius < 0.25 {
        return Ok(img.clone());
    }
    let rgba = to_rgba8(img)?;
    let out = blur_rgba8_slice(rgba.data(), rgba.width() as usize, rgba.height() as usize, radius);
    ImageBuf::new(rgba.width(), rgba.height(), PixelFormat::Rgba8, out)
}

/// Unsharp mask sharpening (`amount` in `0.0..=2.0`, preserving alpha).
pub fn sharpen(img: &ImageBuf, amount: f32) -> Result<ImageBuf> {
    let amount = amount.clamp(0.0, 2.0);
    if amount <= 0.005 {
        return Ok(img.clone());
    }
    let rgba = to_rgba8(img)?;
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    let out = blur_rgba8_apply(rgba.data(), w, h, 1.2, Some(amount));
    ImageBuf::new(rgba.width(), rgba.height(), PixelFormat::Rgba8, out)
}

/// Largest inscribed axis-aligned rectangle `(w, h)` inside a `(sw, sh)` image rotated by `rad`.
pub fn inscribed_rotated_size(sw: f64, sh: f64, rad: f64) -> (u32, u32) {
    let a = rad.abs();
    let (sin_a, cos_a) = (a.sin(), a.cos());
    if sin_a < 1e-6 {
        return (sw.round().max(1.0) as u32, sh.round().max(1.0) as u32);
    }
    let w_is_longer = sw >= sh;
    let (side_long, side_short) = if w_is_longer { (sw, sh) } else { (sh, sw) };
    let (wr, hr) = if side_short <= 2.0 * sin_a * cos_a * side_long || (sin_a - cos_a).abs() < 1e-6 {
        let x = 0.5 * side_short;
        if w_is_longer { (x / sin_a, x / cos_a) } else { (x / cos_a, x / sin_a) }
    } else {
        let cos_2a = cos_a * cos_a - sin_a * sin_a;
        ((sw * cos_a - sh * sin_a) / cos_2a, (sh * cos_a - sw * sin_a) / cos_2a)
    };
    ((wr.floor().max(1.0) as u32).min(sw as u32), (hr.floor().max(1.0) as u32).min(sh as u32))
}

/// Writes a premultiplied bilinear sample back to straight RGBA bytes.
#[inline]
fn write_premultiplied(dst: &mut [u8; 4], pr: f32, pg: f32, pb: f32, pa: f32) {
    if pa > 1e-4 {
        let inv = 1.0 / pa;
        *dst = [
            (pr * inv).clamp(0.0, 255.0).round() as u8,
            (pg * inv).clamp(0.0, 255.0).round() as u8,
            (pb * inv).clamp(0.0, 255.0).round() as u8,
            (pa * 255.0).clamp(0.0, 255.0).round() as u8,
        ];
    }
}

/// Rotates `img` clockwise by `degrees` using premultiplied bilinear sampling.
/// When `auto_crop` is true, crops to the largest inscribed rectangle (no transparent wedges);
/// otherwise expands the canvas to fit all four rotated corners on a transparent background.
pub fn rotate_free(img: &ImageBuf, degrees: f32, auto_crop: bool) -> Result<ImageBuf> {
    let deg = degrees.rem_euclid(360.0);
    if deg < 1e-3 || (360.0 - deg) < 1e-3 {
        return Ok(img.clone());
    }
    let rgba = to_rgba8(img)?;
    let (sw, sh) = (rgba.width() as usize, rgba.height() as usize);
    let rad = (degrees as f64).to_radians();
    let (sin_a, cos_a) = (rad.sin(), rad.cos());
    let (ow, oh) = if auto_crop {
        let (w, h) = inscribed_rotated_size(sw as f64, sh as f64, rad);
        (w as usize, h as usize)
    } else {
        let w = (sw as f64 * cos_a.abs() + sh as f64 * sin_a.abs()).ceil().max(1.0) as usize;
        let h = (sw as f64 * sin_a.abs() + sh as f64 * cos_a.abs()).ceil().max(1.0) as usize;
        (w, h)
    };
    let (cx_src, cy_src) = ((sw as f64 - 1.0) * 0.5, (sh as f64 - 1.0) * 0.5);
    let (cx_dst, cy_dst) = ((ow as f64 - 1.0) * 0.5, (oh as f64 - 1.0) * 0.5);
    let src = rgba.data();
    let max_x = sw as f64 - 0.5;
    let max_y = sh as f64 - 0.5;
    // Exact values of `a / 255.0` for every byte, so the sampling path never divides.
    let alpha_f: [f32; 256] = std::array::from_fn(|i| i as f32 / 255.0);
    let (step_sx, step_sy) = (cos_a, -sin_a);
    let all_opaque = src.as_chunks::<4>().0.par_chunks(64 * 1024).all(|c| c.iter().all(|p| p[3] == 255));
    let generic_pixel = |csx: f64, csy: f64| -> [u8; 4] {
        // Inverse rotation (clockwise screen rotation maps dst -> src via -rad)
        if csx < -0.5 || csy < -0.5 || csx > max_x || csy > max_y {
            return [0; 4];
        }
        // split in f64: an f32 coordinate has too few fraction bits on a very wide image
        let x0 = csx.floor() as isize;
        let y0 = csy.floor() as isize;
        let fx = (csx - x0 as f64) as f32;
        let fy = (csy - y0 as f64) as f32;
        let (ifx, ify) = (1.0 - fx, 1.0 - fy);
        let w00 = ifx * ify;
        let w10 = fx * ify;
        let w01 = ifx * fy;
        let w11 = fx * fy;
        let mut out = [0u8; 4];
        if x0 >= 0 && y0 >= 0 && x0 + 1 < sw as isize && y0 + 1 < sh as isize {
            let off00 = (y0 as usize * sw + x0 as usize) * 4;
            let off10 = off00 + 4;
            let off01 = off00 + sw * 4;
            let off11 = off01 + 4;
            let (a00, a10, a01, a11) = (src[off00 + 3], src[off10 + 3], src[off01 + 3], src[off11 + 3]);
            if (a00 & a10 & a01 & a11) == 255 {
                // Opaque neighbourhood: bilinear RGB directly, with no premultiply or divide.
                let r = src[off00] as f32 * w00
                    + src[off10] as f32 * w10
                    + src[off01] as f32 * w01
                    + src[off11] as f32 * w11;
                let g = src[off00 + 1] as f32 * w00
                    + src[off10 + 1] as f32 * w10
                    + src[off01 + 1] as f32 * w01
                    + src[off11 + 1] as f32 * w11;
                let b = src[off00 + 2] as f32 * w00
                    + src[off10 + 2] as f32 * w10
                    + src[off01 + 2] as f32 * w01
                    + src[off11 + 2] as f32 * w11;
                return [
                    r.clamp(0.0, 255.0).round() as u8,
                    g.clamp(0.0, 255.0).round() as u8,
                    b.clamp(0.0, 255.0).round() as u8,
                    255,
                ];
            }
            let (pa00, pa10, pa01, pa11) =
                (alpha_f[a00 as usize], alpha_f[a10 as usize], alpha_f[a01 as usize], alpha_f[a11 as usize]);
            let pr = src[off00] as f32 * pa00 * w00
                + src[off10] as f32 * pa10 * w10
                + src[off01] as f32 * pa01 * w01
                + src[off11] as f32 * pa11 * w11;
            let pg = src[off00 + 1] as f32 * pa00 * w00
                + src[off10 + 1] as f32 * pa10 * w10
                + src[off01 + 1] as f32 * pa01 * w01
                + src[off11 + 1] as f32 * pa11 * w11;
            let pb = src[off00 + 2] as f32 * pa00 * w00
                + src[off10 + 2] as f32 * pa10 * w10
                + src[off01 + 2] as f32 * pa01 * w01
                + src[off11 + 2] as f32 * pa11 * w11;
            let pa = pa00 * w00 + pa10 * w10 + pa01 * w01 + pa11 * w11;
            write_premultiplied(&mut out, pr, pg, pb, pa);
            return out;
        }
        let sample = |ix: isize, iy: isize| -> [f32; 4] {
            if ix < 0 || iy < 0 || ix >= sw as isize || iy >= sh as isize {
                return [0.0; 4];
            }
            let off = (iy as usize * sw + ix as usize) * 4;
            let a = alpha_f[src[off + 3] as usize];
            [src[off] as f32 * a, src[off + 1] as f32 * a, src[off + 2] as f32 * a, a]
        };
        let p00 = sample(x0, y0);
        let p10 = sample(x0 + 1, y0);
        let p01 = sample(x0, y0 + 1);
        let p11 = sample(x0 + 1, y0 + 1);
        let pr = p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11;
        let pg = p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11;
        let pb = p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11;
        let pa = p00[3] * w00 + p10[3] * w10 + p01[3] * w01 + p11[3] * w11;
        write_premultiplied(&mut out, pr, pg, pb, pa);
        out
    };
    let mut out = vec![0u8; ow * oh * 4];
    out.par_chunks_mut(ow * 4).enumerate().for_each(|(y, row)| {
        let dy = y as f64 - cy_dst;
        let sx0 = -cx_dst * cos_a + dy * sin_a + cx_src;
        let sy0 = cx_dst * sin_a + dy * cos_a + cy_src;
        let row_px = row.as_chunks_mut::<4>().0;
        if !all_opaque {
            let mut sx = sx0;
            let mut sy = sy0;
            for dst in row_px.iter_mut() {
                let csx = sx;
                let csy = sy;
                sx += step_sx;
                sy += step_sy;
                *dst = generic_pixel(csx, csy);
            }
            return;
        }
        // Interior source columns of every row: solve 0 < sx < sw-1 and 0 < sy < sh-1 for x.
        // A tiny margin keeps the accumulated coordinates well inside the 2x2 bounds.
        let eps = 0.01;
        let (mut lo, mut hi) = (0.0f64, ow as f64);
        for (p, d, b) in [(sx0, cos_a, sw as f64 - 1.0), (sy0, -sin_a, sh as f64 - 1.0)] {
            let (low_b, high_b) = (eps, b - eps);
            if d.abs() < 1e-14 {
                if !(p >= low_b && p < high_b) {
                    lo = 1.0;
                    hi = 0.0;
                }
            } else {
                let xa = (low_b - p) / d;
                let xb = (high_b - p) / d;
                let (mn, mx) = if d > 0.0 { (xa, xb) } else { (xb, xa) };
                lo = lo.max(mn);
                hi = hi.min(mx);
            }
        }
        let start = lo.ceil().clamp(0.0, ow as f64) as usize;
        let end = (hi.ceil().clamp(0.0, ow as f64) as usize).max(start);
        let mut sx = sx0;
        let mut sy = sy0;
        for dst in row_px[..start].iter_mut() {
            let csx = sx;
            let csy = sy;
            sx += step_sx;
            sy += step_sy;
            *dst = generic_pixel(csx, csy);
        }
        let mut sx = sx0 + start as f64 * cos_a;
        let mut sy = sy0 - start as f64 * sin_a;
        for dst in row_px[start..end].iter_mut() {
            let csx = sx;
            let csy = sy;
            sx += step_sx;
            sy += step_sy;
            // positive here, so truncating is the floor
            let (x0, y0) = (csx as usize, csy as usize);
            let fx = (csx - x0 as f64) as f32;
            let fy = (csy - y0 as f64) as f32;
            let (ifx, ify) = (1.0 - fx, 1.0 - fy);
            let (w00, w10, w01, w11) = (ifx * ify, fx * ify, ifx * fy, fx * fy);
            let off00 = (y0 * sw + x0) * 4;
            let off10 = off00 + 4;
            let off01 = off00 + sw * 4;
            let off11 = off01 + 4;
            let r =
                src[off00] as f32 * w00 + src[off10] as f32 * w10 + src[off01] as f32 * w01 + src[off11] as f32 * w11;
            let g = src[off00 + 1] as f32 * w00
                + src[off10 + 1] as f32 * w10
                + src[off01 + 1] as f32 * w01
                + src[off11 + 1] as f32 * w11;
            let b = src[off00 + 2] as f32 * w00
                + src[off10 + 2] as f32 * w10
                + src[off01 + 2] as f32 * w01
                + src[off11 + 2] as f32 * w11;
            *dst = [
                r.clamp(0.0, 255.0).round() as u8,
                g.clamp(0.0, 255.0).round() as u8,
                b.clamp(0.0, 255.0).round() as u8,
                255,
            ];
        }
        let mut sx = sx0 + end as f64 * cos_a;
        let mut sy = sy0 - end as f64 * sin_a;
        for dst in row_px[end..].iter_mut() {
            let csx = sx;
            let csy = sy;
            sx += step_sx;
            sy += step_sy;
            *dst = generic_pixel(csx, csy);
        }
    });
    ImageBuf::new(ow as u32, oh as u32, PixelFormat::Rgba8, out)
}

/// The rectangle that holds every pixel with `alpha > threshold`, when trimming to it would
/// make the image smaller: `None` for an image that is already tight, or that has no such
/// pixel at all (nothing would be left).
pub fn trim_alpha_rect(img: &ImageBuf, threshold: u8) -> Result<Option<Rect>> {
    let rgba = to_rgba8(img)?;
    trim_alpha_rect_rgba(&rgba, threshold)
}

/// [`trim_alpha_rect`] on an image already converted to `Rgba8`, so callers that also need the
/// converted pixels do not convert a 16-bit or float image a second time.
pub(crate) fn trim_alpha_rect_rgba(rgba: &ImageBuf, threshold: u8) -> Result<Option<Rect>> {
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    let data = rgba.data();
    // per row: the first and last column kept
    let rows: Vec<Option<(usize, usize)>> = data
        .par_chunks(w.max(1) * 4)
        .map(|row| {
            let px = row.as_chunks::<4>().0;
            let first = px.iter().position(|p| p[3] > threshold)?;
            let last = px.iter().rposition(|p| p[3] > threshold)?;
            Some((first, last))
        })
        .collect();
    let (Some(min_y), Some(max_y)) = (rows.iter().position(Option::is_some), rows.iter().rposition(Option::is_some))
    else {
        return Ok(None);
    };
    let kept = rows.iter().flatten();
    let (min_x, max_x) = kept.fold((w, 0), |(lo, hi), &(first, last)| (lo.min(first), hi.max(last)));
    if min_x == 0 && min_y == 0 && max_x + 1 == w && max_y + 1 == h {
        return Ok(None);
    }
    Ok(Some(Rect {
        x: min_x as u32,
        y: min_y as u32,
        width: (max_x - min_x + 1) as u32,
        height: (max_y - min_y + 1) as u32,
    }))
}

/// Trims transparent borders where `alpha <= threshold`. Returns the image unchanged if already
/// tight or if no pixels exceed `threshold`.
pub fn trim_alpha(img: &ImageBuf, threshold: u8) -> Result<ImageBuf> {
    let rgba = to_rgba8(img)?;
    let Some(r) = trim_alpha_rect_rgba(&rgba, threshold)? else {
        return Ok(img.clone());
    };
    let (w, data) = (rgba.width() as usize, rgba.data());
    let (nw, nh) = (r.width as usize, r.height as usize);
    let mut out = Vec::with_capacity(nw * nh * 4);
    for y in r.y as usize..r.y as usize + nh {
        let start = (y * w + r.x as usize) * 4;
        out.extend_from_slice(&data[start..start + nw * 4]);
    }
    ImageBuf::new(r.width, r.height, PixelFormat::Rgba8, out)
}

/// Computes a tasteful automatic tone adjustment (brightness, contrast, saturation, temperature)
/// from a fast subsampled histogram of opaque pixels.
pub fn auto_enhance(img: &ImageBuf) -> Adjust {
    let Ok(rgba) = to_rgba8(img) else {
        return Adjust::default();
    };
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    let data = rgba.data();
    let total = w * h;
    if total == 0 {
        return Adjust::default();
    }
    let step = (total / 16_384).max(1);
    let mut hist = [0u32; 256];
    let (mut sum_r, mut sum_b, mut sum_sat, mut count) = (0.0f64, 0.0f64, 0.0f64, 0u64);
    let mut i = 0usize;
    while i < total {
        let off = i * 4;
        if data[off + 3] > 32 {
            let (r, g, b) = (data[off] as f64, data[off + 1] as f64, data[off + 2] as f64);
            let luma = (0.2126 * r + 0.7152 * g + 0.0722 * b).round().clamp(0.0, 255.0) as usize;
            hist[luma] += 1;
            sum_r += r;
            sum_b += b;
            let hi = r.max(g).max(b);
            let lo = r.min(g).min(b);
            if hi > 1.0 {
                sum_sat += (hi - lo) / hi;
            }
            count += 1;
        }
        i += step;
    }
    if count < 16 {
        return Adjust::default();
    }
    let percentile = |p: f64| -> f32 {
        let target = (count as f64 * p) as u64;
        let mut acc = 0u64;
        for (v, &c) in hist.iter().enumerate() {
            acc += u64::from(c);
            if acc >= target {
                return v as f32 / 255.0;
            }
        }
        1.0
    };
    let lo = percentile(0.02);
    let hi = percentile(0.98);
    let span = (hi - lo).max(0.08);
    // Stretch contrast gently if the image is flat, without clipping already punchy photos
    let target_contrast = ((0.88 / span) - 1.0).clamp(-0.15, 0.45);
    let mid = 0.5 * (lo + hi);
    let target_brightness = ((0.5 - mid) * 0.45).clamp(-0.22, 0.22);
    // Gentle white-balance nudge toward neutral R/B balance (capped so intentional warmth survives)
    let mean_r = sum_r / count as f64 / 255.0;
    let mean_b = sum_b / count as f64 / 255.0;
    let target_temp = ((mean_b - mean_r) * 0.8).clamp(-0.25, 0.25) as f32;
    let mean_sat = (sum_sat / count as f64) as f32;
    let target_sat = if mean_sat < 0.35 { (0.35 - mean_sat) * 0.45 } else { 0.0 }.clamp(0.0, 0.20);
    // Round to clean 0.01 steps matching the sliders
    let q = |v: f32| (v * 100.0).round() / 100.0;
    Adjust {
        brightness: q(target_brightness),
        contrast: q(target_contrast),
        gamma: 1.0,
        saturation: q(target_sat),
        temperature: q(target_temp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, rgba: [u8; 4]) -> ImageBuf {
        ImageBuf::new(w, h, PixelFormat::Rgba8, rgba.repeat((w * h) as usize)).unwrap()
    }

    #[test]
    fn blur_keeps_uniform_colour_and_softens_step_edge() {
        let flat = solid(12, 12, [40, 120, 200, 255]);
        let b = gaussian_blur(&flat, 2.0).unwrap();
        assert!(b.data().as_chunks::<4>().0.iter().all(|p| *p == [40, 120, 200, 255]));

        let mut step = vec![0u8; 16 * 8 * 4];
        for y in 0..8 {
            for x in 0..16 {
                let v = if x < 8 { 0 } else { 255 };
                let o = (y * 16 + x) * 4;
                step[o..o + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let img = ImageBuf::new(16, 8, PixelFormat::Rgba8, step).unwrap();
        let blurred = gaussian_blur(&img, 2.0).unwrap();
        let edge_px = blurred.data()[(4 * 16 + 7) * 4];
        assert!(edge_px > 20 && edge_px < 235, "edge softened: {edge_px}");
    }

    /// The blur as plain per-pixel arithmetic: every tap of the kernel in order, the edge
    /// pixels repeated beyond the image.
    fn blur_reference(src: &[u8], w: usize, h: usize, radius: f32) -> Vec<u8> {
        let kernel = gaussian_kernel(radius);
        let r = (kernel.len() / 2) as isize;
        let at = |v: isize, n: usize| v.clamp(0, n as isize - 1) as usize;
        let mut tmp = vec![[0.0f32; 4]; w * h];
        for y in 0..h {
            for x in 0..w {
                let mut sum = [0.0f32; 4];
                for (ki, &kw) in kernel.iter().enumerate() {
                    let s = &src[(y * w + at(x as isize + ki as isize - r, w)) * 4..][..4];
                    let a = s[3] as f32 / 255.0;
                    for (acc, v) in sum.iter_mut().zip([s[0] as f32 * a, s[1] as f32 * a, s[2] as f32 * a, a]) {
                        *acc += v * kw;
                    }
                }
                tmp[y * w + x] = sum;
            }
        }
        let mut out = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let mut sum = [0.0f32; 4];
                for (ki, &kw) in kernel.iter().enumerate() {
                    let t = tmp[at(y as isize + ki as isize - r, h) * w + x];
                    for (acc, v) in sum.iter_mut().zip(t) {
                        *acc += v * kw;
                    }
                }
                out.extend_from_slice(&unpremultiply(sum));
            }
        }
        out
    }

    fn random_rgba(w: usize, h: usize, mode: u8) -> Vec<u8> {
        (0..w * h)
            .flat_map(|i| {
                let v = (i as u32).wrapping_mul(2_654_435_761);
                let alpha = match mode {
                    0 => 255,
                    1 => {
                        if i % 5 == 0 {
                            (v >> 3) as u8
                        } else {
                            255
                        }
                    }
                    2 => 0,
                    _ => (v >> 16) as u8,
                };
                [(v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8, alpha]
            })
            .collect()
    }

    /// The original row-at-a-time implementation, kept as the byte-for-byte reference for the
    /// cache-blocked ring-buffer blur.
    fn blur_unblocked_reference(src: &[u8], w: usize, h: usize, radius: f32) -> Vec<u8> {
        if radius < 0.25 || w == 0 || h == 0 {
            return src.to_vec();
        }
        let kernel = gaussian_kernel(radius);
        let r = kernel.len() / 2;
        let mut tmp = vec![0.0f32; w * h * 4];
        for y in 0..h {
            let src_row = &src[y * w * 4..(y + 1) * w * 4];
            let mut strip = vec![0.0f32; (w + 2 * r) * 4];
            for (i, px) in strip.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let s = &src_row[i.saturating_sub(r).min(w - 1) * 4..][..4];
                let a = s[3] as f32 / 255.0;
                *px = [s[0] as f32 * a, s[1] as f32 * a, s[2] as f32 * a, a];
            }
            let out_row = &mut tmp[y * w * 4..(y + 1) * w * 4];
            for (ki, &kw) in kernel.iter().enumerate() {
                for (o, &tap) in out_row.iter_mut().zip(&strip[ki * 4..(ki + w) * 4]) {
                    *o += tap * kw;
                }
            }
        }
        let mut out = vec![0u8; w * h * 4];
        for y in 0..h {
            let mut acc = vec![0.0f32; w * 4];
            for (ki, &kw) in kernel.iter().enumerate() {
                let sy = (y + ki).saturating_sub(r).min(h - 1);
                for (a, &tap) in acc.iter_mut().zip(&tmp[sy * w * 4..(sy + 1) * w * 4]) {
                    *a += tap * kw;
                }
            }
            let out_row = &mut out[y * w * 4..(y + 1) * w * 4];
            for (o, p) in out_row.as_chunks_mut::<4>().0.iter_mut().zip(acc.as_chunks::<4>().0) {
                *o = unpremultiply(*p);
            }
        }
        out
    }

    /// The row-at-a-time blur gives exactly the per-pixel sums, up to the image's edges, for
    /// kernels narrower and wider than the image.
    #[test]
    fn the_blur_is_the_per_pixel_sum() {
        for (w, h) in [(37usize, 23usize), (5, 9), (1, 4), (64, 1)] {
            let src: Vec<u8> = (0..w * h)
                .flat_map(|i| {
                    let v = (i as u32).wrapping_mul(2_654_435_761);
                    [(v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8, if i % 5 == 0 { (v >> 3) as u8 } else { 255 }]
                })
                .collect();
            for radius in [0.5f32, 1.2, 3.0, 9.5] {
                let got = blur_rgba8_slice(&src, w, h, radius);
                assert!(got == blur_reference(&src, w, h, radius), "{w}x{h} radius {radius}");
            }
        }
    }

    #[test]
    fn the_blocked_blur_matches_the_unblocked_reference_byte_for_byte() {
        let edge_cases = [(1usize, 1usize), (3, 5), (5, 9), (1, 4), (64, 1), (1, 64), (1, 1000), (1000, 1), (17, 9)];
        for &(w, h) in &edge_cases {
            for mode in 0..4 {
                let src = random_rgba(w, h, mode);
                for radius in [0.24f32, 0.5, 1.2, 3.0, 9.5, 25.0] {
                    let got = blur_rgba8_slice(&src, w, h, radius);
                    let want = blur_unblocked_reference(&src, w, h, radius);
                    assert_eq!(got, want, "{w}x{h} mode {mode} radius {radius}");
                }
            }
        }
        // Tiled, odd-dimension images (multi-tile widths and both ring sizes).
        for &(w, h) in &[(129usize, 7usize), (7, 129), (257, 5), (33, 19)] {
            for mode in [0u8, 1, 2, 3] {
                let src = random_rgba(w, h, mode);
                for radius in [1.2f32, 10.0, 25.0] {
                    let got = blur_rgba8_slice(&src, w, h, radius);
                    let want = blur_unblocked_reference(&src, w, h, radius);
                    assert_eq!(got, want, "{w}x{h} mode {mode} radius {radius}");
                }
            }
        }
    }

    #[test]
    fn fused_sharpen_matches_the_blur_plus_sharpen_formula_byte_for_byte() {
        for &(w, h) in &[(1usize, 1usize), (3, 5), (37, 23), (65, 129)] {
            for mode in [0u8, 1, 3] {
                let src = random_rgba(w, h, mode);
                let img = ImageBuf::new(w as u32, h as u32, PixelFormat::Rgba8, src.clone()).unwrap();
                for amount in [0.5f32, 1.0, 2.0] {
                    let blurred = blur_unblocked_reference(&src, w, h, 1.2);
                    let mut want = vec![0u8; src.len()];
                    for i in 0..w * h {
                        let o = i * 4;
                        for c in 0..3 {
                            let v = src[o + c] as f32 + amount * (src[o + c] as f32 - blurred[o + c] as f32);
                            want[o + c] = v.clamp(0.0, 255.0).round() as u8;
                        }
                        want[o + 3] = src[o + 3];
                    }
                    let got = sharpen(&img, amount).unwrap();
                    assert_eq!(got.data(), want.as_slice(), "{w}x{h} mode {mode} amount {amount}");
                }
            }
        }
    }

    #[test]
    fn trim_alpha_16bit_matches_converted_crop_and_keeps_untouched_images() {
        let (w, h) = (12usize, 10usize);
        let mut samples = vec![0u16; w * h * 4];
        for y in 2..8 {
            for x in 3..9 {
                let o = (y * w + x) * 4;
                samples[o] = ((x * 5000) & 0xffff) as u16;
                samples[o + 1] = ((y * 6000) & 0xffff) as u16;
                samples[o + 2] = 40_000;
                samples[o + 3] = if x == 3 { 5000 } else { 65_535 };
            }
        }
        let bytes: Vec<u8> = samples.iter().flat_map(|v| v.to_ne_bytes()).collect();
        let img = ImageBuf::new(w as u32, h as u32, PixelFormat::Rgba16, bytes).unwrap();
        let trimmed = trim_alpha(&img, 8).unwrap();
        assert_eq!(trimmed.format(), PixelFormat::Rgba8);
        assert_eq!((trimmed.width(), trimmed.height()), (6, 6));
        let converted = to_rgba8(&img).unwrap();
        let mut want = Vec::with_capacity(6 * 6 * 4);
        for y in 2..8 {
            let start = (y * w + 3) * 4;
            want.extend_from_slice(&converted.data()[start..start + 6 * 4]);
        }
        assert_eq!(trimmed.data(), want.as_slice());

        // No pixel above the threshold: unchanged image and format are returned.
        let transparent = ImageBuf::new(5, 4, PixelFormat::Rgba16, vec![0u8; 5 * 4 * 8]).unwrap();
        let untouched = trim_alpha(&transparent, 8).unwrap();
        assert_eq!(untouched.format(), PixelFormat::Rgba16);
        assert_eq!(untouched.data(), transparent.data());
    }

    #[test]
    fn sharpen_increases_edge_contrast_without_touching_alpha() {
        let mut data = vec![0u8; 12 * 12 * 4];
        for y in 0..12 {
            for x in 0..12 {
                let v = if x < 6 { 80 } else { 180 };
                let o = (y * 12 + x) * 4;
                data[o..o + 4].copy_from_slice(&[v, v, v, 200]);
            }
        }
        let img = ImageBuf::new(12, 12, PixelFormat::Rgba8, data).unwrap();
        let sharp = sharpen(&img, 1.0).unwrap();
        let left = sharp.data()[(6 * 12 + 5) * 4];
        let right = sharp.data()[(6 * 12 + 6) * 4];
        assert!(left < 80 && right > 180, "sharpen boosts step: left={left} right={right}");
        assert_eq!(sharp.data()[(6 * 12 + 5) * 4 + 3], 200, "alpha untouched");
    }

    #[test]
    fn rotate_free_expands_or_inscribes_cleanly() {
        let img = solid(40, 20, [200, 50, 80, 255]);
        let expanded = rotate_free(&img, 15.0, false).unwrap();
        assert!(expanded.width() > 40 && expanded.height() > 20);
        // Corner pixel outside rotated rect is transparent
        assert_eq!(expanded.data()[3], 0);

        let cropped = rotate_free(&img, 10.0, true).unwrap();
        assert!(cropped.width() < 40 && cropped.height() < 20);
        // Every pixel inside the inscribed rectangle is fully opaque
        assert!(cropped.data().as_chunks::<4>().0.iter().all(|p| p[3] >= 250));
    }

    /// The straightforward per-pixel rotation (unstepped f64 coordinates, premultiplied
    /// samples) that `rotate_free` must match closely.
    fn rotate_free_reference(img: &ImageBuf, degrees: f32, auto_crop: bool) -> ImageBuf {
        let deg = degrees.rem_euclid(360.0);
        if deg < 1e-3 || (360.0 - deg) < 1e-3 {
            return img.clone();
        }
        let rgba = to_rgba8(img).unwrap();
        let (sw, sh) = (rgba.width() as usize, rgba.height() as usize);
        let rad = (degrees as f64).to_radians();
        let (sin_a, cos_a) = (rad.sin(), rad.cos());
        let (ow, oh) = if auto_crop {
            let (w, h) = inscribed_rotated_size(sw as f64, sh as f64, rad);
            (w as usize, h as usize)
        } else {
            (
                (sw as f64 * cos_a.abs() + sh as f64 * sin_a.abs()).ceil().max(1.0) as usize,
                (sw as f64 * sin_a.abs() + sh as f64 * cos_a.abs()).ceil().max(1.0) as usize,
            )
        };
        let (cx_src, cy_src) = ((sw as f64 - 1.0) * 0.5, (sh as f64 - 1.0) * 0.5);
        let (cx_dst, cy_dst) = ((ow as f64 - 1.0) * 0.5, (oh as f64 - 1.0) * 0.5);
        let src = rgba.data();
        let mut out = vec![0u8; ow * oh * 4];
        for y in 0..oh {
            let dy = y as f64 - cy_dst;
            for x in 0..ow {
                let dx = x as f64 - cx_dst;
                let sx = dx * cos_a + dy * sin_a + cx_src;
                let sy = -dx * sin_a + dy * cos_a + cy_src;
                if sx < -0.5 || sy < -0.5 || sx > sw as f64 - 0.5 || sy > sh as f64 - 0.5 {
                    continue;
                }
                let x0 = sx.floor() as isize;
                let y0 = sy.floor() as isize;
                let fx = (sx - x0 as f64) as f32;
                let fy = (sy - y0 as f64) as f32;
                let sample = |ix: isize, iy: isize| -> [f32; 4] {
                    if ix < 0 || iy < 0 || ix >= sw as isize || iy >= sh as isize {
                        return [0.0; 4];
                    }
                    let off = (iy as usize * sw + ix as usize) * 4;
                    let a = src[off + 3] as f32 / 255.0;
                    [src[off] as f32 * a, src[off + 1] as f32 * a, src[off + 2] as f32 * a, a]
                };
                let p00 = sample(x0, y0);
                let p10 = sample(x0 + 1, y0);
                let p01 = sample(x0, y0 + 1);
                let p11 = sample(x0 + 1, y0 + 1);
                let (w00, w10, w01, w11) = ((1.0 - fx) * (1.0 - fy), fx * (1.0 - fy), (1.0 - fx) * fy, fx * fy);
                let pr = p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11;
                let pg = p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11;
                let pb = p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11;
                let pa = p00[3] * w00 + p10[3] * w10 + p01[3] * w01 + p11[3] * w11;
                let o = x * 4;
                if pa > 1e-4 {
                    let inv = 1.0 / pa;
                    out[y * ow * 4 + o] = (pr * inv).clamp(0.0, 255.0).round() as u8;
                    out[y * ow * 4 + o + 1] = (pg * inv).clamp(0.0, 255.0).round() as u8;
                    out[y * ow * 4 + o + 2] = (pb * inv).clamp(0.0, 255.0).round() as u8;
                    out[y * ow * 4 + o + 3] = (pa * 255.0).clamp(0.0, 255.0).round() as u8;
                }
            }
        }
        ImageBuf::new(ow as u32, oh as u32, PixelFormat::Rgba8, out).unwrap()
    }

    #[test]
    fn rotate_free_matches_reference_and_keeps_corners_transparent() {
        for (w, h) in [(1u32, 1u32), (3, 5), (37, 23), (64, 32)] {
            for opaque in [true, false] {
                let data: Vec<u8> = (0..w * h)
                    .flat_map(|i| {
                        let v = i.wrapping_mul(2_654_435_761);
                        let a = if opaque { 255 } else { ((v >> 3) % 256) as u8 };
                        [(v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8, a]
                    })
                    .collect();
                let img = ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap();
                for degrees in [0.0f32, 0.01, 15.0, 45.0, -45.0] {
                    for auto_crop in [false, true] {
                        let got = rotate_free(&img, degrees, auto_crop).unwrap();
                        let want = rotate_free_reference(&img, degrees, auto_crop);
                        assert_eq!((got.width(), got.height()), (want.width(), want.height()), "{w}x{h} {degrees}");
                        let mut max_diff = 0u8;
                        for (g, e) in got.data().iter().zip(want.data()) {
                            max_diff = max_diff.max(g.abs_diff(*e));
                        }
                        assert!(
                            max_diff <= 1,
                            "{w}x{h} opaque={opaque} {degrees} crop={auto_crop}: max diff {max_diff}"
                        );
                        if opaque && !auto_crop && degrees.abs() >= 1e-3 {
                            assert_eq!(got.data()[3], 0, "{w}x{h} {degrees}: top-left corner transparent");
                            let last = got.data().len() - 1;
                            assert_eq!(got.data()[last], 0, "{w}x{h} {degrees}: bottom-right corner transparent");
                        }
                    }
                }
            }
        }
    }

    /// Past 2^18 pixels an `f32` coordinate has only five fraction bits left: sampling must not
    /// go through one.
    #[test]
    fn rotate_free_stays_exact_on_a_very_wide_image() {
        let (w, h) = (270_000u32, 2u32);
        let data: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let v = i.wrapping_mul(2_654_435_761);
                [(v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8, 255]
            })
            .collect();
        let img = ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap();
        let got = rotate_free(&img, 0.0275, false).unwrap();
        let want = rotate_free_reference(&img, 0.0275, false);
        assert_eq!((got.width(), got.height()), (want.width(), want.height()));
        let worst = got.data().iter().zip(want.data()).map(|(g, e)| g.abs_diff(*e)).max();
        assert!(worst <= Some(1), "max diff {worst:?}");
    }

    #[test]
    fn trim_alpha_crops_transparent_margins_tightly() {
        let mut data = vec![0u8; 10 * 10 * 4];
        for y in 3..7 {
            for x in 2..8 {
                let o = (y * 10 + x) * 4;
                data[o..o + 4].copy_from_slice(&[255, 10, 20, 255]);
            }
        }
        let img = ImageBuf::new(10, 10, PixelFormat::Rgba8, data).unwrap();
        let trimmed = trim_alpha(&img, 0).unwrap();
        assert_eq!((trimmed.width(), trimmed.height()), (6, 4));
        assert!(trimmed.data().as_chunks::<4>().0.iter().all(|p| *p == [255, 10, 20, 255]));
    }

    #[test]
    fn auto_enhance_lifts_low_contrast_flat_image() {
        // Low contrast image occupying only 80..150
        let mut data = Vec::with_capacity(64 * 64 * 4);
        for y in 0..64 {
            for x in 0..64 {
                let v = (80 + (x + y) / 2) as u8;
                data.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let img = ImageBuf::new(64, 64, PixelFormat::Rgba8, data).unwrap();
        let adj = auto_enhance(&img);
        assert!(adj.contrast > 0.1, "expected positive contrast lift, got {adj:?}");
    }
}

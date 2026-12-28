//! Freehand canvas brush tools: mosaic pixelation, soft blur redaction, transparent eraser,
//! and original-pixel restore. A stroke is painted from the image as it was before the stroke
//! and how strongly the stroke covers each pixel, so painting it bit by bit while dragging
//! ([`StrokePainter`]) and all at once when the edits are replayed ([`apply_stroke`]) give the
//! same pixels. Both work only within what the stroke reaches, so live painting stays
//! interactive on large images.

use iv_core::{ImageBuf, PixelFormat, Result};

use crate::filters::{blur_reach, blur_rgba8_slice, to_rgba8};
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

/// A half-open rectangle of image pixels: `x0..x1` × `y0..y1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
}

impl Region {
    fn width(&self) -> usize {
        self.x1 - self.x0
    }

    fn height(&self) -> usize {
        self.y1 - self.y0
    }

    fn union(&self, o: &Region) -> Region {
        Region { x0: self.x0.min(o.x0), y0: self.y0.min(o.y0), x1: self.x1.max(o.x1), y1: self.y1.max(o.y1) }
    }

    /// Grown by `by` pixels on every side, within a `w` × `h` image.
    fn padded(&self, by: usize, (w, h): (usize, usize)) -> Region {
        Region {
            x0: self.x0.saturating_sub(by),
            y0: self.y0.saturating_sub(by),
            x1: (self.x1 + by).min(w),
            y1: (self.y1 + by).min(h),
        }
    }
}

/// The pixels the brush can reach along the segment `a`–`b`, within a `w` × `h` image.
fn segment_region(a: (f32, f32), b: (f32, f32), radius: f32, (w, h): (usize, usize)) -> Option<Region> {
    let r = Region {
        x0: (a.0.min(b.0) - radius).floor().max(0.0) as usize,
        y0: (a.1.min(b.1) - radius).floor().max(0.0) as usize,
        x1: ((a.0.max(b.0) + radius).ceil().max(0.0) as usize).min(w),
        y1: ((a.1.max(b.1) + radius).ceil().max(0.0) as usize).min(h),
    };
    (r.x0 < r.x1 && r.y0 < r.y1).then_some(r)
}

/// Side length of one sparse coverage tile.
const TILE: usize = 64;
const TILE_PIXELS: usize = TILE * TILE;

/// Distance from point `p` to segment `a`–`b` in `f64`, for culling tiles that a segment
/// cannot reach.
fn point_segment_dist_f64(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (px, py) = p;
    let (ax, ay) = a;
    let (bx, by) = b;
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    let t = if len2 < 1e-12 { 0.0 } else { (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0) };
    let cx = ax + t * dx;
    let cy = ay + t * dy;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

/// Distance from point `p` to the closed rectangle `x0..x1` × `y0..y1`.
fn point_rect_dist_f64(p: (f64, f64), r: (f64, f64, f64, f64)) -> f64 {
    let (px, py) = p;
    let (x0, y0, x1, y1) = r;
    let dx = if px < x0 {
        x0 - px
    } else if px > x1 {
        px - x1
    } else {
        0.0
    };
    let dy = if py < y0 {
        y0 - py
    } else if py > y1 {
        py - y1
    } else {
        0.0
    };
    (dx * dx + dy * dy).sqrt()
}

/// Whether segment `a`–`b` crosses the closed rectangle `x0..x1` × `y0..y1`.
fn segment_hits_rect_f64(a: (f64, f64), b: (f64, f64), r: (f64, f64, f64, f64)) -> bool {
    let (ax, ay) = a;
    let (bx, by) = b;
    let (x0, y0, x1, y1) = r;
    let (dx, dy) = (bx - ax, by - ay);
    let mut t0 = 0.0f64;
    let mut t1 = 1.0f64;
    for (p, q) in [(-dx, ax - x0), (dx, x1 - ax), (-dy, ay - y0), (dy, y1 - ay)] {
        if p.abs() < 1e-12 {
            if q < 0.0 {
                return false;
            }
        } else {
            let t = q / p;
            if p < 0.0 {
                if t > t1 {
                    return false;
                }
                if t > t0 {
                    t0 = t;
                }
            } else {
                if t < t0 {
                    return false;
                }
                if t < t1 {
                    t1 = t;
                }
            }
        }
    }
    true
}

/// The shortest distance between segment `a`–`b` and the closed rectangle `x0..x1` × `y0..y1`,
/// used to skip tiles the brush cannot reach.
fn segment_rect_dist_f64(a: (f64, f64), b: (f64, f64), r: (f64, f64, f64, f64)) -> f64 {
    if segment_hits_rect_f64(a, b, r) {
        return 0.0;
    }
    let (x0, y0, x1, y1) = r;
    let mut d = point_rect_dist_f64(a, r).min(point_rect_dist_f64(b, r));
    for corner in [(x0, y0), (x0, y1), (x1, y0), (x1, y1)] {
        d = d.min(point_segment_dist_f64(corner, a, b));
    }
    d
}

/// How strongly the stroke covers each pixel (0..1): the strongest of all its segments, so
/// going over the same place twice within one stroke does not paint it twice. Stored in sparse
/// 64×64 tiles allocated only where the stroke reaches, so a long diagonal stroke costs its band
/// rather than its whole bounding rectangle.
struct StrokeMask {
    tiles_w: usize,
    tiles: Vec<Option<Box<[f32]>>>,
}

impl StrokeMask {
    fn new((w, h): (usize, usize)) -> Self {
        let tiles_w = w.div_ceil(TILE);
        let tiles_h = h.div_ceil(TILE);
        Self { tiles_w, tiles: vec![None; tiles_w * tiles_h] }
    }

    /// The coverage at image pixel `(x, y)`; zero where its tile was never allocated.
    #[inline]
    fn get(&self, x: usize, y: usize) -> f32 {
        let idx = (y / TILE) * self.tiles_w + x / TILE;
        match &self.tiles[idx] {
            Some(tile) => tile[(y % TILE) * TILE + (x % TILE)],
            None => 0.0,
        }
    }

    /// Calls `f` for every allocated tile intersecting `region`, with the tile's coordinates,
    /// its samples, and the pixel rectangle of the tile clipped to `region`.
    fn for_each_tile(&self, region: Region, mut f: impl FnMut(usize, usize, &[f32], Region)) {
        if region.x0 >= region.x1 || region.y0 >= region.y1 {
            return;
        }
        let tx0 = region.x0 / TILE;
        let tx1 = (region.x1 - 1) / TILE + 1;
        let ty0 = region.y0 / TILE;
        let ty1 = (region.y1 - 1) / TILE + 1;
        for ty in ty0..ty1 {
            let ty_px = ty * TILE;
            let y0 = ty_px.max(region.y0);
            let y1 = (ty_px + TILE).min(region.y1);
            for tx in tx0..tx1 {
                let Some(tile) = self.tiles[ty * self.tiles_w + tx].as_deref() else { continue };
                let tx_px = tx * TILE;
                let x0 = tx_px.max(region.x0);
                let x1 = (tx_px + TILE).min(region.x1);
                f(tx, ty, tile, Region { x0, y0, x1, y1 });
            }
        }
    }

    /// Adds the segment `a`–`b` and returns the pixels it could have changed.
    fn add_segment(
        &mut self,
        (a, b): ((f32, f32), (f32, f32)),
        radius: f32,
        hardness: f32,
        image: (usize, usize),
    ) -> Option<Region> {
        let r = segment_region(a, b, radius, image)?;
        let (w, h) = image;
        let tx0 = r.x0 / TILE;
        let tx1 = (r.x1 - 1) / TILE + 1;
        let ty0 = r.y0 / TILE;
        let ty1 = (r.y1 - 1) / TILE + 1;
        let (ax, ay, bx, by) = (a.0 as f64, a.1 as f64, b.0 as f64, b.1 as f64);
        // Generous allowance for f32 rounding in `dist_to_segment`: tiles farther than this
        // from the segment cannot contain a positive weight, so they stay unallocated.
        let tol = 1e-3 + radius as f64 * 1e-4 + ax.abs().max(ay.abs()).max(bx.abs()).max(by.abs()) * 1e-5;
        let reach = radius as f64 + tol;
        for ty in ty0..ty1 {
            let ty_px = ty * TILE;
            let tile_y1 = (ty_px + TILE).min(h);
            let y0 = ty_px.max(r.y0);
            let y1 = tile_y1.min(r.y1);
            for tx in tx0..tx1 {
                let tx_px = tx * TILE;
                let tile_x1 = (tx_px + TILE).min(w);
                let tile_rect = (tx_px as f64, ty_px as f64, tile_x1 as f64, tile_y1 as f64);
                if segment_rect_dist_f64((ax, ay), (bx, by), tile_rect) > reach {
                    continue;
                }
                let x0 = tx_px.max(r.x0);
                let x1 = tile_x1.min(r.x1);
                let idx = ty * self.tiles_w + tx;
                let mut tile = self.tiles[idx].take();
                for y in y0..y1 {
                    let py = y as f32 + 0.5;
                    let row = (y - ty_px) * TILE;
                    for x in x0..x1 {
                        let wt = falloff(dist_to_segment(x as f32 + 0.5, py, a.0, a.1, b.0, b.1), radius, hardness);
                        if wt > 0.0 {
                            let at = row + (x - tx_px);
                            let t = tile.get_or_insert_with(|| vec![0.0f32; TILE_PIXELS].into_boxed_slice());
                            if wt > t[at] {
                                t[at] = wt;
                            }
                        }
                    }
                }
                self.tiles[idx] = tile;
            }
        }
        Some(r)
    }
}

/// The brush's size as painted: what a stroke asks for, within what the tools allow.
fn clamp_radius(radius: f32) -> f32 {
    radius.clamp(1.0, 400.0)
}

/// Where a composite reads the image from before the stroke and writes the brushed pixels:
/// either two buffers (live painting into a canvas over the untouched base), or one buffer
/// mutated in place (replay, where each pixel is read before it is overwritten).
trait BrushTarget {
    fn base_at(&self, index: usize) -> u8;
    fn copy_base(&self, range: std::ops::Range<usize>, out: &mut [u8]);
    fn write(&mut self, index: usize, value: u8);
}

struct LiveTarget<'a> {
    out: &'a mut [u8],
    base: &'a [u8],
}

impl BrushTarget for LiveTarget<'_> {
    #[inline]
    fn base_at(&self, index: usize) -> u8 {
        self.base[index]
    }

    #[inline]
    fn copy_base(&self, range: std::ops::Range<usize>, out: &mut [u8]) {
        out.copy_from_slice(&self.base[range]);
    }

    #[inline]
    fn write(&mut self, index: usize, value: u8) {
        self.out[index] = value;
    }
}

struct OwnedTarget<'a> {
    buf: &'a mut [u8],
}

impl BrushTarget for OwnedTarget<'_> {
    #[inline]
    fn base_at(&self, index: usize) -> u8 {
        self.buf[index]
    }

    #[inline]
    fn copy_base(&self, range: std::ops::Range<usize>, out: &mut [u8]) {
        out.copy_from_slice(&self.buf[range]);
    }

    #[inline]
    fn write(&mut self, index: usize, value: u8) {
        self.buf[index] = value;
    }
}

/// Writes the brushed pixels of `region`. Each is computed from the image before the stroke
/// began and the stroke's coverage there, never from what is already painted: a stroke looks the
/// same whether it is painted segment by segment while dragging or all at once when the edits
/// are replayed for saving.
///
/// `restore_src` is the image from before anything was erased, for [`BrushKind::Restore`].
fn composite<C: BrushTarget>(
    canvas: &mut C,
    (w, h): (usize, usize),
    kind: BrushKind,
    mask: &StrokeMask,
    region: Region,
    restore_src: Option<&[u8]>,
) {
    match kind {
        BrushKind::Erase => {
            mask.for_each_tile(region, |tx, ty, tile, r| {
                let tx_px = tx * TILE;
                let ty_px = ty * TILE;
                for y in r.y0..r.y1 {
                    let row_at = (y - ty_px) * TILE;
                    let row = &tile[row_at + (r.x0 - tx_px)..row_at + (r.x1 - tx_px)];
                    for (x, &wt) in (r.x0..).zip(row) {
                        if wt > 0.0 {
                            let o = (y * w + x) * 4 + 3;
                            let v = (canvas.base_at(o) as f32 * (1.0 - wt)).round() as u8;
                            canvas.write(o, v);
                        }
                    }
                }
            });
        }
        BrushKind::Restore => {
            let valid_src = restore_src.filter(|s| s.len() == w * h * 4);
            mask.for_each_tile(region, |tx, ty, tile, r| {
                let tx_px = tx * TILE;
                let ty_px = ty * TILE;
                for y in r.y0..r.y1 {
                    let row_at = (y - ty_px) * TILE;
                    let row = &tile[row_at + (r.x0 - tx_px)..row_at + (r.x1 - tx_px)];
                    for (x, &wt) in (r.x0..).zip(row) {
                        if wt > 0.0 {
                            let o = (y * w + x) * 4;
                            if let Some(src) = valid_src {
                                for c in 0..4 {
                                    let v = canvas.base_at(o + c) as f32 * (1.0 - wt) + src[o + c] as f32 * wt;
                                    let v = v.clamp(0.0, 255.0).round() as u8;
                                    canvas.write(o + c, v);
                                }
                            } else {
                                let v = canvas.base_at(o + 3) as f32 * (1.0 - wt) + 255.0 * wt;
                                let v = v.clamp(0.0, 255.0).round() as u8;
                                canvas.write(o + 3, v);
                            }
                        }
                    }
                }
            });
        }
        BrushKind::Mosaic { block } => {
            // the grid is aligned to the image, so strokes that meet share their blocks
            let bs = block.clamp(2, 128) as usize;
            let mut blocks: Vec<(usize, usize)> = Vec::new();
            mask.for_each_tile(region, |_, _, _, r| {
                let by0 = r.y0 / bs;
                let by1 = (r.y1 - 1) / bs;
                let bx0 = r.x0 / bs;
                let bx1 = (r.x1 - 1) / bs;
                for by in by0..=by1 {
                    for bx in bx0..=bx1 {
                        blocks.push((by * bs, bx * bs));
                    }
                }
            });
            blocks.sort_unstable();
            blocks.dedup();
            for (cy, cx) in blocks {
                let (y0, y1) = (cy.max(region.y0), (cy + bs).min(region.y1));
                let (x0, x1) = (cx.max(region.x0), (cx + bs).min(region.x1));
                let touched = (y0..y1).any(|y| (x0..x1).any(|x| mask.get(x, y) > 0.0));
                if !touched {
                    continue;
                }
                // the whole block's average, whatever part of it this call repaints
                let (mut sum, mut cnt) = ([0u64; 4], 0u64);
                let cols = (cx + bs).min(w) - cx;
                for y in cy..(cy + bs).min(h) {
                    for col in 0..cols {
                        let o = (y * w + cx + col) * 4;
                        for (c, s) in sum.iter_mut().enumerate() {
                            *s += u64::from(canvas.base_at(o + c));
                        }
                        cnt += 1;
                    }
                }
                let avg = sum.map(|s| (s / cnt.max(1)) as u8);
                for y in y0..y1 {
                    for x in x0..x1 {
                        let wt = mask.get(x, y);
                        if wt > 0.0 {
                            let o = (y * w + x) * 4;
                            for (c, &a) in avg.iter().enumerate() {
                                let v = canvas.base_at(o + c) as f32 * (1.0 - wt) + a as f32 * wt;
                                canvas.write(o + c, v.round() as u8);
                            }
                        }
                    }
                }
            }
        }
        BrushKind::Blur { radius } => {
            // blurred with everything the kernel reaches around the region, so a pixel comes
            // out the same whichever region it is repainted with
            let radius = radius.clamp(1.0, 25.0);
            let src = region.padded(blur_reach(radius), (w, h));
            let (sw, sh) = (src.width(), src.height());
            let mut around = vec![0u8; sw * sh * 4];
            for (y, row) in around.chunks_exact_mut(sw * 4).enumerate() {
                let s = ((src.y0 + y) * w + src.x0) * 4;
                canvas.copy_base(s..s + sw * 4, row);
            }
            let blurred = blur_rgba8_slice(&around, sw, sh, radius);
            mask.for_each_tile(region, |tx, ty, tile, r| {
                let tx_px = tx * TILE;
                let ty_px = ty * TILE;
                for y in r.y0..r.y1 {
                    let row_at = (y - ty_px) * TILE;
                    let row = &tile[row_at + (r.x0 - tx_px)..row_at + (r.x1 - tx_px)];
                    for (x, &wt) in (r.x0..).zip(row) {
                        if wt > 0.0 {
                            let bo = ((y - src.y0) * sw + (x - src.x0)) * 4;
                            let o = (y * w + x) * 4;
                            for c in 0..4 {
                                let v = canvas.base_at(o + c) as f32 * (1.0 - wt) + blurred[bo + c] as f32 * wt;
                                canvas.write(o + c, v.round() as u8);
                            }
                        }
                    }
                }
            });
        }
    }
}

/// A brush stroke being painted point by point (while the mouse drags). What it has painted
/// after any number of points is exactly what [`apply_stroke`] makes of those points.
pub struct StrokePainter {
    kind: BrushKind,
    radius: f32,
    hardness: f32,
    size: (usize, usize),
    mask: StrokeMask,
    last: Option<(f32, f32)>,
}

impl StrokePainter {
    /// A stroke on a `size` (width, height) image, not yet begun.
    pub fn new(kind: BrushKind, radius: f32, hardness: f32, size: (usize, usize)) -> Self {
        Self { kind, radius: clamp_radius(radius), hardness, size, mask: StrokeMask::new(size), last: None }
    }

    /// Takes the stroke on to `pt` and repaints the pixels that changes in `out`, which holds
    /// `base` (the image before the stroke) with the stroke so far. Returns the repainted
    /// rectangle, `None` when the brush is entirely off the image there.
    pub fn extend(
        &mut self,
        out: &mut [u8],
        base: &[u8],
        pt: (f32, f32),
        restore_src: Option<&[u8]>,
    ) -> Option<Region> {
        let from = self.last.replace(pt).unwrap_or(pt);
        let region = self.mask.add_segment((from, pt), self.radius, self.hardness, self.size)?;
        let mut canvas = LiveTarget { out, base };
        composite(&mut canvas, self.size, self.kind, &self.mask, region, restore_src);
        Some(region)
    }
}

/// Applies `stroke` onto `img`, returning a new `Rgba8` [`ImageBuf`].
pub fn apply_stroke(img: &ImageBuf, stroke: &BrushStroke, restore_src: Option<&ImageBuf>) -> Result<ImageBuf> {
    let rgba = to_rgba8(img)?;
    apply_stroke_owned(rgba, stroke, restore_src)
}

/// Applies `stroke` onto an already `Rgba8` image, changing its buffer in place when nothing else
/// shares it and copying only the pixels the stroke touches (or the padded region a blur reads).
pub(crate) fn apply_stroke_owned(
    img: ImageBuf,
    stroke: &BrushStroke,
    restore_src: Option<&ImageBuf>,
) -> Result<ImageBuf> {
    let mut rgba = match img.format() {
        PixelFormat::Rgba8 => img,
        _ => to_rgba8(&img)?,
    };
    let (width, height) = (rgba.width(), rgba.height());
    let size = (width as usize, height as usize);
    let radius = clamp_radius(stroke.radius);
    let points = &stroke.points;
    // a single point is a dab: a segment from it to itself
    let segments: Vec<_> = match points.as_slice() {
        [] => Vec::new(),
        [only] => vec![(*only, *only)],
        many => many.windows(2).map(|p| (p[0], p[1])).collect(),
    };
    // the whole stroke's coverage first, then every pixel once
    let reached = segments.iter().filter_map(|&(a, b)| segment_region(a, b, radius, size));
    let Some(region) = reached.reduce(|all, r| all.union(&r)) else {
        return Ok(rgba);
    };
    let mut mask = StrokeMask::new(size);
    for &segment in &segments {
        mask.add_segment(segment, radius, stroke.hardness, size);
    }
    let restore_rgba = restore_src.and_then(|r| to_rgba8(r).ok());
    let restore_data = restore_rgba.as_ref().map(|r| r.data());
    {
        let mut canvas = OwnedTarget { buf: rgba.data_mut() };
        composite(&mut canvas, size, stroke.kind, &mask, region, restore_data);
    }
    Ok(rgba)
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

    /// A noisy, partly transparent picture: every brush changes it visibly, wherever it paints.
    fn noisy(w: u32, h: u32) -> ImageBuf {
        let data = (0..w * h)
            .flat_map(|i| {
                let v = i.wrapping_mul(2_654_435_761);
                [(v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8, if i % 7 == 0 { 96 } else { 255 }]
            })
            .collect();
        ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap()
    }

    /// The four tools as the edit panel makes them, soft-edged and hard-edged.
    fn tools() -> Vec<(BrushKind, f32)> {
        vec![
            (BrushKind::Mosaic { block: 16 }, 0.95),
            (BrushKind::Mosaic { block: 5 }, 0.3),
            (BrushKind::Blur { radius: 7.2 }, 0.35),
            (BrushKind::Blur { radius: 1.8 }, 0.35),
            (BrushKind::Erase, 0.33),
            (BrushKind::Erase, 1.0),
            (BrushKind::Restore, 0.33),
        ]
    }

    /// What is painted while dragging is what replaying the finished stroke gives: the pixels
    /// on screen are the pixels saved, copied and shown again after undo and redo.
    #[test]
    fn a_stroke_painted_point_by_point_is_the_stroke_applied_at_once() {
        let (w, h) = (160u32, 120u32);
        let img = noisy(w, h);
        let before_erase = ImageBuf::new(w, h, PixelFormat::Rgba8, [10u8, 200, 60, 255].repeat((w * h) as usize));
        let before_erase = before_erase.unwrap();
        // a drag that crosses itself, doubles back, runs along and past the image's edges
        let path: Vec<(f32, f32)> = vec![
            (20.0, 20.0),
            (60.5, 24.0),
            (61.0, 24.2),
            (100.0, 70.0),
            (40.0, 70.0),
            (70.0, 10.0),
            (70.0, 10.0),
            (158.0, 4.0),
            (175.0, 60.0),
            (150.0, 118.0),
            (3.0, 117.5),
            (-12.0, 60.0),
            (20.0, 20.0),
        ];
        for (kind, hardness) in tools() {
            for radius in [3.0f32, 14.0, 28.0] {
                let restore = (kind == BrushKind::Restore).then_some(&before_erase);
                let mut live = img.data().to_vec();
                let mut painter = StrokePainter::new(kind, radius, hardness, (w as usize, h as usize));
                for (n, &pt) in path.iter().enumerate() {
                    painter.extend(&mut live, img.data(), pt, restore.map(|r| r.data()));
                    // true at every point of the drag, not only at its end
                    let so_far = BrushStroke { kind, radius, hardness, points: path[..=n].to_vec() };
                    let replayed = apply_stroke(&img, &so_far, restore).unwrap();
                    assert!(live == replayed.data(), "{kind:?} radius {radius}: differs after point {n}");
                }
                assert!(live != img.data(), "{kind:?} radius {radius}: the stroke painted nothing");
            }
        }
    }

    #[test]
    fn going_over_the_same_place_within_a_stroke_does_not_paint_it_twice() {
        let img = noisy(64, 64);
        for (kind, hardness) in tools() {
            let once = BrushStroke { kind, radius: 9.0, hardness, points: vec![(12.0, 30.0), (50.0, 30.0)] };
            let back_and_forth = BrushStroke { points: vec![(12.0, 30.0), (50.0, 30.0), (12.0, 30.0)], ..once.clone() };
            let a = apply_stroke(&img, &once, Some(&img)).unwrap();
            let b = apply_stroke(&img, &back_and_forth, Some(&img)).unwrap();
            assert!(a.data() == b.data(), "{kind:?}");
        }
    }

    #[test]
    fn a_stroke_off_the_image_changes_nothing() {
        let img = noisy(32, 32);
        let stroke = BrushStroke {
            kind: BrushKind::Erase,
            radius: 6.0,
            hardness: 1.0,
            points: vec![(-40.0, -40.0), (-20.0, 90.0)],
        };
        assert!(apply_stroke(&img, &stroke, None).unwrap().data() == img.data());
        let empty = BrushStroke { points: vec![], ..stroke };
        assert!(apply_stroke(&img, &empty, None).unwrap().data() == img.data());
        let mut live = img.data().to_vec();
        let mut painter = StrokePainter::new(BrushKind::Erase, 6.0, 1.0, (32, 32));
        assert_eq!(painter.extend(&mut live, img.data(), (-40.0, -40.0), None), None);
        // and comes onto the image from there
        assert!(painter.extend(&mut live, img.data(), (4.0, 4.0), None).is_some());
        assert_eq!(live[(4 * 32 + 4) * 4 + 3], 0);
    }

    /// The old dense bounding-box mask, kept in tests as the bit-exact reference for the sparse
    /// tiled mask.
    struct DenseMask {
        rect: Region,
        data: Vec<f32>,
    }

    impl DenseMask {
        fn new() -> Self {
            Self { rect: Region { x0: 0, y0: 0, x1: 0, y1: 0 }, data: Vec::new() }
        }

        fn cover(&mut self, r: Region, margin: usize, image: (usize, usize)) {
            let contained =
                self.rect.x0 <= r.x0 && self.rect.y0 <= r.y0 && self.rect.x1 >= r.x1 && self.rect.y1 >= r.y1;
            if !self.data.is_empty() && contained {
                return;
            }
            let old = self.rect;
            let grown = if self.data.is_empty() { r } else { old.union(&r) }.padded(margin, image);
            let mut data = vec![0.0f32; grown.width() * grown.height()];
            if !self.data.is_empty() {
                for (i, row) in self.data.chunks_exact(old.width()).enumerate() {
                    let at = (old.y0 + i - grown.y0) * grown.width() + (old.x0 - grown.x0);
                    data[at..at + old.width()].copy_from_slice(row);
                }
            }
            self.rect = grown;
            self.data = data;
        }

        fn row(&self, y: usize, x0: usize, x1: usize) -> &[f32] {
            let at = (y - self.rect.y0) * self.rect.width();
            &self.data[at + (x0 - self.rect.x0)..at + (x1 - self.rect.x0)]
        }

        fn add_segment(
            &mut self,
            (a, b): ((f32, f32), (f32, f32)),
            radius: f32,
            hardness: f32,
            margin: usize,
            image: (usize, usize),
        ) -> Option<Region> {
            let r = segment_region(a, b, radius, image)?;
            self.cover(r, margin, image);
            let (mw, mx0, my0) = (self.rect.width(), self.rect.x0, self.rect.y0);
            for y in r.y0..r.y1 {
                let py = y as f32 + 0.5;
                let at = (y - my0) * mw;
                let row = &mut self.data[at + (r.x0 - mx0)..at + (r.x1 - mx0)];
                for (m, x) in row.iter_mut().zip(r.x0..) {
                    let wt = falloff(dist_to_segment(x as f32 + 0.5, py, a.0, a.1, b.0, b.1), radius, hardness);
                    if wt > *m {
                        *m = wt;
                    }
                }
            }
            Some(r)
        }
    }

    /// The old dense composite on two separate buffers, the reference for the tiled/in-place one.
    fn dense_composite(
        out: &mut [u8],
        base: &[u8],
        (w, h): (usize, usize),
        kind: BrushKind,
        mask: &DenseMask,
        region: Region,
        restore_src: Option<&[u8]>,
    ) {
        match kind {
            BrushKind::Erase => {
                for y in region.y0..region.y1 {
                    for (x, &wt) in (region.x0..).zip(mask.row(y, region.x0, region.x1)) {
                        if wt > 0.0 {
                            let o = (y * w + x) * 4 + 3;
                            out[o] = (base[o] as f32 * (1.0 - wt)).round() as u8;
                        }
                    }
                }
            }
            BrushKind::Restore => {
                let valid_src = restore_src.filter(|s| s.len() == w * h * 4);
                for y in region.y0..region.y1 {
                    for (x, &wt) in (region.x0..).zip(mask.row(y, region.x0, region.x1)) {
                        if wt > 0.0 {
                            let o = (y * w + x) * 4;
                            if let Some(src) = valid_src {
                                for c in 0..4 {
                                    let v = base[o + c] as f32 * (1.0 - wt) + src[o + c] as f32 * wt;
                                    out[o + c] = v.clamp(0.0, 255.0).round() as u8;
                                }
                            } else {
                                let v = base[o + 3] as f32 * (1.0 - wt) + 255.0 * wt;
                                out[o + 3] = v.clamp(0.0, 255.0).round() as u8;
                            }
                        }
                    }
                }
            }
            BrushKind::Mosaic { block } => {
                let bs = block.clamp(2, 128) as usize;
                let mut cy = (region.y0 / bs) * bs;
                while cy < region.y1 {
                    let (y0, y1) = (cy.max(region.y0), (cy + bs).min(region.y1));
                    let mut cx = (region.x0 / bs) * bs;
                    while cx < region.x1 {
                        let (x0, x1) = (cx.max(region.x0), (cx + bs).min(region.x1));
                        if (y0..y1).any(|y| mask.row(y, x0, x1).iter().any(|&wt| wt > 0.0)) {
                            let (mut sum, mut cnt) = ([0u64; 4], 0u64);
                            for y in cy..(cy + bs).min(h) {
                                let row = &base[(y * w + cx) * 4..(y * w + (cx + bs).min(w)) * 4];
                                for p in row.as_chunks::<4>().0 {
                                    for c in 0..4 {
                                        sum[c] += u64::from(p[c]);
                                    }
                                    cnt += 1;
                                }
                            }
                            let avg = sum.map(|s| (s / cnt.max(1)) as u8);
                            for y in y0..y1 {
                                for (x, &wt) in (x0..).zip(mask.row(y, x0, x1)) {
                                    if wt > 0.0 {
                                        let o = (y * w + x) * 4;
                                        for c in 0..4 {
                                            let v = base[o + c] as f32 * (1.0 - wt) + avg[c] as f32 * wt;
                                            out[o + c] = v.round() as u8;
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
            BrushKind::Blur { radius } => {
                let radius = radius.clamp(1.0, 25.0);
                let src = region.padded(blur_reach(radius), (w, h));
                let (sw, sh) = (src.width(), src.height());
                let mut around = vec![0u8; sw * sh * 4];
                for (y, row) in around.chunks_exact_mut(sw * 4).enumerate() {
                    let s = ((src.y0 + y) * w + src.x0) * 4;
                    row.copy_from_slice(&base[s..s + sw * 4]);
                }
                let blurred = blur_rgba8_slice(&around, sw, sh, radius);
                for y in region.y0..region.y1 {
                    for (x, &wt) in (region.x0..).zip(mask.row(y, region.x0, region.x1)) {
                        if wt > 0.0 {
                            let bo = ((y - src.y0) * sw + (x - src.x0)) * 4;
                            let o = (y * w + x) * 4;
                            for c in 0..4 {
                                let v = base[o + c] as f32 * (1.0 - wt) + blurred[bo + c] as f32 * wt;
                                out[o + c] = v.round() as u8;
                            }
                        }
                    }
                }
            }
        }
    }

    /// The old dense stroke application, kept as the reference.
    fn dense_apply_stroke(img: &ImageBuf, stroke: &BrushStroke, restore_src: Option<&ImageBuf>) -> ImageBuf {
        let rgba = to_rgba8(img).unwrap();
        let restore_rgba = restore_src.and_then(|r| to_rgba8(r).ok());
        let size = (rgba.width() as usize, rgba.height() as usize);
        let radius = clamp_radius(stroke.radius);
        let points = &stroke.points;
        let segments: Vec<_> = match points.as_slice() {
            [] => Vec::new(),
            [only] => vec![(*only, *only)],
            many => many.windows(2).map(|p| (p[0], p[1])).collect(),
        };
        let reached = segments.iter().filter_map(|&(a, b)| segment_region(a, b, radius, size));
        let Some(region) = reached.reduce(|all, r| all.union(&r)) else {
            return rgba;
        };
        let mut mask = DenseMask::new();
        mask.cover(region, 0, size);
        for &segment in &segments {
            mask.add_segment(segment, radius, stroke.hardness, 0, size);
        }
        let mut data = rgba.data().to_vec();
        dense_composite(
            &mut data,
            rgba.data(),
            size,
            stroke.kind,
            &mask,
            region,
            restore_rgba.as_ref().map(|r| r.data()),
        );
        ImageBuf::new(rgba.width(), rgba.height(), PixelFormat::Rgba8, data).unwrap()
    }

    fn other_noisy(w: u32, h: u32) -> ImageBuf {
        let data = noisy(w, h).data().iter().map(|&v| v.wrapping_mul(3).wrapping_add(41)).collect();
        ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap()
    }

    fn check_against_dense(img: &ImageBuf, stroke: &BrushStroke, src: Option<&ImageBuf>) {
        let want = dense_apply_stroke(img, stroke, src);
        let got = apply_stroke(img, stroke, src).unwrap();
        assert!(got.data() == want.data(), "apply_stroke differs for {stroke:?}");
        // owned path on an unshared image must give the same pixels
        let owned = apply_stroke_owned(img.clone(), stroke, src).unwrap();
        assert!(owned.data() == want.data(), "apply_stroke_owned differs for {stroke:?}");
    }

    /// Sparse tiles, tile culling, block gathering and in-place mutation are bit-for-bit the old
    /// dense mask and full-buffer composite for every brush kind, including diagonal strokes,
    /// out-of-bounds points, tile-boundary coordinates and extreme radii.
    #[test]
    fn sparse_owned_strokes_match_dense_reference_bit_for_bit() {
        let (w, h) = (150u32, 110u32);
        let img = noisy(w, h);
        let restore = other_noisy(w, h);
        let wrong_size = noisy(13, 9);
        let paths: Vec<Vec<(f32, f32)>> = vec![
            vec![],
            vec![(75.0, 55.0)],
            vec![(63.5, 0.5), (64.5, 109.5)],
            vec![(128.0, 64.0), (127.0, 65.0), (0.0, 0.0)],
            vec![(-30.0, -30.0), (180.0, 140.0)],
            vec![(149.0, 109.0), (60.0, 10.0), (0.0, 0.0), (75.3, 55.2), (75.3, 55.2)],
        ];
        let kinds = [
            BrushKind::Erase,
            BrushKind::Restore,
            BrushKind::Mosaic { block: 2 },
            BrushKind::Mosaic { block: 5 },
            BrushKind::Mosaic { block: 16 },
            BrushKind::Mosaic { block: 128 },
            BrushKind::Blur { radius: 0.0 },
            BrushKind::Blur { radius: 1.8 },
            BrushKind::Blur { radius: 7.2 },
            BrushKind::Blur { radius: 25.0 },
        ];
        for kind in kinds {
            for hardness in [0.0f32, 0.35, 1.0] {
                for radius in [0.0f32, 1.0, 9.0, 60.0] {
                    for points in &paths {
                        let stroke = BrushStroke { kind, radius, hardness, points: points.clone() };
                        let src = (kind == BrushKind::Restore).then_some(&restore);
                        check_against_dense(&img, &stroke, src);
                    }
                }
            }
        }
        // Restore without a restore source (alpha only) and with a mismatched-size source
        let restore_stroke = BrushStroke {
            kind: BrushKind::Restore,
            radius: 14.0,
            hardness: 0.4,
            points: vec![(10.0, 10.0), (140.0, 100.0)],
        };
        check_against_dense(&img, &restore_stroke, None);
        check_against_dense(&img, &restore_stroke, Some(&wrong_size));
        // Other kinds ignore a restore source the same way
        let blur_stroke = BrushStroke {
            kind: BrushKind::Blur { radius: 3.0 },
            radius: 18.0,
            hardness: 0.5,
            points: vec![(64.0, 64.0), (128.0, 64.0)],
        };
        check_against_dense(&img, &blur_stroke, Some(&restore));
    }

    /// The live painter shares the sparse mask and composite, and must match the dense reference
    /// across tile boundaries for every tool.
    #[test]
    fn painter_across_tile_boundaries_matches_dense_reference() {
        let (w, h) = (150u32, 110u32);
        let img = noisy(w, h);
        let restore = other_noisy(w, h);
        let path = [(63.0f32, 1.0f32), (65.0, 62.0), (1.0, 64.0), (128.0, 65.0), (149.0, 109.0), (-10.0, 70.0)];
        for (kind, hardness) in tools() {
            for radius in [4.0f32, 17.0] {
                let src = (kind == BrushKind::Restore).then_some(&restore);
                let mut live = img.data().to_vec();
                let mut painter = StrokePainter::new(kind, radius, hardness, (w as usize, h as usize));
                for (n, &pt) in path.iter().enumerate() {
                    painter.extend(&mut live, img.data(), pt, src.map(|r| r.data()));
                    let so_far = BrushStroke { kind, radius, hardness, points: path[..=n].to_vec() };
                    let want = dense_apply_stroke(&img, &so_far, src);
                    assert!(live == want.data(), "{kind:?} radius {radius}: differs after point {n}");
                }
            }
        }
    }

    /// An unshared image is mutated in place (same allocation); a shared one is copied first so
    /// the other owner never sees the stroke.
    #[test]
    fn owned_stroke_reuses_unique_buffer_and_copies_when_shared() {
        let img = noisy(200, 200);
        let stroke = BrushStroke {
            kind: BrushKind::Erase,
            radius: 10.0,
            hardness: 0.5,
            points: vec![(50.0, 50.0), (80.0, 70.0)],
        };
        let before = img.data().to_vec();
        let ptr = img.data().as_ptr();
        let out = apply_stroke_owned(img.clone(), &stroke, None).unwrap();
        assert_ne!(out.data().as_ptr(), ptr, "shared input must be copied, not mutated");
        assert_eq!(img.data(), before.as_slice(), "input stays unchanged");

        // drop the other owner: the unique image keeps its allocation and only changes its region
        let unique = ImageBuf::new(200, 200, PixelFormat::Rgba8, before.clone()).unwrap();
        let ptr = unique.data().as_ptr();
        let out = apply_stroke_owned(unique, &stroke, None).unwrap();
        assert_eq!(out.data().as_ptr(), ptr, "unique image must be mutated in place");
        for y in 0..200u32 {
            for x in 0..200u32 {
                let o = ((y * 200 + x) * 4) as usize;
                let far = !(30..=105).contains(&x) || !(30..=95).contains(&y);
                if far {
                    assert_eq!(&out.data()[o..o + 4], &before[o..o + 4], "({x}, {y}) outside stroke changed");
                }
            }
        }
        // empty/off-image strokes do not even detach a shared buffer
        let empty = BrushStroke { points: vec![], ..stroke };
        let shared = img.clone();
        let out = apply_stroke_owned(shared.clone(), &empty, None).unwrap();
        assert_eq!(out.data().as_ptr(), shared.data().as_ptr());
    }

    /// The sparse mask allocates only the tiles along a long diagonal stroke, not its bounding box.
    #[test]
    fn sparse_mask_allocates_only_tiles_along_a_diagonal() {
        let size = (3840usize, 2160usize);
        let mut mask = StrokeMask::new(size);
        mask.add_segment(((64.0, 64.0), (3776.0, 2096.0)), 24.0, 0.5, size);
        let allocated = mask.tiles.iter().filter(|t| t.is_some()).count();
        let grid = size.0.div_ceil(TILE) * size.1.div_ceil(TILE);
        assert!(allocated > 0, "the diagonal covers some tiles");
        assert!(allocated * 4 < grid, "diagonal uses {allocated} of {grid} tiles");
        // a point far from the stroke reads as zero without scanning the tiles
        assert_eq!(mask.get(10, 2100), 0.0);
        assert!(mask.get(2000, 1150) > 0.0, "a point on the diagonal is covered");
    }
}

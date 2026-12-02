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

    fn contains(&self, o: &Region) -> bool {
        self.x0 <= o.x0 && self.y0 <= o.y0 && self.x1 >= o.x1 && self.y1 >= o.y1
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

/// How strongly the stroke covers each pixel (0..1): the strongest of all its segments, so
/// going over the same place twice within one stroke does not paint it twice. Kept only for
/// the rectangle the stroke has reached so far.
struct StrokeMask {
    rect: Region,
    data: Vec<f32>,
}

impl StrokeMask {
    fn new() -> Self {
        Self { rect: Region { x0: 0, y0: 0, x1: 0, y1: 0 }, data: Vec::new() }
    }

    /// Makes room for `r`, with `margin` pixels to spare so a stroke being dragged does not
    /// grow the mask on every move.
    fn cover(&mut self, r: Region, margin: usize, image: (usize, usize)) {
        if !self.data.is_empty() && self.rect.contains(&r) {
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

    /// The coverage of row `y` from `x0` to `x1`, all inside the mask's rectangle.
    fn row(&self, y: usize, x0: usize, x1: usize) -> &[f32] {
        let at = (y - self.rect.y0) * self.rect.width();
        &self.data[at + (x0 - self.rect.x0)..at + (x1 - self.rect.x0)]
    }

    /// Adds the segment `a`–`b` and returns the pixels it could have changed.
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

/// The brush's size as painted: what a stroke asks for, within what the tools allow.
fn clamp_radius(radius: f32) -> f32 {
    radius.clamp(1.0, 400.0)
}

/// Writes the brushed pixels of `region` into `out`. Each is computed from `base` (the image
/// before the stroke began) and the stroke's coverage there, never from what is already painted:
/// a stroke looks the same whether it is painted segment by segment while dragging or all at
/// once when the edits are replayed for saving.
///
/// `out` and `base` are `Rgba8` pixels of a `w` × `h` image; `restore_src` is the image from
/// before anything was erased, for [`BrushKind::Restore`].
fn composite(
    out: &mut [u8],
    base: &[u8],
    (w, h): (usize, usize),
    kind: BrushKind,
    mask: &StrokeMask,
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
            // the grid is aligned to the image, so strokes that meet share their blocks
            let bs = block.clamp(2, 128) as usize;
            let mut cy = (region.y0 / bs) * bs;
            while cy < region.y1 {
                let (y0, y1) = (cy.max(region.y0), (cy + bs).min(region.y1));
                let mut cx = (region.x0 / bs) * bs;
                while cx < region.x1 {
                    let (x0, x1) = (cx.max(region.x0), (cx + bs).min(region.x1));
                    if (y0..y1).any(|y| mask.row(y, x0, x1).iter().any(|&wt| wt > 0.0)) {
                        // the whole block's average, whatever part of it this call repaints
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
            // blurred with everything the kernel reaches around the region, so a pixel comes
            // out the same whichever region it is repainted with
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
        Self { kind, radius: clamp_radius(radius), hardness, size, mask: StrokeMask::new(), last: None }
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
        // room to spare around a moving brush: the mask is not regrown on every mouse move
        let margin = (self.radius * 4.0) as usize + 64;
        let region = self.mask.add_segment((from, pt), self.radius, self.hardness, margin, self.size)?;
        composite(out, base, self.size, self.kind, &self.mask, region, restore_src);
        Some(region)
    }
}

/// Applies `stroke` onto `img`, returning a new `Rgba8` [`ImageBuf`].
pub fn apply_stroke(img: &ImageBuf, stroke: &BrushStroke, restore_src: Option<&ImageBuf>) -> Result<ImageBuf> {
    let rgba = to_rgba8(img)?;
    let restore_rgba = restore_src.and_then(|r| to_rgba8(r).ok());
    let size = (rgba.width() as usize, rgba.height() as usize);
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
    let mut mask = StrokeMask::new();
    mask.cover(region, 0, size);
    for &segment in &segments {
        mask.add_segment(segment, radius, stroke.hardness, 0, size);
    }
    let mut data = rgba.data().to_vec();
    composite(&mut data, rgba.data(), size, stroke.kind, &mask, region, restore_rgba.as_ref().map(|r| r.data()));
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
}

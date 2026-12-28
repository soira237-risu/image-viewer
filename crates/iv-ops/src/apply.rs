//! Applies a [`Geometry`] to pixels: crop, orient, resize, adjust.
//!
//! Every step works on whole rows in parallel and keeps at most two full images alive at once
//! (the one it reads and the one it writes); adjusting reuses the buffer when it is not shared.

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{PixelType, ResizeOptions, Resizer};
use iv_core::{Error, ImageBuf, Orientation, PixelFormat, Result};
use rayon::prelude::*;

use crate::geometry::Geometry;
use crate::op::{Adjust, BrushKind, Op, Rect, ToneTable};
use crate::{brush, cutout, filters};

fn crop(img: &ImageBuf, r: Rect) -> Result<ImageBuf> {
    if r == (Rect { x: 0, y: 0, width: img.width(), height: img.height() }) {
        return Ok(img.clone());
    }
    let bpp = img.format().bytes_per_pixel();
    let row = r.width as usize * bpp;
    let mut out = Vec::with_capacity(row * r.height as usize);
    for y in r.y..r.y + r.height {
        let start = y as usize * img.stride() + r.x as usize * bpp;
        out.extend_from_slice(&img.data()[start..start + row]);
    }
    ImageBuf::new(r.width, r.height, img.format(), out)
}

/// Where output row `y` of `img` shown with `o` comes from: the stored index of the row's first
/// pixel and the index step to the next pixel, for a stored `w` × `h` image. Orientations are D4
/// transforms (`display_to_stored_uv` has entries 0 and ±1), so this is exact integer
/// arithmetic.
fn row_source(o: Orientation, (w, h): (usize, usize), y: usize) -> (isize, isize) {
    let m = o.display_to_stored_uv();
    // a stored coordinate is the output x or the output y, possibly mirrored:
    // (its value at the row's first pixel, its change per pixel)
    let pick = |along_x: f64, along_y: f64, n: usize| -> (isize, isize) {
        if along_x > 0.5 {
            (0, 1)
        } else if along_x < -0.5 {
            (n as isize - 1, -1)
        } else if along_y > 0.5 {
            (y as isize, 0)
        } else {
            (n as isize - 1 - y as isize, 0)
        }
    };
    let (sx0, sx_step) = pick(m[0][0], m[0][1], w);
    let (sy0, sy_step) = pick(m[1][0], m[1][1], h);
    (sy0 * w as isize + sx0, sy_step * w as isize + sx_step)
}

/// Bakes `o` into the pixels: the result, shown without transform, looks like `img` shown with `o`.
pub fn orient(img: &ImageBuf, o: Orientation) -> Result<ImageBuf> {
    if o == Orientation::Normal {
        return Ok(img.clone());
    }
    let (w, h) = (img.width() as usize, img.height() as usize);
    let (ow, oh) = if o.swaps_dimensions() { (h, w) } else { (w, h) };
    let bpp = img.format().bytes_per_pixel();
    let src = img.data();
    let mut out = vec![0u8; ow * oh * bpp];
    out.par_chunks_mut(ow * bpp).enumerate().for_each(|(y, row)| {
        let (base, step) = row_source(o, (w, h), y);
        if step == 1 {
            let s = base as usize * bpp;
            row.copy_from_slice(&src[s..s + row.len()]);
            return;
        }
        for (x, px) in row.chunks_exact_mut(bpp).enumerate() {
            let s = (base + x as isize * step) as usize * bpp;
            px.copy_from_slice(&src[s..s + bpp]);
        }
    });
    ImageBuf::new(ow as u32, oh as u32, img.format(), out)
}

/// High-quality (Lanczos3, alpha-aware) resampling.
pub fn resize(img: &ImageBuf, width: u32, height: u32) -> Result<ImageBuf> {
    if (width, height) == (img.width(), img.height()) {
        return Ok(img.clone());
    }
    ImageBuf::byte_len(width, height, img.format())?;
    let pixel_type = match img.format() {
        PixelFormat::Rgba8 => PixelType::U8x4,
        PixelFormat::Rgba16 => PixelType::U16x4,
        PixelFormat::RgbaF32 => PixelType::F32x4,
    };
    let src =
        ImageRef::new(img.width(), img.height(), img.data(), pixel_type).map_err(|e| Error::decode("resize", e))?;
    let mut dst = Image::new(width, height, pixel_type);
    Resizer::new()
        .resize(&src, &mut dst, &ResizeOptions::new().use_alpha(true))
        .map_err(|e| Error::decode("resize", e))?;
    ImageBuf::new(width, height, img.format(), dst.into_vec())
}

/// Pixels per parallel work item when mapping tones.
const ROWS_OF: usize = 16 * 1024;

/// Maps `src` pixels to `out` (both RGBA samples of one type) through `map`, in parallel.
fn map_pixels<T: Copy + Send + Sync>(src: &[T], out: &mut [T], map: impl Fn([T; 3]) -> [T; 3] + Sync) {
    out.par_chunks_mut(ROWS_OF * 4).zip(src.par_chunks(ROWS_OF * 4)).for_each(|(o, s)| {
        for (o, s) in o.as_chunks_mut::<4>().0.iter_mut().zip(s.as_chunks::<4>().0) {
            let [r, g, b] = map([s[0], s[1], s[2]]);
            o.copy_from_slice(&[r, g, b, s[3]]);
        }
    });
}

/// Applies tone adjustments in order to every pixel.
pub fn adjust(img: &ImageBuf, adjusts: &[Adjust]) -> Result<ImageBuf> {
    adjust_owned(img.clone(), adjusts)
}

/// [`adjust`], writing over `img`'s own buffer when nothing else shares it.
fn adjust_owned(img: ImageBuf, adjusts: &[Adjust]) -> Result<ImageBuf> {
    if adjusts.is_empty() {
        return Ok(img);
    }
    let (w, h, f) = (img.width(), img.height(), img.format());
    match f {
        PixelFormat::Rgba8 => {
            let table = ToneTable::new(adjusts, 256).expect("not empty");
            match img.try_into_vec() {
                Ok(mut data) => {
                    data.par_chunks_mut(ROWS_OF * 4).for_each(|chunk| {
                        table.apply_rgba8_slice(chunk.as_chunks_mut::<4>().0);
                    });
                    ImageBuf::new(w, h, f, data)
                }
                Err(img) => ImageBuf::with_samples::<u8>(w, h, f, |out| {
                    let src = img.data();
                    out.par_chunks_mut(ROWS_OF * 4).zip(src.par_chunks(ROWS_OF * 4)).for_each(|(o, s)| {
                        let op = o.as_chunks_mut::<4>().0;
                        for (o, s) in op.iter_mut().zip(s.as_chunks::<4>().0) {
                            *o = *s;
                        }
                        table.apply_rgba8_slice(op);
                    });
                }),
            }
        }
        PixelFormat::Rgba16 => {
            let table = ToneTable::new(adjusts, 65536).expect("not empty");
            ImageBuf::with_samples::<u16>(w, h, f, |out| {
                let src: &[u16] = bytemuck::cast_slice(img.data());
                out.par_chunks_mut(ROWS_OF * 4).zip(src.par_chunks(ROWS_OF * 4)).for_each(|(o, s)| {
                    table.apply_rgba16_slice(s.as_chunks::<4>().0, o.as_chunks_mut::<4>().0);
                });
            })
        }
        PixelFormat::RgbaF32 => {
            let run = |rgb: [f32; 3]| adjusts.iter().fold(rgb, |c, a| a.apply(c));
            ImageBuf::with_samples::<f32>(w, h, f, |out| map_pixels(bytemuck::cast_slice(img.data()), out, run))
        }
    }
}

/// The edited image: `img` (stored pixels) with `g` applied. Each step's input is freed as soon
/// as its output exists.
pub fn render(img: &ImageBuf, g: &Geometry) -> Result<ImageBuf> {
    if (img.width(), img.height()) != g.stored {
        return Err(Error::decode("edit", "geometry was computed for a different image size"));
    }
    let mut out = crop(img, g.crop_pixels())?;
    out = orient(&out, g.orientation)?;
    out = resize(&out, g.size.0, g.size.1)?;
    adjust_owned(out, &g.adjusts)
}

/// A point in a replay of edits: the image there and, once something has been erased, the
/// image from before that, kept in step with it (what [`BrushKind::Restore`] paints back).
#[derive(Clone, Debug)]
pub struct Stage {
    pub image: ImageBuf,
    pub restore_base: Option<ImageBuf>,
}

/// What [`replay`] made of the edits.
#[derive(Debug)]
pub struct Replayed {
    /// The image with every edit applied, and its restore base.
    pub end: Stage,
    /// The replay as it stood just before and just after its last pixel-level edit, each with
    /// the number of edits applied by then. A later replay of edits that begin with the same
    /// ones can continue from either (see [`resumable`]) instead of starting over.
    pub checkpoints: Vec<(usize, Stage)>,
}

/// Whether a replay of `ops` can continue from the state after the first `done` of them and
/// give exactly the pixels a replay from the start gives. A run of geometry and tone edits is
/// applied in one pass (one resampling, one rounding of the tones), so a replay may only be
/// taken up where such a run begins or ends: at a pixel-level edit, or at the very end.
pub fn resumable(ops: &[Op], done: usize) -> bool {
    done <= ops.len() && (done == ops.len() || ops[done].needs_pixels() || (done > 0 && ops[done - 1].needs_pixels()))
}

/// Options for one replay pass.
#[derive(Clone, Copy)]
struct ReplayMode {
    /// Keep the states before and after the last pixel-level edit so a later replay can resume.
    checkpoints: bool,
    /// Drop `restore_base` and stop transforming it unless a later stroke actually restores.
    restore_only_when_needed: bool,
}

/// Whether `ops` contains a brush stroke that paints pixels back from the restore base.
fn has_restore_brush(ops: &[Op]) -> bool {
    ops.iter().any(|op| matches!(op, Op::Brush(stroke) if stroke.kind == BrushKind::Restore))
}

/// Applies `ops` in order to the state `from`, which is shown with `exif` (the stored image
/// and its EXIF orientation, or a [`Stage`] of an earlier replay with
/// [`Orientation::Normal`]).
///
/// Runs of geometry and tone edits take the fast [`render`] path and keep 16-bit and float
/// samples; pixel-level edits (filters, free rotation, alpha trim, background removal, brush
/// strokes) work on 8-bit pixels.
pub fn replay(from: &Stage, exif: Orientation, ops: &[Op]) -> Result<Replayed> {
    replay_from(
        from.image.clone(),
        from.restore_base.clone(),
        exif,
        ops,
        ReplayMode { checkpoints: true, restore_only_when_needed: false },
    )
}

fn replay_from(
    mut cur: ImageBuf,
    mut restore_base: Option<ImageBuf>,
    exif: Orientation,
    ops: &[Op],
    mode: ReplayMode,
) -> Result<Replayed> {
    let mut pending_exif = exif;
    let mut checkpoints: Vec<(usize, Stage)> = Vec::new();
    let mut i = 0;

    while i < ops.len() {
        // Batch consecutive pure-geometry/tone ops into one fast `render` pass
        let start = i;
        while i < ops.len() && !ops[i].needs_pixels() {
            i += 1;
        }
        if i > start || pending_exif != Orientation::Normal {
            let chunk = &ops[start..i];
            let g = Geometry::new((cur.width(), cur.height()), pending_exif, chunk);
            cur = render(&cur, &g)?;
            if let Some(base) = &restore_base {
                if mode.restore_only_when_needed && !has_restore_brush(&ops[i..]) {
                    restore_base = None;
                } else {
                    // what was erased comes back as the image looks now: moved and toned with it
                    let bg = Geometry::new((base.width(), base.height()), pending_exif, chunk);
                    restore_base = Some(render(base, &bg)?);
                }
            }
            pending_exif = Orientation::Normal;
        }
        if i >= ops.len() {
            break;
        }
        // Once the last restore brush has passed, the snapshot is not needed any more.
        if mode.restore_only_when_needed && restore_base.is_some() && !has_restore_brush(&ops[i..]) {
            restore_base = None;
        }
        // only the last pixel-level edit's surroundings are kept: earlier ones are let go here
        if mode.checkpoints {
            checkpoints.clear();
            checkpoints.push((i, Stage { image: cur.clone(), restore_base: restore_base.clone() }));
        }
        match &ops[i] {
            Op::RotateFree { degrees, auto_crop } => {
                cur = filters::rotate_free(&cur, *degrees, *auto_crop)?;
                if let Some(base) = &restore_base {
                    restore_base = Some(filters::rotate_free(base, *degrees, *auto_crop)?);
                }
            }
            Op::TrimAlpha { threshold } => {
                let rgba = filters::to_rgba8(&cur)?;
                if let Some(rect) = filters::trim_alpha_rect_rgba(&rgba, *threshold)? {
                    cur = crop(&rgba, rect)?;
                    // the restore base is cut to the same rectangle, so it still lines up
                    if let Some(base) = &restore_base {
                        restore_base = Some(crop(base, rect)?);
                    }
                }
            }
            Op::Sharpen { amount } => {
                cur = filters::sharpen(&cur, *amount)?;
            }
            Op::Blur { radius } => {
                cur = filters::gaussian_blur(&cur, *radius)?;
            }
            Op::RemoveBgBorder { tolerance, feather, decontaminate } => {
                if restore_base.is_none() && (!mode.restore_only_when_needed || has_restore_brush(&ops[i + 1..])) {
                    restore_base = Some(filters::to_rgba8(&cur)?);
                }
                cur = cutout::remove_bg_border(&cur, *tolerance, *feather, *decontaminate)?;
            }
            Op::MagicWandErase { x, y, tolerance, contiguous, feather, decontaminate } => {
                if restore_base.is_none() && (!mode.restore_only_when_needed || has_restore_brush(&ops[i + 1..])) {
                    restore_base = Some(filters::to_rgba8(&cur)?);
                }
                cur = cutout::magic_wand_erase(&cur, *x, *y, *tolerance, *contiguous, *feather, *decontaminate)?;
            }
            Op::Brush(stroke) => {
                if stroke.kind == BrushKind::Erase
                    && restore_base.is_none()
                    && (!mode.restore_only_when_needed || has_restore_brush(&ops[i + 1..]))
                {
                    restore_base = Some(filters::to_rgba8(&cur)?);
                }
                cur = brush::apply_stroke_owned(cur, stroke, restore_base.as_ref())?;
            }
            Op::Orient(_) | Op::Crop(_) | Op::Resize { .. } | Op::Adjust(_) => unreachable!(),
        }
        i += 1;
        if mode.checkpoints {
            checkpoints.push((i, Stage { image: cur.clone(), restore_base: restore_base.clone() }));
        }
    }
    if pending_exif != Orientation::Normal {
        // no edits at all: the orientation is still to be baked in
        cur = orient(&cur, pending_exif)?;
        if let Some(base) = &restore_base {
            if mode.restore_only_when_needed && !has_restore_brush(ops) {
                restore_base = None;
            } else {
                restore_base = Some(orient(base, pending_exif)?);
            }
        }
    }
    Ok(Replayed { end: Stage { image: cur, restore_base }, checkpoints })
}

/// Applies an arbitrary sequence of [`Op`]s (geometry, tone, filters, free rotation, alpha trim,
/// background removal, and brush strokes) to `img` in exact order.
///
/// Pure geometry/tone stacks take the fast [`render`] path and keep 16-bit/float bit depth.
/// Returns `(edited, restore_base)` where `restore_base` is the pre-erase snapshot aligned with
/// the current image size (for [`BrushKind::Restore`] live painting).
pub fn apply_ops_with_restore(img: &ImageBuf, exif: Orientation, ops: &[Op]) -> Result<(ImageBuf, Option<ImageBuf>)> {
    let done =
        replay_from(img.clone(), None, exif, ops, ReplayMode { checkpoints: false, restore_only_when_needed: false })?;
    Ok((done.end.image, done.end.restore_base))
}

/// Applies `ops` to `img` in order (both geometry/tone and pixel operations).
pub fn apply_ops(img: &ImageBuf, exif: Orientation, ops: &[Op]) -> Result<ImageBuf> {
    let done =
        replay_from(img.clone(), None, exif, ops, ReplayMode { checkpoints: false, restore_only_when_needed: true })?;
    Ok(done.end.image)
}

/// [`apply_ops`] consuming an owned image: when its buffer is not shared (as in an export
/// pipeline) pixel edits such as brush strokes mutate it in place without copying the whole
/// image first.
pub fn apply_ops_owned(img: ImageBuf, exif: Orientation, ops: &[Op]) -> Result<ImageBuf> {
    let done = replay_from(img, None, exif, ops, ReplayMode { checkpoints: false, restore_only_when_needed: true })?;
    Ok(done.end.image)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::op::Op;

    /// w×h image whose pixel (x, y) is [x, y, 0, 255].
    fn coords(w: u32, h: u32) -> ImageBuf {
        let data = (0..h).flat_map(|y| (0..w).flat_map(move |x| [x as u8, y as u8, 0, 255])).collect();
        ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap()
    }

    fn px(img: &ImageBuf, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * img.width() + x) * 4) as usize;
        img.data()[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn rotate_cw_moves_bottom_left_to_top_left() {
        let r = orient(&coords(4, 3), Orientation::Rotate90).unwrap();
        assert_eq!((r.width(), r.height()), (3, 4));
        assert_eq!(px(&r, 0, 0), [0, 2, 0, 255], "old bottom-left");
        assert_eq!(px(&r, 2, 0), [0, 0, 0, 255], "old top-left goes to top-right");
        assert_eq!(px(&r, 2, 3), [3, 0, 0, 255], "old top-right goes to bottom-right");
    }

    #[test]
    fn orientation_round_trips_are_exact() {
        let img = coords(5, 3);
        for o in Orientation::ALL {
            let back = orient(&orient(&img, o).unwrap(), o.inverse()).unwrap();
            assert_eq!(back.data(), img.data(), "{o:?}");
        }
        let four = (0..4).try_fold(img.clone(), |acc, _| orient(&acc, Orientation::Rotate90)).unwrap();
        assert_eq!(four.data(), img.data());
    }

    /// The integer remap lands every pixel where the orientation's UV map says it comes from.
    #[test]
    fn orient_matches_the_uv_map_for_every_orientation() {
        let (w, h) = (7u32, 4u32);
        let img = coords(w, h);
        for o in Orientation::ALL {
            let out = orient(&img, o).unwrap();
            let (ow, oh) = (out.width(), out.height());
            let m = o.display_to_stored_uv();
            for y in 0..oh {
                for x in 0..ow {
                    let (u, v) = ((x as f64 + 0.5) / ow as f64, (y as f64 + 0.5) / oh as f64);
                    let sx = ((m[0][0] * u + m[0][1] * v + m[0][2]) * w as f64) as u32;
                    let sy = ((m[1][0] * u + m[1][1] * v + m[1][2]) * h as f64) as u32;
                    assert_eq!(px(&out, x, y), px(&img, sx, sy), "{o:?} ({x}, {y})");
                }
            }
        }
    }

    #[test]
    fn render_crops_after_rotation() {
        let img = coords(4, 3);
        let g = Geometry::new(
            (4, 3),
            Orientation::Normal,
            &[Op::rotate_cw(), Op::Crop(Rect { x: 0, y: 0, width: 1, height: 2 })],
        );
        let out = render(&img, &g).unwrap();
        assert_eq!((out.width(), out.height()), (1, 2));
        // the rotated image's left column, top two pixels: stored (0,2) then (1,2)
        assert_eq!(px(&out, 0, 0), [0, 2, 0, 255]);
        assert_eq!(px(&out, 0, 1), [1, 2, 0, 255]);
    }

    #[test]
    fn resize_keeps_flat_colour_and_alpha() {
        let opaque = ImageBuf::new(8, 8, PixelFormat::Rgba8, [10u8, 200, 30, 255].repeat(64)).unwrap();
        let out = resize(&opaque, 3, 5).unwrap();
        assert_eq!((out.width(), out.height()), (3, 5));
        assert!(out.data().as_chunks::<4>().0.iter().all(|p| *p == [10, 200, 30, 255]), "{:?}", &out.data()[..4]);

        // alpha-aware resampling premultiplies in 8 bits, so translucent colour may round by 1
        let translucent = ImageBuf::new(8, 8, PixelFormat::Rgba8, [10u8, 200, 30, 128].repeat(64)).unwrap();
        let out = resize(&translucent, 3, 5).unwrap();
        for p in out.data().as_chunks::<4>().0 {
            assert_eq!(p[3], 128);
            assert!(p.iter().zip([10u8, 200, 30]).all(|(a, b)| (*a as i32 - b as i32).abs() <= 1), "{p:?}");
        }
    }

    #[test]
    fn adjust_leaves_alpha_and_works_on_16_bit() {
        let img = ImageBuf::new(1, 1, PixelFormat::Rgba16, bytemuck::cast_slice(&[0u16, 32768, 65535, 1234]).to_vec())
            .unwrap();
        let out = adjust(&img, &[Adjust { saturation: -1.0, ..Default::default() }]).unwrap();
        let p: &[u16] = bytemuck::cast_slice(out.data());
        assert!(p[0] == p[1] && p[1] == p[2], "{p:?}");
        assert_eq!(p[3], 1234);
    }

    /// Adjusting is the per-pixel fold of `Adjust::apply`, whether it writes a new buffer or
    /// over an unshared one, for every pixel format.
    #[test]
    fn adjust_is_the_per_pixel_arithmetic() {
        let chain = [Adjust { brightness: 0.05, contrast: 0.3, gamma: 1.4, saturation: 0.5, temperature: 0.2 }];
        let fold = |rgb: [f32; 3]| chain.iter().fold(rgb, |c, a| a.apply(c));
        let n = 70_000u32; // more than one parallel work item
        let data: Vec<u8> = (0..n).flat_map(|i| [(i % 251) as u8, (i % 256) as u8, (i / 300) as u8, 99]).collect();
        let img = ImageBuf::new(n, 1, PixelFormat::Rgba8, data).unwrap();
        let shared = adjust(&img, &chain).unwrap();
        let owned =
            adjust_owned(ImageBuf::new(n, 1, PixelFormat::Rgba8, img.data().to_vec()).unwrap(), &chain).unwrap();
        assert_eq!(shared.data(), owned.data());
        for (o, s) in shared.data().as_chunks::<4>().0.iter().zip(img.data().as_chunks::<4>().0) {
            let want = fold([s[0], s[1], s[2]].map(|c| c as f32 / 255.0)).map(|c| (c * 255.0).round() as u8);
            assert_eq!(*o, [want[0], want[1], want[2], 99]);
        }

        let deep: Vec<u16> = (0..n * 4).map(|i| (i * 7919 % 65536) as u16).collect();
        let img16 = ImageBuf::new(n, 1, PixelFormat::Rgba16, bytemuck::cast_slice(&deep).to_vec()).unwrap();
        let out16 = adjust(&img16, &chain).unwrap();
        for (o, s) in
            bytemuck::cast_slice::<u8, u16>(out16.data()).as_chunks::<4>().0.iter().zip(deep.as_chunks::<4>().0)
        {
            let want = fold([s[0], s[1], s[2]].map(|c| c as f32 / 65535.0)).map(|c| (c * 65535.0).round() as u16);
            assert_eq!(*o, [want[0], want[1], want[2], s[3]]);
        }

        let float: Vec<f32> = (0..400).map(|i| i as f32 / 397.0).collect();
        let imgf = ImageBuf::new(100, 1, PixelFormat::RgbaF32, bytemuck::cast_slice(&float).to_vec()).unwrap();
        let outf = adjust(&imgf, &chain).unwrap();
        for (o, s) in
            bytemuck::cast_slice::<u8, f32>(outf.data()).as_chunks::<4>().0.iter().zip(float.as_chunks::<4>().0)
        {
            let want = fold([s[0], s[1], s[2]]);
            assert_eq!(*o, [want[0], want[1], want[2], s[3]]);
        }
    }

    /// In-place and shared-buffer adjustment paths agree bit-for-bit for direct tables,
    /// mixed-channel chains, extreme values and 16-bit tables, and keep alpha untouched.
    #[test]
    fn adjust_slice_paths_match_the_per_pixel_fold() {
        let chains = [
            vec![Adjust::default()],
            vec![Adjust { brightness: 0.2, ..Default::default() }],
            vec![Adjust { brightness: -0.35, contrast: 0.75, gamma: 0.1, saturation: 0.6, temperature: -0.8 }],
            vec![
                Adjust { brightness: 0.05, contrast: -0.2, gamma: 5.0, ..Default::default() },
                Adjust { saturation: 0.7, temperature: 0.4, ..Default::default() },
                Adjust { brightness: -0.1, contrast: 0.3, gamma: 0.6, saturation: -0.5, ..Default::default() },
            ],
            vec![
                Adjust { brightness: 0.1, contrast: 0.2, gamma: 1.3, saturation: 0.2, temperature: 0.15 },
                Adjust { brightness: -0.2, contrast: 0.1, gamma: 1.7, ..Default::default() },
            ],
        ];
        let n = 70_000u32;
        let data: Vec<u8> = (0..n)
            .flat_map(|i| {
                let edge = i < 256;
                let r = if edge { i as u8 } else { (i % 251) as u8 };
                let g = if edge { 255 - i as u8 } else { (i % 256) as u8 };
                let b = if edge { (i / 2) as u8 } else { (i / 300) as u8 };
                [r, g, b, (i % 253) as u8]
            })
            .collect();
        let fold = |rgb: [f32; 3], chain: &[Adjust]| chain.iter().fold(rgb, |c, a| a.apply(c));
        for chain in &chains {
            let img = ImageBuf::new(n, 1, PixelFormat::Rgba8, data.clone()).unwrap();
            let shared = adjust(&img, chain).unwrap();
            let owned = adjust_owned(ImageBuf::new(n, 1, PixelFormat::Rgba8, data.clone()).unwrap(), chain).unwrap();
            assert_eq!(shared.data(), owned.data(), "{chain:?}");
            for (i, (o, s)) in shared.data().as_chunks::<4>().0.iter().zip(data.as_chunks::<4>().0.iter()).enumerate() {
                if i % 97 != 0 && i >= 256 {
                    continue;
                }
                let want = fold([s[0], s[1], s[2]].map(|c| c as f32 / 255.0), chain).map(|c| (c * 255.0).round() as u8);
                assert_eq!(*o, [want[0], want[1], want[2], s[3]], "{chain:?} at {i}");
            }
        }
        let deep: Vec<u16> = (0..n * 4).map(|i| (i * 7919 % 65536) as u16).collect();
        for chain in &chains[1..4] {
            let img16 = ImageBuf::new(n, 1, PixelFormat::Rgba16, bytemuck::cast_slice(&deep).to_vec()).unwrap();
            let shared = adjust(&img16, chain).unwrap();
            let owned = adjust_owned(
                ImageBuf::new(n, 1, PixelFormat::Rgba16, bytemuck::cast_slice(&deep).to_vec()).unwrap(),
                chain,
            )
            .unwrap();
            assert_eq!(shared.data(), owned.data(), "{chain:?}");
            for (i, (o, s)) in bytemuck::cast_slice::<u8, u16>(shared.data())
                .as_chunks::<4>()
                .0
                .iter()
                .zip(deep.as_chunks::<4>().0.iter())
                .enumerate()
            {
                if i % 997 != 0 {
                    continue;
                }
                let want =
                    fold([s[0], s[1], s[2]].map(|c| c as f32 / 65535.0), chain).map(|c| (c * 65535.0).round() as u16);
                assert_eq!(*o, [want[0], want[1], want[2], s[3]], "{chain:?} at {i}");
            }
        }
    }

    #[test]
    fn mismatched_geometry_is_rejected() {
        let g = Geometry::new((10, 10), Orientation::Normal, &[]);
        assert!(render(&coords(4, 3), &g).is_err());
    }

    /// A picture with a plain border around a noisy middle: cutout, filters and resampling
    /// all change it, each in its own way.
    fn subject(w: u32, h: u32) -> ImageBuf {
        let data = (0..h)
            .flat_map(|y| {
                (0..w).flat_map(move |x| {
                    let inside = x > w / 5 && x < w - w / 4 && y > h / 6 && y < h - h / 5;
                    let v = (x * 31 + y * 17).wrapping_mul(2_654_435_761);
                    if inside { [(v >> 8) as u8 | 0x40, (v >> 16) as u8, (v >> 24) as u8, 255] } else { [250; 4] }
                })
            })
            .collect();
        ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap()
    }

    fn same(a: &Stage, b: &Stage) -> bool {
        let pixels = |i: &ImageBuf| (i.width(), i.height(), i.format(), i.data().to_vec());
        pixels(&a.image) == pixels(&b.image)
            && a.restore_base.as_ref().map(pixels) == b.restore_base.as_ref().map(pixels)
    }

    /// The preview continues from the state an earlier replay left; saving replays from the
    /// file. Both must give the same pixels, wherever the preview took the replay up.
    #[test]
    fn a_replay_continued_from_a_checkpoint_is_the_replay_from_the_start() {
        use std::sync::Arc;
        let img = subject(48, 40);
        let stroke = |kind, points: &[(f32, f32)]| {
            Op::Brush(Arc::new(crate::BrushStroke { kind, radius: 5.0, hardness: 0.4, points: points.to_vec() }))
        };
        let ops = vec![
            Op::flip_h(),
            Op::Blur { radius: 1.5 },
            Op::Adjust(Adjust { brightness: 0.1, contrast: 0.2, ..Default::default() }),
            Op::Crop(Rect { x: 2, y: 1, width: 36, height: 44 }),
            Op::RemoveBgBorder { tolerance: 12, feather: 1, decontaminate: true },
            Op::Resize { width: 30, height: 37 },
            Op::Adjust(Adjust { saturation: 0.3, ..Default::default() }),
            stroke(BrushKind::Erase, &[(4.0, 4.0), (20.0, 30.0)]),
            Op::TrimAlpha { threshold: 8 },
            stroke(BrushKind::Restore, &[(2.0, 2.0), (9.0, 12.0)]),
            Op::Sharpen { amount: 0.8 },
            Op::rotate_cw(),
            Op::RotateFree { degrees: 7.0, auto_crop: false },
            Op::Adjust(Adjust { gamma: 1.3, ..Default::default() }),
        ];
        let exif = Orientation::Rotate90;
        let from_start = |n: usize| replay(&Stage { image: img.clone(), restore_base: None }, exif, &ops[..n]).unwrap();
        let mut continued = 0;
        for n in 0..=ops.len() {
            let full = from_start(n);
            // every state this replay leaves behind, the end included
            let states = full.checkpoints.iter().cloned().chain([(n, full.end)]);
            for (done, stage) in states {
                for target in done..=ops.len() {
                    if !resumable(&ops[..target], done) {
                        continue;
                    }
                    let resumed = replay(&stage, Orientation::Normal, &ops[done..target]).unwrap();
                    assert!(same(&resumed.end, &from_start(target).end), "{target} edits, continued after {done}");
                    continued += 1;
                }
            }
        }
        assert!(continued > 40, "only {continued} continuations were tried");
        // inside a run of geometry and tone edits a replay is not taken up: the run is one pass
        assert!(!resumable(&ops, 3), "between an adjustment and a crop");
        assert!(!resumable(&ops, 6), "between a resize and an adjustment");
        assert!(resumable(&ops, 2) && resumable(&ops, 4) && resumable(&ops, ops.len()));
        assert!(!resumable(&ops, ops.len() + 1));
    }

    #[test]
    fn checkpoints_surround_the_last_pixel_level_edit() {
        let img = subject(24, 20);
        let ops = [Op::flip_h(), Op::Blur { radius: 1.0 }, Op::rotate_cw(), Op::Sharpen { amount: 0.5 }, Op::flip_v()];
        let start = Stage { image: img.clone(), restore_base: None };
        let done = replay(&start, Orientation::Normal, &ops).unwrap();
        assert_eq!(done.checkpoints.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![3, 4]);
        // geometry and tone alone leave none, and keep the image's depth
        let deep = ImageBuf::new(2, 1, PixelFormat::Rgba16, vec![0; 16]).unwrap();
        let plain = replay(&Stage { image: deep, restore_base: None }, Orientation::Rotate90, &[Op::flip_h()]).unwrap();
        assert!(plain.checkpoints.is_empty());
        assert_eq!((plain.end.image.width(), plain.end.image.format()), (1, PixelFormat::Rgba16));
        // no edits at all: the orientation alone
        let none = replay(&start, Orientation::Rotate90, &[]).unwrap();
        assert_eq!((none.end.image.width(), none.end.image.height()), (20, 24));
    }

    /// Trimming the transparent margin cuts the image from before the erasing to the same
    /// rectangle, so the restore brush still paints back the pixels that were there.
    #[test]
    fn the_restore_brush_still_lines_up_after_a_trim() {
        use std::sync::Arc;
        let img = subject(40, 32);
        let ops = [
            Op::RemoveBgBorder { tolerance: 12, feather: 0, decontaminate: false },
            Op::TrimAlpha { threshold: 8 },
            Op::Brush(Arc::new(crate::BrushStroke {
                kind: BrushKind::Erase,
                radius: 6.0,
                hardness: 1.0,
                points: vec![(10.0, 10.0)],
            })),
            Op::Brush(Arc::new(crate::BrushStroke {
                kind: BrushKind::Restore,
                radius: 9.0,
                hardness: 1.0,
                points: vec![(10.0, 10.0)],
            })),
        ];
        let (trimmed, base) = apply_ops_with_restore(&img, Orientation::Normal, &ops[..2]).unwrap();
        let base = base.expect("the trim keeps the restore base");
        assert!(trimmed.width() < 40 && (base.width(), base.height()) == (trimmed.width(), trimmed.height()));
        let erased = apply_ops(&img, Orientation::Normal, &ops[..3]).unwrap();
        assert_eq!(px(&erased, 10, 10)[3], 0);
        // erased and restored in full: the trimmed image again, pixel for pixel
        let restored = apply_ops(&img, Orientation::Normal, &ops).unwrap();
        assert_eq!(px(&restored, 10, 10), px(&trimmed, 10, 10));
        assert_eq!(px(&restored, 10, 10)[3], 255);
    }

    #[test]
    fn apply_ops_chains_cutout_restore_trim_and_filters() {
        use std::sync::Arc;
        let mut data = vec![255u8; 32 * 32 * 4];
        for y in 8..24 {
            for x in 8..24 {
                let o = (y * 32 + x) * 4;
                data[o..o + 4].copy_from_slice(&[200, 40, 60, 255]);
            }
        }
        let img = ImageBuf::new(32, 32, PixelFormat::Rgba8, data).unwrap();
        let ops = vec![
            Op::RemoveBgBorder { tolerance: 20, feather: 0, decontaminate: true },
            Op::Brush(Arc::new(crate::BrushStroke {
                kind: BrushKind::Restore,
                radius: 2.0,
                hardness: 1.0,
                points: vec![(1.0, 1.0)],
            })),
            Op::Sharpen { amount: 0.4 },
            Op::TrimAlpha { threshold: 0 },
        ];
        let out = apply_ops(&img, Orientation::Normal, &ops).unwrap();
        // Restoring (1,1) keeps top-left corner opaque while right/bottom margins are trimmed!
        assert!(out.width() < 32 && out.height() < 32, "trimmed margins: {}x{}", out.width(), out.height());
        assert_eq!(out.data()[3], 255, "restored pixel survived trim");
    }

    /// `apply_ops` (no checkpoints, restore base only when a later restore needs it),
    /// `apply_ops_with_restore`, and `replay` must agree bit for bit, including a restore brush
    /// after cutout/free-rotation/tone edits and restores that precede any eraser.
    #[test]
    fn apply_ops_variants_and_replay_agree_bit_for_bit() {
        use std::sync::Arc;
        let img = subject(96, 80);
        let stroke = |kind, points: &[(f32, f32)]| {
            Op::Brush(Arc::new(crate::BrushStroke { kind, radius: 6.0, hardness: 0.4, points: points.to_vec() }))
        };
        let stacks: Vec<Vec<Op>> = vec![
            // cutout + geometry/tone + brushes with no Restore brush anywhere
            vec![
                Op::RemoveBgBorder { tolerance: 12, feather: 1, decontaminate: true },
                Op::RotateFree { degrees: 2.5, auto_crop: false },
                Op::Orient(Orientation::Rotate90),
                Op::Resize { width: 70, height: 55 },
                Op::Adjust(Adjust { brightness: 0.1, contrast: 0.2, saturation: 0.2, ..Default::default() }),
                stroke(BrushKind::Erase, &[(8.0, 8.0), (30.0, 20.0)]),
                stroke(BrushKind::Mosaic { block: 8 }, &[(15.0, 10.0), (20.0, 25.0)]),
                stroke(BrushKind::Blur { radius: 2.5 }, &[(40.0, 30.0), (50.0, 35.0)]),
            ],
            // Restore after cutout + RotateFree + tone geometry; then more geometry after it
            vec![
                Op::RemoveBgBorder { tolerance: 12, feather: 1, decontaminate: true },
                Op::RotateFree { degrees: 2.0, auto_crop: false },
                Op::Adjust(Adjust { saturation: 0.2, brightness: 0.05, ..Default::default() }),
                stroke(BrushKind::Erase, &[(20.0, 20.0), (40.0, 30.0)]),
                stroke(BrushKind::Restore, &[(25.0, 22.0), (30.0, 28.0)]),
                Op::Orient(Orientation::FlipH),
                Op::Adjust(Adjust { gamma: 1.4, ..Default::default() }),
            ],
            // Restore before any eraser/cutout, then an eraser after the last restore
            vec![
                stroke(BrushKind::Restore, &[(10.0, 10.0), (20.0, 15.0)]),
                stroke(BrushKind::Erase, &[(12.0, 12.0), (18.0, 14.0)]),
                Op::RemoveBgBorder { tolerance: 12, feather: 0, decontaminate: false },
                stroke(BrushKind::Mosaic { block: 5 }, &[(20.0, 20.0)]),
            ],
            // multiple erases and restores in a row, interleaved with tile-boundary coordinates
            vec![
                stroke(BrushKind::Erase, &[(5.0, 5.0), (70.0, 60.0)]),
                stroke(BrushKind::Restore, &[(10.0, 10.0), (40.0, 30.0)]),
                Op::Blur { radius: 1.2 },
                stroke(BrushKind::Erase, &[(64.0, 64.0)]),
                stroke(BrushKind::Restore, &[(64.0, 64.0), (60.0, 50.0)]),
                Op::Sharpen { amount: 0.5 },
                stroke(BrushKind::Blur { radius: 2.0 }, &[(30.0, 30.0), (35.0, 35.0)]),
            ],
        ];
        let start = |img: &ImageBuf| Stage { image: img.clone(), restore_base: None };
        for exif in [Orientation::Normal, Orientation::Rotate90] {
            for (n, ops) in stacks.iter().enumerate() {
                let plain = apply_ops(&img, exif, ops).unwrap();
                let (with_image, with_base) = apply_ops_with_restore(&img, exif, ops).unwrap();
                let replayed = replay(&start(&img), exif, ops).unwrap();
                assert!(plain.data() == with_image.data(), "stack {n} exif {exif:?}: apply_ops differs");
                assert!(plain.data() == replayed.end.image.data(), "stack {n} exif {exif:?}: replay differs");
                let pixels = |b: &Option<ImageBuf>| b.as_ref().map(|i| (i.width(), i.height(), i.data().to_vec()));
                assert_eq!(
                    pixels(&with_base),
                    pixels(&replayed.end.restore_base),
                    "stack {n} exif {exif:?}: restore base differs"
                );
            }
        }
    }

    /// Restoring pixels after a cutout, free rotation and tone edit must still use the transformed
    /// pre-erase image, while skipping the unused restore base must not change any output pixel.
    #[test]
    fn restore_after_cutout_rotate_and_adjust_matches_the_reference() {
        use std::sync::Arc;
        let img = subject(128, 96);
        let ops = vec![
            Op::RemoveBgBorder { tolerance: 12, feather: 1, decontaminate: true },
            Op::RotateFree { degrees: 3.0, auto_crop: false },
            Op::Adjust(Adjust { saturation: 0.25, brightness: 0.05, gamma: 1.1, ..Default::default() }),
            Op::Brush(Arc::new(crate::BrushStroke {
                kind: BrushKind::Erase,
                radius: 12.0,
                hardness: 0.8,
                points: vec![(30.0, 30.0), (70.0, 50.0)],
            })),
            Op::Brush(Arc::new(crate::BrushStroke {
                kind: BrushKind::Restore,
                radius: 14.0,
                hardness: 0.7,
                points: vec![(35.0, 32.0), (65.0, 48.0)],
            })),
        ];
        let plain = apply_ops(&img, Orientation::Normal, &ops).unwrap();
        let (with_image, with_base) = apply_ops_with_restore(&img, Orientation::Normal, &ops).unwrap();
        let reference = replay(&Stage { image: img.clone(), restore_base: None }, Orientation::Normal, &ops).unwrap();
        assert!(plain.data() == with_image.data());
        assert!(plain.data() == reference.end.image.data());
        assert!(with_base.is_some(), "a restore brush needs the restore base");
        assert_eq!(
            with_base.as_ref().map(|b| b.data().to_vec()),
            reference.end.restore_base.as_ref().map(|b| b.data().to_vec())
        );
    }

    /// Checkpoints keep the pixels from before an in-place stroke: a later stroke never mutates
    /// a state saved for undo/resume, and continuing from every checkpoint matches a full replay.
    #[test]
    fn replay_checkpoints_are_unchanged_by_in_place_strokes() {
        use std::sync::Arc;
        let img = subject(80, 64);
        let ops = vec![
            Op::Brush(Arc::new(crate::BrushStroke {
                kind: BrushKind::Erase,
                radius: 8.0,
                hardness: 0.7,
                points: vec![(20.0, 20.0), (50.0, 30.0)],
            })),
            Op::Brush(Arc::new(crate::BrushStroke {
                kind: BrushKind::Erase,
                radius: 8.0,
                hardness: 0.7,
                points: vec![(40.0, 40.0), (60.0, 50.0)],
            })),
            Op::Brush(Arc::new(crate::BrushStroke {
                kind: BrushKind::Restore,
                radius: 8.0,
                hardness: 0.7,
                points: vec![(20.0, 20.0)],
            })),
        ];
        let start = Stage { image: img.clone(), restore_base: None };
        let done = replay(&start, Orientation::Normal, &ops).unwrap();
        // only the last pixel-level edit's surroundings are kept: before and after the restore
        assert_eq!(done.checkpoints.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![2, 3]);
        let before_last = replay(&start, Orientation::Normal, &ops[..2]).unwrap().end.image;
        assert!(done.checkpoints[0].1.image.data() == before_last.data());
        assert!(done.checkpoints[1].1.image.data() == done.end.image.data());
        // the saved state before the last stroke still has its pixels after the stroke is replayed
        assert!(done.checkpoints[0].1.image.data() != done.end.image.data());
        let pixels = |i: &ImageBuf| (i.width(), i.height(), i.data().to_vec());
        assert_eq!(pixels(&done.checkpoints[0].1.image), pixels(&before_last));
        for (done_n, stage) in done.checkpoints.iter().cloned().chain([(ops.len(), done.end)]) {
            for target in done_n..=ops.len() {
                if !resumable(&ops[..target], done_n) {
                    continue;
                }
                let resumed = replay(&stage, Orientation::Normal, &ops[done_n..target]).unwrap();
                let direct = replay(&start, Orientation::Normal, &ops[..target]).unwrap();
                let pixels = |i: &ImageBuf| (i.width(), i.height(), i.data().to_vec());
                assert!(pixels(&resumed.end.image) == pixels(&direct.end.image));
                assert_eq!(resumed.end.restore_base.as_ref().map(pixels), direct.end.restore_base.as_ref().map(pixels));
            }
        }
    }

    /// The owned replay path used by export mutates a unique image in place for a brush stack
    /// with no copy, while producing the same pixels as `apply_ops`.
    #[test]
    fn apply_ops_owned_reuses_a_unique_buffer_and_matches_apply_ops() {
        use std::sync::Arc;
        let ops = vec![
            Op::Brush(Arc::new(crate::BrushStroke {
                kind: BrushKind::Erase,
                radius: 8.0,
                hardness: 0.5,
                points: vec![(10.0, 10.0), (40.0, 25.0)],
            })),
            Op::Brush(Arc::new(crate::BrushStroke {
                kind: BrushKind::Mosaic { block: 6 },
                radius: 9.0,
                hardness: 0.5,
                points: vec![(20.0, 20.0)],
            })),
            Op::Brush(Arc::new(crate::BrushStroke {
                kind: BrushKind::Blur { radius: 2.0 },
                radius: 9.0,
                hardness: 0.5,
                points: vec![(30.0, 30.0), (50.0, 40.0)],
            })),
        ];
        let img = subject(80, 64);
        let expected = apply_ops(&img, Orientation::Normal, &ops).unwrap();
        let ptr = img.data().as_ptr();
        let out = apply_ops_owned(img, Orientation::Normal, &ops).unwrap();
        assert_eq!(out.data().as_ptr(), ptr, "unique image must be edited in place");
        assert!(out.data() == expected.data(), "owned path pixels differ from apply_ops");

        // a shared image is copied once and never mutated behind the other owner
        let shared_img = subject(80, 64);
        let before = shared_img.data().to_vec();
        let other = shared_img.clone();
        let out = apply_ops_owned(shared_img, Orientation::Normal, &ops).unwrap();
        assert!(out.data() != before.as_slice());
        assert!(other.data() == before.as_slice());
        assert!(out.data() == expected.data());
    }
}

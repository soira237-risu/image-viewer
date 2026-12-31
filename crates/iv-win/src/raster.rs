//! CPU renderer: draws pages of an image into a BGRA frame that GDI can blit.
//!
//! Only the part of a page that is on screen is touched: that region of the stored pixels (plus
//! the few pixels the filter reaches) is cut out with a sub-pixel crop and resampled straight to
//! its on-screen size (SIMD, multi-threaded `fast_image_resize`), then written to the frame
//! through the page's orientation (a D4 transform, so it is an index remap), with tone
//! adjustments (a lookup table), the transparency checkerboard and the selection dimming applied
//! per pixel. The image itself is never copied, rotated or converted as a whole, so drawing
//! costs memory and time on the order of the window size, not the image size:
//!
//! - An image shown at half its size or less is resampled from a box-filtered copy at 1/2,
//!   1/4 … of its size (a mip level), so fitting a 50-megapixel photo reads a few megapixels,
//!   not fifty. A picture keeps only the level it is being drawn from (a quarter of its memory
//!   at most, 1/16 when shown at a quarter of its size or less, none above half its size) and
//!   builds it on first use.
//! - Alpha is premultiplied only over the region being resampled.
//! - While the frame is told an overlay may change ([`Frame::keep_resampled`]: a selection is
//!   being made, the edit panel is open), the resampled region is kept, and a redraw that only
//!   changes what is applied after resampling (selection, tone sliders, background) reuses it.
//!   Otherwise it and the resampler's scratch are freed after each redraw.
//!
//! For an HDR screen ([`Frame::set_hdr`]) the frame also keeps a layer of scRGB pixels (linear
//! half floats, 1.0 = 80 nits) where pages with an [`HdrGain`] are drawn with their highlights:
//! the 8-bit pixels' light times their gain, fitted to the screen's headroom. Everything else on
//! the HDR screen is the 8-bit frame at the SDR white level ([`Frame::scrgb_into`]).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use fast_image_resize::images::{CroppedImage, Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use iv_core::{HdrGain, ImageBuf, PixelFormat, ToneCurve, srgb_decode};
use iv_ops::{Adjust, ToneTable};
use rayon::prelude::*;

use crate::view::ScreenRect;

/// Thread pool the UI thread's own parallel work runs on (drawing, HDR conversion, picture
/// conversion). It is separate from rayon's global pool, where background jobs (saving, batch
/// conversion, decoding, edits) run, so a redraw never waits behind a long background task.
///
/// Its workers run above normal priority: their work is a few milliseconds per redraw, and it has
/// to win against background jobs when there are more runnable threads than cores. The global pool
/// keeps its normal priority on purpose: it also decodes the picture being opened, and below normal
/// priority another busy program would starve that for seconds.
fn ui_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .thread_name(|i| format!("ui-draw-{i}"))
            .start_handler(|_| raise_drawing_priority())
            .build()
            .expect("build the UI drawing pool")
    })
}

fn raise_drawing_priority() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
        // a refusal only leaves the thread at normal priority
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }
    }
}

/// Runs pure CPU work of the UI thread on its own pool, so rayon splits it there rather than
/// on the global pool background jobs use. The closure runs on a pool thread, so it must not
/// touch window handles or other thread-bound objects.
pub(crate) fn on_ui_pool<R: Send>(work: impl FnOnce() -> R + Send) -> R {
    ui_pool().install(work)
}

/// Checkerboard behind transparent pixels: cell size and the two greys (sRGB).
const CHECKER_CELL: usize = 8;
const CHECKER: [[u8; 3]; 2] = [[118, 118, 118], [149, 149, 149]];
/// Outside a selection, light is scaled by this factor (in linear light).
const SELECTION_DIM: f64 = 0.35;
/// Smallest mip level is 1/2^MAX_LEVEL of the picture.
const MAX_LEVEL: u32 = 8;

/// Window-sized pixels, one `0x00RRGGBB` word per pixel (a top-down 32-bit DIB), and, while
/// asked to, what the last redraw resampled, for the next one to reuse.
#[derive(Default)]
pub struct Frame {
    width: u32,
    height: u32,
    pixels: Vec<u32>,
    resizer: Resizer,
    /// Keep resampled regions (and the resampler's scratch) between redraws.
    keep: bool,
    /// Resampled regions of the pages drawn last, at most one per page.
    resampled: Vec<Resampled>,
    /// The scRGB layer drawn for an HDR screen.
    hdr: Option<HdrLayer>,
}

/// How an HDR screen shows light, in multiples of SDR white and in scRGB.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HdrTarget {
    /// The brightest the screen shows, in multiples of SDR white (above 1).
    pub headroom: f32,
    /// SDR white in scRGB (its luminance / 80 nits): where 8-bit white lands.
    pub sdr_white: f32,
}

/// Pixels of pages drawn with their highlights for an HDR screen: scRGB half floats, alpha 0
/// where the 8-bit frame shows instead.
struct HdrLayer {
    target: HdrTarget,
    pixels: Vec<[u16; 4]>,
}

/// Half-float 1.0.
const F16_ONE: u16 = 0x3c00;

/// Largest number of pixels a frame buffer keeps its allocation past (see [`resize_buffer`]).
const MAX_KEPT_PIXELS: usize = 16 * 1024 * 1024;

trait FramePixel: Copy + Send + Sync {
    fn zeroed(len: usize) -> Vec<Self>;
    fn fill(slice: &mut [Self], value: Self);
}

impl FramePixel for u32 {
    fn zeroed(len: usize) -> Vec<Self> {
        vec![0; len]
    }

    fn fill(slice: &mut [Self], value: Self) {
        slice.fill(value);
    }
}

impl FramePixel for [u16; 4] {
    fn zeroed(len: usize) -> Vec<Self> {
        vec![[0; 4]; len]
    }

    fn fill(slice: &mut [Self], value: Self) {
        slice.fill(value);
    }
}

/// Resizes `buf` to `len` while keeping its allocation for the next resize (live window drags
/// change the size by a pixel at a time, so reallocating would page-fault the whole frame each
/// step). A buffer far larger than it needs is released so idle memory does not stay bloated.
fn resize_buffer<T: FramePixel + Default>(buf: &mut Vec<T>, len: usize) {
    if len > buf.capacity() {
        // contents are undefined until the next render, so the old pixels need not be copied
        *buf = T::zeroed(len);
        return;
    }
    if buf.len() < len {
        buf.resize(len, T::default());
    } else {
        buf.truncate(len);
    }
    if buf.capacity() > len.saturating_mul(4) && buf.capacity() > MAX_KEPT_PIXELS {
        buf.shrink_to_fit();
    }
}

impl Frame {
    pub fn new(width: u32, height: u32) -> Self {
        let mut f = Self::default();
        f.resize(width, height);
        f
    }

    /// Resizes the frame; contents are undefined until the next [`render`].
    pub fn resize(&mut self, width: u32, height: u32) {
        let (width, height) = (width.max(1), height.max(1));
        if (width, height) != (self.width, self.height) {
            self.width = width;
            self.height = height;
            let len = width as usize * height as usize;
            resize_buffer(&mut self.pixels, len);
            if let Some(l) = &mut self.hdr {
                resize_buffer(&mut l.pixels, len);
            }
        }
    }

    /// Draws pages that have an [`HdrGain`] for an HDR screen too (`Some`), or only in 8 bits
    /// (`None`, which frees the layer). Returns whether this changed anything.
    pub fn set_hdr(&mut self, target: Option<HdrTarget>) -> bool {
        if self.hdr.as_ref().map(|l| l.target) == target {
            return false;
        }
        self.hdr = target.map(|target| HdrLayer { target, pixels: vec![[0; 4]; self.pixels.len()] });
        // regions resampled without gains are of no use now, nor the other way round
        self.resampled.clear();
        true
    }

    /// The HDR screen this frame is drawn for, if any.
    pub fn hdr(&self) -> Option<HdrTarget> {
        self.hdr.as_ref().map(|l| l.target)
    }

    /// Rows `rows` of the frame as scRGB half floats, one after another in `out` (`width` pixels
    /// each): the HDR layer where pages were drawn with their highlights, elsewhere the 8-bit
    /// pixels at SDR white. Without an HDR target, SDR white is scRGB 1.0.
    pub fn scrgb_into(&self, rows: std::ops::Range<usize>, out: &mut [[u16; 4]]) {
        on_ui_pool(|| self.scrgb_into_inner(rows, out));
    }

    fn scrgb_into_inner(&self, rows: std::ops::Range<usize>, out: &mut [[u16; 4]]) {
        let w = self.width as usize;
        assert!(rows.end <= self.height as usize && out.len() == rows.len() * w, "one output row per row");
        let (first, last) = (rows.start * w, rows.end * w);
        let white = self.hdr().map_or(1.0, |t| t.sdr_white);
        let lut: [u16; 256] = std::array::from_fn(|v| f16_bits(srgb_decode(v as f32 / 255.0) * white));
        let sdr =
            |p: u32| [lut[(p >> 16 & 0xff) as usize], lut[(p >> 8 & 0xff) as usize], lut[(p & 0xff) as usize], F16_ONE];
        let out = out.par_chunks_mut(w);
        let pixels = &self.pixels[first..last];
        match &self.hdr {
            Some(l) => {
                out.zip(pixels.par_chunks(w)).zip(l.pixels[first..last].par_chunks(w)).for_each(|((o, row), hrow)| {
                    for ((o, &p), h) in o.iter_mut().zip(row).zip(hrow) {
                        *o = if h[3] != 0 { *h } else { sdr(p) };
                    }
                })
            }
            None => out.zip(pixels.par_chunks(w)).for_each(|(o, row)| {
                for (o, &p) in o.iter_mut().zip(row) {
                    *o = sdr(p);
                }
            }),
        }
    }

    /// Whether the next redraws are likely to change only what is drawn after resampling (a
    /// selection being dragged, tone sliders, settings): then the resampled regions (up to the
    /// window's size in memory) are kept for them to reuse. Off, they are freed after each
    /// redraw, so an idle viewer holds no more than the frame.
    pub fn keep_resampled(&mut self, keep: bool) {
        self.keep = keep;
        if !keep {
            self.release();
        }
    }

    fn release(&mut self) {
        self.resampled = Vec::new();
        self.resizer.reset_internal_buffers();
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    /// Mutable access to the 8-bit frame pixels and (when active) the HDR scRGB overlay layer,
    /// for CPU overlays drawn on top of the rendered image.
    pub fn buffers_mut(&mut self) -> (&mut [u32], Option<&mut [[u16; 4]]>) {
        (&mut self.pixels, self.hdr.as_mut().map(|l| l.pixels.as_mut_slice()))
    }

    /// The sRGB colour at (x, y).
    pub fn rgb(&self, x: u32, y: u32) -> [u8; 3] {
        let p = self.pixels[(y * self.width + x) as usize];
        [(p >> 16) as u8, (p >> 8) as u8, p as u8]
    }
}

/// An image ready to draw: RGBA8 stored pixels (sharing the decoded buffer when it already is
/// RGBA8, which is what the pipeline delivers).
#[derive(Clone)]
pub struct Picture {
    image: ImageBuf,
    has_alpha: bool,
    /// How much brighter than the 8-bit pixels the image is (float images).
    gain: Option<HdrGain>,
    /// Tells pictures apart for the resampling cache; clones share it (and the pixels).
    id: u64,
    /// The mip level last drawn from, shared by clones.
    level: Arc<Mutex<Option<Level>>>,
}

/// The picture box-filtered to 1/2^k of its size, and its gains when they were asked for.
struct Level {
    k: u32,
    image: ImageBuf,
    gain: Option<HdrGain>,
}

/// A number no other picture has (see [`Picture::id`]).
fn next_picture_id() -> u64 {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

impl Picture {
    pub fn new(img: &ImageBuf, has_alpha: bool) -> Self {
        Self::with_gain(img, has_alpha, None)
    }

    /// A picture whose highlights an HDR screen can show: `img` is the image mapped for an SDR
    /// screen and `gain` how much each pixel was darkened (ignored unless it matches in size).
    pub fn with_gain(img: &ImageBuf, has_alpha: bool, gain: Option<&HdrGain>) -> Self {
        on_ui_pool(|| Self::with_gain_inner(img, has_alpha, gain))
    }

    fn with_gain_inner(img: &ImageBuf, has_alpha: bool, gain: Option<&HdrGain>) -> Self {
        let image = match img.format() {
            PixelFormat::Rgba8 => img.clone(),
            _ => ImageBuf::new(img.width(), img.height(), PixelFormat::Rgba8, img.to_rgba8().into_owned())
                .expect("RGBA8 conversion keeps the dimensions"),
        };
        let gain = gain.filter(|g| (g.width(), g.height()) == (img.width(), img.height())).cloned();
        Self { image, has_alpha, gain, id: next_picture_id(), level: Default::default() }
    }

    /// Whether the picture is drawn as one that may have transparent pixels.
    pub fn has_alpha(&self) -> bool {
        self.has_alpha
    }

    /// Whether an HDR screen shows this picture brighter than its 8-bit pixels.
    pub fn has_gain(&self) -> bool {
        self.gain.is_some()
    }

    pub fn size(&self) -> (u32, u32) {
        (self.image.width(), self.image.height())
    }

    /// The picture's pixels (`Rgba8`), shared with it.
    pub fn image(&self) -> &ImageBuf {
        &self.image
    }

    /// Lets `paint` change the picture's pixels in place: what a brush does between redraws
    /// without copying the image (it is copied first only while something else shares its
    /// pixels). Afterwards it counts as a new picture: nothing resampled from the old pixels is
    /// drawn again.
    pub fn repaint(&mut self, paint: impl FnOnce(&mut [u8])) {
        paint(self.image.data_mut());
        self.id = next_picture_id();
        self.level = Default::default();
    }

    /// The picture at 1/2^k of its size (k = 0: the picture itself). Built from the level kept
    /// when that one is larger, else from the picture; then kept instead of it. Drawing the
    /// picture itself frees the kept level.
    /// With `gain`, the picture's gains at that size as well (when it has any).
    fn level(&self, k: u32, gain: bool) -> (ImageBuf, Option<HdrGain>) {
        let gain = if gain { self.gain.as_ref() } else { None };
        let mut kept = self.level.lock().unwrap_or_else(|e| e.into_inner());
        if k == 0 {
            *kept = None;
            return (self.image.clone(), gain.cloned());
        }
        let kept_level = kept.take().filter(|l| l.k <= k);
        let (mut at, mut img) = kept_level.as_ref().map_or((0, self.image.clone()), |l| (l.k, l.image.clone()));
        while at < k {
            img = half(&img, self.has_alpha);
            at += 1;
        }
        let gain = gain.map(|g| {
            let (mut at, mut g) = match kept_level.as_ref().and_then(|l| Some((l.k, l.gain.clone()?))) {
                Some(found) => found,
                None => (0, g.clone()),
            };
            while at < k {
                g = half_gain(&g);
                at += 1;
            }
            g
        });
        *kept = Some(Level { k, image: img.clone(), gain: gain.clone() });
        (img, gain)
    }
}

/// `img` box-filtered to half its size (rounded up; an odd last row or column averages fewer
/// pixels). With alpha, colours are weighted by it, so transparent pixels do not darken edges.
fn half(img: &ImageBuf, alpha: bool) -> ImageBuf {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let (hw, hh) = (w.div_ceil(2), h.div_ceil(2));
    let src = img.data();
    let mut out = vec![0u8; hw * hh * 4];
    let pairs = w / 2;
    let odd_col = w % 2 == 1;
    if !alpha {
        out.par_chunks_mut(hw * 4).enumerate().for_each(|(y, row)| {
            let y0 = 2 * y;
            let y1 = (y0 + 1).min(h - 1);
            let row0 = &src[y0 * w * 4..(y0 + 1) * w * 4];
            let row1 = &src[y1 * w * 4..(y1 + 1) * w * 4];
            for x in 0..pairs {
                let base = x * 8;
                let (p00, p01) = (&row0[base..base + 4], &row0[base + 4..base + 8]);
                let (p10, p11) = (&row1[base..base + 4], &row1[base + 4..base + 8]);
                let dst = &mut row[x * 4..x * 4 + 4];
                for c in 0..4 {
                    let sum = p00[c] as u32 + p01[c] as u32 + p10[c] as u32 + p11[c] as u32;
                    dst[c] = ((sum + 2) >> 2) as u8;
                }
            }
            if odd_col {
                let last = w - 1;
                let (p00, p10) = (&row0[last * 4..last * 4 + 4], &row1[last * 4..last * 4 + 4]);
                let dst = &mut row[pairs * 4..pairs * 4 + 4];
                for c in 0..4 {
                    let sum = 2 * (p00[c] as u32 + p10[c] as u32);
                    dst[c] = ((sum + 2) >> 2) as u8;
                }
            }
        });
    } else {
        out.par_chunks_mut(hw * 4).enumerate().for_each(|(y, row)| {
            let y0 = 2 * y;
            let y1 = (y0 + 1).min(h - 1);
            let row0 = &src[y0 * w * 4..(y0 + 1) * w * 4];
            let row1 = &src[y1 * w * 4..(y1 + 1) * w * 4];
            for x in 0..pairs {
                let base = x * 8;
                let (p00, p01) = (&row0[base..base + 4], &row0[base + 4..base + 8]);
                let (p10, p11) = (&row1[base..base + 4], &row1[base + 4..base + 8]);
                let dst = &mut row[x * 4..x * 4 + 4];
                let (a00, a01, a10, a11) = (p00[3] as u32, p01[3] as u32, p10[3] as u32, p11[3] as u32);
                let weight = a00 + a01 + a10 + a11;
                if weight == 0 {
                    dst.fill(0);
                } else if weight == 1020 {
                    // all four pixels opaque: the weighted mean is the plain mean
                    for c in 0..3 {
                        let sum = p00[c] as u32 + p01[c] as u32 + p10[c] as u32 + p11[c] as u32;
                        dst[c] = ((sum + 2) >> 2) as u8;
                    }
                    dst[3] = 255;
                } else {
                    let half = weight / 2;
                    for c in 0..3 {
                        let sum = p00[c] as u32 * a00 + p01[c] as u32 * a01 + p10[c] as u32 * a10 + p11[c] as u32 * a11;
                        dst[c] = ((sum + half) / weight) as u8;
                    }
                    dst[3] = ((weight + 2) >> 2) as u8;
                }
            }
            if odd_col {
                let last = w - 1;
                let (p00, p10) = (&row0[last * 4..last * 4 + 4], &row1[last * 4..last * 4 + 4]);
                let dst = &mut row[pairs * 4..pairs * 4 + 4];
                let (a00, a10) = (p00[3] as u32, p10[3] as u32);
                let weight = 2 * (a00 + a10);
                if weight == 0 {
                    dst.fill(0);
                } else if weight == 1020 {
                    for c in 0..3 {
                        let sum = 2 * (p00[c] as u32 + p10[c] as u32);
                        dst[c] = ((sum + 2) >> 2) as u8;
                    }
                    dst[3] = 255;
                } else {
                    let half = weight / 2;
                    for c in 0..3 {
                        let sum = 2 * (p00[c] as u32 * a00 + p10[c] as u32 * a10);
                        dst[c] = ((sum + half) / weight) as u8;
                    }
                    dst[3] = ((weight + 2) >> 2) as u8;
                }
            }
        });
    }
    ImageBuf::new(hw as u32, hh as u32, PixelFormat::Rgba8, out).expect("size matches")
}

/// `gain` averaged to half its size, like [`half`] (in stops, so the average is geometric).
fn half_gain(gain: &HdrGain) -> HdrGain {
    let (w, h) = (gain.width() as usize, gain.height() as usize);
    let (hw, hh) = (w.div_ceil(2), h.div_ceil(2));
    let src = gain.data();
    let mut out = vec![0u16; hw * hh];
    out.par_chunks_mut(hw).enumerate().for_each(|(y, row)| {
        let rows = [2 * y, (2 * y + 1).min(h - 1)];
        for (x, o) in row.iter_mut().enumerate() {
            let cols = [2 * x, (2 * x + 1).min(w - 1)];
            let sum: u32 = rows.iter().flat_map(|&sy| cols.map(|sx| src[sy * w + sx] as u32)).sum();
            *o = ((sum + 2) / 4) as u16;
        }
    });
    HdrGain::new(hw as u32, hh as u32, gain.peak(), out).expect("size matches")
}

/// Which mip level to resample from at `scale` screen pixels per stored pixel: the smallest one
/// that still has at least as many pixels as the screen region (so it is only ever shrunk).
fn level_for(scale: f64, (w, h): (u32, u32)) -> u32 {
    let mut k = 0;
    while k < MAX_LEVEL && scale * f64::from(1u32 << (k + 1)) <= 1.0 && (w >> (k + 1)) >= 1 && (h >> (k + 1)) >= 1 {
        k += 1;
    }
    k
}

/// The integer span of a source of `size` pixels that resampling `[c0, c1)` to `out` pixels
/// reads: the region plus the bilinear filter's reach (one source pixel, widened by the
/// reduction factor), clipped to the source. Returns (start, length).
fn source_window(c0: f64, c1: f64, out: usize, size: u32) -> (u32, u32) {
    let reach = ((c1 - c0) / out as f64).max(1.0).ceil() as i64 + 1;
    let lo = (c0.floor() as i64 - reach).clamp(0, size as i64 - 1);
    let hi = (c1.ceil() as i64 + reach).clamp(lo + 1, size as i64);
    (lo as u32, (hi - lo) as u32)
}

/// `v`, or the whole number it is within rounding noise of (view arithmetic lands 100 % views
/// on whole pixels up to such noise; an exact crop is copied instead of interpolated).
fn snap(v: f64) -> f64 {
    let r = v.round();
    if (v - r).abs() < 1e-6 { r } else { v }
}

/// One page's resampled region and what it was resampled from.
struct Resampled {
    key: ResampleKey,
    /// `size.0 × size.1` RGBA8 pixels.
    pixels: Vec<u8>,
    /// Their gains (`size.0 × size.1`), when the page is drawn for an HDR screen; else empty.
    gains: Vec<u16>,
}

#[derive(Clone, Copy, PartialEq)]
struct ResampleKey {
    picture: u64,
    level: u32,
    /// Crop in the level's pixels, as bits (compared exactly).
    crop: [u64; 4],
    size: (usize, usize),
    nearest: bool,
    alpha: bool,
    gain: bool,
}

/// One image placed on screen.
pub struct Page<'a> {
    pub picture: &'a Picture,
    /// Shown UV (0..1 over the page) → stored UV: `[a b c; d e f]` with a D4 linear part
    /// (`iv_ops::Geometry::display_to_stored_uv`).
    pub uv: [[f64; 3]; 2],
    /// Tone adjustments, in order (the same function saving applies).
    pub adjusts: &'a [Adjust],
    /// Where the whole page lands, in frame pixels (may extend past the frame).
    pub dest: ScreenRect,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    pub background: [u8; 3],
    /// At or above this many screen pixels per image pixel, pixels are drawn as sharp squares.
    pub nearest_above_zoom: f64,
}

impl Default for Style {
    fn default() -> Self {
        Self { background: [26, 26, 28], nearest_above_zoom: 3.0 }
    }
}

fn pack([r, g, b]: [u8; 3]) -> u32 {
    (r as u32) << 16 | (g as u32) << 8 | b as u32
}

/// sRGB value → the same value with its light scaled by [`SELECTION_DIM`].
fn dim_table() -> &'static [u8; 256] {
    static TABLE: OnceLock<[u8; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let decode = |c: f64| if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) };
        let encode = |c: f64| if c <= 0.0031308 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
        std::array::from_fn(|i| (encode(decode(i as f64 / 255.0) * SELECTION_DIM) * 255.0).round() as u8)
    })
}

/// Above this many pixels a background fill is split across rayon threads; tiny frames stay
/// sequential so starting work costs nothing.
const PARALLEL_FILL_THRESHOLD: usize = 1 << 16;

/// Fills `buf` with `value`, in parallel for a large enough buffer.
fn fill_all<T: FramePixel>(buf: &mut [T], value: T) {
    if buf.len() >= PARALLEL_FILL_THRESHOLD && rayon::current_num_threads() > 1 {
        let chunk = (buf.len() / (rayon::current_num_threads() * 4)).max(16 * 1024);
        buf.par_chunks_mut(chunk).for_each(|chunk| T::fill(chunk, value));
    } else {
        T::fill(buf, value);
    }
}

/// Fills `buf` with `value` except in the rectangles in `covered` (`(x0, y0, x1, y1)`), which
/// the pages drawn afterwards overwrite completely (including translucent pixels, which get the
/// checkerboard or the page colour). This is the same result as filling everything first, but a
/// full-bleed page leaves no background pixels to write.
fn fill_uncovered<T: FramePixel>(
    buf: &mut [T],
    width: usize,
    height: usize,
    value: T,
    covered: &[(usize, usize, usize, usize)],
) {
    debug_assert_eq!(buf.len(), width * height);
    if buf.is_empty() {
        return;
    }
    if covered.is_empty() {
        fill_all(buf, value);
        return;
    }
    // a single page covering the whole frame leaves nothing to fill
    if covered.iter().any(|&(x0, y0, x1, y1)| x0 == 0 && y0 == 0 && x1 >= width && y1 >= height) {
        return;
    }
    let mut row_offsets = Vec::with_capacity(height + 1);
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut intervals: Vec<(usize, usize)> = Vec::with_capacity(covered.len());
    for y in 0..height {
        row_offsets.push(spans.len());
        intervals.clear();
        for &(cx0, cy0, cx1, cy1) in covered {
            if y >= cy0 && y < cy1 && cx0 < cx1 {
                intervals.push((cx0.min(width), cx1.min(width)));
            }
        }
        intervals.sort_unstable();
        let mut x = 0;
        for &(a, b) in &intervals {
            if a > x {
                spans.push((x, a));
            }
            if b > x {
                x = b;
            }
        }
        if x < width {
            spans.push((x, width));
        }
    }
    row_offsets.push(spans.len());
    if spans.is_empty() {
        return;
    }
    if buf.len() >= PARALLEL_FILL_THRESHOLD && rayon::current_num_threads() > 1 {
        buf.par_chunks_mut(width).enumerate().for_each(|(y, row)| {
            for &(a, b) in &spans[row_offsets[y]..row_offsets[y + 1]] {
                T::fill(&mut row[a..b], value);
            }
        });
    } else {
        for (y, row) in buf.chunks_mut(width).enumerate() {
            for &(a, b) in &spans[row_offsets[y]..row_offsets[y + 1]] {
                T::fill(&mut row[a..b], value);
            }
        }
    }
}

/// The visible part of a page in the frame, and the stored-pixel rectangle it reads. `None` when
/// the page is off screen or maps to no stored pixels.
#[derive(Clone, Copy)]
struct PageSpan {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    s0: f64,
    s1: f64,
    t0: f64,
    t1: f64,
}

fn page_span(page: &Page<'_>, frame_w: u32, frame_h: u32) -> Option<PageSpan> {
    let d = page.dest;
    if !(d.width > 0.0 && d.height > 0.0) {
        return None;
    }
    let (x0, x1) = pixel_span(d.x, d.width, frame_w);
    let (y0, y1) = pixel_span(d.y, d.height, frame_h);
    if x0 == x1 || y0 == y1 {
        return None;
    }

    // the visible part of the page, in page UV, mapped to a stored-pixel rectangle
    let u = ((x0 as f64 - d.x) / d.width, (x1 as f64 - d.x) / d.width);
    let v = ((y0 as f64 - d.y) / d.height, (y1 as f64 - d.y) / d.height);
    let m = page.uv;
    let map = |u: f64, v: f64| (m[0][0] * u + m[0][1] * v + m[0][2], m[1][0] * u + m[1][1] * v + m[1][2]);
    let (a, b) = (map(u.0, v.0), map(u.1, v.1));
    let (sw, sh) = page.picture.size();
    let (sw_f, sh_f) = (sw as f64, sh as f64);
    let s0 = snap(a.0.min(b.0) * sw_f).clamp(0.0, sw_f);
    let s1 = snap(a.0.max(b.0) * sw_f).clamp(s0, sw_f);
    let t0 = snap(a.1.min(b.1) * sh_f).clamp(0.0, sh_f);
    let t1 = snap(a.1.max(b.1) * sh_f).clamp(t0, sh_f);
    if s1 - s0 <= 0.0 || t1 - t0 <= 0.0 {
        return None;
    }
    Some(PageSpan { x0, y0, x1, y1, s0, s1, t0, t1 })
}

/// Fills `frame` with the background and draws `pages` over it. Outside `selection`, page
/// pixels are dimmed.
pub fn render(frame: &mut Frame, pages: &[Page<'_>], selection: Option<ScreenRect>, style: &Style) {
    on_ui_pool(|| render_inner(frame, pages, selection, style));
}

fn render_inner(frame: &mut Frame, pages: &[Page<'_>], selection: Option<ScreenRect>, style: &Style) {
    let mut spans = Vec::with_capacity(pages.len());
    let mut covered = Vec::with_capacity(pages.len());
    let mut hdr_covered = Vec::new();
    for page in pages {
        let span = page_span(page, frame.width, frame.height);
        if let Some(s) = span {
            let rect = (s.x0, s.y0, s.x1, s.y1);
            covered.push(rect);
            if frame.hdr.is_some() && page.picture.has_gain() {
                hdr_covered.push(rect);
            }
        }
        spans.push(span);
    }
    fill_uncovered(&mut frame.pixels, frame.width as usize, frame.height as usize, pack(style.background), &covered);
    if let Some(l) = &mut frame.hdr {
        fill_uncovered(&mut l.pixels, frame.width as usize, frame.height as usize, [0; 4], &hdr_covered);
    }
    let mut previous = std::mem::take(&mut frame.resampled);
    for (i, page) in pages.iter().enumerate() {
        let last = i + 1 == pages.len();
        if let Some(r) = draw_page(frame, &mut previous, page, spans[i], last, selection, style) {
            frame.resampled.push(r);
        }
    }
    if !frame.keep {
        frame.release();
    }
}

/// A line of text to draw over the image, rasterised by the platform: how much each pixel is
/// covered by the glyphs (0 none, 255 fully), row by row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Label {
    pub width: u32,
    pub height: u32,
    pub coverage: Vec<u8>,
}

/// A piece of a line of text rasterised on its own: its glyphs drawn `pad` pixels in from the
/// left of `ink`, which leaves that much room on both sides for glyphs that reach past their
/// cells, and `advance`, how far the next piece starts after this one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Piece {
    pub ink: Label,
    pub pad: u32,
    pub advance: u32,
}

impl Label {
    /// `pieces` set one after another, each `advance` after the one before, as the line they
    /// make looks rasterised at once (GDI places glyphs at whole-pixel advances, without
    /// kerning): ink reaching into a neighbour's cell is laid over it as overlapping glyphs are,
    /// each covering what the others leave uncovered, and what reaches past either end of the
    /// line is cut off. Pieces in one font share a height; a shorter one is padded below.
    pub fn joined(pieces: &[&Piece]) -> Label {
        let width = pieces.iter().map(|p| p.advance).sum::<u32>();
        let height = pieces.iter().map(|p| p.ink.height).max().unwrap_or(0);
        let mut coverage = vec![0u8; width as usize * height as usize];
        let mut origin = 0i64;
        for p in pieces {
            for (y, row) in p.ink.coverage.chunks_exact(p.ink.width.max(1) as usize).enumerate() {
                for (i, &a) in row.iter().enumerate() {
                    let x = origin + i as i64 - i64::from(p.pad);
                    if a > 0 && (0..i64::from(width)).contains(&x) {
                        let c = &mut coverage[y * width as usize + x as usize];
                        *c = over(*c, a);
                    }
                }
            }
            origin += i64::from(p.advance);
        }
        Label { width, height, coverage }
    }
}

/// Coverage `a` and `b` of one pixel by two glyphs laid over each other: `b` covers what `a`
/// leaves uncovered.
fn over(a: u8, b: u8) -> u8 {
    let (a, b) = (u32::from(a), u32::from(b));
    (a + b - (a * b + 127) / 255) as u8
}

/// Share of the light behind a label's plate that still shows through it, out of 256.
const PLATE_SHOWS: u32 = 96;

/// Draws a dark translucent label plate at arbitrary `(left, top)` in `frame`.
fn draw_label_at(frame: &mut Frame, label: &Label, left: i64, top: i64, pad: (u32, u32)) {
    debug_assert_eq!(label.coverage.len(), label.width as usize * label.height as usize);
    let plate_w = label.width + 2 * pad.0;
    let plate_h = label.height + 2 * pad.1;
    let (fw, fh) = (frame.width as i64, frame.height as i64);
    let darken = |c: u32| c * PLATE_SHOWS / 256;
    for py in 0..i64::from(plate_h) {
        let y = top + py;
        if !(0..fh).contains(&y) {
            continue;
        }
        for px in 0..i64::from(plate_w) {
            let x = left + px;
            if !(0..fw).contains(&x) {
                continue;
            }
            let i = (y * fw + x) as usize;
            let p = frame.pixels[i];
            let mut rgb = [darken(p >> 16 & 0xff), darken(p >> 8 & 0xff), darken(p & 0xff)];
            let (gx, gy) = (px - i64::from(pad.0), py - i64::from(pad.1));
            if (0..i64::from(label.width)).contains(&gx) && (0..i64::from(label.height)).contains(&gy) {
                let a = u32::from(label.coverage[(gy * i64::from(label.width) + gx) as usize]);
                rgb = rgb.map(|c| c + (255 - c) * a / 255);
            }
            frame.pixels[i] = rgb[0] << 16 | rgb[1] << 8 | rgb[2];
            if let Some(l) = &mut frame.hdr {
                l.pixels[i] = [0; 4];
            }
        }
    }
}

/// Draws `label` in white on a translucent dark plate in the bottom-left corner of the frame:
/// the plate is `pad` pixels (x, y) larger than the text on each side and `margin` pixels from
/// the frame's left and bottom edges. Whatever does not fit in the frame is left out.
pub fn draw_label(frame: &mut Frame, label: &Label, margin: u32, pad: (u32, u32)) {
    let plate_h = label.height + 2 * pad.1;
    let left = i64::from(margin);
    let top = frame.height as i64 - i64::from(margin) - i64::from(plate_h);
    draw_label_at(frame, label, left, top, pad);
}

/// Blends an RGB colour with alpha `a` (`0..=255`) over a single pixel of `frame`.
#[inline]
fn blend_px(frame: &mut Frame, x: i64, y: i64, rgb: [u8; 3], a: u8) {
    let (fw, fh) = (frame.width as i64, frame.height as i64);
    if !(0..fw).contains(&x) || !(0..fh).contains(&y) || a == 0 {
        return;
    }
    let i = (y * fw + x) as usize;
    let inv = 255u32 - u32::from(a);
    let aa = u32::from(a);
    let p = frame.pixels[i];
    let r = ((p >> 16 & 0xff) * inv + u32::from(rgb[0]) * aa + 127) / 255;
    let g = ((p >> 8 & 0xff) * inv + u32::from(rgb[1]) * aa + 127) / 255;
    let b = ((p & 0xff) * inv + u32::from(rgb[2]) * aa + 127) / 255;
    frame.pixels[i] = r << 16 | g << 8 | b;
    if let Some(l) = &mut frame.hdr {
        l.pixels[i] = [0; 4];
    }
}

/// Fills an axis-aligned rectangle `[x0, x1) × [y0, y1)` in `frame` with blended colour.
fn fill_blend_rect(frame: &mut Frame, x0: i64, y0: i64, x1: i64, y1: i64, rgb: [u8; 3], a: u8) {
    let x0 = x0.max(0);
    let y0 = y0.max(0);
    let x1 = x1.min(frame.width as i64);
    let y1 = y1.min(frame.height as i64);
    for y in y0..y1 {
        for x in x0..x1 {
            blend_px(frame, x, y, rgb, a);
        }
    }
}

/// Draws an interactive crop overlay around `rect`: crisp white/dark frame, rule-of-thirds
/// guides, 8 resize handles (4 corner brackets + 4 edge bars), and an optional dimension badge.
pub fn draw_crop_overlay(frame: &mut Frame, rect: ScreenRect, dpi: u32, size_label: Option<&Label>) {
    let sc = |v: i64| ((v * i64::from(dpi.max(96)) + 48) / 96).max(1);
    let x0 = rect.x.round() as i64;
    let y0 = rect.y.round() as i64;
    let x1 = (rect.x + rect.width).round() as i64;
    let y1 = (rect.y + rect.height).round() as i64;
    let w = x1 - x0;
    let h = y1 - y0;
    if w < 2 || h < 2 {
        return;
    }

    // Rule-of-thirds 3x3 guide lines inside the crop box
    let thin = sc(1);
    if w >= sc(48) && h >= sc(48) {
        for k in 1..=2 {
            let gx = x0 + w * k / 3;
            let gy = y0 + h * k / 3;
            fill_blend_rect(frame, gx, y0 + 1, gx + thin, y1 - 1, [255, 255, 255], 96);
            fill_blend_rect(frame, x0 + 1, gy, x1 - 1, gy + thin, [255, 255, 255], 96);
        }
    }

    // Outer dark shadow border + crisp white inner border
    fill_blend_rect(frame, x0 - thin, y0 - thin, x1 + thin, y0, [0, 0, 0], 170);
    fill_blend_rect(frame, x0 - thin, y1, x1 + thin, y1 + thin, [0, 0, 0], 170);
    fill_blend_rect(frame, x0 - thin, y0, x0, y1, [0, 0, 0], 170);
    fill_blend_rect(frame, x1, y0, x1 + thin, y1, [0, 0, 0], 170);

    fill_blend_rect(frame, x0, y0, x1, y0 + thin, [255, 255, 255], 235);
    fill_blend_rect(frame, x0, y1 - thin, x1, y1, [255, 255, 255], 235);
    fill_blend_rect(frame, x0, y0, x0 + thin, y1, [255, 255, 255], 235);
    fill_blend_rect(frame, x1 - thin, y0, x1, y1, [255, 255, 255], 235);

    // 4 L-shaped corner handles + 4 edge midpoint bars
    let arm = sc(14).min(w / 3).min(h / 3).max(sc(4));
    let thick = sc(3);
    let draw_bar = |frame: &mut Frame, bx0: i64, by0: i64, bx1: i64, by1: i64| {
        fill_blend_rect(frame, bx0 - thin, by0 - thin, bx1 + thin, by1 + thin, [0, 0, 0], 160);
        fill_blend_rect(frame, bx0, by0, bx1, by1, [255, 255, 255], 255);
    };
    // NW
    draw_bar(frame, x0 - thin, y0 - thin, x0 + arm, y0 - thin + thick);
    draw_bar(frame, x0 - thin, y0 - thin, x0 - thin + thick, y0 + arm);
    // NE
    draw_bar(frame, x1 - arm, y0 - thin, x1 + thin, y0 - thin + thick);
    draw_bar(frame, x1 + thin - thick, y0 - thin, x1 + thin, y0 + arm);
    // SW
    draw_bar(frame, x0 - thin, y1 + thin - thick, x0 + arm, y1 + thin);
    draw_bar(frame, x0 - thin, y1 - arm, x0 - thin + thick, y1 + thin);
    // SE
    draw_bar(frame, x1 - arm, y1 + thin - thick, x1 + thin, y1 + thin);
    draw_bar(frame, x1 + thin - thick, y1 - arm, x1 + thin, y1 + thin);

    // Edge bars (N, S, W, E) when box is large enough
    let bar_half = sc(10);
    if w >= sc(56) {
        let mx = (x0 + x1) / 2;
        draw_bar(frame, mx - bar_half, y0 - thin, mx + bar_half, y0 - thin + thick);
        draw_bar(frame, mx - bar_half, y1 + thin - thick, mx + bar_half, y1 + thin);
    }
    if h >= sc(56) {
        let my = (y0 + y1) / 2;
        draw_bar(frame, x0 - thin, my - bar_half, x0 - thin + thick, my + bar_half);
        draw_bar(frame, x1 + thin - thick, my - bar_half, x1 + thin, my + bar_half);
    }

    // Dimension badge above top-left corner (or tucked inside if near viewport top)
    if let Some(label) = size_label {
        let pad = (sc(7) as u32, sc(3) as u32);
        let plate_w = i64::from(label.width + 2 * pad.0);
        let plate_h = i64::from(label.height + 2 * pad.1);
        let gap = sc(6);
        let bx = x0.clamp(gap, (frame.width as i64 - plate_w - gap).max(gap));
        let by = if y0 - plate_h - gap >= gap { y0 - plate_h - gap } else { y0 + gap };
        draw_label_at(frame, label, bx, by, pad);
    }
}

/// Draws level lines over `rect` (the image being straightened): horizontals and verticals to
/// hold a horizon or a wall against, in square cells counted from the centre, the two through
/// the centre stronger. Each is a light line with a dark one beside it, so it shows on any image.
pub fn draw_level_grid(frame: &mut Frame, rect: ScreenRect, dpi: u32) {
    let thin = ((i64::from(dpi.max(96)) + 48) / 96).max(1);
    let (x0, y0) = (rect.x.round() as i64, rect.y.round() as i64);
    let (x1, y1) = ((rect.x + rect.width).round() as i64, (rect.y + rect.height).round() as i64);
    let (w, h) = (x1 - x0, y1 - y0);
    if w < 16 * thin || h < 16 * thin {
        return;
    }
    // eight cells along the longer side
    let step = (w.max(h) as f64 / 8.0).max(8.0 * thin as f64);
    let (cx, cy) = ((x0 + x1) as f64 / 2.0, (y0 + y1) as f64 / 2.0);
    let reach = (w.max(h) as f64 / 2.0 / step).floor() as i64;
    for k in -reach..=reach {
        let (light, dark) = if k == 0 { (170, 110) } else { (90, 60) };
        let x = (cx + k as f64 * step).round() as i64;
        if x > x0 && x + 2 * thin < x1 {
            fill_blend_rect(frame, x, y0, x + thin, y1, [255, 255, 255], light);
            fill_blend_rect(frame, x + thin, y0, x + 2 * thin, y1, [0, 0, 0], dark);
        }
        let y = (cy + k as f64 * step).round() as i64;
        if y > y0 && y + 2 * thin < y1 {
            fill_blend_rect(frame, x0, y, x1, y + thin, [255, 255, 255], light);
            fill_blend_rect(frame, x0, y + thin, x1, y + 2 * thin, [0, 0, 0], dark);
        }
    }
}

/// Draws a high-contrast double-ring circular brush footprint cursor at `center` with `radius_px`.
pub fn draw_brush_cursor(frame: &mut Frame, center: (f64, f64), radius_px: f64) {
    let r = radius_px.max(2.0);
    let x0 = (center.0 - r - 2.0).floor().max(0.0) as i64;
    let y0 = (center.1 - r - 2.0).floor().max(0.0) as i64;
    let x1 = ((center.0 + r + 2.0).ceil() as i64).min(frame.width as i64);
    let y1 = ((center.1 + r + 2.0).ceil() as i64).min(frame.height as i64);
    for y in y0..y1 {
        let dy = y as f64 + 0.5 - center.1;
        for x in x0..x1 {
            let dx = x as f64 + 0.5 - center.0;
            let d = (dx * dx + dy * dy).sqrt();
            let dist_white = (d - r).abs();
            let dist_dark = (d - (r + 1.15)).abs();
            if dist_white < 0.9 {
                let a = ((1.0 - dist_white / 0.9) * 235.0).round() as u8;
                blend_px(frame, x, y, [255, 255, 255], a);
            } else if dist_dark < 0.95 {
                let a = ((1.0 - dist_dark / 0.95) * 200.0).round() as u8;
                blend_px(frame, x, y, [0, 0, 0], a);
            }
        }
    }
}

/// Integer pixel span whose centres fall inside `[start, start + len)`, clipped to `0..limit`.
fn pixel_span(start: f64, len: f64, limit: u32) -> (usize, usize) {
    let lo = (start - 0.5).ceil().clamp(0.0, limit as f64) as usize;
    let hi = (start + len - 0.5).ceil().clamp(0.0, limit as f64) as usize;
    (lo, hi.max(lo))
}

/// Draws one page; returns its resampled region for the next redraw.
fn draw_page(
    frame: &mut Frame,
    previous: &mut Vec<Resampled>,
    page: &Page<'_>,
    span: Option<PageSpan>,
    last: bool,
    selection: Option<ScreenRect>,
    style: &Style,
) -> Option<Resampled> {
    let PageSpan { x0, y0, x1, y1, s0, s1, t0, t1 } = span?;
    let (sw, sh) = page.picture.size();
    let (dw, dh) = (x1 - x0, y1 - y0);
    let m = page.uv;

    // with a 90° turn, screen columns run along stored rows
    let swapped = m[0][0].abs() < m[0][1].abs();
    let (ow, oh) = if swapped { (dh, dw) } else { (dw, dh) };
    let scale = (ow as f64 / (s1 - s0)).max(oh as f64 / (t1 - t0));
    let nearest = scale >= style.nearest_above_zoom;
    let with_gain = frame.hdr.is_some() && page.picture.has_gain();
    let level = if nearest { 0 } else { level_for(scale, (sw, sh)) };
    let div = f64::from(1u32 << level);
    let crop = [s0 / div, t0 / div, s1 / div, t1 / div];
    let key = ResampleKey {
        picture: page.picture.id,
        level,
        crop: crop.map(f64::to_bits),
        size: (ow, oh),
        nearest,
        alpha: page.picture.has_alpha,
        gain: with_gain,
    };

    let resampled = match previous.iter().position(|r| r.key == key) {
        // only what is applied after resampling changed (selection, tones, background)
        Some(i) => previous.swap_remove(i),
        None => {
            // reuse an old region's allocation for the new one, but only for the last page: an
            // earlier page could take the region a later page still matches
            let (mut pixels, mut gains) = match if last { previous.pop() } else { None } {
                Some(r) => (r.pixels, r.gains),
                // zeroed by the OS as pages are touched, not written twice
                None => (vec![0u8; ow * oh * 4], Vec::new()),
            };
            pixels.resize(ow * oh * 4, 0);
            let (image, gain) = page.picture.level(level, with_gain);
            resample(&mut frame.resizer, &image, crop, (ow, oh), nearest, key.alpha, &mut pixels);
            match gain {
                Some(g) => {
                    gains.resize(ow * oh, 0);
                    resample_gain(&mut frame.resizer, &g, crop, (ow, oh), nearest, &mut gains);
                }
                None => gains = Vec::new(),
            }
            // scratch larger than the region it made (a large enlargement, a wide reduction) is
            // not kept for the next redraws
            if frame.resizer.size_of_internal_buffers() > 2 * pixels.len() {
                frame.resizer.reset_internal_buffers();
            }
            Resampled { key, pixels, gains }
        }
    };
    let out = &resampled.pixels;

    // stored-region index of screen pixel (x0 + i, y0 + j) is base(j) + i * step
    let (ow_i, oh_i) = (ow as isize, oh as isize);
    let (a_pos, b_pos, d_pos, e_pos) = (m[0][0] > 0.0, m[0][1] > 0.0, m[1][0] > 0.0, m[1][1] > 0.0);
    let row_start = move |j: isize| -> (isize, isize) {
        if swapped {
            let si = if b_pos { j } else { ow_i - 1 - j };
            if d_pos { (si, ow_i) } else { ((oh_i - 1) * ow_i + si, -ow_i) }
        } else {
            let sj = if e_pos { j } else { oh_i - 1 - j };
            if a_pos { (sj * ow_i, 1) } else { (sj * ow_i + ow_i - 1, -1) }
        }
    };

    let has_alpha = page.picture.has_alpha;
    // the same table saving maps pixels through, so the preview is the result
    let tones = ToneTable::new(page.adjusts, 256);
    let dim = selection.filter(|s| s.width > 0.0 && s.height > 0.0).map(|s| (s, dim_table()));
    let width = frame.width as usize;
    // for an HDR screen: the curve that fits the page's highlights into its headroom, and the
    // scRGB value of SDR white
    let hdr = frame.hdr.as_ref().filter(|_| with_gain).map(|l| {
        let peak = page.picture.gain.as_ref().map_or(1.0, HdrGain::peak);
        (ToneCurve::new(peak, l.target.headroom), l.target.sdr_white)
    });
    let gains = &resampled.gains;
    let draw_row = |j: usize, row: &mut [u32], mut hdr_row: Option<&mut [[u16; 4]]>| {
        let y = y0 + j;
        let (base, step) = row_start(j as isize);
        for i in 0..dw {
            let x = x0 + i;
            let at = (base + i as isize * step) as usize;
            let k = at * 4;
            let px = &out[k..k + 4];
            let mut rgb = [px[0], px[1], px[2]];
            if let Some(t) = &tones {
                rgb = t.map8(rgb);
            }
            let toned = rgb;
            let behind =
                (has_alpha && px[3] < 255).then(|| (px[3], CHECKER[(x / CHECKER_CELL + y / CHECKER_CELL) & 1]));
            if let Some((a, bg)) = behind {
                let a = a as u32;
                rgb = std::array::from_fn(|c| ((rgb[c] as u32 * a + bg[c] as u32 * (255 - a) + 127) / 255) as u8);
            }
            let mut dimmed = false;
            if let Some((s, table)) = dim {
                let (cx, cy) = (x as f64 + 0.5, y as f64 + 0.5);
                if !(cx >= s.x && cx < s.x + s.width && cy >= s.y && cy < s.y + s.height) {
                    rgb = rgb.map(|c| table[c as usize]);
                    dimmed = true;
                }
            }
            row[x] = pack(rgb);
            if let (Some(h), Some((curve, white))) = (hdr_row.as_deref_mut(), &hdr) {
                h[x] = hdr_pixel(toned, behind, gains[at], dimmed, curve, *white);
            }
        }
    };
    let rows = frame.pixels[y0 * width..y1 * width].par_chunks_mut(width);
    match frame.hdr.as_mut().filter(|_| hdr.is_some()) {
        Some(l) => rows
            .zip(l.pixels[y0 * width..y1 * width].par_chunks_mut(width))
            .enumerate()
            .for_each(|(j, (row, h))| draw_row(j, row, Some(h))),
        None => rows.enumerate().for_each(|(j, row)| draw_row(j, row, None)),
    }
    Some(resampled)
}

/// One pixel of a page drawn for an HDR screen, in scRGB: the 8-bit colour (after the tone
/// adjustments) brightened by its gain, over the checkerboard `behind` it (alpha and colour)
/// when translucent, dimmed outside a selection, fitted to the screen by `curve`, with SDR white
/// at `white`.
fn hdr_pixel(
    rgb: [u8; 3],
    behind: Option<(u8, [u8; 3])>,
    gain: u16,
    dimmed: bool,
    curve: &ToneCurve,
    white: f32,
) -> [u16; 4] {
    let lin = linear_table();
    let g = HdrGain::decode(gain);
    let mut light = rgb.map(|c| lin[c as usize] * g);
    if let Some((a, bg)) = behind {
        let a = a as f32 / 255.0;
        light = std::array::from_fn(|c| light[c] * a + lin[bg[c] as usize] * (1.0 - a));
    }
    if dimmed {
        light = light.map(|c| c * SELECTION_DIM as f32);
    }
    let [r, g, b] = curve.apply(light);
    [f16_bits(r * white), f16_bits(g * white), f16_bits(b * white), F16_ONE]
}

/// sRGB value → linear light.
fn linear_table() -> &'static [f32; 256] {
    static TABLE: OnceLock<[f32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| std::array::from_fn(|i| srgb_decode(i as f32 / 255.0)))
}

/// `v` as an IEEE half float (round to nearest even), saturating at the largest finite one;
/// NaN becomes 0.
fn f16_bits(v: f32) -> u16 {
    if v.is_nan() {
        return 0;
    }
    let sign = ((v.to_bits() >> 16) & 0x8000) as u16;
    let a = v.abs();
    if a >= 65520.0 {
        return sign | 0x7bff;
    }
    if a < 6.103_515_6e-5 {
        // subnormal: a multiple of 2^-24 (rounding up to 1024 gives the smallest normal)
        return sign | (a * 16_777_216.0).round_ties_even() as u16;
    }
    let bits = a.to_bits();
    let exp = (bits >> 23) as i32 - 127 + 15;
    let mant = bits & 0x7f_ffff;
    let mut h = (exp as u32) << 10 | mant >> 13;
    let rest = mant & 0x1fff;
    if rest > 0x1000 || (rest == 0x1000 && h & 1 == 1) {
        h += 1; // a carry out of the mantissa steps the exponent, as it should
    }
    sign | h as u16
}

/// Resamples `[x0, y0, x1, y1]` of `src` to `size` into `out` (RGBA8), reading only the part of
/// `src` the filter reaches: premultiplying alpha and the filter's scratch buffers then cost the
/// visible region, not the whole image.
fn resample(
    resizer: &mut Resizer,
    src: &ImageBuf,
    crop: [f64; 4],
    size: (usize, usize),
    nearest: bool,
    alpha: bool,
    out: &mut [u8],
) {
    let src_size = (src.width(), src.height());
    resample_window(resizer, (src.data(), src_size, PixelType::U8x4), crop, size, nearest, alpha, out);
}

/// [`resample`] for the gains of a picture: the same region to the same size.
fn resample_gain(
    resizer: &mut Resizer,
    src: &HdrGain,
    crop: [f64; 4],
    size: (usize, usize),
    nearest: bool,
    out: &mut [u16],
) {
    let src_size = (src.width(), src.height());
    let data = bytemuck::cast_slice(src.data());
    resample_window(
        resizer,
        (data, src_size, PixelType::U16),
        crop,
        size,
        nearest,
        false,
        bytemuck::cast_slice_mut(out),
    );
}

fn resample_window(
    resizer: &mut Resizer,
    (data, (w, h), pixel_type): (&[u8], (u32, u32), PixelType),
    [x0, y0, x1, y1]: [f64; 4],
    (ow, oh): (usize, usize),
    nearest: bool,
    alpha: bool,
    out: &mut [u8],
) {
    let (wx, ww) = source_window(x0, x1, ow, w);
    let (wy, wh) = source_window(y0, y1, oh, h);
    let full = ImageRef::new(w, h, data, pixel_type).expect("buffer matches its size");
    let window = CroppedImage::new(&full, wx, wy, ww, wh).expect("window inside the image");
    let mut dst = Image::from_slice_u8(ow as u32, oh as u32, out, pixel_type).expect("buffer of the output size");
    let alg = if nearest { ResizeAlg::Nearest } else { ResizeAlg::Convolution(FilterType::Bilinear) };
    let opts =
        ResizeOptions::new().resize_alg(alg).crop(x0 - wx as f64, y0 - wy as f64, x1 - x0, y1 - y0).use_alpha(alpha);
    resizer.resize(&window, &mut dst, &opts).expect("same pixel type on both sides");
}

#[cfg(test)]
mod tests {
    use super::*;
    use iv_core::Orientation;
    use iv_ops::{Geometry, Op, Rect};

    /// w×h RGBA8 image whose pixel (x, y) is [x·10, y·10, 77, 255].
    fn coords(w: u32, h: u32) -> ImageBuf {
        let data = (0..h).flat_map(|y| (0..w).flat_map(move |x| [x as u8 * 10, y as u8 * 10, 77, 255])).collect();
        ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap()
    }

    fn rgb_at(img: &ImageBuf, x: u32, y: u32) -> [u8; 3] {
        let i = ((y * img.width() + x) * 4) as usize;
        [img.data()[i], img.data()[i + 1], img.data()[i + 2]]
    }

    /// Draws `img` with `g` at 100 % at (ox, oy) in a frame of `frame` size.
    fn draw_at_100(img: &ImageBuf, g: &Geometry, frame: (u32, u32), origin: (f64, f64)) -> Frame {
        let pic = Picture::new(img, false);
        let mut f = Frame::new(frame.0, frame.1);
        let dest = ScreenRect { x: origin.0, y: origin.1, width: g.size.0 as f64, height: g.size.1 as f64 };
        let page = Page { picture: &pic, uv: g.display_to_stored_uv(), adjusts: &g.adjusts, dest };
        render(&mut f, &[page], None, &Style::default());
        f
    }

    /// At 100 %, the preview must be pixel-for-pixel what saving produces.
    fn assert_matches_saved(img: &ImageBuf, ops: &[Op], exif: Orientation) {
        let g = Geometry::new((img.width(), img.height()), exif, ops);
        let saved = iv_ops::apply::render(img, &g).unwrap();
        let f = draw_at_100(img, &g, g.size, (0.0, 0.0));
        for y in 0..g.size.1 {
            for x in 0..g.size.0 {
                assert_eq!(f.rgb(x, y), rgb_at(&saved, x, y), "({x}, {y}) with {ops:?} / {exif:?}");
            }
        }
    }

    #[test]
    fn every_orientation_matches_the_saved_pixels() {
        let img = coords(5, 3);
        for o in Orientation::ALL {
            assert_matches_saved(&img, &[], o);
            assert_matches_saved(&img, &[Op::Orient(o)], Orientation::Normal);
        }
    }

    #[test]
    fn crops_and_turns_match_the_saved_pixels() {
        let img = coords(9, 7);
        let crop = Op::Crop(Rect { x: 2, y: 1, width: 4, height: 5 });
        assert_matches_saved(&img, std::slice::from_ref(&crop), Orientation::Normal);
        assert_matches_saved(&img, &[Op::rotate_cw(), crop.clone(), Op::flip_h()], Orientation::Rotate90);
        assert_matches_saved(
            &img,
            &[crop, Op::rotate_ccw(), Op::Crop(Rect { x: 1, y: 1, width: 2, height: 2 })],
            Orientation::Normal,
        );
    }

    #[test]
    fn adjustments_match_the_saved_pixels() {
        let img = coords(6, 4);
        let adjust =
            Op::Adjust(Adjust { brightness: 0.1, contrast: 0.3, gamma: 1.7, saturation: -0.4, temperature: 0.15 });
        assert_matches_saved(&img, std::slice::from_ref(&adjust), Orientation::Normal);
        assert_matches_saved(
            &img,
            &[Op::rotate_cw(), adjust, Op::Adjust(Adjust { saturation: 0.8, ..Default::default() })],
            Orientation::Normal,
        );
        let tone_only =
            Op::Adjust(Adjust { brightness: -0.1, contrast: 0.4, gamma: 0.8, saturation: 0.0, temperature: 0.0 });
        assert_matches_saved(&img, &[tone_only, Op::flip_v()], Orientation::Normal);
    }

    #[test]
    fn a_page_partly_off_screen_shows_the_matching_part() {
        let img = coords(20, 10);
        let g = Geometry::new((20, 10), Orientation::Normal, &[]);
        let f = draw_at_100(&img, &g, (8, 4), (-7.0, -3.0));
        for y in 0..4 {
            for x in 0..8 {
                assert_eq!(f.rgb(x, y), rgb_at(&img, x + 7, y + 3), "({x}, {y})");
            }
        }
    }

    #[test]
    fn background_fills_around_the_image_and_flat_images_stay_flat_when_shrunk() {
        let img = ImageBuf::new(400, 200, PixelFormat::Rgba8, [200, 100, 50, 255].repeat(400 * 200)).unwrap();
        let pic = Picture::new(&img, false);
        let mut f = Frame::new(100, 100);
        let page = Page {
            picture: &pic,
            uv: Geometry::new((400, 200), Orientation::Normal, &[]).display_to_stored_uv(),
            adjusts: &[],
            dest: ScreenRect { x: 0.0, y: 25.0, width: 100.0, height: 50.0 },
        };
        let style = Style { background: [1, 2, 3], ..Style::default() };
        render(&mut f, &[page], None, &style);
        assert_eq!(f.rgb(50, 10), [1, 2, 3]);
        assert_eq!(f.rgb(50, 90), [1, 2, 3]);
        for (x, y) in [(0, 25), (50, 50), (99, 74)] {
            assert_eq!(f.rgb(x, y), [200, 100, 50], "({x}, {y})");
        }
    }

    #[test]
    fn a_label_sits_on_a_dark_plate_in_the_bottom_left_corner() {
        let mut f = Frame::new(40, 30);
        render(&mut f, &[], None, &Style { background: [200, 200, 200], ..Style::default() });
        // 3×2 text: full, half and no coverage on the top row, nothing below
        let label = Label { width: 3, height: 2, coverage: vec![255, 128, 0, 0, 0, 0] };
        draw_label(&mut f, &label, 4, (2, 1));
        // plate: x 4..11, y 22..26 (30 - 4 - 4)
        let dark = (200 * PLATE_SHOWS / 256) as u8;
        assert_eq!(f.rgb(4, 22), [dark; 3], "plate corner");
        assert_eq!(f.rgb(10, 25), [dark; 3], "far plate corner");
        assert_eq!(f.rgb(3, 22), [200; 3], "left of the plate");
        assert_eq!(f.rgb(4, 26), [200; 3], "below the plate");
        assert_eq!(f.rgb(11, 22), [200; 3], "right of the plate");
        assert_eq!(f.rgb(4, 21), [200; 3], "above the plate");
        // text starts at the padding: (6, 23)
        assert_eq!(f.rgb(6, 23), [255; 3], "fully covered pixel is white");
        let half = f.rgb(7, 23)[0];
        assert!(half > dark && half < 255, "half covered pixel is between: {half}");
        assert_eq!(f.rgb(8, 23), [dark; 3], "uncovered text pixel is the plate");

        // a frame smaller than the plate draws what fits and does not panic
        let mut tiny = Frame::new(5, 3);
        draw_label(&mut tiny, &label, 4, (2, 1));
        draw_label(&mut tiny, &Label { width: 0, height: 0, coverage: vec![] }, 0, (0, 0));
    }

    #[test]
    fn level_lines_cross_the_image_and_stay_inside_it() {
        let mut f = Frame::new(80, 64);
        render(&mut f, &[], None, &Style { background: [128, 128, 128], ..Style::default() });
        // the image: x 8..72, y 8..56, so cells of 8 px around (40, 32)
        let rect = ScreenRect { x: 8.0, y: 8.0, width: 64.0, height: 48.0 };
        draw_level_grid(&mut f, rect, 96);
        let lum = |f: &Frame, x, y| f.rgb(x, y)[0];
        // each line is a light pixel with a dark one beside it
        assert!(lum(&f, 40, 12) > 128 && lum(&f, 41, 12) < 128, "the centre vertical");
        assert!(lum(&f, 20, 32) > 128 && lum(&f, 20, 33) < 128, "the centre horizontal");
        assert!(lum(&f, 16, 12) > 128 && lum(&f, 17, 12) < 128, "another vertical");
        assert!(lum(&f, 40, 12) > lum(&f, 16, 12), "the centre lines are the stronger");
        // between the lines and around the image nothing is drawn
        for (x, y) in [(12, 12), (44, 28), (4, 4), (40, 4), (40, 60), (76, 32), (8, 12), (72, 12)] {
            assert_eq!(f.rgb(x, y), [128; 3], "({x}, {y})");
        }
        // an image mostly off the frame, or too small for lines, draws what fits and does not panic
        draw_level_grid(&mut f, ScreenRect { x: -500.0, y: -300.0, width: 4000.0, height: 3000.0 }, 144);
        let before = f.pixels().to_vec();
        draw_level_grid(&mut f, ScreenRect { x: 10.0, y: 10.0, width: 6.0, height: 40.0 }, 96);
        assert_eq!(f.pixels(), before);
    }

    #[test]
    fn pieces_join_at_their_advances_and_overhanging_ink_is_laid_over_the_neighbour() {
        let piece = |width, pad, advance, coverage: Vec<u8>| Piece {
            ink: Label { width, height: coverage.len() as u32 / width, coverage },
            pad,
            advance,
        };
        // 2 wide, no room around it
        let a = piece(2, 0, 2, vec![1, 2, 3, 4]);
        let blank = piece(1, 0, 1, vec![0, 0]);
        let short = piece(1, 0, 1, vec![9]);
        let joined = Label::joined(&[&a, &blank, &short]);
        assert_eq!((joined.width, joined.height), (4, 2));
        assert_eq!(joined.coverage, vec![1, 2, 0, 9, 3, 4, 0, 0]);
        // a glyph reaching one pixel into the next cell and one before the line's start: the
        // first is laid over the neighbour's ink, the second cut off
        let reaching = piece(5, 1, 3, vec![255, 10, 20, 30, 128]);
        let next = piece(3, 1, 1, vec![0, 128, 0]);
        let joined = Label::joined(&[&reaching, &next]);
        assert_eq!((joined.width, joined.height), (4, 1));
        assert_eq!(joined.coverage, vec![10, 20, 30, over(128, 128)]);
        assert_eq!(over(128, 128), 192);
        assert_eq!((over(0, 77), over(77, 0), over(255, 3)), (77, 77, 255));
        assert_eq!(Label::joined(&[]).coverage, Vec::<u8>::new());
    }

    #[test]
    fn transparency_shows_the_checkerboard_and_selection_dims_outside() {
        // left half transparent, right half opaque white
        let data = (0..4)
            .flat_map(|_| (0..4).flat_map(|x| if x < 2 { [255, 0, 0, 0] } else { [255, 255, 255, 255] }))
            .collect();
        let img = ImageBuf::new(4, 4, PixelFormat::Rgba8, data).unwrap();
        let pic = Picture::new(&img, true);
        let mut f = Frame::new(64, 64);
        let page = Page {
            picture: &pic,
            uv: Geometry::new((4, 4), Orientation::Normal, &[]).display_to_stored_uv(),
            adjusts: &[],
            dest: ScreenRect { x: 0.0, y: 0.0, width: 64.0, height: 64.0 },
        };
        let sel = ScreenRect { x: 48.0, y: 0.0, width: 16.0, height: 16.0 };
        render(&mut f, &[page], Some(sel), &Style { nearest_above_zoom: 2.0, ..Style::default() });
        let dim = |c: [u8; 3]| c.map(|v| dim_table()[v as usize]);
        assert_eq!(f.rgb(1, 1), dim(CHECKER[0]), "transparent: checker, dimmed outside the selection");
        assert_eq!(f.rgb(9, 1), dim(CHECKER[1]), "next checker cell");
        assert_eq!(f.rgb(50, 5), [255, 255, 255], "inside the selection: untouched");
        assert_eq!(f.rgb(50, 40), dim([255, 255, 255]), "opaque, outside the selection");
        assert!(dim_table()[255] < 170 && dim_table()[0] == 0);
    }

    #[test]
    fn high_zoom_draws_sharp_pixels() {
        let img = coords(2, 1);
        let pic = Picture::new(&img, false);
        let mut f = Frame::new(40, 20);
        let page = Page {
            picture: &pic,
            uv: Geometry::new((2, 1), Orientation::Normal, &[]).display_to_stored_uv(),
            adjusts: &[],
            dest: ScreenRect { x: 0.0, y: 0.0, width: 40.0, height: 20.0 },
        };
        render(&mut f, &[page], None, &Style::default());
        assert_eq!(f.rgb(19, 10), rgb_at(&img, 0, 0));
        assert_eq!(f.rgb(20, 10), rgb_at(&img, 1, 0));
    }

    #[test]
    fn sixteen_bit_images_are_drawn() {
        let px: Vec<u16> = [65535u16, 0, 32896, 65535].repeat(4);
        let img = ImageBuf::new(2, 2, PixelFormat::Rgba16, bytemuck::cast_slice(&px).to_vec()).unwrap();
        let g = Geometry::new((2, 2), Orientation::Normal, &[]);
        let f = draw_at_100(&img, &g, (2, 2), (0.0, 0.0));
        assert_eq!(f.rgb(1, 1), [255, 0, 128]);
    }

    /// A translucent w×h image with a different colour at every pixel.
    fn noisy_alpha(w: u32, h: u32) -> ImageBuf {
        let mut seed = 0x9e37_79b9_u32;
        let data = (0..w * h * 4)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed as u8
            })
            .collect();
        ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap()
    }

    /// What `fast_image_resize` gives for the crop over the whole image (the old way: the
    /// whole source premultiplied).
    fn resample_whole(img: &ImageBuf, crop: [f64; 4], size: (usize, usize), nearest: bool) -> Vec<u8> {
        let src = ImageRef::new(img.width(), img.height(), img.data(), PixelType::U8x4).unwrap();
        let mut out = Image::new(size.0 as u32, size.1 as u32, PixelType::U8x4);
        let alg = if nearest { ResizeAlg::Nearest } else { ResizeAlg::Convolution(FilterType::Bilinear) };
        let opts = ResizeOptions::new()
            .resize_alg(alg)
            .crop(crop[0], crop[1], crop[2] - crop[0], crop[3] - crop[1])
            .use_alpha(true);
        Resizer::new().resize(&src, &mut out, &opts).unwrap();
        out.into_vec()
    }

    #[test]
    fn resampling_a_window_gives_what_resampling_the_whole_image_gives() {
        let img = noisy_alpha(97, 61);
        let mut resizer = Resizer::new();
        let cases: &[([f64; 4], (usize, usize), bool)] = &[
            ([10.3, 7.6, 30.3, 27.6], (40, 40), false),    // 2x, fractional offset
            ([0.0, 0.0, 97.0, 61.0], (40, 25), false),     // shrunk whole
            ([41.25, 11.5, 83.75, 52.0], (17, 16), false), // shrunk part
            ([60.5, 40.5, 96.9, 60.9], (100, 56), false),  // enlarged at the far edge
            ([3.0, 4.0, 13.0, 9.0], (10, 5), false),       // 1:1, whole pixels: a copy
            ([5.1, 5.1, 9.1, 8.1], (32, 24), true),        // sharp pixels
        ];
        for &(crop, size, nearest) in cases {
            let mut out = vec![0u8; size.0 * size.1 * 4];
            resample(&mut resizer, &img, crop, size, nearest, true, &mut out);
            assert!(out == resample_whole(&img, crop, size, nearest), "{crop:?} → {size:?}");
        }
    }

    #[test]
    fn zooming_into_a_transparent_image_premultiplies_only_the_visible_part() {
        let img = ImageBuf::new(1500, 1000, PixelFormat::Rgba8, [9, 8, 7, 100].repeat(1500 * 1000)).unwrap();
        let mut resizer = Resizer::new();
        let mut out = vec![0u8; 80 * 60 * 4];
        resample(&mut resizer, &img, [700.5, 400.5, 740.5, 430.5], (80, 60), false, true, &mut out);
        let scratch = resizer.size_of_internal_buffers();
        assert!(scratch < 64 * 1024, "{scratch} bytes of scratch for a 40x30 region of a 6 MB image");
        assert!(out.as_chunks::<4>().0.iter().all(|p| p[3] == 100));
    }

    #[test]
    fn source_windows_cover_the_filter_and_stay_inside() {
        // 2x enlargement: one pixel of reach on each side
        assert_eq!(source_window(10.3, 30.3, 40, 100), (8, 25));
        // 4x reduction: the reach grows with it
        assert_eq!(source_window(40.0, 80.0, 10, 100), (35, 50));
        // clipped at both ends
        assert_eq!(source_window(0.0, 100.0, 50, 100), (0, 100));
        assert_eq!(source_window(99.5, 100.0, 3, 100), (97, 3));
    }

    #[test]
    fn levels_are_picked_so_they_are_only_ever_shrunk() {
        let big = (8000, 6000);
        assert_eq!(level_for(1.0, big), 0);
        assert_eq!(level_for(0.6, big), 0);
        assert_eq!(level_for(0.5, big), 1);
        assert_eq!(level_for(0.24, big), 2);
        assert_eq!(level_for(0.01, (40, 30)), 4, "not past one pixel");
    }

    #[test]
    fn half_size_levels_average_and_respect_alpha() {
        // 3x1: an odd column at the end
        let data = vec![10, 20, 30, 255, 30, 40, 50, 255, 200, 0, 0, 255];
        let img = ImageBuf::new(3, 1, PixelFormat::Rgba8, data).unwrap();
        let h = half(&img, false);
        assert_eq!((h.width(), h.height()), (2, 1));
        assert_eq!(&h.data()[..4], &[20, 30, 40, 255]);
        assert_eq!(&h.data()[4..], &[200, 0, 0, 255]);
        // a transparent pixel's colour does not bleed in
        let data = vec![255, 255, 255, 255, 0, 0, 0, 0];
        let h = half(&ImageBuf::new(2, 1, PixelFormat::Rgba8, data).unwrap(), true);
        assert_eq!(h.data(), &[255, 255, 255, 128]);
    }

    /// The original scalar division formula of `half`, kept as the reference for the fast paths.
    fn half_reference(img: &ImageBuf, alpha: bool) -> ImageBuf {
        let (w, h) = (img.width() as usize, img.height() as usize);
        let (hw, hh) = (w.div_ceil(2), h.div_ceil(2));
        let src = img.data();
        let mut out = vec![0u8; hw * hh * 4];
        for y in 0..hh {
            let rows = [2 * y, (2 * y + 1).min(h - 1)];
            for x in 0..hw {
                let cols = [2 * x, (2 * x + 1).min(w - 1)];
                let mut sum = [0u32; 4];
                let mut weight = 0u32;
                for sy in rows {
                    for sx in cols {
                        let p = &src[(sy * w + sx) * 4..][..4];
                        let a = if alpha { p[3] as u32 } else { 1 };
                        for c in 0..3 {
                            sum[c] += p[c] as u32 * a;
                        }
                        sum[3] += p[3] as u32;
                        weight += a;
                    }
                }
                let rgb =
                    |c: usize| sum[c].checked_add(weight / 2).and_then(|s| s.checked_div(weight)).unwrap_or(0) as u8;
                let o = (y * hw + x) * 4;
                out[o..o + 4].copy_from_slice(&[rgb(0), rgb(1), rgb(2), ((sum[3] + 2) / 4) as u8]);
            }
        }
        ImageBuf::new(hw as u32, hh as u32, PixelFormat::Rgba8, out).expect("size matches")
    }

    #[test]
    fn half_fast_paths_are_byte_identical_to_the_reference() {
        for (w, h) in [(1u32, 1u32), (1, 2), (2, 1), (2, 2), (3, 5), (5, 3), (257, 193), (1001, 777)] {
            let noisy = noisy_alpha(w, h);
            let opaque = {
                let mut data = noisy.data().to_vec();
                for px in data.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
                ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap()
            };
            let transparent = {
                let mut data = noisy.data().to_vec();
                for px in data.as_chunks_mut::<4>().0 {
                    px[3] = 0;
                }
                ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap()
            };
            let mixed = ImageBuf::new(
                w,
                h,
                PixelFormat::Rgba8,
                noisy
                    .data()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .enumerate()
                    .flat_map(|(i, px)| {
                        let a = [0u8, 255, 128, 1, 254][i % 5];
                        [px[0], px[1], px[2], a]
                    })
                    .collect(),
            )
            .unwrap();
            for (kind, img) in
                [("noisy", &noisy), ("opaque", &opaque), ("transparent", &transparent), ("mixed", &mixed)]
            {
                for alpha in [false, true] {
                    let got = half(img, alpha);
                    let want = half_reference(img, alpha);
                    assert_eq!((got.width(), got.height()), (want.width(), want.height()), "{kind} {w}x{h}");
                    assert_eq!(got.data(), want.data(), "{kind} {w}x{h} alpha={alpha}");
                }
            }
        }
    }

    #[test]
    fn a_large_image_shrunk_from_a_level_looks_like_shrinking_it_directly() {
        let img = coords(24, 16); // smooth gradients
        let pic = Picture::new(&img, false);
        let g = Geometry::new((24, 16), Orientation::Normal, &[]);
        let mut f = Frame::new(6, 4);
        let page = Page {
            picture: &pic,
            uv: g.display_to_stored_uv(),
            adjusts: &[],
            dest: ScreenRect { x: 0.0, y: 0.0, width: 6.0, height: 4.0 },
        };
        render(&mut f, &[page], None, &Style::default());
        assert_eq!(pic.level.lock().unwrap().as_ref().map(|l| l.k), Some(2), "drawn from the quarter-size level");
        let direct = resample_whole(&img, [0.0, 0.0, 24.0, 16.0], (6, 4), false);
        for y in 0..4 {
            for x in 0..6 {
                let i = (y * 6 + x) * 4;
                let got = f.rgb(x as u32, y as u32);
                // (the gradient climbs 40 per screen pixel) a box and a triangle filter only part
                // at the image edge, where the triangle reaches further in
                let edge = x == 0 || y == 0 || x == 5 || y == 3;
                let tolerance = if edge { 5 } else { 1 };
                for c in 0..3 {
                    assert!(
                        (got[c] as i32 - direct[i + c] as i32).abs() <= tolerance,
                        "({x}, {y}): {got:?} vs {:?}",
                        &direct[i..i + 3]
                    );
                }
            }
        }
        // only the level in use is kept: drawn at full size, none
        let page = Page {
            picture: &pic,
            uv: g.display_to_stored_uv(),
            adjusts: &[],
            dest: ScreenRect { x: 0.0, y: 0.0, width: 24.0, height: 16.0 },
        };
        render(&mut Frame::new(24, 16), &[page], None, &Style::default());
        assert!(pic.level.lock().unwrap().is_none());
    }

    #[test]
    fn redraws_that_change_only_the_overlay_reuse_the_resampled_region() {
        let img = noisy_alpha(50, 40);
        let pic = Picture::new(&img, true);
        let g = Geometry::new((50, 40), Orientation::Normal, &[]);
        let mut f = Frame::new(30, 30);
        let draw = |f: &mut Frame, sel: Option<ScreenRect>, adjusts: &[Adjust]| {
            let dest = ScreenRect { x: 0.5, y: 2.0, width: 25.0, height: 20.0 };
            let page = Page { picture: &pic, uv: g.display_to_stored_uv(), adjusts, dest };
            render(f, &[page], sel, &Style::default());
        };
        draw(&mut f, None, &[]);
        assert!(f.resampled.is_empty(), "not kept unless asked: an idle viewer holds only the frame");
        f.keep_resampled(true);
        draw(&mut f, None, &[]);
        let first = f.resampled[0].pixels.as_ptr();
        let sel = ScreenRect { x: 3.0, y: 3.0, width: 9.0, height: 9.0 };
        draw(&mut f, Some(sel), &[Adjust { brightness: 0.2, ..Default::default() }]);
        assert_eq!(f.resampled.len(), 1);
        assert_eq!(f.resampled[0].pixels.as_ptr(), first, "not resampled again");
        // and the overlay result is what a fresh frame draws
        let mut fresh = Frame::new(30, 30);
        draw(&mut fresh, Some(sel), &[Adjust { brightness: 0.2, ..Default::default() }]);
        assert_eq!(f.pixels(), fresh.pixels());
        // another picture is resampled (into the same allocation)
        let other = Picture::new(&img, true);
        let page = Page {
            picture: &other,
            uv: g.display_to_stored_uv(),
            adjusts: &[],
            dest: ScreenRect { x: 0.5, y: 2.0, width: 25.0, height: 20.0 },
        };
        render(&mut f, &[page], None, &Style::default());
        assert!(f.resampled[0].key.picture == other.id);
        f.keep_resampled(false);
        assert!(f.resampled.is_empty() && f.resizer.size_of_internal_buffers() == 0, "freed when no longer useful");
    }

    /// A w×h float-like picture: 8-bit grey `v` everywhere, with gain `g` (as stored) on the
    /// right half, and its highlights reaching `peak`.
    fn bright_right_half(w: u32, h: u32, v: u8, g: f32, peak: f32) -> Picture {
        let img = ImageBuf::new(w, h, PixelFormat::Rgba8, [v, v, v, 255].repeat((w * h) as usize)).unwrap();
        let gains = (0..h).flat_map(|_| (0..w).map(|x| if x >= w / 2 { HdrGain::encode(g) } else { 0 })).collect();
        Picture::with_gain(&img, false, Some(&HdrGain::new(w, h, peak, gains).unwrap()))
    }

    fn f16_value(h: u16) -> f32 {
        let (sign, exp, mant) = ((h >> 15) as i32, ((h >> 10) & 0x1f) as i32, (h & 0x3ff) as f32);
        let v = if exp == 0 { mant * 2f32.powi(-24) } else { (1.0 + mant / 1024.0) * 2f32.powi(exp - 15) };
        if sign == 1 { -v } else { v }
    }

    #[test]
    fn half_floats_round_to_nearest_and_saturate() {
        for (v, bits) in [
            (0.0, 0x0000),
            (1.0, 0x3c00),
            (-2.0, 0xc000),
            (0.5, 0x3800),
            (65504.0, 0x7bff),
            (1e9, 0x7bff),
            (f32::NAN, 0),
            (6.103_515_6e-5, 0x0400),     // smallest normal
            (5.960_464_5e-8, 0x0001),     // smallest subnormal
            (1.0 + 1.0 / 2048.0, 0x3c00), // a tie rounds to even
            (1.0 + 3.0 / 2048.0, 0x3c02),
        ] {
            assert_eq!(f16_bits(v), bits, "{v}");
        }
        for v in [0.001f32, 0.18, 1.7, 12.5, 333.3, 40000.0] {
            assert!((f16_value(f16_bits(v)) / v - 1.0).abs() < 1.0 / 2048.0, "{v}");
        }
    }

    #[test]
    fn an_hdr_screen_gets_the_highlights_and_everything_else_at_sdr_white() {
        let pic = bright_right_half(8, 4, 255, 4.0, 4.0);
        let g = Geometry::new((8, 4), Orientation::Normal, &[]);
        let page = |dest| Page { picture: &pic, uv: g.display_to_stored_uv(), adjusts: &[], dest };
        let mut f = Frame::new(12, 4);
        let target = HdrTarget { headroom: 5.0, sdr_white: 2.5 };
        assert!(f.set_hdr(Some(target)));
        assert!(!f.set_hdr(Some(target)), "unchanged");
        let style = Style { background: [255, 0, 0], ..Style::default() };
        render(&mut f, &[page(ScreenRect { x: 0.0, y: 0.0, width: 8.0, height: 4.0 })], None, &style);
        let mut out = vec![[0u16; 4]; 12 * 4];
        f.scrgb_into(0..f.height() as usize, &mut out);
        let at = |out: &[[u16; 4]], x: usize, y: usize| out[y * 12 + x].map(f16_value);
        // the 8-bit frame is what an SDR screen shows: both halves white
        assert_eq!((f.rgb(1, 1), f.rgb(6, 1)), ([255; 3], [255; 3]));
        // on the HDR screen: SDR white, the highlight 4x brighter (inside the headroom), and the
        // background at SDR white too
        assert_eq!(at(&out, 1, 1), [2.5, 2.5, 2.5, 1.0]);
        assert_eq!(at(&out, 6, 1), [10.0, 10.0, 10.0, 1.0]);
        assert_eq!(at(&out, 10, 1), [2.5, 0.0, 0.0, 1.0]);

        // a screen with less headroom than the image: its peak is brought down to the screen's
        f.set_hdr(Some(HdrTarget { headroom: 2.0, sdr_white: 1.0 }));
        render(&mut f, &[page(ScreenRect { x: 0.0, y: 0.0, width: 8.0, height: 4.0 })], None, &style);
        f.scrgb_into(0..f.height() as usize, &mut out);
        let top = at(&out, 6, 1)[0];
        assert!((top - 2.0).abs() < 0.01, "{top}");
        assert_eq!(at(&out, 1, 1)[0], 1.0, "below the knee: unchanged");

        // a selection dims outside it on the HDR screen as well
        let sel = ScreenRect { x: 0.0, y: 0.0, width: 2.0, height: 2.0 };
        render(&mut f, &[page(ScreenRect { x: 0.0, y: 0.0, width: 8.0, height: 4.0 })], Some(sel), &style);
        f.scrgb_into(0..f.height() as usize, &mut out);
        assert_eq!(at(&out, 1, 1)[0], 1.0);
        assert!((at(&out, 1, 3)[0] - SELECTION_DIM as f32).abs() < 1e-3, "{:?}", at(&out, 1, 3));

        // a label's plate covers the highlights under it
        let label = Label { width: 2, height: 1, coverage: vec![0, 0] };
        draw_label(&mut f, &label, 0, (2, 1));
        f.scrgb_into(0..f.height() as usize, &mut out);
        let plate = f.rgb(5, 3)[0];
        assert!(plate < 100);
        assert_eq!(
            at(&out, 5, 3)[0],
            f16_value(f16_bits(srgb_decode(plate as f32 / 255.0))),
            "plate over the bright half"
        );

        // no HDR target: nothing kept for it, and scRGB is the 8-bit frame at 1.0
        assert!(f.set_hdr(None));
        render(&mut f, &[page(ScreenRect { x: 0.0, y: 0.0, width: 8.0, height: 4.0 })], None, &style);
        f.scrgb_into(0..f.height() as usize, &mut out);
        assert_eq!(at(&out, 6, 1), [1.0; 4]);
    }

    #[test]
    fn scrgb_comes_a_strip_of_rows_at_a_time() {
        let mut f = Frame::new(3, 4);
        render(&mut f, &[], None, &Style { background: [255, 255, 255], ..Style::default() });
        // a dark plate over the bottom-left corner: rows 2 and 3
        draw_label(&mut f, &Label { width: 0, height: 0, coverage: vec![] }, 0, (1, 1));
        let white = [F16_ONE; 4];
        let mut out = vec![[7u16; 4]; 2 * 3];
        f.scrgb_into(0..2, &mut out);
        assert_eq!(out, [white; 6]);
        f.scrgb_into(2..4, &mut out);
        assert!(out[0][0] < F16_ONE && out[2] == white, "{out:?}");
    }

    #[test]
    fn a_picture_without_gains_is_the_8_bit_frame_on_an_hdr_screen() {
        let img = coords(4, 4);
        let pic = Picture::new(&img, false);
        let g = Geometry::new((4, 4), Orientation::Normal, &[]);
        let mut f = Frame::new(4, 4);
        f.set_hdr(Some(HdrTarget { headroom: 4.0, sdr_white: 2.0 }));
        let page = Page {
            picture: &pic,
            uv: g.display_to_stored_uv(),
            adjusts: &[],
            dest: ScreenRect { x: 0.0, y: 0.0, width: 4.0, height: 4.0 },
        };
        render(&mut f, &[page], None, &Style::default());
        assert!(f.hdr.as_ref().unwrap().pixels.iter().all(|p| p[3] == 0));
    }

    #[test]
    fn shrunk_highlights_come_from_a_gain_level_of_the_same_size() {
        let pic = bright_right_half(64, 32, 200, 8.0, 8.0);
        let g = Geometry::new((64, 32), Orientation::Normal, &[]);
        let mut f = Frame::new(16, 8);
        f.set_hdr(Some(HdrTarget { headroom: 16.0, sdr_white: 1.0 }));
        let page = Page {
            picture: &pic,
            uv: g.display_to_stored_uv(),
            adjusts: &[],
            dest: ScreenRect { x: 0.0, y: 0.0, width: 16.0, height: 8.0 },
        };
        render(&mut f, &[page], None, &Style::default());
        {
            let level = pic.level.lock().unwrap();
            let level = level.as_ref().unwrap();
            assert_eq!(level.k, 2);
            let gain = level.gain.as_ref().expect("gains kept with the level");
            assert_eq!((gain.width(), gain.height()), (16, 8));
        }
        let mut out = vec![[0u16; 4]; 16 * 8];
        f.scrgb_into(0..f.height() as usize, &mut out);
        let lin = srgb_decode(200.0 / 255.0);
        assert!((f16_value(out[3 * 16 + 2][0]) - lin).abs() < 1e-3, "left: no gain");
        assert!((f16_value(out[3 * 16 + 13][0]) / (lin * 8.0) - 1.0).abs() < 2e-3, "right: 8x");
        // drawn again without an HDR screen, the level drops the gains it no longer needs
        f.set_hdr(None);
        let page = Page {
            picture: &pic,
            uv: g.display_to_stored_uv(),
            adjusts: &[],
            dest: ScreenRect { x: 0.0, y: 0.0, width: 16.0, height: 8.0 },
        };
        render(&mut f, &[page], None, &Style::default());
        assert!(pic.level.lock().unwrap().as_ref().unwrap().gain.is_none());
    }

    #[test]
    fn a_new_first_page_does_not_take_the_second_pages_region() {
        let img = noisy_alpha(50, 40);
        let (a, b, c) = (Picture::new(&img, true), Picture::new(&img, true), Picture::new(&img, true));
        let g = Geometry::new((50, 40), Orientation::Normal, &[]);
        let page = |picture, x| Page {
            picture,
            uv: g.display_to_stored_uv(),
            adjusts: &[],
            dest: ScreenRect { x, y: 2.0, width: 25.0, height: 20.0 },
        };
        let mut f = Frame::new(60, 30);
        f.keep_resampled(true);
        render(&mut f, &[page(&a, 0.0), page(&b, 30.0)], None, &Style::default());
        let second = f.resampled[1].pixels.as_ptr();
        // the left page changes, the right one does not
        render(&mut f, &[page(&c, 0.0), page(&b, 30.0)], None, &Style::default());
        assert_eq!(f.resampled.len(), 2);
        assert!(f.resampled[0].key.picture == c.id && f.resampled[1].key.picture == b.id);
        assert_eq!(f.resampled[1].pixels.as_ptr(), second, "the unchanged page is not resampled again");
        let mut fresh = Frame::new(60, 30);
        render(&mut fresh, &[page(&c, 0.0), page(&b, 30.0)], None, &Style::default());
        assert_eq!(f.pixels(), fresh.pixels());
    }
    /// The renderer's original behaviour: fill the whole background, then draw each page.
    fn render_full_fill_reference(frame: &mut Frame, pages: &[Page<'_>], selection: Option<ScreenRect>, style: &Style) {
        frame.pixels.fill(pack(style.background));
        if let Some(l) = &mut frame.hdr {
            l.pixels.fill([0; 4]);
        }
        let mut previous = std::mem::take(&mut frame.resampled);
        for (i, page) in pages.iter().enumerate() {
            let last = i + 1 == pages.len();
            let span = page_span(page, frame.width, frame.height);
            if let Some(r) = draw_page(frame, &mut previous, page, span, last, selection, style) {
                frame.resampled.push(r);
            }
        }
        if !frame.keep {
            frame.release();
        }
    }

    fn assert_render_matches_full_fill(
        case: &str,
        w: u32,
        h: u32,
        pages: &[Page<'_>],
        selection: Option<ScreenRect>,
        style: &Style,
    ) {
        let mut got = Frame::new(w, h);
        let mut want = Frame::new(w, h);
        render(&mut got, pages, selection, style);
        render_full_fill_reference(&mut want, pages, selection, style);
        assert_eq!(got.pixels(), want.pixels(), "{case} ({w}x{h})");
    }

    #[test]
    fn render_matches_full_fill_across_layouts_and_overlays() {
        let style = Style { background: [17, 29, 43], ..Style::default() };
        let img_a = noisy_alpha(50, 40);
        let img_b = noisy_alpha(30, 50);
        let opaque = Picture::new(&img_a, false);
        let alpha = Picture::new(&img_a, true);
        let second = Picture::new(&img_b, true);
        let id_uv = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];

        // opaque full-bleed
        let full = ScreenRect { x: 0.0, y: 0.0, width: 64.0, height: 48.0 };
        let page = Page { picture: &opaque, uv: id_uv, adjusts: &[], dest: full };
        assert_render_matches_full_fill("opaque full-bleed", 64, 48, &[page], None, &style);

        // letterboxed
        let letter = ScreenRect { x: 6.0, y: 5.0, width: 40.0, height: 30.0 };
        let page = Page { picture: &opaque, uv: id_uv, adjusts: &[], dest: letter };
        assert_render_matches_full_fill("opaque letterboxed", 64, 48, &[page], None, &style);

        // alpha, full-bleed and letterboxed
        let page = Page { picture: &alpha, uv: id_uv, adjusts: &[], dest: full };
        assert_render_matches_full_fill("alpha full-bleed", 64, 48, &[page], None, &style);
        let page = Page { picture: &alpha, uv: id_uv, adjusts: &[], dest: letter };
        assert_render_matches_full_fill("alpha letterboxed", 64, 48, &[page], None, &style);

        // all 8 EXIF orientations, with an odd-sized destination away from the edges
        let dest = ScreenRect { x: 3.0, y: 2.0, width: 55.0, height: 43.0 };
        for o in Orientation::ALL {
            let g = Geometry::new((50, 40), o, &[]);
            let page = Page { picture: &alpha, uv: g.display_to_stored_uv(), adjusts: &[], dest };
            assert_render_matches_full_fill(&format!("rotated {o:?}"), 61, 47, &[page], None, &style);
        }

        // selection dimming, opaque and alpha, full-bleed and letterboxed
        let sel = ScreenRect { x: 10.0, y: 8.0, width: 20.0, height: 17.0 };
        let page = Page { picture: &opaque, uv: id_uv, adjusts: &[], dest: full };
        assert_render_matches_full_fill("opaque dimmed", 64, 48, &[page], Some(sel), &style);
        let page = Page { picture: &alpha, uv: id_uv, adjusts: &[], dest: letter };
        assert_render_matches_full_fill("alpha dimmed", 64, 48, &[page], Some(sel), &style);

        // two-page spread: full coverage and with a gap between the pages
        let left = ScreenRect { x: 0.0, y: 0.0, width: 32.0, height: 48.0 };
        let right = ScreenRect { x: 32.0, y: 0.0, width: 32.0, height: 48.0 };
        let pages = [
            Page { picture: &opaque, uv: id_uv, adjusts: &[], dest: left },
            Page { picture: &second, uv: id_uv, adjusts: &[], dest: right },
        ];
        assert_render_matches_full_fill("two-page spread", 64, 48, &pages, None, &style);
        let left_gap = ScreenRect { x: 0.0, y: 0.0, width: 30.0, height: 48.0 };
        let right_gap = ScreenRect { x: 34.0, y: 0.0, width: 30.0, height: 48.0 };
        let pages = [
            Page { picture: &opaque, uv: id_uv, adjusts: &[], dest: left_gap },
            Page { picture: &alpha, uv: id_uv, adjusts: &[], dest: right_gap },
        ];
        assert_render_matches_full_fill("two-page spread with gap", 64, 48, &pages, Some(sel), &style);

        // off-screen, zero-sized and degenerate pages leave the background untouched
        let off = ScreenRect { x: -100.0, y: -100.0, width: 20.0, height: 20.0 };
        let zero = ScreenRect { x: 10.0, y: 10.0, width: 0.0, height: 20.0 };
        let pages = [
            Page { picture: &opaque, uv: id_uv, adjusts: &[], dest: off },
            Page { picture: &alpha, uv: id_uv, adjusts: &[], dest: zero },
        ];
        assert_render_matches_full_fill("offscreen pages", 64, 48, &pages, None, &style);

        // tiny and odd frames
        for (w, h) in [(1u32, 1u32), (3, 5), (5, 3)] {
            let dest = ScreenRect { x: 0.0, y: 0.0, width: w as f64, height: h as f64 };
            let page = Page { picture: &alpha, uv: id_uv, adjusts: &[], dest };
            assert_render_matches_full_fill("tiny", w, h, &[page], None, &style);
        }
    }

    #[test]
    fn resized_frames_reuse_capacity_and_match_full_fill() {
        let img = noisy_alpha(50, 40);
        let pic = Picture::new(&img, true);
        let id_uv = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let style = Style { background: [3, 7, 11], ..Style::default() };
        let mut got = Frame::new(10, 10);
        for (w, h) in [(64u32, 48u32), (63, 47), (1, 1), (3, 5), (64, 48), (64, 50), (65, 48), (32, 24)] {
            got.resize(w, h);
            let mut want = Frame::new(w, h);
            let dest = ScreenRect { x: 0.0, y: 0.0, width: w as f64, height: h as f64 };
            let page = Page { picture: &pic, uv: id_uv, adjusts: &[], dest };
            render(&mut got, std::slice::from_ref(&page), None, &style);
            render_full_fill_reference(&mut want, std::slice::from_ref(&page), None, &style);
            assert_eq!(got.pixels(), want.pixels(), "resized to {w}x{h}");
        }

        // oscillating the size by one pixel keeps the allocation (no new page faults)
        let mut f = Frame::new(64, 48);
        f.resize(65, 48);
        let ptr = f.pixels.as_ptr();
        for (w, h) in [(64, 48), (65, 48), (64, 48), (65, 48)] {
            f.resize(w, h);
            assert_eq!(f.pixels.as_ptr(), ptr, "allocation reused at {w}x{h}");
        }
        // growing far past the frame releases the oversized allocation on the next shrink
        f.resize(5000, 5000);
        assert_eq!(f.pixels().len(), 25_000_000);
        f.resize(32, 24);
        assert!(f.pixels.capacity() <= 32 * 24 * 4, "oversized capacity released: {}", f.pixels.capacity());
    }

    #[cfg(windows)]
    #[test]
    fn only_the_drawing_threads_run_above_normal_priority() {
        use windows::Win32::System::Threading::{
            GetCurrentThread, GetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_NORMAL,
        };
        let priority = || unsafe { GetThreadPriority(GetCurrentThread()) };
        let drawing = ui_pool().broadcast(|_| priority());
        assert!(drawing.iter().all(|p| *p == THREAD_PRIORITY_ABOVE_NORMAL.0), "{drawing:?}");
        // decoding the picture being opened runs here: it must not yield to other programs
        let global = rayon::broadcast(|_| priority());
        assert!(global.iter().all(|p| *p == THREAD_PRIORITY_NORMAL.0), "{global:?}");
    }

    #[test]
    fn drawing_on_the_ui_pool_gives_the_same_pixels_as_the_global_pool() {
        let img = noisy_alpha(257, 193);
        let gains: Vec<u16> =
            (0..193 * 257).map(|i| if i % 5 == 0 { HdrGain::encode(2.0 + (i % 7) as f32) } else { 0 }).collect();
        let gain = HdrGain::new(257, 193, 8.0, gains).unwrap();
        let pic = Picture::new(&img, true);
        let gain_pic = Picture::with_gain(&img, true, Some(&gain));
        let g = Geometry::new((257, 193), Orientation::Normal, &[]);
        let style = Style { background: [12, 34, 56], ..Style::default() };
        let sel = ScreenRect { x: 20.0, y: 15.0, width: 100.0, height: 70.0 };
        let adjust = [Adjust { brightness: 0.1, contrast: 0.2, gamma: 1.3, saturation: -0.3, temperature: 0.1 }];
        let target = HdrTarget { headroom: 4.0, sdr_white: 2.0 };
        let cases = [
            ("plain", &pic, ScreenRect { x: 1.5, y: 2.0, width: 250.0, height: 180.0 }),
            ("gain, shrunk to a level", &gain_pic, ScreenRect { x: 0.0, y: 0.0, width: 64.0, height: 48.0 }),
            ("gain, enlarged", &gain_pic, ScreenRect { x: -10.0, y: -6.0, width: 280.0, height: 210.0 }),
        ];
        for (name, picture, dest) in cases {
            let page = Page { picture, uv: g.display_to_stored_uv(), adjusts: &adjust, dest };
            let page = std::slice::from_ref(&page);
            let mut old = Frame::new(300, 220);
            let mut new = Frame::new(300, 220);
            old.set_hdr(Some(target));
            new.set_hdr(Some(target));
            render_inner(&mut old, page, Some(sel), &style);
            render(&mut new, page, Some(sel), &style);
            assert_eq!(old.pixels(), new.pixels(), "{name}: 8-bit pixels");
            assert_eq!(old.hdr.as_ref().unwrap().pixels, new.hdr.as_ref().unwrap().pixels, "{name}: HDR layer");
            let mut old_scrgb = vec![[0u16; 4]; 300 * 220];
            let mut new_scrgb = vec![[0u16; 4]; 300 * 220];
            old.scrgb_into_inner(0..220, &mut old_scrgb);
            new.scrgb_into(0..220, &mut new_scrgb);
            assert_eq!(old_scrgb, new_scrgb, "{name}: scRGB");
        }

        // picture conversion (Rgba16 -> Rgba8) through both paths
        let samples: Vec<u16> = (0..300 * 200 * 4).map(|i| (i * 37 % 65536) as u16).collect();
        let wide = ImageBuf::new(300, 200, PixelFormat::Rgba16, bytemuck::cast_slice(&samples).to_vec()).unwrap();
        let old = Picture::with_gain_inner(&wide, true, None);
        let new = Picture::with_gain(&wide, true, None);
        assert_eq!(old.image().data(), new.image().data(), "RGBA16 picture conversion");
        assert_eq!((old.has_alpha(), new.has_alpha()), (true, true));
    }

    #[test]
    fn a_redraw_finishes_while_the_global_pool_is_blocked_by_background_jobs() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::{Condvar, mpsc};

        let img = noisy_alpha(320, 240);
        let pic = Picture::new(&img, true);
        let g = Geometry::new((320, 240), Orientation::Normal, &[]);
        let style = Style::default();
        let threads = rayon::current_num_threads();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let arrived = Arc::new(AtomicUsize::new(0));
        for _ in 0..threads {
            let (release, arrived) = (release.clone(), arrived.clone());
            rayon::spawn(move || {
                arrived.fetch_add(1, Ordering::SeqCst);
                let (lock, cv) = &*release;
                let mut go = lock.lock().unwrap();
                while !*go {
                    go = cv.wait(go).unwrap();
                }
            });
        }
        while arrived.load(Ordering::SeqCst) < threads {
            std::thread::yield_now();
        }

        let (tx, rx) = mpsc::channel();
        let draw = std::thread::spawn(move || {
            let mut frame = Frame::new(1920, 1080);
            let dest = ScreenRect { x: 0.0, y: 0.0, width: 1920.0, height: 1080.0 };
            let page = Page { picture: &pic, uv: g.display_to_stored_uv(), adjusts: &[], dest };
            render(&mut frame, &[page], None, &style);
            tx.send(frame.rgb(0, 0)).unwrap();
        });
        let done = rx.recv_timeout(std::time::Duration::from_secs(5));
        {
            let (lock, cv) = &*release;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        draw.join().unwrap();
        assert!(done.is_ok(), "the redraw waited for the blocked global pool");
    }

    #[test]
    fn hdr_fill_skips_only_pages_with_gains() {
        let pic = bright_right_half(8, 4, 200, 4.0, 4.0);
        let plain =
            Picture::new(&ImageBuf::new(8, 4, PixelFormat::Rgba8, [100, 110, 120, 255].repeat(32)).unwrap(), false);
        let g = Geometry::new((8, 4), Orientation::Normal, &[]);
        let target = HdrTarget { headroom: 8.0, sdr_white: 1.0 };
        let style = Style { background: [255, 0, 0], ..Style::default() };
        for (name, pages) in [
            (
                "gain page covering part",
                vec![Page {
                    picture: &pic,
                    uv: g.display_to_stored_uv(),
                    adjusts: &[],
                    dest: ScreenRect { x: 2.0, y: 1.0, width: 4.0, height: 2.0 },
                }],
            ),
            (
                "gain and plain page",
                vec![
                    Page {
                        picture: &plain,
                        uv: g.display_to_stored_uv(),
                        adjusts: &[],
                        dest: ScreenRect { x: 0.0, y: 0.0, width: 4.0, height: 4.0 },
                    },
                    Page {
                        picture: &pic,
                        uv: g.display_to_stored_uv(),
                        adjusts: &[],
                        dest: ScreenRect { x: 4.0, y: 0.0, width: 4.0, height: 4.0 },
                    },
                ],
            ),
        ] {
            let mut got = Frame::new(8, 4);
            let mut want = Frame::new(8, 4);
            got.set_hdr(Some(target));
            want.set_hdr(Some(target));
            render(&mut got, &pages, None, &style);
            render_full_fill_reference(&mut want, &pages, None, &style);
            assert_eq!(got.pixels(), want.pixels(), "{name}: 8-bit frame");
            assert_eq!(got.hdr.as_ref().unwrap().pixels, want.hdr.as_ref().unwrap().pixels, "{name}: HDR layer");
        }
    }
}

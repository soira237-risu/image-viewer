use std::sync::Arc;

use rayon::prelude::*;

use crate::tone::{HdrGain, ToneCurve, hdr_peak};
use crate::{Error, PARALLEL_PIXELS, Result, split_across_threads};

/// Largest single pixel buffer the pipeline will allocate (4 GiB).
///
/// Beyond this a decode must reduce its output instead of allocating.
pub const MAX_BUFFER_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Interleaved RGBA pixel layouts. Every buffer is RGBA so the renderer and the edit
/// operations deal with a single channel order; precision varies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 8 bits per channel, straight (non-premultiplied) alpha, sRGB-encoded.
    Rgba8,
    /// 16 bits per channel, native-endian `u16`.
    Rgba16,
    /// 32-bit float per channel, native-endian `f32`, linear for HDR sources.
    RgbaF32,
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Rgba8 => 4,
            PixelFormat::Rgba16 => 8,
            PixelFormat::RgbaF32 => 16,
        }
    }
}

/// A decoded, immutable image. Cloning is cheap: pixel data is shared through an `Arc`, so the
/// cache, the renderer and the editor can hold the same frame without copying it.
#[derive(Clone)]
pub struct ImageBuf {
    width: u32,
    height: u32,
    format: PixelFormat,
    // `Arc<Vec<u8>>` rather than `Arc<[u8]>`: converting a decoder's `Vec` into `Arc<[u8]>`
    // copies the whole buffer (tens of MB per photo), wrapping it in `Arc` does not.
    data: Arc<Vec<u8>>,
}

impl ImageBuf {
    /// Wraps tightly packed pixel data (`stride == width * bytes_per_pixel`).
    pub fn new(width: u32, height: u32, format: PixelFormat, data: Vec<u8>) -> Result<Self> {
        let data = Arc::new(data);
        let expected = Self::byte_len(width, height, format)?;
        if width == 0 || height == 0 {
            return Err(Error::decode("ImageBuf", format!("empty image {width}x{height}")));
        }
        if data.len() as u64 != expected {
            return Err(Error::decode(
                "ImageBuf",
                format!("buffer is {} bytes, {width}x{height} {format:?} needs {expected}", data.len()),
            ));
        }
        Ok(Self { width, height, format, data })
    }

    /// Bytes needed for a tightly packed buffer, or [`Error::TooLarge`] past [`MAX_BUFFER_BYTES`].
    pub fn byte_len(width: u32, height: u32, format: PixelFormat) -> Result<u64> {
        let bytes = width as u64 * height as u64 * format.bytes_per_pixel() as u64;
        if bytes > MAX_BUFFER_BYTES {
            return Err(Error::TooLarge { width, height, bytes });
        }
        Ok(bytes)
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn format(&self) -> PixelFormat {
        self.format
    }

    pub fn stride(&self) -> usize {
        self.width as usize * self.format.bytes_per_pixel()
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// An image of `T` samples (`u16` for [`PixelFormat::Rgba16`], `f32` for
    /// [`PixelFormat::RgbaF32`], `u8` for [`PixelFormat::Rgba8`]) written by `fill` straight into
    /// the one buffer the image keeps: no second buffer of samples to copy from.
    pub fn with_samples<T: bytemuck::Pod>(
        width: u32,
        height: u32,
        format: PixelFormat,
        fill: impl FnOnce(&mut [T]),
    ) -> Result<Self> {
        let len = Self::byte_len(width, height, format)? as usize;
        if format.bytes_per_pixel() != 4 * size_of::<T>() {
            return Err(Error::decode("ImageBuf", format!("{format:?} does not hold {}", std::any::type_name::<T>())));
        }
        let mut bytes = vec![0u8; len];
        match bytemuck::try_cast_slice_mut::<u8, T>(&mut bytes) {
            Ok(samples) => fill(samples),
            // an allocation not aligned for `T` (allocators align far more in practice)
            Err(_) => {
                let mut samples = vec![T::zeroed(); len / size_of::<T>()];
                fill(&mut samples);
                bytes.copy_from_slice(bytemuck::cast_slice(&samples));
            }
        }
        Self::new(width, height, format, bytes)
    }

    /// The pixel data, to change in place. It is copied first only while another `ImageBuf`
    /// shares it, so the others never see the change.
    pub fn data_mut(&mut self) -> &mut [u8] {
        Arc::make_mut(&mut self.data).as_mut_slice()
    }

    /// The pixel data, without copying when nothing else shares it.
    pub fn try_into_vec(self) -> std::result::Result<Vec<u8>, Self> {
        let Self { width, height, format, data } = self;
        Arc::try_unwrap(data).map_err(|data| Self { width, height, format, data })
    }

    /// Brightness the image's highlights reach in multiples of SDR white ([`crate::hdr_peak`]):
    /// above 1 only for float images.
    pub fn highlight_peak(&self) -> f32 {
        match self.format {
            PixelFormat::RgbaF32 => hdr_peak(bytemuck::cast_slice(&self.data)),
            _ => 1.0,
        }
    }

    /// The curve [`Self::rgba8_into`] maps float pixels through for an SDR screen: fitted to
    /// [`Self::highlight_peak`] (it changes nothing for integer pixels).
    pub fn tone_curve(&self) -> ToneCurve {
        ToneCurve::new(self.highlight_peak(), 1.0)
    }

    /// Writes pixels `first..first + out.len() / 4` as 8-bit RGBA (see [`Self::to_rgba8`]), so
    /// large images can be converted in parallel slices. Float pixels go through `curve` (the
    /// image's [`Self::tone_curve`]), then are sRGB-encoded.
    pub fn rgba8_into(&self, first: usize, out: &mut [u8], curve: &ToneCurve) {
        let n = out.len();
        match self.format {
            PixelFormat::Rgba8 => out.copy_from_slice(&self.data[first * 4..first * 4 + n]),
            PixelFormat::Rgba16 => {
                let src: &[u16] = &bytemuck::cast_slice(&self.data)[first * 4..first * 4 + n];
                for (o, &v) in out.iter_mut().zip(src) {
                    *o = ((v as u32 + 128) / 257) as u8;
                }
            }
            PixelFormat::RgbaF32 => {
                let enc = |c: f32| (srgb_encode(c.clamp(0.0, 1.0)) * 255.0 + 0.5) as u8;
                let src: &[f32] = &bytemuck::cast_slice(&self.data)[first * 4..first * 4 + n];
                for (o, p) in out.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                    let [r, g, b] = curve.apply([p[0], p[1], p[2]]);
                    o.copy_from_slice(&[enc(r), enc(g), enc(b), (p[3].clamp(0.0, 1.0) * 255.0 + 0.5) as u8]);
                }
            }
        }
    }

    /// Writes, for pixels `first..first + out.len()`, how much `curve` darkens them (an
    /// [`HdrGain`] sample each): what an HDR screen multiplies the 8-bit pixels' light by to show
    /// the image's own. Only float images have any (others are left at no gain).
    pub fn gains_into(&self, first: usize, out: &mut [u16], curve: &ToneCurve) {
        if self.format != PixelFormat::RgbaF32 {
            out.fill(0);
            return;
        }
        let src: &[f32] = bytemuck::cast_slice(&self.data);
        let apply = |offset: usize, chunk: &mut [u16]| {
            let start = (first + offset) * 4;
            let pixels = &src[start..start + chunk.len() * 4];
            for (o, p) in chunk.iter_mut().zip(pixels.as_chunks::<4>().0) {
                *o = HdrGain::encode(curve.gain([p[0], p[1], p[2]]));
            }
        };
        if split_across_threads(out.len()) {
            out.par_chunks_mut(PARALLEL_PIXELS).enumerate().for_each(|(i, chunk)| apply(i * PARALLEL_PIXELS, chunk));
        } else {
            apply(0, out);
        }
    }

    /// The pixels as 8-bit RGBA: borrowed when already 8-bit, rounded from 16-bit, and from
    /// (linear) float tone-mapped for an SDR screen ([`Self::tone_curve`]) and sRGB-encoded.
    pub fn to_rgba8(&self) -> std::borrow::Cow<'_, [u8]> {
        use std::borrow::Cow;
        match self.format {
            PixelFormat::Rgba8 => Cow::Borrowed(&self.data),
            _ => {
                let pixels = self.width as usize * self.height as usize;
                let mut out = vec![0u8; pixels * 4];
                let curve = self.tone_curve();
                if split_across_threads(pixels) {
                    out.par_chunks_mut(PARALLEL_PIXELS * 4)
                        .enumerate()
                        .for_each(|(i, chunk)| self.rgba8_into(i * PARALLEL_PIXELS, chunk, &curve));
                } else {
                    self.rgba8_into(0, &mut out, &curve);
                }
                Cow::Owned(out)
            }
        }
    }

    /// Whether every pixel is fully opaque.
    pub fn is_opaque(&self) -> bool {
        fn all_opaque<T: Copy + Send + Sync>(data: &[T], opaque: impl Fn(T) -> bool + Sync) -> bool {
            let pixels = data.as_chunks::<4>().0;
            if split_across_threads(pixels.len()) {
                pixels.par_chunks(PARALLEL_PIXELS).all(|chunk| chunk.iter().all(|p| opaque(p[3])))
            } else {
                pixels.iter().all(|p| opaque(p[3]))
            }
        }
        match self.format {
            PixelFormat::Rgba8 => all_opaque(&self.data, |a| a == u8::MAX),
            PixelFormat::Rgba16 => all_opaque(bytemuck::cast_slice::<u8, u16>(&self.data), |a| a == u16::MAX),
            PixelFormat::RgbaF32 => all_opaque(bytemuck::cast_slice::<u8, f32>(&self.data), |a| a >= 1.0),
        }
    }

    /// Size of the pixel data in bytes (what a cache charges for this image).
    pub fn memory_size(&self) -> usize {
        self.data.len()
    }
}

/// Linear light (0..1) → sRGB-encoded (0..1).
pub fn srgb_encode(c: f32) -> f32 {
    if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }
}

/// sRGB-encoded (0..1) → linear light (0..1).
pub fn srgb_decode(c: f32) -> f32 {
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

impl std::fmt::Debug for ImageBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageBuf")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_mismatched_length() {
        assert!(ImageBuf::new(2, 2, PixelFormat::Rgba8, vec![0u8; 15]).is_err());
        let img = ImageBuf::new(2, 2, PixelFormat::Rgba8, vec![0u8; 16]).unwrap();
        assert_eq!(img.stride(), 8);
        assert_eq!(img.memory_size(), 16);
    }

    #[test]
    fn samples_are_written_in_place_and_converted_in_slices() {
        let img = ImageBuf::with_samples::<u16>(2, 1, PixelFormat::Rgba16, |s| {
            s.copy_from_slice(&[0, 257, 65535, 65535, 32896, 128, 127, 65535]);
        })
        .unwrap();
        assert_eq!(bytemuck::cast_slice::<u8, u16>(img.data())[1], 257);
        assert_eq!(&*img.to_rgba8(), &[0, 1, 255, 255, 128, 0, 0, 255]);
        let mut second = [0u8; 4];
        img.rgba8_into(1, &mut second, &ToneCurve::SDR_CLIP);
        assert_eq!(second, [128, 0, 0, 255]);
        assert!(ImageBuf::with_samples::<u16>(2, 1, PixelFormat::RgbaF32, |_| {}).is_err(), "wrong sample type");

        let shared = img.clone();
        let img = img.try_into_vec().expect_err("shared with `shared`");
        drop(shared);
        assert_eq!(img.try_into_vec().unwrap().len(), 16);
    }

    #[test]
    fn float_highlights_are_tone_mapped_and_their_gain_kept() {
        // linear: SDR white, a highlight at 8x with a hue, black; the last pixel half transparent
        let img = ImageBuf::with_samples::<f32>(4, 1, PixelFormat::RgbaF32, |s| {
            s.copy_from_slice(&[1.0, 1.0, 1.0, 1.0, 8.0, 4.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.2, 0.2, 0.2, 0.5]);
        })
        .unwrap();
        let curve = img.tone_curve();
        assert!(curve.compresses());
        let px = img.to_rgba8();
        assert!(px[0] < 255 && px[0] > 200, "SDR white sits under the highlight: {}", px[0]);
        assert!(px[4] >= 250, "the highlight is near the brightest the screen shows: {}", px[4]);
        // hue kept: green is half of red in linear light
        let lin = |v: u8| srgb_decode(v as f32 / 255.0);
        assert!((lin(px[5]) / lin(px[4]) - 0.5).abs() < 0.01, "{:?}", &px[4..8]);
        assert_eq!(&px[8..12], &[0, 0, 0, 255]);
        assert_eq!(px[15], 128);
        let mut gains = [0u16; 4];
        img.gains_into(0, &mut gains, &curve);
        // the 8-bit pixel's light times its gain is the light the image holds
        let back = lin(px[4]) * HdrGain::decode(gains[1]);
        assert!((back / 8.0 - 1.0).abs() < 0.01, "{back}");
        assert!(HdrGain::decode(gains[0]) > 1.0);
        assert_eq!(gains[2], 0);
        // an SDR float image is not darkened and has no gain
        let flat = ImageBuf::with_samples::<f32>(1, 1, PixelFormat::RgbaF32, |s| s.copy_from_slice(&[0.5; 4])).unwrap();
        assert_eq!((flat.highlight_peak(), flat.tone_curve()), (1.0, ToneCurve::new(1.0, 1.0)));
        assert_eq!(&*flat.to_rgba8(), &[188, 188, 188, 128]);
        let mut gain = [7u16];
        flat.gains_into(0, &mut gain, &flat.tone_curve());
        assert_eq!(gain, [0]);
    }

    #[test]
    fn rejects_empty_and_oversized() {
        assert!(ImageBuf::new(0, 2, PixelFormat::Rgba8, Vec::<u8>::new()).is_err());
        assert!(matches!(ImageBuf::byte_len(70_000, 70_000, PixelFormat::RgbaF32), Err(Error::TooLarge { .. })));
    }

    fn two_thread_pool() -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap()
    }

    fn f32_samples(pixels: usize) -> Vec<f32> {
        let mut data = Vec::with_capacity(pixels * 4);
        for i in 0..pixels {
            let p = match i % 31 {
                0 => [f32::NAN, 1.0, 2.0, 1.0],
                1 => [f32::INFINITY, 0.5, 0.0, 0.0],
                2 => [f32::NEG_INFINITY, -1.0, 0.3, 1.0],
                3 => [-2.5, 0.0, f32::NAN, f32::NAN],
                4 => [100.0, 50.0, 25.0, 0.5],
                5 => [1.0, 1.0, 1.0, 1.0],
                6 => [0.0, 0.0, 0.0, -1.0],
                _ => [
                    ((i * 37) % 1000) as f32 / 111.0,
                    ((i * 91) % 1000) as f32 / 313.0,
                    ((i * 13) % 1000) as f32 / 977.0,
                    if i % 7 == 0 { 0.0 } else { 1.0 },
                ],
            };
            data.extend_from_slice(&p);
        }
        data
    }

    #[test]
    fn parallel_to_rgba8_is_bit_identical_to_sequential() {
        let pool = two_thread_pool();
        let dims = [(1, 1), (33, 17), (1, 100_000), (100_000, 1), (333, 197), (1, 65_536)];
        for (w, h) in dims {
            let pixels = w as usize * h as usize;
            assert_eq!(pool.install(|| crate::split_across_threads(pixels)), pixels >= crate::PARALLEL_PIXELS);

            let mut d8 = Vec::with_capacity(pixels * 4);
            for i in 0..pixels {
                d8.extend_from_slice(&[i as u8, (i * 3) as u8, (i * 7) as u8, if i % 5 == 0 { 128 } else { 255 }]);
            }
            let img8 = ImageBuf::new(w, h, PixelFormat::Rgba8, d8).unwrap();
            assert_eq!(&*pool.install(|| img8.to_rgba8()), img8.data(), "Rgba8 {w}x{h}");

            let mut d16 = Vec::with_capacity(pixels * 4);
            for i in 0..pixels {
                d16.extend_from_slice(&[
                    (i * 211) as u16,
                    (i * 997) as u16,
                    u16::MAX - (i * 17 % 4096) as u16,
                    if i % 11 == 0 { 0 } else { u16::MAX },
                ]);
            }
            let img16 =
                ImageBuf::new(w, h, PixelFormat::Rgba16, bytemuck::cast_slice::<u16, u8>(&d16).to_vec()).unwrap();
            let curve16 = img16.tone_curve();
            let mut expect16 = vec![0u8; pixels * 4];
            img16.rgba8_into(0, &mut expect16, &curve16);
            assert_eq!(pool.install(|| img16.to_rgba8().into_owned()), expect16, "Rgba16 {w}x{h}");

            let d32 = f32_samples(pixels);
            let img32 =
                ImageBuf::new(w, h, PixelFormat::RgbaF32, bytemuck::cast_slice::<f32, u8>(&d32).to_vec()).unwrap();
            let curve32 = img32.tone_curve();
            let mut expect32 = vec![0u8; pixels * 4];
            img32.rgba8_into(0, &mut expect32, &curve32);
            assert_eq!(pool.install(|| img32.to_rgba8().into_owned()), expect32, "RgbaF32 {w}x{h}");
        }
    }

    #[test]
    fn parallel_gains_into_is_bit_identical_to_sequential() {
        let pool = two_thread_pool();
        let pixels = crate::PARALLEL_PIXELS + 37;
        assert!(pool.install(|| crate::split_across_threads(pixels)));
        let d = f32_samples(pixels);
        let img = ImageBuf::new(1, pixels as u32, PixelFormat::RgbaF32, bytemuck::cast_slice::<f32, u8>(&d).to_vec())
            .unwrap();
        let curve = img.tone_curve();
        let sequential = |first: usize, len: usize| -> Vec<u16> {
            let mut out = vec![0u16; len];
            let src = &d[first * 4..(first + len) * 4];
            for (o, p) in out.iter_mut().zip(src.as_chunks::<4>().0) {
                *o = HdrGain::encode(curve.gain([p[0], p[1], p[2]]));
            }
            out
        };
        let full = pool.install(|| {
            let mut gains = vec![0u16; pixels];
            img.gains_into(0, &mut gains, &curve);
            gains
        });
        assert_eq!(full, sequential(0, pixels));

        let (first, len) = (7, pixels - 10);
        let offset = pool.install(|| {
            let mut gains = vec![0u16; len];
            img.gains_into(first, &mut gains, &curve);
            gains
        });
        assert_eq!(offset, sequential(first, len));

        let img16 = ImageBuf::new(1, pixels as u32, PixelFormat::Rgba16, vec![0u8; pixels * 8]).unwrap();
        let mut zeros = vec![9u16; pixels];
        pool.install(|| img16.gains_into(0, &mut zeros, &curve));
        assert!(zeros.iter().all(|&v| v == 0));
    }

    #[test]
    fn parallel_is_opaque_matches_sequential_across_formats_and_edges() {
        let pool = two_thread_pool();
        let dims = [(1, 1), (33, 17), (1, 100_000), (100_000, 1), (257, 257)];
        for (w, h) in dims {
            let pixels = w as usize * h as usize;
            assert_eq!(pool.install(|| crate::split_across_threads(pixels)), pixels >= crate::PARALLEL_PIXELS);

            let mut d8 = vec![255u8; pixels * 4];
            for i in 0..pixels {
                d8[i * 4] = i as u8;
            }
            let opaque8 = ImageBuf::new(w, h, PixelFormat::Rgba8, d8.clone()).unwrap();
            assert!(pool.install(|| opaque8.is_opaque()), "Rgba8 {w}x{h}");
            for idx in [0, pixels / 2, pixels - 1] {
                let mut d = d8.clone();
                d[idx * 4 + 3] = 254;
                let img = ImageBuf::new(w, h, PixelFormat::Rgba8, d).unwrap();
                assert!(!pool.install(|| img.is_opaque()), "Rgba8 {w}x{h} at {idx}");
            }

            let mut d16 = vec![u16::MAX; pixels * 4];
            for i in 0..pixels {
                d16[i * 4] = i as u16;
            }
            let opaque16 =
                ImageBuf::new(w, h, PixelFormat::Rgba16, bytemuck::cast_slice::<u16, u8>(&d16).to_vec()).unwrap();
            assert!(pool.install(|| opaque16.is_opaque()), "Rgba16 {w}x{h}");
            for idx in [0, pixels / 2, pixels - 1] {
                let mut d = d16.clone();
                d[idx * 4 + 3] = 65_534;
                let img =
                    ImageBuf::new(w, h, PixelFormat::Rgba16, bytemuck::cast_slice::<u16, u8>(&d).to_vec()).unwrap();
                assert!(!pool.install(|| img.is_opaque()), "Rgba16 {w}x{h} at {idx}");
            }

            let mut d32 = vec![0f32; pixels * 4];
            for p in d32.as_chunks_mut::<4>().0 {
                p[3] = 1.0;
            }
            let opaque32 =
                ImageBuf::new(w, h, PixelFormat::RgbaF32, bytemuck::cast_slice::<f32, u8>(&d32).to_vec()).unwrap();
            assert!(pool.install(|| opaque32.is_opaque()), "RgbaF32 {w}x{h}");
            for (tag, alpha) in [("0.5", 0.5), ("nan", f32::NAN), ("neginf", f32::NEG_INFINITY)] {
                let mut d = d32.clone();
                d[(pixels / 2) * 4 + 3] = alpha;
                let img =
                    ImageBuf::new(w, h, PixelFormat::RgbaF32, bytemuck::cast_slice::<f32, u8>(&d).to_vec()).unwrap();
                assert!(!pool.install(|| img.is_opaque()), "RgbaF32 {w}x{h} {tag}");
            }
            let mut d = d32.clone();
            d[0] = 2.0;
            let img = ImageBuf::new(w, h, PixelFormat::RgbaF32, bytemuck::cast_slice::<f32, u8>(&d).to_vec()).unwrap();
            assert!(pool.install(|| img.is_opaque()), "RgbaF32 alpha above 1 is opaque");
        }
    }
}

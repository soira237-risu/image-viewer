use std::sync::Arc;

use crate::tone::{HdrGain, ToneCurve, hdr_peak};
use crate::{Error, Result};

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
        let src: &[f32] = &bytemuck::cast_slice(&self.data)[first * 4..(first + out.len()) * 4];
        for (o, p) in out.iter_mut().zip(src.as_chunks::<4>().0) {
            *o = HdrGain::encode(curve.gain([p[0], p[1], p[2]]));
        }
    }

    /// The pixels as 8-bit RGBA: borrowed when already 8-bit, rounded from 16-bit, and from
    /// (linear) float tone-mapped for an SDR screen ([`Self::tone_curve`]) and sRGB-encoded.
    pub fn to_rgba8(&self) -> std::borrow::Cow<'_, [u8]> {
        use std::borrow::Cow;
        match self.format {
            PixelFormat::Rgba8 => Cow::Borrowed(&self.data),
            _ => {
                let mut out = vec![0u8; self.width as usize * self.height as usize * 4];
                self.rgba8_into(0, &mut out, &self.tone_curve());
                Cow::Owned(out)
            }
        }
    }

    /// Whether every pixel is fully opaque.
    pub fn is_opaque(&self) -> bool {
        match self.format {
            PixelFormat::Rgba8 => self.data.as_chunks::<4>().0.iter().all(|p| p[3] == u8::MAX),
            PixelFormat::Rgba16 => {
                bytemuck::cast_slice::<u8, u16>(&self.data).as_chunks::<4>().0.iter().all(|p| p[3] == u16::MAX)
            }
            PixelFormat::RgbaF32 => {
                bytemuck::cast_slice::<u8, f32>(&self.data).as_chunks::<4>().0.iter().all(|p| p[3] >= 1.0)
            }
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
}

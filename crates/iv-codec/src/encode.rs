//! Encoders: each declares its options as data, so the CLI and the save dialog can validate and
//! present them without per-format code.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::Arc;

use image::codecs::bmp::BmpEncoder;
use image::codecs::gif::GifEncoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::codecs::qoi::QoiEncoder;
use image::codecs::tiff::TiffEncoder;
use image::codecs::webp::WebPEncoder;
use image::{DynamicImage, ImageEncoder, RgbImage, RgbaImage};
use iv_core::{CancelToken, Error, FormatId, ImageBuf, PixelFormat, Result};
use rayon::prelude::*;
// links the libjxl that `jxl_encode` and gamut-jxl call
use iv_libjxl as _;

/// What a value of an option may be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionKind {
    Int { min: i64, max: i64, default: i64 },
    Bool { default: bool },
    Choice { values: &'static [&'static str], default: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OptionSpec {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: OptionKind,
}

/// Option values, validated against an encoder's [`OptionSpec`]s. Missing keys use defaults.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EncodeOptions {
    values: BTreeMap<&'static str, i64>,
}

impl EncodeOptions {
    /// Parses `key=value` pairs (`quality=80`, `lossless=true`, `compression=best`).
    pub fn parse(specs: &[OptionSpec], pairs: &[String]) -> std::result::Result<Self, String> {
        let mut values = BTreeMap::new();
        for pair in pairs {
            let (k, v) = pair.split_once('=').ok_or_else(|| format!("expected key=value, got '{pair}'"))?;
            let spec = specs.iter().find(|s| s.key == k.trim()).ok_or_else(|| {
                let known: Vec<_> = specs.iter().map(|s| s.key).collect();
                format!(
                    "unknown option '{k}' (this format takes: {})",
                    if known.is_empty() { "none".into() } else { known.join(", ") }
                )
            })?;
            let v = v.trim();
            let parsed = match spec.kind {
                OptionKind::Int { min, max, .. } => {
                    let n: i64 = v.parse().map_err(|_| format!("{k}: '{v}' is not a number"))?;
                    if !(min..=max).contains(&n) {
                        return Err(format!("{k}: {n} is outside {min}..={max}"));
                    }
                    n
                }
                OptionKind::Bool { .. } => match v {
                    "true" | "1" | "yes" | "on" => 1,
                    "false" | "0" | "no" | "off" => 0,
                    _ => return Err(format!("{k}: '{v}' is not true/false")),
                },
                OptionKind::Choice { values: choices, .. } => choices
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(v))
                    .ok_or_else(|| format!("{k}: '{v}' is not one of {}", choices.join(", ")))?
                    as i64,
            };
            values.insert(spec.key, parsed);
        }
        Ok(Self { values })
    }

    /// The value of `key` in these option specs: the stored value, or its default.
    pub fn get(&self, specs: &[OptionSpec], key: &str) -> i64 {
        let spec = specs.iter().find(|s| s.key == key).expect("encoder reads only its own options");
        self.values.get(key).copied().unwrap_or(match spec.kind {
            OptionKind::Int { default, .. } => default,
            OptionKind::Bool { default } => default as i64,
            OptionKind::Choice { default, .. } => default as i64,
        })
    }
}

/// Metadata to embed, when the format can carry it.
#[derive(Clone, Debug, Default)]
pub struct Metadata {
    /// ICC profile describing the pixels.
    pub icc: Option<Vec<u8>>,
    /// Raw EXIF (TIFF structure, without the `Exif\0\0` prefix).
    pub exif: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub struct EncoderInfo {
    pub id: &'static str,
    pub format: FormatId,
    pub supports_alpha: bool,
    pub supports_16bit: bool,
    pub lossy: bool,
    /// Writes [`Metadata::icc`] into the file. Where it cannot, a caller that keeps metadata
    /// converts the pixels to sRGB first, so the file looks as the original did.
    pub embeds_icc: bool,
}

pub trait Encoder: Send + Sync {
    fn info(&self) -> &EncoderInfo;
    fn options(&self) -> &'static [OptionSpec];
    /// Encodes `img` (already prepared by [`prepare`]) with metadata where supported.
    fn encode(&self, img: &DynamicImage, opts: &EncodeOptions, meta: &Metadata) -> Result<Vec<u8>>;
    /// Stores the JPEG file `jpeg` without decoding it, when the format can hold a JPEG's DCT
    /// coefficients as they are (JPEG XL, which can also give the original file back). Metadata
    /// is whatever segments `jpeg` has. `None` when this format cannot, or `opts` ask for a
    /// pixel encode; an error when the encoder refuses this particular JPEG (the caller then
    /// encodes the pixels instead).
    fn recompress_jpeg(&self, jpeg: &[u8], opts: &EncodeOptions) -> Option<Result<Vec<u8>>> {
        let _ = (jpeg, opts);
        None
    }
}

fn err(id: &'static str, e: impl std::fmt::Display) -> Error {
    Error::Decode { codec: id, message: format!("encode: {e}") }
}

/// Pixels at which preparing an image is split across rayon threads.
const PARALLEL_PIXELS: usize = 64 * 1024;

/// Pixel bytes at which the PNG encoder switches from the serial png path to bands in rayon.
/// Below this the serial encoder is as fast and avoids the parallel overhead.
const PNG_PARALLEL_MIN_BYTES: usize = 2 * 1024 * 1024;

/// Whether preparing `pixels` pixels should be split across threads.
fn split_across_threads(pixels: usize) -> bool {
    pixels >= PARALLEL_PIXELS && rayon::current_num_threads() > 1
}

/// Strips alpha from `pixels` 16-bit RGBA pixels into RGB.
fn rgb16_from_rgba16(px: &[u16], pixels: usize) -> Vec<u16> {
    if split_across_threads(pixels) {
        let mut out = vec![0u16; pixels * 3];
        out.par_chunks_mut(PARALLEL_PIXELS * 3).enumerate().for_each(|(i, chunk)| {
            let first = i * PARALLEL_PIXELS;
            let src = &px[first * 4..(first + chunk.len() / 3) * 4];
            for (o, p) in chunk.as_chunks_mut::<3>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                *o = [p[0], p[1], p[2]];
            }
        });
        out
    } else {
        px.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect()
    }
}

/// Strips alpha from `pixels` 8-bit RGBA pixels into RGB.
fn rgb8_from_rgba8(rgba: &[u8], pixels: usize) -> Vec<u8> {
    if split_across_threads(pixels) {
        let mut out = vec![0u8; pixels * 3];
        out.par_chunks_mut(PARALLEL_PIXELS * 3).enumerate().for_each(|(i, chunk)| {
            let first = i * PARALLEL_PIXELS;
            let src = &rgba[first * 4..(first + chunk.len() / 3) * 4];
            for (o, p) in chunk.as_chunks_mut::<3>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                *o = [p[0], p[1], p[2]];
            }
        });
        out
    } else {
        rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect()
    }
}

/// Composites `pixels` 8-bit RGBA pixels over `background` into RGB.
fn composite_over_background(rgba: &[u8], pixels: usize, background: [u8; 3]) -> Vec<u8> {
    let blend = |p: &[u8; 4]| {
        let a = p[3] as u32;
        [0, 1, 2].map(|c| ((p[c] as u32 * a + background[c] as u32 * (255 - a) + 127) / 255) as u8)
    };
    if split_across_threads(pixels) {
        let mut out = vec![0u8; pixels * 3];
        out.par_chunks_mut(PARALLEL_PIXELS * 3).enumerate().for_each(|(i, chunk)| {
            let first = i * PARALLEL_PIXELS;
            let src = &rgba[first * 4..(first + chunk.len() / 3) * 4];
            for (o, p) in chunk.as_chunks_mut::<3>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                *o = blend(p);
            }
        });
        out
    } else {
        rgba.as_chunks::<4>().0.iter().flat_map(blend).collect()
    }
}

/// The pixels [`prepare`] made, widened to RGBA the way a decoder gives them back: RGB becomes
/// opaque RGBA, RGB/RGBA 8/16-bit keep their samples. For previews of lossless encodes, which
/// need no second full-resolution decode to show what was written.
pub fn prepared_pixels(prepared: DynamicImage) -> Result<ImageBuf> {
    crate::builtin::image_rs::to_image_buf(prepared)
}

/// Converts pixels to what the encoder accepts: 16-bit only where supported, alpha dropped when
/// the image is opaque (smaller files) and composited over `background` when the format has no
/// alpha.
///
/// Each result is made in one pass straight from `img`'s pixels: no intermediate full copy.
pub fn prepare(img: &ImageBuf, info: &EncoderInfo, background: [u8; 3]) -> DynamicImage {
    let (w, h) = (img.width(), img.height());
    let pixels = w as usize * h as usize;
    let opaque = img.is_opaque();
    if img.format() == PixelFormat::Rgba16 && info.supports_16bit {
        let px: &[u16] = bytemuck::cast_slice(img.data());
        if opaque || !info.supports_alpha {
            let rgb = rgb16_from_rgba16(px, pixels);
            return DynamicImage::ImageRgb16(image::ImageBuffer::from_raw(w, h, rgb).expect("buffer matches size"));
        }
        return DynamicImage::ImageRgba16(
            image::ImageBuffer::from_raw(w, h, px.to_vec()).expect("buffer matches size"),
        );
    }
    // 8-bit (16-bit and float rounded down to it), read without a converted copy when it already is
    let rgba = img.to_rgba8();
    if opaque {
        let rgb = rgb8_from_rgba8(&rgba, pixels);
        return DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, rgb).expect("buffer matches size"));
    }
    if info.supports_alpha {
        return DynamicImage::ImageRgba8(RgbaImage::from_raw(w, h, rgba.into_owned()).expect("buffer matches size"));
    }
    let flat = composite_over_background(&rgba, pixels, background);
    DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, flat).expect("buffer matches size"))
}

fn write_with(enc: impl ImageEncoder, img: &DynamicImage, meta: &Metadata, id: &'static str) -> Result<()> {
    let mut enc = enc;
    if let Some(icc) = &meta.icc {
        // formats without an ICC slot simply skip it
        let _ = enc.set_icc_profile(icc.clone());
    }
    if let Some(exif) = &meta.exif {
        let _ = enc.set_exif_metadata(exif.clone());
    }
    enc.write_image(img.as_bytes(), img.width(), img.height(), img.color().into()).map_err(|e| err(id, e))
}

macro_rules! info {
    ($id:literal, $fmt:expr, alpha: $a:expr, deep: $d:expr, lossy: $l:expr, icc: $i:expr) => {
        EncoderInfo { id: $id, format: $fmt, supports_alpha: $a, supports_16bit: $d, lossy: $l, embeds_icc: $i }
    };
}

struct Jpeg(EncoderInfo);
const QUALITY_90: OptionSpec =
    OptionSpec { key: "quality", label: "Quality", kind: OptionKind::Int { min: 1, max: 100, default: 90 } };
impl Encoder for Jpeg {
    fn info(&self) -> &EncoderInfo {
        &self.0
    }
    fn options(&self) -> &'static [OptionSpec] {
        &[QUALITY_90]
    }
    fn encode(&self, img: &DynamicImage, opts: &EncodeOptions, meta: &Metadata) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let q = opts.get(self.options(), "quality") as u8;
        write_with(JpegEncoder::new_with_quality(&mut out, q), img, meta, self.0.id)?;
        Ok(out)
    }
}

struct Png(EncoderInfo);
impl Encoder for Png {
    fn info(&self) -> &EncoderInfo {
        &self.0
    }
    fn options(&self) -> &'static [OptionSpec] {
        &[OptionSpec {
            key: "compression",
            label: "Compression",
            kind: OptionKind::Choice { values: &["fast", "default", "best"], default: 1 },
        }]
    }
    fn encode(&self, img: &DynamicImage, opts: &EncodeOptions, meta: &Metadata) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let c = match opts.get(self.options(), "compression") {
            0 => CompressionType::Fast,
            2 => CompressionType::Best,
            _ => CompressionType::Default,
        };
        if let Some(level) = match c {
            CompressionType::Default => Some(6),
            CompressionType::Best => Some(9),
            _ => None,
        } && let Some(color) = crate::png_parallel::ColorType::new(img.color())
        {
            let w = img.width();
            let h = img.height();
            let bpp = color.channels * usize::from(color.bit_depth / 8);
            let row_bytes = w as usize * bpp;
            let raw = img.as_bytes();
            if raw.len() >= PNG_PARALLEL_MIN_BYTES
                && rayon::current_num_threads() > 1
                && crate::png_parallel::band_rows(row_bytes) < h as usize
            {
                // PNG is big-endian; 16-bit DynamicImage samples are native-endian (as image's
                // PngEncoder converts them too).
                let owned;
                let bytes: &[u8] = if color.bit_depth == 16 && cfg!(target_endian = "little") {
                    owned = raw.as_chunks::<2>().0.iter().flat_map(|s| [s[1], s[0]]).collect::<Vec<u8>>();
                    &owned
                } else {
                    raw
                };
                return crate::png_parallel::encode(
                    w,
                    h,
                    color,
                    bytes,
                    meta.icc.as_deref(),
                    meta.exif.as_deref(),
                    level,
                )
                .map_err(|e| err(self.0.id, e));
            }
        }
        write_with(PngEncoder::new_with_quality(&mut out, c, FilterType::Adaptive), img, meta, self.0.id)?;
        Ok(out)
    }
}

/// The PNG a clipboard copy offers when the image has transparency: the same lossless pixels as
/// saving it as PNG, written with fast deflate and sub-row filtering. A paste target decodes it
/// to exactly the same pixels; speed and memory matter more than file size on the clipboard.
/// Encoding stops early with [`Error::Cancelled`] once `cancel` fires (a newer copy replaced it).
pub fn png_for_clipboard(img: &ImageBuf, cancel: &CancelToken) -> Result<Vec<u8>> {
    /// Passes output to the Vec, stopping the encoder at its next chunk once cancelled.
    struct CancelWriter<'a> {
        out: &'a mut Vec<u8>,
        cancel: &'a CancelToken,
    }

    impl std::io::Write for CancelWriter<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.cancel.is_cancelled() {
                return Err(std::io::Error::other("cancelled"));
            }
            self.out.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    cancel.check()?;
    let mut out = Vec::new();
    if img.format() == PixelFormat::Rgba8 && !img.is_opaque() {
        // 8-bit RGBA with transparency: encode the buffer as it is, with no full-size copy
        // (the generic path below would clone it into an owned RGBA image first).
        let rgba = img.to_rgba8();
        let writer = CancelWriter { out: &mut out, cancel };
        let encoder = PngEncoder::new_with_quality(writer, CompressionType::Fast, FilterType::Sub);
        let result = encoder.write_image(rgba.as_ref(), img.width(), img.height(), image::ExtendedColorType::Rgba8);
        drop(rgba);
        result.map_err(|e| if cancel.is_cancelled() { Error::Cancelled } else { err("png", e) })?;
        return Ok(out);
    }
    const PNG_INFO: EncoderInfo = info!("png", FormatId::Png, alpha: true, deep: true, lossy: false, icc: true);
    let prepared = prepare(img, &PNG_INFO, [255; 3]);
    let writer = CancelWriter { out: &mut out, cancel };
    let encoder = PngEncoder::new_with_quality(writer, CompressionType::Fast, FilterType::Sub);
    encoder
        .write_image(prepared.as_bytes(), prepared.width(), prepared.height(), prepared.color().into())
        .map_err(|e| if cancel.is_cancelled() { Error::Cancelled } else { err("png", e) })?;
    Ok(out)
}

struct Webp(EncoderInfo);
impl Encoder for Webp {
    fn info(&self) -> &EncoderInfo {
        &self.0
    }
    fn options(&self) -> &'static [OptionSpec] {
        &[
            OptionSpec { key: "lossless", label: "Lossless", kind: OptionKind::Bool { default: false } },
            OptionSpec { key: "quality", label: "Quality", kind: OptionKind::Int { min: 1, max: 100, default: 85 } },
        ]
    }
    fn encode(&self, img: &DynamicImage, opts: &EncodeOptions, meta: &Metadata) -> Result<Vec<u8>> {
        if opts.get(self.options(), "lossless") == 1 {
            let mut out = Vec::new();
            write_with(WebPEncoder::new_lossless(&mut out), img, meta, self.0.id)?;
            return Ok(out);
        }
        let q = opts.get(self.options(), "quality") as f32;
        let has_alpha = img.color().has_alpha();
        let simple = if has_alpha {
            match img {
                DynamicImage::ImageRgba8(i) => {
                    webp::Encoder::from_rgba(i.as_raw(), img.width(), img.height()).encode(q)
                }
                _ => {
                    let rgba = img.to_rgba8();
                    webp::Encoder::from_rgba(rgba.as_raw(), img.width(), img.height()).encode(q)
                }
            }
        } else {
            match img {
                DynamicImage::ImageRgb8(i) => webp::Encoder::from_rgb(i.as_raw(), img.width(), img.height()).encode(q),
                _ => {
                    let rgb = img.to_rgb8();
                    webp::Encoder::from_rgb(rgb.as_raw(), img.width(), img.height()).encode(q)
                }
            }
        };
        crate::webp_container::with_metadata(&simple, img.width(), img.height(), has_alpha, meta)
            .map_err(|e| err(self.0.id, e))
    }
}

/// AVIF through `ravif` (rav1e), the encoder `image` uses, called directly so that the bit depth
/// and the alpha channel's quality can be chosen. `ravif` keeps colour at full resolution
/// (4:4:4); for 4:2:2 and 4:2:0 the frames are made by [`crate::avif_encode`].
struct Avif(EncoderInfo);

const AVIF_OPTIONS: &[OptionSpec] = &[
    OptionSpec { key: "quality", label: "Quality", kind: OptionKind::Int { min: 1, max: 100, default: 75 } },
    OptionSpec {
        key: "speed",
        label: "Speed (1 slow – 10 fast)",
        kind: OptionKind::Int { min: 1, max: 10, default: 6 },
    },
    // 8 bits is what every decoder reads; 10 keeps gradients smoother at the same size
    OptionSpec { key: "depth", label: "Bit depth", kind: OptionKind::Choice { values: &["8", "10"], default: 0 } },
    // the resolution of the colour planes: full, half the width, or half of both. Full is the
    // sharpest (and what AV1 is best at); 4:2:0 is what the widest range of decoders reads.
    OptionSpec {
        key: "subsampling",
        label: "Chroma subsampling",
        kind: OptionKind::Choice { values: &["444", "422", "420"], default: 0 },
    },
    OptionSpec {
        key: "alpha_quality",
        label: "Alpha quality (0 = same as quality)",
        kind: OptionKind::Int { min: 0, max: 100, default: 0 },
    },
];

impl Encoder for Avif {
    fn info(&self) -> &EncoderInfo {
        &self.0
    }
    fn options(&self) -> &'static [OptionSpec] {
        AVIF_OPTIONS
    }
    fn encode(&self, img: &DynamicImage, opts: &EncodeOptions, meta: &Metadata) -> Result<Vec<u8>> {
        use crate::avif_encode::{self, Subsampling};
        let get = |key| opts.get(AVIF_OPTIONS, key);
        let quality = get("quality") as f32;
        let alpha_quality = match get("alpha_quality") {
            0 => quality,
            q => q as f32,
        };
        let (speed, ten_bits) = (get("speed") as u8, get("depth") == 1);
        let exif = meta.exif.as_deref().filter(|e| !e.is_empty());
        let (w, h) = (img.width() as usize, img.height() as usize);
        if w == 0 || h == 0 {
            return Err(err(self.0.id, "the image is empty"));
        }
        // the encoders take 8-bit RGBA, and leave the alpha plane out when every pixel is opaque
        let subsampling = match get("subsampling") {
            1 => Some(Subsampling::Cs422),
            2 => Some(Subsampling::Cs420),
            _ => None,
        };
        if let Some(subsampling) = subsampling {
            let rgba: Cow<'_, [u8]> = match img {
                DynamicImage::ImageRgba8(i) => Cow::Borrowed(i.as_raw().as_slice()),
                _ => Cow::Owned(img.to_rgba8().into_raw()),
            };
            let settings = avif_encode::Settings {
                quality,
                alpha_quality,
                speed,
                depth: if ten_bits { 10 } else { 8 },
                subsampling,
                exif,
            };
            return avif_encode::encode(rgba.as_ref(), w, h, &settings).map_err(|e| err(self.0.id, e));
        }
        let depth = if ten_bits { ravif::BitDepth::Ten } else { ravif::BitDepth::Eight };
        let mut enc = ravif::Encoder::new()
            .with_quality(quality)
            .with_alpha_quality(alpha_quality)
            .with_speed(speed)
            .with_bit_depth(depth);
        if let Some(exif) = exif {
            enc = enc.with_exif(exif);
        }
        let encoded = match img {
            DynamicImage::ImageRgb8(i) => {
                let pixels: &[ravif::RGB8] = bytemuck::cast_slice(i.as_raw());
                enc.encode_rgb(ravif::Img::new(pixels, w, h))
            }
            DynamicImage::ImageRgba8(i) => {
                let pixels: &[ravif::RGBA8] = bytemuck::cast_slice(i.as_raw());
                enc.encode_rgba(ravif::Img::new(pixels, w, h))
            }
            _ => {
                let rgba = img.to_rgba8();
                let pixels: &[ravif::RGBA8] = bytemuck::cast_slice(rgba.as_raw());
                enc.encode_rgba(ravif::Img::new(pixels, w, h))
            }
        };
        let encoded = encoded.map_err(|e| err(self.0.id, e))?;
        Ok(encoded.avif_file)
    }
}

/// JPEG XL through the reference libjxl, linked statically by `iv-libjxl`: pixels and a JPEG's
/// coefficients through its encoder API ([`crate::jxl_encode`]), with `gamut-jxl` for the
/// recompression error path (fallback keeps its original error messages).
///
/// Defaults follow libjxl's `cjxl`: quality 90 (distance 1.0, "visually lossless"), effort 7,
/// and a JPEG source without pixel edits recompressed losslessly instead of decoded
/// ([`Encoder::recompress_jpeg`]). Quality 100 is mathematically lossless, as in `cjxl`.
struct Jxl(EncoderInfo);

const JXL_OPTIONS: &[OptionSpec] = &[
    OptionSpec { key: "quality", label: "Quality", kind: OptionKind::Int { min: 1, max: 100, default: 90 } },
    OptionSpec { key: "lossless", label: "Lossless", kind: OptionKind::Bool { default: false } },
    OptionSpec {
        key: "effort",
        label: "Effort (1 fast – 9 small)",
        kind: OptionKind::Int { min: 1, max: 9, default: 7 },
    },
    OptionSpec { key: "lossless_jpeg", label: "Recompress JPEG losslessly", kind: OptionKind::Bool { default: true } },
    // which of JPEG XL's two coding tools a lossy encode uses: libjxl's own choice, the DCT one
    // (photographs) or the modular one (drawings, screenshots). Lossless is always modular.
    OptionSpec {
        key: "modular",
        label: "Coding tool (lossy)",
        kind: OptionKind::Choice { values: &["auto", "vardct", "modular"], default: 0 },
    },
    // a coarse picture first and detail as more of the file arrives (`cjxl --progressive`)
    OptionSpec { key: "progressive", label: "Progressive decoding", kind: OptionKind::Bool { default: false } },
    // libjxl's decoding speed tier: higher decodes faster and compresses a little less
    OptionSpec {
        key: "decoding_speed",
        label: "Decoding speed (0 small – 4 fast)",
        kind: OptionKind::Int { min: 0, max: 4, default: 0 },
    },
    // film grain the decoder adds, as the ISO it resembles (`cjxl --photon_noise_iso`); not on
    // a lossless file, which must decode to its original
    OptionSpec {
        key: "photon_noise",
        label: "Film noise ISO (0 = none)",
        kind: OptionKind::Int { min: 0, max: 25600, default: 0 },
    },
];

/// libjxl's `JxlEncoderDistanceFromQuality`: the Butteraugli distance for a JPEG-like quality.
/// 100 gives 0, which libjxl (and [`Jxl`]) treats as lossless; 90 gives 1.0, 30 gives 6.4, and
/// below 30 the curve rises to 25 (the largest distance) at 0.
pub fn jxl_distance_from_quality(quality: f32) -> f32 {
    if quality >= 100.0 {
        0.0
    } else if quality >= 30.0 {
        0.1 + (100.0 - quality) * 0.09
    } else {
        53.0 / 3000.0 * quality * quality - 23.0 / 20.0 * quality + 25.0
    }
}

impl Jxl {
    fn effort(opts: &EncodeOptions) -> i64 {
        opts.get(JXL_OPTIONS, "effort").clamp(1, 9)
    }
}

/// The ICC profile in `meta` when it is of colour space `space` (`b"RGB "`, `b"GRAY"`).
fn icc_of<'a>(meta: &'a Metadata, space: &[u8; 4]) -> Option<&'a [u8]> {
    meta.icc.as_deref().filter(|p| p.len() >= 128 && &p[16..20] == space)
}

/// Whether every pixel of `img` (as [`prepare`] makes it: RGB or RGBA, 8 or 16 bits) is gray.
fn all_gray(img: &DynamicImage) -> bool {
    fn equal<T: PartialEq>(px: &[T], channels: usize) -> bool {
        px.chunks_exact(channels).all(|p| p[0] == p[1] && p[1] == p[2])
    }
    match img {
        DynamicImage::ImageRgb8(i) => equal(i.as_raw(), 3),
        DynamicImage::ImageRgba8(i) => equal(i.as_raw(), 4),
        DynamicImage::ImageRgb16(i) => equal(i.as_raw(), 3),
        DynamicImage::ImageRgba16(i) => equal(i.as_raw(), 4),
        _ => false,
    }
}

/// The first channel and, with `alpha`, the last of each pixel of `px` (`channels` samples each).
fn gray_samples<T: Copy>(px: &[T], channels: usize, alpha: bool) -> Vec<T> {
    let mut out = Vec::with_capacity(px.len() / channels * (1 + alpha as usize));
    for p in px.chunks_exact(channels) {
        out.push(p[0]);
        if alpha {
            out.push(p[channels - 1]);
        }
    }
    out
}

impl Encoder for Jxl {
    fn info(&self) -> &EncoderInfo {
        &self.0
    }
    fn options(&self) -> &'static [OptionSpec] {
        JXL_OPTIONS
    }
    fn encode(&self, img: &DynamicImage, opts: &EncodeOptions, meta: &Metadata) -> Result<Vec<u8>> {
        use crate::jxl_encode::{self, Samples, Settings, Tool};
        let get = |key| opts.get(JXL_OPTIONS, key);
        let distance = jxl_distance_from_quality(get("quality") as f32);
        let lossless = get("lossless") == 1 || distance <= 0.0;
        // A gray profile (a gray source) describes gray samples: the image is written as gray
        // with it, so tones under a non-sRGB curve stay as they were. Pixels an edit coloured,
        // and a CMYK profile left over from the source, describe nothing that is written: the
        // RGB pixels go out as sRGB.
        let gray_icc = icc_of(meta, b"GRAY").filter(|_| all_gray(img));
        let settings = Settings {
            distance: (!lossless).then_some(distance),
            effort: Self::effort(opts),
            tool: match get("modular") {
                1 => Tool::VarDct,
                2 => Tool::Modular,
                _ => Tool::Auto,
            },
            progressive: get("progressive") == 1,
            decoding_speed: get("decoding_speed"),
            photon_noise_iso: get("photon_noise") as f32,
            icc: icc_of(meta, b"RGB ").or(gray_icc),
            // EXIF lives in a box of the container; without it the bare codestream is smaller
            exif: meta.exif.as_deref(),
        };
        let (w, h) = (img.width(), img.height());
        let gray = gray_icc.is_some();
        let encoded = match img {
            DynamicImage::ImageRgb8(i) if gray => {
                jxl_encode::encode(w, h, 1, Samples::U8(&gray_samples(i.as_raw(), 3, false)), &settings)
            }
            DynamicImage::ImageRgba8(i) if gray => {
                jxl_encode::encode(w, h, 2, Samples::U8(&gray_samples(i.as_raw(), 4, true)), &settings)
            }
            DynamicImage::ImageRgb16(i) if gray => {
                jxl_encode::encode(w, h, 1, Samples::U16(&gray_samples(i.as_raw(), 3, false)), &settings)
            }
            DynamicImage::ImageRgba16(i) if gray => {
                jxl_encode::encode(w, h, 2, Samples::U16(&gray_samples(i.as_raw(), 4, true)), &settings)
            }
            DynamicImage::ImageRgb8(i) => jxl_encode::encode(w, h, 3, Samples::U8(i.as_raw()), &settings),
            DynamicImage::ImageRgba8(i) => jxl_encode::encode(w, h, 4, Samples::U8(i.as_raw()), &settings),
            DynamicImage::ImageRgb16(i) => jxl_encode::encode(w, h, 3, Samples::U16(i.as_raw()), &settings),
            DynamicImage::ImageRgba16(i) => jxl_encode::encode(w, h, 4, Samples::U16(i.as_raw()), &settings),
            other => jxl_encode::encode(w, h, 4, Samples::U8(other.to_rgba8().as_raw()), &settings),
        };
        encoded.map_err(|e| err(self.0.id, e))
    }
    fn recompress_jpeg(&self, jpeg: &[u8], opts: &EncodeOptions) -> Option<Result<Vec<u8>>> {
        if opts.get(JXL_OPTIONS, "lossless_jpeg") == 0 {
            return None;
        }
        let effort = Self::effort(opts);
        if let Ok(out) = crate::jxl_encode::recompress_jpeg(jpeg, effort) {
            return Some(Ok(out));
        }
        let mut out = Vec::new();
        let effort = gamut_jxl::Effort::from_level(effort as u8).expect("1..=9 is a libjxl effort");
        let result = gamut_jxl::JxlEncoder::lossless().with_effort(effort).recompress_jpeg(jpeg, &mut out);
        Some(result.map(|_| out).map_err(|e| err(self.0.id, e)))
    }
}

/// Formats encoded by `image` with no options.
struct Plain(EncoderInfo);
impl Encoder for Plain {
    fn info(&self) -> &EncoderInfo {
        &self.0
    }
    fn options(&self) -> &'static [OptionSpec] {
        &[]
    }
    fn encode(&self, img: &DynamicImage, _: &EncodeOptions, meta: &Metadata) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let id = self.0.id;
        match self.0.format {
            FormatId::Bmp => write_with(BmpEncoder::new(&mut out), img, meta, id)?,
            FormatId::Tiff => write_with(TiffEncoder::new(Cursor::new(&mut out)), img, meta, id)?,
            FormatId::Qoi => write_with(QoiEncoder::new(&mut out), img, meta, id)?,
            FormatId::Gif => {
                let mut enc = GifEncoder::new(&mut out);
                enc.encode_frame(image::Frame::new(img.to_rgba8())).map_err(|e| err(id, e))?;
            }
            other => return Err(err(id, format!("{other} is not a plain format"))),
        }
        Ok(out)
    }
}

/// The encoders available, one per output format.
#[derive(Clone)]
pub struct Encoders {
    list: Vec<Arc<dyn Encoder>>,
}

impl Default for Encoders {
    fn default() -> Self {
        let list: Vec<Arc<dyn Encoder>> = vec![
            Arc::new(Jpeg(info!("jpeg", FormatId::Jpeg, alpha: false, deep: false, lossy: true, icc: true))),
            Arc::new(Png(info!("png", FormatId::Png, alpha: true, deep: true, lossy: false, icc: true))),
            Arc::new(Webp(info!("webp", FormatId::Webp, alpha: true, deep: false, lossy: true, icc: true))),
            Arc::new(Avif(info!("avif", FormatId::Avif, alpha: true, deep: false, lossy: true, icc: false))),
            Arc::new(Jxl(info!("jxl", FormatId::Jxl, alpha: true, deep: true, lossy: true, icc: true))),
            Arc::new(Plain(info!("tiff", FormatId::Tiff, alpha: true, deep: true, lossy: false, icc: true))),
            Arc::new(Plain(info!("bmp", FormatId::Bmp, alpha: true, deep: false, lossy: false, icc: false))),
            Arc::new(Plain(info!("qoi", FormatId::Qoi, alpha: true, deep: false, lossy: false, icc: false))),
            Arc::new(Plain(info!("gif", FormatId::Gif, alpha: true, deep: false, lossy: true, icc: false))),
        ];
        Self { list }
    }
}

impl Encoders {
    pub fn for_format(&self, format: FormatId) -> Option<&Arc<dyn Encoder>> {
        self.list.iter().find(|e| e.info().format == format)
    }

    pub fn all(&self) -> impl Iterator<Item = &Arc<dyn Encoder>> {
        self.list.iter()
    }

    /// The same encoders with `encoder` replacing the one for its format (or added when the
    /// format had none).
    pub fn with_encoder(mut self, encoder: Arc<dyn Encoder>) -> Self {
        let format = encoder.info().format;
        match self.list.iter_mut().find(|e| e.info().format == format) {
            Some(slot) => *slot = encoder,
            None => self.list.push(encoder),
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_parse_validate_and_default() {
        let enc = Encoders::default();
        let webp = enc.for_format(FormatId::Webp).unwrap();
        let o = EncodeOptions::parse(webp.options(), &["quality=40".into(), "lossless=yes".into()]).unwrap();
        assert_eq!(o.get(webp.options(), "quality"), 40);
        assert_eq!(o.get(webp.options(), "lossless"), 1);
        assert_eq!(EncodeOptions::default().get(webp.options(), "quality"), 85);
        assert!(EncodeOptions::parse(webp.options(), &["quality=0".into()]).unwrap_err().contains("outside"));
        assert!(EncodeOptions::parse(webp.options(), &["speed=3".into()]).unwrap_err().contains("unknown option"));
        let png = enc.for_format(FormatId::Png).unwrap();
        assert_eq!(
            EncodeOptions::parse(png.options(), &["compression=BEST".into()])
                .unwrap()
                .get(png.options(), "compression"),
            2
        );
    }

    #[test]
    fn prepare_flattens_alpha_only_where_needed() {
        let img = ImageBuf::new(1, 1, PixelFormat::Rgba8, vec![0, 0, 0, 0]).unwrap();
        let enc = Encoders::default();
        let jpeg = prepare(&img, enc.for_format(FormatId::Jpeg).unwrap().info(), [255, 255, 255]);
        assert_eq!(jpeg.as_bytes(), &[255, 255, 255], "transparent black over white");
        let png = prepare(&img, enc.for_format(FormatId::Png).unwrap().info(), [255, 255, 255]);
        assert_eq!(png.as_bytes(), &[0, 0, 0, 0], "alpha kept");
        let opaque = ImageBuf::new(1, 1, PixelFormat::Rgba8, vec![1, 2, 3, 255]).unwrap();
        assert_eq!(prepare(&opaque, enc.for_format(FormatId::Png).unwrap().info(), [0; 3]).as_bytes(), &[1, 2, 3]);
    }

    /// The pre-parallel implementation of [`prepare`], kept as the bit-exact reference.
    fn sequential_prepare(img: &ImageBuf, info: &EncoderInfo, background: [u8; 3]) -> DynamicImage {
        let (w, h) = (img.width(), img.height());
        let opaque = img.is_opaque();
        if img.format() == PixelFormat::Rgba16 && info.supports_16bit {
            let px: &[u16] = bytemuck::cast_slice(img.data());
            if opaque || !info.supports_alpha {
                let rgb: Vec<u16> = px.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
                return DynamicImage::ImageRgb16(image::ImageBuffer::from_raw(w, h, rgb).expect("buffer matches size"));
            }
            return DynamicImage::ImageRgba16(
                image::ImageBuffer::from_raw(w, h, px.to_vec()).expect("buffer matches size"),
            );
        }
        let rgba = img.to_rgba8();
        if opaque {
            let rgb: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
            return DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, rgb).expect("buffer matches size"));
        }
        if info.supports_alpha {
            return DynamicImage::ImageRgba8(
                RgbaImage::from_raw(w, h, rgba.into_owned()).expect("buffer matches size"),
            );
        }
        let flat: Vec<u8> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| {
                let a = p[3] as u32;
                [0, 1, 2].map(|c| ((p[c] as u32 * a + background[c] as u32 * (255 - a) + 127) / 255) as u8)
            })
            .collect();
        DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, flat).expect("buffer matches size"))
    }

    fn assert_same_prepared(got: &DynamicImage, want: &DynamicImage, label: &str) {
        assert_eq!(got.color(), want.color(), "{label} color");
        assert_eq!((got.width(), got.height()), (want.width(), want.height()), "{label} size");
        assert_eq!(got.as_bytes(), want.as_bytes(), "{label} bytes");
    }

    fn prepare_images(w: u32, h: u32) -> Vec<(&'static str, ImageBuf)> {
        let pixels = w as usize * h as usize;
        let mut d8 = Vec::with_capacity(pixels * 4);
        let mut d8m = Vec::with_capacity(pixels * 4);
        for i in 0..pixels {
            let p = [i as u8, (i * 3) as u8, (i * 7) as u8];
            d8.extend_from_slice(&[p[0], p[1], p[2], 255]);
            let a = if i % 7 == 0 { 0 } else { (i % 251) as u8 };
            d8m.extend_from_slice(&[p[0], p[1], p[2], a]);
        }
        let mut d16 = Vec::with_capacity(pixels * 4);
        let mut d16m = Vec::with_capacity(pixels * 4);
        for i in 0..pixels {
            let p = [(i * 211) as u16, (i * 997) as u16, u16::MAX - (i * 17 % 4096) as u16];
            d16.extend_from_slice(&[p[0], p[1], p[2], u16::MAX]);
            let a = if i % 5 == 0 { 0 } else { (i % 65535) as u16 };
            d16m.extend_from_slice(&[p[0], p[1], p[2], a]);
        }
        let mut d32 = Vec::with_capacity(pixels * 4);
        for i in 0..pixels {
            let p = match i % 29 {
                0 => [f32::NAN, f32::INFINITY, -1.0, 1.0],
                1 => [-5.0, 0.0, 100.0, 0.5],
                2 => [f32::NAN, f32::NAN, f32::NAN, f32::NAN],
                _ => [
                    ((i * 37) % 1000) as f32 / 211.0,
                    ((i * 91) % 1000) as f32 / 613.0,
                    ((i * 13) % 1000) as f32 / 977.0,
                    if i % 9 == 0 { 0.0 } else { 1.0 },
                ],
            };
            d32.extend_from_slice(&p);
        }
        vec![
            ("Rgba8 opaque", ImageBuf::new(w, h, PixelFormat::Rgba8, d8).unwrap()),
            ("Rgba8 mixed", ImageBuf::new(w, h, PixelFormat::Rgba8, d8m).unwrap()),
            (
                "Rgba16 opaque",
                ImageBuf::new(w, h, PixelFormat::Rgba16, bytemuck::cast_slice::<u16, u8>(&d16).to_vec()).unwrap(),
            ),
            (
                "Rgba16 mixed",
                ImageBuf::new(w, h, PixelFormat::Rgba16, bytemuck::cast_slice::<u16, u8>(&d16m).to_vec()).unwrap(),
            ),
            (
                "RgbaF32 hostile",
                ImageBuf::new(w, h, PixelFormat::RgbaF32, bytemuck::cast_slice::<f32, u8>(&d32).to_vec()).unwrap(),
            ),
        ]
    }

    #[test]
    fn parallel_prepare_is_bit_identical_to_sequential() {
        let pool1 = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
        let pool2 = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let infos = [
            EncoderInfo {
                id: "jpeg",
                format: FormatId::Jpeg,
                supports_alpha: false,
                supports_16bit: false,
                lossy: true,
                embeds_icc: true,
            },
            EncoderInfo {
                id: "png",
                format: FormatId::Png,
                supports_alpha: true,
                supports_16bit: true,
                lossy: false,
                embeds_icc: true,
            },
            EncoderInfo {
                id: "webp",
                format: FormatId::Webp,
                supports_alpha: true,
                supports_16bit: false,
                lossy: true,
                embeds_icc: true,
            },
            EncoderInfo {
                id: "deep-noalpha",
                format: FormatId::Tiff,
                supports_alpha: false,
                supports_16bit: true,
                lossy: false,
                embeds_icc: true,
            },
        ];
        let dims = [(1, 1), (33, 17), (1, 100_000), (100_000, 1), (257, 257)];
        for (w, h) in dims {
            let pixels = w as usize * h as usize;
            assert_eq!(pool2.install(|| split_across_threads(pixels)), pixels >= PARALLEL_PIXELS);
            for (tag, img) in prepare_images(w, h) {
                for info in &infos {
                    let want = pool1.install(|| sequential_prepare(&img, info, [12, 34, 56]));
                    let got = pool2.install(|| prepare(&img, info, [12, 34, 56]));
                    assert_same_prepared(&got, &want, &format!("{tag} {} {w}x{h}", info.id));
                }
            }
        }
    }

    #[test]
    fn avif_encode_rgb_and_opaque_rgba_produce_the_same_file() {
        let enc = Avif(EncoderInfo {
            id: "avif",
            format: FormatId::Avif,
            supports_alpha: true,
            supports_16bit: false,
            lossy: true,
            embeds_icc: false,
        });
        let opts = EncodeOptions::parse(AVIF_OPTIONS, &["speed=10".to_string()]).unwrap();
        let rgb: Vec<u8> = (0..8 * 8 * 3).map(|i| (i * 37 % 256) as u8).collect();
        let rgba: Vec<u8> = rgb.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect();
        let rgb_img = DynamicImage::ImageRgb8(RgbImage::from_raw(8, 8, rgb).unwrap());
        let rgba_img = DynamicImage::ImageRgba8(RgbaImage::from_raw(8, 8, rgba).unwrap());
        let a = enc.encode(&rgb_img, &opts, &Metadata::default()).unwrap();
        let b = enc.encode(&rgba_img, &opts, &Metadata::default()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn clipboard_png_is_lossless_rgba_and_stops_when_cancelled() {
        let img = ImageBuf::new(2, 1, PixelFormat::Rgba8, vec![1, 2, 3, 255, 4, 5, 6, 128]).unwrap();
        let bytes = png_for_clipboard(&img, &CancelToken::never()).unwrap();
        assert_eq!(&bytes[..8], &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        assert_eq!(&bytes[16..24], &[0, 0, 0, 2, 0, 0, 0, 1]);
        assert_eq!(bytes[24], 8, "8-bit");
        assert_eq!(bytes[25], 6, "RGBA");
        // a consumer decodes it back to exactly the same pixels
        let decoded = image::load_from_memory(&bytes).unwrap().to_rgba8();
        assert_eq!(decoded.as_raw(), &[1, 2, 3, 255, 4, 5, 6, 128]);

        let cancel = CancelToken::new();
        cancel.cancel();
        assert!(matches!(png_for_clipboard(&img, &cancel), Err(Error::Cancelled)));
    }
}

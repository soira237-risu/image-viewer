//! Fast JPEG XL decode through the pure-Rust `jxl` decoder (jxl-rs), with `jxl-oxide` staying
//! the header reader, metadata source and fallback for everything this module cannot prove
//! identical.
//!
//! Only still, RGB, 8- or 16-bit integer SDR images without premultiplied alpha or extra channels
//! other than alpha take this path. For XYB (lossy) images only the sRGB output encoding is
//! proven to match `jxl-oxide`; other gamuts, linear/gamma and HDR encodings fall back.

use iv_core::{ImageBuf, ImageInfo, PixelFormat, Source};
use jxl::api::{
    Event, ExtraChannel, JxlBitDepth, JxlColorEncoding, JxlColorProfile, JxlDecoder, JxlDecoderOptions,
    JxlOutputBuffer, JxlParallelRunner, JxlParallelRunnerFun, JxlPixelFormat,
};
use jxl_oxide::color::{
    ColourEncoding, ColourSpace, EnumColourEncoding, Primaries, RenderingIntent, TransferFunction, WhitePoint,
};
use jxl_oxide::{ColorEncodingWithProfile, InitializeResult, JxlImage};
use rayon::prelude::*;

/// Pixels from which waking the rayon pool is cheaper than the decode it saves. Small images use
/// jxl-rs's sequential runner.
const PARALLEL_PIXELS: u64 = 64 * 1024;

/// Runs jxl-rs's parallel tasks on the process's existing rayon pool (no pool of our own).
struct RayonRunner;

impl JxlParallelRunner for RayonRunner {
    fn run(&mut self, num: usize, fun: &JxlParallelRunnerFun<'_>) -> jxl::error::Result<()> {
        (0..num).into_par_iter().try_for_each(fun)
    }

    fn num_threads(&self) -> usize {
        rayon::current_num_threads().max(1)
    }
}

/// The header facts the fast path needs, taken from jxl-oxide's own parse.
struct Header {
    /// Whether the image is encoded in XYB (lossy).
    xyb: bool,
}

/// Reads the image header with jxl-oxide and applies the same eligibility rules as the libjxl
/// path: RGB(A), 8/16-bit integer SDR, straight alpha at most, no animation, no grey, no extra
/// channels, and for XYB only sRGB.
fn header(src: &Source) -> Option<Header> {
    use std::io::Read;
    let mut reader = src.reader().ok()?;
    let mut uninit = JxlImage::builder().build_uninit();
    let mut buf = vec![0u8; 4096];
    let mut valid = 0;
    let image = loop {
        let read = reader.read(&mut buf[valid..]).ok()?;
        if read == 0 {
            return None;
        }
        valid += read;
        let consumed = uninit.feed_bytes(&buf[..valid]).ok()?;
        buf.copy_within(consumed..valid, 0);
        valid -= consumed;
        match uninit.try_init().ok()? {
            InitializeResult::NeedMoreData(more) => uninit = more,
            InitializeResult::Initialized(image) => break image,
        }
    };
    let metadata = &image.image_header().metadata;
    if metadata.animation.is_some() || metadata.grayscale() {
        return None;
    }
    match metadata.bit_depth {
        jxl_oxide::image::BitDepth::IntegerSample { bits_per_sample: 8 | 16 } => {}
        _ => return None,
    }
    if (metadata.tone_mapping.intensity_target - 255.0).abs() > 1e-3 {
        return None;
    }
    if metadata.ec_info.len() > 1 {
        return None;
    }
    if let Some(ec) = metadata.ec_info.first()
        && (!ec.is_alpha() || ec.alpha_associated() == Some(true) || ec.bit_depth != metadata.bit_depth)
    {
        return None;
    }

    let desired = match &metadata.colour_encoding {
        ColourEncoding::Enum(encoding) => ColorEncodingWithProfile::new(encoding.clone()),
        ColourEncoding::IccProfile(color_space) => {
            let header_is_gray = *color_space == ColourSpace::Grey;
            let icc = image.original_icc()?;
            let parsed = ColorEncodingWithProfile::with_icc(icc).ok()?;
            if header_is_gray != parsed.is_grayscale() {
                return None;
            }
            let is_supported = parsed.icc_profile().is_empty();
            if !metadata.xyb_encoded || is_supported {
                parsed
            } else if header_is_gray {
                ColorEncodingWithProfile::new(EnumColourEncoding::gray_srgb(RenderingIntent::Relative))
            } else {
                ColorEncodingWithProfile::new(EnumColourEncoding::srgb(RenderingIntent::Relative))
            }
        }
    };
    if desired.is_cmyk() {
        return None;
    }
    if metadata.xyb_encoded {
        let ColourEncoding::Enum(enc) = desired.encoding() else { return None };
        if enc.colour_space != ColourSpace::Rgb
            || enc.white_point != WhitePoint::D65
            || enc.primaries != Primaries::Srgb
            || enc.tf != TransferFunction::Srgb
        {
            return None;
        }
    } else if let ColourEncoding::Enum(enc) = desired.encoding()
        && matches!(enc.tf, TransferFunction::Pq | TransferFunction::Hlg)
    {
        return None;
    }
    Some(Header { xyb: metadata.xyb_encoded })
}

/// Decodes `src` with jxl-rs when the image is one this module has proven matching jxl-oxide;
/// `None` means the caller must decode with jxl-oxide as before (also on any jxl-rs failure).
/// A panic inside jxl-rs (on this thread or a rayon worker, propagated by `try_for_each`) is
/// caught by `iv_core::panic::catch` and becomes a fallback, never an unwind into the caller.
pub(super) fn decode(src: &Source, info: &ImageInfo) -> Option<ImageBuf> {
    iv_core::panic::catch("jxl-rs", || Ok(decode_inner(src, info))).unwrap_or_default()
}

fn decode_inner(src: &Source, info: &ImageInfo) -> Option<ImageBuf> {
    // One core (or a one-thread pool): keep today's jxl-oxide path unchanged.
    if rayon::current_num_threads() <= 1 {
        return None;
    }
    let header = header(src)?;
    let bits = match info.bits_per_channel {
        8 => 8u32,
        16 => 16u32,
        _ => return None,
    };
    let out_format = if bits == 16 { PixelFormat::Rgba16 } else { PixelFormat::Rgba8 };
    // Refuse before allocating, with the same size check jxl-oxide's path uses.
    let expected = ImageBuf::byte_len(info.width, info.height, out_format).ok()?;
    if info.width == 0 || info.height == 0 {
        return None;
    }
    let bytes = src.read_all().ok()?;

    let options = JxlDecoderOptions::default();
    let mut decoder = JxlDecoder::new(options);
    let mut input: &[u8] = &bytes;
    match decoder.process(&mut input, None, None).ok()? {
        Event::BasicInfo => {}
        Event::NeedMoreInput { .. } | Event::FrameHeader | Event::FrameComplete { .. } | Event::Complete => {
            return None;
        }
    }
    let basic = decoder.basic_info()?.clone();
    let has_alpha = info.has_alpha;
    let extras_ok = match (has_alpha, basic.extra_channels.as_slice()) {
        (false, []) => true,
        (true, [ec]) => ec.ec_type == ExtraChannel::Alpha && !ec.alpha_associated,
        _ => false,
    };
    let bits_ok = matches!(basic.bit_depth, JxlBitDepth::Int { bits_per_sample } if bits_per_sample == bits);
    if basic.size != (info.width as usize, info.height as usize)
        || !bits_ok
        || !extras_ok
        || basic.animation.is_some()
        || (basic.tone_mapping.intensity_target - 255.0).abs() > 1e-3
    {
        return None;
    }
    let pixel_format = if bits == 16 {
        JxlPixelFormat::rgba16(basic.extra_channels.len())
    } else {
        JxlPixelFormat::rgba8(basic.extra_channels.len())
    };
    decoder.set_pixel_format(pixel_format).ok()?;
    let output_profile = decoder.output_color_profile()?;
    let embedded_profile = decoder.embedded_color_profile()?;
    if header.xyb {
        let srgb = JxlColorProfile::Simple(JxlColorEncoding::srgb(false));
        if !output_profile.same_color_encoding(&srgb) {
            return None;
        }
    } else if !output_profile.same_color_encoding(embedded_profile) {
        return None;
    }

    let mut buf: Vec<u8> = Vec::new();
    if buf.try_reserve_exact(expected as usize).is_err() {
        return None;
    }
    buf.resize(expected as usize, 0);
    let row_bytes = info.width as usize * 4 * (bits as usize / 8);
    if row_bytes.checked_mul(info.height as usize).is_none_or(|n| n as u64 != expected) {
        return None;
    }
    let mut outputs = [JxlOutputBuffer::new(&mut buf, info.height as usize, row_bytes)];
    let mut runner = RayonRunner;
    let parallel = u64::from(info.width) * u64::from(info.height) >= PARALLEL_PIXELS;
    let mut frame_done = false;
    loop {
        let event = if parallel {
            decoder.process(&mut input, Some(&mut outputs), Some(&mut runner))
        } else {
            decoder.process(&mut input, Some(&mut outputs), None)
        }
        .ok()?;
        match event {
            Event::BasicInfo => {}
            Event::FrameHeader => {}
            Event::FrameComplete { has_more_frames } => {
                if has_more_frames {
                    return None;
                }
                frame_done = true;
            }
            Event::Complete => break,
            Event::NeedMoreInput { .. } => return None,
        }
    }
    if !frame_done {
        return None;
    }
    ImageBuf::new(info.width, info.height, out_format, buf).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(img: &ImageBuf, opts: &[&str], meta: &crate::encode::Metadata) -> Vec<u8> {
        use crate::encode::{EncodeOptions, Encoders, prepare};
        let encoders = Encoders::default();
        let enc = encoders.for_format(iv_core::FormatId::Jxl).unwrap();
        let pairs: Vec<String> = opts.iter().map(|s| s.to_string()).collect();
        let opts = EncodeOptions::parse(enc.options(), &pairs).unwrap();
        let prepared = prepare(img, enc.info(), [255, 255, 255]);
        enc.encode(&prepared, &opts, meta).unwrap()
    }

    fn eligible(bytes: &[u8]) -> bool {
        let src = Source::from_bytes("a.jxl", bytes.to_vec());
        let info = crate::default_registry().probe(&src).unwrap();
        decode(&src, &info).is_some()
    }

    #[test]
    fn fast_path_is_used_only_where_proven() {
        if rayon::current_num_threads() <= 1 {
            return; // one thread keeps jxl-oxide by design
        }
        let data: Vec<u8> = (0..64 * 48u32)
            .flat_map(|i| [(i * 3 % 256) as u8, (i * 5 % 256) as u8, (i * 7 % 256) as u8, 255])
            .collect();
        let img = ImageBuf::new(64, 48, PixelFormat::Rgba8, data).unwrap();
        let p3 = moxcms::ColorProfile::new_display_p3().encode().unwrap();
        assert!(eligible(&encode(&img, &["lossless=true"], &crate::encode::Metadata::default())));
        assert!(eligible(&encode(&img, &["quality=85"], &crate::encode::Metadata::default())));
        assert!(eligible(&encode(
            &img,
            &["lossless=true"],
            &crate::encode::Metadata { icc: Some(p3.clone()), exif: None }
        )));
        // lossy P3 (XYB to P3) fell back: conversion differs from jxl-oxide
        assert!(!eligible(&encode(&img, &["quality=85"], &crate::encode::Metadata { icc: Some(p3), exif: None })));
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/jxl/float-hdr.jxl");
        assert!(!eligible(&std::fs::read(path).unwrap()));
        let gray_data: Vec<u8> = (0..32 * 24u32).flat_map(|i| [(i % 256) as u8; 4]).collect();
        let gray = ImageBuf::new(32, 24, PixelFormat::Rgba8, gray_data).unwrap();
        let gray_icc = moxcms::ColorProfile::new_gray_with_gamma(1.8).encode().unwrap();
        assert!(!eligible(&encode(
            &gray,
            &["lossless=true"],
            &crate::encode::Metadata { icc: Some(gray_icc), exif: None }
        )));
        let lossless = encode(&img, &["lossless=true"], &crate::encode::Metadata::default());
        for (threads, expected) in [(1usize, false), (2, true), (8, true)] {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
            assert_eq!(pool.install(|| eligible(&lossless)), expected, "threads={threads}");
        }
    }

    #[test]
    fn a_panic_on_a_rayon_worker_is_caught() {
        let mut runner = RayonRunner;
        let r: iv_core::Result<()> = iv_core::panic::catch("jxl-rs", || {
            let _ = runner.run(16, &|i| {
                if i == 3 {
                    panic!("boom on worker");
                }
                Ok(())
            });
            Ok(())
        });
        assert!(matches!(r, Err(iv_core::Error::Panicked { what: "jxl-rs", .. })), "{r:?}");
    }
}

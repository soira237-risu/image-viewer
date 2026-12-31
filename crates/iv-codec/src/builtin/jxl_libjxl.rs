//! Fast JPEG XL decode through the reference libjxl already linked by `iv-libjxl`, with
//! `jxl-oxide` staying the source of truth for the header and the fallback for everything this
//! module cannot prove identical.
//!
//! Only still, RGB, 8- or 16-bit integer SDR images without premultiplied alpha or extra channels
//! other than alpha take this path. The output colour encoding is the one jxl-oxide renders in:
//! for XYB (lossy) images the requested encoding is set explicitly and checked on the decoder's
//! output, so files whose colour handling cannot be matched fall back to jxl-oxide.

use std::ffi::c_void;

use gamut_jxl_sys::decode as jd;
use gamut_jxl_sys::types as jt;
use iv_core::{ImageBuf, ImageInfo, PixelFormat, Source};
use jxl_oxide::color::{
    ColourEncoding, ColourSpace, EnumColourEncoding, Primaries, RenderingIntent, TransferFunction, WhitePoint,
};
use jxl_oxide::{ColorEncodingWithProfile, InitializeResult, JxlImage};

use crate::jxl_runner::rayon_parallel_runner;

/// Pixels from which waking the rayon pool is cheaper than the decode it saves. Small images use
/// libjxl's single-threaded default runner.
const PARALLEL_PIXELS: u64 = 64 * 1024;

unsafe extern "C" {
    /// `JxlDecoderSetParallelRunner` (`jxl/decode.h`), not declared by `gamut-jxl-sys`.
    fn JxlDecoderSetParallelRunner(
        dec: *mut jd::JxlDecoder,
        parallel_runner: crate::jxl_runner::JxlParallelRunner,
        parallel_runner_opaque: *mut c_void,
    ) -> jd::JxlDecoderStatus;

    /// `JxlDecoderSetPreferredColorProfile` (`jxl/decode.h`), not declared by `gamut-jxl-sys`.
    fn JxlDecoderSetPreferredColorProfile(
        dec: *mut jd::JxlDecoder,
        color_encoding: *const jt::JxlColorEncoding,
    ) -> jd::JxlDecoderStatus;

    /// `JxlDecoderSetKeepOrientation` (`jxl/decode.h`), not declared by `gamut-jxl-sys`.
    fn JxlDecoderSetKeepOrientation(dec: *mut jd::JxlDecoder, skip_reorientation: jt::JxlBool) -> jd::JxlDecoderStatus;
}

/// Frees the decoder on every return path.
struct Handle(*mut jd::JxlDecoder);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the pointer came from `JxlDecoderCreate` and is destroyed exactly once here.
        unsafe { jd::JxlDecoderDestroy(self.0) };
    }
}

/// The header facts the fast path needs, taken from jxl-oxide's own parse.
struct Header {
    /// The colour encoding jxl-oxide renders this file in.
    desired: ColorEncodingWithProfile,
    /// Whether the image is encoded in XYB (lossy), where libjxl converts to the requested
    /// encoding explicitly.
    xyb: bool,
}

/// Reads the image header with jxl-oxide and computes the colour encoding jxl-oxide renders in
/// (the same choice `RenderContext::build` makes).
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
    // Only 8- and 16-bit integer SDR, with at most straight alpha.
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
            // jxl-render rejects a header/ICC grey mismatch; leave that error to jxl-oxide.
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
        // XYB (lossy) conversion is only proven to match jxl-oxide for sRGB; other gamuts,
        // linear/gamma and HDR encodings stay with jxl-oxide.
        let ColourEncoding::Enum(enc) = desired.encoding() else { return None };
        if enc.colour_space != ColourSpace::Rgb
            || enc.white_point != WhitePoint::D65
            || enc.primaries != Primaries::Srgb
            || enc.tf != TransferFunction::Srgb
        {
            return None;
        }
        to_libjxl_encoding(&desired)?;
    } else if let ColourEncoding::Enum(enc) = desired.encoding()
        && matches!(enc.tf, TransferFunction::Pq | TransferFunction::Hlg)
    {
        // HDR stays with jxl-oxide.
        return None;
    }
    Some(Header { desired, xyb: metadata.xyb_encoded })
}

/// Converts jxl-oxide's desired enum colour encoding to libjxl's structured encoding, only for
/// encodings we can state exactly (no custom primaries/white point/gamma).
fn to_libjxl_encoding(desired: &ColorEncodingWithProfile) -> Option<jt::JxlColorEncoding> {
    let ColourEncoding::Enum(enc) = desired.encoding() else { return None };
    if enc.colour_space != ColourSpace::Rgb {
        return None;
    }
    let white_point = match enc.white_point {
        WhitePoint::D65 => jt::JxlWhitePoint::D65,
        WhitePoint::E => jt::JxlWhitePoint::E,
        WhitePoint::Dci => jt::JxlWhitePoint::DCI,
        WhitePoint::Custom(_) => return None,
    };
    let primaries = match enc.primaries {
        Primaries::Srgb => jt::JxlPrimaries::SRGB,
        Primaries::Bt2100 => jt::JxlPrimaries::BT2100,
        Primaries::P3 => jt::JxlPrimaries::P3,
        Primaries::Custom { .. } => return None,
    };
    let transfer_function = match enc.tf {
        TransferFunction::Bt709 => jt::JxlTransferFunction::BT709,
        TransferFunction::Linear => jt::JxlTransferFunction::LINEAR,
        TransferFunction::Srgb => jt::JxlTransferFunction::SRGB,
        TransferFunction::Dci => jt::JxlTransferFunction::DCI,
        // HDR, unknown and custom gamma curves stay with jxl-oxide.
        TransferFunction::Pq | TransferFunction::Hlg | TransferFunction::Unknown | TransferFunction::Gamma { .. } => {
            return None;
        }
    };
    let rendering_intent = match enc.rendering_intent {
        RenderingIntent::Perceptual => jt::JxlRenderingIntent::PERCEPTUAL,
        RenderingIntent::Relative => jt::JxlRenderingIntent::RELATIVE,
        RenderingIntent::Saturation => jt::JxlRenderingIntent::SATURATION,
        RenderingIntent::Absolute => jt::JxlRenderingIntent::ABSOLUTE,
    };
    Some(jt::JxlColorEncoding {
        color_space: jt::JxlColorSpace::RGB,
        white_point,
        white_point_xy: [0.0; 2],
        primaries,
        primaries_red_xy: [0.0; 2],
        primaries_green_xy: [0.0; 2],
        primaries_blue_xy: [0.0; 2],
        transfer_function,
        gamma: 0.0,
        rendering_intent,
    })
}

fn same_encoding(want: &jt::JxlColorEncoding, got: &jt::JxlColorEncoding) -> bool {
    got.color_space == want.color_space
        && got.white_point == want.white_point
        && got.primaries == want.primaries
        && got.transfer_function == want.transfer_function
        && got.rendering_intent == want.rendering_intent
}

/// Decodes `src` with libjxl when the image is one this module has proven matching jxl-oxide;
/// `None` means the caller must decode with jxl-oxide as before (also on any libjxl failure).
pub(super) fn decode(src: &Source, info: &ImageInfo) -> Option<ImageBuf> {
    // One core (or a one-thread pool): libjxl's sequential decode is not faster than jxl-oxide's,
    // so keep today's path unchanged.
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
    let bytes = src.read_all().ok()?;

    // SAFETY: `bytes` outlives the decoder and every pointer passed below; the handle is freed by
    // `Handle`'s Drop on every return path; all FFI signatures match libjxl 0.12's C API.
    unsafe {
        let raw = jd::JxlDecoderCreate(std::ptr::null());
        if raw.is_null() {
            return None;
        }
        let handle = Handle(raw);
        let dec = handle.0;
        let pixels = info.width as u64 * info.height as u64;
        if pixels >= PARALLEL_PIXELS
            && rayon::current_num_threads() > 1
            && JxlDecoderSetParallelRunner(dec, rayon_parallel_runner, std::ptr::null_mut())
                != jd::JxlDecoderStatus::SUCCESS
        {
            return None;
        }
        // Match jxl-oxide, which renders with the image header's orientation applied.
        if JxlDecoderSetKeepOrientation(dec, jt::JxlBool::FALSE) != jd::JxlDecoderStatus::SUCCESS {
            return None;
        }
        let events = jd::JxlDecoderStatus::BASIC_INFO.0
            | jd::JxlDecoderStatus::COLOR_ENCODING.0
            | jd::JxlDecoderStatus::FULL_IMAGE.0;
        if jd::JxlDecoderSubscribeEvents(dec, events) != jd::JxlDecoderStatus::SUCCESS {
            return None;
        }
        if jd::JxlDecoderSetInput(dec, bytes.as_ptr(), bytes.len()) != jd::JxlDecoderStatus::SUCCESS {
            return None;
        }
        jd::JxlDecoderCloseInput(dec);

        let requested = header.xyb.then(|| to_libjxl_encoding(&header.desired)).flatten();
        if header.xyb && requested.is_none() {
            return None;
        }
        let format = jt::JxlPixelFormat {
            num_channels: 4,
            data_type: if bits == 16 { jt::JxlDataType::UINT16 } else { jt::JxlDataType::UINT8 },
            endianness: jt::JxlEndianness::NATIVE,
            align: 0,
        };
        let mut info_out = std::mem::zeroed::<jt::JxlBasicInfo>();
        let mut buf: Vec<u8> = Vec::new();
        let mut have_buffer = false;
        loop {
            let status = jd::JxlDecoderProcessInput(dec);
            if status == jd::JxlDecoderStatus::BASIC_INFO {
                if jd::JxlDecoderGetBasicInfo(dec, &mut info_out) != jd::JxlDecoderStatus::SUCCESS {
                    return None;
                }
                let extras_ok = match (info.has_alpha, info_out.num_extra_channels) {
                    (false, 0) => true,
                    (true, 1) => info_out.alpha_bits == bits && info_out.alpha_premultiplied == jt::JxlBool::FALSE,
                    _ => false,
                };
                let dims_ok = (info_out.xsize == info.width && info_out.ysize == info.height)
                    || (info_out.xsize == info.height && info_out.ysize == info.width);
                if info_out.have_animation != jt::JxlBool::FALSE
                    || info_out.bits_per_sample != bits
                    || info_out.exponent_bits_per_sample != 0
                    || info_out.num_color_channels != 3
                    || !extras_ok
                    || !dims_ok
                {
                    return None;
                }
            } else if status == jd::JxlDecoderStatus::COLOR_ENCODING {
                if let Some(want) = requested.as_ref() {
                    if JxlDecoderSetPreferredColorProfile(dec, want) != jd::JxlDecoderStatus::SUCCESS {
                        return None;
                    }
                    let mut got = std::mem::zeroed::<jt::JxlColorEncoding>();
                    if jd::JxlDecoderGetColorAsEncodedProfile(dec, jd::JxlColorProfileTarget::DATA, &mut got)
                        != jd::JxlDecoderStatus::SUCCESS
                        || !same_encoding(want, &got)
                    {
                        return None;
                    }
                }
            } else if status == jd::JxlDecoderStatus::NEED_IMAGE_OUT_BUFFER {
                let mut size = 0usize;
                if jd::JxlDecoderImageOutBufferSize(dec, &format, &mut size) != jd::JxlDecoderStatus::SUCCESS
                    || size as u64 != expected
                {
                    return None;
                }
                if buf.try_reserve_exact(size).is_err() {
                    return None;
                }
                buf.resize(size, 0);
                if jd::JxlDecoderSetImageOutBuffer(dec, &format, buf.as_mut_ptr() as *mut c_void, size)
                    != jd::JxlDecoderStatus::SUCCESS
                {
                    return None;
                }
                have_buffer = true;
            } else if status == jd::JxlDecoderStatus::FULL_IMAGE {
                // Keep processing until SUCCESS so trailing checks in libjxl still run.
            } else if status == jd::JxlDecoderStatus::SUCCESS {
                break;
            } else {
                // NEED_MORE_INPUT (truncated), ERROR or anything unexpected: jxl-oxide decides.
                return None;
            }
        }
        if !have_buffer || buf.len() as u64 != expected {
            return None;
        }
        ImageBuf::new(info.width, info.height, out_format, buf).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::{EncodeOptions, Encoders, Metadata, prepare};

    fn encode(img: &ImageBuf, opts: &[&str], meta: &Metadata) -> Vec<u8> {
        let encoders = Encoders::default();
        let enc = encoders.for_format(iv_core::FormatId::Jxl).unwrap();
        let pairs: Vec<String> = opts.iter().map(|s| s.to_string()).collect();
        let opts = EncodeOptions::parse(enc.options(), &pairs).unwrap();
        let prepared = prepare(img, enc.info(), [255, 255, 255]);
        enc.encode(&prepared, &opts, meta).unwrap()
    }

    fn eligible(bytes: &[u8]) -> bool {
        let src = Source::from_bytes("a.jxl", bytes.to_vec());
        let reg = crate::default_registry();
        let info = reg.probe(&src).unwrap();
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
        assert!(eligible(&encode(&img, &["lossless=true"], &Metadata::default())));
        assert!(eligible(&encode(&img, &["quality=85"], &Metadata::default())));
        assert!(eligible(&encode(&img, &["lossless=true"], &Metadata { icc: Some(p3.clone()), exif: None })));
        // lossy P3 (XYB to P3) fell back: conversion differs from jxl-oxide
        assert!(!eligible(&encode(&img, &["quality=85"], &Metadata { icc: Some(p3), exif: None })));
        // HDR float fixture
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/jxl/float-hdr.jxl");
        assert!(!eligible(&std::fs::read(path).unwrap()));
        // grey stays with jxl-oxide
        let gray_data: Vec<u8> = (0..32 * 24u32).flat_map(|i| [(i % 256) as u8; 4]).collect();
        let gray = ImageBuf::new(32, 24, PixelFormat::Rgba8, gray_data).unwrap();
        let gray_icc = moxcms::ColorProfile::new_gray_with_gamma(1.8).encode().unwrap();
        assert!(!eligible(&encode(&gray, &["lossless=true"], &Metadata { icc: Some(gray_icc), exif: None })));
        // one-thread pool keeps jxl-oxide
        let one = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
        let src = Source::from_bytes("a.jxl", encode(&img, &["lossless=true"], &Metadata::default()));
        let info = crate::default_registry().probe(&src).unwrap();
        assert!(!one.install(|| decode(&src, &info).is_some()));
    }
}

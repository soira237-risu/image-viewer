//! JPEG XL: the jxl-rs fast path must give the same picture (or the same error) as the
//! jxl-oxide oracle it sits in front of, and anything it cannot prove falls back to jxl-oxide.

use std::io::Cursor;

use image::{DynamicImage, ImageDecoder as _};
use iv_codec::default_registry;
use iv_codec::encode::{EncodeOptions, Encoders, Metadata, prepare};
use iv_core::{CancelToken, Error, FormatId, ImageBuf, PixelFormat, Source};

fn pattern(w: u32, h: u32, alpha: bool, deep: bool) -> ImageBuf {
    let mut data = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let r = ((x * 255 / w.max(1)) as u8).wrapping_add(31);
            let g = ((y * 255 / h.max(1)) as u8).wrapping_add(67);
            let b = ((x * 3 + y * 5) % 256) as u8;
            let a = if alpha { ((x * 11 + y * 7) % 256) as u8 } else { 255 };
            if deep {
                for v in [r, g, b, a] {
                    data.extend_from_slice(&(v as u16 * 257).to_ne_bytes());
                }
            } else {
                data.extend_from_slice(&[r, g, b, a]);
            }
        }
    }
    ImageBuf::new(w, h, if deep { PixelFormat::Rgba16 } else { PixelFormat::Rgba8 }, data).unwrap()
}

fn photo(w: u32, h: u32, deep: bool) -> ImageBuf {
    let mut data = Vec::new();
    let mut seed = 0x1234_5678u32;
    for y in 0..h {
        for x in 0..w {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let noise = (seed % 24) as i32 - 12;
            let wave = (((x as f32 * 0.21).sin() + (y as f32 * 0.13).cos()) * 40.0) as i32;
            let c = |base: i32| (base + wave + noise).clamp(0, 255) as u8;
            let px = [c((x * 200 / w) as i32), c((y * 200 / h) as i32 + 30), c(110), 255];
            if deep {
                for v in px {
                    data.extend_from_slice(&(v as u16 * 257).to_ne_bytes());
                }
            } else {
                data.extend_from_slice(&px);
            }
        }
    }
    ImageBuf::new(w, h, if deep { PixelFormat::Rgba16 } else { PixelFormat::Rgba8 }, data).unwrap()
}

fn encode_jxl(img: &ImageBuf, opts: &[&str], meta: &Metadata) -> Vec<u8> {
    let encoders = Encoders::default();
    let enc = encoders.for_format(FormatId::Jxl).unwrap();
    let pairs: Vec<String> = opts.iter().map(|s| s.to_string()).collect();
    let opts = EncodeOptions::parse(enc.options(), &pairs).unwrap();
    let prepared = prepare(img, enc.info(), [255, 255, 255]);
    enc.encode(&prepared, &opts, meta).unwrap()
}

fn old_err(e: impl std::fmt::Display) -> String {
    format!("jxl-oxide failed to decode: {e}")
}

/// The header-only check `builtin/jxl.rs::is_animated` did before decoding.
fn oxide_header_ok(bytes: &[u8]) -> Result<(), String> {
    use std::io::Read;
    let mut reader = Cursor::new(bytes);
    let mut uninit = jxl_oxide::JxlImage::builder().build_uninit();
    let mut buf = vec![0u8; 4096];
    let mut valid = 0;
    loop {
        let read = reader.read(&mut buf[valid..]).map_err(old_err)?;
        if read == 0 {
            return Err(old_err("the file ends before its image header"));
        }
        valid += read;
        let consumed = uninit.feed_bytes(&buf[..valid]).map_err(old_err)?;
        buf.copy_within(consumed..valid, 0);
        valid -= consumed;
        match uninit.try_init().map_err(old_err)? {
            jxl_oxide::InitializeResult::NeedMoreData(more) => uninit = more,
            jxl_oxide::InitializeResult::Initialized(_) => return Ok(()),
        }
    }
}

/// The old decode path: jxl-oxide through the `image` crate exactly as `builtin/jxl.rs` did,
/// with the same public error text as 0.9.0.
fn oxide_decode(bytes: &[u8]) -> Result<ImageBuf, String> {
    let dec = jxl_oxide::integration::JxlDecoder::new(Cursor::new(bytes.to_vec())).map_err(old_err)?;
    oxide_header_ok(bytes)?;
    let (w, h) = dec.dimensions();
    let color = dec.color_type();
    let img = DynamicImage::from_decoder(dec).map_err(old_err)?;
    let bpc = color.bytes_per_pixel() / color.channel_count();
    if bpc == 4 {
        let raw: Vec<u8> = img.into_rgba32f().into_raw().into_iter().flat_map(f32::to_ne_bytes).collect();
        ImageBuf::new(w, h, PixelFormat::RgbaF32, raw).map_err(old_err)
    } else if bpc == 2 {
        let raw: Vec<u8> = img.into_rgba16().into_raw().into_iter().flat_map(u16::to_ne_bytes).collect();
        ImageBuf::new(w, h, PixelFormat::Rgba16, raw).map_err(old_err)
    } else {
        let raw = img.into_rgba8().into_raw();
        ImageBuf::new(w, h, PixelFormat::Rgba8, raw).map_err(old_err)
    }
}

fn new_decode(bytes: &[u8]) -> Result<iv_codec::Decoded, Error> {
    default_registry().decode_unmanaged(&Source::from_bytes("a.jxl", bytes.to_vec()), &CancelToken::never())
}

/// Repeats what the 0.9.0 registry produced for a failed decode (jxl-oxide error text and the
/// Windows fallback decoder's failure), so damaged-file error text can be compared directly.
struct OldJxl {
    info: iv_codec::DecoderInfo,
}

impl iv_codec::Decoder for OldJxl {
    fn info(&self) -> &iv_codec::DecoderInfo {
        &self.info
    }

    fn probe(&self, src: &Source, _: FormatId) -> iv_core::Result<iv_core::ImageInfo> {
        default_registry().probe(src)
    }

    fn decode(&self, src: &Source, _: FormatId, _: &CancelToken) -> iv_core::Result<iv_codec::Decoded> {
        let bytes = src.read_all()?;
        match oxide_decode(&bytes) {
            Err(msg) => {
                let message = msg.strip_prefix("jxl-oxide failed to decode: ").unwrap_or(&msg).to_string();
                Err(Error::Decode { codec: "jxl-oxide", message })
            }
            Ok(_) => Err(Error::decode("jxl-oxide", "unexpected success in oracle")),
        }
    }
}

fn old_error_text(bytes: &[u8]) -> String {
    let mut reg = iv_codec::Registry::new();
    reg.register(std::sync::Arc::new(OldJxl {
        info: iv_codec::DecoderInfo { id: "jxl-oxide", name: "jxl-oxide", formats: &[FormatId::Jxl], priority: 100 },
    }));
    #[cfg(windows)]
    reg.register(std::sync::Arc::new(iv_codec::WicDecoder::fallback()));
    reg.decode_unmanaged(&Source::from_bytes("a.jxl", bytes.to_vec()), &CancelToken::never())
        .expect_err("expected an error")
        .to_string()
}

/// Maximum absolute difference and mean absolute difference per channel (RGBA), in sample units.
fn diff(a: &ImageBuf, b: &ImageBuf) -> ([i64; 4], [f64; 4]) {
    assert_eq!((a.width(), a.height(), a.format()), (b.width(), b.height(), b.format()));
    let deep = a.format() == PixelFormat::Rgba16;
    assert!(deep || a.format() == PixelFormat::Rgba8, "lossy diff only for integer formats");
    let (mut max, mut sum) = ([0i64; 4], [0u64; 4]);
    let n = a.width() as usize * a.height() as usize;
    for i in 0..n {
        for c in 0..4 {
            let va = if deep {
                let p: &[u16] = bytemuck::cast_slice(a.data());
                p[i * 4 + c] as i64
            } else {
                a.data()[i * 4 + c] as i64
            };
            let vb = if deep {
                let p: &[u16] = bytemuck::cast_slice(b.data());
                p[i * 4 + c] as i64
            } else {
                b.data()[i * 4 + c] as i64
            };
            let d = (va - vb).abs();
            max[c] = max[c].max(d);
            sum[c] += d as u64;
        }
    }
    let mean = sum.map(|s| s as f64 / n as f64);
    (max, mean)
}

fn assert_same_info(new: &iv_core::ImageInfo, probed: &iv_core::ImageInfo) {
    assert_eq!(new.format, probed.format);
    assert_eq!(new.codec, probed.codec);
    assert_eq!((new.width, new.height), (probed.width, probed.height));
    assert_eq!(new.frame_count, probed.frame_count);
    assert_eq!(new.has_alpha, probed.has_alpha);
    assert_eq!(new.bits_per_channel, probed.bits_per_channel);
    assert_eq!(new.orientation, probed.orientation);
    assert_eq!(new.icc_profile, probed.icc_profile);
    assert_eq!(new.exif, probed.exif);
}

fn check_exact(name: &str, bytes: &[u8]) {
    let oracle = oxide_decode(bytes).unwrap_or_else(|e| panic!("{name}: oracle failed: {e}"));
    let got = new_decode(bytes).unwrap_or_else(|e| panic!("{name}: new failed: {e}"));
    assert_same_info(&got.info, &default_registry().probe(&Source::from_bytes("a.jxl", bytes.to_vec())).unwrap());
    assert_eq!(got.image.format(), oracle.format(), "{name}: format");
    assert_eq!((got.image.width(), got.image.height()), (oracle.width(), oracle.height()), "{name}: size");
    assert_eq!(got.image.data(), oracle.data(), "{name}: pixels");
}

fn check_lossy(name: &str, bytes: &[u8], max_bound: i64, mean_bound: f64) {
    let oracle = oxide_decode(bytes).unwrap_or_else(|e| panic!("{name}: oracle failed: {e}"));
    let got = new_decode(bytes).unwrap_or_else(|e| panic!("{name}: new failed: {e}"));
    assert_same_info(&got.info, &default_registry().probe(&Source::from_bytes("a.jxl", bytes.to_vec())).unwrap());
    let (max, mean) = diff(&oracle, &got.image);
    println!("{name}: max={max:?} mean={mean:?}");
    for c in 0..4 {
        assert!(max[c] <= max_bound, "{name}: channel {c} max {} > {max_bound}", max[c]);
        assert!(mean[c] <= mean_bound, "{name}: channel {c} mean {} > {mean_bound}", mean[c]);
    }
}

#[test]
fn lossless_matches_oxide_bit_exactly_at_8_and_16_bits() {
    for deep in [false, true] {
        for alpha in [false, true] {
            let img = pattern(64, 48, alpha, deep);
            let bytes = encode_jxl(&img, &["lossless=true"], &Metadata::default());
            let name = format!("lossless deep={deep} alpha={alpha}");
            check_exact(&name, &bytes);
        }
    }
    // odd sizes, including a single pixel and one-pixel-wide/tall images
    for (w, h) in [(1, 1), (1, 64), (64, 1), (3, 2)] {
        for deep in [false, true] {
            let img = pattern(w, h, true, deep);
            let bytes = encode_jxl(&img, &["lossless=true"], &Metadata::default());
            check_exact(&format!("size {w}x{h} deep={deep}"), &bytes);
        }
    }
}

#[test]
fn lossy_srgb_matches_oxide_closely() {
    for (w, h, alpha) in [(192, 128, false), (192, 128, true), (513, 385, false)] {
        let img = if alpha { pattern(w, h, true, false) } else { photo(w, h, false) };
        for q in ["quality=80", "quality=95", "quality=50"] {
            let bytes = encode_jxl(&img, &[q], &Metadata::default());
            check_lossy(&format!("lossy {q} {w}x{h} alpha={alpha}"), &bytes, 1, 0.3);
        }
    }
    // 16-bit lossy keeps Rgba16
    let img = photo(129, 97, true);
    let bytes = encode_jxl(&img, &["quality=85"], &Metadata::default());
    check_lossy("lossy 16-bit", &bytes, 8, 2.0);
}

fn exif_orientation(o: u16) -> Vec<u8> {
    let mut t = b"II\x2A\x00".to_vec();
    t.extend_from_slice(&8u32.to_le_bytes());
    t.extend_from_slice(&1u16.to_le_bytes());
    t.extend_from_slice(&0x0112u16.to_le_bytes());
    t.extend_from_slice(&3u16.to_le_bytes());
    t.extend_from_slice(&1u32.to_le_bytes());
    t.extend_from_slice(&o.to_le_bytes());
    t.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    t
}

#[test]
fn every_orientation_matches_oxide() {
    let img = pattern(48, 32, true, false);
    for orientation in 1..=8u16 {
        let meta = Metadata { icc: None, exif: Some(exif_orientation(orientation)) };
        let bytes = encode_jxl(&img, &["lossless=true"], &meta);
        check_exact(&format!("orientation {orientation}"), &bytes);
    }
}

#[test]
fn profiles_grey_and_linear_match_oxide() {
    let img = photo(64, 48, false);
    let p3 = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    let adobe = moxcms::ColorProfile::new_adobe_rgb().encode().unwrap();
    let mut linear = moxcms::ColorProfile::new_srgb();
    for trc in [&mut linear.red_trc, &mut linear.green_trc, &mut linear.blue_trc] {
        *trc = Some(moxcms::ToneReprCurve::Parametric(vec![1.0]));
    }
    let linear = linear.encode().unwrap();
    let mut sampled = moxcms::ColorProfile::new_srgb();
    let lut: Vec<u16> = (0..256u32).map(|i| ((i as f64 / 255.0).powf(2.0) * 65535.0).round() as u16).collect();
    for trc in [&mut sampled.red_trc, &mut sampled.green_trc, &mut sampled.blue_trc] {
        *trc = Some(moxcms::ToneReprCurve::Lut(lut.clone()));
    }
    let sampled = sampled.encode().unwrap();
    for (name, icc) in [("p3", p3), ("adobe", adobe), ("linear", linear), ("sampled", sampled)] {
        for opts in [vec!["lossless=true"], vec!["quality=85"]] {
            let meta = Metadata { icc: Some(icc.clone()), exif: None };
            let bytes = encode_jxl(&img, &opts, &meta);
            let label = format!("{name} {opts:?}");
            if opts[0] == "lossless=true" {
                check_exact(&label, &bytes);
            } else {
                check_lossy(&label, &bytes, 1, 0.3);
            }
        }
    }
    // grey image with a grey profile: decoded by the oracle layout (Rgba8 equal channels)
    let gray_data: Vec<u8> = (0..32 * 24u32).flat_map(|i| [(i * 7 % 256) as u8; 3].into_iter().chain([255])).collect();
    let gray = ImageBuf::new(32, 24, PixelFormat::Rgba8, gray_data).unwrap();
    let gray_icc = moxcms::ColorProfile::new_gray_with_gamma(1.8).encode().unwrap();
    let meta = Metadata { icc: Some(gray_icc), exif: None };
    for opts in [vec!["lossless=true"], vec!["quality=85"]] {
        let bytes = encode_jxl(&gray, &opts, &meta);
        if opts[0] == "lossless=true" {
            check_exact(&format!("gray {opts:?}"), &bytes);
        } else {
            check_lossy(&format!("gray {opts:?}"), &bytes, 1, 0.3);
        }
    }
}

#[test]
fn progressive_and_recompressed_jpeg_match_oxide() {
    let img = photo(160, 112, false);
    for opts in [
        vec!["quality=85", "progressive=true"],
        vec!["lossless=true", "progressive=true"],
        vec!["quality=85", "progressive=true", "modular=modular"],
    ] {
        let bytes = encode_jxl(&img, &opts, &Metadata::default());
        if opts.contains(&"lossless=true") {
            check_exact(&format!("progressive {opts:?}"), &bytes);
        } else {
            check_lossy(&format!("progressive {opts:?}"), &bytes, 1, 0.3);
        }
    }
    // a JPEG recompressed losslessly into JPEG XL
    let encoders = Encoders::default();
    let jpeg = encoders.for_format(FormatId::Jpeg).unwrap();
    let jpeg_bytes = jpeg
        .encode(
            &prepare(&img, jpeg.info(), [255, 255, 255]),
            &EncodeOptions::parse(jpeg.options(), &[]).unwrap(),
            &Metadata::default(),
        )
        .unwrap();
    let jxl = encoders.for_format(FormatId::Jxl).unwrap();
    let opts = EncodeOptions::parse(jxl.options(), &[]).unwrap();
    let bytes = jxl.recompress_jpeg(&jpeg_bytes, &opts).unwrap().unwrap();
    check_lossy("recompressed JPEG", &bytes, 1, 0.3);
}

#[repr(C)]
struct JxlExtraChannelInfo {
    ty: i32,
    bits_per_sample: u32,
    exponent_bits_per_sample: u32,
    dim_shift: u32,
    name_length: u32,
    alpha_premultiplied: i32,
    spot_color: [f32; 4],
    cfa_channel: u32,
}

unsafe extern "C" {
    fn JxlEncoderInitExtraChannelInfo(ty: i32, info: *mut JxlExtraChannelInfo);
    fn JxlEncoderSetExtraChannelInfo(
        enc: *mut gamut_jxl_sys::encode::JxlEncoder,
        index: usize,
        info: *const JxlExtraChannelInfo,
    ) -> gamut_jxl_sys::encode::JxlEncoderStatus;
}

/// Small raw libjxl encode with a non-default modular group size (0 = 128, 3 = 1024).
fn encode_group_size(img: &ImageBuf, group_size: i64) -> Vec<u8> {
    encode_raw(img, group_size, false)
}

fn encode_raw(img: &ImageBuf, group_size: i64, premultiplied: bool) -> Vec<u8> {
    use gamut_jxl_sys::encode as je;
    use gamut_jxl_sys::types as jt;
    let (w, h) = (img.width(), img.height());
    let deep = img.format() == PixelFormat::Rgba16;
    let channels = 4u32;
    let data: Vec<u8> = if deep {
        let px: &[u16] = bytemuck::cast_slice(img.data());
        bytemuck::cast_slice(px).to_vec()
    } else {
        img.data().to_vec()
    };
    // SAFETY: every pointer is valid for the call that reads it; handle freed before return.
    unsafe {
        let enc = je::JxlEncoderCreate(std::ptr::null());
        assert!(!enc.is_null());
        let mut info = std::mem::zeroed::<jt::JxlBasicInfo>();
        je::JxlEncoderInitBasicInfo(&mut info);
        info.xsize = w;
        info.ysize = h;
        info.bits_per_sample = if deep { 16 } else { 8 };
        info.num_color_channels = 3;
        info.num_extra_channels = 1;
        info.alpha_bits = info.bits_per_sample;
        info.uses_original_profile = jt::JxlBool::TRUE;
        info.alpha_premultiplied = if premultiplied { jt::JxlBool::TRUE } else { jt::JxlBool::FALSE };
        assert_eq!(je::JxlEncoderSetBasicInfo(enc, &info), je::JxlEncoderStatus::SUCCESS);
        if premultiplied {
            let mut ec = std::mem::zeroed::<JxlExtraChannelInfo>();
            JxlEncoderInitExtraChannelInfo(0, &mut ec);
            ec.bits_per_sample = info.bits_per_sample;
            ec.alpha_premultiplied = 1;
            assert_eq!(JxlEncoderSetExtraChannelInfo(enc, 0, &ec), je::JxlEncoderStatus::SUCCESS);
        }
        let color = jt::JxlColorEncoding {
            color_space: jt::JxlColorSpace::RGB,
            white_point: jt::JxlWhitePoint::D65,
            white_point_xy: [0.0; 2],
            primaries: jt::JxlPrimaries::SRGB,
            primaries_red_xy: [0.0; 2],
            primaries_green_xy: [0.0; 2],
            primaries_blue_xy: [0.0; 2],
            transfer_function: jt::JxlTransferFunction::SRGB,
            gamma: 0.0,
            rendering_intent: jt::JxlRenderingIntent::RELATIVE,
        };
        assert_eq!(je::JxlEncoderSetColorEncoding(enc, &color), je::JxlEncoderStatus::SUCCESS);
        let frame = je::JxlEncoderFrameSettingsCreate(enc, std::ptr::null());
        assert!(!frame.is_null());
        assert_eq!(
            je::JxlEncoderFrameSettingsSetOption(frame, je::JxlEncoderFrameSettingId(0), 1),
            je::JxlEncoderStatus::SUCCESS
        );
        assert_eq!(
            je::JxlEncoderFrameSettingsSetOption(frame, je::JxlEncoderFrameSettingId(11), 1),
            je::JxlEncoderStatus::SUCCESS
        );
        assert_eq!(
            je::JxlEncoderFrameSettingsSetOption(frame, je::JxlEncoderFrameSettingId(26), group_size),
            je::JxlEncoderStatus::SUCCESS
        );
        assert_eq!(je::JxlEncoderSetFrameLossless(frame, jt::JxlBool::TRUE), je::JxlEncoderStatus::SUCCESS);
        let fmt = jt::JxlPixelFormat {
            num_channels: channels,
            data_type: if deep { jt::JxlDataType::UINT16 } else { jt::JxlDataType::UINT8 },
            endianness: jt::JxlEndianness::NATIVE,
            align: 0,
        };
        assert_eq!(
            je::JxlEncoderAddImageFrame(frame, &fmt, data.as_ptr() as *const _, data.len()),
            je::JxlEncoderStatus::SUCCESS
        );
        je::JxlEncoderCloseInput(enc);
        let mut out = Vec::new();
        let mut chunk = 64 * 1024usize;
        loop {
            let filled = out.len();
            out.resize(filled + chunk, 0);
            let mut next = out.as_mut_ptr().add(filled);
            let mut room = chunk;
            let status = je::JxlEncoderProcessOutput(enc, &mut next, &mut room);
            out.truncate(filled + chunk - room);
            match status {
                je::JxlEncoderStatus::SUCCESS => break,
                je::JxlEncoderStatus::NEED_MORE_OUTPUT => chunk = (chunk * 2).min(4 * 1024 * 1024),
                other => panic!("encode status {}", other.0),
            }
        }
        je::JxlEncoderDestroy(enc);
        out
    }
}

#[test]
fn premultiplied_alpha_matches_oxide() {
    for deep in [false, true] {
        let img = pattern(48, 32, true, deep);
        let bytes = encode_raw(&img, 1, true);
        check_exact(&format!("premultiplied deep={deep}"), &bytes);
    }
}

#[test]
fn non_default_group_sizes_match_oxide() {
    for deep in [false, true] {
        let img = pattern(300, 260, true, deep);
        for group in [0i64, 2, 3] {
            let bytes = encode_group_size(&img, group);
            check_exact(&format!("group size {group} deep={deep}"), &bytes);
        }
    }
}

#[test]
fn float_hdr_falls_back_and_matches_oxide() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/jxl/float-hdr.jxl");
    let bytes = std::fs::read(path).unwrap();
    let oracle = oxide_decode(&bytes).unwrap();
    let got = new_decode(&bytes).unwrap();
    assert_eq!(got.image.format(), PixelFormat::RgbaF32);
    assert_eq!(got.image.data(), oracle.data());
}

#[test]
fn truncated_and_bit_flipped_files_behave_like_oxide() {
    let img = pattern(64, 48, true, false);
    let bytes = encode_jxl(&img, &["lossless=true"], &Metadata::default());
    let mut cases = 0usize;
    let mut offsets: Vec<usize> = (0..bytes.len()).take(200).collect();
    offsets.push(bytes.len().saturating_sub(1));
    for cut in offsets {
        cases += 1;
        let cut_bytes = &bytes[..cut.min(bytes.len())];
        let oracle = oxide_decode(cut_bytes);
        let got = new_decode(cut_bytes);
        match (got, oracle) {
            (Ok(got), Ok(oracle)) => assert_eq!(got.image.data(), oracle.data(), "truncated at {cut}: pixels"),
            (Err(got), Err(_)) => {
                assert_eq!(got.to_string(), old_error_text(cut_bytes), "truncated at {cut}: error text")
            }
            (got, oracle) => panic!("truncated at {cut}: new ok={} oracle ok={}", got.is_ok(), oracle.is_ok()),
        }
    }
    for i in 0..bytes.len() {
        cases += 1;
        let mut flipped = bytes.clone();
        flipped[i] ^= 0xFF;
        let oracle = oxide_decode(&flipped);
        let got = new_decode(&flipped);
        match (got, oracle) {
            (Ok(got), Ok(oracle)) => assert_eq!(got.image.data(), oracle.data(), "flip at {i}: pixels"),
            (Err(got), Err(_)) => {
                assert_eq!(got.to_string(), old_error_text(&flipped), "flip at {i}: error text")
            }
            (got, oracle) => panic!("flip at {i}: new ok={} oracle ok={}", got.is_ok(), oracle.is_ok()),
        }
    }
    assert!(cases >= 240, "only {cases} damaged-file cases");
}

#[test]
fn threads_one_two_and_eight_give_the_same_pixels() {
    let lossless = encode_jxl(&pattern(96, 64, true, false), &["lossless=true"], &Metadata::default());
    let lossy = encode_jxl(&photo(96, 64, false), &["quality=85"], &Metadata::default());
    let lossy16 = encode_jxl(&photo(64, 48, true), &["quality=85"], &Metadata::default());
    for threads in [1usize, 2, 8] {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
        pool.install(|| {
            let got = new_decode(&lossless).unwrap();
            let oracle = oxide_decode(&lossless).unwrap();
            assert_eq!(got.image.data(), oracle.data(), "lossless threads={threads}");
            for (name, bytes) in [("lossy8", &lossy), ("lossy16", &lossy16)] {
                let got = new_decode(bytes).unwrap();
                let oracle = oxide_decode(bytes).unwrap();
                let (max, mean) = diff(&oracle, &got.image);
                let max_bound = if name == "lossy16" { 8 } else { 1 };
                let mean_bound = if name == "lossy16" { 2.0 } else { 0.3 };
                for c in 0..4 {
                    assert!(max[c] <= max_bound, "{name} threads={threads} c={c} max {}", max[c]);
                    assert!(mean[c] <= mean_bound, "{name} threads={threads} c={c} mean {}", mean[c]);
                }
            }
        });
    }
}

#[test]
fn a_tiny_file_claiming_huge_dimensions_is_refused_before_allocating() {
    // Bare JXL codestream header: signature, 65535x65535 square size, all-default metadata.
    // (No frame data; the size check must refuse it before any pixel allocation or jxl-rs runs.)
    let bytes = vec![0xff, 0x0a, 0xf4, 0xff, 0x27, 0x03];
    let reg = default_registry();
    let info = reg.probe(&Source::from_bytes("huge.jxl", bytes.clone())).unwrap();
    assert_eq!((info.width, info.height), (65535, 65535));
    let err = reg.decode_unmanaged(&Source::from_bytes("huge.jxl", bytes), &CancelToken::never()).unwrap_err();
    assert!(matches!(err, Error::TooLarge { width: 65535, height: 65535, .. }), "{err:?}");
}

#[test]
fn cancelled_decode_is_cancelled() {
    let img = pattern(40, 32, false, false);
    let bytes = encode_jxl(&img, &["lossless=true"], &Metadata::default());
    let cancel = CancelToken::new();
    cancel.cancel();
    let res = default_registry().decode_unmanaged(&Source::from_bytes("a.jxl", bytes), &cancel);
    assert!(matches!(res, Err(Error::Cancelled)), "{res:?}");
}

#[test]
fn a_cancelled_decode_is_never_reported_as_a_broken_file() {
    let bytes = encode_jxl(&photo(512, 512, false), &["quality=85"], &Metadata::default());
    let reg = std::sync::Arc::new(default_registry());
    for _ in 0..8 {
        let token = CancelToken::new();
        let t2 = token.clone();
        let reg2 = reg.clone();
        let src = Source::from_bytes("a.jxl", bytes.clone());
        let h = std::thread::spawn(move || reg2.decode_unmanaged(&src, &t2));
        token.cancel();
        let res = h.join().unwrap();
        assert!(res.is_ok() || matches!(res, Err(Error::Cancelled)), "cancelled decode gave {res:?}");
    }
}

#[test]
fn parallel_concurrent_decodes_give_the_same_pixels() {
    let img = photo(256, 256, false);
    let bytes = encode_jxl(&img, &["quality=85"], &Metadata::default());
    let expected = new_decode(&bytes).unwrap().image;
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let bytes = bytes.clone();
            std::thread::spawn(move || new_decode(&bytes).map(|d| d.image).unwrap())
        })
        .collect();
    for h in handles {
        let got = h.join().unwrap();
        assert_eq!(got.data(), expected.data());
    }
}

/// `jpeg` recompressed by libjxl with its adaptive LF smoothing setting (-1 default, 0 off, 1 on).
fn recompress_raw(jpeg: &[u8], lf_smoothing: i64) -> Vec<u8> {
    use gamut_jxl_sys::encode as je;
    use gamut_jxl_sys::types as jt;
    let ok = je::JxlEncoderStatus::SUCCESS;
    // SAFETY: every pointer is valid for the call that reads it; handle freed before return.
    unsafe {
        let enc = je::JxlEncoderCreate(std::ptr::null());
        assert!(!enc.is_null());
        assert_eq!(je::JxlEncoderUseContainer(enc, jt::JxlBool::TRUE), ok);
        assert_eq!(je::JxlEncoderStoreJPEGMetadata(enc, jt::JxlBool::TRUE), ok);
        let frame = je::JxlEncoderFrameSettingsCreate(enc, std::ptr::null());
        assert!(!frame.is_null());
        let set = |id, value| je::JxlEncoderFrameSettingsSetOption(frame, je::JxlEncoderFrameSettingId(id), value);
        assert_eq!(set(0, 7), ok);
        // JXL_ENC_FRAME_SETTING_JPEG_RECON_LFS
        assert_eq!(set(42, lf_smoothing), ok);
        assert_eq!(je::JxlEncoderAddJPEGFrame(frame, jpeg.as_ptr(), jpeg.len()), ok);
        je::JxlEncoderCloseInput(enc);
        let mut out = vec![0u8; jpeg.len() * 2 + 65536];
        let (mut next, mut room) = (out.as_mut_ptr(), out.len());
        assert_eq!(je::JxlEncoderProcessOutput(enc, &mut next, &mut room), ok);
        out.truncate(out.len() - room);
        je::JxlEncoderDestroy(enc);
        out
    }
}

/// libjxl 0.13 smooths the LF of recompressed 4:4:4 JPEGs by default. Files other programs make
/// that way give their JPEG back, and the ones written here keep the smoothing off, so that older
/// decoders can do so too.
#[test]
fn recompressed_jpegs_with_lf_smoothing_come_back_and_are_not_written() {
    let rgb: Vec<u8> =
        photo(160, 112, false).data().as_chunks::<4>().0.iter().flat_map(|px| [px[0], px[1], px[2]]).collect();
    let mut jpeg = Vec::new();
    // 4:4:4: libjxl leaves subsampled JPEGs unsmoothed
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80)
        .encode(&rgb, 160, 112, image::ExtendedColorType::Rgb8)
        .unwrap();

    let (default, smoothed, plain) = (recompress_raw(&jpeg, -1), recompress_raw(&jpeg, 1), recompress_raw(&jpeg, 0));
    assert_eq!(default, smoothed, "libjxl smooths 4:4:4 JPEGs by default");
    assert_ne!(plain, smoothed);
    for (name, jxl) in [("smoothed", &smoothed), ("plain", &plain)] {
        let (back, _) = iv_codec::jpeg_from_jxl(&Source::from_bytes("a.jxl", jxl.clone())).unwrap().expect(name);
        assert!(back == jpeg, "{name}: not the original JPEG");
        check_lossy(name, jxl, 1, 0.3);
    }

    let encoders = Encoders::default();
    let enc = encoders.for_format(FormatId::Jxl).unwrap();
    let written = enc.recompress_jpeg(&jpeg, &EncodeOptions::parse(enc.options(), &[]).unwrap()).unwrap().unwrap();
    assert!(written == plain, "recompressed files are written without LF smoothing");
}

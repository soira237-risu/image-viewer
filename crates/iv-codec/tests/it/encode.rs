//! Every encoder, round-tripped through the decoders: lossless formats must be pixel-exact,
//! lossy ones above a PSNR floor; metadata must survive.

use iv_codec::default_registry;
use iv_codec::encode::{EncodeOptions, Encoders, Metadata, prepare};
use iv_core::{CancelToken, FormatId, ImageBuf, Orientation, PixelFormat, Source};

/// Smooth gradients (compress like photos) with an optional alpha ramp.
fn gradient(w: u32, h: u32, alpha: bool) -> ImageBuf {
    let mut data = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let a = if alpha { (x * 255 / (w - 1)) as u8 } else { 255 };
            data.extend_from_slice(&[(x * 255 / (w - 1)) as u8, (y * 255 / (h - 1)) as u8, 128, a]);
        }
    }
    ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap()
}

fn round_trip(format: FormatId, img: &ImageBuf, opts: &[&str], meta: &Metadata) -> (iv_codec::Decoded, Vec<u8>) {
    let encoders = Encoders::default();
    let enc = encoders.for_format(format).unwrap_or_else(|| panic!("no encoder for {format}"));
    let opts = EncodeOptions::parse(enc.options(), &opts.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
    let prepared = prepare(img, enc.info(), [255, 255, 255]);
    let bytes = enc.encode(&prepared, &opts, meta).unwrap();
    let name = format!("out.{}", format.canonical_extension());
    let decoded = default_registry().decode(&Source::from_bytes(name, bytes.clone()), &CancelToken::never()).unwrap();
    assert_eq!(decoded.info.format, format, "the output is recognised as {format}");
    (decoded, bytes)
}

fn psnr(a: &ImageBuf, b: &ImageBuf) -> f64 {
    let (a, b) = (a.to_rgba8(), b.to_rgba8());
    let mse: f64 = a
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .flat_map(|(p, q)| (0..3).map(move |c| (p[c] as f64 - q[c] as f64).powi(2)))
        .sum::<f64>()
        / (a.len() / 4 * 3) as f64;
    if mse == 0.0 { f64::INFINITY } else { 10.0 * (255.0f64 * 255.0 / mse).log10() }
}

#[test]
fn lossless_formats_are_exact() {
    let img = gradient(64, 48, true);
    for (format, opts) in [
        (FormatId::Png, vec![]),
        (FormatId::Webp, vec!["lossless=true"]),
        (FormatId::Jxl, vec!["lossless=true"]),
        // quality 100 is libjxl's lossless, as in cjxl
        (FormatId::Jxl, vec!["quality=100", "effort=3"]),
        (FormatId::Tiff, vec![]),
        (FormatId::Qoi, vec![]),
        (FormatId::Bmp, vec![]),
    ] {
        let (d, _) = round_trip(format, &img, &opts, &Metadata::default());
        assert_eq!(d.image.to_rgba8(), img.to_rgba8(), "{format}");
    }
}

#[test]
fn lossy_formats_stay_above_a_quality_floor() {
    let img = gradient(128, 96, false);
    for (format, opts, floor) in [
        (FormatId::Jpeg, vec!["quality=90"], 38.0),
        (FormatId::Webp, vec!["quality=85"], 35.0),
        (FormatId::Avif, vec!["quality=75", "speed=8"], 35.0),
    ] {
        let (d, _) = round_trip(format, &img, &opts, &Metadata::default());
        let p = psnr(&d.image, &img);
        assert!(p >= floor, "{format}: PSNR {p:.1} dB < {floor}");
    }
}

#[test]
fn quality_option_changes_size() {
    let img = gradient(128, 96, false);
    let (_, small) = round_trip(FormatId::Jpeg, &img, &["quality=20"], &Metadata::default());
    let (_, large) = round_trip(FormatId::Jpeg, &img, &["quality=98"], &Metadata::default());
    assert!(small.len() < large.len(), "{} vs {}", small.len(), large.len());
}

#[test]
fn transparency_survives_where_supported_and_is_flattened_elsewhere() {
    let img = gradient(32, 16, true);
    let (webp, _) = round_trip(FormatId::Webp, &img, &["quality=90"], &Metadata::default());
    assert!(webp.info.has_alpha);
    let left = webp.image.to_rgba8()[3];
    assert!(left < 10, "lossy WebP keeps alpha: {left}");

    let (jpeg, _) = round_trip(FormatId::Jpeg, &img, &["quality=95"], &Metadata::default());
    let px = &jpeg.image.to_rgba8()[..4];
    assert!(px[0] > 240 && px[1] > 240 && px[2] > 240 && px[3] == 255, "transparent pixel became white: {px:?}");
}

#[test]
fn sixteen_bit_survives_png_and_tiff() {
    let data: Vec<u16> = (0..16u16).flat_map(|i| [i * 4000 + 1, 65535 - i * 3000, 12345, 65535]).collect();
    let img = ImageBuf::new(4, 4, PixelFormat::Rgba16, bytemuck::cast_slice(&data).to_vec()).unwrap();
    for format in [FormatId::Png, FormatId::Tiff] {
        let (d, _) = round_trip(format, &img, &[], &Metadata::default());
        assert_eq!(d.image.format(), PixelFormat::Rgba16, "{format}");
        assert_eq!(d.image.data(), img.data(), "{format}");
    }
}

/// Minimal EXIF (TIFF) block with IFD0 orientation.
fn exif_with_orientation(o: u16) -> Vec<u8> {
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
fn icc_and_exif_are_embedded() {
    let img = gradient(32, 16, false);
    let icc = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    let meta = Metadata { icc: Some(icc.clone()), exif: Some(exif_with_orientation(6)) };
    for (format, opts) in [
        (FormatId::Jpeg, vec![]),
        (FormatId::Png, vec![]),
        (FormatId::Webp, vec!["lossless=true"]),
        (FormatId::Webp, vec!["quality=80"]),
    ] {
        let (d, _) = round_trip(format, &img, &opts, &meta);
        assert_eq!(d.info.icc_profile.as_deref(), Some(icc.as_slice()), "{format} {opts:?}: ICC");
        assert!(d.color_managed, "{format}");
        if format == FormatId::Jpeg {
            assert_eq!(d.info.orientation, Orientation::Rotate90, "JPEG EXIF orientation");
        }
    }
}

/// `EncoderInfo::embeds_icc` is what the export path trusts to decide whether to convert the
/// pixels to sRGB instead: it must say exactly which encoders write the profile.
#[test]
fn every_encoder_says_truly_whether_it_embeds_the_profile() {
    // not tiny: with decode limits set, `image` caps a TIFF tag at the pixel buffer's size in
    // `tiff::decoder::ifd::Value`s (one per byte), so a 32x16 TIFF loses a 600-byte profile
    let img = gradient(128, 96, false);
    let icc = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    let meta = Metadata { icc: Some(icc), exif: None };
    let mut embedding = Vec::new();
    for enc in Encoders::default().all() {
        let format = enc.info().format;
        let (d, _) = round_trip(format, &img, &[], &meta);
        assert_eq!(d.info.icc_profile.is_some(), enc.info().embeds_icc, "{format}");
        if enc.info().embeds_icc {
            embedding.push(format);
        }
    }
    use FormatId::*;
    assert_eq!(embedding, [Jpeg, Png, Webp, Jxl, Tiff]);
}

/// Photo-like content: smooth gradients with fine deterministic texture, so lossy encoders have
/// detail to trade away (a plain gradient compresses to almost nothing at any quality).
fn photo(w: u32, h: u32) -> ImageBuf {
    let mut data = Vec::with_capacity((w * h * 4) as usize);
    let mut seed = 0x2545_f491u32;
    for y in 0..h {
        for x in 0..w {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let noise = (seed % 24) as i32 - 12;
            let wave = (((x as f32 * 0.21).sin() + (y as f32 * 0.13).cos()) * 40.0) as i32;
            let c = |base: i32| (base + wave + noise).clamp(0, 255) as u8;
            data.extend_from_slice(&[c((x * 200 / w) as i32), c((y * 200 / h) as i32 + 30), c(110), 255]);
        }
    }
    ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap()
}

#[test]
fn lossy_jpeg_xl_trades_size_for_quality() {
    let img = photo(192, 128);
    let mut last = usize::MAX;
    // floors a little under what libjxl 0.12 gives on this image (34.7, 31.7, 31.0 dB)
    for (quality, floor) in [(90, 32.0), (75, 29.0), (50, 27.0)] {
        let q = format!("quality={quality}");
        let (d, bytes) = round_trip(FormatId::Jxl, &img, &[&q], &Metadata::default());
        let p = psnr(&d.image, &img);
        assert!(p >= floor, "quality {quality}: PSNR {p:.1} dB < {floor}");
        assert!(p.is_finite(), "quality {quality} is lossy");
        assert!(bytes.len() < last, "quality {quality}: {} bytes, not below {last}", bytes.len());
        last = bytes.len();
    }
    // lossless keeps every value and costs more than visually lossless
    let (exact, lossless) = round_trip(FormatId::Jxl, &img, &["lossless=true"], &Metadata::default());
    assert_eq!(exact.image.to_rgba8(), img.to_rgba8());
    let (_, q90) = round_trip(FormatId::Jxl, &img, &["quality=90"], &Metadata::default());
    assert!(lossless.len() > q90.len(), "lossless {} vs quality 90 {}", lossless.len(), q90.len());
}

#[test]
fn jpeg_xl_quality_follows_libjxl_distance() {
    use iv_codec::encode::jxl_distance_from_quality as d;
    assert_eq!(d(100.0), 0.0);
    assert!((d(90.0) - 1.0).abs() < 1e-6);
    assert!((d(75.0) - 2.35).abs() < 1e-6);
    assert!((d(30.0) - 6.4).abs() < 1e-5);
    assert!((d(0.0) - 25.0).abs() < 1e-6);
    // continuous where the two pieces meet, and rising as quality falls
    assert!((d(29.999) - d(30.0)).abs() < 0.01);
    assert!((1..100).all(|q| d(q as f32) > d(q as f32 + 1.0)));
}

#[test]
fn jpeg_xl_effort_is_validated_and_changes_the_encode() {
    let enc = Encoders::default();
    let jxl = enc.for_format(FormatId::Jxl).unwrap();
    assert!(EncodeOptions::parse(jxl.options(), &["effort=0".into()]).is_err());
    assert!(EncodeOptions::parse(jxl.options(), &["effort=10".into()]).is_err());
    let img = photo(96, 64);
    let (_, fast) = round_trip(FormatId::Jxl, &img, &["effort=1", "lossless=true"], &Metadata::default());
    let (_, slow) = round_trip(FormatId::Jxl, &img, &["effort=9", "lossless=true"], &Metadata::default());
    assert!(slow.len() < fast.len(), "effort 9 {} vs effort 1 {}", slow.len(), fast.len());
}

#[test]
fn jpeg_xl_keeps_alpha_lossy_and_lossless() {
    let img = gradient(64, 32, true);
    for opts in [vec!["lossless=true"], vec!["quality=90"], vec!["quality=50"]] {
        let (d, _) = round_trip(FormatId::Jxl, &img, &opts, &Metadata::default());
        assert!(d.info.has_alpha, "{opts:?}");
        let (a, b) = (d.image.to_rgba8(), img.to_rgba8());
        let worst = a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0).map(|(p, q)| p[3].abs_diff(q[3])).max();
        let allowed = if opts[0] == "lossless=true" { 0 } else { 4 };
        assert!(worst.unwrap() <= allowed, "{opts:?}: alpha off by {worst:?}");
    }
}

#[test]
fn jpeg_xl_keeps_sixteen_bits_lossy_and_lossless() {
    // a 16-bit ramp whose low bits matter: 8-bit storage would round them away
    let (w, h) = (32u32, 16u32);
    let data: Vec<u16> = (0..w * h)
        .flat_map(|i| {
            let (x, y) = ((i % w) as u16, (i / w) as u16);
            [x * 2000 + 7, y * 4000 + 3, 30000 + x * 13, 65535 - y * 1000]
        })
        .collect();
    let img = ImageBuf::new(w, h, PixelFormat::Rgba16, bytemuck::cast_slice(&data).to_vec()).unwrap();
    let (exact, _) = round_trip(FormatId::Jxl, &img, &["lossless=true"], &Metadata::default());
    assert_eq!(exact.image.format(), PixelFormat::Rgba16);
    assert_eq!(exact.image.data(), img.data(), "lossless 16-bit is exact");

    let (lossy, _) = round_trip(FormatId::Jxl, &img, &["quality=95"], &Metadata::default());
    assert_eq!(lossy.image.format(), PixelFormat::Rgba16, "lossy keeps the depth");
    assert!(lossy.info.has_alpha);
    let got: &[u16] = bytemuck::cast_slice(lossy.image.data());
    let mse = got.iter().zip(&data).map(|(&a, &b)| (a as f64 - b as f64).powi(2)).sum::<f64>() / data.len() as f64;
    let psnr16 = 10.0 * (65535.0f64 * 65535.0 / mse).log10();
    assert!(psnr16 > 40.0, "16-bit lossy PSNR {psnr16:.1} dB");
    // values that 8-bit storage cannot hold come back (not multiples of 257)
    assert!(got.iter().filter(|v| **v % 257 != 0).count() > got.len() / 2);
}

/// The payload of the first box of `ty` in a JPEG XL container, if it is stored uncompressed.
fn jxl_box<'a>(file: &'a [u8], ty: &[u8; 4]) -> Option<&'a [u8]> {
    let mut at = 0;
    while at + 8 <= file.len() {
        let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        let end = if size == 0 { file.len() } else { at + size };
        if &file[at + 4..at + 8] == ty {
            return file.get(at + 8..end);
        }
        if size < 8 {
            return None;
        }
        at = end;
    }
    None
}

#[test]
fn jpeg_xl_embeds_icc_and_exif() {
    let img = gradient(32, 16, false);
    let icc = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    let exif = exif_with_orientation(6);
    let meta = Metadata { icc: Some(icc.clone()), exif: Some(exif.clone()) };
    let primaries = |p: &[u8]| {
        let p = moxcms::ColorProfile::new_from_slice(p).unwrap();
        [p.red_colorant, p.green_colorant, p.blue_colorant].map(|c| [c.x, c.y, c.z])
    };
    for opts in [vec!["lossless=true"], vec!["quality=80"]] {
        let (d, bytes) = round_trip(FormatId::Jxl, &img, &opts, &meta);
        // libjxl stores a profile it recognises (Display P3) as the colour space's code, and the
        // decoder hands back an equivalent profile of its own: the same primaries, other bytes
        let got = primaries(d.info.icc_profile.as_deref().expect("a colour profile"));
        let want = primaries(&icc);
        for (g, w) in got.iter().flatten().zip(want.iter().flatten()) {
            assert!((g - w).abs() < 2e-3, "{opts:?}: primaries {got:?} vs {want:?}");
        }
        assert!(d.color_managed, "{opts:?}");
        assert!(bytes.starts_with(b"\0\0\0\x0cJXL \r\n\x87\n"), "{opts:?}: EXIF needs the container");
        // the box is the 4-byte TIFF header offset, then the EXIF block
        let boxed = jxl_box(&bytes, b"Exif").expect("Exif box");
        assert_eq!(&boxed[4..], exif.as_slice(), "{opts:?}");
        // and the decoder reads it back, so a JPEG XL's EXIF survives being saved again
        assert_eq!(d.info.exif.as_deref(), Some(exif.as_slice()), "{opts:?}");
    }
    // a profile with a sampled tone curve (here gamma 2.0 on sRGB primaries) has no code: kept
    // byte for byte, and the lossy encode converts through it (libjxl's colour management)
    let mut sampled = moxcms::ColorProfile::new_srgb();
    let lut: Vec<u16> = (0..256u32).map(|i| ((i as f64 / 255.0).powf(2.0) * 65535.0).round() as u16).collect();
    for trc in [&mut sampled.red_trc, &mut sampled.green_trc, &mut sampled.blue_trc] {
        *trc = Some(moxcms::ToneReprCurve::Lut(lut.clone()));
    }
    let sampled = sampled.encode().unwrap();
    let meta = Metadata { icc: Some(sampled.clone()), exif: None };
    // lossless: the pixels and the profile as they were
    let (exact, bytes) = round_trip(FormatId::Jxl, &img, &["lossless=true"], &meta);
    assert_eq!(exact.info.icc_profile.as_deref(), Some(sampled.as_slice()));
    let stored =
        default_registry().decode_unmanaged(&Source::from_bytes("a.jxl", bytes), &CancelToken::never()).unwrap();
    assert_eq!(stored.image.to_rgba8(), img.to_rgba8());
    // lossy: the file still names the original profile, and jxl-oxide renders the XYB pixels to
    // sRGB; they match the input taken through the gamma 2.0 curve to sRGB
    let (lossy, bytes) = round_trip(FormatId::Jxl, &img, &["quality=95"], &meta);
    let file = jxl_oxide::JxlImage::builder().read(&bytes[..]).unwrap();
    assert_eq!(file.original_icc(), Some(sampled.as_slice()));
    let to_srgb = |v: u8| {
        let l = (v as f64 / 255.0).powi(2);
        let s = if l <= 0.003_130_8 { 12.92 * l } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 };
        (s * 255.0).round() as u8
    };
    let expected: Vec<u8> =
        img.to_rgba8().iter().enumerate().map(|(i, &v)| if i % 4 == 3 { v } else { to_srgb(v) }).collect();
    let expected = ImageBuf::new(img.width(), img.height(), PixelFormat::Rgba8, expected).unwrap();
    let p = psnr(&lossy.image, &expected);
    assert!(p >= 35.0, "lossy pixels follow the profile: PSNR {p:.1}");
    // without metadata: a bare codestream, sRGB
    let (_, bytes) = round_trip(FormatId::Jxl, &img, &["quality=80"], &Metadata::default());
    assert!(bytes.starts_with(&[0xFF, 0x0A]), "bare codestream");
    // a CMYK profile does not describe RGB pixels: left out instead of failing the encode
    let mut cmyk = icc.clone();
    cmyk[16..20].copy_from_slice(b"CMYK");
    let (_, bytes) = round_trip(FormatId::Jxl, &img, &["quality=80"], &Metadata { icc: Some(cmyk), exif: None });
    assert!(bytes.starts_with(&[0xFF, 0x0A]));
}

#[test]
fn jpeg_xl_writes_gray_pixels_as_gray_with_their_profile() {
    // a gray picture under a gamma 1.8 gray profile (what a gray source decodes to: equal RGB)
    let (w, h) = (24u32, 8u32);
    let gray: Vec<u8> = (0..w * h).flat_map(|i| [(i * 7 % 256) as u8; 3].into_iter().chain([255])).collect();
    let img = ImageBuf::new(w, h, PixelFormat::Rgba8, gray).unwrap();
    let profile = moxcms::ColorProfile::new_gray_with_gamma(1.8).encode().unwrap();
    let meta = Metadata { icc: Some(profile), exif: None };
    let space = |icc: Option<&[u8]>| icc.map(|p| p[16..20].to_vec());
    for opts in [["lossless=true"], ["quality=90"]] {
        let (d, bytes) = round_trip(FormatId::Jxl, &img, &opts, &meta);
        let header = jxl_oxide::JxlImage::builder().read(&bytes[..]).unwrap();
        assert!(header.image_header().metadata.grayscale(), "{opts:?}: written as gray");
        // the curve is the profile's, not sRGB's: kept, and the viewer converts through it
        assert_eq!(space(d.info.icc_profile.as_deref()), Some(b"GRAY".to_vec()), "{opts:?}");
        let trc = moxcms::ColorProfile::new_from_slice(d.info.icc_profile.as_deref().unwrap()).unwrap().gray_trc;
        let mid = match trc.expect("a gray tone curve") {
            moxcms::ToneReprCurve::Parametric(p) => 0.5f64.powf(p[0] as f64),
            moxcms::ToneReprCurve::Lut(l) if l.len() == 1 => 0.5f64.powf(l[0] as f64 / 256.0),
            moxcms::ToneReprCurve::Lut(l) => l[l.len() / 2] as f64 / 65535.0,
        };
        assert!((mid - 0.5f64.powf(1.8)).abs() < 0.01, "{opts:?}: gamma 1.8, mid-gray at {mid:.3}");
        let stored =
            default_registry().decode_unmanaged(&Source::from_bytes("g.jxl", bytes), &CancelToken::never()).unwrap();
        if opts[0] == "lossless=true" {
            assert_eq!(stored.image.to_rgba8(), img.to_rgba8(), "exact gray samples");
        } else {
            let p = psnr(&stored.image, &img);
            assert!(p > 35.0, "PSNR {p:.1}");
        }
    }
    // a pixel an edit coloured: the gray profile no longer describes the image, which goes out
    // as sRGB colour
    let mut coloured = img.to_rgba8().into_owned();
    coloured[0] = 200;
    let coloured = ImageBuf::new(w, h, PixelFormat::Rgba8, coloured).unwrap();
    let (d, bytes) = round_trip(FormatId::Jxl, &coloured, &["lossless=true"], &meta);
    assert_ne!(space(d.info.icc_profile.as_deref()), Some(b"GRAY".to_vec()));
    let stored =
        default_registry().decode_unmanaged(&Source::from_bytes("c.jxl", bytes), &CancelToken::never()).unwrap();
    assert_eq!(stored.image.to_rgba8(), coloured.to_rgba8());
}

/// The JPEG XL coding tool can be chosen for a lossy encode: both give a file that decodes to
/// the picture, and they are different files. A lossless encode is modular whatever is asked.
#[test]
fn jpeg_xl_coding_tool_can_be_chosen_for_lossy() {
    let enc = Encoders::default();
    let jxl = enc.for_format(FormatId::Jxl).unwrap();
    assert!(EncodeOptions::parse(jxl.options(), &["modular=squeeze".into()]).is_err());
    let img = photo(96, 64);
    let none = Metadata::default();
    let (auto, auto_bytes) = round_trip(FormatId::Jxl, &img, &["quality=80"], &none);
    let (dct, dct_bytes) = round_trip(FormatId::Jxl, &img, &["quality=80", "modular=vardct"], &none);
    let (modular, modular_bytes) = round_trip(FormatId::Jxl, &img, &["quality=80", "modular=modular"], &none);
    for (name, d) in [("auto", &auto), ("vardct", &dct), ("modular", &modular)] {
        assert!(psnr(&d.image, &img) > 30.0, "{name}: {:.1} dB", psnr(&d.image, &img));
    }
    assert_ne!(dct_bytes, modular_bytes, "the two tools write different streams");
    assert_eq!(auto_bytes, dct_bytes, "libjxl's own choice for a lossy photograph is the DCT");
    let (exact, _) = round_trip(FormatId::Jxl, &img, &["lossless=true", "modular=vardct"], &none);
    assert_eq!(exact.image.to_rgba8(), img.to_rgba8(), "lossless is not refused for it");
}

/// Whether the AV1 stream of an AVIF file is coded with more than 8 bits (`av1C`'s
/// `high_bitdepth` flag), for each `av1C` in the file (colour, then alpha).
fn avif_high_bit_depth(file: &[u8]) -> Vec<bool> {
    file.windows(4).enumerate().filter(|(_, w)| w == b"av1C").map(|(i, _)| file[i + 6] & 0x40 != 0).collect()
}

/// AVIF's own options: the bit depth is what is asked for (8 unless told otherwise), the alpha
/// channel's quality can differ from the colour's, and speed and both are checked.
#[test]
fn avif_bit_depth_and_alpha_quality_can_be_chosen() {
    let enc = Encoders::default();
    let avif = enc.for_format(FormatId::Avif).unwrap();
    for bad in ["depth=12", "alpha_quality=101", "speed=0", "speed=11"] {
        assert!(EncodeOptions::parse(avif.options(), &[bad.into()]).is_err(), "{bad}");
    }
    let none = Metadata::default();
    let img = photo(96, 64);
    let (eight, eight_bytes) = round_trip(FormatId::Avif, &img, &["speed=10"], &none);
    let (ten, ten_bytes) = round_trip(FormatId::Avif, &img, &["speed=10", "depth=10"], &none);
    assert_eq!(avif_high_bit_depth(&eight_bytes), [false]);
    assert_eq!(avif_high_bit_depth(&ten_bytes), [true]);
    for (name, d) in [("8-bit", &eight), ("10-bit", &ten)] {
        assert_eq!((d.image.width(), d.image.height()), (96, 64));
        assert!(psnr(&d.image, &img) > 30.0, "{name}: {:.1} dB", psnr(&d.image, &img));
    }

    // an alpha ramp: a coarser alpha plane makes a smaller file, and the colour stays as it was
    let translucent = gradient(96, 64, true);
    let (same, same_bytes) = round_trip(FormatId::Avif, &translucent, &["speed=10", "quality=80"], &none);
    let (coarse, coarse_bytes) =
        round_trip(FormatId::Avif, &translucent, &["speed=10", "quality=80", "alpha_quality=5"], &none);
    let (explicit, explicit_bytes) =
        round_trip(FormatId::Avif, &translucent, &["speed=10", "quality=80", "alpha_quality=80"], &none);
    assert_eq!(avif_high_bit_depth(&same_bytes), [false, false], "colour and alpha");
    assert!(coarse_bytes.len() < same_bytes.len(), "alpha 5: {} vs {}", coarse_bytes.len(), same_bytes.len());
    assert_eq!(explicit_bytes, same_bytes, "0 is the colour's quality");
    assert!(!same.image.is_opaque() && !coarse.image.is_opaque() && !explicit.image.is_opaque());
}

/// Progressive JPEG XL (what `cjxl --progressive` sets) is a different stream that decodes to
/// the same picture, lossy by either tool and lossless; so do a faster decoding tier and film
/// noise, which is added on decoding and so costs a few bytes and some fidelity.
#[test]
fn jpeg_xl_progressive_decoding_speed_and_film_noise() {
    let enc = Encoders::default();
    let jxl = enc.for_format(FormatId::Jxl).unwrap();
    for bad in ["decoding_speed=5", "photon_noise=-1", "progressive=maybe"] {
        assert!(EncodeOptions::parse(jxl.options(), &[bad.into()]).is_err(), "{bad}");
    }
    let img = photo(192, 128);
    let none = Metadata::default();
    let (plain, plain_bytes) = round_trip(FormatId::Jxl, &img, &["quality=85"], &none);
    for extra in [vec!["progressive=true"], vec!["progressive=true", "modular=modular"], vec!["decoding_speed=4"]] {
        let mut opts = vec!["quality=85"];
        opts.extend(&extra);
        let (d, bytes) = round_trip(FormatId::Jxl, &img, &opts, &none);
        assert_ne!(bytes, plain_bytes, "{extra:?} changes the stream");
        assert!(psnr(&d.image, &img) > 30.0, "{extra:?}: {:.1} dB", psnr(&d.image, &img));
    }
    let (exact, exact_bytes) = round_trip(FormatId::Jxl, &img, &["lossless=true"], &none);
    let (progressive, progressive_bytes) =
        round_trip(FormatId::Jxl, &img, &["lossless=true", "progressive=true"], &none);
    assert_ne!(exact_bytes, progressive_bytes);
    assert_eq!(exact.image.to_rgba8(), img.to_rgba8());
    assert_eq!(progressive.image.to_rgba8(), img.to_rgba8(), "progressive lossless is still exact");

    let (noisy, noisy_bytes) = round_trip(FormatId::Jxl, &img, &["quality=85", "photon_noise=3200"], &none);
    assert_ne!(noisy_bytes, plain_bytes);
    assert!(psnr(&noisy.image, &img) < psnr(&plain.image, &img), "grain is added to the picture");
    assert!(psnr(&noisy.image, &img) > 20.0, "and it is still the picture");
    // lossless stays exact: no grain is added to it
    let (grainless, grainless_bytes) = round_trip(FormatId::Jxl, &img, &["lossless=true", "photon_noise=3200"], &none);
    assert_eq!(grainless_bytes, exact_bytes);
    assert_eq!(grainless.image.to_rgba8(), img.to_rgba8());
}

/// The size of the colour planes an AVIF file declares: `av1C`'s two subsampling flags
/// (horizontal, vertical) and its profile, for the first `av1C` (the colour image).
fn avif_colour_layout(file: &[u8]) -> (bool, bool, u8) {
    let at = file.windows(4).position(|w| w == b"av1C").expect("av1C");
    (file[at + 6] & 0x08 != 0, file[at + 6] & 0x04 != 0, file[at + 5] >> 5)
}

/// AVIF colour at half resolution: the file says how it is sampled and in which AV1 profile,
/// decodes to the picture at its own size (odd sizes too), is smaller than full-resolution
/// colour, and keeps transparency, 10 bits and EXIF.
#[test]
fn avif_colour_can_be_subsampled() {
    let enc = Encoders::default();
    let avif = enc.for_format(FormatId::Avif).unwrap();
    assert!(EncodeOptions::parse(avif.options(), &["subsampling=411".into()]).is_err());
    let none = Metadata::default();
    let img = photo(97, 65);
    let (full, full_bytes) = round_trip(FormatId::Avif, &img, &["speed=10", "quality=80"], &none);
    assert_eq!(avif_colour_layout(&full_bytes), (false, false, 1));
    for (name, layout) in [("422", (true, false, 2)), ("420", (true, true, 0))] {
        let option = format!("subsampling={name}");
        let (d, bytes) = round_trip(FormatId::Avif, &img, &["speed=10", "quality=80", &option], &none);
        assert_eq!(avif_colour_layout(&bytes), layout, "{name}");
        assert_eq!((d.image.width(), d.image.height()), (97, 65), "{name}");
        assert!(psnr(&d.image, &img) > 28.0, "{name}: {:.1} dB", psnr(&d.image, &img));
        assert!(psnr(&d.image, &img) <= psnr(&full.image, &img) + 0.5, "{name} is not sharper than full colour");
    }

    // fine colour detail is what the colour planes cost: with fewer samples the file is smaller
    let mut seed = 12345u32;
    let mut busy = Vec::new();
    for _ in 0..128 * 96 {
        for _ in 0..3 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            busy.push((seed >> 24) as u8);
        }
        busy.push(255);
    }
    let busy = ImageBuf::new(128, 96, PixelFormat::Rgba8, busy).unwrap();
    let size = |sampling: &str| {
        let option = format!("subsampling={sampling}");
        round_trip(FormatId::Avif, &busy, &["speed=10", "quality=60", &option], &none).1.len()
    };
    let sizes = [size("444"), size("422"), size("420")];
    assert!(sizes[0] > sizes[1] && sizes[1] > sizes[2], "4:4:4, 4:2:2, 4:2:0: {sizes:?}");

    // flat colours come back as they were: the planes are where the decoder expects them
    let mut flat = Vec::new();
    for _ in 0..64 * 48 {
        flat.extend_from_slice(&[200, 60, 40, 255]);
    }
    let flat = ImageBuf::new(64, 48, PixelFormat::Rgba8, flat).unwrap();
    let (d, _) = round_trip(FormatId::Avif, &flat, &["speed=10", "quality=90", "subsampling=420"], &none);
    let px = d.image.to_rgba8();
    let centre = &px[(24 * 64 + 32) * 4..][..4];
    assert!(
        centre.iter().zip([200u8, 60, 40, 255]).all(|(a, b)| a.abs_diff(b) <= 4),
        "a flat red came back as {centre:?}"
    );

    // transparency, 10 bits and EXIF with 4:2:0
    let translucent = gradient(96, 64, true);
    let exif = exif_with_orientation(1);
    let meta = Metadata { icc: None, exif: Some(exif.clone()) };
    let opts = ["speed=10", "quality=80", "subsampling=420", "depth=10", "alpha_quality=40"];
    let (d, bytes) = round_trip(FormatId::Avif, &translucent, &opts, &meta);
    assert_eq!(avif_high_bit_depth(&bytes), [true, true], "colour and alpha");
    assert!(!d.image.is_opaque());
    let (a, b) = (d.image.to_rgba8(), translucent.to_rgba8());
    let alpha_error = a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0).map(|(p, q)| p[3].abs_diff(q[3])).max();
    assert!(alpha_error.unwrap() < 40, "alpha is off by up to {alpha_error:?}");
    assert!(bytes.windows(exif.len()).any(|w| w == exif), "the EXIF block is in the file");
}

/// Encodes `img` as JPEG XL inside `pool` (or the current/global rayon pool when `None`).
fn encode_jxl_in(img: &ImageBuf, opts: &[&str], pool: Option<&rayon::ThreadPool>) -> Vec<u8> {
    let encoders = Encoders::default();
    let enc = encoders.for_format(FormatId::Jxl).unwrap();
    let parsed = EncodeOptions::parse(enc.options(), &opts.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
    let prepared = prepare(img, enc.info(), [255, 255, 255]);
    let run = || enc.encode(&prepared, &parsed, &Metadata::default()).unwrap();
    match pool {
        Some(pool) => pool.install(run),
        None => run(),
    }
}

/// Losslessly recompresses `jpeg` as JPEG XL inside `pool`.
fn recompress_jxl_in(jpeg: &[u8], pool: Option<&rayon::ThreadPool>) -> Result<Vec<u8>, String> {
    let encoders = Encoders::default();
    let enc = encoders.for_format(FormatId::Jxl).unwrap();
    let opts = EncodeOptions::parse(enc.options(), &[]).unwrap();
    let run = || enc.recompress_jpeg(jpeg, &opts).expect("JPEG XL can recompress JPEGs").map_err(|e| e.to_string());
    match pool {
        Some(pool) => pool.install(run),
        None => run(),
    }
}

/// A photo-like JPEG for the recompression tests.
fn test_jpeg(w: u32, h: u32) -> Vec<u8> {
    use image::ImageEncoder;
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    let mut seed = 0x1234_5678u32;
    for y in 0..h {
        for x in 0..w {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let n = (seed % 21) as i32 - 10;
            let wave = (((x as f32 * 0.19).sin() + (y as f32 * 0.13).cos()) * 36.0) as i32;
            let c = |base: i32| (base + wave + n).clamp(0, 255) as u8;
            rgb.extend_from_slice(&[c((x * 210 / w) as i32), c((y * 180 / h) as i32 + 25), c(120)]);
        }
    }
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
        .write_image(&rgb, w, h, image::ExtendedColorType::Rgb8)
        .unwrap();
    jpeg
}

/// A 16-bit photo-like ramp whose low bits matter.
fn deep_photo(w: u32, h: u32) -> ImageBuf {
    ImageBuf::with_samples(w, h, PixelFormat::Rgba16, |px: &mut [u16]| {
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                px[i] = (x * 1000 + 7) as u16;
                px[i + 1] = (y * 1000 + 3) as u16;
                px[i + 2] = 30000 + ((x + y) % 100) as u16 * 13;
                px[i + 3] = if (x + y) % 7 == 0 { 40000 } else { 65535 };
            }
        }
    })
    .unwrap()
}

/// The parallel runner must not change a single byte of the output, in every mode and from
/// different kinds of calling threads (rayon worker, ordinary thread).
#[test]
fn jpeg_xl_encoding_is_byte_identical_across_thread_counts() {
    use rayon::ThreadPoolBuilder;
    let counts = [1usize, 2, 8];
    let pools: Vec<_> = counts.iter().map(|&n| ThreadPoolBuilder::new().num_threads(n).build().unwrap()).collect();
    let photo = photo(640, 640);
    let alpha = gradient(640, 640, true);
    let deep = deep_photo(384, 384);
    let tiny = ImageBuf::new(1, 1, PixelFormat::Rgba8, vec![10, 20, 30, 255]).unwrap();
    let cases: Vec<(&str, &ImageBuf, Vec<&str>)> = vec![
        ("lossy", &photo, vec!["quality=90"]),
        ("lossless", &photo, vec!["lossless=true"]),
        ("alpha lossy", &alpha, vec!["quality=75"]),
        ("alpha lossless", &alpha, vec!["lossless=true"]),
        ("16-bit lossy", &deep, vec!["quality=90"]),
        ("16-bit lossless", &deep, vec!["lossless=true"]),
        ("progressive lossy", &photo, vec!["quality=85", "progressive=true"]),
        ("progressive lossless", &photo, vec!["lossless=true", "progressive=true"]),
        ("one pixel", &tiny, vec!["lossless=true"]),
    ];
    for (name, img, opts) in cases {
        let want = encode_jxl_in(img, &opts, Some(&pools[0]));
        for (n, pool) in counts.iter().zip(&pools).skip(1) {
            let got = encode_jxl_in(img, &opts, Some(pool));
            assert_eq!(got, want, "{name}: {n} threads differs from the single-threaded output");
        }
    }

    // lossless JPEG recompression, including a damaged/truncated JPEG
    let jpeg = test_jpeg(512, 384);
    let want = recompress_jxl_in(&jpeg, Some(&pools[0])).unwrap();
    for (n, pool) in counts.iter().zip(&pools).skip(1) {
        let got = recompress_jxl_in(&jpeg, Some(pool)).unwrap();
        assert_eq!(got, want, "lossless JPEG recompression: {n} threads differs from single-threaded");
    }
    let truncated = &jpeg[..jpeg.len() / 2];
    let want = recompress_jxl_in(truncated, Some(&pools[0]));
    for (n, pool) in counts.iter().zip(&pools).skip(1) {
        let got = recompress_jxl_in(truncated, Some(pool));
        assert_eq!(got, want, "truncated JPEG recompression: {n} threads differs from single-threaded");
    }
}

/// Several encodes at once from different ordinary threads (the batch case) share the global
/// rayon pool; each must still produce the single-threaded bytes.
#[test]
fn jpeg_xl_concurrent_encodes_match_the_single_threaded_output() {
    use rayon::ThreadPoolBuilder;
    use std::sync::Barrier;

    let one = ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    let photo = photo(512, 384);
    let alpha = gradient(512, 384, true);
    let deep = deep_photo(320, 256);
    let jpeg = test_jpeg(384, 288);
    let cases: Vec<(&ImageBuf, Vec<&str>)> = vec![
        (&photo, vec!["quality=90"]),
        (&alpha, vec!["lossless=true"]),
        (&deep, vec!["quality=80"]),
        (&photo, vec!["lossless=true", "progressive=true"]),
    ];
    let want: Vec<Vec<u8>> = cases.iter().map(|(img, opts)| encode_jxl_in(img, opts, Some(&one))).collect();
    let want_jpeg = recompress_jxl_in(&jpeg, Some(&one)).unwrap();
    let barrier = Barrier::new(cases.len() + 1);
    std::thread::scope(|scope| {
        let handles: Vec<_> = cases
            .iter()
            .zip(&want)
            .map(|((img, opts), expected)| {
                let barrier = &barrier;
                let expected = expected.as_slice();
                scope.spawn(move || {
                    barrier.wait();
                    let got = encode_jxl_in(img, opts, None);
                    assert_eq!(got.as_slice(), expected, "concurrent encode differs: {:?}", opts);
                })
            })
            .collect();
        {
            let barrier = &barrier;
            let expected = want_jpeg.as_slice();
            scope.spawn(move || {
                barrier.wait();
                let got = recompress_jxl_in(&jpeg, None).unwrap();
                assert_eq!(got.as_slice(), expected, "concurrent recompression differs");
            });
        }
        for handle in handles {
            handle.join().unwrap();
        }
    });
}

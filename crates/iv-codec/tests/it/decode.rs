//! End-to-end decoding through the default registry, on images encoded at test time.

use std::io::Cursor;
use std::sync::Arc;

use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use iv_codec::{Decoded, Decoder, DecoderInfo, ImageRsDecoder, Registry, default_registry};
use iv_core::{CancelToken, Error, FormatId, ImageBuf, ImageInfo, Orientation, PixelFormat, Result, Source};

/// A small image with a distinct value in every pixel and channel, so any channel swap,
/// flip or stride bug shows up.
fn pattern(w: u32, h: u32, alpha: bool) -> RgbaImage {
    RgbaImage::from_fn(w, h, |x, y| {
        let a = if alpha { ((x * 7 + y * 13) % 256) as u8 } else { 255 };
        Rgba([(x * 255 / (w - 1)) as u8, (y * 255 / (h - 1)) as u8, ((x + y) % 256) as u8, a])
    })
}

fn encode(img: &DynamicImage, format: ImageFormat) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, format).unwrap();
    out.into_inner()
}

fn decode(name: &str, bytes: Vec<u8>) -> Decoded {
    default_registry().decode(&Source::from_bytes(name, bytes), &CancelToken::never()).unwrap()
}

fn assert_exact(decoded: &Decoded, expected: &RgbaImage) {
    assert_eq!(decoded.image.format(), PixelFormat::Rgba8);
    assert_eq!((decoded.image.width(), decoded.image.height()), expected.dimensions());
    assert_eq!(decoded.image.data(), expected.as_raw().as_slice());
}

#[test]
fn lossless_formats_round_trip_exactly() {
    let rgba = pattern(37, 23, true);
    let rgb = pattern(37, 23, false);
    let cases: &[(&str, ImageFormat, &RgbaImage)] = &[
        ("a.png", ImageFormat::Png, &rgba),
        ("a.webp", ImageFormat::WebP, &rgba),
        ("a.qoi", ImageFormat::Qoi, &rgba),
        ("a.tiff", ImageFormat::Tiff, &rgba),
        ("a.tga", ImageFormat::Tga, &rgba),
        ("a.bmp", ImageFormat::Bmp, &rgba),
        ("a.ico", ImageFormat::Ico, &rgba),
        ("a.ppm", ImageFormat::Pnm, &rgb),
    ];
    for (name, format, expected) in cases {
        let img = if *format == ImageFormat::Pnm {
            DynamicImage::ImageRgb8(DynamicImage::ImageRgba8((*expected).clone()).to_rgb8())
        } else {
            DynamicImage::ImageRgba8((*expected).clone())
        };
        let d = decode(name, encode(&img, *format));
        assert_exact(&d, expected);
        assert_eq!(d.info.width, 37, "{name}");
        assert_eq!(d.info.frame_count, Some(1), "{name}");
    }
}

#[test]
fn jpeg_uses_zune_and_is_close_to_source() {
    let src = pattern(64, 48, false);
    let bytes = encode(&DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(src.clone()).to_rgb8()), ImageFormat::Jpeg);
    let d = decode("photo.jpg", bytes);

    assert_eq!(d.info.codec, "zune-jpeg");
    assert_eq!(d.info.format, FormatId::Jpeg);
    assert_eq!((d.image.width(), d.image.height()), (64, 48));
    assert!(!d.info.has_alpha);

    // lossy: compare mean absolute error on colour channels; alpha must be opaque
    let mut err = 0u64;
    for (got, want) in d.image.data().as_chunks::<4>().0.iter().zip(src.as_raw().as_chunks::<4>().0) {
        assert_eq!(got[3], 255);
        err += (0..3).map(|c| (got[c] as i32 - want[c] as i32).unsigned_abs() as u64).sum::<u64>();
    }
    let mae = err as f64 / (64.0 * 48.0 * 3.0);
    assert!(mae < 6.0, "mean abs error {mae}");
}

#[test]
fn sixteen_bit_png_keeps_precision() {
    let img = image::ImageBuffer::<Rgba<u16>, _>::from_fn(5, 3, |x, y| {
        Rgba([x as u16 * 1000 + 1, y as u16 * 3000 + 7, 65535, 40000])
    });
    let d = decode("deep.png", encode(&DynamicImage::ImageRgba16(img.clone()), ImageFormat::Png));
    assert_eq!(d.image.format(), PixelFormat::Rgba16);
    assert_eq!(d.info.bits_per_channel, 16);
    let got: &[u16] = bytemuck::cast_slice(d.image.data());
    assert_eq!(got, img.as_raw().as_slice());
}

/// Every stored colour layout comes out as the same RGBA the `image` crate's own conversion gives.
#[test]
fn every_colour_type_widens_to_rgba() {
    let base = DynamicImage::ImageRgba16(image::ImageBuffer::from_fn(7, 5, |x, y| {
        Rgba([x as u16 * 9000 + 11, y as u16 * 13000 + 5, (x * y) as u16 * 2000, 20000 + x as u16 * 6000])
    }));
    let cases = [
        base.to_luma8().into(),
        base.to_luma_alpha8().into(),
        base.to_rgb8().into(),
        base.to_rgba8().into(),
        base.to_luma16().into(),
        base.to_luma_alpha16().into(),
        base.to_rgb16().into(),
        DynamicImage::ImageRgba16(base.to_rgba16()),
    ];
    for img in cases {
        let color = img.color();
        let d = decode("c.png", encode(&img, ImageFormat::Png));
        if color.bytes_per_pixel() / color.channel_count() == 1 {
            assert_eq!(d.image.format(), PixelFormat::Rgba8, "{color:?}");
            assert_eq!(d.image.data(), img.to_rgba8().as_raw().as_slice(), "{color:?}");
        } else {
            assert_eq!(d.image.format(), PixelFormat::Rgba16, "{color:?}");
            let got: &[u16] = bytemuck::cast_slice(d.image.data());
            assert_eq!(got, img.to_rgba16().as_raw().as_slice(), "{color:?}");
        }
    }
    for img in [DynamicImage::ImageRgb32F(base.to_rgb32f()), DynamicImage::ImageRgba32F(base.to_rgba32f())] {
        let d = decode("f.exr", encode(&img, ImageFormat::OpenExr));
        assert_eq!(d.image.format(), PixelFormat::RgbaF32);
        let got: &[f32] = bytemuck::cast_slice(d.image.data());
        assert_eq!(got, img.to_rgba32f().as_raw().as_slice(), "{:?}", img.color());
    }
}

#[test]
fn content_wins_over_wrong_extension() {
    let png = encode(&DynamicImage::ImageRgba8(pattern(8, 8, true)), ImageFormat::Png);
    let src = Source::from_bytes("actually-png.jpg", png);
    let reg = default_registry();

    let id = reg.identify(&src).unwrap();
    assert_eq!(id.format, FormatId::Png);
    assert_eq!(id.extension_format, Some(FormatId::Jpeg));
    assert!(id.extension_mismatch());

    let d = reg.decode(&src, &CancelToken::never()).unwrap();
    assert_eq!(d.info.format, FormatId::Png);
}

#[test]
fn tga_is_identified_by_extension() {
    let tga = encode(&DynamicImage::ImageRgba8(pattern(9, 4, true)), ImageFormat::Tga);
    let reg = default_registry();
    let id = reg.identify(&Source::from_bytes("x.tga", tga.clone())).unwrap();
    assert_eq!(id.format, FormatId::Tga);
    assert!(!id.by_content);
    assert!(matches!(reg.identify(&Source::from_bytes("x.bin", tga)), Err(Error::UnsupportedFormat)));
}

#[test]
fn probe_reads_dimensions_without_full_decode() {
    let png = encode(&DynamicImage::ImageRgba8(pattern(300, 200, true)), ImageFormat::Png);
    let info = default_registry().probe(&Source::from_bytes("big.png", png)).unwrap();
    assert_eq!((info.width, info.height), (300, 200));
    assert!(info.has_alpha);
    assert_eq!(info.orientation, Orientation::Normal);
}

#[test]
fn corrupt_data_is_an_error_not_a_panic() {
    let mut png = encode(&DynamicImage::ImageRgba8(pattern(50, 50, true)), ImageFormat::Png);
    png.truncate(png.len() / 2);
    let reg = default_registry();
    assert!(reg.decode(&Source::from_bytes("cut.png", png), &CancelToken::never()).is_err());

    let mut jpg = encode(&DynamicImage::ImageRgb8(image::RgbImage::new(50, 50)), ImageFormat::Jpeg);
    jpg.truncate(20);
    assert!(reg.decode(&Source::from_bytes("cut.jpg", jpg), &CancelToken::never()).is_err());

    assert!(
        reg.decode(&Source::from_bytes("garbage.png", vec![0x89, b'P', b'N', b'G']), &CancelToken::never()).is_err()
    );
}

#[test]
fn cancelled_token_stops_decode() {
    let png = encode(&DynamicImage::ImageRgba8(pattern(16, 16, true)), ImageFormat::Png);
    let cancel = CancelToken::new();
    cancel.cancel();
    let r = default_registry().decode(&Source::from_bytes("a.png", png), &cancel);
    assert!(matches!(r, Err(Error::Cancelled)));
}

#[test]
fn formats_without_a_decoder_report_no_decoder() {
    // a minimal AVIF ftyp box: identified, but nothing is registered for AVIF yet
    let mut avif = 24u32.to_be_bytes().to_vec();
    avif.extend_from_slice(b"ftypavif\0\0\0\0mif1miaf");
    let r = default_registry().decode(&Source::from_bytes("a.avif", avif), &CancelToken::never());
    match r {
        Err(Error::NoDecoder { format, .. }) => assert_eq!(format, FormatId::Avif),
        other => panic!("expected NoDecoder, got {other:?}"),
    }
}

/// Always fails; registered above the real decoder to check that the chain falls through.
struct Broken(DecoderInfo);

impl Decoder for Broken {
    fn info(&self) -> &DecoderInfo {
        &self.0
    }
    fn probe(&self, _: &Source, _: FormatId) -> Result<ImageInfo> {
        Err(Error::decode("broken", "always fails"))
    }
    fn decode(&self, _: &Source, _: FormatId, _: &CancelToken) -> Result<Decoded> {
        Err(Error::decode("broken", "always fails"))
    }
}

#[test]
fn failing_decoder_falls_through_to_next_priority() {
    let mut reg = default_registry();
    reg.register(Arc::new(Broken(DecoderInfo {
        id: "broken",
        name: "broken",
        formats: &[FormatId::Png],
        priority: 1000,
    })));
    assert_eq!(reg.decoders_for(FormatId::Png).next().unwrap().info().id, "broken");

    let png = encode(&DynamicImage::ImageRgba8(pattern(4, 4, true)), ImageFormat::Png);
    let d = reg.decode(&Source::from_bytes("a.png", png), &CancelToken::never()).unwrap();
    assert_eq!(d.info.codec, "image-rs");

    // only the broken decoder for the format: its error is reported
    let mut only_broken = Registry::new();
    only_broken.register(Arc::new(Broken(DecoderInfo {
        id: "broken",
        name: "broken",
        formats: &[FormatId::Png],
        priority: 0,
    })));
    let png = encode(&DynamicImage::ImageRgba8(pattern(4, 4, true)), ImageFormat::Png);
    match only_broken.decode(&Source::from_bytes("a.png", png), &CancelToken::never()) {
        Err(Error::NoDecoder { reason, .. }) => assert!(reason.contains("always fails"), "{reason}"),
        other => panic!("expected NoDecoder, got {other:?}"),
    }
}

/// Panics in every entry point, like a third-party decoder hitting a malformed file.
struct Panicking(DecoderInfo);

impl Decoder for Panicking {
    fn info(&self) -> &DecoderInfo {
        &self.0
    }
    fn probe(&self, _: &Source, _: FormatId) -> Result<ImageInfo> {
        panic!("index out of bounds in probe")
    }
    fn preview(&self, _: &Source, _: FormatId, _: u32, _: &CancelToken) -> Result<Option<ImageBuf>> {
        panic!("index out of bounds in preview")
    }
    fn decode(&self, _: &Source, _: FormatId, _: &CancelToken) -> Result<Decoded> {
        panic!("index out of bounds in decode")
    }
}

#[test]
fn panicking_decoder_is_an_error_and_falls_through() {
    let info = |priority| DecoderInfo { id: "panics", name: "panics", formats: &[FormatId::Png], priority };
    let png = encode(&DynamicImage::ImageRgba8(pattern(4, 4, true)), ImageFormat::Png);
    let src = Source::from_bytes("a.png", png);

    let mut reg = default_registry();
    reg.register(Arc::new(Panicking(info(1000))));
    let d = reg.decode(&src, &CancelToken::never()).unwrap();
    assert_eq!(d.info.codec, "image-rs", "the next decoder took over");
    assert_eq!(reg.probe(&src).unwrap().codec, "image-rs");
    assert!(reg.preview(&src, 64, &CancelToken::never()).is_ok(), "a crashing preview is no preview");

    let mut only = Registry::new();
    only.register(Arc::new(Panicking(info(0))));
    match only.decode(&src, &CancelToken::never()) {
        Err(Error::NoDecoder { reason, .. }) => {
            assert!(reason.contains("panics crashed: index out of bounds in decode"), "{reason}")
        }
        other => panic!("expected NoDecoder, got {other:?}"),
    }
}

/// Needs a system codec that is not installed, like WIC without the HEIF extension.
struct NoCodec(DecoderInfo);

impl Decoder for NoCodec {
    fn info(&self) -> &DecoderInfo {
        &self.0
    }
    fn probe(&self, _: &Source, format: FormatId) -> Result<ImageInfo> {
        Err(Error::CodecMissing { format })
    }
    fn decode(&self, _: &Source, format: FormatId, _: &CancelToken) -> Result<Decoded> {
        Err(Error::CodecMissing { format })
    }
}

#[test]
fn missing_system_codec_is_reported_over_other_failures() {
    let info = |id, priority| DecoderInfo { id, name: id, formats: &[FormatId::Png], priority };
    let png = encode(&DynamicImage::ImageRgba8(pattern(4, 4, true)), ImageFormat::Png);
    let src = Source::from_bytes("a.png", png);

    // every decoder failed, one of them for want of a codec: that is the reason given
    let mut reg = Registry::new();
    reg.register(Arc::new(Broken(info("broken", 10))));
    reg.register(Arc::new(NoCodec(info("no-codec", 5))));
    match reg.decode(&src, &CancelToken::never()) {
        Err(Error::CodecMissing { format }) => assert_eq!(format, FormatId::Png),
        other => panic!("expected CodecMissing, got {other:?}"),
    }

    // a decoder that works still wins
    let mut reg = default_registry();
    reg.register(Arc::new(NoCodec(info("no-codec", 1000))));
    assert_eq!(reg.decode(&src, &CancelToken::never()).unwrap().info.codec, "image-rs");
}

#[test]
fn file_sources_decode_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("disk.png");
    let expected = pattern(20, 10, true);
    std::fs::write(&path, encode(&DynamicImage::ImageRgba8(expected.clone()), ImageFormat::Png)).unwrap();
    let d = default_registry().decode(&Source::from_path(&path), &CancelToken::never()).unwrap();
    assert_exact(&d, &expected);
}

/// Inserts an APP1 EXIF segment (IFD0 orientation + IFD1 JPEG thumbnail) after the SOI marker.
fn with_exif(jpeg: &[u8], orientation: u16, thumbnail: &[u8]) -> Vec<u8> {
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II\x2A\x00");
    tiff.extend_from_slice(&8u32.to_le_bytes());
    // IFD0 @8: one entry, then the offset of IFD1 (@26)
    tiff.extend_from_slice(&1u16.to_le_bytes());
    tiff.extend_from_slice(&0x0112u16.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&orientation.to_le_bytes());
    tiff.extend_from_slice(&[0, 0]);
    tiff.extend_from_slice(&26u32.to_le_bytes());
    // IFD1 @26: thumbnail offset and length; thumbnail data follows @56
    let thumb_offset = 56u32;
    tiff.extend_from_slice(&2u16.to_le_bytes());
    for (tag, value) in [(0x0201u16, thumb_offset), (0x0202u16, thumbnail.len() as u32)] {
        tiff.extend_from_slice(&tag.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&value.to_le_bytes());
    }
    tiff.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(tiff.len(), thumb_offset as usize);
    tiff.extend_from_slice(thumbnail);

    let mut out = jpeg[..2].to_vec();
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
    out.extend_from_slice(b"Exif\0\0");
    out.extend_from_slice(&tiff);
    out.extend_from_slice(&jpeg[2..]);
    out
}

fn jpeg_of(w: u32, h: u32) -> Vec<u8> {
    let rgb = DynamicImage::ImageRgba8(pattern(w, h, false)).to_rgb8();
    encode(&DynamicImage::ImageRgb8(rgb), ImageFormat::Jpeg)
}

#[test]
fn jpeg_exif_orientation_and_thumbnail_preview() {
    let full = with_exif(&jpeg_of(120, 80), 6, &jpeg_of(24, 16));
    let src = Source::from_bytes("rotated.jpg", full);
    let reg = default_registry();

    let info = reg.probe(&src).unwrap();
    assert_eq!(info.orientation, Orientation::Rotate90);
    assert_eq!((info.width, info.height), (120, 80), "stored size");
    assert_eq!(info.display_size(), (80, 120));

    let preview = reg.preview(&src, 512, &CancelToken::never()).unwrap().expect("embedded thumbnail");
    assert_eq!((preview.width(), preview.height()), (24, 16));

    let d = reg.decode(&src, &CancelToken::never()).unwrap();
    assert_eq!((d.image.width(), d.image.height()), (120, 80), "pixels stay in stored layout");
    assert_eq!(d.info.orientation, Orientation::Rotate90);
}

#[test]
fn jpeg_without_thumbnail_has_no_preview() {
    let src = Source::from_bytes("plain.jpg", jpeg_of(40, 30));
    assert!(default_registry().preview(&src, 512, &CancelToken::never()).unwrap().is_none());
}

#[test]
fn image_buf_shares_pixels_on_clone() {
    let d = decode("a.png", encode(&DynamicImage::ImageRgba8(pattern(4, 4, true)), ImageFormat::Png));
    let copy: ImageBuf = d.image.clone();
    assert_eq!(copy.data().as_ptr(), d.image.data().as_ptr());
}

#[test]
fn gif_decodes_exactly_when_the_palette_fits() {
    // four colours fit a GIF palette, so the round trip is exact
    let colours = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [255, 255, 255, 255]];
    let expected = RgbaImage::from_fn(12, 7, |x, y| Rgba(colours[((x / 3 + y) % 4) as usize]));
    let bytes = encode(&DynamicImage::ImageRgba8(expected.clone()), ImageFormat::Gif);
    let probed = default_registry().probe(&Source::from_bytes("a.gif", bytes.clone())).unwrap();
    assert_eq!(probed.frame_count, Some(1), "a header probe counts GIF frames without decoding");
    let d = decode("a.gif", bytes);
    assert_exact(&d, &expected);
    assert_eq!(d.info.format, FormatId::Gif);
    assert_eq!(d.info.frame_count, Some(1), "decoding scans every frame, so the count is known");
    assert!(d.animation.is_none());
}

/// Lossless JPEG XL written by libjxl (the JXL encoder), decoded by jxl-oxide.
fn jxl_of(img: &RgbaImage) -> Vec<u8> {
    use iv_codec::encode::{EncodeOptions, Encoders, Metadata};
    let encoders = Encoders::default();
    let jxl = encoders.for_format(FormatId::Jxl).unwrap();
    let opts = EncodeOptions::parse(jxl.options(), &["lossless=true".into()]).unwrap();
    jxl.encode(&DynamicImage::ImageRgba8(img.clone()), &opts, &Metadata::default()).expect("jxl encode")
}

#[test]
fn jpeg_xl_lossless_round_trips_exactly() {
    let expected = pattern(37, 23, true);
    let bytes = jxl_of(&expected);
    let reg = default_registry();
    let src = Source::from_bytes("a.jxl", bytes);
    assert_eq!(reg.identify(&src).unwrap().format, FormatId::Jxl);
    let d = reg.decode(&src, &CancelToken::never()).unwrap();
    assert_eq!(d.info.codec, "jxl-oxide");
    assert_eq!(d.info.frame_count, Some(1), "the header says it is not animated");
    assert_eq!(reg.probe(&src).unwrap().frame_count, Some(1));
    assert!(d.info.has_alpha);
    assert_exact(&d, &expected);
}

/// `testdata/jxl/float-hdr.jxl`: a 4×2 lossless JPEG XL with 32-bit float samples in linear
/// sRGB, made with libjxl's own API (`JxlEncoderAddImageFrame`, `JXL_TYPE_FLOAT`), with values
/// up to 12.0: what an HDR or float JPEG XL decodes to.
#[test]
fn a_float_jpeg_xl_decodes_as_float() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/jxl/float-hdr.jxl");
    let reg = default_registry();
    let src = Source::from_path(path);
    let probed = reg.probe(&src).unwrap();
    assert_eq!((probed.width, probed.height, probed.bits_per_channel), (4, 2, 32));
    let d = reg.decode_unmanaged(&src, &CancelToken::never()).unwrap();
    assert_eq!(d.info.bits_per_channel, 32);
    assert_eq!(d.image.format(), iv_core::PixelFormat::RgbaF32);
    let px: &[f32] = bytemuck::cast_slice(d.image.data());
    // the second pixel was (1.0, 2.5, 4.0) in linear light: above 1.0 survives decoding
    assert!(px[4..7].iter().any(|v| *v > 1.0), "{:?}", &px[4..8]);
}

// --- Bit-exact fast BMP decode tests ---

fn bmp_direct_rgba(bytes: &[u8]) -> std::result::Result<Vec<u8>, image::ImageError> {
    use image::ImageDecoder as _;
    let dec = image::codecs::bmp::BmpDecoder::new(Cursor::new(bytes))?;
    let color = dec.color_type();
    let mut buf = vec![0u8; dec.total_bytes() as usize];
    dec.read_image(&mut buf)?;
    match color {
        image::ColorType::Rgb8 => {
            let mut out = Vec::with_capacity(buf.len() / 3 * 4);
            for p in buf.as_chunks::<3>().0 {
                out.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
            Ok(out)
        }
        image::ColorType::Rgba8 => Ok(buf),
        _ => panic!("unexpected BMP colour type {color:?}"),
    }
}

fn bmp_decode_ours(bytes: &[u8]) -> Result<Vec<u8>> {
    let d = ImageRsDecoder::default().decode(
        &Source::from_bytes("a.bmp", bytes.to_vec()),
        FormatId::Bmp,
        &CancelToken::never(),
    )?;
    Ok(d.image.data().to_vec())
}

fn assert_bmp_exact(bytes: &[u8], what: &str) {
    let expected = bmp_direct_rgba(bytes).unwrap_or_else(|e| panic!("{what}: image failed: {e}"));
    let got = bmp_decode_ours(bytes).unwrap_or_else(|e| panic!("{what}: ours failed: {e}"));
    assert_eq!(got, expected, "{what}: pixels differ from image-rs");
}

/// Builds an uncompressed 24/32-bit BMP with a per-pixel pattern and non-zero row padding.
/// `alpha` selects the BGRA alpha mask for BITFIELDS (ignored by `image` for Info/V2 headers).
fn bmp_full(w: u32, h: u32, bpp: u16, top_down: bool, header_size: u32, compression: u32, alpha: bool) -> Vec<u8> {
    let mask_extra = if compression == 3 && header_size == 40 { 12 } else { 0 };
    let data_offset = 14 + header_size as usize + mask_extra;
    let row_data = w as usize * bpp as usize / 8;
    let row_stride = (row_data + 3) & !3;
    let pixel_bytes = row_stride * h as usize;
    let mut out = vec![0u8; data_offset + pixel_bytes];
    out[0..2].copy_from_slice(b"BM");
    let file_len = out.len() as u32;
    out[2..6].copy_from_slice(&file_len.to_le_bytes());
    out[10..14].copy_from_slice(&(data_offset as u32).to_le_bytes());
    out[14..18].copy_from_slice(&header_size.to_le_bytes());
    out[18..22].copy_from_slice(&(w as i32).to_le_bytes());
    let hf = if top_down { -(h as i32) } else { h as i32 };
    out[22..26].copy_from_slice(&hf.to_le_bytes());
    out[26..28].copy_from_slice(&1u16.to_le_bytes());
    out[28..30].copy_from_slice(&bpp.to_le_bytes());
    out[30..34].copy_from_slice(&compression.to_le_bytes());
    out[34..38].copy_from_slice(&(pixel_bytes as u32).to_le_bytes());
    if compression == 3 {
        let a_mask = if alpha { 0xFF00_0000u32 } else { 0 };
        out[54..58].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        out[58..62].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        out[62..66].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        if header_size >= 56 {
            out[66..70].copy_from_slice(&a_mask.to_le_bytes());
        }
    }
    for y in 0..h as usize {
        let row = data_offset + y * row_stride;
        for x in 0..w as usize {
            let p = row + x * (bpp as usize / 8);
            out[p] = (x * 37 + y * 11 + 1) as u8;
            out[p + 1] = (x * 7 + y * 53 + 2) as u8;
            out[p + 2] = (x * 13 + y * 29 + 3) as u8;
            if bpp == 32 {
                out[p + 3] = (x * 5 + y * 17 + 4) as u8;
            }
        }
        for b in &mut out[row + row_data..row + row_stride] {
            *b = 0xA5;
        }
    }
    out
}

fn bmp_paletted(w: u32, h: u32, top_down: bool, rle8: bool) -> Vec<u8> {
    let header_size = 40u32;
    let palette_off = 54usize;
    let data_offset = palette_off + 256 * 4;
    let mut out = vec![0u8; data_offset + 4096];
    out[0..2].copy_from_slice(b"BM");
    out[10..14].copy_from_slice(&(data_offset as u32).to_le_bytes());
    out[14..18].copy_from_slice(&header_size.to_le_bytes());
    out[18..22].copy_from_slice(&(w as i32).to_le_bytes());
    let hf = if top_down { -(h as i32) } else { h as i32 };
    out[22..26].copy_from_slice(&hf.to_le_bytes());
    out[26..28].copy_from_slice(&1u16.to_le_bytes());
    out[28..30].copy_from_slice(&8u16.to_le_bytes());
    out[30..34].copy_from_slice(&(if rle8 { 1u32 } else { 0u32 }).to_le_bytes());
    for i in 0..256usize {
        let p = palette_off + i * 4;
        out[p] = i as u8;
        out[p + 1] = i.wrapping_mul(3) as u8;
        out[p + 2] = i.wrapping_mul(7) as u8;
        out[p + 3] = 0;
    }
    let mut pos = data_offset;
    if rle8 {
        let vals = [0u8, 1, 2, 3, 7, 9, 11];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let v = vals[(x + y * 3) % vals.len()];
                out[pos] = 1;
                out[pos + 1] = v;
                pos += 2;
            }
            out[pos] = 0;
            out[pos + 1] = 0;
            pos += 2;
        }
        out[pos] = 0;
        out[pos + 1] = 1;
        pos += 2;
    } else {
        let stride = (w as usize + 3) & !3;
        for y in 0..h as usize {
            for x in 0..stride {
                let v = if x < w as usize { ((x * 31 + y * 17 + 5) % 256) as u8 } else { 0xB3 };
                out[pos] = v;
                pos += 1;
            }
        }
    }
    out.truncate(pos);
    let file_len = out.len() as u32;
    out[2..6].copy_from_slice(&file_len.to_le_bytes());
    out
}

fn bmp_16bit(w: u32, h: u32, top_down: bool) -> Vec<u8> {
    let data_offset = 54usize;
    let stride = (w as usize * 2 + 3) & !3;
    let mut out = vec![0u8; data_offset + stride * h as usize];
    out[0..2].copy_from_slice(b"BM");
    let file_len = out.len() as u32;
    out[2..6].copy_from_slice(&file_len.to_le_bytes());
    out[10..14].copy_from_slice(&(data_offset as u32).to_le_bytes());
    out[14..18].copy_from_slice(&40u32.to_le_bytes());
    out[18..22].copy_from_slice(&(w as i32).to_le_bytes());
    let hf = if top_down { -(h as i32) } else { h as i32 };
    out[22..26].copy_from_slice(&hf.to_le_bytes());
    out[26..28].copy_from_slice(&1u16.to_le_bytes());
    out[28..30].copy_from_slice(&16u16.to_le_bytes());
    for y in 0..h as usize {
        let row = data_offset + y * stride;
        for x in 0..w as usize {
            let v = ((x * 1234 + y * 4321 + 77) & 0x7FFF) as u16;
            out[row + x * 2..row + x * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
        for b in &mut out[row + w as usize * 2..row + stride] {
            *b = 0xC7;
        }
    }
    out
}

#[test]
fn bmp_uncompressed_matches_image_bit_exact() {
    for &w in &[1u32, 2, 3, 4, 5, 7, 13] {
        for &h in &[1u32, 3, 5] {
            for &bpp in &[24u16, 32] {
                for &top_down in &[false, true] {
                    for &header_size in &[40u32, 52, 56, 108, 124] {
                        if bpp == 32 && header_size >= 56 {
                            // V3+ supports alpha, but BI_RGB ignores the fourth byte: still opaque.
                        }
                        let bytes = bmp_full(w, h, bpp, top_down, header_size, 0, false);
                        let what = format!("{w}x{h} {bpp}bpp td={top_down} hdr={header_size}");
                        assert_bmp_exact(&bytes, &what);
                    }
                }
            }
        }
    }
}

#[test]
fn bmp_32bit_alpha_semantics_match_image() {
    // BI_RGB 32-bit discards the fourth byte and decodes opaque (image-rs quirk).
    for &top_down in &[false, true] {
        let bytes = bmp_full(7, 3, 32, top_down, 40, 0, false);
        assert_bmp_exact(&bytes, "BI_RGB 32 alpha ignored");
        let d = ImageRsDecoder::default()
            .decode(&Source::from_bytes("a.bmp", bytes), FormatId::Bmp, &CancelToken::never())
            .unwrap();
        assert!(!d.info.has_alpha);
        assert!(d.image.data().as_chunks::<4>().0.iter().all(|p| p[3] == 255));
    }
    // BITFIELDS: Info/V2 headers never read an alpha mask -> opaque even with alpha byte data.
    for &header_size in &[40u32, 52] {
        let bytes = bmp_full(5, 3, 32, false, header_size, 3, true);
        assert_bmp_exact(&bytes, &format!("bitfields opaque hdr={header_size}"));
        let d = ImageRsDecoder::default()
            .decode(&Source::from_bytes("a.bmp", bytes), FormatId::Bmp, &CancelToken::never())
            .unwrap();
        assert!(!d.info.has_alpha);
        assert!(d.image.data().as_chunks::<4>().0.iter().all(|p| p[3] == 255));
    }
    // V3/V4/V5 BITFIELDS: alpha mask zero -> opaque; non-zero -> actual alpha kept.
    for &header_size in &[56u32, 108, 124] {
        let opaque = bmp_full(5, 3, 32, false, header_size, 3, false);
        assert_bmp_exact(&opaque, &format!("bitfields bgrx hdr={header_size}"));
        let d = ImageRsDecoder::default()
            .decode(&Source::from_bytes("a.bmp", opaque), FormatId::Bmp, &CancelToken::never())
            .unwrap();
        assert!(!d.info.has_alpha);
        assert!(d.image.data().as_chunks::<4>().0.iter().all(|p| p[3] == 255));

        let alpha = bmp_full(5, 3, 32, true, header_size, 3, true);
        assert_bmp_exact(&alpha, &format!("bitfields bgra hdr={header_size}"));
        let d = ImageRsDecoder::default()
            .decode(&Source::from_bytes("a.bmp", alpha), FormatId::Bmp, &CancelToken::never())
            .unwrap();
        assert!(d.info.has_alpha);
        assert!(d.image.data().as_chunks::<4>().0.iter().any(|p| p[3] != 255));
        assert_eq!(d.image.data()[3], 4);
    }
}

#[test]
fn bmp_fallback_formats_match_image() {
    for &top_down in &[false, true] {
        for &(w, h) in &[(1u32, 2u32), (3, 5), (5, 4), (7, 3)] {
            let pal = bmp_paletted(w, h, top_down, false);
            assert_bmp_exact(&pal, &format!("8-bit {w}x{h} td={top_down}"));
            let rle = bmp_paletted(w, h, top_down, true);
            if top_down {
                assert!(bmp_direct_rgba(&rle).is_err());
                assert!(bmp_decode_ours(&rle).is_err(), "top-down RLE8 must fail both");
            } else {
                assert_bmp_exact(&rle, &format!("RLE8 {w}x{h}"));
            }
            let b16 = bmp_16bit(w, h, top_down);
            assert_bmp_exact(&b16, &format!("16-bit {w}x{h} td={top_down}"));
        }
    }
    // OS/2 BITMAPCOREHEADER (12 bytes) 24-bit: fallback path.
    let (w, h) = (5u32, 3u32);
    let stride = (w as usize * 3 + 3) & !3;
    let off = 26usize;
    let mut core = vec![0u8; off + stride * h as usize];
    core[0..2].copy_from_slice(b"BM");
    core[10..14].copy_from_slice(&(off as u32).to_le_bytes());
    core[14..18].copy_from_slice(&12u32.to_le_bytes());
    core[18..20].copy_from_slice(&(w as u16).to_le_bytes());
    core[20..22].copy_from_slice(&(h as u16).to_le_bytes());
    core[22..24].copy_from_slice(&1u16.to_le_bytes());
    core[24..26].copy_from_slice(&24u16.to_le_bytes());
    for y in 0..h as usize {
        for x in 0..w as usize {
            let p = off + y * stride + x * 3;
            core[p] = (x * 9 + y) as u8;
            core[p + 1] = (x + y * 21) as u8;
            core[p + 2] = (x * 3 + y * 7 + 8) as u8;
        }
    }
    assert_bmp_exact(&core, "OS/2 core 24-bit");
}

#[test]
fn bmp_data_offset_quirks_match_image() {
    let base = bmp_full(5, 4, 24, false, 40, 0, false);
    for &off in &[0u32, 10, 20, 53, 54, 55, 100] {
        let mut bytes = base.clone();
        bytes[10..14].copy_from_slice(&off.to_le_bytes());
        // Keep enough trailing bytes to satisfy the required payload from this offset.
        let need = off as usize + ((5 * 3 + 3) & !3) * 4;
        if bytes.len() < need {
            bytes.resize(need, 0x5A);
            let file_len = bytes.len() as u32;
            bytes[2..6].copy_from_slice(&file_len.to_le_bytes());
        }
        assert_bmp_exact(&bytes, &format!("bfOffBits={off}"));
    }
    let mut past = base.clone();
    let past_off = past.len() as u32 + 100;
    past[10..14].copy_from_slice(&past_off.to_le_bytes());
    let expected = bmp_direct_rgba(&past);
    let got = bmp_decode_ours(&past);
    assert!(expected.is_err() && got.is_err(), "bfOffBits past EOF must fail both");
}

#[test]
fn bmp_truncations_and_corrupt_headers_match_image() {
    let samples = [
        ("24-bit", bmp_full(5, 4, 24, false, 40, 0, false)),
        ("24-bit top-down", bmp_full(3, 3, 24, true, 40, 0, false)),
        ("32-bit", bmp_full(4, 3, 32, false, 40, 0, false)),
        ("BGRA V5", bmp_full(3, 2, 32, false, 124, 3, true)),
        ("8-bit", bmp_paletted(5, 3, false, false)),
    ];
    for (name, bytes) in &samples {
        for len in 0..=bytes.len() {
            let prefix = &bytes[..len];
            let expected = bmp_direct_rgba(prefix);
            let got = bmp_decode_ours(prefix);
            match (&got, &expected) {
                (Ok(g), Ok(e)) => assert_eq!(g, e, "{name} prefix len {len}"),
                (Err(_), Err(_)) => {}
                _ => panic!(
                    "{name} prefix len {len}: parity mismatch ours_ok={} image_ok={}",
                    got.is_ok(),
                    expected.is_ok()
                ),
            }
        }
        let mut missing_last = bytes[..bytes.len() - 1].to_vec();
        let missing_len = missing_last.len() as u32;
        missing_last[2..6].copy_from_slice(&missing_len.to_le_bytes());
        assert!(bmp_direct_rgba(&missing_last).is_err());
        assert!(bmp_decode_ours(&missing_last).is_err(), "{name} missing last byte");
    }

    // Header mutations: every one must fail the same way (or decode identically if still valid).
    let base = bmp_full(5, 3, 24, false, 40, 0, false);
    let patch_i32 = |off: usize, v: i32| {
        let mut b = base.clone();
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        b
    };
    let patch_u16 = |off: usize, v: u16| {
        let mut b = base.clone();
        b[off..off + 2].copy_from_slice(&v.to_le_bytes());
        b
    };
    let patch_u32 = |off: usize, v: u32| {
        let mut b = base.clone();
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        b
    };
    let cases: Vec<(String, Vec<u8>)> = vec![
        ("width 0".into(), patch_i32(18, 0)),
        ("width negative".into(), patch_i32(18, -5)),
        ("height 0".into(), patch_i32(22, 0)),
        ("height i32::MIN".into(), patch_i32(22, i32::MIN)),
        ("height top-down -70000".into(), patch_i32(22, -70000)),
        ("width 65536".into(), patch_i32(18, 65536)),
        ("height 65536".into(), patch_i32(22, 65536)),
        ("width 70000".into(), patch_i32(18, 70000)),
        ("planes 2".into(), patch_u16(26, 2)),
        ("header size 13".into(), patch_u32(14, 13)),
        ("header size 41".into(), patch_u32(14, 41)),
        ("header size u32::MAX".into(), patch_u32(14, u32::MAX)),
        ("compression 1 on 24-bit".into(), patch_u32(30, 1)),
        ("compression 4 jpeg".into(), patch_u32(30, 4)),
        ("compression 5 png".into(), patch_u32(30, 5)),
        ("compression 99".into(), patch_u32(30, 99)),
        ("bitcount 7".into(), patch_u16(28, 7)),
    ];
    for (name, bytes) in &cases {
        let expected = bmp_direct_rgba(bytes);
        let got = bmp_decode_ours(bytes);
        match (&got, &expected) {
            (Ok(g), Ok(e)) => assert_eq!(g, e, "{name}"),
            (Err(_), Err(_)) => {}
            _ => panic!("{name}: parity mismatch ours_ok={} image_ok={}", got.is_ok(), expected.is_ok()),
        }
    }
    // Dimensions over the 4 GiB single-buffer cap are refused before allocating.
    let mut huge = base.clone();
    huge[18..22].copy_from_slice(&40000i32.to_le_bytes());
    huge[22..26].copy_from_slice(&40000i32.to_le_bytes());
    assert!(matches!(bmp_decode_ours(&huge), Err(Error::TooLarge { .. })));
    let mut huge24 = base.clone();
    huge24[18..22].copy_from_slice(&70000i32.to_le_bytes());
    huge24[22..26].copy_from_slice(&70000i32.to_le_bytes());
    assert!(bmp_decode_ours(&huge24).is_err());
}

#[test]
fn bmp_file_backed_matches_memory_bit_exact() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        ("bu24.bmp", bmp_full(7, 5, 24, false, 40, 0, false)),
        ("td32.bmp", bmp_full(5, 4, 32, true, 40, 0, false)),
        ("bgra_v5.bmp", bmp_full(3, 3, 32, true, 124, 3, true)),
        ("rle8.bmp", bmp_paletted(5, 3, false, true)),
    ];
    for (name, bytes) in &cases {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let expected = bmp_direct_rgba(bytes).unwrap();
        let got =
            ImageRsDecoder::default().decode(&Source::from_path(&path), FormatId::Bmp, &CancelToken::never()).unwrap();
        assert_eq!(got.image.data(), expected.as_slice(), "{name}");
    }
}

#[test]
fn bmp_cancelled_token_returns_cancelled() {
    let bytes = bmp_full(13, 7, 24, false, 40, 0, false);
    let token = CancelToken::new();
    token.cancel();
    let r = ImageRsDecoder::default().decode(&Source::from_bytes("a.bmp", bytes), FormatId::Bmp, &CancelToken::new());
    assert!(r.is_ok());
    let r = ImageRsDecoder::default().decode(
        &Source::from_bytes("a.bmp", bmp_full(13, 7, 24, false, 40, 0, false)),
        FormatId::Bmp,
        &token,
    );
    assert!(matches!(r, Err(Error::Cancelled)));
}

/// Decoding a real TIFF from a file (which crosses the read-ahead buffer) matches decoding the
/// same bytes from memory, and the file reader keeps working across seek/read boundaries.
#[test]
fn tiff_from_a_file_matches_from_memory() {
    let w = 300u32;
    let h = 300u32;
    let img = RgbaImage::from_fn(w, h, |x, y| {
        Rgba([((x * 31 + y * 7) % 256) as u8, ((y * 53 + 9) % 256) as u8, ((x * 3 + y * 29) % 256) as u8, 255])
    });
    let bytes = encode(&DynamicImage::ImageRgba8(img), ImageFormat::Tiff);
    assert!(bytes.len() > 64 * 1024, "crosses the default read-ahead buffer");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("striped.tiff");
    std::fs::write(&path, &bytes).unwrap();
    let file = default_registry().decode(&Source::from_path(&path), &CancelToken::never()).unwrap();
    let memory = decode("striped.tiff", bytes);
    assert_eq!(format!("{:?}", file.info), format!("{:?}", memory.info));
    assert_eq!(file.image.data(), memory.image.data());
}

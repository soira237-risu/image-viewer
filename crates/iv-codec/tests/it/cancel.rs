//! Cancellation in the main stage of a decode: abandoned work stops quickly, never turns into a
//! decode error, and an uncancelled decode is unchanged.

use image::{DynamicImage, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
use iv_codec::{Decoder, ImageRsDecoder, ZuneJpegDecoder, default_registry};
use iv_core::{CancelToken, Error, FormatId, PixelFormat, Source};
use std::io::Cursor;
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

fn encode(img: &DynamicImage, format: ImageFormat) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, format).unwrap();
    out.into_inner()
}

fn noise_rgba(w: u32, h: u32) -> RgbaImage {
    RgbaImage::from_fn(w, h, |x, y| {
        let mut v = x.wrapping_mul(374_761_393) ^ y.wrapping_mul(668_265_263);
        v ^= v >> 13;
        v = v.wrapping_mul(1_274_126_177);
        v ^= v >> 16;
        Rgba([v as u8, (v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8])
    })
}

fn png_fixture(w: u32, h: u32) -> Vec<u8> {
    encode(&DynamicImage::ImageRgba8(noise_rgba(w, h)), ImageFormat::Png)
}

fn jpeg_fixture(w: u32, h: u32) -> Vec<u8> {
    let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(w, h, Rgb([120, 90, 200])));
    encode(&img, ImageFormat::Jpeg)
}

/// A TIFF of one-row PackBits strips (RGBA, so the test's debug build does no widening loop):
/// its decoder reads strip by strip through the reader.
fn tiff_fixture(w: u32, h: u32) -> Vec<u8> {
    let val = 128u8;
    let row_bytes = w as usize * 4;
    let mut rows = Vec::with_capacity(h as usize);
    for _ in 0..h {
        let mut row = Vec::new();
        let mut rem = row_bytes;
        while rem > 0 {
            let run = rem.min(128);
            if run == 1 {
                row.push(0);
                row.push(val);
            } else {
                row.push((257 - run) as u8);
                row.push(val);
            }
            rem -= run;
        }
        rows.push(row);
    }
    let entries = 11u16;
    let bits_pos = 8 + 2 + 12 * entries as usize + 4;
    let offsets_pos = bits_pos + 8;
    let counts_pos = offsets_pos + h as usize * 4;
    let data_pos = counts_pos + h as usize * 4;
    let mut offsets = Vec::new();
    let mut counts = Vec::new();
    let mut data = Vec::new();
    let mut off = data_pos as u32;
    for row in &rows {
        offsets.push(off);
        counts.push(row.len() as u32);
        data.extend_from_slice(row);
        off += row.len() as u32;
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"II");
    out.extend_from_slice(&42u16.to_le_bytes());
    out.extend_from_slice(&8u32.to_le_bytes());
    out.extend_from_slice(&entries.to_le_bytes());
    let mut entry = |tag: u16, typ: u16, count: u32, value: u32| {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&typ.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&value.to_le_bytes());
    };
    entry(256, 4, 1, w);
    entry(257, 4, 1, h);
    entry(258, 3, 4, bits_pos as u32);
    entry(259, 3, 1, 0x8005);
    entry(262, 3, 1, 2);
    entry(273, 4, h, offsets_pos as u32);
    entry(277, 3, 1, 4);
    entry(278, 4, 1, 1);
    entry(279, 4, h, counts_pos as u32);
    entry(284, 3, 1, 1);
    entry(338, 3, 1, 2);
    out.extend_from_slice(&0u32.to_le_bytes());
    for _ in 0..4 {
        out.extend_from_slice(&8u16.to_le_bytes());
    }
    for o in offsets {
        out.extend_from_slice(&o.to_le_bytes());
    }
    for c in counts {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out.extend_from_slice(&data);
    out
}

#[test]
fn uncancelled_decodes_are_identical() {
    let png = png_fixture(64, 48);
    let d = default_registry().decode(&Source::from_bytes("a.png", png), &CancelToken::never()).unwrap();
    assert_eq!(d.image.format(), PixelFormat::Rgba8);
    assert_eq!(d.image.data().len(), 64 * 48 * 4);
    let expected = noise_rgba(64, 48);
    assert_eq!(d.image.data(), expected.as_raw().as_slice());

    let tif = tiff_fixture(64, 48);
    let d = default_registry().decode(&Source::from_bytes("a.tif", tif), &CancelToken::never()).unwrap();
    assert_eq!(d.image.format(), PixelFormat::Rgba8);
    assert_eq!(d.image.data().len(), 64 * 48 * 4);
    assert!(d.image.data().as_chunks::<4>().0.iter().all(|&p| p == [128, 128, 128, 128]));

    // JPEG through the cancellable slice reader is bit-identical to zune-jpeg's plain slice
    let jpg = jpeg_fixture(64, 48);
    let options = DecoderOptions::default()
        .set_max_width(u16::MAX as usize)
        .set_max_height(u16::MAX as usize)
        .jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut plain = JpegDecoder::new_with_options(ZCursor::new(jpg.as_slice()), options);
    plain.decode_headers().unwrap();
    let (w, h) = plain.dimensions().unwrap();
    let pixels = plain.decode().unwrap();
    let got = ZuneJpegDecoder::default()
        .decode(&Source::from_bytes("a.jpg", jpg), FormatId::Jpeg, &CancelToken::never())
        .unwrap();
    assert_eq!((got.info.width, got.info.height), (w as u32, h as u32));
    assert_eq!(got.image.data(), pixels.as_slice());
}

#[test]
fn damaged_files_still_give_their_error() {
    let reg = default_registry();
    let never = CancelToken::never();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("cut.png", {
            let mut b = png_fixture(128, 96);
            let n = b.len() / 2;
            b.truncate(n);
            b
        }),
        ("bad.png", {
            let mut b = png_fixture(128, 96);
            let n = b.len() * 3 / 4;
            b[n] ^= 0xff;
            b
        }),
        ("cut.jpg", {
            let mut b = jpeg_fixture(128, 96);
            let n = b.len() / 3;
            b.truncate(n);
            b
        }),
        ("tiny.jpg", {
            let mut b = jpeg_fixture(128, 96);
            b.truncate(20);
            b
        }),
        ("cut.tif", {
            let mut b = tiff_fixture(64, 48);
            let n = b.len() / 2;
            b.truncate(n);
            b
        }),
        ("bad.tif", {
            let mut b = tiff_fixture(64, 48);
            b.truncate(100);
            b
        }),
    ];
    for (name, bytes) in cases {
        let r = reg.decode(&Source::from_bytes(name, bytes.clone()), &never);
        match r {
            Err(Error::Cancelled) => panic!("{name}: a damaged file must not look cancelled"),
            Err(_) => {}
            Ok(_) => panic!("{name}: damaged file decoded successfully"),
        }
        // a cancelled request that hits damaged data is Cancelled, never a broken-file error
        let cancelled = CancelToken::new();
        cancelled.cancel();
        let r = reg.decode(&Source::from_bytes(name, bytes), &cancelled);
        assert!(matches!(r, Err(Error::Cancelled)), "{name}: pre-cancelled damaged file gave {r:?}");
    }
}

#[test]
fn image_rs_and_jpeg_return_cancelled_when_cancelled_before_decoding() {
    for (name, format, bytes) in [
        ("a.png", FormatId::Png, png_fixture(64, 48)),
        ("a.tif", FormatId::Tiff, tiff_fixture(64, 48)),
        ("a.jpg", FormatId::Jpeg, jpeg_fixture(64, 48)),
    ] {
        let token = CancelToken::new();
        token.cancel();
        let src = Source::from_bytes(name, bytes.clone());
        let r = if format == FormatId::Jpeg {
            ZuneJpegDecoder::default().decode(&src, format, &token)
        } else {
            ImageRsDecoder::default().decode(&src, format, &token)
        };
        assert!(matches!(r, Err(Error::Cancelled)), "{name}: {r:?}");
    }
}

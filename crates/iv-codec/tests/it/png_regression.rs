//! PNG fast-path regressions: every stored colour layout, bit depth and tRNS variant must decode
//! bit-for-bit to the same RGBA layout and `ImageInfo` as before, and metadata-heavy, corrupt and
//! truncated PNGs must never be silently mis-decoded or panic.

use image::{Rgba, RgbaImage};
use iv_codec::cicp;
use iv_codec::default_registry;
use iv_core::{CancelToken, Error, FormatId, ImageBuf, ImageInfo, Orientation, PixelFormat, Source};

fn chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 12);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    let mut crc_input = kind.to_vec();
    crc_input.extend_from_slice(body);
    out.extend_from_slice(&iv_codec::inflate::crc32(&crc_input).to_be_bytes());
    out
}

fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut chunks = data.chunks(65535).peekable();
    if chunks.peek().is_none() {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    }
    while let Some(c) = chunks.next() {
        out.push(u8::from(chunks.peek().is_none()));
        let len = c.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(c);
    }
    out.extend_from_slice(&iv_codec::inflate::adler32(data).to_be_bytes());
    out
}

fn raw_png(
    width: u32,
    height: u32,
    depth: u8,
    color: u8,
    interlace: u8,
    raw: &[u8],
    before_idat: &[Vec<u8>],
) -> Vec<u8> {
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(depth);
    ihdr.push(color);
    ihdr.extend_from_slice(&[0, 0, interlace]);
    out.extend_from_slice(&chunk(b"IHDR", &ihdr));
    for c in before_idat {
        out.extend_from_slice(c);
    }
    out.extend_from_slice(&chunk(b"IDAT", &zlib_stored(raw)));
    out.extend_from_slice(&chunk(b"IEND", &[]));
    out
}

fn pack_row(samples: &[u8], depth: u8) -> Vec<u8> {
    if depth == 8 {
        return samples.to_vec();
    }
    let mut out = Vec::new();
    let mut acc = 0u8;
    let mut bits = 0u8;
    for &s in samples {
        acc = (acc << depth) | (s & ((1u8 << depth) - 1));
        bits += depth;
        if bits == 8 {
            out.push(acc);
            acc = 0;
            bits = 0;
        }
    }
    if bits > 0 {
        out.push(acc << (8 - bits));
    }
    out
}

fn insert_after_ihdr(png: &[u8], extra: &[u8]) -> Vec<u8> {
    let at = 8 + 12 + 13;
    let mut out = Vec::with_capacity(png.len() + extra.len());
    out.extend_from_slice(&png[..at]);
    out.extend_from_slice(extra);
    out.extend_from_slice(&png[at..]);
    out
}

fn decode_unmanaged(name: &str, bytes: Vec<u8>) -> (ImageInfo, ImageBuf) {
    let d = default_registry()
        .decode_unmanaged(&Source::from_bytes(name, bytes), &CancelToken::never())
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    (d.info, d.image)
}

fn probe(name: &str, bytes: Vec<u8>) -> ImageInfo {
    default_registry().probe(&Source::from_bytes(name, bytes)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn same_info(a: &ImageInfo, b: &ImageInfo) -> bool {
    a.format == b.format
        && a.codec == b.codec
        && a.width == b.width
        && a.height == b.height
        && a.frame_count == b.frame_count
        && a.has_alpha == b.has_alpha
        && a.bits_per_channel == b.bits_per_channel
        && a.orientation == b.orientation
        && a.icc_profile == b.icc_profile
        && a.exif == b.exif
}

fn expected_rgba8(w: usize, h: usize, px: impl Fn(usize, usize) -> [u8; 4]) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            out[(y * w + x) * 4..][..4].copy_from_slice(&px(x, y));
        }
    }
    out
}

fn expected_rgba16(w: usize, h: usize, px: impl Fn(usize, usize) -> [u16; 4]) -> Vec<u16> {
    let mut out = vec![0u16; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            out[(y * w + x) * 4..][..4].copy_from_slice(&px(x, y));
        }
    }
    out
}

fn check_case(name: &str, bytes: Vec<u8>, expected: &ImageBuf) {
    let info = probe(&format!("{name}.png"), bytes.clone());
    let (dinfo, image) = decode_unmanaged(&format!("{name}.png"), bytes);
    assert!(same_info(&info, &dinfo), "{name}: probe and decode disagree");
    assert_eq!(info.format, FormatId::Png, "{name}");
    assert_eq!(info.codec, "image-rs", "{name}");
    assert_eq!(info.frame_count, Some(1), "{name}");
    assert_eq!(info.orientation, Orientation::Normal, "{name}");
    assert_eq!(info.icc_profile, None, "{name}");
    assert_eq!(info.exif, None, "{name}");
    assert_eq!(image.format(), expected.format(), "{name}: format");
    assert_eq!((image.width(), image.height()), (expected.width(), expected.height()), "{name}");
    assert_eq!(image.data(), expected.data(), "{name}: pixels");
}

#[test]
fn png_all_colour_types_match_bits_exactly() {
    let (w, h) = (4u32, 2u32);

    // Gray 1/2/4/8: packed samples scale to 8-bit grey.
    for depth in [1u8, 2, 4, 8] {
        let max = (1u16 << depth) - 1;
        let samples: Vec<u8> = (0..(w * h) as u16).map(|i| (i % (max + 1)) as u8).collect();
        let mut raw = Vec::new();
        for y in 0..h as usize {
            raw.push(0);
            raw.extend_from_slice(&pack_row(&samples[y * w as usize..(y + 1) * w as usize], depth));
        }
        let bytes = raw_png(w, h, depth, 0, 0, &raw, &[]);
        let factor = 255 / max as u8;
        let expected = ImageBuf::new(
            w,
            h,
            PixelFormat::Rgba8,
            expected_rgba8(w as usize, h as usize, |x, y| {
                let v = samples[y * w as usize + x] * factor;
                [v, v, v, 255]
            }),
        )
        .unwrap();
        check_case(&format!("gray{depth}"), bytes, &expected);
        let info = probe("g.png", raw_png(w, h, depth, 0, 0, &raw, &[]));
        assert_eq!(info.bits_per_channel, 8);
        assert!(!info.has_alpha);
    }

    // Gray 16
    let g16: Vec<u16> = (0..(w * h) as u16).map(|i| i * 1234 + 7).collect();
    let mut raw = Vec::new();
    for y in 0..h as usize {
        raw.push(0);
        for x in 0..w as usize {
            raw.extend_from_slice(&g16[y * w as usize + x].to_be_bytes());
        }
    }
    let expected = ImageBuf::new(
        w,
        h,
        PixelFormat::Rgba16,
        bytemuck::cast_slice(&expected_rgba16(w as usize, h as usize, |x, y| {
            let v = g16[y * w as usize + x];
            [v, v, v, 65535]
        }))
        .to_vec(),
    )
    .unwrap();
    check_case("gray16", raw_png(w, h, 16, 0, 0, &raw, &[]), &expected);

    // GrayAlpha 8 / 16
    let ga8: Vec<[u8; 2]> = (0..(w * h) as u16).map(|i| [(i * 17) as u8, (i * 29) as u8]).collect();
    let mut raw = Vec::new();
    for y in 0..h as usize {
        raw.push(0);
        for x in 0..w as usize {
            raw.extend_from_slice(&ga8[y * w as usize + x]);
        }
    }
    let expected = ImageBuf::new(
        w,
        h,
        PixelFormat::Rgba8,
        expected_rgba8(w as usize, h as usize, |x, y| {
            let [l, a] = ga8[y * w as usize + x];
            [l, l, l, a]
        }),
    )
    .unwrap();
    check_case("graya8", raw_png(w, h, 8, 4, 0, &raw, &[]), &expected);
    let info = probe("ga8.png", raw_png(w, h, 8, 4, 0, &raw, &[]));
    assert_eq!((info.bits_per_channel, info.has_alpha), (8, true));

    let ga16: Vec<[u16; 2]> = (0..(w * h) as u16).map(|i| [i * 1000 + 1, i * 2000 + 3]).collect();
    let mut raw = Vec::new();
    for y in 0..h as usize {
        raw.push(0);
        for x in 0..w as usize {
            let [l, a] = ga16[y * w as usize + x];
            raw.extend_from_slice(&l.to_be_bytes());
            raw.extend_from_slice(&a.to_be_bytes());
        }
    }
    let expected = ImageBuf::new(
        w,
        h,
        PixelFormat::Rgba16,
        bytemuck::cast_slice(&expected_rgba16(w as usize, h as usize, |x, y| {
            let [l, a] = ga16[y * w as usize + x];
            [l, l, l, a]
        }))
        .to_vec(),
    )
    .unwrap();
    check_case("graya16", raw_png(w, h, 16, 4, 0, &raw, &[]), &expected);
    let info = probe("ga16.png", raw_png(w, h, 16, 4, 0, &raw, &[]));
    assert_eq!((info.bits_per_channel, info.has_alpha), (16, true));

    // RGB 8 / 16
    let rgb8: Vec<[u8; 3]> = (0..(w * h) as u16).map(|i| [(i * 3) as u8, (i * 5) as u8, (i * 7) as u8]).collect();
    let mut raw = Vec::new();
    for y in 0..h as usize {
        raw.push(0);
        for x in 0..w as usize {
            raw.extend_from_slice(&rgb8[y * w as usize + x]);
        }
    }
    let expected = ImageBuf::new(
        w,
        h,
        PixelFormat::Rgba8,
        expected_rgba8(w as usize, h as usize, |x, y| {
            let [r, g, b] = rgb8[y * w as usize + x];
            [r, g, b, 255]
        }),
    )
    .unwrap();
    check_case("rgb8", raw_png(w, h, 8, 2, 0, &raw, &[]), &expected);

    let rgb16: Vec<[u16; 3]> = (0..(w * h) as u16).map(|i| [i * 1111 + 1, i * 2222 + 2, i * 3333 + 3]).collect();
    let mut raw = Vec::new();
    for y in 0..h as usize {
        raw.push(0);
        for x in 0..w as usize {
            for c in rgb16[y * w as usize + x] {
                raw.extend_from_slice(&c.to_be_bytes());
            }
        }
    }
    let expected = ImageBuf::new(
        w,
        h,
        PixelFormat::Rgba16,
        bytemuck::cast_slice(&expected_rgba16(w as usize, h as usize, |x, y| {
            let [r, g, b] = rgb16[y * w as usize + x];
            [r, g, b, 65535]
        }))
        .to_vec(),
    )
    .unwrap();
    check_case("rgb16", raw_png(w, h, 16, 2, 0, &raw, &[]), &expected);
    let info = probe("rgb16.png", raw_png(w, h, 16, 2, 0, &raw, &[]));
    assert_eq!((info.bits_per_channel, info.has_alpha), (16, false));

    // RGBA 8 / 16
    let rgba8: Vec<[u8; 4]> =
        (0..(w * h) as u16).map(|i| [(i * 3) as u8, (i * 5) as u8, (i * 7) as u8, (i * 11) as u8]).collect();
    let mut raw = Vec::new();
    for y in 0..h as usize {
        raw.push(0);
        for x in 0..w as usize {
            raw.extend_from_slice(&rgba8[y * w as usize + x]);
        }
    }
    let expected = ImageBuf::new(
        w,
        h,
        PixelFormat::Rgba8,
        expected_rgba8(w as usize, h as usize, |x, y| rgba8[y * w as usize + x]),
    )
    .unwrap();
    check_case("rgba8", raw_png(w, h, 8, 6, 0, &raw, &[]), &expected);
    let info = probe("rgba8.png", raw_png(w, h, 8, 6, 0, &raw, &[]));
    assert_eq!((info.bits_per_channel, info.has_alpha), (8, true));

    let rgba16: Vec<[u16; 4]> =
        (0..(w * h) as u16).map(|i| [i * 1000 + 1, i * 2000 + 2, i * 3000 + 3, i * 4000 + 4]).collect();
    let mut raw = Vec::new();
    for y in 0..h as usize {
        raw.push(0);
        for x in 0..w as usize {
            for c in rgba16[y * w as usize + x] {
                raw.extend_from_slice(&c.to_be_bytes());
            }
        }
    }
    let expected = ImageBuf::new(
        w,
        h,
        PixelFormat::Rgba16,
        bytemuck::cast_slice(&expected_rgba16(w as usize, h as usize, |x, y| rgba16[y * w as usize + x])).to_vec(),
    )
    .unwrap();
    check_case("rgba16", raw_png(w, h, 16, 6, 0, &raw, &[]), &expected);
    let info = probe("rgba16.png", raw_png(w, h, 16, 6, 0, &raw, &[]));
    assert_eq!((info.bits_per_channel, info.has_alpha), (16, true));
}

#[test]
fn png_indexed_all_bit_depths_with_and_without_trns() {
    let (w, h) = (4u32, 2u32);
    for depth in [1u8, 2, 4, 8] {
        let palette_len = 1usize << depth;
        let palette: Vec<u8> = (0..palette_len).flat_map(|i| [(i * 7) as u8, (i * 11) as u8, (i * 13) as u8]).collect();
        let max = (palette_len - 1) as u8;
        let idx: Vec<u8> = (0..(w * h) as u16).map(|i| ((i * 3) % (u16::from(max) + 1)) as u8).collect();
        let mut raw = Vec::new();
        for y in 0..h as usize {
            raw.push(0);
            raw.extend_from_slice(&pack_row(&idx[y * w as usize..(y + 1) * w as usize], depth));
        }
        let plte = chunk(b"PLTE", &palette);
        // without tRNS: always opaque
        let expected = ImageBuf::new(
            w,
            h,
            PixelFormat::Rgba8,
            expected_rgba8(w as usize, h as usize, |x, y| {
                let i = idx[y * w as usize + x] as usize;
                [palette[i * 3], palette[i * 3 + 1], palette[i * 3 + 2], 255]
            }),
        )
        .unwrap();
        let no_trns = raw_png(w, h, depth, 3, 0, &raw, std::slice::from_ref(&plte));
        check_case(&format!("indexed{depth}"), no_trns, &expected);
        let info = probe("i.png", raw_png(w, h, depth, 3, 0, &raw, std::slice::from_ref(&plte)));
        assert_eq!((info.bits_per_channel, info.has_alpha), (8, false));

        // with tRNS: indices below the tRNS length become semi/transparent
        let trns: Vec<u8> = (0..palette_len.min(4)).map(|i| (i * 80) as u8).collect();
        let expected = ImageBuf::new(
            w,
            h,
            PixelFormat::Rgba8,
            expected_rgba8(w as usize, h as usize, |x, y| {
                let i = idx[y * w as usize + x] as usize;
                let a = trns.get(i).copied().unwrap_or(255);
                [palette[i * 3], palette[i * 3 + 1], palette[i * 3 + 2], a]
            }),
        )
        .unwrap();
        let with_trns = raw_png(w, h, depth, 3, 0, &raw, &[plte, chunk(b"tRNS", &trns)]);
        check_case(&format!("indexed{depth}_trns"), with_trns, &expected);
        let info =
            probe("it.png", raw_png(w, h, depth, 3, 0, &raw, &[chunk(b"PLTE", &palette), chunk(b"tRNS", &trns)]));
        assert_eq!((info.bits_per_channel, info.has_alpha), (8, true));
    }
}

#[test]
fn png_trns_on_gray_and_rgb_makes_alpha() {
    // Gray8 with tRNS matching sample 128 (2-byte grey value, high byte used at 8-bit).
    let (w, h) = (4u32, 2u32);
    let samples: Vec<u8> = (0..(w * h)).map(|i| if i % 3 == 0 { 128 } else { (i * 40) as u8 }).collect();
    let mut raw = Vec::new();
    for y in 0..h as usize {
        raw.push(0);
        raw.extend_from_slice(&samples[y * w as usize..(y + 1) * w as usize]);
    }
    let expected = ImageBuf::new(
        w,
        h,
        PixelFormat::Rgba8,
        expected_rgba8(w as usize, h as usize, |x, y| {
            let v = samples[y * w as usize + x];
            [v, v, v, if v == 128 { 0 } else { 255 }]
        }),
    )
    .unwrap();
    let bytes = raw_png(w, h, 8, 0, 0, &raw, &[chunk(b"tRNS", &[0, 128])]);
    check_case("gray_trns", bytes, &expected);
    let info = probe("gt.png", raw_png(w, h, 8, 0, 0, &raw, &[chunk(b"tRNS", &[0, 128])]));
    assert_eq!((info.bits_per_channel, info.has_alpha), (8, true));

    // RGB8 with tRNS matching (10,20,30)
    let rgb: Vec<[u8; 3]> = (0..(w * h)).map(|i| if i % 2 == 0 { [10, 20, 30] } else { [40, 50, 60] }).collect();
    let mut raw = Vec::new();
    for y in 0..h as usize {
        raw.push(0);
        for x in 0..w as usize {
            raw.extend_from_slice(&rgb[y * w as usize + x]);
        }
    }
    let expected = ImageBuf::new(
        w,
        h,
        PixelFormat::Rgba8,
        expected_rgba8(w as usize, h as usize, |x, y| {
            let [r, g, b] = rgb[y * w as usize + x];
            [r, g, b, if [r, g, b] == [10, 20, 30] { 0 } else { 255 }]
        }),
    )
    .unwrap();
    let bytes = raw_png(w, h, 8, 2, 0, &raw, &[chunk(b"tRNS", &[0, 10, 0, 20, 0, 30])]);
    check_case("rgb_trns", bytes, &expected);
    let info = probe("rt.png", raw_png(w, h, 8, 2, 0, &raw, &[chunk(b"tRNS", &[0, 10, 0, 20, 0, 30])]));
    assert_eq!((info.bits_per_channel, info.has_alpha), (8, true));
}

#[test]
fn png_adam7_interlaced_matches_exactly() {
    const PASS: [(u32, u32, u32, u32); 7] =
        [(0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8), (2, 0, 4, 4), (0, 2, 2, 4), (1, 0, 2, 2), (0, 1, 1, 2)];
    // RGBA8 16x12
    let (w, h) = (16u32, 12u32);
    let px = |x: u32, y: u32| [(x * 13 + 1) as u8, (y * 17 + 3) as u8, ((x + y) * 7) as u8, (x * 11 + y * 5 + 9) as u8];
    let mut raw = Vec::new();
    for (x0, y0, dx, dy) in PASS {
        let mut y = y0;
        while y < h {
            raw.push(0);
            let mut x = x0;
            while x < w {
                raw.extend_from_slice(&px(x, y));
                x += dx;
            }
            y += dy;
        }
    }
    let expected =
        ImageBuf::new(w, h, PixelFormat::Rgba8, expected_rgba8(w as usize, h as usize, |x, y| px(x as u32, y as u32)))
            .unwrap();
    check_case("adam7_rgba8", raw_png(w, h, 8, 6, 1, &raw, &[]), &expected);

    // Gray8 9x7 (odd dimensions exercise every partial pass)
    let (w, h) = (9u32, 7u32);
    let gray = |x: u32, y: u32| (x * 23 + y * 31 + 5) as u8;
    let mut raw = Vec::new();
    for (x0, y0, dx, dy) in PASS {
        let mut y = y0;
        while y < h {
            raw.push(0);
            let mut x = x0;
            while x < w {
                raw.push(gray(x, y));
                x += dx;
            }
            y += dy;
        }
    }
    let expected = ImageBuf::new(
        w,
        h,
        PixelFormat::Rgba8,
        expected_rgba8(w as usize, h as usize, |x, y| {
            let v = gray(x as u32, y as u32);
            [v, v, v, 255]
        }),
    )
    .unwrap();
    check_case("adam7_gray8", raw_png(w, h, 8, 0, 1, &raw, &[]), &expected);
}

fn small_rgba_png() -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, 8, 6);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().unwrap();
        let data: Vec<u8> = (0..8 * 6).flat_map(|i| [(i % 251) as u8, (i * 3) as u8, (i * 7) as u8, 255]).collect();
        w.write_image_data(&data).unwrap();
        w.finish().unwrap();
    }
    out
}

#[test]
fn png_icc_exif_and_cicp() {
    let base = small_rgba_png();
    let p3 = moxcms::ColorProfile::new_display_p3().encode().unwrap();

    // iCCP round-trips the exact decompressed profile bytes.
    let mut iccp_body = b"ICC\0".to_vec();
    iccp_body.push(0);
    iccp_body.extend_from_slice(&zlib_stored(&p3));
    let with_icc = insert_after_ihdr(&base, &chunk(b"iCCP", &iccp_body));
    let info = probe("icc.png", with_icc.clone());
    assert_eq!(info.icc_profile.as_deref(), Some(p3.as_slice()));
    let (dinfo, image) = decode_unmanaged("icc.png", with_icc);
    assert_eq!(dinfo.icc_profile.as_deref(), Some(p3.as_slice()));
    assert_eq!(image.data(), decode_unmanaged("base.png", base.clone()).1.data());

    // Corrupt iCCP is ignored (profile None) without failing the image.
    let mut bad_iccp = b"ICC\0".to_vec();
    bad_iccp.push(0);
    bad_iccp.extend_from_slice(b"\x78\x9c\xff\xff\xff");
    let corrupt = insert_after_ihdr(&base, &chunk(b"iCCP", &bad_iccp));
    let info = probe("bad_icc.png", corrupt.clone());
    assert_eq!(info.icc_profile, None);
    let (dinfo, image) = decode_unmanaged("bad_icc.png", corrupt);
    assert_eq!(dinfo.icc_profile, None);
    assert_eq!(image.data(), decode_unmanaged("base.png", base.clone()).1.data());

    // eXIf orientation 6, raw EXIF preserved byte for byte.
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II\x2a\x00");
    tiff.extend_from_slice(&8u32.to_le_bytes());
    tiff.extend_from_slice(&1u16.to_le_bytes());
    tiff.extend_from_slice(&0x0112u16.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&6u16.to_le_bytes());
    tiff.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    let with_exif = insert_after_ihdr(&base, &chunk(b"eXIf", &tiff));
    let info = probe("exif.png", with_exif.clone());
    assert_eq!(info.orientation, Orientation::Rotate90);
    assert_eq!(info.exif.as_deref(), Some(tiff.as_slice()));
    let (dinfo, image) = decode_unmanaged("exif.png", with_exif);
    assert_eq!(dinfo.orientation, Orientation::Rotate90);
    assert_eq!(dinfo.exif.as_deref(), Some(tiff.as_slice()));
    assert_eq!(image.data(), decode_unmanaged("base.png", base.clone()).1.data());

    // malformed eXIf: keeps the raw bytes, orientation falls back to Normal, no error.
    let mal = insert_after_ihdr(&base, &chunk(b"eXIf", b"not a tiff block"));
    let info = probe("bad_exif.png", mal.clone());
    assert_eq!(info.orientation, Orientation::Normal);
    assert_eq!(info.exif.as_deref(), Some(&b"not a tiff block"[..]));
    let (_, image) = decode_unmanaged("bad_exif.png", mal);
    assert_eq!(image.data(), decode_unmanaged("base.png", base.clone()).1.data());

    // Oversized eXIf: orientation is read from the leading bytes; the body is capped/skipped.
    let mut huge_exif = tiff.clone();
    huge_exif.resize((16 << 20) + 1, 0x5a);
    let huge = insert_after_ihdr(&base, &chunk(b"eXIf", &huge_exif));
    let info = probe("huge_exif.png", huge.clone());
    assert_eq!(info.orientation, Orientation::Rotate90);
    assert_eq!(info.exif, None, "oversized EXIF is capped out of ImageInfo");
    let (dinfo, image) = decode_unmanaged("huge_exif.png", huge);
    assert_eq!(dinfo.orientation, Orientation::Rotate90);
    assert_eq!(image.data(), decode_unmanaged("base.png", base.clone()).1.data());

    // cICP PQ / HLG on 16-bit RGBA: probe knows it is 32-bit float light and drops profiles.
    let px: Vec<[u16; 4]> = (0..4).map(|i| [i * 10000, 30000, 65535, 65535]).collect();
    let mut raw = Vec::new();
    for y in 0..2usize {
        raw.push(0);
        for x in 0..2usize {
            for c in px[y * 2 + x] {
                raw.extend_from_slice(&c.to_be_bytes());
            }
        }
    }
    let rgba16 = raw_png(2, 2, 16, 6, 0, &raw, &[]);
    for transfer in [cicp::TRANSFER_PQ, cicp::TRANSFER_HLG] {
        let hdr = insert_after_ihdr(&rgba16, &chunk(b"cICP", &[cicp::PRIMARIES_BT2020, transfer, 0, 1]));
        let info = probe("hdr.png", hdr.clone());
        assert_eq!((info.bits_per_channel, info.has_alpha), (32, true));
        assert_eq!(info.frame_count, Some(1));
        assert_eq!(info.icc_profile, None);
        let (dinfo, image) = decode_unmanaged("hdr.png", hdr);
        assert_eq!(dinfo.bits_per_channel, 32);
        assert_eq!(image.format(), PixelFormat::RgbaF32);
        let floats: &[f32] = bytemuck::cast_slice(image.data());
        assert_eq!(floats.len(), 16);
        assert!(floats[3].is_finite());
    }

    // cICP wide-gamut SDR: probe synthesizes a profile; unmanaged pixels stay stored precision.
    let p3_cicp = insert_after_ihdr(&rgba16, &chunk(b"cICP", &[cicp::PRIMARIES_DISPLAY_P3, 13, 0, 1]));
    let info = probe("p3.png", p3_cicp.clone());
    assert_eq!(info.bits_per_channel, 16);
    assert!(info.icc_profile.is_some());
    let (dinfo, image) = decode_unmanaged("p3.png", p3_cicp);
    assert_eq!(dinfo.bits_per_channel, 16);
    assert_eq!(image.format(), PixelFormat::Rgba16);
    let got: &[u16] = bytemuck::cast_slice(image.data());
    let expected: Vec<u16> = px.iter().flatten().copied().collect();
    assert_eq!(got, expected.as_slice());

    // cICP bad matrix/full-range flag is an error, as the png crate treats it as invalid data.
    for bad in [[9u8, 16, 1, 1], [9, 16, 0, 2]] {
        let bytes = insert_after_ihdr(&base, &chunk(b"cICP", &bad));
        assert!(default_registry().probe(&Source::from_bytes("bad_cicp.png", bytes.clone())).is_err());
        assert!(
            default_registry()
                .decode_unmanaged(&Source::from_bytes("bad_cicp.png", bytes), &CancelToken::never())
                .is_err()
        );
    }
}

#[test]
fn png_apng_and_giant_pre_idat_metadata() {
    // APNG 3 frames, with and without 2 MB of pre-IDAT text metadata.
    let mut clean = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut clean, 8, 6);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_animated(3, 0).unwrap();
        let mut w = enc.write_header().unwrap();
        for (i, c) in [[255u8, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]].into_iter().enumerate() {
            w.set_frame_delay(40 + i as u16 * 40, 1000).unwrap();
            let data: Vec<u8> = std::iter::repeat_n(c, 48).flatten().collect();
            w.write_image_data(&data).unwrap();
        }
        w.finish().unwrap();
    }
    let mut text = b"Comment\0".to_vec();
    text.extend_from_slice(&b"{\"prompt\":\"metadata before IDAT\"}".repeat(60_000));
    let heavy = insert_after_ihdr(&clean, &chunk(b"tEXt", &text));

    let reg = default_registry();
    let p_clean = reg.probe(&Source::from_bytes("clean.png", clean.clone())).unwrap();
    let p_heavy = reg.probe(&Source::from_bytes("heavy.png", heavy.clone())).unwrap();
    assert_eq!(p_clean.frame_count, Some(3));
    assert_eq!(p_heavy.frame_count, Some(3));
    assert!(same_info(&p_clean, &p_heavy));

    let d_clean = reg.decode_unmanaged(&Source::from_bytes("clean.png", clean), &CancelToken::never()).unwrap();
    let d_heavy = reg.decode_unmanaged(&Source::from_bytes("heavy.png", heavy), &CancelToken::never()).unwrap();
    assert_eq!(d_clean.info.frame_count, Some(3));
    assert_eq!(d_heavy.info.frame_count, Some(3));
    assert_eq!(d_clean.image.data(), d_heavy.image.data());
    let (a, b) = (d_clean.animation.unwrap(), d_heavy.animation.unwrap());
    assert_eq!(a.frames.len(), 3);
    assert_eq!(b.frames.len(), 3);
    for (fa, fb) in a.frames.iter().zip(&b.frames) {
        assert_eq!(fa.image.data(), fb.image.data());
        assert_eq!(fa.delay, fb.delay);
    }

    // Still PNG with tEXt / zTXt / iTXt chunks before IDAT decodes identically to the clean one.
    let pattern =
        RgbaImage::from_fn(16, 12, |x, y| Rgba([(x * 15) as u8, (y * 21) as u8, ((x + y) * 9) as u8, (x * y) as u8]));
    let mut still = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut still, 16, 12);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().unwrap();
        w.write_image_data(pattern.as_raw()).unwrap();
        w.finish().unwrap();
    }
    let clean_d = reg.decode_unmanaged(&Source::from_bytes("s.png", still.clone()), &CancelToken::never()).unwrap();
    assert_eq!(clean_d.image.data(), pattern.as_raw().as_slice());

    let mut zraw = b"Comment\0".to_vec();
    zraw.extend_from_slice(&b"compressed metadata ".repeat(20_000));
    let mut ztxt = b"Comment\0\0".to_vec();
    ztxt.extend_from_slice(&zlib_stored(&zraw));
    let mut itxt = b"XML:com.adobe.xmp\0\0\0\0\0".to_vec();
    itxt.extend_from_slice(&b"<x:xmpmeta>padding</x:xmpmeta>".repeat(30_000));
    let mut text2 = b"parameters\0".to_vec();
    text2.extend_from_slice(&b"prompt, steps: 20, cfg: 7\n".repeat(40_000));

    let mut heavy_still = still.clone();
    for c in [chunk(b"tEXt", &text2), chunk(b"zTXt", &ztxt), chunk(b"iTXt", &itxt)] {
        heavy_still = insert_after_ihdr(&heavy_still, &c);
    }
    let p1 = reg.probe(&Source::from_bytes("s.png", still.clone())).unwrap();
    let p2 = reg.probe(&Source::from_bytes("heavy_s.png", heavy_still.clone())).unwrap();
    assert!(same_info(&p1, &p2));
    let d2 = reg.decode_unmanaged(&Source::from_bytes("heavy_s.png", heavy_still), &CancelToken::never()).unwrap();
    assert!(same_info(&p1, &d2.info));
    assert_eq!(d2.image.data(), pattern.as_raw().as_slice());
}

/// An `eXIf` chunk past 1 MiB (a large maker note or thumbnail) reaches `ImageInfo::exif` whole:
/// an export would otherwise lose it without a word.
#[test]
fn png_large_exif_is_kept_whole() {
    let mut exif = b"MM\0*\0\0\0\x08\0\0\0\0\0\0".to_vec();
    exif.resize((1 << 20) + 4096, 7);
    let png = insert_after_ihdr(&small_rgba_png(), &chunk(b"eXIf", &exif));
    assert_eq!(probe("exif.png", png.clone()).exif.as_deref(), Some(exif.as_slice()));
    assert_eq!(decode_unmanaged("exif.png", png).0.exif.as_deref(), Some(exif.as_slice()));
}

#[test]
fn png_corrupt_and_truncated_are_errors_not_panics() {
    let reg = default_registry();
    let cancel = CancelToken::never();
    let valid = small_rgba_png();

    // Every prefix truncation is accepted or refused as the `image` crate's PNG decoder does: the
    // header alone is enough for a probe, and a file whose pixels are all there still opens when
    // only the last bytes are missing.
    for cut in 0..valid.len() {
        let bytes = valid[..cut].to_vec();
        let probes = image::codecs::png::PngDecoder::new(std::io::Cursor::new(&bytes)).is_ok();
        let decodes = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).is_ok();
        let src = Source::from_bytes("cut.png", bytes);
        assert_eq!(reg.probe(&src).is_ok(), probes, "probe of a file cut at {cut}");
        assert_eq!(reg.decode_unmanaged(&src, &cancel).is_ok(), decodes, "decode of a file cut at {cut}");
    }

    // Explicitly truncate inside the IDAT data and its CRC.
    let idat = valid.windows(4).position(|w| w == b"IDAT").expect("IDAT");
    let len = u32::from_be_bytes(valid[idat - 4..idat].try_into().unwrap()) as usize;
    for cut in [idat + 4, idat + 4 + len / 2, idat + 4 + len, idat + 4 + len + 2] {
        let src = Source::from_bytes("idat_cut.png", valid[..cut].to_vec());
        assert!(reg.decode_unmanaged(&src, &cancel).is_err(), "decode accepted IDAT cut at {cut}");
    }

    // Bogus huge chunk lengths (tEXt and eXIf) fail without allocating the claimed size.
    for (kind, len) in [(*b"tEXt", 0x7FFF_FFFFu32), (*b"eXIf", 0x7FFF_FFFF), (*b"tEXt", u32::MAX)] {
        let mut bad = valid[..33].to_vec();
        bad.extend_from_slice(&len.to_be_bytes());
        bad.extend_from_slice(&kind);
        let src = Source::from_bytes("huge_len.png", bad);
        assert!(reg.probe(&src).is_err());
        assert!(reg.decode_unmanaged(&src, &cancel).is_err());
    }

    // Missing IHDR.
    let mut no_ihdr = valid.clone();
    no_ihdr[12..16].copy_from_slice(b"tEXt");
    let src = Source::from_bytes("no_ihdr.png", no_ihdr);
    assert!(reg.probe(&src).is_err());
    assert!(reg.decode_unmanaged(&src, &cancel).is_err());

    // Zero width / height with a valid CRC.
    let mut zero = valid.clone();
    zero[16..20].copy_from_slice(&0u32.to_be_bytes());
    let crc = iv_codec::inflate::crc32(&zero[12..29]);
    zero[29..33].copy_from_slice(&crc.to_be_bytes());
    let src = Source::from_bytes("zero.png", zero);
    assert!(reg.probe(&src).is_err());
    assert!(reg.decode_unmanaged(&src, &cancel).is_err());

    // Header-only (no IDAT).
    let mut no_idat = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&2u32.to_be_bytes());
    ihdr.extend_from_slice(&2u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    no_idat.extend_from_slice(&chunk(b"IHDR", &ihdr));
    no_idat.extend_from_slice(&chunk(b"IEND", &[]));
    let src = Source::from_bytes("no_idat.png", no_idat);
    assert!(reg.probe(&src).is_err());
    assert!(reg.decode_unmanaged(&src, &cancel).is_err());

    // Huge dimensions: probe succeeds from the header, decode refuses before allocating.
    let mut huge = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut ih = Vec::new();
    ih.extend_from_slice(&70_000u32.to_be_bytes());
    ih.extend_from_slice(&70_000u32.to_be_bytes());
    ih.extend_from_slice(&[8, 6, 0, 0, 0]);
    huge.extend_from_slice(&chunk(b"IHDR", &ih));
    huge.extend_from_slice(&chunk(b"IDAT", b"\x00"));
    huge.extend_from_slice(&chunk(b"IEND", &[]));
    let src = Source::from_bytes("huge.png", huge);
    let info = reg.probe(&src).unwrap();
    assert_eq!((info.width, info.height), (70_000, 70_000));
    assert!(matches!(reg.decode_unmanaged(&src, &cancel), Err(Error::TooLarge { .. })));

    // Harmless trailing bytes after IEND are accepted in both probe and decode, matching the
    // standard PNG decoder: the tail check falls back to walking chunks to the real IEND.
    let clean_info = reg.probe(&Source::from_bytes("clean.png", valid.clone())).unwrap();
    let clean_dec = reg.decode_unmanaged(&Source::from_bytes("clean.png", valid.clone()), &cancel).unwrap();
    for suffix in [&b"harmless trailing bytes after IEND"[..], &b"\x00\x00\x00\x00tEXt\x00\x00\x00\x00data"[..]] {
        let mut trailing = valid.clone();
        trailing.extend_from_slice(suffix);
        let src = Source::from_bytes("trailing.png", trailing);
        let info = reg.probe(&src).unwrap_or_else(|e| panic!("probe rejected trailing bytes: {e}"));
        assert!(same_info(&clean_info, &info));
        let dec = reg.decode_unmanaged(&src, &cancel).unwrap_or_else(|e| panic!("decode rejected trailing bytes: {e}"));
        assert!(same_info(&clean_info, &dec.info));
        assert_eq!(dec.image.data(), clean_dec.image.data());
    }

    // Huge 16-bit PNG with P3 ICC and PQ/HLG cICP: probe and decode agree and never panic.
    let w = 32u32;
    let h = 32u32;
    let mut raw = Vec::new();
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            let p = [x as u16 * 1000, y as u16 * 1000, 30000, 65535];
            for c in p {
                raw.extend_from_slice(&c.to_be_bytes());
            }
        }
    }
    let p3 = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    let mut iccp = b"ICC\0".to_vec();
    iccp.push(0);
    iccp.extend_from_slice(&zlib_stored(&p3));
    let base16 = raw_png(w, h, 16, 6, 0, &raw, &[chunk(b"iCCP", &iccp)]);
    for transfer in [cicp::TRANSFER_PQ, cicp::TRANSFER_HLG] {
        let bytes = insert_after_ihdr(&base16, &chunk(b"cICP", &[cicp::PRIMARIES_BT2020, transfer, 0, 1]));
        let info = probe("huge_hdr.png", bytes.clone());
        assert_eq!(info.bits_per_channel, 32);
        assert_eq!(info.icc_profile, None);
        let (dinfo, image) = decode_unmanaged("huge_hdr.png", bytes);
        assert_eq!(dinfo.bits_per_channel, 32);
        assert_eq!(image.format(), PixelFormat::RgbaF32);
    }
}

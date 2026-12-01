//! Real-world HDR files made at test time: PNGs with a `cICP` chunk (PQ, HLG, wide-gamut SDR),
//! 10-bit AVIFs with PQ and HLG code points (encoded with `rav1e`, put together with
//! `avif-serialize`), and Ultra HDR JPEGs with a gain map (`support/gain_map.rs`).

use iv_codec::cicp::{self, pq_inverse_eotf};
use iv_codec::{Decoded, default_registry};
use iv_core::{CancelToken, FormatId, HdrGain, ImageBuf, PixelFormat, Source};

#[path = "support/gain_map.rs"]
mod gain_map;

fn decode(name: &str, bytes: Vec<u8>) -> Decoded {
    default_registry().decode(&Source::from_bytes(name, bytes), &CancelToken::never()).unwrap()
}

fn floats(img: &ImageBuf) -> &[[f32; 4]] {
    assert_eq!(img.format(), PixelFormat::RgbaF32);
    bytemuck::cast_slice::<u8, f32>(img.data()).as_chunks::<4>().0
}

fn close(a: f32, b: f32, rel: f32) -> bool {
    (a - b).abs() <= b.abs() * rel + 1e-4
}

/// The gains an SDR screen's tone mapping leaves for an HDR one (what the viewer's pipeline
/// keeps beside the 8-bit pixels), decoded.
fn gains(img: &ImageBuf) -> Vec<f32> {
    let mut g = vec![0u16; (img.width() * img.height()) as usize];
    img.gains_into(0, &mut g, &img.tone_curve());
    g.into_iter().map(HdrGain::decode).collect()
}

// ---- PNG ----

/// A 16-bit RGBA PNG of `px`, with a `cICP` chunk of `cicp` when given.
fn png16(width: u32, px: &[[u16; 4]], cicp: Option<[u8; 4]>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, width, px.len() as u32 / width);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Sixteen);
    let mut w = enc.write_header().unwrap();
    if let Some(c) = cicp {
        w.write_chunk(png::chunk::ChunkType(*b"cICP"), &c).unwrap();
    }
    let bytes: Vec<u8> = px.as_flattened().iter().flat_map(|v| v.to_be_bytes()).collect();
    w.write_image_data(&bytes).unwrap();
    w.finish().unwrap();
    out
}

fn pq16(light: f64) -> u16 {
    (pq_inverse_eotf(light) * 65535.0).round() as u16
}

#[test]
fn a_pq_png_becomes_linear_light_with_its_highlights() {
    // SDR white (203 nits), a 1000-nit highlight, BT.2020 red at SDR white, half-transparent grey
    let white = pq16(1.0);
    let px = [
        [white, white, white, 65535],
        [pq16(1000.0 / 203.0), pq16(1000.0 / 203.0), pq16(1000.0 / 203.0), 65535],
        [white, 0, 0, 65535],
        [pq16(0.18), pq16(0.18), pq16(0.18), 32768],
    ];
    let file = png16(2, &px, Some([cicp::PRIMARIES_BT2020, cicp::TRANSFER_PQ, 0, 1]));
    let src = Source::from_bytes("hdr.png", file.clone());
    let probed = default_registry().probe(&src).unwrap();
    assert_eq!((probed.format, probed.bits_per_channel), (FormatId::Png, 32), "float output, known at probe");
    let d = decode("hdr.png", file);
    assert_eq!(d.info.bits_per_channel, 32);
    assert_eq!(d.info.icc_profile, None);
    assert!(!d.color_managed, "float light is not colour-managed again");
    let f = floats(&d.image);
    for c in 0..3 {
        assert!(close(f[0][c], 1.0, 0.002), "SDR white: {:?}", f[0]);
        assert!(close(f[1][c], 1000.0 / 203.0, 0.002), "highlight: {:?}", f[1]);
        assert!(close(f[3][c], 0.18, 0.005), "{:?}", f[3]);
    }
    assert!(close(f[3][3], 0.5, 0.001));
    // BT.2020 red in BT.709 primaries (BT.2087): out of gamut, kept as light
    assert!(close(f[2][0], 1.6605, 0.002) && close(f[2][1], -0.1246, 0.01) && close(f[2][2], -0.0182, 0.02));
    // the viewer's SDR tone mapping keeps the highlight's gain for an HDR screen
    assert!(d.image.highlight_peak() > 4.0);
    assert!(d.image.tone_curve().compresses());
    let g = gains(&d.image);
    assert!(g[1] > 4.0, "{g:?}");
    assert!(g[0] > 1.0 && g[0] < g[1], "SDR white sits under the shoulder: {g:?}");
}

#[test]
fn an_hlg_png_is_shown_as_on_the_reference_display() {
    let code = |signal: f64| (signal * 65535.0).round() as u16;
    let (w75, peak) = (code(0.75), code(1.0));
    let px = [[w75, w75, w75, 65535], [peak, peak, peak, 65535]];
    let d = decode("hlg.png", png16(2, &px, Some([cicp::PRIMARIES_BT2020, cicp::TRANSFER_HLG, 0, 1])));
    let f = floats(&d.image);
    assert!(close(f[0][1], 1.0, 0.01), "75 % HLG is SDR white: {:?}", f[0]);
    assert!(close(f[1][1], 1000.0 / 203.0, 0.005), "the full signal 1000 nits: {:?}", f[1]);
}

#[test]
fn pngs_without_hdr_code_points_decode_as_before() {
    let px = [[1000, 20000, 65535, 65535], [0, 0, 0, 65535]];
    let plain = decode("plain.png", png16(2, &px, None));
    assert_eq!((plain.image.format(), plain.info.bits_per_channel), (PixelFormat::Rgba16, 16));
    // sRGB code points change nothing
    let srgb = decode("srgb.png", png16(2, &px, Some([1, 13, 0, 1])));
    assert_eq!(srgb.image.data(), plain.image.data());
    assert_eq!(srgb.info.icc_profile, None);
    // wide-gamut SDR: a profile made from the code points, and colour management applies it
    let p3 = decode("p3.png", png16(2, &px, Some([cicp::PRIMARIES_DISPLAY_P3, 13, 0, 1])));
    assert!(p3.info.icc_profile.is_some() && p3.color_managed);
    assert_eq!(p3.image.format(), PixelFormat::Rgba16);
    assert_ne!(p3.image.data(), plain.image.data(), "Display P3 converted to sRGB");
    let p3_px: &[u16] = bytemuck::cast_slice(p3.image.data());
    assert_eq!(&p3_px[4..8], &[0, 0, 0, 65535], "black stays black");
}

// ---- AVIF ----

/// A 10-bit 4:4:4 AVIF of R'G'B' signal values `rgb` (0..1, `w` wide), YCbCr by the BT.2020
/// matrix in full range. The AV1 sequence header carries `sequence` code points (none:
/// unspecified); the container's `nclx` says (`primaries`, `transfer`, BT.2020 matrix, full).
fn avif10(w: usize, rgb: &[[f64; 3]], sequence: Option<(u8, u8)>, nclx: (u8, u8)) -> Vec<u8> {
    use rav1e::prelude::*;
    let h = rgb.len() / w;
    let (kr, kb) = (0.2627, 0.0593);
    let mut planes = [vec![], vec![], vec![]];
    for p in rgb {
        let y = kr * p[0] + (1.0 - kr - kb) * p[1] + kb * p[2];
        let cb = (p[2] - y) / (2.0 * (1.0 - kb)) + 0.5;
        let cr = (p[0] - y) / (2.0 * (1.0 - kr)) + 0.5;
        for (plane, v) in planes.iter_mut().zip([y, cb, cr]) {
            plane.extend_from_slice(&((v * 1023.0).round().clamp(0.0, 1023.0) as u16).to_le_bytes());
        }
    }
    let mut cfg = EncoderConfig::with_speed_preset(10);
    cfg.width = w;
    cfg.height = h;
    cfg.bit_depth = 10;
    cfg.chroma_sampling = ChromaSampling::Cs444;
    cfg.pixel_range = PixelRange::Full;
    cfg.still_picture = true;
    cfg.quantizer = 0;
    cfg.min_quantizer = 0;
    cfg.color_description = sequence.map(|(p, t)| ColorDescription {
        color_primaries: if p == 9 { ColorPrimaries::BT2020 } else { ColorPrimaries::BT709 },
        transfer_characteristics: if t == 16 {
            TransferCharacteristics::SMPTE2084
        } else {
            TransferCharacteristics::HLG
        },
        matrix_coefficients: MatrixCoefficients::BT2020NCL,
    });
    let mut ctx: Context<u16> = Config::new().with_encoder_config(cfg).with_threads(1).new_context().unwrap();
    let mut frame = ctx.new_frame();
    for (plane, data) in frame.planes.iter_mut().zip(&planes) {
        plane.copy_from_raw_u8(data, w * 2, 2);
    }
    ctx.send_frame(frame).unwrap();
    ctx.flush();
    let mut av1 = Vec::new();
    loop {
        match ctx.receive_packet() {
            Ok(p) => av1.extend_from_slice(&p.data),
            Err(EncoderStatus::LimitReached) => break,
            Err(EncoderStatus::Encoded | EncoderStatus::NeedMoreData) => {}
            Err(e) => panic!("{e:?}"),
        }
    }
    use avif_serialize::constants::{ColorPrimaries as P, MatrixCoefficients as M, TransferCharacteristics as T};
    let mut file = avif_serialize::Aviffy::new();
    file.set_chroma_subsampling((false, false))
        .set_seq_profile(1)
        .set_full_color_range(true)
        .set_matrix_coefficients(M::Bt2020Ncl)
        .set_color_primaries(if nclx.0 == 9 { P::Bt2020 } else { P::Bt709 })
        .set_transfer_characteristics(match nclx.1 {
            16 => T::Smpte2084,
            18 => T::Hlg,
            _ => T::Srgb,
        });
    file.to_vec(&av1, None, w as u32, h as u32, 10)
}

/// 16x8: the left half SDR white, the right half 1000 nits, with a BT.2020-red block (at SDR
/// white) in the top left corner — PQ signals.
fn pq_picture() -> Vec<[f64; 3]> {
    let (white, bright) = (pq_inverse_eotf(1.0), pq_inverse_eotf(1000.0 / 203.0));
    (0..8)
        .flat_map(|y| {
            (0..16).map(move |x| match (x, y) {
                (0..4, 0..4) => [white, 0.0, 0.0],
                (0..8, _) => [white; 3],
                _ => [bright; 3],
            })
        })
        .collect()
}

fn assert_pq_picture(d: &Decoded) {
    assert_eq!((d.image.width(), d.image.height(), d.info.bits_per_channel), (16, 8, 32));
    assert_eq!(d.info.icc_profile, None);
    let f = floats(&d.image);
    let at = |x: usize, y: usize| f[y * 16 + x];
    for c in 0..3 {
        assert!(close(at(6, 6)[c], 1.0, 0.03), "SDR white: {:?}", at(6, 6));
        assert!(close(at(13, 4)[c], 1000.0 / 203.0, 0.03), "highlight preserved: {:?}", at(13, 4));
    }
    // BT.2020 red in BT.709 primaries
    let red = at(1, 1);
    assert!(close(red[0], 1.6605, 0.05) && red[1] < -0.05 && red[2].abs() < 0.08, "{red:?}");
    assert_eq!(at(0, 0)[3], 1.0);
    assert!(d.image.highlight_peak() > 4.0);
    assert!(gains(&d.image)[4 * 16 + 13] > 4.0);
}

#[test]
fn a_10_bit_pq_avif_becomes_linear_light() {
    let file = avif10(16, &pq_picture(), Some((9, 16)), (9, 16));
    let probed = default_registry().probe(&Source::from_bytes("pq.avif", file.clone())).unwrap();
    assert_eq!(probed.bits_per_channel, 32);
    let d = decode("pq.avif", file.clone());
    assert_eq!(d.info.codec, "rav1d");
    assert_pq_picture(&d);

    // no precision is lost on the way to light: every pixel is the PQ EOTF of the AV1 decoder's
    // own (10-bit, scaled to 16) R'G'B' samples, in BT.709 primaries — not of 8-bit ones
    let Ok(avif_decode::Image::Rgb16(raw)) = avif_decode::Decoder::from_avif(&file).and_then(|d| d.to_image()) else {
        panic!("a 10-bit opaque AVIF decodes to 16-bit RGB");
    };
    let m = cicp::to_bt709(cicp::PRIMARIES_BT2020).unwrap();
    let mut off_8_bit = 0;
    for (p, f) in raw.pixels().zip(floats(&d.image)) {
        let lin = [p.r, p.g, p.b].map(|v| cicp::pq_eotf(f64::from(v) / 65535.0) as f32);
        for c in 0..3 {
            let want = m[c][0] * lin[0] + m[c][1] * lin[1] + m[c][2] * lin[2];
            assert!((f[c] - want).abs() <= want.abs() * 1e-4 + 1e-5, "{p:?}: {f:?} channel {c} vs {want}");
        }
        off_8_bit += [p.r, p.g, p.b].iter().filter(|&&v| v % 257 != 0).count();
    }
    assert!(off_8_bit > 0, "the samples hold more than 8 bits");
}

/// The container's code points win: an AV1 header that says nothing (decoded as BT.601) under
/// an `nclx` naming BT.2020 PQ gives the same picture.
#[test]
fn the_containers_code_points_take_precedence_over_the_bitstreams() {
    let d = decode("pq.avif", avif10(16, &pq_picture(), None, (9, 16)));
    assert_pq_picture(&d);
}

/// Without an `nclx`, the AV1 sequence header's code points describe the pixels.
#[test]
fn the_bitstreams_code_points_count_without_an_nclx() {
    let mut file = avif10(16, &pq_picture(), Some((9, 16)), (1, 13));
    // the container's nclx says sRGB; make it a `free` box so only the bitstream speaks
    let at = file.windows(8).position(|w| w == b"colrnclx").unwrap();
    file[at..at + 4].copy_from_slice(b"free");
    assert_pq_picture(&decode("pq.avif", file));
    // and with the nclx left saying sRGB, it is an SDR picture
    let sdr = decode("sdr.avif", avif10(16, &pq_picture(), Some((9, 16)), (1, 13)));
    assert_eq!((sdr.image.format(), sdr.info.bits_per_channel), (PixelFormat::Rgba16, 16));
}

#[test]
fn a_10_bit_hlg_avif_is_shown_as_on_the_reference_display() {
    let px: Vec<[f64; 3]> = (0..64).map(|i| if i % 8 < 4 { [0.75; 3] } else { [1.0; 3] }).collect();
    let d = decode("hlg.avif", avif10(8, &px, Some((9, 18)), (9, 18)));
    let f = floats(&d.image);
    assert!(close(f[8 + 1][1], 1.0, 0.03), "75 % is SDR white: {:?}", f[9]);
    assert!(close(f[8 + 6][1], 1000.0 / 203.0, 0.03), "{:?}", f[14]);
}

#[test]
fn ordinary_avifs_stay_integer() {
    // the existing fixtures: 8-bit sRGB and 10-bit with alpha
    for (name, format) in [("opaque.avif", PixelFormat::Rgba8), ("alpha10.avif", PixelFormat::Rgba16)] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/avif").join(name);
        let d = default_registry().decode(&Source::from_path(path), &CancelToken::never()).unwrap();
        assert_eq!(d.image.format(), format, "{name}");
        assert!(d.info.bits_per_channel <= 16);
    }
}

// ---- Ultra HDR JPEG ----

const W: u32 = 32;
const H: u32 = 16;

/// The SDR picture: mid grey on the left, near-white on the right; the gain map (half size,
/// grey): no gain on the left, full on the right.
fn base_and_map() -> (Vec<u8>, Vec<u8>) {
    let base: Vec<u8> = (0..H).flat_map(|_| (0..W).flat_map(|x| [if x < W / 2 { 100 } else { 240 }; 3])).collect();
    let map: Vec<u8> = (0..H / 2).flat_map(|_| (0..W / 2).map(|x| if x < W / 4 { 0 } else { 255 })).collect();
    (gain_map::jpeg(&base, W, H, false), gain_map::jpeg(&map, W / 2, H / 2, true))
}

fn plain_decode(jpeg: &[u8]) -> Decoded {
    decode("plain.jpg", jpeg.to_vec())
}

#[test]
fn an_ultra_hdr_jpeg_keeps_its_sdr_picture_and_gains_its_highlights() {
    let (base, map) = base_and_map();
    let map = gain_map::with_segments(&map, &[gain_map::gain_map_xmp(0.0, 2.0, 0.0, false)]);
    let file = gain_map::ultra_hdr(&base, &map, true);
    let d = decode("ultrahdr.jpg", file);
    assert_eq!(d.info.codec, "zune-jpeg");
    // the photographer's SDR picture, as a plain decode of it gives
    assert_eq!(d.image.format(), PixelFormat::Rgba8);
    assert_eq!(d.image.data(), plain_decode(&base).image.data());
    let g = d.hdr.as_ref().expect("the gain map is applied");
    assert_eq!((g.width(), g.height()), (W, H));
    let at = |x: u32, y: u32| HdrGain::decode(g.data()[(y * W + x) as usize]);
    assert!(close(at(2, 5), 1.0, 0.01), "{}", at(2, 5));
    assert!(close(at(29, 9), 4.0, 0.03), "{}", at(29, 9));
    // across the edge the half-size map is interpolated
    let edge = at(W / 2, 8);
    assert!(edge > 1.2 && edge < 3.5, "{edge}");
    // the near-white side is lit to ~3.5x SDR white
    let white = iv_core::srgb_decode(240.0 / 255.0) * 4.0;
    assert!(g.peak() >= white && g.peak() <= white * 2f32.powf(1.0 / 8.0) * 1.05, "{} vs {white}", g.peak());
}

#[test]
fn iso_metadata_and_a_jpeg_right_after_the_primary_are_enough() {
    let (base, map) = base_and_map();
    // ISO 21496-1 only (no XMP in the gain map), no MPF directory
    let map = gain_map::with_segments(&map, &[gain_map::iso_gain_map(0.0, 1.0, 1.0 / 64.0)]);
    let d = decode("iso.jpg", gain_map::ultra_hdr(&base, &map, false));
    let g = d.hdr.expect("found after the primary JPEG");
    let sdr = iv_core::srgb_decode(240.0 / 255.0);
    let want = ((sdr + 1.0 / 64.0) * 2.0 - 1.0 / 64.0) / sdr;
    assert!(close(HdrGain::decode(g.data()[(8 * W + 30) as usize]), want, 0.02));
}

/// Cameras list a large preview in the MPF directory too: the gain map is the image that has
/// gain map metadata, wherever it is listed.
#[test]
fn a_preview_listed_before_the_gain_map_is_passed_over() {
    let (base, map) = base_and_map();
    let preview = gain_map::jpeg(&[30; 16 * 8 * 3], 16, 8, false);
    let map = gain_map::with_segments(&map, &[gain_map::gain_map_xmp(0.0, 2.0, 0.0, false)]);
    let file = gain_map::multi_picture(&base, &[&preview, &map], true, map.len());
    let d = decode("camera.jpg", file);
    let g = d.hdr.expect("the gain map, not the preview");
    assert!(close(HdrGain::decode(g.data()[(9 * W + 29) as usize]), 4.0, 0.03));
    // a multi-picture JPEG with only a preview (an MPO-style camera file) has no gain map
    let mpo = gain_map::multi_picture(&base, &[&preview], true, 0);
    assert!(decode("mpo.jpg", mpo).hdr.is_none());
}

#[test]
fn odd_sizes_and_quarter_size_gain_maps_cover_the_picture() {
    let (w, h) = (37u32, 21u32);
    let base = gain_map::jpeg(&vec![200; (w * h * 3) as usize], w, h, false);
    let map = gain_map::jpeg(&[128; 10 * 6], 10, 6, true);
    let map = gain_map::with_segments(&map, &[gain_map::gain_map_xmp(0.0, 3.0, 0.0, false)]);
    let d = decode("odd.jpg", gain_map::ultra_hdr(&base, &map, true));
    let g = d.hdr.unwrap();
    assert_eq!((g.width(), g.height()), (w, h));
    // half the map's range: 1.5 stops everywhere
    for &v in g.data() {
        assert!(close(HdrGain::decode(v), 2f32.powf(1.5), 0.03), "{}", HdrGain::decode(v));
    }
}

#[test]
fn broken_or_missing_gain_maps_leave_the_sdr_jpeg() {
    let (base, map) = base_and_map();
    let sdr = plain_decode(&base);
    assert!(sdr.hdr.is_none(), "an ordinary JPEG has no gain");
    let good = gain_map::with_segments(&map, &[gain_map::gain_map_xmp(0.0, 2.0, 0.0, false)]);
    let check = |name: &str, file: Vec<u8>| {
        let d = decode(name, file);
        assert_eq!(d.image.data(), sdr.image.data(), "{name}");
        assert!(d.hdr.is_none(), "{name}");
    };
    // the gain map cut off half way
    let whole = gain_map::ultra_hdr(&base, &good, true);
    check("truncated.jpg", whole[..whole.len() - good.len() / 2].to_vec());
    // MPF pointing past the end of the file, and no JPEG after the primary
    let mut lost = gain_map::with_segments(&base, &[gain_map::mpf(base.len() + 200, 5000, 30)]);
    lost.extend_from_slice(b"not a jpeg at all");
    check("lost.jpg", lost);
    // MPF pointing into the middle of the primary JPEG
    let mut inside = gain_map::ultra_hdr(&base, &good, true);
    let at = inside.windows(4).position(|w| w == b"MPF\0").unwrap();
    let entry = at + 4 + 50 + 16 + 8; // the second image's offset
    inside[entry..entry + 4].copy_from_slice(&40u32.to_be_bytes());
    let fixed = decode("inside.jpg", inside.clone());
    // falls back to the JPEG right after the primary
    assert!(fixed.hdr.is_some());
    inside.truncate(inside.len() - good.len());
    check("inside-no-map.jpg", inside);
    // no metadata, nonsense metadata, an HDR base rendition
    check("no-meta.jpg", gain_map::ultra_hdr(&base, &map, true));
    let nonsense = gain_map::with_segments(&map, &[gain_map::gain_map_xmp(5.0, 2.0, 0.0, false)]);
    check("nonsense.jpg", gain_map::ultra_hdr(&base, &nonsense, true));
    let hdr_base = gain_map::with_segments(&map, &[gain_map::gain_map_xmp(0.0, 2.0, 0.0, true)]);
    check("hdr-base.jpg", gain_map::ultra_hdr(&base, &hdr_base, true));
    // a gain map that is not a JPEG
    let mut garbage = gain_map::ultra_hdr(&base, &good, true);
    let start = garbage.len() - good.len();
    for b in &mut garbage[start + 2..] {
        *b = 0x5a;
    }
    check("garbage.jpg", garbage);
}

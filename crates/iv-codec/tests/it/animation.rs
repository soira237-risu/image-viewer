//! Animated GIF, WebP and APNG: every frame composited, delays kept, memory counted.

use std::io::Cursor;
use std::time::Duration;

use image::codecs::gif::GifEncoder;
use image::{Delay, Frame, Rgba, RgbaImage};
use iv_codec::default_registry;
use iv_core::{CancelToken, Source};

const W: u32 = 8;
const H: u32 = 6;

/// Three solid frames: red, green, blue.
fn colours() -> [[u8; 4]; 3] {
    [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]]
}

fn solid(c: [u8; 4]) -> RgbaImage {
    RgbaImage::from_pixel(W, H, Rgba(c))
}

fn gif(delays_ms: [u32; 3]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut out);
        enc.set_repeat(image::codecs::gif::Repeat::Infinite).unwrap();
        for (c, ms) in colours().into_iter().zip(delays_ms) {
            enc.encode_frame(Frame::from_parts(solid(c), 0, 0, Delay::from_numer_denom_ms(ms, 1))).unwrap();
        }
    }
    out
}

fn apng(delays_ms: [u16; 3]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, W, H);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_animated(3, 0).unwrap();
        let mut writer = enc.write_header().unwrap();
        for (c, ms) in colours().into_iter().zip(delays_ms) {
            writer.set_frame_delay(ms, 1000).unwrap();
            writer.write_image_data(solid(c).as_raw()).unwrap();
        }
        writer.finish().unwrap();
    }
    out
}

fn le24(v: u32) -> [u8; 3] {
    let b = v.to_le_bytes();
    [b[0], b[1], b[2]]
}

fn chunk(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut c = tag.to_vec();
    c.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    c.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        c.push(0);
    }
    c
}

/// The image chunks of a simple WebP (without its RIFF header or a VP8X chunk).
fn webp_image_chunks(simple: &[u8]) -> Vec<u8> {
    let mut image = Vec::new();
    let mut pos = 12;
    while pos + 8 <= simple.len() {
        let len = u32::from_le_bytes(simple[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let end = pos + 8 + len + (len & 1);
        if &simple[pos..pos + 4] != b"VP8X" {
            image.extend_from_slice(&simple[pos..end.min(simple.len())]);
        }
        pos = end;
    }
    image
}

/// Animated WebP assembled by hand: each frame is a lossless still, wrapped in an ANMF chunk
/// (WebP container spec), with VP8X + ANIM headers and optional ICC profile.
fn webp_animation_with(frames: &[RgbaImage], delays_ms: &[u32], icc: Option<&[u8]>) -> Vec<u8> {
    let mut body = b"WEBP".to_vec();
    let mut flags = 0x02 | 0x10; // animation + alpha
    if icc.is_some() {
        flags |= 0x20; // ICC profile
    }
    let mut vp8x = vec![flags, 0, 0, 0];
    vp8x.extend_from_slice(&le24(W - 1));
    vp8x.extend_from_slice(&le24(H - 1));
    body.extend(chunk(b"VP8X", &vp8x));
    if let Some(icc) = icc {
        body.extend(chunk(b"ICCP", icc));
    }
    body.extend(chunk(b"ANIM", &[0, 0, 0, 0, 0, 0])); // background, loop forever
    for (frame, ms) in frames.iter().zip(delays_ms) {
        let still = webp::Encoder::from_rgba(frame.as_raw(), W, H).encode_lossless().to_vec();
        let mut anmf = Vec::new();
        anmf.extend_from_slice(&le24(0)); // x / 2
        anmf.extend_from_slice(&le24(0)); // y / 2
        anmf.extend_from_slice(&le24(W - 1));
        anmf.extend_from_slice(&le24(H - 1));
        anmf.extend_from_slice(&le24(*ms));
        anmf.push(0b10); // no blending, no disposal
        anmf.extend_from_slice(&webp_image_chunks(&still));
        body.extend(chunk(b"ANMF", &anmf));
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend(body);
    out
}

fn webp_animation(delays_ms: [u32; 3]) -> Vec<u8> {
    let frames: Vec<_> = colours().into_iter().map(solid).collect();
    webp_animation_with(&frames, &delays_ms, None)
}

fn check(name: &str, bytes: Vec<u8>, expected_ms: [u64; 3]) {
    let d = default_registry().decode(&Source::from_bytes(name, bytes), &CancelToken::never()).unwrap();
    let anim = d.animation.as_ref().unwrap_or_else(|| panic!("{name}: not animated"));
    assert_eq!(anim.frames.len(), 3, "{name}");
    assert_eq!(d.info.frame_count, Some(3), "{name}");
    for (i, (frame, colour)) in anim.frames.iter().zip(colours()).enumerate() {
        assert_eq!((frame.image.width(), frame.image.height()), (W, H), "{name} frame {i}");
        assert_eq!(&frame.image.data()[..4], &colour, "{name} frame {i}");
        assert_eq!(frame.delay, Duration::from_millis(expected_ms[i]), "{name} frame {i}");
    }
    assert_eq!(d.image.data(), anim.frames[0].image.data(), "{name}: first frame is the still image");
    assert_eq!(d.memory_size(), 3 * (W * H * 4) as usize, "{name}: every frame counted once");
}

#[test]
fn animated_gif() {
    // a 0 ms delay plays at 100 ms, as in browsers
    check("a.gif", gif([50, 0, 200]), [50, 100, 200]);
}

#[test]
fn animated_png() {
    check("a.png", apng([40, 80, 120]), [40, 80, 120]);
}

#[test]
fn animated_webp() {
    check("a.webp", webp_animation([30, 60, 90]), [30, 60, 90]);
}

#[test]
fn single_frame_gif_is_a_still_image() {
    let mut out = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut out);
        enc.encode_frame(Frame::new(solid([1, 2, 3, 255]))).unwrap();
    }
    let d = default_registry().decode(&Source::from_bytes("one.gif", out), &CancelToken::never()).unwrap();
    assert!(d.animation.is_none());
    assert_eq!(d.info.frame_count, Some(1));
}

/// GIF with a partial first frame at an offset and transparent pixels, plus two more frames.
/// Encoded at 4x3 with `image`'s encoder, then the logical screen is widened to 8x6 and frame 0
/// offset to (2, 1) in the raw container.
fn gif_offset_alpha() -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut out);
        enc.set_repeat(image::codecs::gif::Repeat::Infinite).unwrap();
        for i in 0..3 {
            let frame = RgbaImage::from_fn(4, 3, |x, y| {
                if i == 0 && (x + y) % 2 == 0 {
                    Rgba([220, 40, 20, 0])
                } else if i == 0 {
                    Rgba([220, 40, 20, 255])
                } else if i == 1 {
                    Rgba([20, 180, 60, 0])
                } else {
                    Rgba([30, 60, 200, 255])
                }
            });
            enc.encode_frame(Frame::from_parts(frame, 0, 0, Delay::from_numer_denom_ms(50, 1))).unwrap();
        }
    }
    out[6..8].copy_from_slice(&8u16.to_le_bytes());
    out[8..10].copy_from_slice(&6u16.to_le_bytes());
    let mut pos = 13usize;
    let packed = out[10];
    if packed & 0x80 != 0 {
        pos += 3 * (1 << ((packed & 0x07) + 1));
    }
    loop {
        match out[pos] {
            0x21 => {
                pos += 2;
                loop {
                    let len = out[pos] as usize;
                    pos += 1;
                    if len == 0 {
                        break;
                    }
                    pos += len;
                }
            }
            0x2C => break,
            other => panic!("unexpected GIF block {other:#x} at {pos}"),
        }
    }
    out[pos + 1..pos + 3].copy_from_slice(&2u16.to_le_bytes());
    out[pos + 3..pos + 5].copy_from_slice(&1u16.to_le_bytes());
    out
}

fn apng_with_default_image() -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, W, H);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_animated(3, 0).unwrap();
        enc.set_sep_def_img(true).unwrap();
        let mut writer = enc.write_header().unwrap();
        // default image, not part of the animation
        writer.write_image_data(solid([255, 0, 255, 255]).as_raw()).unwrap();
        for (c, ms) in colours().into_iter().zip([40u16, 80, 120]) {
            writer.set_frame_delay(ms, 1000).unwrap();
            writer.write_image_data(solid(c).as_raw()).unwrap();
        }
        writer.finish().unwrap();
    }
    out
}

/// One-frame APNG (an `acTL` with `num_frames = 1`).
fn apng_single() -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, W, H);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_animated(1, 0).unwrap();
        let mut writer = enc.write_header().unwrap();
        writer.set_frame_delay(100, 1000).unwrap();
        writer.write_image_data(solid(colours()[0]).as_raw()).unwrap();
        writer.finish().unwrap();
    }
    out
}

fn apng_over_limit() -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, W, H);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        // 8x6 RGBA is 192 bytes a frame; 3,000,000 declared frames exceed the 512 MiB limit
        enc.set_animated(3_000_000, 0).unwrap();
        let mut writer = enc.write_header().unwrap();
        writer.set_frame_delay(50, 1000).unwrap();
        writer.write_image_data(solid(colours()[1]).as_raw()).unwrap();
        writer.finish().unwrap();
    }
    out
}

fn assert_first_frame(name: &str, bytes: &[u8], frames: usize) {
    let reg = default_registry();
    let src = Source::from_bytes(name, bytes.to_vec());
    let full = reg.decode_unmanaged(&src, &CancelToken::never()).unwrap();
    let first = reg.decode_unmanaged_first_frame(&src, &CancelToken::never()).unwrap();
    assert!(first.decoded.animation.is_none(), "{name}: first-frame decode holds no animation");
    assert_eq!(first.decoded.image.data(), full.image.data(), "{name}: frame 0 matches full decode");
    if let Some(anim) = &full.animation {
        assert_eq!(first.decoded.image.data(), anim.frames[0].image.data(), "{name}: animation frame 0");
    }
    assert_eq!(first.decoded.info.frame_count, Some(frames as u32), "{name}: frame count");
    assert_eq!(full.info.frame_count, Some(frames as u32), "{name}: full decode frame count");
    assert_eq!(first.dropped_frames, frames.saturating_sub(1), "{name}: dropped frames");
    assert_eq!(first.decoded.info.icc_profile, full.info.icc_profile, "{name}: ICC profile");
    assert_eq!(first.decoded.info.has_alpha, full.info.has_alpha, "{name}: alpha flag");
}

#[test]
fn first_frame_decode_matches_full_decode_pixel_for_pixel() {
    assert_first_frame("a.gif", &gif([50, 100, 150]), 3);
    let offset = gif_offset_alpha();
    assert_first_frame("offset.gif", &offset, 3);
    let full = default_registry().decode(&Source::from_bytes("offset.gif", offset), &CancelToken::never()).unwrap();
    let pixels = full.image.data();
    assert_eq!(pixels[..4], [0, 0, 0, 0], "outside the partial frame is transparent");
    assert_eq!(pixels[(8 + 2) * 4 + 3], 0, "transparent pixel inside the frame");
    assert_eq!(pixels[(8 + 3) * 4..(8 + 3) * 4 + 4], [220, 40, 20, 255], "opaque pixel inside");

    assert_first_frame("a.webp", &webp_animation([30, 60, 90]), 3);

    let icc = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    let half = RgbaImage::from_fn(W, H, |x, y| {
        if x < W / 2 {
            Rgba([220, 40, 20, 255])
        } else if y < H / 2 {
            Rgba([0, 0, 0, 0])
        } else {
            Rgba([20, 80, 220, 128])
        }
    });
    let frames = [half, solid(colours()[1]), solid(colours()[2])];
    let bytes = webp_animation_with(&frames, &[30, 60, 90], Some(&icc));
    assert_first_frame("alpha-icc.webp", &bytes, 3);
    let reg = default_registry();
    let src = Source::from_bytes("alpha-icc.webp", bytes);
    let full = reg.decode(&src, &CancelToken::never()).unwrap();
    let first = reg.decode_first_frame(&src, &CancelToken::never()).unwrap();
    assert_eq!(first.decoded.image.data(), full.image.data(), "colour-managed frame 0 matches");
    assert_eq!(first.decoded.color_managed, full.color_managed);
    assert_eq!(full.info.icc_profile.as_deref(), Some(icc.as_slice()));
    assert!(full.image.data().as_chunks::<4>().0.iter().any(|p| p[3] < 255), "alpha preserved");

    assert_first_frame("a.png", &apng([40, 80, 120]), 3);
    assert_first_frame("default-thumb.png", &apng_with_default_image(), 3);
    let full = default_registry()
        .decode(&Source::from_bytes("default-thumb.png", apng_with_default_image()), &CancelToken::never())
        .unwrap();
    assert_eq!(&full.animation.as_ref().unwrap().frames[0].image.data()[..4], &colours()[0]);
}

/// An APNG of one frame whose default image is not part of the animation: the frame is what is
/// shown, by the full decode and by the first-frame decode, though its header count is 1.
#[test]
fn a_single_apng_frame_wins_over_its_separate_default_image() {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, W, H);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_animated(1, 0).unwrap();
        enc.set_sep_def_img(true).unwrap();
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(solid([255, 0, 255, 255]).as_raw()).unwrap();
        writer.write_image_data(solid(colours()[1]).as_raw()).unwrap();
        writer.finish().unwrap();
    }
    assert_first_frame("one-with-default.png", &out, 1);
    let src = Source::from_bytes("one-with-default.png", out);
    let decoded = default_registry().decode_unmanaged(&src, &CancelToken::never()).unwrap();
    assert_eq!(&decoded.image.data()[..4], &colours()[1]);
}

#[test]
fn single_frame_containers_report_no_dropped_frames() {
    let mut one_gif = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut one_gif);
        enc.encode_frame(Frame::new(solid([1, 2, 3, 255]))).unwrap();
    }
    assert_first_frame("one.gif", &one_gif, 1);
    let one_webp = webp::Encoder::from_rgba(solid([1, 2, 3, 255]).as_raw(), W, H).encode_lossless().to_vec();
    assert_first_frame("one.webp", &one_webp, 1);
    assert_first_frame("one.png", &apng_single(), 1);
    let mut still_png = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(solid([1, 2, 3, 255])).write_to(&mut still_png, image::ImageFormat::Png).unwrap();
    assert_first_frame("still.png", &still_png.into_inner(), 1);
}

#[test]
fn truncated_and_corrupt_animations_stop_cleanly() {
    let cases: [(&str, Vec<u8>); 3] =
        [("a.gif", gif([50, 100, 150])), ("a.webp", webp_animation([30, 60, 90])), ("a.png", apng([40, 80, 120]))];
    let reg = default_registry();
    for (name, bytes) in cases {
        for cut in [0, 1, 6, 12, 13, bytes.len() / 4, bytes.len() / 2, bytes.len() - 1] {
            let cut = cut.min(bytes.len());
            let src = Source::from_bytes(name, bytes[..cut].to_vec());
            let _ = reg.decode_unmanaged_first_frame(&src, &CancelToken::never());
        }
        let mut corrupt = bytes.clone();
        let start = corrupt.len() / 3;
        for b in corrupt.iter_mut().skip(start).take(32) {
            *b = 0xff;
        }
        let src = Source::from_bytes(name, corrupt);
        let _ = reg.decode_unmanaged_first_frame(&src, &CancelToken::never());
    }
}

fn still_webp() -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(solid(colours()[0])).write_to(&mut out, image::ImageFormat::WebP).unwrap();
    out.into_inner()
}

fn still_png() -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(solid(colours()[0])).write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

/// Sets the `num_frames` field of the first `acTL` chunk in `png`.
fn with_actl_frames(mut png: Vec<u8>, frames: u32) -> Vec<u8> {
    let at = png.windows(4).position(|w| w == b"acTL").expect("acTL chunk");
    png[at + 4..at + 8].copy_from_slice(&frames.to_be_bytes());
    png
}

/// Same, with a valid CRC so the header scan keeps the declared count.
fn with_actl_frames_valid(mut png: Vec<u8>, frames: u32) -> Vec<u8> {
    let at = png.windows(4).position(|w| w == b"acTL").expect("acTL chunk");
    png[at + 4..at + 8].copy_from_slice(&frames.to_be_bytes());
    let mut h = crc32fast::Hasher::new();
    h.update(b"acTL");
    h.update(&png[at + 4..at + 12]);
    png[at + 12..at + 16].copy_from_slice(&h.finalize().to_be_bytes());
    png
}

#[test]
fn probe_counts_animation_frames_without_decoding() {
    let reg = default_registry();
    let cases: [(&str, Vec<u8>); 3] =
        [("a.gif", gif([50, 60, 70])), ("a.png", apng([40, 80, 120])), ("a.webp", webp_animation([30, 60, 90]))];
    for (name, bytes) in cases {
        let src = Source::from_bytes(name, bytes);
        let probed = reg.probe(&src).unwrap();
        assert_eq!(probed.frame_count, Some(3), "{name}: header count");
        let preview = reg.preview(&src, 1920, &CancelToken::never()).unwrap().expect("first frame preview");
        assert_eq!((preview.width(), preview.height()), (W, H), "{name}");
        let d = reg.decode_unmanaged(&src, &CancelToken::never()).unwrap();
        let first = &d.animation.as_ref().unwrap().frames[0].image;
        assert_eq!(preview.data(), first.data(), "{name}: preview is frame 0 bit for bit");
        assert_eq!(d.info.frame_count, Some(3), "{name}");
    }
}

#[test]
fn still_images_have_no_animation_preview() {
    let reg = default_registry();
    let mut one_gif = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut one_gif);
        enc.encode_frame(Frame::new(solid([1, 2, 3, 255]))).unwrap();
    }
    let cases: [(&str, Vec<u8>); 4] =
        [("one.gif", one_gif), ("one.png", apng_single()), ("one.webp", still_webp()), ("a.png", still_png())];
    for (name, bytes) in cases {
        let src = Source::from_bytes(name, bytes);
        let probed = reg.probe(&src).unwrap();
        assert_eq!(probed.frame_count, Some(1), "{name}");
        assert!(reg.preview(&src, 1920, &CancelToken::never()).unwrap().is_none(), "{name}: no preview");
    }
}

#[test]
fn an_animation_over_the_size_limit_keeps_the_still_fallback_behavior() {
    let src = Source::from_bytes("huge.png", apng_over_limit());
    let first = default_registry().decode_unmanaged_first_frame(&src, &CancelToken::never()).unwrap();
    assert!(first.decoded.animation.is_none());
    assert_eq!(first.decoded.info.frame_count, None, "over-limit frame count stays unknown");
    assert_eq!(first.dropped_frames, 0, "no dropped frames are reported for the still fallback");
    assert_eq!(&first.decoded.image.data()[..4], &colours()[1], "still fallback decodes frame 0");
}

/// An APNG whose acTL declares far more frames than the file holds stays an error on full
/// decode (the frame iterator asks for the missing frames), not a still image, even though the
/// declared count is over the cap.
#[test]
fn declared_over_cap_apng_with_missing_frames_keeps_the_error() {
    let bytes = with_actl_frames_valid(apng([40, 80, 120]), 50_000_000);
    let reg = default_registry();
    let src = Source::from_bytes("short.png", bytes.clone());
    assert_eq!(reg.probe(&src).unwrap().frame_count, None);
    assert!(reg.decode(&src, &CancelToken::never()).is_err());
    let first = reg.decode_unmanaged_first_frame(&src, &CancelToken::never()).unwrap();
    assert!(first.decoded.animation.is_none());
    assert_eq!(first.decoded.info.frame_count, None);
    assert_eq!(&first.decoded.image.data()[..4], &colours()[0]);

    // Cut at several lengths before the declared frames exist: still an error, never a shortcut
    // to a successful still decode.
    for cut in [0, 8, 33, 40, 60, bytes.len() / 2, bytes.len() - 1, bytes.len()] {
        let cut = cut.min(bytes.len());
        let src = Source::from_bytes("cut.png", bytes[..cut].to_vec());
        assert!(reg.decode(&src, &CancelToken::never()).is_err(), "cut {cut}");
    }
}

#[test]
fn an_animation_over_the_cap_has_no_count_or_preview() {
    let reg = default_registry();
    // the frame count is not covered by the chunk's checksum: no valid acTL, so a still image
    let broken = with_actl_frames(apng([40, 80, 120]), u32::MAX);
    let src = Source::from_bytes("broken.png", broken);
    assert_eq!(reg.probe(&src).unwrap().frame_count, Some(1));
    let first = reg.decode_unmanaged_first_frame(&src, &CancelToken::never()).unwrap();
    assert_eq!((first.decoded.info.frame_count, first.dropped_frames), (Some(1), 0));

    let src = Source::from_bytes("huge.png", apng_over_limit());
    assert_eq!(reg.probe(&src).unwrap().frame_count, None, "over MAX_ANIMATION_BYTES");
    assert!(reg.preview(&src, 1920, &CancelToken::never()).unwrap().is_none());
    // decode still terminates (and does not panic) on the absurd header
    let _ = reg.decode(&src, &CancelToken::never());
}

#[test]
fn truncated_and_corrupt_animations_are_safe() {
    let reg = default_registry();
    let files = [gif([50, 60, 70]), apng([40, 80, 120]), webp_animation([30, 60, 90])];
    for full in files {
        for len in 0..=full.len() {
            let src = Source::from_bytes("cut", full[..len].to_vec());
            let _ = reg.probe(&src);
            let _ = reg.preview(&src, 1920, &CancelToken::never());
            let _ = reg.decode(&src, &CancelToken::never());
        }
    }
    // hostile chunk / block lengths must not loop or panic either
    let mut bad_gif = gif([50, 60, 70]);
    let last = bad_gif.len() - 2;
    bad_gif[last] = 0xff;
    let mut bad_webp = webp_animation([30, 60, 90]);
    let anmf = bad_webp.windows(4).position(|w| w == b"ANMF").unwrap();
    bad_webp[anmf + 4..anmf + 8].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut bad_png = apng([40, 80, 120]);
    bad_png[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
    for bytes in [bad_gif, bad_webp, bad_png] {
        let src = Source::from_bytes("bad", bytes);
        let _ = reg.probe(&src);
        let _ = reg.preview(&src, 1920, &CancelToken::never());
        let _ = reg.decode(&src, &CancelToken::never());
    }
}

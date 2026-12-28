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

/// Animated WebP assembled by hand: each frame is a lossless still from `image-webp`, wrapped in
/// an ANMF chunk (WebP container spec), with VP8X + ANIM headers.
fn webp_animation(delays_ms: [u32; 3]) -> Vec<u8> {
    let mut body = b"WEBP".to_vec();
    let mut vp8x = vec![0x02 | 0x10, 0, 0, 0]; // animation + alpha flags
    vp8x.extend_from_slice(&le24(W - 1));
    vp8x.extend_from_slice(&le24(H - 1));
    body.extend(chunk(b"VP8X", &vp8x));
    body.extend(chunk(b"ANIM", &[0, 0, 0, 0, 0, 0])); // background, loop forever
    for (c, ms) in colours().into_iter().zip(delays_ms) {
        let mut still = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(solid(c)).write_to(&mut still, image::ImageFormat::WebP).unwrap();
        let still = still.into_inner();
        let mut anmf = Vec::new();
        anmf.extend_from_slice(&le24(0)); // x / 2
        anmf.extend_from_slice(&le24(0)); // y / 2
        anmf.extend_from_slice(&le24(W - 1));
        anmf.extend_from_slice(&le24(H - 1));
        anmf.extend_from_slice(&le24(ms));
        anmf.push(0b10); // no blending, no disposal
        anmf.extend_from_slice(&still[12..]); // the VP8L chunk, after "RIFF....WEBP"
        body.extend(chunk(b"ANMF", &anmf));
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend(body);
    out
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
fn an_animation_over_the_cap_has_no_count_or_preview() {
    let reg = default_registry();
    let huge = with_actl_frames(apng([40, 80, 120]), u32::MAX);
    let src = Source::from_bytes("huge.png", huge);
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

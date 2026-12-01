//! ICC colour management against a known reference: sRGB pure red is Display P3 (234, 51, 35),
//! so a P3-tagged pixel of that value must come out as sRGB (255, 0, 0), and an sRGB red shown on
//! a Display P3 monitor must become (234, 51, 35).

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use iv_codec::color::{image_to_display, image_to_srgb};
use iv_codec::{DisplayProfile, default_registry};
use iv_core::{CancelToken, ImageBuf, PixelFormat, Source};
use moxcms::{ColorProfile, Layout, TransformOptions};

fn png_with_profile(px: [u8; 3], icc: Option<Vec<u8>>) -> Vec<u8> {
    let data: Vec<u8> = std::iter::repeat_n(px, 4).flatten().collect();
    let mut out = Vec::new();
    let mut enc = PngEncoder::new(&mut out);
    if let Some(icc) = icc {
        enc.set_icc_profile(icc).unwrap();
    }
    enc.write_image(&data, 2, 2, ExtendedColorType::Rgb8).unwrap();
    out
}

fn p3() -> Vec<u8> {
    ColorProfile::new_display_p3().encode().unwrap()
}

fn decode_px(bytes: Vec<u8>) -> ([u8; 4], bool) {
    let d = default_registry().decode(&Source::from_bytes("a.png", bytes), &CancelToken::never()).unwrap();
    assert_eq!(d.image.format(), PixelFormat::Rgba8);
    (d.image.data()[..4].try_into().unwrap(), d.color_managed)
}

fn near(a: [u8; 4], b: [u8; 4], tol: i32) -> bool {
    a.iter().zip(b).all(|(x, y)| (*x as i32 - y as i32).abs() <= tol)
}

#[test]
fn display_p3_is_converted_to_srgb() {
    let (px, managed) = decode_px(png_with_profile([234, 51, 35], Some(p3())));
    assert!(managed);
    assert!(near(px, [255, 0, 0, 255], 4), "P3 (234,51,35) should be sRGB red, got {px:?}");
}

#[test]
fn neutral_grey_stays_neutral() {
    // P3 and sRGB share white point and transfer curve
    let (px, _) = decode_px(png_with_profile([128, 128, 128], Some(p3())));
    assert!(near(px, [128, 128, 128, 255], 2), "{px:?}");
}

#[test]
fn srgb_tagged_and_untagged_pixels_are_unchanged() {
    let srgb = ColorProfile::new_srgb().encode().unwrap();
    let (tagged, managed) = decode_px(png_with_profile([200, 100, 50], Some(srgb)));
    assert!(managed);
    assert!(near(tagged, [200, 100, 50, 255], 1), "{tagged:?}");

    let (untagged, managed) = decode_px(png_with_profile([200, 100, 50], None));
    assert!(!managed);
    assert_eq!(untagged, [200, 100, 50, 255]);
}

#[test]
fn sixteen_bit_pixels_are_converted_too() {
    let v = |c: u8| c as u16 * 257;
    let data: Vec<u16> = std::iter::repeat_n([v(234), v(51), v(35)], 4).flatten().collect();
    let mut out = Vec::new();
    let mut enc = PngEncoder::new(&mut out);
    enc.set_icc_profile(p3()).unwrap();
    enc.write_image(bytemuck::cast_slice(&data), 2, 2, ExtendedColorType::Rgb16).unwrap();
    let d = default_registry().decode(&Source::from_bytes("a.png", out), &CancelToken::never()).unwrap();
    assert_eq!(d.image.format(), PixelFormat::Rgba16);
    let px: &[u16] = bytemuck::cast_slice(d.image.data());
    let px8 = [px[0], px[1], px[2], px[3]].map(|c| (c / 257) as u8);
    assert!(near(px8, [255, 0, 0, 255], 4), "{px8:?}");
}

// --- the monitor's colour space (`DisplayProfile`, `to_display`) -------------------------------

fn monitor(profile: ColorProfile) -> DisplayProfile {
    DisplayProfile::from_icc(&profile.encode().unwrap()).expect("a usable monitor profile")
}

/// The first pixel of the PNG `bytes` decoded for the monitor `display`.
fn decode_for(bytes: Vec<u8>, display: Option<&DisplayProfile>) -> ([u8; 4], bool) {
    let d = default_registry()
        .decode_for_display(&Source::from_bytes("a.png", bytes), &CancelToken::never(), display)
        .unwrap();
    assert_eq!(d.image.format(), PixelFormat::Rgba8);
    (d.image.data()[..4].try_into().unwrap(), d.color_managed)
}

/// `px` (opaque RGB) through moxcms from `src` to `dst` in one 8-bit step.
fn reference(px: [u8; 3], src: &ColorProfile, dst: &ColorProfile) -> [u8; 4] {
    let t = src.create_transform_8bit(Layout::Rgba, dst, Layout::Rgba, TransformOptions::default()).unwrap();
    let mut out = [0u8; 4];
    t.transform(&[px[0], px[1], px[2], 255], &mut out).unwrap();
    out
}

#[test]
fn monitor_profiles_are_told_apart_from_srgb() {
    assert!(monitor(ColorProfile::new_srgb()).is_srgb());
    assert!(!monitor(ColorProfile::new_display_p3()).is_srgb());
    assert!(!monitor(ColorProfile::new_adobe_rgb()).is_srgb());
    let p3_monitor = monitor(ColorProfile::new_display_p3());
    assert_eq!(p3_monitor.icc(), p3().as_slice());
}

#[test]
fn a_display_p3_photo_on_a_display_p3_monitor_keeps_its_full_gamut() {
    let target = monitor(ColorProfile::new_display_p3());
    // P3 pure red is far outside sRGB: converting through sRGB would clip it
    let (px, managed) = decode_for(png_with_profile([255, 0, 0], Some(p3())), Some(&target));
    assert!(managed);
    assert_eq!(px, [255, 0, 0, 255], "passed through untouched, not clipped to sRGB");
    let (px, _) = decode_for(png_with_profile([12, 250, 40], Some(p3())), Some(&target));
    assert_eq!(px, [12, 250, 40, 255]);
}

#[test]
fn an_untagged_photo_is_narrowed_for_a_display_p3_monitor() {
    let target = monitor(ColorProfile::new_display_p3());
    // sRGB red is P3 (234, 51, 35): shown raw it would be P3's far more saturated red
    let (px, managed) = decode_for(png_with_profile([255, 0, 0], None), Some(&target));
    assert!(managed, "untagged pixels are taken as sRGB and converted");
    assert!(near(px, [234, 51, 35, 255], 3), "{px:?}");
    // so is an sRGB-tagged one
    let srgb = ColorProfile::new_srgb().encode().unwrap();
    let (tagged, _) = decode_for(png_with_profile([255, 0, 0], Some(srgb)), Some(&target));
    assert!(near(tagged, px, 1), "{tagged:?} vs {px:?}");
    // neutral grey stays where it is (same white point and curve)
    let (grey, _) = decode_for(png_with_profile([128, 128, 128], None), Some(&target));
    assert!(near(grey, [128, 128, 128, 255], 2), "{grey:?}");
}

#[test]
fn a_display_p3_photo_goes_to_an_adobe_rgb_monitor_in_one_step() {
    let target = monitor(ColorProfile::new_adobe_rgb());
    let (p3_profile, adobe, srgb) =
        (ColorProfile::new_display_p3(), ColorProfile::new_adobe_rgb(), ColorProfile::new_srgb());
    // P3 green: outside sRGB, and Adobe RGB reaches further towards it
    let colour = [0, 255, 0];
    let (px, managed) = decode_for(png_with_profile(colour, Some(p3())), Some(&target));
    assert!(managed);
    let direct = reference(colour, &p3_profile, &adobe);
    assert!(near(px, direct, 1), "{px:?} vs one step {direct:?}");
    // through sRGB on the way, the green would have been clipped to sRGB's first
    let clipped = reference(colour, &p3_profile, &srgb);
    let via_srgb = reference([clipped[0], clipped[1], clipped[2]], &srgb, &adobe);
    assert!(!near(px, via_srgb, 8), "{px:?} should keep more than sRGB's green {via_srgb:?}");
}

#[test]
fn sixteen_bit_pixels_are_converted_for_the_monitor_too() {
    let v = |c: u8| c as u16 * 257;
    let data: Vec<u16> = std::iter::repeat_n([v(255), v(0), v(0)], 4).flatten().collect();
    let mut out = Vec::new();
    PngEncoder::new(&mut out).write_image(bytemuck::cast_slice(&data), 2, 2, ExtendedColorType::Rgb16).unwrap();
    let target = monitor(ColorProfile::new_display_p3());
    let d = default_registry()
        .decode_for_display(&Source::from_bytes("a.png", out), &CancelToken::never(), Some(&target))
        .unwrap();
    assert_eq!(d.image.format(), PixelFormat::Rgba16);
    let px: &[u16] = bytemuck::cast_slice(d.image.data());
    let px8 = [px[0], px[1], px[2], px[3]].map(|c| (c / 257) as u8);
    assert!(near(px8, [234, 51, 35, 255], 3), "{px8:?}");
}

#[test]
fn unusable_monitor_profiles_mean_srgb() {
    assert!(DisplayProfile::from_icc(b"").is_none());
    assert!(DisplayProfile::from_icc(b"definitely not an ICC profile, just some bytes of text").is_none());
    let mut cut = ColorProfile::new_display_p3().encode().unwrap();
    cut.truncate(cut.len() / 3);
    assert!(DisplayProfile::from_icc(&cut).is_none(), "truncated");
    // a grey profile describes no monitor's colours
    let grey = ColorProfile::new_gray_with_gamma(2.2).encode().unwrap();
    assert!(DisplayProfile::from_icc(&grey).is_none());

    // no target, or an sRGB one: exactly the sRGB decode
    let file = || png_with_profile([234, 51, 35], Some(p3()));
    let srgb_monitor = monitor(ColorProfile::new_srgb());
    let plain = decode_px(file());
    assert_eq!(decode_for(file(), None), plain);
    assert_eq!(decode_for(file(), Some(&srgb_monitor)), plain);
    let untagged = || png_with_profile([200, 100, 50], None);
    assert_eq!(decode_for(untagged(), Some(&srgb_monitor)), ([200, 100, 50, 255], false));
}

#[test]
fn saving_and_previews_stay_out_of_the_monitor_profile() {
    let img = ImageBuf::new(1, 1, PixelFormat::Rgba8, vec![234, 51, 35, 255]).unwrap();
    // converting for a file that cannot hold the profile is always to sRGB
    let srgb = image_to_srgb(&img, &p3()).unwrap().expect("P3 is not sRGB");
    assert!(near(srgb.data().try_into().unwrap(), [255, 0, 0, 255], 4), "{:?}", srgb.data());
    // the plain decode (thumbnails, `iv`) is sRGB whatever monitors exist
    assert!(near(decode_px(png_with_profile([234, 51, 35], Some(p3()))).0, [255, 0, 0, 255], 4));

    // a preview of an untagged image, for a P3 monitor and for none
    let red = ImageBuf::new(1, 1, PixelFormat::Rgba8, vec![255, 0, 0, 255]).unwrap();
    let target = monitor(ColorProfile::new_display_p3());
    let shown = image_to_display(red.clone(), None, Some(&target));
    assert!(near(shown.data().try_into().unwrap(), [234, 51, 35, 255], 3), "{:?}", shown.data());
    let same = image_to_display(red.clone(), None, None);
    assert_eq!(same.data().as_ptr(), red.data().as_ptr(), "no monitor profile: untouched");
    let p3_red = image_to_display(red.clone(), Some(&p3()), Some(&target));
    assert_eq!(p3_red.data().as_ptr(), red.data().as_ptr(), "already in the monitor's space");
}

//! Builds gain map JPEGs as phones write them (Ultra HDR, ISO 21496-1): an SDR JPEG whose
//! `APP1` XMP names the gain map and whose `APP2` MPF directory locates it, followed by the gain
//! map JPEG carrying its metadata as XMP `hdrgm:` properties and/or ISO 21496-1 binary.
//!
//! Shared by the `iv-codec` and `iv-pipeline` tests (`#[path]`), so not every item is used by both.
#![allow(dead_code)]

use image::ExtendedColorType;
use image::codecs::jpeg::JpegEncoder;

/// A JPEG of `pixels` (RGB, or grey when `grey`), at quality 100.
pub fn jpeg(pixels: &[u8], width: u32, height: u32, grey: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let color = if grey { ExtendedColorType::L8 } else { ExtendedColorType::Rgb8 };
    JpegEncoder::new_with_quality(&mut out, 100).encode(pixels, width, height, color).unwrap();
    out
}

/// A marker segment.
pub fn segment(marker: u8, payload: &[u8]) -> Vec<u8> {
    let mut s = vec![0xff, marker];
    s.extend_from_slice(&u16::try_from(payload.len() + 2).unwrap().to_be_bytes());
    s.extend_from_slice(payload);
    s
}

/// `jpeg` with `segments` right after its SOI.
pub fn with_segments(jpeg: &[u8], segments: &[Vec<u8>]) -> Vec<u8> {
    assert_eq!(&jpeg[..2], &[0xff, 0xd8]);
    [&jpeg[..2], &segments.concat(), &jpeg[2..]].concat()
}

fn xmp(body: &str) -> Vec<u8> {
    let packet = format!(
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">{body}</rdf:RDF></x:xmpmeta>"#
    );
    segment(0xe1, &[b"http://ns.adobe.com/xap/1.0/\0".as_slice(), packet.as_bytes()].concat())
}

/// The gain map's own XMP: `hdrgm:` attributes (`max` and the capacity in stops).
pub fn gain_map_xmp(min: f32, max: f32, offset: f32, base_is_hdr: bool) -> Vec<u8> {
    xmp(&format!(
        r#"<rdf:Description rdf:about="" xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/" hdrgm:Version="1.0" hdrgm:GainMapMin="{min}" hdrgm:GainMapMax="{max}" hdrgm:Gamma="1" hdrgm:OffsetSDR="{offset}" hdrgm:OffsetHDR="{offset}" hdrgm:HDRCapacityMin="0" hdrgm:HDRCapacityMax="{max}" hdrgm:BaseRenditionIsHDR="{}"/>"#,
        if base_is_hdr { "True" } else { "False" }
    ))
}

/// The primary image's XMP: the gain map version and the container directory.
pub fn primary_xmp(gain_map_len: usize) -> Vec<u8> {
    xmp(&format!(
        r#"<rdf:Description rdf:about="" xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/" xmlns:Container="http://ns.google.com/photos/1.0/container/" xmlns:Item="http://ns.google.com/photos/1.0/container/item/" hdrgm:Version="1.0"><Container:Directory><rdf:Seq><rdf:li rdf:parseType="Resource"><Container:Item Item:Semantic="Primary" Item:Mime="image/jpeg"/></rdf:li><rdf:li rdf:parseType="Resource"><Container:Item Item:Semantic="GainMap" Item:Mime="image/jpeg" Item:Length="{gain_map_len}"/></rdf:li></rdf:Seq></Container:Directory></rdf:Description>"#
    ))
}

/// ISO 21496-1 gain map metadata (`APP2`), one channel, denominators of 10 000.
pub fn iso_gain_map(min: f32, max: f32, offset: f32) -> Vec<u8> {
    let mut d = b"urn:iso:std:iso:ts:21496:-1\0".to_vec();
    d.extend_from_slice(&[0, 0, 0, 0, 0]); // versions 0, one channel, forward
    let mut frac = |v: f32, signed: bool| {
        let n = (v * 10_000.0).round();
        d.extend_from_slice(&if signed { (n as i32).to_be_bytes() } else { (n as u32).to_be_bytes() });
        d.extend_from_slice(&10_000u32.to_be_bytes());
    };
    frac(0.0, false); // base (SDR) headroom
    frac(max, false); // alternate (HDR) headroom
    frac(min, true);
    frac(max, true);
    frac(1.0, false); // gamma
    frac(offset, true);
    frac(offset, true);
    segment(0xe2, &d)
}

/// The version-only ISO 21496-1 box a primary image carries.
pub fn iso_primary() -> Vec<u8> {
    segment(0xe2, &[b"urn:iso:std:iso:ts:21496:-1\0".as_slice(), &[0, 0, 0, 0]].concat())
}

/// An MPF `APP2` segment listing the primary image (`primary_len` bytes) and the gain map
/// (`gain_len` bytes, right after it), for a segment whose TIFF header lands at `tiff_at` in
/// the file. Big-endian, as phones write it.
pub fn mpf(primary_len: usize, gain_len: usize, tiff_at: usize) -> Vec<u8> {
    mpf_listing(primary_len, tiff_at, &[gain_len])
}

/// An MPF `APP2` segment listing the primary image and the images of lengths `after` that
/// follow it in this order.
pub fn mpf_listing(primary_len: usize, tiff_at: usize, after: &[usize]) -> Vec<u8> {
    let count = 1 + after.len();
    let mut t = b"MM\0*".to_vec();
    t.extend_from_slice(&8u32.to_be_bytes());
    t.extend_from_slice(&3u16.to_be_bytes());
    let entries_at = 8 + 2 + 3 * 12 + 4;
    for (tag, kind, n, value) in [
        (0xb000u16, 7u16, 4u32, u32::from_be_bytes(*b"0100")),
        (0xb001, 4, 1, count as u32),
        (0xb002, 7, 16 * count as u32, entries_at as u32),
    ] {
        t.extend_from_slice(&tag.to_be_bytes());
        t.extend_from_slice(&kind.to_be_bytes());
        t.extend_from_slice(&n.to_be_bytes());
        t.extend_from_slice(&value.to_be_bytes());
    }
    t.extend_from_slice(&0u32.to_be_bytes());
    let mut images = vec![(0x0003_0000u32, primary_len, 0usize)];
    let mut at = primary_len;
    for &len in after {
        images.push((0, len, at - tiff_at));
        at += len;
    }
    for (attributes, size, offset) in images {
        t.extend_from_slice(&attributes.to_be_bytes());
        t.extend_from_slice(&(size as u32).to_be_bytes());
        t.extend_from_slice(&(offset as u32).to_be_bytes());
        t.extend_from_slice(&[0; 4]);
    }
    segment(0xe2, &[b"MPF\0".as_slice(), &t].concat())
}

/// The size of the segment [`mpf_listing`] makes for `images` images in all.
pub const fn mpf_segment_len(images: usize) -> usize {
    4 + 4 + 8 + 2 + 3 * 12 + 4 + 16 * images
}

/// An Ultra HDR file: `base` (an SDR JPEG) with the primary XMP (and an MPF directory when
/// `with_mpf`) followed by `gain_map` (a JPEG with its metadata segments already in).
pub fn ultra_hdr(base: &[u8], gain_map: &[u8], with_mpf: bool) -> Vec<u8> {
    multi_picture(base, &[gain_map], with_mpf, gain_map.len())
}

/// `base` with the primary gain map segments (the directory naming a gain map of
/// `gain_map_len` bytes) and, when `with_mpf`, an MPF directory listing `after`, then `after`.
pub fn multi_picture(base: &[u8], after: &[&[u8]], with_mpf: bool, gain_map_len: usize) -> Vec<u8> {
    let xmp = primary_xmp(gain_map_len);
    let mut segments = vec![xmp.clone(), iso_primary()];
    if with_mpf {
        let before = 2 + xmp.len() + segments[1].len();
        let primary_len = base.len() + before - 2 + mpf_segment_len(1 + after.len());
        let lens: Vec<usize> = after.iter().map(|a| a.len()).collect();
        // the TIFF header follows the marker, the length and `MPF\0`
        let m = mpf_listing(primary_len, before + 4 + 4, &lens);
        assert_eq!(m.len(), mpf_segment_len(1 + after.len()));
        segments.push(m);
    }
    [with_segments(base, &segments), after.concat()].concat()
}

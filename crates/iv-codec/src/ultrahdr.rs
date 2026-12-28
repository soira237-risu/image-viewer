//! Gain map JPEGs (Ultra HDR, Adobe gain maps, ISO 21496-1): an ordinary SDR JPEG followed by a
//! second, usually smaller JPEG — the gain map — that says how much brighter each part of the
//! picture is in its HDR rendition.
//!
//! The SDR JPEG is the picture every viewer shows; the viewer keeps it as decoded and turns the
//! gain map into an [`HdrGain`], the per-pixel brightening it keeps for float images too, so an
//! HDR screen shows the highlights and an SDR screen the photographer's SDR picture unchanged.
//!
//! Read:
//! - where the gain map is: the Multi-Picture Format directory (`APP2` `MPF\0`, CIPA DC-007),
//!   its first JPEG with gain map metadata; else, when the primary JPEG announces a gain map
//!   (ISO 21496-1 box, `hdrgm` XMP), the JPEG that follows it (Ultra HDR's
//!   `Container:Directory` layout), looked for within a few KB of its end;
//! - how to apply it, from the gain map JPEG (the primary one as a fallback): ISO 21496-1 binary
//!   metadata (`APP2` `urn:iso:std:iso:ts:21496:-1\0`), else Adobe's XMP `hdrgm:` properties,
//!   as attributes or elements, one value or an `rdf:Seq` of three.
//!
//! The HDR rendition is the full one (the gain map's weight is 1): `HDR = (SDR + offset_sdr) ·
//! 2^(min + (max − min) · g^(1/γ)) − offset_hdr` in the SDR picture's linear light, per channel.
//! The screen's own headroom is then met by the viewer's tone curve, as for every HDR image,
//! rather than by the gain map's `HDRCapacityMin`/`Max` weighting. A gain map smaller than the
//! picture (half or quarter size is common) is interpolated bilinearly, in stops. The gain kept
//! per pixel is that of its brightest channel, as for float images.
//!
//! Nothing here fails the JPEG: a file without a gain map, with one that cannot be found or
//! decoded, or with metadata that does not make sense is shown as the SDR picture it is. Gain
//! maps whose base rendition is the HDR one (`BaseRenditionIsHDR`) are not applied: the base
//! is shown as decoded.

#[cfg(test)]
use iv_core::Source;
use iv_core::{CancelToken, HdrGain, ImageBuf, PeakHistogram, PixelFormat, srgb_decode};
use rayon::prelude::*;
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::stream::SourceStream;

const XMP_ID: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const ISO_ID: &[u8] = b"urn:iso:std:iso:ts:21496:-1\0";
const MPF_ID: &[u8] = b"MPF\0";
const HDRGM_NS: &str = "http://ns.adobe.com/hdr-gain-map/1.0/";
/// How far past the primary JPEG's end a gain map JPEG is looked for when there is no MPF.
const SOI_SEARCH: usize = 4096;
/// Largest gain map side decoded (JPEG's own limit).
const MAX_SIDE: usize = u16::MAX as usize;

/// How a gain map turns the SDR picture into the HDR one: per channel (R, G, B), with
/// `min`, `max`, the capacities in stops (log2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GainMapMetadata {
    pub min: [f32; 3],
    pub max: [f32; 3],
    pub gamma: [f32; 3],
    pub offset_sdr: [f32; 3],
    pub offset_hdr: [f32; 3],
    pub hdr_capacity_min: f32,
    pub hdr_capacity_max: f32,
    pub base_is_hdr: bool,
}

impl GainMapMetadata {
    /// Whether the numbers can be applied: finite, a positive gamma, max not below min.
    fn valid(&self) -> bool {
        let all = [self.min, self.max, self.gamma, self.offset_sdr, self.offset_hdr];
        all.iter().flatten().chain([&self.hdr_capacity_min, &self.hdr_capacity_max]).all(|v| v.is_finite())
            && self.gamma.iter().all(|&g| g > 0.0)
            && (0..3).all(|c| self.max[c] >= self.min[c])
    }
}

// ---- JPEG structure ----

/// The marker segments of the JPEG at the start of `jpeg` up to its first scan, as (marker,
/// offset of the payload in `jpeg`, payload).
fn segments(jpeg: &[u8]) -> impl Iterator<Item = (u8, usize, &[u8])> {
    let mut pos = if jpeg.starts_with(&[0xff, 0xd8]) { 2 } else { jpeg.len() };
    std::iter::from_fn(move || {
        loop {
            if *jpeg.get(pos)? != 0xff {
                return None;
            }
            while *jpeg.get(pos)? == 0xff {
                pos += 1;
            }
            let marker = jpeg[pos];
            pos += 1;
            match marker {
                // standalone markers
                0x01 | 0xd0..=0xd7 => continue,
                0xd9 | 0xda => {
                    pos = jpeg.len();
                    return None;
                }
                _ => {
                    let len = usize::from(u16::from_be_bytes([*jpeg.get(pos)?, *jpeg.get(pos + 1)?]));
                    let payload = jpeg.get(pos + 2..pos.checked_add(len)?).filter(|_| len >= 2)?;
                    let at = pos + 2;
                    pos += len;
                    return Some((marker, at, payload));
                }
            }
        }
    })
}

/// Offset just past the EOI of the JPEG at the start of `jpeg`: its segments, then each scan's
/// entropy-coded data (where a 0xFF byte is followed by a stuffed zero or a restart marker).
fn jpeg_end(jpeg: &[u8]) -> Option<usize> {
    if !jpeg.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut pos = 2;
    loop {
        if *jpeg.get(pos)? != 0xff {
            return None;
        }
        while *jpeg.get(pos)? == 0xff {
            pos += 1;
        }
        let marker = jpeg[pos];
        pos += 1;
        match marker {
            0xd9 => return Some(pos),
            0x01 | 0xd0..=0xd7 => {}
            _ => {
                let len = usize::from(u16::from_be_bytes([*jpeg.get(pos)?, *jpeg.get(pos + 1)?]));
                if len < 2 {
                    return None;
                }
                pos = pos.checked_add(len)?;
                if marker == 0xda {
                    // entropy-coded data up to the next real marker
                    loop {
                        let at = pos + memchr_ff(jpeg.get(pos..)?)?;
                        match *jpeg.get(at + 1)? {
                            0x00 | 0xd0..=0xd7 => pos = at + 2,
                            _ => {
                                pos = at;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
}

fn memchr_ff(data: &[u8]) -> Option<usize> {
    data.iter().position(|&b| b == 0xff)
}

/// The payload of the first segment with `marker` whose payload starts with `id`, without `id`.
fn find_segment<'a>(jpeg: &'a [u8], marker: u8, id: &[u8]) -> Option<(usize, &'a [u8])> {
    segments(jpeg).find(|(m, _, p)| *m == marker && p.starts_with(id)).map(|(_, at, p)| (at + id.len(), &p[id.len()..]))
}

/// Byte ranges (start, length) in `file` of the images after the first that the MPF directory
/// of the primary JPEG lists.
fn mpf_images(file: &[u8]) -> Vec<(usize, usize)> {
    let Some((tiff_at, tiff)) = find_segment(file, 0xe2, MPF_ID) else { return Vec::new() };
    mpf_entries(tiff)
        .unwrap_or_default()
        .into_iter()
        .filter(|&(_, offset)| offset != 0)
        .filter_map(|(size, offset)| Some((tiff_at.checked_add(offset as usize)?, size as usize)))
        .collect()
}

/// (size, offset from the TIFF header) of every `MPEntry` of an MPF TIFF structure.
fn mpf_entries(tiff: &[u8]) -> Option<Vec<(u32, u32)>> {
    let little = match tiff.get(..4)? {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let u16_at = |at: usize| {
        let b = [*tiff.get(at)?, *tiff.get(at + 1)?];
        Some(if little { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) })
    };
    let u32_at = |at: usize| {
        let b: [u8; 4] = tiff.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    };
    let ifd = u32_at(4)? as usize;
    for i in 0..usize::from(u16_at(ifd)?) {
        let entry = ifd + 2 + i * 12;
        if u16_at(entry)? != 0xb002 {
            continue;
        }
        let (count, offset) = (u32_at(entry + 4)? as usize, u32_at(entry + 8)? as usize);
        // 16 bytes per image: attributes, size, offset, two dependent image entries
        return (0..count / 16).map(|n| Some((u32_at(offset + n * 16 + 4)?, u32_at(offset + n * 16 + 8)?))).collect();
    }
    None
}

/// The gain map JPEG in `file` (whose start is the primary JPEG) and how to apply it: the first
/// image of the MPF directory that is a JPEG with gain map metadata (cameras also list large
/// previews there), else — when the primary image says it has a gain map — the JPEG starting
/// within [`SOI_SEARCH`] bytes after the primary one ends. Metadata missing from the gain map
/// JPEG is looked for in the primary one. An ordinary JPEG costs a walk over its header
/// segments, not its image data.
fn find_gain_map(file: &[u8]) -> Option<(&[u8], GainMapMetadata)> {
    let primary = || metadata_in(file);
    for (start, size) in mpf_images(file) {
        let end = start.saturating_add(size).min(file.len());
        let Some(jpeg) = file.get(start..end).filter(|j| j.starts_with(&[0xff, 0xd8, 0xff])) else { continue };
        if let Some(meta) = metadata_in(jpeg).or_else(primary) {
            return Some((jpeg, meta));
        }
    }
    if !announces_gain_map(file) {
        return None;
    }
    let jpeg = jpeg_after(file)?;
    Some((jpeg, metadata_in(jpeg).or_else(primary)?))
}

/// Whether the JPEG `file` carries an SDR picture with an HDR gain map (Ultra HDR, ISO 21496-1):
/// what the metadata window reports, without decoding anything.
#[cfg(test)]
pub(crate) fn has_gain_map(file: &[u8]) -> bool {
    find_gain_map(file).is_some_and(|(_, meta)| !meta.base_is_hdr)
}

/// The streaming counterpart of [`has_gain_map`]: walks only the JPEG header segments (and the
/// few bytes of the primary JPEG's entropy data needed to find the gain map that follows it),
/// never loading the encoded image data.
#[cfg(test)]
pub(crate) fn has_gain_map_source(src: &Source) -> bool {
    let Some(mut stream) = SourceStream::open(src) else { return false };
    let file_len = stream.file_len();
    has_gain_map_stream(&mut stream, file_len)
}

/// [`has_gain_map_source`] over an already-open stream (the metadata reader reuses its reader).
pub(crate) fn has_gain_map_stream(stream: &mut SourceStream, file_len: u64) -> bool {
    let primary = scan_header(stream, 0, file_len);
    let primary_meta = primary.metadata();
    if let Some((tiff_at, tiff)) = &primary.mpf {
        for (size, offset) in mpf_entries(tiff).unwrap_or_default() {
            if offset == 0 {
                continue;
            }
            let Some(start) = tiff_at.checked_add(u64::from(offset)) else { continue };
            let end = start.saturating_add(u64::from(size)).min(file_len);
            if start > end || end.saturating_sub(start) < 3 {
                continue;
            }
            if !stream.seek_to(start) {
                continue;
            }
            let mut soi = [0u8; 3];
            if !stream.read_exact(&mut soi) || soi != [0xff, 0xd8, 0xff] {
                continue;
            }
            if let Some(meta) = scan_header(stream, start, end).metadata().or(primary_meta) {
                return !meta.base_is_hdr;
            }
        }
    }
    if !primary.announces {
        return false;
    }
    let Some(end) = jpeg_end_stream(stream, 0, file_len) else { return false };
    let Some(window_len) = file_len.checked_sub(end) else { return false };
    let cap = window_len.min(SOI_SEARCH as u64);
    if cap < 3 {
        return false;
    }
    if !stream.seek_to(end) {
        return false;
    }
    let Some(window) = stream.read_vec(cap, SOI_SEARCH) else { return false };
    let Some(at) = window.windows(3).position(|w| w == [0xff, 0xd8, 0xff]) else { return false };
    let jpeg_start = end + at as u64;
    let meta = scan_header(stream, jpeg_start, file_len).metadata().or(primary_meta);
    meta.is_some_and(|m| !m.base_is_hdr)
}

/// What one walk over a JPEG's header segments found for gain-map detection.
#[derive(Default)]
struct HeaderScan {
    /// Offset and TIFF payload of the first `APP2` `MPF\0` segment.
    mpf: Option<(u64, Vec<u8>)>,
    iso_seen: bool,
    iso_meta: Option<GainMapMetadata>,
    xmp_meta: Option<GainMapMetadata>,
    announces: bool,
}

impl HeaderScan {
    fn metadata(&self) -> Option<GainMapMetadata> {
        self.iso_meta.or(self.xmp_meta)
    }
}

/// Walks the segments of the JPEG in `stream` between absolute offsets `start` and `end`, as
/// [`segments`] does for a byte slice, collecting the gain-map metadata.
fn scan_header(stream: &mut SourceStream, start: u64, end: u64) -> HeaderScan {
    let mut scan = HeaderScan::default();
    if start >= end || end - start < 2 || !stream.seek_to(start) {
        return scan;
    }
    let mut signature = [0u8; 2];
    if !stream.read_exact(&mut signature) || signature != [0xff, 0xd8] {
        return scan;
    }
    loop {
        if stream.pos() >= end {
            return scan;
        }
        let Some(byte) = stream.read_u8() else { return scan };
        if byte != 0xff {
            return scan;
        }
        let marker = loop {
            if stream.pos() >= end {
                return scan;
            }
            let Some(b) = stream.read_u8() else { return scan };
            if b != 0xff {
                break b;
            }
        };
        match marker {
            0x01 | 0xd0..=0xd7 => continue,
            0xd9 | 0xda => return scan,
            _ => {}
        }
        if stream.pos().checked_add(2).is_none_or(|p| p > end) {
            return scan;
        }
        let mut l = [0u8; 2];
        if !stream.read_exact(&mut l) {
            return scan;
        }
        let len = usize::from(u16::from_be_bytes(l));
        if len < 2 {
            return scan;
        }
        let payload_start = stream.pos();
        let payload_len = len - 2;
        if payload_start.checked_add(payload_len as u64).is_none_or(|p| p > end) {
            return scan;
        }
        if !matches!(marker, 0xe1 | 0xe2) {
            if !stream.skip(payload_len as u64) {
                return scan;
            }
            continue;
        }
        let Some(payload) = stream.read_vec(payload_len as u64, usize::from(u16::MAX)) else { return scan };
        if marker == 0xe2 {
            if payload.starts_with(MPF_ID) && scan.mpf.is_none() {
                let tiff_at = payload_start + MPF_ID.len() as u64;
                scan.mpf = Some((tiff_at, payload[MPF_ID.len()..].to_vec()));
            }
            if payload.starts_with(ISO_ID) {
                scan.announces = true;
                if !scan.iso_seen {
                    scan.iso_seen = true;
                    scan.iso_meta = iso_metadata(&payload[ISO_ID.len()..]);
                }
            }
        } else if payload.starts_with(XMP_ID) {
            if payload.windows(HDRGM_NS.len()).any(|w| w == HDRGM_NS.as_bytes()) {
                scan.announces = true;
            }
            if scan.xmp_meta.is_none() {
                scan.xmp_meta = xmp_metadata(&String::from_utf8_lossy(&payload[XMP_ID.len()..]));
            }
        }
    }
}

/// Offset just past the EOI of the JPEG between absolute offsets `start` and `end`, walking its
/// entropy data in bounded chunks instead of loading it.
fn jpeg_end_stream(stream: &mut SourceStream, start: u64, end: u64) -> Option<u64> {
    if start >= end || end - start < 2 || !stream.seek_to(start) {
        return None;
    }
    let mut signature = [0u8; 2];
    if !stream.read_exact(&mut signature) || signature != [0xff, 0xd8] {
        return None;
    }
    let mut next_marker: Option<u8> = None;
    loop {
        let marker = if let Some(m) = next_marker.take() {
            m
        } else {
            if stream.pos() >= end {
                return None;
            }
            if stream.read_u8()? != 0xff {
                return None;
            }
            loop {
                if stream.pos() >= end {
                    return None;
                }
                let b = stream.read_u8()?;
                if b != 0xff {
                    break b;
                }
            }
        };
        match marker {
            0xd9 => return Some(stream.pos()),
            0x01 | 0xd0..=0xd7 => {}
            _ => {
                if stream.pos().checked_add(2)? > end {
                    return None;
                }
                let mut l = [0u8; 2];
                if !stream.read_exact(&mut l) {
                    return None;
                }
                let len = u16::from_be_bytes(l);
                if len < 2 {
                    return None;
                }
                if !stream.skip(u64::from(len) - 2) {
                    return None;
                }
                if stream.pos() > end {
                    return None;
                }
                if marker == 0xda {
                    loop {
                        stream.find_ff_until(end)?;
                        if stream.pos() >= end {
                            return None;
                        }
                        let b1 = stream.read_u8()?;
                        if b1 == 0x00 || (0xd0..=0xd7).contains(&b1) {
                            continue;
                        }
                        let mut m = b1;
                        while m == 0xff {
                            if stream.pos() >= end {
                                return None;
                            }
                            m = stream.read_u8()?;
                        }
                        next_marker = Some(m);
                        break;
                    }
                }
            }
        }
    }
}

/// Whether the primary JPEG's segments say a gain map follows: an ISO 21496-1 box (the primary
/// image's holds only versions) or XMP with the `hdrgm` namespace.
fn announces_gain_map(file: &[u8]) -> bool {
    segments(file).any(|(m, _, p)| {
        (m == 0xe2 && p.starts_with(ISO_ID))
            || (m == 0xe1 && p.starts_with(XMP_ID) && p.windows(HDRGM_NS.len()).any(|w| w == HDRGM_NS.as_bytes()))
    })
}

/// The JPEG starting within [`SOI_SEARCH`] bytes after the one at the start of `file` ends.
fn jpeg_after(file: &[u8]) -> Option<&[u8]> {
    let end = jpeg_end(file)?;
    let window = file.get(end..)?;
    let at = window[..window.len().min(SOI_SEARCH)].windows(3).position(|w| w == [0xff, 0xd8, 0xff])?;
    Some(&window[at..])
}

// ---- metadata ----

/// The ISO 21496-1 gain map metadata in an `APP2` payload (after its identifier). `None` for the
/// version-only box of a primary image, unknown versions and malformed data.
pub(crate) fn iso_metadata(data: &[u8]) -> Option<GainMapMetadata> {
    let mut r = Be(data);
    let minimum_version = r.u16()?;
    let _writer_version = r.u16()?;
    if minimum_version != 0 {
        return None;
    }
    let flags = r.u8()?;
    let channels = if flags & 0x80 != 0 { 3 } else { 1 };
    let backward = flags & 0x04 != 0;
    let common = flags & 0x08 != 0;
    let fraction = |n: f64, d: u32| (d != 0).then(|| (n / f64::from(d)) as f32);
    let mut m = GainMapMetadata {
        min: [0.0; 3],
        max: [0.0; 3],
        gamma: [1.0; 3],
        offset_sdr: [0.0; 3],
        offset_hdr: [0.0; 3],
        hdr_capacity_min: 0.0,
        hdr_capacity_max: 0.0,
        base_is_hdr: backward,
    };
    let (base_headroom, alternate_headroom);
    if common {
        let d = r.u32()?;
        base_headroom = fraction(r.u32()?.into(), d)?;
        alternate_headroom = fraction(r.u32()?.into(), d)?;
        for c in 0..channels {
            m.min[c] = fraction(r.i32()?.into(), d)?;
            m.max[c] = fraction(r.i32()?.into(), d)?;
            m.gamma[c] = fraction(r.u32()?.into(), d)?;
            m.offset_sdr[c] = fraction(r.i32()?.into(), d)?;
            m.offset_hdr[c] = fraction(r.i32()?.into(), d)?;
        }
    } else {
        base_headroom = fraction(r.u32()?.into(), r.u32()?)?;
        alternate_headroom = fraction(r.u32()?.into(), r.u32()?)?;
        for c in 0..channels {
            m.min[c] = fraction(r.i32()?.into(), r.u32()?)?;
            m.max[c] = fraction(r.i32()?.into(), r.u32()?)?;
            m.gamma[c] = fraction(r.u32()?.into(), r.u32()?)?;
            m.offset_sdr[c] = fraction(r.i32()?.into(), r.u32()?)?;
            m.offset_hdr[c] = fraction(r.i32()?.into(), r.u32()?)?;
        }
    }
    if channels == 1 {
        for v in [&mut m.min, &mut m.max, &mut m.gamma, &mut m.offset_sdr, &mut m.offset_hdr] {
            *v = [v[0]; 3];
        }
    }
    // the base and alternate renditions' headrooms are the SDR and HDR ones, swapped when the
    // base is the HDR rendition
    (m.hdr_capacity_min, m.hdr_capacity_max) =
        if backward { (alternate_headroom, base_headroom) } else { (base_headroom, alternate_headroom) };
    if backward {
        std::mem::swap(&mut m.offset_sdr, &mut m.offset_hdr);
    }
    m.valid().then_some(m)
}

/// Big-endian reads.
struct Be<'a>(&'a [u8]);

impl Be<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*head)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take::<1>().map(|[b]| b)
    }
    fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_be_bytes)
    }
    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_be_bytes)
    }
    fn i32(&mut self) -> Option<i32> {
        self.take().map(i32::from_be_bytes)
    }
}

/// Adobe's gain map properties in the XMP packet `xmp`, under whatever prefix it binds the
/// `hdrgm` namespace to. `Version`, `GainMapMax` and `HDRCapacityMax` are required; the rest
/// default as the specification has them.
pub(crate) fn xmp_metadata(xmp: &str) -> Option<GainMapMetadata> {
    let prefix = namespace_prefix(xmp, HDRGM_NS)?;
    let get = |name: &str| property(xmp, &format!("{prefix}:{name}"));
    get("Version")?;
    let numbers = |name: &str, default: Option<f32>| -> Option<[f32; 3]> {
        let Some(values) = get(name) else { return default.map(|d| [d; 3]) };
        let v: Vec<f32> = values.iter().map(|s| s.trim().parse::<f32>().ok()).collect::<Option<_>>()?;
        match v[..] {
            [x] => Some([x; 3]),
            [r, g, b] => Some([r, g, b]),
            _ => None,
        }
    };
    let single = |name: &str, default: Option<f32>| numbers(name, default).map(|v| v[0]);
    let base_is_hdr = match get("BaseRenditionIsHDR").as_deref() {
        None => false,
        Some([v]) if v.trim().eq_ignore_ascii_case("true") => true,
        Some([v]) if v.trim().eq_ignore_ascii_case("false") => false,
        Some(_) => return None,
    };
    let m = GainMapMetadata {
        min: numbers("GainMapMin", Some(0.0))?,
        max: numbers("GainMapMax", None)?,
        gamma: numbers("Gamma", Some(1.0))?,
        offset_sdr: numbers("OffsetSDR", Some(1.0 / 64.0))?,
        offset_hdr: numbers("OffsetHDR", Some(1.0 / 64.0))?,
        hdr_capacity_min: single("HDRCapacityMin", Some(0.0))?,
        hdr_capacity_max: single("HDRCapacityMax", None)?,
        base_is_hdr,
    };
    m.valid().then_some(m)
}

/// The prefix `xmlns:prefix="ns"` binds in `xml`.
fn namespace_prefix<'a>(xml: &'a str, ns: &str) -> Option<&'a str> {
    let mut rest = xml;
    while let Some(at) = rest.find("xmlns:") {
        let after = &rest[at + 6..];
        let name_end = after.find(|c: char| c == '=' || c.is_whitespace())?;
        let value = after[name_end..].trim_start().strip_prefix('=')?.trim_start();
        let quote = value.chars().next()?;
        if quote == '"' || quote == '\'' {
            let body = &value[1..];
            if body[..body.find(quote)?] == *ns {
                return Some(&after[..name_end]);
            }
        }
        rest = after;
    }
    None
}

/// The values of property `name` (`prefix:Name`): an attribute `name="v"`, or an element
/// `<name>v</name>` holding text or an `rdf:Seq` / `rdf:Bag` of `rdf:li` items.
fn property(xml: &str, name: &str) -> Option<Vec<String>> {
    let mut rest = xml;
    while let Some(at) = rest.find(name) {
        let before = rest[..at].chars().next_back();
        let after = &rest[at + name.len()..];
        rest = after;
        // a whole name: not the tail of a longer one
        if before.is_some_and(|c| c.is_alphanumeric() || c == ':' || c == '_') {
            continue;
        }
        match before {
            // an element: its text, or its list items
            Some('<') => {
                let Some(body) = after.strip_prefix('>') else { continue };
                let body = &body[..body.find(&format!("</{name}"))?];
                if body.contains("li") && body.contains('<') {
                    let items = body
                        .split('<')
                        .filter_map(|tag| {
                            // opening `li` tags (with or without attributes) and their text
                            let (head, text) = tag.split_once('>')?;
                            let name = head.split_whitespace().next()?;
                            (!name.starts_with('/') && name.ends_with(":li")).then_some(text)
                        })
                        .map(unescape)
                        .collect::<Vec<_>>();
                    return (!items.is_empty()).then_some(items);
                }
                return Some(vec![unescape(body)]);
            }
            // an attribute
            _ => {
                let Some(value) = after.trim_start().strip_prefix('=') else { continue };
                let value = value.trim_start();
                let quote = value.chars().next()?;
                if quote != '"' && quote != '\'' {
                    continue;
                }
                let body = &value[1..];
                return Some(vec![unescape(&body[..body.find(quote)?])]);
            }
        }
    }
    None
}

fn unescape(s: &str) -> String {
    s.trim()
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// The gain map metadata in JPEG `jpeg`'s own segments: ISO 21496-1 first, then XMP.
fn metadata_in(jpeg: &[u8]) -> Option<GainMapMetadata> {
    if let Some(m) = find_segment(jpeg, 0xe2, ISO_ID).and_then(|(_, d)| iso_metadata(d)) {
        return Some(m);
    }
    segments(jpeg)
        .filter(|(m, _, p)| *m == 0xe1 && p.starts_with(XMP_ID))
        .find_map(|(_, _, p)| xmp_metadata(&String::from_utf8_lossy(&p[XMP_ID.len()..])))
}

// ---- applying ----

/// The gain map in `file`, a JPEG whose primary image decoded to `base` (stored pixels, 8-bit
/// RGBA), as an [`HdrGain`] over `base`: `None` when there is none or it cannot be used.
pub(crate) fn hdr_gain(file: &[u8], base: &ImageBuf, cancel: &CancelToken) -> Option<HdrGain> {
    if base.format() != PixelFormat::Rgba8 {
        return None;
    }
    let (map_jpeg, meta) = find_gain_map(file)?;
    if meta.base_is_hdr {
        return None;
    }
    cancel.check().ok()?;
    let map = decode_map(map_jpeg)?;
    cancel.check().ok()?;
    apply(base, &map, &meta)
}

/// A decoded gain map: one or three 8-bit channels per pixel.
pub(crate) struct GainMap {
    pub width: usize,
    pub height: usize,
    pub channels: usize,
    pub data: Vec<u8>,
}

fn decode_map(jpeg: &[u8]) -> Option<GainMap> {
    // a cut-off gain map would decode (leniently) to a partly made-up one: only whole JPEGs
    jpeg_end(jpeg)?;
    let options = DecoderOptions::default().set_max_width(MAX_SIDE).set_max_height(MAX_SIDE);
    let mut dec = JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
    dec.decode_headers().ok()?;
    let grey = dec.input_colorspace()? == ColorSpace::Luma;
    let (channels, out) = if grey { (1, ColorSpace::Luma) } else { (3, ColorSpace::RGB) };
    dec.set_options(options.jpeg_set_out_colorspace(out));
    let (width, height) = dec.dimensions()?;
    let data = dec.decode().ok()?;
    (width > 0 && height > 0 && data.len() == width * height * channels).then_some(GainMap {
        width,
        height,
        channels,
        data,
    })
}

/// `meta` applied through `map` to `base`: per pixel, the brightening of its brightest channel.
pub(crate) fn apply(base: &ImageBuf, map: &GainMap, meta: &GainMapMetadata) -> Option<HdrGain> {
    let (w, h) = (base.width() as usize, base.height() as usize);
    let channels = map.channels;
    // stops of brightening per gain map value and channel
    let stops: Vec<[f32; 256]> = (0..channels)
        .map(|c| {
            std::array::from_fn(|v| {
                let g = (v as f32 / 255.0).powf(1.0 / meta.gamma[c]);
                meta.min[c] + (meta.max[c] - meta.min[c]) * g
            })
        })
        .collect();
    let lin: [f32; 256] = std::array::from_fn(|i| srgb_decode(i as f32 / 255.0));
    // where each column and row of the picture falls on the gain map: the two neighbours and
    // the weight of the second
    let axis = |n: usize, m: usize| -> Vec<(usize, usize, f32)> {
        (0..n)
            .map(|i| {
                let p = ((i as f32 + 0.5) * m as f32 / n as f32 - 0.5).clamp(0.0, (m - 1) as f32);
                let a = p.floor() as usize;
                (a, (a + 1).min(m - 1), p - a as f32)
            })
            .collect()
    };
    let (xs, ys) = (axis(w, map.width), axis(h, map.height));
    let px = base.data();
    let mut gains = vec![0u16; w * h];
    let histogram = gains
        .par_chunks_mut(w)
        .enumerate()
        .map(|(y, row)| {
            let mut hist = PeakHistogram::default();
            let (y0, y1, fy) = ys[y];
            let (r0, r1) = (y0 * map.width, y1 * map.width);
            for (x, out) in row.iter_mut().enumerate() {
                let (x0, x1, fx) = xs[x];
                let mut boost = [0f32; 3];
                for (c, (b, s)) in boost.iter_mut().zip(stops.iter()).enumerate() {
                    let at = |row: usize, col: usize| s[map.data[(row + col) * channels + c] as usize];
                    let top = at(r0, x0) + (at(r0, x1) - at(r0, x0)) * fx;
                    let bottom = at(r1, x0) + (at(r1, x1) - at(r1, x0)) * fx;
                    *b = (top + (bottom - top) * fy).exp2();
                }
                if channels == 1 {
                    boost = [boost[0]; 3];
                }
                let p = &px[(y * w + x) * 4..][..3];
                let sdr = [lin[p[0] as usize], lin[p[1] as usize], lin[p[2] as usize]];
                let hdr: [f32; 3] =
                    std::array::from_fn(|c| (sdr[c] + meta.offset_sdr[c]) * boost[c] - meta.offset_hdr[c]);
                let (m_sdr, m_hdr) = (sdr[0].max(sdr[1]).max(sdr[2]), hdr[0].max(hdr[1]).max(hdr[2]));
                let gain = if m_sdr > 0.0 { m_hdr / m_sdr } else { 1.0 };
                *out = HdrGain::encode(gain);
                hist.add(m_hdr.max(m_sdr));
            }
            hist
        })
        .reduce(PeakHistogram::default, |a, b| a.merge(&b));
    if gains.iter().all(|&g| g == 0) {
        return None;
    }
    HdrGain::new(w as u32, h as u32, histogram.peak(), gains).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
        let mut s = vec![0xff, marker];
        s.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        s.extend_from_slice(payload);
        s
    }

    const XMP_ATTRS: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
      <rdf:Description rdf:about="" xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/"
        hdrgm:Version="1.0" hdrgm:GainMapMin="-0.5" hdrgm:GainMapMax = '3.0' hdrgm:Gamma="1.2"
        hdrgm:OffsetSDR="0" hdrgm:OffsetHDR="0.0" hdrgm:HDRCapacityMin="0"
        hdrgm:HDRCapacityMax="3" hdrgm:BaseRenditionIsHDR="False"/></rdf:RDF></x:xmpmeta>"#;

    #[test]
    fn xmp_attributes_are_read() {
        let m = xmp_metadata(XMP_ATTRS).unwrap();
        assert_eq!(m.min, [-0.5; 3]);
        assert_eq!(m.max, [3.0; 3]);
        assert_eq!(m.gamma, [1.2; 3]);
        assert_eq!((m.offset_sdr, m.offset_hdr), ([0.0; 3], [0.0; 3]));
        assert_eq!((m.hdr_capacity_min, m.hdr_capacity_max, m.base_is_hdr), (0.0, 3.0, false));
    }

    #[test]
    fn xmp_elements_and_sequences_are_read_with_defaults() {
        let xmp = r#"<rdf:Description xmlns:g="http://ns.adobe.com/hdr-gain-map/1.0/">
          <g:Version>1.0</g:Version>
          <g:GainMapMax><rdf:Seq><rdf:li>2.0</rdf:li><rdf:li>2.5</rdf:li><rdf:li>3.0</rdf:li></rdf:Seq></g:GainMapMax>
          <g:HDRCapacityMax>3.0</g:HDRCapacityMax>
          <g:BaseRenditionIsHDR>True</g:BaseRenditionIsHDR>
        </rdf:Description>"#;
        let m = xmp_metadata(xmp).unwrap();
        assert_eq!(m.max, [2.0, 2.5, 3.0]);
        assert_eq!((m.min, m.gamma), ([0.0; 3], [1.0; 3]));
        assert_eq!(m.offset_sdr, [1.0 / 64.0; 3]);
        assert!(m.base_is_hdr);
        // required properties, a known namespace, sensible numbers
        assert!(xmp_metadata(&XMP_ATTRS.replace("hdrgm:GainMapMax = '3.0'", "")).is_none());
        assert!(xmp_metadata(&XMP_ATTRS.replace("hdr-gain-map", "other")).is_none());
        assert!(xmp_metadata(&XMP_ATTRS.replace("Gamma=\"1.2\"", "Gamma=\"0\"")).is_none());
        assert!(xmp_metadata(&XMP_ATTRS.replace("GainMapMin=\"-0.5\"", "GainMapMin=\"9\"")).is_none());
        assert!(xmp_metadata(&XMP_ATTRS.replace("1.2", "x")).is_none());
        assert!(xmp_metadata("").is_none());
    }

    /// ISO 21496-1 metadata, single channel, own denominators.
    fn iso(min: f32, max: f32, gamma: f32, offsets: f32, headrooms: (f32, f32), flags: u8) -> Vec<u8> {
        let mut d = vec![0, 0, 0, 0, flags];
        let mut frac = |n: f32, signed: bool| {
            let v = (n * 10000.0).round();
            d.extend_from_slice(&if signed { (v as i32).to_be_bytes() } else { (v as u32).to_be_bytes() });
            d.extend_from_slice(&10000u32.to_be_bytes());
        };
        frac(headrooms.0, false);
        frac(headrooms.1, false);
        frac(min, true);
        frac(max, true);
        frac(gamma, false);
        frac(offsets, true);
        frac(offsets, true);
        d
    }

    #[test]
    fn iso_metadata_is_read() {
        let m = iso_metadata(&iso(0.0, 2.0, 1.0, 1.0 / 64.0, (0.0, 2.0), 0)).unwrap();
        assert_eq!((m.min, m.max, m.gamma), ([0.0; 3], [2.0; 3], [1.0; 3]));
        assert!((m.offset_sdr[1] - 1.0 / 64.0).abs() < 1e-4);
        assert_eq!((m.hdr_capacity_min, m.hdr_capacity_max, m.base_is_hdr), (0.0, 2.0, false));
        // common denominator, three channels
        let mut d = vec![0, 0, 0, 0, 0x80 | 0x08];
        for v in [8u32, 0, 24] {
            d.extend_from_slice(&v.to_be_bytes());
        }
        for c in 0..3i32 {
            for v in [0, 8 * (c + 1), 8, 0, 0] {
                d.extend_from_slice(&v.to_be_bytes());
            }
        }
        let m = iso_metadata(&d).unwrap();
        assert_eq!(m.max, [1.0, 2.0, 3.0]);
        assert_eq!(m.hdr_capacity_max, 3.0);
        // the base is the HDR rendition
        assert!(iso_metadata(&iso(0.0, 2.0, 1.0, 0.0, (2.0, 0.0), 0x04)).unwrap().base_is_hdr);
        // the version-only box of a primary image, unknown versions, cut short, zero denominators
        assert!(iso_metadata(&[0, 0, 0, 0]).is_none());
        let full = iso(0.0, 2.0, 1.0, 0.0, (0.0, 2.0), 0);
        let mut v1 = full.clone();
        v1[1] = 1;
        assert!(iso_metadata(&v1).is_none());
        for end in 0..full.len() {
            assert!(iso_metadata(&full[..end]).is_none(), "{end}");
        }
        let mut zero = full.clone();
        zero[9..13].fill(0);
        assert!(iso_metadata(&zero).is_none());
    }

    #[test]
    fn mpf_entries_point_past_the_tiff_header() {
        for little in [true, false] {
            let u16b = |v: u16| if little { v.to_le_bytes() } else { v.to_be_bytes() };
            let u32b = |v: u32| if little { v.to_le_bytes() } else { v.to_be_bytes() };
            let mut t = if little { b"II*\0".to_vec() } else { b"MM\0*".to_vec() };
            t.extend(u32b(8));
            t.extend(u16b(1));
            t.extend(u16b(0xb002));
            t.extend(u16b(7));
            t.extend(u32b(32));
            t.extend(u32b(26));
            t.extend(u32b(0)); // no next IFD
            for (size, offset) in [(1000, 0), (300, 1234)] {
                t.extend(u32b(0x030000));
                t.extend(u32b(size));
                t.extend(u32b(offset));
                t.extend([0; 4]);
            }
            assert_eq!(mpf_entries(&t), Some(vec![(1000, 0), (300, 1234)]));
            // cut anywhere before the last offset (the dependent-image entries are not needed)
            for end in 0..t.len() - 4 {
                assert_eq!(mpf_entries(&t[..end]), None, "{end}");
            }
        }
    }

    #[test]
    fn the_end_of_a_jpeg_is_found_past_its_entropy_coded_data() {
        let mut j = vec![0xff, 0xd8];
        j.extend(seg(0xe1, b"Exif\0\0\xff\xd9 inside a segment"));
        j.extend(seg(0xda, &[1, 2, 3]));
        j.extend([0x12, 0xff, 0x00, 0x34, 0xff, 0xd3, 0x56]); // stuffed byte, restart marker
        j.extend(seg(0xc4, &[0; 4])); // a table between progressive scans
        j.extend(seg(0xda, &[1]));
        j.extend([0x78, 0xff, 0xff, 0xd9]); // fill byte before EOI
        let end = j.len();
        j.extend([0, 0, 0xff, 0xd8, 0xff]);
        assert_eq!(jpeg_end(&j), Some(end));
        assert_eq!(jpeg_after(&j), Some(&[0xff, 0xd8, 0xff][..]));
        // an ordinary JPEG (no MPF, no gain map announced) is not searched past its end
        assert!(!announces_gain_map(&j));
        assert!(find_gain_map(&j).is_none());
        for cut in 0..end {
            assert_eq!(jpeg_end(&j[..cut]), None, "{cut}");
        }
        assert_eq!(segments(&j).map(|(m, _, _)| m).collect::<Vec<_>>(), [0xe1]);
    }

    #[test]
    fn streaming_gain_map_detection_matches_the_byte_slice_reader() {
        let xmp_id = b"http://ns.adobe.com/xap/1.0/\0";
        let iso_id = b"urn:iso:std:iso:ts:21496:-1\0";
        let mut primary = vec![0xff, 0xd8];
        primary.extend(seg(
            0xe1,
            &[xmp_id.as_slice(), b"<x xmlns:hdrgm=\"http://ns.adobe.com/hdr-gain-map/1.0/\"/>".as_slice()].concat(),
        ));
        primary.extend(seg(0xe2, &[iso_id.as_slice(), &[0, 0, 0, 0]].concat()));
        primary.extend(seg(0xda, &[1, 2, 3]));
        primary.extend_from_slice(&[0x11, 0xff, 0x00, 0x22, 0xff, 0xd9]);

        let map = |attrs: &str| {
            [vec![0xff, 0xd8], seg(0xe1, &[xmp_id.as_slice(), attrs.as_bytes()].concat()), seg(0xda, &[1, 2, 3])]
                .concat()
        };
        let hdr_base = XMP_ATTRS.replace("BaseRenditionIsHDR=\"False\"", "BaseRenditionIsHDR=\"True\"");
        for (attrs, want) in [(XMP_ATTRS, true), (hdr_base.as_str(), false)] {
            let file = [primary.clone(), map(attrs)].concat();
            for end in 0..=file.len() {
                let bytes = &file[..end];
                let src = Source::from_bytes("u.jpg", bytes.to_vec());
                assert_eq!(has_gain_map_source(&src), has_gain_map(bytes), "cut at {end}");
            }
            let whole = Source::from_bytes("u.jpg", file.clone());
            assert_eq!(has_gain_map_source(&whole), want, "{attrs}");
        }
        // the primary alone is not a gain map, and ordinary headers are not either
        for bytes in [primary.clone(), vec![0xff, 0xd8, 0xff, 0xda, 0, 4, 0, 0], b"not a jpeg".to_vec()] {
            let src = Source::from_bytes("p.jpg", bytes.clone());
            assert_eq!(has_gain_map_source(&src), has_gain_map(&bytes), "{bytes:?}");
        }
    }

    #[test]
    fn a_gain_map_brightens_the_highlights_and_is_interpolated() {
        // 4x1 picture of mid grey; a 2x1 gain map: none on the left, full on the right
        let base = ImageBuf::new(4, 1, PixelFormat::Rgba8, [[128, 128, 128, 255]; 4].concat()).unwrap();
        let map = GainMap { width: 2, height: 1, channels: 1, data: vec![0, 255] };
        let meta = GainMapMetadata {
            min: [0.0; 3],
            max: [2.0; 3],
            gamma: [1.0; 3],
            offset_sdr: [0.0; 3],
            offset_hdr: [0.0; 3],
            hdr_capacity_min: 0.0,
            hdr_capacity_max: 2.0,
            base_is_hdr: false,
        };
        let g = apply(&base, &map, &meta).unwrap();
        let gains: Vec<f32> = g.data().iter().map(|&v| HdrGain::decode(v)).collect();
        assert!((gains[0] - 1.0).abs() < 1e-3 && (gains[3] - 4.0).abs() < 1e-2, "{gains:?}");
        // between the two samples: a quarter and three quarters of the way, in stops
        assert!((gains[1] - 2f32.powf(0.5)).abs() < 1e-2 && (gains[2] - 2f32.powf(1.5)).abs() < 1e-2, "{gains:?}");
        // the highlights reach 4x the grey's light (0.216 · 4 < 1: under SDR white)
        assert_eq!(g.peak(), 1.0);
        // offsets: (sdr + 1/64) · 4 − 1/64
        let off = GainMapMetadata { offset_sdr: [1.0 / 64.0; 3], offset_hdr: [1.0 / 64.0; 3], ..meta };
        let g = apply(&base, &map, &off).unwrap();
        let sdr = srgb_decode(128.0 / 255.0);
        let want = ((sdr + 1.0 / 64.0) * 4.0 - 1.0 / 64.0) / sdr;
        assert!((HdrGain::decode(g.data()[3]) - want).abs() < 1e-2);
        // a white picture under a full gain map peaks at 4x SDR white
        let white = ImageBuf::new(2, 1, PixelFormat::Rgba8, vec![255; 8]).unwrap();
        let full = GainMap { width: 1, height: 1, channels: 3, data: vec![255, 255, 255] };
        let g = apply(&white, &full, &meta).unwrap();
        assert!((4.0..=4.0 * 2f32.powf(1.0 / 8.0)).contains(&g.peak()), "{}", g.peak());
        // nothing to brighten: no gain
        assert!(apply(&base, &GainMap { data: vec![0, 0], ..map }, &meta).is_none());
    }
}

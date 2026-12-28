//! AVIF through `rav1d` (a Rust port of dav1d), via `avif-decode`.
//!
//! The primary AVIF decoder everywhere. The Windows AV1 codec was measured to be wrong twice:
//! it drops alpha, and it decodes BT.601 files (libavif's default for 8-bit sRGB) with BT.709
//! coefficients, turning pure red into (255, 25, 0); ffmpeg and this path give (254, 0, 0).
//!
//! The container's rotation and mirroring (`irot`, `imir`) become the image's
//! [`Orientation`](iv_core::Orientation), as a JPEG's EXIF orientation does: pixels and size are
//! reported as stored, and the renderer and the save path turn them upright. An ICC profile in
//! `colr` is passed on for colour management. What is not read: [`ItemProperties`].
//!
//! Colour code points come from the container's `nclx` `colr` when it has one (MIAF), else from
//! the AV1 sequence header ([`sequence_colour`]). `avif-decode` turns YCbCr into R'G'B' with the
//! sequence header's matrix and range; when the container names others, the pixels are
//! converted to those ([`rematrix`]).
//!
//! HDR images (PQ or HLG transfer) become linear float light, 1.0 = SDR white
//! ([`crate::cicp::to_scrgb`]), from the decoder's 16-bit samples: a 10- or 12-bit file loses no
//! precision on the way. The viewer's pipeline tone-maps them like other float images and keeps
//! their highlights for an HDR screen. SDR images with wide-gamut code points and no ICC profile
//! get a profile made from the code points ([`Cicp::sdr_icc`]).

use std::sync::Arc;

use avif_decode::Image;
use iv_core::{CancelToken, Error, FormatId, ImageBuf, ImageInfo, PixelFormat, Result, Source};

use super::avif_meta::{self, Fast, MetaFacts};
use super::heif::{ItemProperties, full_box};
use crate::cicp::{self, Cicp};
use crate::decoder::{Decoded, Decoder, DecoderInfo};
use crate::stream::SourceStream;

const ID: &str = "rav1d";
/// Ceilings for adversarial container files: real AVIFs have a handful of boxes/items, while a
/// malformed 16 MiB `meta` could otherwise claim millions of zero-sized items or extents.
const MAX_BOXES: u64 = 65_536;
const MAX_ILOC_ITEMS: u64 = 65_536;
const MAX_ILOC_EXTENTS: u64 = 1_000_000;

pub struct Rav1dAvifDecoder {
    info: DecoderInfo,
}

impl Default for Rav1dAvifDecoder {
    fn default() -> Self {
        Self { info: DecoderInfo { id: ID, name: "rav1d (AVIF)", formats: &[FormatId::Avif], priority: 90 } }
    }
}

fn err(e: impl std::fmt::Display) -> Error {
    Error::decode(ID, e)
}

struct Header {
    width: u32,
    height: u32,
    bit_depth: u8,
    has_alpha: bool,
    props: ItemProperties,
    /// The AV1 sequence header's colour description, when it could be read.
    sequence: Option<SequenceColour>,
}

/// How the pixels are to be taken.
#[derive(Clone, Debug, PartialEq)]
enum Colour {
    /// Display-referred SDR, described by this profile (none: sRGB).
    Sdr(Option<Arc<[u8]>>),
    /// HDR: linear light by these code points.
    Hdr(Cicp),
}

impl Header {
    /// The code points that describe the pixels: the container's, else the bitstream's.
    fn cicp(&self) -> Option<Cicp> {
        self.props.nclx.or(self.sequence.map(|s| s.cicp))
    }

    /// An HDR `nclx` wins over an ICC profile (no ICC profile describes PQ or HLG light as the
    /// viewer needs it); otherwise a profile describes the colour, and code points alone only
    /// when there is none.
    fn colour(&self) -> Colour {
        match (self.cicp(), &self.props.icc) {
            (Some(c), icc) if c.is_hdr() && (icc.is_none() || self.props.nclx.is_some_and(|n| n.is_hdr())) => {
                Colour::Hdr(c)
            }
            (_, Some(icc)) => Colour::Sdr(Some(icc.clone())),
            (Some(c), None) => Colour::Sdr(c.sdr_icc()),
            (None, None) => Colour::Sdr(None),
        }
    }
}

/// The code points of an AVIF whose pixels are HDR light (PQ or HLG), for the metadata window.
#[cfg(test)]
pub(crate) fn hdr_cicp(bytes: &[u8]) -> Option<Cicp> {
    match header_slice(bytes).ok()?.colour() {
        Colour::Hdr(c) => Some(c),
        Colour::Sdr(_) => None,
    }
}

/// The streaming counterpart of [`hdr_cicp`]: reads the top-level boxes and the `meta` box body
/// (bounded), skips `mdat` with a seek, and reads only the first bytes of the primary item for
/// its AV1 sequence header — no whole-file read or primary-item copy.
#[cfg(test)]
pub(crate) fn hdr_cicp_source(src: &Source) -> Option<Cicp> {
    let mut stream = SourceStream::open(src)?;
    hdr_cicp_stream(&mut stream)
}

/// [`hdr_cicp_source`] over an already-open stream (the metadata reader reuses its reader).
pub(crate) fn hdr_cicp_stream(stream: &mut SourceStream) -> Option<Cicp> {
    let file_len = stream.file_len();
    let mut pos = 0u64;
    let mut first = true;
    let mut boxes_seen = 0u64;
    let mut meta: Option<Vec<u8>> = None;
    let mut mdats: Vec<(u64, u64)> = Vec::new();
    while pos < file_len {
        boxes_seen += 1;
        if boxes_seen > MAX_BOXES {
            return None;
        }
        let h = read_box_header(stream, pos, file_len)?;
        if first {
            if &h.kind != b"ftyp" || !validate_ftyp(stream, &h) {
                return None;
            }
            first = false;
        } else {
            match &h.kind {
                b"meta" => {
                    if meta.is_some() || h.payload_len > crate::metadata::MAX_CHUNK as u64 {
                        return None;
                    }
                    if !stream.seek_to(h.payload_start) {
                        return None;
                    }
                    meta = Some(stream.read_vec(h.payload_len, crate::metadata::MAX_CHUNK)?);
                }
                b"mdat" if h.payload_len > 0 => {
                    mdats.push((h.payload_start, h.payload_len));
                }
                _ => {}
            }
        }
        if stream.pos() < h.end && !stream.skip(h.end - stream.pos()) {
            return None;
        }
        pos = h.end;
    }
    let meta = meta?;
    hdr_cicp_from_meta(stream, &meta, &mdats)
}

struct BoxHeader {
    kind: [u8; 4],
    payload_start: u64,
    payload_len: u64,
    end: u64,
}

/// One top-level box header at `pos`; fails on a truncated or impossible box, and on zero-sized
/// boxes (`avif-parse` rejects those).
fn read_box_header(stream: &mut SourceStream, pos: u64, file_len: u64) -> Option<BoxHeader> {
    if pos.checked_add(8)? > file_len || !stream.seek_to(pos) {
        return None;
    }
    let mut head = [0u8; 8];
    if !stream.read_exact(&mut head) {
        return None;
    }
    let kind: [u8; 4] = [head[4], head[5], head[6], head[7]];
    let sizes = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let (header_len, size) = match sizes {
        0 => return None,
        1 => {
            if pos.checked_add(16)? > file_len {
                return None;
            }
            let mut big = [0u8; 8];
            if !stream.read_exact(&mut big) {
                return None;
            }
            let size = u64::from_be_bytes(big);
            if size < 16 {
                return None;
            }
            (16u64, size)
        }
        n if n < 8 => return None,
        n => (8u64, u64::from(n)),
    };
    let end = pos.checked_add(size)?;
    if end > file_len {
        return None;
    }
    let payload_start = pos.checked_add(header_len)?;
    let payload_len = end.checked_sub(payload_start)?;
    Some(BoxHeader { kind, payload_start, payload_len, end })
}

fn validate_ftyp(stream: &mut SourceStream, h: &BoxHeader) -> bool {
    if h.payload_len < 8 || !(h.payload_len - 8).is_multiple_of(4) || !stream.seek_to(h.payload_start) {
        return false;
    }
    let mut major = [0u8; 4];
    if !stream.read_exact(&mut major) {
        return false;
    }
    &major == b"avif"
}

struct IlocExtent {
    start: u64,
    /// `None` when the extent length was zero (to the end of the mdat).
    end: Option<u64>,
}

/// A byte-slice box whose header must fit `data`; unlike [`heif::boxes`], malformed/truncated
/// input is an error (zero-sized boxes are rejected, as `avif-parse` does).
fn strict_box(data: &[u8]) -> Option<([u8; 4], &[u8], &[u8])> {
    if data.len() < 8 {
        return None;
    }
    let size32 = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    let kind: [u8; 4] = [data[4], data[5], data[6], data[7]];
    let (header, size) = match size32 {
        0 => return None,
        1 => {
            if data.len() < 16 {
                return None;
            }
            (16usize, u64::from_be_bytes(data[8..16].try_into().ok()?))
        }
        n => (8usize, u64::from(n)),
    };
    if size < header as u64 {
        return None;
    }
    let size = usize::try_from(size).ok()?;
    if size > data.len() {
        return None;
    }
    Some((kind, &data[header..size], &data[size..]))
}

/// Reads the `meta` box body and checks enough of the HEIF structure for the AVIF decoder's
/// acceptance, then decides whether the primary item is HDR light.
fn hdr_cicp_from_meta(stream: &mut SourceStream, meta: &[u8], mdats: &[(u64, u64)]) -> Option<Cicp> {
    let (version, flags, body) = full_box(meta)?;
    if version != 0 || flags != 0 {
        return None;
    }
    let mut primary_id = None;
    let mut item_infos = None;
    let mut iloc_payload = None;
    let mut refs: Vec<([u8; 4], u32, u32)> = Vec::new();
    let mut alpha_candidates: Vec<u32> = Vec::new();
    let mut rest = body;
    let mut boxes_seen = 0u64;
    while !rest.is_empty() {
        boxes_seen += 1;
        if boxes_seen > MAX_BOXES {
            return None;
        }
        let (kind, payload, after) = strict_box(rest)?;
        match &kind {
            b"pitm" => {
                if primary_id.is_some() {
                    return None;
                }
                primary_id = Some(parse_pitm(payload)?);
            }
            b"iinf" => {
                if item_infos.is_some() {
                    return None;
                }
                item_infos = Some(parse_iinf(payload)?);
            }
            b"iloc" => {
                if iloc_payload.is_some() {
                    return None;
                }
                iloc_payload = Some(payload);
            }
            b"iref" => refs.extend(parse_iref(payload)?),
            b"iprp" => alpha_candidates.extend(validate_iprp(payload)?),
            _ => {}
        }
        rest = after;
    }
    let primary_id = primary_id?;
    let item_infos = item_infos?;
    let (_, kind) = item_infos.into_iter().find(|(id, _)| *id == primary_id)?;
    if &kind != b"av01" {
        return None;
    }
    let alpha_id = refs
        .iter()
        .filter(|(kind, from, to)| kind == b"auxl" && *to == primary_id && *from != primary_id)
        .map(|(_, from, _)| *from)
        .find(|id| alpha_candidates.contains(id));
    let (extents, alpha_extents) = parse_iloc(iloc_payload?, primary_id, alpha_id)?;
    if let Some(alpha) = alpha_extents {
        extents_prefix(stream, &alpha, mdats, 0)?;
    }
    let prefix = extents_prefix(stream, &extents, mdats, 64 * 1024)?;
    avif_parse::AV1Metadata::parse_av1_bitstream(&prefix).ok()?;
    let props = ItemProperties::of_meta_payload(meta);
    if let Some(nclx) = props.nclx
        && nclx.is_hdr()
    {
        return Some(nclx);
    }
    if props.nclx.is_none()
        && props.icc.is_none()
        && let Some(seq) = sequence_colour(&prefix)
        && seq.cicp.is_hdr()
    {
        return Some(seq.cicp);
    }
    None
}

fn parse_pitm(payload: &[u8]) -> Option<u32> {
    let (version, flags, body) = full_box(payload)?;
    if flags != 0 {
        return None;
    }
    match version {
        0 if body.len() == 2 => Some(u32::from(u16::from_be_bytes([body[0], body[1]]))),
        1 if body.len() == 4 => Some(u32::from_be_bytes(body.try_into().ok()?)),
        _ => None,
    }
}

fn parse_iinf(payload: &[u8]) -> Option<Vec<(u32, [u8; 4])>> {
    let (version, flags, body) = full_box(payload)?;
    if flags != 0 || version > 1 {
        return None;
    }
    let (at, _count) = if version == 0 {
        if body.len() < 2 {
            return None;
        }
        (2usize, u16::from_be_bytes([body[0], body[1]]))
    } else {
        if body.len() < 4 {
            return None;
        }
        (4usize, 0)
    };
    let mut rest = &body[at..];
    let mut infos = Vec::new();
    while !rest.is_empty() {
        if infos.len() as u64 >= MAX_ILOC_ITEMS {
            return None;
        }
        let (kind, p, after) = strict_box(rest)?;
        if &kind != b"infe" {
            return None;
        }
        if p.len() < 4 {
            return None;
        }
        let (version, r) = (p[0], &p[4..]);
        let (id, r) = match version {
            2 if r.len() >= 2 => (u32::from(u16::from_be_bytes([r[0], r[1]])), &r[2..]),
            3 if r.len() >= 4 => (u32::from_be_bytes(r[..4].try_into().ok()?), &r[4..]),
            _ => return None,
        };
        if r.len() < 6 || u16::from_be_bytes([r[0], r[1]]) != 0 {
            return None;
        }
        infos.push((id, [r[2], r[3], r[4], r[5]]));
        rest = after;
    }
    Some(infos)
}

fn parse_iref(payload: &[u8]) -> Option<Vec<([u8; 4], u32, u32)>> {
    let (version, flags, body) = full_box(payload)?;
    if flags != 0 || version > 1 {
        return None;
    }
    let id_len = if version == 0 { 2 } else { 4 };
    let uint = |b: &[u8], n: usize| -> Option<u64> {
        let mut v = 0u64;
        for &x in b.get(..n)? {
            v = v << 8 | u64::from(x);
        }
        Some(v)
    };
    let mut refs = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let (kind, p, after) = strict_box(rest)?;
        let from = uint(p, id_len)? as u32;
        let count = uint(&p[id_len..], 2)?;
        let mut at = id_len + 2;
        for _ in 0..count {
            let to = uint(&p[at..], id_len)? as u32;
            at += id_len;
            if from == to {
                return None;
            }
            if refs.len() as u64 >= MAX_ILOC_EXTENTS {
                return None;
            }
            refs.push((kind, from, to));
        }
        if at != p.len() {
            return None;
        }
        rest = after;
    }
    Some(refs)
}

const ALPHA_AUX_URN: &[u8] = b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha";

/// Checks the `iprp` children the way `avif-parse` does (only `ipco`/`ipma`, known property
/// boxes well formed, associations consumed exactly), returning the items associated with the
/// alpha auxiliary-type property.
fn validate_iprp(payload: &[u8]) -> Option<Vec<u32>> {
    let mut rest = payload;
    let mut seen = 0u64;
    let mut properties: Vec<bool> = Vec::new();
    let mut associations: Vec<(u32, u16)> = Vec::new();
    while !rest.is_empty() {
        seen += 1;
        if seen > MAX_BOXES {
            return None;
        }
        let (kind, p, after) = strict_box(rest)?;
        match &kind {
            b"ipco" => properties = validate_ipco(p)?,
            b"ipma" => associations = validate_ipma(p)?,
            _ => return None,
        }
        rest = after;
    }
    let mut alpha_items = Vec::new();
    for (item, index) in associations {
        if index != 0 && properties.get(usize::from(index - 1)) == Some(&true) {
            alpha_items.push(item);
        }
    }
    Some(alpha_items)
}

fn validate_ipco(payload: &[u8]) -> Option<Vec<bool>> {
    let mut rest = payload;
    let mut seen = 0u64;
    let mut properties = Vec::new();
    while !rest.is_empty() {
        seen += 1;
        if seen > MAX_BOXES {
            return None;
        }
        let (kind, p, after) = strict_box(rest)?;
        let is_alpha = match &kind {
            b"pixi" => {
                let (version, flags, body) = full_box(p)?;
                if version != 0 || flags != 0 || body.is_empty() {
                    return None;
                }
                let channels = usize::from(body[0]).min(16);
                if body.len() != 1 + channels {
                    return None;
                }
                false
            }
            b"auxC" => {
                let (version, flags, body) = full_box(p)?;
                if version != 0 || flags != 0 {
                    return None;
                }
                body.split(|&b| b == 0).next().unwrap_or(&[]) == ALPHA_AUX_URN
            }
            b"clli" if p.len() < 4 => return None,
            b"mdcv" if p.len() < 24 => return None,
            _ => false,
        };
        properties.push(is_alpha);
        rest = after;
    }
    Some(properties)
}

fn validate_ipma(payload: &[u8]) -> Option<Vec<(u32, u16)>> {
    let (version, flags, body) = full_box(payload)?;
    let mut c = SliceCursor { data: body, at: 0 };
    let count = c.uint(4)?;
    if count > MAX_ILOC_ITEMS {
        return None;
    }
    let id_len = if version == 0 { 2 } else { 4 };
    let index_len = if flags & 1 != 0 { 2 } else { 1 };
    let mut associations = Vec::new();
    for _ in 0..count {
        let item = c.uint(id_len)? as u32;
        let count = c.uint(1)?;
        for _ in 0..count {
            let raw = c.uint(index_len)? as u16;
            let index = if index_len == 2 { raw & 0x7fff } else { raw & 0x7f };
            if associations.len() as u64 >= MAX_ILOC_EXTENTS {
                return None;
            }
            associations.push((item, index));
        }
    }
    if c.at != c.data.len() {
        return None;
    }
    Some(associations)
}

struct SliceCursor<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> SliceCursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let s = self.data.get(self.at..end)?;
        self.at = end;
        Some(s)
    }

    fn uint(&mut self, n: usize) -> Option<u64> {
        if n == 0 {
            return Some(0);
        }
        let mut v = 0u64;
        for &x in self.take(n)? {
            v = v << 8 | u64::from(x);
        }
        Some(v)
    }
}

fn parse_iloc(
    payload: &[u8],
    primary_id: u32,
    alpha_id: Option<u32>,
) -> Option<(Vec<IlocExtent>, Option<Vec<IlocExtent>>)> {
    let (version, flags, body) = full_box(payload)?;
    if flags != 0 || version > 2 {
        return None;
    }
    let mut c = SliceCursor { data: body, at: 0 };
    let b0 = c.uint(1)? as u8;
    let (offset_size, length_size) = (b0 >> 4, b0 & 15);
    let b1 = c.uint(1)? as u8;
    let (base_size, index_size) = (b1 >> 4, b1 & 15);
    if !matches!(offset_size, 0 | 4 | 8)
        || !matches!(length_size, 0 | 4 | 8)
        || !matches!(base_size, 0 | 4 | 8)
        || (version >= 1 && !matches!(index_size, 0 | 4 | 8))
    {
        return None;
    }
    let item_count = if version < 2 { c.uint(2)? } else { c.uint(4)? };
    if item_count > MAX_ILOC_ITEMS {
        return None;
    }
    let mut primary_extents = Vec::new();
    let mut primary_found = false;
    let mut alpha_extents = alpha_id.map(|_| Vec::new());
    let mut alpha_found = false;
    let mut total_extents = 0u64;
    for _ in 0..item_count {
        let id = if version < 2 { c.uint(2)? } else { c.uint(4)? } as u32;
        let construction = if version == 0 {
            0
        } else {
            let method = (c.uint(2)? & 0xf) as u8;
            if method > 1 {
                return None;
            }
            method
        };
        if c.uint(2)? != 0 {
            return None;
        }
        let base_offset = c.uint(base_size as usize)?;
        let extent_count = c.uint(2)?;
        if extent_count < 1 {
            return None;
        }
        total_extents = total_extents.checked_add(extent_count)?;
        if total_extents > MAX_ILOC_EXTENTS {
            return None;
        }
        let is_primary = id == primary_id;
        let is_alpha = alpha_id == Some(id);
        if is_primary || is_alpha {
            if construction != 0 {
                return None;
            }
            if is_primary {
                primary_found = true;
            } else {
                alpha_found = true;
            }
        }
        for _ in 0..extent_count {
            if version >= 1 && index_size != 0 {
                c.uint(index_size as usize)?;
            }
            let offset = c.uint(offset_size as usize)?;
            let length = c.uint(length_size as usize)?;
            let start = base_offset.checked_add(offset)?;
            let end = if length == 0 { None } else { Some(start.checked_add(length)?) };
            if is_primary {
                primary_extents.push(IlocExtent { start, end });
            } else if is_alpha && let Some(extents) = &mut alpha_extents {
                extents.push(IlocExtent { start, end });
            }
        }
    }
    if c.at != c.data.len() || !primary_found {
        return None;
    }
    Some((primary_extents, if alpha_found { alpha_extents } else { None }))
}

/// Reads up to `limit` bytes (enough for an AV1 sequence header when `limit` is 64 KiB) of the
/// item's extents, validating every extent against the `mdat` boxes as `avif-parse` does. With
/// `limit = 0` it validates the extents without reading.
fn extents_prefix(
    stream: &mut SourceStream,
    extents: &[IlocExtent],
    mdats: &[(u64, u64)],
    limit: u64,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for extent in extents {
        let mut found = false;
        for &(mdat_start, mdat_len) in mdats {
            let mdat_end = mdat_start.checked_add(mdat_len)?;
            let (chunk_start, chunk_end) =
                if mdat_start == extent.start && (extent.end.is_none() || extent.end == Some(mdat_end)) {
                    (extent.start, mdat_end)
                } else if mdat_start <= extent.start && extent.start < mdat_end {
                    let end = extent.end.unwrap_or(mdat_end);
                    if end < extent.start || end > mdat_end {
                        return None;
                    }
                    (extent.start, end)
                } else {
                    continue;
                };
            found = true;
            if (out.len() as u64) < limit {
                let want = (chunk_end - chunk_start).min(limit - out.len() as u64);
                if want > 0 {
                    if !stream.seek_to(chunk_start) {
                        return None;
                    }
                    let chunk = stream.read_vec(want, limit as usize)?;
                    out.extend_from_slice(&chunk);
                }
            }
            break;
        }
        if !found {
            return None;
        }
    }
    Some(out)
}

/// Probe and decode both read the file through here, so they agree on size, orientation and
/// profile.
fn header(bytes: &[u8]) -> Result<Header> {
    let avif = avif_parse::read_avif(&mut &bytes[..]).map_err(err)?;
    let meta = avif.primary_item_metadata().map_err(err)?;
    Ok(Header {
        width: meta.max_frame_width.get(),
        height: meta.max_frame_height.get(),
        bit_depth: meta.bit_depth,
        has_alpha: avif.alpha_item.is_some(),
        props: ItemProperties::of_primary_item(bytes),
        sequence: sequence_colour(&avif.primary_item),
    })
}

/// Builds a header from the metadata and the first bytes of the primary item. Returns `None`
/// when the item was cut to a prefix and the AV1 sequence header might continue past it, so the
/// caller falls back to the full reference path.
fn header_from_item(facts: MetaFacts, primary: &[u8], total: u64) -> Result<Option<Header>> {
    let truncated = total > primary.len() as u64;
    let meta = match avif_parse::AV1Metadata::parse_av1_bitstream(primary) {
        Ok(meta) => meta,
        Err(_) if truncated => return Ok(None),
        Err(e) => return Err(err(e)),
    };
    let sequence = match sequence_colour(primary) {
        Some(c) => Some(c),
        None if truncated => return Ok(None),
        None => None,
    };
    Ok(Some(Header {
        width: meta.max_frame_width.get(),
        height: meta.max_frame_height.get(),
        bit_depth: meta.bit_depth,
        has_alpha: facts.has_alpha,
        props: facts.props,
        sequence,
    }))
}

/// Zero-copy header parse over the whole file, falling back to [`header`] for exotic `iloc`
/// constructions.
fn header_slice(bytes: &[u8]) -> Result<Header> {
    match avif_meta::header_slice_fast(bytes) {
        Ok(Fast::Found(s)) => {
            let (start, len) = s.primary;
            let end = start.checked_add(len).ok_or_else(|| err("bad iloc"))?;
            let slice = bytes.get(start..end).ok_or_else(|| err("bad iloc"))?;
            match header_from_item(s.facts, slice, len as u64)? {
                Some(h) => Ok(h),
                None => header(bytes),
            }
        }
        Ok(Fast::Fallback) => header(bytes),
        Err(e) => Err(err(e)),
    }
}

/// `avif-decode` scales every 10/12-bit channel, colour and alpha, to the full 16-bit range
/// (measured: 10-bit red 220/255 comes out as 56503 ≈ 220 × 257), so values are taken as is.
/// Pixels are written straight into the image's one buffer.
fn to_image_buf(img: Image) -> Result<ImageBuf> {
    fn fill<T: bytemuck::Pod>(
        (w, h): (usize, usize),
        format: PixelFormat,
        px: impl Iterator<Item = [T; 4]>,
    ) -> Result<ImageBuf> {
        ImageBuf::with_samples::<T>(w as u32, h as u32, format, |out| {
            for (o, p) in out.as_chunks_mut::<4>().0.iter_mut().zip(px) {
                o.copy_from_slice(&p);
            }
        })
    }
    use PixelFormat::{Rgba8, Rgba16};
    match img {
        Image::Rgba8(i) => fill((i.width(), i.height()), Rgba8, i.pixels().map(|p| [p.r, p.g, p.b, p.a])),
        Image::Rgb8(i) => fill((i.width(), i.height()), Rgba8, i.pixels().map(|p| [p.r, p.g, p.b, 255])),
        Image::Gray8(i) => {
            fill((i.width(), i.height()), Rgba8, i.pixels().map(|g| [g.value(), g.value(), g.value(), 255]))
        }
        Image::Rgba16(i) => fill((i.width(), i.height()), Rgba16, i.pixels().map(|p| [p.r, p.g, p.b, p.a])),
        Image::Rgb16(i) => fill((i.width(), i.height()), Rgba16, i.pixels().map(|p| [p.r, p.g, p.b, u16::MAX])),
        Image::Gray16(i) => {
            fill((i.width(), i.height()), Rgba16, i.pixels().map(|g| [g.value(), g.value(), g.value(), u16::MAX]))
        }
    }
}

impl Decoder for Rav1dAvifDecoder {
    fn info(&self) -> &DecoderInfo {
        &self.info
    }

    fn probe(&self, src: &Source, format: FormatId) -> Result<ImageInfo> {
        // For a tiny file on disk, one read is cheaper than opening a buffered reader and
        // seeking around; large files take the streaming path below.
        if src.path().is_some() && src.len().is_ok_and(|n| n <= 64 * 1024) {
            return Ok(info_from(&header(&src.read_all()?)?, format));
        }
        match avif_meta::probe_fast(src) {
            Ok(Fast::Found(p)) => {
                if let Some(h) = header_from_item(p.facts, &p.primary, p.primary_total)? {
                    return Ok(info_from(&h, format));
                }
            }
            Ok(Fast::Fallback) => {}
            Err(e) => return Err(err(e)),
        }
        Ok(info_from(&header(&src.read_all()?)?, format))
    }

    fn decode(&self, src: &Source, format: FormatId, cancel: &CancelToken) -> Result<Decoded> {
        cancel.check()?;
        let bytes = src.read_all()?;
        let h = header_slice(&bytes)?;
        let info = info_from(&h, format);
        let colour = h.colour();
        let hdr = matches!(colour, Colour::Hdr(_));
        let decoded_format = if h.bit_depth > 8 { PixelFormat::Rgba16 } else { PixelFormat::Rgba8 };
        ImageBuf::byte_len(h.width, h.height, if hdr { PixelFormat::RgbaF32 } else { decoded_format })?;
        cancel.check()?;
        let img = avif_decode::Decoder::from_avif(&bytes).and_then(|d| d.to_image()).map_err(err)?;
        let mut image = to_image_buf(img)?;
        cancel.check()?;
        if let (Some(seq), Some(nclx)) = (h.sequence, h.props.nclx)
            && !seq.monochrome
        {
            let from = (decoded_matrix(seq.cicp.matrix), seq.cicp.full_range);
            if let Some(converted) = rematrix(&image, from, (nclx.matrix, nclx.full_range), h.bit_depth) {
                image = converted;
            }
        }
        if let Colour::Hdr(c) = colour {
            cancel.check()?;
            // `avif-decode` has applied the YCbCr range: the samples are full-range R'G'B'
            image = cicp::to_scrgb(&image, Cicp { full_range: true, ..c })?;
        }
        cancel.check()?;
        Ok(Decoded::still(info, image))
    }
}

fn info_from(h: &Header, format: FormatId) -> ImageInfo {
    let (bits_per_channel, icc_profile) = match h.colour() {
        // float light: no profile describes it, and no encoder keeps it (saving in place would
        // flatten the highlights)
        Colour::Hdr(_) => (32, None),
        Colour::Sdr(icc) => (if h.bit_depth > 8 { 16 } else { 8 }, icc),
    };
    ImageInfo {
        format,
        codec: ID,
        width: h.width,
        height: h.height,
        frame_count: Some(1),
        has_alpha: h.has_alpha,
        bits_per_channel,
        orientation: h.props.orientation,
        icc_profile,
        exif: None,
    }
}

// ---- YCbCr matrices ----

/// The matrix `avif-decode` used for a sequence header's `matrix` (BT.601 for unspecified and
/// reserved ones).
fn decoded_matrix(matrix: u8) -> u8 {
    match matrix {
        0 | 1 | 4..=14 => matrix,
        _ => 6,
    }
}

/// Kr and Kb of the YCbCr matrices `avif-decode` decodes with its own coefficients.
fn kr_kb(matrix: u8) -> Option<(f32, f32)> {
    Some(match matrix {
        1 => (0.2126, 0.0722),
        4 => (0.30, 0.11),
        5 | 6 => (0.299, 0.114),
        7 => (0.212, 0.087),
        9 | 10 => (0.2627, 0.0593),
        _ => return None,
    })
}

/// R'G'B' decoded with YCbCr matrix and range `from` (`(matrix, full_range)`) as if decoded with
/// `to`: back to the YCbCr samples, then forward with the other matrix. `None` when they are the
/// same or either is not a Kr/Kb matrix (identity, YCgCo, …: those are left as decoded).
fn rematrix(img: &ImageBuf, from: (u8, bool), to: (u8, bool), depth: u8) -> Option<ImageBuf> {
    let (kf, kt) = (kr_kb(from.0)?, kr_kb(to.0)?);
    if kf == kt && from.1 == to.1 {
        return None;
    }
    let unit = f32::from(1u16 << depth.clamp(8, 12).saturating_sub(8));
    let max = 256.0 * unit - 1.0;
    // a YCbCr sample (normalised code) from Y and a colour difference, and back
    let code = |full: bool, v: f32, chroma: bool| match (full, chroma) {
        (true, false) => v,
        (true, true) => v + 0.5,
        (false, false) => (16.0 * unit + 219.0 * unit * v) / max,
        (false, true) => (128.0 * unit + 224.0 * unit * v) / max,
    };
    let value = |full: bool, c: f32, chroma: bool| match (full, chroma) {
        (true, false) => c,
        (true, true) => c - 0.5,
        (false, false) => (c * max - 16.0 * unit) / (219.0 * unit),
        (false, true) => (c * max - 128.0 * unit) / (224.0 * unit),
    };
    let convert = |rgb: [f32; 3]| -> [f32; 3] {
        let (kr, kb) = kf;
        let y = kr * rgb[0] + (1.0 - kr - kb) * rgb[1] + kb * rgb[2];
        let (cb, cr) = ((rgb[2] - y) / (2.0 * (1.0 - kb)), (rgb[0] - y) / (2.0 * (1.0 - kr)));
        let [y, cb, cr] = [code(from.1, y, false), code(from.1, cb, true), code(from.1, cr, true)];
        let [y, cb, cr] = [value(to.1, y, false), value(to.1, cb, true), value(to.1, cr, true)];
        let (kr, kb) = kt;
        let (r, b) = (y + 2.0 * (1.0 - kr) * cr, y + 2.0 * (1.0 - kb) * cb);
        let g = (y - kr * r - kb * b) / (1.0 - kr - kb);
        [r, g, b].map(|v| v.clamp(0.0, 1.0))
    };
    let (w, h) = (img.width(), img.height());
    match img.format() {
        PixelFormat::Rgba8 => ImageBuf::with_samples::<u8>(w, h, PixelFormat::Rgba8, |out| {
            for (o, p) in out.as_chunks_mut::<4>().0.iter_mut().zip(img.data().as_chunks::<4>().0) {
                let [r, g, b] = convert([p[0], p[1], p[2]].map(|v| f32::from(v) / 255.0));
                *o = [r, g, b, 1.0].map(|v| (v * 255.0 + 0.5) as u8);
                o[3] = p[3];
            }
        }),
        PixelFormat::Rgba16 => {
            let src: &[u16] = bytemuck::cast_slice(img.data());
            ImageBuf::with_samples::<u16>(w, h, PixelFormat::Rgba16, |out| {
                for (o, p) in out.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                    let [r, g, b] = convert([p[0], p[1], p[2]].map(|v| f32::from(v) / 65535.0));
                    *o = [r, g, b, 1.0].map(|v| (v * 65535.0 + 0.5) as u16);
                    o[3] = p[3];
                }
            })
        }
        PixelFormat::RgbaF32 => return None,
    }
    .ok()
}

// ---- AV1 sequence header ----

/// The colour description of an AV1 sequence header (AV1 spec 5.5.2 `color_config`).
#[derive(Clone, Copy, Debug, PartialEq)]
struct SequenceColour {
    /// `full_range` is the header's `color_range`.
    cicp: Cicp,
    monochrome: bool,
}

/// Bounds-checked big-endian bit reads.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<bool> {
        let byte = self.data.get(self.pos / 8)?;
        let b = byte >> (7 - self.pos % 8) & 1;
        self.pos += 1;
        Some(b != 0)
    }

    fn f(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | u32::from(self.bit()?);
        }
        Some(v)
    }

    fn flag(&mut self) -> Option<bool> {
        self.bit()
    }

    fn uvlc(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.bit()? {
            zeros += 1;
            if zeros >= 32 {
                return Some(u32::MAX);
            }
        }
        Some(self.f(zeros)? + ((1u32 << zeros) - 1))
    }
}

/// The colour description of the first sequence header OBU in `av1` (an AVIF item's data: OBUs
/// with size fields); `None` when there is none or it is cut short.
fn sequence_colour(av1: &[u8]) -> Option<SequenceColour> {
    let mut rest = av1;
    // a sequence header leads the item; a few OBUs (temporal delimiter, metadata) may precede it
    for _ in 0..16 {
        let &header = rest.first()?;
        let kind = header >> 3 & 0xf;
        let mut at = 1 + usize::from(header & 4 != 0);
        let size = if header & 2 != 0 {
            let mut size = 0u64;
            for i in 0..8 {
                let b = *rest.get(at)?;
                at += 1;
                size |= u64::from(b & 0x7f) << (7 * i);
                if b & 0x80 == 0 {
                    break;
                }
            }
            usize::try_from(size).ok()?
        } else {
            rest.len().checked_sub(at)?
        };
        let payload = rest.get(at..at.checked_add(size)?)?;
        if kind == 1 {
            return parse_sequence_header(payload);
        }
        rest = &rest[at + size..];
    }
    None
}

fn parse_sequence_header(payload: &[u8]) -> Option<SequenceColour> {
    let mut b = Bits { data: payload, pos: 0 };
    let profile = b.f(3)?;
    let _still_picture = b.flag()?;
    let reduced = b.flag()?;
    if reduced {
        b.f(5)?; // seq_level_idx[0]
    } else {
        let mut decoder_model_info = false;
        let mut buffer_delay_length = 0;
        if b.flag()? {
            // timing_info
            b.f(32)?;
            b.f(32)?;
            if b.flag()? {
                b.uvlc()?;
            }
            decoder_model_info = b.flag()?;
            if decoder_model_info {
                buffer_delay_length = b.f(5)? + 1;
                b.f(32)?;
                b.f(5)?;
                b.f(5)?;
            }
        }
        let initial_display_delay = b.flag()?;
        for _ in 0..=b.f(5)? {
            b.f(12)?; // operating_point_idc
            if b.f(5)? > 7 {
                b.flag()?; // seq_tier
            }
            if decoder_model_info && b.flag()? {
                b.f(buffer_delay_length)?;
                b.f(buffer_delay_length)?;
                b.flag()?;
            }
            if initial_display_delay && b.flag()? {
                b.f(4)?;
            }
        }
    }
    let (width_bits, height_bits) = (b.f(4)? + 1, b.f(4)? + 1);
    b.f(width_bits)?;
    b.f(height_bits)?;
    if !reduced && b.flag()? {
        // frame_id_numbers_present: delta and additional frame id lengths
        b.f(4)?;
        b.f(3)?;
    }
    b.f(3)?; // 128x128 superblocks, filter intra, intra edge filter
    if !reduced {
        b.f(4)?; // interintra compound, masked compound, warped motion, dual filter
        let order_hint = b.flag()?;
        if order_hint {
            b.f(2)?; // jnt_comp, ref_frame_mvs
        }
        let force_screen_content_tools = if b.flag()? { 2 } else { b.f(1)? };
        if force_screen_content_tools > 0 && !b.flag()? {
            b.f(1)?; // seq_force_integer_mv
        }
        if order_hint {
            b.f(3)?;
        }
    }
    b.f(3)?; // superres, cdef, restoration
    // color_config
    let high_bitdepth = b.flag()?;
    if profile == 2 && high_bitdepth {
        b.flag()?; // twelve_bit
    }
    let monochrome = profile != 1 && b.flag()?;
    let (mut primaries, mut transfer, mut matrix) = (cicp::UNSPECIFIED, cicp::UNSPECIFIED, cicp::UNSPECIFIED);
    if b.flag()? {
        primaries = b.f(8)? as u8;
        transfer = b.f(8)? as u8;
        matrix = b.f(8)? as u8;
    }
    let full_range = if !monochrome
        && primaries == cicp::PRIMARIES_BT709
        && transfer == cicp::TRANSFER_SRGB
        && matrix == cicp::MATRIX_IDENTITY
    {
        true
    } else {
        b.flag()?
    };
    Some(SequenceColour { cicp: Cicp { primaries, transfer, matrix, full_range }, monochrome })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes bits most significant first.
    #[derive(Default)]
    struct BitWriter {
        bytes: Vec<u8>,
        n: usize,
    }

    impl BitWriter {
        fn put(&mut self, v: u32, bits: u32) -> &mut Self {
            for i in (0..bits).rev() {
                if self.n.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                if v >> i & 1 != 0 {
                    *self.bytes.last_mut().unwrap() |= 0x80 >> (self.n % 8);
                }
                self.n += 1;
            }
            self
        }
    }

    /// A reduced still-picture sequence header OBU with these code points (8-bit 4:2:0).
    fn reduced_header(description: Option<(u8, u8, u8)>, full_range: bool) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.put(0, 3).put(1, 1).put(1, 1).put(8, 5); // profile 0, still, reduced, level
        w.put(15, 4).put(15, 4).put(99, 16).put(49, 16); // 100x50
        w.put(0, 3).put(0, 3); // tools; superres, cdef, restoration
        w.put(0, 1).put(0, 1); // 8-bit, not monochrome
        match description {
            Some((p, t, m)) => {
                w.put(1, 1).put(p.into(), 8).put(t.into(), 8).put(m.into(), 8);
            }
            None => {
                w.put(0, 1);
            }
        }
        w.put(full_range.into(), 1).put(0, 2).put(0, 1).put(0, 1); // range, chroma position, uv delta, film grain
        // OBU header: type 1 (sequence header), with a size field
        let mut obu = vec![0x0a, w.bytes.len() as u8];
        obu.extend(w.bytes);
        obu
    }

    #[test]
    fn sequence_header_colour_is_read() {
        let td = [0x12, 0]; // a temporal delimiter (type 2) first
        let obu = [&td[..], &reduced_header(Some((9, 16, 9)), true)].concat();
        let c = sequence_colour(&obu).unwrap();
        assert_eq!(c.cicp, Cicp { primaries: 9, transfer: 16, matrix: 9, full_range: true });
        assert!(!c.monochrome);
        let c = sequence_colour(&reduced_header(None, false)).unwrap();
        assert_eq!(c.cicp, Cicp { primaries: 2, transfer: 2, matrix: 2, full_range: false });
        // sRGB code points imply full range without a flag
        let c = sequence_colour(&reduced_header(Some((1, 13, 0)), false)).unwrap();
        assert!(c.cicp.full_range);
        // cut short, or no sequence header at all
        let obu = reduced_header(Some((9, 16, 9)), true);
        for end in 0..obu.len() - 1 {
            assert_eq!(sequence_colour(&obu[..end]), None, "{end}");
        }
        assert_eq!(sequence_colour(&td), None);
        assert_eq!(sequence_colour(&[]), None);
    }

    #[test]
    fn rematrix_turns_bt601_decoded_pixels_into_bt2020_ones() {
        // a colour decoded with BT.601 full range, then as BT.2020 full range: the luma stays,
        // the colour difference scales by the other coefficients
        let img = ImageBuf::new(2, 1, PixelFormat::Rgba8, vec![128, 128, 128, 255, 200, 60, 30, 77]).unwrap();
        let out = rematrix(&img, (6, true), (9, true), 8).unwrap();
        assert_eq!(&out.data()[..4], &[128, 128, 128, 255], "grey stays grey");
        assert_eq!(out.data()[7], 77, "alpha kept");
        assert_ne!(&out.data()[4..7], &[200, 60, 30]);
        // there and back again
        let back = rematrix(&out, (9, true), (6, true), 8).unwrap();
        for (a, b) in back.data()[4..7].iter().zip([200u8, 60, 30]) {
            assert!(a.abs_diff(b) <= 2, "{:?}", back.data());
        }
        // limited → full range stretches black and white apart
        let grey = ImageBuf::new(1, 1, PixelFormat::Rgba8, vec![16, 16, 16, 255]).unwrap();
        let full = rematrix(&grey, (6, true), (6, false), 8).unwrap();
        assert!(full.data()[..3].iter().all(|&v| v <= 1), "{:?}", full.data());
        assert!(rematrix(&img, (6, true), (5, true), 8).is_none(), "same coefficients");
        assert!(rematrix(&img, (0, true), (9, true), 8).is_none(), "identity is left as decoded");
    }

    // ---- streaming / zero-copy header exactness ----

    use iv_core::{Error as CoreError, FormatId};

    fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut b = u32::try_from(8 + payload.len()).unwrap().to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(payload);
        b
    }

    fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut p = vec![version];
        p.extend_from_slice(&flags.to_be_bytes()[1..]);
        p.extend_from_slice(body);
        bx(kind, &p)
    }

    /// A minimal valid single-item AVIF (ftyp + meta + mdat) whose primary item is `seq`, with
    /// an optional `colr` `nclx` property attached to it.
    fn small_avif(seq: &[u8], nclx: Option<(u8, u8, u8, bool)>) -> Vec<u8> {
        let ftyp = bx(b"ftyp", b"avif\0\0\0\0mif1");
        let pitm = full(b"pitm", 0, 0, &1u16.to_be_bytes());
        let infe = full(b"infe", 2, 0, &[&1u16.to_be_bytes()[..], &0u16.to_be_bytes(), b"av01"].concat());
        let iinf = full(b"iinf", 0, 0, &[&1u16.to_be_bytes()[..], &infe].concat());
        let colr = nclx.map(|(p, t, m, full_range)| {
            bx(
                b"colr",
                &[
                    b"nclx".as_slice(),
                    &u16::from(p).to_be_bytes(),
                    &u16::from(t).to_be_bytes(),
                    &u16::from(m).to_be_bytes(),
                    &[if full_range { 0x80 } else { 0 }],
                ]
                .concat(),
            )
        });
        let ipco = bx(b"ipco", colr.as_deref().unwrap_or_default());
        let mut ipma_body = if colr.is_some() { 1u32 } else { 0u32 }.to_be_bytes().to_vec();
        if colr.is_some() {
            ipma_body.extend_from_slice(&1u16.to_be_bytes());
            ipma_body.push(1); // one association
            ipma_body.push(1); // index 1
        }
        let ipma = full(b"ipma", 0, 0, &ipma_body);
        let iprp = bx(b"iprp", &[ipco, ipma].concat());
        let iloc_payload = |base: u32| {
            // offset_size 0, length_size 4, base_size 4; version 0 (file offsets), one item with
            // one extent of `seq.len()` bytes starting at `base`.
            let mut b = vec![0x04, 0x40];
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&0u16.to_be_bytes());
            b.extend_from_slice(&base.to_be_bytes());
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&(seq.len() as u32).to_be_bytes());
            b
        };
        let iloc0 = full(b"iloc", 0, 0, &iloc_payload(0));
        let meta0 = bx(b"meta", &[&[0u8; 4][..], &pitm, &iinf, &iloc0, &iprp].concat());
        let mdat_payload_start = (ftyp.len() + meta0.len() + 8) as u32;
        let iloc = full(b"iloc", 0, 0, &iloc_payload(mdat_payload_start));
        let meta = bx(b"meta", &[&[0u8; 4][..], &pitm, &iinf, &iloc, &iprp].concat());
        assert_eq!(meta.len(), meta0.len());
        [ftyp, meta, bx(b"mdat", seq)].concat()
    }

    #[test]
    fn streaming_hdr_cicp_matches_avif_parse_on_valid_and_cut_files() {
        let sdr_seq = reduced_header(None, false);
        let pq_seq = reduced_header(Some((9, 16, 9)), true);
        let hlg_seq = reduced_header(Some((9, 18, 9)), true);
        let pq: Option<(u8, u8, u8, bool)> = Some((9, 16, 9, true));
        let sdr: Option<(u8, u8, u8, bool)> = Some((9, 13, 9, true));
        let srgb: Option<(u8, u8, u8, bool)> = Some((1, 13, 0, true));
        let cases = [
            (pq_seq.clone(), None, Some(cicp::TRANSFER_PQ)),
            (sdr_seq.clone(), None, None),
            (hlg_seq, None, Some(cicp::TRANSFER_HLG)),
            (sdr_seq.clone(), pq, Some(cicp::TRANSFER_PQ)),
            (sdr_seq.clone(), sdr, None),
            (pq_seq.clone(), srgb, None),
        ];
        for (seq, nclx, want) in cases {
            let file = small_avif(&seq, nclx);
            let old = hdr_cicp(&file);
            let new = hdr_cicp_source(&Source::from_bytes("a.avif", file.clone()));
            assert_eq!(old.map(|c| c.transfer), want, "old, nclx={nclx:?}");
            assert_eq!(new, old, "streaming vs slice, nclx={nclx:?}");
            for end in 0..file.len() {
                let cut = &file[..end];
                let new = hdr_cicp_source(&Source::from_bytes("cut.avif", cut.to_vec()));
                assert_eq!(new, None, "cut at {end}, nclx={nclx:?}");
            }
        }
    }

    fn irot(angle: u8) -> Vec<u8> {
        bx(b"irot", &[angle])
    }

    fn imir(axis: u8) -> Vec<u8> {
        bx(b"imir", &[axis])
    }

    fn colr_icc(icc: &[u8]) -> Vec<u8> {
        bx(b"colr", &[b"prof".as_slice(), icc].concat())
    }

    fn colr_nclx() -> Vec<u8> {
        bx(b"colr", &[b"nclx".as_slice(), &[0, 1, 0, 13, 0, 6, 0x80]].concat())
    }

    fn children32(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
        let mut out = Vec::new();
        let mut rest = data;
        while !rest.is_empty() {
            let size = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            assert!(size >= 8 && size <= rest.len(), "test helper handles only 32-bit box sizes");
            out.push((rest[4..8].try_into().unwrap(), &rest[..size]));
            rest = &rest[size..];
        }
        out
    }

    fn uint(b: &[u8]) -> u64 {
        b.iter().fold(0, |v, &x| v << 8 | x as u64)
    }

    fn extended_ipma(ipma: &[u8], item: u32, extra: &[u16]) -> Vec<u8> {
        let (version, flags) = (ipma[8], uint(&ipma[9..12]));
        let mut r = &ipma[12..];
        let mut take = |n: usize| {
            let (a, b) = r.split_at(n);
            r = b;
            uint(a)
        };
        let id_len = if version == 0 { 2 } else { 4 };
        let index_len = if flags & 1 != 0 { 2 } else { 1 };
        let count = take(4);
        let mut body = (count as u32).to_be_bytes().to_vec();
        let mut found = false;
        for _ in 0..count {
            let id = take(id_len);
            let mut indices: Vec<u16> = (0..take(1))
                .map(|_| {
                    let v = take(index_len) as u16;
                    if index_len == 1 { (v & 0x80) << 8 | (v & 0x7f) } else { v }
                })
                .collect();
            if id == item as u64 {
                indices.extend_from_slice(extra);
                found = true;
            }
            body.extend_from_slice(&id.to_be_bytes()[8 - id_len..]);
            body.push(u8::try_from(indices.len()).unwrap());
            indices.iter().for_each(|i| body.extend_from_slice(&i.to_be_bytes()));
        }
        assert!(found, "the primary item has an ipma entry");
        let mut payload = vec![version, 0, 0, (flags | 1) as u8];
        payload.extend_from_slice(&body);
        bx(b"ipma", &payload)
    }

    fn with_properties(avif: &[u8], props: &[Vec<u8>]) -> Vec<u8> {
        let top = split_top32(avif);
        let meta_at = top.iter().position(|(k, _)| *k == b"meta").expect("a meta box");
        let meta = top[meta_at].1;
        let meta_end: usize = top[..=meta_at].iter().map(|(_, b)| b.len()).sum();
        let parts = children32(&meta[12..]);
        let pitm = parts.iter().find(|(k, _)| *k == *b"pitm").expect("pitm").1;
        let primary = if pitm[8] == 0 { uint(&pitm[12..14]) } else { uint(&pitm[12..16]) } as u32;
        let iprp = parts.iter().find(|(k, _)| *k == *b"iprp").expect("iprp").1;
        let iprp_parts = children32(&iprp[8..]);
        let ipco = iprp_parts.iter().find(|(k, _)| *k == *b"ipco").expect("ipco").1;
        let existing = children32(&ipco[8..]).len();
        let extra: Vec<u16> = props
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let essential = if matches!(&p[4..8], b"irot" | b"imir") { 0x8000 } else { 0 };
                essential | u16::try_from(existing + 1 + i).unwrap()
            })
            .collect();
        let new_iprp_payload: Vec<u8> = iprp_parts
            .iter()
            .flat_map(|(k, b)| match k {
                b"ipco" => bx(b"ipco", &[&ipco[8..], &props.concat()].concat()),
                b"ipma" => extended_ipma(b, primary, &extra),
                _ => b.to_vec(),
            })
            .collect();
        let new_iprp = bx(b"iprp", &new_iprp_payload);
        let delta = (new_iprp.len() - iprp.len()) as i64;
        let mut meta_payload = meta[8..12].to_vec();
        for (k, b) in &parts {
            match k {
                b"iprp" => meta_payload.extend_from_slice(&new_iprp),
                b"iloc" => meta_payload.extend_from_slice(&shift_iloc(b, delta)),
                _ => meta_payload.extend_from_slice(b),
            }
        }
        let new_meta = bx(b"meta", &meta_payload);
        assert_eq!(new_meta.len() as i64, meta.len() as i64 + delta);
        [&avif[..meta_end - meta.len()], &new_meta, &avif[meta_end..]].concat()
    }

    fn fixture_bytes(name: &str) -> Vec<u8> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/avif").join(name);
        std::fs::read(p).unwrap()
    }

    fn assert_headers_eq(a: &Header, b: &Header, ctx: &str) {
        assert_eq!(
            (a.width, a.height, a.bit_depth, a.has_alpha),
            (b.width, b.height, b.bit_depth, b.has_alpha),
            "{ctx}"
        );
        assert_eq!(a.props, b.props, "{ctx}: props");
        assert_eq!(a.sequence, b.sequence, "{ctx}: sequence");
    }

    fn info_eq(a: &ImageInfo, b: &ImageInfo) {
        assert_eq!(a.format, b.format);
        assert_eq!(a.codec, b.codec);
        assert_eq!((a.width, a.height), (b.width, b.height));
        assert_eq!(a.frame_count, b.frame_count);
        assert_eq!(a.has_alpha, b.has_alpha);
        assert_eq!(a.bits_per_channel, b.bits_per_channel);
        assert_eq!(a.orientation, b.orientation);
        assert_eq!(a.icc_profile, b.icc_profile);
        assert_eq!(a.exif, b.exif);
    }

    /// Compares `header_slice` and `Rav1dAvifDecoder::probe` against the reference `header`.
    /// The reference dependency has debug assertions that panic on some truncated files, so a
    /// reference panic counts as a rejection.
    fn assert_matches_reference(bytes: &[u8], label: &str) {
        let reference = std::panic::catch_unwind(|| header(bytes));
        let slice = header_slice(bytes);
        let dec = Rav1dAvifDecoder::default();
        let mem = Source::from_bytes("t.avif", bytes.to_vec());
        let probed = dec.probe(&mem, FormatId::Avif);
        match reference {
            Ok(Ok(want)) => {
                let got = slice.unwrap_or_else(|e| panic!("{label}: streaming failed: {e}"));
                assert_headers_eq(&want, &got, label);
                let info = info_from(&want, FormatId::Avif);
                let got_info = probed.unwrap_or_else(|e| panic!("{label}: probe failed: {e}"));
                info_eq(&info, &got_info);
            }
            _ => {
                assert!(slice.is_err(), "{label}: streaming accepted a corrupt file");
                assert!(matches!(probed, Err(CoreError::Decode { .. })), "{label}: probe accepted corrupt: {probed:?}");
            }
        }
    }

    fn assert_fast_file(bytes: &[u8], label: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.avif");
        std::fs::write(&path, bytes).unwrap();
        let src = Source::from_path(&path);
        match avif_meta::probe_fast(&src).unwrap_or_else(|e| panic!("{label}: probe_fast: {e}")) {
            Fast::Found(p) => {
                let h = header_from_item(p.facts, &p.primary, p.primary_total).unwrap().unwrap();
                let want = header(bytes).unwrap();
                assert_headers_eq(&want, &h, label);
            }
            Fast::Fallback => panic!("{label}: expected the fast file path"),
        }
        let dec = Rav1dAvifDecoder::default();
        let want = info_from(&header(bytes).unwrap(), FormatId::Avif);
        info_eq(&want, &dec.probe(&src, FormatId::Avif).unwrap());
    }

    fn split_top32(data: &[u8]) -> Vec<(&[u8], &[u8])> {
        let mut out = Vec::new();
        let mut rest = data;
        while !rest.is_empty() {
            let sz = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            out.push((&rest[4..8], &rest[..sz]));
            rest = &rest[sz..];
        }
        out
    }

    fn with_size(kind: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut b = u32::try_from(8 + payload.len()).unwrap().to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(payload);
        b
    }

    fn shift_iloc(iloc: &[u8], delta: i64) -> Vec<u8> {
        let mut out = iloc.to_vec();
        let version = out[8];
        let mut at = 12;
        let (os, ls) = ((out[at] >> 4) as usize, (out[at] & 15) as usize);
        let (bs, is) = ((out[at + 1] >> 4) as usize, (out[at + 1] & 15) as usize);
        at += 2;
        let count = if version < 2 {
            let c = u16::from_be_bytes([out[at], out[at + 1]]) as usize;
            at += 2;
            c
        } else {
            let c = u32::from_be_bytes(out[at..at + 4].try_into().unwrap()) as usize;
            at += 4;
            c
        };
        let adjust = |out: &mut Vec<u8>, at: usize, n: usize| {
            assert!(n == 4 || n == 8);
            let old = if n == 4 {
                u32::from_be_bytes(out[at..at + 4].try_into().unwrap()) as u64
            } else {
                u64::from_be_bytes(out[at..at + 8].try_into().unwrap())
            };
            let new = (old as i64 + delta) as u64;
            let bytes = new.to_be_bytes();
            out[at..at + n].copy_from_slice(&bytes[8 - n..]);
        };
        for _ in 0..count {
            at += if version < 2 { 2 } else { 4 };
            if version >= 1 {
                at += 2;
            }
            at += 2;
            if bs > 0 {
                adjust(&mut out, at, bs);
                at += bs;
            }
            let ext = u16::from_be_bytes([out[at], out[at + 1]]) as usize;
            at += 2;
            for _ in 0..ext {
                if version >= 1 && is > 0 {
                    at += is;
                }
                if bs == 0 {
                    adjust(&mut out, at, os);
                }
                at += os + ls;
            }
        }
        out
    }

    fn rebuild_meta(meta: &[u8], delta: i64) -> Vec<u8> {
        let mut payload = meta[8..12].to_vec();
        for (kind, whole) in split_top32(&meta[12..]) {
            if kind == b"iloc" {
                payload.extend_from_slice(&shift_iloc(whole, delta));
            } else {
                payload.extend_from_slice(whole);
            }
        }
        with_size(b"meta", &payload)
    }

    fn move_meta_after_mdat(src: &[u8]) -> Vec<u8> {
        let top = split_top32(src);
        let meta = top.iter().find(|(k, _)| *k == b"meta").unwrap().1;
        let shifted = rebuild_meta(meta, -(meta.len() as i64));
        let mut out = Vec::new();
        for (kind, whole) in &top {
            if *kind != b"meta" {
                out.extend_from_slice(whole);
            }
        }
        out.extend_from_slice(&shifted);
        out
    }

    fn large_size_boxes(src: &[u8]) -> Vec<u8> {
        let top = split_top32(src);
        let mdat_idx = top.iter().position(|(k, _)| *k == b"mdat").unwrap();
        let old_start: usize = top[..mdat_idx].iter().map(|(_, w)| w.len()).sum::<usize>() + 8;
        let new_start = old_start + 8 * mdat_idx + 8;
        let delta = (new_start - old_start) as i64;
        let mut out = Vec::new();
        for (kind, whole) in &top {
            let fixed = if *kind == b"meta" { rebuild_meta(whole, delta) } else { whole.to_vec() };
            let payload = &fixed[8..];
            out.extend_from_slice(&1u32.to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(&(16 + payload.len() as u64).to_be_bytes());
            out.extend_from_slice(payload);
        }
        out
    }

    fn mutate_colr(bytes: &[u8], kind: &[u8; 4], body: Option<[u8; 7]>) -> Vec<u8> {
        let mut out = bytes.to_vec();
        let at = out.windows(8).position(|w| w == b"colrnclx").unwrap();
        out[at + 4..at + 8].copy_from_slice(kind);
        if let Some(body) = body {
            out[at + 8..at + 15].copy_from_slice(&body);
        }
        out
    }

    #[test]
    fn streaming_header_matches_reference_on_all_fixtures() {
        for name in ["alpha.avif", "alpha10.avif", "bt601-patches.avif", "opaque.avif"] {
            let bytes = fixture_bytes(name);
            assert_matches_reference(&bytes, name);
            assert_fast_file(&bytes, name);
        }
    }

    #[test]
    fn streaming_header_matches_reference_on_adverse_valid_layouts() {
        let opaque = fixture_bytes("opaque.avif");
        let alpha = fixture_bytes("alpha.avif");
        let post = move_meta_after_mdat(&opaque);
        assert_matches_reference(&post, "post-mdat meta");
        assert_fast_file(&post, "post-mdat meta file");
        let large = large_size_boxes(&opaque);
        assert_matches_reference(&large, "64-bit largesize");
        assert_fast_file(&large, "64-bit largesize file");
        // the post-mdat meta moved before mdat again by the large-size builder is still valid
        let large_alpha = large_size_boxes(&alpha);
        assert_matches_reference(&large_alpha, "64-bit alpha");
        assert_fast_file(&large_alpha, "64-bit alpha file");

        // colr: ICC (prof), PQ and HLG nclx, in-place on the fixture's colr box
        let icc = mutate_colr(&opaque, b"prof", None);
        assert_matches_reference(&icc, "colr prof ICC");
        let pq = mutate_colr(&opaque, b"nclx", Some([0, 9, 0, 16, 0, 9, 0x80]));
        assert_matches_reference(&pq, "colr PQ");
        assert_eq!(hdr_cicp(&pq), Some(Cicp { primaries: 9, transfer: 16, matrix: 9, full_range: true }));
        let hlg = mutate_colr(&opaque, b"nclx", Some([0, 9, 0, 18, 0, 9, 0x80]));
        assert_matches_reference(&hlg, "colr HLG");
        assert_eq!(hdr_cicp(&hlg), Some(Cicp { primaries: 9, transfer: 18, matrix: 9, full_range: true }));
        assert_eq!(hdr_cicp(&opaque), None);

        // all 12 irot/imir combinations, with ICC and nclx beside them
        let p3 = vec![0xAA; 8];
        for angle in 0..4u8 {
            for axis in [None, Some(0u8), Some(1u8)] {
                let mut list = vec![colr_icc(&p3), colr_nclx(), irot(angle)];
                list.extend(axis.map(imir));
                let file = with_properties(&opaque, &list);
                let label = format!("irot {angle} imir {axis:?}");
                assert_matches_reference(&file, &label);
                if angle == 1 && axis == Some(1) {
                    assert_fast_file(&file, "irot/imir/colr file");
                }
            }
        }
        // alpha fixture with properties too (alpha + colr + rotation)
        let af = with_properties(&alpha, &[colr_icc(&p3), irot(3), imir(0)]);
        assert_matches_reference(&af, "alpha with properties");
        assert_fast_file(&af, "alpha with properties file");
    }

    #[test]
    fn streaming_header_matches_reference_on_truncations_and_malformed_files() {
        let opaque = fixture_bytes("opaque.avif");
        let alpha = fixture_bytes("alpha.avif");
        for (name, bytes) in [("opaque", &opaque), ("alpha", &alpha)] {
            for end in 0..=bytes.len() {
                assert_matches_reference(&bytes[..end], &format!("{name} prefix {end}"));
            }
        }
        // targeted malformed boxes
        assert_matches_reference(&[], "empty");
        assert_matches_reference(b"not a box at all", "garbage");
        let mut zero = opaque.clone();
        zero[..4].copy_from_slice(&0u32.to_be_bytes());
        assert_matches_reference(&zero, "size 0 box");
        let mut small = opaque.clone();
        small[..4].copy_from_slice(&4u32.to_be_bytes());
        assert_matches_reference(&small, "size 4 box");
        let mut huge = opaque.clone();
        huge[32..36].copy_from_slice(&0xffff_fff0u32.to_be_bytes());
        assert_matches_reference(&huge, "huge meta");
        let mut bad_brand = opaque.clone();
        bad_brand[8..12].copy_from_slice(b"heic");
        assert_matches_reference(&bad_brand, "wrong brand");
        let mut anim = opaque.clone();
        anim[8..12].copy_from_slice(b"avis");
        assert_matches_reference(&anim, "avis");
        let mut meta_ver = opaque.clone();
        meta_ver[40] = 1;
        assert_matches_reference(&meta_ver, "meta version 1");
        let mut grid = opaque.clone();
        let at = grid.windows(4).position(|w| w == b"av01").unwrap();
        grid[at..at + 4].copy_from_slice(b"grid");
        assert_matches_reference(&grid, "grid primary");
        let mut iloc_bad = opaque.clone();
        let at = iloc_bad.windows(4).position(|w| w == b"iloc").unwrap();
        iloc_bad[at + 8] = 0x34;
        assert_matches_reference(&iloc_bad, "invalid iloc field size");
        let mut iloc_cross = opaque.clone();
        let at = iloc_cross.windows(4).position(|w| w == b"iloc").unwrap();
        let len_at = at + 22;
        iloc_cross[len_at..len_at + 4].copy_from_slice(&1000u32.to_be_bytes());
        assert_matches_reference(&iloc_cross, "extent crosses mdat");
        let mut second_meta = opaque.clone();
        let meta = split_top32(&opaque).into_iter().find(|(k, _)| *k == b"meta").unwrap().1.to_vec();
        second_meta.extend_from_slice(&meta);
        assert_matches_reference(&second_meta, "second meta");
        let mut ftyp_only = opaque.clone();
        ftyp_only.truncate(32);
        assert_matches_reference(&ftyp_only, "missing meta");
        // single-byte corruptions of the meta box
        for i in 32..281 {
            for v in [0x00u8, 0xff] {
                let mut g = opaque.clone();
                g[i] = v;
                assert_matches_reference(&g, &format!("meta byte {i} = {v}"));
            }
        }
    }
}

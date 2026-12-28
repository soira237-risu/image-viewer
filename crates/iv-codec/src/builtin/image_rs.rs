//! The `image` crate's pure-Rust decoders: PNG, GIF, WebP, BMP, ICO, TIFF, TGA, PNM, QOI, DDS,
//! OpenEXR, Radiance HDR — and JPEG as a fallback behind zune-jpeg.
//!
//! A still PNG's `cICP` chunk (PNG 3rd edition) describes its colour by code points and takes
//! precedence over an `iCCP` profile: with an HDR transfer (PQ, HLG) the pixels become linear
//! float light, 1.0 = SDR white ([`crate::cicp::to_scrgb`]); with wide-gamut SDR primaries they
//! get a profile made from the code points ([`Cicp::sdr_icc`]).

use std::io::{self, BufRead, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::Duration;

use image::codecs::gif::GifDecoder;
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::{AnimationDecoder, ColorType, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use iv_core::{
    CancelToken, Error, FormatId, ImageBuf, ImageInfo, MAX_BUFFER_BYTES, Orientation, PixelFormat, Result, Source,
    SourceReader,
};

use crate::cicp::{self, Cicp};
use crate::decoder::{Animation, AnimationFrame, Decoded, Decoder, DecoderInfo, FirstFrame};

/// The `cICP` chunk of the PNG `src`, read by walking the chunk headers up to the image data
/// (where the chunk must come before). `None` when there is none, it is malformed, or it names
/// a YCbCr matrix (PNG pixels are RGB: such a chunk is in error and ignored).
pub(crate) fn png_cicp(src: &Source) -> Option<Cicp> {
    let mut r = src.reader().ok()?;
    let mut signature = [0u8; 8];
    r.read_exact(&mut signature).ok()?;
    if &signature != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    // ancillary chunks before the data are few; a file of thousands is not worth walking
    for _ in 0..4096 {
        let mut head = [0u8; 8];
        r.read_exact(&mut head).ok()?;
        let (len, kind) = head.split_at(4);
        let len = u32::from_be_bytes(len.try_into().ok()?);
        match kind {
            b"cICP" if len == 4 => {
                let mut body = [0u8; 4];
                r.read_exact(&mut body).ok()?;
                return Some(Cicp::from_png_chunk(body)).filter(|c| c.matrix == cicp::MATRIX_IDENTITY);
            }
            b"IDAT" | b"IEND" | b"fdAT" => return None,
            // the chunk and its CRC
            _ => r.seek(SeekFrom::Current(i64::from(len) + 4)).ok()?,
        };
    }
    None
}

const ID: &str = "image-rs";

const PNG_SIG: [u8; 8] = *b"\x89PNG\r\n\x1a\n";
const PNG_IEND_TAIL: [u8; 12] = [0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82];

/// Largest `eXIf` chunk kept whole in `ImageInfo::exif`. Larger chunks only contribute their
/// leading bytes for the orientation tag; the rest is skipped.
const MAX_PNG_EXIF: u32 = 1 << 20;
/// Bytes of a larger `eXIf` chunk read for the orientation tag.
const MAX_PNG_EXIF_PREFIX: u32 = 64 * 1024;

/// The header data of a PNG, collected before the first `IDAT` in one streaming pass. Chunks
/// whose bodies cannot change the probe result or the pixels (`tEXt`, `zTXt`, `iTXt`, ...) are
/// skipped with a seek instead of being read.
struct PngHeader {
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
    trns: bool,
    has_actl: bool,
    icc_profile: Option<Vec<u8>>,
    exif: Option<Vec<u8>>,
    orientation: Orientation,
    cicp_chunk: Option<[u8; 4]>,
    frame_dims: Option<(u32, u32)>,
}

fn png_err(e: png::DecodingError) -> Error {
    match e {
        png::DecodingError::IoError(io) => Error::Io(io),
        other => Error::decode(ID, format!("PNG: {other}")),
    }
}

fn png_limits() -> png::Limits {
    png::Limits { bytes: usize::try_from(MAX_BUFFER_BYTES).unwrap_or(usize::MAX) }
}

fn read_png_body(reader: &mut impl BufRead, len: u32) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    let total = len as usize;
    body.try_reserve(total.min(64 * 1024))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "out of memory reading PNG chunk"))?;
    let mut remaining = total;
    while remaining > 0 {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated PNG chunk"));
        }
        let take = remaining.min(buf.len());
        body.try_reserve(take)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "out of memory reading PNG chunk"))?;
        body.extend_from_slice(&buf[..take]);
        reader.consume(take);
        remaining -= take;
    }
    Ok(body)
}

fn read_png_crc(reader: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    reader.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

fn crc_ok(kind: &[u8; 4], body: &[u8], stored: u32) -> bool {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(kind);
    hasher.update(body);
    hasher.finalize() == stored
}

fn skip_png_chunk(reader: &mut impl Seek, len: u32) -> Result<()> {
    // A chunk and its CRC; a seek past the end is caught by the next header read.
    reader.seek(SeekFrom::Current(i64::from(len) + 4))?;
    Ok(())
}

/// Walks the PNG chunks up to the first `IDAT` without reading bodies that cannot affect probe or
/// pixel decoding. Mirrors the checks the `png` crate makes on the chunks that matter.
fn png_scan(reader: &mut (impl BufRead + Seek)) -> Result<PngHeader> {
    let mut sig = [0u8; 8];
    reader.read_exact(&mut sig)?;
    if sig != PNG_SIG {
        return Err(Error::decode(ID, "invalid PNG signature"));
    }
    let mut width = 0u32;
    let mut height = 0u32;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut have_ihdr = false;
    let mut have_plte = false;
    let mut have_trns = false;
    let mut have_iccp = false;
    let mut have_exif = false;
    let mut have_actl = false;
    let mut seen_cicp = false;
    let mut icc_profile = None;
    let mut exif = None;
    let mut exif_orientation = Orientation::Normal;
    let mut cicp_chunk = None;
    let mut frame_dims = None;
    let mut current_seq_no: Option<u32> = None;
    let mut chunk_index = 0usize;
    let (idat_pos, idat_len) = loop {
        let mut head = [0u8; 8];
        reader.read_exact(&mut head)?;
        let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        let kind: [u8; 4] = head[4..8].try_into().expect("four bytes");
        if !have_ihdr && kind != *b"IHDR" {
            return Err(Error::decode(ID, format!("chunk {:?} appeared before IHDR", String::from_utf8_lossy(&kind))));
        }
        let walk_index = chunk_index;
        chunk_index += 1;
        match &kind {
            b"IHDR" => {
                if have_ihdr {
                    return Err(Error::decode(ID, "duplicate IHDR chunk"));
                }
                if len != 13 {
                    return Err(Error::decode(ID, "IHDR chunk length is not 13"));
                }
                let mut b = [0u8; 13];
                reader.read_exact(&mut b)?;
                let stored = read_png_crc(reader)?;
                if !crc_ok(&kind, &b, stored) {
                    return Err(Error::decode(ID, "IHDR chunk CRC mismatch"));
                }
                width = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                height = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
                bit_depth = b[8];
                color_type = b[9];
                if width == 0 || height == 0 {
                    return Err(Error::decode(ID, "invalid PNG dimensions"));
                }
                if !matches!(bit_depth, 1 | 2 | 4 | 8 | 16) {
                    return Err(Error::decode(ID, format!("invalid PNG bit depth {bit_depth}")));
                }
                if !matches!(color_type, 0 | 2 | 3 | 4 | 6) {
                    return Err(Error::decode(ID, format!("invalid PNG colour type {color_type}")));
                }
                let bad_combo = matches!(bit_depth, 1 | 2 | 4) && !matches!(color_type, 0 | 3);
                let bad_combo = bad_combo || (bit_depth == 16 && color_type == 3);
                if bad_combo {
                    return Err(Error::decode(ID, "invalid PNG colour type and bit depth combination"));
                }
                if b[10] != 0 || b[11] != 0 || !matches!(b[12], 0 | 1) {
                    return Err(Error::decode(ID, "invalid PNG compression, filter or interlace method"));
                }
                have_ihdr = true;
            }
            b"IDAT" => break (reader.stream_position()?, len),
            b"IEND" => {
                if len != 0 {
                    return Err(Error::decode(ID, "IEND chunk length is not 0"));
                }
                return Err(Error::decode(ID, "PNG has no image data"));
            }
            b"fdAT" => return Err(Error::decode(ID, "fdAT chunk before IDAT")),
            b"PLTE" => {
                if !(3..=768).contains(&len) {
                    return Err(Error::decode(ID, "PLTE chunk length is out of range"));
                }
                if have_plte {
                    return Err(Error::decode(ID, "duplicate PLTE chunk"));
                }
                let body = read_png_body(reader, len)?;
                let stored = read_png_crc(reader)?;
                if !crc_ok(&kind, &body, stored) {
                    return Err(Error::decode(ID, "PLTE chunk CRC mismatch"));
                }
                have_plte = true;
            }
            b"tRNS" => {
                if !(1..=256).contains(&len) {
                    skip_png_chunk(reader, len)?;
                    continue;
                }
                let body = read_png_body(reader, len)?;
                let stored = read_png_crc(reader)?;
                if !crc_ok(&kind, &body, stored) {
                    continue;
                }
                if have_trns {
                    continue;
                }
                let valid = match color_type {
                    0 => body.len() >= 2,
                    2 => body.len() >= 6,
                    3 => have_plte,
                    _ => false,
                };
                if valid {
                    have_trns = true;
                }
            }
            b"acTL" => {
                if len != 8 {
                    skip_png_chunk(reader, len)?;
                    continue;
                }
                let mut b = [0u8; 8];
                reader.read_exact(&mut b)?;
                let stored = read_png_crc(reader)?;
                if !crc_ok(&kind, &b, stored) || have_actl {
                    continue;
                }
                let num_frames = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                let num_plays = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
                if num_frames != 0 && num_frames <= 0x7FFF_FFFF && num_plays <= 0x7FFF_FFFF {
                    have_actl = true;
                }
            }
            b"fcTL" => {
                if len != 26 {
                    return Err(Error::decode(ID, "fcTL chunk length is not 26"));
                }
                let mut b = [0u8; 26];
                reader.read_exact(&mut b)?;
                let stored = read_png_crc(reader)?;
                if !crc_ok(&kind, &b, stored) {
                    continue;
                }
                let next_seq = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                let expected = current_seq_no.map_or(0, |n| n.wrapping_add(1));
                if next_seq != expected {
                    return Err(Error::decode(ID, "fcTL sequence number out of order"));
                }
                current_seq_no = Some(next_seq);
                let fw = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
                let fh = u32::from_be_bytes([b[8], b[9], b[10], b[11]]);
                let fx = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
                let fy = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
                let in_bounds = fw != 0
                    && fh != 0
                    && width.checked_sub(fx).is_some_and(|w| fw <= w)
                    && height.checked_sub(fy).is_some_and(|h| fh <= h);
                if !in_bounds {
                    return Err(Error::decode(ID, "fcTL frame bounds outside the image"));
                }
                if fx != 0 || fy != 0 || fw != width || fh != height {
                    return Err(Error::decode(ID, "fcTL for the default image does not match IHDR"));
                }
                if !matches!(b[24], 0..=2) || !matches!(b[25], 0..=1) {
                    return Err(Error::decode(ID, "invalid fcTL dispose or blend operation"));
                }
                frame_dims = Some((fw, fh));
            }
            b"cICP" => {
                if len != 4 {
                    skip_png_chunk(reader, len)?;
                    continue;
                }
                let mut b = [0u8; 4];
                reader.read_exact(&mut b)?;
                let stored = read_png_crc(reader)?;
                if walk_index < 4096 && cicp_chunk.is_none() {
                    cicp_chunk = Some(b);
                }
                if !crc_ok(&kind, &b, stored) {
                    continue;
                }
                if seen_cicp || have_plte {
                    continue;
                }
                if b[3] > 1 {
                    return Err(Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid PNG cICP full-range flag",
                    )));
                }
                if b[2] != 0 {
                    return Err(Error::Io(io::Error::new(io::ErrorKind::InvalidData, "invalid PNG cICP matrix")));
                }
                seen_cicp = true;
            }
            b"iCCP" => {
                if len > 0x7FFF_FFFF {
                    skip_png_chunk(reader, len)?;
                    continue;
                }
                let body = read_png_body(reader, len)?;
                let stored = read_png_crc(reader)?;
                if !crc_ok(&kind, &body, stored) || have_iccp {
                    continue;
                }
                have_iccp = true;
                if let Some(profile) = png_iccp_profile(&body) {
                    icc_profile = Some(profile);
                }
            }
            b"eXIf" => {
                if len > 0x7FFF_FFFF {
                    skip_png_chunk(reader, len)?;
                    continue;
                }
                if len > MAX_PNG_EXIF {
                    let read_len = len.min(MAX_PNG_EXIF_PREFIX);
                    let body = read_png_body(reader, read_len)?;
                    skip_png_chunk(reader, len - read_len)?;
                    if !have_exif {
                        have_exif = true;
                        exif_orientation =
                            image::metadata::Orientation::from_exif_chunk(&body).map(orientation).unwrap_or_default();
                    }
                    continue;
                }
                let body = read_png_body(reader, len)?;
                let stored = read_png_crc(reader)?;
                if !crc_ok(&kind, &body, stored) || have_exif {
                    continue;
                }
                have_exif = true;
                exif_orientation =
                    image::metadata::Orientation::from_exif_chunk(&body).map(orientation).unwrap_or_default();
                exif = Some(body);
            }
            _ => {
                if kind[0] & 0x20 == 0 {
                    return Err(Error::decode(
                        ID,
                        format!("unrecognized critical PNG chunk {:?}", String::from_utf8_lossy(&kind)),
                    ));
                }
                skip_png_chunk(reader, len)?;
            }
        }
    };
    // Fast path: the usual PNG ends exactly with its 12-byte IEND chunk. If it does not (for
    // example harmless trailing bytes after IEND), walk the remaining chunks to find a valid
    // IEND; a truncated file still fails before finding one.
    let tail_ok = if reader.seek(SeekFrom::End(-12)).is_ok() {
        let mut tail = [0u8; 12];
        reader.read_exact(&mut tail).is_ok() && tail == PNG_IEND_TAIL
    } else {
        false
    };
    if !tail_ok {
        png_find_iend_after_idat(reader, idat_pos, idat_len)?;
    }
    let header = PngHeader {
        width,
        height,
        bit_depth,
        color_type,
        trns: have_trns,
        has_actl: have_actl,
        icc_profile,
        exif,
        orientation: exif_orientation,
        cicp_chunk,
        frame_dims,
    };
    png_check_limits(&header)?;
    Ok(header)
}

/// Walks from the first `IDAT` to a valid `IEND` chunk, skipping bodies; accepts harmless
/// trailing bytes after `IEND` but rejects files truncated before it.
fn png_find_iend_after_idat(reader: &mut (impl Read + Seek), idat_pos: u64, idat_len: u32) -> Result<()> {
    const MAX_PNG_TAIL_CHUNKS: usize = 1 << 16;
    reader.seek(SeekFrom::Start(idat_pos))?;
    reader.seek(SeekFrom::Current(i64::from(idat_len) + 4))?;
    for _ in 0..MAX_PNG_TAIL_CHUNKS {
        let mut head = [0u8; 8];
        reader.read_exact(&mut head)?;
        let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        let kind: [u8; 4] = head[4..8].try_into().expect("four bytes");
        if &kind == b"IEND" {
            if len != 0 {
                return Err(Error::decode(ID, "IEND chunk length is not 0"));
            }
            let stored = read_png_crc(reader)?;
            if !crc_ok(&kind, &[], stored) {
                return Err(Error::decode(ID, "IEND chunk CRC mismatch"));
            }
            return Ok(());
        }
        reader.seek(SeekFrom::Current(i64::from(len) + 4))?;
    }
    Err(Error::decode(ID, "PNG has too many chunks before IEND"))
}

/// Decompresses an `iCCP` chunk's profile, rejecting malformed keyword/compression headers. Errors
/// are ignored by the caller, as the `png` crate ignores a broken profile.
fn png_iccp_profile(body: &[u8]) -> Option<Vec<u8>> {
    let mut at = 0usize;
    let mut keyword_ok = false;
    for len in 0..=80 {
        let &raw = body.get(at)?;
        at += 1;
        if (raw == 0 && len == 0) || (raw != 0 && len == 80) {
            return None;
        }
        if raw == 0 {
            keyword_ok = true;
            break;
        }
    }
    if !keyword_ok {
        return None;
    }
    if *body.get(at)? != 0 {
        return None;
    }
    let compressed = &body[at + 1..];
    let max_out = usize::try_from(MAX_BUFFER_BYTES).unwrap_or(usize::MAX);
    crate::inflate::zlib_decompress(compressed, max_out).ok()
}

/// Limits the `png` crate enforces in `read_info`: the output buffer must fit the address space
/// and the first output row must fit the decoder's allocation limit.
fn png_check_limits(h: &PngHeader) -> Result<()> {
    let sample_bytes = if h.bit_depth == 16 { 2u64 } else { 1 };
    let initial_samples = match h.color_type {
        0 => 1u64,
        2 => 3,
        3 => 3,
        4 => 2,
        6 => 4,
        _ => return Ok(()),
    };
    let initial_bytes = if h.color_type == 3 { 1 } else { sample_bytes };
    let line0 = u64::from(h.width).saturating_mul(initial_samples * initial_bytes);
    let fits = line0.checked_mul(u64::from(h.height)).is_some_and(|n| n <= isize::MAX as u64);
    if !fits {
        return Err(Error::decode(ID, "PNG image buffer size exceeds the address space"));
    }
    let samples = match h.color_type {
        0 if h.trns => 2u64,
        0 => 1,
        2 if h.trns => 4,
        2 => 3,
        3 if h.trns => 4,
        3 => 3,
        4 => 2,
        6 => 4,
        _ => return Ok(()),
    };
    let out_bytes = if h.bit_depth == 16 && h.color_type != 3 { 2 } else { 1 };
    let sub_width = h.frame_dims.map_or(h.width, |(w, _)| w) as u64;
    let row_bytes = sub_width.saturating_mul(samples * out_bytes);
    if row_bytes > MAX_BUFFER_BYTES {
        return Err(Error::decode(ID, "PNG row exceeds the memory limit"));
    }
    Ok(())
}

/// Builds the `ImageInfo` and HDR code points from a scanned PNG header, applying the same
/// `cICP` precedence over `iCCP` as `info_from`.
fn png_info_from_header(h: PngHeader) -> Result<(ImageInfo, Option<Cicp>)> {
    let mut info = ImageInfo {
        format: FormatId::Png,
        codec: ID,
        width: h.width,
        height: h.height,
        frame_count: if h.has_actl { None } else { Some(1) },
        has_alpha: matches!(h.color_type, 4 | 6) || h.trns,
        bits_per_channel: if h.bit_depth == 16 { 16 } else { 8 },
        orientation: h.orientation,
        icc_profile: h.icc_profile.map(Arc::from),
        exif: h.exif.map(Arc::from),
    };
    let cicp = (info.frame_count == Some(1))
        .then(|| h.cicp_chunk.map(Cicp::from_png_chunk).filter(|c| c.matrix == cicp::MATRIX_IDENTITY))
        .flatten();
    let Some(c) = cicp else { return Ok((info, None)) };
    if c.is_hdr() {
        info.bits_per_channel = 32;
        info.icc_profile = None;
        return Ok((info, Some(c)));
    }
    if matches!(c.primaries, cicp::PRIMARIES_BT709 | cicp::UNSPECIFIED) {
        info.icc_profile = None;
    } else if let Some(icc) = c.sdr_icc() {
        info.icc_profile = Some(icc);
    }
    Ok((info, None))
}

/// A `BufRead + Seek` view of a PNG that omits ancillary chunks not needed for pixel decoding
/// (metadata, text, EXIF, ICC) by seeking over them. Critical chunks, `tRNS` and APNG control
/// chunks pass through unchanged with their original CRCs.
struct PngChunkReader {
    inner: SourceReader,
    pending: [u8; 8],
    pending_len: usize,
    pending_pos: usize,
    pass: u64,
    stop_after_pass: bool,
    done: bool,
}

fn read_png_header_or_eof(reader: &mut impl Read, head: &mut [u8; 8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < head.len() {
        match reader.read(&mut head[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return Ok(false);
                }
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated PNG chunk header"));
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn keep_png_chunk(kind: &[u8; 4]) -> bool {
    kind[0] & 0x20 == 0 || matches!(kind, b"tRNS" | b"acTL" | b"fcTL" | b"fdAT")
}

impl PngChunkReader {
    fn new(mut inner: SourceReader) -> io::Result<Self> {
        let mut sig = [0u8; 8];
        inner.read_exact(&mut sig)?;
        if sig != PNG_SIG {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid PNG signature"));
        }
        Ok(Self { inner, pending: sig, pending_len: 8, pending_pos: 0, pass: 0, stop_after_pass: false, done: false })
    }
}

impl Read for PngChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let n = available.len().min(buf.len());
        buf[..n].copy_from_slice(&available[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for PngChunkReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        loop {
            if self.pending_pos < self.pending_len {
                return Ok(&self.pending[self.pending_pos..self.pending_len]);
            }
            if self.pass > 0 {
                let buf = self.inner.fill_buf()?;
                if buf.is_empty() {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated PNG chunk"));
                }
                let take = (buf.len() as u64).min(self.pass) as usize;
                return Ok(&buf[..take]);
            }
            if self.done {
                return Ok(&[]);
            }
            let mut head = [0u8; 8];
            if !read_png_header_or_eof(&mut self.inner, &mut head)? {
                self.done = true;
                return Ok(&[]);
            }
            let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
            let kind: [u8; 4] = head[4..8].try_into().expect("four bytes");
            if keep_png_chunk(&kind) {
                self.pending = head;
                self.pending_len = 8;
                self.pending_pos = 0;
                self.pass = u64::from(len) + 4;
                self.stop_after_pass = &kind == b"IEND";
                return Ok(&self.pending[..]);
            }
            self.inner.seek(SeekFrom::Current(i64::from(len) + 4))?;
        }
    }

    fn consume(&mut self, amt: usize) {
        if self.pending_pos < self.pending_len {
            let n = amt.min(self.pending_len - self.pending_pos);
            self.pending_pos += n;
            debug_assert_eq!(n, amt);
            if self.pending_pos == self.pending_len {
                self.pending_pos = 0;
                self.pending_len = 0;
            }
        } else {
            self.inner.consume(amt);
            self.pass -= amt as u64;
            if self.pass == 0 && self.stop_after_pass {
                self.stop_after_pass = false;
                self.done = true;
            }
        }
    }
}

impl Seek for PngChunkReader {
    fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "filtered PNG stream is not seekable"))
    }
}

/// Decodes a still PNG's pixels directly with the `png` crate into the pipeline's RGBA layout.
fn png_decode_rgba(reader: PngChunkReader, width: u32, height: u32) -> Result<ImageBuf> {
    let mut dec = png::Decoder::new_with_limits(reader, png_limits());
    dec.set_transformations(png::Transformations::EXPAND);
    dec.set_ignore_text_chunk(true);
    dec.set_ignore_iccp_chunk(true);
    let mut png_reader = dec.read_info().map_err(png_err)?;
    let (color, depth) = png_reader.output_color_type();
    let (channels, sample_bytes) = match (color, depth) {
        (png::ColorType::Grayscale, png::BitDepth::Eight) => (1u64, 1u64),
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight) => (2, 1),
        (png::ColorType::Rgb, png::BitDepth::Eight) => (3, 1),
        (png::ColorType::Rgba, png::BitDepth::Eight) => (4, 1),
        (png::ColorType::Grayscale, png::BitDepth::Sixteen) => (1, 2),
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Sixteen) => (2, 2),
        (png::ColorType::Rgb, png::BitDepth::Sixteen) => (3, 2),
        (png::ColorType::Rgba, png::BitDepth::Sixteen) => (4, 2),
        _ => return Err(Error::decode(ID, format!("unsupported PNG output {color:?} {depth:?}"))),
    };
    let out_format = if sample_bytes == 2 { PixelFormat::Rgba16 } else { PixelFormat::Rgba8 };
    let pixels = u64::from(width) * u64::from(height);
    let in_len = pixels
        .checked_mul(channels * sample_bytes)
        .ok_or_else(|| Error::decode(ID, "PNG pixel buffer size overflow"))?;
    let out_len = ImageBuf::byte_len(width, height, out_format)?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(out_len as usize).map_err(|_| Error::TooLarge { width, height, bytes: out_len })?;
    buf.resize(out_len as usize, 0);
    png_reader.next_frame(&mut buf[..in_len as usize]).map_err(png_err)?;
    if sample_bytes == 2 {
        for c in buf[..in_len as usize].as_chunks_mut::<2>().0 {
            *c = u16::from_be_bytes(*c).to_ne_bytes();
        }
    }
    match (channels, sample_bytes) {
        (1, 1) => widen_to_rgba::<1, 1>(&mut buf, [u8::MAX]),
        (2, 1) => widen_to_rgba::<2, 1>(&mut buf, [u8::MAX]),
        (3, 1) => widen_to_rgba::<3, 1>(&mut buf, [u8::MAX]),
        (4, 1) => {}
        (1, 2) => widen_to_rgba::<1, 2>(&mut buf, u16::MAX.to_ne_bytes()),
        (2, 2) => widen_to_rgba::<2, 2>(&mut buf, u16::MAX.to_ne_bytes()),
        (3, 2) => widen_to_rgba::<3, 2>(&mut buf, u16::MAX.to_ne_bytes()),
        (4, 2) => {}
        _ => unreachable!("mapped above"),
    }
    ImageBuf::new(width, height, out_format, buf)
}

fn png_probe(src: &Source) -> Result<ImageInfo> {
    let mut reader = src.reader()?;
    let header = png_scan(&mut reader)?;
    Ok(png_info_from_header(header)?.0)
}

fn png_decode_still(reader: SourceReader, info: ImageInfo, hdr: Option<Cicp>, cancel: &CancelToken) -> Result<Decoded> {
    let out_format = match info.bits_per_channel {
        16 => PixelFormat::Rgba16,
        32 => PixelFormat::RgbaF32,
        _ => PixelFormat::Rgba8,
    };
    ImageBuf::byte_len(info.width, info.height, out_format)?;
    let filtered = PngChunkReader::new(reader).map_err(Error::Io)?;
    let mut image = png_decode_rgba(filtered, info.width, info.height)?;
    cancel.check()?;
    if let Some(c) = hdr {
        image = cicp::to_scrgb(&image, c)?;
        cancel.check()?;
    }
    Ok(Decoded::still(info, image))
}

fn png_decode(src: &Source, cancel: &CancelToken) -> Result<Decoded> {
    cancel.check()?;
    let mut reader = src.reader()?;
    let header = png_scan(&mut reader)?;
    let has_actl = header.has_actl;
    let (mut info, hdr) = png_info_from_header(header)?;
    if has_actl {
        reader.seek(SeekFrom::Start(0))?;
        let filtered = PngChunkReader::new(reader).map_err(Error::Io)?;
        let dec = PngDecoder::new(filtered).map_err(err)?;
        if dec.is_apng().map_err(err)?
            && let Some(mut frames) = collect_frames(dec.apng().map_err(err)?.into_frames(), cancel)?
        {
            info.frame_count = Some(frames.len() as u32);
            info.bits_per_channel = 8;
            if frames.len() == 1 {
                return Ok(Decoded::still(info, frames.remove(0).image));
            }
            let image = frames[0].image.clone();
            return Ok(Decoded { info, image, animation: Some(Animation { frames }), color_managed: false, hdr: None });
        }
        // Animation over the frame limit (or a file the png crate did not treat as APNG): show
        // the default image from a fresh reader.
        let fresh = src.reader()?;
        return png_decode_still(fresh, info, hdr, cancel);
    }
    reader.seek(SeekFrom::Start(0))?;
    png_decode_still(reader, info, hdr, cancel)
}

const FORMATS: &[FormatId] = &[
    FormatId::Png,
    FormatId::Gif,
    FormatId::Webp,
    FormatId::Bmp,
    FormatId::Ico,
    FormatId::Tiff,
    FormatId::Tga,
    FormatId::Pnm,
    FormatId::Qoi,
    FormatId::Dds,
    FormatId::OpenExr,
    FormatId::Hdr,
    FormatId::Jpeg,
];

pub struct ImageRsDecoder {
    info: DecoderInfo,
}

impl Default for ImageRsDecoder {
    fn default() -> Self {
        // below zune-jpeg for JPEG; the only decoder for the rest so far
        Self { info: DecoderInfo { id: ID, name: "image (Rust)", formats: FORMATS, priority: 50 } }
    }
}

fn image_format(format: FormatId) -> Result<ImageFormat> {
    Ok(match format {
        FormatId::Png => ImageFormat::Png,
        FormatId::Gif => ImageFormat::Gif,
        FormatId::Webp => ImageFormat::WebP,
        FormatId::Bmp => ImageFormat::Bmp,
        FormatId::Ico => ImageFormat::Ico,
        FormatId::Tiff => ImageFormat::Tiff,
        FormatId::Tga => ImageFormat::Tga,
        FormatId::Pnm => ImageFormat::Pnm,
        FormatId::Qoi => ImageFormat::Qoi,
        FormatId::Dds => ImageFormat::Dds,
        FormatId::OpenExr => ImageFormat::OpenExr,
        FormatId::Hdr => ImageFormat::Hdr,
        FormatId::Jpeg => ImageFormat::Jpeg,
        other => return Err(Error::NoDecoder { format: other, reason: format!("{ID} does not handle {other}") }),
    })
}

fn err(e: image::ImageError) -> Error {
    match e {
        image::ImageError::IoError(io) => Error::Io(io),
        other => Error::decode(ID, other),
    }
}

pub(crate) fn limits() -> Limits {
    let mut l = Limits::default();
    // the default 512 MiB allocation cap would refuse ordinary 16-bit panoramas
    l.max_alloc = Some(MAX_BUFFER_BYTES);
    l
}

fn orientation(o: image::metadata::Orientation) -> Orientation {
    Orientation::from_exif(o.to_exif() as u32)
}

/// Bits per channel and alpha for the stored data.
pub(crate) fn color_traits(c: ColorType) -> (u8, bool) {
    let bits = (c.bytes_per_pixel() / c.channel_count()) * 8;
    (bits, c.has_alpha())
}

/// Frame count that can be known from headers alone.
fn frame_count(src: &Source, format: FormatId) -> Result<Option<u32>> {
    Ok(match format {
        FormatId::Gif => None,
        FormatId::Webp => {
            let dec = WebPDecoder::new(src.reader()?).map_err(err)?;
            if dec.has_animation() { None } else { Some(1) }
        }
        FormatId::Png => {
            let dec = PngDecoder::new(src.reader()?).map_err(err)?;
            if dec.is_apng().map_err(err)? { None } else { Some(1) }
        }
        _ => Some(1),
    })
}

/// The info, and the code points of a still PNG whose pixels are HDR (they are to go through
/// [`cicp::to_scrgb`]).
fn info_from(dec: &mut impl ImageDecoder, src: &Source, format: FormatId) -> Result<(ImageInfo, Option<Cicp>)> {
    let (width, height) = dec.dimensions();
    let (bits_per_channel, has_alpha) = color_traits(dec.color_type());
    let mut info = ImageInfo {
        format,
        codec: ID,
        width,
        height,
        frame_count: frame_count(src, format)?,
        has_alpha,
        bits_per_channel,
        // a malformed orientation tag is not worth failing the image over
        orientation: dec.orientation().map(orientation).unwrap_or_default(),
        icc_profile: dec.icc_profile().ok().flatten().map(Arc::from),
        exif: dec.exif_metadata().ok().flatten().map(Arc::from),
    };
    // animations are composited to 8-bit canvases: their code points are not applied
    let cicp = (format == FormatId::Png && info.frame_count == Some(1)).then(|| png_cicp(src)).flatten();
    let Some(c) = cicp else { return Ok((info, None)) };
    if c.is_hdr() {
        // float light: no profile describes it, and no encoder keeps it (saving in place would
        // flatten the highlights)
        info.bits_per_channel = 32;
        info.icc_profile = None;
        return Ok((info, Some(c)));
    }
    // SDR code points the viewer understands replace a profile (PNG 3rd edition, 4.3)
    if matches!(c.primaries, cicp::PRIMARIES_BT709 | cicp::UNSPECIFIED) {
        info.icc_profile = None;
    } else if let Some(icc) = c.sdr_icc() {
        info.icc_profile = Some(icc);
    }
    Ok((info, None))
}

fn open(src: &Source, format: FormatId) -> Result<impl ImageDecoder> {
    let mut reader = ImageReader::with_format(src.reader()?, image_format(format)?);
    reader.limits(limits());
    reader.into_decoder().map_err(err)
}

/// Converts to the pipeline's RGBA layouts, keeping 16-bit and float precision. Deep pixels
/// are written straight into the image's one buffer (no RGBA copy of the decoder's pixels to
/// copy again).
pub(crate) fn to_image_buf(img: DynamicImage) -> Result<ImageBuf> {
    /// Copies `src` pixels of `C` channels into RGBA samples, `opaque` as alpha when `C` < 4.
    fn widen<T: Copy, const C: usize>(src: &[T], out: &mut [T], opaque: T) {
        for (o, p) in out.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<C>().0) {
            o.copy_from_slice(&match C {
                1 => [p[0], p[0], p[0], opaque],
                2 => [p[0], p[0], p[0], p[1]],
                3 => [p[0], p[1], p[2], opaque],
                _ => [p[0], p[1], p[2], p[3]],
            });
        }
    }
    let (w, h) = (img.width(), img.height());
    match img {
        DynamicImage::ImageLuma16(b) => {
            ImageBuf::with_samples(w, h, PixelFormat::Rgba16, |o| widen::<u16, 1>(&b, o, u16::MAX))
        }
        DynamicImage::ImageLumaA16(b) => {
            ImageBuf::with_samples(w, h, PixelFormat::Rgba16, |o| widen::<u16, 2>(&b, o, u16::MAX))
        }
        DynamicImage::ImageRgb16(b) => {
            ImageBuf::with_samples(w, h, PixelFormat::Rgba16, |o| widen::<u16, 3>(&b, o, u16::MAX))
        }
        DynamicImage::ImageRgba16(b) => {
            ImageBuf::with_samples(w, h, PixelFormat::Rgba16, |o| widen::<u16, 4>(&b, o, u16::MAX))
        }
        DynamicImage::ImageRgb32F(b) => {
            ImageBuf::with_samples(w, h, PixelFormat::RgbaF32, |o| widen::<f32, 3>(&b, o, 1.0))
        }
        DynamicImage::ImageRgba32F(b) => {
            ImageBuf::with_samples(w, h, PixelFormat::RgbaF32, |o| widen::<f32, 4>(&b, o, 1.0))
        }
        other => {
            ImageBuf::byte_len(w, h, PixelFormat::Rgba8)?;
            ImageBuf::new(w, h, PixelFormat::Rgba8, other.into_rgba8().into_raw())
        }
    }
}

/// Widens `buf`, whose first `pixels * C * S` bytes hold pixels of `C` channels of `S`-byte
/// native-endian samples (grey, grey+alpha, RGB or RGBA), to RGBA in place. `opaque` is the
/// alpha value given to pixels without alpha. Works backwards: pixel `i` lands at or after its
/// source, and only after every later pixel has moved out of the way.
fn widen_to_rgba<const C: usize, const S: usize>(buf: &mut [u8], opaque: [u8; S]) {
    if C == 4 {
        return;
    }
    let pixels = buf.len() / (4 * S);
    for i in (0..pixels).rev() {
        let mut px = [[0u8; S]; 4];
        for (c, sample) in px.iter_mut().enumerate().take(C) {
            sample.copy_from_slice(&buf[(i * C + c) * S..(i * C + c + 1) * S]);
        }
        let out: [[u8; S]; 4] = match C {
            1 => [px[0], px[0], px[0], opaque],
            2 => [px[0], px[0], px[0], px[1]],
            _ => [px[0], px[1], px[2], opaque],
        };
        for (c, sample) in out.iter().enumerate() {
            buf[(i * 4 + c) * S..(i * 4 + c + 1) * S].copy_from_slice(sample);
        }
    }
}

/// Decodes a still image straight into the pipeline's RGBA layout: one buffer of the output's
/// size, reserved fallibly (a failed reservation is [`Error::TooLarge`] instead of an abort),
/// filled by the decoder and widened to RGBA in place. Converting through a `DynamicImage`
/// would hold the decoded and the converted image at once, plus a third copy for 16-bit and
/// float pixels.
fn decode_rgba(dec: impl ImageDecoder, width: u32, height: u32) -> Result<ImageBuf> {
    use PixelFormat::{Rgba8, Rgba16, RgbaF32};
    let color = dec.color_type();
    let (out_format, widen): (PixelFormat, fn(&mut [u8])) = match color {
        ColorType::L8 => (Rgba8, |b| widen_to_rgba::<1, 1>(b, [u8::MAX])),
        ColorType::La8 => (Rgba8, |b| widen_to_rgba::<2, 1>(b, [u8::MAX])),
        ColorType::Rgb8 => (Rgba8, |b| widen_to_rgba::<3, 1>(b, [u8::MAX])),
        ColorType::Rgba8 => (Rgba8, |_| {}),
        ColorType::L16 => (Rgba16, |b| widen_to_rgba::<1, 2>(b, u16::MAX.to_ne_bytes())),
        ColorType::La16 => (Rgba16, |b| widen_to_rgba::<2, 2>(b, u16::MAX.to_ne_bytes())),
        ColorType::Rgb16 => (Rgba16, |b| widen_to_rgba::<3, 2>(b, u16::MAX.to_ne_bytes())),
        ColorType::Rgba16 => (Rgba16, |_| {}),
        ColorType::Rgb32F => (RgbaF32, |b| widen_to_rgba::<3, 4>(b, 1f32.to_ne_bytes())),
        ColorType::Rgba32F => (RgbaF32, |_| {}),
        _ => return to_image_buf(DynamicImage::from_decoder(dec).map_err(err)?),
    };
    let out_len = ImageBuf::byte_len(width, height, out_format)?;
    let in_len = dec.total_bytes();
    let pixels = width as u64 * height as u64;
    if in_len != pixels * color.bytes_per_pixel() as u64 {
        return Err(Error::decode(ID, format!("decoder reports {in_len} bytes for {width}x{height} {color:?}")));
    }
    let mut buf = Vec::new();
    buf.try_reserve_exact(out_len as usize).map_err(|_| Error::TooLarge { width, height, bytes: out_len })?;
    buf.resize(out_len as usize, 0);
    dec.read_image(&mut buf[..in_len as usize]).map_err(err)?;
    widen(&mut buf);
    ImageBuf::new(width, height, out_format, buf)
}

/// Skips the data sub-blocks of a GIF extension or image. Returns `false` at end of file.
fn skip_gif_sub_blocks(r: &mut (impl Read + Seek)) -> Result<bool> {
    loop {
        let mut len = [0u8; 1];
        match r.read_exact(&mut len) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        if len[0] == 0 {
            return Ok(true);
        }
        r.seek(SeekFrom::Current(i64::from(len[0])))?;
    }
}

/// Counts GIF image descriptors by skipping blocks and LZW sub-blocks, without decompressing
/// any pixels. Stops cleanly at a trailer, a truncated or corrupt block, or a safety bound.
fn gif_frame_count(src: &Source) -> Result<u64> {
    let mut r = src.reader()?;
    let mut header = [0u8; 13];
    match r.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(0),
        Err(e) => return Err(e.into()),
    }
    if &header[..6] != b"GIF87a" && &header[..6] != b"GIF89a" {
        return Ok(0);
    }
    let packed = header[10];
    if packed & 0x80 != 0 {
        let table = 3u64 << (u32::from(packed & 0x07) + 1);
        r.seek(SeekFrom::Current(table as i64))?;
    }
    let mut frames = 0u64;
    let mut blocks = 0u32;
    while blocks < 1_000_000 {
        blocks += 1;
        let mut sep = [0u8; 1];
        match r.read_exact(&mut sep) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        match sep[0] {
            // trailer
            0x3B => break,
            // extension: label, then data sub-blocks
            0x21 => {
                let mut label = [0u8; 1];
                match r.read_exact(&mut label) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(e.into()),
                }
                if !skip_gif_sub_blocks(&mut r)? {
                    break;
                }
            }
            // image descriptor
            0x2C => {
                let mut desc = [0u8; 9];
                match r.read_exact(&mut desc) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(e.into()),
                }
                frames += 1;
                let packed = desc[8];
                if packed & 0x80 != 0 {
                    let table = 3u64 << (u32::from(packed & 0x07) + 1);
                    r.seek(SeekFrom::Current(table as i64))?;
                }
                let mut min_code_size = [0u8; 1];
                match r.read_exact(&mut min_code_size) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(e.into()),
                }
                if !skip_gif_sub_blocks(&mut r)? {
                    break;
                }
            }
            _ => break,
        }
    }
    Ok(frames)
}

/// Counts `ANMF` chunks in a WebP RIFF container by walking chunk headers and seeking past
/// their payloads, without decoding any frame.
fn webp_frame_count(src: &Source) -> Result<u32> {
    let mut r = src.reader()?;
    let mut riff = [0u8; 12];
    match r.read_exact(&mut riff) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(0),
        Err(e) => return Err(e.into()),
    }
    if &riff[..4] != b"RIFF" || &riff[8..12] != b"WEBP" {
        return Ok(0);
    }
    let file_len = src.len()?;
    let mut pos = 12u64;
    let mut frames = 0u32;
    let mut chunks = 0u32;
    while chunks < 1_000_000 {
        let Some(next) = pos.checked_add(8) else { break };
        if next > file_len {
            break;
        }
        r.seek(SeekFrom::Start(pos))?;
        let mut head = [0u8; 8];
        match r.read_exact(&mut head) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        let size = u64::from(u32::from_le_bytes(head[4..8].try_into().unwrap()));
        chunks += 1;
        if &head[..4] == b"ANMF" {
            frames = frames.saturating_add(1);
        }
        let step = size.saturating_add(size & 1).saturating_add(8);
        let Some(next_pos) = pos.checked_add(step) else { break };
        pos = next_pos;
    }
    Ok(frames)
}

/// Reads the declared frame count from an APNG's `acTL` chunk (which must precede `IDAT`),
/// walking chunk headers without decoding pixels.
fn png_apng_frame_count(src: &Source) -> Result<Option<u32>> {
    let mut r = src.reader()?;
    let mut signature = [0u8; 8];
    match r.read_exact(&mut signature) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    if &signature != b"\x89PNG\r\n\x1a\n" {
        return Ok(None);
    }
    for _ in 0..4096 {
        let mut head = [0u8; 8];
        match r.read_exact(&mut head) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let len = u64::from(u32::from_be_bytes(head[..4].try_into().unwrap()));
        match &head[4..] {
            b"acTL" => {
                if len < 8 {
                    return Ok(None);
                }
                let mut body = [0u8; 8];
                match r.read_exact(&mut body) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
                    Err(e) => return Err(e.into()),
                }
                let frames = u32::from_be_bytes(body[..4].try_into().unwrap());
                return Ok((frames > 0).then_some(frames));
            }
            b"IDAT" | b"IEND" | b"fdAT" => return Ok(None),
            // the chunk and its CRC
            _ => {
                let skip = len.saturating_add(4).min(i64::MAX as u64) as i64;
                r.seek(SeekFrom::Current(skip))?;
            }
        }
    }
    Ok(None)
}

/// Whether `frames` canvases of `width`×`height` RGBA fit the animation memory limit.
fn animation_within_limit(width: u32, height: u32, frames: u64) -> bool {
    let frame_bytes = u64::from(width).saturating_mul(u64::from(height)).saturating_mul(4);
    frame_bytes.saturating_mul(frames) <= MAX_ANIMATION_BYTES
}

/// Decodes only the first composited frame of an animated GIF, WebP or APNG, using the same
/// frame iterator and compositing path as [`decode_frames`] so the pixels match its frame 0.
fn decode_first_animation_frame(src: &Source, format: FormatId, cancel: &CancelToken) -> Result<Option<ImageBuf>> {
    let mut frames = match format {
        FormatId::Gif => GifDecoder::new(src.reader()?).map_err(err)?.into_frames(),
        FormatId::Webp => WebPDecoder::new(src.reader()?).map_err(err)?.into_frames(),
        FormatId::Png => PngDecoder::new(src.reader()?).map_err(err)?.apng().map_err(err)?.into_frames(),
        _ => return Ok(None),
    };
    let Some(frame) = frames.next() else { return Ok(None) };
    cancel.check()?;
    let frame = frame.map_err(err)?;
    let buf = frame.into_buffer();
    let (w, h) = buf.dimensions();
    Ok(Some(ImageBuf::new(w, h, PixelFormat::Rgba8, buf.into_raw())?))
}

/// Upper bound for the pixels of all frames of one animation. Longer animations are shown as
/// their first frame rather than truncated (a cut animation would loop at the wrong point).
pub const MAX_ANIMATION_BYTES: u64 = 512 * 1024 * 1024;

/// Browsers treat GIF delays of 0–10 ms as 100 ms; authors rely on it.
pub fn effective_delay(numer: u32, denom: u32) -> Duration {
    let ms = if denom == 0 { 0.0 } else { numer as f64 / denom as f64 };
    if ms <= 10.0 { Duration::from_millis(100) } else { Duration::from_secs_f64(ms / 1000.0) }
}

/// Every composited frame of an animated GIF, WebP or APNG. `None` for formats or files that
/// are not animation containers, and for animations over [`MAX_ANIMATION_BYTES`].
fn decode_frames(src: &Source, format: FormatId, cancel: &CancelToken) -> Result<Option<Vec<AnimationFrame>>> {
    let frames = match format {
        FormatId::Gif => GifDecoder::new(src.reader()?).map_err(err)?.into_frames(),
        FormatId::Webp => {
            let dec = WebPDecoder::new(src.reader()?).map_err(err)?;
            if !dec.has_animation() {
                return Ok(None);
            }
            dec.into_frames()
        }
        FormatId::Png => {
            let dec = PngDecoder::new(src.reader()?).map_err(err)?;
            if !dec.is_apng().map_err(err)? {
                return Ok(None);
            }
            dec.apng().map_err(err)?.into_frames()
        }
        _ => return Ok(None),
    };
    collect_frames(frames, cancel)
}

fn collect_frames<I>(frames: I, cancel: &CancelToken) -> Result<Option<Vec<AnimationFrame>>>
where
    I: Iterator<Item = image::ImageResult<image::Frame>>,
{
    let mut out = Vec::new();
    let mut total = 0u64;
    for frame in frames {
        cancel.check()?;
        let frame = frame.map_err(err)?;
        let (numer, denom) = frame.delay().numer_denom_ms();
        let buf = frame.into_buffer();
        let (w, h) = buf.dimensions();
        total += buf.len() as u64;
        if total > MAX_ANIMATION_BYTES {
            return Ok(None);
        }
        out.push(AnimationFrame {
            image: ImageBuf::new(w, h, PixelFormat::Rgba8, buf.into_raw())?,
            delay: effective_delay(numer, denom),
        });
    }
    Ok((!out.is_empty()).then_some(out))
}

impl Decoder for ImageRsDecoder {
    fn info(&self) -> &DecoderInfo {
        &self.info
    }

    fn probe(&self, src: &Source, format: FormatId) -> Result<ImageInfo> {
        if format == FormatId::Png {
            return png_probe(src);
        }
        let mut dec = open(src, format)?;
        Ok(info_from(&mut dec, src, format)?.0)
    }

    fn decode(&self, src: &Source, format: FormatId, cancel: &CancelToken) -> Result<Decoded> {
        if format == FormatId::Png {
            return png_decode(src, cancel);
        }
        cancel.check()?;
        let mut dec = open(src, format)?;
        let (mut info, hdr) = info_from(&mut dec, src, format)?;

        if let Some(mut frames) = decode_frames(src, format, cancel)? {
            info.frame_count = Some(frames.len() as u32);
            // composited frames are 8-bit RGBA canvases
            info.bits_per_channel = 8;
            if frames.len() == 1 {
                return Ok(Decoded::still(info, frames.remove(0).image));
            }
            let image = frames[0].image.clone();
            return Ok(Decoded { info, image, animation: Some(Animation { frames }), color_managed: false, hdr: None });
        }

        // refuse before allocating, with the size the RGBA output will need
        let out_format = match info.bits_per_channel {
            16 => PixelFormat::Rgba16,
            32 => PixelFormat::RgbaF32,
            _ => PixelFormat::Rgba8,
        };
        ImageBuf::byte_len(info.width, info.height, out_format)?;
        if format == FormatId::Bmp {
            cancel.check()?;
            if let Some(image) = crate::builtin::bmp::decode_fast(src, cancel, info.width, info.height)? {
                cancel.check()?;
                return Ok(Decoded::still(info, image));
            }
        }
        let mut image = decode_rgba(dec, info.width, info.height)?;
        cancel.check()?;
        if let Some(c) = hdr {
            image = cicp::to_scrgb(&image, c)?;
            cancel.check()?;
        }
        Ok(Decoded::still(info, image))
    }

    fn decode_first_frame(&self, src: &Source, format: FormatId, cancel: &CancelToken) -> Result<FirstFrame> {
        cancel.check()?;
        let mut dec = open(src, format)?;
        let (mut info, hdr) = info_from(&mut dec, src, format)?;

        // GIF is always a frame container; animated WebP and APNG probe with no frame count
        let animated = match format {
            FormatId::Gif => true,
            FormatId::Webp | FormatId::Png => info.frame_count.is_none(),
            _ => false,
        };
        if animated {
            let frames = match format {
                FormatId::Gif => gif_frame_count(src)?,
                FormatId::Webp => u64::from(webp_frame_count(src)?),
                FormatId::Png => u64::from(png_apng_frame_count(src)?.unwrap_or(0)),
                _ => 0,
            };
            // An animation over the size limit is treated as its first still frame by the full
            // decode; do the same here, including its unknown frame count.
            if frames > 0
                && animation_within_limit(info.width, info.height, frames)
                && let Some(image) = decode_first_animation_frame(src, format, cancel)?
            {
                info.frame_count = Some(u32::try_from(frames).unwrap_or(u32::MAX));
                // composited frames are 8-bit RGBA canvases
                info.bits_per_channel = 8;
                let dropped_frames = usize::try_from(frames.saturating_sub(1)).unwrap_or(usize::MAX);
                return Ok(FirstFrame { decoded: Decoded::still(info, image), dropped_frames });
            }
        }

        // refuse before allocating, with the size the RGBA output will need
        let out_format = match info.bits_per_channel {
            16 => PixelFormat::Rgba16,
            32 => PixelFormat::RgbaF32,
            _ => PixelFormat::Rgba8,
        };
        ImageBuf::byte_len(info.width, info.height, out_format)?;
        let mut image = decode_rgba(dec, info.width, info.height)?;
        cancel.check()?;
        if let Some(c) = hdr {
            image = cicp::to_scrgb(&image, c)?;
            cancel.check()?;
        }
        Ok(FirstFrame { decoded: Decoded::still(info, image), dropped_frames: 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gif_bytes(frames: usize) -> Vec<u8> {
        let mut b = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\xff\xff\xff\x00\x00\x00".to_vec();
        for _ in 0..frames {
            b.extend_from_slice(b"\x21\xf9\x04\x00\x0a\x00\x00\x00");
            b.extend_from_slice(b"\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00");
            b.extend_from_slice(b"\x02\x02\x44\x01\x00");
        }
        b.push(0x3b);
        b
    }

    fn riff_chunk(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut c = tag.to_vec();
        c.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        c.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            c.push(0);
        }
        c
    }

    fn webp_bytes(frames: usize) -> Vec<u8> {
        let mut body = b"WEBP".to_vec();
        body.extend(riff_chunk(b"VP8X", &[0x12, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        body.extend(riff_chunk(b"ANIM", &[0; 6]));
        for i in 0..frames {
            // odd-sized payloads exercise the RIFF padding skip
            let mut payload = vec![0u8; 24 + (i % 3)];
            payload[..4].copy_from_slice(b"VP8L");
            body.extend(riff_chunk(b"ANMF", &payload));
        }
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend(body);
        out
    }

    fn png_chunk(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut c = (payload.len() as u32).to_be_bytes().to_vec();
        c.extend_from_slice(tag);
        c.extend_from_slice(payload);
        c.extend_from_slice(&[0; 4]);
        c
    }

    fn apng_bytes(frames: u32) -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        out.extend(png_chunk(b"IHDR", &[0; 13]));
        let mut actl = frames.to_be_bytes().to_vec();
        actl.extend_from_slice(&0u32.to_be_bytes());
        out.extend(png_chunk(b"acTL", &actl));
        out.extend(png_chunk(b"IDAT", &[0; 3]));
        out
    }

    fn count(bytes: &[u8], format: FormatId) -> Result<Option<u32>> {
        let src = Source::from_bytes("x", bytes.to_vec());
        match format {
            FormatId::Gif => gif_frame_count(&src).map(|n| Some(n as u32)),
            FormatId::Webp => webp_frame_count(&src).map(Some),
            FormatId::Png => png_apng_frame_count(&src),
            _ => unreachable!(),
        }
    }

    #[test]
    fn frame_counts_come_from_container_headers_without_decoding() {
        for n in [1usize, 2, 3, 17] {
            assert_eq!(count(&gif_bytes(n), FormatId::Gif).unwrap(), Some(n as u32), "gif {n}");
            assert_eq!(count(&webp_bytes(n), FormatId::Webp).unwrap(), Some(n as u32), "webp {n}");
        }
        assert_eq!(count(&apng_bytes(5), FormatId::Png).unwrap(), Some(5));
        assert_eq!(count(&apng_bytes(0), FormatId::Png).unwrap(), None);
        // no acTL before IDAT: not an APNG
        let mut plain = b"\x89PNG\r\n\x1a\n".to_vec();
        plain.extend(png_chunk(b"IHDR", &[0; 13]));
        plain.extend(png_chunk(b"IDAT", &[0; 3]));
        assert_eq!(count(&plain, FormatId::Png).unwrap(), None);
    }

    #[test]
    fn truncated_or_corrupt_containers_stop_counting_cleanly() {
        let gif = gif_bytes(3);
        let webp = webp_bytes(3);
        let apng = apng_bytes(3);
        for cut in 0..gif.len() {
            assert!(count(&gif[..cut], FormatId::Gif).unwrap().unwrap_or(0) <= 3, "gif cut {cut}");
        }
        for cut in 0..webp.len() {
            assert!(count(&webp[..cut], FormatId::Webp).unwrap().unwrap_or(0) <= 3, "webp cut {cut}");
        }
        for cut in 0..apng.len() {
            assert!(count(&apng[..cut], FormatId::Png).unwrap().unwrap_or(0) <= 3, "png cut {cut}");
        }
        // a corrupt sub-block length runs to EOF, and a huge RIFF/PNG chunk length is skipped
        // only once: both end at the next read instead of looping.
        let mut bad_gif = gif_bytes(2);
        let first_data = bad_gif.windows(2).position(|w| w == [0x02, 0x02]).unwrap();
        bad_gif[first_data + 1] = 0xff;
        assert!(count(&bad_gif, FormatId::Gif).unwrap().unwrap_or(0) <= 2);
        let mut bad_webp = webp_bytes(2);
        let anmf = bad_webp.windows(4).position(|w| w == b"ANMF").unwrap();
        bad_webp[anmf + 4..anmf + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(count(&bad_webp, FormatId::Webp).unwrap(), Some(1));
        let mut bad_png = apng_bytes(3);
        let ihdr = bad_png.windows(4).position(|w| w == b"IHDR").unwrap();
        bad_png[ihdr - 4..ihdr].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(count(&bad_png, FormatId::Png).unwrap(), None);
    }

    #[test]
    fn animation_limit_matches_the_full_decode_budget() {
        // 1920x1080 RGBA = 8,294,400 bytes per frame; 64 frames fit, 65 do not
        assert!(animation_within_limit(1920, 1080, 64));
        assert!(!animation_within_limit(1920, 1080, 65));
        assert!(animation_within_limit(8, 6, 3));
        assert!(!animation_within_limit(u32::MAX, u32::MAX, u64::MAX));
    }
}

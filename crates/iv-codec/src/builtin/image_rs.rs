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

const ID: &str = "image-rs";

const PNG_SIG: [u8; 8] = *b"\x89PNG\r\n\x1a\n";

/// Largest `eXIf` chunk kept whole in `ImageInfo::exif`. Larger chunks only contribute their
/// leading bytes for the orientation tag; the rest is skipped.
const MAX_PNG_EXIF: u32 = 16 << 20;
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
    /// `num_frames` of a valid `acTL` chunk: the file is an APNG (possibly of one frame).
    actl_frames: Option<u32>,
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
/// pixel decoding. Mirrors the checks the `png` crate makes on the chunks that matter. What comes
/// after the first `IDAT` header is not looked at: a file cut short there still has its size and
/// metadata, and only decoding it tells whether its pixels are complete.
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
    let mut actl_frames = None;
    let mut seen_cicp = false;
    let mut icc_profile = None;
    let mut exif = None;
    let mut exif_orientation = Orientation::Normal;
    let mut cicp_chunk = None;
    let mut frame_dims = None;
    let mut current_seq_no: Option<u32> = None;
    let mut chunk_index = 0usize;
    loop {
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
            b"IDAT" => break,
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
                if !crc_ok(&kind, &b, stored) || actl_frames.is_some() {
                    continue;
                }
                let num_frames = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                let num_plays = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
                if num_frames != 0 && num_frames <= 0x7FFF_FFFF && num_plays <= 0x7FFF_FFFF {
                    actl_frames = Some(num_frames);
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
    }
    let header = PngHeader {
        width,
        height,
        bit_depth,
        color_type,
        trns: have_trns,
        actl_frames,
        icc_profile,
        exif,
        orientation: exif_orientation,
        cicp_chunk,
        frame_dims,
    };
    png_check_limits(&header)?;
    Ok(header)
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
        frame_count: match h.actl_frames {
            Some(frames) => capped_frames(
                AnimationHeader { frames, width: h.width, height: h.height },
                FormatId::Png,
                h.width,
                h.height,
            ),
            None => Some(1),
        },
        has_alpha: matches!(h.color_type, 4 | 6) || h.trns,
        bits_per_channel: if h.bit_depth == 16 { 16 } else { 8 },
        orientation: h.orientation,
        icc_profile: h.icc_profile.map(Arc::from),
        exif: h.exif.map(Arc::from),
    };
    // animations are composited to 8-bit canvases: their code points are not applied
    let cicp = h
        .actl_frames
        .is_none()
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
    let has_actl = header.actl_frames.is_some();
    let apng_supported = header.bit_depth == 8;
    let (mut info, hdr) = png_info_from_header(header)?;
    if has_actl {
        if info.frame_count.is_none()
            && apng_supported
            && apng_reaches_cap(src, info.width, info.height, MAX_ANIMATION_BYTES)
        {
            let fresh = src.reader()?;
            return png_decode_still(fresh, info, hdr, cancel);
        }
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

/// Header-only size and frame count of an animation container.
#[derive(Clone, Copy)]
struct AnimationHeader {
    frames: u32,
    width: u32,
    height: u32,
}

/// Largest number of blocks a header scan walks: a malformed file cannot spin.
const MAX_HEADER_BLOCKS: usize = 1_000_000;

/// Advances `r` by `bytes` without reading them.
fn skip_bytes(r: &mut impl Seek, bytes: u64) -> Option<()> {
    r.seek(SeekFrom::Current(i64::try_from(bytes).ok()?)).ok()?;
    Some(())
}

/// Advances `r` by `bytes` through its buffer (sequential, no seek per block).
fn skip_buffered(r: &mut impl BufRead, mut bytes: u64) -> Option<()> {
    while bytes > 0 {
        let buf = r.fill_buf().ok()?;
        if buf.is_empty() {
            return None;
        }
        let n = usize::try_from(bytes.min(buf.len() as u64)).ok()?;
        r.consume(n);
        bytes -= n as u64;
    }
    Some(())
}

/// Skips a GIF data stream: length-prefixed sub-blocks ending with a zero-length one.
fn skip_gif_subblocks(r: &mut impl BufRead, steps: &mut usize) -> Option<()> {
    loop {
        *steps += 1;
        if *steps > MAX_HEADER_BLOCKS {
            return None;
        }
        let mut len = [0u8; 1];
        r.read_exact(&mut len).ok()?;
        if len[0] == 0 {
            return Some(());
        }
        skip_buffered(r, u64::from(len[0]))?;
    }
}

/// Walks a GIF's blocks, skipping the LZW data by its length headers and counting the image
/// descriptors (`0x2C`). Reads no pixels; a corrupt block stops the walk.
fn gif_animation_header(src: &Source) -> Option<AnimationHeader> {
    let mut r = src.reader().ok()?;
    let mut head = [0u8; 6];
    r.read_exact(&mut head).ok()?;
    if &head != b"GIF87a" && &head != b"GIF89a" {
        return None;
    }
    let mut lsd = [0u8; 7];
    r.read_exact(&mut lsd).ok()?;
    let width = u32::from(u16::from_le_bytes([lsd[0], lsd[1]]));
    let height = u32::from(u16::from_le_bytes([lsd[2], lsd[3]]));
    if width == 0 || height == 0 {
        return None;
    }
    let packed = lsd[4];
    if packed & 0x80 != 0 {
        skip_buffered(&mut r, 3u64 * (1u64 << ((packed & 7) + 1)))?;
    }
    let mut steps = 0usize;
    let mut frames = 0u32;
    loop {
        steps += 1;
        if steps > MAX_HEADER_BLOCKS {
            return None;
        }
        let mut intro = [0u8; 1];
        if r.read_exact(&mut intro).is_err() {
            break; // truncated after the blocks read so far
        }
        match intro[0] {
            0x3B => break,
            0x21 => {
                let mut label = [0u8; 1];
                r.read_exact(&mut label).ok()?;
                skip_gif_subblocks(&mut r, &mut steps)?;
            }
            0x2C => {
                let mut desc = [0u8; 9];
                r.read_exact(&mut desc).ok()?;
                let packed = desc[8];
                if packed & 0x80 != 0 {
                    skip_buffered(&mut r, 3u64 * (1u64 << ((packed & 7) + 1)))?;
                }
                let mut code_size = [0u8; 1];
                r.read_exact(&mut code_size).ok()?;
                frames = frames.saturating_add(1);
                skip_gif_subblocks(&mut r, &mut steps)?;
            }
            _ => return None,
        }
    }
    (frames > 0).then_some(AnimationHeader { frames, width, height })
}

/// Walks a WebP RIFF container's chunks by their length headers, reading the VP8X animation flag
/// and canvas size and counting `ANMF` chunks. Reads no pixel data.
fn webp_animation_header(src: &Source) -> Option<AnimationHeader> {
    let mut r = src.reader().ok()?;
    let mut head = [0u8; 12];
    r.read_exact(&mut head).ok()?;
    if &head[..4] != b"RIFF" || &head[8..12] != b"WEBP" {
        return None;
    }
    let riff_size = u64::from(u32::from_le_bytes(head[4..8].try_into().ok()?));
    let end = 8u64.saturating_add(riff_size);
    let mut pos = 12u64;
    let mut animated = false;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut frames = 0u32;
    let mut steps = 0usize;
    while pos.saturating_add(8) <= end {
        steps += 1;
        if steps > MAX_HEADER_BLOCKS {
            return None;
        }
        r.seek(SeekFrom::Start(pos)).ok()?;
        let mut ch = [0u8; 8];
        if r.read_exact(&mut ch).is_err() {
            break; // truncated chunk header
        }
        let size = u64::from(u32::from_le_bytes(ch[4..8].try_into().ok()?));
        let padded = size.saturating_add(size & 1);
        let next = pos.saturating_add(8).saturating_add(padded);
        if next > end || next <= pos {
            return None; // malformed length, or no progress
        }
        match &ch[..4] {
            b"VP8X" => {
                if size < 10 {
                    return None;
                }
                let mut body = [0u8; 10];
                r.read_exact(&mut body).ok()?;
                animated = body[0] & 0x02 != 0;
                width = u32::from_le_bytes([body[4], body[5], body[6], 0]) + 1;
                height = u32::from_le_bytes([body[7], body[8], body[9], 0]) + 1;
            }
            b"ANMF" => frames = frames.saturating_add(1),
            _ => {}
        }
        pos = next;
    }
    if !animated {
        return Some(AnimationHeader { frames: 1, width, height });
    }
    if frames == 0 || width == 0 || height == 0 {
        return None;
    }
    Some(AnimationHeader { frames, width, height })
}

/// Walks PNG chunk headers up to `acTL` (its `num_frames` field) or the image data. Stops as soon
/// as either is found, so an APNG's count costs a few bytes; a still PNG has no `acTL`.
fn png_animation_header(src: &Source) -> Option<AnimationHeader> {
    let mut r = src.reader().ok()?;
    let mut sig = [0u8; 8];
    r.read_exact(&mut sig).ok()?;
    if &sig != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut width = 0u32;
    let mut height = 0u32;
    let mut steps = 0usize;
    loop {
        steps += 1;
        if steps > 4096 {
            return None;
        }
        let mut head = [0u8; 8];
        r.read_exact(&mut head).ok()?;
        let len = u64::from(u32::from_be_bytes(head[..4].try_into().ok()?));
        match &head[4..8] {
            b"IHDR" => {
                if len < 8 {
                    return None;
                }
                let mut body = [0u8; 8];
                r.read_exact(&mut body).ok()?;
                width = u32::from_be_bytes(body[..4].try_into().ok()?);
                height = u32::from_be_bytes(body[4..8].try_into().ok()?);
                // skip the rest of IHDR and its CRC
                skip_bytes(&mut r, len.saturating_sub(8).saturating_add(4))?;
            }
            b"acTL" => {
                if len < 8 {
                    return None;
                }
                let mut body = [0u8; 8];
                r.read_exact(&mut body).ok()?;
                let frames = u32::from_be_bytes(body[..4].try_into().ok()?).max(1);
                if width == 0 || height == 0 {
                    return None;
                }
                return Some(AnimationHeader { frames, width, height });
            }
            b"IDAT" | b"IEND" | b"fdAT" => {
                if width == 0 || height == 0 {
                    return None;
                }
                return Some(AnimationHeader { frames: 1, width, height });
            }
            // the chunk and its CRC
            _ => skip_bytes(&mut r, len.saturating_add(4))?,
        }
    }
}

/// Frame count from the container's headers, capped like [`decode_frames`]: an animation whose
/// full canvas would exceed [`MAX_ANIMATION_BYTES`] is not counted (it decodes as its first frame,
/// with an unknown count too).
fn capped_frames(header: AnimationHeader, format: FormatId, width: u32, height: u32) -> Option<u32> {
    capped_frames_with_cap(header, format, width, height, MAX_ANIMATION_BYTES)
}

fn capped_frames_with_cap(header: AnimationHeader, format: FormatId, width: u32, height: u32, cap: u64) -> Option<u32> {
    let frames = header.frames.max(1);
    // A still image (other than GIF, whose decode goes through the frame iterator) never hits
    // the animation cap.
    if (frames > 1 || format == FormatId::Gif) && frames_exceed_cap(frames, width, height, cap) {
        return None;
    }
    Some(frames)
}

/// Whether `frames` full-canvas RGBA frames exceed `cap` bytes, the same rule the frame iterator
/// applies after each composited frame (`total > cap`).
fn frames_exceed_cap(frames: u32, width: u32, height: u32, cap: u64) -> bool {
    u64::from(width).saturating_mul(u64::from(height)).saturating_mul(4).saturating_mul(u64::from(frames)) > cap
}

/// Whether a successful header walk says the animation is over `cap`. A walk that failed
/// (`None`) never takes this shortcut.
fn header_says_over_cap(header: Option<AnimationHeader>, format: FormatId, width: u32, height: u32, cap: u64) -> bool {
    header.is_some_and(|h| capped_frames_with_cap(h, format, width, height, cap).is_none())
}

/// Frame count that can be known from headers alone. `header` is the container walk's result
/// when the caller already ran it.
fn frame_count(
    src: &Source,
    format: FormatId,
    width: u32,
    height: u32,
    header: Option<AnimationHeader>,
) -> Result<Option<u32>> {
    Ok(match format {
        FormatId::Gif => header.and_then(|h| capped_frames(h, format, width, height)),
        FormatId::Webp => {
            if let Some(header) = header {
                return Ok(capped_frames(header, format, width, height));
            }
            // a container the walk could not read: fall back to the decoder's own header check
            let dec = WebPDecoder::new(src.reader()?).map_err(err)?;
            if dec.has_animation() { None } else { Some(1) }
        }
        _ => Some(1),
    })
}

/// The info of every format but PNG, which has its own header scan ([`png_scan`]).
fn info_from(
    dec: &mut impl ImageDecoder,
    src: &Source,
    format: FormatId,
    header: Option<AnimationHeader>,
) -> Result<ImageInfo> {
    let (width, height) = dec.dimensions();
    let (bits_per_channel, has_alpha) = color_traits(dec.color_type());
    Ok(ImageInfo {
        format,
        codec: ID,
        width,
        height,
        frame_count: frame_count(src, format, width, height, header)?,
        has_alpha,
        bits_per_channel,
        // a malformed orientation tag is not worth failing the image over
        orientation: dec.orientation().map(orientation).unwrap_or_default(),
        icc_profile: dec.icc_profile().ok().flatten().map(Arc::from),
        exif: dec.exif_metadata().ok().flatten().map(Arc::from),
    })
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

/// Size and frame count of a GIF, WebP or PNG from its headers. `None` for other formats and for
/// containers the walk cannot read to their end.
fn animation_header(src: &Source, format: FormatId) -> Option<AnimationHeader> {
    match format {
        FormatId::Gif => gif_animation_header(src),
        FormatId::Webp => webp_animation_header(src),
        FormatId::Png => png_animation_header(src),
        _ => None,
    }
}

/// Decodes only the first composited frame of an animated GIF, WebP or APNG, using the same
/// frame iterator and compositing path as the full decode so the pixels match its frame 0.
/// `None` when the file holds no animation.
fn decode_first_animation_frame(src: &Source, format: FormatId, cancel: &CancelToken) -> Result<Option<ImageBuf>> {
    let mut frames = match format {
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
    let Some(frame) = frames.next() else { return Ok(None) };
    cancel.check()?;
    let buf = frame.map_err(err)?.into_buffer();
    let (w, h) = buf.dimensions();
    Ok(Some(ImageBuf::new(w, h, PixelFormat::Rgba8, buf.into_raw())?))
}

/// Upper bound for the pixels of all frames of one animation. Longer animations are shown as
/// their first frame rather than truncated (a cut animation would loop at the wrong point).
pub const MAX_ANIMATION_BYTES: u64 = 512 * 1024 * 1024;

/// Whether the file holds all bytes its RIFF header declares. A cut WebP still has a header
/// walk result counting the chunks whose headers survived; its frame decode errors, so it must
/// not take the over-cap shortcut.
fn webp_container_complete(src: &Source) -> bool {
    let Ok(mut r) = src.reader() else { return false };
    let mut head = [0u8; 12];
    if r.read_exact(&mut head).is_err() {
        return false;
    }
    let riff_size = u64::from(u32::from_le_bytes([head[4], head[5], head[6], head[7]]));
    src.len().is_ok_and(|len| len >= 8u64.saturating_add(riff_size))
}

/// Whether an APNG's chunk stream really holds enough frames to exceed `cap` after decoding.
/// `acTL` only declares a count; a cut or malformed file may hold fewer frames (today's frame
/// iterator then plays the shorter animation or errors). Walks chunk headers like [`png_scan`]
/// and counts complete frame data sequences, stopping at the first frame that pushes the total
/// over the cap, so valid over-cap files (and files cut after that point) take the shortcut while
/// shorter or broken ones keep the old path and its result.
fn apng_reaches_cap(src: &Source, width: u32, height: u32, cap: u64) -> bool {
    let frame_bytes = u64::from(width).saturating_mul(u64::from(height)).saturating_mul(4);
    if frame_bytes == 0 {
        return false;
    }
    let max_frames = u32::try_from(cap / frame_bytes).unwrap_or(u32::MAX);
    let file_len = src.len().unwrap_or(u64::MAX);
    let Ok(mut r) = src.reader() else { return false };
    let mut sig = [0u8; 8];
    if r.read_exact(&mut sig).is_err() || sig != PNG_SIG {
        return false;
    }
    let mut pos = 8u64;
    let mut frames = 0u32;
    let mut expected_seq = 0u32;
    let mut expect_data = false;
    let mut frame_has_data = false;
    let skip = |r: &mut SourceReader, pos: &mut u64, bytes: u64| -> bool {
        let Some(next) = pos.checked_add(bytes) else { return false };
        if next > file_len || r.seek(SeekFrom::Current(i64::try_from(bytes).unwrap_or(i64::MAX))).is_err() {
            return false;
        }
        *pos = next;
        true
    };
    loop {
        let mut head = [0u8; 8];
        if r.read_exact(&mut head).is_err() {
            return false;
        }
        pos = pos.saturating_add(8);
        let len = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        let kind: [u8; 4] = head[4..8].try_into().expect("four bytes");
        match &kind {
            b"fcTL" => {
                if len != 26 {
                    return false;
                }
                let mut b = [0u8; 26];
                let mut stored = [0u8; 4];
                if r.read_exact(&mut b).is_err() || r.read_exact(&mut stored).is_err() {
                    return false;
                }
                pos = pos.saturating_add(30);
                if !crc_ok(&kind, &b, u32::from_be_bytes(stored)) {
                    return false;
                }
                if frame_has_data {
                    frames = frames.saturating_add(1);
                    if frames > max_frames {
                        return true;
                    }
                }
                let seq = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                if seq != expected_seq {
                    return false;
                }
                expected_seq = expected_seq.wrapping_add(1);
                let fw = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
                let fh = u32::from_be_bytes([b[8], b[9], b[10], b[11]]);
                let fx = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
                let fy = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
                let in_bounds = fw != 0
                    && fh != 0
                    && width.checked_sub(fx).is_some_and(|w| fw <= w)
                    && height.checked_sub(fy).is_some_and(|h| fh <= h);
                if !in_bounds || !matches!(b[24], 0..=2) || !matches!(b[25], 0..=1) {
                    return false;
                }
                expect_data = true;
                frame_has_data = false;
            }
            b"fdAT" => {
                if len < 4 {
                    return false;
                }
                let mut seqb = [0u8; 4];
                if r.read_exact(&mut seqb).is_err() {
                    return false;
                }
                pos = pos.saturating_add(4);
                let seq = u32::from_be_bytes(seqb);
                if seq != expected_seq {
                    return false;
                }
                expected_seq = expected_seq.wrapping_add(1);
                if expect_data {
                    expect_data = false;
                    frame_has_data = true;
                } else if !frame_has_data {
                    return false;
                }
                if !skip(&mut r, &mut pos, len - 4 + 4) {
                    return false;
                }
            }
            b"IDAT" => {
                if expect_data {
                    expect_data = false;
                    frame_has_data = true;
                }
                if !skip(&mut r, &mut pos, len + 4) {
                    return false;
                }
            }
            b"IEND" => {
                if frame_has_data {
                    frames = frames.saturating_add(1);
                    if frames > max_frames {
                        return true;
                    }
                }
                return false;
            }
            _ => {
                if !skip(&mut r, &mut pos, len + 4) {
                    return false;
                }
            }
        }
    }
}

/// Browsers treat GIF delays of 0–10 ms as 100 ms; authors rely on it.
pub fn effective_delay(numer: u32, denom: u32) -> Duration {
    let ms = if denom == 0 { 0.0 } else { numer as f64 / denom as f64 };
    if ms <= 10.0 { Duration::from_millis(100) } else { Duration::from_secs_f64(ms / 1000.0) }
}

/// Every composited frame of an animated GIF or WebP (an APNG goes through [`png_decode`]).
/// `None` for formats or files that are not animation containers, and for animations over
/// [`MAX_ANIMATION_BYTES`].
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
        let header = animation_header(src, format);
        info_from(&mut dec, src, format, header)
    }

    /// The first frame of a multi-frame GIF, WebP or APNG, composited exactly as the full decode
    /// composites it. Still images have no preview (the full decode is already a single frame).
    fn preview(
        &self,
        src: &Source,
        format: FormatId,
        _target_side: u32,
        cancel: &CancelToken,
    ) -> Result<Option<ImageBuf>> {
        cancel.check()?;
        let Some(header) = animation_header(src, format) else { return Ok(None) };
        if header.frames <= 1 || capped_frames(header, format, header.width, header.height).is_none() {
            return Ok(None);
        }
        decode_first_animation_frame(src, format, cancel)
    }

    fn decode(&self, src: &Source, format: FormatId, cancel: &CancelToken) -> Result<Decoded> {
        if format == FormatId::Png {
            return png_decode(src, cancel);
        }
        cancel.check()?;
        let header = animation_header(src, format);
        let mut dec = open(src, format)?;
        let mut info = info_from(&mut dec, src, format, header)?;
        if header_says_over_cap(header, format, info.width, info.height, MAX_ANIMATION_BYTES)
            && (format != FormatId::Webp || webp_container_complete(src))
        {
            return decode_still(dec, src, info, cancel);
        }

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
        decode_still(dec, src, info, cancel)
    }

    /// Frame 0 of an animation without decoding the frames after it, which are only counted (from
    /// the container's headers). Everything else decodes as [`Decoder::decode`] does.
    fn decode_first_frame(&self, src: &Source, format: FormatId, cancel: &CancelToken) -> Result<FirstFrame> {
        cancel.check()?;
        if !matches!(format, FormatId::Gif | FormatId::Webp | FormatId::Png) {
            return self.decode(src, format, cancel).map(FirstFrame::from_decoded);
        }
        match animation_header(src, format) {
            Some(header) if header.frames > 1 => {}
            // one frame, or a container the header walk could not read to its end: decoding it
            // whole says how many frames it really has, or what is wrong with it
            _ => return self.decode(src, format, cancel).map(FirstFrame::from_decoded),
        }
        let mut info = self.probe(src, format)?;
        match info.frame_count {
            // the animation control chunk turned out to be invalid: a still image
            Some(1) => return self.decode(src, format, cancel).map(FirstFrame::from_decoded),
            Some(frames) => {
                if let Some(image) = decode_first_animation_frame(src, format, cancel)? {
                    // composited frames are 8-bit RGBA canvases
                    info.bits_per_channel = 8;
                    return Ok(FirstFrame {
                        decoded: Decoded::still(info, image),
                        dropped_frames: frames.saturating_sub(1) as usize,
                    });
                }
            }
            // over the animation limit: the full decode shows it as a still image too
            None => {}
        }
        let decoded = match format {
            FormatId::Png => png_decode_still(src.reader()?, info, None, cancel)?,
            _ => decode_still(open(src, format)?, src, info, cancel)?,
        };
        Ok(FirstFrame { decoded, dropped_frames: 0 })
    }
}

/// The single image `dec` holds, for every format but PNG ([`png_decode_still`]).
fn decode_still(dec: impl ImageDecoder, src: &Source, info: ImageInfo, cancel: &CancelToken) -> Result<Decoded> {
    // refuse before allocating, with the size the RGBA output will need
    let out_format = match info.bits_per_channel {
        16 => PixelFormat::Rgba16,
        32 => PixelFormat::RgbaF32,
        _ => PixelFormat::Rgba8,
    };
    ImageBuf::byte_len(info.width, info.height, out_format)?;
    if info.format == FormatId::Bmp {
        cancel.check()?;
        if let Some(image) = crate::builtin::bmp::decode_fast(src, cancel, info.width, info.height)? {
            cancel.check()?;
            return Ok(Decoded::still(info, image));
        }
    }
    let image = decode_rgba(dec, info.width, info.height)?;
    cancel.check()?;
    Ok(Decoded::still(info, image))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk_be(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut c = (payload.len() as u32).to_be_bytes().to_vec();
        c.extend_from_slice(kind);
        c.extend_from_slice(payload);
        c.extend_from_slice(&[0; 4]); // CRC (the header walk does not check it)
        c
    }

    fn chunk_be_crc(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut c = (payload.len() as u32).to_be_bytes().to_vec();
        c.extend_from_slice(kind);
        c.extend_from_slice(payload);
        let mut h = crc32fast::Hasher::new();
        h.update(kind);
        h.update(payload);
        c.extend_from_slice(&h.finalize().to_be_bytes());
        c
    }

    /// A minimal APNG chunk stream the frame walk accepts: `frames` full-canvas frames, the
    /// first on `IDAT`, the rest on `fdAT`, with valid sequence numbers and `fcTL` CRCs.
    fn apng_walk_bytes(frames: u32, w: u32, h: u32) -> Vec<u8> {
        let mut out = PNG_SIG.to_vec();
        let mut ihdr = w.to_be_bytes().to_vec();
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        out.extend(chunk_be_crc(b"IHDR", &ihdr));
        let mut actl = frames.to_be_bytes().to_vec();
        actl.extend_from_slice(&0u32.to_be_bytes());
        out.extend(chunk_be_crc(b"acTL", &actl));
        let mut seq = 0u32;
        for i in 0..frames {
            let mut fctl = seq.to_be_bytes().to_vec();
            seq += 1;
            fctl.extend_from_slice(&w.to_be_bytes());
            fctl.extend_from_slice(&h.to_be_bytes());
            fctl.extend_from_slice(&0u32.to_be_bytes()); // x
            fctl.extend_from_slice(&0u32.to_be_bytes()); // y
            fctl.extend_from_slice(&1u16.to_be_bytes()); // delay num
            fctl.extend_from_slice(&10u16.to_be_bytes()); // delay den
            fctl.push(0); // dispose
            fctl.push(0); // blend
            out.extend(chunk_be_crc(b"fcTL", &fctl));
            if i == 0 {
                out.extend(chunk_be(b"IDAT", &[1, 2, 3]));
            } else {
                let fdat = seq.to_be_bytes().to_vec();
                seq += 1;
                out.extend(chunk_be(b"fdAT", &fdat));
            }
        }
        out.extend(chunk_be(b"IEND", &[]));
        out
    }

    fn chunk_le(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut c = kind.to_vec();
        c.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        c.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            c.push(0);
        }
        c
    }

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

    fn png_bytes(frames: Option<u32>, w: u32, h: u32) -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = w.to_be_bytes().to_vec();
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend(chunk_be(b"IHDR", &ihdr));
        if let Some(n) = frames {
            let mut actl = n.to_be_bytes().to_vec();
            actl.extend_from_slice(&0u32.to_be_bytes());
            png.extend(chunk_be(b"acTL", &actl));
        }
        png.extend(chunk_be(b"IDAT", &[1, 2, 3]));
        png.extend(chunk_be(b"IEND", &[]));
        png
    }

    fn webp_bytes(frames: u32, animated: bool) -> Vec<u8> {
        let mut body = b"WEBP".to_vec();
        let mut vp8x = vec![if animated { 0x02 | 0x10 } else { 0x10 }, 0, 0, 0];
        vp8x.extend_from_slice(&[7, 0, 0]); // canvas 8 wide
        vp8x.extend_from_slice(&[5, 0, 0]); // canvas 6 high
        body.extend(chunk_le(b"VP8X", &vp8x));
        body.extend(chunk_le(b"LIST", &[1, 2, 3])); // an odd chunk before the frames
        if animated {
            body.extend(chunk_le(b"ANIM", &[0; 6]));
            for _ in 0..frames {
                body.extend(chunk_le(b"ANMF", &[0; 16]));
            }
        }
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend(body);
        out
    }

    #[test]
    fn header_walks_count_frames_and_dimensions() {
        let gif = gif_animation_header(&Source::from_bytes("a.gif", gif_bytes(3))).unwrap();
        assert_eq!((gif.frames, gif.width, gif.height), (3, 1, 1));
        let one = gif_animation_header(&Source::from_bytes("a.gif", gif_bytes(1))).unwrap();
        assert_eq!(one.frames, 1);

        let png = png_animation_header(&Source::from_bytes("a.png", png_bytes(Some(12), 8, 6))).unwrap();
        assert_eq!((png.frames, png.width, png.height), (12, 8, 6));
        let still = png_animation_header(&Source::from_bytes("a.png", png_bytes(None, 8, 6))).unwrap();
        assert_eq!((still.frames, still.width, still.height), (1, 8, 6));

        let anim = webp_animation_header(&Source::from_bytes("a.webp", webp_bytes(7, true))).unwrap();
        assert_eq!((anim.frames, anim.width, anim.height), (7, 8, 6));
        let still = webp_animation_header(&Source::from_bytes("a.webp", webp_bytes(0, false))).unwrap();
        assert_eq!(still.frames, 1);
    }

    #[test]
    fn frame_counts_are_capped_like_the_decode_iterator() {
        let big = AnimationHeader { frames: 200, width: 1280, height: 720 };
        assert_eq!(capped_frames(big, FormatId::Png, 1280, 720), None, "200 x 3.6 MiB is over 512 MiB");
        // 96 x 1280x720x4 = 337.5 MiB: kept
        let fits = AnimationHeader { frames: 96, width: 1280, height: 720 };
        assert_eq!(capped_frames(fits, FormatId::Gif, 1280, 720), Some(96));
        // a single huge GIF frame over the cap is treated like decode_frames returning None
        let one = AnimationHeader { frames: 1, width: 16_384, height: 16_384 };
        assert_eq!(capped_frames(one, FormatId::Gif, 16_384, 16_384), None);
        // a still PNG/WebP is never capped by the animation budget
        let still = AnimationHeader { frames: 1, width: 16_384, height: 16_384 };
        assert_eq!(capped_frames(still, FormatId::Png, 16_384, 16_384), Some(1));

        // an acTL claiming a huge count leaves the probe count unknown instead of overflowing
        let huge = png_bytes(Some(u32::MAX), 1280, 720);
        let src = Source::from_bytes("huge.png", huge);
        let header = png_animation_header(&src).unwrap();
        assert_eq!(capped_frames(header, FormatId::Png, 1280, 720), None);
    }

    #[test]
    fn malformed_headers_do_not_spin_or_panic() {
        // every prefix of a valid file, and hostile lengths
        for full in [gif_bytes(3), png_bytes(Some(3), 8, 6), webp_bytes(3, true)] {
            for len in 0..=full.len() {
                let src = Source::from_bytes("cut", full[..len].to_vec());
                let _ = gif_animation_header(&src);
                let _ = png_animation_header(&src);
                let _ = webp_animation_header(&src);
            }
        }
        // a GIF sub-block length of 255 running past EOF, a WebP chunk size of u32::MAX, an
        // APNG chunk length of u32::MAX
        let mut gif = gif_bytes(1);
        let at = gif.len() - 5; // the first sub-block's length byte
        gif[at] = 0xff;
        assert!(gif_animation_header(&Source::from_bytes("bad.gif", gif)).is_none());

        let mut webp = webp_bytes(1, true);
        let anmf = webp.windows(4).position(|w| w == b"ANMF").unwrap();
        webp[anmf + 4..anmf + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(webp_animation_header(&Source::from_bytes("bad.webp", webp)).is_none());

        let mut png = png_bytes(Some(3), 8, 6);
        png[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(png_animation_header(&Source::from_bytes("bad.png", png)).is_none());
    }

    /// The old rule: the frame iterator decodes full-canvas RGBA frames and returns `None` as
    /// soon as the running total is strictly over the cap.
    fn old_rule_keeps(frame_bytes: u64, frames: u32, cap: u64) -> bool {
        let mut total = 0u64;
        for _ in 0..frames {
            total += frame_bytes;
            if total > cap {
                return true;
            }
        }
        false
    }

    #[test]
    fn cap_decision_matches_the_frame_iterator_at_exact_and_one_over() {
        let cases = [
            (1280u32, 720u32, 145u32, 146u32, MAX_ANIMATION_BYTES),
            (4, 4, 5, 6, 64 * 5), // exactly at the cap and one frame over
            (1, 1, 3, 4, 4 * 3),  // one-pixel frames
            (0, 1, 0, 1, 0),      // zero size adds no bytes
        ];
        for (w, h, at, over, cap) in cases {
            let frame_bytes = u64::from(w) * u64::from(h) * 4;
            assert_eq!(
                frames_exceed_cap(at, w, h, cap),
                old_rule_keeps(frame_bytes, at, cap),
                "{w}x{h} at {at} cap {cap}"
            );
            assert_eq!(
                frames_exceed_cap(over, w, h, cap),
                old_rule_keeps(frame_bytes, over, cap),
                "{w}x{h} over {over} cap {cap}"
            );
            for format in [FormatId::Gif, FormatId::Webp, FormatId::Png] {
                let at_h = AnimationHeader { frames: at, width: w, height: h };
                let over_h = AnimationHeader { frames: over, width: w, height: h };
                assert_eq!(
                    capped_frames_with_cap(at_h, format, w, h, cap).is_none(),
                    old_rule_keeps(frame_bytes, at.max(1), cap),
                    "{format:?} {w}x{h} at {at}"
                );
                assert_eq!(
                    capped_frames_with_cap(over_h, format, w, h, cap).is_none(),
                    old_rule_keeps(frame_bytes, over.max(1), cap),
                    "{format:?} {w}x{h} over {over}"
                );
            }
        }
        // 145 x 1280x720x4 is under 512 MiB; 146 is over.
        assert!(!frames_exceed_cap(145, 1280, 720, MAX_ANIMATION_BYTES));
        assert!(frames_exceed_cap(146, 1280, 720, MAX_ANIMATION_BYTES));
    }

    #[test]
    fn header_decision_keeps_walk_failures_apart_from_over_cap() {
        let over = AnimationHeader { frames: 3, width: 4, height: 4 };
        let fits = AnimationHeader { frames: 2, width: 4, height: 4 };
        let cap = 128;
        for format in [FormatId::Gif, FormatId::Webp, FormatId::Png] {
            assert!(header_says_over_cap(Some(over), format, 4, 4, cap));
            assert!(!header_says_over_cap(Some(fits), format, 4, 4, cap));
            // a failed walk is not an over-cap animation
            assert!(!header_says_over_cap(None, format, 4, 4, cap));
        }
        // malformed GIF/WebP headers fail the walk instead of claiming over-cap
        let bad_gif = b"not a gif".to_vec();
        assert!(gif_animation_header(&Source::from_bytes("bad.gif", bad_gif)).is_none());
        let bad_webp = b"not a webp".to_vec();
        assert!(webp_animation_header(&Source::from_bytes("bad.webp", bad_webp)).is_none());
        assert!(!header_says_over_cap(
            gif_animation_header(&Source::from_bytes("bad.gif", b"not a gif".to_vec())),
            FormatId::Gif,
            1,
            1,
            0
        ));
    }

    #[test]
    fn truncated_headers_never_take_the_over_cap_shortcut_early() {
        // GIF and WebP header walks count frames present in the file, not a declared count.
        let gif = gif_bytes(3);
        let webp = webp_bytes(3, true);
        let cap = 8; // 1x1 RGBA: two frames fit exactly, three are over
        for len in 0..=gif.len() {
            let src = Source::from_bytes("cut.gif", gif[..len].to_vec());
            let header = gif_animation_header(&src);
            let want = header.is_some_and(|h| frames_exceed_cap(h.frames.max(1), 1, 1, cap));
            assert_eq!(header_says_over_cap(header, FormatId::Gif, 1, 1, cap), want, "gif len {len}");
            if header.is_none() {
                assert!(!header_says_over_cap(header, FormatId::Gif, 1, 1, cap));
            }
        }
        assert!(webp_container_complete(&Source::from_bytes("a.webp", webp.clone())));
        for len in 0..=webp.len() {
            let src = Source::from_bytes("cut.webp", webp[..len].to_vec());
            // A cut container keeps the old path even if the header walk saw three ANMF headers.
            let cut_complete = webp_container_complete(&src);
            assert_eq!(cut_complete, len == webp.len(), "webp complete len {len}");
            let shortcut = header_says_over_cap(webp_animation_header(&src), FormatId::Webp, 8, 6, cap) && cut_complete;
            if len < webp.len() {
                assert!(!shortcut, "truncated webp len {len} must keep the old path");
            }
        }
        assert!(header_says_over_cap(
            webp_animation_header(&Source::from_bytes("a.webp", webp)),
            FormatId::Webp,
            8,
            6,
            cap
        ));

        // APNG: acTL declares a count; the walk counts complete frame data sequences present.
        let png3 = apng_walk_bytes(3, 4, 4);
        let png2 = apng_walk_bytes(2, 4, 4);
        let at_cap = 2 * 4 * 4 * 4;
        assert!(!apng_reaches_cap(&Source::from_bytes("2.png", png2.clone()), 4, 4, at_cap), "at cap");
        assert!(apng_reaches_cap(&Source::from_bytes("3.png", png3.clone()), 4, 4, at_cap), "one over");
        assert!(!apng_reaches_cap(&Source::from_bytes("3.png", png3.clone()), 4, 4, at_cap + 64), "under cap");
        let iend_head_start = png3.len() - 12;
        for len in 0..=png3.len() {
            let src = Source::from_bytes("cut.png", png3[..len].to_vec());
            let got = apng_reaches_cap(&src, 4, 4, at_cap);
            assert_eq!(got, len >= iend_head_start + 8, "png len {len}");
        }
        // malformed / non-PNG input never takes the shortcut
        assert!(!apng_reaches_cap(&Source::from_bytes("bad", b"nope".to_vec()), 4, 4, 0));
    }
}

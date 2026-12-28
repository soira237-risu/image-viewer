//! The `image` crate's pure-Rust decoders: PNG, GIF, WebP, BMP, ICO, TIFF, TGA, PNM, QOI, DDS,
//! OpenEXR, Radiance HDR — and JPEG as a fallback behind zune-jpeg.
//!
//! A still PNG's `cICP` chunk (PNG 3rd edition) describes its colour by code points and takes
//! precedence over an `iCCP` profile: with an HDR transfer (PQ, HLG) the pixels become linear
//! float light, 1.0 = SDR white ([`crate::cicp::to_scrgb`]); with wide-gamut SDR primaries they
//! get a profile made from the code points ([`Cicp::sdr_icc`]).

use std::io::{BufRead, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::Duration;

use image::codecs::gif::GifDecoder;
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::{AnimationDecoder, ColorType, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use iv_core::{
    CancelToken, Error, FormatId, ImageBuf, ImageInfo, MAX_BUFFER_BYTES, Orientation, PixelFormat, Result, Source,
};

use crate::cicp::{self, Cicp};
use crate::decoder::{Animation, AnimationFrame, Decoded, Decoder, DecoderInfo};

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
    let frames = header.frames.max(1);
    // A still image (other than GIF, whose decode goes through the frame iterator) never hits
    // the animation cap.
    if frames > 1 || format == FormatId::Gif {
        let total =
            u64::from(width).saturating_mul(u64::from(height)).saturating_mul(4).saturating_mul(u64::from(frames));
        if total > MAX_ANIMATION_BYTES {
            return None;
        }
    }
    Some(frames)
}

/// Frame count that can be known from headers alone.
fn frame_count(src: &Source, format: FormatId, width: u32, height: u32) -> Result<Option<u32>> {
    Ok(match format {
        FormatId::Gif => gif_animation_header(src).and_then(|h| capped_frames(h, format, width, height)),
        FormatId::Webp => {
            if let Some(header) = webp_animation_header(src) {
                return Ok(capped_frames(header, format, width, height));
            }
            // a container the walk could not read: fall back to the decoder's own header check
            let dec = WebPDecoder::new(src.reader()?).map_err(err)?;
            if dec.has_animation() { None } else { Some(1) }
        }
        FormatId::Png => {
            if let Some(header) = png_animation_header(src) {
                return Ok(capped_frames(header, format, width, height));
            }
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
        frame_count: frame_count(src, format, width, height)?,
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
        let mut dec = open(src, format)?;
        Ok(info_from(&mut dec, src, format)?.0)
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
        let header = match format {
            FormatId::Gif => gif_animation_header(src),
            FormatId::Webp => webp_animation_header(src),
            FormatId::Png => png_animation_header(src),
            _ => return Ok(None),
        };
        let Some(header) = header else { return Ok(None) };
        if header.frames <= 1 {
            return Ok(None);
        }
        if capped_frames(header, format, header.width, header.height).is_none() {
            return Ok(None);
        }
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

    fn decode(&self, src: &Source, format: FormatId, cancel: &CancelToken) -> Result<Decoded> {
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
        let mut image = decode_rgba(dec, info.width, info.height)?;
        cancel.check()?;
        if let Some(c) = hdr {
            image = cicp::to_scrgb(&image, c)?;
            cancel.check()?;
        }
        Ok(Decoded::still(info, image))
    }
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
        assert_eq!(frame_count(&src, FormatId::Png, 1280, 720).unwrap(), None);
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
}

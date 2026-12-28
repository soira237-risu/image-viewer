//! The `image` crate's pure-Rust decoders: PNG, GIF, WebP, BMP, ICO, TIFF, TGA, PNM, QOI, DDS,
//! OpenEXR, Radiance HDR — and JPEG as a fallback behind zune-jpeg.
//!
//! A still PNG's `cICP` chunk (PNG 3rd edition) describes its colour by code points and takes
//! precedence over an `iCCP` profile: with an HDR transfer (PQ, HLG) the pixels become linear
//! float light, 1.0 = SDR white ([`crate::cicp::to_scrgb`]); with wide-gamut SDR primaries they
//! get a profile made from the code points ([`Cicp::sdr_icc`]).

use std::io::{Read, Seek, SeekFrom};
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

//! JPEG via `zune-jpeg`: SIMD-accelerated, pure Rust, decodes straight to RGBA.
//!
//! A JPEG with a gain map (Ultra HDR, ISO 21496-1) is decoded as the SDR picture it is, with
//! the gain map as its [`Decoded::hdr`] ([`crate::ultrahdr`]).

use std::sync::Arc;

use iv_core::{CancelToken, Error, FormatId, ImageBuf, ImageInfo, PixelFormat, Result, Source};
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use super::exif;
use crate::builtin::cancel_io::{CancelSlice, cancelled_result};
use crate::decoder::{Decoded, Decoder, DecoderInfo};

const ID: &str = "zune-jpeg";

/// JPEG's own limit is 65535 per side; zune defaults to 16384, which would refuse panoramas.
const MAX_SIDE: usize = u16::MAX as usize;

pub struct ZuneJpegDecoder {
    info: DecoderInfo,
}

impl Default for ZuneJpegDecoder {
    fn default() -> Self {
        Self { info: DecoderInfo { id: ID, name: "zune-jpeg", formats: &[FormatId::Jpeg], priority: 100 } }
    }
}

fn options() -> DecoderOptions {
    DecoderOptions::default().set_max_width(MAX_SIDE).set_max_height(MAX_SIDE).jpeg_set_out_colorspace(ColorSpace::RGBA)
}

fn err(e: impl std::fmt::Debug) -> Error {
    Error::decode(ID, format!("{e:?}"))
}

/// Builds the info from a decoder whose headers are decoded.
fn info_from<T: zune_core::bytestream::ZByteReaderTrait>(dec: &JpegDecoder<T>) -> Result<ImageInfo> {
    let (w, h) = dec.dimensions().ok_or_else(|| err("headers not decoded"))?;
    let parsed_exif = dec.exif().and_then(|raw| exif::parse(raw));
    Ok(ImageInfo {
        format: FormatId::Jpeg,
        codec: ID,
        width: w as u32,
        height: h as u32,
        frame_count: Some(1),
        has_alpha: false,
        bits_per_channel: 8,
        orientation: parsed_exif.as_ref().map(exif::orientation).unwrap_or_default(),
        icc_profile: dec.icc_profile().map(Arc::from),
        exif: dec.exif().map(|e| Arc::from(e.as_slice())),
    })
}

fn decode_reader<T: zune_core::bytestream::ZByteReaderTrait>(mut dec: JpegDecoder<T>) -> Result<(ImageInfo, ImageBuf)> {
    dec.decode_headers().map_err(err)?;
    let info = info_from(&dec)?;
    ImageBuf::byte_len(info.width, info.height, PixelFormat::Rgba8)?;
    let pixels = dec.decode().map_err(err)?;
    let image = ImageBuf::new(info.width, info.height, PixelFormat::Rgba8, pixels)?;
    Ok((info, image))
}

fn decode_bytes(bytes: &[u8], cancel: &CancelToken) -> Result<(ImageInfo, ImageBuf)> {
    decode_reader(JpegDecoder::new_with_options(CancelSlice::new(bytes, cancel), options()))
}

impl Decoder for ZuneJpegDecoder {
    fn info(&self) -> &DecoderInfo {
        &self.info
    }

    fn probe(&self, src: &Source, _format: FormatId) -> Result<ImageInfo> {
        // headers only: the reader stops at the first scan, so huge files cost a few KB
        let mut dec = JpegDecoder::new_with_options(src.reader()?, options());
        dec.decode_headers().map_err(err)?;
        info_from(&dec)
    }

    fn preview(
        &self,
        src: &Source,
        _format: FormatId,
        _target_side: u32,
        cancel: &CancelToken,
    ) -> Result<Option<ImageBuf>> {
        let mut dec = JpegDecoder::new_with_options(src.reader()?, options());
        dec.decode_headers().map_err(err)?;
        let Some(parsed) = dec.exif().and_then(|raw| exif::parse(raw)) else { return Ok(None) };
        let Some(thumb) = exif::jpeg_thumbnail(&parsed) else { return Ok(None) };
        cancel.check()?;
        let (_, image) = cancelled_result(decode_bytes(thumb, cancel), cancel)?;
        Ok(Some(image))
    }

    fn decode(&self, src: &Source, _format: FormatId, cancel: &CancelToken) -> Result<Decoded> {
        cancelled_result(self.decode_inner(src, cancel), cancel)
    }
}

impl ZuneJpegDecoder {
    fn decode_inner(&self, src: &Source, cancel: &CancelToken) -> Result<Decoded> {
        cancel.check()?;
        let bytes = src.read_all()?;
        cancel.check()?;
        let (info, image) = decode_bytes(&bytes, cancel)?;
        cancel.check()?;
        // never fails the JPEG: a gain map that cannot be used is left out
        let hdr = crate::ultrahdr::hdr_gain(&bytes, &image, cancel);
        cancel.check()?;
        Ok(Decoded { hdr, ..Decoded::still(info, image) })
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use image::{DynamicImage, ImageFormat, RgbImage};

    use super::*;
    use crate::builtin::cancel_io::cancelled_result;
    use crate::builtin::cancel_io::test_support::{CancellingZ, TriggerStats};

    fn noise_jpeg(w: u32, h: u32) -> Vec<u8> {
        let img = RgbImage::from_fn(w, h, |x, y| {
            let mut v = x.wrapping_mul(374_761_393) ^ y.wrapping_mul(668_265_263);
            v ^= v >> 13;
            v = v.wrapping_mul(1_274_126_177);
            v ^= v >> 16;
            image::Rgb([v as u8, (v >> 8) as u8, (v >> 16) as u8])
        });
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img).write_to(&mut out, ImageFormat::Jpeg).unwrap();
        out.into_inner()
    }

    fn jpeg_with_trigger(bytes: &[u8], limit: usize) -> (Result<()>, Arc<TriggerStats>) {
        let token = CancelToken::new();
        let slice = CancelSlice::new(bytes, &token);
        let (trigger, stats) = CancellingZ::new(slice, &token, limit);
        let dec = JpegDecoder::new_with_options(trigger, options());
        (cancelled_result(decode_reader(dec).map(|_| ()), &token), stats)
    }

    /// Cancels once `limit` input bytes were handed out; early, middle and late positions all
    /// make the decoder stop within the reader's amortised check instead of reading the rest.
    #[test]
    fn jpeg_stops_reading_input_when_cancelled() {
        let bytes = noise_jpeg(512, 512);
        let (result, stats) = jpeg_with_trigger(&bytes, usize::MAX);
        result.unwrap();
        let total = stats.handed();
        assert!(total > 4096, "jpeg fixture too small: {total} bytes");
        for (label, frac) in [("early", 0.15), ("middle", 0.5), ("late", 0.85)] {
            let limit = ((total as f64) * frac) as usize;
            let (result, stats) = jpeg_with_trigger(&bytes, limit);
            assert!(matches!(result, Err(Error::Cancelled)), "{label}: {result:?}");
            assert!(stats.bytes_after() <= 4096, "{label}: {} bytes handed out after cancel", stats.bytes_after());
            assert!(stats.calls_after() <= 300, "{label}: {} calls after cancel", stats.calls_after());
        }
    }
}

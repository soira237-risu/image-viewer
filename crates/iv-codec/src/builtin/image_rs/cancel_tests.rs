//! Deterministic cancellation tests for the PNG and TIFF decoder readers: cancel from inside
//! the input at an early, middle and late byte count, then check the decoder stopped there.

use std::io::Cursor;
use std::sync::Arc;

use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};

use super::*;
use crate::builtin::cancel_io::cancelled_result;
use crate::builtin::cancel_io::test_support::{CancellingReader, TriggerStats};

/// Deterministically cancels a decode once `limit` input bytes were handed out and reports
/// how many bytes/calls it took afterwards.
fn cancel_points(
    name: &str,
    total: usize,
    max_after_bytes: usize,
    max_after_calls: usize,
    decode: impl Fn(usize) -> (Result<()>, Arc<TriggerStats>),
) {
    assert!(total > 0, "{name}: decoder read no input");
    for (label, frac) in [("early", 0.15), ("middle", 0.5), ("late", 0.85)] {
        let limit = ((total as f64) * frac) as usize;
        let (result, stats) = decode(limit);
        assert!(matches!(result, Err(Error::Cancelled)), "{name} {label}: {result:?}");
        assert!(
            stats.bytes_after() <= max_after_bytes,
            "{name} {label}: {} bytes handed out after cancel (max {max_after_bytes})",
            stats.bytes_after()
        );
        assert!(
            stats.calls_after() <= max_after_calls,
            "{name} {label}: {} calls after cancel (max {max_after_calls})",
            stats.calls_after()
        );
    }
}

fn noise_png(w: u32, h: u32) -> Vec<u8> {
    let img = RgbaImage::from_fn(w, h, |x, y| {
        let mut v = x.wrapping_mul(374_761_393) ^ y.wrapping_mul(668_265_263);
        v ^= v >> 13;
        v = v.wrapping_mul(1_274_126_177);
        v ^= v >> 16;
        Rgba([v as u8, (v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8])
    });
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(img).write_to(&mut out, ImageFormat::Png).unwrap();
    out.into_inner()
}

/// A TIFF of one-row PackBits strips: the decoder reads strip by strip through its reader.
fn packbits_tiff(w: u32, h: u32) -> Vec<u8> {
    let val = 128u8;
    let row_bytes = w as usize * 4;
    let mut rows = Vec::with_capacity(h as usize);
    for _ in 0..h {
        let mut row = Vec::new();
        let mut rem = row_bytes;
        while rem > 0 {
            let run = rem.min(128);
            if run == 1 {
                row.push(0);
                row.push(val);
            } else {
                row.push((257 - run) as u8);
                row.push(val);
            }
            rem -= run;
        }
        rows.push(row);
    }
    let entries = 11u16;
    let bits_pos = 8 + 2 + 12 * entries as usize + 4;
    let offsets_pos = bits_pos + 8;
    let counts_pos = offsets_pos + h as usize * 4;
    let data_pos = counts_pos + h as usize * 4;
    let mut offsets = Vec::new();
    let mut counts = Vec::new();
    let mut data = Vec::new();
    let mut off = data_pos as u32;
    for row in &rows {
        offsets.push(off);
        counts.push(row.len() as u32);
        data.extend_from_slice(row);
        off += row.len() as u32;
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"II");
    out.extend_from_slice(&42u16.to_le_bytes());
    out.extend_from_slice(&8u32.to_le_bytes());
    out.extend_from_slice(&entries.to_le_bytes());
    let mut entry = |tag: u16, typ: u16, count: u32, value: u32| {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&typ.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&value.to_le_bytes());
    };
    entry(256, 4, 1, w);
    entry(257, 4, 1, h);
    entry(258, 3, 4, bits_pos as u32);
    entry(259, 3, 1, 0x8005);
    entry(262, 3, 1, 2);
    entry(273, 4, h, offsets_pos as u32);
    entry(277, 3, 1, 4);
    entry(278, 4, 1, 1);
    entry(279, 4, h, counts_pos as u32);
    entry(284, 3, 1, 1);
    entry(338, 3, 1, 2);
    out.extend_from_slice(&0u32.to_le_bytes());
    for _ in 0..4 {
        out.extend_from_slice(&8u16.to_le_bytes());
    }
    for o in offsets {
        out.extend_from_slice(&o.to_le_bytes());
    }
    for c in counts {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out.extend_from_slice(&data);
    out
}

fn png_with_trigger(bytes: &[u8], w: u32, h: u32, limit: usize) -> (Result<()>, Arc<TriggerStats>) {
    let token = CancelToken::new();
    let src = Source::from_bytes("a.png", bytes.to_vec());
    let reader = src.reader().unwrap();
    let inner = CancelReader::new(reader, &token);
    let (trigger, stats) = CancellingReader::new(inner, &token, limit);
    let result = (|| -> Result<()> {
        let filtered = PngChunkReader::new(trigger).map_err(Error::Io)?;
        png_decode_rgba(filtered, w, h).map(|_| ())
    })();
    (cancelled_result(result, &token), stats)
}

fn tiff_with_trigger(bytes: &[u8], w: u32, h: u32, limit: usize) -> (Result<()>, Arc<TriggerStats>) {
    let token = CancelToken::new();
    let src = Source::from_bytes("a.tif", bytes.to_vec());
    let reader = src.reader().unwrap();
    let inner = CancelReader::new(reader, &token);
    let (trigger, stats) = CancellingReader::new(inner, &token, limit);
    let result = (|| -> Result<()> {
        let mut reader = ImageReader::with_format(trigger, ImageFormat::Tiff);
        reader.limits(limits());
        let dec = reader.into_decoder().map_err(err)?;
        decode_rgba(dec, w, h).map(|_| ())
    })();
    (cancelled_result(result, &token), stats)
}

#[test]
fn png_stops_reading_input_when_cancelled() {
    let (w, h) = (512, 512);
    let bytes = noise_png(w, h);
    let (result, stats) = png_with_trigger(&bytes, w, h, usize::MAX);
    result.unwrap();
    let total = stats.handed();
    cancel_points("png", total, 0, 2, |limit| png_with_trigger(&bytes, w, h, limit));
}

#[test]
fn tiff_stops_reading_input_when_cancelled() {
    let (w, h) = (256, 256);
    let bytes = packbits_tiff(w, h);
    let (result, stats) = tiff_with_trigger(&bytes, w, h, usize::MAX);
    result.unwrap();
    let total = stats.handed();
    cancel_points("tiff", total, 0, 2, |limit| tiff_with_trigger(&bytes, w, h, limit));
}

//! Fast bulk-row decoder for uncompressed 24/32-bit BMPs.
//!
//! Matches `image-0.25.10`'s `BmpDecoder` bit for bit, including its quirk that
//! 32-bit `BI_RGB` and `BI_BITFIELDS` pixels without an alpha mask are opaque
//! (the fourth byte is discarded). Every other BMP shape falls back to `image`.

use std::io::{Read, Seek, SeekFrom};

use iv_core::{CancelToken, Error, ImageBuf, PixelFormat, Result, Source};
use rayon::prelude::*;

const MAX_SIDE: i32 = 0xFFFF;
const STRIP_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Header {
    width: usize,
    height: usize,
    top_down: bool,
    bpp: u8,
    has_alpha: bool,
    data_offset: usize,
    row_stride: usize,
    row_data: usize,
}

fn u16_le(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

fn u32_le(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes([*b.get(at)?, *b.get(at + 1)?, *b.get(at + 2)?, *b.get(at + 3)?]))
}

fn i32_le(b: &[u8], at: usize) -> Option<i32> {
    u32_le(b, at).map(|v| v as i32)
}

/// Parses the subset of BMP headers the fast path reproduces exactly. Returns
/// `None` for anything unusual (core header, palettes, RLE, 16-bit, unknown
/// bitfields, out-of-range dimensions), leaving it to `image`.
fn parse_header(b: &[u8]) -> Option<Header> {
    if b.len() < 18 || &b[0..2] != b"BM" {
        return None;
    }
    let data_offset = u32_le(b, 10)? as usize;
    let header_size = u32_le(b, 14)?;
    if !matches!(header_size, 40 | 52 | 56 | 108 | 124) {
        return None;
    }
    if b.len() < 18 + 36 {
        return None;
    }
    let h = &b[14..];
    let width = i32_le(h, 4)?;
    let height = i32_le(h, 8)?;
    let planes = u16_le(h, 12)?;
    let bit_count = u16_le(h, 14)?;
    let compression = u32_le(h, 16)?;

    // `image` rejects negative widths and sides over 0xFFFF (a negative height
    // is top-down; abs(height) over the soft limit is left to the fallback).
    if planes != 1 || width <= 0 || width > MAX_SIDE || height == 0 || height == i32::MIN {
        return None;
    }
    let top_down = height < 0;
    let h_abs = height.checked_abs()?;
    if h_abs > MAX_SIDE {
        return None;
    }
    let bpp = match (bit_count, compression) {
        (24, 0) => 24u8,
        (32, 0) => 32u8,
        (32, 3) => {
            // Only the two standard 32-bit bitfield layouts (BGRX / BGRA)
            // are handled here; anything else goes through `image`.
            let r = u32_le(b, 54)?;
            let g = u32_le(b, 58)?;
            let bl = u32_le(b, 62)?;
            let alpha_mask = if matches!(header_size, 56 | 108 | 124) { u32_le(b, 66)? } else { 0 };
            if r != 0x00FF_0000 || g != 0x0000_FF00 || bl != 0x0000_00FF {
                return None;
            }
            if alpha_mask != 0 && alpha_mask != 0xFF00_0000 {
                return None;
            }
            let width_usize = width as usize;
            let height_usize = h_abs as usize;
            let row_data = width_usize.checked_mul(4)?;
            let row_stride = row_data;
            return Some(Header {
                width: width_usize,
                height: height_usize,
                top_down,
                bpp: 32,
                has_alpha: alpha_mask != 0,
                data_offset,
                row_stride,
                row_data,
            });
        }
        _ => return None,
    };
    let width_usize = width as usize;
    let height_usize = h_abs as usize;
    let row_data = width_usize.checked_mul(if bpp == 24 { 3 } else { 4 })?;
    let row_stride = (row_data + 3) & !3;
    Some(Header {
        width: width_usize,
        height: height_usize,
        top_down,
        bpp,
        has_alpha: false,
        data_offset,
        row_stride,
        row_data,
    })
}

#[inline(always)]
fn swizzle_row(src: &[u8], dst: &mut [u8], bpp: u8, has_alpha: bool) {
    match (bpp, has_alpha) {
        (24, _) => {
            for (s, d) in src.as_chunks::<3>().0.iter().zip(dst.as_chunks_mut::<4>().0.iter_mut()) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 0xFF;
            }
        }
        (32, true) => {
            for (s, d) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0.iter_mut()) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
        }
        _ => {
            for (s, d) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0.iter_mut()) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 0xFF;
            }
        }
    }
}

fn alloc_out(width: usize, height: usize) -> Result<Vec<u8>> {
    let out_len = width * height * 4;
    let mut out = Vec::new();
    out.try_reserve_exact(out_len).map_err(|_| Error::TooLarge {
        width: width as u32,
        height: height as u32,
        bytes: out_len as u64,
    })?;
    out.resize(out_len, 0);
    Ok(out)
}

/// Decodes a BMP straight into an RGBA8 buffer when the file is an
/// uncompressed 24/32-bit BI_RGB (or standard BGRA/BGRX BI_BITFIELDS) image.
/// Returns `Ok(None)` for every other file so the caller falls back to `image`.
pub(crate) fn decode_fast(
    src: &Source,
    cancel: &CancelToken,
    expect_w: u32,
    expect_h: u32,
) -> Result<Option<ImageBuf>> {
    cancel.check()?;
    let head = src.read_head(70)?;
    let Some(header) = parse_header(&head) else { return Ok(None) };
    if header.width as u32 != expect_w || header.height as u32 != expect_h {
        return Ok(None);
    }
    let Some(total) = header.row_stride.checked_mul(header.height) else { return Ok(None) };

    let out = if let Some(bytes) = src.as_slice() {
        let Some(pixel) = bytes.get(header.data_offset..).and_then(|s| s.get(..total)) else {
            return Ok(None);
        };
        let mut out = alloc_out(header.width, header.height)?;
        decode_slice(pixel, &mut out, &header, cancel)?;
        out
    } else {
        let Some(out) = decode_file(src, &header, cancel)? else { return Ok(None) };
        out
    };
    Ok(Some(ImageBuf::new(header.width as u32, header.height as u32, PixelFormat::Rgba8, out)?))
}

fn decode_slice(pixel: &[u8], out: &mut [u8], h: &Header, cancel: &CancelToken) -> Result<()> {
    let out_stride = h.width * 4;
    let parallel = h.width * h.height >= 64 * 1024 && rayon::current_num_threads() > 1;
    let convert = |dst_row: &mut [u8], out_y: usize| {
        let src_y = if h.top_down { out_y } else { h.height - 1 - out_y };
        let src_row = &pixel[src_y * h.row_stride..src_y * h.row_stride + h.row_data];
        swizzle_row(src_row, dst_row, h.bpp, h.has_alpha);
    };
    if parallel {
        let band_rows = 64usize;
        out.par_chunks_mut(band_rows * out_stride).enumerate().try_for_each(|(bi, band)| {
            cancel.check()?;
            let base_y = bi * band_rows;
            for (r, dst_row) in band.chunks_exact_mut(out_stride).enumerate() {
                convert(dst_row, base_y + r);
            }
            Ok::<(), Error>(())
        })?;
    } else {
        for (out_y, dst_row) in out.chunks_exact_mut(out_stride).enumerate() {
            if out_y % 256 == 0 {
                cancel.check()?;
            }
            convert(dst_row, out_y);
        }
    }
    Ok(())
}

fn decode_file(src: &Source, h: &Header, cancel: &CancelToken) -> Result<Option<Vec<u8>>> {
    let mut reader = src.reader()?;
    reader.seek(SeekFrom::Start(h.data_offset as u64))?;
    let mut out = alloc_out(h.width, h.height)?;
    let out_stride = h.width * 4;
    let rows_per_strip = (STRIP_BYTES / h.row_stride).max(1);
    let mut strip = vec![0u8; rows_per_strip.min(h.height) * h.row_stride];
    let parallel = h.width * h.height >= 64 * 1024 && rayon::current_num_threads() > 1;
    let mut row = 0usize;
    while row < h.height {
        cancel.check()?;
        let rows = rows_per_strip.min(h.height - row);
        let bytes = rows * h.row_stride;
        if let Err(e) = reader.read_exact(&mut strip[..bytes]) {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                return Ok(None);
            }
            return Err(Error::Io(e));
        }
        let out_row_start = if h.top_down { row } else { h.height - row - rows };
        let out_chunk = &mut out[out_row_start * out_stride..(out_row_start + rows) * out_stride];
        let convert = |dst_row: &mut [u8], r: usize| {
            let strip_r = if h.top_down { r } else { rows - 1 - r };
            let src_row = &strip[strip_r * h.row_stride..strip_r * h.row_stride + h.row_data];
            swizzle_row(src_row, dst_row, h.bpp, h.has_alpha);
        };
        if parallel {
            out_chunk.par_chunks_mut(out_stride).enumerate().try_for_each(|(r, dst_row)| {
                cancel.check()?;
                convert(dst_row, r);
                Ok::<(), Error>(())
            })?;
        } else {
            for (r, dst_row) in out_chunk.chunks_exact_mut(out_stride).enumerate() {
                convert(dst_row, r);
            }
        }
        row += rows;
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_bytes(w: i32, h: i32, bpp: u16, comp: u32, header_size: u32) -> Vec<u8> {
        let mut b = vec![0u8; 80];
        b[0..2].copy_from_slice(b"BM");
        b[10..14].copy_from_slice(&54u32.to_le_bytes());
        b[14..18].copy_from_slice(&header_size.to_le_bytes());
        b[18..22].copy_from_slice(&w.to_le_bytes());
        b[22..26].copy_from_slice(&h.to_le_bytes());
        b[26..28].copy_from_slice(&1u16.to_le_bytes());
        b[28..30].copy_from_slice(&bpp.to_le_bytes());
        b[30..34].copy_from_slice(&comp.to_le_bytes());
        b
    }

    #[test]
    fn parse_header_accepts_fast_shapes_and_rejects_others() {
        assert!(parse_header(&header_bytes(5, 3, 24, 0, 40)).is_some());
        assert!(parse_header(&header_bytes(5, -3, 32, 0, 40)).is_some());
        assert!(parse_header(&header_bytes(5, 3, 24, 0, 124)).is_some());
        assert!(parse_header(&header_bytes(0, 3, 24, 0, 40)).is_none());
        assert!(parse_header(&header_bytes(5, 0, 24, 0, 40)).is_none());
        assert!(parse_header(&header_bytes(5, i32::MIN, 24, 0, 40)).is_none());
        assert!(parse_header(&header_bytes(65536, 3, 24, 0, 40)).is_none());
        assert!(parse_header(&header_bytes(5, 3, 16, 0, 40)).is_none());
        assert!(parse_header(&header_bytes(5, 3, 8, 0, 40)).is_none());
        assert!(parse_header(&header_bytes(5, 3, 24, 0, 12)).is_none());
        assert!(parse_header(&header_bytes(5, 3, 24, 1, 40)).is_none());
        let mut bits = header_bytes(5, 3, 32, 3, 40);
        bits[54..58].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        bits[58..62].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        bits[62..66].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        assert!(parse_header(&bits).is_some());
    }

    #[test]
    fn decode_slice_checks_cancel_between_bands() {
        let h = Header {
            width: 5,
            height: 5,
            top_down: false,
            bpp: 24,
            has_alpha: false,
            data_offset: 54,
            row_stride: 16,
            row_data: 15,
        };
        let pixel = vec![0x55u8; h.row_stride * h.height];
        let mut out = vec![0u8; h.width * h.height * 4];
        let token = CancelToken::new();
        token.cancel();
        match decode_slice(&pixel, &mut out, &h, &token) {
            Err(Error::Cancelled) => {}
            other => panic!("expected Cancelled, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn decode_file_checks_cancel() {
        let dir = std::env::temp_dir().join(format!("iv-bmp-unit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.bmp");
        std::fs::write(&path, vec![0u8; 64]).unwrap();
        let h = Header {
            width: 5,
            height: 5,
            top_down: false,
            bpp: 24,
            has_alpha: false,
            data_offset: 0,
            row_stride: 16,
            row_data: 15,
        };
        let token = CancelToken::new();
        token.cancel();
        let src = Source::from_path(&path);
        assert!(matches!(decode_file(&src, &h, &token), Err(Error::Cancelled)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

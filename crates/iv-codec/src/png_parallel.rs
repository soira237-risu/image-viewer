//! Parallel PNG encoding: the same Adaptive filter and deflate level as the `image`/`png` path,
//! split into row bands compressed with raw deflate in parallel, each band after the first using
//! the last 32 KiB of the previous filtered band as its preset dictionary so cross-band matches
//! are kept. Only the IDAT chunk boundaries and deflate block boundaries differ from the serial
//! encoder; the inflated (filtered) IDAT bytes and every other chunk are identical.

use std::io::Write;

use flate2::write::ZlibEncoder;
use flate2::{Compress, Compression, FlushCompress, Status};
use rayon::prelude::*;

/// Raw pixel bytes per band target (about 1 MiB, including each row's filter byte).
const BAND_BYTES: usize = 1024 * 1024;
/// Bytes of history seeded into each band's deflate stream from the previous band.
const DICT_BYTES: usize = 32 * 1024;

/// How many rows a band holds for a row of `row_bytes` bytes (at least one).
pub(crate) fn band_rows(row_bytes: usize) -> usize {
    (BAND_BYTES / row_bytes.saturating_add(1)).max(1)
}

/// A PNG colour type and bit depth the parallel encoder writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ColorType {
    pub png_code: u8,
    pub channels: usize,
    pub bit_depth: u8,
}

impl ColorType {
    pub(crate) fn new(image: image::ColorType) -> Option<Self> {
        use image::ColorType as C;
        Some(match image {
            C::L8 => Self { png_code: 0, channels: 1, bit_depth: 8 },
            C::L16 => Self { png_code: 0, channels: 1, bit_depth: 16 },
            C::La8 => Self { png_code: 4, channels: 2, bit_depth: 8 },
            C::La16 => Self { png_code: 4, channels: 2, bit_depth: 16 },
            C::Rgb8 => Self { png_code: 2, channels: 3, bit_depth: 8 },
            C::Rgb16 => Self { png_code: 2, channels: 3, bit_depth: 16 },
            C::Rgba8 => Self { png_code: 6, channels: 4, bit_depth: 8 },
            C::Rgba16 => Self { png_code: 6, channels: 4, bit_depth: 16 },
            _ => return None,
        })
    }
    fn bytes_per_pixel(self) -> usize {
        self.channels * usize::from(self.bit_depth / 8)
    }
}

#[derive(Clone, Copy)]
struct Band {
    r0: usize,
    r1: usize,
}

struct BandOut {
    data: Vec<u8>,
    adler: u32,
    raw_len: u64,
}

fn paeth_fpnge(a: u8, b: u8, c: u8) -> u8 {
    let pa = b.max(c) - c.min(b);
    let pb = a.max(c) - c.min(a);
    let pc = if (a < c) == (c < b) { pa.max(pb) - pa.min(pb) } else { 255 };
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn apply_filter(filter: u8, cur: &[u8], above: &[u8], bpp: usize, out: &mut [u8]) {
    const CHUNK: usize = 32;
    let len = cur.len();
    let b = bpp.min(len);
    match filter {
        2 => {
            let (oc, orem) = out.as_chunks_mut::<CHUNK>();
            let (cc, crem) = cur.as_chunks::<CHUNK>();
            let (ac, arem) = above.as_chunks::<CHUNK>();
            for ((o, c), a) in oc.iter_mut().zip(cc).zip(ac) {
                for k in 0..CHUNK {
                    o[k] = c[k].wrapping_sub(a[k]);
                }
            }
            for ((o, &c), &a) in orem.iter_mut().zip(crem).zip(arem) {
                *o = c.wrapping_sub(a);
            }
        }
        1 => {
            out[..b].copy_from_slice(&cur[..b]);
            let (oc, orem) = out[b..].as_chunks_mut::<CHUNK>();
            let (cc, crem) = cur[b..].as_chunks::<CHUNK>();
            let (lc, lrem) = cur[..len - b].as_chunks::<CHUNK>();
            for ((o, c), l) in oc.iter_mut().zip(cc).zip(lc) {
                for k in 0..CHUNK {
                    o[k] = c[k].wrapping_sub(l[k]);
                }
            }
            for ((o, &c), &l) in orem.iter_mut().zip(crem).zip(lrem) {
                *o = c.wrapping_sub(l);
            }
        }
        3 => {
            for ((o, &c), &a) in out[..b].iter_mut().zip(&cur[..b]).zip(&above[..b]) {
                *o = c.wrapping_sub(a >> 1);
            }
            let (oc, orem) = out[b..].as_chunks_mut::<CHUNK>();
            let (cc, crem) = cur[b..].as_chunks::<CHUNK>();
            let (lc, lrem) = cur[..len - b].as_chunks::<CHUNK>();
            let (ac, arem) = above[b..].as_chunks::<CHUNK>();
            for (((o, c), l), a) in oc.iter_mut().zip(cc).zip(lc).zip(ac) {
                for k in 0..CHUNK {
                    o[k] = c[k].wrapping_sub((l[k] & a[k]).wrapping_add((l[k] ^ a[k]) >> 1));
                }
            }
            for (((o, &c), &l), &a) in orem.iter_mut().zip(crem).zip(lrem).zip(arem) {
                *o = c.wrapping_sub((l & a).wrapping_add((l ^ a) >> 1));
            }
        }
        _ => {
            for ((o, &c), &a) in out[..b].iter_mut().zip(&cur[..b]).zip(&above[..b]) {
                *o = c.wrapping_sub(paeth_fpnge(0, a, 0));
            }
            let (oc, orem) = out[b..].as_chunks_mut::<CHUNK>();
            let (cc, crem) = cur[b..].as_chunks::<CHUNK>();
            let (lc, lrem) = cur[..len - b].as_chunks::<CHUNK>();
            let (ac, arem) = above[b..].as_chunks::<CHUNK>();
            let (uc, urem) = above[..len - b].as_chunks::<CHUNK>();
            for ((((o, c), l), a), ul) in oc.iter_mut().zip(cc).zip(lc).zip(ac).zip(uc) {
                for k in 0..CHUNK {
                    o[k] = c[k].wrapping_sub(paeth_fpnge(l[k], a[k], ul[k]));
                }
            }
            for ((((o, &c), &l), &a), &ul) in orem.iter_mut().zip(crem).zip(lrem).zip(arem).zip(urem) {
                *o = c.wrapping_sub(paeth_fpnge(l, a, ul));
            }
        }
    }
}

/// Adaptive-filters rows `r0..r1`: Up, Sub, Avg, Paeth in that order, cheapest signed-byte sum
/// wins with ties to the later filter, early stop at cost 0 — exactly the png crate's choice.
fn filter_rows(raw: &[u8], row_bytes: usize, bpp: usize, r0: usize, r1: usize) -> Vec<u8> {
    let zero = vec![0u8; row_bytes];
    let stride = row_bytes + 1;
    let mut out = vec![0u8; (r1 - r0) * stride];
    for idx in 0..(r1 - r0) {
        let r = r0 + idx;
        let cur = &raw[r * row_bytes..(r + 1) * row_bytes];
        let above: &[u8] = if r == 0 { &zero } else { &raw[(r - 1) * row_bytes..r * row_bytes] };
        let row = &mut out[idx * stride + 1..(idx + 1) * stride];
        let (mut best, mut min_cost, mut last) = (0u8, u64::MAX, 0u8);
        for filter in [2u8, 1, 3, 4] {
            apply_filter(filter, cur, above, bpp, row);
            last = filter;
            let cost: u64 = row.iter().map(|&v| u64::from((v as i8).unsigned_abs())).sum();
            if cost <= min_cost {
                min_cost = cost;
                best = filter;
                if cost == 0 {
                    break;
                }
            }
        }
        if last != best {
            apply_filter(best, cur, above, bpp, row);
        }
        out[idx * stride] = best;
    }
    out
}

/// Adler-32 of `data`, starting from `start` (1 for a fresh checksum).
fn adler32(start: u32, data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    const NMAX: usize = 5552;
    let (mut a, mut b) = (start & 0xffff, start >> 16);
    for chunk in data.chunks(NMAX) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16) | a
}

/// Combines the Adler-32 of two consecutive chunks (`len2` bytes in the second).
fn adler32_combine(a1: u32, a2: u32, len2: u64) -> u32 {
    const MOD: u64 = 65521;
    let rem = len2 % MOD;
    let a = (u64::from(a1 & 0xffff) + u64::from(a2 & 0xffff) + MOD - 1) % MOD;
    let b = (u64::from(a1 >> 16) + u64::from(a2 >> 16) + rem * (u64::from(a1 & 0xffff) + MOD - 1)) % MOD;
    (b as u32) << 16 | a as u32
}

/// Raw deflates `data` at `level`; with `dict` the window starts with those bytes. `last` finishes
/// the stream, otherwise a sync flush makes the output usable before the next band.
fn deflate_band(data: &[u8], dict: Option<&[u8]>, level: u32, last: bool) -> Result<Vec<u8>, String> {
    let mut c = Compress::new(Compression::new(level), false);
    if let Some(dict) = dict {
        c.set_dictionary(dict).map_err(|e| e.to_string())?;
    }
    let flush = if last { FlushCompress::Finish } else { FlushCompress::Sync };
    let mut out = vec![0u8; data.len() + data.len() / 8 + 131_072];
    let mut pos = 0usize;
    let mut written = 0usize;
    loop {
        let input = if pos < data.len() { &data[pos..] } else { &[][..] };
        let res = c.compress(input, &mut out[written..], flush).map_err(|e| e.to_string())?;
        pos = c.total_in() as usize;
        let new_written = c.total_out() as usize;
        let progress = new_written != written;
        written = new_written;
        match res {
            Status::StreamEnd => break,
            Status::Ok => {
                if pos == data.len() && written < out.len() {
                    if !last {
                        break;
                    }
                    // only `StreamEnd` ends the last band: never write a stream without its end
                    if !progress {
                        return Err("deflate did not finish the stream".into());
                    }
                }
                if written == out.len() {
                    out.resize(out.len().saturating_mul(2), 0);
                }
            }
            Status::BufError => {
                if written == out.len() {
                    out.resize(out.len().saturating_mul(2), 0);
                } else if !progress {
                    return Err("deflate made no progress".into());
                }
            }
        }
    }
    out.truncate(written);
    Ok(out)
}

/// zlib stream header (CMF 0x78 + FLEVEL/FCHECK) zlib would write for `level`.
fn zlib_header(level: u32) -> [u8; 2] {
    let flevel: u8 = if level <= 1 {
        0
    } else if level <= 5 {
        1
    } else if level == 6 {
        2
    } else {
        3
    };
    let cmf = 0x78u8;
    let flg = flevel << 6;
    let fcheck = 31 - ((u16::from(cmf) << 8 | u16::from(flg)) % 31) as u8;
    [cmf, flg | fcheck]
}

fn write_chunk(out: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) -> Result<(), String> {
    if data.len() > i32::MAX as usize {
        return Err("chunk is too large".into());
    }
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(name);
    out.extend_from_slice(data);
    let mut h = crc32fast::Hasher::new();
    h.update(&out[start..]);
    out.extend_from_slice(&h.finalize().to_be_bytes());
    Ok(())
}

/// Writes an IDAT chunk whose payload is `prefix ++ data ++ suffix` without a temporary copy.
fn write_idat(out: &mut Vec<u8>, prefix: &[u8], data: &[u8], suffix: &[u8]) -> Result<(), String> {
    let len = prefix.len() + data.len() + suffix.len();
    if len > i32::MAX as usize {
        return Err("chunk is too large".into());
    }
    out.extend_from_slice(&(len as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(b"IDAT");
    out.extend_from_slice(prefix);
    out.extend_from_slice(data);
    out.extend_from_slice(suffix);
    let mut h = crc32fast::Hasher::new();
    h.update(&out[start..]);
    out.extend_from_slice(&h.finalize().to_be_bytes());
    Ok(())
}

/// Encodes a PNG with the same pixels, colour type, bit depth and metadata chunks as the
/// `image` crate's `PngEncoder` with Adaptive filtering and deflate `level`, using one raw-deflate
/// stream per band of rows in rayon's current pool. `raw` is in PNG order (16-bit samples
/// big-endian). Returns the complete file bytes.
pub(crate) fn encode(
    width: u32,
    height: u32,
    color: ColorType,
    raw: &[u8],
    icc: Option<&[u8]>,
    exif: Option<&[u8]>,
    level: u32,
) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("the image is empty".into());
    }
    let bpp = color.bytes_per_pixel();
    let height_usize = usize::try_from(height).map_err(|_| "image too large".to_string())?;
    let row_bytes = (width as usize).checked_mul(bpp).ok_or("row too long")?;
    let total = row_bytes.checked_mul(height_usize).ok_or("image too large")?;
    if raw.len() != total {
        return Err(format!("{} pixel bytes for a {width}x{height} image", raw.len()));
    }
    let rows_per_band = band_rows(row_bytes);
    let bands: Vec<Band> = (0..height_usize)
        .step_by(rows_per_band)
        .map(|r0| Band { r0, r1: (r0 + rows_per_band).min(height_usize) })
        .collect();
    let nb = bands.len();
    let header = zlib_header(level);

    // One writer thread receives finished bands, writes them into the output in order and drops
    // each compressed band as soon as it is appended, so compressed bands and the assembled file
    // are never both held in full (`nb` may be hundreds for a 108 MP image).
    let (tx, rx) = std::sync::mpsc::channel::<(usize, Result<BandOut, String>)>();
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || -> Result<Vec<u8>, String> {
            let mut out = Vec::with_capacity(
                total.saturating_add(total / 100).saturating_add(4096)
                    + icc.map_or(0, |p| p.len())
                    + exif.map_or(0, |e| e.len()),
            );
            out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
            let mut ihdr = [0u8; 13];
            ihdr[..4].copy_from_slice(&width.to_be_bytes());
            ihdr[4..8].copy_from_slice(&height.to_be_bytes());
            ihdr[8] = color.bit_depth;
            ihdr[9] = color.png_code;
            write_chunk(&mut out, b"IHDR", &ihdr)?;
            if let Some(icc) = icc.filter(|p| !p.is_empty()) {
                let mut data = Vec::with_capacity(3 + icc.len() * 3 / 4);
                data.extend_from_slice(b"_\0\0");
                let mut z = ZlibEncoder::new(data, Compression::default());
                z.write_all(icc).map_err(|e| e.to_string())?;
                let data = z.finish().map_err(|e| e.to_string())?;
                write_chunk(&mut out, b"iCCP", &data)?;
            }
            if let Some(exif) = exif.filter(|e| !e.is_empty()) {
                write_chunk(&mut out, b"eXIf", exif)?;
            }
            let mut pending: Vec<Option<BandOut>> = (0..nb).map(|_| None).collect();
            let mut next = 0usize;
            let mut adler = 0u32;
            for _ in 0..nb {
                let (i, result) = rx.recv().map_err(|_| "band writer lost its senders".to_string())?;
                pending[i] = Some(result?);
                while next < nb
                    && let Some(band) = pending[next].take()
                {
                    adler = if next == 0 { band.adler } else { adler32_combine(adler, band.adler, band.raw_len) };
                    let prefix: &[u8] = if next == 0 { &header } else { &[] };
                    let suffix = adler.to_be_bytes();
                    let suffix: &[u8] = if next + 1 == nb { &suffix } else { &[] };
                    write_idat(&mut out, prefix, &band.data, suffix)?;
                    next += 1;
                }
            }
            write_chunk(&mut out, b"IEND", &[])?;
            Ok(out)
        });
        bands.par_iter().enumerate().for_each_with(tx, |tx, (i, band)| {
            let result = (|| -> Result<BandOut, String> {
                let filtered = filter_rows(raw, row_bytes, bpp, band.r0, band.r1);
                let adler = adler32(1, &filtered);
                let raw_len = filtered.len() as u64;
                let dict = if i > 0 {
                    let prev = bands[i - 1];
                    let need_rows = DICT_BYTES.div_ceil(row_bytes + 1).min(prev.r1 - prev.r0);
                    let tail = filter_rows(raw, row_bytes, bpp, prev.r1 - need_rows, prev.r1);
                    Some(tail[tail.len().saturating_sub(DICT_BYTES)..].to_vec())
                } else {
                    None
                };
                let data = deflate_band(&filtered, dict.as_deref(), level, i + 1 == nb)?;
                Ok(BandOut { data, adler, raw_len })
            })();
            let _ = tx.send((i, result));
        });
        writer.join().unwrap_or_else(|_| Err("band writer panicked".into()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::{DynamicImage, ImageEncoder};
    use std::borrow::Cow;

    fn old_png(img: &DynamicImage, icc: Option<&[u8]>, exif: Option<&[u8]>, best: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = PngEncoder::new_with_quality(
            &mut out,
            if best { CompressionType::Best } else { CompressionType::Default },
            FilterType::Adaptive,
        );
        if let Some(icc) = icc {
            enc.set_icc_profile(icc.to_vec()).unwrap();
        }
        if let Some(exif) = exif {
            enc.set_exif_metadata(exif.to_vec()).unwrap();
        }
        enc.write_image(img.as_bytes(), img.width(), img.height(), img.color().into()).unwrap();
        out
    }

    fn new_png(img: &DynamicImage, icc: Option<&[u8]>, exif: Option<&[u8]>, level: u32) -> Vec<u8> {
        let color = ColorType::new(img.color()).unwrap();
        let raw = img.as_bytes();
        let owned: Cow<'_, [u8]> = if color.bit_depth == 16 && cfg!(target_endian = "little") {
            Cow::Owned(raw.as_chunks::<2>().0.iter().flat_map(|s| [s[1], s[0]]).collect())
        } else {
            Cow::Borrowed(raw)
        };
        encode(img.width(), img.height(), color, &owned, icc, exif, level).unwrap()
    }

    fn chunks(png: &[u8]) -> Vec<(String, Vec<u8>)> {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let mut pos = 8;
        let mut out = Vec::new();
        while pos < png.len() {
            let len = u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap()) as usize;
            let name = std::str::from_utf8(&png[pos + 4..pos + 8]).unwrap().to_string();
            let data = png[pos + 8..pos + 8 + len].to_vec();
            let crc = u32::from_be_bytes(png[pos + 8 + len..pos + 12 + len].try_into().unwrap());
            let mut h = crc32fast::Hasher::new();
            h.update(&png[pos + 4..pos + 8 + len]);
            assert_eq!(h.finalize(), crc, "CRC of {name}");
            out.push((name, data));
            pos += 12 + len;
        }
        out
    }

    fn inflate(zlib: &[u8]) -> Vec<u8> {
        use std::io::Read;
        let mut out = Vec::new();
        flate2::read::ZlibDecoder::new(zlib).read_to_end(&mut out).unwrap();
        out
    }

    /// Non-IDAT chunks byte-equal and in the same order; concatenated IDAT data inflates to the
    /// same filtered scanlines.
    fn assert_same_pixels_and_chunks(old: &[u8], new: &[u8]) {
        let (oc, nc) = (chunks(old), chunks(new));
        let non_idat = |cs: &[(String, Vec<u8>)]| -> Vec<(String, Vec<u8>)> {
            cs.iter().filter(|(n, _)| n != "IDAT").cloned().collect()
        };
        assert_eq!(non_idat(&oc), non_idat(&nc), "non-IDAT chunks differ");
        let idat = |cs: &[(String, Vec<u8>)]| -> Vec<u8> {
            cs.iter().filter(|(n, _)| n == "IDAT").flat_map(|(_, d)| d.clone()).collect()
        };
        assert_eq!(inflate(&idat(&oc)), inflate(&idat(&nc)), "filtered IDAT data differs");
    }

    fn decode_matches(img: &DynamicImage, png: &[u8]) {
        let decoded = crate::default_registry()
            .decode(&iv_core::Source::from_bytes("t.png", png.to_vec()), &iv_core::CancelToken::never())
            .unwrap();
        if img.color().bytes_per_pixel() == 8 {
            let want = img.to_rgba16();
            let got: &[u16] = bytemuck::cast_slice(decoded.image.data());
            assert_eq!(got, want.as_raw().as_slice());
        } else {
            assert_eq!(&*decoded.image.to_rgba8(), img.to_rgba8().as_raw().as_slice());
        }
    }

    fn rgb8(w: u32, h: u32, seed: u8) -> DynamicImage {
        let data: Vec<u8> = (0..w as usize * h as usize * 3)
            .map(|i| (i as u32 * 197 + u32::from(seed)).wrapping_mul(2654435761).to_le_bytes()[1])
            .collect();
        DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, data).unwrap())
    }
    fn rgba8(w: u32, h: u32) -> DynamicImage {
        let data: Vec<u8> = (0..w as usize * h as usize * 4).map(|i| (i * 37 + i / 11) as u8).collect();
        DynamicImage::ImageRgba8(image::RgbaImage::from_raw(w, h, data).unwrap())
    }
    fn grey8(w: u32, h: u32) -> DynamicImage {
        let data: Vec<u8> = (0..w as usize * h as usize).map(|i| (i * 53 + i / 7) as u8).collect();
        DynamicImage::ImageLuma8(image::GrayImage::from_raw(w, h, data).unwrap())
    }
    fn grey_a8(w: u32, h: u32) -> DynamicImage {
        let data: Vec<u8> = (0..w as usize * h as usize * 2).map(|i| (i * 29) as u8).collect();
        DynamicImage::ImageLumaA8(image::ImageBuffer::from_raw(w, h, data).unwrap())
    }
    fn rgb16(w: u32, h: u32) -> DynamicImage {
        let data: Vec<u16> = (0..w as usize * h as usize * 3).map(|i| (i * 7919) as u16).collect();
        DynamicImage::ImageRgb16(image::ImageBuffer::from_raw(w, h, data).unwrap())
    }
    fn rgba16(w: u32, h: u32) -> DynamicImage {
        let data: Vec<u16> = (0..w as usize * h as usize * 4).map(|i| (i * 104729) as u16).collect();
        DynamicImage::ImageRgba16(image::ImageBuffer::from_raw(w, h, data).unwrap())
    }
    fn luma16(w: u32, h: u32) -> DynamicImage {
        let data: Vec<u16> = (0..w as usize * h as usize).map(|i| (i * 31) as u16).collect();
        DynamicImage::ImageLuma16(image::ImageBuffer::from_raw(w, h, data).unwrap())
    }
    fn luma_a16(w: u32, h: u32) -> DynamicImage {
        let data: Vec<u16> = (0..w as usize * h as usize * 2).map(|i| (i * 131) as u16).collect();
        DynamicImage::ImageLumaA16(image::ImageBuffer::from_raw(w, h, data).unwrap())
    }

    #[test]
    fn matches_serial_filtered_data_chunks_and_pixels_for_all_colour_types() {
        let icc = vec![0x42u8; 700];
        let exif = b"II*\0\x08\0\0\0".to_vec();
        // Each is larger than one 1 MiB band where possible so multiple bands are exercised.
        type Case<'a> = (DynamicImage, Option<&'a [u8]>, Option<&'a [u8]>);
        let cases: Vec<Case> = vec![
            (grey8(400, 3000), Some(&icc), None),          // 2 bands
            (grey_a8(300, 2000), None, Some(&exif)),       // 2 bands
            (rgb8(200, 1800, 7), Some(&icc), Some(&exif)), // 2 bands
            (rgba8(160, 1800), Some(&icc), None),          // 2 bands
            (luma16(300, 2000), None, None),               // 2 bands
            (luma_a16(220, 1400), None, Some(&exif)),      // 1-2 bands
            (rgb16(300, 700), Some(&icc), Some(&exif)),    // 2 bands
            (rgba16(220, 700), None, Some(&exif)),         // 2 bands
        ];
        for (img, icc, exif) in cases {
            let old = old_png(&img, icc, exif, false);
            let new = new_png(&img, icc, exif, 6);
            assert_same_pixels_and_chunks(&old, &new);
            decode_matches(&img, &new);
            if icc.is_some() || exif.is_some() {
                let old_best = old_png(&img, icc, exif, true);
                let new_best = new_png(&img, icc, exif, 9);
                assert_same_pixels_and_chunks(&old_best, &new_best);
                decode_matches(&img, &new_best);
            }
        }
    }

    #[test]
    fn band_edges_and_tiny_sizes_match_serial() {
        let cases = vec![
            (1u32, 1u32), // single pixel, single row, single band
            (1, 400_000), // width 1, many bands (row_bytes = 3)
            (200, 1745),  // rows just below one band (band_rows = 1745)
            (200, 1746),  // rows just above one band
            (350_000, 2), // one row longer than a band (1,050,000 bytes)
            (256, 256),   // small one band
        ];
        for (w, h) in cases {
            let img = rgb8(w, h, 3);
            let old = old_png(&img, None, None, false);
            let new = new_png(&img, None, None, 6);
            assert_same_pixels_and_chunks(&old, &new);
            decode_matches(&img, &new);
        }
    }

    #[test]
    fn incompressible_and_all_zero_images_match_serial() {
        // pseudo-random (incompressible) and all-zero RGB8, 2 bands each
        let (w, h) = (200u32, 1800u32);
        let mut s = 0x1234_5678u32;
        let random: Vec<u8> = (0..(w as usize * h as usize * 3))
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                s as u8
            })
            .collect();
        let rand_img = DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, random).unwrap());
        let zero =
            DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, vec![0u8; w as usize * h as usize * 3]).unwrap());
        for img in [rand_img, zero] {
            let old = old_png(&img, None, None, false);
            let new = new_png(&img, None, None, 6);
            assert_same_pixels_and_chunks(&old, &new);
            decode_matches(&img, &new);
        }
    }

    #[test]
    fn same_bytes_for_every_pool_size() {
        // 4 bands of RGB8
        let img = rgb8(100, 14_000, 11);
        let reference = new_png(&img, None, None, 6);
        for threads in [2usize, 3, 4, 8] {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
            let out = pool.install(|| new_png(&img, None, None, 6));
            assert_eq!(out, reference, "pool of {threads} threads gave different bytes");
        }
    }

    #[test]
    fn nested_use_from_many_rayon_workers_does_not_deadlock() {
        let img = rgb8(200, 1800, 5); // 2 bands
        let reference = new_png(&img, None, None, 6);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        let outs = pool.install(|| (0..8).into_par_iter().map(|_| new_png(&img, None, None, 6)).collect::<Vec<_>>());
        for out in outs {
            assert_eq!(out, reference);
        }
    }

    #[test]
    fn bad_sizes_are_errors_not_panics() {
        let color = ColorType::new(image::ColorType::Rgb8).unwrap();
        assert!(encode(0, 10, color, &[], None, None, 6).is_err());
        assert!(encode(10, 0, color, &[], None, None, 6).is_err());
        assert!(encode(10, 10, color, &[0u8; 10], None, None, 6).is_err());
        // row length overflowing usize is impossible on 64-bit from a u32 width, but a mismatched
        // buffer is still an error rather than a panic.
        assert!(encode(u32::MAX, 2, color, &[0u8; 8], None, None, 6).is_err());
    }

    #[test]
    fn adler_combine_matches_whole_buffer() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i * 37) as u8).collect();
        for split in [1usize, 100, 31_337, 99_999] {
            let (a, b) = data.split_at(split);
            let combined = adler32_combine(adler32(1, a), adler32(1, b), b.len() as u64);
            assert_eq!(combined, adler32(1, &data));
        }
    }

    #[test]
    fn png_encoder_uses_parallel_path_above_threshold() {
        // 1024x1024 RGBA8 = 4 MiB > PNG_PARALLEL_MIN_BYTES, 5 bands
        let img = rgba8(1024, 1024);
        let encoders = crate::encode::Encoders::default();
        let enc = encoders.for_format(iv_core::FormatId::Png).unwrap();
        let opts = crate::encode::EncodeOptions::default();
        let out = enc.encode(&img, &opts, &crate::encode::Metadata::default()).unwrap();
        let old = old_png(&img, None, None, false);
        assert_same_pixels_and_chunks(&old, &out);
        decode_matches(&img, &out);
        // Best compression also uses the parallel path (level 9).
        let opts_best = crate::encode::EncodeOptions::parse(enc.options(), &["compression=best".to_string()]).unwrap();
        let out_best = enc.encode(&img, &opts_best, &crate::encode::Metadata::default()).unwrap();
        assert_same_pixels_and_chunks(&old_png(&img, None, None, true), &out_best);
        decode_matches(&img, &out_best);
    }
}

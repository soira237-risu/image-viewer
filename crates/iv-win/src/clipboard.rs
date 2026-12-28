//! What the viewer puts on the clipboard, as bytes: device-independent bitmaps for the image, a
//! file drop list for the file and UTF-16 text for the path. Building them needs no window, so
//! they are tested here; `win::shell` hands them to the clipboard.

use std::path::Path;

/// Standard clipboard formats (`CF_*` in winuser.h).
pub const CF_DIB: u32 = 8;
pub const CF_UNICODETEXT: u32 = 13;
pub const CF_HDROP: u32 = 15;
pub const CF_DIBV5: u32 = 17;

/// Registered by name: PNG bytes (alpha-aware apps such as Office, browsers and chat clients
/// read it), and the drop effect Explorer uses to tell a copied file from a cut one.
pub const PNG_FORMAT: &str = "PNG";
pub const DROP_EFFECT_FORMAT: &str = "Preferred DropEffect";
/// `DROPEFFECT_COPY`: pasting the file copies it (the viewer's file is never moved).
pub const DROPEFFECT_COPY: u32 = 1;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
/// `LCS_sRGB`: the pixels are sRGB (the decoder converted them from any embedded profile).
const LCS_SRGB: u32 = 0x7352_4742;
const LCS_GM_IMAGES: u32 = 4;
const INFO_HEADER: usize = 40;
const V5_HEADER: usize = 124;
/// Images with at least this many pixels are converted over row bands on the rayon pool.
const PARALLEL_PIXELS: u64 = 64 * 1024;

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u32_at(out: &mut [u8], at: usize, v: u32) {
    out[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_u16_at(out: &mut [u8], at: usize, v: u16) {
    out[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

/// `width * height * 4 == rgba.len()`, or a panic: a caller bug, not a user error.
fn check(rgba: &[u8], width: u32, height: u32) {
    assert_eq!(rgba.len(), width as usize * height as usize * 4, "RGBA buffer does not match {width}x{height}");
}

/// The size field of a header: 0 (allowed for these formats) when it would not fit.
fn size_field(bytes: usize) -> u32 {
    u32::try_from(bytes).unwrap_or(0)
}

/// Bytes `CF_DIB` needs for a `width`×`height` image: the header, plus bottom-up 24-bit BGR rows
/// padded to 4 bytes each. `None` when that would not fit in memory.
pub fn dib_byte_len(width: u32, height: u32) -> Option<usize> {
    let row = (width as usize).checked_mul(3)?;
    let stride = row.div_ceil(4).checked_mul(4)?;
    let image = stride.checked_mul(height as usize)?;
    INFO_HEADER.checked_add(image)
}

/// Bytes `CF_DIBV5` needs for a `width`×`height` image: the header and 32-bit BGRA rows.
pub fn dibv5_byte_len(width: u32, height: u32) -> Option<usize> {
    let image = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    V5_HEADER.checked_add(image)
}

/// Writes the `BITMAPINFOHEADER` of `dib_into` into `dst`.
fn info_header(dst: &mut [u8], width: u32, height: u32, image: usize) {
    put_u32_at(dst, 0, INFO_HEADER as u32);
    put_u32_at(dst, 4, width);
    put_u32_at(dst, 8, height); // positive: bottom-up
    put_u16_at(dst, 12, 1); // planes
    put_u16_at(dst, 14, 24);
    put_u32_at(dst, 16, BI_RGB);
    put_u32_at(dst, 20, size_field(image));
    dst[24..INFO_HEADER].fill(0); // resolution, colours used / important
}

/// Writes the `BITMAPV5HEADER` of `dibv5_into` into `dst`.
fn v5_header(dst: &mut [u8], width: u32, height: u32, image: usize) {
    put_u32_at(dst, 0, V5_HEADER as u32);
    put_u32_at(dst, 4, width);
    put_u32_at(dst, 8, height);
    put_u16_at(dst, 12, 1);
    put_u16_at(dst, 14, 32);
    put_u32_at(dst, 16, BI_BITFIELDS);
    put_u32_at(dst, 20, size_field(image));
    dst[24..40].fill(0);
    for (i, mask) in [0x00ff_0000u32, 0x0000_ff00, 0x0000_00ff, 0xff00_0000].into_iter().enumerate() {
        put_u32_at(dst, 40 + i * 4, mask); // red, green, blue, alpha
    }
    put_u32_at(dst, 56, LCS_SRGB);
    dst[60..108].fill(0); // endpoints and gamma: unused for sRGB
    put_u32_at(dst, 108, LCS_GM_IMAGES);
    dst[112..V5_HEADER].fill(0); // profile data, profile size, reserved
}

/// One 24-bit row of `dib_into`: BGR, blended over `background` when not opaque, with the row's
/// padding zeroed.
fn dib_row(src: &[u8], width: usize, background: [u8; 3], out: &mut [u8]) {
    let row = width * 3;
    for (p, q) in src.as_chunks::<4>().0.iter().zip(out[..row].as_chunks_mut::<3>().0.iter_mut()) {
        let a = u32::from(p[3]);
        if a == 255 {
            q[0] = p[2];
            q[1] = p[1];
            q[2] = p[0];
        } else {
            let blend = |c: u8, bg: u8| {
                let v = u32::from(c) * a + u32::from(bg) * (255 - a) + 127;
                // exact division by 255 for every value this can reach (at most 255*255 + 127)
                ((v + 1 + (v >> 8)) >> 8) as u8
            };
            q[0] = blend(p[2], background[2]);
            q[1] = blend(p[1], background[1]);
            q[2] = blend(p[0], background[0]);
        }
    }
    out[row..].fill(0);
}

/// One bottom-up 32-bit BGRA row of `dibv5_into`, with straight alpha.
fn dibv5_row(src: &[u8], out: &mut [u8]) {
    for (p, q) in src.as_chunks::<4>().0.iter().zip(out.as_chunks_mut::<4>().0.iter_mut()) {
        q[0] = p[2];
        q[1] = p[1];
        q[2] = p[0];
        q[3] = p[3];
    }
}

/// `CF_DIB`: a `BITMAPINFOHEADER` and bottom-up 24-bit BGR rows, each padded to 4 bytes. Pixels
/// that are not opaque are blended over `background`, since programs reading this format ignore
/// alpha. Writes into `dst`, which must be [`dib_byte_len`] bytes long: callers that own
/// clipboard memory build the format in place, with no second copy.
pub fn dib_into(rgba: &[u8], width: u32, height: u32, background: [u8; 3], dst: &mut [u8]) {
    check(rgba, width, height);
    let (w, h) = (width as usize, height as usize);
    let row = w * 3;
    let stride = row.div_ceil(4) * 4;
    let expected = INFO_HEADER + stride * h;
    assert_eq!(dst.len(), expected, "DIB buffer does not match {width}x{height}");
    info_header(dst, width, height, stride * h);
    if w == 0 || h == 0 {
        return;
    }
    let body = &mut dst[INFO_HEADER..];
    let src_stride = w * 4;
    if (w as u64 * h as u64) >= PARALLEL_PIXELS && rayon::current_num_threads() > 1 {
        use rayon::prelude::*;
        body.par_chunks_exact_mut(stride).enumerate().for_each(|(dy, out_row)| {
            let y = h - 1 - dy;
            dib_row(&rgba[y * src_stride..(y + 1) * src_stride], w, background, out_row);
        });
    } else {
        for (dy, out_row) in body.chunks_exact_mut(stride).enumerate() {
            let y = h - 1 - dy;
            dib_row(&rgba[y * src_stride..(y + 1) * src_stride], w, background, out_row);
        }
    }
}

/// `CF_DIB`: a `BITMAPINFOHEADER` and bottom-up 24-bit BGR rows, each padded to 4 bytes. Pixels
/// that are not opaque are blended over `background`, since programs reading this format ignore
/// alpha.
pub fn dib(rgba: &[u8], width: u32, height: u32, background: [u8; 3]) -> Vec<u8> {
    check(rgba, width, height);
    let len = dib_byte_len(width, height).expect("the DIB would not fit in memory");
    let mut out = vec![0u8; len];
    dib_into(rgba, width, height, background, &mut out);
    out
}

/// Writes `CF_DIBV5` directly into `dst`, which must be [`dibv5_byte_len`] bytes long: a
/// `BITMAPV5HEADER` (sRGB, bit fields with an alpha mask) and bottom-up 32-bit BGRA rows with
/// straight (not premultiplied) alpha, for programs that keep transparency.
pub fn dibv5_into(rgba: &[u8], width: u32, height: u32, dst: &mut [u8]) {
    check(rgba, width, height);
    let (w, h) = (width as usize, height as usize);
    let row = w * 4;
    let image = row * h;
    let expected = V5_HEADER + image;
    assert_eq!(dst.len(), expected, "DIBV5 buffer does not match {width}x{height}");
    v5_header(dst, width, height, image);
    if w == 0 || h == 0 {
        return;
    }
    let body = &mut dst[V5_HEADER..];
    if (w as u64 * h as u64) >= PARALLEL_PIXELS && rayon::current_num_threads() > 1 {
        use rayon::prelude::*;
        body.par_chunks_exact_mut(row).enumerate().for_each(|(dy, out_row)| {
            let y = h - 1 - dy;
            dibv5_row(&rgba[y * row..(y + 1) * row], out_row);
        });
    } else {
        for (dy, out_row) in body.chunks_exact_mut(row).enumerate() {
            let y = h - 1 - dy;
            dibv5_row(&rgba[y * row..(y + 1) * row], out_row);
        }
    }
}

/// `CF_DIBV5`: a `BITMAPV5HEADER` (sRGB, bit fields with an alpha mask) and bottom-up 32-bit
/// BGRA rows with straight (not premultiplied) alpha, for programs that keep transparency.
pub fn dibv5(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    check(rgba, width, height);
    let len = dibv5_byte_len(width, height).expect("the DIBV5 would not fit in memory");
    let mut out = vec![0u8; len];
    dibv5_into(rgba, width, height, &mut out);
    out
}

/// `CF_HDROP`: a `DROPFILES` header, then each path as NUL-terminated UTF-16, then one more NUL.
pub fn file_drop(paths: &[&Path]) -> Vec<u8> {
    const HEADER: u32 = 20;
    let mut out = Vec::new();
    put_u32(&mut out, HEADER); // offset of the file list
    out.extend_from_slice(&[0; 8]); // drop point
    put_u32(&mut out, 0); // fNC
    put_u32(&mut out, 1); // fWide: UTF-16
    for p in paths {
        out.extend(p.as_os_str().to_string_lossy().encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
    }
    out.extend_from_slice(&[0, 0]);
    out
}

/// `CF_UNICODETEXT`: NUL-terminated UTF-16.
pub fn text(s: &str) -> Vec<u8> {
    s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// One path for the shell's file operations, which take a list: the path NUL-terminated, then
/// the NUL that ends the list. A single NUL would run on into whatever memory follows.
pub fn path_list(path: &Path) -> Vec<u16> {
    path.as_os_str().to_string_lossy().encode_utf16().chain([0, 0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    /// 3x2: red, green (half transparent), blue / white, black, transparent.
    fn sample() -> Vec<u8> {
        vec![255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255, 255, 255, 255, 255, 0, 0, 0, 255, 9, 9, 9, 0]
    }

    #[test]
    fn dib_is_bottom_up_bgr_with_padded_rows_and_alpha_blended() {
        let d = dib(&sample(), 3, 2, [255, 255, 255]);
        assert_eq!(u32_at(&d, 0), 40);
        assert_eq!((u32_at(&d, 4), u32_at(&d, 8)), (3, 2));
        assert_eq!(&d[12..16], &[1, 0, 24, 0], "1 plane, 24 bits");
        assert_eq!(u32_at(&d, 16), BI_RGB);
        // a row of 3 pixels is 9 bytes, padded to 12
        assert_eq!(u32_at(&d, 20), 24);
        assert_eq!(d.len(), 40 + 24);
        let px = &d[40..];
        // first stored row is the bottom one: white, black, transparent over white
        assert_eq!(&px[0..9], &[255, 255, 255, 0, 0, 0, 255, 255, 255]);
        assert_eq!(&px[9..12], &[0, 0, 0], "padding");
        // top row: red, half-transparent green over white, blue (stored as BGR)
        assert_eq!(&px[12..15], &[0, 0, 255]);
        assert_eq!(&px[15..18], &[127, 255, 127]);
        assert_eq!(&px[18..21], &[255, 0, 0]);
        // another background shows through the same way
        let dark = dib(&sample(), 3, 2, [0, 0, 0]);
        assert_eq!(&dark[40 + 6..40 + 9], &[0, 0, 0]);
    }

    #[test]
    fn dibv5_keeps_straight_alpha_in_an_srgb_header() {
        let d = dibv5(&sample(), 3, 2);
        assert_eq!(u32_at(&d, 0), 124);
        assert_eq!((u32_at(&d, 4), u32_at(&d, 8)), (3, 2));
        assert_eq!(&d[12..16], &[1, 0, 32, 0]);
        assert_eq!(u32_at(&d, 16), BI_BITFIELDS);
        assert_eq!(u32_at(&d, 20), 24);
        let masks: Vec<u32> = (0..4).map(|i| u32_at(&d, 40 + i * 4)).collect();
        assert_eq!(masks, [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0xff00_0000]);
        assert_eq!(u32_at(&d, 56), LCS_SRGB);
        assert_eq!(u32_at(&d, 108), LCS_GM_IMAGES);
        assert_eq!(d.len(), 124 + 24);
        let px = &d[124..];
        // bottom row first; the transparent pixel keeps its colour and alpha 0
        assert_eq!(&px[0..4], &[255, 255, 255, 255]);
        assert_eq!(&px[4..8], &[0, 0, 0, 255]);
        assert_eq!(&px[8..12], &[9, 9, 9, 0]);
        // top row: red stored as BGRA
        assert_eq!(&px[12..16], &[0, 0, 255, 255]);
        // top row: half-transparent green is not premultiplied
        assert_eq!(&px[12 + 4..12 + 8], &[0, 255, 0, 128]);
    }

    #[test]
    #[should_panic(expected = "does not match")]
    fn a_short_buffer_is_a_bug() {
        dib(&[0; 8], 3, 2, [0; 3]);
    }

    #[test]
    fn file_drop_lists_wide_paths_ending_in_two_nuls() {
        let d = file_drop(&[Path::new(r"C:\pics\한 장.jpg")]);
        assert_eq!(u32_at(&d, 0), 20);
        assert_eq!(u32_at(&d, 16), 1, "wide characters");
        let units: Vec<u16> = d[20..].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let expected: Vec<u16> = r"C:\pics\한 장.jpg".encode_utf16().chain([0, 0]).collect();
        assert_eq!(units, expected);
    }

    #[test]
    fn text_and_path_lists_are_terminated() {
        assert_eq!(text("a한"), [b'a', 0, 0x5c, 0xd5, 0, 0]);
        let list = path_list(Path::new(r"C:\a b\c.png"));
        assert_eq!(&list[list.len() - 2..], &[0, 0]);
        assert_eq!(String::from_utf16(&list[..list.len() - 2]).unwrap(), r"C:\a b\c.png");
    }

    fn ref_put_u32(out: &mut Vec<u8>, v: u32) {
        out.extend_from_slice(&v.to_le_bytes());
    }

    fn ref_put_u16(out: &mut Vec<u8>, v: u16) {
        out.extend_from_slice(&v.to_le_bytes());
    }

    /// The original per-pixel `dib`, kept as the byte-exact reference the fast row writer must
    /// match on every width (including every 4-byte row padding), alpha and background.
    fn ref_dib(rgba: &[u8], width: u32, height: u32, background: [u8; 3]) -> Vec<u8> {
        check(rgba, width, height);
        let row = width as usize * 3;
        let stride = row.div_ceil(4) * 4;
        let image = stride * height as usize;
        let mut out = Vec::with_capacity(INFO_HEADER + image);
        ref_put_u32(&mut out, INFO_HEADER as u32);
        ref_put_u32(&mut out, width);
        ref_put_u32(&mut out, height);
        ref_put_u16(&mut out, 1);
        ref_put_u16(&mut out, 24);
        ref_put_u32(&mut out, BI_RGB);
        ref_put_u32(&mut out, size_field(image));
        out.extend_from_slice(&[0; 16]);
        let blend = |c: u8, a: u32, bg: u8| ((u32::from(c) * a + u32::from(bg) * (255 - a) + 127) / 255) as u8;
        for y in (0..height as usize).rev() {
            let src = &rgba[y * width as usize * 4..(y + 1) * width as usize * 4];
            for p in src.as_chunks::<4>().0 {
                let a = u32::from(p[3]);
                out.extend_from_slice(&[
                    blend(p[2], a, background[2]),
                    blend(p[1], a, background[1]),
                    blend(p[0], a, background[0]),
                ]);
            }
            out.resize(out.len() + stride - row, 0);
        }
        out
    }

    /// The original per-pixel `dibv5`, as the byte-exact reference.
    fn ref_dibv5(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
        check(rgba, width, height);
        let image = width as usize * height as usize * 4;
        let mut out = Vec::with_capacity(V5_HEADER + image);
        ref_put_u32(&mut out, V5_HEADER as u32);
        ref_put_u32(&mut out, width);
        ref_put_u32(&mut out, height);
        ref_put_u16(&mut out, 1);
        ref_put_u16(&mut out, 32);
        ref_put_u32(&mut out, BI_BITFIELDS);
        ref_put_u32(&mut out, size_field(image));
        out.extend_from_slice(&[0; 16]);
        for mask in [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0xff00_0000] {
            ref_put_u32(&mut out, mask);
        }
        ref_put_u32(&mut out, LCS_SRGB);
        out.extend_from_slice(&[0; 36 + 12]);
        ref_put_u32(&mut out, LCS_GM_IMAGES);
        out.extend_from_slice(&[0; 12]);
        for y in (0..height as usize).rev() {
            let src = &rgba[y * width as usize * 4..(y + 1) * width as usize * 4];
            out.extend(src.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], p[3]]));
        }
        out
    }

    /// RGBA pixels with opaque, transparent, half-transparent and random alpha values.
    fn pattern(width: usize, height: usize) -> Vec<u8> {
        let mut out = vec![0u8; width * height * 4];
        let mut x = 0x9e37_79b9u32;
        for (i, p) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let a = match i % 5 {
                0 => 255,
                1 => 0,
                2 => 128,
                3 => (x >> 24) as u8,
                _ => 255,
            };
            *p = [x as u8, (x >> 8) as u8, (x >> 16) as u8, a];
        }
        out
    }

    #[test]
    fn fast_rows_match_the_original_bytes_for_every_row_padding_and_alpha() {
        let backgrounds = [[255, 255, 255], [0, 0, 0], [17, 99, 201]];
        for width in [1u32, 2, 3, 4, 5, 7, 8, 13, 16, 31] {
            for height in [1u32, 2, 3, 5] {
                let rgba = pattern(width as usize, height as usize);
                for bg in backgrounds {
                    let expected = ref_dib(&rgba, width, height, bg);
                    assert_eq!(dib(&rgba, width, height, bg), expected, "dib {width}x{height} bg {bg:?}");
                    let len = dib_byte_len(width, height).unwrap();
                    assert_eq!(len, expected.len());
                    // poisoned, so every byte (including row padding) must be written
                    let mut buf = vec![0xAAu8; len];
                    dib_into(&rgba, width, height, bg, &mut buf);
                    assert_eq!(buf, expected, "dib_into {width}x{height} bg {bg:?}");
                }
                let expected = ref_dibv5(&rgba, width, height);
                assert_eq!(dibv5(&rgba, width, height), expected, "dibv5 {width}x{height}");
                let len = dibv5_byte_len(width, height).unwrap();
                assert_eq!(len, expected.len());
                let mut buf = vec![0xAAu8; len];
                dibv5_into(&rgba, width, height, &mut buf);
                assert_eq!(buf, expected, "dibv5_into {width}x{height}");
            }
        }
    }

    #[test]
    fn one_pixel_and_zero_dimension_images_match_the_reference() {
        for pixel in [[255, 255, 255, 255], [1, 2, 3, 0], [10, 20, 30, 77]] {
            let rgba = pixel.to_vec();
            for bg in [[255; 3], [0; 3]] {
                assert_eq!(dib(&rgba, 1, 1, bg), ref_dib(&rgba, 1, 1, bg));
            }
            assert_eq!(dibv5(&rgba, 1, 1), ref_dibv5(&rgba, 1, 1));
        }
        for (w, h) in [(0, 0), (0, 3), (3, 0)] {
            assert_eq!(dib(&[], w, h, [255; 3]), ref_dib(&[], w, h, [255; 3]));
            assert_eq!(dibv5(&[], w, h), ref_dibv5(&[], w, h));
        }
    }

    #[test]
    fn large_images_match_the_reference_over_parallel_rows() {
        // over the parallel threshold (64K pixels), with an odd width so padding is exercised too
        for (w, h) in [(1024u32, 257u32), (521, 313), (256, 256)] {
            let rgba = pattern(w as usize, h as usize);
            assert_eq!(dib(&rgba, w, h, [255; 3]), ref_dib(&rgba, w, h, [255; 3]), "dib {w}x{h}");
            assert_eq!(dibv5(&rgba, w, h), ref_dibv5(&rgba, w, h), "dibv5 {w}x{h}");
            let mut buf = vec![0u8; dib_byte_len(w, h).unwrap()];
            dib_into(&rgba, w, h, [0, 0, 0], &mut buf);
            assert_eq!(buf, ref_dib(&rgba, w, h, [0, 0, 0]), "dib_into {w}x{h}");
            let mut buf = vec![0u8; dibv5_byte_len(w, h).unwrap()];
            dibv5_into(&rgba, w, h, &mut buf);
            assert_eq!(buf, ref_dibv5(&rgba, w, h), "dibv5_into {w}x{h}");
        }
    }

    #[test]
    fn byte_lengths_reject_sizes_that_cannot_fit() {
        assert_eq!(dib_byte_len(u32::MAX, u32::MAX), None);
        assert_eq!(dibv5_byte_len(u32::MAX, u32::MAX), None);
        assert_eq!(dib_byte_len(13, 7), Some(INFO_HEADER + 40 * 7));
        assert_eq!(dibv5_byte_len(13, 7), Some(V5_HEADER + 13 * 7 * 4));
    }

    #[test]
    #[should_panic(expected = "DIB buffer does not match")]
    fn dib_into_rejects_a_buffer_of_the_wrong_size() {
        dib_into(&pattern(2, 2), 2, 2, [255; 3], &mut [0u8; 99]);
    }

    #[test]
    #[should_panic(expected = "DIBV5 buffer does not match")]
    fn dibv5_into_rejects_a_buffer_of_the_wrong_size() {
        dibv5_into(&pattern(2, 2), 2, 2, &mut [0u8; 99]);
    }
}

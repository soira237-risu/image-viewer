//! The shapes the program-drawn controls are made of, with smooth edges: GDI's own `RoundRect`,
//! `Ellipse` and `Polyline` leave steps. The straight parts are plain fills; only the pixels an
//! edge passes through (the corners, the box around a tick) are worked out one by one from their
//! distance to it and sent as a small bitmap, so a box costs the same however large it is and
//! nothing has to be loaded for it (no GDI+, no Direct2D).
//!
//! GDI has no alpha, so every shape is told what lies `under` it. Colours are `0x00BBGGRR` like
//! `COLORREF`.

use std::cell::RefCell;

use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DC_BRUSH, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, FillRect, GetStockObject, HBRUSH, HDC, HGDIOBJ, IntersectClipRect, RestoreDC, SRCCOPY,
    SaveDC, SelectObject, SetDCBrushColor, SetDIBitsToDevice,
};

/// What a box is drawn with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ink {
    /// What the box lies on: its corners are blended into it.
    pub under: u32,
    pub fill: u32,
    pub line: u32,
    /// The outline's width in pixels, inside the box.
    pub width: i32,
}

thread_local! {
    /// The pixels being sent, kept so that drawing allocates nothing once it has grown.
    static PIXELS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

/// `over` covering `cover` (0 to 1) of a pixel of `under`.
fn blend(under: u32, over: u32, cover: f32) -> u32 {
    let channel = |shift: u32| {
        let (a, b) = ((under >> shift & 0xff) as f32, (over >> shift & 0xff) as f32);
        ((a + (b - a) * cover + 0.5) as u32) << shift
    };
    channel(0) | channel(8) | channel(16)
}

/// `0x00BBGGRR` as a bitmap's `0x00RRGGBB`.
fn pixel(c: u32) -> u32 {
    (c & 0xff) << 16 | c & 0xff00 | c >> 16 & 0xff
}

/// The colour of the pixel (`x`, `y`) from the top-left corner of a box of corner radius
/// `radius`: how far its centre lies outside the edge decides how much of it is outline, and how
/// far outside the outline's inner edge how much is fill.
fn corner_pixel(x: i32, y: i32, radius: f32, ink: Ink) -> u32 {
    let (qx, qy) = (radius - (x as f32 + 0.5), radius - (y as f32 + 0.5));
    let outside = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius;
    let cover = |d: f32| (0.5 - d).clamp(0.0, 1.0);
    let edge = blend(ink.under, ink.line, cover(outside));
    blend(edge, ink.fill, cover(outside + ink.width as f32))
}

/// Sends `pixels` (rows from the top, `w` wide) to (`x`, `y`).
fn send(hdc: HDC, x: i32, y: i32, w: i32, pixels: &[u32]) {
    let h = pixels.len() as i32 / w.max(1);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        SetDIBitsToDevice(
            hdc,
            x,
            y,
            w as u32,
            h as u32,
            0,
            0,
            0,
            h as u32,
            pixels.as_ptr().cast(),
            &info,
            DIB_RGB_COLORS,
        );
    }
}

/// Fills `r` with `c`.
pub fn fill(hdc: HDC, r: &RECT, c: u32) {
    if r.right <= r.left || r.bottom <= r.top {
        return;
    }
    unsafe {
        SetDCBrushColor(hdc, COLORREF(c));
        FillRect(hdc, r, HBRUSH(GetStockObject(DC_BRUSH).0));
    }
}

/// A box with rounded corners in `r`. A radius of half its size or more makes a pill or a disc.
pub fn rounded(hdc: HDC, r: &RECT, radius: i32, ink: Ink) {
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w <= 0 || h <= 0 {
        return;
    }
    let radius = (radius.max(0) as f32).min(w.min(h) as f32 / 2.0);
    // the square at each corner that the bend (or the outline) reaches
    let t = (radius.ceil() as i32).max(ink.width).min(w / 2).min(h / 2);
    // a sliver is all outline
    let line = ink.width.min(w).min(h);
    fill(hdc, &RECT { left: r.left + line, top: r.top + t, right: r.right - line, bottom: r.bottom - t }, ink.fill);
    let across = RECT { left: r.left + t, right: r.right - t, ..*r };
    fill(hdc, &RECT { top: r.top + line, bottom: r.top + t, ..across }, ink.fill);
    fill(hdc, &RECT { top: r.bottom - t, bottom: r.bottom - line, ..across }, ink.fill);
    if line > 0 {
        fill(hdc, &RECT { bottom: r.top + line, ..across }, ink.line);
        fill(hdc, &RECT { top: r.bottom - line, ..across }, ink.line);
        let down = RECT { top: r.top + t, bottom: r.bottom - t, ..*r };
        fill(hdc, &RECT { right: r.left + line, ..down }, ink.line);
        fill(hdc, &RECT { left: r.right - line, ..down }, ink.line);
    }
    if t == 0 {
        return;
    }
    PIXELS.with(|p| {
        let mut p = p.borrow_mut();
        // the four corners are the one, mirrored
        for (right, bottom) in [(false, false), (true, false), (false, true), (true, true)] {
            p.clear();
            for y in 0..t {
                for x in 0..t {
                    let (x, y) = (if right { t - 1 - x } else { x }, if bottom { t - 1 - y } else { y });
                    p.push(pixel(corner_pixel(x, y, radius, ink)));
                }
            }
            let (x, y) = (if right { r.right - t } else { r.left }, if bottom { r.bottom - t } else { r.top });
            send(hdc, x, y, t, &p);
        }
    });
}

/// A line through `points` (pixels from the top-left corner of `r`), `width` thick with round
/// ends and joints. All of `r` is drawn: what the line leaves is `under`.
pub fn stroke(hdc: HDC, r: &RECT, under: u32, ink: u32, width: f32, points: &[(f32, f32)]) {
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w <= 0 || h <= 0 {
        return;
    }
    PIXELS.with(|p| {
        let mut p = p.borrow_mut();
        p.clear();
        for y in 0..h {
            for x in 0..w {
                let at = (x as f32 + 0.5, y as f32 + 0.5);
                let away = points.windows(2).map(|s| distance(at, s[0], s[1])).fold(f32::MAX, f32::min);
                p.push(pixel(blend(under, ink, (width / 2.0 - away + 0.5).clamp(0.0, 1.0))));
            }
        }
        send(hdc, r.left, r.top, w, &p);
    });
}

/// How far `p` is from the line between `a` and `b`.
fn distance(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (abx, aby) = (b.0 - a.0, b.1 - a.1);
    let (apx, apy) = (p.0 - a.0, p.1 - a.1);
    let length = abx * abx + aby * aby;
    let t = if length > 0.0 { ((apx * abx + apy * aby) / length).clamp(0.0, 1.0) } else { 0.0 };
    (apx - abx * t).hypot(apy - aby * t)
}

/// Runs `f`, whose drawing reaches only the columns `left..right` of `r`.
pub fn between(hdc: HDC, r: &RECT, left: i32, right: i32, f: impl FnOnce()) {
    if right <= left {
        return;
    }
    unsafe {
        let saved = SaveDC(hdc);
        IntersectClipRect(hdc, left, r.top, right, r.bottom);
        f();
        let _ = RestoreDC(hdc, saved);
    }
}

/// Runs `f` on a bitmap of `client`'s size (which starts at 0, 0) and puts it on `hdc` in one
/// go, so what is drawn over something else never shows half done.
pub fn buffered(hdc: HDC, client: &RECT, f: impl FnOnce(HDC)) {
    let (w, h) = (client.right, client.bottom);
    if w <= 0 || h <= 0 {
        return;
    }
    unsafe {
        let memory = CreateCompatibleDC(Some(hdc));
        let bitmap = CreateCompatibleBitmap(hdc, w, h);
        if memory.is_invalid() || bitmap.is_invalid() {
            // no memory for the bitmap: drawn in place
            f(hdc);
        } else {
            let old = SelectObject(memory, HGDIOBJ(bitmap.0));
            f(memory);
            let _ = BitBlt(hdc, 0, 0, w, h, Some(memory), 0, 0, SRCCOPY);
            SelectObject(memory, old);
        }
        if !bitmap.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
        }
        if !memory.is_invalid() {
            let _ = DeleteDC(memory);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::{CreateDIBSection, GdiFlush};

    const UNDER: u32 = 0x00_20_10_00;
    const FILL: u32 = 0x00_00_80_ff;
    const LINE: u32 = 0x00_ff_ff_ff;

    /// What `draw` leaves on a `w` x `h` bitmap of `UNDER`, as `0x00BBGGRR`, rows from the top.
    fn drawn(w: i32, h: i32, draw: impl FnOnce(HDC)) -> Vec<u32> {
        unsafe {
            let dc = CreateCompatibleDC(None);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let old = SelectObject(dc, HGDIOBJ(bitmap.0));
            fill(dc, &RECT { left: 0, top: 0, right: w, bottom: h }, UNDER);
            draw(dc);
            let _ = GdiFlush();
            let out =
                std::slice::from_raw_parts(bits.cast::<u32>(), (w * h) as usize).iter().map(|c| pixel(*c)).collect();
            SelectObject(dc, old);
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
            let _ = DeleteDC(dc);
            out
        }
    }

    /// Every pixel of a box is the one its distance to the edge asks for, wherever the box was
    /// split into fills and corner bitmaps: at any size, down to discs and one-pixel slivers.
    #[test]
    fn a_box_is_the_same_as_working_out_every_pixel() {
        for (w, h) in [(40, 26), (41, 27), (14, 14), (15, 15), (60, 6), (5, 30), (2, 2), (1, 9), (3, 1)] {
            for (radius, width) in [(6, 1), (6, 2), (100, 0), (100, 2), (0, 1), (3, 0)] {
                let ink = Ink { under: UNDER, fill: FILL, line: LINE, width };
                let at = |x: i32, y: i32| RECT { left: x, top: y, right: x + w, bottom: y + h };
                let got = drawn(w + 6, h + 4, |dc| rounded(dc, &at(4, 1), radius, ink));
                let bend = (radius as f32).min(w.min(h) as f32 / 2.0);
                for y in 0..h + 4 {
                    for x in 0..w + 6 {
                        let (bx, by) = (x - 4, y - 1);
                        let inside = (0..w).contains(&bx) && (0..h).contains(&by);
                        let want = if inside {
                            corner_pixel(bx.min(w - 1 - bx), by.min(h - 1 - by), bend, ink)
                        } else {
                            UNDER
                        };
                        let got = got[(y * (w + 6) + x) as usize];
                        // the middle row of an odd disc is a straight edge here, a hair off there
                        let near = (0..3).all(|c| (got >> (8 * c) & 0xff).abs_diff(want >> (8 * c) & 0xff) <= 2);
                        let odd = bend * 2.0 >= w.min(h) as f32 && (w % 2 == 1 || h % 2 == 1);
                        assert!(near || odd && inside, "{w}x{h} r{radius} w{width} at {bx},{by}: {got:06x} {want:06x}");
                    }
                }
            }
        }
    }

    #[test]
    fn corners_are_smooth_and_edges_are_solid() {
        let ink = Ink { under: UNDER, fill: FILL, line: LINE, width: 1 };
        let got = drawn(40, 26, |dc| rounded(dc, &RECT { left: 0, top: 0, right: 40, bottom: 26 }, 6, ink));
        let at = |x: usize, y: usize| got[y * 40 + x];
        assert_eq!(at(0, 0), UNDER, "outside the bend");
        assert_eq!((at(20, 0), at(0, 13), at(39, 13), at(20, 25)), (LINE, LINE, LINE, LINE));
        assert_eq!((at(20, 1), at(20, 13)), (FILL, FILL));
        let shades = (0..6).flat_map(|y| (0..6).map(move |x| (x, y))).map(|(x, y)| at(x, y));
        assert!(shades.filter(|c| ![UNDER, FILL, LINE].contains(c)).count() >= 6, "steps between the colours");
        // the four corners mirror each other
        for y in 0..6 {
            for x in 0..6 {
                assert_eq!((at(x, y), at(x, y), at(x, y)), (at(39 - x, y), at(x, 25 - y), at(39 - x, 25 - y)));
            }
        }
    }

    #[test]
    fn a_stroke_is_as_thick_as_asked_with_round_ends() {
        let r = RECT { left: 2, top: 3, right: 22, bottom: 15 };
        let got = drawn(24, 18, |dc| stroke(dc, &r, FILL, LINE, 2.0, &[(4.0, 6.0), (16.0, 6.0)]));
        let at = |x: i32, y: i32| got[((y + 3) * 24 + x + 2) as usize];
        // two pixels thick around y = 6, nothing one further
        assert_eq!((at(10, 5), at(10, 6), at(10, 4), at(10, 7)), (LINE, LINE, FILL, FILL));
        assert_eq!((at(0, 0), at(19, 11)), (FILL, FILL), "the rest of the box is what lies under");
        assert_eq!((got[0], got[23]), (UNDER, UNDER), "and nothing outside it is touched");
    }

    #[test]
    fn drawing_between_columns_keeps_to_them() {
        let r = RECT { left: 0, top: 0, right: 30, bottom: 4 };
        let got = drawn(30, 4, |dc| between(dc, &r, 10, 20, || fill(dc, &r, FILL)));
        assert_eq!((got[9], got[10], got[19], got[20]), (UNDER, FILL, FILL, UNDER));
        // and the whole width is back afterwards
        let got = drawn(30, 4, |dc| {
            between(dc, &r, 10, 20, || ());
            fill(dc, &r, LINE);
        });
        assert!(got.iter().all(|c| *c == LINE));
    }
}

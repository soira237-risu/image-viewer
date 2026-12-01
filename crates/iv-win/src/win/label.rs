//! Text drawn over the image (the frame number of an animation): GDI rasterises it in the
//! system's message font at the window's DPI into a coverage mask that the renderer blends into
//! the frame ([`crate::raster::draw_label`]). A counter changes on every frame of a playing
//! animation, so [`LabelCache`] rasterises each digit and each run of other text once and joins
//! the pieces. Text that changes only now and then (the floating toolbar's status) is drawn
//! whole and supersampled by [`rasterise_smooth`], for finer grey levels and its own kerning.

use std::collections::HashMap;

use std::ffi::c_void;

use windows::Win32::Foundation::{COLORREF, SIZE};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, CreateFontIndirectW,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetTextExtentPoint32W, HGDIOBJ, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT, TextOutW,
};
use windows::Win32::UI::HiDpi::SystemParametersInfoForDpi;
use windows::Win32::UI::WindowsAndMessaging::{NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS};

use crate::raster::{Label, Piece};

/// Pieces kept per [`LabelCache`] before it starts over (digits and a few words of a counter in
/// one or two languages need far fewer).
const MAX_PIECES: usize = 64;

/// Rasterised pieces of text at one DPI: text that keeps changing in a few characters costs GDI
/// work only for the pieces not seen before.
#[derive(Default)]
pub struct LabelCache {
    dpi: u32,
    pieces: HashMap<String, Piece>,
}

impl LabelCache {
    /// `text` rasterised at `dpi` like [`rasterise`], from cached pieces. `None` when GDI cannot
    /// rasterise a piece or `text` is empty.
    pub fn label(&mut self, text: &str, dpi: u32) -> Option<Label> {
        if dpi != self.dpi || self.pieces.len() > MAX_PIECES {
            self.pieces.clear();
            self.dpi = dpi;
        }
        let parts = pieces(text);
        if parts.is_empty() {
            return None;
        }
        for &p in &parts {
            if !self.pieces.contains_key(p) {
                self.pieces.insert(p.to_owned(), rasterise_piece(p, dpi)?);
            }
        }
        let pieces: Vec<&Piece> = parts.iter().map(|&p| &self.pieces[p]).collect();
        Some(Label::joined(&pieces))
    }
}

/// `text` cut into the pieces [`LabelCache`] rasterises: every ASCII digit on its own, and each
/// run of other characters whole.
fn pieces(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if c.is_ascii_digit() {
            if start < i {
                out.push(&text[start..i]);
            }
            out.push(&text[i..i + 1]);
            start = i + 1;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// `text` in white on black, as how much each pixel is covered. Grey anti-aliasing, not
/// ClearType: the mask is one value per pixel, and the colour fringes would show on the plate.
/// `None` when GDI cannot do it (the label is then left out).
pub fn rasterise(text: &str, dpi: u32) -> Option<Label> {
    render(text, dpi, |_| 0).map(|p| p.ink)
}

/// `text` rasterised whole at twice the size (`dpi * 2`) and box-filtered 2×2 down to `dpi`:
/// every output pixel is the mean of four anti-aliased samples, so edges get far more than
/// GDI's few grey levels at 1×, and one `TextOutW` for the whole string keeps the font's own
/// spacing (no joins between pieces). A pixel of room is left on each side for overhanging
/// glyphs. `None` when GDI cannot rasterise it or `text` is empty.
pub fn rasterise_smooth(text: &str, dpi: u32) -> Option<Label> {
    let big = render(text, dpi.max(1) * 2, |_| 2)?.ink;
    Some(downsample_2x(&big))
}

/// `big` reduced to half its size, each pixel the rounded mean of the 2×2 block it covers
/// (an odd last row or column counts the missing samples as uncovered).
fn downsample_2x(big: &Label) -> Label {
    let (bw, bh) = (big.width as usize, big.height as usize);
    let (w, h) = (bw.div_ceil(2), bh.div_ceil(2));
    let at = |x: usize, y: usize| if x < bw && y < bh { u32::from(big.coverage[y * bw + x]) } else { 0 };
    let mut coverage = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let sum = at(2 * x, 2 * y) + at(2 * x + 1, 2 * y) + at(2 * x, 2 * y + 1) + at(2 * x + 1, 2 * y + 1);
            coverage.push(((sum + 2) / 4) as u8);
        }
    }
    Label { width: w as u32, height: h as u32, coverage }
}

/// `text` as a [`Piece`] of a line: drawn with room on both sides for glyphs that reach past
/// their cells (half the line's height each side, more than any font's overhang).
fn rasterise_piece(text: &str, dpi: u32) -> Option<Piece> {
    render(text, dpi, |height| height / 2)
}

/// `text` drawn `pad(height)` pixels in from the left of a bitmap that much wider on each side
/// than its advance width.
fn render(text: &str, dpi: u32, pad: impl Fn(u32) -> u32) -> Option<Piece> {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if utf16.is_empty() {
        return None;
    }
    unsafe {
        let mut m = NONCLIENTMETRICSW { cbSize: size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            m.cbSize,
            Some((&mut m as *mut NONCLIENTMETRICSW).cast()),
            0,
            dpi,
        )
        .ok()?;
        let mut lf = m.lfMessageFont;
        lf.lfQuality = ANTIALIASED_QUALITY;
        let font = CreateFontIndirectW(&lf);
        if font.is_invalid() {
            return None;
        }
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            let _ = DeleteObject(font.into());
            return None;
        }
        let old_font = SelectObject(dc, font.into());
        let mut size = SIZE::default();
        let piece = if GetTextExtentPoint32W(dc, &utf16, &mut size).as_bool() && size.cx > 0 && size.cy > 0 {
            let pad = pad(size.cy as u32);
            draw(dc, &utf16, size, pad).map(|ink| Piece { ink, pad, advance: size.cx as u32 })
        } else {
            None
        };
        SelectObject(dc, old_font);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(font.into());
        piece
    }
}

/// Draws `text` (of extent `size`) `pad` pixels in on a black bitmap `2 * pad` pixels wider,
/// selected into `dc`, and reads the coverage back from its green channel.
unsafe fn draw(dc: windows::Win32::Graphics::Gdi::HDC, text: &[u16], size: SIZE, pad: u32) -> Option<Label> {
    let (w, h) = (size.cx as u32 + 2 * pad, size.cy as u32);
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -size.cy, // top-down rows
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    unsafe {
        // a new DIB section is all zeros: black
        let bitmap = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            let _ = DeleteObject(bitmap.into());
            return None;
        }
        let old = SelectObject(dc, bitmap.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00ff_ffff));
        let drawn = TextOutW(dc, pad as i32, 0, text).as_bool();
        let _ = GdiFlush();
        let pixels = std::slice::from_raw_parts(bits as *const u32, w as usize * h as usize);
        let coverage = pixels.iter().map(|p| (p >> 8) as u8).collect();
        SelectObject(dc, old);
        let _ = DeleteObject(HGDIOBJ::from(bitmap));
        drawn.then_some(Label { width: w, height: h, coverage })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_rasterised_with_some_ink_and_scales_with_the_dpi() {
        let small = rasterise("Frame 12 / 48", 96).expect("label at 96 DPI");
        assert_eq!(small.coverage.len(), (small.width * small.height) as usize);
        assert!(small.coverage.contains(&255), "some pixels are fully covered");
        assert!(small.coverage.iter().filter(|&&c| c == 0).count() > small.coverage.len() / 3, "and many are not");
        let large = rasterise("Frame 12 / 48", 192).expect("label at 192 DPI");
        assert!(large.height > small.height * 3 / 2 && large.width > small.width * 3 / 2);
        assert!(rasterise("", 96).is_none());
    }

    #[test]
    fn smooth_text_is_supersampled_whole_with_many_grey_levels() {
        for dpi in [96, 144] {
            let text = "12 / 48  ·  4032×3024  ·  37%";
            let smooth = rasterise_smooth(text, dpi).expect("smooth label");
            let plain = rasterise(text, dpi).expect("plain label");
            assert_eq!(smooth.coverage.len(), (smooth.width * smooth.height) as usize);
            // about the size of the line drawn at 1×: the same font, at twice the size and halved
            assert!(smooth.height.abs_diff(plain.height) <= 2, "{} vs {}", smooth.height, plain.height);
            assert!(smooth.width.abs_diff(plain.width) <= plain.width / 10 + 4, "{} vs {}", smooth.width, plain.width);
            // ink, blank space, and edges in many shades between
            assert!(smooth.coverage.iter().any(|&c| c >= 250), "solid strokes at {dpi} DPI");
            assert!(smooth.coverage.iter().filter(|&&c| c == 0).count() > smooth.coverage.len() / 3);
            let levels = |l: &Label| {
                let mut seen = [false; 256];
                l.coverage.iter().filter(|&&c| c > 0 && c < 255).for_each(|&c| seen[c as usize] = true);
                seen.iter().filter(|&&s| s).count()
            };
            assert!(levels(&smooth) >= 40, "{} partial levels at {dpi} DPI", levels(&smooth));
            assert!(levels(&smooth) > levels(&plain), "{} vs {}", levels(&smooth), levels(&plain));
        }
        assert!(rasterise_smooth("", 96).is_none());
    }

    #[test]
    fn downsampling_averages_each_two_by_two_block() {
        let big = Label { width: 3, height: 3, coverage: vec![255, 0, 255, 255, 0, 0, 100, 100, 0] };
        let small = downsample_2x(&big);
        assert_eq!((small.width, small.height), (2, 2));
        assert_eq!(small.coverage, [128, 64, 50, 0]);
    }

    #[test]
    fn a_counter_is_cut_into_digits_and_the_words_between_them() {
        assert_eq!(pieces("Frame 12 / 48"), ["Frame ", "1", "2", " / ", "4", "8"]);
        assert_eq!(pieces("7"), ["7"]);
        assert_eq!(pieces("프레임 3 / 9 · 일시정지"), ["프레임 ", "3", " / ", "9", " · 일시정지"]);
        assert!(pieces("").is_empty());
    }

    #[test]
    fn a_label_from_cached_pieces_matches_the_line_rasterised_at_once() {
        let mut cache = LabelCache::default();
        for (text, dpi) in [
            ("Frame 12 / 48", 96),
            ("Frame 13 / 48", 96),
            ("Frame 130 / 480 · paused", 144),
            ("프레임 7 / 120 · 일시정지", 120),
        ] {
            let (joined, whole) = (cache.label(text, dpi).unwrap(), rasterise(text, dpi).unwrap());
            assert_eq!((joined.width, joined.height), (whole.width, whole.height), "{text} at {dpi} DPI");
            // ink reaching into a neighbour's cell is blended as GDI blends overlapping glyphs, up
            // to its rounding
            let off = joined.coverage.iter().zip(&whole.coverage).enumerate().max_by_key(|(_, (a, b))| a.abs_diff(**b));
            if let Some((i, (a, b))) = off {
                let (x, y) = (i as u32 % whole.width, i as u32 / whole.width);
                assert!(a.abs_diff(*b) <= 2, "{text} at {dpi} DPI: ({x}, {y}) is {a}, drawn at once {b}");
            }
        }
        // the next frames of a counter reuse what was rasterised: no new pieces
        let mut cache = LabelCache::default();
        cache.label("Frame 1 / 30", 96).unwrap();
        cache.label("Frame 3 / 10", 96).unwrap();
        let seen = cache.pieces.len();
        cache.label("Frame 13 / 31", 96).unwrap();
        cache.label("Frame 31 / 13", 96).unwrap();
        assert_eq!(cache.pieces.len(), seen);
        assert!(cache.label("", 96).is_none());
    }
}

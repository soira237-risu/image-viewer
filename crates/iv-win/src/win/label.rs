//! Text drawn over the image (the frame number of an animation): GDI rasterises the line once,
//! in the system's message font at the window's DPI, into a coverage mask that the renderer
//! blends into the frame ([`crate::raster::draw_label`]).

use std::ffi::c_void;

use windows::Win32::Foundation::{COLORREF, SIZE};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, CreateFontIndirectW,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetTextExtentPoint32W, HGDIOBJ, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT, TextOutW,
};
use windows::Win32::UI::HiDpi::SystemParametersInfoForDpi;
use windows::Win32::UI::WindowsAndMessaging::{NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS};

use crate::raster::Label;

/// `text` in white on black, as how much each pixel is covered. Grey anti-aliasing, not
/// ClearType: the mask is one value per pixel, and the colour fringes would show on the plate.
/// `None` when GDI cannot do it (the label is then left out).
pub fn rasterise(text: &str, dpi: u32) -> Option<Label> {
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
        let label = if GetTextExtentPoint32W(dc, &utf16, &mut size).as_bool() && size.cx > 0 && size.cy > 0 {
            draw(dc, &utf16, size)
        } else {
            None
        };
        SelectObject(dc, old_font);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(font.into());
        label
    }
}

/// Draws `text` (of extent `size`) on a black bitmap selected into `dc` and reads the coverage
/// back from its green channel.
unsafe fn draw(dc: windows::Win32::Graphics::Gdi::HDC, text: &[u16], size: SIZE) -> Option<Label> {
    let (w, h) = (size.cx as u32, size.cy as u32);
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size.cx,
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
        let drawn = TextOutW(dc, 0, 0, text).as_bool();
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
}

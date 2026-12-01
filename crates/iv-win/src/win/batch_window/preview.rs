//! The preview pane: the chosen file (as it is, or as the conversion would make it) scaled to
//! fit, or a line saying why there is none, with two lines under it describing it. The app makes
//! the picture on a thread of its own: the pane asks for it ([`request_preview`]) and is told the
//! answer ([`set_preview`]).

use std::cell::RefCell;

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BeginPaint, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateSolidBrush, DIB_RGB_COLORS,
    DT_CALCRECT, DT_CENTER, DT_NOPREFIX, DT_WORDBREAK, DeleteObject, DrawTextW, EndPaint, FillRect, FrameRect,
    GetSysColor, GetSysColorBrush, HALFTONE, HGDIOBJ, InvalidateRect, PAINTSTRUCT, SRCCOPY, SelectObject, SetBkMode,
    SetBrushOrgEx, SetStretchBltMode, SetTextColor, StretchDIBits, TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetClientRect, IDC_ARROW, LoadCursorW, RegisterClassW, WM_ERASEBKGND, WM_PAINT, WM_SETFONT,
    WNDCLASSW,
};
use windows::core::{PCWSTR, w};

use iv_pipeline::batch::Preview;

use super::form::read_form;
use super::list::selected_row;
use super::{ROWS, strings, themed, with_window};
use crate::batch;
use crate::i18n::fill;
use crate::win::{UiEvent, controls, post_ui, theme};

/// The pane's window class.
pub(super) const CLASS: PCWSTR = w!("iv-batch-preview");

/// What the preview pane shows: a picture, or a line saying why there is none.
#[derive(Default)]
pub(super) struct Pane {
    /// Top-down BGRA rows, already on the pane's background colour.
    pub(super) pixels: Vec<u8>,
    pub(super) size: (i32, i32),
    pub(super) message: String,
    /// The font the pane's text is drawn in (set like any control's, by `WM_SETFONT`).
    font: isize,
}

thread_local! {
    pub(super) static PANE: RefCell<Pane> = RefCell::new(Pane::default());
}

/// Registers the pane's window class (once; registering again does nothing).
pub(super) fn register_class(instance: HINSTANCE) {
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(pane_proc),
            hInstance: instance,
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            ..Default::default()
        };
        RegisterClassW(&class);
    }
}

/// The pane's background, frame and text colours (`0x00BBGGRR`): the palette's in use, or the
/// system's. The text is the full-strength one in both, so a message saying why there is no
/// preview reads as well as the lines under the pane.
fn colours() -> (u32, u32, u32) {
    if themed() {
        let p = theme::palette();
        (p.surface, p.border, p.text)
    } else {
        let text = unsafe { GetSysColor(COLOR_WINDOWTEXT) };
        (unsafe { GetSysColor(COLOR_WINDOW) }, text, text)
    }
}

/// The preview pane's size in pixels.
pub(super) fn pane_size(pane: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    unsafe {
        let _ = GetClientRect(pane, &mut r);
    }
    (r.right.max(1), r.bottom.max(1))
}

/// A picture of `size` scaled to fit `room` without enlarging it: its size on screen.
pub(super) fn fitted(size: (i32, i32), room: (i32, i32)) -> (i32, i32) {
    let scale = (f64::from(room.0) / f64::from(size.0)).min(f64::from(room.1) / f64::from(size.1)).min(1.0);
    (((f64::from(size.0) * scale) as i32).max(1), ((f64::from(size.1) * scale) as i32).max(1))
}

/// Paints the preview pane: its picture scaled to fit and centred, or its message, in a frame.
fn paint_pane(hwnd: HWND) {
    let (back, line, text) = colours();
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        let brush = CreateSolidBrush(COLORREF(back));
        FillRect(hdc, &client, brush);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        PANE.with(|p| {
            let p = p.borrow();
            let (w, h) = p.size;
            if w > 0 && h > 0 && p.pixels.len() == (w as usize) * (h as usize) * 4 {
                // inside the frame
                let (dw, dh) = fitted((w, h), ((client.right - 2).max(1), (client.bottom - 2).max(1)));
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: w,
                        biHeight: -h, // top-down rows
                        biPlanes: 1,
                        biBitCount: 32,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                SetStretchBltMode(hdc, HALFTONE);
                let _ = SetBrushOrgEx(hdc, 0, 0, None);
                StretchDIBits(
                    hdc,
                    (client.right - dw) / 2,
                    (client.bottom - dh) / 2,
                    dw,
                    dh,
                    0,
                    0,
                    w,
                    h,
                    Some(p.pixels.as_ptr().cast()),
                    &bmi,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
            } else if !p.message.is_empty() {
                let old = (p.font != 0).then(|| SelectObject(hdc, HGDIOBJ(p.font as *mut _)));
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, COLORREF(text));
                let mut chars: Vec<u16> = p.message.encode_utf16().collect();
                let margin = client.right / 12;
                let mut r = RECT { left: margin, top: 0, right: client.right - margin, bottom: client.bottom };
                let flags = DT_CENTER | DT_WORDBREAK | DT_NOPREFIX;
                let mut measured = r;
                let height = DrawTextW(hdc, &mut chars, &mut measured, flags | DT_CALCRECT);
                r.top = ((client.bottom - height) / 2).max(0);
                DrawTextW(hdc, &mut chars, &mut r, flags);
                if let Some(old) = old {
                    SelectObject(hdc, old);
                }
            }
        });
        let frame = CreateSolidBrush(COLORREF(line));
        FrameRect(hdc, &client, frame);
        let _ = DeleteObject(HGDIOBJ(frame.0));
        let _ = EndPaint(hwnd, &ps);
    }
}

extern "system" fn pane_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        // every pixel is painted
        WM_ERASEBKGND => LRESULT(1),
        WM_SETFONT => {
            PANE.with(|p| p.borrow_mut().font = wp.0 as isize);
            LRESULT(0)
        }
        WM_PAINT => {
            paint_pane(hwnd);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Empties the pane's picture, which then says `message` (the pane is not repainted).
pub(super) fn reset(message: &str) {
    PANE.with(|p| {
        let mut p = p.borrow_mut();
        p.pixels.clear();
        p.size = (0, 0);
        p.message = message.to_string();
    });
}

/// Empties the preview pane, which then says `message`, and the lines under it.
fn clear_preview(message: &str) {
    reset(message);
    with_window(|w| {
        for h in w.info {
            controls::set_text(h, "");
        }
        unsafe {
            let _ = InvalidateRect(Some(w.preview), None, false);
        }
    });
}

/// Asks the app for the preview of the chosen row: as it is, or with the box ticked as the form
/// would convert it. The picture on screen stays until the new one arrives. With no row chosen
/// the pane says so.
pub(super) fn request_preview() {
    let asked = with_window(|w| {
        let path = selected_row(w.list).and_then(|i| ROWS.with(|r| r.borrow().get(i).map(|r| r.path.clone())));
        let (pw, ph) = pane_size(w.preview);
        let converted = path.is_some() && controls::checked(w.show_result);
        (path, converted, pw.max(ph) as u32, w.info[0])
    });
    let Some((path, converted, side, info)) = asked else { return };
    let s = strings();
    match &path {
        Some(_) => controls::set_text(info, s.batch_preview_loading),
        None => clear_preview(s.batch_preview_none),
    }
    let form = if converted { read_form().map(Box::new) } else { None };
    post_ui(UiEvent::BatchPreview { path, form, side });
}

/// The preview the app made for the chosen row, or why it could not.
pub fn set_preview(result: Result<&Preview, &str>) {
    let s = strings();
    let preview = match result {
        Ok(p) => p,
        Err(e) => return clear_preview(&fill(s.batch_preview_failed, &[("error", e)])),
    };
    // transparent parts show the pane's own colour
    let (back, ..) = colours();
    let back = [back >> 16 & 0xff, back >> 8 & 0xff, back & 0xff]; // blue, green, red
    let rgba = preview.image.to_rgba8();
    let pixels: Vec<u8> = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| {
            let a = u32::from(p[3]);
            let over = |c: u8, b: u32| ((u32::from(c) * a + b * (255 - a) + 127) / 255) as u8;
            [over(p[2], back[0]), over(p[1], back[1]), over(p[0], back[2]), 255]
        })
        .collect();
    PANE.with(|p| {
        let mut p = p.borrow_mut();
        p.pixels = pixels;
        p.size = (preview.image.width() as i32, preview.image.height() as i32);
        p.message.clear();
    });
    let (first, second) = batch::preview_lines(preview, s);
    with_window(|w| {
        controls::set_text(w.info[0], &first);
        controls::set_text(w.info[1], &second);
        unsafe {
            let _ = InvalidateRect(Some(w.preview), None, false);
        }
    });
}

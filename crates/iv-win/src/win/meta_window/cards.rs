//! NAIS3-inspired left column of the image info window: a rounded thumbnail preview of the current
//! image above a 2-column grid of rounded stat cards (Seed, Steps, CFG, Sampler, Schedule,
//! Resolution, Quality, UC Preset, Model …). Clicking any stat card copies its value.

use std::cell::RefCell;

use iv_core::{ImageBuf, PixelFormat};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, COLOR_BTNFACE, COLOR_WINDOW, COLOR_WINDOWTEXT,
    CreateCompatibleBitmap, CreateCompatibleDC, CreateFontIndirectW, CreatePen, CreateRoundRectRgn, CreateSolidBrush,
    DIB_RGB_COLORS, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DeleteDC, DeleteObject, DrawTextW, EndPaint,
    FillRect, GetSysColor, HALFTONE, HFONT, HGDIOBJ, InvalidateRect, PAINTSTRUCT, PS_SOLID, RoundRect, SRCCOPY,
    SelectClipRgn, SelectObject, SetBkMode, SetBrushOrgEx, SetStretchBltMode, SetTextColor, StretchDIBits, TRANSPARENT,
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::SystemParametersInfoForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetClientRect, IDC_ARROW, IDC_HAND, LoadCursorW, NONCLIENTMETRICSW, RegisterClassW,
    SPI_GETNONCLIENTMETRICS, SetCursor, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT,
    WM_SETCURSOR, WNDCLASSW,
};
use windows::core::{PCWSTR, w};

use crate::meta::StatCard;
use crate::win::controls::scale;
use crate::win::{point_from_lparam, theme, wide};

pub(super) const CLASS: PCWSTR = w!("iv-meta-cards");

/// Maximum thumbnail dimensions stored for the preview card (at 200% DPI this stays crisp).
const MAX_THUMB_W: u32 = 520;
const MAX_THUMB_H: u32 = 380;

/// Downscaled top-down BGRA thumbnail kept for the preview card.
struct Thumb {
    width: i32,
    height: i32,
    bgra: Vec<u8>,
}

/// One laid-out card rectangle in scrolled content coordinates.
#[derive(Clone, Copy)]
struct CardRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl CardRect {
    fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

struct State {
    hwnd: HWND,
    dpi: u32,
    themed: bool,
    thumb: Option<Thumb>,
    cards: Vec<StatCard>,
    rects: Vec<CardRect>,
    content_h: i32,
    scroll: i32,
    hovered: Option<usize>,
    tracked: bool,
    label_font: HFONT,
    value_font: HFONT,
    on_copy: Option<fn(&str, &str)>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            hwnd: HWND::default(),
            dpi: 96,
            themed: false,
            thumb: None,
            cards: Vec::new(),
            rects: Vec::new(),
            content_h: 0,
            scroll: 0,
            hovered: None,
            tracked: false,
            label_font: HFONT::default(),
            value_font: HFONT::default(),
            on_copy: None,
        }
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

pub(super) fn register_class(instance: HINSTANCE) {
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&class);
    }
}

pub(super) fn attach(hwnd: HWND, dpi: u32, themed: bool, on_copy: fn(&str, &str)) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        destroy_fonts(&mut st);
        st.hwnd = hwnd;
        st.dpi = dpi;
        st.themed = themed;
        st.on_copy = Some(on_copy);
        let (lf, vf) = make_fonts(dpi);
        st.label_font = lf;
        st.value_font = vf;
    });
}

pub(super) fn set_dpi(dpi: u32) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.dpi = dpi;
        destroy_fonts(&mut st);
        let (lf, vf) = make_fonts(dpi);
        st.label_font = lf;
        st.value_font = vf;
        st.scroll = 0;
        invalidate(st.hwnd);
    });
}

pub(super) fn set_cards(cards: Vec<StatCard>) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.cards = cards;
        st.scroll = 0;
        st.hovered = None;
        invalidate(st.hwnd);
    });
}

pub(super) fn set_preview(img: Option<&ImageBuf>) {
    let thumb = img.and_then(build_thumb);
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.thumb = thumb;
        invalidate(st.hwnd);
    });
}

pub(super) fn redraw() {
    STATE.with(|s| invalidate(s.borrow().hwnd));
}

#[cfg(test)]
pub(super) fn cleanup() {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        destroy_fonts(&mut st);
        st.hwnd = HWND::default();
        st.thumb = None;
        st.cards.clear();
        st.rects.clear();
        st.hovered = None;
    });
}

#[cfg(test)]
pub(super) fn card_count() -> usize {
    STATE.with(|s| s.borrow().cards.len())
}

#[cfg(test)]
pub(super) fn has_preview() -> bool {
    STATE.with(|s| s.borrow().thumb.is_some())
}

fn invalidate(hwnd: HWND) {
    if !hwnd.is_invalid() {
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

fn destroy_fonts(st: &mut State) {
    for f in [st.label_font, st.value_font] {
        if !f.is_invalid() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(f.0));
            }
        }
    }
    st.label_font = HFONT::default();
    st.value_font = HFONT::default();
}

/// Small UI label font + crisp Consolas monospace value font at `dpi`.
fn make_fonts(dpi: u32) -> (HFONT, HFONT) {
    let mut m = NONCLIENTMETRICSW { cbSize: size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
    unsafe {
        if SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            m.cbSize,
            Some((&mut m as *mut NONCLIENTMETRICSW).cast()),
            0,
            dpi,
        )
        .is_err()
        {
            return (HFONT::default(), HFONT::default());
        }
        let mut label_lf = m.lfMessageFont;
        label_lf.lfHeight = (f64::from(label_lf.lfHeight) * 0.88).round() as i32;
        let label_font = CreateFontIndirectW(&label_lf);

        let mut value_lf = m.lfMessageFont;
        value_lf.lfHeight = (f64::from(value_lf.lfHeight) * 1.02).round() as i32;
        let face: Vec<u16> = "Consolas".encode_utf16().collect();
        value_lf.lfFaceName = [0; 32];
        value_lf.lfFaceName[..face.len()].copy_from_slice(&face);
        let value_font = CreateFontIndirectW(&value_lf);
        (label_font, value_font)
    }
}

/// Downsamples `img` into a compact top-down BGRA thumbnail (<= `MAX_THUMB_W × MAX_THUMB_H`)
/// using fast area/point sampling so opening or stepping between images stays under 1 ms.
fn build_thumb(img: &ImageBuf) -> Option<Thumb> {
    let (sw, sh) = (img.width(), img.height());
    if sw == 0 || sh == 0 {
        return None;
    }
    let scale_f = (f64::from(MAX_THUMB_W) / f64::from(sw)).min(f64::from(MAX_THUMB_H) / f64::from(sh)).min(1.0);
    let dw = ((f64::from(sw) * scale_f).round() as u32).max(1);
    let dh = ((f64::from(sh) * scale_f).round() as u32).max(1);
    let mut bgra = vec![0u8; (dw * dh * 4) as usize];
    let data = img.data();
    match img.format() {
        PixelFormat::Rgba8 => {
            for y in 0..dh {
                let sy = ((u64::from(y) * u64::from(sh)) / u64::from(dh)) as usize;
                let row = sy * sw as usize;
                for x in 0..dw {
                    let sx = ((u64::from(x) * u64::from(sw)) / u64::from(dw)) as usize;
                    let src = (row + sx) * 4;
                    let dst = (y * dw + x) as usize * 4;
                    let (r, g, b, a) = (data[src], data[src + 1], data[src + 2], data[src + 3]);
                    // composite alpha over neutral dark/mid backdrop so transparent images look clean
                    let af = u16::from(a);
                    let inv = 255 - af;
                    bgra[dst] = ((u16::from(b) * af + 36 * inv) / 255) as u8;
                    bgra[dst + 1] = ((u16::from(g) * af + 36 * inv) / 255) as u8;
                    bgra[dst + 2] = ((u16::from(r) * af + 36 * inv) / 255) as u8;
                    bgra[dst + 3] = 255;
                }
            }
        }
        PixelFormat::Rgba16 => {
            let samples: &[u16] = bytemuck::cast_slice(data);
            for y in 0..dh {
                let sy = ((u64::from(y) * u64::from(sh)) / u64::from(dh)) as usize;
                let row = sy * sw as usize;
                for x in 0..dw {
                    let sx = ((u64::from(x) * u64::from(sw)) / u64::from(dw)) as usize;
                    let src = (row + sx) * 4;
                    let dst = (y * dw + x) as usize * 4;
                    bgra[dst] = (samples[src + 2] >> 8) as u8;
                    bgra[dst + 1] = (samples[src + 1] >> 8) as u8;
                    bgra[dst + 2] = (samples[src] >> 8) as u8;
                    bgra[dst + 3] = 255;
                }
            }
        }
        PixelFormat::RgbaF32 => {
            let samples: &[f32] = bytemuck::cast_slice(data);
            let to_u8 = |v: f32| (v.clamp(0.0, 1.0).powf(1.0 / 2.2) * 255.0).round() as u8;
            for y in 0..dh {
                let sy = ((u64::from(y) * u64::from(sh)) / u64::from(dh)) as usize;
                let row = sy * sw as usize;
                for x in 0..dw {
                    let sx = ((u64::from(x) * u64::from(sw)) / u64::from(dw)) as usize;
                    let src = (row + sx) * 4;
                    let dst = (y * dw + x) as usize * 4;
                    bgra[dst] = to_u8(samples[src + 2]);
                    bgra[dst + 1] = to_u8(samples[src + 1]);
                    bgra[dst + 2] = to_u8(samples[src]);
                    bgra[dst + 3] = 255;
                }
            }
        }
    }
    Some(Thumb { width: dw as i32, height: dh as i32, bgra })
}

/// Computes the preview card rect (if a thumbnail is present) and every stat card rect.
fn layout_content(st: &mut State, width: i32, view_h: i32) -> Option<CardRect> {
    let s = |v: i32| scale(v, st.dpi);
    let gap = s(7);
    let card_h = s(46);
    let scrollbar_w = s(6);
    let avail_w = (width - scrollbar_w).max(s(120));
    let mut y = 0;

    let preview_rect = if st.thumb.is_some() {
        // cap thumbnail box height so cards stay visible even at minimum window height
        let thumb_h = s(188).min((view_h * 38 / 100).max(s(96)));
        let r = CardRect { x: 0, y, w: avail_w, h: thumb_h };
        y += thumb_h + s(10);
        Some(r)
    } else {
        None
    };

    st.rects.clear();
    let half_w = (avail_w - gap) / 2;
    let right_w = avail_w - half_w - gap;
    let mut col = 0;
    for card in &st.cards {
        if card.wide {
            if col == 1 {
                y += card_h + gap;
                col = 0;
            }
            st.rects.push(CardRect { x: 0, y, w: avail_w, h: card_h });
            y += card_h + gap;
        } else {
            let (cx, cw) = if col == 0 { (0, half_w) } else { (half_w + gap, right_w) };
            st.rects.push(CardRect { x: cx, y, w: cw, h: card_h });
            if col == 1 {
                y += card_h + gap;
                col = 0;
            } else {
                col = 1;
            }
        }
    }
    if col == 1 {
        y += card_h + gap;
    }
    st.content_h = (y - gap).max(0);
    let max_scroll = (st.content_h - view_h).max(0);
    st.scroll = st.scroll.clamp(0, max_scroll);
    preview_rect
}

fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        let cw = client.right.max(1);
        let ch = client.bottom.max(1);

        // double-buffer to eliminate flicker during resize, hover and wheel scroll
        let mem = CreateCompatibleDC(Some(hdc));
        let bmp = CreateCompatibleBitmap(hdc, cw, ch);
        let old_bmp = SelectObject(mem, HGDIOBJ(bmp.0));

        STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            let dpi = st.dpi;
            let s = |v: i32| scale(v, dpi);
            let (win_col, card_col, hot_col, border_col, accent_col, text_col, dim_col) = if st.themed {
                let p = theme::palette();
                (p.window, p.surface, p.surface_hot, p.border, p.accent, p.text, p.text_dim)
            } else {
                let text = GetSysColor(COLOR_WINDOWTEXT);
                (
                    GetSysColor(COLOR_BTNFACE),
                    GetSysColor(COLOR_WINDOW),
                    GetSysColor(COLOR_WINDOW),
                    text,
                    text,
                    text,
                    text,
                )
            };

            let bg_brush = CreateSolidBrush(COLORREF(win_col));
            FillRect(mem, &client, bg_brush);
            let _ = DeleteObject(HGDIOBJ(bg_brush.0));

            let preview_rect = layout_content(&mut st, cw, ch);
            let scroll = st.scroll;

            // 1. Rounded thumbnail preview card (NAIS3 top-left hero)
            if let (Some(pr), Some(thumb)) = (preview_rect, &st.thumb) {
                let py = pr.y - scroll;
                if py + pr.h > 0 && py < ch {
                    let rad = s(10);
                    let fill_b = CreateSolidBrush(COLORREF(card_col));
                    let pen = CreatePen(PS_SOLID, 1, COLORREF(border_col));
                    let ob = SelectObject(mem, HGDIOBJ(fill_b.0));
                    let op = SelectObject(mem, HGDIOBJ(pen.0));
                    let _ = RoundRect(mem, pr.x, py, pr.x + pr.w, py + pr.h, rad, rad);
                    SelectObject(mem, op);
                    SelectObject(mem, ob);
                    let _ = DeleteObject(HGDIOBJ(pen.0));
                    let _ = DeleteObject(HGDIOBJ(fill_b.0));

                    // aspect-fit the thumbnail inside the rounded frame with 4 px inset
                    let pad = s(4);
                    let rx = pr.x + pad;
                    let ry = py + pad;
                    let rw = (pr.w - 2 * pad).max(1);
                    let rh = (pr.h - 2 * pad).max(1);
                    let scale_f =
                        (f64::from(rw) / f64::from(thumb.width)).min(f64::from(rh) / f64::from(thumb.height)).min(1.0);
                    let dw = ((f64::from(thumb.width) * scale_f).round() as i32).max(1);
                    let dh = ((f64::from(thumb.height) * scale_f).round() as i32).max(1);
                    let dx = rx + (rw - dw) / 2;
                    let dy = ry + (rh - dh) / 2;

                    let clip = CreateRoundRectRgn(rx, ry, rx + rw + 1, ry + rh + 1, s(7), s(7));
                    SelectClipRgn(mem, Some(clip));
                    let bmi = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: thumb.width,
                            biHeight: -thumb.height,
                            biPlanes: 1,
                            biBitCount: 32,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    SetStretchBltMode(mem, HALFTONE);
                    let _ = SetBrushOrgEx(mem, 0, 0, None);
                    StretchDIBits(
                        mem,
                        dx,
                        dy,
                        dw,
                        dh,
                        0,
                        0,
                        thumb.width,
                        thumb.height,
                        Some(thumb.bgra.as_ptr().cast()),
                        &bmi,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                    SelectClipRgn(mem, None);
                    let _ = DeleteObject(HGDIOBJ(clip.0));
                }
            }

            // 2. NAIS3 2-column rounded stat cards
            SetBkMode(mem, TRANSPARENT);
            let card_rad = s(8);
            let pad_x = s(10);
            let pad_top = s(6);
            let val_y_off = s(21);
            for (i, (card, r)) in st.cards.iter().zip(st.rects.iter()).enumerate() {
                let cy = r.y - scroll;
                if cy + r.h <= 0 || cy >= ch {
                    continue;
                }
                let hovered = st.hovered == Some(i);
                let fill = CreateSolidBrush(COLORREF(if hovered { hot_col } else { card_col }));
                let pen = CreatePen(PS_SOLID, 1, COLORREF(if hovered { accent_col } else { border_col }));
                let ob = SelectObject(mem, HGDIOBJ(fill.0));
                let op = SelectObject(mem, HGDIOBJ(pen.0));
                let _ = RoundRect(mem, r.x, cy, r.x + r.w, cy + r.h, card_rad, card_rad);
                SelectObject(mem, op);
                SelectObject(mem, ob);
                let _ = DeleteObject(HGDIOBJ(pen.0));
                let _ = DeleteObject(HGDIOBJ(fill.0));

                // muted small label
                let of = SelectObject(mem, HGDIOBJ(st.label_font.0));
                SetTextColor(mem, COLORREF(dim_col));
                let mut lr =
                    RECT { left: r.x + pad_x, top: cy + pad_top, right: r.x + r.w - pad_x, bottom: cy + val_y_off };
                let mut label_w = wide(&card.label);
                let label_len = label_w.len().saturating_sub(1);
                DrawTextW(
                    mem,
                    &mut label_w[..label_len],
                    &mut lr,
                    DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );

                // crisp monospace value
                SelectObject(mem, HGDIOBJ(st.value_font.0));
                SetTextColor(mem, COLORREF(text_col));
                let mut vr =
                    RECT { left: r.x + pad_x, top: cy + val_y_off, right: r.x + r.w - pad_x, bottom: cy + r.h - s(4) };
                let mut val_w = wide(&card.value);
                let val_len = val_w.len().saturating_sub(1);
                DrawTextW(mem, &mut val_w[..val_len], &mut vr, DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                SelectObject(mem, of);
            }

            // 3. Minimalist slim scrollbar indicator when cards overflow
            if st.content_h > ch && ch > 0 {
                let bar_w = s(3).max(2);
                let bx = cw - bar_w - s(1);
                let thumb_h = ((ch as i64 * ch as i64) / st.content_h as i64).max(s(20) as i64) as i32;
                let max_scroll = (st.content_h - ch).max(1);
                let by = ((st.scroll as i64 * (ch - thumb_h) as i64) / max_scroll as i64) as i32;
                let sb_brush = CreateSolidBrush(COLORREF(border_col));
                let sb_pen = CreatePen(PS_SOLID, 1, COLORREF(border_col));
                let ob = SelectObject(mem, HGDIOBJ(sb_brush.0));
                let op = SelectObject(mem, HGDIOBJ(sb_pen.0));
                let _ = RoundRect(mem, bx, by, bx + bar_w, by + thumb_h, bar_w, bar_w);
                SelectObject(mem, op);
                SelectObject(mem, ob);
                let _ = DeleteObject(HGDIOBJ(sb_pen.0));
                let _ = DeleteObject(HGDIOBJ(sb_brush.0));
            }
        });

        let _ = BitBlt(hdc, 0, 0, cw, ch, Some(mem), 0, 0, SRCCOPY);
        SelectObject(mem, old_bmp);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(mem);
        let _ = EndPaint(hwnd, &ps);
    }
}

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = point_from_lparam(lp);
            let need_redraw = STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if !st.tracked {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if unsafe { TrackMouseEvent(&mut tme) }.is_ok() {
                        st.tracked = true;
                    }
                }
                let cy = y + st.scroll;
                let hit = st.rects.iter().position(|r| r.contains(x, cy));
                if hit != st.hovered {
                    st.hovered = hit;
                    true
                } else {
                    false
                }
            });
            if need_redraw {
                invalidate(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let need_redraw = STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                st.tracked = false;
                st.hovered.take().is_some()
            });
            if need_redraw {
                invalidate(hwnd);
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let over_card = STATE.with(|s| s.borrow().hovered.is_some());
            unsafe {
                let cur = LoadCursorW(None, if over_card { IDC_HAND } else { IDC_ARROW }).unwrap_or_default();
                SetCursor(Some(cur));
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = point_from_lparam(lp);
            let clicked = STATE.with(|cell| {
                let st = cell.borrow();
                let cy = y + st.scroll;
                let idx = st.rects.iter().position(|r| r.contains(x, cy))?;
                let card = st.cards.get(idx)?;
                Some((card.label.clone(), card.value.clone(), st.on_copy?))
            });
            if let Some((label, value, cb)) = clicked {
                cb(&label, &value);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = i32::from((wp.0 >> 16) as u16 as i16);
            let changed = STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                let mut r = RECT::default();
                unsafe {
                    let _ = GetClientRect(hwnd, &mut r);
                }
                let max_scroll = (st.content_h - r.bottom).max(0);
                let step = scale(42, st.dpi);
                let next = (st.scroll - delta * step / 120).clamp(0, max_scroll);
                if next != st.scroll {
                    st.scroll = next;
                    true
                } else {
                    false
                }
            });
            if changed {
                invalidate(hwnd);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

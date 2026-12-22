//! The left column of the image info window, laid out like NAIS3's: a rounded thumbnail preview of
//! the current image above a 2-column grid of rounded stat cards (Seed, Steps, CFG, Sampler,
//! Schedule, Resolution, Quality, UC Preset, Model …). Clicking any stat card copies its value.

use std::cell::RefCell;

use iv_core::{ImageBuf, PixelFormat};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, COLOR_BTNFACE, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateFontIndirectW, DIB_RGB_COLORS,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DeleteObject, DrawTextW, GetSysColor, HALFTONE, HDC, HFONT,
    HGDIOBJ, InvalidateRect, SRCCOPY, SelectObject, SetBkMode, SetBrushOrgEx, SetStretchBltMode, SetTextColor,
    StretchDIBits, TRANSPARENT,
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::SystemParametersInfoForDpi;
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GetClientRect, IDC_ARROW, IDC_HAND, LoadCursorW, NONCLIENTMETRICSW, RegisterClassW,
    SPI_GETNONCLIENTMETRICS, SetCursor, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT,
    WM_SETCURSOR, WNDCLASSW,
};
use windows::core::{PCWSTR, w};

use crate::meta::StatCard;
use crate::win::controls::scale;
use crate::win::paint::{self, Ink};
use crate::win::{fields, point_from_lparam, theme, wide};

pub(super) const CLASS: PCWSTR = w!("iv-meta-cards");

/// Maximum thumbnail dimensions stored for the preview card (at 200% DPI this stays crisp).
const MAX_THUMB_W: u32 = 520;
const MAX_THUMB_H: u32 = 380;

/// The corner radius of the cards, and the space between them, in 96-DPI units.
const RADIUS: i32 = 8;
const GAP: i32 = 8;

/// Downscaled top-down BGRA thumbnail kept for the preview card.
struct Thumb {
    width: i32,
    height: i32,
    bgra: Vec<u8>,
    /// Whether some of it shows what is behind it.
    clear: bool,
    /// `bgra` laid over a card of this colour (`0x00BBGGRR`), when that is another picture.
    over: Option<(u32, Vec<u8>)>,
}

impl Thumb {
    /// The pixels to draw on a card of `colour`.
    fn on(&mut self, colour: u32) -> &[u8] {
        if !self.clear {
            return &self.bgra;
        }
        if self.over.as_ref().is_none_or(|(c, _)| *c != colour) {
            let back = [colour >> 16 & 0xff, colour >> 8 & 0xff, colour & 0xff]; // blue, green, red
            let laid = self
                .bgra
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| {
                    let a = u32::from(p[3]);
                    let mix = |i: usize| ((u32::from(p[i]) * a + back[i] * (255 - a) + 127) / 255) as u8;
                    [mix(0), mix(1), mix(2), 255]
                })
                .collect();
            self.over = Some((colour, laid));
        }
        self.over.as_ref().map_or(&self.bgra, |(_, laid)| laid)
    }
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
/// using fast point sampling so opening or stepping between images stays under 1 ms.
fn build_thumb(img: &ImageBuf) -> Option<Thumb> {
    let (sw, sh) = (img.width(), img.height());
    if sw == 0 || sh == 0 {
        return None;
    }
    let data = img.data();
    match img.format() {
        PixelFormat::Rgba8 => sample(sw, sh, |i| [data[i + 2], data[i + 1], data[i], data[i + 3]]),
        PixelFormat::Rgba16 => {
            let samples: &[u16] = bytemuck::cast_slice(data);
            sample(sw, sh, |i| [2, 1, 0, 3].map(|c| (samples[i + c] >> 8) as u8))
        }
        PixelFormat::RgbaF32 => {
            let samples: &[f32] = bytemuck::cast_slice(data);
            let to_u8 = |v: f32| (v.clamp(0.0, 1.0).powf(1.0 / 2.2) * 255.0).round() as u8;
            sample(sw, sh, |i| {
                let alpha = (samples[i + 3].clamp(0.0, 1.0) * 255.0).round() as u8;
                [to_u8(samples[i + 2]), to_u8(samples[i + 1]), to_u8(samples[i]), alpha]
            })
        }
    }
}

/// The thumbnail of a `sw` x `sh` picture whose pixel starting at sample `i` is `bgra(i)`.
fn sample(sw: u32, sh: u32, bgra: impl Fn(usize) -> [u8; 4]) -> Option<Thumb> {
    let scale_f = (f64::from(MAX_THUMB_W) / f64::from(sw)).min(f64::from(MAX_THUMB_H) / f64::from(sh)).min(1.0);
    let dw = ((f64::from(sw) * scale_f).round() as u32).max(1);
    let dh = ((f64::from(sh) * scale_f).round() as u32).max(1);
    let mut out = Vec::with_capacity((dw * dh * 4) as usize);
    let mut clear = false;
    for y in 0..dh {
        let row = ((u64::from(y) * u64::from(sh)) / u64::from(dh)) as usize * sw as usize;
        for x in 0..dw {
            let p = bgra((row + ((u64::from(x) * u64::from(sw)) / u64::from(dw)) as usize) * 4);
            clear |= p[3] != 255;
            out.extend_from_slice(&p);
        }
    }
    Some(Thumb { width: dw as i32, height: dh as i32, bgra: out, clear, over: None })
}

/// Computes the preview card rect (if a thumbnail is present) and every stat card rect. The
/// cards take the whole width, unless there are more than fit: then a scroll mark stands beside
/// them.
fn layout_content(st: &mut State, width: i32, view_h: i32) -> Option<CardRect> {
    let mut preview = place_cards(st, width, view_h);
    if st.content_h > view_h {
        preview = place_cards(st, width - scale(GAP, st.dpi), view_h);
    }
    st.scroll = st.scroll.clamp(0, (st.content_h - view_h).max(0));
    preview
}

fn place_cards(st: &mut State, width: i32, view_h: i32) -> Option<CardRect> {
    let s = |v: i32| scale(v, st.dpi);
    let gap = s(GAP);
    let card_h = s(46);
    let width = width.max(s(120));
    let mut y = 0;

    let preview_rect = st.thumb.is_some().then(|| {
        // cap thumbnail box height so cards stay visible even at minimum window height
        let thumb_h = s(188).min((view_h * 38 / 100).max(s(96)));
        y = thumb_h + gap;
        CardRect { x: 0, y: 0, w: width, h: thumb_h }
    });

    st.rects.clear();
    let half_w = (width - gap) / 2;
    let mut col = 0;
    for card in &st.cards {
        // a wide card starts a row of its own
        if card.wide && col == 1 {
            y += card_h + gap;
            col = 0;
        }
        let (x, w) = match (card.wide, col) {
            (true, _) => (0, width),
            (false, 0) => (0, half_w),
            (false, _) => (half_w + gap, width - half_w - gap),
        };
        st.rects.push(CardRect { x, y, w, h: card_h });
        if card.wide || col == 1 {
            y += card_h + gap;
            col = 0;
        } else {
            col = 1;
        }
    }
    if col == 1 {
        y += card_h + gap;
    }
    st.content_h = (y - gap).max(0);
    preview_rect
}

/// The colours the column is drawn in (`0x00BBGGRR`).
struct Colours {
    window: u32,
    card: u32,
    /// A card under the pointer, and its outline.
    hot: u32,
    hot_line: u32,
    line: u32,
    text: u32,
    label: u32,
    scroll: u32,
}

fn colours(themed: bool) -> Colours {
    if themed {
        let p = theme::palette();
        Colours {
            window: p.window,
            card: p.button,
            hot: p.button_hot,
            hot_line: p.accent,
            line: p.border,
            text: p.text,
            label: p.text_dim,
            scroll: p.track,
        }
    } else {
        let [window, card, text] = [COLOR_BTNFACE, COLOR_WINDOW, COLOR_WINDOWTEXT].map(|c| unsafe { GetSysColor(c) });
        Colours { window, card, hot: card, hot_line: text, line: text, text, label: text, scroll: text }
    }
}

/// Paints the column on `hdc`: all of it, into the buffer [`fields::paint_whole`] shows in one
/// go (no flicker while resizing, scrolling or pointing).
fn paint(hdc: HDC, client: &RECT) {
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let dpi = st.dpi;
        let s = |v: i32| scale(v, dpi);
        let c = colours(st.themed);
        paint::fill(hdc, client, c.window);
        let (cw, ch) = (client.right.max(1), client.bottom.max(1));
        let preview = layout_content(&mut st, cw, ch);
        let scroll = st.scroll;
        let hovered = st.hovered;
        let card = |r: &CardRect, fill, line| {
            let y = r.y - scroll;
            let r = RECT { left: r.x, top: y, right: r.x + r.w, bottom: y + r.h };
            paint::rounded(hdc, &r, s(RADIUS), Ink { under: c.window, fill, line, width: s(1).max(1) });
        };
        let on_screen = |r: &CardRect| r.y - scroll + r.h > 0 && r.y - scroll < ch;

        // the thumbnail, clear of its card's round corners
        if let (Some(r), Some(thumb)) = (preview.filter(on_screen), &mut st.thumb) {
            card(&r, c.card, c.line);
            let pad = s(6);
            let room = CardRect { x: r.x + pad, y: r.y - scroll + pad, w: r.w - 2 * pad, h: r.h - 2 * pad };
            draw_thumb(hdc, thumb, room, c.card);
        }

        unsafe { SetBkMode(hdc, TRANSPARENT) };
        for (i, (stat, r)) in st.cards.iter().zip(&st.rects).enumerate().filter(|(_, (_, r))| on_screen(r)) {
            if hovered == Some(i) {
                card(r, c.hot, c.hot_line);
            } else {
                card(r, c.card, c.line);
            }
            let y = r.y - scroll;
            let line = |text: &str, font: HFONT, colour: u32, top: i32, bottom: i32| unsafe {
                let old = SelectObject(hdc, HGDIOBJ(font.0));
                SetTextColor(hdc, COLORREF(colour));
                let mut chars = wide(text);
                let len = chars.len() - 1;
                let mut r = RECT { left: r.x + s(10), top, right: r.x + r.w - s(10), bottom };
                let flags = DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
                DrawTextW(hdc, &mut chars[..len], &mut r, flags);
                SelectObject(hdc, old);
            };
            line(&stat.label, st.label_font, c.label, y + s(6), y + s(21));
            line(&stat.value, st.value_font, c.text, y + s(21), y + r.h - s(4));
        }

        // where the cards on screen stand among them all
        if st.content_h > ch {
            let bar_w = s(4);
            let h = (i64::from(ch) * i64::from(ch) / i64::from(st.content_h)).max(i64::from(s(20))) as i32;
            let most = (st.content_h - ch).max(1);
            let y = (i64::from(scroll) * i64::from(ch - h) / i64::from(most)) as i32;
            let r = RECT { left: cw - bar_w, top: y, right: cw, bottom: y + h };
            paint::rounded(hdc, &r, bar_w, Ink { under: c.window, fill: c.scroll, line: c.scroll, width: 0 });
        }
    });
}

/// Draws `thumb` as large as `room` takes (never enlarged) in the middle of it, on a card of
/// `colour`.
fn draw_thumb(hdc: HDC, thumb: &mut Thumb, room: CardRect, colour: u32) {
    let (tw, th) = (thumb.width, thumb.height);
    let fit = (f64::from(room.w.max(1)) / f64::from(tw)).min(f64::from(room.h.max(1)) / f64::from(th)).min(1.0);
    let w = ((f64::from(tw) * fit).round() as i32).max(1);
    let h = ((f64::from(th) * fit).round() as i32).max(1);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: tw,
            biHeight: -th,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let (x, y) = (room.x + (room.w - w) / 2, room.y + (room.h - h) / 2);
    let pixels = thumb.on(colour).as_ptr().cast();
    unsafe {
        SetStretchBltMode(hdc, HALFTONE);
        let _ = SetBrushOrgEx(hdc, 0, 0, None);
        StretchDIBits(hdc, x, y, w, h, 0, 0, tw, th, Some(pixels), &info, DIB_RGB_COLORS, SRCCOPY);
    }
}

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => fields::paint_whole(hwnd, paint),
        WM_MOUSEMOVE => {
            let (x, y) = point_from_lparam(lp);
            let need_redraw = STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if !st.tracked {
                    fields::track_leave(hwnd);
                    st.tracked = true;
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

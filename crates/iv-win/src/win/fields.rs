//! The controls that hold something, in the same shape as the buttons: edit fields, drop-down
//! lists, list views and progress bars. Windows draws each of these in a style of its own (a
//! square light border here, a grey slab there), so the viewer draws their frames itself.
//!
//! An edit field and a list view keep everything they do: only the strip between their frame and
//! their contents is added, as part of the window outside the client area (`WM_NCCALCSIZE`) and
//! painted there (`WM_NCPAINT`). A closed drop-down list and a progress bar are painted whole;
//! the rows of the open list are owner-drawn ([`draw_combo_item`]).
//!
//! What paints here covers its whole control every time, so nothing old can stay behind.

use std::cell::Cell;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DrawTextW,
    EndPaint, ExcludeClipRect, GetDC, GetTextMetricsW, GetWindowDC, HDC, HGDIOBJ, InvalidateRect, PAINTSTRUCT,
    ReleaseDC, SelectObject, SetBkMode, SetTextColor, TEXTMETRICW, TRANSPARENT,
};
use windows::Win32::UI::Controls::{
    CDDS_ITEMPREPAINT, CDDS_POSTPAINT, CDDS_PREPAINT, CDRF_DODEFAULT, CDRF_NOTIFYITEMDRAW, CDRF_NOTIFYPOSTPAINT,
    CDRF_SKIPDEFAULT, COMBOBOXINFO, DRAWITEMSTRUCT, EM_GETLINECOUNT, GetComboBoxInfo, HDF_CENTER, HDF_RIGHT,
    HDI_FORMAT, HDI_TEXT, HDITEMW, HDM_GETITEMCOUNT, HDM_GETITEMRECT, HDM_GETITEMW, HIMAGELIST, ILC_COLOR,
    ImageList_Create, ImageList_Destroy, LVIR_BOUNDS, LVIS_SELECTED, LVITEMW, LVM_GETHEADER, LVM_GETITEMCOUNT,
    LVM_GETITEMRECT, LVM_GETITEMSTATE, LVM_GETITEMTEXTW, LVM_SETBKCOLOR, LVM_SETIMAGELIST, LVM_SETTEXTBKCOLOR,
    LVM_SETTEXTCOLOR, LVSIL_SMALL, NM_CUSTOMDRAW, NMCUSTOMDRAW, NMHDR, NMLVCUSTOMDRAW, ODS_COMBOBOXEDIT, ODS_SELECTED,
    PBM_DELTAPOS, PBM_GETPOS, PBM_GETRANGE, PBM_SETPOS, PBM_SETRANGE32, SetWindowTheme, WM_MOUSELEAVE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, IsWindowEnabled, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CB_GETCURSEL, CB_GETLBTEXT, CB_GETLBTEXTLEN, CB_SETCURSEL, CB_SETITEMHEIGHT, CBS_HASSTRINGS, CBS_OWNERDRAWFIXED,
    GWL_EXSTYLE, GetClientRect, GetWindowLongW, GetWindowRect, HTCLIENT, HTHSCROLL, HTVSCROLL, SB_VERT,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetWindowLongW, SetWindowPos,
    WM_ENABLE, WM_ERASEBKGND, WM_GETFONT, WM_KILLFOCUS, WM_MOUSEMOVE, WM_NCCALCSIZE, WM_NCHITTEST, WM_NCPAINT,
    WM_NOTIFY, WM_PAINT, WM_SETFOCUS, WM_SETFONT, WS_EX_STATICEDGE,
};
use windows::core::{PCWSTR, PWSTR, w};

use super::controls::{CONTROL_H, scale};
use super::paint::{self, Ink};
use super::theme::{self, dpi_of, palette};

/// The kinds of framed control (a subclass's reference data): what decides the room between the
/// frame and the contents.
const LINE: usize = 0;
const PAGE: usize = 1;
const LIST: usize = 2;

/// The corner radius of buttons and everything shaped like them, in 96-DPI units.
pub const RADIUS: i32 = 6;
/// The room between a field's frame and its text.
pub const TEXT_PAD: i32 = 8;
/// The height of a list's rows, and the corner radius of the patch the chosen one lies on.
const ROW_H: i32 = 23;
const ROW_RADIUS: i32 = 4;

thread_local! {
    /// The drop-down list under the pointer (0: none).
    static HOT: Cell<isize> = const { Cell::new(0) };
}

/// The height of a line in `hwnd`'s font.
fn line_height(hwnd: HWND) -> i32 {
    unsafe {
        let font = SendMessageW(hwnd, WM_GETFONT, None, None).0;
        let dc = GetDC(Some(hwnd));
        let old = (font != 0).then(|| SelectObject(dc, HGDIOBJ(font as *mut _)));
        let mut m = TEXTMETRICW::default();
        let _ = GetTextMetricsW(dc, &mut m);
        if let Some(old) = old {
            SelectObject(dc, old);
        }
        ReleaseDC(Some(hwnd), dc);
        m.tmHeight
    }
}

/// The room on the left and right, and above and below, that a framed control `height` tall
/// leaves around its contents. A single line is centred; a list's square contents just clear the
/// bend of the corners.
fn padding(hwnd: HWND, kind: usize, height: i32) -> (i32, i32) {
    let px = |v: i32| scale(v, dpi_of(hwnd));
    match kind {
        // an edit control leaves a pixel of its own before the text
        LINE => (px(TEXT_PAD) - 1, ((height - line_height(hwnd)) / 2).max(px(2))),
        PAGE => (px(TEXT_PAD), px(TEXT_PAD)),
        _ => (px(3), px(3)),
    }
}

/// `r` without its [`padding`] (untouched when there is no room for it).
fn inside(hwnd: HWND, kind: usize, r: RECT) -> RECT {
    let (x, y) = padding(hwnd, kind, r.bottom - r.top);
    let (x, y) = (if r.right - r.left > 2 * x { x } else { 0 }, if r.bottom - r.top > 2 * y { y } else { 0 });
    RECT { left: r.left + x, top: r.top + y, right: r.right - x, bottom: r.bottom - y }
}

/// The outline of something that can have the focus: the accent, two pixels wide, while it does.
fn outline(focused: bool, plain: u32, dpi: u32) -> (u32, i32) {
    if focused { (palette().accent, scale(2, dpi)) } else { (plain, scale(1, dpi).max(1)) }
}

/// Paints the strip between a framed control's edge and its contents.
fn paint_frame(hwnd: HWND, kind: usize, focused: bool) {
    let p = palette();
    let dpi = dpi_of(hwnd);
    let enabled = unsafe { IsWindowEnabled(hwnd) }.as_bool();
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    let whole = RECT { left: 0, top: 0, right: r.right - r.left, bottom: r.bottom - r.top };
    let hole = inside(hwnd, kind, whole);
    let (line, width) = outline(focused && enabled, p.border, dpi);
    let fill = if enabled { p.field } else { p.window };
    unsafe {
        let hdc = GetWindowDC(Some(hwnd));
        if hdc.is_invalid() {
            return;
        }
        ExcludeClipRect(hdc, hole.left, hole.top, hole.right, hole.bottom);
        paint::rounded(hdc, &whole, scale(RADIUS, dpi), Ink { under: p.window, fill, line, width });
        ReleaseDC(Some(hwnd), hdc);
    }
}

unsafe extern "system" fn frame_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, kind: usize) -> LRESULT {
    let default = || unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
    match msg {
        WM_NCCALCSIZE if lp.0 != 0 => {
            // SAFETY: whichever form the message has, what it points to starts with the window's
            // rectangle; what is left of it is shared out as usual (the scroll bars)
            unsafe {
                let r = &mut *(lp.0 as *mut RECT);
                *r = inside(hwnd, kind, *r);
            }
            default()
        }
        WM_NCPAINT => {
            let out = default();
            paint_frame(hwnd, kind, unsafe { GetFocus() } == hwnd);
            out
        }
        // the strip belongs to the contents: a click there puts the caret beside it
        WM_NCHITTEST => match default() {
            r if r.0 as u32 == HTVSCROLL || r.0 as u32 == HTHSCROLL => r,
            _ => LRESULT(HTCLIENT as isize),
        },
        WM_SETFOCUS | WM_KILLFOCUS => {
            let out = default();
            paint_frame(hwnd, kind, msg == WM_SETFOCUS);
            out
        }
        WM_ENABLE => {
            let out = default();
            paint_frame(hwnd, kind, false);
            out
        }
        // the text is centred by its height
        WM_SETFONT => {
            let out = default();
            resize_frame(hwnd);
            out
        }
        _ => default(),
    }
}

/// Has a framed control work out its client area again.
fn resize_frame(hwnd: HWND) {
    let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
    unsafe {
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, keep | SWP_FRAMECHANGED);
    }
}

fn framed(hwnd: HWND, kind: usize) {
    unsafe {
        let _ = SetWindowSubclass(hwnd, Some(frame_proc), 4, kind);
    }
    resize_frame(hwnd);
}

/// Gives a single-line edit field (created without a border) the viewer's frame.
pub fn line_edit(edit: HWND) {
    framed(edit, LINE);
}

/// Gives a multi-line edit field (created without a border) the viewer's frame, and scroll bars
/// that go with the palette.
pub fn page_edit(edit: HWND) {
    theme_scroll_bars(edit);
    framed(edit, PAGE);
}

/// Scroll bars in the palette in use.
pub fn theme_scroll_bars(hwnd: HWND) {
    let theme = if theme::is_dark() { w!("DarkMode_Explorer") } else { w!("Explorer") };
    unsafe {
        let _ = SetWindowTheme(hwnd, theme, PCWSTR::null());
    }
}

/// Shows a multi-line edit field's vertical scroll bar only when its text is taller than the
/// field (the control itself shows a disabled one).
pub fn fit_scroll_bar(edit: HWND) {
    use windows::Win32::UI::Controls::ShowScrollBar;
    use windows::Win32::UI::WindowsAndMessaging::GetWindowTextLengthW;
    unsafe {
        // wrapping a long text twice to learn what is plain would only cost time
        let long = GetWindowTextLengthW(edit) > 8192;
        if !long {
            let _ = ShowScrollBar(edit, SB_VERT, false);
        }
        let mut r = RECT::default();
        let _ = GetClientRect(edit, &mut r);
        let lines = SendMessageW(edit, EM_GETLINECOUNT, None, None).0 as i32;
        if long || lines * line_height(edit) > r.bottom {
            let _ = ShowScrollBar(edit, SB_VERT, true);
        }
    }
}

/// The styles that let [`combo`] draw a drop-down list; to be added when it is created.
pub const COMBO_STYLE: i32 = CBS_OWNERDRAWFIXED | CBS_HASSTRINGS;

/// Draws a drop-down list (created with [`COMBO_STYLE`]) like the fields, as tall as they are at
/// `dpi`. Its parent hands `WM_DRAWITEM` to [`theme::message`].
pub fn combo(combo: HWND, dpi: u32) {
    theme_combo(combo);
    unsafe {
        let _ = SetWindowSubclass(combo, Some(combo_proc), 5, 0);
    }
    fit_combo(combo, dpi);
}

/// The open list's scroll bar in the palette in use.
pub fn theme_combo(combo: HWND) {
    let mut info = COMBOBOXINFO { cbSize: size_of::<COMBOBOXINFO>() as u32, ..Default::default() };
    unsafe {
        if GetComboBoxInfo(combo, &mut info).is_ok() && !info.hwndList.is_invalid() {
            theme_scroll_bars(info.hwndList);
        }
    }
}

/// Makes a drop-down list as tall as the other controls at `dpi`, open rows included.
fn fit_combo(combo: HWND, dpi: u32) {
    let want = scale(CONTROL_H, dpi);
    let set = |which: i32, h: i32| unsafe {
        SendMessageW(combo, CB_SETITEMHEIGHT, Some(WPARAM(which as usize)), Some(LPARAM(h as isize)));
    };
    set(0, want);
    // what the control adds around its own line depends on the version of the common controls
    set(-1, want);
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(combo, &mut r);
    }
    let over = r.bottom - r.top - want;
    if over != 0 {
        set(-1, want - over);
    }
}

/// Asks for all of `hwnd` to be painted again.
pub fn repaint(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// Asks for a `WM_MOUSELEAVE` when the pointer leaves `hwnd`.
pub fn track_leave(hwnd: HWND) {
    let mut t = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe {
        let _ = TrackMouseEvent(&mut t);
    }
}

/// Paints all of `hwnd` in answer to its `WM_PAINT`, in one go: whatever part was asked for, so
/// that nothing an earlier paint left can stay.
pub fn paint_whole(hwnd: HWND, f: impl FnOnce(HDC, &RECT)) -> LRESULT {
    repaint(hwnd);
    let mut ps = PAINTSTRUCT::default();
    let mut client = RECT::default();
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        let _ = GetClientRect(hwnd, &mut client);
        paint::buffered(hdc, &client, |hdc| f(hdc, &client));
        let _ = EndPaint(hwnd, &ps);
    }
    LRESULT(0)
}

unsafe extern "system" fn combo_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    let default = || unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
    let key = hwnd.0 as isize;
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => paint_whole(hwnd, |hdc, client| paint_combo(hwnd, hdc, client)),
        WM_MOUSEMOVE => {
            if HOT.replace(key) != key {
                track_leave(hwnd);
                repaint(hwnd);
            }
            default()
        }
        WM_MOUSELEAVE => {
            if HOT.get() == key {
                HOT.set(0);
            }
            repaint(hwnd);
            default()
        }
        WM_SETFOCUS | WM_KILLFOCUS | WM_ENABLE | CB_SETCURSEL => {
            let out = default();
            repaint(hwnd);
            out
        }
        WM_SETFONT => {
            let out = default();
            fit_combo(hwnd, dpi_of(hwnd));
            out
        }
        _ => default(),
    }
}

/// The text of a drop-down list's row `index`.
fn combo_text(combo: HWND, index: usize) -> Vec<u16> {
    let len = unsafe { SendMessageW(combo, CB_GETLBTEXTLEN, Some(WPARAM(index)), None) }.0;
    let Ok(len) = usize::try_from(len) else { return Vec::new() };
    let mut buf = vec![0u16; len + 1];
    unsafe {
        SendMessageW(combo, CB_GETLBTEXT, Some(WPARAM(index)), Some(LPARAM(buf.as_mut_ptr() as isize)));
    }
    buf.truncate(len);
    buf
}

/// One line of `text` in `r`, in `hwnd`'s font.
fn line(hdc: HDC, hwnd: HWND, text: &mut [u16], mut r: RECT, colour: u32, format: i32) {
    if text.is_empty() {
        return;
    }
    let align = match () {
        _ if format & HDF_RIGHT.0 != 0 => DT_RIGHT,
        _ if format & HDF_CENTER.0 != 0 => DT_CENTER,
        _ => DT_LEFT,
    };
    unsafe {
        let font = SendMessageW(hwnd, WM_GETFONT, None, None).0;
        let old = (font != 0).then(|| SelectObject(hdc, HGDIOBJ(font as *mut _)));
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLORREF(colour));
        DrawTextW(hdc, text, &mut r, align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
        if let Some(old) = old {
            SelectObject(hdc, old);
        }
    }
}

/// A closed drop-down list: a field with what is chosen and a chevron.
fn paint_combo(hwnd: HWND, hdc: HDC, client: &RECT) {
    let p = palette();
    let dpi = dpi_of(hwnd);
    let px = |v: i32| scale(v, dpi);
    let enabled = unsafe { IsWindowEnabled(hwnd) }.as_bool();
    let focused = enabled && unsafe { GetFocus() } == hwnd;
    let hot = enabled && HOT.get() == hwnd.0 as isize;
    let (edge, width) = outline(focused, if hot { p.text_dim } else { p.border }, dpi);
    let fill = if enabled { p.field } else { p.window };
    paint::rounded(hdc, client, px(RADIUS), Ink { under: p.window, fill, line: edge, width });

    let ink = if enabled { p.text } else { p.text_dim };
    if let Ok(index) = usize::try_from(unsafe { SendMessageW(hwnd, CB_GETCURSEL, None, None) }.0) {
        let r = RECT { left: px(TEXT_PAD), right: client.right - px(26), ..*client };
        line(hdc, hwnd, &mut combo_text(hwnd, index), r, ink, 0);
    }
    let side = px(12);
    let (left, top) = (client.right - px(8) - side, (client.bottom - side) / 2);
    let at = |x: f32, y: f32| (x * side as f32 / 12.0, y * side as f32 / 12.0);
    let mark = match () {
        _ if !enabled => p.text_dim,
        _ if hot => p.text,
        _ => p.muted,
    };
    let r = RECT { left, top, right: left + side, bottom: top + side };
    paint::stroke(hdc, &r, fill, mark, 1.4 * dpi as f32 / 96.0, &[at(2.5, 4.5), at(6.0, 8.0), at(9.5, 4.5)]);
}

/// Answers a drop-down list's `WM_DRAWITEM`: a row of its open list, the one that would be
/// chosen on the soft accent.
///
/// # Safety
/// `lp` is the `DRAWITEMSTRUCT` of a `WM_DRAWITEM` from a combo box.
pub unsafe fn draw_combo_item(lp: LPARAM) -> LRESULT {
    let d = unsafe { &*(lp.0 as *const DRAWITEMSTRUCT) };
    if d.itemState.0 & ODS_COMBOBOXEDIT.0 != 0 {
        // the closed control is painted whole
        repaint(d.hwndItem);
        return LRESULT(1);
    }
    let p = palette();
    let chosen = d.itemState.0 & ODS_SELECTED.0 != 0;
    paint::fill(d.hDC, &d.rcItem, if chosen { p.accent_soft } else { p.field });
    if d.itemID != u32::MAX {
        let pad = scale(TEXT_PAD, dpi_of(d.hwndItem));
        let r = RECT { left: d.rcItem.left + pad - 1, right: d.rcItem.right - pad, ..d.rcItem };
        line(d.hDC, d.hwndItem, &mut combo_text(d.hwndItem, d.itemID as usize), r, p.text, 0);
    }
    LRESULT(1)
}

/// Gives a report list view (created without a border) the viewer's frame, rows and header. The
/// chosen row is [`list_row`]'s.
pub fn list_view(list: HWND) {
    theme_list_view(list);
    unsafe {
        // the header reports its drawing to the list, not to the window
        let _ = SetWindowSubclass(list, Some(list_view_proc), 2, 0);
    }
    fit_rows(list);
    framed(list, LIST);
}

/// A list view's rows, scroll bars and header in the palette in use.
pub fn theme_list_view(list: HWND) {
    let p = palette();
    theme_scroll_bars(list);
    unsafe {
        SendMessageW(list, LVM_SETBKCOLOR, None, Some(LPARAM(p.field as isize)));
        SendMessageW(list, LVM_SETTEXTBKCOLOR, None, Some(LPARAM(p.field as isize)));
        SendMessageW(list, LVM_SETTEXTCOLOR, None, Some(LPARAM(p.text as isize)));
    }
}

/// Sets the height of a list's rows. A list view takes it from its small images: an empty one a
/// pixel wide.
fn fit_rows(list: HWND) {
    unsafe {
        let images = ImageList_Create(1, scale(ROW_H, dpi_of(list)), ILC_COLOR, 1, 0);
        let to = Some(LPARAM(images.0));
        let old = SendMessageW(list, LVM_SETIMAGELIST, Some(WPARAM(LVSIL_SMALL as usize)), to);
        if old.0 != 0 {
            let _ = ImageList_Destroy(Some(HIMAGELIST(old.0)));
        }
    }
}

unsafe extern "system" fn list_view_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if msg == WM_NOTIFY {
        // SAFETY: WM_NOTIFY carries an NMHDR
        let from = unsafe { &*(lp.0 as *const NMHDR) };
        let header = unsafe { SendMessageW(hwnd, LVM_GETHEADER, None, None) }.0;
        if from.code == NM_CUSTOMDRAW && header == from.hwndFrom.0 as isize {
            // SAFETY: an NM_CUSTOMDRAW notification carries an NMCUSTOMDRAW
            return draw_header(unsafe { &*(lp.0 as *const NMCUSTOMDRAW) });
        }
    }
    let out = unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
    if msg == WM_SETFONT {
        fit_rows(hwnd);
    }
    out
}

/// Draws a list's header: muted titles on the list's own background, over a line.
fn draw_header(cd: &NMCUSTOMDRAW) -> LRESULT {
    let p = palette();
    let header = cd.hdr.hwndFrom;
    let dpi = dpi_of(header);
    let band = |r: &RECT| {
        paint::fill(cd.hdc, r, p.field);
        paint::fill(cd.hdc, &RECT { top: r.bottom - scale(1, dpi).max(1), ..*r }, p.border);
    };
    let out = match cd.dwDrawStage {
        CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT,
        CDDS_ITEMPREPAINT => {
            band(&cd.rc);
            let mut text = [0u16; 128];
            let mut item = HDITEMW {
                mask: HDI_TEXT | HDI_FORMAT,
                pszText: PWSTR(text.as_mut_ptr()),
                cchTextMax: text.len() as i32,
                ..Default::default()
            };
            let to = LPARAM(&mut item as *mut _ as isize);
            unsafe { SendMessageW(header, HDM_GETITEMW, Some(WPARAM(cd.dwItemSpec)), Some(to)) };
            let len = text.iter().position(|c| *c == 0).unwrap_or(text.len());
            let pad = scale(TEXT_PAD, dpi);
            let r = RECT { left: cd.rc.left + pad, right: cd.rc.right - pad, ..cd.rc };
            line(cd.hdc, header, &mut text[..len], r, p.muted, item.fmt.0);
            CDRF_SKIPDEFAULT
        }
        // the strip after the last title
        CDDS_POSTPAINT => {
            let mut client = RECT::default();
            let mut last = RECT::default();
            unsafe {
                let _ = GetClientRect(header, &mut client);
                let n = SendMessageW(header, HDM_GETITEMCOUNT, None, None).0;
                if n > 0 {
                    let to = LPARAM(&mut last as *mut RECT as isize);
                    SendMessageW(header, HDM_GETITEMRECT, Some(WPARAM(n as usize - 1)), Some(to));
                }
            }
            band(&RECT { left: last.right, ..client });
            CDRF_DODEFAULT
        }
        _ => CDRF_DODEFAULT,
    };
    LRESULT(out as isize)
}

/// Answers a list view's own `NM_CUSTOMDRAW`: its rows, their text under the titles of the
/// columns, in `ink` when it is not the text's own colour. The chosen row lies on a patch of the
/// soft accent like the chosen tab, with or without the focus.
pub fn list_row(cd: &NMLVCUSTOMDRAW, ink: Option<u32>) -> LRESULT {
    let out = match cd.nmcd.dwDrawStage {
        CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT,
        // Windows' theme for the scroll bars also rules the columns below the last row
        CDDS_POSTPAINT => {
            let list = cd.nmcd.hdr.hwndFrom;
            let mut below = RECT::default();
            unsafe {
                let _ = GetClientRect(list, &mut below);
            }
            let ask =
                |msg: u32, wp: usize, lp: isize| unsafe { SendMessageW(list, msg, Some(WPARAM(wp)), Some(LPARAM(lp))) }.0;
            let mut above = RECT { left: LVIR_BOUNDS as i32, ..Default::default() };
            let rows = ask(LVM_GETITEMCOUNT, 0, 0);
            if rows > 0 {
                ask(LVM_GETITEMRECT, rows as usize - 1, &mut above as *mut RECT as isize);
            } else {
                let header = HWND(ask(LVM_GETHEADER, 0, 0) as *mut _);
                unsafe {
                    let _ = GetClientRect(header, &mut above);
                }
            }
            paint::fill(cd.nmcd.hdc, &RECT { top: above.bottom, ..below }, palette().field);
            CDRF_DODEFAULT
        }
        CDDS_ITEMPREPAINT => {
            paint_row(cd.nmcd.hdr.hwndFrom, cd.nmcd.hdc, cd.nmcd.dwItemSpec, ink.unwrap_or(palette().text));
            CDRF_SKIPDEFAULT
        }
        _ => CDRF_DODEFAULT,
    };
    LRESULT(out as isize)
}

fn paint_row(list: HWND, hdc: HDC, row: usize, ink: u32) {
    let p = palette();
    let dpi = dpi_of(list);
    let ask = |msg: u32, wp: usize, lp: isize| unsafe { SendMessageW(list, msg, Some(WPARAM(wp)), Some(LPARAM(lp))) }.0;
    let mut r = RECT { left: LVIR_BOUNDS as i32, ..Default::default() };
    ask(LVM_GETITEMRECT, row, &mut r as *mut RECT as isize);
    paint::fill(hdc, &r, p.field);
    // asked for: `CDIS_SELECTED` is set for every row of a list that always shows its selection
    if ask(LVM_GETITEMSTATE, row, LVIS_SELECTED.0 as isize) != 0 {
        let fill = p.accent_soft;
        paint::rounded(hdc, &r, scale(ROW_RADIUS, dpi), Ink { under: p.field, fill, line: fill, width: 0 });
    }
    let header = HWND(ask(LVM_GETHEADER, 0, 0) as *mut _);
    let columns = unsafe { SendMessageW(header, HDM_GETITEMCOUNT, None, None) }.0.max(0) as usize;
    let pad = scale(TEXT_PAD, dpi);
    for column in 0..columns {
        let (mut title, mut format) = (RECT::default(), HDITEMW { mask: HDI_FORMAT, ..Default::default() });
        let mut text = [0u16; 512];
        let mut item = LVITEMW {
            iSubItem: column as i32,
            pszText: PWSTR(text.as_mut_ptr()),
            cchTextMax: text.len() as i32,
            ..Default::default()
        };
        let len = ask(LVM_GETITEMTEXTW, row, &mut item as *mut LVITEMW as isize);
        // a list may answer with a text of its own instead of filling the buffer
        let len = if item.pszText.0 == text.as_mut_ptr() { len.clamp(0, text.len() as isize - 1) } else { 0 };
        unsafe {
            let index = Some(WPARAM(column));
            SendMessageW(header, HDM_GETITEMRECT, index, Some(LPARAM(&mut title as *mut RECT as isize)));
            SendMessageW(header, HDM_GETITEMW, index, Some(LPARAM(&mut format as *mut HDITEMW as isize)));
        }
        // a header starts where its list does, scrolled sideways along with it
        let cell = RECT { left: r.left + title.left + pad, right: r.left + title.right - pad, ..r };
        line(hdc, list, &mut text[..len as usize], cell, ink, format.fmt.0);
    }
}

/// Draws a progress bar as a rail like a slider's, filled with the accent.
pub fn progress(bar: HWND) {
    unsafe {
        // the control gives itself a sunken edge
        let ex = GetWindowLongW(bar, GWL_EXSTYLE);
        SetWindowLongW(bar, GWL_EXSTYLE, ex & !(WS_EX_STATICEDGE.0 as i32));
        resize_frame(bar);
        let _ = SetWindowSubclass(bar, Some(progress_proc), 6, 0);
    }
}

unsafe extern "system" fn progress_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => paint_whole(hwnd, |hdc, client| paint_progress(hwnd, hdc, client)),
        _ => {
            let out = unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
            if matches!(msg, PBM_SETPOS | PBM_DELTAPOS | PBM_SETRANGE32) {
                repaint(hwnd);
            }
            out
        }
    }
}

fn paint_progress(bar: HWND, hdc: HDC, client: &RECT) {
    let p = palette();
    let (low, high, at) = unsafe {
        (
            SendMessageW(bar, PBM_GETRANGE, Some(WPARAM(1)), None).0 as i32,
            SendMessageW(bar, PBM_GETRANGE, Some(WPARAM(0)), None).0 as i32,
            SendMessageW(bar, PBM_GETPOS, None, None).0 as i32,
        )
    };
    let h = scale(6, dpi_of(bar)).min(client.bottom);
    let top = (client.bottom - h) / 2;
    let rail = RECT { top, bottom: top + h, ..*client };
    paint::fill(hdc, client, p.window);
    let pill = |c: u32| paint::rounded(hdc, &rail, h, Ink { under: p.window, fill: c, line: c, width: 0 });
    pill(p.track);
    if high > low {
        let done = i64::from(at.clamp(low, high) - low) * i64::from(rail.right) / i64::from(high - low);
        paint::between(hdc, &rail, 0, done as i32, || pill(p.accent));
    }
}

/// A colour on show: a field filled with it. Answers the `WM_DRAWITEM` of a `SS_OWNERDRAW` label.
pub fn draw_swatch(d: &DRAWITEMSTRUCT, colour: u32) -> LRESULT {
    let p = palette();
    let dpi = dpi_of(d.hwndItem);
    let ink = Ink { under: p.window, fill: colour, line: p.border, width: scale(1, dpi).max(1) };
    paint::rounded(d.hDC, &d.rcItem, scale(RADIUS, dpi), ink);
    LRESULT(1)
}

#[cfg(test)]
mod tests {
    use super::super::controls::{self, Builder};
    use super::super::surface::{Host, SCRIBBLE};
    use super::super::theme::Role;
    use super::*;
    use windows::Win32::UI::Controls::PBM_SETPOS;
    use windows::Win32::UI::WindowsAndMessaging::{SetWindowTextW, WM_NCPAINT};

    /// A control the program paints covers all of itself whenever it paints, however little was
    /// asked for: nothing of an earlier state can stay on the screen.
    #[test]
    fn a_painted_control_leaves_nothing_of_what_was_there() {
        let host = Host::new(400, 240);
        let b = Builder::new(host.0, 96, true);
        let combo = b.combo(8, 8, 200, 100, 1).expect("combo");
        controls::set_items(combo, &["first", "second"], 1);
        let slider = b.slider(16, 40, 200, 2).expect("slider");
        controls::trackbar_init(slider, -100, 100, 10);
        let tabs = b.tabs(["one", "two"].into_iter(), 80, 200, 3).expect("tabs");
        let bar = b.progress(16, 130, 200).expect("progress");
        host.settle();
        for (name, control) in [("combo", combo), ("slider", slider), ("tabs", tabs), ("progress", bar)] {
            host.repaint(control);
            let clean = host.read(control);
            assert_eq!(clean.count(SCRIBBLE), 0, "{name}");
            host.scribble(control);
            assert_eq!(host.read(control).count(SCRIBBLE), clean.at.len(), "{name}");
            host.touch(control);
            assert!(host.read(control) == clean, "{name}: {} pixels stayed", host.read(control).count(SCRIBBLE));
        }
    }

    /// The strip between a field's edge and its contents is all the frame's: it has the palette's
    /// outline and nothing the control or an earlier paint left there.
    #[test]
    fn a_frame_covers_the_strip_around_the_contents() {
        let host = Host::new(400, 300);
        let b = Builder::new(host.0, 96, true);
        let line = b.edit(8, 8, 120, 1, false).expect("edit");
        let page = b.page(2).expect("page");
        let list = b.list(0, 8, 160, 200, 100, 3).expect("list");
        host.settle();
        let p = palette();
        for (name, control, kind) in [("line", line, LINE), ("page", page, PAGE), ("list", list, LIST)] {
            host.scribble(control);
            unsafe { SendMessageW(control, WM_NCPAINT, Some(WPARAM(1)), None) };
            let seen = host.read(control);
            let (w, h) = (seen.width as i32, (seen.at.len() / seen.width) as i32);
            let hole = inside(control, kind, RECT { left: 0, top: 0, right: w, bottom: h });
            assert!(hole.left > 0 && hole.top > 0 && hole.right < w && hole.bottom < h, "{name}: {hole:?}");
            for y in 0..h {
                for x in 0..w {
                    let within = (hole.left..hole.right).contains(&x) && (hole.top..hole.bottom).contains(&y);
                    let c = seen.at[(y * w + x) as usize];
                    assert!(within || c != SCRIBBLE, "{name}: ({x}, {y}) stayed");
                }
            }
            // the outline in the middle of each side, the window at the corners
            for (x, y) in [(w / 2, 0), (w / 2, h - 1), (0, h / 2), (w - 1, h / 2)] {
                assert_eq!(seen.at[(y * w + x) as usize], p.border, "{name}: outline at ({x}, {y})");
            }
            assert_eq!(seen.at[0], p.window, "{name}: the corner is not round");
        }
    }

    /// Fields, closed drop-down lists and buttons are exactly as tall as each other at every DPI,
    /// whatever font height Windows gives them.
    #[test]
    fn what_stands_in_a_row_is_one_height() {
        for dpi in [96, 120, 144, 192] {
            let host = Host::new(400, 300);
            let b = Builder::new(host.0, dpi, true);
            let combo = b.combo(8, 8, 80, 100, 1).expect("combo");
            let edit = b.edit(8, 40, 80, 2, false).expect("edit");
            let button = b.button("x", 8, 72, 80, 3).expect("button");
            for (name, control) in [("combo", combo), ("edit", edit), ("button", button)] {
                let mut r = RECT::default();
                unsafe { GetWindowRect(control, &mut r) }.expect("rectangle");
                assert_eq!(r.bottom - r.top, scale(CONTROL_H, dpi), "{name} at {dpi} DPI");
            }
        }
    }

    /// The text of a label, a field and a closed drop-down list in one row stands on one line.
    #[test]
    fn the_texts_of_a_row_stand_on_one_line() {
        let host = Host::new(400, 60);
        let b = Builder::new(host.0, 96, true);
        let label = b.label("HHH", 8, 8, 60).expect("label");
        let edit = b.edit(80, 8, 80, 1, false).expect("edit");
        unsafe { SetWindowTextW(edit, w!("HHH")) }.expect("text");
        let combo = b.combo(180, 8, 80, 100, 2).expect("combo");
        controls::set_items(combo, &["HHH"], 0);
        host.settle();
        let line_of = |control: HWND| {
            host.repaint(control);
            host.settle();
            let rows = host.read(control).rows(palette().text);
            assert!(!rows.is_empty(), "no text drawn");
            let mut r = RECT::default();
            unsafe { GetWindowRect(control, &mut r) }.expect("rectangle");
            (r.top + rows[0] as i32, r.top + rows[rows.len() - 1] as i32)
        };
        let lines = [line_of(label), line_of(edit), line_of(combo)];
        for line in lines {
            let off = (line.0 - lines[0].0).abs().max((line.1 - lines[0].1).abs());
            assert!(off <= 1, "label, field, list: {lines:?}");
        }
    }

    /// The accent covers the part of a progress bar that is done.
    #[test]
    fn a_progress_bar_is_filled_as_far_as_it_has_come() {
        let host = Host::new(400, 60);
        let b = Builder::new(host.0, 96, true);
        let bar = b.progress(8, 8, 200).expect("progress");
        for (at, end) in [(0, 0), (25, 50), (50, 100), (100, 200)] {
            unsafe { SendMessageW(bar, PBM_SETPOS, Some(WPARAM(at)), None) };
            host.settle();
            let filled = host.read(bar).columns(palette().accent);
            let last = filled.last().map_or(0, |x| x + 1);
            assert!(last.abs_diff(end) <= 1, "at {at} %: filled up to {last}, not {end}");
        }
    }

    /// Roles are kept with the control.
    #[test]
    fn a_note_is_quieter_than_a_label() {
        let host = Host::new(400, 60);
        let b = Builder::new(host.0, 96, true);
        let note = b.heading("HHH", 8, 8, 60).expect("label");
        host.settle();
        host.repaint(note);
        assert!(host.read(note).count(palette().text) > 0);
        theme::set_role(note, Role::Muted);
        host.repaint(note);
        let seen = host.read(note);
        assert!(seen.count(palette().muted) > 0 && seen.count(palette().text) == 0);
    }
}

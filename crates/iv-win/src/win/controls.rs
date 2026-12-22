//! Small helpers over standard Win32 controls: creation at a DPI scale with the system font,
//! text, check boxes, trackbars and tab titles.
//!
//! The windows make their controls with [`Builder`], one kind of control per method, so that a
//! field, a button or a hint has one size and one look wherever it is.

use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateFontIndirectW, DeleteObject, HFONT};
use windows::Win32::System::SystemServices::{SS_CENTERIMAGE, SS_NOPREFIX, SS_RIGHT, STATIC_STYLES};
use windows::Win32::UI::Controls::{
    BST_CHECKED, EM_SETLIMITTEXT, ICC_BAR_CLASSES, ICC_LISTVIEW_CLASSES, ICC_STANDARD_CLASSES, ICC_TAB_CLASSES,
    INITCOMMONCONTROLSEX, InitCommonControlsEx, LVM_SETEXTENDEDLISTVIEWSTYLE, LVS_EX_DOUBLEBUFFER,
    LVS_EX_FULLROWSELECT, LVS_NOSORTHEADER, LVS_REPORT, LVS_SINGLESEL, PROGRESS_CLASSW, SetWindowTheme,
    TBM_SETPAGESIZE, TBM_SETPOS, TBM_SETRANGEMAX, TBM_SETRANGEMIN, TBS_NOTICKS, TCIF_TEXT, TCITEMW, TCM_GETITEMRECT,
    TCM_INSERTITEMW, TCM_SETITEMSIZE, TCM_SETITEMW, TRACKBAR_CLASSW, WC_LISTVIEWW, WC_TABCONTROLW,
};
use windows::Win32::UI::HiDpi::SystemParametersInfoForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, PWSTR, Result, w};

use super::theme::Role;
use super::{fields, theme, wide};

pub fn init_common_controls() {
    let icc = INITCOMMONCONTROLSEX {
        dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_BAR_CLASSES | ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES | ICC_TAB_CLASSES,
    };
    unsafe {
        let _ = InitCommonControlsEx(&icc);
    }
}

/// The system's message font (what dialogs use) at `dpi`.
pub fn message_font(dpi: u32) -> HFONT {
    let mut m = NONCLIENTMETRICSW { cbSize: size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
    unsafe {
        let ok = SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            m.cbSize,
            Some((&mut m as *mut NONCLIENTMETRICSW).cast()),
            0,
            dpi,
        );
        if ok.is_err() {
            return HFONT::default();
        }
        CreateFontIndirectW(&m.lfMessageFont)
    }
}

/// The space between a window's edge and what is in it, in 96-DPI units: the same in every window.
pub const MARGIN: i32 = 16;
/// The height of buttons, edit fields and closed drop-down lists: the same everywhere, so what
/// stands in a row lines up.
pub const CONTROL_H: i32 = 26;
/// From one row of controls to the next.
pub const ROW_H: i32 = 34;
/// A line of text beside or under a control.
pub const LINE_H: i32 = 18;
/// How far below the top of a control its label starts, so that both stand on one line.
pub const LABEL_DY: i32 = (CONTROL_H - LINE_H) / 2;

/// A line of text stands in the middle of its height, as the text in a field or a button does: a
/// label's own place for it is the top.
const TEXT: u32 = SS_NOPREFIX.0 | SS_CENTERIMAGE.0;

/// `v` in 96-DPI units at `dpi`.
pub fn scale(v: i32, dpi: u32) -> i32 {
    v * dpi as i32 / 96
}

/// Lays out controls in 96-DPI units on a window at `dpi`, remembering each control's 96-DPI
/// rectangle so the window can be laid out again when its DPI changes ([`Layout`]).
pub struct Builder {
    pub parent: HWND,
    pub dpi: u32,
    pub font: HFONT,
    /// Whether the controls take the viewer's look (not in high contrast mode, see
    /// [`theme::enabled`]).
    themed: bool,
    placed: RefCell<Vec<(HWND, [i32; 4])>>,
}

impl Builder {
    /// Controls for `parent` at `dpi`, in the system message font at that DPI.
    pub fn new(parent: HWND, dpi: u32, themed: bool) -> Self {
        Self { parent, dpi, font: message_font(dpi), themed, placed: RefCell::new(Vec::new()) }
    }

    pub fn px(&self, v: i32) -> i32 {
        scale(v, self.dpi)
    }

    /// Everything added so far, for laying it out again later.
    pub fn finish(self) -> Layout {
        Layout { items: self.placed.into_inner(), font: Cell::new(self.font) }
    }

    /// A child control at (x, y, w, h) in 96-DPI units.
    #[allow(clippy::too_many_arguments)]
    pub fn add(&self, class: PCWSTR, text: &str, style: u32, x: i32, y: i32, w: i32, h: i32, id: i32) -> Result<HWND> {
        let text = wide(text);
        let style = WINDOW_STYLE(style) | WS_CHILD | WS_VISIBLE;
        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                PCWSTR(text.as_ptr()),
                style,
                self.px(x),
                self.px(y),
                self.px(w),
                self.px(h),
                Some(self.parent),
                Some(HMENU(id as isize as *mut _)),
                None,
                None,
            )?;
            SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(self.font.0 as usize)), Some(LPARAM(1)));
            self.placed.borrow_mut().push((hwnd, [x, y, w, h]));
            Ok(hwnd)
        }
    }

    /// The name of the control whose row starts at `y`.
    pub fn label(&self, text: &str, x: i32, y: i32, w: i32) -> Result<HWND> {
        self.add(w!("STATIC"), text, TEXT, x, y + LABEL_DY, w, LINE_H, 0)
    }

    /// The name of what follows below it.
    pub fn heading(&self, text: &str, x: i32, y: i32, w: i32) -> Result<HWND> {
        self.add(w!("STATIC"), text, TEXT, x, y, w, LINE_H, 0)
    }

    /// A line that explains or adds to what is beside or above it, a step quieter; `cut` says
    /// what becomes of one too long (`SS_ENDELLIPSIS` and its like).
    pub fn note(&self, text: &str, cut: STATIC_STYLES, x: i32, y: i32, w: i32) -> Result<HWND> {
        self.quiet(text, cut.0, x, y, w)
    }

    /// The value a slider stands at, beside its name.
    pub fn value(&self, x: i32, y: i32, w: i32) -> Result<HWND> {
        self.quiet("", SS_RIGHT.0, x, y, w)
    }

    fn quiet(&self, text: &str, style: u32, x: i32, y: i32, w: i32) -> Result<HWND> {
        let h = self.add(w!("STATIC"), text, TEXT | style, x, y, w, LINE_H, 0)?;
        theme::set_role(h, Role::Muted);
        Ok(h)
    }

    /// A line across the window between two parts of it (nothing in high contrast mode).
    pub fn divider(&self, y: i32, w: i32) -> Result<HWND> {
        let h = self.add(w!("STATIC"), "", SS_NOPREFIX.0, 0, y, w, 1, 0)?;
        theme::set_role(h, Role::Line);
        Ok(h)
    }

    /// A single-line edit field, for digits only when `number`.
    pub fn edit(&self, x: i32, y: i32, w: i32, id: i32, number: bool) -> Result<HWND> {
        let mut style = ES_AUTOHSCROLL as u32 | WS_TABSTOP.0;
        if number {
            style |= ES_NUMBER as u32;
        }
        if !self.themed {
            style |= WS_BORDER.0;
        }
        let h = self.add(w!("EDIT"), "", style, x, y, w, CONTROL_H, id)?;
        if self.themed {
            fields::line_edit(h);
        }
        Ok(h)
    }

    /// A page of text to read and copy from, wrapped, with a scroll bar when it is longer than
    /// the field ([`fields::fit_scroll_bar`]).
    pub fn page(&self, id: i32) -> Result<HWND> {
        let kind = ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL | ES_NOHIDESEL;
        let mut style = kind as u32 | WS_VSCROLL.0 | WS_TABSTOP.0;
        if !self.themed {
            style |= WS_BORDER.0;
        }
        let h = self.add(w!("EDIT"), "", style, 0, 0, 100, 100, id)?;
        unsafe {
            SendMessageW(h, EM_SETLIMITTEXT, Some(WPARAM(0)), None);
        }
        if self.themed {
            fields::page_edit(h);
        }
        Ok(h)
    }

    pub fn check(&self, text: &str, x: i32, y: i32, w: i32, id: i32) -> Result<HWND> {
        self.add(w!("BUTTON"), text, BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0, x, y, w, CONTROL_H, id)
    }

    pub fn button(&self, text: &str, x: i32, y: i32, w: i32, id: i32) -> Result<HWND> {
        self.add(w!("BUTTON"), text, BS_PUSHBUTTON as u32 | WS_TABSTOP.0, x, y, w, CONTROL_H, id)
    }

    /// The button of what the window is for: one in a window. The one Enter presses when its id
    /// is the dialog manager's OK.
    pub fn primary(&self, text: &str, x: i32, y: i32, w: i32, id: i32) -> Result<HWND> {
        let kind = if id == IDOK.0 { BS_DEFPUSHBUTTON } else { BS_PUSHBUTTON };
        let h = self.add(w!("BUTTON"), text, kind as u32 | WS_TABSTOP.0, x, y, w, CONTROL_H, id)?;
        theme::set_role(h, Role::Primary);
        Ok(h)
    }

    /// A drop-down list, `open` high with its rows showing.
    pub fn combo(&self, x: i32, y: i32, w: i32, open: i32, id: i32) -> Result<HWND> {
        let mut style = CBS_DROPDOWNLIST as u32 | WS_TABSTOP.0 | WS_VSCROLL.0;
        if self.themed {
            style |= fields::COMBO_STYLE as u32;
        }
        let h = self.add(w!("COMBOBOX"), "", style, x, y, w, open, id)?;
        if self.themed {
            fields::combo(h, self.dpi);
        }
        Ok(h)
    }

    /// A slider from `x` to `x + w`, where its rail starts and ends ([`RAIL_INSET`]): in the
    /// middle of the row that starts at `y`.
    pub fn slider(&self, x: i32, y: i32, w: i32, id: i32) -> Result<HWND> {
        let (x, w) = (x - RAIL_INSET, w + 2 * RAIL_INSET);
        let h = self.add(TRACKBAR_CLASSW, "", TBS_NOTICKS | WS_TABSTOP.0, x, y, w, CONTROL_H, id)?;
        if self.themed {
            theme::slider(h);
        }
        Ok(h)
    }

    /// A strip of tab titles, as tall as they are.
    pub fn tabs<'a>(&self, titles: impl Iterator<Item = &'a str>, y: i32, w: i32, id: i32) -> Result<HWND> {
        let style = WS_TABSTOP.0 | WS_CLIPSIBLINGS.0;
        let tabs = self.add(WC_TABCONTROLW, "", style, MARGIN, y, w, TABS_H, id)?;
        for (i, title) in titles.enumerate() {
            tab_title(tabs, i, title, TCM_INSERTITEMW);
        }
        if self.themed {
            theme::tab_strip(tabs);
        }
        fit_tabs(tabs, self.dpi);
        Ok(tabs)
    }

    /// A list of whole rows in columns, one of which can be chosen; `style` adds to that.
    pub fn list(&self, style: u32, x: i32, y: i32, w: i32, h: i32, id: i32) -> Result<HWND> {
        let mut style = style | LVS_REPORT | LVS_SINGLESEL | LVS_NOSORTHEADER | WS_TABSTOP.0;
        if !self.themed {
            style |= WS_BORDER.0;
        }
        let list = self.add(WC_LISTVIEWW, "", style, x, y, w, h, id)?;
        let ex = (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as usize;
        unsafe {
            SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, Some(WPARAM(ex)), Some(LPARAM(ex as isize)));
        }
        if self.themed {
            fields::list_view(list);
        }
        Ok(list)
    }

    pub fn progress(&self, x: i32, y: i32, w: i32) -> Result<HWND> {
        let bar = self.add(PROGRESS_CLASSW, "", 0, x, y, w, 12, 0)?;
        if self.themed {
            // the classic bar: the themed one animates every step of its own look
            unsafe {
                let _ = SetWindowTheme(bar, w!(""), w!(""));
            }
            fields::progress(bar);
        }
        Ok(bar)
    }
}

/// How far a slider's rail starts from the edge of its control, in 96-DPI units. With this the
/// thumb is drawn, at either end of the rail, over the one the control itself has there (what a
/// press takes hold of).
pub const RAIL_INSET: i32 = 4;
/// The height of a strip of tab titles: the titles, a gap and the line under them.
pub const TABS_H: i32 = CONTROL_H + 6;

fn tab_title(tabs: HWND, index: usize, title: &str, msg: u32) {
    let mut text = wide(title);
    let item = TCITEMW { mask: TCIF_TEXT, pszText: PWSTR(text.as_mut_ptr()), ..Default::default() };
    unsafe {
        SendMessageW(tabs, msg, Some(WPARAM(index)), Some(LPARAM(&item as *const TCITEMW as isize)));
    }
}

/// Renames tab `index`.
pub fn set_tab_title(tabs: HWND, index: usize, title: &str) {
    tab_title(tabs, index, title, TCM_SETITEMW);
}

/// Makes a tab control exactly as tall at `dpi` as its row of titles and the line under it, so
/// none of its empty body shows. Its titles follow the font, and so the DPI.
pub fn fit_tabs(tabs: HWND, dpi: u32) {
    unsafe {
        let size = LPARAM((scale(CONTROL_H, dpi) << 16) as isize);
        SendMessageW(tabs, TCM_SETITEMSIZE, None, Some(size));
        let mut item = RECT::default();
        SendMessageW(tabs, TCM_GETITEMRECT, Some(WPARAM(0)), Some(LPARAM(&mut item as *mut RECT as isize)));
        let mut r = RECT::default();
        let _ = GetWindowRect(tabs, &mut r);
        let _ = SetWindowPos(
            tabs,
            None,
            0,
            0,
            r.right - r.left,
            scale(TABS_H, dpi).max(item.bottom + 1),
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// Replaces a drop-down list's items with `items`, choosing `selected`.
pub fn set_items(combo: HWND, items: &[&str], selected: usize) {
    unsafe {
        SendMessageW(combo, CB_RESETCONTENT, None, None);
        for item in items {
            let text = wide(item);
            SendMessageW(combo, CB_ADDSTRING, None, Some(LPARAM(text.as_ptr() as isize)));
        }
    }
    select(combo, selected);
}

/// Chooses item `index` of a drop-down list without notifying its parent.
pub fn select(combo: HWND, index: usize) {
    unsafe {
        SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(index)), None);
    }
}

/// The item chosen in a drop-down list.
pub fn selected(combo: HWND) -> Option<usize> {
    usize::try_from(unsafe { SendMessageW(combo, CB_GETCURSEL, None, None).0 }).ok()
}

/// The controls of a tool window with their 96-DPI rectangles, and the font they use.
pub struct Layout {
    items: Vec<(HWND, [i32; 4])>,
    font: Cell<HFONT>,
}

impl Layout {
    /// Handles `WM_DPICHANGED` for `hwnd`: moves it to the rectangle Windows suggests, then
    /// places every control and sets its font at the new DPI (Windows scales neither for plain
    /// windows). Returns the new DPI.
    pub fn dpi_changed(&self, hwnd: HWND, wp: WPARAM, lp: LPARAM) -> u32 {
        let dpi = match ((wp.0 >> 16) & 0xffff) as u32 {
            0 => 96,
            d => d,
        };
        unsafe {
            let r = &*(lp.0 as *const RECT);
            let _ = SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let font = message_font(dpi);
            for (h, rect) in &self.items {
                let [x, y, w, hh] = rect.map(|v| scale(v, dpi));
                let _ = MoveWindow(*h, x, y, w, hh, true);
                SendMessageW(*h, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            }
            let old = self.font.replace(font);
            if !old.is_invalid() {
                let _ = DeleteObject(old.into());
            }
        }
        dpi
    }

    /// Places every control at `dpi` where `stretch` moves its 96-DPI rectangle, all in one
    /// go (for a window that can be resized: `stretch` hands out the room beyond its design).
    pub fn place(&self, dpi: u32, stretch: impl Fn([i32; 4]) -> [i32; 4]) {
        unsafe {
            let Ok(mut batch) = BeginDeferWindowPos(self.items.len() as i32) else { return };
            for (h, rect) in &self.items {
                let [x, y, w, hh] = stretch(*rect).map(|v| scale(v, dpi));
                match DeferWindowPos(batch, *h, None, x, y, w, hh, SWP_NOZORDER | SWP_NOACTIVATE) {
                    Ok(next) => batch = next,
                    // the batch is gone: each control on its own
                    Err(_) => {
                        for (h, rect) in &self.items {
                            let [x, y, w, hh] = stretch(*rect).map(|v| scale(v, dpi));
                            let _ = MoveWindow(*h, x, y, w, hh, true);
                        }
                        return;
                    }
                }
            }
            let _ = EndDeferWindowPos(batch);
        }
    }
}

pub fn set_text(hwnd: HWND, text: &str) {
    let w = wide(text);
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(w.as_ptr()));
    }
}

pub fn text(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// The whole text of a control, however long (a path field: [`text`] stops at 255 characters).
pub fn long_text(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize;
    let mut buf = vec![0u16; len + 1];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..(n.max(0) as usize).min(len)])
}

pub fn enable(hwnd: HWND, on: bool) {
    unsafe {
        let _ = EnableWindow(hwnd, on);
    }
}

pub fn set_checked(hwnd: HWND, on: bool) {
    unsafe {
        SendMessageW(hwnd, BM_SETCHECK, Some(WPARAM(usize::from(on))), None);
    }
}

pub fn checked(hwnd: HWND) -> bool {
    unsafe { SendMessageW(hwnd, BM_GETCHECK, None, None).0 as u32 == BST_CHECKED.0 }
}

pub fn trackbar_init(hwnd: HWND, min: i32, max: i32, page: i32) {
    unsafe {
        SendMessageW(hwnd, TBM_SETRANGEMIN, Some(WPARAM(0)), Some(LPARAM(min as isize)));
        SendMessageW(hwnd, TBM_SETRANGEMAX, Some(WPARAM(1)), Some(LPARAM(max as isize)));
        SendMessageW(hwnd, TBM_SETPAGESIZE, None, Some(LPARAM(page as isize)));
    }
}

/// Moves a trackbar without notifying its parent.
pub fn trackbar_set(hwnd: HWND, pos: i32) {
    unsafe {
        SendMessageW(hwnd, TBM_SETPOS, Some(WPARAM(1)), Some(LPARAM(pos as isize)));
    }
}

pub fn trackbar_get(hwnd: HWND) -> i32 {
    // TBM_GETPOS = WM_USER
    unsafe { SendMessageW(hwnd, WM_USER, None, None).0 as i32 }
}

#[cfg(test)]
mod tests {
    use super::scale;

    #[test]
    fn layout_units_scale_with_dpi() {
        assert_eq!(scale(260, 96), 260);
        assert_eq!(scale(260, 144), 390);
        assert_eq!(scale(26, 192), 52);
        assert_eq!(scale(-10, 120), -12);
    }
}

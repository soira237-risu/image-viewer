//! The file list: a virtual list view (`LVS_OWNERDATA`) that asks for the text of the rows on
//! screen only, its columns, which row is chosen, and the colour of rows whose file failed or
//! was skipped.

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::Controls::{
    CDDS_ITEMPREPAINT, CDDS_PREPAINT, CDRF_DODEFAULT, CDRF_NOTIFYITEMDRAW, LIST_VIEW_ITEM_STATE_FLAGS, LVCF_FMT,
    LVCF_TEXT, LVCF_WIDTH, LVCFMT_LEFT, LVCFMT_RIGHT, LVCOLUMNW, LVIF_TEXT, LVIS_FOCUSED, LVIS_SELECTED, LVITEMW,
    LVM_ENSUREVISIBLE, LVM_GETNEXTITEM, LVM_INSERTCOLUMNW, LVM_SETCOLUMNW, LVM_SETITEMSTATE, LVN_GETDISPINFOW,
    LVN_ITEMCHANGED, LVNI_SELECTED, NM_CUSTOMDRAW, NMHDR, NMLVCUSTOMDRAW, NMLVDISPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, SendMessageW};
use windows::core::PWSTR;

use super::{PREVIEW_DELAY_MS, PREVIEW_TIMER, ROWS, Text, schedule, strings, syncing, themed};
use crate::batch::{self, RowState};
use crate::win::{controls, fields, theme, wide};

pub(super) const COLUMNS: [Text; 3] = [|s| s.batch_col_file, |s| s.batch_col_size, |s| s.batch_col_status];
/// The list's columns: the file takes what the size and status leave.
const SIZE_COLUMN: i32 = 80;
pub(super) const STATUS_COLUMN: i32 = 200;

/// Text of a row whose conversion failed, in the system's colours (`0x00BBGGRR`).
const FAILED: u32 = 192;

/// The widths in pixels at `dpi` of the columns of a list with `room` pixels across: the size and
/// the status at their design widths, the file with the rest.
pub(super) fn column_widths(room: i32, dpi: u32) -> [i32; 3] {
    let (size, status) = (controls::scale(SIZE_COLUMN, dpi), controls::scale(STATUS_COLUMN, dpi));
    [(room - size - status).max(size), size, status]
}

/// Fits the list's columns to its width at `dpi`: to be called whenever that, or whether the list
/// has a scroll bar, may have changed.
pub(super) fn fit_columns(list: HWND, dpi: u32) {
    let mut r = RECT::default();
    unsafe {
        // leaves out the scroll bar
        let _ = GetClientRect(list, &mut r);
    }
    for (i, cx) in column_widths(r.right, dpi).into_iter().enumerate() {
        let col = LVCOLUMNW { mask: LVCF_WIDTH, cx, ..Default::default() };
        unsafe {
            SendMessageW(list, LVM_SETCOLUMNW, Some(WPARAM(i)), Some(LPARAM(&col as *const _ as isize)));
        }
    }
}

/// Titles column `index`: inserts it, or changes it ([`fit_columns`] sets its width).
pub(super) fn set_column(list: HWND, index: usize, title: &str, insert: bool) {
    let mut text = wide(title);
    let col = LVCOLUMNW {
        mask: LVCF_TEXT | LVCF_FMT,
        fmt: if index == 1 { LVCFMT_RIGHT } else { LVCFMT_LEFT },
        pszText: PWSTR(text.as_mut_ptr()),
        ..Default::default()
    };
    let msg = if insert { LVM_INSERTCOLUMNW } else { LVM_SETCOLUMNW };
    unsafe {
        SendMessageW(list, msg, Some(WPARAM(index)), Some(LPARAM(&col as *const _ as isize)));
    }
}

/// The list's chosen row.
pub(super) fn selected_row(list: HWND) -> Option<usize> {
    let from = Some(WPARAM(usize::MAX));
    let found = unsafe { SendMessageW(list, LVM_GETNEXTITEM, from, Some(LPARAM(LVNI_SELECTED as isize))) };
    usize::try_from(found.0).ok()
}

/// Chooses row `index` of the list (`None`: no row).
pub(super) fn select_row(list: HWND, index: Option<usize>) {
    let mask = LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0);
    let none = LVITEMW { stateMask: mask, ..Default::default() };
    unsafe {
        // every row: a virtual list keeps its selection across a new count
        SendMessageW(list, LVM_SETITEMSTATE, Some(WPARAM(usize::MAX)), Some(LPARAM(&none as *const _ as isize)));
        if let Some(index) = index {
            let chosen = LVITEMW { state: mask, ..none };
            SendMessageW(list, LVM_SETITEMSTATE, Some(WPARAM(index)), Some(LPARAM(&chosen as *const _ as isize)));
            SendMessageW(list, LVM_ENSUREVISIBLE, Some(WPARAM(index)), Some(LPARAM(0)));
        }
    }
}

/// The text of the list's cell at (`row`, `column`).
fn cell_text(row: usize, column: i32) -> String {
    let s = strings();
    ROWS.with(|r| {
        let rows = r.borrow();
        let Some(row) = rows.get(row) else { return String::new() };
        match column {
            0 => row.name.clone(),
            1 => row.len.map(batch::bytes_text).unwrap_or_default(),
            _ => batch::state_text(&row.state, s),
        }
    })
}

/// The text colour of row `index` (`0x00BBGGRR`), when it is not the list's own: a failed file
/// stands out, and in the viewer's look a skipped one steps back.
fn row_colour(index: usize) -> Option<u32> {
    let themed = themed();
    ROWS.with(|r| match r.borrow().get(index).map(|row| &row.state) {
        Some(RowState::Failed(_)) => Some(if themed { theme::palette().danger } else { FAILED }),
        Some(RowState::Skipped) if themed => Some(theme::palette().text_dim),
        _ => None,
    })
}

/// Answers the list view's notifications. `None`: not one this window handles.
///
/// # Safety
/// `lp` is the `NMHDR` of a `WM_NOTIFY` from the list view.
pub(super) unsafe fn list_notify(hwnd: HWND, header: &NMHDR, lp: LPARAM) -> Option<LRESULT> {
    match header.code {
        LVN_GETDISPINFOW => {
            // SAFETY: LVN_GETDISPINFOW carries an NMLVDISPINFOW
            let info = unsafe { &mut *(lp.0 as *mut NMLVDISPINFOW) };
            let item = &mut info.item;
            if item.mask.contains(LVIF_TEXT) && !item.pszText.is_null() && item.cchTextMax > 0 {
                let text = cell_text(usize::try_from(item.iItem).unwrap_or(usize::MAX), item.iSubItem);
                let room = item.cchTextMax as usize - 1;
                let chars: Vec<u16> = text.encode_utf16().take(room).collect();
                // SAFETY: the list view's buffer holds `cchTextMax` characters
                unsafe {
                    std::ptr::copy_nonoverlapping(chars.as_ptr(), item.pszText.0, chars.len());
                    *item.pszText.0.add(chars.len()) = 0;
                }
            }
            Some(LRESULT(0))
        }
        LVN_ITEMCHANGED if !syncing() => {
            schedule(hwnd, PREVIEW_TIMER, PREVIEW_DELAY_MS);
            Some(LRESULT(0))
        }
        NM_CUSTOMDRAW => {
            // SAFETY: a list view's NM_CUSTOMDRAW carries an NMLVCUSTOMDRAW
            let cd = unsafe { &mut *(lp.0 as *mut NMLVCUSTOMDRAW) };
            let row = cd.nmcd.dwDrawStage == CDDS_ITEMPREPAINT;
            let ink = if row { row_colour(cd.nmcd.dwItemSpec) } else { None };
            if themed() {
                return Some(fields::list_row(cd, ink));
            }
            if let Some(c) = ink {
                cd.clrText = COLORREF(c);
            }
            let out = if cd.nmcd.dwDrawStage == CDDS_PREPAINT { CDRF_NOTIFYITEMDRAW } else { CDRF_DODEFAULT };
            Some(LRESULT(out as isize))
        }
        _ => None,
    }
}

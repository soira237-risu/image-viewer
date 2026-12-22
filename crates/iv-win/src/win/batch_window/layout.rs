//! Where the controls go: the window's design in 96-DPI units, and how a window larger than the
//! design hands the extra room to the file list and the preview.

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, WINDOW_EX_STYLE, WINDOW_STYLE};

use super::list::fit_columns;
use super::preview::pane_size;
use super::{PREVIEW_DELAY_MS, PREVIEW_TIMER, Window, schedule};
use crate::batch::MAX_EXTRAS;
use crate::win::controls::{self, CONTROL_H, LINE_H, MARGIN, ROW_H};

/// Client size in 96-DPI units.
pub(super) const WIDTH: i32 = 960;
pub(super) const HEIGHT: i32 = 640;
/// Between controls side by side.
pub(super) const GAP: i32 = 8;
/// The left column: the source, the list, the output folder and the progress.
pub(super) const LEFT_W: i32 = 584;
pub(super) const LEFT_LABEL_W: i32 = 116;
pub(super) const LEFT_FIELD_X: i32 = MARGIN + LEFT_LABEL_W + 4;
/// Where the column's check boxes and what else stands on the right of a row start.
pub(super) const LEFT_SECOND_X: i32 = LEFT_FIELD_X + 236;
pub(super) const LEFT_SECOND_W: i32 = MARGIN + LEFT_W - LEFT_SECOND_X;
pub(super) const BROWSE_W: i32 = 88;
pub(super) const BROWSE_X: i32 = MARGIN + LEFT_W - BROWSE_W;
pub(super) const PATH_W: i32 = BROWSE_X - GAP - LEFT_FIELD_X;
pub(super) const SOURCE_Y: i32 = MARGIN;
/// Under a path: a row with a check box or a hint.
pub(super) const UNDER_PATH: i32 = CONTROL_H + 2;
pub(super) const LIST_Y: i32 = SOURCE_Y + UNDER_PATH + CONTROL_H + 6;
pub(super) const LIST_H: i32 = 332;
pub(super) const OUT_Y: i32 = LIST_Y + LIST_H + 12;
/// Under the output folder: what every format has, in two rows (a number with its hint, and a
/// check box beside it).
pub(super) const COMMON_Y: i32 = OUT_Y + UNDER_PATH + CONTROL_H + 6;
pub(super) const PROGRESS_Y: i32 = COMMON_Y + ROW_H + CONTROL_H + 8;
pub(super) const STATUS_Y: i32 = PROGRESS_Y + 14;
/// The right column: the preview and the conversion's options.
pub(super) const RIGHT_X: i32 = MARGIN + LEFT_W + MARGIN;
pub(super) const RIGHT_W: i32 = WIDTH - MARGIN - RIGHT_X;
pub(super) const PREVIEW_Y: i32 = MARGIN;
pub(super) const PREVIEW_H: i32 = 210;
/// The two lines under the preview, and below them the box that makes it show the conversion.
pub(super) const INFO_Y: i32 = PREVIEW_Y + PREVIEW_H + 8;
pub(super) const SHOW_RESULT_Y: i32 = INFO_Y + 2 * (LINE_H + 2);
pub(super) const RIGHT_LABEL_W: i32 = 116;
pub(super) const RIGHT_FIELD_X: i32 = RIGHT_X + RIGHT_LABEL_W + 4;
pub(super) const NUMBER_W: i32 = 56;
/// What follows a number field on its row: a hint, or the lossless box.
pub(super) const AFTER_NUMBER_X: i32 = RIGHT_FIELD_X + NUMBER_W + GAP;
pub(super) const OPTIONS_Y: i32 = SHOW_RESULT_Y + ROW_H;
/// Below the format and the quality come the rows of the format's own options.
pub(super) const SLOTS_Y: i32 = OPTIONS_Y + 2 * ROW_H;
pub(super) const BUTTON_W: i32 = 92;
pub(super) const BUTTONS_Y: i32 = HEIGHT - MARGIN - CONTROL_H;
/// The line above the buttons.
pub(super) const DIVIDER_Y: i32 = BUTTONS_Y - 12;
// both columns end above that line
const _: () =
    assert!(STATUS_Y + LINE_H < DIVIDER_Y && SLOTS_Y + ROW_H * (MAX_EXTRAS as i32 - 1) + CONTROL_H < DIVIDER_Y);

/// Where a control designed at `r` (x, y, width, height in 96-DPI units) goes in a window
/// `extra` units wider and taller than its design. The room is the file list's and the
/// preview's: the left column gets half the width (its paths and lines widen, the Browse
/// buttons move with their ends) and all the height below the source (the list grows, what is
/// under it moves down); the right column moves over by that half and gets the other (lines
/// reaching its edge widen) and the height below the preview's top (the preview grows, the
/// options move down); the buttons keep to the bottom-right corner, under a line across the
/// window.
pub(super) fn stretched(r: [i32; 4], extra: (i32, i32)) -> [i32; 4] {
    let [x, y, w, h] = r;
    let (dx, dy) = (extra.0.max(0), extra.1.max(0));
    let left_dx = dx / 2;
    if y == DIVIDER_Y {
        return [x, y + dy, w + dx, h];
    }
    if y >= BUTTONS_Y {
        return [x + dx, y + dy, w, h];
    }
    if x < RIGHT_X {
        let (x, w) = match () {
            _ if x >= BROWSE_X => (x + left_dx, w),
            // a path field ends beside its Browse button; the other wide ones at the column's edge
            _ if x + w >= BROWSE_X - GAP => (x, w + left_dx),
            _ => (x, w),
        };
        let (y, h) = match () {
            _ if y == LIST_Y => (y, h + dy),
            _ if y > LIST_Y => (y + dy, h),
            _ => (y, h),
        };
        [x, y, w, h]
    } else {
        let w = if x + w >= WIDTH - MARGIN { w + dx - left_dx } else { w };
        let (y, h) = match () {
            _ if y == PREVIEW_Y => (y, h + dy),
            _ => (y + dy, h),
        };
        [x + left_dx, y, w, h]
    }
}

/// Lays the window out for its client area of `client` pixels (no smaller than its design:
/// the extra room goes where [`stretched`] says). The list's file column takes its new width,
/// and a preview pane of a new size is made again once the size has settled.
pub(super) fn arrange(w: &Window, client: (i32, i32)) {
    let dpi = w.dpi.get();
    let unscale = |v: i32| v * 96 / dpi as i32;
    let extra = ((unscale(client.0) - WIDTH).max(0), (unscale(client.1) - HEIGHT).max(0));
    let pane = pane_size(w.preview);
    w.layout.place(dpi, |r| stretched(r, extra));
    fit_columns(w.list, dpi);
    if pane_size(w.preview) != pane {
        schedule(w.hwnd, PREVIEW_TIMER, PREVIEW_DELAY_MS);
    }
}

/// The window's client area in pixels.
pub(super) fn client_size(hwnd: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut r);
    }
    (r.right, r.bottom)
}

/// The outer size, in pixels at `dpi`, of a window of these styles whose client area is the
/// design: the size it opens at, and the smallest it can be dragged to.
pub(super) fn design_window_size(style: WINDOW_STYLE, ex: WINDOW_EX_STYLE, dpi: u32) -> (i32, i32) {
    let mut r = RECT { left: 0, top: 0, right: controls::scale(WIDTH, dpi), bottom: controls::scale(HEIGHT, dpi) };
    unsafe {
        let _ = AdjustWindowRectExForDpi(&mut r, style, false, ex, dpi);
    }
    (r.right - r.left, r.bottom - r.top)
}

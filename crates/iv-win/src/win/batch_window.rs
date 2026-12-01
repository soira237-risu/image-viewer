//! The batch conversion window (Ctrl+B): the folder's images in a list on the left, a preview of
//! the chosen one on the right (as it is, or as the conversion would make it), and the
//! conversion's options, progress and each file's outcome in the list.
//!
//! The window holds the form, the list's rows and the preview picture, and shows what it is
//! told. Listing files, making previews and converting happen in the app, on threads of their
//! own: the window asks for them ([`UiEvent::BatchList`], [`UiEvent::BatchPreview`],
//! [`UiEvent::BatchStart`]) and is told the answers ([`set_files`], [`set_preview`], [`set_row`],
//! [`set_progress`], [`set_status`]). What the fields and rows mean is in [`crate::batch`].
//!
//! Under the format and its quality come rows for the options only that format has (AVIF's
//! speed, bit depth and chroma subsampling, JPEG XL's effort and progressive decoding, PNG's compression):
//! they are made from what the encoder declares ([`show_options`]), not written per format.
//!
//! The list is a virtual list view (`LVS_OWNERDATA`): it asks for the text of the rows on screen
//! only, so a folder of a hundred thousand images costs no more to show than one of ten.

use std::cell::{Cell, RefCell};
use std::path::Path;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BeginPaint, COLOR_BTNFACE, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateSolidBrush,
    DIB_RGB_COLORS, DT_CALCRECT, DT_CENTER, DT_NOPREFIX, DT_WORDBREAK, DeleteObject, DrawTextW, EndPaint, FillRect,
    FrameRect, GetSysColor, GetSysColorBrush, HALFTONE, HBRUSH, HGDIOBJ, InvalidateRect, PAINTSTRUCT, SRCCOPY,
    SelectObject, SetBkMode, SetBrushOrgEx, SetStretchBltMode, SetTextColor, StretchDIBits, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::{SS_ENDELLIPSIS, SS_NOPREFIX};
use windows::Win32::UI::Controls::{
    CDDS_ITEMPREPAINT, CDDS_PREPAINT, CDRF_DODEFAULT, CDRF_NOTIFYITEMDRAW, LIST_VIEW_ITEM_STATE_FLAGS, LVCF_FMT,
    LVCF_TEXT, LVCF_WIDTH, LVCFMT_LEFT, LVCFMT_RIGHT, LVCOLUMNW, LVIF_TEXT, LVIS_FOCUSED, LVIS_SELECTED, LVITEMW,
    LVM_ENSUREVISIBLE, LVM_GETNEXTITEM, LVM_INSERTCOLUMNW, LVM_REDRAWITEMS, LVM_SETCOLUMNW,
    LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETITEMCOUNT, LVM_SETITEMSTATE, LVN_GETDISPINFOW, LVN_ITEMCHANGED, LVNI_SELECTED,
    LVS_EX_DOUBLEBUFFER, LVS_EX_FULLROWSELECT, LVS_NOSORTHEADER, LVS_OWNERDATA, LVS_REPORT, LVS_SHOWSELALWAYS,
    LVS_SINGLESEL, NM_CUSTOMDRAW, NMHDR, NMLVCUSTOMDRAW, NMLVDISPINFOW, PBM_SETBARCOLOR, PBM_SETBKCOLOR, PBM_SETPOS,
    PBM_SETRANGE32, PROGRESS_CLASSW, SetWindowTheme, WC_LISTVIEWW,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, PWSTR, w};

use iv_codec::encode::{OptionKind, OptionSpec};
use iv_core::FormatId;
use iv_pipeline::batch::{Found, Preview};

use super::controls::{self, Builder};
use super::theme;
use super::{UiEvent, dialogs, post_ui, wide};
use crate::batch::{self, Form, FormatChoice, MAX_EXTRAS, OptionText, Row, RowState};
use crate::i18n::{Strings, fill};

const ID_SOURCE: i32 = 100;
const ID_BROWSE_SOURCE: i32 = 101;
const ID_OUT: i32 = 102;
const ID_BROWSE_OUT: i32 = 103;
const ID_RECURSIVE: i32 = 104;
const ID_KEEP_TREE: i32 = 105;
const ID_FORMAT: i32 = 106;
const ID_QUALITY: i32 = 107;
const ID_LOSSLESS: i32 = 108;
const ID_MAX_SIDE: i32 = 109;
const ID_JOBS: i32 = 110;
const ID_KEEP_METADATA: i32 = 111;
const ID_OVERWRITE: i32 = 112;
const ID_STOP: i32 = 113;
const ID_LIST: i32 = 114;
const ID_SHOW_RESULT: i32 = 115;
/// The rows of the format's own options: row `i` has the ids `ID_SLOT + 3 * i` (its number
/// field), `+ 1` (its list of choices) and `+ 2` (its check box).
const ID_SLOT: i32 = 120;
/// The dialog manager's OK (Enter), which is the Start button, and Cancel (Esc), the Close button.
const ID_START: i32 = 1;
const ID_CLOSE: i32 = 2;

/// Lists the files a moment after the source was last typed in, not at every letter.
const LIST_TIMER: usize = 1;
const LIST_DELAY_MS: u32 = 500;
/// Makes the preview a moment after the choice or an option last changed.
const PREVIEW_TIMER: usize = 2;
const PREVIEW_DELAY_MS: u32 = 200;

/// Client size in 96-DPI units.
const WIDTH: i32 = 960;
const HEIGHT: i32 = 620;
const MARGIN: i32 = 16;
/// The left column: the source, the list, the output folder and the progress.
const LEFT_W: i32 = 584;
const LEFT_LABEL_W: i32 = 116;
const LEFT_FIELD_X: i32 = MARGIN + LEFT_LABEL_W + 4;
const BROWSE_W: i32 = 88;
const BROWSE_X: i32 = MARGIN + LEFT_W - BROWSE_W;
const PATH_W: i32 = BROWSE_X - 6 - LEFT_FIELD_X;
const LIST_Y: i32 = 74;
const LIST_H: i32 = 330;
const OUT_Y: i32 = 412;
/// Under the output folder: what every format has, in two rows (a number with its hint, and a
/// check box beside it).
const COMMON_Y: i32 = 468;
const COMMON_CHECK_X: i32 = LEFT_FIELD_X + NUMBER_W + 8 + 152;
const PROGRESS_Y: i32 = 532;
/// The list's columns: the file takes what the size and status leave.
const SIZE_COLUMN: i32 = 80;
const STATUS_COLUMN: i32 = 200;
/// The right column: the preview and the conversion's options.
const RIGHT_X: i32 = MARGIN + LEFT_W + 16;
const RIGHT_W: i32 = WIDTH - MARGIN - RIGHT_X;
const PREVIEW_Y: i32 = 16;
const PREVIEW_H: i32 = 204;
/// The two lines under the preview, and below them the box that makes it show the conversion.
const INFO_Y: i32 = PREVIEW_Y + PREVIEW_H + 8;
const RIGHT_LABEL_W: i32 = 116;
const RIGHT_FIELD_X: i32 = RIGHT_X + RIGHT_LABEL_W + 4;
const NUMBER_W: i32 = 56;
/// What follows a number field on its row: a hint, or the lossless box.
const AFTER_NUMBER_X: i32 = RIGHT_FIELD_X + NUMBER_W + 8;
const OPTIONS_Y: i32 = 304;
/// Below the format and the quality come the rows of the format's own options, 32 each.
const SLOTS_Y: i32 = OPTIONS_Y + 64;
const BUTTON_W: i32 = 92;
const BUTTONS_Y: i32 = HEIGHT - 26 - 12;
// the list ends above the output folder, and both columns end above the buttons
const _: () = assert!(
    LIST_Y + LIST_H + 8 <= OUT_Y
        && OUT_Y + 28 + 22 + 6 <= COMMON_Y
        && COMMON_Y + 30 + 24 + 8 <= PROGRESS_Y
        && PROGRESS_Y + 20 + 18 + 8 <= BUTTONS_Y
        && INFO_Y + 44 + 22 + 8 <= OPTIONS_Y
        && SLOTS_Y + 32 * MAX_EXTRAS as i32 <= BUTTONS_Y
);

/// Text of a row whose conversion failed, in the dark look and in the system's colours
/// (`0x00BBGGRR`).
const FAILED_DARK: u32 = 240 | 128 << 8 | 120 << 16;
const FAILED_LIGHT: u32 = 192;

/// A label in the current language, so controls can be relabelled when it changes.
type Text = fn(&Strings) -> &'static str;

const COLUMNS: [Text; 3] = [|s| s.batch_col_file, |s| s.batch_col_size, |s| s.batch_col_status];

/// What the window starts on when it opens.
pub struct Start {
    /// The folder (or archive) being viewed; empty when nothing is open.
    pub source: String,
    pub out_dir: String,
    /// The save quality in use, for the first time the window opens.
    pub quality: u8,
}

/// A row for an option only some formats have: a label with a number field and a hint, a label
/// with a list of choices, or a check box. Which of them shows depends on the option
/// ([`show_options`]).
#[derive(Clone, Copy)]
struct Slot {
    label: HWND,
    number: HWND,
    hint: HWND,
    combo: HWND,
    check: HWND,
}

impl Slot {
    /// What the row holds for `spec`, as [`Form::options`] takes it.
    fn value(&self, spec: &OptionSpec) -> String {
        match spec.kind {
            OptionKind::Int { .. } => controls::text(self.number),
            OptionKind::Bool { .. } => controls::checked(self.check).to_string(),
            OptionKind::Choice { values, .. } => {
                selected(self.combo).and_then(|i| values.get(i)).copied().unwrap_or_default().to_string()
            }
        }
    }
}

struct Window {
    hwnd: HWND,
    source: HWND,
    out: HWND,
    recursive: HWND,
    keep_tree: HWND,
    summary: HWND,
    list: HWND,
    preview: HWND,
    info: [HWND; 2],
    show_result: HWND,
    format: HWND,
    quality: HWND,
    lossless: HWND,
    /// The rows of the chosen format's own options, under the quality.
    slots: Vec<Slot>,
    /// The format (its place in `choices`) whose options the rows show.
    shown: Cell<Option<usize>>,
    /// What the rows held for each format's options when another format was chosen: it comes
    /// back with the format.
    kept: RefCell<Vec<(FormatId, &'static str, String)>>,
    max_side: HWND,
    jobs: HWND,
    keep_metadata: HWND,
    overwrite: HWND,
    progress: HWND,
    status: HWND,
    start: HWND,
    stop: HWND,
    /// The formats, in the order the list shows them.
    choices: Vec<FormatChoice>,
    /// Everything that describes the conversion and has no rule of its own in
    /// [`batch::enabled`]: off while one runs.
    form: Vec<HWND>,
    /// Controls showing translated text.
    texts: Vec<(HWND, Text)>,
    /// Every control, for laying the window out again when its size or DPI changes.
    layout: controls::Layout,
    /// The DPI the window is laid out for.
    dpi: Cell<u32>,
}

/// What the preview pane shows: a picture, or a line saying why there is none.
#[derive(Default)]
struct Pane {
    /// Top-down BGRA rows, already on the pane's background colour.
    pixels: Vec<u8>,
    size: (i32, i32),
    message: String,
    /// The font the pane's text is drawn in (set like any control's, by `WM_SETFONT`).
    font: isize,
}

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
    /// Whether the window has the dark look (see [`theme::enabled`]).
    static THEMED: Cell<bool> = const { Cell::new(false) };
    /// A conversion is running: the form is off and Stop is on.
    static RUNNING: Cell<bool> = const { Cell::new(false) };
    /// Set while the window changes its own controls, so the notifications that causes are ignored.
    static SYNCING: Cell<bool> = const { Cell::new(false) };
    /// The language the window is labelled in.
    static STRINGS: Cell<&'static Strings> = const { Cell::new(&crate::i18n::KO) };
    /// The list's rows: the list view asks for the ones on screen.
    static ROWS: RefCell<Vec<Row>> = const { RefCell::new(Vec::new()) };
    static PANE: RefCell<Pane> = RefCell::new(Pane::default());
}

pub fn hwnd() -> Option<HWND> {
    WINDOW.with(|w| w.borrow().as_ref().map(|w| w.hwnd))
}

fn selected(combo: HWND) -> Option<usize> {
    usize::try_from(unsafe { SendMessageW(combo, CB_GETCURSEL, None, None).0 }).ok()
}

/// The list's chosen row.
fn selected_row(list: HWND) -> Option<usize> {
    let from = Some(WPARAM(usize::MAX));
    let found = unsafe { SendMessageW(list, LVM_GETNEXTITEM, from, Some(LPARAM(LVNI_SELECTED as isize))) };
    usize::try_from(found.0).ok()
}

/// The preview pane's size in pixels.
fn pane_size(pane: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    unsafe {
        let _ = GetClientRect(pane, &mut r);
    }
    (r.right.max(1), r.bottom.max(1))
}

/// A picture of `size` scaled to fit `room` without enlarging it: its size on screen.
fn fitted(size: (i32, i32), room: (i32, i32)) -> (i32, i32) {
    let scale = (f64::from(room.0) / f64::from(size.0)).min(f64::from(room.1) / f64::from(size.1)).min(1.0);
    (((f64::from(size.0) * scale) as i32).max(1), ((f64::from(size.1) * scale) as i32).max(1))
}

/// Paints the preview pane: its picture scaled to fit and centred, or its message, in a frame.
fn paint_pane(hwnd: HWND) {
    let themed = THEMED.with(Cell::get);
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        let (back, line, text) = if themed {
            (theme::colour::SURFACE, theme::colour::BORDER, theme::colour::TEXT_DIM)
        } else {
            (GetSysColor(COLOR_WINDOW), GetSysColor(COLOR_WINDOWTEXT), GetSysColor(COLOR_WINDOWTEXT))
        };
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

/// The widths of the list's columns for a list `width` wide, in 96-DPI units: the size and the
/// status at their design widths, the file with the rest (less the scroll bar's room).
fn column_widths(width: i32) -> [i32; 3] {
    [width - SIZE_COLUMN - STATUS_COLUMN - 20, SIZE_COLUMN, STATUS_COLUMN]
}

/// Sets the list's columns for a list `width` wide (96-DPI units) at `dpi`.
fn fit_columns(list: HWND, width: i32, dpi: u32) {
    for (i, width) in column_widths(width).into_iter().enumerate() {
        let col = LVCOLUMNW { mask: LVCF_WIDTH, cx: controls::scale(width, dpi), ..Default::default() };
        unsafe {
            SendMessageW(list, LVM_SETCOLUMNW, Some(WPARAM(i)), Some(LPARAM(&col as *const _ as isize)));
        }
    }
}

/// Where a control designed at `r` (x, y, width, height in 96-DPI units) goes in a window
/// `extra` units wider and taller than its design. The room is the file list's and the
/// preview's: the left column gets half the width (its paths and lines widen, the Browse
/// buttons move with their ends) and all the height below the source (the list grows, what is
/// under it moves down); the right column moves over by that half and gets the other (lines
/// reaching its edge widen) and the height below the preview's top (the preview grows, the
/// options move down); the buttons keep to the bottom-right corner.
fn stretched(r: [i32; 4], extra: (i32, i32)) -> [i32; 4] {
    let [x, y, w, h] = r;
    let (dx, dy) = (extra.0.max(0), extra.1.max(0));
    let left_dx = dx / 2;
    if y >= BUTTONS_Y {
        return [x + dx, y + dy, w, h];
    }
    if x < RIGHT_X {
        let (x, w) = match () {
            _ if x >= BROWSE_X => (x + left_dx, w),
            // a path field ends beside its Browse button; the other wide ones at the column's edge
            _ if x + w >= BROWSE_X - 6 => (x, w + left_dx),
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
fn arrange(w: &Window, client: (i32, i32)) {
    let dpi = w.dpi.get();
    let unscale = |v: i32| v * 96 / dpi as i32;
    let extra = ((unscale(client.0) - WIDTH).max(0), (unscale(client.1) - HEIGHT).max(0));
    let pane = pane_size(w.preview);
    w.layout.place(dpi, |r| stretched(r, extra));
    fit_columns(w.list, stretched([MARGIN, LIST_Y, LEFT_W, LIST_H], extra)[2], dpi);
    if pane_size(w.preview) != pane {
        schedule(w.hwnd, PREVIEW_TIMER, PREVIEW_DELAY_MS);
    }
}

/// The window's client area in pixels.
fn client_size(hwnd: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut r);
    }
    (r.right, r.bottom)
}

fn set_column(list: HWND, index: usize, title: &str, width: Option<i32>, insert: bool) {
    let mut text = wide(title);
    let mut col = LVCOLUMNW {
        mask: LVCF_TEXT | LVCF_FMT,
        fmt: if index == 1 { LVCFMT_RIGHT } else { LVCFMT_LEFT },
        pszText: PWSTR(text.as_mut_ptr()),
        ..Default::default()
    };
    if let Some(width) = width {
        col.mask |= LVCF_WIDTH;
        col.cx = width;
    }
    let msg = if insert { LVM_INSERTCOLUMNW } else { LVM_SETCOLUMNW };
    unsafe {
        SendMessageW(list, msg, Some(WPARAM(index)), Some(LPARAM(&col as *const _ as isize)));
    }
}

/// Chooses row `index` of the list (`None`: no row).
fn select_row(list: HWND, index: Option<usize>) {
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

/// The window (hidden) over `owner`, laid out for `dpi` and labelled in `s`'s language, offering
/// `choices`.
fn create(owner: HWND, dpi: u32, s: &'static Strings, choices: Vec<FormatChoice>) -> windows::core::Result<Window> {
    STRINGS.with(|c| c.set(s));
    // the viewer's dark look, unless high contrast asks for the user's own colours
    let themed = theme::enabled();
    THEMED.with(|t| t.set(themed));
    unsafe {
        let instance = GetModuleHandleW(None).expect("module handle");
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("iv-batch"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: if themed {
                theme::window_brush()
            } else {
                HBRUSH((COLOR_BTNFACE.0 + 1) as usize as *mut _)
            },
            ..Default::default()
        };
        RegisterClassW(&class);
        let pane_class = WNDCLASSW {
            lpfnWndProc: Some(pane_proc),
            hInstance: instance.into(),
            lpszClassName: w!("iv-batch-preview"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            ..Default::default()
        };
        RegisterClassW(&pane_class);
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MAXIMIZEBOX;
        let ex = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;
        let mut r = RECT { left: 0, top: 0, right: controls::scale(WIDTH, dpi), bottom: controls::scale(HEIGHT, dpi) };
        let _ = AdjustWindowRectExForDpi(&mut r, style, false, ex, dpi);
        let mut o = RECT::default();
        let _ = GetWindowRect(owner, &mut o);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let title = wide(s.batch_title);
        let hwnd = CreateWindowExW(
            ex,
            w!("iv-batch"),
            PCWSTR(title.as_ptr()),
            style,
            (o.left + o.right - w) / 2,
            (o.top + o.bottom - h) / 2,
            w,
            h,
            Some(owner),
            None,
            Some(instance.into()),
            None,
        )?;
        if themed {
            theme::style_window(hwnd, theme::Backdrop::Mica);
        }
        let b = Builder::new(hwnd, dpi);
        let texts = RefCell::new(Vec::<(HWND, Text)>::new());
        let form = RefCell::new(Vec::<HWND>::new());
        let keep = |h: HWND, text: Text| {
            texts.borrow_mut().push((h, text));
            h
        };
        let in_form = |h: HWND| {
            form.borrow_mut().push(h);
            h
        };
        let label = |text: Text, x, y, w| -> windows::core::Result<HWND> {
            Ok(keep(b.add(w!("STATIC"), text(s), SS_NOPREFIX.0, x, y + 3, w, 18, 0)?, text))
        };
        let note = |text: Text, x, y, w| -> windows::core::Result<HWND> {
            Ok(keep(b.add(w!("STATIC"), text(s), SS_NOPREFIX.0, x, y, w, 18, 0)?, text))
        };
        // a line the window writes itself: cut with an ellipsis when it is too long
        let line = |x, y, w| b.add(w!("STATIC"), "", SS_NOPREFIX.0 | SS_ENDELLIPSIS.0, x, y, w, 18, 0);
        let field = |x, y, w, id, number: bool| -> windows::core::Result<HWND> {
            let mut style = ES_AUTOHSCROLL | WS_TABSTOP.0 as i32 | WS_BORDER.0 as i32;
            if number {
                style |= ES_NUMBER;
            }
            let h = b.add(w!("EDIT"), "", style as u32, x, y, w, 24, id)?;
            if themed {
                theme::dark_control(h);
            }
            Ok(h)
        };
        let check = |text: Text, x, y, w, id| -> windows::core::Result<HWND> {
            let style = (BS_AUTOCHECKBOX | WS_TABSTOP.0 as i32) as u32;
            Ok(keep(b.add(w!("BUTTON"), text(s), style, x, y, w, 22, id)?, text))
        };
        let button = |text: Text, x, y, w, id, default: bool| -> windows::core::Result<HWND> {
            let kind = if default { BS_DEFPUSHBUTTON } else { BS_PUSHBUTTON };
            let style = (kind | WS_TABSTOP.0 as i32) as u32;
            Ok(keep(b.add(w!("BUTTON"), text(s), style, x, y, w, 26, id)?, text))
        };

        // created in the order Tab goes through them: the left column, then the right
        label(|s| s.batch_source, MARGIN, 16, LEFT_LABEL_W)?;
        let source = in_form(field(LEFT_FIELD_X, 16, PATH_W, ID_SOURCE, false)?);
        in_form(button(|s| s.browse, BROWSE_X, 15, BROWSE_W, ID_BROWSE_SOURCE, false)?);
        let recursive = in_form(check(|s| s.batch_recursive, MARGIN, 46, 240, ID_RECURSIVE)?);
        let summary = line(MARGIN + 248, 48, LEFT_W - 248)?;
        let list_style = LVS_REPORT
            | LVS_OWNERDATA
            | LVS_SINGLESEL
            | LVS_SHOWSELALWAYS
            | LVS_NOSORTHEADER
            | WS_TABSTOP.0
            | WS_BORDER.0;
        let list = b.add(WC_LISTVIEWW, "", list_style, MARGIN, LIST_Y, LEFT_W, LIST_H, ID_LIST)?;
        let ex_style = (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize;
        SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, Some(WPARAM(ex_style as usize)), Some(LPARAM(ex_style)));
        for (i, (title, width)) in COLUMNS.iter().zip(column_widths(LEFT_W)).enumerate() {
            set_column(list, i, title(s), Some(controls::scale(width, dpi)), true);
        }
        if themed {
            theme::dark_list_view(list);
        }
        label(|s| s.batch_output, MARGIN, OUT_Y, LEFT_LABEL_W)?;
        let out = in_form(field(LEFT_FIELD_X, OUT_Y, PATH_W, ID_OUT, false)?);
        in_form(button(|s| s.browse, BROWSE_X, OUT_Y - 1, BROWSE_W, ID_BROWSE_OUT, false)?);
        note(|s| s.batch_output_hint, LEFT_FIELD_X, OUT_Y + 30, 240)?;
        let tree_x = LEFT_FIELD_X + 248;
        let keep_tree = check(|s| s.batch_keep_tree, tree_x, OUT_Y + 28, MARGIN + LEFT_W - tree_x, ID_KEEP_TREE)?;
        // what every format has
        let number_hint_x = LEFT_FIELD_X + NUMBER_W + 8;
        let common_check_w = MARGIN + LEFT_W - COMMON_CHECK_X;
        label(|s| s.batch_max_side, MARGIN, COMMON_Y, LEFT_LABEL_W)?;
        let max_side = in_form(field(LEFT_FIELD_X, COMMON_Y, NUMBER_W, ID_MAX_SIDE, true)?);
        note(|s| s.batch_max_side_hint, number_hint_x, COMMON_Y + 3, 148)?;
        let keep_metadata =
            in_form(check(|s| s.batch_keep_metadata, COMMON_CHECK_X, COMMON_Y + 1, common_check_w, ID_KEEP_METADATA)?);
        label(|s| s.batch_jobs, MARGIN, COMMON_Y + 30, LEFT_LABEL_W)?;
        let jobs = in_form(field(LEFT_FIELD_X, COMMON_Y + 30, NUMBER_W, ID_JOBS, true)?);
        note(|s| s.batch_jobs_hint, number_hint_x, COMMON_Y + 33, 148)?;
        let overwrite =
            in_form(check(|s| s.batch_overwrite, COMMON_CHECK_X, COMMON_Y + 31, common_check_w, ID_OVERWRITE)?);
        let progress = b.add(PROGRESS_CLASSW, "", 0, MARGIN, PROGRESS_Y, LEFT_W, 12, 0)?;
        if themed {
            // the classic bar takes colours; the themed one is always green on white
            let _ = SetWindowTheme(progress, w!(""), w!(""));
            SendMessageW(progress, PBM_SETBARCOLOR, None, Some(LPARAM(theme::colour::ACCENT as isize)));
            SendMessageW(progress, PBM_SETBKCOLOR, None, Some(LPARAM(theme::colour::SURFACE as isize)));
        }
        let status = line(MARGIN, PROGRESS_Y + 20, LEFT_W)?;

        let preview = b.add(w!("iv-batch-preview"), "", 0, RIGHT_X, PREVIEW_Y, RIGHT_W, PREVIEW_H, 0)?;
        let info = [line(RIGHT_X, INFO_Y, RIGHT_W)?, line(RIGHT_X, INFO_Y + 20, RIGHT_W)?];
        let show_result = check(|s| s.batch_preview_result_check, RIGHT_X, INFO_Y + 44, RIGHT_W, ID_SHOW_RESULT)?;
        let y = OPTIONS_Y;
        label(|s| s.batch_format, RIGHT_X, y, RIGHT_LABEL_W)?;
        let combo_style = (CBS_DROPDOWNLIST | WS_TABSTOP.0 as i32 | WS_VSCROLL.0 as i32) as u32;
        // the height is the open list's: room for every format
        let format = in_form(b.add(w!("COMBOBOX"), "", combo_style, RIGHT_FIELD_X, y, 150, 260, ID_FORMAT)?);
        if themed {
            theme::dark_control(format);
        }
        for c in &choices {
            let name = wide(c.format.name());
            SendMessageW(format, CB_ADDSTRING, None, Some(LPARAM(name.as_ptr() as isize)));
        }
        SendMessageW(format, CB_SETCURSEL, Some(WPARAM(batch::default_format(&choices))), None);
        let after_w = WIDTH - MARGIN - AFTER_NUMBER_X;
        label(|s| s.batch_quality, RIGHT_X, y + 32, RIGHT_LABEL_W)?;
        let quality = field(RIGHT_FIELD_X, y + 32, NUMBER_W, ID_QUALITY, true)?;
        let lossless = check(|s| s.batch_lossless, AFTER_NUMBER_X, y + 33, after_w, ID_LOSSLESS)?;
        // the format's own options: what each row shows is decided when a format is chosen
        let mut slots = Vec::new();
        for i in 0..MAX_EXTRAS as i32 {
            let (row, id) = (SLOTS_Y + 32 * i, ID_SLOT + 3 * i);
            let label = b.add(w!("STATIC"), "", SS_NOPREFIX.0, RIGHT_X, row + 3, RIGHT_LABEL_W, 18, 0)?;
            let number = in_form(field(RIGHT_FIELD_X, row, NUMBER_W, id, true)?);
            let hint = b.add(w!("STATIC"), "", SS_NOPREFIX.0, AFTER_NUMBER_X, row + 3, after_w, 18, 0)?;
            let combo = in_form(b.add(w!("COMBOBOX"), "", combo_style, RIGHT_FIELD_X, row, 150, 120, id + 1)?);
            if themed {
                theme::dark_control(combo);
            }
            let box_style = (BS_AUTOCHECKBOX | WS_TABSTOP.0 as i32) as u32;
            let check = in_form(b.add(w!("BUTTON"), "", box_style, RIGHT_X, row + 1, RIGHT_W, 22, id + 2)?);
            slots.push(Slot { label, number, hint, combo, check });
        }

        let close_x = WIDTH - MARGIN - BUTTON_W;
        let start = button(|s| s.batch_start, close_x - 2 * (BUTTON_W + 6), BUTTONS_Y, BUTTON_W, ID_START, true)?;
        let stop = button(|s| s.batch_stop, close_x - (BUTTON_W + 6), BUTTONS_Y, BUTTON_W, ID_STOP, false)?;
        button(|s| s.close, close_x, BUTTONS_Y, BUTTON_W, ID_CLOSE, false)?;

        PANE.with(|p| {
            let mut p = p.borrow_mut();
            p.pixels.clear();
            p.size = (0, 0);
            p.message = s.batch_preview_none.to_string();
        });
        ROWS.with(|r| r.borrow_mut().clear());
        let window = Window {
            hwnd,
            source,
            out,
            recursive,
            keep_tree,
            summary,
            list,
            preview,
            info,
            show_result,
            format,
            quality,
            lossless,
            slots,
            shown: Cell::new(None),
            kept: RefCell::new(Vec::new()),
            max_side,
            jobs,
            keep_metadata,
            overwrite,
            progress,
            status,
            start,
            stop,
            choices,
            form: form.into_inner(),
            texts: texts.into_inner(),
            layout: b.finish(),
            dpi: Cell::new(dpi),
        };
        show_options(&window);
        Ok(window)
    }
}

/// Makes the rows under the quality those of the chosen format's own options, worded in the
/// window's language. What the rows held is
/// kept for the format they belonged to and comes back with it; a format chosen for the first
/// time starts on its encoder's defaults.
fn show_options(w: &Window) {
    let s = STRINGS.with(Cell::get);
    let was_syncing = SYNCING.with(|c| c.replace(true));
    let mut kept = w.kept.borrow_mut();
    if let Some(old) = w.shown.get().and_then(|i| w.choices.get(i)) {
        for (slot, spec) in w.slots.iter().zip(old.extras()) {
            let value = slot.value(spec);
            match kept.iter_mut().find(|(format, key, _)| *format == old.format && *key == spec.key) {
                Some(entry) => entry.2 = value,
                None => kept.push((old.format, spec.key, value)),
            }
        }
    }
    let index = selected(w.format);
    let choice = index.and_then(|i| w.choices.get(i));
    let mut specs = choice.into_iter().flat_map(|c| c.extras());
    for slot in &w.slots {
        let spec = specs.next();
        let kind = spec.map(|spec| spec.kind);
        let show = |h: HWND, on: bool| unsafe {
            let _ = ShowWindow(h, if on { SW_SHOWNA } else { SW_HIDE });
        };
        let number = matches!(kind, Some(OptionKind::Int { .. }));
        let choices = matches!(kind, Some(OptionKind::Choice { .. }));
        show(slot.label, number || choices);
        show(slot.number, number);
        show(slot.hint, number);
        show(slot.combo, choices);
        show(slot.check, matches!(kind, Some(OptionKind::Bool { .. })));
        let (Some(spec), Some(choice)) = (spec, choice) else { continue };
        let text = batch::option_text(spec.key, s).unwrap_or(OptionText { label: spec.label, hint: "" });
        let value = kept
            .iter()
            .find(|(format, key, _)| *format == choice.format && *key == spec.key)
            .map_or_else(|| batch::default_value(spec), |entry| entry.2.clone());
        match spec.kind {
            OptionKind::Int { .. } => {
                controls::set_text(slot.label, text.label);
                controls::set_text(slot.hint, text.hint);
                controls::set_text(slot.number, &value);
            }
            OptionKind::Bool { .. } => {
                controls::set_text(slot.check, text.label);
                controls::set_checked(slot.check, value == "true");
            }
            OptionKind::Choice { values, .. } => {
                controls::set_text(slot.label, text.label);
                unsafe {
                    SendMessageW(slot.combo, CB_RESETCONTENT, None, None);
                    for v in values {
                        let name = wide(batch::choice_text(spec.key, v, s));
                        SendMessageW(slot.combo, CB_ADDSTRING, None, Some(LPARAM(name.as_ptr() as isize)));
                    }
                    let at = values.iter().position(|v| *v == value).unwrap_or(0);
                    SendMessageW(slot.combo, CB_SETCURSEL, Some(WPARAM(at)), None);
                }
            }
        }
    }
    drop(kept);
    w.shown.set(index);
    SYNCING.with(|c| c.set(was_syncing));
}

/// Whether a command (`id`, `code`) is a change to one of the format's own option rows.
fn slot_changed(id: i32, code: u32) -> bool {
    let n = id - ID_SLOT;
    (0..3 * MAX_EXTRAS as i32).contains(&n) && code == [EN_CHANGE, CBN_SELCHANGE, BN_CLICKED][(n % 3) as usize]
}

/// Turns the fields on or off for the format chosen and for whether a conversion runs
/// ([`batch::enabled`]). A control being turned off hands the focus to Stop or Start, so the
/// keyboard never goes nowhere.
fn sync_enabled() {
    WINDOW.with(|w| {
        let w = w.borrow();
        let Some(w) = w.as_ref() else { return };
        let running = RUNNING.with(Cell::get);
        let choice = selected(w.format).and_then(|i| w.choices.get(i)).copied();
        let e = batch::enabled(choice, controls::checked(w.lossless), &controls::long_text(w.out), running);
        let focus = unsafe { GetFocus() };
        let mut lost_focus = false;
        let mut set = |h: HWND, on: bool| {
            lost_focus |= !on && focus == h;
            controls::enable(h, on);
        };
        for h in &w.form {
            set(*h, e.form);
        }
        set(w.quality, e.quality);
        set(w.lossless, e.lossless);
        set(w.keep_tree, e.keep_tree);
        set(w.start, e.form);
        set(w.stop, e.stop);
        if lost_focus {
            unsafe {
                let _ = SetFocus(Some(if e.stop { w.stop } else { w.start }));
            }
        }
    });
}

/// Opens the window. The first time it starts on `start`'s quality and the usual choices; every
/// time it opens while nothing runs it starts on the folder being viewed, with the output folder
/// that goes with it (an output folder left from another source would be a trap), and lists it.
pub fn show(
    owner: HWND,
    s: &'static Strings,
    choices: Vec<FormatChoice>,
    start: &Start,
    activate: bool,
) -> Result<(), String> {
    if hwnd().is_none() {
        let dpi = unsafe { GetDpiForWindow(owner) }.max(96);
        let w = create(owner, dpi, s, choices).map_err(|e| fill(s.batch_window_error, &[("error", &e.to_string())]))?;
        controls::set_text(w.quality, &start.quality.to_string());
        for h in [w.recursive, w.keep_tree, w.keep_metadata] {
            controls::set_checked(h, true);
        }
        WINDOW.with(|c| *c.borrow_mut() = Some(w));
    }
    opened(start);
    if let Some(h) = hwnd() {
        unsafe {
            let _ = ShowWindow(h, if activate { SW_SHOW } else { SW_SHOWNOACTIVATE });
        }
    }
    Ok(())
}

/// The window is opening on `start`: unless a conversion runs (its form and list stay what it
/// was started with) the source and the output folder become `start`'s (when something is being
/// viewed: else what was typed stays) and the source is listed again, as it is now.
fn opened(start: &Start) {
    let running = RUNNING.with(Cell::get);
    if !running && !start.source.is_empty() {
        WINDOW.with(|w| {
            if let Some(w) = w.borrow().as_ref() {
                SYNCING.with(|c| c.set(true));
                controls::set_text(w.source, &start.source);
                controls::set_text(w.out, &start.out_dir);
                SYNCING.with(|c| c.set(false));
            }
        });
    }
    sync_enabled();
    if !running {
        request_list();
    }
}

pub fn hide() {
    if let Some(h) = hwnd() {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

/// The fields as they are now.
fn read_form() -> Option<Form> {
    WINDOW.with(|w| {
        let w = w.borrow();
        let w = w.as_ref()?;
        let choice = selected(w.format).and_then(|i| w.choices.get(i))?;
        Some(Form {
            source: controls::long_text(w.source),
            out_dir: controls::long_text(w.out),
            recursive: controls::checked(w.recursive),
            keep_tree: controls::checked(w.keep_tree),
            format: choice.format,
            quality: controls::text(w.quality),
            lossless: controls::checked(w.lossless),
            max_side: controls::text(w.max_side),
            jobs: controls::text(w.jobs),
            keep_metadata: controls::checked(w.keep_metadata),
            overwrite: controls::checked(w.overwrite),
            options: choice.extras().zip(&w.slots).map(|(spec, slot)| (spec.key.into(), slot.value(spec))).collect(),
        })
    })
}

/// Asks the app to list the source as the fields have it now.
fn request_list() {
    let asked = WINDOW.with(|w| {
        let w = w.borrow();
        let w = w.as_ref()?;
        Some(UiEvent::BatchList {
            source: controls::long_text(w.source),
            recursive: controls::checked(w.recursive),
            out_dir: controls::long_text(w.out),
        })
    });
    if let Some(e) = asked {
        post_ui(e);
    }
}

/// Asks the app for the preview of the chosen row: as it is, or with the box ticked as the form
/// would convert it. The picture on screen stays until the new one arrives. With no row chosen
/// the pane says so.
fn request_preview() {
    let asked = WINDOW.with(|w| {
        let w = w.borrow();
        let w = w.as_ref()?;
        let path = selected_row(w.list).and_then(|i| ROWS.with(|r| r.borrow().get(i).map(|r| r.path.clone())));
        let (pw, ph) = pane_size(w.preview);
        let converted = path.is_some() && controls::checked(w.show_result);
        Some((path, converted, pw.max(ph) as u32, w.info[0]))
    });
    let Some((path, converted, side, info)) = asked else { return };
    let s = STRINGS.with(Cell::get);
    match &path {
        Some(_) => controls::set_text(info, s.batch_preview_loading),
        None => clear_preview(s.batch_preview_none),
    }
    let form = if converted { read_form().map(Box::new) } else { None };
    post_ui(UiEvent::BatchPreview { path, form, side });
}

/// Empties the preview pane, which then says `message`, and the lines under it.
fn clear_preview(message: &str) {
    PANE.with(|p| {
        let mut p = p.borrow_mut();
        p.pixels.clear();
        p.size = (0, 0);
        p.message = message.to_string();
    });
    WINDOW.with(|w| {
        if let Some(w) = w.borrow().as_ref() {
            for h in w.info {
                controls::set_text(h, "");
            }
            unsafe {
                let _ = InvalidateRect(Some(w.preview), None, false);
            }
        }
    });
}

/// The preview the app made for the chosen row, or why it could not.
pub fn set_preview(result: Result<&Preview, &str>) {
    let s = STRINGS.with(Cell::get);
    let preview = match result {
        Ok(p) => p,
        Err(e) => return clear_preview(&fill(s.batch_preview_failed, &[("error", e)])),
    };
    let themed = THEMED.with(Cell::get);
    // transparent parts show the pane's own colour
    let back = if themed { theme::colour::SURFACE } else { unsafe { GetSysColor(COLOR_WINDOW) } };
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
    WINDOW.with(|w| {
        if let Some(w) = w.borrow().as_ref() {
            controls::set_text(w.info[0], &first);
            controls::set_text(w.info[1], &second);
            unsafe {
                let _ = InvalidateRect(Some(w.preview), None, false);
            }
        }
    });
}

/// The line above the list (while the files are being listed, or when they could not be).
pub fn set_summary(text: &str) {
    WINDOW.with(|w| {
        if let Some(w) = w.borrow().as_ref() {
            controls::set_text(w.summary, text);
        }
    });
}

/// The list's files, nothing converted yet: the first one is chosen, so the preview shows
/// something at once.
pub fn set_files(files: &[Found]) {
    let s = STRINGS.with(Cell::get);
    let rows = batch::rows(files);
    let summary = batch::files_summary(&rows, s);
    let count = rows.len();
    ROWS.with(|r| *r.borrow_mut() = rows);
    WINDOW.with(|w| {
        let w = w.borrow();
        let Some(w) = w.as_ref() else { return };
        controls::set_text(w.summary, &summary);
        SYNCING.with(|c| c.set(true));
        unsafe {
            SendMessageW(w.list, LVM_SETITEMCOUNT, Some(WPARAM(count)), None);
            select_row(w.list, (count > 0).then_some(0));
            let _ = InvalidateRect(Some(w.list), None, true);
        }
        SYNCING.with(|c| c.set(false));
    });
    request_preview();
}

/// File `index` of the list has been gone through.
pub fn set_row(index: usize, state: RowState) {
    let known = ROWS.with(|r| r.borrow_mut().get_mut(index).map(|row| row.state = state).is_some());
    if !known {
        return;
    }
    WINDOW.with(|w| {
        if let Some(w) = w.borrow().as_ref() {
            unsafe {
                SendMessageW(w.list, LVM_REDRAWITEMS, Some(WPARAM(index)), Some(LPARAM(index as isize)));
            }
        }
    });
}

/// A conversion started (`true`) or ended: the form goes off and Stop on, or back.
pub fn set_running(running: bool) {
    RUNNING.with(|r| r.set(running));
    sync_enabled();
}

/// The line under the progress bar.
pub fn set_status(text: &str) {
    WINDOW.with(|w| {
        if let Some(w) = w.borrow().as_ref() {
            controls::set_text(w.status, text);
        }
    });
}

/// The bar: `done` of `total` files (an empty bar while the total is not known).
pub fn set_progress(done: usize, total: usize) {
    WINDOW.with(|w| {
        if let Some(w) = w.borrow().as_ref() {
            let cap = |n: usize| n.min(i32::MAX as usize) as isize;
            unsafe {
                SendMessageW(w.progress, PBM_SETRANGE32, Some(WPARAM(0)), Some(LPARAM(cap(total.max(1)))));
                SendMessageW(w.progress, PBM_SETPOS, Some(WPARAM(cap(done) as usize)), None);
            }
        }
    });
}

/// Relabels the window (if it exists) in another language: labels, the list's columns and rows,
/// the line above the list and what the preview says. The status line stays as it was written.
pub fn set_language(s: &'static Strings) {
    STRINGS.with(|c| c.set(s));
    let exists = WINDOW.with(|w| {
        let w = w.borrow();
        let Some(w) = w.as_ref() else { return false };
        controls::set_text(w.hwnd, s.batch_title);
        for (h, text) in &w.texts {
            controls::set_text(*h, text(s));
        }
        for (i, title) in COLUMNS.iter().enumerate() {
            set_column(w.list, i, title(s), None, false);
        }
        // the format's own options are worded again, holding what they held
        show_options(w);
        let summary = ROWS.with(|r| {
            let rows = r.borrow();
            (!rows.is_empty()).then(|| batch::files_summary(&rows, s))
        });
        if let Some(summary) = &summary {
            controls::set_text(w.summary, summary);
        }
        unsafe {
            let _ = InvalidateRect(Some(w.list), None, true);
        }
        true
    });
    // the lines under the picture, or the pane's message, are worded again
    if exists {
        request_preview();
    }
}

/// The picker for the source (`id` [`ID_BROWSE_SOURCE`]) or the output folder, starting at what
/// the field holds; the choice goes into the field. The source's lists the pictures in each
/// folder, so the user sees what a folder holds before choosing it (or one file or archive).
fn browse(hwnd: HWND, id: i32) {
    let field = WINDOW.with(|w| w.borrow().as_ref().map(|w| if id == ID_BROWSE_SOURCE { w.source } else { w.out }));
    let Some(field) = field else { return };
    let s = STRINGS.with(Cell::get);
    let current = controls::long_text(field);
    let current = Path::new(current.trim().trim_matches('"'));
    let chosen = if id == ID_BROWSE_SOURCE {
        let start = Some(current).filter(|p| p.exists());
        let filters = dialogs::viewer_filters(s.filter_images, s.filter_all);
        dialogs::pick_folder_or_file(hwnd, s.pick_source_folder, s.pick_this_folder, &filters, start)
    } else {
        dialogs::pick_folder(hwnd, s.pick_output_folder, Some(current).filter(|p| p.is_dir()))
    };
    if let Some(chosen) = chosen {
        // setting the text reports EN_CHANGE, which brings the fields and the list up to date
        controls::set_text(field, &chosen.display().to_string());
    }
}

/// Starts (again) the wait after which the list or the preview is brought up to date.
fn schedule(hwnd: HWND, timer: usize, delay: u32) {
    unsafe {
        SetTimer(Some(hwnd), timer, delay, None);
    }
}

/// The text of the list's cell at (`row`, `column`).
fn cell_text(row: usize, column: i32) -> String {
    let s = STRINGS.with(Cell::get);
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

/// Answers the list view's notifications. `None`: not one this window handles.
///
/// # Safety
/// `lp` is the `NMHDR` of a `WM_NOTIFY` from the list view.
unsafe fn list_notify(hwnd: HWND, header: &NMHDR, lp: LPARAM) -> Option<LRESULT> {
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
        LVN_ITEMCHANGED if !SYNCING.with(Cell::get) => {
            schedule(hwnd, PREVIEW_TIMER, PREVIEW_DELAY_MS);
            Some(LRESULT(0))
        }
        NM_CUSTOMDRAW => {
            // SAFETY: a list view's NM_CUSTOMDRAW carries an NMLVCUSTOMDRAW
            let cd = unsafe { &mut *(lp.0 as *mut NMLVCUSTOMDRAW) };
            if cd.nmcd.dwDrawStage == CDDS_PREPAINT {
                return Some(LRESULT(CDRF_NOTIFYITEMDRAW as isize));
            }
            if cd.nmcd.dwDrawStage == CDDS_ITEMPREPAINT {
                let themed = THEMED.with(Cell::get);
                let colour = ROWS.with(|r| match r.borrow().get(cd.nmcd.dwItemSpec).map(|row| &row.state) {
                    Some(RowState::Failed(_)) => Some(if themed { FAILED_DARK } else { FAILED_LIGHT }),
                    Some(RowState::Skipped) if themed => Some(theme::colour::TEXT_DIM),
                    _ => None,
                });
                if let Some(c) = colour {
                    cd.clrText = COLORREF(c);
                }
            }
            Some(LRESULT(CDRF_DODEFAULT as isize))
        }
        _ => None,
    }
}

/// Whether the preview shows the conversion (the box is ticked): it then follows its options.
fn showing_result() -> bool {
    WINDOW.with(|w| w.borrow().as_ref().is_some_and(|w| controls::checked(w.show_result)))
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND if !SYNCING.with(Cell::get) => {
            let (id, code) = ((wp.0 & 0xffff) as i32, ((wp.0 >> 16) & 0xffff) as u32);
            let running = RUNNING.with(Cell::get);
            match (id, code) {
                (ID_SOURCE, EN_CHANGE) | (ID_RECURSIVE, BN_CLICKED) if !running => {
                    schedule(hwnd, LIST_TIMER, LIST_DELAY_MS)
                }
                (ID_OUT, EN_CHANGE) => {
                    sync_enabled();
                    // what lies below the output folder is not listed
                    if !running {
                        schedule(hwnd, LIST_TIMER, LIST_DELAY_MS);
                    }
                }
                (ID_FORMAT, CBN_SELCHANGE) | (ID_LOSSLESS, BN_CLICKED) => {
                    if id == ID_FORMAT {
                        WINDOW.with(|w| {
                            if let Some(w) = w.borrow().as_ref() {
                                show_options(w);
                            }
                        });
                    }
                    sync_enabled();
                    if showing_result() {
                        schedule(hwnd, PREVIEW_TIMER, PREVIEW_DELAY_MS);
                    }
                }
                (ID_QUALITY | ID_MAX_SIDE, EN_CHANGE) | (ID_KEEP_METADATA, BN_CLICKED) if showing_result() => {
                    schedule(hwnd, PREVIEW_TIMER, PREVIEW_DELAY_MS)
                }
                _ if slot_changed(id, code) && showing_result() => schedule(hwnd, PREVIEW_TIMER, PREVIEW_DELAY_MS),
                (ID_SHOW_RESULT, BN_CLICKED) => request_preview(),
                (ID_BROWSE_SOURCE | ID_BROWSE_OUT, BN_CLICKED) if !running => browse(hwnd, id),
                // the Start button, or Enter anywhere in the window (the dialog manager's OK)
                (ID_START, _) if !running => {
                    if let Some(form) = read_form() {
                        // the conversion lists the files itself: a listing still waiting for the
                        // typing to pause would wipe what its rows say
                        unsafe {
                            let _ = KillTimer(Some(hwnd), LIST_TIMER);
                        }
                        post_ui(UiEvent::BatchStart(form));
                    }
                }
                (ID_STOP, BN_CLICKED) if running => post_ui(UiEvent::BatchStop),
                // the Close button, or Esc (the dialog manager's Cancel): a running conversion goes on
                (ID_CLOSE, _) => post_ui(UiEvent::BatchClosed),
                _ => {}
            }
            LRESULT(0)
        }
        WM_TIMER => {
            unsafe {
                let _ = KillTimer(Some(hwnd), wp.0);
            }
            match wp.0 {
                LIST_TIMER if !RUNNING.with(Cell::get) => request_list(),
                PREVIEW_TIMER => request_preview(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_NOTIFY => {
            let header = unsafe { &*(lp.0 as *const NMHDR) };
            if header.idFrom == ID_LIST as usize {
                // SAFETY: the notification comes from the list view
                if let Some(r) = unsafe { list_notify(hwnd, header, lp) } {
                    return r;
                }
            }
            // buttons and check boxes in the dark look
            if header.code == NM_CUSTOMDRAW && THEMED.with(Cell::get) && theme::is_button(header.hwndFrom) {
                // SAFETY: an NM_CUSTOMDRAW notification carries an NMCUSTOMDRAW
                if let Some(r) = unsafe { theme::custom_draw_button(lp) } {
                    return r;
                }
            }
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORBTN if THEMED.with(Cell::get) => {
            theme::ctl_color(msg, wp, lp).unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
        }
        WM_CLOSE => {
            post_ui(UiEvent::BatchClosed);
            LRESULT(0)
        }
        WM_SIZE => {
            WINDOW.with(|w| {
                if let Some(w) = w.borrow().as_ref().filter(|w| w.hwnd == hwnd) {
                    arrange(w, client_size(hwnd));
                }
            });
            LRESULT(0)
        }
        // no smaller than the design: everything fits there
        WM_GETMINMAXINFO => {
            let dpi = WINDOW.with(|w| w.borrow().as_ref().map(|w| w.dpi.get()));
            if let Some(dpi) = dpi {
                let mut r =
                    RECT { left: 0, top: 0, right: controls::scale(WIDTH, dpi), bottom: controls::scale(HEIGHT, dpi) };
                unsafe {
                    let style = WINDOW_STYLE(GetWindowLongW(hwnd, GWL_STYLE) as u32);
                    let ex = WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
                    let _ = AdjustWindowRectExForDpi(&mut r, style, false, ex, dpi);
                    let info = &mut *(lp.0 as *mut MINMAXINFO);
                    info.ptMinTrackSize.x = r.right - r.left;
                    info.ptMinTrackSize.y = r.bottom - r.top;
                }
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            WINDOW.with(|w| {
                if let Some(w) = w.borrow().as_ref() {
                    SYNCING.with(|c| c.set(true));
                    let dpi = w.layout.dpi_changed(hwnd, wp, lp);
                    w.dpi.set(dpi);
                    // the size Windows suggests may be more than the design: the room is handed out
                    arrange(w, client_size(hwnd));
                    SYNCING.with(|c| c.set(false));
                }
            });
            // the preview was made for the old size
            request_preview();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{DT_SINGLELINE, GetDC, ReleaseDC, ScreenToClient};
    use windows::Win32::UI::Controls::LVM_GETCOLUMNWIDTH;
    use windows::Win32::UI::Controls::{LVM_GETITEMCOUNT, LVM_GETITEMTEXTW, PBM_GETPOS, PBM_GETRANGE};
    use windows::Win32::UI::HiDpi::GetSystemMetricsForDpi;
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;

    use iv_codec::encode::Encoders;
    use iv_core::FormatId;
    use iv_pipeline::batch::Shape;

    fn choices() -> Vec<FormatChoice> {
        batch::formats(&Encoders::default())
    }

    fn start() -> Start {
        Start { source: r"D:\photos\2024".into(), out_dir: String::new(), quality: 82 }
    }

    fn drain() -> Vec<UiEvent> {
        let mut out = Vec::new();
        while let Some(e) = super::super::take_ui() {
            out.push(e);
        }
        out
    }

    /// Opens the window hidden (never shown) as the app does the first time.
    fn open() -> HWND {
        controls::init_common_controls();
        let w = create(HWND::default(), 96, &crate::i18n::EN, choices()).expect("batch window");
        controls::set_text(w.quality, "82");
        for h in [w.recursive, w.keep_tree, w.keep_metadata] {
            controls::set_checked(h, true);
        }
        let hwnd = w.hwnd;
        WINDOW.with(|c| *c.borrow_mut() = Some(w));
        RUNNING.with(|r| r.set(false));
        opened(&start());
        hwnd
    }

    fn close() {
        let hwnd = WINDOW.with(|c| c.borrow_mut().take().unwrap().hwnd);
        unsafe { DestroyWindow(hwnd).unwrap() };
        ROWS.with(|r| r.borrow_mut().clear());
        drain();
    }

    fn with<R>(f: impl FnOnce(&Window) -> R) -> R {
        WINDOW.with(|w| f(w.borrow().as_ref().unwrap()))
    }

    fn on(h: HWND) -> bool {
        unsafe { IsWindowEnabled(h).as_bool() }
    }

    fn command(hwnd: HWND, id: i32, code: u32) {
        unsafe {
            SendMessageW(hwnd, WM_COMMAND, Some(WPARAM((id as usize) | (code as usize) << 16)), None);
        }
    }

    /// The wait before listing or previewing is a timer: fired here by hand.
    fn fire(hwnd: HWND, timer: usize) {
        unsafe {
            SendMessageW(hwnd, WM_TIMER, Some(WPARAM(timer)), None);
        }
    }

    fn choose(format: FormatId) {
        let (hwnd, combo, index) =
            with(|w| (w.hwnd, w.format, w.choices.iter().position(|c| c.format == format).unwrap()));
        unsafe { SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(index)), None) };
        command(hwnd, ID_FORMAT, CBN_SELCHANGE);
    }

    fn files() -> Vec<Found> {
        vec![
            Found { path: r"D:\photos\2024\a.png".into(), rel: "a.png".into(), len: Some(1_258_291) },
            Found { path: r"D:\photos\2024\ch1\b.jpg".into(), rel: r"ch1\b.jpg".into(), len: Some(87_040) },
            Found { path: r"D:\photos\2024\ch1\c.png".into(), rel: r"ch1\c.png".into(), len: None },
        ]
    }

    /// The text the list view itself shows at (`row`, `column`), asked the way it draws.
    fn shown(list: HWND, row: usize, column: i32) -> String {
        let mut buf = [0u16; 512];
        let item = LVITEMW {
            iSubItem: column,
            pszText: PWSTR(buf.as_mut_ptr()),
            cchTextMax: buf.len() as i32,
            ..Default::default()
        };
        let item = LPARAM(&item as *const _ as isize);
        let len = unsafe { SendMessageW(list, LVM_GETITEMTEXTW, Some(WPARAM(row)), Some(item)) };
        String::from_utf16_lossy(&buf[..len.0.max(0) as usize])
    }

    /// Start reports the form as it is filled in; fields a format does not have are off.
    #[test]
    fn the_form_is_read_as_filled_in_and_follows_the_format() {
        let hwnd = open();
        let (quality, lossless, keep_tree, out, max_side) =
            with(|w| (w.quality, w.lossless, w.keep_tree, w.out, w.max_side));
        // WebP to start with: quality and lossless both apply; no output folder, no tree to keep
        assert!(on(quality) && on(lossless) && !on(keep_tree));
        controls::set_text(out, r"D:\out");
        assert!(on(keep_tree), "typing an output folder turns the folder structure on");
        controls::set_checked(lossless, true);
        command(hwnd, ID_LOSSLESS, BN_CLICKED);
        assert!(!on(quality), "lossless has no quality");
        choose(FormatId::Jpeg);
        assert!(on(quality) && !on(lossless));
        choose(FormatId::Png);
        assert!(!on(quality) && !on(lossless));
        choose(FormatId::Jxl);
        controls::set_checked(lossless, false);
        command(hwnd, ID_LOSSLESS, BN_CLICKED);
        controls::set_text(max_side, "1920");

        drain();
        command(hwnd, ID_START, BN_CLICKED);
        let Some(UiEvent::BatchStart(form)) = super::super::take_ui() else { panic!("Start reports the form") };
        assert_eq!(
            form,
            Form {
                source: r"D:\photos\2024".into(),
                out_dir: r"D:\out".into(),
                recursive: true,
                keep_tree: true,
                format: FormatId::Jxl,
                quality: "82".into(),
                lossless: false,
                max_side: "1920".into(),
                jobs: String::new(),
                keep_metadata: true,
                overwrite: false,
                options: vec![
                    ("effort".into(), "7".into()),
                    ("lossless_jpeg".into(), "true".into()),
                    ("modular".into(), "auto".into()),
                    ("progressive".into(), "false".into()),
                    ("decoding_speed".into(), "0".into()),
                    ("photon_noise".into(), "0".into()),
                ],
            }
        );
        close();
    }

    fn visible(h: HWND) -> bool {
        unsafe { GetWindowLongW(h, GWL_STYLE) as u32 & WS_VISIBLE.0 != 0 }
    }

    fn sampling() -> Vec<String> {
        ["4:4:4", "4:2:2", "4:2:0"].map(String::from).to_vec()
    }

    fn items(combo: HWND) -> Vec<String> {
        let mut buf = [0u16; 64];
        let n = unsafe { SendMessageW(combo, CB_GETCOUNT, None, None).0 };
        (0..n as usize)
            .map(|i| {
                let text = Some(LPARAM(buf.as_mut_ptr() as isize));
                let len = unsafe { SendMessageW(combo, CB_GETLBTEXT, Some(WPARAM(i)), text) };
                String::from_utf16_lossy(&buf[..len.0.max(0) as usize])
            })
            .collect()
    }

    /// Each format's own options show as rows under the quality (a number with a hint, a list
    /// or a check box), and what they hold is in the form, is kept for the format, follows the
    /// language and is what the converted preview is made with.
    #[test]
    fn a_formats_own_options_show_under_the_quality() {
        let hwnd = open();
        let (slots, show_result) = with(|w| (w.slots.clone(), w.show_result));
        let parts = |s: &Slot| [s.label, s.number, s.hint, s.combo, s.check].map(visible);
        // WebP has none
        assert!(slots.iter().all(|s| parts(s) == [false; 5]));

        choose(FormatId::Avif);
        assert_eq!(parts(&slots[0]), [true, true, true, false, false]);
        assert_eq!(parts(&slots[1]), [true, false, false, true, false]);
        assert_eq!(parts(&slots[2]), [true, false, false, true, false]);
        assert_eq!(parts(&slots[3]), [true, true, true, false, false]);
        assert_eq!((parts(&slots[4]), parts(&slots[5])), ([false; 5], [false; 5]));
        assert_eq!(
            [slots[0].label, slots[0].hint, slots[0].number].map(controls::text),
            ["Speed", "1 slow, small – 10 fast", "6"]
        );
        assert_eq!(controls::text(slots[1].label), "Bit depth");
        assert_eq!(items(slots[1].combo), ["8-bit", "10-bit"]);
        assert_eq!(selected(slots[1].combo), Some(0));
        assert_eq!((controls::text(slots[2].label), items(slots[2].combo)), ("Chroma".into(), sampling()));
        assert_eq!([slots[3].label, slots[3].number].map(controls::text), ["Alpha quality", "0"]);

        controls::set_text(slots[0].number, "3");
        unsafe { SendMessageW(slots[1].combo, CB_SETCURSEL, Some(WPARAM(1)), None) };
        command(hwnd, ID_SLOT + 4, CBN_SELCHANGE);
        unsafe { SendMessageW(slots[2].combo, CB_SETCURSEL, Some(WPARAM(2)), None) };
        command(hwnd, ID_SLOT + 7, CBN_SELCHANGE);
        drain();
        command(hwnd, ID_START, BN_CLICKED);
        let Some(UiEvent::BatchStart(form)) = super::super::take_ui() else { panic!("Start reports the form") };
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert_eq!(
            form.options,
            [pair("speed", "3"), pair("depth", "10"), pair("subsampling", "420"), pair("alpha_quality", "0")]
        );

        choose(FormatId::Jxl);
        assert_eq!(parts(&slots[1]), [false, false, false, false, true]);
        assert_eq!(controls::text(slots[1].check), "Recompress JPEG sources losslessly");
        assert!(controls::checked(slots[1].check), "as the encoder does unless told otherwise");
        assert_eq!([slots[0].label, slots[0].number].map(controls::text), ["Effort", "7"]);
        assert_eq!(items(slots[2].combo), ["Auto", "VarDCT", "Modular"]);
        assert_eq!(parts(&slots[3]), [false, false, false, false, true]);
        assert!(!controls::checked(slots[3].check), "progressive is off unless asked for");
        assert_eq!(
            [slots[4].label, slots[4].hint, slots[4].number].map(controls::text),
            ["Decoding speed", "0 small – 4 fast to open", "0"]
        );
        assert_eq!([slots[5].label, slots[5].number].map(controls::text), ["Film noise (ISO)", "0"]);
        controls::set_checked(slots[3].check, true);
        command(hwnd, ID_SLOT + 11, BN_CLICKED);
        controls::set_text(slots[5].number, "800");
        drain();
        command(hwnd, ID_START, BN_CLICKED);
        let Some(UiEvent::BatchStart(form)) = super::super::take_ui() else { panic!("Start reports the form") };
        assert_eq!(
            form.options[3..],
            [pair("progressive", "true"), pair("decoding_speed", "0"), pair("photon_noise", "800")]
        );
        choose(FormatId::Png);
        assert_eq!(items(slots[0].combo), ["Fast", "Default", "Smallest"]);
        assert_eq!(selected(slots[0].combo), Some(1));
        assert_eq!(parts(&slots[1]), [false; 5]);
        // back on AVIF its rows hold what they held
        choose(FormatId::Avif);
        assert_eq!((controls::text(slots[0].number), selected(slots[1].combo)), ("3".into(), Some(1)));
        assert_eq!(selected(slots[2].combo), Some(2));

        // the converted preview is made with them, once the typing pauses
        set_files(&files());
        controls::set_checked(show_result, true);
        command(hwnd, ID_SHOW_RESULT, BN_CLICKED);
        drain();
        controls::set_text(slots[0].number, "9");
        assert!(drain().is_empty(), "not at every digit");
        fire(hwnd, PREVIEW_TIMER);
        let asked = drain();
        assert!(
            matches!(asked.last(), Some(UiEvent::BatchPreview { form: Some(f), .. }) if f.options[0] == pair("speed", "9")),
            "{asked:?}"
        );
        // another language words the rows again and leaves what they hold
        set_language(&crate::i18n::KO);
        assert_eq!([slots[0].label, slots[0].number].map(controls::text), ["인코딩 속도", "9"]);
        assert_eq!(
            (items(slots[1].combo), selected(slots[1].combo)),
            (vec!["8비트".to_string(), "10비트".into()], Some(1))
        );
        set_language(&crate::i18n::EN);
        // they are part of the form a running conversion locks
        set_running(true);
        assert!(!on(slots[0].number) && !on(slots[1].combo));
        set_running(false);
        assert!(on(slots[0].number) && on(slots[1].combo));
        close();
    }

    /// While a conversion runs the form is off, only Stop and Close work, and Enter does not
    /// start another; afterwards everything is back as the format has it.
    #[test]
    fn a_running_conversion_locks_the_form() {
        let hwnd = open();
        let (start, stop, source, quality, format, show_result) =
            with(|w| (w.start, w.stop, w.source, w.quality, w.format, w.show_result));
        assert!(on(start) && !on(stop));
        set_running(true);
        assert!(!on(start) && on(stop) && !on(source) && !on(quality) && !on(format));
        assert!(on(show_result), "previews still work while converting");
        drain();
        command(hwnd, ID_START, BN_CLICKED);
        assert!(super::super::take_ui().is_none(), "no second conversion while one runs");
        command(hwnd, ID_STOP, BN_CLICKED);
        assert!(matches!(super::super::take_ui(), Some(UiEvent::BatchStop)));
        command(hwnd, ID_CLOSE, BN_CLICKED);
        assert!(matches!(super::super::take_ui(), Some(UiEvent::BatchClosed)));
        set_running(false);
        assert!(on(start) && !on(stop) && on(source) && on(quality) && on(format));
        command(hwnd, ID_STOP, BN_CLICKED);
        assert!(super::super::take_ui().is_none(), "nothing to stop");
        close();
    }

    /// Opening asks for the source's files; the list shows them by their path below it with
    /// their size, the line above counts them, and each row says what became of its file.
    #[test]
    fn the_list_shows_the_files_and_what_became_of_them() {
        drain();
        open();
        let asked = drain();
        assert!(
            asked.iter().any(|e| matches!(e, UiEvent::BatchList { source, recursive: true, out_dir }
                if source == r"D:\photos\2024" && out_dir.is_empty())),
            "{asked:?}"
        );
        let (list, summary, progress, status) = with(|w| (w.list, w.summary, w.progress, w.status));
        set_summary("Listing files…");
        assert_eq!(controls::text(summary), "Listing files…");
        set_files(&files());
        assert_eq!(unsafe { SendMessageW(list, LVM_GETITEMCOUNT, None, None).0 }, 3);
        assert_eq!(controls::text(summary), "3 images · 1.3 MB");
        assert_eq!(
            (shown(list, 0, 0), shown(list, 0, 1), shown(list, 0, 2)),
            ("a.png".into(), "1.2 MB".into(), "".into())
        );
        assert_eq!((shown(list, 1, 0), shown(list, 1, 1)), (r"ch1\b.jpg".into(), "85.0 KB".into()));
        assert_eq!(shown(list, 2, 1), "", "a file of unknown size shows none");
        // the first file is chosen and its preview asked for, to fill the pane
        assert_eq!(selected_row(list), Some(0));
        let asked = drain();
        assert!(
            matches!(asked.last(), Some(UiEvent::BatchPreview { path: Some(p), form: None, side })
                if p == Path::new(r"D:\photos\2024\a.png") && *side == RIGHT_W as u32),
            "{asked:?}"
        );

        set_row(0, RowState::Converted { bytes: Some(87_040), lossless: false });
        set_row(1, RowState::Skipped);
        set_row(2, RowState::Failed("bad header".into()));
        set_row(99, RowState::Skipped); // a row that is not there is ignored
        assert_eq!(shown(list, 0, 2), "Done · 85.0 KB");
        assert_eq!(shown(list, 1, 2), "Skipped (already there)");
        assert_eq!(shown(list, 2, 2), "Failed: bad header");
        // in another language the same rows read in it
        set_language(&crate::i18n::KO);
        assert_eq!(shown(list, 2, 2), "실패: bad header");
        assert_eq!(controls::text(summary), "이미지 3개 · 1.3 MB");
        set_language(&crate::i18n::EN);

        let bar = || unsafe {
            (SendMessageW(progress, PBM_GETPOS, None, None).0, SendMessageW(progress, PBM_GETRANGE, None, None).0)
        };
        set_progress(0, 0);
        assert_eq!(bar(), (0, 1), "an empty bar while the total is not known");
        set_progress(37, 4000);
        assert_eq!(bar(), (37, 4000));
        set_status("37 / 4000");
        assert_eq!(controls::text(status), "37 / 4000");

        // a new listing starts from nothing converted; an empty one says so and clears the preview
        set_files(&files()[..1]);
        assert_eq!((shown(list, 0, 2), controls::text(summary)), (String::new(), "1 images · 1.2 MB".into()));
        drain();
        set_files(&[]);
        assert_eq!(controls::text(summary), "No images to convert");
        assert_eq!(selected_row(list), None);
        assert!(matches!(drain().last(), Some(UiEvent::BatchPreview { path: None, .. })));
        assert_eq!(PANE.with(|p| p.borrow().message.clone()), "Choose a file in the list to see it here");
        close();
    }

    /// Choosing a row asks for its preview; with the box ticked, for the converted one with the
    /// form as it is. What comes back is put on the pane's colour and described under it.
    #[test]
    fn the_preview_follows_the_chosen_row_and_the_result_box() {
        let hwnd = open();
        let (list, show_result, info, quality) = with(|w| (w.list, w.show_result, w.info, w.quality));
        set_files(&files());
        drain();
        select_row(list, Some(1));
        fire(hwnd, PREVIEW_TIMER);
        let asked = drain();
        assert!(
            matches!(asked.last(), Some(UiEvent::BatchPreview { path: Some(p), form: None, .. }) if p.ends_with("b.jpg")),
            "{asked:?}"
        );
        assert_eq!(controls::text(info[0]), "Making the preview…");

        controls::set_checked(show_result, true);
        command(hwnd, ID_SHOW_RESULT, BN_CLICKED);
        let asked = drain();
        let Some(UiEvent::BatchPreview { path: Some(_), form: Some(form), .. }) = asked.last() else {
            panic!("the converted preview carries the form: {asked:?}")
        };
        assert_eq!((form.format, form.quality.as_str()), (FormatId::Webp, "82"));
        // changing an option of the conversion asks again, once the typing pauses
        controls::set_text(quality, "40");
        assert!(drain().is_empty(), "not at every digit");
        fire(hwnd, PREVIEW_TIMER);
        let asked = drain();
        assert!(
            matches!(asked.last(), Some(UiEvent::BatchPreview { form: Some(f), .. }) if f.quality == "40"),
            "{asked:?}"
        );

        // a fully transparent pixel and an opaque blue one, on the pane's colour
        let pixels = vec![255, 0, 0, 0, 0, 0, 255, 255];
        let image = iv_core::ImageBuf::new(2, 1, iv_core::PixelFormat::Rgba8, pixels).unwrap();
        let source = Shape { width: 2000, height: 1300, format: FormatId::Png, bytes: Some(1_258_291) };
        let result = Shape { width: 1000, height: 650, format: FormatId::Webp, bytes: Some(87_040) };
        set_preview(Ok(&Preview { image, source, result: Some(result) }));
        assert_eq!(controls::text(info[0]), "Original: 2000×1300 · PNG · 1.2 MB");
        assert_eq!(controls::text(info[1]), "Result: 1000×650 · WebP · 85.0 KB (7%)");
        PANE.with(|p| {
            let p = p.borrow();
            assert_eq!((p.size, p.pixels.len()), ((2, 1), 8));
            assert!(p.message.is_empty());
            let back =
                if THEMED.with(Cell::get) { theme::colour::SURFACE } else { unsafe { GetSysColor(COLOR_WINDOW) } };
            assert_eq!(p.pixels[..4], [(back >> 16) as u8, (back >> 8) as u8, back as u8, 255]);
            assert_eq!(p.pixels[4..], [255, 0, 0, 255], "blue first: the rows are BGRA");
        });
        set_preview(Err("bad header"));
        let pane = PANE.with(|p| (p.borrow().size, p.borrow().message.clone()));
        assert_eq!(pane, ((0, 0), "No preview: bad header".into()));
        assert_eq!((controls::text(info[0]), controls::text(info[1])), (String::new(), String::new()));
        close();
    }

    #[test]
    fn a_picture_is_fitted_into_the_pane_without_enlarging_it() {
        assert_eq!(fitted((656, 426), (654, 490)), (654, 424));
        assert_eq!(fitted((400, 800), (654, 490)), (245, 490));
        assert_eq!(fitted((100, 50), (654, 490)), (100, 50), "a small picture stays its size");
        assert_eq!(fitted((5000, 1), (654, 490)), (654, 1), "never thinner than a pixel");
    }

    /// Opening again while nothing runs follows the folder being viewed and lists it; while a
    /// conversion runs the form and the list stay what that conversion was started with.
    #[test]
    fn reopening_follows_the_folder_being_viewed_unless_running() {
        let hwnd = open();
        let (source, out) = with(|w| (w.source, w.out));
        controls::set_text(out, r"D:\old-out");
        let next = Start { source: r"E:\comics\book.zip".into(), out_dir: r"E:\comics".into(), quality: 50 };
        set_running(true);
        drain();
        opened(&next);
        assert_eq!(controls::long_text(source), r"D:\photos\2024");
        assert_eq!(controls::long_text(out), r"D:\old-out");
        assert!(drain().is_empty(), "nothing is listed over a running conversion's list");
        set_running(false);
        opened(&next);
        assert_eq!(
            (controls::long_text(source), controls::long_text(out)),
            (next.source.clone(), next.out_dir.clone())
        );
        assert!(matches!(drain().as_slice(), [UiEvent::BatchList { source, .. }] if *source == next.source));
        // nothing being viewed: what was typed stays
        opened(&Start { source: String::new(), out_dir: String::new(), quality: 50 });
        assert_eq!(controls::long_text(source), next.source);
        // typing another source lists it once the typing pauses
        let long = format!(r"D:\{}", "가나다라마바사아자차".repeat(40));
        drain();
        controls::set_text(source, &long);
        assert!(drain().is_empty(), "not at every letter");
        fire(hwnd, LIST_TIMER);
        // a path longer than the short text buffer comes back whole
        assert!(matches!(drain().as_slice(), [UiEvent::BatchList { source, .. }] if *source == long));
        close();
    }

    /// A control of a laid-out window, in the window's client pixels.
    struct Placed {
        hwnd: HWND,
        class: String,
        style: u32,
        rect: RECT,
        texts: Vec<String>,
    }

    fn wide_str(buf: &[u16], len: i32) -> String {
        String::from_utf16_lossy(&buf[..usize::try_from(len).unwrap_or(0).min(buf.len())])
    }

    fn placed(w: &Window) -> Vec<Placed> {
        let mut out = Vec::new();
        unsafe {
            let mut next = GetWindow(w.hwnd, GW_CHILD).ok();
            while let Some(h) = next {
                let mut buf = [0u16; 256];
                let len = GetClassNameW(h, &mut buf);
                let class = wide_str(&buf, len);
                let mut r = RECT::default();
                GetWindowRect(h, &mut r).unwrap();
                let mut corners = [POINT { x: r.left, y: r.top }, POINT { x: r.right, y: r.bottom }];
                for p in &mut corners {
                    assert!(ScreenToClient(w.hwnd, p).as_bool());
                }
                let rect = RECT { left: corners[0].x, top: corners[0].y, right: corners[1].x, bottom: corners[1].y };
                let texts = if class.eq_ignore_ascii_case("ComboBox") {
                    let n = SendMessageW(h, CB_GETCOUNT, None, None).0;
                    (0..n)
                        .map(|i| {
                            let len = SendMessageW(
                                h,
                                CB_GETLBTEXT,
                                Some(WPARAM(i as usize)),
                                Some(LPARAM(buf.as_mut_ptr() as isize)),
                            );
                            wide_str(&buf, len.0 as i32)
                        })
                        .collect()
                } else {
                    let len = GetWindowTextW(h, &mut buf);
                    vec![wide_str(&buf, len)]
                };
                let style = GetWindowLongW(h, GWL_STYLE) as u32;
                out.push(Placed { hwnd: h, class, style, rect, texts });
                next = GetWindow(h, GW_HWNDNEXT).ok();
            }
        }
        out
    }

    /// The size of `text` on one line in `control`'s font.
    fn text_size(control: HWND, text: &str) -> (i32, i32) {
        unsafe {
            let font = SendMessageW(control, WM_GETFONT, None, None).0;
            let dc = GetDC(Some(control));
            let old = SelectObject(dc, HGDIOBJ(font as *mut _));
            let mut chars: Vec<u16> = text.encode_utf16().collect();
            let mut r = RECT::default();
            DrawTextW(dc, &mut chars, &mut r, DT_CALCRECT | DT_SINGLELINE);
            SelectObject(dc, old);
            ReleaseDC(Some(control), dc);
            (r.right - r.left, r.bottom - r.top)
        }
    }

    fn overlap(a: &RECT, b: &RECT) -> bool {
        a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
    }

    /// Resizing the window gives the room to the file list and the preview: the buttons keep to
    /// the corner, the file column widens, and the window cannot be made smaller than its design.
    #[test]
    fn a_larger_window_gives_the_list_and_the_preview_the_room() {
        let hwnd = open();
        let rect = |h: HWND| {
            let mut r = RECT::default();
            unsafe { GetWindowRect(h, &mut r).unwrap() };
            let mut corners = [POINT { x: r.left, y: r.top }, POINT { x: r.right, y: r.bottom }];
            for p in &mut corners {
                unsafe { assert!(ScreenToClient(hwnd, p).as_bool()) };
            }
            RECT { left: corners[0].x, top: corners[0].y, right: corners[1].x, bottom: corners[1].y }
        };
        let file_column = |list: HWND| unsafe { SendMessageW(list, LVM_GETCOLUMNWIDTH, Some(WPARAM(0)), None).0 };
        let (list, preview, close_button, before_column) = with(|w| {
            (
                rect(w.list),
                rect(w.preview),
                rect(unsafe { GetDlgItem(Some(hwnd), ID_CLOSE).unwrap() }),
                file_column(w.list),
            )
        });
        let mut window = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut window).unwrap() };
        let (ww, wh) = (window.right - window.left, window.bottom - window.top);
        // the window resized as the user would: larger by 300 x 200 pixels (at 96 DPI), as far as
        // the screen allows (Windows keeps a resizable window within it)
        unsafe {
            SetWindowPos(hwnd, None, 0, 0, ww + 300, wh + 200, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE).unwrap()
        };
        let (cw, ch) = client_size(hwnd);
        let (dx, dy) = (cw - WIDTH, ch - HEIGHT);
        assert!(dx > 0 && dy > 0, "the window grew: {cw}x{ch}");
        let (left_dx, right_dx) = (dx / 2, dx - dx / 2);
        with(|w| {
            let (l, p) = (rect(w.list), rect(w.preview));
            assert_eq!(
                (l.right - l.left, l.bottom - l.top),
                (list.right - list.left + left_dx, list.bottom - list.top + dy)
            );
            assert_eq!(
                (p.left, p.right - p.left, p.bottom - p.top),
                (preview.left + left_dx, preview.right - preview.left + right_dx, preview.bottom - preview.top + dy)
            );
            assert_eq!(
                file_column(w.list),
                before_column + left_dx as isize,
                "the file column takes the list's new width"
            );
        });
        let c = rect(unsafe { GetDlgItem(Some(hwnd), ID_CLOSE).unwrap() });
        assert_eq!((c.left, c.top), (close_button.left + dx, close_button.top + dy), "the buttons keep to the corner");
        // the smallest size it can be dragged to is the design
        let mut info = MINMAXINFO::default();
        unsafe { SendMessageW(hwnd, WM_GETMINMAXINFO, None, Some(LPARAM(&mut info as *mut _ as isize))) };
        assert_eq!((info.ptMinTrackSize.x, info.ptMinTrackSize.y), (ww, wh));
        // and back to it, everything is where it was
        unsafe { SetWindowPos(hwnd, None, 0, 0, ww, wh, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE).unwrap() };
        with(|w| assert_eq!((rect(w.list), rect(w.preview), file_column(w.list)), (list, preview, before_column)));
        close();
    }

    /// The window as it is built at 100, 125, 150 and 200 % in both languages (hidden, never
    /// shown): every label, check box, button and format name fits on one line in its control,
    /// no two controls overlap, everything is inside the window, the list's columns fill it
    /// without a horizontal scroll bar, and the lines the window writes fit where they go.
    #[test]
    fn everything_fits_at_every_dpi_in_both_languages() {
        controls::init_common_controls();
        for dpi in [96, 120, 144, 192] {
            let px = |v: i32| controls::scale(v, dpi);
            for s in [&crate::i18n::KO, &crate::i18n::EN] {
                let w = create(HWND::default(), dpi, s, choices()).expect("batch window");
                let check_w = unsafe { GetSystemMetricsForDpi(SM_CXMENUCHECK, dpi) };
                let arrow_w = unsafe { GetSystemMetricsForDpi(SM_CXVSCROLL, dpi) };
                // as designed and resized larger, with each format's own options showing in turn
                let sizes = |c| [(c, (0, 0)), (c, (360, 240)), (c, (1, 999))];
                for ((index, choice), extra) in w.choices.iter().enumerate().flat_map(sizes) {
                    let client = RECT { left: 0, top: 0, right: px(WIDTH + extra.0), bottom: px(HEIGHT + extra.1) };
                    arrange(&w, (client.right, client.bottom));
                    let at = format!("{} at {dpi} DPI, {}, {extra:?} larger", s.batch_title, choice.format);
                    unsafe { SendMessageW(w.format, CB_SETCURSEL, Some(WPARAM(index)), None) };
                    show_options(&w);
                    let all: Vec<Placed> = placed(&w).into_iter().filter(|c| c.style & WS_VISIBLE.0 != 0).collect();
                    assert!(all.len() > 28 + choice.extras().count(), "{at}: {} controls", all.len());
                    for c in &all {
                        let r = &c.rect;
                        let (cw, ch) = (r.right - r.left, r.bottom - r.top);
                        assert!(
                            r.left >= 0 && r.top >= 0 && r.right <= client.right && r.bottom <= client.bottom,
                            "{at}: {} {:?} outside the window: {r:?}",
                            c.class,
                            c.texts
                        );
                        let (room, kind) = match c.class.to_ascii_lowercase().as_str() {
                            "static" => (cw, "label"),
                            "button" if c.style & 0xf == BS_AUTOCHECKBOX as u32 => (cw - check_w - px(6), "check box"),
                            "button" => (cw - px(10), "button"),
                            "combobox" => (cw - arrow_w - px(8), "list item"),
                            _ => continue,
                        };
                        for text in c.texts.iter().filter(|t| !t.is_empty()) {
                            let (tw, th) = text_size(c.hwnd, text);
                            assert!(tw <= room, "{at}: {kind} {text:?} is {tw} px wide in {room} px");
                            assert!(th <= ch, "{at}: {kind} {text:?} is {th} px tall in {ch} px");
                        }
                    }
                    for (i, a) in all.iter().enumerate() {
                        for b in &all[i + 1..] {
                            // a drop-down list's rectangle is its open height: compare its closed row
                            let row = |p: &Placed| match p.class.eq_ignore_ascii_case("ComboBox") {
                                true => RECT { bottom: p.rect.top + px(24), ..p.rect },
                                false => p.rect,
                            };
                            assert!(
                                !overlap(&row(a), &row(b)),
                                "{at}: {:?} {:?} overlaps {:?} {:?}",
                                a.texts,
                                a.rect,
                                b.texts,
                                b.rect
                            );
                        }
                    }
                }
                // the checks below are on the window as designed: its tightest
                arrange(&w, (px(WIDTH), px(HEIGHT)));
                let at = format!("{} at {dpi} DPI", s.batch_title);
                // the columns: all three inside the list, leaving the vertical scroll bar its room
                let columns: i32 = column_widths(LEFT_W).iter().map(|c| px(*c)).sum();
                assert!(columns + arrow_w <= px(LEFT_W), "{at}: columns {columns} px in {} px", px(LEFT_W));
                assert!(column_widths(LEFT_W)[0] >= 240, "the file column keeps most of the list");

                let fits = |control: HWND, lines: &[String]| {
                    let mut room = RECT::default();
                    unsafe { GetClientRect(control, &mut room).unwrap() };
                    for line in lines {
                        let (tw, th) = text_size(control, line);
                        assert!(tw <= room.right && th <= room.bottom, "{at}: {line:?} is {tw}x{th} px in {room:?}");
                    }
                };
                // the status line: progress and both endings with large counts, and what Stop says
                let big = batch::Progress {
                    listed: true,
                    total: 1_000_000,
                    converted: 800_000,
                    skipped: 150_000,
                    failed: 50_000,
                    unlisted: 0,
                };
                let ended = iv_pipeline::batch::Summary {
                    total: 1_000_000,
                    converted: 500_000,
                    skipped: 150_000,
                    failed: 50_000,
                    not_started: 0,
                    elapsed: std::time::Duration::from_secs(86_400),
                };
                let stopped = iv_pipeline::batch::Summary { not_started: 300_000, ..ended };
                fits(
                    w.status,
                    &[
                        batch::progress_text(&batch::Progress::default(), s),
                        batch::progress_text(&big, s),
                        batch::summary_text(&ended, s),
                        batch::summary_text(&stopped, s),
                        batch::summary_text(&iv_pipeline::batch::Summary::default(), s),
                        s.batch_stopping.to_string(),
                        batch::FormError::NoSource.message(s),
                        batch::FormError::ArchiveNeedsOutput.message(s),
                    ],
                );
                // the line above the list, for a very large folder
                let huge =
                    Row { path: "a".into(), name: "a".into(), len: Some(u64::MAX / 4), state: RowState::Waiting };
                let many = vec![huge; 3];
                fits(w.summary, &[batch::files_summary(&many, s), s.batch_listing.into(), s.batch_no_images.into()]);
                // the lines under the preview, for the largest image the viewer opens
                let image = iv_core::ImageBuf::new(1, 1, iv_core::PixelFormat::Rgba8, vec![0; 4]).unwrap();
                let shape =
                    Shape { width: 65_535, height: 65_535, format: FormatId::OpenExr, bytes: Some(900_000_000_000) };
                let result = Shape { format: FormatId::Jxl, bytes: Some(899_000_000_000), ..shape };
                let (first, second) = batch::preview_lines(&Preview { image, source: shape, result: Some(result) }, s);
                fits(w.info[0], &[first, s.batch_preview_loading.to_string()]);
                fits(w.info[1], &[second]);
                // the status column shows every outcome that is not a file's own error text
                let status_room = px(STATUS_COLUMN) - px(14);
                for state in [
                    RowState::Converted { bytes: Some(123_456_789), lossless: true },
                    RowState::Converted { bytes: Some(123_456_789), lossless: false },
                    RowState::Skipped,
                ] {
                    let text = batch::state_text(&state, s);
                    let (tw, _) = text_size(w.list, &text);
                    assert!(tw <= status_room, "{at}: status {text:?} is {tw} px wide in {status_room} px");
                }
                unsafe { DestroyWindow(w.hwnd).unwrap() };
            }
        }
    }
}

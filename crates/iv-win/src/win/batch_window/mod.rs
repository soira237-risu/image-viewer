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
//! [`UiEvent::BatchList`]: crate::win::UiEvent::BatchList
//! [`UiEvent::BatchPreview`]: crate::win::UiEvent::BatchPreview
//! [`UiEvent::BatchStart`]: crate::win::UiEvent::BatchStart
//!
//! Under the format and its quality come rows for the options only that format has (AVIF's
//! speed, bit depth and chroma subsampling, JPEG XL's effort and progressive decoding, PNG's compression):
//! they are made from what the encoder declares ([`form::show_options`]), not written per format.
//!
//! The list is a virtual list view (`LVS_OWNERDATA`): it asks for the text of the rows on screen
//! only, so a folder of a hundred thousand images costs no more to show than one of ten.
//!
//! The parts: `create` builds the window and its controls, `layout` places them for the
//! window's size and DPI, `list` answers the file list, `preview` holds and paints the preview
//! pane, `form` keeps the fields in step with the chosen format and reads them, and `wndproc`
//! routes the window's messages. What the app calls is here.

mod create;
mod form;
mod layout;
mod list;
mod preview;
#[cfg(test)]
mod tests;
mod wndproc;

use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::Controls::{LVM_REDRAWITEMS, LVM_SETITEMCOUNT, PBM_SETPOS, PBM_SETRANGE32};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CB_GETCURSEL, IsWindowVisible, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, SendMessageW, SetTimer, ShowWindow,
};

use iv_codec::encode::{OptionKind, OptionSpec};
use iv_core::FormatId;
use iv_pipeline::batch::Found;

use crate::batch::{self, FormatChoice, Row, RowState};
use crate::i18n::{Strings, fill};
use crate::win::controls;
use create::create;
use form::{request_list, show_options, sync_enabled};
use list::{COLUMNS, select_row, set_column};
use preview::request_preview;
pub use preview::set_preview;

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

/// A label in the current language, so controls can be relabelled when it changes.
type Text = fn(&Strings) -> &'static str;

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
/// ([`form::show_options`]).
#[derive(Clone, Copy)]
struct Slot {
    label: HWND,
    number: HWND,
    hint: HWND,
    combo: HWND,
    check: HWND,
}

impl Slot {
    /// What the row holds for `spec`, as [`batch::Form::options`] takes it.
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

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
    /// Whether the window has the viewer's look (see [`crate::win::theme::enabled`]).
    static THEMED: Cell<bool> = const { Cell::new(false) };
    /// A conversion is running: the form is off and Stop is on.
    static RUNNING: Cell<bool> = const { Cell::new(false) };
    /// Set while the window changes its own controls, so the notifications that causes are ignored.
    static SYNCING: Cell<bool> = const { Cell::new(false) };
    /// The language the window is labelled in.
    static STRINGS: Cell<&'static Strings> = const { Cell::new(&crate::i18n::KO) };
    /// The list's rows: the list view asks for the ones on screen.
    static ROWS: RefCell<Vec<Row>> = const { RefCell::new(Vec::new()) };
}

pub fn hwnd() -> Option<HWND> {
    with_window(|w| w.hwnd)
}

/// Runs `f` on the window if it exists (it stays borrowed while `f` runs).
fn with_window<R>(f: impl FnOnce(&Window) -> R) -> Option<R> {
    WINDOW.with(|w| w.borrow().as_ref().map(f))
}

/// The language the window is labelled in.
fn strings() -> &'static Strings {
    STRINGS.with(Cell::get)
}

/// Whether the window has the dark look.
fn themed() -> bool {
    THEMED.with(Cell::get)
}

/// Whether a conversion is running.
fn running() -> bool {
    RUNNING.with(Cell::get)
}

/// Whether the window is changing its own controls (their notifications are then ignored).
fn syncing() -> bool {
    SYNCING.with(Cell::get)
}

/// Runs `f`, which changes the window's own controls, with their notifications ignored.
fn quietly<R>(f: impl FnOnce() -> R) -> R {
    let was = SYNCING.with(|c| c.replace(true));
    let result = f();
    SYNCING.with(|c| c.set(was));
    result
}

fn selected(combo: HWND) -> Option<usize> {
    usize::try_from(unsafe { SendMessageW(combo, CB_GETCURSEL, None, None).0 }).ok()
}

/// Starts (again) the wait after which the list or the preview is brought up to date.
fn schedule(hwnd: HWND, timer: usize, delay: u32) {
    unsafe {
        SetTimer(Some(hwnd), timer, delay, None);
    }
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
    let running = running();
    if !running && !start.source.is_empty() {
        with_window(|w| {
            quietly(|| {
                controls::set_text(w.source, &start.source);
                controls::set_text(w.out, &start.out_dir);
            })
        });
    }
    sync_enabled();
    if !running {
        request_list();
    }
}

/// Brings the window (if it exists) into the theme's palette in use; a preview on screen is
/// made again, as its transparent parts show the pane's colour.
pub fn apply_theme() {
    let Some(h) = hwnd() else { return };
    if !themed() {
        return;
    }
    crate::win::theme::refresh_window(h, crate::win::theme::Backdrop::Mica);
    if unsafe { IsWindowVisible(h) }.as_bool() {
        request_preview();
    }
}

pub fn hide() {
    if let Some(h) = hwnd() {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

/// The line above the list (while the files are being listed, or when they could not be).
pub fn set_summary(text: &str) {
    with_window(|w| controls::set_text(w.summary, text));
}

/// The list's files, nothing converted yet: the first one is chosen, so the preview shows
/// something at once.
pub fn set_files(files: &[Found]) {
    let rows = batch::rows(files);
    let summary = batch::files_summary(&rows, strings());
    let count = rows.len();
    ROWS.with(|r| *r.borrow_mut() = rows);
    with_window(|w| {
        controls::set_text(w.summary, &summary);
        quietly(|| unsafe {
            SendMessageW(w.list, LVM_SETITEMCOUNT, Some(WPARAM(count)), None);
            select_row(w.list, (count > 0).then_some(0));
            let _ = InvalidateRect(Some(w.list), None, true);
        });
    });
    request_preview();
}

/// File `index` of the list has been gone through.
pub fn set_row(index: usize, state: RowState) {
    let known = ROWS.with(|r| r.borrow_mut().get_mut(index).map(|row| row.state = state).is_some());
    if !known {
        return;
    }
    with_window(|w| unsafe {
        SendMessageW(w.list, LVM_REDRAWITEMS, Some(WPARAM(index)), Some(LPARAM(index as isize)));
    });
}

/// A conversion started (`true`) or ended: the form goes off and Stop on, or back.
pub fn set_running(running: bool) {
    RUNNING.with(|r| r.set(running));
    sync_enabled();
}

/// The line under the progress bar.
pub fn set_status(text: &str) {
    with_window(|w| controls::set_text(w.status, text));
}

/// The bar: `done` of `total` files (an empty bar while the total is not known).
pub fn set_progress(done: usize, total: usize) {
    let cap = |n: usize| n.min(i32::MAX as usize) as isize;
    with_window(|w| unsafe {
        SendMessageW(w.progress, PBM_SETRANGE32, Some(WPARAM(0)), Some(LPARAM(cap(total.max(1)))));
        SendMessageW(w.progress, PBM_SETPOS, Some(WPARAM(cap(done) as usize)), None);
    });
}

/// Relabels the window (if it exists) in another language: labels, the list's columns and rows,
/// the line above the list and what the preview says. The status line stays as it was written.
pub fn set_language(s: &'static Strings) {
    STRINGS.with(|c| c.set(s));
    let exists = with_window(|w| {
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
    })
    .is_some();
    // the lines under the picture, or the pane's message, are worded again
    if exists {
        request_preview();
    }
}

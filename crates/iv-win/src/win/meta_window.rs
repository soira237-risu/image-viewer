//! The image info window (`I`, or the info button on the floating toolbar): three tabs over the
//! current image's metadata, following it from image to image while open.
//!
//! - **AI · NovelAI**, in NAIS3's two columns: the generation settings as a list on the left
//!   (with Copy seed / Copy params under it), the prompt, the negative prompt (UC) and the V4
//!   character prompts on the right, each with its own Copy button.
//! - **File · EXIF**: the file, the picture (size, depth, profile, HDR) and the camera fields.
//! - **Raw**: every text chunk (JSON pretty-printed), the stealth payload and the XMP packet.
//!
//! An owned, resizable dialog-style window like the batch window (no taskbar button, the
//! Windows 11 close button, the Mica backdrop, both palettes). What it shows comes from
//! [`crate::meta`]; the metadata is read on a worker thread by the app.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

use iv_codec::Metadata;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    COLOR_BTNFACE, CreateFontIndirectW, DeleteObject, HBRUSH, HFONT, RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE,
    RedrawWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::{SS_ENDELLIPSIS, SS_NOPREFIX};
use windows::Win32::UI::Controls::{
    EM_SETLIMITTEXT, LVCF_TEXT, LVCF_WIDTH, LVCOLUMNW, LVIF_TEXT, LVITEMW, LVM_DELETEALLITEMS, LVM_INSERTCOLUMNW,
    LVM_INSERTITEMW, LVM_SETCOLUMNW, LVM_SETCOLUMNWIDTH, LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETITEMTEXTW,
    LVS_EX_DOUBLEBUFFER, LVS_EX_FULLROWSELECT, LVS_EX_LABELTIP, LVS_NOSORTHEADER, LVS_REPORT, LVS_SHOWSELALWAYS,
    LVS_SINGLESEL, NM_CUSTOMDRAW, NMHDR, TCIF_TEXT, TCITEMW, TCM_GETCURSEL, TCM_GETITEMRECT, TCM_INSERTITEMW,
    TCM_SETCURSEL, TCM_SETITEMW, TCN_SELCHANGE, WC_LISTVIEWW, WC_TABCONTROLW,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, PWSTR, w};

use super::controls::{self, Builder, scale};
use super::{UiEvent, post_ui, shell, theme, wide};
use crate::i18n::{Strings, fill};
use crate::meta;

/// Client size at 96 DPI: what the window opens at, and the smallest it can be made.
const WIDTH: i32 = 900;
const HEIGHT: i32 = 620;
const MIN_WIDTH: i32 = 640;
const MIN_HEIGHT: i32 = 440;
const MARGIN: i32 = 12;
const BUTTON_H: i32 = 26;
const COPY_W: i32 = 72;
const STATUS_H: i32 = 18;
/// The share of the width the settings list takes (NAIS3's left column).
const LEFT_SHARE: f64 = 0.42;

const ID_TABS: i32 = 100;
const ID_LIST: i32 = 101;
const ID_PROMPT: i32 = 110;
const ID_NEGATIVE: i32 = 111;
const ID_CHARACTERS: i32 = 112;
const ID_COPY_PROMPT: i32 = 120;
const ID_COPY_NEGATIVE: i32 = 121;
const ID_COPY_CHARACTERS: i32 = 122;
const ID_COPY_SEED: i32 = 123;
const ID_COPY_PARAMS: i32 = 124;
const ID_FILE: i32 = 130;
const ID_COPY_FILE: i32 = 131;
const ID_RAW: i32 = 140;
const ID_COPY_RAW: i32 = 141;
/// Esc in a window driven by `IsDialogMessageW` (and a multi-line field's Esc, which closes).
const ID_CANCEL: i32 = 2;

const TAB_AI: usize = 0;
const TAB_FILE: usize = 1;
const TAB_RAW: usize = 2;

struct Window {
    hwnd: HWND,
    tabs: HWND,
    list: HWND,
    /// "No AI generation data" on the AI tab.
    no_ai: HWND,
    copy_seed: HWND,
    copy_params: HWND,
    /// Prompt, negative prompt, characters: (label, copy button, field).
    sections: [(HWND, HWND, HWND); 3],
    file: HWND,
    copy_file: HWND,
    raw: HWND,
    copy_raw: HWND,
    status: HWND,
    layout: controls::Layout,
    mono: Cell<HFONT>,
    dpi: Cell<u32>,
}

/// What the window shows.
enum Shown {
    Nothing,
    Loading(PathBuf),
    Failed(PathBuf, String),
    Ready(PathBuf, Box<Metadata>),
}

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
    static SHOWN: RefCell<Shown> = const { RefCell::new(Shown::Nothing) };
    static STRINGS: Cell<&'static Strings> = Cell::new(&crate::i18n::KO);
    /// Whether the window has the viewer's look (see [`theme::enabled`]).
    static THEMED: Cell<bool> = const { Cell::new(false) };
}

pub fn hwnd() -> Option<HWND> {
    WINDOW.with(|w| w.borrow().as_ref().map(|w| w.hwnd))
}

fn with_window<R>(f: impl FnOnce(&Window) -> R) -> Option<R> {
    WINDOW.with(|w| w.borrow().as_ref().map(f))
}

fn t() -> &'static Strings {
    STRINGS.with(Cell::get)
}

/// The message font at `dpi` in Consolas, for the raw JSON.
fn mono_font(dpi: u32) -> HFONT {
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
        let mut lf = m.lfMessageFont;
        let face: Vec<u16> = "Consolas".encode_utf16().collect();
        lf.lfFaceName = [0; 32];
        lf.lfFaceName[..face.len()].copy_from_slice(&face);
        CreateFontIndirectW(&lf)
    }
}

fn set_tab_title(tabs: HWND, index: usize, title: &str, insert: bool) {
    let mut text = wide(title);
    let item = TCITEMW { mask: TCIF_TEXT, pszText: PWSTR(text.as_mut_ptr()), ..Default::default() };
    let msg = if insert { TCM_INSERTITEMW } else { TCM_SETITEMW };
    unsafe {
        SendMessageW(tabs, msg, Some(WPARAM(index)), Some(LPARAM(&item as *const TCITEMW as isize)));
    }
}

fn set_column(list: HWND, index: usize, title: &str, insert: bool) {
    let mut text = wide(title);
    let col =
        LVCOLUMNW { mask: LVCF_TEXT | LVCF_WIDTH, cx: 120, pszText: PWSTR(text.as_mut_ptr()), ..Default::default() };
    let msg = if insert { LVM_INSERTCOLUMNW } else { LVM_SETCOLUMNW };
    let col = if insert { col } else { LVCOLUMNW { mask: LVCF_TEXT, ..col } };
    unsafe {
        SendMessageW(list, msg, Some(WPARAM(index)), Some(LPARAM(&col as *const _ as isize)));
    }
}

/// The outer size of a window of these styles whose client area is `client` (96-DPI units).
fn outer_size(style: WINDOW_STYLE, ex: WINDOW_EX_STYLE, dpi: u32, client: (i32, i32)) -> (i32, i32) {
    let mut r = RECT { left: 0, top: 0, right: scale(client.0, dpi), bottom: scale(client.1, dpi) };
    unsafe {
        let _ = AdjustWindowRectExForDpi(&mut r, style, false, ex, dpi);
    }
    (r.right - r.left, r.bottom - r.top)
}

fn create(owner: HWND, t: &'static Strings) -> windows::core::Result<Window> {
    STRINGS.with(|c| c.set(t));
    let themed = theme::enabled();
    THEMED.with(|c| c.set(themed));
    unsafe {
        let instance = GetModuleHandleW(None).expect("module handle");
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("iv-meta"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: if themed {
                theme::window_brush()
            } else {
                HBRUSH((COLOR_BTNFACE.0 + 1) as usize as *mut _)
            },
            ..Default::default()
        };
        RegisterClassW(&class);
        let dpi = if owner.is_invalid() { 96 } else { GetDpiForWindow(owner).max(96) };
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MAXIMIZEBOX;
        let ex = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;
        let (w, h) = outer_size(style, ex, dpi, (WIDTH, HEIGHT));
        let mut o = RECT::default();
        if !owner.is_invalid() {
            let _ = GetWindowRect(owner, &mut o);
        }
        let title = wide(t.meta_title);
        let hwnd = CreateWindowExW(
            ex,
            w!("iv-meta"),
            PCWSTR(title.as_ptr()),
            style,
            (o.left + o.right - w) / 2,
            (o.top + o.bottom - h) / 2,
            w,
            h,
            (!owner.is_invalid()).then_some(owner),
            None,
            Some(instance.into()),
            None,
        )?;
        if themed {
            theme::style_window(hwnd, theme::Backdrop::Mica);
        }
        // positions are set by `arrange`; the builder gives each control its font and DPI
        let b = Builder::new(hwnd, dpi);
        let tabs = b.add(WC_TABCONTROLW, "", WS_TABSTOP.0 | WS_CLIPSIBLINGS.0, 0, 0, 100, 30, ID_TABS)?;
        for (i, title) in [t.meta_tab_ai, t.meta_tab_file, t.meta_tab_raw].into_iter().enumerate() {
            set_tab_title(tabs, i, title, true);
        }
        if themed {
            theme::tab_strip(tabs);
        }
        let list_style = LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS | LVS_NOSORTHEADER | WS_TABSTOP.0 | WS_BORDER.0;
        let list = b.add(WC_LISTVIEWW, "", list_style, 0, 0, 100, 100, ID_LIST)?;
        let ex_style = (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_LABELTIP) as isize;
        SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, Some(WPARAM(ex_style as usize)), Some(LPARAM(ex_style)));
        set_column(list, 0, t.meta_col_name, true);
        set_column(list, 1, t.meta_col_value, true);
        if themed {
            theme::theme_list_view(list);
        }
        let label = |text: &str| b.add(w!("STATIC"), text, SS_NOPREFIX.0 | SS_ENDELLIPSIS.0, 0, 0, 100, 18, 0);
        let button = |text: &str, id| {
            b.add(w!("BUTTON"), text, (BS_PUSHBUTTON | WS_TABSTOP.0 as i32) as u32, 0, 0, 80, BUTTON_H, id)
        };
        let field = |id| -> windows::core::Result<HWND> {
            let style = ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL | ES_NOHIDESEL;
            let style = style as u32 | WS_VSCROLL.0 | WS_TABSTOP.0 | WS_BORDER.0;
            let h = b.add(w!("EDIT"), "", style, 0, 0, 100, 100, id)?;
            // no limit on how much text it holds (prompts, workflows)
            SendMessageW(h, EM_SETLIMITTEXT, Some(WPARAM(0)), None);
            if themed {
                theme::theme_control(h);
            }
            Ok(h)
        };
        let no_ai = label(t.meta_no_ai)?;
        let copy_seed = button(t.meta_copy_seed, ID_COPY_SEED)?;
        let copy_params = button(t.meta_copy_params, ID_COPY_PARAMS)?;
        let mut sections = Vec::new();
        for (title, copy, edit) in [
            (t.meta_prompt, ID_COPY_PROMPT, ID_PROMPT),
            (t.meta_negative, ID_COPY_NEGATIVE, ID_NEGATIVE),
            (t.meta_characters, ID_COPY_CHARACTERS, ID_CHARACTERS),
        ] {
            sections.push((label(title)?, button(t.meta_copy, copy)?, field(edit)?));
        }
        let file = field(ID_FILE)?;
        let copy_file = button(t.meta_copy, ID_COPY_FILE)?;
        let raw = field(ID_RAW)?;
        let copy_raw = button(t.meta_copy_all, ID_COPY_RAW)?;
        let status = label("")?;
        let mono = mono_font(dpi);
        SendMessageW(raw, WM_SETFONT, Some(WPARAM(mono.0 as usize)), Some(LPARAM(1)));
        let window = Window {
            hwnd,
            tabs,
            list,
            no_ai,
            copy_seed,
            copy_params,
            sections: [sections[0], sections[1], sections[2]],
            file,
            copy_file,
            raw,
            copy_raw,
            status,
            layout: b.finish(),
            mono: Cell::new(mono),
            dpi: Cell::new(dpi),
        };
        arrange(&window);
        Ok(window)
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

fn place(h: HWND, [x, y, w, hh]: [i32; 4]) {
    unsafe {
        let _ = SetWindowPos(h, None, x, y, w.max(0), hh.max(0), SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

fn show_control(h: HWND, on: bool) {
    unsafe {
        let _ = ShowWindow(h, if on { SW_SHOWNA } else { SW_HIDE });
    }
}

fn selected_tab(w: &Window) -> usize {
    usize::try_from(unsafe { SendMessageW(w.tabs, TCM_GETCURSEL, None, None).0 }).unwrap_or(TAB_AI)
}

/// What the AI tab holds: whether there is AI metadata, and whether it has characters.
fn ai_state() -> (bool, bool) {
    SHOWN.with(|s| match &*s.borrow() {
        Shown::Ready(_, m) => {
            (m.ai.is_some(), m.ai.as_ref().is_some_and(|ai| !meta::characters_text(ai, t()).is_empty()))
        }
        _ => (false, false),
    })
}

/// Lays the controls out for the window's size: the tabs on top, the status line at the
/// bottom, and the chosen tab's page between them. The AI page is NAIS3's: the settings list on
/// the left (about two fifths), the prompts on the right sharing its height.
fn arrange(w: &Window) {
    let dpi = w.dpi.get();
    let s = |v: i32| scale(v, dpi);
    let (cw, ch) = client_size(w.hwnd);
    let m = s(MARGIN);
    // the tab strip exactly as tall as its titles
    let mut item = RECT::default();
    unsafe {
        SendMessageW(w.tabs, TCM_GETITEMRECT, Some(WPARAM(0)), Some(LPARAM(&mut item as *mut RECT as isize)));
    }
    let tabs_h = if item.bottom > 0 { item.bottom + 2 } else { s(30) };
    place(w.tabs, [m, m, cw - 2 * m, tabs_h]);
    let top = m + tabs_h + s(8);
    let status_y = ch - m - s(STATUS_H);
    place(w.status, [m, status_y, cw - 2 * m, s(STATUS_H)]);
    let bottom = status_y - s(6);
    let (btn_h, copy_w) = (s(BUTTON_H), s(COPY_W));
    let tab = selected_tab(w);
    let (has_ai, has_chars) = ai_state();

    // AI: the list and its two buttons on the left
    let left_w = (f64::from(cw - 3 * m) * LEFT_SHARE).round() as i32;
    let list_h = bottom - top - btn_h - s(6);
    place(w.list, [m, top, left_w, list_h]);
    let half = (left_w - s(6)) / 2;
    place(w.copy_seed, [m, bottom - btn_h, half, btn_h]);
    place(w.copy_params, [m + half + s(6), bottom - btn_h, left_w - half - s(6), btn_h]);
    unsafe {
        let name = (left_w * 2 / 5).max(s(90));
        SendMessageW(w.list, LVM_SETCOLUMNWIDTH, Some(WPARAM(0)), Some(LPARAM(name as isize)));
        let mut lr = RECT::default();
        let _ = GetClientRect(w.list, &mut lr);
        let value = (lr.right - name).max(s(80));
        SendMessageW(w.list, LVM_SETCOLUMNWIDTH, Some(WPARAM(1)), Some(LPARAM(value as isize)));
    }
    place(w.no_ai, [m, top, cw - 2 * m, s(40)]);
    // the prompts on the right: heading rows, then the fields sharing what is left
    let right_x = 2 * m + left_w;
    let right_w = cw - m - right_x;
    let shares: &[f64] = if has_chars { &[0.42, 0.28, 0.30] } else { &[0.6, 0.4] };
    let gap = s(8);
    let head = btn_h + s(4);
    let room = (bottom - top - shares.len() as i32 * head - (shares.len() as i32 - 1) * gap).max(s(40));
    let mut y = top;
    for (i, &(label, copy, field)) in w.sections.iter().enumerate() {
        let Some(share) = shares.get(i) else {
            continue;
        };
        let h = if i + 1 == shares.len() { bottom - y - head } else { (f64::from(room) * share).round() as i32 };
        place(label, [right_x, y + (btn_h - s(18)) / 2, right_w - copy_w - s(8), s(18)]);
        place(copy, [right_x + right_w - copy_w, y, copy_w, btn_h]);
        place(field, [right_x, y + head, right_w, h]);
        y += head + h + gap;
    }

    // File and Raw: a field over the whole page, its Copy button under it on the right
    for (field, copy, wide_button) in [(w.file, w.copy_file, false), (w.raw, w.copy_raw, true)] {
        let bw = if wide_button { s(COPY_W + 28) } else { copy_w };
        place(field, [m, top, cw - 2 * m, bottom - top - btn_h - s(6)]);
        place(copy, [cw - m - bw, bottom - btn_h, bw, btn_h]);
    }

    // only the chosen page shows
    let ai_page = tab == TAB_AI;
    for h in [w.list, w.copy_seed, w.copy_params] {
        show_control(h, ai_page && has_ai);
    }
    show_control(w.no_ai, ai_page && !has_ai);
    for (i, &(label, copy, field)) in w.sections.iter().enumerate() {
        let on = ai_page && has_ai && (i < 2 || has_chars);
        for h in [label, copy, field] {
            show_control(h, on);
        }
    }
    for h in [w.file, w.copy_file] {
        show_control(h, tab == TAB_FILE);
    }
    for h in [w.raw, w.copy_raw] {
        show_control(h, tab == TAB_RAW);
    }
    unsafe {
        let _ = RedrawWindow(Some(w.hwnd), None, None, RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN);
    }
}

fn set_field(h: HWND, text: &str) {
    controls::set_text(h, &meta::crlf(text));
}

fn fill_list(list: HWND, rows: &[(String, String)]) {
    unsafe {
        SendMessageW(list, LVM_DELETEALLITEMS, None, None);
        for (i, (name, value)) in rows.iter().enumerate() {
            let mut name = wide(name);
            let mut value = wide(value);
            let item =
                LVITEMW { mask: LVIF_TEXT, iItem: i as i32, pszText: PWSTR(name.as_mut_ptr()), ..Default::default() };
            let at = SendMessageW(list, LVM_INSERTITEMW, None, Some(LPARAM(&item as *const _ as isize))).0;
            if at < 0 {
                continue;
            }
            let sub = LVITEMW { iSubItem: 1, pszText: PWSTR(value.as_mut_ptr()), ..Default::default() };
            SendMessageW(list, LVM_SETITEMTEXTW, Some(WPARAM(at as usize)), Some(LPARAM(&sub as *const _ as isize)));
        }
    }
}

/// `Image info — name.png`.
fn title(t: &Strings, path: Option<&Path>) -> String {
    match path.and_then(Path::file_name) {
        Some(name) => format!("{} — {}", t.meta_title, name.to_string_lossy()),
        None => t.meta_title.to_string(),
    }
}

/// Puts what [`SHOWN`] holds into the controls; with `pick_tab`, the AI tab when there is AI
/// metadata and the file tab otherwise (the raw tab stays chosen).
fn render(pick_tab: bool) {
    let t = t();
    with_window(|w| {
        // the title names the image the window is about
        let path = SHOWN.with(|s| match &*s.borrow() {
            Shown::Nothing => None,
            Shown::Loading(p) | Shown::Failed(p, _) | Shown::Ready(p, _) => Some(p.clone()),
        });
        controls::set_text(w.hwnd, &title(t, path.as_deref()));
        SHOWN.with(|s| match &*s.borrow() {
            Shown::Nothing => {
                fill_list(w.list, &[]);
                for (_, _, f) in w.sections {
                    set_field(f, "");
                }
                set_field(w.file, "");
                set_field(w.raw, "");
                controls::set_text(w.status, t.meta_nothing);
            }
            // the previous image's information stays up until this one's is read
            Shown::Loading(_) => controls::set_text(w.status, t.meta_loading),
            Shown::Failed(path, e) => {
                fill_list(w.list, &[]);
                for (_, _, f) in w.sections {
                    set_field(f, "");
                }
                set_field(w.file, &path.display().to_string());
                set_field(w.raw, "");
                controls::set_text(w.status, &fill(t.meta_failed, &[("error", e)]));
            }
            Shown::Ready(path, m) => {
                match &m.ai {
                    Some(ai) => {
                        fill_list(w.list, &meta::ai_rows(ai, t));
                        set_field(w.sections[0].2, &meta::prompt_text(ai, t));
                        set_field(w.sections[1].2, ai.negative_prompt());
                        set_field(w.sections[2].2, &meta::characters_text(ai, t));
                        controls::set_text(w.status, &meta::summary(ai, t));
                    }
                    None => {
                        fill_list(w.list, &[]);
                        for (_, _, f) in w.sections {
                            set_field(f, "");
                        }
                        controls::set_text(w.status, "");
                    }
                }
                set_field(w.file, &meta::file_report(m, path, t));
                set_field(w.raw, &meta::raw_report(m, t));
                if pick_tab && selected_tab(w) != TAB_RAW {
                    let tab = if m.ai.is_some() { TAB_AI } else { TAB_FILE };
                    unsafe {
                        SendMessageW(w.tabs, TCM_SETCURSEL, Some(WPARAM(tab)), None);
                    }
                }
            }
        });
        arrange(w);
    });
}

/// Shows the window (creating it on first use). With `activate` false it does not take focus.
pub fn show(owner: HWND, t: &'static Strings, activate: bool) -> Result<(), String> {
    if hwnd().is_none() {
        let w = create(owner, t).map_err(|e| fill(t.meta_window_error, &[("error", &e.to_string())]))?;
        WINDOW.with(|c| *c.borrow_mut() = Some(w));
        render(true);
    }
    if let Some(h) = hwnd() {
        unsafe {
            let _ = ShowWindow(h, if activate { SW_SHOW } else { SW_SHOWNOACTIVATE });
        }
    }
    Ok(())
}

pub fn hide() {
    if let Some(h) = hwnd() {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

/// No image is open.
pub fn set_nothing() {
    SHOWN.with(|s| *s.borrow_mut() = Shown::Nothing);
    render(false);
}

/// The metadata of `path` is being read.
pub fn set_loading(path: &Path) {
    SHOWN.with(|s| *s.borrow_mut() = Shown::Loading(path.to_path_buf()));
    render(false);
}

/// The metadata of `path` could not be read.
pub fn set_failed(path: &Path, error: String) {
    SHOWN.with(|s| *s.borrow_mut() = Shown::Failed(path.to_path_buf(), error));
    render(false);
}

/// The metadata of `path`, read.
pub fn set_metadata(path: &Path, metadata: Box<Metadata>) {
    SHOWN.with(|s| *s.borrow_mut() = Shown::Ready(path.to_path_buf(), metadata));
    render(true);
}

/// Words everything again in `t`'s language.
pub fn set_language(t: &'static Strings) {
    STRINGS.with(|c| c.set(t));
    with_window(|w| {
        for (i, title) in [t.meta_tab_ai, t.meta_tab_file, t.meta_tab_raw].into_iter().enumerate() {
            set_tab_title(w.tabs, i, title, false);
        }
        set_column(w.list, 0, t.meta_col_name, false);
        set_column(w.list, 1, t.meta_col_value, false);
        controls::set_text(w.no_ai, t.meta_no_ai);
        controls::set_text(w.copy_seed, t.meta_copy_seed);
        controls::set_text(w.copy_params, t.meta_copy_params);
        for ((label, copy, _), title) in w.sections.iter().zip([t.meta_prompt, t.meta_negative, t.meta_characters]) {
            controls::set_text(*label, title);
            controls::set_text(*copy, t.meta_copy);
        }
        controls::set_text(w.copy_file, t.meta_copy);
        controls::set_text(w.copy_raw, t.meta_copy_all);
    });
    render(false);
}

/// Brings the window (if it exists) into the theme's palette in use.
pub fn apply_theme() {
    if let Some(h) = hwnd()
        && THEMED.with(Cell::get)
    {
        theme::refresh_window(h, theme::Backdrop::Mica);
    }
}

/// The text a Copy button copies, and the line that says it was copied.
fn copy_text_for(id: i32) -> Option<(String, &'static str)> {
    let t = t();
    SHOWN.with(|s| {
        let Shown::Ready(path, m) = &*s.borrow() else { return None };
        let ai = m.ai.as_ref();
        let text = match id {
            ID_COPY_PROMPT => (ai?.prompt().to_string(), t.meta_copied_prompt),
            ID_COPY_NEGATIVE => (ai?.negative_prompt().to_string(), t.meta_copied_negative),
            ID_COPY_CHARACTERS => (meta::characters_text(ai?, t), t.meta_copied_characters),
            ID_COPY_SEED => (ai?.seed()?.to_string(), t.meta_copied_seed),
            ID_COPY_PARAMS => (meta::params_text(ai?, t), t.meta_copied_params),
            ID_COPY_FILE => (meta::file_report(m, path, t), t.meta_copied_report),
            ID_COPY_RAW => (meta::raw_report(m, t), t.meta_copied_raw),
            _ => return None,
        };
        Some(text)
    })
}

fn copy(hwnd: HWND, id: i32) {
    let t = t();
    let line = match copy_text_for(id).filter(|(text, _)| !text.is_empty()) {
        Some((text, done)) => match shell::copy_text(hwnd, &meta::crlf(&text)) {
            Ok(()) => done.to_string(),
            Err(e) => fill(t.clipboard_failed, &[("error", &e)]),
        },
        None => t.meta_nothing_to_copy.to_string(),
    };
    with_window(|w| controls::set_text(w.status, &line));
}

/// Whether `hwnd` is an edit control (the read-only fields colour themselves as fields).
fn is_edit(hwnd: HWND) -> bool {
    let mut class = [0u16; 16];
    let n = unsafe { GetClassNameW(hwnd, &mut class) }.max(0) as usize;
    String::from_utf16_lossy(&class[..n]).eq_ignore_ascii_case("edit")
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wp.0 & 0xffff) as i32;
            let code = ((wp.0 >> 16) & 0xffff) as u32;
            match id {
                ID_CANCEL => post_ui(UiEvent::MetaClosed),
                ID_COPY_PROMPT..=ID_COPY_PARAMS | ID_COPY_FILE | ID_COPY_RAW if code == BN_CLICKED => copy(hwnd, id),
                _ => {}
            }
            LRESULT(0)
        }
        WM_NOTIFY => {
            // SAFETY: WM_NOTIFY carries an NMHDR
            let header = unsafe { &*(lp.0 as *const NMHDR) };
            if header.idFrom == ID_TABS as usize && header.code == TCN_SELCHANGE {
                with_window(arrange);
            }
            if header.code == NM_CUSTOMDRAW && THEMED.with(Cell::get) && theme::is_button(header.hwndFrom) {
                // SAFETY: an NM_CUSTOMDRAW notification carries an NMCUSTOMDRAW
                if let Some(r) = unsafe { theme::custom_draw_button(lp) } {
                    return r;
                }
            }
            LRESULT(0)
        }
        // read-only fields send WM_CTLCOLORSTATIC: they keep the field colour
        WM_CTLCOLORSTATIC if THEMED.with(Cell::get) && is_edit(HWND(lp.0 as *mut _)) => {
            theme::ctl_color(WM_CTLCOLOREDIT, wp, lp).unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORBTN if THEMED.with(Cell::get) => {
            theme::ctl_color(msg, wp, lp).unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
        }
        WM_CLOSE => {
            post_ui(UiEvent::MetaClosed);
            LRESULT(0)
        }
        WM_SIZE => {
            with_window(|w| {
                if w.hwnd == hwnd {
                    arrange(w);
                }
            });
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            if let Some(dpi) = with_window(|w| w.dpi.get()) {
                unsafe {
                    let style = WINDOW_STYLE(GetWindowLongW(hwnd, GWL_STYLE) as u32);
                    let ex = WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
                    let (w, h) = outer_size(style, ex, dpi, (MIN_WIDTH, MIN_HEIGHT));
                    let info = &mut *(lp.0 as *mut MINMAXINFO);
                    info.ptMinTrackSize.x = w;
                    info.ptMinTrackSize.y = h;
                }
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            with_window(|w| {
                // fonts at the new DPI (the layout's own positions are replaced right after)
                let dpi = w.layout.dpi_changed(hwnd, wp, lp);
                w.dpi.set(dpi);
                let mono = mono_font(dpi);
                unsafe {
                    SendMessageW(w.raw, WM_SETFONT, Some(WPARAM(mono.0 as usize)), Some(LPARAM(1)));
                }
                let old = w.mono.replace(mono);
                if !old.is_invalid() {
                    unsafe {
                        let _ = DeleteObject(old.into());
                    }
                }
                arrange(w);
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Rows in the settings list (tests).
#[cfg(test)]
fn list_rows(w: &Window) -> usize {
    unsafe { SendMessageW(w.list, windows::Win32::UI::Controls::LVM_GETITEMCOUNT, None, None).0 as usize }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iv_codec::ai_meta::MetaSource;
    use iv_codec::ai_meta::{AiMeta, parse_webui};
    use iv_core::{FormatId, ImageInfo, Orientation};
    use windows::Win32::UI::Controls::LVM_GETBKCOLOR;

    fn visible(h: HWND) -> bool {
        unsafe { GetWindowLongW(h, GWL_STYLE) as u32 & WS_VISIBLE.0 != 0 }
    }

    fn rect(h: HWND) -> RECT {
        let mut r = RECT::default();
        unsafe {
            let _ = GetWindowRect(h, &mut r);
        }
        r
    }

    fn metadata(ai: Option<AiMeta>) -> Box<Metadata> {
        let info = ImageInfo {
            format: FormatId::Png,
            codec: "image-rs",
            width: 832,
            height: 1216,
            frame_count: Some(1),
            has_alpha: true,
            bits_per_channel: 8,
            orientation: Orientation::Normal,
            icc_profile: None,
            exif: None,
        };
        let mut m = Metadata::build(info, Some(2048), Default::default(), None, || None);
        m.ai = ai;
        Box::new(m)
    }

    /// The window builds hidden as an owned, resizable dialog-style window (not a tool window),
    /// fills its pages, chooses the tab by what the image holds, lays out NAIS3's two columns
    /// at every size it can be made, and takes the other palette when the theme changes.
    #[test]
    fn the_info_window_fills_its_tabs_lays_out_two_columns_and_follows_the_theme() {
        controls::init_common_controls();
        let w = create(HWND::default(), &crate::i18n::EN).expect("info window");
        let hwnd = w.hwnd;
        let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
        assert_eq!(ex & WS_EX_TOOLWINDOW.0, 0, "not a tool window");
        assert_ne!(ex & WS_EX_DLGMODALFRAME.0, 0, "a dialog frame");
        assert_ne!(style & WS_THICKFRAME.0, 0, "resizable");
        let (list, prompt, chars, file, raw) = (w.list, w.sections[0].2, w.sections[2].2, w.file, w.raw);
        WINDOW.with(|c| *c.borrow_mut() = Some(w));

        // WebUI metadata: the AI tab, two prompt sections, no characters
        let webui = parse_webui("a cat\nNegative prompt: dog\nSteps: 20, Seed: 5", MetaSource::PngChunks).unwrap();
        set_metadata(Path::new(r"C:\a\cat.png"), metadata(Some(AiMeta::WebUi(webui))));
        with_window(|w| {
            assert_eq!(selected_tab(w), TAB_AI);
            assert_eq!(list_rows(w), 4, "generator, steps, seed, found in");
            assert!(visible(list) && visible(prompt) && !visible(chars) && !visible(file));
            assert_eq!(controls::long_text(prompt), "a cat");
            assert_eq!(controls::long_text(w.sections[1].2), "dog");
            assert!(controls::long_text(file).contains("Name: cat.png\r\n"));
            assert_eq!(controls::text(w.status), "Stable Diffusion WebUI · PNG text chunks");
            assert_eq!(controls::text(w.hwnd), "Image info — cat.png");
        });
        // the two columns: the list on the left, about two fifths of the width, the prompts
        // to its right; nothing overlaps at the design size and at the smallest size
        for client in [(WIDTH, HEIGHT), (MIN_WIDTH, MIN_HEIGHT), (1400, 900)] {
            unsafe {
                let _ = SetWindowPos(hwnd, None, 0, 0, client.0 + 16, client.1 + 39, SWP_NOMOVE | SWP_NOZORDER);
            }
            with_window(arrange);
            let (l, p, n) = (rect(list), rect(prompt), with_window(|w| rect(w.sections[1].2)).unwrap());
            assert!(l.right < p.left, "{client:?}: list left of the prompt");
            let cw = client_size(hwnd).0;
            let share = f64::from(l.right - l.left) / f64::from(cw);
            assert!((0.33..0.46).contains(&share), "{client:?}: list share {share}");
            assert!(p.bottom < n.top, "{client:?}: prompt above the negative prompt");
            assert!(n.bottom <= rect(with_window(|w| w.status).unwrap()).top, "{client:?}: above the status line");
        }

        // no AI metadata: the file tab is chosen; the raw tab stays chosen once picked
        set_metadata(Path::new("photo.jpg"), metadata(None));
        with_window(|w| {
            assert_eq!(selected_tab(w), TAB_FILE);
            assert!(visible(file) && !visible(list) && !visible(raw));
            unsafe { SendMessageW(w.tabs, TCM_SETCURSEL, Some(WPARAM(TAB_RAW)), None) };
        });
        set_metadata(Path::new("photo2.jpg"), metadata(None));
        with_window(|w| {
            assert_eq!(selected_tab(w), TAB_RAW);
            assert!(visible(raw) && !visible(file));
            assert_eq!(controls::long_text(raw), "The file holds no text metadata");
        });
        // loading keeps what is shown and says so; failing says why
        set_loading(Path::new("next.png"));
        assert_eq!(with_window(|w| controls::text(w.status)).unwrap(), "reading the image info…");
        set_failed(Path::new("next.png"), "broken".into());
        assert_eq!(with_window(|w| controls::text(w.status)).unwrap(), "cannot read the image info: broken");
        // another language words everything again
        set_language(&crate::i18n::KO);
        assert_eq!(with_window(|w| controls::text(w.copy_seed)).unwrap(), "시드 복사");
        set_language(&crate::i18n::EN);

        if THEMED.with(Cell::get) {
            let back = |list: HWND| unsafe { SendMessageW(list, LVM_GETBKCOLOR, None, None) }.0 as u32;
            theme::set_mode(crate::settings::ThemeMode::Light);
            apply_theme();
            assert_eq!(back(list), theme::LIGHT.surface);
            theme::set_mode(crate::settings::ThemeMode::Dark);
            apply_theme();
            assert_eq!(back(list), theme::DARK.surface);
        }
        WINDOW.with(|c| c.borrow_mut().take());
        SHOWN.with(|s| *s.borrow_mut() = Shown::Nothing);
        unsafe { DestroyWindow(hwnd).unwrap() };
    }

    /// At 144 DPI everything is laid out half again as large.
    #[test]
    fn the_layout_scales_with_the_dpi() {
        controls::init_common_controls();
        let w = create(HWND::default(), &crate::i18n::EN).expect("info window");
        let hwnd = w.hwnd;
        w.dpi.set(144);
        arrange(&w);
        let tabs = rect(w.tabs);
        let mut origin = windows::Win32::Foundation::POINT::default();
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut origin);
        }
        assert_eq!(tabs.left - origin.x, scale(MARGIN, 144));
        let copy = rect(w.copy_seed);
        assert_eq!(copy.bottom - copy.top, scale(BUTTON_H, 144));
        unsafe { DestroyWindow(hwnd).unwrap() };
    }
}

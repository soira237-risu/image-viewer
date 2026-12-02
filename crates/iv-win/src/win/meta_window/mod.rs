//! The image info window (`I`, or the `ⓘ` button on the floating toolbar): three tabs over the
//! current image's metadata, following it from image to image while open.
//!
//! - **AI · NovelAI**, styled after NAIS3's two-column card dialog: a rounded thumbnail preview
//!   above a 2-column grid of clickable rounded stat cards on the left (plus Copy seed / Copy
//!   params), and rounded monospace cards for the prompt, negative prompt (UC) and V4/V4.5
//!   character prompts on the right, each with its own Copy button.
//! - **File · EXIF**: the file, the picture (size, depth, profile, HDR) and the camera fields.
//! - **Raw**: every text chunk (JSON pretty-printed), the stealth payload and the XMP packet.
//!
//! An owned, resizable dialog-style window (no taskbar button, the Windows 11 close button, the
//! Mica backdrop, both dark and light palettes). What it shows comes from [`crate::meta`]; the
//! metadata is read on a worker thread by the app.

mod cards;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

use iv_codec::Metadata;
use iv_core::ImageBuf;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, COLOR_BTNFACE, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateFontIndirectW, CreatePen, CreateSolidBrush,
    DeleteObject, EndPaint, FillRect, GetSysColor, HBRUSH, HFONT, HGDIOBJ, PAINTSTRUCT, PS_SOLID, RDW_ALLCHILDREN,
    RDW_ERASE, RDW_INVALIDATE, RedrawWindow, RoundRect, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::{SS_ENDELLIPSIS, SS_NOPREFIX};
use windows::Win32::UI::Controls::{
    EM_SETLIMITTEXT, NM_CUSTOMDRAW, NMHDR, TCIF_TEXT, TCITEMW, TCM_GETCURSEL, TCM_GETITEMRECT, TCM_INSERTITEMW,
    TCM_SETCURSEL, TCM_SETITEMW, TCN_SELCHANGE, WC_TABCONTROLW,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, PWSTR, w};

use super::controls::{self, Builder, scale};
use super::{UiEvent, post_ui, shell, theme, wide};
use crate::i18n::{Strings, fill};
use crate::meta;

/// Client size at 96 DPI: what the window opens at, and the smallest it can be made.
const WIDTH: i32 = 940;
const HEIGHT: i32 = 660;
const MIN_WIDTH: i32 = 680;
const MIN_HEIGHT: i32 = 480;
const MARGIN: i32 = 14;
const BUTTON_H: i32 = 26;
const COPY_W: i32 = 68;
const STATUS_H: i32 = 18;
/// Inset between a painted rounded card frame and the borderless edit box sitting inside it.
const CARD_PAD_X: i32 = 10;
const CARD_PAD_Y: i32 = 7;
/// The share of the width the NAIS3 left column (thumbnail + stat cards) takes.
const LEFT_SHARE: f64 = 0.43;

const ID_TABS: i32 = 100;
const ID_CARDS: i32 = 101;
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
    cards: HWND,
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
    /// Rounded card frames painted behind the visible borderless edit controls, and accent
    /// section dots beside each visible AI prompt heading.
    frames: RefCell<Vec<RECT>>,
    badges: RefCell<Vec<RECT>>,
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

/// The message font at `dpi` in Consolas, for the prompt cards and raw JSON.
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

/// The outer size of a window of these styles whose client area is `client` (96-DPI units).
fn outer_size(style: WINDOW_STYLE, ex: WINDOW_EX_STYLE, dpi: u32, client: (i32, i32)) -> (i32, i32) {
    let mut r = RECT { left: 0, top: 0, right: scale(client.0, dpi), bottom: scale(client.1, dpi) };
    unsafe {
        let _ = AdjustWindowRectExForDpi(&mut r, style, false, ex, dpi);
    }
    (r.right - r.left, r.bottom - r.top)
}

fn on_card_copied(label: &str, value: &str) {
    let Some(hwnd) = hwnd() else { return };
    let t = t();
    let line = match shell::copy_text(hwnd, value) {
        Ok(()) => format!("{label}: {value}"),
        Err(e) => fill(t.clipboard_failed, &[("error", &e)]),
    };
    with_window(|w| controls::set_text(w.status, &line));
}

fn create(owner: HWND, t: &'static Strings) -> windows::core::Result<Window> {
    STRINGS.with(|c| c.set(t));
    let themed = theme::enabled();
    THEMED.with(|c| c.set(themed));
    unsafe {
        let instance = GetModuleHandleW(None).expect("module handle");
        cards::register_class(instance.into());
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
        let card_hwnd = b.add(cards::CLASS, "", 0, 0, 0, 100, 100, ID_CARDS)?;
        cards::attach(card_hwnd, dpi, themed, on_card_copied);

        let label = |text: &str| b.add(w!("STATIC"), text, SS_NOPREFIX.0 | SS_ENDELLIPSIS.0, 0, 0, 100, 18, 0);
        let button = |text: &str, id| {
            b.add(w!("BUTTON"), text, (BS_PUSHBUTTON | WS_TABSTOP.0 as i32) as u32, 0, 0, 80, BUTTON_H, id)
        };
        let mono = mono_font(dpi);
        // Borderless edit fields inset inside painted rounded cards, with dark Explorer scrollbars.
        let field = |id, use_mono: bool| -> windows::core::Result<HWND> {
            let style = ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL | ES_NOHIDESEL;
            let style = style as u32 | WS_VSCROLL.0 | WS_TABSTOP.0;
            let h = b.add(w!("EDIT"), "", style, 0, 0, 100, 100, id)?;
            SendMessageW(h, EM_SETLIMITTEXT, Some(WPARAM(0)), None);
            if use_mono && !mono.is_invalid() {
                SendMessageW(h, WM_SETFONT, Some(WPARAM(mono.0 as usize)), Some(LPARAM(1)));
            }
            if themed {
                theme::theme_scroll_edit(h);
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
            sections.push((label(title)?, button(t.meta_copy, copy)?, field(edit, true)?));
        }
        let file = field(ID_FILE, false)?;
        let copy_file = button(t.meta_copy, ID_COPY_FILE)?;
        let raw = field(ID_RAW, true)?;
        let copy_raw = button(t.meta_copy_all, ID_COPY_RAW)?;
        let status = label("")?;
        let window = Window {
            hwnd,
            tabs,
            cards: card_hwnd,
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
            frames: RefCell::new(Vec::new()),
            badges: RefCell::new(Vec::new()),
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
/// bottom, and the chosen tab's page between them. The AI page mirrors NAIS3's two-column
/// layout: thumbnail + stat card grid on the left, rounded prompt cards on the right.
fn arrange(w: &Window) {
    let dpi = w.dpi.get();
    let s = |v: i32| scale(v, dpi);
    let (cw, ch) = client_size(w.hwnd);
    let m = s(MARGIN);
    let mut item = RECT::default();
    unsafe {
        SendMessageW(w.tabs, TCM_GETITEMRECT, Some(WPARAM(0)), Some(LPARAM(&mut item as *mut RECT as isize)));
    }
    let tabs_h = if item.bottom > 0 { item.bottom + 2 } else { s(30) };
    place(w.tabs, [m, m, cw - 2 * m, tabs_h]);
    let top = m + tabs_h + s(10);
    let status_y = ch - m - s(STATUS_H);
    place(w.status, [m, status_y, cw - 2 * m, s(STATUS_H)]);
    let bottom = status_y - s(8);
    let (btn_h, copy_w) = (s(BUTTON_H), s(COPY_W));
    let (px, py) = (s(CARD_PAD_X), s(CARD_PAD_Y));
    let tab = selected_tab(w);
    let (has_ai, has_chars) = ai_state();

    let mut frames = Vec::new();
    let mut badges = Vec::new();

    // AI left column: NAIS3 thumbnail + stat card grid, Copy Seed / Copy Params below
    let left_w = (f64::from(cw - 3 * m) * LEFT_SHARE).round() as i32;
    let cards_h = (bottom - top - btn_h - s(8)).max(s(80));
    place(w.cards, [m, top, left_w, cards_h]);
    let half = (left_w - s(7)) / 2;
    place(w.copy_seed, [m, bottom - btn_h, half, btn_h]);
    place(w.copy_params, [m + half + s(7), bottom - btn_h, left_w - half - s(7), btn_h]);
    place(w.no_ai, [m, top, cw - 2 * m, s(40)]);

    // AI right column: NAIS3 accent-badged prompt cards
    let right_x = 2 * m + left_w;
    let right_w = cw - m - right_x;
    let shares: &[f64] = if has_chars { &[0.42, 0.28, 0.30] } else { &[0.60, 0.40] };
    let gap = s(10);
    let head = btn_h + s(4);
    let room = (bottom - top - shares.len() as i32 * head - (shares.len() as i32 - 1) * gap).max(s(40));
    let badge_sz = s(10);
    let mut y = top;
    for (i, &(label, copy, field)) in w.sections.iter().enumerate() {
        let Some(share) = shares.get(i) else {
            continue;
        };
        let h = if i + 1 == shares.len() { bottom - y - head } else { (f64::from(room) * share).round() as i32 };
        let by = y + (btn_h - badge_sz) / 2;
        if tab == TAB_AI && has_ai && (i < 2 || has_chars) {
            badges.push(RECT { left: right_x, top: by, right: right_x + badge_sz, bottom: by + badge_sz });
        }
        let lx = right_x + badge_sz + s(7);
        place(label, [lx, y + (btn_h - s(18)) / 2, (right_x + right_w - copy_w - s(8) - lx).max(s(40)), s(18)]);
        place(copy, [right_x + right_w - copy_w, y, copy_w, btn_h]);
        let box_rect = RECT { left: right_x, top: y + head, right: right_x + right_w, bottom: y + head + h };
        if tab == TAB_AI && has_ai && (i < 2 || has_chars) {
            frames.push(box_rect);
        }
        place(field, [box_rect.left + px, box_rect.top + py, right_w - 2 * px, h - 2 * py]);
        y += head + h + gap;
    }

    // File and Raw tabs: one large rounded card frame + right-aligned Copy button below
    let page_h = (bottom - top - btn_h - s(8)).max(s(60));
    let full_rect = RECT { left: m, top, right: cw - m, bottom: top + page_h };
    for (tab_idx, field, copy, wide_button) in
        [(TAB_FILE, w.file, w.copy_file, false), (TAB_RAW, w.raw, w.copy_raw, true)]
    {
        let bw = if wide_button { s(COPY_W + 30) } else { copy_w };
        place(field, [full_rect.left + px, full_rect.top + py, cw - 2 * m - 2 * px, page_h - 2 * py]);
        place(copy, [cw - m - bw, bottom - btn_h, bw, btn_h]);
        if tab == tab_idx {
            frames.push(full_rect);
        }
    }

    *w.frames.borrow_mut() = frames;
    *w.badges.borrow_mut() = badges;

    // only the chosen page shows
    let ai_page = tab == TAB_AI;
    for h in [w.cards, w.copy_seed, w.copy_params] {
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

fn paint_chrome(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        with_window(|w| {
            let themed = THEMED.with(Cell::get);
            let dpi = w.dpi.get();
            let s = |v: i32| scale(v, dpi);
            let (win_col, card_col, border_col, accent_col) = if themed {
                let p = theme::palette();
                // the cards are the colour of the fields they hold
                (p.window, p.field, p.border, p.accent)
            } else {
                let text = GetSysColor(COLOR_WINDOWTEXT);
                (GetSysColor(COLOR_BTNFACE), GetSysColor(COLOR_WINDOW), text, text)
            };
            let bg = CreateSolidBrush(COLORREF(win_col));
            FillRect(hdc, &ps.rcPaint, bg);
            let _ = DeleteObject(HGDIOBJ(bg.0));

            // rounded card containers behind each visible edit box
            let rad = s(9);
            let fill = CreateSolidBrush(COLORREF(card_col));
            let pen = CreatePen(PS_SOLID, 1, COLORREF(border_col));
            let ob = SelectObject(hdc, HGDIOBJ(fill.0));
            let op = SelectObject(hdc, HGDIOBJ(pen.0));
            for r in w.frames.borrow().iter() {
                let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, rad, rad);
            }
            SelectObject(hdc, op);
            SelectObject(hdc, ob);
            let _ = DeleteObject(HGDIOBJ(pen.0));
            let _ = DeleteObject(HGDIOBJ(fill.0));

            // NAIS3-inspired rounded accent badges beside prompt section headings
            let b_rad = s(3);
            let a_fill = CreateSolidBrush(COLORREF(accent_col));
            let a_pen = CreatePen(PS_SOLID, 1, COLORREF(accent_col));
            let ob = SelectObject(hdc, HGDIOBJ(a_fill.0));
            let op = SelectObject(hdc, HGDIOBJ(a_pen.0));
            for r in w.badges.borrow().iter() {
                let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, b_rad, b_rad);
            }
            SelectObject(hdc, op);
            SelectObject(hdc, ob);
            let _ = DeleteObject(HGDIOBJ(a_pen.0));
            let _ = DeleteObject(HGDIOBJ(a_fill.0));
        });
        let _ = EndPaint(hwnd, &ps);
    }
}

fn set_field(h: HWND, text: &str) {
    controls::set_text(h, &meta::crlf(text));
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
        let path = SHOWN.with(|s| match &*s.borrow() {
            Shown::Nothing => None,
            Shown::Loading(p) | Shown::Failed(p, _) | Shown::Ready(p, _) => Some(p.clone()),
        });
        controls::set_text(w.hwnd, &title(t, path.as_deref()));
        SHOWN.with(|s| match &*s.borrow() {
            Shown::Nothing => {
                cards::set_cards(Vec::new());
                for (_, _, f) in w.sections {
                    set_field(f, "");
                }
                set_field(w.file, "");
                set_field(w.raw, "");
                controls::set_text(w.status, t.meta_nothing);
            }
            Shown::Loading(_) => controls::set_text(w.status, t.meta_loading),
            Shown::Failed(path, e) => {
                cards::set_cards(Vec::new());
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
                        cards::set_cards(meta::ai_cards(ai, t));
                        set_field(w.sections[0].2, &meta::prompt_text(ai, t));
                        set_field(w.sections[1].2, ai.negative_prompt());
                        set_field(w.sections[2].2, &meta::characters_text(ai, t));
                        controls::set_text(w.status, &meta::summary(ai, t));
                    }
                    None => {
                        cards::set_cards(Vec::new());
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

/// Updates the top-left thumbnail preview from the already-decoded image pixels.
pub fn set_preview(img: Option<&ImageBuf>) {
    cards::set_preview(img);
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
        cards::redraw();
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
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_chrome(hwnd);
            LRESULT(0)
        }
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
        // read-only fields send WM_CTLCOLORSTATIC: they keep the card's field colour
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
                let dpi = w.layout.dpi_changed(hwnd, wp, lp);
                w.dpi.set(dpi);
                cards::set_dpi(dpi);
                let mono = mono_font(dpi);
                if !mono.is_invalid() {
                    unsafe {
                        for (_, _, f) in w.sections {
                            SendMessageW(f, WM_SETFONT, Some(WPARAM(mono.0 as usize)), Some(LPARAM(1)));
                        }
                        SendMessageW(w.raw, WM_SETFONT, Some(WPARAM(mono.0 as usize)), Some(LPARAM(1)));
                    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use iv_codec::ai_meta::{AiMeta, MetaSource, parse_webui};
    use iv_core::{FormatId, ImageInfo, Orientation, PixelFormat};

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
    /// fills its NAIS3 stat cards, thumbnail preview and tabs, lays out the two columns at every
    /// size it can be made, and follows light/dark theme switches.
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
        let (card_pane, prompt, chars, file, raw) = (w.cards, w.sections[0].2, w.sections[2].2, w.file, w.raw);
        WINDOW.with(|c| *c.borrow_mut() = Some(w));

        let thumb = ImageBuf::new(64, 64, PixelFormat::Rgba8, vec![200; 64 * 64 * 4]).unwrap();
        set_preview(Some(&thumb));
        assert!(cards::has_preview());

        // WebUI metadata: the AI tab, two prompt sections, no characters
        let webui = parse_webui("a cat\nNegative prompt: dog\nSteps: 20, Seed: 5", MetaSource::PngChunks).unwrap();
        set_metadata(Path::new(r"C:\a\cat.png"), metadata(Some(AiMeta::WebUi(webui))));
        with_window(|w| {
            assert_eq!(selected_tab(w), TAB_AI);
            assert_eq!(cards::card_count(), 4, "generator, steps, seed, found in");
            assert!(visible(card_pane) && visible(prompt) && !visible(chars) && !visible(file));
            assert_eq!(controls::long_text(prompt), "a cat");
            assert_eq!(controls::long_text(w.sections[1].2), "dog");
            assert!(controls::long_text(file).contains("Name: cat.png\r\n"));
            assert_eq!(controls::text(w.status), "Stable Diffusion WebUI · PNG text chunks");
            assert_eq!(controls::text(w.hwnd), "Image info — cat.png");
        });
        // the two columns: the NAIS3 card pane on the left, prompts on the right
        for client in [(WIDTH, HEIGHT), (MIN_WIDTH, MIN_HEIGHT), (1400, 900)] {
            unsafe {
                let _ = SetWindowPos(hwnd, None, 0, 0, client.0 + 16, client.1 + 39, SWP_NOMOVE | SWP_NOZORDER);
            }
            with_window(arrange);
            let (l, p, n) = (rect(card_pane), rect(prompt), with_window(|w| rect(w.sections[1].2)).unwrap());
            assert!(l.right < p.left, "{client:?}: cards pane left of the prompt");
            let cw = client_size(hwnd).0;
            let share = f64::from(l.right - l.left) / f64::from(cw);
            assert!((0.35..0.48).contains(&share), "{client:?}: left column share {share}");
            assert!(p.bottom < n.top, "{client:?}: prompt above the negative prompt");
            assert!(n.bottom <= rect(with_window(|w| w.status).unwrap()).top, "{client:?}: above the status line");
        }

        // no AI metadata: the file tab is chosen; the raw tab stays chosen once picked
        set_metadata(Path::new("photo.jpg"), metadata(None));
        with_window(|w| {
            assert_eq!(selected_tab(w), TAB_FILE);
            assert!(visible(file) && !visible(card_pane) && !visible(raw));
            unsafe { SendMessageW(w.tabs, TCM_SETCURSEL, Some(WPARAM(TAB_RAW)), None) };
        });
        set_metadata(Path::new("photo2.jpg"), metadata(None));
        with_window(|w| {
            assert_eq!(selected_tab(w), TAB_RAW);
            assert!(visible(raw) && !visible(file));
            assert_eq!(controls::long_text(raw), "The file holds no text metadata");
        });
        set_loading(Path::new("next.png"));
        assert_eq!(with_window(|w| controls::text(w.status)).unwrap(), "reading the image info…");
        set_failed(Path::new("next.png"), "broken".into());
        assert_eq!(with_window(|w| controls::text(w.status)).unwrap(), "cannot read the image info: broken");
        set_language(&crate::i18n::KO);
        assert_eq!(with_window(|w| controls::text(w.copy_seed)).unwrap(), "시드 복사");
        set_language(&crate::i18n::EN);

        if THEMED.with(Cell::get) {
            theme::set_mode(crate::settings::ThemeMode::Light);
            apply_theme();
            assert!(!theme::is_dark());
            theme::set_mode(crate::settings::ThemeMode::Dark);
            apply_theme();
            assert!(theme::is_dark());
        }
        cards::cleanup();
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
        cards::cleanup();
        unsafe { DestroyWindow(hwnd).unwrap() };
    }
}

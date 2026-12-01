//! The edit panel (E): a small floating window of standard controls beside the main window. It
//! reports what the user did through [`super::post_ui`]; the app applies it and calls [`sync`]
//! to show the result.
//!
//! It is an owned dialog-style window like the settings window (no taskbar button, as it has an
//! owner), not a tool window: Windows 11 draws a tool window's title bar with the old flat
//! close button, which clashes with the rounded themed frame.

use std::cell::{Cell, RefCell};

use iv_ops::{Adjust, Op};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_BTNFACE, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::SS_RIGHT;
use windows::Win32::UI::Controls::{NM_CUSTOMDRAW, NMHDR, TBS_NOTICKS, TRACKBAR_CLASSW};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use super::controls::{self, Builder};
use super::{UiEvent, post_ui, theme, wide};
use crate::i18n::{Strings, fill};
use crate::panel::{
    PanelAction, PanelContext, PanelState, can_apply, field_value, gamma_from_position, gamma_to_position,
    unit_from_position, unit_to_position,
};

const ID_ROTATE_LEFT: i32 = 100;
const ID_ROTATE_RIGHT: i32 = 101;
const ID_FLIP_H: i32 = 102;
const ID_FLIP_V: i32 = 103;
const ID_RESET: i32 = 104;
const ID_WIDTH: i32 = 105;
const ID_HEIGHT: i32 = 106;
const ID_KEEP_ASPECT: i32 = 107;
const ID_HALF: i32 = 108;
const ID_APPLY: i32 = 109;
const ID_UNDO: i32 = 110;
const ID_REDO: i32 = 111;
const ID_SAVE: i32 = 112;
const ID_SAVE_AS: i32 = 113;
/// Esc in a window driven by `IsDialogMessageW`.
const ID_CANCEL: i32 = 2;

/// Client size in 96-DPI units.
const WIDTH: i32 = 300;
const HEIGHT: i32 = 556;
/// The margin, and the two columns of buttons with the gap between them.
const MARGIN: i32 = 10;
const COLUMN_W: i32 = 135;
const COLUMN2_X: i32 = MARGIN + COLUMN_W + MARGIN;
/// A button or check box spanning both columns.
const ROW_W: i32 = WIDTH - 2 * MARGIN;
/// Sliders reach nearly to the edges (their thumbs need the room), and the value shown above
/// each one ends at its right end.
const SLIDER_X: i32 = 4;
const SLIDER_W: i32 = WIDTH - 2 * SLIDER_X;
const VALUE_W: i32 = 58;
const VALUE_X: i32 = WIDTH - 12 - VALUE_W;
const _: () = assert!(COLUMN2_X + COLUMN_W + MARGIN == WIDTH);

/// A label in the current language, so controls can be relabelled when it changes.
type Text = fn(&Strings) -> &'static str;

struct Panel {
    hwnd: HWND,
    /// brightness, contrast, saturation, gamma
    sliders: [HWND; 4],
    values: [HWND; 4],
    width: HWND,
    height: HWND,
    keep_aspect: HWND,
    apply: HWND,
    half: HWND,
    undo: HWND,
    redo: HWND,
    save: HWND,
    quality: HWND,
    quality_value: HWND,
    edit_buttons: [HWND; 5],
    /// Controls showing translated text.
    texts: Vec<(HWND, Text)>,
    /// Every control, for laying the panel out again on a DPI change.
    layout: controls::Layout,
}

thread_local! {
    static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) };
    /// Whether the panel has the dark look (see [`theme::enabled`]).
    static THEMED: Cell<bool> = const { Cell::new(false) };
    /// Set while the app moves controls, so the notifications that causes are ignored.
    static SYNCING: Cell<bool> = const { Cell::new(false) };
}

pub fn hwnd() -> Option<HWND> {
    PANEL.with(|p| p.borrow().as_ref().map(|p| p.hwnd))
}

/// The panel (hidden) beside `owner`, laid out for `dpi` and labelled in `s`'s language.
fn create(owner: HWND, dpi: u32, s: &Strings) -> windows::core::Result<Panel> {
    let themed = theme::enabled();
    THEMED.with(|t| t.set(themed));
    unsafe {
        let instance = GetModuleHandleW(None).expect("module handle");
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("iv-edit-panel"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: if themed {
                theme::window_brush()
            } else {
                HBRUSH((COLOR_BTNFACE.0 + 1) as usize as *mut _)
            },
            ..Default::default()
        };
        RegisterClassW(&class);
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
        let ex = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;
        let mut r = RECT { left: 0, top: 0, right: WIDTH * dpi as i32 / 96, bottom: HEIGHT * dpi as i32 / 96 };
        let _ = AdjustWindowRectExForDpi(&mut r, style, false, ex, dpi);
        let mut owner_rect = RECT::default();
        let _ = GetWindowRect(owner, &mut owner_rect);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let title = wide(s.panel_title);
        let hwnd = CreateWindowExW(
            ex,
            w!("iv-edit-panel"),
            PCWSTR(title.as_ptr()),
            style,
            owner_rect.right - w - 24 * dpi as i32 / 96,
            owner_rect.top + 64 * dpi as i32 / 96,
            w,
            h,
            Some(owner),
            None,
            Some(instance.into()),
            None,
        )?;
        if themed {
            theme::style_window(hwnd, theme::Backdrop::Acrylic);
        }

        let b = Builder::new(hwnd, dpi);
        let texts = RefCell::new(Vec::<(HWND, Text)>::new());
        let button = |text: Text, x, y, w, id| -> windows::core::Result<HWND> {
            let h = b.add(w!("BUTTON"), text(s), (BS_PUSHBUTTON | WS_TABSTOP.0 as i32) as u32, x, y, w, 26, id)?;
            texts.borrow_mut().push((h, text));
            Ok(h)
        };
        let label = |text: Text, x, y, w| -> windows::core::Result<HWND> {
            let h = b.add(w!("STATIC"), text(s), 0, x, y, w, 18, 0)?;
            texts.borrow_mut().push((h, text));
            Ok(h)
        };
        let edit_buttons = [
            button(|s| s.rotate_ccw, MARGIN, 10, COLUMN_W, ID_ROTATE_LEFT)?,
            button(|s| s.rotate_cw, COLUMN2_X, 10, COLUMN_W, ID_ROTATE_RIGHT)?,
            button(|s| s.flip_h, MARGIN, 40, COLUMN_W, ID_FLIP_H)?,
            button(|s| s.flip_v, COLUMN2_X, 40, COLUMN_W, ID_FLIP_V)?,
            button(|s| s.reset_adjustments, MARGIN, 280, ROW_W, ID_RESET)?,
        ];
        let names: [Text; 4] = [|s| s.brightness, |s| s.contrast, |s| s.saturation, |s| s.gamma];
        let mut sliders = [HWND::default(); 4];
        let mut values = [HWND::default(); 4];
        for (i, name) in names.into_iter().enumerate() {
            let y = 76 + 50 * i as i32;
            label(name, 12, y, 150)?;
            values[i] = b.add(w!("STATIC"), "", SS_RIGHT.0, VALUE_X, y, VALUE_W, 18, 0)?;
            let slider_style = TBS_NOTICKS | WS_TABSTOP.0;
            sliders[i] = b.add(TRACKBAR_CLASSW, "", slider_style, SLIDER_X, y + 18, SLIDER_W, 28, 200 + i as i32)?;
            controls::trackbar_init(sliders[i], -100, 100, 10);
        }
        label(|s| s.resize, 12, 318, 150)?;
        let edit_style = (ES_NUMBER | ES_AUTOHSCROLL | WS_TABSTOP.0 as i32 | WS_BORDER.0 as i32) as u32;
        let width = b.add(w!("EDIT"), "", edit_style, MARGIN, 338, 100, 24, ID_WIDTH)?;
        b.add(w!("STATIC"), "×", 0, MARGIN + 107, 341, 14, 18, 0)?;
        let height = b.add(w!("EDIT"), "", edit_style, MARGIN + 126, 338, 100, 24, ID_HEIGHT)?;
        if themed {
            theme::theme_control(width);
            theme::theme_control(height);
        }
        let check_style = (BS_AUTOCHECKBOX | WS_TABSTOP.0 as i32) as u32;
        let keep_aspect = b.add(w!("BUTTON"), s.keep_aspect, check_style, MARGIN, 368, ROW_W, 22, ID_KEEP_ASPECT)?;
        texts.borrow_mut().push((keep_aspect, |s| s.keep_aspect));
        let push = (BS_PUSHBUTTON | WS_TABSTOP.0 as i32) as u32;
        let half = b.add(w!("BUTTON"), "50%", push, MARGIN, 394, COLUMN_W, 26, ID_HALF)?;
        let apply = button(|s| s.apply, COLUMN2_X, 394, COLUMN_W, ID_APPLY)?;
        let undo = button(|s| s.undo, MARGIN, 430, COLUMN_W, ID_UNDO)?;
        let redo = button(|s| s.redo, COLUMN2_X, 430, COLUMN_W, ID_REDO)?;
        label(|s| s.save_quality, 12, 466, 150)?;
        let quality_value = b.add(w!("STATIC"), "", SS_RIGHT.0, VALUE_X, 466, VALUE_W, 18, 0)?;
        let quality = b.add(TRACKBAR_CLASSW, "", TBS_NOTICKS | WS_TABSTOP.0, SLIDER_X, 484, SLIDER_W, 28, 300)?;
        controls::trackbar_init(quality, 1, 100, 5);
        let save = button(|s| s.save, MARGIN, 520, COLUMN_W, ID_SAVE)?;
        button(|s| s.save_as, COLUMN2_X, 520, COLUMN_W, ID_SAVE_AS)?;
        let texts = texts.into_inner();
        Ok(Panel {
            hwnd,
            sliders,
            values,
            width,
            height,
            keep_aspect,
            apply,
            half,
            undo,
            redo,
            save,
            quality,
            quality_value,
            edit_buttons,
            texts,
            layout: b.finish(),
        })
    }
}

/// Shows the panel (creating it on first use). With `activate` false it does not take focus.
pub fn show(owner: HWND, activate: bool, s: &Strings) -> Result<(), String> {
    let exists = PANEL.with(|p| p.borrow().is_some());
    if !exists {
        let dpi = unsafe { GetDpiForWindow(owner) }.max(96);
        let panel = create(owner, dpi, s).map_err(|e| fill(s.panel_error, &[("error", &e.to_string())]))?;
        PANEL.with(|p| *p.borrow_mut() = Some(panel));
    }
    if let Some(h) = hwnd() {
        unsafe {
            let _ = ShowWindow(h, if activate { SW_SHOW } else { SW_SHOWNOACTIVATE });
        }
    }
    Ok(())
}

/// Relabels the panel (if it exists) in another language.
pub fn set_language(s: &Strings) {
    PANEL.with(|p| {
        let p = p.borrow();
        let Some(p) = p.as_ref() else { return };
        controls::set_text(p.hwnd, s.panel_title);
        for (h, text) in &p.texts {
            controls::set_text(*h, text(s));
        }
    });
}

/// Brings the panel (if it exists) into the theme's palette in use.
pub fn apply_theme() {
    if let Some(h) = hwnd()
        && THEMED.with(Cell::get)
    {
        theme::refresh_window(h, theme::Backdrop::Acrylic);
    }
}

pub fn hide() {
    if let Some(h) = hwnd() {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

fn adjust_text(i: usize, a: &Adjust) -> String {
    match i {
        0 => format!("{:+.2}", a.brightness),
        1 => format!("{:+.2}", a.contrast),
        2 => format!("{:+.2}", a.saturation),
        _ => format!("{:.2}", a.gamma),
    }
}

/// Shows `st` and `cx` in the controls without reporting anything back.
pub fn sync(st: &PanelState, cx: &PanelContext) {
    PANEL.with(|p| {
        let p = p.borrow();
        let Some(p) = p.as_ref() else { return };
        SYNCING.with(|s| s.set(true));
        let a = st.adjust;
        let positions = [
            unit_to_position(a.brightness),
            unit_to_position(a.contrast),
            unit_to_position(a.saturation),
            gamma_to_position(a.gamma),
        ];
        for i in 0..4 {
            controls::trackbar_set(p.sliders[i], positions[i]);
            controls::set_text(p.values[i], &adjust_text(i, &a));
        }
        let has_image = cx.size.is_some();
        for h in p.edit_buttons.iter().chain(&p.sliders).chain([&p.width, &p.height, &p.keep_aspect, &p.half]) {
            controls::enable(*h, has_image);
        }
        let (w, h) = st.resize;
        let shown = |v: u32| if has_image && v > 0 { v.to_string() } else { String::new() };
        // rewriting a field the user is typing in would move the caret: only when its value
        // differs (an empty, zero or out-of-range field already stands for 0)
        for (field, v) in [(p.width, w), (p.height, h)] {
            let text = controls::text(field);
            if field_value(&text) != v || !has_image && !text.is_empty() {
                controls::set_text(field, &shown(v));
            }
        }
        controls::set_checked(p.keep_aspect, st.keep_aspect);
        controls::enable(p.apply, can_apply(st.resize, cx.size));
        controls::enable(p.undo, cx.can_undo);
        controls::enable(p.redo, cx.can_redo);
        controls::enable(p.save, cx.edited);
        controls::trackbar_set(p.quality, i32::from(st.quality));
        controls::set_text(p.quality_value, &st.quality.to_string());
        SYNCING.with(|s| s.set(false));
    });
}

fn report(a: PanelAction) {
    post_ui(UiEvent::Panel(a));
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let syncing = SYNCING.with(Cell::get);
    match msg {
        WM_COMMAND if !syncing => {
            let (id, code) = ((wp.0 & 0xffff) as i32, ((wp.0 >> 16) & 0xffff) as u32);
            let action = match (id, code) {
                (ID_ROTATE_LEFT, BN_CLICKED) => Some(PanelAction::Edit(Op::rotate_ccw())),
                (ID_ROTATE_RIGHT, BN_CLICKED) => Some(PanelAction::Edit(Op::rotate_cw())),
                (ID_FLIP_H, BN_CLICKED) => Some(PanelAction::Edit(Op::flip_h())),
                (ID_FLIP_V, BN_CLICKED) => Some(PanelAction::Edit(Op::flip_v())),
                (ID_RESET, BN_CLICKED) => Some(PanelAction::Adjust(Adjust::default())),
                (ID_HALF, BN_CLICKED) => Some(PanelAction::ResizeHalf),
                (ID_APPLY, BN_CLICKED) => Some(PanelAction::ResizeApply),
                (ID_UNDO, BN_CLICKED) => Some(PanelAction::Undo),
                (ID_REDO, BN_CLICKED) => Some(PanelAction::Redo),
                (ID_SAVE, BN_CLICKED) => Some(PanelAction::Save),
                (ID_SAVE_AS, BN_CLICKED) => Some(PanelAction::SaveAs),
                (ID_KEEP_ASPECT, BN_CLICKED) => {
                    let on = PANEL.with(|p| p.borrow().as_ref().is_some_and(|p| controls::checked(p.keep_aspect)));
                    Some(PanelAction::KeepAspect(on))
                }
                // always reported, an empty or invalid field as 0: the app must not keep the
                // last valid number while the field shows something else
                (ID_WIDTH | ID_HEIGHT, EN_CHANGE) => {
                    let field = PANEL.with(|p| {
                        p.borrow().as_ref().map(|p| controls::text(if id == ID_WIDTH { p.width } else { p.height }))
                    });
                    field.map(|t| field_value(&t)).map(|v| {
                        if id == ID_WIDTH { PanelAction::ResizeWidth(v) } else { PanelAction::ResizeHeight(v) }
                    })
                }
                (ID_CANCEL, _) => Some(PanelAction::Closed),
                _ => None,
            };
            if let Some(a) = action {
                report(a);
            }
            LRESULT(0)
        }
        WM_HSCROLL if !syncing => {
            let bar = HWND(lp.0 as *mut _);
            PANEL.with(|p| {
                let p = p.borrow();
                let Some(p) = p.as_ref() else { return };
                if p.sliders.contains(&bar) {
                    let pos = p.sliders.map(controls::trackbar_get);
                    let a = Adjust {
                        brightness: unit_from_position(pos[0]),
                        contrast: unit_from_position(pos[1]),
                        saturation: unit_from_position(pos[2]),
                        gamma: gamma_from_position(pos[3]),
                    };
                    for (i, value) in p.values.iter().enumerate() {
                        controls::set_text(*value, &adjust_text(i, &a));
                    }
                    report(PanelAction::Adjust(a));
                } else if bar == p.quality {
                    let q = controls::trackbar_get(p.quality).clamp(1, 100) as u8;
                    controls::set_text(p.quality_value, &q.to_string());
                    report(PanelAction::Quality(q));
                }
            });
            LRESULT(0)
        }
        WM_NOTIFY => {
            let header = unsafe { &*(lp.0 as *const NMHDR) };
            if header.code == NM_CUSTOMDRAW && THEMED.with(Cell::get) {
                if theme::is_button(header.hwndFrom)
                    && let Some(r) = unsafe { theme::custom_draw_button(lp) }
                {
                    return r;
                }
                if theme::is_trackbar(header.hwndFrom)
                    && let Some(r) = unsafe { theme::custom_draw_trackbar(lp) }
                {
                    return r;
                }
            }
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORBTN if THEMED.with(Cell::get) => {
            theme::ctl_color(msg, wp, lp).unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
        }
        WM_CLOSE => {
            report(PanelAction::Closed);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            PANEL.with(|p| {
                if let Some(p) = p.borrow().as_ref() {
                    SYNCING.with(|s| s.set(true));
                    p.layout.dpi_changed(hwnd, wp, lp);
                    SYNCING.with(|s| s.set(false));
                }
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        DT_CALCRECT, DT_SINGLELINE, DrawTextW, GetDC, HGDIOBJ, ReleaseDC, ScreenToClient, SelectObject,
    };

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

    /// `control`'s rectangle in its parent's client pixels.
    fn rect_in(parent: HWND, control: HWND) -> RECT {
        let mut r = RECT::default();
        unsafe { GetWindowRect(control, &mut r).unwrap() };
        let mut corners = [POINT { x: r.left, y: r.top }, POINT { x: r.right, y: r.bottom }];
        for p in &mut corners {
            assert!(unsafe { ScreenToClient(parent, p) }.as_bool());
        }
        RECT { left: corners[0].x, top: corners[0].y, right: corners[1].x, bottom: corners[1].y }
    }

    /// The edit panel builds hidden in both languages and recognises its buttons and trackbars
    /// for custom drawing.
    #[test]
    fn panel_creates_with_sliders_and_buttons() {
        controls::init_common_controls();
        for s in [&crate::i18n::KO, &crate::i18n::EN] {
            let p = create(HWND::default(), 96, s).expect("edit panel");
            assert!(p.sliders.iter().all(|h| theme::is_trackbar(*h)));
            assert!(theme::is_trackbar(p.quality));
            assert!(p.edit_buttons.iter().all(|h| theme::is_button(*h)));
            assert!(theme::is_button(p.keep_aspect));
            // an owned dialog-style window like the settings window: not a tool window (Windows
            // 11 gives those the old flat close button)
            let ex = unsafe { GetWindowLongW(p.hwnd, GWL_EXSTYLE) } as u32;
            assert_eq!(ex & WS_EX_TOOLWINDOW.0, 0, "not a tool window");
            assert_ne!(ex & WS_EX_DLGMODALFRAME.0, 0, "a dialog frame like the settings window's");
            unsafe { DestroyWindow(p.hwnd).unwrap() };
        }
    }

    /// At 100, 125, 150 and 200 % in both languages every label fits its control (push buttons
    /// with at least 8 px of room on each side of their text, "Save as..." included),
    /// everything is inside the panel and nothing overlaps.
    #[test]
    fn every_label_fits_with_room_at_every_dpi_in_both_languages() {
        controls::init_common_controls();
        for dpi in [96, 120, 144, 192] {
            let px = |v: i32| controls::scale(v, dpi);
            for s in [&crate::i18n::KO, &crate::i18n::EN] {
                let p = create(HWND::default(), dpi, s).expect("edit panel");
                let at = format!("{} at {dpi} DPI", s.panel_title);
                let client = RECT { left: 0, top: 0, right: px(WIDTH), bottom: px(HEIGHT) };
                let mut placed = Vec::new();
                let mut next = unsafe { GetWindow(p.hwnd, GW_CHILD) }.ok();
                while let Some(h) = next {
                    placed.push((h, rect_in(p.hwnd, h)));
                    next = unsafe { GetWindow(h, GW_HWNDNEXT) }.ok();
                }
                assert!(placed.len() > 20, "{at}: {} controls", placed.len());
                let check_w = unsafe { windows::Win32::UI::HiDpi::GetSystemMetricsForDpi(SM_CXMENUCHECK, dpi) };
                for (h, r) in &placed {
                    assert!(
                        r.left >= 0 && r.top >= 0 && r.right <= client.right && r.bottom <= client.bottom,
                        "{at}: {:?} outside the panel: {r:?}",
                        controls::text(*h)
                    );
                    let text = controls::text(*h);
                    if text.is_empty() {
                        continue;
                    }
                    let (cw, ch) = (r.right - r.left, r.bottom - r.top);
                    let style = unsafe { GetWindowLongW(*h, GWL_STYLE) } as u32;
                    let room = if !theme::is_button(*h) {
                        cw
                    } else if style & 0xf == BS_AUTOCHECKBOX as u32 {
                        cw - check_w - px(6)
                    } else {
                        cw - 2 * px(8)
                    };
                    let (tw, th) = text_size(*h, &text);
                    assert!(tw <= room, "{at}: {text:?} is {tw} px wide in {room} px");
                    assert!(th <= ch, "{at}: {text:?} is {th} px tall in {ch} px");
                }
                for (i, (ha, a)) in placed.iter().enumerate() {
                    for (hb, b) in &placed[i + 1..] {
                        let apart = a.right <= b.left || b.right <= a.left || a.bottom <= b.top || b.bottom <= a.top;
                        let (ta, tb) = (controls::text(*ha), controls::text(*hb));
                        assert!(apart, "{at}: {ta:?} {a:?} overlaps {tb:?} {b:?}");
                    }
                }
                unsafe { DestroyWindow(p.hwnd).unwrap() };
            }
        }
    }
}

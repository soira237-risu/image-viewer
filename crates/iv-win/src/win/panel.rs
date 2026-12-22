//! The edit panel (`E`): a 4-tab WinUI-styled floating window beside the main window.
//!
//! - **Basic · Crop**: 90° rotate/flip, arbitrary-angle straighten (`-45°..+45°`), interactive crop
//!   mode with aspect-ratio presets, transparent margin auto-trim, and resize.
//! - **Tone · Filter**: brightness, contrast, saturation, gamma, colour temperature, auto-enhance,
//!   unsharp-mask sharpening, and Gaussian blur. Every slider here, like the straighten slider,
//!   is its edit: the image follows it, and there is nothing to apply.
//! - **Cutout**: pure-Rust border background removal, Magic Wand click removal, colour tolerance,
//!   edge feathering, contiguous/fringe toggles, and transparent auto-trim.
//! - **Brush**: live canvas mosaic, blur redaction, transparent eraser, and original restore with
//!   radius and strength/block-size sliders.
//!
//! A fixed bottom bar on every tab keeps Compare Original, Undo/Redo, Save quality, Save and Save As
//! one click away. The panel only reports actions through [`super::post_ui`]; the app applies them
//! and calls [`sync`].

use std::cell::{Cell, RefCell};

use iv_ops::{Adjust, Op};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_BTNFACE, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::SS_NOPREFIX;
use windows::Win32::UI::Controls::{NMHDR, TCM_GETCURSEL, TCM_SETCURSEL, TCN_SELCHANGE};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use super::controls::{self, Builder, CONTROL_H, LABEL_DY, LINE_H, MARGIN, ROW_H, TABS_H};
use super::theme::Role;
use super::{UiEvent, post_ui, theme, wide};
use crate::edit::AspectPreset;
use crate::i18n::{Strings, fill};
use crate::panel::{
    BrushTool, CanvasTool, PanelAction, PanelContext, PanelState, can_apply, field_value, gamma_from_position,
    gamma_to_position, unit_from_position, unit_to_position,
};

const TAB_BASIC: usize = 0;
const TAB_TONE: usize = 1;
const TAB_CUTOUT: usize = 2;
const TAB_BRUSH: usize = 3;

const ID_TABS: i32 = 90;

// Tab 0: Basic · Crop
const ID_ROTATE_LEFT: i32 = 100;
const ID_ROTATE_RIGHT: i32 = 101;
const ID_FLIP_H: i32 = 102;
const ID_FLIP_V: i32 = 103;
const ID_STRAIGHTEN_SLIDER: i32 = 104;
const ID_STRAIGHTEN_AUTO_CROP: i32 = 105;
const ID_STRAIGHTEN_RESET: i32 = 106;
const ID_ASPECT_COMBO: i32 = 108;
const ID_CROP_MODE: i32 = 109;
const ID_CROP_APPLY: i32 = 110;
const ID_TRIM_BASIC: i32 = 111;
const ID_WIDTH: i32 = 112;
const ID_HEIGHT: i32 = 113;
const ID_KEEP_ASPECT: i32 = 114;
const ID_HALF: i32 = 115;
const ID_RESIZE_APPLY: i32 = 116;

// Tab 1: Tone · Filter
const ID_TONE_SLIDER_BASE: i32 = 200; // 200..204 (brightness, contrast, saturation, gamma, temperature)
const ID_AUTO_ENHANCE: i32 = 210;
const ID_RESET: i32 = 211;
const ID_SHARPEN_SLIDER: i32 = 212;
const ID_BLUR_SLIDER: i32 = 214;

// Tab 2: Cutout
const ID_CUTOUT_AUTO: i32 = 230;
const ID_CUTOUT_WAND: i32 = 231;
const ID_CUTOUT_TOL: i32 = 232;
const ID_CUTOUT_FEATHER: i32 = 233;
const ID_CUTOUT_CONTIGUOUS: i32 = 234;
const ID_CUTOUT_DECONTAM: i32 = 235;
const ID_TRIM_CUTOUT: i32 = 236;

// Tab 3: Brush
const ID_BRUSH_COMBO: i32 = 250;
const ID_BRUSH_RADIUS: i32 = 251;
const ID_BRUSH_STRENGTH: i32 = 252;
const ID_BRUSH_DONE: i32 = 253;

// Bottom common bar
const ID_COMPARE: i32 = 290;
const ID_UNDO: i32 = 291;
const ID_REDO: i32 = 292;
const ID_QUALITY: i32 = 300;
const ID_SAVE: i32 = 301;
const ID_SAVE_AS: i32 = 302;
/// Esc in a window driven by `IsDialogMessageW`.
const ID_CANCEL: i32 = 2;

/// Client size in 96-DPI units.
const WIDTH: i32 = 348;
const HEIGHT: i32 = 604;
/// The strip of tab titles, and where the pages start below it.
const TABS_Y: i32 = 12;
const TOP: i32 = TABS_Y + TABS_H + 12;
const COLUMN_W: i32 = 152;
const COLUMN2_X: i32 = MARGIN + COLUMN_W + 12;
const ROW_W: i32 = WIDTH - 2 * MARGIN;
/// A slider's value, at the right end of the line naming it.
const VALUE_W: i32 = 58;
const VALUE_X: i32 = WIDTH - MARGIN - VALUE_W;
/// A slider lies this far below the line naming it, and the next one starts this far below that.
const SLIDER_DY: i32 = LINE_H;
const SLIDER_H: i32 = SLIDER_DY + CONTROL_H + 4;
/// What is on every page: comparing, undoing, and saving.
const BAR_Y: i32 = 456;
const _: () = assert!(COLUMN2_X + COLUMN_W + MARGIN == WIDTH);

type Text = fn(&Strings) -> &'static str;

const TABS: [Text; 4] = [|s| s.edit_tab_basic, |s| s.edit_tab_tone, |s| s.edit_tab_cutout, |s| s.edit_tab_brush];

fn aspect_labels(s: &Strings) -> [&'static str; 7] {
    [s.aspect_free, s.aspect_original, "1 : 1", "4 : 3", "3 : 2", "16 : 9", "9 : 16"]
}

fn brush_labels(s: &Strings) -> [&'static str; 4] {
    [s.brush_mosaic, s.brush_blur, s.brush_erase, s.brush_restore]
}

/// What the brush tab's second slider sets for `tool`.
fn strength_label(s: &Strings, tool: BrushTool) -> &'static str {
    match tool {
        BrushTool::Mosaic => s.brush_block_size,
        BrushTool::Blur => s.brush_blur_strength,
        BrushTool::Erase | BrushTool::Restore => s.brush_edge,
    }
}

/// The second slider's position as what it sets for `tool`: a block size on screen, a strength,
/// or how much of the brush is solid.
fn strength_value(tool: BrushTool, strength: u32) -> String {
    match tool {
        BrushTool::Mosaic => format!("{strength} px"),
        BrushTool::Blur => strength.to_string(),
        BrushTool::Erase | BrushTool::Restore => format!("{:.0} %", tool.to_op(strength, 1.0).1 * 100.0),
    }
}

/// The blur slider moves in half pixels, so every position but 0 is a blur.
const BLUR_STEPS_PER_PX: f32 = 2.0;

struct Panel {
    hwnd: HWND,
    tabs: HWND,
    // Tab 0: Basic · Crop
    straighten_slider: HWND,
    straighten_value: HWND,
    straighten_auto_crop: HWND,
    straighten_reset: HWND,
    aspect_combo: HWND,
    crop_mode: HWND,
    crop_apply: HWND,
    trim_basic: HWND,
    width: HWND,
    height: HWND,
    keep_aspect: HWND,
    resize_apply: HWND,
    // Tab 1: Tone · Filter
    /// brightness, contrast, saturation, gamma, temperature
    sliders: [HWND; 5],
    values: [HWND; 5],
    sharpen_slider: HWND,
    sharpen_value: HWND,
    blur_slider: HWND,
    blur_value: HWND,
    // Tab 2: Cutout
    cutout_wand: HWND,
    cutout_tol_slider: HWND,
    cutout_tol_value: HWND,
    cutout_feather_slider: HWND,
    cutout_feather_value: HWND,
    cutout_contiguous: HWND,
    cutout_decontam: HWND,
    trim_cutout: HWND,
    // Tab 3: Brush
    brush_combo: HWND,
    brush_radius_slider: HWND,
    brush_radius_value: HWND,
    /// Names what the slider sets for the brush picked ([`strength_label`]).
    brush_strength_label: HWND,
    brush_strength_slider: HWND,
    brush_strength_value: HWND,
    brush_done: HWND,
    // Bottom fixed bar
    compare: HWND,
    undo: HWND,
    redo: HWND,
    quality: HWND,
    quality_value: HWND,
    save: HWND,
    /// Image-dependent controls enabled only when an image is open.
    image_controls: Vec<HWND>,
    /// Controls belonging to each tab page (`(hwnd, page_index)`).
    pages: Vec<(HWND, usize)>,
    /// Static translated labels/buttons/checkboxes.
    texts: Vec<(HWND, Text)>,
    layout: controls::Layout,
}

thread_local! {
    static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) };
    static THEMED: Cell<bool> = const { Cell::new(false) };
    static SYNCING: Cell<bool> = const { Cell::new(false) };
    static STRINGS: Cell<&'static Strings> = Cell::new(&crate::i18n::KO);
    static PAGE: Cell<usize> = const { Cell::new(TAB_BASIC) };
}

pub fn hwnd() -> Option<HWND> {
    PANEL.with(|p| p.borrow().as_ref().map(|p| p.hwnd))
}

fn show_page(p: &Panel, page: usize) {
    let page = page.min(TABS.len() - 1);
    PAGE.with(|c| c.set(page));
    unsafe {
        SendMessageW(p.tabs, TCM_SETCURSEL, Some(WPARAM(page)), None);
        for &(h, owner_page) in &p.pages {
            let _ = ShowWindow(h, if owner_page == page { SW_SHOW } else { SW_HIDE });
        }
    }
}

/// The panel (hidden) beside `owner`, laid out for `dpi` and labelled in `s`'s language.
fn create(owner: HWND, dpi: u32, s: &'static Strings) -> windows::core::Result<Panel> {
    STRINGS.with(|c| c.set(s));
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
            theme::style_window(hwnd, theme::Backdrop::Mica);
        }

        let b = Builder::new(hwnd, dpi, themed);
        let texts = RefCell::new(Vec::<(HWND, Text)>::new());
        let pages = RefCell::new(Vec::<(HWND, usize)>::new());
        let image_controls = RefCell::new(Vec::<HWND>::new());
        let page = Cell::new(TAB_BASIC);

        // the controls below are on the page set last, unless they are added without `on_page`
        let on_page = |h: HWND| -> HWND {
            pages.borrow_mut().push((h, page.get()));
            h
        };
        let needs_image = |h: HWND| -> HWND {
            image_controls.borrow_mut().push(h);
            h
        };
        let keep = |h: HWND, text: Text| -> HWND {
            texts.borrow_mut().push((h, text));
            h
        };
        let button = |text: Text, x, y, w, id| -> windows::core::Result<HWND> {
            Ok(keep(b.button(text(s), x, y, w, id)?, text))
        };
        let check = |text: Text, y, id| -> windows::core::Result<HWND> {
            Ok(keep(b.check(text(s), MARGIN, y, ROW_W, id)?, text))
        };
        let heading = |text: Text, y| -> windows::core::Result<HWND> {
            Ok(on_page(keep(b.heading(text(s), MARGIN, y, ROW_W)?, text)))
        };
        let note = |text: Text, y| -> windows::core::Result<HWND> {
            Ok(on_page(keep(b.note(text(s), SS_NOPREFIX, MARGIN, y, ROW_W)?, text)))
        };
        // a slider under the line naming it, with its value at that line's end
        let slider = |text: Text, y, id, min, max, step| -> windows::core::Result<(HWND, HWND)> {
            on_page(keep(b.heading(text(s), MARGIN, y, ROW_W - VALUE_W - 6)?, text));
            let value = on_page(b.value(VALUE_X, y, VALUE_W)?);
            let bar = needs_image(on_page(b.slider(MARGIN, y + SLIDER_DY, ROW_W, id)?));
            controls::trackbar_init(bar, min, max, step);
            Ok((bar, value))
        };

        let tabs = b.tabs(TABS.iter().map(|t| t(s)), TABS_Y, ROW_W, ID_TABS)?;

        // ==================== TAB 0: Basic · Crop ====================
        let y = TOP;
        needs_image(on_page(button(|s| s.rotate_ccw, MARGIN, y, COLUMN_W, ID_ROTATE_LEFT)?));
        needs_image(on_page(button(|s| s.rotate_cw, COLUMN2_X, y, COLUMN_W, ID_ROTATE_RIGHT)?));
        needs_image(on_page(button(|s| s.flip_h, MARGIN, y + ROW_H, COLUMN_W, ID_FLIP_H)?));
        needs_image(on_page(button(|s| s.flip_v, COLUMN2_X, y + ROW_H, COLUMN_W, ID_FLIP_V)?));

        let y = TOP + 2 * ROW_H + 6;
        let (straighten_slider, straighten_value) = slider(|s| s.straighten, y, ID_STRAIGHTEN_SLIDER, -450, 450, 50)?;
        let y = y + SLIDER_H;
        let straighten_auto_crop = needs_image(on_page(check(|s| s.straighten_auto_crop, y, ID_STRAIGHTEN_AUTO_CROP)?));
        let straighten_reset =
            needs_image(on_page(button(|s| s.straighten_reset, MARGIN, y + 30, ROW_W, ID_STRAIGHTEN_RESET)?));

        let y = y + 30 + CONTROL_H + 14;
        on_page(keep(b.label(s.crop_label, MARGIN, y, 72)?, |s| s.crop_label));
        let aspect_combo = needs_image(on_page(b.combo(MARGIN + 76, y, ROW_W - 76, 180, ID_ASPECT_COMBO)?));
        controls::set_items(aspect_combo, &aspect_labels(s), 0);
        let y = y + ROW_H;
        let crop_mode = needs_image(on_page(b.button(s.crop_mode_off, MARGIN, y, COLUMN_W, ID_CROP_MODE)?));
        let crop_apply = on_page(button(|s| s.crop_apply, COLUMN2_X, y, COLUMN_W, ID_CROP_APPLY)?);
        let y = y + ROW_H;
        let trim_basic = needs_image(on_page(button(|s| s.trim_alpha, MARGIN, y, ROW_W, ID_TRIM_BASIC)?));

        let y = y + CONTROL_H + 12;
        heading(|s| s.resize, y)?;
        let y = y + LINE_H + 2;
        let width = needs_image(on_page(b.edit(MARGIN, y, 100, ID_WIDTH, true)?));
        on_page(b.label("×", MARGIN + 107, y, 14)?);
        let height = needs_image(on_page(b.edit(MARGIN + 126, y, 100, ID_HEIGHT, true)?));
        needs_image(on_page(b.button("50%", MARGIN + 236, y, ROW_W - 236, ID_HALF)?));
        let y = y + ROW_H;
        let keep_aspect_box = b.check(s.keep_aspect, MARGIN, y, COLUMN_W, ID_KEEP_ASPECT)?;
        let keep_aspect = needs_image(on_page(keep(keep_aspect_box, |s| s.keep_aspect)));
        let resize_apply = on_page(button(|s| s.apply, COLUMN2_X, y, COLUMN_W, ID_RESIZE_APPLY)?);

        // ==================== TAB 1: Tone · Filter ====================
        page.set(TAB_TONE);
        let tone_names: [Text; 5] =
            [|s| s.brightness, |s| s.contrast, |s| s.saturation, |s| s.gamma, |s| s.temperature];
        let mut sliders = [HWND::default(); 5];
        let mut values = [HWND::default(); 5];
        for (i, name) in tone_names.into_iter().enumerate() {
            let (y, id) = (TOP + SLIDER_H * i as i32, ID_TONE_SLIDER_BASE + i as i32);
            (sliders[i], values[i]) = slider(name, y, id, -100, 100, 10)?;
        }
        let y = TOP + 5 * SLIDER_H + 2;
        needs_image(on_page(button(|s| s.auto_enhance, MARGIN, y, COLUMN_W, ID_AUTO_ENHANCE)?));
        needs_image(on_page(button(|s| s.reset_adjustments, COLUMN2_X, y, COLUMN_W, ID_RESET)?));
        let y = y + CONTROL_H + 14;
        let (sharpen_slider, sharpen_value) = slider(|s| s.sharpen, y, ID_SHARPEN_SLIDER, 0, 200, 20)?;
        let most_blur = (25.0 * BLUR_STEPS_PER_PX) as i32;
        let (blur_slider, blur_value) = slider(|s| s.blur, y + SLIDER_H, ID_BLUR_SLIDER, 0, most_blur, 4)?;

        // ==================== TAB 2: Cutout ====================
        page.set(TAB_CUTOUT);
        note(|s| s.cutout_hint, TOP)?;
        let y = TOP + LINE_H + 8;
        needs_image(on_page(button(|s| s.cutout_auto_border, MARGIN, y, ROW_W, ID_CUTOUT_AUTO)?));
        let y = y + ROW_H;
        let cutout_wand = needs_image(on_page(b.button(s.cutout_wand_off, MARGIN, y, ROW_W, ID_CUTOUT_WAND)?));
        let y = y + CONTROL_H + 14;
        let (cutout_tol_slider, cutout_tol_value) = slider(|s| s.cutout_tolerance, y, ID_CUTOUT_TOL, 1, 100, 5)?;
        let y = y + SLIDER_H;
        let (cutout_feather_slider, cutout_feather_value) =
            slider(|s| s.cutout_feather, y, ID_CUTOUT_FEATHER, 0, 10, 1)?;
        let y = y + SLIDER_H;
        let cutout_contiguous = needs_image(on_page(check(|s| s.cutout_contiguous, y, ID_CUTOUT_CONTIGUOUS)?));
        let cutout_decontam = needs_image(on_page(check(|s| s.cutout_decontaminate, y + 28, ID_CUTOUT_DECONTAM)?));
        let y = y + 28 + ROW_H + 4;
        let trim_cutout = needs_image(on_page(button(|s| s.trim_alpha, MARGIN, y, ROW_W, ID_TRIM_CUTOUT)?));
        note(|s| s.cutout_brush_tip, y + CONTROL_H + 10)?;

        // ==================== TAB 3: Brush ====================
        page.set(TAB_BRUSH);
        note(|s| s.brush_hint, TOP)?;
        let y = TOP + LINE_H + 8;
        on_page(keep(b.label(s.brush_tool_label, MARGIN, y, 92)?, |s| s.brush_tool_label));
        let brush_combo = needs_image(on_page(b.combo(MARGIN + 96, y, ROW_W - 96, 150, ID_BRUSH_COMBO)?));
        controls::set_items(brush_combo, &brush_labels(s), 0);
        let y = y + CONTROL_H + 14;
        let (brush_radius_slider, brush_radius_value) = slider(|s| s.brush_size, y, ID_BRUSH_RADIUS, 4, 120, 4)?;
        // what this one sets depends on the brush, so it is not one of the fixed texts
        let y = y + SLIDER_H;
        let strength_text = strength_label(s, BrushTool::default());
        let brush_strength_label = on_page(b.heading(strength_text, MARGIN, y, ROW_W - VALUE_W - 6)?);
        let brush_strength_value = on_page(b.value(VALUE_X, y, VALUE_W)?);
        let brush_strength_slider = needs_image(on_page(b.slider(MARGIN, y + SLIDER_DY, ROW_W, ID_BRUSH_STRENGTH)?));
        controls::trackbar_init(brush_strength_slider, 4, 48, 2);
        let y = y + SLIDER_H + 8;
        let brush_done = needs_image(on_page(button(|s| s.brush_done, MARGIN, y, ROW_W, ID_BRUSH_DONE)?));
        note(|s| s.brush_pan_tip, y + CONTROL_H + 10)?;

        // ==================== Fixed Bottom Bar ====================
        b.divider(BAR_Y, WIDTH)?;
        let y = BAR_Y + 8;
        let compare = check(|s| s.compare_original, y, ID_COMPARE)?;
        let y = y + 30;
        let undo = button(|s| s.undo, MARGIN, y, COLUMN_W, ID_UNDO)?;
        let redo = button(|s| s.redo, COLUMN2_X, y, COLUMN_W, ID_REDO)?;
        // the quality on one line: its name, the slider, its value
        let y = y + ROW_H;
        keep(b.label(s.save_quality, MARGIN, y, 84)?, |s| s.save_quality);
        let quality = b.slider(MARGIN + 96, y, ROW_W - 96 - 40, ID_QUALITY)?;
        controls::trackbar_init(quality, 1, 100, 5);
        let quality_value = b.value(WIDTH - MARGIN - 28, y + LABEL_DY, 28)?;
        let y = HEIGHT - MARGIN - CONTROL_H;
        let save = keep(b.primary(s.save, MARGIN, y, COLUMN_W, ID_SAVE)?, |s| s.save);
        button(|s| s.save_as, COLUMN2_X, y, COLUMN_W, ID_SAVE_AS)?;

        let panel = Panel {
            hwnd,
            tabs,
            straighten_slider,
            straighten_value,
            straighten_auto_crop,
            straighten_reset,
            aspect_combo,
            crop_mode,
            crop_apply,
            trim_basic,
            width,
            height,
            keep_aspect,
            resize_apply,
            sliders,
            values,
            sharpen_slider,
            sharpen_value,
            blur_slider,
            blur_value,
            cutout_wand,
            cutout_tol_slider,
            cutout_tol_value,
            cutout_feather_slider,
            cutout_feather_value,
            cutout_contiguous,
            cutout_decontam,
            trim_cutout,
            brush_combo,
            brush_radius_slider,
            brush_radius_value,
            brush_strength_label,
            brush_strength_slider,
            brush_strength_value,
            brush_done,
            compare,
            undo,
            redo,
            quality,
            quality_value,
            save,
            image_controls: image_controls.into_inner(),
            pages: pages.into_inner(),
            texts: texts.into_inner(),
            layout: b.finish(),
        };
        show_page(&panel, TAB_BASIC);
        Ok(panel)
    }
}

/// Shows the panel (creating it on first use). With `activate` false it does not take focus.
pub fn show(owner: HWND, activate: bool, s: &'static Strings) -> Result<(), String> {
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
pub fn set_language(s: &'static Strings) {
    STRINGS.with(|c| c.set(s));
    PANEL.with(|p| {
        let p = p.borrow();
        let Some(p) = p.as_ref() else { return };
        SYNCING.with(|c| c.set(true));
        controls::set_text(p.hwnd, s.panel_title);
        for (i, title) in TABS.iter().enumerate() {
            controls::set_tab_title(p.tabs, i, title(s));
        }
        for (h, text) in &p.texts {
            controls::set_text(*h, text(s));
        }
        let a_sel = controls::selected(p.aspect_combo).unwrap_or(0);
        controls::set_items(p.aspect_combo, &aspect_labels(s), a_sel);
        let b_sel = controls::selected(p.brush_combo).unwrap_or(0);
        controls::set_items(p.brush_combo, &brush_labels(s), b_sel);
        let tool = BrushTool::ALL.get(b_sel).copied().unwrap_or_default();
        controls::set_text(p.brush_strength_label, strength_label(s, tool));
        SYNCING.with(|c| c.set(false));
    });
}

/// Brings the panel (if it exists) into the theme's palette in use.
pub fn apply_theme() {
    if let Some(h) = hwnd()
        && THEMED.with(Cell::get)
    {
        theme::refresh_window(h, theme::Backdrop::Mica);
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
        3 => format!("{:.2}", a.gamma),
        _ => format!("{:+.2}", a.temperature),
    }
}

/// Shows whether the tool a button switches is on: in its text, of `[off, on]`, and in its face.
fn set_switch(button: HWND, on: bool, texts: [&str; 2]) {
    let text = texts[usize::from(on)];
    if controls::text(button) != text {
        controls::set_text(button, text);
    }
    theme::set_role(button, if on { Role::On } else { Role::Plain });
}

/// Shows `st` and `cx` in the controls without reporting anything back.
pub fn sync(st: &PanelState, cx: &PanelContext) {
    let s = STRINGS.with(Cell::get);
    PANEL.with(|p| {
        let p = p.borrow();
        let Some(p) = p.as_ref() else { return };
        SYNCING.with(|c| c.set(true));
        if PAGE.with(Cell::get) != st.tab {
            show_page(p, st.tab);
        }
        let has_image = cx.size.is_some();
        for h in &p.image_controls {
            controls::enable(*h, has_image);
        }

        // Tab 0: Basic · Crop
        controls::trackbar_set(p.straighten_slider, (st.straighten_deg * 10.0).round() as i32);
        controls::set_text(p.straighten_value, &format!("{:+.1}°", st.straighten_deg));
        controls::set_checked(p.straighten_auto_crop, st.straighten_auto_crop);
        controls::enable(p.straighten_reset, has_image && st.straighten_deg.abs() >= 0.05);
        // nothing to trim from an image without transparency
        controls::enable(p.trim_basic, has_image && cx.transparent);
        controls::enable(p.trim_cutout, has_image && cx.transparent);
        let a_idx = AspectPreset::ALL.iter().position(|&a| a == st.aspect).unwrap_or(0);
        if controls::selected(p.aspect_combo) != Some(a_idx) {
            controls::select(p.aspect_combo, a_idx);
        }
        set_switch(p.crop_mode, st.tool == CanvasTool::Crop, [s.crop_mode_off, s.crop_mode_on]);
        controls::enable(p.crop_apply, cx.has_selection);
        let (w, h) = st.resize;
        let shown = |v: u32| if has_image && v > 0 { v.to_string() } else { String::new() };
        for (field, v) in [(p.width, w), (p.height, h)] {
            let text = controls::text(field);
            if field_value(&text) != v || !has_image && !text.is_empty() {
                controls::set_text(field, &shown(v));
            }
        }
        controls::set_checked(p.keep_aspect, st.keep_aspect);
        controls::enable(p.resize_apply, can_apply(st.resize, cx.size));

        // Tab 1: Tone · Filter
        let a = st.adjust;
        let positions = [
            unit_to_position(a.brightness),
            unit_to_position(a.contrast),
            unit_to_position(a.saturation),
            gamma_to_position(a.gamma),
            unit_to_position(a.temperature),
        ];
        for i in 0..5 {
            controls::trackbar_set(p.sliders[i], positions[i]);
            controls::set_text(p.values[i], &adjust_text(i, &a));
        }
        controls::trackbar_set(p.sharpen_slider, (st.sharpen_amount * 100.0).round() as i32);
        controls::set_text(p.sharpen_value, &format!("{:.2}", st.sharpen_amount));
        controls::trackbar_set(p.blur_slider, (st.blur_radius * BLUR_STEPS_PER_PX).round() as i32);
        controls::set_text(p.blur_value, &format!("{:.1} px", st.blur_radius));

        // Tab 2: Cutout
        set_switch(p.cutout_wand, st.tool == CanvasTool::MagicWand, [s.cutout_wand_off, s.cutout_wand_on]);
        controls::trackbar_set(p.cutout_tol_slider, i32::from(st.cutout_tolerance));
        controls::set_text(p.cutout_tol_value, &st.cutout_tolerance.to_string());
        controls::trackbar_set(p.cutout_feather_slider, i32::from(st.cutout_feather));
        controls::set_text(p.cutout_feather_value, &format!("{} px", st.cutout_feather));
        controls::set_checked(p.cutout_contiguous, st.cutout_contiguous);
        controls::set_checked(p.cutout_decontam, st.cutout_decontaminate);

        // Tab 3: Brush
        let b_idx = BrushTool::ALL.iter().position(|&k| k == st.brush_tool).unwrap_or(0);
        if controls::selected(p.brush_combo) != Some(b_idx) {
            controls::select(p.brush_combo, b_idx);
        }
        controls::trackbar_set(p.brush_radius_slider, st.brush_radius as i32);
        controls::set_text(p.brush_radius_value, &format!("{} px", st.brush_radius));
        let strength_text = strength_label(s, st.brush_tool);
        if controls::text(p.brush_strength_label) != strength_text {
            controls::set_text(p.brush_strength_label, strength_text);
        }
        controls::trackbar_set(p.brush_strength_slider, st.brush_strength as i32);
        controls::set_text(p.brush_strength_value, &strength_value(st.brush_tool, st.brush_strength));
        controls::enable(p.brush_done, has_image && st.tool == CanvasTool::Brush);

        // Bottom fixed bar
        controls::set_checked(p.compare, st.compare_original);
        controls::enable(p.compare, cx.edited);
        controls::enable(p.undo, cx.can_undo);
        controls::enable(p.redo, cx.can_redo);
        controls::enable(p.save, cx.edited);
        controls::trackbar_set(p.quality, i32::from(st.quality));
        controls::set_text(p.quality_value, &st.quality.to_string());
        SYNCING.with(|c| c.set(false));
    });
}

fn report(a: PanelAction) {
    post_ui(UiEvent::Panel(a));
}

/// The straighten controls as they stand, as the rotation they ask for: `degrees` in place of
/// the slider's when given.
fn straighten_action(p: &Panel, degrees: Option<f32>) -> PanelAction {
    PanelAction::Straighten {
        degrees: degrees.unwrap_or_else(|| controls::trackbar_get(p.straighten_slider) as f32 / 10.0),
        auto_crop: controls::checked(p.straighten_auto_crop),
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if THEMED.with(Cell::get)
        && let Some(r) = theme::message(msg, wp, lp)
    {
        return r;
    }
    let syncing = SYNCING.with(Cell::get);
    match msg {
        WM_COMMAND if !syncing => {
            let (id, code) = ((wp.0 & 0xffff) as i32, ((wp.0 >> 16) & 0xffff) as u32);
            let action = match (id, code) {
                (ID_ROTATE_LEFT, BN_CLICKED) => Some(PanelAction::Edit(Op::rotate_ccw())),
                (ID_ROTATE_RIGHT, BN_CLICKED) => Some(PanelAction::Edit(Op::rotate_cw())),
                (ID_FLIP_H, BN_CLICKED) => Some(PanelAction::Edit(Op::flip_h())),
                (ID_FLIP_V, BN_CLICKED) => Some(PanelAction::Edit(Op::flip_v())),
                (ID_STRAIGHTEN_AUTO_CROP, BN_CLICKED) => {
                    PANEL.with(|p| p.borrow().as_ref().map(|p| straighten_action(p, None)))
                }
                (ID_STRAIGHTEN_RESET, BN_CLICKED) => {
                    PANEL.with(|p| p.borrow().as_ref().map(|p| straighten_action(p, Some(0.0))))
                }
                (ID_ASPECT_COMBO, CBN_SELCHANGE) => PANEL.with(|p| {
                    let i = p.borrow().as_ref().and_then(|p| controls::selected(p.aspect_combo))?;
                    AspectPreset::ALL.get(i).copied().map(PanelAction::SetAspect)
                }),
                (ID_CROP_MODE, BN_CLICKED) => Some(PanelAction::SetTool(CanvasTool::Crop)),
                (ID_CROP_APPLY, BN_CLICKED) => Some(PanelAction::CropApply),
                (ID_TRIM_BASIC | ID_TRIM_CUTOUT, BN_CLICKED) => Some(PanelAction::TrimAlpha),
                (ID_HALF, BN_CLICKED) => Some(PanelAction::ResizeHalf),
                (ID_RESIZE_APPLY, BN_CLICKED) => Some(PanelAction::ResizeApply),
                (ID_KEEP_ASPECT, BN_CLICKED) => {
                    let on = PANEL.with(|p| p.borrow().as_ref().is_some_and(|p| controls::checked(p.keep_aspect)));
                    Some(PanelAction::KeepAspect(on))
                }
                (ID_WIDTH | ID_HEIGHT, EN_CHANGE) => {
                    let field = PANEL.with(|p| {
                        p.borrow().as_ref().map(|p| controls::text(if id == ID_WIDTH { p.width } else { p.height }))
                    });
                    field.map(|t| field_value(&t)).map(|v| {
                        if id == ID_WIDTH { PanelAction::ResizeWidth(v) } else { PanelAction::ResizeHeight(v) }
                    })
                }
                (ID_AUTO_ENHANCE, BN_CLICKED) => Some(PanelAction::AutoEnhance),
                (ID_RESET, BN_CLICKED) => Some(PanelAction::Adjust(Adjust::default())),
                (ID_CUTOUT_AUTO, BN_CLICKED) => Some(PanelAction::RemoveBgBorder),
                (ID_CUTOUT_WAND, BN_CLICKED) => Some(PanelAction::SetTool(CanvasTool::MagicWand)),
                (ID_CUTOUT_CONTIGUOUS, BN_CLICKED) => {
                    let on =
                        PANEL.with(|p| p.borrow().as_ref().is_some_and(|p| controls::checked(p.cutout_contiguous)));
                    Some(PanelAction::CutoutContiguous(on))
                }
                (ID_CUTOUT_DECONTAM, BN_CLICKED) => {
                    let on = PANEL.with(|p| p.borrow().as_ref().is_some_and(|p| controls::checked(p.cutout_decontam)));
                    Some(PanelAction::CutoutDecontaminate(on))
                }
                (ID_BRUSH_COMBO, CBN_SELCHANGE) => PANEL.with(|p| {
                    let i = p.borrow().as_ref().and_then(|p| controls::selected(p.brush_combo))?;
                    BrushTool::ALL.get(i).copied().map(PanelAction::BrushTool)
                }),
                (ID_BRUSH_DONE, BN_CLICKED) => Some(PanelAction::SetTool(CanvasTool::Pan)),
                (ID_COMPARE, BN_CLICKED) => {
                    let on = PANEL.with(|p| p.borrow().as_ref().is_some_and(|p| controls::checked(p.compare)));
                    Some(PanelAction::CompareOriginal(on))
                }
                (ID_UNDO, BN_CLICKED) => Some(PanelAction::Undo),
                (ID_REDO, BN_CLICKED) => Some(PanelAction::Redo),
                (ID_SAVE, BN_CLICKED) => Some(PanelAction::Save),
                (ID_SAVE_AS, BN_CLICKED) => Some(PanelAction::SaveAs),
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
                        temperature: unit_from_position(pos[4]),
                    };
                    for (i, value) in p.values.iter().enumerate() {
                        controls::set_text(*value, &adjust_text(i, &a));
                    }
                    report(PanelAction::Adjust(a));
                } else if bar == p.straighten_slider {
                    let deg = controls::trackbar_get(p.straighten_slider) as f32 / 10.0;
                    controls::set_text(p.straighten_value, &format!("{deg:+.1}°"));
                    report(straighten_action(p, None));
                } else if bar == p.sharpen_slider {
                    let v = controls::trackbar_get(p.sharpen_slider) as f32 / 100.0;
                    controls::set_text(p.sharpen_value, &format!("{v:.2}"));
                    report(PanelAction::Sharpen(v));
                } else if bar == p.blur_slider {
                    let v = controls::trackbar_get(p.blur_slider) as f32 / BLUR_STEPS_PER_PX;
                    controls::set_text(p.blur_value, &format!("{v:.1} px"));
                    report(PanelAction::Blur(v));
                } else if bar == p.cutout_tol_slider {
                    let v = controls::trackbar_get(p.cutout_tol_slider).clamp(1, 100) as u8;
                    controls::set_text(p.cutout_tol_value, &v.to_string());
                    report(PanelAction::CutoutTolerance(v));
                } else if bar == p.cutout_feather_slider {
                    let v = controls::trackbar_get(p.cutout_feather_slider).clamp(0, 10) as u8;
                    controls::set_text(p.cutout_feather_value, &format!("{v} px"));
                    report(PanelAction::CutoutFeather(v));
                } else if bar == p.brush_radius_slider {
                    let v = controls::trackbar_get(p.brush_radius_slider).clamp(4, 120) as u32;
                    controls::set_text(p.brush_radius_value, &format!("{v} px"));
                    report(PanelAction::BrushRadius(v));
                } else if bar == p.brush_strength_slider {
                    let v = controls::trackbar_get(p.brush_strength_slider).clamp(4, 48) as u32;
                    let tool = controls::selected(p.brush_combo).and_then(|i| BrushTool::ALL.get(i).copied());
                    controls::set_text(p.brush_strength_value, &strength_value(tool.unwrap_or_default(), v));
                    report(PanelAction::BrushStrength(v));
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
            if header.code == TCN_SELCHANGE && !syncing {
                PANEL.with(|p| {
                    if let Some(p) = p.borrow().as_ref()
                        && header.hwndFrom == p.tabs
                    {
                        let idx = unsafe { SendMessageW(p.tabs, TCM_GETCURSEL, None, None) }.0.max(0) as usize;
                        show_page(p, idx);
                        report(PanelAction::SetTab(idx));
                    }
                });
                return LRESULT(0);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            report(PanelAction::Closed);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            PANEL.with(|p| {
                if let Some(p) = p.borrow().as_ref() {
                    SYNCING.with(|c| c.set(true));
                    let dpi = p.layout.dpi_changed(hwnd, wp, lp);
                    controls::fit_tabs(p.tabs, dpi);
                    SYNCING.with(|c| c.set(false));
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

    fn rect_in(parent: HWND, control: HWND) -> RECT {
        let mut r = RECT::default();
        unsafe { GetWindowRect(control, &mut r).unwrap() };
        let mut corners = [POINT { x: r.left, y: r.top }, POINT { x: r.right, y: r.bottom }];
        for p in &mut corners {
            assert!(unsafe { ScreenToClient(parent, p) }.as_bool());
        }
        RECT { left: corners[0].x, top: corners[0].y, right: corners[1].x, bottom: corners[1].y }
    }

    #[test]
    fn the_second_brush_slider_says_what_it_sets() {
        assert_eq!(strength_value(BrushTool::Mosaic, 16), "16 px");
        assert_eq!(strength_value(BrushTool::Blur, 16), "16");
        assert_eq!(strength_value(BrushTool::Erase, 48), "95 %");
        assert_eq!(strength_value(BrushTool::Restore, 24), "50 %");
        for s in [&crate::i18n::KO, &crate::i18n::EN] {
            assert_ne!(strength_label(s, BrushTool::Mosaic), strength_label(s, BrushTool::Blur));
            assert_eq!(strength_label(s, BrushTool::Erase), strength_label(s, BrushTool::Restore));
        }
    }

    #[test]
    fn panel_creates_with_sliders_and_buttons() {
        controls::init_common_controls();
        for s in [&crate::i18n::KO, &crate::i18n::EN] {
            let p = create(HWND::default(), 96, s).expect("edit panel");
            assert!(p.sliders.iter().all(|h| theme::is_trackbar(*h)));
            assert!(theme::is_trackbar(p.quality));
            assert!(theme::is_trackbar(p.straighten_slider));
            assert!(theme::is_trackbar(p.cutout_tol_slider));
            assert!(theme::is_trackbar(p.brush_radius_slider));
            assert!(theme::is_button(p.keep_aspect));
            assert!(theme::is_button(p.compare));
            // the second brush slider's label fits whichever brush names it
            let room = rect_in(p.hwnd, p.brush_strength_label);
            for tool in BrushTool::ALL {
                let text = strength_label(s, tool);
                let (tw, _) = text_size(p.brush_strength_label, text);
                assert!(tw <= room.right - room.left, "{text:?} is {tw} px wide");
            }
            let ex = unsafe { GetWindowLongW(p.hwnd, GWL_EXSTYLE) } as u32;
            assert_eq!(ex & WS_EX_TOOLWINDOW.0, 0, "not a tool window");
            assert_ne!(ex & WS_EX_DLGMODALFRAME.0, 0, "a dialog frame like the settings window's");
            unsafe { DestroyWindow(p.hwnd).unwrap() };
        }
    }

    /// Every slider of the panel is drawn by the program, so every one repaints whole: one left
    /// to the control's own repainting leaves a trail when dragged.
    #[test]
    fn every_slider_repaints_whole() {
        controls::init_common_controls();
        let p = create(HWND::default(), 96, &crate::i18n::KO).expect("edit panel");
        let mut sliders = 0;
        let mut next = unsafe { GetWindow(p.hwnd, GW_CHILD) }.ok();
        while let Some(h) = next {
            if theme::is_trackbar(h) {
                sliders += 1;
                assert_eq!(theme::take_whole_slider(h), theme::enabled(), "slider {}", unsafe { GetDlgCtrlID(h) });
            }
            next = unsafe { GetWindow(h, GW_HWNDNEXT) }.ok();
        }
        assert_eq!(sliders, 13);
        unsafe { DestroyWindow(p.hwnd).unwrap() };
    }

    /// At 100, 125, 150 and 200 % in both languages every visible control on every tab fits
    /// with room (push buttons with at least 8 px on each side), stays inside the panel, and
    /// never overlaps another visible control on that tab.
    #[test]
    fn every_label_fits_with_room_at_every_dpi_in_both_languages() {
        controls::init_common_controls();
        for dpi in [96, 120, 144, 192] {
            let px = |v: i32| controls::scale(v, dpi);
            for s in [&crate::i18n::KO, &crate::i18n::EN] {
                let p = create(HWND::default(), dpi, s).expect("edit panel");
                assert_eq!(theme::primaries(p.hwnd), 1, "one button is filled with the accent");
                let client = RECT { left: 0, top: 0, right: px(WIDTH), bottom: px(HEIGHT) };
                let check_w = unsafe { windows::Win32::UI::HiDpi::GetSystemMetricsForDpi(SM_CXMENUCHECK, dpi) };
                for tab in 0..TABS.len() {
                    show_page(&p, tab);
                    let at = format!("{} tab {tab} at {dpi} DPI", s.panel_title);
                    let mut placed = Vec::new();
                    let mut next = unsafe { GetWindow(p.hwnd, GW_CHILD) }.ok();
                    while let Some(h) = next {
                        let style = unsafe { GetWindowLongW(h, GWL_STYLE) } as u32;
                        if style & WS_VISIBLE.0 != 0 {
                            placed.push((h, rect_in(p.hwnd, h)));
                        }
                        next = unsafe { GetWindow(h, GW_HWNDNEXT) }.ok();
                    }
                    assert!(placed.len() >= 12, "{at}: {} controls", placed.len());
                    for (h, r) in &placed {
                        assert!(
                            r.left >= 0 && r.top >= 0 && r.right <= client.right && r.bottom <= client.bottom,
                            "{at}: {:?} outside the panel: {r:?}",
                            controls::text(*h)
                        );
                        let mut cls = [0u16; 32];
                        let n = unsafe { GetClassNameW(*h, &mut cls) }.max(0) as usize;
                        let class = String::from_utf16_lossy(&cls[..n]);
                        if class.eq_ignore_ascii_case("combobox") || class.eq_ignore_ascii_case("systabcontrol32") {
                            continue;
                        }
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
                            let apart =
                                a.right <= b.left || b.right <= a.left || a.bottom <= b.top || b.bottom <= a.top;
                            let (ta, tb) = (controls::text(*ha), controls::text(*hb));
                            assert!(apart, "{at}: {ta:?} {a:?} overlaps {tb:?} {b:?}");
                        }
                    }
                }
                unsafe { DestroyWindow(p.hwnd).unwrap() };
            }
        }
    }
}

//! Building the window: its class, and its controls in the order Tab goes through them, each in
//! the viewer's look unless high contrast asks for the user's own colours.

use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{COLOR_BTNFACE, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::{SS_ENDELLIPSIS, SS_NOPREFIX};
use windows::Win32::UI::Controls::{LVS_OWNERDATA, LVS_SHOWSELALWAYS};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetWindowRect, IDC_ARROW, LoadCursorW, RegisterClassW, WNDCLASSW, WS_CAPTION, WS_CLIPCHILDREN,
    WS_EX_CONTROLPARENT, WS_EX_DLGMODALFRAME, WS_MAXIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};
use windows::core::{PCWSTR, w};

use super::form::show_options;
use super::layout::{
    AFTER_NUMBER_X, BROWSE_W, BROWSE_X, BUTTON_W, BUTTONS_Y, COMMON_Y, DIVIDER_Y, GAP, INFO_Y, LEFT_FIELD_X,
    LEFT_LABEL_W, LEFT_SECOND_W, LEFT_SECOND_X, LEFT_W, LIST_H, LIST_Y, NUMBER_W, OPTIONS_Y, OUT_Y, PATH_W, PREVIEW_H,
    PREVIEW_Y, PROGRESS_Y, RIGHT_FIELD_X, RIGHT_LABEL_W, RIGHT_W, RIGHT_X, SHOW_RESULT_Y, SLOTS_Y, SOURCE_Y, STATUS_Y,
    UNDER_PATH, WIDTH, design_window_size,
};
use super::list::{COLUMNS, fit_columns, set_column};
use super::{
    ID_BROWSE_OUT, ID_BROWSE_SOURCE, ID_CLOSE, ID_FORMAT, ID_JOBS, ID_KEEP_METADATA, ID_KEEP_TREE, ID_LIST,
    ID_LOSSLESS, ID_MAX_SIDE, ID_OUT, ID_OVERWRITE, ID_QUALITY, ID_RECURSIVE, ID_SHOW_RESULT, ID_SLOT, ID_SOURCE,
    ID_START, ID_STOP, ROWS, STRINGS, Slot, THEMED, Text, Window, preview, wndproc::wndproc,
};
use crate::batch::{self, FormatChoice, MAX_EXTRAS};
use crate::i18n::Strings;
use crate::win::controls::{self, Builder, LABEL_DY, LINE_H, MARGIN, ROW_H};
use crate::win::{theme, wide};

/// The window (hidden) over `owner`, laid out for `dpi` and labelled in `s`'s language, offering
/// `choices`.
pub(super) fn create(
    owner: HWND,
    dpi: u32,
    s: &'static Strings,
    choices: Vec<FormatChoice>,
) -> windows::core::Result<Window> {
    STRINGS.with(|c| c.set(s));
    // the viewer's look, unless high contrast asks for the user's own colours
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
        preview::register_class(instance.into());
        // the background is not painted under the controls: they cover it, and resizing would flicker
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MAXIMIZEBOX | WS_CLIPCHILDREN;
        let ex = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;
        let (w, h) = design_window_size(style, ex, dpi);
        let mut o = RECT::default();
        let _ = GetWindowRect(owner, &mut o);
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
        let b = Builder::new(hwnd, dpi, themed);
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
        let label = |text: Text, x, y, w| -> windows::core::Result<HWND> { Ok(keep(b.label(text(s), x, y, w)?, text)) };
        // a hint on the row starting at `y`
        let hint = |text: Text, x, y, w| -> windows::core::Result<HWND> {
            Ok(keep(b.note(text(s), SS_NOPREFIX, x, y + LABEL_DY, w)?, text))
        };
        // a line the window writes itself: cut with an ellipsis when it is too long
        let line = |x, y, w| b.note("", SS_ENDELLIPSIS, x, y, w);
        let check =
            |text: Text, x, y, w, id| -> windows::core::Result<HWND> { Ok(keep(b.check(text(s), x, y, w, id)?, text)) };
        let button = |text: Text, x, y, w, id| -> windows::core::Result<HWND> {
            Ok(keep(b.button(text(s), x, y, w, id)?, text))
        };

        // created in the order Tab goes through them: the left column, then the right
        label(|s| s.batch_source, MARGIN, SOURCE_Y, LEFT_LABEL_W)?;
        let source = in_form(b.edit(LEFT_FIELD_X, SOURCE_Y, PATH_W, ID_SOURCE, false)?);
        in_form(button(|s| s.browse, BROWSE_X, SOURCE_Y, BROWSE_W, ID_BROWSE_SOURCE)?);
        let y = SOURCE_Y + UNDER_PATH;
        let beside_w = LEFT_SECOND_X - LEFT_FIELD_X - GAP;
        let recursive = in_form(check(|s| s.batch_recursive, LEFT_FIELD_X, y, beside_w, ID_RECURSIVE)?);
        let summary = line(LEFT_SECOND_X, y + LABEL_DY, LEFT_SECOND_W)?;
        let list = b.list(LVS_OWNERDATA | LVS_SHOWSELALWAYS, MARGIN, LIST_Y, LEFT_W, LIST_H, ID_LIST)?;
        for (i, title) in COLUMNS.iter().enumerate() {
            set_column(list, i, title(s), true);
        }
        fit_columns(list, dpi);
        label(|s| s.batch_output, MARGIN, OUT_Y, LEFT_LABEL_W)?;
        let out = in_form(b.edit(LEFT_FIELD_X, OUT_Y, PATH_W, ID_OUT, false)?);
        in_form(button(|s| s.browse, BROWSE_X, OUT_Y, BROWSE_W, ID_BROWSE_OUT)?);
        let y = OUT_Y + UNDER_PATH;
        hint(|s| s.batch_output_hint, LEFT_FIELD_X, y, beside_w)?;
        let keep_tree = check(|s| s.batch_keep_tree, LEFT_SECOND_X, y, LEFT_SECOND_W, ID_KEEP_TREE)?;
        // what every format has
        let number_hint_x = LEFT_FIELD_X + NUMBER_W + GAP;
        let number_hint_w = LEFT_SECOND_X - number_hint_x - GAP;
        let (first, second) = (COMMON_Y, COMMON_Y + ROW_H);
        label(|s| s.batch_max_side, MARGIN, first, LEFT_LABEL_W)?;
        let max_side = in_form(b.edit(LEFT_FIELD_X, first, NUMBER_W, ID_MAX_SIDE, true)?);
        hint(|s| s.batch_max_side_hint, number_hint_x, first, number_hint_w)?;
        let keep_metadata =
            in_form(check(|s| s.batch_keep_metadata, LEFT_SECOND_X, first, LEFT_SECOND_W, ID_KEEP_METADATA)?);
        label(|s| s.batch_jobs, MARGIN, second, LEFT_LABEL_W)?;
        let jobs = in_form(b.edit(LEFT_FIELD_X, second, NUMBER_W, ID_JOBS, true)?);
        hint(|s| s.batch_jobs_hint, number_hint_x, second, number_hint_w)?;
        let overwrite = in_form(check(|s| s.batch_overwrite, LEFT_SECOND_X, second, LEFT_SECOND_W, ID_OVERWRITE)?);
        let progress = b.progress(MARGIN, PROGRESS_Y, LEFT_W)?;
        let status = line(MARGIN, STATUS_Y, LEFT_W)?;

        let preview = b.add(preview::CLASS, "", 0, RIGHT_X, PREVIEW_Y, RIGHT_W, PREVIEW_H, 0)?;
        let info = [line(RIGHT_X, INFO_Y, RIGHT_W)?, line(RIGHT_X, INFO_Y + LINE_H + 2, RIGHT_W)?];
        let show_result = check(|s| s.batch_preview_result_check, RIGHT_X, SHOW_RESULT_Y, RIGHT_W, ID_SHOW_RESULT)?;
        let y = OPTIONS_Y;
        label(|s| s.batch_format, RIGHT_X, y, RIGHT_LABEL_W)?;
        let drop_down_w = WIDTH - MARGIN - RIGHT_FIELD_X;
        // room in the open list for every format
        let format = in_form(b.combo(RIGHT_FIELD_X, y, drop_down_w, 260, ID_FORMAT)?);
        let names: Vec<&str> = choices.iter().map(|c| c.format.name()).collect();
        controls::set_items(format, &names, batch::default_format(&choices));
        let after_w = WIDTH - MARGIN - AFTER_NUMBER_X;
        let y = y + ROW_H;
        label(|s| s.batch_quality, RIGHT_X, y, RIGHT_LABEL_W)?;
        let quality = b.edit(RIGHT_FIELD_X, y, NUMBER_W, ID_QUALITY, true)?;
        let lossless = check(|s| s.batch_lossless, AFTER_NUMBER_X, y, after_w, ID_LOSSLESS)?;
        // the format's own options: what each row shows is decided when a format is chosen
        let mut slots = Vec::new();
        for i in 0..MAX_EXTRAS as i32 {
            let (y, id) = (SLOTS_Y + ROW_H * i, ID_SLOT + 3 * i);
            slots.push(Slot {
                label: b.label("", RIGHT_X, y, RIGHT_LABEL_W)?,
                number: in_form(b.edit(RIGHT_FIELD_X, y, NUMBER_W, id, true)?),
                hint: b.note("", SS_NOPREFIX, AFTER_NUMBER_X, y + LABEL_DY, after_w)?,
                combo: in_form(b.combo(RIGHT_FIELD_X, y, drop_down_w, 120, id + 1)?),
                check: in_form(b.check("", RIGHT_X, y, RIGHT_W, id + 2)?),
            });
        }

        b.divider(DIVIDER_Y, WIDTH)?;
        let close_x = WIDTH - MARGIN - BUTTON_W;
        let start_x = close_x - 2 * (BUTTON_W + GAP);
        let start = keep(b.primary(s.batch_start, start_x, BUTTONS_Y, BUTTON_W, ID_START)?, |s| s.batch_start);
        let stop = button(|s| s.batch_stop, close_x - (BUTTON_W + GAP), BUTTONS_Y, BUTTON_W, ID_STOP)?;
        button(|s| s.close, close_x, BUTTONS_Y, BUTTON_W, ID_CLOSE)?;

        preview::reset(s.batch_preview_none);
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

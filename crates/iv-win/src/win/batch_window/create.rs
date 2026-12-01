//! Building the window: its class, and its controls in the order Tab goes through them, each in
//! the viewer's dark look unless high contrast asks for the user's own colours.

use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_BTNFACE, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::{SS_ENDELLIPSIS, SS_NOPREFIX};
use windows::Win32::UI::Controls::{
    LVM_SETEXTENDEDLISTVIEWSTYLE, LVS_EX_DOUBLEBUFFER, LVS_EX_FULLROWSELECT, LVS_NOSORTHEADER, LVS_OWNERDATA,
    LVS_REPORT, LVS_SHOWSELALWAYS, LVS_SINGLESEL, PBM_SETBARCOLOR, PBM_SETBKCOLOR, PROGRESS_CLASSW, SetWindowTheme,
    WC_LISTVIEWW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CB_ADDSTRING, CB_SETCURSEL, CBS_DROPDOWNLIST, CreateWindowExW,
    ES_AUTOHSCROLL, ES_NUMBER, GetWindowRect, IDC_ARROW, LoadCursorW, RegisterClassW, SendMessageW, WNDCLASSW,
    WS_BORDER, WS_CAPTION, WS_EX_CONTROLPARENT, WS_EX_DLGMODALFRAME, WS_MAXIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_TABSTOP,
    WS_THICKFRAME, WS_VSCROLL,
};
use windows::core::{PCWSTR, w};

use super::form::show_options;
use super::layout::{
    AFTER_NUMBER_X, BROWSE_W, BROWSE_X, BUTTON_W, BUTTONS_Y, COMMON_CHECK_X, COMMON_Y, INFO_Y, LEFT_FIELD_X,
    LEFT_LABEL_W, LEFT_W, LIST_H, LIST_Y, MARGIN, NUMBER_W, OPTIONS_Y, OUT_Y, PATH_W, PREVIEW_H, PREVIEW_Y, PROGRESS_Y,
    RIGHT_FIELD_X, RIGHT_LABEL_W, RIGHT_W, RIGHT_X, SLOTS_Y, WIDTH, design_window_size,
};
use super::list::{COLUMNS, column_widths, set_column};
use super::{
    ID_BROWSE_OUT, ID_BROWSE_SOURCE, ID_CLOSE, ID_FORMAT, ID_JOBS, ID_KEEP_METADATA, ID_KEEP_TREE, ID_LIST,
    ID_LOSSLESS, ID_MAX_SIDE, ID_OUT, ID_OVERWRITE, ID_QUALITY, ID_RECURSIVE, ID_SHOW_RESULT, ID_SLOT, ID_SOURCE,
    ID_START, ID_STOP, ROWS, STRINGS, Slot, THEMED, Text, Window, preview, wndproc::wndproc,
};
use crate::batch::{self, FormatChoice, MAX_EXTRAS};
use crate::i18n::Strings;
use crate::win::controls::{self, Builder};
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
        preview::register_class(instance.into());
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MAXIMIZEBOX;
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
        let combo_style = (CBS_DROPDOWNLIST | WS_TABSTOP.0 as i32 | WS_VSCROLL.0 as i32) as u32;
        // `height` is the open list's
        let drop_down = |x, y, w, height, id| -> windows::core::Result<HWND> {
            let h = b.add(w!("COMBOBOX"), "", combo_style, x, y, w, height, id)?;
            if themed {
                theme::dark_control(h);
            }
            Ok(h)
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

        let preview = b.add(preview::CLASS, "", 0, RIGHT_X, PREVIEW_Y, RIGHT_W, PREVIEW_H, 0)?;
        let info = [line(RIGHT_X, INFO_Y, RIGHT_W)?, line(RIGHT_X, INFO_Y + 20, RIGHT_W)?];
        let show_result = check(|s| s.batch_preview_result_check, RIGHT_X, INFO_Y + 44, RIGHT_W, ID_SHOW_RESULT)?;
        let y = OPTIONS_Y;
        label(|s| s.batch_format, RIGHT_X, y, RIGHT_LABEL_W)?;
        // room in the open list for every format
        let format = in_form(drop_down(RIGHT_FIELD_X, y, 150, 260, ID_FORMAT)?);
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
            let combo = in_form(drop_down(RIGHT_FIELD_X, row, 150, 120, id + 1)?);
            let box_style = (BS_AUTOCHECKBOX | WS_TABSTOP.0 as i32) as u32;
            let check = in_form(b.add(w!("BUTTON"), "", box_style, RIGHT_X, row + 1, RIGHT_W, 22, id + 2)?);
            slots.push(Slot { label, number, hint, combo, check });
        }

        let close_x = WIDTH - MARGIN - BUTTON_W;
        let start = button(|s| s.batch_start, close_x - 2 * (BUTTON_W + 6), BUTTONS_Y, BUTTON_W, ID_START, true)?;
        let stop = button(|s| s.batch_stop, close_x - (BUTTON_W + 6), BUTTONS_Y, BUTTON_W, ID_STOP, false)?;
        button(|s| s.close, close_x, BUTTONS_Y, BUTTON_W, ID_CLOSE, false)?;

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

//! The window procedure: the controls' commands, the waits before listing and previewing, the
//! list's notifications, the dark look's colours and drawing, and resizing.

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Controls::{NM_CUSTOMDRAW, NMHDR};
use windows::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, CBN_SELCHANGE, DefWindowProcW, EN_CHANGE, GWL_EXSTYLE, GWL_STYLE, GetWindowLongW, KillTimer,
    MINMAXINFO, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLOREDIT,
    WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DPICHANGED, WM_GETMINMAXINFO, WM_NOTIFY, WM_SIZE, WM_TIMER,
};

use super::form::{browse, read_form, request_list, show_options, slot_changed, sync_enabled};
use super::layout::{arrange, client_size, design_window_size};
use super::list::list_notify;
use super::preview::request_preview;
use super::{
    ID_BROWSE_OUT, ID_BROWSE_SOURCE, ID_CLOSE, ID_FORMAT, ID_KEEP_METADATA, ID_LIST, ID_LOSSLESS, ID_MAX_SIDE, ID_OUT,
    ID_QUALITY, ID_RECURSIVE, ID_SHOW_RESULT, ID_SOURCE, ID_START, ID_STOP, LIST_DELAY_MS, LIST_TIMER,
    PREVIEW_DELAY_MS, PREVIEW_TIMER, quietly, running, schedule, syncing, themed, with_window,
};
use crate::win::{UiEvent, controls, post_ui, theme};

/// Whether the preview shows the conversion (the box is ticked): it then follows its options.
fn showing_result() -> bool {
    with_window(|w| controls::checked(w.show_result)).unwrap_or(false)
}

/// A command from control `id` (notification `code`).
fn command(hwnd: HWND, id: i32, code: u32) {
    let running = running();
    match (id, code) {
        (ID_SOURCE, EN_CHANGE) | (ID_RECURSIVE, BN_CLICKED) if !running => schedule(hwnd, LIST_TIMER, LIST_DELAY_MS),
        (ID_OUT, EN_CHANGE) => {
            sync_enabled();
            // what lies below the output folder is not listed
            if !running {
                schedule(hwnd, LIST_TIMER, LIST_DELAY_MS);
            }
        }
        (ID_FORMAT, CBN_SELCHANGE) | (ID_LOSSLESS, BN_CLICKED) => {
            if id == ID_FORMAT {
                with_window(show_options);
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
}

pub(super) extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND if !syncing() => {
            command(hwnd, (wp.0 & 0xffff) as i32, ((wp.0 >> 16) & 0xffff) as u32);
            LRESULT(0)
        }
        WM_TIMER => {
            unsafe {
                let _ = KillTimer(Some(hwnd), wp.0);
            }
            match wp.0 {
                LIST_TIMER if !running() => request_list(),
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
            if header.code == NM_CUSTOMDRAW && themed() && theme::is_button(header.hwndFrom) {
                // SAFETY: an NM_CUSTOMDRAW notification carries an NMCUSTOMDRAW
                if let Some(r) = unsafe { theme::custom_draw_button(lp) } {
                    return r;
                }
            }
            LRESULT(0)
        }
        // labels, check boxes and fields in the dark look
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORBTN if themed() => {
            theme::ctl_color(msg, wp, lp).unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
        }
        WM_CLOSE => {
            post_ui(UiEvent::BatchClosed);
            LRESULT(0)
        }
        WM_SIZE => {
            with_window(|w| {
                if w.hwnd == hwnd {
                    arrange(w, client_size(hwnd));
                }
            });
            LRESULT(0)
        }
        // no smaller than the design: everything fits there
        WM_GETMINMAXINFO => {
            if let Some(dpi) = with_window(|w| w.dpi.get()) {
                unsafe {
                    let style = WINDOW_STYLE(GetWindowLongW(hwnd, GWL_STYLE) as u32);
                    let ex = WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
                    let (w, h) = design_window_size(style, ex, dpi);
                    let info = &mut *(lp.0 as *mut MINMAXINFO);
                    info.ptMinTrackSize.x = w;
                    info.ptMinTrackSize.y = h;
                }
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            with_window(|w| {
                quietly(|| {
                    let dpi = w.layout.dpi_changed(hwnd, wp, lp);
                    w.dpi.set(dpi);
                    // the size Windows suggests may be more than the design: the room is handed out
                    arrange(w, client_size(hwnd));
                })
            });
            // the preview was made for the old size
            request_preview();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

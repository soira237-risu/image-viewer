//! The window laid out at every DPI, in both languages and larger than its design: everything
//! fits, nothing overlaps, and the room goes to the file list and the preview.

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    DT_CALCRECT, DT_SINGLELINE, DrawTextW, GetDC, HGDIOBJ, ReleaseDC, ScreenToClient, SelectObject,
};
use windows::Win32::UI::Controls::LVM_GETCOLUMNWIDTH;
use windows::Win32::UI::HiDpi::GetSystemMetricsForDpi;
use windows::Win32::UI::WindowsAndMessaging::{
    BS_AUTOCHECKBOX, CB_GETCOUNT, CB_GETLBTEXT, CB_SETCURSEL, DestroyWindow, GW_CHILD, GW_HWNDNEXT, GWL_STYLE,
    GetClassNameW, GetClientRect, GetDlgItem, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextW, MINMAXINFO,
    SM_CXMENUCHECK, SM_CXVSCROLL, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SendMessageW, SetWindowPos, WM_GETFONT,
    WM_GETMINMAXINFO, WS_VISIBLE,
};

use iv_core::FormatId;
use iv_pipeline::batch::{Preview, Shape};

use super::super::layout::{HEIGHT, LEFT_W, WIDTH, arrange, client_size};
use super::super::list::{STATUS_COLUMN, column_widths};
use super::super::{ID_CLOSE, Window, create, show_options};
use super::{choices, close, open, with};
use crate::batch::{self, Row, RowState};
use crate::win::{controls, theme};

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
        (rect(w.list), rect(w.preview), rect(unsafe { GetDlgItem(Some(hwnd), ID_CLOSE).unwrap() }), file_column(w.list))
    });
    let mut window = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut window).unwrap() };
    let (ww, wh) = (window.right - window.left, window.bottom - window.top);
    // the window resized as the user would: larger by 300 x 200 pixels (at 96 DPI), as far as
    // the screen allows (Windows keeps a resizable window within it)
    unsafe { SetWindowPos(hwnd, None, 0, 0, ww + 300, wh + 200, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE).unwrap() };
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
        assert_eq!(file_column(w.list), before_column + left_dx as isize, "the file column takes the list's new width");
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
                            true => RECT { bottom: p.rect.top + px(controls::CONTROL_H), ..p.rect },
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
            assert_eq!(theme::primaries(w.hwnd), 1, "{at}: one button is filled with the accent");
            // the columns fill the list exactly, with and without its vertical scroll bar, and the
            // file keeps most of it
            let mut list = RECT::default();
            unsafe { GetClientRect(w.list, &mut list).unwrap() };
            assert!(list.right > px(LEFT_W) - px(10), "{at}: {} px inside a list of {} px", list.right, px(LEFT_W));
            for room in [list.right, list.right - arrow_w] {
                let columns = column_widths(room, dpi);
                assert_eq!(columns.iter().sum::<i32>(), room, "{at}: columns {columns:?}");
                assert!(columns[0] >= px(240), "{at}: the file column is {} px", columns[0]);
            }
            for (i, want) in column_widths(list.right, dpi).into_iter().enumerate() {
                let got = unsafe { SendMessageW(w.list, LVM_GETCOLUMNWIDTH, Some(WPARAM(i)), None) }.0 as i32;
                assert_eq!(got, want, "{at}: column {i}");
            }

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
            let huge = Row { path: "a".into(), name: "a".into(), len: Some(u64::MAX / 4), state: RowState::Waiting };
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

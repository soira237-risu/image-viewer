//! The window built hidden (never shown) and driven by its own messages: the form, the format's
//! own options, the list, the preview and reopening. How it fits at every DPI is in `fit`.

mod fit;

use std::cell::Cell;
use std::path::Path;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, GetSysColor};
use windows::Win32::UI::Controls::{LVITEMW, LVM_GETITEMCOUNT, LVM_GETITEMTEXTW, PBM_GETPOS, PBM_GETRANGE};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, CB_GETCOUNT, CB_GETLBTEXT, CB_SETCURSEL, CBN_SELCHANGE, DestroyWindow, GWL_STYLE, GetWindowLongW,
    SendMessageW, WM_COMMAND, WM_TIMER, WS_VISIBLE,
};
use windows::core::PWSTR;

use iv_codec::encode::Encoders;
use iv_core::FormatId;
use iv_pipeline::batch::{Found, Preview, Shape};

use super::layout::RIGHT_W;
use super::list::{select_row, selected_row};
use super::preview::{PANE, fitted};
use super::*;
use crate::batch::Form;
use crate::win::{UiEvent, take_ui, theme};

fn choices() -> Vec<FormatChoice> {
    batch::formats(&Encoders::default())
}

fn start() -> Start {
    Start { source: r"D:\photos\2024".into(), out_dir: String::new(), quality: 82 }
}

fn drain() -> Vec<UiEvent> {
    let mut out = Vec::new();
    while let Some(e) = take_ui() {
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
    let (hwnd, combo, index) = with(|w| (w.hwnd, w.format, w.choices.iter().position(|c| c.format == format).unwrap()));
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
    let Some(UiEvent::BatchStart(form)) = take_ui() else { panic!("Start reports the form") };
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
    assert_eq!(controls::selected(slots[1].combo), Some(0));
    assert_eq!((controls::text(slots[2].label), items(slots[2].combo)), ("Chroma".into(), sampling()));
    assert_eq!([slots[3].label, slots[3].number].map(controls::text), ["Alpha quality", "0"]);

    controls::set_text(slots[0].number, "3");
    unsafe { SendMessageW(slots[1].combo, CB_SETCURSEL, Some(WPARAM(1)), None) };
    command(hwnd, ID_SLOT + 4, CBN_SELCHANGE);
    unsafe { SendMessageW(slots[2].combo, CB_SETCURSEL, Some(WPARAM(2)), None) };
    command(hwnd, ID_SLOT + 7, CBN_SELCHANGE);
    drain();
    command(hwnd, ID_START, BN_CLICKED);
    let Some(UiEvent::BatchStart(form)) = take_ui() else { panic!("Start reports the form") };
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
    let Some(UiEvent::BatchStart(form)) = take_ui() else { panic!("Start reports the form") };
    assert_eq!(
        form.options[3..],
        [pair("progressive", "true"), pair("decoding_speed", "0"), pair("photon_noise", "800")]
    );
    choose(FormatId::Png);
    assert_eq!(items(slots[0].combo), ["Fast", "Default", "Smallest"]);
    assert_eq!(controls::selected(slots[0].combo), Some(1));
    assert_eq!(parts(&slots[1]), [false; 5]);
    // back on AVIF its rows hold what they held
    choose(FormatId::Avif);
    assert_eq!((controls::text(slots[0].number), controls::selected(slots[1].combo)), ("3".into(), Some(1)));
    assert_eq!(controls::selected(slots[2].combo), Some(2));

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
        (items(slots[1].combo), controls::selected(slots[1].combo)),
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
    assert!(take_ui().is_none(), "no second conversion while one runs");
    command(hwnd, ID_STOP, BN_CLICKED);
    assert!(matches!(take_ui(), Some(UiEvent::BatchStop)));
    command(hwnd, ID_CLOSE, BN_CLICKED);
    assert!(matches!(take_ui(), Some(UiEvent::BatchClosed)));
    set_running(false);
    assert!(on(start) && !on(stop) && on(source) && on(quality) && on(format));
    command(hwnd, ID_STOP, BN_CLICKED);
    assert!(take_ui().is_none(), "nothing to stop");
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
    assert_eq!((shown(list, 0, 0), shown(list, 0, 1), shown(list, 0, 2)), ("a.png".into(), "1.2 MB".into(), "".into()));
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
        let back = if THEMED.with(Cell::get) { theme::palette().field } else { unsafe { GetSysColor(COLOR_WINDOW) } };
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
    assert_eq!((controls::long_text(source), controls::long_text(out)), (next.source.clone(), next.out_dir.clone()));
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

//! The conversion's form: the rows of the chosen format's own options, which fields are on,
//! reading the fields, asking for the source's files, and the folder pickers.

use std::path::Path;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, CB_ADDSTRING, CB_RESETCONTENT, CB_SETCURSEL, CBN_SELCHANGE, EN_CHANGE, SW_HIDE, SW_SHOWNA,
    SendMessageW, ShowWindow,
};

use iv_codec::encode::OptionKind;

use super::{ID_BROWSE_SOURCE, ID_SLOT, Window, quietly, running, selected, strings, with_window};
use crate::batch::{self, Form, MAX_EXTRAS, OptionText};
use crate::win::{UiEvent, controls, dialogs, post_ui, wide};

/// Makes the rows under the quality those of the chosen format's own options, worded in the
/// window's language. What the rows held is kept for the format they belonged to and comes back
/// with it; a format chosen for the first time starts on its encoder's defaults.
pub(super) fn show_options(w: &Window) {
    let s = strings();
    quietly(|| {
        let mut kept = w.kept.borrow_mut();
        if let Some(old) = w.shown.get().and_then(|i| w.choices.get(i)) {
            for (slot, spec) in w.slots.iter().zip(old.extras()) {
                let value = slot.value(spec);
                match kept.iter_mut().find(|(format, key, _)| *format == old.format && *key == spec.key) {
                    Some(entry) => entry.2 = value,
                    None => kept.push((old.format, spec.key, value)),
                }
            }
        }
        let index = selected(w.format);
        let choice = index.and_then(|i| w.choices.get(i));
        let mut specs = choice.into_iter().flat_map(|c| c.extras());
        for slot in &w.slots {
            let spec = specs.next();
            let kind = spec.map(|spec| spec.kind);
            let show = |h: HWND, on: bool| unsafe {
                let _ = ShowWindow(h, if on { SW_SHOWNA } else { SW_HIDE });
            };
            let number = matches!(kind, Some(OptionKind::Int { .. }));
            let choices = matches!(kind, Some(OptionKind::Choice { .. }));
            show(slot.label, number || choices);
            show(slot.number, number);
            show(slot.hint, number);
            show(slot.combo, choices);
            show(slot.check, matches!(kind, Some(OptionKind::Bool { .. })));
            let (Some(spec), Some(choice)) = (spec, choice) else { continue };
            let text = batch::option_text(spec.key, s).unwrap_or(OptionText { label: spec.label, hint: "" });
            let value = kept
                .iter()
                .find(|(format, key, _)| *format == choice.format && *key == spec.key)
                .map_or_else(|| batch::default_value(spec), |entry| entry.2.clone());
            match spec.kind {
                OptionKind::Int { .. } => {
                    controls::set_text(slot.label, text.label);
                    controls::set_text(slot.hint, text.hint);
                    controls::set_text(slot.number, &value);
                }
                OptionKind::Bool { .. } => {
                    controls::set_text(slot.check, text.label);
                    controls::set_checked(slot.check, value == "true");
                }
                OptionKind::Choice { values, .. } => {
                    controls::set_text(slot.label, text.label);
                    unsafe {
                        SendMessageW(slot.combo, CB_RESETCONTENT, None, None);
                        for v in values {
                            let name = wide(batch::choice_text(spec.key, v, s));
                            SendMessageW(slot.combo, CB_ADDSTRING, None, Some(LPARAM(name.as_ptr() as isize)));
                        }
                        let at = values.iter().position(|v| *v == value).unwrap_or(0);
                        SendMessageW(slot.combo, CB_SETCURSEL, Some(WPARAM(at)), None);
                    }
                }
            }
        }
        w.shown.set(index);
    });
}

/// Whether a command (`id`, `code`) is a change to one of the format's own option rows.
pub(super) fn slot_changed(id: i32, code: u32) -> bool {
    let n = id - ID_SLOT;
    (0..3 * MAX_EXTRAS as i32).contains(&n) && code == [EN_CHANGE, CBN_SELCHANGE, BN_CLICKED][(n % 3) as usize]
}

/// Turns the fields on or off for the format chosen and for whether a conversion runs
/// ([`batch::enabled`]). A control being turned off hands the focus to Stop or Start, so the
/// keyboard never goes nowhere.
pub(super) fn sync_enabled() {
    let running = running();
    with_window(|w| {
        let choice = selected(w.format).and_then(|i| w.choices.get(i)).copied();
        let e = batch::enabled(choice, controls::checked(w.lossless), &controls::long_text(w.out), running);
        let focus = unsafe { GetFocus() };
        let mut lost_focus = false;
        let mut set = |h: HWND, on: bool| {
            lost_focus |= !on && focus == h;
            controls::enable(h, on);
        };
        for h in &w.form {
            set(*h, e.form);
        }
        set(w.quality, e.quality);
        set(w.lossless, e.lossless);
        set(w.keep_tree, e.keep_tree);
        set(w.start, e.form);
        set(w.stop, e.stop);
        if lost_focus {
            unsafe {
                let _ = SetFocus(Some(if e.stop { w.stop } else { w.start }));
            }
        }
    });
}

/// The fields as they are now.
pub(super) fn read_form() -> Option<Form> {
    with_window(|w| {
        let choice = selected(w.format).and_then(|i| w.choices.get(i))?;
        Some(Form {
            source: controls::long_text(w.source),
            out_dir: controls::long_text(w.out),
            recursive: controls::checked(w.recursive),
            keep_tree: controls::checked(w.keep_tree),
            format: choice.format,
            quality: controls::text(w.quality),
            lossless: controls::checked(w.lossless),
            max_side: controls::text(w.max_side),
            jobs: controls::text(w.jobs),
            keep_metadata: controls::checked(w.keep_metadata),
            overwrite: controls::checked(w.overwrite),
            options: choice.extras().zip(&w.slots).map(|(spec, slot)| (spec.key.into(), slot.value(spec))).collect(),
        })
    })
    .flatten()
}

/// Asks the app to list the source as the fields have it now.
pub(super) fn request_list() {
    let asked = with_window(|w| UiEvent::BatchList {
        source: controls::long_text(w.source),
        recursive: controls::checked(w.recursive),
        out_dir: controls::long_text(w.out),
    });
    if let Some(e) = asked {
        post_ui(e);
    }
}

/// The picker for the source (`id` [`ID_BROWSE_SOURCE`]) or the output folder, starting at what
/// the field holds; the choice goes into the field. The source's lists the pictures in each
/// folder, so the user sees what a folder holds before choosing it (or one file or archive).
pub(super) fn browse(hwnd: HWND, id: i32) {
    let Some(field) = with_window(|w| if id == ID_BROWSE_SOURCE { w.source } else { w.out }) else { return };
    let s = strings();
    let current = controls::long_text(field);
    let current = Path::new(current.trim().trim_matches('"'));
    let chosen = if id == ID_BROWSE_SOURCE {
        let start = Some(current).filter(|p| p.exists());
        let filters = dialogs::viewer_filters(s.filter_images, s.filter_all);
        dialogs::pick_folder_or_file(hwnd, s.pick_source_folder, s.pick_this_folder, &filters, start)
    } else {
        dialogs::pick_folder(hwnd, s.pick_output_folder, Some(current).filter(|p| p.is_dir()))
    };
    if let Some(chosen) = chosen {
        // setting the text reports EN_CHANGE, which brings the fields and the list up to date
        controls::set_text(field, &chosen.display().to_string());
    }
}

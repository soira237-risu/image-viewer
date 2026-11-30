//! Windows' own dialogs: file open/save (`IFileDialog`), questions and messages, and the colour
//! picker.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{COLORREF, E_NOTIMPL, HWND, S_OK};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::UI::Controls::Dialogs::{CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW, ChooseColorW};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FDE_OVERWRITE_RESPONSE, FDE_SHAREVIOLATION_RESPONSE, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog,
    FileSaveDialog, IFileDialog, IFileDialogControlEvents, IFileDialogControlEvents_Impl, IFileDialogCustomize,
    IFileDialogEvents, IFileDialogEvents_Impl, IFileOpenDialog, IFileSaveDialog, IShellItem,
    SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    IDNO, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_YESNO, MB_YESNOCANCEL, MESSAGEBOX_STYLE,
    MessageBoxW,
};
use windows::core::{BOOL, ComObject, Interface, PCWSTR, Ref, Result, implement};

use super::wide;

/// A file type filter: display name and patterns such as `"*.jpg;*.jpeg"`.
pub struct Filter {
    pub name: String,
    pub patterns: String,
}

/// Owns the UTF-16 strings a `COMDLG_FILTERSPEC` array points into.
struct Specs {
    _strings: Vec<(Vec<u16>, Vec<u16>)>,
    specs: Vec<COMDLG_FILTERSPEC>,
}

fn specs(filters: &[Filter]) -> Specs {
    let strings: Vec<(Vec<u16>, Vec<u16>)> = filters.iter().map(|f| (wide(&f.name), wide(&f.patterns))).collect();
    let specs = strings
        .iter()
        .map(|(n, p)| COMDLG_FILTERSPEC { pszName: PCWSTR(n.as_ptr()), pszSpec: PCWSTR(p.as_ptr()) })
        .collect();
    Specs { _strings: strings, specs }
}

fn item_path(item: &IShellItem) -> Option<PathBuf> {
    unsafe {
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// The Open dialog. `None` when cancelled.
pub fn open_file(owner: HWND, filters: &[Filter]) -> Option<PathBuf> {
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let s = specs(filters);
        dlg.SetFileTypes(&s.specs).ok()?;
        dlg.Show(Some(owner)).ok()?;
        item_path(&dlg.GetResult().ok()?)
    }
}

/// The folder picker, titled `title` and starting in `start`. `None` when cancelled.
pub fn pick_folder(owner: HWND, title: &str, start: Option<&Path>) -> Option<PathBuf> {
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let options = dlg.GetOptions().ok()?;
        dlg.SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
        let t = wide(title);
        let _ = dlg.SetTitle(PCWSTR(t.as_ptr()));
        if let Some(dir) = start {
            let d = wide(&dir.to_string_lossy());
            if let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(d.as_ptr()), None) {
                let _ = dlg.SetFolder(&folder);
            }
        }
        dlg.Show(Some(owner)).ok()?;
        item_path(&dlg.GetResult().ok()?)
    }
}

/// The filters of an Open dialog for what the viewer opens: every image format and archive
/// (named `images`), then all files (named `all`).
pub fn viewer_filters(images: &str, all: &str) -> [Filter; 2] {
    let mut patterns: Vec<String> =
        iv_core::FormatId::ALL.iter().flat_map(|f| f.extensions().iter().map(|e| format!("*.{e}"))).collect();
    patterns.extend(iv_pipeline::archive::extensions().map(|e| format!("*.{e}")));
    [Filter { name: images.into(), patterns: patterns.join(";") }, Filter { name: all.into(), patterns: "*.*".into() }]
}

/// Id of the "Select this folder" button [`pick_folder_or_file`] adds to the dialog.
const SELECT_FOLDER: u32 = 1;

/// Listens to the dialog of [`pick_folder_or_file`]: its "Select this folder" button takes the
/// folder the dialog shows and closes it. The dialog calls it only on the thread showing it.
#[implement(IFileDialogEvents, IFileDialogControlEvents)]
#[derive(Default)]
struct FolderButton {
    chosen: RefCell<Option<PathBuf>>,
}

impl IFileDialogEvents_Impl for FolderButton_Impl {
    fn OnFileOk(&self, _: Ref<IFileDialog>) -> Result<()> {
        Ok(())
    }
    fn OnFolderChanging(&self, _: Ref<IFileDialog>, _: Ref<IShellItem>) -> Result<()> {
        Ok(())
    }
    fn OnFolderChange(&self, _: Ref<IFileDialog>) -> Result<()> {
        Ok(())
    }
    fn OnSelectionChange(&self, _: Ref<IFileDialog>) -> Result<()> {
        Ok(())
    }
    // the dialog's own handling
    fn OnShareViolation(&self, _: Ref<IFileDialog>, _: Ref<IShellItem>) -> Result<FDE_SHAREVIOLATION_RESPONSE> {
        Err(E_NOTIMPL.into())
    }
    fn OnTypeChange(&self, _: Ref<IFileDialog>) -> Result<()> {
        Ok(())
    }
    fn OnOverwrite(&self, _: Ref<IFileDialog>, _: Ref<IShellItem>) -> Result<FDE_OVERWRITE_RESPONSE> {
        Err(E_NOTIMPL.into())
    }
}

impl IFileDialogControlEvents_Impl for FolderButton_Impl {
    fn OnItemSelected(&self, _: Ref<IFileDialogCustomize>, _: u32, _: u32) -> Result<()> {
        Ok(())
    }
    fn OnButtonClicked(&self, dialog: Ref<IFileDialogCustomize>, id: u32) -> Result<()> {
        if id != SELECT_FOLDER {
            return Ok(());
        }
        let dialog: IFileDialog = dialog.ok()?.cast()?;
        // a place with no folder on disk (This PC, a library) cannot be converted: the dialog
        // stays open
        let Some(folder) = item_path(&unsafe { dialog.GetFolder() }?) else { return Ok(()) };
        *self.chosen.borrow_mut() = Some(folder);
        unsafe { dialog.Close(S_OK) }
    }
    fn OnCheckButtonToggled(&self, _: Ref<IFileDialogCustomize>, _: u32, _: BOOL) -> Result<()> {
        Ok(())
    }
    fn OnControlActivating(&self, _: Ref<IFileDialogCustomize>, _: u32) -> Result<()> {
        Ok(())
    }
}

/// An Open dialog that picks a folder or a file, titled `title` and starting at `start` (a
/// folder, or a file selected in its folder). Unlike [`pick_folder`] it lists the files in
/// each folder (those of `filters`), so the user can see the pictures in a folder before
/// choosing it: Open picks the selected file, and the added button labelled `select_folder`
/// the folder being shown. `None` when cancelled.
pub fn pick_folder_or_file(
    owner: HWND,
    title: &str,
    select_folder: &str,
    filters: &[Filter],
    start: Option<&Path>,
) -> Option<PathBuf> {
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let options = dlg.GetOptions().ok()?;
        dlg.SetOptions(options | FOS_FORCEFILESYSTEM).ok()?;
        let s = specs(filters);
        dlg.SetFileTypes(&s.specs).ok()?;
        let t = wide(title);
        let _ = dlg.SetTitle(PCWSTR(t.as_ptr()));
        let custom: IFileDialogCustomize = dlg.cast().ok()?;
        let label = wide(select_folder);
        custom.AddPushButton(SELECT_FOLDER, PCWSTR(label.as_ptr())).ok()?;
        let (folder, file) = match start {
            Some(p) if p.is_dir() => (Some(p), None),
            Some(p) if p.is_file() => (p.parent(), p.file_name()),
            _ => (None, None),
        };
        if let Some(dir) = folder {
            let d = wide(&dir.to_string_lossy());
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(d.as_ptr()), None) {
                let _ = dlg.SetFolder(&item);
            }
        }
        if let Some(name) = file {
            let n = wide(&name.to_string_lossy());
            let _ = dlg.SetFileName(PCWSTR(n.as_ptr()));
        }
        let events = ComObject::new(FolderButton::default());
        let listener: IFileDialogEvents = events.to_interface();
        let cookie = dlg.Advise(&listener).ok()?;
        let shown = dlg.Show(Some(owner));
        let _ = dlg.Unadvise(cookie);
        if let Some(folder) = events.chosen.take() {
            return Some(folder);
        }
        shown.ok()?;
        item_path(&dlg.GetResult().ok()?)
    }
}

/// The Save As dialog, starting in `dir` with `file_name` and filter `type_index` (0-based)
/// selected; a name typed without an extension gets the selected type's.
pub fn save_file(
    owner: HWND,
    filters: &[Filter],
    dir: Option<&Path>,
    file_name: &str,
    type_index: usize,
    default_ext: &str,
) -> Option<PathBuf> {
    unsafe {
        let dlg: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let s = specs(filters);
        dlg.SetFileTypes(&s.specs).ok()?;
        dlg.SetFileTypeIndex(type_index as u32 + 1).ok()?;
        let ext = wide(default_ext);
        dlg.SetDefaultExtension(PCWSTR(ext.as_ptr())).ok()?;
        let name = wide(file_name);
        dlg.SetFileName(PCWSTR(name.as_ptr())).ok()?;
        if let Some(dir) = dir {
            let d = wide(&dir.to_string_lossy());
            if let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(d.as_ptr()), None) {
                let _ = dlg.SetFolder(&folder);
            }
        }
        dlg.Show(Some(owner)).ok()?;
        item_path(&dlg.GetResult().ok()?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    Cancel,
}

fn message_box(
    owner: HWND,
    text: &str,
    style: MESSAGEBOX_STYLE,
) -> windows::Win32::UI::WindowsAndMessaging::MESSAGEBOX_RESULT {
    let (t, c) = (wide(text), wide("image-viewer"));
    unsafe { MessageBoxW(Some(owner), PCWSTR(t.as_ptr()), PCWSTR(c.as_ptr()), style) }
}

pub fn ask_yes_no_cancel(owner: HWND, text: &str) -> Answer {
    match message_box(owner, text, MB_YESNOCANCEL | MB_ICONWARNING) {
        IDYES => Answer::Yes,
        IDNO => Answer::No,
        _ => Answer::Cancel,
    }
}

/// A yes/no question with Yes as the default button; `true` for Yes.
pub fn ask_yes_no(owner: HWND, text: &str) -> bool {
    message_box(owner, text, MB_YESNO | MB_ICONWARNING) == IDYES
}

pub fn show_error(owner: HWND, text: &str) {
    message_box(owner, text, MB_OK | MB_ICONERROR);
}

pub fn show_info(owner: HWND, text: &str) {
    message_box(owner, text, MB_OK | MB_ICONINFORMATION);
}

/// An error box with no owner window, shown from a thread of its own and waited for: the
/// calling thread's message loop is not run meanwhile. For a crash, where the window's state is
/// mid-panic and must not see another message, and for failures before there is a window.
pub fn show_fatal(title: &str, text: &str) {
    let (t, c) = (wide(text), wide(title));
    let shown = std::thread::Builder::new().name("error-box".into()).spawn(move || unsafe {
        MessageBoxW(None, PCWSTR(t.as_ptr()), PCWSTR(c.as_ptr()), MB_OK | MB_ICONERROR);
    });
    if let Ok(thread) = shown {
        let _ = thread.join();
    }
}

thread_local! {
    static CUSTOM_COLOURS: RefCell<[COLORREF; 16]> = const { RefCell::new([COLORREF(0x00ff_ffff); 16]) };
}

/// The colour picker, starting at `initial` (sRGB). `None` when cancelled.
pub fn choose_color(owner: HWND, initial: [u8; 3]) -> Option<[u8; 3]> {
    CUSTOM_COLOURS.with(|custom| {
        let mut custom = custom.borrow_mut();
        let [r, g, b] = initial.map(u32::from);
        let mut cc = CHOOSECOLORW {
            lStructSize: size_of::<CHOOSECOLORW>() as u32,
            hwndOwner: owner,
            rgbResult: COLORREF(r | g << 8 | b << 16),
            lpCustColors: custom.as_mut_ptr(),
            Flags: CC_RGBINIT | CC_FULLOPEN,
            ..Default::default()
        };
        let ok = unsafe { ChooseColorW(&mut cc) }.as_bool();
        let c = cc.rgbResult.0;
        ok.then_some([c as u8, (c >> 8) as u8, (c >> 16) as u8])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
    use windows::Win32::UI::Shell::FOS_NOCHANGEDIR;

    /// Relative paths (a file named on the command line) stay valid after a file dialog: unlike
    /// the old `GetOpenFileName`, the item dialogs keep the current folder unless told otherwise.
    #[test]
    fn file_dialogs_never_change_the_current_folder() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let open: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).unwrap();
            let save: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).unwrap();
            for dlg in [&*open, &*save] {
                assert!(dlg.GetOptions().unwrap().contains(FOS_NOCHANGEDIR));
            }
        }
    }
}

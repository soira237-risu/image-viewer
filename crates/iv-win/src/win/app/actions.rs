//! Shell actions: Recycle Bin deletion, clipboard copies, Explorer reveal, About and Drop.

use super::*;

/// Builds the clipboard formats for the image after `ops` (the edits still to replay from
/// `from`): the worker thread of [`App::copy_image`] runs this. Returns the image size and the
/// formats, already in clipboard memory.
fn build_copy(
    from: &Stage,
    orientation: Orientation,
    ops: &[Op],
    cancel: &CancelToken,
) -> iv_core::Result<(u32, u32, Vec<Clip>)> {
    let replayed = iv_ops::apply::replay(from, orientation, ops)?;
    cancel.check()?;
    shell::image_clips(&replayed.end.image, cancel)
}

/// The file in the shell: Recycle Bin, clipboard, Explorer, About.
impl App {
    /// The current file as a full path: the shell resolves relative paths against whatever its
    /// current folder is, which need not be the one the path was given in.
    pub(super) fn current_file(&self) -> Option<PathBuf> {
        let path = &self.current.as_ref()?.path;
        Some(std::path::absolute(path).unwrap_or_else(|_| path.clone()))
    }

    /// Moves the current file to the Recycle Bin, asking first (always when it has unsaved
    /// edits, else as the settings say), and shows the image that followed it in its folder.
    pub(super) fn delete_current(&mut self) {
        if self.busy_saving() {
            return;
        }
        let (Some(hwnd), Some(path)) = (self.hwnd, self.current_file()) else { return };
        if iv_pipeline::archive::split(&path).is_some() {
            return self.set_notice(self.t().archive_page_delete.into());
        }
        let t = self.t();
        let name = file_name(&path);
        // only the file the user is looking at: while the next image loads, the previous one
        // stays on screen (and after a delete, the deleted one does). A file that cannot be shown
        // at all is named in the title bar and may go.
        let unreadable = self.error.is_some() && self.display.is_none();
        if !self.current_shown() && !unreadable {
            return self.set_notice(fill(t.delete_not_shown, &[("name", &name)]));
        }
        let edited = !self.edits.is_empty();
        if self.settings.confirm_delete || edited {
            let mut question = fill(t.delete_confirm, &[("name", &name)]);
            if edited {
                question = format!("{question}\n\n{}", t.delete_unsaved);
            }
            if !dialogs::ask_yes_no(hwnd, &question) {
                return;
            }
        }
        // where it sorted, for finding the image that followed it once it is gone
        let key = SortKey::read(&path);
        match shell::recycle(hwnd, &path) {
            Ok(()) => {
                self.trace.mark(&format!("moved to the Recycle Bin: {}", path.display()));
                self.deleted(&path, &key);
                self.set_notice(fill(t.deleted, &[("name", &name)]));
            }
            Err(e) => {
                diag::log(&format!("{}: not deleted: {e}", path.display()));
                self.set_notice(fill(t.delete_failed, &[("name", &name)]));
            }
        }
    }

    /// The current file is gone: it leaves the folder list and the cache, its edits are
    /// dropped, and the image that followed it (or the new last one) becomes current. An emptied
    /// folder leaves the window empty.
    pub(super) fn deleted(&mut self, path: &Path, key: &SortKey) {
        let deleted = self.current.as_ref().map_or_else(|| path.to_path_buf(), |c| c.path.clone());
        self.crossing = None;
        self.pipeline.invalidate(&deleted);
        self.edits.clear();
        self.selection = None;
        // the image after the deleted one, or the new last one when it was last (then read-ahead
        // runs backwards, towards the images still ahead of the user)
        let mut went_back = false;
        let next = match self.folder.as_mut() {
            Some(folder) => folder.remove(&deleted).or_else(|| folder.index_after_key(key)).map(|i| {
                let last = folder.len().saturating_sub(1);
                went_back = i > last;
                i.min(last)
            }),
            None => {
                // the folder listing has not come back yet (it was for the deleted file and
                // will be dropped as stale): list the folder now
                let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
                match FolderList::scan_sorted(dir, self.settings.sort_order()) {
                    Ok(list) => {
                        let at = list.index_after_key(key);
                        self.folder = Some(list);
                        at
                    }
                    Err(e) => {
                        diag::log(&format!("cannot list {} after deleting: {e}", dir.display()));
                        None
                    }
                }
            }
        };
        let next_path = next.and_then(|i| Some((i, self.folder.as_ref()?.get(i)?.to_path_buf())));
        // whatever is shown now belongs to the deleted file
        self.current = None;
        match next_path {
            Some((i, next)) => {
                self.index = Some(i);
                self.direction = if went_back { -1 } else { 1 };
                self.request(next);
            }
            None => {
                self.folder = None;
                self.index = None;
                self.display = None;
                self.error = None;
                self.after_image_change();
                self.update_title();
            }
        }
    }

    /// The image as it is shown, with its edits (and the frame on screen, for an animation), on
    /// the clipboard: as a plain bitmap for every program and, when it has transparency, as a
    /// bitmap with alpha and as PNG for the programs that keep it. The formats are built on a
    /// worker thread and put on the clipboard when they arrive; a newer copy supersedes an
    /// older one, whose buffers are freed as it is dropped.
    pub(super) fn copy_image(&mut self) {
        if self.hwnd.is_none() {
            return;
        }
        // the edited image, from the preview's pixels when it has them
        let active = self.edits.active();
        let Some((done, from, orientation)) = self.replay_start(active) else {
            return self.set_notice(self.t().copy_not_loaded.into());
        };
        let ops = active[done..].to_vec();
        self.supersede_copy();
        let generation = self.copy_gen;
        let cancel = CancelToken::new();
        self.copy_cancel = cancel.clone();
        let tx = self.tx.clone();
        self.trace.mark(&format!("copying the image {generation} on its thread ({} edits to replay)", ops.len()));
        let spawned = std::thread::Builder::new().name("clipboard-copy".into()).spawn(move || {
            let started = Instant::now();
            let result = iv_core::panic::catch("clipboard", || build_copy(&from, orientation, &ops, &cancel))
                .map_err(|e| e.to_string());
            // a copy told to stop is dropped here, freeing its buffers: nobody looks at it
            if !cancel.is_cancelled() {
                send(&tx, AppEvent::ClipboardReady { generation, result, elapsed: started.elapsed() });
            }
        });
        if let Err(e) = spawned {
            self.trace.mark(&format!("copy not started: {e}"));
            self.set_notice(fill(self.t().clipboard_failed, &[("error", &e.to_string())]));
        }
    }

    /// Something newer goes on the clipboard: an image copy still being built must not replace it
    /// when it finishes.
    pub(super) fn supersede_copy(&mut self) {
        self.copy_cancel.cancel();
        self.copy_gen += 1;
    }

    /// The image copy numbered `generation` is built ([`App::copy_image`]): the formats go on the
    /// clipboard while it is still the latest copy, and are dropped (freeing their memory)
    /// when a newer one has taken its place.
    pub(super) fn handle_clipboard_ready(
        &mut self,
        generation: u64,
        result: Result<(u32, u32, Vec<Clip>), String>,
        elapsed: Duration,
    ) {
        if generation != self.copy_gen {
            self.trace.mark(&format!("copy {generation} dropped: superseded by copy {}", self.copy_gen));
            return;
        }
        let t = self.t();
        let result = result.and_then(|(w, h, items)| {
            let Some(hwnd) = self.hwnd else { return Err("window closed".into()) };
            shell::set_clipboard(hwnd, items).map(|()| (w, h))
        });
        match result {
            Ok((w, h)) => {
                self.trace.mark(&format!("copy {generation} ready in {:.1} ms", elapsed.as_secs_f64() * 1000.0));
                self.trace.mark(&format!("copied the image {w}x{h}"));
                self.set_notice(fill(t.copied_image, &[("width", &w.to_string()), ("height", &h.to_string())]));
            }
            Err(e) => self.set_notice(fill(t.clipboard_failed, &[("error", &e)])),
        }
    }

    /// The current file itself on the clipboard (pasting in Explorer copies it).
    pub(super) fn copy_file(&mut self) {
        let (Some(hwnd), Some(path)) = (self.hwnd, self.current_file()) else { return };
        let t = self.t();
        if iv_pipeline::archive::split(&path).is_some() {
            return self.set_notice(t.archive_page_copy_file.into());
        }
        if !self.file_in_view(&path) {
            return;
        }
        match shell::copy_file(hwnd, &path) {
            Ok(()) => {
                self.supersede_copy();
                self.set_notice(t.copied_file.into());
            }
            Err(e) => self.set_notice(fill(t.clipboard_failed, &[("error", &e)])),
        }
    }

    /// The current file's full path as text. A page inside an archive has the path the viewer
    /// itself opens: the archive's path followed by the page's name.
    pub(super) fn copy_path(&mut self) {
        let (Some(hwnd), Some(path)) = (self.hwnd, self.current_file()) else { return };
        if !self.file_in_view(&path) {
            return;
        }
        let t = self.t();
        match shell::copy_text(hwnd, &path.to_string_lossy()) {
            Ok(()) => {
                self.supersede_copy();
                self.set_notice(t.copied_path.into());
            }
            Err(e) => self.set_notice(fill(t.clipboard_failed, &[("error", &e)])),
        }
    }

    /// Explorer, in the current file's folder with the file selected (for a page inside an
    /// archive: the archive).
    pub(super) fn show_in_folder(&mut self) {
        let Some(path) = self.current_file() else { return };
        let target = iv_pipeline::archive::split(&path).map_or(path, |(archive, _)| archive);
        if let Err(e) = shell::show_in_folder(&target) {
            self.set_notice(fill(self.t().show_in_folder_failed, &[("error", &e)]));
        }
    }

    /// Name, version, and where the settings and the diagnostic log are kept.
    pub(super) fn about(&mut self) {
        let Some(hwnd) = self.hwnd else { return };
        let folder = |d: Option<&Path>| d.map_or_else(|| "-".to_string(), |d| d.display().to_string());
        let config = folder(self.settings_path.as_deref().and_then(Path::parent));
        let logs = folder(diag::default_dir().as_deref());
        let text = fill(
            self.t().about_text,
            &[
                ("version", env!("CARGO_PKG_VERSION")),
                ("config", &config),
                ("logs", &logs),
                ("url", crate::update::REPOSITORY),
            ],
        );
        dialogs::show_info(hwnd, &text);
    }
}

impl Drop for App {
    /// A save the user asked for always finishes, even when the window closed under it (the
    /// process would otherwise end and kill the save thread, leaving the file unsaved). Logoff
    /// and shutdown end the process without this: `WM_ENDSESSION` waits for the save instead.
    fn drop(&mut self) {
        if self.saving.is_some() {
            session::finish_save();
        }
    }
}

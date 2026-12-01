//! Image editing, saving, discard confirmation and extension repair.

use super::*;

/// Editing and saving.
impl App {
    /// Geometry of the current image with its edits, once its size is known.
    pub(super) fn geometry(&self) -> Option<Geometry> {
        let info = self.current.as_ref()?.info.as_ref()?;
        Some(Geometry::new((info.width, info.height), info.orientation, self.edits.active()))
    }

    /// The view follows the edited size (in two-page view, the pages' shared layout does).
    pub(super) fn apply_edits_to_view(&mut self) {
        let Some(g) = self.geometry() else { return };
        let (Some(d), Some(cur)) = (self.display.as_mut(), self.current.as_ref()) else { return };
        if d.path != cur.path {
            return;
        }
        if d.second.is_some() {
            self.relayout_second();
            return;
        }
        if d.view.image_size() != (g.size.0 as f64, g.size.1 as f64) {
            self.panel.resize = g.size;
        }
        d.view.set_image_size(g.size);
        self.invalidate();
    }

    pub(super) fn after_edit_change(&mut self) {
        // the sliders show the newest adjustment in effect
        self.panel.adjust = self
            .edits
            .active()
            .iter()
            .rev()
            .find_map(|o| if let Op::Adjust(a) = o { Some(*a) } else { None })
            .unwrap_or_default();
        self.selection = None;
        if self.edits.is_empty() {
            // back to the plain image: the view returns to its unedited size
            if let (Some(d), Some(info)) = (self.display.as_mut(), self.current.as_ref().and_then(|c| c.info.as_ref()))
                && d.second.is_none()
            {
                d.view.set_image_size(info.display_size());
            }
            self.panel.resize = self.geometry().map_or((0, 0), |g| g.size);
        }
        self.apply_edits_to_view();
        self.sync_panel();
        self.update_title();
        self.invalidate();
    }

    pub(super) fn edit(&mut self, op: Op) {
        if self.busy_saving() {
            return;
        }
        if self.spread.is_some() {
            self.set_notice(self.t().edit_single_page.into());
            return;
        }
        if self.current.as_ref().is_some_and(|c| c.info.is_some()) {
            self.edits.push(op);
            self.trace.mark(&format!("edit: {op:?}"));
            self.after_edit_change();
        }
    }

    pub(super) fn crop_to_selection(&mut self) {
        // the selection is in the pixels of the image on screen, which must be the current one
        if let Some(r) = self.selection.filter(|_| self.current_shown()) {
            self.edit(Op::Crop(r));
        }
    }

    /// A save is running: says so and returns `true`, so the caller leaves alone what the save
    /// is writing.
    pub(super) fn busy_saving(&mut self) -> bool {
        if self.saving.is_some() {
            self.set_notice(self.t().save_busy.into());
        }
        self.saving.is_some()
    }

    /// Saves the edits over the current file in the format of its content (a WebP named `.jpg`
    /// stays WebP). An animation, a page inside an archive or a format nothing can write goes
    /// to Save As instead, with the reason in the title bar. While only the header has been
    /// read and it cannot tell a still image from an animation, nothing is saved and nothing
    /// waiting on the save (`then`) happens; the title bar says to try again. `then` runs once
    /// the save has succeeded.
    pub(super) fn save_in_place(&mut self, then: Option<AfterSave>) {
        if self.busy_saving() {
            return;
        }
        let Some(cur) = &self.current else { return };
        let Some(info) = &cur.info else { return };
        if self.edits.is_empty() {
            return;
        }
        let target = in_place(&self.encoders, &cur.path, info.format, frames(info, cur.full.as_deref()))
            .keeping_depth(info.bits_per_channel);
        self.trace.mark(&format!("save in place: {target:?}"));
        match target {
            InPlace::NotLoaded => self.set_notice(self.t().save_not_loaded.into()),
            InPlace::Write(format) => {
                let req = save_request_as(
                    &self.encoders,
                    &cur.path,
                    self.edits.active(),
                    cur.path.clone(),
                    format,
                    self.panel.quality,
                );
                match req {
                    Ok(req) => self.start_save(req, then),
                    Err(e) => self.set_notice(e.message(self.t())),
                }
            }
            refused => {
                if let Some(reason) = refused.reason(self.t()) {
                    self.set_notice(reason.into());
                }
                self.save_as(then);
            }
        }
    }

    /// Asks for a file name and saves there; the format follows the name's extension.
    pub(super) fn save_as(&mut self, then: Option<AfterSave>) {
        if self.busy_saving() {
            return;
        }
        let (Some(cur), Some(hwnd)) = (&self.current, self.hwnd) else { return };
        let encoders: Vec<_> = self.encoders.all().map(|e| e.info().format).collect();
        let filters: Vec<Filter> = encoders
            .iter()
            .map(|f| Filter {
                name: f.name().to_string(),
                patterns: f.extensions().iter().map(|e| format!("*.{e}")).collect::<Vec<_>>().join(";"),
            })
            .collect();
        // start on the image's own format when it can be written
        let own = cur.info.as_ref().map(|i| i.format);
        let index = encoders.iter().position(|f| Some(*f) == own).unwrap_or(0);
        let ext = encoders.get(index).and_then(|f| f.extensions().first()).copied().unwrap_or("png");
        let stem = cur.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        // archive pages have no folder of their own on disk
        let dir = cur.path.parent().filter(|d| d.is_dir()).map(Path::to_path_buf);
        let Some(dest) = dialogs::save_file(hwnd, &filters, dir.as_deref(), &stem, index, ext) else { return };
        let Some(cur) = &self.current else { return };
        match save_request(&self.encoders, &cur.path, self.edits.active(), dest, self.panel.quality) {
            Ok(req) => self.start_save(req, then),
            Err(e) => self.set_notice(e.message(self.t())),
        }
    }

    /// Exports on a worker thread; the result arrives as [`AppEvent::Saved`]. Until then the
    /// save is isolated: see [`SaveJob`].
    pub(super) fn start_save(&mut self, req: ExportRequest, then: Option<AfterSave>) {
        if self.saving.is_some() {
            return;
        }
        let ops = req.ops.clone();
        let source = req.source.clone();
        let (tx, encoders) = (self.tx.clone(), self.encoders.clone());
        let thread = std::thread::Builder::new()
            .name("save".into())
            .spawn(move || {
                // an encoder crashing must still report back, or the viewer would wait for this save forever
                let result = iv_core::panic::catch("save", || export(&iv_codec::default_registry(), &encoders, &req))
                    .map_err(|e| e.to_string());
                send(&tx, AppEvent::Saved { source: req.source, dest: req.dest, result });
            })
            .expect("spawn save thread");
        self.trace.mark(&format!("saving {}", source.display()));
        // kept where logoff can wait for it, even while a dialog has the app (see `session`)
        session::set_save_thread(thread);
        self.saving = Some(SaveJob { source, ops });
        self.after_save = then;
        self.sync_panel();
        self.update_title();
    }

    pub(super) fn handle_saved(&mut self, source: PathBuf, dest: PathBuf, result: Result<ExportOutcome, String>) {
        let Some(job) = self.saving.take() else { return };
        // the thread has sent its last word: this returns at once
        session::finish_save();
        let then = self.after_save.take();
        match result {
            Ok(outcome) => {
                if then.is_some() {
                    // "will continue when the save finishes": it is happening now
                    self.clear_notice();
                }
                self.trace.mark(&format!("saved {} ({outcome:?})", dest.display()));
                self.pipeline.invalidate(&dest);
                // the edits are in the file now, unless the image or its edits changed since the
                // save started: those are kept as unsaved edits
                let unchanged = self.current.as_ref().is_some_and(|c| c.path == job.source)
                    && self.edits.active() == job.ops.as_slice();
                let saved_edits = self.edits.active().to_vec();
                if unchanged {
                    self.edits.clear();
                }
                if let ExportOutcome::Encoded { dropped_frames, .. } = outcome
                    && dropped_frames > 0
                {
                    self.set_notice(fill(self.t().first_frame_only, &[("count", &dropped_frames.to_string())]));
                }
                if dest == source {
                    if unchanged {
                        // keep the old frame up until the new decode arrives, marked stale, and
                        // drawn with the edits it was saved with: without them the old pixels
                        // would be stretched into the edited (rotated, cropped) size
                        if let Some(d) = self.display.as_mut().filter(|d| d.path == source) {
                            d.kind = Shown::Preview;
                            d.saved_edits = Some(saved_edits);
                        }
                        self.current = None;
                        self.request(source);
                    }
                } else if then.is_none() && unchanged {
                    self.open(dest);
                }
                if let Some(then) = then {
                    self.trace.mark(&format!("after the save: {then:?}"));
                    match then {
                        AfterSave::Navigate(cmd) => self.navigate(cmd, false),
                        AfterSave::Open(path) => self.open(path),
                        AfterSave::Quit => self.quit(),
                    }
                }
            }
            Err(e) => {
                // what was waiting for the save does not happen: the edits are still unsaved
                diag::log(&format!("save failed: {e}"));
                let message = fill(self.t().save_failed, &[("error", &e)]);
                self.set_notice(message.clone());
                if let Some(h) = self.hwnd {
                    dialogs::show_error(h, &message);
                }
            }
        }
        self.sync_panel();
        self.update_title();
    }

    /// Before the current image is replaced or the app closes (`then` says which): asks to
    /// save unsaved edits. `true` means go ahead now. On Yes the save runs like Save (in the
    /// background, or through Save As when the file cannot take it) and `then` follows once it
    /// has succeeded. While a save is running, `then` waits for it instead.
    pub(super) fn confirm_discard(&mut self, then: AfterSave) -> bool {
        if self.saving.is_some() {
            // the latest request wins, except that a pending close is never dropped for a
            // navigation asked for after it
            if !matches!(self.after_save, Some(AfterSave::Quit)) {
                self.after_save = Some(then);
            }
            self.set_notice(self.t().continue_after_save.into());
            return false;
        }
        if self.edits.is_empty() {
            return true;
        }
        let Some(hwnd) = self.hwnd else { return true };
        let name = self.current.as_ref().map(|c| file_name(&c.path)).unwrap_or_default();
        match dialogs::ask_yes_no_cancel(hwnd, &fill(self.t().ask_save_changes, &[("name", &name)])) {
            Answer::Yes => {
                self.save_in_place(Some(then));
                false
            }
            Answer::No => {
                self.edits.clear();
                true
            }
            Answer::Cancel => false,
        }
    }

    /// Renames the current file so its extension matches its content (a WebP named `.jpg`
    /// becomes `.webp`). Never overwrites a file; edits and the view stay as they are.
    pub(super) fn fix_extension(&mut self) {
        if self.busy_saving() {
            return;
        }
        let Some(cur) = &self.current else { return };
        let old = cur.path.clone();
        if iv_pipeline::archive::split(&old).is_some() {
            return self.set_notice(self.t().archive_page_rename.into());
        }
        if !self.file_in_view(&old) {
            return;
        }
        let t = self.t();
        match iv_pipeline::export::fix_extension(&iv_codec::default_registry(), &old) {
            Ok(None) => self.set_notice(t.extension_ok.into()),
            Ok(Some(new)) => {
                self.trace.mark(&format!("renamed {} -> {}", old.display(), new.display()));
                self.renamed(&old, &new);
                self.set_notice(fill(t.extension_fixed, &[("name", &file_name(&new))]));
            }
            Err(iv_core::Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let target = old.with_extension(
                    self.current.as_ref().and_then(|c| c.info.as_ref()).map_or("", |i| i.format.canonical_extension()),
                );
                self.set_notice(fill(t.extension_exists, &[("name", &file_name(&target))]));
            }
            Err(e) => self.set_notice(fill(t.extension_fix_failed, &[("error", &e.to_string())])),
        }
    }

    /// The current file is now called `new`: everything that knew it by `old` follows.
    pub(super) fn renamed(&mut self, old: &Path, new: &Path) {
        self.pipeline.invalidate(old);
        let followed = self.folder.as_mut().and_then(|folder| folder.rename(old, new));
        // without a list that followed (the folder scan, for the old name, has not come back
        // yet and will be dropped as stale, or the list does not know the file), list the
        // folder again under the new name rather than keep an entry for a file that is gone
        let rescan = followed.is_none();
        if rescan {
            self.folder = None;
        }
        self.index = followed;
        if let Some(d) = self.display.as_mut().filter(|d| d.path == old) {
            d.path = new.to_path_buf();
        }
        let Some(cur) = self.current.as_mut() else { return };
        cur.path = new.to_path_buf();
        if cur.full.is_none() {
            // still loading under the old name: ask again under the new one (edits stay)
            self.request(new.to_path_buf());
        }
        if rescan {
            self.scan_folder(new.to_path_buf());
        }
        self.update_title();
    }
}

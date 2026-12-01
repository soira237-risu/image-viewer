//! Image editing, saving, discard confirmation and extension repair.

use super::*;

/// Splits `ops` into `(prefix, trailing_adjusts)` when any pixel-level op is present so the
/// materialized pixel cache stays warm while dragging tone sliders.
pub(super) fn split_pixel_prefix(ops: &[Op]) -> (&[Op], &[Op]) {
    if !iv_ops::has_pixel_ops(ops) {
        return (&[], ops);
    }
    let split = ops.iter().rposition(|o| !matches!(o, Op::Adjust(_))).map_or(0, |i| i + 1);
    (&ops[..split], &ops[split..])
}

/// Editing and saving.
impl App {
    /// Geometry of the current image with its edits, once its size is known.
    pub(super) fn geometry(&self) -> Option<Geometry> {
        let info = self.current.as_ref()?.info.as_ref()?;
        Some(Geometry::new((info.width, info.height), info.orientation, self.edits.active()))
    }

    /// Size of the current image as shown (accounts for pixel ops like free rotation or alpha trim).
    pub(super) fn edited_size(&self) -> Option<(u32, u32)> {
        if let (Some(cur), Some(cache)) = (&self.current, &self.edited_cache)
            && cache.path == cur.path
        {
            return Some((cache.image.width(), cache.image.height()));
        }
        self.geometry().map(|g| g.size)
    }

    /// Recomputes `edited_cache` whenever the active edit stack contains pixel ops.
    pub(super) fn refresh_edited_cache(&mut self) {
        let Some(cur) = &self.current else {
            self.edited_cache = None;
            return;
        };
        let (prefix, _) = split_pixel_prefix(self.edits.active());
        if prefix.is_empty() {
            self.edited_cache = None;
            return;
        }
        if let Some(cache) = &self.edited_cache
            && cache.path == cur.path
            && cache.ops.as_slice() == prefix
        {
            return;
        }
        let Some(full) = cur.full.as_ref() else {
            self.edited_cache = None;
            return;
        };
        let frame = self
            .display
            .as_ref()
            .filter(|d| d.path == cur.path)
            .and_then(|d| d.playback.as_ref())
            .and_then(|p| Some(&full.animation.as_ref()?.frames.get(p.frame)?.image));
        let base = frame.unwrap_or(&full.image);
        match iv_ops::apply::apply_ops_with_restore(base, full.info.orientation, prefix) {
            Ok((image, restore_base)) => {
                let picture = Picture::new(&image, !image.is_opaque());
                self.edited_cache =
                    Some(EditedCache { path: cur.path.clone(), ops: prefix.to_vec(), image, picture, restore_base });
            }
            Err(e) => {
                self.trace.mark(&format!("pixel edit preview failed: {e}"));
                self.edited_cache = None;
            }
        }
    }

    /// The view follows the edited size (in two-page view, the pages' shared layout does).
    pub(super) fn apply_edits_to_view(&mut self) {
        let Some(size) = self.edited_size() else { return };
        let (Some(d), Some(cur)) = (self.display.as_mut(), self.current.as_ref()) else { return };
        if d.path != cur.path {
            return;
        }
        if d.second.is_some() {
            self.relayout_second();
            return;
        }
        if d.view.image_size() != (size.0 as f64, size.1 as f64) {
            self.panel.resize = size;
        }
        d.view.set_image_size(size);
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
        self.crop_drag = None;
        self.crop_hover = None;
        self.brush_live = None;
        if self.panel.tool == CanvasTool::Crop {
            self.panel.tool = CanvasTool::Pan;
        }
        self.refresh_edited_cache();
        if self.edits.is_empty() {
            // back to the plain image: the view returns to its unedited size
            if let (Some(d), Some(info)) = (self.display.as_mut(), self.current.as_ref().and_then(|c| c.info.as_ref()))
                && d.second.is_none()
            {
                d.view.set_image_size(info.display_size());
            }
            self.panel.resize = self.edited_size().unwrap_or((0, 0));
            self.panel.compare_original = false;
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
            let desc = format!("edit: {op:?}");
            self.edits.push(op);
            self.trace.mark(&desc);
            self.after_edit_change();
        }
    }

    pub(super) fn crop_to_selection(&mut self) {
        // the selection is in the pixels of the image on screen, which must be the current one
        if let Some(r) = self.selection.filter(|_| self.current_shown()) {
            self.edit(Op::Crop(r));
        }
    }

    /// Switches the active canvas mouse tool (Pan, Crop, MagicWand, Brush).
    pub(super) fn set_canvas_tool(&mut self, tool: CanvasTool) {
        if self.busy_saving() {
            return;
        }
        if tool != CanvasTool::Pan && self.spread.is_some() {
            self.set_notice(self.t().edit_single_page.into());
            return;
        }
        self.crop_drag = None;
        self.crop_hover = None;
        self.brush_live = None;
        self.panel.tool = tool;
        match tool {
            CanvasTool::Crop => {
                if self.selection.is_none()
                    && let Some(size) = self.edited_size().filter(|_| self.current_shown())
                {
                    let full = Rect { x: 0, y: 0, width: size.0, height: size.1 };
                    self.selection = Some(match self.panel.aspect.ratio(size) {
                        Some(r) => fit_aspect_rect(full, size, r),
                        None => full,
                    });
                }
            }
            CanvasTool::Pan | CanvasTool::MagicWand | CanvasTool::Brush => {
                self.selection = None;
            }
        }
        self.sync_panel();
        self.invalidate();
    }

    /// Applies the active aspect ratio preset to the current crop box if one is shown.
    pub(super) fn apply_crop_aspect(&mut self) {
        if let (Some(sel), Some(size)) = (self.selection, self.edited_size())
            && let Some(r) = self.panel.aspect.ratio(size)
        {
            self.selection = Some(fit_aspect_rect(sel, size, r));
            self.invalidate();
        }
    }

    /// Runs pure-Rust magic-wand removal at image pixel `img_pt`.
    pub(super) fn magic_wand_at(&mut self, img_pt: (f64, f64)) {
        if !self.current_shown() {
            return;
        }
        let Some((w, h)) = self.edited_size() else { return };
        if img_pt.0 < 0.0 || img_pt.1 < 0.0 || img_pt.0 >= w as f64 || img_pt.1 >= h as f64 {
            return;
        }
        let op = Op::MagicWandErase {
            x: (img_pt.0.floor() as u32).min(w - 1),
            y: (img_pt.1.floor() as u32).min(h - 1),
            tolerance: self.panel.cutout_tolerance,
            contiguous: self.panel.cutout_contiguous,
            feather: self.panel.cutout_feather,
            decontaminate: self.panel.cutout_decontaminate,
        };
        self.edit(op);
    }

    /// Computes automatic tone enhancement from the current shown image and applies it as `Op::Adjust`.
    pub(super) fn auto_enhance(&mut self) {
        if self.busy_saving() || !self.current_shown() {
            return;
        }
        if self.spread.is_some() {
            self.set_notice(self.t().edit_single_page.into());
            return;
        }
        let img = if let Some(cache) = &self.edited_cache {
            Some(cache.image.clone())
        } else {
            self.current.as_ref().and_then(|c| c.full.as_ref()).map(|f| f.image.clone())
        };
        let Some(img) = img else {
            self.set_notice(self.t().save_not_loaded.into());
            return;
        };
        let a = iv_ops::filters::auto_enhance(&img);
        self.panel.adjust = a;
        self.edits.push_or_replace(Op::Adjust(a), |o| matches!(o, Op::Adjust(_)));
        self.after_edit_change();
    }

    /// Starts an interactive brush stroke at `img_pt`.
    pub(super) fn begin_brush(&mut self, img_pt: (f64, f64)) {
        if self.busy_saving() || !self.current_shown() {
            return;
        }
        if self.spread.is_some() {
            self.set_notice(self.t().edit_single_page.into());
            return;
        }
        let Some(cur) = &self.current else { return };
        let Some(full) = cur.full.as_ref() else {
            self.set_notice(self.t().save_not_loaded.into());
            return;
        };
        let (edited, mut restore_base) = if let Some(cache) = &self.edited_cache
            && cache.path == cur.path
            && cache.ops.as_slice() == self.edits.active()
        {
            (cache.image.clone(), cache.restore_base.clone())
        } else {
            let frame = self
                .display
                .as_ref()
                .filter(|d| d.path == cur.path)
                .and_then(|d| d.playback.as_ref())
                .and_then(|p| Some(&full.animation.as_ref()?.frames.get(p.frame)?.image));
            let base = frame.unwrap_or(&full.image);
            let Ok(res) = iv_ops::apply::apply_ops_with_restore(base, full.info.orientation, self.edits.active())
            else {
                return;
            };
            res
        };
        let Ok(rgba) = iv_ops::filters::to_rgba8(&edited) else { return };
        let (kind, hardness) = self.panel.brush_tool.to_op(self.panel.brush_strength);
        if kind == iv_ops::BrushKind::Erase && restore_base.is_none() {
            restore_base = Some(rgba.clone());
        }
        let restore_rgba = restore_base.as_ref().and_then(|r| iv_ops::filters::to_rgba8(r).ok());
        let (w, h) = (rgba.width(), rgba.height());
        let mut working = rgba.data().to_vec();
        let radius = self.panel.brush_radius as f32;
        let pt = (img_pt.0 as f32, img_pt.1 as f32);
        iv_ops::brush::paint_points(
            &mut working,
            (w as usize, h as usize),
            kind,
            radius,
            hardness,
            &[pt],
            restore_rgba.as_ref().map(|r| r.data()),
        );
        let Ok(buf) = ImageBuf::new(w, h, iv_core::PixelFormat::Rgba8, working.clone()) else { return };
        let picture = Picture::new(&buf, !buf.is_opaque());
        self.brush_live = Some(LiveBrush {
            kind,
            radius,
            hardness,
            points: vec![pt],
            working,
            size: (w, h),
            restore_base: restore_rgba,
            picture,
        });
        self.invalidate();
    }

    /// Extends the active brush stroke to `img_pt`.
    pub(super) fn move_brush(&mut self, img_pt: (f64, f64)) {
        let Some(live) = self.brush_live.as_mut() else { return };
        let pt = (img_pt.0 as f32, img_pt.1 as f32);
        let prev = *live.points.last().unwrap_or(&pt);
        if (pt.0 - prev.0).hypot(pt.1 - prev.1) < (live.radius * 0.15).clamp(1.0, 6.0) {
            return;
        }
        live.points.push(pt);
        iv_ops::brush::paint_points(
            &mut live.working,
            (live.size.0 as usize, live.size.1 as usize),
            live.kind,
            live.radius,
            live.hardness,
            &[prev, pt],
            live.restore_base.as_ref().map(|r| r.data()),
        );
        if let Ok(buf) = ImageBuf::new(live.size.0, live.size.1, iv_core::PixelFormat::Rgba8, live.working.clone()) {
            live.picture = Picture::new(&buf, !buf.is_opaque());
        }
        self.invalidate();
    }

    /// Commits the finished live brush drag as a single undoable `Op::Brush`.
    pub(super) fn finish_brush(&mut self) {
        let Some(live) = self.brush_live.take() else { return };
        let stroke =
            iv_ops::BrushStroke { kind: live.kind, radius: live.radius, hardness: live.hardness, points: live.points };
        let op = Op::Brush(Arc::new(stroke));
        self.edits.push(op);
        if let Some(cur) = &self.current
            && let Ok(image) = ImageBuf::new(live.size.0, live.size.1, iv_core::PixelFormat::Rgba8, live.working)
        {
            let picture = Picture::new(&image, !image.is_opaque());
            self.edited_cache = Some(EditedCache {
                path: cur.path.clone(),
                ops: self.edits.active().to_vec(),
                image,
                picture,
                restore_base: live.restore_base,
            });
        } else {
            self.refresh_edited_cache();
        }
        self.sync_panel();
        self.update_title();
        self.invalidate();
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

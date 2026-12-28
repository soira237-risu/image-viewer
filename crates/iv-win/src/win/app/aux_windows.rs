//! Auxiliary windows, settings, registration, update check, batch conversion, image info and edit
//! panel.

use super::*;

impl App {
    /// Full screen at start (the `startup_window` setting).
    pub fn start_fullscreen(&mut self) {
        if self.fullscreen.is_none() {
            self.trace.mark("full screen at start");
            self.toggle_fullscreen();
        }
    }

    pub(super) fn toggle_fullscreen(&mut self) {
        let Some(hwnd) = self.hwnd else { return };
        unsafe {
            match self.fullscreen.take() {
                Some(r) => {
                    session::set_fullscreen_placement(None);
                    SetWindowLongPtrW(hwnd, GWL_STYLE, r.style);
                    self.show_menu_bar(r.menu_bar);
                    let _ = SetWindowPlacement(hwnd, &r.placement);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                    );
                }
                None => {
                    let mut placement =
                        WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
                    let _ = GetWindowPlacement(hwnd, &mut placement);
                    let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                    let monitor = windows::Win32::Graphics::Gdi::MonitorFromWindow(
                        hwnd,
                        windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
                    );
                    let mut mi = windows::Win32::Graphics::Gdi::MONITORINFO {
                        cbSize: size_of::<windows::Win32::Graphics::Gdi::MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    let _ = windows::Win32::Graphics::Gdi::GetMonitorInfoW(monitor, &mut mi);
                    // the whole screen is the picture's
                    let menu_bar = self.menu_bar_shown;
                    self.show_menu_bar(false);
                    SetWindowLongPtrW(hwnd, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW.0 as isize) | WS_POPUP.0 as isize);
                    let r = mi.rcMonitor;
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOP),
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                    );
                    session::set_fullscreen_placement(Some(placement));
                    self.fullscreen = Some(Restore { style, placement, menu_bar });
                }
            }
        }
    }

    pub(super) fn toggle_panel(&mut self) {
        self.panel.open = !self.panel.open;
        self.trace.mark(&format!("edit panel: {}", if self.panel.open { "open" } else { "closed" }));
        match (self.panel.open, self.hwnd) {
            (true, Some(h)) => match panel::show(h, !self.no_activate, self.t()) {
                Ok(()) => self.sync_panel(),
                Err(e) => {
                    self.panel.open = false;
                    self.set_notice(e);
                }
            },
            _ => panel::hide(),
        }
    }

    pub(super) fn toggle_settings(&mut self) {
        self.settings_open = !self.settings_open;
        match (self.settings_open, self.hwnd) {
            (true, Some(h)) => {
                if let Err(e) = settings_window::show(h, &self.settings, !self.no_activate) {
                    self.settings_open = false;
                    self.set_notice(e);
                } else {
                    // another copy may have registered itself since: look again
                    self.check_registration(false);
                }
            }
            // F2 again closes it like Cancel: unsaved changes are undone
            _ => settings_window::dismiss(),
        }
    }

    /// Looks where the "Open with" registration points on a thread of its own (the registered
    /// program may sit on a slow or missing drive). With `repair` (at startup), a registration
    /// whose program is gone is moved to this one. The answer comes back as
    /// [`AppEvent::Registration`]. One look runs at a time: asking while one runs (the startup
    /// repair may wait on a slow drive) looks again once it answers, so the line always ends up
    /// showing a look started after the last change.
    pub fn check_registration(&mut self, repair: bool) {
        if self.registration_running {
            self.registration_again = true;
            return;
        }
        let Ok(exe) = std::env::current_exe() else { return };
        let tx = self.tx.clone();
        let t = self.t();
        let spawned = std::thread::Builder::new().name("open-with-check".into()).spawn(move || {
            let start = Instant::now();
            // the thumbnail provider goes with this copy: the DLL next to it
            let dll = crate::thumbs::dll_for(&exe);
            let ((check, repaired), (thumbnails, thumbnails_repaired)) = if repair {
                (shell::repair_registration("", &exe, t), shell::repair_thumbnails("", &dll))
            } else {
                ((shell::registration_check("", &exe), None), (shell::thumbnails_check("", &dll), None))
            };
            let elapsed = start.elapsed();
            send(&tx, AppEvent::Registration { check, repaired, thumbnails, thumbnails_repaired, elapsed });
        });
        match spawned {
            Ok(_) => self.registration_running = true,
            Err(e) => self.trace.mark(&format!("open-with check not started: {e}")),
        }
    }

    pub(super) fn handle_registration(
        &mut self,
        check: Check,
        repaired: Option<Result<(), String>>,
        (thumbnails, thumbnails_repaired): (Check, Option<Result<(), String>>),
        elapsed: Duration,
    ) {
        self.trace.mark(&format!(
            "open-with registration: {check:?}{}, thumbnails: {thumbnails:?}{} ({:.1} ms)",
            repaired.as_ref().map_or(String::new(), |r| format!(", repaired: {r:?}")),
            thumbnails_repaired.as_ref().map_or(String::new(), |r| format!(", repaired: {r:?}")),
            elapsed.as_secs_f64() * 1000.0
        ));
        self.registration_running = false;
        if std::mem::take(&mut self.registration_again) {
            self.check_registration(false);
        }
        let stale = self.registration_running;
        let t = self.t();
        let check = match (check, repaired) {
            (Check::Repair { old }, Some(Ok(()))) => {
                diag::log(&format!("open-with registration moved from {} to this copy", old.display()));
                self.set_notice(fill(t.registration_repaired, &[("path", &old.display().to_string())]));
                Check::Here
            }
            (check, Some(Err(e))) => {
                diag::log(&format!("open-with registration repair: {e}"));
                self.set_notice(fill(t.register_failed, &[("error", &e)]));
                check
            }
            (check, _) => check,
        };
        let thumbnails = match (thumbnails, thumbnails_repaired) {
            (Check::Repair { old }, Some(Ok(()))) => {
                diag::log(&format!("thumbnail registration moved from {} to this copy", old.display()));
                self.set_notice(fill(t.thumbnails_repaired, &[("path", &old.display().to_string())]));
                Check::Here
            }
            (check, Some(Err(e))) => {
                diag::log(&format!("thumbnail registration repair: {e}"));
                self.set_notice(fill(t.thumbnails_failed, &[("error", &e)]));
                check
            }
            (check, _) => check,
        };
        // a newer look is on its way: it says where the registrations point now
        if !stale {
            settings_window::set_registration(check, thumbnails, t);
        }
    }

    /// Starts the check for updates the user asked for, unless one is running. The answer
    /// comes back as [`AppEvent::UpdateChecked`]; nothing waits for it, and if the window
    /// closes first the answer is dropped with the process.
    pub(super) fn check_update(&mut self) {
        if self.update == update::State::Checking {
            return;
        }
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new().name("update-check".into()).spawn(move || {
            send(&tx, AppEvent::UpdateChecked(super::super::update_check::check()));
        });
        match spawned {
            Ok(_) => {
                self.trace.mark("update check started");
                self.update = update::State::Checking;
            }
            Err(e) => {
                self.trace.mark(&format!("update check not started: {e}"));
                self.update = update::State::Done(Err(Failure::NotStarted));
            }
        }
        settings_window::set_update(&self.update, self.t());
    }

    pub(super) fn handle_update(&mut self, result: Result<Outcome, Failure>) {
        self.trace.mark(&format!("update check: {result:?}"));
        if let Err(f) = &result {
            diag::log(&format!("update check: {f:?}"));
        }
        self.update = update::State::Done(result);
        settings_window::set_update(&self.update, self.t());
    }

    /// The page of the newer release the last check found (checked to be this repository's).
    pub(super) fn open_release_page(&mut self) {
        let update::State::Done(Ok(Outcome::Newer { page, .. })) = &self.update else { return };
        let Some(hwnd) = self.hwnd else { return };
        if let Err(e) = shell::open_uri(hwnd, page) {
            self.set_notice(fill(self.t().update_open_failed, &[("error", &e)]));
        }
    }

    /// Opens the batch conversion window on the folder (or archive) being viewed, or hides it.
    /// Hiding it does not stop a conversion.
    pub(super) fn toggle_batch(&mut self) {
        self.batch_open = !self.batch_open;
        self.trace.mark(&format!("batch window: {}", if self.batch_open { "open" } else { "closed" }));
        if self.batch_open {
            let (source, out_dir) = batch::start_folders(self.current.as_ref().map(|c| c.path.as_path()));
            self.show_batch(source, out_dir);
        } else {
            // a preview still being made is for a window no longer on screen
            self.batch_preview_cancel.cancel();
            self.batch_preview_seq += 1;
            batch_window::hide();
        }
    }

    /// Opens the batch conversion window on the image being viewed alone (or brings it up on
    /// it when it is open), so one file gets every option a batch has. While a conversion runs
    /// the window stays on it. Unsaved edits are not converted (the file is read as it is on
    /// disk): the window says so, as Save As is what writes them.
    pub(super) fn convert_current(&mut self) {
        let Some(path) = self.current.as_ref().map(|c| c.path.clone()) else { return };
        self.trace.mark(&format!("convert this file: {}", path.display()));
        self.batch_open = true;
        let (source, out_dir) = batch::start_file(&path);
        // a new job: what the last run left in the bar and the status line is not about this file
        if self.show_batch(source, out_dir) && self.batch.is_none() {
            let note = if self.edits.is_empty() { "" } else { self.t().convert_unsaved_edits };
            batch_window::set_progress(0, 0);
            batch_window::set_status(note);
        }
    }

    /// Shows the batch window starting on `source` and `out_dir`; `false` (with the reason in
    /// the title bar) when it could not be made.
    fn show_batch(&mut self, source: String, out_dir: String) -> bool {
        let Some(h) = self.hwnd else {
            self.batch_open = false;
            return false;
        };
        let start = batch_window::Start { source, out_dir, quality: self.panel.quality };
        let choices = batch::formats(&self.encoders);
        match batch_window::show(h, self.t(), choices, &start, !self.no_activate) {
            Ok(()) => true,
            Err(e) => {
                self.batch_open = false;
                self.set_notice(e);
                false
            }
        }
    }

    /// Starts the conversion `form` describes on a thread of its own, unless one is running or
    /// the form cannot be converted (the window's status line says why). Its events come back as
    /// [`AppEvent::Batch`], its end as [`AppEvent::BatchDone`].
    pub(super) fn start_batch(&mut self, form: batch::Form) {
        if self.batch.is_some() {
            return;
        }
        let t = self.t();
        let plan = match batch::plan(&form, &self.encoders) {
            Ok(plan) => plan,
            Err(e) => {
                self.trace.mark(&format!("batch not started: {e:?}"));
                batch_window::set_status(&e.message(t));
                return;
            }
        };
        self.trace.mark(&format!("batch started: {plan:?}"));
        // the conversion lists the files itself: an answer still on its way is not for its list
        self.batch_list_seq += 1;
        let cancel = CancelToken::new();
        let (tx, encoders, token) = (self.tx.clone(), self.encoders.clone(), cancel.clone());
        let spawned = std::thread::Builder::new().name("batch".into()).spawn(move || {
            let events = tx.clone();
            let report = move |e| send(&events, AppEvent::Batch(e));
            // a crash outside any one file's conversion must still report back, or the window
            // would show a conversion running forever
            let result = iv_core::panic::catch("batch conversion", || {
                Ok(iv_pipeline::batch::run(&plan, &iv_codec::default_registry(), &encoders, &token, &report))
            });
            send(&tx, AppEvent::BatchDone(result.map_err(|e| e.to_string())));
        });
        match spawned {
            Ok(thread) => {
                // kept where quitting and logoff can stop it and wait for it (see `session`)
                session::set_batch(cancel.clone(), thread);
                self.batch = Some(BatchRun { cancel, progress: Progress::default(), stale: true });
                batch_window::set_running(true);
                self.show_batch_progress();
            }
            Err(e) => {
                self.trace.mark(&format!("batch not started: {e}"));
                batch_window::set_status(&fill(t.batch_not_started, &[("error", &e.to_string())]));
            }
        }
    }

    /// Stops the running conversion: the files being converted finish, no more are started.
    pub(super) fn stop_batch(&mut self) {
        if let Some(run) = &mut self.batch {
            run.cancel.cancel();
            run.stale = true;
            self.trace.mark("batch stop asked for");
        }
        self.show_batch_progress();
    }

    pub(super) fn handle_batch(&mut self, e: BatchEvent) {
        let t = self.t();
        let Some(run) = &mut self.batch else { return };
        run.progress.apply(&e);
        run.stale = true;
        match e {
            // the list becomes exactly what is converted, in the conversion's order
            BatchEvent::Listed { files } => {
                self.trace.mark(&format!("batch listed: {} files", files.len()));
                batch_window::set_files(&files);
            }
            BatchEvent::ListFailed { path, error } => {
                batch_window::set_summary(&batch::list_failure_text(&path, &error, t));
            }
            BatchEvent::Item { index, outcome, .. } => batch_window::set_row(index, batch::row_state(&outcome, t)),
        }
    }

    /// Lists the images of the batch window's source on a thread of its own (a large tree on a
    /// slow drive takes a while): the answer comes back as [`AppEvent::BatchListed`]. Not while
    /// a conversion runs, whose list is what it converts.
    pub(super) fn list_batch(&mut self, source: &str, recursive: bool, out_dir: &str) {
        if self.batch.is_some() {
            return;
        }
        self.batch_list_seq += 1;
        let seq = self.batch_list_seq;
        let t = self.t();
        let (source, out_dir) = match batch::folders(source, out_dir) {
            Ok(folders) => folders,
            Err(e) => {
                batch_window::set_files(&[]);
                batch_window::set_summary(&e.message(t));
                return;
            }
        };
        batch_window::set_summary(t.batch_listing);
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new().name("batch-list".into()).spawn(move || {
            let listing = iv_pipeline::batch::list(&[source], recursive, out_dir.as_deref());
            send(&tx, AppEvent::BatchListed { seq, listing });
        });
        if let Err(e) = spawned {
            batch_window::set_summary(&fill(t.batch_not_started, &[("error", &e.to_string())]));
        }
    }

    pub(super) fn handle_batch_listed(&mut self, seq: u64, listing: Listing) {
        // superseded by a newer request, or by a conversion that has listed the files itself
        if seq != self.batch_list_seq || self.batch.is_some() {
            return;
        }
        self.trace.mark(&format!("batch window listed: {} files", listing.found.len()));
        batch_window::set_files(&listing.found);
        if let Some((path, error)) = listing.errors.first() {
            batch_window::set_summary(&batch::list_failure_text(path, error, self.t()));
        }
    }

    /// Makes the preview the batch window asked for on a thread of its own: `path` as it is,
    /// or as `form`'s conversion would make it. The one being made for an earlier request is
    /// told to stop, and its answer is dropped. The answer comes back as
    /// [`AppEvent::BatchPreview`].
    pub(super) fn preview_batch(&mut self, path: Option<PathBuf>, form: Option<batch::Form>, side: u32) {
        self.batch_preview_cancel.cancel();
        self.batch_preview_seq += 1;
        let Some(path) = path else { return };
        let seq = self.batch_preview_seq;
        let plan = match form.map(|f| batch::plan(&f, &self.encoders)) {
            Some(Ok(plan)) => Some(plan),
            // the form cannot be converted as it is: the preview says why
            Some(Err(e)) => return batch_window::set_preview(Err(&e.message(self.t()))),
            None => None,
        };
        let cancel = CancelToken::new();
        self.batch_preview_cancel = cancel.clone();
        let (tx, encoders) = (self.tx.clone(), self.encoders.clone());
        let spawned = std::thread::Builder::new().name("batch-preview".into()).spawn(move || {
            // a codec crashing on the file is that preview's failure
            let result = iv_core::panic::catch("preview", || {
                iv_pipeline::batch::preview(
                    &iv_codec::default_registry(),
                    &encoders,
                    &path,
                    plan.as_ref(),
                    side,
                    &cancel,
                )
            });
            // nobody waits for a preview that was told to stop
            if !cancel.is_cancelled() {
                send(&tx, AppEvent::BatchPreview { seq, result: result.map(Box::new).map_err(|e| e.to_string()) });
            }
        });
        if let Err(e) = spawned {
            batch_window::set_preview(Err(&e.to_string()));
        }
    }

    /// Brings the batch window's bar and status line up to date with the running conversion.
    pub(super) fn show_batch_progress(&mut self) {
        let t = self.t();
        let Some(run) = &mut self.batch else { return };
        if !std::mem::take(&mut run.stale) {
            return;
        }
        batch_window::set_progress(run.progress.done(), run.progress.total);
        let text = if run.cancel.is_cancelled() {
            t.batch_stopping.to_string()
        } else {
            batch::progress_text(&run.progress, t)
        };
        batch_window::set_status(&text);
    }

    pub(super) fn handle_batch_done(&mut self, result: Result<Summary, String>) {
        if self.batch.take().is_none() {
            return;
        }
        // the thread has sent its last word: this returns at once
        session::finish_batch();
        self.trace.mark(&format!("batch finished: {result:?}"));
        let t = self.t();
        let text = match &result {
            Ok(summary) => {
                batch_window::set_progress(summary.total - summary.not_started, summary.total);
                batch::summary_text(summary, t)
            }
            Err(e) => {
                diag::log(&format!("batch conversion: {e}"));
                fill(t.batch_failed, &[("error", e)])
            }
        };
        batch_window::set_running(false);
        batch_window::set_status(&text);
        // the window may be closed: the title bar says how it ended too
        self.set_notice(text);
    }

    pub(super) fn help_rows(&self) -> Vec<crate::help::Row> {
        crate::help::rows(&self.keymap, self.t(), self.settings.wheel_navigates)
    }

    pub(super) fn toggle_help(&mut self) {
        self.help_open = !self.help_open;
        self.trace.mark(&format!("help: {}", if self.help_open { "open" } else { "closed" }));
        match (self.help_open, self.hwnd) {
            (true, Some(h)) => {
                if let Err(e) = help::show(h, self.t(), &self.help_rows(), !self.no_activate) {
                    self.help_open = false;
                    self.set_notice(e);
                }
            }
            _ => help::hide(),
        }
    }

    /// Opens the image info window on the current image, or hides it.
    pub(super) fn toggle_metadata(&mut self) {
        self.meta_open = !self.meta_open;
        self.trace.mark(&format!("image info: {}", if self.meta_open { "open" } else { "closed" }));
        match (self.meta_open, self.hwnd) {
            (true, Some(h)) => match meta_window::show(h, self.t(), !self.no_activate) {
                Ok(()) => {
                    // read again: the window may still show an image from before it was hidden
                    self.meta_for = None;
                    self.refresh_metadata();
                }
                Err(e) => {
                    self.meta_open = false;
                    self.set_notice(e);
                }
            },
            _ => meta_window::hide(),
        }
    }

    /// Has the open image info window follow the current image: reads its metadata on a thread
    /// of its own once its pixels are decoded (they are handed over, so stealth metadata is read
    /// from memory instead of decoding the file again), or straight away when it cannot be
    /// decoded. Nothing happens when the window is closed, while a key flips through images, or
    /// when this image was already read with its pixels.
    pub(super) fn refresh_metadata(&mut self) {
        if !self.meta_open {
            return;
        }
        let Some(cur) = &self.current else {
            self.meta_for = None;
            self.meta_seq += 1;
            meta_window::set_preview(None);
            meta_window::set_nothing();
            return;
        };
        let path = cur.path.clone();
        let pixels = cur.full.clone();
        let failed = self.error.is_some();
        // the pixels are on their way: read once they are here
        if self.quick_browsing || (pixels.is_none() && !failed) {
            // a read of another image still running is not shown
            if self.meta_for.as_ref().is_none_or(|(p, _)| *p != path) {
                self.meta_seq += 1;
                self.meta_for = None;
                meta_window::set_preview(None);
                meta_window::set_loading(&path);
            }
            return;
        }
        if self.meta_for.as_ref().is_some_and(|(p, with_pixels)| *p == path && (*with_pixels || pixels.is_none())) {
            return;
        }
        self.meta_seq += 1;
        self.meta_for = Some((path.clone(), pixels.is_some()));
        meta_window::set_preview(pixels.as_ref().map(|d| &d.image));
        meta_window::set_loading(&path);
        let (seq, tx, registry) = (self.meta_seq, self.tx.clone(), self.registry.clone());
        let spawned = std::thread::Builder::new().name("metadata".into()).spawn(move || {
            let start = Instant::now();
            let result = iv_pipeline::archive::source_for(&path)
                .and_then(|src| registry.metadata(&src, pixels.as_ref().map(|d| &d.image)))
                .map(Box::new)
                .map_err(|e| e.to_string());
            send(&tx, AppEvent::Metadata { seq, path, result, elapsed: start.elapsed() });
        });
        if let Err(e) = spawned {
            self.meta_for = None;
            meta_window::set_failed(&cur.path, e.to_string());
        }
    }

    /// The metadata the info window asked for (request `seq`); an older request's is dropped.
    pub(super) fn handle_metadata(
        &mut self,
        seq: u64,
        path: &Path,
        result: Result<Box<iv_codec::Metadata>, String>,
        elapsed: Duration,
    ) {
        if seq != self.meta_seq || !self.meta_open {
            return;
        }
        match result {
            Ok(m) => {
                self.trace.mark(&format!(
                    "image info read in {:.1} ms: {}",
                    elapsed.as_secs_f64() * 1000.0,
                    m.ai.as_ref().map_or("no AI metadata".to_string(), |ai| format!(
                        "{} ({:?})",
                        ai.generator(),
                        ai.source_kind()
                    ))
                ));
                meta_window::set_metadata(path, m);
            }
            Err(e) => {
                diag::log(&format!("image info of {}: {e}", path.display()));
                meta_window::set_failed(path, e);
            }
        }
    }

    pub(super) fn handle_ui(&mut self, e: UiEvent) {
        match e {
            UiEvent::Panel(a) => self.apply_panel_action(a),
            UiEvent::SettingsChanged(s) => {
                let language_changed = s.language != self.settings.language;
                let help_changed = language_changed || s.wheel_navigates != self.settings.wheel_navigates;
                let zoom_changed = s.zoom_on_open != self.settings.zoom_on_open;
                let theme_changed = s.theme != self.settings.theme;
                let sort_changed = s.sort_order() != self.settings.sort_order();
                let hud_changed = s.floating_hud != self.settings.floating_hud;
                self.settings = s.clamped();
                if zoom_changed {
                    // the image on screen shows the new way at once
                    let open = self.settings.zoom_on_open;
                    self.with_view(|v| v.set_open(open));
                }
                if sort_changed {
                    self.resort();
                }
                if language_changed {
                    let t = self.t();
                    panel::set_language(t);
                    settings_window::set_language(t);
                    batch_window::set_language(t);
                    meta_window::set_language(t);
                    // the status line of a running conversion is worded again
                    if let Some(run) = &mut self.batch {
                        run.stale = true;
                    }
                    self.rebuild_menu_bar();
                    self.update_title();
                }
                if help_changed {
                    help::refresh(self.t(), &self.help_rows());
                }
                self.panel.quality = self.settings.save_quality;
                if theme_changed {
                    // chosen in the settings window, or put back by its Cancel
                    self.apply_theme_setting();
                }
                if hud_changed {
                    // the startup setting shows its effect at once (Tab still toggles it)
                    self.set_hud_visible(self.settings.floating_hud);
                }
                self.settings_changed();
            }
            // Save closes the window once the file is written; a failed write keeps it open
            UiEvent::SettingsSave => {
                if self.save_settings() {
                    self.settings_open = false;
                    settings_window::saved();
                } else {
                    settings_window::save_failed();
                }
            }
            UiEvent::SettingsClosed => {
                self.settings_open = false;
                settings_window::hide();
            }
            UiEvent::HelpClosed => {
                self.help_open = false;
                help::hide();
            }
            UiEvent::MetaClosed => {
                self.meta_open = false;
                meta_window::hide();
            }
            UiEvent::Register(on) => {
                let t = self.t();
                let result = if on { shell::register(t) } else { shell::unregister() };
                self.trace
                    .mark(&format!("open-with registration {}: {result:?}", if on { "added" } else { "removed" }));
                match result {
                    Ok(()) => self.set_notice(if on { t.registered } else { t.unregistered }.into()),
                    Err(e) => {
                        diag::log(&format!("open-with registration: {e}"));
                        self.set_notice(fill(t.register_failed, &[("error", &e)]));
                    }
                }
                self.check_registration(false);
            }
            UiEvent::Thumbnails(on) => {
                let result = shell::change_thumbnails(on, self.t());
                self.trace
                    .mark(&format!("thumbnail registration {}: {result:?}", if on { "added" } else { "removed" }));
                let notice = match result {
                    Ok(notice) => notice,
                    Err(e) => {
                        diag::log(&format!("thumbnail registration: {e}"));
                        e
                    }
                };
                self.set_notice(notice);
                self.check_registration(false);
            }
            UiEvent::BatchList { source, recursive, out_dir } => self.list_batch(&source, recursive, &out_dir),
            UiEvent::BatchPreview { path, form, side } => self.preview_batch(path, form.map(|f| *f), side),
            UiEvent::BatchStart(form) => self.start_batch(form),
            UiEvent::BatchStop => self.stop_batch(),
            UiEvent::BatchClosed => {
                self.batch_preview_cancel.cancel();
                self.batch_preview_seq += 1;
                self.batch_open = false;
                batch_window::hide();
            }
            UiEvent::CheckUpdate => self.check_update(),
            UiEvent::OpenReleasePage => self.open_release_page(),
            UiEvent::OpenDefaultApps => {
                let Some(hwnd) = self.hwnd else { return };
                if let Err(e) = shell::open_uri(hwnd, shell::DEFAULT_APPS_URI) {
                    self.set_notice(fill(self.t().default_apps_failed, &[("error", &e)]));
                }
            }
        }
    }

    /// Uses the theme setting: the palette, the menus' mode, and every open window in it.
    pub(super) fn apply_theme_setting(&mut self) {
        let theme = self.settings.theme;
        let changed = theme::set_mode(theme);
        theme::apply_menu_theme(theme);
        self.trace.mark(&format!("theme {theme:?}: {}", if theme::is_dark() { "dark" } else { "light" }));
        if changed {
            self.restyle_windows();
        }
    }

    /// Windows' app mode changed (`WM_SETTINGCHANGE` "ImmersiveColorSet"): a theme that follows
    /// it takes the new palette.
    pub(super) fn system_theme_changed(&mut self) {
        if self.settings.theme != ThemeMode::System {
            return;
        }
        let changed = theme::refresh_system();
        theme::apply_menu_theme(ThemeMode::System);
        if changed {
            self.trace.mark(&format!("system theme: {}", if theme::is_dark() { "dark" } else { "light" }));
            self.restyle_windows();
        }
    }

    /// Brings every window into the palette in use: the main window's chrome (its title bar
    /// keeps the canvas colour, with text and buttons that read on it) and floating toolbar, and
    /// whichever of the settings, edit panel, help and batch windows have been made.
    fn restyle_windows(&mut self) {
        if theme::enabled() {
            if let Some(hwnd) = self.hwnd {
                theme::style_window(hwnd, theme::Backdrop::Main);
                theme::set_caption_colour(hwnd, self.settings.background);
                unsafe {
                    let _ = DrawMenuBar(hwnd);
                    let _ = RedrawWindow(Some(hwnd), None, None, RDW_FRAME | RDW_INVALIDATE);
                }
            }
            settings_window::apply_theme();
            panel::apply_theme();
            help::apply_theme();
            batch_window::apply_theme();
            meta_window::apply_theme();
        }
        // the floating toolbar is drawn in the frame
        self.invalidate();
    }

    pub(super) fn settings_changed(&mut self) {
        self.style =
            Style { background: self.settings.background, nearest_above_zoom: self.settings.nearest_above_zoom as f64 };
        if let Some(hwnd) = self.hwnd
            && theme::enabled()
        {
            theme::set_caption_colour(hwnd, self.settings.background);
        }
        self.sync_panel();
        self.invalidate();
    }

    /// Writes the settings file; `false` when it could not be written (the notice says why).
    /// Without a settings folder there is nothing to write, which is not a failure.
    pub(super) fn save_settings(&mut self) -> bool {
        let Some(path) = self.settings_path.clone() else { return true };
        match self.settings.save(&path) {
            Ok(None) => self.trace.mark(&format!("settings saved to {}", path.display())),
            // the file it replaced could not be read (the warning at startup): say where it went
            Ok(Some(kept)) => {
                self.trace.mark(&format!("settings saved to {}; old file kept as {}", path.display(), kept.display()));
                self.set_notice(fill(self.t().settings_backed_up, &[("name", &file_name(&kept))]));
            }
            Err(e) => {
                self.set_notice(fill(self.t().settings_error, &[("error", &e)]));
                return false;
            }
        }
        true
    }

    pub(super) fn panel_context(&self) -> PanelContext {
        let shown = self.current.as_ref().is_some_and(|c| self.display.as_ref().is_some_and(|d| d.path == c.path));
        PanelContext {
            size: if shown { self.edited_size() } else { None },
            has_selection: shown && self.selection.is_some(),
            can_undo: self.edits.can_undo(),
            can_redo: self.edits.can_redo(),
            // Save is greyed out while the edits are being saved
            edited: !self.edits.is_empty() && self.saving.is_none(),
            transparent: shown && self.shown_transparent(),
        }
    }

    pub(super) fn sync_panel(&mut self) {
        if !self.panel.open {
            return;
        }
        let cx = self.panel_context();
        if let Some(size) = cx.size
            && self.panel.resize == (0, 0)
        {
            self.panel.resize = size;
        }
        panel::sync(&self.panel, &cx);
    }

    pub(super) fn apply_panel_action(&mut self, action: PanelAction) {
        let size = self.panel_context().size;
        self.clear_notice();
        match action {
            PanelAction::SetTab(tab) => {
                self.panel.tab = tab.min(3);
                // Switching to the Brush tab arms the brush tool automatically; leaving it
                // returns to Pan unless Crop/MagicWand was picked in that tab.
                if self.panel.tab == 3 {
                    self.set_canvas_tool(CanvasTool::Brush);
                } else if self.panel.tool == CanvasTool::Brush
                    || (self.panel.tab != 2 && self.panel.tool == CanvasTool::MagicWand)
                {
                    self.set_canvas_tool(CanvasTool::Pan);
                }
            }
            PanelAction::SetTool(tool) => {
                let next = if self.panel.tool == tool { CanvasTool::Pan } else { tool };
                self.set_canvas_tool(next);
            }
            PanelAction::SetAspect(aspect) => {
                self.panel.aspect = aspect;
                self.apply_crop_aspect();
            }
            PanelAction::CropApply => self.crop_to_selection(),
            PanelAction::CropCancel => self.set_canvas_tool(CanvasTool::Pan),
            PanelAction::TrimAlpha => self.trim_alpha(),
            PanelAction::Straighten { degrees, auto_crop } => {
                // kept for the next rotation when there is none to change now
                self.panel.straighten_auto_crop = auto_crop;
                let degrees = degrees.clamp(-45.0, 45.0);
                let op = (degrees.abs() >= 0.05).then_some(Op::RotateFree { degrees, auto_crop });
                self.slide(op, |o| matches!(o, Op::RotateFree { .. }));
            }
            // the slider springs back (sync_panel below) to the adjustment being saved
            PanelAction::Adjust(_) if self.busy_saving() => {}
            PanelAction::Adjust(a) => {
                self.panel.adjust = a;
                if self.spread.is_some() {
                    self.set_notice(self.t().edit_single_page.into());
                } else if self.current.as_ref().is_some_and(|c| c.info.is_some()) {
                    self.edits.push_or_replace(Op::Adjust(a), |o| matches!(o, Op::Adjust(_)));
                    self.after_edit_change();
                }
            }
            PanelAction::AutoEnhance => self.auto_enhance(),
            PanelAction::Sharpen(amount) => {
                let amount = amount.clamp(0.0, 2.0);
                self.slide((amount > 0.005).then_some(Op::Sharpen { amount }), |o| matches!(o, Op::Sharpen { .. }));
            }
            PanelAction::Blur(radius) => {
                let radius = radius.clamp(0.0, 25.0);
                self.slide((radius >= 0.25).then_some(Op::Blur { radius }), |o| matches!(o, Op::Blur { .. }));
            }
            PanelAction::RemoveBgBorder => {
                let op = Op::RemoveBgBorder {
                    tolerance: self.panel.cutout_tolerance,
                    feather: self.panel.cutout_feather,
                    decontaminate: self.panel.cutout_decontaminate,
                };
                self.edit(op);
            }
            PanelAction::CutoutTolerance(v) => self.panel.cutout_tolerance = v.clamp(1, 100),
            PanelAction::CutoutFeather(v) => self.panel.cutout_feather = v.min(10),
            PanelAction::CutoutContiguous(on) => self.panel.cutout_contiguous = on,
            PanelAction::CutoutDecontaminate(on) => self.panel.cutout_decontaminate = on,
            PanelAction::BrushTool(kind) => {
                self.panel.brush_tool = kind;
                if self.panel.tool != CanvasTool::Brush {
                    self.set_canvas_tool(CanvasTool::Brush);
                }
            }
            PanelAction::BrushRadius(r) => {
                self.panel.brush_radius = r.clamp(4, 120);
                self.invalidate();
            }
            PanelAction::BrushStrength(s) => self.panel.brush_strength = s.clamp(4, 48),
            PanelAction::CompareOriginal(on) => {
                // The original is only looked at: the crop box, the wand and the brushes belong
                // to the edited image and are put away meanwhile. The brush tab's brush comes
                // back with the edited image.
                if on {
                    self.set_canvas_tool(CanvasTool::Pan);
                } else if self.panel.tab == 3 {
                    self.set_canvas_tool(CanvasTool::Brush);
                }
                self.panel.compare_original = on && !self.edits.is_empty();
                self.invalidate();
            }
            PanelAction::Edit(op) => self.edit(op),
            PanelAction::Undo => self.run_command(Command::EditUndo, false),
            PanelAction::Redo => self.run_command(Command::EditRedo, false),
            PanelAction::Save => self.save_in_place(None),
            PanelAction::SaveAs => self.save_as(None),
            PanelAction::Quality(q) => {
                self.panel.quality = q;
                self.settings.save_quality = q;
                // the settings window edits a copy of the settings: keep its quality in step
                settings_window::set_quality(q);
            }
            PanelAction::ResizeWidth(w) => {
                self.panel.resize = typed_resize(self.panel.resize, self.panel.keep_aspect, size, true, w);
            }
            PanelAction::ResizeHeight(h) => {
                self.panel.resize = typed_resize(self.panel.resize, self.panel.keep_aspect, size, false, h);
            }
            PanelAction::ResizeHalf => {
                if let Some(s) = size {
                    self.panel.resize = (s.0.div_ceil(2), s.1.div_ceil(2));
                }
            }
            PanelAction::ResizeApply => {
                let (width, height) = self.panel.resize;
                if width > 0 && height > 0 && size != Some((width, height)) {
                    self.edit(Op::Resize { width, height });
                }
            }
            PanelAction::KeepAspect(on) => self.panel.keep_aspect = on,
            PanelAction::Closed => {
                self.panel.open = false;
                self.panel.tool = CanvasTool::Pan;
                self.panel.compare_original = false;
                self.selection = None;
                self.crop_drag = None;
                self.crop_hover = None;
                self.brush_live = None;
                panel::hide();
                self.invalidate();
            }
        }
        self.sync_panel();
        self.update_title();
    }

    /// The file or folder changed under the panel: edits are gone, fields start over.
    pub(super) fn after_image_change(&mut self) {
        self.panel.adjust = Default::default();
        self.panel.resize = (0, 0);
        self.panel.straighten_deg = 0.0;
        self.panel.sharpen_amount = 0.0;
        self.panel.blur_radius = 0.0;
        self.panel.compare_original = false;
        self.panel.tool = CanvasTool::Pan;
        self.selection = None;
        self.crop_drag = None;
        self.crop_hover = None;
        self.brush_live = None;
        self.edited_cache = None;
        // a replay still running is for the image that was left: its result is dropped
        self.edit_job = None;
        self.edit_failed = None;
        self.sync_panel();
        self.invalidate();
    }
}

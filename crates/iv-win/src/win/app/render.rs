//! Animation playback, menu bar, frame rendering and Win32 input/message handling.

use super::*;

/// Animation.
impl App {
    pub(super) fn schedule_animation(&self) {
        let (Some(h), Some(p)) = (self.hwnd, self.display.as_ref().and_then(|d| d.playback.as_ref())) else { return };
        if p.paused {
            return;
        }
        let ms = p.next_at.saturating_duration_since(Instant::now()).as_millis().clamp(1, u32::MAX as u128) as u32;
        unsafe {
            SetTimer(Some(h), ANIMATION_TIMER, ms, None);
        }
    }

    pub(super) fn tick_animation(&mut self) {
        if let Some(h) = self.hwnd {
            unsafe {
                let _ = KillTimer(Some(h), ANIMATION_TIMER);
            }
        }
        let Some(d) = self.display.as_mut() else { return };
        let Some(p) = d.playback.as_mut() else { return };
        if p.advance(Instant::now()) {
            let Some(anim) = p.decoded.animation.as_ref() else { return };
            d.picture = Picture::new(&anim.frames[p.frame].image, p.decoded.info.has_alpha);
            if p.frame == 0 && !p.loop_logged {
                p.loop_logged = true;
                let expected: Duration = anim.frames.iter().map(|f| f.delay).sum();
                self.trace.mark(&format!(
                    "animation looped: {} frames in {:.0} ms (delays sum to {:.0} ms)",
                    anim.frames.len(),
                    p.started_at.elapsed().as_secs_f64() * 1000.0,
                    expected.as_secs_f64() * 1000.0
                ));
            }
            self.invalidate();
        }
        self.schedule_animation();
    }

    /// Play / pause, next frame, previous frame on the animation on screen (nothing for a still
    /// image, or an image flipped past while a key is held, which does not play).
    pub(super) fn control_animation(&mut self, cmd: Command) {
        let Some(d) = self.display.as_mut() else { return };
        let Some(p) = d.playback.as_mut() else { return };
        let before = p.frame;
        match cmd {
            Command::AnimPlayPause => p.toggle_pause(Instant::now()),
            Command::AnimNextFrame => p.step(true),
            Command::AnimPrevFrame => p.step(false),
            _ => return,
        }
        if p.frame != before
            && let Some(anim) = p.decoded.animation.as_ref()
        {
            d.picture = Picture::new(&anim.frames[p.frame].image, p.decoded.info.has_alpha);
        }
        self.trace.mark(&format!(
            "animation {} at frame {}/{}",
            if p.paused { "paused" } else { "playing" },
            p.frame + 1,
            p.frame_count()
        ));
        // a paused animation sets no timer, so one already set finds nothing to do
        self.schedule_animation();
        self.invalidate();
    }

    /// The frame counter for the animation on screen ("Frame 3 / 24", and whether it is paused),
    /// when the setting shows it.
    pub(super) fn frame_counter_text(&self) -> Option<String> {
        if !self.settings.frame_counter {
            return None;
        }
        let p = self.display.as_ref()?.playback.as_ref()?;
        let t = self.t();
        let text = fill(t.frame_number, &[("n", &(p.frame + 1).to_string()), ("total", &p.frame_count().to_string())]);
        Some(if p.paused { format!("{text} · {}", t.frame_paused) } else { text })
    }
}

/// The menu bar.
impl App {
    /// Puts the menu bar on the window, or takes it off. The window keeps its size; the picture
    /// gets the room that is left.
    pub(super) fn show_menu_bar(&mut self, on: bool) {
        let Some(hwnd) = self.hwnd else { return };
        if on && self.menu_bar.is_none() {
            self.menu_bar = menu::bar(&self.keymap, self.t(), &self.menu_state());
        }
        let menu = if on { self.menu_bar } else { None };
        if on && menu.is_none() {
            diag::log("the menu bar could not be created");
            return;
        }
        if on != self.menu_bar_shown {
            unsafe {
                let _ = SetMenu(hwnd, menu);
            }
            self.menu_bar_shown = on;
            self.trace.mark(&format!("menu bar: {}", if on { "shown" } else { "hidden" }));
        }
    }

    /// The language changed: the menu bar is built again in the new one.
    pub(super) fn rebuild_menu_bar(&mut self) {
        let Some(old) = self.menu_bar.take() else { return };
        if self.menu_bar_shown {
            self.menu_bar = menu::bar(&self.keymap, self.t(), &self.menu_state());
            if let Some(h) = self.hwnd {
                unsafe {
                    let _ = SetMenu(h, self.menu_bar);
                }
            }
            self.menu_bar_shown = self.menu_bar.is_some();
        }
        // off the window now, so it can go
        unsafe {
            let _ = DestroyMenu(old);
        }
    }

    /// DPI of the window (96 before it exists).
    pub(super) fn dpi(&self) -> u32 {
        self.hwnd.map_or(96, |h| unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(h) }).max(96)
    }
}

/// Drawing and window messages.
impl App {
    /// Whether a picture on screen should show its highlights brighter than GDI can on an HDR
    /// monitor (turned on in settings and at least one visible page carries a gain map).
    pub fn shows_highlights(&self) -> bool {
        self.settings.hdr_output
            && self
                .display
                .as_ref()
                .is_some_and(|d| d.picture.has_gain() || d.second.as_ref().is_some_and(|s| s.picture.has_gain()))
    }

    /// Draws again from scratch at the next paint (the monitor changed under the window).
    pub fn redraw(&mut self) {
        self.invalidate();
    }

    /// Whether the floating Acrylic HUD should be drawn over the current image.
    pub(super) fn hud_active(&self) -> bool {
        self.hud_visible
            && self.display.is_some()
            && !self.quick_browsing
            && self.drag_from.is_none()
            && self.select_from.is_none()
    }

    pub(super) fn hud_can_navigate(&self) -> bool {
        self.index.is_some()
            && self
                .folder
                .as_ref()
                .is_some_and(|f| f.len() > 1 || self.settings.at_end == AtEnd::NextFolder && !f.is_empty())
    }

    pub(super) fn hud_status_text(&self) -> Option<String> {
        let d = self.display.as_ref()?;
        let (w, h) = d.view.image_size();
        let pct = (d.view.zoom() * 100.0).round().max(1.0) as u32;
        match (self.index, self.folder.as_ref()) {
            (Some(i), Some(f)) if !f.is_empty() => Some(format!("{} / {}  ·  {w}×{h}  ·  {pct}%", i + 1, f.len())),
            _ => Some(format!("{w}×{h}  ·  {pct}%")),
        }
    }

    /// Shows or hides the floating HUD (Tab, the View menu).
    pub(super) fn toggle_hud(&mut self) {
        self.set_hud_visible(!self.hud_visible);
    }

    /// Turns the floating HUD on or off; off also forgets any hover or press on it.
    pub(super) fn set_hud_visible(&mut self, on: bool) {
        if on == self.hud_visible {
            return;
        }
        self.hud_visible = on;
        if !on {
            if self.hud_pressed.take().is_some() {
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
            self.hud_hover = None;
            self.hud_layout = HudLayout::default();
        }
        self.trace.mark(&format!("floating toolbar {}", if on { "shown" } else { "hidden" }));
        self.invalidate();
    }

    /// Clears the hover highlight of a HUD button (the pointer left it or the window).
    fn clear_hud_hover(&mut self) {
        if self.hud_hover.take().is_some() {
            self.invalidate();
        }
    }

    pub(super) fn on_hud_action(&mut self, action: HudAction) {
        match action {
            HudAction::Prev => self.run_command(Command::NavPrev, false),
            HudAction::Next => self.run_command(Command::NavNext, false),
            HudAction::RotateCw => self.run_command(Command::EditRotateCw, false),
            HudAction::ToggleFit => {
                let fitted = self.display.as_ref().is_some_and(|d| d.view.is_fitted());
                self.run_command(if fitted { Command::ViewActualSize } else { Command::ViewFit }, false);
            }
            HudAction::ToggleEditPanel => self.run_command(Command::ViewToggleEditPanel, false),
            HudAction::ToggleMetadata => self.run_command(Command::ViewToggleMetadata, false),
            HudAction::Settings => self.run_command(Command::AppSettings, false),
        }
    }

    /// Redraws the frame if the state changed since the last paint. `hdr` tells how an HDR
    /// monitor under the window shows light; it is asked only while a picture with highlights
    /// is on screen.
    pub fn render_if_dirty(&mut self, frame: &mut Frame, hdr: &mut dyn FnMut() -> Option<HdrTarget>) {
        let target = if self.shows_highlights() { hdr() } else { None };
        if frame.set_hdr(target) {
            self.dirty = true;
            self.trace.mark(&match target {
                Some(t) => format!(
                    "drawing highlights for HDR: headroom {:.2}, SDR white {:.2} scRGB",
                    t.headroom, t.sdr_white
                ),
                None => "drawing for SDR".into(),
            });
        }
        if !self.dirty && (frame.width(), frame.height()) == self.viewport {
            self.notify_shown();
            return;
        }
        self.dirty = false;
        frame.resize(self.viewport.0, self.viewport.1);
        // redraws that change only the selection (a Shift+drag), the tones (edit panel sliders),
        // the background (settings), brush cursor or HUD hover reuse the resampled image
        frame.keep_resampled(
            self.select_from.is_some()
                || self.crop_drag.is_some()
                || self.panel.open
                || self.panel.tool != CanvasTool::Pan
                || self.settings_open
                || self.hud_active(),
        );
        let t = Instant::now();
        let editing = self.current.as_ref().zip(self.display.as_ref()).is_some_and(|(c, d)| c.path == d.path);
        // "compare with the original" draws the image without its edits
        let comparing = editing && self.panel.compare_original;
        let live: &[Op] = if editing && !comparing { self.edits.active() } else { &[] };
        let mut selection_screen: Option<ScreenRect> = None;
        let mut brush_screen_radius: Option<f64> = None;
        let mut level_grid: Option<ScreenRect> = None;
        match &self.display {
            None => raster::render(frame, &[], None, &self.style),
            Some(d) => {
                // The view is laid out for the edited image. The original is drawn in its place
                // when it has that size (a tone or brush edit lines up pixel for pixel), else
                // whole and in its own shape: stretched into a cropped or rotated image's
                // frame it would show neither what was there nor what it looked like.
                let original = self.current.as_ref().and_then(|c| c.info.as_ref()).map(|i| i.display_size());
                let dest = match original {
                    Some(size) if comparing && (size.0 as f64, size.1 as f64) != d.view.image_size() => {
                        ViewState::new(size, self.viewport).dest_rect()
                    }
                    _ => d.view.dest_rect(),
                };
                let mut pages = Vec::with_capacity(2);
                let live_brush = self.brush_live.as_ref().filter(|_| editing && !comparing);
                let cached_edit = self.edited_cache.as_ref().filter(|c| editing && !comparing && c.path == d.path);
                let id_uv = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
                let main_g = match &d.saved_edits {
                    // the old pixels of a file just saved in place: the saved edits, then any
                    // made since (they apply to the saved file, which is those pixels edited)
                    Some(saved) => {
                        let ops: Vec<Op> = saved.iter().chain(live).cloned().collect();
                        Geometry::new(d.stored, d.orientation, &ops)
                    }
                    None => Geometry::new(d.stored, d.orientation, live),
                };
                match &d.second {
                    None => {
                        if let Some(brush) = live_brush {
                            pages.push(Page { picture: &brush.picture, uv: id_uv, adjusts: &[], dest });
                        } else if let Some(cache) = cached_edit {
                            pages.push(Page {
                                picture: &cache.picture,
                                uv: id_uv,
                                // tone sliders moved after the last pixel-level edit
                                adjusts: &cache.trailing,
                                dest,
                            });
                        } else {
                            pages.push(Page {
                                picture: &d.picture,
                                uv: main_g.display_to_stored_uv(),
                                adjusts: &main_g.adjusts,
                                dest,
                            });
                        }
                    }
                    Some(s) => {
                        // a whole number of screen pixels, so both pages start on whole pixels too
                        let main_w = (dest.width * s.fraction).round();
                        let second_w = dest.width - main_w;
                        let rtl = self.spread.unwrap_or(true);
                        let (main_x, second_x) =
                            if rtl { (dest.x + second_w, dest.x) } else { (dest.x, dest.x + main_w) };
                        let second_g = Geometry::new(s.stored, s.orientation, &[]);
                        let main_dest = ScreenRect { x: main_x, width: main_w, ..dest };
                        // pixel-level edits made before the second page came up are still there
                        pages.push(match cached_edit {
                            Some(cache) => Page {
                                picture: &cache.picture,
                                uv: id_uv,
                                // tone sliders moved after the last pixel-level edit
                                adjusts: &cache.trailing,
                                dest: main_dest,
                            },
                            None => Page {
                                picture: &d.picture,
                                uv: main_g.display_to_stored_uv(),
                                adjusts: &main_g.adjusts,
                                dest: main_dest,
                            },
                        });
                        pages.push(Page {
                            picture: &s.picture,
                            uv: second_g.display_to_stored_uv(),
                            adjusts: &[],
                            dest: ScreenRect { x: second_x, width: second_w, ..dest },
                        });
                    }
                }
                selection_screen = self.selection.filter(|_| !comparing).map(|r| selection_on_screen(&d.view, r));
                if editing && !comparing && self.panel.tool == CanvasTool::Brush && self.mouse_tracked {
                    // the stroke's own radius (a size on screen, within what a stroke can have)
                    let radius = crate::panel::BrushTool::radius(self.panel.brush_radius, self.brush_scale());
                    brush_screen_radius = Some(f64::from(radius) * d.view.zoom());
                }
                // While the straighten slider's rotation is the newest edit and its tab is up,
                // the image carries lines to level it against.
                let straightening = self.panel.open
                    && self.panel.tab == 0
                    && self.panel.tool == CanvasTool::Pan
                    && matches!(self.edits.newest(), Some(Op::RotateFree { .. }));
                if editing && !comparing && straightening && d.second.is_none() {
                    level_grid = Some(dest);
                }
                raster::render(frame, &pages, selection_screen, &self.style);
            }
        }
        if let Some(rect) = level_grid {
            raster::draw_level_grid(frame, rect, self.dpi());
        }
        if let (Some(sel_px), Some(sel_screen)) = (self.selection, selection_screen) {
            let dpi = self.dpi();
            let text = format!("{} × {}", sel_px.width, sel_px.height);
            let label = self.crop_label.rasterise_smooth(&text, dpi);
            raster::draw_crop_overlay(frame, sel_screen, dpi, label);
        }
        if let Some(radius_px) = brush_screen_radius {
            raster::draw_brush_cursor(frame, self.cursor, radius_px);
        }
        if let Some(text) = self.frame_counter_text() {
            let dpi = self.dpi();
            if self.frame_label.as_ref().is_none_or(|(t, d, _)| *t != text || *d != dpi) {
                self.frame_label = self.frame_label_pieces.label(&text, dpi).map(|l| (text, dpi, l));
            }
            if let Some((_, _, label)) = &self.frame_label {
                let px = |v: i32| super::super::controls::scale(v, dpi) as u32;
                raster::draw_label(frame, label, px(12), (px(8), px(3)));
            }
        }
        if self.hud_active() {
            let dpi = self.dpi();
            let text = self.hud_status_text();
            let can_navigate = self.hud_can_navigate();
            let is_fitted = self.display.as_ref().is_some_and(|d| d.view.is_fitted());
            let (cursor, hovered, pressed) = (self.cursor, self.hud_hover, self.hud_pressed);
            // whole and supersampled: the text changes with the image or zoom, not per frame,
            // so its kerning is kept and its strokes come out smooth
            let hud_label = match text {
                Some(text) => self.hud_label.rasterise_smooth(&text, dpi),
                None => None,
            };
            let mut input = HudInput {
                viewport: (frame.width(), frame.height()),
                dpi,
                label: hud_label,
                hdr_active: frame.hdr().is_some(),
                can_navigate,
                is_fitted,
                hovered,
                pressed,
                dark: theme::is_dark(),
            };
            let lay = hud::layout(&input);
            let hot = lay.hit_test(cursor.0, cursor.1);
            input.hovered = hot;
            hud::draw(frame, &lay, &input);
            self.hud_hover = hot;
            self.hud_layout = lay;
        } else {
            self.hud_layout = HudLayout::default();
        }
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            self.trace.mark(&format!("first frame drawn in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0));
        }
        if let (Some(cur), Some(d)) = (&mut self.current, &self.display)
            && d.path == cur.path
            && d.kind == Shown::Full
            && !cur.shown_logged
        {
            cur.shown_logged = true;
            self.pipeline.shown(&cur.path);
            let stats = self.pipeline.stats();
            self.trace.mark(&format!(
                "shown {} {:.1} ms after request ({}; drawn in {:.1} ms) | cache {} images, {:.0} MiB of {:.0} MiB{}",
                file_name(&cur.path),
                cur.requested_at.elapsed().as_secs_f64() * 1000.0,
                if cur.load_time.is_some() { "decoded" } else { "cache hit" },
                t.elapsed().as_secs_f64() * 1000.0,
                stats.cached,
                stats.used_bytes as f64 / 1048576.0,
                self.pipeline.budget_bytes() as f64 / 1048576.0,
                if self.quick_browsing { " | quick browsing" } else { "" }
            ));
        }
    }

    /// The full image is on screen even if nothing needed redrawing: let prefetching start. The
    /// `shown` trace line stays with `shown_logged` in the draw path, so a later redraw still
    /// logs it once.
    fn notify_shown(&self) {
        if let (Some(cur), Some(d)) = (&self.current, &self.display)
            && d.path == cur.path
            && d.kind == Shown::Full
        {
            self.pipeline.shown(&cur.path);
        }
    }

    pub(super) fn chord(&self, vk: VIRTUAL_KEY, lp: LPARAM) -> Option<Chord> {
        let shift = key_down(VK_SHIFT);
        let scan = ((lp.0 >> 16) & 0xff) as u32;
        let extended = lp.0 & (1 << 24) != 0;
        let vk = keys::real_key(vk, scan, extended);
        let name = keys::key_name(vk, scan, shift)?;
        Some(Chord::new(name, key_down(VK_CONTROL), key_down(VK_MENU), shift))
    }

    pub(super) fn on_key_down(&mut self, wp: WPARAM, lp: LPARAM) -> bool {
        let Some(chord) = self.chord(VIRTUAL_KEY(wp.0 as u16), lp) else { return false };
        let Some(cmd) = self.keymap.lookup(&chord) else { return false };
        // bit 30: the key was already down (auto-repeat)
        let repeat = lp.0 & (1 << 30) != 0;
        // a held key runs a one-shot command (Delete, Esc, a toggle) once, but the key is
        // still bound: swallowed, not passed on to Windows
        if !repeat || cmd.repeats() {
            self.run_command(cmd, repeat);
        }
        true
    }

    pub(super) fn on_key_up(&mut self, wp: WPARAM, lp: LPARAM) {
        let cmd = self.chord(VIRTUAL_KEY(wp.0 as u16), lp).and_then(|c| self.keymap.lookup(&c));
        if cmd.is_some_and(Command::is_navigation) || self.quick_browsing && cmd.is_none() {
            self.end_quick_browsing();
        }
    }

    pub(super) fn menu_state(&self) -> menu::MenuState {
        menu::MenuState {
            fullscreen: self.fullscreen.is_some(),
            spread: self.spread,
            panel_open: self.panel.open,
            settings_open: self.settings_open,
            batch_open: self.batch_open,
            meta_open: self.meta_open,
            menu_bar: self.menu_bar_shown,
            hud: self.hud_visible,
            has_image: self.display.is_some(),
            can_undo: self.edits.can_undo(),
            can_redo: self.edits.can_redo(),
            edited: !self.edits.is_empty(),
            has_selection: self.selection.is_some(),
            can_navigate: self.index.is_some()
                && self
                    .folder
                    .as_ref()
                    .is_some_and(|f| f.len() > 1 || self.settings.at_end == AtEnd::NextFolder && !f.is_empty()),
            has_path: self.current.is_some(),
            on_disk: self.current.as_ref().is_some_and(|c| iv_pipeline::archive::split(&c.path).is_none()),
            loaded: self.current.as_ref().is_some_and(|c| c.full.is_some()),
            animated: self.display.as_ref().is_some_and(|d| d.playback.is_some()),
        }
    }

    /// Ctrl and Shift from a mouse message's key flags, Alt from the keyboard state.
    pub(super) fn mouse_chord(&self, key: &str, wp: WPARAM) -> Chord {
        let flags = wp.0 as u32;
        Chord::new(key, flags & MK_CONTROL.0 != 0, key_down(VK_MENU), flags & MK_SHIFT.0 != 0)
    }

    pub(super) fn on_wheel(&mut self, hwnd: HWND, wp: WPARAM, lp: LPARAM) {
        let delta = i32::from((wp.0 >> 16) as u16 as i16);
        let up = delta > 0;
        let chord = self.mouse_chord(if up { "WheelUp" } else { "WheelDown" }, wp);
        // a picture fitted to the width and taller than the window scrolls under the wheel
        let scroll = self
            .display
            .as_ref()
            .map(|d| &d.view)
            .filter(|v| v.mode() == ZoomMode::Fit(Fit::Width) && v.scrolls_y())
            .map(|v| v.can_scroll(!up));
        let navigates = self.settings.wheel_navigates;
        match wheel_use(&self.keymap, up, chord.ctrl, chord.alt, chord.shift, navigates, scroll) {
            WheelUse::Scroll => {
                let dy = -f64::from(delta) / f64::from(crate::wheel::NOTCH) * f64::from(self.viewport.1) * SCROLL_STEP;
                self.with_view(|v| {
                    v.scroll_by(dy);
                });
            }
            WheelUse::Command(cmd) => {
                // one command per whole notch, so a precision wheel does not race through files
                if self.wheel.push(delta, Instant::now()) != 0 {
                    self.run_command(cmd, false);
                }
            }
            WheelUse::Zoom => {
                let (sx, sy) = super::super::point_from_lparam(lp);
                let mut pt = POINT { x: sx, y: sy };
                unsafe {
                    let _ = ScreenToClient(hwnd, &mut pt);
                }
                let anchor = (pt.x as f64, pt.y as f64);
                self.with_view(|v| {
                    v.zoom_by_at(ZOOM_STEP.powf(f64::from(delta) / f64::from(crate::wheel::NOTCH)), anchor)
                });
            }
        }
    }

    /// One window message; `None` lets Windows handle it.
    pub fn on_message(&mut self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let point = || {
            let (x, y) = super::super::point_from_lparam(lp);
            (x as f64, y as f64)
        };
        match msg {
            // WM_SIZE is handled by the window procedure (see `super::super::set_pending_size`)
            WM_KEYDOWN => {
                self.on_key_down(wp, lp);
                Some(LRESULT(0))
            }
            WM_SYSKEYDOWN => {
                // Alt chords that are bound (Alt+Enter); others (Alt+F4, Alt alone) go to Windows
                self.swallow_syschar = self.on_key_down(wp, lp);
                self.swallow_syschar.then_some(LRESULT(0))
            }
            WM_SYSCHAR if self.swallow_syschar => {
                self.swallow_syschar = false;
                Some(LRESULT(0))
            }
            WM_KEYUP | WM_SYSKEYUP => {
                self.on_key_up(wp, lp);
                None
            }
            WM_LBUTTONDOWN => {
                let p = point();
                if self.hud_active() && self.hud_layout.hits_any(p.0, p.1) {
                    self.hud_pressed = self.hud_layout.hit_test(p.0, p.1);
                    unsafe {
                        SetCapture(hwnd);
                    }
                    self.invalidate();
                    return Some(LRESULT(0));
                }
                // the middle button is moving the view: the left one waits for it
                if self.pan_button {
                    return Some(LRESULT(0));
                }
                // a selection is made on the edited image, which is not the one on screen while
                // the original is being looked at
                let shift = wp.0 as u32 & MK_SHIFT.0 != 0 && !self.panel.compare_original;
                // 1. Magic wand: single click erases clicked colour region
                if self.panel.tool == CanvasTool::MagicWand && !shift {
                    if let Some(d) = self.display.as_ref().filter(|_| self.current_shown()) {
                        let img_pt = d.view.screen_to_image(p);
                        self.magic_wand_at(img_pt);
                    }
                    return Some(LRESULT(0));
                }
                unsafe {
                    SetCapture(hwnd);
                }
                // 2. Brush tool: live stroke painting
                if self.panel.tool == CanvasTool::Brush && !shift {
                    if let Some(d) = self.display.as_ref().filter(|_| self.current_shown()) {
                        let img_pt = d.view.screen_to_image(p);
                        self.begin_brush(img_pt);
                    }
                    return Some(LRESULT(0));
                }
                // 3. Existing crop selection handles / move (in Crop mode OR after Shift+drag)
                let hit_px = f64::from(super::super::controls::scale(10, self.dpi()));
                if !shift
                    && let (Some(sel), Some(d)) =
                        (self.selection, self.display.as_ref().filter(|_| self.current_shown()))
                    && let Some(handle) = hit_test_crop(&d.view, sel, p, hit_px)
                {
                    self.crop_drag = Some((handle, sel, d.view.screen_to_image(p)));
                    self.crop_hover = Some(handle);
                    self.hud_hover = None;
                    self.invalidate();
                    return Some(LRESULT(0));
                }
                // 4. Start a new crop drag (Shift+drag anytime, or plain drag in Crop mode)
                if shift || self.panel.tool == CanvasTool::Crop {
                    self.select_from =
                        self.display.as_ref().filter(|_| self.current_shown()).map(|d| d.view.screen_to_image(p));
                    self.selection = None;
                    self.crop_drag = None;
                    self.hud_hover = None;
                    self.sync_panel();
                    self.invalidate();
                } else {
                    self.drag_from = Some(p);
                    // `hud_active` hides the HUD while dragging; it comes back on release
                    if self.hud_visible {
                        self.hud_hover = None;
                        self.invalidate();
                    }
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDBLCLK => {
                let p = point();
                if self.hud_active() && self.hud_layout.hits_any(p.0, p.1) {
                    if let Some(action @ (HudAction::Prev | HudAction::Next)) = self.hud_layout.hit_test(p.0, p.1) {
                        self.on_hud_action(action);
                    }
                    return Some(LRESULT(0));
                }
                if self.panel.tool == CanvasTool::Crop && self.selection.is_some() {
                    self.crop_to_selection();
                    return Some(LRESULT(0));
                }
                if self.panel.tool != CanvasTool::Pan {
                    return Some(LRESULT(0));
                }
                self.with_view(|v| if v.is_fitted() { v.actual_size_at(p) } else { v.fit() });
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                let p = point();
                self.cursor = p;
                if self.brush_live.is_some() {
                    if let Some(d) = self.display.as_ref().filter(|_| self.current_shown()) {
                        let img_pt = d.view.screen_to_image(p);
                        self.move_brush(img_pt);
                    }
                    return Some(LRESULT(0));
                }
                if let (Some((handle, start_rect, start_img)), Some(d)) =
                    (self.crop_drag, self.display.as_ref().filter(|_| self.current_shown()))
                {
                    let cur_img = d.view.screen_to_image(p);
                    let (w, h) = d.view.image_size();
                    let size = (w.round().max(1.0) as u32, h.round().max(1.0) as u32);
                    let ratio = self.panel.aspect.ratio(size);
                    let next = drag_crop(start_rect, handle, start_img, cur_img, size, ratio);
                    if Some(next) != self.selection {
                        self.selection = Some(next);
                        self.invalidate();
                    }
                    return Some(LRESULT(0));
                }
                if let (Some(from), Some(d)) =
                    (self.select_from, self.display.as_ref().filter(|_| self.current_shown()))
                {
                    let to = d.view.screen_to_image(p);
                    let (w, h) = d.view.image_size();
                    let size = (w.round().max(1.0) as u32, h.round().max(1.0) as u32);
                    let ratio = if self.panel.tool == CanvasTool::Crop { self.panel.aspect.ratio(size) } else { None };
                    let selection = selection_rect_with_aspect(from, to, (w, h), ratio);
                    if selection != self.selection {
                        self.selection = selection;
                        self.invalidate();
                    }
                }
                if let Some(from) = self.drag_from {
                    self.drag_from = Some(p);
                    self.with_view(|v| v.pan_by(p.0 - from.0, p.1 - from.1));
                }
                // Track crop handle hover for dynamic resize cursors
                let hit_px = f64::from(super::super::controls::scale(10, self.dpi()));
                self.crop_hover = self
                    .selection
                    .zip(self.display.as_ref().filter(|_| self.current_shown()))
                    .and_then(|(sel, d)| hit_test_crop(&d.view, sel, p, hit_px));
                // Live circular brush cursor follows pointer
                if self.panel.tool == CanvasTool::Brush {
                    self.invalidate();
                }
                if self.hud_active() || self.panel.tool == CanvasTool::Brush {
                    if !self.mouse_tracked {
                        // Only arm TME_LEAVE when the physical pointer is actually inside the
                        // client rect; otherwise Windows posts WM_MOUSELEAVE immediately (e.g.
                        // for touch or synthesized WM_MOUSEMOVE) and clears the hover before paint.
                        let mut cur = POINT::default();
                        let mut rc = RECT::default();
                        let inside = unsafe {
                            GetCursorPos(&mut cur).is_ok()
                                && ScreenToClient(hwnd, &mut cur).as_bool()
                                && GetClientRect(hwnd, &mut rc).is_ok()
                        } && cur.x >= rc.left
                            && cur.x < rc.right
                            && cur.y >= rc.top
                            && cur.y < rc.bottom;
                        if inside {
                            let mut tme = TRACKMOUSEEVENT {
                                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                                dwFlags: TME_LEAVE,
                                hwndTrack: hwnd,
                                dwHoverTime: 0,
                            };
                            if unsafe { TrackMouseEvent(&mut tme) }.is_ok() {
                                self.mouse_tracked = true;
                            }
                        }
                    }
                    if self.hud_active() {
                        let hover = self.hud_layout.hit_test(p.0, p.1);
                        if hover != self.hud_hover {
                            self.hud_hover = hover;
                            self.invalidate();
                        }
                    }
                }
                Some(LRESULT(0))
            }
            WM_SETCURSOR if (lp.0 & 0xffff) as u32 == HTCLIENT => {
                let cursor_id = if let Some(handle) = self.crop_drag.map(|(h, _, _)| h).or(self.crop_hover) {
                    Some(match handle {
                        CropHandle::NW | CropHandle::SE => IDC_SIZENWSE,
                        CropHandle::NE | CropHandle::SW => IDC_SIZENESW,
                        CropHandle::N | CropHandle::S => IDC_SIZENS,
                        CropHandle::E | CropHandle::W => IDC_SIZEWE,
                        CropHandle::Move => IDC_SIZEALL,
                    })
                } else if matches!(self.panel.tool, CanvasTool::Crop | CanvasTool::MagicWand | CanvasTool::Brush) {
                    Some(IDC_CROSS)
                } else {
                    None
                };
                if let Some(id) = cursor_id {
                    unsafe {
                        if let Ok(cur) = LoadCursorW(None, id) {
                            SetCursor(Some(cur));
                        }
                    }
                    Some(LRESULT(1))
                } else {
                    None
                }
            }
            WM_MOUSELEAVE => {
                self.mouse_tracked = false;
                if self.panel.tool == CanvasTool::Brush {
                    self.invalidate();
                }
                // the HUD stays up (Tab hides it); only the hover highlight goes
                if self.hud_pressed.is_none() {
                    self.clear_hud_hover();
                }
                Some(LRESULT(0))
            }
            // The middle button moves the view whatever the left button is for (a crop box, the
            // wand, a brush), so a zoomed-in image can be worked on from end to end.
            WM_MBUTTONDOWN => {
                let idle = self.brush_live.is_none()
                    && self.crop_drag.is_none()
                    && self.select_from.is_none()
                    && self.drag_from.is_none()
                    && self.hud_pressed.is_none();
                if idle && self.display.is_some() {
                    unsafe {
                        SetCapture(hwnd);
                    }
                    self.pan_button = true;
                    self.drag_from = Some(point());
                    if self.hud_visible {
                        self.hud_hover = None;
                        self.invalidate();
                    }
                }
                Some(LRESULT(0))
            }
            WM_MBUTTONUP => {
                if self.pan_button {
                    // WM_CAPTURECHANGED ends the drag
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                if self.pan_button {
                    return Some(LRESULT(0));
                }
                let p = point();
                if let Some(pressed) = self.hud_pressed.take() {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    self.invalidate();
                    if self.hud_layout.hit_test(p.0, p.1) == Some(pressed) {
                        self.on_hud_action(pressed);
                    }
                    return Some(LRESULT(0));
                }
                if self.brush_live.is_some() {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    self.finish_brush();
                    return Some(LRESULT(0));
                }
                let had_crop = self.crop_drag.take().is_some();
                let hud_back = self.hud_visible && (self.drag_from.is_some() || self.select_from.is_some() || had_crop);
                self.drag_from = None;
                let ended_select = self.select_from.take().is_some();
                unsafe {
                    let _ = ReleaseCapture();
                }
                if ended_select || had_crop {
                    self.sync_panel();
                }
                if hud_back {
                    // the HUD hidden while dragging or selecting comes back
                    self.invalidate();
                }
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                if self.brush_live.is_some() {
                    self.finish_brush();
                }
                if self.hud_visible
                    && (self.drag_from.is_some() || self.select_from.is_some() || self.crop_drag.is_some())
                {
                    self.invalidate();
                }
                self.drag_from = None;
                self.pan_button = false;
                self.select_from = None;
                self.crop_drag = None;
                if self.hud_pressed.take().is_some() {
                    self.invalidate();
                }
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                self.on_wheel(hwnd, wp, lp);
                Some(LRESULT(0))
            }
            // the side buttons (back / forward): bound in the keymap as Mouse4 / Mouse5
            WM_XBUTTONDOWN | WM_XBUTTONDBLCLK => {
                let key = match (wp.0 >> 16) & 0xffff {
                    1 => "Mouse4", // XBUTTON1
                    _ => "Mouse5",
                };
                let cmd = self.keymap.lookup(&self.mouse_chord(key, wp))?;
                self.run_command(cmd, false);
                // Windows asks for TRUE from a handled X button message
                Some(LRESULT(1))
            }
            WM_XBUTTONUP => {
                // a bound button's release must not also become a "browser back" app command
                let key = if (wp.0 >> 16) & 0xffff == 1 { "Mouse4" } else { "Mouse5" };
                self.keymap.lookup(&self.mouse_chord(key, wp)).map(|_| LRESULT(1))
            }
            WM_KILLFOCUS => {
                // the key-up of a held navigation key goes to the window that took the focus
                self.end_quick_browsing();
                None
            }
            WM_CONTEXTMENU => {
                let (mut x, mut y) = super::super::point_from_lparam(lp);
                if (x, y) == (-1, -1) {
                    // from the keyboard: at the window's centre
                    let mut pt = POINT { x: self.viewport.0 as i32 / 2, y: self.viewport.1 as i32 / 2 };
                    unsafe {
                        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pt);
                    }
                    (x, y) = (pt.x, pt.y);
                }
                if let Some(cmd) = menu::show(hwnd, (x, y), &self.keymap, self.t(), &self.menu_state()) {
                    self.run_command(cmd, false);
                }
                Some(LRESULT(0))
            }
            // an item of the menu bar (a control's notification would carry its window in
            // `lp`, an accelerator a 1 in the high word)
            WM_COMMAND if (wp.0 >> 16) & 0xffff == 0 && lp.0 == 0 => {
                let cmd = menu::command_of(wp.0 & 0xffff)?;
                self.run_command(cmd, false);
                Some(LRESULT(0))
            }
            // one of the menu bar's menus is opening (not the window menu): check and grey its
            // items for what is on screen now
            WM_INITMENUPOPUP if (lp.0 >> 16) & 0xffff == 0 => {
                menu::update(HMENU(wp.0 as *mut _), &self.menu_state());
                Some(LRESULT(0))
            }
            WM_DROPFILES => {
                let drop = HDROP(wp.0 as *mut _);
                let mut buf = vec![0u16; 32768];
                let n = unsafe { DragQueryFileW(drop, 0, Some(&mut buf)) } as usize;
                unsafe { DragFinish(drop) };
                if n > 0 {
                    self.open(PathBuf::from(String::from_utf16_lossy(&buf[..n])));
                }
                Some(LRESULT(0))
            }
            // Windows' app mode changed; Windows also has its own work to do with the message
            WM_SETTINGCHANGE => {
                if theme::is_colour_set_change(lp) {
                    self.system_theme_changed();
                }
                None
            }
            WM_TIMER if wp.0 == ANIMATION_TIMER => {
                self.tick_animation();
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == NOTICE_TIMER => {
                self.clear_notice();
                Some(LRESULT(0))
            }
            // WM_CLOSE, WM_QUERYENDSESSION and WM_ENDSESSION are handled by the window procedure
            // (see `session`): they must be answered while a modal dialog has the app too
            super::super::WM_APP_WAKE => Some(LRESULT(0)), // the caller drains the queues
            _ => None,
        }
    }
}

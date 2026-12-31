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

/// What the states kept for continuing a replay may hold beside the preview itself: beyond it
/// the earliest are let go, and an undo that reaches behind them replays from further back.
const CHECKPOINT_BUDGET: usize = 384 << 20;

/// Keeps the newest two of `checkpoints` (ordered by edits applied), fewer when their pixels,
/// counted once where states share them and not at all where `shown` already holds them, would
/// pass [`CHECKPOINT_BUDGET`].
fn prune_checkpoints(checkpoints: &mut Vec<(usize, Stage)>, shown: &ImageBuf) {
    let excess = checkpoints.len().saturating_sub(2);
    checkpoints.drain(..excess);
    let held = |kept: &[(usize, Stage)]| {
        let mut seen = vec![shown.data().as_ptr()];
        let images = kept.iter().flat_map(|(_, stage)| std::iter::once(&stage.image).chain(&stage.restore_base));
        images
            .filter(|image| {
                let new = !seen.contains(&image.data().as_ptr());
                seen.push(image.data().as_ptr());
                new
            })
            .map(ImageBuf::memory_size)
            .sum::<usize>()
    };
    while !checkpoints.is_empty() && held(checkpoints) > CHECKPOINT_BUDGET {
        checkpoints.remove(0);
    }
}

impl EditedCache {
    /// The preview as a state a replay can continue from.
    fn stage(&self) -> Stage {
        Stage { image: self.image.clone(), restore_base: self.restore_base.clone() }
    }
}

impl LiveBrush {
    /// Takes the stroke on to `pt` (in image pixels) and paints what that adds.
    fn paint_to(&mut self, pt: (f32, f32)) {
        self.points.push(pt);
        let (painter, base) = (&mut self.painter, self.base.data());
        let restore = self.restore_base.as_ref().map(|r| r.data());
        self.picture.repaint(|canvas| {
            painter.extend(canvas, base, pt, restore);
        });
    }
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

    /// The decoded pixels the edits apply to: the animation frame on screen, else the image.
    fn edit_base(&self) -> Option<(&ImageBuf, Orientation)> {
        let cur = self.current.as_ref()?;
        let full = cur.full.as_ref()?;
        let frame = self
            .display
            .as_ref()
            .filter(|d| d.path == cur.path)
            .and_then(|d| d.playback.as_ref())
            .and_then(|p| Some(&full.animation.as_ref()?.frames.get(p.frame)?.image));
        Some((frame.unwrap_or(&full.image), full.info.orientation))
    }

    /// Where a replay that gives `target` can begin: the furthest state the preview holds that
    /// `target` continues from ([`iv_ops::apply::resumable`]), else the decoded image. Returns
    /// how many of the edits that state already has, the state, and the orientation it is
    /// still to be shown with. `None` while the image has not been read in full.
    pub(super) fn replay_start(&self, target: &[Op]) -> Option<(usize, Stage, Orientation)> {
        let (base, orientation) = self.edit_base()?;
        let held = self.current.as_ref().zip(self.edited_cache.as_ref()).filter(|(cur, c)| c.path == cur.path);
        let furthest = held.and_then(|(_, cache)| {
            let states = cache.checkpoints.iter().cloned().chain([(cache.ops.len(), cache.stage())]);
            states
                .filter(|(done, _)| {
                    *done <= target.len()
                        && cache.ops[..*done] == target[..*done]
                        && iv_ops::apply::resumable(target, *done)
                })
                .max_by_key(|(done, _)| *done)
        });
        Some(match furthest {
            Some((done, stage)) => (done, stage, Orientation::Normal),
            None => (0, Stage { image: base.clone(), restore_base: None }, orientation),
        })
    }

    /// The current image with `ops` applied, and the image from before anything was erased
    /// (for the restore brush): the preview's when that is these edits, else computed here,
    /// from as far on as the preview's states allow. `None` while the image has not been read
    /// in full; an error when an edit fails.
    pub(super) fn replay_edits(&self, ops: &[Op]) -> Option<iv_core::Result<Stage>> {
        let (done, from, orientation) = self.replay_start(ops)?;
        Some(iv_ops::apply::replay(&from, orientation, &ops[done..]).map(|replayed| replayed.end))
    }

    /// [`Self::replay_edits`], with a failed edit counted as nothing to show.
    fn edited_pixels(&self, ops: &[Op]) -> Option<Stage> {
        self.replay_edits(ops)?.ok()
    }

    /// The preview shows the edits in effect (or there is nothing for it to show: no
    /// pixel-level edit among them).
    fn preview_current(&self) -> bool {
        let (prefix, _) = split_pixel_prefix(self.edits.active());
        prefix.is_empty()
            || matches!((&self.current, &self.edited_cache),
                (Some(cur), Some(cache)) if cache.path == cur.path && cache.ops.as_slice() == prefix)
    }

    /// Pixel-level edits are still being worked out on their thread: the image on screen is
    /// the one from before them.
    pub(super) fn edits_pending(&self) -> bool {
        self.edit_job.is_some() && !self.preview_current()
    }

    /// An edit placed on the image as seen (a crop box, a click, a brush stroke, a size) must
    /// wait for the edits before it to show: says so and returns `true` while they are not.
    fn busy_editing(&mut self) -> bool {
        let pending = self.edits_pending();
        if pending {
            self.set_notice(self.t().edit_busy.into());
        }
        pending
    }

    /// Brings the preview (`edited_cache`) up to date with the edits in effect. It holds the
    /// pixels up to the last edit that is not a tone adjustment; the adjustments after it are
    /// drawn through the tone table.
    ///
    /// Pixel-level edits are replayed on a thread of their own, one replay at a time, from the
    /// furthest state the preview still holds: the window stays live and the image from before
    /// stays up until [`Self::handle_edited`] brings the result. Edits that only move or tone
    /// the pixels are done here.
    pub(super) fn refresh_edited_cache(&mut self) {
        let Some(path) = self.current.as_ref().map(|c| c.path.clone()) else {
            self.edited_cache = None;
            return;
        };
        if self.edited_cache.as_ref().is_some_and(|c| c.path != path) {
            self.edited_cache = None;
        }
        let (prefix, trailing) = split_pixel_prefix(self.edits.active());
        if prefix.is_empty() {
            self.edited_cache = None;
            self.edit_failed = None;
            return;
        }
        let trailing: Vec<iv_ops::Adjust> = trailing
            .iter()
            .filter_map(|op| match op {
                Op::Adjust(a) if !a.is_identity() => Some(*a),
                _ => None,
            })
            .collect();
        if let Some(cache) = self.edited_cache.as_mut().filter(|c| c.ops.as_slice() == prefix) {
            cache.trailing = trailing;
            return;
        }
        // one replay at a time: the edits are looked at again when the running one reports
        if self.edit_job.is_some() || self.edit_failed.as_deref() == Some(prefix) {
            return;
        }
        let Some((done, from, orientation)) = self.replay_start(prefix) else {
            // not read in full yet: the decode's arrival comes back here
            self.edited_cache = None;
            return;
        };
        let (ops, rest) = (prefix.to_vec(), prefix[done..].to_vec());
        if !iv_ops::has_pixel_ops(&rest) {
            let result = iv_ops::apply::replay(&from, orientation, &rest).map_err(|e| e.to_string());
            self.finish_replay(EditJob { id: 0, path, ops }, (done, from, orientation), result);
            return;
        }
        self.edit_jobs_started += 1;
        let id = self.edit_jobs_started;
        let tx = self.tx.clone();
        self.trace.mark(&format!("replaying {} of {} edits on their thread", rest.len(), ops.len()));
        std::thread::Builder::new()
            .name("edit".into())
            .spawn(move || {
                let t = Instant::now();
                // a filter crashing must still report back, or the edits would wait for it forever
                let result = iv_core::panic::catch("edit", || iv_ops::apply::replay(&from, orientation, &rest))
                    .map_err(|e| e.to_string());
                send(&tx, AppEvent::Edited { id, start: (done, from, orientation), result, elapsed: t.elapsed() });
            })
            .expect("spawn edit thread");
        self.edit_job = Some(EditJob { id, path, ops });
    }

    /// The replay `job` asked for has ended: its image becomes the preview when it is what the
    /// edits in effect ask for, or one step of a slider being dragged (the last edit replaced
    /// by another of its kind: better on screen than the image from before the drag).
    fn finish_replay(&mut self, job: EditJob, start: (usize, Stage, Orientation), result: Result<Replayed, String>) {
        let replayed = match result {
            Ok(replayed) => replayed,
            Err(e) => {
                self.trace.mark(&format!("pixel edit preview failed: {e}"));
                diag::log(&format!("edit failed: {e}"));
                self.set_notice(fill(self.t().edit_failed, &[("error", &e)]));
                // not tried again until the edits change
                self.edit_failed = Some(job.ops);
                return;
            }
        };
        let (prefix, trailing) = split_pixel_prefix(self.edits.active());
        let wanted = job.ops.as_slice() == prefix;
        let dragged = !wanted
            && job.ops.len() == prefix.len()
            && job.ops.split_last().zip(prefix.split_last()).is_some_and(|((a, before), (b, now))| {
                before == now && std::mem::discriminant(a) == std::mem::discriminant(b)
            });
        if !wanted && !dragged {
            return;
        }
        let trailing = if wanted {
            trailing.iter().filter_map(|op| if let Op::Adjust(a) = op { Some(*a) } else { None }).collect()
        } else {
            Vec::new()
        };
        let (done, from, orientation) = start;
        // the states a later replay can continue from: where this one began (once its
        // orientation was baked in) and around its last pixel-level edit, the newest two
        let mut checkpoints: Vec<(usize, Stage)> = Vec::new();
        if orientation == Orientation::Normal {
            checkpoints.push((done, from));
        }
        for (n, stage) in replayed.checkpoints {
            checkpoints.retain(|(kept, _)| *kept != done + n);
            checkpoints.push((done + n, stage));
        }
        checkpoints.retain(|(n, _)| *n < job.ops.len());
        checkpoints.sort_by_key(|(n, _)| *n);
        let Stage { image, restore_base } = replayed.end;
        prune_checkpoints(&mut checkpoints, &image);
        let picture = raster::on_ui_pool(|| Picture::new(&image, !image.is_opaque()));
        self.edited_cache =
            Some(EditedCache { path: job.path, ops: job.ops, image, picture, restore_base, trailing, checkpoints });
    }

    /// A replay started by [`Self::refresh_edited_cache`] reports back.
    pub(super) fn handle_edited(
        &mut self,
        id: u64,
        start: (usize, Stage, Orientation),
        result: Result<Replayed, String>,
        elapsed: Duration,
    ) {
        // a replay for an image that has been left
        let Some(job) = self.edit_job.take_if(|job| job.id == id) else { return };
        self.trace.mark(&format!(
            "{} of {} edits replayed in {:.1} ms",
            job.ops.len() - start.0,
            job.ops.len(),
            elapsed.as_secs_f64() * 1000.0
        ));
        let size = self.edited_size();
        if !self.preview_current() {
            self.finish_replay(job, start, result);
        }
        // the edits may have moved on meanwhile: the next replay starts from this one's states
        self.refresh_edited_cache();
        if self.edited_size() != size {
            // a crop box drawn on the image from before is in that image's pixels
            self.selection = None;
            self.crop_drag = None;
            self.crop_hover = None;
            if self.panel.tool == CanvasTool::Crop {
                self.panel.tool = CanvasTool::Pan;
            }
        }
        self.apply_edits_to_view();
        self.sync_panel();
        self.update_title();
        self.invalidate();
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
        // The sliders show the adjustment they would change: the newest edit, when it is one.
        // Under any other edit an adjustment is finished (it is in the pixels that edit worked
        // on) and the sliders start a new one from neutral; showing the finished one would
        // apply it a second time at the next touch of a slider.
        let newest = self.edits.newest();
        self.panel.adjust = match newest {
            Some(Op::Adjust(a)) => *a,
            _ => Default::default(),
        };
        // The straighten, sharpen and blur sliders likewise show the edit they would change.
        (self.panel.straighten_deg, self.panel.sharpen_amount, self.panel.blur_radius) = match newest {
            Some(Op::RotateFree { degrees, auto_crop }) => {
                self.panel.straighten_auto_crop = *auto_crop;
                (*degrees, 0.0, 0.0)
            }
            Some(Op::Sharpen { amount }) => (0.0, *amount, 0.0),
            Some(Op::Blur { radius }) => (0.0, 0.0, *radius),
            _ => (0.0, 0.0, 0.0),
        };
        self.selection = None;
        self.crop_drag = None;
        self.crop_hover = None;
        self.brush_live = None;
        // an edit is made to be seen: back from the original to the edited image
        self.panel.compare_original = false;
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
        let placed = matches!(op, Op::Crop(_) | Op::Resize { .. } | Op::MagicWandErase { .. } | Op::Brush(_));
        if placed && self.busy_editing() {
            return;
        }
        if self.current.as_ref().is_some_and(|c| c.info.is_some()) {
            let desc = format!("edit: {op:?}");
            let depth_lost = self.loses_depth(&op);
            self.edits.push(op);
            self.trace.mark(&desc);
            self.after_edit_change();
            if depth_lost {
                self.set_notice(self.t().edit_depth_notice.into());
            }
        }
    }

    /// A slider that is its own edit (straighten, sharpen, blur) moved. Like the tone sliders
    /// it replaces the edit it has been dragging (`same_kind` tells which that is), so the image
    /// follows the drag and one undo takes the whole drag back. `None` is the slider back at
    /// neutral: the edit it was dragging is taken out again.
    pub(super) fn slide(&mut self, op: Option<Op>, same_kind: fn(&Op) -> bool) {
        // the slider springs back (the panel is synced after every action) to the edit in effect
        if self.busy_saving() {
            return;
        }
        if self.spread.is_some() {
            self.set_notice(self.t().edit_single_page.into());
            return;
        }
        if self.current.as_ref().is_none_or(|c| c.info.is_none()) {
            return;
        }
        let depth_lost = op.as_ref().is_some_and(|op| self.loses_depth(op));
        match op {
            Some(op) if self.edits.newest() == Some(&op) => return,
            Some(op) => {
                self.trace.mark(&format!("edit: {op:?}"));
                self.edits.push_or_replace(op, same_kind);
            }
            None if self.edits.drop_newest(same_kind) => self.trace.mark("edit: slider back at neutral"),
            None => return,
        }
        self.after_edit_change();
        if depth_lost {
            self.set_notice(self.t().edit_depth_notice.into());
        }
    }

    /// Whether the image as edited is drawn as one that may have transparent pixels.
    pub(super) fn shown_transparent(&self) -> bool {
        let Some(cur) = &self.current else { return false };
        match (&self.edited_cache, &self.display) {
            (Some(cache), _) if cache.path == cur.path => cache.picture.has_alpha(),
            (_, Some(d)) if d.path == cur.path => d.picture.has_alpha(),
            _ => false,
        }
    }

    /// Trims the transparent margin, when there is one: an edit that would change nothing is
    /// not made (it would only be something to undo and a reason to ask about saving).
    pub(super) fn trim_alpha(&mut self) {
        const THRESHOLD: u8 = 8;
        if self.busy_saving() || !self.current_shown() || self.busy_editing() {
            return;
        }
        if self.spread.is_some() {
            self.set_notice(self.t().edit_single_page.into());
            return;
        }
        // tone adjustments leave transparency as it is: the pixels below them tell
        let ops = self.edits.active();
        let below = ops.iter().rposition(|o| !matches!(o, Op::Adjust(_))).map_or(0, |i| i + 1);
        let Some(shown) = self.edited_pixels(&ops[..below]) else {
            self.set_notice(self.t().save_not_loaded.into());
            return;
        };
        match iv_ops::filters::trim_alpha_rect(&shown.image, THRESHOLD) {
            Ok(Some(_)) => self.edit(Op::TrimAlpha { threshold: THRESHOLD }),
            _ => self.set_notice(self.t().trim_nothing.into()),
        }
    }

    /// How many image pixels one 96-DPI pixel of the view covers. The brush sliders are sizes
    /// on screen and are scaled by this: the ring under the pointer is the same at any zoom.
    pub(super) fn brush_scale(&self) -> f32 {
        let zoom = self.display.as_ref().map_or(1.0, |d| d.view.zoom());
        (f64::from(self.dpi()) / 96.0 / zoom.max(1e-6)) as f32
    }

    /// `op` is the first pixel-level edit of an image with more than 8 bits per channel: from
    /// here on the edited image has 8, which is said once (Save will not write it over the file).
    fn loses_depth(&self, op: &Op) -> bool {
        let deep = self.current.as_ref().and_then(|c| c.info.as_ref()).is_some_and(|i| i.bits_per_channel > 8);
        deep && op.needs_pixels() && !iv_ops::has_pixel_ops(self.edits.active())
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
        if tool != CanvasTool::Pan {
            // the tools work on the edited image, which is what must be on screen
            self.panel.compare_original = false;
        }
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
        if self.busy_saving() || !self.current_shown() || self.busy_editing() {
            return;
        }
        if self.spread.is_some() {
            self.set_notice(self.t().edit_single_page.into());
            return;
        }
        // measured on the image the new adjustment applies to: everything but the adjustment
        // the sliders hold now, which it replaces
        let ops = self.edits.active();
        let below = if matches!(ops.last(), Some(Op::Adjust(_))) { &ops[..ops.len() - 1] } else { ops };
        let Some(shown) = self.edited_pixels(below) else {
            self.set_notice(self.t().save_not_loaded.into());
            return;
        };
        let a = iv_ops::filters::auto_enhance(&shown.image);
        self.panel.adjust = a;
        self.edits.push_or_replace(Op::Adjust(a), |o| matches!(o, Op::Adjust(_)));
        self.after_edit_change();
    }

    /// Starts an interactive brush stroke at `img_pt`.
    pub(super) fn begin_brush(&mut self, img_pt: (f64, f64)) {
        if self.busy_saving() || !self.current_shown() || self.busy_editing() {
            return;
        }
        if self.spread.is_some() {
            self.set_notice(self.t().edit_single_page.into());
            return;
        }
        let Some(before) = self.edited_pixels(self.edits.active()) else {
            self.set_notice(self.t().save_not_loaded.into());
            return;
        };
        let Ok(base) = raster::on_ui_pool(|| iv_ops::filters::to_rgba8(&before.image)) else { return };
        let scale = self.brush_scale();
        let (kind, hardness) = self.panel.brush_tool.to_op(self.panel.brush_strength, scale);
        // as replaying the stroke does: the eraser's first stroke keeps what it erases from
        let mut restore_base = before.restore_base.clone();
        if kind == iv_ops::BrushKind::Erase && restore_base.is_none() {
            restore_base = Some(base.clone());
        }
        let restore_base = raster::on_ui_pool(|| restore_base.and_then(|r| iv_ops::filters::to_rgba8(&r).ok()));
        let (w, h) = (base.width(), base.height());
        let radius = crate::panel::BrushTool::radius(self.panel.brush_radius, scale);
        let has_alpha = kind == iv_ops::BrushKind::Erase || raster::on_ui_pool(|| !base.is_opaque());
        // the one copy of the image a stroke makes: what it paints on
        let Ok(canvas) = ImageBuf::new(w, h, iv_core::PixelFormat::Rgba8, base.data().to_vec()) else { return };
        let mut live = LiveBrush {
            kind,
            radius,
            hardness,
            points: Vec::new(),
            painter: iv_ops::brush::StrokePainter::new(kind, radius, hardness, (w as usize, h as usize)),
            before,
            base,
            restore_base,
            picture: Picture::new(&canvas, has_alpha),
        };
        // the picture alone holds the canvas now, so painting on it copies nothing
        drop(canvas);
        live.paint_to((img_pt.0 as f32, img_pt.1 as f32));
        self.brush_live = Some(live);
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
        live.paint_to(pt);
        self.invalidate();
    }

    /// Commits the finished live brush drag as a single undoable `Op::Brush`.
    pub(super) fn finish_brush(&mut self) {
        let Some(live) = self.brush_live.take() else { return };
        let stroke =
            iv_ops::BrushStroke { kind: live.kind, radius: live.radius, hardness: live.hardness, points: live.points };
        let op = Op::Brush(Arc::new(stroke));
        let depth_lost = self.loses_depth(&op);
        self.edits.push(op);
        // What was painted is what replaying the stroke gives: it is the preview from here on,
        // and the image from before the stroke is where an undo of it goes back to.
        if let Some(cur) = &self.current {
            let ops = self.edits.active().to_vec();
            let image = live.picture.image().clone();
            let mut checkpoints = vec![(ops.len() - 1, live.before)];
            prune_checkpoints(&mut checkpoints, &image);
            self.edited_cache = Some(EditedCache {
                path: cur.path.clone(),
                ops,
                image,
                picture: live.picture,
                restore_base: live.restore_base,
                trailing: Vec::new(),
                checkpoints,
            });
        } else {
            self.refresh_edited_cache();
        }
        self.sync_panel();
        self.update_title();
        self.invalidate();
        if depth_lost {
            self.set_notice(self.t().edit_depth_notice.into());
        }
    }

    /// Whether the edits left transparent pixels in the image. The materialized preview knows
    /// for sure; without one (still loading) an edit that can erase counts as having erased.
    pub(super) fn edits_leave_transparency(&self) -> bool {
        let ops = self.edits.active();
        if !iv_ops::may_add_transparency(ops) {
            return false;
        }
        let (prefix, _) = split_pixel_prefix(ops);
        match (&self.current, &self.edited_cache) {
            (Some(cur), Some(cache)) if cache.path == cur.path && cache.ops.as_slice() == prefix => {
                raster::on_ui_pool(|| !cache.image.is_opaque())
            }
            _ => true,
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
        // a cutout, or a filter on a 16-bit image, never goes over a file that cannot hold it
        let target = in_place(&self.encoders, &cur.path, info.format, frames(info, cur.full.as_deref()))
            .keeping_depth(info.bits_per_channel)
            .keeping_transparency(&self.encoders, self.edits_leave_transparency())
            .keeping_edited_depth(info.bits_per_channel, self.edits.active());
        self.trace.mark(&format!("save in place: {target:?}"));
        let own = info.format;
        match target {
            InPlace::NotLoaded => self.set_notice(self.t().save_not_loaded.into()),
            // the user picks what becomes of the transparency
            InPlace::LosesTransparency => self.save_cutout(own, then),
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

    /// Save for an image whose edits left transparent pixels in a file whose format (`own`,
    /// JPEG) cannot store them. Asks which format to save in: one that keeps the transparency,
    /// written beside the file under its own extension (the original stays as it is), or `own`
    /// over the file with the transparent areas filled; Save As is one button away.
    fn save_cutout(&mut self, own: iv_core::FormatId, then: Option<AfterSave>) {
        let (Some(cur), Some(hwnd)) = (&self.current, self.hwnd) else { return };
        let (t, source) = (self.t(), cur.path.clone());
        let keeping = transparent_formats(&self.encoders);
        let options: Vec<String> = keeping
            .iter()
            .map(|format| {
                let name = file_name(&beside(&source, *format));
                fill(t.cutout_save_keep, &[("format", format.name()), ("name", &name)])
            })
            .chain([fill(t.cutout_save_flatten, &[("format", own.name())])])
            .collect();
        let title = fill(t.cutout_save_title, &[("format", own.name())]);
        let choice = dialogs::choose_one(hwnd, &title, t.cutout_save_text, &options, t.save, t.save_as);
        self.trace.mark(&format!("save a cutout: {choice:?}"));
        let (dest, format) = match choice {
            Some(dialogs::Choice::Option(picked)) => match keeping.get(picked) {
                Some(format) => {
                    let dest = beside(&source, *format);
                    // never over another file without a word
                    let question = fill(t.overwrite_existing, &[("name", &file_name(&dest))]);
                    if dest != source && dest.exists() && !dialogs::ask_yes_no(hwnd, &question) {
                        return self.save_as_from(then, Some(*format));
                    }
                    (dest, *format)
                }
                None => (source.clone(), own),
            },
            Some(dialogs::Choice::Cancel) => return,
            Some(dialogs::Choice::Other) => return self.save_as_from(then, None),
            // no dialog to ask with: as before, a new name, with the reason in the title bar
            None => {
                self.set_notice(t.transparency_save_as.into());
                return self.save_as_from(then, None);
            }
        };
        // the image may have changed while the dialog was up (a file dropped on the window)
        if self.current.as_ref().is_none_or(|cur| cur.path != source) || self.busy_saving() {
            return;
        }
        match save_request_as(&self.encoders, &source, self.edits.active(), dest, format, self.panel.quality) {
            Ok(req) => self.start_save(req, then),
            Err(e) => self.set_notice(e.message(self.t())),
        }
    }

    /// Asks for a file name and saves there; the format follows the name's extension.
    pub(super) fn save_as(&mut self, then: Option<AfterSave>) {
        self.save_as_from(then, None);
    }

    /// [`Self::save_as`], with the dialog starting on `start` when given.
    fn save_as_from(&mut self, then: Option<AfterSave>, start: Option<iv_core::FormatId>) {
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
        // start on the image's own format when it can be written and keeps what the edits made:
        // a cutout of a JPEG starts on PNG, which has transparency
        let own = start.or_else(|| {
            let own = cur.info.as_ref()?.format;
            let keeps = InPlace::Write(own).keeping_transparency(&self.encoders, self.edits_leave_transparency());
            Some(if keeps == InPlace::Write(own) { own } else { iv_core::FormatId::Png })
        });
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
        // Save As may be given a format without transparency: the result says what became of it
        let flattened = self.edits_leave_transparency()
            && self.encoders.for_format(req.format).is_some_and(|e| !e.info().supports_alpha);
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
        self.saving = Some(SaveJob { source, ops, flattened });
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
                        let (prefix, trailing) = split_pixel_prefix(&saved_edits);
                        let preview =
                            self.edited_cache.take().filter(|c| c.path == source && c.ops.as_slice() == prefix);
                        if let Some(d) = self.display.as_mut().filter(|d| d.path == source) {
                            d.kind = Shown::Preview;
                            match preview {
                                // Pixel-level edits are not something a geometry can draw from
                                // the old pixels: the preview's own stay up, which are the ones
                                // that were saved, with the tone adjustments made after them.
                                Some(preview) => {
                                    d.stored = preview.picture.size();
                                    d.orientation = Orientation::Normal;
                                    d.picture = preview.picture;
                                    d.saved_edits = Some(trailing.to_vec());
                                }
                                None => d.saved_edits = Some(saved_edits),
                            }
                        }
                        self.current = None;
                        self.request(source);
                    }
                } else if then.is_none() && unchanged {
                    self.open(dest);
                }
                if job.flattened {
                    self.set_notice(self.t().transparency_flattened.into());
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

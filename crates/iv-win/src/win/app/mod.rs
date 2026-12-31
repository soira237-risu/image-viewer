//! The viewer's state and behaviour: what is current, what is on screen, navigation, editing
//! and saving. The window procedure (`window.rs`) feeds it messages; pipeline and worker threads
//! feed it [`AppEvent`]s through a channel.

use std::cell::RefCell;
mod actions;
mod aux_windows;
mod colour;
mod editing;
mod render;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use iv_codec::Decoded;
use iv_codec::encode::Encoders;
use iv_core::{CancelToken, ImageBuf, ImageInfo, Orientation};
use iv_ops::apply::{Replayed, Stage};
use iv_ops::{EditStack, Geometry, Op, Rect};
use iv_pipeline::batch::{BatchEvent, Listing, Preview, Summary};
use iv_pipeline::export::{ExportOutcome, ExportRequest, export};
use iv_pipeline::{
    AtEnd, FolderList, Move, Pipeline, PipelineConfig, PipelineEvent, SortKey, SortOrder, entry_index, prefetch_order,
    siblings, step_or_cross,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{InvalidateRect, RDW_FRAME, RDW_INVALIDATE, RedrawWindow, ScreenToClient};
use windows::Win32::System::SystemServices::{MK_CONTROL, MK_SHIFT};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VIRTUAL_KEY, VK_CONTROL,
    VK_MENU, VK_SHIFT,
};
use windows::Win32::UI::Shell::{DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::dialogs::{self, Answer, Filter};
use super::shell::{self, Clip};
use super::{UiEvent, batch_window, help, keys, menu, meta_window, panel, session, settings_window, theme, wake, wide};
use crate::assoc::Check;
use crate::batch::{self, Progress};
use crate::commands::Command;
use crate::diag;
use crate::edit::{
    CropHandle, InPlace, beside, drag_crop, extension_mismatch, fit_aspect_rect, frames, hit_test_crop, in_place,
    save_request, save_request_as, selection_on_screen, selection_rect_with_aspect, transparent_formats,
};
use crate::hud::{self, HudAction, HudInput, HudLayout};
use crate::i18n::{Strings, fill};
use crate::keymap::{Chord, Keymap};
use crate::panel::{CanvasTool, PanelAction, PanelContext, PanelState, typed_resize};
use crate::raster::{self, Frame, HdrTarget, Page, Picture, Style};
use crate::settings::{Settings, ThemeMode};
use crate::trace::Trace;
use crate::update::{self, Failure, Outcome};
use crate::view::{Fit, ScreenRect, ViewState, ZoomMode};
use crate::wheel::{WheelSteps, WheelUse, wheel_use};

const ZOOM_STEP: f64 = 1.25;
const ANIMATION_TIMER: usize = 1;
/// Clears a notice from the title bar.
const NOTICE_TIMER: usize = 2;
const NOTICE_TIME_MS: u32 = 6000;
/// One scroll step (an arrow key, a wheel notch) as a share of the window's height.
const SCROLL_STEP: f64 = 0.125;

#[derive(Debug)]
pub enum AppEvent {
    Pipeline(PipelineEvent),
    Folder {
        for_path: PathBuf,
        result: Result<FolderList, String>,
    },
    Saved {
        source: PathBuf,
        dest: PathBuf,
        result: Result<ExportOutcome, String>,
    },
    /// The replay of pixel-level edits with number `id` ended ([`App::refresh_edited_cache`]):
    /// the state it began from (edits already applied, state, orientation left to apply), what
    /// it made of the rest, and how long that took.
    Edited {
        id: u64,
        start: (usize, Stage, Orientation),
        result: Result<Replayed, String>,
        elapsed: Duration,
    },
    /// The folder or archive beside the current one, looked for by [`App::find_neighbour`]
    /// (search number `seq`): `None` when there is none with images that way.
    Neighbour {
        seq: u64,
        forward: bool,
        result: Option<FolderList>,
        elapsed: Duration,
    },
    /// The answer to the check for updates the user asked for.
    UpdateChecked(Result<Outcome, Failure>),
    /// Where the "Open with" and thumbnail registrations point, and how repairing each went
    /// when it pointed at a file that is gone ([`App::check_registration`]).
    Registration {
        check: Check,
        repaired: Option<Result<(), String>>,
        thumbnails: Check,
        thumbnails_repaired: Option<Result<(), String>>,
        elapsed: Duration,
    },
    /// The running batch conversion listed its files or finished one.
    Batch(BatchEvent),
    /// The batch conversion ended: how it went, or why it broke off.
    BatchDone(Result<Summary, String>),
    /// The images of the batch window's source, listed for its request number `seq`.
    BatchListed {
        seq: u64,
        listing: Listing,
    },
    /// The preview the batch window asked for with request number `seq`.
    BatchPreview {
        seq: u64,
        result: Result<Box<Preview>, String>,
    },
    /// The metadata of `path` read for the image info window (request number `seq`).
    Metadata {
        seq: u64,
        path: PathBuf,
        result: Result<Box<iv_codec::Metadata>, String>,
        elapsed: Duration,
    },
    /// The image copy numbered `generation` ([`App::copy_image`]) is built, or why it failed.
    ClipboardReady {
        generation: u64,
        result: Result<(u32, u32, Vec<Clip>), String>,
        elapsed: Duration,
    },
}

/// Sends `e` to the UI thread and wakes it.
fn send(tx: &Sender<AppEvent>, e: AppEvent) {
    if tx.send(e).is_ok() {
        wake();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Shown {
    Preview,
    Full,
}

/// The image the user asked for and what has arrived for it so far.
struct Current {
    path: PathBuf,
    info: Option<ImageInfo>,
    preview: Option<ImageBuf>,
    full: Option<Arc<Decoded>>,
    /// Decode time for a fresh load; `None` when it came from the cache.
    load_time: Option<Duration>,
    requested_at: Instant,
    shown_logged: bool,
}

impl Current {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            info: None,
            preview: None,
            full: None,
            load_time: None,
            requested_at: Instant::now(),
            shown_logged: false,
        }
    }
}

/// What is on screen. It can lag behind [`Current`]: the previous image stays up until the next
/// one has something to show, so navigation never flashes the background.
struct Display {
    path: PathBuf,
    kind: Shown,
    view: ViewState,
    picture: Picture,
    /// Stored size and orientation of the image `picture` shows (a preview has fewer pixels
    /// but the same shape).
    stored: (u32, u32),
    orientation: Orientation,
    playback: Option<Playback>,
    /// Two-page view: the page shown beside `path`.
    second: Option<Second>,
    /// Edits that were just saved into the file this display shows: the old pixels stay up,
    /// drawn with those edits (as the saved file looks), until the file is decoded again.
    saved_edits: Option<Vec<Op>>,
}

struct Second {
    path: PathBuf,
    picture: Picture,
    stored: (u32, u32),
    orientation: Orientation,
    /// Display (oriented) size of the page.
    size: (u32, u32),
    /// Share of the combined width taken by the main page.
    fraction: f64,
    /// Converted for another monitor's colour space: replaced once the page is decoded again.
    stale: bool,
}

/// An animation being played.
struct Playback {
    decoded: Arc<Decoded>,
    frame: usize,
    next_at: Instant,
    started_at: Instant,
    loop_logged: bool,
    /// Held at `frame` (play / pause, or stepping frame by frame) until played again.
    paused: bool,
}

impl Playback {
    fn start(decoded: &Arc<Decoded>) -> Option<Self> {
        let anim = decoded.animation.as_ref()?;
        let now = Instant::now();
        Some(Self {
            decoded: decoded.clone(),
            frame: 0,
            next_at: now + anim.frames[0].delay,
            started_at: now,
            loop_logged: false,
            paused: false,
        })
    }

    fn frame_count(&self) -> usize {
        self.decoded.animation.as_ref().map_or(1, |a| a.frames.len())
    }

    /// Pauses a playing animation, or plays a paused one on from the frame on screen, which then
    /// stays up for its whole delay.
    fn toggle_pause(&mut self, now: Instant) {
        self.paused = !self.paused;
        if !self.paused
            && let Some(anim) = self.decoded.animation.as_ref()
        {
            self.next_at = now + anim.frames[self.frame].delay;
        }
    }

    /// Pauses and moves one frame forward or back, going round at the ends.
    fn step(&mut self, forward: bool) {
        let n = self.frame_count();
        self.paused = true;
        self.frame = if forward { (self.frame + 1) % n } else { (self.frame + n - 1) % n };
    }

    /// Advances to the frame due at `now`, skipping frames when late. Returns whether it changed.
    /// A paused animation stays where it is.
    fn advance(&mut self, now: Instant) -> bool {
        let Some(anim) = self.decoded.animation.as_ref() else { return false };
        if self.paused {
            return false;
        }
        let before = self.frame;
        while now >= self.next_at {
            self.frame = (self.frame + 1) % anim.frames.len();
            self.next_at += anim.frames[self.frame].delay;
            // after a long stall (minimised, debugger) resync instead of racing through frames
            if now.saturating_duration_since(self.next_at) > Duration::from_secs(1) {
                self.next_at = now + anim.frames[self.frame].delay;
            }
        }
        self.frame != before
    }
}

/// A save running on its own thread. Until its result arrives nothing may change what it
/// writes or race it: edits, another save and renaming are refused, and moving to another
/// image or quitting waits for it ([`AfterSave`]).
struct SaveJob {
    source: PathBuf,
    /// The edits being written; they leave the edit stack only if it still holds exactly these
    /// when the save succeeds.
    ops: Vec<Op>,
    /// The edits left transparent pixels and the format written has no alpha channel: they
    /// were filled with the background colour, which the title bar says afterwards.
    flattened: bool,
}

/// A batch conversion running on its own thread. The viewer goes on as usual meanwhile; the
/// batch window shows how far it is.
struct BatchRun {
    cancel: CancelToken,
    progress: Progress,
    /// The window shows an older state than `progress`: brought up to date once per drain, not
    /// once per file.
    stale: bool,
}

/// What the user asked for while a save was running (or by answering Yes to "save changes?"):
/// done once the save has succeeded, dropped if it failed (the edits are still unsaved).
#[derive(Clone, Debug, PartialEq)]
enum AfterSave {
    Navigate(Command),
    Open(PathBuf),
    Quit,
}

/// Materialized pixel preview when the edit stack contains pixel-level ops (cutout, filters,
/// free rotation, alpha trim, brush strokes). Built up through the last non-`Adjust` op so
/// trailing tone sliders still preview at 60 fps through `ToneTable`.
///
/// It may lag behind the edits while a replay runs ([`App::refresh_edited_cache`]): then it
/// is the image from before the newest ones, which stays on screen until they are worked out.
struct EditedCache {
    path: PathBuf,
    /// The edits `image` has: those in effect up to the last that is not a tone adjustment,
    /// once the preview is up to date.
    ops: Vec<Op>,
    image: ImageBuf,
    picture: Picture,
    restore_base: Option<ImageBuf>,
    /// The tone adjustments made after `ops`, as of when the preview was last up to date.
    trailing: Vec<iv_ops::Adjust>,
    /// States of the replay that gave `image`, each with the number of `ops` it has: a replay
    /// of edits that begin the same way continues from one instead of from the decoded image
    /// (an undo, a slider dragged on, the next filter).
    checkpoints: Vec<(usize, Stage)>,
}

/// A replay of pixel-level edits running on its own thread.
struct EditJob {
    id: u64,
    path: PathBuf,
    /// The edits its result will have.
    ops: Vec<Op>,
}

/// An in-progress freehand brush drag, painted as the mouse moves and committed as one undoable
/// `Op::Brush` on mouse-up. The painter makes of the points so far exactly what replaying that
/// op makes of them, so the stroke on screen is the stroke that is saved.
struct LiveBrush {
    kind: iv_ops::BrushKind,
    radius: f32,
    hardness: f32,
    points: Vec<(f32, f32)>,
    painter: iv_ops::brush::StrokePainter,
    /// The edited image before the stroke, as replaying the edits leaves it.
    before: Stage,
    /// Its pixels as `Rgba8`: every painted pixel is computed from them.
    base: ImageBuf,
    restore_base: Option<ImageBuf>,
    /// The image with the stroke so far. Its pixels are taken out to paint the next segment
    /// and put back, so a mouse move costs the brush's reach, not a copy of the image.
    picture: Picture,
}

/// Window placement saved while in full screen.
struct Restore {
    style: isize,
    placement: WINDOWPLACEMENT,
    /// Whether the menu bar comes back on leaving full screen (it is hidden there unless turned
    /// on in full screen).
    menu_bar: bool,
}

pub struct App {
    tx: Sender<AppEvent>,
    rx: Receiver<AppEvent>,
    pipeline: Pipeline,
    keymap: Keymap,
    trace: Trace,
    hwnd: Option<HWND>,
    viewport: (u32, u32),
    /// The frame no longer shows the state; redraw on the next paint.
    dirty: bool,
    current: Option<Current>,
    display: Option<Display>,
    folder: Option<FolderList>,
    index: Option<usize>,
    /// Last navigation direction (+1 / −1), 0 right after opening a file.
    direction: i32,
    /// A navigation key is being held: flip without prefetching.
    quick_browsing: bool,
    /// The search for the next or previous folder (or archive) that is running, by number, and
    /// whether it looks forward; a result for any other number (superseded by opening or moving
    /// elsewhere, or by a press the other way) is dropped.
    crossing: Option<(u64, bool)>,
    crossings_started: u64,
    /// Why the current file (or folder) cannot be shown; stays until another one is opened.
    error: Option<String>,
    /// A one-off message (a refused edit, a failed save): shown after the title, gone after a
    /// few seconds or at the next command.
    notice: Option<String>,
    /// What the title bar says now, so the same text is not set again (panning, prefetch).
    last_title: RefCell<String>,
    cursor: (f64, f64),
    drag_from: Option<(f64, f64)>,
    /// The drag moving the view is the middle button's (which moves it in any tool).
    pan_button: bool,
    /// Shift+drag in progress: where it started, in image pixels.
    select_from: Option<(f64, f64)>,
    /// The selection in the shown image's pixels: it stays on the same part of the image while
    /// the view zooms or pans or the window resizes, and it is exactly what Crop keeps.
    selection: Option<Rect>,
    /// Active drag on one of the 8 crop handles or moving the crop box: `(handle, start_rect, start_img)`.
    crop_drag: Option<(CropHandle, Rect, (f64, f64))>,
    /// Hovered crop handle (for dynamic resize cursors in `WM_SETCURSOR`).
    crop_hover: Option<CropHandle>,
    /// Cached smooth pixel-dimension badges drawn beside the crop box (bounded LRU).
    crop_label: super::label::LabelLruCache,
    /// Materialized preview pixels when the edit stack contains pixel ops.
    edited_cache: Option<EditedCache>,
    /// Active freehand brush drag painted incrementally onto a working copy.
    brush_live: Option<LiveBrush>,
    /// The replay of pixel-level edits that is running, and how many have been started.
    edit_job: Option<EditJob>,
    edit_jobs_started: u64,
    /// Edits whose replay failed: not tried again until they change.
    edit_failed: Option<Vec<Op>>,
    /// Wheel deltas toward the next whole notch, for wheel commands.
    wheel: WheelSteps,
    first_frame_logged: bool,
    no_activate: bool,
    edits: EditStack,
    saving: Option<SaveJob>,
    /// Waiting for the running save to succeed.
    after_save: Option<AfterSave>,
    /// The image copy asked for last: a copy numbered anything else is dropped when it
    /// arrives, and a running older copy is told to stop.
    copy_gen: u64,
    copy_cancel: CancelToken,
    encoders: Encoders,
    /// Two-page view: `Some(right_to_left)` when on.
    spread: Option<bool>,
    panel: PanelState,
    settings: Settings,
    settings_path: Option<PathBuf>,
    settings_open: bool,
    help_open: bool,
    batch_open: bool,
    /// The image info window is open: it follows the current image.
    meta_open: bool,
    /// The latest metadata read asked for: an answer to an older one is dropped.
    meta_seq: u64,
    /// The image the info window was last asked to read, and whether its decoded pixels went
    /// with it (stealth metadata is read from them).
    meta_for: Option<(PathBuf, bool)>,
    /// The decoders, shared with the pipeline (the metadata reader probes with them).
    registry: Arc<iv_codec::Registry>,
    batch: Option<BatchRun>,
    /// The batch window's latest request for a listing: an answer to an older one is dropped.
    batch_list_seq: u64,
    /// Its latest request for a preview, and how to stop making it once another is asked for.
    batch_preview_seq: u64,
    batch_preview_cancel: CancelToken,
    style: Style,
    fullscreen: Option<Restore>,
    /// A key handled as WM_SYSKEYDOWN: swallow the WM_SYSCHAR that follows (else: a beep).
    swallow_syschar: bool,
    /// The check for updates: only ever started by the user, one at a time.
    update: update::State,
    /// A look at the "Open with" registration is running ([`App::check_registration`]).
    registration_running: bool,
    /// Another look was asked for while one ran: started when that one answers, and that
    /// answer (possibly read before the change asked about) is not shown.
    registration_again: bool,
    /// The menu bar, built the first time it is shown (and again when the language changes).
    menu_bar: Option<HMENU>,
    /// The menu bar is on the window.
    menu_bar_shown: bool,
    /// The frame counter's text as last rasterised, the DPI it was rasterised at, and the result.
    frame_label: Option<(String, u32, raster::Label)>,
    /// The pieces frame counters are put together from: a playing animation changes its counter
    /// on every frame, and only digits not drawn before at this DPI are rasterised.
    frame_label_pieces: super::label::LabelCache,
    /// The floating Acrylic HUD is toggled on (Tab, or shown from the start by the setting);
    /// dragging, selecting and quick browsing hide it for a while without turning it off.
    hud_visible: bool,
    hud_hover: Option<HudAction>,
    hud_pressed: Option<HudAction>,
    hud_layout: HudLayout,
    /// The HUD's status text as last rasterised (whole, supersampled), keyed by text and DPI in
    /// a bounded LRU cache.
    hud_label: super::label::LabelLruCache,
    mouse_tracked: bool,
    /// The monitor the window is on and its colour profile.
    monitor_colour: super::monitor_icc::Tracker,
}

fn file_name(p: &Path) -> String {
    p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// The images around `path` in `order`: its folder, or the archive it is or is in (in natural
/// order). Listing an archive parses it, so a reader crashing on a malformed one is an error
/// here like any other.
fn list_folder(path: &Path, order: SortOrder) -> Result<FolderList, String> {
    iv_core::panic::catch("archive reader", || FolderList::for_file_sorted(path, order).map_err(iv_core::Error::Io))
        .map_err(|e| match e {
            iv_core::Error::Io(io) => io.to_string(),
            other => other.to_string(),
        })
}

/// Two pages scaled to a common height: the combined size, and the share of its width taken by
/// the first page.
pub fn spread_layout(main: (u32, u32), second: (u32, u32)) -> ((u32, u32), f64) {
    let h = main.1.max(second.1).max(1) as f64;
    let main_w = main.0 as f64 * h / main.1.max(1) as f64;
    let second_w = second.0 as f64 * h / second.1.max(1) as f64;
    (((main_w + second_w).round() as u32, h as u32), main_w / (main_w + second_w))
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(i32::from(vk.0)) < 0 }
}

impl App {
    pub fn new(
        keymap: Keymap,
        trace: Trace,
        settings: Settings,
        settings_path: Option<PathBuf>,
        no_activate: bool,
    ) -> Self {
        let (tx, rx) = channel();
        let sink = tx.clone();
        let config = PipelineConfig {
            budget_bytes: settings.cache_mib as u64 * 1024 * 1024,
            // JPEG XL only: hold neighbour decodes until its first frame is drawn, or 300 ms
            hold_prefetch: Some(Duration::from_millis(300)),
            ..PipelineConfig::default()
        };
        let registry = Arc::new(iv_codec::default_registry());
        let pipeline = Pipeline::new(registry.clone(), config, move |e| {
            send(&sink, AppEvent::Pipeline(e));
        });
        let style = Style { background: settings.background, nearest_above_zoom: settings.nearest_above_zoom as f64 };
        let hud_visible = settings.floating_hud;
        session::set_placement_file(settings_path.clone());
        Self {
            tx,
            rx,
            pipeline,
            keymap,
            trace,
            hwnd: None,
            viewport: (1280, 800),
            dirty: true,
            current: None,
            display: None,
            folder: None,
            index: None,
            direction: 0,
            quick_browsing: false,
            crossing: None,
            crossings_started: 0,
            error: None,
            notice: None,
            last_title: RefCell::new(String::new()),
            cursor: (0.0, 0.0),
            drag_from: None,
            pan_button: false,
            select_from: None,
            selection: None,
            crop_drag: None,
            crop_hover: None,
            crop_label: Default::default(),
            edited_cache: None,
            brush_live: None,
            edit_job: None,
            edit_jobs_started: 0,
            edit_failed: None,
            wheel: WheelSteps::default(),
            first_frame_logged: false,
            no_activate,
            edits: EditStack::new(),
            saving: None,
            after_save: None,
            copy_gen: 0,
            copy_cancel: CancelToken::new(),
            encoders: Encoders::default(),
            spread: None,
            panel: PanelState { quality: settings.save_quality, ..PanelState::default() },
            settings,
            settings_path,
            settings_open: false,
            help_open: false,
            batch_open: false,
            meta_open: false,
            meta_seq: 0,
            meta_for: None,
            registry,
            batch: None,
            batch_list_seq: 0,
            batch_preview_seq: 0,
            batch_preview_cancel: CancelToken::new(),
            style,
            fullscreen: None,
            swallow_syschar: false,
            update: update::State::Idle,
            registration_running: false,
            registration_again: false,
            menu_bar: None,
            menu_bar_shown: false,
            frame_label: None,
            frame_label_pieces: Default::default(),
            hud_visible,
            hud_hover: None,
            hud_pressed: None,
            hud_layout: HudLayout::default(),
            hud_label: Default::default(),
            mouse_tracked: false,
            monitor_colour: Default::default(),
        }
    }

    pub fn trace(&self, what: &str) {
        self.trace.mark(what);
    }

    /// Problems with the settings or keymap file, found before the window existed. They stay
    /// in the title bar until the first command (no timer runs before the window exists).
    pub fn startup_warnings(&mut self, settings: Option<String>, keymap: &[String]) {
        let t = self.t();
        let mut parts: Vec<String> = settings.iter().map(|e| fill(t.settings_unreadable, &[("error", e)])).collect();
        parts.extend(keymap.iter().map(|e| fill(t.keymap_warning, &[("error", e)])));
        if !parts.is_empty() {
            self.notice = Some(parts.join(" · "));
        }
    }

    /// The window exists now.
    pub fn attach(&mut self, hwnd: HWND) {
        self.hwnd = Some(hwnd);
        self.update_title();
        self.invalidate();
        // an animation decoded before the window existed had no window to time its frames
        self.schedule_animation();
    }

    /// Handles everything queued by other threads and by the panel / settings windows.
    pub fn drain(&mut self) {
        loop {
            if let Some((w, h)) = super::take_pending_size() {
                self.set_viewport(w, h);
            } else if let Ok(e) = self.rx.try_recv() {
                match e {
                    AppEvent::Pipeline(e) => self.handle_pipeline(e),
                    AppEvent::Folder { for_path, result } => self.handle_folder(for_path, result),
                    AppEvent::Saved { source, dest, result } => self.handle_saved(source, dest, result),
                    AppEvent::Edited { id, start, result, elapsed } => self.handle_edited(id, start, result, elapsed),
                    AppEvent::Neighbour { seq, forward, result, elapsed } => {
                        self.handle_neighbour(seq, forward, result, elapsed)
                    }
                    AppEvent::UpdateChecked(result) => self.handle_update(result),
                    AppEvent::Registration { check, repaired, thumbnails, thumbnails_repaired, elapsed } => {
                        self.handle_registration(check, repaired, (thumbnails, thumbnails_repaired), elapsed)
                    }
                    AppEvent::Batch(e) => self.handle_batch(e),
                    AppEvent::BatchDone(result) => self.handle_batch_done(result),
                    AppEvent::BatchListed { seq, listing } => self.handle_batch_listed(seq, listing),
                    AppEvent::Metadata { seq, path, result, elapsed } => {
                        self.handle_metadata(seq, &path, result, elapsed)
                    }
                    AppEvent::BatchPreview { seq, result } => {
                        // a preview of a row chosen before the latest one is not shown
                        if seq == self.batch_preview_seq {
                            batch_window::set_preview(result.as_deref().map_err(String::as_str));
                        }
                    }
                    AppEvent::ClipboardReady { generation, result, elapsed } => {
                        self.handle_clipboard_ready(generation, result, elapsed)
                    }
                }
            } else if let Some(e) = super::take_ui() {
                self.handle_ui(e);
            } else {
                break;
            }
        }
        // once for everything that just arrived, however many files finished meanwhile
        self.show_batch_progress();
    }

    /// The window's client area is now `w`×`h`.
    pub fn set_viewport(&mut self, w: u32, h: u32) {
        let vp = (w.max(1), h.max(1));
        if vp == self.viewport {
            return;
        }
        self.viewport = vp;
        if let Some(d) = &mut self.display {
            d.view.set_viewport(vp);
        }
        self.trace.mark(&format!(
            "viewport {}x{}{}",
            vp.0,
            vp.1,
            self.display.as_ref().map_or(String::new(), |d| format!(", image at {:?}", d.view.dest_rect()))
        ));
        self.update_title();
        self.invalidate();
    }

    /// Applies a client size that is waiting (from a `WM_SIZE` that arrived while the app was
    /// busy), before anything is drawn for the old size.
    pub fn apply_pending_size(&mut self) {
        if let Some((w, h)) = super::take_pending_size() {
            self.set_viewport(w, h);
        }
    }

    fn invalidate(&mut self) {
        self.dirty = true;
        if let Some(h) = self.hwnd {
            unsafe {
                let _ = InvalidateRect(Some(h), None, false);
            }
        }
    }

    /// Opens a file (or an archive's or a folder's first image) and lists its folder in the
    /// background.
    pub fn open(&mut self, path: PathBuf) {
        if !self.confirm_discard(AfterSave::Open(path.clone())) {
            return;
        }
        self.trace.mark(&format!("open {}", path.display()));
        self.folder = None;
        self.index = None;
        self.direction = 0;
        self.crossing = None;

        // an archive or a folder: browse its images from the first
        let order = self.settings.sort_order();
        let listing = if iv_pipeline::archive::is_archive(&path) && path.is_file() {
            Some(list_folder(&path, order))
        } else if path.is_dir() {
            Some(FolderList::scan_sorted(&path, order).map_err(|e| e.to_string()))
        } else {
            None
        };
        // encoded pages kept for quick page turns belong to the archive being left
        if iv_pipeline::archive::split(&path).is_none() && !iv_pipeline::archive::is_archive(&path) {
            iv_pipeline::archive::release_cache();
        }
        if let Some(listing) = listing {
            let name = file_name(&path);
            match listing {
                Ok(list) if !list.is_empty() => {
                    let first = list.files()[0].clone();
                    self.trace.mark(&format!("listed {}: {} images", path.display(), list.len()));
                    self.folder = Some(list);
                    self.index = Some(0);
                    self.request(first);
                }
                Ok(_) => self.show_open_error(fill(self.t().no_images_inside, &[("name", &name)])),
                Err(e) => self.show_open_error(fill(self.t().cannot_open, &[("name", &name), ("error", &e)])),
            }
            return;
        }
        self.request(path.clone());
        self.scan_folder(path);
    }

    /// Lists the folder of `path` in the background; [`Self::handle_folder`] takes the result if
    /// `path` is still the current image by then.
    fn scan_folder(&self, path: PathBuf) {
        let tx = self.tx.clone();
        let order = self.settings.sort_order();
        std::thread::Builder::new()
            .name("folder-scan".into())
            .spawn(move || {
                // listing an archive parses it: a reader crashing on a malformed one fails the listing
                let result = list_folder(&path, order);
                send(&tx, AppEvent::Folder { for_path: path, result });
            })
            .expect("spawn folder scan");
    }

    /// The UI's words in the chosen language.
    fn t(&self) -> &'static Strings {
        self.settings.language.strings()
    }

    /// Nothing could be opened (an empty or unreadable folder or archive): the previous image
    /// is no longer current, and the title says why until something else is opened.
    fn show_open_error(&mut self, e: String) {
        self.current = None;
        self.display = None;
        self.edits.clear();
        self.selection = None;
        self.error = Some(e);
        self.after_image_change();
        self.update_title();
        self.refresh_metadata();
    }

    /// A one-off message after the title; it goes away after a few seconds or at the next
    /// command, and never hides the file name, size or unsaved-edit mark.
    fn set_notice(&mut self, message: String) {
        self.notice = Some(message);
        if let Some(h) = self.hwnd {
            unsafe {
                SetTimer(Some(h), NOTICE_TIMER, NOTICE_TIME_MS, None);
            }
        }
        self.update_title();
    }

    fn clear_notice(&mut self) {
        if self.notice.take().is_some() {
            if let Some(h) = self.hwnd {
                unsafe {
                    let _ = KillTimer(Some(h), NOTICE_TIMER);
                }
            }
            self.update_title();
        }
    }

    /// Paths to prefetch around the current index, nearest first.
    fn prefetch_paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = match (&self.folder, self.index) {
            (Some(folder), Some(i)) if !self.quick_browsing => {
                let n = self.settings.prefetch_count;
                let count = if self.spread.is_some() { n * 2 } else { n };
                // never across into another folder: that one is not known until stepping there
                let wrap = self.settings.at_end == AtEnd::Wrap;
                prefetch_order(i, folder.len(), self.direction, count, wrap)
                    .into_iter()
                    .filter_map(|j| folder.get(j).map(Path::to_path_buf))
                    .collect()
            }
            _ => Vec::new(),
        };
        if let Some(partner) = self.partner() {
            paths.retain(|p| *p != partner);
            paths.insert(0, partner);
        }
        paths
    }

    fn refresh_spread(&mut self) {
        if let Some(path) = self.current.as_ref().map(|c| c.path.clone()) {
            self.request(path);
        }
        self.sync_second();
        self.update_title();
    }

    /// Two-page view: the page shown beside the current one.
    fn partner(&self) -> Option<PathBuf> {
        self.spread?;
        let (folder, i) = (self.folder.as_ref()?, self.index?);
        folder.get(i + 1).map(Path::to_path_buf)
    }

    /// Asks the pipeline for `path` (and its neighbours) and makes it current.
    fn request(&mut self, path: PathBuf) {
        let hit = if self.quick_browsing {
            self.pipeline.request_quick(&path)
        } else {
            let prefetch = self.prefetch_paths();
            self.pipeline.request(&path, &prefetch)
        };
        if self.current.as_ref().map(|c| &c.path) != Some(&path) {
            self.current = Some(Current::new(path));
            self.error = None;
            self.edits.clear();
            self.selection = None;
            self.select_from = None;
            self.after_image_change();
        }
        if let (Some(cur), Some(decoded)) = (self.current.as_mut(), hit)
            && cur.full.is_none()
        {
            cur.info = Some(decoded.info.clone());
            cur.full = Some(decoded);
        }
        self.sync_display();
        self.update_title();
        self.refresh_metadata();
    }

    fn navigate(&mut self, cmd: Command, repeat: bool) {
        let (Some(folder), Some(index)) = (&self.folder, self.index) else { return };
        let len = folder.len();
        let stride = if self.spread.is_some() { 2 } else { 1 };
        let at_end = self.settings.at_end;
        let step = match cmd {
            Command::NavNext => step_or_cross(index, len, stride, at_end, repeat),
            Command::NavPrev => step_or_cross(index, len, -stride, at_end, repeat),
            Command::NavFirst if index != 0 => Move::To(0),
            Command::NavLast if index + 1 != len => Move::To(len - 1),
            _ => Move::Stay,
        };
        let target = match step {
            Move::To(target) => target,
            Move::Cross { forward } => return self.find_neighbour(forward),
            Move::Stay => return,
        };
        let Some(path) = folder.get(target).map(Path::to_path_buf) else { return };
        if !self.confirm_discard(AfterSave::Navigate(cmd)) {
            return;
        }
        // moved on within this folder: a folder search started before is no longer wanted
        self.crossing = None;
        self.direction = if matches!(cmd, Command::NavPrev | Command::NavFirst) { -1 } else { 1 };
        self.index = Some(target);
        if repeat {
            self.quick_browsing = true;
        }
        self.request(path);
    }

    /// Stepped past the end of the list (`forward`) or before its start with "go on to the next
    /// folder" set: looks for the sibling folder or archive with images on a thread of its own
    /// (it may list many folders or open many archives). [`Self::handle_neighbour`] takes the
    /// answer. Another press the same way while a search runs is ignored; a press the other way
    /// starts a search that way, and the first one's answer is dropped.
    fn find_neighbour(&mut self, forward: bool) {
        let Some(folder) = &self.folder else { return };
        if self.crossing.is_some_and(|(_, way)| way == forward) {
            return;
        }
        self.crossings_started += 1;
        let seq = self.crossings_started;
        self.crossing = Some((seq, forward));
        let (current, archive, order) = (folder.dir().to_path_buf(), folder.is_archive(), self.settings.sort_order());
        self.trace.mark(&format!(
            "looking for the {} {} beside {}",
            if forward { "next" } else { "previous" },
            if archive { "archive" } else { "folder" },
            current.display()
        ));
        let tx = self.tx.clone();
        let spawned = std::thread::Builder::new().name("neighbour-search".into()).spawn(move || {
            let started = Instant::now();
            let result = siblings::neighbour(&current, archive, forward, order);
            send(&tx, AppEvent::Neighbour { seq, forward, result, elapsed: started.elapsed() });
        });
        if let Err(e) = spawned {
            // no thread to be had (out of memory): stay, and the next press tries again
            self.crossing = None;
            self.trace.mark(&format!("neighbour search not started: {e}"));
        }
    }

    /// The answer to [`Self::find_neighbour`]: shows the first image of the next folder (or the
    /// last of the previous one) and names it, or says there is none and stays.
    fn handle_neighbour(&mut self, seq: u64, forward: bool, result: Option<FolderList>, elapsed: Duration) {
        if self.crossing.map(|(running, _)| running) != Some(seq) {
            return; // the user opened or moved to something else meanwhile, or turned back
        }
        self.crossing = None;
        let archive = self.folder.as_ref().is_some_and(FolderList::is_archive);
        self.trace.mark(&format!(
            "neighbour search done in {:.1} ms: {}",
            elapsed.as_secs_f64() * 1000.0,
            result
                .as_ref()
                .map_or_else(|| "none".to_string(), |l| format!("{} ({} images)", l.dir().display(), l.len()))
        ));
        let Some(list) = result else {
            let t = self.t();
            let notice = match (archive, forward) {
                (false, true) => t.no_next_folder,
                (false, false) => t.no_previous_folder,
                (true, true) => t.no_next_archive,
                (true, false) => t.no_previous_archive,
            };
            return self.set_notice(notice.into());
        };
        // unsaved edits are asked about only now that there is somewhere to go
        let cmd = if forward { Command::NavNext } else { Command::NavPrev };
        if !self.confirm_discard(AfterSave::Navigate(cmd)) {
            return;
        }
        self.enter_list(list, forward);
    }

    /// Makes `list` (a sibling folder or archive) the one being browsed, entered going
    /// `forward` (at its first image) or back (at its last), and names it in a notice.
    fn enter_list(&mut self, list: FolderList, forward: bool) {
        let stride = if self.spread.is_some() { 2 } else { 1 };
        let index = entry_index(list.len(), forward, stride);
        let Some(path) = list.get(index).map(Path::to_path_buf) else { return };
        let name = file_name(list.dir());
        let entered = if list.is_archive() { self.t().entered_archive } else { self.t().entered_folder };
        self.trace.mark(&format!("entered {} at [{}/{}]", list.dir().display(), index + 1, list.len()));
        // encoded pages kept for quick page turns belong to the archive being left
        iv_pipeline::archive::release_cache();
        self.folder = Some(list);
        self.index = Some(index);
        self.direction = if forward { 1 } else { -1 };
        self.request(path);
        self.set_notice(fill(entered, &[("name", &name)]));
    }

    /// The sort setting changed: the open folder is sorted again and the image on screen stays
    /// (the images around it, and so the prefetch, are new).
    fn resort(&mut self) {
        let order = self.settings.sort_order();
        let Some(folder) = self.folder.as_mut() else { return };
        if folder.is_archive() || folder.order() == order {
            return;
        }
        folder.set_order(order);
        let Some(path) = self.current.as_ref().map(|c| c.path.clone()) else { return };
        self.index = folder.position(&path);
        self.trace.mark(&format!("folder sorted by {order:?}: current at {:?}", self.index.map(|i| i + 1)));
        self.request(path);
    }

    /// The navigation key was released: resume prefetching around where the user stopped.
    fn end_quick_browsing(&mut self) {
        if self.quick_browsing {
            self.quick_browsing = false;
            if let Some(path) = self.current.as_ref().map(|c| c.path.clone()) {
                self.request(path);
            }
        }
    }

    /// Puts the best image for the current request on screen if it is not there yet.
    fn sync_display(&mut self) {
        let viewport = self.viewport;
        let open = self.settings.zoom_on_open;
        let Some(cur) = self.current.as_mut() else { return };
        let same_image = self.display.as_ref().is_some_and(|d| d.path == cur.path);
        let shown = self.display.as_ref().filter(|_| same_image).map(|d| d.kind);

        let (image, info, kind, gain) = match (&cur.full, &cur.preview, &cur.info) {
            (Some(full), _, _) if shown != Some(Shown::Full) => {
                (&full.image, &full.info, Shown::Full, full.hdr.as_ref())
            }
            (None, Some(preview), Some(info)) if shown.is_none() => (preview, info, Shown::Preview, None),
            _ => {
                // the full image is up already, e.g. shown while flipping past it with a key
                // held (that display does not play): start its animation now that it is current
                if let (Some(d), Some(full)) = (self.display.as_mut().filter(|_| same_image), &cur.full)
                    && d.kind == Shown::Full
                    && d.playback.is_none()
                    && full.animation.is_some()
                {
                    d.playback = Playback::start(full);
                    self.trace.mark("animation started on the image already shown");
                    self.schedule_animation();
                }
                self.sync_second();
                return;
            }
        };
        let t = Instant::now();
        let picture = Picture::with_gain(image, info.has_alpha, gain);
        self.trace.mark(&format!(
            "{} ready {}x{} in {:.1} ms",
            if kind == Shown::Full { "image" } else { "preview" },
            image.width(),
            image.height(),
            t.elapsed().as_secs_f64() * 1000.0
        ));
        let stored = (info.width, info.height);
        let size = info.display_size();
        match &mut self.display {
            // the full image replacing its own preview keeps the user's zoom
            Some(d) if same_image => {
                d.kind = kind;
                d.picture = picture;
                d.stored = stored;
                d.orientation = info.orientation;
                // the file as saved has arrived: its pixels already include the edits
                d.saved_edits = None;
                if d.second.is_none() {
                    d.view.set_image_size(size);
                }
            }
            _ => {
                // a selection drawn on the image that was up is in that image's pixels
                self.selection = None;
                self.select_from = None;
                self.display = Some(Display {
                    path: cur.path.clone(),
                    kind,
                    view: ViewState::opened(size, viewport, open),
                    picture,
                    stored,
                    orientation: info.orientation,
                    playback: None,
                    second: None,
                    saved_edits: None,
                })
            }
        }
        if kind == Shown::Full {
            cur.preview = None;
            if let (Some(d), Some(full)) = (&mut self.display, &cur.full) {
                d.playback = Playback::start(full);
            }
            self.schedule_animation();
        }
        if !self.edits.is_empty() {
            self.refresh_edited_cache();
            self.apply_edits_to_view();
        }
        self.sync_second();
        self.sync_panel();
        self.invalidate();
    }

    /// Two-page view: puts the facing page beside the current one once it is decoded, or
    /// removes it when there is none.
    fn sync_second(&mut self) {
        let want = self.partner();
        let Some(main_size) = self.main_size() else { return };
        let Some(cur) = &self.current else { return };
        let Some(d) = self.display.as_mut().filter(|d| d.path == cur.path) else { return };
        match want {
            None => {
                if d.second.take().is_some() {
                    d.view.set_image_size(main_size);
                    self.invalidate();
                }
            }
            Some(partner) if d.second.as_ref().is_none_or(|s| s.path != partner || s.stale) => {
                let Some(page) = self.pipeline.cached(&partner) else { return };
                let size = page.info.display_size();
                let (total, fraction) = spread_layout(main_size, size);
                d.second = Some(Second {
                    path: partner,
                    picture: Picture::with_gain(&page.image, page.info.has_alpha, page.hdr.as_ref()),
                    stored: (page.info.width, page.info.height),
                    orientation: page.info.orientation,
                    size,
                    fraction,
                    stale: false,
                });
                d.view.set_image_size(total);
                self.invalidate();
            }
            Some(_) => {}
        }
    }

    /// Display size of the current image as drawn: with its edits, if any.
    fn main_size(&self) -> Option<(u32, u32)> {
        let info = self.current.as_ref()?.info.as_ref()?;
        if self.edits.is_empty() { Some(info.display_size()) } else { self.edited_size() }
    }

    /// Two-page view: the edited size of the current page changed (an undo or redo while two
    /// pages are shown), so the pages share the width anew.
    fn relayout_second(&mut self) {
        let Some(main_size) = self.main_size() else { return };
        let Some(cur) = &self.current else { return };
        let Some(d) = self.display.as_mut().filter(|d| d.path == cur.path) else { return };
        let Some(s) = d.second.as_mut() else { return };
        let (total, fraction) = spread_layout(main_size, s.size);
        s.fraction = fraction;
        d.view.set_image_size(total);
        self.invalidate();
    }

    /// Shows an image that is no longer current (quick browsing), unless the current one is
    /// already on screen.
    fn show_passing(&mut self, path: PathBuf, decoded: &Decoded) {
        if self.current_shown() {
            return;
        }
        // a selection belongs to the image it was drawn on
        self.selection = None;
        self.select_from = None;
        self.trace.mark(&format!("passing image shown: {}", file_name(&path)));
        let info = &decoded.info;
        self.display = Some(Display {
            path,
            kind: Shown::Full,
            view: ViewState::opened(info.display_size(), self.viewport, self.settings.zoom_on_open),
            picture: Picture::with_gain(&decoded.image, info.has_alpha, decoded.hdr.as_ref()),
            stored: (info.width, info.height),
            orientation: info.orientation,
            playback: None,
            second: None,
            saved_edits: None,
        });
        self.invalidate();
    }

    /// Whether the screen shows the current image. It does not while the next image loads: the
    /// previous one stays up until the new one has something to show.
    fn current_shown(&self) -> bool {
        matches!((&self.current, &self.display), (Some(c), Some(d)) if d.path == c.path)
    }

    /// Whether a command on the current file acts on what the user sees: the image on screen, or
    /// a file that cannot be shown at all (the title bar names it). Otherwise says so in a notice.
    fn file_in_view(&mut self, path: &Path) -> bool {
        let unreadable = self.error.is_some() && self.display.is_none();
        if self.current_shown() || unreadable {
            return true;
        }
        self.set_notice(fill(self.t().not_shown_yet, &[("name", &file_name(path))]));
        false
    }

    fn update_title(&self) {
        let Some(hwnd) = self.hwnd else { return };
        let t = self.t();
        let position = match (&self.folder, self.index) {
            (Some(f), Some(i)) if self.partner().is_some() => format!("[{}-{}/{}] ", i + 1, i + 2, f.len()),
            (Some(f), Some(i)) => format!("[{}/{}] ", i + 1, f.len()),
            _ => String::new(),
        };
        let title = match (&self.current, &self.error) {
            (_, Some(err)) => format!("{position}image-viewer — {err}"),
            (Some(cur), None) => {
                let name = file_name(&cur.path);
                match &cur.info {
                    None => format!("{position}{name} — {}", t.loading),
                    Some(info) => {
                        // with its edits: a free rotation or a trim changes the size too
                        let (w, h) = self.edited_size().unwrap_or(info.display_size());
                        let zoom = self
                            .display
                            .as_ref()
                            .filter(|d| d.path == cur.path)
                            .map_or(String::new(), |d| format!(" — {}%", (d.view.zoom() * 100.0).round()));
                        let state = match (&cur.full, cur.load_time) {
                            (Some(_), Some(elapsed)) => {
                                format!("{} · {} · {:.0} ms", info.format, info.codec, elapsed.as_secs_f64() * 1000.0)
                            }
                            (Some(_), None) => format!("{} · {} · {}", info.format, info.codec, t.cached),
                            (None, _) if cur.preview.is_some() => format!("{} · {}", info.format, t.preview),
                            (None, _) => format!("{} · {}", info.format, t.loading),
                        };
                        let edited = if self.edits.is_empty() { "" } else { "*" };
                        let saving = if self.saving.is_some() {
                            format!(" · {}", t.saving)
                        } else if self.edits_pending() {
                            format!(" · {}", t.applying_edits)
                        } else {
                            String::new()
                        };
                        let mismatch = if extension_mismatch(&cur.path, info.format) {
                            format!(" · {}", t.extension_mismatch)
                        } else {
                            String::new()
                        };
                        format!("{position}{name}{edited} — {w}×{h}{zoom} — {state}{mismatch}{saving}")
                    }
                }
            }
            (None, None) => format!("image-viewer — {}", t.title_empty),
        };
        let title = match &self.notice {
            Some(notice) => format!("{title} — {notice}"),
            None => title,
        };
        // setting the same text again still repaints the caption; panning would do it per move
        if *self.last_title.borrow() == title {
            return;
        }
        let w = wide(&title);
        unsafe {
            let _ = SetWindowTextW(hwnd, windows::core::PCWSTR(w.as_ptr()));
        }
        *self.last_title.borrow_mut() = title;
    }

    fn handle_pipeline(&mut self, event: PipelineEvent) {
        let is_current = |p: &Path, cur: &Option<Current>| cur.as_ref().is_some_and(|c| c.path == p);
        match event {
            PipelineEvent::Probed { path, info } if is_current(&path, &self.current) => {
                let cur = self.current.as_mut().expect("checked");
                if cur.info.is_none() {
                    cur.info = Some(info);
                }
            }
            PipelineEvent::Preview { path, image } if is_current(&path, &self.current) => {
                self.trace.mark(&format!("preview decoded {}x{}", image.width(), image.height()));
                self.current.as_mut().expect("checked").preview = Some(image);
            }
            PipelineEvent::Ready { path, decoded, elapsed } if is_current(&path, &self.current) => {
                self.trace.mark(&format!(
                    "decoded {} by {} in {:.1} ms",
                    file_name(&path),
                    decoded.info.codec,
                    elapsed.as_secs_f64() * 1000.0
                ));
                let cur = self.current.as_mut().expect("checked");
                cur.info = Some(decoded.info.clone());
                cur.load_time = Some(elapsed);
                cur.full = Some(decoded);
                self.refresh_metadata();
            }
            PipelineEvent::Failed { path, error, kind } if is_current(&path, &self.current) => {
                diag::log(&format!("{}: {error}", path.display()));
                self.error = Some(self.t().open_failed(&file_name(&path), kind, &error));
                // nothing truthful to show for this file: not even its embedded preview, which
                // would look like a healthy (blurry) image
                self.display = None;
                self.current.as_mut().expect("checked").preview = None;
                self.invalidate();
                self.refresh_metadata();
            }
            // while a key is held, an image flipped past is shown as soon as it is decoded, so
            // the screen moves with the key instead of freezing until release
            PipelineEvent::Ready { path, decoded, .. } if self.quick_browsing => self.show_passing(path, &decoded),
            // prefetch results live in the pipeline's cache until asked for
            _ => {}
        }
        self.sync_display();
        self.update_title();
    }

    fn handle_folder(&mut self, for_path: PathBuf, result: Result<FolderList, String>) {
        if self.current.as_ref().map(|c| &c.path) != Some(&for_path) {
            return; // a newer open superseded this scan
        }
        match result {
            Ok(folder) => {
                self.trace.mark(&format!("folder listed: {} images", folder.len()));
                let mut folder = folder;
                // the sort setting may have changed while the folder was being listed
                folder.set_order(self.settings.sort_order());
                self.index = folder.position(&for_path);
                self.folder = Some(folder);
                self.request(for_path);
            }
            Err(e) => {
                // the image is shown, but without its folder there is no previous or next one
                diag::log(&format!("cannot list folder of {}: {e}", for_path.display()));
                let name = file_name(&for_path);
                self.set_notice(fill(self.t().folder_list_failed, &[("name", &name), ("error", &e)]));
            }
        }
    }

    fn center(&self) -> (f64, f64) {
        (self.viewport.0 as f64 / 2.0, self.viewport.1 as f64 / 2.0)
    }

    pub fn run_command(&mut self, cmd: Command, repeat: bool) {
        let center = self.center();
        // a notice is about the last thing done; the next command makes it stale
        self.clear_notice();
        match cmd {
            Command::FileOpen => self.open_dialog(),
            Command::FileSave => self.save_in_place(None),
            Command::FileSaveAs => self.save_as(None),
            Command::FileFixExtension => self.fix_extension(),
            Command::FileBatchConvert => self.toggle_batch(),
            Command::FileConvert => self.convert_current(),
            Command::FileDelete => self.delete_current(),
            Command::FileCopyFile => self.copy_file(),
            Command::FileCopyPath => self.copy_path(),
            Command::FileShowInFolder => self.show_in_folder(),
            Command::EditCopyImage => self.copy_image(),
            Command::AppAbout => self.about(),
            Command::EditRotateCw => self.edit(Op::rotate_cw()),
            Command::EditRotateCcw => self.edit(Op::rotate_ccw()),
            Command::EditFlipH => self.edit(Op::flip_h()),
            Command::EditFlipV => self.edit(Op::flip_v()),
            Command::EditCrop => {
                if self.selection.is_some() {
                    self.crop_to_selection();
                } else if self.current_shown() {
                    // Pressing C with no selection enters interactive Crop mode immediately
                    self.set_canvas_tool(CanvasTool::Crop);
                }
            }
            Command::EditUndo => {
                if !self.busy_saving() && self.edits.undo() {
                    self.after_edit_change();
                }
            }
            Command::EditRedo => {
                if !self.busy_saving() && self.edits.redo() {
                    self.after_edit_change();
                }
            }
            Command::NavNext | Command::NavPrev | Command::NavFirst | Command::NavLast => self.navigate(cmd, repeat),
            Command::ViewFit => self.with_view(|v| v.fit()),
            Command::ViewActualSize => self.with_view(|v| v.actual_size_at(center)),
            Command::ViewZoomIn => self.with_view(|v| v.zoom_by(ZOOM_STEP)),
            Command::ViewZoomOut => self.with_view(|v| v.zoom_by(1.0 / ZOOM_STEP)),
            Command::ViewScrollUp | Command::ViewScrollDown => {
                let step = f64::from(self.viewport.1) * SCROLL_STEP;
                let dy = if cmd == Command::ViewScrollDown { step } else { -step };
                self.with_view(|v| {
                    v.scroll_by(dy);
                });
            }
            Command::AppSettings => self.toggle_settings(),
            Command::AppHelp => self.toggle_help(),
            Command::ViewToggleEditPanel => self.toggle_panel(),
            Command::ViewToggleSpread => {
                self.spread = if self.spread.is_some() { None } else { Some(self.settings.spread_right_to_left) };
                self.trace.mark(&format!("two-page view: {:?}", self.spread));
                self.refresh_spread();
                self.invalidate();
            }
            Command::ViewToggleDirection => {
                if let Some(rtl) = self.spread {
                    self.spread = Some(!rtl);
                    self.invalidate();
                }
            }
            Command::ViewToggleFullscreen => self.toggle_fullscreen(),
            Command::ViewToggleMenuBar => {
                let on = !self.menu_bar_shown;
                self.show_menu_bar(on);
                // turned on or off in full screen: that is how it stays after leaving it too
                if let Some(r) = &mut self.fullscreen {
                    r.menu_bar = on;
                }
            }
            Command::ViewToggleHud => self.toggle_hud(),
            Command::ViewToggleMetadata => self.toggle_metadata(),
            Command::AnimPlayPause | Command::AnimNextFrame | Command::AnimPrevFrame => self.control_animation(cmd),
            Command::Escape => {
                if self.panel.tool != CanvasTool::Pan || self.selection.is_some() {
                    self.selection = None;
                    self.crop_drag = None;
                    self.crop_hover = None;
                    self.brush_live = None;
                    self.panel.tool = CanvasTool::Pan;
                    self.sync_panel();
                    self.invalidate();
                } else if self.fullscreen.is_some() {
                    self.toggle_fullscreen();
                } else {
                    self.quit();
                }
            }
            Command::AppQuit => self.quit(),
        }
    }

    /// Closes the window unless unsaved edits make the user change their mind.
    pub fn quit(&mut self) {
        // a running batch conversion is the user's to stop: quitting asks first. It is stopped
        // only once the unsaved-edits question has let the quit go on too, so cancelling that
        // one leaves the conversion running
        if self.batch.is_some() {
            let Some(hwnd) = self.hwnd else { return };
            if !dialogs::ask_yes_no(hwnd, self.t().batch_quit) {
                session::take_deferred_close();
                return;
            }
        }
        let go = self.confirm_discard(AfterSave::Quit);
        // a close asked for again while that question was up has had its answer
        session::take_deferred_close();
        if go && let Some(h) = self.hwnd {
            self.remember_placement(h);
            if self.batch.is_some() {
                // the files being converted are finished, so every output is a whole file; the
                // window goes first, so the wait never shows as a window that does not respond
                unsafe {
                    let _ = ShowWindow(h, SW_HIDE);
                }
                self.trace.mark("batch stopped to quit");
                session::finish_batch();
                self.batch = None;
            }
            unsafe {
                let _ = DestroyWindow(h);
            }
        }
    }

    /// Writes where the window is to the window state file next to the settings file (never
    /// the settings file itself), so the next start opens it there: see
    /// [`session::save_placement`].
    fn remember_placement(&self, hwnd: HWND) {
        match session::save_placement(hwnd) {
            Some(Ok(saved)) => self.trace.mark(&format!("window placement saved: {saved:?}")),
            Some(Err(e)) => diag::log(&format!("window placement not saved: {e}")),
            None => {}
        }
    }

    /// Tells Windows what ending the session now would lose (see [`session`]): a running save,
    /// which logoff waits for, or unsaved edits, which hold an ordinary logoff or shutdown so the
    /// user can go back and save them.
    pub fn publish_session(&self) {
        let Some(hwnd) = self.hwnd else { return };
        let t = self.t();
        let (stake, reason) = match (&self.saving, &self.current) {
            (Some(job), _) => (session::Stake::Saving, fill(t.shutdown_saving, &[("name", &file_name(&job.source))])),
            (None, Some(cur)) if !self.edits.is_empty() => {
                (session::Stake::Unsaved, fill(t.shutdown_unsaved, &[("name", &file_name(&cur.path))]))
            }
            _ => (session::Stake::Nothing, String::new()),
        };
        session::publish(hwnd, stake, reason);
    }

    fn with_view(&mut self, f: impl FnOnce(&mut ViewState)) {
        if let Some(d) = &mut self.display {
            f(&mut d.view);
            self.update_title();
            self.invalidate();
        }
    }

    fn open_dialog(&mut self) {
        let Some(hwnd) = self.hwnd else { return };
        let filters = dialogs::viewer_filters(self.t().filter_images, self.t().filter_all);
        if let Some(path) = dialogs::open_file(hwnd, &filters) {
            self.open(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iv_codec::{Animation, AnimationFrame};
    use iv_core::{FormatId, PixelFormat};

    fn animated(delays_ms: &[u64]) -> Arc<Decoded> {
        let frame = || ImageBuf::new(1, 1, PixelFormat::Rgba8, vec![0, 0, 0, 255]).unwrap();
        let info = ImageInfo {
            format: FormatId::Gif,
            codec: "test",
            width: 1,
            height: 1,
            frame_count: Some(delays_ms.len() as u32),
            has_alpha: false,
            bits_per_channel: 8,
            orientation: Orientation::Normal,
            icc_profile: None,
            exif: None,
        };
        let frames =
            delays_ms.iter().map(|ms| AnimationFrame { image: frame(), delay: Duration::from_millis(*ms) }).collect();
        Arc::new(Decoded {
            info,
            image: frame(),
            animation: Some(Animation { frames }),
            color_managed: false,
            hdr: None,
        })
    }

    #[test]
    fn frames_follow_their_own_delays_and_loop() {
        let mut p = Playback::start(&animated(&[100, 50, 200])).unwrap();
        let t0 = p.started_at;
        assert!(!p.advance(t0 + Duration::from_millis(99)));
        assert!(p.advance(t0 + Duration::from_millis(100)));
        assert_eq!(p.frame, 1);
        assert!(p.advance(t0 + Duration::from_millis(150)));
        assert_eq!(p.frame, 2);
        assert!(p.advance(t0 + Duration::from_millis(350)));
        assert_eq!(p.frame, 0, "loops after the last frame");
    }

    #[test]
    fn late_ticks_skip_frames_instead_of_drifting() {
        let mut p = Playback::start(&animated(&[100, 100, 100])).unwrap();
        let t0 = p.started_at;
        assert!(p.advance(t0 + Duration::from_millis(250)));
        assert_eq!(p.frame, 2, "two frames were due");
        assert_eq!(p.next_at, t0 + Duration::from_millis(300), "schedule keeps its phase");
    }

    #[test]
    fn stepping_pauses_and_goes_round_the_ends() {
        let mut p = Playback::start(&animated(&[100, 100, 100])).unwrap();
        let t0 = p.started_at;
        p.step(false);
        assert_eq!((p.frame, p.paused), (2, true), "back from the first frame is the last");
        assert!(!p.advance(t0 + Duration::from_secs(10)), "a paused animation does not move");
        assert_eq!(p.frame, 2);
        p.step(true);
        assert_eq!(p.frame, 0, "on from the last frame is the first");
        p.step(true);
        assert_eq!(p.frame, 1);
    }

    #[test]
    fn playing_again_gives_the_frame_on_screen_its_whole_delay() {
        let mut p = Playback::start(&animated(&[100, 50, 200])).unwrap();
        let t0 = p.started_at;
        p.toggle_pause(t0 + Duration::from_millis(30));
        assert!(p.paused);
        assert!(!p.advance(t0 + Duration::from_secs(5)));
        p.step(true);
        let resumed = t0 + Duration::from_secs(5);
        p.toggle_pause(resumed);
        assert!(!p.paused);
        assert!(!p.advance(resumed + Duration::from_millis(49)), "frame 1 keeps its 50 ms");
        assert!(p.advance(resumed + Duration::from_millis(50)));
        assert_eq!(p.frame, 2);
    }

    #[test]
    fn stills_do_not_play() {
        let d = Arc::new(Decoded::still(animated(&[1]).info.clone(), animated(&[1]).image.clone()));
        assert!(Playback::start(&d).is_none());
    }

    #[test]
    fn pages_share_a_height() {
        assert_eq!(spread_layout((800, 1200), (800, 1200)), ((1600, 1200), 0.5));
        let ((w, h), f) = spread_layout((800, 1200), (400, 600));
        assert_eq!((w, h), (1600, 1200));
        assert!((f - 0.5).abs() < 1e-9);
        let (_, f) = spread_layout((1600, 1200), (800, 1200));
        assert!((f - 2.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn hdr_output_setting_gates_hdr_rendering_and_monitor_lookup() {
        let mut app = App::new(Keymap::defaults(), Trace::new(Instant::now(), false), Settings::default(), None, true);
        app.viewport = (16, 16);
        let img = ImageBuf::new(2, 2, PixelFormat::Rgba8, vec![255; 2 * 2 * 4]).unwrap();
        let gain = iv_core::HdrGain::new(2, 2, 4.0, vec![iv_core::HdrGain::encode(4.0); 4]).unwrap();
        let picture = Picture::with_gain(&img, false, Some(&gain));
        app.display = Some(Display {
            path: PathBuf::from("bright.exr"),
            kind: Shown::Full,
            view: ViewState::new((2, 2), (16, 16)),
            picture,
            stored: (2, 2),
            orientation: Orientation::Normal,
            playback: None,
            second: None,
            saved_edits: None,
        });

        let target = HdrTarget { headroom: 4.0, sdr_white: 2.5 };
        let mut frame = Frame::new(16, 16);
        let mut lookups = 0usize;

        assert!(app.shows_highlights());
        app.render_if_dirty(&mut frame, &mut || {
            lookups += 1;
            Some(target)
        });
        assert_eq!(frame.hdr(), Some(target));
        assert_eq!(lookups, 1);

        // turning HDR output off in settings switches back to SDR without probing the monitor
        let mut off = Settings::default();
        off.hdr_output = false;
        app.handle_ui(UiEvent::SettingsChanged(off));
        assert!(!app.shows_highlights());
        app.render_if_dirty(&mut frame, &mut || {
            lookups += 1;
            Some(target)
        });
        assert_eq!(frame.hdr(), None);
        assert_eq!(lookups, 1, "monitor lookup is skipped while HDR output is disabled");

        // turning it back on restores the HDR layer on the next render
        app.handle_ui(UiEvent::SettingsChanged(Settings::default()));
        assert!(app.shows_highlights());
        app.render_if_dirty(&mut frame, &mut || {
            lookups += 1;
            Some(target)
        });
        assert_eq!(frame.hdr(), Some(target));
        assert_eq!(lookups, 2);
    }

    #[test]
    fn a_newer_copy_supersedes_an_older_one_and_frees_its_memory() {
        let _guard = shell::global_mem_test_lock();
        let mut app = App::new(Keymap::defaults(), Trace::new(Instant::now(), false), Settings::default(), None, true);
        let before = shell::live_global_mem();
        // a result numbered 1 arrives when copy 2 is the latest: it is dropped and freed
        app.copy_gen = 2;
        let items = vec![Clip::standard_with(crate::clipboard::CF_DIB, 16, |b| b.fill(3)).unwrap()];
        assert_eq!(shell::live_global_mem(), before + 1);
        app.handle_clipboard_ready(1, Ok((64, 64, items)), Duration::from_millis(1));
        assert_eq!(shell::live_global_mem(), before, "stale copy formats freed");
        assert!(app.notice.is_none(), "stale copy shows no notice");
        assert_eq!(app.copy_gen, 2);

        // the latest copy with no window to put it on: fails cleanly and frees its formats
        let items = vec![Clip::standard_with(crate::clipboard::CF_DIB, 16, |b| b.fill(3)).unwrap()];
        app.handle_clipboard_ready(2, Ok((64, 64, items)), Duration::from_millis(1));
        assert_eq!(shell::live_global_mem(), before, "failed copy formats freed");
        assert!(app.notice.is_some(), "the failure is shown");

        // a file or path copied while an image copy is being built: the image is told to stop,
        // and is dropped even when it was already finished
        let pending = CancelToken::new();
        app.copy_cancel = pending.clone();
        app.supersede_copy();
        assert!(pending.is_cancelled());
        app.notice = None;
        let items = vec![Clip::standard_with(crate::clipboard::CF_DIB, 16, |b| b.fill(3)).unwrap()];
        app.handle_clipboard_ready(2, Ok((64, 64, items)), Duration::from_millis(1));
        assert_eq!(shell::live_global_mem(), before, "superseded copy formats freed");
        assert!(app.notice.is_none(), "the newer copy's notice stays");
    }
}

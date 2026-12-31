//! Decoding service: one foreground worker for the image the user is looking at, a pool of
//! background workers for neighbours, and a cache bounded by a memory budget.
//!
//! The cache is the only owner of prefetched images (the viewer holds an `Arc` to the one on
//! screen). Every decode result is either inserted into the cache under the budget or dropped,
//! so nothing decoded can escape the accounting.
//!
//! The cache holds display-ready pixels: 8-bit RGBA (16-bit and float decodes are converted on
//! the worker, in parallel, so showing one is not a full-image pass on the UI thread and the
//! budget counts what is actually kept), and `info.has_alpha` only when some pixel is not fully
//! opaque (an opaque RGBA file is drawn without alpha blending). Saving decodes the file again
//! at full precision, so nothing is lost.
//!
//! The pixels are for the screen: with a monitor colour profile set
//! ([`Pipeline::set_display_profile`]) they are converted to the monitor's colour space, which
//! nothing saved ever is (saving decodes the file itself, unmanaged).
//!
//! Prefetching only starts the neighbours that fit in the budget together with the current
//! image (sizes of decoded images are remembered; unknown ones are estimated from the last
//! decode), and a neighbour whose result would only push out nearer images is not kept: no
//! decode is thrown away and repeated on every step through large images.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use iv_codec::color::{image_to_display, image_to_srgb};
use iv_codec::{Decoded, DisplayProfile, Registry};
use iv_core::{CancelToken, Error, FormatId, HdrGain, ImageBuf, ImageInfo, PixelFormat, ToneCurve};
use rayon::prelude::*;

/// Longest side asked of a preview.
const PREVIEW_TARGET: u32 = 1920;

/// Whether `path` names a JPEG XL file by its extension (no file read).
fn is_jxl(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("jxl"))
}

#[derive(Clone, Debug)]
pub struct PipelineConfig {
    /// Background (prefetch) worker threads.
    pub prefetch_workers: usize,
    /// Upper bound for decoded pixels held in the cache.
    pub budget_bytes: u64,
    /// How long a request waits for [`Pipeline::shown`] after its foreground result before
    /// prefetching starts anyway (`None`: no hold; tests and CLI use prefetching as before).
    pub hold_prefetch: Option<Duration>,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        Self {
            prefetch_workers: (cores.saturating_sub(2)).clamp(1, 3),
            budget_bytes: 1024 * 1024 * 1024,
            hold_prefetch: None,
        }
    }
}

#[derive(Debug)]
pub enum PipelineEvent {
    /// Header of the requested image (sent only for foreground loads).
    Probed { path: PathBuf, info: ImageInfo },
    /// Fast stand-in for the requested image (sent only for foreground loads, when available).
    Preview { path: PathBuf, image: ImageBuf },
    /// A decode finished (foreground or prefetch). `elapsed` covers the whole job.
    Ready { path: PathBuf, decoded: Arc<Decoded>, elapsed: Duration },
    Failed {
        path: PathBuf,
        /// The error as text (English, for logs and as detail).
        error: String,
        /// What kind of failure, so the viewer can word the common ones in its own language.
        kind: FailureKind,
    },
}

/// The broad reason a decode failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// No codec recognised the data.
    Unsupported,
    /// The image needs more memory than one buffer may take.
    TooLarge { width: u32, height: u32 },
    /// The file does not exist (any more).
    NotFound,
    /// The format needs an optional system codec that is not installed.
    CodecMissing { format: FormatId },
    /// Anything else; the error text has the detail.
    Other,
}

impl FailureKind {
    pub fn of(e: &Error) -> Self {
        match e {
            Error::UnsupportedFormat => FailureKind::Unsupported,
            Error::TooLarge { width, height, .. } => FailureKind::TooLarge { width: *width, height: *height },
            Error::Io(io) if io.kind() == std::io::ErrorKind::NotFound => FailureKind::NotFound,
            Error::CodecMissing { format } => FailureKind::CodecMissing { format: *format },
            _ => FailureKind::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Foreground,
    Prefetch,
}

struct Job {
    path: PathBuf,
    kind: Kind,
    /// The monitor profile the pixels are converted for and its generation, taken when the job
    /// starts (see [`State::display`]).
    display: Option<Arc<DisplayProfile>>,
    generation: u64,
}

impl Job {
    fn new(path: PathBuf, kind: Kind) -> Self {
        Self { path, kind, display: None, generation: 0 }
    }
}

struct Entry {
    decoded: Arc<Decoded>,
    bytes: u64,
    last_used: u64,
}

/// Prefetching is held back for the image on screen until it has been drawn, or its deadline.
struct Hold {
    path: PathBuf,
    /// When prefetching may start anyway; set when the foreground result is announced.
    deadline: Option<Instant>,
}

#[derive(Default)]
struct State {
    cache: HashMap<PathBuf, Entry>,
    used_bytes: u64,
    /// Current image first, then prefetch targets nearest-first.
    plan: Vec<PathBuf>,
    /// First position in `plan` of every path in it (duplicates keep their first position), so
    /// cache bookkeeping can test membership and rank without scanning the plan.
    plan_rank: HashMap<PathBuf, usize>,
    /// Cache entries outside `plan`, ordered by their unique `last_used` tick (oldest first), so
    /// eviction removes least-recently-used entries without scanning or sorting the cache.
    non_plan: BTreeMap<u64, PathBuf>,
    /// Total bytes of the cache entries indexed in `non_plan`.
    non_plan_bytes: u64,
    foreground: VecDeque<Job>,
    background: VecDeque<Job>,
    /// Decodes running, with the token of the newest job per path. A cancelled job keeps running
    /// until its decoder next checks the token; asking for its path again starts a new job.
    in_flight: HashMap<PathBuf, CancelToken>,
    /// Running decodes of files written since they started (see [`Pipeline::invalidate`]): they
    /// may have read the old bytes, so whatever they produce is dropped, never cached or
    /// announced.
    stale: Vec<CancelToken>,
    /// Background prefetch is held back for this request until it is drawn or its deadline.
    hold: Option<Hold>,
    /// Background JPEG XL decodes running (they use all cores, so they prefetch one at a time).
    jxl_prefetch_running: usize,
    failed: HashSet<PathBuf>,
    /// Images whose decoded size is too large to prefetch (more than half the budget): they are
    /// decoded only when the user opens them.
    too_big_to_prefetch: HashSet<PathBuf>,
    /// Pixel bytes the running decodes are expected to produce (from their headers). Prefetch
    /// decodes wait while starting one would take this over the budget, so neighbours cannot
    /// pile up gigabytes of decoding at once.
    reserved_bytes: u64,
    tick: u64,
    shutdown: bool,
    /// Foreground decodes running, oldest first, with their tokens. A cancelled one may still be
    /// finishing on one worker while the newest runs on another.
    foreground_running: Vec<(PathBuf, CancelToken)>,
    /// Quick browsing: running foreground decodes are allowed to finish and are announced even
    /// if the user has already moved past them, so held keys show images as fast as they decode.
    /// Only one of them runs at a time (see [`State::foreground_may_start`]).
    quick: bool,
    /// Cached size of images decoded before (kept for the plan and the cache only), so
    /// prefetching knows which neighbours fit.
    sizes: HashMap<PathBuf, u64>,
    /// Remembered sizes that may no longer be cached or in the plan; pruned on the next request
    /// without scanning every remembered size.
    stale_sizes: HashSet<PathBuf>,
    /// Cached size of the last image decoded: the estimate for neighbours not decoded yet.
    typical_bytes: u64,
    /// The colour space of the monitor the pixels are shown on; `None` for sRGB.
    display: Option<Arc<DisplayProfile>>,
    /// Bumped whenever `display` changes: a decode started for an older profile is dropped, never
    /// cached or announced.
    display_generation: u64,
}

/// Snapshot for tests, benchmarks and diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stats {
    pub cached: usize,
    pub used_bytes: u64,
    pub queued: usize,
    pub in_flight: usize,
    /// Pixel bytes the running decodes are expected to produce.
    pub reserved_bytes: u64,
}

type Sink = Box<dyn Fn(PipelineEvent) + Send + Sync>;

struct Shared {
    registry: Arc<Registry>,
    config: PipelineConfig,
    state: Mutex<State>,
    wake: Condvar,
    sink: Sink,
}

pub struct Pipeline {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
}

impl State {
    /// Adds `path` to the cache and its indexes (replacing any existing entry for `path`).
    fn insert_cached(&mut self, path: PathBuf, decoded: Arc<Decoded>, bytes: u64, last_used: u64) {
        let in_plan = self.plan_rank.contains_key(&path);
        if let Some(old) = self.cache.remove(&path) {
            self.used_bytes -= old.bytes;
            if !in_plan {
                let removed = self.non_plan.remove(&old.last_used);
                debug_assert!(removed.is_some(), "non-plan entry missing from LRU index");
                self.non_plan_bytes -= old.bytes;
            }
        }
        if !in_plan {
            let prev = self.non_plan.insert(last_used, path.clone());
            debug_assert!(prev.is_none(), "duplicate LRU tick {last_used}");
            self.non_plan_bytes += bytes;
        }
        self.cache.insert(path, Entry { decoded, bytes, last_used });
        self.used_bytes += bytes;
    }

    /// Remembers the decoded size of `path`; marks it for pruning when it is neither cached nor
    /// in the plan (the next request drops it if it still is not).
    fn insert_size(&mut self, path: PathBuf, bytes: u64) {
        if self.cache.contains_key(&path) || self.plan_rank.contains_key(&path) {
            self.stale_sizes.remove(&path);
        } else {
            self.stale_sizes.insert(path.clone());
        }
        self.sizes.insert(path, bytes);
    }

    /// Drops remembered sizes that are neither cached nor in the plan, inspecting only paths
    /// that may have become stale since the previous request.
    fn prune_sizes(&mut self) {
        let State { sizes, cache, plan_rank, stale_sizes, .. } = self;
        for p in stale_sizes.drain() {
            if !cache.contains_key(&p) && !plan_rank.contains_key(&p) {
                sizes.remove(&p);
            }
        }
    }

    /// Removes `path` from the cache and its indexes, returning the evicted entry.
    fn remove_cached(&mut self, path: &Path) -> Option<Entry> {
        let e = self.cache.remove(path)?;
        self.used_bytes -= e.bytes;
        if !self.plan_rank.contains_key(path) {
            let removed = self.non_plan.remove(&e.last_used);
            debug_assert!(removed.is_some(), "non-plan entry missing from LRU index");
            self.non_plan_bytes -= e.bytes;
        }
        if self.sizes.contains_key(path) {
            self.stale_sizes.insert(path.to_path_buf());
        }
        Some(e)
    }

    /// Updates the LRU tick of a cached `path` and returns its pixels.
    fn touch_cached(&mut self, path: &Path, last_used: u64) -> Option<Arc<Decoded>> {
        let in_plan = self.plan_rank.contains_key(path);
        let e = self.cache.get_mut(path)?;
        let old_tick = e.last_used;
        e.last_used = last_used;
        let decoded = e.decoded.clone();
        if !in_plan {
            let removed = self.non_plan.remove(&old_tick);
            debug_assert!(removed.is_some(), "non-plan entry missing from LRU index");
            let prev = self.non_plan.insert(last_used, path.to_path_buf());
            debug_assert!(prev.is_none(), "duplicate LRU tick {last_used}");
        }
        Some(decoded)
    }

    /// Replaces `plan` and moves only the cache entries whose plan membership changed between
    /// the non-plan LRU index and the plan index, so a plan update is O(plan), not O(cache).
    fn set_plan(&mut self, plan: Vec<PathBuf>) {
        let mut rank = HashMap::with_capacity(plan.len());
        for (i, p) in plan.iter().enumerate() {
            rank.entry(p.clone()).or_insert(i);
        }
        let State { cache, non_plan, non_plan_bytes, plan_rank, sizes, stale_sizes, .. } = self;
        for p in plan_rank.keys() {
            if !rank.contains_key(p) {
                if let Some(e) = cache.get(p) {
                    let prev = non_plan.insert(e.last_used, p.clone());
                    debug_assert!(prev.is_none(), "entry leaving the plan already outside it");
                    *non_plan_bytes += e.bytes;
                } else if sizes.contains_key(p) {
                    stale_sizes.insert(p.clone());
                }
            }
        }
        for p in rank.keys() {
            if !plan_rank.contains_key(p)
                && let Some(e) = cache.get(p)
            {
                let removed = non_plan.remove(&e.last_used);
                debug_assert!(removed.is_some(), "entry entering the plan missing from LRU index");
                *non_plan_bytes -= e.bytes;
            }
        }
        *plan_rank = rank;
        self.plan = plan;
    }

    /// Drops every cached entry and its indexes, keeping the plan (a monitor colour change).
    fn clear_cache(&mut self) {
        self.cache.clear();
        self.used_bytes = 0;
        self.non_plan.clear();
        self.non_plan_bytes = 0;
        let State { sizes, stale_sizes, .. } = self;
        stale_sizes.clear();
        stale_sizes.extend(sizes.keys().cloned());
    }

    /// Evicts until `used_bytes <= budget`: least-recently-used entries outside the plan first,
    /// then plan entries from the far end. `keep` is never evicted.
    fn enforce_budget(&mut self, budget: u64, keep: Option<&Path>) {
        if self.used_bytes <= budget {
            return;
        }
        // Non-plan entries come from the LRU index oldest first: O(k log N) for k victims.
        while self.used_bytes > budget {
            let Some(tick) = self.non_plan.iter().find(|(_, p)| Some(p.as_path()) != keep).map(|(&t, _)| t) else {
                break;
            };
            let Some(path) = self.non_plan.remove(&tick) else { unreachable!() };
            let Some(e) = self.cache.remove(&path) else {
                debug_assert!(false, "non-plan LRU index out of sync with cache");
                continue;
            };
            debug_assert_eq!(e.last_used, tick);
            self.used_bytes -= e.bytes;
            self.non_plan_bytes -= e.bytes;
            if self.sizes.contains_key(&path) {
                self.stale_sizes.insert(path);
            }
        }
        if self.used_bytes <= budget {
            return;
        }
        // Then plan entries farthest-first; `keep` (the current image) is never evicted.
        for victim in self.plan.iter().rev() {
            if self.used_bytes <= budget {
                break;
            }
            if Some(victim.as_path()) == keep {
                continue;
            }
            if let Some(e) = self.cache.remove(victim) {
                self.used_bytes -= e.bytes;
                if self.sizes.contains_key(victim) {
                    self.stale_sizes.insert(victim.clone());
                }
            }
        }
    }

    /// Whether a queued foreground job may start now. Normally always. While quick browsing, only
    /// once no live (uncancelled) foreground decode is running: that decode is kept and shown when
    /// it ends, and the newest request starts right after it. Starting the next one beside it
    /// would split the CPU between images the user is flipping past and could show them out of
    /// order. A cancelled decode that is still finishing does not hold the next one back.
    fn foreground_may_start(&self) -> bool {
        !self.quick || self.foreground_running.iter().all(|(_, t)| t.is_cancelled())
    }

    /// Whether the image on screen still has a live foreground load queued or running. A prefetch
    /// of the current image that the user moved onto is that load too.
    fn foreground_live(&self) -> bool {
        !self.foreground.is_empty()
            || self.foreground_running.iter().any(|(_, t)| !t.is_cancelled())
            || self.plan.first().is_some_and(|p| self.running(p))
    }

    /// Expected cached size of `path`: known when it is cached or was decoded before, else the
    /// size of the last decode (0 before the first one: no limit yet).
    fn estimate(&self, path: &Path) -> u64 {
        self.cache.get(path).map(|e| e.bytes).or_else(|| self.sizes.get(path).copied()).unwrap_or(self.typical_bytes)
    }

    /// Whether a prefetched `path` of `bytes` can be kept within `budget` by evicting only
    /// images outside the plan or farther in it than `path` (never nearer ones, never the
    /// current image). Otherwise keeping it would push out an image the user reaches first,
    /// which would then be decoded again.
    fn has_room_for(&self, path: &Path, bytes: u64, budget: u64) -> bool {
        let Some(&pos) = self.plan_rank.get(path) else { return false };
        let replaced = self.cache.get(path).map_or(0, |e| e.bytes);
        // Every non-plan entry is evictable, plus plan entries strictly farther in it than
        // `path`. Both are found without walking the cache.
        let mut evictable = self.non_plan_bytes;
        for (p, &rank) in &self.plan_rank {
            if rank > pos
                && let Some(e) = self.cache.get(p)
            {
                evictable += e.bytes;
            }
        }
        (self.used_bytes - replaced).saturating_add(bytes) <= budget.saturating_add(evictable)
    }

    /// Whether a decode of `path` is running that will be announced (one cancelled when the user
    /// left the image will not be).
    fn running(&self, path: &Path) -> bool {
        self.in_flight.get(path).is_some_and(|t| !t.is_cancelled())
    }

    /// Records that the prefetch of `path` (token `cancel`, already out of `in_flight`) stopped
    /// at the size check because the image is too big to prefetch. If the user has moved onto
    /// it since, this job was its load (asking for it started none while this one ran live), so
    /// a foreground load is queued; returns whether one was. Not when this job had been
    /// cancelled: the user left the image first, and coming back to it started a load of its
    /// own (queued, running or even finished), which a second one would only repeat.
    fn too_big_to_prefetch(&mut self, path: PathBuf, cancel: &CancelToken) -> bool {
        let requeue = self.plan.first() == Some(&path)
            && !cancel.is_cancelled()
            && !self.running(&path)
            && !self.foreground.iter().any(|j| j.path == path);
        if requeue {
            self.foreground.push_back(Job::new(path.clone(), Kind::Foreground));
        }
        self.too_big_to_prefetch.insert(path);
        requeue
    }

    fn stats(&self) -> Stats {
        Stats {
            cached: self.cache.len(),
            used_bytes: self.used_bytes,
            queued: self.foreground.len() + self.background.len(),
            in_flight: self.in_flight.len(),
            reserved_bytes: self.reserved_bytes,
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // a worker panicking while holding the lock leaves consistent-enough state for a viewer
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn next_job(&self, kind: Kind) -> Option<(Job, CancelToken)> {
        let mut st = self.lock();
        loop {
            if st.shutdown {
                return None;
            }
            // A hold with no live foreground load and no deadline cannot wait for anything.
            if let Some(h) = &st.hold
                && h.deadline.is_none()
                && !st.foreground_live()
            {
                st.hold = None;
                self.wake.notify_all();
            }
            // A prefetch worker takes the image on screen first: the foreground worker may still
            // be finishing a decode the user has already left (decoders only stop between stages)
            let foreground = if st.foreground_may_start() { st.foreground.pop_front() } else { None };
            let job = match kind {
                Kind::Foreground => foreground,
                Kind::Prefetch => {
                    if foreground.is_some() {
                        foreground
                    } else if self.config.hold_prefetch.is_some() && st.hold.is_some() {
                        // JPEG XL on screen: no new neighbour decode while it loads or while the
                        // viewer holds prefetching back until its first frame is drawn.
                        if let Some(deadline) = st.hold.as_ref().and_then(|h| h.deadline)
                            && Instant::now() >= deadline
                        {
                            st.hold = None;
                            self.wake.notify_all();
                            continue;
                        }
                        None
                    } else {
                        // In a JPEG XL folder, prefetch one neighbour at a time (each decode uses
                        // all cores); other folders keep parallel prefetching as before.
                        let jxl_folder =
                            self.config.hold_prefetch.is_some() && st.plan.first().is_some_and(|p| is_jxl(p));
                        let front_jxl = st.background.front().is_some_and(|j| is_jxl(&j.path));
                        if jxl_folder && front_jxl && st.jxl_prefetch_running > 0 {
                            None
                        } else {
                            st.background.pop_front()
                        }
                    }
                }
            };
            if let Some(mut job) = job {
                job.display = st.display.clone();
                job.generation = st.display_generation;
                let token = CancelToken::new();
                st.in_flight.insert(job.path.clone(), token.clone());
                if job.kind == Kind::Foreground {
                    st.foreground_running.push((job.path.clone(), token.clone()));
                } else if is_jxl(&job.path) {
                    st.jxl_prefetch_running += 1;
                }
                return Some((job, token));
            }
            let timeout = if kind == Kind::Prefetch {
                st.hold.as_ref().and_then(|h| h.deadline).map(|d| d.saturating_duration_since(Instant::now()))
            } else {
                None
            };
            st = match timeout {
                Some(timeout) => self.wake.wait_timeout(st, timeout).unwrap_or_else(|e| e.into_inner()).0,
                None => self.wake.wait(st).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }

    /// Whether `path` is the image on screen now.
    fn is_current(&self, path: &Path) -> bool {
        self.lock().plan.first().is_some_and(|p| p == path)
    }

    /// Counts `bytes` as being decoded. A prefetch first waits until the other running decodes
    /// leave room for it in the budget (one always may run); the image on screen never waits,
    /// including a prefetch of an image the user has moved onto while it waited (the pipeline
    /// starts no second job for it, see [`Pipeline::request`]).
    fn reserve(&self, bytes: u64, job: &Job, cancel: &CancelToken) -> Result<u64, Error> {
        let mut st = self.lock();
        while job.kind == Kind::Prefetch
            && st.plan.first() != Some(&job.path)
            && st.reserved_bytes > 0
            && st.reserved_bytes.saturating_add(bytes) > self.config.budget_bytes
        {
            if cancel.is_cancelled() || st.shutdown {
                return Err(Error::Cancelled);
            }
            // cancellation does not signal the condvar; look again now and then
            st = self.wake.wait_timeout(st, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
        }
        st.reserved_bytes += bytes;
        Ok(bytes)
    }

    fn run(&self, job: Job, cancel: CancelToken) {
        let started = Instant::now();
        let kind = job.kind;
        let mut reserved = 0;
        // Decoders and archive readers run on untrusted files: a panic in one of them fails this
        // image, and the worker, its bookkeeping below and every later image carry on.
        let result = iv_core::panic::catch("image reader", || {
            let src = crate::archive::source_for_cancellable(&job.path, &cancel)?;
            let info = self.registry.probe(&src)?;
            let bytes = expected_bytes(&info);
            // what a quick preview's pixels are taken to be in
            let icc = info.icc_profile.clone();
            // a header read just before the file was written over is not announced
            cancel.check()?;
            // A prefetch of the image the user has meanwhile moved onto is that image's load:
            // asking for it started no second job. It is announced like a foreground load and
            // decoded whatever its size.
            let shown = |job: &Job| job.kind == Kind::Foreground || self.is_current(&job.path);
            // Animated GIF/WebP/APNG previews decode their first frame; a still image of those
            // formats has no preview to offer, so skip the call (and its header read) entirely.
            let anim_format = matches!(info.format, FormatId::Gif | FormatId::Webp | FormatId::Png);
            let wants_preview = !anim_format || info.frame_count != Some(1);
            let mut probed = false;
            if shown(&job) {
                (self.sink)(PipelineEvent::Probed { path: job.path.clone(), info: info.clone() });
                probed = true;
            } else if cached_bytes(&info) > self.config.budget_bytes / 2 {
                return Ok(None);
            }
            reserved = self.reserve(bytes, &job, &cancel)?;
            cancel.check()?;
            if shown(&job) {
                // it became the image on screen while waiting for room in the budget
                if !probed {
                    (self.sink)(PipelineEvent::Probed { path: job.path.clone(), info });
                }
                // a broken or missing preview is not an error: the decode follows
                if wants_preview && let Ok(Some(image)) = self.registry.preview(&src, PREVIEW_TARGET, &cancel) {
                    let image = to_display(image);
                    let image = match job.display.as_deref().filter(|t| !t.is_srgb()) {
                        Some(target) => image_to_display(image, icc.as_deref(), Some(target)),
                        // Animation frames are decoded in the file's own profile space; with no
                        // monitor profile they still need converting to sRGB, like the full decode.
                        None if anim_format => {
                            icc.as_deref().and_then(|icc| image_to_srgb(&image, icc).ok().flatten()).unwrap_or(image)
                        }
                        None => image,
                    };
                    (self.sink)(PipelineEvent::Preview { path: job.path.clone(), image });
                }
            }
            let decoded = self.registry.decode_for_display(&src, &cancel, job.display.as_deref())?;
            drop(src);
            cancel.check()?;
            Ok(Some(display_ready(decoded, job.display.as_deref())))
        });

        let mut requeued = false;
        let mut hold_changed = false;
        let jxl_prefetch = kind == Kind::Prefetch && is_jxl(&job.path);
        let event = {
            let mut st = self.lock();
            st.reserved_bytes -= reserved;
            // a newer job for the same path (asked for again after this one was cancelled) keeps
            // its entry
            if st.in_flight.get(&job.path).is_some_and(|t| t.same(&cancel)) {
                st.in_flight.remove(&job.path);
            }
            // the file was written while this decode ran: its pixels may be the old ones
            let result = match st.stale.iter().position(|t| t.same(&cancel)) {
                Some(i) => {
                    st.stale.swap_remove(i);
                    Err(Error::Cancelled)
                }
                // converted for the monitor the window was on before
                None if job.generation != st.display_generation => Err(Error::Cancelled),
                None => result,
            };
            // a quick-browse frame the user has already passed is still worth showing
            let quick_frame = job.kind == Kind::Foreground && st.quick;
            let is_current = st.plan.first() == Some(&job.path);
            match result {
                Ok(None) => {
                    requeued = st.too_big_to_prefetch(job.path, &cancel);
                    None
                }
                Ok(Some(decoded)) => {
                    let decoded = Arc::new(decoded);
                    let bytes = decoded.memory_size() as u64;
                    st.insert_size(job.path.clone(), bytes);
                    st.typical_bytes = bytes;
                    let keep = match job.kind {
                        Kind::Foreground => st.plan_rank.contains_key(&job.path) || quick_frame,
                        // a prefetch of the image on screen is kept like a foreground load
                        Kind::Prefetch => is_current || st.has_room_for(&job.path, bytes, self.config.budget_bytes),
                    };
                    if keep {
                        st.tick += 1;
                        let last_used = st.tick;
                        st.insert_cached(job.path.clone(), decoded.clone(), bytes, last_used);
                        let current = st.plan.first().cloned();
                        st.enforce_budget(self.config.budget_bytes, current.as_deref());
                    }
                    // The foreground result is in: hold prefetching for at most `hold_prefetch`
                    // while the viewer draws its first frame.
                    if is_current
                        && let Some(hold) = st.hold.as_mut().filter(|h| h.path == job.path && h.deadline.is_none())
                    {
                        hold.deadline = Some(Instant::now() + self.config.hold_prefetch.unwrap_or(Duration::ZERO));
                        hold_changed = true;
                    }
                    // a prefetch result nobody can keep is not worth announcing
                    (is_current || quick_frame || st.cache.contains_key(&job.path)).then(|| PipelineEvent::Ready {
                        path: job.path,
                        decoded,
                        elapsed: started.elapsed(),
                    })
                }
                Err(Error::Cancelled) => {
                    if is_current && st.hold.as_ref().is_some_and(|h| h.path == job.path) && !st.foreground_live() {
                        st.hold = None;
                        hold_changed = true;
                    }
                    None
                }
                Err(e) => {
                    if is_current && st.hold.as_ref().is_some_and(|h| h.path == job.path) {
                        st.hold = None;
                        hold_changed = true;
                    }
                    st.failed.insert(job.path.clone());
                    Some(PipelineEvent::Failed { path: job.path, error: e.to_string(), kind: FailureKind::of(&e) })
                }
            }
        };
        if let Some(e) = event {
            (self.sink)(e);
        }
        // A foreground decode holds its quick-browse slot until its result is announced: the
        // next image may start only now, so it can never be announced (or shown) before this one.
        if kind == Kind::Foreground || jxl_prefetch {
            let mut st = self.lock();
            if kind == Kind::Foreground
                && let Some(i) = st.foreground_running.iter().position(|(_, t)| t.same(&cancel))
            {
                st.foreground_running.remove(i);
            }
            if jxl_prefetch {
                st.jxl_prefetch_running = st.jxl_prefetch_running.saturating_sub(1);
            }
        }
        // freed budget lets a waiting prefetch start; a finished foreground decode lets the next
        // quick-browse image start; a finished JXL prefetch lets the next one start; a load queued
        // above needs a worker
        if reserved > 0 || kind == Kind::Foreground || requeued || hold_changed || jxl_prefetch {
            self.wake.notify_all();
        }
    }
}

/// Pixel memory a decode of `info` is expected to take while it runs: RGBA at the precision the
/// decoder produces (8, 16 or 32-bit float channels), every frame of a known animation counted.
fn expected_bytes(info: &ImageInfo) -> u64 {
    let pixel = match info.bits_per_channel {
        0..=8 => 4,
        9..=16 => 8,
        _ => 16,
    };
    frames_of(info).saturating_mul(pixel)
}

/// Pixel memory the cache keeps for `info`: 8-bit RGBA (see [`display_ready`]), plus 16-bit
/// gains for float images.
fn cached_bytes(info: &ImageInfo) -> u64 {
    let per_pixel = if info.bits_per_channel > 16 { 6 } else { 4 };
    frames_of(info).saturating_mul(per_pixel)
}

/// Pixels of every frame of `info` (one when the count is unknown).
fn frames_of(info: &ImageInfo) -> u64 {
    let frames = info.frame_count.unwrap_or(1).max(1) as u64;
    (info.width as u64).saturating_mul(info.height as u64).saturating_mul(frames)
}

/// Pixels per parallel work item when converting.
const CHUNK_PIXELS: usize = 64 * 1024;

/// `img` as 8-bit RGBA: shared as it is when it already is, else converted in parallel (float
/// pixels tone-mapped for an SDR screen, see [`ImageBuf::tone_curve`]).
fn to_display(img: ImageBuf) -> ImageBuf {
    to_display_hdr(img, false).0
}

/// [`to_display`], and with `gains` for a float image whose highlights were brought down, how
/// much (so an HDR screen can show them).
fn to_display_hdr(img: ImageBuf, gains: bool) -> (ImageBuf, Option<HdrGain>) {
    if img.format() == PixelFormat::Rgba8 {
        return (img, None);
    }
    let peak = img.highlight_peak();
    let curve = ToneCurve::new(peak, 1.0);
    let rgba = ImageBuf::with_samples::<u8>(img.width(), img.height(), PixelFormat::Rgba8, |out| {
        out.par_chunks_mut(CHUNK_PIXELS * 4)
            .enumerate()
            .for_each(|(i, chunk)| img.rgba8_into(i * CHUNK_PIXELS, chunk, &curve));
    })
    .expect("an 8-bit copy is smaller than the image");
    if !(gains && curve.compresses()) {
        return (rgba, None);
    }
    let mut data = vec![0u16; img.width() as usize * img.height() as usize];
    data.par_chunks_mut(CHUNK_PIXELS)
        .enumerate()
        .for_each(|(i, chunk)| img.gains_into(i * CHUNK_PIXELS, chunk, &curve));
    (rgba, HdrGain::new(img.width(), img.height(), peak, data).ok())
}

/// Whether every pixel of an RGBA8 image is fully opaque.
fn is_opaque(img: &ImageBuf) -> bool {
    debug_assert_eq!(img.format(), PixelFormat::Rgba8);
    img.data().par_chunks(CHUNK_PIXELS * 4).all(|c| c.as_chunks::<4>().0.iter().all(|p| p[3] == u8::MAX))
}

/// What the cache keeps of a decode: the pixels (every frame) as 8-bit RGBA, and `has_alpha`
/// cleared when no pixel of any frame is transparent. A decoder's own gains for 8-bit pixels (a
/// JPEG's gain map) are kept as they are; float pixels get theirs from the tone mapping. Float
/// pixels, which tone mapping brings to sRGB, are then converted to the monitor's colour space
/// `display` (the decode converted the others already).
fn display_ready(mut d: Decoded, display: Option<&DisplayProfile>) -> Decoded {
    let float = d.image.format() == PixelFormat::RgbaF32;
    let for_display = |img: ImageBuf| if float { image_to_display(img, None, display) } else { img };
    match &mut d.animation {
        Some(anim) => {
            for f in &mut anim.frames {
                f.image = for_display(to_display(f.image.clone()));
            }
            // the first frame is the still image: keep sharing it
            d.image = anim.frames[0].image.clone();
        }
        None if d.image.format() == PixelFormat::Rgba8 => {
            // gains only make sense over the pixels they were made for
            d.hdr = d.hdr.take().filter(|g| (g.width(), g.height()) == (d.image.width(), d.image.height()));
        }
        None => {
            let (image, hdr) = to_display_hdr(d.image.clone(), true);
            (d.image, d.hdr) = (for_display(image), hdr);
        }
    }
    if d.info.has_alpha {
        let opaque = match &d.animation {
            Some(anim) => anim.frames.iter().all(|f| is_opaque(&f.image)),
            None => is_opaque(&d.image),
        };
        d.info.has_alpha = !opaque;
    }
    d
}

impl Pipeline {
    /// Starts the workers. `sink` receives every event, on worker threads.
    pub fn new(
        registry: Arc<Registry>,
        config: PipelineConfig,
        sink: impl Fn(PipelineEvent) + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            registry,
            config: config.clone(),
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            sink: Box::new(sink),
        });
        let mut workers = Vec::new();
        let kinds =
            std::iter::once(Kind::Foreground).chain(std::iter::repeat_n(Kind::Prefetch, config.prefetch_workers));
        for (i, kind) in kinds.enumerate() {
            let shared = shared.clone();
            let name = if kind == Kind::Foreground { "decode-fg".to_string() } else { format!("decode-bg{i}") };
            workers.push(
                std::thread::Builder::new()
                    .name(name)
                    .spawn(move || {
                        while let Some((job, token)) = shared.next_job(kind) {
                            shared.run(job, token);
                        }
                    })
                    .expect("spawn decode worker"),
            );
        }
        Self { shared, workers }
    }

    /// Makes `current` the image on screen and `prefetch` (nearest first) its neighbours.
    ///
    /// Returns the decoded image immediately on a cache hit; otherwise a foreground load starts
    /// (unless a decode of that path is already running) and its result arrives as an event. A
    /// prefetch of `current` that is already running becomes its load: it stops waiting for room
    /// in the budget, sends `Probed` and `Preview` if it has not passed them yet, and ignores the
    /// size limit for prefetching. Work for images no longer in the plan is cancelled.
    pub fn request(&self, current: &Path, prefetch: &[PathBuf]) -> Option<Arc<Decoded>> {
        self.request_inner(current, prefetch, false)
    }

    /// Quick browsing (a navigation key is held): no prefetching, and the image being decoded is
    /// finished and announced instead of cancelled. One image decodes at a time and the newest
    /// request is decoded next, so the screen keeps up with the key at whatever pace decoding
    /// allows.
    pub fn request_quick(&self, current: &Path) -> Option<Arc<Decoded>> {
        self.request_inner(current, &[], true)
    }

    fn request_inner(&self, current: &Path, prefetch: &[PathBuf], quick: bool) -> Option<Arc<Decoded>> {
        let mut st = self.shared.lock();
        st.quick = quick;
        let mut plan = Vec::with_capacity(1 + prefetch.len());
        plan.push(current.to_path_buf());
        plan.extend(prefetch.iter().filter(|p| p.as_path() != current).cloned());
        st.set_plan(plan);

        // quick browsing keeps every running foreground decode: each is an image flipped past that
        // is shown when it ends (at most one of them is live, see `foreground_may_start`)
        for (path, token) in &st.in_flight {
            let kept = quick && st.foreground_running.iter().any(|(_, t)| t.same(token));
            if !st.plan_rank.contains_key(path) && !kept {
                token.cancel();
            }
        }
        st.foreground.clear();
        st.background.clear();

        st.tick += 1;
        let tick = st.tick;
        let hit = st.touch_cached(current, tick);
        // a decode of this image that was cancelled when the user left it will not be announced
        if hit.is_none() && !st.running(current) {
            // an explicit request retries a file that failed before
            st.failed.remove(current);
            st.foreground.push_back(Job::new(current.to_path_buf(), Kind::Foreground));
        }
        // remembered sizes are only needed for what may be asked for or evicted next
        st.prune_sizes();
        // neighbours nearest first, as far as they fit in the budget beside the current image:
        // one that does not fit would only be decoded to be thrown away (and decoded again on the
        // next step)
        let budget = self.shared.config.budget_bytes;
        let mut planned = st.estimate(current);
        let mut todo: Vec<PathBuf> = Vec::new();
        for p in &st.plan[1..] {
            if st.too_big_to_prefetch.contains(p) || st.failed.contains(p) {
                continue;
            }
            planned = planned.saturating_add(st.estimate(p));
            if planned > budget {
                break;
            }
            if !st.cache.contains_key(p) && !st.running(p) {
                todo.push(p.clone());
            }
        }
        st.background.extend(todo.into_iter().map(|path| Job::new(path, Kind::Prefetch)));
        st.enforce_budget(self.shared.config.budget_bytes, Some(current));
        // Hold prefetching back until the first frame is drawn (or the timeout) only for JPEG XL,
        // whose decode already uses all cores; other formats keep prefetching as before.
        st.hold = self
            .shared
            .config
            .hold_prefetch
            .filter(|_| !quick && hit.is_none() && is_jxl(current))
            .map(|_| Hold { path: current.to_path_buf(), deadline: None });
        drop(st);
        self.shared.wake.notify_all();
        hit
    }

    /// The viewer has drawn the first frame of the image on screen at `path`: prefetching may
    /// start. Ignored when `path` is not the current image or no hold is active.
    pub fn shown(&self, path: &Path) {
        let mut st = self.shared.lock();
        if st.plan.first().is_some_and(|p| p == path) && st.hold.as_ref().is_some_and(|h| h.path == path) {
            st.hold = None;
            drop(st);
            self.shared.wake.notify_all();
        }
    }

    /// Forgets everything known about `path`, e.g. after the file was saved over: its cached
    /// decode, and a decode of it still running (which may have read the old bytes) is cancelled
    /// and its result dropped, so the next request decodes the file anew.
    pub fn invalidate(&self, path: &Path) {
        let mut st = self.shared.lock();
        st.remove_cached(path);
        if let Some(token) = st.in_flight.remove(path) {
            token.cancel();
            st.stale.push(token);
        }
        st.failed.remove(path);
        st.too_big_to_prefetch.remove(path);
        st.sizes.remove(path);
        st.stale_sizes.remove(path);
    }

    /// Shows pixels in the colour space of the monitor described by `profile` (`None`, or an
    /// sRGB profile: sRGB). Returns whether that changed anything (compared by the profile's
    /// bytes): then every cached image is dropped (its pixels were converted for the old
    /// monitor), decodes running for the old one are cancelled and their results dropped, and
    /// the caller should request the image on screen again.
    pub fn set_display_profile(&self, profile: Option<Arc<DisplayProfile>>) -> bool {
        let profile = profile.filter(|p| !p.is_srgb());
        let mut st = self.shared.lock();
        if st.display.as_ref().map(|p| p.icc()) == profile.as_ref().map(|p| p.icc()) {
            return false;
        }
        st.display = profile;
        st.display_generation += 1;
        st.clear_cache();
        // a running decode for the old monitor no longer counts as the image's load: asking for
        // it again starts one for the new monitor (and the old one's result is dropped)
        for (_, token) in st.in_flight.drain() {
            token.cancel();
        }
        drop(st);
        self.shared.wake.notify_all();
        true
    }

    /// The monitor profile pixels are converted to (`None`: sRGB).
    pub fn display_profile(&self) -> Option<Arc<DisplayProfile>> {
        self.shared.lock().display.clone()
    }

    pub fn cached(&self, path: &Path) -> Option<Arc<Decoded>> {
        self.shared.lock().cache.get(path).map(|e| e.decoded.clone())
    }

    pub fn stats(&self) -> Stats {
        self.shared.lock().stats()
    }

    /// Paths currently held in the cache.
    pub fn cached_paths(&self) -> Vec<PathBuf> {
        self.shared.lock().cache.keys().cloned().collect()
    }

    pub fn budget_bytes(&self) -> u64 {
        self.shared.config.budget_bytes
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        {
            let mut st = self.shared.lock();
            st.shutdown = true;
            for token in st.in_flight.values() {
                token.cancel();
            }
        }
        self.shared.wake.notify_all();
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

#[cfg(test)]
mod too_big_tests {
    use super::*;

    fn on_screen(path: &Path) -> State {
        let mut st = State::default();
        st.set_plan(vec![path.to_path_buf()]);
        st
    }

    fn queued(st: &State) -> usize {
        st.foreground.len()
    }

    #[test]
    fn a_live_prefetch_the_user_moved_onto_becomes_its_load() {
        let big = Path::new("big.png");
        let mut st = on_screen(big);
        assert!(st.too_big_to_prefetch(big.into(), &CancelToken::new()));
        assert_eq!(queued(&st), 1);
        assert!(st.too_big_to_prefetch.contains(big));
        // another late result for it adds nothing
        assert!(!st.too_big_to_prefetch(big.into(), &CancelToken::new()));
        assert_eq!(queued(&st), 1);
    }

    #[test]
    fn a_prefetch_not_on_screen_is_only_remembered() {
        let big = Path::new("big.png");
        let mut st = on_screen(Path::new("other.png"));
        assert!(!st.too_big_to_prefetch(big.into(), &CancelToken::new()));
        assert_eq!(queued(&st), 0);
        assert!(st.too_big_to_prefetch.contains(big));
    }

    /// The prefetch was cancelled (the user left the image) after its last cancellation check
    /// and came back with `Ok(None)` after the user had returned: coming back already started a
    /// load, which a second one would repeat.
    #[test]
    fn a_cancelled_prefetch_does_not_load_the_image_again() {
        let big = Path::new("big.png");
        let late = CancelToken::new();
        late.cancel();

        // the load the return started is running on another worker
        let mut st = on_screen(big);
        st.in_flight.insert(big.into(), CancelToken::new());
        assert!(!st.too_big_to_prefetch(big.into(), &late));
        assert_eq!(queued(&st), 0);

        // it has already finished (say it failed fast): nothing is running or queued
        let mut st = on_screen(big);
        assert!(!st.too_big_to_prefetch(big.into(), &late));
        assert_eq!(queued(&st), 0);
    }

    #[test]
    fn a_live_load_already_running_is_not_doubled() {
        let big = Path::new("big.png");
        let mut st = on_screen(big);
        st.in_flight.insert(big.into(), CancelToken::new());
        assert!(!st.too_big_to_prefetch(big.into(), &CancelToken::new()));
        assert_eq!(queued(&st), 0);
    }
}

#[cfg(test)]
mod failure_kind_tests {
    use super::*;

    #[test]
    fn errors_map_to_kinds() {
        assert_eq!(FailureKind::of(&Error::UnsupportedFormat), FailureKind::Unsupported);
        let big = Error::TooLarge { width: 70000, height: 70000, bytes: 1 << 40 };
        assert_eq!(FailureKind::of(&big), FailureKind::TooLarge { width: 70000, height: 70000 });
        let gone = Error::Io(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert_eq!(FailureKind::of(&gone), FailureKind::NotFound);
        let heif = Error::CodecMissing { format: FormatId::Heif };
        assert_eq!(FailureKind::of(&heif), FailureKind::CodecMissing { format: FormatId::Heif });
        assert_eq!(FailureKind::of(&Error::decode("x", "bad huffman table")), FailureKind::Other);
    }
}

#[cfg(test)]
mod cache_index_tests {
    use super::*;

    fn decoded() -> Arc<Decoded> {
        let image = ImageBuf::new(1, 1, PixelFormat::Rgba8, vec![0; 4]).unwrap();
        let info = ImageInfo {
            format: FormatId::Png,
            codec: "test",
            width: 1,
            height: 1,
            frame_count: Some(1),
            has_alpha: false,
            bits_per_channel: 8,
            orientation: iv_core::Orientation::Normal,
            icc_profile: None,
            exif: None,
        };
        Arc::new(Decoded::still(info, image))
    }

    fn check_invariants(st: &State) {
        let mut rank = HashMap::new();
        for (i, p) in st.plan.iter().enumerate() {
            rank.entry(p.clone()).or_insert(i);
        }
        assert_eq!(st.plan_rank, rank, "plan_rank must hold first positions");
        let mut non_plan = BTreeMap::new();
        let mut ticks = HashSet::new();
        let mut total = 0u64;
        for (p, e) in &st.cache {
            total += e.bytes;
            assert!(ticks.insert(e.last_used), "duplicate last_used tick {}", e.last_used);
            if !st.plan_rank.contains_key(p) {
                non_plan.insert(e.last_used, p.clone());
            }
        }
        assert_eq!(st.non_plan, non_plan, "non_plan index out of sync");
        assert_eq!(st.non_plan_bytes, non_plan.values().map(|p| st.cache[p].bytes).sum::<u64>());
        assert_eq!(st.used_bytes, total);
        for p in st.sizes.keys() {
            if !st.cache.contains_key(p) && !st.plan_rank.contains_key(p) {
                assert!(st.stale_sizes.contains(p), "unpruned stale size {p:?} is not tracked");
            }
        }
        assert!(st.stale_sizes.iter().all(|p| st.sizes.contains_key(p)));
    }

    fn insert_all(st: &mut State, entries: &[(&str, u64, u64)]) {
        let decoded = decoded();
        for &(name, bytes, tick) in entries {
            st.insert_cached(PathBuf::from(name), decoded.clone(), bytes, tick);
        }
    }

    #[test]
    fn enforce_budget_evicts_non_plan_lru_first_then_plan_farthest() {
        for (budget, expect) in [
            (45u64, vec!["a", "b", "c", "d"]),
            (35u64, vec!["a", "b", "c"]),
            (20u64, vec!["a", "b"]),
            (5u64, vec!["a"]),
        ] {
            let mut st = State::default();
            st.set_plan(["a", "b", "c", "d"].iter().map(PathBuf::from).collect());
            insert_all(
                &mut st,
                &[("a", 10, 100), ("b", 10, 5), ("c", 10, 6), ("d", 10, 7), ("x", 10, 1), ("y", 10, 2), ("z", 10, 3)],
            );
            st.enforce_budget(budget, Some(Path::new("a")));
            check_invariants(&st);
            let mut remaining: Vec<String> = st.cache.keys().map(|p| p.to_string_lossy().into_owned()).collect();
            remaining.sort();
            let expect: Vec<String> = expect.iter().map(|s| s.to_string()).collect();
            assert_eq!(remaining, expect, "budget {budget}");
            assert!(st.cache.contains_key(Path::new("a")), "keep is never evicted");
            assert!(st.used_bytes <= budget.max(10), "budget {budget}: {}", st.used_bytes);
        }
    }

    #[test]
    fn oversized_current_image_is_kept_when_over_budget() {
        let decoded = decoded();
        let current = PathBuf::from("current");
        let old = PathBuf::from("old");
        let mut st = State::default();
        st.set_plan(vec![current.clone()]);
        st.insert_cached(current.clone(), decoded.clone(), 70 * 1024 * 1024, 2);
        st.insert_cached(old.clone(), decoded, 1024 * 1024, 1);
        st.insert_size(current.clone(), 70 * 1024 * 1024);
        st.insert_size(old.clone(), 1024 * 1024);
        st.enforce_budget(64 * 1024 * 1024, Some(current.as_path()));
        check_invariants(&st);
        assert!(st.cache.contains_key(&current), "an image larger than the budget stays while current");
        assert!(!st.cache.contains_key(&old), "the non-plan entry is evicted first");
        assert_eq!(st.used_bytes, 70 * 1024 * 1024);
        // Calling it again is a no-op that still never drops the current image.
        st.enforce_budget(64 * 1024 * 1024, Some(current.as_path()));
        assert!(st.cache.contains_key(&current));
        check_invariants(&st);
    }

    #[test]
    fn empty_plan_has_no_room_and_evicts_oldest_lru_first() {
        let mut st = State::default();
        insert_all(&mut st, &[("p1", 10, 1), ("p2", 10, 2), ("p3", 10, 3), ("p4", 10, 4), ("p5", 10, 5)]);
        assert!(!st.has_room_for(Path::new("p1"), 10, u64::MAX), "no plan entry can be previewed");
        st.enforce_budget(25, None);
        check_invariants(&st);
        let remaining: HashSet<PathBuf> = st.cache.keys().cloned().collect();
        assert_eq!(remaining, ["p4", "p5"].iter().map(PathBuf::from).collect::<HashSet<_>>());
        assert_eq!(st.used_bytes, 20);
        assert_eq!(st.non_plan_bytes, 20);
        assert!(st.plan_rank.is_empty());
    }

    #[test]
    fn duplicate_plan_paths_use_first_position_and_evict_farthest_first() {
        let mut st = State::default();
        st.set_plan(["a", "b", "a", "c", "b"].iter().map(PathBuf::from).collect());
        insert_all(&mut st, &[("a", 10, 1), ("b", 20, 2), ("c", 30, 3), ("d", 40, 4)]);
        check_invariants(&st);
        assert_eq!(st.plan_rank.get(Path::new("a")), Some(&0));
        assert_eq!(st.plan_rank.get(Path::new("b")), Some(&1));
        assert_eq!(st.plan_rank.get(Path::new("c")), Some(&3));
        // pos(b)=1: d (non-plan 40) + c (rank 3 > 1, 30) are evictable; a (rank 0) is not.
        assert!(st.has_room_for(Path::new("b"), 5, 15));
        assert!(!st.has_room_for(Path::new("b"), 5, 10));
        assert!(!st.has_room_for(Path::new("d"), 5, u64::MAX), "outside the plan");
        // keep a: evict d (outside), then b from the far duplicate end.
        st.enforce_budget(50, Some(Path::new("a")));
        check_invariants(&st);
        let remaining: HashSet<PathBuf> = st.cache.keys().cloned().collect();
        assert_eq!(remaining, ["a", "c"].iter().map(PathBuf::from).collect::<HashSet<_>>());
        assert_eq!(st.used_bytes, 40);
    }

    #[test]
    fn cache_hit_updates_lru_tick_and_later_eviction_respects_it() {
        let mut st = State::default();
        st.set_plan(["a", "b"].iter().map(PathBuf::from).collect());
        insert_all(&mut st, &[("a", 10, 1), ("b", 10, 2), ("c", 10, 3)]);
        assert!(st.touch_cached(Path::new("a"), 4).is_some());
        assert_eq!(st.cache[Path::new("a")].last_used, 4);
        check_invariants(&st);
        // a leaves the plan: it becomes a non-plan candidate with its refreshed tick 4, so c
        // (tick 3) is now the least-recently-used non-plan entry.
        st.set_plan(vec![PathBuf::from("b")]);
        check_invariants(&st);
        st.enforce_budget(20, Some(Path::new("b")));
        check_invariants(&st);
        let remaining: HashSet<PathBuf> = st.cache.keys().cloned().collect();
        assert_eq!(remaining, ["a", "b"].iter().map(PathBuf::from).collect::<HashSet<_>>());
        assert_eq!(st.used_bytes, 20);
        // Touching a non-plan entry keeps the LRU index ordered by its new tick.
        st.set_plan(vec![PathBuf::from("b"), PathBuf::from("d")]);
        insert_all(&mut st, &[("c", 10, 6), ("d", 10, 7)]);
        check_invariants(&st);
        assert!(st.touch_cached(Path::new("a"), 8).is_some());
        check_invariants(&st);
        st.enforce_budget(30, Some(Path::new("b")));
        check_invariants(&st);
        assert!(st.cache.contains_key(Path::new("a")), "recently touched a stays over older c");
        assert!(!st.cache.contains_key(Path::new("c")));
        assert_eq!(st.used_bytes, 30);
    }

    #[test]
    fn tight_64_mib_budget_evicts_back_to_back_without_scanning_all_entries() {
        let decoded = decoded();
        let bytes = 16_384u64;
        let n = 4096usize;
        assert_eq!(n as u64 * bytes, 64 * 1024 * 1024);
        let mut st = State::default();
        st.set_plan((0..65).map(|i| PathBuf::from(format!("img{i}"))).collect());
        for i in 0..n {
            st.insert_cached(PathBuf::from(format!("img{i}")), decoded.clone(), bytes, i as u64 + 1);
        }
        let budget = n as u64 * bytes - 3 * bytes;
        st.enforce_budget(budget, Some(Path::new("img0")));
        check_invariants(&st);
        assert_eq!(st.used_bytes, budget);
        assert_eq!(st.cache.len(), n - 3);
        for i in 0..65 {
            assert!(st.cache.contains_key(Path::new(&format!("img{i}"))), "plan entry img{i} kept");
        }
        // Back-to-back eviction: another insert forces exactly one more non-plan eviction.
        st.insert_cached(PathBuf::from("new"), decoded, bytes, (n + 1) as u64);
        st.enforce_budget(budget, Some(Path::new("img0")));
        check_invariants(&st);
        assert_eq!(st.used_bytes, budget);
        assert_eq!(st.cache.len(), n - 3);
    }

    #[test]
    fn plan_updates_move_only_changed_memberships() {
        let mut st = State::default();
        st.set_plan(["a", "b"].iter().map(PathBuf::from).collect());
        insert_all(&mut st, &[("a", 10, 1), ("b", 20, 2), ("c", 30, 3), ("d", 40, 4)]);
        check_invariants(&st);
        assert_eq!(st.non_plan_bytes, 70);
        st.set_plan(["b", "c"].iter().map(PathBuf::from).collect());
        check_invariants(&st);
        assert_eq!(st.non_plan_bytes, 50);
        st.set_plan(Vec::new());
        check_invariants(&st);
        assert_eq!(st.non_plan_bytes, 100);
        st.set_plan(vec![PathBuf::from("d")]);
        check_invariants(&st);
        assert_eq!(st.non_plan_bytes, 60);
        assert!(st.plan_rank.contains_key(Path::new("d")));
        assert!(!st.non_plan.values().any(|p| p.as_path() == Path::new("d")));
    }

    #[derive(Default)]
    struct Oracle {
        cache: HashMap<PathBuf, OEntry>,
        used: u64,
        plan: Vec<PathBuf>,
        sizes: HashMap<PathBuf, u64>,
    }

    struct OEntry {
        bytes: u64,
        last_used: u64,
    }

    impl Oracle {
        fn insert_cached(&mut self, path: PathBuf, bytes: u64, last_used: u64) {
            if let Some(old) = self.cache.insert(path, OEntry { bytes, last_used }) {
                self.used -= old.bytes;
            }
            self.used += bytes;
        }

        fn insert_size(&mut self, path: PathBuf, bytes: u64) {
            self.sizes.insert(path, bytes);
        }

        fn remove_cached(&mut self, path: &Path) {
            if let Some(e) = self.cache.remove(path) {
                self.used -= e.bytes;
            }
        }

        fn touch_cached(&mut self, path: &Path, last_used: u64) {
            if let Some(e) = self.cache.get_mut(path) {
                e.last_used = last_used;
            }
        }

        fn set_plan(&mut self, plan: Vec<PathBuf>) {
            self.plan = plan;
        }

        fn prune_sizes(&mut self) {
            self.sizes.retain(|p, _| self.cache.contains_key(p) || self.plan.contains(p));
        }

        fn clear_cache(&mut self) {
            self.cache.clear();
            self.used = 0;
        }

        // The original O(cache x plan) algorithms, kept verbatim as the equivalence oracle.
        fn enforce_budget(&mut self, budget: u64, keep: Option<&Path>) {
            if self.used <= budget {
                return;
            }
            let mut outside: Vec<(u64, PathBuf)> = self
                .cache
                .iter()
                .filter(|(p, _)| !self.plan.contains(p) && Some(p.as_path()) != keep)
                .map(|(p, e)| (e.last_used, p.clone()))
                .collect();
            outside.sort();
            let far_plan: Vec<PathBuf> = self
                .plan
                .iter()
                .rev()
                .filter(|p| self.cache.contains_key(*p) && Some(p.as_path()) != keep)
                .cloned()
                .collect();
            for victim in outside.into_iter().map(|(_, p)| p).chain(far_plan) {
                if self.used <= budget {
                    break;
                }
                if let Some(e) = self.cache.remove(&victim) {
                    self.used -= e.bytes;
                }
            }
        }

        fn has_room_for(&self, path: &Path, bytes: u64, budget: u64) -> bool {
            let Some(pos) = self.plan.iter().position(|p| p == path) else { return false };
            let replaced = self.cache.get(path).map_or(0, |e| e.bytes);
            let evictable: u64 = self
                .cache
                .iter()
                .filter(|(p, _)| p.as_path() != path)
                .filter(|(p, _)| self.plan.iter().position(|q| q == *p).is_none_or(|q| q > pos))
                .map(|(_, e)| e.bytes)
                .sum();
            (self.used - replaced).saturating_add(bytes) <= budget.saturating_add(evictable)
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn compare(st: &State, oracle: &Oracle, ctx: &str) {
        check_invariants(st);
        assert_eq!(st.cache.len(), oracle.cache.len(), "cache len {ctx}");
        for (p, oe) in &oracle.cache {
            let e = st.cache.get(p).unwrap_or_else(|| panic!("cache missing {p:?} {ctx}"));
            assert_eq!(e.bytes, oe.bytes, "bytes {p:?} {ctx}");
            assert_eq!(e.last_used, oe.last_used, "last_used {p:?} {ctx}");
        }
        for p in st.cache.keys() {
            assert!(oracle.cache.contains_key(p), "unexpected cache entry {p:?} {ctx}");
        }
        assert_eq!(st.used_bytes, oracle.used, "used_bytes {ctx}");
        assert_eq!(st.plan, oracle.plan, "plan {ctx}");
        assert_eq!(st.sizes, oracle.sizes, "sizes {ctx}");
    }

    fn pick<T: Copy>(rng: &mut Rng, choices: &[T]) -> T {
        choices[rng.below(choices.len())]
    }

    fn pick_path(rng: &mut Rng, paths: &[PathBuf]) -> PathBuf {
        paths[rng.below(paths.len())].clone()
    }

    fn pick_plan(rng: &mut Rng, paths: &[PathBuf]) -> Vec<PathBuf> {
        let len = rng.below(9);
        (0..len).map(|_| pick_path(rng, paths)).collect()
    }

    #[test]
    fn randomized_operations_match_the_reference_algorithm_exactly() {
        let paths: Vec<PathBuf> = (0..12).map(|i| PathBuf::from(format!("p{i}"))).collect();
        let bytes_choices = [1u64, 2, 7, 64, 1000, 100_000];
        let budgets = [0u64, 1, 10, 100, 1000, 5000, 50_000, u64::MAX / 2];
        let decoded = decoded();
        for seed in [0x9E37_79B9_7F4A_7C15u64, 0x1234_5678_9ABC_DEF1, 0x0BAD_5EED_CAFE_BEEF] {
            let mut rng = Rng(seed);
            let mut st = State::default();
            let mut oracle = Oracle::default();
            let mut tick = 0u64;
            for step in 0..800 {
                let op = rng.below(10);
                let ctx = format!("seed {seed:#x} step {step} op {op}");
                let random_path = pick_path(&mut rng, &paths);
                let random_bytes = pick(&mut rng, &bytes_choices);
                let random_budget = pick(&mut rng, &budgets);
                match op {
                    0 => {
                        let plan = pick_plan(&mut rng, &paths);
                        st.set_plan(plan.clone());
                        oracle.set_plan(plan);
                    }
                    1 => {
                        // A decode result that is kept: sizes and cache are updated.
                        tick += 1;
                        st.tick = tick;
                        st.insert_size(random_path.clone(), random_bytes);
                        oracle.insert_size(random_path.clone(), random_bytes);
                        st.insert_cached(random_path.clone(), decoded.clone(), random_bytes, tick);
                        oracle.insert_cached(random_path, random_bytes, tick);
                    }
                    2 => {
                        // A decode result that is dropped: only its remembered size is kept.
                        st.insert_size(random_path.clone(), random_bytes);
                        oracle.insert_size(random_path, random_bytes);
                    }
                    3 => {
                        tick += 1;
                        st.tick = tick;
                        let was_cached = oracle.cache.contains_key(&random_path);
                        let hit = st.touch_cached(&random_path, tick);
                        oracle.touch_cached(&random_path, tick);
                        assert_eq!(hit.is_some(), was_cached, "touch hit {ctx}");
                    }
                    4 => {
                        st.remove_cached(&random_path);
                        st.sizes.remove(&random_path);
                        st.stale_sizes.remove(&random_path);
                        oracle.remove_cached(&random_path);
                        oracle.sizes.remove(&random_path);
                    }
                    5 => {
                        st.clear_cache();
                        oracle.clear_cache();
                    }
                    6 => {
                        let keep = match rng.below(3) {
                            0 => oracle.plan.first().cloned(),
                            1 => Some(random_path.clone()),
                            _ => None,
                        };
                        st.enforce_budget(random_budget, keep.as_deref());
                        oracle.enforce_budget(random_budget, keep.as_deref());
                    }
                    7 => {
                        let target = if !oracle.plan.is_empty() && rng.below(2) == 0 {
                            oracle.plan[rng.below(oracle.plan.len())].clone()
                        } else {
                            random_path.clone()
                        };
                        let q_budget = pick(&mut rng, &budgets);
                        let got = st.has_room_for(&target, random_bytes, q_budget);
                        let want = oracle.has_room_for(&target, random_bytes, q_budget);
                        assert_eq!(got, want, "has_room_for {target:?} {ctx}");
                    }
                    8 => {
                        st.prune_sizes();
                        oracle.prune_sizes();
                    }
                    _ => {
                        // A normal navigation: new plan, current-image hit, size pruning, eviction.
                        let plan = pick_plan(&mut rng, &paths);
                        st.set_plan(plan.clone());
                        oracle.set_plan(plan.clone());
                        if let Some(cur) = plan.first() {
                            tick += 1;
                            st.tick = tick;
                            let was_cached = oracle.cache.contains_key(cur);
                            let hit = st.touch_cached(cur, tick);
                            oracle.touch_cached(cur, tick);
                            assert_eq!(hit.is_some(), was_cached, "navigation hit {ctx}");
                        }
                        st.prune_sizes();
                        oracle.prune_sizes();
                        let keep = plan.first().cloned();
                        st.enforce_budget(random_budget, keep.as_deref());
                        oracle.enforce_budget(random_budget, keep.as_deref());
                    }
                }
                compare(&st, &oracle, &ctx);
            }
        }
    }
}

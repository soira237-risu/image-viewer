//! Batch conversion: many files through [`export`], a few at a time, reporting each one as it
//! finishes. One engine for `iv convert` and the viewer's batch window.
//!
//! The work is planned first ([`list`], [`items`]): which files, and where each one goes. Then
//! [`run`] converts them on `jobs` threads of its own, so at most that many images are in memory
//! at once, and stops handing out files once its [`CancelToken`] is cancelled (files already
//! being converted finish: an output is always a whole file or absent).

use std::collections::{HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use iv_codec::Registry;
use iv_codec::encode::{EncodeOptions, Encoders};
use iv_core::{CancelToken, FormatId};
use iv_ops::{Geometry, Op};

use crate::archive;
use crate::export::{ExportOutcome, ExportRequest, export, with_extension};
use crate::natord::NaturalKey;

/// What to convert and how.
#[derive(Clone, Debug)]
pub struct BatchPlan {
    /// Files, folders (walked for files whose extension names an image format) and archives
    /// (standing for the images inside them).
    pub inputs: Vec<PathBuf>,
    /// Walk the folders' subfolders too.
    pub recursive: bool,
    /// Where the outputs go; `None`: next to each source.
    pub out_dir: Option<PathBuf>,
    /// Under `out_dir`, keep each file's path below the folder (or archive) it was found in,
    /// instead of putting every output directly into `out_dir`.
    pub keep_tree: bool,
    pub format: FormatId,
    pub options: EncodeOptions,
    /// Edits applied to every file (rotations, flips).
    pub ops: Vec<Op>,
    /// Images whose longer side is above this are scaled down to it.
    pub max_side: Option<u32>,
    pub keep_metadata: bool,
    /// Replace outputs that already exist (else they are skipped, so a stopped run can be
    /// started again and goes on where it was).
    pub overwrite: bool,
    /// Files converted at the same time; 0: one per processor.
    pub jobs: usize,
}

/// An image found for conversion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub path: PathBuf,
    /// Its path below the input it came from: the file name for a file named directly, the path
    /// under the folder for a walked one, `<archive name>/<entry>` for an archive's page.
    pub rel: PathBuf,
    /// The file's size in bytes, as the folder listing gives it; `None` for an archive's page
    /// and a file that is not there.
    pub len: Option<u64>,
}

/// The images of some inputs, and the inputs that could not be read.
#[derive(Clone, Debug, Default)]
pub struct Listing {
    pub found: Vec<Found>,
    pub errors: Vec<(PathBuf, String)>,
}

/// One file's conversion: where it comes from and where it goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub source: PathBuf,
    pub dest: PathBuf,
}

/// Why a file was not converted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// An earlier file of the run writes the same output (`photo.jpg` and `photo.png` both
    /// becoming `photo.webp`): only the first is converted, so none is lost or mixed.
    SameOutput { other: PathBuf },
    /// A page inside an archive has no folder of its own to be written next to.
    NeedsOutputFolder,
    /// Reading, decoding, encoding or writing failed.
    Error(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::SameOutput { other } => write!(f, "same output as {}", other.display()),
            Failure::NeedsOutputFolder => f.write_str("inside an archive: an output folder is needed"),
            Failure::Error(e) => f.write_str(e),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemOutcome {
    Converted(ExportOutcome),
    /// The output exists and the plan does not overwrite.
    Skipped,
    Failed(Failure),
}

#[derive(Clone, Debug)]
pub enum BatchEvent {
    /// The inputs are listed: these files will be gone through, in this order (an
    /// [`BatchEvent::Item`]'s `index` is a place in it).
    Listed { files: Vec<Found> },
    /// An input (a folder, an archive) could not be read; its files are not in the total.
    ListFailed { path: PathBuf, error: String },
    /// File `index` (in listing order) is done; files finish in any order.
    Item { index: usize, item: Item, outcome: ItemOutcome, elapsed: Duration },
}

/// How a run ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub total: usize,
    pub converted: usize,
    pub skipped: usize,
    /// Files that failed, and inputs that could not be listed.
    pub failed: usize,
    /// Files never started because the run was cancelled.
    pub not_started: usize,
    pub elapsed: Duration,
}

/// `path` as a key that is the same for every spelling of one file, without touching the disk:
/// absolute, `.` and `..` resolved, and on Windows (where `A.webp` and `a.webp` are one file)
/// in lower case with one kind of separator.
fn key(path: &Path) -> String {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_string_lossy();
    if cfg!(windows) { s.to_lowercase().replace('/', "\\") } else { s.into_owned() }
}

/// Whether `path` is `dir` or lies below it.
fn is_within(path: &Path, dir: &Path) -> bool {
    let (p, d) = (key(path), key(dir));
    let d = d.trim_end_matches(std::path::MAIN_SEPARATOR);
    p == d || p.strip_prefix(d).is_some_and(|rest| rest.starts_with(std::path::MAIN_SEPARATOR))
}

fn walk(root: &Path, dir: &Path, recursive: bool, exclude: Option<&Path>, out: &mut Listing) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            out.errors.push((dir.to_path_buf(), e.to_string()));
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => {
                // the output folder inside the input folder holds results, not sources
                if recursive && !exclude.is_some_and(|x| is_within(&path, x)) {
                    walk(root, &path, recursive, exclude, out);
                }
            }
            Ok(t) if t.is_file() => {
                let known = path.extension().and_then(|e| e.to_str()).and_then(FormatId::from_extension).is_some();
                if known {
                    let rel = path.strip_prefix(root).map_or_else(|_| file_name(&path), Path::to_path_buf);
                    // comes with the directory entry on Windows: no extra call per file
                    let len = entry.metadata().ok().map(|m| m.len());
                    out.found.push(Found { path, rel, len });
                }
            }
            _ => {}
        }
    }
}

fn file_name(path: &Path) -> PathBuf {
    path.file_name().map(PathBuf::from).unwrap_or_default()
}

/// Expands `inputs`: files are kept as given, folders are walked (`recursive`: with their
/// subfolders, leaving out `exclude` and what is below it when it lies inside the folder) for
/// files whose extension names a known image format, and archives named explicitly expand to
/// their images. The result is in natural order without duplicates.
pub fn list(inputs: &[PathBuf], recursive: bool, exclude: Option<&Path>) -> Listing {
    let mut out = Listing::default();
    for input in inputs {
        if input.is_dir() {
            // an output folder that is the input folder or holds it leaves nothing to walk: only
            // one strictly inside it is left out
            let exclude = exclude.filter(|x| is_within(x, input) && !is_within(input, x));
            walk(input, input, recursive, exclude, &mut out);
        } else if archive::is_archive(input) {
            // a reader crashing on a malformed archive fails that archive, not the listing
            match iv_core::panic::catch("archive reader", || archive::list_images(input)) {
                Ok(pages) => {
                    let name = PathBuf::from(input.file_stem().unwrap_or_default());
                    out.found.extend(pages.into_iter().map(|path| {
                        let rel = path.strip_prefix(input).map_or_else(|_| file_name(&path), |r| name.join(r));
                        Found { path, rel, len: None }
                    }));
                }
                Err(e) => out.errors.push((input.clone(), e.to_string())),
            }
        } else {
            let len = std::fs::metadata(input).ok().map(|m| m.len());
            out.found.push(Found { path: input.clone(), rel: file_name(input), len });
        }
    }
    out.found.sort_by_cached_key(|a| NaturalKey::new(&a.path.to_string_lossy()));
    out.found.dedup_by(|a, b| a.path == b.path);
    out
}

/// `rel` with nothing that could lead out of the folder it is joined to: only its normal
/// components (no root, no drive, no `..`).
fn contained(rel: &Path) -> PathBuf {
    rel.components().filter(|c| matches!(c, Component::Normal(_))).collect()
}

/// Where `found` goes under `plan`.
pub fn destination(found: &Found, plan: &BatchPlan) -> PathBuf {
    match &plan.out_dir {
        Some(dir) if plan.keep_tree => with_extension(&dir.join(contained(&found.rel)), plan.format),
        Some(dir) => with_extension(&dir.join(found.path.file_name().unwrap_or_default()), plan.format),
        None => with_extension(&found.path, plan.format),
    }
}

/// For each output path, the index of an earlier item that writes the same file, else `None`.
fn earlier_with_same_dest(items: &[Item]) -> Vec<Option<usize>> {
    let mut first: HashMap<String, usize> = HashMap::new();
    items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let k = key(&item.dest);
            first.get(&k).copied().or_else(|| {
                first.insert(k, i);
                None
            })
        })
        .collect()
}

/// What happens to each item before anything is read, else `None` (it is converted):
/// - an output that is another source of the run (`a.jpg` → `a.webp` beside an `a.webp` that is
///   itself listed) is never written: that file may be an original, or the output of an earlier
///   run (which is how a stopped run without an output folder goes on). It is skipped as an
///   output that exists, whatever `overwrite` says.
/// - a source that is also another item's output (that `a.webp`, converted in place) is left as
///   it is too, so it is neither re-encoded from itself nor overwritten.
/// - of the rest, an item writing the same output as an earlier one fails ([`Failure::SameOutput`]).
fn settled(items: &[Item]) -> Vec<Option<ItemOutcome>> {
    let sources: std::collections::HashSet<String> = items.iter().map(|i| key(&i.source)).collect();
    let targeted: std::collections::HashSet<String> =
        items.iter().filter(|i| key(&i.dest) != key(&i.source)).map(|i| key(&i.dest)).collect();
    let mut out: Vec<Option<ItemOutcome>> = items
        .iter()
        .map(|i| {
            let (d, s) = (key(&i.dest), key(&i.source));
            let another_source = d != s && sources.contains(&d);
            let another_output = d == s && targeted.contains(&s);
            (another_source || another_output).then_some(ItemOutcome::Skipped)
        })
        .collect();
    let open: Vec<usize> = (0..items.len()).filter(|&i| out[i].is_none()).collect();
    let rest: Vec<Item> = open.iter().map(|&i| items[i].clone()).collect();
    for (j, earlier) in earlier_with_same_dest(&rest).into_iter().enumerate() {
        if let Some(first) = earlier {
            out[open[j]] = Some(ItemOutcome::Failed(Failure::SameOutput { other: rest[first].source.clone() }));
        }
    }
    out
}

/// The plan's rotations and flips, then a downscale to fit `max_side`, given the source's
/// probe result.
fn ops_for_info(info: &iv_core::ImageInfo, plan: &BatchPlan) -> Vec<Op> {
    let mut ops = plan.ops.clone();
    if let Some(max) = plan.max_side {
        let shown = Geometry::new((info.width, info.height), info.orientation, &ops).size;
        let long = shown.0.max(shown.1);
        if long > max {
            let scale = f64::from(max) / f64::from(long);
            let w = ((f64::from(shown.0) * scale).round() as u32).max(1);
            let h = ((f64::from(shown.1) * scale).round() as u32).max(1);
            ops.push(Op::Resize { width: w, height: h });
        }
    }
    ops
}

/// Edits for one file: the plan's rotations and flips, then a downscale to fit `max_side`.
fn ops_for(registry: &Registry, source: &Path, plan: &BatchPlan) -> iv_core::Result<Vec<Op>> {
    if plan.max_side.is_none() {
        return Ok(plan.ops.clone());
    }
    let src = archive::source_for(source)?;
    let info = registry.probe(&src)?;
    Ok(ops_for_info(&info, plan))
}

/// The request that converts `source` to `dest` under `plan`.
fn request(registry: &Registry, plan: &BatchPlan, source: &Path, dest: PathBuf) -> iv_core::Result<ExportRequest> {
    Ok(ExportRequest {
        source: source.to_path_buf(),
        ops: ops_for(registry, source, plan)?,
        format: plan.format,
        options: plan.options.clone(),
        dest,
        background: [255, 255, 255],
        keep_metadata: plan.keep_metadata,
    })
}

/// A file as a preview describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    pub width: u32,
    pub height: u32,
    pub format: FormatId,
    /// The file's size in bytes, when known.
    pub bytes: Option<u64>,
}

/// A small picture of a file, as it is or as a plan would convert it.
#[derive(Clone, Debug)]
pub struct Preview {
    /// The picture: upright, 8-bit RGBA (straight alpha), at most the asked side long.
    pub image: iv_core::ImageBuf,
    pub source: Shape,
    /// What the conversion makes of the file, when one was asked for; `image` then shows it.
    pub result: Option<Shape>,
}

/// How many previews the default cache keeps at once, and the most pixel bytes it holds. A
/// preview fits the preview pane (at most a few hundred pixels a side in practice), so eight
/// entries cost little and make toggling "show result" or revisiting a row instant.
const PREVIEW_CACHE_ENTRIES: usize = 8;
const PREVIEW_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// What identifies a preview exactly: the file it came from and that file's size and
/// modification time, the preview side, and the conversion options that affect its result.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

#[derive(Clone, Debug, PartialEq)]
struct PlanKey {
    format: FormatId,
    options: EncodeOptions,
    ops: Vec<Op>,
    max_side: Option<u32>,
    keep_metadata: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct PreviewKey {
    path: String,
    stamp: FileStamp,
    side: u32,
    plan: Option<PlanKey>,
}

fn file_stamp(source: &Path) -> Option<FileStamp> {
    // an archive page is keyed by the archive file's own stamp: a replaced or edited archive
    // invalidates its pages' previews too
    let on_disk = match archive::split(source) {
        Some((archive, _)) => archive,
        None => source.to_path_buf(),
    };
    let meta = std::fs::metadata(on_disk).ok()?;
    Some(FileStamp { len: meta.len(), modified: meta.modified().ok() })
}

impl PreviewKey {
    fn new(source: &Path, plan: Option<&BatchPlan>, side: u32) -> Option<Self> {
        let stamp = file_stamp(source)?;
        let plan = plan.map(|p| PlanKey {
            format: p.format,
            options: p.options.clone(),
            ops: p.ops.clone(),
            max_side: p.max_side,
            keep_metadata: p.keep_metadata,
        });
        Some(Self { path: key(source), stamp, side, plan })
    }
}

struct CacheEntry {
    key: PreviewKey,
    preview: Preview,
    weight: usize,
}

struct CacheInner {
    entries: VecDeque<CacheEntry>,
    bytes: usize,
    hits: u64,
    misses: u64,
}

/// A snapshot of a [`PreviewCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewCacheStats {
    pub entries: usize,
    pub bytes: usize,
    pub hits: u64,
    pub misses: u64,
}

/// A bounded, thread-safe cache of [`Preview`]s. Least recently used entries are dropped when a
/// new one would take it over [`PREVIEW_CACHE_ENTRIES`] entries or [`PREVIEW_CACHE_BYTES`] bytes.
pub struct PreviewCache {
    inner: Mutex<CacheInner>,
}

impl Default for PreviewCache {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewCache {
    pub fn new() -> Self {
        Self { inner: Mutex::new(CacheInner { entries: VecDeque::new(), bytes: 0, hits: 0, misses: 0 }) }
    }

    /// Drops every cached preview (the statistics stay).
    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.clear();
        inner.bytes = 0;
    }

    pub fn stats(&self) -> PreviewCacheStats {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        PreviewCacheStats { entries: inner.entries.len(), bytes: inner.bytes, hits: inner.hits, misses: inner.misses }
    }

    fn get(&self, key: &PreviewKey) -> Option<Preview> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pos) = inner.entries.iter().position(|e| &e.key == key) else {
            inner.misses += 1;
            return None;
        };
        let entry = inner.entries.remove(pos).expect("position came from this deque");
        let preview = entry.preview.clone();
        inner.entries.push_back(entry);
        inner.hits += 1;
        Some(preview)
    }

    fn insert(&self, key: PreviewKey, preview: Preview) {
        let weight = preview.image.memory_size().saturating_add(64);
        self.insert_weighted(key, preview, weight);
    }

    fn insert_weighted(&self, key: PreviewKey, preview: Preview, weight: usize) {
        // one entry bigger than the whole budget is simply not cached: the bound stays strict
        if weight > PREVIEW_CACHE_BYTES {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = inner.entries.iter().position(|e| e.key == key) {
            let old = inner.entries.remove(pos).expect("position came from this deque");
            inner.bytes -= old.weight;
        }
        while !inner.entries.is_empty()
            && (inner.entries.len() >= PREVIEW_CACHE_ENTRIES || inner.bytes + weight > PREVIEW_CACHE_BYTES)
        {
            let old = inner.entries.pop_front().expect("while says it is not empty");
            inner.bytes -= old.weight;
        }
        inner.bytes += weight;
        inner.entries.push_back(CacheEntry { key, preview, weight });
    }
}

static DEFAULT_PREVIEW_CACHE: OnceLock<PreviewCache> = OnceLock::new();

fn default_cache() -> &'static PreviewCache {
    DEFAULT_PREVIEW_CACHE.get_or_init(PreviewCache::new)
}

/// A picture of `source` no longer than `side` pixels. With `plan`, the file is converted in
/// memory exactly as [`run`] would write it (nothing is written) and the picture shows the
/// result, with the size the file would have.
///
/// Previews are kept in a small bounded cache keyed by the file (path, size, modification
/// time), the side and the conversion options, so toggling "show result" or going back to a row
/// is instant; a changed file or option is a new key. Cancellation stops at every stage and a
/// cancelled preview is never cached.
pub fn preview(
    registry: &Registry,
    encoders: &Encoders,
    source: &Path,
    plan: Option<&BatchPlan>,
    side: u32,
    cancel: &CancelToken,
) -> iv_core::Result<Preview> {
    preview_with_cache(default_cache(), registry, encoders, source, plan, side, cancel)
}

/// [`preview`] using `cache` instead of the shared default one (for tests and benchmarks).
pub fn preview_with_cache(
    cache: &PreviewCache,
    registry: &Registry,
    encoders: &Encoders,
    source: &Path,
    plan: Option<&BatchPlan>,
    side: u32,
    cancel: &CancelToken,
) -> iv_core::Result<Preview> {
    cancel.check()?;
    let key = PreviewKey::new(source, plan, side);
    if let Some(key) = &key
        && let Some(hit) = cache.get(key)
    {
        return Ok(hit);
    }
    let made = preview_uncached(registry, encoders, source, plan, side, cancel)?;
    if let Some(key) = key {
        cache.insert(key, made.clone());
    }
    Ok(made)
}

fn preview_uncached(
    registry: &Registry,
    encoders: &Encoders,
    source: &Path,
    plan: Option<&BatchPlan>,
    side: u32,
    cancel: &CancelToken,
) -> iv_core::Result<Preview> {
    cancel.check()?;
    let Some(plan) = plan else {
        let src = archive::source_for_cancellable(source, cancel)?;
        cancel.check()?;
        let info = registry.probe(&src)?;
        cancel.check()?;
        let (width, height) = info.display_size();
        let shape = Shape { width, height, format: info.format, bytes: src.len().ok() };
        let image = crate::thumbnail::thumbnail(registry, &src, side, cancel)?;
        return Ok(Preview { image, source: shape, result: None });
    };
    // with a max_side the resize depends on the source's size: probe it here; without one the
    // encode below probes it once and returns the source's shape itself
    let ops = if plan.max_side.is_some() {
        let src = archive::source_for_cancellable(source, cancel)?;
        cancel.check()?;
        let info = registry.probe(&src)?;
        cancel.check()?;
        ops_for_info(&info, plan)
    } else {
        plan.ops.clone()
    };
    cancel.check()?;
    let req = ExportRequest {
        source: source.to_path_buf(),
        ops,
        format: plan.format,
        options: plan.options.clone(),
        dest: PathBuf::new(),
        background: [255, 255, 255],
        keep_metadata: plan.keep_metadata,
    };
    let encoded = crate::export::encode_for_preview(registry, encoders, &req, cancel)?;
    cancel.check()?;
    let len = encoded.bytes.len() as u64;
    let shape = Shape {
        width: encoded.source.width,
        height: encoded.source.height,
        format: encoded.source.format,
        bytes: encoded.source.bytes,
    };
    let name = format!("preview.{}", plan.format.canonical_extension());
    let made = iv_core::Source::from_bytes(name, encoded.bytes);
    let (image, (width, height)) = if let Some(pixels) = encoded.pixels {
        // the encoded bytes are probe-sized cheaply; the pixels handed to the encoder are the
        // decoded result of a lossless output, so only the colour management pass is needed
        let info = registry.probe(&made)?;
        cancel.check()?;
        let size = info.display_size();
        let mut decoded = iv_codec::Decoded::still(info, pixels);
        let _ = iv_codec::color::to_srgb(&mut decoded);
        cancel.check()?;
        (crate::thumbnail::from_pixels(decoded.image, side, cancel)?, size)
    } else {
        let size = match encoded.encoded_size {
            Some(size) => size,
            None => {
                cancel.check()?;
                let info = registry.probe(&made)?;
                info.display_size()
            }
        };
        cancel.check()?;
        (crate::thumbnail::thumbnail(registry, &made, side, cancel)?, size)
    };
    Ok(Preview { image, source: shape, result: Some(Shape { width, height, format: plan.format, bytes: Some(len) }) })
}

fn convert(registry: &Registry, encoders: &Encoders, plan: &BatchPlan, item: &Item) -> ItemOutcome {
    if plan.out_dir.is_none() && archive::split(&item.source).is_some() {
        return ItemOutcome::Failed(Failure::NeedsOutputFolder);
    }
    // converting in place (same name, same format) also replaces the original: it must be asked for
    if item.dest.exists() && !plan.overwrite {
        return ItemOutcome::Skipped;
    }
    // a codec crashing on one malformed file fails that file, not the whole batch
    let result = iv_core::panic::catch("conversion", || {
        let req = request(registry, plan, &item.source, item.dest.clone())?;
        if let Some(dir) = item.dest.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        export(registry, encoders, &req)
    });
    match result {
        Ok(outcome) => ItemOutcome::Converted(outcome),
        Err(e) => ItemOutcome::Failed(Failure::Error(e.to_string())),
    }
}

/// The number of files converted at once for a plan asking for `jobs` (0: one per processor),
/// never more than there are files.
pub fn worker_count(jobs: usize, files: usize) -> usize {
    let wanted = if jobs == 0 { std::thread::available_parallelism().map_or(2, |n| n.get()) } else { jobs };
    wanted.min(files).max(1)
}

/// Lists the plan's inputs and converts every image found, reporting through `on_event` (called
/// from the converting threads, in no particular order). Returns when every file is done or,
/// after `cancel` is cancelled, when the files already being converted are.
pub fn run(
    plan: &BatchPlan,
    registry: &Registry,
    encoders: &Encoders,
    cancel: &CancelToken,
    on_event: &(dyn Fn(BatchEvent) + Sync),
) -> Summary {
    let started = Instant::now();
    let listing = list(&plan.inputs, plan.recursive, plan.out_dir.as_deref());
    let list_failures = listing.errors.len();
    for (path, error) in listing.errors {
        on_event(BatchEvent::ListFailed { path, error });
    }
    let items: Vec<Item> =
        listing.found.iter().map(|f| Item { source: f.path.clone(), dest: destination(f, plan) }).collect();
    on_event(BatchEvent::Listed { files: listing.found });
    let settled = settled(&items);

    let next = AtomicUsize::new(0);
    let (converted, skipped, failed) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(list_failures));
    let worker = || {
        loop {
            if cancel.is_cancelled() {
                return;
            }
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(index) else { return };
            let t = Instant::now();
            let outcome = match &settled[index] {
                Some(outcome) => outcome.clone(),
                None => convert(registry, encoders, plan, item),
            };
            let counter = match outcome {
                ItemOutcome::Converted(_) => &converted,
                ItemOutcome::Skipped => &skipped,
                ItemOutcome::Failed(_) => &failed,
            };
            counter.fetch_add(1, Ordering::Relaxed);
            on_event(BatchEvent::Item { index, item: item.clone(), outcome, elapsed: t.elapsed() });
        }
    };
    std::thread::scope(|scope| {
        let threads = worker_count(plan.jobs, items.len());
        // this thread is one of the workers
        for i in 1..threads {
            let spawned = std::thread::Builder::new().name(format!("batch-{i}")).spawn_scoped(scope, worker);
            if spawned.is_err() {
                break; // out of threads: the ones that started do all the work
            }
        }
        worker();
    });

    let (converted, skipped, failed) = (converted.into_inner(), skipped.into_inner(), failed.into_inner());
    let done = converted + skipped + failed - list_failures;
    Summary {
        total: items.len(),
        converted,
        skipped,
        failed,
        not_started: items.len().saturating_sub(done),
        elapsed: started.elapsed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(out_dir: Option<&str>, keep_tree: bool) -> BatchPlan {
        BatchPlan {
            inputs: Vec::new(),
            recursive: true,
            out_dir: out_dir.map(PathBuf::from),
            keep_tree,
            format: FormatId::Webp,
            options: EncodeOptions::default(),
            ops: Vec::new(),
            max_side: None,
            keep_metadata: true,
            overwrite: false,
            jobs: 0,
        }
    }

    fn found(path: &str, rel: &str) -> Found {
        Found { path: PathBuf::from(path), rel: PathBuf::from(rel), len: None }
    }

    fn preview_of_side(side: u32) -> Preview {
        let pixels = vec![0u8; (side * side * 4) as usize];
        let image = iv_core::ImageBuf::new(side, side, iv_core::PixelFormat::Rgba8, pixels).unwrap();
        Preview {
            image,
            source: Shape { width: side, height: side, format: FormatId::Png, bytes: Some(1) },
            result: None,
        }
    }

    fn cache_key(name: &str) -> PreviewKey {
        PreviewKey { path: name.to_string(), stamp: FileStamp { len: 1, modified: None }, side: 64, plan: None }
    }

    #[test]
    fn preview_cache_is_lru_and_never_over_its_entry_limit() {
        let cache = PreviewCache::new();
        for i in 0..PREVIEW_CACHE_ENTRIES {
            cache.insert(cache_key(&format!("k{i}")), preview_of_side(8));
        }
        assert_eq!(cache.stats().entries, PREVIEW_CACHE_ENTRIES);
        assert!(cache.get(&cache_key("k0")).is_some(), "a hit keeps k0");
        cache.insert(cache_key("new"), preview_of_side(8));
        assert_eq!(cache.stats().entries, PREVIEW_CACHE_ENTRIES);
        assert!(cache.get(&cache_key("k1")).is_none(), "least recently used went");
        assert!(cache.get(&cache_key("k0")).is_some(), "recently used stayed");
        assert!(cache.get(&cache_key("new")).is_some());
        // replacing the same key updates it in place instead of adding a second entry
        let before = cache.stats().entries;
        cache.insert(cache_key("new"), preview_of_side(8));
        assert_eq!(cache.stats().entries, before);
        cache.clear();
        let s = cache.stats();
        assert_eq!((s.entries, s.bytes), (0, 0));
    }

    #[test]
    fn preview_cache_stays_under_its_byte_budget_and_skips_oversized_entries() {
        let cache = PreviewCache::new();
        let half = PREVIEW_CACHE_BYTES / 2;
        cache.insert_weighted(cache_key("a"), preview_of_side(4), half);
        cache.insert_weighted(cache_key("b"), preview_of_side(4), half);
        assert_eq!(cache.stats().entries, 2);
        assert_eq!(cache.stats().bytes, PREVIEW_CACHE_BYTES);
        cache.insert_weighted(cache_key("c"), preview_of_side(4), half + 1);
        let s = cache.stats();
        assert_eq!(s.entries, 1);
        assert!(s.bytes <= PREVIEW_CACHE_BYTES);
        assert!(cache.get(&cache_key("c")).is_some());
        // an entry over the whole budget is not kept at all
        cache.insert_weighted(cache_key("big"), preview_of_side(4), PREVIEW_CACHE_BYTES + 1);
        assert_eq!(cache.stats().entries, 1);
        assert!(cache.get(&cache_key("big")).is_none());
    }

    #[test]
    fn outputs_go_beside_the_source_flat_or_in_the_same_tree() {
        let f = found("in/2024/trip/a.jpg", "2024/trip/a.jpg");
        assert_eq!(destination(&f, &plan(None, true)), PathBuf::from("in/2024/trip/a.webp"));
        assert_eq!(destination(&f, &plan(Some("out"), false)), PathBuf::from("out/a.webp"));
        assert_eq!(destination(&f, &plan(Some("out"), true)), PathBuf::from("out/2024/trip/a.webp"));
        // a dot in the name is not an extension to lose
        let f = found("in/photo.v2.png", "photo.v2.png");
        assert_eq!(destination(&f, &plan(Some("out"), true)), PathBuf::from("out/photo.v2.webp"));
        // nothing in a relative path leads out of the output folder
        let f = found("x.jpg", "../../etc/x.jpg");
        assert_eq!(destination(&f, &plan(Some("out"), true)), PathBuf::from("out/etc/x.webp"));
    }

    #[test]
    fn inputs_that_share_an_output_are_found() {
        let item = |dest: &str| Item { source: PathBuf::from("s"), dest: PathBuf::from(dest) };
        let items: Vec<Item> =
            ["out/photo.webp", "out/other.webp", "out/photo.webp", "out/PHOTO.webp", "out/x.webp"].map(item).into();
        let expected_upper = if cfg!(windows) { Some(0) } else { None };
        assert_eq!(earlier_with_same_dest(&items), [None, None, Some(0), expected_upper, None]);
        assert!(earlier_with_same_dest(&[]).is_empty());
        // one file spelled two ways
        let items: Vec<Item> = ["./out/p.png", "out/p.png", "out/sub/../p.png"].map(item).into();
        let expected_dotdot = if cfg!(windows) { Some(0) } else { None };
        assert_eq!(earlier_with_same_dest(&items), [None, Some(0), expected_dotdot]);
    }

    #[test]
    fn no_source_of_the_run_is_written_over_by_another() {
        let item = |source: &str, dest: &str| Item { source: PathBuf::from(source), dest: PathBuf::from(dest) };
        let items = [
            // a.webp is listed too: an original, or what an earlier run made of a.jpg
            item("in/a.jpg", "in/a.webp"),
            item("in/a.webp", "in/a.webp"),
            // c.webp alone, already the format: converted in place only when asked (convert)
            item("in/c.webp", "in/c.webp"),
            // two new outputs that collide: the first one is made
            item("in/b.jpg", "in/b.webp"),
            item("in/b.png", "in/b.webp"),
        ];
        let s = settled(&items);
        assert_eq!(s[0], Some(ItemOutcome::Skipped));
        assert_eq!(s[1], Some(ItemOutcome::Skipped));
        assert_eq!(s[2], None);
        assert_eq!(s[3], None);
        assert_eq!(s[4], Some(ItemOutcome::Failed(Failure::SameOutput { other: PathBuf::from("in/b.jpg") })));
        assert!(settled(&[]).is_empty());
    }

    #[test]
    fn an_output_folder_that_is_the_input_or_holds_it_leaves_out_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("in");
        for f in ["a.png", "sub/b.png", "out/c.png"] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
        let count = |exclude: &Path| list(std::slice::from_ref(&root), true, Some(exclude)).found.len();
        assert_eq!(count(&root), 3, "the input itself");
        assert_eq!(count(&root.join(".")), 3, "the input spelled another way");
        assert_eq!(count(dir.path()), 3, "a folder holding the input");
        assert_eq!(count(&root.join("out")), 2, "a folder inside the input");
    }

    #[test]
    fn a_folder_is_within_itself_and_its_parents_only() {
        assert!(is_within(Path::new("a/out"), Path::new("a/out")));
        assert!(is_within(Path::new("a/out/x/y.png"), Path::new("a/out")));
        assert!(is_within(Path::new("a/out/x"), Path::new("a/out/")));
        assert!(!is_within(Path::new("a/output"), Path::new("a/out")), "a longer name is another folder");
        assert!(!is_within(Path::new("a"), Path::new("a/out")));
    }

    #[test]
    fn workers_are_one_per_processor_unless_asked_and_never_more_than_files() {
        assert_eq!(worker_count(3, 100), 3);
        assert_eq!(worker_count(8, 2), 2);
        assert_eq!(worker_count(4, 0), 1);
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        assert_eq!(worker_count(0, 10_000), cores);
    }

    #[test]
    fn folders_are_walked_with_or_without_subfolders_and_the_output_folder_is_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in ["b.png", "a.jpg", "notes.txt", "sub/c.webp", "sub/deep/d.gif", "out/a.webp"] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
        let rels = |l: &Listing| -> Vec<String> {
            l.found.iter().map(|f| f.rel.to_string_lossy().replace('\\', "/")).collect()
        };
        let all = list(&[root.to_path_buf()], true, None);
        assert_eq!(rels(&all), ["a.jpg", "b.png", "out/a.webp", "sub/c.webp", "sub/deep/d.gif"]);
        assert!(all.found.iter().all(|f| f.len == Some(1)), "sizes come with the listing");
        assert!(all.errors.is_empty());
        let top = list(&[root.to_path_buf()], false, None);
        assert_eq!(rels(&top), ["a.jpg", "b.png"]);
        let without_out = list(&[root.to_path_buf()], true, Some(&root.join("out")));
        assert_eq!(rels(&without_out), ["a.jpg", "b.png", "sub/c.webp", "sub/deep/d.gif"]);
        // a file named directly is taken whatever its extension, once
        let direct = list(&[root.join("notes.txt"), root.join("notes.txt")], true, None);
        assert_eq!(rels(&direct), ["notes.txt"]);
        // a folder that is not there is reported, not silently empty
        let missing = list(&[root.join("sub"), root.join("gone.zip")], true, None);
        assert_eq!(rels(&missing), ["c.webp", "deep/d.gif"]);
        assert_eq!(missing.errors.len(), 1, "{:?}", missing.errors);
    }
}

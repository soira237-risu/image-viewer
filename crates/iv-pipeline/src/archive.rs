//! Images inside ZIP / CBZ and 7z / CB7 archives, addressed by virtual paths: the archive's path followed by
//! the entry name, e.g. `C:\comics\vol1.cbz\pages/001.jpg`. Everything keyed by path (cache,
//! prefetch, navigation, Save As) works on entries unchanged; only reading goes through here.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use iv_core::{CancelToken, Error, FormatId, Result, Source};

use crate::natord::NaturalKey;

const ZIP: &[&str] = &["zip", "cbz"];
const SEVEN_Z: &[&str] = &["7z", "cb7"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Zip,
    SevenZ,
}

fn kind(path: &Path) -> Option<Kind> {
    let ext = path.extension()?.to_str()?;
    let is = |list: &[&str]| list.iter().any(|x| x.eq_ignore_ascii_case(ext));
    if is(ZIP) {
        Some(Kind::Zip)
    } else if is(SEVEN_Z) {
        Some(Kind::SevenZ)
    } else {
        None
    }
}

/// Every archive extension this module opens (lowercase, without the dot).
pub fn extensions() -> impl Iterator<Item = &'static str> {
    ZIP.iter().chain(SEVEN_Z).copied()
}

/// Whether `path` names an archive this module can open (by extension).
pub fn is_archive(path: &Path) -> bool {
    kind(path).is_some()
}

/// Splits a virtual path into the archive file and the entry name inside it.
pub fn split(path: &Path) -> Option<(PathBuf, String)> {
    if path.is_file() {
        return None;
    }
    let mut archive = path;
    while let Some(parent) = archive.parent() {
        archive = parent;
        if is_archive(archive) && archive.is_file() {
            let rest = path.strip_prefix(archive).ok()?;
            let entry: Vec<String> = rest.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
            return (!entry.is_empty()).then(|| (archive.to_path_buf(), entry.join("/")));
        }
    }
    None
}

/// The virtual path of `entry` inside `archive`.
pub fn entry_path(archive: &Path, entry: &str) -> PathBuf {
    entry.split('/').filter(|s| !s.is_empty()).fold(archive.to_path_buf(), |p, part| p.join(part))
}

fn open_zip(archive: &Path) -> Result<zip::ZipArchive<BufReader<File>>> {
    zip::ZipArchive::new(BufReader::new(File::open(archive)?)).map_err(|e| Error::decode("zip", e))
}

/// The parsed central directory and name lookup of `archive`, parsed once and kept in the
/// bounded [`ZipIndexCache`]. The archive is stat'ed on every call; a replaced or edited file
/// has a different [`ArchiveId`] and is parsed afresh.
fn zip_index(archive: &Path) -> Result<(ArchiveId, Arc<ZipIndex>)> {
    let id = ArchiveId::of(archive)?;
    if let Some(hit) = zip_index_cache().get(&id) {
        return Ok((id, hit));
    }
    // Parse outside the cache lock so reads of other archives are not blocked by this file's
    // I/O. The archive (and its file handle) is dropped right after its metadata is taken.
    let index = Arc::new(ZipIndex::new(open_zip(archive)?.metadata()));
    let mut cache = zip_index_cache();
    // another worker may have parsed the same archive while this one did
    if let Some(hit) = cache.get(&id) {
        return Ok((id, hit));
    }
    cache.insert(id.clone(), index.clone());
    Ok((id, index))
}

/// Largest archive entry read into memory. Sizes in archive headers are whatever the file says,
/// and a few kilobytes of deflate or LZMA can expand to gigabytes: both the declared size and
/// what is actually read are held to this.
pub const MAX_ENTRY_BYTES: u64 = 1 << 30;

/// Reads one entry of at most `limit` bytes, calling `check` before each chunk. `declared` is
/// the size the archive's header gives; it only sizes the first allocation (up to 64 MiB), it is
/// never trusted beyond that.
fn read_entry_until(
    r: &mut dyn Read,
    declared: u64,
    limit: u64,
    mut check: impl FnMut() -> std::io::Result<()>,
) -> std::io::Result<Vec<u8>> {
    let too_big =
        |bytes: u64| std::io::Error::other(format!("{bytes} bytes, over the {limit}-byte limit for one entry"));
    if declared > limit {
        return Err(too_big(declared));
    }
    let mut bytes = Vec::with_capacity(declared.min(64 << 20) as usize);
    let mut buf = [0u8; 64 * 1024];
    loop {
        check()?;
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let total = bytes.len() as u64 + n as u64;
        if total > limit {
            return Err(too_big(total));
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    Ok(bytes)
}

/// [`read_entry_until`] without cancellation checks.
fn read_entry(r: &mut dyn Read, declared: u64, limit: u64) -> std::io::Result<Vec<u8>> {
    read_entry_until(r, declared, limit, || Ok(()))
}

/// An entry name with `/` separators (ZIPs written by some Windows tools use `\`), or `None`
/// when the name cannot be a page of the archive's virtual folder: absolute (`/x`, `C:/x`), with
/// `.`, `..` or empty components, or with a `:` (a drive or an NTFS stream). As virtual paths
/// such names would point outside the archive or fail to round-trip through [`split`].
fn clean_name(raw: &str) -> Option<Cow<'_, str>> {
    let name = if raw.as_bytes().contains(&b'\\') { Cow::Owned(raw.replace('\\', "/")) } else { Cow::Borrowed(raw) };
    if name.starts_with('/') || name.contains(':') || name.contains('\0') {
        return None;
    }
    let body = name.strip_suffix('/').unwrap_or(&name);
    if body.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
        return None;
    }
    Some(name)
}

fn is_image_entry(name: &str) -> bool {
    if name.ends_with('/')
        || name.starts_with("__MACOSX/")
        || name.rsplit('/').next().is_some_and(|f| f.starts_with("._"))
    {
        return false;
    }
    Path::new(name).extension().and_then(|e| e.to_str()).and_then(FormatId::from_extension).is_some()
}

/// Which file on disk the cached entries came from: a replaced or edited archive is read afresh.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ArchiveId {
    path: PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

impl ArchiveId {
    fn of(path: &Path) -> Result<Self> {
        let meta = std::fs::metadata(path)?;
        Ok(Self { path: path.to_path_buf(), len: meta.len(), modified: meta.modified().ok() })
    }
}

/// Parsed ZIP central directory and a name lookup table, reused across page reads of the same
/// archive (keyed by [`ArchiveId`]). Only metadata is kept: no file handle stays open, so the
/// archive can still be deleted, renamed or moved on Windows between reads.
struct ZipIndex {
    /// Central-directory metadata from the `zip` crate. Handed to
    /// `ZipArchive::unsafe_new_with_metadata` over a freshly opened file, so reading a page does
    /// not parse the whole central directory again.
    metadata: Arc<zip::read::ZipArchiveMetadata>,
    /// Entry name → central-directory index. Raw UTF-8 names are inserted first (an exact raw
    /// match wins, as in `ZipArchive::index_for_name`), then cleaned names (see [`clean_name`])
    /// for entries stored with `\` separators or non-UTF-8 raw names (e.g. CP437).
    names: HashMap<Box<str>, usize>,
}

impl ZipIndex {
    fn new(metadata: Arc<zip::read::ZipArchiveMetadata>) -> Self {
        let count = metadata.len();
        let mut names = HashMap::with_capacity(count);
        for i in 0..count {
            if let Ok(entry) = metadata.entry(i)
                && let Ok(raw) = std::str::from_utf8(entry.name_raw())
            {
                names.entry(raw.into()).or_insert(i);
            }
        }
        for i in 0..count {
            if let Ok(entry) = metadata.entry(i)
                && let Ok(name) = entry.name()
                && let Some(clean) = clean_name(&name)
            {
                names.entry(clean.into()).or_insert(i);
            }
        }
        Self { metadata, names }
    }
}

/// Upper bound on the number of distinct archives whose parsed ZIP index is kept.
const ZIP_INDEX_MAX_ARCHIVES: usize = 8;
/// Upper bound on the total entries across all cached ZIP indexes (an index of 100 000 entries
/// takes tens of MiB, so this keeps the cache bounded while browsing many large archives).
const ZIP_INDEX_MAX_ENTRIES: usize = 256 * 1024;

struct CachedZipIndex {
    index: Arc<ZipIndex>,
    used: u64,
}

/// Bounded LRU of parsed ZIP central directories. Kept separate from the 7z entry cache: ZIP
/// indexes are tiny compared to decompressed entries and must outlive a page turn.
struct ZipIndexCache {
    entries: HashMap<ArchiveId, CachedZipIndex>,
    total_entries: usize,
    tick: u64,
    max_archives: usize,
    max_entries: usize,
}

impl Default for ZipIndexCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            total_entries: 0,
            tick: 0,
            max_archives: ZIP_INDEX_MAX_ARCHIVES,
            max_entries: ZIP_INDEX_MAX_ENTRIES,
        }
    }
}

impl ZipIndexCache {
    fn get(&mut self, id: &ArchiveId) -> Option<Arc<ZipIndex>> {
        self.tick += 1;
        let tick = self.tick;
        self.entries.get_mut(id).map(|entry| {
            entry.used = tick;
            entry.index.clone()
        })
    }

    fn remove(&mut self, id: &ArchiveId) {
        if let Some(old) = self.entries.remove(id) {
            self.total_entries -= old.index.metadata.len();
        }
    }

    fn evict_oldest(&mut self) -> bool {
        let Some(oldest) = self.entries.iter().min_by_key(|(_, entry)| entry.used).map(|(id, _)| id.clone()) else {
            return false;
        };
        self.remove(&oldest);
        true
    }

    fn insert(&mut self, id: ArchiveId, index: Arc<ZipIndex>) {
        // a replaced archive leaves its previous snapshot behind under another id
        let stale: Vec<ArchiveId> = self.entries.keys().filter(|key| key.path == id.path).cloned().collect();
        for old in stale {
            self.remove(&old);
        }
        let count = index.metadata.len();
        // never cache an index that alone exceeds the whole entry budget
        if count > self.max_entries {
            return;
        }
        while self.entries.len() >= self.max_archives {
            if !self.evict_oldest() {
                break;
            }
        }
        while self.total_entries + count > self.max_entries {
            if !self.evict_oldest() {
                break;
            }
        }
        self.tick += 1;
        self.total_entries += count;
        self.entries.insert(id, CachedZipIndex { index, used: self.tick });
    }
}

fn zip_index_cache() -> MutexGuard<'static, ZipIndexCache> {
    static CACHE: OnceLock<Mutex<ZipIndexCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Encoded bytes of 7z entries already extracted, for the archive being browsed. In a solid
/// block every entry can only be reached by decompressing everything before it in that block,
/// so reading pages one by one would cost O(pages²); instead each pass keeps every image it
/// walks past (measured on a 4-page solid 7z: 2.0 s for all pages without this). Entries are
/// shared with the sources made from them, never copied. Over [`SEVEN_Z_CACHE_BYTES`] the
/// least recently used entries go first.
#[derive(Default)]
struct SevenZCache {
    archive: Option<ArchiveId>,
    /// Name → (bytes, last use).
    entries: HashMap<String, (Arc<[u8]>, u64)>,
    bytes: usize,
    tick: u64,
}

impl SevenZCache {
    /// Empties the cache unless it holds entries of `id`.
    fn select(&mut self, id: &ArchiveId) {
        if self.archive.as_ref() != Some(id) {
            *self = SevenZCache { archive: Some(id.clone()), ..Default::default() };
        }
    }

    fn get(&mut self, name: &str) -> Option<Arc<[u8]>> {
        self.tick += 1;
        let tick = self.tick;
        self.entries.get_mut(name).map(|(bytes, used)| {
            *used = tick;
            bytes.clone()
        })
    }

    fn insert(&mut self, name: String, bytes: Arc<[u8]>) {
        if bytes.len() > SEVEN_Z_CACHE_BYTES {
            return;
        }
        if let Some((old, _)) = self.entries.remove(&name) {
            self.bytes -= old.len();
        }
        while self.bytes + bytes.len() > SEVEN_Z_CACHE_BYTES {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, (_, used))| *used).map(|(n, _)| n.clone()) else {
                break;
            };
            if let Some((old, _)) = self.entries.remove(&oldest) {
                self.bytes -= old.len();
            }
        }
        self.tick += 1;
        self.bytes += bytes.len();
        self.entries.insert(name, (bytes, self.tick));
    }
}

/// Upper bound for cached encoded entries.
const SEVEN_Z_CACHE_BYTES: usize = 128 * 1024 * 1024;
/// Image entries of the same solid block decompressed past the requested one.
const SEVEN_Z_READ_AHEAD: usize = 6;

fn seven_z_cache() -> MutexGuard<'static, SevenZCache> {
    static CACHE: OnceLock<Mutex<SevenZCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Held while a 7z block is decompressed: the foreground and prefetch workers asking for pages
/// of the same block wait for the one pass and then find their page in the cache, instead of
/// each decompressing the block from its start at the same time.
fn seven_z_walk() -> MutexGuard<'static, ()> {
    static WALK: Mutex<()> = Mutex::new(());
    WALK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Frees the cached 7z pages and ZIP indexes kept for quick page turns, e.g. once the viewer has
/// left the archive. Reading an entry again just reads or decompresses it again.
pub fn release_cache() {
    *seven_z_cache() = SevenZCache::default();
    *zip_index_cache() = ZipIndexCache::default();
}

/// Largest 7z header (the file list), in KiB, read and decompressed. The header is the archive's
/// own claim and a few kilobytes of LZMA can expand to gigabytes before it is parsed, so it is
/// held to this. Parsing it then needs at most about 100 bytes per header byte (the crate bounds
/// every count by the header's length), so a hostile header costs some 1.7 GB at worst, briefly;
/// real ones take 50 to 100 bytes per file, so this still lists 150 000 files or more.
///
/// `sevenz-rust2` has one limit for both the decoded header and the memory of the decoder that
/// produces it, so this is also the largest header dictionary plus that decoder's state: a
/// 16 MiB dictionary, the largest a common writer uses (py7zr's default, LZMA2 preset 7, needs
/// 16 488 KiB; 7-Zip uses 1 MiB, the `sevenz-rust2` writer 8 MiB), and 1 MiB to spare. Not
/// 64 MiB: that would let a hostile header cost four times as much to parse.
const SEVEN_Z_HEADER_KIB: usize = 16 * 1024 + 1024;

/// Largest dictionary, in KiB, a 7z block may ask for: as large as the largest entry read
/// ([`MAX_ENTRY_BYTES`]) plus the decoder's own state. A block declaring more is refused before
/// anything is decompressed (7-Zip's ultra preset uses 64 MiB).
const SEVEN_Z_DICTIONARY_KIB: usize = (MAX_ENTRY_BYTES / 1024) as usize + 1024;

/// A 7z error as text, the memory limits worded for people.
fn seven_z_error(e: sevenz_rust2::Error) -> String {
    match e {
        sevenz_rust2::Error::MaxMemLimited { max_kb, actaul_kb } => {
            format!("needs {actaul_kb} KiB of memory, over the {max_kb} KiB limit")
        }
        e => e.to_string(),
    }
}

/// The index (header) of a 7z archive, read within [`SEVEN_Z_HEADER_KIB`].
fn seven_z_index<R: Read + Seek>(file: &mut R) -> std::result::Result<sevenz_rust2::Archive, sevenz_rust2::Error> {
    sevenz_rust2::Archive::read_with_memory_limit(file, &sevenz_rust2::Password::empty(), SEVEN_Z_HEADER_KIB)
}

fn cached_7z(id: &ArchiveId, entry: &str) -> Option<Arc<[u8]>> {
    let mut cache = seven_z_cache();
    cache.select(id);
    cache.get(entry)
}

/// One entry of a 7z archive. Only the compression block holding it is decompressed: in a
/// non-solid archive that is the entry alone; in a solid block, every entry before it (kept,
/// see [`SevenZCache`]) and up to [`SEVEN_Z_READ_AHEAD`] images after it. Stops early, with
/// [`Error::Cancelled`], once `cancel` is set.
fn seven_z_read(archive: &Path, entry: &str, limit: u64, cancel: &CancelToken) -> Result<Arc<[u8]>> {
    let id = ArchiveId::of(archive)?;
    if let Some(hit) = cached_7z(&id, entry) {
        return Ok(hit);
    }
    let _walk = seven_z_walk();
    // another worker may have decompressed it while this one waited
    if let Some(hit) = cached_7z(&id, entry) {
        return Ok(hit);
    }
    cancel.check()?;
    let fail = |e: sevenz_rust2::Error| Error::decode("7z", format!("{entry}: {}", seven_z_error(e)));
    let password = sevenz_rust2::Password::empty();
    let mut file = BufReader::new(File::open(archive)?);
    let index = seven_z_index(&mut file).map_err(fail)?;
    let missing = || Error::decode("7z", format!("{entry}: not in the archive"));
    let target = index
        .files
        .iter()
        .position(|f| f.has_stream && !f.is_directory() && clean_name(f.name()).as_deref() == Some(entry))
        .ok_or_else(missing)?;
    let block = index.stream_map.file_block_index[target].ok_or_else(missing)?;
    let target = &index.files[target];

    let mut found = None;
    let mut after_target = 0;
    let mut cancelled = false;
    // One thread: the multithreaded LZMA2 reader decompresses each run of chunks between
    // dictionary resets whole into memory, on several threads at once and ahead of what is read,
    // which no entry limit bounds (one run can be the whole block). Read on one thread, memory
    // stays at the dictionary, which is held to SEVEN_Z_DICTIONARY_KIB.
    sevenz_rust2::BlockDecoder::new_with_memory_limit(1, SEVEN_Z_DICTIONARY_KIB, block, &index, &password, &mut file)
        .for_each_entries(&mut |e, data| {
            if cancel.is_cancelled() {
                cancelled = true;
                return Ok(false);
            }
            let is_target = std::ptr::eq(e, target);
            let Some(name) = clean_name(e.name()) else { return Ok(true) };
            if !is_target && (e.is_directory() || !is_image_entry(&name)) {
                return Ok(true);
            }
            // pages kept from an earlier pass are not copied again (the decoder skips their data)
            let kept = if is_target { None } else { cached_7z(&id, &name) };
            let bytes = match kept {
                Some(bytes) => bytes,
                None => {
                    let bytes: Arc<[u8]> = match read_entry(data, e.size(), limit) {
                        Ok(bytes) => bytes.into(),
                        Err(err) if is_target => return Err(std::io::Error::other(format!("{name}: {err}")).into()),
                        // an oversized page passed on the way is not kept, and does not stop
                        // the walk to the page that was asked for (the decoder skips its data)
                        Err(_) => return Ok(true),
                    };
                    let mut cache = seven_z_cache();
                    cache.select(&id);
                    cache.insert(name.into_owned(), bytes.clone());
                    bytes
                }
            };
            if is_target {
                found = Some(bytes);
            } else if found.is_some() {
                after_target += 1;
            }
            // go a little past the target (the next pages are about to be asked for), then stop:
            // the rest of the block is not decompressed
            Ok(found.is_none() || after_target < SEVEN_Z_READ_AHEAD)
        })
        .map_err(fail)?;
    match found {
        Some(bytes) => Ok(bytes),
        None if cancelled => Err(Error::Cancelled),
        None => Err(missing()),
    }
}

/// Entry names of a 7z archive with `/` separators, unsafe names left out. Directories skipped.
fn seven_z_names(archive: &Path) -> Result<Vec<String>> {
    let index =
        seven_z_index(&mut BufReader::new(File::open(archive)?)).map_err(|e| Error::decode("7z", seven_z_error(e)))?;
    Ok(index
        .files
        .iter()
        .filter(|f| !f.is_directory() && f.has_stream)
        .filter_map(|f| clean_name(f.name()).map(Cow::into_owned))
        .collect())
}

/// One entry of a ZIP archive by its cleaned name (see [`clean_name`]). The central directory is
/// parsed once per file version (kept in [`ZipIndexCache`]); each read only opens the archive,
/// seeks to the requested entry and decompresses it. Stops early with [`Error::Cancelled`] once
/// `cancel` is set.
fn zip_read(archive: &Path, entry: &str, limit: u64, cancel: &CancelToken) -> Result<Vec<u8>> {
    cancel.check()?;
    let (id, index) = zip_index(archive)?;
    let entry_index =
        *index.names.get(entry).ok_or_else(|| Error::decode("zip", format!("{entry}: not in the archive")))?;
    // SAFETY: `index.metadata` was parsed from this archive and is keyed by `id` (path, length,
    // modification time), checked against the file just stat'ed. If the file was replaced, `id`
    // differs and `zip_index` parses the new file. The local header is still validated when the
    // entry's data start is first read, and CRC/compression checks run on every entry read.
    let mut zip = unsafe {
        zip::ZipArchive::unsafe_new_with_metadata(BufReader::new(File::open(archive)?), index.metadata.clone())
    };
    let mut file = zip.by_index(entry_index).map_err(|e| Error::decode("zip", format!("{entry}: {e}")))?;
    if file.compressed_size() > id.len {
        return Err(Error::decode("zip", format!("{entry}: compressed size is larger than the archive")));
    }
    let declared = file.size();
    let read = read_entry_until(&mut file, declared, limit, || {
        if cancel.is_cancelled() { Err(std::io::Error::other("operation cancelled")) } else { Ok(()) }
    });
    match read {
        Ok(bytes) => Ok(bytes),
        Err(_) if cancel.is_cancelled() => Err(Error::Cancelled),
        Err(e) => Err(Error::decode("zip", format!("{entry}: {e}"))),
    }
}

/// The image entries of `archive` as virtual paths, in natural order of their full names
/// (so `ch2/01.jpg` comes before `ch10/01.jpg`). Entries whose names could point outside the
/// archive are left out.
pub fn list_images(archive: &Path) -> Result<Vec<PathBuf>> {
    let mut names: Vec<String> = match kind(archive) {
        Some(Kind::Zip) => {
            let (_, index) = zip_index(archive)?;
            (0..index.metadata.len())
                .filter_map(|i| index.metadata.entry(i).ok()?.name().ok().and_then(|n| clean_name(&n).map(Cow::into_owned)))
                .collect()
        }
        Some(Kind::SevenZ) => seven_z_names(archive)?,
        None => return Err(Error::UnsupportedFormat),
    };
    names.retain(|n| is_image_entry(n));
    names.sort_by_cached_key(|n| NaturalKey::new(n));
    names.dedup();
    Ok(names.iter().map(|n| entry_path(archive, n)).collect())
}

/// A [`Source`] for a real file or an archive entry (read into memory, at most
/// [`MAX_ENTRY_BYTES`]).
pub fn source_for(path: &Path) -> Result<Source> {
    source_for_cancellable(path, &CancelToken::never())
}

/// [`source_for`], giving up with [`Error::Cancelled`] once `cancel` is set while a 7z block is
/// being decompressed or a ZIP entry is being read (the decoding pipeline's page the user has
/// already left).
pub fn source_for_cancellable(path: &Path, cancel: &CancelToken) -> Result<Source> {
    let Some((archive, entry)) = split(path) else { return Ok(Source::from_path(path)) };
    let bytes: Arc<[u8]> = match kind(&archive) {
        Some(Kind::Zip) => zip_read(&archive, &entry, MAX_ENTRY_BYTES, cancel)?.into(),
        Some(Kind::SevenZ) => seven_z_read(&archive, &entry, MAX_ENTRY_BYTES, cancel)?,
        None => return Err(Error::UnsupportedFormat),
    };
    let name = entry.rsplit('/').next().unwrap_or(&entry).to_string();
    Ok(Source::from_bytes(name, bytes))
}

/// The archive format `head` (the first bytes of a file) starts like.
fn sniff_kind(head: &[u8]) -> Option<Kind> {
    // a local file header, or the end record of an archive with no entries
    if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
        Some(Kind::Zip)
    } else if head.starts_with(&[b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C]) {
        Some(Kind::SevenZ)
    } else {
        None
    }
}

/// Whether `head` (the first bytes of a file) is the start of an archive [`cover`] reads.
pub fn is_archive_content(head: &[u8]) -> bool {
    sniff_kind(head).is_some()
}

/// The first image entry in natural order, as a single `O(n)` pass without allocating or sorting
/// every entry name. Equal keys (duplicate names) keep the earlier entry, like a stable sort.
fn first_image<T: AsRef<str>>(entries: impl Iterator<Item = (usize, T)>) -> Option<(String, usize)> {
    let mut best: Option<(NaturalKey, String, usize)> = None;
    for (index, raw) in entries {
        let Some(name) = clean_name(raw.as_ref()) else { continue };
        if !is_image_entry(&name) {
            continue;
        }
        let key = NaturalKey::new(&name);
        if best.as_ref().is_none_or(|(best_key, _, _)| key.cmp(best_key).is_lt()) {
            best = Some((key, name.into_owned(), index));
        }
    }
    best.map(|(_, name, index)| (name, index))
}

/// The first page of an archive (ZIP or 7z, told apart by content), read from `reader`: the
/// image entry that comes first in natural order, as [`list_images`] lists them, held to
/// [`MAX_ENTRY_BYTES`]. `None` when the archive holds no image. For a file that only gives a
/// stream, not a path (Explorer's thumbnails); nothing is cached.
pub fn cover<R: Read + Seek>(mut reader: R) -> Result<Option<Source>> {
    let mut head = Vec::with_capacity(6);
    (&mut reader).take(6).read_to_end(&mut head)?;
    reader.seek(SeekFrom::Start(0))?;
    let (entry, bytes) = match sniff_kind(&head) {
        Some(Kind::Zip) => {
            let archive_len = reader.seek(SeekFrom::End(0))?;
            reader.seek(SeekFrom::Start(0))?;
            let mut zip = zip::ZipArchive::new(reader).map_err(|e| Error::decode("zip", e))?;
            // `file_names` lists entries in index order
            let names = zip.file_names().enumerate().filter_map(|(i, n)| n.ok().map(|n| (i, n)));
            let Some((entry, index)) = first_image(names) else { return Ok(None) };
            let mut file = zip.by_index(index).map_err(|e| Error::decode("zip", format!("{entry}: {e}")))?;
            if file.compressed_size() > archive_len {
                return Err(Error::decode("zip", format!("{entry}: compressed size is larger than the archive")));
            }
            let declared = file.size();
            let bytes = read_entry(&mut file, declared, MAX_ENTRY_BYTES)
                .map_err(|e| Error::decode("zip", format!("{entry}: {e}")))?;
            (entry, bytes)
        }
        Some(Kind::SevenZ) => {
            let fail = |e: sevenz_rust2::Error| Error::decode("7z", seven_z_error(e));
            let index = seven_z_index(&mut reader).map_err(fail)?;
            let names = index
                .files
                .iter()
                .enumerate()
                .filter(|(_, f)| f.has_stream && !f.is_directory())
                .map(|(i, f)| (i, f.name()));
            let Some((entry, target)) = first_image(names) else { return Ok(None) };
            let missing = || Error::decode("7z", format!("{entry}: not in the archive"));
            let block = index.stream_map.file_block_index[target].ok_or_else(missing)?;
            let target = &index.files[target];
            let password = sevenz_rust2::Password::empty();
            let mut found = None;
            // one thread, for the reason given in `seven_z_read`; the walk stops at the page
            sevenz_rust2::BlockDecoder::new_with_memory_limit(
                1,
                SEVEN_Z_DICTIONARY_KIB,
                block,
                &index,
                &password,
                &mut reader,
            )
            .for_each_entries(&mut |e, data| {
                if !std::ptr::eq(e, target) {
                    return Ok(true);
                }
                let bytes = read_entry(data, e.size(), MAX_ENTRY_BYTES)
                    .map_err(|err| std::io::Error::other(format!("{entry}: {err}")))?;
                found = Some(bytes);
                Ok(false)
            })
            .map_err(|e| Error::decode("7z", format!("{entry}: {}", seven_z_error(e))))?;
            (entry.clone(), found.ok_or_else(missing)?)
        }
        None => return Err(Error::UnsupportedFormat),
    };
    let name = entry.rsplit('/').next().unwrap_or(&entry).to_string();
    Ok(Some(Source::from_bytes(name, bytes)))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    /// The archive caches are one per process: tests that reset or inspect them take turns.
    pub(super) fn cache_turn() -> MutexGuard<'static, ()> {
        static TURN: Mutex<()> = Mutex::new(());
        let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        release_cache();
        turn
    }

    pub(super) fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let mut w = zip::ZipWriter::new(File::create(path).unwrap());
        for (name, data) in entries {
            if name.ends_with('/') {
                w.add_directory(*name, zip::write::SimpleFileOptions::default()).unwrap();
            } else {
                w.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
                w.write_all(data).unwrap();
            }
        }
        w.finish().unwrap();
    }

    #[test]
    fn lists_images_naturally_and_reads_entries() {
        let _turn = cache_turn();
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("Vol 1.cbz");
        make_zip(
            &cbz,
            &[
                ("ch10/", b""),
                ("ch10/01.png", b"ten"),
                ("ch2/10.jpg", b"two-ten"),
                ("ch2/2.jpg", b"two-two"),
                ("notes.txt", b"not an image"),
                ("__MACOSX/ch2/._2.jpg", b"resource fork"),
            ],
        );
        let pages = list_images(&cbz).unwrap();
        let names: Vec<_> =
            pages.iter().map(|p| p.strip_prefix(&cbz).unwrap().to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(names, ["ch2/2.jpg", "ch2/10.jpg", "ch10/01.png"]);

        let (archive, entry) = split(&pages[1]).unwrap();
        assert_eq!(archive, cbz);
        assert_eq!(entry, "ch2/10.jpg");
        let src = source_for(&pages[1]).unwrap();
        assert_eq!(&*src.read_all().unwrap(), b"two-ten");
        assert_eq!(src.extension().as_deref(), Some("jpg"));
    }

    #[test]
    fn real_files_are_not_split() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.png");
        std::fs::write(&f, b"x").unwrap();
        assert!(split(&f).is_none());
        assert!(source_for(&f).unwrap().path().is_some());
        assert!(split(&dir.path().join("missing.zip").join("x.png")).is_none(), "no such archive");
    }

    fn page_names(archive: &Path) -> Vec<String> {
        list_images(archive)
            .unwrap()
            .iter()
            .map(|p| p.strip_prefix(archive).unwrap().to_string_lossy().replace('\\', "/"))
            .collect()
    }

    #[test]
    fn backslash_names_open_and_escaping_names_are_left_out() {
        let _turn = cache_turn();
        let dir = tempfile::tempdir().unwrap();
        // a real file next to the archive that a `../` entry would otherwise reach
        std::fs::write(dir.path().join("outside.png"), b"outside").unwrap();
        let cbz = dir.path().join("book.cbz");
        make_zip(
            &cbz,
            &[
                ("ch1\\01.png", b"one"),
                ("../outside.png", b"evil"),
                ("ch1/../../x.png", b"evil"),
                ("/abs.png", b"evil"),
                ("C:/Windows/x.png", b"evil"),
                ("a:stream.png", b"evil"),
                ("ch1/./02.png", b"evil"),
                ("ch1//03.png", b"evil"),
            ],
        );
        assert_eq!(page_names(&cbz), ["ch1/01.png"]);
        let page = &list_images(&cbz).unwrap()[0];
        assert_eq!(&*source_for(page).unwrap().read_all().unwrap(), b"one");
    }

    #[test]
    fn clean_names() {
        assert_eq!(clean_name("a\\b\\c.jpg").as_deref(), Some("a/b/c.jpg"));
        assert_eq!(clean_name("dir/").as_deref(), Some("dir/"));
        assert!(matches!(clean_name("dir/a.jpg"), Some(Cow::Borrowed(_))), "no copy without backslashes");
        assert!(matches!(clean_name("dir\\a.jpg"), Some(Cow::Owned(_))), "backslashes are normalised");
        for bad in ["..\\x.jpg", "a/../x.jpg", "\\\\host\\share\\x.jpg", "D:x.jpg", ".", "", "a/./b.jpg"] {
            assert_eq!(clean_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn cover_and_list_images_pick_the_same_first_page_on_a_shuffled_archive() {
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("many.cbz");
        let n = 600usize;
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        // 37 is coprime with 600: every index is visited, in a shuffled order
        for i in 0..n {
            let idx = (i * 37) % n;
            entries.push((format!("ch{:02}/p{:03}.png", idx / 20, idx % 20), format!("payload-{idx}").into_bytes()));
        }
        entries.push(("notes.txt".into(), b"no".to_vec()));
        entries.push(("../evil.png".into(), b"evil".to_vec()));
        entries.push(("__MACOSX/ch00/._p000.png".into(), b"fork".to_vec()));
        entries.push(("ch00\\p999.png".into(), b"backslash".to_vec()));
        let refs: Vec<(&str, &[u8])> = entries.iter().map(|(name, data)| (name.as_str(), data.as_slice())).collect();
        make_zip(&cbz, &refs);

        let mut expected: Vec<String> = entries
            .iter()
            .filter_map(|(name, _)| clean_name(name).map(Cow::into_owned))
            .filter(|name| is_image_entry(name))
            .collect();
        expected.sort_by(|a, b| crate::natord::natural_cmp(a, b));
        expected.dedup();
        let listed: Vec<String> = page_names(&cbz);
        assert_eq!(listed, expected);

        let first = &listed[0];
        let src = cover(BufReader::new(File::open(&cbz).unwrap())).unwrap().unwrap();
        assert_eq!(src.display_name(), first.rsplit('/').next().unwrap());
        let expected_payload = entries
            .iter()
            .find(|(name, _)| clean_name(name).as_deref() == Some(first.as_str()))
            .map(|(_, data)| data.clone())
            .unwrap();
        assert_eq!(&*src.read_all().unwrap(), expected_payload.as_slice());
    }

    /// Byte offsets of every `sig` in `bytes`.
    fn find_all(bytes: &[u8], sig: u32) -> Vec<usize> {
        let sig = sig.to_le_bytes();
        (0..bytes.len().saturating_sub(4)).filter(|&i| bytes[i..i + 4] == sig).collect()
    }

    #[test]
    fn declared_sizes_past_the_limit_are_refused_before_allocating() {
        let _turn = cache_turn();
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("lie.cbz");
        let mut w = zip::ZipWriter::new(File::create(&cbz).unwrap());
        let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        w.start_file("p.png", stored).unwrap();
        w.write_all(b"abc").unwrap();
        w.finish().unwrap();
        // claim almost 4 GiB uncompressed in the local and the central header
        let mut bytes = std::fs::read(&cbz).unwrap();
        let huge = 0xFFFF_FFF0u32.to_le_bytes();
        for at in find_all(&bytes, 0x0403_4b50) {
            bytes[at + 22..at + 26].copy_from_slice(&huge);
        }
        for at in find_all(&bytes, 0x0201_4b50) {
            bytes[at + 24..at + 28].copy_from_slice(&huge);
        }
        std::fs::write(&cbz, bytes).unwrap();
        // listing fills the index cache; the read after it must still refuse the declared size
        assert_eq!(list_images(&cbz).unwrap(), [entry_path(&cbz, "p.png")]);
        let page = entry_path(&cbz, "p.png");
        for _ in 0..2 {
            let err = source_for(&page).expect_err("a 4 GiB claim is refused").to_string();
            assert!(err.contains("limit"), "{err}");
        }
    }

    #[test]
    fn decompression_is_cut_off_at_the_limit() {
        let _turn = cache_turn();
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("bomb.cbz");
        // 4 MiB of zeros deflate to a few kilobytes
        make_zip(&cbz, &[("p.png", &vec![0u8; 4 << 20])]);
        assert!(std::fs::metadata(&cbz).unwrap().len() < 64 * 1024);
        let cancel = CancelToken::never();
        let err = zip_read(&cbz, "p.png", 1 << 20, &cancel).expect_err("over the limit").to_string();
        assert!(err.contains("limit"), "{err}");
        assert_eq!(zip_read(&cbz, "p.png", 4 << 20, &cancel).unwrap().len(), 4 << 20, "exactly at the limit is fine");

        let mut short: &[u8] = &[1, 2, 3];
        assert!(read_entry(&mut short, 3, 3).is_ok());
        let mut long: &[u8] = &[1, 2, 3, 4];
        assert!(read_entry(&mut long, 1, 3).is_err(), "a header that understates the size is no way around it");
    }

    use std::time::{Duration, SystemTime};

    fn index_of(path: &Path) -> Arc<ZipIndex> {
        Arc::new(ZipIndex::new(open_zip(path).unwrap().metadata()))
    }

    #[test]
    fn listing_a_zip_populates_the_index_so_the_first_page_read_hits() {
        let _turn = cache_turn();
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("book.cbz");
        make_zip(&cbz, &[("p1.png", b"one"), ("p2.png", b"two")]);
        let pages = list_images(&cbz).unwrap();
        let id = ArchiveId::of(&cbz).unwrap();
        let cached = zip_index_cache().get(&id).expect("index cached while listing");
        assert_eq!(cached.metadata.len(), 2);
        assert_eq!(cached.names.get("p1.png"), Some(&0));
        assert_eq!(cached.names.get("p2.png"), Some(&1));
        assert_eq!(&*source_for(&pages[1]).unwrap().read_all().unwrap(), b"two");
        let again = zip_index_cache().get(&id).expect("reading kept the cached index");
        assert!(Arc::ptr_eq(&cached, &again), "reading did not parse the archive again");
    }

    #[test]
    fn zip_lookup_prefers_exact_raw_name_over_cleaned_backslash_name() {
        let _turn = cache_turn();
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("both.cbz");
        make_zip(&cbz, &[("ch1\\01.png", b"backslash"), ("ch1/01.png", b"slash")]);
        assert_eq!(page_names(&cbz), ["ch1/01.png"]);
        // cold index parse, then the cached lookup: both pick the exact raw name as `index_for_name` did
        for _ in 0..2 {
            let got = source_for(&entry_path(&cbz, "ch1/01.png")).unwrap().read_all().unwrap();
            assert_eq!(&*got, b"slash");
        }
    }

    #[test]
    fn the_archive_is_not_locked_between_reads_and_can_be_deleted_replaced_or_renamed() {
        let _turn = cache_turn();
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("book.cbz");
        make_zip(&cbz, &[("p.png", b"one")]);
        assert_eq!(list_images(&cbz).unwrap(), [entry_path(&cbz, "p.png")]);
        assert_eq!(&*source_for(&entry_path(&cbz, "p.png")).unwrap().read_all().unwrap(), b"one");
        // on Windows an open handle would make this fail; the cache only keeps metadata
        std::fs::remove_file(&cbz).expect("archive must not be held open after a read");
        let readable = |p: &Path| source_for(p).ok().and_then(|s| s.read_all().ok()).is_some();
        assert!(!readable(&entry_path(&cbz, "p.png")));
        // a new archive at the same path must be read afresh, not through the old snapshot
        make_zip(&cbz, &[("p.png", b"two"), ("q.png", b"extra")]);
        assert_eq!(&*source_for(&entry_path(&cbz, "p.png")).unwrap().read_all().unwrap(), b"two");
        assert!(source_for(&entry_path(&cbz, "nope.png")).is_err());
        let moved = dir.path().join("moved.cbz");
        assert_eq!(list_images(&cbz).unwrap().len(), 2);
        std::fs::rename(&cbz, &moved).expect("archive must not be held open while cached");
        assert!(!readable(&entry_path(&cbz, "p.png")), "old path is gone");
        assert_eq!(&*source_for(&entry_path(&moved, "p.png")).unwrap().read_all().unwrap(), b"two");
    }

    #[test]
    fn an_edited_archive_invalidates_the_cached_index() {
        let _turn = cache_turn();
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("book.cbz");
        make_zip(&cbz, &[("p.png", b"one")]);
        assert_eq!(&*source_for(&entry_path(&cbz, "p.png")).unwrap().read_all().unwrap(), b"one");

        // different content and length
        make_zip(&cbz, &[("p.png", b"replacement with a different length")]);
        let file = std::fs::OpenOptions::new().write(true).open(&cbz).unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(5)).unwrap();
        drop(file);
        assert_eq!(
            &*source_for(&entry_path(&cbz, "p.png")).unwrap().read_all().unwrap(),
            b"replacement with a different length"
        );

        // same content length, different bytes, changed mtime
        make_zip(&cbz, &[("p.png", b"two")]);
        let file = std::fs::OpenOptions::new().write(true).open(&cbz).unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(10)).unwrap();
        drop(file);
        assert_eq!(&*source_for(&entry_path(&cbz, "p.png")).unwrap().read_all().unwrap(), b"two");

        let err = source_for(&entry_path(&cbz, "missing.png")).expect_err("missing").to_string();
        assert!(err.contains("not in the archive"), "{err}");
    }

    #[test]
    fn corrupt_encrypted_and_truncated_zips_are_refused() {
        let _turn = cache_turn();
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.cbz");
        make_zip(&good, &[("p.png", b"secret")]);
        let bytes = std::fs::read(&good).unwrap();

        // set the encrypted flag in both the local and the central header
        let mut locked_bytes = bytes.clone();
        for at in find_all(&locked_bytes, 0x0403_4b50) {
            let flags = u16::from_le_bytes([locked_bytes[at + 6], locked_bytes[at + 7]]) | 1;
            locked_bytes[at + 6..at + 8].copy_from_slice(&flags.to_le_bytes());
        }
        for at in find_all(&locked_bytes, 0x0201_4b50) {
            let flags = u16::from_le_bytes([locked_bytes[at + 8], locked_bytes[at + 9]]) | 1;
            locked_bytes[at + 8..at + 10].copy_from_slice(&flags.to_le_bytes());
        }
        let locked = dir.path().join("locked.cbz");
        std::fs::write(&locked, &locked_bytes).unwrap();
        let err = source_for(&entry_path(&locked, "p.png")).expect_err("encrypted").to_string().to_lowercase();
        assert!(err.contains("password") || err.contains("encrypt"), "{err}");

        let truncated = dir.path().join("truncated.cbz");
        std::fs::write(&truncated, &bytes[..bytes.len() / 2]).unwrap();
        assert!(list_images(&truncated).is_err());
        assert!(source_for(&entry_path(&truncated, "p.png")).is_err());

        let junk = dir.path().join("junk.cbz");
        std::fs::write(&junk, b"PK\x03\x04 not really a zip").unwrap();
        assert!(list_images(&junk).is_err());
        assert!(source_for(&entry_path(&junk, "p.png")).is_err());
    }

    #[test]
    fn a_cancelled_zip_read_stops_and_says_so() {
        let _turn = cache_turn();
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("book.cbz");
        make_zip(&cbz, &[("p1.png", b"one"), ("p2.png", b"two")]);
        let cancel = CancelToken::new();
        cancel.cancel();
        let err = source_for_cancellable(&entry_path(&cbz, "p1.png"), &cancel).expect_err("cancelled");
        assert!(matches!(err, Error::Cancelled), "{err}");
        let id = ArchiveId::of(&cbz).unwrap();
        assert!(zip_index_cache().get(&id).is_none(), "a cancelled read parses nothing");

        assert_eq!(&*source_for(&entry_path(&cbz, "p1.png")).unwrap().read_all().unwrap(), b"one");
        let err = source_for_cancellable(&entry_path(&cbz, "p2.png"), &cancel).expect_err("cancelled");
        assert!(matches!(err, Error::Cancelled), "{err}");
    }

    #[test]
    fn a_cancelled_read_stops_between_chunks() {
        struct CancelOnRead<'a> {
            token: &'a CancelToken,
            reads: usize,
        }
        impl Read for CancelOnRead<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.reads += 1;
                self.token.cancel();
                let n = buf.len().min(1024);
                buf[..n].fill(7);
                Ok(n)
            }
        }
        let token = CancelToken::new();
        let mut reader = CancelOnRead { token: &token, reads: 0 };
        let mut checks = 0;
        let err = read_entry_until(&mut reader, 100_000, 1 << 20, || {
            checks += 1;
            if token.is_cancelled() { Err(std::io::Error::other("operation cancelled")) } else { Ok(()) }
        })
        .expect_err("cancelled after the first chunk");
        assert_eq!(err.to_string(), "operation cancelled");
        assert_eq!(reader.reads, 1, "the loop stopped before reading another chunk");
        assert_eq!(checks, 2, "the check ran before the first and before the second read");
    }

    #[test]
    fn concurrent_zip_reads_share_the_cached_index() {
        let _turn = cache_turn();
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.cbz");
        let b = dir.path().join("b.cbz");
        make_zip(&a, &[("p1.png", b"a1"), ("p2.png", b"a2"), ("p3.png", b"a3"), ("p4.png", b"a4")]);
        make_zip(&b, &[("q1.png", b"b1"), ("q2.png", b"b2")]);
        let mut pages = Vec::new();
        for i in 1..=4 {
            pages.push((entry_path(&a, &format!("p{i}.png")), format!("a{i}")));
        }
        for i in 1..=2 {
            pages.push((entry_path(&b, &format!("q{i}.png")), format!("b{i}")));
        }
        // the cache starts empty: all four threads race to parse the same two archives
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let pages = &pages;
                scope.spawn(move || {
                    for _ in 0..20 {
                        for (path, want) in pages {
                            let got = source_for(path).unwrap().read_all().unwrap();
                            assert_eq!(&*got, want.as_bytes());
                        }
                    }
                });
            }
        });
        let cache = zip_index_cache();
        assert!(cache.entries.len() <= ZIP_INDEX_MAX_ARCHIVES);
        assert!(cache.total_entries <= ZIP_INDEX_MAX_ENTRIES);
    }

    #[test]
    fn the_zip_index_cache_is_bounded_and_evicts_the_least_recently_used() {
        let dir = tempfile::tempdir().unwrap();
        let archive = |name: &str, entries: usize| -> (ArchiveId, Arc<ZipIndex>) {
            let path = dir.path().join(name);
            let names: Vec<String> = (0..entries).map(|i| format!("p{i}.png")).collect();
            let data: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), b"x".as_slice())).collect();
            make_zip(&path, &data);
            (ArchiveId::of(&path).unwrap(), index_of(&path))
        };
        let mut cache = ZipIndexCache { max_archives: 2, max_entries: 7, ..Default::default() };
        let (id_a, a) = archive("a.cbz", 3);
        let (id_b, b) = archive("b.cbz", 3);
        let (id_c, c) = archive("c.cbz", 4);
        let (id_d, d) = archive("d.cbz", 3);
        cache.insert(id_a.clone(), a);
        cache.insert(id_b.clone(), b);
        assert_eq!(cache.total_entries, 6);
        assert!(cache.get(&id_a).is_some(), "a is now the most recently used");
        cache.insert(id_c.clone(), c);
        assert!(cache.get(&id_b).is_none(), "b was the least recently used archive");
        assert!(cache.get(&id_a).is_some() && cache.get(&id_c).is_some());
        assert_eq!(cache.total_entries, 7);
        cache.insert(id_d.clone(), d);
        assert!(cache.get(&id_a).is_none(), "a was the least recently used archive");
        assert!(cache.get(&id_c).is_some() && cache.get(&id_d).is_some());
        assert_eq!(cache.total_entries, 7);
        assert_eq!(cache.total_entries, cache.entries.values().map(|entry| entry.index.metadata.len()).sum::<usize>());

        // the entry cap evicts even when the archive count has room
        let mut small = ZipIndexCache { max_archives: 8, max_entries: 5, ..Default::default() };
        let (id_x, x) = archive("x.cbz", 3);
        let (id_y, y) = archive("y.cbz", 3);
        small.insert(id_x.clone(), x);
        small.insert(id_y.clone(), y);
        assert!(small.get(&id_x).is_none());
        assert!(small.get(&id_y).is_some());
        assert_eq!(small.total_entries, 3);

        // an archive larger than the whole budget is not cached, and leaves the current entries alone
        let (id_big, big) = archive("big.cbz", 6);
        small.insert(id_big.clone(), big);
        assert!(small.get(&id_big).is_none());
        assert!(small.get(&id_y).is_some());
        assert_eq!(small.total_entries, 3);
    }

    #[test]
    fn inserting_a_new_version_of_the_same_path_drops_the_stale_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.cbz");
        make_zip(&path, &[("p.png", b"one")]);
        let old_id = ArchiveId::of(&path).unwrap();
        let mut cache = ZipIndexCache::default();
        cache.insert(old_id.clone(), index_of(&path));
        make_zip(&path, &[("p.png", b"two"), ("q.png", b"two")]);
        let new_id = ArchiveId::of(&path).unwrap();
        assert_ne!(old_id, new_id);
        cache.insert(new_id.clone(), index_of(&path));
        assert!(cache.get(&old_id).is_none());
        assert!(cache.get(&new_id).is_some());
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.total_entries, 2);
    }

    #[test]
    fn browsing_many_archives_keeps_the_cache_bounded() {
        let _turn = cache_turn();
        let dir = tempfile::tempdir().unwrap();
        let mut archives = Vec::new();
        for n in 0..12 {
            let cbz = dir.path().join(format!("book-{n}.cbz"));
            let data = format!("page-{n}");
            make_zip(&cbz, &[("p.png", data.as_bytes())]);
            let pages = list_images(&cbz).unwrap();
            assert_eq!(&*source_for(&pages[0]).unwrap().read_all().unwrap(), data.as_bytes());
            archives.push(cbz);
        }
        {
            let cache = zip_index_cache();
            assert!(cache.entries.len() <= ZIP_INDEX_MAX_ARCHIVES, "{} entries", cache.entries.len());
            assert!(cache.total_entries <= ZIP_INDEX_MAX_ENTRIES);
            assert_eq!(
                cache.total_entries,
                cache.entries.values().map(|entry| entry.index.metadata.len()).sum::<usize>()
            );
        }
        // an early archive was evicted; it still reads correctly by parsing afresh
        let first = &archives[0];
        assert_eq!(&*source_for(&entry_path(first, "p.png")).unwrap().read_all().unwrap(), b"page-0");
    }
}

#[cfg(test)]
mod seven_z_tests {
    use super::tests::make_zip;
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/archive").join(name)
    }

    /// The archive caches are one per process: these tests take turns with the ZIP tests.
    fn exclusive() -> MutexGuard<'static, ()> {
        super::tests::cache_turn()
    }

    fn cached_names() -> Vec<String> {
        let cache = seven_z_cache();
        let mut names: Vec<String> = cache.entries.keys().cloned().collect();
        names.sort();
        assert_eq!(cache.bytes, cache.entries.values().map(|(b, _)| b.len()).sum::<usize>(), "byte count");
        names
    }

    fn page(archive: &Path, n: u32) -> PathBuf {
        archive.join(format!("p{n:02}.png"))
    }

    /// `testdata/archive/book.cb7` holds p10.png ("ten"), p2.png ("two") and readme.txt ("no"),
    /// written by `sevenz_rust2::ArchiveWriter`. It and the others here are committed rather
    /// than written by the test so the 7z writer (the crate's `compress` feature) stays out of
    /// every build: a test-only feature would compile this crate and everything above it twice.
    #[test]
    fn seven_z_pages_list_and_read() {
        let _turn = exclusive();
        let cb7 = fixture("book.cb7");
        assert!(is_archive(&cb7));
        let pages = list_images(&cb7).unwrap();
        let names: Vec<_> = pages.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["p2.png", "p10.png"]);
        assert_eq!(&*source_for(&pages[1]).unwrap().read_all().unwrap(), b"ten");
        assert!(source_for(&cb7.join("missing.png")).is_err());
    }

    /// `pages.cb7`: p01.png … p10.png ("page 01" …), one compression block each (7-Zip, -ms=off).
    #[test]
    fn a_non_solid_archive_decompresses_only_the_page_asked_for() {
        let _turn = exclusive();
        let cb7 = fixture("pages.cb7");
        assert_eq!(&*source_for(&page(&cb7, 3)).unwrap().read_all().unwrap(), b"page 03");
        assert_eq!(cached_names(), ["p03.png"], "no other block was decompressed");
        assert_eq!(&*source_for(&page(&cb7, 10)).unwrap().read_all().unwrap(), b"page 10");
        assert_eq!(cached_names(), ["p03.png", "p10.png"]);
    }

    /// `solid.cb7`: the same ten pages in one solid block (7-Zip, -ms=on).
    #[test]
    fn a_solid_block_is_read_up_to_a_few_pages_past_the_one_asked_for() {
        let _turn = exclusive();
        let cb7 = fixture("solid.cb7");
        assert_eq!(&*source_for(&page(&cb7, 2)).unwrap().read_all().unwrap(), b"page 02");
        let want: Vec<String> = (1..=2 + SEVEN_Z_READ_AHEAD as u32).map(|n| format!("p{n:02}.png")).collect();
        assert_eq!(cached_names(), want, "the pages before it and the read-ahead, not the rest of the block");
        // a page in the read-ahead is a hit; the next pass keeps going from where it is needed
        assert_eq!(&*source_for(&page(&cb7, 5)).unwrap().read_all().unwrap(), b"page 05");
        assert_eq!(&*source_for(&page(&cb7, 10)).unwrap().read_all().unwrap(), b"page 10");
        assert_eq!(cached_names().len(), 10);
        // reading it all again finds everything kept, counted once
        for n in 1..=10 {
            assert_eq!(&*source_for(&page(&cb7, n)).unwrap().read_all().unwrap(), format!("page {n:02}").as_bytes());
        }
        assert_eq!(cached_names().len(), 10);
    }

    #[test]
    fn a_cancelled_read_stops_and_says_so() {
        let _turn = exclusive();
        let cb7 = fixture("solid.cb7");
        let cancel = CancelToken::new();
        cancel.cancel();
        let err = source_for_cancellable(&page(&cb7, 9), &cancel).expect_err("cancelled");
        assert!(matches!(err, Error::Cancelled), "{err}");
        assert!(cached_names().is_empty(), "nothing decompressed");
    }

    /// `header-bomb.cb7`: 9.6 KB whose LZMA-compressed header (the stream of 64 MiB of zeros
    /// made by 7-Zip, `-m0=LZMA:d=1m`) declares and really decompresses to 64 MiB. Built by hand:
    /// start header, that packed stream, and an encoded header naming one LZMA folder of
    /// 64 MiB. Unbounded, opening it would decompress all of that before parsing a byte.
    #[test]
    fn a_7z_header_that_decompresses_past_the_limit_is_refused() {
        let _turn = exclusive();
        let cb7 = fixture("header-bomb.cb7");
        let err = list_images(&cb7).expect_err("over the header limit").to_string();
        assert!(err.contains(&format!("over the {SEVEN_Z_HEADER_KIB} KiB limit")), "{err}");
        let err = source_for(&cb7.join("p.png")).expect_err("over the header limit").to_string();
        assert!(err.contains("limit"), "{err}");
    }

    /// `huge-dictionary.cb7`: two pages (7-Zip, LZMA2, `-mhc=off`) whose LZMA2 dictionary
    /// property was raised to 4 GiB, with the header checksums fixed. The data still decodes
    /// with a small dictionary, so only the limit can refuse it.
    #[test]
    fn a_7z_block_asking_for_a_dictionary_past_the_limit_is_refused() {
        let _turn = exclusive();
        let cb7 = fixture("huge-dictionary.cb7");
        assert_eq!(page_names(&cb7), ["p1.png", "p2.png"], "the header itself is fine");
        let err = source_for(&cb7.join("p1.png")).expect_err("over the dictionary limit").to_string();
        assert!(err.contains(&format!("over the {SEVEN_Z_DICTIONARY_KIB} KiB limit")), "{err}");
    }

    /// `header-lzma2-16m.cb7`: p1.png ("one") and p2.png ("two") (7-Zip, `-mhc=off`), the
    /// header then moved into an LZMA2 stream (one stored chunk) whose dictionary property says
    /// 16 MiB, as py7zr writes every header by default (LZMA2 preset 7). Decoding it needs
    /// 16 488 KiB, more than the 16 MiB of header it may produce, so the header limit has to
    /// leave room for the decoder too.
    #[test]
    fn a_7z_header_compressed_with_a_16_mib_dictionary_opens() {
        let _turn = exclusive();
        let cb7 = fixture("header-lzma2-16m.cb7");
        assert_eq!(page_names(&cb7), ["p1.png", "p2.png"]);
        assert_eq!(&*source_for(&cb7.join("p2.png")).unwrap().read_all().unwrap(), b"two");
    }

    #[test]
    fn a_7z_header_at_the_limit_parses_into_a_bounded_index() {
        // every file of the index costs one entry per header byte at worst
        let worst = SEVEN_Z_HEADER_KIB as u64 * 1024 * std::mem::size_of::<sevenz_rust2::ArchiveEntry>() as u64;
        // the bound the docs give (about 1.7 GB); an `ArchiveEntry` that grows would break it
        assert!(worst <= 1750 * 1000 * 1000, "{worst} bytes");
    }

    fn page_names(archive: &Path) -> Vec<String> {
        list_images(archive).unwrap().iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn the_cache_drops_the_least_recently_used_pages_first() {
        let mut cache = SevenZCache::default();
        let big = |n: usize| -> Arc<[u8]> { vec![0u8; n].into() };
        let third = SEVEN_Z_CACHE_BYTES / 3;
        cache.insert("a".into(), big(third));
        cache.insert("b".into(), big(third));
        cache.insert("c".into(), big(third));
        assert!(cache.get("a").is_some(), "a is now the most recently used");
        cache.insert("d".into(), big(third));
        let mut names: Vec<&str> = cache.entries.keys().map(String::as_str).collect();
        names.sort();
        assert_eq!(names, ["a", "c", "d"]);
        cache.insert("d".into(), big(10));
        assert_eq!(cache.bytes, 2 * third + 10, "a replaced entry is not counted twice");
    }

    #[test]
    fn the_cover_is_the_first_page_in_natural_order() {
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("book.cbz");
        make_zip(
            &cbz,
            &[
                ("notes.txt", b"no"),
                ("ch10/01.png", b"ten"),
                ("ch2/10.png", b"two-ten"),
                ("ch2/9.png", b"two-nine"),
                ("__MACOSX/ch1/._01.png", b"fork"),
            ],
        );
        let cover_of = |path: &Path| cover(BufReader::new(File::open(path).unwrap()));
        let src = cover_of(&cbz).unwrap().unwrap();
        assert_eq!(src.display_name(), "9.png");
        assert_eq!(&*src.read_all().unwrap(), b"two-nine");
        // the same page the viewer opens first
        assert_eq!(list_images(&cbz).unwrap()[0], entry_path(&cbz, "ch2/9.png"));

        // 7z, solid and not: whatever block the first page is in
        let _turn = exclusive();
        for (name, first) in [("book.cb7", &b"two"[..]), ("pages.cb7", b"page 01"), ("solid.cb7", b"page 01")] {
            let src = cover_of(&fixture(name)).unwrap().unwrap();
            assert_eq!(&*src.read_all().unwrap(), first, "{name}");
        }
        assert!(cached_names().is_empty(), "the viewer's page cache is not filled");

        // no image at all, and something that is not an archive
        let empty = dir.path().join("text.cbz");
        make_zip(&empty, &[("readme.txt", b"no"), ("dir/", b"")]);
        assert!(cover_of(&empty).unwrap().is_none());
        let not = dir.path().join("not.cbz");
        std::fs::write(&not, b"plain text").unwrap();
        assert!(matches!(cover_of(&not), Err(Error::UnsupportedFormat)));
        // a hostile header is refused within its limits, as when browsing
        assert!(cover_of(&fixture("header-bomb.cb7")).is_err());
        assert!(is_archive_content(b"PK\x03\x04rest") && is_archive_content(&[b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C]));
        assert!(!is_archive_content(b"\x89PNG") && !is_archive_content(b""));
    }
}

use std::fs::File;
use std::io::{self, BufRead, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{Error, Result};

/// Largest encoded source [`Source::read_all`] will load into memory at once (1 GiB).
///
/// Matches the archive entry and thumbnail size caps so a misnamed or hostile multi-gigabyte
/// file fails cleanly instead of exhausting memory during probing or decoding.
pub const MAX_SOURCE_BYTES: u64 = 1024 * 1024 * 1024;

/// Where image bytes come from. Codecs never touch the filesystem directly, so archive entries,
/// clipboard data and dropped buffers can later go through the same decoders.
#[derive(Clone, Debug)]
pub struct Source {
    kind: SourceKind,
}

#[derive(Clone, Debug)]
enum SourceKind {
    File(PathBuf),
    Memory { name: String, bytes: Arc<[u8]> },
}

impl Source {
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        Self { kind: SourceKind::File(path.into()) }
    }

    pub fn from_bytes(name: impl Into<String>, bytes: impl Into<Arc<[u8]>>) -> Self {
        Self { kind: SourceKind::Memory { name: name.into(), bytes: bytes.into() } }
    }

    /// The file path, for file-backed sources.
    pub fn path(&self) -> Option<&Path> {
        match &self.kind {
            SourceKind::File(p) => Some(p),
            SourceKind::Memory { .. } => None,
        }
    }

    /// The bytes directly, for memory-backed sources (zero copy).
    pub fn as_slice(&self) -> Option<&[u8]> {
        match &self.kind {
            SourceKind::Memory { bytes, .. } => Some(bytes),
            SourceKind::File(_) => None,
        }
    }

    /// Name shown to the user (file name, or the name given to an in-memory source).
    pub fn display_name(&self) -> String {
        match &self.kind {
            SourceKind::File(p) => {
                p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
            }
            SourceKind::Memory { name, .. } => name.clone(),
        }
    }

    /// Lowercase extension without the dot, if the name has one.
    pub fn extension(&self) -> Option<String> {
        let name = match &self.kind {
            SourceKind::File(p) => return p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()),
            SourceKind::Memory { name, .. } => name,
        };
        Path::new(name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase())
    }

    /// Reads at most `max` leading bytes (for format sniffing). Shorter files return fewer bytes.
    pub fn read_head(&self, max: usize) -> Result<Vec<u8>> {
        match &self.kind {
            SourceKind::File(p) => {
                let mut buf = Vec::with_capacity(max);
                File::open(p)?.take(max as u64).read_to_end(&mut buf)?;
                Ok(buf)
            }
            SourceKind::Memory { bytes, .. } => Ok(bytes[..bytes.len().min(max)].to_vec()),
        }
    }

    /// A buffered, seekable reader over the content. Header probes use this so they only
    /// touch the bytes they need.
    ///
    /// A file named `.tif`/`.tiff` gets a larger read-ahead buffer, because the TIFF decoder
    /// seeks to every strip before reading it (see [`FileBuffer`]); the first fill is still
    /// [`DEFAULT_BUFFER`] bytes, so a header probe reads the same bytes as before. Other files
    /// keep the default 64 KiB `BufReader` behavior so no other format reads more bytes.
    pub fn reader(&self) -> Result<SourceReader> {
        let capacity = match &self.kind {
            SourceKind::File(p) if is_tiff_path(p) => TIFF_BUFFER,
            _ => DEFAULT_BUFFER,
        };
        match &self.kind {
            SourceKind::File(p) => Ok(SourceReader::File(FileBuffer::new(File::open(p)?, capacity))),
            SourceKind::Memory { bytes, .. } => Ok(SourceReader::Memory(Cursor::new(bytes.clone()))),
        }
    }

    /// The whole encoded content, capped at [`MAX_SOURCE_BYTES`]. File sources are read on every
    /// call (the OS page cache makes repeats cheap); nothing is retained here, so memory
    /// accounting stays with the caller.
    pub fn read_all(&self) -> Result<Arc<[u8]>> {
        self.read_all_limited(MAX_SOURCE_BYTES)
    }

    /// Reads the whole encoded content if it does not exceed `max_bytes`.
    pub fn read_all_limited(&self, max_bytes: u64) -> Result<Arc<[u8]>> {
        match &self.kind {
            SourceKind::File(p) => {
                let file = File::open(p)?;
                let len = file.metadata()?.len();
                if len > max_bytes {
                    return Err(Error::decode(
                        "source",
                        format!("file is {len} bytes, over the {max_bytes}-byte limit"),
                    ));
                }
                let mut bytes = Vec::new();
                if let Ok(cap) = usize::try_from(len) {
                    bytes
                        .try_reserve_exact(cap)
                        .map_err(|_| Error::decode("source", format!("cannot allocate {len} bytes for file")))?;
                }
                file.take(max_bytes.saturating_add(1)).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > max_bytes {
                    return Err(Error::decode("source", format!("file exceeds the {max_bytes}-byte limit")));
                }
                Ok(bytes.into())
            }
            SourceKind::Memory { bytes, .. } => {
                if bytes.len() as u64 > max_bytes {
                    return Err(Error::decode(
                        "source",
                        format!("input is {} bytes, over the {max_bytes}-byte limit", bytes.len()),
                    ));
                }
                Ok(bytes.clone())
            }
        }
    }

    /// Size of the encoded content in bytes.
    pub fn len(&self) -> Result<u64> {
        match &self.kind {
            SourceKind::File(p) => Ok(std::fs::metadata(p)?.len()),
            SourceKind::Memory { bytes, .. } => Ok(bytes.len() as u64),
        }
    }

    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
}

/// Default read-ahead of a file reader (the same 64 KiB as a `BufReader`).
const DEFAULT_BUFFER: usize = 64 * 1024;

/// Read-ahead buffer of a TIFF file. 256 KiB was the smallest measured size that reached the
/// whole-file-reading speed on a slow share (24mp_lzw.tif at RTT 20 ms: 64 KiB 2.17 s, 256 KiB
/// 1.50 s, 1 MiB 1.11 s); 1 MiB made leaving the image slower at 100 Mbit/s, 256 KiB did not.
const TIFF_BUFFER: usize = 256 * 1024;

fn is_tiff_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tif") || e.eq_ignore_ascii_case("tiff"))
}

/// A file with a read-ahead buffer that survives seeks within the buffered bytes. `BufReader`
/// throws its buffer away on every `seek`, which defeats the operating system's sequential
/// read-ahead for formats that seek to each block before reading it (TIFF strips).
pub struct FileBuffer {
    file: File,
    /// Logical position of the next byte to be read.
    pos: u64,
    /// Logical position of `buf[0]`.
    base: u64,
    buf: Vec<u8>,
    /// Number of valid bytes in `buf`.
    len: usize,
    /// Index in `buf` of the next unread byte.
    at: usize,
    /// Size of the first fill (so probes read no more than before).
    initial: usize,
    /// Largest fill after the first one.
    max: usize,
    filled_once: bool,
    /// Keep the buffer on seeks that land inside it (only the larger-buffer TIFF reader does;
    /// the default 64 KiB reader behaves exactly like a `BufReader` so other formats read the
    /// same bytes as before).
    preserve_seeks: bool,
}

impl FileBuffer {
    fn new(file: File, capacity: usize) -> Self {
        let max = capacity.max(DEFAULT_BUFFER);
        Self {
            file,
            pos: 0,
            base: 0,
            buf: vec![0; DEFAULT_BUFFER.min(max)],
            len: 0,
            at: 0,
            initial: DEFAULT_BUFFER.min(max),
            max,
            filled_once: false,
            preserve_seeks: capacity > DEFAULT_BUFFER,
        }
    }

    /// The file itself, for a caller that does its own positioned reads. Like
    /// `BufReader::into_inner`, it drops the buffered bytes, so the file's own position is not
    /// the logical one.
    pub fn into_inner(self) -> File {
        self.file
    }

    fn fill_limit(&self) -> usize {
        if self.filled_once { self.max } else { self.initial }
    }

    fn refill(&mut self) -> io::Result<()> {
        debug_assert!(self.at >= self.len);
        self.base = self.pos;
        self.at = 0;
        self.len = 0;
        let limit = self.fill_limit();
        if self.buf.len() < limit {
            self.buf.resize(limit, 0);
        }
        let n = self.file.read(&mut self.buf[..limit])?;
        self.len = n;
        self.filled_once = true;
        Ok(())
    }

    fn seek_to(&mut self, target: u64) -> io::Result<u64> {
        let end = self.base.saturating_add(self.len as u64);
        if self.preserve_seeks && target >= self.base && target <= end {
            // Inside the buffered bytes (forward or back): no system call, and the next read
            // stays sequential on the file, keeping the OS read-ahead alive.
            self.at = (target - self.base) as usize;
            self.pos = target;
            Ok(target)
        } else {
            let p = self.file.seek(SeekFrom::Start(target))?;
            self.pos = p;
            self.base = p;
            self.at = 0;
            self.len = 0;
            Ok(p)
        }
    }
}

impl Read for FileBuffer {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.at >= self.len {
            let limit = self.fill_limit();
            if buf.len() >= limit {
                // A large read bypasses the buffer and goes straight to the file (like BufReader).
                let n = self.file.read(buf)?;
                self.pos += n as u64;
                self.base = self.pos;
                self.at = 0;
                self.len = 0;
                return Ok(n);
            }
            self.refill()?;
        }
        let available = &self.buf[self.at..self.len];
        if available.is_empty() {
            return Ok(0);
        }
        let n = available.len().min(buf.len());
        buf[..n].copy_from_slice(&available[..n]);
        self.at += n;
        self.pos += n as u64;
        Ok(n)
    }
}

impl BufRead for FileBuffer {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.at >= self.len {
            self.refill()?;
        }
        Ok(&self.buf[self.at..self.len])
    }

    fn consume(&mut self, amt: usize) {
        let n = amt.min(self.len - self.at);
        self.at += n;
        self.pos += n as u64;
    }
}

impl Seek for FileBuffer {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match to {
            SeekFrom::Start(target) => self.seek_to(target),
            SeekFrom::Current(delta) => {
                let target = i128::from(self.pos) + i128::from(delta);
                if target < 0 {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid seek to a negative position"));
                }
                let Ok(target) = u64::try_from(target) else {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid seek past the address space"));
                };
                self.seek_to(target)
            }
            SeekFrom::End(delta) => {
                let p = self.file.seek(SeekFrom::End(delta))?;
                self.pos = p;
                self.base = p;
                self.at = 0;
                self.len = 0;
                Ok(p)
            }
        }
    }
}

/// Reader returned by [`Source::reader`]; implements `Read`, `BufRead` and `Seek`.
pub enum SourceReader {
    File(FileBuffer),
    Memory(Cursor<Arc<[u8]>>),
}

impl Read for SourceReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            SourceReader::File(r) => r.read(buf),
            SourceReader::Memory(r) => r.read(buf),
        }
    }
}

impl BufRead for SourceReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        match self {
            SourceReader::File(r) => r.fill_buf(),
            SourceReader::Memory(r) => r.fill_buf(),
        }
    }

    fn consume(&mut self, amt: usize) {
        match self {
            SourceReader::File(r) => r.consume(amt),
            SourceReader::Memory(r) => r.consume(amt),
        }
    }
}

impl Seek for SourceReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match self {
            SourceReader::File(r) => r.seek(to),
            SourceReader::Memory(r) => r.seek(to),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_reads_and_seeks() {
        let s = Source::from_bytes("x.bin", b"0123456789".to_vec());
        let mut r = s.reader().unwrap();
        r.seek(SeekFrom::Start(4)).unwrap();
        let mut buf = String::new();
        r.read_to_string(&mut buf).unwrap();
        assert_eq!(buf, "456789");
    }

    #[test]
    fn random_seek_and_read_matches_a_cursor() {
        let dir = std::env::temp_dir().join(format!("iv-core-seek-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut data = Vec::with_capacity(400_000);
        let mut state = 0x1234_5678u32;
        for _ in 0..400_000 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            data.push((state >> 24) as u8);
        }
        let plain = dir.join("data.bin");
        std::fs::write(&plain, &data).unwrap();
        let tiff = dir.join("data.tif");
        std::fs::write(&tiff, &data).unwrap();
        for (capacity, path) in [(DEFAULT_BUFFER, &plain), (TIFF_BUFFER, &tiff)] {
            let mut file = Source::from_path(path).reader().unwrap();
            let mut cursor = Cursor::new(data.as_slice());
            let mut seed = 0x9e37_79b9u32;
            let mut rnd = move || {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                seed
            };
            for step in 0..4000 {
                let r = rnd();
                let to = match r % 5 {
                    0 => SeekFrom::Start(u64::from(rnd()) % 450_000),
                    1 => SeekFrom::Current(i64::from((rnd() % 40_000) as i32) - 20_000),
                    2 => SeekFrom::Current(i64::from((rnd() % 16) as i32) - 8),
                    3 => SeekFrom::End(i64::from((rnd() % 80_000) as i32) - 20_000),
                    _ => SeekFrom::End(i64::from((rnd() % 16) as i32) - 8),
                };
                let got = file.seek(to);
                let want = cursor.seek(to);
                let ok = got.is_ok();
                match (got, want) {
                    (Ok(g), Ok(w)) => assert_eq!(g, w, "capacity {capacity} step {step} seek {to:?}"),
                    (Err(g), Err(w)) => assert_eq!(g.kind(), w.kind(), "capacity {capacity} step {step} seek {to:?}"),
                    (g, w) => panic!("capacity {capacity} step {step} seek {to:?}: {g:?} vs {w:?}"),
                }
                if ok {
                    let n = (rnd() % 7000) as usize;
                    let mut a = vec![0u8; n];
                    let mut b = vec![0u8; n];
                    let ra = file.read_exact(&mut a);
                    let rb = cursor.read_exact(&mut b);
                    let (read_ok, err_kind) = match (&ra, &rb) {
                        (Ok(()), Ok(())) => {
                            assert_eq!(a, b, "capacity {capacity} step {step} read {n}");
                            (true, None)
                        }
                        (Err(ea), Err(eb)) => {
                            assert_eq!(ea.kind(), eb.kind(), "capacity {capacity} step {step} read {n}");
                            (false, Some(ea.kind()))
                        }
                        (a, b) => panic!("capacity {capacity} step {step} read {n}: {a:?} vs {b:?}"),
                    };
                    if read_ok {
                        let fp = file.stream_position().unwrap();
                        let cp = cursor.stream_position().unwrap();
                        assert_eq!(fp, cp, "capacity {capacity} step {step} seek {to:?} read {n}");
                    } else {
                        // A failed read leaves the position unspecified (Cursor clamps it to the
                        // end when it was past the end); resync both before the next operation.
                        let _ = err_kind;
                        cursor.seek(SeekFrom::Start(0)).unwrap();
                        file.seek(SeekFrom::Start(0)).unwrap();
                    }
                }
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn memory_source_head_and_extension() {
        let s = Source::from_bytes("Photo.JPG", vec![1u8, 2, 3, 4]);
        assert_eq!(s.read_head(2).unwrap(), vec![1, 2]);
        assert_eq!(s.read_head(10).unwrap(), vec![1, 2, 3, 4]);
        assert_eq!(s.extension().as_deref(), Some("jpg"));
        assert_eq!(s.len().unwrap(), 4);
        assert!(s.path().is_none());
    }

    #[test]
    fn file_source_reads_from_disk() {
        let dir = std::env::temp_dir().join(format!("iv-core-src-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.PNG");
        std::fs::write(&path, b"abcdef").unwrap();

        let s = Source::from_path(&path);
        assert_eq!(s.read_head(3).unwrap(), b"abc");
        assert_eq!(&*s.read_all().unwrap(), b"abcdef");
        assert_eq!(s.extension().as_deref(), Some("png"));
        assert_eq!(s.display_name(), "a.PNG");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_all_limited_enforces_cap_for_memory_and_files() {
        let mem = Source::from_bytes("a.bin", vec![7u8; 16]);
        assert_eq!(mem.read_all_limited(16).unwrap().len(), 16);
        assert!(matches!(mem.read_all_limited(15), Err(Error::Decode { codec: "source", .. })));

        struct TempFile(PathBuf);
        impl Drop for TempFile {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let path = std::env::temp_dir().join(format!("iv-core-source-limit-{}.bin", std::process::id()));
        std::fs::write(&path, vec![9u8; 32]).unwrap();
        let _guard = TempFile(path.clone());

        let file_src = Source::from_path(&path);
        assert_eq!(file_src.read_all_limited(32).unwrap().as_ref(), &[9u8; 32]);
        assert!(matches!(file_src.read_all_limited(31), Err(Error::Decode { codec: "source", .. })));
    }
}

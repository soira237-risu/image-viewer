//! Bounded, seekable reads over a [`Source`] for container headers.
//!
//! Metadata walks (PNG chunks, JPEG segments, RIFF chunks, ISOBMFF boxes) only need the
//! headers and the few metadata chunks; streaming them avoids loading multi-gigabyte image data
//! into memory just to skip it.
//!
//! Skipping is adaptive: gaps up to [`READ_THROUGH_MAX`] are read through in large blocks (so a
//! PNG with many small `IDAT` chunks stays a few large reads), while larger gaps are seeked over
//! without reading their bytes. Small reads (chunk headers) only fill [`SMALL_READ`] bytes when
//! no input is buffered, so a header read after a seek does not pull a full block of the skipped
//! image data.

use std::fs::File;
use std::io::{self, BufRead, Cursor, Read, Seek, SeekFrom};
use std::sync::Arc;

use iv_core::{Source, SourceReader};

/// Size of one read-through block.
const READ_BUF: usize = 64 * 1024;
/// Bytes read when a small request (a chunk header) finds nothing buffered.
const SMALL_READ: usize = 256;
/// Gaps up to this size are read through; larger ones are seeked over.
const READ_THROUGH_MAX: u64 = 32 * 1024;

/// Counts the reads `SourceStream` issues, so tests can bound them.
#[cfg(test)]
mod stats {
    use std::cell::Cell;

    thread_local! {
        static COUNTS: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
    }

    pub(super) fn reset() {
        COUNTS.with(|c| c.set((0, 0)));
    }

    pub(super) fn record(bytes: usize) {
        COUNTS.with(|c| {
            let (reads, total) = c.get();
            c.set((reads + 1, total + bytes as u64));
        });
    }

    pub(super) fn get() -> (u64, u64) {
        COUNTS.with(Cell::get)
    }
}

enum Inner {
    File(File),
    Memory(Cursor<Arc<[u8]>>),
}

impl Inner {
    fn is_memory(&self) -> bool {
        matches!(self, Inner::Memory(_))
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = match self {
            Inner::File(f) => f.read(buf),
            Inner::Memory(c) => c.read(buf),
        };
        #[cfg(test)]
        if let Ok(n) = result {
            stats::record(n);
        }
        result
    }

    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            Inner::File(f) => f.seek(pos),
            Inner::Memory(c) => c.seek(pos),
        }
    }
}

pub(crate) struct SourceStream {
    inner: Inner,
    pos: u64,
    file_len: u64,
    /// Buffered bytes at `start..end`; their first byte is at `pos`.
    buf: Vec<u8>,
    start: usize,
    end: usize,
    /// Nothing has been read or positioned yet: the first fill reads a full block so all
    /// headers of a small file come in one read.
    first_fill: bool,
}

impl SourceStream {
    pub(crate) fn open(src: &Source) -> Option<Self> {
        // One open for a file source: ask the open handle for its length rather than doing a
        // second path metadata call.
        let (inner, file_len) = if let Some(path) = src.path() {
            let mut file = File::open(path).ok()?;
            let file_len = file.seek(SeekFrom::End(0)).ok()?;
            file.seek(SeekFrom::Start(0)).ok()?;
            (Inner::File(file), file_len)
        } else {
            let mut reader = src.reader().ok()?;
            let file_len = reader.seek(SeekFrom::End(0)).ok()?;
            reader.seek(SeekFrom::Start(0)).ok()?;
            match reader {
                SourceReader::Memory(cursor) => (Inner::Memory(cursor), file_len),
                SourceReader::File(buffered) => (Inner::File(buffered.into_inner()), file_len),
            }
        };
        Some(Self { inner, pos: 0, file_len, buf: Vec::new(), start: 0, end: 0, first_fill: true })
    }

    pub(crate) fn file_len(&self) -> u64 {
        self.file_len
    }

    pub(crate) fn pos(&self) -> u64 {
        self.pos
    }

    /// Reads up to `want` bytes into the buffer (which must be empty), replacing its contents.
    fn fill(&mut self, want: usize) -> io::Result<usize> {
        let want = if self.first_fill { READ_BUF } else { want.clamp(1, READ_BUF) };
        self.first_fill = false;
        if self.buf.len() < want {
            self.buf.resize(want, 0);
        }
        self.start = 0;
        self.end = 0;
        loop {
            match self.inner.read(&mut self.buf[..want]) {
                Ok(n) => {
                    self.end = n;
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Reads exactly `buf.len()` bytes at the current position; `false` on EOF or error.
    pub(crate) fn read_exact(&mut self, buf: &mut [u8]) -> bool {
        let mut filled = 0;
        if self.inner.is_memory() {
            self.first_fill = false;
            while filled < buf.len() {
                match self.inner.read(&mut buf[filled..]) {
                    Ok(0) => return false,
                    Ok(n) => {
                        filled += n;
                        self.pos += n as u64;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return false,
                }
            }
            return true;
        }
        while filled < buf.len() {
            let avail = self.end - self.start;
            if avail > 0 {
                let n = avail.min(buf.len() - filled);
                buf[filled..filled + n].copy_from_slice(&self.buf[self.start..self.start + n]);
                self.start += n;
                filled += n;
                self.pos += n as u64;
                continue;
            }
            let remaining = buf.len() - filled;
            if remaining >= READ_BUF {
                // A large read needs no buffering: fill the destination directly. The used-up
                // buffer no longer ends at `pos`, so forget it.
                self.first_fill = false;
                self.start = 0;
                self.end = 0;
                match self.inner.read(&mut buf[filled..]) {
                    Ok(0) => return false,
                    Ok(n) => {
                        filled += n;
                        self.pos += n as u64;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return false,
                }
                continue;
            }
            // A header-sized request after a seek reads only a little; a larger one reads a
            // full block so the following segments are covered by the same read.
            let want = if remaining > SMALL_READ { READ_BUF } else { SMALL_READ };
            match self.fill(want) {
                Ok(0) | Err(_) => return false,
                Ok(_) => {}
            }
        }
        true
    }

    pub(crate) fn read_u8(&mut self) -> Option<u8> {
        let mut b = [0u8; 1];
        self.read_exact(&mut b).then_some(b[0])
    }

    /// Reads `n` bytes, refusing more than `max` (so a malformed length cannot allocate wildly).
    pub(crate) fn read_vec(&mut self, n: u64, max: usize) -> Option<Vec<u8>> {
        if n > max as u64 {
            return None;
        }
        let n = usize::try_from(n).ok()?;
        let mut buf = Vec::new();
        buf.try_reserve_exact(n).ok()?;
        buf.resize(n, 0);
        self.read_exact(&mut buf).then_some(buf)
    }

    pub(crate) fn seek_to(&mut self, pos: u64) -> bool {
        if self.pos == pos {
            return true;
        }
        // A target still in the buffer (a second pass over a header) needs no I/O.
        let buffered_from = self.pos - self.start as u64;
        if let Some(at) = pos.checked_sub(buffered_from).filter(|&at| at < self.end as u64) {
            self.start = at as usize;
            self.pos = pos;
            return true;
        }
        match self.inner.seek(SeekFrom::Start(pos)) {
            Ok(_) => {
                self.start = 0;
                self.end = 0;
                self.pos = pos;
                self.first_fill = false;
                true
            }
            Err(_) => false,
        }
    }

    /// Skips forward `n` bytes (even past the end, where the next read fails cleanly). Small gaps
    /// are read through in large blocks so many small chunks do not become many small reads;
    /// long gaps are seeked over so their bytes are never read.
    pub(crate) fn skip(&mut self, n: u64) -> bool {
        if n == 0 {
            return true;
        }
        self.first_fill = false;
        if self.inner.is_memory() {
            let Some(target) = self.pos.checked_add(n) else { return false };
            return match self.inner.seek(SeekFrom::Start(target)) {
                Ok(_) => {
                    self.pos = target;
                    true
                }
                Err(_) => false,
            };
        }
        let mut remaining = n;
        let take = (self.end - self.start).min(usize::try_from(remaining).unwrap_or(usize::MAX));
        self.start += take;
        self.pos += take as u64;
        remaining -= take as u64;
        if remaining == 0 {
            return true;
        }
        if n <= READ_THROUGH_MAX {
            while remaining > 0 {
                if self.start == self.end {
                    match self.fill(READ_BUF) {
                        Ok(0) => {
                            let Some(pos) = self.pos.checked_add(remaining) else { return false };
                            return self.seek_to(pos);
                        }
                        Ok(_) => {}
                        Err(_) => return false,
                    }
                }
                let avail = (self.end - self.start) as u64;
                let take = avail.min(remaining);
                self.start += take as usize;
                self.pos += take;
                remaining -= take;
            }
            return true;
        }
        self.start = 0;
        self.end = 0;
        let Some(pos) = self.pos.checked_add(remaining) else { return false };
        match self.inner.seek(SeekFrom::Start(pos)) {
            Ok(_) => {
                self.pos = pos;
                true
            }
            Err(_) => false,
        }
    }

    /// Consumes bytes up to and including the next `0xFF`, returning the position just after it.
    pub(crate) fn find_ff_until(&mut self, end: u64) -> Option<u64> {
        loop {
            if self.pos >= end {
                return None;
            }
            let limit = usize::try_from(end - self.pos).unwrap_or(usize::MAX);
            if self.inner.is_memory() {
                let (advance, hit) = {
                    let Inner::Memory(cursor) = &mut self.inner else { unreachable!() };
                    let buf = cursor.fill_buf().ok()?;
                    if buf.is_empty() {
                        return None;
                    }
                    let take = buf.len().min(limit);
                    match buf[..take].iter().position(|&b| b == 0xff) {
                        Some(i) => (i + 1, true),
                        None => (take, false),
                    }
                };
                if let Inner::Memory(cursor) = &mut self.inner {
                    cursor.consume(advance);
                }
                self.pos += advance as u64;
                if hit {
                    return Some(self.pos);
                }
                continue;
            }
            if self.start == self.end {
                match self.fill(READ_BUF) {
                    Ok(0) | Err(_) => return None,
                    Ok(_) => {}
                }
            }
            let take = (self.end - self.start).min(limit);
            match self.buf[self.start..self.start + take].iter().position(|&b| b == 0xff) {
                Some(i) => {
                    self.start += i + 1;
                    self.pos += (i + 1) as u64;
                    return Some(self.pos);
                }
                None => {
                    self.start += take;
                    self.pos += take as u64;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read, Seek, SeekFrom};

    use super::*;

    /// Compares a `SourceStream` against a plain slice at every requested skip.
    fn check_stream(src: &Source, data: &[u8]) {
        let skips: &[u64] = &[
            0, 1, 2, 7, 63, 64, 255, 256, 257, 1023, 1024, 4095, 4096, 8191, 8192, 8193, 16384, 32767, 32768, 32769,
            65535, 65536, 65537, 100_000,
        ];
        for &start in &[0usize, 1, 100, 70_000] {
            for &n in skips {
                let mut stream = SourceStream::open(src).unwrap();
                assert!(stream.seek_to(start as u64), "seek to {start}");
                let target = (start as u64 + n).min(data.len() as u64 + 100);
                assert!(stream.skip(n), "skip {n} from {start}");
                assert_eq!(stream.pos(), start as u64 + n, "pos after skip {n} from {start}");
                // compare a following read (when inside the data)
                if (start as u64 + n) < data.len() as u64 {
                    let mut got = [0u8; 16];
                    let want: Vec<u8> =
                        (target..target + 16).map(|i| data.get(i as usize).copied().unwrap_or(0)).collect();
                    let ok = stream.read_exact(&mut got);
                    if target + 16 <= data.len() as u64 {
                        assert!(ok, "read after skip {n} from {start}");
                        assert_eq!(got.as_slice(), want.as_slice(), "bytes after skip {n} from {start}");
                        assert_eq!(stream.pos(), target + 16);
                    }
                }
            }
        }
    }

    #[test]
    fn skips_match_a_plain_cursor_across_buffer_boundaries() {
        let data: Vec<u8> = (0..300_000u32).map(|i| (i * 37 + i / 251) as u8).collect();
        // memory source
        check_stream(&Source::from_bytes("mem.bin", data.clone()), &data);
        // file source (long enough to cross several 64 KiB blocks)
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        std::fs::write(&path, &data).unwrap();
        check_stream(&Source::from_path(&path), &data);
    }

    /// Builds a typical JPEG header: SOI, APP0, a 14 KB EXIF APP1, a 1 KB ICC APP2, a 40 KB
    /// XMP APP1 and the start-of-scan marker.
    fn typical_jpeg() -> Vec<u8> {
        let seg = |marker: u8, payload: &[u8]| -> Vec<u8> {
            let mut out = vec![0xff, marker];
            out.extend_from_slice(&u16::try_from(payload.len() + 2).unwrap().to_be_bytes());
            out.extend_from_slice(payload);
            out
        };
        let exif = {
            let mut d = b"Exif\0\0".to_vec();
            d.extend_from_slice(b"MM\0*\0\0\0\x08\0\0\0\0\0\0");
            d.resize(14_000, 0x5a);
            d
        };
        let mut icc = b"ICC_PROFILE\0\x01\x01".to_vec();
        icc.resize(1_000, 0x11);
        let mut xmp = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        xmp.extend_from_slice(b"<x:xmpmeta><rdf:RDF>");
        xmp.resize(40_000, b'a');
        xmp.extend_from_slice(b"</rdf:RDF></x:xmpmeta>");
        let mut out = vec![0xff, 0xd8];
        out.extend(seg(0xe0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0"));
        out.extend(seg(0xe1, &exif));
        out.extend(seg(0xe2, &icc));
        out.extend(seg(0xe1, &xmp));
        out.extend_from_slice(&[0xff, 0xda, 0x00, 0x02]);
        out.extend(std::iter::repeat_n(0u8, 4096));
        out
    }

    /// A PNG with `count` 64 KiB IDAT chunks, a tEXt chunk before them and one after.
    fn many_idat_png(count: usize) -> Vec<u8> {
        let chunk = |out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            let mut both = kind.to_vec();
            both.extend_from_slice(data);
            out.extend_from_slice(&crate::inflate::crc32(&both).to_be_bytes());
        };
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&256u32.to_be_bytes());
        ihdr.extend_from_slice(&256u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        chunk(&mut out, b"IHDR", &ihdr);
        chunk(&mut out, b"tEXt", b"Before\0x");
        for _ in 0..count {
            out.extend_from_slice(&65536u32.to_be_bytes());
            out.extend_from_slice(b"IDAT");
            out.extend(std::iter::repeat_n(0x5au8, 65536));
            out.extend_from_slice(&[0; 4]);
        }
        chunk(&mut out, b"tEXt", b"After\0y");
        chunk(&mut out, b"IEND", &[]);
        out
    }

    #[test]
    fn typical_jpeg_metadata_fits_in_the_first_read() {
        let data = typical_jpeg();
        assert!((50_000..64 * 1024).contains(&data.len()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("typical.jpg");
        std::fs::write(&path, &data).unwrap();
        stats::reset();
        let c = crate::metadata::read_container(&Source::from_path(&path), iv_core::FormatId::Jpeg);
        let (reads, bytes) = stats::get();
        assert!(c.exif.is_some() && c.xmp.is_some());
        // has_gain_map_stream walks the segments a second time, out of the same buffer
        assert_eq!((reads, bytes), (1, data.len() as u64), "reads and bytes for a typical JPEG header");
    }

    #[test]
    fn many_large_idats_read_only_a_fraction_of_the_png() {
        let chunks = 128usize;
        let data = many_idat_png(chunks);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many.png");
        std::fs::write(&path, &data).unwrap();
        stats::reset();
        let c = crate::metadata::read_container(&Source::from_path(&path), iv_core::FormatId::Png);
        let (reads, bytes) = stats::get();
        assert_eq!(c.text.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), ["Before", "After"]);
        assert!(reads <= 2 * chunks as u64 + 8, "PNG read {reads} times");
        assert!(bytes < data.len() as u64 / 10, "PNG read {bytes} of {} bytes", data.len());
    }

    /// Seeks back and forth between reads of every kind: a seek inside the buffer must land on the
    /// same bytes as one that goes to the file.
    #[test]
    fn seeks_between_reads_and_skips_match_a_slice() {
        let data: Vec<u8> = (0..400_000u32).map(|i| (i * 53 + i / 253) as u8).collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d");
        std::fs::write(&path, &data).unwrap();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        for src in [Source::from_bytes("m", data.clone()), Source::from_path(&path)] {
            let mut stream = SourceStream::open(&src).unwrap();
            for step in 0..4_000 {
                let near = [300, 70_000, 200_000][next(3) as usize];
                let pos = stream.pos();
                match next(4) {
                    0 => assert!(stream.seek_to(pos.saturating_sub(next(near)))),
                    1 => assert!(stream.seek_to((pos + next(near)).min(200_000))),
                    2 if pos < 200_000 => assert!(stream.skip(next(near / 2))),
                    _ => {}
                }
                let pos = stream.pos() as usize;
                if pos > 300_000 {
                    assert!(stream.seek_to(0));
                    continue;
                }
                let mut got = vec![0u8; [1, 8, 300, 65_536, 90_000][next(5) as usize]];
                assert!(stream.read_exact(&mut got), "read at step {step}");
                assert!(got == data[pos..pos + got.len()], "step {step}: {} bytes at {pos}", got.len());
                assert_eq!(stream.pos(), (pos + got.len()) as u64);
            }
        }
    }

    #[test]
    fn repeated_header_reads_and_skips_match_a_cursor() {
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i * 29 + i / 97) as u8).collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d");
        std::fs::write(&path, &data).unwrap();
        let pairs: &[(usize, u64)] =
            &[(2, 1), (8, 4), (8, 255), (8, 256), (8, 8_196), (8, 32_768), (8, 32_769), (8, 65_540), (12, 1_000)];
        for src in [Source::from_bytes("m", data.clone()), Source::from_path(&path)] {
            for &(read_len, skip_len) in pairs {
                let mut stream = SourceStream::open(&src).unwrap();
                let mut cursor = Cursor::new(&data);
                for step in 0..40u64 {
                    let mut got = vec![0u8; read_len];
                    assert!(stream.read_exact(&mut got), "read at step {step}");
                    let mut want = vec![0u8; read_len];
                    let n = cursor.read(&mut want).unwrap();
                    assert_eq!(n, read_len);
                    assert_eq!(got, want, "read at step {step} ({read_len},{skip_len})");
                    assert!(stream.skip(skip_len), "skip at step {step}");
                    let pos = cursor.seek(SeekFrom::Current(skip_len as i64)).unwrap();
                    assert_eq!(stream.pos(), pos, "pos at step {step} ({read_len},{skip_len})");
                }
                let mut got = [0u8; 64];
                assert!(stream.read_exact(&mut got));
                let mut want = [0u8; 64];
                assert_eq!(cursor.read(&mut want).unwrap(), 64);
                assert_eq!(got, want, "bytes after cycles ({read_len},{skip_len})");
            }
        }
    }

    #[test]
    fn skips_past_the_end_leave_the_next_read_failing_as_before() {
        let data: Vec<u8> = (0..100u32).map(|i| i as u8).collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d");
        std::fs::write(&path, &data).unwrap();
        for src in [Source::from_bytes("m", data.clone()), Source::from_path(&path)] {
            let mut stream = SourceStream::open(&src).unwrap();
            assert!(stream.skip(200));
            assert_eq!(stream.pos(), 200);
            let mut b = [0u8; 4];
            assert!(!stream.read_exact(&mut b));
            assert!(stream.skip(0));
        }
    }

    #[test]
    fn find_ff_agrees_with_a_slice_scan_across_blocks() {
        let mut data = vec![0u8; 200_000];
        for at in [0usize, 1, 65_535, 65_536, 130_000] {
            data[at] = 0xff;
        }
        write_pattern(&mut data);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d");
        std::fs::write(&path, &data).unwrap();
        for src in [Source::from_bytes("m", data.clone()), Source::from_path(&path)] {
            for start in [0usize, 1, 65_000, 65_536, 100_000] {
                for end in [start as u64, start as u64 + 1, 65_536, 65_537, 200_000, 250_000] {
                    let mut stream = SourceStream::open(&src).unwrap();
                    assert!(stream.seek_to(start as u64));
                    let got = stream.find_ff_until(end);
                    let want = if start as u64 >= end {
                        None
                    } else {
                        let stop = (end as usize).min(data.len());
                        data[start..stop].iter().position(|&b| b == 0xff).map(|i| (start + i + 1) as u64)
                    };
                    assert_eq!(got, want, "start {start} end {end}");
                    assert_eq!(
                        stream.pos(),
                        got.unwrap_or(if start as u64 >= end { start as u64 } else { end.min(data.len() as u64) })
                    );
                }
            }
        }
    }

    fn write_pattern(data: &mut [u8]) {
        for (i, b) in data.iter_mut().enumerate() {
            if *b != 0xff {
                *b = (i * 13) as u8;
            }
        }
    }

    #[test]
    fn read_exact_matches_a_cursor_for_every_length() {
        let data: Vec<u8> = (0..150_000u32).map(|i| (i * 91 + 7) as u8).collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d");
        std::fs::write(&path, &data).unwrap();
        for src in [Source::from_bytes("m", data.clone()), Source::from_path(&path)] {
            for len in [0usize, 1, 7, 256, 257, 4096, 65_535, 65_536, 65_537, 100_000] {
                let mut stream = SourceStream::open(&src).unwrap();
                let mut got = vec![0u8; len];
                let ok = stream.read_exact(&mut got);
                assert!(ok);
                assert_eq!(got, data[..len]);
                assert_eq!(stream.pos(), len as u64);
                if len < data.len() {
                    let mut rest = vec![0u8; data.len() - len];
                    assert!(stream.read_exact(&mut rest));
                    assert_eq!(rest, data[len..]);
                }
            }
            // compare a seek + read with a cursor
            let mut cursor = Cursor::new(&data);
            let mut stream = SourceStream::open(&src).unwrap();
            for at in [0u64, 255, 256, 65_535, 65_536, 120_000] {
                assert!(stream.seek_to(at));
                cursor.seek(SeekFrom::Start(at)).unwrap();
                let mut a = [0u8; 300];
                let n = cursor.read(&mut a).unwrap();
                let mut b = vec![0u8; n];
                assert!(stream.read_exact(&mut b));
                assert_eq!(a[..n], b[..]);
            }
        }
    }
}

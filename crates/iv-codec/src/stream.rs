//! Bounded, seekable reads over a [`Source`] for container headers.
//!
//! Metadata walks (PNG chunks, JPEG segments, RIFF chunks, ISOBMFF boxes) only need the
//! headers and the few metadata chunks; streaming them through `Source::reader` avoids loading
//! multi-gigabyte image data into memory just to skip it.

use std::io::{BufRead, Read, Seek, SeekFrom};

use iv_core::{Source, SourceReader};

pub(crate) struct SourceStream {
    reader: SourceReader,
    pos: u64,
    file_len: u64,
}

impl SourceStream {
    pub(crate) fn open(src: &Source) -> Option<Self> {
        let mut reader = src.reader().ok()?;
        // One open for a file source: ask the open handle for its length rather than doing a
        // second path metadata call.
        let file_len = reader.seek(SeekFrom::End(0)).ok()?;
        reader.seek(SeekFrom::Start(0)).ok()?;
        Some(Self { reader, pos: 0, file_len })
    }

    pub(crate) fn file_len(&self) -> u64 {
        self.file_len
    }

    pub(crate) fn pos(&self) -> u64 {
        self.pos
    }

    /// Reads exactly `buf.len()` bytes at the current position; `false` on EOF or error.
    pub(crate) fn read_exact(&mut self, buf: &mut [u8]) -> bool {
        let mut filled = 0;
        while filled < buf.len() {
            match self.reader.read(&mut buf[filled..]) {
                Ok(0) => return false,
                Ok(n) => {
                    filled += n;
                    self.pos += n as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return false,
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
        match self.reader.seek(SeekFrom::Start(pos)) {
            Ok(_) => {
                self.pos = pos;
                true
            }
            Err(_) => false,
        }
    }

    /// Skips forward `n` bytes (even past the end, where the next read fails cleanly). Bytes
    /// already in the read buffer are consumed without a seek, so small files and tiny skips
    /// stay within one buffered read; any remainder seeks instead of reading through the file.
    pub(crate) fn skip(&mut self, n: u64) -> bool {
        if n == 0 {
            return true;
        }
        let mut remaining = n;
        let take = {
            let Ok(buf) = self.reader.fill_buf() else { return false };
            if buf.is_empty() { 0 } else { buf.len().min(usize::try_from(remaining).unwrap_or(usize::MAX)) }
        };
        if take > 0 {
            self.reader.consume(take);
            self.pos += take as u64;
            remaining -= take as u64;
        }
        if remaining == 0 {
            return true;
        }
        let Some(pos) = self.pos.checked_add(remaining) else { return false };
        self.seek_to(pos)
    }

    /// Consumes bytes up to and including the next `0xFF`, returning the position just after it.
    pub(crate) fn find_ff_until(&mut self, end: u64) -> Option<u64> {
        loop {
            if self.pos >= end {
                return None;
            }
            let limit = usize::try_from(end - self.pos).unwrap_or(usize::MAX);
            let (advance, hit) = {
                let buf = self.reader.fill_buf().ok()?;
                if buf.is_empty() {
                    return None;
                }
                let take = buf.len().min(limit);
                match buf[..take].iter().position(|&b| b == 0xff) {
                    Some(i) => (i + 1, true),
                    None => (take, false),
                }
            };
            self.reader.consume(advance);
            self.pos += advance as u64;
            if hit {
                return Some(self.pos);
            }
        }
    }
}

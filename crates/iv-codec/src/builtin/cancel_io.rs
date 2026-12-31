//! Cancellation checks on decoders' input readers.
//!
//! A decode the user has left should stop in its main stage, not only between stages: readers
//! handed to codecs that consume a stream (or a slice through zune's byte-reader trait) return
//! an I/O error once the token is cancelled. Callers turn that error into [`Error::Cancelled`]
//! only when the token is cancelled, never for a broken file.

use std::cell::RefCell;
use std::io::{self, BufRead, Read, Seek, SeekFrom};

use iv_core::{CancelToken, Error, Result, SourceReader};
use zune_core::bytestream::{ZByteIoError, ZByteReaderTrait, ZSeekFrom};

fn cancelled_io() -> io::Error {
    io::Error::other("decode cancelled")
}

/// Maps a decode result to [`Error::Cancelled`] when the token is cancelled: a reader error from
/// cancellation becomes cancelled, a broken file stays broken unless the user cancelled it.
pub(crate) fn cancelled_result<T>(result: Result<T>, cancel: &CancelToken) -> Result<T> {
    match result {
        Ok(value) => {
            cancel.check()?;
            Ok(value)
        }
        Err(_) if cancel.is_cancelled() => Err(Error::Cancelled),
        Err(e) => Err(e),
    }
}

thread_local! {
    static ACTIVE_CANCEL: RefCell<Option<CancelToken>> = const { RefCell::new(None) };
}

/// Makes `cancel` the token that reader-opening helpers (which do not take a token themselves)
/// use for the duration of `f`. Restores the previous token on return, including on unwind.
pub(crate) fn with_cancel<T>(cancel: &CancelToken, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<CancelToken>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ACTIVE_CANCEL.with(|c| *c.borrow_mut() = self.0.take());
        }
    }
    let previous = ACTIVE_CANCEL.with(|c| c.borrow_mut().replace(cancel.clone()));
    let _restore = Restore(previous);
    f()
}

/// The token installed by [`with_cancel`] on this thread, or a token that is never cancelled.
pub(crate) fn active_cancel() -> CancelToken {
    ACTIVE_CANCEL.with(|c| c.borrow().clone()).unwrap_or_else(CancelToken::never)
}

/// A [`SourceReader`] that fails on reads and seeks once `cancel` is cancelled.
pub(crate) struct CancelReader {
    inner: SourceReader,
    cancel: CancelToken,
}

impl CancelReader {
    pub(crate) fn new(inner: SourceReader, cancel: &CancelToken) -> Self {
        Self { inner, cancel: cancel.clone() }
    }

    fn check(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() { Err(cancelled_io()) } else { Ok(()) }
    }
}

impl Read for CancelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        // a large read (an uncompressed TIFF strip) is served in chunks so cancellation is
        // noticed inside it, not only after the whole strip was read
        let take = buf.len().min(256 * 1024);
        self.inner.read(&mut buf[..take])
    }
}

/// Most a fill hands out at once, matching the file reader's buffer: a memory source would
/// otherwise hand a whole compressed stream to a decoder in one call, which then decodes it
/// without asking for more input (and without noticing cancellation).
const FILL_LIMIT: usize = 64 * 1024;

impl BufRead for CancelReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.check()?;
        let buf = self.inner.fill_buf()?;
        Ok(&buf[..buf.len().min(FILL_LIMIT)])
    }

    fn consume(&mut self, amt: usize) {
        self.inner.consume(amt)
    }
}

impl Seek for CancelReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.check()?;
        self.inner.seek(pos)
    }
}

/// Checks the token only every `CHECK_EVERY` reads: the hot path is a slice, so an atomic load
/// per small read would show in a normal decode.
const CHECK_EVERY: u32 = 256;

/// An in-memory slice reader for zune-jpeg that fails once `cancel` is cancelled.
///
/// Mirrors `ZCursor<&[u8]>`'s `std::io` reader behaviour (what zune uses for a slice) with the
/// cancellation check amortised over reads.
pub(crate) struct CancelSlice<'a> {
    bytes: &'a [u8],
    pos: usize,
    cancel: &'a CancelToken,
    ticks: u32,
}

impl<'a> CancelSlice<'a> {
    pub(crate) fn new(bytes: &'a [u8], cancel: &'a CancelToken) -> Self {
        Self { bytes, pos: 0, cancel, ticks: 0 }
    }

    #[inline(always)]
    fn cancelled(&mut self) -> bool {
        if self.ticks == 0 {
            self.ticks = CHECK_EVERY;
            self.cancel.is_cancelled()
        } else {
            self.ticks -= 1;
            false
        }
    }

    #[inline(always)]
    fn err() -> ZByteIoError {
        ZByteIoError::Generic("decode cancelled")
    }
}

impl ZByteReaderTrait for CancelSlice<'_> {
    #[inline(always)]
    fn read_byte_no_error(&mut self) -> u8 {
        if self.cancelled() {
            return 0;
        }
        match self.bytes.get(self.pos) {
            Some(&b) => {
                self.pos += 1;
                b
            }
            None => 0,
        }
    }

    #[inline(always)]
    fn read_exact_bytes(&mut self, buf: &mut [u8]) -> Result<(), ZByteIoError> {
        if self.cancelled() {
            return Err(Self::err());
        }
        let start = self.pos.min(self.bytes.len());
        let end = self.pos.saturating_add(buf.len()).min(self.bytes.len());
        let src = &self.bytes[start..end];
        if src.len() != buf.len() {
            return Err(ZByteIoError::NotEnoughBytes(src.len(), buf.len()));
        }
        buf.copy_from_slice(src);
        self.pos += buf.len();
        Ok(())
    }

    #[inline(always)]
    fn read_bytes(&mut self, buf: &mut [u8]) -> Result<usize, ZByteIoError> {
        if self.cancelled() {
            return Err(Self::err());
        }
        let start = self.pos.min(self.bytes.len());
        let end = self.pos.saturating_add(buf.len()).min(self.bytes.len());
        let src = &self.bytes[start..end];
        buf[..src.len()].copy_from_slice(src);
        let n = src.len();
        self.pos = self.pos.saturating_add(n);
        Ok(n)
    }

    #[inline(always)]
    fn peek_bytes(&mut self, buf: &mut [u8]) -> Result<usize, ZByteIoError> {
        if self.cancelled() {
            return Err(Self::err());
        }
        let start = self.pos.min(self.bytes.len());
        let end = self.pos.saturating_add(buf.len()).min(self.bytes.len());
        let src = &self.bytes[start..end];
        buf[..src.len()].copy_from_slice(src);
        Ok(src.len())
    }

    #[inline(always)]
    fn peek_exact_bytes(&mut self, buf: &mut [u8]) -> Result<(), ZByteIoError> {
        if self.cancelled() {
            return Err(Self::err());
        }
        let start = self.pos.min(self.bytes.len());
        let end = self.pos.saturating_add(buf.len()).min(self.bytes.len());
        let src = &self.bytes[start..end];
        if src.len() != buf.len() {
            return Err(ZByteIoError::NotEnoughBytes(src.len(), buf.len()));
        }
        buf.copy_from_slice(src);
        Ok(())
    }

    #[inline(always)]
    fn z_seek(&mut self, from: ZSeekFrom) -> Result<u64, ZByteIoError> {
        if self.cancel.is_cancelled() {
            return Err(Self::err());
        }
        let (base, offset) = match from {
            ZSeekFrom::Start(n) => {
                self.pos = n as usize;
                return Ok(n);
            }
            ZSeekFrom::End(n) => (self.bytes.len(), n as isize),
            ZSeekFrom::Current(n) => (self.pos, n as isize),
        };
        match base.checked_add_signed(offset) {
            Some(n) => {
                self.pos = n;
                Ok(n as u64)
            }
            None => Err(ZByteIoError::StdIoError(io::Error::other("Negative seek"))),
        }
    }

    #[inline(always)]
    fn is_eof(&mut self) -> Result<bool, ZByteIoError> {
        if self.cancel.is_cancelled() {
            return Err(Self::err());
        }
        Ok(self.pos >= self.bytes.len())
    }

    #[inline(always)]
    fn z_position(&mut self) -> Result<u64, ZByteIoError> {
        if self.cancel.is_cancelled() {
            return Err(Self::err());
        }
        Ok(self.pos as u64)
    }

    #[inline(always)]
    fn read_remaining(&mut self, sink: &mut Vec<u8>) -> Result<usize, ZByteIoError> {
        if self.cancel.is_cancelled() {
            return Err(Self::err());
        }
        if self.pos >= self.bytes.len() {
            return Ok(0);
        }
        let rest = &self.bytes[self.pos..];
        sink.extend_from_slice(rest);
        self.pos = self.bytes.len();
        Ok(rest.len())
    }
}

/// Test readers that cancel the token once they have handed out `limit` bytes, and count what
/// the decoder took afterwards. Their cancel points are byte positions, so tests are
/// deterministic (no timers).
#[cfg(test)]
pub(crate) mod test_support {
    use std::io::{self, BufRead, Read, Seek, SeekFrom};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use iv_core::CancelToken;
    use zune_core::bytestream::{ZByteIoError, ZByteReaderTrait, ZSeekFrom};

    /// Bytes and calls a decoder made after the trigger cancelled the token.
    #[derive(Default)]
    pub(crate) struct TriggerStats {
        handed: AtomicUsize,
        pub(crate) bytes_after_cancel: AtomicUsize,
        pub(crate) calls_after_cancel: AtomicUsize,
    }

    impl TriggerStats {
        pub(crate) fn bytes_after(&self) -> usize {
            self.bytes_after_cancel.load(Ordering::Relaxed)
        }
        pub(crate) fn calls_after(&self) -> usize {
            self.calls_after_cancel.load(Ordering::Relaxed)
        }
        pub(crate) fn handed(&self) -> usize {
            self.handed.load(Ordering::Relaxed)
        }
    }

    /// Wraps a `Read + BufRead + Seek` reader; cancels `token` after `limit` bytes were handed
    /// out through `read`/`fill_buf` (`limit == usize::MAX`: never cancels).
    pub(crate) struct CancellingReader<R> {
        inner: R,
        token: CancelToken,
        limit: usize,
        stats: Arc<TriggerStats>,
    }

    impl<R> CancellingReader<R> {
        pub(crate) fn new(inner: R, token: &CancelToken, limit: usize) -> (Self, Arc<TriggerStats>) {
            let stats = Arc::new(TriggerStats::default());
            (Self { inner, token: token.clone(), limit, stats: stats.clone() }, stats)
        }

        fn before(&self) -> bool {
            let cancelled = self.token.is_cancelled();
            if cancelled {
                self.stats.calls_after_cancel.fetch_add(1, Ordering::Relaxed);
            }
            cancelled
        }

        fn handed(&self, bytes: usize, cancelled_before: bool) {
            if cancelled_before {
                self.stats.bytes_after_cancel.fetch_add(bytes, Ordering::Relaxed);
            } else {
                let before = self.stats.handed.fetch_add(bytes, Ordering::Relaxed);
                if before < self.limit && before.saturating_add(bytes) >= self.limit {
                    self.token.cancel();
                }
            }
        }
    }

    impl<R: Read> Read for CancellingReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let cancelled = self.before();
            let n = self.inner.read(buf)?;
            self.handed(n, cancelled);
            Ok(n)
        }
    }

    impl<R: BufRead> BufRead for CancellingReader<R> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            let cancelled = self.before();
            let buf = self.inner.fill_buf()?;
            let n = buf.len();
            let stats = self.stats.clone();
            let token = self.token.clone();
            if cancelled {
                stats.bytes_after_cancel.fetch_add(n, Ordering::Relaxed);
            } else {
                let before = stats.handed.fetch_add(n, Ordering::Relaxed);
                if before < self.limit && before.saturating_add(n) >= self.limit {
                    token.cancel();
                }
            }
            Ok(buf)
        }

        fn consume(&mut self, amt: usize) {
            self.inner.consume(amt)
        }
    }

    impl<R: Seek> Seek for CancellingReader<R> {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.before();
            self.inner.seek(pos)
        }
    }

    /// The same trigger for zune's byte-reader trait, wrapping a production reader (for JPEG
    /// tests: `CancelSlice`).
    pub(crate) struct CancellingZ<T> {
        inner: T,
        token: CancelToken,
        limit: usize,
        stats: Arc<TriggerStats>,
    }

    impl<T> CancellingZ<T> {
        pub(crate) fn new(inner: T, token: &CancelToken, limit: usize) -> (Self, Arc<TriggerStats>) {
            let stats = Arc::new(TriggerStats::default());
            (Self { inner, token: token.clone(), limit, stats: stats.clone() }, stats)
        }

        fn before(&self) -> bool {
            let cancelled = self.token.is_cancelled();
            if cancelled {
                self.stats.calls_after_cancel.fetch_add(1, Ordering::Relaxed);
            }
            cancelled
        }

        fn handed(&self, bytes: usize, cancelled_before: bool) {
            if cancelled_before {
                self.stats.bytes_after_cancel.fetch_add(bytes, Ordering::Relaxed);
            } else {
                let before = self.stats.handed.fetch_add(bytes, Ordering::Relaxed);
                if before < self.limit && before.saturating_add(bytes) >= self.limit {
                    self.token.cancel();
                }
            }
        }
    }

    impl<T: ZByteReaderTrait> ZByteReaderTrait for CancellingZ<T> {
        fn read_byte_no_error(&mut self) -> u8 {
            let cancelled = self.before();
            let b = self.inner.read_byte_no_error();
            self.handed(1, cancelled);
            b
        }

        fn read_exact_bytes(&mut self, buf: &mut [u8]) -> Result<(), ZByteIoError> {
            let cancelled = self.before();
            let r = self.inner.read_exact_bytes(buf);
            if r.is_ok() {
                self.handed(buf.len(), cancelled);
            }
            r
        }

        fn read_bytes(&mut self, buf: &mut [u8]) -> Result<usize, ZByteIoError> {
            let cancelled = self.before();
            let n = self.inner.read_bytes(buf)?;
            self.handed(n, cancelled);
            Ok(n)
        }

        fn peek_bytes(&mut self, buf: &mut [u8]) -> Result<usize, ZByteIoError> {
            let cancelled = self.before();
            let n = self.inner.peek_bytes(buf)?;
            self.handed(n, cancelled);
            Ok(n)
        }

        fn peek_exact_bytes(&mut self, buf: &mut [u8]) -> Result<(), ZByteIoError> {
            let cancelled = self.before();
            let r = self.inner.peek_exact_bytes(buf);
            if r.is_ok() {
                self.handed(buf.len(), cancelled);
            }
            r
        }

        fn z_seek(&mut self, from: ZSeekFrom) -> Result<u64, ZByteIoError> {
            self.before();
            self.inner.z_seek(from)
        }

        fn is_eof(&mut self) -> Result<bool, ZByteIoError> {
            self.before();
            self.inner.is_eof()
        }

        fn z_position(&mut self) -> Result<u64, ZByteIoError> {
            self.before();
            self.inner.z_position()
        }

        fn read_remaining(&mut self, sink: &mut Vec<u8>) -> Result<usize, ZByteIoError> {
            let cancelled = self.before();
            let n = self.inner.read_remaining(sink)?;
            self.handed(n, cancelled);
            Ok(n)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iv_core::{FormatId, ImageBuf};
    use zune_core::bytestream::ZCursor;

    #[test]
    fn cancel_reader_fails_reads_and_seeks_after_cancel() {
        let src = iv_core::Source::from_bytes("x.bin", vec![7u8; 4096]);
        let token = CancelToken::new();
        let mut reader = CancelReader::new(src.reader().unwrap(), &token);
        let mut buf = [0u8; 16];
        assert_eq!(reader.read(&mut buf).unwrap(), 16);
        assert_eq!(buf, [7u8; 16]);
        token.cancel();
        assert!(reader.read(&mut buf).is_err());
        assert!(reader.fill_buf().is_err());
        assert!(reader.seek(SeekFrom::Start(0)).is_err());
    }

    #[test]
    fn cancel_slice_matches_zcursor_behaviour() {
        let bytes: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        let token = CancelToken::new();
        let mut ours = CancelSlice::new(&bytes, &token);
        let mut plain = ZCursor::new(bytes.as_slice());
        let mut a = [0u8; 37];
        let mut b = [0u8; 37];
        fn r<T>(x: Result<T, ZByteIoError>) -> Result<T, String> {
            x.map_err(|e| format!("{e:?}"))
        }
        for _ in 0..10 {
            assert_eq!(r(ours.read_bytes(&mut a)), r(plain.read_bytes(&mut b)));
            assert_eq!(a, b);
            a.fill(0);
            b.fill(0);
            assert_eq!(r(ours.peek_bytes(&mut a)), r(plain.peek_bytes(&mut b)));
            assert_eq!(a, b);
            assert_eq!(r(ours.z_position()), r(plain.z_position()));
            assert_eq!(r(ours.is_eof()), r(plain.is_eof()));
            assert_eq!(ours.read_byte_no_error(), plain.read_byte_no_error());
        }
        assert_eq!(r(ours.z_seek(ZSeekFrom::Current(-17))), r(plain.z_seek(ZSeekFrom::Current(-17))));
        assert_eq!(r(ours.z_seek(ZSeekFrom::End(-5))), r(plain.z_seek(ZSeekFrom::End(-5))));
        let mut x = Vec::new();
        let mut y = Vec::new();
        assert_eq!(r(ours.read_remaining(&mut x)), r(plain.read_remaining(&mut y)));
        assert_eq!(x, y);
        assert_eq!(r(ours.is_eof()), r(plain.is_eof()));

        let token = CancelToken::new();
        let mut ours = CancelSlice::new(&bytes, &token);
        token.cancel();
        // the amortised check notices within CHECK_EVERY reads
        let mut buf = [0u8; 4];
        let mut failed = false;
        for _ in 0..=CHECK_EVERY {
            if ours.read_exact_bytes(&mut buf).is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed, "a cancelled slice reader kept succeeding");
        assert!(ours.is_eof().is_err());
    }

    #[test]
    fn cancelled_result_only_maps_to_cancelled_when_the_token_is_cancelled() {
        let token = CancelToken::new();
        let broken = || -> Result<ImageBuf> { Err(Error::decode("x", "broken")) };
        assert!(matches!(cancelled_result(broken(), &token), Err(Error::Decode { .. })));
        token.cancel();
        assert!(matches!(cancelled_result(broken(), &token), Err(Error::Cancelled)));
        let ok = || -> Result<FormatId> { Ok(FormatId::Png) };
        assert!(matches!(cancelled_result(ok(), &token), Err(Error::Cancelled)));
    }
}

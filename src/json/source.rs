//! Random-access read-only byte sources backed by memory-mapped files,
//! positional file I/O fallback, or in-memory byte buffers.

use std::borrow::Cow;
use std::fmt;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;
#[cfg(not(unix))]
use std::sync::Mutex;

use memmap2::{Mmap, MmapOptions};

/// Half-open byte range `[start, end)` within a [`ByteSource`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ByteSpan {
    pub start: u64,
    pub end: u64,
}

impl ByteSpan {
    /// Creates a new `[start, end)` byte span.
    #[inline]
    pub const fn new(start: u64, end: u64) -> Self {
        Self { start, end }
    }

    /// Returns the length in bytes (`0` if `start >= end`).
    #[inline]
    pub const fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    /// Returns `true` if the span contains zero bytes.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.start >= self.end
    }

    /// Returns `true` if `offset` lies within `[start, end)`.
    #[inline]
    pub const fn contains(&self, offset: u64) -> bool {
        offset >= self.start && offset < self.end
    }

    /// Creates a sub-span relative to `self.start`, returning `None` if out of bounds.
    #[inline]
    pub fn subspan(&self, rel_start: u64, rel_end: u64) -> Option<Self> {
        if rel_start > rel_end {
            return None;
        }
        let start = self.start.checked_add(rel_start)?;
        let end = self.start.checked_add(rel_end)?;
        if end > self.end {
            return None;
        }
        Some(Self { start, end })
    }
}

enum ByteSourceInner {
    #[cfg(unix)]
    Mmap {
        mmap: Mmap,
        file: File,
        len: u64,
    },
    #[cfg(not(unix))]
    Mmap {
        mmap: Mmap,
        file: Mutex<File>,
        len: u64,
    },
    #[cfg(unix)]
    File {
        file: File,
        len: u64,
    },
    #[cfg(not(unix))]
    File {
        file: Mutex<File>,
        len: u64,
    },
    Memory(Arc<[u8]>),
}

/// Thread-safe, cheaply cloneable random-access read-only byte source.
///
/// Supports memory-mapped files (`memmap2::Mmap`), automatic fallback to
/// positional file reads (`pread` on Unix, locked seek+read elsewhere),
/// and in-memory byte slices (`Arc<[u8]>` / `Vec<u8>`).
#[derive(Clone)]
pub struct ByteSource {
    inner: Arc<ByteSourceInner>,
}

impl fmt::Debug for ByteSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match &*self.inner {
            ByteSourceInner::Mmap { .. } => "Mmap",
            ByteSourceInner::File { .. } => "File",
            ByteSourceInner::Memory(_) => "Memory",
        };
        f.debug_struct("ByteSource")
            .field("kind", &kind)
            .field("len", &self.len())
            .finish()
    }
}

impl ByteSource {
    /// Opens a file read-only, using memory mapping when possible and
    /// automatically falling back to positional file reads if mmap fails
    /// or the file is empty.
    pub fn from_file(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        if len == 0 {
            return Ok(Self::from_bytes(Arc::from([])));
        }

        // SAFETY: The file is opened read-only and we only expose immutable slices.
        // Callers reading files that may be externally truncated accept standard mmap
        // semantics; if mapping fails (e.g. special filesystems, address space limits),
        // we fall back to positional file reads.
        match unsafe { MmapOptions::new().map(&file) } {
            Ok(mmap) if mmap.len() as u64 == len => {
                #[cfg(unix)]
                let inner = ByteSourceInner::Mmap { mmap, file, len };
                #[cfg(not(unix))]
                let inner = ByteSourceInner::Mmap {
                    mmap,
                    file: Mutex::new(file),
                    len,
                };
                Ok(Self {
                    inner: Arc::new(inner),
                })
            }
            _ => Ok(Self::wrap_file(file, len)),
        }
    }

    /// Opens a file read-only using positional file reads without attempting `mmap`.
    ///
    /// Useful for testing fallback behavior or when avoiding memory mapping explicitly.
    pub fn from_file_no_mmap(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self::wrap_file(file, len))
    }

    fn wrap_file(file: File, len: u64) -> Self {
        #[cfg(unix)]
        let inner = ByteSourceInner::File { file, len };
        #[cfg(not(unix))]
        let inner = ByteSourceInner::File {
            file: Mutex::new(file),
            len,
        };
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Wraps an `Arc<[u8]>` in-memory buffer with zero copies.
    #[inline]
    pub fn from_bytes(bytes: Arc<[u8]>) -> Self {
        Self {
            inner: Arc::new(ByteSourceInner::Memory(bytes)),
        }
    }

    /// Wraps a `Vec<u8>` in-memory buffer.
    #[inline]
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        Self::from_bytes(Arc::from(bytes))
    }

    /// Wraps a byte slice by copying it into an `Arc<[u8]>`.
    #[inline]
    pub fn from_slice(bytes: &[u8]) -> Self {
        Self::from_bytes(Arc::from(bytes))
    }

    /// Total length of the byte source in bytes.
    #[inline]
    pub fn len(&self) -> u64 {
        match &*self.inner {
            ByteSourceInner::Mmap { len, .. } => *len,
            ByteSourceInner::File { len, .. } => *len,
            ByteSourceInner::Memory(buf) => buf.len() as u64,
        }
    }

    /// Returns `true` if the byte source contains zero bytes.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` if backed by a memory-mapped file.
    #[inline]
    pub fn is_mmap(&self) -> bool {
        matches!(&*self.inner, ByteSourceInner::Mmap { .. })
    }

    /// Returns `true` if backed by a file on disk (`Mmap` or `File`).
    #[inline]
    pub fn is_file_backed(&self) -> bool {
        matches!(
            &*self.inner,
            ByteSourceInner::Mmap { .. } | ByteSourceInner::File { .. }
        )
    }

    /// Fast-path direct slice access when backed by `mmap` or in-memory bytes.
    ///
    /// Returns `None` when backed by positional file I/O.
    #[inline]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match &*self.inner {
            ByteSourceInner::Mmap { mmap, .. } => Some(&mmap[..]),
            ByteSourceInner::Memory(buf) => Some(&buf[..]),
            ByteSourceInner::File { .. } => None,
        }
    }

    /// Returns the full span `[0, self.len())`.
    #[inline]
    pub fn full_span(&self) -> ByteSpan {
        ByteSpan::new(0, self.len())
    }

    /// Reads the requested `span` from the source.
    ///
    /// Borrows zero-copy (`Cow::Borrowed`) when backed by `mmap` or in-memory bytes;
    /// allocates a bounded `Vec<u8>` (`Cow::Owned`) when backed by positional file reads.
    pub fn read_slice(&self, span: ByteSpan) -> io::Result<Cow<'_, [u8]>> {
        if span.is_empty() {
            return Ok(Cow::Borrowed(&[]));
        }
        let total = self.len();
        if span.end > total {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "byte span [{}..{}) exceeds source length {}",
                    span.start, span.end, total
                ),
            ));
        }

        if let Some(bytes) = self.as_bytes() {
            let start = usize::try_from(span.start).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "span start overflows usize")
            })?;
            let end = usize::try_from(span.end).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "span end overflows usize")
            })?;
            return Ok(Cow::Borrowed(&bytes[start..end]));
        }

        let len = usize::try_from(span.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "span length overflows usize")
        })?;
        let mut buf = vec![0u8; len];
        let mut filled = 0;
        while filled < len {
            let n = self.read_into(span.start + filled as u64, &mut buf[filled..])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF during positional read",
                ));
            }
            filled += n;
        }
        Ok(Cow::Owned(buf))
    }

    /// Reads up to `buf.len()` bytes starting at `offset` into `buf`, returning
    /// the number of bytes read (`0` if `offset >= self.len()`).
    pub fn read_into(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let total = self.len();
        if offset >= total || buf.is_empty() {
            return Ok(0);
        }

        if let Some(bytes) = self.as_bytes() {
            let start = offset as usize;
            let avail = bytes.len().saturating_sub(start);
            let n = avail.min(buf.len());
            buf[..n].copy_from_slice(&bytes[start..start + n]);
            return Ok(n);
        }

        let max_read = (total - offset).min(buf.len() as u64) as usize;
        let dst = &mut buf[..max_read];
        self.read_file_at(offset, dst)
    }

    /// Reads up to `buf.len()` bytes starting at `offset` directly via positional
    /// file I/O (`pread` on Unix) when file-backed, avoiding faulting gigabytes of
    /// sequential scan pages into the process `mmap` page table (`VmRSS`/`RssFile`).
    ///
    /// For in-memory sources, copies directly from memory.
    pub fn read_sequential_into(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let total = self.len();
        if offset >= total || buf.is_empty() {
            return Ok(0);
        }

        if let ByteSourceInner::Memory(bytes) = &*self.inner {
            let start = offset as usize;
            let avail = bytes.len().saturating_sub(start);
            let n = avail.min(buf.len());
            buf[..n].copy_from_slice(&bytes[start..start + n]);
            return Ok(n);
        }

        let max_read = (total - offset).min(buf.len() as u64) as usize;
        let dst = &mut buf[..max_read];
        self.read_file_at(offset, dst)
    }

    fn read_file_at(&self, offset: u64, dst: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            let file = match &*self.inner {
                ByteSourceInner::Mmap { file, .. } | ByteSourceInner::File { file, .. } => file,
                ByteSourceInner::Memory(_) => unreachable!(),
            };
            let mut total_read = 0;
            while total_read < dst.len() {
                match file.read_at(&mut dst[total_read..], offset + total_read as u64) {
                    Ok(0) => break,
                    Ok(n) => total_read += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            Ok(total_read)
        }

        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};
            let file = match &*self.inner {
                ByteSourceInner::Mmap { file, .. } | ByteSourceInner::File { file, .. } => file,
                ByteSourceInner::Memory(_) => unreachable!(),
            };
            let mut guard = file
                .lock()
                .map_err(|_| io::Error::other("file lock poisoned"))?;
            guard.seek(SeekFrom::Start(offset))?;
            let mut total_read = 0;
            while total_read < dst.len() {
                match guard.read(&mut dst[total_read..]) {
                    Ok(0) => break,
                    Ok(n) => total_read += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            Ok(total_read)
        }
    }

    /// Reads a single byte at `offset`, returning `Ok(None)` if `offset >= self.len()`.
    #[inline]
    pub fn read_byte(&self, offset: u64) -> io::Result<Option<u8>> {
        if offset >= self.len() {
            return Ok(None);
        }
        if let Some(bytes) = self.as_bytes() {
            return Ok(bytes.get(offset as usize).copied());
        }
        let mut b = [0u8; 1];
        let n = self.read_into(offset, &mut b)?;
        Ok((n == 1).then_some(b[0]))
    }
}

/// Internal sequential/random cursor over a [`ByteSource`] within `[0, limit)`.
///
/// Uses zero-copy direct slice indexing when `source.as_bytes()` is `Some`,
/// and a reusable 64 KiB read-ahead buffer for positional file sources.
pub(crate) struct SourceCursor<'a> {
    source: &'a ByteSource,
    direct: Option<&'a [u8]>,
    buf: Vec<u8>,
    buf_start: u64,
    buf_len: usize,
    limit: u64,
}

const CURSOR_BUF_SIZE: usize = 64 * 1024;

impl<'a> SourceCursor<'a> {
    #[inline]
    pub fn new(source: &'a ByteSource, limit: u64) -> Self {
        let limit = limit.min(source.len());
        let direct = source.as_bytes();
        Self {
            source,
            direct,
            buf: Vec::new(),
            buf_start: 0,
            buf_len: 0,
            limit,
        }
    }

    #[inline]
    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// Returns a non-empty contiguous slice starting at `pos` up to `self.limit`,
    /// or an empty slice if `pos >= self.limit`.
    #[inline]
    pub fn slice_from(&mut self, pos: u64) -> io::Result<&[u8]> {
        if pos >= self.limit {
            return Ok(&[]);
        }
        if let Some(bytes) = self.direct {
            let end = self.limit as usize;
            return Ok(&bytes[pos as usize..end]);
        }

        let buf_end = self.buf_start + self.buf_len as u64;
        if pos >= self.buf_start && pos < buf_end {
            let off = (pos - self.buf_start) as usize;
            return Ok(&self.buf[off..self.buf_len]);
        }

        if self.buf.len() < CURSOR_BUF_SIZE {
            self.buf.resize(CURSOR_BUF_SIZE, 0);
        }
        let want = (self.limit - pos).min(CURSOR_BUF_SIZE as u64) as usize;
        let n = self.source.read_into(pos, &mut self.buf[..want])?;
        self.buf_start = pos;
        self.buf_len = n;
        Ok(&self.buf[..n])
    }

    /// Reads the single byte at `pos`, or `Ok(None)` if `pos >= self.limit`.
    #[inline]
    pub fn byte_at(&mut self, pos: u64) -> io::Result<Option<u8>> {
        let slice = self.slice_from(pos)?;
        Ok(slice.first().copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn byte_span_helpers() {
        let s = ByteSpan::new(10, 25);
        assert_eq!(s.len(), 15);
        assert!(!s.is_empty());
        assert!(s.contains(10));
        assert!(s.contains(24));
        assert!(!s.contains(25));
        assert_eq!(s.subspan(2, 5), Some(ByteSpan::new(12, 15)));
        assert_eq!(s.subspan(5, 2), None);
        assert_eq!(s.subspan(0, 16), None);

        let empty = ByteSpan::new(5, 5);
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
    }

    #[test]
    fn memory_source_zero_copy_read() {
        let data = b"hello sparrow json".to_vec();
        let src = ByteSource::from_vec(data.clone());
        assert_eq!(src.len(), data.len() as u64);
        assert!(!src.is_empty());
        assert!(!src.is_mmap());
        assert_eq!(src.as_bytes(), Some(data.as_slice()));

        let slice = src.read_slice(ByteSpan::new(6, 13)).unwrap();
        assert!(matches!(slice, Cow::Borrowed(_)));
        assert_eq!(&*slice, b"sparrow");
        assert_eq!(src.read_byte(0).unwrap(), Some(b'h'));
        assert_eq!(src.read_byte(100).unwrap(), None);
    }

    #[test]
    fn file_mmap_and_fallback_reads() {
        let mut tmp = NamedTempFile::new().unwrap();
        let payload = b"line1\nline2\nline3\n";
        tmp.write_all(payload).unwrap();
        tmp.flush().unwrap();

        let mmap_src = ByteSource::from_file(tmp.path()).unwrap();
        assert_eq!(mmap_src.len(), payload.len() as u64);
        assert!(mmap_src.is_mmap());
        assert!(mmap_src.as_bytes().is_some());
        assert_eq!(
            &*mmap_src.read_slice(ByteSpan::new(6, 11)).unwrap(),
            b"line2"
        );

        let file_src = ByteSource::from_file_no_mmap(tmp.path()).unwrap();
        assert_eq!(file_src.len(), payload.len() as u64);
        assert!(!file_src.is_mmap());
        assert!(file_src.as_bytes().is_none());
        let slice = file_src.read_slice(ByteSpan::new(6, 11)).unwrap();
        assert!(matches!(slice, Cow::Owned(_)));
        assert_eq!(&*slice, b"line2");
        assert_eq!(file_src.read_byte(12).unwrap(), Some(b'l'));
    }

    #[test]
    fn empty_file_handled_cleanly() {
        let tmp = NamedTempFile::new().unwrap();
        let src = ByteSource::from_file(tmp.path()).unwrap();
        assert!(src.is_empty());
        assert_eq!(src.len(), 0);
        assert_eq!(src.as_bytes(), Some(&[][..]));
    }
}

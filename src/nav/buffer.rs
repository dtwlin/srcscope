//! Read-only source buffers and a byte-budgeted buffer cache.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use crate::model::LanguageId;
use crate::syntax::languages;
use crate::text;
use crate::util::fnv1a64;

/// Files larger than this are not displayed (protects memory).
pub const MAX_DISPLAY_BYTES: u64 = 128 * 1024 * 1024;
/// Files larger than this are shown as plain text (no parsing, no outline).
pub const MAX_PARSE_BYTES: usize = 2 * 1024 * 1024;

static NEXT_REV: AtomicU64 = AtomicU64::new(1);

/// Identity of a file on disk at load time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskStamp {
    pub mtime_ns: i64,
    pub size: u64,
}

impl DiskStamp {
    pub fn of(path: &Path) -> std::io::Result<DiskStamp> {
        let meta = std::fs::metadata(path)?;
        Ok(DiskStamp::from_meta(&meta))
    }

    pub fn from_meta(meta: &std::fs::Metadata) -> DiskStamp {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        DiskStamp { mtime_ns, size: meta.len() }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskChange {
    Unchanged,
    Changed,
    Deleted,
}

/// Opens `path` for reading only if it is a regular file. A repository can contain
/// FIFOs or symlinks to devices (`/dev/zero`, `/dev/tty`): opening a FIFO blocks until a
/// writer appears, and reading a device never ends. Such paths are refused before they
/// are opened, the open itself is non-blocking, and the opened file is checked again
/// (closing the race between the two checks).
pub fn open_regular(path: &Path) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    let not_regular = || std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file");
    if !std::fs::metadata(path)?.is_file() {
        return Err(not_regular());
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(not_regular());
    }
    Ok((file, meta))
}

/// Lines longer than this use a lazily-built [`LineIndex`] so far-right cursor math and
/// viewport slicing stay O(1) amortized instead of rescanning from column 0 every frame.
const LONG_LINE_THRESHOLD: usize = 4096;
const CHECKPOINT_STRIDE: usize = 4096;
const MAX_LINE_INDEXES: usize = 256;

#[derive(Clone, Copy, Debug)]
struct Checkpoint {
    byte: usize,
    col: usize,
    chars: usize,
}

#[derive(Debug)]
enum LineIndex {
    /// Every byte is printable ASCII (`0x20..=0x7e`): byte offset == display column == char index.
    PlainAscii,
    /// Checkpoints strictly increasing in `byte`, starting with `(0, 0, 0)`.
    Checkpoints(Vec<Checkpoint>),
}

impl LineIndex {
    fn build(line: &str, tab: usize) -> LineIndex {
        if line.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return LineIndex::PlainAscii;
        }
        let mut cps = Vec::with_capacity(line.len() / CHECKPOINT_STRIDE + 1);
        cps.push(Checkpoint { byte: 0, col: 0, chars: 0 });
        let mut col = 0usize;
        let mut next_mark = CHECKPOINT_STRIDE;
        for (chars, (b, c)) in line.char_indices().enumerate() {
            if b >= next_mark {
                cps.push(Checkpoint { byte: b, col, chars });
                next_mark = b + CHECKPOINT_STRIDE;
            }
            col += text::cells(c, col, tab);
        }
        LineIndex::Checkpoints(cps)
    }

    fn display_col(&self, line: &str, byte_col: usize, tab: usize) -> usize {
        match self {
            LineIndex::PlainAscii => byte_col.min(line.len()),
            LineIndex::Checkpoints(cps) => {
                let idx = cps.partition_point(|cp| cp.byte <= byte_col).saturating_sub(1);
                let cp = cps[idx];
                let mut col = cp.col;
                for (off, c) in line[cp.byte..].char_indices() {
                    if cp.byte + off >= byte_col {
                        break;
                    }
                    col += text::cells(c, col, tab);
                }
                col
            }
        }
    }

    fn byte_at_display_col(&self, line: &str, target: usize, tab: usize) -> usize {
        match self {
            LineIndex::PlainAscii => target.min(line.len()),
            LineIndex::Checkpoints(cps) => {
                let idx = cps.partition_point(|cp| cp.col <= target).saturating_sub(1);
                let cp = cps[idx];
                let mut col = cp.col;
                for (off, c) in line[cp.byte..].char_indices() {
                    let w = text::cells(c, col, tab);
                    if col + w > target {
                        return cp.byte + off;
                    }
                    col += w;
                }
                line.len()
            }
        }
    }

    fn char_col_1based(&self, line: &str, byte_col: usize) -> usize {
        match self {
            LineIndex::PlainAscii => byte_col.min(line.len()) + 1,
            LineIndex::Checkpoints(cps) => {
                let end = text::clamp_to_boundary(line, byte_col);
                let idx = cps.partition_point(|cp| cp.byte <= end).saturating_sub(1);
                let cp = cps[idx];
                cp.chars + line[cp.byte..end].chars().count() + 1
            }
        }
    }

    fn visible_bytes(&self, line: &str, left: usize, width: usize, tab: usize) -> (usize, usize, usize) {
        match self {
            LineIndex::PlainAscii => {
                let first = left.min(line.len());
                let last = left.saturating_add(width).min(line.len()).max(first);
                (first, last, first)
            }
            LineIndex::Checkpoints(cps) => {
                let idx = cps.partition_point(|cp| cp.col <= left).saturating_sub(1);
                let cp = cps[idx];
                let mut col = cp.col;
                let mut first = line.len();
                for (off, c) in line[cp.byte..].char_indices() {
                    let w = text::cells(c, col, tab);
                    if col + w > left {
                        first = cp.byte + off;
                        break;
                    }
                    col += w;
                }
                let right = left.saturating_add(width);
                let (start_col, mut x, mut last) = (col, col, first);
                for (b, c) in line[first..].char_indices() {
                    if x >= right {
                        break;
                    }
                    x += text::cells(c, x, tab);
                    last = first + b + c.len_utf8();
                }
                (first, last, start_col)
            }
        }
    }
}

/// Reads a regular, non-binary file up to `max_bytes` bytes using [`open_regular`].
/// Returns `Ok(None)` if the file exceeds `max_bytes` or contains a NUL byte in its head,
/// and `Err` if the path cannot be opened or is not a regular file (e.g. a FIFO or device).
pub fn read_regular_text(path: &Path, max_bytes: u64) -> std::io::Result<Option<(Vec<u8>, DiskStamp)>> {
    let (mut file, meta) = open_regular(path)?;
    let stamp = DiskStamp::from_meta(&meta);
    if stamp.size > max_bytes {
        return Ok(None);
    }
    let cap = (stamp.size.min(max_bytes) as usize).min(16 << 20);
    let mut bytes = Vec::with_capacity(cap);
    let head_limit = max_bytes.min(8192);
    (&mut file).take(head_limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Ok(None);
    }
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Ok(None);
    }
    let rem = max_bytes.saturating_sub(bytes.len() as u64);
    file.take(rem.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Ok(None);
    }
    Ok(Some((bytes, stamp)))
}

/// An immutable, normalized view of a file.
#[derive(Debug)]
pub struct SourceBuffer {
    pub path: PathBuf,
    pub lang: LanguageId,
    /// Text with `\r\n` normalized to `\n`; invalid UTF-8 replaced.
    pub text: Arc<str>,
    line_starts: Vec<usize>,
    long_lines: Mutex<HashMap<(usize, usize), Arc<LineIndex>>>,
    pub binary: bool,
    pub too_large: bool,
    pub stamp: DiskStamp,
    pub fingerprint: u64,
    /// Unique per load; changes whenever the buffer is reloaded.
    pub rev: u64,
}

impl SourceBuffer {
    pub fn load(path: &Path) -> std::io::Result<SourceBuffer> {
        let (mut file, meta) = open_regular(path)?;
        let stamp = DiskStamp::from_meta(&meta);
        if stamp.size > MAX_DISPLAY_BYTES {
            return Ok(Self::placeholder(path, stamp, false, true));
        }
        // Check the head for NUL bytes before reading the rest: binary files are not shown.
        let initial_cap = (stamp.size.min(MAX_DISPLAY_BYTES) as usize).min(16 << 20).saturating_add(1);
        let mut bytes = Vec::with_capacity(initial_cap);
        (&mut file).take(8192).read_to_end(&mut bytes)?;
        if bytes.contains(&0) {
            return Ok(Self::placeholder(path, stamp, true, false));
        }
        // Bounded even if the file grows while being read.
        file.take(MAX_DISPLAY_BYTES.saturating_sub(bytes.len() as u64)).read_to_end(&mut bytes)?;
        let head = &bytes[..bytes.len().min(8192)];
        let lang = languages::detect(path, head);
        Ok(Self::from_bytes(path, lang, &bytes, stamp))
    }

    pub fn from_bytes(path: &Path, lang: LanguageId, bytes: &[u8], stamp: DiskStamp) -> SourceBuffer {
        let fingerprint = fnv1a64(bytes);
        let text = String::from_utf8_lossy(bytes);
        let text: String = if text.contains("\r\n") { text.replace("\r\n", "\n") } else { text.into_owned() };
        let mut line_starts = vec![0];
        line_starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        if line_starts.len() > 1 && *line_starts.last().unwrap() == text.len() {
            line_starts.pop();
        }
        SourceBuffer {
            path: path.to_path_buf(),
            lang,
            text: Arc::from(text),
            line_starts,
            long_lines: Mutex::new(HashMap::new()),
            binary: false,
            too_large: false,
            stamp,
            fingerprint,
            rev: NEXT_REV.fetch_add(1, Ordering::Relaxed),
        }
    }

    fn placeholder(path: &Path, stamp: DiskStamp, binary: bool, too_large: bool) -> SourceBuffer {
        SourceBuffer {
            path: path.to_path_buf(),
            lang: LanguageId::PlainText,
            text: Arc::from(""),
            line_starts: vec![0],
            long_lines: Mutex::new(HashMap::new()),
            binary,
            too_large,
            stamp,
            fingerprint: 0,
            rev: NEXT_REV.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    pub fn line_start(&self, line: usize) -> usize {
        self.line_starts.get(line).copied().unwrap_or(self.text.len())
    }

    /// End of the line's content (excluding the newline).
    pub fn line_end(&self, line: usize) -> usize {
        if line >= self.line_count() {
            return self.text.len();
        }
        match self.line_starts.get(line + 1) {
            Some(&next) => next - 1,
            None => self.text.len() - usize::from(self.text.ends_with('\n')),
        }
    }

    pub fn line(&self, line: usize) -> &str {
        if line >= self.line_count() {
            return "";
        }
        &self.text[self.line_start(line)..self.line_end(line)]
    }

    fn line_index(&self, line: usize, tab: usize) -> Option<Arc<LineIndex>> {
        let text = self.line(line);
        if text.len() <= LONG_LINE_THRESHOLD {
            return None;
        }
        let key = (line, tab.max(1));
        if let Some(idx) = self.long_lines.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned() {
            return Some(idx);
        }
        let idx = Arc::new(LineIndex::build(text, key.1));
        let mut cache = self.long_lines.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= MAX_LINE_INDEXES {
            cache.clear();
        }
        cache.insert(key, idx.clone());
        Some(idx)
    }

    /// Display column of `byte_col` on `line`, cached for long lines.
    pub fn display_col(&self, line: usize, byte_col: usize, tab: usize) -> usize {
        let text = self.line(line);
        if text.len() <= LONG_LINE_THRESHOLD || byte_col <= LONG_LINE_THRESHOLD {
            return text::display_col(text, byte_col, tab);
        }
        match self.line_index(line, tab) {
            Some(idx) => idx.display_col(text, byte_col, tab),
            None => text::display_col(text, byte_col, tab),
        }
    }

    /// Byte offset covering display column `target` on `line`, cached for long lines.
    pub fn byte_at_display_col(&self, line: usize, target: usize, tab: usize) -> usize {
        let text = self.line(line);
        if text.len() <= LONG_LINE_THRESHOLD {
            return text::byte_at_display_col(text, target, tab);
        }
        match self.line_index(line, tab) {
            Some(idx) => idx.byte_at_display_col(text, target, tab),
            None => text::byte_at_display_col(text, target, tab),
        }
    }

    /// 1-based character column of `byte_col` on `line`, cached for long lines.
    pub fn char_col_1based(&self, line: usize, byte_col: usize, tab: usize) -> usize {
        let text = self.line(line);
        if text.len() <= LONG_LINE_THRESHOLD || byte_col <= LONG_LINE_THRESHOLD {
            return text::char_col_1based(text, byte_col);
        }
        match self.line_index(line, tab) {
            Some(idx) => idx.char_col_1based(text, byte_col),
            None => text::char_col_1based(text, byte_col),
        }
    }

    /// Visible byte range `[first, last)` and starting display column for `[left, left + width)`.
    pub fn visible_bytes(&self, line: usize, left: usize, width: usize, tab: usize) -> (usize, usize, usize) {
        let text = self.line(line);
        if text.len() <= LONG_LINE_THRESHOLD {
            return text::visible_bytes(text, left, width, tab);
        }
        match self.line_index(line, tab) {
            Some(idx) => idx.visible_bytes(text, left, width, tab),
            None => text::visible_bytes(text, left, width, tab),
        }
    }

    /// Line index containing byte offset `byte`.
    pub fn line_of_byte(&self, byte: usize) -> usize {
        match self.line_starts.binary_search(&byte) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        }
    }

    /// True when Tree-sitter parsing and outline extraction should run.
    pub fn parseable(&self) -> bool {
        !self.binary && !self.too_large && self.text.len() <= MAX_PARSE_BYTES
    }

    /// Compares the file on disk with this buffer: cheap stat first, content hash only
    /// for a same-size text file (a size change, or a binary or oversized file, is
    /// decided from the stat alone, so this never reads more than a displayable file).
    pub fn disk_change(&self) -> DiskChange {
        let Ok(stamp) = DiskStamp::of(&self.path) else {
            return DiskChange::Deleted;
        };
        if stamp == self.stamp {
            return DiskChange::Unchanged;
        }
        if self.binary || self.too_large || stamp.size != self.stamp.size || stamp.size > MAX_DISPLAY_BYTES {
            return DiskChange::Changed;
        }
        let read = open_regular(&self.path).and_then(|(file, _)| {
            let mut bytes = Vec::with_capacity(stamp.size as usize);
            file.take(MAX_DISPLAY_BYTES).read_to_end(&mut bytes).map(|_| bytes)
        });
        match read {
            Ok(bytes) if fnv1a64(&bytes) == self.fingerprint => DiskChange::Unchanged,
            Ok(_) => DiskChange::Changed,
            Err(_) => DiskChange::Deleted,
        }
    }

    pub fn approx_bytes(&self) -> usize {
        self.text.len() + self.line_starts.len() * std::mem::size_of::<usize>() + 256
    }
}

struct CacheEntry {
    buf: Arc<SourceBuffer>,
    last_used: u64,
}

/// LRU cache of loaded buffers bounded by total bytes.
pub struct BufferCache {
    entries: HashMap<PathBuf, CacheEntry>,
    evicted: Vec<PathBuf>,
    budget: usize,
    used: usize,
    clock: u64,
}

impl BufferCache {
    pub fn new(budget_bytes: usize) -> BufferCache {
        BufferCache { entries: HashMap::new(), evicted: Vec::new(), budget: budget_bytes, used: 0, clock: 0 }
    }

    /// Returns the cached buffer or loads it. A cached buffer whose file changed on disk
    /// (by size or modification time) is reloaded, so navigating back to a file edited
    /// elsewhere never shows stale text. `pinned` paths are never evicted.
    pub fn get(&mut self, path: &Path, pinned: &[&Path]) -> std::io::Result<Arc<SourceBuffer>> {
        self.clock += 1;
        if let Some(e) = self.entries.get_mut(path) {
            // If the file vanished, keep showing the last copy.
            if DiskStamp::of(path).map_or(true, |s| s == e.buf.stamp) {
                e.last_used = self.clock;
                return Ok(e.buf.clone());
            }
        }
        let buf = Arc::new(SourceBuffer::load(path)?);
        self.insert(buf.clone(), pinned);
        Ok(buf)
    }

    pub fn peek(&self, path: &Path) -> Option<Arc<SourceBuffer>> {
        self.entries.get(path).map(|e| e.buf.clone())
    }

    /// Replaces a buffer after a reload. The newly inserted buffer itself is never evicted
    /// in the same call even if `pinned_bytes + buf.approx_bytes() > budget`.
    pub fn insert(&mut self, buf: Arc<SourceBuffer>, pinned: &[&Path]) {
        self.clock += 1;
        let inserted = buf.path.clone();
        if let Some(old) = self.entries.remove(&inserted) {
            self.used = self.used.saturating_sub(old.buf.approx_bytes());
        }
        self.used += buf.approx_bytes();
        self.entries.insert(inserted.clone(), CacheEntry { buf, last_used: self.clock });
        self.evict(pinned, &inserted);
    }

    pub fn remove(&mut self, path: &Path) {
        if let Some(old) = self.entries.remove(path) {
            self.used = self.used.saturating_sub(old.buf.approx_bytes());
        }
    }

    fn evict(&mut self, pinned: &[&Path], keep: &Path) {
        while self.used > self.budget && self.entries.len() > 1 {
            let victim = self
                .entries
                .iter()
                .filter(|(p, _)| p.as_path() != keep && !pinned.contains(&p.as_path()))
                .min_by_key(|(_, e)| e.last_used)
                .map(|(p, _)| p.clone());
            match victim {
                Some(p) => {
                    self.remove(&p);
                    self.evicted.push(p);
                }
                None => break,
            }
        }
    }

    /// Drains paths evicted since the last call (used to notify running LSP servers with `didClose`).
    pub fn take_evicted(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.evicted)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(text: &str) -> SourceBuffer {
        SourceBuffer::from_bytes(Path::new("t.c"), LanguageId::C, text.as_bytes(), DiskStamp { mtime_ns: 0, size: 0 })
    }

    #[test]
    fn splits_lines_and_normalizes_crlf() {
        let b = buf("a\r\nbc\r\n\r\nd");
        assert_eq!(b.line_count(), 4);
        assert_eq!(b.line(0), "a");
        assert_eq!(b.line(1), "bc");
        assert_eq!(b.line(2), "");
        assert_eq!(b.line(3), "d");
        assert_eq!(b.line(9), "");
        assert_eq!(b.line_of_byte(b.line_start(1) + 1), 1);
        let b = buf("x\ny\n");
        assert_eq!(b.line_count(), 2);
        assert_eq!(b.line(1), "y");
        let b = buf("\n");
        assert_eq!(b.line_count(), 1);
        assert_eq!(b.line(0), "");
        let b = buf("");
        assert_eq!(b.line_count(), 1);
        assert_eq!(b.line(0), "");
    }

    #[test]
    fn detects_binary_and_changes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.bin");
        std::fs::write(&p, b"ab\0cd").unwrap();
        assert!(SourceBuffer::load(&p).unwrap().binary);
        let p = dir.path().join("a.c");
        std::fs::write(&p, b"int x;\n").unwrap();
        let b = SourceBuffer::load(&p).unwrap();
        assert_eq!(b.lang, LanguageId::C);
        assert_eq!(b.disk_change(), DiskChange::Unchanged);
        // Same-size rewrite with bumped mtime exercises the FNV-1a content re-hash branch.
        let t_base = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::write(&p, b"int x;\n").unwrap();
        std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_modified(t_base).unwrap();
        assert_eq!(b.disk_change(), DiskChange::Unchanged, "same-size identical bytes with new mtime stay unchanged");

        std::fs::write(&p, b"int y;\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(t_base + std::time::Duration::from_secs(2))
            .unwrap();
        assert_eq!(b.disk_change(), DiskChange::Changed, "same-size modified bytes must be detected by FNV-1a re-hash");

        // Size-changing rewrite hits the cheap stat fast-path.
        std::fs::write(&p, b"int yy;\n").unwrap();
        assert_eq!(b.disk_change(), DiskChange::Changed);
        std::fs::remove_file(&p).unwrap();
        assert_eq!(b.disk_change(), DiskChange::Deleted);
    }

    #[test]
    fn cache_evicts_least_recent_but_keeps_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for i in 0..4 {
            let p = dir.path().join(format!("f{i}.txt"));
            std::fs::write(&p, vec![b'x'; 1000]).unwrap();
            paths.push(p);
        }
        let mut cache = BufferCache::new(2600);
        let pinned = [paths[0].as_path()];
        for p in &paths {
            cache.get(p, &pinned).unwrap();
        }
        assert!(cache.peek(&paths[0]).is_some(), "pinned entry evicted");
        assert!(cache.peek(&paths[3]).is_some());
        assert!(cache.len() <= 3);
    }

    #[test]
    fn cache_never_self_evicts_newly_inserted_buffer_when_pinned_exceeds_budget() {
        let dir = tempfile::tempdir().unwrap();
        let p_old = dir.path().join("old.rs");
        let p_new = dir.path().join("new.rs");
        std::fs::write(&p_old, vec![b'a'; 2000]).unwrap();
        std::fs::write(&p_new, vec![b'b'; 2000]).unwrap();
        let mut cache = BufferCache::new(1500);
        cache.get(&p_old, &[]).unwrap();
        // `p_old` is pinned while loading `p_new` (just like `open_path` keeps the previous file
        // pinned until `load_buffer` returns). `p_new` must stay cached and NOT appear in evicted.
        cache.get(&p_new, &[p_old.as_path()]).unwrap();
        assert!(cache.peek(&p_old).is_some(), "pinned buffer should remain");
        assert!(cache.peek(&p_new).is_some(), "newly inserted buffer must not self-evict");
        assert!(cache.take_evicted().is_empty(), "newly inserted buffer must not trigger didClose");
    }

    #[test]
    fn cache_reloads_files_changed_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.c");
        std::fs::write(&p, "int a;\n").unwrap();
        let mut cache = BufferCache::new(1 << 20);
        let first = cache.get(&p, &[]).unwrap();
        assert_eq!(cache.get(&p, &[]).unwrap().rev, first.rev, "unchanged files come from the cache");
        std::fs::write(&p, "int a;\nint b;\n").unwrap();
        let second = cache.get(&p, &[]).unwrap();
        assert_ne!(second.rev, first.rev);
        assert_eq!(second.line(1), "int b;", "an external edit is picked up on the next visit");
        std::fs::remove_file(&p).unwrap();
        assert_eq!(cache.get(&p, &[]).unwrap().rev, second.rev, "a deleted file keeps its last copy");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_fifos_devices_and_directories_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.c");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let start = std::time::Instant::now();
        assert!(SourceBuffer::load(&fifo).is_err(), "a FIFO is not opened");
        let zero = dir.path().join("zero.c");
        std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();
        assert!(SourceBuffer::load(&zero).is_err(), "a symlink to a device is not read");
        assert!(SourceBuffer::load(dir.path()).is_err());
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
        let mut cache = BufferCache::new(1 << 20);
        assert!(cache.get(&fifo, &[]).is_err());
    }

    #[test]
    fn disk_change_decides_resized_and_oversized_files_from_the_stat() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("huge.log");
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(MAX_DISPLAY_BYTES + 1).unwrap(); // sparse
        let b = SourceBuffer::load(&p).unwrap();
        assert!(b.too_large);
        f.set_len(MAX_DISPLAY_BYTES + 4096).unwrap();
        let start = std::time::Instant::now();
        assert_eq!(b.disk_change(), DiskChange::Changed);
        assert!(start.elapsed() < std::time::Duration::from_millis(100), "the file was read: {:?}", start.elapsed());
    }

    #[test]
    fn long_line_index_matches_direct_text_helpers() {
        let ascii = "abcdefghij0123456789".repeat(600); // 12,000 bytes
        let mut mixed = String::new();
        for i in 0..700 {
            mixed.push_str("\tab漢e\u{0301}\u{1b}\u{202e}");
            if i % 7 == 0 {
                mixed.push_str(&"\u{0301}".repeat(40));
            }
            mixed.push_str("xyz");
        }
        let full = format!("{ascii}\n{mixed}\n");
        let b = buf(&full);
        for (line_idx, text) in [(0, ascii.as_str()), (1, mixed.as_str())] {
            for tab in [2, 4, 8] {
                let mut byte_samples = vec![0, 1, 2, 3, 4095, 4096, 4097, text.len(), text.len() + 10];
                let step = (text.len() / 80).max(1);
                for x in (0..text.len()).step_by(step) {
                    byte_samples.push(x);
                }
                for byte_col in byte_samples {
                    assert_eq!(
                        b.display_col(line_idx, byte_col, tab),
                        text::display_col(text, byte_col, tab),
                        "display_col line={line_idx} byte={byte_col} tab={tab}"
                    );
                    assert_eq!(
                        b.char_col_1based(line_idx, byte_col, tab),
                        text::char_col_1based(text, byte_col),
                        "char_col line={line_idx} byte={byte_col}"
                    );
                }
                let total_w = text::line_width(text, tab);
                let mut col_samples =
                    vec![0, 1, 2, 3, 4095, 4096, 4097, total_w.saturating_sub(1), total_w, total_w + 5];
                let cstep = (total_w / 80).max(1);
                for x in (0..total_w).step_by(cstep) {
                    col_samples.push(x);
                }
                for col in col_samples {
                    assert_eq!(
                        b.byte_at_display_col(line_idx, col, tab),
                        text::byte_at_display_col(text, col, tab),
                        "byte_at_display_col line={line_idx} col={col} tab={tab}"
                    );
                    assert_eq!(
                        b.visible_bytes(line_idx, col, 120, tab),
                        text::visible_bytes(text, col, 120, tab),
                        "visible_bytes line={line_idx} left={col} tab={tab}"
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_regular_text_refuses_fifo_device_binary_and_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("p.c");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(read_regular_text(&fifo, 1024).is_err());

        let zero = dir.path().join("z.c");
        std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();
        assert!(read_regular_text(&zero, 1024).is_err());

        let bin = dir.path().join("b.c");
        std::fs::write(&bin, b"int x;\0").unwrap();
        assert!(read_regular_text(&bin, 1024).unwrap().is_none());

        let big = dir.path().join("big.c");
        std::fs::write(&big, vec![b'a'; 200]).unwrap();
        assert!(read_regular_text(&big, 100).unwrap().is_none());
        let (got, _) = read_regular_text(&big, 200).unwrap().unwrap();
        assert_eq!(got.len(), 200);
    }
}

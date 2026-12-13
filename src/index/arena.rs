//! In-memory symbol arena and fuzzy matching.
//!
//! The arena is a list of immutable chunks shared with worker threads through `Arc`s.
//! Publishing an update appends a chunk and bumps per-file generations, so updates are
//! O(batch) rather than O(index). Entries whose generation no longer matches their file
//! are dead and skipped; `compact` rebuilds the chunks when too many are dead.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use frizbee::{Config as FuzzyConfig, Matcher};

use crate::model::{LanguageId, SymbolKind, Visibility};

/// Longest symbol name kept in memory.
const MAX_NAME: usize = 512;
/// Fuzzy matching runs in batches of this many items so cancellation stays responsive.
const MICRO_BATCH: usize = 2048;

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub rel_path: Arc<str>,
    pub lang: LanguageId,
    pub generation: u32,
    pub alive: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct SymEntry {
    name_off: u32,
    name_len: u16,
    owner_off: u32,
    owner_len: u16,
    pub kind: SymbolKind,
    pub visibility: Visibility,
    pub is_declaration: bool,
    pub file_id: u32,
    pub generation: u32,
    pub line: u32,
    pub col: u32,
}

#[derive(Debug, Default)]
pub struct ArenaChunk {
    pool: String,
    entries: Vec<SymEntry>,
}

impl ArenaChunk {
    pub fn entries(&self) -> &[SymEntry] {
        &self.entries
    }

    pub fn name(&self, e: &SymEntry) -> &str {
        &self.pool[e.name_off as usize..e.name_off as usize + e.name_len as usize]
    }

    pub fn owner(&self, e: &SymEntry) -> Option<&str> {
        (e.owner_len > 0).then(|| &self.pool[e.owner_off as usize..e.owner_off as usize + e.owner_len as usize])
    }

    fn push_str(&mut self, s: &str) -> (u32, u16) {
        let s = crate::util::truncate_on_char_boundary(s, MAX_NAME);
        let off = u32::try_from(self.pool.len()).unwrap_or(u32::MAX);
        self.pool.push_str(s);
        (off, s.len() as u16)
    }
}

/// A symbol as delivered by the indexer.
#[derive(Clone, Debug)]
pub struct ArenaSym {
    pub name: String,
    pub owner: Option<String>,
    pub kind: SymbolKind,
    pub visibility: Visibility,
    pub is_declaration: bool,
    pub line: u32,
    pub col: u32,
}

/// Symbols for one file, replacing whatever the arena had for it.
#[derive(Clone, Debug)]
pub struct FileUpdate {
    pub file_id: u32,
    pub rel_path: Arc<str>,
    pub lang: LanguageId,
    pub symbols: Vec<ArenaSym>,
}

/// Immutable view shared with worker threads.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub files: Arc<Vec<Option<FileEntry>>>,
    pub chunks: Arc<Vec<Arc<ArenaChunk>>>,
}

impl Snapshot {
    pub fn file(&self, id: u32) -> Option<&FileEntry> {
        self.files.get(id as usize).and_then(Option::as_ref).filter(|f| f.alive)
    }

    pub fn is_live(&self, e: &SymEntry) -> bool {
        self.file(e.file_id).is_some_and(|f| f.generation == e.generation)
    }
}

/// Reference to one arena entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SymRef {
    pub chunk: u32,
    pub entry: u32,
}

/// Main-thread owner of the arena plus a name index for exact lookups.
#[derive(Default)]
pub struct Arena {
    snap: Snapshot,
    names: HashMap<Box<str>, Vec<SymRef>>,
    by_path: HashMap<Arc<str>, u32>,
    per_file: HashMap<u32, usize>,
    total: usize,
    dead: usize,
}

impl Arena {
    pub fn snapshot(&self) -> Snapshot {
        self.snap.clone()
    }

    pub fn file_id(&self, rel_path: &str) -> Option<u32> {
        self.by_path.get(rel_path).copied()
    }

    pub fn file(&self, id: u32) -> Option<&FileEntry> {
        self.snap.file(id)
    }

    pub fn live_symbols(&self) -> usize {
        self.total - self.dead
    }

    pub fn total_symbols(&self) -> usize {
        self.total
    }

    pub fn live_files(&self) -> usize {
        self.by_path.len()
    }

    /// Applies updates as one new chunk.
    pub fn apply(&mut self, updates: Vec<FileUpdate>) {
        if updates.is_empty() {
            return;
        }
        let files = Arc::make_mut(&mut self.snap.files);
        let mut chunk = ArenaChunk::default();
        for u in &updates {
            let idx = u.file_id as usize;
            if files.len() <= idx {
                files.resize(idx + 1, None);
            }
            let generation = match &files[idx] {
                Some(old) => {
                    if old.rel_path != u.rel_path && self.by_path.get(&old.rel_path).copied() == Some(u.file_id) {
                        self.by_path.remove(&old.rel_path);
                    }
                    self.dead += self.per_file.get(&u.file_id).copied().unwrap_or(0);
                    old.generation.wrapping_add(1)
                }
                None => 0,
            };
            files[idx] = Some(FileEntry { rel_path: u.rel_path.clone(), lang: u.lang, generation, alive: true });
            self.by_path.insert(u.rel_path.clone(), u.file_id);
            self.per_file.insert(u.file_id, u.symbols.len());
            self.total += u.symbols.len();
            for s in &u.symbols {
                let (name_off, name_len) = chunk.push_str(&s.name);
                let (owner_off, owner_len) = match &s.owner {
                    Some(o) => chunk.push_str(o),
                    None => (0, 0),
                };
                chunk.entries.push(SymEntry {
                    name_off,
                    name_len,
                    owner_off,
                    owner_len,
                    kind: s.kind,
                    visibility: s.visibility,
                    is_declaration: s.is_declaration,
                    file_id: u.file_id,
                    generation,
                    line: s.line,
                    col: s.col,
                });
            }
        }
        self.push_chunk(chunk);
    }

    fn push_chunk(&mut self, mut chunk: ArenaChunk) {
        // Chunks are immutable from here on; drop growth slack (up to half the memory).
        chunk.entries.shrink_to_fit();
        chunk.pool.shrink_to_fit();
        let ci = self.snap.chunks.len() as u32;
        for (ei, e) in chunk.entries.iter().enumerate() {
            self.names.entry(chunk.name(e).into()).or_default().push(SymRef { chunk: ci, entry: ei as u32 });
        }
        Arc::make_mut(&mut self.snap.chunks).push(Arc::new(chunk));
    }

    /// Marks files as deleted.
    pub fn remove(&mut self, file_ids: &[u32]) {
        let files = Arc::make_mut(&mut self.snap.files);
        for &id in file_ids {
            if let Some(Some(f)) = files.get_mut(id as usize) {
                f.alive = false;
                if self.by_path.get(&f.rel_path).copied() == Some(id) {
                    self.by_path.remove(&f.rel_path);
                }
                self.dead += self.per_file.remove(&id).unwrap_or(0);
            }
        }
    }

    /// Live entries named exactly `name`.
    pub fn lookup(&self, name: &str) -> Vec<(SymRef, &ArenaChunk, &SymEntry)> {
        let Some(refs) = self.names.get(name) else { return Vec::new() };
        refs.iter()
            .filter_map(|r| {
                let chunk = self.snap.chunks.get(r.chunk as usize)?;
                let e = chunk.entries.get(r.entry as usize)?;
                self.snap.is_live(e).then_some((*r, chunk.as_ref(), e))
            })
            .collect()
    }

    pub fn get(&self, r: SymRef) -> Option<(&ArenaChunk, &SymEntry)> {
        let chunk = self.snap.chunks.get(r.chunk as usize)?;
        Some((chunk.as_ref(), chunk.entries.get(r.entry as usize)?))
    }

    /// True when enough entries are dead that `compact` is worthwhile.
    pub fn needs_compaction(&self) -> bool {
        self.dead > 50_000 && self.dead * 10 > self.total
    }

    /// Rebuilds chunks keeping only live entries.
    pub fn compact(&mut self) {
        *self = Arena::from_snapshot(&self.snap);
    }

    /// Builds a compacted [`Arena`] from an immutable [`Snapshot`] (may run off the UI thread).
    /// Preserves file IDs and generations so concurrent updates can be replayed on top.
    pub fn from_snapshot(snap: &Snapshot) -> Arena {
        let mut arena = Arena::default();
        let files = (*snap.files).clone();
        for (id, entry) in files.iter().enumerate() {
            if let Some(f) = entry
                && f.alive
            {
                arena.by_path.insert(f.rel_path.clone(), id as u32);
            }
        }
        arena.snap.files = Arc::new(files);
        let mut chunk = ArenaChunk::default();
        let mut total = 0;
        for c in snap.chunks.iter() {
            for e in &c.entries {
                if !snap.is_live(e) {
                    continue;
                }
                let (name_off, name_len) = chunk.push_str(c.name(e));
                let (owner_off, owner_len) = match c.owner(e) {
                    Some(o) => chunk.push_str(o),
                    None => (0, 0),
                };
                chunk.entries.push(SymEntry { name_off, name_len, owner_off, owner_len, ..*e });
                *arena.per_file.entry(e.file_id).or_insert(0) += 1;
                total += 1;
                if chunk.entries.len() >= 65_536 {
                    arena.push_chunk(std::mem::take(&mut chunk));
                }
            }
        }
        if !chunk.entries.is_empty() {
            arena.push_chunk(chunk);
        }
        arena.total = total;
        arena.dead = 0;
        arena
    }
}

/// One fuzzy match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FuzzyHit {
    pub score: u16,
    pub item: SymRef,
}

/// Upper bounds on fuzzy queries so `frizbee`'s Smith-Waterman matrix (~4 KiB per query byte)
/// stays small even if a user pastes a long single line into a picker.
const MAX_FUZZY_QUERY_BYTES: usize = 512;
const MAX_FUZZY_ATOMS: usize = 16;

fn query_cannot_match(query: &str, max_item_bytes: usize) -> bool {
    if query.len() > MAX_FUZZY_QUERY_BYTES {
        return true;
    }
    let mut atoms = 0usize;
    for tok in query.split_whitespace() {
        atoms += 1;
        if atoms > MAX_FUZZY_ATOMS {
            return true;
        }
        if !tok.starts_with('!') && !tok.contains('|') {
            let core = tok.trim_start_matches(['\'', '^']).trim_end_matches('$');
            if core.chars().count() > max_item_bytes {
                return true;
            }
        }
    }
    false
}

/// Fuzzy-matches live symbol names. Must be called from inside a Rayon pool (the
/// interactive pool); returns `None` if cancelled.
pub fn fuzzy_symbols(snap: &Snapshot, query: &str, limit: usize, cancel: &AtomicBool) -> Option<Vec<FuzzyHit>> {
    use rayon::prelude::*;
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    if limit == 0 || snap.chunks.is_empty() || query_cannot_match(query, 512) {
        return Some(Vec::new());
    }
    let cfg = FuzzyConfig::default();
    let template = Matcher::from_query(query, &cfg);
    let mut hits: Vec<FuzzyHit> = snap
        .chunks
        .par_iter()
        .enumerate()
        .map_init(
            || (!cancel.load(Ordering::Relaxed)).then(|| template.clone()),
            |matcher, (ci, chunk)| {
                let mut out = Vec::new();
                if cancel.load(Ordering::Relaxed) {
                    return out;
                }
                let Some(matcher) = matcher.as_mut() else {
                    return out;
                };
                let mut names: Vec<&str> = Vec::with_capacity(MICRO_BATCH);
                let mut idx: Vec<u32> = Vec::with_capacity(MICRO_BATCH);
                for (bi, batch) in chunk.entries.chunks(MICRO_BATCH).enumerate() {
                    if cancel.load(Ordering::Relaxed) {
                        return out;
                    }
                    names.clear();
                    idx.clear();
                    for (k, e) in batch.iter().enumerate() {
                        if snap.is_live(e) && !(e.kind == SymbolKind::Field && e.visibility == Visibility::Private) {
                            names.push(chunk.name(e));
                            idx.push((bi * MICRO_BATCH + k) as u32);
                        }
                    }
                    for m in match_strs(matcher, &names) {
                        out.push(FuzzyHit {
                            score: m.score,
                            item: SymRef { chunk: ci as u32, entry: idx[m.index as usize] },
                        });
                    }
                    top_k(&mut out, limit);
                }
                out
            },
        )
        .flatten()
        .collect();
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    top_k(&mut hits, limit);
    Some(hits)
}

/// Fuzzy-matches strings (file paths, outline names). Returns `(score, index)` best first.
/// Runs in parallel only when called from inside a Rayon pool (never the global pool).
pub fn fuzzy_strings<S: AsRef<str> + Sync>(
    items: &[S],
    query: &str,
    limit: usize,
    cancel: &AtomicBool,
) -> Option<Vec<(u16, u32)>> {
    use rayon::prelude::*;
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    if limit == 0 || items.is_empty() || query_cannot_match(query, 4096) {
        return Some(Vec::new());
    }
    let cfg = FuzzyConfig::default();
    let part_len = MICRO_BATCH * 8;
    let run_part = |matcher: &mut Matcher, (ci, part): (usize, &[S])| {
        let mut out = Vec::new();
        let mut names: Vec<&str> = Vec::with_capacity(MICRO_BATCH);
        for (bi, batch) in part.chunks(MICRO_BATCH).enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return out;
            }
            let base = ci * part_len + bi * MICRO_BATCH;
            names.clear();
            names.extend(batch.iter().map(AsRef::as_ref));
            for m in match_strs(matcher, &names) {
                out.push((m.score, (base + m.index as usize) as u32));
            }
            out.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            out.truncate(limit);
        }
        out
    };
    let mut hits: Vec<(u16, u32)> = if rayon::current_thread_index().is_some() {
        let template = Matcher::from_query(query, &cfg);
        items
            .par_chunks(part_len)
            .enumerate()
            .map_init(
                || (!cancel.load(Ordering::Relaxed)).then(|| template.clone()),
                |matcher, part| {
                    if cancel.load(Ordering::Relaxed) {
                        return Vec::new();
                    }
                    let Some(matcher) = matcher.as_mut() else {
                        return Vec::new();
                    };
                    run_part(matcher, part)
                },
            )
            .flatten()
            .collect()
    } else {
        let mut matcher = Matcher::from_query(query, &cfg);
        items.chunks(part_len).enumerate().flat_map(|part| run_part(&mut matcher, part)).collect()
    };
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    hits.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    hits.truncate(limit);
    Some(hits)
}

/// The single instantiation of frizbee's list matcher. Its SIMD kernels are generic and
/// large; every distinct element type passed to `match_list` adds minutes to optimized
/// builds, so all callers convert to `&str` first.
fn match_strs(matcher: &mut Matcher, items: &[&str]) -> Vec<frizbee::Match> {
    matcher.match_list(items)
}

/// Byte offsets of `query` characters in `haystack`, for highlighting only (ranking uses
/// frizbee). Picks the shortest window holding the query as a case-insensitive
/// subsequence: a forward scan finds the first complete match, a backward scan tightens
/// its start. Returns nothing when the query only matched with typos.
///
/// Kept local on purpose: frizbee's index-returning API instantiates another large set
/// of generic SIMD kernels, which roughly doubled optimized build time.
pub fn match_positions(haystack: &str, query: &str) -> Vec<usize> {
    let q: Vec<char> = query.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect();
    if q.is_empty() {
        return Vec::new();
    }
    let h: Vec<(usize, char)> =
        haystack.char_indices().map(|(i, c)| (i, c.to_lowercase().next().unwrap_or(c))).collect();
    let mut qi = 0;
    let Some(end) = h.iter().position(|&(_, c)| {
        if c == q[qi] {
            qi += 1;
        }
        qi == q.len()
    }) else {
        return Vec::new();
    };
    let mut qi = q.len();
    let start = (0..=end)
        .rev()
        .find(|&k| {
            if h[k].1 == q[qi - 1] {
                qi -= 1;
            }
            qi == 0
        })
        .unwrap_or(0);
    let mut qi = 0;
    let mut out = Vec::with_capacity(q.len());
    for &(b, c) in &h[start..=end] {
        if qi < q.len() && c == q[qi] {
            out.push(b);
            qi += 1;
        }
    }
    out
}

fn top_k(v: &mut Vec<FuzzyHit>, k: usize) {
    v.sort_unstable_by(|a, b| {
        b.score.cmp(&a.score).then((a.item.chunk, a.item.entry).cmp(&(b.item.chunk, b.item.entry)))
    });
    v.truncate(k);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sym(name: &str, line: u32) -> ArenaSym {
        ArenaSym {
            name: name.into(),
            owner: None,
            kind: SymbolKind::Function,
            visibility: Visibility::Public,
            is_declaration: false,
            line,
            col: 0,
        }
    }

    fn update(id: u32, path: &str, names: &[&str]) -> FileUpdate {
        FileUpdate {
            file_id: id,
            rel_path: Arc::from(path),
            lang: LanguageId::C,
            symbols: names.iter().enumerate().map(|(i, n)| sym(n, i as u32)).collect(),
        }
    }

    #[test]
    fn reindex_replaces_entries_via_generations() {
        let mut a = Arena::default();
        a.apply(vec![update(1, "a.c", &["foo", "bar"]), update(2, "b.c", &["foo"])]);
        assert_eq!(a.lookup("foo").len(), 2);
        let old_snapshot = a.snapshot();
        a.apply(vec![update(1, "a.c", &["baz"])]);
        assert_eq!(a.lookup("foo").len(), 1);
        assert_eq!(a.lookup("bar").len(), 0);
        assert_eq!(a.lookup("baz").len(), 1);
        assert_eq!(a.live_symbols(), 2);
        // Snapshots handed to workers earlier are unaffected.
        assert_eq!(old_snapshot.chunks.len(), 1);
        a.remove(&[2]);
        assert!(a.lookup("foo").is_empty());
        assert_eq!(a.file_id("b.c"), None);
    }

    #[test]
    fn compaction_preserves_live_entries() {
        let mut a = Arena::default();
        for round in 0..3 {
            a.apply(vec![update(1, "a.c", &["alpha", &format!("r{round}")])]);
        }
        a.apply(vec![update(2, "b.c", &["beta"])]);
        a.remove(&[2]);
        let snap = a.snapshot();
        a.compact();
        assert_eq!(a.snapshot().chunks.len(), 1);
        assert_eq!(a.lookup("alpha").len(), 1);
        assert_eq!(a.lookup("r2").len(), 1);
        assert!(a.lookup("r0").is_empty());
        assert_eq!(a.file_id("b.c"), None);

        // Off-thread compaction from a snapshot replays subsequent updates identically.
        let mut b = Arena::from_snapshot(&snap);
        b.apply(vec![update(1, "a.c", &["gamma"])]);
        assert_eq!(b.lookup("gamma").len(), 1);
        assert!(b.lookup("alpha").is_empty());
        assert_eq!(b.live_symbols(), 1);

        // Reusing a file_id with a different rel_path clears the stale path mapping.
        b.apply(vec![update(1, "renamed.c", &["delta"])]);
        assert_eq!(b.file_id("a.c"), None);
        assert_eq!(b.file_id("renamed.c"), Some(1));
        assert_eq!(b.live_files(), 1);
    }

    #[test]
    fn fuzzy_search_finds_and_cancels() {
        let mut a = Arena::default();
        let names: Vec<String> = (0..10_000).map(|i| format!("symbol_{i}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        a.apply(vec![update(1, "a.c", &refs), update(2, "b.c", &["resolve_definition"])]);
        let cancel = AtomicBool::new(false);
        let hits = fuzzy_symbols(&a.snapshot(), "rsdef", 10, &cancel).unwrap();
        let snap = a.snapshot();
        let (chunk, e) = (&snap.chunks[hits[0].item.chunk as usize], hits[0].item.entry as usize);
        assert_eq!(chunk.name(&chunk.entries()[e]), "resolve_definition");
        cancel.store(true, Ordering::Relaxed);
        assert!(fuzzy_symbols(&snap, "sym", 10, &cancel).is_none());

        let files = vec!["src/index/store.rs", "src/main.rs", "README.md"];
        let ok = AtomicBool::new(false);
        let got = fuzzy_strings(&files, "istore", 5, &ok).unwrap();
        assert_eq!(got[0].1, 0);
        // Highlights prefer the tightest window (the file name, not scattered letters).
        assert_eq!(match_positions("src/index/store.rs", "store"), vec![10, 11, 12, 13, 14]);
        assert_eq!(match_positions("Ärger_Fn", "äfn"), vec![0, 7, 8]);
        assert!(match_positions("abc", "abd").is_empty());
        assert!(match_positions("abc", "  ").is_empty());
    }

    #[test]
    fn fuzzy_search_bounds_long_query_work_and_checks_cancel_before_matcher() {
        use std::time::{Duration, Instant};
        // Unbounded work takes seconds; the slack absorbs debug builds on busy CI runners.
        let bound = Duration::from_millis(if cfg!(debug_assertions) { 250 } else { 50 });

        let mut a = Arena::default();
        for c in 0..20u32 {
            a.apply(vec![update(c + 1, &format!("f{c}.c"), &[&format!("sym_{c}")])]);
        }
        let snap = a.snapshot();
        let long_query = "a".repeat(50_000);

        let cancelled = AtomicBool::new(true);
        let t0 = Instant::now();
        assert!(fuzzy_symbols(&snap, &long_query, 50, &cancelled).is_none());
        assert!(
            t0.elapsed() < bound,
            "pre-cancelled fuzzy_symbols still constructed Matchers and took {:?}",
            t0.elapsed()
        );

        let active = AtomicBool::new(false);
        let t1 = Instant::now();
        let hits = fuzzy_symbols(&snap, &long_query, 50, &active).unwrap();
        assert!(hits.is_empty());
        assert!(t1.elapsed() < bound, "long-query fuzzy_symbols allocated huge matrices and took {:?}", t1.elapsed());

        let items: Vec<String> = (0..500).map(|i| format!("fn sym_{i}")).collect();
        let t2 = Instant::now();
        let sh = fuzzy_strings(&items, &long_query, 50, &active).unwrap();
        assert!(sh.is_empty());
        assert!(t2.elapsed() < bound, "long-query fuzzy_strings allocated huge matrix and took {:?}", t2.elapsed());
    }
}

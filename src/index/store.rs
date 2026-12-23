//! Persistent symbol index (SQLite, WAL mode).
//!
//! One `srcscope` process per workspace holds `index.lock` and is the only writer; other
//! processes open the database read-only. Schema or extractor changes produce a new
//! versioned file name instead of rewriting a database another process may have open.

use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::config::cache_dir;
use crate::model::{EdgeKind, ExtractedImport, FileExtract, LanguageId, RelationKind, SymbolKind, Visibility};
use crate::nav::buffer::DiskStamp;
use crate::util::{create_private_dir, fnv1a64_hex};

pub const SCHEMA_VERSION: u32 = 2;
/// Bump whenever extractor or assembly-scanner output changes, forcing a re-index.
pub const EXTRACTOR_VERSION: u32 = 2;

const TABLES: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY,
    rel_path TEXT NOT NULL UNIQUE,
    lang INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    size INTEGER NOT NULL,
    line_count INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS symbols (
    id INTEGER PRIMARY KEY,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    owner_type TEXT,
    kind INTEGER NOT NULL,
    visibility INTEGER NOT NULL DEFAULT 0,
    is_declaration INTEGER NOT NULL DEFAULT 0,
    line INTEGER NOT NULL,
    col INTEGER NOT NULL,
    start_line INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    signature TEXT NOT NULL,
    parent_symbol_id INTEGER REFERENCES symbols(id) ON DELETE SET NULL
);
CREATE TABLE IF NOT EXISTS call_edges (
    id INTEGER PRIMARY KEY,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    callee_name TEXT NOT NULL,
    qualifier TEXT,
    enclosing_symbol_id INTEGER REFERENCES symbols(id) ON DELETE SET NULL,
    line INTEGER NOT NULL,
    col INTEGER NOT NULL,
    edge_kind INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS file_imports (
    id INTEGER PRIMARY KEY,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    raw_path TEXT NOT NULL,
    imported_name TEXT,
    line INTEGER NOT NULL,
    system INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS type_relations (
    id INTEGER PRIMARY KEY,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    lang INTEGER NOT NULL,
    source_type TEXT NOT NULL,
    source_qualifier TEXT,
    target_type TEXT NOT NULL,
    target_qualifier TEXT,
    field_name TEXT,
    relation_kind INTEGER NOT NULL,
    source_sym_id INTEGER REFERENCES symbols(id) ON DELETE SET NULL,
    line INTEGER NOT NULL
);
";

/// Indexes required for foreign-key maintenance; cheap to keep during bulk loads
/// because their keys arrive in increasing order.
const FK_INDEXES: &str = "
CREATE INDEX IF NOT EXISTS idx_symbols_file ON symbols(file_id);
CREATE INDEX IF NOT EXISTS idx_symbols_parent ON symbols(parent_symbol_id);
CREATE INDEX IF NOT EXISTS idx_edges_file ON call_edges(file_id);
CREATE INDEX IF NOT EXISTS idx_edges_enclosing ON call_edges(enclosing_symbol_id, edge_kind);
CREATE INDEX IF NOT EXISTS idx_imports_file ON file_imports(file_id);
CREATE INDEX IF NOT EXISTS idx_typerel_file ON type_relations(file_id);
CREATE INDEX IF NOT EXISTS idx_typerel_source_sym ON type_relations(source_sym_id);
";

/// Lookup indexes with random keys; built once after a cold bulk load.
const LOOKUP_INDEX_STMTS: [&str; 5] = [
    "CREATE INDEX IF NOT EXISTS idx_symbols_name ON symbols(name)",
    "CREATE INDEX IF NOT EXISTS idx_symbols_owner ON symbols(owner_type)",
    "CREATE INDEX IF NOT EXISTS idx_edges_callee ON call_edges(callee_name, edge_kind)",
    "CREATE INDEX IF NOT EXISTS idx_typerel_source ON type_relations(lang, source_type, relation_kind)",
    "CREATE INDEX IF NOT EXISTS idx_typerel_target ON type_relations(lang, target_type, relation_kind)",
];

/// A file row as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRow {
    pub id: i64,
    pub rel_path: String,
    pub lang: LanguageId,
    pub stamp: DiskStamp,
}

/// A symbol row as needed by the in-memory arena.
#[derive(Clone, Debug)]
pub struct SymbolRow {
    pub file_id: i64,
    pub name: String,
    pub owner_type: Option<String>,
    pub kind: u8,
    pub visibility: u8,
    pub is_declaration: bool,
    pub line: u32,
    pub col: u32,
}

/// One extracted file ready to be written.
#[derive(Clone, Debug)]
pub struct IndexedFile {
    pub rel_path: String,
    pub lang: LanguageId,
    pub stamp: DiskStamp,
    pub line_count: u32,
    pub extract: FileExtract,
}

pub struct Store {
    pub dir: PathBuf,
    pub db_path: PathBuf,
    pub read_only: bool,
    /// True when the cache directory was unusable and the index lives in a private
    /// temporary directory for this run only.
    pub ephemeral: bool,
    /// Held for the life of the process when we are the writer. Never deleted on exit:
    /// unlinking a lock file lets a second process lock a new inode.
    _lock: File,
    readers: Arc<ReaderPool>,
    /// Owns (and on drop removes) the temporary directory of an ephemeral index.
    _temp: Option<tempfile::TempDir>,
}

impl Store {
    /// Opens the index for `root` under the cache directory. When that is unavailable
    /// (no `$HOME`, an unwritable or lock-less file system), the index is built in a
    /// fresh private temporary directory with an unpredictable name and discarded on
    /// exit. A predictable shared path is never used: another local user could plant
    /// files or symlinks there.
    pub fn open(root: &Path, reader_conns: usize) -> Result<Store> {
        Self::open_or_wipe(root, reader_conns, false)
    }

    /// Like [`Store::open`], optionally wiping the primary database (while holding
    /// `index.lock`) before schema initialization.
    pub fn open_or_wipe(root: &Path, reader_conns: usize, wipe: bool) -> Result<Store> {
        Self::open_with(cache_dir().as_deref(), root, reader_conns, wipe)
    }

    fn open_with(cache: Option<&Path>, root: &Path, reader_conns: usize, wipe: bool) -> Result<Store> {
        let hash = fnv1a64_hex(root.as_os_str().as_encoded_bytes());
        let primary = match cache {
            Some(dir) => Self::open_in_or_wipe(&dir.join(&hash), reader_conns, wipe),
            None => Err(anyhow::anyhow!("no cache directory ($HOME is not set)")),
        };
        match primary {
            Ok(s) => Ok(s),
            Err(primary) => {
                log::warn!("index cache unavailable ({primary:#}); using a temporary index for this run");
                let mut builder = tempfile::Builder::new();
                builder.prefix("srcscope-index-");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    builder.permissions(std::fs::Permissions::from_mode(0o700));
                }
                let temp = builder.tempdir().with_context(|| format!("index unavailable ({primary:#})"))?;
                let mut store = Self::open_in_or_wipe(temp.path(), reader_conns, false)
                    .with_context(|| format!("index unavailable ({primary:#})"))?;
                store.ephemeral = true;
                store._temp = Some(temp);
                Ok(store)
            }
        }
    }

    pub fn open_in(dir: &Path, reader_conns: usize) -> Result<Store> {
        Self::open_in_or_wipe(dir, reader_conns, false)
    }

    /// Like [`Store::open_in`], optionally wiping the database while holding `index.lock`
    /// before initializing the schema. Also self-heals a corrupted database file.
    pub fn open_in_or_wipe(dir: &Path, reader_conns: usize, wipe: bool) -> Result<Store> {
        create_private_dir(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let lock =
            OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join("index.lock"))?;
        let read_only = match lock.try_lock() {
            Ok(()) => false,
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Error(e)) => return Err(e).context("cannot lock index"),
        };
        let db_path = dir.join(format!("index-v{SCHEMA_VERSION}-{EXTRACTOR_VERSION}.db"));
        if !read_only {
            remove_stale_versions(dir, &db_path);
            if wipe {
                remove_db_files(&db_path);
            }
            // Runs on the UI thread: only cheap schema work here. Lookup indexes missing
            // after an interrupted first index are built later by the index thread.
            if let Err(e) = init_schema(&db_path) {
                if is_corrupt_sqlite_error(&e) {
                    log::warn!("index database {} is corrupt; rebuilding it: {e:#}", db_path.display());
                    remove_db_files(&db_path);
                    init_schema(&db_path)?;
                } else {
                    return Err(e);
                }
            }
        } else {
            log::info!("index in {} is owned by another srcscope process; opening it read-only", dir.display());
        }
        let readers = Arc::new(ReaderPool::new(db_path.clone(), reader_conns.max(1)));
        Ok(Store { dir: dir.to_path_buf(), db_path, read_only, ephemeral: false, _lock: lock, readers, _temp: None })
    }

    pub fn writer(&self) -> Result<Writer> {
        anyhow::ensure!(!self.read_only, "index is owned by another srcscope process");
        Writer::open(&self.db_path, None)
    }

    pub fn writer_cancellable(&self, cancel: Arc<AtomicBool>) -> Result<Writer> {
        anyhow::ensure!(!self.read_only, "index is owned by another srcscope process");
        Writer::open(&self.db_path, Some(cancel))
    }

    /// Closes cached readers, removes a corrupted database (while still holding
    /// `index.lock`), and initializes a fresh empty schema.
    pub fn reset_corrupt(&self) -> Result<()> {
        anyhow::ensure!(!self.read_only, "cannot reset a read-only index");
        self.readers.clear();
        remove_db_files(&self.db_path);
        init_schema(&self.db_path)
    }

    pub fn readers(&self) -> Arc<ReaderPool> {
        self.readers.clone()
    }

    /// A handle for read-only queries from any thread.
    pub fn reader(&self) -> IndexReader {
        IndexReader { pool: self.readers.clone() }
    }

    /// All file rows (empty when the database does not exist yet).
    pub fn load_files(&self) -> Result<Vec<FileRow>> {
        let Some(conn) = self.readers.get()? else { return Ok(Vec::new()) };
        let mut stmt = conn.prepare("SELECT id, rel_path, lang, mtime_ns, size FROM files")?;
        let rows = stmt.query_map([], |r| {
            Ok(FileRow {
                id: r.get(0)?,
                rel_path: r.get(1)?,
                lang: LanguageId::from_u8(r.get::<_, i64>(2)? as u8),
                stamp: DiskStamp { mtime_ns: r.get(3)?, size: r.get::<_, i64>(4)? as u64 },
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Streams symbol rows ordered by file to `f`.
    pub fn for_each_symbol(&self, mut f: impl FnMut(SymbolRow)) -> Result<()> {
        let Some(conn) = self.readers.get()? else { return Ok(()) };
        let mut stmt = conn.prepare(
            "SELECT file_id, name, owner_type, kind, visibility, is_declaration, line, col FROM symbols ORDER BY file_id",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            f(SymbolRow {
                file_id: r.get(0)?,
                name: r.get(1)?,
                owner_type: r.get(2)?,
                kind: r.get::<_, i64>(3)? as u8,
                visibility: r.get::<_, i64>(4)? as u8,
                is_declaration: r.get::<_, i64>(5)? != 0,
                line: r.get::<_, i64>(6)? as u32,
                col: r.get::<_, i64>(7)? as u32,
            });
        }
        Ok(())
    }

    /// Reads all file rows and streams all symbol rows in one consistent read transaction,
    /// registering the connection's SQLite interrupt handle and progress handler for sticky
    /// cancellation. Returns `Ok(None)` when cancelled.
    pub fn read_all_cancellable(
        &self,
        cancel: &Arc<AtomicBool>,
        interrupts: &Mutex<Vec<rusqlite::InterruptHandle>>,
        mut on_symbol: impl FnMut(&HashMap<i64, FileRow>, SymbolRow),
    ) -> Result<Option<HashMap<i64, FileRow>>> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let Some(mut conn) = self.readers.get()? else {
            return Ok(Some(HashMap::new()));
        };
        // Its interrupt handle stays registered with the index service (which interrupts on
        // shutdown), so this connection must not serve other queries afterwards.
        conn.retire = true;
        {
            let mut slot = interrupts.lock().unwrap_or_else(|e| e.into_inner());
            slot.push(conn.get_interrupt_handle());
            if cancel.load(Ordering::Relaxed) {
                for h in slot.iter() {
                    h.interrupt();
                }
                return Ok(None);
            }
        }
        let c = cancel.clone();
        conn.progress_handler(1024, Some(move || c.load(Ordering::Relaxed)))?;
        install_cancellable_busy_handler(&mut conn, cancel.clone())?;
        struct ReaderGuard<'a, 'b> {
            conn: PooledConn<'a>,
            in_tx: bool,
            _phantom: std::marker::PhantomData<&'b ()>,
        }
        impl Drop for ReaderGuard<'_, '_> {
            fn drop(&mut self) {
                // Clear progress_handler and cancellable busy_handler before ROLLBACK so
                // rollback is never interrupted and the pooled connection retains no stale closure.
                let _ = self.conn.progress_handler(0, None::<fn() -> bool>);
                let _ = self.conn.busy_timeout(Duration::from_secs(5));
                if self.in_tx {
                    let _ = self.conn.execute_batch("ROLLBACK;");
                }
            }
        }
        let mut guard = ReaderGuard { conn, in_tx: false, _phantom: std::marker::PhantomData };
        let run = (|| -> Result<Option<HashMap<i64, FileRow>>> {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            guard.conn.execute_batch("BEGIN DEFERRED;")?;
            guard.in_tx = true;
            let files: HashMap<i64, FileRow> = {
                let mut stmt = guard.conn.prepare("SELECT id, rel_path, lang, mtime_ns, size FROM files")?;
                let rows = stmt.query_map([], |r| {
                    Ok(FileRow {
                        id: r.get(0)?,
                        rel_path: r.get(1)?,
                        lang: LanguageId::from_u8(r.get::<_, i64>(2)? as u8),
                        stamp: DiskStamp { mtime_ns: r.get(3)?, size: r.get::<_, i64>(4)? as u64 },
                    })
                })?;
                let mut map = HashMap::new();
                for (n, row) in rows.enumerate() {
                    if n.is_multiple_of(256) && cancel.load(Ordering::Relaxed) {
                        return Ok(None);
                    }
                    let row = row?;
                    map.insert(row.id, row);
                }
                map
            };
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let mut stmt = guard.conn.prepare(
                "SELECT file_id, name, owner_type, kind, visibility, is_declaration, line, col FROM symbols ORDER BY file_id",
            )?;
            let mut rows = stmt.query([])?;
            let mut n = 0u32;
            while let Some(r) = rows.next()? {
                n = n.wrapping_add(1);
                if n.is_multiple_of(256) && cancel.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                on_symbol(
                    &files,
                    SymbolRow {
                        file_id: r.get(0)?,
                        name: r.get(1)?,
                        owner_type: r.get(2)?,
                        kind: r.get::<_, i64>(3)? as u8,
                        visibility: r.get::<_, i64>(4)? as u8,
                        is_declaration: r.get::<_, i64>(5)? != 0,
                        line: r.get::<_, i64>(6)? as u32,
                        col: r.get::<_, i64>(7)? as u32,
                    },
                );
            }
            Ok((!cancel.load(Ordering::Relaxed)).then_some(files))
        })();
        match run {
            Ok(files) => Ok(files),
            Err(e) if cancel.load(Ordering::Relaxed) || is_interrupted_sqlite_error(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

fn remove_db_files(db_path: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut os = db_path.as_os_str().to_os_string();
        os.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(os));
    }
}

pub fn is_corrupt_sqlite_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<rusqlite::Error>().is_some_and(|e| {
            matches!(
                e.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
            )
        })
    })
}

pub fn is_interrupted_sqlite_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(|e| e.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted))
    })
}

fn interrupted_err() -> anyhow::Error {
    rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT), None).into()
}

fn remove_stale_versions(dir: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let keep_name = keep.file_name().and_then(|n| n.to_str()).unwrap_or("");
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let base = name.trim_end_matches("-wal").trim_end_matches("-shm").trim_end_matches("-journal");
        if base.starts_with("index-v") && base.ends_with(".db") && base != keep_name {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Small blocking pool of read connections. Connections are opened read-write with
/// `query_only` so WAL shared-memory files can be created, while writes stay impossible.
pub struct ReaderPool {
    path: PathBuf,
    max: usize,
    /// Idle connections, number of open connections (idle and borrowed), and the
    /// generation: [`ReaderPool::clear`] starts a new one so connections borrowed before a
    /// database reset are closed on return instead of reused.
    state: Mutex<(Vec<Connection>, usize, u64)>,
    available: Condvar,
}

pub struct PooledConn<'a> {
    pool: &'a ReaderPool,
    conn: Option<Connection>,
    generation: u64,
    /// Close instead of returning to the pool (its interrupt handle was handed out).
    retire: bool,
}

impl std::ops::Deref for PooledConn<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("connection present until drop")
    }
}

impl std::ops::DerefMut for PooledConn<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        self.conn.as_mut().expect("connection present until drop")
    }
}

impl Drop for PooledConn<'_> {
    fn drop(&mut self) {
        if let Some(c) = self.conn.take() {
            let mut st = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.2 == self.generation && !self.retire {
                st.0.push(c);
            } else {
                // Opened before a reset (it may still see the deleted database file), or
                // retired: close it.
                st.1 = st.1.saturating_sub(1);
            }
            self.pool.available.notify_one();
        }
    }
}

impl ReaderPool {
    fn new(path: PathBuf, max: usize) -> ReaderPool {
        ReaderPool { path, max, state: Mutex::new((Vec::new(), 0, 0)), available: Condvar::new() }
    }

    /// Closes all idle pooled connections and retires borrowed ones (used before
    /// deleting/recreating a corrupt DB).
    pub fn clear(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let closed = st.0.len();
        st.0.clear();
        st.1 = st.1.saturating_sub(closed);
        st.2 = st.2.wrapping_add(1);
        self.available.notify_all();
    }

    /// Borrows a connection; `None` when the database file does not exist yet.
    pub fn get(&self) -> Result<Option<PooledConn<'_>>> {
        if !self.path.exists() {
            return Ok(None);
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let generation = st.2;
            if let Some(conn) = st.0.pop() {
                return Ok(Some(PooledConn { pool: self, conn: Some(conn), generation, retire: false }));
            }
            if st.1 < self.max {
                st.1 += 1;
                drop(st);
                return match open_reader(&self.path) {
                    Ok(conn) => Ok(Some(PooledConn { pool: self, conn: Some(conn), generation, retire: false })),
                    Err(e) => {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.1 -= 1;
                        self.available.notify_one();
                        Err(e)
                    }
                };
            }
            st = self.available.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

fn open_reader(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA foreign_keys = ON; PRAGMA mmap_size = 268435456;")?;
    Ok(conn)
}

/// A call, branch, or type reference recorded in the index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallSite {
    pub rel_path: String,
    /// 0-based line and byte column of the callee name.
    pub line: u32,
    pub col: u32,
    /// Receiver or path in front of the callee (`obj` in `obj.f()`).
    pub qualifier: Option<String>,
    pub kind: EdgeKind,
    /// The function or method containing the call, when known.
    pub caller: Option<String>,
}

/// Full metadata of a symbol stored in SQLite (used by call graphs and UML diagrams).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredSymbol {
    pub id: i64,
    pub file_id: i64,
    pub rel_path: String,
    pub lang: LanguageId,
    pub name: String,
    pub qualified_name: String,
    pub owner_type: Option<String>,
    pub kind: SymbolKind,
    pub visibility: Visibility,
    pub is_declaration: bool,
    pub line: u32,
    pub col: u32,
    pub start_line: u32,
    pub end_line: u32,
    pub signature: String,
    pub parent_symbol_id: Option<i64>,
}

/// An outgoing call or branch recorded inside a specific symbol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutgoingCall {
    pub callee: String,
    pub qualifier: Option<String>,
    pub line: u32,
    pub col: u32,
    pub kind: EdgeKind,
    pub rel_path: String,
}

/// An incoming call site along with the enclosing caller symbol when known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncomingCall {
    pub rel_path: String,
    pub lang: LanguageId,
    pub line: u32,
    pub col: u32,
    pub qualifier: Option<String>,
    pub kind: EdgeKind,
    pub caller: Option<StoredSymbol>,
}

/// A structural type relationship stored in the index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredTypeRelation {
    pub rel_path: String,
    pub lang: LanguageId,
    pub source_type: String,
    pub source_qualifier: Option<String>,
    pub target_type: String,
    pub target_qualifier: Option<String>,
    pub field_name: Option<String>,
    pub kind: RelationKind,
    pub source_sym_id: Option<i64>,
    pub line: u32,
}

const SYMBOL_COLS: &str = "s.id, s.file_id, f.rel_path, f.lang, s.name, s.qualified_name, s.owner_type,
    s.kind, s.visibility, s.is_declaration, s.line, s.col, s.start_line, s.end_line,
    s.signature, s.parent_symbol_id";

fn row_to_symbol(r: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<Option<StoredSymbol>> {
    let kind_raw: i64 = r.get(offset + 7)?;
    let Some(kind) = u8::try_from(kind_raw).ok().and_then(SymbolKind::from_u8) else {
        return Ok(None);
    };
    Ok(Some(StoredSymbol {
        id: r.get(offset)?,
        file_id: r.get(offset + 1)?,
        rel_path: r.get(offset + 2)?,
        lang: LanguageId::from_u8(r.get::<_, i64>(offset + 3)? as u8),
        name: r.get(offset + 4)?,
        qualified_name: r.get(offset + 5)?,
        owner_type: r.get(offset + 6)?,
        kind,
        visibility: Visibility::from_u8(r.get::<_, i64>(offset + 8)? as u8),
        is_declaration: r.get::<_, i64>(offset + 9)? != 0,
        line: u32::try_from(r.get::<_, i64>(offset + 10)?).unwrap_or(0),
        col: u32::try_from(r.get::<_, i64>(offset + 11)?).unwrap_or(0),
        start_line: u32::try_from(r.get::<_, i64>(offset + 12)?).unwrap_or(0),
        end_line: u32::try_from(r.get::<_, i64>(offset + 13)?).unwrap_or(0),
        signature: r.get(offset + 14)?,
        parent_symbol_id: r.get(offset + 15)?,
    }))
}

fn lang_in_clause(lang: LanguageId) -> String {
    lang.compatible_family().iter().map(|l| (*l as u8).to_string()).collect::<Vec<_>>().join(", ")
}

fn known_relation_kinds() -> String {
    RelationKind::ALL.iter().map(|k| (*k as u8).to_string()).collect::<Vec<_>>().join(", ")
}

/// Read-only queries against the persistent index. Cheap to clone and usable from any
/// thread while the index service writes: each query runs on a pooled WAL reader and sees
/// one consistent snapshot. Queries before the first index pass return nothing.
///
/// A reader belongs to the store it came from; after `:reindex` opens a new store, get a
/// new reader from the new `IndexService`. Queries wait for a free pooled connection
/// without a timeout, so run them on a worker thread, not the UI thread.
///
/// A query can fail while the index service rebuilds a corrupt database: the new file
/// exists briefly before its tables do, so a concurrent query may report "no such
/// table". Callers should treat an error as no results.
#[derive(Clone)]
pub struct IndexReader {
    pool: Arc<ReaderPool>,
}

impl IndexReader {
    /// Recorded call sites of `callee` (matched by name), ordered by file and position.
    pub fn call_sites(&self, callee: &str, limit: usize) -> Result<Vec<CallSite>> {
        let Some(conn) = self.pool.get()? else { return Ok(Vec::new()) };
        // Only kinds this build understands, so rows written by a newer version neither
        // come back nor use up the limit.
        let known: Vec<String> = EdgeKind::ALL.iter().map(|k| (*k as u8).to_string()).collect();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT f.rel_path, e.line, e.col, e.qualifier, e.edge_kind, s.name
             FROM call_edges e
             JOIN files f ON f.id = e.file_id
             LEFT JOIN symbols s ON s.id = e.enclosing_symbol_id
             WHERE e.callee_name = ?1 AND e.edge_kind IN ({})
             ORDER BY f.rel_path, e.line, e.col
             LIMIT ?2",
            known.join(", ")
        ))?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt.query_map(params![callee, limit], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (rel_path, line, col, qualifier, kind, caller) = row?;
            let Some(kind) = u8::try_from(kind).ok().and_then(EdgeKind::from_u8) else { continue };
            out.push(CallSite {
                rel_path,
                line: u32::try_from(line).unwrap_or(0),
                col: u32::try_from(col).unwrap_or(0),
                qualifier,
                kind,
                caller,
            });
        }
        Ok(out)
    }

    /// Includes and imports recorded for `rel_path`, in source order.
    pub fn imports(&self, rel_path: &str) -> Result<Vec<ExtractedImport>> {
        let Some(conn) = self.pool.get()? else { return Ok(Vec::new()) };
        let mut stmt = conn.prepare_cached(
            "SELECT i.raw_path, i.imported_name, i.line, i.system
             FROM file_imports i JOIN files f ON f.id = i.file_id
             WHERE f.rel_path = ?1
             ORDER BY i.line, i.id",
        )?;
        let rows = stmt.query_map(params![rel_path], |r| {
            Ok(ExtractedImport {
                raw_path: r.get(0)?,
                imported_name: r.get(1)?,
                line: u32::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                system: r.get::<_, i64>(3)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Loads one symbol by its primary key.
    pub fn symbol_by_id(&self, id: i64) -> Result<Option<StoredSymbol>> {
        let Some(conn) = self.pool.get()? else { return Ok(None) };
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {SYMBOL_COLS} FROM symbols s JOIN files f ON f.id = s.file_id WHERE s.id = ?1"
        ))?;
        Ok(stmt.query_row(params![id], |r| row_to_symbol(r, 0)).optional()?.flatten())
    }

    /// All symbols matching `name` (optionally restricted to languages compatible with `lang`).
    pub fn symbols_by_name(&self, name: &str, lang: Option<LanguageId>, limit: usize) -> Result<Vec<StoredSymbol>> {
        let Some(conn) = self.pool.get()? else { return Ok(Vec::new()) };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let sql = match lang {
            Some(l) => format!(
                "SELECT {SYMBOL_COLS} FROM symbols s JOIN files f ON f.id = s.file_id
                 WHERE s.name = ?1 AND f.lang IN ({})
                 ORDER BY s.is_declaration ASC, f.rel_path, s.line, s.col
                 LIMIT ?2",
                lang_in_clause(l)
            ),
            None => format!(
                "SELECT {SYMBOL_COLS} FROM symbols s JOIN files f ON f.id = s.file_id
                 WHERE s.name = ?1
                 ORDER BY s.is_declaration ASC, f.rel_path, s.line, s.col
                 LIMIT ?2"
            ),
        };
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![name, limit], |r| row_to_symbol(r, 0))?;
        let mut out = Vec::new();
        for row in rows {
            if let Some(sym) = row? {
                out.push(sym);
            }
        }
        Ok(out)
    }

    /// All symbols matching `name` in `rel_path` without a global name limit.
    pub fn symbols_by_name_in_file(&self, rel_path: &str, name: &str) -> Result<Vec<StoredSymbol>> {
        let Some(conn) = self.pool.get()? else { return Ok(Vec::new()) };
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {SYMBOL_COLS} FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE f.rel_path = ?1 AND s.name = ?2
             ORDER BY s.is_declaration ASC, s.line, s.col"
        ))?;
        let rows = stmt.query_map(params![rel_path, name], |r| row_to_symbol(r, 0))?;
        let mut out = Vec::new();
        for row in rows {
            if let Some(sym) = row? {
                out.push(sym);
            }
        }
        Ok(out)
    }

    /// Entry-eligible definitions (`!is_declaration`, kind Function/Method/Label) matching
    /// `name`, applying filters in SQL before the limit. When `langs` is `Some`, restricts
    /// strictly to those exact languages (no `compatible_family()` expansion). Returns
    /// `(rows, truncated)`.
    pub fn entry_symbols_by_name(
        &self,
        name: &str,
        langs: Option<&[LanguageId]>,
        limit: usize,
    ) -> Result<(Vec<StoredSymbol>, bool)> {
        let Some(conn) = self.pool.get()? else { return Ok((Vec::new(), false)) };
        let fetch = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let sql = match langs {
            Some([]) => return Ok((Vec::new(), false)),
            Some(ls) => {
                let clause = ls.iter().map(|l| (*l as u8).to_string()).collect::<Vec<_>>().join(", ");
                format!(
                    "SELECT {SYMBOL_COLS} FROM symbols s JOIN files f ON f.id = s.file_id
                     WHERE s.name = ?1 AND s.is_declaration = 0 AND s.kind IN (1, 2, 8) AND f.lang IN ({clause})
                     ORDER BY f.rel_path, s.line, s.col, s.id
                     LIMIT ?2"
                )
            }
            None => format!(
                "SELECT {SYMBOL_COLS} FROM symbols s JOIN files f ON f.id = s.file_id
                 WHERE s.name = ?1 AND s.is_declaration = 0 AND s.kind IN (1, 2, 8)
                 ORDER BY f.rel_path, s.line, s.col, s.id
                 LIMIT ?2"
            ),
        };
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![name, fetch], |r| row_to_symbol(r, 0))?;
        let mut out = Vec::new();
        let mut truncated = false;
        for row in rows {
            if let Some(sym) = row? {
                if out.len() >= limit {
                    truncated = true;
                    break;
                }
                out.push(sym);
            }
        }
        Ok((out, truncated))
    }

    /// Count of outgoing call and branch sites recorded inside `symbol_id`.
    pub fn outgoing_call_count(&self, symbol_id: i64) -> Result<usize> {
        let Some(conn) = self.pool.get()? else { return Ok(0) };
        let mut stmt = conn.prepare_cached(
            "SELECT COUNT(*) FROM call_edges
             WHERE enclosing_symbol_id = ?1 AND edge_kind IN (1, 2)",
        )?;
        let n: i64 = stmt.query_row(params![symbol_id], |r| r.get(0))?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// Heuristic call-root candidates: non-declaration Functions, Methods, or Labels with at
    /// least `min_call_sites` outgoing call/branch sites and no incoming call/branch from a
    /// compatible language family. Runs with SQLite progress-handler cancellation and returns
    /// `(candidates, truncated)`.
    pub fn call_root_candidates(
        &self,
        min_call_sites: usize,
        candidate_pool: usize,
        limit: usize,
        cancel: &Arc<AtomicBool>,
    ) -> Result<(Vec<(StoredSymbol, usize)>, bool)> {
        if cancel.load(Ordering::Relaxed) {
            return Err(interrupted_err());
        }
        let Some(mut conn) = self.pool.get()? else { return Ok((Vec::new(), false)) };
        struct ProgressGuard<'a> {
            conn: PooledConn<'a>,
        }
        impl Drop for ProgressGuard<'_> {
            fn drop(&mut self) {
                let _ = self.conn.progress_handler(0, None::<fn() -> bool>);
            }
        }
        let c = cancel.clone();
        conn.progress_handler(1024, Some(move || c.load(Ordering::Relaxed)))?;
        let guard = ProgressGuard { conn };

        let min_n = i64::try_from(min_call_sites).unwrap_or(i64::MAX);
        let pool_fetch = i64::try_from(candidate_pool.saturating_add(1)).unwrap_or(i64::MAX);
        let out_fetch = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        // Check whether the top-N pool itself hit its bound even when every pooled caller is
        // filtered out (returning a single sentinel row with NULL symbol columns in that case).
        let pool_sql = format!(
            "WITH pool_raw AS MATERIALIZED (
                 SELECT enclosing_symbol_id AS sid, COUNT(*) AS n
                 FROM call_edges
                 WHERE enclosing_symbol_id IS NOT NULL AND edge_kind IN (1, 2)
                 GROUP BY enclosing_symbol_id
                 HAVING n >= ?1
                 ORDER BY n DESC, sid ASC
                 LIMIT ?3
             ),
             pool AS (
                 SELECT sid, n
                 FROM pool_raw
                 ORDER BY n DESC, sid ASC
                 LIMIT ?2
             ),
             filtered AS (
                 SELECT {SYMBOL_COLS}, p.n AS n
                 FROM pool p
                 JOIN symbols s ON s.id = p.sid
                 JOIN files f ON f.id = s.file_id
                 WHERE s.is_declaration = 0 AND s.kind IN (1, 2, 8)
                   AND NOT EXISTS (
                       SELECT 1 FROM call_edges c
                       JOIN files ef ON ef.id = c.file_id
                       WHERE c.callee_name = s.name
                         AND c.edge_kind IN (1, 2)
                         AND (
                             ef.lang = f.lang
                             OR (f.lang IN (2, 3, 4) AND ef.lang IN (2, 3, 4))
                             OR (f.lang IN (8, 9, 10) AND ef.lang IN (8, 9, 10))
                         )
                   )
                 ORDER BY p.n DESC, f.rel_path ASC, s.line ASC, s.col ASC, s.id ASC
                 LIMIT ?4
             )
             SELECT fl.*, meta.pool_hit
             FROM (SELECT (CASE WHEN (SELECT COUNT(*) FROM pool_raw) > ?2 THEN 1 ELSE 0 END) AS pool_hit) meta
             LEFT JOIN filtered fl ON 1 = 1
             ORDER BY fl.n DESC, fl.rel_path ASC, fl.line ASC, fl.col ASC, fl.id ASC"
        );
        let pool_cap = i64::try_from(candidate_pool).unwrap_or(i64::MAX);
        let mut stmt = guard.conn.prepare_cached(&pool_sql)?;
        let rows = stmt.query_map(params![min_n, pool_cap, pool_fetch, out_fetch], |r| {
            let pool_hit = r.get::<_, i64>(17)? != 0;
            if r.get::<_, Option<i64>>(0)?.is_none() {
                return Ok((None, 0usize, pool_hit));
            }
            let sym = row_to_symbol(r, 0)?;
            let count = usize::try_from(r.get::<_, i64>(16)?).unwrap_or(0);
            Ok((sym, count, pool_hit))
        })?;
        let mut out = Vec::new();
        let mut truncated = false;
        for row in rows {
            if cancel.load(Ordering::Relaxed) {
                return Err(interrupted_err());
            }
            let (sym, count, pool_hit) = row?;
            if pool_hit {
                truncated = true;
            }
            if let Some(sym) = sym {
                if out.len() >= limit {
                    truncated = true;
                    break;
                }
                out.push((sym, count));
            }
        }
        Ok((out, truncated))
    }

    /// All symbols recorded for `rel_path`, in source order.
    pub fn symbols_in_file(&self, rel_path: &str) -> Result<Vec<StoredSymbol>> {
        let Some(conn) = self.pool.get()? else { return Ok(Vec::new()) };
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {SYMBOL_COLS} FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE f.rel_path = ?1
             ORDER BY s.start_line, s.line, s.col"
        ))?;
        let rows = stmt.query_map(params![rel_path], |r| row_to_symbol(r, 0))?;
        let mut out = Vec::new();
        for row in rows {
            if let Some(sym) = row? {
                out.push(sym);
            }
        }
        Ok(out)
    }

    /// Innermost symbol enclosing `line` (0-based) in `rel_path`.
    pub fn enclosing_symbol(&self, rel_path: &str, line: u32) -> Result<Option<StoredSymbol>> {
        let Some(conn) = self.pool.get()? else { return Ok(None) };
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {SYMBOL_COLS} FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE f.rel_path = ?1 AND s.start_line <= ?2 AND s.end_line >= ?2
             ORDER BY (s.end_line - s.start_line) ASC, s.id DESC
             LIMIT 1"
        ))?;
        Ok(stmt.query_row(params![rel_path, line], |r| row_to_symbol(r, 0)).optional()?.flatten())
    }

    /// Outgoing call and branch edges recorded inside `symbol_id`.
    pub fn outgoing_calls(&self, symbol_id: i64, limit: usize) -> Result<Vec<OutgoingCall>> {
        let Some(conn) = self.pool.get()? else { return Ok(Vec::new()) };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = conn.prepare_cached(
            "SELECT e.callee_name, e.qualifier, e.line, e.col, e.edge_kind, f.rel_path
             FROM call_edges e JOIN files f ON f.id = e.file_id
             WHERE e.enclosing_symbol_id = ?1 AND e.edge_kind IN (1, 2)
             ORDER BY e.line, e.col
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![symbol_id, limit], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (callee, qualifier, line, col, kind, rel_path) = row?;
            let Some(kind) = u8::try_from(kind).ok().and_then(EdgeKind::from_u8) else { continue };
            out.push(OutgoingCall {
                callee,
                qualifier,
                line: u32::try_from(line).unwrap_or(0),
                col: u32::try_from(col).unwrap_or(0),
                kind,
                rel_path,
            });
        }
        Ok(out)
    }

    /// Incoming call and branch edges to `callee` across languages compatible with `lang`,
    /// together with the enclosing caller symbol when known.
    pub fn incoming_calls(&self, callee: &str, lang: LanguageId, limit: usize) -> Result<Vec<IncomingCall>> {
        let Some(conn) = self.pool.get()? else { return Ok(Vec::new()) };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let sql = format!(
            "SELECT ef.rel_path, ef.lang, e.line, e.col, e.qualifier, e.edge_kind,
                    s.id, s.file_id, f.rel_path, f.lang, s.name, s.qualified_name, s.owner_type,
                    s.kind, s.visibility, s.is_declaration, s.line, s.col, s.start_line, s.end_line,
                    s.signature, s.parent_symbol_id
             FROM call_edges e
             JOIN files ef ON ef.id = e.file_id
             LEFT JOIN symbols s ON s.id = e.enclosing_symbol_id
             LEFT JOIN files f ON f.id = s.file_id
             WHERE e.callee_name = ?1 AND e.edge_kind IN (1, 2) AND ef.lang IN ({})
             ORDER BY ef.rel_path, e.line, e.col
             LIMIT ?2",
            lang_in_clause(lang)
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![callee, limit], |r| {
            let rel_path: String = r.get(0)?;
            let call_lang = LanguageId::from_u8(r.get::<_, i64>(1)? as u8);
            let line = u32::try_from(r.get::<_, i64>(2)?).unwrap_or(0);
            let col = u32::try_from(r.get::<_, i64>(3)?).unwrap_or(0);
            let qualifier: Option<String> = r.get(4)?;
            let kind_raw: i64 = r.get(5)?;
            let caller = if r.get::<_, Option<i64>>(6)?.is_some() { row_to_symbol(r, 6)? } else { None };
            Ok((rel_path, call_lang, line, col, qualifier, kind_raw, caller))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (rel_path, call_lang, line, col, qualifier, kind_raw, caller) = row?;
            let Some(kind) = u8::try_from(kind_raw).ok().and_then(EdgeKind::from_u8) else { continue };
            out.push(IncomingCall { rel_path, lang: call_lang, line, col, qualifier, kind, caller });
        }
        Ok(out)
    }

    /// Fields and methods belonging to `owner_type` (including cross-file `impl`/receiver
    /// methods) or directly parented to `symbol_id`.
    pub fn type_members(
        &self,
        owner_type: &str,
        symbol_id: Option<i64>,
        lang: LanguageId,
        limit: usize,
    ) -> Result<Vec<StoredSymbol>> {
        let Some(conn) = self.pool.get()? else { return Ok(Vec::new()) };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let sql = format!(
            "SELECT {SYMBOL_COLS} FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE f.lang IN ({}) AND (s.owner_type = ?1 OR (?2 IS NOT NULL AND s.parent_symbol_id = ?2))
             ORDER BY s.kind, s.is_declaration ASC, s.name, f.rel_path, s.line
             LIMIT ?3",
            lang_in_clause(lang)
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![owner_type, symbol_id, limit], |r| row_to_symbol(r, 0))?;
        let mut out = Vec::new();
        for row in rows {
            if let Some(sym) = row? {
                out.push(sym);
            }
        }
        Ok(out)
    }

    /// Outgoing type relationships whose source is `source_type` / `source_sym_id`.
    pub fn type_relations_from(
        &self,
        source_type: &str,
        source_sym_id: Option<i64>,
        lang: LanguageId,
        limit: usize,
    ) -> Result<Vec<StoredTypeRelation>> {
        let Some(conn) = self.pool.get()? else { return Ok(Vec::new()) };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let sql = format!(
            "SELECT f.rel_path, r.lang, r.source_type, r.source_qualifier, r.target_type, r.target_qualifier,
                    r.field_name, r.relation_kind, r.source_sym_id, r.line
             FROM type_relations r JOIN files f ON f.id = r.file_id
             WHERE r.lang IN ({}) AND r.relation_kind IN ({})
               AND ((?2 IS NOT NULL AND r.source_sym_id = ?2)
                    OR (r.source_sym_id IS NULL AND r.source_type = ?1)
                    OR (?2 IS NULL AND r.source_type = ?1))
             ORDER BY r.relation_kind, r.target_type, f.rel_path, r.line
             LIMIT ?3",
            lang_in_clause(lang),
            known_relation_kinds()
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        collect_type_relations(&mut stmt, params![source_type, source_sym_id, limit])
    }

    /// Incoming type relationships pointing to `target_type` (subclasses, implementors, holders).
    pub fn type_relations_to(
        &self,
        target_type: &str,
        lang: LanguageId,
        limit: usize,
    ) -> Result<Vec<StoredTypeRelation>> {
        let Some(conn) = self.pool.get()? else { return Ok(Vec::new()) };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let sql = format!(
            "SELECT f.rel_path, r.lang, r.source_type, r.source_qualifier, r.target_type, r.target_qualifier,
                    r.field_name, r.relation_kind, r.source_sym_id, r.line
             FROM type_relations r JOIN files f ON f.id = r.file_id
             WHERE r.lang IN ({}) AND r.relation_kind IN ({}) AND r.target_type = ?1
             ORDER BY r.relation_kind, r.source_type, f.rel_path, r.line
             LIMIT ?2",
            lang_in_clause(lang),
            known_relation_kinds()
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        collect_type_relations(&mut stmt, params![target_type, limit])
    }

    /// Borrows one pooled SQLite reader connection pinned to a consistent WAL read snapshot
    /// with progress-handler cancellation. Never call other `IndexReader` methods while
    /// holding a [`ReadSnapshot`] (to avoid holding one pooled reader while waiting for another).
    pub fn snapshot(&self, cancel: &Arc<AtomicBool>) -> Result<Option<ReadSnapshot<'_>>> {
        if cancel.load(Ordering::Relaxed) {
            return Err(interrupted_err());
        }
        let Some(mut conn) = self.pool.get()? else { return Ok(None) };
        let c = cancel.clone();
        conn.progress_handler(1024, Some(move || c.load(Ordering::Relaxed)))?;
        if let Err(e) = conn.execute_batch("BEGIN DEFERRED;") {
            let _ = conn.progress_handler(0, None::<fn() -> bool>);
            return Err(e.into());
        }
        // Acquire the WAL read snapshot immediately via a lightweight table probe so all
        // subsequent queries inside this snapshot see one frozen point-in-time view.
        if let Err(e) = conn.query_row("SELECT id FROM files LIMIT 1", [], |r| r.get::<_, i64>(0)).optional() {
            let _ = conn.progress_handler(0, None::<fn() -> bool>);
            if conn.execute_batch("ROLLBACK").is_err() || !conn.is_autocommit() {
                conn.retire = true;
            }
            return Err(e.into());
        }
        Ok(Some(ReadSnapshot { conn, cancel: cancel.clone() }))
    }
}

/// Consistent point-in-time read transaction on a single pooled WAL reader connection.
pub struct ReadSnapshot<'a> {
    conn: PooledConn<'a>,
    cancel: Arc<AtomicBool>,
}

impl Drop for ReadSnapshot<'_> {
    fn drop(&mut self) {
        let _ = self.conn.progress_handler(0, None::<fn() -> bool>);
        if self.conn.execute_batch("ROLLBACK").is_err() || !self.conn.is_autocommit() {
            self.conn.retire = true;
        }
    }
}

impl ReadSnapshot<'_> {
    fn check_cancel(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) { Err(interrupted_err()) } else { Ok(()) }
    }

    pub fn symbol_by_id(&self, id: i64) -> Result<Option<StoredSymbol>> {
        self.check_cancel()?;
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {SYMBOL_COLS} FROM symbols s JOIN files f ON f.id = s.file_id WHERE s.id = ?1"
        ))?;
        Ok(stmt.query_row(params![id], |r| row_to_symbol(r, 0)).optional()?.flatten())
    }

    pub fn symbols_by_name_in_file(&self, rel_path: &str, name: &str) -> Result<Vec<StoredSymbol>> {
        self.check_cancel()?;
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {SYMBOL_COLS} FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE f.rel_path = ?1 AND s.name = ?2
             ORDER BY s.is_declaration ASC, s.line, s.col, s.id"
        ))?;
        let rows = stmt.query_map(params![rel_path, name], |r| row_to_symbol(r, 0))?;
        let mut out = Vec::new();
        for row in rows {
            if let Some(sym) = row? {
                out.push(sym);
            }
        }
        Ok(out)
    }

    /// Innermost non-declaration Function/Method/Label enclosing `line` (0-based) in `rel_path`.
    pub fn enclosing_entry_symbol(&self, rel_path: &str, line: u32) -> Result<Option<StoredSymbol>> {
        self.check_cancel()?;
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {SYMBOL_COLS} FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE f.rel_path = ?1
               AND s.is_declaration = 0
               AND s.kind IN (1, 2, 8)
               AND s.start_line <= ?2
               AND s.end_line >= ?2
             ORDER BY (s.end_line - s.start_line) ASC, s.line DESC, s.col DESC, s.id DESC
             LIMIT 1"
        ))?;
        Ok(stmt.query_row(params![rel_path, line], |r| row_to_symbol(r, 0)).optional()?.flatten())
    }

    /// Callable symbols (`Function`, `Method`, `Macro`, `Label`) matching `name` in languages
    /// compatible with `lang`, optionally filtered by `owner_type` and `defs_only` (`!is_declaration`),
    /// returning `(rows_up_to_limit, truncated)`.
    pub fn callable_symbols_by_name(
        &self,
        name: &str,
        owner_type: Option<&str>,
        defs_only: bool,
        lang: LanguageId,
        limit: usize,
    ) -> Result<(Vec<StoredSymbol>, bool)> {
        self.check_cancel()?;
        let fetch = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let decl_clause = if defs_only { " AND s.is_declaration = 0" } else { "" };
        let owner_clause = if owner_type.is_some() { " AND s.owner_type = ?3" } else { "" };
        let sql = format!(
            "SELECT {SYMBOL_COLS} FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.name = ?1
               AND s.kind IN (1, 2, 7, 8)
               AND f.lang IN ({}){decl_clause}{owner_clause}
             ORDER BY s.is_declaration ASC, f.rel_path, s.line, s.col, s.id
             LIMIT ?2",
            lang_in_clause(lang)
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let mut out = Vec::new();
        let mut truncated = false;
        let mut collect = |row: rusqlite::Result<Option<StoredSymbol>>| -> rusqlite::Result<bool> {
            if let Some(sym) = row? {
                if out.len() >= limit {
                    truncated = true;
                    return Ok(false);
                }
                out.push(sym);
            }
            Ok(true)
        };
        if let Some(owner) = owner_type {
            let rows = stmt.query_map(params![name, fetch, owner], |r| row_to_symbol(r, 0))?;
            for row in rows {
                if !collect(row)? {
                    break;
                }
            }
        } else {
            let rows = stmt.query_map(params![name, fetch], |r| row_to_symbol(r, 0))?;
            for row in rows {
                if !collect(row)? {
                    break;
                }
            }
        }
        Ok((out, truncated))
    }

    /// Reads one ordered page of incoming call/branch sites to `callee` across languages
    /// compatible with `lang`. Returns `(page_rows, has_more)`.
    pub fn incoming_calls_page(
        &self,
        callee: &str,
        lang: LanguageId,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<IncomingCall>, bool)> {
        self.check_cancel()?;
        let fetch = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let off = i64::try_from(offset).unwrap_or(i64::MAX);
        let sql = format!(
            "SELECT ef.rel_path, ef.lang, e.line, e.col, e.qualifier, e.edge_kind,
                    s.id, s.file_id, f.rel_path, f.lang, s.name, s.qualified_name, s.owner_type,
                    s.kind, s.visibility, s.is_declaration, s.line, s.col, s.start_line, s.end_line,
                    s.signature, s.parent_symbol_id
             FROM call_edges e
             JOIN files ef ON ef.id = e.file_id
             LEFT JOIN symbols s ON s.id = e.enclosing_symbol_id
             LEFT JOIN files f ON f.id = s.file_id
             WHERE e.callee_name = ?1 AND e.edge_kind IN (1, 2) AND ef.lang IN ({})
             ORDER BY ef.rel_path, e.line, e.col, e.id
             LIMIT ?2 OFFSET ?3",
            lang_in_clause(lang)
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![callee, fetch, off], |r| {
            let rel_path: String = r.get(0)?;
            let call_lang = LanguageId::from_u8(r.get::<_, i64>(1)? as u8);
            let line = u32::try_from(r.get::<_, i64>(2)?).unwrap_or(0);
            let col = u32::try_from(r.get::<_, i64>(3)?).unwrap_or(0);
            let qualifier: Option<String> = r.get(4)?;
            let kind_raw: i64 = r.get(5)?;
            let caller = if r.get::<_, Option<i64>>(6)?.is_some() { row_to_symbol(r, 6)? } else { None };
            Ok((rel_path, call_lang, line, col, qualifier, kind_raw, caller))
        })?;
        let mut out = Vec::new();
        let mut has_more = false;
        for row in rows {
            let (rel_path, call_lang, line, col, qualifier, kind_raw, caller) = row?;
            let Some(kind) = u8::try_from(kind_raw).ok().and_then(EdgeKind::from_u8) else { continue };
            if out.len() >= limit {
                has_more = true;
                break;
            }
            out.push(IncomingCall { rel_path, lang: call_lang, line, col, qualifier, kind, caller });
        }
        Ok((out, has_more))
    }
}

fn collect_type_relations(
    stmt: &mut rusqlite::CachedStatement<'_>,
    params: impl rusqlite::Params,
) -> Result<Vec<StoredTypeRelation>> {
    let rows = stmt.query_map(params, |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, Option<i64>>(8)?,
            r.get::<_, i64>(9)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            rel_path,
            lang,
            source_type,
            source_qualifier,
            target_type,
            target_qualifier,
            field_name,
            kind,
            source_sym_id,
            line,
        ) = row?;
        let Some(kind) = u8::try_from(kind).ok().and_then(RelationKind::from_u8) else { continue };
        out.push(StoredTypeRelation {
            rel_path,
            lang: LanguageId::from_u8(lang as u8),
            source_type,
            source_qualifier,
            target_type,
            target_qualifier,
            field_name,
            kind,
            source_sym_id,
            line: u32::try_from(line).unwrap_or(0),
        });
    }
    Ok(out)
}

fn install_cancellable_busy_handler(conn: &mut Connection, cancel: Arc<AtomicBool>) -> rusqlite::Result<()> {
    // Sleeps in short steps (1..=20 ms) up to 5 s total, aborting promptly on `cancel`.
    // Prevents `PRAGMA wal_checkpoint(TRUNCATE)` and lock waits from stalling shutdown/reindex.
    const MAX_WAIT_MS: u64 = 5_000;
    let mut waited_ms = 0u64;
    conn.busy_handler(Some(move |retries: i32| {
        if retries == 0 {
            waited_ms = 0;
        }
        if cancel.load(Ordering::Relaxed) || waited_ms >= MAX_WAIT_MS {
            return false;
        }
        let step = match retries {
            0 => 1,
            1 => 2,
            2 => 5,
            3..=5 => 10,
            _ => 20,
        }
        .min(MAX_WAIT_MS - waited_ms);
        std::thread::sleep(Duration::from_millis(step));
        waited_ms += step;
        !cancel.load(Ordering::Relaxed)
    }))
}

/// Creates the tables and foreign-key indexes if needed (cheap; never builds the
/// lookup indexes, whose cost grows with the index size).
fn init_schema(path: &Path) -> Result<()> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.execute_batch(TABLES)?;
    conn.execute_batch(FK_INDEXES)?;
    conn.execute(
        "INSERT OR IGNORE INTO meta(key, value) VALUES ('extractor_version', ?1)",
        params![EXTRACTOR_VERSION.to_string()],
    )?;
    Ok(())
}

/// The single write connection.
pub struct Writer {
    conn: Connection,
    bulk: bool,
    /// Lookup indexes are missing (the first index was interrupted); built in `finish`.
    needs_lookup: bool,
    next_symbol_id: i64,
    cancel: Option<Arc<AtomicBool>>,
}

impl Writer {
    fn open(path: &Path, cancel: Option<Arc<AtomicBool>>) -> Result<Writer> {
        let mut conn = Connection::open(path)?;
        if let Some(c) = &cancel {
            install_cancellable_busy_handler(&mut conn, c.clone())?;
            let c = c.clone();
            conn.progress_handler(1024, Some(move || c.load(Ordering::Relaxed)))?;
        } else {
            conn.busy_timeout(Duration::from_secs(5))?;
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            "PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -65536;",
        )?;
        conn.execute_batch(TABLES)?;
        conn.execute_batch(FK_INDEXES)?;
        conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES ('extractor_version', ?1)",
            params![EXTRACTOR_VERSION.to_string()],
        )?;
        let empty: bool = conn.query_row("SELECT NOT EXISTS (SELECT 1 FROM files)", [], |r| r.get(0))?;
        let lookup_count: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name IN (
                'idx_symbols_name', 'idx_symbols_owner', 'idx_edges_callee',
                'idx_typerel_source', 'idx_typerel_target'
             )",
            [],
            |r| r.get(0),
        )?;
        let max_id: Option<i64> = conn.query_row("SELECT max(id) FROM symbols", [], |r| r.get(0)).optional()?.flatten();
        Ok(Writer {
            conn,
            bulk: empty,
            needs_lookup: !empty && lookup_count < LOOKUP_INDEX_STMTS.len() as i64,
            next_symbol_id: max_id.unwrap_or(0) + 1,
            cancel,
        })
    }

    fn check_cancelled(&self) -> Result<()> {
        if self.cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(interrupted_err());
        }
        Ok(())
    }

    pub fn is_bulk(&self) -> bool {
        self.bulk
    }

    pub fn interrupt_handle(&self) -> rusqlite::InterruptHandle {
        self.conn.get_interrupt_handle()
    }

    pub fn existing_files(&self) -> Result<HashMap<String, FileRow>> {
        let mut stmt = self.conn.prepare("SELECT id, rel_path, lang, mtime_ns, size FROM files")?;
        let rows = stmt.query_map([], |r| {
            Ok(FileRow {
                id: r.get(0)?,
                rel_path: r.get(1)?,
                lang: LanguageId::from_u8(r.get::<_, i64>(2)? as u8),
                stamp: DiskStamp { mtime_ns: r.get(3)?, size: r.get::<_, i64>(4)? as u64 },
            })
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let row = row?;
            map.insert(row.rel_path.clone(), row);
        }
        Ok(map)
    }

    /// Writes a batch in one transaction and returns the file id of each input file.
    pub fn write_batch(&mut self, files: &[IndexedFile]) -> Result<Vec<i64>> {
        self.check_cancelled()?;
        let cancel = self.cancel.clone();
        let cancelled = || cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed));
        let tx = self.conn.transaction()?;
        let mut ids = Vec::with_capacity(files.len());
        {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO files(rel_path, lang, mtime_ns, size, line_count) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(rel_path) DO UPDATE SET lang = excluded.lang, mtime_ns = excluded.mtime_ns,
                 size = excluded.size, line_count = excluded.line_count RETURNING id",
            )?;
            let mut del_edges = tx.prepare_cached("DELETE FROM call_edges WHERE file_id = ?1")?;
            let mut del_imports = tx.prepare_cached("DELETE FROM file_imports WHERE file_id = ?1")?;
            let mut del_type_rels = tx.prepare_cached("DELETE FROM type_relations WHERE file_id = ?1")?;
            let mut del_symbols = tx.prepare_cached("DELETE FROM symbols WHERE file_id = ?1")?;
            let mut ins_symbol = tx.prepare_cached(
                "INSERT INTO symbols(id, file_id, name, qualified_name, owner_type, kind, visibility, is_declaration,
                 line, col, start_line, end_line, signature, parent_symbol_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            )?;
            let mut set_parent = tx.prepare_cached("UPDATE symbols SET parent_symbol_id = ?1 WHERE id = ?2")?;
            let mut ins_edge = tx.prepare_cached(
                "INSERT INTO call_edges(file_id, callee_name, qualifier, enclosing_symbol_id, line, col, edge_kind)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            let mut ins_import = tx.prepare_cached(
                "INSERT INTO file_imports(file_id, raw_path, imported_name, line, system) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            let mut ins_type_rel = tx.prepare_cached(
                "INSERT INTO type_relations(file_id, lang, source_type, source_qualifier, target_type,
                 target_qualifier, field_name, relation_kind, source_sym_id, line)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            for f in files {
                if cancelled() {
                    return Err(interrupted_err());
                }
                let file_id: i64 = upsert.query_row(
                    params![f.rel_path, f.lang as u8, f.stamp.mtime_ns, f.stamp.size as i64, f.line_count],
                    |r| r.get(0),
                )?;
                if !self.bulk {
                    del_edges.execute([file_id])?;
                    del_imports.execute([file_id])?;
                    del_type_rels.execute([file_id])?;
                    del_symbols.execute([file_id])?;
                }
                let base = self.next_symbol_id;
                let n = f.extract.symbols.len() as i64;
                self.next_symbol_id += n;
                let in_file = |idx: Option<u32>| idx.map(i64::from).filter(|&i| i < n).map(|i| base + i);
                let mut late_parents = Vec::new();
                for (i, s) in f.extract.symbols.iter().enumerate() {
                    if i.is_multiple_of(512) && cancelled() {
                        return Err(interrupted_err());
                    }
                    let id = base + i as i64;
                    let parent = in_file(s.parent);
                    let parent_now = parent.filter(|&p| p < id);
                    if parent.is_some() && parent_now.is_none() {
                        late_parents.push((parent, id));
                    }
                    ins_symbol.execute(params![
                        id,
                        file_id,
                        s.name,
                        s.qualified_name,
                        s.owner_type,
                        s.kind as u8,
                        s.visibility as u8,
                        s.is_declaration,
                        s.line,
                        s.col,
                        s.start_line,
                        s.end_line,
                        s.signature,
                        parent_now,
                    ])?;
                }
                for (parent, id) in late_parents {
                    set_parent.execute(params![parent, id])?;
                }
                for (i, c) in f.extract.calls.iter().enumerate() {
                    if i.is_multiple_of(512) && cancelled() {
                        return Err(interrupted_err());
                    }
                    ins_edge.execute(params![
                        file_id,
                        c.callee,
                        c.qualifier,
                        in_file(c.enclosing),
                        c.line,
                        c.col,
                        c.kind as u8
                    ])?;
                }
                for imp in &f.extract.imports {
                    ins_import.execute(params![file_id, imp.raw_path, imp.imported_name, imp.line, imp.system])?;
                }
                for (i, rel) in f.extract.type_relations.iter().enumerate() {
                    if i.is_multiple_of(512) && cancelled() {
                        return Err(interrupted_err());
                    }
                    ins_type_rel.execute(params![
                        file_id,
                        f.lang as u8,
                        rel.source_type,
                        rel.source_qualifier,
                        rel.target_type,
                        rel.target_qualifier,
                        rel.field_name,
                        rel.kind as u8,
                        in_file(rel.source_sym),
                        rel.line
                    ])?;
                }
                ids.push(file_id);
            }
        }
        if cancelled() {
            return Err(interrupted_err());
        }
        tx.commit()?;
        Ok(ids)
    }

    pub fn delete_files(&mut self, ids: &[i64]) -> Result<()> {
        self.check_cancelled()?;
        let cancel = self.cancel.clone();
        let tx = self.conn.transaction()?;
        {
            let mut del = tx.prepare_cached("DELETE FROM files WHERE id = ?1")?;
            for id in ids {
                if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(interrupted_err());
                }
                del.execute([id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Ends a load: builds lookup indexes if they are missing and truncates the WAL.
    pub fn finish(&mut self) -> Result<()> {
        self.check_cancelled()?;
        if self.bulk || self.needs_lookup {
            for stmt in LOOKUP_INDEX_STMTS {
                self.check_cancelled()?;
                self.conn.execute_batch(stmt)?;
            }
            self.bulk = false;
            self.needs_lookup = false;
        }
        self.check_cancelled()?;
        self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        self.check_cancelled()?;
        Ok(())
    }

    /// Number of foreign-key violations (tests and diagnostics).
    pub fn foreign_key_violations(&self) -> Result<usize> {
        let mut stmt = self.conn.prepare("PRAGMA foreign_key_check")?;
        let n = stmt.query_map([], |_| Ok(()))?.count();
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EdgeKind, ExtractedCall, ExtractedImport, ExtractedSymbol, SymbolKind, Visibility};

    fn sym(name: &str, line: u32, parent: Option<u32>) -> ExtractedSymbol {
        ExtractedSymbol {
            name: name.into(),
            qualified_name: name.into(),
            kind: SymbolKind::Function,
            visibility: Visibility::Public,
            is_declaration: false,
            owner_type: None,
            line,
            col: 0,
            start_line: line,
            end_line: line + 1,
            signature: format!("fn {name}()"),
            parent,
        }
    }

    fn file(rel: &str, symbols: Vec<ExtractedSymbol>) -> IndexedFile {
        IndexedFile {
            rel_path: rel.into(),
            lang: LanguageId::Rust,
            stamp: DiskStamp { mtime_ns: 1, size: 2 },
            line_count: 10,
            extract: FileExtract {
                calls: vec![ExtractedCall {
                    callee: "x".into(),
                    qualifier: None,
                    line: 1,
                    col: 0,
                    kind: EdgeKind::Call,
                    enclosing: Some(0),
                }],
                imports: vec![ExtractedImport { raw_path: "a::b".into(), imported_name: None, line: 0, system: false }],
                symbols,
                type_relations: Vec::new(),
            },
        }
    }

    #[test]
    fn writes_updates_and_deletes_with_valid_foreign_keys() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path(), 2).unwrap();
        assert!(!store.read_only);
        let mut w = store.writer().unwrap();
        assert!(w.is_bulk());
        // Child before parent (parent index 1 > child index 0) exercises the late-parent path.
        let ids = w
            .write_batch(&[
                file("a.rs", vec![sym("child", 3, Some(1)), sym("parent", 1, None)]),
                file("b.rs", vec![sym("b", 0, None)]),
            ])
            .unwrap();
        w.finish().unwrap();
        assert_eq!(w.foreign_key_violations().unwrap(), 0);

        // Re-index a.rs with different content, then delete b.rs.
        w.write_batch(&[file("a.rs", vec![sym("only", 5, None)])]).unwrap();
        w.delete_files(&[ids[1]]).unwrap();
        assert_eq!(w.foreign_key_violations().unwrap(), 0);

        let files = store.load_files().unwrap();
        assert_eq!(files.len(), 1);
        let mut names = Vec::new();
        store.for_each_symbol(|s| names.push(s.name)).unwrap();
        assert_eq!(names, vec!["only"]);
    }

    #[test]
    fn second_process_is_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let first = Store::open_in(dir.path(), 1).unwrap();
        let second = Store::open_in(dir.path(), 1).unwrap();
        assert!(!first.read_only);
        assert!(second.read_only);
        assert!(second.writer().is_err());
        assert!(second.load_files().unwrap().is_empty());
    }

    #[test]
    fn reader_queries_calls_and_imports_and_retires_connections_after_reset() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path(), 2).unwrap();
        let reader = store.reader();
        assert!(reader.call_sites("x", 10).unwrap().is_empty(), "nothing indexed yet");
        let mut w = store.writer().unwrap();
        w.write_batch(&[file("b.rs", vec![sym("other", 0, None)]), file("a.rs", vec![sym("caller", 0, None)])])
            .unwrap();
        w.finish().unwrap();
        let sites = reader.call_sites("x", 10).unwrap();
        assert_eq!(sites.len(), 2, "{sites:?}");
        assert_eq!(sites[0].rel_path, "a.rs", "ordered by path");
        assert_eq!(sites[0].caller.as_deref(), Some("caller"));
        assert_eq!((sites[0].line, sites[0].kind), (1, EdgeKind::Call));
        assert_eq!(reader.call_sites("x", 1).unwrap().len(), 1, "limit is honored");
        assert!(reader.call_sites("missing", 10).unwrap().is_empty());
        let imports = reader.imports("a.rs").unwrap();
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].raw_path, "a::b");
        assert!(reader.imports("nope.rs").unwrap().is_empty());

        // Connections opened before a reset may still see the deleted database file: an idle
        // one is closed by the reset and a borrowed one when it is returned.
        let pool = store.readers();
        let idle = pool.get().unwrap().unwrap();
        let held = pool.get().unwrap().unwrap();
        drop(idle);
        {
            let st = pool.state.lock().unwrap();
            assert_eq!((st.0.len(), st.1), (1, 2), "one idle and one borrowed connection");
        }
        drop(w);
        store.reset_corrupt().unwrap();
        drop(held);
        {
            let st = pool.state.lock().unwrap();
            assert!(st.0.is_empty(), "a pre-reset connection must not be reused");
            assert_eq!(st.1, 0, "closed connections must not stay counted as open");
        }
        let mut w = store.writer().unwrap();
        w.write_batch(&[file("c.rs", vec![sym("fresh", 0, None)])]).unwrap();
        let sites = reader.call_sites("x", 10).unwrap();
        let sites: Vec<_> = sites.iter().map(|s| (s.rel_path.as_str(), s.caller.as_deref())).collect();
        assert_eq!(sites, vec![("c.rs", Some("fresh"))], "queries after a reset see the new database");
    }

    /// Every edge kind comes back with its qualifier and caller, ordered by path, line, and
    /// column whatever the insertion order; rows with an unknown stored kind are skipped.
    #[test]
    fn reader_call_sites_cover_every_kind_in_position_order_and_skip_unknown_kinds() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path(), 1).unwrap();
        let edge = |line, col, qualifier: Option<&str>, kind, enclosing| ExtractedCall {
            callee: "target".into(),
            qualifier: qualifier.map(Into::into),
            line,
            col,
            kind,
            enclosing,
        };
        let site = |rel_path: &str, line, col, qualifier: Option<&str>, kind, caller: Option<&str>| CallSite {
            rel_path: rel_path.into(),
            line,
            col,
            qualifier: qualifier.map(Into::into),
            kind,
            caller: caller.map(Into::into),
        };
        // b.rs is written first and its edge is on the earliest line; a.rs edges are written
        // out of position order, around one with another callee.
        let mut b = file("b.rs", vec![sym("b_caller", 0, None)]);
        b.extract.calls = vec![edge(0, 0, Some("m"), EdgeKind::Call, Some(0))];
        let mut a = file("a.rs", vec![sym("a_caller", 0, None)]);
        a.extract.calls = vec![
            edge(7, 1, None, EdgeKind::TypeRef, None),
            edge(3, 8, Some("obj"), EdgeKind::Call, Some(0)),
            ExtractedCall { callee: "other".into(), ..edge(3, 5, None, EdgeKind::Call, Some(0)) },
            edge(3, 2, None, EdgeKind::Branch, Some(0)),
        ];
        let mut w = store.writer().unwrap();
        let ids = w.write_batch(&[b, a]).unwrap();
        // Kinds this build does not know, which the writer never produces. 257 would turn
        // into `Call` through an unchecked cast to u8.
        for (col, kind) in [(0, 0i64), (1, 4), (2, 257), (3, -1)] {
            w.conn
                .execute(
                    "INSERT INTO call_edges(file_id, callee_name, line, col, edge_kind) VALUES (?1, 'target', 5, ?2, ?3)",
                    params![ids[1], col, kind],
                )
                .unwrap();
        }
        w.finish().unwrap();

        let reader = store.reader();
        let all = reader.call_sites("target", usize::MAX).unwrap();
        assert_eq!(
            all,
            vec![
                site("a.rs", 3, 2, None, EdgeKind::Branch, Some("a_caller")),
                site("a.rs", 3, 8, Some("obj"), EdgeKind::Call, Some("a_caller")),
                site("a.rs", 7, 1, None, EdgeKind::TypeRef, None),
                site("b.rs", 0, 0, Some("m"), EdgeKind::Call, Some("b_caller")),
            ]
        );
        assert_eq!(reader.call_sites("target", 2).unwrap(), all[..2], "limit keeps the first sites");
        // The unknown rows sort between the second and third sites.
        assert_eq!(reader.call_sites("target", 3).unwrap(), all[..3], "unknown kinds do not use up the limit");
        assert!(reader.call_sites("target", 0).unwrap().is_empty());
        assert_eq!(
            reader.call_sites("other", 10).unwrap(),
            vec![site("a.rs", 3, 5, None, EdgeKind::Call, Some("a_caller"))]
        );
    }

    /// Imports keep their imported name and system flag and come back in line order (source
    /// order within a line), for the requested file only.
    #[test]
    fn reader_imports_keep_names_and_system_flags_in_line_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path(), 1).unwrap();
        let import = |raw_path: &str, imported_name: Option<&str>, line, system| ExtractedImport {
            raw_path: raw_path.into(),
            imported_name: imported_name.map(Into::into),
            line,
            system,
        };
        let mut rust = file("a.rs", Vec::new());
        rust.extract.imports = vec![
            import("std::fmt", Some("Display"), 4, false),
            import("crate::model", None, 1, false),
            import("std::fmt", Some("Debug"), 4, false),
        ];
        let mut c = file("b.c", Vec::new());
        c.lang = LanguageId::C;
        c.extract.imports = vec![import("util.h", None, 2, false), import("stdio.h", None, 0, true)];
        store.writer().unwrap().write_batch(&[rust, c]).unwrap();

        let reader = store.reader();
        assert_eq!(
            reader.imports("a.rs").unwrap(),
            vec![
                import("crate::model", None, 1, false),
                import("std::fmt", Some("Display"), 4, false),
                import("std::fmt", Some("Debug"), 4, false),
            ]
        );
        assert_eq!(
            reader.imports("b.c").unwrap(),
            vec![import("stdio.h", None, 0, true), import("util.h", None, 2, false)]
        );
    }

    /// The warm-start load hands its connection's interrupt handle to the index service,
    /// which fires it on shutdown; reusing that connection for other queries would let a
    /// shutdown interrupt them.
    #[test]
    fn cancellable_reads_retire_their_connection() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path(), 2).unwrap();
        let mut w = store.writer().unwrap();
        w.write_batch(&[file("a.rs", vec![sym("f", 0, None)])]).unwrap();
        w.finish().unwrap();
        let interrupts = Mutex::new(Vec::new());
        let cancel = Arc::new(AtomicBool::new(false));
        let mut symbols = 0;
        let files = store.read_all_cancellable(&cancel, &interrupts, |_, _| symbols += 1).unwrap().unwrap();
        assert_eq!((files.len(), symbols), (1, 1));
        assert_eq!(interrupts.lock().unwrap().len(), 1);
        let pool = store.readers();
        let st = pool.state.lock().unwrap();
        assert!(st.0.is_empty(), "the connection whose interrupt handle was handed out is closed");
        assert_eq!(st.1, 0, "and no longer counted as open");
    }

    /// `Store::open` runs on the UI thread. After a first index that never reached
    /// `finish` (the user quit early), it must not build the lookup indexes there; the
    /// index thread's next `finish` does.
    #[test]
    fn open_defers_lookup_indexes_after_an_interrupted_first_index() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = Store::open_in(dir.path(), 1).unwrap();
            let mut w = store.writer().unwrap();
            assert!(w.is_bulk());
            w.write_batch(&[file("a.rs", vec![sym("f", 1, None)])]).unwrap();
            // No finish(): the process exited during the first index.
        }
        let count = |path: &Path| -> i64 {
            Connection::open(path)
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'index'
                     AND name IN ('idx_symbols_name', 'idx_symbols_owner', 'idx_edges_callee')",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let store = Store::open_in(dir.path(), 1).unwrap();
        assert_eq!(count(&store.db_path), 0, "Store::open_in built lookup indexes synchronously");
        let mut w = store.writer().unwrap();
        assert!(!w.is_bulk());
        assert_eq!(count(&store.db_path), 0, "opening the writer does not build them either");
        w.finish().unwrap();
        assert_eq!(count(&store.db_path), 3, "finish builds the missing lookup indexes");
    }

    #[test]
    fn unusable_cache_falls_back_to_a_private_temporary_index() {
        let scratch = tempfile::tempdir().unwrap();
        let not_a_dir = scratch.path().join("cache-is-a-file");
        std::fs::write(&not_a_dir, "x").unwrap();
        for cache in [None, Some(not_a_dir.as_path())] {
            let store = Store::open_with(cache, Path::new("/some/repo"), 1, false).unwrap();
            assert!(store.ephemeral && !store.read_only);
            let dir = store.dir.clone();
            assert!(dir.file_name().unwrap().to_string_lossy().starts_with("srcscope-index-"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode & 0o077, 0, "temporary index dir is accessible to others: {mode:o}");
            }
            store.writer().unwrap().write_batch(&[file("a.rs", vec![sym("f", 1, None)])]).unwrap();
            drop(store);
            assert!(!dir.exists(), "the temporary index is removed on exit");
        }
    }

    #[test]
    fn stale_versions_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index-v0-9.db"), "old").unwrap();
        std::fs::write(dir.path().join("index-v0-9.db-wal"), "old").unwrap();
        let store = Store::open_in(dir.path(), 1).unwrap();
        assert!(!dir.path().join("index-v0-9.db").exists());
        assert!(!dir.path().join("index-v0-9.db-wal").exists());
        assert!(store.db_path.exists());
    }

    #[test]
    fn corrupt_primary_db_self_heals_and_wipes_cleanly() {
        let cache = tempfile::tempdir().unwrap();
        let repo = Path::new("/some/repo");
        let hash = fnv1a64_hex(repo.as_os_str().as_encoded_bytes());
        let idx_dir = cache.path().join(&hash);
        std::fs::create_dir_all(&idx_dir).unwrap();
        let db = idx_dir.join(format!("index-v{SCHEMA_VERSION}-{EXTRACTOR_VERSION}.db"));
        std::fs::write(&db, b"not a valid sqlite database").unwrap();

        // Both normal open and wipe open recover on the primary cache (not ephemeral /tmp).
        let store = Store::open_with(Some(cache.path()), repo, 1, true).unwrap();
        assert!(!store.ephemeral && !store.read_only);
        store.writer().unwrap().write_batch(&[file("a.rs", vec![sym("f", 1, None)])]).unwrap();
        drop(store);

        std::fs::write(&db, b"corrupted again").unwrap();
        let store = Store::open_with(Some(cache.path()), repo, 1, false).unwrap();
        assert!(!store.ephemeral && !store.read_only);
        assert!(store.load_files().unwrap().is_empty());
    }

    #[test]
    fn call_root_candidates_filters_called_decls_and_unrelated_languages() {
        use crate::model::ExtractedCall;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path(), 2).unwrap();
        let mut w = store.writer().unwrap();

        let mk_fn = |name: &str, line: u32, is_decl: bool| crate::model::ExtractedSymbol {
            name: name.into(),
            qualified_name: name.into(),
            kind: SymbolKind::Function,
            visibility: Visibility::Public,
            is_declaration: is_decl,
            owner_type: None,
            line,
            col: 0,
            start_line: line,
            end_line: line + 2,
            signature: format!("void {name}()"),
            parent: None,
        };
        let mk_call = |callee: &str, line: u32, enclosing: u32| ExtractedCall {
            callee: callee.into(),
            qualifier: None,
            line,
            col: 4,
            kind: EdgeKind::Call,
            enclosing: Some(enclosing),
        };

        let c_file = IndexedFile {
            rel_path: "src/app.c".into(),
            lang: LanguageId::C,
            stamp: DiskStamp { mtime_ns: 1, size: 100 },
            line_count: 40,
            extract: FileExtract {
                symbols: vec![mk_fn("boot_root", 1, false), mk_fn("helper", 10, false), mk_fn("decl_only", 20, true)],
                calls: vec![
                    mk_call("helper", 2, 0),
                    mk_call("init_hw", 3, 0),
                    mk_call("low_a", 11, 1),
                    mk_call("low_b", 12, 1),
                    mk_call("decl_a", 21, 2),
                    mk_call("decl_b", 22, 2),
                ],
                ..Default::default()
            },
        };
        // Python calling `boot_root` must NOT suppress the C call root.
        let py_file = IndexedFile {
            rel_path: "scripts/tool.py".into(),
            lang: LanguageId::Python,
            stamp: DiskStamp { mtime_ns: 1, size: 50 },
            line_count: 10,
            extract: FileExtract {
                symbols: vec![mk_fn("py_runner", 1, false)],
                calls: vec![mk_call("boot_root", 2, 0)],
                ..Default::default()
            },
        };
        w.write_batch(&[c_file, py_file]).unwrap();
        w.finish().unwrap();

        let reader = store.reader();
        let cancel = Arc::new(AtomicBool::new(false));
        let (roots, trunc) = reader.call_root_candidates(2, 4000, 50, &cancel).unwrap();
        assert!(!trunc);
        let names: Vec<&str> = roots.iter().map(|(s, _)| s.name.as_str()).collect();
        assert_eq!(names, vec!["boot_root"]);
        assert_eq!(roots[0].1, 2);
        assert_eq!(reader.outgoing_call_count(roots[0].0.id).unwrap(), 2);

        // Pre-cancelled call fails promptly with interruption error.
        cancel.store(true, Ordering::Relaxed);
        let err = reader.call_root_candidates(2, 4000, 50, &cancel).unwrap_err();
        assert!(is_interrupted_sqlite_error(&err), "{err:#}");
    }

    #[test]
    fn read_snapshot_pages_incoming_calls_and_isolates_writes() {
        use crate::model::ExtractedCall;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path(), 2).unwrap();
        let mut w = store.writer().unwrap();

        let mk_fn = |name: &str, line: u32, end_line: u32| crate::model::ExtractedSymbol {
            name: name.into(),
            qualified_name: name.into(),
            kind: SymbolKind::Function,
            visibility: Visibility::Public,
            is_declaration: false,
            owner_type: None,
            line,
            col: 0,
            start_line: line,
            end_line,
            signature: format!("void {name}()"),
            parent: None,
        };
        let calls: Vec<ExtractedCall> = (0..5u32)
            .map(|i| ExtractedCall {
                callee: "target".into(),
                qualifier: None,
                line: 2 + i,
                col: 4,
                kind: EdgeKind::Call,
                enclosing: Some(0),
            })
            .collect();
        w.write_batch(&[IndexedFile {
            rel_path: "src/app.c".into(),
            lang: LanguageId::C,
            stamp: DiskStamp { mtime_ns: 1, size: 100 },
            line_count: 30,
            extract: FileExtract {
                symbols: vec![mk_fn("caller", 1, 12), mk_fn("target", 15, 20)],
                calls,
                ..Default::default()
            },
        }])
        .unwrap();
        w.finish().unwrap();

        let reader = store.reader();
        let cancel = Arc::new(AtomicBool::new(false));
        let snap = reader.snapshot(&cancel).unwrap().unwrap();

        // Concurrent write committed after `snap` opened must not alter `snap`'s view.
        let mut w2 = store.writer().unwrap();
        w2.write_batch(&[IndexedFile {
            rel_path: "src/extra.c".into(),
            lang: LanguageId::C,
            stamp: DiskStamp { mtime_ns: 2, size: 50 },
            line_count: 10,
            extract: FileExtract {
                symbols: vec![mk_fn("late_caller", 1, 5)],
                calls: vec![ExtractedCall {
                    callee: "target".into(),
                    qualifier: None,
                    line: 2,
                    col: 4,
                    kind: EdgeKind::Call,
                    enclosing: Some(0),
                }],
                ..Default::default()
            },
        }])
        .unwrap();
        w2.finish().unwrap();

        let (p1, more1) = snap.incoming_calls_page("target", LanguageId::C, 2, 0).unwrap();
        assert_eq!(p1.len(), 2);
        assert!(more1);
        let (p2, more2) = snap.incoming_calls_page("target", LanguageId::C, 2, 2).unwrap();
        assert_eq!(p2.len(), 2);
        assert!(more2);
        let (p3, more3) = snap.incoming_calls_page("target", LanguageId::C, 2, 4).unwrap();
        assert_eq!(p3.len(), 1);
        assert!(!more3, "snapshot must stay isolated from writes committed after BEGIN");
        drop(snap);

        // Fresh snapshot sees the new caller.
        let snap2 = reader.snapshot(&cancel).unwrap().unwrap();
        let (all, more) = snap2.incoming_calls_page("target", LanguageId::C, 10, 0).unwrap();
        assert_eq!(all.len(), 6);
        assert!(!more);
    }

    #[test]
    fn entry_symbols_by_name_filters_exact_languages_without_family_starvation() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path(), 2).unwrap();
        let mut w = store.writer().unwrap();

        let mut batch = Vec::new();
        for i in 0..10 {
            batch.push(IndexedFile {
                rel_path: format!("a_{i:02}.c"),
                lang: LanguageId::C,
                stamp: DiskStamp { mtime_ns: 1, size: 10 },
                line_count: 5,
                extract: FileExtract { symbols: vec![sym("start", 1, None)], ..Default::default() },
            });
        }
        batch.push(IndexedFile {
            rel_path: "z_boot.S".into(),
            lang: LanguageId::Assembly,
            stamp: DiskStamp { mtime_ns: 1, size: 10 },
            line_count: 5,
            extract: FileExtract {
                symbols: vec![ExtractedSymbol { kind: SymbolKind::Label, ..sym("start", 1, None) }],
                ..Default::default()
            },
        });
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();

        let reader = store.reader();
        // Exact Assembly slice must not be starved by the 10 C functions sorting earlier.
        let (asm_rows, asm_trunc) = reader.entry_symbols_by_name("start", Some(&[LanguageId::Assembly]), 5).unwrap();
        assert!(!asm_trunc);
        assert_eq!(asm_rows.len(), 1);
        assert_eq!(asm_rows[0].rel_path, "z_boot.S");

        // Exact C/C++ slice excludes Assembly and reports truncation accurately at limit 5.
        let (c_rows, c_trunc) =
            reader.entry_symbols_by_name("start", Some(&[LanguageId::C, LanguageId::Cpp]), 5).unwrap();
        assert!(c_trunc);
        assert_eq!(c_rows.len(), 5);
        assert!(c_rows.iter().all(|s| s.lang == LanguageId::C));

        // Empty language slice safely returns empty without invalid SQL.
        let (empty_rows, empty_trunc) = reader.entry_symbols_by_name("start", Some(&[]), 5).unwrap();
        assert!(empty_rows.is_empty());
        assert!(!empty_trunc);
    }

    #[test]
    fn call_root_candidates_reports_truncated_when_all_top_pool_entries_filtered_out() {
        use crate::model::ExtractedCall;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path(), 2).unwrap();
        let mut w = store.writer().unwrap();

        let mk_call = |callee: &str, line: u32, enclosing: u32| ExtractedCall {
            callee: callee.into(),
            qualifier: None,
            line,
            col: 4,
            kind: EdgeKind::Call,
            enclosing: Some(enclosing),
        };

        // f0, f1, f2 each have 3 outgoing calls and mutually call each other (so every function
        // in the top-3 pool has an incoming call and is filtered out). f3 has 2 outgoing calls
        // and no incoming call, sitting just outside candidate_pool = 3.
        let c_file = IndexedFile {
            rel_path: "src/app.c".into(),
            lang: LanguageId::C,
            stamp: DiskStamp { mtime_ns: 1, size: 100 },
            line_count: 50,
            extract: FileExtract {
                symbols: vec![sym("f0", 1, None), sym("f1", 10, None), sym("f2", 20, None), sym("f3", 30, None)],
                calls: vec![
                    mk_call("f1", 2, 0),
                    mk_call("x0", 3, 0),
                    mk_call("y0", 4, 0),
                    mk_call("f2", 11, 1),
                    mk_call("x1", 12, 1),
                    mk_call("y1", 13, 1),
                    mk_call("f0", 21, 2),
                    mk_call("x2", 22, 2),
                    mk_call("y2", 23, 2),
                    mk_call("x3", 31, 3),
                    mk_call("y3", 32, 3),
                ],
                ..Default::default()
            },
        };
        w.write_batch(&[c_file]).unwrap();
        w.finish().unwrap();

        let reader = store.reader();
        let cancel = Arc::new(AtomicBool::new(false));
        let (roots, trunc) = reader.call_root_candidates(2, 3, 50, &cancel).unwrap();
        assert!(roots.is_empty(), "all top-3 callers have incoming calls: {roots:?}");
        assert!(trunc, "pool_hit must still report truncated when 0 rows survive filtering");

        let (roots_full, trunc_full) = reader.call_root_candidates(2, 4, 50, &cancel).unwrap();
        assert!(!trunc_full);
        assert_eq!(roots_full.len(), 1);
        assert_eq!(roots_full[0].0.name, "f3");
    }

    #[test]
    fn m2_reader_queries_skip_bad_kinds_break_enclosing_ties_and_include_out_of_line_relations() {
        use crate::model::{ExtractedTypeRelation, RelationKind};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path(), 2).unwrap();
        let mut w = store.writer().unwrap();

        let mut outer = sym("Outer", 1, None);
        outer.kind = SymbolKind::Struct;
        outer.start_line = 1;
        outer.end_line = 20;

        let mut inner = sym("method", 5, Some(0));
        inner.kind = SymbolKind::Method;
        inner.owner_type = Some("Outer".into());
        inner.start_line = 5;
        inner.end_line = 10;

        let mut decl = sym("helper", 12, None);
        decl.is_declaration = true;
        decl.start_line = 12;
        decl.end_line = 12;

        let mut def = sym("helper", 14, None);
        def.is_declaration = false;
        def.start_line = 14;
        def.end_line = 18;

        let mut f = file("a.rs", vec![outer, inner, decl, def]);
        f.extract.calls = vec![
            ExtractedCall {
                callee: "helper".into(),
                qualifier: Some("self".into()),
                line: 7,
                col: 4,
                kind: EdgeKind::Call,
                enclosing: Some(1),
            },
            ExtractedCall {
                callee: "Outer".into(),
                qualifier: None,
                line: 8,
                col: 4,
                kind: EdgeKind::TypeRef,
                enclosing: Some(1),
            },
        ];
        f.extract.type_relations = vec![
            ExtractedTypeRelation {
                source_type: "Outer".into(),
                source_qualifier: None,
                target_type: "Inner".into(),
                target_qualifier: None,
                field_name: Some("item".into()),
                kind: RelationKind::Composes,
                source_sym: Some(0),
                line: 2,
            },
            // Out-of-line impl (`source_sym = None`) must still be returned by `type_relations_from`.
            ExtractedTypeRelation {
                source_type: "Outer".into(),
                source_qualifier: None,
                target_type: "Display".into(),
                target_qualifier: None,
                field_name: None,
                kind: RelationKind::Implements,
                source_sym: None,
                line: 22,
            },
        ];
        let ids = w.write_batch(&[f]).unwrap();
        // Inject unknown symbol/relation/edge kind codes directly into SQLite to verify filtering.
        w.conn
            .execute(
                "INSERT INTO symbols(id, file_id, name, qualified_name, kind, visibility, is_declaration, line, col, start_line, end_line, signature) \
                 VALUES (99999, ?1, 'helper', 'helper', 250, 1, 0, 30, 0, 30, 31, 'bad')",
                params![ids[0]],
            )
            .unwrap();
        w.conn
            .execute(
                "INSERT INTO type_relations(file_id, lang, source_type, target_type, relation_kind, line) \
                 VALUES (?1, 1, 'Outer', 'Ghost', 250, 3)",
                params![ids[0]],
            )
            .unwrap();
        w.finish().unwrap();

        let reader = store.reader();
        assert!(reader.symbol_by_id(99999).unwrap().is_none(), "unknown SymbolKind must be skipped");

        let helpers = reader.symbols_by_name("helper", Some(LanguageId::Rust), 10).unwrap();
        assert_eq!(helpers.len(), 2, "unknown kind symbol filtered out");
        assert!(!helpers[0].is_declaration && helpers[1].is_declaration, "definitions sort before declarations");
        assert_eq!(reader.symbols_by_name("helper", None, 10).unwrap().len(), 2);

        let in_file = reader.symbols_in_file("a.rs").unwrap();
        assert_eq!(in_file.len(), 4);
        let outer_id = in_file.iter().find(|s| s.name == "Outer").unwrap().id;
        let method_id = in_file.iter().find(|s| s.name == "method").unwrap().id;
        assert_eq!(reader.symbol_by_id(outer_id).unwrap().unwrap().name, "Outer");

        // Line 7 is inside both Outer (1..=20) and method (5..=10); innermost wins.
        assert_eq!(reader.enclosing_symbol("a.rs", 7).unwrap().unwrap().id, method_id);
        assert_eq!(reader.enclosing_symbol("a.rs", 2).unwrap().unwrap().id, outer_id);

        // Outgoing excludes TypeRef (only Call/Branch) and incoming matches caller symbol.
        let out_calls = reader.outgoing_calls(method_id, 10).unwrap();
        assert_eq!(out_calls.len(), 1);
        assert_eq!(out_calls[0].callee, "helper");
        let in_calls = reader.incoming_calls("helper", LanguageId::Rust, 10).unwrap();
        assert_eq!(in_calls.len(), 1);
        assert_eq!(in_calls[0].caller.as_ref().unwrap().id, method_id);

        let members = reader.type_members("Outer", Some(outer_id), LanguageId::Rust, 10).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].name, "method");

        // `type_relations_from` returns both direct (source_sym_id = outer_id) and out-of-line (NULL) rows,
        // and skips the unknown relation_kind=250 row.
        let rels_from = reader.type_relations_from("Outer", Some(outer_id), LanguageId::Rust, 10).unwrap();
        let targets: Vec<&str> = rels_from.iter().map(|r| r.target_type.as_str()).collect();
        assert_eq!(targets, vec!["Display", "Inner"]);

        let rels_to = reader.type_relations_to("Display", LanguageId::Rust, 10).unwrap();
        assert_eq!(rels_to.len(), 1);
        assert_eq!(rels_to[0].source_type, "Outer");
    }

    #[test]
    fn reader_pool_blocks_when_saturated_and_read_only_refuses_reset_and_writer_cancels() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in(dir.path(), 1).unwrap();
        let ro = Store::open_in(dir.path(), 1).unwrap();
        assert!(ro.read_only);
        assert!(ro.reset_corrupt().is_err(), "read-only store must refuse reset_corrupt");

        // Pre-cancelled writer aborts cleanly.
        let cancel = Arc::new(AtomicBool::new(true));
        let mut w = store.writer_cancellable(cancel).unwrap();
        assert!(w.write_batch(&[file("a.rs", vec![sym("f", 0, None)])]).is_err());
        drop(w);

        // Pool saturation: max=1 blocks second borrower until first drops.
        let pool = store.readers();
        let first = pool.get().unwrap().unwrap();
        let pool2 = pool.clone();
        let acquired = Arc::new(AtomicBool::new(false));
        let acquired2 = acquired.clone();
        let t = std::thread::spawn(move || {
            let _conn = pool2.get().unwrap().unwrap();
            acquired2.store(true, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(30));
        assert!(!acquired.load(Ordering::SeqCst), "second reader must wait while max=1 pool is saturated");
        drop(first);
        t.join().unwrap();
        assert!(acquired.load(Ordering::SeqCst));
    }
}

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, AppEvent, Focus, Level, Tab};
use crate::git::{self, BlameLine, CommitInfo};

/// Visible-line `git blame` gutter state for the active buffer.
#[derive(Default)]
pub struct BlameState {
    pub enabled: bool,
    pub path: Option<PathBuf>,
    pub rev: u64,
    pub lines: HashMap<usize, BlameLine>,
    /// Inclusive 0-based range currently being fetched.
    pub pending: Option<(usize, usize)>,
    pub busy: bool,
    pub req: u64,
    pub error: Option<String>,
    pub now_secs: i64,
    pub(super) cancel: Option<Arc<AtomicBool>>,
}

impl BlameState {
    pub(super) fn clear_cache(&mut self) {
        if let Some(c) = self.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        self.lines.clear();
        self.pending = None;
        self.busy = false;
        self.error = None;
    }
}

/// Transient `[Commit]` drawer tab state (`gB`).
#[derive(Default)]
pub struct CommitView {
    pub open: bool,
    pub title: String,
    pub lines: Vec<String>,
    pub truncated: bool,
    pub scroll: usize,
    pub busy: bool,
    pub req: u64,
    pub error: Option<String>,
    pub(super) cancel: Option<Arc<AtomicBool>>,
}

impl App {
    pub(super) fn toggle_blame(&mut self) {
        self.blame.enabled = !self.blame.enabled;
        if self.blame.enabled {
            self.blame.error = None;
            self.blame.now_secs = git::now_unix_secs();
            self.sync_blame_viewport();
        } else {
            self.blame.clear_cache();
        }
        self.dirty = true;
    }

    /// Requests `git blame -L` off the UI thread whenever the blame gutter is on and any
    /// visible line in the current buffer is not yet cached.
    pub(crate) fn sync_blame_viewport(&mut self) {
        if !self.blame.enabled {
            return;
        }
        let Some(buf) = self.code.buf.clone() else { return };
        if buf.binary || buf.too_large || buf.line_count() == 0 {
            return;
        }
        if self.blame.path.as_ref() != Some(&buf.path) || self.blame.rev != buf.rev {
            self.blame.clear_cache();
            self.blame.path = Some(buf.path.clone());
            self.blame.rev = buf.rev;
        }
        if self.blame.error.is_some() {
            return;
        }
        let last = buf.line_count().saturating_sub(1);
        let rows = self.code.rows.max(30);
        let vis_start = self.code.top.min(last);
        let vis_end = (vis_start + rows).min(last);
        let all_cached = (vis_start..=vis_end).all(|l| self.blame.lines.contains_key(&l));
        if all_cached {
            return;
        }
        if let Some((ps, pe)) = self.blame.pending
            && self.blame.busy
            && ps <= vis_start
            && vis_end <= pe
        {
            return;
        }
        let fetch_start = vis_start.saturating_sub(10);
        let fetch_end = (vis_end + 20).min(last);
        if let Some(c) = self.blame.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.blame.cancel = Some(cancel.clone());
        let req = self.next_req();
        self.blame.req = req;
        self.blame.busy = true;
        self.blame.pending = Some((fetch_start, fetch_end));
        let root = self.root.clone();
        let rel = self.rel(&buf.path);
        let path = buf.path.clone();
        let rev = buf.rev;
        let tx = self.tx.clone();
        self.pool.spawn(move || {
            let result = git::blame_range(&root, &rel, fetch_start, fetch_end, &cancel);
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(AppEvent::BlameLoaded { req, path, rev, result });
            }
        });
    }

    pub(super) fn handle_blame_loaded(
        &mut self,
        req: u64,
        path: PathBuf,
        rev: u64,
        result: Result<Vec<(usize, BlameLine)>, String>,
    ) {
        if req != self.blame.req
            || !self.blame.enabled
            || self.blame.path.as_ref() != Some(&path)
            || self.blame.rev != rev
        {
            return;
        }
        let fetched_range = self.blame.pending.take();
        self.blame.busy = false;
        self.blame.now_secs = git::now_unix_secs();
        match result {
            Ok(entries) => {
                for (line, info) in entries {
                    self.blame.lines.insert(line, info);
                }
                // Guard against retry livelocks if `git blame` returned fewer lines than
                // requested (for example, a file that shrank on disk before reload).
                if let Some((start, end)) = fetched_range
                    && let Some(buf) = &self.code.buf
                {
                    let last = buf.line_count().saturating_sub(1);
                    let check_end = end.min(last);
                    if start <= check_end && !(start..=check_end).all(|l| self.blame.lines.contains_key(&l)) {
                        self.blame.error = Some("blame incomplete (file changed on disk — :reload)".into());
                    }
                }
            }
            Err(e) => {
                self.blame.error = Some(e.clone());
                self.toast(Level::Warn, format!("git blame: {e}"));
            }
        }
        self.dirty = true;
    }

    /// `gB`: opens the transient `[Commit]` drawer tab showing `git show` for the cursor line.
    pub(super) fn show_commit_for_cursor(&mut self) {
        let Some(buf) = self.code.buf.clone() else {
            return self.toast(Level::Info, "no file open".into());
        };
        let line = self.code.cur.line;
        let cached_sha = if self.blame.path.as_ref() == Some(&buf.path) && self.blame.rev == buf.rev {
            self.blame.lines.get(&line).map(|b| b.sha.clone())
        } else {
            None
        };
        if let Some(c) = self.drawer.commit.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let req = self.next_req();
        self.drawer.commit = CommitView {
            open: true,
            title: format!("{}:{}", self.rel(&buf.path), line + 1),
            lines: Vec::new(),
            truncated: false,
            scroll: 0,
            busy: true,
            req,
            error: None,
            cancel: Some(cancel.clone()),
        };
        self.drawer.tab = Some(Tab::Commit);
        self.layout.drawer = true;
        self.focus = Focus::Drawer;
        let root = self.root.clone();
        let rel = self.rel(&buf.path);
        let tx = self.tx.clone();
        self.pool.spawn(move || {
            let result = match cached_sha {
                Some(sha) => git::show_commit(&root, &sha, &cancel),
                None => match git::blame_range(&root, &rel, line, line, &cancel) {
                    Ok(entries) => match entries.into_iter().next() {
                        Some((_, b)) => git::show_commit(&root, &b.sha, &cancel),
                        None => Err("no blame information for this line".into()),
                    },
                    Err(e) => Err(e),
                },
            };
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(AppEvent::CommitLoaded { req, result });
            }
        });
        self.dirty = true;
    }

    pub(super) fn handle_commit_loaded(&mut self, req: u64, result: Result<CommitInfo, String>) {
        if self.drawer.commit.req != req {
            return;
        }
        self.drawer.commit.busy = false;
        match result {
            Ok(info) => {
                self.drawer.commit.title = format!("commit {}", info.sha);
                self.drawer.commit.lines = info.lines;
                self.drawer.commit.truncated = info.truncated;
                self.drawer.commit.scroll = 0;
            }
            Err(e) => {
                self.drawer.commit.error = Some(e);
            }
        }
        self.dirty = true;
    }

    pub(super) fn commit_key(&mut self, key: KeyEvent, page: usize) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let max_scroll = self.drawer.commit.lines.len().saturating_sub(1);
        let c = &mut self.drawer.commit;
        match (key.code, ctrl) {
            (KeyCode::Char('j') | KeyCode::Down, false) => c.scroll = (c.scroll + 1).min(max_scroll),
            (KeyCode::Char('k') | KeyCode::Up, false) => c.scroll = c.scroll.saturating_sub(1),
            (KeyCode::Char('d'), true) => c.scroll = (c.scroll + page.max(1) / 2).min(max_scroll),
            (KeyCode::Char('u'), true) => c.scroll = c.scroll.saturating_sub(page.max(1) / 2),
            (KeyCode::Char('g'), false) => c.scroll = 0,
            (KeyCode::Char('G'), false) => c.scroll = max_scroll,
            (KeyCode::Char('['), false) => self.switch_drawer_tab(-1),
            (KeyCode::Char(']'), false) => self.switch_drawer_tab(1),
            (KeyCode::Esc, false) => self.focus = Focus::Code,
            (KeyCode::Char('q'), false) => {
                self.drawer.commit.open = false;
                self.layout.drawer = false;
                self.cancel_lsp_refs();
                self.drawer.tab = Some(Tab::References);
                self.focus = Focus::Code;
            }
            _ => return false,
        }
        self.dirty = true;
        true
    }
}

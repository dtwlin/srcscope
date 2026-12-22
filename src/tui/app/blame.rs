use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, AppEvent, Focus, Level, Tab};
use crate::git::{self, BlameLine, CommitInfo};
use crate::text;
use crate::tui::view::{self, Cursor};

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
    /// Leading diff-marker width in bytes (`+`, `-`, ` `) for each line in `lines`.
    /// `0` for commit metadata, `--stat`, file headers (`diff `, `--- `, `+++ `), hunk headers
    /// (`@@ ... @@`), and `\ No newline...`; `1` for unified diff hunk lines; `2+` for combined
    /// merge-commit hunk lines (`@@@ ... @@@`).
    pub hunk_prefix: Vec<u8>,
    pub truncated: bool,
    pub scroll: usize,
    pub left: usize,
    /// Height of the visible commit rows area from the most recent draw.
    pub rows: usize,
    /// Active mouse drag selection `(anchor, head)` as raw byte offsets inside `lines`.
    pub selection: Option<(Cursor, Cursor)>,
    /// Whether diff selections include leading `+`/`-`/` ` markers on hunk lines.
    /// Defaults to `false` (exclude markers so copied code pastes cleanly).
    pub include_diff_markers: bool,
    pub busy: bool,
    pub req: u64,
    pub error: Option<String>,
    pub(super) cancel: Option<Arc<AtomicBool>>,
}

impl CommitView {
    /// Computes the per-line leading diff-marker width (`0` outside hunks, `1` inside unified
    /// diff hunks, `N` inside combined `(N+1)`-`@` merge hunks).
    pub fn compute_hunk_prefixes(lines: &[String]) -> Vec<u8> {
        let mut out = Vec::with_capacity(lines.len());
        let mut cur_prefix: u8 = 0;
        for line in lines {
            if line.starts_with("diff ") || line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
                cur_prefix = 0;
                out.push(0);
            } else if let Some(width) = hunk_header_marker_width(line) {
                cur_prefix = width;
                out.push(0);
            } else if cur_prefix > 0 {
                let p = cur_prefix as usize;
                if line.starts_with('\\') || line.is_empty() {
                    // `\ No newline at end of file` and empty context lines keep the hunk open.
                    out.push(0);
                } else if line.len() >= p && line.as_bytes()[..p].iter().all(|b| matches!(b, b'+' | b'-' | b' ')) {
                    out.push(cur_prefix);
                } else {
                    cur_prefix = 0;
                    out.push(0);
                }
            } else {
                out.push(0);
            }
        }
        out
    }

    /// Leading diff-marker bytes excluded from selection/copy on `line_idx` under the current
    /// `include_diff_markers` setting. Always a valid ASCII/UTF-8 boundary `<= line.len()`.
    pub fn marker_prefix(&self, line_idx: usize) -> usize {
        if self.include_diff_markers {
            return 0;
        }
        let raw = usize::from(self.hunk_prefix.get(line_idx).copied().unwrap_or(0));
        self.lines.get(line_idx).map_or(0, |s| raw.min(s.len()))
    }

    /// Clamps `c` to a valid character start within `self.lines`, or `None` if empty.
    pub fn clamp_cursor(&self, c: Cursor) -> Option<Cursor> {
        if self.lines.is_empty() {
            return None;
        }
        let line = c.line.min(self.lines.len() - 1);
        let s = &self.lines[line];
        let col = text::clamp_to_boundary(s, c.col.min(view::last_char_start(s)));
        Some(Cursor::new(line, col))
    }

    /// Returns the selected byte range `[start, end)` inside `self.lines[line_idx]`
    /// (respecting `include_diff_markers`), or `None` if `line_idx` is outside the active
    /// selection. Both rendering and clipboard copy use this exact range so highlighted text
    /// always matches copied text.
    pub fn selection_line_range(&self, line_idx: usize) -> Option<(usize, usize)> {
        let (anchor, head) = self.selection?;
        let a_raw = self.clamp_cursor(anchor)?;
        let b_raw = self.clamp_cursor(head)?;
        let (a, b) = if a_raw <= b_raw { (a_raw, b_raw) } else { (b_raw, a_raw) };
        if line_idx < a.line || line_idx > b.line {
            return None;
        }
        let s = self.lines.get(line_idx)?;
        let prefix = self.marker_prefix(line_idx);
        let start = if line_idx == a.line { text::clamp_to_boundary(s, a.col).max(prefix) } else { prefix };
        let end = if line_idx == b.line {
            let raw_b = text::clamp_to_boundary(s, b.col);
            if a.line == b.line && raw_b < prefix {
                prefix
            } else {
                let bc = raw_b.max(prefix);
                bc + s[bc..].chars().next().map(char::len_utf8).unwrap_or(0)
            }
        } else {
            s.len()
        };
        let start = start.min(s.len());
        let end = end.min(s.len()).max(start);
        Some((start, end))
    }

    /// Extracts the active selection as `(text, line_count)` using [`Self::selection_line_range`].
    pub fn selected_text(&self) -> Option<(String, usize)> {
        let (anchor, head) = self.selection?;
        let a_raw = self.clamp_cursor(anchor)?;
        let b_raw = self.clamp_cursor(head)?;
        let (a, b) = if a_raw <= b_raw { (a_raw, b_raw) } else { (b_raw, a_raw) };
        let mut parts = Vec::with_capacity(b.line - a.line + 1);
        for line_idx in a.line..=b.line {
            let (s, e) = self.selection_line_range(line_idx)?;
            parts.push(&self.lines[line_idx][s..e]);
        }
        let text = parts.join("\n");
        if text.is_empty() && a.line == b.line {
            return None;
        }
        Some((text, b.line - a.line + 1))
    }

    pub fn max_scroll(&self, rows_override: Option<usize>) -> usize {
        let rows = rows_override.unwrap_or(self.rows).max(1);
        self.lines.len().saturating_sub(rows)
    }

    pub fn max_left(&self, tab: usize) -> usize {
        self.lines.iter().map(|l| text::line_width(l, tab)).max().unwrap_or(0).saturating_sub(1)
    }
}

fn hunk_header_marker_width(line: &str) -> Option<u8> {
    let ats = line.bytes().take_while(|&b| b == b'@').count();
    if !(2..=16).contains(&ats) {
        return None;
    }
    let rest = &line[ats..];
    if !rest.starts_with(" -") {
        return None;
    }
    let mut closing = String::with_capacity(ats + 1);
    closing.push(' ');
    for _ in 0..ats {
        closing.push('@');
    }
    rest.contains(&closing).then_some((ats - 1) as u8)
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
        let include_diff_markers = self.drawer.commit.include_diff_markers;
        self.drag = None;
        self.drawer.commit = CommitView {
            open: true,
            title: format!("{}:{}", self.rel(&buf.path), line + 1),
            lines: Vec::new(),
            hunk_prefix: Vec::new(),
            truncated: false,
            scroll: 0,
            left: 0,
            rows: self.drawer.commit.rows,
            selection: None,
            include_diff_markers,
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
                self.drawer.commit.hunk_prefix = CommitView::compute_hunk_prefixes(&info.lines);
                self.drawer.commit.lines = info.lines;
                self.drawer.commit.truncated = info.truncated;
                self.drawer.commit.scroll = 0;
                self.drawer.commit.left = 0;
                self.drawer.commit.selection = None;
            }
            Err(e) => {
                self.drawer.commit.error = Some(e);
            }
        }
        self.dirty = true;
    }

    pub(super) fn scroll_commit_lines(&mut self, delta: isize, rows_override: Option<usize>) {
        let max_scroll = self.drawer.commit.max_scroll(rows_override);
        let cur = self.drawer.commit.scroll.min(max_scroll);
        self.drawer.commit.scroll = if delta >= 0 {
            cur.saturating_add(delta as usize).min(max_scroll)
        } else {
            cur.saturating_sub(delta.unsigned_abs())
        };
    }

    pub(super) fn scroll_commit_cols(&mut self, delta: isize) {
        let max_left = self.drawer.commit.max_left(self.tab_width());
        let cur = self.drawer.commit.left.min(max_left);
        self.drawer.commit.left = if delta >= 0 {
            cur.saturating_add(delta as usize).min(max_left)
        } else {
            cur.saturating_sub(delta.unsigned_abs())
        };
    }

    pub(super) fn commit_yank_selection(&mut self) {
        let Some((text, lines)) = self.drawer.commit.selected_text() else {
            return self.toast(Level::Info, "no selection in commit diff — drag with mouse to select".into());
        };
        let with_markers = self.drawer.commit.include_diff_markers;
        self.drawer.commit.selection = None;
        self.drag = None;
        self.clipboard_request = Some(text);
        let suffix = if with_markers { " (with +/-)" } else { "" };
        self.toast(Level::Info, format!("copied {lines} line(s){suffix}"));
    }

    pub(super) fn commit_clear_selection(&mut self) {
        self.drawer.commit.selection = None;
        self.drag = None;
    }

    pub(super) fn commit_toggle_diff_markers(&mut self) {
        let next = !self.drawer.commit.include_diff_markers;
        // When switching from excluding -> including markers while a multi-line selection
        // starts right at the code start (immediately after +/-), expand the starting edge
        // to column 0 so the first line includes its +/- marker consistently with the rest.
        if next
            && let Some((anchor, head)) = self.drawer.commit.selection
            && let (Some(a_clamped), Some(b_clamped)) =
                (self.drawer.commit.clamp_cursor(anchor), self.drawer.commit.clamp_cursor(head))
            && a_clamped.line != b_clamped.line
        {
            let first_is_anchor = a_clamped <= b_clamped;
            let first = if first_is_anchor { a_clamped } else { b_clamped };
            let prefix = usize::from(self.drawer.commit.hunk_prefix.get(first.line).copied().unwrap_or(0));
            if prefix > 0 && first.col == prefix {
                let expanded = Cursor::new(first.line, 0);
                self.drawer.commit.selection =
                    Some(if first_is_anchor { (expanded, b_clamped) } else { (a_clamped, expanded) });
            }
        }
        self.drawer.commit.include_diff_markers = next;
        let msg = if next { "diff selection: including +/- markers" } else { "diff selection: excluding +/- markers" };
        self.toast(Level::Info, msg.into());
    }

    pub(super) fn commit_key(&mut self, key: KeyEvent, page: usize) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if alt {
            return false;
        }
        let max_scroll = self.drawer.commit.max_scroll(Some(page));
        match (key.code, ctrl) {
            (KeyCode::Char('j') | KeyCode::Down, false) => self.scroll_commit_lines(1, Some(page)),
            (KeyCode::Char('k') | KeyCode::Up, false) => self.scroll_commit_lines(-1, Some(page)),
            (KeyCode::Char('h') | KeyCode::Left, false) => self.scroll_commit_cols(-4),
            (KeyCode::Char('l') | KeyCode::Right, false) => self.scroll_commit_cols(4),
            (KeyCode::Char('0'), false) => self.drawer.commit.left = 0,
            (KeyCode::Char('d'), true) => {
                let step = (page.max(1) / 2).max(1) as isize;
                self.scroll_commit_lines(step, Some(page));
            }
            (KeyCode::Char('u'), true) => {
                let step = (page.max(1) / 2).max(1) as isize;
                self.scroll_commit_lines(-step, Some(page));
            }
            (KeyCode::Char('g'), false) => self.drawer.commit.scroll = 0,
            (KeyCode::Char('G'), false) => self.drawer.commit.scroll = max_scroll,
            (KeyCode::Char('y'), false) => self.commit_yank_selection(),
            (KeyCode::Char('m'), false) => self.commit_toggle_diff_markers(),
            (KeyCode::Char('['), false) => self.switch_drawer_tab(-1),
            (KeyCode::Char(']'), false) => self.switch_drawer_tab(1),
            (KeyCode::Esc, false) => {
                if self.drawer.commit.selection.is_some() {
                    self.commit_clear_selection();
                } else {
                    self.focus = Focus::Code;
                }
            }
            (KeyCode::Char('q'), false) => {
                self.commit_clear_selection();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_commit() -> CommitView {
        let lines: Vec<String> = [
            "commit abcdef123456",
            "Author: Alice <alice@example.com>",
            "",
            "    Fix calculation",
            "    - bullet in commit message",
            "    + another bullet",
            "",
            " main.rs | 4 ++--",
            " 1 file changed, 2 insertions(+), 2 deletions(-)",
            "",
            "diff --git a/main.rs b/main.rs",
            "index 1111111..2222222 100644",
            "--- a/main.rs",
            "+++ b/main.rs",
            "@@ -1,4 +1,6 @@ fn main() {",
            " fn main() {",
            "-    let x = 1;",
            "+    let x = 2;",
            "+",
            "+    let msg = \"漢字\";",
            "     println!(\"{x} {msg}\");",
            "\\ No newline at end of file",
            "+    println!(\"done\");",
            "diff --cc merge.rs",
            "@@@ -1,2 -1,2 +1,3 @@@",
            "++    merged_line();",
            "      context_line();",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let hunk_prefix = CommitView::compute_hunk_prefixes(&lines);
        CommitView { open: true, title: "commit abcdef12".into(), lines, hunk_prefix, ..CommitView::default() }
    }

    #[test]
    fn compute_hunk_prefixes_distinguishes_metadata_unified_and_combined_hunks() {
        let c = sample_commit();
        // Metadata, commit message bullets, --stat, diff/---/+++/@@ headers all have prefix 0.
        for i in 0..=14 {
            assert_eq!(c.hunk_prefix[i], 0, "line {i} ({:?}) should have prefix 0", c.lines[i]);
        }
        // Unified diff hunk lines (context, -, +, blank +, +, context) have prefix 1.
        for i in 15..=20 {
            assert_eq!(c.hunk_prefix[i], 1, "line {i} ({:?}) should have prefix 1", c.lines[i]);
        }
        // `\ No newline at end of file` has prefix 0 but keeps the hunk open for line 22.
        assert_eq!(c.hunk_prefix[21], 0);
        assert_eq!(c.hunk_prefix[22], 1);
        // Combined diff (`@@@`) header resets to 0, then lines have prefix 2.
        assert_eq!(c.hunk_prefix[23], 0);
        assert_eq!(c.hunk_prefix[24], 0);
        assert_eq!(c.hunk_prefix[25], 2);
        assert_eq!(c.hunk_prefix[26], 2);
    }

    #[test]
    fn commit_selection_excludes_or_includes_diff_markers_and_handles_utf8_and_blanks() {
        let mut c = sample_commit();
        assert!(!c.include_diff_markers, "markers must be excluded by default");

        // Multi-line selection across lines 17..=20 (`+    let x = 2;`, `+`, `+    let msg = "漢字";`, `     println!...`),
        // starting at column 0 (`+`) and dragging down to the end of line 20.
        c.selection = Some((Cursor::new(17, 0), Cursor::new(20, 100)));
        assert_eq!(c.selection_line_range(17), Some((1, c.lines[17].len())));
        assert_eq!(c.selection_line_range(18), Some((1, 1)));
        assert_eq!(c.selection_line_range(19), Some((1, c.lines[19].len())));
        assert_eq!(c.selection_line_range(20), Some((1, c.lines[20].len())));
        let (text, count) = c.selected_text().unwrap();
        assert_eq!(count, 4);
        assert_eq!(text, "    let x = 2;\n\n    let msg = \"漢字\";\n    println!(\"{x} {msg}\");");

        // Toggling `include_diff_markers = true` keeps the exact same raw selection and includes +/-/space.
        c.include_diff_markers = true;
        let (raw_text, raw_count) = c.selected_text().unwrap();
        assert_eq!(raw_count, 4);
        assert_eq!(raw_text, "+    let x = 2;\n+\n+    let msg = \"漢字\";\n     println!(\"{x} {msg}\");");

        // Backwards drag on UTF-8 characters stays on valid char boundaries.
        c.include_diff_markers = false;
        let han_pos = c.lines[19].find('漢').unwrap();
        let zi_pos = c.lines[19].find('字').unwrap();
        c.selection = Some((Cursor::new(19, zi_pos + 1), Cursor::new(19, han_pos)));
        assert_eq!(c.selected_text(), Some(("漢字".into(), 1)));

        // Combined merge diff strips 2 marker columns when excluded and keeps them when included.
        c.selection = Some((Cursor::new(25, 0), Cursor::new(26, 100)));
        assert_eq!(c.selected_text(), Some(("    merged_line();\n    context_line();".into(), 2)));
        c.include_diff_markers = true;
        assert_eq!(c.selected_text(), Some(("++    merged_line();\n      context_line();".into(), 2)));

        // Non-hunk commit message lines keep their leading spaces even when diff markers are excluded.
        c.include_diff_markers = false;
        c.selection = Some((Cursor::new(4, 0), Cursor::new(5, 100)));
        assert_eq!(c.selected_text(), Some(("    - bullet in commit message\n    + another bullet".into(), 2)));
    }
}

use std::sync::atomic::Ordering;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, CodeState, Focus, HitTarget, Level, Overlay, PickerKind, Prompt, PromptKind, SideTab};
use crate::nav::buffer::SourceBuffer;
use crate::tui::keys::{Action, Align, Motion, Resolved};
use crate::tui::view::{self, Cursor};

impl App {
    // ----- key dispatch ----------------------------------------------------------------

    pub fn handle_key(&mut self, key: KeyEvent) {
        self.dispatch_key(key);
        self.sync_picker_preview();
        self.sync_blame_viewport();
    }

    fn dispatch_key(&mut self, key: KeyEvent) {
        self.dirty = true;
        if self.prompt.is_some() {
            return self.prompt_key(key);
        }
        match &self.overlay {
            Some(Overlay::Picker(_)) => return self.picker_key(key),
            Some(Overlay::Help { .. }) => return self.help_key(key),
            Some(Overlay::LspStatus { .. }) => return self.lsp_status_key(key),
            Some(Overlay::ConfirmExport(_)) => return self.confirm_export_key(key),
            Some(Overlay::ModelPicker(_)) => return self.model_picker_key(key),
            Some(Overlay::ConfirmAiSend(_)) => return self.confirm_ai_key(key),
            Some(Overlay::Settings(_)) => return self.settings_key(key),
            Some(Overlay::GraphCanvas(_)) => return self.graph_canvas_key(key),
            Some(Overlay::ContextMenu(_)) => return self.context_menu_key(key),
            Some(Overlay::Hover(h)) if h.focused => return self.hover_key(key),
            Some(Overlay::Hover(_)) => {
                let is_k = key.code == KeyCode::Char('K') && self.keys.is_idle();
                if !is_k {
                    self.overlay = None;
                }
                if key.code == KeyCode::Esc {
                    return;
                }
            }
            None => {}
        }
        if self.keys.is_idle() {
            if self.code.visual.is_some() && self.focus == Focus::Code && key.code == KeyCode::Char('y') {
                return self.do_action(Action::Yank, None);
            }
            let handled = match self.focus {
                Focus::Drawer if self.layout.drawer => self.drawer_key(key),
                Focus::Sidebar if self.layout.sidebar => self.sidebar_key(key),
                Focus::Ai if self.layout.ai => self.ai_panel_key(key),
                _ => false,
            };
            if handled {
                return;
            }
        }
        match self.keys.feed(&key) {
            Resolved::Pending => {}
            Resolved::Unknown(seq) => self.toast(Level::Info, format!("no binding for {seq} — press F1 for help")),
            Resolved::Action(a, count) => {
                if self.focus != Focus::Code && is_code_action(&a) {
                    self.focus = Focus::Code;
                    self.ai.input_focused = false;
                }
                self.do_action(a, count);
            }
        }
    }

    pub(super) fn do_action(&mut self, action: Action, count: Option<usize>) {
        let n = count.unwrap_or(1);
        if self.is_markdown_preview()
            && matches!(
                action,
                Action::Align(_)
                    | Action::Definition
                    | Action::Declaration
                    | Action::TypeDefinition
                    | Action::Implementation
                    | Action::References
                    | Action::Hover
                    | Action::SearchWord(_)
                    | Action::CallGraph
                    | Action::EntryPath
                    | Action::UmlSymbol
                    | Action::ShowCommit
                    | Action::AiExplain
                    | Action::Visual(_)
                    | Action::ToggleBlame
                    | Action::YankLine
                    | Action::Yank
            )
        {
            if !matches!(action, Action::Align(_)) {
                self.toast(Level::Info, "switch to raw view (Space M) for this action".into());
            }
            return;
        }
        match action {
            Action::Move(m) => {
                self.cancel_cursor_lsp_requests();
                self.motion(m, count);
            }
            Action::Align(a) => {
                let rows = self.code.rows.max(1);
                let line = self.code.cur.line;
                self.code.top = match a {
                    Align::Center => line.saturating_sub(rows / 2),
                    Align::Top => line,
                    Align::Bottom => line.saturating_sub(rows.saturating_sub(1)),
                };
            }
            Action::Definition => self.goto_definition(false),
            Action::Declaration => self.goto_definition(true),
            Action::TypeDefinition => self.goto_type_definition(),
            Action::Implementation => self.goto_implementations(),
            Action::Alternates => self.show_alternates(),
            Action::OpenReference => {
                if self.is_markdown_preview() {
                    self.open_picker(PickerKind::MarkdownLinks);
                } else {
                    self.open_reference();
                }
            }
            Action::ToggleHeader => self.toggle_header(),
            Action::References => self.find_references(),
            Action::CallGraph => self.open_call_graph(None),
            Action::EntryPath => self.open_entry_path(),
            Action::UmlSymbol => self.open_uml_symbol(),
            Action::UmlFile => self.open_uml_file(),
            Action::GraphCanvas => self.open_graph_canvas(),
            Action::OpenSettings => self.open_settings(),
            Action::ToggleBlame => self.toggle_blame(),
            Action::ShowCommit => self.show_commit_for_cursor(),
            Action::TrustWorkspace => self.cmd_trust(""),
            Action::LspStatus => self.open_lsp_status(),
            Action::Hover => self.hover(),
            Action::JumpBack => {
                if let Some(cur) = self.current_location() {
                    match self.jumps.back(cur) {
                        Some(loc) => self.goto_location(&loc),
                        None => self.toast(Level::Info, "at the oldest jump".into()),
                    }
                }
            }
            Action::JumpForward => match self.jumps.forward() {
                Some(loc) => self.goto_location(&loc),
                None => self.toast(Level::Info, "at the newest jump".into()),
            },
            Action::SetMark(c) => {
                if let Some(loc) = self.current_location() {
                    self.marks.insert(c, loc);
                    self.toast(Level::Info, format!("bookmark '{c}' set"));
                }
            }
            Action::GotoMark(c) => match self.marks.get(&c).cloned() {
                Some(loc) => {
                    self.record_jump();
                    self.goto_location(&loc);
                    self.center_if_offscreen();
                }
                None => self.toast(Level::Warn, format!("bookmark '{c}' is not set")),
            },
            Action::NextHit => self.step_hit(1),
            Action::PrevHit => self.step_hit(-1),
            Action::SearchPrompt(fwd) => {
                self.cancel_cursor_lsp_requests();
                self.prompt = Some(Prompt::new(PromptKind::Search(fwd)));
            }
            Action::SearchNext => self.search_step(true, n),
            Action::SearchPrev => self.search_step(false, n),
            Action::SearchWord(fwd) => self.search_word(fwd),
            Action::FindFile => {
                self.cancel_cursor_lsp_requests();
                self.open_picker(PickerKind::Files);
            }
            Action::FindSymbol => {
                self.cancel_cursor_lsp_requests();
                self.open_picker(PickerKind::Symbols);
            }
            Action::FindOutline => {
                self.cancel_cursor_lsp_requests();
                self.open_picker(PickerKind::Outline);
            }
            Action::EntryPoints => {
                self.cancel_cursor_lsp_requests();
                self.open_entries_picker(false);
            }
            Action::ThemePicker => {
                self.cancel_cursor_lsp_requests();
                self.open_picker(PickerKind::Themes);
            }
            Action::AiExplain => self.ai_explain(),
            Action::AiExplainFile => self.ai_explain_file(),
            Action::AiAsk => self.ai_open_question_input(),
            Action::AiModelPicker => self.open_model_picker(false),
            Action::AiTogglePanel => self.toggle_ai_panel(),
            Action::GrepPrompt => {
                self.cancel_cursor_lsp_requests();
                self.prompt = Some(Prompt::new(PromptKind::Grep));
            }
            Action::Visual(linewise) => {
                self.code.visual = match self.code.visual {
                    Some((_, lw)) if lw == linewise => None,
                    Some((a, _)) => Some((a, linewise)),
                    None => Some((self.code.cur, linewise)),
                }
            }
            Action::YankLine => self.yank_lines(n),
            Action::Yank => self.yank_selection(),
            Action::FocusPane(p) => self.focus_pane(p),
            Action::FocusDir(d) => self.focus_dir(d),
            Action::FocusCycle => self.focus_cycle(),
            Action::Zoom => {
                self.cancel_cursor_lsp_requests();
                self.layout.zoom = !self.layout.zoom;
            }
            Action::Resize(c) => match c {
                '<' if self.focus == Focus::Ai => self.layout.ai_width = self.layout.ai_width.saturating_sub(4).max(36),
                '>' if self.focus == Focus::Ai => self.layout.ai_width = (self.layout.ai_width + 4).min(100),
                '<' => self.layout.sidebar_width = self.layout.sidebar_width.saturating_sub(4).max(16),
                '>' => self.layout.sidebar_width = (self.layout.sidebar_width + 4).min(80),
                '+' => self.layout.drawer_height = (self.layout.drawer_height + 2).min(60),
                _ => self.layout.drawer_height = self.layout.drawer_height.saturating_sub(2).max(5),
            },
            Action::ToggleFiles => self.toggle_sidebar(SideTab::Files),
            Action::ToggleOutline => self.toggle_sidebar(SideTab::Outline),
            Action::TogglePreview => {
                self.layout.preview = !self.layout.preview;
                if self.layout.preview {
                    self.preview.key = None;
                    self.preview.error = None;
                    self.update_preview();
                } else {
                    self.cancel_lsp_preview();
                }
            }
            Action::ToggleMarkdownPreview => self.toggle_markdown_preview(None),
            Action::Edit => self.request_editor(),
            Action::Command => {
                self.cancel_cursor_lsp_requests();
                self.prompt = Some(Prompt::new(PromptKind::Command));
            }
            Action::OpenMenu => {
                self.open_bar_menu(super::MenuBarItem::File, None);
            }
            Action::Help => {
                self.cancel_cursor_lsp_requests();
                self.overlay = Some(Overlay::Help { scroll: 0 });
            }
            Action::Quit => self.quit = true,
            Action::CloseOrHint => {
                if self.layout.drawer && self.close_drawer(false) {
                    // Closed or returned to pinned Call Graph tab.
                } else if self.layout.preview {
                    self.layout.preview = false;
                    self.cancel_lsp_preview();
                } else if self.layout.ai {
                    self.close_ai_panel();
                } else if self.layout.drawer && self.drawer.call_graph.pinned {
                    self.toast(Level::Info, "call graph is pinned — press p in the drawer to unpin".into());
                } else {
                    self.toast(Level::Info, "read-only viewer: press :q or ZQ to quit".into());
                }
            }
            Action::Escape => {
                if self.code.visual.is_some() {
                    self.code.visual = None;
                } else if self.search.as_ref().is_some_and(|s| s.show) {
                    if let Some(s) = &mut self.search {
                        s.show = false;
                    }
                } else if self.ai.busy {
                    self.ai_cancel();
                    self.toast(Level::Info, "AI request cancelled".into());
                } else {
                    self.focus = Focus::Code;
                }
            }
            Action::Cancel => {
                self.cancel_jobs();
                self.code.visual = None;
                self.commit_clear_selection();
                self.focus = Focus::Code;
            }
        }
        self.preview_touch();
    }

    fn cancel_jobs(&mut self) {
        for c in [
            self.fuzzy_cancel.take(),
            self.search_cancel.take(),
            self.blame.cancel.take(),
            self.drawer.commit.cancel.take(),
            self.drawer.call_graph.cancel.take(),
            self.drawer.uml.cancel.take(),
        ]
        .into_iter()
        .flatten()
        {
            c.store(true, Ordering::Relaxed);
        }
        self.drawer.refs.busy = false;
        self.drawer.grep.busy = false;
        let _ = self.reserve_call_graph_owner();
        self.drawer.uml.owner_token = self.drawer.uml.owner_token.wrapping_add(1);
        self.drawer.uml.pending = None;
        self.drawer.uml.busy = false;
        self.drawer.commit.busy = false;
        self.blame.busy = false;
        self.blame.pending = None;
        self.blame.enabled = false;
        self.blame.clear_cache();
        self.cancel_entries();
        self.cancel_lsp_requests();
        self.ai_cancel();
    }

    // ----- motions ---------------------------------------------------------------------

    fn motion(&mut self, m: Motion, count: Option<usize>) {
        let Some(buf) = self.code.buf.clone() else { return };
        if self.is_markdown_preview() {
            self.motion_markdown_preview(&buf, m, count);
            return;
        }
        let n = count.unwrap_or(1);
        let tab = self.tab_width();
        let c = self.code.cur;
        let rows = self.code.rows.max(1);
        let mut keep_x = None;
        let want_x = |code: &CodeState| code.want_x.unwrap_or_else(|| buf.display_col(c.line, c.col, tab));
        let new = match m {
            Motion::Left => view::left(&buf, c, n),
            Motion::Right => view::right(&buf, c, n),
            Motion::Up => {
                let wx = want_x(&self.code);
                keep_x = Some(wx);
                view::vertical(&buf, c, -(n as isize), wx, tab)
            }
            Motion::Down => {
                let wx = want_x(&self.code);
                keep_x = Some(wx);
                view::vertical(&buf, c, n as isize, wx, tab)
            }
            Motion::WordFwd(big) => repeat_until_fixed(c, n, |c| view::word_fwd(&buf, c, big)),
            Motion::WordBack(big) => repeat_until_fixed(c, n, |c| view::word_back(&buf, c, big)),
            Motion::WordEnd(big) => repeat_until_fixed(c, n, |c| view::word_end(&buf, c, big)),
            Motion::LineStart => Cursor::new(c.line, 0),
            Motion::FirstNonBlank => Cursor::new(c.line, view::first_non_blank(&buf, c.line)),
            Motion::LineEnd => {
                let line = (c.line + n - 1).min(buf.line_count() - 1);
                Cursor::new(line, view::line_end(&buf, line))
            }
            Motion::Top | Motion::Bottom => {
                let line = match (m, count) {
                    (_, Some(l)) => l.saturating_sub(1),
                    (Motion::Top, None) => 0,
                    _ => buf.line_count() - 1,
                };
                self.record_jump();
                Cursor::new(line, view::first_non_blank(&buf, line.min(buf.line_count() - 1)))
            }
            Motion::MatchBracket => match view::match_bracket(&buf, c) {
                Some(p) => p,
                None => c,
            },
            Motion::PrevSymbol | Motion::NextSymbol => {
                // The n-th definition start after (before) the cursor line, clamped to the
                // last (first) one, found by binary search so large counts stay cheap.
                let starts = self.symbol_lines(&buf);
                let line = if m == Motion::NextSymbol {
                    let i = starts.partition_point(|&l| l <= c.line);
                    if i >= starts.len() {
                        c.line
                    } else {
                        starts[i.saturating_add(n.saturating_sub(1)).min(starts.len() - 1)]
                    }
                } else {
                    let i = starts.partition_point(|&l| l < c.line);
                    if i == 0 { c.line } else { starts[i.saturating_sub(n)] }
                };
                Cursor::new(line, view::first_non_blank(&buf, line))
            }
            Motion::PrevParagraph => Cursor::new(repeat_until_fixed(c.line, n, |l| view::paragraph(&buf, l, false)), 0),
            Motion::NextParagraph => Cursor::new(repeat_until_fixed(c.line, n, |l| view::paragraph(&buf, l, true)), 0),
            Motion::HalfDown | Motion::HalfUp | Motion::PageDown | Motion::PageUp => {
                let wx = want_x(&self.code);
                keep_x = Some(wx);
                let amount = match m {
                    Motion::HalfDown | Motion::HalfUp => (rows / 2).max(1),
                    _ => rows.saturating_sub(2).max(1),
                } * n;
                let delta =
                    if matches!(m, Motion::HalfDown | Motion::PageDown) { amount as isize } else { -(amount as isize) };
                let max_top = buf.line_count().saturating_sub(1);
                let top = isize::try_from(self.code.top.min(max_top)).unwrap_or(isize::MAX);
                self.code.top = top.saturating_add(delta).clamp(0, max_top as isize) as usize;
                view::vertical(&buf, c, delta, wx, tab)
            }
        };
        self.code.cur = view::clamp(&buf, new);
        self.code.want_x = keep_x;
    }

    fn symbol_lines(&self, buf: &SourceBuffer) -> Vec<usize> {
        let mut v: Vec<usize> = self
            .syntax_for(buf)
            .map(|s| {
                s.extract
                    .symbols
                    .iter()
                    .filter(|s| s.kind != crate::model::SymbolKind::Field)
                    .map(|s| s.start_line as usize)
                    .collect()
            })
            .unwrap_or_default();
        if v.is_empty() && self.syntax_for(buf).is_none() && crate::tui::markdown::is_markdown_path(&buf.path) {
            v = crate::tui::markdown::extract_headings(buf).into_iter().map(|s| s.start_line as usize).collect();
        }
        v.sort_unstable();
        v.dedup();
        v
    }

    fn motion_markdown_preview(&mut self, buf: &SourceBuffer, m: Motion, count: Option<usize>) {
        if self.code.md_cache.rev() != buf.rev {
            let theme = self.theme.clone();
            let w = self.code.cols.max(8);
            self.code.md_cache.update(buf, w, self.theme_gen, &theme);
        }
        let n = count.unwrap_or(1);
        let rows = self.code.rows.max(1);
        let total = self.code.md_cache.total_lines();
        let max_scroll = total.saturating_sub(rows);
        if matches!(
            m,
            Motion::Down
                | Motion::Up
                | Motion::HalfDown
                | Motion::HalfUp
                | Motion::PageDown
                | Motion::PageUp
                | Motion::NextParagraph
                | Motion::PrevParagraph
        ) && let Some(pending) = self.code.md_pending_line.take()
            && let Some(row) = self.code.md_cache.rendered_row_for_source(pending)
        {
            self.code.md_scroll = row.saturating_sub(rows / 3).min(max_scroll);
        }
        let mut scroll_updated = true;
        match m {
            Motion::Down => self.code.md_scroll = self.code.md_scroll.saturating_add(n).min(max_scroll),
            Motion::Up => self.code.md_scroll = self.code.md_scroll.saturating_sub(n),
            Motion::HalfDown => {
                let step = (rows / 2).max(1).saturating_mul(n);
                self.code.md_scroll = self.code.md_scroll.saturating_add(step).min(max_scroll);
            }
            Motion::HalfUp => {
                let step = (rows / 2).max(1).saturating_mul(n);
                self.code.md_scroll = self.code.md_scroll.saturating_sub(step);
            }
            Motion::PageDown => {
                let step = rows.saturating_sub(2).max(1).saturating_mul(n);
                self.code.md_scroll = self.code.md_scroll.saturating_add(step).min(max_scroll);
            }
            Motion::PageUp => {
                let step = rows.saturating_sub(2).max(1).saturating_mul(n);
                self.code.md_scroll = self.code.md_scroll.saturating_sub(step);
            }
            Motion::Top | Motion::Bottom => {
                self.record_jump();
                if let Some(l) = count {
                    let target = l.saturating_sub(1).min(buf.line_count().saturating_sub(1));
                    self.code.cur = Cursor::new(target, 0);
                    self.code.md_pending_line = Some(target);
                    scroll_updated = false;
                } else if m == Motion::Top {
                    self.code.md_scroll = 0;
                } else {
                    self.code.md_scroll = max_scroll;
                }
            }
            Motion::PrevSymbol | Motion::NextSymbol => {
                let starts = self.symbol_lines(buf);
                let cur_line = self.code.cur.line;
                let line = if m == Motion::NextSymbol {
                    let i = starts.partition_point(|&l| l <= cur_line);
                    if i >= starts.len() {
                        cur_line
                    } else {
                        starts[i.saturating_add(n.saturating_sub(1)).min(starts.len() - 1)]
                    }
                } else {
                    let i = starts.partition_point(|&l| l < cur_line);
                    if i == 0 { cur_line } else { starts[i.saturating_sub(n)] }
                };
                if line != cur_line {
                    self.record_jump();
                    self.code.cur = Cursor::new(line, 0);
                    self.code.md_pending_line = Some(line);
                }
                scroll_updated = false;
            }
            Motion::NextParagraph => {
                let lines = self.code.md_cache.lines();
                let mut pos = self.code.md_scroll;
                for _ in 0..n {
                    while pos < max_scroll && lines.get(pos).is_some_and(|l| !l.spans.is_empty()) {
                        pos += 1;
                    }
                    while pos < max_scroll && lines.get(pos).is_some_and(|l| l.spans.is_empty()) {
                        pos += 1;
                    }
                }
                self.code.md_scroll = pos.min(max_scroll);
            }
            Motion::PrevParagraph => {
                let lines = self.code.md_cache.lines();
                let mut pos = self.code.md_scroll;
                for _ in 0..n {
                    pos = pos.saturating_sub(1);
                    while pos > 0 && lines.get(pos).is_some_and(|l| l.spans.is_empty()) {
                        pos -= 1;
                    }
                    while pos > 0 && lines.get(pos.saturating_sub(1)).is_some_and(|l| !l.spans.is_empty()) {
                        pos -= 1;
                    }
                }
                self.code.md_scroll = pos;
            }
            Motion::Left
            | Motion::Right
            | Motion::WordFwd(_)
            | Motion::WordBack(_)
            | Motion::WordEnd(_)
            | Motion::LineStart
            | Motion::FirstNonBlank
            | Motion::LineEnd
            | Motion::MatchBracket => {
                scroll_updated = false;
            }
        }
        if scroll_updated {
            self.code.md_pending_line = None;
            let src =
                self.code.md_cache.source_line_for_row(self.code.md_scroll).min(buf.line_count().saturating_sub(1));
            self.code.cur = Cursor::new(src, 0);
        }
    }

    /// Keeps the cursor inside the viewport (called before drawing).
    pub fn scroll_to_cursor(&mut self, rows: usize, cols: usize) {
        self.code.rows = rows;
        self.code.cols = cols;
        let Some(buf) = &self.code.buf else { return };
        let line = self.code.cur.line;
        let rows = rows.max(1);
        let max_top = buf.line_count().saturating_sub(1);
        self.code.top = self.code.top.min(max_top);
        if line < self.code.top {
            self.code.top = line;
        } else if line >= self.code.top + rows {
            self.code.top = line + 1 - rows;
        }
        let x = buf.display_col(line, self.code.cur.col, self.tab_width());
        let cols = cols.max(1);
        if x < self.code.left {
            self.code.left = x.saturating_sub(4);
        } else if x >= self.code.left + cols {
            self.code.left = x + 8 - cols.min(x + 8);
        }
    }

    // ----- yank --------------------------------------------------------------------------

    fn yank_lines(&mut self, n: usize) {
        let Some(buf) = self.code.buf.clone() else { return };
        let start = self.code.cur.line.min(buf.line_count().saturating_sub(1));
        let end = start.saturating_add(n).min(buf.line_count());
        let text: Vec<&str> = (start..end).map(|l| buf.line(l)).collect();
        self.copy_text(text.join("\n") + "\n", end.saturating_sub(start));
    }

    fn yank_selection(&mut self) {
        let (Some(buf), Some((anchor, linewise))) = (self.code.buf.clone(), self.code.visual) else { return };
        let anchor = view::clamp(&buf, anchor);
        let cur = view::clamp(&buf, self.code.cur);
        let (a, b) = if anchor <= cur { (anchor, cur) } else { (cur, anchor) };
        let text = if linewise {
            (a.line..=b.line).map(|l| buf.line(l)).collect::<Vec<_>>().join("\n") + "\n"
        } else {
            let start = buf.line_start(a.line) + a.col;
            let end_line = buf.line(b.line);
            let end_col = b.col + end_line[b.col..].chars().next().map(char::len_utf8).unwrap_or(0);
            let end = (buf.line_start(b.line) + end_col).min(buf.text.len()).max(start);
            buf.text[start..end].to_string()
        };
        self.code.visual = None;
        self.drag = None;
        self.code.cur = a;
        self.copy_text(text, b.line - a.line + 1);
    }

    fn copy_text(&mut self, text: String, lines: usize) {
        self.clipboard_request = Some(text);
        self.toast(Level::Info, format!("copied {lines} line(s)"));
    }

    // ----- panes -------------------------------------------------------------------------

    fn toggle_sidebar(&mut self, tab: SideTab) {
        // Explicit user toggle supersedes any prior auto-collapse done when opening AI.
        self.layout.sidebar_before_ai = None;
        if self.layout.sidebar && self.layout.side_tab == tab {
            self.layout.sidebar = false;
            if self.layout.zoom && self.focus == Focus::Sidebar {
                self.layout.zoom = false;
            }
            if self.focus == Focus::Sidebar {
                self.focus = Focus::Code;
            }
        } else {
            self.layout.sidebar = true;
            self.layout.side_tab = tab;
            if tab == SideTab::Outline {
                self.sync_outline_selection();
            }
        }
    }

    fn focus_pane(&mut self, p: u8) {
        match p {
            1 => {
                self.cancel_cursor_lsp_requests();
                self.layout.sidebar = true;
                self.focus = Focus::Sidebar;
                self.ai.input_focused = false;
            }
            2 => {
                self.focus = Focus::Code;
                self.ai.input_focused = false;
            }
            3 => {
                self.cancel_cursor_lsp_requests();
                self.layout.drawer = true;
                self.focus = Focus::Drawer;
                self.ai.input_focused = false;
            }
            4 => self.open_ai_panel(true),
            _ => {}
        }
    }

    fn focus_dir(&mut self, d: char) {
        let next = match (d, self.focus) {
            ('h', Focus::Code) if self.layout.sidebar => Focus::Sidebar,
            ('l', Focus::Code) if self.layout.ai => Focus::Ai,
            ('h', Focus::Ai) => Focus::Code,
            ('k', Focus::Ai) if self.last_width < super::ai::AI_SIDE_MIN_TOTAL_WIDTH => Focus::Code,
            ('j', Focus::Code) if self.layout.ai && self.last_width < super::ai::AI_SIDE_MIN_TOTAL_WIDTH => Focus::Ai,
            ('l', Focus::Sidebar) => Focus::Code,
            ('j', Focus::Code) if self.layout.drawer => Focus::Drawer,
            ('k', Focus::Drawer) => Focus::Code,
            ('h', Focus::Drawer) if self.layout.sidebar => Focus::Sidebar,
            ('l', Focus::Drawer) if self.layout.ai => Focus::Ai,
            ('l', Focus::Drawer) => Focus::Code,
            (_, f) => f,
        };
        if next != Focus::Code && self.focus == Focus::Code {
            self.cancel_cursor_lsp_requests();
        }
        if next != Focus::Ai {
            self.ai.input_focused = false;
        }
        self.focus = next;
    }

    fn focus_cycle(&mut self) {
        let mut order = Vec::new();
        if self.layout.sidebar {
            order.push(Focus::Sidebar);
        }
        order.push(Focus::Code);
        if self.layout.drawer {
            order.push(Focus::Drawer);
        }
        if self.layout.ai {
            order.push(Focus::Ai);
        }
        let i = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        let next = order[(i + 1) % order.len()];
        if next != Focus::Code && self.focus == Focus::Code {
            self.cancel_cursor_lsp_requests();
        }
        if next != Focus::Ai {
            self.ai.input_focused = false;
        }
        self.focus = next;
    }

    fn help_key(&mut self, key: KeyEvent) {
        let max = self
            .last_frame(|t| match t {
                HitTarget::Help { max_scroll } => Some(max_scroll),
                _ => None,
            })
            .unwrap_or(usize::MAX);
        let Some(Overlay::Help { scroll }) = &mut self.overlay else { return };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let down = |s: usize, n: usize| s.saturating_add(n).min(max);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::F(1) => self.overlay = None,
            KeyCode::Char('j') | KeyCode::Down => *scroll = down(*scroll, 1),
            KeyCode::Char('k') | KeyCode::Up => *scroll = scroll.saturating_sub(1),
            KeyCode::Char('d') if ctrl => *scroll = down(*scroll, 10),
            KeyCode::Char('u') if ctrl => *scroll = scroll.saturating_sub(10),
            KeyCode::PageDown | KeyCode::Char(' ') => *scroll = down(*scroll, 20),
            KeyCode::PageUp => *scroll = scroll.saturating_sub(20),
            KeyCode::Char('g') => *scroll = 0,
            _ => {}
        }
    }

    fn hover_key(&mut self, key: KeyEvent) {
        let max = self
            .last_frame(|t| match t {
                HitTarget::Hover { max_scroll } => Some(max_scroll),
                _ => None,
            })
            .unwrap_or(usize::MAX);
        let Some(Overlay::Hover(h)) = &mut self.overlay else { return };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.overlay = None,
            KeyCode::Char('j') | KeyCode::Down => h.scroll = h.scroll.saturating_add(1).min(max),
            KeyCode::Char('k') | KeyCode::Up => h.scroll = h.scroll.saturating_sub(1),
            KeyCode::Char('d') if ctrl => h.scroll = h.scroll.saturating_add(8).min(max),
            KeyCode::Char('u') if ctrl => h.scroll = h.scroll.saturating_sub(8),
            _ => {}
        }
    }

    /// Looks up what the last frame recorded about a region, such as how far an overlay
    /// can scroll. `None` before that region was first drawn (drawing clamps as well).
    pub(super) fn last_frame<T>(&self, pick: impl Fn(HitTarget) -> Option<T>) -> Option<T> {
        self.hits.iter().rev().find_map(|r| pick(r.target))
    }
}

/// Repeats a motion up to `n` times, stopping as soon as one step reaches a fixed point
/// (prevents huge counts like `999999999e` from rescanning trailing whitespace repeatedly).
fn repeat_until_fixed<T: Copy + PartialEq>(mut v: T, n: usize, mut step: impl FnMut(T) -> T) -> T {
    for _ in 0..n {
        let next = step(v);
        if next == v {
            return next;
        }
        v = next;
    }
    v
}

/// Actions that operate on the code view and therefore move focus there.
pub(super) fn is_code_action(a: &Action) -> bool {
    matches!(
        a,
        Action::Move(_)
            | Action::Align(_)
            | Action::Definition
            | Action::Declaration
            | Action::TypeDefinition
            | Action::Implementation
            | Action::OpenReference
            | Action::ToggleHeader
            | Action::References
            | Action::CallGraph
            | Action::EntryPath
            | Action::UmlSymbol
            | Action::ToggleBlame
            | Action::ToggleMarkdownPreview
            | Action::ShowCommit
            | Action::Hover
            | Action::SearchPrompt(_)
            | Action::SearchNext
            | Action::SearchPrev
            | Action::SearchWord(_)
            | Action::Visual(_)
            | Action::YankLine
    )
}

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, EditorRequest, Level, Overlay, PickerKind, PromptKind, Tab};
use crate::editor;
use crate::index::search::{self, SearchKind};
use crate::text;
use crate::tui::view::{self, Cursor};

impl App {
    // ----- prompt ------------------------------------------------------------------------

    pub(super) fn prompt_key(&mut self, key: KeyEvent) {
        let Some(p) = &mut self.prompt else { return };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                let kind = p.kind;
                self.prompt = None;
                if kind == PromptKind::Filter {
                    self.apply_filter(String::new());
                }
            }
            KeyCode::Left => {
                let cur = text::clamp_to_boundary(&p.text, p.cursor);
                if let Some(c) = p.text[..cur].chars().next_back() {
                    p.cursor = cur - c.len_utf8();
                }
            }
            KeyCode::Right => {
                let cur = text::clamp_to_boundary(&p.text, p.cursor);
                if let Some(c) = p.text[cur..].chars().next() {
                    p.cursor = cur + c.len_utf8();
                }
            }
            KeyCode::Home => p.cursor = 0,
            KeyCode::End => p.cursor = p.text.len(),
            KeyCode::Char('a') if ctrl => p.cursor = 0,
            KeyCode::Char('e') if ctrl => p.cursor = p.text.len(),
            KeyCode::Char('c') if ctrl => self.prompt = None,
            KeyCode::Char('u') if ctrl => {
                p.text.clear();
                p.cursor = 0;
                if p.kind == PromptKind::Filter {
                    self.apply_filter(String::new());
                }
            }
            KeyCode::Backspace => {
                let cur = text::clamp_to_boundary(&p.text, p.cursor);
                if p.text.is_empty() {
                    self.prompt = None;
                } else if cur > 0 {
                    let prev = p.text[..cur].chars().next_back().map(char::len_utf8).unwrap_or(0);
                    p.text.drain(cur - prev..cur);
                    p.cursor = cur - prev;
                    if p.kind == PromptKind::Filter {
                        let t = p.text.clone();
                        self.apply_filter(t);
                    }
                }
            }
            KeyCode::Delete => {
                let cur = text::clamp_to_boundary(&p.text, p.cursor);
                if cur < p.text.len() {
                    let next = p.text[cur..].chars().next().map(char::len_utf8).unwrap_or(0);
                    p.text.drain(cur..cur + next);
                    if p.kind == PromptKind::Filter {
                        let t = p.text.clone();
                        self.apply_filter(t);
                    }
                }
            }
            KeyCode::Enter => {
                let Some(p) = self.prompt.take() else { return };
                match p.kind {
                    PromptKind::Command => self.run_command(p.text.trim()),
                    PromptKind::Search(fwd) => {
                        if !p.text.is_empty() {
                            self.set_search(&p.text, fwd, false);
                        }
                    }
                    PromptKind::Grep => {
                        if !p.text.is_empty() {
                            if let Err(e) = search::build_matcher(&SearchKind::Regex(p.text.clone())) {
                                return self.toast(Level::Error, format!("invalid pattern: {e}"));
                            }
                            self.start_search(Tab::Grep, SearchKind::Regex(p.text));
                        }
                    }
                    PromptKind::Filter => self.apply_filter(p.text),
                    PromptKind::GotoLine => {
                        let raw = p.text.trim();
                        if !raw.is_empty() {
                            match raw.parse::<usize>() {
                                Ok(line) => self.goto_line_1based(line),
                                Err(_) => self.toast(Level::Warn, format!("invalid line number: {raw}")),
                            }
                        }
                    }
                }
            }
            KeyCode::Char(c) if !ctrl => {
                let cur = text::clamp_to_boundary(&p.text, p.cursor);
                p.text.insert(cur, c);
                p.cursor = cur + c.len_utf8();
                if p.kind == PromptKind::Filter {
                    let t = p.text.clone();
                    self.apply_filter(t);
                }
            }
            _ => {}
        }
    }

    fn goto_line_1based(&mut self, line: usize) {
        if let Some(buf) = self.code.buf.clone() {
            self.record_jump();
            let l = line.saturating_sub(1).min(buf.line_count().saturating_sub(1));
            self.code.cur = Cursor::new(l, view::first_non_blank(&buf, l));
            self.focus = super::Focus::Code;
            if self.is_markdown_preview() {
                self.code.md_pending_line = Some(l);
            } else {
                self.center_if_offscreen();
            }
        }
    }

    fn run_command(&mut self, cmd: &str) {
        let (name, arg) = cmd.split_once(' ').map(|(a, b)| (a, b.trim())).unwrap_or((cmd, ""));
        if let Ok(line) = name.parse::<usize>() {
            self.goto_line_1based(line);
            return;
        }
        match name {
            "q" | "q!" | "qa" | "qa!" | "quit" | "x" | "wq" => self.quit = true,
            "e" | "edit" => self.request_editor(),
            "e!" | "reload" => self.reload_active(true),
            "reindex" | "reindex!" => {
                let wipe = name == "reindex!" || arg == "!" || arg == "full";
                self.restart_index(wipe);
            }
            "theme" if arg.is_empty() => self.open_picker(PickerKind::Themes),
            "theme" => self.set_theme(arg),
            "mouse" => self.set_mouse_mode(arg),
            "menubar" => self.set_menu_bar_mode(arg),
            "scrollbars" | "scrollbar" => self.set_scrollbars_mode(arg),
            "markdown" | "md" => self.set_markdown_mode(arg),
            "sticky" => {
                self.cfg.ui.sticky_headers = !self.cfg.ui.sticky_headers;
                let state = if self.cfg.ui.sticky_headers { "on" } else { "off" };
                self.toast(Level::Info, format!("sticky scope headers {state}"));
            }
            "rnu" | "relativenumber" => self.cfg.ui.relative_line_numbers = true,
            "nornu" | "norelativenumber" => self.cfg.ui.relative_line_numbers = false,
            "noh" | "nohlsearch" => {
                if let Some(s) = &mut self.search {
                    s.show = false;
                }
            }
            "h" | "help" => self.overlay = Some(Overlay::Help { scroll: 0 }),
            "trust" => self.cmd_trust(arg),
            "untrust" => self.cmd_untrust(),
            "lsp" => self.cmd_lsp(arg),
            "ai-config" | "settings" | "options" => self.open_settings(),
            "ai-clear" => self.ai_clear_thread(),
            "model" | "ai-model" if arg.is_empty() => self.open_model_picker(false),
            "model" | "ai-model" => self.set_ai_model(arg, true),
            "blame" => self.toggle_blame(),
            "graph" => {
                let dir = match arg.to_ascii_lowercase().as_str() {
                    "" => None,
                    "callers" | "in" => Some(crate::graph::model::CallDir::Callers),
                    "callees" | "out" => Some(crate::graph::model::CallDir::Callees),
                    "both" => Some(crate::graph::model::CallDir::Both),
                    other => {
                        return self
                            .toast(Level::Warn, format!("usage: :graph [callers|callees|both] (got '{other}')"));
                    }
                };
                self.open_call_graph(dir);
            }
            "uml" => match arg.to_ascii_lowercase().as_str() {
                "" => self.open_uml_symbol(),
                "file" => self.open_uml_file(),
                other => self.toast(Level::Warn, format!("usage: :uml [file] (got '{other}')")),
            },
            "export-graph" => self.export_graph_command(arg, false),
            "export-graph!" => self.export_graph_command(arg, true),
            "export-routes" => self.export_routes_command(arg, false),
            "export-routes!" => self.export_routes_command(arg, true),
            "entries" => self.open_entries_picker(arg == "!"),
            "entries!" => self.open_entries_picker(true),
            "entry-pin" => self.entry_pin_current(),
            "entry-unpin" => self.entry_unpin_current(),
            "entry-flow" => self.entry_flow_command(),
            "entry-path" => self.open_entry_path(),
            "graph-pin" => self.toggle_graph_pin(),
            "graph-refresh" => self.refresh_active_graph(),
            "" => {}
            _ => self.toast(Level::Warn, format!("unknown command :{name}")),
        }
    }

    pub(super) fn set_theme(&mut self, name: &str) {
        let (theme, note) = self.resolve_theme(name);
        self.theme = theme;
        self.theme_gen += 1;
        match note {
            Some(n) => self.toast(Level::Warn, n),
            None => self.toast(Level::Info, format!("theme {name} (set [ui] theme in config.toml to keep it)")),
        }
    }

    pub(super) fn request_editor(&mut self) {
        let Some(buf) = self.code.buf.clone() else {
            return self.toast(Level::Info, "no file open".into());
        };
        let line = self.code.cur.line + 1;
        let col = buf.char_col_1based(self.code.cur.line, self.code.cur.col, self.tab_width());
        match editor::build(&self.editor_line, &buf.path, line, col, self.cfg.editor.detached) {
            Ok(cmd) => self.editor_request = Some(EditorRequest { cmd, path: buf.path.clone() }),
            Err(e) => self.toast(Level::Error, format!("editor: {e}")),
        }
    }

    /// Called by the run loop after the external editor exits.
    pub fn after_editor(&mut self, req: &EditorRequest, result: std::io::Result<std::process::ExitStatus>) {
        match result {
            Ok(_) => {
                if self.code.buf.as_ref().is_some_and(|b| b.path == req.path) {
                    self.reload_active(false);
                }
            }
            Err(e) => self.toast(Level::Error, format!("could not run '{}': {e}", req.cmd.program)),
        }
        self.dirty = true;
    }
}

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, Focus, SideTab};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRow {
    pub path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub dir: bool,
    /// For a synthetic "… N more" row.
    pub more: usize,
}

#[derive(Default)]
pub struct FileTree {
    pub rows: Vec<TreeRow>,
    pub sel: usize,
    pub view_top: Option<usize>,
    pub expanded: HashSet<PathBuf>,
}

impl App {
    // ----- file tree / outline -----------------------------------------------------------

    pub fn rebuild_tree(&mut self) {
        let mut rows = Vec::new();
        let mut ignore = TreeIgnore::new(&self.root, &self.cfg.index.exclude);
        list_dir(&self.root, 0, &self.tree.expanded, &mut ignore, &mut rows);
        self.tree.rows = rows;
        self.tree.sel = self.tree.sel.min(self.tree.rows.len().saturating_sub(1));
        self.tree.view_top = None;
    }

    pub(super) fn reveal_in_tree(&mut self, path: &Path) {
        if !self.layout.sidebar {
            return;
        }
        let Ok(rel) = path.strip_prefix(&self.root) else { return };
        let mut changed = false;
        let mut dir = self.root.clone();
        if let Some(parent) = rel.parent() {
            for comp in parent.components() {
                dir = dir.join(comp);
                changed |= self.tree.expanded.insert(dir.clone());
            }
        }
        if changed {
            self.rebuild_tree();
        }
        if let Some(i) = self.tree.rows.iter().position(|r| r.path == path) {
            self.tree.sel = i;
            self.tree.view_top = None;
        }
    }

    pub fn outline(&self) -> Vec<(usize, &crate::model::ExtractedSymbol)> {
        let Some(buf) = &self.code.buf else { return Vec::new() };
        let Some(syn) = self.syntax_for(buf) else { return Vec::new() };
        let syms = &syn.extract.symbols;
        let depth = |mut i: usize| {
            let mut d = 0;
            while let Some(p) = syms[i].parent {
                d += 1;
                i = p as usize;
                if d > 16 || i >= syms.len() {
                    break;
                }
            }
            d
        };
        let mut v: Vec<(usize, &crate::model::ExtractedSymbol)> =
            syms.iter().enumerate().map(|(i, s)| (depth(i), s)).collect();
        v.sort_by_key(|(_, s)| (s.start_line, s.col));
        v
    }

    pub(super) fn sync_outline_selection(&mut self) {
        let line = self.code.cur.line as u32;
        let o = self.outline();
        if let Some(i) = o.iter().rposition(|(_, s)| s.start_line <= line) {
            self.outline_sel = i;
            self.outline_top = None;
        }
    }

    pub(super) fn sidebar_key(&mut self, key: KeyEvent) -> bool {
        let code = key.code;
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        match self.layout.side_tab {
            SideTab::Files => {
                let n = self.tree.rows.len();
                match code {
                    KeyCode::Char('j') | KeyCode::Down => {
                        self.tree.sel = (self.tree.sel + 1).min(n.saturating_sub(1));
                        self.tree.view_top = None;
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        self.tree.sel = self.tree.sel.saturating_sub(1);
                        self.tree.view_top = None;
                    }
                    KeyCode::Char('g') => {
                        self.tree.sel = 0;
                        self.tree.view_top = None;
                    }
                    KeyCode::Char('G') => {
                        self.tree.sel = n.saturating_sub(1);
                        self.tree.view_top = None;
                    }
                    KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => {
                        let Some(row) = self.tree.rows.get(self.tree.sel).cloned() else { return true };
                        if row.more > 0 {
                            return true;
                        }
                        if row.dir {
                            if !self.tree.expanded.insert(row.path.clone()) && code == KeyCode::Enter {
                                self.tree.expanded.remove(&row.path);
                            }
                            self.rebuild_tree();
                        } else {
                            self.open_path(&row.path, None, true);
                            self.focus = Focus::Code;
                        }
                    }
                    KeyCode::Char('h') | KeyCode::Left => {
                        let Some(row) = self.tree.rows.get(self.tree.sel).cloned() else { return true };
                        if row.dir && self.tree.expanded.remove(&row.path) {
                            self.rebuild_tree();
                        } else if let Some(parent) = row.path.parent()
                            && let Some(i) = self.tree.rows.iter().position(|r| r.path == parent)
                        {
                            self.tree.sel = i;
                            self.tree.view_top = None;
                        }
                    }
                    KeyCode::Tab => {
                        self.layout.side_tab = SideTab::Outline;
                        self.sync_outline_selection();
                    }
                    KeyCode::Esc => self.focus = Focus::Code,
                    KeyCode::Char('q') => {
                        self.layout.sidebar = false;
                        self.focus = Focus::Code;
                    }
                    _ => return false,
                }
            }
            SideTab::Outline => {
                let n = self.outline().len();
                match code {
                    KeyCode::Char('j') | KeyCode::Down => {
                        self.outline_sel = (self.outline_sel + 1).min(n.saturating_sub(1));
                        self.outline_top = None;
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        self.outline_sel = self.outline_sel.saturating_sub(1);
                        self.outline_top = None;
                    }
                    KeyCode::Char('g') => {
                        self.outline_sel = 0;
                        self.outline_top = None;
                    }
                    KeyCode::Char('G') => {
                        self.outline_sel = n.saturating_sub(1);
                        self.outline_top = None;
                    }
                    KeyCode::Enter | KeyCode::Char('l') => {
                        let target =
                            self.outline().get(self.outline_sel).map(|(_, s)| (s.line as usize, s.col as usize));
                        if let (Some((l, c)), Some(buf)) = (target, self.code.buf.clone()) {
                            self.jump_to(&buf.path, l, c);
                            self.focus = Focus::Code;
                        }
                    }
                    KeyCode::Tab => self.layout.side_tab = SideTab::Files,
                    KeyCode::Esc => self.focus = Focus::Code,
                    KeyCode::Char('q') => {
                        self.layout.sidebar = false;
                        self.focus = Focus::Code;
                    }
                    _ => return false,
                }
            }
        }
        self.dirty = true;
        true
    }
}

const DIR_LIMIT: usize = 2000;
const MAX_IGNORE_FILE_BYTES: u64 = 4 << 20;

fn safe_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() <= MAX_IGNORE_FILE_BYTES)
}

fn load_dir_ignore(dir: &Path, has_git_dir: bool) -> Option<ignore::gitignore::Gitignore> {
    let mut b = ignore::gitignore::GitignoreBuilder::new(dir);
    let mut added = false;
    if has_git_dir {
        let exclude = dir.join(".git/info/exclude");
        if safe_regular_file(&exclude) {
            let _ = b.add(exclude);
            added = true;
        }
    }
    for name in [".gitignore", ".ignore", ".srcscopeignore"] {
        let p = dir.join(name);
        if safe_regular_file(&p) {
            let _ = b.add(p);
            added = true;
        }
    }
    if !added {
        return None;
    }
    b.build().ok().filter(|gi| !gi.is_empty())
}

struct TreeIgnore {
    use_ignore_files: bool,
    overrides: Option<ignore::overrides::Override>,
    ancestors: Vec<ignore::gitignore::Gitignore>,
    global: ignore::gitignore::Gitignore,
    stack: Vec<ignore::gitignore::Gitignore>,
}

impl TreeIgnore {
    fn new(root: &Path, excludes: &[String]) -> TreeIgnore {
        let use_ignore_files = root.ancestors().all(crate::index::walker::ignore_files_safe);
        let overrides = if excludes.is_empty() {
            None
        } else {
            let mut ob = ignore::overrides::OverrideBuilder::new(root);
            for g in excludes {
                let _ = ob.add(&format!("!{g}"));
            }
            ob.build().ok()
        };
        let mut ancestors = Vec::new();
        if use_ignore_files {
            for anc in root.ancestors().skip(1) {
                let has_git = anc.join(".git").is_dir();
                if let Some(gi) = load_dir_ignore(anc, has_git) {
                    ancestors.push(gi);
                }
            }
        }
        let (global, _) = ignore::gitignore::Gitignore::global();
        TreeIgnore { use_ignore_files, overrides, ancestors, global, stack: Vec::new() }
    }

    fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        if let Some(ov) = &self.overrides {
            match ov.matched(path, is_dir) {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
        }
        for gi in self.stack.iter().rev() {
            match gi.matched(path, is_dir) {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
        }
        for gi in &self.ancestors {
            match gi.matched(path, is_dir) {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
        }
        matches!(self.global.matched(path, is_dir), ignore::Match::Ignore(_))
    }
}

/// Lists a directory (gitignore-aware), recursing into expanded directories.
fn list_dir(dir: &Path, depth: usize, expanded: &HashSet<PathBuf>, ignore: &mut TreeIgnore, out: &mut Vec<TreeRow>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut raw: Vec<(bool, String, PathBuf)> = Vec::new();
    let mut has_ignore_file = false;
    let mut has_git_dir = false;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if name.starts_with('.') {
            if matches!(name.as_str(), ".gitignore" | ".ignore" | ".srcscopeignore") {
                has_ignore_file = true;
            } else if name == ".git" && is_dir {
                has_git_dir = true;
            }
            continue;
        }
        raw.push((is_dir, name, entry.path()));
    }
    let mut pushed = false;
    if ignore.use_ignore_files && (has_ignore_file || has_git_dir) {
        if has_ignore_file && !crate::index::walker::ignore_files_safe(dir) {
            return;
        }
        if let Some(gi) = load_dir_ignore(dir, has_git_dir) {
            ignore.stack.push(gi);
            pushed = true;
        }
    }
    let mut entries: Vec<(bool, String, String, PathBuf)> = raw
        .into_iter()
        .filter(|(is_dir, _, path)| !ignore.is_ignored(path, *is_dir))
        .map(|(is_dir, name, path)| {
            let key = name.to_lowercase();
            (is_dir, key, name, path)
        })
        .collect();
    entries.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
    let total = entries.len();
    for (is_dir, _, name, path) in entries.into_iter().take(DIR_LIMIT) {
        let open = is_dir && expanded.contains(&path);
        out.push(TreeRow { path: path.clone(), name, depth, dir: is_dir, more: 0 });
        if open {
            list_dir(&path, depth + 1, expanded, ignore, out);
        }
    }
    if total > DIR_LIMIT {
        out.push(TreeRow { path: dir.to_path_buf(), name: String::new(), depth, dir: false, more: total - DIR_LIMIT });
    }
    if pushed {
        ignore.stack.pop();
    }
}

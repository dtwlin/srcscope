//! Keyboard-driven UI flows, driven headlessly: the command line, motions, panes and
//! focus, the file tree and outline, definition navigation and previews, and pickers.

mod common;

use std::process::ExitStatus;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use common::{Fixture, fixture, index_done, write};
use srcscope::tui::app::{
    App, AppEvent, Focus, HitTarget, Hover, Level, Overlay, Picker, PickerKind, PromptKind, SideTab, Tab,
};
use srcscope::tui::theme::{ColorMode, THEME_NAMES, Theme};
use srcscope::tui::view::Cursor;

const W: u16 = 160;
const H: u16 = 40;

/// A struct and three functions, for the outline and symbol motions.
const SHAPES: &str = "struct point {\n    int x;\n    int y;\n};\n\nstatic int area(int w, int h) {\n    return w * h;\n}\n\nint perimeter(int w, int h) {\n    return 2 * (w + h);\n}\n\nint volume(int w, int h, int d) {\n    return area(w, h) * d;\n}\n";

// ----- helpers -----------------------------------------------------------------------

fn press(f: &mut Fixture, code: KeyCode, mods: KeyModifiers) {
    f.app.handle_key(KeyEvent::new(code, mods));
}

fn alt(f: &mut Fixture, c: char) {
    press(f, KeyCode::Char(c), KeyModifiers::ALT);
}

/// Types `:cmd` and Enter.
fn command(f: &mut Fixture, cmd: &str) {
    f.key(KeyCode::Char(':'));
    f.keys(cmd);
    f.key(KeyCode::Enter);
}

fn toast(f: &Fixture) -> String {
    f.app.toast.as_ref().map(|t| t.text.clone()).unwrap_or_default()
}

fn toast_level(f: &Fixture) -> Option<Level> {
    f.app.toast.as_ref().map(|t| t.level)
}

fn cursor(f: &Fixture) -> (usize, usize) {
    (f.app.code.cur.line, f.app.code.cur.col)
}

fn open(f: &mut Fixture, rel: &str) {
    let path = f.root.join(rel);
    f.app.open_path(&path, None, false);
}

fn picker(f: &Fixture) -> &Picker {
    match &f.app.overlay {
        Some(Overlay::Picker(p)) => p,
        _ => panic!("no picker is open"),
    }
}

fn labels(f: &Fixture) -> Vec<String> {
    picker(f).items.iter().map(|i| i.label.clone()).collect()
}

fn details(f: &Fixture) -> Vec<String> {
    picker(f).items.iter().map(|i| i.detail.clone()).collect()
}

/// A picker with finished, non-empty results.
fn picker_ready(a: &App) -> bool {
    matches!(&a.overlay, Some(Overlay::Picker(p)) if !p.busy && !p.items.is_empty())
}

fn hover(f: &Fixture) -> &Hover {
    match &f.app.overlay {
        Some(Overlay::Hover(h)) => h,
        _ => panic!("no hover is open"),
    }
}

fn help_scroll(f: &Fixture) -> usize {
    match f.app.overlay {
        Some(Overlay::Help { scroll }) => scroll,
        _ => panic!("help is not open"),
    }
}

fn prompt_text(f: &Fixture) -> String {
    f.app.prompt.as_ref().map(|p| p.text.clone()).expect("the command line is open")
}

fn status_line(screen: &str) -> &str {
    screen.lines().last().unwrap_or_default()
}

/// The first screen row containing `needle`.
fn row<'a>(screen: &'a str, needle: &str) -> &'a str {
    screen.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("{needle:?} is not on screen:\n{screen}"))
}

/// The top pane-border row (row 1 when the top menu bar is shown, row 0 when hidden).
fn pane_top_row(screen: &str) -> &str {
    screen.lines().find(|l| l.starts_with('┌') || l.starts_with('┏')).unwrap_or_default()
}

/// Column of the code pane's left border on the top pane row (thick when focused).
fn code_pane_x(screen: &str) -> usize {
    let top = pane_top_row(screen);
    top.chars()
        .enumerate()
        .filter(|&(_, c)| c == '┌' || c == '┏')
        .map(|(i, _)| i)
        .nth(1)
        .expect("two panes side by side")
}

/// The drawer's visible references as `path:line` (1-based).
fn refs_view(f: &Fixture) -> Vec<String> {
    let refs = &f.app.drawer.refs;
    refs.view.iter().map(|&i| format!("{}:{}", refs.hits[i].rel_path, refs.hits[i].line + 1)).collect()
}

/// Theme names depend on the color mode, which the fixture detects from the terminal.
fn use_true_color(f: &mut Fixture) {
    f.app.color_mode = ColorMode::TrueColor;
    f.app.theme = Theme::named("tokyonight", ColorMode::TrueColor).0;
}

/// `:reindex` and wait for it, so files written by the test are indexed.
fn reindex(f: &mut Fixture) {
    command(f, "reindex");
    assert!(f.pump(|a| !a.index_restarting() && index_done(a), 30), "re-index did not finish");
}

// ----- command line ------------------------------------------------------------------

#[test]
fn command_line_editing_backspace_and_cancel() {
    let mut f = fixture("src/main.c");
    f.key(KeyCode::Char(':'));
    assert!(matches!(&f.app.prompt, Some(p) if p.kind == PromptKind::Command && p.text.is_empty()));
    f.keys("hepl");
    f.key(KeyCode::Backspace);
    f.key(KeyCode::Backspace);
    f.keys("lp");
    assert_eq!(prompt_text(&f), "help");
    let screen = f.render(W, H);
    assert!(status_line(&screen).starts_with(":help"), "{screen}");
    // Other Ctrl chords and non-character keys leave the text alone.
    f.ctrl('x');
    f.key(KeyCode::Left);
    assert_eq!(prompt_text(&f), "help");
    // Ctrl-u clears the line but keeps the prompt open.
    f.ctrl('u');
    assert_eq!(prompt_text(&f), "");
    // Backspace on an empty line closes the prompt.
    f.key(KeyCode::Backspace);
    assert!(f.app.prompt.is_none());
    // Esc and Ctrl-c cancel without running the command.
    f.keys(":q");
    f.key(KeyCode::Esc);
    assert!(f.app.prompt.is_none());
    f.keys(":q");
    f.ctrl('c');
    assert!(f.app.prompt.is_none());
    assert!(!f.app.quit, "a cancelled :q must not quit");
    // Enter runs what was typed.
    f.keys(":help");
    f.key(KeyCode::Enter);
    assert!(matches!(f.app.overlay, Some(Overlay::Help { scroll: 0 })));
}

#[test]
fn line_number_commands_jump_and_clamp() {
    let mut f = fixture("src/main.c");
    command(&mut f, "4");
    assert_eq!(cursor(&f), (3, 4), ":4 lands on the first non-blank of line 4");
    assert_eq!(f.app.jumps.depth(), (1, 0), "a line jump is recorded");
    command(&mut f, "999");
    assert_eq!(cursor(&f), (7, 0), "past the end clamps to the last line");
    command(&mut f, "0");
    assert_eq!(cursor(&f), (0, 0));
    f.ctrl('o');
    assert_eq!(cursor(&f), (7, 0));
    // An empty command line does nothing.
    f.app.toast = None;
    command(&mut f, "  ");
    assert!(f.app.toast.is_none() && f.app.overlay.is_none() && !f.app.quit);
    assert_eq!(cursor(&f), (7, 0));
}

#[test]
fn unknown_and_planned_commands_explain_themselves() {
    let mut f = fixture("src/main.c");
    command(&mut f, "frobnicate");
    assert_eq!(toast(&f), "unknown command :frobnicate", ":frobnicate");
    assert_eq!(toast_level(&f), Some(Level::Warn), ":frobnicate");
    let screen = f.render(W, H);
    assert!(status_line(&screen).contains("unknown command :frobnicate"), "{screen}");
    // `:ai-config`, `:settings`, `:options` open the unified Settings modal.
    for cmd in ["ai-config", "settings", "options"] {
        command(&mut f, cmd);
        assert!(matches!(f.app.overlay, Some(Overlay::Settings(_))), ":{cmd}");
        f.key(KeyCode::Esc);
        assert!(f.app.overlay.is_none(), "Esc after :{cmd}");
    }
    command(&mut f, "ai-clear");
    assert_eq!(toast(&f), "AI conversation cleared");
    assert_eq!(toast_level(&f), Some(Level::Info));
    // `:lsp` opens the LSP status overlay.
    command(&mut f, "lsp");
    assert!(matches!(f.app.overlay, Some(Overlay::LspStatus { .. })));
    f.key(KeyCode::Esc);
    assert!(f.app.overlay.is_none());
}

#[test]
fn option_commands_toggle_sticky_headers_line_numbers_and_highlights() {
    let mut f = fixture("lib/long.rs");
    f.wait_parsed();
    f.keys("40G");
    let screen = f.render(100, 30);
    assert!(screen.lines().nth(2).unwrap().contains("fn long_function"), "sticky headers are on:\n{screen}");
    command(&mut f, "sticky");
    assert!(!f.app.cfg.ui.sticky_headers);
    assert_eq!(toast(&f), "sticky scope headers off");
    let screen = f.render(100, 30);
    assert!(!screen.lines().nth(2).unwrap().contains("fn long_function"), "{screen}");
    command(&mut f, "sticky");
    assert_eq!(toast(&f), "sticky scope headers on");
    assert!(f.render(100, 30).lines().nth(2).unwrap().contains("fn long_function"));

    // Relative line numbers count from the cursor line, which keeps its own number.
    let mut f = fixture("src/main.c");
    f.keys("5G");
    assert!(row(&f.render(W, H), "int main(void)").contains("  3  int main(void)"));
    command(&mut f, "rnu");
    assert!(f.app.cfg.ui.relative_line_numbers);
    let screen = f.render(W, H);
    assert!(row(&screen, "int main(void)").contains("  2  int main(void)"), "{screen}");
    assert!(row(&screen, "total += helper").contains("  5      total"), "{screen}");
    command(&mut f, "norelativenumber");
    assert!(row(&f.render(W, H), "int main(void)").contains("  3  int main(void)"));
    command(&mut f, "relativenumber");
    command(&mut f, "nornu");
    assert!(!f.app.cfg.ui.relative_line_numbers);

    // :noh hides the search highlight (and does nothing without a search).
    command(&mut f, "noh");
    f.key(KeyCode::Char('/'));
    f.keys("total");
    f.key(KeyCode::Enter);
    assert!(f.app.search_position().is_some());
    command(&mut f, "nohlsearch");
    assert!(f.app.search_position().is_none());
    assert!(f.app.search.is_some(), "the pattern is kept for n/N");

    // :mouse validates its argument.
    command(&mut f, "mouse sideways");
    assert_eq!(toast(&f), "usage: :mouse [on|off] (got 'sideways')");
    assert!(f.app.mouse && f.app.mouse_request.is_none());
    command(&mut f, "mouse toggle");
    assert_eq!(f.app.mouse_request.take(), Some(false));

    // :h opens the key list.
    command(&mut f, "h");
    assert!(f.render(W, H).contains("Key bindings"));
}

#[test]
fn theme_command_switches_themes_and_reports_unknown_names() {
    let mut f = fixture("src/main.c");
    use_true_color(&mut f);
    let generation = f.app.theme_gen;
    command(&mut f, "theme catppuccin-latte");
    assert_eq!(f.app.theme.name, "catppuccin-latte");
    assert_eq!(toast(&f), "theme catppuccin-latte (set [ui] theme in config.toml to keep it)");
    assert!(f.app.theme_gen > generation, "a new theme invalidates cached styles");
    command(&mut f, "theme no-such-theme");
    assert_eq!(f.app.theme.name, "ansi");
    assert_eq!(toast(&f), "unknown theme 'no-such-theme'; using 'ansi'");
    assert_eq!(toast_level(&f), Some(Level::Warn));
    // Without a name, :theme opens the theme picker.
    command(&mut f, "theme");
    assert_eq!(picker(&f).kind, PickerKind::Themes);
    assert_eq!(labels(&f), THEME_NAMES);
    let screen = f.render(W, H);
    assert!(screen.contains(" Theme ") && screen.contains("Enter:keep"), "{screen}");
}

#[test]
fn grep_prompt_searches_the_workspace_and_rejects_bad_patterns() {
    let mut f = fixture("src/main.c");
    f.keys(" /");
    assert!(matches!(&f.app.prompt, Some(p) if p.kind == PromptKind::Grep));
    assert!(status_line(&f.render(W, H)).starts_with("grep (regex)> "));
    // An empty pattern does nothing.
    f.key(KeyCode::Enter);
    assert!(f.app.prompt.is_none() && !f.app.layout.drawer);
    // An invalid regex is reported and starts no search.
    f.keys(" /");
    f.keys("helper(");
    f.key(KeyCode::Enter);
    assert!(toast(&f).starts_with("invalid pattern:"), "{}", toast(&f));
    assert_eq!(toast_level(&f), Some(Level::Error));
    assert!(!f.app.layout.drawer);
    // A valid pattern fills the Grep tab with matches from every file, comments included.
    f.keys(" /");
    f.keys("help.r");
    f.key(KeyCode::Enter);
    assert_eq!(f.app.drawer.active(), Tab::Grep);
    assert_eq!(f.app.focus, Focus::Drawer);
    assert!(f.pump(|a| !a.drawer.grep.busy, 20));
    let grep = &f.app.drawer.grep;
    assert_eq!(grep.query, "help.r");
    let found: Vec<String> =
        grep.view.iter().map(|&i| format!("{}:{}", grep.hits[i].rel_path, grep.hits[i].line + 1)).collect();
    assert_eq!(found, ["src/main.c:5", "src/main.c:6", "src/util.c:3", "src/util.h:1"]);
    assert!(f.render(W, H).contains("Grep"));
}

#[test]
fn search_prompt_reports_missing_and_invalid_patterns() {
    let mut f = fixture("src/main.c");
    f.keys("n");
    assert_eq!(toast(&f), "no previous search");
    // An empty search does nothing.
    f.key(KeyCode::Char('/'));
    f.key(KeyCode::Enter);
    assert!(f.app.prompt.is_none() && f.app.search.is_none());
    f.key(KeyCode::Char('/'));
    f.keys("nothing_like_this");
    f.key(KeyCode::Enter);
    assert_eq!(toast(&f), "pattern not found: nothing_like_this");
    assert_eq!(toast_level(&f), Some(Level::Warn));
    assert_eq!(cursor(&f), (0, 0));
    f.key(KeyCode::Char('?'));
    f.keys("tot(al");
    assert!(status_line(&f.render(W, H)).starts_with("?tot(al"));
    f.key(KeyCode::Enter);
    assert!(toast(&f).starts_with("invalid pattern:"), "{}", toast(&f));
    assert_eq!(toast_level(&f), Some(Level::Error));
}

#[test]
fn editor_requests_name_the_file_and_reload_it_afterwards() {
    let mut f = fixture("src/main.c");
    f.keys(" E");
    let req = f.app.editor_request.take().expect("Space E asks the run loop to start the editor");
    let path = f.root.join("src/main.c");
    assert_eq!(req.path, path);
    assert_eq!(req.cmd.program, "true");
    assert_eq!(req.cmd.args.last().map(String::as_str), path.to_str());
    command(&mut f, "edit");
    assert!(f.app.editor_request.take().is_some(), ":edit does the same");
    // When the editor exits, a changed file is reloaded.
    write(&f.root, "src/main.c", "int main(void) { return 0; }\n");
    f.app.after_editor(&req, Ok(ExitStatus::default()));
    assert_eq!(toast(&f), "reloaded src/main.c");
    assert_eq!(f.app.code.buf.as_ref().unwrap().line_count(), 1);
    // An editor that cannot start is reported.
    f.app.after_editor(&req, Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no such program")));
    assert_eq!(toast(&f), "could not run 'true': no such program");
    assert_eq!(toast_level(&f), Some(Level::Error));
}

#[test]
fn reload_reports_unchanged_changed_and_deleted_files() {
    let mut f = fixture("src/main.c");
    write(&f.root, "gen/note.c", "int first;\n");
    open(&mut f, "gen/note.c");
    command(&mut f, "e!");
    assert_eq!(toast(&f), "gen/note.c is unchanged");
    write(&f.root, "gen/note.c", "int first;\nint second;\n");
    command(&mut f, "reload");
    assert_eq!(toast(&f), "reloaded gen/note.c");
    assert!(f.render(W, H).contains("int second;"));
    std::fs::remove_file(f.root.join("gen/note.c")).unwrap();
    command(&mut f, "e!");
    assert_eq!(toast(&f), "gen/note.c was deleted on disk");
    assert_eq!(toast_level(&f), Some(Level::Warn));
    assert!(f.render(W, H).contains("int second;"), "the last contents stay on screen");
}

#[test]
fn welcome_screen_and_file_actions_without_an_open_file() {
    let mut f = fixture(".");
    assert!(f.app.code.buf.is_none());
    let screen = f.render(W, H);
    assert!(screen.contains("srcscope — read-only source explorer"), "{screen}");
    assert!(screen.contains("find file"), "{screen}");
    f.keys(" E");
    assert_eq!(toast(&f), "no file open");
    f.keys("K");
    assert_eq!(toast(&f), "no identifier under the cursor");
    // Motions, jumps, and bookmarks need a file but stay quiet without one.
    f.app.toast = None;
    f.keys("wj$Gzz");
    f.keys("gdgfgama");
    f.ctrl('o');
    command(&mut f, "12");
    assert!(f.app.code.buf.is_none());
    assert!(f.app.toast.is_none(), "{}", toast(&f));
    assert!(f.app.jumps.entries().is_empty() && f.app.marks.is_empty());
    // Opening a file from the picker leaves the welcome screen.
    f.keys(" f");
    f.keys("util.h");
    assert!(f.pump(picker_ready, 10));
    f.key(KeyCode::Enter);
    assert_eq!(f.current_file(), "src/util.h");
    assert!(!f.render(W, H).contains("read-only source explorer"));
}

// ----- motions -----------------------------------------------------------------------

#[test]
fn word_and_line_motions_accept_counts() {
    // src/main.c:
    //   2: int main(void) {
    //   3:     int total = 0;
    //   4:     total += helper(2);
    let mut f = fixture("src/main.c");
    let mut at = |keys: &str| {
        f.keys(keys);
        cursor(&f)
    };
    assert_eq!(at("3G"), (2, 0));
    assert_eq!(at("w"), (2, 4));
    assert_eq!(at("2w"), (2, 9), "`(` is a word of its own");
    assert_eq!(at("b"), (2, 8));
    assert_eq!(at("e"), (2, 12));
    assert_eq!(at("2e"), (2, 15));
    assert_eq!(at("W"), (3, 4), "W crosses the line break");
    assert_eq!(at("B"), (2, 15));
    assert_eq!(at("E"), (3, 6));
    assert_eq!(at("0"), (3, 0));
    assert_eq!(at("^"), (3, 4));
    assert_eq!(at("$"), (3, 17));
    assert_eq!(at("2$"), (4, 22), "a count on $ ends on a later line");
    assert_eq!(at("h"), (4, 21));
    assert_eq!(at("3l"), (4, 22), "l stops at the last character");
    assert_eq!(at("2h"), (4, 20));
    assert_eq!(at("k"), (3, 17), "the column clamps on a shorter line");
    assert_eq!(at("j"), (4, 20), "and comes back on a longer one");
    assert_eq!(at("5j"), (7, 0));
    assert_eq!(at("gg"), (0, 0));
    assert_eq!(at("4G"), (3, 4));
    // Arrow keys, Home, and End move like h, l, k, j, 0, and $.
    for (code, want) in [
        (KeyCode::Right, (3, 5)),
        (KeyCode::Left, (3, 4)),
        (KeyCode::Down, (4, 4)),
        (KeyCode::Up, (3, 4)),
        (KeyCode::End, (3, 17)),
        (KeyCode::Home, (3, 0)),
    ] {
        f.key(code);
        assert_eq!(cursor(&f), want, "{code:?}");
    }
}

#[test]
fn bracket_paragraph_and_definition_motions() {
    let mut f = fixture("src/main.c");
    let mut at = |keys: &str| {
        f.keys(keys);
        cursor(&f)
    };
    assert_eq!(at("3G%"), (2, 13), "% finds the next bracket on the line and its partner");
    assert_eq!(at("%"), (2, 8));
    assert_eq!(at("$%"), (7, 0), "braces match across lines");
    assert_eq!(at("%"), (2, 15));
    assert_eq!(at("2G%"), (1, 0), "no bracket: no move");
    assert_eq!(at("gg}"), (1, 0), "`}}` stops at the next blank line");
    assert_eq!(at("}"), (7, 0), "or at the end of the file");
    assert_eq!(at("{"), (1, 0));
    assert_eq!(at("{"), (0, 0));
    assert_eq!(at("2}"), (7, 0));
    assert_eq!(at("2{"), (0, 0));

    // ]] and [[ move between definitions (fields excluded), stopping at the ends.
    write(&f.root, "src/shapes.c", SHAPES);
    open(&mut f, "src/shapes.c");
    f.wait_parsed();
    let mut at = |keys: &str| {
        f.keys(keys);
        cursor(&f)
    };
    assert_eq!(at("]]"), (5, 0));
    assert_eq!(at("2]]"), (13, 0));
    assert_eq!(at("]]"), (13, 0), "already at the last definition");
    assert_eq!(at("[["), (9, 0));
    assert_eq!(at("3[["), (0, 0), "clamped to the first definition");
    assert_eq!(at("[["), (0, 0));
}

#[test]
fn page_motions_scroll_by_half_and_full_screens() {
    let mut f = fixture("lib/long.rs");
    // 17 rows (1 menu bar + 2 borders + 1 status) leave 13 code rows: too few for sticky headers.
    f.render(100, 17);
    assert_eq!(f.app.code.rows, 13);
    let view = |f: &Fixture| (f.app.code.top, f.app.code.cur.line);
    f.ctrl('d');
    assert_eq!(view(&f), (6, 6), "half a screen");
    f.ctrl('f');
    assert_eq!(view(&f), (17, 17), "a screen less two lines of context");
    f.key(KeyCode::PageDown);
    assert_eq!(view(&f), (28, 28));
    f.ctrl('u');
    assert_eq!(view(&f), (22, 22));
    f.ctrl('b');
    assert_eq!(view(&f), (11, 11));
    f.key(KeyCode::PageUp);
    assert_eq!(view(&f), (0, 0));
    f.keys("2");
    f.ctrl('d');
    assert_eq!(view(&f), (12, 12), "a count multiplies the step");
    f.keys("9");
    f.ctrl('f');
    assert_eq!(view(&f), (65, 65), "clamped to the last line");
    f.keys("9");
    f.ctrl('b');
    assert_eq!(view(&f), (0, 0));
}

#[test]
fn z_commands_align_the_cursor_line_and_the_view_follows_the_cursor() {
    let mut f = fixture("lib/long.rs");
    f.render(100, 17); // 13 code rows
    f.keys("30G");
    f.keys("zt");
    assert_eq!(f.app.code.top, 29);
    f.keys("zb");
    assert_eq!(f.app.code.top, 17);
    f.keys("zz");
    assert_eq!(f.app.code.top, 23);
    let screen = f.render(100, 17);
    assert!(screen.lines().nth(2).unwrap().contains("acc += x * 20;"), "line 24 on top:\n{screen}");
    // Moving above the window scrolls it up on the next frame.
    f.keys("zt");
    f.keys("k");
    f.render(100, 17);
    assert_eq!(f.app.code.top, 28);

    // Horizontal scrolling follows the cursor along a long line and back.
    let wide = format!("int wide = {}0;\n", "1 + ".repeat(60));
    write(&f.root, "gen/wide.c", &wide);
    open(&mut f, "gen/wide.c");
    f.keys("$");
    let screen = f.render(100, 17);
    assert!(f.app.code.left > 0);
    assert!(!screen.contains("int wide"), "{screen}");
    f.keys("0");
    let screen = f.render(100, 17);
    assert_eq!(f.app.code.left, 0);
    assert!(screen.contains("int wide"), "{screen}");
}

#[test]
fn visual_modes_toggle_switch_and_clear_with_escape() {
    let mut f = fixture("src/main.c");
    f.keys("4G");
    f.keys("v");
    assert_eq!(f.app.code.visual, Some((Cursor::new(3, 4), false)));
    f.keys("e");
    assert!(status_line(&f.render(W, H)).starts_with(" VISUAL "));
    f.keys("V");
    assert_eq!(f.app.code.visual, Some((Cursor::new(3, 4), true)), "V switches to lines, keeping the anchor");
    assert!(status_line(&f.render(W, H)).starts_with(" V-LINE "));
    f.keys("V");
    assert_eq!(f.app.code.visual, None, "the same mode again ends the selection");
    f.keys("v");
    f.key(KeyCode::Esc);
    assert_eq!(f.app.code.visual, None);
    assert!(status_line(&f.render(W, H)).starts_with(" NORMAL "));
    // With a selection and a search highlight, each Esc clears one of them.
    f.key(KeyCode::Char('/'));
    f.keys("total");
    f.key(KeyCode::Enter);
    assert!(f.app.search_position().is_some());
    f.keys("v");
    f.key(KeyCode::Esc);
    assert!(f.app.code.visual.is_none());
    assert!(f.app.search_position().is_some(), "the first Esc only ends the selection");
    f.key(KeyCode::Esc);
    assert!(f.app.search_position().is_none());
    f.key(KeyCode::Esc);
    assert_eq!(f.app.focus, Focus::Code);
}

#[test]
fn bookmarks_are_set_shown_and_jumped_to() {
    let mut f = fixture("src/main.c");
    f.keys("4G");
    f.keys("ma");
    assert_eq!(toast(&f), "bookmark 'a' set");
    assert!(row(&f.render(W, H), "int total = 0;").contains("  4a "), "the gutter shows the mark");
    f.keys("G");
    f.keys("'a");
    assert_eq!(cursor(&f), (3, 4));
    f.ctrl('o');
    assert_eq!(cursor(&f), (7, 0), "going to a bookmark is a jump");
    f.keys("'b");
    assert_eq!(toast(&f), "bookmark 'b' is not set");
    assert_eq!(toast_level(&f), Some(Level::Warn));
    f.keys("mA");
    assert_eq!(toast(&f), "no binding for mA — press F1 for help");
    // Bookmarks work across files, also with a backtick.
    open(&mut f, "src/util.c");
    f.keys("`a");
    assert_eq!(f.current_file(), "src/main.c");
    assert_eq!(cursor(&f), (3, 4));
}

#[test]
fn jump_history_moves_back_and_forward_with_the_depth_indicator() {
    let mut f = fixture("src/main.c");
    f.keys("5Gww"); // on `helper`
    f.keys("gd");
    assert_eq!((f.current_file().as_str(), cursor(&f)), ("src/util.c", (2, 4)));
    assert!(f.render(W, H).contains("[←2 | →0]"));
    f.ctrl('o');
    assert_eq!((f.current_file().as_str(), cursor(&f)), ("src/main.c", (4, 13)));
    assert!(f.render(W, H).contains("[←1 | →1]"));
    f.key(KeyCode::Tab);
    assert_eq!((f.current_file().as_str(), cursor(&f)), ("src/util.c", (2, 4)));
    f.key(KeyCode::Tab);
    assert_eq!(toast(&f), "at the newest jump");
    f.key(KeyCode::Backspace);
    f.ctrl('t');
    assert_eq!((f.current_file().as_str(), cursor(&f)), ("src/main.c", (0, 0)));
    f.ctrl('o');
    assert_eq!(toast(&f), "at the oldest jump");
    assert!(f.render(W, H).contains("[←0 | →2]"));
}

// ----- panes and overlays ------------------------------------------------------------

#[test]
fn pane_focus_moves_between_tree_code_and_drawer() {
    let mut f = fixture("src/main.c");
    assert!(f.app.layout.sidebar && !f.app.layout.drawer);
    f.keys(" 3");
    assert!(f.app.layout.drawer);
    assert_eq!(f.app.focus, Focus::Drawer);
    for (dir, want) in [
        ('k', Focus::Code),
        ('j', Focus::Drawer),
        ('h', Focus::Sidebar),
        ('l', Focus::Code),
        ('j', Focus::Drawer),
        ('l', Focus::Code),
        ('h', Focus::Sidebar),
        ('k', Focus::Sidebar),
    ] {
        f.ctrl('w');
        f.keys(&dir.to_string());
        assert_eq!(f.app.focus, want, "Ctrl-w {dir}");
    }
    // Ctrl-w w cycles through the visible panes in screen order.
    for want in [Focus::Code, Focus::Drawer, Focus::Sidebar] {
        f.ctrl('w');
        f.keys("w");
        assert_eq!(f.app.focus, want);
    }
    f.keys(" 2");
    assert_eq!(f.app.focus, Focus::Code);
    f.keys(" 1");
    assert_eq!(f.app.focus, Focus::Sidebar);
    // The focused pane has the thick border.
    let screen = f.render(W, H);
    assert!(pane_top_row(&screen).starts_with("┏ Files "), "{screen}");
    assert_eq!(pane_top_row(&screen).chars().nth(code_pane_x(&screen)), Some('┌'));
    f.keys(" 4");
    assert!(f.app.layout.ai && f.app.focus == Focus::Ai);
    f.keys("q");
    assert!(!f.app.layout.ai && f.app.layout.sidebar);
    // Hidden panes are skipped.
    f.keys(" 2 e");
    assert!(!f.app.layout.sidebar);
    f.ctrl('w');
    f.keys("h");
    assert_eq!(f.app.focus, Focus::Code);
}

#[test]
fn zoom_and_resize_change_the_pane_layout() {
    let mut f = fixture("src/main.c");
    let screen = f.render(W, H);
    assert!(pane_top_row(&screen).contains(" Files "));
    assert_eq!(code_pane_x(&screen), 30);
    f.ctrl('w');
    f.keys("z");
    assert!(f.app.layout.zoom);
    let screen = f.render(W, H);
    assert!(pane_top_row(&screen).starts_with("┏ src/main.c "), "the focused code pane fills the screen:\n{screen}");
    assert!(!screen.contains(" Files "));
    // Zoom shows whichever pane has focus.
    f.keys(" 1");
    let screen = f.render(W, H);
    assert!(pane_top_row(&screen).starts_with("┏ Files "), "{screen}");
    assert!(!screen.contains("int main(void)"));
    f.ctrl('w');
    f.keys("z");
    assert!(!f.app.layout.zoom);
    // Ctrl-w < and > resize the tree within limits.
    f.ctrl('w');
    f.keys(">");
    assert_eq!(f.app.layout.sidebar_width, 34);
    assert_eq!(code_pane_x(&f.render(W, H)), 34);
    for _ in 0..10 {
        f.ctrl('w');
        f.keys("<");
    }
    assert_eq!(f.app.layout.sidebar_width, 16);
    for _ in 0..20 {
        f.ctrl('w');
        f.keys(">");
    }
    assert_eq!(f.app.layout.sidebar_width, 80);
    // Ctrl-w + and - resize the drawer within limits.
    f.ctrl('w');
    f.keys("+");
    assert_eq!(f.app.layout.drawer_height, 14);
    for _ in 0..10 {
        f.ctrl('w');
        f.keys("-");
    }
    assert_eq!(f.app.layout.drawer_height, 5);
    for _ in 0..40 {
        f.ctrl('w');
        f.keys("+");
    }
    assert_eq!(f.app.layout.drawer_height, 60);
}

#[test]
fn sidebar_toggles_switch_between_files_and_outline() {
    let mut f = fixture("src/main.c");
    f.wait_parsed();
    assert!(f.app.layout.sidebar);
    assert_eq!(f.app.layout.side_tab, SideTab::Files);
    f.keys(" e");
    assert!(!f.app.layout.sidebar, "Space e hides the visible file tree");
    assert!(!f.render(W, H).contains(" Files "));
    f.keys(" e");
    assert!(f.app.layout.sidebar);
    f.keys("4G");
    f.keys(" t");
    assert_eq!(f.app.layout.side_tab, SideTab::Outline);
    assert!(f.render(W, H).contains("f main"), "the outline lists main");
    // Hiding the focused sidebar returns focus to the code.
    f.keys(" 1");
    f.keys(" t");
    assert!(!f.app.layout.sidebar);
    assert_eq!(f.app.focus, Focus::Code);
}

#[test]
fn hover_opens_focuses_scrolls_and_closes() {
    let mut f = fixture("src/main.c");
    f.keys("5Gww"); // on `helper`
    f.keys("K");
    let h = hover(&f);
    assert_eq!(h.title, "fn helper — src/util.c:3 · Heuristic (name match) 1/2");
    assert_eq!(h.sig, ["int helper(int x) {"]);
    assert!(!h.focused);
    let screen = f.render(W, H);
    assert!(screen.contains("int helper(int x) {") && screen.contains("K:focus Esc:close"), "{screen}");
    // K again focuses the popup; a one-line popup has nothing to scroll.
    f.keys("K");
    assert!(hover(&f).focused);
    assert!(f.render(W, H).contains("j/k:scroll Esc:close"));
    let scroll = |f: &Fixture| hover(f).scroll;
    f.keys("j");
    f.key(KeyCode::Down);
    f.ctrl('d');
    assert_eq!(scroll(&f), 0, "nothing to scroll in a one-line hover");
    f.keys("k");
    f.key(KeyCode::Up);
    f.ctrl('u');
    assert_eq!(scroll(&f), 0);
    f.keys("x");
    assert!(hover(&f).focused, "other keys are ignored while the hover has focus");
    f.keys("q");
    assert!(f.app.overlay.is_none());
    assert_eq!(cursor(&f), (4, 13), "keys used by the hover do not move the cursor");
    // Esc closes an unfocused hover and does nothing else.
    f.keys("K");
    f.key(KeyCode::Esc);
    assert!(f.app.overlay.is_none());
    assert_eq!(cursor(&f), (4, 13));
    // Any other key closes it and then runs as usual.
    f.keys("K");
    f.keys("j");
    assert!(f.app.overlay.is_none());
    assert_eq!(cursor(&f).0, 5);
    // Esc closes a focused hover too.
    f.keys("kKK");
    f.key(KeyCode::Esc);
    assert!(f.app.overlay.is_none());
}

#[test]
fn hover_explains_when_there_is_nothing_to_show() {
    let mut f = fixture("src/main.c");
    f.keys("2GK");
    assert_eq!(toast(&f), "no identifier under the cursor");
    assert!(f.app.overlay.is_none());
    f.keys("4GwK"); // the local `total`
    assert_eq!(toast(&f), "no indexed definition for 'total'");
    assert!(f.app.overlay.is_none());
    f.keys("3GwK"); // `main` at its own definition
    let h = hover(&f);
    assert_eq!(h.title, "main — definition here · Heuristic (name match)");
    assert_eq!(h.sig, ["int main(void) {"]);
}

#[test]
fn hover_keyboard_scroll_stops_at_the_end() {
    let mut f = fixture("src/main.c");
    f.keys("5GwwKK");
    f.keys("j");
    let screen = f.render(W, H);
    let body = screen.lines().skip_while(|l| !l.contains("fn helper —")).nth(1).unwrap_or_default();
    assert!(body.contains("int helper(int x) {"), "a one-line hover has nothing to scroll: {body:?}");
}

#[test]
fn help_overlay_scrolls_with_keys_and_closes() {
    let mut f = fixture("src/main.c");
    f.key(KeyCode::F(1));
    assert_eq!(help_scroll(&f), 0);
    let top = f.render(W, 30);
    assert!(top.contains("Key bindings") && top.contains("Motion"), "{top}");
    for (keys, want) in [("j", 1), ("jj", 3), ("k", 2), ("kkk", 0), ("g", 0)] {
        f.keys(keys);
        assert_eq!(help_scroll(&f), want, "{keys}");
    }
    let step = |f: &mut Fixture, code: KeyCode, mods: KeyModifiers, want: usize| {
        press(f, code, mods);
        assert_eq!(help_scroll(f), want, "{code:?}");
    };
    step(&mut f, KeyCode::Down, KeyModifiers::NONE, 1);
    step(&mut f, KeyCode::Up, KeyModifiers::NONE, 0);
    step(&mut f, KeyCode::Char('d'), KeyModifiers::CONTROL, 10);
    step(&mut f, KeyCode::Char('u'), KeyModifiers::CONTROL, 0);
    step(&mut f, KeyCode::PageDown, KeyModifiers::NONE, 20);
    step(&mut f, KeyCode::Char(' '), KeyModifiers::NONE, 40);
    step(&mut f, KeyCode::PageUp, KeyModifiers::NONE, 20);
    step(&mut f, KeyCode::Char('x'), KeyModifiers::NONE, 20);
    f.keys("g");
    f.keys("jjj");
    let scrolled = f.render(W, 30);
    assert!(!scrolled.contains("Motion"), "the first lines scrolled away:\n{scrolled}");
    f.keys("q");
    assert!(f.app.overlay.is_none());
    // g? and F1 open it; F1 and Esc close it.
    f.keys("g?");
    assert_eq!(help_scroll(&f), 0);
    f.key(KeyCode::F(1));
    assert!(f.app.overlay.is_none());
    f.key(KeyCode::F(1));
    f.key(KeyCode::Esc);
    assert!(f.app.overlay.is_none());
}

#[test]
fn help_keyboard_scroll_stops_at_the_end() {
    let mut f = fixture("src/main.c");
    f.key(KeyCode::F(1));
    f.render(W, 30);
    let (_, t) = f.region(|t| matches!(t, HitTarget::Help { .. }));
    let HitTarget::Help { max_scroll } = t else { unreachable!() };
    let first_row =
        |screen: &str| screen.lines().skip_while(|l| !l.contains("Key bindings")).nth(1).map(str::to_string);
    for _ in 0..max_scroll + 10 {
        f.keys("j");
    }
    let bottom = first_row(&f.render(W, 30));
    f.keys("k");
    let after = first_row(&f.render(W, 30));
    assert_ne!(bottom, after, "one k at the end scrolls back up one line");
}

#[test]
fn help_shows_the_whole_command_list() {
    let mut f = fixture("src/main.c");
    f.key(KeyCode::F(1));
    for _ in 0..10 {
        f.key(KeyCode::PageDown);
    }
    let screen = f.render(W, H);
    let commands = row(&screen, "Commands:");
    assert!(commands.contains(":export-graph[!]  :q"), "{commands:?}");
}

#[test]
fn q_closes_panes_before_hinting_and_quit_commands_quit() {
    let mut f = fixture("src/main.c");
    f.keys(" 3"); // the drawer...
    f.ctrl('w');
    f.keys("k");
    f.keys(" p"); // ...and the definition preview, with the code focused
    assert!(f.app.layout.drawer && f.app.layout.preview);
    f.keys("q");
    assert!(!f.app.layout.drawer && f.app.layout.preview, "q closes the drawer first");
    f.keys("q");
    assert!(!f.app.layout.preview, "then the preview");
    f.keys("q");
    assert_eq!(toast(&f), "read-only viewer: press :q or ZQ to quit");
    assert!(!f.app.quit);
    for keys in ["ZQ", "ZZ"] {
        f.app.quit = false;
        f.keys(keys);
        assert!(f.app.quit, "{keys}");
    }
    for cmd in ["q", "q!", "qa", "qa!", "quit", "x", "wq"] {
        f.app.quit = false;
        command(&mut f, cmd);
        assert!(f.app.quit, ":{cmd}");
    }
}

#[test]
fn unbound_and_planned_keys_explain_themselves() {
    let mut f = fixture("src/main.c");
    f.keys(" G");
    assert!(matches!(f.app.overlay, Some(Overlay::GraphCanvas(_))));
    f.key(KeyCode::Esc);
    assert!(f.app.overlay.is_none());
    if std::env::var_os("GEMINI_API_KEY").is_none() {
        f.keys(" a");
        assert!(matches!(f.app.overlay, Some(Overlay::Settings(_))));
        assert!(toast(&f).contains("GEMINI_API_KEY"), "got: {}", toast(&f));
        f.key(KeyCode::Esc);
    }
    alt(&mut f, 'a');
    assert!(f.app.layout.ai && f.app.focus == Focus::Ai);
    alt(&mut f, 'a');
    assert!(!f.app.layout.ai && f.app.focus == Focus::Code);
    f.keys("gx");
    assert_eq!(toast(&f), "no binding for g x — press F1 for help");
    assert_eq!(cursor(&f), (0, 0), "none of these move the cursor");
    // In an untrusted workspace, `gt` / `gI` on an identifier explain `:trust`.
    f.keys("5Gww");
    f.keys("gt");
    assert!(toast(&f).contains(":trust"), "got: {}", toast(&f));
    f.app.toast = None;
    f.keys("gI");
    assert!(f.pump(|a| a.toast.is_some(), 10), "local gI worker did not finish");
    assert!(toast(&f).contains(":trust"), "gI fallback toast after pump: {}", toast(&f));
}

#[test]
fn ctrl_c_cancels_a_running_search_and_the_selection() {
    let mut f = fixture("src/main.c");
    f.keys("5Gww");
    f.keys("gr");
    assert!(f.app.drawer.refs.busy, "the search runs in the background");
    assert_eq!(f.app.focus, Focus::Drawer);
    f.ctrl('c');
    assert!(!f.app.drawer.refs.busy, "Ctrl-c stops waiting for it");
    assert_eq!(f.app.focus, Focus::Code);
    f.keys("v");
    f.ctrl('c');
    assert!(f.app.code.visual.is_none());
}

#[test]
fn drawer_filter_navigation_and_result_stepping() {
    let mut f = fixture("src/main.c");
    f.keys("5Gww"); // on `helper`
    f.keys("gr");
    assert!(f.pump(|a| !a.drawer.refs.busy, 20));
    let all = refs_view(&f);
    assert_eq!(all.first().map(String::as_str), Some("src/main.c:5"), "{all:?}");
    assert_eq!(&all[all.len() - 2..], ["src/util.c:3", "src/util.h:1"], "{all:?}");
    // `/` edits the filter live: typing, Backspace, Ctrl-u, and `!` to exclude.
    f.keys("/");
    assert!(matches!(&f.app.prompt, Some(p) if p.kind == PromptKind::Filter));
    f.keys("util");
    assert_eq!(refs_view(&f), ["src/util.c:3", "src/util.h:1"]);
    f.keys(".h");
    assert_eq!(refs_view(&f), ["src/util.h:1"]);
    f.key(KeyCode::Backspace);
    assert_eq!(refs_view(&f), ["src/util.c:3", "src/util.h:1"]);
    f.ctrl('u');
    assert_eq!(refs_view(&f), all);
    f.keys("!util");
    let kept = refs_view(&f);
    assert!(!kept.is_empty() && kept.iter().all(|h| h.starts_with("src/main.c:")), "{kept:?}");
    assert!(status_line(&f.render(W, H)).starts_with("filter (!x excludes)> !util"));
    // Esc closes the prompt and clears the filter.
    f.key(KeyCode::Esc);
    assert!(f.app.prompt.is_none());
    assert_eq!(refs_view(&f), all);
    // A pasted filter applies at once.
    f.keys("/");
    f.app.handle_event(AppEvent::Input(Event::Paste("util.h".into())));
    assert_eq!(refs_view(&f), ["src/util.h:1"]);
    f.key(KeyCode::Esc);
    // Drawer keys move the selection.
    let n = all.len();
    let sel = |f: &Fixture| f.app.drawer.refs.sel;
    f.keys("j");
    assert_eq!(sel(&f), 1);
    f.key(KeyCode::Down);
    assert_eq!(sel(&f), 2);
    f.keys("k");
    assert_eq!(sel(&f), 1);
    f.key(KeyCode::Up);
    f.key(KeyCode::Up);
    assert_eq!(sel(&f), 0);
    f.keys("G");
    assert_eq!(sel(&f), n - 1);
    f.keys("g");
    assert_eq!(sel(&f), 0);
    f.ctrl('d');
    assert_eq!(sel(&f), 4.min(n - 1), "half of the 8 result rows");
    f.ctrl('u');
    assert_eq!(sel(&f), 0);
    // [ and ] cycle across References, CallGraph, Uml, and Grep tabs.
    f.keys("]");
    assert_eq!(f.app.drawer.active(), Tab::CallGraph);
    f.keys("]");
    assert_eq!(f.app.drawer.active(), Tab::Uml);
    f.keys("]");
    assert_eq!(f.app.drawer.active(), Tab::Grep);
    f.keys("]");
    assert_eq!(f.app.drawer.active(), Tab::References);
    f.keys("[");
    assert_eq!(f.app.drawer.active(), Tab::Grep);
    f.keys("]");
    assert_eq!(f.app.drawer.active(), Tab::References);
    // Enter opens the selected result and focuses the code.
    f.keys("G");
    f.key(KeyCode::Enter);
    assert_eq!((f.current_file().as_str(), cursor(&f)), ("src/util.h", (0, 4)));
    assert_eq!(f.app.focus, Focus::Code);
    // ]q and [q step through the results from the code, wrapping around.
    f.keys("]q");
    assert_eq!((f.current_file().as_str(), cursor(&f)), ("src/main.c", (4, 13)));
    f.keys("[q");
    assert_eq!(f.current_file(), "src/util.h");
    f.keys("[q");
    assert_eq!((f.current_file().as_str(), cursor(&f)), ("src/util.c", (2, 4)));
    assert_eq!(f.app.focus, Focus::Code, "stepping keeps the code focused");
    // Esc leaves the drawer open; q closes it.
    f.keys(" 3");
    f.key(KeyCode::Esc);
    assert_eq!(f.app.focus, Focus::Code);
    assert!(f.app.layout.drawer);
    f.keys(" 3");
    f.keys("q");
    assert!(!f.app.layout.drawer);
    assert_eq!(f.app.focus, Focus::Code);
    // A code key typed in the drawer moves focus to the code and runs there.
    f.keys(" 3");
    f.keys("["); // the Grep tab: nothing searched yet
    assert_eq!(f.app.drawer.active(), Tab::Grep);
    f.keys("w");
    assert_eq!(f.app.focus, Focus::Code);
    assert_eq!(cursor(&f), (2, 10));
    f.keys("]q");
    assert_eq!(toast(&f), "no results in the drawer");
}

// ----- file tree and outline ---------------------------------------------------------

#[test]
fn file_tree_keyboard_navigation() {
    let mut f = fixture("src/main.c");
    let names = |f: &Fixture| f.app.tree.rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
    let selected = |f: &Fixture| f.app.tree.rows[f.app.tree.sel].name.clone();
    assert_eq!(names(&f), ["lib", "src", "main.c", "util.c", "util.h"]);
    f.keys(" 1");
    assert_eq!(f.app.focus, Focus::Sidebar);
    assert_eq!(selected(&f), "main.c", "the open file is selected");
    for (code, want) in [
        (KeyCode::Char('j'), "util.c"),
        (KeyCode::Down, "util.h"),
        (KeyCode::Down, "util.h"),
        (KeyCode::Char('k'), "util.c"),
        (KeyCode::Up, "main.c"),
        (KeyCode::Char('G'), "util.h"),
        (KeyCode::Char('g'), "lib"),
    ] {
        f.key(code);
        assert_eq!(selected(&f), want, "{code:?}");
    }
    // l opens a folder and keeps it open; Enter toggles it; Right is like l.
    f.keys("l");
    assert_eq!(names(&f), ["lib", "long.rs", "src", "main.c", "util.c", "util.h"]);
    f.keys("l");
    assert_eq!(names(&f).len(), 6);
    f.key(KeyCode::Enter);
    assert_eq!(names(&f).len(), 5);
    f.key(KeyCode::Right);
    assert_eq!(names(&f).len(), 6);
    // h on a file selects its folder; on an open folder it closes it.
    f.keys("j");
    assert_eq!(selected(&f), "long.rs");
    f.keys("h");
    assert_eq!(selected(&f), "lib");
    f.keys("h");
    assert_eq!(names(&f).len(), 5);
    f.key(KeyCode::Left);
    assert_eq!(selected(&f), "lib", "a top-level folder has no parent row");
    // Enter on a file opens it and focuses the code.
    f.keys("G");
    f.key(KeyCode::Enter);
    assert_eq!(f.current_file(), "src/util.h");
    assert_eq!(f.app.focus, Focus::Code);
    assert_eq!(f.app.jumps.depth(), (1, 0), "opening from the tree is a jump");
    // The tree marks open and closed folders.
    f.keys(" 1");
    let screen = f.render(W, H);
    assert!(screen.contains("▾ src") && screen.contains("▸ lib"), "{screen}");
    assert!(screen.contains("Tab:switch q:close"), "the focused tree shows its keys");
    // Esc returns to the code; q closes the tree.
    f.key(KeyCode::Esc);
    assert_eq!(f.app.focus, Focus::Code);
    assert!(f.app.layout.sidebar);
    f.keys(" 1");
    f.keys("q");
    assert!(!f.app.layout.sidebar);
    assert_eq!(f.app.focus, Focus::Code);
    // Tab switches to the outline and back.
    f.keys(" 1");
    f.key(KeyCode::Tab);
    assert_eq!(f.app.layout.side_tab, SideTab::Outline);
    f.key(KeyCode::Tab);
    assert_eq!(f.app.layout.side_tab, SideTab::Files);
    // Ctrl chords pass through to the window commands.
    f.ctrl('w');
    f.keys("l");
    assert_eq!(f.app.focus, Focus::Code);
    // A code key typed in the tree moves focus to the code and runs there.
    f.keys(" 1");
    f.keys("w");
    assert_eq!(f.app.focus, Focus::Code);
    assert_eq!(cursor(&f), (0, 4));
}

#[test]
fn file_tree_hides_ignored_entries_and_caps_huge_folders() {
    let mut f = fixture("src/main.c");
    write(&f.root, ".gitignore", "*.log\n!keep.log\n");
    write(&f.root, "debug.log", "noise\n");
    write(&f.root, "keep.log", "kept\n");
    write(&f.root, ".git/info/exclude", "scratchpad/\n");
    write(&f.root, "scratchpad/notes.c", "int n;\n");
    write(&f.root, "vendor/dep.c", "int d;\n");
    for i in 0..2005 {
        write(&f.root, &format!("huge/f{i:04}"), "");
    }
    f.app.cfg.index.exclude = vec!["vendor".into()];
    f.app.rebuild_tree();
    let top: Vec<&str> = f.app.tree.rows.iter().filter(|r| r.depth == 0).map(|r| r.name.as_str()).collect();
    assert_eq!(top, ["huge", "lib", "src", "keep.log"], ".gitignore, .git/info/exclude, and [index] exclude apply");
    // A folder with more than 2,000 entries lists the first 2,000 and a summary row.
    f.keys(" 1");
    f.keys("g");
    f.keys("l");
    let more = f.app.tree.rows.iter().position(|r| r.more > 0).expect("a summary row");
    assert_eq!((more, f.app.tree.rows[more].more), (2001, 5));
    // The summary row opens nothing.
    f.keys("G");
    for _ in 0..6 {
        f.keys("k");
    }
    assert_eq!(f.app.tree.sel, more);
    f.key(KeyCode::Enter);
    assert_eq!(f.current_file(), "src/main.c");
    assert_eq!(f.app.focus, Focus::Sidebar);
    assert!(f.render(W, H).contains("… 5 more"));
}

#[test]
fn outline_selects_the_enclosing_symbol_and_jumps() {
    let mut f = fixture("src/main.c");
    write(&f.root, "src/shapes.c", SHAPES);
    open(&mut f, "src/shapes.c");
    f.wait_parsed();
    let selected = |f: &Fixture| f.app.outline()[f.app.outline_sel].1.name.clone();
    f.keys("11G"); // inside `perimeter`
    f.keys(" t");
    assert_eq!(f.app.layout.side_tab, SideTab::Outline);
    assert_eq!(selected(&f), "perimeter", "showing the outline selects the symbol around the cursor");
    let screen = f.render(W, H);
    for item in ["S point", ". x", "f area", "f perimeter", "f volume"] {
        assert!(screen.contains(item), "{item:?} is missing:\n{screen}");
    }
    f.keys(" 1");
    for (code, want) in [
        (KeyCode::Char('j'), "volume"),
        (KeyCode::Down, "volume"),
        (KeyCode::Char('k'), "perimeter"),
        (KeyCode::Up, "area"),
        (KeyCode::Char('g'), "point"),
        (KeyCode::Char('G'), "volume"),
    ] {
        f.key(code);
        assert_eq!(selected(&f), want, "{code:?}");
    }
    f.key(KeyCode::Enter);
    assert_eq!(cursor(&f), (13, 4));
    assert_eq!(f.app.focus, Focus::Code);
    f.keys(" 1");
    f.keys("gl");
    assert_eq!(cursor(&f), (0, 7), "l jumps too");
    // Tab goes to the files and back; coming back selects around the cursor again.
    f.keys(" 1");
    f.keys("G");
    f.key(KeyCode::Tab);
    assert_eq!(f.app.layout.side_tab, SideTab::Files);
    f.key(KeyCode::Tab);
    assert_eq!(f.app.layout.side_tab, SideTab::Outline);
    assert_eq!(selected(&f), "point");
    // Esc returns to the code; q closes the sidebar.
    f.key(KeyCode::Esc);
    assert_eq!(f.app.focus, Focus::Code);
    f.keys(" 1");
    f.keys("q");
    assert!(!f.app.layout.sidebar);
    assert_eq!(f.app.focus, Focus::Code);
    // Showing the outline again follows the cursor's new position.
    f.keys("15G");
    f.keys(" t");
    assert_eq!(selected(&f), "volume");
    // A code key typed in the outline goes to the code.
    f.keys(" 1");
    f.keys("w");
    assert_eq!(f.app.focus, Focus::Code);
    // A file without symbols has an empty outline that ignores navigation.
    write(&f.root, "notes.txt", "just words\n");
    open(&mut f, "notes.txt");
    f.wait_parsed();
    f.keys(" 1");
    f.keys("jG");
    f.key(KeyCode::Enter);
    assert_eq!(f.current_file(), "notes.txt");
    assert_eq!(f.app.focus, Focus::Sidebar);
    assert!(f.render(W, H).contains("no symbols"));
}

// ----- definitions, references, and previews -----------------------------------------

#[test]
fn definition_lookup_explains_why_it_does_not_jump() {
    let mut f = fixture("src/main.c");
    f.wait_parsed();
    f.keys("2Ggd"); // a blank line
    assert_eq!(toast(&f), "no identifier under the cursor");
    f.keys("3Gwgd"); // `main` at its own definition
    assert_eq!(toast(&f), "already at the definition of 'main' — gr finds references");
    assert_eq!(cursor(&f), (2, 4));
    // A local is found by its first use in the enclosing function.
    f.keys("5Ggd");
    assert_eq!(toast(&f), "Heuristic (first use in file) — not in the index");
    assert_eq!(cursor(&f), (3, 8));
    // A name used once and defined nowhere.
    f.keys("gggd");
    assert_eq!(toast(&f), "no definition found for 'include' — Space / to grep");
    assert_eq!(toast_level(&f), Some(Level::Warn));
    assert_eq!(cursor(&f), (0, 0));
}

#[test]
fn alternates_picker_lists_the_other_definitions_after_a_jump() {
    let mut f = fixture("src/main.c");
    f.keys("gL");
    assert_eq!(toast(&f), "no alternates — use gd first");
    assert!(f.app.overlay.is_none());
    f.keys("5Gww"); // on `helper`
    f.keys("gd");
    assert_eq!(f.current_file(), "src/util.c");
    assert_eq!(toast(&f), "Heuristic (name match) 1/2 — gL for alternates");
    f.keys("gL");
    let p = picker(&f);
    assert_eq!(p.kind, PickerKind::Definitions);
    assert_eq!(p.title, "2 candidates for 'helper' — Heuristic (name match)");
    assert_eq!(labels(&f), ["fn helper", "fn helper"]);
    assert_eq!(details(&f), ["src/util.c:3", "src/util.h:1 (declaration)"]);
    assert!(f.render(W, H).contains("src/util.h:1 (declaration)"));
    // Choosing the declaration opens it and remembers the choice.
    f.key(KeyCode::Down);
    f.key(KeyCode::Enter);
    assert_eq!((f.current_file().as_str(), cursor(&f)), ("src/util.h", (0, 4)));
    assert_eq!(f.app.alternates.as_ref().map(|a| a.idx), Some(1));
    assert_eq!(f.app.focus, Focus::Code);
}

#[test]
fn equally_ranked_definitions_open_a_candidate_picker() {
    let mut f = fixture("src/main.c");
    write(&f.root, "net/twin.c", "int twin(void) {\n    return 1;\n}\n");
    write(&f.root, "fs/twin.c", "int twin(void) {\n    return 2;\n}\n");
    write(&f.root, "app/caller.c", "int caller(void) {\n    return twin();\n}\n");
    reindex(&mut f);
    open(&mut f, "app/caller.c");
    f.keys("2Gw"); // on `twin`
    f.keys("gd");
    let p = picker(&f);
    assert_eq!(p.kind, PickerKind::Definitions);
    assert_eq!(p.title, "2 candidates for 'twin' — Heuristic (name match)");
    assert_eq!(details(&f), ["fs/twin.c:1", "net/twin.c:1"]);
    assert_eq!(f.current_file(), "app/caller.c", "nothing opens until a candidate is chosen");
    f.key(KeyCode::Down);
    f.key(KeyCode::Enter);
    assert_eq!((f.current_file().as_str(), cursor(&f)), ("net/twin.c", (0, 4)));
    assert_eq!(f.app.alternates.as_ref().map(|a| a.idx), Some(1));
    f.keys("gL");
    assert_eq!(details(&f), ["fs/twin.c:1", "net/twin.c:1"], "gL offers the same candidates again");
}

#[test]
fn include_and_header_jumps_report_missing_targets_and_offer_choices() {
    let mut f = fixture("src/main.c");
    f.keys("3Ggf");
    assert_eq!(toast(&f), "no include or import on this line");
    write(&f.root, "src/broken.c", "#include \"missing.h\"\n");
    open(&mut f, "src/broken.c");
    f.keys("gf");
    assert_eq!(toast(&f), "no file found for Include(\"missing.h\")");
    assert_eq!(toast_level(&f), Some(Level::Warn));
    assert_eq!(f.current_file(), "src/broken.c");
    // A header with two source files offers both.
    write(&f.root, "src/util.cc", "// a C++ build of util.c\n");
    open(&mut f, "src/util.h");
    f.keys("ga");
    assert_eq!(picker(&f).title, "2 matches");
    assert_eq!(labels(&f), ["src/util.c", "src/util.cc"]);
    f.key(KeyCode::Down);
    f.key(KeyCode::Enter);
    assert_eq!(f.current_file(), "src/util.cc");
    // A file that is neither a header nor a source file has no counterpart.
    open(&mut f, "lib/long.rs");
    f.keys("ga");
    assert_eq!(toast(&f), "no file found for header/source counterpart");
}

#[test]
fn definition_preview_follows_the_cursor_after_a_debounce() {
    let mut f = fixture("src/main.c");
    let target =
        |f: &Fixture| f.app.preview.target.as_ref().map(|t| (t.cand.rel_path.to_string(), t.cand.line, t.total));
    let helper = Some(("src/util.c".to_string(), 2, 2));
    f.keys("5Gww"); // on `helper`
    f.keys(" p");
    assert!(f.app.layout.preview);
    assert_eq!(target(&f), helper, "opening the pane resolves at once");
    assert!(
        f.pump(|a| a.buffers.peek(&a.root.join("src/util.c")).is_some(), 5),
        "preview buffer loads asynchronously off the UI thread"
    );
    let screen = f.render(W, H);
    assert!(screen.contains("fn helper — src/util.c:3 · Heuristic (name match) 1/2"), "{screen}");
    assert!(screen.contains("return x * 2;"), "the pane shows the definition:\n{screen}");
    // A move schedules an update instead of resolving on every key.
    f.keys("2G");
    assert!(f.app.preview.due.is_some());
    assert_eq!(target(&f), helper, "not updated before the delay");
    assert!(f.pump(|a| a.preview.due.is_none(), 5), "the timer fires from tick()");
    assert_eq!(target(&f), None);
    assert!(f.render(W, H).contains("move the cursor onto an identifier"));
    f.keys("5Gww");
    assert!(f.pump(|a| a.preview.due.is_none(), 5));
    assert_eq!(target(&f), helper);
    // A key that does not move the cursor keeps the result.
    f.key(KeyCode::Esc);
    assert!(f.app.preview.due.is_some());
    assert!(f.pump(|a| a.preview.due.is_none(), 5));
    assert_eq!(target(&f), helper);
    // q closes the pane, and moves stop scheduling updates.
    f.keys("q");
    assert!(!f.app.layout.preview);
    assert!(!f.render(W, H).contains("Space p:close"));
    f.keys("j");
    assert!(f.app.preview.due.is_none());
}

#[test]
fn assembly_local_labels_resolve_without_the_index() {
    let mut f = fixture("src/main.c");
    write(&f.root, "arch/loop.S", "start:\n1:\n\tdec %eax\n\tjnz 1b\n\tjmp 2f\n2:\n\tret\n");
    open(&mut f, "arch/loop.S");
    f.keys("4G$gd"); // on `1b`
    assert_eq!(cursor(&f), (1, 0));
    assert_eq!(toast(&f), "Local label");
    f.keys("5G$gd"); // on `2f`
    assert_eq!(cursor(&f), (5, 0));
    assert_eq!(toast(&f), "Local label");
}

// ----- pickers -----------------------------------------------------------------------

#[test]
fn picker_keys_move_the_selection_and_edit_the_query() {
    let mut f = fixture("src/main.c");
    f.keys(" f");
    assert!(f.render(W, H).contains("type to search files (recent files appear here)"));
    f.keys("s");
    assert!(f.pump(picker_ready, 10));
    assert_eq!(picker(&f).items.len(), 4, "{:?}", labels(&f));
    let sel = |f: &Fixture| picker(f).sel;
    for (code, mods, want) in [
        (KeyCode::Char('j'), KeyModifiers::CONTROL, 1),
        (KeyCode::Char('n'), KeyModifiers::CONTROL, 2),
        (KeyCode::Tab, KeyModifiers::NONE, 3),
        (KeyCode::Down, KeyModifiers::NONE, 3),
        (KeyCode::Char('k'), KeyModifiers::CONTROL, 2),
        (KeyCode::Char('p'), KeyModifiers::CONTROL, 1),
        (KeyCode::BackTab, KeyModifiers::SHIFT, 0),
        (KeyCode::Up, KeyModifiers::NONE, 0),
        (KeyCode::PageDown, KeyModifiers::NONE, 3),
        (KeyCode::PageUp, KeyModifiers::NONE, 0),
    ] {
        press(&mut f, code, mods);
        assert_eq!(sel(&f), want, "{mods:?} {code:?}");
    }
    // Alt-j/k scrolling is covered by `picker_preview_scrolls_within_the_file`.
    f.key(KeyCode::Down);
    assert_eq!((sel(&f), picker(&f).preview_scroll), (1, 0));
    // Unbound keys do nothing.
    f.key(KeyCode::F(5));
    f.ctrl('x');
    assert_eq!((sel(&f), picker(&f).input.as_str()), (1, "s"));
    // Typing, Ctrl-w (to the previous separator), Backspace, and Ctrl-u edit the query.
    f.keys("rc/ut");
    assert_eq!(picker(&f).input, "src/ut");
    f.ctrl('w');
    assert_eq!(picker(&f).input, "src/");
    f.key(KeyCode::Backspace);
    assert_eq!(picker(&f).input, "src");
    assert!(f.pump(picker_ready, 10));
    assert_eq!(labels(&f).len(), 3, "{:?}", labels(&f));
    f.ctrl('u');
    assert_eq!(picker(&f).input, "");
    assert!(picker(&f).items.is_empty() && !picker(&f).busy, "no recent files yet");
    f.key(KeyCode::Esc);
    assert!(f.app.overlay.is_none());
    // Recently visited files are offered before typing.
    f.keys("5Gww");
    f.keys("gd");
    f.keys(" f");
    assert_eq!(labels(&f), ["src/main.c"]);
    assert_eq!(details(&f), ["recent"]);
    f.key(KeyCode::Enter);
    assert_eq!(f.current_file(), "src/main.c");
}

#[test]
fn picker_ctrl_w_deletes_a_trailing_path_component() {
    let mut f = fixture("src/main.c");
    f.keys(" f");
    f.keys("src/lib/");
    f.ctrl('w');
    assert_eq!(picker(&f).input, "src/", "Ctrl-w removes the last component and its separator");
    f.ctrl('w');
    assert_eq!(picker(&f).input, "");
}

#[test]
fn picker_preview_scroll_stops_at_the_top() {
    let mut f = fixture("src/main.c");
    f.keys(" f");
    f.keys("main.c");
    assert!(f.pump(picker_ready, 10));
    let preview_top = |screen: &str| screen.lines().skip_while(|l| !l.contains("┌ preview")).nth(1).map(str::to_string);
    let before = preview_top(&f.render(W, H));
    alt(&mut f, 'k'); // already at the top: nothing to scroll
    alt(&mut f, 'j');
    let after = preview_top(&f.render(W, H));
    assert_ne!(before, after, "Alt-j scrolls the preview down, also after an Alt-k at the top");
}

#[test]
fn symbols_picker_searches_the_index_and_opens_the_choice() {
    let mut f = fixture("src/main.c");
    f.keys(" s");
    assert_eq!(picker(&f).kind, PickerKind::Symbols);
    assert!(picker(&f).title.starts_with("Symbols ("), "{}", picker(&f).title);
    assert!(f.render(W, H).contains("type to search indexed symbols"));
    f.keys("help");
    assert!(f.pump(picker_ready, 10));
    let mut found: Vec<String> = picker(&f).items.iter().map(|i| format!("{} | {}", i.label, i.detail)).collect();
    found.sort();
    assert_eq!(found, ["helper | fn src/util.c:3", "helper | fn src/util.h:1"]);
    // Enter opens the selected symbol at its position.
    let item = picker(&f).items[0].clone();
    f.key(KeyCode::Enter);
    assert_eq!(f.app.code.buf.as_ref().map(|b| b.path.clone()), item.path);
    assert_eq!(Some(cursor(&f)), item.pos);
    // An empty query clears the list instead of searching.
    f.ctrl('s');
    f.keys("he");
    f.key(KeyCode::Backspace);
    f.key(KeyCode::Backspace);
    assert!(picker(&f).items.is_empty() && !picker(&f).busy);
}

#[test]
fn symbols_picker_explains_an_empty_index() {
    let mut f = fixture("src/main.c");
    for rel in ["src/main.c", "src/util.c", "src/util.h", "lib/long.rs"] {
        std::fs::remove_file(f.root.join(rel)).unwrap();
    }
    command(&mut f, "reindex!");
    assert!(f.pump(|a| !a.index_restarting() && index_done(a), 30), "re-index did not finish");
    f.keys(" s");
    assert_eq!(picker(&f).title, "Symbols (0)");
    assert_eq!(toast(&f), "no symbols indexed");
}

#[test]
fn outline_picker_filters_this_files_symbols() {
    let mut f = fixture("src/main.c");
    write(&f.root, "src/shapes.c", SHAPES);
    open(&mut f, "src/shapes.c");
    f.wait_parsed();
    f.keys(" o");
    assert_eq!(picker(&f).kind, PickerKind::Outline);
    assert_eq!(picker(&f).title, "Outline");
    assert_eq!(labels(&f), ["struct point", "  field x", "  field y", "fn area", "fn perimeter", "fn volume"]);
    assert_eq!(details(&f), [":1", ":2", ":3", ":6", ":10", ":14"]);
    f.keys("peri");
    assert_eq!(labels(&f), ["fn perimeter"]);
    for _ in 0..4 {
        f.key(KeyCode::Backspace);
    }
    assert_eq!(labels(&f).len(), 6, "an empty query lists every symbol again");
    f.keys("vol");
    f.key(KeyCode::Enter);
    assert_eq!(cursor(&f), (13, 4));
    assert_eq!(f.app.jumps.depth(), (1, 0), "jumping to a symbol is recorded");
}

#[test]
fn theme_picker_previews_while_moving_and_restores_on_escape() {
    let mut f = fixture("src/main.c");
    use_true_color(&mut f);
    f.keys(" T");
    assert_eq!(picker(&f).kind, PickerKind::Themes);
    assert_eq!(picker(&f).original_theme.as_deref(), Some("tokyonight"));
    assert_eq!(f.app.theme.name, "tokyonight", "opening the picker keeps the theme");
    let screen = f.render(W, H);
    assert!(screen.contains(" Theme ") && screen.contains("catppuccin-latte"));
    // Moving the selection previews each theme.
    for (c, want) in [('n', "tokyonight"), ('j', "catppuccin-latte"), ('k', "tokyonight"), ('p', "ansi")] {
        f.ctrl(c);
        assert_eq!(f.app.theme.name, want, "Ctrl-{c}");
    }
    f.key(KeyCode::Esc);
    assert!(f.app.overlay.is_none());
    assert_eq!(f.app.theme.name, "tokyonight", "Esc restores the original theme");
    // Typing filters and previews the best match; Enter keeps it.
    f.keys(" T");
    f.keys("latte");
    assert_eq!(labels(&f), ["catppuccin-latte"]);
    assert_eq!(f.app.theme.name, "catppuccin-latte");
    f.key(KeyCode::Enter);
    assert_eq!(f.app.theme.name, "catppuccin-latte");
    assert_eq!(toast(&f), "theme catppuccin-latte (set [ui] theme in config.toml to keep it)");
    // With nothing matching, Enter closes the picker and restores the original theme.
    f.keys(" T");
    f.key(KeyCode::Down);
    assert_eq!(f.app.theme.name, "tokyonight");
    f.keys("zzz");
    assert!(picker(&f).items.is_empty());
    f.key(KeyCode::Enter);
    assert!(f.app.overlay.is_none());
    assert_eq!(f.app.theme.name, "catppuccin-latte");
}

// ----- terminal events ---------------------------------------------------------------

#[test]
fn terminal_events_paste_resize_focus_and_key_release() {
    let mut f = fixture("src/main.c");
    let paste = |f: &mut Fixture, s: &str| f.app.handle_event(AppEvent::Input(Event::Paste(s.into())));
    // A paste into the command line inserts its first line.
    f.keys(":");
    paste(&mut f, "theme ansi\nsecond line");
    assert_eq!(prompt_text(&f), "theme ansi");
    // Long pastes are capped.
    f.ctrl('u');
    paste(&mut f, &"x".repeat(600));
    assert_eq!(prompt_text(&f).len(), 512);
    f.key(KeyCode::Esc);
    // In a picker, a paste becomes the query.
    f.keys(" f");
    paste(&mut f, "util.h");
    assert_eq!(picker(&f).input, "util.h");
    assert!(f.pump(picker_ready, 10));
    assert_eq!(labels(&f).first().map(String::as_str), Some("src/util.h"));
    f.key(KeyCode::Esc);
    // Key releases are ignored; presses go through.
    let j = |kind| AppEvent::Input(Event::Key(KeyEvent::new_with_kind(KeyCode::Char('j'), KeyModifiers::NONE, kind)));
    f.app.handle_event(j(KeyEventKind::Release));
    assert_eq!(cursor(&f), (0, 0));
    f.app.handle_event(j(KeyEventKind::Press));
    assert_eq!(cursor(&f), (1, 0));
    // A resize asks for a redraw; losing focus does nothing.
    f.app.dirty = false;
    f.app.handle_event(AppEvent::Input(Event::FocusLost));
    assert!(!f.app.dirty);
    f.app.handle_event(AppEvent::Input(Event::Resize(100, 30)));
    assert!(f.app.dirty);
    // Regaining focus reloads a file that changed on disk.
    write(&f.root, "src/main.c", "int main(void) { return 0; }\n");
    f.app.handle_event(AppEvent::Input(Event::FocusGained));
    assert_eq!(toast(&f), "reloaded src/main.c");
    assert_eq!(f.app.code.buf.as_ref().unwrap().line_count(), 1);
}

/// A hover with more documentation than fits scrolls with the keyboard, stops at the end,
/// and moves back at once.
#[test]
fn hover_scrolls_long_documentation_and_stops_at_the_end() {
    let mut f = fixture("src/main.c");
    let mut src: String = (0..30).map(|i| format!("// Documentation line {i}.\n")).collect();
    src.push_str("int documented(void) { return 1; }\n\nint use_it(void) {\n    return documented();\n}\n");
    write(&f.root, "src/doc.c", &src);
    f.keys(":reindex");
    f.key(KeyCode::Enter);
    assert!(f.pump(|a| !a.index_restarting() && index_done(a), 30), "re-index did not finish");
    // Line 34 is `    return documented();`.
    f.app.open_path(&f.root.join("src/doc.c"), Some(Cursor::new(33, 11)), false);
    f.keys("KK");
    assert!(hover(&f).focused);
    assert_eq!(hover(&f).doc.len(), 30);
    f.render(W, H);
    let (_, t) = f.region(|t| matches!(t, HitTarget::Hover { .. }));
    let HitTarget::Hover { max_scroll } = t else { unreachable!() };
    assert!(max_scroll > 0, "30 documentation lines do not fit");
    f.keys("j");
    assert_eq!(hover(&f).scroll, 1);
    for _ in 0..100 {
        f.keys("j");
    }
    assert_eq!(hover(&f).scroll, max_scroll, "stops at the end");
    f.keys("k");
    assert_eq!(hover(&f).scroll, max_scroll - 1, "and moves back at once");
    f.ctrl('d');
    assert_eq!(hover(&f).scroll, max_scroll);
}

/// Alt-j/Alt-k scroll the picker preview within the file, and a new selection starts at
/// the top again.
#[test]
fn picker_preview_scrolls_within_the_file() {
    use srcscope::tui::app::PreviewFile;
    let mut f = fixture("src/main.c");
    f.keys(" f");
    f.keys("l");
    assert!(f.pump(picker_ready, 10));
    let long = f.root.join("lib/long.rs");
    let at = picker(&f).items.iter().position(|i| i.path.as_deref() == Some(long.as_path())).expect("long.rs listed");
    assert!(picker(&f).items.len() > 1, "{:?}", labels(&f));
    for _ in 0..at {
        f.key(KeyCode::Down);
    }
    // The pane height comes from the last frame, so draw the loaded preview once.
    let ready =
        |a: &App| a.picker_preview.as_ref().is_some_and(|p| p.path == long && matches!(p.file, PreviewFile::Ready(_)));
    assert!(f.pump(ready, 10), "preview did not load");
    let lines = match &f.app.picker_preview.as_ref().unwrap().file {
        PreviewFile::Ready(b) => b.line_count() as isize,
        _ => unreachable!(),
    };
    f.render(W, H);
    alt(&mut f, 'j');
    alt(&mut f, 'j');
    assert_eq!(picker(&f).preview_scroll, 6);
    alt(&mut f, 'k');
    assert_eq!(picker(&f).preview_scroll, 3);
    for _ in 0..10 {
        alt(&mut f, 'k');
    }
    assert_eq!(picker(&f).preview_scroll, 0, "stops at the top of the file");
    for _ in 0..100 {
        alt(&mut f, 'j');
    }
    assert_eq!(picker(&f).preview_scroll, lines - 1, "stops at the last line");
    alt(&mut f, 'k');
    assert_eq!(picker(&f).preview_scroll, lines - 4, "and moves back at once");
    // The mouse wheel over the preview stops at the same ends.
    let (rect, _) = f.region(|t| matches!(t, HitTarget::PickerPreview));
    let (x, y) = (rect.x + rect.width / 2, rect.y + rect.height / 2);
    for _ in 0..50 {
        f.wheel(true, x, y);
    }
    assert_eq!(picker(&f).preview_scroll, lines - 1, "the wheel stops at the last line");
    for _ in 0..50 {
        f.wheel(false, x, y);
    }
    assert_eq!(picker(&f).preview_scroll, 0, "and at the top");
    assert_eq!(picker(&f).sel, at, "scrolling the preview keeps the selection");
    f.key(if at == 0 { KeyCode::Down } else { KeyCode::Up });
    assert_eq!(picker(&f).preview_scroll, 0, "a new selection starts at the top");
}

#[test]
fn local_gi_implementations_jumps_single_and_opens_picker_for_multiple() {
    let mut f = fixture("src/main.c");
    common::write(
        &f.root,
        "lib/traits.rs",
        "\
pub trait Solo { fn one(&self); }
pub struct OnlyImpl;
impl Solo for OnlyImpl { fn one(&self) {} }

pub trait Multi { fn two(&self); }
pub struct ImplA;
pub struct ImplB;
impl Multi for ImplA { fn two(&self) {} }
impl Multi for ImplB { fn two(&self) {} }
",
    );
    command(&mut f, "reindex");
    assert!(f.pump(|a| !a.index_restarting() && index_done(a), 30));
    let traits_path = f.root.join("lib/traits.rs");
    f.app.open_path(&traits_path, None, false);
    f.wait_parsed();

    // 1. Single local implementation (`Solo`) jumps directly and shows Heuristic toast.
    f.keys("1G0ww"); // on `Solo`
    f.app.toast = None;
    f.keys("gI");
    assert!(f.pump(|a| a.toast.is_some(), 10), "local gI worker did not finish");
    assert!(
        f.app.code.cur.line == 1 || f.app.code.cur.line == 2,
        "single local impl should jump to OnlyImpl (got line {})",
        f.app.code.cur.line
    );
    assert!(toast(&f).contains("Heuristic"), "got: {}", toast(&f));

    // 2. Multiple local implementations (`Multi`) opens the candidates picker.
    f.keys("5G0ww"); // on `Multi`
    f.keys("gI");
    assert!(f.pump(|a| matches!(a.overlay, Some(Overlay::Picker(_))), 10), "multiple impls must open Picker");
    assert_eq!(picker(&f).items.len(), 2);
    f.key(KeyCode::Esc);
}

#[test]
fn blame_tui_cold_gb_errors_toggle_off_stale_and_commit_keys() {
    // 1. Outside a git repo: `gb` sets error latch and shows warning; `gb` toggles off cleanly.
    let ws = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let root = ws.path().canonicalize().unwrap();
    common::write(&root, "plain.rs", "fn a() {}\nfn b() {}\n");
    let target = srcscope::workspace::resolve_target(Some(root.join("plain.rs").to_str().unwrap()), &root).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(
        srcscope::tui::app::AppOptions {
            target,
            cfg: srcscope::config::Config::default(),
            config_path: None,
            config_error: None,
            editor: Some("true".into()),
            theme: Some("ansi".into()),
            ai_model: None,
            reindex: false,
            width: W,
            data_dir: Some(data.path().to_path_buf()),
            no_lsp: true,
            trust_lsp: false,
        },
        tx,
    );
    let pump_app = |app: &mut App, pred: &dyn Fn(&App) -> bool| {
        let dl = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < dl {
            if pred(app) {
                return true;
            }
            if let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(15)) {
                app.handle_event(ev);
            }
        }
        pred(app)
    };
    app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
    assert!(pump_app(&mut app, &|a| !a.blame.busy && a.blame.error.is_some()));
    assert!(app.blame.error.as_deref().unwrap().contains("not a git repository"));
    // Cold `gB` outside git repo sets commit error.
    app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('B'), KeyModifiers::NONE));
    assert!(pump_app(&mut app, &|a| !a.drawer.commit.busy && a.drawer.commit.error.is_some()));
    // Toggle `gb` off clears cache and error.
    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)); // close Commit tab
    app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
    assert!(!app.blame.enabled && app.blame.error.is_none());
    app.shutdown();

    // 2. Inside a real git repo: cold `gB` (without prior `gb`), commit_key navigation, buffer switch invalidation.
    let ws2 = tempfile::tempdir().unwrap();
    let data2 = tempfile::tempdir().unwrap();
    let root2 = ws2.path().canonicalize().unwrap();
    let body: String = (0..40).map(|i| format!("int f_{i}(void) {{ return {i}; }}\n")).collect();
    common::write(&root2, "a.c", &body);
    common::write(&root2, "b.c", "int other(void) { return 0; }\n");
    for args in [&["init", "-q"][..], &["add", "a.c", "b.c"][..], &["commit", "-q", "-m", "initial commit message"][..]]
    {
        let st = std::process::Command::new("git")
            .arg("-C")
            .arg(&root2)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .status()
            .unwrap();
        assert!(st.success());
    }
    let target2 = srcscope::workspace::resolve_target(Some(root2.join("a.c").to_str().unwrap()), &root2).unwrap();
    let (tx2, rx2) = std::sync::mpsc::channel();
    let mut app2 = App::new(
        srcscope::tui::app::AppOptions {
            target: target2,
            cfg: srcscope::config::Config::default(),
            config_path: None,
            config_error: None,
            editor: Some("true".into()),
            theme: Some("ansi".into()),
            ai_model: None,
            reindex: false,
            width: W,
            data_dir: Some(data2.path().to_path_buf()),
            no_lsp: true,
            trust_lsp: false,
        },
        tx2,
    );
    let pump2 = |app: &mut App, pred: &dyn Fn(&App) -> bool| {
        let dl = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < dl {
            if pred(app) {
                return true;
            }
            if let Ok(ev) = rx2.recv_timeout(std::time::Duration::from_millis(15)) {
                app.handle_event(ev);
            }
        }
        pred(app)
    };
    // Cold `gB` (without ever enabling `gb`) fetches commit and opens Commit tab.
    assert!(!app2.blame.enabled);
    app2.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
    app2.handle_key(KeyEvent::new(KeyCode::Char('B'), KeyModifiers::NONE));
    assert!(pump2(&mut app2, &|a| !a.drawer.commit.busy && !a.drawer.commit.lines.is_empty()));
    assert!(app2.drawer.commit.title.starts_with("commit "));
    // Exercise commit_key scrolling (`j`, `k`, `Ctrl-d`, `Ctrl-u`, `G`, `g`, `q`).
    app2.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(app2.drawer.commit.scroll, 1);
    app2.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
    assert_eq!(app2.drawer.commit.scroll, 0);
    app2.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert!(app2.drawer.commit.scroll > 0);
    app2.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app2.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
    let expected_bottom =
        app2.drawer.commit.max_scroll(Some((app2.layout.drawer_height as usize).saturating_sub(4).max(1)));
    assert_eq!(app2.drawer.commit.scroll, expected_bottom);
    assert!(expected_bottom > 0);
    app2.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
    assert_eq!(app2.drawer.commit.scroll, 0);
    app2.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
    assert!(!app2.drawer.commit.open && !app2.layout.drawer);

    // Enable `gb`, load `a.c`, then switch buffer to `b.c` -> invalidates `a.c` cache & fetches `b.c`.
    app2.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
    app2.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
    assert!(pump2(&mut app2, &|a| !a.blame.busy && a.blame.lines.contains_key(&0)));
    let b_path = root2.join("b.c");
    app2.open_path(&b_path, None, false);
    // Stale event for old req/path is ignored.
    app2.handle_event(srcscope::tui::app::AppEvent::BlameLoaded {
        req: 0,
        path: root2.join("a.c"),
        rev: 0,
        result: Err("stale".into()),
    });
    assert!(app2.blame.error.is_none());
    app2.shutdown();
}

#[test]
fn prompt_midline_editing_goto_line_warning_and_filter_click_retention() {
    let mut f = fixture("src/main.c");
    f.wait_parsed();
    f.render(W, H);

    // 1. Mid-line prompt editing: Left/Right, Home/End, Delete/Backspace, Ctrl-a/Ctrl-e/Ctrl-u.
    f.key(KeyCode::Char(':'));
    f.keys("abcd");
    f.key(KeyCode::Left);
    f.key(KeyCode::Left);
    f.keys("X");
    assert_eq!(f.app.prompt.as_ref().unwrap().text, "abXcd");
    f.key(KeyCode::Home);
    f.key(KeyCode::Delete);
    assert_eq!(f.app.prompt.as_ref().unwrap().text, "bXcd");
    f.key(KeyCode::End);
    f.key(KeyCode::Backspace);
    assert_eq!(f.app.prompt.as_ref().unwrap().text, "bXc");
    f.ctrl('a');
    f.keys("1");
    f.ctrl('e');
    f.keys("9");
    assert_eq!(f.app.prompt.as_ref().unwrap().text, "1bXc9");
    f.ctrl('u');
    assert_eq!(f.app.prompt.as_ref().unwrap().text, "");
    f.key(KeyCode::Esc);
    assert!(f.app.prompt.is_none());

    // 2. GotoLine invalid input warns; valid input jumps.
    f.render(W, H);
    let (go_r, _) = f.region(|t| *t == srcscope::tui::app::HitTarget::MenuBar(srcscope::tui::app::MenuBarItem::Go));
    f.click(go_r.x + 1, go_r.y);
    f.render(W, H);
    let line_idx = match &f.app.overlay {
        Some(Overlay::ContextMenu(m)) => m
            .entries
            .iter()
            .position(
                |e| matches!(e, srcscope::tui::app::context_menu::MenuEntry::Item { label, .. } if label == "Line…"),
            )
            .unwrap(),
        _ => panic!("expected Go menu"),
    };
    let (ml_r, ml_t) = f.region(|t| matches!(t, srcscope::tui::app::HitTarget::ContextMenuList { depth: 0, .. }));
    let srcscope::tui::app::HitTarget::ContextMenuList { first, .. } = ml_t else { unreachable!() };
    f.click(ml_r.x + 2, ml_r.y + (line_idx - first) as u16);
    assert!(f.app.prompt.is_some());
    f.keys("notanumber");
    f.key(KeyCode::Enter);
    assert!(toast(&f).contains("invalid line number: notanumber"), "got: {}", toast(&f));

    // 3. Filter click retention: clicking outside a live Filter prompt keeps the typed filter.
    f.keys("5Gww");
    f.keys("gr");
    assert!(f.pump(|a| !a.drawer.refs.busy && !a.drawer.refs.hits.is_empty(), 10));
    f.render(W, H);
    f.keys("/");
    f.keys("main");
    assert!(f.app.prompt.is_some());
    let (cx, cy) = f.code_cell(1, 2);
    f.click(cx, cy);
    assert!(f.app.prompt.is_none());
    assert_eq!(f.app.drawer.refs.filter, "main", "clicking outside a live Filter prompt must keep its filter");
}

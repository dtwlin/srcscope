//! Color themes, custom TOML loading, `[ui.theme_overrides]`, and terminal color capability
//! handling.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;

use ratatui::style::{Color, Modifier, Style};

use crate::model::HighlightKind;
use crate::nav::buffer::read_regular_text;
use crate::text::sanitize_inline;

/// Maximum size of a single custom theme TOML file (64 KiB).
const MAX_THEME_FILE_BYTES: u64 = 64 * 1024;
/// Maximum number of directory entries inspected under `themes/`.
const MAX_THEME_DIR_ENTRIES: usize = 256;
/// Maximum number of custom themes listed in pickers.
const MAX_CUSTOM_THEMES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMode {
    TrueColor,
    Ansi256,
    Ansi16,
    /// `NO_COLOR`: styling by modifiers only.
    Mono,
}

impl ColorMode {
    /// Resolves the color mode from `NO_COLOR`, the config value, and the environment.
    pub fn detect(configured: &str) -> ColorMode {
        Self::detect_with(configured, &|k| std::env::var_os(k))
    }

    /// [`ColorMode::detect`] with injectable environment lookup (for tests).
    pub fn detect_with(configured: &str, env: &dyn Fn(&str) -> Option<OsString>) -> ColorMode {
        if env("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            return ColorMode::Mono;
        }
        match configured {
            "truecolor" | "24bit" => return ColorMode::TrueColor,
            "256" => return ColorMode::Ansi256,
            "ansi16" | "16" => return ColorMode::Ansi16,
            _ => {}
        }
        let var = |k: &str| env(k).and_then(|v| v.into_string().ok()).unwrap_or_default();
        let (colorterm, term, program) = (var("COLORTERM"), var("TERM"), var("TERM_PROGRAM"));
        if matches!(colorterm.as_str(), "truecolor" | "24bit")
            || term.ends_with("-direct")
            || matches!(term.as_str(), "xterm-kitty" | "wezterm" | "alacritty" | "xterm-ghostty")
            || term.starts_with("foot")
            || matches!(program.as_str(), "iTerm.app" | "WezTerm" | "vscode" | "ghostty")
            || env("WT_SESSION").is_some()
        {
            ColorMode::TrueColor
        } else if term.contains("256color") {
            ColorMode::Ansi256
        } else {
            ColorMode::Ansi16
        }
    }
}

/// All 8 built-in theme names (`ansi` is always the default).
pub const THEME_NAMES: [&str; 8] = [
    "ansi",
    "tokyonight",
    "catppuccin-latte",
    "catppuccin-mocha",
    "gruvbox-dark",
    "nord",
    "solarized-light",
    "high-contrast",
];

/// Compact width (columns) of the live top-right theme switcher popup.
pub const THEME_PICKER_WIDTH: u16 = 34;

/// Validates a theme name (prevents path traversal when resolving `<themes_dir>/<name>.toml`).
pub fn is_valid_theme_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    if name.contains("..") {
        return false;
    }
    bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Lists all built-in themes followed by sorted, valid custom `*.toml` themes in `themes_dir`.
pub fn list_themes(themes_dir: Option<&Path>) -> Vec<String> {
    let mut out: Vec<String> = THEME_NAMES.iter().map(|&s| s.to_string()).collect();
    let Some(dir) = themes_dir else { return out };
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    let mut custom = Vec::new();
    for entry in rd.take(MAX_THEME_DIR_ENTRIES).flatten() {
        if custom.len() >= MAX_CUSTOM_THEMES {
            break;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        if !is_valid_theme_name(stem) || THEME_NAMES.contains(&stem) {
            continue;
        }
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= MAX_THEME_FILE_BYTES) {
            custom.push(stem.to_string());
        }
    }
    custom.sort();
    custom.dedup();
    out.extend(custom);
    out
}

#[derive(Clone, Debug)]
pub struct Theme {
    pub name: String,
    pub base: Style,
    pub dim: Style,
    pub gutter: Style,
    pub gutter_current: Style,
    pub cursor_line: Style,
    pub selection: Style,
    pub search: Style,
    pub word: Style,
    pub border: Style,
    pub border_focus: Style,
    pub title: Style,
    pub title_focus: Style,
    pub status: Style,
    pub status_mode: Style,
    pub info: Style,
    pub warn: Style,
    pub error: Style,
    pub popup: Style,
    pub list_selected: Style,
    pub matched: Style,
    pub suspicious: Style,
    pub heuristic: Style,
    pub sticky: Style,
    syntax: [Style; 26],
}

impl Theme {
    pub fn syntax(&self, kind: HighlightKind) -> Style {
        self.syntax[kind as usize]
    }

    /// Builds a built-in theme by name for a color mode (no custom dir or overrides).
    pub fn named(name: &str, mode: ColorMode) -> (Theme, Option<String>) {
        Self::resolve(name, mode, None, &HashMap::new())
    }

    /// Resolves a built-in or custom `<themes_dir>/<name>.toml` theme, applies
    /// `[ui.theme_overrides]`, and adapts to `mode`. ANSI-16 terminals always get the
    /// terminal-native `ansi` theme because their palettes are user-remapped.
    pub fn resolve(
        name: &str,
        mode: ColorMode,
        themes_dir: Option<&Path>,
        overrides: &HashMap<String, String>,
    ) -> (Theme, Option<String>) {
        if mode == ColorMode::Mono {
            return (mono(), None);
        }
        let mut notes: Vec<String> = Vec::new();
        let mut theme = if name == "ansi" {
            ansi()
        } else if mode == ColorMode::Ansi16 {
            return (
                ansi(),
                Some(format!(
                    "theme '{}' needs a 256-color or truecolor terminal; using 'ansi'",
                    sanitize_inline(name)
                )),
            );
        } else if let Some(t) = builtin(name) {
            t
        } else if is_valid_theme_name(name)
            && let Some(dir) = themes_dir
        {
            let path = dir.join(format!("{name}.toml"));
            match load_custom_theme(name, &path, &mut notes) {
                Some(t) => t,
                None => {
                    notes.push(format!("unknown theme '{}'; using 'ansi'", sanitize_inline(name)));
                    ansi()
                }
            }
        } else {
            notes.push(format!("unknown theme '{}'; using 'ansi'", sanitize_inline(name)));
            ansi()
        };

        if !overrides.is_empty() {
            apply_override_map(&mut theme, overrides, "ui.theme_overrides", &mut notes);
        }
        if mode == ColorMode::Ansi256 {
            theme = theme.quantized();
        }
        let note = if notes.is_empty() { None } else { Some(notes.join("; ")) };
        (theme, note)
    }

    /// Returns a slice of all 26 syntax highlight styles (for verification/tests).
    pub fn syntax_styles(&self) -> &[Style; 26] {
        &self.syntax
    }

    /// Quantizes all RGB colors strictly into xterm `16..=255` and ensures no foreground
    /// collapses onto its effective background (`fg != bg`).
    pub fn quantized(mut self) -> Theme {
        let q = |s: Style| Style { fg: s.fg.map(to_256), bg: s.bg.map(to_256), ..s };
        for s in [
            &mut self.base,
            &mut self.dim,
            &mut self.gutter,
            &mut self.gutter_current,
            &mut self.cursor_line,
            &mut self.selection,
            &mut self.search,
            &mut self.word,
            &mut self.border,
            &mut self.border_focus,
            &mut self.title,
            &mut self.title_focus,
            &mut self.status,
            &mut self.status_mode,
            &mut self.info,
            &mut self.warn,
            &mut self.error,
            &mut self.popup,
            &mut self.list_selected,
            &mut self.matched,
            &mut self.suspicious,
            &mut self.heuristic,
            &mut self.sticky,
        ] {
            *s = q(*s);
        }
        for s in &mut self.syntax {
            *s = q(*s);
        }

        // Guard base foreground against base background first.
        guard_fg_bg(&mut self.base, None, None);
        let base_bg = self.base.bg;
        let base_fg = self.base.fg;
        guard_fg_bg(&mut self.popup, base_bg, base_fg);
        let popup_bg = self.popup.bg.or(base_bg);
        guard_fg_bg(&mut self.status, base_bg, base_fg);
        let status_bg = self.status.bg.or(base_bg);

        for s in [
            &mut self.dim,
            &mut self.gutter,
            &mut self.gutter_current,
            &mut self.cursor_line,
            &mut self.selection,
            &mut self.search,
            &mut self.word,
            &mut self.border,
            &mut self.border_focus,
            &mut self.title,
            &mut self.title_focus,
            &mut self.suspicious,
            &mut self.sticky,
        ] {
            guard_fg_bg(s, base_bg, base_fg);
        }
        for s in [&mut self.list_selected, &mut self.matched] {
            guard_fg_bg(s, popup_bg, base_fg);
        }
        for s in [&mut self.status_mode, &mut self.info, &mut self.warn, &mut self.error, &mut self.heuristic] {
            guard_fg_bg(s, status_bg, base_fg);
        }
        for s in &mut self.syntax {
            guard_fg_bg(s, base_bg, base_fg);
        }

        // Keep selection & list highlight distinguishable when quantization merges backgrounds.
        if self.selection.bg == self.base.bg {
            self.selection = self.selection.add_modifier(Modifier::REVERSED);
        }
        if self.list_selected.bg == self.popup.bg {
            self.list_selected = self.list_selected.add_modifier(Modifier::REVERSED);
        }
        self
    }

    fn apply_slot(&mut self, key: &str, spec: StyleSpec) -> bool {
        let patch = |s: &mut Style| {
            if let Some(fg) = spec.fg {
                s.fg = Some(fg);
            }
            if let Some(bg) = spec.bg {
                s.bg = Some(bg);
            }
            if !spec.add.is_empty() {
                *s = s.add_modifier(spec.add);
            }
        };
        let target = match key {
            "bg" => {
                if let Some(c) = spec.fg.or(spec.bg) {
                    self.base.bg = Some(c);
                    return true;
                }
                return false;
            }
            "fg" => {
                if let Some(c) = spec.fg.or(spec.bg) {
                    self.base.fg = Some(c);
                    return true;
                }
                return false;
            }
            "base" => &mut self.base,
            "dim" => &mut self.dim,
            "gutter" => &mut self.gutter,
            "gutter_current" => &mut self.gutter_current,
            "cursor_line" => &mut self.cursor_line,
            "selection" => &mut self.selection,
            "search" => &mut self.search,
            "word" => &mut self.word,
            "border" => &mut self.border,
            "border_focus" => &mut self.border_focus,
            "title" => &mut self.title,
            "title_focus" => &mut self.title_focus,
            "status" => &mut self.status,
            "status_mode" => &mut self.status_mode,
            "info" => &mut self.info,
            "warn" => &mut self.warn,
            "error" => &mut self.error,
            "popup" => &mut self.popup,
            "list_selected" => &mut self.list_selected,
            "matched" => &mut self.matched,
            "suspicious" => &mut self.suspicious,
            "heuristic" => &mut self.heuristic,
            "sticky" => &mut self.sticky,
            _ => {
                if let Some(k) = parse_highlight_kind(key) {
                    &mut self.syntax[k as usize]
                } else {
                    return false;
                }
            }
        };
        patch(target);
        true
    }
}

fn guard_fg_bg(style: &mut Style, fallback_bg: Option<Color>, fallback_fg: Option<Color>) {
    let Some(bg) = style.bg.or(fallback_bg) else { return };
    if style.fg == Some(bg) {
        let replacement = match fallback_fg {
            Some(c) if c != bg => c,
            _ => {
                if is_light_color(bg) {
                    Color::Indexed(16)
                } else {
                    Color::Indexed(231)
                }
            }
        };
        style.fg = Some(replacement);
    }
}

fn is_light_color(c: Color) -> bool {
    let (r, g, b) = match c {
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Indexed(i) => xterm_to_rgb(i),
        Color::White | Color::Gray | Color::Yellow | Color::LightYellow | Color::LightCyan | Color::LightGreen => {
            return true;
        }
        _ => return false,
    };
    let luma = 299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b);
    luma >= 128_000
}

fn xterm_to_rgb(i: u8) -> (u8, u8, u8) {
    if i < 16 {
        return match i {
            0 => (0, 0, 0),
            7 => (192, 192, 192),
            8 => (128, 128, 128),
            15 => (255, 255, 255),
            _ => (128, 128, 128),
        };
    }
    if i >= 232 {
        let v = 8 + (i - 232) * 10;
        return (v, v, v);
    }
    let idx = i - 16;
    let level = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
    (level(idx / 36), level((idx / 6) % 6), level(idx % 6))
}

#[derive(Clone, Copy, Default)]
struct StyleSpec {
    fg: Option<Color>,
    bg: Option<Color>,
    add: Modifier,
}

fn parse_style_spec(raw: &str) -> Option<StyleSpec> {
    let mut spec = StyleSpec::default();
    let mut any = false;
    for tok in raw.split_whitespace() {
        let low = tok.to_ascii_lowercase();
        match low.as_str() {
            "bold" => spec.add |= Modifier::BOLD,
            "italic" => spec.add |= Modifier::ITALIC,
            "dim" => spec.add |= Modifier::DIM,
            "underline" | "underlined" => spec.add |= Modifier::UNDERLINED,
            "reverse" | "reversed" => spec.add |= Modifier::REVERSED,
            _ if low.starts_with("bg:") => {
                spec.bg = Some(parse_color(&low[3..])?);
            }
            _ if low.starts_with("fg:") => {
                spec.fg = Some(parse_color(&low[3..])?);
            }
            _ => {
                spec.fg = Some(parse_color(&low)?);
            }
        }
        any = true;
    }
    any.then_some(spec)
}

fn parse_color(s: &str) -> Option<Color> {
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let v = u32::from_str_radix(hex, 16).ok()?;
            return Some(rgb(v));
        }
        if hex.len() == 3 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()?;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()?;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()?;
            return Some(Color::Rgb(r * 17, g * 17, b * 17));
        }
        return None;
    }
    if let Ok(idx) = s.parse::<u8>() {
        // Reject 0..=15 as numeric indices because terminals remap them; use named ANSI instead.
        return (idx >= 16).then_some(Color::Indexed(idx));
    }
    match s {
        "reset" => Some(Color::Reset),
        "black" => Some(Color::Black),
        "red" => Some(Color::Red),
        "green" => Some(Color::Green),
        "yellow" => Some(Color::Yellow),
        "blue" => Some(Color::Blue),
        "magenta" => Some(Color::Magenta),
        "cyan" => Some(Color::Cyan),
        "gray" | "grey" => Some(Color::Gray),
        "darkgray" | "darkgrey" | "dark_gray" => Some(Color::DarkGray),
        "lightred" | "light_red" => Some(Color::LightRed),
        "lightgreen" | "light_green" => Some(Color::LightGreen),
        "lightyellow" | "light_yellow" => Some(Color::LightYellow),
        "lightblue" | "light_blue" => Some(Color::LightBlue),
        "lightmagenta" | "light_magenta" => Some(Color::LightMagenta),
        "lightcyan" | "light_cyan" => Some(Color::LightCyan),
        "white" => Some(Color::White),
        _ => None,
    }
}

fn parse_highlight_kind(key: &str) -> Option<HighlightKind> {
    use HighlightKind::*;
    let k = key.strip_prefix("syntax.").unwrap_or(key);
    Some(match k {
        "comment" => Comment,
        "doc_comment" | "comment.doc" => DocComment,
        "string" => String,
        "escape" | "string.escape" => Escape,
        "number" => Number,
        "constant" => Constant,
        "keyword" => Keyword,
        "keyword_control" | "keyword.control" => KeywordControl,
        "function" => Function,
        "method" | "function.method" => Method,
        "macro" | "function.macro" => Macro,
        "type" => Type,
        "type_builtin" | "type.builtin" => TypeBuiltin,
        "attribute" => Attribute,
        "field" | "property" => Field,
        "parameter" | "variable.parameter" => Parameter,
        "variable" => Variable,
        "variable_builtin" | "variable.builtin" => VariableBuiltin,
        "operator" => Operator,
        "punctuation" => Punctuation,
        "namespace" | "module" => Namespace,
        "label" => Label,
        "tag" => Tag,
        "instruction" => Instruction,
        "register" => Register,
        "directive" => Directive,
        _ => return None,
    })
}

fn apply_override_map(theme: &mut Theme, map: &HashMap<String, String>, source: &str, notes: &mut Vec<String>) {
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    for k in keys {
        let v = &map[k];
        match parse_style_spec(v) {
            Some(spec) => {
                if !theme.apply_slot(k, spec) && notes.len() < 4 {
                    notes.push(format!("{source}: unknown style key '{}'", sanitize_inline(k)));
                }
            }
            None if notes.len() < 4 => {
                notes.push(format!("{source}: invalid color '{}' for '{}'", sanitize_inline(v), sanitize_inline(k)));
            }
            None => {}
        }
    }
}

fn load_custom_theme(name: &str, path: &Path, notes: &mut Vec<String>) -> Option<Theme> {
    let (bytes, _) = match read_regular_text(path, MAX_THEME_FILE_BYTES) {
        Ok(Some(v)) => v,
        Ok(None) => return None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            notes.push(format!("theme '{name}': {e}"));
            return None;
        }
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(s) => s,
        Err(_) => {
            notes.push(format!("theme '{name}': file is not valid UTF-8"));
            return None;
        }
    };
    let table = match text.parse::<toml::Table>() {
        Ok(t) => t,
        Err(e) => {
            let line = e.to_string().lines().next().unwrap_or("invalid TOML").trim().to_string();
            notes.push(format!("theme '{name}': {line}"));
            return None;
        }
    };
    let base_name = table.get("base").and_then(|v| v.as_str()).unwrap_or("tokyonight");
    let (mut pal, default_light) = builtin_palette(base_name).unwrap_or((TOKYONIGHT, false));
    let mut use_ansi_base = base_name == "ansi" && !table.contains_key("palette");
    let light = table.get("light").and_then(|v| v.as_bool()).unwrap_or(default_light);

    let mut apply_pal_key = |k: &str, v: &toml::Value, notes: &mut Vec<String>| -> bool {
        let slot = match k {
            "bg" => &mut pal.bg,
            "bg_alt" => &mut pal.bg_alt,
            "line" => &mut pal.line,
            "sel" => &mut pal.sel,
            "fg" => &mut pal.fg,
            "dim" => &mut pal.dim,
            "comment" => &mut pal.comment,
            "accent" => &mut pal.accent,
            "red" => &mut pal.red,
            "orange" => &mut pal.orange,
            "yellow" => &mut pal.yellow,
            "green" => &mut pal.green,
            "teal" => &mut pal.teal,
            "cyan" => &mut pal.cyan,
            "blue" => &mut pal.blue,
            "purple" => &mut pal.purple,
            _ => return false,
        };
        if let Some(s) = v.as_str()
            && let Some(c) = parse_color(&s.trim().to_ascii_lowercase())
        {
            *slot = c;
            use_ansi_base = false;
        } else if notes.len() < 4 {
            notes.push(format!("theme '{name}': invalid palette color for '{}'", sanitize_inline(k)));
        }
        true
    };

    if let Some(toml::Value::Table(pt)) = table.get("palette") {
        for (k, v) in pt {
            if !apply_pal_key(k, v, notes) && notes.len() < 4 {
                notes.push(format!("theme '{name}': unknown palette key '{}'", sanitize_inline(k)));
            }
        }
    }

    let mut theme = if use_ansi_base { ansi() } else { from_palette(name, &pal, light) };
    theme.name = name.to_string();

    let mut overrides = HashMap::new();
    for section in ["colors", "syntax", "overrides"] {
        if let Some(toml::Value::Table(st)) = table.get(section) {
            for (k, v) in st {
                if let Some(s) = v.as_str() {
                    overrides.insert(k.clone(), s.to_string());
                } else if notes.len() < 4 {
                    notes.push(format!("theme '{name}': [{section}] '{}' must be a string", sanitize_inline(k)));
                }
            }
        }
    }
    // Also allow concise top-level palette/override entries.
    for (k, v) in &table {
        if matches!(k.as_str(), "base" | "light" | "name" | "palette" | "colors" | "syntax" | "overrides") {
            continue;
        }
        if let Some(s) = v.as_str() {
            overrides.insert(k.clone(), s.to_string());
        } else if notes.len() < 4 {
            notes.push(format!("theme '{name}': '{}' must be a string", sanitize_inline(k)));
        }
    }
    if !overrides.is_empty() {
        let src = format!("theme '{name}'");
        apply_override_map(&mut theme, &overrides, &src, notes);
    }
    Some(theme)
}

fn builtin(name: &str) -> Option<Theme> {
    let (pal, light) = builtin_palette(name)?;
    Some(from_palette(name, &pal, light))
}

fn builtin_palette(name: &str) -> Option<(Palette, bool)> {
    Some(match name {
        "tokyonight" => (TOKYONIGHT, false),
        "catppuccin-latte" => (LATTE, true),
        "catppuccin-mocha" => (MOCHA, false),
        "gruvbox-dark" => (GRUVBOX_DARK, false),
        "nord" => (NORD, false),
        "solarized-light" => (SOLARIZED_LIGHT, true),
        "high-contrast" => (HIGH_CONTRAST, false),
        _ => return None,
    })
}

/// Maps an RGB color to the xterm 256-color cube or grayscale ramp (never 0-15, which
/// terminals remap).
pub fn to_256(c: Color) -> Color {
    let Color::Rgb(r, g, b) = c else { return c };
    let level = |v: u8| -> u8 {
        if v < 48 {
            0
        } else if v < 115 {
            1
        } else {
            ((v as u16 - 35) / 40) as u8
        }
    };
    let (lr, lg, lb) = (level(r), level(g), level(b));
    let cube_val = |l: u8| if l == 0 { 0 } else { 55 + 40 * l as i32 };
    let cube_idx = 16 + 36 * lr + 6 * lg + lb;
    let dist = |cr: i32, cg: i32, cb: i32| {
        let (dr, dg, db) = (r as i32 - cr, g as i32 - cg, b as i32 - cb);
        dr * dr + dg * dg + db * db
    };
    let cube_d = dist(cube_val(lr), cube_val(lg), cube_val(lb));
    let avg = (r as i32 + g as i32 + b as i32) / 3;
    let gray_i = ((avg - 8).max(0) / 10).min(23);
    let gv = 8 + 10 * gray_i;
    if dist(gv, gv, gv) < cube_d { Color::Indexed(232 + gray_i as u8) } else { Color::Indexed(cube_idx) }
}

#[derive(Clone, Copy)]
struct Palette {
    bg: Color,
    bg_alt: Color,
    line: Color,
    sel: Color,
    fg: Color,
    dim: Color,
    comment: Color,
    accent: Color,
    red: Color,
    orange: Color,
    yellow: Color,
    green: Color,
    teal: Color,
    cyan: Color,
    blue: Color,
    purple: Color,
}

const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

const TOKYONIGHT: Palette = Palette {
    bg: rgb(0x1a1b26),
    bg_alt: rgb(0x16161e),
    line: rgb(0x292e42),
    sel: rgb(0x283457),
    fg: rgb(0xc0caf5),
    dim: rgb(0x737aa2),
    comment: rgb(0x565f89),
    accent: rgb(0x7aa2f7),
    red: rgb(0xf7768e),
    orange: rgb(0xff9e64),
    yellow: rgb(0xe0af68),
    green: rgb(0x9ece6a),
    teal: rgb(0x1abc9c),
    cyan: rgb(0x7dcfff),
    blue: rgb(0x7aa2f7),
    purple: rgb(0xbb9af7),
};

const LATTE: Palette = Palette {
    bg: rgb(0xeff1f5),
    bg_alt: rgb(0xe6e9ef),
    line: rgb(0xdce0e8),
    sel: rgb(0xbcc0cc),
    fg: rgb(0x4c4f69),
    dim: rgb(0x6c6f85),
    comment: rgb(0x8c8fa1),
    accent: rgb(0x1e66f5),
    red: rgb(0xd20f39),
    orange: rgb(0xfe640b),
    yellow: rgb(0xdf8e1d),
    green: rgb(0x40a02b),
    teal: rgb(0x179299),
    cyan: rgb(0x04a5e5),
    blue: rgb(0x1e66f5),
    purple: rgb(0x8839ef),
};

const MOCHA: Palette = Palette {
    bg: rgb(0x1e1e2e),
    bg_alt: rgb(0x181825),
    line: rgb(0x313244),
    sel: rgb(0x45475a),
    fg: rgb(0xcdd6f4),
    dim: rgb(0xa6adc8),
    comment: rgb(0x6c7086),
    accent: rgb(0x89b4fa),
    red: rgb(0xf38ba8),
    orange: rgb(0xfab387),
    yellow: rgb(0xf9e2af),
    green: rgb(0xa6e3a1),
    teal: rgb(0x94e2d5),
    cyan: rgb(0x89dceb),
    blue: rgb(0x89b4fa),
    purple: rgb(0xcba6f7),
};

const GRUVBOX_DARK: Palette = Palette {
    bg: rgb(0x282828),
    bg_alt: rgb(0x1d2021),
    line: rgb(0x3c3836),
    sel: rgb(0x504945),
    fg: rgb(0xebdbb2),
    dim: rgb(0xbdae93),
    comment: rgb(0x928374),
    accent: rgb(0xfabd2f),
    red: rgb(0xfb4934),
    orange: rgb(0xfe8019),
    yellow: rgb(0xfabd2f),
    green: rgb(0xb8bb26),
    teal: rgb(0x8ec07c),
    cyan: rgb(0x83a598),
    blue: rgb(0x83a598),
    purple: rgb(0xd3869b),
};

const NORD: Palette = Palette {
    bg: rgb(0x2e3440),
    bg_alt: rgb(0x242933),
    line: rgb(0x3b4252),
    sel: rgb(0x434c5e),
    fg: rgb(0xeceff4),
    dim: rgb(0xd8dee9),
    comment: rgb(0x616e88),
    accent: rgb(0x88c0d0),
    red: rgb(0xbf616a),
    orange: rgb(0xd08770),
    yellow: rgb(0xebcb8b),
    green: rgb(0xa3be8c),
    teal: rgb(0x8fbcbb),
    cyan: rgb(0x88c0d0),
    blue: rgb(0x81a1c1),
    purple: rgb(0xb48ead),
};

const SOLARIZED_LIGHT: Palette = Palette {
    bg: rgb(0xfdf6e3),
    bg_alt: rgb(0xeee8d5),
    line: rgb(0xe5dec9),
    sel: rgb(0xd3cbb7),
    fg: rgb(0x657b83),
    dim: rgb(0x586e75),
    comment: rgb(0x93a1a1),
    accent: rgb(0x268bd2),
    red: rgb(0xdc322f),
    orange: rgb(0xcb4b16),
    yellow: rgb(0xb58900),
    green: rgb(0x859900),
    teal: rgb(0x2aa198),
    cyan: rgb(0x2aa198),
    blue: rgb(0x268bd2),
    purple: rgb(0x6c71c4),
};

const HIGH_CONTRAST: Palette = Palette {
    bg: rgb(0x000000),
    bg_alt: rgb(0x121212),
    line: rgb(0x262626),
    sel: rgb(0x005fcc),
    fg: rgb(0xffffff),
    dim: rgb(0xd4d4d4),
    comment: rgb(0x9e9e9e),
    accent: rgb(0xffff00),
    red: rgb(0xff5555),
    orange: rgb(0xff9900),
    yellow: rgb(0xffff55),
    green: rgb(0x55ff55),
    teal: rgb(0x00ffcc),
    cyan: rgb(0x55ffff),
    blue: rgb(0x66b2ff),
    purple: rgb(0xff77ff),
};

fn syntax_table(f: impl Fn(HighlightKind) -> Style) -> [Style; 26] {
    use HighlightKind::*;
    let all = [
        Comment,
        DocComment,
        String,
        Escape,
        Number,
        Constant,
        Keyword,
        KeywordControl,
        Function,
        Method,
        Macro,
        Type,
        TypeBuiltin,
        Attribute,
        Field,
        Parameter,
        Variable,
        VariableBuiltin,
        Operator,
        Punctuation,
        Namespace,
        Label,
        Tag,
        Instruction,
        Register,
        Directive,
    ];
    let mut out = [Style::default(); 26];
    for k in all {
        out[k as usize] = f(k);
    }
    out
}

fn from_palette(name: &str, p: &Palette, light: bool) -> Theme {
    use HighlightKind::*;
    let fg = |c: Color| Style::default().fg(c);
    let base = Style::default().fg(p.fg).bg(p.bg);
    let syntax = syntax_table(|k| match k {
        Comment => fg(p.comment).add_modifier(Modifier::ITALIC),
        DocComment => fg(p.dim).add_modifier(Modifier::ITALIC),
        String => fg(p.green),
        Escape => fg(p.orange),
        Number | Constant => fg(p.orange),
        Keyword => fg(p.purple),
        KeywordControl => fg(p.purple).add_modifier(Modifier::BOLD),
        Function | Method => fg(p.blue),
        Macro => fg(p.teal),
        Type | TypeBuiltin => fg(if light { p.yellow } else { p.cyan }),
        Attribute => fg(p.yellow),
        Field => fg(p.teal),
        Parameter => fg(p.orange),
        Variable => fg(p.fg),
        VariableBuiltin => fg(p.red),
        Operator => fg(p.cyan),
        Punctuation => fg(p.dim),
        Namespace => fg(p.yellow),
        Label => fg(p.yellow).add_modifier(Modifier::BOLD),
        Tag => fg(p.red),
        Instruction => fg(p.purple),
        Register => fg(p.orange),
        Directive => fg(p.teal),
    });
    Theme {
        name: name.to_string(),
        base,
        dim: fg(p.dim).bg(p.bg),
        gutter: fg(p.comment).bg(p.bg),
        gutter_current: fg(p.yellow).bg(p.line).add_modifier(Modifier::BOLD),
        cursor_line: Style::default().bg(p.line),
        selection: Style::default().bg(p.sel),
        search: Style::default().fg(p.bg).bg(p.yellow),
        word: Style::default().add_modifier(Modifier::UNDERLINED),
        border: fg(p.comment).bg(p.bg),
        border_focus: fg(p.accent).bg(p.bg).add_modifier(Modifier::BOLD),
        title: fg(p.dim).bg(p.bg),
        title_focus: fg(p.bg).bg(p.accent).add_modifier(Modifier::BOLD),
        status: fg(p.fg).bg(p.bg_alt),
        status_mode: fg(p.bg).bg(p.accent).add_modifier(Modifier::BOLD),
        info: fg(p.cyan).bg(p.bg_alt),
        warn: fg(p.yellow).bg(p.bg_alt).add_modifier(Modifier::BOLD),
        error: fg(p.red).bg(p.bg_alt).add_modifier(Modifier::BOLD),
        popup: fg(p.fg).bg(p.bg_alt),
        list_selected: Style::default().bg(p.sel).add_modifier(Modifier::BOLD),
        matched: fg(p.orange).add_modifier(Modifier::BOLD),
        suspicious: fg(p.bg).bg(p.red).add_modifier(Modifier::BOLD),
        heuristic: fg(p.yellow).bg(p.bg_alt),
        sticky: Style::default().bg(p.bg_alt).add_modifier(Modifier::BOLD),
        syntax,
    }
}

fn ansi() -> Theme {
    use HighlightKind::*;
    let fg = |c: Color| Style::default().fg(c);
    let syntax = syntax_table(|k| match k {
        Comment | DocComment => fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
        String => fg(Color::Green),
        Escape | Number | Constant => fg(Color::Cyan),
        Keyword => fg(Color::Magenta),
        KeywordControl => fg(Color::Magenta).add_modifier(Modifier::BOLD),
        Function | Method => fg(Color::Blue),
        Macro => fg(Color::LightCyan),
        Type | TypeBuiltin => fg(Color::Yellow),
        Attribute | Namespace => fg(Color::LightYellow),
        Field | Parameter | Variable | Operator | Punctuation => Style::default(),
        VariableBuiltin => fg(Color::Red),
        Label => fg(Color::Yellow).add_modifier(Modifier::BOLD),
        Tag => fg(Color::Red),
        Instruction => fg(Color::Magenta),
        Register => fg(Color::Cyan),
        Directive => fg(Color::LightBlue),
    });
    let reversed = Style::default().add_modifier(Modifier::REVERSED);
    Theme {
        name: "ansi".into(),
        base: Style::default(),
        dim: fg(Color::DarkGray),
        gutter: fg(Color::DarkGray),
        gutter_current: fg(Color::Yellow).add_modifier(Modifier::BOLD),
        cursor_line: Style::default(),
        selection: reversed,
        search: fg(Color::Black).bg(Color::Yellow),
        word: Style::default().add_modifier(Modifier::UNDERLINED),
        border: fg(Color::DarkGray),
        border_focus: fg(Color::Blue).add_modifier(Modifier::BOLD),
        title: fg(Color::DarkGray),
        title_focus: reversed.add_modifier(Modifier::BOLD),
        status: Style::default(),
        status_mode: reversed.add_modifier(Modifier::BOLD),
        info: fg(Color::Cyan),
        warn: fg(Color::Yellow).add_modifier(Modifier::BOLD),
        error: fg(Color::Red).add_modifier(Modifier::BOLD),
        popup: Style::default(),
        list_selected: reversed,
        matched: fg(Color::Yellow).add_modifier(Modifier::BOLD),
        suspicious: fg(Color::White).bg(Color::Red).add_modifier(Modifier::BOLD),
        heuristic: fg(Color::Yellow),
        sticky: Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        syntax,
    }
}

fn mono() -> Theme {
    use HighlightKind::*;
    let m = |md: Modifier| Style::default().add_modifier(md);
    let syntax = syntax_table(|k| match k {
        Comment | DocComment => m(Modifier::DIM),
        Keyword | KeywordControl | Label | Instruction => m(Modifier::BOLD),
        Function | Method | Macro => m(Modifier::UNDERLINED),
        String => m(Modifier::ITALIC),
        _ => Style::default(),
    });
    let reversed = m(Modifier::REVERSED);
    Theme {
        name: "mono".into(),
        base: Style::default(),
        dim: m(Modifier::DIM),
        gutter: m(Modifier::DIM),
        gutter_current: m(Modifier::BOLD),
        cursor_line: Style::default(),
        selection: reversed,
        search: reversed.add_modifier(Modifier::BOLD),
        word: m(Modifier::UNDERLINED),
        border: Style::default(),
        border_focus: m(Modifier::BOLD),
        title: Style::default(),
        title_focus: reversed.add_modifier(Modifier::BOLD),
        status: reversed,
        status_mode: m(Modifier::BOLD),
        info: Style::default(),
        warn: m(Modifier::BOLD),
        error: m(Modifier::BOLD | Modifier::UNDERLINED),
        popup: Style::default(),
        list_selected: reversed,
        matched: m(Modifier::BOLD | Modifier::UNDERLINED),
        suspicious: reversed.add_modifier(Modifier::BOLD),
        heuristic: m(Modifier::BOLD),
        sticky: m(Modifier::BOLD | Modifier::UNDERLINED),
        syntax,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantizes_all_eight_themes_with_contrast_guard() {
        assert_eq!(THEME_NAMES.len(), 8);
        assert_eq!(to_256(Color::Rgb(0, 0, 0)), Color::Indexed(16));
        assert_eq!(to_256(Color::Rgb(255, 255, 255)), Color::Indexed(231));
        assert_eq!(to_256(Color::Rgb(0x80, 0x80, 0x80)), Color::Indexed(244));
        for t in THEME_NAMES {
            let (th, note) = Theme::named(t, ColorMode::Ansi256);
            assert!(note.is_none(), "{t}: unexpected note {note:?}");
            let base_bg = th.base.bg;
            for s in th.syntax_styles() {
                if let (Some(fg), Some(bg)) = (s.fg, s.bg.or(base_bg)) {
                    assert_ne!(fg, bg, "{t}: syntax fg collided with bg ({fg:?})");
                }
                for c in [s.fg, s.bg].into_iter().flatten() {
                    assert!(!matches!(c, Color::Rgb(..)), "{t}: unquantized RGB");
                    if let Color::Indexed(i) = c {
                        assert!(i >= 16, "{t}: indexed color {i} is user-remappable");
                    }
                }
            }
            for s in [
                th.base,
                th.dim,
                th.gutter,
                th.gutter_current,
                th.search,
                th.border,
                th.border_focus,
                th.title,
                th.title_focus,
                th.status,
                th.status_mode,
                th.info,
                th.warn,
                th.error,
                th.popup,
                th.suspicious,
                th.heuristic,
            ] {
                if let (Some(fg), Some(bg)) = (s.fg, s.bg) {
                    assert_ne!(fg, bg, "{t}: UI fg collided with bg ({fg:?})");
                }
            }
        }
    }

    #[test]
    fn contrast_guard_separates_forced_collision() {
        let mut ov = HashMap::new();
        ov.insert("bg".into(), "#1a1b26".into());
        ov.insert("keyword".into(), "#1a1b27".into()); // quantizes to same xterm cell
        let (th, _) = Theme::resolve("tokyonight", ColorMode::Ansi256, None, &ov);
        assert_ne!(th.syntax(HighlightKind::Keyword).fg, th.base.bg);
    }

    #[test]
    fn no_color_empty_vs_non_empty() {
        let empty = |k: &str| match k {
            "NO_COLOR" => Some(OsString::from("")),
            "COLORTERM" => Some(OsString::from("truecolor")),
            _ => None,
        };
        assert_eq!(ColorMode::detect_with("auto", &empty), ColorMode::TrueColor);
        let set = |k: &str| match k {
            "NO_COLOR" => Some(OsString::from("1")),
            "COLORTERM" => Some(OsString::from("truecolor")),
            _ => None,
        };
        assert_eq!(ColorMode::detect_with("truecolor", &set), ColorMode::Mono);
    }

    #[test]
    fn ansi16_and_mono_fallbacks() {
        let (t, note) = Theme::named("tokyonight", ColorMode::Ansi16);
        assert_eq!(t.name, "ansi");
        assert!(note.is_some());
        let (t, note) = Theme::named("tokyonight", ColorMode::Mono);
        assert_eq!(t.name, "mono");
        assert!(note.is_none());
        let (t, note) = Theme::named("nope", ColorMode::TrueColor);
        assert_eq!(t.name, "ansi");
        assert!(note.unwrap().contains("unknown theme"));
        assert_eq!(Theme::named("catppuccin-latte", ColorMode::TrueColor).0.name, "catppuccin-latte");
    }

    #[test]
    fn custom_toml_theme_and_traversal_rejection() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("ocean.toml"),
            "base = \"nord\"\n[palette]\nbg = \"#0b1d2a\"\n[syntax]\nkeyword = \"#ff00aa bold\"\n",
        )
        .unwrap();
        let listed = list_themes(Some(dir.path()));
        assert!(listed.iter().any(|n| n == "ocean"));
        let mut ov = HashMap::new();
        ov.insert("string".into(), "#00ff88".into());
        let (t, note) = Theme::resolve("ocean", ColorMode::TrueColor, Some(dir.path()), &ov);
        assert!(note.is_none(), "{note:?}");
        assert_eq!(t.name, "ocean");
        assert_eq!(t.base.bg, Some(Color::Rgb(0x0b, 0x1d, 0x2a)));
        assert_eq!(t.syntax(HighlightKind::Keyword).fg, Some(Color::Rgb(0xff, 0x00, 0xaa)));
        assert!(t.syntax(HighlightKind::Keyword).add_modifier.contains(Modifier::BOLD));
        assert_eq!(t.syntax(HighlightKind::String).fg, Some(Color::Rgb(0x00, 0xff, 0x88)));
        // Path traversal is rejected.
        assert!(!is_valid_theme_name("../ocean"));
        assert!(!is_valid_theme_name("a/b"));
        let (bad, note) = Theme::resolve("../ocean", ColorMode::TrueColor, Some(dir.path()), &HashMap::new());
        assert_eq!(bad.name, "ansi");
        assert!(note.unwrap().contains("unknown theme"));
    }

    #[test]
    fn custom_themes_enforce_dos_security_guards_parse_color_and_contrast_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        // 1. Built-in shadowing, oversized (>64 KiB), symlink, non-toml, and invalid stem are excluded.
        std::fs::write(dir.path().join("tokyonight.toml"), "base = \"nord\"\n").unwrap();
        std::fs::write(dir.path().join("huge.toml"), "a".repeat(MAX_THEME_FILE_BYTES as usize + 1)).unwrap();
        std::fs::write(dir.path().join("notes.txt"), "not a theme\n").unwrap();
        std::fs::write(dir.path().join(".hidden.toml"), "base = \"nord\"\n").unwrap();
        std::fs::write(dir.path().join("bad..name.toml"), "base = \"nord\"\n").unwrap();
        let target = dir.path().join("real.txt");
        std::fs::write(&target, "base = \"nord\"\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dir.path().join("linked.toml")).unwrap();
        std::fs::write(dir.path().join("valid_one.toml"), "base = \"ansi\"\n").unwrap();

        let listed = list_themes(Some(dir.path()));
        assert!(listed.contains(&"valid_one".to_string()));
        assert!(!listed.contains(&"huge".to_string()), ">64 KiB theme must be skipped");
        assert!(!listed.contains(&"linked".to_string()), "symlinked theme must be skipped");
        assert!(!listed.contains(&".hidden".to_string()));
        assert!(!listed.contains(&"bad..name".to_string()));
        assert_eq!(listed.iter().filter(|n| n.as_str() == "tokyonight").count(), 1);

        // Oversized (>64 KiB) and non-regular (directory) themes are refused by `load_custom_theme`.
        let (t, note) = Theme::resolve("huge", ColorMode::TrueColor, Some(dir.path()), &HashMap::new());
        assert_eq!(t.name, "ansi");
        assert!(note.is_some());
        std::fs::create_dir(dir.path().join("subdir.toml")).unwrap();
        let (t, note) = Theme::resolve("subdir", ColorMode::TrueColor, Some(dir.path()), &HashMap::new());
        assert_eq!(t.name, "ansi");
        assert!(note.is_some());

        // >MAX_CUSTOM_THEMES (64) cap.
        let many = tempfile::tempdir().unwrap();
        for i in 0..80 {
            std::fs::write(many.path().join(format!("c_{i:02}.toml")), "base = \"nord\"\n").unwrap();
        }
        let many_listed = list_themes(Some(many.path()));
        assert_eq!(many_listed.len(), THEME_NAMES.len() + MAX_CUSTOM_THEMES);

        // 2. Bad TOML, non-UTF-8, base = "ansi", and 4-note cap.
        std::fs::write(dir.path().join("broken.toml"), "not = [valid toml").unwrap();
        let (t, note) = Theme::resolve("broken", ColorMode::TrueColor, Some(dir.path()), &HashMap::new());
        assert_eq!(t.name, "ansi");
        assert!(note.as_deref().is_some_and(|n| n.contains("theme 'broken'")));

        std::fs::write(dir.path().join("nonutf8.toml"), [0xff, 0xfe, 0xfd]).unwrap();
        let (t, note) = Theme::resolve("nonutf8", ColorMode::TrueColor, Some(dir.path()), &HashMap::new());
        assert_eq!(t.name, "ansi");
        assert!(note.as_deref().is_some_and(|n| n.contains("not valid UTF-8")));

        let (t, note) = Theme::resolve("valid_one", ColorMode::TrueColor, Some(dir.path()), &HashMap::new());
        assert_eq!(t.name, "valid_one");
        assert!(note.is_none());

        std::fs::write(
            dir.path().join("noisy.toml"),
            concat!(
                "base = \"nord\"\n",
                "top_non_str = 42\n",
                "[palette]\n",
                "bg = \"not-a-color\"\n",
                "bogus_pal = \"#112233\"\n",
                "[colors]\n",
                "bad1 = 1\n",
                "bad2 = 2\n",
                "bad3 = 3\n",
                "bad4 = 4\n",
                "bad5 = 5\n",
            ),
        )
        .unwrap();
        let (_, note) = Theme::resolve("noisy", ColorMode::TrueColor, Some(dir.path()), &HashMap::new());
        let note_str = note.unwrap();
        assert!(note_str.split("; ").count() <= 4, "notes must be capped at 4: {note_str}");

        // 3. `parse_color` rejects remappable 0..=15 indices, accepts 16..=255, 3-digit hex, and named ANSI.
        for bad_idx in ["0", "1", "7", "8", "15"] {
            assert_eq!(parse_color(bad_idx), None, "index {bad_idx} must be rejected");
        }
        assert_eq!(parse_color("16"), Some(Color::Indexed(16)));
        assert_eq!(parse_color("231"), Some(Color::Indexed(231)));
        assert_eq!(parse_color("255"), Some(Color::Indexed(255)));
        assert_eq!(parse_color("#f80"), Some(Color::Rgb(255, 136, 0)));
        assert_eq!(parse_color("#12"), None);
        assert_eq!(parse_color("reset"), Some(Color::Reset));
        assert_eq!(parse_color("darkgray"), Some(Color::DarkGray));
        assert_eq!(parse_color("light_cyan"), Some(Color::LightCyan));

        // 4. Quantization contrast fallbacks: light bg -> Indexed(16), dark bg -> Indexed(231),
        //    plus REVERSED fallback when selection/list_selected merges with base/popup bg.
        assert!(is_light_color(Color::White));
        assert!(is_light_color(Color::Indexed(231)));
        assert!(!is_light_color(Color::Indexed(16)));
        assert!(!is_light_color(Color::Blue));

        let mut light_ov = HashMap::new();
        light_ov.insert("bg".into(), "#ffffff".into());
        light_ov.insert("fg".into(), "#fefefe".into()); // quantizes to Indexed(231) == bg
        light_ov.insert("selection".into(), "bg:#ffffff".into());
        light_ov.insert("popup".into(), "bg:#ffffff".into());
        light_ov.insert("list_selected".into(), "bg:#ffffff".into());
        let (lt, _) = Theme::resolve("tokyonight", ColorMode::Ansi256, None, &light_ov);
        assert_eq!(lt.base.bg, Some(Color::Indexed(231)));
        assert_eq!(lt.base.fg, Some(Color::Indexed(16)), "light bg collision must fall back to black (16)");
        assert!(lt.selection.add_modifier.contains(Modifier::REVERSED));
        assert!(lt.list_selected.add_modifier.contains(Modifier::REVERSED));

        let mut dark_ov = HashMap::new();
        dark_ov.insert("bg".into(), "#000000".into());
        dark_ov.insert("fg".into(), "#010101".into()); // quantizes to Indexed(16) == bg
        let (dt, _) = Theme::resolve("tokyonight", ColorMode::Ansi256, None, &dark_ov);
        assert_eq!(dt.base.bg, Some(Color::Indexed(16)));
        assert_eq!(dt.base.fg, Some(Color::Indexed(231)), "dark bg collision must fall back to white (231)");
    }
}

//! Color themes and terminal color capability handling.

use ratatui::style::{Color, Modifier, Style};

use crate::model::HighlightKind;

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
        if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            return ColorMode::Mono;
        }
        match configured {
            "truecolor" | "24bit" => return ColorMode::TrueColor,
            "256" => return ColorMode::Ansi256,
            "ansi16" | "16" => return ColorMode::Ansi16,
            _ => {}
        }
        let var = |k: &str| std::env::var(k).unwrap_or_default();
        let (colorterm, term, program) = (var("COLORTERM"), var("TERM"), var("TERM_PROGRAM"));
        if matches!(colorterm.as_str(), "truecolor" | "24bit")
            || term.ends_with("-direct")
            || matches!(term.as_str(), "xterm-kitty" | "wezterm" | "alacritty" | "xterm-ghostty")
            || term.starts_with("foot")
            || matches!(program.as_str(), "iTerm.app" | "WezTerm" | "vscode" | "ghostty")
            || std::env::var_os("WT_SESSION").is_some()
        {
            ColorMode::TrueColor
        } else if term.contains("256color") {
            ColorMode::Ansi256
        } else {
            ColorMode::Ansi16
        }
    }
}

pub const THEME_NAMES: [&str; 3] = ["ansi", "tokyonight", "catppuccin-latte"];

#[derive(Clone, Debug)]
pub struct Theme {
    pub name: &'static str,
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

    /// Builds a theme by name for a color mode. ANSI-16 terminals always get the
    /// terminal-native `ansi` theme because their palettes are user-remapped.
    pub fn named(name: &str, mode: ColorMode) -> (Theme, Option<String>) {
        if mode == ColorMode::Mono {
            return (mono(), None);
        }
        let mut note = None;
        let theme = match (name, mode) {
            ("ansi", _) => ansi(),
            (_, ColorMode::Ansi16) => {
                note = Some(format!("theme '{name}' needs a 256-color or truecolor terminal; using 'ansi'"));
                ansi()
            }
            ("tokyonight", _) => from_palette("tokyonight", &TOKYONIGHT, false),
            ("catppuccin-latte", _) => from_palette("catppuccin-latte", &LATTE, true),
            _ => {
                note = Some(format!("unknown theme '{name}'; using 'ansi'"));
                ansi()
            }
        };
        let theme = if mode == ColorMode::Ansi256 { theme.quantized() } else { theme };
        (theme, note)
    }

    fn quantized(mut self) -> Theme {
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
        // Contrast guard: quantization must not merge foreground into its background.
        if self.selection.bg == self.base.bg {
            self.selection = self.selection.add_modifier(Modifier::REVERSED);
        }
        self
    }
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

fn from_palette(name: &'static str, p: &Palette, light: bool) -> Theme {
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
        name,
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
        name: "ansi",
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
        name: "mono",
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
    fn quantizes_into_extended_range() {
        assert_eq!(to_256(Color::Rgb(0, 0, 0)), Color::Indexed(16));
        assert_eq!(to_256(Color::Rgb(255, 255, 255)), Color::Indexed(231));
        assert_eq!(to_256(Color::Rgb(0x80, 0x80, 0x80)), Color::Indexed(244));
        for t in THEME_NAMES {
            let (th, _) = Theme::named(t, ColorMode::Ansi256);
            for s in [th.base, th.selection, th.syntax(HighlightKind::Keyword)] {
                for c in [s.fg, s.bg].into_iter().flatten() {
                    if let Color::Indexed(i) = c {
                        assert!(i >= 16, "{t}: indexed color {i} is user-remappable");
                    }
                }
            }
        }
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
}

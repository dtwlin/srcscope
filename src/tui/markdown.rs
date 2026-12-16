//! Incremental, resize-safe Markdown renderer for the AI side pane.
//!
//! Caches finalized top-level Markdown blocks keyed by `(pane_width, theme_gen)` so streaming
//! deltas do not re-parse or re-highlight completed fenced code blocks, while terminal resizes
//! or `Ctrl-w </>` cleanly re-wrap cached output. Every rendered character is sanitized through
//! [`crate::text`] so escape sequences, controls, and BiDi overrides never reach the terminal.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::model::{HighlightKind, LanguageId};
use crate::syntax::{highlight, languages};
use crate::text;
use crate::tui::theme::Theme;
use crate::util::fnv1a64;

#[derive(Default)]
struct CachedBlock {
    hash: u64,
    len: usize,
    lines: Vec<Line<'static>>,
}

/// Stateful incremental Markdown renderer bound to the AI pane's width and theme generation.
#[derive(Default)]
pub struct MarkdownCache {
    width: usize,
    theme_gen: u64,
    blocks: Vec<CachedBlock>,
    tail: Option<CachedBlock>,
    output: Vec<Line<'static>>,
    last_src_hash: u64,
    last_src_len: usize,
}

impl MarkdownCache {
    pub fn clear(&mut self) {
        self.blocks.clear();
        self.tail = None;
        self.output.clear();
        self.last_src_hash = 0;
        self.last_src_len = 0;
    }

    /// Renders `md` wrapped to `width` terminal cells using `theme`, reusing finalized blocks
    /// when `(width, theme_gen)` and the prefix are unchanged.
    pub fn render(&mut self, md: &str, width: usize, theme_gen: u64, theme: &Theme) -> &[Line<'static>] {
        let width = width.max(8);
        let src_hash = fnv1a64(md.as_bytes());
        if self.width == width
            && self.theme_gen == theme_gen
            && self.last_src_hash == src_hash
            && self.last_src_len == md.len()
        {
            return &self.output;
        }
        let mut rebuild_all = false;
        if self.width != width || self.theme_gen != theme_gen {
            self.blocks.clear();
            self.tail = None;
            self.width = width;
            self.theme_gen = theme_gen;
            rebuild_all = true;
        }
        let (finalized, tail_str) = split_finalized_blocks(md);
        let mut matched = 0usize;
        if !rebuild_all {
            for (i, chunk) in finalized.iter().enumerate() {
                let h = fnv1a64(chunk.as_bytes());
                if let Some(prev) = self.blocks.get(i)
                    && prev.hash == h
                    && prev.len == chunk.len()
                {
                    matched += 1;
                } else {
                    break;
                }
            }
        }
        if matched < self.blocks.len() {
            self.blocks.truncate(matched);
        }
        for chunk in &finalized[matched..] {
            let h = fnv1a64(chunk.as_bytes());
            let lines = render_markdown(chunk, width, theme);
            self.blocks.push(CachedBlock { hash: h, len: chunk.len(), lines });
        }
        let tail_hash = fnv1a64(tail_str.as_bytes());
        let reuse_tail = self.tail.as_ref().is_some_and(|t| t.hash == tail_hash && t.len == tail_str.len());
        if !reuse_tail {
            self.tail = if tail_str.is_empty() {
                None
            } else {
                Some(CachedBlock {
                    hash: tail_hash,
                    len: tail_str.len(),
                    lines: render_markdown(tail_str, width, theme),
                })
            };
        }
        self.output.clear();
        for b in &self.blocks {
            self.output.extend(b.lines.iter().cloned());
        }
        if let Some(t) = &self.tail {
            self.output.extend(t.lines.iter().cloned());
        }
        self.last_src_hash = src_hash;
        self.last_src_len = md.len();
        &self.output
    }
}

/// Renders a Markdown string into wrapped, sanitized [`Line<'static>`] rows (stateless helper).
pub fn render_markdown(md: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let width = width.max(8);
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    let parser = Parser::new_ext(md, opts);

    let mut out: Vec<Line<'static>> = Vec::new();
    let mut cur: Vec<(String, Style)> = Vec::new();
    let mut style_stack: Vec<Style> = vec![theme.base];
    let mut in_code_block = false;
    let mut code_lang = LanguageId::PlainText;
    let mut code_tag = String::new();
    let mut code_buf = String::new();
    let mut quote_depth = 0usize;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut pending_item_prefix: Option<String> = None;

    let current_style = |stack: &[Style]| stack.last().copied().unwrap_or(theme.base);

    for ev in parser {
        if in_code_block {
            match ev {
                Event::Text(t) | Event::Code(t) => code_buf.push_str(&t),
                Event::SoftBreak | Event::HardBreak => code_buf.push('\n'),
                Event::End(TagEnd::CodeBlock) => {
                    emit_code_block(&mut out, &code_tag, code_lang, &code_buf, width, quote_depth, theme);
                    out.push(Line::default());
                    in_code_block = false;
                    code_buf.clear();
                    code_tag.clear();
                    code_lang = LanguageId::PlainText;
                }
                _ => {}
            }
            continue;
        }
        match ev {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
                    let st = heading_style(level, theme);
                    style_stack.push(st);
                    let marker = match level {
                        HeadingLevel::H1 => "# ",
                        HeadingLevel::H2 => "## ",
                        _ => "### ",
                    };
                    cur.push((marker.to_string(), theme.dim));
                }
                Tag::Paragraph => {}
                Tag::BlockQuote(_) => {
                    flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
                    quote_depth += 1;
                    style_stack.push(current_style(&style_stack).patch(theme.dim));
                }
                Tag::CodeBlock(kind) => {
                    flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
                    in_code_block = true;
                    code_buf.clear();
                    match kind {
                        CodeBlockKind::Fenced(info) => {
                            let first = info.split_whitespace().next().unwrap_or("");
                            code_tag = text::sanitize_inline(first);
                            code_lang = languages::from_fence_tag(first);
                        }
                        CodeBlockKind::Indented => {
                            code_tag.clear();
                            code_lang = LanguageId::PlainText;
                        }
                    }
                }
                Tag::List(start) => {
                    flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
                    list_stack.push(start);
                }
                Tag::Item => {
                    flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
                    let indent = "  ".repeat(list_stack.len().saturating_sub(1));
                    let marker = match list_stack.last_mut() {
                        Some(Some(n)) => {
                            let s = format!("{indent}{n}. ");
                            *n = n.saturating_add(1);
                            s
                        }
                        _ => format!("{indent}• "),
                    };
                    pending_item_prefix = Some(marker);
                }
                Tag::Emphasis => {
                    style_stack.push(current_style(&style_stack).add_modifier(Modifier::ITALIC));
                }
                Tag::Strong => {
                    style_stack.push(current_style(&style_stack).add_modifier(Modifier::BOLD));
                }
                Tag::Strikethrough => {
                    style_stack.push(current_style(&style_stack).add_modifier(Modifier::CROSSED_OUT));
                }
                Tag::Link { .. } => {
                    style_stack.push(current_style(&style_stack).patch(theme.info).add_modifier(Modifier::UNDERLINED));
                }
                _ => {}
            },
            Event::End(end) => match end {
                TagEnd::Heading(_) => {
                    flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
                    if style_stack.len() > 1 {
                        style_stack.pop();
                    }
                    out.push(Line::default());
                }
                TagEnd::Paragraph => {
                    flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
                    if list_stack.is_empty() {
                        out.push(Line::default());
                    }
                }
                TagEnd::BlockQuote(_) => {
                    flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
                    quote_depth = quote_depth.saturating_sub(1);
                    if style_stack.len() > 1 {
                        style_stack.pop();
                    }
                    out.push(Line::default());
                }
                TagEnd::List(_) => {
                    list_stack.pop();
                    if list_stack.is_empty() {
                        out.push(Line::default());
                    }
                }
                TagEnd::Item => {
                    flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link if style_stack.len() > 1 => {
                    style_stack.pop();
                }
                _ => {}
            },
            Event::Text(t) => {
                let clean = sanitize_preserve_spaces(&t);
                if !clean.is_empty() {
                    cur.push((clean, current_style(&style_stack)));
                }
            }
            Event::Code(t) => {
                let clean = sanitize_preserve_spaces(&t);
                let st = theme.syntax(HighlightKind::String);
                cur.push((clean, st));
            }
            Event::SoftBreak => {
                cur.push((" ".to_string(), current_style(&style_stack)));
            }
            Event::HardBreak => {
                flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
            }
            Event::Rule => {
                flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
                out.push(Line::from(Span::styled("─".repeat(width.min(80)), theme.dim)));
            }
            Event::Html(t) | Event::InlineHtml(t) => {
                let clean = sanitize_preserve_spaces(&t);
                if !clean.is_empty() {
                    cur.push((clean, theme.dim));
                }
            }
            _ => {}
        }
    }
    if in_code_block {
        emit_code_block(&mut out, &code_tag, code_lang, &code_buf, width, quote_depth, theme);
    } else {
        flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
    }
    out
}

fn heading_style(level: HeadingLevel, theme: &Theme) -> Style {
    match level {
        HeadingLevel::H1 => theme.syntax(HighlightKind::Function).add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        HeadingLevel::H2 => theme.syntax(HighlightKind::Function).add_modifier(Modifier::BOLD),
        _ => theme.syntax(HighlightKind::Type).add_modifier(Modifier::BOLD),
    }
}

fn sanitize_preserve_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' => out.push_str("  "),
            '\n' | '\r' => out.push(' '),
            _ => match text::special(c) {
                Some(rep) => out.push_str(&rep),
                None => out.push(c),
            },
        }
    }
    out
}

fn emit_code_block(
    out: &mut Vec<Line<'static>>,
    tag: &str,
    lang: LanguageId,
    code: &str,
    width: usize,
    quote_depth: usize,
    theme: &Theme,
) {
    let qprefix = "│ ".repeat(quote_depth);
    let prefix = format!("{qprefix}│ ");
    let prefix_w = text::line_width(&prefix, 4);
    let inner_w = width.saturating_sub(prefix_w).max(8);

    if !tag.is_empty() && tag != "text" {
        out.push(Line::from(vec![
            Span::styled(format!("{qprefix}┌ "), theme.dim),
            Span::styled(tag.to_string(), theme.dim.add_modifier(Modifier::ITALIC)),
        ]));
    }
    let normalized = if code.contains("\r\n") { code.replace("\r\n", "\n") } else { code.to_string() };
    let trimmed = normalized.strip_suffix('\n').unwrap_or(&normalized);
    let hl = if lang != LanguageId::PlainText { highlight::highlight_snippet(lang, trimmed) } else { Vec::new() };
    for (idx, line) in trimmed.split('\n').enumerate() {
        let spans = hl.get(idx).map(Vec::as_slice).unwrap_or(&[]);
        let mut pieces: Vec<(String, Style)> = Vec::new();
        let mut pos = 0usize;
        for sp in spans {
            let s = (sp.start as usize).min(line.len());
            let e = (sp.end as usize).min(line.len());
            if s > pos {
                pieces.push((sanitize_code_line(&line[pos..s]), theme.base));
            }
            if e > s {
                pieces.push((sanitize_code_line(&line[s..e]), theme.syntax(sp.kind)));
            }
            pos = pos.max(e);
        }
        if pos < line.len() {
            pieces.push((sanitize_code_line(&line[pos..]), theme.base));
        }
        if pieces.is_empty() {
            out.push(Line::from(Span::styled(prefix.clone(), theme.dim)));
            continue;
        }
        let wrapped = hard_wrap_spans(&pieces, inner_w);
        for row in wrapped {
            let mut line_spans = Vec::with_capacity(row.len() + 1);
            line_spans.push(Span::styled(prefix.clone(), theme.dim));
            for (t, st) in row {
                line_spans.push(Span::styled(t, st));
            }
            out.push(Line::from(line_spans));
        }
    }
}

fn sanitize_code_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' => out.push_str("  "),
            '\r' => out.push_str("^M"),
            _ => match text::special(c) {
                Some(rep) => out.push_str(&rep),
                None => out.push(c),
            },
        }
    }
    out
}

fn hard_wrap_spans(pieces: &[(String, Style)], width: usize) -> Vec<Vec<(String, Style)>> {
    let mut rows: Vec<Vec<(String, Style)>> = Vec::new();
    let mut row: Vec<(String, Style)> = Vec::new();
    let mut col = 0usize;
    for (txt, st) in pieces {
        for c in txt.chars() {
            let cw = text::cells(c, col, 4).max(1);
            if col > 0 && col + cw > width {
                rows.push(std::mem::take(&mut row));
                col = 0;
            }
            if let Some(last) = row.last_mut()
                && last.1 == *st
            {
                last.0.push(c);
            } else {
                row.push((c.to_string(), *st));
            }
            col += cw;
        }
    }
    if !row.is_empty() || rows.is_empty() {
        rows.push(row);
    }
    rows
}

fn flush_wrapped(
    out: &mut Vec<Line<'static>>,
    cur: &mut Vec<(String, Style)>,
    width: usize,
    quote_depth: usize,
    pending_item_prefix: &mut Option<String>,
    list_stack: &[Option<u64>],
    theme: &Theme,
) {
    if cur.is_empty() && pending_item_prefix.is_none() {
        return;
    }
    let pieces = std::mem::take(cur);
    let qprefix = "│ ".repeat(quote_depth);
    let first_marker = pending_item_prefix.take();
    let cont_indent = if first_marker.is_some() {
        " ".repeat(first_marker.as_deref().map(|s| text::line_width(s, 4)).unwrap_or(0))
    } else if !list_stack.is_empty() {
        "  ".repeat(list_stack.len())
    } else {
        String::new()
    };
    let first_prefix = format!("{qprefix}{}", first_marker.as_deref().unwrap_or(&cont_indent));
    let next_prefix = format!("{qprefix}{cont_indent}");
    let first_w = width.saturating_sub(text::line_width(&first_prefix, 4)).max(8);
    let next_w = width.saturating_sub(text::line_width(&next_prefix, 4)).max(8);

    // Split styled pieces into word and whitespace tokens for clean word-wrapping.
    let mut tokens: Vec<(String, Style, bool)> = Vec::new();
    for (txt, st) in pieces {
        let mut buf = String::new();
        let mut is_ws = None;
        for c in txt.chars() {
            let ws = c == ' ';
            if is_ws == Some(ws) {
                buf.push(c);
            } else {
                if !buf.is_empty() {
                    tokens.push((std::mem::take(&mut buf), st, is_ws.unwrap_or(false)));
                }
                buf.push(c);
                is_ws = Some(ws);
            }
        }
        if !buf.is_empty() {
            tokens.push((buf, st, is_ws.unwrap_or(false)));
        }
    }

    let mut rows: Vec<Vec<(String, Style)>> = Vec::new();
    let mut row: Vec<(String, Style)> = Vec::new();
    let mut col = 0usize;
    let mut limit = first_w;
    let push_seg = |r: &mut Vec<(String, Style)>, s: &str, st: Style| {
        if let Some(last) = r.last_mut()
            && last.1 == st
        {
            last.0.push_str(s);
        } else {
            r.push((s.to_string(), st));
        }
    };

    for (tok, st, is_ws) in tokens {
        let tw = text::line_width(&tok, 4);
        if is_ws {
            if col > 0 && col + tw <= limit {
                push_seg(&mut row, &tok, st);
                col += tw;
            }
            continue;
        }
        if col > 0 && col + tw > limit {
            rows.push(std::mem::take(&mut row));
            col = 0;
            limit = next_w;
        }
        if tw <= limit {
            push_seg(&mut row, &tok, st);
            col += tw;
        } else {
            // Hard-break single word/URL longer than `limit`.
            for c in tok.chars() {
                let cw = text::cells(c, col, 4).max(1);
                if col > 0 && col + cw > limit {
                    rows.push(std::mem::take(&mut row));
                    col = 0;
                    limit = next_w;
                }
                push_seg(&mut row, &c.to_string(), st);
                col += cw;
            }
        }
    }
    if !row.is_empty() || rows.is_empty() {
        rows.push(row);
    }
    let marker_style = theme.syntax(HighlightKind::Keyword);
    for (idx, r) in rows.into_iter().enumerate() {
        let mut spans = Vec::with_capacity(r.len() + 2);
        if !qprefix.is_empty() {
            spans.push(Span::styled(qprefix.clone(), theme.dim));
        }
        if idx == 0 {
            if let Some(m) = &first_marker {
                spans.push(Span::styled(m.clone(), marker_style));
            } else if !cont_indent.is_empty() {
                spans.push(Span::raw(cont_indent.clone()));
            }
        } else if !cont_indent.is_empty() {
            spans.push(Span::raw(cont_indent.clone()));
        }
        for (t, st) in r {
            spans.push(Span::styled(t, st));
        }
        out.push(Line::from(spans));
    }
}

/// Splits `md` into finalized top-level blocks (terminated by a blank line while outside any
/// fenced code block) plus the remaining active tail being streamed.
fn split_finalized_blocks(md: &str) -> (Vec<&str>, &str) {
    let mut blocks = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut block_start = 0usize;
    let mut offset = 0usize;
    let bytes = md.as_bytes();
    while offset < bytes.len() {
        let nl = bytes[offset..].iter().position(|&b| b == b'\n').map(|p| offset + p);
        let line_end = nl.unwrap_or(bytes.len());
        let next = nl.map(|p| p + 1).unwrap_or(bytes.len());
        let line = &md[offset..line_end].trim_end_matches('\r');
        let trimmed = line.trim_start();
        let leading = line.len() - trimmed.len();
        if leading <= 3
            && let Some(first) = trimmed.as_bytes().first().copied()
            && (first == b'`' || first == b'~')
        {
            let run = trimmed.bytes().take_while(|&b| b == first).count();
            if run >= 3 {
                match fence {
                    None => fence = Some((first, run)),
                    Some((ch, open_run)) if ch == first && run >= open_run && trimmed[run..].trim().is_empty() => {
                        fence = None;
                    }
                    _ => {}
                }
            }
        }
        if fence.is_none() && trimmed.is_empty() && nl.is_some() && offset > block_start {
            blocks.push(&md[block_start..next]);
            block_start = next;
        }
        offset = next;
    }
    (blocks, &md[block_start..])
}

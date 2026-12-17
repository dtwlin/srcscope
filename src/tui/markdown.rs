//! Incremental, resize-safe Markdown renderer for the AI side pane.
//!
//! Caches finalized top-level Markdown blocks keyed by `(pane_width, theme_gen)` so streaming
//! deltas do not re-parse or re-highlight completed fenced code blocks, while terminal resizes
//! or `Ctrl-w </>` cleanly re-wrap cached output. Every rendered character is sanitized through
//! [`crate::text`] so escape sequences, controls, and BiDi overrides never reach the terminal.

use std::time::{Duration, Instant};

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::model::{HighlightKind, LanguageId};
use crate::syntax::{highlight, languages};
use crate::text;
use crate::tui::theme::Theme;
use crate::util::fnv1a64;

/// Maximum Markdown bytes rendered in one AI transcript (bounds CPU/RAM on huge threads).
const MAX_MARKDOWN_INPUT_BYTES: usize = 1024 * 1024;
/// Maximum visual nesting depth rendered for blockquotes (prevents `> > > ...` prefix blowup).
const MAX_QUOTE_DEPTH: usize = 6;
/// Maximum visual nesting depth rendered for lists (prevents `- - - ...` indent blowup).
const MAX_LIST_DEPTH: usize = 8;
/// Hard cap on rendered terminal lines per Markdown chunk/document.
const MAX_RENDERED_LINES: usize = 20_000;
/// Chunk threshold for splitting oversized tight blocks or unclosed code fences while streaming.
const STREAM_CHUNK_BYTES: usize = 4096;
/// Cumulative wall-clock budget for tree-sitter highlighting across a single UI-thread
/// Markdown render/update pass (prevents multi-block / resize freezes).
const MARKDOWN_HIGHLIGHT_BUDGET: Duration = Duration::from_millis(60);
/// Maximum number of fenced code blocks highlighted in a single Markdown render/update pass.
const MAX_HIGHLIGHTED_BLOCKS: usize = 64;

struct HighlightBudget {
    deadline: Instant,
    remaining_blocks: usize,
}

impl HighlightBudget {
    fn new() -> Self {
        Self { deadline: Instant::now() + MARKDOWN_HIGHLIGHT_BUDGET, remaining_blocks: MAX_HIGHLIGHTED_BLOCKS }
    }

    fn take_deadline(&mut self) -> Option<Instant> {
        if self.remaining_blocks == 0 || Instant::now() >= self.deadline {
            return None;
        }
        self.remaining_blocks -= 1;
        Some(self.deadline)
    }
}

#[derive(Default)]
struct CachedBlock {
    hash: u64,
    len: usize,
    raw_code: bool,
    lines: Vec<Line<'static>>,
}

/// Stateful incremental Markdown renderer bound to the AI pane's width and theme generation.
#[derive(Default)]
pub struct MarkdownCache {
    width: usize,
    theme_gen: u64,
    blocks: Vec<CachedBlock>,
    finalized_lines: usize,
    tail: Option<CachedBlock>,
    tail_streaming: bool,
    /// Flattened view populated lazily only by [`Self::render`] / [`Self::render_with_mode`].
    output: Vec<Line<'static>>,
    output_stale: bool,
    last_src_hash: u64,
    last_src_len: usize,
    last_streaming: bool,
}

impl MarkdownCache {
    pub fn clear(&mut self) {
        self.blocks.clear();
        self.finalized_lines = 0;
        self.tail = None;
        self.tail_streaming = false;
        self.output.clear();
        self.output_stale = false;
        self.last_src_hash = 0;
        self.last_src_len = 0;
        self.last_streaming = false;
    }

    /// Total rendered lines across all cached finalized blocks plus the active tail.
    pub fn total_lines(&self) -> usize {
        self.finalized_lines + self.tail.as_ref().map_or(0, |t| t.lines.len())
    }

    /// Appends up to `take` visible lines starting at `skip` directly from the cached blocks
    /// into `dst` without cloning the full transcript.
    pub fn slice_into(&self, mut skip: usize, take: usize, dst: &mut Vec<Line<'static>>) {
        if take == 0 {
            return;
        }
        let mut remaining = take;
        for b in &self.blocks {
            if remaining == 0 {
                return;
            }
            if skip >= b.lines.len() {
                skip -= b.lines.len();
                continue;
            }
            let n = remaining.min(b.lines.len() - skip);
            dst.extend(b.lines[skip..skip + n].iter().cloned());
            remaining -= n;
            skip = 0;
        }
        if remaining > 0
            && let Some(t) = &self.tail
            && skip < t.lines.len()
        {
            let n = remaining.min(t.lines.len() - skip);
            dst.extend(t.lines[skip..skip + n].iter().cloned());
        }
    }

    /// Updates cached finalized blocks and the active tail incrementally, returning the total
    /// rendered line count. Does NOT flatten or clone finalized blocks on streaming deltas.
    pub fn update(&mut self, md: &str, width: usize, theme_gen: u64, theme: &Theme, streaming: bool) -> usize {
        let width = width.max(8);
        let md = if md.len() > MAX_MARKDOWN_INPUT_BYTES {
            crate::util::truncate_on_char_boundary(md, MAX_MARKDOWN_INPUT_BYTES)
        } else {
            md
        };
        let src_hash = fnv1a64(md.as_bytes());
        if self.width == width
            && self.theme_gen == theme_gen
            && self.last_src_hash == src_hash
            && self.last_src_len == md.len()
            && self.last_streaming == streaming
        {
            return self.total_lines();
        }
        let mut rebuild_all = false;
        if self.width != width || self.theme_gen != theme_gen {
            self.blocks.clear();
            self.finalized_lines = 0;
            self.tail = None;
            self.width = width;
            self.theme_gen = theme_gen;
            rebuild_all = true;
        }
        let (finalized, tail_blk) = split_blocks(md, streaming);
        let mut matched = 0usize;
        if !rebuild_all {
            for (i, blk) in finalized.iter().enumerate() {
                let is_raw = matches!(blk.kind, SplitKind::RawCode { .. });
                let h = fnv1a64(blk.text.as_bytes());
                if let Some(prev) = self.blocks.get(i)
                    && prev.hash == h
                    && prev.len == blk.text.len()
                    && prev.raw_code == is_raw
                {
                    matched += 1;
                } else {
                    break;
                }
            }
        }
        if matched < self.blocks.len() {
            for removed in self.blocks.drain(matched..) {
                self.finalized_lines = self.finalized_lines.saturating_sub(removed.lines.len());
            }
        }
        let mut hl_budget = HighlightBudget::new();
        for blk in &finalized[matched..] {
            if self.finalized_lines >= MAX_RENDERED_LINES {
                break;
            }
            let h = fnv1a64(blk.text.as_bytes());
            let is_raw = matches!(blk.kind, SplitKind::RawCode { .. });
            let lines = render_split_block(blk, width, theme, true, &mut hl_budget);
            self.finalized_lines += lines.len();
            self.blocks.push(CachedBlock { hash: h, len: blk.text.len(), raw_code: is_raw, lines });
        }
        let tail_is_raw = matches!(tail_blk.kind, SplitKind::RawCode { .. });
        let tail_hash = fnv1a64(tail_blk.text.as_bytes());
        let reuse_tail = self.tail_streaming == streaming
            && self
                .tail
                .as_ref()
                .is_some_and(|t| t.hash == tail_hash && t.len == tail_blk.text.len() && t.raw_code == tail_is_raw);
        if !reuse_tail {
            self.tail_streaming = streaming;
            self.tail = if tail_blk.text.is_empty() || self.finalized_lines >= MAX_RENDERED_LINES {
                None
            } else {
                Some(CachedBlock {
                    hash: tail_hash,
                    len: tail_blk.text.len(),
                    raw_code: tail_is_raw,
                    lines: render_split_block(&tail_blk, width, theme, !streaming, &mut hl_budget),
                })
            };
        }
        self.last_src_hash = src_hash;
        self.last_src_len = md.len();
        self.last_streaming = streaming;
        self.output_stale = true;
        self.total_lines()
    }

    /// Renders `md` wrapped to `width` terminal cells using `theme`, reusing finalized blocks
    /// when `(width, theme_gen)` and the prefix are unchanged.
    pub fn render(&mut self, md: &str, width: usize, theme_gen: u64, theme: &Theme) -> &[Line<'static>] {
        self.render_with_mode(md, width, theme_gen, theme, false)
    }

    /// Like [`Self::render`], skipping expensive Tree-sitter re-highlighting on an unclosed
    /// trailing code fence while `streaming` is `true` (highlighting it once closed or complete).
    pub fn render_with_mode(
        &mut self,
        md: &str,
        width: usize,
        theme_gen: u64,
        theme: &Theme,
        streaming: bool,
    ) -> &[Line<'static>] {
        let total = self.update(md, width, theme_gen, theme, streaming);
        if self.output_stale {
            self.output.clear();
            self.output.reserve(total);
            for b in &self.blocks {
                self.output.extend(b.lines.iter().cloned());
            }
            if let Some(t) = &self.tail {
                self.output.extend(t.lines.iter().cloned());
            }
            self.output_stale = false;
        }
        &self.output
    }
}

fn render_split_block(
    blk: &SplitBlock<'_>,
    width: usize,
    theme: &Theme,
    highlight_unclosed_code: bool,
    hl_budget: &mut HighlightBudget,
) -> Vec<Line<'static>> {
    match blk.kind {
        SplitKind::Markdown => render_markdown_inner(blk.text, width, theme, highlight_unclosed_code, hl_budget),
        SplitKind::RawCode { tag, show_header } => {
            let mut out = Vec::new();
            let display_tag = if show_header { tag } else { "" };
            emit_code_block(&mut out, display_tag, LanguageId::PlainText, blk.text, width, 0, theme, false, hl_budget);
            out
        }
    }
}

/// Renders a Markdown string into wrapped, sanitized [`Line<'static>`] rows (stateless helper).
pub fn render_markdown(md: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let md = if md.len() > MAX_MARKDOWN_INPUT_BYTES {
        crate::util::truncate_on_char_boundary(md, MAX_MARKDOWN_INPUT_BYTES)
    } else {
        md
    };
    let mut hl_budget = HighlightBudget::new();
    render_markdown_inner(md, width, theme, true, &mut hl_budget)
}

fn render_markdown_inner(
    md: &str,
    width: usize,
    theme: &Theme,
    highlight_unclosed_code: bool,
    hl_budget: &mut HighlightBudget,
) -> Vec<Line<'static>> {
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

    let mut truncated = false;
    for ev in parser {
        if out.len() >= MAX_RENDERED_LINES {
            truncated = true;
            break;
        }
        if in_code_block {
            match ev {
                Event::Text(t) | Event::Code(t) => code_buf.push_str(&t),
                Event::SoftBreak | Event::HardBreak => code_buf.push('\n'),
                Event::End(TagEnd::CodeBlock) => {
                    emit_code_block(
                        &mut out,
                        &code_tag,
                        code_lang,
                        &code_buf,
                        width,
                        quote_depth.min(MAX_QUOTE_DEPTH),
                        theme,
                        highlight_unclosed_code,
                        hl_budget,
                    );
                    if out.len() < MAX_RENDERED_LINES {
                        out.push(Line::default());
                    }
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
                    if quote_depth <= MAX_QUOTE_DEPTH {
                        style_stack.push(current_style(&style_stack).patch(theme.dim));
                    }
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
                    // Never emit bare empty bullet lines when nested lists open directly inside an
                    // empty item (prevents `- - - ...` nested list OOM bombs).
                    if !cur.is_empty() {
                        flush_wrapped(
                            &mut out,
                            &mut cur,
                            width,
                            quote_depth,
                            &mut pending_item_prefix,
                            &list_stack,
                            theme,
                        );
                    } else {
                        pending_item_prefix = None;
                    }
                    list_stack.push(start);
                }
                Tag::Item => {
                    if !cur.is_empty() {
                        flush_wrapped(
                            &mut out,
                            &mut cur,
                            width,
                            quote_depth,
                            &mut pending_item_prefix,
                            &list_stack,
                            theme,
                        );
                    }
                    let depth = list_stack.len().saturating_sub(1).min(MAX_LIST_DEPTH);
                    let indent = "  ".repeat(depth);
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
                    if out.len() < MAX_RENDERED_LINES {
                        out.push(Line::default());
                    }
                }
                TagEnd::Paragraph => {
                    flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
                    if list_stack.is_empty() && out.len() < MAX_RENDERED_LINES {
                        out.push(Line::default());
                    }
                }
                TagEnd::BlockQuote(_) => {
                    flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
                    let prev_depth = quote_depth;
                    quote_depth = quote_depth.saturating_sub(1);
                    if prev_depth <= MAX_QUOTE_DEPTH && style_stack.len() > 1 {
                        style_stack.pop();
                    }
                    if quote_depth < MAX_QUOTE_DEPTH
                        && out.last().is_some_and(|l| !l.spans.is_empty())
                        && out.len() < MAX_RENDERED_LINES
                    {
                        out.push(Line::default());
                    }
                }
                TagEnd::List(_) => {
                    list_stack.pop();
                    if list_stack.is_empty()
                        && out.last().is_some_and(|l| !l.spans.is_empty())
                        && out.len() < MAX_RENDERED_LINES
                    {
                        out.push(Line::default());
                    }
                }
                TagEnd::Item => {
                    if !cur.is_empty() {
                        flush_wrapped(
                            &mut out,
                            &mut cur,
                            width,
                            quote_depth,
                            &mut pending_item_prefix,
                            &list_stack,
                            theme,
                        );
                    } else {
                        pending_item_prefix = None;
                    }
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
                if out.len() < MAX_RENDERED_LINES {
                    out.push(Line::from(Span::styled("─".repeat(width.min(80)), theme.dim)));
                }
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
    if !truncated {
        if in_code_block {
            emit_code_block(
                &mut out,
                &code_tag,
                code_lang,
                &code_buf,
                width,
                quote_depth.min(MAX_QUOTE_DEPTH),
                theme,
                highlight_unclosed_code,
                hl_budget,
            );
        } else {
            flush_wrapped(&mut out, &mut cur, width, quote_depth, &mut pending_item_prefix, &list_stack, theme);
        }
    }
    if truncated || out.len() >= MAX_RENDERED_LINES {
        out.truncate(MAX_RENDERED_LINES.saturating_sub(1));
        out.push(Line::from(Span::styled("[… output truncated …]", theme.dim)));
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

#[allow(clippy::too_many_arguments)]
fn emit_code_block(
    out: &mut Vec<Line<'static>>,
    tag: &str,
    lang: LanguageId,
    code: &str,
    width: usize,
    quote_depth: usize,
    theme: &Theme,
    highlight_code: bool,
    hl_budget: &mut HighlightBudget,
) {
    let qprefix = "│ ".repeat(quote_depth.min(MAX_QUOTE_DEPTH));
    let prefix = format!("{qprefix}│ ");
    let prefix_w = text::line_width(&prefix, 4);
    let inner_w = width.saturating_sub(prefix_w).max(8);

    let safe_tag = text::sanitize_inline(tag);
    if !safe_tag.is_empty() && safe_tag != "text" && out.len() < MAX_RENDERED_LINES {
        let clipped_tag = crate::tui::render::clip(&safe_tag, inner_w);
        out.push(Line::from(vec![
            Span::styled(format!("{qprefix}┌ "), theme.dim),
            Span::styled(clipped_tag, theme.dim.add_modifier(Modifier::ITALIC)),
        ]));
    }
    let normalized = if code.contains("\r\n") { code.replace("\r\n", "\n") } else { code.to_string() };
    let trimmed = normalized.strip_suffix('\n').unwrap_or(&normalized);
    let hl = if highlight_code && lang != LanguageId::PlainText {
        hl_budget.take_deadline().map(|dl| highlight::highlight_snippet_until(lang, trimmed, dl)).unwrap_or_default()
    } else {
        Vec::new()
    };
    for (idx, line) in trimmed.split('\n').enumerate() {
        if out.len() >= MAX_RENDERED_LINES {
            break;
        }
        let spans = hl.get(idx).map(Vec::as_slice).unwrap_or(&[]);
        let mut pieces: Vec<(String, Style)> = Vec::new();
        let mut pos = 0usize;
        for sp in spans {
            let s = text::clamp_to_boundary(line, sp.start as usize).max(pos);
            let e = text::clamp_to_boundary(line, sp.end as usize).max(s);
            if s > pos {
                pieces.push((sanitize_code_line(&line[pos..s]), theme.base));
            }
            if e > s {
                pieces.push((sanitize_code_line(&line[s..e]), theme.syntax(sp.kind)));
            }
            pos = e;
        }
        if pos < line.len() {
            pieces.push((sanitize_code_line(&line[pos..]), theme.base));
        }
        if pieces.is_empty() {
            out.push(Line::from(Span::styled(prefix.clone(), theme.dim)));
            continue;
        }
        let max_rows = MAX_RENDERED_LINES.saturating_sub(out.len());
        let wrapped = hard_wrap_spans(&pieces, inner_w, max_rows);
        for row in wrapped {
            if out.len() >= MAX_RENDERED_LINES {
                break;
            }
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

fn hard_wrap_spans(pieces: &[(String, Style)], width: usize, max_rows: usize) -> Vec<Vec<(String, Style)>> {
    if max_rows == 0 {
        return Vec::new();
    }
    let mut rows: Vec<Vec<(String, Style)>> = Vec::new();
    let mut row: Vec<(String, Style)> = Vec::new();
    let mut col = 0usize;
    'outer: for (txt, st) in pieces {
        for c in txt.chars() {
            let cw = text::cells(c, col, 4).max(1);
            if col > 0 && col + cw > width {
                rows.push(std::mem::take(&mut row));
                if rows.len() >= max_rows {
                    break 'outer;
                }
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
    if rows.len() < max_rows && (!row.is_empty() || rows.is_empty()) {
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
    if (cur.is_empty() && pending_item_prefix.is_none()) || out.len() >= MAX_RENDERED_LINES {
        cur.clear();
        *pending_item_prefix = None;
        return;
    }
    let pieces = std::mem::take(cur);
    let qprefix = "│ ".repeat(quote_depth.min(MAX_QUOTE_DEPTH));
    let first_marker = pending_item_prefix.take();
    let cont_indent = if first_marker.is_some() {
        " ".repeat(first_marker.as_deref().map(|s| text::line_width(s, 4)).unwrap_or(0).min(MAX_LIST_DEPTH * 2 + 8))
    } else if !list_stack.is_empty() {
        "  ".repeat(list_stack.len().min(MAX_LIST_DEPTH))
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

    let max_rows = MAX_RENDERED_LINES.saturating_sub(out.len());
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

    'tok_loop: for (tok, st, is_ws) in tokens {
        if rows.len() >= max_rows {
            break;
        }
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
            if rows.len() >= max_rows {
                break;
            }
            col = 0;
            limit = next_w;
        }
        if tw <= limit {
            push_seg(&mut row, &tok, st);
            col += tw;
        } else {
            // Hard-break single word/URL longer than `limit` without per-char `String` allocs.
            let mut ch_buf = [0u8; 4];
            for c in tok.chars() {
                let cw = text::cells(c, col, 4).max(1);
                if col > 0 && col + cw > limit {
                    rows.push(std::mem::take(&mut row));
                    if rows.len() >= max_rows {
                        break 'tok_loop;
                    }
                    col = 0;
                    limit = next_w;
                }
                push_seg(&mut row, c.encode_utf8(&mut ch_buf), st);
                col += cw;
            }
        }
    }
    if rows.len() < max_rows && (!row.is_empty() || rows.is_empty()) {
        rows.push(row);
    }
    let marker_style = theme.syntax(HighlightKind::Keyword);
    for (idx, r) in rows.into_iter().enumerate() {
        if out.len() >= MAX_RENDERED_LINES {
            break;
        }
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

#[derive(Clone, Copy)]
enum SplitKind<'a> {
    Markdown,
    RawCode { tag: &'a str, show_header: bool },
}

#[derive(Clone, Copy)]
struct SplitBlock<'a> {
    text: &'a str,
    kind: SplitKind<'a>,
}

/// Splits `md` into finalized top-level blocks plus the remaining active tail.
///
/// - Enforces CommonMark's rule that a backtick fence info string cannot contain `` ` `` (so
///   inline triple-backtick spans never lock the splitter in fence mode).
/// - While `streaming` is `true`, bounds the active tail to `~STREAM_CHUNK_BYTES` (4 KiB) even
///   for huge blank-line-free tight lists or giant unclosed fenced code blocks, preventing
///   `O(N^2)` per-delta UI-thread re-parsing. Once `streaming` becomes `false`, complete fenced
///   blocks are emitted intact as `Markdown` for single-pass Tree-sitter highlighting.
fn split_blocks<'a>(md: &'a str, streaming: bool) -> (Vec<SplitBlock<'a>>, SplitBlock<'a>) {
    let mut blocks: Vec<SplitBlock<'a>> = Vec::new();
    // (fence_char, fence_len, info_tag, open_line_end, already_chunked_raw)
    let mut fence: Option<(u8, usize, &'a str, usize, bool)> = None;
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
                let info_rest = &trimmed[run..];
                match fence {
                    None => {
                        // CommonMark: backtick fence info strings may not contain backticks.
                        if !(first == b'`' && info_rest.contains('`')) {
                            let tag = info_rest.split_whitespace().next().unwrap_or("");
                            if streaming && offset > block_start {
                                blocks.push(SplitBlock { text: &md[block_start..offset], kind: SplitKind::Markdown });
                                block_start = offset;
                            }
                            fence = Some((first, run, tag, next, false));
                        }
                    }
                    Some((ch, open_run, _tag, _body_start, chunked))
                        if ch == first && run >= open_run && info_rest.trim().is_empty() =>
                    {
                        if chunked {
                            if offset > block_start {
                                blocks.push(SplitBlock {
                                    text: &md[block_start..offset],
                                    kind: SplitKind::RawCode { tag: "", show_header: false },
                                });
                            }
                            block_start = next;
                        }
                        fence = None;
                    }
                    _ => {}
                }
            }
        }
        if let Some((ch, run, tag, body_start, chunked)) = fence {
            if streaming && nl.is_some() && next.saturating_sub(block_start) >= STREAM_CHUNK_BYTES {
                let slice_start = if chunked { block_start } else { body_start.min(next) };
                if next > slice_start || !chunked {
                    blocks.push(SplitBlock {
                        text: &md[slice_start..next],
                        kind: SplitKind::RawCode { tag, show_header: !chunked },
                    });
                }
                block_start = next;
                fence = Some((ch, run, tag, body_start, true));
            }
        } else if nl.is_some()
            && ((trimmed.is_empty() && offset > block_start)
                || (streaming && next.saturating_sub(block_start) >= STREAM_CHUNK_BYTES))
        {
            blocks.push(SplitBlock { text: &md[block_start..next], kind: SplitKind::Markdown });
            block_start = next;
        }
        offset = next;
    }
    // While streaming, bound the trailing active tail to `<= STREAM_CHUNK_BYTES` even when the
    // server streams hundreds of KiB with zero newlines (e.g. minified JSON/hex/code).
    if streaming {
        while md.len().saturating_sub(block_start) >= STREAM_CHUNK_BYTES {
            let rem = &md[block_start..];
            let mut take = crate::util::truncate_on_char_boundary(rem, STREAM_CHUNK_BYTES).len();
            if take == 0 {
                break;
            }
            if fence.is_none() {
                // Prefer splitting prose on whitespace in the second half of the chunk.
                let half = take / 2;
                if let Some(rel) = rem.as_bytes()[half..take].iter().rposition(|&b| b == b' ' || b == b'\t') {
                    take = half + rel + 1;
                }
            }
            if let Some((ch, run, tag, body_start, chunked)) = fence {
                let slice_start = if chunked { block_start } else { body_start.min(block_start + take) };
                let end = (block_start + take).max(slice_start);
                blocks.push(SplitBlock {
                    text: &md[slice_start..end],
                    kind: SplitKind::RawCode { tag, show_header: !chunked },
                });
                block_start = end;
                fence = Some((ch, run, tag, body_start, true));
            } else {
                blocks.push(SplitBlock { text: &md[block_start..block_start + take], kind: SplitKind::Markdown });
                block_start += take;
            }
        }
    }
    let tail = if let Some((_, _, _, _, true)) = fence {
        SplitBlock { text: &md[block_start..], kind: SplitKind::RawCode { tag: "", show_header: false } }
    } else {
        SplitBlock { text: &md[block_start..], kind: SplitKind::Markdown }
    };
    (blocks, tail)
}

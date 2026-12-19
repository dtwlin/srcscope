//! Incremental, resize-safe Markdown renderer shared by the AI side pane and default
//! Markdown document preview.
//!
//! - [`MarkdownCache`] caches finalized top-level blocks keyed by `(pane_width, theme_gen)` so
//!   streaming AI deltas never re-parse or re-highlight completed fenced code blocks.
//! - [`MarkdownDocCache`] renders standalone Markdown files (`.md`, `.markdown`, `.mdown`, `.mkd`)
//!   with rich heading hierarchy, GFM tables & task lists, YAML frontmatter summaries, block-level
//!   source-line mapping, a 50,000-row cap, and bounded lazy scroll-time syntax highlighting.
//! - Every rendered character is sanitized through [`crate::text`] so escape sequences, C0/C1
//!   controls, and BiDi overrides never reach the terminal.

use std::borrow::Cow;
use std::path::Path;
use std::time::{Duration, Instant};

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::model::{ExtractedSymbol, HighlightKind, LanguageId, SymbolKind, Visibility};
use crate::nav::buffer::SourceBuffer;
use crate::syntax::{highlight, languages};
use crate::text;
use crate::tui::theme::Theme;
use crate::util::fnv1a64;

/// Maximum Markdown bytes rendered in one AI transcript or document preview (bounds CPU/RAM).
pub const MAX_MARKDOWN_INPUT_BYTES: usize = 1024 * 1024;
/// Hard cap on rendered terminal lines per AI Markdown chunk/document.
const MAX_RENDERED_LINES: usize = 20_000;
/// Hard cap on rendered terminal lines for full Markdown document preview.
pub const MAX_DOC_RENDERED_LINES: usize = 50_000;
/// Maximum visual nesting depth rendered for blockquotes (prevents `> > > ...` prefix blowup).
const MAX_QUOTE_DEPTH: usize = 6;
/// Maximum visual nesting depth rendered for lists (prevents `- - - ...` indent blowup).
const MAX_LIST_DEPTH: usize = 8;
/// Chunk threshold for splitting oversized tight blocks or unclosed code fences while streaming.
const STREAM_CHUNK_BYTES: usize = 4096;
/// Cumulative wall-clock budget for tree-sitter highlighting across a single UI-thread
/// Markdown render/update pass (prevents multi-block / resize freezes).
const MARKDOWN_HIGHLIGHT_BUDGET: Duration = Duration::from_millis(60);
/// Maximum number of fenced code blocks highlighted in an initial Markdown render/update pass.
const MAX_HIGHLIGHTED_BLOCKS: usize = 64;
/// Per-frame wall-clock budget for lazily highlighting scrolled-into-view fenced code blocks.
const LAZY_HIGHLIGHT_FRAME_BUDGET: Duration = Duration::from_millis(16);
/// Maximum prose line width in document preview mode (tables and code use full pane width).
const DOC_MAX_PROSE_WIDTH: usize = 100;
/// Maximum displayed cells for inline `(url)` link suffixes in document preview mode.
const MAX_URL_DISPLAY_CHARS: usize = 60;
/// Table DoS bounds.
const MAX_TABLE_COLS: usize = 32;
const MAX_TABLE_ROWS: usize = 512;
const MAX_TABLE_CELL_BYTES: usize = 2048;
const MAX_CELL_LINES: usize = 8;
/// Cap on headings extracted for Outline / `Space o` / `[[` `]]`.
const MAX_EXTRACTED_HEADINGS: usize = 4096;
/// Cap on Markdown links indexed for the `gf` Links picker and click hit-testing.
const MAX_MD_LINKS: usize = 4096;
/// Cap on rendered link hit-test spans (wrapped multi-line links create one span per row).
const MAX_MD_LINK_SPANS: usize = 16_384;
/// Per-link destination byte cap (blocks CommonMark reference-link amplification bombs).
const MAX_MD_LINK_DEST_BYTES: usize = 2048;
/// Per-link display label byte cap for empty-label fallback and picker entries.
const MAX_MD_LINK_LABEL_BYTES: usize = 256;
/// Hard ceiling on buffered inline bytes inside a single paragraph/heading before flushing.
const MAX_BLOCK_INLINE_BYTES: usize = 2 * 1024 * 1024;
/// Document-wide candidate GFM table-cell budget. `pulldown-cmark 0.13.6` resets its per-table
/// `MAX_AUTOCOMPLETED_CELLS` (262,144) counter on every table and allocates 48 bytes per cell
/// inside `Parser::new_ext()` before yielding events; capping candidate cells at 131,072 bounds
/// table AST memory to ~6.3 MiB.
const MAX_DOC_TABLE_CELL_BUDGET: usize = 131_072;
/// Maximum consecutive non-blank lines in one `pulldown-cmark` chunk when the run contains `](`.
/// Guards against `pulldown-cmark 0.13.6`'s O(L²) `scan_link_title` cursor bug.
const MAX_PARAGRAPH_LINK_TITLE_LINES: usize = 64;
/// Byte threshold for triggering chunking on multi-line `](` runs (bounds `lines × nodes` work).
const MAX_PARAGRAPH_LINK_TITLE_BYTES: usize = 8_192;
/// Maximum `chunk_bytes * chunk_lines` product per hostile chunk.
const MAX_CHUNK_WORK_PRODUCT: usize = 131_072;
/// Any single line at or above this byte length on the hostile chunk path is isolated alone.
const HUGE_LINE_ISOLATION_BYTES: usize = 65_536;
/// Maximum CommonMark container nesting depth (blockquotes/lists) passed to `pulldown-cmark`.
/// Bounds both `tree.spine_len()` (prevents `scan_containers(..., false)` spine-walk freezes)
/// and per-line `scan_hrule` rescans (`min_hrule_offset` bug) while exceeding visual caps (`6`/`8`).
const MAX_SAFE_CONTAINER_DEPTH: usize = 32;
/// Snippet highlight limits mirrored from `syntax::highlight::highlight_snippet_until`.
const MAX_SNIPPET_BYTES: usize = 32 * 1024;
const MAX_SNIPPET_LINES: usize = 256;

/// Returns `true` for standard Markdown file extensions rendered by default in preview mode.
pub fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "md" | "markdown" | "mdown" | "mkd"))
}

/// Converts a heading title into a GitHub-style lowercase hyphenated anchor slug.
pub fn heading_slug(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut prev_dash = false;
    for c in title.chars() {
        if c.is_alphanumeric() {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
            prev_dash = false;
        } else if (c == '-' || c == '_' || c.is_whitespace()) && !out.is_empty() && !prev_dash {
            out.push(if c == '_' { '_' } else { '-' });
            prev_dash = c != '_';
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Appends at most `max_bytes - dst.len()` UTF-8 bytes of `src` onto `dst`.
fn push_capped(dst: &mut String, src: &str, max_bytes: usize) {
    let rem = max_bytes.saturating_sub(dst.len());
    if rem > 0 {
        dst.push_str(crate::util::truncate_on_char_boundary(src, rem));
    }
}

/// Parses a strictly byte-0 YAML frontmatter block (`---\n...\n---` or `...`), bounded to
/// 64 KiB and 1,024 lines, returning `(frontmatter_line_count, body_byte_offset)`.
///
/// Using an explicit byte-0 scanner instead of `pulldown-cmark`'s
/// `ENABLE_YAML_STYLE_METADATA_BLOCKS` avoids both its O(N²) EOF-rescan DoS on repeated
/// `> ---` / `- ---` lines and mid-document / AI-panel content swallowing between `---` rules.
fn split_yaml_frontmatter(md: &str) -> Option<(usize, usize)> {
    const MAX_FRONTMATTER_BYTES: usize = 64 * 1024;
    const MAX_FRONTMATTER_LINES: usize = 1024;
    let start = if md.starts_with('\u{FEFF}') { '\u{FEFF}'.len_utf8() } else { 0 };
    let rest = &md[start..];
    let first_nl = rest.find('\n')?;
    let open_line = rest[..first_nl].trim_end_matches('\r');
    if open_line.trim_end_matches([' ', '\t']) != "---" {
        return None;
    }
    let mut pos = first_nl + 1;
    let scan_end = crate::util::truncate_on_char_boundary(rest, MAX_FRONTMATTER_BYTES).len();
    let mut lines = 0usize;
    while pos < scan_end && lines <= MAX_FRONTMATTER_LINES {
        let next_nl = rest[pos..scan_end].find('\n').map(|i| pos + i);
        let line_end = next_nl.unwrap_or(scan_end);
        let line = rest[pos..line_end].trim_end_matches('\r');
        let next_pos = next_nl.map_or(scan_end, |nl| nl + 1);
        let trimmed = line.trim_end_matches([' ', '\t']);
        if trimmed == "---" || trimmed == "..." {
            if next_nl.is_some() || line_end == rest.len() {
                return Some((lines, start + next_pos));
            }
            return None;
        }
        // A blank line right after `---` is a thematic break before document body, not frontmatter.
        if lines == 0 && line.trim().is_empty() {
            return None;
        }
        lines += 1;
        pos = next_pos;
    }
    None
}

/// Extracts Markdown headings as `ExtractedSymbol`s for the background syntax worker so
/// Outline (`Space t`), `Space o`, `[[`/`]]`, and pane breadcrumbs work in both Preview and Raw.
pub fn extract_headings(buf: &SourceBuffer) -> Vec<ExtractedSymbol> {
    let md = if buf.text.len() > MAX_MARKDOWN_INPUT_BYTES {
        crate::util::truncate_on_char_boundary(&buf.text, MAX_MARKDOWN_INPUT_BYTES)
    } else {
        buf.text.as_ref()
    };
    let body_offset = split_yaml_frontmatter(md).map_or(0, |(_, off)| off);
    let safe_body = cap_deep_containers(&md[body_offset..]);
    let chunks = safe_markdown_chunks(safe_body.as_ref());
    let mut syms: Vec<ExtractedSymbol> = Vec::new();
    // Stack of open section headings: `(level, sym_idx)`.
    let mut open: Vec<(u8, usize)> = Vec::new();

    'chunks: for (chunk_off, chunk) in chunks {
        let mut cur_heading: Option<(u8, usize, String)> = None;
        // Headings cannot appear inside GFM tables; `Options::empty()` avoids table AST costs.
        let parser = Parser::new_ext(chunk, Options::empty()).into_offset_iter();
        for (ev, range) in parser {
            match ev {
                Event::Start(Tag::Heading { level, .. }) => {
                    if syms.len() >= MAX_EXTRACTED_HEADINGS {
                        break 'chunks;
                    }
                    cur_heading =
                        Some((heading_level_num(level), body_offset + chunk_off + range.start, String::new()));
                }
                Event::End(TagEnd::Heading(_)) => {
                    if let Some((lvl, start_byte, raw_title)) = cur_heading.take() {
                        let title = text::sanitize_inline(raw_title.trim());
                        if title.is_empty() {
                            continue;
                        }
                        let start_line = buf.line_of_byte(start_byte) as u32;
                        while let Some(&(top_lvl, top_idx)) = open.last() {
                            if top_lvl >= lvl {
                                syms[top_idx].end_line = start_line.saturating_sub(1).max(syms[top_idx].start_line);
                                open.pop();
                            } else {
                                break;
                            }
                        }
                        let parent = open.last().map(|&(_, idx)| idx as u32);
                        let idx = syms.len();
                        syms.push(ExtractedSymbol {
                            name: title.clone(),
                            qualified_name: title.clone(),
                            kind: SymbolKind::Module,
                            visibility: Visibility::Public,
                            is_declaration: false,
                            owner_type: None,
                            line: start_line,
                            col: 0,
                            start_line,
                            end_line: start_line,
                            signature: format!("{} {title}", "#".repeat(lvl as usize)),
                            parent,
                        });
                        open.push((lvl, idx));
                    }
                }
                Event::Text(t) | Event::Code(t) => {
                    if let Some((_, _, ref mut buf_title)) = cur_heading {
                        push_capped(buf_title, &t, 256);
                    }
                }
                Event::SoftBreak | Event::HardBreak => {
                    if let Some((_, _, ref mut buf_title)) = cur_heading {
                        push_capped(buf_title, " ", 256);
                    }
                }
                _ => {}
            }
        }
    }
    let last_line = buf.line_count().saturating_sub(1) as u32;
    for (_, idx) in open {
        syms[idx].end_line = last_line.max(syms[idx].start_line);
    }
    syms
}

/// Concatenates the span text of a rendered `Line` (used for rendered-row search matching).
pub fn line_plain_text(line: &Line<'_>) -> String {
    let cap: usize = line.spans.iter().map(|s| s.content.len()).sum();
    let mut out = String::with_capacity(cap);
    for sp in &line.spans {
        out.push_str(sp.content.as_ref());
    }
    out
}

/// Applies `hl` over sorted, non-overlapping UTF-8 byte `ranges` within a rendered `Line`.
pub fn highlight_rendered_line(line: &Line<'static>, ranges: &[(usize, usize)], hl: Style) -> Line<'static> {
    if ranges.is_empty() {
        return line.clone();
    }
    let mut spans: Vec<Span<'static>> = Vec::with_capacity(line.spans.len() + ranges.len() * 2);
    let mut offset = 0usize;
    let mut r_idx = 0usize;
    for sp in &line.spans {
        let s = sp.content.as_ref();
        let sp_end = offset + s.len();
        while r_idx < ranges.len() && ranges[r_idx].1 <= offset {
            r_idx += 1;
        }
        let mut cur = 0usize;
        let mut k = r_idx;
        while k < ranges.len() && ranges[k].0 < sp_end {
            let lo = text::clamp_to_boundary(s, ranges[k].0.saturating_sub(offset)).max(cur);
            let hi = text::clamp_to_boundary(s, ranges[k].1.min(sp_end).saturating_sub(offset)).max(lo);
            if lo > cur {
                spans.push(Span::styled(s[cur..lo].to_string(), sp.style));
            }
            if hi > lo {
                spans.push(Span::styled(s[lo..hi].to_string(), sp.style.patch(hl)));
            }
            cur = hi;
            if ranges[k].1 <= sp_end {
                k += 1;
            } else {
                break;
            }
        }
        if cur < s.len() {
            spans.push(Span::styled(s[cur..].to_string(), sp.style));
        }
        offset = sp_end;
    }
    Line::from(spans)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RenderOptions {
    compact: bool,
    max_prose_width: Option<usize>,
    show_link_urls: bool,
    max_rows: usize,
}

impl RenderOptions {
    const fn compact() -> Self {
        Self { compact: true, max_prose_width: None, show_link_urls: false, max_rows: MAX_RENDERED_LINES }
    }

    const fn document() -> Self {
        Self {
            compact: false,
            max_prose_width: Some(DOC_MAX_PROSE_WIDTH),
            show_link_urls: true,
            max_rows: MAX_DOC_RENDERED_LINES,
        }
    }
}

/// Iterates `(line_start, line_body, next_line_start)` splitting on `\r\n`, `\n`, and bare `\r`
/// (matching `pulldown-cmark`'s `scan_eol`).
struct EolLines<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> EolLines<'a> {
    fn new(s: &'a str) -> Self {
        Self { s, pos: 0 }
    }
}

impl<'a> Iterator for EolLines<'a> {
    type Item = (usize, &'a str, usize);

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.s.as_bytes();
        if self.pos >= bytes.len() {
            return None;
        }
        let start = self.pos;
        let mut i = start;
        while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
            i += 1;
        }
        let end = i;
        if i < bytes.len() {
            if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
        }
        self.pos = i;
        Some((start, &self.s[start..end], i))
    }
}

/// Strips CommonMark blockquote markers (`>` with up to 3 leading spaces and an optional
/// following space) and returns `(quote_depth, remaining_slice)`.
fn strip_quote_prefixes(mut line: &str) -> (usize, &str) {
    let mut depth = 0usize;
    loop {
        let leading = line.bytes().take_while(|&b| b == b' ').count();
        if leading <= 3
            && let Some(rest) = line[leading..].strip_prefix('>')
        {
            depth += 1;
            line = rest.strip_prefix(' ').unwrap_or(rest);
            continue;
        }
        return (depth, line);
    }
}

/// Strips blockquote markers and list-item markers conservatively for table-delimiter detection.
fn strip_table_containers(mut line: &str) -> &str {
    loop {
        let s = line.trim_start_matches([' ', '\t']);
        if let Some(rest) = s.strip_prefix('>') {
            line = rest;
            continue;
        }
        if let Some(rest) = s.strip_prefix(['-', '*', '+'])
            && rest.starts_with([' ', '\t'])
        {
            line = rest;
            continue;
        }
        let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
        if (1..=9).contains(&digits)
            && let Some(after) = s[digits..].strip_prefix(['.', ')'])
            && after.starts_with([' ', '\t'])
        {
            line = after;
            continue;
        }
        return s;
    }
}

/// Neutralizes CommonMark container markers (`>`, `- `, `* `, `+ `, `1. `) past
/// [`MAX_SAFE_CONTAINER_DEPTH`] and normalizes bare `\r` line endings (not followed by `\n`)
/// to `\n` while preserving exact 1-for-1 byte lengths and all newline positions so
/// `SourceBuffer::line_of_byte` stays bit-exact.
///
/// Normalizing bare `\r` → `\n` eliminates `pulldown-cmark 0.13.6`'s O(N²) `scan_code_fence` /
/// `scan_nextline` (`memchr(b'\n')` vs `scan_eol`) freeze on CR-only input (`"```\r".repeat(N)`).
/// Zero-allocation fast path (`Cow::Borrowed`) for all normal LF/CRLF Markdown documents.
fn cap_deep_containers(md: &str) -> Cow<'_, str> {
    let raw = md.as_bytes();
    let mut needs_edit = false;
    for (line_start, line, next_pos) in EolLines::new(md) {
        let end = line_start + line.len();
        let bare_cr = end < raw.len() && next_pos == end + 1 && raw[end] == b'\r';
        if bare_cr || scan_containers_prefix(line, None) {
            needs_edit = true;
            break;
        }
    }
    if !needs_edit {
        return Cow::Borrowed(md);
    }
    let mut bytes = raw.to_vec();
    for (line_start, line, next_pos) in EolLines::new(md) {
        let end = line_start + line.len();
        if end < raw.len() && next_pos == end + 1 && raw[end] == b'\r' {
            bytes[end] = b'\n';
        }
        scan_containers_prefix(line, Some(&mut bytes[line_start..end]));
    }
    // Only 1-byte ASCII bytes (`\r`, `>`, `-`, `*`, `+`, `.`, `)`) are replaced by `\n`/`b' '`.
    debug_assert_eq!(bytes.len(), md.len());
    Cow::Owned(String::from_utf8(bytes).expect("ASCII container/CR neutralization preserves UTF-8"))
}

/// Scans CommonMark container prefixes on `line`, tracking continuous display column `col` (with
/// 4-column tab stops) across every whitespace run and marker so post-`>` tab/space runs cannot
/// conceal deeply nested open list items. When `out` is `Some`, neutralizes every container
/// marker byte past [`MAX_SAFE_CONTAINER_DEPTH`] with `b' '` (1-for-1 byte-preserving).
fn scan_containers_prefix(line: &str, mut out: Option<&mut [u8]>) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut col = 0usize;
    let mut eff_depth = 0usize;
    let mut hit = false;
    loop {
        let mut ws_cols = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b' ' => {
                    ws_cols += 1;
                    col += 1;
                }
                b'\t' => {
                    let step = 4 - (col % 4);
                    ws_cols += step;
                    col += step;
                }
                _ => break,
            }
            i += 1;
        }
        eff_depth = eff_depth.saturating_add(ws_cols / 2).max(col / 2);
        if i >= bytes.len() {
            return hit;
        }
        match bytes[i] {
            b'>' => {
                if eff_depth >= MAX_SAFE_CONTAINER_DEPTH {
                    hit = true;
                    if let Some(buf) = out.as_deref_mut() {
                        buf[i] = b' ';
                    } else {
                        return true;
                    }
                }
                eff_depth = eff_depth.saturating_add(1);
                col += 1;
                i += 1;
            }
            b'-' | b'*' | b'+' if bytes.get(i + 1).is_none_or(|&b| b == b' ' || b == b'\t') => {
                if eff_depth >= MAX_SAFE_CONTAINER_DEPTH {
                    hit = true;
                    if let Some(buf) = out.as_deref_mut() {
                        buf[i] = b' ';
                    } else {
                        return true;
                    }
                }
                eff_depth = eff_depth.saturating_add(1);
                col += 1;
                i += 1;
            }
            b'0'..=b'9' => {
                let mut d = 0usize;
                while i + d < bytes.len() && d < 9 && bytes[i + d].is_ascii_digit() {
                    d += 1;
                }
                if d > 0
                    && bytes.get(i + d).is_some_and(|&b| b == b'.' || b == b')')
                    && bytes.get(i + d + 1).is_none_or(|&b| b == b' ' || b == b'\t')
                {
                    if eff_depth >= MAX_SAFE_CONTAINER_DEPTH {
                        hit = true;
                        if let Some(buf) = out.as_deref_mut() {
                            buf[i + d] = b' ';
                        } else {
                            return true;
                        }
                    }
                    eff_depth = eff_depth.saturating_add(1);
                    col += d + 1;
                    i += d + 1;
                } else {
                    return hit;
                }
            }
            _ => return hit,
        }
    }
}

/// Conservative superset of `pulldown-cmark 0.13.6`'s `scan_table_head`: accepts any line
/// containing `|` and `-` whose bytes are exclusively `| - : ' ' \t` (matching `pulldown-cmark`'s
/// permissive interior spaces, multiple colons, and trailing hyphenless column) so it can never
/// under-count or miss a table that `pulldown-cmark` would parse.
fn gfm_table_delimiter_cols(s: &str) -> Option<usize> {
    let trimmed = s.trim_matches([' ', '\t']);
    if !trimmed.contains('|') || !trimmed.contains('-') {
        return None;
    }
    if !trimmed.bytes().all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t')) {
        return None;
    }
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let cols = inner.split('|').count();
    (cols > 0).then_some(cols)
}

/// Computes `pulldown-cmark` options for `md`, dropping `ENABLE_TABLES` if document-wide
/// candidate GFM table cells exceed [`MAX_DOC_TABLE_CELL_BUDGET`].
///
/// Intentionally does not skip fenced code blocks so HTML-block / list-dedent / bare-`\r`
/// fence parser differentials can never bypass the cell budget.
fn markdown_options_for(md: &str) -> Options {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS);
    let mut total_cells = 0usize;
    let mut active_cols: Option<usize> = None;
    for (_, line, _) in EolLines::new(md) {
        let (_, after_quotes) = strip_quote_prefixes(line);
        // Only genuinely blank lines (not non-interrupting `2. ` or `    - ` lines) end a table.
        if after_quotes.trim_matches([' ', '\t']).is_empty() {
            active_cols = None;
            continue;
        }
        let s = strip_table_containers(line);
        // Check `after_quotes` BEFORE bullet stripping too so `- | - | -` is never missed, and
        // never shrink `active_cols` on a narrow delimiter-shaped body row (`|-|` / `-|`).
        if let Some(cols) = gfm_table_delimiter_cols(after_quotes).max(gfm_table_delimiter_cols(s)) {
            let eff_cols = active_cols.map_or(cols, |prev| prev.max(cols));
            active_cols = Some(eff_cols);
            total_cells = total_cells.saturating_add(eff_cols);
            if total_cells > MAX_DOC_TABLE_CELL_BUDGET {
                return opts;
            }
            continue;
        }
        if let Some(cols) = active_cols {
            // Only unindented (leading <= 3) CommonMark ATX headings terminate a table.
            let leading = after_quotes.bytes().take_while(|&b| b == b' ').count();
            let is_atx = leading <= 3 && {
                let t = &after_quotes[leading..];
                let hashes = t.bytes().take_while(|&b| b == b'#').count();
                (1..=6).contains(&hashes) && t.as_bytes().get(hashes).is_none_or(|&b| b == b' ' || b == b'\t')
            };
            if is_atx {
                active_cols = None;
            } else {
                total_cells = total_cells.saturating_add(cols);
                if total_cells > MAX_DOC_TABLE_CELL_BUDGET {
                    return opts;
                }
            }
        }
    }
    opts.insert(Options::ENABLE_TABLES);
    opts
}

/// Returns `vec![(0, md)]` on the fast path for all normal Markdown inputs. Only when a
/// contiguous non-blank run containing `](` exceeds [`MAX_PARAGRAPH_LINK_TITLE_LINES`] lines or
/// [`MAX_PARAGRAPH_LINK_TITLE_BYTES`] across >= 2 lines does it slice `md` at line endings
/// (bounding both line count and `bytes × lines` work, without heuristic fence skipping) so
/// `pulldown-cmark 0.13.6`'s `scan_link_title` stays strictly bounded.
fn safe_markdown_chunks(md: &str) -> Vec<(usize, &str)> {
    let mut needs_chunking = false;
    let mut run_lines = 0usize;
    let mut run_bytes = 0usize;
    let mut run_has_link = false;
    for (_, line, _) in EolLines::new(md) {
        let (_, after_quotes) = strip_quote_prefixes(line);
        if after_quotes.trim_matches([' ', '\t']).is_empty() {
            run_lines = 0;
            run_bytes = 0;
            run_has_link = false;
            continue;
        }
        if line.contains("](") {
            run_has_link = true;
        }
        run_lines += 1;
        run_bytes = run_bytes.saturating_add(line.len());
        if run_has_link
            && (run_lines > MAX_PARAGRAPH_LINK_TITLE_LINES
                || (run_lines >= 2 && run_bytes > MAX_PARAGRAPH_LINK_TITLE_BYTES))
        {
            needs_chunking = true;
            break;
        }
    }
    if !needs_chunking {
        return vec![(0, md)];
    }

    let mut chunks = Vec::new();
    let mut chunk_start = 0usize;
    let mut chunk_lines = 0usize;
    let mut chunk_bytes = 0usize;
    for (line_start, line, next_pos) in EolLines::new(md) {
        let line_len = next_pos.saturating_sub(line_start);
        if line_len >= HUGE_LINE_ISOLATION_BYTES {
            if line_start > chunk_start {
                chunks.push((chunk_start, &md[chunk_start..line_start]));
            }
            chunks.push((line_start, &md[line_start..next_pos]));
            chunk_start = next_pos;
            chunk_lines = 0;
            chunk_bytes = 0;
            continue;
        }
        chunk_lines += 1;
        chunk_bytes = chunk_bytes.saturating_add(line_len);
        let is_blank = strip_quote_prefixes(line).1.trim_matches([' ', '\t']).is_empty();
        if chunk_lines >= MAX_PARAGRAPH_LINK_TITLE_LINES
            || chunk_bytes.saturating_mul(chunk_lines) >= MAX_CHUNK_WORK_PRODUCT
            || (is_blank && chunk_lines >= 32)
        {
            chunks.push((chunk_start, &md[chunk_start..next_pos]));
            chunk_start = next_pos;
            chunk_lines = 0;
            chunk_bytes = 0;
        }
    }
    if chunk_start < md.len() {
        chunks.push((chunk_start, &md[chunk_start..]));
    }
    chunks
}

fn heading_level_num(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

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

// ----- Document preview cache (main code pane) -----------------------------------------

/// One clickable link hit-span on a rendered document row. Columns are 0-based display cells
/// relative to the rendered content area (after subtracting `margin_x`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdLink {
    pub row: usize,
    pub col_start: usize,
    pub col_end: usize,
    pub dest_idx: usize,
}

/// One Markdown link collected in document order for the `gf` Links picker and click targets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdLinkEntry {
    pub label: String,
    pub dest: String,
    pub source_line: usize,
    pub rendered_row: Option<usize>,
}

struct PendingCodeBlock {
    row_start: usize,
    row_end: usize,
    lang: LanguageId,
    quote_depth: usize,
    width: usize,
    code: String,
}

/// Cached full-document Markdown preview bound to `(buf.rev, width, theme_gen)`.
#[derive(Default)]
pub struct MarkdownDocCache {
    rev: u64,
    width: usize,
    theme_gen: u64,
    lines: Vec<Line<'static>>,
    row_to_source: Vec<usize>,
    /// Sorted `(source_line, first_rendered_row)` pairs for O(log N) source→row jumps.
    source_to_row: Vec<(usize, usize)>,
    link_entries: Vec<MdLinkEntry>,
    /// Sorted by `(row, col_start)` for O(log N) click hit-testing.
    link_spans: Vec<MdLink>,
    pending_code: Vec<PendingCodeBlock>,
    truncated: bool,
    last_rendered_source_line: usize,
}

impl MarkdownDocCache {
    pub fn clear(&mut self) {
        self.rev = 0;
        self.width = 0;
        self.theme_gen = 0;
        self.lines.clear();
        self.row_to_source.clear();
        self.source_to_row.clear();
        self.link_entries.clear();
        self.link_spans.clear();
        self.pending_code.clear();
        self.truncated = false;
        self.last_rendered_source_line = 0;
    }

    pub fn total_lines(&self) -> usize {
        self.lines.len()
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn rev(&self) -> u64 {
        self.rev
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub fn lines(&self) -> &[Line<'static>] {
        &self.lines
    }

    pub fn slice(&self, skip: usize, take: usize) -> &[Line<'static>] {
        if skip >= self.lines.len() || take == 0 {
            return &[];
        }
        let end = skip.saturating_add(take).min(self.lines.len());
        &self.lines[skip..end]
    }

    /// Rebuilds the cached document preview when `(buf.rev, width, theme_gen)` changes.
    pub fn update(&mut self, buf: &SourceBuffer, width: usize, theme_gen: u64, theme: &Theme) -> usize {
        let width = width.max(8);
        if self.rev == buf.rev && self.width == width && self.theme_gen == theme_gen {
            return self.lines.len();
        }
        let md = if buf.text.len() > MAX_MARKDOWN_INPUT_BYTES {
            crate::util::truncate_on_char_boundary(&buf.text, MAX_MARKDOWN_INPUT_BYTES)
        } else {
            buf.text.as_ref()
        };
        let mut hl_budget = HighlightBudget::new();
        let res = render_markdown_core(md, Some(buf), width, theme, true, &mut hl_budget, RenderOptions::document());
        let mut source_to_row: Vec<(usize, usize)> = Vec::new();
        for (row, &src) in res.row_to_source.iter().enumerate() {
            match source_to_row.last() {
                Some(&(last_src, _)) if src <= last_src => {}
                _ => source_to_row.push((src, row)),
            }
        }
        self.rev = buf.rev;
        self.width = width;
        self.theme_gen = theme_gen;
        self.lines = res.lines;
        self.row_to_source = res.row_to_source;
        self.source_to_row = source_to_row;
        self.link_entries = res.link_entries;
        self.link_spans = res.link_spans;
        self.pending_code = res.pending_code;
        self.truncated = res.truncated;
        self.last_rendered_source_line = res.last_src_line;
        self.lines.len()
    }

    /// Lazily highlights any unhighlighted fenced code blocks intersecting `top..top + rows`,
    /// bounded to [`LAZY_HIGHLIGHT_FRAME_BUDGET`] (16 ms) per frame.
    pub fn highlight_visible(&mut self, top: usize, rows: usize, theme: &Theme) {
        if self.pending_code.is_empty() || rows == 0 {
            return;
        }
        let vis_end = top.saturating_add(rows);
        if !self.pending_code.iter().any(|b| b.row_start < vis_end && b.row_end > top) {
            return;
        }
        let deadline = Instant::now() + LAZY_HIGHLIGHT_FRAME_BUDGET;
        let mut remaining = Vec::with_capacity(self.pending_code.len());
        let pending = std::mem::take(&mut self.pending_code);
        let mut expired = false;
        for blk in pending {
            if !expired && blk.row_start < vis_end && blk.row_end > top {
                if Instant::now() >= deadline {
                    expired = true;
                    remaining.push(blk);
                    continue;
                }
                let expected = blk.row_end.saturating_sub(blk.row_start);
                if expected > 0 && blk.row_end <= self.lines.len() {
                    let re = render_code_body_lines(
                        blk.lang,
                        &blk.code,
                        blk.width,
                        blk.quote_depth,
                        theme,
                        Some(deadline),
                        expected,
                    );
                    if re.len() == expected {
                        self.lines[blk.row_start..blk.row_end].clone_from_slice(&re);
                    }
                }
                // Drop block once attempted so a single slow block never re-triggers every frame.
            } else {
                remaining.push(blk);
            }
        }
        self.pending_code = remaining;
    }

    /// Maps a 0-based source line to its first rendered row, returning `None` when the preview
    /// was truncated and `line` lies past the last rendered source line.
    pub fn rendered_row_for_source(&self, line: usize) -> Option<usize> {
        if self.truncated && line > self.last_rendered_source_line {
            return None;
        }
        if self.source_to_row.is_empty() {
            return Some(0);
        }
        let idx = self.source_to_row.partition_point(|&(src, _)| src <= line);
        if idx == 0 { Some(self.source_to_row[0].1) } else { Some(self.source_to_row[idx - 1].1) }
    }

    /// Maps a 0-based rendered row back to its approximate 0-based source line.
    pub fn source_line_for_row(&self, row: usize) -> usize {
        self.row_to_source.get(row).copied().or_else(|| self.row_to_source.last().copied()).unwrap_or(0)
    }

    /// Returns the raw destination URL/path of the link at rendered `(row, col)`, where `col`
    /// is 0-based inside the content area (after subtracting `margin_x`).
    pub fn link_at(&self, row: usize, col: usize) -> Option<&str> {
        let start = self.link_spans.partition_point(|s| s.row < row);
        for span in self.link_spans[start..].iter().take_while(|s| s.row == row) {
            if col >= span.col_start && col < span.col_end {
                return self.link_entries.get(span.dest_idx).map(|e| e.dest.as_str());
            }
            if span.col_start > col {
                break;
            }
        }
        None
    }

    /// All Markdown links collected in document order (for the `gf` Links picker).
    pub fn links(&self) -> &[MdLinkEntry] {
        &self.link_entries
    }

    #[cfg(test)]
    pub(crate) fn pending_code_blocks(&self) -> usize {
        self.pending_code.len()
    }
}

// ----- Incremental AI transcript cache -------------------------------------------------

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
            let avail = b.lines.len() - skip;
            let n = avail.min(remaining);
            dst.extend(b.lines[skip..skip + n].iter().cloned());
            skip = 0;
            remaining -= n;
        }
        if remaining > 0
            && let Some(t) = &self.tail
            && skip < t.lines.len()
        {
            let n = (t.lines.len() - skip).min(remaining);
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
        SplitKind::Markdown => {
            render_markdown_core(
                blk.text,
                None,
                width,
                theme,
                highlight_unclosed_code,
                hl_budget,
                RenderOptions::compact(),
            )
            .lines
        }
        SplitKind::RawCode { tag, show_header } => {
            let mut out = DocOut::new(false, MAX_RENDERED_LINES);
            let display_tag = if show_header { tag } else { "" };
            emit_code_block(
                &mut out,
                display_tag,
                LanguageId::PlainText,
                blk.text,
                width,
                0,
                theme,
                false,
                hl_budget,
                RenderOptions::compact(),
                0,
            );
            out.lines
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
    render_markdown_core(md, None, width, theme, true, &mut hl_budget, RenderOptions::compact()).lines
}

// ----- Core pulldown-cmark renderer ----------------------------------------------------

type InlinePiece = (String, Style, Option<usize>);

struct DocOut {
    lines: Vec<Line<'static>>,
    row_to_source: Vec<usize>,
    link_entries: Vec<MdLinkEntry>,
    link_spans: Vec<MdLink>,
    pending_code: Vec<PendingCodeBlock>,
    track_source: bool,
    max_rows: usize,
    truncated: bool,
    last_src_line: usize,
}

impl DocOut {
    fn new(track_source: bool, max_rows: usize) -> Self {
        Self {
            lines: Vec::new(),
            row_to_source: Vec::new(),
            link_entries: Vec::new(),
            link_spans: Vec::new(),
            pending_code: Vec::new(),
            track_source,
            max_rows,
            truncated: false,
            last_src_line: 0,
        }
    }

    fn is_full(&self) -> bool {
        self.lines.len() >= self.max_rows
    }

    fn remaining(&self) -> usize {
        self.max_rows.saturating_sub(self.lines.len())
    }

    fn push(&mut self, line: Line<'static>, src_line: usize) -> bool {
        if self.lines.len() >= self.max_rows {
            self.truncated = true;
            return false;
        }
        self.lines.push(line);
        if self.track_source {
            self.row_to_source.push(src_line);
            self.last_src_line = self.last_src_line.max(src_line);
        }
        true
    }

    fn push_link_span(&mut self, row: usize, col_start: usize, col_end: usize, dest_idx: usize) {
        if !self.track_source || col_end <= col_start {
            return;
        }
        if let Some(entry) = self.link_entries.get_mut(dest_idx) {
            entry.rendered_row.get_or_insert(row);
        }
        if let Some(last) = self.link_spans.last_mut()
            && last.row == row
            && last.dest_idx == dest_idx
            && last.col_end == col_start
        {
            last.col_end = col_end;
            return;
        }
        if self.link_spans.len() < MAX_MD_LINK_SPANS {
            self.link_spans.push(MdLink { row, col_start, col_end, dest_idx });
        }
    }
}

struct ActiveLink {
    /// Display-bounded prefix of the link destination (never holds an uncapped reference URL).
    dest_preview: String,
    dest_truncated: bool,
    label_buf: String,
    has_image: bool,
    entry_idx: Option<usize>,
}

struct TableBuilder {
    alignments: Vec<Alignment>,
    header: Option<Vec<Vec<InlinePiece>>>,
    header_src_line: usize,
    rows: Vec<Vec<Vec<InlinePiece>>>,
    row_src_lines: Vec<usize>,
    cur_row: Vec<Vec<InlinePiece>>,
    cur_row_src_line: usize,
    cur_cell: Vec<InlinePiece>,
    cur_cell_bytes: usize,
    in_head: bool,
    in_cell: bool,
    truncated_rows: bool,
}

impl TableBuilder {
    fn new(alignments: Vec<Alignment>, src_line: usize) -> Self {
        Self {
            alignments,
            header: None,
            header_src_line: src_line,
            rows: Vec::new(),
            row_src_lines: Vec::new(),
            cur_row: Vec::new(),
            cur_row_src_line: src_line,
            cur_cell: Vec::new(),
            cur_cell_bytes: 0,
            in_head: false,
            in_cell: false,
            truncated_rows: false,
        }
    }

    fn push_cell_piece(&mut self, txt: String, st: Style, link_idx: Option<usize>) {
        if !self.in_cell || self.cur_cell_bytes >= MAX_TABLE_CELL_BYTES {
            return;
        }
        let rem = MAX_TABLE_CELL_BYTES - self.cur_cell_bytes;
        let kept = if txt.len() > rem { crate::util::truncate_on_char_boundary(&txt, rem).to_string() } else { txt };
        self.cur_cell_bytes += kept.len();
        self.cur_cell.push((kept, st, link_idx));
    }
}

fn render_markdown_core(
    md: &str,
    src_buf: Option<&SourceBuffer>,
    width: usize,
    theme: &Theme,
    highlight_unclosed_code: bool,
    hl_budget: &mut HighlightBudget,
    ropts: RenderOptions,
) -> DocOut {
    let width = width.max(8);
    let prose_w = ropts.max_prose_width.map_or(width, |m| width.min(m)).max(8);

    let mut out = DocOut::new(src_buf.is_some(), ropts.max_rows);
    let body_offset = if !ropts.compact
        && let Some((n, off)) = split_yaml_frontmatter(md)
    {
        let unit = if n == 1 { "line" } else { "lines" };
        out.push(Line::from(Span::styled(format!("─── frontmatter ({n} {unit}) ───"), theme.dim)), 0);
        out.push(Line::default(), 0);
        off
    } else {
        0
    };
    let safe_body = cap_deep_containers(&md[body_offset..]);
    let opts = markdown_options_for(safe_body.as_ref());
    let chunks = safe_markdown_chunks(safe_body.as_ref());

    let mut cur: Vec<InlinePiece> = Vec::new();
    let mut cur_bytes = 0usize;
    let mut cur_overflow = false;
    let mut cur_src_line = 0usize;
    let mut style_stack: Vec<Style> = vec![theme.base];
    let mut in_code_block = false;
    let mut code_lang = LanguageId::PlainText;
    let mut code_tag = String::new();
    let mut code_buf = String::new();
    let mut code_start_line = 0usize;
    let mut quote_depth = 0usize;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut pending_item_prefix: Option<(String, Style)> = None;
    let mut active_heading: Option<HeadingLevel> = None;
    let mut link_stack: Vec<ActiveLink> = Vec::new();
    let mut image_depth = 0usize;
    let mut image_alt = String::new();
    let mut table: Option<TableBuilder> = None;

    let current_style = |stack: &[Style]| stack.last().copied().unwrap_or(theme.base);
    let line_of = |byte_off: usize| src_buf.map_or(0, |b| b.line_of_byte(body_offset + byte_off));

    let push_inline = |table: &mut Option<TableBuilder>,
                       cur: &mut Vec<InlinePiece>,
                       cur_bytes: &mut usize,
                       cur_overflow: &mut bool,
                       block_cap: usize,
                       cur_src: &mut usize,
                       txt: String,
                       st: Style,
                       link_idx: Option<usize>,
                       src_line: usize| {
        if let Some(tb) = table.as_mut() {
            tb.push_cell_piece(txt, st, link_idx);
        } else {
            if *cur_bytes >= block_cap {
                *cur_overflow = true;
                return;
            }
            if cur.is_empty() {
                *cur_src = src_line;
            }
            let rem = block_cap - *cur_bytes;
            let kept = if txt.len() > rem {
                *cur_overflow = true;
                crate::util::truncate_on_char_boundary(&txt, rem).to_string()
            } else {
                txt
            };
            *cur_bytes += kept.len();
            if !kept.is_empty() {
                cur.push((kept, st, link_idx));
            }
        }
    };

    'chunks: for (chunk_idx, (chunk_off, chunk)) in chunks.into_iter().enumerate() {
        if out.is_full() || cur_overflow {
            out.truncated = true;
            break;
        }
        if chunk_idx > 0 {
            // Reset per-chunk block/inline stacks cleanly between hostile-path chunks.
            flush_wrapped(
                &mut out,
                &mut cur,
                &mut cur_bytes,
                cur_src_line,
                prose_w,
                quote_depth,
                &mut pending_item_prefix,
                &list_stack,
                theme,
            );
            style_stack.truncate(1);
            in_code_block = false;
            code_buf.clear();
            code_tag.clear();
            code_lang = LanguageId::PlainText;
            quote_depth = 0;
            list_stack.clear();
            pending_item_prefix = None;
            active_heading = None;
            link_stack.clear();
            image_depth = 0;
            image_alt.clear();
            table = None;
        }
        let parser = Parser::new_ext(chunk, opts).into_offset_iter();
        for (ev, range) in parser {
            if out.is_full() {
                out.truncated = true;
                break 'chunks;
            }
            if cur_overflow {
                flush_wrapped(
                    &mut out,
                    &mut cur,
                    &mut cur_bytes,
                    cur_src_line,
                    prose_w,
                    quote_depth,
                    &mut pending_item_prefix,
                    &list_stack,
                    theme,
                );
                out.truncated = true;
                break 'chunks;
            }
            let block_cap =
                out.remaining().saturating_mul(prose_w.saturating_mul(4)).clamp(8192, MAX_BLOCK_INLINE_BYTES);
            let ev_line = line_of(chunk_off + range.start);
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
                            ropts,
                            code_start_line,
                        );
                        out.push(Line::default(), ev_line);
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
                        flush_wrapped(
                            &mut out,
                            &mut cur,
                            &mut cur_bytes,
                            cur_src_line,
                            prose_w,
                            quote_depth,
                            &mut pending_item_prefix,
                            &list_stack,
                            theme,
                        );
                        active_heading = Some(level);
                        cur_src_line = ev_line;
                        let st = heading_style(level, theme, ropts.compact);
                        style_stack.push(st);
                        if ropts.compact {
                            let marker = match level {
                                HeadingLevel::H1 => "# ",
                                HeadingLevel::H2 => "## ",
                                _ => "### ",
                            };
                            cur.push((marker.to_string(), theme.dim, None));
                        } else {
                            let prefix = match level {
                                HeadingLevel::H1 | HeadingLevel::H2 => None,
                                HeadingLevel::H3 => Some("▸ "),
                                HeadingLevel::H4 => Some("▪ "),
                                HeadingLevel::H5 | HeadingLevel::H6 => Some("· "),
                            };
                            if let Some(p) = prefix {
                                cur.push((p.to_string(), theme.dim, None));
                            }
                        }
                    }
                    Tag::Paragraph => {
                        if cur.is_empty() {
                            cur_src_line = ev_line;
                        }
                    }
                    Tag::BlockQuote(_) => {
                        flush_wrapped(
                            &mut out,
                            &mut cur,
                            &mut cur_bytes,
                            cur_src_line,
                            prose_w,
                            quote_depth,
                            &mut pending_item_prefix,
                            &list_stack,
                            theme,
                        );
                        quote_depth += 1;
                        if quote_depth <= MAX_QUOTE_DEPTH {
                            style_stack.push(current_style(&style_stack).patch(theme.dim));
                        }
                    }
                    Tag::CodeBlock(kind) => {
                        flush_wrapped(
                            &mut out,
                            &mut cur,
                            &mut cur_bytes,
                            cur_src_line,
                            prose_w,
                            quote_depth,
                            &mut pending_item_prefix,
                            &list_stack,
                            theme,
                        );
                        in_code_block = true;
                        code_buf.clear();
                        code_start_line = ev_line;
                        match kind {
                            CodeBlockKind::Fenced(info) => {
                                let first = info.split_whitespace().next().unwrap_or("");
                                code_tag = text::sanitize_inline(first);
                                code_lang = languages::from_fence_tag(first);
                                // Body begins on the line after the opening fence.
                                code_start_line = ev_line.saturating_add(1);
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
                                &mut cur_bytes,
                                cur_src_line,
                                prose_w,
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
                                &mut cur_bytes,
                                cur_src_line,
                                prose_w,
                                quote_depth,
                                &mut pending_item_prefix,
                                &list_stack,
                                theme,
                            );
                        }
                        cur_src_line = ev_line;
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
                        pending_item_prefix = Some((marker, theme.syntax(HighlightKind::Keyword)));
                    }
                    Tag::Table(alignments) => {
                        flush_wrapped(
                            &mut out,
                            &mut cur,
                            &mut cur_bytes,
                            cur_src_line,
                            prose_w,
                            quote_depth,
                            &mut pending_item_prefix,
                            &list_stack,
                            theme,
                        );
                        table = Some(TableBuilder::new(alignments, ev_line));
                    }
                    Tag::TableHead => {
                        if let Some(tb) = table.as_mut() {
                            tb.in_head = true;
                            tb.header_src_line = ev_line;
                            tb.cur_row.clear();
                        }
                    }
                    Tag::TableRow => {
                        if let Some(tb) = table.as_mut() {
                            tb.cur_row.clear();
                            tb.cur_row_src_line = ev_line;
                        }
                    }
                    Tag::TableCell => {
                        if let Some(tb) = table.as_mut() {
                            tb.in_cell = true;
                            tb.cur_cell.clear();
                            tb.cur_cell_bytes = 0;
                        }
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
                    Tag::Link { dest_url, .. } => {
                        if !out.track_source && !ropts.show_link_urls {
                            // AI compact mode neither indexes links nor displays `(url)` suffixes;
                            // avoid allocating/cloning `dest_url` (defeats reference-link bombs).
                            link_stack.push(ActiveLink {
                                dest_preview: String::new(),
                                dest_truncated: false,
                                label_buf: String::new(),
                                has_image: false,
                                entry_idx: None,
                            });
                        } else {
                            let raw = dest_url.as_ref().trim();
                            let capped_dest = crate::util::truncate_on_char_boundary(raw, MAX_MD_LINK_DEST_BYTES);
                            let entry_idx =
                                if out.track_source && !capped_dest.is_empty() && out.link_entries.len() < MAX_MD_LINKS
                                {
                                    let idx = out.link_entries.len();
                                    out.link_entries.push(MdLinkEntry {
                                        label: String::new(),
                                        dest: capped_dest.to_string(),
                                        source_line: ev_line,
                                        rendered_row: None,
                                    });
                                    Some(idx)
                                } else {
                                    None
                                };
                            let preview_cap = MAX_URL_DISPLAY_CHARS * 4 + 16;
                            let preview_slice = crate::util::truncate_on_char_boundary(raw, preview_cap);
                            let dest_truncated = preview_slice.len() < raw.len();
                            link_stack.push(ActiveLink {
                                dest_preview: preview_slice.to_string(),
                                dest_truncated,
                                label_buf: String::new(),
                                has_image: false,
                                entry_idx,
                            });
                        }
                        style_stack
                            .push(current_style(&style_stack).patch(theme.info).add_modifier(Modifier::UNDERLINED));
                    }
                    Tag::Image { .. } => {
                        if let Some(active) = link_stack.last_mut() {
                            active.has_image = true;
                        }
                        image_depth += 1;
                        if image_depth == 1 {
                            image_alt.clear();
                        }
                    }
                    _ => {}
                },
                Event::End(end) => match end {
                    TagEnd::Heading(_) => {
                        let level = active_heading.take();
                        flush_wrapped(
                            &mut out,
                            &mut cur,
                            &mut cur_bytes,
                            cur_src_line,
                            prose_w,
                            quote_depth,
                            &mut pending_item_prefix,
                            &list_stack,
                            theme,
                        );
                        if style_stack.len() > 1 {
                            style_stack.pop();
                        }
                        if !ropts.compact {
                            let qprefix = "│ ".repeat(quote_depth.min(MAX_QUOTE_DEPTH));
                            let rule_w = prose_w.saturating_sub(text::line_width(&qprefix, 4)).max(8);
                            match level {
                                Some(HeadingLevel::H1) => {
                                    let mut spans = Vec::new();
                                    if !qprefix.is_empty() {
                                        spans.push(Span::styled(qprefix, theme.dim));
                                    }
                                    spans.push(Span::styled("═".repeat(rule_w), theme.syntax(HighlightKind::Function)));
                                    out.push(Line::from(spans), cur_src_line);
                                }
                                Some(HeadingLevel::H2) => {
                                    let mut spans = Vec::new();
                                    if !qprefix.is_empty() {
                                        spans.push(Span::styled(qprefix, theme.dim));
                                    }
                                    spans.push(Span::styled("─".repeat(rule_w), theme.dim));
                                    out.push(Line::from(spans), cur_src_line);
                                }
                                _ => {}
                            }
                        }
                        out.push(Line::default(), cur_src_line);
                    }
                    TagEnd::Paragraph => {
                        flush_wrapped(
                            &mut out,
                            &mut cur,
                            &mut cur_bytes,
                            cur_src_line,
                            prose_w,
                            quote_depth,
                            &mut pending_item_prefix,
                            &list_stack,
                            theme,
                        );
                        if list_stack.is_empty() {
                            out.push(Line::default(), ev_line);
                        }
                    }
                    TagEnd::BlockQuote(_) => {
                        flush_wrapped(
                            &mut out,
                            &mut cur,
                            &mut cur_bytes,
                            cur_src_line,
                            prose_w,
                            quote_depth,
                            &mut pending_item_prefix,
                            &list_stack,
                            theme,
                        );
                        let prev_depth = quote_depth;
                        quote_depth = quote_depth.saturating_sub(1);
                        if prev_depth <= MAX_QUOTE_DEPTH && style_stack.len() > 1 {
                            style_stack.pop();
                        }
                        if quote_depth < MAX_QUOTE_DEPTH && out.lines.last().is_some_and(|l| !l.spans.is_empty()) {
                            out.push(Line::default(), ev_line);
                        }
                    }
                    TagEnd::List(_) => {
                        list_stack.pop();
                        if list_stack.is_empty() && out.lines.last().is_some_and(|l| !l.spans.is_empty()) {
                            out.push(Line::default(), ev_line);
                        }
                    }
                    TagEnd::Item => {
                        if !cur.is_empty() {
                            flush_wrapped(
                                &mut out,
                                &mut cur,
                                &mut cur_bytes,
                                cur_src_line,
                                prose_w,
                                quote_depth,
                                &mut pending_item_prefix,
                                &list_stack,
                                theme,
                            );
                        } else {
                            pending_item_prefix = None;
                        }
                    }
                    TagEnd::TableCell => {
                        if let Some(tb) = table.as_mut() {
                            tb.in_cell = false;
                            if tb.cur_row.len() < MAX_TABLE_COLS {
                                tb.cur_row.push(std::mem::take(&mut tb.cur_cell));
                            } else {
                                tb.cur_cell.clear();
                            }
                            tb.cur_cell_bytes = 0;
                        }
                    }
                    TagEnd::TableHead => {
                        if let Some(tb) = table.as_mut() {
                            tb.in_head = false;
                            tb.header = Some(std::mem::take(&mut tb.cur_row));
                        }
                    }
                    TagEnd::TableRow => {
                        if let Some(tb) = table.as_mut() {
                            if tb.rows.len() < MAX_TABLE_ROWS {
                                tb.rows.push(std::mem::take(&mut tb.cur_row));
                                tb.row_src_lines.push(tb.cur_row_src_line);
                            } else {
                                tb.cur_row.clear();
                                tb.truncated_rows = true;
                            }
                        }
                    }
                    TagEnd::Table => {
                        if let Some(tb) = table.take() {
                            emit_table(&mut out, tb, width, quote_depth.min(MAX_QUOTE_DEPTH), theme);
                            out.push(Line::default(), ev_line);
                        }
                    }
                    TagEnd::Link => {
                        if style_stack.len() > 1 {
                            style_stack.pop();
                        }
                        if let Some(active) = link_stack.pop() {
                            if let Some(idx) = active.entry_idx
                                && let Some(entry) = out.link_entries.get_mut(idx)
                            {
                                let clean_lbl = text::sanitize_inline(active.label_buf.trim());
                                entry.label = if clean_lbl.is_empty() {
                                    let fallback =
                                        crate::util::truncate_on_char_boundary(&entry.dest, MAX_MD_LINK_LABEL_BYTES);
                                    text::sanitize_inline(fallback)
                                } else {
                                    clean_lbl
                                };
                            }
                            if ropts.show_link_urls && !active.has_image && !active.dest_preview.is_empty() {
                                let clean_url = text::sanitize_inline(&active.dest_preview);
                                let same_as_label = !active.dest_truncated && clean_url == active.label_buf.trim();
                                if !clean_url.is_empty() && !same_as_label {
                                    let mut clipped = crate::tui::render::clip(&clean_url, MAX_URL_DISPLAY_CHARS);
                                    if active.dest_truncated && !clipped.ends_with('…') {
                                        clipped =
                                            crate::tui::render::clip(&format!("{clipped}…"), MAX_URL_DISPLAY_CHARS);
                                    }
                                    push_inline(
                                        &mut table,
                                        &mut cur,
                                        &mut cur_bytes,
                                        &mut cur_overflow,
                                        block_cap,
                                        &mut cur_src_line,
                                        format!(" ({clipped})"),
                                        theme.dim,
                                        active.entry_idx,
                                        ev_line,
                                    );
                                }
                            }
                        }
                    }
                    TagEnd::Image => {
                        if image_depth > 0 {
                            image_depth -= 1;
                            if image_depth == 0 {
                                let alt = text::sanitize_inline(image_alt.trim());
                                let label = if alt.is_empty() { "[img]".to_string() } else { format!("[img: {alt}]") };
                                let cur_link = link_stack.last().and_then(|a| a.entry_idx);
                                if let Some(active) = link_stack.last_mut() {
                                    push_capped(&mut active.label_buf, &label, 512);
                                }
                                push_inline(
                                    &mut table,
                                    &mut cur,
                                    &mut cur_bytes,
                                    &mut cur_overflow,
                                    block_cap,
                                    &mut cur_src_line,
                                    label,
                                    theme.dim,
                                    cur_link,
                                    ev_line,
                                );
                                image_alt.clear();
                            }
                        }
                    }
                    TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough if style_stack.len() > 1 => {
                        style_stack.pop();
                    }
                    _ => {}
                },
                Event::TaskListMarker(checked) => {
                    let depth = list_stack.len().saturating_sub(1).min(MAX_LIST_DEPTH);
                    let indent = "  ".repeat(depth);
                    let (glyph, st) =
                        if checked { ("☑ ", theme.syntax(HighlightKind::String)) } else { ("☐ ", theme.dim) };
                    pending_item_prefix = Some((format!("{indent}{glyph}"), st));
                }
                Event::Text(t) => {
                    if image_depth > 0 {
                        push_capped(&mut image_alt, &t, 256);
                        continue;
                    }
                    let clean = sanitize_preserve_spaces(&t);
                    if !clean.is_empty() {
                        if let Some(active) = link_stack.last_mut() {
                            push_capped(&mut active.label_buf, &clean, 512);
                        }
                        let cur_link = link_stack.last().and_then(|a| a.entry_idx);
                        push_inline(
                            &mut table,
                            &mut cur,
                            &mut cur_bytes,
                            &mut cur_overflow,
                            block_cap,
                            &mut cur_src_line,
                            clean,
                            current_style(&style_stack),
                            cur_link,
                            ev_line,
                        );
                    }
                }
                Event::Code(t) => {
                    if image_depth > 0 {
                        push_capped(&mut image_alt, &t, 256);
                        continue;
                    }
                    let clean = sanitize_preserve_spaces(&t);
                    if !clean.is_empty() {
                        if let Some(active) = link_stack.last_mut() {
                            push_capped(&mut active.label_buf, &clean, 512);
                        }
                        let st = theme.syntax(HighlightKind::String);
                        let cur_link = link_stack.last().and_then(|a| a.entry_idx);
                        push_inline(
                            &mut table,
                            &mut cur,
                            &mut cur_bytes,
                            &mut cur_overflow,
                            block_cap,
                            &mut cur_src_line,
                            clean,
                            st,
                            cur_link,
                            ev_line,
                        );
                    }
                }
                Event::SoftBreak => {
                    if image_depth > 0 {
                        push_capped(&mut image_alt, " ", 256);
                        continue;
                    }
                    if let Some(active) = link_stack.last_mut() {
                        push_capped(&mut active.label_buf, " ", 512);
                    }
                    let cur_link = link_stack.last().and_then(|a| a.entry_idx);
                    push_inline(
                        &mut table,
                        &mut cur,
                        &mut cur_bytes,
                        &mut cur_overflow,
                        block_cap,
                        &mut cur_src_line,
                        " ".to_string(),
                        current_style(&style_stack),
                        cur_link,
                        ev_line,
                    );
                }
                Event::HardBreak => {
                    if table.is_some() {
                        let cur_link = link_stack.last().and_then(|a| a.entry_idx);
                        push_inline(
                            &mut table,
                            &mut cur,
                            &mut cur_bytes,
                            &mut cur_overflow,
                            block_cap,
                            &mut cur_src_line,
                            " ".to_string(),
                            current_style(&style_stack),
                            cur_link,
                            ev_line,
                        );
                    } else {
                        flush_wrapped(
                            &mut out,
                            &mut cur,
                            &mut cur_bytes,
                            cur_src_line,
                            prose_w,
                            quote_depth,
                            &mut pending_item_prefix,
                            &list_stack,
                            theme,
                        );
                    }
                }
                Event::Rule => {
                    flush_wrapped(
                        &mut out,
                        &mut cur,
                        &mut cur_bytes,
                        cur_src_line,
                        prose_w,
                        quote_depth,
                        &mut pending_item_prefix,
                        &list_stack,
                        theme,
                    );
                    let qprefix = "│ ".repeat(quote_depth.min(MAX_QUOTE_DEPTH));
                    let rule_w = if ropts.compact {
                        width.min(80)
                    } else {
                        prose_w.saturating_sub(text::line_width(&qprefix, 4)).max(8)
                    };
                    let mut spans = Vec::new();
                    if !qprefix.is_empty() {
                        spans.push(Span::styled(qprefix, theme.dim));
                    }
                    spans.push(Span::styled("─".repeat(rule_w), theme.dim));
                    out.push(Line::from(spans), ev_line);
                    if !ropts.compact {
                        out.push(Line::default(), ev_line);
                    }
                }
                Event::Html(t) | Event::InlineHtml(t) => {
                    let clean = sanitize_preserve_spaces(&t);
                    if !clean.is_empty() {
                        let cur_link = link_stack.last().and_then(|a| a.entry_idx);
                        push_inline(
                            &mut table,
                            &mut cur,
                            &mut cur_bytes,
                            &mut cur_overflow,
                            block_cap,
                            &mut cur_src_line,
                            clean,
                            theme.dim,
                            cur_link,
                            ev_line,
                        );
                    }
                }
                _ => {}
            }
        }
    }
    if !out.truncated {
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
                ropts,
                code_start_line,
            );
        } else if let Some(tb) = table.take() {
            emit_table(&mut out, tb, width, quote_depth.min(MAX_QUOTE_DEPTH), theme);
        } else {
            flush_wrapped(
                &mut out,
                &mut cur,
                &mut cur_bytes,
                cur_src_line,
                prose_w,
                quote_depth,
                &mut pending_item_prefix,
                &list_stack,
                theme,
            );
        }
    }
    if cur_overflow {
        out.truncated = true;
    }
    if out.truncated || out.lines.len() >= ropts.max_rows {
        out.truncated = true;
        let keep = ropts.max_rows.saturating_sub(1);
        out.lines.truncate(keep);
        if out.track_source {
            out.row_to_source.truncate(keep);
            out.link_spans.retain(|s| s.row < keep);
        }
        for blk in &mut out.pending_code {
            blk.row_end = blk.row_end.min(keep);
        }
        out.pending_code.retain(|blk| blk.row_start < blk.row_end);
        let msg =
            if ropts.compact { "[… output truncated …]" } else { "[… truncated — press Space M for raw …]" };
        let last_src = out.last_src_line;
        out.lines.push(Line::from(Span::styled(msg, theme.dim)));
        if out.track_source {
            out.row_to_source.push(last_src);
        }
    }
    out
}

fn heading_style(level: HeadingLevel, theme: &Theme, compact: bool) -> Style {
    if compact {
        return match level {
            HeadingLevel::H1 => {
                theme.syntax(HighlightKind::Function).add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            }
            HeadingLevel::H2 => theme.syntax(HighlightKind::Function).add_modifier(Modifier::BOLD),
            _ => theme.syntax(HighlightKind::Type).add_modifier(Modifier::BOLD),
        };
    }
    match level {
        HeadingLevel::H1 | HeadingLevel::H2 => theme.syntax(HighlightKind::Function).add_modifier(Modifier::BOLD),
        HeadingLevel::H3 => theme.syntax(HighlightKind::Type).add_modifier(Modifier::BOLD),
        HeadingLevel::H4 => theme.syntax(HighlightKind::Type),
        HeadingLevel::H5 => theme.base.add_modifier(Modifier::BOLD),
        HeadingLevel::H6 => theme.dim.add_modifier(Modifier::BOLD | Modifier::ITALIC),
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

fn emit_table(out: &mut DocOut, tb: TableBuilder, width: usize, quote_depth: usize, theme: &Theme) {
    let ncols_raw = tb
        .header
        .as_ref()
        .map_or(0, Vec::len)
        .max(tb.rows.iter().map(Vec::len).max().unwrap_or(0))
        .max(tb.alignments.len());
    if ncols_raw == 0 || out.is_full() {
        return;
    }
    let ncols = ncols_raw.min(MAX_TABLE_COLS);
    let qprefix = "│ ".repeat(quote_depth.min(MAX_QUOTE_DEPTH));
    let qprefix_w = text::line_width(&qprefix, 4);
    let table_w = width.saturating_sub(qprefix_w).max(8);

    // Each visible column needs `│ ` + ` ` (3 border/padding cells) plus 1 closing `│`, and >= 1 content cell.
    let vis_cols = table_w.saturating_sub(1).div_euclid(4).max(1).min(ncols);
    let hidden_cols = ncols.saturating_sub(vis_cols);
    let avail = table_w.saturating_sub(3 * vis_cols + 1).max(vis_cols);

    // Measure natural display width of each visible column.
    let mut natural = vec![3usize; vis_cols];
    let measure_row = |row: &[Vec<InlinePiece>], natural: &mut [usize]| {
        for (c, cell) in row.iter().take(vis_cols).enumerate() {
            let w: usize = cell.iter().map(|(t, _, _)| text::line_width(t, 4)).sum();
            natural[c] = natural[c].max(w);
        }
    };
    if let Some(h) = &tb.header {
        measure_row(h, &mut natural);
    }
    for r in &tb.rows {
        measure_row(r, &mut natural);
    }

    // Proportional column sizing to fit inside `avail`.
    let sum_nat: usize = natural.iter().sum();
    let col_w: Vec<usize> = if sum_nat <= avail {
        natural
    } else {
        let min_w = (avail / vis_cols).clamp(1, 3);
        let mut widths = vec![min_w; vis_cols];
        let mut extra = avail.saturating_sub(min_w * vis_cols);
        let demands: Vec<usize> = natural.iter().map(|&n| n.saturating_sub(min_w)).collect();
        let total_demand: usize = demands.iter().sum();
        if total_demand > 0 && extra > 0 {
            for (c, &d) in demands.iter().enumerate() {
                let share = ((d as u128 * extra as u128) / total_demand as u128) as usize;
                let give = share.min(d);
                widths[c] += give;
            }
            let used: usize = widths.iter().sum();
            extra = avail.saturating_sub(used);
            // Distribute rounding remainder to columns still below natural width.
            for c in 0..vis_cols {
                if extra == 0 {
                    break;
                }
                if widths[c] < natural[c] {
                    widths[c] += 1;
                    extra -= 1;
                }
            }
        }
        widths
    };

    let make_border = |left: char, mid: char, right: char| -> Line<'static> {
        let mut s = String::new();
        s.push(left);
        for (i, &w) in col_w.iter().enumerate() {
            for _ in 0..w + 2 {
                s.push('─');
            }
            s.push(if i + 1 < col_w.len() { mid } else { right });
        }
        let mut spans = Vec::new();
        if !qprefix.is_empty() {
            spans.push(Span::styled(qprefix.clone(), theme.dim));
        }
        spans.push(Span::styled(s, theme.dim));
        Line::from(spans)
    };

    let emit_row = |out: &mut DocOut, cells: &[Vec<InlinePiece>], bold: bool, src_line: usize| {
        let mut wrapped: Vec<Vec<Vec<InlinePiece>>> = Vec::with_capacity(vis_cols);
        let mut row_h = 1usize;
        for (c, &w) in col_w.iter().enumerate() {
            let empty = Vec::new();
            let pieces = cells.get(c).unwrap_or(&empty);
            let styled: Vec<InlinePiece> = if bold {
                pieces.iter().map(|(t, st, li)| (t.clone(), st.add_modifier(Modifier::BOLD), *li)).collect()
            } else {
                pieces.clone()
            };
            let cell_rows = wrap_cell_spans(&styled, w, MAX_CELL_LINES);
            row_h = row_h.max(cell_rows.len());
            wrapped.push(cell_rows);
        }
        for sub in 0..row_h {
            if out.is_full() {
                break;
            }
            let row_idx = out.lines.len();
            let mut spans: Vec<Span<'static>> = Vec::with_capacity(vis_cols * 4 + 2);
            let mut col_pos = 0usize;
            if !qprefix.is_empty() {
                spans.push(Span::styled(qprefix.clone(), theme.dim));
                col_pos += qprefix_w;
            }
            for (c, &w) in col_w.iter().enumerate() {
                spans.push(Span::styled("│ ", theme.dim));
                col_pos += 2;
                let segs = wrapped[c].get(sub).map(Vec::as_slice).unwrap_or(&[]);
                let used: usize = segs.iter().map(|(t, _, _)| text::line_width(t, 4)).sum();
                let pad = w.saturating_sub(used);
                let align = tb.alignments.get(c).copied().unwrap_or(Alignment::None);
                let (lpad, rpad) = match align {
                    Alignment::Right => (pad, 0),
                    Alignment::Center => (pad / 2, pad - pad / 2),
                    Alignment::None | Alignment::Left => (0, pad),
                };
                if lpad > 0 {
                    spans.push(Span::raw(" ".repeat(lpad)));
                    col_pos += lpad;
                }
                for (t, st, li) in segs {
                    let sw = text::line_width(t, 4);
                    if let Some(dest_idx) = *li {
                        out.push_link_span(row_idx, col_pos, col_pos + sw, dest_idx);
                    }
                    spans.push(Span::styled(t.clone(), *st));
                    col_pos += sw;
                }
                if rpad > 0 {
                    spans.push(Span::raw(" ".repeat(rpad)));
                    col_pos += rpad;
                }
                spans.push(Span::raw(" "));
                col_pos += 1;
            }
            spans.push(Span::styled("│", theme.dim));
            out.push(Line::from(spans), src_line);
        }
    };

    out.push(make_border('┌', '┬', '┐'), tb.header_src_line);
    if let Some(h) = &tb.header {
        emit_row(out, h, true, tb.header_src_line);
        out.push(make_border('├', '┼', '┤'), tb.header_src_line);
    }
    for (r, &src_line) in tb.rows.iter().zip(tb.row_src_lines.iter()) {
        if out.is_full() {
            break;
        }
        emit_row(out, r, false, src_line);
    }
    let end_src = tb.row_src_lines.last().copied().unwrap_or(tb.header_src_line);
    out.push(make_border('└', '┴', '┘'), end_src);
    if hidden_cols > 0 || tb.truncated_rows {
        let mut notes = Vec::new();
        if hidden_cols > 0 {
            notes.push(format!("{hidden_cols} columns hidden — widen pane or Space M for raw"));
        }
        if tb.truncated_rows {
            notes.push("rows capped at 512 — Space M for raw".into());
        }
        let mut spans = Vec::new();
        if !qprefix.is_empty() {
            spans.push(Span::styled(qprefix, theme.dim));
        }
        spans.push(Span::styled(format!("[… {} …]", notes.join("; ")), theme.dim));
        out.push(Line::from(spans), end_src);
    }
}

/// Word-wraps (with hard fallback) a single table cell's styled spans to `width` cells and
/// at most `max_rows` lines.
fn wrap_cell_spans(pieces: &[InlinePiece], width: usize, max_rows: usize) -> Vec<Vec<InlinePiece>> {
    if max_rows == 0 || width == 0 {
        return Vec::new();
    }
    let mut tokens: Vec<(String, Style, Option<usize>, bool)> = Vec::new();
    for (txt, st, li) in pieces {
        let mut buf = String::new();
        let mut is_ws = None;
        for c in txt.chars() {
            let ws = c == ' ';
            if is_ws == Some(ws) {
                buf.push(c);
            } else {
                if !buf.is_empty() {
                    tokens.push((std::mem::take(&mut buf), *st, *li, is_ws.unwrap_or(false)));
                }
                buf.push(c);
                is_ws = Some(ws);
            }
        }
        if !buf.is_empty() {
            tokens.push((buf, *st, *li, is_ws.unwrap_or(false)));
        }
    }
    let mut rows: Vec<Vec<InlinePiece>> = Vec::new();
    let mut row: Vec<InlinePiece> = Vec::new();
    let mut col = 0usize;
    let push_seg = |r: &mut Vec<InlinePiece>, s: &str, st: Style, li: Option<usize>| {
        if let Some(last) = r.last_mut()
            && last.1 == st
            && last.2 == li
        {
            last.0.push_str(s);
        } else {
            r.push((s.to_string(), st, li));
        }
    };
    let mut ch_buf = [0u8; 4];
    'tok: for (tok, st, li, is_ws) in tokens {
        if rows.len() >= max_rows {
            break;
        }
        let tw = text::line_width(&tok, 4);
        if is_ws {
            if col > 0 && col + tw <= width {
                push_seg(&mut row, &tok, st, li);
                col += tw;
            }
            continue;
        }
        if col > 0 && col + tw > width {
            rows.push(std::mem::take(&mut row));
            if rows.len() >= max_rows {
                break;
            }
            col = 0;
        }
        if tw <= width {
            push_seg(&mut row, &tok, st, li);
            col += tw;
        } else {
            for c in tok.chars() {
                let cw = text::cells(c, col, 4).max(1);
                if col > 0 && col + cw > width {
                    rows.push(std::mem::take(&mut row));
                    if rows.len() >= max_rows {
                        break 'tok;
                    }
                    col = 0;
                }
                if cw > width {
                    // Single wide glyph wider than 1-cell column: emit ellipsis and advance.
                    push_seg(&mut row, "…", st, li);
                    col = width;
                    continue;
                }
                push_seg(&mut row, c.encode_utf8(&mut ch_buf), st, li);
                col += cw;
            }
        }
    }
    if rows.len() < max_rows && (!row.is_empty() || rows.is_empty()) {
        rows.push(row);
    }
    rows
}

#[allow(clippy::too_many_arguments)]
fn emit_code_block(
    out: &mut DocOut,
    tag: &str,
    lang: LanguageId,
    code: &str,
    width: usize,
    quote_depth: usize,
    theme: &Theme,
    highlight_code: bool,
    hl_budget: &mut HighlightBudget,
    ropts: RenderOptions,
    start_src_line: usize,
) {
    let qprefix = "│ ".repeat(quote_depth.min(MAX_QUOTE_DEPTH));
    let prefix = format!("{qprefix}│ ");
    let prefix_w = text::line_width(&prefix, 4);
    let inner_w = width.saturating_sub(prefix_w).max(8);

    let safe_tag = text::sanitize_inline(tag);
    if !safe_tag.is_empty() && safe_tag != "text" {
        let clipped_tag = crate::tui::render::clip(&safe_tag, inner_w);
        out.push(
            Line::from(vec![
                Span::styled(format!("{qprefix}┌ "), theme.dim),
                Span::styled(clipped_tag, theme.dim.add_modifier(Modifier::ITALIC)),
            ]),
            start_src_line.saturating_sub(1),
        );
    } else if !ropts.compact {
        out.push(Line::from(Span::styled(format!("{qprefix}┌"), theme.dim)), start_src_line.saturating_sub(1));
    }
    let normalized = if code.contains("\r\n") { code.replace("\r\n", "\n") } else { code.to_string() };
    let trimmed = normalized.strip_suffix('\n').unwrap_or(&normalized);

    let mut deferred = false;
    let hl = if highlight_code && lang != LanguageId::PlainText {
        if let Some(dl) = hl_budget.take_deadline() {
            highlight::highlight_snippet_until(lang, trimmed, dl)
        } else {
            deferred = !ropts.compact
                && trimmed.len() <= MAX_SNIPPET_BYTES
                && trimmed.split('\n').count() <= MAX_SNIPPET_LINES;
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let body_start = out.lines.len();
    for (idx, line) in trimmed.split('\n').enumerate() {
        if out.is_full() {
            break;
        }
        let spans = hl.get(idx).map(Vec::as_slice).unwrap_or(&[]);
        let pieces = styled_code_pieces(line, spans, theme);
        let src_line = start_src_line.saturating_add(idx);
        if pieces.is_empty() {
            out.push(Line::from(Span::styled(prefix.clone(), theme.dim)), src_line);
            continue;
        }
        let max_rows = out.remaining();
        let wrapped = hard_wrap_spans(&pieces, inner_w, max_rows);
        for row in wrapped {
            let mut line_spans = Vec::with_capacity(row.len() + 1);
            line_spans.push(Span::styled(prefix.clone(), theme.dim));
            for (t, st) in row {
                line_spans.push(Span::styled(t, st));
            }
            if !out.push(Line::from(line_spans), src_line) {
                break;
            }
        }
    }
    let body_end = out.lines.len();
    if deferred && body_end > body_start && !out.truncated {
        out.pending_code.push(PendingCodeBlock {
            row_start: body_start,
            row_end: body_end,
            lang,
            quote_depth,
            width,
            code: trimmed.to_string(),
        });
    }
    if !ropts.compact {
        let end_src = start_src_line.saturating_add(trimmed.split('\n').count());
        out.push(Line::from(Span::styled(format!("{qprefix}└"), theme.dim)), end_src);
    }
}

fn render_code_body_lines(
    lang: LanguageId,
    trimmed: &str,
    width: usize,
    quote_depth: usize,
    theme: &Theme,
    deadline: Option<Instant>,
    max_total_rows: usize,
) -> Vec<Line<'static>> {
    let qprefix = "│ ".repeat(quote_depth.min(MAX_QUOTE_DEPTH));
    let prefix = format!("{qprefix}│ ");
    let prefix_w = text::line_width(&prefix, 4);
    let inner_w = width.saturating_sub(prefix_w).max(8);
    let hl = deadline.map(|dl| highlight::highlight_snippet_until(lang, trimmed, dl)).unwrap_or_default();
    let mut out = Vec::with_capacity(max_total_rows);
    for (idx, line) in trimmed.split('\n').enumerate() {
        if out.len() >= max_total_rows {
            break;
        }
        let spans = hl.get(idx).map(Vec::as_slice).unwrap_or(&[]);
        let pieces = styled_code_pieces(line, spans, theme);
        if pieces.is_empty() {
            out.push(Line::from(Span::styled(prefix.clone(), theme.dim)));
            continue;
        }
        let max_rows = max_total_rows.saturating_sub(out.len());
        let wrapped = hard_wrap_spans(&pieces, inner_w, max_rows);
        for row in wrapped {
            if out.len() >= max_total_rows {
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
    out
}

fn styled_code_pieces(line: &str, spans: &[crate::syntax::highlight::HlSpan], theme: &Theme) -> Vec<(String, Style)> {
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
    pieces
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

#[allow(clippy::too_many_arguments)]
fn flush_wrapped(
    out: &mut DocOut,
    cur: &mut Vec<InlinePiece>,
    cur_bytes: &mut usize,
    src_line: usize,
    width: usize,
    quote_depth: usize,
    pending_item_prefix: &mut Option<(String, Style)>,
    list_stack: &[Option<u64>],
    theme: &Theme,
) {
    *cur_bytes = 0;
    if (cur.is_empty() && pending_item_prefix.is_none()) || out.is_full() {
        cur.clear();
        *pending_item_prefix = None;
        return;
    }
    let pieces = std::mem::take(cur);
    let qprefix = "│ ".repeat(quote_depth.min(MAX_QUOTE_DEPTH));
    let qprefix_w = text::line_width(&qprefix, 4);
    let first_marker = pending_item_prefix.take();
    let cont_indent = if let Some((ref m, _)) = first_marker {
        " ".repeat(text::line_width(m, 4).min(MAX_LIST_DEPTH * 2 + 8))
    } else if !list_stack.is_empty() {
        "  ".repeat(list_stack.len().min(MAX_LIST_DEPTH))
    } else {
        String::new()
    };
    let cont_indent_w = text::line_width(&cont_indent, 4);
    let first_prefix_w = qprefix_w + first_marker.as_ref().map_or(cont_indent_w, |(m, _)| text::line_width(m, 4));
    let next_prefix_w = qprefix_w + cont_indent_w;
    let first_w = width.saturating_sub(first_prefix_w).max(8);
    let next_w = width.saturating_sub(next_prefix_w).max(8);

    // Split styled pieces into word and whitespace tokens for clean word-wrapping.
    let mut tokens: Vec<(String, Style, Option<usize>, bool)> = Vec::new();
    for (txt, st, li) in pieces {
        let mut buf = String::new();
        let mut is_ws = None;
        for c in txt.chars() {
            let ws = c == ' ';
            if is_ws == Some(ws) {
                buf.push(c);
            } else {
                if !buf.is_empty() {
                    tokens.push((std::mem::take(&mut buf), st, li, is_ws.unwrap_or(false)));
                }
                buf.push(c);
                is_ws = Some(ws);
            }
        }
        if !buf.is_empty() {
            tokens.push((buf, st, li, is_ws.unwrap_or(false)));
        }
    }

    let max_rows = out.remaining();
    let mut rows: Vec<Vec<InlinePiece>> = Vec::new();
    let mut row: Vec<InlinePiece> = Vec::new();
    let mut col = 0usize;
    let mut limit = first_w;
    let push_seg = |r: &mut Vec<InlinePiece>, s: &str, st: Style, li: Option<usize>| {
        if let Some(last) = r.last_mut()
            && last.1 == st
            && last.2 == li
        {
            last.0.push_str(s);
        } else {
            r.push((s.to_string(), st, li));
        }
    };

    'tok_loop: for (tok, st, li, is_ws) in tokens {
        if rows.len() >= max_rows {
            break;
        }
        let tw = text::line_width(&tok, 4);
        if is_ws {
            if col > 0 && col + tw <= limit {
                push_seg(&mut row, &tok, st, li);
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
            push_seg(&mut row, &tok, st, li);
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
                push_seg(&mut row, c.encode_utf8(&mut ch_buf), st, li);
                col += cw;
            }
        }
    }
    if rows.len() < max_rows && (!row.is_empty() || rows.is_empty()) {
        rows.push(row);
    }
    for (idx, r) in rows.into_iter().enumerate() {
        let row_idx = out.lines.len();
        let mut spans = Vec::with_capacity(r.len() + 2);
        let mut col_pos = 0usize;
        if !qprefix.is_empty() {
            spans.push(Span::styled(qprefix.clone(), theme.dim));
            col_pos += qprefix_w;
        }
        if idx == 0 {
            if let Some((ref m, mst)) = first_marker {
                col_pos += text::line_width(m, 4);
                spans.push(Span::styled(m.clone(), mst));
            } else if !cont_indent.is_empty() {
                col_pos += cont_indent_w;
                spans.push(Span::raw(cont_indent.clone()));
            }
        } else if !cont_indent.is_empty() {
            col_pos += cont_indent_w;
            spans.push(Span::raw(cont_indent.clone()));
        }
        for (t, st, li) in r {
            let sw = text::line_width(&t, 4);
            if let Some(dest_idx) = li {
                out.push_link_span(row_idx, col_pos, col_pos + sw, dest_idx);
            }
            spans.push(Span::styled(t, st));
            col_pos += sw;
        }
        if !out.push(Line::from(spans), src_line) {
            break;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::ColorMode;

    fn test_theme() -> Theme {
        Theme::named("tokyonight", ColorMode::TrueColor).0
    }

    fn buf_from(text: &str) -> SourceBuffer {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.md");
        std::fs::write(&path, text).unwrap();
        SourceBuffer::load(&path).unwrap()
    }

    fn rendered_text(lines: &[Line<'_>]) -> String {
        lines.iter().map(line_plain_text).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn markdown_path_extensions_are_case_insensitive() {
        for ok in ["README.md", "notes.MD", "guide.markdown", "doc.mdown", "a/b/c.mkd", "X.Markdown"] {
            assert!(is_markdown_path(Path::new(ok)), "expected markdown: {ok}");
        }
        for no in ["src/main.rs", "notes.txt", "README", "foo.mdx", "foo.md.bak"] {
            assert!(!is_markdown_path(Path::new(no)), "expected non-markdown: {no}");
        }
    }

    #[test]
    fn heading_slug_matches_github_style_anchors() {
        assert_eq!(heading_slug("Hello, World!"), "hello-world");
        assert_eq!(heading_slug("  API v2.0 — Quick_Start  "), "api-v20-quick_start");
        assert_eq!(heading_slug("C++ & Rust (2026)"), "c-rust-2026");
        assert_eq!(heading_slug("日本語 Heading"), "日本語-heading");
    }

    #[test]
    fn extract_headings_builds_nested_sections_and_sanitizes() {
        let md = "# Top \x1b[31mTitle\x1b[0m\nintro\n## Sub A\na1\n### Leaf\nl1\n## Sub B\nb1\n";
        let buf = buf_from(md);
        let syms = extract_headings(&buf);
        assert_eq!(syms.len(), 4);
        assert_eq!(syms[0].name, "Top ^[[31mTitle^[[0m");
        assert_eq!(syms[0].kind, SymbolKind::Module);
        assert_eq!(syms[0].parent, None);
        assert_eq!(syms[0].start_line, 0);
        assert_eq!(syms[0].end_line, 7);

        assert_eq!(syms[1].name, "Sub A");
        assert_eq!(syms[1].parent, Some(0));
        assert_eq!(syms[1].start_line, 2);
        assert_eq!(syms[1].end_line, 5);

        assert_eq!(syms[2].name, "Leaf");
        assert_eq!(syms[2].parent, Some(1));
        assert_eq!(syms[2].start_line, 4);
        assert_eq!(syms[2].end_line, 5);

        assert_eq!(syms[3].name, "Sub B");
        assert_eq!(syms[3].parent, Some(0));
        assert_eq!(syms[3].start_line, 6);
        assert_eq!(syms[3].end_line, 7);
    }

    #[test]
    fn document_preview_renders_headings_frontmatter_tables_tasks_images_and_code() {
        let md = "\
---
title: Demo
author: Tester
---

# Title One

## Section Two

### Sub Three

#### Sub Four

- [x] Done item
- [ ] Todo item

| Left | Center | Right |
| :--- | :----: | ----: |
| alpha | beta | 42 |
| long cell text wraps cleanly | mid | 100 |

![Architecture diagram](arch.png)

```rust
fn demo() -> usize { 42 }
```
";
        let buf = buf_from(md);
        let theme = test_theme();
        let mut cache = MarkdownDocCache::default();
        cache.update(&buf, 80, 1, &theme);
        let out = rendered_text(cache.lines());

        assert!(out.contains("frontmatter (2 lines)"), "frontmatter summary missing:\n{out}");
        assert!(out.contains("Title One") && out.contains("═══"), "H1 underline missing:\n{out}");
        assert!(out.contains("Section Two") && out.contains("───"), "H2 underline missing:\n{out}");
        assert!(out.contains("▸ Sub Three"), "H3 prefix missing:\n{out}");
        assert!(out.contains("▪ Sub Four"), "H4 prefix missing:\n{out}");
        assert!(out.contains("☑ Done item"), "checked task box missing:\n{out}");
        assert!(out.contains("☐ Todo item"), "unchecked task box missing:\n{out}");
        assert!(out.contains("┌") && out.contains("├") && out.contains("└"), "table borders missing:\n{out}");
        assert!(out.contains("Left") && out.contains("42"), "table cells missing:\n{out}");
        assert!(out.contains("[img: Architecture diagram]"), "image placeholder missing:\n{out}");
        assert!(out.contains("┌ rust"), "code fence header missing:\n{out}");

        // Narrow 40-col viewport also wraps table without panicking or overflowing excessively.
        cache.update(&buf, 40, 1, &theme);
        let narrow = rendered_text(cache.lines());
        assert!(narrow.contains("Left") && narrow.contains("42"));

        // Shared GFM upgrades also apply to compact AI transcript renderer.
        let mut ai_cache = MarkdownCache::default();
        ai_cache.update(md, 60, 1, &theme, false);
        let mut ai_lines = Vec::new();
        ai_cache.slice_into(0, ai_cache.total_lines(), &mut ai_lines);
        let ai_out = rendered_text(&ai_lines);
        assert!(ai_out.contains("☑ Done item") && ai_out.contains("☐ Todo item"));
        assert!(ai_out.contains("┌") && ai_out.contains("42"));
    }

    #[test]
    fn table_dos_caps_bound_columns_rows_and_cell_lines() {
        // 40 columns (> MAX_TABLE_COLS = 32) and 600 rows (> MAX_TABLE_ROWS = 512).
        let mut md = String::new();
        for c in 0..40 {
            md.push_str(&format!("| c{c} "));
        }
        md.push_str("|\n");
        for _ in 0..40 {
            md.push_str("| --- ");
        }
        md.push_str("|\n");
        for r in 0..550 {
            md.push_str(&format!("| r{r} "));
            for _ in 1..40 {
                md.push_str("| x ");
            }
            md.push_str("|\n");
        }
        let buf = buf_from(&md);
        let theme = test_theme();
        let mut cache = MarkdownDocCache::default();
        cache.update(&buf, 120, 1, &theme);
        let out = rendered_text(cache.lines());
        assert!(out.contains("c0"), "first col rendered");
        assert!(!out.contains("c35"), "cols past MAX_TABLE_COLS dropped");
        assert!(out.contains("r0") && !out.contains("r540"), "rows past MAX_TABLE_ROWS capped");
        assert!(
            out.contains("columns hidden") && out.contains("rows capped at 512"),
            "table truncation notice missing"
        );

        // Single huge cell (> MAX_TABLE_CELL_BYTES = 2 KiB) wrapping beyond MAX_CELL_LINES = 8.
        let big_cell = format!("{}TAILMARKER", "word ".repeat(600));
        let md_cell = format!("| Col |\n| --- |\n| {big_cell} |\n");
        let buf_cell = buf_from(&md_cell);
        cache.update(&buf_cell, 24, 1, &theme);
        let out_cell = rendered_text(cache.lines());
        assert!(!out_cell.contains("TAILMARKER"), "cell bytes past MAX_TABLE_CELL_BYTES must be dropped");
        let body_word_rows = cache
            .lines()
            .iter()
            .filter(|l| l.spans.iter().any(|s| s.content.contains("word")))
            .count();
        assert_eq!(body_word_rows, MAX_CELL_LINES, "wrapped cell must cap strictly at MAX_CELL_LINES");
    }

    #[test]
    fn link_suffixes_truncate_suppress_autolinks_and_skip_image_links() {
        let long_url = format!("https://example.com/{}", "a".repeat(90));
        let md = format!(
            "\
Normal [docs](docs/guide.md) link.

Long [spec]({long_url}) link.

Autolink: <https://example.org/auto> and [https://example.org/same](https://example.org/same).

Badge: [![Build](badge.svg)](https://ci.example.com/run/123)
"
        );
        let buf = buf_from(&md);
        let theme = test_theme();
        let mut cache = MarkdownDocCache::default();
        cache.update(&buf, 100, 1, &theme);
        let out = rendered_text(cache.lines());

        assert!(out.contains("docs (docs/guide.md)"), "normal link keeps (url):\n{out}");
        assert!(out.contains("spec (https://example.com/") && out.contains("…)"), "long URL truncated:\n{out}");
        assert!(!out.contains(&long_url), "full 110-char URL must not be emitted untruncated");
        assert!(
            !out.contains("https://example.org/auto (https://example.org/auto)"),
            "autolink should suppress duplicate (url):\n{out}"
        );
        assert!(
            !out.contains("https://example.org/same (https://example.org/same)"),
            "label==url link should suppress duplicate (url):\n{out}"
        );
        assert!(out.contains("[img: Build]"), "image alt rendered:\n{out}");
        assert!(!out.contains("ci.example.com/run/123"), "image link should suppress noisy (url) suffix:\n{out}");
    }

    #[test]
    fn sanitization_strips_escape_osc52_and_bidi_across_all_constructs() {
        let osc52 = "\x1b]52;c;ZGF0YQ==\x07";
        let bidi = "\u{202E}evil\u{202C}";
        let md = format!(
            "\
---
key: {osc52}{bidi}
---

# Heading {osc52}{bidi}

| Col {osc52} | Val {bidi} |
| --- | --- |
| cell {osc52} | {bidi} |

[click {bidi}](https://example.com/{osc52})

```
code {osc52} {bidi}
```
"
        );
        let buf = buf_from(&md);
        let theme = test_theme();
        let mut cache = MarkdownDocCache::default();
        cache.update(&buf, 80, 1, &theme);
        let out = rendered_text(cache.lines());
        assert!(!out.contains('\x1b'), "raw ESC leaked into rendered Markdown");
        assert!(!out.contains('\x07'), "raw BEL leaked into rendered Markdown");
        assert!(!out.contains('\u{202E}'), "raw BiDi RLO leaked into rendered Markdown");
        assert!(!out.contains('\u{202C}'), "raw BiDi PDF leaked into rendered Markdown");
    }

    #[test]
    fn lazy_highlighting_defers_past_64_blocks_and_highlights_on_scroll() {
        let mut md = String::new();
        for i in 0..160 {
            md.push_str(&format!("Block {i}\n\n```rust\nfn f_{i}() -> u32 {{ {i} }}\n```\n\n"));
        }
        let buf = buf_from(&md);
        let theme = test_theme();
        let mut cache = MarkdownDocCache::default();
        let total = cache.update(&buf, 80, 1, &theme);
        let before = cache.pending_code_blocks();
        assert!(before >= 90, "expected >= 90 deferred blocks past 64-block cap, got {before}");

        // Find the rendered row of Block 150 and lazily highlight a window around it.
        let row150 =
            cache.lines().iter().position(|l| line_plain_text(l).contains("fn f_150")).expect("Block 150 must exist");
        cache.highlight_visible(row150.saturating_sub(2), 20, &theme);
        assert_eq!(cache.total_lines(), total, "lazy highlighting must preserve line count");
        assert!(cache.pending_code_blocks() < before, "visible deferred blocks must be highlighted");
        // Verify Block 150's line now has multiple syntax-styled spans (`fn` keyword vs identifier).
        assert!(cache.lines()[row150].spans.len() > 2, "Block 150 should be syntax-highlighted");
    }

    #[test]
    fn document_preview_caps_at_50k_rows_and_reports_unmapped_tail() {
        // 55,000 short distinct lines (~440 KiB, well under 1 MiB input cap) exceed 50,000 rows.
        let mut md = String::with_capacity(55_000 * 9);
        for i in 0..55_000 {
            md.push_str(&format!("- L{i:05}\n"));
        }
        let buf = buf_from(&md);
        assert!(buf.text.len() <= MAX_MARKDOWN_INPUT_BYTES);
        let theme = test_theme();
        let mut cache = MarkdownDocCache::default();
        cache.update(&buf, 80, 1, &theme);
        assert!(cache.is_truncated(), "55k list items must trigger 50k row cap");
        assert!(cache.total_lines() <= MAX_DOC_RENDERED_LINES);
        let tail = line_plain_text(cache.lines().last().unwrap());
        assert!(tail.contains("truncated") && tail.contains("Space M"), "missing truncation marker: {tail}");
        assert!(cache.rendered_row_for_source(10).is_some());
        assert_eq!(cache.rendered_row_for_source(54_990), None, "line past truncated tail must return None");
    }

    #[test]
    fn highlight_rendered_line_splits_multibyte_spans_safely() {
        let base = Style::default();
        let hl = Style::default().add_modifier(Modifier::REVERSED);
        let line = Line::from(vec![Span::styled("héllo ", base), Span::styled("wörld!", base)]);
        let plain = line_plain_text(&line);
        let start = plain.find("llo wör").unwrap();
        let end = start + "llo wör".len();
        let out = highlight_rendered_line(&line, &[(start, end)], hl);
        assert_eq!(line_plain_text(&out), plain);
        assert!(out.spans.iter().any(|s| s.style.add_modifier == Modifier::REVERSED && s.content.contains("llo")));
        assert!(out.spans.iter().any(|s| s.style.add_modifier == Modifier::REVERSED && s.content.contains("wör")));
    }

    #[test]
    fn link_spans_track_inline_wrapped_list_and_table_coordinates() {
        let md = "\
Intro [short](docs/a.md) end.

This link wraps [across multiple words in a narrow viewport](docs/wrapped.md) cleanly.

- [item link](#sec)

| Name | Link |
| :--- | ---: |
| one | [table target](docs/tbl.md) |
";
        let buf = buf_from(md);
        let theme = test_theme();
        let mut cache = MarkdownDocCache::default();
        cache.update(&buf, 44, 1, &theme);

        // All 4 links collected in document order.
        let dests: Vec<&str> = cache.links().iter().map(|e| e.dest.as_str()).collect();
        assert_eq!(dests, vec!["docs/a.md", "docs/wrapped.md", "#sec", "docs/tbl.md"]);

        // 1) Inline link: find "short" column on row 0 and verify exact hit vs non-link "Intro".
        let row0 = line_plain_text(&cache.lines()[0]);
        let col_short = row0.find("short").unwrap();
        assert_eq!(cache.link_at(0, 0), None, "'Intro' must not hit a link");
        assert_eq!(cache.link_at(0, col_short), Some("docs/a.md"));
        assert_eq!(cache.link_at(0, col_short + 4), Some("docs/a.md"));

        // 2) Wrapped multi-line link: both rows containing parts of the link hit `docs/wrapped.md`.
        let wrapped_rows: Vec<usize> = cache
            .lines()
            .iter()
            .enumerate()
            .filter_map(|(r, l)| {
                let s = line_plain_text(l);
                (s.contains("across") || s.contains("viewport")).then_some(r)
            })
            .collect();
        assert!(wrapped_rows.len() >= 2, "expected wrapped link across >= 2 rows: {wrapped_rows:?}");
        for r in wrapped_rows {
            let s = line_plain_text(&cache.lines()[r]);
            let needle = if s.contains("across") { "across" } else { "viewport" };
            let c = text::line_width(&s[..s.find(needle).unwrap()], 4);
            assert_eq!(cache.link_at(r, c), Some("docs/wrapped.md"), "row {r} col {c} should hit wrapped link");
        }

        // 3) List item link (after `• ` bullet).
        let item_row = cache.lines().iter().position(|l| line_plain_text(l).contains("item link")).unwrap();
        let item_plain = line_plain_text(&cache.lines()[item_row]);
        let item_col = text::line_width(&item_plain[..item_plain.find("item link").unwrap()], 4);
        assert_eq!(cache.link_at(item_row, 0), None, "bullet must not hit link");
        assert_eq!(cache.link_at(item_row, item_col), Some("#sec"));

        // 4) Table cell link (right-aligned column with border + padding).
        let tbl_row = cache.lines().iter().position(|l| line_plain_text(l).contains("table")).unwrap();
        let tbl_plain = line_plain_text(&cache.lines()[tbl_row]);
        let tbl_col = text::line_width(&tbl_plain[..tbl_plain.find("table").unwrap()], 4);
        assert_eq!(cache.link_at(tbl_row, tbl_col), Some("docs/tbl.md"));
    }

    #[test]
    fn reference_link_amplification_bomb_is_bounded_in_doc_and_ai_modes() {
        let mut md = format!("[a]: https://example.com/{}\n\n", "x".repeat(400_000));
        for _ in 0..8_000 {
            md.push_str("[ ][a] ");
        }
        let buf = buf_from(&md);
        let theme = test_theme();

        let t0 = Instant::now();
        let mut cache = MarkdownDocCache::default();
        cache.update(&buf, 80, 1, &theme);
        assert!(t0.elapsed() < Duration::from_secs(3), "doc render stalled: {:?}", t0.elapsed());
        assert!(cache.links().len() <= MAX_MD_LINKS);
        for entry in cache.links() {
            assert!(entry.dest.len() <= MAX_MD_LINK_DEST_BYTES, "dest exceeded cap: {}", entry.dest.len());
            assert!(entry.label.len() <= MAX_MD_LINK_LABEL_BYTES * 4, "label exceeded cap: {}", entry.label.len());
        }

        let t1 = Instant::now();
        let mut ai = MarkdownCache::default();
        ai.update(&md, 80, 1, &theme, false);
        assert!(t1.elapsed() < Duration::from_secs(3), "AI compact render stalled: {:?}", t1.elapsed());
    }

    #[test]
    fn yaml_frontmatter_only_at_byte_zero_and_repeated_rules_stay_linear() {
        let theme = test_theme();

        // 1) O(N^2) pulldown-cmark metadata-block trigger must stay strictly linear.
        let bomb = "> ---\n".repeat(40_000);
        let bomb_buf = buf_from(&bomb);
        let t0 = Instant::now();
        let mut cache = MarkdownDocCache::default();
        cache.update(&bomb_buf, 80, 1, &theme);
        let syms = extract_headings(&bomb_buf);
        assert!(syms.is_empty());
        assert!(t0.elapsed() < Duration::from_secs(3), "repeated > --- stalled: {:?}", t0.elapsed());

        // 2) Mid-document `--- ... ---` must NOT be swallowed as frontmatter (doc + outline).
        let mid = "Intro\n\n---\n## Real Section\nImportant body\n\n---\n";
        let mid_buf = buf_from(mid);
        cache.update(&mid_buf, 80, 1, &theme);
        let mid_out = rendered_text(cache.lines());
        assert!(mid_out.contains("Real Section") && mid_out.contains("Important body"), "swallowed:\n{mid_out}");
        assert!(!mid_out.contains("frontmatter"), "false frontmatter mid-doc:\n{mid_out}");
        let mid_syms = extract_headings(&mid_buf);
        assert_eq!(mid_syms.len(), 1);
        assert_eq!(mid_syms[0].name, "Real Section");

        // Mid-document setext heading under `---` also renders instead of being swallowed.
        let mid_setext = "Intro\n\n---\n## Real Section\nSetext Heading\n---\n";
        let setext_buf = buf_from(mid_setext);
        let setext_syms = extract_headings(&setext_buf);
        assert_eq!(
            setext_syms.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["Real Section", "Setext Heading"]
        );

        // 3) Byte-0 `---` followed by blank line is a horizontal rule, not frontmatter.
        let rule_top = "---\n\n# Top Title\n\n---\n";
        let rule_buf = buf_from(rule_top);
        cache.update(&rule_buf, 80, 1, &theme);
        let rule_out = rendered_text(cache.lines());
        assert!(rule_out.contains("Top Title") && !rule_out.contains("frontmatter"), "rule_top:\n{rule_out}");

        // 4) AI panel (`MarkdownCache`) never swallows `---` blocks after blank lines.
        let ai_md = "Summary:\n\n---\n1. Keep lock.\n2. Safe path.\n---\n";
        let mut ai = MarkdownCache::default();
        ai.update(ai_md, 80, 1, &theme, false);
        let mut ai_lines = Vec::new();
        ai.slice_into(0, ai.total_lines(), &mut ai_lines);
        let ai_out = rendered_text(&ai_lines);
        assert!(ai_out.contains("Keep lock.") && ai_out.contains("Safe path."), "AI swallowed:\n{ai_out}");
        assert!(!ai_out.contains("frontmatter"), "AI emitted frontmatter:\n{ai_out}");

        // 5) Real byte-0 YAML frontmatter is collapsed AND excluded from `extract_headings`,
        //    preserving exact source line numbers for subsequent headings.
        let fm = "---\ntitle: Demo\n# yaml comment\n---\n\n# Actual Heading\n";
        let fm_buf = buf_from(fm);
        cache.update(&fm_buf, 80, 1, &theme);
        let fm_out = rendered_text(cache.lines());
        assert!(fm_out.contains("frontmatter (2 lines)"), "missing frontmatter:\n{fm_out}");
        let fm_syms = extract_headings(&fm_buf);
        assert_eq!(fm_syms.len(), 1, "YAML comment must not be extracted as heading");
        assert_eq!(fm_syms[0].name, "Actual Heading");
        assert_eq!(fm_syms[0].start_line, 5);
    }

    #[test]
    fn zero_row_markdown_document_hits_cache_without_reparsing() {
        let mut md = String::new();
        for i in 0..5_000 {
            md.push_str(&format!("[k{i}]: https://example.com/{i}\n"));
        }
        let buf = buf_from(&md);
        let theme = test_theme();
        let mut cache = MarkdownDocCache::default();
        assert_eq!(cache.update(&buf, 80, 1, &theme), 0);
        assert_eq!(cache.rev(), buf.rev);

        let t0 = Instant::now();
        for _ in 0..200 {
            assert_eq!(cache.update(&buf, 80, 1, &theme), 0);
        }
        assert!(t0.elapsed() < Duration::from_millis(50), "0-row cache missed: {:?}", t0.elapsed());
    }

    #[test]
    fn highlight_visible_never_overwrites_50k_truncation_banner() {
        let mut md = String::with_capacity(600_000);
        // Exhaust MAX_HIGHLIGHTED_BLOCKS = 64 first.
        for i in 0..64 {
            md.push_str(&format!("```rust\nfn b_{i}() {{}}\n```\n\n"));
        }
        // Pad with short list items until just before MAX_DOC_RENDERED_LINES = 50_000.
        // Each of the 64 code blocks produces 4 rows (`┌ rust`, body, `└`, blank) = 256 rows.
        for i in 0..(MAX_DOC_RENDERED_LINES - 260) {
            md.push_str(&format!("- r{i}\n"));
        }
        // Final deferred Rust block straddles row 50,000.
        md.push_str("\n```rust\nfn last_one() -> u32 { 1 }\nfn last_two() -> u32 { 2 }\nfn last_three() -> u32 { 3 }\nfn last_four() -> u32 { 4 }\nfn last_five() -> u32 { 5 }\n```\n");
        let buf = buf_from(&md);
        assert!(buf.text.len() <= MAX_MARKDOWN_INPUT_BYTES);
        let theme = test_theme();
        let mut cache = MarkdownDocCache::default();
        cache.update(&buf, 80, 1, &theme);
        assert!(cache.is_truncated());
        assert_eq!(cache.total_lines(), MAX_DOC_RENDERED_LINES);
        let before_tail = line_plain_text(cache.lines().last().unwrap());
        assert!(before_tail.contains("truncated"), "before tail: {before_tail}");

        // Lazily highlighting the bottom viewport must NEVER overwrite the truncation notice.
        cache.highlight_visible(MAX_DOC_RENDERED_LINES - 40, 40, &theme);
        let after_tail = line_plain_text(cache.lines().last().unwrap());
        assert_eq!(after_tail, before_tail, "highlight_visible overwrote truncation banner!");
    }

    #[test]
    fn split_yaml_frontmatter_handles_multibyte_char_at_64k_boundary() {
        let theme = test_theme();
        // `é` (2 bytes) straddles byte 65,536 in both valid-frontmatter and unclosed-frontmatter docs.
        let doc_a = format!("---\ntitle: x\n---\n{}é\n# After\n", "a".repeat(65_518));
        let buf_a = buf_from(&doc_a);
        let mut cache = MarkdownDocCache::default();
        cache.update(&buf_a, 80, 1, &theme);
        assert!(rendered_text(cache.lines()).contains("frontmatter (1 line)"));
        assert_eq!(extract_headings(&buf_a).len(), 1);

        let doc_b = format!("---\n{}é\n---\n", "a".repeat(65_531));
        let buf_b = buf_from(&doc_b);
        cache.update(&buf_b, 80, 1, &theme);
        let _ = extract_headings(&buf_b);
    }

    #[test]
    fn gfm_table_autocompleted_cell_bomb_stays_bounded() {
        // Each 2.5 KiB table triggers ~262k autocompleted empty cells in pulldown-cmark 0.13.6
        // if ENABLE_TABLES is left on across 60 tables (~760 MiB unmitigated).
        let one_table = format!("{}\n{}\n{}# x\n", "|".repeat(419), "-|".repeat(417) + "-", "a\n".repeat(628));
        let bomb = one_table.repeat(60);
        let buf = buf_from(&bomb);
        let theme = test_theme();

        let t0 = Instant::now();
        let mut cache = MarkdownDocCache::default();
        cache.update(&buf, 80, 1, &theme);
        let syms = extract_headings(&buf);
        assert_eq!(syms.len(), 60);
        assert!(t0.elapsed() < Duration::from_secs(3), "table OOM bomb stalled: {:?}", t0.elapsed());

        // Blockquote fence-drop prefix must not fool the table-budget scanner either.
        let escaped_bomb = format!("> ```\n{bomb}");
        let buf2 = buf_from(&escaped_bomb);
        let t1 = Instant::now();
        cache.update(&buf2, 80, 1, &theme);
        assert!(t1.elapsed() < Duration::from_secs(3), "blockquote-fence table bomb stalled: {:?}", t1.elapsed());

        // AI compact mode (`MarkdownCache`) is also bounded when finalized.
        let mut ai = MarkdownCache::default();
        let t2 = Instant::now();
        ai.update(&bomb, 80, 1, &theme, false);
        assert!(t2.elapsed() < Duration::from_secs(3), "AI table bomb stalled: {:?}", t2.elapsed());
    }

    #[test]
    fn scan_link_title_quadratic_bomb_stays_linear() {
        let theme = test_theme();
        let bomb_lf = format!("[a](b \"\n{}\")", "a\n".repeat(25_000));
        let bomb_cr = format!("[a](b \"\r{}\")", "a\r".repeat(25_000));
        let bomb_bq = format!("> ```\n{bomb_lf}");
        for (label, text) in [("lf", bomb_lf), ("cr", bomb_cr), ("bq_fence_drop", bomb_bq)] {
            let buf = buf_from(&text);
            let t0 = Instant::now();
            let mut cache = MarkdownDocCache::default();
            cache.update(&buf, 80, 1, &theme);
            let _ = extract_headings(&buf);
            let mut ai = MarkdownCache::default();
            ai.update(&text, 80, 1, &theme, false);
            assert!(
                t0.elapsed() < Duration::from_secs(3),
                "scan_link_title bomb ({label}) stalled: {:?}",
                t0.elapsed()
            );
        }
    }

    #[test]
    fn round3_pulldown_cmark_parser_differential_and_container_bombs_stay_bounded() {
        let theme = test_theme();

        // 1) HTML-comment fence, list-dedent fence, bare-\r fence, and permissive table delimiters
        //    (trailing `:`, interior space `- -`, multiple colons `-:-`) must NOT bypass table budget.
        let base_table = format!("{}\n{}\n{}# x\n", "|".repeat(419), "-|".repeat(417) + ":", "a\n".repeat(628));
        let table_variants = [
            ("html_comment_fence", format!("<!--\n```\n-->\n{}", base_table.repeat(40))),
            ("list_dedent_fence", format!("- a\n\n  ```\n{}", base_table.repeat(40))),
            ("bare_cr_fence", format!("```\r`\n{}", base_table.repeat(40))),
            (
                "interior_space_delim",
                format!("{}\n{}\n{}# x\n", "|".repeat(419), "- -|".repeat(417) + "- -", "a\n".repeat(628)).repeat(40),
            ),
            (
                "multi_colon_delim",
                format!("{}\n{}\n{}# x\n", "|".repeat(419), "-:-|".repeat(417) + "-:-", "a\n".repeat(628)).repeat(40),
            ),
            (
                "indented_hash_row",
                format!("{}\n{}\n{}# x\n", "|".repeat(419), "-|".repeat(417) + "-", "    # x\n".repeat(628)).repeat(40),
            ),
        ];
        for (name, md) in table_variants {
            assert!(!markdown_options_for(&md).contains(Options::ENABLE_TABLES), "{name} bypassed table budget!");
            let buf = buf_from(&md);
            let t0 = Instant::now();
            let mut cache = MarkdownDocCache::default();
            cache.update(&buf, 80, 1, &theme);
            assert!(t0.elapsed() < Duration::from_secs(3), "{name} stalled: {:?}", t0.elapsed());
        }

        // 2) HTML-comment / list-dedent fence + huge-line `<`-flood `scan_link_title` bombs.
        let link_variants = [
            ("html_comment_link", format!("<!--\n```\n-->\n[a](b \"\n{}\")", "a\n".repeat(25_000))),
            ("list_dedent_link", format!("- a\n\n  ```\n[a](b \"\n{}\")", "a\n".repeat(25_000))),
            ("bare_cr_link", format!("```\r`\n[a](b \"\n{}\")", "a\n".repeat(25_000))),
            ("huge_line_255_link", format!("[a](b \"[a](b '[a](b ({}\n{}", "<".repeat(300_000), "a\n".repeat(254))),
        ];
        for (name, md) in link_variants {
            let buf = buf_from(&md);
            let t0 = Instant::now();
            let mut cache = MarkdownDocCache::default();
            cache.update(&buf, 80, 1, &theme);
            let _ = extract_headings(&buf);
            assert!(t0.elapsed() < Duration::from_secs(3), "{name} stalled: {:?}", t0.elapsed());
        }

        // 3) `scan_hrule` single-line bomb and `scan_containers(..., false)` deep-spine bombs
        //    (including AI `> \n` blockquote spine and tab-escalated multi-line list spine).
        let mut tab_escalated = String::new();
        for k in 0..80 {
            tab_escalated.push_str(&"\t".repeat(k * 4));
            tab_escalated.push_str(&"- ".repeat(8));
            tab_escalated.push('\n');
        }
        tab_escalated.push_str(&"\t".repeat(320));
        tab_escalated.push_str("    x\n");
        tab_escalated.push_str(&"\n".repeat(50_000));

        let container_variants = [
            ("scan_hrule_quote_bullets", format!("{}{}x", ">".repeat(120_000), "- ".repeat(60_000))),
            ("scan_hrule_ordered_bullets", format!("{}{}x", "1. ".repeat(40_000), "- ".repeat(60_000))),
            ("deep_list_blank_spine", format!("{}    x\n{}", "- ".repeat(60_000), "\n".repeat(80_000))),
            ("ai_quote_list_spine", format!("> {}    x\n{}", "- ".repeat(40_000), "> \n".repeat(60_000))),
            ("tab_escalated_spine", tab_escalated),
        ];
        for (name, md) in container_variants {
            let buf = buf_from(&md);
            let t0 = Instant::now();
            let mut cache = MarkdownDocCache::default();
            cache.update(&buf, 80, 1, &theme);
            let _ = extract_headings(&buf);
            let mut ai = MarkdownCache::default();
            ai.update(&md, 80, 1, &theme, false);
            assert!(t0.elapsed() < Duration::from_secs(3), "{name} stalled: {:?}", t0.elapsed());
        }
    }

    #[test]
    fn round4_post_quote_tabs_and_table_clobber_rows_stay_bounded() {
        let theme = test_theme();

        // 1) Post-`>` tab-escalated nested list spine bomb (previously bypassed `indent_cols`
        //    because whitespace after `>` did not advance `eff_depth`).
        let mut post_quote_spine = format!("> {}+\n", "+ ".repeat(30));
        for k in 1..=80 {
            post_quote_spine.push_str("> ");
            post_quote_spine.push_str(&"\t".repeat(1 + 15 * k));
            post_quote_spine.push_str(&"+ ".repeat(30));
            post_quote_spine.push('\n');
        }
        post_quote_spine.push_str("> ");
        post_quote_spine.push_str(&"\t".repeat(1 + 15 * 81));
        post_quote_spine.push_str("```\n");
        post_quote_spine.push_str(&">\n".repeat(40_000));

        let buf_spine = buf_from(&post_quote_spine);
        let t0 = Instant::now();
        let mut cache = MarkdownDocCache::default();
        cache.update(&buf_spine, 80, 1, &theme);
        let _ = extract_headings(&buf_spine);
        let mut ai = MarkdownCache::default();
        ai.update(&post_quote_spine, 80, 1, &theme, false);
        assert!(t0.elapsed() < Duration::from_secs(3), "post-quote tab spine stalled: {:?}", t0.elapsed());

        // 2) Delimiter-shaped body rows (`|-|`, `-|`) and non-interrupting lines (`2. `, `    - `)
        //    must never shrink or clear `active_cols` in `markdown_options_for`.
        for (name, poison_row) in
            [("pipe_dash_pipe", "|-|\n"), ("dash_pipe", "-|\n"), ("ordered_2", "2. \n"), ("indented_dash", "    - \n")]
        {
            let one =
                format!("{}\n{}\n{}{}# x\n", "|".repeat(513), "-|".repeat(511) + "-", poison_row, "a\n".repeat(511));
            let bomb = one.repeat(128);
            assert!(
                !markdown_options_for(&bomb).contains(Options::ENABLE_TABLES),
                "{name} bypassed MAX_DOC_TABLE_CELL_BUDGET!"
            );
            let buf = buf_from(&bomb);
            let t1 = Instant::now();
            cache.update(&buf, 80, 1, &theme);
            assert!(t1.elapsed() < Duration::from_secs(3), "{name} stalled: {:?}", t1.elapsed());
        }
    }

    #[test]
    fn round5_bare_cr_code_fence_bomb_stays_linear() {
        // Without 1-for-1 bare `\r` -> `\n` normalization, `pulldown-cmark 0.13.6`'s
        // `scan_code_fence` calls `scan_nextline` (`memchr(b'\n')`) across the rest of the buffer
        // on every bare-`\r` line (~28.8 GiB scanned for 120k lines).
        let bomb = "```\r".repeat(120_000);
        let buf = buf_from(&bomb);
        let theme = test_theme();
        let t0 = Instant::now();
        let mut cache = MarkdownDocCache::default();
        cache.update(&buf, 80, 1, &theme);
        let _ = extract_headings(&buf);
        let mut ai = MarkdownCache::default();
        ai.update(&bomb, 80, 1, &theme, false);
        assert!(t0.elapsed() < Duration::from_secs(3), "bare-CR code fence bomb stalled: {:?}", t0.elapsed());
    }

    #[test]
    fn markdown_dos_caps_frontmatter_incremental_fences_cjk_and_blockquotes() {
        let theme = test_theme();

        // 1. Wide CJK glyph in a 1-cell table column emits ellipsis instead of overflowing or panicking.
        let pieces = vec![("中".to_string(), Style::default(), None)];
        let wrapped = wrap_cell_spans(&pieces, 1, MAX_CELL_LINES);
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0][0].0, "…");

        // 2. Oversized paragraph triggers `cur_overflow` truncation cleanly.
        let huge_para = format!("{}ENDMARK", "x".repeat(12_000));
        let mut hl_budget = HighlightBudget::new();
        let doc_out = render_markdown_core(
            &huge_para,
            None,
            40,
            &theme,
            false,
            &mut hl_budget,
            RenderOptions { max_rows: 20, max_prose_width: Some(40), compact: false, show_link_urls: false },
        );
        let out = rendered_text(&doc_out.lines);
        assert!(doc_out.truncated && !out.contains("ENDMARK"), "cur_overflow must truncate cleanly");

        // 3. MAX_EXTRACTED_HEADINGS (4096) caps heading extraction.
        let many_h: String = (0..4200).map(|i| format!("# H{i}\n")).collect();
        let headings = extract_headings(&buf_from(&many_h));
        assert_eq!(headings.len(), MAX_EXTRACTED_HEADINGS);

        // 4. MAX_MD_LINK_SPANS (16,384) caps recorded link spans.
        let mut cache = MarkdownDocCache::default();
        let many_links: String = (0..17_000).map(|i| format!("[a{i}](f{i}.md) ")).collect();
        cache.update(&buf_from(&many_links), 120, 1, &theme);
        assert!(cache.links().len() <= MAX_MD_LINK_SPANS);

        // 5. Frontmatter edge cases: BOM, CRLF, `...` terminator, and > MAX_FRONTMATTER_LINES (1024).
        let fm_bom_crlf = "\u{feff}---\r\ntitle: Doc\r\n...\r\n# Heading\r\n";
        cache.update(&buf_from(fm_bom_crlf), 80, 1, &theme);
        let fm_out = rendered_text(cache.lines());
        assert!(fm_out.contains("frontmatter (1 line)") && fm_out.contains("Heading"), "{fm_out}");

        let huge_fm = format!("---\n{}---\n# After\n", "k: v\n".repeat(1030));
        assert!(split_yaml_frontmatter(&huge_fm).is_none(), ">1024 frontmatter lines must not be parsed");

        // 6. Incremental MarkdownCache: prefix divergence & chunked fence close.
        let mut ai = MarkdownCache::default();
        ai.update("Intro\n\n```rust\nfn a() {}\n", 60, 1, &theme, true);
        let open_len = ai.total_lines();
        assert!(open_len > 0);
        ai.update("Intro\n\n```rust\nfn a() {}\n```\n\nDone.\n", 60, 1, &theme, false);
        let mut lines = Vec::new();
        ai.slice_into(0, ai.total_lines(), &mut lines);
        let closed_out = rendered_text(&lines);
        assert!(closed_out.contains("Done."), "{closed_out}");
        // Prefix divergence forces clean rebuild.
        ai.update("Replaced\n\nBody.\n", 60, 1, &theme, false);
        lines.clear();
        ai.slice_into(0, ai.total_lines(), &mut lines);
        let div_out = rendered_text(&lines);
        assert!(div_out.contains("Replaced") && !div_out.contains("Intro"), "{div_out}");

        // 7. Tilde fences, 4-backtick fences, blockquote tables/code, and CJK `link_at`.
        let rich = "\
~~~bash
echo hi
~~~

````markdown
```rust
fn nested() {}
```
````

> | A | B |
> | - | - |
> | 1 | 2 |
>
> ```rust
> fn q() {}
> ```

中文 [文档](doc.md) 结束
";
        cache.update(&buf_from(rich), 80, 1, &theme);
        let rich_out = rendered_text(cache.lines());
        assert!(rich_out.contains("echo hi") && rich_out.contains("fn nested()") && rich_out.contains("fn q()"));
        assert!(rich_out.contains("│ 1"));
        let link_row = cache
            .lines()
            .iter()
            .position(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>().contains("文档"))
            .expect("CJK link row");
        // "中文 " takes 5 terminal cells (2+2+1), so "文档" spans cols 5..9.
        assert!(cache.link_at(link_row, 6).is_some(), "CJK display column link hit failed");
        assert!(cache.link_at(link_row, 0).is_none());
    }
}

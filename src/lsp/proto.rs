//! JSON-RPC 2.0 wire framing, RFC 8089 `file://` URIs, UTF-8/UTF-16/UTF-32 position
//! conversion, and read-only LSP 3.17 payload parsers.

use std::collections::HashSet;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::text;

/// Maximum JSON-RPC header lines before rejecting malformed input.
const MAX_HEADER_LINES: usize = 32;
/// Maximum bytes for a single LSP header line.
const MAX_HEADER_LINE_BYTES: usize = 4096;
/// Maximum JSON-RPC body size (32 MiB) so a misbehaving server cannot OOM the viewer.
pub const MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
/// Cap on locations parsed from a single LSP response.
pub const MAX_LOCATIONS: usize = 4096;
/// Cap on hover lines kept for rendering.
const MAX_HOVER_LINES: usize = 200;
const MAX_HOVER_LINE_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PositionEncoding {
    Utf8,
    #[default]
    Utf16,
    Utf32,
}

impl PositionEncoding {
    pub fn from_lsp_name(name: &str) -> PositionEncoding {
        match name {
            "utf-8" => PositionEncoding::Utf8,
            "utf-32" => PositionEncoding::Utf32,
            _ => PositionEncoding::Utf16,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            PositionEncoding::Utf8 => "utf-8",
            PositionEncoding::Utf16 => "utf-16",
            PositionEncoding::Utf32 => "utf-32",
        }
    }
}

/// Converts a 0-based UTF-8 byte column within `line` to the server's negotiated column unit.
pub fn byte_col_to_lsp(line: &str, byte_col: usize, enc: PositionEncoding) -> u32 {
    let clamped = text::clamp_to_boundary(line, byte_col.min(line.len()));
    let prefix = &line[..clamped];
    let units = match enc {
        PositionEncoding::Utf8 => prefix.len(),
        PositionEncoding::Utf16 => prefix.encode_utf16().count(),
        PositionEncoding::Utf32 => prefix.chars().count(),
    };
    u32::try_from(units).unwrap_or(u32::MAX)
}

/// Converts a 0-based LSP column (in `enc` units) back to a valid UTF-8 byte offset within
/// `line`. Out-of-range columns clamp to `line.len()`; mid-surrogate UTF-16 offsets clamp
/// cleanly to the character's start byte boundary.
pub fn lsp_col_to_byte(line: &str, lsp_col: u32, enc: PositionEncoding) -> usize {
    let target = lsp_col as usize;
    match enc {
        PositionEncoding::Utf8 => text::clamp_to_boundary(line, target.min(line.len())),
        PositionEncoding::Utf16 => {
            let mut units = 0usize;
            for (byte, ch) in line.char_indices() {
                if units >= target {
                    return byte;
                }
                let next = units + ch.len_utf16();
                if next > target {
                    // Target fell inside a UTF-16 surrogate pair: snap to char start.
                    return byte;
                }
                units = next;
            }
            line.len()
        }
        PositionEncoding::Utf32 => line.char_indices().nth(target).map(|(b, _)| b).unwrap_or(line.len()),
    }
}

/// Encodes an absolute Unix path as an RFC 8089 `file://` URI.
pub fn path_to_uri(path: &Path) -> String {
    let bytes = path.as_os_str().as_encoded_bytes();
    let mut out = String::with_capacity(bytes.len() + 16);
    out.push_str("file://");
    if !bytes.starts_with(b"/") {
        out.push('/');
    }
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Decodes a `file://` URI into an absolute filesystem path, rejecting non-`file://`
/// schemes, malformed percent-escapes, embedded NUL bytes, and relative paths.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let raw_path = if let Some(after_host) = rest.strip_prefix("localhost/") {
        format!("/{after_host}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        return None;
    };
    let raw_path = raw_path.split(&['?', '#'][..]).next().unwrap_or(&raw_path);
    let bytes = raw_path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            let byte = (hi << 4) | lo;
            if byte == 0 {
                return None;
            }
            decoded.push(byte);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return None;
            }
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    #[cfg(unix)]
    let path = {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(OsString::from_vec(decoded))
    };
    #[cfg(not(unix))]
    let path = PathBuf::from(String::from_utf8(decoded).ok()?);
    path.is_absolute().then_some(path)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Reads one `Content-Length`-framed JSON-RPC message. Returns `Ok(None)` on clean EOF.
pub fn read_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut lines = 0usize;
    loop {
        let mut line = Vec::new();
        let n = read_bounded_line(reader, &mut line, MAX_HEADER_LINE_BYTES)?;
        if n == 0 {
            if lines == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated LSP header"));
        }
        lines += 1;
        if lines > MAX_HEADER_LINES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "too many LSP headers"));
        }
        let s = std::str::from_utf8(&line)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 LSP header"))?;
        let trimmed = s.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            let len: usize =
                v.trim().parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length"))?;
            if len > MAX_MESSAGE_BYTES {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "LSP message exceeds size limit"));
            }
            content_length = Some(len);
        }
    }
    let len =
        content_length.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header"))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let val: Value = serde_json::from_slice(&body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid LSP JSON: {e}")))?;
    Ok(Some(val))
}

fn read_bounded_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>, max_bytes: usize) -> io::Result<usize> {
    let mut total = 0usize;
    loop {
        let avail = match reader.fill_buf() {
            Ok(a) => a,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if avail.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_bytes {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "LSP header line too long"));
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let take = avail.len();
        if total + take > max_bytes {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "LSP header line too long"));
        }
        buf.extend_from_slice(avail);
        reader.consume(take);
        total += take;
    }
}

/// Writes one `Content-Length`-framed JSON-RPC message and flushes.
pub fn write_message<W: Write>(writer: &mut W, msg: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(msg).map_err(io::Error::other)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

/// Negotiated read-only server capabilities from `initialize`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerCapabilities {
    pub position_encoding: PositionEncoding,
    pub definition: bool,
    pub declaration: bool,
    pub type_definition: bool,
    pub implementation: bool,
    pub references: bool,
    pub hover: bool,
    pub call_hierarchy: bool,
    pub type_hierarchy: bool,
}

impl ServerCapabilities {
    pub fn from_initialize_result(result: &Value) -> ServerCapabilities {
        let caps = result.get("capabilities").unwrap_or(&Value::Null);
        let enc = caps
            .get("positionEncoding")
            .and_then(Value::as_str)
            .map(PositionEncoding::from_lsp_name)
            .unwrap_or(PositionEncoding::Utf16);
        ServerCapabilities {
            position_encoding: enc,
            definition: cap_enabled(caps.get("definitionProvider")),
            declaration: cap_enabled(caps.get("declarationProvider")),
            type_definition: cap_enabled(caps.get("typeDefinitionProvider")),
            implementation: cap_enabled(caps.get("implementationProvider")),
            references: cap_enabled(caps.get("referencesProvider")),
            hover: cap_enabled(caps.get("hoverProvider")),
            call_hierarchy: cap_enabled(caps.get("callHierarchyProvider")),
            type_hierarchy: cap_enabled(caps.get("typeHierarchyProvider")),
        }
    }
}

fn cap_enabled(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(_) => true,
    }
}

/// Builds the LSP `initialize` params for a read-only viewer workspace.
pub fn build_initialize_params(root: &Path, init_options: Option<&Value>) -> Value {
    let root_uri = path_to_uri(root);
    let root_name = root.file_name().and_then(|s| s.to_str()).unwrap_or("workspace");
    let mut params = json!({
        "processId": std::process::id(),
        "clientInfo": {
            "name": "srcscope",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "rootUri": root_uri,
        "workspaceFolders": [{
            "uri": root_uri,
            "name": root_name,
        }],
        "capabilities": {
            "general": {
                "positionEncodings": ["utf-8", "utf-16"],
            },
            "window": {
                "workDoneProgress": true,
            },
            "workspace": {
                "workspaceFolders": true,
                "configuration": true,
                "applyEdit": false,
            },
            "textDocument": {
                "synchronization": {
                    "dynamicRegistration": false,
                    "willSave": false,
                    "willSaveWaitUntil": false,
                    "didSave": false,
                },
                "definition": { "linkSupport": true },
                "declaration": { "linkSupport": true },
                "typeDefinition": { "linkSupport": true },
                "implementation": { "linkSupport": true },
                "references": {},
                "hover": { "contentFormat": ["markdown", "plaintext"] },
                "callHierarchy": {},
                "typeHierarchy": {},
            },
        },
    });
    if let Some(opts) = init_options
        && let Some(obj) = params.as_object_mut()
    {
        obj.insert("initializationOptions".into(), opts.clone());
    }
    params
}

/// A decoded LSP source location (column still in the server's negotiated encoding until
/// converted against the target line).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspLocation {
    pub path: PathBuf,
    pub line: u32,
    pub lsp_col: u32,
    pub end_line: u32,
    pub end_lsp_col: u32,
}

/// Parses `Location | Location[] | LocationLink[] | null`, silently skipping unparseable items
/// (suitable for interactive navigation UIs).
pub fn parse_locations(val: &Value) -> Vec<LspLocation> {
    let mut out = Vec::new();
    let mut seen: HashSet<(PathBuf, u32, u32)> = HashSet::new();
    let mut push_one = |item: &Value| {
        if out.len() >= MAX_LOCATIONS {
            return;
        }
        if let Some(loc) = parse_single_location(item)
            && seen.insert((loc.path.clone(), loc.line, loc.lsp_col))
        {
            out.push(loc);
        }
    };
    match val {
        Value::Null => {}
        Value::Array(arr) => {
            for item in arr {
                push_one(item);
            }
        }
        Value::Object(_) => push_one(val),
        _ => {}
    }
    out
}

/// Fail-closed variant of [`parse_locations`] for security-sensitive callers (e.g. AI context
/// denylist/confinement gates). Returns `Some(vec![])` only on `null` or `[]`, and returns `None`
/// on unexpected JSON types, arrays exceeding `MAX_LOCATIONS`, or any item that cannot be parsed
/// as a local `file://` location with valid bounds.
pub fn parse_locations_strict(val: &Value) -> Option<Vec<LspLocation>> {
    let mut out = Vec::new();
    let mut seen: HashSet<(PathBuf, u32, u32)> = HashSet::new();
    match val {
        Value::Null => Some(out),
        Value::Object(_) => {
            let loc = parse_single_location(val)?;
            out.push(loc);
            Some(out)
        }
        Value::Array(arr) => {
            if arr.len() > MAX_LOCATIONS {
                return None;
            }
            for item in arr {
                let loc = parse_single_location(item)?;
                if seen.insert((loc.path.clone(), loc.line, loc.lsp_col)) {
                    out.push(loc);
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn parse_single_location(item: &Value) -> Option<LspLocation> {
    if let Some(uri) = item.get("targetUri").and_then(Value::as_str) {
        let range = item
            .get("targetSelectionRange")
            .filter(|v| !v.is_null())
            .or_else(|| item.get("targetRange").filter(|v| !v.is_null()))?;
        return parse_uri_and_range(uri, range);
    }
    let uri = item.get("uri").and_then(Value::as_str)?;
    let range = item.get("range").filter(|v| !v.is_null())?;
    parse_uri_and_range(uri, range)
}

fn parse_lsp_uint(v: u64) -> Option<u32> {
    // LSP 3.17 `uinteger` is strictly `0..=2^31 - 1` (`i32::MAX`), which also rejects
    // synthetic `(uint32_t)-1` (`u32::MAX`) sentinel ranges and prevents `+ 1` overflow.
    (v <= i32::MAX as u64).then_some(v as u32)
}

fn parse_uri_and_range(uri: &str, range: &Value) -> Option<LspLocation> {
    let path = uri_to_path(uri)?;
    let start = range.get("start")?;
    let end = range.get("end").unwrap_or(start);
    let line = parse_lsp_uint(start.get("line")?.as_u64()?)?;
    let lsp_col = parse_lsp_uint(start.get("character")?.as_u64()?)?;
    let end_line = end.get("line").and_then(Value::as_u64).and_then(parse_lsp_uint).unwrap_or(line);
    let end_lsp_col = end.get("character").and_then(Value::as_u64).and_then(parse_lsp_uint).unwrap_or(lsp_col);
    Some(LspLocation { path, line, lsp_col, end_line, end_lsp_col })
}

/// Parsed hover text split into signature lines and documentation lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspHover {
    pub sig: Vec<String>,
    pub doc: Vec<String>,
}

/// Parses `Hover | null` (`MarkupContent | MarkedString | MarkedString[]`), clipping lines to
/// `MAX_HOVER_LINE_BYTES` (512 bytes) for TUI popups.
pub fn parse_hover(val: &Value) -> Option<LspHover> {
    parse_hover_with_line_limit(val, MAX_HOVER_LINE_BYTES)
}

/// Like [`parse_hover`], clipping each hover line to `max_line_bytes` (callers that run secret
/// redaction before display/truncation pass a wider lookahead so secrets straddling 512 bytes are
/// not split before redaction).
pub fn parse_hover_with_line_limit(val: &Value, max_line_bytes: usize) -> Option<LspHover> {
    let contents = val.get("contents")?;
    if contents.is_null() {
        return None;
    }
    let mut raw_blocks: Vec<(bool, String)> = Vec::new();
    match contents {
        Value::String(s) => collect_markdown_blocks(s, &mut raw_blocks),
        Value::Object(obj) => {
            if let Some(v) = obj.get("value").and_then(Value::as_str) {
                if obj.get("language").is_some() {
                    raw_blocks.push((true, v.to_string()));
                } else {
                    collect_markdown_blocks(v, &mut raw_blocks);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                match item {
                    Value::String(s) => collect_markdown_blocks(s, &mut raw_blocks),
                    Value::Object(obj) => {
                        if let Some(v) = obj.get("value").and_then(Value::as_str) {
                            if obj.get("language").is_some() {
                                raw_blocks.push((true, v.to_string()));
                            } else {
                                collect_markdown_blocks(v, &mut raw_blocks);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => return None,
    }
    let mut sig = Vec::new();
    let mut doc = Vec::new();
    let mut used_sig = false;
    for (is_code, block) in raw_blocks {
        let lines: Vec<String> = block
            .lines()
            .map(|l| crate::util::truncate_on_char_boundary(l.trim_end(), max_line_bytes).to_string())
            .collect();
        if is_code && !used_sig {
            used_sig = true;
            for l in lines {
                if sig.len() < 16 {
                    sig.push(l);
                }
            }
        } else {
            for l in lines {
                if doc.len() < MAX_HOVER_LINES {
                    doc.push(l);
                }
            }
        }
    }
    trim_blank_edges(&mut sig);
    trim_blank_edges(&mut doc);
    if sig.is_empty() && doc.is_empty() {
        return None;
    }
    Some(LspHover { sig, doc })
}

fn collect_markdown_blocks(s: &str, out: &mut Vec<(bool, String)>) {
    let mut in_fence = false;
    let mut cur = String::new();
    for line in s.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if !cur.is_empty() {
                out.push((in_fence, std::mem::take(&mut cur)));
            }
            in_fence = !in_fence;
            continue;
        }
        if !cur.is_empty() {
            cur.push('\n');
        }
        cur.push_str(line);
    }
    if !cur.is_empty() {
        out.push((in_fence, cur));
    }
}

fn trim_blank_edges(lines: &mut Vec<String>) {
    while lines.first().is_some_and(|l| l.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
}

/// LSP `CallHierarchyItem` or `TypeHierarchyItem` (identical wire shape).
#[derive(Clone, Debug)]
pub struct HierarchyItem {
    pub name: String,
    pub detail: Option<String>,
    pub lsp_kind: u64,
    pub location: LspLocation,
    /// Raw JSON object sent back unchanged to `incomingCalls` / `outgoingCalls` / `supertypes` / `subtypes`.
    pub raw: Value,
}

pub fn parse_hierarchy_items(val: &Value) -> Vec<HierarchyItem> {
    let Some(arr) = val.as_array() else { return Vec::new() };
    arr.iter().take(64).filter_map(parse_hierarchy_item).collect()
}

pub fn parse_hierarchy_item(item: &Value) -> Option<HierarchyItem> {
    let name = item.get("name")?.as_str()?.to_string();
    let detail = item.get("detail").and_then(Value::as_str).map(str::to_string);
    let lsp_kind = item.get("kind").and_then(Value::as_u64).unwrap_or(0);
    let uri = item.get("uri")?.as_str()?;
    let range =
        item.get("selectionRange").filter(|v| !v.is_null()).or_else(|| item.get("range").filter(|v| !v.is_null()))?;
    let location = parse_uri_and_range(uri, range)?;
    Some(HierarchyItem { name, detail, lsp_kind, location, raw: item.clone() })
}

/// Parses `CallHierarchyIncomingCall[]` (`from` field) or `CallHierarchyOutgoingCall[]` (`to` field).
pub fn parse_call_hierarchy_neighbors(val: &Value, field: &str) -> Vec<HierarchyItem> {
    let Some(arr) = val.as_array() else { return Vec::new() };
    arr.iter().take(128).filter_map(|entry| entry.get(field).and_then(parse_hierarchy_item)).collect()
}

/// Maps LSP `SymbolKind` integer to `srcscope`'s [`crate::model::SymbolKind`].
pub fn lsp_symbol_kind(kind: u64) -> crate::model::SymbolKind {
    use crate::model::SymbolKind;
    match kind {
        2..=4 => SymbolKind::Module,
        5 => SymbolKind::Class,
        6 | 9 => SymbolKind::Method,
        7 | 8 => SymbolKind::Field,
        10 => SymbolKind::Enum,
        11 => SymbolKind::Interface,
        12 => SymbolKind::Function,
        14 => SymbolKind::Constant,
        23 => SymbolKind::Struct,
        _ => SymbolKind::Function,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgressKind {
    Begin { title: String, message: Option<String>, percentage: Option<u32> },
    Report { message: Option<String>, percentage: Option<u32> },
    End { message: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgressUpdate {
    pub token: String,
    pub kind: ProgressKind,
}

pub fn parse_progress(params: &Value) -> Option<ProgressUpdate> {
    let token = match params.get("token")? {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    let val = params.get("value")?;
    let kind_str = val.get("kind")?.as_str()?;
    let message = val.get("message").and_then(Value::as_str).map(str::to_string);
    let percentage = val.get("percentage").and_then(Value::as_u64).map(|p| p.min(100) as u32);
    let kind = match kind_str {
        "begin" => ProgressKind::Begin {
            title: val.get("title").and_then(Value::as_str).unwrap_or("indexing").to_string(),
            message,
            percentage,
        },
        "report" => ProgressKind::Report { message, percentage },
        "end" => ProgressKind::End { message },
        _ => return None,
    };
    Some(ProgressUpdate { token, kind })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn converts_utf8_utf16_and_utf32_columns_safely() {
        // 'a' (1B, 1u16), '漢' (3B, 1u16), '😀' (4B, 2u16), 'z' (1B, 1u16)
        let line = "a漢😀z";
        let z_byte = "a漢😀".len();
        assert_eq!(byte_col_to_lsp(line, z_byte, PositionEncoding::Utf8), 8);
        assert_eq!(byte_col_to_lsp(line, z_byte, PositionEncoding::Utf16), 4);
        assert_eq!(byte_col_to_lsp(line, z_byte, PositionEncoding::Utf32), 3);

        assert_eq!(lsp_col_to_byte(line, 4, PositionEncoding::Utf16), z_byte);
        // Offset 3 falls in the middle of '😀' (UTF-16 units 2..4): clamps to start of '😀'.
        assert_eq!(lsp_col_to_byte(line, 3, PositionEncoding::Utf16), "a漢".len());
        // Out-of-range clamps to line.len().
        assert_eq!(lsp_col_to_byte(line, 999, PositionEncoding::Utf16), line.len());
        assert_eq!(lsp_col_to_byte(line, 999, PositionEncoding::Utf8), line.len());
    }

    #[test]
    fn round_trips_file_uris_with_spaces_and_unicode() {
        let p = Path::new("/tmp/my repo/c++ #1/αβ.rs");
        let uri = path_to_uri(p);
        assert!(uri.starts_with("file:///tmp/my%20repo/"));
        assert_eq!(uri_to_path(&uri).as_deref(), Some(p));
        assert_eq!(uri_to_path("file://localhost/tmp/a.rs").as_deref(), Some(Path::new("/tmp/a.rs")));
        assert_eq!(uri_to_path("https://example.com/a.rs"), None);
        assert_eq!(uri_to_path("file:///tmp/bad%00.rs"), None);
    }

    #[test]
    fn frames_and_reads_messages_with_size_limits() {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
        let mut buf = Vec::new();
        write_message(&mut buf, &msg).unwrap();
        let mut cur = Cursor::new(buf);
        let back = read_message(&mut cur).unwrap().unwrap();
        assert_eq!(back, msg);
        assert_eq!(read_message(&mut cur).unwrap(), None);

        let huge = b"Content-Length: 999999999\r\n\r\n{}";
        let mut cur = Cursor::new(&huge[..]);
        assert!(read_message(&mut cur).is_err());

        // EINTR on fill_buf must be retried transparently without killing the session.
        struct EintrReader {
            inner: Cursor<Vec<u8>>,
            interrupted: bool,
        }
        impl io::Read for EintrReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.inner.read(buf)
            }
        }
        impl io::BufRead for EintrReader {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                self.inner.fill_buf()
            }
            fn consume(&mut self, amt: usize) {
                self.inner.consume(amt)
            }
        }
        let mut raw = Vec::new();
        write_message(&mut raw, &msg).unwrap();
        let mut r = EintrReader { inner: Cursor::new(raw), interrupted: false };
        assert_eq!(read_message(&mut r).unwrap().unwrap(), msg);
    }

    #[test]
    fn parses_location_variants_and_hover_markdown() {
        let link = json!([{
            "targetUri": "file:///tmp/a.rs",
            "targetRange": {"start": {"line": 1, "character": 0}, "end": {"line": 5, "character": 0}},
            "targetSelectionRange": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 8}}
        }]);
        let locs = parse_locations(&link);
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].line, 2);
        assert_eq!(locs[0].lsp_col, 4);

        // Synthetic u32::MAX sentinel locations (> LSP 3.17 uinteger max i32::MAX) must be rejected.
        let sentinel = json!({
            "uri": "file:///tmp/a.rs",
            "range": {
                "start": {"line": u32::MAX, "character": u32::MAX},
                "end": {"line": u32::MAX, "character": u32::MAX}
            }
        });
        assert!(parse_locations(&sentinel).is_empty());

        let hover = json!({
            "contents": {
                "kind": "markdown",
                "value": "```rust\nfn foo(x: i32) -> i32\n```\n---\nAdds one."
            }
        });
        let h = parse_hover(&hover).unwrap();
        assert_eq!(h.sig, vec!["fn foo(x: i32) -> i32"]);
        assert!(h.doc.iter().any(|l| l.contains("Adds one.")));
    }

    #[test]
    fn proto_dos_and_malformed_framing_uri_locations_hover_and_progress() {
        // 1. `read_message` framing guards: >4096 B header line, >32 headers, non-UTF-8, truncated, missing CL, bad CL, bad JSON.
        let long_hdr = format!("X-Pad: {}\r\n\r\n", "a".repeat(MAX_HEADER_LINE_BYTES + 8));
        assert!(read_message(&mut Cursor::new(long_hdr.as_bytes())).unwrap_err().to_string().contains("too long"));

        let mut many_hdrs = String::new();
        for i in 0..=MAX_HEADER_LINES {
            many_hdrs.push_str(&format!("X-H{i}: 1\r\n"));
        }
        many_hdrs.push_str("\r\n");
        assert!(read_message(&mut Cursor::new(many_hdrs.as_bytes())).unwrap_err().to_string().contains("too many"));

        let bad_utf8: &[u8] = b"X-Bad: \xff\xfe\r\n\r\n";
        assert!(read_message(&mut Cursor::new(bad_utf8)).unwrap_err().to_string().contains("non-UTF-8"));

        assert!(
            read_message(&mut Cursor::new(b"Content-Length: 2\r\n"))
                .unwrap_err()
                .to_string()
                .contains("truncated")
        );
        assert!(
            read_message(&mut Cursor::new(b"X-Other: 1\r\n\r\n"))
                .unwrap_err()
                .to_string()
                .contains("missing Content-Length")
        );
        assert!(
            read_message(&mut Cursor::new(b"Content-Length: abc\r\n\r\n"))
                .unwrap_err()
                .to_string()
                .contains("invalid Content-Length")
        );
        assert!(
            read_message(&mut Cursor::new(b"Content-Length: 5\r\n\r\n{bad!"))
                .unwrap_err()
                .to_string()
                .contains("invalid LSP JSON")
        );

        // 2. `uri_to_path` rejects remote authority, malformed % escapes, raw NUL; strips query/fragment.
        assert_eq!(uri_to_path("file://attacker.com/etc/passwd"), None);
        assert_eq!(uri_to_path("file:///tmp/bad%2"), None);
        assert_eq!(uri_to_path("file:///tmp/bad%ZZ.rs"), None);
        assert_eq!(uri_to_path("file:///tmp/raw\0nul.rs"), None);
        assert_eq!(
            uri_to_path("file:///tmp/a.rs?foo=1#L10").as_deref(),
            Some(Path::new("/tmp/a.rs"))
        );

        // 3. `parse_locations_strict`: null -> Some([]), primitive -> None, invalid obj -> None, >MAX_LOCATIONS -> None.
        assert_eq!(parse_locations_strict(&Value::Null), Some(Vec::new()));
        assert_eq!(parse_locations_strict(&json!(42)), None);
        assert_eq!(parse_locations_strict(&json!({"uri": "https://evil/a.rs"})), None);
        let one_loc = json!({
            "uri": "file:///tmp/a.rs",
            "range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5}}
        });
        assert_eq!(parse_locations_strict(&one_loc).unwrap().len(), 1);
        let over_cap = Value::Array(vec![one_loc; MAX_LOCATIONS + 1]);
        assert_eq!(parse_locations_strict(&over_cap), None);

        // 4. UTF-32 reverse mapping, legacy MarkedString hover variants, and numeric progress tokens.
        assert_eq!(lsp_col_to_byte("a漢😀z", 2, PositionEncoding::Utf32), "a漢".len());
        let legacy_str = parse_hover(&json!({"contents": "plain doc"})).unwrap();
        assert_eq!(legacy_str.doc, vec!["plain doc"]);
        let legacy_arr = parse_hover(&json!({
            "contents": [{"language": "c", "value": "int x;"}, "Extra detail"]
        }))
        .unwrap();
        assert_eq!(legacy_arr.sig, vec!["int x;"]);
        assert!(legacy_arr.doc.iter().any(|l| l.contains("Extra detail")));

        let begin = parse_progress(&json!({"token": 42, "value": {"kind": "begin", "title": "Indexing", "percentage": 10}})).unwrap();
        assert_eq!(begin.token, "42");
        let rep = parse_progress(&json!({"token": 42, "value": {"kind": "report", "message": "half", "percentage": 50}})).unwrap();
        assert!(matches!(rep.kind, ProgressKind::Report { percentage: Some(50), .. }));
        let end = parse_progress(&json!({"token": 42, "value": {"kind": "end"}})).unwrap();
        assert!(matches!(end.kind, ProgressKind::End { .. }));
    }
}

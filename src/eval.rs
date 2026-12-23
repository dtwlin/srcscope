//! Automated local-vs-LSP accuracy harness (`srcscope eval`).
//!
//! Samples identifier sites across indexed workspace files, queries both the local
//! heuristic index (`gd` / `gr`) and the trusted language server, and reports rank-1 /
//! top-5 `gd` agreement plus missed and extra `gr` hits for tuning ranking weights.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::config::Config;
use crate::index::arena::Arena;
use crate::index::search::{self, SearchKind, SearchRequest};
use crate::index::store::Store;
use crate::index::walker::{IndexEvent, IndexService, IndexSettings, Parsers, extract_text};
use crate::intel::{self, Role, Site};
use crate::lsp::client::LspError;
use crate::lsp::proto::parse_locations;
use crate::lsp::registry::LspServerId;
use crate::lsp::{self, LspManager};
use crate::model::{ExtractedImport, LanguageId};
use crate::nav::buffer::SourceBuffer;
use crate::nav::files::{self, Reference};
use crate::syntax::languages;
use crate::text;
use crate::workspace::rel_path;

/// Skip minified lines longer than this when sampling sites to avoid OOM/CPU blowups.
const MAX_SAMPLE_LINE_BYTES: usize = 4096;
/// Maximum sampled sites retained per single source file.
const MAX_SITES_PER_FILE: usize = 32;

pub struct EvalOptions {
    pub root: PathBuf,
    pub lang: Option<LanguageId>,
    pub samples: usize,
    pub refs_samples: usize,
    pub seed: u64,
    pub trust_lsp: bool,
    pub lsp_timeout: Duration,
    pub cfg: Config,
    pub data_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize)]
pub struct EvalReport {
    pub root: String,
    pub indexed_files: usize,
    pub languages: Vec<LangEvalReport>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LangEvalReport {
    pub language: String,
    pub server: String,
    pub server_ready: bool,
    pub server_error: Option<String>,
    pub sampled: usize,
    pub lsp_resolved: usize,
    pub rank1_matches: usize,
    pub top5_matches: usize,
    pub rank1_pct: f64,
    pub top5_pct: f64,
    pub by_role: Vec<RoleEvalStats>,
    pub refs_checked: usize,
    pub refs_lsp_total: usize,
    pub refs_local_total: usize,
    pub refs_matched: usize,
    pub refs_missed: usize,
    pub refs_extra: usize,
    pub sample_mismatches: Vec<MismatchSample>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RoleEvalStats {
    pub role: String,
    pub lsp_resolved: usize,
    pub rank1_matches: usize,
    pub top5_matches: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct MismatchSample {
    pub file: String,
    pub line: usize,
    pub name: String,
    pub role: String,
    pub lsp_target: String,
    pub local_top1: Option<String>,
}

struct SampleSite {
    abs_path: PathBuf,
    rel_path: String,
    lang: LanguageId,
    line: usize,
    col: usize,
    name: String,
    line_text: Arc<str>,
    role: Role,
    qualifier: Option<String>,
    raw_imports: Arc<Vec<ExtractedImport>>,
}

/// Parses a CLI `--lang` filter name into a [`LanguageId`].
pub fn parse_lang_filter(s: &str) -> Option<LanguageId> {
    match s.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => Some(LanguageId::Rust),
        "c" => Some(LanguageId::C),
        "cpp" | "c++" | "cxx" => Some(LanguageId::Cpp),
        "java" => Some(LanguageId::Java),
        "go" | "golang" => Some(LanguageId::Go),
        "python" | "py" => Some(LanguageId::Python),
        "ts" | "typescript" => Some(LanguageId::TypeScript),
        "tsx" => Some(LanguageId::Tsx),
        "js" | "javascript" => Some(LanguageId::JavaScript),
        "bash" | "sh" => Some(LanguageId::Bash),
        _ => None,
    }
}

/// Drains `IndexEvent`s until `Done`, failing explicitly on timeout, cancellation, channel
/// disconnect, or indexer error so eval never silently scores a partial index.
fn collect_index_events(
    rx: &mpsc::Receiver<IndexEvent>,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<(Arena, Vec<Arc<str>>)> {
    let mut arena = Arena::default();
    let mut all_files: Vec<Arc<str>> = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("interrupted");
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            bail!("indexing timed out after {}s", timeout.as_secs());
        };
        match rx.recv_timeout(rem.min(Duration::from_millis(50))) {
            Ok(IndexEvent::Loaded(a)) => arena = *a,
            Ok(IndexEvent::Batch(u)) => arena.apply(u),
            Ok(IndexEvent::Removed(ids)) => arena.remove(&ids),
            Ok(IndexEvent::Files(list)) => all_files.extend(list),
            Ok(IndexEvent::Done { .. } | IndexEvent::ReadOnlyReady) => break,
            Ok(IndexEvent::Error(e)) => bail!("indexing failed: {e}"),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("indexing terminated unexpectedly before finishing");
            }
        }
    }
    all_files.sort_unstable();
    all_files.dedup();
    Ok((arena, all_files))
}

/// Extracts up to `MAX_SITES_PER_FILE` bounded candidate identifier sites from one buffer,
/// skipping lines longer than `MAX_SAMPLE_LINE_BYTES` and sharing `Arc<str>` line text.
fn collect_sites_in_buffer(
    buf: &SourceBuffer,
    abs: &Path,
    rel: &str,
    arena: &Arena,
    rules: &[crate::model::MacroRule],
    parsers: &mut Parsers,
) -> Vec<SampleSite> {
    let lang = buf.lang;
    let has_sampleable_line = (0..buf.line_count()).any(|l| {
        let s = buf.line(l);
        if s.len() > MAX_SAMPLE_LINE_BYTES {
            return false;
        }
        let t = s.trim();
        !t.is_empty() && !t.starts_with("//") && !t.starts_with("/*")
    });
    if !has_sampleable_line {
        return Vec::new();
    }
    let (_, extract) = extract_text(lang, &buf.text, rules, parsers);
    let raw_imports = Arc::new(extract.imports);
    let mut file_sites = Vec::new();
    let mut seen_pos: HashSet<(usize, usize)> = HashSet::new();
    let mut shared_lines: HashMap<usize, Arc<str>> = HashMap::new();

    for call in &extract.calls {
        if file_sites.len() >= MAX_SITES_PER_FILE {
            break;
        }
        let line = call.line as usize;
        let col = call.col as usize;
        if line >= buf.line_count() || !seen_pos.insert((line, col)) {
            continue;
        }
        let line_str = buf.line(line);
        if line_str.len() > MAX_SAMPLE_LINE_BYTES {
            continue;
        }
        let Some((s, e)) = text::ident_at(line_str, col, lang) else { continue };
        let name = line_str[s..e].to_string();
        if name.len() < 2 {
            continue;
        }
        let (qualifier, role) = intel::analyze_site(line_str, s, e, lang);
        let line_text = shared_lines.entry(line).or_insert_with(|| Arc::from(line_str)).clone();
        file_sites.push(SampleSite {
            abs_path: abs.to_path_buf(),
            rel_path: rel.to_string(),
            lang,
            line,
            col: s,
            name,
            line_text,
            role,
            qualifier,
            raw_imports: raw_imports.clone(),
        });
    }

    if file_sites.len() < 8 {
        let def_lines: HashSet<usize> = extract.symbols.iter().map(|s| s.start_line as usize).collect();
        for line in 0..buf.line_count().min(400) {
            if file_sites.len() >= 16 || def_lines.contains(&line) {
                continue;
            }
            let line_str = buf.line(line);
            if line_str.len() > MAX_SAMPLE_LINE_BYTES {
                continue;
            }
            let trimmed = line_str.trim();
            if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("/*")
            {
                continue;
            }
            for (s, e) in scan_identifiers(line_str, lang) {
                if file_sites.len() >= 16 {
                    break;
                }
                if !seen_pos.insert((line, s)) {
                    continue;
                }
                let name = &line_str[s..e];
                if name.len() < 3 || is_common_keyword(name) || arena.lookup(name).is_empty() {
                    continue;
                }
                let (qualifier, role) = intel::analyze_site(line_str, s, e, lang);
                let line_text = shared_lines.entry(line).or_insert_with(|| Arc::from(line_str)).clone();
                file_sites.push(SampleSite {
                    abs_path: abs.to_path_buf(),
                    rel_path: rel.to_string(),
                    lang,
                    line,
                    col: s,
                    name: name.to_string(),
                    line_text,
                    role,
                    qualifier,
                    raw_imports: raw_imports.clone(),
                });
            }
        }
    }
    file_sites
}

/// Runs the local-vs-LSP accuracy evaluation and returns a structured [`EvalReport`].
pub fn run_eval(opts: &EvalOptions) -> Result<EvalReport> {
    run_eval_cancellable(opts, crate::tui::terminal::terminate_flag())
}

/// Cancellable variant of [`run_eval`] that stops promptly and tears down all LSP servers,
/// indexer threads, and temporary index directories when `cancel` is set.
pub fn run_eval_cancellable(opts: &EvalOptions, cancel: &AtomicBool) -> Result<EvalReport> {
    let root = opts.root.canonicalize().unwrap_or_else(|_| opts.root.clone());
    let mut lsp = LspManager::new(
        root.clone(),
        opts.cfg.lsp.clone(),
        opts.data_dir.clone(),
        false,
        opts.trust_lsp,
        Arc::new(|_, _, _, _| {}),
    );
    if !lsp.is_trusted() {
        bail!(
            "workspace {} is untrusted; pass --trust-lsp (or run :trust in srcscope) before running eval",
            root.display()
        );
    }

    // Index into an ephemeral temp store so eval never touches the user's cache or index.lock.
    let _tmp = tempfile::tempdir()?;
    let store = Store::open_in(_tmp.path(), opts.cfg.performance.sqlite_reader_conns())?;
    let (tx, rx) = mpsc::channel::<IndexEvent>();
    let settings = IndexSettings {
        root: root.clone(),
        max_file_size: opts.cfg.index.max_file_size_bytes,
        excludes: opts.cfg.index.exclude.clone(),
        macro_rules: opts.cfg.index.macro_rules(),
        threads: opts.cfg.performance.index_threads(),
    };
    let mut svc = IndexService::start(
        settings,
        store,
        Arc::new(move |e| {
            let _ = tx.send(e);
        }),
    );

    let index_res = collect_index_events(&rx, Duration::from_secs(120), cancel);
    // Indexing snapshot is complete (or failed/interrupted); shut down background indexer
    // immediately so all threads stop cleanly before LSP queries or early returns.
    svc.shutdown_and_join();
    let (arena, all_files) = index_res?;
    let indexed_files = arena.live_files();

    // Group candidate paths by language cheaply before reading any file from disk.
    let mut files_by_lang: HashMap<LanguageId, Vec<Arc<str>>> = HashMap::new();
    for rel in &all_files {
        let lang = languages::detect(Path::new(rel.as_ref()), &[]);
        if opts.lang.is_some_and(|want| want != lang) {
            continue;
        }
        if LspServerId::for_language(lang).is_none() {
            continue;
        }
        files_by_lang.entry(lang).or_default().push(rel.clone());
    }

    // Deterministically shuffle and sample a bounded subset of files per language so large
    // repositories never read tens of thousands of files just to pick `opts.samples` sites.
    let target_per_lang = opts.samples.max(1);
    let mut by_lang: HashMap<LanguageId, Vec<SampleSite>> = HashMap::new();
    let rules = opts.cfg.index.macro_rules();
    let mut parsers = Parsers::default();
    for (lang, mut lang_files) in files_by_lang {
        deterministic_shuffle(&mut lang_files, opts.seed ^ (lang as u64));
        let max_files = target_per_lang.saturating_mul(4).clamp(64, 512);
        let pool_cap = target_per_lang.saturating_mul(3);
        let mut collected = Vec::new();
        for rel in lang_files.into_iter().take(max_files) {
            if cancel.load(Ordering::Relaxed) {
                bail!("interrupted");
            }
            let abs = root.join(rel.as_ref());
            let Ok(buf) = SourceBuffer::load(&abs) else { continue };
            if !buf.parseable() || buf.lang != lang {
                continue;
            }
            collected.extend(collect_sites_in_buffer(&buf, &abs, &rel, &arena, &rules, &mut parsers));
            if collected.len() >= pool_cap {
                break;
            }
        }
        if !collected.is_empty() {
            deterministic_shuffle(&mut collected, opts.seed.wrapping_mul(31) ^ (lang as u64));
            collected.truncate(target_per_lang);
            by_lang.insert(lang, collected);
        }
    }

    let mut langs: Vec<LanguageId> = by_lang.keys().copied().collect();
    langs.sort_by_key(|l| l.name());

    let mut lang_reports = Vec::new();
    let req_timeout = opts.cfg.lsp.request_timeout().max(Duration::from_secs(5));

    for lang in langs {
        if cancel.load(Ordering::Relaxed) {
            lsp.shutdown_all();
            bail!("interrupted");
        }
        let Some(server_id) = LspServerId::for_language(lang) else { continue };
        let mut sites = by_lang.remove(&lang).unwrap_or_default();
        // Sort sampled sites by file path so we open/close each file lazily one at a time
        // instead of flooding the language server with hundreds of simultaneous `didOpen`s.
        sites.sort_by(|a, b| a.abs_path.cmp(&b.abs_path).then(a.line.cmp(&b.line)).then(a.col.cmp(&b.col)));

        let mut report = LangEvalReport {
            language: lang.name().to_string(),
            server: server_id.name().to_string(),
            server_ready: false,
            server_error: None,
            sampled: sites.len(),
            lsp_resolved: 0,
            rank1_matches: 0,
            top5_matches: 0,
            rank1_pct: 0.0,
            top5_pct: 0.0,
            by_role: Vec::new(),
            refs_checked: 0,
            refs_lsp_total: 0,
            refs_local_total: 0,
            refs_matched: 0,
            refs_missed: 0,
            refs_extra: 0,
            sample_mismatches: Vec::new(),
        };

        // Reuse shared servers (e.g. Clangd for C+Cpp, TypeScript for JS+TS+TSX) across languages.
        let client = match lsp.ensure_started(server_id, false) {
            Ok(c) => c,
            Err(e) => {
                report.server_error = Some(e);
                lang_reports.push(report);
                continue;
            }
        };
        let ready_state = client.wait_until_ready_cancellable(opts.lsp_timeout, cancel);
        if cancel.load(Ordering::Relaxed) {
            lsp.shutdown_all();
            bail!("interrupted");
        }
        if !ready_state.is_ready() {
            let err = format!("server did not become ready ({ready_state:?})");
            lsp.retire_failed_sync(server_id, err.clone());
            report.server_error = Some(err);
            lang_reports.push(report);
            continue;
        }
        report.server_ready = true;
        let enc = client.position_encoding();

        let mut role_counts: HashMap<&'static str, (usize, usize, usize)> = HashMap::new();
        let mut ref_candidates: Vec<&SampleSite> = Vec::new();
        let mut imported_by_file: HashMap<PathBuf, HashSet<Arc<str>>> = HashMap::new();
        let empty_imports: HashSet<Arc<str>> = HashSet::new();
        let mut open_file: Option<PathBuf> = None;

        for site in &sites {
            if cancel.load(Ordering::Relaxed) {
                lsp.shutdown_all();
                bail!("interrupted");
            }
            if open_file.as_ref() != Some(&site.abs_path) {
                if let Some(prev) = open_file.take() {
                    client.did_close(&prev);
                }
                if let Ok(buf) = SourceBuffer::load(&site.abs_path) {
                    client.did_open(&buf.path, buf.lang, &buf.text);
                    open_file = Some(buf.path.clone());
                }
                imported_by_file.entry(site.abs_path.clone()).or_insert_with(|| {
                    let refs: Vec<Reference> =
                        site.raw_imports.iter().filter_map(|imp| import_ref(&imp.raw_path, site.lang)).collect();
                    files::resolve_imports_batch(&refs, &site.abs_path, &root, &all_files)
                });
            }
            let params = lsp::position_params(&site.abs_path, site.line, site.col, &site.line_text, enc, None);
            let val = match client.request_blocking_cancellable("textDocument/definition", params, req_timeout, cancel)
            {
                Ok(v) => v,
                Err(LspError::Cancelled) if cancel.load(Ordering::Relaxed) => {
                    lsp.shutdown_all();
                    bail!("interrupted");
                }
                Err(LspError::Transport(msg)) => {
                    lsp.retire_failed_sync(server_id, msg.clone());
                    report.server_error = Some(msg);
                    break;
                }
                Err(LspError::NotReady) => {
                    let msg = "language server stopped unexpectedly".to_string();
                    lsp.retire_failed_sync(server_id, msg.clone());
                    report.server_error = Some(msg);
                    break;
                }
                Err(_) => continue,
            };
            let lsp_targets: Vec<(PathBuf, usize)> = parse_locations(&val)
                .into_iter()
                .filter_map(|loc| {
                    let p = loc.path.canonicalize().unwrap_or(loc.path);
                    if !p.starts_with(&root) {
                        return None;
                    }
                    let l = loc.line as usize;
                    if p == site.abs_path && l == site.line {
                        return None;
                    }
                    Some((p, l))
                })
                .collect();
            if lsp_targets.is_empty() {
                continue;
            }
            report.lsp_resolved += 1;
            if ref_candidates.len() < opts.refs_samples {
                ref_candidates.push(site);
            }

            let imported = imported_by_file.get(&site.abs_path).unwrap_or(&empty_imports);
            let local_site = Site {
                name: &site.name,
                qualifier: site.qualifier.clone(),
                role: site.role,
                from_rel: &site.rel_path,
                from_lang: site.lang,
                imported,
                want_declaration: false,
            };
            let mut cands = intel::find_definitions(&arena, &root, &local_site);
            cands.retain(|c| !(c.path == site.abs_path && c.line == site.line && c.col == site.col));

            let matches_lsp = |c: &intel::Candidate| {
                let cp = c.path.canonicalize().unwrap_or_else(|_| c.path.clone());
                lsp_targets.iter().any(|(lp, ll)| *lp == cp && c.line.abs_diff(*ll) <= 1)
            };
            let r1 = cands.first().is_some_and(matches_lsp);
            let r5 = cands.iter().take(5).any(matches_lsp);
            if r1 {
                report.rank1_matches += 1;
            }
            if r5 {
                report.top5_matches += 1;
            }
            let rname = role_name(site.role);
            let entry = role_counts.entry(rname).or_insert((0, 0, 0));
            entry.0 += 1;
            if r1 {
                entry.1 += 1;
            }
            if r5 {
                entry.2 += 1;
            }
            if !r1 && report.sample_mismatches.len() < 10 {
                let (lp, ll) = &lsp_targets[0];
                report.sample_mismatches.push(MismatchSample {
                    file: site.rel_path.clone(),
                    line: site.line + 1,
                    name: site.name.clone(),
                    role: rname.to_string(),
                    lsp_target: format!("{}:{}", rel_path(&root, lp), ll + 1),
                    local_top1: cands.first().map(|c| format!("{}:{}", c.rel_path, c.line + 1)),
                });
            }
        }

        if let Some(prev) = open_file.take() {
            client.did_close(&prev);
        }

        // Compare `gr` references on up to `refs_samples` resolved sites.
        if report.server_error.is_none() && client.capabilities().references {
            for site in ref_candidates {
                if cancel.load(Ordering::Relaxed) {
                    lsp.shutdown_all();
                    bail!("interrupted");
                }
                if open_file.as_ref() != Some(&site.abs_path) {
                    if let Some(prev) = open_file.take() {
                        client.did_close(&prev);
                    }
                    if let Ok(buf) = SourceBuffer::load(&site.abs_path) {
                        client.did_open(&buf.path, buf.lang, &buf.text);
                        open_file = Some(buf.path.clone());
                    }
                }
                let params =
                    lsp::position_params(&site.abs_path, site.line, site.col, &site.line_text, enc, Some(true));
                let val =
                    match client.request_blocking_cancellable("textDocument/references", params, req_timeout, cancel) {
                        Ok(v) => v,
                        Err(LspError::Cancelled) if cancel.load(Ordering::Relaxed) => {
                            lsp.shutdown_all();
                            bail!("interrupted");
                        }
                        Err(LspError::Transport(msg)) => {
                            lsp.retire_failed_sync(server_id, msg.clone());
                            report.server_error = Some(msg);
                            break;
                        }
                        Err(LspError::NotReady) => {
                            let msg = "language server stopped unexpectedly".to_string();
                            lsp.retire_failed_sync(server_id, msg.clone());
                            report.server_error = Some(msg);
                            break;
                        }
                        Err(_) => continue,
                    };
                let lsp_set: HashSet<(PathBuf, usize)> = parse_locations(&val)
                    .into_iter()
                    .filter_map(|loc| {
                        let p = loc.path.canonicalize().unwrap_or(loc.path);
                        p.starts_with(&root).then_some((p, loc.line as usize))
                    })
                    .collect();
                if lsp_set.is_empty() {
                    continue;
                }
                let sreq = SearchRequest {
                    root: root.clone(),
                    kind: SearchKind::Word(site.name.clone()),
                    excludes: opts.cfg.index.exclude.clone(),
                    threads: opts.cfg.performance.grep_threads(),
                    max_total: 2000,
                    max_per_file: 50,
                };
                let Ok(mut sres) = search::search(&sreq, cancel) else {
                    if cancel.load(Ordering::Relaxed) {
                        lsp.shutdown_all();
                        bail!("interrupted");
                    }
                    continue;
                };
                search::classify_hits(
                    &root,
                    &mut sres.hits,
                    150,
                    opts.cfg.index.max_file_size_bytes,
                    Duration::from_millis(400),
                    cancel,
                );
                if cancel.load(Ordering::Relaxed) {
                    lsp.shutdown_all();
                    bail!("interrupted");
                }
                let local_set: HashSet<(PathBuf, usize)> = sres
                    .hits
                    .iter()
                    .filter(|h| h.in_comment_or_string != Some(true))
                    .filter(|h| {
                        let p = root.join(h.rel_path.as_ref());
                        intel::compatible(lang, languages::detect(&p, &[]))
                    })
                    .map(|h| {
                        let p = root.join(h.rel_path.as_ref());
                        let canon = p.canonicalize().unwrap_or(p);
                        (canon, h.line as usize)
                    })
                    .collect();
                report.refs_checked += 1;
                report.refs_lsp_total += lsp_set.len();
                report.refs_local_total += local_set.len();
                report.refs_matched += lsp_set.intersection(&local_set).count();
                report.refs_missed += lsp_set.difference(&local_set).count();
                report.refs_extra += local_set.difference(&lsp_set).count();
            }
        }
        if let Some(prev) = open_file.take() {
            client.did_close(&prev);
        }

        if report.lsp_resolved > 0 {
            report.rank1_pct = (report.rank1_matches as f64) * 100.0 / (report.lsp_resolved as f64);
            report.top5_pct = (report.top5_matches as f64) * 100.0 / (report.lsp_resolved as f64);
        }
        for role in ["call", "type", "other"] {
            if let Some(&(res, r1, r5)) = role_counts.get(role) {
                report.by_role.push(RoleEvalStats {
                    role: role.to_string(),
                    lsp_resolved: res,
                    rank1_matches: r1,
                    top5_matches: r5,
                });
            }
        }
        lang_reports.push(report);
    }

    lsp.shutdown_all();
    if cancel.load(Ordering::Relaxed) {
        bail!("interrupted");
    }

    Ok(EvalReport { root: root.display().to_string(), indexed_files, languages: lang_reports })
}

/// Formats an [`EvalReport`] as a concise terminal table.
pub fn format_report(report: &EvalReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("srcscope eval: {} ({} indexed files)\n\n", report.root, report.indexed_files));
    if report.languages.is_empty() {
        out.push_str("No indexable LSP-backed files matched the filter.\n");
        return out;
    }
    out.push_str(&format!(
        "{:<12} {:<14} {:>7} {:>8} {:>9} {:>9}  {}\n",
        "Language", "Server", "Sampled", "Resolved", "Rank-1", "Top-5", "References (hit/miss/extra)"
    ));
    out.push_str(&format!("{}\n", "-".repeat(86)));
    for l in &report.languages {
        if !l.server_ready {
            let err = l.server_error.as_deref().unwrap_or("unavailable");
            out.push_str(&format!("{:<12} {:<14} {:>7}  skipped ({err})\n", l.language, l.server, l.sampled));
            continue;
        }
        let refs = if l.refs_checked > 0 {
            format!("{} sites: {}/{}/{}", l.refs_checked, l.refs_matched, l.refs_missed, l.refs_extra)
        } else {
            "-".into()
        };
        out.push_str(&format!(
            "{:<12} {:<14} {:>7} {:>8} {:>8.1}% {:>8.1}%  {refs}\n",
            l.language, l.server, l.sampled, l.lsp_resolved, l.rank1_pct, l.top5_pct
        ));
        if let Some(err) = &l.server_error {
            out.push_str(&format!("  warning: LSP interrupted/failed mid-eval: {err}\n"));
        }
        if !l.sample_mismatches.is_empty() {
            out.push_str("  sample rank-1 mismatches:\n");
            for m in &l.sample_mismatches {
                let got = m.local_top1.as_deref().unwrap_or("<none>");
                out.push_str(&format!(
                    "    {}:{} '{}' ({}) -> LSP {} vs Local {got}\n",
                    m.file, m.line, m.name, m.role, m.lsp_target
                ));
            }
        }
    }
    out
}

fn role_name(r: Role) -> &'static str {
    match r {
        Role::Call => "call",
        Role::Type => "type",
        Role::Other => "other",
    }
}

fn import_ref(raw_path: &str, lang: LanguageId) -> Option<Reference> {
    let raw = raw_path.to_string();
    Some(match lang {
        LanguageId::C | LanguageId::Cpp | LanguageId::Assembly => Reference::Include(raw),
        LanguageId::Rust if !raw.contains("::") => Reference::RustMod(raw),
        LanguageId::Rust => Reference::RustUse(raw.split("::").map(str::to_string).collect()),
        LanguageId::Go => Reference::GoImport(raw),
        LanguageId::Java => Reference::JavaImport(raw),
        LanguageId::Python => Reference::PythonModule(raw),
        LanguageId::JavaScript | LanguageId::TypeScript | LanguageId::Tsx => Reference::JsModule(raw),
        LanguageId::Bash => Reference::Plain(raw),
        LanguageId::PlainText => return None,
    })
}

fn scan_identifiers(line: &str, lang: LanguageId) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (i, c) in line.char_indices() {
        if text::is_ident_char(lang, c) {
            if start.is_none() && !c.is_ascii_digit() {
                start = Some(i);
            }
        } else if let Some(s) = start.take() {
            out.push((s, i));
        }
    }
    if let Some(s) = start {
        out.push((s, line.len()));
    }
    out
}

fn is_common_keyword(w: &str) -> bool {
    matches!(
        w,
        "return"
            | "const"
            | "let"
            | "mut"
            | "pub"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "class"
            | "interface"
            | "import"
            | "from"
            | "export"
            | "default"
            | "for"
            | "while"
            | "match"
            | "switch"
            | "case"
            | "break"
            | "continue"
            | "void"
            | "int"
            | "char"
            | "bool"
            | "true"
            | "false"
            | "null"
            | "None"
            | "Some"
            | "self"
            | "this"
            | "super"
            | "async"
            | "await"
            | "static"
            | "public"
            | "private"
            | "protected"
            | "package"
            | "func"
            | "def"
            | "pass"
            | "else"
            | "elif"
    )
}

fn deterministic_shuffle<T>(items: &mut [T], seed: u64) {
    let mut state = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut next_u64 = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    for i in (1..items.len()).rev() {
        let j = (next_u64() as usize) % (i + 1);
        items.swap(i, j);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nav::buffer::DiskStamp;

    #[test]
    fn collect_index_events_errors_on_timeout_disconnect_and_cancel() {
        let never = AtomicBool::new(false);
        let (_tx, rx) = mpsc::channel::<IndexEvent>();
        let err = collect_index_events(&rx, Duration::from_millis(15), &never).err().expect("expected timeout error");
        assert!(err.to_string().contains("timed out"), "{err:#}");

        let (tx, rx) = mpsc::channel::<IndexEvent>();
        drop(tx);
        let err = collect_index_events(&rx, Duration::from_secs(1), &never).err().expect("expected disconnect error");
        assert!(err.to_string().contains("unexpectedly"), "{err:#}");

        let cancelled = AtomicBool::new(true);
        let (_tx, rx) = mpsc::channel::<IndexEvent>();
        let err = collect_index_events(&rx, Duration::from_secs(5), &cancelled).err().expect("expected cancel error");
        assert!(err.to_string().contains("interrupted"), "{err:#}");
    }

    #[test]
    fn collect_sites_bounds_minified_files_without_oom() {
        let minified = "foo();".repeat(50_000);
        let buf = SourceBuffer::from_bytes(
            Path::new("min.js"),
            LanguageId::JavaScript,
            minified.as_bytes(),
            DiskStamp { mtime_ns: 0, size: minified.len() as u64 },
        );
        let arena = Arena::default();
        let mut parsers = Parsers::default();
        let t0 = Instant::now();
        let sites = collect_sites_in_buffer(&buf, Path::new("/r/min.js"), "min.js", &arena, &[], &mut parsers);
        assert!(sites.is_empty(), "lines > 4 KiB must be skipped");
        assert!(t0.elapsed() < Duration::from_secs(1));

        // Normal multi-line file with many calls stays capped at MAX_SITES_PER_FILE.
        let many_lines = "foo();\n".repeat(500);
        let buf = SourceBuffer::from_bytes(
            Path::new("many.js"),
            LanguageId::JavaScript,
            many_lines.as_bytes(),
            DiskStamp { mtime_ns: 0, size: many_lines.len() as u64 },
        );
        let sites = collect_sites_in_buffer(&buf, Path::new("/r/many.js"), "many.js", &arena, &[], &mut parsers);
        assert_eq!(sites.len(), MAX_SITES_PER_FILE);
    }

    #[test]
    fn parse_lang_filter_covers_all_aliases_and_rejects_unknown() {
        let cases = [
            ("rust", Some(LanguageId::Rust)),
            ("RS", Some(LanguageId::Rust)),
            ("c", Some(LanguageId::C)),
            ("cpp", Some(LanguageId::Cpp)),
            ("c++", Some(LanguageId::Cpp)),
            ("cxx", Some(LanguageId::Cpp)),
            ("java", Some(LanguageId::Java)),
            ("go", Some(LanguageId::Go)),
            ("golang", Some(LanguageId::Go)),
            ("python", Some(LanguageId::Python)),
            ("py", Some(LanguageId::Python)),
            ("ts", Some(LanguageId::TypeScript)),
            ("typescript", Some(LanguageId::TypeScript)),
            ("tsx", Some(LanguageId::Tsx)),
            ("js", Some(LanguageId::JavaScript)),
            ("javascript", Some(LanguageId::JavaScript)),
            ("bash", Some(LanguageId::Bash)),
            ("sh", Some(LanguageId::Bash)),
            ("  haskell  ", None),
            ("", None),
        ];
        for (raw, want) in cases {
            assert_eq!(parse_lang_filter(raw), want, "input={raw:?}");
        }
    }

    #[test]
    fn collect_sites_fallback_scanner_picks_arena_identifiers_and_skips_keywords_and_defs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("lib.rs"), "pub struct Widget;\nlet x: Widget = Widget;\n").unwrap();
        let store = Store::open_in(dir.path(), 1).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut svc = IndexService::start(
            IndexSettings {
                root: root.clone(),
                max_file_size: 1 << 20,
                excludes: Vec::new(),
                macro_rules: Vec::new(),
                threads: 1,
            },
            store,
            Arc::new(move |e| {
                let _ = tx.send(e);
            }),
        );
        let (arena, _) = collect_index_events(&rx, Duration::from_secs(10), &AtomicBool::new(false)).unwrap();
        svc.shutdown_and_join();

        let src = "pub struct Widget;\n// comment Widget\nlet a: Widget = return;\n";
        let buf = SourceBuffer::from_bytes(
            Path::new("lib.rs"),
            LanguageId::Rust,
            src.as_bytes(),
            DiskStamp { mtime_ns: 0, size: src.len() as u64 },
        );
        let mut parsers = Parsers::default();
        let sites = collect_sites_in_buffer(&buf, &root.join("lib.rs"), "lib.rs", &arena, &[], &mut parsers);
        assert!(
            sites.iter().any(|s| s.name == "Widget" && s.line == 2),
            "fallback scanner missed Widget: {:?}",
            sites.iter().map(|s| (&s.name, s.line)).collect::<Vec<_>>()
        );
        assert!(sites.iter().all(|s| s.name != "return"), "keywords must be skipped");
        assert!(sites.iter().all(|s| s.line != 0 && s.line != 1), "def lines and comments must be skipped");
    }

    #[test]
    fn format_report_covers_empty_skipped_ready_warning_and_mismatches() {
        let empty = EvalReport { root: "/r".into(), indexed_files: 0, languages: Vec::new() };
        assert!(format_report(&empty).contains("No indexable LSP-backed files"));

        let report = EvalReport {
            root: "/r".into(),
            indexed_files: 12,
            languages: vec![
                LangEvalReport {
                    language: "Go".into(),
                    server: "gopls".into(),
                    server_ready: false,
                    server_error: Some("not installed".into()),
                    sampled: 5,
                    lsp_resolved: 0,
                    rank1_matches: 0,
                    top5_matches: 0,
                    rank1_pct: 0.0,
                    top5_pct: 0.0,
                    by_role: Vec::new(),
                    refs_checked: 0,
                    refs_lsp_total: 0,
                    refs_local_total: 0,
                    refs_matched: 0,
                    refs_missed: 0,
                    refs_extra: 0,
                    sample_mismatches: Vec::new(),
                },
                LangEvalReport {
                    language: "Rust".into(),
                    server: "rust-analyzer".into(),
                    server_ready: true,
                    server_error: Some("broken pipe".into()),
                    sampled: 10,
                    lsp_resolved: 8,
                    rank1_matches: 7,
                    top5_matches: 8,
                    rank1_pct: 87.5,
                    top5_pct: 100.0,
                    by_role: Vec::new(),
                    refs_checked: 2,
                    refs_lsp_total: 4,
                    refs_local_total: 5,
                    refs_matched: 4,
                    refs_missed: 0,
                    refs_extra: 1,
                    sample_mismatches: vec![MismatchSample {
                        file: "src/a.rs".into(),
                        line: 9,
                        name: "foo".into(),
                        role: "call".into(),
                        lsp_target: "src/b.rs:3".into(),
                        local_top1: None,
                    }],
                },
            ],
        };
        let txt = format_report(&report);
        assert!(txt.contains("skipped (not installed)"), "{txt}");
        assert!(txt.contains("2 sites: 4/0/1"), "{txt}");
        assert!(txt.contains("warning: LSP interrupted/failed mid-eval: broken pipe"), "{txt}");
        assert!(txt.contains("src/a.rs:9 'foo' (call) -> LSP src/b.rs:3 vs Local <none>"), "{txt}");
    }

    #[test]
    fn eval_errors_when_untrusted_and_handles_missing_server_binary() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("a.rs"), "fn helper() {}\nfn main() { helper(); }\n").unwrap();

        let mut opts = EvalOptions {
            root: root.clone(),
            lang: Some(LanguageId::Rust),
            samples: 5,
            refs_samples: 2,
            seed: 1,
            trust_lsp: false,
            lsp_timeout: Duration::from_millis(500),
            cfg: Config::default(),
            data_dir: Some(dir.path().join("state")),
        };
        let err = run_eval_cancellable(&opts, &AtomicBool::new(false)).unwrap_err();
        assert!(err.to_string().contains("untrusted"), "{err:#}");

        // Trusted with nonexistent server binary records server_error without panicking.
        opts.trust_lsp = true;
        opts.cfg.lsp.servers.insert(
            "rust-analyzer".into(),
            crate::config::LspServerOverride {
                command: Some("/nonexistent/srcscope-fake-ra".into()),
                disabled: false,
                initialization_options: None,
            },
        );
        let report = run_eval_cancellable(&opts, &AtomicBool::new(false)).unwrap();
        assert_eq!(report.languages.len(), 1);
        assert!(!report.languages[0].server_ready);
        assert!(report.languages[0].server_error.is_some());
    }
}

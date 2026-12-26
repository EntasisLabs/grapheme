//! RFC-0021 Phase 3: Zero-execution LSP support for `syntax.gr` and mounted
//! declarative syntax extensions (`SyntaxCatalog`).
//!
//! Provides:
//! - Live `syntax.gr` precheck diagnostics (`SYN000`–`SYN008`, `SYNW01`–`SYNW04`)
//! - Dynamic semantic token classification inside active extension blocks
//! - Context-aware completions (`api`/`mcp`, `on Target`, clauses, enums,
//!   prefix-typed unions `path.`/`body`, `Param(op)`, unmapped `Variant(err)`)
//! - Hover cards for head keywords, clauses, `Param(op)`, and `Variant(err)`
//! - Go-to-definition for `Param(op)` and `Variant(err)` references

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use grapheme_compiler::{
    BlockSpec, ClauseSpec, PatternItem, PrefixedEnumBranch, SlotType, SourceSpan, SymbolScope,
    SyntaxCatalog, SyntaxDiagnostic, SyntaxSeverity, SyntaxSpec, SyntaxSymbolKind,
    SyntaxTargetKind,
};
use tower_lsp::lsp_types::*;

use crate::completion::extract_all_enums;
use crate::{
    SymbolEntry, find_grapheme_toml_from, index_all_symbols, is_ident_char, line_at,
    symbol_at_position,
};

// Semantic token type indices matching `semantic_tokens.rs`.
pub(crate) const EXT_TOK_KEYWORD: u32 = 0;
pub(crate) const EXT_TOK_FUNCTION: u32 = 1;
pub(crate) const EXT_TOK_TYPE: u32 = 2;
pub(crate) const EXT_TOK_ENUM_MEMBER: u32 = 4;
pub(crate) const EXT_TOK_PARAMETER: u32 = 7;
pub(crate) const EXT_TOK_PROPERTY: u32 = 8;
pub(crate) const EXT_MOD_DECLARATION: u32 = 1 << 0;

/// True when `path` refers to a `syntax.gr` declarative syntax schema file.
pub(crate) fn is_syntax_schema_path(path: &Path) -> bool {
    if path.file_name().and_then(|n| n.to_str()) == Some("syntax.gr") {
        return true;
    }
    if let Some(toml_path) = find_grapheme_toml_from(path)
        && let Ok(raw) = fs::read_to_string(&toml_path)
        && let Ok(parsed) = toml::from_str::<toml::Value>(&raw)
        && let Some(rel) = parsed
            .get("project")
            .and_then(|p| p.get("syntax"))
            .and_then(toml::Value::as_str)
        && let Some(root) = toml_path.parent()
    {
        return root.join(rel) == path;
    }
    false
}

/// True when `uri` refers to a `syntax.gr` file.
pub(crate) fn is_syntax_schema_uri(uri: &Url) -> bool {
    uri.to_file_path()
        .ok()
        .is_some_and(|p| is_syntax_schema_path(&p))
        || uri.path().ends_with("/syntax.gr")
        || uri.path() == "syntax.gr"
}

/// Convert `syntax.gr` precheck errors and warnings into LSP diagnostics.
pub(crate) fn diagnostics_for_syntax_schema(text: &str) -> Vec<Diagnostic> {
    match SyntaxCatalog::compile_source_detailed(text) {
        Ok(output) => output
            .warnings
            .into_iter()
            .map(|d| syntax_diagnostic_to_lsp(text, d))
            .collect(),
        Err(failure) => failure
            .errors
            .into_iter()
            .chain(failure.warnings)
            .map(|d| syntax_diagnostic_to_lsp(text, d))
            .collect(),
    }
}

fn syntax_diagnostic_to_lsp(text: &str, diag: SyntaxDiagnostic) -> Diagnostic {
    let range = diag
        .span
        .map(|span| source_span_to_lsp_range_in(text, span))
        .unwrap_or_else(|| Range::new(Position::new(0, 0), Position::new(0, 1)));
    let severity = match diag.severity {
        SyntaxSeverity::Error => DiagnosticSeverity::ERROR,
        SyntaxSeverity::Warning => DiagnosticSeverity::WARNING,
    };
    let mut message = diag.message;
    if let Some(hint) = diag.hint {
        message.push_str(&format!("\nhint: {hint}"));
    }
    Diagnostic {
        range,
        severity: Some(severity),
        code: Some(NumberOrString::String(diag.code)),
        source: Some("grapheme-syntax".to_string()),
        message,
        ..Diagnostic::default()
    }
}

fn source_span_to_lsp_range_in(text: &str, span: SourceSpan) -> Range {
    let start_line = span.line.saturating_sub(1);
    let end_line = span.end_line.saturating_sub(1);
    let start_col = pest_char_col_to_utf16(text, start_line, span.column);
    let mut end_col = pest_char_col_to_utf16(text, end_line, span.end_column);
    if end_line == start_line && end_col <= start_col {
        end_col = start_col + 1;
    }
    Range::new(
        Position::new(start_line, start_col),
        Position::new(end_line, end_col),
    )
}

/// Pest `line_col` is a 1-based Unicode scalar index; LSP columns are UTF-16.
fn pest_char_col_to_utf16(text: &str, line_idx: u32, col_1based: u32) -> u32 {
    let Some(line) = lsp_line_at(text, line_idx as usize) else {
        return col_1based.saturating_sub(1);
    };
    let target = col_1based.saturating_sub(1) as usize;
    let mut utf16 = 0u32;
    for (chars, ch) in line.chars().enumerate() {
        if chars >= target {
            break;
        }
        utf16 += ch.len_utf16() as u32;
    }
    utf16
}

/// Convert an LSP UTF-16 `position.character` into a UTF-8 byte offset on `line`.
fn utf16_col_to_byte_offset(line: &str, utf16_col: usize) -> usize {
    let mut seen = 0usize;
    for (byte_idx, ch) in line.char_indices() {
        if seen >= utf16_col {
            return byte_idx;
        }
        let next = seen + ch.len_utf16();
        if next > utf16_col {
            // Cursor landed inside a surrogate pair; clamp to this character.
            return byte_idx;
        }
        seen = next;
    }
    line.len()
}

fn byte_offset_to_utf16_col(line: &str, byte_offset: usize) -> u32 {
    let mut end = byte_offset.min(line.len());
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].encode_utf16().count() as u32
}

fn next_char_len(s: &str, i: usize) -> usize {
    s[i..].chars().next().map(char::len_utf8).unwrap_or(1)
}

/// LSP document lines, including the empty line after a trailing newline.
fn lsp_lines(text: &str) -> Vec<&str> {
    let mut out: Vec<&str> = text.lines().collect();
    if text.is_empty() || text.ends_with('\n') {
        out.push("");
    }
    out
}

fn lsp_line_at(text: &str, line_number: usize) -> Option<&str> {
    lsp_lines(text).get(line_number).copied()
}

fn line_is_blank_or_comment(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with("//")
}

fn range_on_line(text: &str, line_idx: u32, start_byte: usize, end_byte: usize) -> Range {
    let line = lsp_line_at(text, line_idx as usize).unwrap_or("");
    Range::new(
        Position::new(line_idx, byte_offset_to_utf16_col(line, start_byte)),
        Position::new(line_idx, byte_offset_to_utf16_col(line, end_byte)),
    )
}

fn last_good_catalogs() -> &'static Mutex<HashMap<PathBuf, SyntaxCatalog>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, SyntaxCatalog>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_key(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn remember_last_good(path: &Path, catalog: &SyntaxCatalog) {
    if let Ok(mut cache) = last_good_catalogs().lock() {
        cache.insert(cache_key(path), catalog.clone());
    }
}

fn last_good_catalog(path: &Path) -> Option<SyntaxCatalog> {
    last_good_catalogs()
        .lock()
        .ok()
        .and_then(|cache| cache.get(&cache_key(path)).cloned())
}

fn open_doc_text<'a>(path: &Path, open_docs: &'a HashMap<Url, String>) -> Option<&'a str> {
    Url::from_file_path(path)
        .ok()
        .and_then(|u| open_docs.get(&u).map(String::as_str))
}

fn read_preferring_open_docs(path: &Path, open_docs: &HashMap<Url, String>) -> Option<String> {
    if let Some(text) = open_doc_text(path, open_docs) {
        return Some(text.to_string());
    }
    fs::read_to_string(path).ok()
}

fn merge_catalog_or_diagnose(
    syntax_catalog: &mut SyntaxCatalog,
    incoming: &SyntaxCatalog,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if let Err(err) = syntax_catalog.merge(incoming) {
        diagnostics.push(Diagnostic {
            range: Range::new(Position::new(0, 0), Position::new(0, 1)),
            severity: Some(DiagnosticSeverity::ERROR),
            code: Some(NumberOrString::String("SYN003".to_string())),
            source: Some("grapheme-syntax".to_string()),
            message: err.to_string(),
            ..Diagnostic::default()
        });
    }
}

fn compile_syntax_source_with_last_good(path: &Path, raw: &str) -> Option<SyntaxCatalog> {
    match SyntaxCatalog::compile_source(raw) {
        Ok(compiled) => {
            remember_last_good(path, &compiled.catalog);
            Some(compiled.catalog)
        }
        Err(_) => last_good_catalog(path),
    }
}

fn parse_syntax_json_with_last_good(path: &Path, raw: &str) -> Option<SyntaxCatalog> {
    match SyntaxCatalog::parse_json(raw) {
        Ok(parsed) => {
            remember_last_good(path, &parsed);
            Some(parsed)
        }
        Err(_) => last_good_catalog(path),
    }
}

/// Load a catalog from a capability `syntax.gr` / `syntax.catalog.json`, preferring
/// unsaved editor buffers and retaining the last good catalog on parse failure.
fn load_capability_syntax_catalog(
    loaded: &grapheme_runtime::LoadedCapabilityMount,
    open_docs: &HashMap<Url, String>,
) -> Option<SyntaxCatalog> {
    if let Some(src_path) = loaded.syntax_source_path.as_ref()
        && open_doc_text(src_path, open_docs).is_some()
        && let Some(raw) = read_preferring_open_docs(src_path, open_docs)
    {
        return compile_syntax_source_with_last_good(src_path, &raw).or_else(|| {
            fs::read_to_string(src_path)
                .ok()
                .and_then(|disk| compile_syntax_source_with_last_good(src_path, &disk))
        });
    }
    if let Some(cat_path) = loaded.syntax_catalog_path.as_ref()
        && let Some(raw) = read_preferring_open_docs(cat_path, open_docs)
    {
        return parse_syntax_json_with_last_good(cat_path, &raw);
    }
    if let Some(src_path) = loaded.syntax_source_path.as_ref()
        && let Some(raw) = read_preferring_open_docs(src_path, open_docs)
    {
        return compile_syntax_source_with_last_good(src_path, &raw);
    }
    None
}

/// Load and merge `SyntaxCatalog` from a single capability mount manifest.
pub(crate) fn merge_loaded_capability_syntax(
    loaded: &grapheme_runtime::LoadedCapabilityMount,
    open_docs: &HashMap<Url, String>,
    syntax_catalog: &mut SyntaxCatalog,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if let Some(parsed) = load_capability_syntax_catalog(loaded, open_docs) {
        merge_catalog_or_diagnose(syntax_catalog, &parsed, diagnostics);
    }
}

/// Load project-local `syntax.gr` (preferring unsaved in-memory editor buffers)
/// and merge into `syntax_catalog`.
pub(crate) fn merge_project_local_syntax(
    uri: &Url,
    toml_path: Option<&Path>,
    open_docs: &HashMap<Url, String>,
    syntax_catalog: &mut SyntaxCatalog,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(cfg_path) = toml_path
        && let Some(root) = cfg_path.parent()
    {
        if let Ok(raw) = fs::read_to_string(cfg_path)
            && let Ok(parsed) = toml::from_str::<toml::Value>(&raw)
            && let Some(rel) = parsed
                .get("project")
                .and_then(|p| p.get("syntax"))
                .and_then(toml::Value::as_str)
        {
            candidates.push(root.join(rel));
        } else {
            candidates.push(root.join("syntax.gr"));
        }
    }
    if let Ok(file_path) = uri.to_file_path()
        && let Some(dir) = file_path.parent()
    {
        let sibling = dir.join("syntax.gr");
        if !candidates.contains(&sibling) {
            candidates.push(sibling);
        }
    }

    for candidate in candidates {
        let open_text = open_doc_text(&candidate, open_docs).map(str::to_string);
        let disk_text = fs::read_to_string(&candidate).ok();
        let raw = match open_text.clone().or_else(|| disk_text.clone()) {
            Some(t) => t,
            None => continue,
        };
        let parsed = if candidate.extension().and_then(|e| e.to_str()) == Some("json") {
            parse_syntax_json_with_last_good(&candidate, &raw)
        } else {
            compile_syntax_source_with_last_good(&candidate, &raw).or_else(|| {
                // Mid-edit open buffer failed and nothing is cached yet: keep disk.
                if open_text.is_some() {
                    disk_text
                        .as_deref()
                        .and_then(|disk| compile_syntax_source_with_last_good(&candidate, disk))
                } else {
                    None
                }
            })
        };
        if let Some(cat) = parsed {
            merge_catalog_or_diagnose(syntax_catalog, &cat, diagnostics);
            break;
        }
    }
}

// ── Extension Block Scope Analysis ───────────────────────────

#[derive(Debug, Clone)]
struct ActiveBlockFrame<'a> {
    syntax_kw: String,
    target: Option<String>,
    block: &'a BlockSpec,
    bindings: BTreeMap<String, String>,
    brace_depth: usize,
}

#[derive(Debug, Clone)]
enum ExtContext<'a> {
    TopLevel,
    AfterOn {
        syntax: &'a SyntaxSpec,
        prefix: String,
    },
    HeaderMod {
        syntax: &'a SyntaxSpec,
        used_headers: BTreeSet<String>,
        prefix: String,
    },
    InsideBlock {
        frame: ActiveBlockFrame<'a>,
        line_before: String,
        /// Already-mapped keys or bound params in the current block (for deduping completions).
        used_items: BTreeSet<String>,
    },
}

#[derive(Debug, Clone)]
struct LineToken<'a> {
    text: &'a str,
    start: usize,
    end: usize,
    is_ident: bool,
}

fn scan_line_tokens(line: &str) -> Vec<LineToken<'_>> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 1;
                    i += next_char_len(line, i);
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += next_char_len(line, i);
            }
            out.push(LineToken {
                text: &line[start..i],
                start,
                end: i,
                is_ident: false,
            });
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < len && is_ident_char(bytes[i]) {
                i += 1;
            }
            // Handle qualified `ns::Ident`
            if i + 2 < len
                && bytes[i] == b':'
                && bytes[i + 1] == b':'
                && (bytes[i + 2].is_ascii_alphabetic() || bytes[i + 2] == b'_')
            {
                i += 2;
                while i < len && is_ident_char(bytes[i]) {
                    i += 1;
                }
            }
            out.push(LineToken {
                text: &line[start..i],
                start,
                end: i,
                is_ident: true,
            });
            continue;
        }
        if i + 1 < len && (&bytes[i..i + 2] == b"=>" || &bytes[i..i + 2] == b"->") {
            out.push(LineToken {
                text: &line[i..i + 2],
                start: i,
                end: i + 2,
                is_ident: false,
            });
            i += 2;
            continue;
        }
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_' || bytes[i] == b'.') {
                i += 1;
            }
            out.push(LineToken {
                text: &line[start..i],
                start,
                end: i,
                is_ident: false,
            });
            continue;
        }
        let start = i;
        i += next_char_len(line, i);
        out.push(LineToken {
            text: &line[start..i],
            start,
            end: i,
            is_ident: false,
        });
    }

    out
}

/// Strip comments/strings and count `{` / `}` delta on a single line.
fn line_brace_delta(line: &str) -> (usize, usize) {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut opens = 0;
    let mut closes = 0;
    let mut in_str = false;
    while i < bytes.len() {
        if !in_str && i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if bytes[i] == b'"' {
            in_str = !in_str;
            i += 1;
            continue;
        }
        if in_str && bytes[i] == b'\\' {
            i += 1;
            if i < bytes.len() {
                i += next_char_len(line, i);
            }
            continue;
        }
        if !in_str {
            if bytes[i] == b'{' {
                opens += 1;
            } else if bytes[i] == b'}' {
                closes += 1;
            }
        }
        i += next_char_len(line, i);
    }
    (opens, closes)
}

/// Extract `(keyword, name, target)` if `line` opens a registered extension block.
fn parse_ext_header_line<'a>(
    line: &'a str,
    catalog: &'a SyntaxCatalog,
) -> Option<(&'a SyntaxSpec, &'a str, Option<String>, BTreeSet<String>)> {
    let toks = scan_line_tokens(line);
    let first = toks.first()?;
    if !first.is_ident {
        return None;
    }
    let spec = catalog.syntax(first.text)?;
    let name = toks
        .get(1)
        .filter(|t| t.is_ident)
        .map(|t| t.text)
        .unwrap_or("");
    let mut target = None;
    let mut used_headers = BTreeSet::new();
    let mut idx = 2usize;
    if toks.get(idx).is_some_and(|t| t.is_ident && t.text == "on") {
        if let Some(t) = toks.get(idx + 1).filter(|t| t.is_ident) {
            target = Some(t.text.to_string());
            idx += 2;
        } else {
            idx += 1;
        }
    }
    while idx < toks.len() {
        if toks[idx].text == "{" {
            break;
        }
        if toks[idx].is_ident {
            used_headers.insert(toks[idx].text.to_string());
            idx += 2; // keyword + value
        } else {
            idx += 1;
        }
    }
    Some((spec, name, target, used_headers))
}

fn token_can_start_slot(tok: &LineToken<'_>, ty: &SlotType) -> bool {
    match ty {
        SlotType::String => tok.text.starts_with('"') || tok.is_ident,
        SlotType::Int | SlotType::IntRange { .. } | SlotType::Float => {
            tok.is_ident || tok.text.chars().next().is_some_and(|c| c.is_ascii_digit())
        }
        SlotType::Bool
        | SlotType::Ident
        | SlotType::Path
        | SlotType::Call
        | SlotType::ParamOf(_)
        | SlotType::VariantOf(_)
        | SlotType::Enum(_)
        | SlotType::PrefixedEnum(_)
        | SlotType::Symbol { .. } => tok.is_ident,
        SlotType::Union(members) => members.iter().any(|m| token_can_start_slot(tok, m)),
    }
}

/// Mirror the compiler's optional-slot skip (`optional_slot_at_boundary`).
fn optional_slot_skipped(
    toks: &[LineToken<'_>],
    tidx: usize,
    clause: &ClauseSpec,
    item_idx: usize,
    block: &BlockSpec,
) -> bool {
    let Some(tok) = toks.get(tidx) else {
        return true;
    };
    if tok.text == "{" || tok.text == "}" {
        return true;
    }
    if tok.is_ident {
        if block.clauses.iter().any(|c| c.keyword == tok.text) {
            return true;
        }
        if block.props.iter().any(|p| p.name == tok.text)
            && toks.get(tidx + 1).is_some_and(|t| t.text == ":")
        {
            return true;
        }
    }
    for later in clause.pattern.iter().skip(item_idx + 1) {
        match later {
            PatternItem::Glue { token, .. } if tok.text == token => return true,
            PatternItem::Slot {
                ty,
                optional: false,
                ..
            } if token_can_start_slot(tok, ty) => return true,
            _ => {}
        }
    }
    false
}

fn consume_slot_tokens(toks: &[LineToken<'_>], tidx: usize, ty: &SlotType, limit: usize) -> usize {
    match ty {
        SlotType::PrefixedEnum(_) | SlotType::Path => {
            if toks.get(tidx + 1).is_some_and(|t| t.text == ".") {
                (tidx + 3).min(limit.max(tidx + 1))
            } else {
                tidx + 1
            }
        }
        SlotType::Call => {
            let mut next = tidx + 1;
            if toks.get(next).is_some_and(|t| t.text == "(") {
                let mut depth = 0usize;
                while next < limit {
                    if toks[next].text == "(" {
                        depth += 1;
                    } else if toks[next].text == ")" {
                        depth = depth.saturating_sub(1);
                        next += 1;
                        if depth == 0 {
                            break;
                        }
                        continue;
                    }
                    next += 1;
                }
            }
            next
        }
        _ => tidx + 1,
    }
}

/// Extract slot captures bound by a clause line (e.g. `expose GetClaim ... {` binds `op -> GetClaim`).
fn extract_clause_bindings(
    line: &str,
    clause: &ClauseSpec,
    block: &BlockSpec,
) -> BTreeMap<String, String> {
    let toks = scan_line_tokens(line);
    let mut out = BTreeMap::new();
    if toks.first().is_none_or(|t| t.text != clause.keyword) {
        return out;
    }
    let mut tidx = 1usize;
    for (item_idx, item) in clause.pattern.iter().enumerate() {
        if tidx >= toks.len() || toks[tidx].text == "{" {
            break;
        }
        match item {
            PatternItem::Glue { token, .. } => {
                if toks[tidx].text == token {
                    tidx += 1;
                }
            }
            PatternItem::Slot {
                name, ty, optional, ..
            } => {
                if *optional && optional_slot_skipped(&toks, tidx, clause, item_idx, block) {
                    continue;
                }
                match ty {
                    SlotType::PrefixedEnum(_) | SlotType::Path => {
                        let head = toks[tidx].text;
                        tidx += 1;
                        if toks.get(tidx).is_some_and(|t| t.text == ".")
                            && let Some(field) = toks.get(tidx + 1)
                        {
                            out.insert(name.clone(), format!("{head}.{}", field.text));
                            tidx += 2;
                        } else {
                            out.insert(name.clone(), head.to_string());
                        }
                    }
                    SlotType::Call => {
                        out.insert(name.clone(), toks[tidx].text.to_string());
                        tidx = consume_slot_tokens(&toks, tidx, ty, toks.len());
                    }
                    _ => {
                        out.insert(name.clone(), toks[tidx].text.to_string());
                        tidx += 1;
                    }
                }
            }
        }
    }
    out
}

#[derive(Clone)]
struct PendingSyntaxOpen<'a> {
    spec: &'a SyntaxSpec,
    target: Option<String>,
}

#[derive(Clone)]
struct PendingClauseOpen {
    block_name: String,
    bindings: BTreeMap<String, String>,
}

fn active_extension_context_at<'a>(
    text: &'a str,
    cursor_line: usize,
    cursor_col: usize,
    catalog: &'a SyntaxCatalog,
) -> Option<ExtContext<'a>> {
    if catalog.is_empty() {
        return None;
    }

    let mut brace_depth = 0usize;
    let mut stack: Vec<ActiveBlockFrame<'a>> = Vec::new();
    let mut used_items_stack: Vec<BTreeSet<String>> = Vec::new();
    let mut pending_header: Option<PendingSyntaxOpen<'a>> = None;
    let mut pending_clause: Option<PendingClauseOpen> = None;
    let lines = lsp_lines(text);

    for (idx, line) in lines.iter().copied().enumerate() {
        if idx == cursor_line {
            let col = utf16_col_to_byte_offset(line, cursor_col);
            let before = &line[..col];

            if let Some(frame) = stack.last() {
                let used = used_items_stack.last().cloned().unwrap_or_default();
                return Some(ExtContext::InsideBlock {
                    frame: frame.clone(),
                    line_before: before.to_string(),
                    used_items: used,
                });
            }

            if brace_depth == 0 {
                // Check if cursor is on an extension header line before `{`:
                // `api BillingApi on |` or `api BillingApi on Billing |`
                if let Some((spec, _name, target, used_headers)) =
                    parse_ext_header_line(before, catalog)
                {
                    let trimmed = before.trim_end();
                    let trailing_ws = before.len() > trimmed.len();
                    let toks = scan_line_tokens(before);
                    // `api BillingApi on ` or `api BillingApi on Bil`
                    if let Some(on_pos) = toks.iter().position(|t| t.is_ident && t.text == "on") {
                        if on_pos == toks.len().saturating_sub(1) && trailing_ws {
                            return Some(ExtContext::AfterOn {
                                syntax: spec,
                                prefix: String::new(),
                            });
                        }
                        if on_pos + 1 == toks.len().saturating_sub(1) && !trailing_ws {
                            return Some(ExtContext::AfterOn {
                                syntax: spec,
                                prefix: toks[on_pos + 1].text.to_string(),
                            });
                        }
                    }
                    // Header modifier position (after target or name)
                    if (target.is_some() || spec.target.is_none()) && !spec.headers.is_empty() {
                        let prefix = if trailing_ws {
                            String::new()
                        } else {
                            toks.last()
                                .filter(|t| t.is_ident)
                                .map(|t| t.text.to_string())
                                .unwrap_or_default()
                        };
                        return Some(ExtContext::HeaderMod {
                            syntax: spec,
                            used_headers,
                            prefix,
                        });
                    }
                }
                return Some(ExtContext::TopLevel);
            }
            return None;
        }

        apply_extension_line(
            line,
            catalog,
            &mut brace_depth,
            &mut stack,
            &mut used_items_stack,
            &mut pending_header,
            &mut pending_clause,
        );
    }

    // Cursor sits on a synthetic empty line past `text.lines()` (or past EOF).
    if cursor_line >= lines.len()
        && let Some(frame) = stack.last()
    {
        let used = used_items_stack.last().cloned().unwrap_or_default();
        return Some(ExtContext::InsideBlock {
            frame: frame.clone(),
            line_before: String::new(),
            used_items: used,
        });
    }

    None
}

fn apply_extension_line<'a>(
    line: &'a str,
    catalog: &'a SyntaxCatalog,
    brace_depth: &mut usize,
    stack: &mut Vec<ActiveBlockFrame<'a>>,
    used_items_stack: &mut Vec<BTreeSet<String>>,
    pending_header: &mut Option<PendingSyntaxOpen<'a>>,
    pending_clause: &mut Option<PendingClauseOpen>,
) {
    let (opens, closes) = line_brace_delta(line);

    if *brace_depth == 0 {
        if let Some((spec, _name, target, _)) = parse_ext_header_line(line, catalog) {
            if opens > 0 {
                stack.push(ActiveBlockFrame {
                    syntax_kw: spec.keyword.clone(),
                    target,
                    block: &spec.body,
                    bindings: BTreeMap::new(),
                    brace_depth: *brace_depth + 1,
                });
                used_items_stack.push(BTreeSet::new());
                *pending_header = None;
            } else {
                *pending_header = Some(PendingSyntaxOpen { spec, target });
            }
            *pending_clause = None;
        } else if opens > 0
            && let Some(pending) = pending_header.take()
        {
            stack.push(ActiveBlockFrame {
                syntax_kw: pending.spec.keyword.clone(),
                target: pending.target,
                block: &pending.spec.body,
                bindings: BTreeMap::new(),
                brace_depth: *brace_depth + 1,
            });
            used_items_stack.push(BTreeSet::new());
        } else if !line_is_blank_or_comment(line) {
            *pending_header = None;
        }
    } else if let Some(top) = stack.last().cloned() {
        let toks = scan_line_tokens(line);
        if let Some(first) = toks.first() {
            if top.block.map.is_some() && first.is_ident {
                if let Some(used) = used_items_stack.last_mut() {
                    used.insert(first.text.to_string());
                }
                *pending_clause = None;
            } else if let Some(clause) = top.block.clauses.iter().find(|c| c.keyword == first.text)
            {
                let bindings = extract_clause_bindings(line, clause, top.block);
                // Track bound params (e.g. `bind id: ...`) for deduping Param(op) completions.
                if let Some(used) = used_items_stack.last_mut() {
                    for (k, v) in &bindings {
                        if clause.pattern.iter().any(|p| {
                            matches!(
                                p,
                                PatternItem::Slot {
                                    name,
                                    ty: SlotType::ParamOf(_),
                                    ..
                                } if name == k
                            )
                        }) {
                            used.insert(v.clone());
                        }
                    }
                }
                if let Some(block_name) = &clause.block
                    && catalog.block(block_name).is_some()
                {
                    let mut merged_bindings = top.bindings.clone();
                    merged_bindings.extend(bindings);
                    if opens > 0 {
                        if let Some(child_block) = catalog.block(block_name) {
                            stack.push(ActiveBlockFrame {
                                syntax_kw: top.syntax_kw.clone(),
                                target: top.target.clone(),
                                block: child_block,
                                bindings: merged_bindings,
                                brace_depth: *brace_depth + 1,
                            });
                            used_items_stack.push(BTreeSet::new());
                        }
                        *pending_clause = None;
                    } else {
                        *pending_clause = Some(PendingClauseOpen {
                            block_name: block_name.clone(),
                            bindings: merged_bindings,
                        });
                    }
                } else {
                    *pending_clause = None;
                }
            } else if opens > 0
                && let Some(pending) = pending_clause.take()
                && let Some(child_block) = catalog.block(&pending.block_name)
            {
                stack.push(ActiveBlockFrame {
                    syntax_kw: top.syntax_kw.clone(),
                    target: top.target.clone(),
                    block: child_block,
                    bindings: pending.bindings,
                    brace_depth: *brace_depth + 1,
                });
                used_items_stack.push(BTreeSet::new());
            } else if !line_is_blank_or_comment(line) {
                *pending_clause = None;
            }
        } else if opens > 0
            && let Some(pending) = pending_clause.take()
            && let Some(child_block) = catalog.block(&pending.block_name)
        {
            stack.push(ActiveBlockFrame {
                syntax_kw: top.syntax_kw.clone(),
                target: top.target.clone(),
                block: child_block,
                bindings: pending.bindings,
                brace_depth: *brace_depth + 1,
            });
            used_items_stack.push(BTreeSet::new());
        } else if !line_is_blank_or_comment(line) && opens == 0 {
            *pending_clause = None;
        }
    }

    *brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
    while let Some(top) = stack.last() {
        if *brace_depth < top.brace_depth {
            stack.pop();
            used_items_stack.pop();
        } else {
            break;
        }
    }
}

// ── Context-Aware Completions ────────────────────────────────

/// Return extension-aware completions for `text` at `position`, or `None` if
/// the cursor is not in an extension-governed context (except top-level head
/// keyword snippets which are appended cleanly).
pub(crate) fn completions_for_extensions(
    text: &str,
    position: Position,
    catalog: &SyntaxCatalog,
    is_schema_file: bool,
) -> Option<Vec<CompletionItem>> {
    if is_schema_file {
        return Some(completions_for_syntax_schema_file(text, position));
    }
    if catalog.is_empty() {
        return None;
    }

    let ctx = active_extension_context_at(
        text,
        position.line as usize,
        position.character as usize,
        catalog,
    )?;
    let symbols = index_all_symbols(text);

    match ctx {
        ExtContext::TopLevel => None, // Handled via `top_level_extension_completions` so built-in keywords stay intact.
        ExtContext::AfterOn { syntax, prefix } => {
            let kinds = syntax
                .target
                .as_ref()
                .map(|t| t.kinds.as_slice())
                .unwrap_or(&[]);
            let mut items = Vec::new();
            for sym in &symbols {
                if !symbol_matches_target_kinds(sym, kinds) {
                    continue;
                }
                if !sym.name.starts_with(&prefix) {
                    continue;
                }
                items.push(CompletionItem {
                    label: sym.name.clone(),
                    kind: Some(CompletionItemKind::STRUCT),
                    detail: Some(format!(
                        "{} (target for `{}`)",
                        sym.kind_label, syntax.keyword
                    )),
                    sort_text: Some(format!("0_{}", sym.name)),
                    ..CompletionItem::default()
                });
            }
            Some(items)
        }
        ExtContext::HeaderMod {
            syntax,
            used_headers,
            prefix,
        } => {
            let mut items = Vec::new();
            for h in &syntax.headers {
                if used_headers.contains(&h.keyword) || !h.keyword.starts_with(&prefix) {
                    continue;
                }
                let snippet = match h.ty {
                    SlotType::String => format!("{} \"${{1}}\"", h.keyword),
                    _ => format!("{} ${{1}}", h.keyword),
                };
                items.push(CompletionItem {
                    label: h.keyword.clone(),
                    kind: Some(CompletionItemKind::KEYWORD),
                    detail: Some(format!(
                        "header modifier on `{}` (<{}: {}>)",
                        syntax.keyword,
                        h.name,
                        slot_type_summary(&h.ty)
                    )),
                    insert_text: Some(snippet),
                    insert_text_format: Some(InsertTextFormat::SNIPPET),
                    sort_text: Some(format!("0_{}", h.keyword)),
                    ..CompletionItem::default()
                });
            }
            Some(items)
        }
        ExtContext::InsideBlock {
            frame,
            line_before,
            used_items,
        } => Some(complete_inside_extension_block(
            text,
            &frame,
            &line_before,
            &used_items,
            &symbols,
        )),
    }
}

/// Top-level extension keyword completions (`api`, `mcp`, ...) appended to
/// standard top-level Grapheme completions.
pub(crate) fn top_level_extension_completions(
    catalog: &SyntaxCatalog,
    prefix: &str,
) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    for spec in catalog.syntaxes().values() {
        if !spec.keyword.starts_with(prefix) {
            continue;
        }
        let target_part = match &spec.target {
            Some(t) if t.required => " on ${2:Target}".to_string(),
            _ => String::new(),
        };
        let snippet = format!("{} ${{1:Name}}{target_part} {{\n    $0\n}}", spec.keyword);
        let detail = match &spec.target {
            Some(t) => format!(
                "syntax extension (on {})",
                t.kinds
                    .iter()
                    .map(|k| k.as_str())
                    .collect::<Vec<_>>()
                    .join(" | ")
            ),
            None => "syntax extension".to_string(),
        };
        items.push(CompletionItem {
            label: spec.keyword.clone(),
            kind: Some(CompletionItemKind::KEYWORD),
            detail: Some(detail),
            insert_text: Some(snippet),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            sort_text: Some(format!("1_ext_{}", spec.keyword)),
            ..CompletionItem::default()
        });
    }
    items
}

fn complete_inside_extension_block(
    text: &str,
    frame: &ActiveBlockFrame<'_>,
    line_before: &str,
    used_items: &BTreeSet<String>,
    symbols: &[SymbolEntry],
) -> Vec<CompletionItem> {
    let trimmed = line_before.trim_start();
    let trailing_ws = line_before.ends_with(char::is_whitespace);
    let toks = scan_line_tokens(trimmed);

    // Case 1: Dedicated `map` block (e.g. `errors ClaimError { | }`)
    if let Some(map_spec) = &frame.block.map {
        let after_arrow = toks.iter().any(|t| t.text == "=>");
        if after_arrow {
            let prefix = if trailing_ws {
                ""
            } else {
                toks.last().map(|t| t.text).unwrap_or("")
            };
            return complete_for_slot_type(
                text,
                &map_spec.value_ty,
                frame,
                used_items,
                symbols,
                prefix,
                false,
            );
        }
        let prefix = if trailing_ws {
            ""
        } else {
            toks.last().map(|t| t.text).unwrap_or("")
        };
        return complete_for_slot_type(
            text,
            &map_spec.key_ty,
            frame,
            used_items,
            symbols,
            prefix,
            true,
        );
    }

    // Case 2: Start of line -> suggest valid clause keywords and prop names.
    if toks.is_empty() || (toks.len() == 1 && !trailing_ws) {
        let prefix = toks.first().map(|t| t.text).unwrap_or("");
        let mut items = Vec::new();
        for clause in &frame.block.clauses {
            if !clause.keyword.starts_with(prefix) {
                continue;
            }
            items.push(CompletionItem {
                label: clause.keyword.clone(),
                kind: Some(CompletionItemKind::KEYWORD),
                detail: Some(format_clause_signature(clause)),
                insert_text: Some(format!("{} ", clause.keyword)),
                sort_text: Some(format!("0_clause_{}", clause.keyword)),
                ..CompletionItem::default()
            });
        }
        for prop in &frame.block.props {
            if !prop.name.starts_with(prefix) {
                continue;
            }
            let snippet = match prop.ty {
                SlotType::String => format!("{}: \"${{1}}\"", prop.name),
                _ => format!("{}: ${{1}}", prop.name),
            };
            items.push(CompletionItem {
                label: prop.name.clone(),
                kind: Some(CompletionItemKind::PROPERTY),
                detail: Some(format!(
                    "property ({}{})",
                    slot_type_summary(&prop.ty),
                    if prop.optional { ", optional" } else { "" }
                )),
                insert_text: Some(snippet),
                insert_text_format: Some(InsertTextFormat::SNIPPET),
                sort_text: Some(format!("0_prop_{}", prop.name)),
                ..CompletionItem::default()
            });
        }
        return items;
    }

    // Case 3: Property value completion (`description: |`)
    if toks.len() >= 2
        && toks[1].text == ":"
        && let Some(prop) = frame.block.props.iter().find(|p| p.name == toks[0].text)
    {
        let prefix = if trailing_ws {
            ""
        } else {
            toks.last()
                .filter(|t| t.text != ":")
                .map(|t| t.text)
                .unwrap_or("")
        };
        return complete_for_slot_type(text, &prop.ty, frame, used_items, symbols, prefix, false);
    }

    // Case 4: Mid-clause positional slot/glue completion.
    let Some(clause) = frame
        .block
        .clauses
        .iter()
        .find(|c| c.keyword == toks[0].text)
    else {
        return Vec::new();
    };

    // Walk completed tokens after the clause keyword to find the active pattern item.
    // Tokens before the partial word at the cursor are `completed_toks`.
    let (completed_count, prefix) =
        if trailing_ws || toks.last().is_some_and(|t| t.text == ":" || t.text == ".") {
            (toks.len(), "")
        } else {
            (
                toks.len().saturating_sub(1),
                toks.last().map(|t| t.text).unwrap_or(""),
            )
        };

    let mut tidx = 1usize;
    let mut active_item: Option<&PatternItem> = None;

    for (item_idx, item) in clause.pattern.iter().enumerate() {
        if tidx >= completed_count {
            active_item = Some(item);
            break;
        }
        match item {
            PatternItem::Glue { token, .. } => {
                if toks[tidx].text == token {
                    tidx += 1;
                } else {
                    active_item = Some(item);
                    break;
                }
            }
            PatternItem::Slot { ty, optional, .. } => {
                if *optional && optional_slot_skipped(&toks, tidx, clause, item_idx, frame.block) {
                    continue;
                }
                tidx = consume_slot_tokens(&toks, tidx, ty, completed_count);
            }
        }
    }

    let Some(item) = active_item else {
        return Vec::new();
    };

    match item {
        PatternItem::Glue { token, .. } => {
            if token.starts_with(prefix) {
                vec![CompletionItem {
                    label: token.clone(),
                    kind: Some(CompletionItemKind::KEYWORD),
                    detail: Some(format!("clause glue in `{}`", clause.keyword)),
                    insert_text: Some(format!("{token} ")),
                    sort_text: Some(format!("0_glue_{token}")),
                    ..CompletionItem::default()
                }]
            } else {
                Vec::new()
            }
        }
        PatternItem::Slot { ty, .. } => {
            complete_for_slot_type(text, ty, frame, used_items, symbols, prefix, false)
        }
    }
}

fn complete_for_slot_type(
    text: &str,
    ty: &SlotType,
    frame: &ActiveBlockFrame<'_>,
    used_items: &BTreeSet<String>,
    symbols: &[SymbolEntry],
    prefix: &str,
    append_map_arrow: bool,
) -> Vec<CompletionItem> {
    match ty {
        SlotType::Bool => ["true", "false"]
            .into_iter()
            .filter(|v| v.starts_with(prefix))
            .map(|v| CompletionItem {
                label: v.to_string(),
                kind: Some(CompletionItemKind::KEYWORD),
                detail: Some("Bool".to_string()),
                ..CompletionItem::default()
            })
            .collect(),
        SlotType::Enum(variants) => variants
            .iter()
            .filter(|v| v.starts_with(prefix))
            .map(|v| CompletionItem {
                label: v.clone(),
                kind: Some(CompletionItemKind::ENUM_MEMBER),
                detail: Some(format!("enum ({})", variants.join(" | "))),
                sort_text: Some(format!("0_enum_{v}")),
                ..CompletionItem::default()
            })
            .collect(),
        SlotType::PrefixedEnum(branches) => branches
            .iter()
            .filter_map(|b| match b {
                PrefixedEnumBranch::Prefixed { prefix: p, tail } => {
                    let label = format!("{p}.");
                    if !label.starts_with(prefix) && !p.starts_with(prefix) {
                        return None;
                    }
                    Some(CompletionItem {
                        label: label.clone(),
                        kind: Some(CompletionItemKind::KEYWORD),
                        detail: Some(format!("{p}.<{tail}>")),
                        insert_text: Some(label),
                        sort_text: Some(format!("0_pre_{p}")),
                        ..CompletionItem::default()
                    })
                }
                PrefixedEnumBranch::Variant(v) => {
                    if !v.starts_with(prefix) {
                        return None;
                    }
                    Some(CompletionItem {
                        label: v.clone(),
                        kind: Some(CompletionItemKind::ENUM_MEMBER),
                        detail: Some("binding source".to_string()),
                        sort_text: Some(format!("0_var_{v}")),
                        ..CompletionItem::default()
                    })
                }
            })
            .collect(),
        SlotType::Symbol { kinds, scope } => {
            let mut items = Vec::new();
            for sym in symbols {
                if !symbol_matches_symbol_kinds(sym, kinds) {
                    continue;
                }
                if !sym.name.starts_with(prefix) {
                    continue;
                }
                if *scope == SymbolScope::Target
                    && let Some(target_name) = frame.target.as_deref()
                    && matches!(sym.kind_label, "query" | "mutation" | "task")
                    && !operation_is_bound_to_target(text, sym, target_name)
                {
                    continue;
                }
                let kind = match sym.kind_label {
                    "query" | "mutation" | "task" => CompletionItemKind::FUNCTION,
                    "enum" => CompletionItemKind::ENUM,
                    _ => CompletionItemKind::STRUCT,
                };
                items.push(CompletionItem {
                    label: sym.name.clone(),
                    kind: Some(kind),
                    detail: Some(sym.kind_label.to_string()),
                    sort_text: Some(format!("0_sym_{}", sym.name)),
                    ..CompletionItem::default()
                });
            }
            items
        }
        SlotType::ParamOf(op_slot) => {
            let Some(op_name) = frame.bindings.get(op_slot) else {
                return Vec::new();
            };
            let bare_op = op_name.rsplit("::").next().unwrap_or(op_name);
            extract_operation_params(text, bare_op)
                .into_iter()
                .filter(|(p, _)| !used_items.contains(p) && p.starts_with(prefix))
                .map(|(p, p_ty)| CompletionItem {
                    label: p.clone(),
                    kind: Some(CompletionItemKind::VARIABLE),
                    detail: Some(format!("param of `{bare_op}`: {p_ty}")),
                    sort_text: Some(format!("0_param_{p}")),
                    ..CompletionItem::default()
                })
                .collect()
        }
        SlotType::VariantOf(err_slot) => {
            let Some(err_name) = frame.bindings.get(err_slot) else {
                return Vec::new();
            };
            let bare_err = err_name.rsplit("::").next().unwrap_or(err_name);
            extract_type_variants(text, bare_err)
                .into_iter()
                .filter(|v| !used_items.contains(v) && v.starts_with(prefix))
                .map(|v| {
                    let insert = if append_map_arrow {
                        format!("{v} => ")
                    } else {
                        v.clone()
                    };
                    CompletionItem {
                        label: v.clone(),
                        kind: Some(CompletionItemKind::ENUM_MEMBER),
                        detail: Some(format!("variant of `{bare_err}`")),
                        insert_text: Some(insert),
                        sort_text: Some(format!("0_variant_{v}")),
                        ..CompletionItem::default()
                    }
                })
                .collect()
        }
        SlotType::Union(members) => {
            let mut out = Vec::new();
            for m in members {
                out.extend(complete_for_slot_type(
                    text,
                    m,
                    frame,
                    used_items,
                    symbols,
                    prefix,
                    append_map_arrow,
                ));
            }
            out
        }
        _ => Vec::new(),
    }
}

fn completions_for_syntax_schema_file(text: &str, position: Position) -> Vec<CompletionItem> {
    let mut brace_depth = 0usize;
    for (idx, line) in lsp_lines(text).into_iter().enumerate() {
        if idx == position.line as usize {
            break;
        }
        let (o, c) = line_brace_delta(line);
        brace_depth = brace_depth.saturating_add(o).saturating_sub(c);
    }
    if brace_depth == 0 {
        return ["syntax", "block", "const"]
            .into_iter()
            .map(|kw| CompletionItem {
                label: kw.to_string(),
                kind: Some(CompletionItemKind::KEYWORD),
                detail: Some("syntax.gr declaration".to_string()),
                ..CompletionItem::default()
            })
            .collect();
    }
    [
        "header",
        "clause",
        "prop",
        "map",
        "unique",
        "exhaustive",
        "required",
        "at_most_one",
        "verify with",
    ]
    .into_iter()
    .map(|kw| CompletionItem {
        label: kw.to_string(),
        kind: Some(CompletionItemKind::KEYWORD),
        detail: Some("syntax.gr member".to_string()),
        ..CompletionItem::default()
    })
    .collect()
}

// ── Dynamic Semantic Token Overrides ─────────────────────────

/// Precomputed `(line, start_col) -> (token_type, modifiers)` overrides inside
/// `syntax.gr` or active extension blocks in user `.gr` files.
pub(crate) struct ExtensionTokenOverrides {
    overrides: HashMap<(u32, u32), (u32, u32)>,
}

impl ExtensionTokenOverrides {
    pub(crate) fn empty() -> Self {
        Self {
            overrides: HashMap::new(),
        }
    }

    pub(crate) fn get(&self, line: u32, start_col: u32) -> Option<(u32, u32)> {
        self.overrides.get(&(line, start_col)).copied()
    }

    pub(crate) fn for_syntax_schema(text: &str) -> Self {
        let mut overrides = HashMap::new();
        for (line_idx, line) in lsp_lines(text).into_iter().enumerate() {
            let toks = scan_line_tokens(line);
            for (idx, tok) in toks.iter().enumerate() {
                if !tok.is_ident {
                    continue;
                }
                if idx == 1
                    && toks
                        .first()
                        .is_some_and(|t| t.is_ident && matches!(t.text, "syntax" | "block"))
                {
                    overrides.insert(
                        (line_idx as u32, tok.start as u32),
                        (EXT_TOK_TYPE, EXT_MOD_DECLARATION),
                    );
                    continue;
                }
                let ty = match tok.text {
                    "syntax" | "block" | "const" | "on" | "header" | "clause" | "prop" | "map"
                    | "unique" | "exhaustive" | "required" | "at_most_one" | "verify" | "with"
                    | "any" => Some((EXT_TOK_KEYWORD, 0)),
                    "String" | "Int" | "Float" | "Bool" | "Ident" | "Path" | "Call" | "Param"
                    | "Variant" | "Query" | "Mutation" | "Task" | "Store" | "Database"
                    | "Struct" | "Enum" | "Error" | "View" | "StateMachine" | "Module" => {
                        Some((EXT_TOK_TYPE, 0))
                    }
                    _ => None,
                };
                if let Some(val) = ty {
                    overrides.insert((line_idx as u32, tok.start as u32), val);
                }
            }
        }
        Self { overrides }
    }

    pub(crate) fn for_source(text: &str, catalog: &SyntaxCatalog) -> Self {
        if catalog.is_empty() {
            return Self::empty();
        }
        let mut overrides = HashMap::new();
        let mut brace_depth = 0usize;
        let mut stack: Vec<ActiveBlockFrame<'_>> = Vec::new();
        let mut pending_header: Option<PendingSyntaxOpen<'_>> = None;
        let mut pending_clause: Option<PendingClauseOpen> = None;

        for (line_idx, line) in lsp_lines(text).into_iter().enumerate() {
            let line_num = line_idx as u32;
            let (opens, closes) = line_brace_delta(line);
            let toks = scan_line_tokens(line);

            if brace_depth == 0 {
                if let Some((spec, _name, target, _)) = parse_ext_header_line(line, catalog) {
                    highlight_extension_header(&toks, spec, line_num, &mut overrides);
                    if opens > 0 {
                        stack.push(ActiveBlockFrame {
                            syntax_kw: spec.keyword.clone(),
                            target,
                            block: &spec.body,
                            bindings: BTreeMap::new(),
                            brace_depth: brace_depth + 1,
                        });
                        pending_header = None;
                    } else {
                        pending_header = Some(PendingSyntaxOpen { spec, target });
                    }
                    pending_clause = None;
                } else if opens > 0
                    && let Some(pending) = pending_header.take()
                {
                    stack.push(ActiveBlockFrame {
                        syntax_kw: pending.spec.keyword.clone(),
                        target: pending.target,
                        block: &pending.spec.body,
                        bindings: BTreeMap::new(),
                        brace_depth: brace_depth + 1,
                    });
                } else if !line_is_blank_or_comment(line) {
                    pending_header = None;
                }
            } else if let Some(top) = stack.last().cloned()
                && let Some(first) = toks.first()
            {
                if let Some(map_spec) = &top.block.map {
                    if first.is_ident {
                        classify_slot_tokens(&toks, 0, &map_spec.key_ty, line_num, &mut overrides);
                    }
                    if let Some(arrow_pos) = toks.iter().position(|t| t.text == "=>")
                        && arrow_pos + 1 < toks.len()
                    {
                        classify_slot_tokens(
                            &toks,
                            arrow_pos + 1,
                            &map_spec.value_ty,
                            line_num,
                            &mut overrides,
                        );
                    }
                    pending_clause = None;
                } else if toks.get(1).is_some_and(|t| t.text == ":")
                    && let Some(prop) = top.block.props.iter().find(|p| p.name == first.text)
                {
                    overrides.insert((line_num, first.start as u32), (EXT_TOK_PROPERTY, 0));
                    if toks.len() > 2 {
                        classify_slot_tokens(&toks, 2, &prop.ty, line_num, &mut overrides);
                    }
                    pending_clause = None;
                } else if let Some(clause) =
                    top.block.clauses.iter().find(|c| c.keyword == first.text)
                {
                    overrides.insert((line_num, first.start as u32), (EXT_TOK_KEYWORD, 0));
                    let mut tidx = 1usize;
                    for (item_idx, item) in clause.pattern.iter().enumerate() {
                        if tidx >= toks.len() || toks[tidx].text == "{" {
                            break;
                        }
                        match item {
                            PatternItem::Glue { token, .. } => {
                                if toks[tidx].text == token {
                                    if toks[tidx].is_ident {
                                        overrides.insert(
                                            (line_num, toks[tidx].start as u32),
                                            (EXT_TOK_KEYWORD, 0),
                                        );
                                    }
                                    tidx += 1;
                                }
                            }
                            PatternItem::Slot { ty, optional, .. } => {
                                if *optional
                                    && optional_slot_skipped(
                                        &toks, tidx, clause, item_idx, top.block,
                                    )
                                {
                                    continue;
                                }
                                tidx =
                                    classify_slot_tokens(&toks, tidx, ty, line_num, &mut overrides);
                            }
                        }
                    }

                    if let Some(block_name) = &clause.block
                        && catalog.block(block_name).is_some()
                    {
                        let mut merged = top.bindings.clone();
                        merged.extend(extract_clause_bindings(line, clause, top.block));
                        if opens > 0 {
                            if let Some(child_block) = catalog.block(block_name) {
                                stack.push(ActiveBlockFrame {
                                    syntax_kw: top.syntax_kw.clone(),
                                    target: top.target.clone(),
                                    block: child_block,
                                    bindings: merged,
                                    brace_depth: brace_depth + 1,
                                });
                            }
                            pending_clause = None;
                        } else {
                            pending_clause = Some(PendingClauseOpen {
                                block_name: block_name.clone(),
                                bindings: merged,
                            });
                        }
                    } else {
                        pending_clause = None;
                    }
                } else if opens > 0
                    && let Some(pending) = pending_clause.take()
                    && let Some(child_block) = catalog.block(&pending.block_name)
                {
                    stack.push(ActiveBlockFrame {
                        syntax_kw: top.syntax_kw.clone(),
                        target: top.target.clone(),
                        block: child_block,
                        bindings: pending.bindings,
                        brace_depth: brace_depth + 1,
                    });
                } else if !line_is_blank_or_comment(line) {
                    pending_clause = None;
                }
            } else if brace_depth > 0
                && opens > 0
                && let Some(top) = stack.last().cloned()
                && let Some(pending) = pending_clause.take()
                && let Some(child_block) = catalog.block(&pending.block_name)
            {
                stack.push(ActiveBlockFrame {
                    syntax_kw: top.syntax_kw.clone(),
                    target: top.target.clone(),
                    block: child_block,
                    bindings: pending.bindings,
                    brace_depth: brace_depth + 1,
                });
            } else if brace_depth > 0 && !line_is_blank_or_comment(line) && opens == 0 {
                pending_clause = None;
            }

            brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);
            while let Some(top) = stack.last() {
                if brace_depth < top.brace_depth {
                    stack.pop();
                } else {
                    break;
                }
            }
        }

        Self { overrides }
    }
}

fn highlight_extension_header(
    toks: &[LineToken<'_>],
    spec: &SyntaxSpec,
    line_num: u32,
    overrides: &mut HashMap<(u32, u32), (u32, u32)>,
) {
    if let Some(t0) = toks.first() {
        overrides.insert((line_num, t0.start as u32), (EXT_TOK_KEYWORD, 0));
    }
    if let Some(t1) = toks.get(1)
        && t1.is_ident
    {
        overrides.insert(
            (line_num, t1.start as u32),
            (EXT_TOK_TYPE, EXT_MOD_DECLARATION),
        );
    }
    let mut i = 2usize;
    if toks.get(i).is_some_and(|t| t.is_ident && t.text == "on") {
        overrides.insert((line_num, toks[i].start as u32), (EXT_TOK_KEYWORD, 0));
        if let Some(tgt) = toks.get(i + 1)
            && tgt.is_ident
        {
            overrides.insert((line_num, tgt.start as u32), (EXT_TOK_TYPE, 0));
            i += 2;
        } else {
            i += 1;
        }
    }
    while i < toks.len() {
        if toks[i].text == "{" {
            break;
        }
        if toks[i].is_ident && spec.headers.iter().any(|h| h.keyword == toks[i].text) {
            overrides.insert((line_num, toks[i].start as u32), (EXT_TOK_KEYWORD, 0));
            i += 2;
        } else {
            i += 1;
        }
    }
}

fn classify_slot_tokens(
    toks: &[LineToken<'_>],
    idx: usize,
    ty: &SlotType,
    line_num: u32,
    overrides: &mut HashMap<(u32, u32), (u32, u32)>,
) -> usize {
    let Some(tok) = toks.get(idx) else {
        return idx;
    };
    match ty {
        SlotType::Enum(_) => {
            if tok.is_ident {
                overrides.insert((line_num, tok.start as u32), (EXT_TOK_KEYWORD, 0));
            }
            idx + 1
        }
        SlotType::PrefixedEnum(_) => {
            if tok.is_ident {
                overrides.insert((line_num, tok.start as u32), (EXT_TOK_KEYWORD, 0));
            }
            if toks.get(idx + 1).is_some_and(|t| t.text == ".")
                && let Some(tail) = toks.get(idx + 2)
                && tail.is_ident
            {
                overrides.insert((line_num, tail.start as u32), (EXT_TOK_PROPERTY, 0));
                return idx + 3;
            }
            idx + 1
        }
        SlotType::Symbol { kinds, .. } => {
            if tok.is_ident {
                let is_op = kinds.iter().all(|k| k.is_operation());
                let kind_id = if is_op {
                    EXT_TOK_FUNCTION
                } else {
                    EXT_TOK_TYPE
                };
                overrides.insert((line_num, tok.start as u32), (kind_id, 0));
            }
            idx + 1
        }
        SlotType::ParamOf(_) => {
            if tok.is_ident {
                overrides.insert((line_num, tok.start as u32), (EXT_TOK_PARAMETER, 0));
            }
            idx + 1
        }
        SlotType::VariantOf(_) => {
            if tok.is_ident {
                overrides.insert((line_num, tok.start as u32), (EXT_TOK_ENUM_MEMBER, 0));
            }
            idx + 1
        }
        SlotType::Call => {
            if tok.is_ident {
                overrides.insert((line_num, tok.start as u32), (EXT_TOK_FUNCTION, 0));
            }
            let mut next = idx + 1;
            if toks.get(next).is_some_and(|t| t.text == "(") {
                let mut depth = 0usize;
                while next < toks.len() {
                    if toks[next].text == "(" {
                        depth += 1;
                    } else if toks[next].text == ")" {
                        depth = depth.saturating_sub(1);
                        next += 1;
                        if depth == 0 {
                            break;
                        }
                        continue;
                    }
                    next += 1;
                }
            }
            next
        }
        _ => idx + 1,
    }
}

// ── Hover & Go-to-Definition Inside Extension Blocks ─────────

/// Produce hover markdown for extension head keywords, clause keywords,
/// `Param(op)` parameters, and `Variant(err)` variants.
pub(crate) fn hover_for_extension(
    text: &str,
    position: Position,
    catalog: &SyntaxCatalog,
) -> Option<String> {
    if catalog.is_empty() {
        return None;
    }
    let line = lsp_line_at(text, position.line as usize)?;
    let col = utf16_col_to_byte_offset(line, position.character as usize);
    let word = symbol_at_position(line, col)?;

    // 1. Hovering on an extension head keyword (`api`, `mcp`, ...)
    if let Some(spec) = catalog.syntax(&word)
        && parse_ext_header_line(line, catalog).is_some()
    {
        let target_line = match &spec.target {
            Some(t) => format!(
                " on {}{}",
                t.kinds
                    .iter()
                    .map(|k| k.as_str())
                    .collect::<Vec<_>>()
                    .join(" | "),
                if t.required { "" } else { "?" }
            ),
            None => String::new(),
        };
        let clauses: Vec<String> = spec
            .body
            .clauses
            .iter()
            .map(|c| format!("- `{}`", format_clause_signature(c)))
            .collect();
        let mut md = format!("```grapheme\nsyntax {}{target_line}\n```", spec.keyword);
        if !clauses.is_empty() {
            md.push_str("\n\n**Clauses**\n");
            md.push_str(&clauses.join("\n"));
        }
        if let Some(v) = &spec.verify {
            md.push_str(&format!("\n\n**Verifier:** `{v}`"));
        }
        return Some(md);
    }

    // 2. Inside an active extension block
    let ExtContext::InsideBlock { frame, .. } = active_extension_context_at(
        text,
        position.line as usize,
        position.character as usize,
        catalog,
    )?
    else {
        return None;
    };

    // Clause keyword hover
    if let Some(clause) = frame.block.clauses.iter().find(|c| c.keyword == word) {
        return Some(format!(
            "```grapheme\n{}\n```\nClause in `{}` extension.",
            format_clause_signature(clause),
            frame.syntax_kw
        ));
    }

    // Param(op) hover (e.g. `id` in `bind id: path.id`)
    for clause in &frame.block.clauses {
        if scan_line_tokens(line)
            .first()
            .is_some_and(|t| t.text == clause.keyword)
        {
            for item in &clause.pattern {
                if let PatternItem::Slot {
                    ty: SlotType::ParamOf(op_slot),
                    ..
                } = item
                    && let Some(op_name) = frame.bindings.get(op_slot)
                {
                    let bare_op = op_name.rsplit("::").next().unwrap_or(op_name);
                    if let Some((pname, pty)) = extract_operation_params(text, bare_op)
                        .into_iter()
                        .find(|(p, _)| p == &word)
                    {
                        return Some(format!(
                            "```grapheme\n(param) {pname}: {pty}\n```\nParameter of `{bare_op}`."
                        ));
                    }
                }
            }
        }
    }

    // Variant(err) hover (e.g. `NotFound` in `errors ClaimError { NotFound => 404 }`)
    if let Some(map_spec) = &frame.block.map
        && let SlotType::VariantOf(err_slot) = &map_spec.key_ty
        && let Some(err_name) = frame.bindings.get(err_slot)
    {
        let bare_err = err_name.rsplit("::").next().unwrap_or(err_name);
        if extract_type_variants(text, bare_err).contains(&word) {
            return Some(format!(
                "```grapheme\n(variant) {bare_err}::{word}\n```\nVariant of `{bare_err}`."
            ));
        }
    }

    None
}

/// Go-to-definition for `Param(op)` and `Variant(err)` inside extension blocks.
pub(crate) fn goto_definition_for_extension(
    uri: &Url,
    text: &str,
    position: Position,
    catalog: &SyntaxCatalog,
) -> Option<Location> {
    if catalog.is_empty() {
        return None;
    }
    let line = lsp_line_at(text, position.line as usize)?;
    let col = utf16_col_to_byte_offset(line, position.character as usize);
    let word = symbol_at_position(line, col)?;

    let ExtContext::InsideBlock { frame, .. } = active_extension_context_at(
        text,
        position.line as usize,
        position.character as usize,
        catalog,
    )?
    else {
        return None;
    };

    // 1. Param(op) -> jump to parameter declaration on `query/mutation/task <op>(...)`
    let first_tok = scan_line_tokens(line).first().map(|t| t.text.to_string());
    if let Some(first) = first_tok
        && let Some(clause) = frame.block.clauses.iter().find(|c| c.keyword == first)
    {
        for item in &clause.pattern {
            if let PatternItem::Slot {
                ty: SlotType::ParamOf(op_slot),
                ..
            } = item
                && let Some(op_name) = frame.bindings.get(op_slot)
            {
                let bare_op = op_name.rsplit("::").next().unwrap_or(op_name);
                if let Some(range) = find_operation_param_range(text, bare_op, &word) {
                    return Some(Location {
                        uri: uri.clone(),
                        range,
                    });
                }
            }
        }
    }

    // 2. Variant(err) -> jump to variant declaration inside `enum <err> { ... }`
    if let Some(map_spec) = &frame.block.map
        && let SlotType::VariantOf(err_slot) = &map_spec.key_ty
        && let Some(err_name) = frame.bindings.get(err_slot)
    {
        let bare_err = err_name.rsplit("::").next().unwrap_or(err_name);
        if let Some(range) = find_enum_variant_range(text, bare_err, &word) {
            return Some(Location {
                uri: uri.clone(),
                range,
            });
        }
    }

    None
}

// ── Source Inspection Helpers ────────────────────────────────

fn symbol_matches_target_kinds(sym: &SymbolEntry, kinds: &[SyntaxTargetKind]) -> bool {
    kinds.iter().any(|k| match k {
        SyntaxTargetKind::Store => sym.kind_label == "state",
        SyntaxTargetKind::Database => sym.kind_label == "database",
        SyntaxTargetKind::Struct => sym.kind_label == "struct",
        SyntaxTargetKind::Enum => sym.kind_label == "enum",
        SyntaxTargetKind::Error => sym.kind_label == "error",
        SyntaxTargetKind::StateMachine => sym.kind_label == "state_machine",
        SyntaxTargetKind::View => sym.kind_label == "view",
        SyntaxTargetKind::Module => false,
    })
}

fn symbol_matches_symbol_kinds(sym: &SymbolEntry, kinds: &[SyntaxSymbolKind]) -> bool {
    kinds.iter().any(|k| match k {
        SyntaxSymbolKind::Query => sym.kind_label == "query",
        SyntaxSymbolKind::Mutation => sym.kind_label == "mutation",
        SyntaxSymbolKind::Task => sym.kind_label == "task",
        SyntaxSymbolKind::Struct => sym.kind_label == "struct",
        SyntaxSymbolKind::Enum => sym.kind_label == "enum",
        SyntaxSymbolKind::Error => sym.kind_label == "error",
        SyntaxSymbolKind::Store => sym.kind_label == "state",
        SyntaxSymbolKind::Database => sym.kind_label == "database",
        SyntaxSymbolKind::View => sym.kind_label == "view",
        SyntaxSymbolKind::StateMachine => sym.kind_label == "state_machine",
    })
}

fn operation_is_bound_to_target(text: &str, sym: &SymbolEntry, target: &str) -> bool {
    let bare_target = target.rsplit("::").next().unwrap_or(target);
    let Some(line) = line_at(text, sym.line as usize) else {
        return false;
    };
    let toks = scan_line_tokens(line);
    toks.windows(2).any(|w| {
        w[0].is_ident && w[0].text == "on" && w[1].text.rsplit("::").next() == Some(bare_target)
    })
}

fn extract_operation_params(text: &str, op_name: &str) -> Vec<(String, String)> {
    let Some(sym) = index_all_symbols(text)
        .into_iter()
        .find(|s| s.name == op_name && matches!(s.kind_label, "query" | "mutation" | "task"))
    else {
        return Vec::new();
    };
    let Some(line) = line_at(text, sym.line as usize) else {
        return Vec::new();
    };
    let Some(open) = line.find('(') else {
        return Vec::new();
    };
    let Some(close_rel) = line[open + 1..].find(')') else {
        return Vec::new();
    };
    let params_slice = &line[open + 1..open + 1 + close_rel];
    let mut out = Vec::new();
    for raw_param in params_slice.split(',') {
        let trimmed = raw_param.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((lhs, rhs)) = trimmed.split_once(':') {
            let name = lhs
                .trim()
                .trim_start_matches("mut ")
                .trim_start_matches('$')
                .trim()
                .to_string();
            let ty = rhs.split('=').next().unwrap_or(rhs).trim().to_string();
            if !name.is_empty() {
                out.push((name, ty));
            }
        }
    }
    out
}

fn find_operation_param_range(text: &str, op_name: &str, param_name: &str) -> Option<Range> {
    let sym = index_all_symbols(text)
        .into_iter()
        .find(|s| s.name == op_name && matches!(s.kind_label, "query" | "mutation" | "task"))?;
    let line = line_at(text, sym.line as usize)?;
    let open = line.find('(')?;
    let close = open + 1 + line[open + 1..].find(')')?;
    let segment = &line[open + 1..close];
    let mut offset = open + 1;
    for part in segment.split(',') {
        if let Some((lhs, _)) = part.split_once(':') {
            let trimmed = lhs
                .trim()
                .trim_start_matches("mut ")
                .trim_start_matches('$')
                .trim();
            if trimmed == param_name
                && let Some(pos) = part.find(param_name)
            {
                let start_byte = offset + pos;
                return Some(range_on_line(
                    text,
                    sym.line,
                    start_byte,
                    start_byte + param_name.len(),
                ));
            }
        }
        offset += part.len() + 1;
    }
    None
}

fn extract_error_fields(text: &str, type_name: &str) -> Vec<String> {
    let Some(sym) = index_all_symbols(text)
        .into_iter()
        .find(|s| s.name == type_name && s.kind_label == "error")
    else {
        return Vec::new();
    };
    let mut fields = Vec::new();
    let mut brace_depth = 0usize;
    let mut started = false;
    for line in lsp_lines(text).into_iter().skip(sym.line as usize) {
        let (o, c) = line_brace_delta(line);
        if started {
            let toks = scan_line_tokens(line);
            for (i, tok) in toks.iter().enumerate() {
                if tok.is_ident
                    && tok.text != "message"
                    && toks.get(i + 1).is_some_and(|t| t.text == ":")
                    && !fields.iter().any(|f| f == tok.text)
                {
                    fields.push(tok.text.to_string());
                }
            }
        }
        brace_depth = brace_depth.saturating_add(o).saturating_sub(c);
        if o > 0 {
            started = true;
        }
        if started && brace_depth == 0 {
            break;
        }
    }
    fields
}

fn extract_type_variants(text: &str, type_name: &str) -> Vec<String> {
    for (ename, variants) in extract_all_enums(text) {
        if ename == type_name {
            return variants;
        }
    }
    extract_error_fields(text, type_name)
}

fn find_enum_variant_range(text: &str, type_name: &str, variant: &str) -> Option<Range> {
    let sym = index_all_symbols(text)
        .into_iter()
        .find(|s| s.name == type_name && matches!(s.kind_label, "enum" | "error"))?;
    let mut brace_depth = 0usize;
    let mut started = false;
    for (idx, line) in lsp_lines(text)
        .into_iter()
        .enumerate()
        .skip(sym.line as usize)
    {
        let (o, c) = line_brace_delta(line);
        if started {
            for tok in scan_line_tokens(line) {
                if tok.is_ident && tok.text == variant {
                    return Some(range_on_line(text, idx as u32, tok.start, tok.end));
                }
            }
        }
        brace_depth = brace_depth.saturating_add(o).saturating_sub(c);
        if o > 0 {
            started = true;
        }
        if started && brace_depth == 0 {
            break;
        }
    }
    None
}

fn format_clause_signature(clause: &ClauseSpec) -> String {
    let mut parts = vec![clause.keyword.clone()];
    for item in &clause.pattern {
        match item {
            PatternItem::Glue { token, .. } => parts.push(token.clone()),
            PatternItem::Slot {
                name, ty, optional, ..
            } => {
                let opt = if *optional { "?" } else { "" };
                parts.push(format!("<{name}: {}>{opt}", slot_type_summary(ty)));
            }
        }
    }
    if let Some(block) = &clause.block {
        let opt = if clause.block_optional { "?" } else { "" };
        parts.push(format!("{{ /* {block} */ }}{opt}"));
    }
    parts.join(" ")
}

fn slot_type_summary(ty: &SlotType) -> String {
    match ty {
        SlotType::String => "String".to_string(),
        SlotType::Int => "Int".to_string(),
        SlotType::IntRange { min, max } => format!("Int({min}..={max})"),
        SlotType::Float => "Float".to_string(),
        SlotType::Bool => "Bool".to_string(),
        SlotType::Ident => "Ident".to_string(),
        SlotType::Path => "Path".to_string(),
        SlotType::Call => "Call".to_string(),
        SlotType::Enum(vs) => vs.join(" | "),
        SlotType::PrefixedEnum(bs) => bs
            .iter()
            .map(|b| match b {
                PrefixedEnumBranch::Variant(v) => v.clone(),
                PrefixedEnumBranch::Prefixed { prefix, tail } => format!("{prefix}.<{tail}>"),
            })
            .collect::<Vec<_>>()
            .join(" | "),
        SlotType::Symbol { kinds, scope } => {
            let base = kinds
                .iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(" | ");
            if *scope == SymbolScope::Any {
                format!("any {base}")
            } else {
                base
            }
        }
        SlotType::ParamOf(s) => format!("Param({s})"),
        SlotType::VariantOf(s) => format!("Variant({s})"),
        SlotType::Union(ms) => ms
            .iter()
            .map(slot_type_summary)
            .collect::<Vec<_>>()
            .join(" | "),
    }
}

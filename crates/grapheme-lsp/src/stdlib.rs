//! RFC-0019 `std::` stdlib helpers for `grapheme-lsp`.
//!
//! Resolves reserved `"std::<module>"` imports against the compiler's embedded
//! library sources. User files never shadow this prefix. Go-to-definition
//! prefers a workspace `stdlib/<module>.gr` when that file exists, and otherwise
//! materializes the embedded source into a cached temp file so editors can open
//! it as a normal `file://` document. A virtual `grapheme-stdlib:` URI is kept
//! only as a fallback if that write fails.

use std::path::PathBuf;

use tower_lsp::lsp_types::Url;

/// Virtual URI scheme used when the workspace has no on-disk `stdlib/` copy.
pub(crate) const VIRTUAL_SCHEME: &str = "grapheme-stdlib";

/// Concise descriptions for the 12 embedded RFC-0019 modules.
const MODULE_DESCRIPTIONS: &[(&str, &str)] = &[
    (
        "strings",
        "ASCII string helpers (`StartsWith`, `Split`, `Join`, `Trim`, ...)",
    ),
    (
        "lists",
        "Typed list helpers (`First`, `Take`, `Unique`, ...)",
    ),
    ("maps", "Typed map helpers (`GetOr`, `Merge`, `Entry`, ...)"),
    ("encode", "Hex and Base64 encode/decode helpers"),
    ("url", "URL encode, decode, parse, and query-string helpers"),
    ("json", "JSON `Parse` / `Stringify` over `JsonValue`"),
    (
        "http",
        "Typed HTTP wrappers (`Get`, `Post`, `HttpResponse`)",
    ),
    (
        "io",
        "Typed file IO wrappers (`ReadText`, `WriteText`, `Exists`)",
    ),
    ("sql", "Typed SQL wrappers (`Query`, `Exec`)"),
    ("csv", "CSV parse and stringify helpers"),
    ("yaml", "YAML `Parse` / `Stringify` over `YamlValue`"),
    ("html", "HTML `Escape`, `Unescape`, `Select`, and `ToMd`"),
];

/// Embedded `(name, source)` pairs shipped with the compiler.
pub(crate) fn embedded_modules() -> Vec<(&'static str, &'static str)> {
    grapheme_compiler::embedded_stdlib_modules()
}

/// Module names such as `strings`, `lists`, `json`.
pub(crate) fn module_names() -> Vec<&'static str> {
    embedded_modules()
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// Import specifiers such as `std::strings`.
pub(crate) fn import_specifiers() -> Vec<String> {
    module_names()
        .into_iter()
        .map(|name| format!("std::{name}"))
        .collect()
}

pub(crate) fn module_description(name: &str) -> &'static str {
    MODULE_DESCRIPTIONS
        .iter()
        .find(|(module, _)| *module == name)
        .map(|(_, desc)| *desc)
        .unwrap_or("RFC-0019 Grapheme standard library module")
}

pub(crate) fn is_stdlib_import(path: &str) -> bool {
    grapheme_compiler::is_stdlib_import_path(path)
}

/// Embedded source for a valid `"std::<module>"` specifier.
pub(crate) fn embedded_source(specifier: &str) -> Option<String> {
    grapheme_compiler::resolve_stdlib_module(specifier)
        .ok()
        .map(|module| module.source)
}

/// Module name from a valid `"std::<module>"` specifier.
pub(crate) fn module_name(specifier: &str) -> Option<String> {
    let rest = specifier.strip_prefix("std::")?;
    if rest.is_empty() || rest.contains('/') || rest.contains("::") || rest.contains('.') {
        return None;
    }
    if embedded_source(specifier).is_some() {
        Some(rest.to_string())
    } else {
        None
    }
}

/// Closest embedded module name for an unknown `std::` specifier.
pub(crate) fn did_you_mean_module(specifier: &str) -> Option<String> {
    let needle = specifier.strip_prefix("std::").unwrap_or(specifier);
    if needle.is_empty() {
        return None;
    }
    crate::diagnostics::best_fuzzy_match(needle, module_names().into_iter())
        .map(|name| format!("std::{name}"))
}

/// Locate a workspace `stdlib/<name>.gr` for go-to-definition, if present.
pub(crate) fn workspace_stdlib_file(
    name: &str,
    current_uri: &Url,
    workspace_roots: &[PathBuf],
) -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(current) = current_uri.to_file_path() {
        if let Some(project) = grapheme_compiler::find_project_root(&current) {
            roots.push(project);
        }
        if let Some(parent) = current.parent() {
            roots.push(parent.to_path_buf());
        }
    }
    roots.extend(workspace_roots.iter().cloned());

    for root in roots {
        let candidate = root.join("stdlib").join(format!("{name}.gr"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Definition URI for a `std::` module: workspace file when present, else a
/// cached read-only copy of the embedded source, else a virtual URI.
pub(crate) fn definition_uri(
    specifier: &str,
    current_uri: &Url,
    workspace_roots: &[PathBuf],
) -> Option<Url> {
    let name = module_name(specifier)?;
    if let Some(path) = workspace_stdlib_file(&name, current_uri, workspace_roots) {
        let canonical = std::fs::canonicalize(&path).unwrap_or(path);
        return Url::from_file_path(canonical).ok();
    }
    if let Some(source) = embedded_source(specifier)
        && let Some(path) = materialize_cached_stdlib(&name, &source)
        && let Ok(uri) = Url::from_file_path(&path)
    {
        return Some(uri);
    }
    Url::parse(&format!("{VIRTUAL_SCHEME}:/{name}.gr")).ok()
}

/// Write the embedded module to a versioned temp cache and return its path.
pub(crate) fn materialize_cached_stdlib(name: &str, source: &str) -> Option<PathBuf> {
    let dir = std::env::temp_dir()
        .join("grapheme-stdlib")
        .join(env!("CARGO_PKG_VERSION"));
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("{name}.gr"));
    let needs_write = match std::fs::read_to_string(&path) {
        Ok(existing) => existing != source,
        Err(_) => true,
    };
    if needs_write {
        if path.exists() {
            make_cached_stdlib_writable(&path)?;
        }
        std::fs::write(&path, source).ok()?;
    }
    if let Ok(metadata) = std::fs::metadata(&path) {
        let mut perms = metadata.permissions();
        if !perms.readonly() {
            perms.set_readonly(true);
            let _ = std::fs::set_permissions(&path, perms);
        }
    }
    Some(path)
}

fn make_cached_stdlib_writable(path: &std::path::Path) -> Option<()> {
    let mut perms = std::fs::metadata(path).ok()?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(perms.mode() | 0o200);
    }
    #[cfg(not(unix))]
    {
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
    }
    std::fs::set_permissions(path, perms).ok()
}

/// Read import source, always serving `std::` from the embedded library.
pub(crate) fn read_import_source(import_path: &str) -> Option<String> {
    if is_stdlib_import(import_path) {
        return embedded_source(import_path);
    }
    None
}

/// Hover markdown for a `"std::<module>"` import path.
pub(crate) fn module_hover_markdown(specifier: &str) -> Option<String> {
    let name = module_name(specifier)?;
    let source = embedded_source(specifier)?;
    let mut md = format!(
        "**`{specifier}`**\n\n{}\n\nEmbedded RFC-0019 standard library module.",
        module_description(&name)
    );
    let docs = leading_doc_comment(&source);
    if !docs.is_empty() {
        md.push_str("\n\n");
        md.push_str(&docs);
    }
    Some(md)
}

pub(crate) fn leading_doc_comment(source: &str) -> String {
    let mut lines = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if lines.is_empty() {
                continue;
            }
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("//") {
            lines.push(rest.trim().to_string());
        } else {
            break;
        }
    }
    lines.join("\n")
}

/// Preceding `//` comments immediately above `line` (0-based).
pub(crate) fn doc_comment_above(text: &str, line: u32) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut idx = line as usize;
    let mut collected = Vec::new();
    while idx > 0 {
        idx -= 1;
        let trimmed = lines.get(idx).map(|l| l.trim()).unwrap_or("");
        if trimmed.is_empty() {
            if collected.is_empty() {
                continue;
            }
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("//") {
            collected.push(rest.trim().to_string());
        } else {
            break;
        }
    }
    collected.reverse();
    collected.join("\n")
}

/// Strip a trailing generic parameter list: `First<T>` -> `First`.
pub(crate) fn bare_symbol_name(raw: &str) -> &str {
    raw.split('<').next().unwrap_or(raw).trim()
}

//! Cargo/Roslyn-grade diagnostic formatting, fuzzy suggestions, and quick-fix code actions.

use std::collections::{BTreeSet, HashMap};

use grapheme_signatures::op_specs;
use tower_lsp::lsp_types::*;

use crate::{index_all_symbols, is_ident_char, line_at, line_len};

/// Expand a compiler `SourceSpan` into a clean LSP `Range`.
/// If the compiler only gave a single-character point span, expand it to cover
/// the entire token at that position (just like rust-analyzer / Roslyn).
pub(crate) fn token_range_for_span(
    text: &str,
    span: Option<grapheme_compiler::SourceSpan>,
    fallback: Range,
) -> Range {
    let Some(span) = span else {
        return fallback;
    };
    let line = span.line.saturating_sub(1);
    let col = span.column.saturating_sub(1);
    let Some(line_text) = line_at(text, line as usize) else {
        return fallback;
    };

    if span.end_line > span.line || span.end_column > span.column {
        let end_line = span.end_line.saturating_sub(1);
        let end_col = span.end_column.saturating_sub(1);
        return Range::new(Position::new(line, col), Position::new(end_line, end_col));
    }

    let bytes = line_text.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return Range::new(Position::new(line, 0), Position::new(line, 0));
    }
    let idx = (col as usize).min(len.saturating_sub(1));

    // If pointing at `$ident`, `ident`, or a number, underline the full token.
    if bytes[idx] == b'$' || is_ident_char(bytes[idx]) {
        let mut start = idx;
        while start > 0 && is_ident_char(bytes[start - 1]) {
            start -= 1;
        }
        if start > 0 && bytes[start - 1] == b'$' {
            start -= 1;
        }
        let mut end = idx + 1;
        while end < len && is_ident_char(bytes[end]) {
            end += 1;
        }
        return Range::new(
            Position::new(line, start as u32),
            Position::new(line, end as u32),
        );
    }

    // If pointing at a string literal quote, highlight to closing quote on same line.
    if bytes[idx] == b'"' {
        let mut end = idx + 1;
        while end < len {
            if bytes[end] == b'\\' {
                end = (end + 2).min(len);
                continue;
            }
            if bytes[end] == b'"' {
                end += 1;
                break;
            }
            end += 1;
        }
        return Range::new(
            Position::new(line, idx as u32),
            Position::new(line, end as u32),
        );
    }

    // Otherwise highlight the non-whitespace token or up to end of line.
    let mut end = idx + 1;
    while end < len && !bytes[end].is_ascii_whitespace() {
        end += 1;
    }
    Range::new(
        Position::new(line, idx as u32),
        Position::new(
            line,
            (end as u32).max(idx as u32 + 1).min(line_len(line_text)),
        ),
    )
}

/// Convert raw compiler diagnostics (including Pest parse errors) into concise,
/// human-readable editor diagnostics with actionable `help:` hints.
pub(crate) fn format_compiler_diagnostic(
    text: &str,
    diag: &grapheme_compiler::Diagnostic,
    fallback_range: Range,
) -> Diagnostic {
    let range = token_range_for_span(text, diag.span, fallback_range);
    let (message, code) = if diag.kind == "parse" {
        (humanize_parse_error(&diag.message), "grapheme/parse")
    } else {
        enrich_type_error(text, &diag.message)
    };

    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::ERROR),
        code: Some(NumberOrString::String(code.to_string())),
        code_description: None,
        source: Some("grapheme".to_string()),
        message,
        related_information: None,
        tags: None,
        data: None,
    }
}

/// Strip noisy multi-line Pest ASCII art and translate internal grammar rule names
/// into plain English expectations.
pub(crate) fn humanize_parse_error(raw: &str) -> String {
    // Preserve imported-module prefix when present: `in imported module './foo.gr': ...`
    let (prefix, body) = if let Some((head, rest)) = raw.split_once(": parse error:") {
        (format!("{head}: "), rest.trim())
    } else {
        (String::new(), raw.trim())
    };

    // Extract the `= expected ...` or `= unexpected ...` line from Pest's pretty error.
    if let Some(eq_line) = body.lines().find(|l| l.trim_start().starts_with("= ")) {
        let detail = eq_line.trim_start().trim_start_matches("= ").trim();
        let friendly = translate_pest_rules(detail);
        return format!("{prefix}syntax error: {friendly}");
    }

    // Fallback: keep first meaningful line without Pest box-drawing clutter.
    let cleaned = body
        .lines()
        .find(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with("-->") && !t.starts_with('|') && !t.starts_with('^')
        })
        .unwrap_or(body)
        .trim();
    format!("{prefix}{cleaned}")
}

fn translate_pest_rules(detail: &str) -> String {
    let replacements = [
        ("executable_signature", "`on <Type> -> <Type>` signature"),
        ("import_decl", "`import` declaration"),
        (
            "definition",
            "top-level definition (`query`, `mutation`, `state`, `struct`, `enum`, `test`, `proof`, ...)",
        ),
        (
            "proof_clause",
            "proof clause (`pure`, `terminates`, `invariant`, `requires`, `ensures`, `forbids`, ...)",
        ),
        ("proof_expr", "proof expression"),
        (
            "test_stmt",
            "test statement (`mock`, `deny`, `given`, `let`, `run`, `assert`, `forall`, `fuzz`)",
        ),
        ("test_expr", "test expression"),
        (
            "test_forall_domain",
            "domain (`Int in a..b`, `Bool`, enum, or `[values]`)",
        ),
        ("stmt_expr", "expression"),
        ("stmt_list", "statement"),
        ("pipe_step", "`|>` pipeline step"),
        ("pipeline", "pipeline step"),
        ("directive", "`@directive`"),
        ("kw_throws", "`throws`"),
        ("kw_on", "`on`"),
        ("kw_from", "`from`"),
        ("kw_in", "`in`"),
        ("kw_then", "`then`"),
        ("kw_else", "`else`"),
        ("kw_return", "`return`"),
        ("kw_assert", "`assert`"),
        ("kw_run", "`run`"),
        ("kw_steps", "`steps`"),
        ("qualified_ident", "identifier"),
        ("ident", "identifier"),
        ("string_lit", "string literal"),
        ("int_lit", "integer"),
        ("float_lit", "number"),
        ("bool_lit", "`true` or `false`"),
        ("variable", "`$variable`"),
        ("EOI", "end of file"),
    ];
    let mut out = detail.to_string();
    for (rule, human) in replacements {
        out = replace_whole_word(&out, rule, human);
    }
    out
}

fn replace_whole_word(input: &str, needle: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let nlen = needle.len();
    let mut i = 0;
    while i < bytes.len() {
        if input[i..].starts_with(needle) {
            let before_ok = i == 0 || !is_ident_char(bytes[i - 1]);
            let after_ok = i + nlen == bytes.len() || !is_ident_char(bytes[i + nlen]);
            if before_ok && after_ok {
                out.push_str(replacement);
                i += nlen;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Enrich compiler type/resolution errors with Cargo-style `help:` hints and
/// Levenshtein "did you mean ...?" suggestions.
fn enrich_type_error(text: &str, raw: &str) -> (String, &'static str) {
    let msg = raw.trim();

    // 0. Unknown / invalid RFC-0019 `std::` library imports.
    if let Some(specifier) = extract_quoted_after_any(
        msg,
        &[
            "unknown stdlib module '",
            "invalid stdlib import '",
            "cannot resolve import '",
        ],
    ) && specifier.starts_with("std::")
    {
        if specifier == "std::" || specifier == "std" {
            return (
                format!(
                    "{msg}\nhelp: import a library module such as `std::strings`, `std::lists`, or `std::json`."
                ),
                "grapheme/unknown-stdlib-module",
            );
        }
        if let Some(best) = crate::stdlib::did_you_mean_module(specifier) {
            return (
                format!("{msg}\nhelp: did you mean `{best}`?"),
                "grapheme/unknown-stdlib-module",
            );
        }
        let known = crate::stdlib::import_specifiers().join("`, `");
        return (
            format!("{msg}\nhelp: known library modules are `{known}`."),
            "grapheme/unknown-stdlib-module",
        );
    }

    // 1. Dollar vs bare parameter guidance.
    if msg.contains("dollar_param") {
        return (
            format!(
                "{msg}\nhelp: statement bodies use bare parameter names (`n: Int`) and read them as `n` (no `$`)."
            ),
            "grapheme/dollar_param",
        );
    }
    if msg.contains("bare_param") {
        return (
            format!(
                "{msg}\nhelp: pipeline bodies declare `$x: Type` (or add a statement like `let` / `if` / `return` to use statement-body syntax)."
            ),
            "grapheme/bare_param",
        );
    }

    // 2. Unimported stdlib module: e.g. `module 'http' is not imported` or `unknown module 'http'`
    if let Some(mod_name) = extract_quoted_after_any(
        msg,
        &[
            "module '",
            "unimported module '",
            "unknown module '",
            "namespace '",
        ],
    ) {
        let known_modules: BTreeSet<&str> = op_specs().iter().map(|s| s.module).collect();
        if known_modules.contains(mod_name) {
            return (
                format!(
                    "{msg}\nhelp: add `import {mod_name} from \"grapheme/{mod_name}\"` at the top of the file."
                ),
                "grapheme/missing-import",
            );
        }
        if let Some(best) = best_fuzzy_match(mod_name, known_modules.iter().copied()) {
            return (
                format!(
                    "{msg}\nhelp: did you mean module `{best}`? (`import {best} from \"grapheme/{best}\"`)"
                ),
                "grapheme/unknown-module",
            );
        }
    }

    // 3. Unknown op on a module: e.g. `unknown op 'http.gett'` or `op 'gett' not found in module 'http'`
    if let Some(full_op) = extract_quoted_after_any(msg, &["unknown op '", "unknown operation '"])
        && let Some((module, bad_op)) = full_op.split_once('.')
    {
        let candidates: Vec<&str> = op_specs()
            .iter()
            .filter(|s| s.module == module)
            .map(|s| s.op)
            .collect();
        if let Some(best) = best_fuzzy_match(bad_op, candidates.into_iter()) {
            return (
                format!("{msg}\nhelp: did you mean `{module}.{best}`?"),
                "grapheme/unknown-op",
            );
        }
    }

    // 4. Unknown symbol / type / target: fuzzy match against file definitions + built-in types.
    if let Some(sym) = extract_quoted_after_any(
        msg,
        &[
            "unknown type '",
            "unknown target '",
            "unknown identifier '",
            "undefined '",
            "not found: '",
            "proof target '",
        ],
    ) {
        let file_syms = index_all_symbols(text);
        let mut pool: Vec<&str> = vec![
            "Int",
            "Float",
            "String",
            "Bool",
            "Any",
            "Object",
            "Json",
            "JsonValue",
        ];
        for s in &file_syms {
            pool.push(s.name.as_str());
        }
        if let Some(best) = best_fuzzy_match(sym, pool.into_iter()) {
            return (
                format!("{msg}\nhelp: did you mean `{best}`?"),
                "grapheme/unknown-symbol",
            );
        }
    }

    (msg.to_string(), "grapheme/type")
}

fn extract_quoted_after_any<'a>(haystack: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    for prefix in prefixes {
        if let Some(idx) = haystack.find(prefix) {
            let rest = &haystack[idx + prefix.len()..];
            if let Some(end) = rest.find('\'') {
                let candidate = &rest[..end];
                if !candidate.is_empty() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Find the closest match within Levenshtein edit distance <= 2 (and strictly < half length + 1).
pub(crate) fn best_fuzzy_match<'a>(
    needle: &str,
    candidates: impl Iterator<Item = &'a str>,
) -> Option<&'a str> {
    let needle_lc = needle.to_ascii_lowercase();
    let max_dist = if needle.len() <= 3 { 1 } else { 2 };
    let mut best: Option<(&'a str, usize)> = None;
    for cand in candidates {
        if cand == needle {
            continue;
        }
        let d = levenshtein(&needle_lc, &cand.to_ascii_lowercase());
        if d <= max_dist && best.is_none_or(|(_, prev)| d < prev) {
            best = Some((cand, d));
        }
    }
    best.map(|(c, _)| c)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// Build Roslyn/Cargo-style Quick Fix and Refactor code actions for the given document,
/// cursor range, and active diagnostics.
pub(crate) fn build_code_actions(
    uri: &Url,
    text: &str,
    range: Range,
    diagnostics: &[Diagnostic],
) -> Vec<CodeActionOrCommand> {
    let mut actions = Vec::new();
    let mut inserted_imports = BTreeSet::new();

    // 1. Diagnostic-driven Quick Fixes.
    for diag in diagnostics {
        let code_str = match &diag.code {
            Some(NumberOrString::String(s)) => s.as_str(),
            _ => "",
        };

        // 1a. Missing stdlib import quick fix: `Add import <mod> from "grapheme/<mod>"`
        if (code_str == "grapheme/missing-import"
            || diag.message.contains("is not imported")
            || diag.message.contains("not imported"))
            && let Some(mod_name) = extract_quoted_after_any(
                &diag.message,
                &["module '", "unimported module '", "import "],
            )
            .or_else(|| extract_backtick_import_module(&diag.message))
        {
            let known_modules: BTreeSet<&str> = op_specs().iter().map(|s| s.module).collect();
            if known_modules.contains(mod_name) && inserted_imports.insert(mod_name.to_string()) {
                let insert_line = import_insert_line(text);
                let import_stmt = format!("import {mod_name} from \"grapheme/{mod_name}\"\n");
                let mut changes = HashMap::new();
                changes.insert(
                    uri.clone(),
                    vec![TextEdit {
                        range: Range::new(
                            Position::new(insert_line, 0),
                            Position::new(insert_line, 0),
                        ),
                        new_text: import_stmt,
                    }],
                );
                actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                    title: format!("Import `{mod_name}` from \"grapheme/{mod_name}\""),
                    kind: Some(CodeActionKind::QUICKFIX),
                    diagnostics: Some(vec![diag.clone()]),
                    edit: Some(WorkspaceEdit {
                        changes: Some(changes),
                        document_changes: None,
                        change_annotations: None,
                    }),
                    command: None,
                    is_preferred: Some(true),
                    disabled: None,
                    data: None,
                }));
            }
        }

        // 1b. "did you mean `X`?" typo replacement quick fix.
        if let Some(suggestion) = extract_did_you_mean(&diag.message) {
            let replacement = if let Some((_, op_only)) = suggestion.split_once('.') {
                // If the diagnostic range only covers the op part (no dot inside), replace just the op.
                if let Some(line_txt) = line_at(text, diag.range.start.line as usize) {
                    let s = (diag.range.start.character as usize).min(line_txt.len());
                    let e = (diag.range.end.character as usize).min(line_txt.len());
                    if s < e && !line_txt[s..e].contains('.') {
                        op_only.to_string()
                    } else {
                        suggestion.to_string()
                    }
                } else {
                    suggestion.to_string()
                }
            } else {
                suggestion.to_string()
            };

            let mut changes = HashMap::new();
            changes.insert(
                uri.clone(),
                vec![TextEdit {
                    range: diag.range,
                    new_text: replacement,
                }],
            );
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title: format!("Replace with `{suggestion}`"),
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diag.clone()]),
                edit: Some(WorkspaceEdit {
                    changes: Some(changes),
                    document_changes: None,
                    change_annotations: None,
                }),
                command: None,
                is_preferred: Some(true),
                disabled: None,
                data: None,
            }));
        }

        // 1c. `dollar_param` quick fix: strip `$` from parameter declaration.
        if code_str == "grapheme/dollar_param"
            && let Some(line_txt) = line_at(text, diag.range.start.line as usize)
            && let Some(bad_param) = extract_quoted_after_any(&diag.message, &["parameter '"])
            && let Some(bare) = bad_param.strip_prefix('$')
            && let Some(pos) = line_txt.find(bad_param)
        {
            let mut changes = HashMap::new();
            changes.insert(
                uri.clone(),
                vec![TextEdit {
                    range: Range::new(
                        Position::new(diag.range.start.line, pos as u32),
                        Position::new(diag.range.start.line, (pos + bad_param.len()) as u32),
                    ),
                    new_text: bare.to_string(),
                }],
            );
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title: format!("Remove `$` from parameter (`{bad_param}` -> `{bare}`)"),
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diag.clone()]),
                edit: Some(WorkspaceEdit {
                    changes: Some(changes),
                    document_changes: None,
                    change_annotations: None,
                }),
                command: None,
                is_preferred: Some(true),
                disabled: None,
                data: None,
            }));
        }
    }

    // 2. Refactor actions when cursor sits on a `query`, `mutation`, `task`, or `state` declaration:
    //    offer "Generate `test` block" and "Generate `proof` block"!
    let cursor_line = range.start.line;
    let symbols = index_all_symbols(text);
    if let Some(sym) = symbols.iter().find(|s| s.line == cursor_line) {
        let can_verify = matches!(
            sym.kind_label,
            "query" | "mutation" | "task" | "state" | "state_machine" | "struct"
        );
        if can_verify {
            let end_pos = crate::full_document_range(text).end;
            let has_proof = symbols
                .iter()
                .any(|s| s.kind_label == "proof" && s.name == format!("{}Safety", sym.name));
            if !has_proof {
                let proof_body = match sym.kind_label {
                    "state" => "    pure\n    terminates\n    invariant true\n",
                    "state_machine" => "    no_dead_states\n    all_transitions_valid\n",
                    "struct" => "    invariant true\n",
                    _ => "    pure\n    terminates\n    ensures result != None\n",
                };
                let snippet = format!(
                    "\nproof {}Safety on {} {{\n{proof_body}}}\n",
                    sym.name, sym.name
                );
                let mut changes = HashMap::new();
                changes.insert(
                    uri.clone(),
                    vec![TextEdit {
                        range: Range::new(end_pos, end_pos),
                        new_text: snippet,
                    }],
                );
                actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                    title: format!("Generate `proof {}Safety on {}`", sym.name, sym.name),
                    kind: Some(CodeActionKind::REFACTOR),
                    diagnostics: None,
                    edit: Some(WorkspaceEdit {
                        changes: Some(changes),
                        document_changes: None,
                        change_annotations: None,
                    }),
                    command: None,
                    is_preferred: Some(false),
                    disabled: None,
                    data: None,
                }));
            }

            let can_test = matches!(sym.kind_label, "query" | "mutation" | "task" | "state");
            let has_test = symbols
                .iter()
                .any(|s| s.kind_label == "test" && s.name == format!("{}Works", sym.name));
            if can_test && !has_test {
                let test_body = if sym.kind_label == "state" {
                    "    fuzz 20 steps {\n        assert true\n    }\n"
                } else {
                    "    let out = run()\n    assert out != None\n"
                };
                let snippet = format!(
                    "\ntest {}Works on {} {{\n{test_body}}}\n",
                    sym.name, sym.name
                );
                let mut changes = HashMap::new();
                changes.insert(
                    uri.clone(),
                    vec![TextEdit {
                        range: Range::new(end_pos, end_pos),
                        new_text: snippet,
                    }],
                );
                actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                    title: format!("Generate `test {}Works on {}`", sym.name, sym.name),
                    kind: Some(CodeActionKind::REFACTOR),
                    diagnostics: None,
                    edit: Some(WorkspaceEdit {
                        changes: Some(changes),
                        document_changes: None,
                        change_annotations: None,
                    }),
                    command: None,
                    is_preferred: Some(false),
                    disabled: None,
                    data: None,
                }));
            }
        }
    }

    actions
}

fn extract_did_you_mean(message: &str) -> Option<&str> {
    let marker = "did you mean `";
    let idx = message.find(marker)?;
    let rest = &message[idx + marker.len()..];
    let end = rest.find('`')?;
    Some(&rest[..end])
}

fn extract_backtick_import_module(message: &str) -> Option<&str> {
    let marker = "add `import ";
    let idx = message.find(marker)?;
    let rest = &message[idx + marker.len()..];
    let end = rest.find(' ')?;
    Some(&rest[..end])
}

fn import_insert_line(text: &str) -> u32 {
    let mut last_import_line: Option<u32> = None;
    for (idx, line) in text.lines().enumerate() {
        let t = line.trim_start();
        if t.starts_with("import ") {
            last_import_line = Some(idx as u32 + 1);
        } else if !t.is_empty() && !t.starts_with("//") {
            break;
        }
    }
    last_import_line.unwrap_or(0)
}

//! Single-pass, string-aware, context-aware LSP semantic tokenizer.
//!
//! Guarantees strictly monotonic non-overlapping token spans (fixing the
//! out-of-order delta bug) and never treats `//` inside string literals
//! (such as URLs `"https://..."`) as comments.

use std::collections::HashSet;

use tower_lsp::lsp_types::{
    SemanticToken, SemanticTokenModifier, SemanticTokenType, SemanticTokensLegend,
};

use crate::completion::extract_all_enums;
use crate::database::index_databases;
use crate::{index_all_symbols, is_builtin_type, is_ident_char, is_keyword};

pub(crate) const TOK_KEYWORD: u32 = 0;
pub(crate) const TOK_FUNCTION: u32 = 1;
pub(crate) const TOK_TYPE: u32 = 2;
const TOK_ENUM: u32 = 3;
pub(crate) const TOK_ENUM_MEMBER: u32 = 4;
const TOK_NAMESPACE: u32 = 5;
const TOK_VARIABLE: u32 = 6;
pub(crate) const TOK_PARAMETER: u32 = 7;
pub(crate) const TOK_PROPERTY: u32 = 8;
const TOK_STRING: u32 = 9;
const TOK_NUMBER: u32 = 10;
const TOK_OPERATOR: u32 = 11;
const TOK_DECORATOR: u32 = 12;
const TOK_COMMENT: u32 = 13;

pub(crate) const MOD_DECLARATION: u32 = 1 << 0;
const MOD_READONLY: u32 = 1 << 1;

pub(crate) fn legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: vec![
            SemanticTokenType::KEYWORD,
            SemanticTokenType::FUNCTION,
            SemanticTokenType::TYPE,
            SemanticTokenType::ENUM,
            SemanticTokenType::ENUM_MEMBER,
            SemanticTokenType::NAMESPACE,
            SemanticTokenType::VARIABLE,
            SemanticTokenType::PARAMETER,
            SemanticTokenType::PROPERTY,
            SemanticTokenType::STRING,
            SemanticTokenType::NUMBER,
            SemanticTokenType::OPERATOR,
            SemanticTokenType::DECORATOR,
            SemanticTokenType::COMMENT,
        ],
        token_modifiers: vec![
            SemanticTokenModifier::DECLARATION,
            SemanticTokenModifier::READONLY,
        ],
    }
}

struct DocKnowledge {
    types: HashSet<String>,
    enums: HashSet<String>,
    enum_members: HashSet<String>,
    functions: HashSet<String>,
    consts: HashSet<String>,
    namespaces: HashSet<String>,
    databases: HashSet<String>,
    tables: HashSet<String>,
    columns: HashSet<String>,
}

impl DocKnowledge {
    fn from_source(text: &str) -> Self {
        let mut types = HashSet::new();
        let mut enums = HashSet::new();
        let mut enum_members = HashSet::new();
        let mut functions = HashSet::new();
        let mut consts = HashSet::new();
        let mut namespaces = HashSet::new();

        for sym in index_all_symbols(text) {
            match sym.kind_label {
                "struct" | "state" | "state_machine" | "error" | "view" | "theme" | "style"
                | "database" => {
                    types.insert(sym.name);
                }
                "enum" => {
                    enums.insert(sym.name);
                }
                "query" | "mutation" | "task" | "iterator" | "glyph" | "subscription" | "test"
                | "proof" => {
                    functions.insert(sym.name);
                }
                "const" => {
                    consts.insert(sym.name);
                }
                _ => {}
            }
        }
        for (ename, variants) in extract_all_enums(text) {
            enums.insert(ename);
            for v in variants {
                enum_members.insert(v);
            }
        }
        // Built-in UI element names always read nicely as TYPE.
        for ui in [
            "Column",
            "Row",
            "Box",
            "Stack",
            "Scroll",
            "Text",
            "Button",
            "TextField",
            "Image",
            "Spacer",
            "Divider",
            "Link",
            "Code",
            "CodeEditor",
        ] {
            types.insert(ui.to_string());
        }
        // Collect imported module / namespace aliases.
        for line in text.lines() {
            let t = line.trim();
            if let Some(rest) = t.strip_prefix("import ")
                && let Some((lhs, _)) = rest.split_once(" from ")
            {
                let lhs = lhs
                    .trim()
                    .strip_prefix("types ")
                    .unwrap_or(lhs.trim())
                    .trim();
                if !lhs.starts_with('{') && !lhs.is_empty() {
                    namespaces.insert(lhs.to_string());
                }
            }
        }

        let db_index = index_databases(text);
        let mut tables = HashSet::new();
        let mut columns = HashSet::new();
        for table in db_index.tables.values() {
            tables.insert(table.name.clone());
            for (column, _) in &table.columns {
                columns.insert(column.clone());
            }
        }

        Self {
            types,
            enums,
            enum_members,
            functions,
            consts,
            namespaces,
            databases: db_index.databases,
            tables,
            columns,
        }
    }
}

struct TokenBuilder {
    data: Vec<SemanticToken>,
    prev_line: u32,
    prev_start: u32,
    has_prev: bool,
}

impl TokenBuilder {
    fn new() -> Self {
        Self {
            data: Vec::new(),
            prev_line: 0,
            prev_start: 0,
            has_prev: false,
        }
    }

    fn push(&mut self, line: u32, start: u32, length: u32, token_type: u32, modifiers: u32) {
        if length == 0 {
            return;
        }
        // Guarantee strictly monotonic order within a line.
        if self.has_prev && line == self.prev_line && start < self.prev_start {
            return;
        }
        let (delta_line, delta_start) = if !self.has_prev {
            (line, start)
        } else if line == self.prev_line {
            (0, start - self.prev_start)
        } else {
            (line - self.prev_line, start)
        };
        self.data.push(SemanticToken {
            delta_line,
            delta_start,
            length,
            token_type,
            token_modifiers_bitset: modifiers,
        });
        self.prev_line = line;
        self.prev_start = start;
        self.has_prev = true;
    }
}

#[cfg(test)]
pub(crate) fn build_tokens(text: &str) -> Vec<SemanticToken> {
    build_tokens_with_syntax(text, false, &grapheme_compiler::SyntaxCatalog::empty())
}

pub(crate) fn build_tokens_with_syntax(
    text: &str,
    is_syntax_schema: bool,
    syntax_catalog: &grapheme_compiler::SyntaxCatalog,
) -> Vec<SemanticToken> {
    let kb = DocKnowledge::from_source(text);
    let ext_overrides = if is_syntax_schema {
        crate::syntax_ext::ExtensionTokenOverrides::for_syntax_schema(text)
    } else {
        crate::syntax_ext::ExtensionTokenOverrides::for_source(text, syntax_catalog)
    };
    let mut out = TokenBuilder::new();
    let mut in_multiline_string = false;

    for (line_idx, line) in text.lines().enumerate() {
        tokenize_line(
            line,
            line_idx as u32,
            &kb,
            &ext_overrides,
            &mut in_multiline_string,
            &mut out,
        );
    }
    out.data
}

fn tokenize_line(
    line: &str,
    line_num: u32,
    kb: &DocKnowledge,
    ext_overrides: &crate::syntax_ext::ExtensionTokenOverrides,
    in_string: &mut bool,
    out: &mut TokenBuilder,
) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut prev_word: Option<&str> = None;

    if *in_string {
        // Continue multiline string from previous line.
        let end = scan_string_segment(line, 0, line_num, in_string, out);
        i = end;
    }

    while i < len {
        // Line comment `// ...` (only outside strings!)
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            out.push(line_num, i as u32, (len - i) as u32, TOK_COMMENT, 0);
            break;
        }

        // String literal with inline `{...}` interpolation highlighting!
        if bytes[i] == b'"' {
            *in_string = true;
            let start = i;
            i = scan_string_segment(line, start + 1, line_num, in_string, out);
            // Highlight opening quote (handled seamlessly inside scan_string_segment?
            // No, emit opening quote + segments cleanly by passing start directly!)
            let _ = start;
            prev_word = None;
            continue;
        }

        // Directive `@loop`, `@recursive`, etc.
        if bytes[i] == b'@'
            && i + 1 < len
            && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
        {
            let start = i;
            i += 1;
            while i < len && is_ident_char(bytes[i]) {
                i += 1;
            }
            out.push(line_num, start as u32, (i - start) as u32, TOK_DECORATOR, 0);
            prev_word = None;
            continue;
        }

        // Dollar variable `$foo` or `$state.balance`
        if bytes[i] == b'$'
            && i + 1 < len
            && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
        {
            let start = i;
            i += 1;
            while i < len && is_ident_char(bytes[i]) {
                i += 1;
            }
            out.push(line_num, start as u32, (i - start) as u32, TOK_VARIABLE, 0);
            // Emit chained `.field` segments as PROPERTY tokens!
            while i < len
                && bytes[i] == b'.'
                && i + 1 < len
                && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
            {
                i += 1;
                let fstart = i;
                while i < len && is_ident_char(bytes[i]) {
                    i += 1;
                }
                out.push(
                    line_num,
                    fstart as u32,
                    (i - fstart) as u32,
                    TOK_PROPERTY,
                    0,
                );
            }
            prev_word = None;
            continue;
        }

        // Multi-character operators
        if i + 2 < len && &bytes[i..i + 3] == b"..=" {
            out.push(line_num, i as u32, 3, TOK_OPERATOR, 0);
            i += 3;
            prev_word = None;
            continue;
        }
        if i + 1 < len {
            let pair = &bytes[i..i + 2];
            if matches!(
                pair,
                b"|>"
                    | b"->"
                    | b"=>"
                    | b".."
                    | b"::"
                    | b"=="
                    | b"!="
                    | b"<="
                    | b">="
                    | b"&&"
                    | b"||"
            ) {
                out.push(line_num, i as u32, 2, TOK_OPERATOR, 0);
                i += 2;
                prev_word = None;
                continue;
            }
        }

        // Numbers (including negative numbers & CSS/fluid unit suffixes like `16px`, `1.5rem`, `50vw`)
        if bytes[i].is_ascii_digit()
            || (bytes[i] == b'-'
                && i + 1 < len
                && bytes[i + 1].is_ascii_digit()
                && (i == 0 || !is_ident_char(bytes[i - 1])))
        {
            let start = i;
            if bytes[i] == b'-' {
                i += 1;
            }
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i + 1 < len && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                i += 1;
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            // Optional fluid unit suffix (`px`, `rem`, `em`, `vw`, `vh`, `ch`, `%`)
            if i < len && bytes[i] == b'%' {
                i += 1;
            } else if i < len && bytes[i].is_ascii_alphabetic() {
                let ustart = i;
                while i < len && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                let unit = &line[ustart..i];
                if !matches!(unit, "px" | "rem" | "em" | "vw" | "vh" | "ch") {
                    i = ustart;
                }
            }
            out.push(line_num, start as u32, (i - start) as u32, TOK_NUMBER, 0);
            prev_word = None;
            continue;
        }

        // Identifiers / keywords / types / namespaces / functions / properties
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < len && is_ident_char(bytes[i]) {
                i += 1;
            }
            let ident = &line[start..i];
            let next_non_ws = bytes[i..]
                .iter()
                .copied()
                .find(|b| !b.is_ascii_whitespace());
            let prev_non_ws = bytes[..start]
                .iter()
                .rev()
                .copied()
                .find(|b| !b.is_ascii_whitespace());

            let (tok_type, mods) = ext_overrides
                .get(line_num, start as u32)
                .unwrap_or_else(|| classify_ident(ident, prev_word, prev_non_ws, next_non_ws, kb));
            out.push(line_num, start as u32, (i - start) as u32, tok_type, mods);
            prev_word = Some(ident);
            continue;
        }

        if !bytes[i].is_ascii_whitespace() {
            prev_word = None;
        }
        i += 1;
    }
}

/// Emit STRING tokens and nested VARIABLE tokens for `{...}` interpolations on a single line.
/// `start_idx` points to the first character inside the string (after opening `"` if on start line).
fn scan_string_segment(
    line: &str,
    start_idx: usize,
    line_num: u32,
    in_string: &mut bool,
    out: &mut TokenBuilder,
) -> usize {
    let bytes = line.as_bytes();
    let len = bytes.len();
    // Include the opening quote if start_idx > 0 and bytes[start_idx - 1] == b'"'
    let mut seg_start = if start_idx > 0 && bytes[start_idx - 1] == b'"' {
        start_idx - 1
    } else {
        start_idx
    };
    let mut i = start_idx;

    while i < len {
        if bytes[i] == b'\\' {
            i = (i + 2).min(len);
            continue;
        }
        if bytes[i] == b'"' {
            i += 1;
            *in_string = false;
            out.push(
                line_num,
                seg_start as u32,
                (i - seg_start) as u32,
                TOK_STRING,
                0,
            );
            return i;
        }
        if bytes[i] == b'{' && i + 1 < len {
            // Look ahead for closing `}` on the same line (before `"`).
            if let Some(rel_close) = line[i + 1..].find(['}', '"'])
                && bytes[i + 1 + rel_close] == b'}'
            {
                let close = i + 1 + rel_close;
                if i > seg_start {
                    out.push(
                        line_num,
                        seg_start as u32,
                        (i - seg_start) as u32,
                        TOK_STRING,
                        0,
                    );
                }
                // Highlight `{...}` interpolation as VARIABLE!
                out.push(line_num, i as u32, (close + 1 - i) as u32, TOK_VARIABLE, 0);
                i = close + 1;
                seg_start = i;
                continue;
            }
        }
        i += 1;
    }

    if len > seg_start {
        out.push(
            line_num,
            seg_start as u32,
            (len - seg_start) as u32,
            TOK_STRING,
            0,
        );
    }
    len
}

fn classify_ident(
    ident: &str,
    prev_word: Option<&str>,
    prev_char: Option<u8>,
    next_char: Option<u8>,
    kb: &DocKnowledge,
) -> (u32, u32) {
    // 1. Immediately after a declaration keyword -> mark with MOD_DECLARATION!
    if let Some(pw) = prev_word {
        match pw {
            "query" | "mutation" | "task" | "iterator" | "glyph" | "subscription" | "test"
            | "proof" => {
                return (TOK_FUNCTION, MOD_DECLARATION);
            }
            "struct" | "state" | "state_machine" | "error" | "view" | "theme" | "style"
            | "database" => {
                return (TOK_TYPE, MOD_DECLARATION);
            }
            "enum" => return (TOK_ENUM, MOD_DECLARATION),
            "const" => return (TOK_VARIABLE, MOD_DECLARATION | MOD_READONLY),
            "import" if ident != "types" => return (TOK_NAMESPACE, MOD_DECLARATION),
            _ => {}
        }
    }

    // 2. Keywords
    if is_keyword(ident) {
        return (TOK_KEYWORD, 0);
    }

    // 3. Built-in types (`Int`, `String`, `Bool`, etc.)
    if is_builtin_type(ident) {
        return (TOK_TYPE, 0);
    }

    // 4. Member access right after `.` -> function if followed by `(`, otherwise property!
    if prev_char == Some(b'.') {
        if next_char == Some(b'(') {
            return (TOK_FUNCTION, 0);
        }
        return (TOK_PROPERTY, 0);
    }

    // 5. Namespace before `.` or `::`
    if next_char == Some(b'.') && (kb.namespaces.contains(ident) || ident == "old") {
        if ident == "old" {
            return (TOK_KEYWORD, 0);
        }
        return (TOK_NAMESPACE, 0);
    }
    if next_char == Some(b':') && prev_char != Some(b':') {
        // Distinguish `ns::Type` vs named arg / field key `url: "..."`
        if kb.namespaces.contains(ident) {
            return (TOK_NAMESPACE, 0);
        }
        return (TOK_PARAMETER, 0);
    }

    // 6. Document-known symbols (enums, enum members, types, consts, functions)
    if kb.enums.contains(ident) {
        return (TOK_ENUM, 0);
    }
    if kb.enum_members.contains(ident) {
        return (TOK_ENUM_MEMBER, MOD_READONLY);
    }
    if kb.types.contains(ident) || kb.databases.contains(ident) {
        return (TOK_TYPE, 0);
    }
    if kb.tables.contains(ident) {
        return (TOK_VARIABLE, 0);
    }
    if kb.columns.contains(ident) && prev_char == Some(b'.') {
        return (TOK_PROPERTY, 0);
    }
    if kb.consts.contains(ident) {
        return (TOK_VARIABLE, MOD_READONLY);
    }
    if kb.functions.contains(ident) || next_char == Some(b'(') {
        return (TOK_FUNCTION, 0);
    }
    if kb.namespaces.contains(ident) {
        return (TOK_NAMESPACE, 0);
    }
    if ident == "result" {
        return (TOK_VARIABLE, MOD_READONLY);
    }

    // 7. Uppercase fallback (imported types / enum variants)
    if ident.as_bytes()[0].is_ascii_uppercase() {
        return (TOK_TYPE, 0);
    }

    (TOK_VARIABLE, 0)
}

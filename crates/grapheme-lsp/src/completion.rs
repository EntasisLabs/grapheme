//! Context-aware autocomplete engine for `grapheme-lsp`.
//!
//! Understands cursor scope (top-level, `import`, type annotations, `proof {}`,
//! `test {}`, `view {}`, `style {}`, `state {}`, `mutation`/`task`/`query` bodies,
//! `old.<field>`, `mod.<op>`, named-argument keys, and `transition -> <State>`)
//! so completions stay crisp, ranked, and noise-free.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use grapheme_compiler::{CapabilityCatalog, ElementCatalog};
use grapheme_signatures::op_specs;
use tower_lsp::lsp_types::*;

use crate::stdlib;
use crate::{
    SymbolEntry, completion_insert_text, current_field_completion_detail,
    current_field_context_at_position, index_all_symbols, inferred_current_fields_at_line,
    is_ident, is_ident_char, line_at, mounted_op_completions, namespace_type_prefix_at_position,
    parse_imported_file_bindings, parse_named_file_imports, read_imported_file_text,
    resolve_imported_type_names, signature_arg_type_label, signature_args_label,
    signature_effect_label, signature_return_shape, signature_summary,
    typed_current_fields_at_line,
};

#[derive(Debug, Clone)]
enum BlockKind {
    Proof { target: String },
    Test { target: Option<String> },
    View { store: Option<String> },
    Style,
    State,
    StateMachine,
    Struct,
    Enum,
    Executable { kind: String, store: Option<String> },
    Other,
}

#[derive(Debug, Clone)]
enum CursorContext {
    ImportPath {
        prefix: String,
    },
    ImportNamed {
        from_path: String,
        prefix: String,
    },
    TransitionTarget {
        store: Option<String>,
        prefix: String,
    },
    TypePosition {
        after: String,
        line_kind: String,
        prefix: String,
    },
    NamedArg {
        module: Option<String>,
        callee: String,
        used: BTreeSet<String>,
        prefix: String,
    },
    MemberAccess {
        receiver: String,
        prefix: String,
    },
    TopLevel,
    InsideBlock(BlockKind),
}

/// Produce context-aware completions for `text` at `position`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn context_aware_completions(
    text: &str,
    uri: &Url,
    position: Position,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_elements: Option<&ElementCatalog>,
    mounted_caps: &CapabilityCatalog,
) -> Vec<CompletionItem> {
    context_aware_completions_with_syntax(
        text,
        uri,
        position,
        open_docs,
        workspace_roots,
        mounted_elements,
        mounted_caps,
        &grapheme_compiler::SyntaxCatalog::empty(),
        false,
    )
}

/// Produce context-aware completions for `text` at `position` with active
/// declarative syntax extensions (`SyntaxCatalog`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn context_aware_completions_with_syntax(
    text: &str,
    uri: &Url,
    position: Position,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_elements: Option<&ElementCatalog>,
    mounted_caps: &CapabilityCatalog,
    mounted_syntax: &grapheme_compiler::SyntaxCatalog,
    is_syntax_schema: bool,
) -> Vec<CompletionItem> {
    if let Some(ext_items) = crate::syntax_ext::completions_for_extensions(
        text,
        position,
        mounted_syntax,
        is_syntax_schema,
    ) {
        return ext_items;
    }

    let Some(line) = line_at(text, position.line as usize) else {
        return Vec::new();
    };
    let col = (position.character as usize).min(line.len());
    let before = &line[..col];

    let mut items = Vec::new();
    let symbols = index_all_symbols(text);
    let imported_files = parse_imported_file_bindings(text);
    let imported_stdlib = parse_imported_stdlib_modules(text);
    let enclosing = enclosing_block_at(text, position.line as usize, col);

    // 0. Special `$current.` / `ns::` helpers (always high precision when triggered).
    if let Some(ctx) = current_field_context_at_position(line, col) {
        let fields =
            inferred_current_fields_at_line(text, uri, position.line as usize, &ctx.path_prefix);
        let struct_fields = if ctx.path_prefix.is_empty() {
            typed_current_fields_at_line(text, uri, position.line as usize)
        } else {
            Vec::new()
        };
        let mut seen = BTreeSet::new();
        for field in fields.into_iter().chain(struct_fields) {
            if !field.starts_with(&ctx.field_prefix) || !seen.insert(field.clone()) {
                continue;
            }
            items.push(CompletionItem {
                label: field.clone(),
                kind: Some(CompletionItemKind::FIELD),
                detail: current_field_completion_detail(
                    text,
                    position.line as usize,
                    &ctx.path_prefix,
                ),
                sort_text: Some(format!("0_{field}")),
                insert_text: Some(field),
                ..CompletionItem::default()
            });
        }
        return items;
    }

    if !is_inside_string(before)
        && let Some((namespace, type_prefix)) = namespace_type_prefix_at_position(line, col)
    {
        if let Some(import_path) = imported_files.get(namespace) {
            complete_imported_file_members(
                uri,
                import_path,
                type_prefix,
                open_docs,
                workspace_roots,
                true,
                &mut items,
            );
        }
        if items.is_empty() {
            for type_name in resolve_imported_type_names(text, uri, namespace) {
                if !type_name.starts_with(type_prefix) {
                    continue;
                }
                items.push(CompletionItem {
                    label: type_name.clone(),
                    kind: Some(CompletionItemKind::STRUCT),
                    detail: Some(format!("type from {namespace}")),
                    sort_text: Some(format!("0_{type_name}")),
                    insert_text: Some(type_name),
                    ..CompletionItem::default()
                });
            }
        }
        return items;
    }

    let ctx = detect_cursor_context(line, col, &enclosing);

    match ctx {
        CursorContext::ImportPath { prefix } => {
            let replace_range = import_path_replace_range(line, col, position);
            complete_import_paths(
                &prefix,
                uri,
                workspace_roots,
                mounted_caps,
                replace_range,
                &mut items,
            );
        }
        CursorContext::ImportNamed { from_path, prefix } => {
            complete_imported_file_members(
                uri,
                &from_path,
                &prefix,
                open_docs,
                workspace_roots,
                false,
                &mut items,
            );
        }
        CursorContext::TransitionTarget { store, prefix } => {
            complete_enum_variants_for_store(text, store.as_deref(), &prefix, &mut items);
        }
        CursorContext::TypePosition {
            after,
            line_kind,
            prefix,
        } => {
            complete_types_and_targets(&symbols, &after, &line_kind, &prefix, &mut items);
        }
        CursorContext::NamedArg {
            module,
            callee,
            used,
            prefix,
        } => {
            complete_named_args(
                text,
                uri,
                module.as_deref(),
                &callee,
                &used,
                &prefix,
                open_docs,
                workspace_roots,
                mounted_caps,
                &mut items,
            );
            // Also allow values/variables in argument position when typing after `:`.
            if !before.trim_end().ends_with('(') && !before.trim_end().ends_with(',') {
                complete_locals_and_store_fields(
                    text,
                    position.line as usize,
                    enclosing.as_ref(),
                    &mut items,
                );
            }
        }
        CursorContext::MemberAccess { receiver, prefix } => {
            complete_member_access(
                text,
                uri,
                &receiver,
                &prefix,
                enclosing.as_ref(),
                &imported_files,
                open_docs,
                workspace_roots,
                mounted_caps,
                &mut items,
            );
        }
        CursorContext::TopLevel => {
            complete_top_level(&mut items);
            let prefix = before.trim_start();
            items.extend(crate::syntax_ext::top_level_extension_completions(
                mounted_syntax,
                prefix,
            ));
        }
        CursorContext::InsideBlock(BlockKind::Proof { target }) => {
            complete_proof_body(text, &target, &symbols, &mut items);
        }
        CursorContext::InsideBlock(BlockKind::Test { target }) => {
            complete_test_body(text, target.as_deref(), &symbols, &mut items);
        }
        CursorContext::InsideBlock(BlockKind::Style) => {
            complete_style_body(&mut items);
        }
        CursorContext::InsideBlock(BlockKind::View { store }) => {
            complete_view_body(
                text,
                store.as_deref(),
                &symbols,
                mounted_elements,
                &mut items,
            );
        }
        CursorContext::InsideBlock(BlockKind::State)
        | CursorContext::InsideBlock(BlockKind::Struct) => {
            complete_types_and_targets(&symbols, ":", "struct", "", &mut items);
        }
        CursorContext::InsideBlock(BlockKind::StateMachine) => {
            items.push(snippet_item(
                "transition",
                CompletionItemKind::KEYWORD,
                "transition ${1:From} -> ${2:To}",
                "Declare a valid state transition edge.",
                "0_transition",
            ));
            items.push(snippet_item(
                "terminal",
                CompletionItemKind::KEYWORD,
                "terminal ${1:State}",
                "Declare a terminal (final) state.",
                "0_terminal",
            ));
            complete_enum_variants_for_store(text, None, "", &mut items);
        }
        CursorContext::InsideBlock(BlockKind::Executable { kind, store }) => {
            complete_executable_body(
                text,
                uri,
                position.line as usize,
                &kind,
                store.as_deref(),
                &symbols,
                &imported_stdlib,
                &imported_files,
                open_docs,
                workspace_roots,
                mounted_caps,
                &mut items,
            );
        }
        CursorContext::InsideBlock(BlockKind::Enum)
        | CursorContext::InsideBlock(BlockKind::Other) => {
            complete_locals_and_store_fields(
                text,
                position.line as usize,
                enclosing.as_ref(),
                &mut items,
            );
        }
    }

    items
}

fn detect_cursor_context(line: &str, col: usize, enclosing: &Option<BlockKind>) -> CursorContext {
    let before = &line[..col];
    let trimmed = before.trim_start();

    // 1. Inside `import ... from "..."`
    if trimmed.starts_with("import ") {
        if let Some(from_idx) = before.find("from") {
            let after_from = &before[from_idx + 4..];
            if let Some(q_idx) = after_from.find('"') {
                let inside = &after_from[q_idx + 1..];
                if !inside.contains('"') {
                    return CursorContext::ImportPath {
                        prefix: inside.to_string(),
                    };
                }
            }
        }
        // Inside `import { ... } from "./file.gr"`
        if let Some(open_brace) = before.find('{')
            && !before[open_brace..].contains('}')
            && let Some(from_path) = extract_from_path_on_line(line)
        {
            let tail = before[open_brace + 1..]
                .rsplit(',')
                .next()
                .unwrap_or("")
                .trim();
            return CursorContext::ImportNamed {
                from_path,
                prefix: tail.to_string(),
            };
        }
    }

    // 2. Inside `transition $field -> <State>`
    if trimmed.starts_with("transition ")
        && let Some(arrow_idx) = before.rfind("->")
    {
        let prefix = before[arrow_idx + 2..].trim().to_string();
        let store = match enclosing {
            Some(BlockKind::Executable { store, .. }) => store.clone(),
            _ => None,
        };
        return CursorContext::TransitionTarget { store, prefix };
    }

    // 3. Member access `receiver.prefix` (outside quotes!)
    if !is_inside_string(before)
        && let Some((receiver, prefix)) = member_access_before(before)
    {
        return CursorContext::MemberAccess { receiver, prefix };
    }

    // 4. Type / target position on header lines (`on `, `-> `, `throws `, `: ` in params/fields)
    if let Some((after, line_kind, prefix)) = detect_type_position(before, enclosing) {
        return CursorContext::TypePosition {
            after,
            line_kind,
            prefix,
        };
    }

    // 5. Named-argument key position inside `mod.op(...)` or `MyFn(...)`
    if let Some((module, callee, used, prefix)) = detect_named_arg_context(before) {
        return CursorContext::NamedArg {
            module,
            callee,
            used,
            prefix,
        };
    }

    // 6. Block or top-level scope
    match enclosing {
        Some(kind) => CursorContext::InsideBlock(kind.clone()),
        None => CursorContext::TopLevel,
    }
}

fn is_inside_string(slice: &str) -> bool {
    let mut in_str = false;
    let bytes = slice.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && in_str {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            in_str = !in_str;
        }
        i += 1;
    }
    in_str
}

fn member_access_before(before: &str) -> Option<(String, String)> {
    let bytes = before.as_bytes();
    let mut end = bytes.len();
    let mut prefix_start = end;
    while prefix_start > 0 && is_ident_char(bytes[prefix_start - 1]) {
        prefix_start -= 1;
    }
    if prefix_start == 0 {
        return None;
    }
    let sep_len = if bytes[prefix_start - 1] == b'.' {
        // Reject range operator `..`
        if prefix_start >= 2 && bytes[prefix_start - 2] == b'.' {
            return None;
        }
        1
    } else if prefix_start >= 2
        && bytes[prefix_start - 1] == b':'
        && bytes[prefix_start - 2] == b':'
    {
        2
    } else {
        return None;
    };
    end = prefix_start - sep_len;
    let mut recv_start = end;
    while recv_start > 0 && is_ident_char(bytes[recv_start - 1]) {
        recv_start -= 1;
    }
    if recv_start > 0 && bytes[recv_start - 1] == b'$' {
        recv_start -= 1;
    }
    if recv_start == end {
        return None;
    }
    let receiver = before[recv_start..end].to_string();
    let prefix = before[prefix_start..].to_string();
    Some((receiver, prefix))
}

fn detect_type_position(
    before: &str,
    enclosing: &Option<BlockKind>,
) -> Option<(String, String, String)> {
    let trimmed = before.trim_start();
    let first_word = trimmed.split_whitespace().next().unwrap_or("");
    let is_decl_line = matches!(
        first_word,
        "query"
            | "mutation"
            | "task"
            | "view"
            | "glyph"
            | "iterator"
            | "subscription"
            | "test"
            | "proof"
            | "state_machine"
            | "private"
    );

    if is_decl_line && !before.contains('{') {
        // Check `throws <prefix>`, `-> <prefix>`, `on <prefix>`, or param `: <prefix>`
        for kw in ["throws ", "-> ", "on "] {
            if let Some(pos) = before.rfind(kw) {
                let tail = &before[pos + kw.len()..];
                if tail
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ' ')
                {
                    return Some((
                        kw.trim().to_string(),
                        first_word.to_string(),
                        tail.trim().to_string(),
                    ));
                }
            }
        }
        // Inside parameter list `($x: <Type>)` or `(x: <Type>)`
        if let Some(open_p) = before.rfind('(')
            && !before[open_p..].contains(')')
            && let Some(colon) = before[open_p..].rfind(':')
        {
            let tail = &before[open_p + colon + 1..];
            if tail
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ' ' || c == '[')
            {
                return Some((
                    ":".to_string(),
                    first_word.to_string(),
                    tail.trim_start_matches([' ', '[']).to_string(),
                ));
            }
        }
    }

    // Inside `state Foo { field: <Type> }` or `struct Foo { field: <Type> }`
    if matches!(enclosing, Some(BlockKind::State | BlockKind::Struct))
        && !before.contains('=')
        && let Some(colon) = before.rfind(':')
    {
        let tail = &before[colon + 1..];
        if tail
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ' ' || c == '[')
        {
            return Some((
                ":".to_string(),
                "field".to_string(),
                tail.trim_start_matches([' ', '[']).to_string(),
            ));
        }
    }

    None
}

fn detect_named_arg_context(
    before: &str,
) -> Option<(Option<String>, String, BTreeSet<String>, String)> {
    if is_inside_string(before) {
        return None;
    }
    // Walk backward to find an unclosed `(`
    let bytes = before.as_bytes();
    let mut depth = 0i32;
    let mut open_idx = None;
    for i in (0..bytes.len()).rev() {
        match bytes[i] {
            b')' => depth += 1,
            b'(' => {
                if depth == 0 {
                    open_idx = Some(i);
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    let open = open_idx?;
    let inside = &before[open + 1..];
    // Only offer named-arg keys right after `(` or `,` (not after `:`, which expects a value!)
    let current_segment = inside.rsplit(',').next().unwrap_or("");
    if current_segment.contains(':') {
        return None;
    }
    let prefix = current_segment.trim().to_string();
    if !prefix.is_empty() && !is_ident(&prefix) {
        return None;
    }

    // Extract callee identifier (or `mod.op`) immediately preceding `(`
    let head = before[..open].trim_end();
    let mut end = head.len();
    let mut start = end;
    let hbytes = head.as_bytes();
    while start > 0 && is_ident_char(hbytes[start - 1]) {
        start -= 1;
    }
    if start == end {
        return None;
    }
    let callee = head[start..end].to_string();
    // Skip control/special keywords like `if(`, `old(`, `called(`, `below(`
    if matches!(
        callee.as_str(),
        "if" | "old" | "called" | "below" | "match" | "while"
    ) {
        return None;
    }

    let module = if start >= 2 && hbytes[start - 1] == b'.' {
        end = start - 1;
        let mut mstart = end;
        while mstart > 0 && is_ident_char(hbytes[mstart - 1]) {
            mstart -= 1;
        }
        if mstart < end {
            Some(head[mstart..end].to_string())
        } else {
            None
        }
    } else if start >= 3 && hbytes[start - 1] == b':' && hbytes[start - 2] == b':' {
        end = start - 2;
        let mut mstart = end;
        while mstart > 0 && is_ident_char(hbytes[mstart - 1]) {
            mstart -= 1;
        }
        if mstart < end {
            Some(head[mstart..end].to_string())
        } else {
            None
        }
    } else {
        None
    };

    // Collect already-specified arg names before the last comma.
    let mut used = BTreeSet::new();
    for seg in inside.split(',') {
        if let Some((k, _)) = seg.split_once(':') {
            let k = k.trim();
            if is_ident(k) {
                used.insert(k.to_string());
            }
        }
    }

    Some((module, callee, used, prefix))
}

fn enclosing_block_at(text: &str, target_line: usize, target_col: usize) -> Option<BlockKind> {
    let mut stack: Vec<BlockKind> = Vec::new();
    let mut pending_header = String::new();

    for (line_idx, line) in text.lines().enumerate() {
        // Named imports use `{ ... }` on the import line; those braces are not blocks.
        if line.trim_start().starts_with("import ") {
            pending_header.clear();
            if line_idx == target_line {
                break;
            }
            continue;
        }
        let limit = if line_idx == target_line {
            target_col.min(line.len())
        } else {
            line.len()
        };
        let slice = &line[..limit];
        let bytes = slice.as_bytes();
        let mut i = 0;
        let mut in_str = false;

        while i < bytes.len() {
            if !in_str && i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                break;
            }
            if in_str {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    in_str = false;
                }
                i += 1;
                continue;
            }
            match bytes[i] {
                b'"' => in_str = true,
                b'{' => {
                    let kind = classify_block_header(&pending_header, stack.last());
                    stack.push(kind);
                    pending_header.clear();
                }
                b'}' => {
                    stack.pop();
                    pending_header.clear();
                }
                ch => {
                    pending_header.push(ch as char);
                }
            }
            i += 1;
        }
        pending_header.push(' ');

        if line_idx == target_line {
            break;
        }
    }

    stack.last().cloned()
}

fn classify_block_header(header: &str, parent: Option<&BlockKind>) -> BlockKind {
    // Take only the last statement/header segment after `;` or newline-equivalent chunks.
    let trimmed = header.trim();
    if trimmed.ends_with("style")
        || trimmed.contains(" style")
        || trimmed.starts_with("style ")
        || trimmed.ends_with("hover")
        || trimmed.ends_with("dark")
        || trimmed.contains("below(")
    {
        return BlockKind::Style;
    }

    // Match top-level keywords anywhere near the start of the header segment.
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let start_idx = if tokens.first() == Some(&"private") {
        1
    } else {
        0
    };
    let kw = tokens.get(start_idx).copied().unwrap_or("");

    let on_target = tokens
        .iter()
        .position(|&t| t == "on")
        .and_then(|pos| tokens.get(pos + 1))
        .map(|s| s.trim_end_matches(',').to_string());

    match kw {
        "proof" => BlockKind::Proof {
            target: on_target.unwrap_or_default(),
        },
        "test" => BlockKind::Test { target: on_target },
        "view" => BlockKind::View { store: on_target },
        "glyph" if on_target.is_some() => BlockKind::View { store: on_target },
        "state" => BlockKind::State,
        "state_machine" => BlockKind::StateMachine,
        "struct" => BlockKind::Struct,
        "enum" => BlockKind::Enum,
        "query" | "mutation" | "task" | "iterator" | "glyph" | "subscription" => {
            BlockKind::Executable {
                kind: kw.to_string(),
                store: on_target,
            }
        }
        _ => {
            // Nested block inside `view`, `test`, `proof`, `executable`, or `style` inherits parent context!
            match parent {
                Some(BlockKind::Style) => BlockKind::Style,
                Some(BlockKind::View { store }) => BlockKind::View {
                    store: store.clone(),
                },
                Some(BlockKind::Test { target }) => BlockKind::Test {
                    target: target.clone(),
                },
                Some(BlockKind::Proof { target }) => BlockKind::Proof {
                    target: target.clone(),
                },
                Some(BlockKind::Executable { kind, store }) => BlockKind::Executable {
                    kind: kind.clone(),
                    store: store.clone(),
                },
                _ => BlockKind::Other,
            }
        }
    }
}

fn complete_top_level(out: &mut Vec<CompletionItem>) {
    let entries = [
        (
            "import",
            "import ${1:core} from \"grapheme/${1:core}\"",
            "Import a standard library module or local `.gr` file.",
        ),
        (
            "import { ... }",
            "import { ${1:Symbol} } from \"./${2:module}.gr\"",
            "Import named symbols from another `.gr` file.",
        ),
        (
            "query",
            "query ${1:Name}(${2:x: Int}) {\n    ${3:return x}\n}",
            "Declare a read-only query.",
        ),
        (
            "mutation",
            "mutation ${1:Name}($${2:amount}: Int) on ${3:Store} {\n    apply { ${4:field}: $${4:field} + $${2:amount} }\n}",
            "Declare a transactional store mutation.",
        ),
        (
            "task",
            "task ${1:Name} on ${2:Store} {\n    ${3}\n}",
            "Declare an effectful store task.",
        ),
        (
            "state",
            "state ${1:AppState} {\n    ${2:count}: Int = ${3:0}\n}",
            "Declare an application state store.",
        ),
        (
            "database",
            "database ${1:Name} {\n    ${2:rows}: Table<${3:Row}> key ${4:id}\n}",
            "Declare a relational database schema.",
        ),
        (
            "state_machine",
            "state_machine ${1:Lifecycle} on ${2:Status} {\n    transition ${3:Draft} -> ${4:Done}\n    terminal ${4:Done}\n}",
            "Declare a verified state machine over an enum.",
        ),
        (
            "enum",
            "enum ${1:Status} { ${2:Draft}, ${3:Done} }",
            "Declare a closed enum type.",
        ),
        (
            "struct",
            "struct ${1:Record} {\n    ${2:id}: String\n}",
            "Declare a typed struct.",
        ),
        (
            "error",
            "error ${1:AppError} {\n    code: Int\n}",
            "Declare a typed error payload for `throws` / `fail`.",
        ),
        (
            "view",
            "view ${1:Main} on ${2:AppState} {\n    Column {\n        Text(\"${3:Hello}\")\n    }\n}",
            "Declare a reactive UI view.",
        ),
        (
            "glyph",
            "glyph ${1:App} on ${2:AppState} {\n    ${3:Main}\n}",
            "Declare a workflow or UI application entrypoint.",
        ),
        (
            "test",
            "test ${1:Name} on ${2:Target} {\n    let out = run(${3})\n    assert ${4:out != None}\n}",
            "Declare a test block (supports `mock`, `given`, `forall`, `fuzz`).",
        ),
        (
            "proof",
            "proof ${1:Name} on ${2:Target} {\n    pure\n    terminates\n    ${3:ensures result != None}\n}",
            "Declare a static proof verified by `grapheme verify` and live in LSP.",
        ),
        (
            "const",
            "const ${1:LIMIT} = ${2:100}",
            "Declare a module constant.",
        ),
        (
            "theme",
            "theme ${1:SiteTheme} {\n    bg: \"#ffffff\"\n    fg: \"#111111\"\n}",
            "Declare a UI color/token theme.",
        ),
        (
            "style",
            "style ${1:Card} {\n    padding: 16\n    radius: 8\n}",
            "Declare a reusable named UI style.",
        ),
    ];
    for (idx, (label, snip, doc)) in entries.into_iter().enumerate() {
        out.push(snippet_item(
            label,
            CompletionItemKind::KEYWORD,
            snip,
            doc,
            &format!("0_{idx:02}_{label}"),
        ));
    }
}

fn import_path_replace_range(line: &str, col: usize, position: Position) -> Range {
    let before = &line[..col.min(line.len())];
    let start = before.rfind('"').map(|idx| idx + 1).unwrap_or(col);
    Range::new(
        Position::new(position.line, start as u32),
        Position::new(position.line, col as u32),
    )
}

fn import_path_completion_item(
    specifier: String,
    kind: CompletionItemKind,
    detail: String,
    documentation: Option<Documentation>,
    sort_text: String,
    replace_range: Range,
) -> CompletionItem {
    CompletionItem {
        label: specifier.clone(),
        kind: Some(kind),
        detail: Some(detail),
        documentation,
        filter_text: Some(specifier.clone()),
        sort_text: Some(sort_text),
        insert_text: Some(specifier.clone()),
        text_edit: Some(CompletionTextEdit::Edit(TextEdit {
            range: replace_range,
            new_text: specifier,
        })),
        ..CompletionItem::default()
    }
}

fn complete_import_paths(
    prefix: &str,
    uri: &Url,
    workspace_roots: &[PathBuf],
    mounted_caps: &CapabilityCatalog,
    replace_range: Range,
    out: &mut Vec<CompletionItem>,
) {
    // RFC-0019 reserved `std::` library modules. Always offered; never shadowed
    // by local files. Match prefixes `std`, `std:`, `std::`, and `std::st`.
    // `text_edit` replaces the typed prefix so `:` word-splitting cannot produce
    // `"std::std::strings"`.
    for specifier in stdlib::import_specifiers() {
        if specifier.starts_with(prefix)
            || prefix.is_empty()
            || "std::".starts_with(prefix)
            || specifier
                .strip_prefix("std::")
                .is_some_and(|name| name.starts_with(prefix))
        {
            let name = specifier.strip_prefix("std::").unwrap_or(&specifier);
            out.push(import_path_completion_item(
                specifier.clone(),
                CompletionItemKind::MODULE,
                stdlib::module_description(name).to_string(),
                Some(Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: format!("**`{specifier}`**\n\n{}", stdlib::module_description(name)),
                })),
                format!("0_std_{specifier}"),
                replace_range,
            ));
        }
    }

    let mut modules: BTreeSet<String> = op_specs().iter().map(|s| s.module.to_string()).collect();
    for m in mounted_caps.modules() {
        modules.insert(m.module_id.clone());
    }
    for m in modules {
        let full = format!("grapheme/{m}");
        if full.starts_with(prefix) || m.starts_with(prefix) {
            out.push(import_path_completion_item(
                full.clone(),
                CompletionItemKind::MODULE,
                format!("Grapheme standard module `{m}`"),
                None,
                format!("0_{full}"),
                replace_range,
            ));
        }
    }

    // Complete sibling / workspace `.gr` files for `./` and `@/` imports.
    if let Ok(current_path) = uri.to_file_path() {
        if let Some(dir) = current_path.parent() {
            let mut rel_files = Vec::new();
            collect_gr_files_shallow(dir, dir, &current_path, 0, &mut rel_files);
            for rel in rel_files {
                let candidate = format!("./{rel}");
                if candidate.starts_with(prefix) || rel.starts_with(prefix) {
                    out.push(import_path_completion_item(
                        candidate.clone(),
                        CompletionItemKind::FILE,
                        "local Grapheme module".to_string(),
                        None,
                        format!("1_{candidate}"),
                        replace_range,
                    ));
                }
            }
        }
        let project_root = grapheme_compiler::find_project_root(&current_path)
            .or_else(|| workspace_roots.first().cloned());
        if let Some(root) = project_root {
            let mut root_files = Vec::new();
            collect_gr_files_shallow(&root, &root, &current_path, 0, &mut root_files);
            for rel in root_files {
                let candidate = format!("@/{rel}");
                if candidate.starts_with(prefix) || rel.starts_with(prefix) {
                    out.push(import_path_completion_item(
                        candidate.clone(),
                        CompletionItemKind::FILE,
                        "project-root Grapheme module".to_string(),
                        None,
                        format!("2_{candidate}"),
                        replace_range,
                    ));
                }
            }
        }
    }
}

fn collect_gr_files_shallow(
    base: &Path,
    dir: &Path,
    skip_self: &Path,
    depth: usize,
    out: &mut Vec<String>,
) {
    if depth > 3 || out.len() >= 64 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if matches!(name, ".git" | "target" | "node_modules" | ".grapheme")
                || name.starts_with('.')
            {
                continue;
            }
            collect_gr_files_shallow(base, &path, skip_self, depth + 1, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("gr")
            && path != skip_self
            && let Ok(rel) = path.strip_prefix(base)
        {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

fn complete_imported_file_members(
    uri: &Url,
    import_path: &str,
    prefix: &str,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    with_call_parens: bool,
    out: &mut Vec<CompletionItem>,
) {
    let Some(content) = read_imported_module_text(uri, import_path, open_docs, workspace_roots)
    else {
        return;
    };
    for sym in index_all_symbols(&content) {
        if sym.is_private
            || matches!(sym.kind_label, "test" | "proof")
            || !sym.name.starts_with(prefix)
        {
            continue;
        }
        let kind = symbol_kind_to_completion_kind(sym.kind_label);
        let is_callable = matches!(sym.kind_label, "query" | "mutation" | "task" | "iterator");
        let header = line_at(&content, sym.line as usize)
            .unwrap_or("")
            .trim()
            .trim_end_matches('{')
            .trim()
            .to_string();
        let params = extract_executable_params(&content, &sym.name);
        let insert_text = if with_call_parens && is_callable {
            named_call_snippet(&sym.name, &params)
        } else {
            sym.name.clone()
        };
        let insert_format = if with_call_parens && is_callable {
            Some(InsertTextFormat::SNIPPET)
        } else {
            None
        };
        let detail = if header.is_empty() {
            format!("{} from \"{import_path}\"", sym.kind_label)
        } else {
            header.clone()
        };
        out.push(CompletionItem {
            label: sym.name.clone(),
            kind: Some(kind),
            detail: Some(detail),
            documentation: Some(Documentation::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: format!("```grapheme\n{header}\n```\n\n*from `\"{import_path}\"`*"),
            })),
            sort_text: Some(format!("0_{}", sym.name)),
            insert_text: Some(insert_text),
            insert_text_format: insert_format,
            ..CompletionItem::default()
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn complete_member_access(
    text: &str,
    uri: &Url,
    receiver: &str,
    prefix: &str,
    enclosing: Option<&BlockKind>,
    imported_files: &HashMap<String, String>,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_caps: &CapabilityCatalog,
    out: &mut Vec<CompletionItem>,
) {
    // 1. `old.<field>` inside a `proof` block -> store fields of the proof's target!
    if receiver == "old" {
        let target = match enclosing {
            Some(BlockKind::Proof { target }) => Some(target.as_str()),
            _ => None,
        };
        let store_name = target.and_then(|t| resolve_store_for_target(text, t));
        for (field, ty) in extract_store_fields(text, store_name.as_deref()) {
            if field.starts_with(prefix) {
                out.push(CompletionItem {
                    label: field.clone(),
                    kind: Some(CompletionItemKind::FIELD),
                    detail: Some(format!("pre-state field `{field}: {ty}`")),
                    sort_text: Some(format!("0_{field}")),
                    insert_text: Some(field),
                    ..CompletionItem::default()
                });
            }
        }
        return;
    }

    // 1b. `claim.<column>` inside a relational query/mutation body.
    {
        let index = crate::database::index_databases(text);
        if let Some(BlockKind::Executable {
            store: Some(db),
            kind,
        }) = enclosing
            && matches!(kind.as_str(), "query" | "mutation")
            && index.databases.contains(db)
        {
            let mut columns = crate::database::columns_for_alias_or_table(&index, receiver);
            if columns.is_empty() {
                // Alias may differ from table name; offer every column on the database.
                for table in crate::database::tables_for_database(&index, db) {
                    columns.extend(table.columns);
                }
            }
            for (field, ty) in columns {
                if field.starts_with(prefix) {
                    out.push(CompletionItem {
                        label: field.clone(),
                        kind: Some(CompletionItemKind::FIELD),
                        detail: Some(format!("column `{field}: {ty}`")),
                        sort_text: Some(format!("0_{field}")),
                        insert_text: Some(field),
                        ..CompletionItem::default()
                    });
                }
            }
            if !out.is_empty() {
                return;
            }
        }
    }

    // 2. `$state.<field>` or `state.<field>` -> fields of enclosing/target store!
    if receiver == "$state" || receiver == "state" {
        let store_name = match enclosing {
            Some(BlockKind::Executable { store, .. } | BlockKind::View { store }) => store.clone(),
            Some(BlockKind::Test { target }) => target
                .as_deref()
                .and_then(|t| resolve_store_for_target(text, t)),
            Some(BlockKind::Proof { target }) => resolve_store_for_target(text, target),
            _ => None,
        };
        for (field, ty) in extract_store_fields(text, store_name.as_deref()) {
            if field.starts_with(prefix) {
                out.push(CompletionItem {
                    label: field.clone(),
                    kind: Some(CompletionItemKind::FIELD),
                    detail: Some(format!("store field `{field}: {ty}`")),
                    sort_text: Some(format!("0_{field}")),
                    insert_text: Some(field),
                    ..CompletionItem::default()
                });
            }
        }
        return;
    }

    // 3. Imported `.gr` namespace (`import h from "./helper.gr"` -> `h.`)
    if let Some(file_path) = imported_files.get(receiver) {
        complete_imported_file_members(
            uri,
            file_path,
            prefix,
            open_docs,
            workspace_roots,
            true,
            out,
        );
        return;
    }

    // 4. Built-in stdlib module (`http.`, `time.`, `url.`, `core.`, etc.)
    for spec in op_specs() {
        if spec.module == receiver && spec.op.starts_with(prefix) {
            out.push(CompletionItem {
                label: spec.op.to_string(),
                kind: Some(CompletionItemKind::FUNCTION),
                detail: Some(format!(
                    "({args}) -> {ret}",
                    args = signature_args_label(spec),
                    ret = signature_return_shape(spec)
                )),
                documentation: Some(Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: format!(
                        "**{}.{}**\n\n{}\n\n- args: `{}`\n- returns: `{}`\n- effect: `{}`",
                        spec.module,
                        spec.op,
                        signature_summary(spec),
                        signature_args_label(spec),
                        signature_return_shape(spec),
                        signature_effect_label(spec)
                    ),
                })),
                sort_text: Some(format!("0_{}", spec.op)),
                insert_text: Some(completion_insert_text(spec, true)),
                insert_text_format: Some(InsertTextFormat::SNIPPET),
                ..CompletionItem::default()
            });
        }
    }

    // 5. Mounted external capability module (`serve.`, `browser.`, etc.)
    out.extend(mounted_op_completions(
        mounted_caps,
        Some((receiver, prefix)),
    ));
}

#[allow(clippy::too_many_arguments)]
fn complete_named_args(
    text: &str,
    uri: &Url,
    module: Option<&str>,
    callee: &str,
    used: &BTreeSet<String>,
    prefix: &str,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_caps: &CapabilityCatalog,
    out: &mut Vec<CompletionItem>,
) {
    // 1. Built-in stdlib op (`module.op(...)`)
    if let Some(m) = module {
        if let Some(spec) = grapheme_signatures::find_op_spec(m, callee) {
            for (idx, arg) in spec.args.iter().enumerate() {
                if used.contains(arg.name) || !arg.name.starts_with(prefix) {
                    continue;
                }
                let req = if arg.required { "required" } else { "optional" };
                let ty = signature_arg_type_label(arg.ty);
                let placeholder = match ty {
                    "String" => "\"${1}\"",
                    "Boolean" => "${1:true}",
                    "Int" | "Float" | "Number" => "${1:0}",
                    "Object" => "{ ${1} }",
                    "Array" => "[${1}]",
                    _ => "${1}",
                };
                out.push(CompletionItem {
                    label: format!("{}:", arg.name),
                    kind: Some(CompletionItemKind::PROPERTY),
                    detail: Some(format!("{ty} ({req})")),
                    sort_text: Some(format!(
                        "0_{}_{idx:02}_{}",
                        if arg.required { "0" } else { "1" },
                        arg.name
                    )),
                    insert_text: Some(format!("{}: {placeholder}", arg.name)),
                    insert_text_format: Some(InsertTextFormat::SNIPPET),
                    ..CompletionItem::default()
                });
            }
            return;
        }
        // Mounted capability op
        let m_lc = m.to_ascii_lowercase();
        for cap_mod in mounted_caps.modules() {
            if cap_mod.module_id == m_lc
                && let Some(op) = cap_mod.ops.iter().find(|o| o.op == callee)
            {
                for (idx, arg) in op.args.iter().enumerate() {
                    if used.contains(&arg.name) || !arg.name.starts_with(prefix) {
                        continue;
                    }
                    let req = if arg.required { "required" } else { "optional" };
                    out.push(CompletionItem {
                        label: format!("{}:", arg.name),
                        kind: Some(CompletionItemKind::PROPERTY),
                        detail: Some(format!("{} ({req})", signature_arg_type_label(arg.ty))),
                        sort_text: Some(format!("0_{idx:02}_{}", arg.name)),
                        insert_text: Some(format!("{}: ${{1}}", arg.name)),
                        insert_text_format: Some(InsertTextFormat::SNIPPET),
                        ..CompletionItem::default()
                    });
                }
                return;
            }
        }
    }

    // 2. Imported `.gr` / `std::` namespace member (`strings.StartsWith(...)`).
    if let Some(m) = module {
        let imported_files = parse_imported_file_bindings(text);
        if let Some(import_path) = imported_files.get(m)
            && let Some(content) =
                read_imported_module_text(uri, import_path, open_docs, workspace_roots)
        {
            push_named_param_completions(&content, callee, used, prefix, out);
            if !out.is_empty() {
                return;
            }
        }
    }

    // 3. Named import (`StartsWith(...)` from `import { StartsWith } from "std::strings"`).
    let named_imports = parse_named_file_imports(text);
    if let Some((orig_name, import_path)) = named_imports.get(callee)
        && let Some(content) =
            read_imported_module_text(uri, import_path, open_docs, workspace_roots)
    {
        push_named_param_completions(&content, orig_name, used, prefix, out);
        if !out.is_empty() {
            return;
        }
    }

    // 4. User-defined executable (`Deposit(...)`, `Clamp(...)`, etc.)
    push_named_param_completions(text, callee, used, prefix, out);
}

fn push_named_param_completions(
    text: &str,
    callee: &str,
    used: &BTreeSet<String>,
    prefix: &str,
    out: &mut Vec<CompletionItem>,
) {
    for (idx, (pname, pty)) in extract_executable_params(text, callee)
        .into_iter()
        .enumerate()
    {
        let bare = pname.strip_prefix('$').unwrap_or(&pname);
        if used.contains(bare) || !bare.starts_with(prefix) {
            continue;
        }
        out.push(CompletionItem {
            label: format!("{bare}:"),
            kind: Some(CompletionItemKind::PROPERTY),
            detail: Some(format!("parameter `{bare}: {pty}`")),
            sort_text: Some(format!("0_{idx:02}_{bare}")),
            insert_text: Some(format!("{bare}: ${{1}}")),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            ..CompletionItem::default()
        });
    }
}

fn named_call_snippet(name: &str, params: &[(String, String)]) -> String {
    if params.is_empty() {
        return format!("{name}()");
    }
    let args = params
        .iter()
        .enumerate()
        .map(|(idx, (pname, _))| {
            let bare = pname.strip_prefix('$').unwrap_or(pname);
            format!("{bare}: ${}", idx + 1)
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("{name}({args})")
}

fn complete_types_and_targets(
    symbols: &[SymbolEntry],
    after: &str,
    line_kind: &str,
    prefix: &str,
    out: &mut Vec<CompletionItem>,
) {
    let want_targets = after == "on" && matches!(line_kind, "test" | "proof");
    let want_errors = after == "throws";
    let want_store = after == "on" && matches!(line_kind, "mutation" | "task" | "view" | "glyph");

    for sym in symbols {
        if !sym.name.starts_with(prefix) {
            continue;
        }
        let (include, rank) = if want_errors {
            (sym.kind_label == "error", "0")
        } else if want_targets {
            (
                matches!(
                    sym.kind_label,
                    "state"
                        | "state_machine"
                        | "struct"
                        | "query"
                        | "mutation"
                        | "task"
                        | "iterator"
                ),
                "0",
            )
        } else if want_store {
            let r = if sym.kind_label == "state" { "0" } else { "1" };
            (matches!(sym.kind_label, "state" | "struct" | "enum"), r)
        } else {
            (
                matches!(
                    sym.kind_label,
                    "struct" | "enum" | "state" | "error" | "state_machine"
                ),
                "0",
            )
        };
        if include {
            out.push(CompletionItem {
                label: sym.name.clone(),
                kind: Some(symbol_kind_to_completion_kind(sym.kind_label)),
                detail: Some(sym.kind_label.to_string()),
                sort_text: Some(format!("{rank}_{}", sym.name)),
                insert_text: Some(sym.name.clone()),
                ..CompletionItem::default()
            });
        }
    }

    if !want_targets && !want_errors {
        for ty in ["Int", "Float", "String", "Bool", "Any", "Object", "Json"] {
            if ty.starts_with(prefix) {
                out.push(CompletionItem {
                    label: ty.to_string(),
                    kind: Some(CompletionItemKind::TYPE_PARAMETER),
                    detail: Some("built-in type".to_string()),
                    sort_text: Some(format!("1_{ty}")),
                    insert_text: Some(ty.to_string()),
                    ..CompletionItem::default()
                });
            }
        }
    }
}

fn complete_proof_body(
    text: &str,
    target: &str,
    symbols: &[SymbolEntry],
    out: &mut Vec<CompletionItem>,
) {
    let target_kind = symbols
        .iter()
        .find(|s| s.name == target)
        .map(|s| s.kind_label)
        .unwrap_or("");

    let is_store = target_kind == "state";
    let is_sm = target_kind == "state_machine";
    let is_struct = target_kind == "struct";

    let mut clauses: Vec<(&str, &str, &str)> = Vec::new();
    if !is_sm && !is_struct {
        clauses.extend([
            (
                "pure",
                "pure",
                "Prove zero transitive side-effecting capability calls.",
            ),
            (
                "terminates",
                "terminates",
                "Prove bounded loops and recursion depth.",
            ),
            (
                "forbids",
                "forbids ${1:io, env}",
                "Prove target never transitively calls the listed capabilities.",
            ),
            (
                "allows_only",
                "allows_only ${1:http.get, json.parse}",
                "Prove every transitive capability call is within the allowlist.",
            ),
            (
                "never_throws",
                "never_throws",
                "Prove target has no declared error throws.",
            ),
            (
                "throws_only",
                "throws_only { ${1:AppError} }",
                "Prove target only throws errors in the given set.",
            ),
        ]);
    }
    if is_store || is_sm {
        clauses.extend([
            (
                "reachable",
                "reachable ${1:State}",
                "Prove a valid transition path reaches `<State>` from initial state.",
            ),
            (
                "never",
                "never ${1:From} -> ${2:To}",
                "Prove no transition path from `<From>` can ever reach `<To>`.",
            ),
            (
                "no_dead_states",
                "no_dead_states",
                "Prove all states are reachable and non-terminal states have outgoing edges.",
            ),
            (
                "all_transitions_valid",
                "all_transitions_valid",
                "Prove every mutation transition conforms to the declared `state_machine`.",
            ),
        ]);
    }
    if is_store || is_struct || target_kind.is_empty() {
        clauses.push((
            "invariant",
            "invariant ${1:balance >= 0}",
            "Prove predicate holds initially and inductively across all mutations (supports `old.field` & `old(expr)`).",
        ));
    }
    if !is_store && !is_sm && !is_struct {
        clauses.extend([
            (
                "requires",
                "requires ${1:n >= 0}",
                "Assume precondition for `ensures` clauses and caller composition.",
            ),
            (
                "ensures",
                "ensures ${1:result >= 0}",
                "Prove postcondition across all normal-return paths (supports `result`, `old.field`, `=>`).",
            ),
        ]);
    }

    for (idx, (label, snip, doc)) in clauses.into_iter().enumerate() {
        out.push(snippet_item(
            label,
            CompletionItemKind::KEYWORD,
            snip,
            doc,
            &format!("0_{idx:02}_{label}"),
        ));
    }

    // Add `old.` and `result` helpers plus target store fields / params / enum variants.
    out.push(snippet_item(
        "old(...)",
        CompletionItemKind::KEYWORD,
        "old(${1:balance})",
        "Pre-state expression evaluated immediately before a mutation.",
        "1_old",
    ));
    if !is_store && !is_sm && !is_struct {
        out.push(CompletionItem {
            label: "result".to_string(),
            kind: Some(CompletionItemKind::VARIABLE),
            detail: Some("return value of target executable".to_string()),
            sort_text: Some("1_result".to_string()),
            insert_text: Some("result".to_string()),
            ..CompletionItem::default()
        });
    }

    let store_name = resolve_store_for_target(text, target);
    for (field, ty) in extract_store_fields(text, store_name.as_deref()) {
        out.push(CompletionItem {
            label: field.clone(),
            kind: Some(CompletionItemKind::FIELD),
            detail: Some(format!("store field `{field}: {ty}`")),
            sort_text: Some(format!("2_{field}")),
            insert_text: Some(field),
            ..CompletionItem::default()
        });
    }
    for (param, ty) in extract_executable_params(text, target) {
        out.push(CompletionItem {
            label: param.clone(),
            kind: Some(CompletionItemKind::VARIABLE),
            detail: Some(format!("parameter `{param}: {ty}`")),
            sort_text: Some(format!("2_{param}")),
            insert_text: Some(param),
            ..CompletionItem::default()
        });
    }
    complete_enum_variants_for_store(text, store_name.as_deref(), "", out);
}

fn complete_test_body(
    text: &str,
    target: Option<&str>,
    symbols: &[SymbolEntry],
    out: &mut Vec<CompletionItem>,
) {
    let mut stmts = vec![
        (
            "assert",
            "assert ${1:cond}, \"${2:message}\"",
            "Assert condition is true.",
        ),
        (
            "let",
            "let ${1:out} = run(${2})",
            "Invoke target and bind return value.",
        ),
        (
            "run",
            "run ${1:Action}(${2})",
            "Run target executable or store mutation.",
        ),
        (
            "mock",
            "mock ${1:http.get} => ${2:{ status: 200 }}",
            "Mock a capability call within this test.",
        ),
        (
            "deny",
            "deny ${1:io.write}",
            "Deny a capability call within this test.",
        ),
        (
            "given",
            "given { ${1:field}: ${2:0} }",
            "Hydrate initial store or pipeline state.",
        ),
        (
            "forall",
            "forall ${1:x}: Int in ${2:0}..=${3:100} {\n    ${4:assert true}\n}",
            "Property-based test with automatic counterexample shrinking.",
        ),
        (
            "called",
            "called(${1:http.get})",
            "Count invocations of a capability during this test.",
        ),
        (
            "fails",
            "fails run(${1})",
            "Assert a run fails (assertion, policy, or error).",
        ),
        (
            "throws",
            "throws ${1:ErrType} run(${2})",
            "Assert a run fails with a specific error type.",
        ),
    ];

    let is_store = target.is_some_and(|t| {
        symbols
            .iter()
            .any(|s| s.name == t && s.kind_label == "state")
    });
    if is_store {
        stmts.insert(
            3,
            (
                "fuzz",
                "fuzz ${1:50} steps {\n    assert ${2:balance >= 0}\n}",
                "Random-walk store mutations and assert invariants after every step.",
            ),
        );
        stmts.insert(
            4,
            (
                "refused",
                "refused(${1:Action})",
                "Assert a store mutation or transition is refused.",
            ),
        );
    }

    for (idx, (label, snip, doc)) in stmts.into_iter().enumerate() {
        out.push(snippet_item(
            label,
            CompletionItemKind::KEYWORD,
            snip,
            doc,
            &format!("0_{idx:02}_{label}"),
        ));
    }

    if let Some(t) = target {
        let store_name = resolve_store_for_target(text, t);
        for (field, ty) in extract_store_fields(text, store_name.as_deref()) {
            out.push(CompletionItem {
                label: field.clone(),
                kind: Some(CompletionItemKind::FIELD),
                detail: Some(format!("store field `{field}: {ty}`")),
                sort_text: Some(format!("1_{field}")),
                insert_text: Some(field),
                ..CompletionItem::default()
            });
        }
        // Offer store mutations cleanly for `run <Mutation>` / `refused(<Mutation>)`
        if let Some(ref sname) = store_name {
            for m in extract_store_mutations(text, sname) {
                out.push(CompletionItem {
                    label: m.clone(),
                    kind: Some(CompletionItemKind::METHOD),
                    detail: Some(format!("mutation on {sname}")),
                    sort_text: Some(format!("1_{m}")),
                    insert_text: Some(m),
                    ..CompletionItem::default()
                });
            }
        }
        complete_enum_variants_for_store(text, store_name.as_deref(), "", out);
    }
}

fn complete_style_body(out: &mut Vec<CompletionItem>) {
    let props = [
        (
            "padding",
            "padding: ${1:16}",
            "Inner spacing (px or fluid length).",
        ),
        ("margin", "margin: ${1:0}", "Outer spacing."),
        (
            "gap",
            "gap: ${1:12}",
            "Spacing between flex/stack children.",
        ),
        (
            "background",
            "background: ${1:\"#ffffff\"}",
            "Background color or theme token.",
        ),
        ("color", "color: ${1:\"#111111\"}", "Foreground text color."),
        ("radius", "radius: ${1:8}", "Corner border radius."),
        ("border", "border: ${1:1}", "Border width/style."),
        ("width", "width: ${1:100%}", "Element width."),
        ("max_width", "max_width: ${1:960}", "Maximum element width."),
        ("height", "height: ${1:auto}", "Element height."),
        (
            "size",
            "size: ${1:16}",
            "Font size (px or fluid clamp/rem/vw).",
        ),
        ("weight", "weight: ${1:600}", "Font weight."),
        ("line_height", "line_height: ${1:1.5}", "Text line height."),
        ("align", "align: ${1:center}", "Cross-axis alignment."),
        (
            "justify",
            "justify: ${1:space_between}",
            "Main-axis justification.",
        ),
        (
            "visible",
            "visible: ${1:true}",
            "Responsive visibility toggle.",
        ),
        (
            "below",
            "below(${1:720}) {\n    ${2}\n}",
            "Responsive breakpoint override below viewport px.",
        ),
        (
            "hover",
            "hover {\n    ${1}\n}",
            "Hover state style override.",
        ),
        ("dark", "dark {\n    ${1}\n}", "Dark mode style override."),
    ];
    for (idx, (label, snip, doc)) in props.into_iter().enumerate() {
        out.push(snippet_item(
            label,
            CompletionItemKind::PROPERTY,
            snip,
            doc,
            &format!("0_{idx:02}_{label}"),
        ));
    }
}

fn complete_view_body(
    text: &str,
    store: Option<&str>,
    symbols: &[SymbolEntry],
    mounted_elements: Option<&ElementCatalog>,
    out: &mut Vec<CompletionItem>,
) {
    let builtin_els = [
        (
            "Column",
            "Column {\n    ${1}\n}",
            "Vertical flex container.",
        ),
        ("Row", "Row {\n    ${1}\n}", "Horizontal flex container."),
        ("Box", "Box {\n    ${1}\n}", "Generic container element."),
        (
            "Stack",
            "Stack {\n    ${1}\n}",
            "Layered Z-stack container.",
        ),
        ("Scroll", "Scroll {\n    ${1}\n}", "Scrollable container."),
        ("Text", "Text(\"${1:Hello}\")", "Text display element."),
        (
            "Button",
            "Button(label: \"${1:Click}\") {\n    on click: ${2:Action}\n}",
            "Interactive button.",
        ),
        (
            "TextField",
            "TextField(value: $${1:field}) {\n    on change: ${2:SetField}\n}",
            "Text input field.",
        ),
        (
            "style",
            "style {\n    ${1:padding: 16}\n}",
            "Inline style block.",
        ),
        ("on click", "on click: ${1:Action}", "Click event handler."),
        (
            "on change",
            "on change: ${1:Action}",
            "Input change event handler.",
        ),
        (
            "for",
            "for $${1:item} in $${2:items} key $${1:item} {\n    ${3}\n}",
            "Keyed list repetition.",
        ),
        (
            "if",
            "if ${1:cond} {\n    ${2}\n}",
            "Conditional view rendering.",
        ),
    ];
    let mut seen = BTreeSet::new();
    for (idx, (label, snip, doc)) in builtin_els.into_iter().enumerate() {
        seen.insert(label.to_string());
        out.push(snippet_item(
            label,
            CompletionItemKind::CLASS,
            snip,
            doc,
            &format!("0_{idx:02}_{label}"),
        ));
    }
    if let Some(cat) = mounted_elements {
        for el in cat.elements() {
            if seen.insert(el.name.clone()) {
                let snip = if el.children {
                    format!("{} {{\n    ${{1}}\n}}", el.name)
                } else if el.content {
                    format!("{}(\"${{1}}\")", el.name)
                } else {
                    format!("{}(${{1}})", el.name)
                };
                out.push(snippet_item(
                    &el.name,
                    CompletionItemKind::CLASS,
                    &snip,
                    &format!("Mounted catalog UI element (role: `{}`).", el.role),
                    &format!("1_{}", el.name),
                ));
            }
        }
    }
    for (field, ty) in extract_store_fields(text, store) {
        out.push(CompletionItem {
            label: format!("${field}"),
            kind: Some(CompletionItemKind::FIELD),
            detail: Some(format!("store field `{field}: {ty}`")),
            sort_text: Some(format!("2_{field}")),
            insert_text: Some(format!("${field}")),
            ..CompletionItem::default()
        });
    }
    for sym in symbols {
        if matches!(sym.kind_label, "view" | "mutation" | "task") {
            out.push(CompletionItem {
                label: sym.name.clone(),
                kind: Some(symbol_kind_to_completion_kind(sym.kind_label)),
                detail: Some(sym.kind_label.to_string()),
                sort_text: Some(format!("2_{}", sym.name)),
                insert_text: Some(sym.name.clone()),
                ..CompletionItem::default()
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn complete_executable_body(
    text: &str,
    uri: &Url,
    line_num: usize,
    exec_kind: &str,
    store: Option<&str>,
    symbols: &[SymbolEntry],
    imported_stdlib: &BTreeSet<String>,
    imported_files: &HashMap<String, String>,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_caps: &CapabilityCatalog,
    out: &mut Vec<CompletionItem>,
) {
    // 1. Store-specific statements first when inside a store mutation/task!
    if store.is_some() && matches!(exec_kind, "mutation" | "task") {
        out.push(snippet_item(
            "apply",
            CompletionItemKind::KEYWORD,
            "apply { ${1:field}: ${2:value} }",
            "Commit field updates to the store.",
            "0_00_apply",
        ));
        out.push(snippet_item(
            "transition",
            CompletionItemKind::KEYWORD,
            "transition $${1:status} -> ${2:NextState}",
            "Validate and transition a state_machine lifecycle field.",
            "0_01_transition",
        ));
    }

    // 2. Core statement/control keywords.
    let kws = [
        (
            "assert",
            "assert ${1:cond}, \"${2:message}\"",
            "Fail fast if condition is false (also feeds static prover).",
        ),
        ("let", "let ${1:name} = ${2:expr}", "Bind a local variable."),
        ("if", "if ${1:cond} {\n    ${2}\n}", "Conditional branch."),
        (
            "match",
            "match ${1:expr} {\n    ${2:_} => ${3}\n}",
            "Pattern match.",
        ),
        (
            "return",
            "return ${1:value}",
            "Return a value from this executable.",
        ),
        (
            "fail",
            "fail ${1:ErrorType} { ${2:message}: \"${3:failed}\" }",
            "Fail with a typed error.",
        ),
    ];
    for (idx, (label, snip, doc)) in kws.into_iter().enumerate() {
        out.push(snippet_item(
            label,
            CompletionItemKind::KEYWORD,
            snip,
            doc,
            &format!("0_1{idx}_{label}"),
        ));
    }

    // 3. Local bindings & store fields.
    complete_locals_and_store_fields(
        text,
        line_num,
        Some(&BlockKind::Executable {
            kind: exec_kind.to_string(),
            store: store.map(ToString::to_string),
        }),
        out,
    );

    // 3b. Relational query/mutation bodies: tables, columns, and clause keywords.
    if matches!(exec_kind, "query" | "mutation")
        && let Some(db_name) = store
        && crate::database::index_databases(text)
            .databases
            .contains(db_name)
    {
        complete_database_body(text, db_name, out);
    }

    // 4. Imported stdlib modules & imported `.gr` file namespaces (ranked right at the top!).
    for m in imported_stdlib {
        out.push(CompletionItem {
            label: m.clone(),
            kind: Some(CompletionItemKind::MODULE),
            detail: Some(format!("imported module `grapheme/{m}`")),
            sort_text: Some(format!("1_mod_{m}")),
            insert_text: Some(format!("{m}.")),
            ..CompletionItem::default()
        });
    }
    for (ns, path) in imported_files {
        out.push(CompletionItem {
            label: ns.clone(),
            kind: Some(CompletionItemKind::MODULE),
            detail: Some(format!("imported module \"{path}\"")),
            sort_text: Some(format!("1_ns_{ns}")),
            insert_text: Some(format!("{ns}.")),
            ..CompletionItem::default()
        });
    }

    // 5. User-defined executables in this file.
    for sym in symbols {
        if matches!(sym.kind_label, "query" | "mutation" | "task" | "iterator") {
            out.push(CompletionItem {
                label: sym.name.clone(),
                kind: Some(CompletionItemKind::FUNCTION),
                detail: Some(sym.kind_label.to_string()),
                sort_text: Some(format!("2_fn_{}", sym.name)),
                insert_text: Some(format!("{}($0)", sym.name)),
                insert_text_format: Some(InsertTextFormat::SNIPPET),
                ..CompletionItem::default()
            });
        }
    }

    // 5b. Named imports from `.gr` / `std::` modules (`StartsWith`, `JsonValue`, ...).
    for (alias, (orig_name, import_path)) in parse_named_file_imports(text) {
        let Some(content) =
            read_imported_module_text(uri, &import_path, open_docs, workspace_roots)
        else {
            continue;
        };
        let Some(sym) = index_all_symbols(&content)
            .into_iter()
            .find(|s| s.name == orig_name)
        else {
            continue;
        };
        let header = line_at(&content, sym.line as usize)
            .unwrap_or("")
            .trim()
            .trim_end_matches('{')
            .trim()
            .to_string();
        let is_callable = matches!(sym.kind_label, "query" | "mutation" | "task" | "iterator");
        let params = extract_executable_params(&content, &orig_name);
        let insert_text = if is_callable {
            named_call_snippet(&alias, &params)
        } else {
            alias.clone()
        };
        out.push(CompletionItem {
            label: alias.clone(),
            kind: Some(symbol_kind_to_completion_kind(sym.kind_label)),
            detail: Some(if header.is_empty() {
                format!("{} from \"{import_path}\"", sym.kind_label)
            } else {
                header
            }),
            sort_text: Some(format!("1_imp_{alias}")),
            insert_text: Some(insert_text),
            insert_text_format: if is_callable {
                Some(InsertTextFormat::SNIPPET)
            } else {
                None
            },
            ..CompletionItem::default()
        });
    }

    // 6. Ops from ALREADY-IMPORTED stdlib modules (no flood from unimported modules!).
    for spec in op_specs() {
        if imported_stdlib.contains(spec.module) {
            out.push(CompletionItem {
                label: format!("{}.{}", spec.module, spec.op),
                kind: Some(CompletionItemKind::FUNCTION),
                detail: Some(format!("returns {}", signature_return_shape(spec))),
                documentation: Some(Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: format!(
                        "{}\n\n- args: `{}`\n- returns: `{}`\n- effect: `{}`",
                        signature_summary(spec),
                        signature_args_label(spec),
                        signature_return_shape(spec),
                        signature_effect_label(spec)
                    ),
                })),
                sort_text: Some(format!("3_{}.{}", spec.module, spec.op)),
                insert_text: Some(completion_insert_text(spec, false)),
                insert_text_format: Some(InsertTextFormat::SNIPPET),
                ..CompletionItem::default()
            });
        }
    }

    // 7. Mounted external capability ops.
    out.extend(mounted_op_completions(mounted_caps, None));
}

fn complete_locals_and_store_fields(
    text: &str,
    line_num: usize,
    enclosing: Option<&BlockKind>,
    out: &mut Vec<CompletionItem>,
) {
    let mut seen = BTreeSet::new();
    // Scan backwards inside enclosing function for `let <name>` and header params.
    let lines: Vec<&str> = text.lines().collect();
    let mut depth = 0i32;
    let mut header_line = None;
    for i in (0..=line_num.min(lines.len().saturating_sub(1))).rev() {
        let trimmed = lines[i].trim_start();
        if depth == 0
            && let Some(rest) = trimmed.strip_prefix("let ")
            && let Some(name) = rest.split(['=', ' ', ':']).next()
            && is_ident(name)
            && seen.insert(name.to_string())
        {
            out.push(CompletionItem {
                label: name.to_string(),
                kind: Some(CompletionItemKind::VARIABLE),
                detail: Some("local binding".to_string()),
                sort_text: Some(format!("0_local_{name}")),
                insert_text: Some(name.to_string()),
                ..CompletionItem::default()
            });
        }
        let opens = lines[i].chars().filter(|&c| c == '{').count() as i32;
        let closes = lines[i].chars().filter(|&c| c == '}').count() as i32;
        depth += closes - opens;
        if depth < 0 {
            header_line = Some(lines[i]);
            break;
        }
    }

    if let Some(hdr) = header_line {
        for (pname, pty) in parse_params_from_header_line(hdr) {
            if seen.insert(pname.clone()) {
                out.push(CompletionItem {
                    label: pname.clone(),
                    kind: Some(CompletionItemKind::VARIABLE),
                    detail: Some(format!("parameter `{pname}: {pty}`")),
                    sort_text: Some(format!("0_param_{pname}")),
                    insert_text: Some(pname),
                    ..CompletionItem::default()
                });
            }
        }
    }

    let store_name = match enclosing {
        Some(BlockKind::Executable { store, .. } | BlockKind::View { store }) => store.as_deref(),
        Some(BlockKind::Test { target }) => target.as_deref(),
        Some(BlockKind::Proof { target }) => Some(target.as_str()),
        _ => None,
    };
    let resolved_store = store_name.and_then(|t| resolve_store_for_target(text, t));
    for (field, ty) in extract_store_fields(text, resolved_store.as_deref()) {
        let with_dollar = format!("${field}");
        if seen.insert(with_dollar.clone()) {
            out.push(CompletionItem {
                label: with_dollar.clone(),
                kind: Some(CompletionItemKind::FIELD),
                detail: Some(format!("store field `{field}: {ty}`")),
                sort_text: Some(format!("0_field_{field}")),
                insert_text: Some(with_dollar),
                ..CompletionItem::default()
            });
        }
    }
}

fn complete_enum_variants_for_store(
    text: &str,
    _store: Option<&str>,
    prefix: &str,
    out: &mut Vec<CompletionItem>,
) {
    for (enum_name, variants) in extract_all_enums(text) {
        for v in variants {
            if v.starts_with(prefix) {
                out.push(CompletionItem {
                    label: v.clone(),
                    kind: Some(CompletionItemKind::ENUM_MEMBER),
                    detail: Some(format!("variant of `{enum_name}`")),
                    sort_text: Some(format!("0_{v}")),
                    insert_text: Some(v),
                    ..CompletionItem::default()
                });
            }
        }
    }
}

fn snippet_item(
    label: &str,
    kind: CompletionItemKind,
    insert: &str,
    doc: &str,
    sort: &str,
) -> CompletionItem {
    CompletionItem {
        label: label.to_string(),
        kind: Some(kind),
        documentation: Some(Documentation::String(doc.to_string())),
        sort_text: Some(sort.to_string()),
        insert_text: Some(insert.to_string()),
        insert_text_format: Some(InsertTextFormat::SNIPPET),
        ..CompletionItem::default()
    }
}

fn symbol_kind_to_completion_kind(kind_label: &str) -> CompletionItemKind {
    match kind_label {
        "query" | "mutation" | "task" | "iterator" | "glyph" | "subscription" | "test"
        | "proof" => CompletionItemKind::FUNCTION,
        "struct" | "state" | "error" => CompletionItemKind::STRUCT,
        "enum" => CompletionItemKind::ENUM,
        "state_machine" | "view" => CompletionItemKind::CLASS,
        "const" => CompletionItemKind::CONSTANT,
        "theme" | "style" => CompletionItemKind::COLOR,
        _ => CompletionItemKind::TEXT,
    }
}

fn parse_imported_stdlib_modules(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("import ")
            && let Some((_, after_from)) = rest.split_once(" from ")
        {
            let path = after_from.trim().trim_matches('"');
            if let Some(mod_name) = path.strip_prefix("grapheme/") {
                out.insert(mod_name.to_string());
            }
        }
    }
    out
}

fn extract_from_path_on_line(line: &str) -> Option<String> {
    let (_, after) = line.split_once(" from ")?;
    let trimmed = after.trim();
    let stripped = trimmed.strip_prefix('"')?;
    let end = stripped.find('"')?;
    Some(stripped[..end].to_string())
}

pub(crate) fn read_imported_module_text(
    uri: &Url,
    import_path: &str,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
) -> Option<String> {
    if let Some(source) = stdlib::read_import_source(import_path) {
        return Some(source);
    }
    if let Ok(current_path) = uri.to_file_path() {
        let target_path = if let Some(rel) = import_path.strip_prefix("@/") {
            let root = grapheme_compiler::find_project_root(&current_path)
                .or_else(|| workspace_roots.first().cloned())?;
            root.join(rel)
        } else {
            current_path.parent()?.join(import_path)
        };
        let target_with_ext = if target_path.extension().is_none() {
            target_path.with_extension("gr")
        } else {
            target_path
        };
        if let Ok(target_url) = Url::from_file_path(&target_with_ext)
            && let Some(buf) = open_docs.get(&target_url)
        {
            return Some(buf.clone());
        }
        if let Ok(disk) = std::fs::read_to_string(&target_with_ext) {
            return Some(disk);
        }
    }
    read_imported_file_text(uri, import_path)
}

/// Resolve a proof/test target name to the underlying `state` store name (either the store
/// itself or the store targeted by a mutation/task `on <Store>`).
pub(crate) fn resolve_store_for_target(text: &str, target: &str) -> Option<String> {
    for line in text.lines() {
        let t = line.trim();
        let t = t.strip_prefix("private ").unwrap_or(t);
        if let Some(rest) = t.strip_prefix("state ")
            && rest.split_whitespace().next() == Some(target)
        {
            return Some(target.to_string());
        }
        for kw in ["mutation ", "task ", "query ", "view "] {
            if let Some(rest) = t.strip_prefix(kw) {
                let name = rest.split(['(', ' ', '{']).next().unwrap_or("");
                if name == target {
                    let tokens: Vec<&str> = rest.split_whitespace().collect();
                    if let Some(on_pos) = tokens.iter().position(|&tok| tok == "on")
                        && let Some(store) = tokens.get(on_pos + 1)
                    {
                        return Some((*store).to_string());
                    }
                }
            }
        }
    }
    None
}

pub(crate) fn extract_store_fields(text: &str, store_name: Option<&str>) -> Vec<(String, String)> {
    let Some(target) = store_name else {
        return Vec::new();
    };
    let mut in_store = false;
    let mut depth = 0i32;
    let mut fields = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        let no_priv = trimmed.strip_prefix("private ").unwrap_or(trimmed);
        if !in_store {
            let rest = no_priv
                .strip_prefix("state ")
                .or_else(|| no_priv.strip_prefix("struct "));
            if let Some(rest) = rest
                && stdlib::bare_symbol_name(rest.split([' ', '{']).next().unwrap_or("")) == target
                && let Some(open_idx) = line.find('{')
            {
                let after_open = &line[open_idx + 1..];
                if let Some(close_idx) = after_open.find('}') {
                    // Single-line `state Counter { count: Int = 0, name: String = "" }`
                    for part in after_open[..close_idx].split([',', ';']) {
                        let part = part.trim();
                        if let Some((lhs, rhs)) = part.split_once(':') {
                            let fname = lhs
                                .trim()
                                .trim_start_matches("transient ")
                                .trim_end_matches('?');
                            let ftype = rhs.split('=').next().unwrap_or("").trim();
                            if is_ident(fname) && !ftype.is_empty() {
                                fields.push((fname.to_string(), ftype.to_string()));
                            }
                        }
                    }
                    break;
                }
                in_store = true;
                depth = 1;
            }
            continue;
        }
        let opens = line.chars().filter(|&c| c == '{').count() as i32;
        let closes = line.chars().filter(|&c| c == '}').count() as i32;
        if depth == 1
            && !trimmed.starts_with("//")
            && !trimmed.starts_with('}')
            && let Some((lhs, rhs)) = trimmed.split_once(':')
        {
            let fname = lhs
                .trim()
                .trim_start_matches("transient ")
                .trim_end_matches('?');
            let ftype = rhs
                .split('=')
                .next()
                .unwrap_or("")
                .trim()
                .trim_end_matches(',');
            if is_ident(fname) && !ftype.is_empty() {
                fields.push((fname.to_string(), ftype.to_string()));
            }
        }
        depth += opens - closes;
        if depth <= 0 {
            break;
        }
    }
    fields
}

pub(crate) fn extract_store_mutations(text: &str, store_name: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        let t = t.strip_prefix("private ").unwrap_or(t);
        for kw in ["mutation ", "task "] {
            if let Some(rest) = t.strip_prefix(kw) {
                let name = rest.split(['(', ' ', '{']).next().unwrap_or("");
                let tokens: Vec<&str> = rest.split_whitespace().collect();
                if let Some(on_pos) = tokens.iter().position(|&tok| tok == "on")
                    && tokens.get(on_pos + 1).copied() == Some(store_name)
                    && is_ident(name)
                {
                    out.push(name.to_string());
                }
            }
        }
    }
    out
}

pub(crate) fn extract_executable_params(text: &str, name: &str) -> Vec<(String, String)> {
    for line in text.lines() {
        let t = line.trim();
        let t = t.strip_prefix("private ").unwrap_or(t);
        for kw in ["query ", "mutation ", "task ", "iterator "] {
            if let Some(rest) = t.strip_prefix(kw) {
                let fn_name =
                    stdlib::bare_symbol_name(rest.split(['(', ' ', '{']).next().unwrap_or(""));
                if fn_name == name {
                    return parse_params_from_header_line(line);
                }
            }
        }
    }
    Vec::new()
}

pub(crate) fn parse_params_from_header_line(line: &str) -> Vec<(String, String)> {
    let Some(open) = line.find('(') else {
        return Vec::new();
    };
    let Some(close) = line[open + 1..].find(')') else {
        return Vec::new();
    };
    let inside = &line[open + 1..open + 1 + close];
    let mut params = Vec::new();
    for part in split_top_level_commas(inside) {
        let part = part.trim();
        if let Some((pname, pty)) = part.split_once(':') {
            let pname = pname.trim();
            let pty = pty.split('=').next().unwrap_or("").trim();
            if !pname.is_empty() && !pty.is_empty() {
                params.push((pname.to_string(), pty.to_string()));
            }
        }
    }
    params
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    for (idx, ch) in input.char_indices() {
        match ch {
            '<' => angle += 1,
            '>' => angle -= 1,
            '(' => paren += 1,
            ')' => paren -= 1,
            '[' => bracket += 1,
            ']' => bracket -= 1,
            ',' if angle == 0 && paren == 0 && bracket == 0 => {
                parts.push(&input[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

pub(crate) fn extract_all_enums(text: &str) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    let mut cur_enum: Option<(String, Vec<String>)> = None;
    for line in text.lines() {
        let t = line.trim();
        let no_priv = t.strip_prefix("private ").unwrap_or(t);
        if let Some(rest) = no_priv.strip_prefix("enum ") {
            let name =
                stdlib::bare_symbol_name(rest.split([' ', '{']).next().unwrap_or("")).to_string();
            if is_ident(&name) {
                let mut variants = Vec::new();
                if let Some(open) = rest.find('{') {
                    let body = if let Some(close) = rest[open + 1..].find('}') {
                        let chunk = &rest[open + 1..open + 1 + close];
                        for v in chunk.split([',', ' ']) {
                            let v = v.trim();
                            if is_ident(v) {
                                variants.push(v.to_string());
                            }
                        }
                        out.push((name, variants));
                        continue;
                    } else {
                        &rest[open + 1..]
                    };
                    for v in body.split([',', ' ']) {
                        let v = v.trim();
                        if is_ident(v) {
                            variants.push(v.to_string());
                        }
                    }
                    cur_enum = Some((name, variants));
                    continue;
                }
            }
        } else if let Some((ref name, ref mut variants)) = cur_enum {
            let chunk = t.split('}').next().unwrap_or(t);
            for v in chunk.split([',', ' ']) {
                let v = v.trim();
                if is_ident(v) {
                    variants.push(v.to_string());
                }
            }
            if t.contains('}') {
                out.push((name.clone(), variants.clone()));
                cur_enum = None;
            }
        }
    }
    out
}

fn complete_database_body(text: &str, database: &str, out: &mut Vec<CompletionItem>) {
    let index = crate::database::index_databases(text);
    for (idx, kw) in [
        "from",
        "join",
        "left",
        "where",
        "order",
        "take",
        "skip",
        "select",
        "insert",
        "update",
        "delete",
        "set",
        "returning",
    ]
    .into_iter()
    .enumerate()
    {
        out.push(CompletionItem {
            label: kw.to_string(),
            kind: Some(CompletionItemKind::KEYWORD),
            detail: Some("relational clause".to_string()),
            sort_text: Some(format!("0_db_{idx:02}_{kw}")),
            insert_text: Some(kw.to_string()),
            ..CompletionItem::default()
        });
    }
    for table in crate::database::tables_for_database(&index, database) {
        out.push(CompletionItem {
            label: table.name.clone(),
            kind: Some(CompletionItemKind::CLASS),
            detail: Some(format!(
                "table `{}.{}` (`{}` key `{}`)",
                table.database, table.name, table.row_type, table.key_field
            )),
            sort_text: Some(format!("1_{}", table.name)),
            insert_text: Some(table.name.clone()),
            ..CompletionItem::default()
        });
        for (column, ty) in table.columns {
            out.push(CompletionItem {
                label: column.clone(),
                kind: Some(CompletionItemKind::FIELD),
                detail: Some(format!("column `{}.{column}: {ty}`", table.name)),
                sort_text: Some(format!("2_{column}")),
                insert_text: Some(column),
                ..CompletionItem::default()
            });
        }
    }
}

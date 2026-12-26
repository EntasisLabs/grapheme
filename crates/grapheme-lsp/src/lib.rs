//! Grapheme language server library.
//!
//! Implements diagnostics, completion, formatting, and symbol/navigation features
//! for Grapheme source files over LSP.

mod completion;
mod database;
mod diagnostics;
mod semantic_tokens;
mod stdlib;
mod syntax_ext;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use grapheme_signatures::{
    ArgType, HOST_ENVELOPE_SCHEMA, OpSpec, find_op_spec, host_envelope_output_fields,
    op_output_object_fields, op_uses_host_envelope,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer, LspService, Server};

struct Backend {
    client: Client,
    documents: Mutex<HashMap<Url, String>>,
    workspace_roots: Mutex<Vec<Url>>,
}

#[derive(Clone, Debug)]
pub(crate) struct SymbolEntry {
    pub(crate) name: String,
    pub(crate) kind_label: &'static str,
    pub(crate) is_private: bool,
    pub(crate) line: u32,
    pub(crate) start_char: u32,
    pub(crate) end_char: u32,
}

#[derive(Clone, Copy)]
enum DefinitionKind {
    Glyph,
    Query,
    Mutation,
    Iterator,
    Subscription,
    Test,
    Proof,
}

#[derive(Clone)]
struct DefinitionIndex {
    name: String,
    #[allow(dead_code)]
    kind: DefinitionKind,
    line: u32,
    start_char: u32,
    end_char: u32,
}

#[derive(Clone)]
struct ExecutableSignatureIndex {
    name: String,
    input_type: String,
    output_type: Option<String>,
}

impl Backend {
    fn new(client: Client) -> Self {
        Self {
            client,
            documents: Mutex::new(HashMap::new()),
            workspace_roots: Mutex::new(Vec::new()),
        }
    }

    async fn validate_and_publish(&self, uri: Url, text: String) {
        let roots = self.workspace_roots.lock().await.clone();
        let open_docs = self.documents.lock().await.clone();
        let root_paths: Vec<PathBuf> = roots
            .iter()
            .filter_map(|url| url.to_file_path().ok())
            .collect();

        if syntax_ext::is_syntax_schema_uri(&uri) {
            let mut diagnostics = syntax_ext::diagnostics_for_syntax_schema(&text);
            let (_, _, _, syntax_diags) =
                load_mounted_catalogs_for_uri_with_docs(&uri, &roots, &open_docs);
            diagnostics.extend(syntax_diags);
            self.client
                .publish_diagnostics(uri.clone(), diagnostics, None)
                .await;
            // Hot-reload open `.gr` buffers that depend on `syntax.gr`.
            for (other_uri, other_text) in &open_docs {
                if other_uri == &uri || syntax_ext::is_syntax_schema_uri(other_uri) {
                    continue;
                }
                let (mounted_elements, mounted_caps, mounted_syntax, syntax_diags) =
                    load_mounted_catalogs_for_uri_with_docs(other_uri, &roots, &open_docs);
                let mut other_diags = diagnostics_for_source_at_with_syntax(
                    other_text,
                    other_uri.to_file_path().ok(),
                    &open_docs,
                    &root_paths,
                    mounted_elements,
                    mounted_caps,
                    mounted_syntax,
                );
                other_diags.extend(syntax_diags);
                self.client
                    .publish_diagnostics(other_uri.clone(), other_diags, None)
                    .await;
            }
            return;
        }

        let (mounted_elements, mounted_caps, mounted_syntax, syntax_diags) =
            load_mounted_catalogs_for_uri_with_docs(&uri, &roots, &open_docs);
        let mut diagnostics = diagnostics_for_source_at_with_syntax(
            &text,
            uri.to_file_path().ok(),
            &open_docs,
            &root_paths,
            mounted_elements,
            mounted_caps,
            mounted_syntax,
        );
        diagnostics.extend(syntax_diags);

        self.client
            .publish_diagnostics(uri, diagnostics, None)
            .await;
    }

    async fn all_documents_for_index(&self) -> HashMap<Url, String> {
        let roots = self.workspace_roots.lock().await.clone();
        let mut docs = load_workspace_documents(&roots);

        // Open buffers are source of truth over on-disk snapshots.
        let open_docs = self.documents.lock().await.clone();
        for (uri, text) in open_docs {
            docs.insert(uri, text);
        }

        docs
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let roots = workspace_roots_from_initialize(&params);
        *self.workspace_roots.lock().await = roots;

        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: "grapheme-lsp".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(
                    TextDocumentSyncKind::FULL,
                )),
                semantic_tokens_provider: Some(
                    SemanticTokensServerCapabilities::SemanticTokensOptions(
                        SemanticTokensOptions {
                            work_done_progress_options: WorkDoneProgressOptions {
                                work_done_progress: None,
                            },
                            legend: semantic_tokens::legend(),
                            range: Some(false),
                            full: Some(SemanticTokensFullOptions::Bool(true)),
                        },
                    ),
                ),
                document_formatting_provider: Some(OneOf::Left(true)),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(vec![
                        ".".to_string(),
                        ":".to_string(),
                        "(".to_string(),
                        "\"".to_string(),
                        "$".to_string(),
                        ">".to_string(),
                    ]),
                    ..CompletionOptions::default()
                }),
                references_provider: Some(OneOf::Left(true)),
                rename_provider: Some(OneOf::Left(true)),
                signature_help_provider: Some(SignatureHelpOptions {
                    trigger_characters: Some(vec!["(".to_string(), ",".to_string()]),
                    retrigger_characters: Some(vec![",".to_string()]),
                    work_done_progress_options: WorkDoneProgressOptions {
                        work_done_progress: None,
                    },
                }),
                definition_provider: Some(OneOf::Left(true)),
                document_symbol_provider: Some(OneOf::Left(true)),
                code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
                code_lens_provider: Some(CodeLensOptions {
                    resolve_provider: Some(false),
                }),
                ..ServerCapabilities::default()
            },
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.client
            .log_message(MessageType::INFO, "Grapheme LSP initialized")
            .await;
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri;
        let text = params.text_document.text;

        self.documents
            .lock()
            .await
            .insert(uri.clone(), text.clone());
        self.validate_and_publish(uri, text).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri;

        if let Some(change) = params.content_changes.into_iter().next() {
            let text = change.text;
            self.documents
                .lock()
                .await
                .insert(uri.clone(), text.clone());
            self.validate_and_publish(uri, text).await;
        }
    }

    async fn formatting(&self, params: DocumentFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        let uri = params.text_document.uri;
        let text = {
            let docs = self.documents.lock().await;
            match docs.get(&uri) {
                Some(content) => content.clone(),
                None => return Ok(None),
            }
        };

        let formatted = simple_format(&text);
        if formatted == text {
            return Ok(None);
        }

        Ok(Some(vec![TextEdit {
            range: full_document_range(&text),
            new_text: formatted,
        }]))
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let open_docs = self.documents.lock().await.clone();
        let Some(text) = open_docs.get(&uri).cloned() else {
            return Ok(None);
        };
        let roots = self.workspace_roots.lock().await.clone();
        let (_, mounted_caps, mounted_syntax, _) =
            load_mounted_catalogs_for_uri_with_docs(&uri, &roots, &open_docs);
        if let Some(md) = syntax_ext::hover_for_extension(&text, position, &mounted_syntax) {
            return Ok(Some(markdown_hover(md)));
        }
        let root_paths: Vec<PathBuf> = roots
            .iter()
            .filter_map(|url| url.to_file_path().ok())
            .collect();

        Ok(hover_for_source(
            &text,
            &uri,
            position,
            &open_docs,
            &root_paths,
            &mounted_caps,
        ))
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;

        let open_docs = self.documents.lock().await.clone();
        let Some(text) = open_docs.get(&uri).cloned() else {
            return Ok(None);
        };
        let roots = self.workspace_roots.lock().await.clone();
        let (mounted_elements, mounted_caps, mounted_syntax, _) =
            load_mounted_catalogs_for_uri_with_docs(&uri, &roots, &open_docs);
        let root_paths: Vec<PathBuf> = roots
            .iter()
            .filter_map(|url| url.to_file_path().ok())
            .collect();
        let is_schema = syntax_ext::is_syntax_schema_uri(&uri);

        let items = completion::context_aware_completions_with_syntax(
            &text,
            &uri,
            position,
            &open_docs,
            &root_paths,
            mounted_elements.as_ref(),
            &mounted_caps,
            &mounted_syntax,
            is_schema,
        );

        if items.is_empty() {
            return Ok(None);
        }

        Ok(Some(CompletionResponse::Array(items)))
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let docs_snapshot = self.all_documents_for_index().await;
        let roots = self.workspace_roots.lock().await.clone();
        if let Some(text) = docs_snapshot.get(&uri) {
            let (_, _, mounted_syntax, _) =
                load_mounted_catalogs_for_uri_with_docs(&uri, &roots, &docs_snapshot);
            if let Some(loc) =
                syntax_ext::goto_definition_for_extension(&uri, text, position, &mounted_syntax)
            {
                return Ok(Some(GotoDefinitionResponse::Scalar(loc)));
            }
        }
        let root_paths: Vec<PathBuf> = roots
            .iter()
            .filter_map(|url| url.to_file_path().ok())
            .collect();

        Ok(goto_definition_in_docs(
            &uri,
            position,
            &docs_snapshot,
            &root_paths,
        ))
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let uri = params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        let include_declaration = params.context.include_declaration;

        let docs_snapshot = self.all_documents_for_index().await;
        let Some(current_text) = docs_snapshot.get(&uri).cloned() else {
            return Ok(None);
        };

        let Some(line) = line_at(&current_text, position.line as usize) else {
            return Ok(None);
        };
        let Some(symbol) = symbol_at_position(line, position.character as usize) else {
            return Ok(None);
        };

        let declaration_range = index_definitions(&current_text)
            .into_iter()
            .find(|d| d.name == symbol)
            .map(|d| definition_range(&d));

        let mut locations = Vec::new();
        for (doc_uri, doc_text) in docs_snapshot {
            for range in symbol_occurrences(&doc_text, &symbol) {
                if !include_declaration
                    && doc_uri == uri
                    && declaration_range
                        .as_ref()
                        .is_some_and(|decl| ranges_equal(decl, &range))
                {
                    continue;
                }

                locations.push(Location {
                    uri: doc_uri.clone(),
                    range,
                });
            }
        }

        if locations.is_empty() {
            return Ok(None);
        }

        Ok(Some(locations))
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        let uri = params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        let new_name = params.new_name;

        if !is_ident(&new_name) {
            return Ok(None);
        }

        let docs_snapshot = self.all_documents_for_index().await;
        let Some(current_text) = docs_snapshot.get(&uri).cloned() else {
            return Ok(None);
        };

        let Some(line) = line_at(&current_text, position.line as usize) else {
            return Ok(None);
        };
        let Some(symbol) = symbol_at_position(line, position.character as usize) else {
            return Ok(None);
        };

        let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
        for (doc_uri, doc_text) in docs_snapshot {
            let edits = symbol_occurrences(&doc_text, &symbol)
                .into_iter()
                .map(|range| TextEdit {
                    range,
                    new_text: new_name.clone(),
                })
                .collect::<Vec<_>>();

            if !edits.is_empty() {
                changes.insert(doc_uri, edits);
            }
        }

        if changes.is_empty() {
            return Ok(None);
        }

        Ok(Some(WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        }))
    }

    #[allow(deprecated)]
    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let uri = params.text_document.uri;
        let text = {
            let docs = self.documents.lock().await;
            match docs.get(&uri) {
                Some(content) => content.clone(),
                None => return Ok(None),
            }
        };

        let symbols = index_all_symbols(&text)
            .into_iter()
            .map(|sym| {
                let line_text = text_line(&text, sym.line as usize).unwrap_or("");
                let line_end = line_len(line_text);
                let range = Range {
                    start: Position {
                        line: sym.line,
                        character: sym.start_char,
                    },
                    end: Position {
                        line: sym.line,
                        character: sym.end_char.max(line_end),
                    },
                };

                SymbolInformation {
                    name: sym.name,
                    kind: symbol_kind_for_label(sym.kind_label),
                    tags: None,
                    deprecated: None,
                    location: Location {
                        uri: uri.clone(),
                        range,
                    },
                    container_name: Some(sym.kind_label.to_string()),
                }
            })
            .collect::<Vec<_>>();

        Ok(Some(DocumentSymbolResponse::Flat(symbols)))
    }

    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>> {
        let uri = params.text_document.uri;
        let text = {
            let docs = self.documents.lock().await;
            match docs.get(&uri) {
                Some(content) => content.clone(),
                None => return Ok(None),
            }
        };
        let roots = self.workspace_roots.lock().await.clone();
        let open_docs = self.documents.lock().await.clone();
        let (mounted_elements, mounted_caps, mounted_syntax, _) =
            load_mounted_catalogs_for_uri_with_docs(&uri, &roots, &open_docs);
        let root_paths: Vec<PathBuf> = roots
            .iter()
            .filter_map(|url| url.to_file_path().ok())
            .collect();
        let lenses = code_lens_for_source_at_with_syntax(
            &text,
            uri.to_file_path().ok(),
            &open_docs,
            &root_paths,
            mounted_elements,
            mounted_caps,
            mounted_syntax,
        );
        Ok(Some(lenses))
    }

    async fn signature_help(&self, params: SignatureHelpParams) -> Result<Option<SignatureHelp>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let open_docs = self.documents.lock().await.clone();
        let Some(text) = open_docs.get(&uri).cloned() else {
            return Ok(None);
        };
        let roots = self.workspace_roots.lock().await.clone();
        let (_, mounted_caps) = load_mounted_catalogs_for_uri(&uri, &roots);
        let root_paths: Vec<PathBuf> = roots
            .iter()
            .filter_map(|url| url.to_file_path().ok())
            .collect();

        Ok(signature_help_for_source(
            &text,
            &uri,
            position,
            &open_docs,
            &root_paths,
            &mounted_caps,
        ))
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        let uri = params.text_document.uri;
        let line_number = params.range.start.line as usize;

        let text = {
            let docs = self.documents.lock().await;
            match docs.get(&uri) {
                Some(content) => content.clone(),
                None => return Ok(None),
            }
        };

        let mut actions =
            diagnostics::build_code_actions(&uri, &text, params.range, &params.context.diagnostics);

        let existing_defs = index_definitions(&text)
            .into_iter()
            .map(|d| d.name)
            .collect::<std::collections::HashSet<_>>();

        let missing_targets = missing_if_branch_targets_at_line(&text, line_number, &existing_defs);
        if !missing_targets.is_empty() {
            let (input_type, output_type) = enclosing_executable_signature(&text, line_number)
                .unwrap_or(("Any".to_string(), None));
            let insert_at = full_document_range(&text).end;

            for target in missing_targets {
                let new_text =
                    build_iterator_skeleton(&target, &input_type, output_type.as_deref());

                let mut changes = HashMap::new();
                changes.insert(
                    uri.clone(),
                    vec![TextEdit {
                        range: Range {
                            start: insert_at,
                            end: insert_at,
                        },
                        new_text,
                    }],
                );

                actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                    title: format!("Generate iterator '{}'", target),
                    kind: Some(CodeActionKind::QUICKFIX),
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

        if actions.is_empty() {
            return Ok(None);
        }

        Ok(Some(actions))
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        let uri = params.text_document.uri;
        let open_docs = self.documents.lock().await.clone();
        let Some(text) = open_docs.get(&uri).cloned() else {
            return Ok(None);
        };
        let roots = self.workspace_roots.lock().await.clone();
        let (_, _, mounted_syntax, _) =
            load_mounted_catalogs_for_uri_with_docs(&uri, &roots, &open_docs);
        let is_schema = syntax_ext::is_syntax_schema_uri(&uri);

        let data = semantic_tokens::build_tokens_with_syntax(&text, is_schema, &mounted_syntax);
        Ok(Some(SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data,
        })))
    }
}

fn symbol_kind_for_label(kind_label: &str) -> SymbolKind {
    match kind_label {
        "struct" => SymbolKind::STRUCT,
        "state" | "state_machine" => SymbolKind::CLASS,
        "enum" => SymbolKind::ENUM,
        "error" => SymbolKind::INTERFACE,
        "const" => SymbolKind::CONSTANT,
        "view" | "theme" | "style" => SymbolKind::OBJECT,
        "mutation" | "task" => SymbolKind::METHOD,
        "subscription" => SymbolKind::EVENT,
        _ => SymbolKind::FUNCTION,
    }
}

fn symbol_entry_range(sym: &SymbolEntry) -> Range {
    Range {
        start: Position {
            line: sym.line,
            character: sym.start_char,
        },
        end: Position {
            line: sym.line,
            character: sym.end_char,
        },
    }
}

pub(crate) fn index_all_symbols(text: &str) -> Vec<SymbolEntry> {
    const KINDS: &[&str] = &[
        "state_machine",
        "subscription",
        "mutation",
        "iterator",
        "struct",
        "glyph",
        "query",
        "state",
        "error",
        "const",
        "theme",
        "style",
        "proof",
        "task",
        "view",
        "enum",
        "test",
        "database",
    ];
    let mut out = Vec::new();

    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            continue;
        }
        let (is_private, after_vis) = if let Some(rest) = trimmed.strip_prefix("private ") {
            (true, rest.trim_start())
        } else {
            (false, trimmed)
        };

        for &kind in KINDS {
            let Some(rest_after_kw) = after_vis.strip_prefix(kind) else {
                continue;
            };
            // Must have whitespace separating keyword from identifier.
            if !rest_after_kw
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_whitespace())
            {
                continue;
            }
            let after_ws = rest_after_kw.trim_start();
            let mut end = 0usize;
            for (c_idx, ch) in after_ws.char_indices() {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    end = c_idx + ch.len_utf8();
                } else {
                    break;
                }
            }
            if end == 0 {
                break;
            }
            let name = after_ws[..end].to_string();
            let byte_offset = after_ws.as_ptr() as usize - line.as_ptr() as usize;
            let start_char = line[..byte_offset].chars().count() as u32;
            let end_char = start_char + name.chars().count() as u32;
            out.push(SymbolEntry {
                name,
                kind_label: kind,
                is_private,
                line: idx as u32,
                start_char,
                end_char,
            });
            break;
        }
    }

    out
}

pub(crate) fn parse_imported_file_bindings(text: &str) -> HashMap<String, String> {
    parse_type_imports(text)
}

pub(crate) fn parse_named_file_imports(text: &str) -> HashMap<String, (String, String)> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("import ") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(after_open) = rest.strip_prefix('{') else {
            continue;
        };
        let Some((inside, tail)) = after_open.split_once('}') else {
            continue;
        };
        let Some((_, path_part)) = tail.split_once(" from ") else {
            continue;
        };
        let path = path_part.trim().trim_matches('"');
        if path.is_empty() || !grapheme_compiler::is_file_import_path(path) {
            continue;
        }
        for item in inside.split(',') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            if let Some((orig, alias)) = item.split_once(" as ") {
                let orig = orig.trim();
                let alias = alias.trim();
                if is_ident(orig) && is_ident(alias) {
                    out.insert(alias.to_string(), (orig.to_string(), path.to_string()));
                }
            } else if is_ident(item) {
                out.insert(item.to_string(), (item.to_string(), path.to_string()));
            }
        }
    }
    out
}

fn resolve_import_target_uri(
    current_uri: &Url,
    import_path: &str,
    workspace_roots: &[PathBuf],
) -> Option<Url> {
    if stdlib::is_stdlib_import(import_path) {
        return stdlib::definition_uri(import_path, current_uri, workspace_roots);
    }
    let current_file = current_uri.to_file_path().ok()?;
    let candidate = if let Some(rel) = import_path.strip_prefix("@/") {
        let project_root = grapheme_compiler::find_project_root(&current_file)
            .or_else(|| workspace_roots.first().cloned())?;
        project_root.join(rel)
    } else {
        current_file.parent()?.join(import_path)
    };
    let normalized = fs::canonicalize(&candidate).unwrap_or(candidate);
    Url::from_file_path(&normalized).ok()
}

fn resolve_import_uri_and_text(
    current_uri: &Url,
    import_path: &str,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
) -> Option<(Url, String)> {
    // Reserved `std::` imports always resolve to the embedded library sources.
    // Local files never shadow this prefix. Navigation may still point at a
    // workspace `stdlib/<mod>.gr` copy when that file is present.
    if stdlib::is_stdlib_import(import_path) {
        let source = stdlib::embedded_source(import_path)?;
        let target_uri = stdlib::definition_uri(import_path, current_uri, workspace_roots)?;
        return Some((target_uri, source));
    }
    let target_uri = resolve_import_target_uri(current_uri, import_path, workspace_roots)?;
    if let Some(text) = open_docs.get(&target_uri) {
        return Some((target_uri, text.clone()));
    }
    if let Ok(path) = target_uri.to_file_path() {
        for (doc_uri, doc_text) in open_docs {
            if doc_uri.to_file_path().ok().as_ref() == Some(&path) {
                return Some((doc_uri.clone(), doc_text.clone()));
            }
        }
        if let Ok(text) = fs::read_to_string(&path) {
            return Some((target_uri, text));
        }
    }
    read_imported_file_text(current_uri, import_path).map(|src| (target_uri, src))
}

fn quoted_import_path_at(line: &str, col: usize) -> Option<String> {
    let trimmed = line.trim_start();
    if !trimmed.starts_with("import ") {
        return None;
    }
    let from_idx = line.find(" from ")?;
    let after_from = &line[from_idx + 6..];
    let q_start = after_from.find('"')? + from_idx + 6;
    let q_end = line[q_start + 1..].find('"')? + q_start + 1;
    if col >= q_start && col <= q_end {
        let path = &line[q_start + 1..q_end];
        if grapheme_compiler::is_file_import_path(path) || stdlib::is_stdlib_import(path) {
            return Some(path.to_string());
        }
    }
    None
}

fn goto_definition_in_docs(
    uri: &Url,
    position: Position,
    docs_snapshot: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
) -> Option<GotoDefinitionResponse> {
    let text = docs_snapshot.get(uri)?;
    let line = line_at(text, position.line as usize)?;
    let col = position.character as usize;

    // 1. Clicking an import path string `"./helper.gr"` jumps to the imported file.
    if let Some(import_path) = quoted_import_path_at(line, col)
        && let Some((target_uri, _)) =
            resolve_import_uri_and_text(uri, &import_path, docs_snapshot, workspace_roots)
    {
        return Some(GotoDefinitionResponse::Scalar(Location {
            uri: target_uri,
            range: Range::new(Position::new(0, 0), Position::new(0, 0)),
        }));
    }

    let file_bindings = parse_imported_file_bindings(text);

    // 2. Clicking `ns.Member` jumps directly to `Member` inside the imported `.gr` file.
    if let Some((ns, member)) = op_at_position(line, col)
        && let Some(import_path) = file_bindings.get(ns)
        && let Some((target_uri, target_text)) =
            resolve_import_uri_and_text(uri, import_path, docs_snapshot, workspace_roots)
        && let Some(sym) = index_all_symbols(&target_text)
            .into_iter()
            .find(|s| s.name == member)
    {
        return Some(GotoDefinitionResponse::Scalar(Location {
            uri: target_uri,
            range: symbol_entry_range(&sym),
        }));
    }

    // 3. Clicking `ns::Type` jumps to `Type` in the imported `.gr` file.
    if let Some((ns, type_name)) = namespaced_type_at_position(line, col)
        && let Some(import_path) = file_bindings.get(&ns)
        && let Some((target_uri, target_text)) =
            resolve_import_uri_and_text(uri, import_path, docs_snapshot, workspace_roots)
        && let Some(sym) = index_all_symbols(&target_text)
            .into_iter()
            .find(|s| s.name == type_name)
    {
        return Some(GotoDefinitionResponse::Scalar(Location {
            uri: target_uri,
            range: symbol_entry_range(&sym),
        }));
    }

    let symbol = symbol_at_position(line, col)?;

    // 4. Local definition in the current document (any symbol kind).
    if let Some(sym) = index_all_symbols(text)
        .into_iter()
        .find(|s| s.name == symbol)
    {
        return Some(GotoDefinitionResponse::Scalar(Location {
            uri: uri.clone(),
            range: symbol_entry_range(&sym),
        }));
    }

    // 5. Named import `import { Foo, Bar as Baz } from "./mod.gr"`.
    let named_imports = parse_named_file_imports(text);
    if let Some((orig_name, import_path)) = named_imports.get(&symbol)
        && let Some((target_uri, target_text)) =
            resolve_import_uri_and_text(uri, import_path, docs_snapshot, workspace_roots)
        && let Some(sym) = index_all_symbols(&target_text)
            .into_iter()
            .find(|s| s.name == *orig_name)
    {
        return Some(GotoDefinitionResponse::Scalar(Location {
            uri: target_uri,
            range: symbol_entry_range(&sym),
        }));
    }

    // 6. Workspace-wide fallback across all indexed `.gr` documents.
    for (doc_uri, doc_text) in docs_snapshot {
        if doc_uri == uri {
            continue;
        }
        if let Some(sym) = index_all_symbols(doc_text)
            .into_iter()
            .find(|s| s.name == symbol)
        {
            return Some(GotoDefinitionResponse::Scalar(Location {
                uri: doc_uri.clone(),
                range: symbol_entry_range(&sym),
            }));
        }
    }

    None
}

fn hover_for_source(
    text: &str,
    uri: &Url,
    position: Position,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_caps: &grapheme_compiler::CapabilityCatalog,
) -> Option<Hover> {
    let line = line_at(text, position.line as usize)?;
    let col = position.character as usize;

    // 0. Hover on an import path string, including reserved `"std::..."` modules.
    if let Some(import_path) = quoted_import_path_at(line, col) {
        if let Some(markdown) = stdlib::module_hover_markdown(&import_path) {
            return Some(markdown_hover(markdown));
        }
        if grapheme_compiler::is_file_import_path(&import_path) {
            return Some(markdown_hover(format!(
                "**import** `\"{import_path}\"`\n\nGrapheme file module."
            )));
        }
    }

    // 1. `module.op` — stdlib, mounted capability, or imported `.gr` namespace symbol.
    if let Some((module, op)) = op_at_position(line, col) {
        if let Some(spec) = find_op_spec(module, op) {
            let arg_docs = signature_args_label(spec);
            let return_shape = signature_return_shape(spec);
            let markdown = format!(
                "**{}.{}**\n\n{}\n\n- args: `{}`\n- returns: `{}`\n- effect: `{}`",
                spec.module,
                spec.op,
                signature_summary(spec),
                arg_docs,
                return_shape,
                signature_effect_label(spec)
            );
            return Some(markdown_hover(markdown));
        }

        if let Some(hover) = mounted_op_hover(mounted_caps, module, op) {
            return Some(hover);
        }

        let file_bindings = parse_imported_file_bindings(text);
        if let Some(import_path) = file_bindings.get(module)
            && let Some((_, target_text)) =
                resolve_import_uri_and_text(uri, import_path, open_docs, workspace_roots)
            && let Some(sym) = index_all_symbols(&target_text)
                .into_iter()
                .find(|s| s.name == op)
        {
            let card = format_symbol_hover(&target_text, &sym, Some(import_path));
            return Some(markdown_hover(card));
        }
    }

    // 2. `$current` pipeline value hover.
    if is_current_context(line, col)
        && let Some((input_type, output_type)) =
            enclosing_executable_signature(text, position.line as usize)
    {
        let ctx = current_field_context_at_position(line, col);
        let path_prefix = ctx
            .as_ref()
            .map(|c| c.path_prefix.as_slice())
            .unwrap_or(&[]);
        let mut fields =
            inferred_current_fields_at_line(text, uri, position.line as usize, path_prefix);

        if fields.is_empty() {
            fields = resolve_fields_for_type_ref(text, uri, &input_type);
        }

        let mut markdown = format!("**$current**\n\n- input type: `{}`", input_type);
        if let Some(output_type) = output_type {
            markdown.push_str(&format!("\n- output type: `{}`", output_type));
        }

        if let Some((module, op)) = last_pipeline_op_in_scope(text, position.line as usize) {
            markdown.push_str(&format!("\n- inferred from: `{module}.{op}`"));
            if op_uses_host_envelope(&module, &op) {
                markdown.push_str(&format!(
                    "\n- envelope: `{HOST_ENVELOPE_SCHEMA}` (`$current.data.*` for payload fields)"
                ));
            }
        }

        if !fields.is_empty() {
            let scope = match path_prefix {
                [] => "$current".to_string(),
                segments => format!("$current.{}", segments.join(".")),
            };
            markdown.push_str(&format!("\n\nKnown fields on `{scope}`:\n"));
            for field in fields {
                markdown.push_str(&format!("- `{}`\n", field));
            }
        }

        return Some(markdown_hover(markdown));
    }

    // 3. `ns::Type` / `ns::Member` hover.
    if let Some((namespace, type_name)) = namespaced_type_at_position(line, col) {
        let file_bindings = parse_imported_file_bindings(text);
        if let Some(import_path) = file_bindings.get(&namespace)
            && let Some((_, target_text)) =
                resolve_import_uri_and_text(uri, import_path, open_docs, workspace_roots)
            && let Some(sym) = index_all_symbols(&target_text)
                .into_iter()
                .find(|s| s.name == type_name)
        {
            let card = format_symbol_hover(&target_text, &sym, Some(import_path));
            return Some(markdown_hover(card));
        }
        let imported = resolve_imported_type_fields(text, uri, &namespace, &type_name);
        if !imported.is_empty() {
            let mut markdown = format!(
                "**{}::{}**\n\nImported type fields:\n",
                namespace, type_name
            );
            for field in imported {
                markdown.push_str(&format!("- `{}`\n", field));
            }
            return Some(markdown_hover(markdown));
        }
    }

    let symbol = symbol_at_position(line, col)?;

    // 4. Local user-defined symbol hover (`state`, `struct`, `enum`, `query`, `mutation`, ...).
    if let Some(sym) = index_all_symbols(text)
        .into_iter()
        .find(|s| s.name == symbol)
    {
        return Some(markdown_hover(format_symbol_hover(text, &sym, None)));
    }

    // 4b. Namespace alias imported from a `.gr` / `std::` module (`import strings from "std::strings"`).
    let file_bindings = parse_imported_file_bindings(text);
    if let Some(import_path) = file_bindings.get(&symbol) {
        if let Some(markdown) = stdlib::module_hover_markdown(import_path) {
            return Some(markdown_hover(format!(
                "**{symbol}** — namespace for `\"{import_path}\"`\n\n{markdown}"
            )));
        }
        return Some(markdown_hover(format!(
            "**{symbol}**\n\nImported namespace from `\"{import_path}\"`."
        )));
    }

    // 5. Named import symbol hover.
    let named_imports = parse_named_file_imports(text);
    if let Some((orig_name, import_path)) = named_imports.get(&symbol)
        && let Some((_, target_text)) =
            resolve_import_uri_and_text(uri, import_path, open_docs, workspace_roots)
        && let Some(sym) = index_all_symbols(&target_text)
            .into_iter()
            .find(|s| s.name == *orig_name)
    {
        return Some(markdown_hover(format_symbol_hover(
            &target_text,
            &sym,
            Some(import_path),
        )));
    }

    // 6a. Database table / column hover inside `query`/`mutation on Database`.
    if let Some(db_name) = database::database_target_at(text, position.line as usize) {
        let index = database::index_databases(text);
        if index.databases.contains(&db_name) {
            if let Some(table) = index.tables.get(&symbol) {
                return Some(markdown_hover(format!(
                    "**table `{}.{}`**\n\n- row: `{}`\n- key: `{}`\n\n**Columns:**\n{}",
                    table.database,
                    table.name,
                    table.row_type,
                    table.key_field,
                    table
                        .columns
                        .iter()
                        .map(|(c, t)| format!("- `{c}: {t}`"))
                        .collect::<Vec<_>>()
                        .join("\n")
                )));
            }
            for table in index.tables.values() {
                if table.database != db_name {
                    continue;
                }
                for (column, ty) in &table.columns {
                    if column == &symbol {
                        return Some(markdown_hover(format!(
                            "**column `{}.{}`** on table `{}`\n\n```grapheme\n{column}: {ty}\n```",
                            table.name, column, table.name
                        )));
                    }
                }
            }
        }
    }

    // 6. Store field hover (`$balance` or `old.balance` inside a store-targeted block).
    if let Some(store_name) = enclosing_store_target_at(text, position.line as usize) {
        for (field, ty) in completion::extract_store_fields(text, Some(&store_name)) {
            if field == symbol {
                return Some(markdown_hover(format!(
                    "**${field}** — field on `{store_name}`\n\n```grapheme\n{field}: {ty}\n```"
                )));
            }
        }
    }

    // 7. Language / proof / test keyword documentation hover.
    if let Some(doc) = keyword_hover_doc(&symbol) {
        return Some(markdown_hover(doc.to_string()));
    }

    None
}

fn markdown_hover(value: String) -> Hover {
    Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        }),
        range: None,
    }
}

fn format_symbol_hover(text: &str, sym: &SymbolEntry, imported_from: Option<&str>) -> String {
    let header_line = line_at(text, sym.line as usize).unwrap_or("").trim();
    let clean_header = header_line.trim_end_matches('{').trim();
    let mut md = format!("```grapheme\n{clean_header}\n```");
    if let Some(path) = imported_from {
        md.push_str(&format!("\n\n*Imported from `\"{path}\"`*"));
    }
    let docs = stdlib::doc_comment_above(text, sym.line);
    if !docs.is_empty() {
        md.push_str("\n\n");
        md.push_str(&docs);
    }

    match sym.kind_label {
        "database" => {
            let index = database::index_databases(text);
            let tables = database::tables_for_database(&index, &sym.name);
            if !tables.is_empty() {
                md.push_str("\n\n**Tables:**\n");
                for table in tables {
                    md.push_str(&format!(
                        "- `{}`: `Table<{}>` key `{}`\n",
                        table.name, table.row_type, table.key_field
                    ));
                    for (column, ty) in table.columns {
                        md.push_str(&format!("  - `{column}: {ty}`\n"));
                    }
                }
            }
        }
        "state" | "struct" => {
            if let Some(def) = extract_type_definition(text, sym.kind_label, &sym.name) {
                md.push_str("\n\n```grapheme\n");
                md.push_str(&def);
                md.push_str("\n```");
            }
            let fields = completion::extract_store_fields(text, Some(&sym.name));
            if !fields.is_empty() {
                md.push_str("\n\n**Fields:**\n");
                for (f, ty) in fields {
                    md.push_str(&format!("- `{f}: {ty}`\n"));
                }
            }
        }
        "enum" => {
            if let Some(def) = extract_type_definition(text, "enum", &sym.name) {
                md.push_str("\n\n```grapheme\n");
                md.push_str(&def);
                md.push_str("\n```");
            } else if let Some((_, variants)) = completion::extract_all_enums(text)
                .into_iter()
                .find(|(name, _)| name == &sym.name)
                && !variants.is_empty()
            {
                md.push_str("\n\n**Variants:** ");
                md.push_str(
                    &variants
                        .into_iter()
                        .map(|v| format!("`{v}`"))
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
        }
        "query" | "mutation" | "task" | "iterator" => {
            let params = completion::extract_executable_params(text, &sym.name);
            if !params.is_empty() {
                md.push_str("\n\n**Parameters:**\n");
                for (p, ty) in params {
                    md.push_str(&format!("- `{p}: {ty}`\n"));
                }
            }
        }
        _ => {}
    }

    md
}

fn extract_type_definition(text: &str, kind: &str, name: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut start = None;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let no_priv = trimmed.strip_prefix("private ").unwrap_or(trimmed);
        let Some(rest) = no_priv.strip_prefix(kind).and_then(|r| r.strip_prefix(' ')) else {
            continue;
        };
        let raw_name = rest
            .split(|c: char| c.is_ascii_whitespace() || c == '{' || c == '<')
            .next()
            .unwrap_or("");
        if raw_name == name {
            start = Some(idx);
            break;
        }
    }
    let start = start?;
    let mut depth = 0i32;
    let mut seen_brace = false;
    let mut out = Vec::new();
    for line in lines.iter().skip(start) {
        out.push(line.trim_end());
        for ch in line.chars() {
            if ch == '{' {
                depth += 1;
                seen_brace = true;
            } else if ch == '}' {
                depth -= 1;
            }
        }
        if seen_brace && depth <= 0 {
            break;
        }
        if !seen_brace && out.len() > 1 {
            break;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out.join("\n"))
    }
}

fn enclosing_store_target_at(text: &str, line_number: usize) -> Option<String> {
    let mut depth = 0i32;
    let mut active_store: Option<String> = None;

    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if depth == 0 {
            if let Some(rest) = trimmed.strip_prefix("state ") {
                let name = rest
                    .split(|c: char| c.is_ascii_whitespace() || c == '{')
                    .next()
                    .unwrap_or("");
                if is_ident(name) {
                    active_store = Some(name.to_string());
                }
            } else if let Some((_, after_on)) = trimmed.split_once(" on ") {
                let target = after_on
                    .split(|c: char| c.is_ascii_whitespace() || c == '{' || c == '-')
                    .next()
                    .unwrap_or("");
                if is_ident(target) {
                    active_store = completion::resolve_store_for_target(text, target)
                        .or_else(|| Some(target.to_string()));
                }
            }
        }

        let opens = line.chars().filter(|c| *c == '{').count() as i32;
        let closes = line.chars().filter(|c| *c == '}').count() as i32;
        depth = (depth + opens - closes).max(0);

        if idx == line_number {
            return active_store;
        }
        if depth == 0 {
            active_store = None;
        }
    }
    None
}

fn keyword_hover_doc(kw: &str) -> Option<&'static str> {
    match kw {
        "proof" => Some(
            "**`proof <Name> on <Target>`**\n\nStatic verification block checked by `grapheme verify` and live in the editor.",
        ),
        "test" => Some(
            "**`test <Name> [on <Target>]`**\n\nExecutable test block run by `grapheme test`. Supports `mock`, `deny`, `given`, `run`, `assert`, `forall`, and `fuzz`.",
        ),
        "pure" => Some(
            "**`pure`** *(proof clause)*\n\nProves the target performs no side effects (network, IO, secrets, or external state).",
        ),
        "terminates" => Some(
            "**`terminates`** *(proof clause)*\n\nProves the target has no unbounded loops or recursive cycles.",
        ),
        "requires" => Some(
            "**`requires <expr>`** *(proof clause)*\n\nAssumes a precondition on parameters or pre-state fields when checking `ensures` and `invariant`.",
        ),
        "ensures" => Some(
            "**`ensures <expr>`** *(proof clause)*\n\nStatically proves a postcondition over `result`, post-state fields, and pre-state `old.<field>` / `old(expr)`.",
        ),
        "invariant" => Some(
            "**`invariant <expr>`** *(proof clause)*\n\nProves a property holds on the initial state and is preserved across every mutation on the store.",
        ),
        "old" => Some(
            "**`old.<field>` / `old(<expr>)`** *(proof pre-state)*\n\nRefers to a store field or expression value *before* a mutation ran, enabling relational proofs like `ensures balance == old.balance + amount`.",
        ),
        "forbids" => Some(
            "**`forbids <cap>`** *(proof clause)*\n\nProves the target never invokes operations requiring the named capability or module.",
        ),
        "allows_only" => Some(
            "**`allows_only <cap, ...>`** *(proof clause)*\n\nProves all effects performed by the target belong to the listed allow-set.",
        ),
        "never_throws" => Some(
            "**`never_throws`** *(proof clause)*\n\nProves the target has no reachable `fail` / error path.",
        ),
        "throws_only" => Some(
            "**`throws_only <Error, ...>`** *(proof clause)*\n\nProves every thrown error is in the allowed error set.",
        ),
        "no_dead_states" => Some(
            "**`no_dead_states`** *(proof clause)*\n\nProves every non-terminal state in a `state_machine` has at least one outgoing transition.",
        ),
        "all_transitions_valid" => Some(
            "**`all_transitions_valid`** *(proof clause)*\n\nProves every `transition -> State` in a store's mutations is declared in the store's `state_machine`.",
        ),
        "reachable" => Some(
            "**`reachable <State>`** *(proof clause)*\n\nProves `<State>` is reachable from the initial state of the `state_machine`.",
        ),
        "never" => Some(
            "**`never <State>`** *(proof clause)*\n\nProves `<State>` is unreachable from the initial state.",
        ),
        "forall" => Some(
            "**`forall x in <domain> { ... }`** *(test statement)*\n\nProperty-based test over `Int in a..b`, `Bool`, enum variants, or a literal list, with automatic shrinking on failure.",
        ),
        "fuzz" => Some(
            "**`fuzz <N> steps [seed: <S>]`** *(test statement)*\n\nRuns deterministic random mutation walks against a `state` store and checks all store invariants after each step.",
        ),
        "mock" => Some(
            "**`mock <mod.op> => <value>`** *(test statement)*\n\nIntercepts a capability call inside a test and returns a deterministic mock value.",
        ),
        "deny" => Some(
            "**`deny <mod|cap>`** *(test statement)*\n\nDenies a capability inside a test so you can assert refusal behavior.",
        ),
        "given" => Some(
            "**`given { field: value, ... }`** *(test statement)*\n\nOverrides initial store fields for the remainder of the test.",
        ),
        "assert" => Some(
            "**`assert <expr> [, \"message\"]`**\n\nChecks a condition at runtime (and feeds path-sensitive facts into static `proof` analysis).",
        ),
        "refused" => Some(
            "**`refused <cap>`** *(test predicate)*\n\nEvaluates to `true` when the last `run(...)` was refused by policy for the given capability.",
        ),
        "called" => Some(
            "**`called <mod.op>`** *(test predicate)*\n\nEvaluates to `true` when the mocked operation was invoked during the test.",
        ),
        "state_machine" => Some(
            "**`state_machine <Name> on <Enum>`**\n\nDeclares valid state transitions (`From -> To`), initial state, and `terminal` states checked statically by the compiler and `proof`.",
        ),
        "transition" => Some(
            "**`transition -> <Variant>`**\n\nTransitions a `state` store's state machine to the target enum variant.",
        ),
        _ => None,
    }
}

fn active_call_at(line: &str, cursor: usize) -> Option<(Option<String>, String, u32)> {
    if line.is_empty() {
        return None;
    }
    let clamped = cursor.min(line.len());
    let before = &line[..clamped];

    // Find the nearest unmatched '(' before cursor.
    let mut depth = 0i32;
    let mut open_idx = None;
    for (idx, ch) in before.char_indices().rev() {
        match ch {
            ')' => depth += 1,
            '(' => {
                if depth == 0 {
                    open_idx = Some(idx);
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    let open_idx = open_idx?;

    let call_head = before[..open_idx].trim_end();
    let bytes = call_head.as_bytes();
    let end = bytes.len();
    if end == 0 || !is_ident_char(bytes[end - 1]) {
        return None;
    }
    let mut start = end;
    while start > 0 && is_ident_or_dot_or_colon(bytes[start - 1]) {
        start -= 1;
    }
    let token = &call_head[start..end];
    let args_so_far = &before[open_idx + 1..];
    // Count top-level commas inside the current argument list.
    let mut paren = 0i32;
    let mut brace = 0i32;
    let mut bracket = 0i32;
    let mut commas = 0u32;
    for ch in args_so_far.chars() {
        match ch {
            '(' => paren += 1,
            ')' => paren -= 1,
            '{' => brace += 1,
            '}' => brace -= 1,
            '[' => bracket += 1,
            ']' => bracket -= 1,
            ',' if paren == 0 && brace == 0 && bracket == 0 => commas += 1,
            _ => {}
        }
    }

    if let Some((module, op)) = token.split_once('.') {
        if is_ident(module) && is_ident(op) {
            return Some((Some(module.to_string()), op.to_string(), commas));
        }
        return None;
    }

    if let Some((module, op)) = token.split_once("::") {
        if is_ident(module) && is_ident(op) {
            return Some((Some(module.to_string()), op.to_string(), commas));
        }
        return None;
    }

    if is_ident(token) {
        return Some((None, token.to_string(), commas));
    }
    None
}

fn user_executable_signature_info(
    text: &str,
    target: &str,
    active_parameter: u32,
) -> Option<SignatureHelp> {
    let params = completion::extract_executable_params(text, target);
    if !params.is_empty() {
        let param_labels: Vec<String> = params
            .iter()
            .map(|(name, ty)| format!("{name}: {ty}"))
            .collect();
        let header = index_all_symbols(text)
            .into_iter()
            .find(|s| s.name == target)
            .and_then(|s| line_at(text, s.line as usize))
            .map(|l| l.trim().trim_end_matches('{').trim().to_string())
            .unwrap_or_else(|| format!("{target}({})", param_labels.join(", ")));
        let active_idx = active_parameter.min(params.len().saturating_sub(1) as u32);
        let signature = SignatureInformation {
            label: header,
            documentation: Some(Documentation::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: format!("User-defined Grapheme executable `{target}`"),
            })),
            parameters: Some(
                param_labels
                    .into_iter()
                    .map(|p| ParameterInformation {
                        label: ParameterLabel::Simple(p),
                        documentation: None,
                    })
                    .collect(),
            ),
            active_parameter: Some(active_idx),
        };
        return Some(SignatureHelp {
            signatures: vec![signature],
            active_signature: Some(0),
            active_parameter: Some(active_idx),
        });
    }

    let signatures = parse_executable_signatures(text);
    if let Some(sig) = signatures.get(target) {
        let output = sig.output_type.as_deref().unwrap_or(&sig.input_type);
        let signature = SignatureInformation {
            label: format!("{}(input: {}) -> {}", sig.name, sig.input_type, output),
            documentation: Some(Documentation::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: "User-defined executable signature".to_string(),
            })),
            parameters: Some(vec![ParameterInformation {
                label: ParameterLabel::Simple(format!("input: {}", sig.input_type)),
                documentation: None,
            }]),
            active_parameter: Some(0),
        };
        return Some(SignatureHelp {
            signatures: vec![signature],
            active_signature: Some(0),
            active_parameter: Some(active_parameter),
        });
    }

    None
}

fn signature_help_for_source(
    text: &str,
    uri: &Url,
    position: Position,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_caps: &grapheme_compiler::CapabilityCatalog,
) -> Option<SignatureHelp> {
    let line = line_at(text, position.line as usize)?;
    let (module_opt, callee, active_parameter) = active_call_at(line, position.character as usize)?;

    if let Some(module) = module_opt {
        if let Some(spec) = find_op_spec(&module, &callee) {
            let active_idx = if spec.args.is_empty() {
                0
            } else {
                active_parameter.min((spec.args.len() - 1) as u32)
            };
            let signature = SignatureInformation {
                label: format!(
                    "{}.{}({}) -> {}",
                    spec.module,
                    spec.op,
                    signature_args_label(spec),
                    signature_return_shape(spec)
                ),
                documentation: Some(Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: format!(
                        "{}\n\nEffect: `{}`\n\n{}",
                        signature_summary(spec),
                        signature_effect_label(spec),
                        signature_output_fields_markdown(spec)
                    ),
                })),
                parameters: Some(
                    spec.args
                        .iter()
                        .map(|arg| ParameterInformation {
                            label: ParameterLabel::Simple(format!(
                                "{}: {}{}",
                                arg.name,
                                signature_arg_type_label(arg.ty),
                                if arg.required { "" } else { "?" }
                            )),
                            documentation: None,
                        })
                        .collect(),
                ),
                active_parameter: Some(active_idx),
            };
            return Some(SignatureHelp {
                signatures: vec![signature],
                active_signature: Some(0),
                active_parameter: Some(active_idx),
            });
        }

        // Mounted capability op signature help.
        let target_mod = module.to_ascii_lowercase();
        for m in mounted_caps.modules() {
            if m.module_id != target_mod {
                continue;
            }
            if let Some(spec) = m.ops.iter().find(|o| o.op == callee) {
                let args_label = spec
                    .args
                    .iter()
                    .map(|a| {
                        let opt = if a.required { "" } else { "?" };
                        format!("{}{}: {:?}", a.name, opt, a.ty)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let active_idx = if spec.args.is_empty() {
                    0
                } else {
                    active_parameter.min((spec.args.len() - 1) as u32)
                };
                let signature = SignatureInformation {
                    label: format!("{}.{}({args_label})", m.module_id, spec.op),
                    documentation: Some(Documentation::MarkupContent(MarkupContent {
                        kind: MarkupKind::Markdown,
                        value: format!(
                            "Mounted capability operation `{}.{}`\n\nEffect: `{:?}`",
                            m.module_id, spec.op, spec.effect
                        ),
                    })),
                    parameters: Some(
                        spec.args
                            .iter()
                            .map(|a| ParameterInformation {
                                label: ParameterLabel::Simple(format!(
                                    "{}{}: {:?}",
                                    a.name,
                                    if a.required { "" } else { "?" },
                                    a.ty
                                )),
                                documentation: None,
                            })
                            .collect(),
                    ),
                    active_parameter: Some(active_idx),
                };
                return Some(SignatureHelp {
                    signatures: vec![signature],
                    active_signature: Some(0),
                    active_parameter: Some(active_idx),
                });
            }
        }

        // Imported `.gr` namespace call `ns.Func(...)`.
        let file_bindings = parse_imported_file_bindings(text);
        if let Some(import_path) = file_bindings.get(&module)
            && let Some((_, target_text)) =
                resolve_import_uri_and_text(uri, import_path, open_docs, workspace_roots)
        {
            return user_executable_signature_info(&target_text, &callee, active_parameter);
        }

        return None;
    }

    if let Some(sig) = user_executable_signature_info(text, &callee, active_parameter) {
        return Some(sig);
    }

    let named_imports = parse_named_file_imports(text);
    if let Some((orig_name, import_path)) = named_imports.get(&callee)
        && let Some((_, target_text)) =
            resolve_import_uri_and_text(uri, import_path, open_docs, workspace_roots)
    {
        return user_executable_signature_info(&target_text, orig_name, active_parameter);
    }

    None
}

pub(crate) fn line_at(text: &str, line_number: usize) -> Option<&str> {
    text.lines().nth(line_number)
}

fn module_and_op_prefix_at_position(line: &str, character: usize) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return None;
    }

    let mut cursor = character.min(bytes.len());
    if cursor == bytes.len() && cursor > 0 {
        cursor -= 1;
    }

    let mut start = cursor;
    while start > 0 && is_ident_or_dot(bytes[start - 1]) {
        start -= 1;
    }

    let mut end = cursor;
    while end < bytes.len() && is_ident_or_dot(bytes[end]) {
        end += 1;
    }

    if start >= end {
        return None;
    }

    let token = &line[start..end];
    let dot = token.find('.')?;
    let module = &token[..dot];
    let op_prefix = &token[dot + 1..];

    if module.is_empty() || !is_ident(module) {
        return None;
    }

    if !op_prefix.is_empty() && !is_ident(op_prefix) {
        return None;
    }

    Some((module, op_prefix))
}

fn op_at_position(line: &str, character: usize) -> Option<(&str, &str)> {
    let (module, op_prefix) = module_and_op_prefix_at_position(line, character)?;
    if op_prefix.is_empty() {
        return None;
    }
    Some((module, op_prefix))
}

fn is_ident_or_dot(byte: u8) -> bool {
    is_ident_char(byte) || byte == b'.'
}

fn is_ident_or_dot_or_colon(byte: u8) -> bool {
    is_ident_or_dot(byte) || byte == b':'
}

pub(crate) fn is_ident_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

pub(crate) fn is_ident(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(is_ident_char)
}

fn symbol_at_position(line: &str, character: usize) -> Option<String> {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return None;
    }

    let mut cursor = character.min(bytes.len());
    if cursor == bytes.len() && cursor > 0 {
        cursor -= 1;
    }

    if !is_ident_char(*bytes.get(cursor)?) {
        if cursor == 0 || !is_ident_char(*bytes.get(cursor.saturating_sub(1))?) {
            return None;
        }
        cursor = cursor.saturating_sub(1);
    }

    let mut start = cursor;
    while start > 0 && is_ident_char(bytes[start - 1]) {
        start -= 1;
    }

    let mut end = cursor + 1;
    while end < bytes.len() && is_ident_char(bytes[end]) {
        end += 1;
    }

    let token = &line[start..end];
    if token.is_empty() || !is_ident(token) {
        return None;
    }

    Some(token.to_string())
}

fn symbol_occurrences(text: &str, symbol: &str) -> Vec<Range> {
    let mut out = Vec::new();
    for (line_idx, line) in text.lines().enumerate() {
        for (start, matched) in line.match_indices(symbol) {
            if matched != symbol {
                continue;
            }

            let end = start + symbol.len();
            if !is_symbol_boundary(line, start, end) {
                continue;
            }

            out.push(Range {
                start: Position {
                    line: line_idx as u32,
                    character: start as u32,
                },
                end: Position {
                    line: line_idx as u32,
                    character: end as u32,
                },
            });
        }
    }

    out
}

fn is_symbol_boundary(line: &str, start: usize, end: usize) -> bool {
    let before_ok = if start == 0 {
        true
    } else {
        !is_ident_char(line.as_bytes()[start - 1])
    };

    let after_ok = if end >= line.len() {
        true
    } else {
        !is_ident_char(line.as_bytes()[end])
    };

    before_ok && after_ok
}

fn ranges_equal(a: &Range, b: &Range) -> bool {
    a.start == b.start && a.end == b.end
}

fn index_definitions(text: &str) -> Vec<DefinitionIndex> {
    let mut out = Vec::new();

    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();

        if let Some((name, start_char, end_char)) = parse_definition_name(trimmed, "query", line) {
            out.push(DefinitionIndex {
                name,
                kind: DefinitionKind::Query,
                line: idx as u32,
                start_char,
                end_char,
            });
            continue;
        }

        if let Some((name, start_char, end_char)) = parse_definition_name(trimmed, "glyph", line) {
            out.push(DefinitionIndex {
                name,
                kind: DefinitionKind::Glyph,
                line: idx as u32,
                start_char,
                end_char,
            });
            continue;
        }

        if let Some((name, start_char, end_char)) = parse_definition_name(trimmed, "mutation", line)
        {
            out.push(DefinitionIndex {
                name,
                kind: DefinitionKind::Mutation,
                line: idx as u32,
                start_char,
                end_char,
            });
            continue;
        }

        if let Some((name, start_char, end_char)) = parse_definition_name(trimmed, "iterator", line)
        {
            out.push(DefinitionIndex {
                name,
                kind: DefinitionKind::Iterator,
                line: idx as u32,
                start_char,
                end_char,
            });
            continue;
        }

        if let Some((name, start_char, end_char)) =
            parse_definition_name(trimmed, "subscription", line)
        {
            out.push(DefinitionIndex {
                name,
                kind: DefinitionKind::Subscription,
                line: idx as u32,
                start_char,
                end_char,
            });
            continue;
        }

        if let Some((name, start_char, end_char)) = parse_definition_name(trimmed, "test", line) {
            out.push(DefinitionIndex {
                name,
                kind: DefinitionKind::Test,
                line: idx as u32,
                start_char,
                end_char,
            });
            continue;
        }

        if let Some((name, start_char, end_char)) = parse_definition_name(trimmed, "proof", line) {
            out.push(DefinitionIndex {
                name,
                kind: DefinitionKind::Proof,
                line: idx as u32,
                start_char,
                end_char,
            });
        }
    }

    out
}

fn parse_definition_name(
    trimmed_line: &str,
    keyword: &str,
    full_line: &str,
) -> Option<(String, u32, u32)> {
    let rest = trimmed_line.strip_prefix(keyword)?.trim_start();
    let mut end = 0usize;
    for (idx, ch) in rest.char_indices() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }

    if end == 0 {
        return None;
    }

    let name = rest[..end].to_string();
    let start_char = full_line.find(&name)? as u32;
    let end_char = start_char + name.len() as u32;

    Some((name, start_char, end_char))
}

fn definition_range(def: &DefinitionIndex) -> Range {
    Range {
        start: Position {
            line: def.line,
            character: def.start_char,
        },
        end: Position {
            line: def.line,
            character: def.end_char,
        },
    }
}

pub(crate) fn completion_insert_text(spec: &OpSpec, op_only: bool) -> String {
    let mut parts = Vec::new();
    for (idx, arg) in spec.args.iter().enumerate() {
        let value = match arg.ty {
            ArgType::String => format!("\"${{{}:}}\"", idx + 1),
            ArgType::Number => format!("${{{}:0}}", idx + 1),
            ArgType::Boolean => format!("${{{}:false}}", idx + 1),
            ArgType::Object => format!("${{{}:{{}}}}", idx + 1),
            ArgType::Array => format!("${{{}:[]}}", idx + 1),
            ArgType::Any => format!("${{{}:None}}", idx + 1),
        };
        parts.push(format!("{}: {}", arg.name, value));
    }

    let args = parts.join(", ");
    if op_only {
        format!("{}({})", spec.op, args)
    } else {
        format!("{}.{}({})", spec.module, spec.op, args)
    }
}

pub(crate) fn signature_summary(spec: &OpSpec) -> &'static str {
    match (spec.module, spec.op) {
        ("html", "to_md") => "Converts HTML input to Markdown text.",
        ("json", "parse") => "Parses JSON text into a structured JSON value.",
        ("json", "stringify") => {
            "Serializes a JSON value to a compact or pretty-printed JSON string."
        }
        ("csv", "to_list") => "Parses CSV text with headers into row objects.",
        ("yaml", "to_json") => "Parses YAML text and converts it to JSON.",
        ("http", "get") => {
            "Sends an HTTP GET request with optional encoded params, headers, auth, and timeout."
        }
        ("http", "post") => {
            "Sends an HTTP POST request with optional JSON body or form data, params, headers, and auth."
        }
        ("http", "put") => {
            "Sends an HTTP PUT request with optional JSON body or form data, params, headers, and auth."
        }
        ("http", "patch") => {
            "Sends an HTTP PATCH request with optional JSON body or form data, params, headers, and auth."
        }
        ("http", "delete") => {
            "Sends an HTTP DELETE request with optional params, headers, auth, and body."
        }
        ("http", "head") => "Sends an HTTP HEAD request with optional params, headers, and auth.",
        ("http", "request") => {
            "Sends an HTTP request with an explicit method, params, headers, auth, and body/form."
        }
        ("url", "encode") => "Percent-encodes text according to RFC 3986.",
        ("url", "decode") => "Decodes a percent-encoded string (%XX sequences).",
        ("url", "query_stringify") => {
            "Serializes a params object into a deterministic percent-encoded query string."
        }
        ("url", "query_parse") => "Parses a URL query string into a params object.",
        ("url", "build") => "Builds a URL from base, optional path, encoded params, and fragment.",
        ("url", "parse") => {
            "Parses a URL into scheme, host, port, path, query, params, and fragment."
        }
        ("encode", "base64") => {
            "Encodes text as Base64 (standard or URL-safe, padded or unpadded)."
        }
        ("encode", "base64_decode") => "Decodes Base64 text into UTF-8 text and raw bytes.",
        ("encode", "hex") => "Encodes text as lowercase hexadecimal.",
        ("encode", "hex_decode") => "Decodes hexadecimal text into UTF-8 text and raw bytes.",
        ("encode", "sha256") => "Computes the SHA-256 digest of text as hex and Base64.",
        ("encode", "hmac_sha256") => "Computes an HMAC-SHA256 digest using a secret key and text.",
        ("time", "now") => "Returns the current UTC timestamp with ISO 8601 and Unix epoch fields.",
        ("time", "unix") => "Returns a Unix epoch value in s, ms, us, or ns.",
        ("time", "parse") => {
            "Parses an ISO 8601 / RFC 3339 date/time string into a UTC timestamp object."
        }
        ("time", "format") => {
            "Formats a UTC timestamp with Unicode (yyyy-MM-dd) or strftime (%Y-%m-%d) tokens."
        }
        ("time", "add") => {
            "Adds signed weeks, days, hours, minutes, seconds, or ms to a UTC timestamp."
        }
        ("time", "diff") => {
            "Computes the signed difference between two timestamps in the requested unit."
        }
        ("time", "sleep") => {
            "Sleeps for the requested milliseconds/seconds, optionally passing through a value."
        }
        ("regex", "test") => "Returns whether a regular expression pattern matches text.",
        ("regex", "find") => {
            "Finds the first regex match with positional and named capture groups."
        }
        ("regex", "find_all") => {
            "Finds all non-overlapping regex matches (optionally capped by limit)."
        }
        ("regex", "replace") => {
            "Replaces regex matches in text (supports $1/$name capture expansion)."
        }
        ("regex", "split") => "Splits text on matches of a regular expression pattern.",
        ("core", "uuid") => {
            "Generates an RFC 9562 UUID (v4 random by default, or v7 time-ordered)."
        }
        ("env", "get") => {
            "Reads an environment variable (policy-gated) with optional default fallback."
        }
        ("env", "require") => {
            "Reads a required environment variable (policy-gated), returning ok: false if missing."
        }
        ("env", "has") => "Checks whether an environment variable is set (policy-gated).",
        ("env", "list") => {
            "Lists environment variables (policy-gated), optionally filtered by prefix."
        }
        ("io", "read_text") => "Reads a UTF-8 text file (policy-gated to allowed roots).",
        ("io", "write_text") => "Writes UTF-8 text to a file (policy-gated, optional create_dirs).",
        ("io", "append_text") => {
            "Appends UTF-8 text to a file (policy-gated, optional create_dirs)."
        }
        ("io", "list_dir") => {
            "Lists sorted directory entries (policy-gated, optional recursive walk)."
        }
        ("io", "exists") => {
            "Checks whether a filesystem path exists and whether it is a file or directory."
        }
        ("io", "stat") => "Returns file size, type, and modification timestamp in milliseconds.",
        ("io", "mkdir") => "Creates a directory (recursive by default, policy-gated).",
        ("io", "remove") => {
            "Removes a file or directory (policy-gated; recursive required for non-empty dirs)."
        }
        ("csv", "stringify") => "Serializes an array of objects or rows into RFC 4180 CSV text.",
        ("yaml", "stringify") => "Serializes any JSON/Grapheme value into YAML text.",
        ("html", "select") => {
            "Queries HTML with a CSS selector, returning matched elements, texts, and attributes."
        }
        ("core", "map") => {
            "Maps an array by extracting a nested field/index path (`field: \"stream.app\"` or `\"1\"`) and/or applying a pure stdlib op (`op: \"json.parse\"`) to each element."
        }
        ("core", "flat_map") => {
            "Extracts a field/path from each array element and flattens one level of nested arrays (e.g. Loki `values` rows)."
        }
        _ => "Operation from shared signature registry.",
    }
}

pub(crate) fn signature_return_shape(spec: &OpSpec) -> String {
    if let Some(shape) = spec.output_schema_ref {
        if shape == HOST_ENVELOPE_SCHEMA {
            let data_fields = op_output_object_fields(spec.module, spec.op)
                .map(|fields| {
                    fields
                        .iter()
                        .map(|field| field.name.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();

            if data_fields.is_empty() {
                return format!("{shape} {{ data, meta, error }}");
            }

            return format!("{shape} {{ data: {{ {data_fields} }}, meta, error }}");
        }

        return shape.to_string();
    }

    match (spec.module, spec.op) {
        ("html", "to_md") => "{ text: string, markdown: string, ... }".to_string(),
        ("csv", "to_list") => "Array<Object<string, string>>".to_string(),
        ("core", "split" | "lines" | "keys") | ("regex", "split") => "Array<string>".to_string(),
        ("core", "entries") => "Array<{ key: string, value: any }>".to_string(),
        _ => {
            if let Some(fields) = op_output_object_fields(spec.module, spec.op) {
                let joined = fields
                    .iter()
                    .map(|field| format!("{}: {}", field.name, signature_arg_type_label(field.ty)))
                    .collect::<Vec<_>>()
                    .join(", ");
                if !joined.is_empty() {
                    return format!("{{ {joined} }}");
                }
            }
            match grapheme_signatures::op_return_type(spec.module, spec.op) {
                ArgType::String => "String".to_string(),
                ArgType::Number => "Number".to_string(),
                ArgType::Boolean => "Boolean".to_string(),
                ArgType::Object => "Object".to_string(),
                ArgType::Array => "Array".to_string(),
                ArgType::Any => "Any".to_string(),
            }
        }
    }
}

fn signature_output_fields_markdown(spec: &OpSpec) -> String {
    if op_uses_host_envelope(spec.module, spec.op) {
        let envelope = host_envelope_output_fields()
            .iter()
            .map(|field| format!("- `{}`: {}", field.name, signature_arg_type_label(field.ty)))
            .collect::<Vec<_>>()
            .join("\n");

        let data = op_output_object_fields(spec.module, spec.op)
            .map(|fields| {
                fields
                    .iter()
                    .map(|field| {
                        format!(
                            "- `data.{}`: {}{}",
                            field.name,
                            signature_arg_type_label(field.ty),
                            if field.required { "" } else { "?" }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();

        return format!("**Envelope fields**\n{envelope}\n\n**`data` payload fields**\n{data}");
    }

    op_output_object_fields(spec.module, spec.op)
        .map(|fields| {
            let lines = fields
                .iter()
                .map(|field| {
                    format!(
                        "- `{}`: {}{}",
                        field.name,
                        signature_arg_type_label(field.ty),
                        if field.required { "" } else { "?" }
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            format!("**Output fields**\n{lines}")
        })
        .unwrap_or_default()
}

pub(crate) fn signature_args_label(spec: &OpSpec) -> String {
    if spec.args.is_empty() {
        return "".to_string();
    }

    spec.args
        .iter()
        .map(|arg| {
            format!(
                "{}: {}{}",
                arg.name,
                signature_arg_type_label(arg.ty),
                if arg.required { "" } else { "?" }
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn signature_arg_type_label(ty: ArgType) -> &'static str {
    match ty {
        ArgType::String => "string",
        ArgType::Number => "number",
        ArgType::Boolean => "boolean",
        ArgType::Object => "object",
        ArgType::Array => "array",
        ArgType::Any => "any",
    }
}

pub(crate) fn signature_effect_label(spec: &OpSpec) -> &'static str {
    match spec.effect {
        grapheme_signatures::SignatureEffect::Pure => "pure",
        grapheme_signatures::SignatureEffect::Network => "network",
        grapheme_signatures::SignatureEffect::Io => "io",
        grapheme_signatures::SignatureEffect::State => "state",
        grapheme_signatures::SignatureEffect::Secrets => "secrets",
        grapheme_signatures::SignatureEffect::Control => "control",
    }
}

fn text_line(text: &str, line_number: usize) -> Option<&str> {
    text.lines().nth(line_number)
}

pub(crate) fn line_len(line: &str) -> u32 {
    line.chars().count() as u32
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CurrentFieldContext {
    pub(crate) path_prefix: Vec<String>,
    pub(crate) field_prefix: String,
}

pub(crate) fn current_field_context_at_position(
    line: &str,
    character: usize,
) -> Option<CurrentFieldContext> {
    if line.is_empty() {
        return None;
    }

    let bytes = line.as_bytes();
    let mut cursor = character.min(bytes.len());
    if cursor > 0 && cursor == bytes.len() {
        cursor -= 1;
    }

    let mut start = cursor;
    while start > 0 && is_ident_char(bytes[start.saturating_sub(1)]) {
        start -= 1;
    }

    let mut end = cursor;
    while end < bytes.len() && is_ident_char(bytes[end]) {
        end += 1;
    }

    let field_prefix = line[start..end].to_string();
    let before_field = &line[..start];
    if !before_field.contains("$current") {
        return None;
    }

    let after_current = before_field.rsplit_once("$current")?.1;
    if after_current.is_empty() {
        return Some(CurrentFieldContext {
            path_prefix: Vec::new(),
            field_prefix,
        });
    }

    if !after_current.starts_with('.') {
        return None;
    }

    let path_str = after_current.trim_start_matches('.').trim_end_matches('.');
    if path_str.is_empty() {
        return Some(CurrentFieldContext {
            path_prefix: Vec::new(),
            field_prefix,
        });
    }

    let mut path_prefix = Vec::new();
    for segment in path_str.split('.') {
        if segment.is_empty() {
            continue;
        }
        if !is_ident(segment) {
            return None;
        }
        path_prefix.push(segment.to_string());
    }

    Some(CurrentFieldContext {
        path_prefix,
        field_prefix,
    })
}

fn parse_transform_call_from_line(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.starts_with("set ")
        || trimmed.starts_with("if ")
        || trimmed.starts_with("else")
        || trimmed.starts_with("match ")
        || trimmed.starts_with("import ")
        || trimmed.starts_with("struct ")
        || trimmed.starts_with("query ")
        || trimmed.starts_with("mutation ")
        || trimmed.starts_with("iterator ")
        || trimmed.starts_with("subscription ")
        || trimmed.starts_with("test ")
        || trimmed.starts_with("proof ")
        || trimmed.starts_with("assert ")
    {
        return None;
    }

    let work = trimmed.strip_prefix("|>").unwrap_or(trimmed).trim();
    if work.starts_with("if ") {
        return None;
    }

    let dot = work.find('.')?;
    let open = work.find('(')?;
    if dot >= open {
        return None;
    }

    let module = &work[..dot];
    let op = &work[dot + 1..open];
    if !is_ident(module) || !is_ident(op) {
        return None;
    }

    find_op_spec(module, op)?;
    Some((module.to_string(), op.to_string()))
}

fn last_pipeline_op_in_scope(text: &str, line_number: usize) -> Option<(String, String)> {
    let mut in_executable = false;
    let mut brace_depth = 0i32;
    let mut last_op: Option<(String, String)> = None;

    for (idx, line) in text.lines().enumerate() {
        if idx >= line_number {
            break;
        }

        let trimmed = line.trim_start();
        if brace_depth == 0 && is_executable_block_start(trimmed) {
            in_executable = true;
            last_op = None;
        }

        if in_executable && let Some(op) = parse_transform_call_from_line(line) {
            last_op = Some(op);
        }

        let opens = line.chars().filter(|c| *c == '{').count() as i32;
        let closes = line.chars().filter(|c| *c == '}').count() as i32;
        brace_depth += opens - closes;
        if brace_depth < 0 {
            brace_depth = 0;
        }

        if brace_depth == 0 {
            in_executable = false;
        }
    }

    last_op
}

fn is_executable_block_start(trimmed: &str) -> bool {
    executable_head(trimmed).is_some() && trimmed.contains('{')
}

fn object_field_names(fields: &[grapheme_signatures::ObjectFieldSpec]) -> Vec<String> {
    fields.iter().map(|field| field.name.to_string()).collect()
}

pub(crate) fn inferred_current_fields_at_line(
    text: &str,
    _uri: &Url,
    line_number: usize,
    path_prefix: &[String],
) -> Vec<String> {
    let Some((module, op)) = last_pipeline_op_in_scope(text, line_number) else {
        return Vec::new();
    };

    if op_uses_host_envelope(&module, &op) {
        return match path_prefix {
            [] => object_field_names(host_envelope_output_fields()),
            [segment] if segment == "data" => op_output_object_fields(&module, &op)
                .map(object_field_names)
                .unwrap_or_default(),
            [segment] if segment == "meta" => vec!["schema".to_string(), "legacy_flat".to_string()],
            _ => Vec::new(),
        };
    }

    if !path_prefix.is_empty() {
        return Vec::new();
    }

    op_output_object_fields(&module, &op)
        .map(object_field_names)
        .unwrap_or_default()
}

pub(crate) fn current_field_completion_detail(
    text: &str,
    line_number: usize,
    path_prefix: &[String],
) -> Option<String> {
    let (module, op) = last_pipeline_op_in_scope(text, line_number)?;
    let scope = match path_prefix {
        [] if op_uses_host_envelope(&module, &op) => "$current (envelope)".to_string(),
        [] => "$current".to_string(),
        segments => format!("$current.{}", segments.join(".")),
    };
    Some(format!("field on {scope} from `{module}.{op}`"))
}

pub(crate) fn namespace_type_prefix_at_position(
    line: &str,
    character: usize,
) -> Option<(&str, &str)> {
    if line.is_empty() {
        return None;
    }

    let bytes = line.as_bytes();
    let mut cursor = character.min(bytes.len());
    if cursor == bytes.len() && cursor > 0 {
        cursor -= 1;
    }

    let mut start = cursor;
    while start > 0 && (is_ident_char(bytes[start - 1]) || bytes[start - 1] == b':') {
        start -= 1;
    }

    let mut end = cursor;
    while end < bytes.len() && (is_ident_char(bytes[end]) || bytes[end] == b':') {
        end += 1;
    }

    let token = &line[start..end];
    let (namespace, type_prefix) = token.split_once("::")?;
    if !is_ident(namespace) {
        return None;
    }
    if !type_prefix.is_empty() && !is_ident(type_prefix) {
        return None;
    }
    Some((namespace, type_prefix))
}

fn namespaced_type_at_position(line: &str, character: usize) -> Option<(String, String)> {
    let (namespace, type_name) = namespace_type_prefix_at_position(line, character)?;
    if type_name.is_empty() {
        return None;
    }
    Some((namespace.to_string(), type_name.to_string()))
}

pub(crate) fn resolve_imported_type_names(text: &str, uri: &Url, namespace: &str) -> Vec<String> {
    let imports = parse_type_imports(text);
    let Some(path) = imports.get(namespace) else {
        return Vec::new();
    };

    let Some(imported_text) = read_imported_file_text(uri, path) else {
        return Vec::new();
    };

    parse_struct_names(&imported_text)
}

fn resolve_imported_type_fields(
    text: &str,
    uri: &Url,
    namespace: &str,
    type_name: &str,
) -> Vec<String> {
    let imports = parse_type_imports(text);
    let Some(path) = imports.get(namespace) else {
        return Vec::new();
    };

    let Some(imported_text) = read_imported_file_text(uri, path) else {
        return Vec::new();
    };

    parse_struct_fields(&imported_text)
        .remove(type_name)
        .unwrap_or_default()
}

fn parse_type_imports(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let rest = if let Some(r) = trimmed.strip_prefix("import types ") {
            r
        } else if let Some(r) = trimmed.strip_prefix("import ") {
            if r.trim_start().starts_with('{') {
                continue;
            }
            r
        } else {
            continue;
        };

        let Some((alias_part, path_part)) = rest.split_once(" from ") else {
            continue;
        };

        let alias = alias_part.trim();
        let path = path_part.trim().trim_matches('"');
        if alias.is_empty()
            || path.is_empty()
            || !is_ident(alias)
            || !grapheme_compiler::is_file_import_path(path)
        {
            continue;
        }

        out.insert(alias.to_string(), path.to_string());
    }
    out
}

pub(crate) fn read_imported_file_text(current_uri: &Url, import_path: &str) -> Option<String> {
    if let Some(source) = stdlib::read_import_source(import_path) {
        return Some(source);
    }
    let current_file = current_uri.to_file_path().ok()?;
    let resolver = grapheme_compiler::FsModuleResolver::for_file(&current_file);
    let from = current_file.to_string_lossy().replace('\\', "/");
    grapheme_compiler::ModuleResolver::resolve(&resolver, import_path, Some(&from))
        .ok()
        .map(|m| m.source)
}

fn parse_struct_names(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            let rest = trimmed.strip_prefix("struct ")?;
            let name = stdlib::bare_symbol_name(
                rest.split(|c: char| c.is_ascii_whitespace() || c == '{')
                    .next()
                    .unwrap_or("")
                    .trim(),
            );
            if is_ident(name) {
                Some(name.to_string())
            } else {
                None
            }
        })
        .collect()
}

fn is_current_context(line: &str, character: usize) -> bool {
    let clamped = character.min(line.len());
    line[..clamped].contains("$current")
}

pub(crate) fn typed_current_fields_at_line(
    text: &str,
    uri: &Url,
    line_number: usize,
) -> Vec<String> {
    let Some((type_name, _)) = enclosing_executable_signature(text, line_number) else {
        return Vec::new();
    };

    resolve_fields_for_type_ref(text, uri, &type_name)
}

fn resolve_fields_for_type_ref(text: &str, uri: &Url, type_ref: &str) -> Vec<String> {
    if let Some((namespace, type_name)) = type_ref.split_once("::") {
        return resolve_imported_type_fields(text, uri, namespace, type_name);
    }

    let structs = parse_struct_fields(text);
    structs.get(type_ref).cloned().unwrap_or_default()
}

fn parse_struct_fields(text: &str) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    let mut current_struct: Option<String> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if current_struct.is_none() {
            if let Some(rest) = trimmed.strip_prefix("struct ") {
                let name = rest
                    .split(|c: char| c.is_ascii_whitespace() || c == '{')
                    .next()
                    .unwrap_or("")
                    .trim();
                if !name.is_empty() {
                    current_struct = Some(name.to_string());
                    out.entry(name.to_string()).or_insert_with(Vec::new);
                }
            }
            continue;
        }

        if trimmed.starts_with('}') {
            current_struct = None;
            continue;
        }

        let Some(struct_name) = current_struct.as_ref() else {
            continue;
        };

        if let Some((left, _)) = trimmed.split_once(':') {
            let field = left.trim().trim_end_matches('?').trim();
            if is_ident(field) {
                out.entry(struct_name.clone())
                    .or_insert_with(Vec::new)
                    .push(field.to_string());
            }
        }
    }

    out
}

fn enclosing_executable_signature(
    text: &str,
    line_number: usize,
) -> Option<(String, Option<String>)> {
    let mut current_signature: Option<String> = None;
    let mut current_output: Option<String> = None;
    let mut brace_depth: i32 = 0;

    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if brace_depth == 0 {
            let sig = parse_executable_input_and_output_type(trimmed);
            current_signature = sig.as_ref().map(|(input, _)| input.clone());
            current_output = sig.and_then(|(_, output)| output);
        }

        let opens = line.chars().filter(|c| *c == '{').count() as i32;
        let closes = line.chars().filter(|c| *c == '}').count() as i32;
        brace_depth += opens - closes;
        if brace_depth < 0 {
            brace_depth = 0;
        }

        if idx == line_number {
            if let Some(input) = current_signature {
                return Some((input, current_output));
            }
            return None;
        }

        if brace_depth == 0 {
            current_signature = None;
            current_output = None;
        }
    }

    None
}

fn parse_executable_input_and_output_type(trimmed_line: &str) -> Option<(String, Option<String>)> {
    let starts_with_executable = trimmed_line.starts_with("query ")
        || trimmed_line.starts_with("mutation ")
        || trimmed_line.starts_with("iterator ")
        || trimmed_line.starts_with("subscription ");

    if !starts_with_executable {
        return None;
    }

    let on_index = trimmed_line.find(" on ")?;
    let after_on = &trimmed_line[on_index + 4..];
    let input = after_on
        .split(|c: char| c.is_ascii_whitespace() || c == '-' || c == '{' || c == '@')
        .next()
        .unwrap_or("")
        .trim();

    if input.is_empty() || !is_type_ref(input) {
        return None;
    }

    let output = if let Some((_, right)) = after_on.split_once("->") {
        let output = right
            .split(|c: char| c.is_ascii_whitespace() || c == '{' || c == '@')
            .next()
            .unwrap_or("")
            .trim();
        if output.is_empty() || !is_type_ref(output) {
            None
        } else {
            Some(output.to_string())
        }
    } else {
        None
    };

    Some((input.to_string(), output))
}

fn parse_executable_signatures(text: &str) -> HashMap<String, ExecutableSignatureIndex> {
    let mut out = HashMap::new();

    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some((_, rest)) = executable_head(trimmed) else {
            continue;
        };

        let name = rest
            .split(|c: char| c.is_ascii_whitespace() || c == '(' || c == '{')
            .next()
            .unwrap_or("")
            .trim();
        if !is_ident(name) {
            continue;
        }

        let Some((input_type, output_type)) = parse_executable_input_and_output_type(trimmed)
        else {
            continue;
        };

        out.insert(
            name.to_string(),
            ExecutableSignatureIndex {
                name: name.to_string(),
                input_type,
                output_type,
            },
        );
    }

    out
}

fn executable_head(trimmed_line: &str) -> Option<(&'static str, &str)> {
    if let Some(rest) = trimmed_line.strip_prefix("query ") {
        return Some(("query", rest));
    }
    if let Some(rest) = trimmed_line.strip_prefix("mutation ") {
        return Some(("mutation", rest));
    }
    if let Some(rest) = trimmed_line.strip_prefix("iterator ") {
        return Some(("iterator", rest));
    }
    if let Some(rest) = trimmed_line.strip_prefix("subscription ") {
        return Some(("subscription", rest));
    }
    None
}

fn is_type_ref(value: &str) -> bool {
    if value.contains("::") {
        let mut parts = value.split("::");
        let Some(ns) = parts.next() else {
            return false;
        };
        let Some(name) = parts.next() else {
            return false;
        };
        parts.next().is_none() && is_ident(ns) && is_ident(name)
    } else {
        is_ident(value)
    }
}

pub(crate) fn is_keyword(value: &str) -> bool {
    matches!(
        value,
        "import"
            | "from"
            | "glyph"
            | "query"
            | "mutation"
            | "task"
            | "view"
            | "state"
            | "style"
            | "theme"
            | "const"
            | "set"
            | "for"
            | "below"
            | "dark"
            | "iterator"
            | "subscription"
            | "fragment"
            | "on"
            | "schema"
            | "type"
            | "types"
            | "struct"
            | "module"
            | "propose"
            | "return"
            | "then"
            | "else"
            | "when"
            | "test"
            | "proof"
            | "assert"
            | "mock"
            | "deny"
            | "given"
            | "run"
            | "forall"
            | "fuzz"
            | "steps"
            | "seed"
            | "cases"
            | "old"
            | "in"
            | "called"
            | "refused"
            | "fails"
            | "throws"
            | "pure"
            | "forbids"
            | "allows_only"
            | "never_throws"
            | "throws_only"
            | "terminates"
            | "reachable"
            | "never"
            | "no_dead_states"
            | "all_transitions_valid"
            | "invariant"
            | "requires"
            | "ensures"
            | "enum"
            | "state_machine"
            | "transition"
            | "terminal"
            | "apply"
            | "error"
            | "fail"
            | "let"
            | "if"
            | "match"
            | "as"
            | "private"
            | "true"
            | "false"
            | "None"
            | "database"
            | "table"
            | "key"
            | "relation"
            | "join"
            | "left"
            | "where"
            | "order"
            | "by"
            | "take"
            | "skip"
            | "select"
            | "insert"
            | "update"
            | "delete"
            | "returning"
            | "asc"
            | "desc"
    )
}

pub(crate) fn is_builtin_type(value: &str) -> bool {
    matches!(
        value,
        "String"
            | "Float"
            | "Int"
            | "Bool"
            | "Char"
            | "Bytes"
            | "None"
            | "Map"
            | "Set"
            | "Object"
            | "List"
            | "Any"
            | "Json"
            | "JsonValue"
            | "Void"
    )
}

fn missing_if_branch_targets_at_line(
    text: &str,
    line_number: usize,
    existing_defs: &std::collections::HashSet<String>,
) -> Vec<String> {
    let Some(line) = line_at(text, line_number) else {
        return Vec::new();
    };

    let Some((then_target, else_target)) = parse_if_step_targets(line) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for target in [then_target, else_target] {
        if is_branch_return_target(&target) || existing_defs.contains(&target) {
            continue;
        }

        if !out.contains(&target) {
            out.push(target);
        }
    }

    out
}

fn parse_if_step_targets(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    if !trimmed.starts_with("if ") {
        return None;
    }

    let then_idx = trimmed.find(" then ")?;
    let else_idx = trimmed[then_idx + 6..].find(" else ")? + then_idx + 6;

    let then_raw = &trimmed[then_idx + 6..else_idx];
    let else_raw = &trimmed[else_idx + 6..];

    let then_target = parse_branch_target_token(then_raw)?;
    let else_target = parse_branch_target_token(else_raw)?;
    Some((then_target, else_target))
}

fn parse_branch_target_token(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let token = trimmed
        .split(|c: char| c.is_ascii_whitespace() || c == ',' || c == ')' || c == '(')
        .next()
        .unwrap_or("")
        .trim();

    if token.is_empty() {
        return None;
    }

    if is_ident(token) || token == "return" {
        Some(token.to_string())
    } else {
        None
    }
}

fn is_branch_return_target(target: &str) -> bool {
    target == "return" || target == "$return"
}

fn build_iterator_skeleton(target: &str, input_type: &str, output_type: Option<&str>) -> String {
    let signature = match output_type {
        Some(out) => format!("on {} -> {}", input_type, out),
        None => format!("on {}", input_type),
    };

    format!(
        "\n\niterator {} {} {{\n  core.echo(message: \"todo:{}\")\n}}\n",
        target, signature, target
    )
}

fn workspace_roots_from_initialize(params: &InitializeParams) -> Vec<Url> {
    let mut roots = Vec::new();

    if let Some(workspace_folders) = &params.workspace_folders {
        for folder in workspace_folders {
            if folder.uri.scheme() == "file" {
                roots.push(folder.uri.clone());
            }
        }
    }

    if roots.is_empty()
        && let Some(root_uri) = &params.root_uri
        && root_uri.scheme() == "file"
    {
        roots.push(root_uri.clone());
    }

    roots
}

fn load_workspace_documents(roots: &[Url]) -> HashMap<Url, String> {
    let mut docs = HashMap::new();

    for root in roots {
        let Ok(path) = root.to_file_path() else {
            continue;
        };

        collect_gr_files(&path, &mut docs);
    }

    docs
}

fn collect_gr_files(dir: &Path, out: &mut HashMap<Url, String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if should_skip_dir(&path) {
                continue;
            }
            collect_gr_files(&path, out);
            continue;
        }

        if !is_grapheme_source_file(&path) {
            continue;
        }

        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };

        let Ok(uri) = Url::from_file_path(&path) else {
            continue;
        };

        out.insert(uri, text);
    }
}

fn is_grapheme_source_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gr"))
}

fn should_skip_dir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };

    matches!(name, ".git" | "target" | "node_modules" | ".vscode")
}

fn simple_format(input: &str) -> String {
    let lines = input
        .lines()
        .map(|line| line.trim_end())
        .collect::<Vec<_>>();
    let mut out = lines.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

pub(crate) fn full_document_range(text: &str) -> Range {
    let mut line_count: u32 = 0;
    let mut last_line_len: u32 = 0;

    for line in text.split('\n') {
        last_line_len = line.chars().count() as u32;
        line_count += 1;
    }

    if line_count == 0 {
        line_count = 1;
    }

    Range {
        start: Position {
            line: 0,
            character: 0,
        },
        end: Position {
            line: line_count.saturating_sub(1),
            character: last_line_len,
        },
    }
}

/// Run the Grapheme LSP over explicit async IO streams.
pub async fn run_server<R, W>(stdin: R, stdout: W)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (service, socket) = LspService::new(Backend::new);
    Server::new(stdin, stdout, socket).serve(service).await;
}

/// Run the Grapheme LSP over stdio.
pub async fn run_stdio() {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();

    run_server(stdin, stdout).await;
}

fn lsp_capability_search_dirs(project_root: Option<&Path>) -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Some(root) = project_root {
        dirs.push(root.join(".grapheme").join("capabilities"));
    }
    if let Some(raw) = std::env::var_os("GRAPHEME_CAPABILITY_PATH") {
        for dir in std::env::split_paths(&raw) {
            if !dir.as_os_str().is_empty() {
                dirs.push(dir);
            }
        }
    }
    if let Some(explicit) = std::env::var_os("GRAPHEME_HOME")
        && !explicit.is_empty()
    {
        dirs.push(std::path::PathBuf::from(explicit).join("capabilities"));
    } else if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        dirs.push(
            std::path::PathBuf::from(home)
                .join(".grapheme")
                .join("capabilities"),
        );
    }
    dirs
}

fn find_grapheme_toml_from(start: &Path) -> Option<std::path::PathBuf> {
    let mut cur = if start.is_file() {
        start.parent()?.to_path_buf()
    } else {
        start.to_path_buf()
    };
    loop {
        let candidate = cur.join("grapheme.toml");
        if candidate.is_file() {
            return Some(candidate);
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn load_mounted_catalogs_for_uri(
    uri: &Url,
    workspace_roots: &[Url],
) -> (
    Option<grapheme_compiler::ElementCatalog>,
    grapheme_compiler::CapabilityCatalog,
) {
    let (elements, caps, _, _) =
        load_mounted_catalogs_for_uri_with_docs(uri, workspace_roots, &HashMap::new());
    (elements, caps)
}

fn load_mounted_catalogs_for_uri_with_docs(
    uri: &Url,
    workspace_roots: &[Url],
    open_docs: &HashMap<Url, String>,
) -> (
    Option<grapheme_compiler::ElementCatalog>,
    grapheme_compiler::CapabilityCatalog,
    grapheme_compiler::SyntaxCatalog,
    Vec<Diagnostic>,
) {
    let mut cfg_path = uri
        .to_file_path()
        .ok()
        .and_then(|p| find_grapheme_toml_from(&p));
    if cfg_path.is_none() {
        for root_url in workspace_roots {
            if let Ok(root_path) = root_url.to_file_path()
                && let Some(found) = find_grapheme_toml_from(&root_path)
            {
                cfg_path = Some(found);
                break;
            }
        }
    }

    let project_root = cfg_path
        .as_ref()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let search_dirs = lsp_capability_search_dirs(project_root.as_deref());

    let mut element_catalog: Option<grapheme_compiler::ElementCatalog> = None;
    let mut capability_catalog = grapheme_compiler::CapabilityCatalog::empty();
    let mut syntax_catalog = grapheme_compiler::SyntaxCatalog::empty();
    let mut syntax_diagnostics = Vec::new();

    if let Some(toml_path) = cfg_path.as_ref()
        && let Ok(raw) = fs::read_to_string(toml_path)
        && let Ok(parsed) = toml::from_str::<toml::Value>(&raw)
        && let Some(caps_table) = parsed.get("capabilities").and_then(toml::Value::as_table)
    {
        let root = toml_path.parent();
        for (name, val) in caps_table {
            let source = val.get("source").and_then(toml::Value::as_str);
            let version = val.get("version").and_then(toml::Value::as_str);
            let Some(manifest_path) = grapheme_runtime::resolve_capability_manifest_path_versioned(
                name,
                root,
                source,
                version,
                &search_dirs,
            ) else {
                continue;
            };
            merge_loaded_capability_into_lsp_catalogs(
                &manifest_path,
                open_docs,
                &mut element_catalog,
                &mut capability_catalog,
                &mut syntax_catalog,
                &mut syntax_diagnostics,
            );
        }
    }

    // Also expose globally/locally installed capabilities for standalone files.
    for loaded in grapheme_runtime::discover_installed_capabilities(&search_dirs) {
        if let Ok(parsed_caps) = grapheme_compiler::CapabilityCatalog::parse(&loaded.raw_json) {
            let _ = capability_catalog.merge(&parsed_caps);
        }
        if element_catalog.is_none()
            && let Some(cat_path) = loaded.element_catalog_path.as_ref()
            && let Ok(raw) = fs::read_to_string(cat_path)
            && let Ok(cat) = grapheme_compiler::ElementCatalog::parse(&raw)
        {
            element_catalog = Some(cat);
        }
        syntax_ext::merge_loaded_capability_syntax(
            &loaded,
            open_docs,
            &mut syntax_catalog,
            &mut syntax_diagnostics,
        );
    }

    // Merge project-local `syntax.gr` (preferring unsaved in-memory buffer).
    syntax_ext::merge_project_local_syntax(
        uri,
        cfg_path.as_deref(),
        open_docs,
        &mut syntax_catalog,
        &mut syntax_diagnostics,
    );

    (
        element_catalog,
        capability_catalog,
        syntax_catalog,
        syntax_diagnostics,
    )
}

fn merge_loaded_capability_into_lsp_catalogs(
    manifest_path: &Path,
    open_docs: &HashMap<Url, String>,
    element_catalog: &mut Option<grapheme_compiler::ElementCatalog>,
    capability_catalog: &mut grapheme_compiler::CapabilityCatalog,
    syntax_catalog: &mut grapheme_compiler::SyntaxCatalog,
    syntax_diagnostics: &mut Vec<Diagnostic>,
) {
    let Ok(loaded) = grapheme_runtime::load_capability_manifest(manifest_path) else {
        return;
    };
    if let Ok(parsed_caps) = grapheme_compiler::CapabilityCatalog::parse(&loaded.raw_json) {
        let _ = capability_catalog.merge(&parsed_caps);
    }
    if element_catalog.is_none()
        && let Some(cat_path) = loaded.element_catalog_path.as_ref()
        && let Ok(raw) = fs::read_to_string(cat_path)
        && let Ok(cat) = grapheme_compiler::ElementCatalog::parse(&raw)
    {
        *element_catalog = Some(cat);
    }
    syntax_ext::merge_loaded_capability_syntax(
        &loaded,
        open_docs,
        syntax_catalog,
        syntax_diagnostics,
    );
}

#[cfg(test)]
fn diagnostics_for_source(
    text: &str,
    mounted_elements: Option<grapheme_compiler::ElementCatalog>,
    mounted_caps: grapheme_compiler::CapabilityCatalog,
) -> Vec<Diagnostic> {
    diagnostics_for_source_at(
        text,
        None,
        &HashMap::new(),
        &[],
        mounted_elements,
        mounted_caps,
    )
}

fn build_lsp_compile_options_with_syntax(
    source_path: Option<PathBuf>,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_elements: Option<grapheme_compiler::ElementCatalog>,
    mounted_caps: grapheme_compiler::CapabilityCatalog,
    mounted_syntax: grapheme_compiler::SyntaxCatalog,
) -> grapheme_compiler::CompileOptions {
    let mut compile_options = grapheme_compiler::CompileOptions::default();
    if let Some(elements) = mounted_elements {
        compile_options.element_catalog = elements;
    }
    compile_options.capability_catalog = mounted_caps;
    compile_options.syntax_catalog = mounted_syntax;
    compile_options.extension_verifier =
        Some(std::sync::Arc::new(grapheme_compiler::BuiltinApiVerifier));
    if let Some(ref file_path) = source_path {
        compile_options.source_path = Some(file_path.clone());
        let project_root = grapheme_compiler::find_project_root(file_path)
            .or_else(|| workspace_roots.first().cloned());
        let base_dir = file_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let fs_resolver = std::sync::Arc::new(grapheme_compiler::FsModuleResolver::new(
            base_dir,
            project_root.clone(),
        ));
        if open_docs.is_empty() {
            compile_options.module_resolver = Some(fs_resolver);
        } else {
            let mut mem = grapheme_compiler::MemoryModuleResolver::new();
            if let Some(root) = project_root {
                mem = mem.with_project_root(root.to_string_lossy().replace('\\', "/"));
            }
            for (doc_uri, doc_text) in open_docs {
                if let Ok(p) = doc_uri.to_file_path() {
                    mem.insert(p.to_string_lossy().replace('\\', "/"), doc_text.clone());
                }
            }
            compile_options.module_resolver = Some(std::sync::Arc::new(
                grapheme_compiler::OverlayModuleResolver::new(
                    std::sync::Arc::new(mem),
                    fs_resolver,
                ),
            ));
        }
    }
    compile_options
}

fn compile_for_lsp(
    text: &str,
    compile_options: grapheme_compiler::CompileOptions,
) -> std::result::Result<grapheme_compiler::CompilationArtifact, grapheme_compiler::CompilerError> {
    let ast = grapheme_compiler::parse(text)?;
    grapheme_compiler::compile_program(ast, compile_options)
}

fn span_to_line_range(text: &str, span: Option<grapheme_compiler::SourceSpan>) -> Range {
    match span {
        Some(span) => {
            let line = span.line.saturating_sub(1);
            let start_col = span.column.saturating_sub(1);
            let line_text = text_line(text, line as usize).unwrap_or("");
            let end_col = line_len(line_text).max(start_col + 1);
            Range::new(Position::new(line, start_col), Position::new(line, end_col))
        }
        None => full_document_range(text),
    }
}

#[cfg(test)]
fn diagnostics_for_source_at(
    text: &str,
    source_path: Option<PathBuf>,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_elements: Option<grapheme_compiler::ElementCatalog>,
    mounted_caps: grapheme_compiler::CapabilityCatalog,
) -> Vec<Diagnostic> {
    diagnostics_for_source_at_with_syntax(
        text,
        source_path,
        open_docs,
        workspace_roots,
        mounted_elements,
        mounted_caps,
        grapheme_compiler::SyntaxCatalog::empty(),
    )
}

fn diagnostics_for_source_at_with_syntax(
    text: &str,
    source_path: Option<PathBuf>,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_elements: Option<grapheme_compiler::ElementCatalog>,
    mounted_caps: grapheme_compiler::CapabilityCatalog,
    mounted_syntax: grapheme_compiler::SyntaxCatalog,
) -> Vec<Diagnostic> {
    let compile_options = build_lsp_compile_options_with_syntax(
        source_path,
        open_docs,
        workspace_roots,
        mounted_elements,
        mounted_caps,
        mounted_syntax,
    );

    match compile_for_lsp(text, compile_options) {
        Ok(compilation) => {
            let has_proofs = compilation
                .ast
                .definitions
                .iter()
                .any(|d| matches!(d, grapheme_compiler::ast::Definition::Proof(_)));
            if !has_proofs {
                return Vec::new();
            }
            let report = grapheme_compiler::verify_program(&compilation, None);
            let mut diags = Vec::new();
            for proof in &report.proofs {
                for clause in &proof.clauses {
                    let (severity, code, message) = match &clause.status {
                        grapheme_compiler::ClauseStatus::Proved { .. } => continue,
                        grapheme_compiler::ClauseStatus::Refuted { counterexample } => (
                            DiagnosticSeverity::ERROR,
                            "grapheme/proof-refuted",
                            format!(
                                "proof '{}' refuted `{}`: {}",
                                proof.name, clause.clause, counterexample
                            ),
                        ),
                        grapheme_compiler::ClauseStatus::Error { reason } => (
                            DiagnosticSeverity::ERROR,
                            "grapheme/proof-error",
                            format!(
                                "proof '{}' error in `{}`: {}",
                                proof.name, clause.clause, reason
                            ),
                        ),
                        grapheme_compiler::ClauseStatus::Unprovable { reason } => (
                            DiagnosticSeverity::WARNING,
                            "grapheme/proof-unprovable",
                            format!(
                                "proof '{}' unprovable `{}`: {}\nhelp: tighten preconditions with `requires ...` or add a runtime `assert` guard",
                                proof.name, clause.clause, reason
                            ),
                        ),
                    };
                    diags.push(Diagnostic {
                        range: span_to_line_range(text, clause.span.or(proof.span)),
                        severity: Some(severity),
                        code: Some(NumberOrString::String(code.to_string())),
                        code_description: None,
                        source: Some("grapheme-proof".to_string()),
                        message,
                        related_information: None,
                        tags: None,
                        data: None,
                    });
                }
            }
            diags
        }
        Err(err) => {
            let fallback = full_document_range(text);
            let structured = err.diagnostics();
            if structured.is_empty() {
                let synth = grapheme_compiler::Diagnostic {
                    severity: "error".to_string(),
                    kind: "type".to_string(),
                    message: err.to_string(),
                    span: None,
                };
                return vec![diagnostics::format_compiler_diagnostic(
                    text, &synth, fallback,
                )];
            }
            structured
                .into_iter()
                .map(|diag| diagnostics::format_compiler_diagnostic(text, &diag, fallback))
                .collect()
        }
    }
}

#[cfg(test)]
fn code_lens_for_source_at(
    text: &str,
    source_path: Option<PathBuf>,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_elements: Option<grapheme_compiler::ElementCatalog>,
    mounted_caps: grapheme_compiler::CapabilityCatalog,
) -> Vec<CodeLens> {
    code_lens_for_source_at_with_syntax(
        text,
        source_path,
        open_docs,
        workspace_roots,
        mounted_elements,
        mounted_caps,
        grapheme_compiler::SyntaxCatalog::default(),
    )
}

fn code_lens_for_source_at_with_syntax(
    text: &str,
    source_path: Option<PathBuf>,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_elements: Option<grapheme_compiler::ElementCatalog>,
    mounted_caps: grapheme_compiler::CapabilityCatalog,
    mounted_syntax: grapheme_compiler::SyntaxCatalog,
) -> Vec<CodeLens> {
    let compile_options = build_lsp_compile_options_with_syntax(
        source_path,
        open_docs,
        workspace_roots,
        mounted_elements,
        mounted_caps,
        mounted_syntax,
    );
    let Ok(compilation) = compile_for_lsp(text, compile_options) else {
        return Vec::new();
    };

    let mut lenses = Vec::new();
    let report = grapheme_compiler::verify_program(&compilation, None);
    for proof in &report.proofs {
        let total = proof.clauses.len();
        let proved = proof
            .clauses
            .iter()
            .filter(|c| c.status.is_proved())
            .count();
        let refuted = proof
            .clauses
            .iter()
            .filter(|c| {
                matches!(
                    c.status,
                    grapheme_compiler::ClauseStatus::Refuted { .. }
                        | grapheme_compiler::ClauseStatus::Error { .. }
                )
            })
            .count();
        let unprovable = total.saturating_sub(proved + refuted);

        let title = if proof.passed {
            format!("✓ Proof {}: {proved}/{total} clauses proved", proof.name)
        } else if refuted > 0 {
            format!(
                "✗ Proof {}: {proved}/{total} proved ({refuted} refuted)",
                proof.name
            )
        } else {
            format!(
                "? Proof {}: {proved}/{total} proved ({unprovable} unprovable)",
                proof.name
            )
        };

        lenses.push(CodeLens {
            range: span_to_line_range(text, proof.span),
            command: Some(Command {
                title,
                command: "grapheme.verifyProof".to_string(),
                arguments: Some(vec![proof.name.clone().into()]),
            }),
            data: None,
        });
    }

    for def in &compilation.ast.definitions {
        if let grapheme_compiler::ast::Definition::Test(test_def) = def {
            let span = test_def.span.and_then(|pos| {
                (pos.line > 0).then_some(grapheme_compiler::SourceSpan {
                    line: pos.line,
                    column: pos.column,
                    end_line: pos.line,
                    end_column: pos.column,
                })
            });
            lenses.push(CodeLens {
                range: span_to_line_range(text, span),
                command: Some(Command {
                    title: format!("▶ Test {}", test_def.name),
                    command: "grapheme.runTest".to_string(),
                    arguments: Some(vec![test_def.name.clone().into()]),
                }),
                data: None,
            });
        }
    }

    lenses
}

fn mounted_op_hover(
    catalog: &grapheme_compiler::CapabilityCatalog,
    module: &str,
    op: &str,
) -> Option<Hover> {
    let target_mod = module.to_ascii_lowercase();
    for m in catalog.modules() {
        if m.module_id != target_mod {
            continue;
        }
        if let Some(spec) = m.ops.iter().find(|o| o.op == op) {
            let args = if spec.args.is_empty() {
                "(none)".to_string()
            } else {
                spec.args
                    .iter()
                    .map(|a| {
                        let opt = if a.required { "" } else { "?" };
                        format!("{}{}: {:?}", a.name, opt, a.ty)
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let markdown = format!(
                "**{}.{}** *(mounted capability)*\n\n- args: `{}`\n- effect: `{:?}`",
                m.module_id, spec.op, args, spec.effect
            );
            return Some(Hover {
                contents: HoverContents::Markup(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: markdown,
                }),
                range: None,
            });
        }
    }
    None
}

pub(crate) fn mounted_op_completions(
    catalog: &grapheme_compiler::CapabilityCatalog,
    prefix: Option<(&str, &str)>,
) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    for m in catalog.modules() {
        for spec in &m.ops {
            let include = match prefix {
                Some((module, op_prefix)) => {
                    m.module_id.eq_ignore_ascii_case(module) && spec.op.starts_with(op_prefix)
                }
                None => true,
            };
            if !include {
                continue;
            }
            let arg_snippet = spec
                .args
                .iter()
                .filter(|a| a.required)
                .enumerate()
                .map(|(idx, a)| format!("{}: ${{{}:{}}}", a.name, idx + 1, a.name))
                .collect::<Vec<_>>()
                .join(", ");
            let insert_text = if prefix.is_some() {
                format!("{}({})", spec.op, arg_snippet)
            } else {
                format!("{}.{}({})", m.module_id, spec.op, arg_snippet)
            };
            let args_doc = spec
                .args
                .iter()
                .map(|a| {
                    let opt = if a.required { "" } else { "?" };
                    format!("{}{}: {:?}", a.name, opt, a.ty)
                })
                .collect::<Vec<_>>()
                .join(", ");
            items.push(CompletionItem {
                label: format!("{}.{}", m.module_id, spec.op),
                kind: Some(CompletionItemKind::FUNCTION),
                detail: Some("mounted capability op".to_string()),
                documentation: Some(Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: format!(
                        "Mounted capability operation `{}.{}`\n\n- args: `{}`\n- effect: `{:?}`",
                        m.module_id, spec.op, args_doc, spec.effect
                    ),
                })),
                insert_text: Some(insert_text),
                insert_text_format: Some(InsertTextFormat::SNIPPET),
                ..CompletionItem::default()
            });
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    const PDF_PIPELINE: &str = r#"import pdf from "grapheme/pdf"
import core from "grapheme/core"

query PdfGenerateDemo {
  set {
    title: "Grapheme PDF"
    body: "Hello"
  }
  |> pdf.generate(title: $state.title, body: $state.body)
  |> core.echo(message: $current.data.page_count)
}
"#;

    #[test]
    fn parse_transform_call_from_pipeline_line() {
        let op = parse_transform_call_from_line("  |> pdf.generate(title: $state.title)");
        assert_eq!(op, Some(("pdf".to_string(), "generate".to_string())));
    }

    #[test]
    fn last_pipeline_op_uses_prior_step_not_current_line() {
        let line_number = PDF_PIPELINE
            .lines()
            .position(|line| line.contains("core.echo"))
            .expect("echo line");
        let last = last_pipeline_op_in_scope(PDF_PIPELINE, line_number);
        assert_eq!(last, Some(("pdf".to_string(), "generate".to_string())));
    }

    #[test]
    fn inferred_envelope_fields_on_current_root() {
        let line_number = PDF_PIPELINE
            .lines()
            .position(|line| line.contains("core.echo"))
            .expect("echo line");
        let fields = inferred_current_fields_at_line(
            PDF_PIPELINE,
            &Url::parse("file:///tmp/x.gr").unwrap(),
            line_number,
            &[],
        );
        assert!(fields.contains(&"data".to_string()));
        assert!(fields.contains(&"meta".to_string()));
        assert!(fields.contains(&"error".to_string()));
    }

    #[test]
    fn inferred_data_payload_fields_after_envelope_op() {
        let line_number = PDF_PIPELINE
            .lines()
            .position(|line| line.contains("core.echo"))
            .expect("echo line");
        let fields = inferred_current_fields_at_line(
            PDF_PIPELINE,
            &Url::parse("file:///tmp/x.gr").unwrap(),
            line_number,
            &[String::from("data")],
        );
        assert!(fields.contains(&"page_count".to_string()));
        assert!(fields.contains(&"bytes_base64".to_string()));
    }

    #[test]
    fn current_field_context_parses_nested_data_path() {
        let line = "|> core.echo(message: $current.data.page_count)";
        let cursor = line.find("$current.data.").unwrap() + "$current.data.".len();
        let ctx = current_field_context_at_position(line, cursor).expect("context");
        assert_eq!(ctx.path_prefix, vec!["data".to_string()]);
        assert_eq!(ctx.field_prefix, "page_count");
    }

    #[test]
    fn mounted_capability_catalog_provides_lsp_completions_hover_and_diagnostics() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("grapheme_lsp_mount_{nanos}"));
        let cap_dir = tmp.join("cap");
        fs::create_dir_all(&cap_dir).unwrap();
        fs::write(
            cap_dir.join("serve.gr"),
            "query Run { core.echo(message: \"ok\") }\n",
        )
        .unwrap();
        fs::write(
            cap_dir.join("capability.json"),
            r#"{
              "$schema": "grapheme.capability/v1",
              "id": "serve",
              "version": "0.6.0",
              "runtime": { "kind": "gr", "entry_gr": "serve.gr" },
              "compiler": {
                "modules": [
                  {
                    "module_id": "serve",
                    "backing": "host",
                    "ops": [
                      {
                        "op": "action",
                        "effect": "network",
                        "args": [
                          { "name": "name", "type": "String", "required": true },
                          { "name": "payload", "type": "Object", "required": false }
                        ]
                      }
                    ]
                  }
                ]
              },
              "grants": { "requires": [] }
            }"#,
        )
        .unwrap();
        fs::write(
            tmp.join("grapheme.toml"),
            "[project]\nname = \"demo\"\n\n[capabilities.serve]\nsource = \"./cap\"\nallow = []\n",
        )
        .unwrap();

        let route = tmp.join("route.gr");
        let uri = Url::from_file_path(&route).unwrap();
        let (elements, caps) = load_mounted_catalogs_for_uri(&uri, &[]);

        let completions = mounted_op_completions(&caps, Some(("serve", "act")));
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].label, "serve.action");

        let hover = mounted_op_hover(&caps, "serve", "action").expect("hover");
        let HoverContents::Markup(m) = hover.contents else {
            panic!("expected markdown hover");
        };
        assert!(m.value.contains("serve.action"), "{}", m.value);

        let valid_src = "query Run {\n  serve.action(name: \"Save\")\n}\n";
        let diags_ok = diagnostics_for_source(valid_src, elements.clone(), caps.clone());
        assert!(diags_ok.is_empty(), "{diags_ok:?}");

        let invalid_src = "query Run {\n  serve.action()\n}\n";
        let diags_err = diagnostics_for_source(invalid_src, elements, caps);
        assert!(
            !diags_err.is_empty(),
            "missing required 'name' should diagnose"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn multi_file_diagnostics_resolves_disk_and_unsaved_open_buffers() {
        let tmp = std::env::temp_dir().join(format!(
            "grapheme_lsp_modules_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let lib_dir = tmp.join("lib");
        fs::create_dir_all(&lib_dir).unwrap();
        fs::write(tmp.join("grapheme.toml"), "[project]\nname = \"demo\"\n").unwrap();
        let helper_path = lib_dir.join("helper.gr");
        fs::write(
            &helper_path,
            "import core from \"grapheme/core\"\nquery Ping { core.echo(message: \"pong\") }\n",
        )
        .unwrap();

        let main_path = tmp.join("main.gr");
        let main_src = "import h from \"@/lib/helper.gr\"\nquery Main { h.Ping() }\n";

        // 1. Resolves helper.gr from disk via `@/`.
        let ok = diagnostics_for_source_at(
            main_src,
            Some(main_path.clone()),
            &HashMap::new(),
            std::slice::from_ref(&tmp),
            None,
            grapheme_compiler::CapabilityCatalog::empty(),
        );
        assert!(ok.is_empty(), "{ok:?}");

        // 2. Unsaved open buffer in editor overrides disk immediately.
        let main_needs_pong = "import h from \"@/lib/helper.gr\"\nquery Main { h.Pong() }\n";
        let err_disk = diagnostics_for_source_at(
            main_needs_pong,
            Some(main_path.clone()),
            &HashMap::new(),
            std::slice::from_ref(&tmp),
            None,
            grapheme_compiler::CapabilityCatalog::empty(),
        );
        assert!(!err_disk.is_empty(), "Pong does not exist on disk yet");

        let mut open_docs = HashMap::new();
        open_docs.insert(
            Url::from_file_path(&helper_path).unwrap(),
            "import core from \"grapheme/core\"\nquery Pong { core.echo(message: \"pong\") }\n"
                .to_string(),
        );
        let ok_overlay = diagnostics_for_source_at(
            main_needs_pong,
            Some(main_path),
            &open_docs,
            std::slice::from_ref(&tmp),
            None,
            grapheme_compiler::CapabilityCatalog::empty(),
        );
        assert!(ok_overlay.is_empty(), "{ok_overlay:?}");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_and_proof_diagnostics_and_symbols() {
        let src = r#"
query Clamp(n: Int) {
    assert n >= 0, "must be non-negative"
    if n > 10 {
        return 10
    }
    return n
}

proof ClampBounded on Clamp {
    pure
    terminates
    requires n >= 0
    ensures result >= 0 && result <= 10
}

test ClampWorks on Clamp {
    let out = run(n: 20)
    assert out == 10
}
"#;
        let diags =
            diagnostics_for_source(src, None, grapheme_compiler::CapabilityCatalog::empty());
        assert!(
            diags.is_empty(),
            "expected clean diagnostics, got: {diags:?}"
        );

        let defs = index_definitions(src);
        let names: Vec<(&str, &str)> = defs
            .iter()
            .map(|d| {
                let kind = match d.kind {
                    DefinitionKind::Query => "query",
                    DefinitionKind::Proof => "proof",
                    DefinitionKind::Test => "test",
                    _ => "other",
                };
                (d.name.as_str(), kind)
            })
            .collect();
        assert_eq!(
            names,
            vec![
                ("Clamp", "query"),
                ("ClampBounded", "proof"),
                ("ClampWorks", "test"),
            ]
        );
    }

    #[test]
    fn live_proof_diagnostics_and_code_lens() {
        let src = r#"
import http from "grapheme/http"

query Safe(n: Int) {
    assert n >= 0
    if n > 10 {
        return 10
    }
    return n
}

query Remote {
    http.get(url: "https://example.com")
}

proof SafeProved on Safe {
    pure
    ensures result >= 0 && result <= 10
}

proof SafeRefuted on Safe {
    ensures result >= 5
}

proof RemoteUnprovable on Remote {
    ensures result >= 0
}

test SafeWorks on Safe {
    let y = run(n: 20)
    assert y == 10
}
"#;
        let diags =
            diagnostics_for_source(src, None, grapheme_compiler::CapabilityCatalog::empty());
        assert_eq!(
            diags.len(),
            2,
            "expected 1 refuted ERROR + 1 unprovable WARNING: {diags:?}"
        );
        assert!(
            diags
                .iter()
                .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)
                    && d.source.as_deref() == Some("grapheme-proof")
                    && d.message.contains("SafeRefuted")
                    && d.message.contains("refuted")),
            "expected refuted ERROR diagnostic: {diags:?}"
        );
        assert!(
            diags
                .iter()
                .any(|d| d.severity == Some(DiagnosticSeverity::WARNING)
                    && d.source.as_deref() == Some("grapheme-proof")
                    && d.message.contains("RemoteUnprovable")
                    && d.message.contains("unprovable")),
            "expected unprovable WARNING diagnostic: {diags:?}"
        );

        let lenses = code_lens_for_source_at(
            src,
            None,
            &HashMap::new(),
            &[],
            None,
            grapheme_compiler::CapabilityCatalog::empty(),
        );
        let titles: Vec<&str> = lenses
            .iter()
            .filter_map(|l| l.command.as_ref().map(|c| c.title.as_str()))
            .collect();
        assert!(
            titles
                .iter()
                .any(|t| t.starts_with("✓ Proof SafeProved: 2/2")),
            "expected proved badge: {titles:?}"
        );
        assert!(
            titles
                .iter()
                .any(|t| t.starts_with("✗ Proof SafeRefuted: 0/1") && t.contains("1 refuted")),
            "expected refuted badge: {titles:?}"
        );
        assert!(
            titles
                .iter()
                .any(|t| t.starts_with("? Proof RemoteUnprovable: 0/1")
                    && t.contains("1 unprovable")),
            "expected unprovable badge: {titles:?}"
        );
        assert!(
            titles.contains(&"▶ Test SafeWorks"),
            "expected test CodeLens: {titles:?}"
        );
    }

    #[test]
    fn humanized_diagnostics_full_token_spans_and_quick_fixes() {
        let uri = Url::parse("file:///tmp/diag_test.gr").unwrap();

        // 1. Parse error strips Pest ASCII art and uses grapheme/parse code.
        let bad_syntax = "query Broken {\n  if {\n}\n";
        let parse_diags = diagnostics_for_source(
            bad_syntax,
            None,
            grapheme_compiler::CapabilityCatalog::empty(),
        );
        assert!(!parse_diags.is_empty());
        let p = &parse_diags[0];
        assert_eq!(
            p.code,
            Some(NumberOrString::String("grapheme/parse".to_string()))
        );
        assert!(
            !p.message.contains("-->") && !p.message.contains("= expected"),
            "Pest ASCII art should be humanized: {}",
            p.message
        );

        // 2. Full-token span expansion on a point span inside `$amount`.
        let src = "query Pay(amount: Int) {\n  return $amount\n}\n";
        let span = grapheme_compiler::SourceSpan::point(2, 10); // points at `$`
        let range = diagnostics::token_range_for_span(src, Some(span), full_document_range(src));
        assert_eq!(range.start, Position::new(1, 9));
        assert_eq!(range.end, Position::new(1, 16)); // full `$amount`

        // 3. Missing stdlib import diagnostic produces a preferred Quick Fix inserting `import http from "grapheme/http"`.
        let missing_import_src = "query Fetch {\n  http.get(url: \"https://example.com\")\n}\n";
        let synth_missing = grapheme_compiler::Diagnostic {
            severity: "error".to_string(),
            kind: "type".to_string(),
            message: "module 'http' is not imported".to_string(),
            span: Some(grapheme_compiler::SourceSpan::point(2, 3)),
        };
        let missing_diag = diagnostics::format_compiler_diagnostic(
            missing_import_src,
            &synth_missing,
            full_document_range(missing_import_src),
        );
        assert!(
            missing_diag
                .message
                .contains("import http from \"grapheme/http\""),
            "expected help hint in missing-import diagnostic: {}",
            missing_diag.message
        );
        let actions = diagnostics::build_code_actions(
            &uri,
            missing_import_src,
            missing_diag.range,
            &[missing_diag],
        );
        assert!(
            actions.iter().any(|a| match a {
                CodeActionOrCommand::CodeAction(ca) =>
                    ca.title.contains("Import `http`") && ca.kind == Some(CodeActionKind::QUICKFIX),
                _ => false,
            }),
            "expected missing-import quick fix, got: {actions:?}"
        );

        // 4. Unknown op typo produces Levenshtein suggestion + typo Quick Fix.
        let typo_src = "import http from \"grapheme/http\"\nquery Fetch {\n  http.gett(url: \"https://example.com\")\n}\n";
        let typo_diags = diagnostics_for_source(
            typo_src,
            None,
            grapheme_compiler::CapabilityCatalog::empty(),
        );
        assert!(!typo_diags.is_empty());
        assert!(
            typo_diags[0].message.contains("http.get"),
            "expected fuzzy suggestion for http.gett: {}",
            typo_diags[0].message
        );
        let typo_actions =
            diagnostics::build_code_actions(&uri, typo_src, typo_diags[0].range, &typo_diags);
        assert!(
            typo_actions.iter().any(|a| match a {
                CodeActionOrCommand::CodeAction(ca) => ca.title.contains("Replace with"),
                _ => false,
            }),
            "expected typo replacement quick fix: {typo_actions:?}"
        );

        // 5. Cursor on a `query` declaration offers proof & test generation refactors.
        let ok_src = "query Clamp(n: Int) {\n  return n\n}\n";
        let refactor_actions = diagnostics::build_code_actions(
            &uri,
            ok_src,
            Range::new(Position::new(0, 6), Position::new(0, 6)),
            &[],
        );
        assert!(
            refactor_actions.iter().any(|a| match a {
                CodeActionOrCommand::CodeAction(ca) =>
                    ca.title.contains("proof ClampSafety on Clamp")
                        && ca.kind == Some(CodeActionKind::REFACTOR),
                _ => false,
            }),
            "expected proof refactor action: {refactor_actions:?}"
        );
        assert!(
            refactor_actions.iter().any(|a| match a {
                CodeActionOrCommand::CodeAction(ca) =>
                    ca.title.contains("test ClampWorks on Clamp")
                        && ca.kind == Some(CodeActionKind::REFACTOR),
                _ => false,
            }),
            "expected test refactor action: {refactor_actions:?}"
        );
    }

    #[test]
    fn context_aware_completions_respect_cursor_scope() {
        let uri = Url::parse("file:///tmp/ctx_complete.gr").unwrap();
        let empty_caps = grapheme_compiler::CapabilityCatalog::empty();
        let empty_docs = HashMap::new();

        // 1. Top-level: declaration snippets only, NOT flooded with stdlib ops like `http.get`.
        let top_src = "\n";
        let top_items = completion::context_aware_completions(
            top_src,
            &uri,
            Position::new(0, 0),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        let top_labels: Vec<&str> = top_items.iter().map(|i| i.label.as_str()).collect();
        assert!(top_labels.contains(&"query"), "{top_labels:?}");
        assert!(top_labels.contains(&"proof"), "{top_labels:?}");
        assert!(top_labels.contains(&"test"), "{top_labels:?}");
        assert!(
            !top_labels.contains(&"http.get"),
            "top-level should not be flooded with stdlib ops: {top_labels:?}"
        );

        // 2. Import path: suggests built-in grapheme/* modules.
        let imp_src = "import http from \"grapheme/ht\"\n";
        let imp_items = completion::context_aware_completions(
            imp_src,
            &uri,
            Position::new(0, imp_src.find("ht\"").unwrap() as u32 + 2),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        assert!(
            imp_items.iter().any(|i| i.label == "grapheme/http"),
            "expected grapheme/http import completion: {imp_items:?}"
        );

        // 3. Proof body & `old.<field>`: resolves store fields & params through target mutation.
        let proof_src = r#"state Wallet {
    balance: Int = 0
}

mutation Deposit(amount: Int) on Wallet {
    apply { balance: $balance + amount }
}

proof DepositSafe on Deposit {
    
    ensures balance == old.
}
"#;
        let proof_body_items = completion::context_aware_completions(
            proof_src,
            &uri,
            Position::new(9, 4),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        let proof_labels: Vec<&str> = proof_body_items.iter().map(|i| i.label.as_str()).collect();
        assert!(proof_labels.contains(&"pure"), "{proof_labels:?}");
        assert!(proof_labels.contains(&"ensures"), "{proof_labels:?}");
        assert!(proof_labels.contains(&"old(...)"), "{proof_labels:?}");
        assert!(proof_labels.contains(&"balance"), "{proof_labels:?}");
        assert!(proof_labels.contains(&"amount"), "{proof_labels:?}");
        assert!(
            !proof_labels.contains(&"http.get"),
            "proof body should not include http.get: {proof_labels:?}"
        );

        let old_line = proof_src.lines().position(|l| l.contains("old.")).unwrap() as u32;
        let old_col = proof_src.lines().nth(old_line as usize).unwrap().len() as u32;
        let old_items = completion::context_aware_completions(
            proof_src,
            &uri,
            Position::new(old_line, old_col),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        assert!(
            old_items.iter().any(|i| i.label == "balance"),
            "expected old.balance completion: {old_items:?}"
        );

        // 4. Test body: offers test DSL keywords + store mutations.
        let test_src = "state Wallet {\n  balance: Int = 0\n}\nmutation Deposit(amount: Int) on Wallet {\n  apply { balance: $balance + amount }\n}\ntest WalletCheck on Wallet {\n  \n}\n";
        let test_items = completion::context_aware_completions(
            test_src,
            &uri,
            Position::new(7, 2),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        let test_labels: Vec<&str> = test_items.iter().map(|i| i.label.as_str()).collect();
        assert!(test_labels.contains(&"fuzz"), "{test_labels:?}");
        assert!(test_labels.contains(&"forall"), "{test_labels:?}");
        assert!(test_labels.contains(&"Deposit"), "{test_labels:?}");

        // 5. Named-arg completion: filters already-used args.
        let arg_src = "import http from \"grapheme/http\"\nquery Run {\n  http.get(url: \"https://example.com\", )\n}\n";
        let arg_col = arg_src.lines().nth(2).unwrap().find(", )").unwrap() as u32 + 2;
        let arg_items = completion::context_aware_completions(
            arg_src,
            &uri,
            Position::new(2, arg_col),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        let arg_labels: Vec<&str> = arg_items.iter().map(|i| i.label.as_str()).collect();
        assert!(arg_labels.contains(&"params:"), "{arg_labels:?}");
        assert!(arg_labels.contains(&"headers:"), "{arg_labels:?}");
        assert!(
            !arg_labels.contains(&"url:"),
            "already-used `url:` should be omitted: {arg_labels:?}"
        );

        // 6. Transition target: offers enum variants.
        let sm_src =
            "enum OrderStatus { Open, Closed }\nmutation Close on Order {\n  transition -> \n}\n";
        let tr_items = completion::context_aware_completions(
            sm_src,
            &uri,
            Position::new(2, 16),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        let tr_labels: Vec<&str> = tr_items.iter().map(|i| i.label.as_str()).collect();
        assert!(tr_labels.contains(&"Open"), "{tr_labels:?}");
        assert!(tr_labels.contains(&"Closed"), "{tr_labels:?}");

        // 7. View & Style blocks.
        let ui_src =
            "state Counter { count: Int = 0 }\nview App on Counter {\n  \n}\nstyle Card {\n  \n}\n";
        let view_items = completion::context_aware_completions(
            ui_src,
            &uri,
            Position::new(2, 2),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        assert!(view_items.iter().any(|i| i.label == "Column"));
        assert!(view_items.iter().any(|i| i.label == "$count"));

        let style_items = completion::context_aware_completions(
            ui_src,
            &uri,
            Position::new(5, 2),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        assert!(style_items.iter().any(|i| i.label == "padding"));
        assert!(style_items.iter().any(|i| i.label == "below"));
    }

    #[test]
    fn semantic_tokens_are_monotonic_and_handle_urls_and_interpolations() {
        let src = r#"import http from "grapheme/http"
enum Status { Open, Closed }
@pure
query Fetch(user: String) {
  let url = "https://example.com/users/{$user}" // trailing comment
  let gap = 1.5rem
  http.get(url: url)
  |> core.echo(message: Status)
}
"#;
        let tokens = semantic_tokens::build_tokens(src);
        assert!(!tokens.is_empty());

        // Decode deltas and verify strict monotonicity with zero overlaps.
        let mut cur_line = 0u32;
        let mut cur_col = 0u32;
        let mut prev_end: Option<(u32, u32)> = None;
        let mut decoded = Vec::new();
        for tok in &tokens {
            if tok.delta_line > 0 {
                cur_line += tok.delta_line;
                cur_col = tok.delta_start;
            } else {
                cur_col += tok.delta_start;
            }
            if let Some((pl, pe)) = prev_end {
                assert!(
                    cur_line > pl || cur_col >= pe,
                    "overlapping or out-of-order token at ({cur_line}, {cur_col}) after ({pl}, {pe})"
                );
            }
            prev_end = Some((cur_line, cur_col + tok.length));
            decoded.push((cur_line, cur_col, tok.length, tok.token_type));
        }

        let legend = semantic_tokens::legend();
        let idx_of = |ty: SemanticTokenType| -> u32 {
            legend
                .token_types
                .iter()
                .position(|t| *t == ty)
                .expect("token type in legend") as u32
        };
        let str_ty = idx_of(SemanticTokenType::STRING);
        let var_ty = idx_of(SemanticTokenType::VARIABLE);
        let comment_ty = idx_of(SemanticTokenType::COMMENT);
        let enum_ty = idx_of(SemanticTokenType::ENUM);
        let member_ty = idx_of(SemanticTokenType::ENUM_MEMBER);
        let decorator_ty = idx_of(SemanticTokenType::DECORATOR);
        let number_ty = idx_of(SemanticTokenType::NUMBER);

        // Line 4 (`let url = "https://example.com/users/{$user}" // trailing comment`):
        // URL `//` must stay STRING (not COMMENT), `{$user}` must be VARIABLE, and real trailing `//` must be COMMENT.
        let line4: Vec<_> = decoded.iter().filter(|t| t.0 == 4).collect();
        assert!(
            line4.iter().any(|t| t.3 == str_ty && t.2 >= 25),
            "expected https:// URL chunk as STRING on line 4: {line4:?}"
        );
        assert!(
            line4.iter().any(|t| t.3 == var_ty),
            "expected {{$user}} interpolation as VARIABLE on line 4: {line4:?}"
        );
        let url_end = src.lines().nth(4).unwrap().find("// trailing").unwrap() as u32;
        assert!(
            line4.iter().any(|t| t.3 == comment_ty && t.1 == url_end),
            "expected COMMENT only at real trailing // ({url_end}): {line4:?}"
        );

        // Line 1: enum Status { Open, Closed }
        let line1: Vec<_> = decoded.iter().filter(|t| t.0 == 1).collect();
        assert!(line1.iter().any(|t| t.3 == enum_ty), "{line1:?}");
        assert!(
            line1.iter().filter(|t| t.3 == member_ty).count() >= 2,
            "{line1:?}"
        );

        // Line 2: @pure decorator
        assert!(decoded.iter().any(|t| t.0 == 2 && t.3 == decorator_ty));

        // Line 5: fluid length 1.5rem as NUMBER
        assert!(
            decoded
                .iter()
                .any(|t| t.0 == 5 && t.3 == number_ty && t.2 == 6)
        );
    }

    #[test]
    fn hover_signature_help_and_cross_file_goto_definition() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("grapheme_lsp_nav_{nanos}"));
        fs::create_dir_all(&tmp).unwrap();
        let helper_path = tmp.join("helper.gr");
        let main_path = tmp.join("main.gr");
        let helper_src = "state Wallet {\n  balance: Int = 0\n}\nquery Add(a: Int, b: Int) {\n  return a + b\n}\n";
        let main_src = "import h from \"./helper.gr\"\nimport { Add } from \"./helper.gr\"\nstate LocalStore {\n  count: Int = 0\n}\nmutation Bump on LocalStore {\n  apply { count: $count + 1 }\n}\nquery Main {\n  let x = h.Add(a: 1, )\n  let y = Add(a: 1, b: 2)\n  return x + y\n}\nproof LocalSafe on LocalStore {\n  invariant count >= 0\n}\n";
        fs::write(&helper_path, helper_src).unwrap();
        fs::write(&main_path, main_src).unwrap();

        let helper_uri = Url::from_file_path(fs::canonicalize(&helper_path).unwrap()).unwrap();
        let main_uri = Url::from_file_path(fs::canonicalize(&main_path).unwrap()).unwrap();
        let mut docs = HashMap::new();
        docs.insert(helper_uri.clone(), helper_src.to_string());
        docs.insert(main_uri.clone(), main_src.to_string());
        let empty_caps = grapheme_compiler::CapabilityCatalog::empty();

        // 1. Cross-file goto_definition on `h.Add` -> helper.gr line 3.
        let call_line = main_src.lines().position(|l| l.contains("h.Add")).unwrap() as u32;
        let add_col = main_src
            .lines()
            .nth(call_line as usize)
            .unwrap()
            .find("Add")
            .unwrap() as u32;
        let goto_ns = goto_definition_in_docs(
            &main_uri,
            Position::new(call_line, add_col),
            &docs,
            std::slice::from_ref(&tmp),
        )
        .expect("goto h.Add");
        let GotoDefinitionResponse::Scalar(loc) = goto_ns else {
            panic!("expected scalar location");
        };
        assert_eq!(loc.uri, helper_uri);
        assert_eq!(loc.range.start.line, 3);

        // 2. Cross-file goto_definition on named import `Add` -> helper.gr line 3.
        let named_line = main_src
            .lines()
            .position(|l| l.contains("let y = Add"))
            .unwrap() as u32;
        let named_col = main_src
            .lines()
            .nth(named_line as usize)
            .unwrap()
            .find("Add")
            .unwrap() as u32;
        let goto_named = goto_definition_in_docs(
            &main_uri,
            Position::new(named_line, named_col),
            &docs,
            std::slice::from_ref(&tmp),
        )
        .expect("goto Add");
        let GotoDefinitionResponse::Scalar(loc2) = goto_named else {
            panic!("expected scalar location");
        };
        assert_eq!(loc2.uri, helper_uri);
        assert_eq!(loc2.range.start.line, 3);

        // 3. Hover on local `state LocalStore`, store field `$count`, and proof keyword `invariant`.
        let store_hover = hover_for_source(
            main_src,
            &main_uri,
            Position::new(2, 8),
            &docs,
            std::slice::from_ref(&tmp),
            &empty_caps,
        )
        .expect("hover LocalStore");
        let HoverContents::Markup(m) = store_hover.contents else {
            panic!("expected markup");
        };
        assert!(m.value.contains("count: Int"), "{}", m.value);

        let inv_line = main_src
            .lines()
            .position(|l| l.contains("invariant "))
            .unwrap() as u32;
        let inv_hover = hover_for_source(
            main_src,
            &main_uri,
            Position::new(inv_line, 4),
            &docs,
            std::slice::from_ref(&tmp),
            &empty_caps,
        )
        .expect("hover invariant");
        let HoverContents::Markup(m_inv) = inv_hover.contents else {
            panic!("expected markup");
        };
        assert!(m_inv.value.contains("invariant"), "{}", m_inv.value);

        // 4. Signature help on imported `h.Add(a: 1, )` shows named params & active_parameter == 1.
        let sig_col = main_src
            .lines()
            .nth(call_line as usize)
            .unwrap()
            .find(", )")
            .unwrap() as u32
            + 2;
        let sig_help = signature_help_for_source(
            main_src,
            &main_uri,
            Position::new(call_line, sig_col),
            &docs,
            std::slice::from_ref(&tmp),
            &empty_caps,
        )
        .expect("signature help for h.Add");
        assert_eq!(sig_help.active_parameter, Some(1));
        assert_eq!(sig_help.signatures[0].parameters.as_ref().unwrap().len(), 2);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn typed_op_return_shapes_and_pipeline_mismatch_diagnostics() {
        assert_eq!(
            signature_return_shape(find_op_spec("core", "map").unwrap()),
            "Array"
        );
        assert_eq!(
            signature_return_shape(find_op_spec("core", "flat_map").unwrap()),
            "Array"
        );
        assert_eq!(
            signature_return_shape(find_op_spec("core", "split").unwrap()),
            "Array<string>"
        );
        assert_eq!(
            signature_return_shape(find_op_spec("core", "add").unwrap()),
            "Number"
        );
        let http_shape = signature_return_shape(find_op_spec("http", "get").unwrap());
        assert!(
            http_shape.contains("status: number")
                && http_shape.contains("body: string")
                && http_shape.contains("json: any"),
            "expected structured http.get return fields, got: {http_shape}"
        );

        let bad_src = r#"import core from "grapheme/core"
import json from "grapheme/json"

query BadPipeline {
  core.value(value: [["1", "{\"ok\":true}"]])
  |> core.map(field: "1")
  |> json.parse()
}
"#;
        let diags =
            diagnostics_for_source(bad_src, None, grapheme_compiler::CapabilityCatalog::empty());
        assert_eq!(diags.len(), 1, "expected 1 compile diagnostic: {diags:?}");
        assert!(
            diags[0].message.contains("core.map(op: \"json.parse\")"),
            "expected actionable core.map(op:) hint in LSP diagnostic: {}",
            diags[0].message
        );
    }

    #[test]
    fn database_tables_and_columns_have_tokens_hover_and_completions() {
        let src = r#"
struct Patient {
    id: Id<Patient>
    name: String
}
database Billing {
    patients: Table<Patient> key id
}
query Names() on Billing -> [String] {
    from patient in patients
    select patient.name
}
"#;
        let tokens = semantic_tokens::build_tokens(src);
        assert!(!tokens.is_empty());

        let uri = Url::parse("file:///billing.gr").unwrap();
        let empty_docs = HashMap::new();
        let empty_caps = grapheme_compiler::CapabilityCatalog::default();
        let db_line = src
            .lines()
            .position(|l| l.contains("database Billing"))
            .unwrap() as u32;
        let hover = hover_for_source(
            src,
            &uri,
            Position::new(db_line, 12),
            &empty_docs,
            &[],
            &empty_caps,
        )
        .expect("hover database");
        let HoverContents::Markup(m) = hover.contents else {
            panic!("expected markup");
        };
        assert!(m.value.contains("patients"), "{}", m.value);

        let from_line = src
            .lines()
            .position(|l| l.contains("from patient"))
            .unwrap() as u32;
        let items = completion::context_aware_completions(
            src,
            &uri,
            Position::new(from_line, 22),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        assert!(
            items.iter().any(|i| i.label == "patients"),
            "expected table completion, got {:?}",
            items.iter().map(|i| i.label.clone()).collect::<Vec<_>>()
        );

        let select_line = src
            .lines()
            .position(|l| l.contains("select patient.name"))
            .unwrap() as u32;
        let col = src
            .lines()
            .nth(select_line as usize)
            .unwrap()
            .find("patient.")
            .unwrap() as u32
            + "patient.".len() as u32;
        let member_items = completion::context_aware_completions(
            src,
            &uri,
            Position::new(select_line, col),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        assert!(
            member_items.iter().any(|i| i.label == "name"),
            "expected column completion, got {:?}",
            member_items
                .iter()
                .map(|i| i.label.clone())
                .collect::<Vec<_>>()
        );
    }

    fn hover_markdown(hover: Hover) -> String {
        match hover.contents {
            HoverContents::Markup(m) => m.value,
            HoverContents::Scalar(MarkedString::String(s)) => s,
            HoverContents::Scalar(MarkedString::LanguageString(s)) => s.value,
            HoverContents::Array(items) => items
                .into_iter()
                .map(|item| match item {
                    MarkedString::String(s) => s,
                    MarkedString::LanguageString(s) => s.value,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    fn completion_labels(items: &[CompletionItem]) -> Vec<String> {
        items.iter().map(|i| i.label.clone()).collect()
    }

    #[test]
    fn stdlib_import_path_completion_lists_embedded_modules() {
        let uri = Url::parse("file:///tmp/std_complete.gr").unwrap();
        let empty_caps = grapheme_compiler::CapabilityCatalog::empty();
        let empty_docs = HashMap::new();

        for (src, needle) in [
            ("import strings from \"std\"\n", "std"),
            ("import strings from \"std::\"\n", "std::"),
            ("import strings from \"std::st\"\n", "std::st"),
        ] {
            let col = src.find(needle).unwrap() as u32 + needle.len() as u32;
            let items = completion::context_aware_completions(
                src,
                &uri,
                Position::new(0, col),
                &empty_docs,
                &[],
                None,
                &empty_caps,
            );
            let labels = completion_labels(&items);
            assert!(
                labels.iter().any(|l| l == "std::strings"),
                "expected std::strings for prefix {needle:?}, got {labels:?}"
            );
            if needle != "std::st" {
                assert!(
                    labels.iter().any(|l| l == "std::json"),
                    "expected std::json for prefix {needle:?}, got {labels:?}"
                );
            }
            assert_eq!(
                labels.iter().filter(|l| l.starts_with("std::")).count(),
                if needle == "std::st" { 1 } else { 12 },
                "unexpected std:: completion set for {needle:?}: {labels:?}"
            );
        }
    }

    #[test]
    fn stdlib_import_path_completion_replaces_typed_prefix() {
        let uri = Url::parse("file:///tmp/std_complete_edit.gr").unwrap();
        let empty_caps = grapheme_compiler::CapabilityCatalog::empty();
        let empty_docs = HashMap::new();

        for (src, needle) in [
            ("import strings from \"std::\"\n", "std::"),
            ("import strings from \"std::st\"\n", "std::st"),
        ] {
            let quote = src.find('"').expect("opening quote") as u32;
            let col = src.find(needle).unwrap() as u32 + needle.len() as u32;
            let items = completion::context_aware_completions(
                src,
                &uri,
                Position::new(0, col),
                &empty_docs,
                &[],
                None,
                &empty_caps,
            );
            let item = items
                .iter()
                .find(|i| i.label == "std::strings")
                .unwrap_or_else(|| panic!("missing std::strings for {needle:?}: {items:?}"));
            assert_eq!(item.filter_text.as_deref(), Some("std::strings"));
            let Some(CompletionTextEdit::Edit(edit)) = item.text_edit.as_ref() else {
                panic!(
                    "expected text_edit for {needle:?}, got {:?}",
                    item.text_edit
                );
            };
            assert_eq!(edit.new_text, "std::strings");
            assert_eq!(edit.range.start, Position::new(0, quote + 1));
            assert_eq!(edit.range.end, Position::new(0, col));
        }
    }

    #[test]
    fn stdlib_named_and_namespace_member_completions_include_signatures() {
        let uri = Url::parse("file:///tmp/std_members.gr").unwrap();
        let empty_caps = grapheme_compiler::CapabilityCatalog::empty();
        let empty_docs = HashMap::new();

        let named_src = "import {  } from \"std::strings\"\n";
        let named_col = named_src.find("{ ").unwrap() as u32 + 2;
        let named_items = completion::context_aware_completions(
            named_src,
            &uri,
            Position::new(0, named_col),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        let starts = named_items
            .iter()
            .find(|i| i.label == "StartsWith")
            .expect("StartsWith named completion");
        assert!(
            starts
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("StartsWith") && d.contains("prefix")),
            "expected StartsWith signature detail, got {:?}",
            starts.detail
        );

        let ns_src = "import strings from \"std::strings\"\nquery Main() -> Bool {\n    return strings.\n}\n";
        let ns_line = ns_src.lines().position(|l| l.contains("strings.")).unwrap() as u32;
        let ns_col = ns_src
            .lines()
            .nth(ns_line as usize)
            .unwrap()
            .find("strings.")
            .unwrap() as u32
            + "strings.".len() as u32;
        let ns_items = completion::context_aware_completions(
            ns_src,
            &uri,
            Position::new(ns_line, ns_col),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        let ns_starts = ns_items
            .iter()
            .find(|i| i.label == "StartsWith")
            .expect("strings.StartsWith completion");
        assert!(
            ns_starts
                .insert_text
                .as_deref()
                .is_some_and(|t| t.contains("s:") && t.contains("prefix:")),
            "expected named-parameter snippet, got {:?}",
            ns_starts.insert_text
        );

        let colon_src = "import strings from \"std::strings\"\nquery Main() -> Bool {\n    return strings::\n}\n";
        let colon_line = colon_src
            .lines()
            .position(|l| l.contains("strings::"))
            .unwrap() as u32;
        let colon_col = colon_src
            .lines()
            .nth(colon_line as usize)
            .unwrap()
            .find("strings::")
            .unwrap() as u32
            + "strings::".len() as u32;
        let colon_items = completion::context_aware_completions(
            colon_src,
            &uri,
            Position::new(colon_line, colon_col),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        assert!(
            colon_items.iter().any(|i| i.label == "StartsWith"),
            "expected strings::StartsWith completion, got {:?}",
            completion_labels(&colon_items)
        );

        let ident_src = "import { StartsWith } from \"std::strings\"\nquery Main() -> Bool {\n    return Sta\n}\n";
        let ident_line = ident_src
            .lines()
            .position(|l| l.contains("return Sta"))
            .unwrap() as u32;
        let ident_col = ident_src
            .lines()
            .nth(ident_line as usize)
            .unwrap()
            .find("Sta")
            .unwrap() as u32
            + 3;
        let ident_items = completion::context_aware_completions(
            ident_src,
            &uri,
            Position::new(ident_line, ident_col),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        assert!(
            ident_items.iter().any(|i| i.label == "StartsWith"),
            "expected named import identifier completion, got {:?}",
            completion_labels(&ident_items)
        );

        let arg_src = "import { StartsWith } from \"std::strings\"\nquery Main() -> Bool {\n    return StartsWith(\n}\n";
        let arg_line = arg_src
            .lines()
            .position(|l| l.contains("StartsWith("))
            .unwrap() as u32;
        let arg_col = arg_src
            .lines()
            .nth(arg_line as usize)
            .unwrap()
            .find("StartsWith(")
            .unwrap() as u32
            + "StartsWith(".len() as u32;
        let arg_items = completion::context_aware_completions(
            arg_src,
            &uri,
            Position::new(arg_line, arg_col),
            &empty_docs,
            &[],
            None,
            &empty_caps,
        );
        let arg_labels = completion_labels(&arg_items);
        assert!(
            arg_labels.iter().any(|l| l == "s:" || l == "s"),
            "expected named arg s:, got {arg_labels:?}"
        );
        assert!(
            arg_labels.iter().any(|l| l == "prefix:" || l == "prefix"),
            "expected named arg prefix:, got {arg_labels:?}"
        );
    }

    #[test]
    fn stdlib_hover_signature_help_and_goto_definition() {
        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let uri = Url::parse("file:///tmp/std_nav.gr").unwrap();
        let empty_caps = grapheme_compiler::CapabilityCatalog::empty();
        let src = r#"import { StartsWith } from "std::strings"
import json from "std::json"
import strings from "std::strings"
import { JsonValue } from "std::json"

query Main() -> Bool {
    let a = StartsWith(s: "grapheme", prefix: "graph")
    let b = strings.StartsWith(s: "grapheme", )
    let c = strings::EndsWith(s: "grapheme", suffix: "heme")
    return a && b && c
}
"#;
        let mut docs = HashMap::new();
        docs.insert(uri.clone(), src.to_string());
        let roots = vec![repo_root.clone()];

        let import_line = src.lines().next().unwrap();
        let import_col = import_line.find("std::strings").unwrap() as u32 + 2;
        let import_hover = hover_for_source(
            src,
            &uri,
            Position::new(0, import_col),
            &docs,
            &roots,
            &empty_caps,
        )
        .expect("hover std::strings path");
        let import_md = hover_markdown(import_hover);
        assert!(import_md.contains("std::strings"), "{import_md}");
        assert!(
            import_md.contains("string") || import_md.contains("StartsWith"),
            "{import_md}"
        );

        let named_line = src
            .lines()
            .position(|l| l.contains("let a = StartsWith"))
            .unwrap() as u32;
        let named_col = src
            .lines()
            .nth(named_line as usize)
            .unwrap()
            .find("StartsWith")
            .unwrap() as u32;
        let named_hover = hover_for_source(
            src,
            &uri,
            Position::new(named_line, named_col),
            &docs,
            &roots,
            &empty_caps,
        )
        .expect("hover named StartsWith");
        let named_md = hover_markdown(named_hover);
        assert!(named_md.contains("StartsWith"), "{named_md}");
        assert!(named_md.contains("prefix"), "{named_md}");

        let ns_line = src
            .lines()
            .position(|l| l.contains("strings.StartsWith"))
            .unwrap() as u32;
        let ns_col = src
            .lines()
            .nth(ns_line as usize)
            .unwrap()
            .find("StartsWith")
            .unwrap() as u32;
        let ns_hover = hover_for_source(
            src,
            &uri,
            Position::new(ns_line, ns_col),
            &docs,
            &roots,
            &empty_caps,
        )
        .expect("hover strings.StartsWith");
        assert!(hover_markdown(ns_hover).contains("StartsWith"));

        let colon_line = src
            .lines()
            .position(|l| l.contains("strings::EndsWith"))
            .unwrap() as u32;
        let colon_col = src
            .lines()
            .nth(colon_line as usize)
            .unwrap()
            .find("EndsWith")
            .unwrap() as u32;
        let colon_hover = hover_for_source(
            src,
            &uri,
            Position::new(colon_line, colon_col),
            &docs,
            &roots,
            &empty_caps,
        )
        .expect("hover strings::EndsWith");
        assert!(hover_markdown(colon_hover).contains("EndsWith"));

        let json_line = src
            .lines()
            .position(|l| l.contains("import { JsonValue }"))
            .unwrap() as u32;
        let json_col = src
            .lines()
            .nth(json_line as usize)
            .unwrap()
            .find("JsonValue")
            .unwrap() as u32;
        let json_hover = hover_for_source(
            src,
            &uri,
            Position::new(json_line, json_col),
            &docs,
            &roots,
            &empty_caps,
        )
        .expect("hover JsonValue");
        let json_md = hover_markdown(json_hover);
        assert!(json_md.contains("JsonValue"), "{json_md}");
        assert!(
            json_md.contains("Null") || json_md.contains("enum"),
            "{json_md}"
        );

        let named_sig_col = src
            .lines()
            .nth(named_line as usize)
            .unwrap()
            .find("prefix:")
            .unwrap() as u32;
        let named_sig = signature_help_for_source(
            src,
            &uri,
            Position::new(named_line, named_sig_col),
            &docs,
            &roots,
            &empty_caps,
        )
        .expect("signature help named StartsWith");
        assert!(
            named_sig.signatures[0].label.contains("prefix"),
            "{}",
            named_sig.signatures[0].label
        );

        let ns_sig_col = src
            .lines()
            .nth(ns_line as usize)
            .unwrap()
            .find(", )")
            .unwrap() as u32
            + 2;
        let ns_sig = signature_help_for_source(
            src,
            &uri,
            Position::new(ns_line, ns_sig_col),
            &docs,
            &roots,
            &empty_caps,
        )
        .expect("signature help strings.StartsWith");
        assert_eq!(ns_sig.active_parameter, Some(1));
        assert!(ns_sig.signatures[0].label.contains("StartsWith"));

        let goto_named =
            goto_definition_in_docs(&uri, Position::new(named_line, named_col), &docs, &roots)
                .expect("goto named StartsWith");
        let GotoDefinitionResponse::Scalar(named_loc) = goto_named else {
            panic!("expected scalar location");
        };
        let named_path = named_loc.uri.to_file_path().expect("workspace stdlib file");
        assert!(
            named_path.ends_with("stdlib/strings.gr"),
            "expected workspace stdlib/strings.gr, got {named_path:?}"
        );

        let goto_path = goto_definition_in_docs(&uri, Position::new(0, import_col), &docs, &roots)
            .expect("goto std::strings path");
        let GotoDefinitionResponse::Scalar(path_loc) = goto_path else {
            panic!("expected scalar location");
        };
        assert_eq!(path_loc.uri, named_loc.uri);

        // Without a workspace stdlib copy, navigation materializes a cached file:// URI.
        let goto_cached =
            goto_definition_in_docs(&uri, Position::new(named_line, named_col), &docs, &[])
                .expect("goto cached stdlib");
        let GotoDefinitionResponse::Scalar(cached_loc) = goto_cached else {
            panic!("expected scalar location");
        };
        assert_eq!(cached_loc.uri.scheme(), "file", "{}", cached_loc.uri);
        let cached_path = cached_loc
            .uri
            .to_file_path()
            .expect("cached stdlib file path");
        assert!(
            cached_path.ends_with("strings.gr"),
            "expected cached strings.gr, got {cached_path:?}"
        );
        assert!(
            cached_path.to_string_lossy().contains("grapheme-stdlib"),
            "expected grapheme-stdlib cache path, got {cached_path:?}"
        );
        let cached_src = fs::read_to_string(&cached_path).expect("read cached stdlib");
        assert!(
            cached_src.contains("query StartsWith"),
            "cached stdlib source should be the embedded strings module"
        );
    }

    #[test]
    fn stdlib_diagnostics_accept_valid_imports_and_suggest_unknown_modules() {
        let valid = r#"
import { StartsWith } from "std::strings"
import json from "std::json"

query Main() -> Bool {
    return StartsWith(s: "grapheme", prefix: "graph")
}
"#;
        let valid_diags =
            diagnostics_for_source(valid, None, grapheme_compiler::CapabilityCatalog::empty());
        assert!(
            valid_diags.is_empty(),
            "valid std:: imports should not produce diagnostics: {valid_diags:?}"
        );

        let invalid = r#"
import { Parse } from "std::nope"

query Main() -> Int {
    return 1
}
"#;
        let invalid_diags =
            diagnostics_for_source(invalid, None, grapheme_compiler::CapabilityCatalog::empty());
        assert!(
            !invalid_diags.is_empty(),
            "std::nope should produce a diagnostic"
        );
        let message = &invalid_diags[0].message;
        assert!(
            message.contains("std::nope") || message.contains("unknown stdlib"),
            "{message}"
        );
        assert!(
            message.contains("did you mean") || message.contains("known library modules"),
            "expected a helpful stdlib suggestion, got {message}"
        );

        let typo = r#"
import strings from "std::string"

query Main() -> Int {
    return 1
}
"#;
        let typo_diags =
            diagnostics_for_source(typo, None, grapheme_compiler::CapabilityCatalog::empty());
        assert!(!typo_diags.is_empty(), "std::string should fail");
        assert!(
            typo_diags[0].message.contains("std::strings"),
            "expected did-you-mean std::strings, got {}",
            typo_diags[0].message
        );
    }

    #[test]
    fn stdlib_imports_are_not_shadowed_by_local_files() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("grapheme_lsp_std_shadow_{nanos}"));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(
            tmp.join("strings.gr"),
            "query StartsWith(s: String, prefix: String) -> Bool { return false }\nquery LocalOnly() -> Int { return 1 }\n",
        )
        .unwrap();
        let main_path = tmp.join("main.gr");
        let main_src = "import { StartsWith } from \"std::strings\"\nquery Main() -> Bool {\n    return StartsWith(s: \"grapheme\", prefix: \"graph\")\n}\n";
        fs::write(&main_path, main_src).unwrap();
        let uri = Url::from_file_path(&main_path).unwrap();
        let source = read_imported_file_text(&uri, "std::strings").expect("embedded strings");
        assert!(source.contains("query StartsWith"));
        assert!(
            !source.contains("LocalOnly"),
            "std::strings must not resolve to a local strings.gr"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    const RFC0021_SYNTAX_GR: &str = r#"
syntax api on Store {
    header at <base_path: String>?

    clause use <middleware: Call>
    clause expose <op: Query | Mutation> as <method: get | post | put | patch | delete> <path: String> block Route
    clause group <prefix: String> block Group
    clause errors <err: Error | Enum> block ErrorMap

    verify with check_api
}

block Group {
    clause use <middleware: Call>
    clause expose <op: Query | Mutation> as <method: get | post | put | patch | delete> <path: String> block Route
    clause group <prefix: String> block Group
}

block Route {
    clause access <level: public | authenticated | internal>
    clause require <guard: Call>
    clause bind <param: Param(op)> : <source: path.<Ident> | query.<Ident> | header.<Ident> | cookie.<Ident> | body>
    clause respond <status: Int(100..=599)>
    at_most_one access
    at_most_one respond
}

block ErrorMap {
    map <variant: Variant(err)> => <status: Int(400..=599)>
    exhaustive
}

syntax mcp on Store | Database {
    prop description: String?
    prop version: String?
    clause expose <op: Query | Mutation> as <role: tool | resource | prompt> <name: String>
    unique (role, name)
}
"#;

    const RFC0021_BILLING_SOURCE: &str = r#"enum ClaimError {
    NotFound,
    Validation,
}

struct ClaimInput {
    amount: Int
}

state Billing {
    count: Int = 0
}

query Health() on Billing -> String {
    return "ok"
}

query GetClaim(id: String, region: String) on Billing -> String {
    return id
}

mutation CreateClaim(input: ClaimInput) on Billing -> Int {
    return input.amount
}

api BillingApi on Billing at "/v1" {
    use RequestId
    use Cors(origins: ["https://app.example.com"])

    expose Health as get "/health" {
        access public
    }

    group "/claims" {
        expose GetClaim as get "/{id}" {
            require Auth("billing:read")
            bind id: path.id
            bind region: query.region
        }

        expose CreateClaim as post "/" {
            require Auth("billing:write")
            bind input: body
            respond 201
        }
    }

    errors ClaimError {
        NotFound => 404
        Validation => 422
    }
}
"#;

    fn decode_semantic_tokens(
        text: &str,
        tokens: &[SemanticToken],
    ) -> Vec<(u32, u32, String, u32, u32)> {
        let lines: Vec<&str> = text.lines().collect();
        let mut line = 0u32;
        let mut col = 0u32;
        let mut out = Vec::new();
        for tok in tokens {
            if tok.delta_line > 0 {
                line += tok.delta_line;
                col = tok.delta_start;
            } else {
                col += tok.delta_start;
            }
            let slice = lines
                .get(line as usize)
                .and_then(|l| l.get(col as usize..(col + tok.length) as usize))
                .unwrap_or("")
                .to_string();
            out.push((line, col, slice, tok.token_type, tok.token_modifiers_bitset));
        }
        out
    }

    #[test]
    fn syntax_schema_live_precheck_diagnostics_report_errors_and_warnings() {
        let ok_diags = syntax_ext::diagnostics_for_syntax_schema(RFC0021_SYNTAX_GR);
        let ok_errors: Vec<_> = ok_diags
            .iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .collect();
        assert!(
            ok_errors.is_empty(),
            "valid syntax.gr should have no errors: {ok_diags:?}"
        );

        let bad_schema = r#"
syntax query on Store {
    clause expose <op: Query>
}

syntax wide on Store {
    clause run <op: any Query>
}
"#;
        let diags = syntax_ext::diagnostics_for_syntax_schema(bad_schema);
        let syn001 = diags
            .iter()
            .find(|d| d.code == Some(NumberOrString::String("SYN001".to_string())))
            .expect("expected SYN001 diagnostic for colliding head keyword `query`");
        assert_eq!(syn001.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(syn001.range.start.line, 1);

        let synw01 = diags
            .iter()
            .find(|d| d.code == Some(NumberOrString::String("SYNW01".to_string())))
            .expect("expected SYNW01 warning for broad target/any scope");
        assert_eq!(synw01.severity, Some(DiagnosticSeverity::WARNING));
    }

    #[test]
    fn syntax_extension_diagnostics_validate_valid_and_invalid_usage() {
        let catalog = grapheme_compiler::SyntaxCatalog::compile_source(RFC0021_SYNTAX_GR)
            .expect("compile syntax.gr")
            .catalog;

        let valid_diags = diagnostics_for_source_at_with_syntax(
            RFC0021_BILLING_SOURCE,
            None,
            &HashMap::new(),
            &[],
            None,
            grapheme_compiler::CapabilityCatalog::empty(),
            catalog.clone(),
        );
        let valid_errors: Vec<_> = valid_diags
            .iter()
            .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
            .collect();
        assert!(
            valid_errors.is_empty(),
            "valid api BillingApi should produce zero errors: {valid_errors:?}"
        );

        // 1. Typo in prefixed enum (`pth.id` instead of `path.id`)
        let bad_prefix = RFC0021_BILLING_SOURCE.replace("bind id: path.id", "bind id: pth.id");
        let diags = diagnostics_for_source_at_with_syntax(
            &bad_prefix,
            None,
            &HashMap::new(),
            &[],
            None,
            grapheme_compiler::CapabilityCatalog::empty(),
            catalog.clone(),
        );
        assert!(
            diags
                .iter()
                .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
            "expected error for invalid prefix `pth.id`: {diags:?}"
        );

        // 2. Unknown parameter in `bind nope: path.id`
        let bad_param = RFC0021_BILLING_SOURCE.replace("bind id: path.id", "bind nope: path.id");
        let diags = diagnostics_for_source_at_with_syntax(
            &bad_param,
            None,
            &HashMap::new(),
            &[],
            None,
            grapheme_compiler::CapabilityCatalog::empty(),
            catalog.clone(),
        );
        assert!(
            diags.iter().any(|d| d.message.contains("nope")),
            "expected unknown parameter error for `nope`: {diags:?}"
        );

        // 3. Out-of-range integer `respond 999`
        let bad_status = RFC0021_BILLING_SOURCE.replace("respond 201", "respond 999");
        let diags = diagnostics_for_source_at_with_syntax(
            &bad_status,
            None,
            &HashMap::new(),
            &[],
            None,
            grapheme_compiler::CapabilityCatalog::empty(),
            catalog,
        );
        assert!(
            diags
                .iter()
                .any(|d| d.message.contains("999") || d.message.contains("100..=599")),
            "expected range error for `respond 999`: {diags:?}"
        );
    }

    #[test]
    fn syntax_extension_semantic_tokens_for_schema_and_user_source() {
        let catalog = grapheme_compiler::SyntaxCatalog::compile_source(RFC0021_SYNTAX_GR)
            .expect("compile syntax.gr")
            .catalog;

        // 1. syntax.gr schema tokens
        let schema_tokens =
            semantic_tokens::build_tokens_with_syntax(RFC0021_SYNTAX_GR, true, &catalog);
        let decoded_schema = decode_semantic_tokens(RFC0021_SYNTAX_GR, &schema_tokens);
        assert!(
            decoded_schema
                .iter()
                .any(|(_, _, t, ty, _)| t == "syntax" && *ty == semantic_tokens::TOK_KEYWORD),
            "expected `syntax` as KEYWORD"
        );
        assert!(
            decoded_schema.iter().any(|(_, _, t, ty, mods)| t == "api"
                && *ty == semantic_tokens::TOK_TYPE
                && (*mods & semantic_tokens::MOD_DECLARATION) != 0),
            "expected `api` declaration in syntax.gr as TYPE+DECLARATION"
        );
        assert!(
            decoded_schema
                .iter()
                .any(|(_, _, t, ty, _)| t == "clause" && *ty == semantic_tokens::TOK_KEYWORD),
            "expected `clause` as KEYWORD"
        );
        assert!(
            decoded_schema
                .iter()
                .any(|(_, _, t, ty, _)| t == "Store" && *ty == semantic_tokens::TOK_TYPE),
            "expected `Store` as TYPE"
        );

        // 2. User .gr file with `api BillingApi on Billing at "/v1"`
        let src_tokens =
            semantic_tokens::build_tokens_with_syntax(RFC0021_BILLING_SOURCE, false, &catalog);
        let decoded = decode_semantic_tokens(RFC0021_BILLING_SOURCE, &src_tokens);

        let find_tok = |line_substr: &str, text: &str| {
            let line_idx = RFC0021_BILLING_SOURCE
                .lines()
                .position(|l| l.contains(line_substr))
                .unwrap_or_else(|| panic!("line containing {line_substr:?} not found"))
                as u32;
            decoded
                .iter()
                .filter(|(l, _, s, _, _)| *l == line_idx && s == text)
                .cloned()
                .collect::<Vec<_>>()
        };

        assert!(
            find_tok("api BillingApi", "api")
                .iter()
                .any(|(_, _, _, ty, _)| *ty == semantic_tokens::TOK_KEYWORD),
            "expected `api` head keyword"
        );
        assert!(
            find_tok("api BillingApi", "BillingApi")
                .iter()
                .any(|(_, _, _, ty, mods)| *ty == semantic_tokens::TOK_TYPE
                    && (*mods & semantic_tokens::MOD_DECLARATION) != 0),
            "expected `BillingApi` as TYPE+DECLARATION"
        );
        assert!(
            find_tok("api BillingApi", "Billing")
                .iter()
                .any(|(_, _, _, ty, _)| *ty == semantic_tokens::TOK_TYPE),
            "expected `Billing` target as TYPE"
        );
        assert!(
            find_tok("api BillingApi", "at")
                .iter()
                .any(|(_, _, _, ty, _)| *ty == semantic_tokens::TOK_KEYWORD),
            "expected header modifier `at` as KEYWORD"
        );
        assert!(
            find_tok("use Cors(", "Cors")
                .iter()
                .any(|(_, _, _, ty, _)| *ty == semantic_tokens::TOK_FUNCTION),
            "expected Call `Cors` as FUNCTION"
        );
        assert!(
            find_tok("expose GetClaim as get", "expose")
                .iter()
                .any(|(_, _, _, ty, _)| *ty == semantic_tokens::TOK_KEYWORD),
            "expected `expose` clause keyword as KEYWORD"
        );
        assert!(
            find_tok("expose GetClaim as get", "GetClaim")
                .iter()
                .any(|(_, _, _, ty, _)| *ty == semantic_tokens::TOK_FUNCTION),
            "expected `GetClaim` op ref as FUNCTION"
        );
        assert!(
            find_tok("expose GetClaim as get", "get")
                .iter()
                .any(|(_, _, _, ty, _)| *ty == semantic_tokens::TOK_KEYWORD),
            "expected enum value `get` as KEYWORD"
        );
        let bind_id_toks = find_tok("bind id: path.id", "id");
        assert!(
            bind_id_toks
                .iter()
                .any(|(_, _, _, ty, _)| *ty == semantic_tokens::TOK_PARAMETER),
            "expected first `id` in `bind id: path.id` as PARAMETER, got {bind_id_toks:?}"
        );
        assert!(
            bind_id_toks
                .iter()
                .any(|(_, _, _, ty, _)| *ty == semantic_tokens::TOK_PROPERTY),
            "expected second `id` in `bind id: path.id` as PROPERTY, got {bind_id_toks:?}"
        );
        assert!(
            find_tok("bind id: path.id", "path")
                .iter()
                .any(|(_, _, _, ty, _)| *ty == semantic_tokens::TOK_KEYWORD),
            "expected `path` prefix as KEYWORD"
        );
        assert!(
            find_tok("NotFound => 404", "NotFound")
                .iter()
                .any(|(_, _, _, ty, _)| *ty == semantic_tokens::TOK_ENUM_MEMBER),
            "expected `NotFound` variant as ENUM_MEMBER"
        );
    }

    #[test]
    fn syntax_extension_completions_cover_all_contexts() {
        let catalog = grapheme_compiler::SyntaxCatalog::compile_source(RFC0021_SYNTAX_GR)
            .expect("compile syntax.gr")
            .catalog;
        let uri = Url::parse("file:///tmp/billing.gr").unwrap();
        let empty_docs = HashMap::new();
        let caps = grapheme_compiler::CapabilityCatalog::empty();

        let labels_at = |src: &str, line: u32, col: u32| -> Vec<String> {
            completion::context_aware_completions_with_syntax(
                src,
                &uri,
                Position::new(line, col),
                &empty_docs,
                &[],
                None,
                &caps,
                &catalog,
                false,
            )
            .into_iter()
            .map(|c| c.label)
            .collect()
        };

        // 1. Top-level suggests `api` and `mcp`
        let top_src = "state Billing {\n    count: Int = 0\n}\n\n";
        let top = labels_at(top_src, 3, 0);
        assert!(top.iter().any(|l| l == "api"), "expected `api` in {top:?}");
        assert!(top.iter().any(|l| l == "mcp"), "expected `mcp` in {top:?}");

        // 2. After `api BillingApi on ` suggests `Billing`
        let on_src = "state Billing { count: Int = 0 }\napi BillingApi on ";
        let on_items = labels_at(on_src, 1, on_src.lines().nth(1).unwrap().len() as u32);
        assert!(
            on_items.iter().any(|l| l == "Billing"),
            "expected `Billing` target after `on `, got {on_items:?}"
        );

        // 3. Header modifier after `api BillingApi on Billing `
        let mod_src = "state Billing { count: Int = 0 }\napi BillingApi on Billing ";
        let mod_items = labels_at(mod_src, 1, mod_src.lines().nth(1).unwrap().len() as u32);
        assert!(
            mod_items.iter().any(|l| l == "at"),
            "expected `at` header modifier, got {mod_items:?}"
        );

        // 4. Inside `api BillingApi {` suggests `use`, `expose`, `group`, `errors`
        let block_src = "state Billing { count: Int = 0 }\napi BillingApi on Billing {\n    ";
        let block_items = labels_at(block_src, 2, 4);
        for kw in ["use", "expose", "group", "errors"] {
            assert!(
                block_items.iter().any(|l| l == kw),
                "expected `{kw}` inside api block, got {block_items:?}"
            );
        }

        // 5. After `expose GetClaim as ` suggests HTTP methods
        let method_src = "state Billing { count: Int = 0 }\nquery GetClaim(id: String) on Billing -> String { return id }\napi BillingApi on Billing {\n    expose GetClaim as ";
        let method_line = method_src.lines().nth(3).unwrap();
        let method_items = labels_at(method_src, 3, method_line.len() as u32);
        assert!(
            method_items.iter().any(|l| l == "get") && method_items.iter().any(|l| l == "post"),
            "expected HTTP methods after `as `, got {method_items:?}"
        );

        // 6. Inside `expose GetClaim as get "/{id}" {` suggests `access`, `require`, `bind`, `respond`
        let exp_src = "state Billing { count: Int = 0 }\nquery GetClaim(id: String, region: String) on Billing -> String { return id }\napi BillingApi on Billing {\n    expose GetClaim as get \"/{id}\" {\n        ";
        let exp_items = labels_at(exp_src, 4, 8);
        for kw in ["access", "require", "bind", "respond"] {
            assert!(
                exp_items.iter().any(|l| l == kw),
                "expected `{kw}` inside expose block, got {exp_items:?}"
            );
        }

        // 7. After `bind ` suggests unbound params (`region` left after `id` is already bound)
        let bind_param_src = "state Billing { count: Int = 0 }\nquery GetClaim(id: String, region: String) on Billing -> String { return id }\napi BillingApi on Billing {\n    expose GetClaim as get \"/{id}\" {\n        bind id: path.id\n        bind ";
        let bind_line = bind_param_src.lines().nth(5).unwrap();
        let bind_params = labels_at(bind_param_src, 5, bind_line.len() as u32);
        assert!(
            bind_params.iter().any(|l| l == "region"),
            "expected unbound param `region`, got {bind_params:?}"
        );
        assert!(
            !bind_params.iter().any(|l| l == "id"),
            "already-bound param `id` should be filtered out, got {bind_params:?}"
        );

        // 8. After `bind region: ` suggests prefix-typed enum union branches
        let bind_src_text = "state Billing { count: Int = 0 }\nquery GetClaim(id: String, region: String) on Billing -> String { return id }\napi BillingApi on Billing {\n    expose GetClaim as get \"/{id}\" {\n        bind region: ";
        let bind_src_line = bind_src_text.lines().nth(4).unwrap();
        let bind_sources = labels_at(bind_src_text, 4, bind_src_line.len() as u32);
        for branch in ["path.", "query.", "header.", "cookie.", "body"] {
            assert!(
                bind_sources.iter().any(|l| l == branch),
                "expected `{branch}` after `bind region: `, got {bind_sources:?}"
            );
        }

        // 9. Inside `errors ClaimError {` suggests unmapped variant `Validation` (not `NotFound`)
        let err_src = "enum ClaimError {\n    NotFound,\n    Validation,\n}\nstate Billing { count: Int = 0 }\napi BillingApi on Billing {\n    errors ClaimError {\n        NotFound => 404\n        ";
        let err_items = labels_at(err_src, 8, 8);
        assert!(
            err_items.iter().any(|l| l == "Validation"),
            "expected unmapped variant `Validation`, got {err_items:?}"
        );
        assert!(
            !err_items.iter().any(|l| l == "NotFound"),
            "already-mapped variant `NotFound` should be filtered out, got {err_items:?}"
        );

        // 10. Inside `syntax.gr` suggests schema keywords
        let schema_uri = Url::parse("file:///tmp/syntax.gr").unwrap();
        let schema_src = "syntax api on Store {\n    ";
        let schema_items: Vec<String> = completion::context_aware_completions_with_syntax(
            schema_src,
            &schema_uri,
            Position::new(1, 4),
            &empty_docs,
            &[],
            None,
            &caps,
            &catalog,
            true,
        )
        .into_iter()
        .map(|c| c.label)
        .collect();
        for kw in ["header", "clause", "prop", "verify with"] {
            assert!(
                schema_items.iter().any(|l| l == kw),
                "expected `{kw}` inside syntax.gr block, got {schema_items:?}"
            );
        }
    }

    #[test]
    fn syntax_extension_hover_goto_definition_and_rename() {
        let catalog = grapheme_compiler::SyntaxCatalog::compile_source(RFC0021_SYNTAX_GR)
            .expect("compile syntax.gr")
            .catalog;
        let uri = Url::parse("file:///tmp/billing.gr").unwrap();

        let pos_of = |line_substr: &str, token: &str| -> Position {
            let line_idx = RFC0021_BILLING_SOURCE
                .lines()
                .position(|l| l.contains(line_substr))
                .expect("line found");
            let line = RFC0021_BILLING_SOURCE.lines().nth(line_idx).unwrap();
            let col = line.find(token).expect("token found");
            Position::new(line_idx as u32, (col + 1) as u32)
        };

        // 1. Hover on `api`, `expose`, `id` (Param(op)), and `NotFound` (Variant(err))
        let api_hover = syntax_ext::hover_for_extension(
            RFC0021_BILLING_SOURCE,
            pos_of("api BillingApi", "api"),
            &catalog,
        )
        .expect("hover on `api`");
        assert!(api_hover.contains("syntax api on Store"), "got {api_hover}");

        let expose_hover = syntax_ext::hover_for_extension(
            RFC0021_BILLING_SOURCE,
            pos_of("expose GetClaim as get", "expose"),
            &catalog,
        )
        .expect("hover on `expose`");
        assert!(expose_hover.contains("expose"), "got {expose_hover}");

        let param_pos = pos_of("bind id: path.id", "id");
        let param_hover =
            syntax_ext::hover_for_extension(RFC0021_BILLING_SOURCE, param_pos, &catalog)
                .expect("hover on `id` in `bind id: path.id`");
        assert!(
            param_hover.contains("GetClaim") && param_hover.contains("String"),
            "expected op + param type in hover, got {param_hover}"
        );

        let variant_pos = pos_of("NotFound => 404", "NotFound");
        let variant_hover =
            syntax_ext::hover_for_extension(RFC0021_BILLING_SOURCE, variant_pos, &catalog)
                .expect("hover on `NotFound`");
        assert!(variant_hover.contains("ClaimError"), "got {variant_hover}");

        // 2. Go-to-definition on `id` (`Param(op)`) jumps to `query GetClaim(id: String, ...)`
        let get_claim_line = RFC0021_BILLING_SOURCE
            .lines()
            .position(|l| l.contains("query GetClaim("))
            .unwrap() as u32;
        let loc = syntax_ext::goto_definition_for_extension(
            &uri,
            RFC0021_BILLING_SOURCE,
            param_pos,
            &catalog,
        )
        .expect("goto-def on Param(op)");
        assert_eq!(loc.range.start.line, get_claim_line);

        // 3. Go-to-definition on `NotFound` (`Variant(err)`) jumps to `NotFound,` in `enum ClaimError`
        let not_found_decl_line = RFC0021_BILLING_SOURCE
            .lines()
            .position(|l| l.trim() == "NotFound,")
            .unwrap() as u32;
        let loc = syntax_ext::goto_definition_for_extension(
            &uri,
            RFC0021_BILLING_SOURCE,
            variant_pos,
            &catalog,
        )
        .expect("goto-def on Variant(err)");
        assert_eq!(loc.range.start.line, not_found_decl_line);

        // 4. Rename symbol occurrences find `GetClaim` both in `query GetClaim` and `api BillingApi`
        let get_claim_refs = symbol_occurrences(RFC0021_BILLING_SOURCE, "GetClaim");
        assert_eq!(
            get_claim_refs.len(),
            2,
            "expected GetClaim in both query and api extension: {get_claim_refs:?}"
        );
    }

    #[test]
    fn syntax_extension_hot_reload_uses_unsaved_syntax_gr_buffer() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("grapheme_lsp_syntax_hot_{nanos}"));
        fs::create_dir_all(&tmp).unwrap();
        let syntax_path = tmp.join("syntax.gr");
        let app_path = tmp.join("app.gr");

        // Disk only has `syntax api`
        fs::write(
            &syntax_path,
            "syntax api on Store {\n    clause expose <op: Query | Mutation>\n}\n",
        )
        .unwrap();
        fs::write(&app_path, "state Billing { count: Int = 0 }\n").unwrap();

        let root_uri = Url::from_file_path(&tmp).unwrap();
        let syntax_uri = Url::from_file_path(&syntax_path).unwrap();
        let app_uri = Url::from_file_path(&app_path).unwrap();

        // Without unsaved buffer, only `api` is loaded from disk
        let (_, _, disk_catalog, _) = load_mounted_catalogs_for_uri_with_docs(
            &app_uri,
            std::slice::from_ref(&root_uri),
            &HashMap::new(),
        );
        assert!(disk_catalog.syntax("api").is_some());
        assert!(disk_catalog.syntax("mcp").is_none());

        // With unsaved edit in `open_docs` adding `mcp`, `mcp` appears immediately
        let mut open_docs = HashMap::new();
        open_docs.insert(
            syntax_uri,
            "syntax api on Store {\n    clause expose <op: Query | Mutation>\n}\n\nsyntax mcp on Store {\n    clause expose <op: Query | Mutation> as <role: tool | resource> <name: String>\n}\n"
                .to_string(),
        );
        let (_, _, live_catalog, _) =
            load_mounted_catalogs_for_uri_with_docs(&app_uri, &[root_uri], &open_docs);
        assert!(live_catalog.syntax("api").is_some());
        assert!(
            live_catalog.syntax("mcp").is_some(),
            "unsaved syntax.gr edit should hot-reload into SyntaxCatalog"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    fn rfc0021_labels_at(
        src: &str,
        catalog: &grapheme_compiler::SyntaxCatalog,
        line: u32,
        col: u32,
    ) -> Vec<String> {
        let uri = Url::parse("file:///tmp/billing.gr").unwrap();
        completion::context_aware_completions_with_syntax(
            src,
            &uri,
            Position::new(line, col),
            &HashMap::new(),
            &[],
            None,
            &grapheme_compiler::CapabilityCatalog::empty(),
            catalog,
            false,
        )
        .into_iter()
        .map(|c| c.label)
        .collect()
    }

    #[test]
    fn syntax_extension_multibyte_utf8_does_not_panic_tokens_or_cursor() {
        let catalog = grapheme_compiler::SyntaxCatalog::compile_source(RFC0021_SYNTAX_GR)
            .expect("compile syntax.gr")
            .catalog;

        let user_src = "state Billing { count: Int = 0 }\napi BillingApi on Billing {\n    €\n    expose Health as get \"/health\" {\n        access public\n    }\n}\n";
        let tokens = semantic_tokens::build_tokens_with_syntax(user_src, false, &catalog);
        assert!(
            !tokens.is_empty(),
            "semantic tokens should survive multibyte chars in a .gr extension block"
        );

        let schema_src = "syntax api on Store {\n    clause expose <op: Query>\n    €\n}\n";
        let schema_tokens = semantic_tokens::build_tokens_with_syntax(schema_src, true, &catalog);
        let _ = schema_tokens;
        let schema_diags = syntax_ext::diagnostics_for_syntax_schema(schema_src);
        let _ = schema_diags;

        let euro_src = "state Billing { count: Int = 0 }\napi BillingApi on Billing {\n    // € \n";
        let euro_line = euro_src.lines().nth(2).unwrap();
        let euro_col = euro_line.encode_utf16().count() as u32;
        let euro_hover =
            syntax_ext::hover_for_extension(euro_src, Position::new(2, euro_col), &catalog);
        let _ = euro_hover;
        let euro_items = rfc0021_labels_at(euro_src, &catalog, 2, euro_col);
        assert!(
            euro_items.iter().any(|l| l == "expose"),
            "cursor after `€` should still complete inside the api block, got {euro_items:?}"
        );

        let emoji_src =
            "state Billing { count: Int = 0 }\napi BillingApi on Billing {\n    // 😀 \n";
        let emoji_line = emoji_src.lines().nth(2).unwrap();
        let emoji_col = emoji_line.encode_utf16().count() as u32;
        let emoji_items = rfc0021_labels_at(emoji_src, &catalog, 2, emoji_col);
        assert!(
            emoji_items.iter().any(|l| l == "expose"),
            "cursor after `😀` should still complete inside the api block, got {emoji_items:?}"
        );
        let _ = syntax_ext::goto_definition_for_extension(
            &Url::parse("file:///tmp/billing.gr").unwrap(),
            emoji_src,
            Position::new(2, emoji_col),
            &catalog,
        );
    }

    #[test]
    fn syntax_extension_completions_on_empty_trailing_line() {
        let catalog = grapheme_compiler::SyntaxCatalog::compile_source(RFC0021_SYNTAX_GR)
            .expect("compile syntax.gr")
            .catalog;
        let src = "state Billing { count: Int = 0 }\napi BillingApi on Billing {\n";
        let items = rfc0021_labels_at(src, &catalog, 2, 0);
        for kw in ["use", "expose", "group", "errors"] {
            assert!(
                items.iter().any(|l| l == kw),
                "expected `{kw}` on empty line after trailing newline, got {items:?}"
            );
        }

        let group_src =
            "state Billing { count: Int = 0 }\napi BillingApi on Billing {\n    group \"/c\" {\n";
        let group_items = rfc0021_labels_at(group_src, &catalog, 3, 0);
        assert!(
            group_items.iter().any(|l| l == "expose"),
            "expected `expose` inside group on empty trailing line, got {group_items:?}"
        );
    }

    #[test]
    fn syntax_extension_error_declaration_variants_for_completion_and_hover() {
        let catalog = grapheme_compiler::SyntaxCatalog::compile_source(RFC0021_SYNTAX_GR)
            .expect("compile syntax.gr")
            .catalog;
        let src = r#"error ClaimError {
    NotFound: String,
    Validation: String,
}
state Billing { count: Int = 0 }
api BillingApi on Billing {
    errors ClaimError {
        NotFound => 404
        
    }
}
"#;
        let items = rfc0021_labels_at(src, &catalog, 8, 8);
        assert!(
            items.iter().any(|l| l == "Validation"),
            "expected error field `Validation` as a mappable variant, got {items:?}"
        );
        assert!(
            !items.iter().any(|l| l == "ClaimError"),
            "error type name must not be treated as its own variant, got {items:?}"
        );
        assert!(
            !items.iter().any(|l| l == "NotFound"),
            "already-mapped `NotFound` should be filtered, got {items:?}"
        );

        let hover_src = r#"error ClaimError {
    NotFound: String,
    Validation: String,
}
state Billing { count: Int = 0 }
api BillingApi on Billing {
    errors ClaimError {
        NotFound => 404
        Validation => 422
    }
}
"#;
        let line_idx = hover_src
            .lines()
            .position(|l| l.contains("NotFound =>"))
            .unwrap();
        let line = hover_src.lines().nth(line_idx).unwrap();
        let col = line.find("NotFound").unwrap() as u32 + 1;
        let hover = syntax_ext::hover_for_extension(
            hover_src,
            Position::new(line_idx as u32, col),
            &catalog,
        )
        .expect("hover on error field variant");
        assert!(
            hover.contains("ClaimError") && hover.contains("NotFound"),
            "got {hover}"
        );
    }

    #[test]
    fn syntax_extension_next_line_brace_completions_and_tokens() {
        let catalog = grapheme_compiler::SyntaxCatalog::compile_source(RFC0021_SYNTAX_GR)
            .expect("compile syntax.gr")
            .catalog;
        let src = "state Billing { count: Int = 0 }\napi BillingApi on Billing\n{\n    \n";
        let items = rfc0021_labels_at(src, &catalog, 3, 4);
        assert!(
            items.iter().any(|l| l == "expose"),
            "expected block completions when `{{` is on the next line, got {items:?}"
        );

        let token_src = "state Billing { count: Int = 0 }\nquery Health() on Billing -> String { return \"ok\" }\napi BillingApi on Billing\n{\n    expose Health as get \"/health\"\n    {\n        access public\n    }\n}\n";
        let tokens = semantic_tokens::build_tokens_with_syntax(token_src, false, &catalog);
        let decoded = decode_semantic_tokens(token_src, &tokens);
        assert!(
            decoded
                .iter()
                .any(|(_, _, t, ty, _)| t == "expose" && *ty == semantic_tokens::TOK_KEYWORD),
            "expected `expose` highlighted when clause `{{` is on the next line: {decoded:?}"
        );
        assert!(
            decoded
                .iter()
                .any(|(_, _, t, ty, _)| t == "access" && *ty == semantic_tokens::TOK_KEYWORD),
            "expected `access` highlighted inside next-line clause block: {decoded:?}"
        );
    }

    #[test]
    fn syntax_extension_optional_slot_skipping_offers_following_enum() {
        let schema = r#"
syntax api on Store {
    clause expose <op: Query>? as <method: get | post>
}
"#;
        let catalog = grapheme_compiler::SyntaxCatalog::compile_source(schema)
            .expect("compile optional-slot syntax.gr")
            .catalog;
        let src = "state Billing { count: Int = 0 }\napi BillingApi on Billing {\n    expose as ";
        let line = src.lines().nth(2).unwrap();
        let items = rfc0021_labels_at(src, &catalog, 2, line.len() as u32);
        assert!(
            items.iter().any(|l| l == "get") && items.iter().any(|l| l == "post"),
            "after `expose as ` optional op should be skipped, got {items:?}"
        );
        assert!(
            !items.iter().any(|l| l == "as"),
            "should not re-offer glue `as` after it was typed, got {items:?}"
        );
    }

    #[test]
    fn syntax_extension_invalid_mid_edit_keeps_last_good_catalog() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("grapheme_lsp_syntax_last_good_{nanos}"));
        fs::create_dir_all(&tmp).unwrap();
        let syntax_path = tmp.join("syntax.gr");
        let app_path = tmp.join("app.gr");
        fs::write(
            &syntax_path,
            "syntax api on Store {\n    clause expose <op: Query | Mutation>\n}\n",
        )
        .unwrap();
        fs::write(&app_path, "state Billing { count: Int = 0 }\n").unwrap();

        let root_uri = Url::from_file_path(&tmp).unwrap();
        let syntax_uri = Url::from_file_path(&syntax_path).unwrap();
        let app_uri = Url::from_file_path(&app_path).unwrap();

        let (_, _, good, _) = load_mounted_catalogs_for_uri_with_docs(
            &app_uri,
            std::slice::from_ref(&root_uri),
            &HashMap::new(),
        );
        assert!(good.syntax("api").is_some());

        let mut open_docs = HashMap::new();
        open_docs.insert(syntax_uri, "syntax api on Store {\n    clause".to_string());
        let (_, _, mid_edit, _) =
            load_mounted_catalogs_for_uri_with_docs(&app_uri, &[root_uri], &open_docs);
        assert!(
            mid_edit.syntax("api").is_some(),
            "invalid mid-edit syntax.gr should keep the last good local catalog"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn syntax_extension_capability_open_buffer_and_merge_conflict_diagnostics() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("grapheme_lsp_syntax_cap_{nanos}"));
        let cap_dir = tmp.join("cap");
        fs::create_dir_all(&cap_dir).unwrap();
        fs::write(
            cap_dir.join("serve.gr"),
            "query Run { core.echo(message: \"ok\") }\n",
        )
        .unwrap();
        fs::write(
            cap_dir.join("syntax.gr"),
            "syntax api on Store {\n    clause expose <op: Query | Mutation>\n}\n",
        )
        .unwrap();
        fs::write(
            cap_dir.join("capability.json"),
            r#"{
              "$schema": "grapheme.capability/v1",
              "id": "serve",
              "version": "0.6.0",
              "runtime": { "kind": "gr", "entry_gr": "serve.gr" },
              "compiler": { "syntax_source": "syntax.gr" },
              "grants": { "requires": [] }
            }"#,
        )
        .unwrap();
        fs::write(
            tmp.join("grapheme.toml"),
            "[project]\nname = \"demo\"\n\n[capabilities.serve]\nsource = \"./cap\"\nallow = []\n",
        )
        .unwrap();
        let app_path = tmp.join("app.gr");
        fs::write(&app_path, "state Billing { count: Int = 0 }\n").unwrap();

        let root_uri = Url::from_file_path(&tmp).unwrap();
        let cap_syntax = cap_dir.join("syntax.gr");
        let cap_syntax_uri = Url::from_file_path(&cap_syntax).unwrap();
        let app_uri = Url::from_file_path(&app_path).unwrap();

        let (_, _, disk_catalog, _) = load_mounted_catalogs_for_uri_with_docs(
            &app_uri,
            std::slice::from_ref(&root_uri),
            &HashMap::new(),
        );
        assert!(disk_catalog.syntax("api").is_some());
        assert!(disk_catalog.syntax("mcp").is_none());

        let mut open_docs = HashMap::new();
        open_docs.insert(
            cap_syntax_uri,
            "syntax api on Store {\n    clause expose <op: Query | Mutation>\n}\n\nsyntax mcp on Store {\n    clause expose <op: Query | Mutation> as <role: tool | resource> <name: String>\n}\n"
                .to_string(),
        );
        let (_, _, live_catalog, _) = load_mounted_catalogs_for_uri_with_docs(
            &app_uri,
            std::slice::from_ref(&root_uri),
            &open_docs,
        );
        assert!(
            live_catalog.syntax("mcp").is_some(),
            "unsaved mounted capability syntax.gr should hot-reload"
        );

        fs::write(
            tmp.join("syntax.gr"),
            "syntax api on Store {\n    clause run <op: Query>\n}\n",
        )
        .unwrap();
        let (_, _, _, conflict_diags) =
            load_mounted_catalogs_for_uri_with_docs(&app_uri, &[root_uri], &HashMap::new());
        assert!(
            conflict_diags.iter().any(|d| {
                d.code == Some(NumberOrString::String("SYN003".to_string()))
                    || d.message.contains("SYN003")
            }),
            "expected SYN003 merge conflict diagnostic, got {conflict_diags:?}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}

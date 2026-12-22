//! Grapheme language server library.
//!
//! Implements diagnostics, completion, formatting, and symbol/navigation features
//! for Grapheme source files over LSP.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use grapheme_signatures::{
    ArgType, HOST_ENVELOPE_SCHEMA, OpSpec, find_op_spec, host_envelope_output_fields,
    op_output_object_fields, op_specs, op_uses_host_envelope,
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
        let (mounted_elements, mounted_caps) = load_mounted_catalogs_for_uri(&uri, &roots);
        let root_paths: Vec<PathBuf> = roots
            .iter()
            .filter_map(|url| url.to_file_path().ok())
            .collect();
        let diagnostics = diagnostics_for_source_at(
            &text,
            uri.to_file_path().ok(),
            &open_docs,
            &root_paths,
            mounted_elements,
            mounted_caps,
        );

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
                            legend: semantic_tokens_legend(),
                            range: Some(false),
                            full: Some(SemanticTokensFullOptions::Bool(true)),
                        },
                    ),
                ),
                document_formatting_provider: Some(OneOf::Left(true)),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(vec![".".to_string()]),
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

        let text = {
            let docs = self.documents.lock().await;
            match docs.get(&uri) {
                Some(content) => content.clone(),
                None => return Ok(None),
            }
        };

        let Some(line) = line_at(&text, position.line as usize) else {
            return Ok(None);
        };

        if let Some((module, op)) = op_at_position(line, position.character as usize) {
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

                return Ok(Some(Hover {
                    contents: HoverContents::Markup(MarkupContent {
                        kind: MarkupKind::Markdown,
                        value: markdown,
                    }),
                    range: None,
                }));
            }

            let roots = self.workspace_roots.lock().await.clone();
            let (_, mounted_caps) = load_mounted_catalogs_for_uri(&uri, &roots);
            if let Some(hover) = mounted_op_hover(&mounted_caps, module, op) {
                return Ok(Some(hover));
            }
        }

        if is_current_context(line, position.character as usize)
            && let Some((input_type, output_type)) =
                enclosing_executable_signature(&text, position.line as usize)
        {
            let ctx = current_field_context_at_position(line, position.character as usize);
            let path_prefix = ctx
                .as_ref()
                .map(|c| c.path_prefix.as_slice())
                .unwrap_or(&[]);
            let mut fields =
                inferred_current_fields_at_line(&text, &uri, position.line as usize, path_prefix);

            if fields.is_empty() {
                fields = resolve_fields_for_type_ref(&text, &uri, &input_type);
            }

            let mut markdown = format!("**$current**\n\n- input type: `{}`", input_type);
            if let Some(output_type) = output_type {
                markdown.push_str(&format!("\n- output type: `{}`", output_type));
            }

            if let Some((module, op)) = last_pipeline_op_in_scope(&text, position.line as usize) {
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

            return Ok(Some(Hover {
                contents: HoverContents::Markup(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: markdown,
                }),
                range: None,
            }));
        }

        if let Some((namespace, type_name)) =
            namespaced_type_at_position(line, position.character as usize)
        {
            let imported = resolve_imported_type_fields(&text, &uri, &namespace, &type_name);
            if !imported.is_empty() {
                let mut markdown = format!(
                    "**{}::{}**\n\nImported type fields:\n",
                    namespace, type_name
                );
                for field in imported {
                    markdown.push_str(&format!("- `{}`\n", field));
                }

                return Ok(Some(Hover {
                    contents: HoverContents::Markup(MarkupContent {
                        kind: MarkupKind::Markdown,
                        value: markdown,
                    }),
                    range: None,
                }));
            }
        }

        Ok(None)
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;

        let text = {
            let docs = self.documents.lock().await;
            match docs.get(&uri) {
                Some(content) => content.clone(),
                None => return Ok(None),
            }
        };

        let Some(line) = line_at(&text, position.line as usize) else {
            return Ok(None);
        };

        let prefix = module_and_op_prefix_at_position(line, position.character as usize);
        let mut items = Vec::new();

        for spec in op_specs() {
            let include = match prefix {
                Some((module, op_prefix)) => {
                    spec.module == module && spec.op.starts_with(op_prefix)
                }
                None => true,
            };

            if !include {
                continue;
            }

            let (insert_text, insert_format) = match prefix {
                Some(_) => (
                    completion_insert_text(spec, true),
                    InsertTextFormat::SNIPPET,
                ),
                None => (
                    completion_insert_text(spec, false),
                    InsertTextFormat::SNIPPET,
                ),
            };

            items.push(CompletionItem {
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
                insert_text: Some(insert_text),
                insert_text_format: Some(insert_format),
                ..CompletionItem::default()
            });
        }

        let roots = self.workspace_roots.lock().await.clone();
        let (_, mounted_caps) = load_mounted_catalogs_for_uri(&uri, &roots);
        items.extend(mounted_op_completions(&mounted_caps, prefix));

        if let Some(ctx) = current_field_context_at_position(line, position.character as usize) {
            let fields = inferred_current_fields_at_line(
                &text,
                &uri,
                position.line as usize,
                &ctx.path_prefix,
            );

            let struct_fields = if ctx.path_prefix.is_empty() {
                typed_current_fields_at_line(&text, &uri, position.line as usize)
            } else {
                Vec::new()
            };

            let mut seen = std::collections::BTreeSet::new();
            for field in fields.into_iter().chain(struct_fields) {
                if !field.starts_with(&ctx.field_prefix) || !seen.insert(field.clone()) {
                    continue;
                }

                let detail = current_field_completion_detail(
                    &text,
                    position.line as usize,
                    &ctx.path_prefix,
                );

                items.push(CompletionItem {
                    label: field.clone(),
                    kind: Some(CompletionItemKind::FIELD),
                    detail,
                    insert_text: Some(field),
                    ..CompletionItem::default()
                });
            }
        }

        if let Some((namespace, type_prefix)) =
            namespace_type_prefix_at_position(line, position.character as usize)
        {
            for type_name in resolve_imported_type_names(&text, &uri, namespace) {
                if !type_name.starts_with(type_prefix) {
                    continue;
                }

                items.push(CompletionItem {
                    label: type_name.clone(),
                    kind: Some(CompletionItemKind::CLASS),
                    detail: Some(format!("type from {}", namespace)),
                    insert_text: Some(type_name),
                    ..CompletionItem::default()
                });
            }
        }

        if prefix.is_none() {
            items.extend(keyword_completion_items());
        }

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
        let Some(text) = docs_snapshot.get(&uri).cloned() else {
            return Ok(None);
        };

        let Some(line) = line_at(&text, position.line as usize) else {
            return Ok(None);
        };

        let Some(symbol) = symbol_at_position(line, position.character as usize) else {
            return Ok(None);
        };

        // Prefer current document definitions first for local ergonomics.
        let mut ordered_uris = Vec::with_capacity(docs_snapshot.len());
        ordered_uris.push(uri.clone());
        ordered_uris.extend(docs_snapshot.keys().filter(|u| *u != &uri).cloned());

        for doc_uri in ordered_uris {
            let Some(doc_text) = docs_snapshot.get(&doc_uri) else {
                continue;
            };

            if let Some(def) = index_definitions(doc_text)
                .into_iter()
                .find(|d| d.name == symbol)
            {
                return Ok(Some(GotoDefinitionResponse::Scalar(Location {
                    uri: doc_uri,
                    range: definition_range(&def),
                })));
            }
        }

        Ok(None)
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

        let symbols = index_definitions(&text)
            .into_iter()
            .map(|def| {
                let line_text = text_line(&text, def.line as usize).unwrap_or("");
                let line_end = line_len(line_text);
                let range = Range {
                    start: Position {
                        line: def.line,
                        character: def.start_char,
                    },
                    end: Position {
                        line: def.line,
                        character: def.end_char.max(line_end),
                    },
                };

                let detail = Some(match def.kind {
                    DefinitionKind::Glyph => "glyph".to_string(),
                    DefinitionKind::Query => "query".to_string(),
                    DefinitionKind::Mutation => "mutation".to_string(),
                    DefinitionKind::Iterator => "iterator".to_string(),
                    DefinitionKind::Subscription => "subscription".to_string(),
                    DefinitionKind::Test => "test".to_string(),
                    DefinitionKind::Proof => "proof".to_string(),
                });

                SymbolInformation {
                    name: def.name,
                    kind: SymbolKind::FUNCTION,
                    tags: None,
                    deprecated: None,
                    location: Location {
                        uri: uri.clone(),
                        range,
                    },
                    container_name: detail,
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
        let (mounted_elements, mounted_caps) = load_mounted_catalogs_for_uri(&uri, &roots);
        let root_paths: Vec<PathBuf> = roots
            .iter()
            .filter_map(|url| url.to_file_path().ok())
            .collect();
        let lenses = code_lens_for_source_at(
            &text,
            uri.to_file_path().ok(),
            &open_docs,
            &root_paths,
            mounted_elements,
            mounted_caps,
        );
        Ok(Some(lenses))
    }

    async fn signature_help(&self, params: SignatureHelpParams) -> Result<Option<SignatureHelp>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;

        let text = {
            let docs = self.documents.lock().await;
            match docs.get(&uri) {
                Some(content) => content.clone(),
                None => return Ok(None),
            }
        };

        let Some(line) = line_at(&text, position.line as usize) else {
            return Ok(None);
        };

        let Some((module, op, active_parameter)) =
            active_transform_call_at(line, position.character as usize)
        else {
            if let Some((target, active_parameter)) =
                active_user_call_at(line, position.character as usize)
            {
                let signatures = parse_executable_signatures(&text);
                if let Some(sig) = signatures.get(&target) {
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

                    return Ok(Some(SignatureHelp {
                        signatures: vec![signature],
                        active_signature: Some(0),
                        active_parameter: Some(active_parameter),
                    }));
                }
            }

            return Ok(None);
        };

        let Some(spec) = find_op_spec(&module, &op) else {
            return Ok(None);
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
            active_parameter: Some(0),
        };

        Ok(Some(SignatureHelp {
            signatures: vec![signature],
            active_signature: Some(0),
            active_parameter: Some(active_parameter),
        }))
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

        let existing_defs = index_definitions(&text)
            .into_iter()
            .map(|d| d.name)
            .collect::<std::collections::HashSet<_>>();

        let missing_targets = missing_if_branch_targets_at_line(&text, line_number, &existing_defs);
        if missing_targets.is_empty() {
            return Ok(None);
        }

        let (input_type, output_type) =
            enclosing_executable_signature(&text, line_number).unwrap_or(("Any".to_string(), None));

        let insert_at = full_document_range(&text).end;
        let mut actions = Vec::new();

        for target in missing_targets {
            let new_text = build_iterator_skeleton(&target, &input_type, output_type.as_deref());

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

        Ok(Some(actions))
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        let uri = params.text_document.uri;
        let text = {
            let docs = self.documents.lock().await;
            match docs.get(&uri) {
                Some(content) => content.clone(),
                None => return Ok(None),
            }
        };

        let data = build_semantic_tokens(&text);
        Ok(Some(SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data,
        })))
    }
}

fn line_at(text: &str, line_number: usize) -> Option<&str> {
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

fn is_ident_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_ident(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(is_ident_char)
}

fn keyword_completion_items() -> Vec<CompletionItem> {
    vec![
        CompletionItem {
            label: "glyph".to_string(),
            kind: Some(CompletionItemKind::KEYWORD),
            insert_text: Some("glyph ${1:Main} {\n  ${2}\n}".to_string()),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            documentation: Some(Documentation::String(
                "Create an explicit composition entrypoint root.".to_string(),
            )),
            ..CompletionItem::default()
        },
        CompletionItem {
            label: "query".to_string(),
            kind: Some(CompletionItemKind::KEYWORD),
            insert_text: Some("query ${1:Name} {\n  ${2}\n}".to_string()),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            documentation: Some(Documentation::String(
                "Create a query entrypoint.".to_string(),
            )),
            ..CompletionItem::default()
        },
        CompletionItem {
            label: "iterator".to_string(),
            kind: Some(CompletionItemKind::KEYWORD),
            insert_text: Some("iterator ${1:Name} on ${2:Any} {\n  ${3}\n}".to_string()),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            documentation: Some(Documentation::String(
                "Create a reusable iterator pipeline.".to_string(),
            )),
            ..CompletionItem::default()
        },
        CompletionItem {
            label: "flow.branch".to_string(),
            kind: Some(CompletionItemKind::FUNCTION),
            insert_text: Some(
                "flow.branch(\n  when: { field: \"${1:status}\", eq: ${2:\"done\"} },\n  then: ${3:return},\n  else: ${4:NextStep}\n)"
                    .to_string(),
            ),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            documentation: Some(Documentation::String(
                "Conditional control transfer to iterator targets.".to_string(),
            )),
            ..CompletionItem::default()
        },
        CompletionItem {
            label: "test".to_string(),
            kind: Some(CompletionItemKind::KEYWORD),
            insert_text: Some(
                "test ${1:Name} on ${2:Target} {\n  let out = run(${3})\n  assert ${4:out != null}\n}"
                    .to_string(),
            ),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            documentation: Some(Documentation::String(
                "Create a unit or scenario test block.".to_string(),
            )),
            ..CompletionItem::default()
        },
        CompletionItem {
            label: "proof".to_string(),
            kind: Some(CompletionItemKind::KEYWORD),
            insert_text: Some(
                "proof ${1:Name} on ${2:Target} {\n  ${3:pure}\n  ${4:terminates}\n}".to_string(),
            ),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            documentation: Some(Documentation::String(
                "Create a static verification proof block checked by `grapheme verify`.".to_string(),
            )),
            ..CompletionItem::default()
        },
    ]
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

fn active_transform_call_at(line: &str, cursor: usize) -> Option<(String, String, u32)> {
    if line.is_empty() {
        return None;
    }

    let clamped = cursor.min(line.len());
    let before = &line[..clamped];
    let open_idx = before.rfind('(')?;

    let call_head = before[..open_idx].trim_end();
    let mut end = call_head.len();
    while end > 0 && !is_ident_or_dot(call_head.as_bytes()[end - 1]) {
        end -= 1;
    }
    if end == 0 {
        return None;
    }

    let mut start = end;
    while start > 0 && is_ident_or_dot(call_head.as_bytes()[start - 1]) {
        start -= 1;
    }

    let token = &call_head[start..end];
    let (module, op) = token.split_once('.')?;
    let _ = find_op_spec(module, op)?;

    let args_so_far = &before[open_idx + 1..];
    let active_parameter = args_so_far.chars().filter(|c| *c == ',').count() as u32;
    Some((module.to_string(), op.to_string(), active_parameter))
}

fn completion_insert_text(spec: &OpSpec, op_only: bool) -> String {
    let mut parts = Vec::new();
    for (idx, arg) in spec.args.iter().enumerate() {
        let value = match arg.ty {
            ArgType::String => format!("\"${{{}:}}\"", idx + 1),
            ArgType::Number => format!("${{{}:0}}", idx + 1),
            ArgType::Boolean => format!("${{{}:false}}", idx + 1),
            ArgType::Object => format!("${{{}:{{}}}}", idx + 1),
            ArgType::Array => format!("${{{}:[]}}", idx + 1),
            ArgType::Any => format!("${{{}:null}}", idx + 1),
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

fn signature_summary(spec: &OpSpec) -> &'static str {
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
        ("core", "uuid") => "Generates an RFC 9562 UUID (v4 random by default, or v7 time-ordered).",
        ("env", "get") => "Reads an environment variable (policy-gated) with optional default fallback.",
        ("env", "require") => "Reads a required environment variable (policy-gated), returning ok: false if missing.",
        ("env", "has") => "Checks whether an environment variable is set (policy-gated).",
        ("env", "list") => "Lists environment variables (policy-gated), optionally filtered by prefix.",
        ("io", "read_text") => "Reads a UTF-8 text file (policy-gated to allowed roots).",
        ("io", "write_text") => "Writes UTF-8 text to a file (policy-gated, optional create_dirs).",
        ("io", "append_text") => "Appends UTF-8 text to a file (policy-gated, optional create_dirs).",
        ("io", "list_dir") => "Lists sorted directory entries (policy-gated, optional recursive walk).",
        ("io", "exists") => "Checks whether a filesystem path exists and whether it is a file or directory.",
        ("io", "stat") => "Returns file size, type, and modification timestamp in milliseconds.",
        ("io", "mkdir") => "Creates a directory (recursive by default, policy-gated).",
        ("io", "remove") => "Removes a file or directory (policy-gated; recursive required for non-empty dirs).",
        ("csv", "stringify") => "Serializes an array of objects or rows into RFC 4180 CSV text.",
        ("yaml", "stringify") => "Serializes any JSON/Grapheme value into YAML text.",
        ("html", "select") => "Queries HTML with a CSS selector, returning matched elements, texts, and attributes.",
        _ => "Operation from shared signature registry.",
    }
}

fn signature_return_shape(spec: &OpSpec) -> String {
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
        ("json", "parse") => "JsonValue".to_string(),
        ("csv", "to_list") => "Array<Object<string, string>>".to_string(),
        ("yaml", "to_json") => "JsonValue".to_string(),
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
            "JsonValue".to_string()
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

fn signature_args_label(spec: &OpSpec) -> String {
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

fn signature_arg_type_label(ty: ArgType) -> &'static str {
    match ty {
        ArgType::String => "string",
        ArgType::Number => "number",
        ArgType::Boolean => "boolean",
        ArgType::Object => "object",
        ArgType::Array => "array",
        ArgType::Any => "any",
    }
}

fn signature_effect_label(spec: &OpSpec) -> &'static str {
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

fn line_len(line: &str) -> u32 {
    line.chars().count() as u32
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CurrentFieldContext {
    path_prefix: Vec<String>,
    field_prefix: String,
}

fn current_field_context_at_position(line: &str, character: usize) -> Option<CurrentFieldContext> {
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

fn inferred_current_fields_at_line(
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

fn current_field_completion_detail(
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

fn namespace_type_prefix_at_position(line: &str, character: usize) -> Option<(&str, &str)> {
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

fn resolve_imported_type_names(text: &str, uri: &Url, namespace: &str) -> Vec<String> {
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

fn read_imported_file_text(current_uri: &Url, import_path: &str) -> Option<String> {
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
            let name = rest
                .split(|c: char| c.is_ascii_whitespace() || c == '{')
                .next()
                .unwrap_or("")
                .trim();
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

fn typed_current_fields_at_line(text: &str, uri: &Url, line_number: usize) -> Vec<String> {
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

const TOKEN_KEYWORD: u32 = 0;
const TOKEN_FUNCTION: u32 = 1;
const TOKEN_TYPE: u32 = 2;
const TOKEN_NAMESPACE: u32 = 3;
const TOKEN_VARIABLE: u32 = 4;
const TOKEN_STRING: u32 = 5;
const TOKEN_NUMBER: u32 = 6;
const TOKEN_OPERATOR: u32 = 7;

fn semantic_tokens_legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: vec![
            SemanticTokenType::KEYWORD,
            SemanticTokenType::FUNCTION,
            SemanticTokenType::TYPE,
            SemanticTokenType::NAMESPACE,
            SemanticTokenType::VARIABLE,
            SemanticTokenType::STRING,
            SemanticTokenType::NUMBER,
            SemanticTokenType::OPERATOR,
        ],
        token_modifiers: vec![],
    }
}

struct SemanticTokenBuilder {
    data: Vec<SemanticToken>,
    prev_line: u32,
    prev_start: u32,
    has_prev: bool,
}

impl SemanticTokenBuilder {
    fn new() -> Self {
        Self {
            data: Vec::new(),
            prev_line: 0,
            prev_start: 0,
            has_prev: false,
        }
    }

    fn push(&mut self, line: u32, start: u32, length: u32, token_type: u32) {
        if length == 0 {
            return;
        }

        let (delta_line, delta_start) = if !self.has_prev {
            (line, start)
        } else if line == self.prev_line {
            (0, start.saturating_sub(self.prev_start))
        } else {
            (line.saturating_sub(self.prev_line), start)
        };

        self.data.push(SemanticToken {
            delta_line,
            delta_start,
            length,
            token_type,
            token_modifiers_bitset: 0,
        });

        self.prev_line = line;
        self.prev_start = start;
        self.has_prev = true;
    }

    fn finish(self) -> Vec<SemanticToken> {
        self.data
    }
}

fn build_semantic_tokens(text: &str) -> Vec<SemanticToken> {
    let mut builder = SemanticTokenBuilder::new();

    for (line_idx, line) in text.lines().enumerate() {
        add_line_semantic_tokens(line, line_idx as u32, &mut builder);
    }

    builder.finish()
}

fn add_line_semantic_tokens(line: &str, line_num: u32, out: &mut SemanticTokenBuilder) {
    let line_no_comment = line.split("//").next().unwrap_or("");
    if line_no_comment.trim().is_empty() {
        return;
    }

    add_declaration_tokens(line_no_comment, line_num, out);
    add_module_call_tokens(line_no_comment, line_num, out);
    add_namespaced_type_tokens(line_no_comment, line_num, out);

    let bytes = line_no_comment.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let start = i;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                out.push(
                    line_num,
                    start as u32,
                    (i.saturating_sub(start)) as u32,
                    TOKEN_STRING,
                );
            }
            b'$' => {
                let start = i;
                i += 1;
                while i < bytes.len() && (is_ident_char(bytes[i]) || bytes[i] == b'.') {
                    i += 1;
                }
                out.push(
                    line_num,
                    start as u32,
                    (i.saturating_sub(start)) as u32,
                    TOKEN_VARIABLE,
                );
            }
            b'|' if i + 1 < bytes.len() && bytes[i + 1] == b'>' => {
                out.push(line_num, i as u32, 2, TOKEN_OPERATOR);
                i += 2;
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'>' => {
                out.push(line_num, i as u32, 2, TOKEN_OPERATOR);
                i += 2;
            }
            b':' => {
                out.push(line_num, i as u32, 1, TOKEN_OPERATOR);
                i += 1;
            }
            b'-' | b'0'..=b'9' => {
                if let Some((len, starts_number)) = number_span(&bytes[i..]) {
                    if starts_number {
                        out.push(line_num, i as u32, len as u32, TOKEN_NUMBER);
                        i += len;
                    } else {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            _ if is_ident_char(bytes[i]) => {
                let start = i;
                i += 1;
                while i < bytes.len() && is_ident_char(bytes[i]) {
                    i += 1;
                }
                let ident = &line_no_comment[start..i];
                if is_keyword(ident) {
                    out.push(line_num, start as u32, (i - start) as u32, TOKEN_KEYWORD);
                } else if is_builtin_type(ident) {
                    out.push(line_num, start as u32, (i - start) as u32, TOKEN_TYPE);
                }
            }
            _ => {
                i += 1;
            }
        }
    }
}

fn add_declaration_tokens(line: &str, line_num: u32, out: &mut SemanticTokenBuilder) {
    for head in [
        "glyph",
        "query",
        "mutation",
        "task",
        "view",
        "iterator",
        "subscription",
    ] {
        if let Some((name_start, name_len)) = declaration_name_span(line, head) {
            let kw_pos = line.find(head).unwrap_or(0) as u32;
            out.push(line_num, kw_pos, head.len() as u32, TOKEN_KEYWORD);
            out.push(line_num, name_start as u32, name_len as u32, TOKEN_FUNCTION);
            return;
        }
    }

    for head in ["struct", "state"] {
        if let Some((name_start, name_len)) = declaration_name_span(line, head) {
            // `state` is a prefix of `state_machine`.
            let trimmed = line.trim_start();
            let boundary = trimmed.as_bytes().get(head.len()).copied();
            if boundary.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_') {
                continue;
            }
            let kw_pos = line.find(head).unwrap_or(0) as u32;
            out.push(line_num, kw_pos, head.len() as u32, TOKEN_KEYWORD);
            out.push(line_num, name_start as u32, name_len as u32, TOKEN_TYPE);
            return;
        }
    }
}

fn declaration_name_span(line: &str, head: &str) -> Option<(usize, usize)> {
    let trimmed = line.trim_start();
    if !trimmed.starts_with(head) {
        return None;
    }
    let offset = line.len().saturating_sub(trimmed.len());
    let mut i = head.len();
    let bytes = trimmed.as_bytes();
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && is_ident_char(bytes[i]) {
        i += 1;
    }
    if i == start {
        return None;
    }
    Some((offset + start, i - start))
}

fn add_module_call_tokens(line: &str, line_num: u32, out: &mut SemanticTokenBuilder) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !is_ident_char(bytes[i]) {
            i += 1;
            continue;
        }

        let ns_start = i;
        while i < bytes.len() && is_ident_char(bytes[i]) {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'.' {
            continue;
        }

        let ns_len = i - ns_start;
        i += 1;
        let fn_start = i;
        while i < bytes.len() && is_ident_char(bytes[i]) {
            i += 1;
        }
        if fn_start == i {
            continue;
        }
        let fn_len = i - fn_start;

        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b'(' {
            out.push(line_num, ns_start as u32, ns_len as u32, TOKEN_NAMESPACE);
            out.push(line_num, fn_start as u32, fn_len as u32, TOKEN_FUNCTION);
        }
    }
}

fn add_namespaced_type_tokens(line: &str, line_num: u32, out: &mut SemanticTokenBuilder) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !is_ident_char(bytes[i]) {
            i += 1;
            continue;
        }

        let ns_start = i;
        while i < bytes.len() && is_ident_char(bytes[i]) {
            i += 1;
        }
        if i + 1 >= bytes.len() || bytes[i] != b':' || bytes[i + 1] != b':' {
            continue;
        }

        let ns_len = i - ns_start;
        i += 2;
        let ty_start = i;
        while i < bytes.len() && is_ident_char(bytes[i]) {
            i += 1;
        }
        if ty_start == i {
            continue;
        }
        let ty_len = i - ty_start;
        out.push(line_num, ns_start as u32, ns_len as u32, TOKEN_NAMESPACE);
        out.push(line_num, ty_start as u32, ty_len as u32, TOKEN_TYPE);
    }
}

fn number_span(slice: &[u8]) -> Option<(usize, bool)> {
    if slice.is_empty() {
        return None;
    }

    let mut i = 0usize;
    if slice[i] == b'-' {
        i += 1;
    }

    let int_start = i;
    while i < slice.len() && slice[i].is_ascii_digit() {
        i += 1;
    }

    if i == int_start {
        return Some((1, false));
    }

    if i < slice.len() && slice[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < slice.len() && slice[i].is_ascii_digit() {
            i += 1;
        }
        if i == frac_start {
            return Some((frac_start, true));
        }
    }

    Some((i, true))
}

fn is_keyword(value: &str) -> bool {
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
            | "null"
    )
}

fn is_builtin_type(value: &str) -> bool {
    matches!(
        value,
        "String" | "Float" | "Int" | "Bool" | "Object" | "Any" | "Json" | "JsonValue"
    )
}

fn active_user_call_at(line: &str, cursor: usize) -> Option<(String, u32)> {
    if line.is_empty() {
        return None;
    }

    let clamped = cursor.min(line.len());
    let before = &line[..clamped];
    let open_idx = before.rfind('(')?;

    let call_head = before[..open_idx].trim_end();
    let mut end = call_head.len();
    while end > 0 && !is_ident_char(call_head.as_bytes()[end - 1]) {
        end -= 1;
    }
    if end == 0 {
        return None;
    }

    let mut start = end;
    while start > 0 && is_ident_char(call_head.as_bytes()[start - 1]) {
        start -= 1;
    }

    let token = &call_head[start..end];
    if token.is_empty() || !is_ident(token) {
        return None;
    }

    let args_so_far = &before[open_idx + 1..];
    let active_parameter = args_so_far.chars().filter(|c| *c == ',').count() as u32;
    Some((token.to_string(), active_parameter))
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

fn full_document_range(text: &str) -> Range {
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

    if let Some(toml_path) = cfg_path
        && let Ok(raw) = fs::read_to_string(&toml_path)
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
                &mut element_catalog,
                &mut capability_catalog,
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
    }

    (element_catalog, capability_catalog)
}

fn merge_loaded_capability_into_lsp_catalogs(
    manifest_path: &Path,
    element_catalog: &mut Option<grapheme_compiler::ElementCatalog>,
    capability_catalog: &mut grapheme_compiler::CapabilityCatalog,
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
}

#[allow(dead_code)]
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

fn build_lsp_compile_options(
    source_path: Option<PathBuf>,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_elements: Option<grapheme_compiler::ElementCatalog>,
    mounted_caps: grapheme_compiler::CapabilityCatalog,
) -> grapheme_compiler::CompileOptions {
    let mut compile_options = grapheme_compiler::CompileOptions::default();
    if let Some(elements) = mounted_elements {
        compile_options.element_catalog = elements;
    }
    compile_options.capability_catalog = mounted_caps;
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

fn diagnostics_for_source_at(
    text: &str,
    source_path: Option<PathBuf>,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_elements: Option<grapheme_compiler::ElementCatalog>,
    mounted_caps: grapheme_compiler::CapabilityCatalog,
) -> Vec<Diagnostic> {
    let compile_options = build_lsp_compile_options(
        source_path,
        open_docs,
        workspace_roots,
        mounted_elements,
        mounted_caps,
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
                    let (severity, message) = match &clause.status {
                        grapheme_compiler::ClauseStatus::Proved { .. } => continue,
                        grapheme_compiler::ClauseStatus::Refuted { counterexample } => (
                            DiagnosticSeverity::ERROR,
                            format!(
                                "proof '{}' refuted `{}`: {}",
                                proof.name, clause.clause, counterexample
                            ),
                        ),
                        grapheme_compiler::ClauseStatus::Error { reason } => (
                            DiagnosticSeverity::ERROR,
                            format!(
                                "proof '{}' error in `{}`: {}",
                                proof.name, clause.clause, reason
                            ),
                        ),
                        grapheme_compiler::ClauseStatus::Unprovable { reason } => (
                            DiagnosticSeverity::WARNING,
                            format!(
                                "proof '{}' unprovable `{}`: {}",
                                proof.name, clause.clause, reason
                            ),
                        ),
                    };
                    diags.push(Diagnostic {
                        range: span_to_line_range(text, clause.span.or(proof.span)),
                        severity: Some(severity),
                        code: None,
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
            let structured = err.diagnostics();
            if structured.is_empty() {
                return vec![Diagnostic {
                    range: full_document_range(text),
                    severity: Some(DiagnosticSeverity::ERROR),
                    code: None,
                    code_description: None,
                    source: Some("grapheme-lsp".to_string()),
                    message: err.to_string(),
                    related_information: None,
                    tags: None,
                    data: None,
                }];
            }
            structured
                .into_iter()
                .map(|diag| {
                    let range = match diag.span {
                        Some(span) => {
                            let line = span.line.saturating_sub(1);
                            let col = span.column.saturating_sub(1);
                            Range::new(Position::new(line, col), Position::new(line, col + 1))
                        }
                        None => full_document_range(text),
                    };
                    Diagnostic {
                        range,
                        severity: Some(DiagnosticSeverity::ERROR),
                        code: None,
                        code_description: None,
                        source: Some("grapheme-lsp".to_string()),
                        message: diag.message,
                        related_information: None,
                        tags: None,
                        data: None,
                    }
                })
                .collect()
        }
    }
}

fn code_lens_for_source_at(
    text: &str,
    source_path: Option<PathBuf>,
    open_docs: &HashMap<Url, String>,
    workspace_roots: &[PathBuf],
    mounted_elements: Option<grapheme_compiler::ElementCatalog>,
    mounted_caps: grapheme_compiler::CapabilityCatalog,
) -> Vec<CodeLens> {
    let compile_options = build_lsp_compile_options(
        source_path,
        open_docs,
        workspace_roots,
        mounted_elements,
        mounted_caps,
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
                arguments: None,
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
                    arguments: None,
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

fn mounted_op_completions(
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
        let diags = diagnostics_for_source(src, None, grapheme_compiler::CapabilityCatalog::empty());
        assert!(diags.is_empty(), "expected clean diagnostics, got: {diags:?}");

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
        let diags = diagnostics_for_source(src, None, grapheme_compiler::CapabilityCatalog::empty());
        assert_eq!(diags.len(), 2, "expected 1 refuted ERROR + 1 unprovable WARNING: {diags:?}");
        assert!(
            diags.iter().any(|d| d.severity == Some(DiagnosticSeverity::ERROR)
                && d.source.as_deref() == Some("grapheme-proof")
                && d.message.contains("SafeRefuted")
                && d.message.contains("refuted")),
            "expected refuted ERROR diagnostic: {diags:?}"
        );
        assert!(
            diags.iter().any(|d| d.severity == Some(DiagnosticSeverity::WARNING)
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
            titles.iter().any(|t| t.starts_with("✓ Proof SafeProved: 2/2")),
            "expected proved badge: {titles:?}"
        );
        assert!(
            titles.iter().any(|t| t.starts_with("✗ Proof SafeRefuted: 0/1") && t.contains("1 refuted")),
            "expected refuted badge: {titles:?}"
        );
        assert!(
            titles.iter().any(|t| t.starts_with("? Proof RemoteUnprovable: 0/1") && t.contains("1 unprovable")),
            "expected unprovable badge: {titles:?}"
        );
        assert!(
            titles.contains(&"▶ Test SafeWorks"),
            "expected test CodeLens: {titles:?}"
        );
    }
}

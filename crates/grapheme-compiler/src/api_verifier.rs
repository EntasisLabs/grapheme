//! Reference `check_api` verifier for the `api` web framework syntax extension
//! (RFC-0021 Section 9).
//!
//! Enforces all compile-time invariants on `api <Name> on <Store> [at "<base>"]`:
//! - `API001`: Duplicate `(method, path)` routes across flattened `at` + nested `group` + `expose`.
//! - `API002`: Shadowed dynamic path segments (e.g. `/{id}` vs `/{claim_id}` at the same position).
//! - `API003`: `bind <param>: path.<seg>` referencing a segment `{seg}` not present in the route path.
//! - `API004`: Missing `bind` for a required parameter of the exposed operation.
//! - `API005`: Duplicate `bind` for the same parameter in one route.
//! - `API006`: Unknown or invalid `use <Middleware>` call / arguments.
//! - `API007`: Unknown or invalid `require <Guard>` call / arguments.
//! - `API008`: Fail-closed auth: every `expose` route must declare `access public|authenticated|internal` or at least one `require <Guard>`.
//! - `APIW01`: Warning when an exposed operation's `throws` error has no `errors <Err> { ... }` mapping (will fall back to HTTP 500).

use std::collections::{BTreeMap, BTreeSet};

use grapheme_artifact::{
    MirCallValue, MirExtensionItem, MirExtensionSlotValue, MirResolvedOperation, MirSpan,
};
use serde_json::Value as JsonValue;

use crate::extensions::{
    ExtensionVerifier, ExtensionVerifyDiagnostic, ExtensionVerifyInput, ExtensionVerifyOutput,
    ExtensionVerifySeverity, ExtensionVerifySpan,
};

/// Built-in [`ExtensionVerifier`] that serves the reference `api` framework's
/// `check_api` verifier hook in-process (zero I/O, pure AST/IR validation).
#[derive(Debug, Default, Clone, Copy)]
pub struct BuiltinApiVerifier;

impl ExtensionVerifier for BuiltinApiVerifier {
    fn verify(
        &self,
        fn_name: &str,
        input: &ExtensionVerifyInput,
    ) -> Result<ExtensionVerifyOutput, String> {
        if fn_name == "check_api" {
            Ok(check_api_extension(input))
        } else {
            Ok(ExtensionVerifyOutput::default())
        }
    }
}

#[derive(Debug, Clone)]
struct FlattenedRoute<'a> {
    method: String,
    full_path: String,
    structural_key: String,
    path_params: Vec<String>,
    op: &'a MirResolvedOperation,
    children: &'a [MirExtensionItem],
    span: Option<MirSpan>,
}

fn slot_as_str(slot: Option<&MirExtensionSlotValue>) -> Option<&str> {
    match slot? {
        MirExtensionSlotValue::Literal(JsonValue::String(s)) => Some(s.as_str()),
        MirExtensionSlotValue::Variant { variant } => Some(variant.as_str()),
        _ => None,
    }
}

/// Pure RFC-0021 Section 9 verifier for `syntax api` declarations (`verify with check_api`).
pub fn check_api_extension(input: &ExtensionVerifyInput) -> ExtensionVerifyOutput {
    let mut diagnostics = Vec::new();
    let ext = &input.extension;

    let base_path = slot_as_str(ext.headers.get("at")).unwrap_or("");

    let mut routes: Vec<FlattenedRoute<'_>> = Vec::new();
    let mut mapped_errors: BTreeSet<String> = BTreeSet::new();

    collect_api_items(
        &ext.items,
        base_path,
        &mut routes,
        &mut mapped_errors,
        &mut diagnostics,
    );

    // 1. Check duplicate `(method, path)` and shadowed dynamic segments.
    let mut seen_exact: BTreeMap<(String, String), Option<MirSpan>> = BTreeMap::new();
    let mut seen_structural: BTreeMap<(String, String), (String, Option<MirSpan>)> =
        BTreeMap::new();

    for route in &routes {
        let exact_key = (route.method.clone(), route.full_path.clone());
        if let Some(prev_span) = seen_exact.get(&exact_key) {
            let prev_note = prev_span
                .map(|s| format!(" (previously declared at line {})", s.line))
                .unwrap_or_default();
            diagnostics.push(error_diag(
                "API001",
                format!(
                    "duplicate route `{} {}`{prev_note}",
                    route.method.to_uppercase(),
                    route.full_path
                ),
                route.span,
                Some("give each exposed route a distinct HTTP method or path".to_string()),
            ));
        } else {
            seen_exact.insert(exact_key, route.span);

            let struct_key = (route.method.clone(), route.structural_key.clone());
            if let Some((prev_path, prev_span)) = seen_structural.get(&struct_key) {
                let prev_note = prev_span
                    .map(|s| format!(" at line {}", s.line))
                    .unwrap_or_default();
                diagnostics.push(error_diag(
                    "API002",
                    format!(
                        "route `{} {}` shadows dynamic route `{} {}`{prev_note}",
                        route.method.to_uppercase(),
                        route.full_path,
                        route.method.to_uppercase(),
                        prev_path
                    ),
                    route.span,
                    Some(
                        "use distinct static path prefixes or consolidate dynamic segments"
                            .to_string(),
                    ),
                ));
            } else {
                seen_structural.insert(struct_key, (route.full_path.clone(), route.span));
            }
        }

        // 2. Validate route body: auth policy, guards, parameter bindings.
        verify_route_body(route, &mapped_errors, &mut diagnostics);
    }

    ExtensionVerifyOutput { diagnostics }
}

fn collect_api_items<'a>(
    items: &'a [MirExtensionItem],
    prefix: &str,
    routes: &mut Vec<FlattenedRoute<'a>>,
    mapped_errors: &mut BTreeSet<String>,
    diagnostics: &mut Vec<ExtensionVerifyDiagnostic>,
) {
    for item in items {
        let MirExtensionItem::Clause {
            clause,
            slots,
            children,
            span,
            ..
        } = item
        else {
            continue;
        };

        match clause.as_str() {
            "use" => {
                if let Some(MirExtensionSlotValue::Call(call)) = slots.get("middleware") {
                    validate_middleware_call(call, *span, diagnostics);
                }
            }
            "group" => {
                let seg = slot_as_str(slots.get("prefix")).unwrap_or("");
                let nested_prefix = join_http_paths(prefix, seg);
                collect_api_items(children, &nested_prefix, routes, mapped_errors, diagnostics);
            }
            "expose" => {
                let method = slot_as_str(slots.get("method"))
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                let route_path = slot_as_str(slots.get("path")).unwrap_or("");
                let Some(MirExtensionSlotValue::Operation(op)) = slots.get("op") else {
                    continue;
                };
                let full_path = join_http_paths(prefix, route_path);
                let (path_params, structural_key) =
                    parse_route_segments(&full_path, *span, diagnostics);
                routes.push(FlattenedRoute {
                    method,
                    full_path,
                    structural_key,
                    path_params,
                    op,
                    children,
                    span: *span,
                });
            }
            "errors" => {
                if let Some(MirExtensionSlotValue::Symbol(sym)) = slots.get("err") {
                    mapped_errors.insert(sym.symbol.clone());
                }
            }
            _ => {}
        }
    }
}

fn verify_route_body(
    route: &FlattenedRoute<'_>,
    mapped_errors: &BTreeSet<String>,
    diagnostics: &mut Vec<ExtensionVerifyDiagnostic>,
) {
    let mut has_access = false;
    let mut access_public = false;
    let mut has_require = false;
    let mut bound_params: BTreeSet<String> = BTreeSet::new();

    for child in route.children {
        let MirExtensionItem::Clause {
            clause,
            slots,
            span,
            ..
        } = child
        else {
            continue;
        };

        match clause.as_str() {
            "access" => {
                has_access = true;
                access_public = slot_as_str(slots.get("level")) == Some("public");
            }
            "require" => {
                has_require = true;
                if let Some(MirExtensionSlotValue::Call(call)) = slots.get("guard") {
                    validate_guard_call(call, *span, diagnostics);
                }
            }
            "bind" => {
                let param_name = slot_as_str(slots.get("param")).unwrap_or("");

                if !param_name.is_empty() && !bound_params.insert(param_name.to_string()) {
                    diagnostics.push(error_diag(
                        "API005",
                        format!(
                            "parameter '{}' is bound more than once on route `{} {}`",
                            param_name,
                            route.method.to_uppercase(),
                            route.full_path
                        ),
                        *span,
                        Some("remove the duplicate `bind` clause".to_string()),
                    ));
                }

                if let Some(MirExtensionSlotValue::Prefixed { prefix, field }) = slots.get("source")
                    && prefix == "path"
                    && !route.path_params.iter().any(|seg| seg == field)
                {
                    let hint = if route.path_params.is_empty() {
                        format!(
                            "route `{}` has no `{{param}}` path segments; bind from `query.{field}`, `header.{field}`, or `body` instead",
                            route.full_path
                        )
                    } else {
                        let available = route
                            .path_params
                            .iter()
                            .map(|s| format!("path.{s}"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!(
                            "available path segments on `{}`: {available}",
                            route.full_path
                        )
                    };
                    diagnostics.push(error_diag(
                        "API003",
                        format!(
                            "route `{} {}` binds `path.{field}`, but `{{{field}}}` does not appear in the route path",
                            route.method.to_uppercase(),
                            route.full_path
                        ),
                        *span,
                        Some(hint),
                    ));
                }
            }
            _ => {}
        }
    }

    // Fail-closed auth check (RFC-0021 Section 9).
    if !has_access && !has_require {
        diagnostics.push(error_diag(
            "API008",
            format!(
                "route `{} {}` ({}) must declare explicit access (`access public` / `access authenticated`) or at least one `require <Guard>`",
                route.method.to_uppercase(),
                route.full_path,
                route.op.symbol
            ),
            route.span,
            Some("add `access public` for unauthenticated routes or `require Auth(\"scope\")`".to_string()),
        ));
    }

    if access_public && has_require {
        diagnostics.push(error_diag(
            "API008",
            format!(
                "route `{} {}` cannot combine `access public` with `require Auth(...)`",
                route.method.to_uppercase(),
                route.full_path
            ),
            route.span,
            Some("use `access authenticated` or drop the `require` guard".to_string()),
        ));
    }

    // Every required parameter of `op` must have a `bind` clause.
    for param in &route.op.params {
        if param.required && !bound_params.contains(&param.name) {
            diagnostics.push(error_diag(
                "API004",
                format!(
                    "required parameter '{}' ({}) of '{}' is not bound on route `{} {}`",
                    param.name,
                    param.type_name,
                    route.op.symbol,
                    route.method.to_uppercase(),
                    route.full_path
                ),
                route.span,
                Some(format!(
                    "add `bind {}: path.{} | query.{} | body` inside the `expose {}` block",
                    param.name, param.name, param.name, route.op.symbol
                )),
            ));
        }
    }

    // Warn when an exposed operation throws an error type not covered in `errors`.
    for thrown in &route.op.throws {
        let bare = thrown.rsplit("::").next().unwrap_or(thrown);
        if !mapped_errors.contains(thrown) && !mapped_errors.contains(bare) {
            diagnostics.push(warning_diag(
                "APIW01",
                format!(
                    "exposed operation '{}' throws '{}', which has no `errors {} {{ ... }}` status mapping (will fall back to HTTP 500)",
                    route.op.symbol, thrown, bare
                ),
                route.span,
                Some(format!("add `errors {bare} {{ ... }}` to map variants to HTTP status codes")),
            ));
        }
    }
}

fn validate_middleware_call(
    call: &MirCallValue,
    span: Option<MirSpan>,
    diagnostics: &mut Vec<ExtensionVerifyDiagnostic>,
) {
    match call.call.as_str() {
        "RequestId" => {
            if !call.args.is_empty() {
                diagnostics.push(error_diag(
                    "API006",
                    "`RequestId` middleware does not accept arguments".to_string(),
                    span,
                    Some("write `use RequestId` with no arguments".to_string()),
                ));
            }
        }
        "Cors" => {
            for (key, val) in &call.args {
                match key.as_str() {
                    "origins" | "methods" | "headers" => {
                        let valid = matches!(
                            val,
                            JsonValue::Array(items) if items.iter().all(|item| item.is_string())
                        );
                        if !valid {
                            diagnostics.push(error_diag(
                                "API006",
                                format!("`Cors({key}: ...)` expects a list of strings"),
                                span,
                                Some(format!(
                                    "example: `use Cors({key}: [\"https://app.example.com\"])`"
                                )),
                            ));
                        }
                    }
                    "credentials" => {
                        if !val.is_boolean() {
                            diagnostics.push(error_diag(
                                "API006",
                                "`Cors(credentials: ...)` expects a boolean (`true` or `false`)"
                                    .to_string(),
                                span,
                                None,
                            ));
                        }
                    }
                    other => {
                        diagnostics.push(error_diag(
                            "API006",
                            format!("unknown `Cors` argument '{other}'"),
                            span,
                            Some(
                                "valid `Cors` arguments: origins, methods, headers, credentials"
                                    .to_string(),
                            ),
                        ));
                    }
                }
            }
        }
        other => {
            diagnostics.push(error_diag(
                "API006",
                format!("unknown middleware '{other}' in `api` capability"),
                span,
                Some("registered middleware: RequestId, Cors".to_string()),
            ));
        }
    }
}

fn validate_guard_call(
    call: &MirCallValue,
    span: Option<MirSpan>,
    diagnostics: &mut Vec<ExtensionVerifyDiagnostic>,
) {
    match call.call.as_str() {
        "Auth" => {
            let has_pos_scope =
                matches!(call.args.get("$0"), Some(JsonValue::String(s)) if !s.trim().is_empty());
            let has_named_scope = matches!(call.args.get("scope"), Some(JsonValue::String(s)) if !s.trim().is_empty());
            let has_scopes = matches!(
                call.args.get("scopes"),
                Some(JsonValue::Array(items)) if !items.is_empty() && items.iter().all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
            );
            let unknown_key = call
                .args
                .keys()
                .find(|k| !matches!(k.as_str(), "$0" | "scope" | "scopes"));
            let invalid_pos = call.args.contains_key("$0") && !has_pos_scope;
            let invalid_scope = call.args.contains_key("scope") && !has_named_scope;
            let invalid_scopes = call.args.contains_key("scopes") && !has_scopes;
            if let Some(key) = unknown_key {
                diagnostics.push(error_diag(
                    "API007",
                    format!("unknown `Auth` guard argument '{key}'"),
                    span,
                    Some(
                        "use `require Auth(\"billing:read\")` or `require Auth(scopes: [\"...\"])`"
                            .to_string(),
                    ),
                ));
            }
            if invalid_pos || invalid_scope || invalid_scopes {
                diagnostics.push(error_diag(
                    "API007",
                    "`Auth` guard arguments must be a non-empty scope string or `scopes: [...]` list"
                        .to_string(),
                    span,
                    Some("example: `require Auth(\"billing:read\")`".to_string()),
                ));
            } else if !has_pos_scope && !has_named_scope && !has_scopes {
                diagnostics.push(error_diag(
                    "API007",
                    "`Auth` guard requires a non-empty scope string or `scopes: [...]` list"
                        .to_string(),
                    span,
                    Some("example: `require Auth(\"billing:read\")`".to_string()),
                ));
            }
        }
        other => {
            diagnostics.push(error_diag(
                "API007",
                format!("unknown guard '{other}' in `api` capability"),
                span,
                Some("registered guards: Auth".to_string()),
            ));
        }
    }
}

/// Join base/group/route HTTP path segments into a canonical leading-slash path.
pub fn join_http_paths(prefix: &str, suffix: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for part in [prefix, suffix] {
        for seg in part.split('/') {
            if !seg.is_empty() {
                segments.push(seg);
            }
        }
    }
    if segments.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", segments.join("/"))
    }
}

fn parse_route_segments(
    full_path: &str,
    span: Option<MirSpan>,
    diagnostics: &mut Vec<ExtensionVerifyDiagnostic>,
) -> (Vec<String>, String) {
    let mut params = Vec::new();
    let mut structural = Vec::new();
    let mut seen_params = BTreeSet::new();

    for seg in full_path.split('/').filter(|s| !s.is_empty()) {
        let looks_braced = seg.contains('{') || seg.contains('}');
        if let Some(inner) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            if !is_route_param_name(inner) {
                diagnostics.push(error_diag(
                    "API003",
                    format!("invalid path parameter segment '{seg}' in route '{full_path}'"),
                    span,
                    Some("path parameters must be valid identifiers like `/{id}`".to_string()),
                ));
            } else if !seen_params.insert(inner.to_string()) {
                diagnostics.push(error_diag(
                    "API003",
                    format!("duplicate path parameter '{{{inner}}}' in route '{full_path}'"),
                    span,
                    Some("each `{param}` name may appear only once in a route path".to_string()),
                ));
            } else {
                params.push(inner.to_string());
            }
            structural.push("{}".to_string());
        } else if looks_braced {
            diagnostics.push(error_diag(
                "API003",
                format!("malformed path parameter segment '{seg}' in route '{full_path}'"),
                span,
                Some("path parameters must use balanced braces like `/{id}`".to_string()),
            ));
            structural.push(seg.to_string());
        } else {
            structural.push(seg.to_string());
        }
    }

    let key = if structural.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", structural.join("/"))
    };
    (params, key)
}

fn is_route_param_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn to_verify_span(span: Option<MirSpan>) -> Option<ExtensionVerifySpan> {
    span.map(|s| ExtensionVerifySpan {
        line: s.line,
        column: s.column,
        end_line: None,
        end_column: None,
    })
}

fn error_diag(
    code: &str,
    message: String,
    span: Option<MirSpan>,
    hint: Option<String>,
) -> ExtensionVerifyDiagnostic {
    ExtensionVerifyDiagnostic {
        severity: ExtensionVerifySeverity::Error,
        code: Some(code.to_string()),
        message,
        span: to_verify_span(span),
        hint,
    }
}

fn warning_diag(
    code: &str,
    message: String,
    span: Option<MirSpan>,
    hint: Option<String>,
) -> ExtensionVerifyDiagnostic {
    ExtensionVerifyDiagnostic {
        severity: ExtensionVerifySeverity::Warning,
        code: Some(code.to_string()),
        message,
        span: to_verify_span(span),
        hint,
    }
}

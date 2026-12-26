//! Reference `api` HTTP router and `mcp` catalog projection over `MirExtension`
//! (`grapheme-ext/1`, RFC-0021 Phase 4).
//!
//! Reads verified `MirExtension` nodes directly from a compiled
//! [`ArtifactEnvelope`] without re-parsing `.gr` source:
//! - [`ApiRouter`] compiles `api <Name> on <Store> [at "<base>"]` into a
//!   middleware-enabled, fail-closed HTTP router backed by [`StoreSession`] and
//!   [`net_http_serve`].
//! - [`McpCatalogProjection`] projects `mcp <Name> on <Store | Database>` into
//!   standard MCP tool/resource/prompt descriptors with JSON Schema `inputSchema`
//!   derived from compiler-verified operation signatures.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use grapheme_artifact::{
    ArtifactEnvelope, MirCallValue, MirExtension, MirExtensionItem, MirExtensionSlotValue,
    MirResolvedOperation, MirResolvedParam,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue, json};

use crate::error::RuntimeError;
use crate::host::CapabilityHost;
use crate::host_primitives::{HttpRequest, HttpResponse, HttpServeConfig, net_http_serve};
use crate::policy::PolicyGuard;
use crate::runtime::RuntimeOptions;
use crate::store_session::StoreSession;

/// Access policy attached to an `api` route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiAccessLevel {
    Public,
    Authenticated,
    Internal,
}

/// Authenticated caller identity extracted from an HTTP request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApiPrincipal {
    pub subject: String,
    pub scopes: BTreeSet<String>,
}

/// Pluggable authentication / scope resolver for [`ApiRouter`].
pub trait ApiAuthResolver: Send + Sync {
    /// Resolve caller identity from `req`, returning `None` when unauthenticated.
    fn authenticate(&self, req: &HttpRequest) -> Option<ApiPrincipal>;
}

/// Default fail-closed Bearer-token resolver for local / reference deployments.
///
/// Accepts `Authorization: Bearer <token>`:
/// - If `<token>` starts with `scopes:`, comma-separated scopes after the prefix
///   become the principal's scopes (e.g. `Bearer scopes:billing:read,billing:write`).
/// - Additional comma-separated scopes may also be supplied via `X-Scopes` when
///   a non-empty Bearer token is present.
#[derive(Debug, Default, Clone, Copy)]
pub struct BearerHeaderAuth;

impl ApiAuthResolver for BearerHeaderAuth {
    fn authenticate(&self, req: &HttpRequest) -> Option<ApiPrincipal> {
        let auth = header_case_insensitive(&req.headers, "authorization")?;
        let token = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
            .map(str::trim)?;
        if token.is_empty() {
            return None;
        }
        let mut scopes = BTreeSet::new();
        let subject = if let Some(rest) = token.strip_prefix("scopes:") {
            for s in rest.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                scopes.insert(s.to_string());
            }
            "bearer-scoped".to_string()
        } else {
            token.to_string()
        };
        if let Some(extra) = header_case_insensitive(&req.headers, "x-scopes") {
            for s in extra.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                scopes.insert(s.to_string());
            }
        }
        Some(ApiPrincipal { subject, scopes })
    }
}

/// CORS middleware configuration extracted from `use Cors(...)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApiCorsConfig {
    pub origins: Vec<String>,
    pub methods: Vec<String>,
    pub headers: Vec<String>,
    pub credentials: bool,
}

/// Parameter binding source extracted from `bind <param>: <source>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiBindSource {
    Path(String),
    Query(String),
    Header(String),
    Cookie(String),
    Body,
}

/// Single path segment in a compiled [`ApiRoute`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiPathSegment {
    Literal(String),
    Param(String),
}

/// Compiled route entry inside an [`ApiRouter`].
#[derive(Debug, Clone)]
pub struct ApiRoute {
    pub method: String,
    pub path: String,
    pub segments: Vec<ApiPathSegment>,
    pub op: MirResolvedOperation,
    pub access: Option<ApiAccessLevel>,
    pub required_scopes: Vec<String>,
    pub bindings: BTreeMap<String, ApiBindSource>,
    pub response_status: u16,
}

/// Compiled HTTP router constructed from a verified `syntax api` [`MirExtension`].
pub struct ApiRouter {
    pub name: String,
    pub target_store: String,
    pub base_path: String,
    pub request_id: bool,
    pub cors: Option<ApiCorsConfig>,
    pub routes: Vec<ApiRoute>,
    /// Verified `errors <Err> { Variant => status }` status map (variant name -> HTTP status).
    pub error_statuses: BTreeMap<String, u16>,
    auth: Arc<dyn ApiAuthResolver>,
    next_req_id: AtomicU64,
}

impl ApiRouter {
    /// Build an [`ApiRouter`] from the named (or first) `api` extension in `artifact`.
    pub fn from_artifact(
        artifact: &ArtifactEnvelope,
        api_name: Option<&str>,
    ) -> Result<Self, RuntimeError> {
        let ext = artifact
            .payload
            .mir
            .extensions
            .iter()
            .find(|e| e.keyword == "api" && api_name.is_none_or(|n| e.name == n))
            .ok_or_else(|| {
                let label = api_name.unwrap_or("<any>");
                RuntimeError::RuntimeError(format!(
                    "no compiled `api` extension matching '{label}' found in artifact"
                ))
            })?;
        Self::from_mir_extension(ext)
    }

    /// Build an [`ApiRouter`] directly from a verified `MirExtension` (`grapheme-ext/1`).
    pub fn from_mir_extension(ext: &MirExtension) -> Result<Self, RuntimeError> {
        if ext.keyword != "api" {
            return Err(RuntimeError::RuntimeError(format!(
                "expected `api` extension, got `{}`",
                ext.keyword
            )));
        }
        let target_store = ext.target.as_ref().map(|t| t.name.clone()).ok_or_else(|| {
            RuntimeError::RuntimeError(format!("api '{}' has no target store", ext.name))
        })?;
        let base_path = slot_as_str(ext.headers.get("at")).unwrap_or("").to_string();

        let mut request_id = false;
        let mut cors: Option<ApiCorsConfig> = None;
        let mut routes = Vec::new();
        let mut error_statuses = BTreeMap::new();

        collect_routes_and_middleware(
            &ext.items,
            &base_path,
            &mut request_id,
            &mut cors,
            &mut routes,
            &mut error_statuses,
        );

        Ok(Self {
            name: ext.name.clone(),
            target_store,
            base_path,
            request_id,
            cors,
            routes,
            error_statuses,
            auth: Arc::new(BearerHeaderAuth),
            next_req_id: AtomicU64::new(1),
        })
    }

    /// Override the authentication / scope resolver.
    pub fn with_auth_resolver(mut self, auth: Arc<dyn ApiAuthResolver>) -> Self {
        self.auth = auth;
        self
    }

    /// Dispatch a single [`HttpRequest`] against `session` and return an [`HttpResponse`].
    pub fn dispatch(
        &self,
        session: &mut StoreSession,
        req: &HttpRequest,
        host: &mut dyn CapabilityHost,
    ) -> HttpResponse {
        let mut base_headers = BTreeMap::new();
        base_headers.insert("Content-Type".to_string(), "application/json".to_string());

        if self.request_id {
            let rid = header_case_insensitive(&req.headers, "x-request-id")
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    let seq = self.next_req_id.fetch_add(1, Ordering::Relaxed);
                    format!("req-{seq}")
                });
            base_headers.insert("X-Request-Id".to_string(), rid);
        }

        if let Some(cors) = &self.cors {
            apply_cors_headers(cors, req, &mut base_headers);
            if req.method.eq_ignore_ascii_case("OPTIONS") {
                return HttpResponse {
                    status: 204,
                    headers: base_headers,
                    body: String::new(),
                    body_base64: None,
                };
            }
        }

        let req_method = req.method.to_ascii_lowercase();
        let req_segments: Vec<&str> = req.path.split('/').filter(|s| !s.is_empty()).collect();

        let mut matched_route: Option<(&ApiRoute, BTreeMap<String, String>)> = None;
        let mut allowed_methods: BTreeSet<String> = BTreeSet::new();

        for route in &self.routes {
            if let Some(captured) = match_route_path(&route.segments, &req_segments) {
                if route.method == req_method {
                    matched_route = Some((route, captured));
                    break;
                }
                allowed_methods.insert(route.method.to_ascii_uppercase());
            }
        }

        let Some((route, path_vars)) = matched_route else {
            if !allowed_methods.is_empty() {
                let allow = allowed_methods.into_iter().collect::<Vec<_>>().join(", ");
                base_headers.insert("Allow".to_string(), allow);
                return json_response(
                    405,
                    base_headers,
                    json!({ "error": "method_not_allowed", "method": req.method, "path": req.path }),
                );
            }
            return json_response(
                404,
                base_headers,
                json!({ "error": "not_found", "path": req.path }),
            );
        };

        // Fail-closed access & guard enforcement.
        if let Err((status, code, msg)) = self.check_route_auth(route, req) {
            return json_response(
                status,
                base_headers,
                json!({ "error": code, "message": msg }),
            );
        }

        // Bind & coerce operation parameters.
        let args = match bind_route_args(route, req, &path_vars) {
            Ok(args) => args,
            Err(msg) => {
                return json_response(
                    400,
                    base_headers,
                    json!({ "error": "bad_request", "message": msg }),
                );
            }
        };

        let is_query = route.op.decl_kind.eq_ignore_ascii_case("Query");
        let exec_result = if is_query {
            session.query(&route.op.symbol, args, RuntimeOptions::default(), host)
        } else {
            session
                .invoke(&route.op.symbol, args, RuntimeOptions::default(), host)
                .and_then(|commit| {
                    serde_json::to_value(commit).map_err(|e| {
                        RuntimeError::RuntimeError(format!("serialize store commit: {e}"))
                    })
                })
        };

        match exec_result {
            Ok(value) => json_response(route.response_status, base_headers, value),
            Err(err) => {
                let (status, variant) = self.map_error_status(&err);
                json_response(
                    status,
                    base_headers,
                    json!({
                        "error": variant.unwrap_or_else(|| "internal_error".to_string()),
                        "message": err.to_string(),
                    }),
                )
            }
        }
    }

    /// Serve this compiled API over [`net_http_serve`] under `guard`'s
    /// `net.http.serve` policy enforcement.
    pub fn serve(
        self,
        session: StoreSession,
        guard: &PolicyGuard,
        config: HttpServeConfig,
        host: Box<dyn CapabilityHost + Send>,
    ) -> Result<JsonValue, RuntimeError> {
        let router = Arc::new(self);
        let state = Arc::new(Mutex::new((session, host)));
        net_http_serve(guard, config, move |req: HttpRequest| {
            let mut locked = state
                .lock()
                .map_err(|_| "api router session lock poisoned".to_string())?;
            let (ref mut session, ref mut host) = *locked;
            Ok(router.dispatch(session, &req, host.as_mut()))
        })
    }

    fn check_route_auth(
        &self,
        route: &ApiRoute,
        req: &HttpRequest,
    ) -> Result<(), (u16, &'static str, String)> {
        if route.access == Some(ApiAccessLevel::Public) && route.required_scopes.is_empty() {
            return Ok(());
        }

        let Some(principal) = self.auth.authenticate(req) else {
            return Err((
                401,
                "unauthorized",
                "missing or invalid authentication credentials".to_string(),
            ));
        };

        for scope in &route.required_scopes {
            if !principal.scopes.contains(scope) {
                return Err((
                    403,
                    "forbidden",
                    format!("missing required scope '{scope}'"),
                ));
            }
        }

        Ok(())
    }

    fn map_error_status(&self, err: &RuntimeError) -> (u16, Option<String>) {
        let text = err.to_string();
        for (variant, status) in &self.error_statuses {
            if text.contains(variant.as_str()) {
                return (*status, Some(variant.clone()));
            }
        }
        (500, None)
    }
}

// ── MCP Catalog Projection (`syntax mcp`) ────────────────────

/// Single exposed entry in an [`McpCatalogProjection`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpEntry {
    pub role: String,
    pub name: String,
    pub op: String,
    pub decl_kind: String,
    pub target: Option<String>,
    pub input_schema: JsonValue,
    pub return_type: Option<String>,
}

/// Structured MCP server descriptor projected from a verified `syntax mcp`
/// [`MirExtension`] (`grapheme-ext/1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpCatalogProjection {
    pub name: String,
    pub target: Option<String>,
    pub description: Option<String>,
    pub version: Option<String>,
    pub tools: Vec<McpEntry>,
    pub resources: Vec<McpEntry>,
    pub prompts: Vec<McpEntry>,
}

impl McpCatalogProjection {
    /// Project a verified `mcp` [`MirExtension`] into MCP tools/resources/prompts.
    pub fn from_mir_extension(ext: &MirExtension) -> Result<Self, RuntimeError> {
        if ext.keyword != "mcp" {
            return Err(RuntimeError::RuntimeError(format!(
                "expected `mcp` extension, got `{}`",
                ext.keyword
            )));
        }

        let mut description = None;
        let mut version = None;
        let mut tools = Vec::new();
        let mut resources = Vec::new();
        let mut prompts = Vec::new();

        for item in &ext.items {
            match item {
                MirExtensionItem::Prop { name, value, .. } => match name.as_str() {
                    "description" => {
                        description = slot_as_str(Some(value)).map(ToString::to_string)
                    }
                    "version" => version = slot_as_str(Some(value)).map(ToString::to_string),
                    _ => {}
                },
                MirExtensionItem::Clause { clause, slots, .. } if clause == "expose" => {
                    let Some(MirExtensionSlotValue::Operation(op)) = slots.get("op") else {
                        continue;
                    };
                    let role = slot_as_str(slots.get("role"))
                        .unwrap_or("tool")
                        .to_ascii_lowercase();
                    let name = slot_as_str(slots.get("name"))
                        .unwrap_or(&op.symbol)
                        .to_string();

                    let entry = McpEntry {
                        role: role.clone(),
                        name,
                        op: op.symbol.clone(),
                        decl_kind: op.decl_kind.clone(),
                        target: op.target.clone(),
                        input_schema: operation_params_to_json_schema(&op.params),
                        return_type: op.return_type.clone(),
                    };

                    match role.as_str() {
                        "resource" => resources.push(entry),
                        "prompt" => prompts.push(entry),
                        _ => tools.push(entry),
                    }
                }
                _ => {}
            }
        }

        Ok(Self {
            name: ext.name.clone(),
            target: ext.target.as_ref().map(|t| t.name.clone()),
            description,
            version,
            tools,
            resources,
            prompts,
        })
    }
}

fn operation_params_to_json_schema(params: &[MirResolvedParam]) -> JsonValue {
    let mut properties = JsonMap::new();
    let mut required = Vec::new();
    for p in params {
        let json_ty = match p.type_name.trim_end_matches('?') {
            "Int" | "I8" | "I16" | "I32" | "I64" | "U8" | "U16" | "U32" | "U64" => "integer",
            "Float" | "F32" | "F64" => "number",
            "Bool" => "boolean",
            "String" | "Str" | "Char" => "string",
            t if t.starts_with('[') || t.starts_with("List<") => "array",
            _ => "object",
        };
        properties.insert(
            p.name.clone(),
            json!({
                "type": json_ty,
                "graphemeType": p.type_name,
            }),
        );
        if p.required {
            required.push(JsonValue::String(p.name.clone()));
        }
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
    })
}

// ── Internal helpers ─────────────────────────────────────────

fn collect_routes_and_middleware(
    items: &[MirExtensionItem],
    prefix: &str,
    request_id: &mut bool,
    cors: &mut Option<ApiCorsConfig>,
    routes: &mut Vec<ApiRoute>,
    error_statuses: &mut BTreeMap<String, u16>,
) {
    for item in items {
        let MirExtensionItem::Clause {
            clause,
            slots,
            children,
            entries,
            ..
        } = item
        else {
            continue;
        };

        match clause.as_str() {
            "use" => {
                if let Some(MirExtensionSlotValue::Call(call)) = slots.get("middleware") {
                    match call.call.as_str() {
                        "RequestId" => *request_id = true,
                        "Cors" => *cors = Some(parse_cors_config(call)),
                        _ => {}
                    }
                }
            }
            "group" => {
                let seg = slot_as_str(slots.get("prefix")).unwrap_or("");
                let nested = join_paths(prefix, seg);
                collect_routes_and_middleware(
                    children,
                    &nested,
                    request_id,
                    cors,
                    routes,
                    error_statuses,
                );
            }
            "expose" => {
                let Some(MirExtensionSlotValue::Operation(op)) = slots.get("op") else {
                    continue;
                };
                let method = slot_as_str(slots.get("method"))
                    .unwrap_or("get")
                    .to_ascii_lowercase();
                let route_path = slot_as_str(slots.get("path")).unwrap_or("/");
                let full_path = join_paths(prefix, route_path);
                let segments = parse_path_segments(&full_path);

                let mut access = None;
                let mut required_scopes = Vec::new();
                let mut bindings = BTreeMap::new();
                let mut response_status = 200u16;

                for child in children {
                    let MirExtensionItem::Clause {
                        clause: child_kw,
                        slots: child_slots,
                        ..
                    } = child
                    else {
                        continue;
                    };
                    match child_kw.as_str() {
                        "access" => {
                            access = match slot_as_str(child_slots.get("level")) {
                                Some("public") => Some(ApiAccessLevel::Public),
                                Some("authenticated") => Some(ApiAccessLevel::Authenticated),
                                Some("internal") => Some(ApiAccessLevel::Internal),
                                _ => None,
                            };
                        }
                        "require" => {
                            if let Some(MirExtensionSlotValue::Call(call)) =
                                child_slots.get("guard")
                                && call.call == "Auth"
                            {
                                extract_auth_scopes(call, &mut required_scopes);
                            }
                        }
                        "bind" => {
                            if let Some(param) = slot_as_str(child_slots.get("param"))
                                && let Some(src) = parse_bind_source(child_slots.get("source"))
                            {
                                bindings.insert(param.to_string(), src);
                            }
                        }
                        "respond" => {
                            if let Some(MirExtensionSlotValue::Literal(JsonValue::Number(n))) =
                                child_slots.get("status")
                                && let Some(code) = n.as_u64()
                                && (100..=599).contains(&code)
                            {
                                response_status = code as u16;
                            }
                        }
                        _ => {}
                    }
                }

                routes.push(ApiRoute {
                    method,
                    path: full_path,
                    segments,
                    op: op.clone(),
                    access,
                    required_scopes,
                    bindings,
                    response_status,
                });
            }
            "errors" => {
                for entry in entries {
                    if let Some(key) = slot_as_str(Some(&entry.key))
                        && let MirExtensionSlotValue::Literal(JsonValue::Number(n)) = &entry.value
                        && let Some(code) = n.as_u64()
                        && (400..=599).contains(&code)
                    {
                        error_statuses.insert(key.to_string(), code as u16);
                    }
                }
            }
            _ => {}
        }
    }
}

fn parse_cors_config(call: &MirCallValue) -> ApiCorsConfig {
    let string_list = |key: &str| -> Vec<String> {
        call.args
            .get(key)
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    ApiCorsConfig {
        origins: string_list("origins"),
        methods: string_list("methods"),
        headers: string_list("headers"),
        credentials: call
            .args
            .get("credentials")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
    }
}

fn apply_cors_headers(
    cors: &ApiCorsConfig,
    req: &HttpRequest,
    headers: &mut BTreeMap<String, String>,
) {
    let origin = header_case_insensitive(&req.headers, "origin");
    let allow_origin = if cors.origins.iter().any(|o| o == "*") {
        Some("*".to_string())
    } else if let Some(orig) = origin
        && cors.origins.iter().any(|o| o == orig)
    {
        Some(orig.to_string())
    } else {
        None
    };

    if let Some(allowed) = allow_origin {
        headers.insert("Access-Control-Allow-Origin".to_string(), allowed);
        if cors.credentials {
            headers.insert(
                "Access-Control-Allow-Credentials".to_string(),
                "true".to_string(),
            );
        }
        let methods = if cors.methods.is_empty() {
            "GET, POST, PUT, PATCH, DELETE, OPTIONS".to_string()
        } else {
            cors.methods.join(", ")
        };
        headers.insert("Access-Control-Allow-Methods".to_string(), methods);
        if !cors.headers.is_empty() {
            headers.insert(
                "Access-Control-Allow-Headers".to_string(),
                cors.headers.join(", "),
            );
        }
    }
}

fn extract_auth_scopes(call: &MirCallValue, out: &mut Vec<String>) {
    if let Some(s) = call.args.get("$0").and_then(JsonValue::as_str) {
        out.push(s.to_string());
    }
    if let Some(s) = call.args.get("scope").and_then(JsonValue::as_str) {
        out.push(s.to_string());
    }
    if let Some(arr) = call.args.get("scopes").and_then(JsonValue::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                out.push(s.to_string());
            }
        }
    }
}

fn parse_bind_source(slot: Option<&MirExtensionSlotValue>) -> Option<ApiBindSource> {
    match slot? {
        MirExtensionSlotValue::Prefixed { prefix, field } => match prefix.as_str() {
            "path" => Some(ApiBindSource::Path(field.clone())),
            "query" => Some(ApiBindSource::Query(field.clone())),
            "header" => Some(ApiBindSource::Header(field.clone())),
            "cookie" => Some(ApiBindSource::Cookie(field.clone())),
            _ => None,
        },
        MirExtensionSlotValue::Variant { variant } if variant == "body" => {
            Some(ApiBindSource::Body)
        }
        MirExtensionSlotValue::Literal(JsonValue::String(s)) if s == "body" => {
            Some(ApiBindSource::Body)
        }
        _ => None,
    }
}

fn bind_route_args(
    route: &ApiRoute,
    req: &HttpRequest,
    path_vars: &BTreeMap<String, String>,
) -> Result<Option<JsonValue>, String> {
    if route.op.params.is_empty() {
        return Ok(None);
    }
    let mut map = JsonMap::new();
    for param in &route.op.params {
        let Some(src) = route.bindings.get(&param.name) else {
            if param.required {
                return Err(format!(
                    "missing binding for required parameter '{}'",
                    param.name
                ));
            }
            continue;
        };

        let val = match src {
            ApiBindSource::Path(seg) => {
                let raw = path_vars
                    .get(seg)
                    .ok_or_else(|| format!("missing path parameter '{seg}'"))?;
                coerce_scalar_param(raw, &param.type_name)?
            }
            ApiBindSource::Query(key) => match req.query.get(key) {
                Some(raw) => coerce_scalar_param(raw, &param.type_name)?,
                None if !param.required => continue,
                None => return Err(format!("missing required query parameter '{key}'")),
            },
            ApiBindSource::Header(key) => match header_case_insensitive(&req.headers, key) {
                Some(raw) => coerce_scalar_param(raw, &param.type_name)?,
                None if !param.required => continue,
                None => return Err(format!("missing required header '{key}'")),
            },
            ApiBindSource::Cookie(key) => match req.cookies.get(key) {
                Some(raw) => coerce_scalar_param(raw, &param.type_name)?,
                None if !param.required => continue,
                None => return Err(format!("missing required cookie '{key}'")),
            },
            ApiBindSource::Body => {
                if req.body.trim().is_empty() {
                    if !param.required {
                        continue;
                    }
                    return Err(format!(
                        "missing JSON request body for parameter '{}'",
                        param.name
                    ));
                }
                serde_json::from_str::<JsonValue>(&req.body)
                    .map_err(|e| format!("invalid JSON body for '{}': {e}", param.name))?
            }
        };
        map.insert(param.name.clone(), val);
    }
    Ok(Some(JsonValue::Object(map)))
}

fn coerce_scalar_param(raw: &str, type_name: &str) -> Result<JsonValue, String> {
    let base = type_name.trim_end_matches('?');
    match base {
        "Int" | "I8" | "I16" | "I32" | "I64" | "U8" | "U16" | "U32" | "U64" => raw
            .parse::<i64>()
            .map(JsonValue::from)
            .map_err(|_| format!("expected integer for '{base}', got '{raw}'")),
        "Float" | "F32" | "F64" => raw
            .parse::<f64>()
            .map(JsonValue::from)
            .map_err(|_| format!("expected number for '{base}', got '{raw}'")),
        "Bool" => match raw {
            "true" | "1" => Ok(JsonValue::Bool(true)),
            "false" | "0" => Ok(JsonValue::Bool(false)),
            _ => Err(format!("expected boolean for 'Bool', got '{raw}'")),
        },
        _ => Ok(JsonValue::String(raw.to_string())),
    }
}

fn match_route_path(
    pattern: &[ApiPathSegment],
    actual: &[&str],
) -> Option<BTreeMap<String, String>> {
    if pattern.len() != actual.len() {
        return None;
    }
    let mut vars = BTreeMap::new();
    for (pat, seg) in pattern.iter().zip(actual.iter()) {
        match pat {
            ApiPathSegment::Literal(lit) => {
                if lit != seg {
                    return None;
                }
            }
            ApiPathSegment::Param(name) => {
                vars.insert(name.clone(), (*seg).to_string());
            }
        }
    }
    Some(vars)
}

fn parse_path_segments(full_path: &str) -> Vec<ApiPathSegment> {
    full_path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|seg| {
            if let Some(inner) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                ApiPathSegment::Param(inner.to_string())
            } else {
                ApiPathSegment::Literal(seg.to_string())
            }
        })
        .collect()
}

fn join_paths(prefix: &str, suffix: &str) -> String {
    let mut parts = Vec::new();
    for part in [prefix, suffix] {
        for seg in part.split('/') {
            if !seg.is_empty() {
                parts.push(seg);
            }
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

fn slot_as_str(slot: Option<&MirExtensionSlotValue>) -> Option<&str> {
    match slot? {
        MirExtensionSlotValue::Literal(JsonValue::String(s)) => Some(s.as_str()),
        MirExtensionSlotValue::Variant { variant } => Some(variant.as_str()),
        _ => None,
    }
}

fn header_case_insensitive<'a>(
    headers: &'a BTreeMap<String, String>,
    key: &str,
) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn json_response(status: u16, headers: BTreeMap<String, String>, body: JsonValue) -> HttpResponse {
    HttpResponse {
        status,
        headers,
        body: serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string()),
        body_base64: None,
    }
}

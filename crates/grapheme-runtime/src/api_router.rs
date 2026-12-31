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

/// Default fail-closed resolver: every auth-required request is rejected until
/// a real [`ApiAuthResolver`] is installed via [`ApiRouter::with_auth_resolver`].
#[derive(Debug, Default, Clone, Copy)]
struct FailClosedAuth;

impl ApiAuthResolver for FailClosedAuth {
    fn authenticate(&self, _req: &HttpRequest) -> Option<ApiPrincipal> {
        None
    }
}

/// Opt-in Bearer-token resolver for local / reference / test deployments.
///
/// Accepts `Authorization: Bearer <token>`:
/// - If `<token>` starts with `scopes:`, comma-separated scopes after the prefix
///   become the principal's scopes (e.g. `Bearer scopes:billing:read,billing:write`).
/// - Additional comma-separated scopes may also be supplied via `X-Scopes` when
///   a non-empty Bearer token is present.
///
/// This resolver trusts self-declared client scopes and must not be used as the
/// production default. Install it explicitly with [`ApiRouter::with_auth_resolver`].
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
    /// `RequestId` middleware inherited from the enclosing API / group scope.
    pub request_id: bool,
    /// `Cors` middleware inherited from the enclosing API / group scope.
    pub cors: Option<ApiCorsConfig>,
}

/// Compiled HTTP router constructed from a verified `syntax api` [`MirExtension`].
pub struct ApiRouter {
    pub name: String,
    pub target_store: String,
    pub base_path: String,
    pub request_id: bool,
    pub cors: Option<ApiCorsConfig>,
    pub routes: Vec<ApiRoute>,
    /// Verified `errors <Err> { Variant => status }` status map keyed by `(error type, variant)`.
    pub error_statuses: BTreeMap<(String, String), u16>,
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

        let mut collected = CollectedApi {
            request_id,
            cors: cors.clone(),
            routes,
            error_statuses,
        };
        collect_routes_and_middleware(
            &ext.items,
            &base_path,
            MiddlewareScope {
                request_id,
                cors: cors.clone(),
            },
            true,
            &mut collected,
        );
        request_id = collected.request_id;
        cors = collected.cors;
        routes = collected.routes;
        error_statuses = collected.error_statuses;

        routes.sort_by(|a, b| {
            route_specificity(b)
                .cmp(&route_specificity(a))
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.method.cmp(&b.method))
        });

        Ok(Self {
            name: ext.name.clone(),
            target_store,
            base_path,
            request_id,
            cors,
            routes,
            error_statuses,
            auth: Arc::new(FailClosedAuth),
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

        let req_method = req.method.to_ascii_lowercase();
        let req_segments: Vec<&str> = req.path.split('/').filter(|s| !s.is_empty()).collect();

        let mut matched_route: Option<(&ApiRoute, BTreeMap<String, String>)> = None;
        let mut allowed_methods: BTreeSet<String> = BTreeSet::new();

        for route in &self.routes {
            if let Some(captured) = match_route_path(&route.segments, &req_segments) {
                if route.method == req_method
                    || (req.method.eq_ignore_ascii_case("OPTIONS") && matched_route.is_none())
                {
                    matched_route = Some((route, captured));
                    if route.method == req_method {
                        break;
                    }
                }
                allowed_methods.insert(route.method.to_ascii_uppercase());
            }
        }

        let request_id = matched_route
            .as_ref()
            .map(|(route, _)| route.request_id)
            .unwrap_or(self.request_id);
        let cors = matched_route
            .as_ref()
            .and_then(|(route, _)| route.cors.as_ref())
            .or(self.cors.as_ref());

        if request_id {
            let rid = header_case_insensitive(&req.headers, "x-request-id")
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    let seq = self.next_req_id.fetch_add(1, Ordering::Relaxed);
                    format!("req-{seq}")
                });
            base_headers.insert("X-Request-Id".to_string(), rid);
        }

        if let Some(cors) = cors {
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
                let (status, variant) = self.map_error_status(route, &err);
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
        if route.access == Some(ApiAccessLevel::Internal) {
            return Err((
                403,
                "forbidden",
                "internal routes are not accessible on the public HTTP surface".to_string(),
            ));
        }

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

    fn map_error_status(&self, route: &ApiRoute, err: &RuntimeError) -> (u16, Option<String>) {
        let text = err.to_string();
        let mut candidates: Vec<(&(String, String), u16)> = self
            .error_statuses
            .iter()
            .filter(|((err_ty, _), _)| {
                route.op.throws.is_empty()
                    || route.op.throws.iter().any(|thrown| {
                        thrown == err_ty || thrown.rsplit("::").next() == Some(err_ty.as_str())
                    })
            })
            .map(|(key, status)| (key, *status))
            .collect();
        candidates.sort_by(|a, b| b.0.1.len().cmp(&a.0.1.len()).then_with(|| a.0.cmp(b.0)));

        for ((err_ty, variant), status) in candidates {
            let type_ok = route.op.throws.is_empty() || contains_error_token(&text, err_ty);
            if type_ok && contains_error_token(&text, variant) {
                return (status, Some(variant.clone()));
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
    #[serde(rename = "inputSchema")]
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
            t if t.starts_with("Id<") && t.ends_with('>') => "string",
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

#[derive(Clone)]
struct MiddlewareScope {
    request_id: bool,
    cors: Option<ApiCorsConfig>,
}

struct CollectedApi {
    request_id: bool,
    cors: Option<ApiCorsConfig>,
    routes: Vec<ApiRoute>,
    error_statuses: BTreeMap<(String, String), u16>,
}

fn collect_routes_and_middleware(
    items: &[MirExtensionItem],
    prefix: &str,
    mut scope: MiddlewareScope,
    is_root: bool,
    collected: &mut CollectedApi,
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
                        "RequestId" => {
                            scope.request_id = true;
                            if is_root {
                                collected.request_id = true;
                            }
                        }
                        "Cors" => {
                            let parsed = parse_cors_config(call);
                            scope.cors = Some(parsed.clone());
                            if is_root {
                                collected.cors = Some(parsed);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "group" => {
                let seg = slot_as_str(slots.get("prefix")).unwrap_or("");
                let nested = join_paths(prefix, seg);
                collect_routes_and_middleware(children, &nested, scope.clone(), false, collected);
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

                collected.routes.push(ApiRoute {
                    method,
                    path: full_path,
                    segments,
                    op: op.clone(),
                    access,
                    required_scopes,
                    bindings,
                    response_status,
                    request_id: scope.request_id,
                    cors: scope.cors.clone(),
                });
            }
            "errors" => {
                let err_ty = match slots.get("err") {
                    Some(MirExtensionSlotValue::Symbol(sym)) => Some(sym.symbol.clone()),
                    other => slot_as_str(other).map(ToString::to_string),
                };
                let Some(err_ty) = err_ty else {
                    continue;
                };
                let bare = err_ty.rsplit("::").next().unwrap_or(&err_ty).to_string();
                for entry in entries {
                    if let Some(key) = slot_as_str(Some(&entry.key))
                        && let MirExtensionSlotValue::Literal(JsonValue::Number(n)) = &entry.value
                        && let Some(code) = n.as_u64()
                        && (400..=599).contains(&code)
                    {
                        collected
                            .error_statuses
                            .insert((bare.clone(), key.to_string()), code as u16);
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
        if cors.credentials {
            origin
                .filter(|orig| !orig.is_empty())
                .map(ToString::to_string)
        } else {
            Some("*".to_string())
        }
    } else if let Some(orig) = origin
        && cors.origins.iter().any(|o| o == orig)
    {
        Some(orig.to_string())
    } else {
        None
    };

    if let Some(allowed) = allow_origin {
        let credentials_ok = cors.credentials && allowed != "*";
        headers.insert("Access-Control-Allow-Origin".to_string(), allowed.clone());
        if allowed != "*" {
            headers.insert("Vary".to_string(), "Origin".to_string());
        }
        if credentials_ok {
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
        "Int" | "I64" => parse_signed_in_range(raw, base, i64::MIN, i64::MAX),
        "I8" => parse_signed_in_range(raw, base, i8::MIN as i64, i8::MAX as i64),
        "I16" => parse_signed_in_range(raw, base, i16::MIN as i64, i16::MAX as i64),
        "I32" => parse_signed_in_range(raw, base, i32::MIN as i64, i32::MAX as i64),
        "U8" => parse_unsigned_in_range(raw, base, u8::MAX as u64),
        "U16" => parse_unsigned_in_range(raw, base, u16::MAX as u64),
        "U32" => parse_unsigned_in_range(raw, base, u32::MAX as u64),
        "U64" => parse_unsigned_in_range(raw, base, u64::MAX),
        "Float" | "F32" | "F64" => {
            let parsed = raw
                .parse::<f64>()
                .map_err(|_| format!("expected number for '{base}', got '{raw}'"))?;
            if !parsed.is_finite() {
                return Err(format!("expected finite number for '{base}', got '{raw}'"));
            }
            serde_json::Number::from_f64(parsed)
                .map(JsonValue::Number)
                .ok_or_else(|| format!("expected finite number for '{base}', got '{raw}'"))
        }
        "Bool" => match raw {
            "true" | "1" => Ok(JsonValue::Bool(true)),
            "false" | "0" => Ok(JsonValue::Bool(false)),
            _ => Err(format!("expected boolean for 'Bool', got '{raw}'")),
        },
        _ => Ok(JsonValue::String(raw.to_string())),
    }
}

fn parse_signed_in_range(raw: &str, base: &str, min: i64, max: i64) -> Result<JsonValue, String> {
    let parsed = raw
        .parse::<i64>()
        .map_err(|_| format!("expected integer for '{base}', got '{raw}'"))?;
    if parsed < min || parsed > max {
        return Err(format!(
            "integer '{raw}' is out of range for '{base}' ({min}..={max})"
        ));
    }
    Ok(JsonValue::from(parsed))
}

fn parse_unsigned_in_range(raw: &str, base: &str, max: u64) -> Result<JsonValue, String> {
    let parsed = raw
        .parse::<u64>()
        .map_err(|_| format!("expected unsigned integer for '{base}', got '{raw}'"))?;
    if parsed > max {
        return Err(format!(
            "integer '{raw}' is out of range for '{base}' (0..={max})"
        ));
    }
    Ok(JsonValue::from(parsed))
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
                vars.insert(name.clone(), percent_decode_path_param(seg));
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

fn route_specificity(route: &ApiRoute) -> (usize, usize, usize) {
    let literals = route
        .segments
        .iter()
        .filter(|seg| matches!(seg, ApiPathSegment::Literal(_)))
        .count();
    let params = route.segments.len().saturating_sub(literals);
    (literals, route.segments.len(), usize::MAX - params)
}

fn contains_error_token(text: &str, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let needle = token.as_bytes();
    let mut start = 0;
    while let Some(rel) = text[start..].find(token) {
        let idx = start + rel;
        let before_ok = idx == 0 || !is_error_token_char(bytes[idx - 1]);
        let after = idx + needle.len();
        let after_ok = after == bytes.len() || !is_error_token_char(bytes[after]);
        if before_ok && after_ok {
            return true;
        }
        start = idx + 1;
        if start >= text.len() {
            break;
        }
    }
    false
}

fn is_error_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn percent_decode_path_param(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(hex_lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2]))
        {
            out.push((hi << 4) | hex_lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn json_response(status: u16, headers: BTreeMap<String, String>, body: JsonValue) -> HttpResponse {
    HttpResponse {
        status,
        headers,
        body: serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string()),
        body_base64: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{CapabilityCall, HostCallError};
    use crate::store_session::StoreSession;
    use grapheme_artifact::{
        MirBlock, MirExtensionTarget, MirFunction, MirFunctionKind, MirInst, MirParam, MirProgram,
        MirResolvedSymbol, MirStore, MirStoreField, MirStoreFieldKind, MirTerminator,
        build_artifact_from_mir,
    };

    struct NoopHost;
    impl CapabilityHost for NoopHost {
        fn call(&mut self, call: &CapabilityCall) -> Result<JsonValue, HostCallError> {
            if call.args.get("message").and_then(JsonValue::as_str) == Some("auth-expired") {
                return Err(HostCallError::Fatal(
                    "ClaimError::AuthExpired: token expired".to_string(),
                ));
            }
            if call.args.get("message").and_then(JsonValue::as_str) == Some("spoof") {
                return Err(HostCallError::Fatal(
                    "OtherError::Nope: AuthExpired substring should not map".to_string(),
                ));
            }
            Ok(call.args.clone())
        }
    }

    fn lit(s: &str) -> MirExtensionSlotValue {
        MirExtensionSlotValue::Literal(JsonValue::String(s.to_string()))
    }

    fn variant(s: &str) -> MirExtensionSlotValue {
        MirExtensionSlotValue::Variant {
            variant: s.to_string(),
        }
    }

    fn op(
        symbol: &str,
        params: Vec<MirResolvedParam>,
        throws: Vec<String>,
    ) -> MirResolvedOperation {
        MirResolvedOperation {
            symbol: symbol.to_string(),
            decl_kind: "Query".to_string(),
            target: Some("Billing".to_string()),
            params,
            return_type: Some("String".to_string()),
            throws,
            capabilities: vec![],
        }
    }

    fn clause(
        name: &str,
        slots: BTreeMap<String, MirExtensionSlotValue>,
        children: Vec<MirExtensionItem>,
        entries: Vec<grapheme_artifact::MirExtensionMapEntry>,
    ) -> MirExtensionItem {
        MirExtensionItem::Clause {
            clause: name.to_string(),
            slots,
            children,
            entries,
            span: None,
        }
    }

    fn expose(
        method: &str,
        path: &str,
        operation: MirResolvedOperation,
        children: Vec<MirExtensionItem>,
    ) -> MirExtensionItem {
        clause(
            "expose",
            BTreeMap::from([
                (
                    "op".to_string(),
                    MirExtensionSlotValue::Operation(operation),
                ),
                ("method".to_string(), variant(method)),
                ("path".to_string(), lit(path)),
            ]),
            children,
            vec![],
        )
    }

    fn access(level: &str) -> MirExtensionItem {
        clause(
            "access",
            BTreeMap::from([("level".to_string(), variant(level))]),
            vec![],
            vec![],
        )
    }

    fn require_auth(scope: &str) -> MirExtensionItem {
        clause(
            "require",
            BTreeMap::from([(
                "guard".to_string(),
                MirExtensionSlotValue::Call(MirCallValue {
                    call: "Auth".to_string(),
                    args: BTreeMap::from([(
                        "$0".to_string(),
                        JsonValue::String(scope.to_string()),
                    )]),
                }),
            )]),
            vec![],
            vec![],
        )
    }

    fn bind_path(param: &str, seg: &str) -> MirExtensionItem {
        clause(
            "bind",
            BTreeMap::from([
                ("param".to_string(), lit(param)),
                (
                    "source".to_string(),
                    MirExtensionSlotValue::Prefixed {
                        prefix: "path".to_string(),
                        field: seg.to_string(),
                    },
                ),
            ]),
            vec![],
            vec![],
        )
    }

    fn api_ext(items: Vec<MirExtensionItem>) -> MirExtension {
        MirExtension {
            schema: "grapheme-ext/1".to_string(),
            keyword: "api".to_string(),
            name: "BillingApi".to_string(),
            target: Some(MirExtensionTarget {
                name: "Billing".to_string(),
                kind: "Store".to_string(),
            }),
            headers: BTreeMap::from([("at".to_string(), lit("/v1"))]),
            items,
            entries: vec![],
            verify: Some("check_api".to_string()),
            span: None,
        }
    }

    fn query_fn(name: &str, params: Vec<MirParam>) -> MirFunction {
        MirFunction {
            name: name.to_string(),
            kind: MirFunctionKind::Query,
            params,
            retry_config: None,
            timeout_config: None,
            intent_config: None,
            loop_config: None,
            store: Some("Billing".to_string()),
            database: None,
            from_states: BTreeMap::new(),
            span: None,
            throws: vec![],
            return_on: vec![],
            body: None,
            blocks: vec![MirBlock {
                id: 0,
                instructions: vec![MirInst::Call {
                    module: Some("core".to_string()),
                    op: "echo".to_string(),
                    capability: grapheme_artifact::Capability::from_module_op("core", "echo"),
                    arg_count: 0,
                    args: JsonValue::Object(JsonMap::new()),
                    stores_state: true,
                }],
                terminator: MirTerminator::ReturnState,
            }],
        }
    }

    fn session_for(functions: Vec<MirFunction>) -> StoreSession {
        let mir = MirProgram {
            functions,
            capabilities: vec![grapheme_artifact::Capability::from_module_op(
                "core", "echo",
            )],
            stores: vec![MirStore {
                name: "Billing".to_string(),
                fields: vec![MirStoreField {
                    name: "count".to_string(),
                    kind: MirStoreFieldKind::Plain,
                    type_name: "Int".to_string(),
                    value: json!(0),
                    lifecycle: None,
                }],
            }],
            views: vec![],
            ui_glyphs: vec![],
            errors: vec![],
            consts: vec![],
            themes: vec![],
            named_styles: vec![],
            databases: vec![],
            extensions: vec![],
        };
        let artifact = build_artifact_from_mir(&mir, Some(&mir.functions[0].name)).unwrap();
        StoreSession::new(artifact).expect("session")
    }

    fn req(method: &str, path: &str) -> HttpRequest {
        HttpRequest {
            method: method.to_string(),
            raw_path: path.to_string(),
            path: path.to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            cookies: BTreeMap::new(),
            body: String::new(),
        }
    }

    #[test]
    fn default_auth_is_fail_closed_and_internal_is_enforced() {
        let ext = api_ext(vec![
            expose(
                "get",
                "/secret",
                op("Health", vec![], vec![]),
                vec![require_auth("billing:read")],
            ),
            expose(
                "get",
                "/internal",
                op("Health", vec![], vec![]),
                vec![access("internal")],
            ),
        ]);
        let router = ApiRouter::from_mir_extension(&ext).unwrap();
        let mut session = session_for(vec![query_fn("Health", vec![])]);
        let mut host = NoopHost;

        let mut authed = req("GET", "/v1/secret");
        authed.headers.insert(
            "Authorization".to_string(),
            "Bearer scopes:billing:read".to_string(),
        );
        let denied = router.dispatch(&mut session, &authed, &mut host);
        assert_eq!(denied.status, 401, "{}", denied.body);

        let internal = router.dispatch(&mut session, &req("GET", "/v1/internal"), &mut host);
        assert_eq!(internal.status, 403, "{}", internal.body);

        let opened = router.with_auth_resolver(Arc::new(BearerHeaderAuth));
        let allowed = opened.dispatch(&mut session, &authed, &mut host);
        assert_ne!(allowed.status, 401, "{}", allowed.body);
    }

    #[test]
    fn group_middleware_does_not_leak_or_overwrite_api_cors() {
        let ext = api_ext(vec![
            clause(
                "use",
                BTreeMap::from([(
                    "middleware".to_string(),
                    MirExtensionSlotValue::Call(MirCallValue {
                        call: "Cors".to_string(),
                        args: BTreeMap::from([(
                            "origins".to_string(),
                            json!(["https://app.example.com"]),
                        )]),
                    }),
                )]),
                vec![],
                vec![],
            ),
            expose(
                "get",
                "/health",
                op("Health", vec![], vec![]),
                vec![access("public")],
            ),
            clause(
                "group",
                BTreeMap::from([("prefix".to_string(), lit("/admin"))]),
                vec![
                    clause(
                        "use",
                        BTreeMap::from([(
                            "middleware".to_string(),
                            MirExtensionSlotValue::Call(MirCallValue {
                                call: "RequestId".to_string(),
                                args: BTreeMap::new(),
                            }),
                        )]),
                        vec![],
                        vec![],
                    ),
                    clause(
                        "use",
                        BTreeMap::from([(
                            "middleware".to_string(),
                            MirExtensionSlotValue::Call(MirCallValue {
                                call: "Cors".to_string(),
                                args: BTreeMap::from([(
                                    "origins".to_string(),
                                    json!(["https://admin.example.com"]),
                                )]),
                            }),
                        )]),
                        vec![],
                        vec![],
                    ),
                    expose(
                        "get",
                        "/ping",
                        op("Health", vec![], vec![]),
                        vec![access("public")],
                    ),
                ],
                vec![],
            ),
        ]);
        let router = ApiRouter::from_mir_extension(&ext).unwrap();
        assert_eq!(
            router.cors.as_ref().map(|c| c.origins.clone()),
            Some(vec!["https://app.example.com".to_string()])
        );
        let health = router
            .routes
            .iter()
            .find(|r| r.path == "/v1/health")
            .unwrap();
        let admin = router
            .routes
            .iter()
            .find(|r| r.path == "/v1/admin/ping")
            .unwrap();
        assert!(!health.request_id);
        assert!(admin.request_id);
        assert_eq!(
            health.cors.as_ref().unwrap().origins,
            vec!["https://app.example.com".to_string()]
        );
        assert_eq!(
            admin.cors.as_ref().unwrap().origins,
            vec!["https://admin.example.com".to_string()]
        );

        let mut session = session_for(vec![query_fn("Health", vec![])]);
        let mut host = NoopHost;
        let mut health_req = req("GET", "/v1/health");
        health_req
            .headers
            .insert("Origin".to_string(), "https://app.example.com".to_string());
        let health_res = router.dispatch(&mut session, &health_req, &mut host);
        assert!(!health_res.headers.contains_key("X-Request-Id"));
        assert_eq!(
            health_res
                .headers
                .get("Access-Control-Allow-Origin")
                .map(String::as_str),
            Some("https://app.example.com")
        );
        assert_eq!(
            health_res.headers.get("Vary").map(String::as_str),
            Some("Origin")
        );
    }

    #[test]
    fn static_route_wins_over_earlier_dynamic_route() {
        let ext = api_ext(vec![
            expose(
                "get",
                "/{id}",
                op(
                    "GetById",
                    vec![MirResolvedParam {
                        name: "id".to_string(),
                        type_name: "String".to_string(),
                        required: true,
                    }],
                    vec![],
                ),
                vec![access("public"), bind_path("id", "id")],
            ),
            expose(
                "get",
                "/me",
                op("Health", vec![], vec![]),
                vec![access("public")],
            ),
        ]);
        let router = ApiRouter::from_mir_extension(&ext).unwrap();
        assert_eq!(router.routes[0].path, "/v1/me");
        let mut session = session_for(vec![
            query_fn(
                "GetById",
                vec![MirParam {
                    name: "id".to_string(),
                    type_name: Some("String".to_string()),
                    default: None,
                    required: true,
                    is_mut: false,
                    is_ref: false,
                }],
            ),
            query_fn("Health", vec![]),
        ]);
        let mut host = NoopHost;
        let res = router.dispatch(&mut session, &req("GET", "/v1/me"), &mut host);
        assert_eq!(res.status, 200, "{}", res.body);
    }

    #[test]
    fn error_status_mapping_is_scoped_and_token_safe() {
        let ext = api_ext(vec![
            expose(
                "get",
                "/fail",
                op("Fail", vec![], vec!["ClaimError".to_string()]),
                vec![access("public")],
            ),
            clause(
                "errors",
                BTreeMap::from([(
                    "err".to_string(),
                    MirExtensionSlotValue::Symbol(MirResolvedSymbol {
                        symbol: "ClaimError".to_string(),
                        decl_kind: "Error".to_string(),
                        variants: vec!["Auth".to_string(), "AuthExpired".to_string()],
                    }),
                )]),
                vec![],
                vec![
                    grapheme_artifact::MirExtensionMapEntry {
                        key: lit("Auth"),
                        value: MirExtensionSlotValue::Literal(json!(401)),
                        span: None,
                    },
                    grapheme_artifact::MirExtensionMapEntry {
                        key: lit("AuthExpired"),
                        value: MirExtensionSlotValue::Literal(json!(419)),
                        span: None,
                    },
                ],
            ),
        ]);
        let router = ApiRouter::from_mir_extension(&ext).unwrap();
        assert_eq!(
            router
                .error_statuses
                .get(&("ClaimError".to_string(), "AuthExpired".to_string())),
            Some(&419)
        );

        let mut session = session_for(vec![query_fn("Fail", vec![])]);
        let mut host = NoopHost;
        let mut expired = req("GET", "/v1/fail");
        expired
            .query
            .insert("message".to_string(), "auth-expired".to_string());
        // Query uses core.echo with empty args in this fixture; drive mapping helpers directly.
        let (status, variant) = router.map_error_status(
            router.routes.iter().find(|r| r.path == "/v1/fail").unwrap(),
            &RuntimeError::RuntimeError("ClaimError::AuthExpired: token expired".to_string()),
        );
        assert_eq!(status, 419);
        assert_eq!(variant.as_deref(), Some("AuthExpired"));

        let (spoof_status, spoof_variant) = router.map_error_status(
            router.routes.iter().find(|r| r.path == "/v1/fail").unwrap(),
            &RuntimeError::RuntimeError(
                "OtherError::Nope: AuthExpiredSuffix is unrelated".to_string(),
            ),
        );
        assert_eq!(spoof_status, 500);
        assert_eq!(spoof_variant, None);

        let _ = router.dispatch(&mut session, &expired, &mut host);
    }

    #[test]
    fn scalar_params_reject_nan_inf_and_negative_unsigned() {
        assert!(coerce_scalar_param("NaN", "Float").is_err());
        assert!(coerce_scalar_param("inf", "F64").is_err());
        assert!(coerce_scalar_param("-1", "U8").is_err());
        assert!(coerce_scalar_param("256", "U8").is_err());
        assert!(coerce_scalar_param("128", "I8").is_err());
        assert_eq!(coerce_scalar_param("255", "U8").unwrap(), json!(255));
        assert_eq!(coerce_scalar_param("1.5", "Float").unwrap(), json!(1.5));
    }

    #[test]
    fn cors_star_does_not_combine_with_credentials_and_path_params_decode() {
        let cors = ApiCorsConfig {
            origins: vec!["*".to_string()],
            methods: vec![],
            headers: vec![],
            credentials: true,
        };
        let mut headers = BTreeMap::new();
        let mut request = req("GET", "/v1/health");
        request
            .headers
            .insert("Origin".to_string(), "https://app.example.com".to_string());
        apply_cors_headers(&cors, &request, &mut headers);
        assert_eq!(
            headers
                .get("Access-Control-Allow-Origin")
                .map(String::as_str),
            Some("https://app.example.com")
        );
        assert_eq!(
            headers
                .get("Access-Control-Allow-Credentials")
                .map(String::as_str),
            Some("true")
        );
        assert_ne!(
            headers
                .get("Access-Control-Allow-Origin")
                .map(String::as_str),
            Some("*")
        );

        let captured = match_route_path(
            &[
                ApiPathSegment::Literal("v1".to_string()),
                ApiPathSegment::Param("id".to_string()),
            ],
            &["v1", "a%2Fb"],
        )
        .unwrap();
        assert_eq!(captured.get("id").map(String::as_str), Some("a/b"));
    }

    #[test]
    fn mcp_projection_uses_input_schema_and_maps_id_to_string() {
        let ext = MirExtension {
            schema: "grapheme-ext/1".to_string(),
            keyword: "mcp".to_string(),
            name: "BillingTools".to_string(),
            target: Some(MirExtensionTarget {
                name: "Billing".to_string(),
                kind: "Store".to_string(),
            }),
            headers: BTreeMap::new(),
            items: vec![clause(
                "expose",
                BTreeMap::from([
                    (
                        "op".to_string(),
                        MirExtensionSlotValue::Operation(MirResolvedOperation {
                            symbol: "GetClaim".to_string(),
                            decl_kind: "Query".to_string(),
                            target: Some("Billing".to_string()),
                            params: vec![MirResolvedParam {
                                name: "id".to_string(),
                                type_name: "Id<Claim>".to_string(),
                                required: true,
                            }],
                            return_type: Some("Claim?".to_string()),
                            throws: vec![],
                            capabilities: vec![],
                        }),
                    ),
                    ("role".to_string(), variant("tool")),
                    ("name".to_string(), lit("get_claim")),
                ]),
                vec![],
                vec![],
            )],
            entries: vec![],
            verify: None,
            span: None,
        };
        let projection = McpCatalogProjection::from_mir_extension(&ext).unwrap();
        let encoded = serde_json::to_value(&projection.tools[0]).unwrap();
        assert!(encoded.get("inputSchema").is_some(), "{encoded}");
        assert!(encoded.get("input_schema").is_none(), "{encoded}");
        assert_eq!(
            projection.tools[0].input_schema["properties"]["id"]["type"],
            json!("string")
        );
    }
}

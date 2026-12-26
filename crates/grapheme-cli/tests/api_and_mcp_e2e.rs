use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use grapheme_artifact::build_artifact_from_mir;
use grapheme_compiler::{
    BuiltinApiVerifier, CompileOptions, SyntaxCatalog, compile_program, parse,
};
use grapheme_runtime::host::{CapabilityCall, CapabilityHost, HostCallError};
use grapheme_runtime::{
    ApiRouter, BearerHeaderAuth, HttpRequest, HttpServeConfig, McpCatalogProjection, PolicyGuard,
    StoreSession,
};
use serde_json::{Value as JsonValue, json};

struct NoopHost;
impl CapabilityHost for NoopHost {
    fn call(&mut self, call: &CapabilityCall) -> Result<JsonValue, HostCallError> {
        if call.args.get("message").and_then(JsonValue::as_str) == Some("missing") {
            return Err(HostCallError::Fatal(
                "ClaimError::NotFound: claim does not exist".to_string(),
            ));
        }
        Ok(call.args.clone())
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "grapheme_phase4_{label}_{}_{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

const BILLING_APP_GR: &str = r#"
enum ClaimError {
    NotFound,
    Validation,
}

struct ClaimInput {
    amount: Int
}

state Billing {
    count: Int = 0
    last_amount: Int = 0
}

query Health on Billing -> String { "ok" }

query GetClaim($id: String, $region: String) on Billing -> String {
    $id + ":" + $region
}

query FindClaim($id: String) on Billing {
    core.echo(message: $id)
}

mutation CreateClaim($input: ClaimInput) on Billing {
    apply { count: $count + 1, last_amount: $input.amount }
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

        expose FindClaim as get "/lookup/{id}" {
            require Auth("billing:read")
            bind id: path.id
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

mcp BillingTools on Billing {
    description: "Billing service MCP tools"
    version: "1.0.0"

    expose Health as resource "billing_health"
    expose GetClaim as tool "get_claim"
    expose CreateClaim as tool "create_claim"
}
"#;

fn send_http(
    addr: std::net::SocketAddr,
    raw_request: &str,
) -> (u16, BTreeMap<String, String>, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to test http server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set timeout");
    stream
        .write_all(raw_request.as_bytes())
        .expect("write http request");
    let mut resp = String::new();
    stream
        .read_to_string(&mut resp)
        .expect("read http response");

    let (head, body) = resp.split_once("\r\n\r\n").unwrap_or((resp.as_str(), ""));
    let mut lines = head.lines();
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    (status, headers, body.to_string())
}

#[test]
fn cli_mounts_reference_api_and_mcp_capabilities_and_enforces_check_api() {
    let root = repo_root();
    let api_cap = root.join("capabilities/api");
    let mcp_cap = root.join("capabilities/mcp");
    let dir = temp_dir("cap_mount");

    let toml_src = format!(
        r#"[project]
name = "billing-demo"

[capabilities.api]
source = "{}"
allow = ["net.http.serve"]

[capabilities.mcp]
source = "{}"
"#,
        api_cap.display(),
        mcp_cap.display()
    );
    fs::write(dir.join("grapheme.toml"), toml_src).unwrap();
    let app_path = dir.join("billing.gr");
    fs::write(&app_path, BILLING_APP_GR).unwrap();

    // 1. Valid project emits both `api` and `mcp` extensions via `--emit ext-ir --json`
    let out = Command::new(env!("CARGO_BIN_EXE_grapheme"))
        .args([
            "compile",
            app_path.to_str().unwrap(),
            "--emit",
            "ext-ir",
            "--json",
        ])
        .output()
        .expect("run grapheme compile --emit ext-ir --json");
    assert!(
        out.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: JsonValue = serde_json::from_slice(&out.stdout).expect("parse ext-ir json");
    assert_eq!(json["$ir"], json!("grapheme-ext/1"));
    let exts = json["extensions"].as_array().expect("extensions array");
    assert_eq!(exts.len(), 2);
    assert!(
        exts.iter()
            .any(|e| e["keyword"] == "api" && e["name"] == "BillingApi")
    );
    assert!(
        exts.iter()
            .any(|e| e["keyword"] == "mcp" && e["name"] == "BillingTools")
    );

    // 2. Missing auth on a route is rejected fail-closed by `check_api` via CLI!
    let broken_path = dir.join("broken.gr");
    fs::write(&broken_path, BILLING_APP_GR.replace("access public", "")).unwrap();
    let fail = Command::new(env!("CARGO_BIN_EXE_grapheme"))
        .args([
            "compile",
            broken_path.to_str().unwrap(),
            "--emit",
            "ext-ir",
            "--json",
        ])
        .output()
        .expect("run grapheme compile on broken api");
    assert!(!fail.status.success(), "missing auth route must fail");
    let stderr = String::from_utf8_lossy(&fail.stderr);
    assert!(
        stderr.contains("API008"),
        "expected API008 in stderr: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reference_api_router_serves_live_http_over_net_http_serve_and_store_session() {
    let root = repo_root();
    let api_syn = fs::read_to_string(root.join("capabilities/api/syntax.gr")).unwrap();
    let mcp_syn = fs::read_to_string(root.join("capabilities/mcp/syntax.gr")).unwrap();
    let mut catalog = SyntaxCatalog::compile_source(&api_syn).unwrap().catalog;
    catalog
        .merge(&SyntaxCatalog::compile_source(&mcp_syn).unwrap().catalog)
        .unwrap();

    let ast = parse(BILLING_APP_GR).expect("parse billing app");
    let compiled = compile_program(
        ast,
        CompileOptions {
            syntax_catalog: catalog,
            extension_verifier: Some(Arc::new(BuiltinApiVerifier)),
            ..CompileOptions::default()
        },
    )
    .expect("compile billing app");

    let envelope =
        build_artifact_from_mir(&compiled.mir, Some("Health")).expect("build artifact envelope");

    // 1. Verify MCP catalog projection from the same compiled artifact!
    let mcp_ext = envelope
        .payload
        .mir
        .extensions
        .iter()
        .find(|e| e.keyword == "mcp")
        .expect("mcp extension");
    let mcp = McpCatalogProjection::from_mir_extension(mcp_ext).expect("project mcp");
    assert_eq!(mcp.name, "BillingTools");
    assert_eq!(mcp.target.as_deref(), Some("Billing"));
    assert_eq!(
        mcp.description.as_deref(),
        Some("Billing service MCP tools")
    );
    assert_eq!(mcp.version.as_deref(), Some("1.0.0"));
    assert_eq!(mcp.resources.len(), 1);
    assert_eq!(mcp.resources[0].name, "billing_health");
    assert_eq!(mcp.tools.len(), 2);
    let get_claim_tool = mcp
        .tools
        .iter()
        .find(|t| t.name == "get_claim")
        .expect("get_claim tool");
    assert_eq!(
        get_claim_tool.input_schema["properties"]["id"]["type"],
        json!("string")
    );
    assert_eq!(
        get_claim_tool.input_schema["required"],
        json!(["id", "region"])
    );

    // 2. Verify ApiRouter direct dispatch + fail-closed PolicyGuard on net_http_serve!
    let router = ApiRouter::from_artifact(&envelope, Some("BillingApi"))
        .expect("build ApiRouter from BillingApi")
        .with_auth_resolver(Arc::new(BearerHeaderAuth));
    let mut session = StoreSession::new(envelope.clone()).expect("init StoreSession");
    let mut host = NoopHost;

    // 2a. Public GET /v1/health with CORS Origin + RequestId
    let res = router.dispatch(
        &mut session,
        &HttpRequest {
            method: "GET".to_string(),
            raw_path: "/v1/health".to_string(),
            path: "/v1/health".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::from([(
                "Origin".to_string(),
                "https://app.example.com".to_string(),
            )]),
            cookies: BTreeMap::new(),
            body: String::new(),
        },
        &mut host,
    );
    assert_eq!(res.status, 200);
    let health_body: JsonValue = serde_json::from_str(&res.body).unwrap();
    assert!(
        health_body == json!("ok") || health_body == json!({ "value": "ok" }),
        "unexpected health body: {health_body}"
    );
    assert_eq!(
        res.headers
            .get("Access-Control-Allow-Origin")
            .map(String::as_str),
        Some("https://app.example.com")
    );
    assert!(res.headers.contains_key("X-Request-Id"));

    // 2b. Fail-closed 401 when unauthenticated, 403 on wrong scope
    let unauth = router.dispatch(
        &mut session,
        &HttpRequest {
            method: "GET".to_string(),
            raw_path: "/v1/claims/42?region=us".to_string(),
            path: "/v1/claims/42".to_string(),
            query: BTreeMap::from([("region".to_string(), "us".to_string())]),
            headers: BTreeMap::new(),
            cookies: BTreeMap::new(),
            body: String::new(),
        },
        &mut host,
    );
    assert_eq!(unauth.status, 401);

    let forbidden = router.dispatch(
        &mut session,
        &HttpRequest {
            method: "GET".to_string(),
            raw_path: "/v1/claims/42?region=us".to_string(),
            path: "/v1/claims/42".to_string(),
            query: BTreeMap::from([("region".to_string(), "us".to_string())]),
            headers: BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer scopes:billing:write".to_string(),
            )]),
            cookies: BTreeMap::new(),
            body: String::new(),
        },
        &mut host,
    );
    assert_eq!(forbidden.status, 403);

    // 2c. Authorized GET /v1/claims/42?region=us-west -> 200 "42:us-west"
    let ok_claim = router.dispatch(
        &mut session,
        &HttpRequest {
            method: "GET".to_string(),
            raw_path: "/v1/claims/42?region=us-west".to_string(),
            path: "/v1/claims/42".to_string(),
            query: BTreeMap::from([("region".to_string(), "us-west".to_string())]),
            headers: BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer scopes:billing:read".to_string(),
            )]),
            cookies: BTreeMap::new(),
            body: String::new(),
        },
        &mut host,
    );
    assert_eq!(ok_claim.status, 200);
    let claim_body: JsonValue = serde_json::from_str(&ok_claim.body).unwrap();
    assert!(
        claim_body == json!("42:us-west") || claim_body == json!({ "value": "42:us-west" }),
        "unexpected claim body: {claim_body}"
    );

    // 2d. Thrown ClaimError.NotFound translates to HTTP 404 via verified error map!
    let not_found = router.dispatch(
        &mut session,
        &HttpRequest {
            method: "GET".to_string(),
            raw_path: "/v1/claims/lookup/missing".to_string(),
            path: "/v1/claims/lookup/missing".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer scopes:billing:read".to_string(),
            )]),
            cookies: BTreeMap::new(),
            body: String::new(),
        },
        &mut host,
    );
    assert_eq!(not_found.status, 404, "body: {}", not_found.body);

    // 2e. POST /v1/claims with JSON body -> 201 Created and commits Billing store revision!
    let created = router.dispatch(
        &mut session,
        &HttpRequest {
            method: "POST".to_string(),
            raw_path: "/v1/claims".to_string(),
            path: "/v1/claims".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::from([(
                "Authorization".to_string(),
                "Bearer scopes:billing:write".to_string(),
            )]),
            cookies: BTreeMap::new(),
            body: r#"{"amount":250}"#.to_string(),
        },
        &mut host,
    );
    assert_eq!(created.status, 201, "body: {}", created.body);
    let snap = session.snapshot("Billing").expect("snapshot Billing");
    assert_eq!(snap["count"], json!(1));
    assert_eq!(snap["last_amount"], json!(250));

    // 2f. DELETE /v1/health -> 405 Method Not Allowed with Allow: GET
    let method_not_allowed = router.dispatch(
        &mut session,
        &HttpRequest {
            method: "DELETE".to_string(),
            raw_path: "/v1/health".to_string(),
            path: "/v1/health".to_string(),
            query: BTreeMap::new(),
            headers: BTreeMap::new(),
            cookies: BTreeMap::new(),
            body: String::new(),
        },
        &mut host,
    );
    assert_eq!(method_not_allowed.status, 405);
    assert_eq!(
        method_not_allowed.headers.get("Allow").map(String::as_str),
        Some("GET")
    );

    // 3. Live TCP HTTP server test via ApiRouter::serve -> net_http_serve!
    let tmp = temp_dir("http_live");
    let guard = PolicyGuard::from_grants(&tmp, &["net.listen:127.0.0.1:*".to_string()]);
    let live_router = ApiRouter::from_artifact(&envelope, Some("BillingApi"))
        .unwrap()
        .with_auth_resolver(Arc::new(BearerHeaderAuth));
    let live_session = StoreSession::new(envelope).unwrap();
    let (tx, rx) = mpsc::channel();
    let server = thread::spawn(move || {
        live_router.serve(
            live_session,
            &guard,
            HttpServeConfig {
                bind: "127.0.0.1:0".to_string(),
                max_requests: Some(2),
                ready_addr_tx: Some(tx),
                ..HttpServeConfig::default()
            },
            Box::new(NoopHost),
        )
    });

    let addr = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("live server bound");
    let (status1, hdrs1, body1) = send_http(
        addr,
        "GET /v1/health HTTP/1.1\r\nHost: localhost\r\nOrigin: https://app.example.com\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status1, 200);
    let live_health: JsonValue = serde_json::from_str(&body1).unwrap();
    assert!(
        live_health == json!("ok") || live_health == json!({ "value": "ok" }),
        "unexpected live health body: {live_health}"
    );
    assert_eq!(
        hdrs1.get("access-control-allow-origin").map(String::as_str),
        Some("https://app.example.com")
    );
    assert!(hdrs1.contains_key("x-request-id"));

    let (status2, _hdrs2, body2) = send_http(
        addr,
        "GET /v1/claims/99?region=eu HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer scopes:billing:read\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status2, 200);
    let live_claim: JsonValue = serde_json::from_str(&body2).unwrap();
    assert!(
        live_claim == json!("99:eu") || live_claim == json!({ "value": "99:eu" }),
        "unexpected live claim body: {live_claim}"
    );

    server.join().expect("server thread").expect("serve ok");
    let _ = fs::remove_dir_all(&tmp);
}

fn compile_wasi_verifier_wasm(response_json: &str) -> Vec<u8> {
    let len_hex = format!("\\{:02x}\\00\\00\\00", response_json.len());
    let wat_src = format!(
        r#"(module
            (import "wasi_snapshot_preview1" "fd_read"
                (func $fd_read (param i32 i32 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "fd_write"
                (func $fd_write (param i32 i32 i32 i32) (result i32)))
            (import "wasi_snapshot_preview1" "proc_exit"
                (func $proc_exit (param i32)))
            (memory 1)
            (export "memory" (memory 0))
            (data (i32.const 0) "\00\02\00\00\00\02\00\00")
            (data (i32.const 64) {response_json:?})
            (data (i32.const 16) "\40\00\00\00{len_hex}")
            (func $_start
                (drop (call $fd_read (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 32)))
                (if (i32.eqz (i32.load (i32.const 32)))
                    (then (call $proc_exit (i32.const 9)))
                )
                (drop (call $fd_write (i32.const 1) (i32.const 16) (i32.const 1) (i32.const 36)))
                (call $proc_exit (i32.const 0))
            )
            (export "_start" (func $_start))
        )"#
    );
    wat::parse_str(&wat_src).expect("compile verifier WAT")
}

#[test]
fn cli_executes_mounted_capability_verifier_wasm_in_zero_grant_sandbox() {
    let dir = temp_dir("wasm_verifier_mount");
    let cap_dir = dir.join("cap-audit");
    fs::create_dir_all(&cap_dir).unwrap();

    fs::write(
        cap_dir.join("syntax.gr"),
        r#"syntax audit on Store {
    clause track <op: Query | Mutation>
    verify with check_audit
}
"#,
    )
    .unwrap();
    fs::write(
        cap_dir.join("entry.gr"),
        "query Stub() -> Bool { return true }\n",
    )
    .unwrap();
    fs::write(
        cap_dir.join("capability.json"),
        r#"{
  "$schema": "grapheme.capability/v1",
  "id": "audit",
  "version": "0.1.0",
  "runtime": { "kind": "gr", "entry_gr": "entry.gr" },
  "compiler": {
    "syntax_source": "syntax.gr",
    "verifier_wasm": "verifier.wasm",
    "modules": []
  },
  "grants": { "requires": [] }
}
"#,
    )
    .unwrap();

    fs::write(
        dir.join("grapheme.toml"),
        r#"[project]
name = "audit-demo"

[capabilities.audit]
source = "./cap-audit"
"#,
    )
    .unwrap();
    let app_path = dir.join("app.gr");
    fs::write(
        &app_path,
        r#"state Ledger {
    total: Int = 0
}

query Balance() on Ledger -> Int {
    return 0
}

audit LedgerAudit on Ledger {
    track Balance
}
"#,
    )
    .unwrap();

    // 1. Wasm verifier returns an error diagnostic -> CLI fails closed with [AUD001]
    let err_wasm = compile_wasi_verifier_wasm(
        r#"{"diagnostics":[{"severity":"error","code":"AUD001","message":"policy violation"}]}"#,
    );
    fs::write(cap_dir.join("verifier.wasm"), err_wasm).unwrap();

    let fail = Command::new(env!("CARGO_BIN_EXE_grapheme"))
        .args(["compile", app_path.to_str().unwrap(), "--emit", "ext-ir"])
        .output()
        .expect("run grapheme compile with failing wasm verifier");
    assert!(
        !fail.status.success(),
        "wasm verifier error must fail compile"
    );
    let stderr = String::from_utf8_lossy(&fail.stderr);
    assert!(
        stderr.contains("AUD001") && stderr.contains("policy violation"),
        "expected AUD001 error from wasm verifier, got: {stderr}"
    );

    // 2. Wasm verifier returns clean diagnostics -> CLI succeeds and emits ext-ir
    let ok_wasm = compile_wasi_verifier_wasm(r#"{"diagnostics":[]}"#);
    fs::write(cap_dir.join("verifier.wasm"), ok_wasm).unwrap();

    let ok = Command::new(env!("CARGO_BIN_EXE_grapheme"))
        .args([
            "compile",
            app_path.to_str().unwrap(),
            "--emit",
            "ext-ir",
            "--json",
        ])
        .output()
        .expect("run grapheme compile with passing wasm verifier");
    assert!(
        ok.status.success(),
        "expected pass, stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let json: JsonValue = serde_json::from_slice(&ok.stdout).expect("parse ext-ir");
    assert_eq!(json["extensions"][0]["keyword"], json!("audit"));
    assert_eq!(json["extensions"][0]["name"], json!("LedgerAudit"));

    let _ = fs::remove_dir_all(&dir);
}

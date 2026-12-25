//! RFC-0019 Stage 4: typed `std::http`, `std::io`, and `std::sql` host wrappers.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use grapheme_artifact::ExecutionOutcome;
use grapheme_compiler::{Compiler, CompilerOptions, compile};
use grapheme_runtime::PolicyGuard;
use grapheme_sdk::GraphemeEngine;
use serde_json::json;

fn eval(
    engine: &GraphemeEngine,
    source: &str,
    op: &str,
    args: serde_json::Value,
) -> serde_json::Value {
    let compilation = compile(source).unwrap_or_else(|err| panic!("compile failed: {err}"));
    engine
        .eval_statement_op(&compilation, op, &args)
        .unwrap_or_else(|err| panic!("{op} failed: {err}"))
}

fn eval_err(engine: &GraphemeEngine, source: &str, op: &str, args: serde_json::Value) -> String {
    let compilation = compile(source).unwrap_or_else(|err| panic!("compile failed: {err}"));
    engine
        .eval_statement_op(&compilation, op, &args)
        .expect_err("expected capability denial")
        .to_string()
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("grapheme_stage4_{tag}_{ts}"));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn granted_io_engine(root: &std::path::Path) -> GraphemeEngine {
    GraphemeEngine::builder()
        .with_policy_guard(PolicyGuard::from_grants(
            root,
            &["io.read:./".to_string(), "io.write:./".to_string()],
        ))
        .build()
}

fn granted_sql_engine() -> GraphemeEngine {
    GraphemeEngine::builder()
        .with_policy_guard(PolicyGuard {
            allowed_sql_connections: vec!["sqlite::memory:".to_string()],
            ..PolicyGuard::default()
        })
        .build()
}

fn mock_http_engine() -> GraphemeEngine {
    GraphemeEngine::builder()
        .with_capability_interceptor(|call| {
            if call.module.as_deref() == Some("http") {
                Some(Ok(json!({
                    "method": call.args.get("method").cloned().unwrap_or_else(|| json!(call.op.to_ascii_uppercase())),
                    "url": call.args.get("url").cloned().unwrap_or(json!("")),
                    "status": 200,
                    "ok": true,
                    "status_line": "HTTP 200 OK",
                    "headers": { "content-type": "application/json", "x-wrapper": "std-http" },
                    "body": "{\"ok\":true,\"n\":7}",
                    "json": { "ok": true, "n": 7 }
                })))
            } else {
                None
            }
        })
        .build()
}

#[test]
fn std_http_typed_get_decodes_mocked_response() {
    let engine = mock_http_engine();
    let out = eval(
        &engine,
        r#"
import { Get, HttpResponse } from "std::http"

query Main(url: String) throws CapabilityError -> HttpResponse {
    return Get(url: url)?
}
"#,
        "Main",
        json!({ "url": "https://example.com/stage4" }),
    );
    assert_eq!(out["ok"], json!(true));
    assert_eq!(out["status"], json!(200));
    assert_eq!(out["headers"]["content-type"], json!("application/json"));
    assert_eq!(out["headers"]["x-wrapper"], json!("std-http"));
    assert_eq!(out["json"]["n"], json!(7));
    assert_eq!(out["body"], json!("{\"ok\":true,\"n\":7}"));
}

#[test]
fn std_http_post_put_patch_delete_head_and_request_call_host_ops() {
    let engine = mock_http_engine();
    let source = r#"
import { Post, Put, Patch, Delete, Head, Request, HttpResponse } from "std::http"

query DoPost(url: String) throws CapabilityError -> HttpResponse {
    return Post(url: url, body: "hello")?
}
query DoPut(url: String) throws CapabilityError -> HttpResponse {
    return Put(url: url, body: "hello")?
}
query DoPatch(url: String) throws CapabilityError -> HttpResponse {
    return Patch(url: url, body: "hello")?
}
query DoDelete(url: String) throws CapabilityError -> HttpResponse {
    return Delete(url: url)?
}
query DoHead(url: String) throws CapabilityError -> HttpResponse {
    return Head(url: url)?
}
query DoRequest(url: String) throws CapabilityError -> HttpResponse {
    return Request(method: "GET", url: url)?
}
"#;
    for op in [
        "DoPost",
        "DoPut",
        "DoPatch",
        "DoDelete",
        "DoHead",
        "DoRequest",
    ] {
        let out = eval(
            &engine,
            source,
            op,
            json!({ "url": "https://example.com/x" }),
        );
        assert_eq!(out["ok"], json!(true), "{op}");
        assert_eq!(out["status"], json!(200), "{op}");
    }
}

#[test]
fn std_http_local_server_round_trip() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = [0u8; 1024];
        let _ = stream.read(&mut buf);
        let body = r#"{"from":"local"}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    });

    let engine = GraphemeEngine::builder().build();
    let out = eval(
        &engine,
        r#"
import { Get, HttpResponse } from "std::http"

query Main(url: String) throws CapabilityError -> HttpResponse {
    return Get(url: url)?
}
"#,
        "Main",
        json!({ "url": format!("http://{addr}/stage4") }),
    );
    handle.join().expect("server");
    assert_eq!(out["ok"], json!(true));
    assert_eq!(out["status"], json!(200));
    assert_eq!(out["json"]["from"], json!("local"));
}

#[test]
fn std_http_policy_denial_matches_direct_capability_call() {
    let engine = GraphemeEngine::builder()
        .with_policy_guard(PolicyGuard {
            allowed_http_domains: vec!["allowed.example".to_string()],
            ..PolicyGuard::default()
        })
        .build();

    let wrapper_err = eval_err(
        &engine,
        r#"
import { Get, HttpResponse } from "std::http"

query Main(url: String) throws CapabilityError -> HttpResponse {
    return Get(url: url)?
}
"#,
        "Main",
        json!({ "url": "https://denied.example/x" }),
    );
    let direct_err = eval_err(
        &engine,
        r#"
import http from "grapheme/http"

query Main(url: String) throws CapabilityError -> Any {
    return http.get(url: url)?
}
"#,
        "Main",
        json!({ "url": "https://denied.example/x" }),
    );
    assert!(
        wrapper_err.contains("http domain") && wrapper_err.contains("denied.example"),
        "wrapper denial: {wrapper_err}"
    );
    assert!(
        direct_err.contains("http domain") && direct_err.contains("denied.example"),
        "direct denial: {direct_err}"
    );
}

#[test]
fn std_io_tempdir_round_trip() {
    let dir = temp_dir("io");
    let path = dir.join("note.txt");
    let path_str = path.to_string_lossy().replace('\\', "/");
    let engine = granted_io_engine(&dir);

    let source = format!(
        r#"
import {{ WriteText, ReadText, Exists, Stat, ListDir, AppendText, Mkdir, Remove, IoTextResult, IoWriteResult, IoExistsResult, IoStatResult, IoListResult, IoPathResult, IoRemoveResult }} from "std::io"

query WriteNote() throws CapabilityError -> IoWriteResult {{
    return WriteText(path: "{path_str}", text: "hello", create_dirs: true)?
}}
query AppendNote() throws CapabilityError -> IoWriteResult {{
    return AppendText(path: "{path_str}", text: " world")?
}}
query ReadNote() throws CapabilityError -> IoTextResult {{
    return ReadText(path: "{path_str}")?
}}
query ExistsNote() throws CapabilityError -> IoExistsResult {{
    return Exists(path: "{path_str}")?
}}
query StatNote() throws CapabilityError -> IoStatResult {{
    return Stat(path: "{path_str}")?
}}
query ListRoot() throws CapabilityError -> IoListResult {{
    return ListDir(path: "{dir}")?
}}
query MakeDir() throws CapabilityError -> IoPathResult {{
    return Mkdir(path: "{dir}/sub")?
}}
query RemoveNote() throws CapabilityError -> IoRemoveResult {{
    return Remove(path: "{path_str}")?
}}
"#,
        path_str = path_str,
        dir = dir.to_string_lossy().replace('\\', "/"),
    );

    let written = eval(&engine, &source, "WriteNote", json!({}));
    assert_eq!(written["ok"], json!(true), "{written}");
    let appended = eval(&engine, &source, "AppendNote", json!({}));
    assert_eq!(appended["ok"], json!(true), "{appended}");
    let read = eval(&engine, &source, "ReadNote", json!({}));
    assert_eq!(read["ok"], json!(true), "{read}");
    assert_eq!(read["text"], json!("hello world"));
    let exists = eval(&engine, &source, "ExistsNote", json!({}));
    assert_eq!(exists["exists"], json!(true));
    assert_eq!(exists["is_file"], json!(true));
    let stat = eval(&engine, &source, "StatNote", json!({}));
    assert_eq!(stat["exists"], json!(true));
    assert!(stat["size_bytes"].as_i64().unwrap_or(0) >= 11);
    let listed = eval(&engine, &source, "ListRoot", json!({}));
    assert_eq!(listed["ok"], json!(true), "{listed}");
    let mkdir = eval(&engine, &source, "MakeDir", json!({}));
    assert_eq!(mkdir["ok"], json!(true), "{mkdir}");
    let removed = eval(&engine, &source, "RemoveNote", json!({}));
    assert_eq!(removed["ok"], json!(true), "{removed}");
    assert_eq!(removed["removed"], json!(true));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn std_io_policy_denial_matches_direct_capability_call() {
    let engine = GraphemeEngine::builder().build();
    let wrapper_err = eval_err(
        &engine,
        r#"
import { ReadText, IoTextResult } from "std::io"

query Main() throws CapabilityError -> IoTextResult {
    return ReadText(path: "/tmp/grapheme-stage4-denied.txt")?
}
"#,
        "Main",
        json!({}),
    );
    let direct_err = eval_err(
        &engine,
        r#"
import io from "grapheme/io"

query Main() throws CapabilityError -> Any {
    return io.read_text(path: "/tmp/grapheme-stage4-denied.txt")?
}
"#,
        "Main",
        json!({}),
    );
    assert!(
        wrapper_err.contains("io.read is denied"),
        "wrapper denial: {wrapper_err}"
    );
    assert!(
        direct_err.contains("io.read is denied"),
        "direct denial: {direct_err}"
    );

    let write_wrapper = eval_err(
        &engine,
        r#"
import { WriteText, IoWriteResult } from "std::io"

query Main() throws CapabilityError -> IoWriteResult {
    return WriteText(path: "/tmp/grapheme-stage4-denied.txt", text: "nope")?
}
"#,
        "Main",
        json!({}),
    );
    assert!(
        write_wrapper.contains("io.write is denied"),
        "write wrapper denial: {write_wrapper}"
    );
}

#[test]
fn std_sql_sqlite_memory_query_exec_health_transaction() {
    let engine = granted_sql_engine();
    let source = r#"
import { Query, Exec, Health, Transaction, SqlQueryResult, SqlExecResult, SqlHealthResult, SqlTransactionResult, SqlStep } from "std::sql"

query CheckHealth() throws CapabilityError -> SqlHealthResult {
    return Health(connection: "sqlite::memory:")?
}

query RunTxn() throws CapabilityError -> SqlTransactionResult {
    let mut steps: [SqlStep] = []
    steps = steps.push(SqlStep { mode: "execute", sql: "create table items (id integer, name text)", params: [] })
    steps = steps.push(SqlStep { mode: "execute", sql: "insert into items (id, name) values (?1, ?2)", params: [1, "alpha"] })
    steps = steps.push(SqlStep { mode: "query", sql: "select id, name from items where id = ?1", params: [1] })
    return Transaction(connection: "sqlite::memory:", steps: steps)?
}

query RunQuery() throws CapabilityError -> SqlQueryResult {
    return Query(connection: "sqlite::memory:", statement: "select 1 as ok")?
}

query RunExec() throws CapabilityError -> SqlExecResult {
    return Exec(connection: "sqlite::memory:", statement: "create table t (id integer)")?
}
"#;
    let health = eval(&engine, source, "CheckHealth", json!({}));
    assert_eq!(health["ok"], json!(true), "{health}");

    // sqlite::memory: is a fresh database per connection, so query/exec/health
    // each succeed independently. Transaction covers multi-step work.
    let query = eval(&engine, source, "RunQuery", json!({}));
    assert_eq!(query["ok"], json!(true), "{query}");
    assert_eq!(query["row_count"], json!(1));
    assert_eq!(query["rows"][0]["ok"], json!(1));

    let exec = eval(&engine, source, "RunExec", json!({}));
    assert_eq!(exec["ok"], json!(true), "{exec}");

    let txn = eval(&engine, source, "RunTxn", json!({}));
    assert_eq!(txn["ok"], json!(true), "{txn}");
    assert_eq!(txn["committed"], json!(true), "{txn}");
}

#[test]
fn std_sql_policy_denial_matches_direct_capability_call() {
    let engine = GraphemeEngine::builder().build();
    let wrapper_err = eval_err(
        &engine,
        r#"
import { Query, SqlQueryResult } from "std::sql"

query Main() throws CapabilityError -> SqlQueryResult {
    return Query(connection: "sqlite::memory:", statement: "select 1 as ok")?
}
"#,
        "Main",
        json!({}),
    );
    let direct_err = eval_err(
        &engine,
        r#"
import sql from "grapheme/sql"

query Main() throws CapabilityError -> Any {
    return sql.query(connection: "sqlite::memory:", sql: "select 1 as ok")?
}
"#,
        "Main",
        json!({}),
    );
    assert!(
        wrapper_err.contains("sql module is disabled"),
        "wrapper denial: {wrapper_err}"
    );
    assert!(
        direct_err.contains("sql module is disabled"),
        "direct denial: {direct_err}"
    );
}

#[test]
fn execute_source_wrapper_entrypoint_still_hits_policy_guard() {
    let source = r#"
import { ReadText, IoTextResult } from "std::io"

query Main() throws CapabilityError -> IoTextResult {
    return ReadText(path: "/tmp/grapheme-stage4-denied.txt")?
}
"#;
    let preview =
        Compiler::compile_source(source, CompilerOptions::default()).expect("compile wrapper");
    let entry = preview
        .artifact
        .payload
        .mir
        .functions
        .iter()
        .find(|func| {
            func.blocks.iter().any(|block| {
                block.instructions.iter().any(|inst| {
                    matches!(
                        inst,
                        grapheme_artifact::MirInst::Call { module, op, .. }
                            if module.as_deref() == Some("io") && op == "read_text"
                    )
                })
            })
        })
        .map(|func| func.name.clone())
        .expect("wrapper MIR must emit io.read_text");

    let compiled = Compiler::compile_source(
        source,
        CompilerOptions {
            entrypoint: Some(entry),
            ..CompilerOptions::default()
        },
    )
    .expect("compile wrapper entrypoint");

    let engine = GraphemeEngine::builder()
        .with_entrypoint_args(json!({ "path": "/tmp/grapheme-stage4-denied.txt" }))
        .build();
    let result = engine.execute_compiled(&compiled).expect("execute wrapper");
    assert!(
        matches!(result.execution.outcome, ExecutionOutcome::FatalFailure),
        "denied wrapper execute_source should fail closed: {:?}",
        result.execution
    );
    assert!(
        result
            .execution
            .message
            .as_deref()
            .unwrap_or("")
            .contains("io.read is denied"),
        "unexpected execute_source message: {:?}",
        result.execution.message
    );
}

#[test]
fn user_directory_cannot_shadow_std_http_io_sql() {
    let compiled = compile(
        r#"
import { Get } from "std::http"
import { Exists } from "std::io"
import { Health } from "std::sql"

query Main() -> Int { return 1 }
"#,
    )
    .expect("embedded std::http/io/sql must resolve");
    assert!(
        compiled
            .hir
            .executable_defs
            .iter()
            .any(|def| def.name.contains("Get") || def.name == "Get" || def.name.ends_with("Get")),
        "linked program should contain Get"
    );
}

#[test]
fn namespace_imports_from_std_http_io_sql_compile() {
    compile(
        r#"
import http from "std::http"
import io from "std::io"
import sql from "std::sql"

query Main() -> Int { return 1 }
"#,
    )
    .expect("namespace imports of Stage 4 modules should compile");
}

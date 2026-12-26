use std::fs;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value as JsonValue;

fn temp_dir(label: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "grapheme_ext_ir_{label}_{}_{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

const API_SYNTAX: &str = r#"
syntax api on Store {
    header at <base_path: String>?
    clause expose <op: Query | Mutation> as <method: get | post> <path: String> block Route
}

block Route {
    clause access <level: public | authenticated>
    clause bind <param: Param(op)> : <source: path.<Ident> | body>
}
"#;

const APP_SOURCE: &str = r#"
state Billing {
    count: Int = 0
}

query GetClaim(id: String) on Billing -> Bool {
    return true
}

api BillingApi on Billing at "/v1" {
    expose GetClaim as get "/claims/{id}" {
        access public
        bind id: path.id
    }
}
"#;

#[test]
fn cli_compile_emit_ext_ir_with_explicit_syntax_flag() {
    let dir = temp_dir("explicit");
    let syn_path = dir.join("custom.gr");
    let app_path = dir.join("app.gr");
    fs::write(&syn_path, API_SYNTAX).unwrap();
    fs::write(&app_path, APP_SOURCE).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_grapheme"))
        .args([
            "compile",
            app_path.to_str().unwrap(),
            "--syntax",
            syn_path.to_str().unwrap(),
            "--emit",
            "ext-ir",
            "--json",
        ])
        .output()
        .expect("run grapheme compile");

    let _ = fs::remove_dir_all(&dir);

    assert!(
        output.status.success(),
        "expected success; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc: JsonValue = serde_json::from_slice(&output.stdout).expect("stdout must be valid JSON");
    assert_eq!(doc["$ir"], "grapheme-ext/1");
    assert_eq!(doc["extensions"][0]["keyword"], "api");
    assert_eq!(doc["extensions"][0]["name"], "BillingApi");
    assert_eq!(doc["extensions"][0]["headers"]["at"], "/v1");
    assert_eq!(
        doc["extensions"][0]["items"][0]["children"][1]["slots"]["source"]["prefix"],
        "path"
    );
    assert_eq!(
        doc["extensions"][0]["items"][0]["children"][1]["slots"]["source"]["field"],
        "id"
    );
}

#[test]
fn cli_compile_auto_discovers_local_syntax_gr() {
    let dir = temp_dir("autodiscover");
    let syn_path = dir.join("syntax.gr");
    let app_path = dir.join("app.gr");
    fs::write(&syn_path, API_SYNTAX).unwrap();
    fs::write(&app_path, APP_SOURCE).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_grapheme"))
        .args([
            "compile",
            app_path.to_str().unwrap(),
            "--emit",
            "ext-ir",
            "--json",
        ])
        .output()
        .expect("run grapheme compile");

    let _ = fs::remove_dir_all(&dir);

    assert!(
        output.status.success(),
        "expected auto-discovered syntax.gr to compile; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc: JsonValue = serde_json::from_slice(&output.stdout).expect("stdout must be valid JSON");
    assert_eq!(doc["$ir"], "grapheme-ext/1");
    assert_eq!(doc["extensions"][0]["name"], "BillingApi");
}

#[test]
fn cli_build_loads_syntax_catalog_and_explicit_syntax_flag() {
    let dir = temp_dir("build");
    let syn_path = dir.join("custom.gr");
    let app_path = dir.join("app.gr");
    let out_path = dir.join("app.aot.json");
    fs::write(&syn_path, API_SYNTAX).unwrap();
    fs::write(&app_path, APP_SOURCE).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_grapheme"))
        .args([
            "build",
            app_path.to_str().unwrap(),
            "--syntax",
            syn_path.to_str().unwrap(),
            "--aot-stage",
            "stage_a",
            "--out",
            out_path.to_str().unwrap(),
        ])
        .output()
        .expect("run grapheme build");

    assert!(
        output.status.success(),
        "grapheme build should load --syntax; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    fs::write(dir.join("syntax.gr"), API_SYNTAX).unwrap();
    let discovered = Command::new(env!("CARGO_BIN_EXE_grapheme"))
        .args([
            "build",
            app_path.to_str().unwrap(),
            "--aot-stage",
            "stage_a",
            "--out",
            dir.join("discovered.aot.json").to_str().unwrap(),
        ])
        .output()
        .expect("run grapheme build with discovered syntax.gr");
    let _ = fs::remove_dir_all(&dir);
    assert!(
        discovered.status.success(),
        "grapheme build should auto-discover syntax.gr; stderr: {}",
        String::from_utf8_lossy(&discovered.stderr)
    );
}

#[test]
fn cli_compile_accepts_capability_manifest_json_syntax_flag() {
    let dir = temp_dir("manifest");
    let catalog = serde_json::json!({
        "$schema": "grapheme-syntax/1",
        "syntaxes": [{
            "keyword": "api",
            "target": { "required": true, "kinds": ["Store"] },
            "headers": [{ "keyword": "at", "name": "base_path", "type": "String", "optional": true }],
            "body": {
                "clauses": [{
                    "keyword": "expose",
                    "pattern": [
                        { "slot": "op", "type": { "symbol": ["Query", "Mutation"] }, "scope": "target" },
                        { "glue": "as" },
                        { "slot": "method", "type": { "enum": ["get", "post"] } },
                        { "slot": "path", "type": "String" }
                    ],
                    "block": "Route"
                }]
            }
        }],
        "blocks": {
            "Route": {
                "clauses": [
                    { "keyword": "access", "pattern": [{ "slot": "level", "type": { "enum": ["public", "authenticated"] } }] },
                    { "keyword": "bind", "pattern": [
                        { "slot": "param", "type": { "param_of": "op" } },
                        { "glue": ":" },
                        { "slot": "source", "type": { "prefixed_enum": [
                            { "prefix": "path", "tail": "Ident" },
                            { "variant": "body" }
                        ] } }
                    ] }
                ]
            }
        }
    });
    let manifest = serde_json::json!({
        "$schema": "grapheme.capability/v1",
        "compiler": { "syntax_catalog": catalog }
    });
    let syn_path = dir.join("manifest.json");
    let app_path = dir.join("app.gr");
    fs::write(&syn_path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
    fs::write(&app_path, APP_SOURCE).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_grapheme"))
        .args([
            "compile",
            app_path.to_str().unwrap(),
            "--syntax",
            syn_path.to_str().unwrap(),
            "--emit",
            "ext-ir",
            "--json",
        ])
        .output()
        .expect("run grapheme compile --syntax manifest.json");
    let _ = fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        " --syntax manifest.json should load inline compiler.syntax_catalog; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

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

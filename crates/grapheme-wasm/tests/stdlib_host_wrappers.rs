//! RFC-0019 Stage 4: Wasm compiles `std::http` / `std::io` / `std::sql` and
//! host-only wrappers fail closed when those capabilities are unavailable.

use grapheme_compiler::{CompileOptions, Compiler, CompilerOptions};
use grapheme_wasm::{ExecuteRequest, execute, wasm_module_resolver};
use serde_json::json;

fn compile_wrapper(source: &str, host_op: (&str, &str)) -> grapheme_compiler::CompiledScript {
    let preview = Compiler::compile_source(
        source,
        CompilerOptions {
            compile_options: CompileOptions {
                module_resolver: Some(std::sync::Arc::new(wasm_module_resolver())),
                ..CompileOptions::default()
            },
            entrypoint: Some("Main".to_string()),
        },
    )
    .expect("compile Stage 4 wrapper preview");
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
                            if module.as_deref() == Some(host_op.0) && op == host_op.1
                    )
                })
            })
        })
        .map(|func| func.name.clone())
        .unwrap_or_else(|| panic!("wrapper MIR must emit {}.{}", host_op.0, host_op.1));

    Compiler::compile_source(
        source,
        CompilerOptions {
            compile_options: CompileOptions {
                module_resolver: Some(std::sync::Arc::new(wasm_module_resolver())),
                ..CompileOptions::default()
            },
            entrypoint: Some(entry),
        },
    )
    .expect("compile Stage 4 wrapper entrypoint")
}

#[test]
fn compiles_std_http_io_sql_imports() {
    let source = r#"
import { Get } from "std::http"
import { ReadText } from "std::io"
import { Query } from "std::sql"

query Main() -> Int { return 1 }
"#;
    let compiled = Compiler::compile_source(
        source,
        CompilerOptions {
            compile_options: CompileOptions {
                module_resolver: Some(std::sync::Arc::new(wasm_module_resolver())),
                ..CompileOptions::default()
            },
            entrypoint: Some("Main".to_string()),
        },
    )
    .expect("grapheme-wasm resolver should compile Stage 4 wrappers");
    assert!(!compiled.artifact.artifact_id.is_empty());
}

#[test]
fn host_only_std_http_fails_closed_outside_wasm_profile() {
    if grapheme_stdlib::registry::is_registered_op("http", "get") {
        return;
    }

    let compiled = compile_wrapper(
        r#"
import { Get, HttpResponse } from "std::http"

query Main() throws CapabilityError -> HttpResponse {
    return Get(url: "https://example.com")?
}
"#,
        ("http", "get"),
    );
    let response = execute(&ExecuteRequest {
        source: None,
        artifact: Some(compiled.artifact),
        initial_current: Some(json!({})),
        args: Some(json!({ "url": "https://example.com" })),
        entrypoint: None,
    });
    assert!(!response.ok);
    let message = response
        .error
        .as_ref()
        .map(|e| e.message.as_str())
        .unwrap_or_default();
    assert!(
        message.contains("outside the Wasm stdlib profile")
            || message.contains("unsupported capability")
            || message.contains("http")
            || message.contains("CapabilityError"),
        "unexpected error: {message}"
    );
}

#[test]
fn host_only_std_io_and_sql_fail_closed_on_wasm_execute() {
    let io_compiled = compile_wrapper(
        r#"
import { Exists, IoExistsResult } from "std::io"

query Main() throws CapabilityError -> IoExistsResult {
    return Exists(path: "/tmp")?
}
"#,
        ("io", "exists"),
    );
    let io_response = execute(&ExecuteRequest {
        source: None,
        artifact: Some(io_compiled.artifact),
        initial_current: Some(json!({})),
        args: Some(json!({ "path": "/tmp" })),
        entrypoint: None,
    });
    assert!(
        !io_response.ok,
        "std::io Exists must fail closed on wasm execute: {:?}",
        io_response.error
    );

    let sql_compiled = compile_wrapper(
        r#"
import { Health, SqlHealthResult } from "std::sql"

query Main() throws CapabilityError -> SqlHealthResult {
    return Health(connection: "sqlite::memory:")?
}
"#,
        ("sql", "health"),
    );
    let sql_response = execute(&ExecuteRequest {
        source: None,
        artifact: Some(sql_compiled.artifact),
        initial_current: Some(json!({})),
        args: Some(json!({ "connection": "sqlite::memory:" })),
        entrypoint: None,
    });
    assert!(
        !sql_response.ok,
        "std::sql Health must fail closed on wasm execute: {:?}",
        sql_response.error
    );
}

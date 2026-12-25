use grapheme_wasm::{execute, parse_stdin_request, ExecuteRequest};
use serde_json::json;

fn hello_world_source() -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/hello-world.gr"),
    )
    .expect("read examples/hello-world.gr")
}

#[test]
fn hello_world_source_executes_through_runtime_engine() {
    let response = execute(&ExecuteRequest {
        source: Some(hello_world_source()),
        artifact: None,
        initial_current: Some(json!({})),
        args: None,
        entrypoint: None,
    });

    assert!(
        response.ok,
        "expected ok, error={:?}",
        response.error.as_ref().map(|e| &e.message)
    );
    assert!(response.artifact_id.is_some());
    let current = response
        .final_state
        .as_ref()
        .and_then(|state| state.get("current"));
    assert_eq!(
        current
            .and_then(|v| v.get("message"))
            .and_then(|v| v.as_str()),
        Some("LETS GO?!!!!!")
    );
}

#[test]
fn host_only_op_fails_outside_wasm_stdlib_profile() {
    // `cargo test --workspace` unifies `grapheme-stdlib` features with the host
    // CLI, which compiles `http` into this crate's stdlib. The wasm-profile
    // rejection only applies when that op is not registered. Isolated
    // `cargo test -p grapheme-wasm` still covers the rejection.
    if grapheme_stdlib::registry::is_registered_op("http", "get") {
        return;
    }

    let source = r#"
import http from "grapheme/http"

query NeedsHttp {
  http.get(url: "https://example.com")
}
"#;
    let response = execute(&ExecuteRequest {
        source: Some(source.to_string()),
        artifact: None,
        initial_current: None,
        args: None,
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
            || message.contains("http"),
        "unexpected error: {message}"
    );
}

#[test]
fn parse_wasix_envelope_extracts_source_request() {
    let envelope = json!({
        "module": "runtime",
        "op": "_start",
        "args": {
            "source": hello_world_source(),
            "initial_current": {}
        }
    });
    let request = parse_stdin_request(&envelope.to_string()).expect("parse wasix envelope");
    let response = execute(&request);
    assert!(response.ok, "expected ok, error={:?}", response.error);
}

#[test]
fn hello_world_artifact_executes_through_runtime_engine() {
    let compiled = grapheme_compiler::Compiler::compile_source(
        &hello_world_source(),
        grapheme_compiler::CompilerOptions::default(),
    )
    .expect("compile");
    let response = execute(&ExecuteRequest {
        source: None,
        artifact: Some(compiled.artifact),
        initial_current: Some(json!({})),
        args: None,
        entrypoint: None,
    });
    assert!(response.ok, "expected ok, error={:?}", response.error);
}

#[test]
fn compiles_and_runs_std_strings_import() {
    let source = r#"
import { StartsWith, Contains } from "std::strings"

query Main() -> Bool {
    return StartsWith(s: "grapheme", prefix: "graph") && Contains(s: "stdlib", needle: "lib")
}
"#;
    let compiled = grapheme_compiler::Compiler::compile_source(
        source,
        grapheme_compiler::CompilerOptions {
            compile_options: grapheme_compiler::CompileOptions {
                module_resolver: Some(std::sync::Arc::new(grapheme_wasm::wasm_module_resolver())),
                ..grapheme_compiler::CompileOptions::default()
            },
            entrypoint: Some("Main".to_string()),
        },
    )
    .expect("grapheme-wasm resolver should compile std::strings");
    assert!(!compiled.artifact.artifact_id.is_empty());

    let response = execute(&ExecuteRequest {
        source: Some(source.to_string()),
        artifact: None,
        initial_current: Some(json!({})),
        args: None,
        entrypoint: Some("Main".to_string()),
    });
    assert!(
        response.ok,
        "wasm execute of std::strings import failed: {:?}",
        response.error
    );
}

#[test]
fn compiles_and_runs_std_lists_and_maps_imports() {
    let source = r#"
import { Split, Trim, Lines, Lower } from "std::strings"
import { First, Unique, Slice } from "std::lists"
import { GetOr, Merge } from "std::maps"

query Main() -> Bool {
    let parts = Split(s: "a::b", sep: "::")
    let trimmed = Trim(s: "  hi  ")
    let lines = Lines(s: "a\r\nb\n")
    let lowered = Lower(s: "AbΩ")
    let first = First(items: [4, 5]) ?? 0
    let uniq = Unique(items: [1, 1, 2])
    let sliced = Slice(items: [9, 8, 7], start: 1, end: 99)
    let base: Map<String, Int> = Map { "a": 1 }
    let overlay: Map<String, Int> = Map { "a": 2, "b": 3 }
    let merged = Merge(base: base, overlay: overlay)
    let got = GetOr(m: merged, key: "a", fallback: 0)
    return parts == ["a", "b"]
        && trimmed == "hi"
        && lines == ["a", "b"]
        && lowered == "abΩ"
        && first == 4
        && uniq == [1, 2]
        && sliced == [8, 7]
        && got == 2
        && (merged.get("b") ?? 0) == 3
}
"#;
    let compiled = grapheme_compiler::Compiler::compile_source(
        source,
        grapheme_compiler::CompilerOptions {
            compile_options: grapheme_compiler::CompileOptions {
                module_resolver: Some(std::sync::Arc::new(grapheme_wasm::wasm_module_resolver())),
                ..grapheme_compiler::CompileOptions::default()
            },
            entrypoint: Some("Main".to_string()),
        },
    )
    .expect("grapheme-wasm resolver should compile std::lists and std::maps");
    assert!(!compiled.artifact.artifact_id.is_empty());

    let response = execute(&ExecuteRequest {
        source: Some(source.to_string()),
        artifact: None,
        initial_current: Some(json!({})),
        args: None,
        entrypoint: Some("Main".to_string()),
    });
    assert!(
        response.ok,
        "wasm execute of std::lists/maps import failed: {:?}",
        response.error
    );
}

#[test]
fn compiles_and_runs_std_encode_url_and_json_imports() {
    let source = r#"
import { HexEncode, HexDecode, Base64Encode, Base64Decode } from "std::encode"
import { Encode, Decode } from "std::url"
import { Parse, Stringify, JsonValue } from "std::json"

query JsonFloat(text: String) -> Float {
    let parsed = Parse(text: text)
    return match parsed.value {
        JsonValue::Float(n) => n,
        JsonValue::Int(n) => n as Float,
        _ => 0.0
    }
}

query JsonIsInt(text: String) -> Bool {
    let parsed = Parse(text: text)
    return match parsed.value {
        JsonValue::Int(_) => true,
        _ => false
    }
}

query Main() -> Bool {
    let hexed = HexEncode(s: "grapheme")
    let b64 = Base64Encode(s: "hi")
    let enc = Encode(s: "a b")
    let dec = Decode(s: enc)
    let parsed = Parse(text: "{\"ok\":true,\"n\":2}")
    let text = Stringify(value: parsed.value)
    let cafe = HexDecode(s: "c3a9")
    let grin = Base64Decode(s: "8J+YgA==")
    let pct = Decode(s: "%C3%A9")
    let uni = Parse(text: "\"\\u00e9\\uD83D\\uDE00\"")
    return hexed == "6772617068656d65"
        && b64 == "aGk="
        && enc == "a%20b"
        && dec.ok
        && dec.text == "a b"
        && parsed.ok
        && text == "{\"n\":2,\"ok\":true}"
        && cafe.ok
        && cafe.text == "é"
        && grin.ok
        && grin.text == "😀"
        && pct.ok
        && pct.text == "é"
        && uni.ok
        && Stringify(value: uni.value) == "\"é😀\""
        && JsonIsInt(text: "-9223372036854775808")
        && !JsonIsInt(text: "-9223372036854775808.0")
        && !JsonIsInt(text: "-9223372036854775808e0")
        && JsonFloat(text: "9223372036854775808") == JsonFloat(text: "9223372036854775808.0")
        && JsonFloat(text: "12345678901234567890") == JsonFloat(text: "12345678901234567000.0")
        && JsonFloat(text: "12345678901234567890e2") == JsonFloat(text: "1234567890123456789000.0")
        && JsonFloat(text: "12345678901234567890.5e-2") == JsonFloat(text: "123456789012345678.905")
        && JsonFloat(text: "-12345678901234567890e-20") == JsonFloat(text: "-0.12345678901234567890")
        && JsonFloat(text: "-9223372036854775808.0") == JsonFloat(text: "-9223372036854775808e0")
}
"#;
    let compiled = grapheme_compiler::Compiler::compile_source(
        source,
        grapheme_compiler::CompilerOptions {
            compile_options: grapheme_compiler::CompileOptions {
                module_resolver: Some(std::sync::Arc::new(grapheme_wasm::wasm_module_resolver())),
                ..grapheme_compiler::CompileOptions::default()
            },
            entrypoint: Some("Main".to_string()),
        },
    )
    .expect("grapheme-wasm resolver should compile std::encode/url/json");
    assert!(!compiled.artifact.artifact_id.is_empty());

    let response = execute(&ExecuteRequest {
        source: Some(source.to_string()),
        artifact: None,
        initial_current: Some(json!({})),
        args: None,
        entrypoint: Some("Main".to_string()),
    });
    assert!(
        response.ok,
        "wasm execute of std::encode/url/json import failed: {:?}",
        response.error
    );
}

#[test]
fn rejects_source_and_artifact_together() {
    let compiled = grapheme_compiler::Compiler::compile_source(
        &hello_world_source(),
        grapheme_compiler::CompilerOptions::default(),
    )
    .expect("compile");
    let response = execute(&ExecuteRequest {
        source: Some(hello_world_source()),
        artifact: Some(compiled.artifact),
        initial_current: None,
        args: None,
        entrypoint: None,
    });
    assert!(!response.ok);
    assert_eq!(
        response.error.as_ref().map(|e| e.code.as_str()),
        Some("INVALID_REQUEST")
    );
}

#[test]
fn value_expressions_evaluate_in_set_patches() {
    let source = r#"
enum Density { compact, comfortable }

struct Counter {
    count: Int
    density: Density
    ratio?: Float
    half?: Int
    label?: String
    big?: Bool
}

query Bump on Counter -> Counter {
    set {
        count: $state.count + 1,
        density: if $state.density == compact then comfortable else compact,
        ratio: $state.count / 4.0,
        half: $state.count / 4,
        label: "n=" + "{$state.count}",
        big: $state.count >= 10 && !($state.count > 100)
    }
}
"#;
    let response = execute(&ExecuteRequest {
        source: Some(source.to_string()),
        artifact: None,
        initial_current: Some(json!({ "count": 10, "density": "compact" })),
        args: None,
        entrypoint: None,
    });

    assert!(
        response.ok,
        "expected ok, error={:?}",
        response.error.as_ref().map(|e| &e.message)
    );
    let current = response
        .final_state
        .as_ref()
        .and_then(|state| state.get("current"))
        .cloned();
    assert_eq!(
        current,
        Some(json!({
            "count": 11,
            "density": "comfortable",
            "ratio": 2.5,
            "half": 2,
            "label": "n=10",
            "big": true
        }))
    );
}

#[test]
fn value_expression_errors_fail_the_step() {
    let source = r#"
struct Counter { count: Int }

query Divide on Counter -> Counter {
    set { count: 10 / $state.count }
}
"#;
    let response = execute(&ExecuteRequest {
        source: Some(source.to_string()),
        artifact: None,
        initial_current: Some(json!({ "count": 0 })),
        args: None,
        entrypoint: None,
    });

    let body = serde_json::to_string(&response).expect("serialize response");
    assert!(!response.ok || body.contains("EXPRESSION_ERROR"), "{body}");
    assert!(body.contains("division by zero in '/'"), "{body}");
}

#[test]
fn count_property_reads_list_and_string_length() {
    let source = r#"
struct Inbox {
    items: [String]
    title: String
    total?: Int
    long?: Bool
}

query Count on Inbox -> Inbox {
    set { total: $state.items.count, long: $state.title.count > 3 }
}
"#;
    let response = execute(&ExecuteRequest {
        source: Some(source.to_string()),
        artifact: None,
        initial_current: Some(json!({ "items": ["a", "b"], "title": "mail" })),
        args: None,
        entrypoint: None,
    });

    assert!(
        response.ok,
        "expected ok, error={:?}",
        response.error.as_ref().map(|e| &e.message)
    );
    let current = response
        .final_state
        .as_ref()
        .and_then(|state| state.get("current"))
        .cloned();
    assert_eq!(
        current,
        Some(json!({ "items": ["a", "b"], "title": "mail", "total": 2, "long": true }))
    );
}

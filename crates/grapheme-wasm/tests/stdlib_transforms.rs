//! RFC-0019 Stage 6: `grapheme-wasm` compiles and runs `std::csv`, `std::yaml`,
//! and `std::html`.

use grapheme_wasm::{execute, ExecuteRequest};
use serde_json::json;

#[test]
fn compiles_and_runs_std_csv_yaml_and_html_imports() {
    let source = r##"
import { ToList, StringifyMaps } from "std::csv"
import { Parse, ToJsonText } from "std::yaml"
import { Escape, Unescape, CleanText, Select, ToMd } from "std::html"

query Main() -> Bool {
    let csv = ToList(text: "name,note\nAlice,\"hello, world\"\n")
    let empty: Map<String, String> = Map {}
    let note = (csv.rows.get(0) ?? empty).get("note") ?? ""
    let yaml = Parse(text: "service: loki\nretries: 3\ntags:\n  - prod\n  - logs\n")
    let flow = Parse(text: "{a: 1, b: [true, null]}")
    let un = Unescape(s: "A &amp; B &#233;")
    let cleaned = CleanText(text: "const x = 1;\nKeyboard shortcuts\nReal content line", max_chars: -1)
    let selected = Select(html: "<a class=\"doc\" href=\"/docs\">Docs</a>", selector: "a.doc", attr: "href", limit: -1)
    let md = ToMd(html: "<h1>Title</h1><p>Hello</p>")
    return csv.ok
        && note == "hello, world"
        && yaml.ok
        && ToJsonText(value: yaml.value) == "{\"retries\":3,\"service\":\"loki\",\"tags\":[\"prod\",\"logs\"]}"
        && flow.ok
        && ToJsonText(value: flow.value) == "{\"a\":1,\"b\":[true,null]}"
        && un.ok
        && un.text == "A & B é"
        && Escape(s: "<x>") == "&lt;x&gt;"
        && cleaned.text == "Real content line"
        && selected.count == 1
        && (selected.values.get(0) ?? "") == "/docs"
        && md.ok
        && md.text == "# Title\n\nHello\n"
}
"##;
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
    .expect("grapheme-wasm resolver should compile std::csv/yaml/html");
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
        "wasm execute of std::csv/yaml/html import failed: {:?}",
        response.error
    );
}

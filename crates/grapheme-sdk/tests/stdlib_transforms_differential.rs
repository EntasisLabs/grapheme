//! RFC-0019 Stage 6 differential tests: `std::csv`, `std::yaml`, and
//! `std::html` against the read-only `crates/grapheme-stdlib` reference ops.

use grapheme_compiler::compile;
use grapheme_sdk::GraphemeEngine;
use grapheme_stdlib::{csv, html, yaml};
use serde_json::{json, Value};

const DRIVER: &str = r#"
import { ToList, StringifyMaps, StringifyRows } from "std::csv"
import { Parse as ParseYaml, Stringify as StringifyYaml, ToJsonText, YamlValue } from "std::yaml"
import { CleanText, Select, ToMd, ExtractText } from "std::html"

query CsvListJson(text: String) -> String {
    let parsed = ToList(text: text)
    if !parsed.ok {
        return "ERROR:" + parsed.error
    }
    let mut out = "["
    for row, i in parsed.rows {
        if i > 0 {
            out = out + ","
        }
        out = out + "{"
        let keys = row.keys()
        let mut first = true
        for key in keys {
            if !first {
                out = out + ","
            }
            first = false
            let cell = row.get(key) ?? ""
            let mut escaped = ""
            let n = cell.len_bytes()
            let mut k = 0
            while k < n {
                let b = cell.byte_at(k) ?? -1
                if b == 34 {
                    escaped = escaped + "\\\""
                    k = k + 1
                } else if b == 92 {
                    escaped = escaped + "\\\\"
                    k = k + 1
                } else if b == 10 {
                    escaped = escaped + "\\n"
                    k = k + 1
                } else if b < 128 {
                    escaped = escaped + (cell.slice_bytes(k, k + 1) ?? "")
                    k = k + 1
                } else {
                    let next = cell.next_char_offset(k) ?? n
                    escaped = escaped + (cell.slice_bytes(k, next) ?? "")
                    k = next
                }
            }
            out = out + "\"" + key + "\":\"" + escaped + "\""
        }
        out = out + "}"
    }
    return out + "]"
}

query CsvOk(text: String) -> Bool {
    return ToList(text: text).ok
}

query CsvStringifyMapsText(name: String, note: String) -> String {
    let mut rows: [Map<String, String>] = []
    let mut row: Map<String, String> = Map {}
    row = row.set("name", name)
    row = row.set("note", note)
    rows = rows.push(row)
    return StringifyMaps(rows: rows, headers: ["name", "note"], delimiter: ",", include_headers: true).text
}

query CsvStringifyRowsText() -> String {
    return StringifyRows(records: [["1", "2"], ["3", "4"]], headers: ["a", "b"], delimiter: "\t", include_headers: true).text
}

query YamlJson(text: String) -> String {
    let parsed = ParseYaml(text: text)
    if !parsed.ok {
        return "ERROR:" + parsed.error
    }
    return ToJsonText(value: parsed.value)
}

query YamlOk(text: String) -> Bool {
    return ParseYaml(text: text).ok
}

query YamlRoundTrip(text: String) -> String {
    let parsed = ParseYaml(text: text)
    let dumped = StringifyYaml(value: parsed.value)
    return ToJsonText(value: ParseYaml(text: dumped.text).value)
}

query HtmlClean(text: String, max_chars: Int) -> String {
    return CleanText(text: text, max_chars: max_chars).text
}

query HtmlCleanLen(text: String, max_chars: Int) -> Int {
    return CleanText(text: text, max_chars: max_chars).length
}

query HtmlSelectCount(html: String, selector: String, attr: String) -> Int {
    return Select(html: html, selector: selector, attr: attr, limit: -1).count
}

query HtmlSelectFirstValue(html: String, selector: String, attr: String) -> String {
    return Select(html: html, selector: selector, attr: attr, limit: -1).values.get(0) ?? ""
}

query HtmlSelectFirstText(html: String, selector: String) -> String {
    return Select(html: html, selector: selector, attr: "", limit: -1).texts.get(0) ?? ""
}

query HtmlMd(html: String) -> String {
    return ToMd(html: html).text
}

query HtmlExtract(html: String) -> String {
    return ExtractText(html: html).text
}
"#;

fn engine_and_compilation() -> (GraphemeEngine, grapheme_compiler::CompilationArtifact) {
    let compilation = compile(DRIVER).expect("stage 6 driver should compile");
    (GraphemeEngine::builder().build(), compilation)
}

fn eval(
    engine: &GraphemeEngine,
    compilation: &grapheme_compiler::CompilationArtifact,
    op: &str,
    args: Value,
) -> Value {
    engine
        .eval_statement_op(compilation, op, &args)
        .unwrap_or_else(|err| panic!("{op} failed: {err}"))
}

fn csv_rows_json(value: &Value) -> String {
    match value {
        Value::Array(rows) => {
            let mut out = String::from("[");
            for (i, row) in rows.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('{');
                if let Some(obj) = row.as_object() {
                    let mut first = true;
                    let mut keys: Vec<_> = obj.keys().cloned().collect();
                    keys.sort();
                    for key in keys {
                        if !first {
                            out.push(',');
                        }
                        first = false;
                        let cell = obj.get(&key).and_then(|v| v.as_str()).unwrap_or("");
                        out.push('"');
                        out.push_str(&key);
                        out.push_str("\":\"");
                        for ch in cell.chars() {
                            match ch {
                                '"' => out.push_str("\\\""),
                                '\\' => out.push_str("\\\\"),
                                '\n' => out.push_str("\\n"),
                                other => out.push(other),
                            }
                        }
                        out.push('"');
                    }
                }
                out.push('}');
            }
            out.push(']');
            out
        }
        other => other.to_string(),
    }
}

#[test]
fn csv_to_list_matches_grapheme_stdlib() {
    let (engine, compilation) = engine_and_compilation();
    for text in [
        "",
        "a,b\n",
        "name,note\nAlice,\"hello, world\"\nBob,\"line \"\"quoted\"\"\"\n",
        "a,b\r\n1,2\r\n",
        "a,b\n\"x\ny\",z\n",
        "name\n\"café 😀\"\n",
        "a,b\n1,2",
        "\"a,b\",c\n1,2\n",
    ] {
        let reference = csv::to_list(&json!({ "text": text }));
        assert!(
            reference.get("error").is_none(),
            "reference csv parse failed for {text:?}: {reference}"
        );
        let got = eval(
            &engine,
            &compilation,
            "CsvListJson",
            json!({ "text": text }),
        );
        assert_eq!(
            got.as_str().unwrap_or(""),
            csv_rows_json(&reference),
            "csv to_list {text:?}"
        );
    }
}

#[test]
fn csv_error_cases_fail_cleanly() {
    let (engine, compilation) = engine_and_compilation();
    for text in ["a,b\n1,2,3\n", "a,b\n1\n", "a,b\n\"oops,2\n"] {
        let reference = csv::to_list(&json!({ "text": text }));
        assert!(
            reference.get("error").is_some(),
            "reference should reject {text:?}"
        );
        assert_eq!(
            eval(&engine, &compilation, "CsvOk", json!({ "text": text })),
            json!(false)
        );
    }
}

#[test]
fn csv_stringify_matches_grapheme_stdlib() {
    let (engine, compilation) = engine_and_compilation();
    let reference = csv::stringify(&json!({
        "rows": [{ "name": "Alice", "note": "hello, world" }],
        "headers": ["name", "note"]
    }));
    let got = eval(
        &engine,
        &compilation,
        "CsvStringifyMapsText",
        json!({ "name": "Alice", "note": "hello, world" }),
    );
    assert_eq!(got, reference["text"]);

    let arrays = csv::stringify(&json!({
        "rows": [[1, 2], [3, 4]],
        "headers": ["a", "b"],
        "delimiter": "\t"
    }));
    let got_rows = eval(&engine, &compilation, "CsvStringifyRowsText", json!({}));
    assert_eq!(got_rows, arrays["text"]);
}

#[test]
fn yaml_parse_matches_grapheme_stdlib_subset() {
    let (engine, compilation) = engine_and_compilation();
    for text in [
        "service: loki\nretries: 3\ntags:\n  - prod\n  - logs\n",
        "{a: 1, b: [true, null, \"x\"]}",
        "k: \"hello: world\"\n",
        "# c\nk: v # trail\n",
        "a: null\nb: ~\n",
        "a: true\nb: false\n",
        "a: 1\nb: -2\nc: 1.5\n",
        "root:\n  child:\n    - 1\n    - 2\n",
        "name: café\nemoji: \"😀\"\n",
        "k: 'it''s'\n",
        "url: http://example.com\n",
        "",
    ] {
        let reference = yaml::to_json(&json!({ "text": text }));
        assert!(
            reference.get("error").is_none(),
            "reference yaml parse failed for {text:?}: {reference}"
        );
        let got = eval(&engine, &compilation, "YamlJson", json!({ "text": text }));
        let got_json: Value =
            serde_json::from_str(got.as_str().unwrap_or("null")).expect("yaml json");
        assert_eq!(got_json, reference, "yaml parse {text:?}");
    }
}

#[test]
fn yaml_stringify_roundtrips_through_grapheme_stdlib() {
    let (engine, compilation) = engine_and_compilation();
    let input = json!({
        "service": "loki",
        "retries": 3,
        "tags": ["prod", "logs"]
    });
    let dumped = yaml::stringify(&json!({ "value": input }));
    let text = dumped["text"].as_str().expect("yaml text");
    let parsed = eval(&engine, &compilation, "YamlJson", json!({ "text": text }));
    let parsed_json: Value = serde_json::from_str(parsed.as_str().unwrap()).unwrap();
    assert_eq!(parsed_json, input);

    let round = eval(
        &engine,
        &compilation,
        "YamlRoundTrip",
        json!({ "text": "service: loki\nretries: 3\ntags:\n  - prod\n  - logs\n" }),
    );
    let round_json: Value = serde_json::from_str(round.as_str().unwrap()).unwrap();
    assert_eq!(round_json, input);
}

#[test]
fn yaml_unsupported_or_malformed_input_fails_closed() {
    let (engine, compilation) = engine_and_compilation();
    assert_eq!(
        eval(
            &engine,
            &compilation,
            "YamlOk",
            json!({ "text": ":\n  - [" })
        ),
        json!(false)
    );
    assert_eq!(
        eval(
            &engine,
            &compilation,
            "YamlOk",
            json!({ "text": "a: &x 1\nb: *x\n" })
        ),
        json!(false)
    );
    let mut deep = String::from("k:\n");
    for i in 0..20 {
        deep.push_str(&"  ".repeat(i + 1));
        deep.push_str("k:\n");
    }
    assert_eq!(
        eval(&engine, &compilation, "YamlOk", json!({ "text": deep })),
        json!(false)
    );
}

#[test]
fn html_clean_text_matches_grapheme_stdlib() {
    let (engine, compilation) = engine_and_compilation();
    let text = "const x = 1;\nKeyboard shortcuts\nReal content line";
    let reference = html::clean_text(&json!({ "text": text }));
    assert_eq!(
        eval(
            &engine,
            &compilation,
            "HtmlClean",
            json!({ "text": text, "max_chars": -1 })
        ),
        reference["text"]
    );
    assert_eq!(
        eval(
            &engine,
            &compilation,
            "HtmlCleanLen",
            json!({ "text": text, "max_chars": -1 })
        ),
        reference["length"]
    );

    let clipped = html::clean_text(&json!({ "text": "Hello world\nMore text", "max_chars": 5 }));
    assert_eq!(
        eval(
            &engine,
            &compilation,
            "HtmlClean",
            json!({ "text": "Hello world\nMore text", "max_chars": 5 })
        ),
        clipped["text"]
    );
}

#[test]
fn html_select_and_to_md_match_grapheme_stdlib_on_simple_cases() {
    let (engine, compilation) = engine_and_compilation();
    let html_src = r#"
            <main>
                <a class="doc" href="https://grapheme-lang.org/docs">Docs</a>
                <a class="doc" href="https://grapheme-lang.org/play">Playground</a>
                <a class="other" href="https://example.com">Other</a>
            </main>
        "#;
    let reference = html::select(&json!({
        "html": html_src,
        "selector": "a.doc",
        "attr": "href"
    }));
    assert_eq!(
        eval(
            &engine,
            &compilation,
            "HtmlSelectCount",
            json!({ "html": html_src, "selector": "a.doc", "attr": "href" })
        ),
        reference["count"]
    );
    assert_eq!(
        eval(
            &engine,
            &compilation,
            "HtmlSelectFirstValue",
            json!({ "html": html_src, "selector": "a.doc", "attr": "href" })
        ),
        reference["values"][0]
    );

    let tag_ref = html::select(&json!({
        "html": "<p>Hi <b>there</b></p><p>Two</p>",
        "selector": "p"
    }));
    assert_eq!(
        eval(
            &engine,
            &compilation,
            "HtmlSelectFirstText",
            json!({ "html": "<p>Hi <b>there</b></p><p>Two</p>", "selector": "p" })
        ),
        tag_ref["texts"][0]
    );

    let md_ref = html::to_md(&json!({ "html": "<h1>Title</h1><p>Hello</p>" }));
    assert_eq!(
        eval(
            &engine,
            &compilation,
            "HtmlMd",
            json!({ "html": "<h1>Title</h1><p>Hello</p>" })
        ),
        md_ref["text"]
    );
    let list_ref = html::to_md(&json!({ "html": "<ul><li>a</li><li>b</li></ul>" }));
    assert_eq!(
        eval(
            &engine,
            &compilation,
            "HtmlMd",
            json!({ "html": "<ul><li>a</li><li>b</li></ul>" })
        ),
        list_ref["text"]
    );
    let entity_ref = html::to_md(&json!({ "html": "<p>A &amp; B &lt; C</p>" }));
    assert_eq!(
        eval(
            &engine,
            &compilation,
            "HtmlMd",
            json!({ "html": "<p>A &amp; B &lt; C</p>" })
        ),
        entity_ref["text"]
    );
}

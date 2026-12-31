//! Statement-body `return` values must reach pipeline callers on the VM path.

use grapheme_sdk::GraphemeEngine;
use serde_json::json;

fn current(result: grapheme_sdk::ExecuteResultPayload) -> serde_json::Value {
    result
        .final_state
        .get("current")
        .cloned()
        .unwrap_or(serde_json::Value::Null)
}

#[test]
fn pipeline_receives_statement_body_tuple_return() {
    let source = r#"
import core from "grapheme/core"

query MakePair on Any -> (Int, String) {
    return (42, "actual return")
}

glyph Main {
    core.value(value: "previous state")
    |> MakePair
    |> core.value(value: $current)
}
"#;

    let result = GraphemeEngine::builder()
        .build()
        .execute_source(source)
        .expect("MakePair pipeline should execute");
    assert_eq!(current(result), json!([42, "actual return"]));
}

#[test]
fn capability_calls_then_return_tuple_not_last_current() {
    let source = r#"
import core from "grapheme/core"
import time from "grapheme/time"
import url from "grapheme/url"

query TwoEchoes on Any -> (Any, Any) {
    let first = core.echo(message: "one")
    let second = core.echo(message: "two")
    return (first, second)
}

query StampAndEncode on Any throws CapabilityError -> (Any, Any) {
    let timestamp = time.unix()?
    let encoded = url.encode(value: "a b")?
    return (timestamp, encoded)
}

query WrapStamp on Any {
    let pair = StampAndEncode()
    if pair is CapabilityError(err) {
        return (err, err)
    } else {
        return pair
    }
}

glyph Main {
    core.value(value: "previous state")
    |> TwoEchoes
    |> core.value(value: $current)
}
"#;

    let result = GraphemeEngine::builder()
        .build()
        .execute_source(source)
        .expect("capability return pipeline should execute");
    assert_eq!(
        current(result),
        json!([{ "message": "one" }, { "message": "two" }])
    );
}

#[test]
fn time_and_url_capability_return_reaches_pipeline_caller() {
    let source = r#"
import core from "grapheme/core"
import time from "grapheme/time"
import url from "grapheme/url"

query StampAndEncode on Any throws CapabilityError -> (Any, Any) {
    let timestamp = time.unix()?
    let encoded = url.encode(value: "a b")?
    return (timestamp, encoded)
}

query WrapStamp on Any {
    let pair = StampAndEncode()
    if pair is CapabilityError(err) {
        return (err, err)
    } else {
        return pair
    }
}

glyph Main {
    core.value(value: "previous state")
    |> WrapStamp
    |> core.value(value: $current)
}
"#;

    let result = GraphemeEngine::builder()
        .build()
        .execute_source(source)
        .expect("time/url return pipeline should execute");
    let value = current(result);
    let items = value
        .as_array()
        .unwrap_or_else(|| panic!("expected returned tuple, got {value}"));
    assert_eq!(
        items.len(),
        2,
        "expected timestamp/encoded tuple, got {value}"
    );
    assert_ne!(
        value,
        items[1].clone(),
        "next pipeline step must receive the returned tuple, not the last capability result"
    );
}

#[test]
fn early_return_from_if_publishes_chosen_value() {
    let source = r#"
import core from "grapheme/core"

query Pick(flag: Bool) -> String {
    if flag {
        return "then"
    }
    return "else"
}

glyph Main {
    core.value(value: "previous state")
    |> Pick(flag: true)
    |> core.value(value: $current)
}
"#;

    let result = GraphemeEngine::builder()
        .build()
        .execute_source(source)
        .expect("early return pipeline should execute");
    assert_eq!(current(result), json!("then"));
}

#[test]
fn match_early_return_publishes_arm_value() {
    let source = r#"
import core from "grapheme/core"

query Label(n: Int) -> String {
    match n {
        0 => { return "zero" }
        _ => { return "other" }
    }
}

glyph Main {
    core.value(value: "previous state")
    |> Label(n: 0)
    |> core.value(value: $current)
}
"#;

    let result = GraphemeEngine::builder()
        .build()
        .execute_source(source)
        .expect("match return pipeline should execute");
    assert_eq!(current(result), json!("zero"));
}

#[test]
fn stdlib_string_methods_execute_in_statement_bodies() {
    let source = r#"
import { Trim, Split } from "std::strings"

query Main() -> Bool {
    let trimmed = Trim(s: "  hi  ")
    let parts = Split(s: "a::b", sep: "::")
    return trimmed == "hi" && parts == ["a", "b"]
}
"#;

    let result = GraphemeEngine::builder()
        .build()
        .execute_source(source)
        .expect("stdlib statement bodies should execute");
    assert_eq!(current(result), json!(true));
}

#[test]
fn coalesce_and_int_to_string_work_in_statement_bodies() {
    let source = r#"
query Main() -> String {
    let missing: String? = None
    let n = 7
    return "col_" + n.to_string() + (missing ?? "")
}
"#;

    let result = GraphemeEngine::builder()
        .build()
        .execute_source(source)
        .expect("coalesce statement body should execute");
    assert_eq!(current(result), json!("col_7"));
}

#[test]
fn csv_yaml_html_stdlib_statement_bodies_execute() {
    let source = r##"
import { ToList } from "std::csv"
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

    let result = GraphemeEngine::builder()
        .build()
        .execute_source(source)
        .expect("csv/yaml/html statement bodies should execute");
    assert_eq!(current(result), json!(true));
}

#[test]
fn unit_variant_names_match_in_statement_bodies() {
    let source = r#"
enum Flag {
    Off,
    On
}

query Encode(flag: Flag) -> String {
    return match flag {
        Flag::Off => "off",
        Flag::On => "on"
    }
}

glyph Main {
    Encode(flag: Flag::On)
}
"#;

    let result = GraphemeEngine::builder()
        .build()
        .execute_source(source)
        .expect("unit variant statement body should execute");
    assert_eq!(current(result), json!("on"));
}

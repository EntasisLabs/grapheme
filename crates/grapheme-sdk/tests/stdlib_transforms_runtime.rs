//! RFC-0019 Stage 6 runtime checks for `std::csv`, `std::yaml`, and `std::html`.

use grapheme_sdk::{GraphemeEngine, TestRunOptions};

fn run_stdlib_tests(source: &str) {
    let engine = GraphemeEngine::builder().build();
    let report = engine
        .run_tests_source(source, &TestRunOptions::all())
        .expect("stdlib transform helpers should compile and run");
    let tests = report.tests.expect("test results");
    assert_eq!(tests.failed_count, 0, "unexpected failures: {tests:#?}");
    assert!(
        tests.passed_count >= 1,
        "expected at least one passing test"
    );
}

#[test]
fn std_csv_helpers_execute_on_the_interpreter() {
    run_stdlib_tests(
        r##"
import { Parse, ParseWith, ToList, StringifyMaps, StringifyRows } from "std::csv"

query Note() -> String {
    let rows = ToList(text: "name,note\nAlice,\"hello, world\"\nBob,\"line \"\"quoted\"\"\"\n").rows
    let empty: Map<String, String> = Map {}
    let row = rows.get(0) ?? empty
    return row.get("note") ?? ""
}

query QuotedNewline() -> String {
    let rows = ToList(text: "a,b\n\"x\ny\",z\n").rows
    let empty: Map<String, String> = Map {}
    return (rows.get(0) ?? empty).get("a") ?? ""
}

query Utf8() -> String {
    let rows = ToList(text: "name\n\"café 😀\"\n").rows
    let empty: Map<String, String> = Map {}
    return (rows.get(0) ?? empty).get("name") ?? ""
}

query TabCell() -> String {
    let parsed = ParseWith(text: "a\tb\n1\t2\n", delimiter: "\t")
    return (parsed.records.get(0) ?? [""]).get(1) ?? ""
}

query RoundTrip() -> String {
    let mut rows: [Map<String, String>] = []
    let mut row: Map<String, String> = Map {}
    row = row.set("name", "Alice")
    row = row.set("note", "hello, world")
    rows = rows.push(row)
    let csv = StringifyMaps(rows: rows, headers: ["name", "note"], delimiter: ",", include_headers: true)
    let parsed = ToList(text: csv.text)
    let empty: Map<String, String> = Map {}
    return (parsed.rows.get(0) ?? empty).get("note") ?? ""
}

test CsvHelpers {
    let parsed = run Parse(text: "a,b\r\n1,2\r\n")
    assert parsed.ok == true
    assert parsed.headers.len() == 2
    assert parsed.records.len() == 1
    let note = run Note()
    assert note == "hello, world"
    let nl = run QuotedNewline()
    assert nl == "x\ny"
    let utf = run Utf8()
    assert utf == "café 😀"
    let tab = run TabCell()
    assert tab == "2"
    let round = run RoundTrip()
    assert round == "hello, world"
    let bad = run ToList(text: "a,b\n1,2,3\n")
    assert bad.ok == false
    let unclosed = run Parse(text: "a,b\n\"oops,2\n")
    assert unclosed.ok == false
    let empty = run ToList(text: "")
    assert empty.ok == true
    assert empty.rows.len() == 0
    let arrays = run StringifyRows(records: [["1", "2"], ["3", "4"]], headers: ["a", "b"], delimiter: ",", include_headers: true)
    assert arrays.ok == true
    assert arrays.text == "a,b\n1,2\n3,4\n"
}
"##,
    );
}

#[test]
fn std_yaml_helpers_execute_on_the_interpreter() {
    run_stdlib_tests(
        r##"
import { Parse, Stringify, ToJsonText, YamlValue } from "std::yaml"

query Sample() -> String {
    return ToJsonText(value: Parse(text: "service: loki\nretries: 3\ntags:\n  - prod\n  - logs\n").value)
}

query Flow() -> String {
    return ToJsonText(value: Parse(text: "{a: 1, b: [true, null, \"x\"]}").value)
}

query Nested() -> String {
    return ToJsonText(value: Parse(text: "root:\n  child:\n    - 1\n    - 2\n").value)
}

query SingleQuoted() -> String {
    return ToJsonText(value: Parse(text: "k: 'it''s'\n").value)
}

query DumpRound() -> String {
    let mut obj: Map<String, YamlValue> = Map {}
    obj = obj.set("service", YamlValue::Text("loki"))
    obj = obj.set("retries", YamlValue::Int(3))
    let dumped = Stringify(value: YamlValue::Object(obj))
    return ToJsonText(value: Parse(text: dumped.text).value)
}

query QuotedOk() -> Bool {
    return Parse(text: "k: \"hello: world\"\n").ok
}

query CommentsOk() -> Bool {
    return Parse(text: "# c\nk: v # trail\n").ok
}

query UtfOk() -> Bool {
    return Parse(text: "name: café\nemoji: \"😀\"\n").ok
}

query UrlJson() -> String {
    return ToJsonText(value: Parse(text: "url: http://example.com\n").value)
}

query EmptyOk() -> Bool {
    return Parse(text: "").ok
}

query BadOk() -> Bool {
    return Parse(text: ":\n  - [").ok
}

query AnchorOk() -> Bool {
    return Parse(text: "a: &x 1\n").ok
}

query DeepOk() -> Bool {
    return Parse(text: Deep()).ok
}

query Deep() -> String {
    let mut text = "k:\n"
    let mut i = 0
    while i < 20 {
        let mut indent = ""
        let mut j = 0
        while j <= i {
            indent = indent + "  "
            j = j + 1
        }
        text = text + indent + "k:\n"
        i = i + 1
    }
    return text
}

test YamlHelpers {
    let sample = run Sample()
    assert sample == "{\"retries\":3,\"service\":\"loki\",\"tags\":[\"prod\",\"logs\"]}"
    let flow = run Flow()
    assert flow == "{\"a\":1,\"b\":[true,null,\"x\"]}"
    let nested = run Nested()
    assert nested == "{\"root\":{\"child\":[1,2]}}"
    let quoted = run QuotedOk()
    assert quoted == true
    let comments = run CommentsOk()
    assert comments == true
    let utf = run UtfOk()
    assert utf == true
    let single = run SingleQuoted()
    assert single == "{\"k\":\"it's\"}"
    let url = run UrlJson()
    assert url == "{\"url\":\"http://example.com\"}"
    let empty = run EmptyOk()
    assert empty == true
    let round = run DumpRound()
    assert round == "{\"retries\":3,\"service\":\"loki\"}"
    let bad = run BadOk()
    assert bad == false
    let anchor = run AnchorOk()
    assert anchor == false
    let deep_ok = run DeepOk()
    assert deep_ok == false
}
"##,
    );
}

#[test]
fn std_html_helpers_execute_on_the_interpreter() {
    run_stdlib_tests(
        r##"
import { Escape, Unescape, StripTags, ExtractText, CleanText, Select, ToMd } from "std::html"

query SelectedHref() -> String {
    let selected = Select(html: "<main><a class=\"doc\" href=\"https://grapheme-lang.org/docs\">Docs</a><a class=\"doc\" href=\"https://grapheme-lang.org/play\">Playground</a></main>", selector: "a.doc", attr: "href", limit: -1)
    return selected.values.get(0) ?? ""
}

test HtmlHelpers {
    let escaped = run Escape(s: "A & B <C>")
    assert escaped == "A &amp; B &lt;C&gt;"
    let un = run Unescape(s: "A &amp; B &#60; C &#x3E; &#233; &nbsp;")
    assert un.ok == true
    assert un.text == "A & B < C > é \u00A0"
    let stripped = run StripTags(html: "<p>Hi <b>there</b></p>")
    assert stripped.text == "Hi there"
    let extracted = run ExtractText(html: "<p>Hi   <b>there</b></p>")
    assert extracted.text == "Hi there"
    let cleaned = run CleanText(text: "const x = 1;\nKeyboard shortcuts\nReal content line", max_chars: -1)
    assert cleaned.text == "Real content line"
    let clipped = run CleanText(text: "Hello world\nMore text", max_chars: 5)
    assert clipped.text == "Hello"
    let href = run SelectedHref()
    assert href == "https://grapheme-lang.org/docs"
    let md = run ToMd(html: "<h1>Title</h1><p>Hello</p>")
    assert md.text == "# Title\n\nHello\n"
    let list = run ToMd(html: "<ul><li>a</li><li>b</li></ul>")
    assert list.text == "- a\n- b\n"
    let nested = run Select(html: "<div><span id=\"x\">A</span></div>", selector: "#x", attr: "", limit: -1)
    assert nested.count == 1
    assert (nested.texts.get(0) ?? "") == "A"
}
"##,
    );
}

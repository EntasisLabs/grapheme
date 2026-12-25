//! RFC-0019 Stage 6: native LLVM emit can load `std::csv`, `std::yaml`, and `std::html`.

use std::process::Command;

fn build_and_run(source: &str, stem: &str) {
    let bin = env!("CARGO_BIN_EXE_grapheme");
    let tmp_dir = std::env::temp_dir().join(format!(
        "grapheme_cli_std_transforms_{stem}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

    let src_path = tmp_dir.join("main.gr");
    std::fs::write(&src_path, source).expect("write main.gr");

    let ll_path = tmp_dir.join("main.ll");
    let build_ll = Command::new(bin)
        .arg("build")
        .arg(&src_path)
        .arg("--emit=llvm")
        .arg("--out")
        .arg(&ll_path)
        .output()
        .expect("run grapheme build --emit=llvm");
    assert!(
        build_ll.status.success(),
        "grapheme build --emit=llvm with std transforms failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_ll.stdout),
        String::from_utf8_lossy(&build_ll.stderr)
    );

    let native_path = tmp_dir.join("main_bin");
    let build_native = Command::new(bin)
        .arg("build")
        .arg(&src_path)
        .arg("--emit=native")
        .arg("-o")
        .arg(&native_path)
        .output()
        .expect("run grapheme build --emit=native");
    assert!(
        build_native.status.success(),
        "grapheme build --emit=native with std transforms failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_native.stdout),
        String::from_utf8_lossy(&build_native.stderr)
    );
    let run_native = Command::new(&native_path)
        .output()
        .expect("run built native binary");
    assert!(
        run_native.status.success(),
        "native binary failed: {}",
        String::from_utf8_lossy(&run_native.stderr)
    );
    let stdout = String::from_utf8_lossy(&run_native.stdout);
    assert!(
        stdout.contains("true") || stdout.trim() == "1",
        "unexpected native stdout: {stdout}"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn grapheme_cli_native_emit_runs_std_csv() {
    build_and_run(
        r##"
import { Parse, ToList, StringifyMaps } from "std::csv"

query Main() -> Bool {
    let parsed = Parse(text: "a,b\r\n1,2\r\n")
    let rows = ToList(text: "name,note\nAlice,\"hello, world\"\nBob,\"line \"\"quoted\"\"\"\n")
    let empty: Map<String, String> = Map {}
    let note = (rows.rows.get(0) ?? empty).get("note") ?? ""
    let utf = ToList(text: "name\n\"café 😀\"\n")
    let utf_name = (utf.rows.get(0) ?? empty).get("name") ?? ""
    let mut out_rows: [Map<String, String>] = []
    let mut row: Map<String, String> = Map {}
    row = row.set("name", "Alice")
    row = row.set("note", "hello, world")
    out_rows = out_rows.push(row)
    let csv = StringifyMaps(rows: out_rows, headers: ["name", "note"], delimiter: ",", include_headers: true)
    let round = ToList(text: csv.text)
    let bad = ToList(text: "a,b\n1,2,3\n")
    return parsed.ok
        && parsed.records.len() == 1
        && rows.ok
        && note == "hello, world"
        && utf.ok
        && utf_name == "café 😀"
        && csv.ok
        && round.ok
        && ((round.rows.get(0) ?? empty).get("note") ?? "") == "hello, world"
        && !bad.ok
}
"##,
        "csv",
    );
}

#[test]
fn grapheme_cli_native_emit_runs_std_yaml() {
    build_and_run(
        r##"
import { Parse, Stringify, ToJsonText, YamlValue } from "std::yaml"

query Main() -> Bool {
    let sample = Parse(text: "service: loki\nretries: 3\ntags:\n  - prod\n  - logs\n")
    let flow = Parse(text: "{a: 1, b: [true, null, \"x\"]}")
    let nested = Parse(text: "root:\n  child:\n    - 1\n    - 2\n")
    let utf = Parse(text: "name: café\nemoji: \"😀\"\n")
    let quoted = Parse(text: "k: \"hello: world\"\n")
    let bad = Parse(text: "a: &x 1\n")
    let mut obj: Map<String, YamlValue> = Map {}
    obj = obj.set("ok", YamlValue::Bool(true))
    let dumped = Stringify(value: YamlValue::Object(obj))
    let round = Parse(text: dumped.text)
    let from = char.from_int(n: 233)
    return sample.ok
        && ToJsonText(value: sample.value) == "{\"retries\":3,\"service\":\"loki\",\"tags\":[\"prod\",\"logs\"]}"
        && flow.ok
        && ToJsonText(value: flow.value) == "{\"a\":1,\"b\":[true,null,\"x\"]}"
        && nested.ok
        && ToJsonText(value: nested.value) == "{\"root\":{\"child\":[1,2]}}"
        && utf.ok
        && ToJsonText(value: utf.value) == "{\"emoji\":\"😀\",\"name\":\"café\"}"
        && quoted.ok
        && !bad.ok
        && dumped.ok
        && round.ok
        && ToJsonText(value: round.value) == "{\"ok\":true}"
        && (from ?? 'x').to_string() == "é"
}
"##,
        "yaml",
    );
}

#[test]
fn grapheme_cli_native_emit_runs_std_html() {
    build_and_run(
        r##"
import { Escape, Unescape, StripTags, CleanText, Select, ToMd } from "std::html"

query Main() -> Bool {
    let un = Unescape(s: "A &amp; B &#60; C &#x3E; &#233;")
    let cleaned = CleanText(text: "const x = 1;\nKeyboard shortcuts\nReal content line", max_chars: -1)
    let selected = Select(html: "<a class=\"doc\" href=\"/docs\">Docs</a>", selector: "a.doc", attr: "href", limit: -1)
    let md = ToMd(html: "<h1>Title</h1><p>Hello</p>")
    let stripped = StripTags(html: "<p>Hi <b>there</b></p>")
    return Escape(s: "<x>") == "&lt;x&gt;"
        && un.ok
        && un.text == "A & B < C > é"
        && cleaned.text == "Real content line"
        && selected.ok
        && selected.count == 1
        && (selected.values.get(0) ?? "") == "/docs"
        && md.ok
        && md.text == "# Title\n\nHello\n"
        && stripped.ok
        && stripped.text == "Hi there"
}
"##,
        "html",
    );
}

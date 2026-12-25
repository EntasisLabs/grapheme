//! RFC-0019 Stage 2: native LLVM emit can load `std::strings`, `std::lists`, and `std::maps`.

use std::process::Command;

#[test]
fn grapheme_cli_native_emit_compiles_std_strings_import() {
    let bin = env!("CARGO_BIN_EXE_grapheme");
    let tmp_dir =
        std::env::temp_dir().join(format!("grapheme_cli_std_strings_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

    let src_path = tmp_dir.join("main.gr");
    std::fs::write(
        &src_path,
        r#"
import { StartsWith, Contains } from "std::strings"

query Main() -> Bool {
    return StartsWith(s: "grapheme", prefix: "graph") && Contains(s: "stdlib", needle: "lib")
}
"#,
    )
    .expect("write main.gr");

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
        "grapheme build --emit=llvm with std::strings failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_ll.stdout),
        String::from_utf8_lossy(&build_ll.stderr)
    );
    let ir = std::fs::read_to_string(&ll_path).expect("read main.ll");
    assert!(ir.contains("@gr_fn_Main(") || ir.contains("Main"));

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
        "grapheme build --emit=native with std::strings failed:\nstdout:\n{}\nstderr:\n{}",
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

    let ns_path = tmp_dir.join("ns.gr");
    std::fs::write(
        &ns_path,
        r#"
import strings from "std::strings"

query Main() -> Bool {
    return strings.StartsWith(s: "grapheme", prefix: "graph")
        && strings::Contains(s: "stdlib", needle: "lib")
}
"#,
    )
    .expect("write ns.gr");
    let ns_ll = tmp_dir.join("ns.ll");
    let build_ns = Command::new(bin)
        .arg("build")
        .arg(&ns_path)
        .arg("--emit=llvm")
        .arg("--out")
        .arg(&ns_ll)
        .output()
        .expect("run namespace grapheme build --emit=llvm");
    assert!(
        build_ns.status.success(),
        "namespace std::strings LLVM emit failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_ns.stdout),
        String::from_utf8_lossy(&build_ns.stderr)
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn grapheme_cli_compile_rejects_unknown_std_module() {
    let bin = env!("CARGO_BIN_EXE_grapheme");
    let tmp_dir =
        std::env::temp_dir().join(format!("grapheme_cli_std_unknown_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");
    let src_path = tmp_dir.join("main.gr");
    std::fs::write(
        &src_path,
        "import { X } from \"std::regex\"\nquery Main() -> Int { return 1 }\n",
    )
    .expect("write main.gr");

    let compile = Command::new(bin)
        .arg("compile")
        .arg(&src_path)
        .arg("--emit")
        .arg("mir")
        .output()
        .expect("run grapheme compile");
    assert!(
        !compile.status.success(),
        "unknown std:: module should fail compile"
    );
    let stderr = String::from_utf8_lossy(&compile.stderr);
    let stdout = String::from_utf8_lossy(&compile.stdout);
    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.contains("unknown stdlib module 'std::regex'"),
        "unexpected output: {combined}"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn grapheme_cli_native_emit_runs_std_lists_maps_and_strings() {
    let bin = env!("CARGO_BIN_EXE_grapheme");
    let tmp_dir =
        std::env::temp_dir().join(format!("grapheme_cli_std_stage2_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

    let src_path = tmp_dir.join("main.gr");
    std::fs::write(
        &src_path,
        r#"
import { Split, Trim, Lower, Lines, Join } from "std::strings"
import { First, Unique, Take, Reverse } from "std::lists"
import { GetOr, Merge, Len } from "std::maps"

query Main() -> Bool {
    let parts = Split(s: "a,b", sep: ",")
    let trimmed = Trim(s: "  x  ")
    let lowered = Lower(s: "AbΩ")
    let lines = Lines(s: "p\r\nq\n")
    let joined = Join(items: parts, sep: "-")
    let first = First(items: [4, 5]) ?? 0
    let uniq = Unique(items: [1, 1, 2])
    let taken = Take(items: [9, 8, 7], n: 2)
    let rev = Reverse(items: [1, 2])
    let base: Map<String, Int> = Map { "a": 1 }
    let overlay: Map<String, Int> = Map { "a": 5, "b": 2 }
    let merged = Merge(base: base, overlay: overlay)
    return joined == "a-b"
        && trimmed == "x"
        && lowered == "abΩ"
        && lines.len() == 2
        && (lines.get(0) ?? "") == "p"
        && (lines.get(1) ?? "") == "q"
        && first == 4
        && uniq.len() == 2
        && (uniq.get(0) ?? 0) == 1
        && (uniq.get(1) ?? 0) == 2
        && taken.len() == 2
        && (taken.get(0) ?? 0) == 9
        && (taken.get(1) ?? 0) == 8
        && rev.len() == 2
        && (rev.get(0) ?? 0) == 2
        && (rev.get(1) ?? 0) == 1
        && GetOr(m: merged, key: "a", fallback: 0) == 5
        && Len(m: merged) == 2
}
"#,
    )
    .expect("write main.gr");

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
        "grapheme build --emit=llvm with std lists/maps/strings failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_ll.stdout),
        String::from_utf8_lossy(&build_ll.stderr)
    );

    let compile_ll = Command::new(bin)
        .arg("compile")
        .arg(&src_path)
        .arg("--emit=llvm")
        .output()
        .expect("run grapheme compile --emit=llvm");
    assert!(
        compile_ll.status.success(),
        "grapheme compile --emit=llvm with std lists/maps/strings failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&compile_ll.stdout),
        String::from_utf8_lossy(&compile_ll.stderr)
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
        "grapheme build --emit=native with std lists/maps/strings failed:\nstdout:\n{}\nstderr:\n{}",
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

    let ns_path = tmp_dir.join("ns.gr");
    std::fs::write(
        &ns_path,
        r#"
import lists from "std::lists"
import maps from "std::maps"

query Main() -> Bool {
    let first = lists.First(items: [3, 4]) ?? 0
    let last = lists::Last(items: [3, 4]) ?? 0
    let m: Map<String, Int> = Map { "k": 6 }
    return first == 3 && last == 4 && maps.GetOr(m: m, key: "k", fallback: 0) == 6
}
"#,
    )
    .expect("write ns.gr");
    let ns_native = tmp_dir.join("ns_bin");
    let build_ns = Command::new(bin)
        .arg("build")
        .arg(&ns_path)
        .arg("--emit=native")
        .arg("-o")
        .arg(&ns_native)
        .output()
        .expect("run namespace grapheme build --emit=native");
    assert!(
        build_ns.status.success(),
        "namespace std::lists/maps native emit failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_ns.stdout),
        String::from_utf8_lossy(&build_ns.stderr)
    );
    let run_ns = Command::new(&ns_native)
        .output()
        .expect("run namespace native binary");
    assert!(
        run_ns.status.success(),
        "namespace native binary failed: {}",
        String::from_utf8_lossy(&run_ns.stderr)
    );
    let ns_stdout = String::from_utf8_lossy(&run_ns.stdout);
    assert!(
        ns_stdout.contains("true") || ns_stdout.trim() == "1",
        "unexpected namespace native stdout: {ns_stdout}"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn grapheme_cli_native_emit_runs_std_encode_url_and_json() {
    let bin = env!("CARGO_BIN_EXE_grapheme");
    let tmp_dir =
        std::env::temp_dir().join(format!("grapheme_cli_std_stage3_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

    let src_path = tmp_dir.join("main.gr");
    std::fs::write(
        &src_path,
        r#"
import { HexEncode, HexDecode, HexDecodeBytes, Base64Encode, Base64Decode, Base64DecodeBytes } from "std::encode"
import { Encode, EncodeUri, Decode, QueryStringify, QueryStringifyMap, Parse as ParseUrl, QueryParam } from "std::url"
import { Parse, Stringify, JsonValue } from "std::json"

query JsonIsInt(text: String) -> Bool {
    return match Parse(text: text).value {
        JsonValue::Int(_) => true,
        _ => false
    }
}

query JsonFloat(text: String) -> Float {
    return match Parse(text: text).value {
        JsonValue::Float(n) => n,
        JsonValue::Int(n) => n as Float,
        _ => 0.0
    }
}

query Main() -> Bool {
    let hexed = HexEncode(s: "grapheme")
    let hex_bytes = HexDecodeBytes(s: hexed)
    let hex_text = HexDecode(s: "c3a9")
    let b64 = Base64Encode(s: "hi")
    let b64_bytes = Base64DecodeBytes(s: b64)
    let b64_text = Base64Decode(s: "8J+YgA==")
    let enc = Encode(s: "a b")
    let uri = EncodeUri(s: "https://example.com/a b")
    let pct = Decode(s: "%C3%A9")
    let params: Map<String, String> = Map { "q": "a b" }
    let qs = QueryStringifyMap(params: params)
    let mut dup: [QueryParam] = []
    dup = dup.push(QueryParam { key: "tag", values: ["a"] })
    dup = dup.push(QueryParam { key: "tag", values: ["b"] })
    let dup_qs = QueryStringify(params: dup)
    let parsed_url = ParseUrl(url: "https://example.com:8080/path?x=1#top")
    let parsed = Parse(text: " { \"b\": [1, true, null], \"a\": \"ok\" } ")
    let text = Stringify(value: parsed.value)
    let uni = Parse(text: "\"\\u00e9\\u4e2d\\uD83D\\uDE00\"")
    let huge = Parse(text: "1e999999999")
    let min_int = Parse(text: "-9223372036854775808")
    let min_float = Parse(text: "-9223372036854775808.0")
    let min_exp = Parse(text: "-9223372036854775808e0")
    let overflow = Parse(text: "9223372036854775808")
    let big = Parse(text: "12345678901234567890")
    let big_exp = Parse(text: "12345678901234567890e2")
    let big_frac = Parse(text: "12345678901234567890.5e-2")
    let big_neg = Parse(text: "-12345678901234567890e-20")
    let big_plain = Parse(text: "12345678901234567000.0")
    let big_exp_plain = Parse(text: "1234567890123456789000.0")
    let big_frac_plain = Parse(text: "123456789012345678.905")
    let big_neg_plain = Parse(text: "-0.12345678901234567890")
    let overflow_plain = Parse(text: "9223372036854775808.0")
    let from = char.from_int(n: 233)
    let mut built: Map<String, JsonValue> = Map {}
    built = built.set("ok", JsonValue::Bool(true))
    return hexed == "6772617068656d65"
        && hex_bytes.ok
        && hex_bytes.bytes.len() == 8
        && (hex_bytes.bytes.get(0) ?? -1) == 103
        && hex_text.ok
        && hex_text.text == "é"
        && b64 == "aGk="
        && b64_bytes.ok
        && b64_bytes.bytes.len() == 2
        && (b64_bytes.bytes.get(0) ?? -1) == 104
        && b64_text.ok
        && b64_text.text == "😀"
        && enc == "a%20b"
        && uri == "https://example.com/a%20b"
        && pct.ok
        && pct.text == "é"
        && qs == "q=a%20b"
        && dup_qs == "tag=a&tag=b"
        && parsed_url.ok
        && (parsed_url.parsed.host ?? "") == "example.com"
        && (parsed_url.parsed.port ?? 0) == 8080
        && parsed_url.parsed.path == "/path"
        && (parsed_url.parsed.fragment ?? "") == "top"
        && parsed.ok
        && text == "{\"a\":\"ok\",\"b\":[1,true,null]}"
        && uni.ok
        && Stringify(value: uni.value) == "\"é中😀\""
        && !huge.ok
        && min_int.ok
        && Stringify(value: min_int.value) == "-9223372036854775808"
        && JsonIsInt(text: "-9223372036854775808")
        && !JsonIsInt(text: "-9223372036854775808.0")
        && !JsonIsInt(text: "-9223372036854775808e0")
        && JsonFloat(text: "-9223372036854775808.0") == JsonFloat(text: "-9223372036854775808e0")
        && JsonFloat(text: "9223372036854775808") == JsonFloat(text: "9223372036854775808.0")
        && JsonFloat(text: "12345678901234567890") == JsonFloat(text: "12345678901234567000.0")
        && JsonFloat(text: "12345678901234567890e2") == JsonFloat(text: "1234567890123456789000.0")
        && JsonFloat(text: "12345678901234567890.5e-2") == JsonFloat(text: "123456789012345678.905")
        && JsonFloat(text: "-12345678901234567890e-20") == JsonFloat(text: "-0.12345678901234567890")
        && (from ?? 'x').to_string() == "é"
        && Stringify(value: JsonValue::Object(built)) == "{\"ok\":true}"
}
"#,
    )
    .expect("write main.gr");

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
        "grapheme build --emit=llvm with std encode/url/json failed:\nstdout:\n{}\nstderr:\n{}",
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
        "grapheme build --emit=native with std encode/url/json failed:\nstdout:\n{}\nstderr:\n{}",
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

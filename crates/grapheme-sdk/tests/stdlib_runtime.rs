//! RFC-0019 Stage 2/3 runtime checks for the first-party `std::` library.

use grapheme_sdk::{GraphemeEngine, TestRunOptions};

fn run_stdlib_tests(source: &str) {
    let engine = GraphemeEngine::builder().build();
    let report = engine
        .run_tests_source(source, &TestRunOptions::all())
        .expect("stdlib helpers should compile and run");
    let tests = report.tests.expect("test results");
    assert_eq!(tests.failed_count, 0, "unexpected failures: {tests:#?}");
    assert!(
        tests.passed_count >= 1,
        "expected at least one passing test"
    );
}

#[test]
fn std_strings_stage1_helpers_execute_on_the_interpreter() {
    run_stdlib_tests(
        r#"
import { StartsWith, EndsWith, Contains, IsEmpty, Len, Slice } from "std::strings"

test StringsHelpers {
    let sw = run StartsWith(s: "grapheme", prefix: "graph")
    assert sw == true
    let ew = run EndsWith(s: "grapheme", suffix: "heme")
    assert ew == true
    let c = run Contains(s: "stdlib", needle: "lib")
    assert c == true
    let empty = run IsEmpty(s: "")
    assert empty == true
    let n = run Len(s: "abcd")
    assert n == 4
    let sl = run Slice(s: "grapheme", start: 0, end: 4)
    assert sl == "grap"
}
"#,
    );
}

#[test]
fn std_strings_stage2_helpers_cover_edge_cases() {
    run_stdlib_tests(
        r#"
import {
    Split, Join, Trim, TrimStart, TrimEnd, Lower, Upper, Lines, Replace, PadStart, PadEnd, Slice
} from "std::strings"

test StringsStage2 {
    let empty_split = run Split(s: "", sep: ",")
    assert empty_split == [""]
    let empty_sep = run Split(s: "ab", sep: "")
    assert empty_sep == ["a", "b"]
    let empty_both = run Split(s: "", sep: "")
    assert empty_both == []
    let parts = run Split(s: "a::b::c", sep: "::")
    assert parts == ["a", "b", "c"]
    let kept = run Split(s: "a,,b,", sep: ",")
    assert kept == ["a", "", "b", ""]
    let joined = run Join(items: ["a", "b"], sep: "-")
    assert joined == "a-b"
    let join_empty = run Join(items: [], sep: ",")
    assert join_empty == ""

    let trimmed = run Trim(s: " \tHi\n ")
    assert trimmed == "Hi"
    let ts = run TrimStart(s: "\r\nX")
    assert ts == "X"
    let te = run TrimEnd(s: "X \t")
    assert te == "X"
    let nbsp = run Trim(s: "\u00A0Hi\u00A0")
    assert nbsp == "\u00A0Hi\u00A0"

    let lowered = run Lower(s: "AbC-Ω")
    assert lowered == "abc-Ω"
    let uppered = run Upper(s: "AbC-Ω")
    assert uppered == "ABC-Ω"

    let lf = run Lines(s: "a\nb\n")
    assert lf == ["a", "b"]
    let crlf = run Lines(s: "a\r\nb")
    assert crlf == ["a", "b"]
    let lone_cr = run Lines(s: "a\rb")
    assert lone_cr == ["a\rb"]
    let empty_lines = run Lines(s: "")
    assert empty_lines == []
    let only_nl = run Lines(s: "\n")
    assert only_nl == [""]

    let replaced = run Replace(s: "aaa", from: "aa", to: "b")
    assert replaced == "ba"
    let replace_empty = run Replace(s: "abc", from: "", to: "x")
    assert replace_empty == "abc"

    let padded = run PadStart(s: "7", width: 3, fill: "0")
    assert padded == "007"
    let pad_cycle = run PadEnd(s: "x", width: 5, fill: "ab")
    assert pad_cycle == "xabab"
    let pad_empty_fill = run PadStart(s: "z", width: 3, fill: "")
    assert pad_empty_fill == "  z"
    let pad_wide = run PadEnd(s: "hello", width: 3, fill: ".")
    assert pad_wide == "hello"

    let oob = run Slice(s: "abcd", start: 2, end: 99)
    assert oob == "cd"
    let inverted = run Slice(s: "abcd", start: 3, end: 1)
    assert inverted == ""
    let neg = run Slice(s: "abcd", start: -4, end: 2)
    assert neg == "ab"
}
"#,
    );
}

#[test]
fn std_lists_helpers_execute_on_the_interpreter() {
    run_stdlib_tests(
        r#"
import {
    IsEmpty, Len, First, Last, Take, Skip, Reverse, Concat, Slice, Contains, IndexOf, Unique
} from "std::lists"

test ListsHelpers {
    let empty = run IsEmpty<Int>(items: [])
    assert empty == true
    let n = run Len(items: [1, 2, 3])
    assert n == 3
    let first = run First(items: [9, 8])
    assert first == 9
    let none_first = run First<Int>(items: [])
    assert none_first == None
    let last = run Last(items: ["a", "b"])
    assert last == "b"
    let taken = run Take(items: [1, 2, 3], n: 2)
    assert taken == [1, 2]
    let take_neg = run Take(items: [1, 2], n: -3)
    assert take_neg == []
    let take_all = run Take(items: [1, 2], n: 9)
    assert take_all == [1, 2]
    let skipped = run Skip(items: [1, 2, 3], n: 1)
    assert skipped == [2, 3]
    let skip_all = run Skip(items: [1], n: 4)
    assert skip_all == []
    let rev = run Reverse(items: [1, 2, 3])
    assert rev == [3, 2, 1]
    let cat = run Concat(left: [1], right: [2, 3])
    assert cat == [1, 2, 3]
    let sliced = run Slice(items: [10, 20, 30, 40], start: 1, end: 3)
    assert sliced == [20, 30]
    let oob = run Slice(items: [10, 20], start: -2, end: 99)
    assert oob == [10, 20]
    let inverted = run Slice(items: [10, 20], start: 2, end: 0)
    assert inverted == []
    let has = run Contains(items: ["a", "b"], target: "b")
    assert has == true
    let idx = run IndexOf(items: [4, 5, 6], target: 5)
    assert idx == 1
    let missing = run IndexOf(items: [4, 5], target: 9)
    assert missing == None
    let uniq = run Unique(items: [1, 2, 1, 3, 2])
    assert uniq == [1, 2, 3]
    let uniq_empty = run Unique<Int>(items: [])
    assert uniq_empty == []
}
"#,
    );
}

#[test]
fn std_maps_helpers_execute_on_the_interpreter() {
    run_stdlib_tests(
        r#"
import { IsEmpty, Len, Has, GetOr, Keys, Values, Entries, Merge, Entry } from "std::maps"

query EmptyMap() -> Map<String, Int> {
    return Map {}
}

query SampleMap() -> Map<String, Int> {
    return Map { "b": 2, "a": 1 }
}

query OverlayMap() -> Map<String, Int> {
    return Map { "b": 8, "c": 3 }
}

query MergeSample() -> Map<String, Int> {
    return Merge(base: SampleMap(), overlay: OverlayMap())
}

query MergeEmpty() -> Map<String, Int> {
    let empty: Map<String, Int> = Map {}
    return Merge(base: empty, overlay: empty)
}

query FirstEntryKey() -> String {
    let entries = Entries(m: SampleMap())
    let first_entry = entries.get(0) ?? Entry { key: "", value: 0 }
    return first_entry.key
}

query FirstEntryValue() -> Int {
    let entries = Entries(m: SampleMap())
    let first_entry = entries.get(0) ?? Entry { key: "", value: 0 }
    return first_entry.value
}

query MergedValue(key: String) -> Int {
    return MergeSample().get(key) ?? 0
}

test MapsHelpers {
    let empty = run EmptyMap()
    let empty_flag = run IsEmpty(m: empty)
    assert empty_flag == true
    let m = run SampleMap()
    let n = run Len(m: m)
    assert n == 2
    let has_a = run Has(m: m, key: "a")
    assert has_a == true
    let missing = run Has(m: m, key: "z")
    assert missing == false
    let got = run GetOr(m: m, key: "a", fallback: 0)
    assert got == 1
    let fallback = run GetOr(m: m, key: "z", fallback: 9)
    assert fallback == 9
    let keys = run Keys(m: m)
    assert keys == ["a", "b"]
    let values = run Values(m: m)
    assert values == [1, 2]
    let entries = run Entries(m: m)
    assert entries.len() == 2
    let first_key = run FirstEntryKey()
    assert first_key == "a"
    let first_value = run FirstEntryValue()
    assert first_value == 1
    let merged_a = run MergedValue(key: "a")
    assert merged_a == 1
    let merged_b = run MergedValue(key: "b")
    assert merged_b == 8
    let merged_c = run MergedValue(key: "c")
    assert merged_c == 3
    let empty_merge = run MergeEmpty()
    let empty_merge_len = run Len(m: empty_merge)
    assert empty_merge_len == 0
}
"#,
    );
}

#[test]
fn namespace_generic_list_helpers_execute() {
    run_stdlib_tests(
        r#"
import lists from "std::lists"
import maps from "std::maps"

query FirstNs() -> Int {
    return lists.First(items: [3, 4]) ?? 0
}

query LastNs() -> Int {
    return lists::Last(items: [3, 4]) ?? 0
}

query SampleMap() -> Map<String, Int> {
    return Map { "k": 5 }
}

query GetNs() -> Int {
    return maps.GetOr(m: SampleMap(), key: "k", fallback: 0)
}

test NamespaceGenerics {
    let first = run FirstNs()
    assert first == 3
    let last = run LastNs()
    assert last == 4
    let got = run GetNs()
    assert got == 5
}
"#,
    );
}

#[test]
fn imported_generic_queries_execute_across_files() {
    let tmp = std::env::temp_dir().join(format!("grapheme_generic_import_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("create tmp dir");
    std::fs::write(
        tmp.join("generic_lib.gr"),
        r#"
query Identity<T>(x: T) -> T {
    return x
}

query First<T>(items: [T]) -> T? {
    if items.len() == 0 {
        return None
    }
    return items.get(0)
}
"#,
    )
    .expect("write generic_lib.gr");
    let main_path = tmp.join("main.gr");
    std::fs::write(
        &main_path,
        r#"
import { Identity, First } from "./generic_lib.gr"

test CrossFileGenerics {
    let a = run Identity<Int>(x: 7)
    assert a == 7
    let b = run First(items: [10, 20])
    assert b == 10
}
"#,
    )
    .expect("write main.gr");

    let engine = GraphemeEngine::builder().build();
    let report = engine
        .run_tests_file(&main_path, &TestRunOptions::all())
        .expect("cross-file generic import should compile and execute");
    let tests = report.tests.expect("test results");
    assert_eq!(tests.failed_count, 0, "unexpected failures: {tests:#?}");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn std_encode_helpers_execute_on_the_interpreter() {
    run_stdlib_tests(
        r#"
import { HexEncode, HexDecode, HexDecodeBytes, Base64Encode, Base64EncodeUrl, Base64Decode, Base64DecodeBytes } from "std::encode"

query HexDecodeText(s: String) -> String {
    return HexDecode(s: s).text
}

query HexDecodeByteList(s: String) -> [Int] {
    return HexDecodeBytes(s: s).bytes
}

query Base64DecodeText(s: String) -> String {
    return Base64Decode(s: s).text
}

query Base64DecodeByteList(s: String) -> [Int] {
    return Base64DecodeBytes(s: s).bytes
}

test EncodeHelpers {
    let hexed = run HexEncode(s: "grapheme")
    assert hexed == "6772617068656d65"
    let decoded = run HexDecodeText(s: "6772617068656d65")
    assert decoded == "grapheme"
    let decoded_up = run HexDecodeText(s: "  0x6772617068656D65  ")
    assert decoded_up == "grapheme"
    let decoded_0x = run HexDecodeText(s: "0X6772617068656D65")
    assert decoded_0x == "grapheme"
    let cafe = run HexDecodeText(s: "c3a9")
    assert cafe == "é"
    let grin = run Base64DecodeText(s: "8J+YgA==")
    assert grin == "😀"
    let empty_hex = run HexDecodeText(s: "")
    assert empty_hex == ""
    let bytes = run HexDecodeByteList(s: "00ff")
    assert bytes.len() == 2
    assert (bytes.get(0) ?? -1) == 0
    assert (bytes.get(1) ?? -1) == 255

    let b64 = run Base64Encode(s: "user:p@ss+word/1")
    assert b64 == "dXNlcjpwQHNzK3dvcmQvMQ=="
    let b64_dec = run Base64DecodeText(s: b64)
    assert b64_dec == "user:p@ss+word/1"
    let url_b64 = run Base64EncodeUrl(s: "subjects?_d=1", pad: false)
    assert url_b64 == "c3ViamVjdHM_X2Q9MQ"
    let url_dec = run Base64DecodeText(s: url_b64)
    assert url_dec == "subjects?_d=1"
    let spaced = run Base64DecodeText(s: "YR==")
    assert spaced == "a"
    let empty_b64 = run Base64DecodeText(s: " \n ")
    assert empty_b64 == ""
    let raw = run Base64DecodeByteList(s: "Z3JhcGhlbWU=")
    assert raw.len() == 8
}
"#,
    );
}

#[test]
fn std_url_helpers_execute_on_the_interpreter() {
    run_stdlib_tests(
        r#"
import { Encode, EncodeUri, Decode, DecodePlus, QueryParse, QueryStringify, Parse, Build, QueryParam } from "std::url"

query SampleParams() -> [QueryParam] {
    let mut tag_values: [String] = []
    tag_values = tag_values.push("a")
    tag_values = tag_values.push("b")
    let mut out: [QueryParam] = []
    out = out.push(QueryParam { key: "query", values: ["{app=\"api\"}"] })
    out = out.push(QueryParam { key: "limit", values: ["100"] })
    out = out.push(QueryParam { key: "since", values: ["15m"] })
    out = out.push(QueryParam { key: "tag", values: tag_values })
    return out
}

query ParsedHost() -> String {
    let parsed = Parse(url: "https://loki.internal:3100/loki/api/v1/query_range?limit=50&query=%7Bjob%3D%22varlogs%22%7D#top")
    return parsed.parsed.host ?? ""
}

query ParsedPort() -> Int {
    let parsed = Parse(url: "https://loki.internal:3100/loki/api/v1/query_range?limit=50")
    return parsed.parsed.port ?? 0
}

query ParsedPath() -> String {
    let parsed = Parse(url: "https://loki.internal:3100/loki/api/v1/query_range?limit=50")
    return parsed.parsed.path
}

query ParsedFragment() -> String {
    let parsed = Parse(url: "https://loki.internal:3100/x#top")
    return parsed.parsed.fragment ?? ""
}

query ParsedQueryValue() -> String {
    let parsed = Parse(url: "https://example.com/?q=a+b")
    let first = parsed.parsed.params.get(0) ?? QueryParam { key: "", values: [""] }
    return first.values.get(0) ?? ""
}

query EncodeLogql() -> String {
    return Encode(s: "{app=\"api\", env=~\"prod.*\"} |= \"error\"")
}

query DecodeLogql() -> String {
    return Decode(s: EncodeLogql()).text
}

query DecodePlusText(s: String) -> String {
    return DecodePlus(s: s).text
}

query DecodeText(s: String) -> String {
    return Decode(s: s).text
}

query StringifySample() -> String {
    return QueryStringify(params: SampleParams())
}

query ParseSampleQuery() -> [QueryParam] {
    return QueryParse(query: StringifySample()).params
}

query BuiltUrl() -> String {
    let params: Map<String, String> = Map { "query": "{job=\"varlogs\"}", "limit": "50" }
    let mut list: [QueryParam] = []
    for (k, v) in params {
        let mut values: [String] = []
        values = values.push(v)
        list = list.push(QueryParam { key: k, values: values })
    }
    return Build(base: "https://loki.internal:3100/", path: "/loki/api/v1/query_range", params: list, fragment: "top").text
}

test UrlHelpers {
    let encoded = run EncodeLogql()
    let decoded = run DecodeLogql()
    assert decoded == "{app=\"api\", env=~\"prod.*\"} |= \"error\""
    let uri = run EncodeUri(s: "https://example.com/a b")
    assert uri == "https://example.com/a%20b"
    let plus = run DecodePlusText(s: "a+b")
    assert plus == "a b"
    let plain_plus = run DecodeText(s: "a+b")
    assert plain_plus == "a+b"
    let utf8 = run DecodeText(s: "%C3%A9")
    assert utf8 == "é"
    let emoji = run DecodeText(s: "%F0%9F%98%80")
    assert emoji == "😀"

    let qs = run StringifySample()
    assert qs == "limit=100&query=%7Bapp%3D%22api%22%7D&since=15m&tag=a&tag=b"
    let parsed_qs = run ParseSampleQuery()
    assert parsed_qs.len() == 4

    let host = run ParsedHost()
    assert host == "loki.internal"
    let port = run ParsedPort()
    assert port == 3100
    let path = run ParsedPath()
    assert path == "/loki/api/v1/query_range"
    let frag = run ParsedFragment()
    assert frag == "top"
    let qv = run ParsedQueryValue()
    assert qv == "a b"
    let built = run BuiltUrl()
    assert built == "https://loki.internal:3100/loki/api/v1/query_range?limit=50&query=%7Bjob%3D%22varlogs%22%7D#top"
}
"#,
    );
}

#[test]
fn std_json_helpers_execute_on_the_interpreter() {
    run_stdlib_tests(
        r#"
import { Parse, Stringify, StringifyPretty, JsonValue } from "std::json"

query ParseAndStringify(text: String) -> String {
    return Stringify(value: Parse(text: text).value)
}

query Nested() -> String {
    return ParseAndStringify(text: " { \"b\": [1, true, null, \"x\\n\"], \"a\": { \"k\": 1.5 } } ")
}

query Escapes() -> String {
    let parsed = Parse(text: "\"\\\"\\\\\\/\\b\\f\\n\\r\\t\\u0041\"")
    return match parsed.value {
        JsonValue::Text(text) => text,
        _ => ""
    }
}

query PrettyOk() -> String {
    let mut obj: Map<String, JsonValue> = Map {}
    obj = obj.set("ok", JsonValue::Bool(true))
    return StringifyPretty(value: JsonValue::Object(obj))
}

test JsonHelpers {
    let n = run ParseAndStringify(text: "null")
    assert n == "null"
    let t = run ParseAndStringify(text: "true")
    assert t == "true"
    let i = run ParseAndStringify(text: "-12")
    assert i == "-12"
    let nested = run Nested()
    assert nested == "{\"a\":{\"k\":1.5},\"b\":[1,true,null,\"x\\n\"]}"
    let escaped = run Escapes()
    assert escaped == "\"\\/\u0008\u000c\n\r\tA"
    let pretty = run PrettyOk()
    assert pretty == "{\n  \"ok\": true\n}"
    let e_acute = run ParseAndStringify(text: "\"\\u00e9\"")
    assert e_acute == "\"é\""
    let cjk = run ParseAndStringify(text: "\"\\u4e2d\"")
    assert cjk == "\"中\""
    let grin = run ParseAndStringify(text: "\"\\uD83D\\uDE00\"")
    assert grin == "\"😀\""
    let min_int = run ParseAndStringify(text: "-9223372036854775808")
    assert min_int == "-9223372036854775808"
}
"#,
    );
}

#[test]
fn std_stage3_hardening_cases_execute_on_the_interpreter() {
    run_stdlib_tests(
        r#"
import { HexDecode, Base64Decode } from "std::encode"
import { Decode, QueryStringify, QueryParam, Parse as ParseUrl } from "std::url"
import { Parse, Stringify, JsonValue } from "std::json"

query HexOk(s: String) -> Bool {
    return HexDecode(s: s).ok
}

query B64Ok(s: String) -> Bool {
    return Base64Decode(s: s).ok
}

query UrlOk(s: String) -> Bool {
    return Decode(s: s).ok
}

query JsonOk(text: String) -> Bool {
    return Parse(text: text).ok
}

query JsonIsInt(text: String) -> Bool {
    return match Parse(text: text).value {
        JsonValue::Int(_) => true,
        _ => false
    }
}

query JsonInt(text: String) -> Int {
    return match Parse(text: text).value {
        JsonValue::Int(n) => n,
        _ => 0
    }
}

query JsonFloat(text: String) -> Float {
    return match Parse(text: text).value {
        JsonValue::Float(n) => n,
        JsonValue::Int(n) => n as Float,
        _ => 0.0
    }
}

query OverflowFloatsOk() -> Bool {
    let big = JsonFloat(text: "12345678901234567890")
    let big_plain = JsonFloat(text: "12345678901234567000.0")
    let big_exp = JsonFloat(text: "12345678901234567890e2")
    let big_exp_plain = JsonFloat(text: "1234567890123456789000.0")
    let big_frac = JsonFloat(text: "12345678901234567890.5e-2")
    let big_frac_plain = JsonFloat(text: "123456789012345678.905")
    let big_neg = JsonFloat(text: "-12345678901234567890e-20")
    let big_neg_plain = JsonFloat(text: "-0.12345678901234567890")
    let overflow_float = JsonFloat(text: "9223372036854775808")
    let overflow_plain = JsonFloat(text: "9223372036854775808.0")
    let min_dot = JsonFloat(text: "-9223372036854775808.0")
    let min_exp = JsonFloat(text: "-9223372036854775808e0")
    return big == big_plain && big_exp == big_exp_plain && big_frac == big_frac_plain && big_neg == big_neg_plain && overflow_float == overflow_plain && min_dot == min_exp
}

query DuplicateKeys() -> String {
    let mut params: [QueryParam] = []
    params = params.push(QueryParam { key: "tag", values: ["a"] })
    params = params.push(QueryParam { key: "tag", values: ["b"] })
    return QueryStringify(params: params)
}

query LowerHost() -> String {
    let parsed = ParseUrl(url: "HTTP://Exämple.COM/")
    return parsed.parsed.host ?? ""
}

query Deep() -> String {
    let mut text = ""
    let mut i = 0
    while i < 130 {
        text = text + "["
        i = i + 1
    }
    i = 0
    while i < 130 {
        text = text + "]"
        i = i + 1
    }
    return text
}

test HardenedStage3 {
    let hex_ok = run HexOk(s: "c3a9")
    assert hex_ok == true
    let bad_hex = run HexOk(s: "ff")
    assert bad_hex == false
    let pad = run B64Ok(s: "=")
    assert pad == true
    let bad_url = run UrlOk(s: "%FF")
    assert bad_url == false
    let unpaired = run JsonOk(text: "\"\\uD800\"")
    assert unpaired == false
    let huge = run JsonOk(text: "1e999999999")
    assert huge == false
    let overflow = run JsonOk(text: "9223372036854775808")
    assert overflow == true
    let min_is_int = run JsonIsInt(text: "-9223372036854775808")
    assert min_is_int == true
    let min_int = run JsonInt(text: "-9223372036854775808")
    assert min_int == -9223372036854775808
    let min_float = run JsonIsInt(text: "-9223372036854775808.0")
    assert min_float == false
    let min_exp = run JsonIsInt(text: "-9223372036854775808e0")
    assert min_exp == false
    let floats_ok = run OverflowFloatsOk()
    assert floats_ok == true
    let keys = run DuplicateKeys()
    assert keys == "tag=a&tag=b"
    let host = run LowerHost()
    assert host == "Exämple.COM"
    let nested = run Deep()
    let deep_ok = run JsonOk(text: nested)
    assert deep_ok == false
}
"#,
    );
}

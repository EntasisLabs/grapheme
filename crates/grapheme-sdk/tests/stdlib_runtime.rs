//! RFC-0019 Stage 2 runtime checks for `std::strings`, `std::lists`, and `std::maps`.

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

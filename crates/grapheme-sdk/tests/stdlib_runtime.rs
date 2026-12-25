//! RFC-0019 Stage 1 runtime checks for `std::strings` and cross-file generics.

use grapheme_sdk::{GraphemeEngine, TestRunOptions};

#[test]
fn std_strings_helpers_execute_on_the_interpreter() {
    let source = r#"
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
"#;
    let engine = GraphemeEngine::builder().build();
    let report = engine
        .run_tests_source(source, &TestRunOptions::all())
        .expect("std::strings helpers should compile and run");
    let tests = report.tests.expect("test results");
    assert_eq!(tests.failed_count, 0, "unexpected failures: {tests:#?}");
    assert_eq!(tests.passed_count, 1);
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

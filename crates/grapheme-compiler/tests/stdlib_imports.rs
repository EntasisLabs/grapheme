//! RFC-0019 Stage 2: reserved `std::` imports, non-shadowing, and cross-file generics.

use std::path::PathBuf;
use std::sync::Arc;

use grapheme_compiler::{
    compile, parser, pipeline::compile_program, CompileOptions, Compiler, CompilerOptions,
    MemoryModuleResolver,
};

fn compile_with_resolver(
    source: &str,
    resolver: MemoryModuleResolver,
    source_path: Option<&str>,
) -> Result<grapheme_compiler::CompiledScript, grapheme_compiler::CompilerError> {
    Compiler::compile_source(
        source,
        CompilerOptions {
            compile_options: CompileOptions {
                source_path: source_path.map(PathBuf::from),
                module_resolver: Some(Arc::new(resolver)),
                ..CompileOptions::default()
            },
            entrypoint: None,
        },
    )
}

fn compile_err(source: &str) -> String {
    compile(source)
        .expect_err("expected compilation failure")
        .to_string()
}

#[test]
fn named_import_from_std_strings_compiles() {
    let source = r#"
import { StartsWith, Contains, IsEmpty } from "std::strings"

query Main() -> Bool {
    return StartsWith(s: "grapheme", prefix: "graph")
        && Contains(s: "stdlib", needle: "lib")
        && !IsEmpty(s: "x")
}
"#;
    compile(source).expect("named std::strings import should compile without a source path");
}

#[test]
fn namespace_import_from_std_strings_compiles() {
    let source = r#"
import strings from "std::strings"

query Main() -> Bool {
    return strings.StartsWith(s: "grapheme", prefix: "graph")
        && strings::EndsWith(s: "grapheme", suffix: "heme")
}
"#;
    compile(source).expect("namespace std::strings import should compile");
}

#[test]
fn std_prefix_is_not_shadowed_by_user_files() {
    let mut resolver = MemoryModuleResolver::new().with_project_root("/proj");
    resolver.insert(
        "/proj/std/strings.gr",
        "query StartsWith(s: String, prefix: String) -> Bool { return false }\n",
    );
    resolver.insert(
        "/proj/strings.gr",
        "query StartsWith(s: String, prefix: String) -> Bool { return false }\n",
    );
    resolver.insert(
        "/proj/main.gr",
        r#"
import { StartsWith } from "std::strings"

query Main() -> Bool {
    return StartsWith(s: "grapheme", prefix: "graph")
}
"#,
    );

    compile_with_resolver(
        r#"
import { StartsWith } from "std::strings"

query Main() -> Bool {
    return StartsWith(s: "grapheme", prefix: "graph")
}
"#,
        resolver,
        Some("/proj/main.gr"),
    )
    .expect("std::strings must resolve to the embedded library, not user files");
}

#[test]
fn unknown_std_module_is_rejected() {
    let err = compile_err(
        r#"
import { Parse } from "std::regex"

query Main() -> Int { return 1 }
"#,
    );
    assert!(
        err.contains("unknown stdlib module 'std::regex'"),
        "unexpected error: {err}"
    );
}

#[test]
fn named_import_from_std_encode_url_and_json_compiles() {
    let source = r#"
import { HexEncode, Base64Encode } from "std::encode"
import { Encode, QueryStringifyMap, Parse as ParseUrl } from "std::url"
import { Parse, Stringify } from "std::json"

query Main() -> Bool {
    let hexed = HexEncode(s: "grapheme")
    let b64 = Base64Encode(s: "hi")
    let enc = Encode(s: "a b")
    let params: Map<String, String> = Map { "q": "a b" }
    let qs = QueryStringifyMap(params: params)
    let parsed = ParseUrl(url: "https://example.com:8080/path?x=1")
    let value = Parse(text: "{\"ok\":true}")
    let text = Stringify(value: value.value)
    return hexed == "6772617068656d65"
        && b64 == "aGk="
        && enc == "a%20b"
        && qs == "q=a%20b"
        && parsed.ok
        && (parsed.parsed.host ?? "") == "example.com"
        && value.ok
        && text == "{\"ok\":true}"
}
"#;
    compile(source).expect("named std::encode/url/json imports should compile");
}

#[test]
fn namespace_import_from_std_encode_url_and_json_compiles() {
    let source = r#"
import encode from "std::encode"
import url from "std::url"
import json from "std::json"

query Main() -> String {
    let hexed = encode.HexEncode(s: "ab")
    let enc = url::Encode(s: "x y")
    let value = json.Parse(text: "[1,2]")
    return hexed + enc + json.Stringify(value: value.value)
}
"#;
    compile(source).expect("namespace std::encode/url/json imports should compile");
}

#[test]
fn named_import_from_std_lists_and_maps_compiles() {
    let source = r#"
import { First, Unique } from "std::lists"
import { GetOr, Merge, Entry, Entries } from "std::maps"

query Main() -> Int {
    let first = First(items: [10, 20]) ?? 0
    let uniq = Unique(items: [1, 1, 2])
    let base: Map<String, Int> = Map { "a": 1 }
    let overlay: Map<String, Int> = Map { "a": 2, "b": 3 }
    let merged = Merge(base: base, overlay: overlay)
    let entries = Entries(m: merged)
    let got = GetOr(m: merged, key: "b", fallback: 0)
    return first + uniq.len() + got + entries.len()
}
"#;
    compile(source).expect("named std::lists and std::maps imports should compile");
}

#[test]
fn namespace_import_from_std_lists_and_maps_compiles() {
    let source = r#"
import lists from "std::lists"
import maps from "std::maps"
import strings from "std::strings"

query Main() -> Int {
    let first = lists.First(items: [4, 5]) ?? 0
    let last = lists::Last(items: [4, 5]) ?? 0
    let m: Map<String, Int> = Map { "n": 7 }
    let got = maps.GetOr(m: m, key: "n", fallback: 0)
    let trimmed = strings.Trim(s: "  hi  ")
    return first + last + got + trimmed.len()
}
"#;
    compile(source).expect("namespace std::lists/maps/strings imports should compile");
}

#[test]
fn std_lists_and_maps_are_not_shadowed_by_user_files() {
    let mut resolver = MemoryModuleResolver::new().with_project_root("/proj");
    resolver.insert(
        "/proj/lists.gr",
        "query First<T>(items: [T]) -> T? { return None }\n",
    );
    resolver.insert(
        "/proj/maps.gr",
        "query Len<K: Key, V>(m: Map<K, V>) -> Int { return 99 }\n",
    );
    compile_with_resolver(
        r#"
import { First } from "std::lists"
import { Len } from "std::maps"

query Main() -> Int {
    let m: Map<String, Int> = Map { "a": 1 }
    return (First(items: [8, 9]) ?? 0) + Len(m: m)
}
"#,
        resolver,
        Some("/proj/main.gr"),
    )
    .expect("std::lists and std::maps must resolve to the embedded library");
}

#[test]
fn imported_std_lists_generics_work_across_files() {
    let named = r#"
import { First, Take } from "std::lists"

query Main() -> Int {
    let a = First<Int>(items: [7, 8]) ?? 0
    let b = Take(items: [1, 2, 3], n: 2)
    return a + b.len()
}
"#;
    compile(named).expect("named import of std::lists generics should compile");

    let namespaced = r#"
import lists from "std::lists"

query Main() -> Int {
    let a = lists.First(items: [7, 8]) ?? 0
    let b = lists::Take(items: [1, 2, 3], n: 2)
    return a + b.len()
}
"#;
    compile(namespaced).expect("namespace import of std::lists generics should compile");
}

#[test]
fn std_path_traversal_is_rejected() {
    let err = compile_err(
        r#"
import { StartsWith } from "std::../strings"

query Main() -> Int { return 1 }
"#,
    );
    assert!(
        err.contains("invalid stdlib import") || err.contains("path traversal"),
        "unexpected error: {err}"
    );
}

#[test]
fn grapheme_core_capability_import_still_works() {
    let source = r#"
import core from "grapheme/core"

query Main {
    core.echo(message: "ok")
}
"#;
    compile(source).expect("grapheme/core capability import must keep working");
}

#[test]
fn named_import_from_grapheme_core_is_still_rejected() {
    let err = compile_err(
        r#"
import { split } from "grapheme/core"

query Main() -> Int { return 1 }
"#,
    );
    assert!(
        err.contains("named import from 'grapheme/core'"),
        "unexpected error: {err}"
    );
}

#[test]
fn generic_definitions_can_be_imported_across_files() {
    let mut resolver = MemoryModuleResolver::new().with_project_root("/proj");
    resolver.insert(
        "/proj/generic_lib.gr",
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
    );

    let named = r#"
import { Identity, First } from "./generic_lib.gr"

query Main() -> Int {
    let a = Identity<Int>(x: 7)
    let b = First(items: [10, 20]) ?? 0
    return a + b
}
"#;
    compile_with_resolver(named, resolver.clone(), Some("/proj/main.gr"))
        .expect("named import of generic queries should compile");

    // Namespace method calls with explicit type args (`ns.Identity<Int>(...)`)
    // do not parse today. Inferred namespace calls and `::` calls are the
    // forms Stage 2 can rely on if they compile.
    let namespaced = r#"
import generic_lib from "./generic_lib.gr"

query Main() -> Int {
    let a = generic_lib.Identity(x: 7)
    let b = generic_lib::First(items: [10, 20]) ?? 0
    return a + b
}
"#;
    compile_with_resolver(namespaced, resolver, Some("/proj/ns.gr"))
        .expect("namespace import of generic queries should compile");
}

#[test]
fn is_file_import_path_recognizes_std_prefix() {
    assert!(grapheme_compiler::is_file_import_path("std::strings"));
    assert!(grapheme_compiler::is_file_import_path("std::lists"));
    assert!(grapheme_compiler::is_file_import_path("std::maps"));
    assert!(grapheme_compiler::is_file_import_path("std::encode"));
    assert!(grapheme_compiler::is_file_import_path("std::url"));
    assert!(grapheme_compiler::is_file_import_path("std::json"));
    assert!(grapheme_compiler::is_stdlib_import_path("std::strings"));
    assert!(grapheme_compiler::is_stdlib_import_path("std::lists"));
    assert!(grapheme_compiler::is_stdlib_import_path("std::maps"));
    assert!(grapheme_compiler::is_stdlib_import_path("std::encode"));
    assert!(grapheme_compiler::is_stdlib_import_path("std::url"));
    assert!(grapheme_compiler::is_stdlib_import_path("std::json"));
    assert!(!grapheme_compiler::is_file_import_path("grapheme/core"));
}

#[test]
fn parse_accepts_std_import_syntax() {
    parser::parse(
        "import { StartsWith } from \"std::strings\"\nquery Main() -> Int { return 1 }\n",
    )
    .expect("std:: import is existing string-literal import syntax");
}

#[test]
fn compile_program_links_std_strings() {
    let ast = parser::parse(
        "import { Len } from \"std::strings\"\nquery Main() -> Int { return Len(s: \"abcd\") }\n",
    )
    .unwrap();
    compile_program(ast, CompileOptions::default()).expect("link embedded stdlib");
}

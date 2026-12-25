//! RFC-0019 Stage 1: reserved `std::` imports, non-shadowing, and cross-file generics.

use std::path::PathBuf;
use std::sync::Arc;

use grapheme_compiler::{
    CompileOptions, Compiler, CompilerOptions, MemoryModuleResolver, compile, parser,
    pipeline::compile_program,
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
import { Map } from "std::lists"

query Main() -> Int { return 1 }
"#,
    );
    assert!(
        err.contains("unknown stdlib module 'std::lists'"),
        "unexpected error: {err}"
    );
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
    assert!(grapheme_compiler::is_stdlib_import_path("std::strings"));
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

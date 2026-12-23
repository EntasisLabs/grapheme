use std::path::{Path, PathBuf};

use grapheme_compiler::{ast::Definition, mir_verify, parser};
use grapheme_sdk::{GraphemeEngine, TestRunOptions};
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

/// Extract `(kind_tag, name)` pairs from the Stage 0 Rust AST for 1-for-1 differential checking.
fn rust_ast_decl_summary(program: &grapheme_compiler::ast::Program) -> Vec<(String, String)> {
    program
        .definitions
        .iter()
        .filter_map(|def| match def {
            Definition::Struct(s) => Some(("StructDecl".to_string(), s.name.clone())),
            Definition::Enum(e) => Some(("EnumDecl".to_string(), e.name.clone())),
            Definition::Error(e) => Some(("ErrorDecl".to_string(), e.name.clone())),
            Definition::Contract(c) => Some(("ContractDecl".to_string(), c.name.clone())),
            Definition::Sign(s) => {
                let target_name = match &s.target {
                    grapheme_compiler::ast::TypeRef::Named(n)
                    | grapheme_compiler::ast::TypeRef::Generic { name: n, .. } => n.clone(),
                    other => format!("{other:?}"),
                };
                Some(("SignOrOn".to_string(), target_name))
            }
            Definition::Query(q) => Some(("FnDecl".to_string(), q.name.clone())),
            Definition::Mutation(m) => Some(("FnDecl".to_string(), m.name.clone())),
            Definition::Task(t) => Some(("FnDecl".to_string(), t.name.clone())),
            Definition::Proof(p) => Some(("ProofDecl".to_string(), p.name.clone())),
            Definition::Test(t) => Some(("TestDecl".to_string(), t.name.clone())),
            Definition::Const(c) => Some(("ConstDecl".to_string(), c.name.clone())),
            _ => None,
        })
        .collect()
}

/// Extract `(kind_tag, name)` pairs from the Stage 1 self-hosted Grapheme AST JSON.
fn self_hosted_decl_summary(output: &Value) -> Vec<(String, String)> {
    let decls = output["program"]["decls"]
        .as_array()
        .expect("program.decls array");
    decls
        .iter()
        .map(|d| {
            let variant = d["$variant"].as_str().expect("TopDecl $variant");
            let inner = &d["$values"][0];
            match variant {
                "SignDecl" | "OnBlockDecl" => (
                    "SignOrOn".to_string(),
                    inner["target_name"]
                        .as_str()
                        .expect("target_name")
                        .to_string(),
                ),
                other => (
                    other.to_string(),
                    inner["name"].as_str().expect("decl name").to_string(),
                ),
            }
        })
        .collect()
}

#[test]
fn compiler_parser_gr_compiles_verifies_mir_and_passes_smoke_test() {
    let parser_path = repo_root().join("compiler/parser.gr");
    let engine = GraphemeEngine::builder().build();

    let compilation = engine
        .compile_file_for_eval(&parser_path)
        .unwrap_or_else(|e| panic!("failed to compile compiler/parser.gr:\n{e}"));
    for func in &compilation.mir.functions {
        mir_verify::verify_function(func).unwrap_or_else(|e| {
            panic!(
                "MIR verification failed for '{}' in compiler/parser.gr:\n{e}",
                func.name
            )
        });
    }

    let report = engine
        .run_tests_file(&parser_path, &TestRunOptions::all())
        .unwrap_or_else(|e| panic!("failed to run compiler/parser.gr tests:\n{e}"));
    assert!(
        report.passed,
        "compiler/parser.gr tests or proofs failed:\n{report:#?}"
    );
}

#[test]
fn self_hosted_parser_parses_all_five_compiler_files_and_matches_rust_ast() {
    // Debug Rust builds of recursive statement evaluation use larger stack frames;
    // run on an explicit 16MB thread stack so CI passes cleanly across all platforms.
    std::thread::Builder::new()
        .name("self-hosted-parser-test".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let parser_path = root.join("compiler/parser.gr");
            let engine = GraphemeEngine::builder().build();
            let compilation = engine
                .compile_file_for_eval(&parser_path)
                .expect("compiler/parser.gr compiles");

            for rel in [
                "compiler/span.gr",
                "compiler/token.gr",
                "compiler/lexer.gr",
                "compiler/ast.gr",
                "compiler/parser.gr",
            ] {
                let full = root.join(rel);
                let src = std::fs::read_to_string(&full)
                    .unwrap_or_else(|e| panic!("failed to read {rel}: {e}"));

                // Stage 0 Rust parser
                let rust_ast = parser::parse(&src)
                    .unwrap_or_else(|e| panic!("Stage 0 Rust parser failed on {rel}:\n{e}"));

                // Stage 1 Self-Hosted Grapheme parser!
                let gr_output = engine
                    .eval_statement_op(&compilation, "Parse", &json!({ "source": src }))
                    .unwrap_or_else(|e| panic!("Stage 1 Grapheme Parse failed on {rel}:\n{e}"));

                let errors = gr_output["errors"]
                    .as_array()
                    .expect("ParseOutput.errors array");
                assert!(
                    errors.is_empty(),
                    "Stage 1 Grapheme parser reported errors on {rel}:\n{errors:#?}"
                );

                let gr_imports = gr_output["program"]["imports"]
                    .as_array()
                    .expect("program.imports array");
                assert_eq!(
                    gr_imports.len(),
                    rust_ast.imports.len(),
                    "import count mismatch on {rel}"
                );

                let expected_decls = rust_ast_decl_summary(&rust_ast);
                let actual_decls = self_hosted_decl_summary(&gr_output);
                assert_eq!(
                    actual_decls, expected_decls,
                    "top-level declaration mismatch between Stage 1 Grapheme AST and Stage 0 Rust AST on {rel}"
                );
            }
        })
        .expect("spawn self-hosted parser thread")
        .join()
        .expect("self-hosted parser thread panicked");
}

#[test]
fn self_hosted_parser_pratt_precedence_and_error_recovery() {
    let parser_path = repo_root().join("compiler/parser.gr");
    let engine = GraphemeEngine::builder().build();
    let compilation = engine
        .compile_file_for_eval(&parser_path)
        .expect("compiler/parser.gr compiles");

    // 1. Pratt precedence: `1 + 2 * 3` must parse as `Binary("+", 1, Binary("*", 2, 3))`
    // and right-associative `a ?? b ?? c` must parse as `Binary("??", a, Binary("??", b, c))`.
    let prec_src = r#"
query Prec() -> Int {
    let a = 1 + 2 * 3
    let b = x ?? y ?? z
    return a
}
"#;
    let out = engine
        .eval_statement_op(&compilation, "Parse", &json!({ "source": prec_src }))
        .expect("precedence sample parses");
    assert_eq!(out["errors"].as_array().unwrap().len(), 0);
    let body = out["program"]["decls"][0]["$values"][0]["body"]
        .as_array()
        .expect("fn body stmts");

    // First stmt: `let a = 1 + 2 * 3`
    let add_expr = &body[0]["value"];
    assert_eq!(add_expr["$variant"].as_str(), Some("Binary"));
    assert_eq!(add_expr["op"].as_str(), Some("+"));
    assert_eq!(add_expr["left"]["$variant"].as_str(), Some("IntLit"));
    assert_eq!(add_expr["right"]["$variant"].as_str(), Some("Binary"));
    assert_eq!(add_expr["right"]["op"].as_str(), Some("*"));

    // Second stmt: `let b = x ?? y ?? z` -> right-associative!
    let coal_expr = &body[1]["value"];
    assert_eq!(coal_expr["$variant"].as_str(), Some("Binary"));
    assert_eq!(coal_expr["op"].as_str(), Some("??"));
    assert_eq!(coal_expr["left"]["$variant"].as_str(), Some("Ident"));
    assert_eq!(coal_expr["right"]["$variant"].as_str(), Some("Binary"));
    assert_eq!(coal_expr["right"]["op"].as_str(), Some("??"));

    // 2. Malformed input recovers with structured ParseError(s) without panicking.
    let broken = "query Bad( { return }";
    let err_out = engine
        .eval_statement_op(&compilation, "Parse", &json!({ "source": broken }))
        .expect("malformed input should return ParseOutput without crashing");
    let errs = err_out["errors"].as_array().unwrap();
    assert!(
        !errs.is_empty(),
        "expected structured ParseError on malformed syntax"
    );
}

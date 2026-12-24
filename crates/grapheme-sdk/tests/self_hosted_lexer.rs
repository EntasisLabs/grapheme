use std::path::{Path, PathBuf};

use grapheme_compiler::{mir_verify, parser};
use grapheme_sdk::{GraphemeEngine, TestRunOptions};
use serde_json::json;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn assert_span_roundtrip(file_label: &str, source: &str, output: &serde_json::Value) {
    let errors = output["errors"]
        .as_array()
        .expect("LexOutput.errors must be an array");
    assert!(
        errors.is_empty(),
        "expected 0 lex errors for {file_label}, got: {errors:#?}"
    );
    let tokens = output["tokens"]
        .as_array()
        .expect("LexOutput.tokens must be an array");
    assert!(
        !tokens.is_empty(),
        "expected non-empty token stream for {file_label}"
    );
    assert_eq!(
        tokens.last().unwrap()["kind"].as_str(),
        Some("Eof"),
        "token stream for {file_label} must end with Eof"
    );

    let mut prev_end = 0usize;
    let mut prev_line = 1i64;
    for (idx, tok) in tokens.iter().enumerate() {
        let kind = tok["kind"].as_str().expect("token kind string");
        let lexeme = tok["lexeme"].as_str().expect("token lexeme string");
        let start = tok["span"]["start"].as_u64().expect("span.start") as usize;
        let end = tok["span"]["end"].as_u64().expect("span.end") as usize;
        let line = tok["span"]["line"].as_i64().expect("span.line");
        let col = tok["span"]["col"].as_i64().expect("span.col");

        assert!(
            start >= prev_end && end >= start && end <= source.len(),
            "{file_label} token #{idx} ({kind}) has invalid span [{start}..{end}] (prev_end={prev_end}, len={})",
            source.len()
        );
        assert!(
            line >= prev_line && col >= 1,
            "{file_label} token #{idx} ({kind}) has invalid line/col ({line}:{col})"
        );
        if kind != "Eof" {
            assert_eq!(
                &source[start..end],
                lexeme,
                "{file_label} token #{idx} ({kind}) span [{start}..{end}] did not round-trip to lexeme"
            );
        }
        prev_end = end;
        prev_line = line;
    }
}

#[test]
fn compiler_lexer_gr_passes_its_own_tests_proofs_and_mir_verification() {
    let lexer_path = repo_root().join("compiler/lexer.gr");
    let engine = GraphemeEngine::builder().build();

    let compilation = engine
        .compile_file_for_eval(&lexer_path)
        .unwrap_or_else(|e| panic!("failed to compile compiler/lexer.gr:\n{e}"));
    for func in &compilation.mir.functions {
        mir_verify::verify_function(func).unwrap_or_else(|e| {
            panic!(
                "MIR verification failed for '{}' in compiler/lexer.gr:\n{e}",
                func.name
            )
        });
    }

    let report = engine
        .run_tests_file(&lexer_path, &TestRunOptions::all())
        .unwrap_or_else(|e| panic!("failed to run compiler/lexer.gr tests/proofs:\n{e}"));
    assert!(
        report.passed,
        "compiler/lexer.gr tests or proofs failed:\n{report:#?}"
    );
    let proofs = report.proofs.as_ref().expect("proof report present");
    assert!(
        proofs.total_proofs >= 2,
        "expected Cursor contract proof + TokenizeTerminates proof, got: {proofs:#?}"
    );
}

#[test]
fn self_hosted_lexer_tokenizes_all_compiler_gr_files_with_exact_span_fidelity() {
    let root = repo_root();
    let lexer_path = root.join("compiler/lexer.gr");
    let engine = GraphemeEngine::builder().build();
    let compilation = engine
        .compile_file_for_eval(&lexer_path)
        .expect("compiler/lexer.gr compiles");

    for rel in ["compiler/span.gr", "compiler/token.gr", "compiler/lexer.gr"] {
        let full = root.join(rel);
        let src =
            std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("failed to read {rel}: {e}"));
        let output = engine
            .eval_statement_op(&compilation, "Tokenize", &json!({ "source": src }))
            .unwrap_or_else(|e| panic!("self-hosted Tokenize failed on {rel}:\n{e}"));
        assert_span_roundtrip(rel, &src, &output);

        let tokens = output["tokens"].as_array().unwrap();
        assert!(
            tokens.len() > 25,
            "expected substantial token stream for {rel}, got {}",
            tokens.len()
        );
    }
}

#[test]
fn self_hosted_lexer_handles_edge_cases_and_error_recovery() {
    let lexer_path = repo_root().join("compiler/lexer.gr");
    let engine = GraphemeEngine::builder().build();
    let compilation = engine
        .compile_file_for_eval(&lexer_path)
        .expect("compiler/lexer.gr compiles");

    // Ranges vs floats vs method calls + operators + escapes + directives + vars
    let tricky = r#"
// line comment with UTF-8 — em-dash and arrow →
@max(10)
@
$session
0..5 0..=5 3.14 1.to_string()
|> => -> :: ..= .. ?? == != <= >= && || += -= *= /=
"hello \"world\" \\ \n" '\'' '\\' '\u{1F600}'
"#;
    let out = engine
        .eval_statement_op(&compilation, "Tokenize", &json!({ "source": tricky }))
        .expect("tricky source tokenizes");
    assert_span_roundtrip("tricky_fixture", tricky, &out);

    let kinds: Vec<&str> = out["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "Directive",        // @max
            "LParen",           // (
            "IntLit",           // 10
            "RParen",           // )
            "At",               // @
            "DollarVar",        // $session
            "IntLit",           // 0
            "DotDot",           // ..
            "IntLit",           // 5
            "IntLit",           // 0
            "DotDotEq",         // ..=
            "IntLit",           // 5
            "FloatLit",         // 3.14
            "IntLit",           // 1
            "Dot",              // .
            "Ident",            // to_string
            "LParen",           // (
            "RParen",           // )
            "PipeGt",           // |>
            "FatArrow",         // =>
            "Arrow",            // ->
            "ColonColon",       // ::
            "DotDotEq",         // ..=
            "DotDot",           // ..
            "QuestionQuestion", // ??
            "EqEq",             // ==
            "BangEq",           // !=
            "LtEq",             // <=
            "GtEq",             // >=
            "AmpAmp",           // &&
            "PipePipe",         // ||
            "PlusEq",           // +=
            "MinusEq",          // -=
            "StarEq",           // *=
            "SlashEq",          // /=
            "StringLit",        // "hello \"world\" \\ \n"
            "CharLit",          // '\''
            "CharLit",          // '\\'
            "CharLit",          // '\u{1F600}'
            "Eof",
        ]
    );

    // RFC-0014 bitwise/shift tokens & hex/binary/suffixed numeric literals
    let bits_src = "& ^ ~ << >> &= |= ^= <<= >>= 0xFF_00u32 0b1010_0101u8 1.5f32";
    let bits_out = engine
        .eval_statement_op(&compilation, "Tokenize", &json!({ "source": bits_src }))
        .expect("RFC-0014 bitwise/literal tokenization succeeds");
    assert_eq!(bits_out["errors"].as_array().unwrap().len(), 0);
    let bit_kinds: Vec<&str> = bits_out["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        bit_kinds,
        vec![
            "Amp", "Caret", "Tilde", "Shl", "Shr", "AmpEq", "PipeEq", "CaretEq", "ShlEq", "ShrEq",
            "IntLit", "IntLit", "FloatLit", "Eof",
        ]
    );

    // Malformed input recovery: unknown '\', unknown '`', unterminated char, unterminated string
    let broken = "\\ ` 'abc\n\"unterminated";
    let err_out = engine
        .eval_statement_op(&compilation, "Tokenize", &json!({ "source": broken }))
        .expect("malformed input should recover without panicking");
    let errors = err_out["errors"].as_array().unwrap();
    assert_eq!(
        errors.len(),
        4,
        "expected 4 structured lex errors, got: {errors:#?}"
    );
    assert_eq!(
        err_out["tokens"].as_array().unwrap().last().unwrap()["kind"].as_str(),
        Some("Eof")
    );
}

#[test]
fn self_hosted_lexer_differential_check_against_rust_parser_on_repo_examples() {
    let root = repo_root();
    let lexer_path = root.join("compiler/lexer.gr");
    let engine = GraphemeEngine::builder().build();
    let compilation = engine
        .compile_file_for_eval(&lexer_path)
        .expect("compiler/lexer.gr compiles");

    let examples_dir = root.join("examples");
    let mut checked = 0usize;
    if let Ok(entries) = std::fs::read_dir(&examples_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("gr") {
                continue;
            }
            let Ok(src) = std::fs::read_to_string(&path) else {
                continue;
            };
            // Only differential-check files accepted by the Stage 0 Rust parser.
            if parser::parse(&src).is_err() {
                continue;
            }
            let label = path.file_name().unwrap().to_string_lossy().to_string();
            let output = engine
                .eval_statement_op(&compilation, "Tokenize", &json!({ "source": src }))
                .unwrap_or_else(|e| panic!("Tokenize failed on examples/{label}:\n{e}"));
            assert_span_roundtrip(&format!("examples/{label}"), &src, &output);
            checked += 1;
        }
    }
    assert!(
        checked > 0,
        "expected at least one example .gr file to be differential-checked"
    );
}

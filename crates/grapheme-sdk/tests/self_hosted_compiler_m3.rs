use std::path::{Path, PathBuf};

use grapheme_artifact::{MirInst, MirProgram, MirTerminator};
use grapheme_compiler::mir_verify;
use grapheme_compiler::{LoadedSource, prepare_bootstrap_sources};
use grapheme_sdk::{GraphemeEngine, TestRunOptions};
use serde_json::{Value as Json, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn diag_codes(arr: &Json) -> Vec<String> {
    arr.as_array()
        .expect("diagnostics array")
        .iter()
        .map(|d| d["code"].as_str().expect("diagnostic code").to_string())
        .collect()
}

#[test]
fn compiler_m3_modules_compile_verify_mir_and_pass_smoke_tests() {
    let root = repo_root();
    let engine = GraphemeEngine::builder().build();

    // Compiling compiler/mir.gr transitively compiles all 9 self-hosted compiler modules.
    let mir_path = root.join("compiler/mir.gr");
    let compilation = engine
        .compile_file_for_eval(&mir_path)
        .unwrap_or_else(|e| panic!("failed to compile compiler/mir.gr:\n{e}"));
    for func in &compilation.mir.functions {
        mir_verify::verify_function(func).unwrap_or_else(|e| {
            panic!(
                "Stage 0 MIR verification failed for '{}' in compiler/mir.gr:\n{e}",
                func.name
            )
        });
    }

    for rel in [
        "compiler/types.gr",
        "compiler/check.gr",
        "compiler/ownership.gr",
        "compiler/mir.gr",
    ] {
        let full = root.join(rel);
        let report = engine
            .run_tests_file(&full, &TestRunOptions::all())
            .unwrap_or_else(|e| panic!("failed to run tests in {rel}:\n{e}"));
        assert!(report.passed, "{rel} tests or proofs failed:\n{report:#?}");
    }
}

#[test]
fn self_hosted_compiler_compiles_entire_compiler_frontend_to_verified_mir() {
    // Run on a 32MB thread stack so debug Rust frames for recursive AST/CFG passes
    // across all 9 self-hosted compiler modules (~5,500+ LOC) never overflow on any platform.
    std::thread::Builder::new()
        .name("self-hosted-m3-bootstrap".to_string())
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let mir_path = root.join("compiler/mir.gr");
            let engine = GraphemeEngine::builder().build();
            let compilation = engine
                .compile_file_for_eval(&mir_path)
                .expect("compiler/mir.gr compiles");

            let compiler_files = [
                "compiler/span.gr",
                "compiler/token.gr",
                "compiler/lexer.gr",
                "compiler/ast.gr",
                "compiler/parser.gr",
                "compiler/types.gr",
                "compiler/check.gr",
                "compiler/ownership.gr",
                "compiler/mir.gr",
            ];
            let compiler_modules: Vec<LoadedSource> = compiler_files
                .iter()
                .map(|rel| LoadedSource {
                    canonical_id: (*rel).to_string(),
                    source: std::fs::read_to_string(root.join(rel))
                        .unwrap_or_else(|e| panic!("failed to read {rel}: {e}")),
                })
                .collect();
            let prepared = prepare_bootstrap_sources(&compiler_modules)
                .unwrap_or_else(|e| panic!("prepare M3 bootstrap sources: {e}"));
            let sources: Vec<String> = prepared.iter().map(|m| m.source.clone()).collect();

            // Stage 1 Self-Hosted Compiler compiles ALL 9 modules of ITSELF
            // (Tokenize -> Parse -> TypeCheck -> OwnershipCheck -> CFG MIR Lower -> Artifact JSON)!
            let out = engine
                .eval_statement_op(
                    &compilation,
                    "CompileModulesToMirJson",
                    &json!({ "sources": sources }),
                )
                .unwrap_or_else(|e| panic!("Stage 1 CompileModulesToMirJson failed:\n{e}"));

            let parse_errs = out["parse_errors"].as_array().expect("parse_errors");
            assert!(
                parse_errs.is_empty(),
                "Stage 1 reported parse errors on compiler/*.gr:\n{parse_errs:#?}"
            );
            let type_errs = out["type_errors"].as_array().expect("type_errors");
            assert!(
                type_errs.is_empty(),
                "Stage 1 reported type errors on compiler/*.gr:\n{type_errs:#?}"
            );
            let own_errs = out["ownership_errors"].as_array().expect("ownership_errors");
            assert!(
                own_errs.is_empty(),
                "Stage 1 reported ownership errors on compiler/*.gr:\n{own_errs:#?}"
            );

            // Deserialize Stage 1's pure-Grapheme JSON output DIRECTLY into `grapheme_artifact::MirProgram`
            // with zero adapter or schema translation.
            let mir_json = out["mir_json"].as_str().expect("mir_json string");
            let mir_program: MirProgram = serde_json::from_str(mir_json).unwrap_or_else(|e| {
                panic!("Stage 1 MIR JSON failed to deserialize into grapheme_artifact::MirProgram:\n{e}")
            });

            assert!(
                mir_program.functions.len() >= 100,
                "expected >= 100 lowered MIR functions across all 9 compiler/*.gr modules, got {}",
                mir_program.functions.len()
            );

            // Independently verify EVERY SINGLE Stage 1 emitted MirFunction using Stage 0's
            // strict CFG ownership, borrow, initialization, cleanup, and escape verifier!
            let mut total_blocks = 0usize;
            let mut total_insts = 0usize;
            for func in &mir_program.functions {
                total_blocks += func.blocks.len();
                total_insts += func.blocks.iter().map(|b| b.instructions.len()).sum::<usize>();
                mir_verify::verify_function(func).unwrap_or_else(|e| {
                    panic!(
                        "Stage 0 mir_verify::verify_function REJECTED Stage 1 MIR for '{}':\n{e}\nMIR:\n{func:#?}",
                        func.name
                    )
                });
            }

            assert!(
                total_blocks >= 500,
                "expected >= 500 verified CFG basic blocks across compiler/*.gr, got {total_blocks}"
            );
            assert!(
                total_insts >= 1_000,
                "expected >= 1,000 verified MIR instructions across compiler/*.gr, got {total_insts}"
            );
        })
        .expect("spawn M3 bootstrap thread")
        .join()
        .expect("M3 bootstrap thread panicked");
}

#[test]
fn self_hosted_type_and_ownership_checkers_reject_adversarial_programs() {
    std::thread::Builder::new()
        .name("self-hosted-m3-adversarial".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let mir_path = repo_root().join("compiler/mir.gr");
            let engine = GraphemeEngine::builder().build();
            let compilation = engine
                .compile_file_for_eval(&mir_path)
                .expect("compiler/mir.gr compiles");

            // ── Type Checker Adversarial Cases ──
            let type_cases: &[(&str, &str, &str)] = &[
                (
                    "let_type_mismatch",
                    "query F() -> Int { let x: Int = \"oops\"\n return x }",
                    "type_mismatch",
                ),
                (
                    "immutable_assign",
                    "query F() -> Int { let x = 1\n x = 2\n return x }",
                    "immutable_assign",
                ),
                (
                    "undefined_var",
                    "query F() -> Int { return missing_name }",
                    "undefined_var",
                ),
                (
                    "break_outside_loop",
                    "query F() { break }",
                    "break_outside_loop",
                ),
                (
                    "return_type_mismatch",
                    "query F() -> Int { return \"not an int\" }",
                    "return_type_mismatch",
                ),
                (
                    "non_optional_coalesce",
                    "query F() -> Int { let x = 1\n return x ?? 2 }",
                    "non_optional_coalesce",
                ),
                (
                    "ref_quarantine_struct",
                    "struct Bad { text: ref String }",
                    "ref_quarantine",
                ),
                (
                    "ref_quarantine_map",
                    "query F(s: String) { let m = Map { \"k\": ref s } }",
                    "ref_quarantine",
                ),
                (
                    "undeclared_throw",
                    "error Boom { message: String } error Other { message: String } query F() throws Other { fail Boom { message: \"x\" } }",
                    "undeclared_throw",
                ),
            ];

            for (label, src, expected_code) in type_cases {
                let out = engine
                    .eval_statement_op(&compilation, "CompileSourceToMirJson", &json!({ "source": src }))
                    .unwrap_or_else(|e| panic!("CompileSourceToMirJson failed on {label}: {e}"));
                let codes = diag_codes(&out["type_errors"]);
                assert!(
                    codes.iter().any(|c| c == expected_code),
                    "type test '{label}' expected diagnostic '{expected_code}', got {codes:?}\nfull: {out:#}"
                );
            }

            // ── Ownership & Borrow Checker Adversarial Cases ──
            let own_cases: &[(&str, &str, &str)] = &[
                (
                    "use_after_move_linear",
                    "query F(s: String) -> String { let a = move s\n return s }",
                    "use_after_move",
                ),
                (
                    "use_after_move_branch_join",
                    "query F(s: String, flag: Bool) -> String { if flag { let a = move s }\n return s }",
                    "use_after_move",
                ),
                (
                    "use_after_move_in_loop",
                    "query F(s: String) { @max(3) while true { let a = move s } }",
                    "use_after_move",
                ),
                (
                    "move_while_borrowed",
                    "query F(s: String) -> String { let r = ref s\n let b = move s\n return b }",
                    "move_while_borrowed",
                ),
                (
                    "aliasing_mut_call",
                    "query Swap(mut a: Int, mut b: Int) {} query F() { let mut x = 1\n Swap(a: mut x, b: mut x) }",
                    "aliasing_mut",
                ),
                (
                    "mutate_while_borrowed",
                    "query F() { let mut s = \"hi\"\n let r = ref s\n s = \"bye\" }",
                    "aliasing_mut",
                ),
                (
                    "mut_required_arg",
                    "query Bump(mut x: Int) {} query F() { let x = 1\n Bump(x: mut x) }",
                    "mut_required",
                ),
                (
                    "ref_escape_local",
                    "query F() -> ref String { let local = \"hi\"\n return ref local }",
                    "ref_escape",
                ),
                (
                    "ref_escape_unanchored_param",
                    "query F(a: String, b: String) -> ref String on a { return ref b }",
                    "ref_escape",
                ),
                (
                    "ref_struct_escape_local",
                    "ref struct Slice { text: ref String } query F() -> Slice { let local = \"hi\"\n return Slice { text: ref local } }",
                    "ref_escape",
                ),
            ];

            for (label, src, expected_code) in own_cases {
                let out = engine
                    .eval_statement_op(&compilation, "CompileSourceToMirJson", &json!({ "source": src }))
                    .unwrap_or_else(|e| panic!("CompileSourceToMirJson failed on {label}: {e}"));
                let codes = diag_codes(&out["ownership_errors"]);
                assert!(
                    codes.iter().any(|c| c == expected_code),
                    "ownership test '{label}' expected diagnostic '{expected_code}', got {codes:?}\nfull: {out:#}"
                );
            }
        })
        .expect("spawn adversarial thread")
        .join()
        .expect("adversarial thread panicked");
}

#[test]
fn self_hosted_mir_lowers_complex_cfg_ownership_and_passes_mir_verify() {
    std::thread::Builder::new()
        .name("self-hosted-m3-cfg".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let mir_path = repo_root().join("compiler/mir.gr");
            let engine = GraphemeEngine::builder().build();
            let compilation = engine
                .compile_file_for_eval(&mir_path)
                .expect("compiler/mir.gr compiles");

            let src = r#"
error BadInput {
    message: String
}

ref struct DualView {
    left: ref String
    right: ref String
}

enum Step {
    Go(Int),
    Stop
}

query MakeView(a: String, b: String) -> DualView on a | b {
    return DualView { left: ref a, right: ref b }
}

query ComplexCfg(mut items: [Int], source: String, flag: Bool, step: Step) throws BadInput -> Int {
    let mut total = 0
    if flag {
        let moved_copy = source
        let consumed = move moved_copy
        total += consumed.len()
    } else {
        let r = ref source
        total += r.len()
    }

    @max(10)
    while total < 100 {
        total += 10
        if total > 50 {
            break
        }
    }

    for ref x in items {
        total += x
    }

    match step {
        Step::Go(n) => {
            total += n
        },
        Step::Stop => {
            fail BadInput { message: "stopped" }
        }
    }

    let opt: Int? = 5
    let unwrapped = opt?
    return total + unwrapped
}
"#;

            let out = engine
                .eval_statement_op(
                    &compilation,
                    "CompileSourceToMirJson",
                    &json!({ "source": src }),
                )
                .expect("CompileSourceToMirJson succeeds");

            assert!(out["parse_errors"].as_array().unwrap().is_empty());
            assert!(out["type_errors"].as_array().unwrap().is_empty());
            assert!(out["ownership_errors"].as_array().unwrap().is_empty());

            let mir_json = out["mir_json"].as_str().expect("mir_json");
            let mir_program: MirProgram =
                serde_json::from_str(mir_json).expect("valid grapheme_artifact::MirProgram JSON");
            assert_eq!(mir_program.functions.len(), 2);

            for func in &mir_program.functions {
                mir_verify::verify_function(func).unwrap_or_else(|e| {
                    panic!(
                        "mir_verify rejected Stage 1 MIR for '{}': {e}\n{func:#?}",
                        func.name
                    )
                });
            }

            // Verify `MakeView` emitted `AggregateBorrow` with `return_on = ["a", "b"]`.
            let make_view = &mir_program.functions[0];
            assert_eq!(make_view.name, "MakeView");
            assert_eq!(make_view.return_on, vec!["a", "b"]);
            assert!(
                make_view.blocks.iter().any(|b| b
                    .instructions
                    .iter()
                    .any(|i| matches!(i, MirInst::AggregateBorrow { .. }))),
                "expected AggregateBorrow in MakeView MIR:\n{make_view:#?}"
            );

            // Verify `ComplexCfg` emitted genuine CFG basic blocks with Branch, Switch, Goto,
            // Move, Borrow, ReleaseBorrow, Drop, Return, and Unwind!
            let complex = &mir_program.functions[1];
            assert_eq!(complex.name, "ComplexCfg");
            assert!(
                complex.blocks.len() >= 10,
                "expected rich CFG blocks, got {}",
                complex.blocks.len()
            );
            let has_branch = complex
                .blocks
                .iter()
                .any(|b| matches!(b.terminator, MirTerminator::Branch { .. }));
            let has_switch = complex
                .blocks
                .iter()
                .any(|b| matches!(b.terminator, MirTerminator::Switch { .. }));
            let has_goto = complex
                .blocks
                .iter()
                .any(|b| matches!(b.terminator, MirTerminator::Goto { .. }));
            let has_unwind = complex
                .blocks
                .iter()
                .any(|b| matches!(b.terminator, MirTerminator::Unwind));
            let has_return = complex
                .blocks
                .iter()
                .any(|b| matches!(b.terminator, MirTerminator::Return { .. }));
            let has_move = complex.blocks.iter().any(|b| {
                b.instructions
                    .iter()
                    .any(|i| matches!(i, MirInst::Move { .. }))
            });
            let has_borrow = complex.blocks.iter().any(|b| {
                b.instructions
                    .iter()
                    .any(|i| matches!(i, MirInst::Borrow { .. }))
            });
            let has_release = complex.blocks.iter().any(|b| {
                b.instructions
                    .iter()
                    .any(|i| matches!(i, MirInst::ReleaseBorrow { .. }))
            });
            let has_drop = complex.blocks.iter().any(|b| {
                b.instructions
                    .iter()
                    .any(|i| matches!(i, MirInst::Drop { .. }))
            });
            assert!(has_branch && has_switch && has_goto && has_unwind && has_return);
            assert!(has_move && has_borrow && has_release && has_drop);
        })
        .expect("spawn cfg thread")
        .join()
        .expect("cfg thread panicked");
}

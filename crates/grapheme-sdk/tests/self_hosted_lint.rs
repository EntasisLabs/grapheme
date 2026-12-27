use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use grapheme_compiler::mir_verify;
use grapheme_compiler::{LoadedSource, prepare_bootstrap_sources};
use grapheme_sdk::GraphemeEngine;
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn lint_source_via_stage0(
    engine: &GraphemeEngine,
    comp: &grapheme_compiler::CompilationArtifact,
    file: &str,
    source: &str,
) -> Value {
    engine
        .eval_statement_op(
            comp,
            "LintSource",
            &json!({ "file": file, "source": source }),
        )
        .unwrap_or_else(|e| panic!("LintSource failed on {file}: {e:?}"))
}

fn rule_names(out: &Value) -> Vec<String> {
    out["findings"]
        .as_array()
        .expect("findings array")
        .iter()
        .map(|f| f["rule"].as_str().expect("rule string").to_string())
        .collect()
}

#[test]
fn compiler_lint_gr_compiles_verifies_mir_and_passes_smoke_test() {
    std::thread::Builder::new()
        .name("lint-smoke".to_string())
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let engine = GraphemeEngine::builder().build();
            let lint_path = root.join("compiler/lint.gr");
            let comp = engine
                .compile_file_for_eval(&lint_path)
                .expect("compiler/lint.gr should compile cleanly");

            for func in &comp.mir.functions {
                mir_verify::verify_function(func).unwrap_or_else(|e| {
                    panic!("MIR verification failed for '{}': {e}", func.name);
                });
            }

            let out = lint_source_via_stage0(
                &engine,
                &comp,
                "smoke.gr",
                "query Classify(k: Int) -> Int { if k == 1 { return 10 } else if k == 2 { return 20 } else { return 0 } }",
            );
            assert!(out["parse_errors"].as_array().unwrap().is_empty());
            assert_eq!(rule_names(&out), vec!["prefer-match-if-chain"]);
        })
        .expect("spawn thread")
        .join()
        .expect("thread panicked");
}

#[test]
fn self_hosted_linter_covers_all_11_rules_and_suppressions() {
    std::thread::Builder::new()
        .name("lint-all-rules".to_string())
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let engine = GraphemeEngine::builder().build();
            let comp = engine
                .compile_file_for_eval(root.join("compiler/lint.gr"))
                .expect("compiler/lint.gr compiles");

            // 1. prefer-match-if-chain (positive + negative)
            let r1_bad = lint_source_via_stage0(
                &engine,
                &comp,
                "r1_bad.gr",
                r#"
query Dispatch(k: Int) -> Int {
    if k == 1 || k == 2 {
        return 10
    } else if k == 3 {
        return 30
    } else {
        return 0
    }
}
"#,
            );
            assert_eq!(rule_names(&r1_bad), vec!["prefer-match-if-chain"]);

            let r1_good = lint_source_via_stage0(
                &engine,
                &comp,
                "r1_good.gr",
                r#"
query Dispatch(k: Int) -> Int {
    match k {
        1 | 2 => { return 10 },
        3 => { return 30 },
        _ => { return 0 }
    }
}
"#,
            );
            assert!(rule_names(&r1_good).is_empty());

            // 2. prefer-coalesce-optional (else branch + guard return + negative)
            let r2_bad = lint_source_via_stage0(
                &engine,
                &comp,
                "r2_bad.gr",
                r#"
query UnwrapA(x: Int?) -> Int {
    if x is None {
        return 42
    } else {
        return x
    }
}
query UnwrapB(x: Int?) -> Int {
    if x is None {
        return 42
    }
    return x
}
"#,
            );
            assert_eq!(
                rule_names(&r2_bad),
                vec!["prefer-coalesce-optional", "prefer-coalesce-optional"]
            );

            let r2_good = lint_source_via_stage0(
                &engine,
                &comp,
                "r2_good.gr",
                "query Unwrap(x: Int?) -> Int { return x ?? 42 }",
            );
            assert!(rule_names(&r2_good).is_empty());

            // 3. collapsible-if (positive + negative with optional narrowing)
            let r3_bad = lint_source_via_stage0(
                &engine,
                &comp,
                "r3_bad.gr",
                r#"
query Check(a: Bool, b: Bool) -> Int {
    if a {
        if b {
            return 1
        }
    }
    return 0
}
"#,
            );
            assert_eq!(rule_names(&r3_bad), vec!["collapsible-if"]);

            let r3_narrow = lint_source_via_stage0(
                &engine,
                &comp,
                "r3_narrow.gr",
                r#"
query Check(x: Int?) -> Int {
    if !(x is None) {
        if x > 0 {
            return x
        }
    }
    return 0
}
"#,
            );
            // Note: `!(x is None)` is a BoolCond; true narrowing `if x is None` does not fire.
            let _ = r3_narrow;
            let r3_is_none = lint_source_via_stage0(
                &engine,
                &comp,
                "r3_is_none.gr",
                r#"
query Check(x: Int?, flag: Bool) -> Int {
    if x is None {
        if flag {
            return 1
        }
    }
    return 0
}
"#,
            );
            assert!(rule_names(&r3_is_none).is_empty());

            // 4. manual-index-loop
            let r4_bad = lint_source_via_stage0(
                &engine,
                &comp,
                "r4_bad.gr",
                r#"
query Sum(xs: [Int]) -> Int {
    let mut total = 0
    let mut i = 0
    @max(100)
    while i < xs.len() {
        let v = xs.get(i) ?? 0
        total += v
        i += 1
    }
    return total
}
"#,
            );
            assert_eq!(rule_names(&r4_bad), vec!["manual-index-loop"]);

            let r4_good = lint_source_via_stage0(
                &engine,
                &comp,
                "r4_good.gr",
                r#"
query Sum(xs: [Int]) -> Int {
    let mut total = 0
    for v in xs {
        total += v
    }
    return total
}
"#,
            );
            assert!(rule_names(&r4_good).is_empty());

            // 5. manual-list-rebuild-loop
            let r5_bad = lint_source_via_stage0(
                &engine,
                &comp,
                "r5_bad.gr",
                r#"
query CopyList(xs: [Int]) -> [Int] {
    let mut out: [Int] = []
    for x in xs {
        out = out.push(x)
    }
    return out
}
"#,
            );
            assert_eq!(rule_names(&r5_bad), vec!["manual-list-rebuild-loop"]);

            // 6. repeated-loop-skeleton
            let r6_bad = lint_source_via_stage0(
                &engine,
                &comp,
                "r6_bad.gr",
                r#"
query A(xs: [Int]) -> Int {
    let mut acc = 0
    for x in xs {
        if x > 0 {
            acc += x
        } else {
            acc -= x
        }
    }
    return acc
}
query B(ys: [Int]) -> Int {
    let mut sum = 0
    for y in ys {
        if y > 0 {
            sum += y
        } else {
            sum -= y
        }
    }
    return sum
}
query C(zs: [Int]) -> Int {
    let mut res = 0
    for z in zs {
        if z > 0 {
            res += z
        } else {
            res -= z
        }
    }
    return res
}
"#,
            );
            let r6_rules = rule_names(&r6_bad);
            assert!(
                r6_rules.contains(&"repeated-loop-skeleton".to_string()),
                "expected repeated-loop-skeleton, got {r6_rules:?}"
            );

            // 7. parallel-state-collections (both parallel Maps & lockstep stacks)
            let r7_bad = lint_source_via_stage0(
                &engine,
                &comp,
                "r7_bad.gr",
                r#"
struct Env {
    names: Map<Int, String>
    states: Map<Int, Int>
    muts: Map<Int, Bool>
    break_labels: [String]
    cont_labels: [String]
}
on Env {
    query PushLoop(b: String, c: String) on mut Self {
        self.break_labels = self.break_labels.push(b)
        self.cont_labels = self.cont_labels.push(c)
    }
    query Declare(slot: Int, n: String) on mut Self {
        self.names = self.names.set(slot, n)
        self.states = self.states.set(slot, 0)
        self.muts = self.muts.set(slot, false)
    }
}
"#,
            );
            assert_eq!(
                rule_names(&r7_bad),
                vec!["parallel-state-collections", "parallel-state-collections"]
            );

            // 7b. same-key Maps that are distinct namespaces (never written in lockstep) are fine.
            let r7_good = lint_source_via_stage0(
                &engine,
                &comp,
                "r7_good.gr",
                r#"
struct Symbols {
    structs: Map<String, Int>
    enums: Map<String, Int>
    fns: Map<String, Int>
}
query AddSymbol(syms: Symbols, kind: Int, name: String) -> Symbols {
    let mut out = syms
    match kind {
        0 => { out.structs = out.structs.set(name, 1) },
        1 => { out.enums = out.enums.set(name, 1) },
        _ => { out.fns = out.fns.set(name, 1) }
    }
    return out
}
"#,
            );
            assert!(
                rule_names(&r7_good).is_empty(),
                "distinct-namespace maps must not be flagged, got {:?}",
                rule_names(&r7_good)
            );

            // 8. stringly-typed-state
            let r8_bad = lint_source_via_stage0(
                &engine,
                &comp,
                "r8_bad.gr",
                r#"
query Run(mode: String) -> Int {
    if mode == "fast" {
        return 1
    }
    if mode == "safe" {
        return 2
    }
    return 0
}
"#,
            );
            assert_eq!(rule_names(&r8_bad), vec!["stringly-typed-state"]);

            // 9. flat-phase-state-reset
            let r9_bad = lint_source_via_stage0(
                &engine,
                &comp,
                "r9_bad.gr",
                r#"
struct Emitter {
    a: [String]
    b: [String]
    next_id: Int
    done: Bool
}
on Emitter {
    query EmitOne() on mut Self {
        self.a = []
        self.b = []
        self.next_id = 0
        self.done = false
    }
    query EmitTwo() on mut Self {
        self.a = []
        self.b = []
        self.next_id = 0
        self.done = false
    }
}
"#,
            );
            assert_eq!(rule_names(&r9_bad), vec!["flat-phase-state-reset"]);

            // 10. unbalanced-lifecycle-pair (early return + missing close)
            let r10_bad = lint_source_via_stage0(
                &engine,
                &comp,
                "r10_bad.gr",
                r#"
struct Ctx { depth: Int }
on Ctx {
    query PushScope() on mut Self { self.depth += 1 }
    query PopScope() on mut Self { self.depth -= 1 }
    query Work(bail: Bool) on mut Self -> Int {
        self.PushScope()
        if bail {
            return -1
        }
        self.PopScope()
        return 0
    }
    query LeakScope() on mut Self {
        self.PushScope()
    }
}
"#,
            );
            assert_eq!(
                rule_names(&r10_bad),
                vec!["unbalanced-lifecycle-pair", "unbalanced-lifecycle-pair"]
            );

            // Balanced lifecycle pair (negative case)
            let r10_good = lint_source_via_stage0(
                &engine,
                &comp,
                "r10_good.gr",
                r#"
struct Ctx { depth: Int }
on Ctx {
    query PushScope() on mut Self { self.depth += 1 }
    query PopScope() on mut Self { self.depth -= 1 }
    query Work(bail: Bool) on mut Self -> Int {
        self.PushScope()
        if bail {
            self.PopScope()
            return -1
        }
        self.PopScope()
        return 0
    }
}
"#,
            );
            assert!(rule_names(&r10_good).is_empty());

            // 11. prefer-pipe-chain (3+ consecutive first-arg reassignments)
            let r11_bad = lint_source_via_stage0(
                &engine,
                &comp,
                "r11_bad.gr",
                r#"
query Step(x: Int, n: Int) -> Int { return x + n }
query Main() -> Int {
    let mut x = 1
    x = Step(x: x, n: 1)
    x = Step(x: x, n: 2)
    x = Step(x: x, n: 3)
    return x
}
"#,
            );
            assert_eq!(rule_names(&r11_bad), vec!["prefer-pipe-chain"]);
            let suggestion = r11_bad["findings"][0]["suggestion"].as_str().unwrap_or("");
            assert!(
                suggestion.contains("|>"),
                "prefer-pipe-chain should suggest a |> rewrite, got {suggestion}"
            );

            let r11_two = lint_source_via_stage0(
                &engine,
                &comp,
                "r11_two.gr",
                r#"
query Step(x: Int, n: Int) -> Int { return x + n }
query Main() -> Int {
    let mut x = 1
    x = Step(x: x, n: 1)
    x = Step(x: x, n: 2)
    return x
}
"#,
            );
            assert!(rule_names(&r11_two).is_empty());

            let r11_loop = lint_source_via_stage0(
                &engine,
                &comp,
                "r11_loop.gr",
                r#"
query Step(x: Int, n: Int) -> Int { return x + n }
query Main() -> Int {
    let mut x = 1
    for i in 0..3 {
        x = Step(x: x, n: i)
    }
    return x
}
"#,
            );
            assert!(rule_names(&r11_loop).is_empty());

            let r11_not_first = lint_source_via_stage0(
                &engine,
                &comp,
                "r11_not_first.gr",
                r#"
query Step(n: Int, x: Int) -> Int { return x + n }
query Main() -> Int {
    let mut x = 1
    x = Step(n: 1, x: x)
    x = Step(n: 2, x: x)
    x = Step(n: 3, x: x)
    return x
}
"#,
            );
            assert!(rule_names(&r11_not_first).is_empty());

            // Suppressions: line-level and file-level
            let sup_line = lint_source_via_stage0(
                &engine,
                &comp,
                "sup_line.gr",
                r#"
query Dispatch(k: Int) -> Int {
    // lint-allow: prefer-match-if-chain
    if k == 1 {
        return 10
    } else if k == 2 {
        return 20
    } else {
        return 0
    }
}
"#,
            );
            assert!(rule_names(&sup_line).is_empty());

            let sup_file = lint_source_via_stage0(
                &engine,
                &comp,
                "sup_file.gr",
                r#"
// lint-allow-file: collapsible-if
query Check(a: Bool, b: Bool) -> Int {
    if a {
        if b {
            return 1
        }
    }
    return 0
}
"#,
            );
            assert!(rule_names(&sup_file).is_empty());
        })
        .expect("spawn thread")
        .join()
        .expect("thread panicked");
}

#[test]
fn self_hosted_linter_passes_on_itself_with_zero_findings_and_zero_suppressions() {
    std::thread::Builder::new()
        .name("lint-dogfood-self".to_string())
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let engine = GraphemeEngine::builder().build();
            let lint_path = root.join("compiler/lint.gr");
            let lint_src = std::fs::read_to_string(&lint_path).expect("read compiler/lint.gr");
            assert!(
                !lint_src.contains("// lint-allow"),
                "compiler/lint.gr must pass its own linter without any lint-allow suppressions!"
            );

            let comp = engine
                .compile_file_for_eval(&lint_path)
                .expect("compiler/lint.gr compiles");
            let out = lint_source_via_stage0(&engine, &comp, "compiler/lint.gr", &lint_src);
            let parse_errors = out["parse_errors"].as_array().unwrap();
            assert!(
                parse_errors.is_empty(),
                "compiler/lint.gr had parse errors: {parse_errors:#?}"
            );
            let findings = out["findings"].as_array().unwrap();
            assert!(
                findings.is_empty(),
                "compiler/lint.gr MUST lint itself cleanly with 0 findings, got {}:\n{:#?}",
                findings.len(),
                findings
            );
        })
        .expect("spawn thread")
        .join()
        .expect("thread panicked");
}

#[test]
fn self_hosted_linter_gates_all_compiler_modules_at_zero_findings() {
    std::thread::Builder::new()
        .name("lint-audit-compiler".to_string())
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let engine = GraphemeEngine::builder().build();
            let comp = engine
                .compile_file_for_eval(root.join("compiler/lint.gr"))
                .expect("compiler/lint.gr compiles");

            let mut compiler_files: Vec<String> = std::fs::read_dir(root.join("compiler"))
                .expect("read compiler/")
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "gr"))
                .map(|p| format!("compiler/{}", p.file_name().unwrap().to_string_lossy()))
                .collect();
            compiler_files.sort();
            assert!(
                compiler_files.len() >= 12,
                "expected every self-hosted compiler module, got {compiler_files:?}"
            );
            let mut by_rule: BTreeMap<String, usize> = BTreeMap::new();
            let mut failures: Vec<String> = Vec::new();
            for rel in &compiler_files {
                let src = std::fs::read_to_string(root.join(rel)).expect("read compiler file");
                assert!(
                    !src.contains("// lint-allow-file"),
                    "{rel}: file-wide lint suppressions are not allowed in the compiler"
                );
                let out = lint_source_via_stage0(&engine, &comp, rel, &src);
                assert!(
                    out["parse_errors"].as_array().unwrap().is_empty(),
                    "parse errors in {rel}: {:#?}",
                    out["parse_errors"]
                );
                for f in out["findings"].as_array().unwrap() {
                    let rule = f["rule"].as_str().unwrap().to_string();
                    *by_rule.entry(rule.clone()).or_default() += 1;
                    failures.push(format!(
                        "{rel}:{}: [{rule}] {}",
                        f["span"]["line"],
                        f["message"].as_str().unwrap_or_default()
                    ));
                }
            }
            eprintln!(
                "[RFC-0017 Compiler Lint Gate] total={} findings across {} files: {by_rule:#?}",
                failures.len(),
                compiler_files.len()
            );
            assert!(
                failures.is_empty(),
                "compiler/*.gr must lint with 0 findings (RFC-0017 Phase 2 gate):\n{}",
                failures.join("\n")
            );
        })
        .expect("spawn thread")
        .join()
        .expect("thread panicked");
}

#[test]
fn self_hosted_linter_compiles_via_llvm_and_runs_with_zero_leaks() {
    std::thread::Builder::new()
        .name("lint-llvm-zero-leak".to_string())
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let engine = GraphemeEngine::builder().build();
            let llvm_comp = engine
                .compile_file_for_eval(root.join("compiler/llvm.gr"))
                .expect("compiler/llvm.gr compiles");

            let module_files = [
                "compiler/span.gr",
                "compiler/token.gr",
                "compiler/lexer.gr",
                "compiler/ast.gr",
                "compiler/parser.gr",
                "compiler/lint.gr",
            ];
            let compiler_modules: Vec<LoadedSource> = module_files
                .iter()
                .map(|rel| LoadedSource {
                    canonical_id: (*rel).to_string(),
                    source: std::fs::read_to_string(root.join(rel)).expect("read module"),
                })
                .collect();
            let prepared = prepare_bootstrap_sources(&compiler_modules)
                .unwrap_or_else(|e| panic!("prepare lint bootstrap sources: {e}"));
            let mut sources: Vec<String> = prepared.iter().map(|m| m.source.clone()).collect();

            // Small native harness verifying positive detection + clean self-check with run_memcheck:Main.
            let harness = r#"
query Main() -> Int {
    let bad = LintSource(
        file: "t.gr",
        source: "query F(k: Int) -> Int { if k == 1 { return 1 } else if k == 2 { return 2 } else { return 0 } }"
    )
    let good = LintSource(
        file: "g.gr",
        source: "query F(k: Int) -> Int { match k { 1 => { return 1 }, 2 => { return 2 }, _ => { return 0 } } }"
    )
    return bad.findings.len() * 100 + good.findings.len()
}
"#;
            sources.push(harness.to_string());

            let out = engine
                .eval_statement_op(
                    &llvm_comp,
                    "CompileModulesToLlvm",
                    &json!({ "sources": sources, "main_mode": "run_memcheck:Main" }),
                )
                .expect("CompileModulesToLlvm for compiler/lint.gr failed");
            assert!(
                out["parse_errors"].as_array().unwrap().is_empty(),
                "parse_errors: {:#?}",
                out["parse_errors"]
            );
            assert!(
                out["type_errors"].as_array().unwrap().is_empty(),
                "type_errors: {:#?}",
                out["type_errors"]
            );
            assert!(
                out["ownership_errors"].as_array().unwrap().is_empty(),
                "ownership_errors: {:#?}",
                out["ownership_errors"]
            );

            let ir = out["llvm_ir"].as_str().expect("llvm_ir");
            let tmp_dir = std::env::temp_dir().join(format!("grapheme_lint_llvm_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir).expect("mkdir");
            let ll_path = tmp_dir.join("lint_native.ll");
            let bin_path = tmp_dir.join("lint_native");
            std::fs::write(&ll_path, ir).expect("write ir");

            let clang = Command::new("clang")
                .arg("-O2")
                .arg("-Wno-override-module")
                .arg(&ll_path)
                .arg(root.join("runtime/grapheme_llvm_rt.c"))
                .arg("-o")
                .arg(&bin_path)
                .output()
                .expect("clang");
            assert!(
                clang.status.success(),
                "clang failed:\n{}",
                String::from_utf8_lossy(&clang.stderr)
            );

            let run = Command::new(&bin_path).output().expect("run lint_native");
            assert!(
                run.status.success(),
                "lint_native failed:\n{}",
                String::from_utf8_lossy(&run.stderr)
            );
            let stdout = String::from_utf8_lossy(&run.stdout);
            eprintln!("[RFC-0017 Native LLVM Lint] stdout:\n{stdout}");
            assert!(stdout.contains("100\n"), "expected result 100, got: {stdout}");
            assert!(
                stdout.contains("allocs=0 bytes=0"),
                "native lint binary leaked memory:\n{stdout}"
            );

            let _ = std::fs::remove_dir_all(&tmp_dir);
        })
        .expect("spawn thread")
        .join()
        .expect("thread panicked");
}

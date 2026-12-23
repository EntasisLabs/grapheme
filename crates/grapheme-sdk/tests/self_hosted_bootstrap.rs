use std::path::{Path, PathBuf};
use std::process::Command;

use grapheme_artifact::MirProgram;
use grapheme_compiler::mir_verify;
use grapheme_sdk::{GraphemeEngine, TestRunOptions};
use serde_json::json;

const COMPILER_FILES: &[&str] = &[
    "compiler/span.gr",
    "compiler/token.gr",
    "compiler/lexer.gr",
    "compiler/ast.gr",
    "compiler/parser.gr",
    "compiler/types.gr",
    "compiler/check.gr",
    "compiler/ownership.gr",
    "compiler/mir.gr",
    "compiler/codegen.gr",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn compile_c_binary(root: &Path, c_path: &Path, out_bin: &Path) {
    let rt_dir = root.join("runtime");
    let rt_c = rt_dir.join("grapheme_rt.c");
    let output = Command::new("cc")
        .arg("-std=c99")
        .arg("-O2")
        .arg("-Wall")
        .arg("-Wextra")
        .arg("-Wno-unused-function")
        .arg("-Werror")
        .arg("-I")
        .arg(&rt_dir)
        .arg(c_path)
        .arg(&rt_c)
        .arg("-o")
        .arg(out_bin)
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke C compiler 'cc': {e}"));
    assert!(
        output.status.success(),
        "C99 compilation failed for {}:\nstdout:\n{}\nstderr:\n{}",
        c_path.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn compiler_codegen_gr_compiles_verifies_mir_and_passes_smoke_test() {
    let root = repo_root();
    let codegen_path = root.join("compiler/codegen.gr");
    let engine = GraphemeEngine::builder().build();

    let compilation = engine
        .compile_file_for_eval(&codegen_path)
        .unwrap_or_else(|e| panic!("failed to compile compiler/codegen.gr:\n{e}"));
    for func in &compilation.mir.functions {
        mir_verify::verify_function(func).unwrap_or_else(|e| {
            panic!(
                "Stage 0 MIR verification failed for '{}' in compiler/codegen.gr:\n{e}",
                func.name
            )
        });
    }

    let report = engine
        .run_tests_file(&codegen_path, &TestRunOptions::all())
        .unwrap_or_else(|e| panic!("failed to run compiler/codegen.gr tests:\n{e}"));
    assert!(
        report.passed,
        "compiler/codegen.gr tests or proofs failed:\n{report:#?}"
    );
}

#[test]
fn self_hosted_codegen_compiles_and_executes_native_grapheme_binary() {
    std::thread::Builder::new()
        .name("self-hosted-native-exec".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let codegen_path = root.join("compiler/codegen.gr");
            let engine = GraphemeEngine::builder().build();
            let compilation = engine
                .compile_file_for_eval(&codegen_path)
                .expect("compiler/codegen.gr compiles");

            let program_src = r#"
enum Expr {
    Num(Int),
    Add { left: Expr, right: Expr },
    Mul { left: Expr, right: Expr }
}

struct Counter {
    total: Int
    log: [Int]
}

on Counter {
    query New() -> Counter {
        return Counter { total: 0, log: [] }
    }

    query Record(val: Int) on mut Self {
        self.total += val
        self.log = self.log.push(val)
    }
}

query Eval(e: Expr) -> Int {
    match e {
        Expr::Num(n) => { return n },
        Expr::Add { left, right } => {
            return Eval(e: left) + Eval(e: right)
        },
        Expr::Mul { left, right } => {
            return Eval(e: left) * Eval(e: right)
        }
    }
}

query Main() -> String {
    let ast = Expr::Add {
        left: Expr::Num(10),
        right: Expr::Mul { left: Expr::Num(4), right: Expr::Num(8) }
    }
    let val = Eval(e: ast)

    let mut c = Counter::New()
    for i in 1..=4 {
        c.Record(val: i)
    }

    // Verify true physical COW value semantics: mutating copy `b` must not mutate `a`!
    let a = [1, 2, 3]
    let mut b = a
    b = b.push(99)

    let mut m: Map<String, Int> = Map {}
    m = m.set("k", val)
    let got = m.get("k") ?? 0

    return got.to_string() + ":" + c.total.to_string() + ":" + c.log.len().to_string() + ":" + a.len().to_string() + ":" + b.len().to_string()
}
"#;

            let out = engine
                .eval_statement_op(
                    &compilation,
                    "CompileSourceToC",
                    &json!({ "source": program_src, "main_mode": "run:Main" }),
                )
                .expect("CompileSourceToC succeeds");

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

            let tmp_dir = std::env::temp_dir().join(format!(
                "grapheme_native_exec_test_{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

            let c_path = tmp_dir.join("prog.c");
            let bin_path = tmp_dir.join("prog");
            std::fs::write(&c_path, out["c_source"].as_str().expect("c_source"))
                .expect("write prog.c");

            compile_c_binary(&root, &c_path, &bin_path);

            let run = Command::new(&bin_path)
                .output()
                .expect("execute compiled native Grapheme binary");
            assert!(
                run.status.success(),
                "native binary failed: {}",
                String::from_utf8_lossy(&run.stderr)
            );
            let stdout = String::from_utf8_lossy(&run.stdout);
            assert_eq!(stdout.trim(), "42:10:4:3:4");

            let _ = std::fs::remove_dir_all(&tmp_dir);
        })
        .expect("spawn native exec thread")
        .join()
        .expect("native exec thread panicked");
}

#[test]
fn stage2_fixed_point_bootstrap_stage1_equals_stage2_equals_stage3() {
    // Full 3-stage self-hosting bootstrap proof:
    //   Stage 0 (Rust)   compiles compiler/*.gr (10 modules) -> stage1.c -> cc -> ./stage1
    //   Stage 1 (native) compiles compiler/*.gr (10 modules) -> stage2.c -> cc -> ./stage2
    //   Stage 2 (native) compiles compiler/*.gr (10 modules) -> stage3.c
    //   Fixed point:     stage1.c == stage2.c == stage3.c (byte-for-byte identical!)
    //   Bonus gate:      ./stage2 emit-mir -> grapheme_artifact::MirProgram -> mir_verify::verify_function!
    std::thread::Builder::new()
        .name("stage2-fixed-point-bootstrap".to_string())
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let codegen_path = root.join("compiler/codegen.gr");
            let engine = GraphemeEngine::builder().build();
            let compilation = engine
                .compile_file_for_eval(&codegen_path)
                .expect("compiler/codegen.gr compiles");

            let mut full_paths: Vec<PathBuf> = Vec::with_capacity(COMPILER_FILES.len());
            let mut sources: Vec<String> = Vec::with_capacity(COMPILER_FILES.len());
            for rel in COMPILER_FILES {
                let p = root.join(rel);
                let src = std::fs::read_to_string(&p)
                    .unwrap_or_else(|e| panic!("failed to read {rel}: {e}"));
                full_paths.push(p);
                sources.push(src);
            }

            let tmp_dir = std::env::temp_dir()
                .join(format!("grapheme_stage2_bootstrap_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir).expect("create bootstrap tmp dir");

            // ── Stage 0 -> Stage 1 ──────────────────────────────────────────
            let stage1_out = engine
                .eval_statement_op(
                    &compilation,
                    "CompileModulesToC",
                    &json!({ "sources": sources, "main_mode": "compiler_cli" }),
                )
                .expect("Stage 0 -> Stage 1 CompileModulesToC failed");

            assert!(
                stage1_out["parse_errors"].as_array().unwrap().is_empty(),
                "Stage 1 parse errors: {:#?}",
                stage1_out["parse_errors"]
            );
            assert!(
                stage1_out["type_errors"].as_array().unwrap().is_empty(),
                "Stage 1 type errors: {:#?}",
                stage1_out["type_errors"]
            );
            assert!(
                stage1_out["ownership_errors"]
                    .as_array()
                    .unwrap()
                    .is_empty(),
                "Stage 1 ownership errors: {:#?}",
                stage1_out["ownership_errors"]
            );

            let stage1_c_str = stage1_out["c_source"].as_str().expect("stage1 c_source");
            let stage1_c = tmp_dir.join("stage1.c");
            let stage1_bin = tmp_dir.join("stage1");
            std::fs::write(&stage1_c, stage1_c_str).expect("write stage1.c");
            compile_c_binary(&root, &stage1_c, &stage1_bin);

            // ── Stage 1 (native) -> Stage 2 ─────────────────────────────────
            let stage2_c = tmp_dir.join("stage2.c");
            let stage2_bin = tmp_dir.join("stage2");
            let s1_run = Command::new(&stage1_bin)
                .arg("emit-c")
                .arg(&stage2_c)
                .args(&full_paths)
                .output()
                .expect("run native stage1 compiler");
            assert!(
                s1_run.status.success(),
                "native stage1 emit-c failed:\nstderr: {}",
                String::from_utf8_lossy(&s1_run.stderr)
            );
            compile_c_binary(&root, &stage2_c, &stage2_bin);

            // ── Stage 2 (native) -> Stage 3 ─────────────────────────────────
            let stage3_c = tmp_dir.join("stage3.c");
            let s2_run = Command::new(&stage2_bin)
                .arg("emit-c")
                .arg(&stage3_c)
                .args(&full_paths)
                .output()
                .expect("run native stage2 compiler");
            assert!(
                s2_run.status.success(),
                "native stage2 emit-c failed:\nstderr: {}",
                String::from_utf8_lossy(&s2_run.stderr)
            );

            // ── Fixed-Point Verification: stage1.c == stage2.c == stage3.c ──
            let stage2_c_str = std::fs::read_to_string(&stage2_c).expect("read stage2.c");
            let stage3_c_str = std::fs::read_to_string(&stage3_c).expect("read stage3.c");
            assert_eq!(
                stage1_c_str, stage2_c_str,
                "Stage 1 and Stage 2 generated C99 diverged!"
            );
            assert_eq!(
                stage2_c_str, stage3_c_str,
                "Stage 2 and Stage 3 generated C99 diverged (fixed point failed)!"
            );

            // ── Native Stage 2 MIR Emission + Stage 0 mir_verify Gate ───────
            let mir_json_path = tmp_dir.join("stage2_mir.json");
            let mir_run = Command::new(&stage2_bin)
                .arg("emit-mir")
                .arg(&mir_json_path)
                .args(&full_paths)
                .output()
                .expect("run native stage2 emit-mir");
            assert!(
                mir_run.status.success(),
                "native stage2 emit-mir failed:\nstderr: {}",
                String::from_utf8_lossy(&mir_run.stderr)
            );
            let mir_json_str = std::fs::read_to_string(&mir_json_path).expect("read mir json");
            let mir_program: MirProgram = serde_json::from_str(&mir_json_str)
                .expect("Stage 2 native MIR JSON deserializes into grapheme_artifact::MirProgram");
            assert!(
                mir_program.functions.len() >= 150,
                "expected >= 150 MIR functions across all 10 compiler modules, got {}",
                mir_program.functions.len()
            );
            for func in &mir_program.functions {
                mir_verify::verify_function(func).unwrap_or_else(|e| {
                    panic!(
                        "mir_verify rejected native stage2 MIR for '{}': {e}",
                        func.name
                    )
                });
            }

            let _ = std::fs::remove_dir_all(&tmp_dir);
        })
        .expect("spawn bootstrap thread")
        .join()
        .expect("bootstrap thread panicked");
}

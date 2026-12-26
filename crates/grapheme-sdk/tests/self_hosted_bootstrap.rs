use std::path::{Path, PathBuf};
use std::process::Command;

use grapheme_artifact::MirProgram;
use grapheme_compiler::mir_verify;
use grapheme_compiler::{LoadedSource, prepare_bootstrap_sources};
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

fn load_compiler_modules(root: &Path, files: &[&str]) -> Vec<LoadedSource> {
    files
        .iter()
        .map(|rel| LoadedSource {
            canonical_id: (*rel).to_string(),
            source: std::fs::read_to_string(root.join(rel))
                .unwrap_or_else(|e| panic!("failed to read {rel}: {e}")),
        })
        .collect()
}

fn write_prepared_modules(dir: &Path, modules: &[LoadedSource]) -> Vec<PathBuf> {
    modules
        .iter()
        .enumerate()
        .map(|(index, module)| {
            let file_name = format!(
                "{index:02}_{}",
                module.canonical_id.replace(['/', '\\'], "_")
            );
            let path = dir.join(file_name);
            std::fs::write(&path, &module.source)
                .unwrap_or_else(|e| panic!("failed to write {}: {e}", path.display()));
            path
        })
        .collect()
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
    //   Stage 0 (Rust)   compiles compiler/*.gr + imported std:: modules -> stage1.c -> cc -> ./stage1
    //   Stage 1 (native) compiles the same bootstrap bytes -> stage2.c -> cc -> ./stage2
    //   Stage 2 (native) compiles the same bootstrap bytes -> stage3.c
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

            let compiler_modules = load_compiler_modules(&root, COMPILER_FILES);
            let prepared = prepare_bootstrap_sources(&compiler_modules)
                .unwrap_or_else(|e| panic!("prepare C99 bootstrap sources: {e}"));
            let sources: Vec<String> = prepared.iter().map(|m| m.source.clone()).collect();

            let tmp_dir = std::env::temp_dir()
                .join(format!("grapheme_stage2_bootstrap_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir).expect("create bootstrap tmp dir");
            let full_paths = write_prepared_modules(&tmp_dir, &prepared);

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

#[test]
fn self_hosted_codegen_executes_rfc0014_sized_primitives_natively() {
    std::thread::Builder::new()
        .name("rfc0014-native-exec".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let codegen_path = root.join("compiler/codegen.gr");
            let engine = GraphemeEngine::builder().build();
            let compilation = engine
                .compile_file_for_eval(&codegen_path)
                .expect("compiler/codegen.gr compiles");

            let program_src = r#"
struct Rgb {
    r: u8
    g: u8
    b: u8
}

query PackRgb(c: Rgb) -> u32 {
    return ((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32)
}

query Main() -> String {
    let px = Rgb { r: 0x12, g: 0x34, b: 0x56 }
    let packed = PackRgb(c: px)

    // Bitwise, binary literals, compound ops, logical vs arithmetic right shift
    let mut flags: u8 = 0b0000_0001
    flags |= 0b0000_0100
    flags <<= 1
    flags ^= 0b0000_0010
    flags &= 0b0000_1111
    let inv = ~0b0000_1111u8
    let neg_shift: i8 = -16i8 >> 2
    let u_shift: u8 = 0x80u8 >> 2

    // Casts: narrowing, sign reinterpret, saturating float->int, Char/u8, Bool->u8
    let trunc = 0x1234u16 as u8
    let neg_byte = -1i8 as u8
    let sat_u8 = 999.9 as u8
    let ascii_a = 'A' as u8
    let back_ch = ascii_a as Char
    let b_one = true as u8

    // Overflow control methods + f32
    let w_add = 250u8.wrapping_add(10)
    let s_sub = 5u8.saturating_sub(20)
    let c_ovf = 255u8.checked_add(1) ?? 0
    let c_ok = 200u8.checked_add(50) ?? 0
    let min_i8: i8 = -128i8
    let f: f32 = 1.5f32 + 2.5f32

    return packed.to_string()
        + ":" + flags.to_string()
        + ":" + inv.to_string()
        + ":" + neg_shift.to_string()
        + ":" + u_shift.to_string()
        + ":" + trunc.to_string()
        + ":" + neg_byte.to_string()
        + ":" + sat_u8.to_string()
        + ":" + back_ch.to_string()
        + ":" + b_one.to_string()
        + ":" + w_add.to_string()
        + ":" + s_sub.to_string()
        + ":" + c_ovf.to_string()
        + ":" + c_ok.to_string()
        + ":" + min_i8.to_string()
        + ":" + (f as i32).to_string()
}
"#;

            let out = engine
                .eval_statement_op(
                    &compilation,
                    "CompileSourceToC",
                    &json!({ "source": program_src, "main_mode": "run:Main" }),
                )
                .expect("CompileSourceToC succeeds for RFC-0014 program");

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
                "grapheme_rfc0014_native_exec_{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

            let c_path = tmp_dir.join("rfc0014.c");
            let bin_path = tmp_dir.join("rfc0014");
            std::fs::write(&c_path, out["c_source"].as_str().expect("c_source"))
                .expect("write rfc0014.c");

            compile_c_binary(&root, &c_path, &bin_path);

            let run = Command::new(&bin_path)
                .output()
                .expect("execute compiled native RFC-0014 binary");
            assert!(
                run.status.success(),
                "native RFC-0014 binary failed: {}",
                String::from_utf8_lossy(&run.stderr)
            );
            let stdout = String::from_utf8_lossy(&run.stdout);
            // packed = 0x123456 = 1193046
            // flags: 1 | 4 = 5; << 1 = 10 (0b1010); ^ 2 = 8 (0b1000); & 0xF = 8
            // inv = ~0x0F = 0xF0 = 240
            // neg_shift = -16 >> 2 = -4
            // u_shift = 0x80 >> 2 = 32
            // trunc = 0x34 = 52
            // neg_byte = 255
            // sat_u8 = 255
            // back_ch = 'A'
            // b_one = 1
            // w_add = 4
            // s_sub = 0
            // c_ovf = 0
            // c_ok = 250
            // min_i8 = -128
            // f as i32 = 4
            assert_eq!(
                stdout.trim(),
                "1193046:8:240:-4:32:52:255:255:A:1:4:0:0:250:-128:4"
            );

            let _ = std::fs::remove_dir_all(&tmp_dir);
        })
        .expect("spawn rfc0014-native-exec thread")
        .join()
        .expect("rfc0014-native-exec thread panicked");
}

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use grapheme_artifact::MirProgram;
use grapheme_compiler::mir_verify;
use grapheme_compiler::{LoadedSource, prepare_bootstrap_sources};
use grapheme_sdk::GraphemeEngine;
use serde_json::json;

const LLVM_COMPILER_FILES: &[&str] = &[
    "compiler/span.gr",
    "compiler/token.gr",
    "compiler/lexer.gr",
    "compiler/ast.gr",
    "compiler/parser.gr",
    "compiler/types.gr",
    "compiler/check.gr",
    "compiler/ownership.gr",
    "compiler/mir.gr",
    "compiler/llvm.gr",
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

fn compile_llvm_binary(root: &Path, ll_path: &Path, out_bin: &Path) {
    let rt_c = root.join("runtime/grapheme_llvm_rt.c");
    let output = Command::new("clang")
        .arg("-O2")
        .arg("-Wno-override-module")
        .arg(ll_path)
        .arg(&rt_c)
        .arg("-o")
        .arg(out_bin)
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke clang: {e}"));
    assert!(
        output.status.success(),
        "clang failed on {}:\nstdout:\n{}\nstderr:\n{}",
        ll_path.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn stage3_llvm_fixed_point_bootstrap_stage1_equals_stage2_equals_stage3() {
    // Full 3-stage unboxed LLVM 18+ self-hosting fixed-point proof:
    //   Stage 0 (Rust)        compiles compiler/{span..mir,llvm}.gr + imported std:: modules -> stage1.ll -> clang -O2 -> ./stage1_llvm
    //   Stage 1 (native LLVM) compiles the same bootstrap bytes -> stage2.ll -> clang -O2 -> ./stage2_llvm
    //   Stage 2 (native LLVM) compiles the same bootstrap bytes -> stage3.ll
    //   Fixed point:          stage1.ll == stage2.ll == stage3.ll (byte-for-byte identical!)
    //   Bonus gate 1:         ./stage2_llvm emit-mir -> MirProgram -> mir_verify::verify_function
    //   Bonus gate 2:         ./stage2_llvm emit-llvm-run:Main -> clang -O2 -> executes user program natively!
    std::thread::Builder::new()
        .name("stage3-llvm-bootstrap".to_string())
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let llvm_path = root.join("compiler/llvm.gr");
            let engine = GraphemeEngine::builder().build();
            let compilation = engine
                .compile_file_for_eval(&llvm_path)
                .expect("compiler/llvm.gr compiles");

            let compiler_modules = load_compiler_modules(&root, LLVM_COMPILER_FILES);
            let prepared = prepare_bootstrap_sources(&compiler_modules)
                .unwrap_or_else(|e| panic!("prepare LLVM bootstrap sources: {e}"));
            let sources: Vec<String> = prepared.iter().map(|m| m.source.clone()).collect();

            let tmp_dir = std::env::temp_dir().join(format!(
                "grapheme_llvm_bootstrap_{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir).expect("create bootstrap tmp dir");
            let full_paths = write_prepared_modules(&tmp_dir, &prepared);

            // ── Stage 0 -> Stage 1 (emit stage1.ll) ─────────────────────────
            let t0 = Instant::now();
            let stage1_out = engine
                .eval_statement_op(
                    &compilation,
                    "CompileModulesToLlvm",
                    &json!({ "sources": sources, "main_mode": "compiler_cli" }),
                )
                .expect("Stage 0 -> Stage 1 CompileModulesToLlvm failed");
            let stage0_ms = t0.elapsed().as_millis();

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

            let stage1_ll_str = stage1_out["llvm_ir"]
                .as_str()
                .expect("stage1 llvm_ir string");
            assert!(!stage1_ll_str.contains("GrVal"), "stage1.ll must be 100% unboxed");
            let stage1_ll = tmp_dir.join("stage1.ll");
            let stage1_bin = tmp_dir.join("stage1_llvm");
            std::fs::write(&stage1_ll, stage1_ll_str).expect("write stage1.ll");
            let t_clang1 = Instant::now();
            compile_llvm_binary(&root, &stage1_ll, &stage1_bin);
            let clang1_ms = t_clang1.elapsed().as_millis();

            // ── Stage 1 (native unboxed LLVM) -> Stage 2 (emit stage2.ll) ───
            let stage2_ll = tmp_dir.join("stage2.ll");
            let stage2_bin = tmp_dir.join("stage2_llvm");
            let t1 = Instant::now();
            let s1_run = Command::new(&stage1_bin)
                .arg("emit-llvm")
                .arg(&stage2_ll)
                .args(&full_paths)
                .output()
                .expect("run native stage1_llvm compiler");
            let stage1_ms = t1.elapsed().as_millis();
            assert!(
                s1_run.status.success(),
                "native stage1_llvm emit-llvm failed:\nstderr: {}",
                String::from_utf8_lossy(&s1_run.stderr)
            );
            compile_llvm_binary(&root, &stage2_ll, &stage2_bin);

            // ── Stage 2 (native unboxed LLVM) -> Stage 3 (emit stage3.ll) ───
            let stage3_ll = tmp_dir.join("stage3.ll");
            let t2 = Instant::now();
            let s2_run = Command::new(&stage2_bin)
                .env("GRAPHEME_MEM_STATS", "1")
                .arg("emit-llvm")
                .arg(&stage3_ll)
                .args(&full_paths)
                .output()
                .expect("run native stage2_llvm compiler");
            let stage2_ms = t2.elapsed().as_millis();
            let s2_stdout = String::from_utf8_lossy(&s2_run.stdout);
            let s2_stderr = String::from_utf8_lossy(&s2_run.stderr);
            assert!(
                s2_run.status.success(),
                "native stage2_llvm emit-llvm failed:\nstderr: {s2_stderr}"
            );
            assert!(
                s2_stdout.contains("allocs=0 bytes=0"),
                "native stage2_llvm emit-llvm leaked memory:\nstdout: {s2_stdout}\nstderr: {s2_stderr}"
            );

            // ── Byte-for-Byte Fixed Point: stage1.ll == stage2.ll == stage3.ll ──
            let stage2_ll_str = std::fs::read_to_string(&stage2_ll).expect("read stage2.ll");
            let stage3_ll_str = std::fs::read_to_string(&stage3_ll).expect("read stage3.ll");
            assert_eq!(
                stage1_ll_str, stage2_ll_str,
                "Stage 1 and Stage 2 generated LLVM IR diverged!"
            );
            assert_eq!(
                stage2_ll_str, stage3_ll_str,
                "Stage 2 and Stage 3 generated LLVM IR diverged (fixed point failed)!"
            );

            eprintln!(
                "[RFC-0016 Bootstrap] compiler + std:: closure -> {} bytes LLVM IR | Stage0={}ms clang={}ms Stage1(native)={}ms Stage2(native)={}ms | {}",
                stage1_ll_str.len(),
                stage0_ms,
                clang1_ms,
                stage1_ms,
                stage2_ms,
                s2_stdout.trim()
            );

            // ── Bonus Gate 1: Native stage2_llvm emit-mir -> mir_verify ─────
            let mir_json_path = tmp_dir.join("stage2_mir.json");
            let mir_run = Command::new(&stage2_bin)
                .env("GRAPHEME_MEM_STATS", "1")
                .arg("emit-mir")
                .arg(&mir_json_path)
                .args(&full_paths)
                .output()
                .expect("run native stage2_llvm emit-mir");
            let mir_stdout = String::from_utf8_lossy(&mir_run.stdout);
            let mir_stderr = String::from_utf8_lossy(&mir_run.stderr);
            assert!(
                mir_run.status.success(),
                "native stage2_llvm emit-mir failed:\nstderr: {mir_stderr}"
            );
            assert!(
                mir_stdout.contains("allocs=0 bytes=0"),
                "native stage2_llvm emit-mir leaked memory:\nstdout: {mir_stdout}\nstderr: {mir_stderr}"
            );
            let mir_json_str = std::fs::read_to_string(&mir_json_path).expect("read mir json");
            let mir_program: MirProgram = serde_json::from_str(&mir_json_str)
                .expect("Stage 2 native LLVM MIR JSON deserializes into MirProgram");
            assert!(
                mir_program.functions.len() >= 180,
                "expected >= 180 MIR functions across all 10 compiler modules, got {}",
                mir_program.functions.len()
            );
            for func in &mir_program.functions {
                mir_verify::verify_function(func).unwrap_or_else(|e| {
                    panic!(
                        "mir_verify rejected native stage2_llvm MIR for '{}': {e}",
                        func.name
                    )
                });
            }

            // ── Bonus Gate 2: stage2_llvm compiles & executes a user program ─
            let user_gr = tmp_dir.join("user_prog.gr");
            std::fs::write(
                &user_gr,
                r#"
struct Vec2 { x: u32, y: u32 }
query Sum(v: Vec2) -> u32 { return v.x + v.y }
query Main() -> u32 {
    let mut xs: [Vec2] = []
    xs = xs.push(Vec2 { x: 10u32, y: 20u32 })
    xs = xs.push(Vec2 { x: 30u32, y: 40u32 })
    let mut acc: u32 = 0
    for v in xs {
        acc += Sum(v: v)
    }
    return acc
}
"#,
            )
            .expect("write user_prog.gr");
            let user_ll = tmp_dir.join("user_prog.ll");
            let user_bin = tmp_dir.join("user_prog");
            let user_compile = Command::new(&stage2_bin)
                .arg("emit-llvm-run:Main")
                .arg(&user_ll)
                .arg(&user_gr)
                .output()
                .expect("stage2_llvm compiles user_prog.gr");
            assert!(
                user_compile.status.success(),
                "stage2_llvm user compile failed: {}",
                String::from_utf8_lossy(&user_compile.stderr)
            );
            compile_llvm_binary(&root, &user_ll, &user_bin);
            let user_run = Command::new(&user_bin).output().expect("run user_prog");
            assert!(user_run.status.success());
            assert_eq!(String::from_utf8_lossy(&user_run.stdout).trim(), "100");

            let _ = std::fs::remove_dir_all(&tmp_dir);
        })
        .expect("spawn stage3-llvm-bootstrap thread")
        .join()
        .expect("stage3-llvm-bootstrap thread panicked");
}

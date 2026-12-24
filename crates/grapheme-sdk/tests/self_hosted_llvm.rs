use grapheme_compiler::mir_verify;
use grapheme_sdk::{GraphemeEngine, TestRunOptions};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn compile_llvm_binary(root: &Path, ll_path: &Path, bin_path: &Path) {
    let rt_c = root.join("runtime/grapheme_llvm_rt.c");
    let status = Command::new("clang")
        .arg("-O2")
        .arg("-Wno-override-module")
        .arg(ll_path)
        .arg(&rt_c)
        .arg("-o")
        .arg(bin_path)
        .output()
        .expect("invoke clang to compile LLVM IR to native binary");
    assert!(
        status.status.success(),
        "clang failed on {}:\nstdout:\n{}\nstderr:\n{}\n--- LLVM IR ---\n{}",
        ll_path.display(),
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr),
        std::fs::read_to_string(ll_path).unwrap_or_default()
    );
}

#[test]
fn compiler_llvm_gr_compiles_verifies_mir_and_passes_smoke_test() {
    let root = repo_root();
    let llvm_path = root.join("compiler/llvm.gr");
    let engine = GraphemeEngine::builder().build();

    let compilation = engine
        .compile_file_for_eval(&llvm_path)
        .unwrap_or_else(|e| panic!("failed to compile compiler/llvm.gr:\n{e}"));
    for func in &compilation.mir.functions {
        mir_verify::verify_function(func)
            .unwrap_or_else(|e| panic!("mir_verify failed for '{}': {e}", func.name));
    }

    let report = engine
        .run_tests_file(&llvm_path, &TestRunOptions::all())
        .unwrap_or_else(|e| panic!("run_tests_file failed for compiler/llvm.gr: {e}"));
    assert!(
        report.passed,
        "compiler/llvm.gr tests or proofs failed:\n{report:#?}"
    );
}

#[test]
fn llvm_backend_matches_stage0_and_c99_on_unboxed_primitives_structs_and_control_flow() {
    std::thread::Builder::new()
        .name("llvm-diff-test".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let llvm_path = root.join("compiler/llvm.gr");
            let codegen_path = root.join("compiler/codegen.gr");
            let engine = GraphemeEngine::builder().build();
            let llvm_comp = engine
                .compile_file_for_eval(&llvm_path)
                .expect("compiler/llvm.gr compiles");
            let c99_comp = engine
                .compile_file_for_eval(&codegen_path)
                .expect("compiler/codegen.gr compiles");

            let program_src = r#"
struct Rgb {
    r: u8
    g: u8
    b: u8
}

struct Acc {
    total: u32
    step: u8
}

on Acc {
    query New(step: u8) -> Acc {
        return Acc { total: 0, step: step }
    }

    query Add(v: u32) on mut Self {
        self.total += v + (self.step as u32)
    }

    query Current() on ref Self -> u32 {
        return self.total
    }
}

query PackRgb(c: Rgb) -> u32 {
    return ((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32)
}

query CheckedDouble(x: u8) -> u8? {
    let d = x.checked_add(x)
    if d is None {
        return None
    }
    return d
}

query ClassifyByte(b: u8) -> u32 {
    return match b {
        0 => 10u32,
        1 | 2 => 20u32,
        0xFF => 99u32,
        _ => 1u32
    }
}

query Main() -> u64 {
    let px = Rgb { r: 0x12, g: 0x34, b: 0x56 }
    let packed = PackRgb(c: px)

    // Mut Self & Ref Self methods on unboxed struct
    let mut acc = Acc::New(step: 2)
    for i in 1..=4 {
        acc.Add(v: i as u32)
    }
    let acc_val = acc.Current()

    // Bitwise, binary literals, compound assignments, logical vs arithmetic right shift
    let mut flags: u8 = 0b0000_0001
    flags |= 0b0000_0100
    flags <<= 1
    flags ^= 0b0000_0010
    flags &= 0b0000_1111
    let inv = ~0b0000_1111u8
    let neg_shift: i8 = -16i8 >> 2
    let u_shift: u8 = 0x80u8 >> 2

    // Casts: narrowing, sign reinterpret, saturating float->int, f32 non-exact literal, Char/u8, Bool->u8
    let trunc = 0x1234u16 as u8
    let neg_byte = -1i8 as u8
    let sat_hi = 999.9 as u8
    let sat_lo = -42.5 as u8
    let f32_v: f32 = 0.1f32 + 0.2f32 + 3.7f32
    let f32_i = f32_v as u32
    let ascii_a = 'A' as u8
    let back_ch = ascii_a as Char
    let ch_ok = (back_ch == 'A') as u8

    // Overflow control methods + unboxed Optionals (?, ??, is None narrowing)
    let w_add = 250u8.wrapping_add(10)
    let s_sub = 5u8.saturating_sub(20)
    let s_mul = 200u8.saturating_mul(3)
    let c_ovf = CheckedDouble(x: 200) ?? 7
    let c_ok = CheckedDouble(x: 50) ?? 0
    let maybe: u16? = 100
    let mut opt_sum: u16 = 0
    if maybe is None {
        opt_sum = 0
    } else {
        opt_sum = maybe + 23
    }

    // Tuple destructuring + while/@max + match
    let pair = (10u16, 5u16)
    let (p0, p1) = pair
    let mut loop_acc: u32 = 0
    let mut k: u32 = 0
    @max(20)
    while k < 10 {
        k += 1
        if k == 5 {
            continue
        }
        if k == 8 {
            break
        }
        loop_acc += k
    }
    let m1 = ClassifyByte(b: 0xFF)
    let m2 = ClassifyByte(b: 2)

    let neg_adj: u64 = (neg_shift + 20i8) as u64
    return (packed as u64)
        + (acc_val as u64)
        + (flags as u64)
        + (inv as u64)
        + neg_adj
        + (u_shift as u64)
        + (trunc as u64)
        + (neg_byte as u64)
        + (sat_hi as u64)
        + (sat_lo as u64)
        + (f32_i as u64)
        + (ascii_a as u64)
        + (ch_ok as u64)
        + (w_add as u64)
        + (s_sub as u64)
        + (s_mul as u64)
        + (c_ovf as u64)
        + (c_ok as u64)
        + (opt_sum as u64)
        + ((p0 + p1) as u64)
        + (loop_acc as u64)
        + (m1 as u64)
        + (m2 as u64)
}
"#;

            let tmp_dir = std::env::temp_dir().join(format!(
                "grapheme_llvm_diff_test_{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

            // 1. Stage 0 Rust interpreter reference result
            let gr_path = tmp_dir.join("prog.gr");
            std::fs::write(&gr_path, program_src).expect("write prog.gr");
            let stage0_comp = engine
                .compile_file_for_eval(&gr_path)
                .expect("Stage 0 compiles program");
            let stage0_res = engine
                .eval_statement_op(&stage0_comp, "Main", &json!({}))
                .expect("Stage 0 evaluates Main");
            let expected_u64 = stage0_res
                .as_u64()
                .expect("Stage 0 Main returns u64 integer");

            // 2. Stage 1 Unboxed LLVM IR backend
            let llvm_out = engine
                .eval_statement_op(
                    &llvm_comp,
                    "CompileSourceToLlvm",
                    &json!({ "source": program_src, "main_mode": "run:Main" }),
                )
                .expect("CompileSourceToLlvm succeeds");
            assert!(
                llvm_out["parse_errors"].as_array().unwrap().is_empty(),
                "LLVM parse errors: {:#?}",
                llvm_out["parse_errors"]
            );
            assert!(
                llvm_out["type_errors"].as_array().unwrap().is_empty(),
                "LLVM type errors: {:#?}",
                llvm_out["type_errors"]
            );
            assert!(
                llvm_out["ownership_errors"].as_array().unwrap().is_empty(),
                "LLVM ownership errors: {:#?}",
                llvm_out["ownership_errors"]
            );
            let ir = llvm_out["llvm_ir"].as_str().expect("llvm_ir string");

            // Structural assertions verifying TRUE unboxed LLVM representation
            assert!(ir.contains("%struct.Rgb = type { i8, i8, i8 }"));
            assert!(ir.contains("%struct.Acc = type { i32, i8 }"));
            assert!(ir.contains("@llvm.uadd.with.overflow.i8"));
            assert!(ir.contains("@llvm.usub.sat.i8"));
            assert!(ir.contains("fptrunc double 0.1 to float"));
            assert!(!ir.contains("GrVal"), "LLVM IR must be completely unboxed!");

            let ll_path = tmp_dir.join("prog.ll");
            let llvm_bin = tmp_dir.join("prog_llvm");
            std::fs::write(&ll_path, ir).expect("write prog.ll");
            compile_llvm_binary(&root, &ll_path, &llvm_bin);

            let llvm_run = Command::new(&llvm_bin)
                .output()
                .expect("run compiled LLVM binary");
            assert!(
                llvm_run.status.success(),
                "LLVM binary failed: {}",
                String::from_utf8_lossy(&llvm_run.stderr)
            );
            let llvm_stdout = String::from_utf8_lossy(&llvm_run.stdout).trim().to_string();

            // 3. Stage 1 Boxed C99 backend (3-way differential parity check!)
            let c99_out = engine
                .eval_statement_op(
                    &c99_comp,
                    "CompileSourceToC",
                    &json!({ "source": program_src, "main_mode": "run:Main" }),
                )
                .expect("CompileSourceToC succeeds");
            let c_path = tmp_dir.join("prog.c");
            let c_bin = tmp_dir.join("prog_c99");
            std::fs::write(&c_path, c99_out["c_source"].as_str().unwrap()).expect("write prog.c");
            let c_build = Command::new("cc")
                .args(["-std=c99", "-O2", "-Wall", "-Wextra", "-Werror", "-I"])
                .arg(root.join("runtime"))
                .arg(&c_path)
                .arg(root.join("runtime/grapheme_rt.c"))
                .arg("-o")
                .arg(&c_bin)
                .output()
                .expect("compile C99 binary");
            assert!(
                c_build.status.success(),
                "C99 build failed: {}",
                String::from_utf8_lossy(&c_build.stderr)
            );
            let c_run = Command::new(&c_bin).output().expect("run C99 binary");
            assert!(c_run.status.success());
            let c99_stdout = String::from_utf8_lossy(&c_run.stdout).trim().to_string();

            assert_eq!(llvm_stdout, expected_u64.to_string());
            assert_eq!(c99_stdout, expected_u64.to_string());

            let _ = std::fs::remove_dir_all(&tmp_dir);
        })
        .expect("spawn llvm-diff-test thread")
        .join()
        .expect("llvm-diff-test thread panicked");
}

#[test]
fn llvm_backend_traps_deterministically_on_overflow_div_zero_shift_oob_and_max_loop() {
    std::thread::Builder::new()
        .name("llvm-trap-tests".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let llvm_path = root.join("compiler/llvm.gr");
            let engine = GraphemeEngine::builder().build();
            let llvm_comp = engine
                .compile_file_for_eval(&llvm_path)
                .expect("compiler/llvm.gr compiles");

            let tmp_dir = std::env::temp_dir()
                .join(format!("grapheme_llvm_trap_tests_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

            let cases = [
                (
                    "u8_overflow",
                    "query Main() -> u8 { let a: u8 = 250\n let b: u8 = 10\n return a + b }",
                    "integer overflow in '+'",
                ),
                (
                    "div_zero",
                    "query Main() -> u32 { let a: u32 = 10\n let b: u32 = 0\n return a / b }",
                    "division by zero",
                ),
                (
                    "i8_min_div_m1",
                    "query Main() -> i8 { let a: i8 = -128\n let b: i8 = -1\n return a / b }",
                    "integer overflow in '/'",
                ),
                (
                    "shift_oob",
                    "query Main() -> u8 { let a: u8 = 1\n let s: Int = 8\n return a << s }",
                    "shift count out of range",
                ),
                (
                    "max_loop",
                    "query Main() -> Int { let mut i = 0\n @max(3)\n loop { i += 1 }\n return i }",
                    "@max(3) loop bound exceeded",
                ),
            ];

            for (name, src, expected_err) in cases {
                let out = engine
                    .eval_statement_op(
                        &llvm_comp,
                        "CompileSourceToLlvm",
                        &json!({ "source": src, "main_mode": "run:Main" }),
                    )
                    .unwrap_or_else(|e| panic!("CompileSourceToLlvm failed for {name}: {e}"));
                let ll_path = tmp_dir.join(format!("{name}.ll"));
                let bin_path = tmp_dir.join(name);
                std::fs::write(&ll_path, out["llvm_ir"].as_str().unwrap()).expect("write ll");
                compile_llvm_binary(&root, &ll_path, &bin_path);

                let run = Command::new(&bin_path).output().expect("run trap binary");
                assert!(
                    !run.status.success(),
                    "expected trap for '{name}', but exited with 0 (stdout={})",
                    String::from_utf8_lossy(&run.stdout)
                );
                let stderr = String::from_utf8_lossy(&run.stderr);
                assert!(
                    stderr.contains(expected_err),
                    "case '{name}' stderr did not contain '{expected_err}':\n{stderr}"
                );
            }

            let _ = std::fs::remove_dir_all(&tmp_dir);
        })
        .expect("spawn llvm-trap-tests thread")
        .join()
        .expect("llvm-trap-tests thread panicked");
}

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

#[test]
fn llvm_backend_executes_unboxed_enums_recursive_adts_and_match() {
    std::thread::Builder::new()
        .name("llvm-enums-test".to_string())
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
enum Op {
    Add,
    Sub,
    Mul
}

enum Token {
    Num(u32),
    Tag { code: u8, active: Bool },
    Eof
}

enum Expr {
    Num(Int),
    Add { left: Expr, right: Expr },
    Mul(Expr, Expr)
}

query ApplyOp(op: Op, a: Int, b: Int) -> Int {
    return match op {
        Op::Add => a + b,
        Op::Sub => a - b,
        Op::Mul => a * b
    }
}

query ScoreToken(tok: Token) -> u32 {
    match tok {
        Token::Num(v) => {
            return v * 2u32
        },
        Token::Tag { code, active } => {
            if active {
                return (code as u32) + 100u32
            }
            return code as u32
        },
        Token::Eof => {
            return 7u32
        }
    }
}

query Eval(e: Expr) -> Int {
    return match e {
        Expr::Num(n) => n,
        Expr::Add { left, right } => Eval(e: left) + Eval(e: right),
        Expr::Mul(a, b) => Eval(e: a) * Eval(e: b)
    }
}

query Main() -> Int {
    let op_sum = ApplyOp(op: Op::Add, a: 10, b: 5)
        + ApplyOp(op: Op::Sub, a: 10, b: 3)
        + ApplyOp(op: Op::Mul, a: 4, b: 6)

    let t1 = ScoreToken(tok: Token::Num(21u32))
    let t2 = ScoreToken(tok: Token::Tag { code: 15u8, active: true })
    let t3 = ScoreToken(tok: Token::Tag { code: 9u8, active: false })
    let t4 = ScoreToken(tok: Token::Eof)

    let tree = Expr::Mul(
        Expr::Add { left: Expr::Num(2), right: Expr::Num(3) },
        Expr::Add { left: Expr::Num(4), right: Expr::Num(5) }
    )
    let eval_res = Eval(e: tree)

    return op_sum + ((t1 + t2 + t3 + t4) as Int) + eval_res
}
"#;

            let tmp_dir = std::env::temp_dir()
                .join(format!("grapheme_llvm_enums_test_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

            let gr_path = tmp_dir.join("enums.gr");
            std::fs::write(&gr_path, program_src).expect("write enums.gr");
            let stage0_comp = engine
                .compile_file_for_eval(&gr_path)
                .expect("Stage 0 compiles enums.gr");
            let expected = engine
                .eval_statement_op(&stage0_comp, "Main", &json!({}))
                .expect("Stage 0 evaluates Main")
                .as_i64()
                .expect("Stage 0 Main returns Int");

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
            let ir = llvm_out["llvm_ir"].as_str().expect("llvm_ir string");

            // Structural assertions: unit-only Op is bare i32, payload Token is unboxed tagged union,
            // recursive Expr uses ptr-boxed payload fields via @gr_rt_box_alloc_arc.
            assert!(
                !ir.contains("%enum.Op = type"),
                "Unit-only enum Op must be bare i32"
            );
            assert!(ir.contains("%enum.Token = type { i32,"));
            assert!(ir.contains("%enum.Token.Tag = type { i8, i1 }"));
            assert!(ir.contains("%enum.Expr.Add = type { ptr, ptr }"));
            assert!(ir.contains("call ptr @gr_rt_box_alloc_arc("));
            assert!(!ir.contains("GrVal"));

            let ll_path = tmp_dir.join("enums.ll");
            let llvm_bin = tmp_dir.join("enums_llvm");
            std::fs::write(&ll_path, ir).expect("write enums.ll");
            compile_llvm_binary(&root, &ll_path, &llvm_bin);

            let llvm_run = Command::new(&llvm_bin).output().expect("run enums_llvm");
            assert!(
                llvm_run.status.success(),
                "enums_llvm failed: {}",
                String::from_utf8_lossy(&llvm_run.stderr)
            );
            let llvm_stdout = String::from_utf8_lossy(&llvm_run.stdout).trim().to_string();

            // 3-way check against Stage 1 C99
            let c99_out = engine
                .eval_statement_op(
                    &c99_comp,
                    "CompileSourceToC",
                    &json!({ "source": program_src, "main_mode": "run:Main" }),
                )
                .expect("CompileSourceToC succeeds");
            let c_path = tmp_dir.join("enums.c");
            let c_bin = tmp_dir.join("enums_c99");
            std::fs::write(&c_path, c99_out["c_source"].as_str().unwrap()).expect("write enums.c");
            let c_build = Command::new("cc")
                .args(["-std=c99", "-O2", "-Wall", "-Wextra", "-Werror", "-I"])
                .arg(root.join("runtime"))
                .arg(&c_path)
                .arg(root.join("runtime/grapheme_rt.c"))
                .arg("-o")
                .arg(&c_bin)
                .output()
                .expect("compile enums_c99");
            assert!(c_build.status.success());
            let c_run = Command::new(&c_bin).output().expect("run enums_c99");
            assert!(c_run.status.success());
            let c99_stdout = String::from_utf8_lossy(&c_run.stdout).trim().to_string();

            assert_eq!(llvm_stdout, expected.to_string());
            assert_eq!(c99_stdout, expected.to_string());
            let _ = std::fs::remove_dir_all(&tmp_dir);
        })
        .expect("spawn llvm-enums-test thread")
        .join()
        .expect("llvm-enums-test thread panicked");
}

#[test]
fn llvm_backend_executes_cow_string_list_map_set_and_collection_loops() {
    std::thread::Builder::new()
        .name("llvm-collections-test".to_string())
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

query Main() -> String {
    // 1. String ops & methods (UTF-8 char/byte slicing, comparison, concat, to_string)
    let raw = "hello,grapheme"
    let first = raw.slice_chars(0, 5)
    let second = raw.slice_bytes(6, 14) ?? ""
    let ch0 = raw.char_at(0) ?? '?'
    let b0 = raw.byte_at(0) ?? 0
    let cmp_ok = (first == "hello") && (first < second) && (second != "world")

    // 2. Unboxed List<u8> + COW isolation check
    let a: [u8] = [1u8, 2u8, 3u8]
    let mut b = a
    b = b.push(99u8)
    b = b.set(0, 10u8)
    let mut sum_a: u32 = 0
    for x in a {
        sum_a += x as u32
    }
    let mut sum_b: u32 = 0
    for x in b {
        sum_b += x as u32
    }

    // 3. Unboxed List<Rgb> of struct values
    let mut colors: [Rgb] = []
    colors = colors.push(Rgb { r: 10u8, g: 20u8, b: 30u8 })
    colors = colors.push(Rgb { r: 40u8, g: 50u8, b: 60u8 })
    let mut rgb_sum: u32 = 0
    for c in colors {
        rgb_sum += (c.r as u32) + (c.g as u32) + (c.b as u32)
    }

    // 4. COW Map<String, u32> + iteration
    let m1: Map<String, u32> = Map { "alpha": 10u32, "beta": 20u32 }
    let mut m2 = m1
    m2 = m2.set("gamma", 30u32)
    m2 = m2.remove("alpha")
    let mut map_total: u32 = 0
    for (k, v) in m2 {
        map_total += (k.len() as u32) + v
    }

    // 5. COW Set<u8> + set algebra + iteration
    let s1: Set<u8> = Set [1u8, 2u8, 3u8]
    let s2: Set<u8> = Set [3u8, 4u8]
    let su = s1.union(s2)
    let si = s1.intersect(s2)
    let sd = s1.diff(s2)
    let mut set_sum: u32 = 0
    for elem in su {
        set_sum += elem as u32
    }

    return first
        + ":" + second
        + ":" + ch0.to_string()
        + ":" + b0.to_string()
        + ":" + cmp_ok.to_string()
        + ":" + a.len().to_string()
        + ":" + sum_a.to_string()
        + ":" + b.len().to_string()
        + ":" + sum_b.to_string()
        + ":" + rgb_sum.to_string()
        + ":" + m1.len().to_string()
        + ":" + m2.len().to_string()
        + ":" + map_total.to_string()
        + ":" + si.len().to_string()
        + ":" + sd.len().to_string()
        + ":" + set_sum.to_string()
}
"#;

            let tmp_dir = std::env::temp_dir().join(format!(
                "grapheme_llvm_collections_test_{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

            let gr_path = tmp_dir.join("collections.gr");
            std::fs::write(&gr_path, program_src).expect("write collections.gr");
            let stage0_comp = engine
                .compile_file_for_eval(&gr_path)
                .expect("Stage 0 compiles collections.gr");
            let expected = engine
                .eval_statement_op(&stage0_comp, "Main", &json!({}))
                .expect("Stage 0 evaluates Main")
                .as_str()
                .expect("Stage 0 Main returns String")
                .to_string();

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
            let ir = llvm_out["llvm_ir"].as_str().expect("llvm_ir string");
            assert!(ir.contains("%struct.Rgb = type { i8, i8, i8 }"));
            assert!(ir.contains("@gr_rt_list_push"));
            assert!(ir.contains("@gr_rt_map_set"));
            assert!(ir.contains("@gr_rt_set_union"));
            assert!(!ir.contains("GrVal"));

            let ll_path = tmp_dir.join("collections.ll");
            let llvm_bin = tmp_dir.join("collections_llvm");
            std::fs::write(&ll_path, ir).expect("write collections.ll");
            compile_llvm_binary(&root, &ll_path, &llvm_bin);

            let llvm_run = Command::new(&llvm_bin)
                .output()
                .expect("run collections_llvm");
            assert!(
                llvm_run.status.success(),
                "collections_llvm failed: {}",
                String::from_utf8_lossy(&llvm_run.stderr)
            );
            let llvm_stdout = String::from_utf8_lossy(&llvm_run.stdout).trim().to_string();

            // 3-way parity with Stage 1 C99
            let c99_out = engine
                .eval_statement_op(
                    &c99_comp,
                    "CompileSourceToC",
                    &json!({ "source": program_src, "main_mode": "run:Main" }),
                )
                .expect("CompileSourceToC succeeds");
            let c_path = tmp_dir.join("collections.c");
            let c_bin = tmp_dir.join("collections_c99");
            std::fs::write(&c_path, c99_out["c_source"].as_str().unwrap())
                .expect("write collections.c");
            let c_build = Command::new("cc")
                .args(["-std=c99", "-O2", "-Wall", "-Wextra", "-Werror", "-I"])
                .arg(root.join("runtime"))
                .arg(&c_path)
                .arg(root.join("runtime/grapheme_rt.c"))
                .arg("-o")
                .arg(&c_bin)
                .output()
                .expect("compile collections_c99");
            assert!(c_build.status.success());
            let c_run = Command::new(&c_bin).output().expect("run collections_c99");
            assert!(c_run.status.success());
            let c99_stdout = String::from_utf8_lossy(&c_run.stdout).trim().to_string();

            assert_eq!(llvm_stdout, expected);
            assert_eq!(c99_stdout, expected);
            let _ = std::fs::remove_dir_all(&tmp_dir);
        })
        .expect("spawn llvm-collections-test thread")
        .join()
        .expect("llvm-collections-test thread panicked");
}

#[test]
fn llvm_backend_monomorphizes_generic_functions_structs_and_methods() {
    std::thread::Builder::new()
        .name("llvm-generics-test".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let root = repo_root();
            let llvm_path = root.join("compiler/llvm.gr");
            let engine = GraphemeEngine::builder().build();
            let llvm_comp = engine
                .compile_file_for_eval(&llvm_path)
                .expect("compiler/llvm.gr compiles");

            // Part A: Generic free functions + generic structs (Stage 0 == Stage 1 LLVM parity)
            let program_src = r#"
struct Pair<A, B> {
    first: A
    second: B
}

query Identity<T>(x: T) -> T {
    return x
}

query Swap<A, B>(a: A, b: B) -> (B, A) {
    return (b, a)
}

query GetFirst<A, B>(p: Pair<A, B>) -> A {
    return p.first
}

query GetSecond<A, B>(p: Pair<A, B>) -> B {
    return p.second
}

query Main() -> u64 {
    let a = Identity<u8>(x: 7u8)
    let b = Identity(x: 42u32)
    let (s0, s1) = Swap(a: 10u16, b: 200u32)

    let p: Pair<u8, u32> = Pair<u8, u32> { first: 5u8, second: 250u32 }
    let pf = GetFirst(p: p)
    let ps = GetSecond(p: p)

    let p2 = Pair { first: 1000u64, second: true }
    let p2f = GetFirst(p: p2)

    return (a as u64) + (b as u64) + (s0 as u64) + (s1 as u64) + (pf as u64) + (ps as u64) + p2f
}
"#;

            let tmp_dir = std::env::temp_dir().join(format!(
                "grapheme_llvm_generics_test_{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

            let gr_path = tmp_dir.join("generics.gr");
            std::fs::write(&gr_path, program_src).expect("write generics.gr");
            let stage0_comp = engine
                .compile_file_for_eval(&gr_path)
                .expect("Stage 0 compiles generics.gr");
            let expected = engine
                .eval_statement_op(&stage0_comp, "Main", &json!({}))
                .expect("Stage 0 evaluates Main")
                .as_u64()
                .expect("Stage 0 Main returns u64");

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
            let ir = llvm_out["llvm_ir"].as_str().expect("llvm_ir string");

            assert!(ir.contains("%struct.Pair__u8__u32 = type { i8, i32 }"));
            assert!(ir.contains("%struct.Pair__u64__Bool = type { i64, i1 }"));
            assert!(ir.contains("define internal i8 @gr_fn_Identity__u8("));
            assert!(ir.contains("define internal i32 @gr_fn_Identity__u32("));
            assert!(!ir.contains("GrVal"));

            let ll_path = tmp_dir.join("generics.ll");
            let llvm_bin = tmp_dir.join("generics_llvm");
            std::fs::write(&ll_path, ir).expect("write generics.ll");
            compile_llvm_binary(&root, &ll_path, &llvm_bin);

            let llvm_run = Command::new(&llvm_bin).output().expect("run generics_llvm");
            assert!(
                llvm_run.status.success(),
                "generics_llvm failed: {}",
                String::from_utf8_lossy(&llvm_run.stderr)
            );
            let llvm_stdout = String::from_utf8_lossy(&llvm_run.stdout).trim().to_string();
            assert_eq!(llvm_stdout, expected.to_string());

            // Part B: Generic struct `on Pair<A, B>` methods (monomorphized directly by Stage 1 LLVM)
            let method_src = r#"
struct Pair<A, B> {
    first: A
    second: B
}

on Pair<A, B> {
    query First() on ref Self -> A {
        return self.first
    }

    query SetSecond(v: B) on mut Self {
        self.second = v
    }

    query Second() on ref Self -> B {
        return self.second
    }
}

query Main() -> u64 {
    let mut p: Pair<u8, u32> = Pair<u8, u32> { first: 5u8, second: 100u32 }
    p.SetSecond(v: 250u32)
    let p2 = Pair<u64, Bool> { first: 1000u64, second: true }
    return (p.First() as u64) + (p.Second() as u64) + p2.First()
}
"#;
            let method_out = engine
                .eval_statement_op(
                    &llvm_comp,
                    "CompileSourceToLlvm",
                    &json!({ "source": method_src, "main_mode": "run:Main" }),
                )
                .expect("CompileSourceToLlvm succeeds on generic methods");
            let method_ir = method_out["llvm_ir"].as_str().expect("method llvm_ir");
            assert!(method_ir.contains("%struct.Pair__u8__u32 = type { i8, i32 }"));
            assert!(method_ir.contains("@gr_m_Pair__u8__u32__SetSecond("));
            assert!(method_ir.contains("@gr_m_Pair__u64__Bool__First("));

            let m_ll = tmp_dir.join("generic_methods.ll");
            let m_bin = tmp_dir.join("generic_methods_llvm");
            std::fs::write(&m_ll, method_ir).expect("write generic_methods.ll");
            compile_llvm_binary(&root, &m_ll, &m_bin);
            let m_run = Command::new(&m_bin)
                .output()
                .expect("run generic_methods_llvm");
            assert!(
                m_run.status.success(),
                "generic_methods_llvm failed: {}",
                String::from_utf8_lossy(&m_run.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&m_run.stdout).trim(), "1255");

            let _ = std::fs::remove_dir_all(&tmp_dir);
        })
        .expect("spawn llvm-generics-test thread")
        .join()
        .expect("llvm-generics-test thread panicked");
}

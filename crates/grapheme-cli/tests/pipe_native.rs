use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use grapheme_compiler::compile;
use grapheme_sdk::GraphemeEngine;
use serde_json::json;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "grapheme_pipe_native_{tag}_{}_{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create tmp dir");
    dir
}

fn eval_main(source: &str) -> serde_json::Value {
    let compilation = compile(source).expect("VM compile");
    let engine = GraphemeEngine::builder().build();
    engine
        .eval_statement_op(&compilation, "Main", &json!({}))
        .expect("VM eval Main")
}

fn build_native(src: &Path, out: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_grapheme"))
        .arg("build")
        .arg(src)
        .arg("--emit=native")
        .arg("-o")
        .arg(out)
        .output()
        .expect("build native pipe binary")
}

fn assert_vm_and_native(tag: &str, source: &str, expected: i64) {
    let vm = eval_main(source);
    assert_eq!(vm, json!(expected), "VM result for {tag}");

    let dir = tmp_dir(tag);
    let src_path = dir.join("main.gr");
    std::fs::write(&src_path, source).expect("write source");
    let native_path = dir.join("main_bin");
    let build = build_native(&src_path, &native_path);
    assert!(
        build.status.success(),
        "native build failed for {tag}:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new(&native_path)
        .output()
        .expect("run native pipe binary");
    assert!(
        run.status.success(),
        "native binary failed for {tag}: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim(),
        expected.to_string(),
        "native result for {tag}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn assert_native_fails(tag: &str, source: &str, needle: &str) {
    let dir = tmp_dir(tag);
    let src_path = dir.join("main.gr");
    std::fs::write(&src_path, source).expect("write source");
    let native_path = dir.join("main_bin");
    let build = build_native(&src_path, &native_path);
    assert!(
        !build.status.success(),
        "native build unexpectedly succeeded for {tag}"
    );
    let stderr = format!(
        "{}\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    assert!(
        stderr.contains(needle),
        "expected {needle} in native failure for {tag}:\n{stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pipe_builder_chain_runs_on_vm_and_native_llvm() {
    let source = r#"
query Inc(n: Int) -> Int {
    return n + 1
}

query Double(n: Int) -> Int {
    return n * 2
}

query Add(a: Int, b: Int) -> Int {
    return a + b
}

query Main() -> Int {
    return 1
        |> Inc()
        |> Double()
        |> Add(b: 3)
}
"#;
    assert_vm_and_native("chain", source, 7);
}

#[test]
fn imported_pipe_builder_chain_runs_on_vm_and_native_llvm() {
    let dir = tmp_dir("import");
    std::fs::write(
        dir.join("build.gr"),
        r#"
query Add(n: Int, b: Int) -> Int {
    return n + b
}

query Inc(n: Int) -> Int {
    return n + 1
}
"#,
    )
    .expect("write build.gr");
    let src_path = dir.join("main.gr");
    std::fs::write(
        &src_path,
        r#"
import { Add, Inc } from "./build.gr"

query Main() -> Int {
    return 1
        |> Inc()
        |> Add(b: 3)
        |> Inc()
}
"#,
    )
    .expect("write main.gr");

    let engine = GraphemeEngine::builder().build();
    let compilation = engine
        .compile_file_for_eval(&src_path)
        .expect("VM should compile imported pipe chain");
    let vm = engine
        .eval_statement_op(&compilation, "Main", &json!({}))
        .expect("VM should evaluate imported pipe chain");
    assert_eq!(vm, json!(6));

    let native_path = dir.join("pipe_import_bin");
    let build = build_native(&src_path, &native_path);
    assert!(
        build.status.success(),
        "native imported pipe build failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new(&native_path)
        .output()
        .expect("run native imported pipe binary");
    assert!(
        run.status.success(),
        "native imported pipe binary failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "6");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn duplicate_imported_names_keep_the_callers_pipe_signature() {
    let dir = tmp_dir("dup_sig");
    std::fs::write(
        dir.join("left.gr"),
        r#"
query Mix(n: Int, extra: Int) -> Int {
    return n + extra
}
"#,
    )
    .expect("write left.gr");
    std::fs::write(
        dir.join("right.gr"),
        r#"
query Mix(b: Int, extra: Int) -> Int {
    return b * extra
}
"#,
    )
    .expect("write right.gr");
    let src_path = dir.join("main.gr");
    std::fs::write(
        &src_path,
        r#"
import { Mix } from "./left.gr"
import { Mix as OtherMix } from "./right.gr"

query Main() -> Int {
    return 4 |> Mix(extra: 3)
}
"#,
    )
    .expect("write main.gr");

    let engine = GraphemeEngine::builder().build();
    let compilation = engine
        .compile_file_for_eval(&src_path)
        .expect("VM should compile duplicate-signature pipe");
    let vm = engine
        .eval_statement_op(&compilation, "Main", &json!({}))
        .expect("VM should evaluate duplicate-signature pipe");
    assert_eq!(vm, json!(7));

    let native_path = dir.join("pipe_dup_bin");
    let build = build_native(&src_path, &native_path);
    assert!(
        build.status.success(),
        "duplicate-signature pipe build failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new(&native_path)
        .output()
        .expect("run duplicate-signature pipe binary");
    assert!(
        run.status.success(),
        "duplicate-signature pipe binary failed"
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim(),
        "7",
        "pipe must use left.Mix, whose first parameter is n; right.Mix names its first parameter b"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pipe_in_previously_skipped_positions_matches_vm_and_native() {
    assert_vm_and_native(
        "list",
        r#"
query Inc(n: Int) -> Int { return n + 1 }
query Main() -> Int {
    let xs = [1 |> Inc()]
    return xs.get(0) ?? 0
}
"#,
        2,
    );
    assert_vm_and_native(
        "struct",
        r#"
query Inc(n: Int) -> Int { return n + 1 }
struct Wrap { v: Int }
query Main() -> Int {
    let w = Wrap { v: 1 |> Inc() }
    return w.v
}
"#,
        2,
    );
    assert_vm_and_native(
        "tuple",
        r#"
query Inc(n: Int) -> Int { return n + 1 }
query Main() -> Int {
    let t = (1 |> Inc(), 9)
    return t.0
}
"#,
        2,
    );
    assert_vm_and_native(
        "map",
        r#"
query Inc(n: Int) -> Int { return n + 1 }
query Main() -> Int {
    let m = Map<String, Int> { "a": 1 |> Inc() }
    return m.get("a") ?? 0
}
"#,
        2,
    );
    assert_vm_and_native(
        "match_expr",
        r#"
query Inc(n: Int) -> Int { return n + 1 }
query Main() -> Int {
    return match 1 {
        _ => 0 |> Inc()
    }
}
"#,
        1,
    );
    assert_vm_and_native(
        "if_cond",
        r#"
query IsOne(n: Int) -> Bool { return n == 1 }
query Main() -> Int {
    if 1 |> IsOne() { return 7 }
    return 0
}
"#,
        7,
    );
    assert_vm_and_native(
        "for_iter",
        r#"
query Ones(n: Int) -> [Int] { return [n] }
query Main() -> Int {
    let mut s = 0
    for x in 7 |> Ones() { s = x }
    return s
}
"#,
        7,
    );
    assert_vm_and_native(
        "match_arm",
        r#"
query Inc(n: Int) -> Int { return n + 1 }
query Main() -> Int {
    match 0 {
        _ => { return 1 |> Inc() }
    }
}
"#,
        2,
    );
    assert_vm_and_native(
        "while_max",
        r#"
query Bound(n: Int) -> Int { return n }
query Main() -> Int {
    let mut i = 0
    @max(3 |> Bound())
    while i < 3 { i = i + 1 }
    return i
}
"#,
        3,
    );
    assert_vm_and_native(
        "question",
        r#"
error E { code: Int }
query MaybeInc(n: Int) throws E -> Int {
    return n + 1
}
query Main() throws E -> Int {
    return 1 |> MaybeInc()?
}
"#,
        2,
    );
    assert_vm_and_native(
        "method_body",
        r#"
struct Counter { value: Int }
on Counter {
    query Add(n: Int) on ref Self -> Int { return self.value + n }
    query TwiceAdd() on ref Self -> Int { return 3 |> self.Add() }
}
query Main() -> Int {
    let c = Counter { value: 10 }
    return c.TwiceAdd()
}
"#,
        13,
    );
    assert_vm_and_native(
        "method_pipe",
        r#"
struct Counter { value: Int }
on Counter {
    query Add(n: Int) on ref Self -> Int { return self.value + n }
}
query Main() -> Int {
    let c = Counter { value: 10 }
    return 3 |> c.Add()
}
"#,
        13,
    );
}

#[test]
fn function_and_method_name_collision_keeps_free_function_pipe_signature() {
    assert_vm_and_native(
        "collide",
        r#"
query Mix(n: Int, extra: Int) -> Int {
    return n + extra
}
struct Box { v: Int }
on Box {
    query Mix(b: Int) on ref Self -> Int {
        return self.v * b
    }
}
query Main() -> Int {
    return 4 |> Mix(extra: 3)
}
"#,
        7,
    );
}

#[test]
fn associated_call_pipe_runs_on_vm_and_native() {
    assert_vm_and_native(
        "assoc",
        r#"
struct Counter { value: Int }
on Counter {
    query AddTo(n: Int, extra: Int) -> Int {
        return n + extra
    }
}
query Main() -> Int {
    return 4 |> Counter::AddTo(extra: 3)
}
"#,
        7,
    );
}

#[test]
fn associated_call_pipe_uses_qualified_owner_not_bare_method_name() {
    assert_vm_and_native(
        "assoc_owner",
        r#"
struct Left { v: Int }
struct Right { v: Int }
on Left {
    query Mix(n: Int, extra: Int) -> Int {
        return n + extra
    }
}
on Right {
    query Mix(b: Int, extra: Int) -> Int {
        return b * extra
    }
}
query Main() -> Int {
    return 4 |> Left::Mix(extra: 3)
}
"#,
        7,
    );
}

#[test]
fn imported_associated_call_pipe_runs_on_vm_and_native() {
    let dir = tmp_dir("assoc_import");
    std::fs::write(
        dir.join("counter.gr"),
        r#"
struct Counter { value: Int }
on Counter {
    query AddTo(n: Int, extra: Int) -> Int {
        return n + extra
    }
}
"#,
    )
    .expect("write counter.gr");
    let src_path = dir.join("main.gr");
    std::fs::write(
        &src_path,
        r#"
import { Counter } from "./counter.gr"

query Main() -> Int {
    return 4 |> Counter::AddTo(extra: 3)
}
"#,
    )
    .expect("write main.gr");

    let engine = GraphemeEngine::builder().build();
    let compilation = engine
        .compile_file_for_eval(&src_path)
        .expect("VM should compile imported associated pipe");
    let vm = engine
        .eval_statement_op(&compilation, "Main", &json!({}))
        .expect("VM should evaluate imported associated pipe");
    assert_eq!(vm, json!(7));

    let native_path = dir.join("assoc_import_bin");
    let build = build_native(&src_path, &native_path);
    assert!(
        build.status.success(),
        "native imported associated pipe build failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new(&native_path)
        .output()
        .expect("run native imported associated pipe binary");
    assert!(
        run.status.success(),
        "native imported associated pipe binary failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "7");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_pipes_fail_native_compilation() {
    assert_native_fails(
        "unknown",
        r#"
query Main() -> Int {
    return 1 |> Missing()
}
"#,
        "unknown_op",
    );
    assert_native_fails(
        "no_params",
        r#"
query Zero() -> Int { return 1 }
query Main() -> Int {
    return 1 |> Zero()
}
"#,
        "invalid_pipe",
    );
    assert_native_fails(
        "dup_first",
        r#"
query Add(a: Int, b: Int) -> Int { return a + b }
query Main() -> Int {
    return 1 |> Add(a: 9, b: 2)
}
"#,
        "duplicate_pipe_arg",
    );
    assert_native_fails(
        "non_call",
        r#"
query Main() -> Int {
    return 1 |> 2
}
"#,
        "invalid_pipe",
    );
}

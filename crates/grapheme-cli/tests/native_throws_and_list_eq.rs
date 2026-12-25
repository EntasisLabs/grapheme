//! Native LLVM lowering for `throws` / `?` and structural list `==` / `!=`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn grapheme_bin() -> &'static str {
    env!("CARGO_BIN_EXE_grapheme")
}

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "grapheme_native_throws_eq_{tag}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create tmp dir");
    dir
}

fn write_src(dir: &Path, name: &str, src: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, src).expect("write source");
    path
}

fn build_native(src: &Path, out: &Path) {
    let output = Command::new(grapheme_bin())
        .arg("build")
        .arg(src)
        .arg("--emit=native")
        .arg("-o")
        .arg(out)
        .output()
        .expect("run grapheme build --emit=native");
    assert!(
        output.status.success(),
        "native build failed for {}:\nstdout:\n{}\nstderr:\n{}",
        src.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_native(bin: &Path) -> (bool, String, String) {
    let output = Command::new(bin).output().expect("run native binary");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).trim().to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

fn compile_and_run(tag: &str, src: &str) -> (bool, String, String) {
    let dir = tmp_dir(tag);
    let src_path = write_src(&dir, "main.gr", src);
    let bin_path = dir.join("main_bin");
    build_native(&src_path, &bin_path);
    let result = run_native(&bin_path);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

#[test]
fn native_throws_ok_path_and_question_propagate() {
    let (ok, stdout, stderr) = compile_and_run(
        "throws_ok",
        r#"
error E { code: Int }

query Maybe(n: Int) throws E -> Int {
    if n < 0 {
        fail E { code: 1, message: "neg" }
    }
    return n + 1
}

query Wrap(n: Int) throws E -> Int {
    let v = Maybe(n: n)?
    return v + 10
}

query Main() throws E -> Int {
    return Wrap(n: 4)?
}
"#,
    );
    assert!(ok, "ok path failed: {stderr}");
    assert_eq!(stdout, "15");
}

#[test]
fn native_throws_error_path_unhandled_exits_nonzero() {
    let (ok, _, stderr) = compile_and_run(
        "throws_err",
        r#"
error E { code: Int }

query Boom() throws E -> Int {
    fail E { code: 7, message: "boom" }
}

query Main() throws E -> Int {
    return Boom()?
}
"#,
    );
    assert!(!ok, "unhandled error should fail the native process");
    assert!(
        stderr.contains("boom") || stderr.contains("E") || stderr.contains("unhandled"),
        "expected error diagnostic, got: {stderr}"
    );
}

#[test]
fn native_throws_nested_propagation_and_early_return() {
    let (ok, stdout, stderr) = compile_and_run(
        "throws_nested",
        r#"
error E { code: Int }

query Inner(n: Int) throws E -> Int {
    if n == 0 {
        fail E { code: 2, message: "zero" }
    }
    return n
}

query Mid(n: Int) throws E -> Int {
    if n < 0 {
        return 0
    }
    return Inner(n: n)?
}

query Outer(n: Int) throws E -> Int {
    let v = Mid(n: n)?
    return v * 2
}

query Main() throws E -> Int {
    let a = Outer(n: 5)?
    let b = Outer(n: -3)?
    return a + b
}
"#,
    );
    assert!(ok, "nested throws failed: {stderr}");
    assert_eq!(stdout, "10");
}

#[test]
fn native_throws_multiple_error_types_and_match() {
    let (ok, stdout, stderr) = compile_and_run(
        "throws_match",
        r#"
error A { code: Int }
error B { code: Int }

query Pick(n: Int) throws A | B -> Int {
    if n == 1 {
        fail A { code: 1, message: "a" }
    }
    if n == 2 {
        fail B { code: 2, message: "b" }
    }
    return n
}

query Handle(n: Int) -> Int {
    return match Pick(n: n) {
        A(e) => 10,
        B(e) => 20,
        _ => 30
    }
}

query Main() -> Int {
    return Handle(n: 1) + Handle(n: 2) + Handle(n: 3)
}
"#,
    );
    assert!(ok, "match catch failed: {stderr}");
    assert_eq!(stdout, "60");
}

#[test]
fn native_throws_arc_strings_and_lists_on_error_path() {
    let (ok, _, stderr) = compile_and_run(
        "throws_arc",
        r#"
error E { code: Int }

query Make() -> [String] {
    return ["alpha", "beta"]
}

query Boom(xs: [String]) throws E -> [String] {
    let kept = xs
    fail E { code: 3, message: kept.get(0) ?? "missing" }
}

query Wrap() throws E -> [String] {
    let xs = Make()
    return Boom(xs: xs)?
}

query Main() throws E -> Int {
    let ys = Wrap()?
    return ys.len()
}
"#,
    );
    assert!(!ok, "ARC error path should surface the unhandled error");
    assert!(
        stderr.contains("alpha") || stderr.contains("E") || stderr.contains("unhandled"),
        "expected ARC error diagnostic, got: {stderr}"
    );
}

#[test]
fn native_throws_arc_ok_path_keeps_strings() {
    let (ok, stdout, stderr) = compile_and_run(
        "throws_arc_ok",
        r#"
error E { code: Int }

query Make() -> [String] {
    return ["alpha", "beta"]
}

query Maybe(flag: Bool) throws E -> [String] {
    let xs = Make()
    if flag {
        fail E { code: 4, message: "nope" }
    }
    return xs
}

query Main() throws E -> Int {
    let ys = Maybe(flag: false)?
    if ys == ["alpha", "beta"] {
        return ys.len()
    }
    return 0
}
"#,
    );
    assert!(ok, "ARC ok path failed: {stderr}");
    assert_eq!(stdout, "2");
}

#[test]
fn native_list_eq_empty_equal_unequal_and_lengths() {
    let (ok, stdout, stderr) = compile_and_run(
        "list_eq_basic",
        r#"
query Main() -> Int {
    let empty_a: [Int] = []
    let empty_b: [Int] = []
    let a = [1, 2, 3]
    let b = [1, 2, 3]
    let c = [1, 2, 4]
    let d = [1, 2]
    let mut n = 0
    if empty_a == empty_b { n = n + 1 }
    if a == b { n = n + 1 }
    if a != c { n = n + 1 }
    if a != d { n = n + 1 }
    if a != empty_a { n = n + 1 }
    return n
}
"#,
    );
    assert!(ok, "basic list eq failed: {stderr}");
    assert_eq!(stdout, "5");
}

#[test]
fn native_list_eq_strings_nested_and_structs() {
    let (ok, stdout, stderr) = compile_and_run(
        "list_eq_rich",
        r#"
struct Point {
    x: Int
    y: Int
}

enum Flag { On, Off }

query Main() -> Int {
    let s1 = ["a", "b"]
    let s2 = ["a", "b"]
    let s3 = ["a", "c"]
    let n1 = [[1, 2], [3]]
    let n2 = [[1, 2], [3]]
    let n3 = [[1, 2], [4]]
    let p1 = [Point { x: 1, y: 2 }, Point { x: 3, y: 4 }]
    let p2 = [Point { x: 1, y: 2 }, Point { x: 3, y: 4 }]
    let p3 = [Point { x: 1, y: 2 }, Point { x: 9, y: 4 }]
    let e1 = [Flag::On, Flag::Off]
    let e2 = [Flag::On, Flag::Off]
    let e3 = [Flag::Off, Flag::Off]
    let o1: [Int?] = [1, None, 3]
    let o2: [Int?] = [1, None, 3]
    let o3: [Int?] = [1, 2, 3]
    let f1 = [1.5, 2.5]
    let f2 = [1.5, 2.5]
    let b1 = [true, false]
    let b2 = [true, false]
    let c1 = ['x', 'y']
    let c2 = ['x', 'y']
    let mut n = 0
    if s1 == s2 { n = n + 1 }
    if s1 != s3 { n = n + 1 }
    if n1 == n2 { n = n + 1 }
    if n1 != n3 { n = n + 1 }
    if p1 == p2 { n = n + 1 }
    if p1 != p3 { n = n + 1 }
    if e1 == e2 { n = n + 1 }
    if e1 != e3 { n = n + 1 }
    if o1 == o2 { n = n + 1 }
    if o1 != o3 { n = n + 1 }
    if f1 == f2 { n = n + 1 }
    if b1 == b2 { n = n + 1 }
    if c1 == c2 { n = n + 1 }
    return n
}
"#,
    );
    assert!(ok, "rich list eq failed: {stderr}");
    assert_eq!(stdout, "13");
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn compile_llvm_without_main(src: &Path, ll_path: &Path) {
    let output = Command::new(grapheme_bin())
        .arg("build")
        .arg(src)
        .arg("--emit=llvm")
        .arg("--entry")
        .arg("none")
        .arg("--out")
        .arg(ll_path)
        .output()
        .expect("run grapheme build --emit=llvm --entry none");
    assert!(
        output.status.success(),
        "llvm build failed for {}:\nstdout:\n{}\nstderr:\n{}",
        src.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_with_arc_telemetry(tag: &str, src: &str) -> (bool, String, String) {
    let dir = tmp_dir(tag);
    let src_path = write_src(&dir, "main.gr", src);
    let ll_path = dir.join("main.ll");
    compile_llvm_without_main(&src_path, &ll_path);
    let ir = std::fs::read_to_string(&ll_path).expect("read llvm ir");
    let exported = ir.replace(
        "define internal i64 @gr_fn_Main()",
        "define i64 @gr_fn_Main()",
    );
    assert!(
        exported.contains("define i64 @gr_fn_Main()"),
        "expected exported gr_fn_Main in LLVM IR"
    );
    std::fs::write(&ll_path, exported).expect("rewrite llvm ir");
    let harness_path = dir.join("harness.c");
    std::fs::write(
        &harness_path,
        r#"
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>

extern int64_t gr_fn_Main(void);
extern int64_t gr_rt_live_allocs(void);
extern bool gr_rt_err_pending(void);

int main(void) {
    int64_t value = gr_fn_Main();
    if (gr_rt_err_pending()) {
        fprintf(stderr, "pending error after Main\n");
        return 2;
    }
    printf("%lld\n", (long long)value);
    printf("live=%lld\n", (long long)gr_rt_live_allocs());
    return 0;
}
"#,
    )
    .expect("write telemetry harness");
    let bin_path = dir.join("main_bin");
    let rt_c = repo_root().join("runtime/grapheme_llvm_rt.c");
    let clang = Command::new("clang")
        .arg("-O2")
        .arg("-Wno-override-module")
        .arg(&ll_path)
        .arg(&rt_c)
        .arg(&harness_path)
        .arg("-o")
        .arg(&bin_path)
        .output()
        .expect("clang telemetry binary");
    assert!(
        clang.status.success(),
        "clang failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&clang.stdout),
        String::from_utf8_lossy(&clang.stderr)
    );
    let result = run_native(&bin_path);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

#[test]
fn native_payload_enum_eq_and_neq() {
    let (ok, stdout, stderr) = compile_and_run(
        "payload_enum_eq",
        r#"
enum Shape {
    Point,
    Circle(Int),
    Label(String),
    Rect { w: Int, h: Int }
}

enum Wrap {
    Empty,
    Inner(Shape)
}

query Main() -> Int {
    let a = Shape::Circle(3)
    let b = Shape::Circle(3)
    let c = Shape::Circle(4)
    let d = Shape::Point
    let e = Shape::Label("hi")
    let f = Shape::Label("hi")
    let g = Shape::Label("bye")
    let r1 = Shape::Rect { w: 1, h: 2 }
    let r2 = Shape::Rect { w: 1, h: 2 }
    let r3 = Shape::Rect { w: 9, h: 2 }
    let w1 = Wrap::Inner(Shape::Circle(3))
    let w2 = Wrap::Inner(Shape::Circle(3))
    let w3 = Wrap::Inner(Shape::Circle(8))
    let xs = [Shape::Circle(1), Shape::Label("a")]
    let ys = [Shape::Circle(1), Shape::Label("a")]
    let zs = [Shape::Circle(1), Shape::Label("b")]
    let mut n = 0
    if a == b { n = n + 1 }
    if a != c { n = n + 1 }
    if a != d { n = n + 1 }
    if e == f { n = n + 1 }
    if e != g { n = n + 1 }
    if r1 == r2 { n = n + 1 }
    if r1 != r3 { n = n + 1 }
    if w1 == w2 { n = n + 1 }
    if w1 != w3 { n = n + 1 }
    if xs == ys { n = n + 1 }
    if xs != zs { n = n + 1 }
    return n
}
"#,
    );
    assert!(ok, "payload enum eq failed: {stderr}");
    assert_eq!(stdout, "11");
}

#[test]
fn native_throws_arc_strings_caught_in_loop_without_leak() {
    let (ok, stdout, stderr) = run_with_arc_telemetry(
        "throws_arc_loop",
        r#"
error E { code: Int }

query Boom(i: Int) throws E -> Int {
    fail E { code: i, message: "boom-" + i.to_string() }
}

query CatchBind(i: Int) -> Int {
    return match Boom(i: i) {
        E(e) => e.code + e.message.len(),
        _ => 0
    }
}

query CatchWild(i: Int) -> Int {
    return match Boom(i: i) {
        _ => 1
    }
}

query Main() -> Int {
    let mut i = 0
    let mut n = 0
    while i < 32 {
        n = n + CatchBind(i: i) + CatchWild(i: i)
        i = i + 1
    }
    return n
}
"#,
    );
    assert!(ok, "ARC catch loop failed: {stderr}");
    let mut lines = stdout.lines();
    let value = lines.next().unwrap_or("");
    let live = lines.next().unwrap_or("");
    // CatchBind: code i plus len("boom-" + i). i in 0..32 => extra 1-digit 0-9 and 2-digit 10-31.
    // CatchWild always adds 1. Sum i=0..31 of i = 496; message lens: 10*6 + 22*7 = 60+154 = 214; wild 32.
    // Total 496+214+32 = 742.
    assert_eq!(value, "742");
    assert_eq!(live, "live=0", "caught ARC error payloads leaked: {stdout}");
}

#[test]
fn native_recursive_payload_enum_eq_and_neq() {
    let (ok, stdout, stderr) = run_with_arc_telemetry(
        "recursive_enum_eq",
        r#"
enum Expr {
    Num(Int),
    Name(String),
    Add(Expr, Expr)
}

query Main() -> Int {
    let a = Expr::Add(Expr::Num(1), Expr::Num(2))
    let b = Expr::Add(Expr::Num(1), Expr::Num(2))
    let c = Expr::Add(Expr::Num(1), Expr::Num(3))
    let d = Expr::Num(1)
    let e = Expr::Add(Expr::Add(Expr::Num(1), Expr::Num(2)), Expr::Num(3))
    let f = Expr::Add(Expr::Add(Expr::Num(1), Expr::Num(2)), Expr::Num(3))
    let g = Expr::Add(Expr::Add(Expr::Num(1), Expr::Num(2)), Expr::Num(4))
    let h = Expr::Name("x")
    let i = Expr::Name("x")
    let j = Expr::Name("y")
    let k = Expr::Add(Expr::Name("x"), Expr::Num(1))
    let l = Expr::Add(Expr::Name("x"), Expr::Num(1))
    let m = Expr::Add(Expr::Name("z"), Expr::Num(1))
    let mut n = 0
    if a == b { n = n + 1 }
    if a != c { n = n + 1 }
    if a != d { n = n + 1 }
    if e == f { n = n + 1 }
    if e != g { n = n + 1 }
    if h == i { n = n + 1 }
    if h != j { n = n + 1 }
    if k == l { n = n + 1 }
    if k != m { n = n + 1 }
    return n
}
"#,
    );
    assert!(ok, "recursive payload enum eq failed: {stderr}");
    let mut lines = stdout.lines();
    let value = lines.next().unwrap_or("");
    let live = lines.next().unwrap_or("");
    assert_eq!(value, "9");
    assert_eq!(
        live, "live=0",
        "recursive enum ARC payloads leaked: {stdout}"
    );
}

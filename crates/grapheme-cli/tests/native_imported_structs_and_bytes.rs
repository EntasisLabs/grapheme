//! Native LLVM regressions: imported struct identity and Bytes / [u8] / sized ints.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn grapheme_bin() -> &'static str {
    env!("CARGO_BIN_EXE_grapheme")
}

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("grapheme_native_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create tmp dir");
    dir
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

fn run_native(bin: &Path) -> String {
    let output = Command::new(bin).output().expect("run native binary");
    assert!(
        output.status.success(),
        "native binary failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn native_llvm_resolves_imported_struct_without_explicit_type_import() {
    let dir = tmp_dir("imported_struct");
    fs::write(
        dir.join("ir.gr"),
        r#"
struct Program {
    entry: String
}

query NewProgram(entry: String) -> Program {
    return Program { entry: entry }
}
"#,
    )
    .unwrap();
    let main = dir.join("main.gr");
    fs::write(
        &main,
        r#"
import { NewProgram } from "./ir.gr"

query UseProgram(prog: Program) -> String {
    return prog.entry
}

query Main() -> String {
    return UseProgram(prog: NewProgram(entry: "start"))
}
"#,
    )
    .unwrap();

    let bin = dir.join("imported_struct_bin");
    build_native(&main, &bin);
    assert_eq!(run_native(&bin), "start");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn native_llvm_exposes_bytes_u8_and_u32() {
    let dir = tmp_dir("bytes_u8");
    let main = dir.join("main.gr");
    fs::write(
        &main,
        r#"
query Main() -> Int {
    let mut buf: [u8] = []
    buf = buf.push(0x48u8)
    buf = buf.push(0x69u8)
    let image: Bytes = bytes.from_list(xs: [72, 105]) ?? bytes.empty()
    let text = image.to_utf8() ?? ""
    let n: u32 = (buf.len() as u32) + (image.len() as u32)
    let b0 = buf.get(0) ?? 0u8
    if text == "Hi" && b0 == 0x48u8 && n == 4u32 {
        return image.get(1) ?? 0
    }
    return 0
}
"#,
    )
    .unwrap();

    let bin = dir.join("bytes_u8_bin");
    build_native(&main, &bin);
    assert_eq!(run_native(&bin), "105");
    let _ = fs::remove_dir_all(&dir);
}

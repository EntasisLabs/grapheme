use std::process::Command;

#[test]
fn grapheme_cli_build_emit_llvm_and_native_executes_unboxed_binary() {
    let bin = env!("CARGO_BIN_EXE_grapheme");
    let tmp_dir = std::env::temp_dir().join(format!("grapheme_cli_llvm_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

    let src_path = tmp_dir.join("rgb.gr");
    std::fs::write(
        &src_path,
        r#"
struct Rgb {
    r: u8
    g: u8
    b: u8
}

query Main() -> u32 {
    let c = Rgb { r: 0x12u8, g: 0x34u8, b: 0x56u8 }
    return ((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32)
}
"#,
    )
    .expect("write rgb.gr");

    // 1. `grapheme build --emit=llvm`
    let ll_path = tmp_dir.join("rgb.ll");
    let build_ll = Command::new(bin)
        .arg("build")
        .arg(&src_path)
        .arg("--emit=llvm")
        .arg("--out")
        .arg(&ll_path)
        .output()
        .expect("run grapheme build --emit=llvm");
    assert!(
        build_ll.status.success(),
        "grapheme build --emit=llvm failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_ll.stdout),
        String::from_utf8_lossy(&build_ll.stderr)
    );
    let ir = std::fs::read_to_string(&ll_path).expect("read rgb.ll");
    assert!(ir.contains("%struct.Rgb = type { i8, i8, i8 }"));
    assert!(ir.contains("@gr_fn_Main("));
    assert!(!ir.contains("GrVal"));

    // 2. `grapheme build --emit=native` -> execute native binary
    let native_path = tmp_dir.join("rgb_bin");
    let build_native = Command::new(bin)
        .arg("build")
        .arg(&src_path)
        .arg("--emit=native")
        .arg("-o")
        .arg(&native_path)
        .output()
        .expect("run grapheme build --emit=native");
    assert!(
        build_native.status.success(),
        "grapheme build --emit=native failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_native.stdout),
        String::from_utf8_lossy(&build_native.stderr)
    );
    let run_native = Command::new(&native_path)
        .output()
        .expect("run built native binary");
    assert!(
        run_native.status.success(),
        "native binary failed: {}",
        String::from_utf8_lossy(&run_native.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_native.stdout).trim(),
        (0x123456u32).to_string()
    );

    // 3. `grapheme compile --emit=llvm` prints IR to stdout
    let compile_ll = Command::new(bin)
        .arg("compile")
        .arg(&src_path)
        .arg("--emit=llvm")
        .output()
        .expect("run grapheme compile --emit=llvm");
    assert!(
        compile_ll.status.success(),
        "grapheme compile --emit=llvm failed:\nstderr:\n{}",
        String::from_utf8_lossy(&compile_ll.stderr)
    );
    let stdout_ir = String::from_utf8_lossy(&compile_ll.stdout);
    assert_eq!(stdout_ir, ir);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

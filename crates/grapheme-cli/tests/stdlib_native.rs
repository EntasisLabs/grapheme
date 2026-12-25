//! RFC-0019 Stage 1: native LLVM emit can load `std::strings`.

use std::process::Command;

#[test]
fn grapheme_cli_native_emit_compiles_std_strings_import() {
    let bin = env!("CARGO_BIN_EXE_grapheme");
    let tmp_dir =
        std::env::temp_dir().join(format!("grapheme_cli_std_strings_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");

    let src_path = tmp_dir.join("main.gr");
    std::fs::write(
        &src_path,
        r#"
import { StartsWith, Contains } from "std::strings"

query Main() -> Bool {
    return StartsWith(s: "grapheme", prefix: "graph") && Contains(s: "stdlib", needle: "lib")
}
"#,
    )
    .expect("write main.gr");

    let ll_path = tmp_dir.join("main.ll");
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
        "grapheme build --emit=llvm with std::strings failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_ll.stdout),
        String::from_utf8_lossy(&build_ll.stderr)
    );
    let ir = std::fs::read_to_string(&ll_path).expect("read main.ll");
    assert!(ir.contains("@gr_fn_Main(") || ir.contains("Main"));

    let native_path = tmp_dir.join("main_bin");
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
        "grapheme build --emit=native with std::strings failed:\nstdout:\n{}\nstderr:\n{}",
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
    let stdout = String::from_utf8_lossy(&run_native.stdout);
    assert!(
        stdout.contains("true") || stdout.trim() == "1",
        "unexpected native stdout: {stdout}"
    );

    let ns_path = tmp_dir.join("ns.gr");
    std::fs::write(
        &ns_path,
        r#"
import strings from "std::strings"

query Main() -> Bool {
    return strings.StartsWith(s: "grapheme", prefix: "graph")
        && strings::Contains(s: "stdlib", needle: "lib")
}
"#,
    )
    .expect("write ns.gr");
    let ns_ll = tmp_dir.join("ns.ll");
    let build_ns = Command::new(bin)
        .arg("build")
        .arg(&ns_path)
        .arg("--emit=llvm")
        .arg("--out")
        .arg(&ns_ll)
        .output()
        .expect("run namespace grapheme build --emit=llvm");
    assert!(
        build_ns.status.success(),
        "namespace std::strings LLVM emit failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build_ns.stdout),
        String::from_utf8_lossy(&build_ns.stderr)
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn grapheme_cli_compile_rejects_unknown_std_module() {
    let bin = env!("CARGO_BIN_EXE_grapheme");
    let tmp_dir =
        std::env::temp_dir().join(format!("grapheme_cli_std_unknown_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");
    let src_path = tmp_dir.join("main.gr");
    std::fs::write(
        &src_path,
        "import { X } from \"std::lists\"\nquery Main() -> Int { return 1 }\n",
    )
    .expect("write main.gr");

    let compile = Command::new(bin)
        .arg("compile")
        .arg(&src_path)
        .arg("--emit")
        .arg("mir")
        .output()
        .expect("run grapheme compile");
    assert!(
        !compile.status.success(),
        "unknown std:: module should fail compile"
    );
    let stderr = String::from_utf8_lossy(&compile.stderr);
    let stdout = String::from_utf8_lossy(&compile.stdout);
    let combined = format!("{stdout}{stderr}");
    assert!(
        combined.contains("unknown stdlib module 'std::lists'"),
        "unexpected output: {combined}"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

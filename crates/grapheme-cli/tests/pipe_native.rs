use std::process::Command;

use grapheme_compiler::compile;
use grapheme_sdk::GraphemeEngine;
use serde_json::json;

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

    let compilation = compile(source).expect("pipe chain should compile");
    let engine = GraphemeEngine::builder().build();
    let vm = engine
        .eval_statement_op(&compilation, "Main", &json!({}))
        .expect("VM should evaluate pipe chain");
    assert_eq!(vm, json!(7));

    let bin = env!("CARGO_BIN_EXE_grapheme");
    let tmp_dir = std::env::temp_dir().join(format!("grapheme_pipe_native_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");
    let src_path = tmp_dir.join("pipe.gr");
    std::fs::write(&src_path, source).expect("write pipe.gr");
    let native_path = tmp_dir.join("pipe_bin");
    let build = Command::new(bin)
        .arg("build")
        .arg(&src_path)
        .arg("--emit=native")
        .arg("-o")
        .arg(&native_path)
        .output()
        .expect("build native pipe binary");
    assert!(
        build.status.success(),
        "native build failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new(&native_path)
        .output()
        .expect("run native pipe binary");
    assert!(
        run.status.success(),
        "native pipe binary failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "7");
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn imported_pipe_builder_chain_runs_on_vm_and_native_llvm() {
    let tmp_dir = std::env::temp_dir().join(format!(
        "grapheme_pipe_import_native_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");
    std::fs::write(
        tmp_dir.join("build.gr"),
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
    let src_path = tmp_dir.join("main.gr");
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

    let bin = env!("CARGO_BIN_EXE_grapheme");
    let run_vm = Command::new(bin)
        .arg("run")
        .arg(&src_path)
        .output()
        .expect("run imported pipe program");
    assert!(
        run_vm.status.success(),
        "VM imported pipe run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&run_vm.stdout),
        String::from_utf8_lossy(&run_vm.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run_vm.stdout).trim(), "6");

    let native_path = tmp_dir.join("pipe_import_bin");
    let build = Command::new(bin)
        .arg("build")
        .arg(&src_path)
        .arg("--emit=native")
        .arg("-o")
        .arg(&native_path)
        .output()
        .expect("build native imported pipe binary");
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
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

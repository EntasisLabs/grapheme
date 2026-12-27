use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value as JsonValue;

fn grapheme_bin() -> &'static str {
    env!("CARGO_BIN_EXE_grapheme")
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn isa_dir() -> PathBuf {
    repo_root().join("capabilities/isa")
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "grapheme_isa_{label}_{}_{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn copy_dir_filtered(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create dest dir");
    for entry in fs::read_dir(src).expect("read isa dir") {
        let entry = entry.expect("isa dir entry");
        let path = entry.path();
        let dest = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_filtered(&path, &dest);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("gr") {
            fs::copy(&path, &dest).expect("copy isa runtime");
        }
    }
}

fn copy_isa_runtime(dir: &Path) {
    copy_dir_filtered(&isa_dir(), dir);
}

fn compile_ext_ir(source: &Path) -> JsonValue {
    let output = Command::new(grapheme_bin())
        .args([
            "compile",
            source.to_str().unwrap(),
            "--syntax",
            isa_dir().join("syntax.gr").to_str().unwrap(),
            "--emit",
            "ext-ir",
            "--json",
        ])
        .output()
        .expect("run grapheme compile --emit ext-ir");
    assert!(
        output.status.success(),
        "compile ext-ir failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("ext-ir json")
}

fn escape_gr_string(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn build_native(src: &Path, out: &Path) {
    let output = Command::new(grapheme_bin())
        .args([
            "build",
            src.to_str().unwrap(),
            "--emit=native",
            "-o",
            out.to_str().unwrap(),
        ])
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

fn emit_elf_hex(dir: &Path, ir: &JsonValue, query: &str) -> Vec<u8> {
    let driver = dir.join(format!("{query}_driver.gr"));
    fs::write(
        &driver,
        format!(
            r#"
import {{ Parse, JsonValue }} from "std::json"
import {{ {query} }} from "./encode.gr"

query Main() -> String {{
    let parsed = Parse(text: "{ir}")
    if !parsed.ok {{
        return "parse:" + parsed.error
    }}
    return {query}(ir: parsed.value)
}}
"#,
            ir = escape_gr_string(&ir.to_string()),
            query = query,
        ),
    )
    .unwrap();

    let bin = dir.join(format!("{query}_bin"));
    build_native(&driver, &bin);
    let hex = run_native(&bin);
    assert!(
        !hex.starts_with("parse:"),
        "encoder driver failed to parse IR: {hex}"
    );
    decode_hex(&hex)
}

fn assert_elf64_header(elf: &[u8]) {
    assert!(elf.len() > 120, "ELF image too small: {}", elf.len());
    assert_eq!(&elf[0..4], b"\x7fELF", "ELF magic");
    assert_eq!(elf[4], 2, "ELFCLASS64");
    assert_eq!(elf[5], 1, "ELFDATA2LSB");
    assert_eq!(u16::from_le_bytes([elf[16], elf[17]]), 2, "ET_EXEC");
    assert_eq!(u16::from_le_bytes([elf[18], elf[19]]), 62, "EM_X86_64");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn execute_elf(dir: &Path, name: &str, elf: &[u8]) -> std::process::Output {
    use std::os::unix::fs::PermissionsExt;
    let elf_path = dir.join(name);
    fs::write(&elf_path, elf).expect("write elf");
    let mut perms = fs::metadata(&elf_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&elf_path, perms).unwrap();
    Command::new(&elf_path).output().expect("execute elf")
}

fn decode_hex(hex: &str) -> Vec<u8> {
    assert!(
        hex.len().is_multiple_of(2),
        "hex length must be even, got {}",
        hex.len()
    );
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex byte"))
        .collect()
}

fn write_target_variant(dir: &Path, name: &str, mutate: impl FnOnce(String) -> String) -> PathBuf {
    let src = fs::read_to_string(isa_dir().join("targets/x86_64.gr")).expect("read x86_64.gr");
    let path = dir.join(name);
    fs::write(&path, mutate(src)).expect("write variant");
    path
}

#[test]
fn isa_syntax_and_x86_64_target_emit_ext_ir() {
    let dir = temp_dir("ext_ir");
    let target = dir.join("x86_64.gr");
    fs::copy(isa_dir().join("targets/x86_64.gr"), &target).unwrap();

    let doc = compile_ext_ir(&target);
    assert_eq!(doc["$ir"], "grapheme-ext/1");
    assert_eq!(doc["extensions"][0]["keyword"], "isa");
    assert_eq!(doc["extensions"][0]["name"], "x86_64");
    assert_eq!(doc["extensions"][0]["verify"], "check_isa");
    let items = doc["extensions"][0]["items"].as_array().expect("items");
    assert!(items.iter().any(|item| item["name"] == "arch"));
    assert!(items.iter().any(|item| item["clause"] == "regs"));
    assert!(items.iter().any(|item| item["clause"] == "inst"));
    assert!(items.iter().any(|item| item["clause"] == "abi"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn check_isa_accepts_x86_64_and_rejects_malformed_definitions() {
    let dir = temp_dir("check");
    copy_isa_runtime(&dir);

    let valid_src = dir.join("x86_64.gr");
    fs::copy(isa_dir().join("targets/x86_64.gr"), &valid_src).unwrap();
    let valid_ir = compile_ext_ir(&valid_src);

    let dup_src = write_target_variant(&dir, "dup.gr", |src| src.replace("rcx => 1", "rcx => 0"));
    let dup_ir = compile_ext_ir(&dup_src);

    let bound_src = write_target_variant(&dir, "bound.gr", |src| {
        src.replace("r15 => 15", "r15 => 16")
    });
    let bound_ir = compile_ext_ir(&bound_src);

    let enc_src = write_target_variant(&dir, "enc.gr", |src| {
        src.replace("encoding: \"c3\"", "encoding: \"\"")
    });
    let enc_ir = compile_ext_ir(&enc_src);

    let tok_src = write_target_variant(&dir, "tok.gr", |src| {
        src.replace("encoding: \"c3\"", "encoding: \"not-a-token\"")
    });
    let tok_ir = compile_ext_ir(&tok_src);

    let abi_src = write_target_variant(&dir, "abi.gr", |src| {
        src.replace("role nr   : rax", "role nr   : raxx")
    });
    let abi_ir = compile_ext_ir(&abi_src);

    let endian_src = write_target_variant(&dir, "endian.gr", |src| {
        src.replace("endian: little", "endian: big")
    });
    let endian_ir = compile_ext_ir(&endian_src);

    let driver = dir.join("check_driver.gr");
    fs::write(
        &driver,
        format!(
            r#"
import {{ Parse, JsonValue }} from "std::json"
import {{ check_isa, IsaDiagnosticText }} from "./entry.gr"

query CheckText(text: String) -> String {{
    let parsed = Parse(text: text)
    if !parsed.ok {{
        return "parse:" + parsed.error
    }}
    return IsaDiagnosticText(output: check_isa(input: parsed.value))
}}

query Main() -> String {{
    let valid = CheckText(text: "{valid}")
    let dup = CheckText(text: "{dup}")
    let bound = CheckText(text: "{bound}")
    let enc = CheckText(text: "{enc}")
    let tok = CheckText(text: "{tok}")
    let abi = CheckText(text: "{abi}")
    let endian = CheckText(text: "{endian}")
    return "valid=" + valid + "\ndup=" + dup + "bound=" + bound + "enc=" + enc + "tok=" + tok + "abi=" + abi + "endian=" + endian
}}
"#,
            valid = escape_gr_string(&valid_ir.to_string()),
            dup = escape_gr_string(&dup_ir.to_string()),
            bound = escape_gr_string(&bound_ir.to_string()),
            enc = escape_gr_string(&enc_ir.to_string()),
            tok = escape_gr_string(&tok_ir.to_string()),
            abi = escape_gr_string(&abi_ir.to_string()),
            endian = escape_gr_string(&endian_ir.to_string()),
        ),
    )
    .unwrap();

    let bin = dir.join("check_bin");
    build_native(&driver, &bin);
    let stdout = run_native(&bin);

    assert!(
        stdout.contains("valid=ok"),
        "valid x86_64 isa should pass check_isa, got:\n{stdout}"
    );
    assert!(
        stdout.contains("[ISA004]") && stdout.contains("duplicate register number"),
        "duplicate register numbers must fail check_isa, got:\n{stdout}"
    );
    assert!(
        stdout.contains("[ISA005]") && stdout.contains("out of bounds"),
        "out-of-bounds register must fail check_isa, got:\n{stdout}"
    );
    assert!(
        stdout.contains("[ISA006]") && stdout.contains("empty encoding"),
        "empty encoding must fail check_isa, got:\n{stdout}"
    );
    assert!(
        stdout.contains("[ISA012]") && stdout.contains("unknown encoding token"),
        "unknown encoding tokens must fail check_isa, got:\n{stdout}"
    );
    assert!(
        stdout.contains("[ISA008]") && stdout.contains("unknown register"),
        "abi unknown register must fail check_isa, got:\n{stdout}"
    );
    assert!(
        stdout.contains("[ISA011]") && stdout.contains("little endian"),
        "x86_64 big-endian must fail check_isa, got:\n{stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn encode_x86_64_hello_elf64_and_maybe_execute() {
    let dir = temp_dir("elf");
    copy_isa_runtime(&dir);
    let target = dir.join("x86_64.gr");
    fs::copy(isa_dir().join("targets/x86_64.gr"), &target).unwrap();
    let ir = compile_ext_ir(&target);

    let elf = emit_elf_hex(&dir, &ir, "EmitHelloElfHex");
    assert_elf64_header(&elf);

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let output = execute_elf(&dir, "hello.elf", &elf);
        assert_eq!(
            output.status.code(),
            Some(42),
            "expected exit 42, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "hello from grapheme isa\n"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn encode_x86_64_sum_loop_elf64_and_maybe_execute() {
    let dir = temp_dir("sum");
    copy_isa_runtime(&dir);
    let target = dir.join("x86_64.gr");
    fs::copy(isa_dir().join("targets/x86_64.gr"), &target).unwrap();
    let ir = compile_ext_ir(&target);

    let elf = emit_elf_hex(&dir, &ir, "EmitSumElfHex");
    assert_elf64_header(&elf);

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let output = execute_elf(&dir, "sum.elf", &elf);
        assert_eq!(
            output.status.code(),
            Some(55),
            "sum 1..10 should exit 55, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn encode_x86_64_call_mem_elf64_and_maybe_execute() {
    let dir = temp_dir("call");
    copy_isa_runtime(&dir);
    let target = dir.join("x86_64.gr");
    fs::copy(isa_dir().join("targets/x86_64.gr"), &target).unwrap();
    let ir = compile_ext_ir(&target);

    let elf = emit_elf_hex(&dir, &ir, "EmitCallElfHex");
    assert_elf64_header(&elf);

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let output = execute_elf(&dir, "call.elf", &elf);
        assert_eq!(
            output.status.code(),
            Some(42),
            "call/ret + load/store should exit 42, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "call-ok\n");
    }

    let _ = fs::remove_dir_all(&dir);
}

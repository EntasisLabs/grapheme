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

fn assert_elf64_header(elf: &[u8], machine: u16) {
    assert!(elf.len() > 120, "ELF image too small: {}", elf.len());
    assert_eq!(&elf[0..4], b"\x7fELF", "ELF magic");
    assert_eq!(elf[4], 2, "ELFCLASS64");
    assert_eq!(elf[5], 1, "ELFDATA2LSB");
    assert_eq!(u16::from_le_bytes([elf[16], elf[17]]), 2, "ET_EXEC");
    assert_eq!(
        u16::from_le_bytes([elf[18], elf[19]]),
        machine,
        "e_machine"
    );
}

#[cfg(target_os = "linux")]
fn write_executable(dir: &Path, name: &str, elf: &[u8]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let elf_path = dir.join(name);
    fs::write(&elf_path, elf).expect("write elf");
    let mut perms = fs::metadata(&elf_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&elf_path, perms).unwrap();
    elf_path
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn execute_elf(dir: &Path, name: &str, elf: &[u8]) -> std::process::Output {
    let elf_path = write_executable(dir, name, elf);
    Command::new(&elf_path).output().expect("execute elf")
}

fn qemu_aarch64() -> Option<PathBuf> {
    for cand in ["qemu-aarch64", "qemu-aarch64-static"] {
        if Command::new(cand)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return Some(PathBuf::from(cand));
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn execute_aarch64_elf(dir: &Path, name: &str, elf: &[u8]) -> Option<std::process::Output> {
    let elf_path = write_executable(dir, name, elf);
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        return Some(Command::new(&elf_path).output().expect("execute aarch64 elf"));
    }
    #[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
    {
        let qemu = qemu_aarch64()?;
        Some(
            Command::new(qemu)
                .arg(&elf_path)
                .output()
                .expect("qemu-aarch64 execute elf"),
        )
    }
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
    write_named_target_variant(dir, "targets/x86_64.gr", name, mutate)
}

fn write_named_target_variant(
    dir: &Path,
    target: &str,
    name: &str,
    mutate: impl FnOnce(String) -> String,
) -> PathBuf {
    let src = fs::read_to_string(isa_dir().join(target)).expect("read isa target");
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
    assert_elf64_header(&elf, 62);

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
    assert_elf64_header(&elf, 62);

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
    assert_elf64_header(&elf, 62);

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

#[test]
fn isa_syntax_and_aarch64_target_emit_ext_ir() {
    let dir = temp_dir("a64_ext_ir");
    let target = dir.join("target_aarch64.gr");
    fs::copy(isa_dir().join("targets/aarch64.gr"), &target).unwrap();

    let doc = compile_ext_ir(&target);
    assert_eq!(doc["$ir"], "grapheme-ext/1");
    assert_eq!(doc["extensions"][0]["keyword"], "isa");
    assert_eq!(doc["extensions"][0]["name"], "aarch64");
    assert_eq!(doc["extensions"][0]["verify"], "check_isa");
    let items = doc["extensions"][0]["items"].as_array().expect("items");
    assert!(items.iter().any(|item| item["name"] == "arch"));
    assert!(items.iter().any(|item| item["clause"] == "regs"));
    assert!(items.iter().any(|item| item["clause"] == "inst"));
    assert!(items.iter().any(|item| item["clause"] == "abi"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn check_isa_accepts_aarch64_and_rejects_malformed_definitions() {
    let dir = temp_dir("a64_check");
    copy_isa_runtime(&dir);

    let valid_src = dir.join("target_aarch64.gr");
    fs::copy(isa_dir().join("targets/aarch64.gr"), &valid_src).unwrap();
    let valid_ir = compile_ext_ir(&valid_src);

    let dup_src = write_named_target_variant(&dir, "targets/aarch64.gr", "dup.gr", |src| {
        src.replace("x1  => 1", "x1  => 0")
    });
    let dup_ir = compile_ext_ir(&dup_src);

    let bound_src = write_named_target_variant(&dir, "targets/aarch64.gr", "bound.gr", |src| {
        src.replace("x30 => 30", "x30 => 32")
    });
    let bound_ir = compile_ext_ir(&bound_src);

    let enc_src = write_named_target_variant(&dir, "targets/aarch64.gr", "enc.gr", |src| {
        src.replace(
            "encoding: \"1101011 0 0 10 11111 000000 11110 00000\"",
            "encoding: \"\"",
        )
    });
    let enc_ir = compile_ext_ir(&enc_src);

    let tok_src = write_named_target_variant(&dir, "targets/aarch64.gr", "tok.gr", |src| {
        src.replace(
            "encoding: \"1101011 0 0 10 11111 000000 11110 00000\"",
            "encoding: \"not-a-token\"",
        )
    });
    let tok_ir = compile_ext_ir(&tok_src);

    let abi_src = write_named_target_variant(&dir, "targets/aarch64.gr", "abi.gr", |src| {
        src.replace("role nr   : x8", "role nr   : x99")
    });
    let abi_ir = compile_ext_ir(&abi_src);

    let conv_src = write_named_target_variant(&dir, "targets/aarch64.gr", "conv.gr", |src| {
        src.replace("convention aapcs64", "convention sysv")
    });
    let conv_ir = compile_ext_ir(&conv_src);

    let endian_src = write_named_target_variant(&dir, "targets/aarch64.gr", "endian.gr", |src| {
        src.replace("endian: little", "endian: big")
    });
    let endian_ir = compile_ext_ir(&endian_src);

    let opcode_src = write_named_target_variant(&dir, "targets/aarch64.gr", "opcode.gr", |src| {
        src.replace("opcode: 3596551104", "opcode: 3596551105")
    });
    let opcode_ir = compile_ext_ir(&opcode_src);

    let sp_src = write_named_target_variant(&dir, "targets/aarch64.gr", "sp.gr", |src| {
        src.replace("sp  => 31", "sp  => 30")
    });
    let sp_ir = compile_ext_ir(&sp_src);

    let zr_src = write_named_target_variant(&dir, "targets/aarch64.gr", "zr.gr", |src| {
        src.replace("x0  => 0", "x0  => 31")
    });
    let zr_ir = compile_ext_ir(&zr_src);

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
    let conv = CheckText(text: "{conv}")
    let endian = CheckText(text: "{endian}")
    let opcode = CheckText(text: "{opcode}")
    let sp = CheckText(text: "{sp}")
    let zr = CheckText(text: "{zr}")
    return "valid=" + valid + "\ndup=" + dup + "bound=" + bound + "enc=" + enc + "tok=" + tok + "abi=" + abi + "conv=" + conv + "endian=" + endian + "opcode=" + opcode + "sp=" + sp + "zr=" + zr
}}
"#,
            valid = escape_gr_string(&valid_ir.to_string()),
            dup = escape_gr_string(&dup_ir.to_string()),
            bound = escape_gr_string(&bound_ir.to_string()),
            enc = escape_gr_string(&enc_ir.to_string()),
            tok = escape_gr_string(&tok_ir.to_string()),
            abi = escape_gr_string(&abi_ir.to_string()),
            conv = escape_gr_string(&conv_ir.to_string()),
            endian = escape_gr_string(&endian_ir.to_string()),
            opcode = escape_gr_string(&opcode_ir.to_string()),
            sp = escape_gr_string(&sp_ir.to_string()),
            zr = escape_gr_string(&zr_ir.to_string()),
        ),
    )
    .unwrap();

    let bin = dir.join("check_bin");
    build_native(&driver, &bin);
    let stdout = run_native(&bin);

    assert!(
        stdout.contains("valid=ok"),
        "valid aarch64 isa should pass check_isa, got:\n{stdout}"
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
        stdout.contains("[ISA008]") && stdout.contains("invalid convention"),
        "sysv convention on aarch64 must fail check_isa, got:\n{stdout}"
    );
    assert!(
        stdout.contains("[ISA011]") && stdout.contains("little endian"),
        "aarch64 big-endian must fail check_isa, got:\n{stdout}"
    );
    assert!(
        stdout.contains("[ISA015]") && stdout.contains("does not match encoding"),
        "aarch64 opcode/encoding mismatch must fail check_isa, got:\n{stdout}"
    );
    assert!(
        stdout.contains("sp=") && stdout.contains("must be numbered 31"),
        "aarch64 sp must be register 31, got:\n{stdout}"
    );
    assert!(
        stdout.contains("zr=") && stdout.contains("reserved for sp and xzr"),
        "aarch64 register 31 must be reserved for sp/xzr, got:\n{stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}

fn text_prefix(elf: &[u8], nbytes: usize) -> &[u8] {
    &elf[120..120 + nbytes]
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn encode_aarch64_hello_elf64_and_maybe_execute() {
    let dir = temp_dir("a64_elf");
    copy_isa_runtime(&dir);
    let target = dir.join("target_aarch64.gr");
    fs::copy(isa_dir().join("targets/aarch64.gr"), &target).unwrap();
    let ir = compile_ext_ir(&target);

    let elf = emit_elf_hex(&dir, &ir, "EmitHelloA64ElfHex");
    assert_elf64_header(&elf, 183);
    assert_eq!(
        hex_bytes(text_prefix(&elf, 32)),
        "080880d2200080d2c1000010020380d2010000d4a80b80d2400580d2010000d4",
        "hello .text must match the GNU as encodings"
    );

    #[cfg(target_os = "linux")]
    if let Some(output) = execute_aarch64_elf(&dir, "hello.elf", &elf) {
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
fn encode_aarch64_sum_loop_elf64_and_maybe_execute() {
    let dir = temp_dir("a64_sum");
    copy_isa_runtime(&dir);
    let target = dir.join("target_aarch64.gr");
    fs::copy(isa_dir().join("targets/aarch64.gr"), &target).unwrap();
    let ir = compile_ext_ir(&target);

    let elf = emit_elf_hex(&dir, &ir, "EmitSumA64ElfHex");
    assert_elf64_header(&elf, 183);
    assert_eq!(
        hex_bytes(text_prefix(&elf, 32)),
        "000080d2210080d20000018b210400913f2800f1adffff54a80b80d2010000d4",
        "sum .text must match the GNU as encodings"
    );

    #[cfg(target_os = "linux")]
    if let Some(output) = execute_aarch64_elf(&dir, "sum.elf", &elf) {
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
fn encode_aarch64_call_mem_elf64_and_maybe_execute() {
    let dir = temp_dir("a64_call");
    copy_isa_runtime(&dir);
    let target = dir.join("target_aarch64.gr");
    fs::copy(isa_dir().join("targets/aarch64.gr"), &target).unwrap();
    let ir = compile_ext_ir(&target);

    let elf = emit_elf_hex(&dir, &ir, "EmitCallA64ElfHex");
    assert_elf64_header(&elf, 183);
    assert_eq!(
        hex_bytes(text_prefix(&elf, 80)),
        "200580d20d00009493020010600200f9620240f9f30302aa080880d2200080d281010010020180d2010000d4e00313aaa80b80d2010000d4ff4300d1fe0300f900040091fe0340f9ff430091c0035fd6",
        "call .text must match the GNU as encodings"
    );

    #[cfg(target_os = "linux")]
    if let Some(output) = execute_aarch64_elf(&dir, "call.elf", &elf) {
        assert_eq!(
            output.status.code(),
            Some(42),
            "bl/ret + load/store should exit 42, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "call-ok\n");
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn encode_aarch64_instruction_words_match_gnu_as() {
    let dir = temp_dir("a64_words");
    copy_isa_runtime(&dir);
    let target = dir.join("target_aarch64.gr");
    fs::copy(isa_dir().join("targets/aarch64.gr"), &target).unwrap();
    let ir = compile_ext_ir(&target);

    let driver = dir.join("words_driver.gr");
    fs::write(
        &driver,
        format!(
            r#"
import {{ Parse, JsonValue }} from "std::json"
import {{ EncodeA64Catalog, EmitBranchProbeHex, EmitAdrpProbeHex, EncodeA64Error }} from "./encode.gr"
import {{ ProbePatchA64 }} from "./asm.gr"

query Main() -> String {{
    let parsed = Parse(text: "{ir}")
    if !parsed.ok {{
        return "parse:" + parsed.error
    }}
    let irv = parsed.value
    return "catalog=" + EncodeA64Catalog(ir: irv)
        + "\nbranch=" + EmitBranchProbeHex(ir: irv)
        + "\nadrp=" + EmitAdrpProbeHex(ir: irv)
        + "\nunknown_reg=" + EncodeA64Error(ir: irv, which: "unknown_reg")
        + "\nmissing_label=" + EncodeA64Error(ir: irv, which: "missing_label")
        + "\nempty_label=" + EncodeA64Error(ir: irv, which: "empty_label")
        + "\nsp_and=" + EncodeA64Error(ir: irv, which: "sp_and")
        + "\nxzr_base=" + EncodeA64Error(ir: irv, which: "xzr_base")
        + "\nxzr_add_imm=" + EncodeA64Error(ir: irv, which: "xzr_add_imm")
        + "\nmovz_range=" + EncodeA64Error(ir: irv, which: "movz_range")
        + "\nshift_range=" + EncodeA64Error(ir: irv, which: "shift_range")
        + "\nldr_range=" + EncodeA64Error(ir: irv, which: "ldr_range")
        + "\ntwo_op_add=" + EncodeA64Error(ir: irv, which: "two_op_add")
        + "\nsp_movz=" + EncodeA64Error(ir: irv, which: "sp_movz")
        + "\nadd_xzr_sp=" + EncodeA64Error(ir: irv, which: "add_xzr_sp")
        + "\nadd_sp_xzr=" + EncodeA64Error(ir: irv, which: "add_sp_xzr")
        + "\nsub_xzr_sp=" + EncodeA64Error(ir: irv, which: "sub_xzr_sp")
        + "\ncmp_sp_src=" + EncodeA64Error(ir: irv, which: "cmp_sp_src")
        + "\nmovk_hw=" + EncodeA64Error(ir: irv, which: "movk_hw")
        + "\nb26_max=" + ProbePatchA64(kind: "b26", at: 0, target: 134217724)
        + "\nb26_min=" + ProbePatchA64(kind: "b26", at: 134217728, target: 0)
        + "\nb26_oor=" + ProbePatchA64(kind: "b26", at: 0, target: 134217728)
        + "\nb19_max=" + ProbePatchA64(kind: "b19", at: 0, target: 1048572)
        + "\nb19_min=" + ProbePatchA64(kind: "b19", at: 1048576, target: 0)
        + "\nb19_oor=" + ProbePatchA64(kind: "b19", at: 0, target: 1048576)
        + "\nb_align=" + ProbePatchA64(kind: "b26", at: 0, target: 2)
        + "\nadr_max=" + ProbePatchA64(kind: "adr", at: 0, target: 1048575)
        + "\nadr_min=" + ProbePatchA64(kind: "adr", at: 1048576, target: 0)
        + "\nadr_oor=" + ProbePatchA64(kind: "adr", at: 0, target: 1048576)
        + "\nadrp_max=" + ProbePatchA64(kind: "adrp", at: 0, target: 4294963080)
        + "\nadrp_min=" + ProbePatchA64(kind: "adrp", at: 4294967176, target: 0)
        + "\nadrp_oor=" + ProbePatchA64(kind: "adrp", at: 0, target: 4294967176)
        + "\nreloc_kind=" + ProbePatchA64(kind: "nope", at: 0, target: 0)
}}
"#,
            ir = escape_gr_string(&ir.to_string()),
        ),
    )
    .unwrap();

    let bin = dir.join("words_bin");
    build_native(&driver, &bin);
    let stdout = run_native(&bin);
    assert!(
        stdout.contains("catalog=e20303aa 1f000091 e0030091 400580d2 a07995f2 2000028b 201c0091 e063218b 1f60218b e0633f8b ff030091 ff430091 e0230091 200002cb 201c00d1 ff4300d1 e06321cb 1f6021cb 207c029b 2000028a 200002aa 200002ca 2020c29a 2024c29a 20f07dd3 20fc43d3 3f0002eb 3f2800f1 ff0300f1 ff6320eb ff633feb c0035fd6 200040f9 200840f9 e00340f9 200000f9 e00b00f9 010000d4"),
        "encoded aarch64 catalog must match GNU as, got {stdout}"
    );
    assert!(
        stdout.contains("branch=0a0000140900001400010054c1ffff54cb000054ad0000548c0000546a0000540200009400ffff10c0035fd6"),
        "forward/backward branches and adr must match assembled GNU encodings, got {stdout}"
    );
    assert!(
        stdout.contains("adrp=000000b0c0035fd6"),
        "adrp across a page boundary must encode a +1 page offset, got {stdout}"
    );
    for needle in [
        "unknown_reg=err:unknown register",
        "missing_label=err:",
        "empty_label=err:instruction 'b' has an empty label",
        "sp_and=err:sp cannot be used",
        "xzr_base=err:xzr cannot be used",
        "xzr_add_imm=err:xzr cannot be used",
        "movz_range=err:movz immediate does not fit imm16",
        "shift_range=err:lsl shift amount must be in 0..63",
        "ldr_range=err:ldr scaled displacement does not fit imm12",
        "two_op_add=err:unsupported operand form",
        "sp_movz=err:sp cannot be used",
        "add_xzr_sp=err:add extended-register form cannot use xzr",
        "add_sp_xzr=err:add extended-register form cannot use xzr",
        "sub_xzr_sp=err:sub extended-register form cannot use xzr",
        "cmp_sp_src=err:sp cannot be used",
        "movk_hw=200080f2",
        "b26_oor=err:aarch64 b26 offset is out of range",
        "b19_oor=err:aarch64 b19 offset is out of range",
        "b_align=err:aarch64 branch target is not 4-byte aligned",
        "adr_oor=err:aarch64 adr offset is out of range",
        "adrp_oor=err:aarch64 adrp offset is out of range",
        "reloc_kind=err:unknown aarch64 relocation kind",
    ] {
        assert!(stdout.contains(needle), "missing negative case {needle} in:\n{stdout}");
    }
    for needle in ["b26_max=", "b26_min=", "b19_max=", "b19_min=", "adr_max=", "adr_min=", "adrp_max=", "adrp_min="] {
        let line = stdout.lines().find(|line| line.starts_with(needle)).unwrap_or("");
        assert!(
            !line.is_empty() && !line.contains("err:"),
            "in-range reloc boundary {needle} must succeed, got {line} in:\n{stdout}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn grapheme_cli_lint_passes_on_compiler_lint_gr_with_deny_warnings() {
    let root = repo_root();
    let bin = env!("CARGO_BIN_EXE_grapheme");
    let lint_gr = root.join("compiler/lint.gr");

    let out = Command::new(bin)
        .arg("lint")
        .arg(&lint_gr)
        .arg("--deny")
        .arg("warnings")
        .output()
        .expect("invoke grapheme lint");

    assert!(
        out.status.success(),
        "grapheme lint compiler/lint.gr --deny warnings should succeed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Checked 1 file(s): 0 finding(s), 0 parse error(s)."),
        "unexpected stdout:\n{stdout}"
    );
}

#[test]
fn grapheme_cli_lint_reports_json_and_denies_warnings_on_bad_file() {
    let bin = env!("CARGO_BIN_EXE_grapheme");
    let tmp_dir = std::env::temp_dir().join(format!("grapheme_lint_cli_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("mkdir");

    let bad_file = tmp_dir.join("bad.gr");
    std::fs::write(
        &bad_file,
        r#"
query Pick(k: Int) -> Int {
    if k == 1 {
        return 10
    } else if k == 2 {
        return 20
    } else {
        return 0
    }
}
"#,
    )
    .expect("write bad.gr");

    // Default exit code is 0, JSON format reports the finding.
    let json_run = Command::new(bin)
        .arg("lint")
        .arg(&bad_file)
        .arg("--format")
        .arg("json")
        .output()
        .expect("invoke grapheme lint --format json");
    assert!(
        json_run.status.success(),
        "default lint should exit 0:\nstderr:\n{}",
        String::from_utf8_lossy(&json_run.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&json_run.stdout).expect("valid lint JSON output");
    assert_eq!(parsed["files_checked"], 1);
    assert_eq!(parsed["total_findings"], 1);
    assert_eq!(parsed["findings"][0]["rule"], "prefer-match-if-chain");

    // --deny warnings exits non-zero when findings exist.
    let deny_run = Command::new(bin)
        .arg("lint")
        .arg(&bad_file)
        .arg("--deny")
        .arg("warnings")
        .output()
        .expect("invoke grapheme lint --deny warnings");
    assert!(
        !deny_run.status.success(),
        "--deny warnings must exit non-zero on findings"
    );

    // --rule filtering selects only matching rules.
    let filtered = Command::new(bin)
        .arg("lint")
        .arg(&bad_file)
        .arg("--rule")
        .arg("collapsible-if")
        .arg("--deny")
        .arg("warnings")
        .output()
        .expect("invoke grapheme lint --rule");
    assert!(
        filtered.status.success(),
        "--rule collapsible-if should filter out prefer-match-if-chain and pass"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

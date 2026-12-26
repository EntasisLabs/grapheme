use std::fs;
use std::path::{Path, PathBuf};

use grapheme_compiler::{
    ClauseStatus, CompileOptions, CompilerError, CompilerOptions, ElementCatalog, ProofReport,
    VerificationReport,
};
use grapheme_sdk::{GraphemeEngine, TestRunOptions, TestSuiteReport};
use serde::Serialize;

use crate::{discover_mounted_catalogs_for_file, load_element_catalog};

#[derive(Debug, Default)]
struct CheckCliArgs {
    paths: Vec<PathBuf>,
    filter: Option<String>,
    json: bool,
    tests_only: bool,
    proofs_only: bool,
    catalog_path: Option<String>,
    help: bool,
}

#[derive(Debug, Serialize)]
struct VerifyFileOutput {
    path: String,
    passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<VerificationReport>,
}

#[derive(Debug, Serialize)]
struct VerifySummaryOutput {
    passed: bool,
    total_proofs: usize,
    passed_proofs: usize,
    total_clauses: usize,
    proved_clauses: usize,
    compile_errors: usize,
    files: Vec<VerifyFileOutput>,
}

#[derive(Debug, Serialize)]
struct TestFileOutput {
    path: String,
    passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    suite: Option<TestSuiteReport>,
}

#[derive(Debug, Serialize)]
struct TestSummaryOutput {
    passed: bool,
    total_tests: usize,
    passed_tests: usize,
    failed_tests: usize,
    total_proofs: usize,
    passed_proofs: usize,
    total_clauses: usize,
    proved_clauses: usize,
    compile_errors: usize,
    files: Vec<TestFileOutput>,
}

pub(crate) fn verify_command(args: &[String]) -> Result<(), CompilerError> {
    let parsed = parse_check_args(args, false)?;
    if parsed.help {
        print_verify_usage();
        return Ok(());
    }

    let explicit_catalog = match parsed.catalog_path.as_deref() {
        Some(path) => Some(load_element_catalog(path)?),
        None => None,
    };

    let files = collect_gr_files(&parsed.paths)?;
    let single_file = files.len() == 1 && parsed.paths.len() == 1 && parsed.paths[0].is_file();

    let mut summary = VerifySummaryOutput {
        passed: true,
        total_proofs: 0,
        passed_proofs: 0,
        total_clauses: 0,
        proved_clauses: 0,
        compile_errors: 0,
        files: Vec::new(),
    };

    for file in &files {
        let engine = match build_engine_for_file(file, explicit_catalog.as_ref()) {
            Ok(e) => e,
            Err(err) => {
                summary.passed = false;
                summary.compile_errors += 1;
                if !parsed.json {
                    eprintln!("ERROR  {}: {}", file.display(), err);
                }
                summary.files.push(VerifyFileOutput {
                    path: file.display().to_string(),
                    passed: false,
                    error: Some(err.to_string()),
                    report: None,
                });
                continue;
            }
        };

        match engine.verify_file(file, parsed.filter.as_deref()) {
            Ok(report) => {
                if !report.passed {
                    summary.passed = false;
                }
                summary.total_proofs += report.total_proofs;
                summary.passed_proofs += report.passed_proofs;
                summary.total_clauses += report.total_clauses;
                summary.proved_clauses += report.proved_clauses;

                if !parsed.json && (single_file || report.total_proofs > 0) {
                    print_file_header(file, single_file);
                    if report.proofs.is_empty() {
                        println!("  (no proof blocks matched)");
                    } else {
                        for proof in &report.proofs {
                            print_proof_report(proof);
                        }
                    }
                }

                summary.files.push(VerifyFileOutput {
                    path: file.display().to_string(),
                    passed: report.passed,
                    error: None,
                    report: Some(report),
                });
            }
            Err(err) => {
                summary.passed = false;
                summary.compile_errors += 1;
                if !parsed.json {
                    eprintln!("ERROR  {}: {}", file.display(), err);
                }
                summary.files.push(VerifyFileOutput {
                    path: file.display().to_string(),
                    passed: false,
                    error: Some(err.to_string()),
                    report: None,
                });
            }
        }
    }

    if parsed.json {
        let text = serde_json::to_string_pretty(&summary)
            .map_err(|e| CompilerError::RuntimeError(format!("serialize verify report: {e}")))?;
        println!("{text}");
    } else {
        println!(
            "\nverify: {}/{} proof(s) passed ({}/{} clause(s) proved{})",
            summary.passed_proofs,
            summary.total_proofs,
            summary.proved_clauses,
            summary.total_clauses,
            if summary.compile_errors > 0 {
                format!(", {} compile error(s)", summary.compile_errors)
            } else {
                String::new()
            }
        );
    }

    if summary.passed {
        Ok(())
    } else {
        Err(CompilerError::RuntimeError(
            "verification failed".to_string(),
        ))
    }
}

pub(crate) fn test_command(args: &[String]) -> Result<(), CompilerError> {
    let parsed = parse_check_args(args, true)?;
    if parsed.help {
        print_test_usage();
        return Ok(());
    }
    if parsed.tests_only && parsed.proofs_only {
        return Err(CompilerError::RuntimeError(
            "cannot pass both --tests-only and --proofs-only".to_string(),
        ));
    }

    let explicit_catalog = match parsed.catalog_path.as_deref() {
        Some(path) => Some(load_element_catalog(path)?),
        None => None,
    };

    let options = TestRunOptions {
        filter: parsed.filter.clone(),
        run_tests: !parsed.proofs_only,
        run_proofs: !parsed.tests_only,
    };

    let files = collect_gr_files(&parsed.paths)?;
    let single_file = files.len() == 1 && parsed.paths.len() == 1 && parsed.paths[0].is_file();

    let mut summary = TestSummaryOutput {
        passed: true,
        total_tests: 0,
        passed_tests: 0,
        failed_tests: 0,
        total_proofs: 0,
        passed_proofs: 0,
        total_clauses: 0,
        proved_clauses: 0,
        compile_errors: 0,
        files: Vec::new(),
    };

    for file in &files {
        let engine = match build_engine_for_file(file, explicit_catalog.as_ref()) {
            Ok(e) => e,
            Err(err) => {
                summary.passed = false;
                summary.compile_errors += 1;
                if !parsed.json {
                    eprintln!("ERROR  {}: {}", file.display(), err);
                }
                summary.files.push(TestFileOutput {
                    path: file.display().to_string(),
                    passed: false,
                    error: Some(err.to_string()),
                    suite: None,
                });
                continue;
            }
        };

        match engine.run_tests_file(file, &options) {
            Ok(suite) => {
                if !suite.passed {
                    summary.passed = false;
                }
                let file_tests = suite.tests.as_ref().map_or(0, |t| t.total);
                let file_proofs = suite.proofs.as_ref().map_or(0, |p| p.total_proofs);

                if let Some(ref t) = suite.tests {
                    summary.total_tests += t.total;
                    summary.passed_tests += t.passed_count;
                    summary.failed_tests += t.failed_count;
                }
                if let Some(ref p) = suite.proofs {
                    summary.total_proofs += p.total_proofs;
                    summary.passed_proofs += p.passed_proofs;
                    summary.total_clauses += p.total_clauses;
                    summary.proved_clauses += p.proved_clauses;
                }

                if !parsed.json && (single_file || file_tests > 0 || file_proofs > 0) {
                    print_file_header(file, single_file);
                    if file_tests == 0 && file_proofs == 0 {
                        println!("  (no tests or proofs matched)");
                    }
                    if let Some(ref t) = suite.tests {
                        for case in &t.cases {
                            let target = case
                                .target
                                .as_deref()
                                .map(|tgt| format!(" on {tgt}"))
                                .unwrap_or_default();
                            if case.passed {
                                println!(
                                    "  PASS  test {}{} ({} assert(s), {}ms)",
                                    case.name, target, case.assertions, case.duration_ms
                                );
                            } else {
                                println!(
                                    "  FAIL  test {}{} ({}ms)",
                                    case.name, target, case.duration_ms
                                );
                                if let Some(ref msg) = case.failure {
                                    println!("        {msg}");
                                }
                            }
                        }
                    }
                    if let Some(ref p) = suite.proofs {
                        for proof in &p.proofs {
                            print_proof_report(proof);
                        }
                    }
                }

                summary.files.push(TestFileOutput {
                    path: file.display().to_string(),
                    passed: suite.passed,
                    error: None,
                    suite: Some(suite),
                });
            }
            Err(err) => {
                summary.passed = false;
                summary.compile_errors += 1;
                if !parsed.json {
                    eprintln!("ERROR  {}: {}", file.display(), err);
                }
                summary.files.push(TestFileOutput {
                    path: file.display().to_string(),
                    passed: false,
                    error: Some(err.to_string()),
                    suite: None,
                });
            }
        }
    }

    if parsed.json {
        let text = serde_json::to_string_pretty(&summary)
            .map_err(|e| CompilerError::RuntimeError(format!("serialize test report: {e}")))?;
        println!("{text}");
    } else {
        let mut parts = Vec::new();
        if options.run_tests {
            parts.push(format!(
                "{}/{} test(s) passed",
                summary.passed_tests, summary.total_tests
            ));
        }
        if options.run_proofs {
            parts.push(format!(
                "{}/{} proof(s) passed ({}/{} clause(s) proved)",
                summary.passed_proofs,
                summary.total_proofs,
                summary.proved_clauses,
                summary.total_clauses
            ));
        }
        if summary.compile_errors > 0 {
            parts.push(format!("{} compile error(s)", summary.compile_errors));
        }
        println!("\ntest: {}", parts.join(", "));
    }

    if summary.passed {
        Ok(())
    } else {
        Err(CompilerError::RuntimeError(
            "one or more tests or proofs failed".to_string(),
        ))
    }
}

fn build_engine_for_file(
    file: &Path,
    explicit_catalog: Option<&ElementCatalog>,
) -> Result<GraphemeEngine, CompilerError> {
    let file_str = file.to_string_lossy();
    let (mounted_elements, mounted_capabilities, mounted_syntax, mounted_verifier) =
        discover_mounted_catalogs_for_file(&file_str)?;
    let element_catalog = explicit_catalog
        .cloned()
        .or(mounted_elements)
        .unwrap_or_else(ElementCatalog::builtin);
    let compiler_options = CompilerOptions {
        compile_options: CompileOptions {
            element_catalog,
            capability_catalog: mounted_capabilities,
            syntax_catalog: mounted_syntax,
            extension_verifier: Some(mounted_verifier),
            source_path: Some(file.to_path_buf()),
            ..CompileOptions::default()
        },
        entrypoint: None,
    };
    Ok(GraphemeEngine::builder()
        .with_compiler_options(compiler_options)
        .build())
}

fn parse_check_args(
    args: &[String],
    allow_mode_flags: bool,
) -> Result<CheckCliArgs, CompilerError> {
    let mut out = CheckCliArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                out.help = true;
                return Ok(out);
            }
            "--json" => {
                out.json = true;
                i += 1;
            }
            "--filter" | "-f" => {
                let value = args.get(i + 1).ok_or_else(|| {
                    CompilerError::RuntimeError("--filter requires a pattern argument".to_string())
                })?;
                out.filter = Some(value.clone());
                i += 2;
            }
            "--catalog" => {
                let value = args.get(i + 1).ok_or_else(|| {
                    CompilerError::RuntimeError("--catalog requires a file path".to_string())
                })?;
                out.catalog_path = Some(value.clone());
                i += 2;
            }
            "--tests-only" if allow_mode_flags => {
                out.tests_only = true;
                i += 1;
            }
            "--proofs-only" if allow_mode_flags => {
                out.proofs_only = true;
                i += 1;
            }
            flag if flag.starts_with('-') => {
                return Err(CompilerError::RuntimeError(format!(
                    "unknown flag '{flag}'"
                )));
            }
            path => {
                out.paths.push(PathBuf::from(path));
                i += 1;
            }
        }
    }
    Ok(out)
}

fn collect_gr_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>, CompilerError> {
    let roots = if paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        paths.to_vec()
    };

    let mut files = Vec::new();
    for root in roots {
        if !root.exists() {
            return Err(CompilerError::RuntimeError(format!(
                "path '{}' does not exist",
                root.display()
            )));
        }
        if root.is_file() {
            files.push(root);
        } else if root.is_dir() {
            walk_gr_dir(&root, &mut files)?;
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

fn walk_gr_dir(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), CompilerError> {
    let entries = fs::read_dir(dir).map_err(|e| {
        CompilerError::RuntimeError(format!("failed to read directory '{}': {e}", dir.display()))
    })?;
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| {
            CompilerError::RuntimeError(format!("read directory entry in '{}': {e}", dir.display()))
        })?;
        children.push(entry.path());
    }
    children.sort();
    for path in children {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if matches!(
                name,
                ".git" | "target" | "node_modules" | ".grapheme" | "dist" | "build"
            ) || name.starts_with('.')
            {
                continue;
            }
            walk_gr_dir(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("gr") {
            out.push(path);
        }
    }
    Ok(())
}

fn print_file_header(file: &Path, single_file: bool) {
    if !single_file {
        println!("{}", file.display());
    }
}

fn print_proof_report(proof: &ProofReport) {
    let proved = proof
        .clauses
        .iter()
        .filter(|c| matches!(c.status, ClauseStatus::Proved { .. }))
        .count();
    let tag = if proof.passed { "PASS" } else { "FAIL" };
    println!(
        "  {}  proof {} on {} ({}/{} clause(s))",
        tag,
        proof.name,
        proof.target,
        proved,
        proof.clauses.len()
    );
    for clause in &proof.clauses {
        match &clause.status {
            ClauseStatus::Proved { detail } => {
                println!("        ✓ {} — {}", clause.clause, detail);
            }
            ClauseStatus::Refuted { counterexample } => {
                println!("        ✗ {} — REFUTED: {}", clause.clause, counterexample);
            }
            ClauseStatus::Unprovable { reason } => {
                println!("        ? {} — UNPROVABLE: {}", clause.clause, reason);
            }
            ClauseStatus::Error { reason } => {
                println!("        ! {} — ERROR: {}", clause.clause, reason);
            }
        }
    }
}

fn print_verify_usage() {
    eprintln!("usage:");
    eprintln!(
        "  grapheme verify [<file.gr|dir> ...] [--filter <pattern>] [--catalog file.json] [--json]"
    );
    eprintln!("  Statically verifies `proof` blocks without executing external effects.");
}

fn print_test_usage() {
    eprintln!("usage:");
    eprintln!(
        "  grapheme test [<file.gr|dir> ...] [--filter <pattern>] [--tests-only|--proofs-only] [--catalog file.json] [--json]"
    );
    eprintln!(
        "  Executes `test` blocks (with scoped capability mocks) and verifies `proof` blocks."
    );
}

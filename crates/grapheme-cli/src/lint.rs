//! `grapheme lint` subcommand backed by the self-hosted AST linter (`compiler/lint.gr`).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use grapheme_compiler::CompilerError;
use grapheme_sdk::GraphemeEngine;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LintFormat {
    Text,
    Json,
}

struct LintCliOptions {
    paths: Vec<PathBuf>,
    format: LintFormat,
    deny_warnings: bool,
    rules: BTreeSet<String>,
}

fn parse_lint_args(args: &[String]) -> Result<LintCliOptions, CompilerError> {
    let mut paths = Vec::new();
    let mut format = LintFormat::Text;
    let mut deny_warnings = false;
    let mut rules = BTreeSet::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {
                format = LintFormat::Json;
                i += 1;
            }
            "--format" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--format requires 'text' or 'json'".to_string(),
                    ));
                }
                match args[i + 1].as_str() {
                    "text" => format = LintFormat::Text,
                    "json" => format = LintFormat::Json,
                    other => {
                        return Err(CompilerError::RuntimeError(format!(
                            "unsupported lint --format '{}'; expected text|json",
                            other
                        )));
                    }
                }
                i += 2;
            }
            "--deny" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--deny requires a level (e.g. 'warnings')".to_string(),
                    ));
                }
                match args[i + 1].as_str() {
                    "warnings" | "warning" | "all" => deny_warnings = true,
                    other => {
                        return Err(CompilerError::RuntimeError(format!(
                            "unsupported --deny level '{}'; expected warnings",
                            other
                        )));
                    }
                }
                i += 2;
            }
            "--deny-warnings" => {
                deny_warnings = true;
                i += 1;
            }
            "--rule" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--rule requires a rule ID".to_string(),
                    ));
                }
                rules.insert(args[i + 1].clone());
                i += 2;
            }
            flag if flag.starts_with("--format=") => {
                match &flag["--format=".len()..] {
                    "text" => format = LintFormat::Text,
                    "json" => format = LintFormat::Json,
                    other => {
                        return Err(CompilerError::RuntimeError(format!(
                            "unsupported lint --format '{}'; expected text|json",
                            other
                        )));
                    }
                }
                i += 1;
            }
            flag if flag.starts_with("--deny=") => {
                match &flag["--deny=".len()..] {
                    "warnings" | "warning" | "all" => deny_warnings = true,
                    other => {
                        return Err(CompilerError::RuntimeError(format!(
                            "unsupported --deny level '{}'; expected warnings",
                            other
                        )));
                    }
                }
                i += 1;
            }
            flag if flag.starts_with("--rule=") => {
                rules.insert(flag["--rule=".len()..].to_string());
                i += 1;
            }
            flag if flag.starts_with('-') => {
                return Err(CompilerError::RuntimeError(format!(
                    "unknown lint flag '{}'",
                    flag
                )));
            }
            path_arg => {
                paths.push(PathBuf::from(path_arg));
                i += 1;
            }
        }
    }

    if paths.is_empty() {
        paths.push(PathBuf::from("."));
    }

    Ok(LintCliOptions {
        paths,
        format,
        deny_warnings,
        rules,
    })
}

fn collect_gr_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<(), CompilerError> {
    if path.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if path.is_dir() {
        let mut entries: Vec<PathBuf> = fs::read_dir(path)
            .map_err(|e| {
                CompilerError::RuntimeError(format!("read directory '{}': {e}", path.display()))
            })?
            .filter_map(|res| res.ok().map(|e| e.path()))
            .collect();
        entries.sort();
        for entry in entries {
            let name = entry.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(name, "target" | ".git" | "node_modules") {
                continue;
            }
            if entry.is_dir() {
                collect_gr_files(&entry, out)?;
            } else if entry.extension().and_then(|s| s.to_str()) == Some("gr") {
                out.push(entry);
            }
        }
        return Ok(());
    }
    Err(CompilerError::RuntimeError(format!(
        "lint path '{}' does not exist",
        path.display()
    )))
}

pub(crate) fn lint_command(args: &[String]) -> Result<(), CompilerError> {
    let opts = parse_lint_args(args)?;
    let mut files = Vec::new();
    for path in &opts.paths {
        collect_gr_files(path, &mut files)?;
    }
    if files.is_empty() {
        return Err(CompilerError::RuntimeError(
            "no .gr files found to lint".to_string(),
        ));
    }

    let compiler_root = crate::locate_self_hosted_compiler_root()?;
    let lint_gr_path = compiler_root.join("compiler/lint.gr");
    if !lint_gr_path.is_file() {
        return Err(CompilerError::RuntimeError(format!(
            "self-hosted linter not found at '{}'",
            lint_gr_path.display()
        )));
    }

    let mut file_inputs = Vec::with_capacity(files.len());
    for f in &files {
        let source = fs::read_to_string(f)
            .map_err(|e| CompilerError::RuntimeError(format!("read '{}': {e}", f.display())))?;
        file_inputs.push((f.display().to_string(), source));
    }

    let rule_filter = opts.rules.clone();
    let format = opts.format;
    let handle = std::thread::Builder::new()
        .name("grapheme-lint".to_string())
        .stack_size(32 * 1024 * 1024)
        .spawn(move || -> Result<(String, usize, usize), CompilerError> {
            let engine = GraphemeEngine::builder().build();
            let comp = engine.compile_file_for_eval(&lint_gr_path).map_err(|e| {
                CompilerError::RuntimeError(format!("compile compiler/lint.gr: {e}"))
            })?;

            let mut all_findings: Vec<Value> = Vec::new();
            let mut all_parse_errors: Vec<Value> = Vec::new();
            for (display_path, source) in &file_inputs {
                let out = engine
                    .eval_statement_op(
                        &comp,
                        "LintSource",
                        &json!({ "file": display_path, "source": source }),
                    )
                    .map_err(|e| {
                        CompilerError::RuntimeError(format!("lint '{display_path}': {e:?}"))
                    })?;

                if let Some(errs) = out["parse_errors"].as_array() {
                    all_parse_errors.extend(errs.iter().cloned());
                }
                if let Some(findings) = out["findings"].as_array() {
                    for f in findings {
                        if rule_filter.is_empty()
                            || f["rule"].as_str().is_some_and(|r| rule_filter.contains(r))
                        {
                            all_findings.push(f.clone());
                        }
                    }
                }
            }

            let report = json!({
                "files_checked": file_inputs.len(),
                "total_findings": all_findings.len(),
                "parse_error_count": all_parse_errors.len(),
                "findings": all_findings,
                "parse_errors": all_parse_errors,
            });

            let formatter = match format {
                LintFormat::Text => "FormatLintReportText",
                LintFormat::Json => "FormatLintReportJson",
            };
            let formatted = engine
                .eval_statement_op(&comp, formatter, &json!({ "report": report }))
                .map_err(|e| CompilerError::RuntimeError(format!("{formatter} failed: {e:?}")))?;
            let text = formatted
                .as_str()
                .ok_or_else(|| {
                    CompilerError::RuntimeError(format!("{formatter} did not return a string"))
                })?
                .to_string();

            Ok((text, all_findings.len(), all_parse_errors.len()))
        })
        .map_err(|e| CompilerError::RuntimeError(format!("spawn lint thread: {e}")))?;

    let (rendered, finding_count, parse_error_count) = handle
        .join()
        .map_err(|_| CompilerError::RuntimeError("grapheme-lint thread panicked".to_string()))??;

    print!("{rendered}");
    if opts.format == LintFormat::Json && !rendered.ends_with('\n') {
        println!();
    }

    if parse_error_count > 0 {
        return Err(CompilerError::RuntimeError(format!(
            "lint failed with {parse_error_count} parse error(s)"
        )));
    }
    if opts.deny_warnings && finding_count > 0 {
        return Err(CompilerError::RuntimeError(format!(
            "lint denied {finding_count} warning(s)"
        )));
    }
    Ok(())
}

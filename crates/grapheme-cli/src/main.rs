//! Grapheme command-line interface.
//!
//! Provides parse/compile/build/run/modules command surfaces over compiler,
//! artifact, runtime, and SDK crates.

/// ─────────────────────────────────────────────────────────────
///  Grapheme  —  CLI
///  Usage:
///    grapheme --help
///    grapheme --version
///    grapheme <file.gr>
///    grapheme parse <file.gr>
///    grapheme compile <file.gr> --emit ast|hir|mir|view-ir|data-ir|ext-ir|artifact|aot [--catalog file.json] [--syntax file.gr|file.json]
///    grapheme build <file.gr> [--aot-stage stage_a|stage_b] [--out path]
///    grapheme plugins build [all|core|io ...]")
///    grapheme run <file.gr> [--glyph <name>] [--bind module=path.wasm ...] [--json] [--native-modules]
///                          [--aot-stage stage_a|stage_b] [--strict-stage-b]
///    grapheme modules [search <query> | ops <query> | info <module> | types <module> | examples <module> | scan [paths...]]
/// ─────────────────────────────────────────────────────────────
use grapheme_artifact::{ExecutionOutcome, ExecutionResult, MirFunctionKind, MirInst};
use grapheme_compiler::ast::Definition;
use grapheme_compiler::parser;
use grapheme_compiler::verifier::{ExecutableKindPolicyMode, LintWarning};
use grapheme_compiler::{
    CapabilityCatalog, Compiler, CompilerError, CompilerOptions, ElementCatalog, FsModuleResolver,
    SyntaxCatalog, flatten_sources_for_self_hosted, is_file_import_path, load_module_graph,
};
use grapheme_runtime::ModuleLoadError;
use grapheme_runtime::{
    HotloadError, ModuleLifecycleEvent, ModuleLifecycleEventKind, PolicyGuard, RuntimeEngine,
    RuntimeOptions, TracePolicy, TraceProjection, apply_hotload_store, default_hotload_store_path,
    discover_wasm_modules, discovered_module_to_load_request, hotload_status_payload,
    load_hotload_store, save_hotload_store,
};
use grapheme_sdk::{
    GraphemeEngine, ModuleSearchDetail, ModuleSearchOptions, StructuredMode, discover_examples,
    discover_module_manifests, example_by_name, modules_examples_payload, modules_info_payload,
    modules_ops_payload, modules_search_payload, modules_types_payload,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod dev;
mod lint;
mod mount;
mod pkg;
mod verify_test;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunOutputMode {
    Plain,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscoveryOutputMode {
    Yaml,
    Json,
}

struct RunOptions {
    bindings: Vec<(String, PathBuf)>,
    output_mode: RunOutputMode,
    native_modules: bool,
    initial_state_current: Option<JsonValue>,
    entrypoint_args: Option<JsonValue>,
    aot_stage: Option<AotStageSelection>,
    strict_stage_b_container_execution: bool,
    allow_stage_b_fallback: bool,
    stream_steps: bool,
    trace_profile: TraceProfile,
    trace_steps: Option<usize>,
    trace_projection: Option<TraceProjection>,
    trace_max_string_bytes: Option<usize>,
    executable_kind_policy_mode: ExecutableKindPolicyMode,
    /// UI glyph to open when the file has no workflow entry.
    /// `None` leaves the choice to grapheme-ui, which accepts exactly one glyph.
    glyph: Option<String>,
}

#[derive(Debug, Clone)]
struct TelemetryContext {
    enabled: bool,
    command: String,
    run_target: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TelemetryEvent {
    event: String,
    timestamp_ms: u128,
    command: String,
    success: Option<bool>,
    duration_ms: Option<u128>,
    error_class: Option<String>,
    run_target: Option<String>,
    #[serde(default)]
    funnel_stage: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct TelemetrySummary {
    path: String,
    event_count: usize,
    command_result_count: usize,
    success_count: usize,
    failure_count: usize,
    success_rate: f64,
    avg_duration_ms: Option<f64>,
    first_success_count: usize,
    ttfs_start_count: usize,
    ttfs_success_count: usize,
    ttfs_failure_count: usize,
    ttfs_success_rate: f64,
    command_counts: BTreeMap<String, usize>,
    failure_stage_counts: BTreeMap<String, usize>,
    top_error_classes: Vec<ErrorCountRow>,
}

#[derive(Debug, Clone, Serialize)]
struct ErrorCountRow {
    error_class: String,
    count: usize,
}

#[derive(Debug, Clone, Serialize)]
struct TelemetryExport {
    generated_at_ms: u128,
    source_path: String,
    summary: TelemetrySummary,
    events: Vec<TelemetryExportEvent>,
}

#[derive(Debug, Clone, Serialize)]
struct TelemetryExportEvent {
    event: String,
    timestamp_ms: u128,
    command: String,
    success: Option<bool>,
    duration_ms: Option<u128>,
    error_class: Option<String>,
    run_target: Option<String>,
    funnel_stage: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AotStageSelection {
    StageA,
    StageB,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TraceProfile {
    Lean,
    Debug,
}

struct PluginBuildSpec {
    name: &'static str,
    manifest_rel: &'static str,
    wasm_binary_name: &'static str,
    output_rel: &'static str,
}

struct BundledExample {
    name: &'static str,
    relative_path: &'static str,
    content: &'static str,
}

#[derive(Default)]
struct ExampleListFilter {
    query: Option<String>,
    tag: Option<String>,
    complexity: Option<String>,
    native_only: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct GraphemeProjectToml {
    #[serde(rename = "$schema", default)]
    schema: Option<String>,
    project: GraphemeProjectSection,
    #[serde(default)]
    examples: Option<GraphemeExamplesSection>,
    #[serde(default)]
    modules: Option<GraphemeModulesSection>,
    #[serde(default)]
    capabilities: BTreeMap<String, mount::CapabilityMountConfig>,
}

#[derive(Debug, Clone, Deserialize)]
struct GraphemeProjectSection {
    name: String,
    #[serde(default)]
    main: String,
    #[serde(default)]
    syntax: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct GraphemeExamplesSection {
    #[serde(default)]
    namespaces: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct GraphemeModulesSection {
    #[serde(default)]
    scan: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedModuleBinding {
    wasm_path: String,
    generation_id: u64,
    version: String,
    content_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PersistedModuleBindingsFile {
    #[serde(default)]
    bindings: BTreeMap<String, PersistedModuleBinding>,
}

#[derive(Debug, Clone, Serialize)]
struct AotBuildManifest {
    source: String,
    output: String,
    stage: String,
    aot_id: String,
    runtime_contract: String,
    host_interface_id: String,
}

const PLUGIN_BUILD_SPECS: &[PluginBuildSpec] = &[
    PluginBuildSpec {
        name: "core",
        manifest_rel: "plugins/core-echo-rs/Cargo.toml",
        wasm_binary_name: "core-echo-plugin",
        output_rel: "plugins/core-echo-rs.wasm",
    },
    PluginBuildSpec {
        name: "io",
        manifest_rel: "plugins/io-rs/Cargo.toml",
        wasm_binary_name: "io-plugin",
        output_rel: "plugins/io-rs.wasm",
    },
    PluginBuildSpec {
        name: "http",
        manifest_rel: "plugins/http-rs/Cargo.toml",
        wasm_binary_name: "http-plugin",
        output_rel: "plugins/http-rs.wasm",
    },
    PluginBuildSpec {
        name: "memory",
        manifest_rel: "plugins/memory-rs/Cargo.toml",
        wasm_binary_name: "memory-plugin",
        output_rel: "plugins/memory-rs.wasm",
    },
    PluginBuildSpec {
        name: "tcp",
        manifest_rel: "plugins/tcp-rs/Cargo.toml",
        wasm_binary_name: "tcp-plugin",
        output_rel: "plugins/tcp-rs.wasm",
    },
    PluginBuildSpec {
        name: "smtp",
        manifest_rel: "plugins/smtp-rs/Cargo.toml",
        wasm_binary_name: "smtp-plugin",
        output_rel: "plugins/smtp-rs.wasm",
    },
    PluginBuildSpec {
        name: "secrets",
        manifest_rel: "plugins/secrets-rs/Cargo.toml",
        wasm_binary_name: "secrets-plugin",
        output_rel: "plugins/secrets-rs.wasm",
    },
    PluginBuildSpec {
        name: "docs",
        manifest_rel: "plugins/docs-rs/Cargo.toml",
        wasm_binary_name: "docs-plugin",
        output_rel: "plugins/docs-rs.wasm",
    },
    PluginBuildSpec {
        name: "pdf",
        manifest_rel: "plugins/pdf-rs/Cargo.toml",
        wasm_binary_name: "pdf-plugin",
        output_rel: "plugins/pdf-rs.wasm",
    },
    PluginBuildSpec {
        name: "image",
        manifest_rel: "plugins/image-rs/Cargo.toml",
        wasm_binary_name: "image-plugin",
        output_rel: "plugins/image-rs.wasm",
    },
    PluginBuildSpec {
        name: "plot",
        manifest_rel: "plugins/plot-rs/Cargo.toml",
        wasm_binary_name: "plot-plugin",
        output_rel: "plugins/plot-rs.wasm",
    },
];

const HOST_PREFERRED_MODULES: &[&str] = &["http", "tcp", "smtp", "io"];

fn stage_b_default_imports() -> Vec<String> {
    grapheme_aot_container::default_allowed_imports()
}

fn stage_b_default_workflow_wasm() -> Vec<u8> {
    grapheme_aot_container::default_workflow_wasm()
}

const BUNDLED_EXAMPLES: &[BundledExample] = &[
    BundledExample {
        name: "main",
        relative_path: "examples/main.gr",
        content: include_str!("../bundled-examples/main.gr"),
    },
    BundledExample {
        name: "hello-world",
        relative_path: "examples/hello-world.gr",
        content: include_str!("../bundled-examples/hello-world.gr"),
    },
    BundledExample {
        name: "core-merge",
        relative_path: "examples/core-merge.gr",
        content: include_str!("../bundled-examples/core-merge.gr"),
    },
    BundledExample {
        name: "core-filter",
        relative_path: "examples/core-filter.gr",
        content: include_str!("../bundled-examples/core-filter.gr"),
    },
    BundledExample {
        name: "core-validate-schema",
        relative_path: "examples/core-validate-schema.gr",
        content: include_str!("../bundled-examples/core-validate-schema.gr"),
    },
    BundledExample {
        name: "request-transform-output",
        relative_path: "examples/request-transform-output.gr",
        content: include_str!("../bundled-examples/request-transform-output.gr"),
    },
    BundledExample {
        name: "mutation-update-preferences",
        relative_path: "examples/mutation-update-preferences.gr",
        content: include_str!("../bundled-examples/mutation-update-preferences.gr"),
    },
    BundledExample {
        name: "mutation-state-machine-apply",
        relative_path: "examples/mutation-state-machine-apply.gr",
        content: include_str!("../bundled-examples/mutation-state-machine-apply.gr"),
    },
    BundledExample {
        name: "resilience-composition",
        relative_path: "examples/resilience-composition.gr",
        content: include_str!("../bundled-examples/resilience-composition.gr"),
    },
    BundledExample {
        name: "subscription-heartbeat-readable",
        relative_path: "examples/subscription-heartbeat-readable.gr",
        content: include_str!("../bundled-examples/subscription-heartbeat-readable.gr"),
    },
    BundledExample {
        name: "http-get",
        relative_path: "examples/http-get.gr",
        content: include_str!("../bundled-examples/http-get.gr"),
    },
    BundledExample {
        name: "websearch-basic",
        relative_path: "examples/websearch-basic.gr",
        content: include_str!("../bundled-examples/websearch-basic.gr"),
    },
    BundledExample {
        name: "websearch-report",
        relative_path: "examples/websearch-report.gr",
        content: include_str!("../bundled-examples/websearch-report.gr"),
    },
    BundledExample {
        name: "web-provider-catalog",
        relative_path: "examples/web-provider-catalog.gr",
        content: include_str!("../bundled-examples/web-provider-catalog.gr"),
    },
    BundledExample {
        name: "web-provider-routing",
        relative_path: "examples/web-provider-routing.gr",
        content: include_str!("../bundled-examples/web-provider-routing.gr"),
    },
    BundledExample {
        name: "web-xaviv-planned",
        relative_path: "examples/web-xaviv-planned.gr",
        content: include_str!("../bundled-examples/web-xaviv-planned.gr"),
    },
];

fn main() {
    let args: Vec<String> = env::args().collect();
    let telemetry = TelemetryContext::from_args(&args);
    telemetry.maybe_record_session_start();
    let started = Instant::now();

    let run_result = run(args.clone());
    telemetry.maybe_record_outcome(&run_result, started.elapsed());

    if let Err(e) = run_result {
        eprintln!("error: {e}");
        process::exit(1);
    }
}

fn run(args: Vec<String>) -> Result<(), CompilerError> {
    // `--version` used to fall through to the single-argument file path and
    // was parsed as a source file named `--version`. Help is handled here too
    // so a flag is never treated as a path.
    if let Some(flag) = args.get(1).map(String::as_str) {
        match flag {
            "--version" | "-V" => {
                println!("{}", cli_version_line());
                return Ok(());
            }
            "help" | "--help" | "-h" => {
                print_usage();
                return Ok(());
            }
            _ => {}
        }
    }

    if args.len() < 2 {
        if let Ok(main_file) = resolve_project_main_path() {
            return run_program(&main_file, default_run_options());
        }

        print_usage();
        return Err(CompilerError::RuntimeError(
            "missing command or file path (or configure project main in grapheme.toml)".to_string(),
        ));
    }

    // Backwards-compatible mode: `grapheme file.gr` maps to parse.
    // Only treat a single positional arg as a file path when it ends in `.gr`
    // or exists as a regular file on disk, so mounted CLI capabilities such as
    // `grapheme serve` dispatch through the mount resolver below.
    if args.len() == 2
        && args[1] != "parse"
        && args[1] != "compile"
        && args[1] != "build"
        && args[1] != "run"
        && args[1] != "plugins"
        && args[1] != "examples"
        && args[1] != "modules"
        && args[1] != "capabilities"
        && args[1] != "install"
        && args[1] != "remove"
        && args[1] != "uninstall"
        && args[1] != "update"
        && args[1] != "new"
        && args[1] != "telemetry"
        && args[1] != "session"
        && args[1] != "dev"
        && args[1] != "verify"
        && args[1] != "test"
        && args[1] != "lint"
        && (args[1].ends_with(".gr") || Path::new(&args[1]).is_file())
    {
        return emit_parse(&args[1], DiscoveryOutputMode::Yaml);
    }

    match args[1].as_str() {
        "parse" => emit_parse_cmd(&args[2..]),
        "compile" => emit_compile_cmd(&args[2..]),
        "build" => emit_build_cmd(&args[2..]),
        "lint" => lint::lint_command(&args[2..]),
        "plugins" => emit_plugins(&args),
        "examples" => emit_examples_cmd(&args[2..]),
        "run" => {
            let (file_path, run_options) = parse_run_args(&args[2..])?;
            run_program(&file_path, run_options)
        }
        "session" => emit_session_cmd(&args[2..]),
        "dev" => dev::dev_command(&args[2..]),
        "verify" => verify_test::verify_command(&args[2..]),
        "test" => verify_test::test_command(&args[2..]),
        "modules" => emit_modules_cmd(&args[2..]),
        "capabilities" => emit_capabilities_cmd(&args[2..]),
        "install" => pkg::install_command(&args[2..]),
        "remove" | "uninstall" => pkg::remove_command(&args[2..]),
        "update" => pkg::update_command(&args[2..]),
        "new" => pkg::new_command(&args[2..]),
        "telemetry" => emit_telemetry_cmd(&args[2..]),
        unknown => {
            let cwd = env::current_dir().map_err(|e| {
                CompilerError::RuntimeError(format!("resolve current directory: {e}"))
            })?;
            let cap_args = &args[2..];

            // Support `grapheme <cap> init <dir> [--template ...]` directly via
            // templates shipped inside the capability manifest (no write grants needed).
            if cap_args.first().map(String::as_str) == Some("init") {
                let (project_root, capabilities) = match discover_project_config(&cwd)? {
                    Some((cfg_path, cfg)) => {
                        (cfg_path.parent().map(Path::to_path_buf), cfg.capabilities)
                    }
                    None => (None, BTreeMap::new()),
                };
                if let Some(resolved) =
                    mount::resolve_cli_capability(unknown, project_root.as_deref(), &capabilities)?
                {
                    return pkg::scaffold_from_capability(&resolved.loaded, &cap_args[1..]);
                }
            }

            // Support positional project directory: `grapheme serve my-site [--dev]`.
            // Only treat `cap_args[0]` as a positional project directory when it either
            // explicitly looks like a path (`./dir`, `/abs`, `a/b`) or is an existing
            // directory containing `grapheme.toml`, so subcommands like
            // `grapheme unkernel status` or `grapheme unkernel exec ...` are not hijacked
            // by unrelated files/dirs or rejected outside a project directory.
            let mut missing_positional: Option<&str> = None;
            let (search_dir, forwarded_args): (PathBuf, &[String]) = if let Some(first) =
                cap_args.first()
                && !first.starts_with('-')
            {
                let looks_like_path =
                    first.contains('/') || first.contains('\\') || first.starts_with('.');
                let candidate = {
                    let p = Path::new(first);
                    if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        cwd.join(p)
                    }
                };
                if candidate.is_dir()
                    && (looks_like_path || candidate.join("grapheme.toml").is_file())
                {
                    (candidate, &cap_args[1..])
                } else if looks_like_path && candidate.exists() {
                    return Err(CompilerError::RuntimeError(format!(
                        "project path '{first}' is not a directory"
                    )));
                } else {
                    if looks_like_path {
                        missing_positional = Some(first.as_str());
                    }
                    (cwd.clone(), cap_args)
                }
            } else {
                (cwd.clone(), cap_args)
            };

            let (project_root, capabilities, _found_config) =
                match discover_project_config(&search_dir)? {
                    Some((cfg_path, cfg)) => (
                        cfg_path.parent().map(Path::to_path_buf),
                        cfg.capabilities,
                        true,
                    ),
                    None => (Some(search_dir), BTreeMap::new(), false),
                };
            if let Some(resolved) =
                mount::resolve_cli_capability(unknown, project_root.as_deref(), &capabilities)?
            {
                if let Some(missing) = missing_positional {
                    return Err(CompilerError::RuntimeError(format!(
                        "project directory '{missing}' does not exist"
                    )));
                }
                return mount::execute_mounted_capability_with_project(
                    resolved,
                    forwarded_args,
                    &capabilities,
                );
            }
            print_usage();
            Err(CompilerError::RuntimeError(format!(
                "unknown command '{}'",
                unknown
            )))
        }
    }
}

fn emit_capabilities_cmd(args: &[String]) -> Result<(), CompilerError> {
    if let Some(first) = args.first().map(String::as_str) {
        match first {
            "install" => return pkg::install_command(&args[1..]),
            "remove" | "uninstall" => return pkg::remove_command(&args[1..]),
            "update" => return pkg::update_command(&args[1..]),
            _ => {}
        }
    }
    let mut output_mode = DiscoveryOutputMode::Yaml;
    let mut subcommand = "list";
    for arg in args {
        if let Some(mode) = parse_structured_output_flag(arg) {
            output_mode = mode;
        } else {
            subcommand = arg.as_str();
        }
    }
    if subcommand != "list" {
        return Err(CompilerError::RuntimeError(format!(
            "unknown capabilities subcommand '{}'; expected list, install, update, or remove",
            subcommand
        )));
    }
    let cwd = env::current_dir()
        .map_err(|e| CompilerError::RuntimeError(format!("resolve current directory: {e}")))?;
    let summaries = match discover_project_config(&cwd)? {
        Some((cfg_path, cfg)) => {
            let root = cfg_path.parent().unwrap_or(cwd.as_path());
            mount::list_mounted_capabilities(root, &cfg.capabilities)
        }
        None => mount::list_mounted_capabilities(&cwd, &BTreeMap::new()),
    };
    let payload = json!({
        "count": summaries.len(),
        "capabilities": summaries,
    });
    match output_mode {
        DiscoveryOutputMode::Json => {
            let rendered = serde_json::to_string_pretty(&payload)
                .map_err(|e| CompilerError::RuntimeError(format!("serialize capabilities: {e}")))?;
            println!("{rendered}");
        }
        DiscoveryOutputMode::Yaml => {
            let rendered = serde_yaml::to_string(&payload)
                .map_err(|e| CompilerError::RuntimeError(format!("serialize capabilities: {e}")))?;
            print!("{rendered}");
        }
    }
    Ok(())
}

fn emit_plugins(args: &[String]) -> Result<(), CompilerError> {
    if args.len() < 3 {
        print_usage();
        return Err(CompilerError::RuntimeError(
            "plugins requires a subcommand (build)".to_string(),
        ));
    }

    match args[2].as_str() {
        "build" => {
            let targets = if args.len() > 3 {
                args[3..].to_vec()
            } else {
                vec!["all".to_string()]
            };
            build_plugins(&targets)
        }
        other => Err(CompilerError::RuntimeError(format!(
            "unknown plugins subcommand '{}'; expected build",
            other
        ))),
    }
}

fn emit_examples_cmd(args: &[String]) -> Result<(), CompilerError> {
    if args.is_empty() || args[0] == "list" {
        let mut mode = None;
        let mut filter = ExampleListFilter::default();

        if !args.is_empty() {
            let mut i = 1;
            while i < args.len() {
                if let Some(flag_mode) = parse_structured_output_flag(&args[i]) {
                    mode = Some(flag_mode);
                    i += 1;
                    continue;
                }

                match args[i].as_str() {
                    "--query" => {
                        if i + 1 >= args.len() {
                            return Err(CompilerError::RuntimeError(
                                "examples list --query requires a value".to_string(),
                            ));
                        }
                        filter.query = Some(args[i + 1].to_lowercase());
                        i += 2;
                    }
                    "--tag" => {
                        if i + 1 >= args.len() {
                            return Err(CompilerError::RuntimeError(
                                "examples list --tag requires a value".to_string(),
                            ));
                        }
                        filter.tag = Some(args[i + 1].to_lowercase());
                        i += 2;
                    }
                    "--complexity" => {
                        if i + 1 >= args.len() {
                            return Err(CompilerError::RuntimeError(
                                "examples list --complexity requires a value".to_string(),
                            ));
                        }
                        filter.complexity = Some(args[i + 1].to_lowercase());
                        i += 2;
                    }
                    "--native-only" => {
                        filter.native_only = true;
                        i += 1;
                    }
                    other => {
                        return Err(CompilerError::RuntimeError(format!(
                            "unknown examples list flag '{}'",
                            other
                        )));
                    }
                }
            }
        }

        let rows = discover_examples(
            filter.query.as_deref(),
            filter.tag.as_deref(),
            filter.complexity.as_deref(),
            filter.native_only,
        );

        if let Some(mode) = mode {
            print_discovery(
                &json!({
                    "filters": {
                        "query": filter.query,
                        "tag": filter.tag,
                        "complexity": filter.complexity,
                        "native_only": filter.native_only,
                    },
                    "count": rows.len(),
                    "examples": rows,
                }),
                mode,
            )?;
        } else {
            println!("NAME\tCOMPLEXITY\tTAGS\tSUMMARY");
            for row in rows {
                let name = row.name;
                let complexity = row.complexity;
                let tags = row.tags.join(",");
                let summary = row.summary;
                println!("{}\t{}\t{}\t{}", name, complexity, tags, summary);
            }

            println!("\nTip: grapheme examples show <name> for quick guidance and source");
            println!("Tip: grapheme examples list --query web --tag routing --complexity advanced");
            println!("Tip: grapheme examples list --yaml for machine-readable details");
        }

        return Ok(());
    }

    match args[0].as_str() {
        "show" => {
            if args.len() < 2 {
                return Err(CompilerError::RuntimeError(
                    "examples show requires an example name".to_string(),
                ));
            }

            let mut mode = DiscoveryOutputMode::Yaml;
            let mut summary_only = false;
            let mut raw = false;
            for flag in &args[2..] {
                if let Some(flag_mode) = parse_structured_output_flag(flag) {
                    mode = flag_mode;
                    continue;
                }

                match flag.as_str() {
                    "--summary" => summary_only = true,
                    "--raw" => raw = true,
                    other => {
                        return Err(CompilerError::RuntimeError(format!(
                            "unknown examples show flag '{}'",
                            other
                        )));
                    }
                }
            }

            if summary_only && raw {
                return Err(CompilerError::RuntimeError(
                    "examples show flags --summary and --raw cannot be combined".to_string(),
                ));
            }

            let ex = find_bundled_example(&args[1])?;
            let row = example_by_name(ex.name).ok_or_else(|| {
                CompilerError::RuntimeError(format!("missing example metadata for '{}'", ex.name))
            })?;

            if summary_only {
                print_discovery(&row, mode)?;
            } else if raw {
                print!("{}", ex.content);
            } else {
                println!("name: {}", row.name);
                println!("path: {}", row.path);
                println!("summary: {}", row.summary);
                println!("use_when: {}", row.use_when);
                println!("complexity: {}", row.complexity);
                println!("run: {}", row.run);
                println!("tags: {}", row.tags.join(", "));
                println!("requires_native_modules: {}", row.requires_native_modules);

                println!("\n--- source ---");
                print!("{}", ex.content);
                println!("\n--- next ---");
                println!("{}", row.run);
                println!("grapheme examples show {} --summary --yaml", ex.name);
            }
            Ok(())
        }
        "init" => {
            let mut out_dir = PathBuf::from(".");
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--out" => {
                        if i + 1 >= args.len() {
                            return Err(CompilerError::RuntimeError(
                                "examples init --out requires a directory".to_string(),
                            ));
                        }
                        out_dir = PathBuf::from(&args[i + 1]);
                        i += 2;
                    }
                    other => {
                        return Err(CompilerError::RuntimeError(format!(
                            "unknown examples init flag '{}'",
                            other
                        )));
                    }
                }
            }

            for ex in BUNDLED_EXAMPLES {
                let target = out_dir.join(ex.relative_path);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        CompilerError::RuntimeError(format!(
                            "create examples directory '{}': {e}",
                            parent.display()
                        ))
                    })?;
                }
                fs::write(&target, ex.content).map_err(|e| {
                    CompilerError::RuntimeError(format!(
                        "write bundled example '{}': {e}",
                        target.display()
                    ))
                })?;
            }

            println!(
                "Initialized {} bundled examples into {}",
                BUNDLED_EXAMPLES.len(),
                out_dir.display()
            );
            println!("Next:");
            println!("  grapheme examples list");
            println!("  grapheme examples show main");
            println!("  grapheme run {}/examples/main.gr", out_dir.display());
            Ok(())
        }
        other => Err(CompilerError::RuntimeError(format!(
            "unknown examples subcommand '{}'; expected list|show|init",
            other
        ))),
    }
}

fn find_bundled_example(name: &str) -> Result<&'static BundledExample, CompilerError> {
    BUNDLED_EXAMPLES
        .iter()
        .find(|ex| ex.name == name)
        .ok_or_else(|| {
            CompilerError::RuntimeError(format!(
                "unknown bundled example '{}'; run 'grapheme examples list'",
                name
            ))
        })
}

fn build_plugins(targets: &[String]) -> Result<(), CompilerError> {
    ensure_wasi_target_installed()?;

    let root = env::current_dir()
        .map_err(|e| CompilerError::RuntimeError(format!("resolve current directory: {e}")))?;

    let selected_specs = resolve_plugin_selection(targets)?;

    for spec in selected_specs {
        let manifest = root.join(spec.manifest_rel);
        let plugin_dir = manifest.parent().ok_or_else(|| {
            CompilerError::RuntimeError(format!(
                "invalid plugin manifest path '{}'",
                spec.manifest_rel
            ))
        })?;
        let wasm_source = plugin_dir
            .join("target")
            .join("wasm32-wasmer-wasi")
            .join("release")
            .join(format!("{}.wasm", spec.wasm_binary_name));
        let output = root.join(spec.output_rel);

        run_cmd(
            "cargo",
            &[
                "wasix",
                "build",
                "--manifest-path",
                &manifest.to_string_lossy(),
                "--release",
            ],
        )?;

        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                CompilerError::RuntimeError(format!(
                    "create output directory '{}': {e}",
                    parent.display()
                ))
            })?;
        }

        fs::copy(&wasm_source, &output).map_err(|e| {
            CompilerError::RuntimeError(format!(
                "copy '{}' to '{}': {e}",
                wasm_source.display(),
                output.display()
            ))
        })?;

        println!("Built {}", output.display());
    }

    Ok(())
}

fn resolve_plugin_selection(
    targets: &[String],
) -> Result<Vec<&'static PluginBuildSpec>, CompilerError> {
    if targets.iter().any(|t| t == "all") {
        return Ok(PLUGIN_BUILD_SPECS.iter().collect());
    }

    let mut selected = Vec::new();

    for target in targets {
        if let Some(spec) = PLUGIN_BUILD_SPECS.iter().find(|s| s.name == target) {
            selected.push(spec);
        } else {
            let valid = PLUGIN_BUILD_SPECS
                .iter()
                .map(|s| s.name)
                .collect::<Vec<_>>()
                .join("|");
            return Err(CompilerError::RuntimeError(format!(
                "unknown plugin target '{}'; expected all|{}",
                target, valid
            )));
        }
    }

    Ok(selected)
}

fn ensure_wasi_target_installed() -> Result<(), CompilerError> {
    let output = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .map_err(|e| {
            CompilerError::RuntimeError(format!("run rustup target list --installed: {e}"))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CompilerError::RuntimeError(format!(
            "rustup target list --installed failed: {}",
            stderr.trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.lines().any(|line| line.trim() == "wasm32-wasip1") {
        return Err(CompilerError::RuntimeError(
            "missing Rust target wasm32-wasip1; install with: rustup target add wasm32-wasip1"
                .to_string(),
        ));
    }

    Ok(())
}

fn run_cmd(program: &str, args: &[&str]) -> Result<(), CompilerError> {
    let status = Command::new(program)
        .args(args)
        .status()
        .map_err(|e| CompilerError::RuntimeError(format!("run {program}: {e}")))?;

    if !status.success() {
        return Err(CompilerError::RuntimeError(format!(
            "command failed: {} {}",
            program,
            args.join(" ")
        )));
    }

    Ok(())
}

fn collect_called_modules(artifact: &grapheme_artifact::ArtifactEnvelope) -> Vec<String> {
    let mut modules = BTreeSet::new();

    for function in &artifact.payload.mir.functions {
        for block in &function.blocks {
            for inst in &block.instructions {
                let MirInst::Call {
                    module, capability, ..
                } = inst
                else {
                    continue;
                };

                let module_id = module
                    .as_deref()
                    .map(|m| m.to_lowercase())
                    .or_else(|| capability.0.split('.').next().map(|m| m.to_lowercase()));

                if let Some(module_id) = module_id {
                    modules.insert(module_id);
                }
            }
        }
    }

    modules.into_iter().collect()
}

fn plugin_spec_by_name(name: &str) -> Option<&'static PluginBuildSpec> {
    PLUGIN_BUILD_SPECS.iter().find(|spec| spec.name == name)
}

fn emit_modules(mode: DiscoveryOutputMode) -> Result<(), CompilerError> {
    let manifests = discover_module_manifests();
    print_discovery(&manifests, mode)
}

fn emit_modules_cmd(args: &[String]) -> Result<(), CompilerError> {
    let (mode, cmd_args) = parse_discovery_args(args)?;

    if cmd_args.is_empty() {
        return emit_modules(mode);
    }

    match cmd_args[0].as_str() {
        "help" | "--help" | "-h" => {
            print_modules_usage();
            Ok(())
        }
        "search" => {
            let (query, options) = parse_modules_search_args(&cmd_args[1..])?;
            emit_modules_search(&query, &options, mode)
        }
        "ops" => {
            if cmd_args.len() != 2 {
                return Err(CompilerError::RuntimeError(
                    "modules ops requires a query".to_string(),
                ));
            }
            emit_modules_ops(&cmd_args[1], mode)
        }
        "info" => {
            if cmd_args.len() != 2 {
                return Err(CompilerError::RuntimeError(
                    "modules info requires a module id".to_string(),
                ));
            }
            emit_modules_info(&cmd_args[1], mode)
        }
        "types" => {
            if cmd_args.len() != 2 {
                return Err(CompilerError::RuntimeError(
                    "modules types requires a module id".to_string(),
                ));
            }
            emit_modules_types(&cmd_args[1], mode)
        }
        "examples" => {
            if cmd_args.len() != 2 {
                return Err(CompilerError::RuntimeError(
                    "modules examples requires a module id".to_string(),
                ));
            }
            emit_modules_examples(&cmd_args[1], mode)
        }
        "scan" => {
            let (scan_mode, scan_args) = parse_discovery_args(&cmd_args[1..])?;
            emit_modules_scan(&scan_args, scan_mode)
        }
        "activate" => {
            if cmd_args.len() != 2 {
                return Err(CompilerError::RuntimeError(
                    "modules activate requires a module id".to_string(),
                ));
            }
            emit_modules_activate(&cmd_args[1], mode)
        }
        "rollback" => {
            if cmd_args.len() != 2 {
                return Err(CompilerError::RuntimeError(
                    "modules rollback requires a module id".to_string(),
                ));
            }
            emit_modules_rollback(&cmd_args[1], mode)
        }
        "status" => emit_modules_hotload_status(mode),
        other => Err(CompilerError::RuntimeError(format!(
            "unknown modules subcommand '{}'; expected search|ops|info|types|examples|scan|activate|rollback|status",
            other
        ))),
    }
}

fn parse_discovery_args(
    args: &[String],
) -> Result<(DiscoveryOutputMode, Vec<String>), CompilerError> {
    let mut mode = DiscoveryOutputMode::Yaml;
    let mut cmd_args = Vec::new();

    for arg in args {
        match arg.as_str() {
            "--yaml" => mode = DiscoveryOutputMode::Yaml,
            "--json" => mode = DiscoveryOutputMode::Json,
            _ => cmd_args.push(arg.clone()),
        }
    }

    Ok((mode, cmd_args))
}

fn parse_structured_output_flag(flag: &str) -> Option<DiscoveryOutputMode> {
    match flag {
        "--yaml" => Some(DiscoveryOutputMode::Yaml),
        "--json" => Some(DiscoveryOutputMode::Json),
        _ => None,
    }
}

fn parse_modules_search_args(
    args: &[String],
) -> Result<(String, ModuleSearchOptions), CompilerError> {
    if args.is_empty() {
        return Err(CompilerError::RuntimeError(
            "modules search requires a query".to_string(),
        ));
    }

    let query = args[0].clone();
    let mut options = ModuleSearchOptions::default();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--explain" => {
                options.explain = true;
                i += 1;
            }
            "--detail" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "modules search --detail requires concise|full".to_string(),
                    ));
                }
                options.detail = parse_modules_search_detail(&args[i + 1])?;
                options.explain = true;
                i += 2;
            }
            "--top" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "modules search --top requires an integer >= 1".to_string(),
                    ));
                }

                let top = args[i + 1].parse::<usize>().map_err(|_| {
                    CompilerError::RuntimeError(
                        "modules search --top requires an integer >= 1".to_string(),
                    )
                })?;
                if top == 0 {
                    return Err(CompilerError::RuntimeError(
                        "modules search --top requires an integer >= 1".to_string(),
                    ));
                }

                options.top = Some(top);
                options.explain = true;
                i += 2;
            }
            "--min-score" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "modules search --min-score requires a number >= 0".to_string(),
                    ));
                }

                let min_score = args[i + 1].parse::<f64>().map_err(|_| {
                    CompilerError::RuntimeError(
                        "modules search --min-score requires a number >= 0".to_string(),
                    )
                })?;
                if min_score < 0.0 {
                    return Err(CompilerError::RuntimeError(
                        "modules search --min-score requires a number >= 0".to_string(),
                    ));
                }

                options.min_score = Some(min_score);
                options.explain = true;
                i += 2;
            }
            "--include-experimental" => {
                options.include_experimental = true;
                options.explain = true;
                i += 1;
            }
            other => {
                return Err(CompilerError::RuntimeError(format!(
                    "unknown modules search flag '{}'; expected --explain|--detail|--top|--min-score|--include-experimental",
                    other
                )));
            }
        }
    }

    Ok((query, options))
}

fn parse_modules_search_detail(value: &str) -> Result<ModuleSearchDetail, CompilerError> {
    match value {
        "full" => Ok(ModuleSearchDetail::Full),
        "concise" => Ok(ModuleSearchDetail::Concise),
        _ => Err(CompilerError::RuntimeError(format!(
            "invalid modules search --detail '{}', expected concise|full",
            value
        ))),
    }
}

fn emit_modules_search(
    query: &str,
    options: &ModuleSearchOptions,
    mode: DiscoveryOutputMode,
) -> Result<(), CompilerError> {
    let payload = modules_search_payload(query, options);
    print_discovery(&payload, mode)
}

fn emit_modules_ops(query: &str, mode: DiscoveryOutputMode) -> Result<(), CompilerError> {
    let payload = modules_ops_payload(query);
    print_discovery(&payload, mode)
}

fn emit_modules_info(module: &str, mode: DiscoveryOutputMode) -> Result<(), CompilerError> {
    let payload = modules_info_payload(module)
        .ok_or_else(|| CompilerError::RuntimeError(format!("unknown module '{}'", module)))?;
    print_discovery(&payload, mode)
}

fn emit_modules_types(module: &str, mode: DiscoveryOutputMode) -> Result<(), CompilerError> {
    let payload = modules_types_payload(module)
        .ok_or_else(|| CompilerError::RuntimeError(format!("unknown module '{}'", module)))?;
    print_discovery(&payload, mode)
}

fn emit_modules_examples(module: &str, mode: DiscoveryOutputMode) -> Result<(), CompilerError> {
    let payload = modules_examples_payload(module).ok_or_else(|| {
        CompilerError::RuntimeError(format!(
            "no curated examples are registered for module '{}'",
            module
        ))
    })?;
    print_discovery(&payload, mode)
}

fn emit_modules_scan(
    extra_paths: &[String],
    mode: DiscoveryOutputMode,
) -> Result<(), CompilerError> {
    let roots = resolve_module_scan_roots(extra_paths);
    let report = discover_wasm_modules(&roots);
    print_discovery(&report, mode)
}

fn resolve_module_scan_roots(extra_paths: &[String]) -> Vec<PathBuf> {
    let mut roots = Vec::new();

    if let Ok(cwd) = env::current_dir()
        && let Ok(Some((config_path, config))) = discover_project_config(&cwd)
        && let Some(modules) = config.modules
    {
        let project_root = config_path.parent().unwrap_or(&cwd);
        for path in modules.scan {
            if !path.trim().is_empty() {
                roots.push(project_root.join(path));
            }
        }
    }

    for path in extra_paths {
        if !path.trim().is_empty() {
            roots.push(PathBuf::from(path));
        }
    }

    if roots.is_empty()
        && let Ok(cwd) = env::current_dir()
    {
        roots.push(cwd.join("plugins"));
        roots.push(cwd.join("modules"));
    }

    roots
}

fn module_bindings_store_path() -> PathBuf {
    PathBuf::from(".grapheme/modules/bindings.json")
}

fn hotload_store_path() -> PathBuf {
    default_hotload_store_path()
}

fn hydrate_runtime_options(options: &mut RuntimeOptions) -> Result<(), CompilerError> {
    if let Some(store) = load_hotload_store(&hotload_store_path()).map_err(map_hotload_error)? {
        apply_hotload_store(
            &store,
            &mut options.module_manager,
            &mut options.module_registry,
        );
        return Ok(());
    }

    for (module, path) in load_persisted_module_bindings()? {
        options.module_registry.set_wasm_path(&module, path);
    }

    Ok(())
}

fn runtime_options_with_hotload() -> Result<RuntimeOptions, CompilerError> {
    let mut options = RuntimeOptions::default();
    hydrate_runtime_options(&mut options)?;
    Ok(options)
}

fn persist_runtime_hotload(runtime: &RuntimeEngine) -> Result<(), CompilerError> {
    let store = runtime.hotload_snapshot();
    save_hotload_store(&hotload_store_path(), &store).map_err(map_hotload_error)
}

fn load_persisted_module_bindings() -> Result<BTreeMap<String, PathBuf>, CompilerError> {
    let path = module_bindings_store_path();
    if !path.exists() {
        return Ok(BTreeMap::new());
    }

    let raw = fs::read_to_string(&path)
        .map_err(|e| CompilerError::RuntimeError(format!("read '{}': {e}", path.display())))?;
    let parsed = serde_json::from_str::<PersistedModuleBindingsFile>(&raw)
        .map_err(|e| CompilerError::RuntimeError(format!("parse '{}': {e}", path.display())))?;

    Ok(parsed
        .bindings
        .into_iter()
        .map(|(module, binding)| (module, PathBuf::from(binding.wasm_path)))
        .collect())
}

fn save_persisted_module_binding(
    module_id: &str,
    wasm_path: &Path,
    activation: &grapheme_runtime::ActivationResult,
) -> Result<(), CompilerError> {
    let store_path = module_bindings_store_path();
    if let Some(parent) = store_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            CompilerError::RuntimeError(format!("create '{}': {e}", parent.display()))
        })?;
    }

    let mut file = if store_path.exists() {
        let raw = fs::read_to_string(&store_path).map_err(|e| {
            CompilerError::RuntimeError(format!("read '{}': {e}", store_path.display()))
        })?;
        serde_json::from_str::<PersistedModuleBindingsFile>(&raw).unwrap_or_default()
    } else {
        PersistedModuleBindingsFile::default()
    };

    file.bindings.insert(
        module_id.to_string(),
        PersistedModuleBinding {
            wasm_path: wasm_path.display().to_string(),
            generation_id: activation.generation_id,
            version: activation.version.clone(),
            content_hash: activation.content_hash.clone(),
        },
    );

    let serialized = serde_json::to_string_pretty(&file)
        .map_err(|e| CompilerError::RuntimeError(format!("serialize module bindings: {e}")))?;
    fs::write(&store_path, serialized).map_err(|e| {
        CompilerError::RuntimeError(format!("write '{}': {e}", store_path.display()))
    })?;
    Ok(())
}

fn remove_persisted_module_binding(module_id: &str) -> Result<(), CompilerError> {
    let store_path = module_bindings_store_path();
    if !store_path.exists() {
        return Ok(());
    }

    let raw = fs::read_to_string(&store_path).map_err(|e| {
        CompilerError::RuntimeError(format!("read '{}': {e}", store_path.display()))
    })?;
    let mut file = serde_json::from_str::<PersistedModuleBindingsFile>(&raw).map_err(|e| {
        CompilerError::RuntimeError(format!("parse '{}': {e}", store_path.display()))
    })?;
    file.bindings.remove(module_id);
    let serialized = serde_json::to_string_pretty(&file)
        .map_err(|e| CompilerError::RuntimeError(format!("serialize module bindings: {e}")))?;
    fs::write(&store_path, serialized).map_err(|e| {
        CompilerError::RuntimeError(format!("write '{}': {e}", store_path.display()))
    })?;
    Ok(())
}

fn discovered_module_by_id(
    module_id: &str,
) -> Result<grapheme_runtime::DiscoveredWasmModule, CompilerError> {
    let roots = resolve_module_scan_roots(&[]);
    let report = discover_wasm_modules(&roots);
    report
        .modules
        .into_iter()
        .find(|module| module.module_id.eq_ignore_ascii_case(module_id))
        .ok_or_else(|| {
            CompilerError::RuntimeError(format!(
                "module '{}' not found in scan roots; run `grapheme modules scan`",
                module_id
            ))
        })
}

fn emit_modules_activate(module_id: &str, mode: DiscoveryOutputMode) -> Result<(), CompilerError> {
    let discovered = discovered_module_by_id(module_id)?;
    let mut runtime = RuntimeEngine::new(runtime_options_with_hotload()?);
    let request = discovered_module_to_load_request(&discovered);
    let activation = runtime
        .activate_module_generation(request)
        .map_err(map_module_load_error)?;

    persist_runtime_hotload(&runtime)?;
    save_persisted_module_binding(&discovered.module_id, &discovered.wasm_path, &activation)?;

    let payload = json!({
        "module_id": discovered.module_id,
        "version": discovered.version,
        "wasm_path": discovered.wasm_path.display().to_string(),
        "manifest_path": discovered.manifest_path.display().to_string(),
        "activation": {
            "module_id": activation.module_id,
            "generation_id": activation.generation_id,
            "version": activation.version,
            "content_hash": activation.content_hash,
        },
        "hotload_store": hotload_store_path().display().to_string(),
        "lifecycle_events": lifecycle_events_payload(runtime.module_lifecycle_events()),
    });
    print_discovery(&payload, mode)
}

fn emit_modules_rollback(module_id: &str, mode: DiscoveryOutputMode) -> Result<(), CompilerError> {
    let mut runtime = RuntimeEngine::new(runtime_options_with_hotload()?);
    let activation = runtime
        .rollback_module_generation(module_id)
        .map_err(map_module_load_error)?;

    persist_runtime_hotload(&runtime)?;
    remove_persisted_module_binding(module_id)?;

    let payload = json!({
        "module_id": module_id,
        "status": "rolled_back",
        "activation": {
            "module_id": activation.module_id,
            "generation_id": activation.generation_id,
            "version": activation.version,
            "content_hash": activation.content_hash,
        },
        "hotload_store": hotload_store_path().display().to_string(),
        "lifecycle_events": lifecycle_events_payload(runtime.module_lifecycle_events()),
    });
    print_discovery(&payload, mode)
}

fn lifecycle_events_payload(events: &[ModuleLifecycleEvent]) -> JsonValue {
    events
        .iter()
        .map(|event| {
            json!({
                "kind": lifecycle_event_kind_name(event.kind),
                "module_id": event.module_id,
                "generation_id": event.generation_id,
                "version": event.version,
                "content_hash": event.content_hash,
                "reason": event.reason,
            })
        })
        .collect()
}

fn lifecycle_event_kind_name(kind: ModuleLifecycleEventKind) -> &'static str {
    match kind {
        ModuleLifecycleEventKind::Loaded => "module.loaded",
        ModuleLifecycleEventKind::Validated => "module.validated",
        ModuleLifecycleEventKind::Activated => "module.activated",
        ModuleLifecycleEventKind::ActivationFailed => "module.activation_failed",
        ModuleLifecycleEventKind::Draining => "module.draining",
        ModuleLifecycleEventKind::Retired => "module.retired",
        ModuleLifecycleEventKind::Rollback => "module.rollback",
    }
}

fn emit_modules_hotload_status(mode: DiscoveryOutputMode) -> Result<(), CompilerError> {
    let store = load_hotload_store(&hotload_store_path())
        .map_err(map_hotload_error)?
        .unwrap_or_default();
    let mut payload = hotload_status_payload(&store);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert(
            "hotload_store".to_string(),
            json!(hotload_store_path().display().to_string()),
        );
    }
    print_discovery(&payload, mode)
}

fn map_module_load_error(err: ModuleLoadError) -> CompilerError {
    CompilerError::RuntimeError(err.to_string())
}

fn map_hotload_error(err: HotloadError) -> CompilerError {
    CompilerError::RuntimeError(err.to_string())
}

fn resolve_module_bindings_for_run(
    run_options: &RunOptions,
    required_modules: &[String],
) -> Result<Vec<(String, PathBuf)>, CompilerError> {
    let mut bindings: BTreeMap<String, PathBuf> = load_hotload_store(&hotload_store_path())
        .map_err(map_hotload_error)?
        .map(|store| store.active_bindings().into_iter().collect())
        .unwrap_or_default();

    if bindings.is_empty() {
        bindings = load_persisted_module_bindings()?;
    }

    let roots = resolve_module_scan_roots(&[]);
    let report = discover_wasm_modules(&roots);
    for module_id in required_modules {
        if bindings.contains_key(module_id) {
            continue;
        }
        if let Some(discovered) = report
            .modules
            .iter()
            .find(|module| &module.module_id == module_id)
        {
            bindings.insert(module_id.clone(), discovered.wasm_path.clone());
        }
    }

    for (module, path) in &run_options.bindings {
        bindings.insert(module.clone(), path.clone());
    }

    Ok(bindings.into_iter().collect())
}

fn emit_telemetry_cmd(args: &[String]) -> Result<(), CompilerError> {
    let (mode, cmd_args) = parse_discovery_args(args)?;

    if cmd_args.is_empty() || cmd_args[0] == "summarize" {
        let summary = summarize_telemetry()?;
        return print_discovery(&summary, mode);
    }

    if cmd_args[0] == "export" {
        return emit_telemetry_export(mode, &cmd_args[1..]);
    }

    Err(CompilerError::RuntimeError(format!(
        "unknown telemetry subcommand '{}'; expected summarize|export",
        cmd_args[0]
    )))
}

fn emit_telemetry_export(mode: DiscoveryOutputMode, args: &[String]) -> Result<(), CompilerError> {
    let out_path = parse_telemetry_export_path(args)?;
    let (source_path, events) = load_telemetry_events()?;
    let summary = summarize_from_events(&source_path, &events);
    let export = export_telemetry_payload(&source_path, &events, summary);

    let out = out_path.unwrap_or_else(|| default_telemetry_export_path(mode));
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            CompilerError::RuntimeError(format!(
                "create telemetry export directory '{}': {e}",
                parent.display()
            ))
        })?;
    }

    let rendered = format_discovery(&export, mode)?;
    fs::write(&out, rendered).map_err(|e| {
        CompilerError::RuntimeError(format!("write telemetry export '{}': {e}", out.display()))
    })?;

    print_discovery(
        &json!({
            "path": out.display().to_string(),
            "event_count": export.summary.event_count,
            "ttfs_success_count": export.summary.ttfs_success_count,
        }),
        mode,
    )
}

fn parse_telemetry_export_path(args: &[String]) -> Result<Option<PathBuf>, CompilerError> {
    let mut out = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "telemetry export --out requires a path".to_string(),
                    ));
                }
                out = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            other => {
                return Err(CompilerError::RuntimeError(format!(
                    "unknown telemetry export flag '{}'",
                    other
                )));
            }
        }
    }

    Ok(out)
}

fn default_telemetry_export_path(mode: DiscoveryOutputMode) -> PathBuf {
    match mode {
        DiscoveryOutputMode::Json => PathBuf::from(".grapheme/telemetry/report.json"),
        DiscoveryOutputMode::Yaml => PathBuf::from(".grapheme/telemetry/report.yaml"),
    }
}

impl TelemetryContext {
    fn from_args(args: &[String]) -> Self {
        let command = args.get(1).cloned().unwrap_or_else(|| "none".to_string());
        let run_target = if command == "run" {
            args.get(2).and_then(|arg| {
                if arg.starts_with('-') {
                    None
                } else {
                    Some(arg.clone())
                }
            })
        } else {
            None
        };

        Self {
            enabled: telemetry_enabled(),
            command,
            run_target,
        }
    }

    fn maybe_record_session_start(&self) {
        if !self.enabled {
            return;
        }

        let _ = append_telemetry_event(TelemetryEvent {
            event: "session_start".to_string(),
            timestamp_ms: now_unix_ms(),
            command: self.command.clone(),
            success: None,
            duration_ms: None,
            error_class: None,
            run_target: self.run_target.clone(),
            funnel_stage: None,
        });

        if self.is_ttfs_target() {
            let _ = append_telemetry_event(TelemetryEvent {
                event: "ttfs_start".to_string(),
                timestamp_ms: now_unix_ms(),
                command: self.command.clone(),
                success: None,
                duration_ms: None,
                error_class: None,
                run_target: self.run_target.clone(),
                funnel_stage: Some("run".to_string()),
            });
        }
    }

    fn maybe_record_outcome(&self, result: &Result<(), CompilerError>, elapsed: Duration) {
        if !self.enabled {
            return;
        }

        let success = result.is_ok();
        let error_class = result.as_ref().err().map(classify_error);

        let _ = append_telemetry_event(TelemetryEvent {
            event: "command_result".to_string(),
            timestamp_ms: now_unix_ms(),
            command: self.command.clone(),
            success: Some(success),
            duration_ms: Some(elapsed.as_millis()),
            error_class,
            run_target: self.run_target.clone(),
            funnel_stage: None,
        });

        if success
            && self.command == "run"
            && self
                .run_target
                .as_deref()
                .is_some_and(|path| path.ends_with("examples/hello-world.gr"))
        {
            let _ = append_telemetry_event(TelemetryEvent {
                event: "first_success".to_string(),
                timestamp_ms: now_unix_ms(),
                command: self.command.clone(),
                success: Some(true),
                duration_ms: Some(elapsed.as_millis()),
                error_class: None,
                run_target: self.run_target.clone(),
                funnel_stage: Some("run".to_string()),
            });
        }

        if self.is_ttfs_target() {
            if success {
                let _ = append_telemetry_event(TelemetryEvent {
                    event: "ttfs_success".to_string(),
                    timestamp_ms: now_unix_ms(),
                    command: self.command.clone(),
                    success: Some(true),
                    duration_ms: Some(elapsed.as_millis()),
                    error_class: None,
                    run_target: self.run_target.clone(),
                    funnel_stage: Some("run".to_string()),
                });
            } else {
                let stage = result
                    .as_ref()
                    .err()
                    .map(failure_stage)
                    .unwrap_or_else(|| "unknown".to_string());
                let _ = append_telemetry_event(TelemetryEvent {
                    event: "ttfs_failure".to_string(),
                    timestamp_ms: now_unix_ms(),
                    command: self.command.clone(),
                    success: Some(false),
                    duration_ms: Some(elapsed.as_millis()),
                    error_class: result.as_ref().err().map(classify_error),
                    run_target: self.run_target.clone(),
                    funnel_stage: Some(stage),
                });
            }
        }
    }

    fn is_ttfs_target(&self) -> bool {
        self.command == "run"
            && self
                .run_target
                .as_deref()
                .is_some_and(|path| path.ends_with("examples/hello-world.gr"))
    }
}

fn telemetry_enabled() -> bool {
    env::var("GRAPHEME_TELEMETRY")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn telemetry_events_path() -> PathBuf {
    if let Ok(path) = env::var("GRAPHEME_TELEMETRY_PATH") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    PathBuf::from(".grapheme/telemetry/events.jsonl")
}

fn load_telemetry_events() -> Result<(PathBuf, Vec<TelemetryEvent>), CompilerError> {
    let path = telemetry_events_path();
    let events = load_telemetry_events_from_path(&path)?;
    Ok((path, events))
}

fn load_telemetry_events_from_path(path: &Path) -> Result<Vec<TelemetryEvent>, CompilerError> {
    if !path.exists() {
        return Ok(vec![]);
    }

    let file = fs::File::open(path).map_err(|e| {
        CompilerError::RuntimeError(format!("open telemetry file '{}': {e}", path.display()))
    })?;
    let reader = BufReader::new(file);
    let mut events = Vec::new();

    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => continue,
        };

        if line.trim().is_empty() {
            continue;
        }

        if let Ok(event) = serde_json::from_str::<TelemetryEvent>(&line) {
            events.push(event);
        }
    }

    Ok(events)
}

fn append_telemetry_event(event: TelemetryEvent) -> Result<(), CompilerError> {
    let path = telemetry_events_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            CompilerError::RuntimeError(format!(
                "create telemetry directory '{}': {e}",
                parent.display()
            ))
        })?;
    }

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| {
            CompilerError::RuntimeError(format!("open telemetry sink '{}': {e}", path.display()))
        })?;

    let line = serde_json::to_string(&event)
        .map_err(|e| CompilerError::RuntimeError(format!("serialize telemetry event: {e}")))?;
    file.write_all(line.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .map_err(|e| {
            CompilerError::RuntimeError(format!("write telemetry sink '{}': {e}", path.display()))
        })
}

fn summarize_telemetry() -> Result<TelemetrySummary, CompilerError> {
    let (path, events) = load_telemetry_events()?;
    Ok(summarize_from_events(&path, &events))
}

fn summarize_from_events(path: &Path, events: &[TelemetryEvent]) -> TelemetrySummary {
    let mut event_count = 0usize;
    let mut command_result_count = 0usize;
    let mut success_count = 0usize;
    let mut failure_count = 0usize;
    let mut first_success_count = 0usize;
    let mut ttfs_start_count = 0usize;
    let mut ttfs_success_count = 0usize;
    let mut ttfs_failure_count = 0usize;
    let mut duration_sum_ms = 0u128;
    let mut duration_samples = 0usize;
    let mut command_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut error_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut failure_stage_counts: BTreeMap<String, usize> = BTreeMap::new();

    for event in events {
        event_count += 1;
        *command_counts.entry(event.command.clone()).or_insert(0) += 1;

        match event.event.as_str() {
            "first_success" => first_success_count += 1,
            "ttfs_start" => ttfs_start_count += 1,
            "ttfs_success" => ttfs_success_count += 1,
            "ttfs_failure" => {
                ttfs_failure_count += 1;
                if let Some(stage) = event.funnel_stage.clone() {
                    *failure_stage_counts.entry(stage).or_insert(0) += 1;
                }
            }
            _ => {}
        }

        if event.event != "command_result" {
            continue;
        }

        command_result_count += 1;
        if event.success == Some(true) {
            success_count += 1;
        } else if event.success == Some(false) {
            failure_count += 1;
        }

        if let Some(ms) = event.duration_ms {
            duration_sum_ms += ms;
            duration_samples += 1;
        }

        if let Some(err) = event.error_class.clone() {
            *error_counts.entry(err).or_insert(0) += 1;
        }
    }

    let success_rate = if command_result_count == 0 {
        0.0
    } else {
        (success_count as f64) / (command_result_count as f64)
    };

    let avg_duration_ms = if duration_samples == 0 {
        None
    } else {
        Some(duration_sum_ms as f64 / duration_samples as f64)
    };

    let ttfs_success_rate = if ttfs_start_count == 0 {
        0.0
    } else {
        (ttfs_success_count as f64) / (ttfs_start_count as f64)
    };

    let mut top_error_classes = error_counts
        .into_iter()
        .map(|(error_class, count)| ErrorCountRow { error_class, count })
        .collect::<Vec<_>>();

    top_error_classes.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then(a.error_class.cmp(&b.error_class))
    });
    if top_error_classes.len() > 10 {
        top_error_classes.truncate(10);
    }

    TelemetrySummary {
        path: path.display().to_string(),
        event_count,
        command_result_count,
        success_count,
        failure_count,
        success_rate,
        avg_duration_ms,
        first_success_count,
        ttfs_start_count,
        ttfs_success_count,
        ttfs_failure_count,
        ttfs_success_rate,
        command_counts,
        failure_stage_counts,
        top_error_classes,
    }
}

fn export_telemetry_payload(
    path: &Path,
    events: &[TelemetryEvent],
    summary: TelemetrySummary,
) -> TelemetryExport {
    let redacted_events = events
        .iter()
        .map(|event| TelemetryExportEvent {
            event: event.event.clone(),
            timestamp_ms: event.timestamp_ms,
            command: event.command.clone(),
            success: event.success,
            duration_ms: event.duration_ms,
            error_class: event.error_class.clone(),
            run_target: redact_run_target(event.run_target.as_deref()),
            funnel_stage: event.funnel_stage.clone(),
        })
        .collect::<Vec<_>>();

    TelemetryExport {
        generated_at_ms: now_unix_ms(),
        source_path: path.display().to_string(),
        summary,
        events: redacted_events,
    }
}

fn redact_run_target(run_target: Option<&str>) -> Option<String> {
    let run_target = run_target?;
    if run_target.starts_with("examples/") {
        return Some(run_target.to_string());
    }

    let p = Path::new(run_target);
    let name = p
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or("target.gr");
    Some(format!("<redacted>/{}", name))
}

fn classify_error(err: &CompilerError) -> String {
    let msg = err.to_string().to_lowercase();
    if msg.contains("policy") || msg.contains("denied") {
        return "policy_denied".to_string();
    }
    if msg.contains("parse") {
        return "parse_error".to_string();
    }
    if msg.contains("unknown command") || msg.contains("unknown modules") {
        return "invalid_command".to_string();
    }
    if msg.contains("missing") || msg.contains("requires") {
        return "invalid_args".to_string();
    }
    if msg.contains("runtime") {
        return "runtime_error".to_string();
    }
    "other".to_string()
}

fn failure_stage(err: &CompilerError) -> String {
    let class = classify_error(err);
    match class.as_str() {
        "parse_error" => "parse".to_string(),
        "policy_denied" => "policy".to_string(),
        "runtime_error" => "runtime".to_string(),
        "invalid_args" => "args".to_string(),
        "invalid_command" => "command".to_string(),
        _ => "other".to_string(),
    }
}

fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[derive(Serialize)]
struct CliRunOutput {
    artifact_id: String,
    execution: ExecutionResult,
    final_state: serde_json::Value,
    lint_warnings: Vec<LintWarning>,
}

fn run_program(file_path: &str, run_options: RunOptions) -> Result<(), CompilerError> {
    let source = read_source(file_path)?;
    let (mounted_elements, mounted_capabilities, mounted_syntax, mounted_verifier) =
        discover_mounted_catalogs_for_file(file_path)?;
    let mut compiler_options = CompilerOptions::default();
    compiler_options.compile_options.executable_kind_policy_mode =
        run_options.executable_kind_policy_mode;
    compiler_options.compile_options.source_path = Some(PathBuf::from(file_path));
    if let Some(elements) = mounted_elements {
        compiler_options.compile_options.element_catalog = elements;
    }
    compiler_options.compile_options.capability_catalog = mounted_capabilities;
    compiler_options.compile_options.syntax_catalog = mounted_syntax;
    compiler_options.compile_options.extension_verifier = Some(mounted_verifier);
    let compiled = Compiler::compile_source(&source, compiler_options.clone())?;
    if ui_glyph_without_workflow(&compiled.artifact) {
        let glyph = resolve_run_glyph(&compiled.artifact, run_options.glyph.as_deref())?;
        return launch_grapheme_ui(file_path, glyph.as_deref());
    }

    let cwd = env::current_dir()
        .map_err(|e| CompilerError::RuntimeError(format!("resolve current directory: {e}")))?;

    let trace_policy = trace_policy_from_run_options(&run_options);
    let strict_stage_b_container_execution = resolve_stage_b_strict_mode(&run_options);
    let initial_state_current = run_options.initial_state_current.clone();
    let entrypoint_args = run_options.entrypoint_args.clone();

    let required_modules = collect_called_modules(&compiled.artifact);
    let mut module_bindings = resolve_module_bindings_for_run(&run_options, &required_modules)?;

    if run_options.native_modules {
        let plugin_targets = required_modules
            .into_iter()
            .filter(|module| !HOST_PREFERRED_MODULES.contains(&module.as_str()))
            .filter(|module| plugin_spec_by_name(module).is_some())
            .collect::<Vec<_>>();

        if !plugin_targets.is_empty() {
            build_plugins(&plugin_targets)?;
        }

        for module in plugin_targets {
            if module_bindings
                .iter()
                .any(|(bound_module, _)| bound_module == &module)
            {
                continue;
            }

            if let Some(spec) = plugin_spec_by_name(&module) {
                module_bindings.push((module, cwd.join(spec.output_rel)));
            }
        }
    }

    let mut engine_builder = GraphemeEngine::builder()
        .with_policy_guard(policy_guard_from_env())
        .with_trace_policy(trace_policy)
        .with_compiler_options(compiler_options)
        .with_strict_stage_b_container_execution(strict_stage_b_container_execution)
        .with_stream_step_output(
            run_options.output_mode == RunOutputMode::Plain && run_options.stream_steps,
        )
        .with_default_hotload_store();

    if let Some(initial_current) = initial_state_current {
        engine_builder = engine_builder.with_initial_state_current(initial_current);
    }
    if let Some(args) = entrypoint_args {
        engine_builder = engine_builder.with_entrypoint_args(args);
    }

    let (is_set, max_steps) = parse_optional_usize_env("GRAPHEME_RUNTIME_MAX_STEPS")
        .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;
    if is_set {
        engine_builder = engine_builder.with_max_steps(max_steps);
    }
    let (is_set, max_call_depth) = parse_optional_usize_env("GRAPHEME_RUNTIME_MAX_CALL_DEPTH")
        .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;
    if is_set {
        engine_builder = engine_builder.with_max_call_depth(max_call_depth);
    }

    for (module, path) in module_bindings {
        engine_builder = engine_builder.with_module_path(&module, path);
    }

    if let Some(mounted_runtime) = discover_mounted_runtime_for_file(file_path)? {
        let rt_reg = std::sync::Arc::new(mounted_runtime);
        let rt_call = std::sync::Arc::clone(&rt_reg);
        engine_builder = engine_builder
            .configure_module_registry(move |registry| {
                for manifest in rt_reg.module_manifests() {
                    registry.register_host_module(manifest);
                }
            })
            .with_capability_interceptor(move |call| rt_call.intercept(call));
    }

    let engine = engine_builder.build();
    let mut result = match run_options.aot_stage {
        None => engine
            .execute_compiled(&compiled)
            .map_err(|e| CompilerError::RuntimeError(e.to_string()))?,
        Some(AotStageSelection::StageA) => {
            let aot = engine
                .compile_source_to_aot(&source)
                .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;
            engine
                .execute_aot(&aot)
                .map_err(|e| CompilerError::RuntimeError(e.to_string()))?
        }
        Some(AotStageSelection::StageB) => {
            let imports = stage_b_default_imports();
            let aot = engine
                .compile_source_to_aot_stage_b(
                    &source,
                    stage_b_default_workflow_wasm().as_slice(),
                    &imports,
                )
                .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;
            engine
                .execute_aot(&aot)
                .map_err(|e| CompilerError::RuntimeError(e.to_string()))?
        }
    };

    if result.lint_warnings.is_empty() {
        result.lint_warnings = compiled.compilation.lint_warnings.clone();
    }

    let final_state = result.final_state;
    let execution = result.execution;
    let lint_warnings = result.lint_warnings;
    let fatal = fatal_failure_error(&execution);

    match run_options.output_mode {
        RunOutputMode::Json => {
            let out = CliRunOutput {
                artifact_id: result.artifact_id,
                execution,
                final_state: final_state.clone(),
                lint_warnings,
            };
            let rendered = engine
                .format_result(
                    &grapheme_sdk::ExecuteResultPayload {
                        artifact_id: out.artifact_id,
                        execution: out.execution,
                        final_state: out.final_state,
                        lint_warnings: out.lint_warnings,
                    },
                    StructuredMode::Json,
                )
                .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;
            println!("{rendered}");
            fatal
        }
        RunOutputMode::Plain => {
            if run_options.stream_steps {
                return fatal;
            }

            let current_lines = collect_printable_lines_from_json(
                final_state.get("current").unwrap_or(&final_state),
            );
            if !current_lines.is_empty() {
                for line in current_lines {
                    println!("{line}");
                }
                return fatal;
            }

            let mut printed_any = false;
            if let Some(pipeline) = final_state.get("pipeline").and_then(|v| v.as_array()) {
                for step in pipeline {
                    let ok = step.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                    let op = step.get("op").and_then(|v| v.as_str()).unwrap_or_default();
                    if !ok || !is_echo_step(op) {
                        continue;
                    }
                    if let Some(line) = step.get("output").and_then(printable_line_from_json) {
                        println!("{line}");
                        printed_any = true;
                    }
                }
            }

            if printed_any {
                return fatal;
            }

            let current = final_state.get("current").unwrap_or(&final_state);
            if let Some(message) = current.get("message").and_then(|v| v.as_str()) {
                println!("{message}");
                fatal
            } else if let Some(text) = current.get("text").and_then(|v| v.as_str()) {
                println!("{text}");
                fatal
            } else if let Some(stdout) = current.get("stdout").and_then(|v| v.as_str()) {
                println!("{stdout}");
                fatal
            } else if current.is_string() {
                println!("{}", current.as_str().unwrap_or_default());
                fatal
            } else {
                let out = CliRunOutput {
                    artifact_id: result.artifact_id,
                    execution,
                    final_state,
                    lint_warnings,
                };
                print_json(&out)?;
                fatal
            }
        }
    }
}

/// A UI glyph is not a workflow entrypoint. `grapheme run` on that file opens
/// it in a window (the `ui` feature) instead of executing the first store mutation.
fn ui_glyph_without_workflow(artifact: &grapheme_artifact::ArtifactEnvelope) -> bool {
    let mir = &artifact.payload.mir;
    if mir.ui_glyphs.is_empty() {
        return false;
    }
    let has_workflow_entry = mir.functions.iter().any(|function| {
        function.store.is_none() && !matches!(function.kind, MirFunctionKind::Fragment)
    });
    !has_workflow_entry
}

fn fatal_failure_error(execution: &ExecutionResult) -> Result<(), CompilerError> {
    if matches!(execution.outcome, ExecutionOutcome::FatalFailure) {
        let detail = execution
            .message
            .clone()
            .unwrap_or_else(|| "execution failed".to_string());
        Err(CompilerError::RuntimeError(format!(
            "fatal_failure: {detail}"
        )))
    } else {
        Ok(())
    }
}

/// Without the `ui` feature, a UI file gets a message naming the reinstall.
#[cfg(not(feature = "ui"))]
const UI_FEATURE_MISSING: &str = "this file has a UI glyph and no workflow entry, so `grapheme run` would open it in a window, but this `grapheme` was built without UI support. Reinstall with: cargo install grapheme-cli --features ui";

/// Glyph passed to [`launch_grapheme_ui`].
///
/// A file with exactly one UI glyph and no `--glyph` returns `None`, which is
/// the current `run_file` behavior (grapheme-ui mounts that glyph). Several
/// glyphs and no name is an error that lists those names. An explicit name is
/// forwarded to `grapheme_ui::desktop::run_file`.
fn resolve_run_glyph(
    artifact: &grapheme_artifact::ArtifactEnvelope,
    requested: Option<&str>,
) -> Result<Option<String>, CompilerError> {
    let names: Vec<&str> = artifact
        .payload
        .mir
        .ui_glyphs
        .iter()
        .map(|glyph| glyph.name.as_str())
        .collect();
    let available = names.join(", ");
    match requested {
        Some(name) if names.contains(&name) => Ok(Some(name.to_string())),
        Some(name) => Err(CompilerError::RuntimeError(format!(
            "no UI glyph named '{name}'. Available views: {available}. Pass --glyph <name> to choose one."
        ))),
        None if names.len() <= 1 => Ok(None),
        None => Err(CompilerError::RuntimeError(format!(
            "this file has multiple UI views ({available}) and no --glyph was given. Pass --glyph <name> to choose one."
        ))),
    }
}

/// Open a UI glyph file in a window, in-process, and block until it closes.
///
/// `glyph` is forwarded to grapheme-ui 0.1.0's `desktop::run_file`. `None`
/// mounts the file's only UI glyph.
#[cfg(feature = "ui")]
fn launch_grapheme_ui(file_path: &str, glyph: Option<&str>) -> Result<(), CompilerError> {
    use grapheme_ui::desktop::{RunFileError, run_file};
    run_file(Path::new(file_path), glyph).map_err(|err| match err {
        RunFileError::Load(load) => CompilerError::RuntimeError(load.to_string()),
        RunFileError::Surface(surface) => {
            CompilerError::RuntimeError(format!("failed to open UI glyph: {surface}"))
        }
    })
}

#[cfg(not(feature = "ui"))]
fn launch_grapheme_ui(_file_path: &str, _glyph: Option<&str>) -> Result<(), CompilerError> {
    Err(CompilerError::RuntimeError(UI_FEATURE_MISSING.into()))
}

fn default_run_options() -> RunOptions {
    RunOptions {
        bindings: vec![],
        output_mode: RunOutputMode::Plain,
        native_modules: false,
        initial_state_current: None,
        entrypoint_args: None,
        aot_stage: None,
        strict_stage_b_container_execution: false,
        allow_stage_b_fallback: false,
        stream_steps: false,
        trace_profile: TraceProfile::Lean,
        trace_steps: None,
        trace_projection: None,
        trace_max_string_bytes: None,
        executable_kind_policy_mode: ExecutableKindPolicyMode::Compatibility,
        glyph: None,
    }
}

fn resolve_file_path_arg_or_project_main(
    args: &[String],
    command: &str,
) -> Result<(String, usize), CompilerError> {
    if let Some(first) = args.first()
        && !first.starts_with("--")
    {
        return Ok((first.clone(), 1));
    }

    let main = resolve_project_main_path().map_err(|_| {
        CompilerError::RuntimeError(format!(
            "{command} requires a file path or a project main configured in grapheme.toml"
        ))
    })?;

    Ok((main, 0))
}

fn resolve_project_main_path() -> Result<String, CompilerError> {
    let cwd = env::current_dir()
        .map_err(|e| CompilerError::RuntimeError(format!("resolve current directory: {e}")))?;

    resolve_project_main_path_from_dir(&cwd)
}

fn resolve_project_main_path_from_dir(start_dir: &Path) -> Result<String, CompilerError> {
    let Some((config_path, config)) = discover_project_config(start_dir)? else {
        return Err(CompilerError::RuntimeError(
            "could not find grapheme.toml in current directory or parent directories".to_string(),
        ));
    };

    if config.project.name.trim().is_empty() {
        return Err(CompilerError::RuntimeError(format!(
            "project name in '{}' must not be empty",
            config_path.display()
        )));
    }

    if let Some(schema) = &config.schema
        && schema.trim().is_empty()
    {
        return Err(CompilerError::RuntimeError(format!(
            "'$schema' in '{}' must not be empty",
            config_path.display()
        )));
    }

    if let Some(examples) = &config.examples {
        for (namespace, path) in &examples.namespaces {
            if namespace.trim().is_empty() || path.trim().is_empty() {
                return Err(CompilerError::RuntimeError(format!(
                    "examples.namespaces in '{}' must contain non-empty keys and values",
                    config_path.display()
                )));
            }
        }
    }

    let project_root = config_path
        .parent()
        .ok_or_else(|| CompilerError::RuntimeError("resolve project root".to_string()))?;

    if config.project.main.trim().is_empty() {
        return Err(CompilerError::RuntimeError(format!(
            "project.main is not configured in '{}'",
            config_path.display()
        )));
    }

    enforce_project_glyph_uniqueness(project_root, &config, &config_path)?;

    let main_path = project_root.join(&config.project.main);
    Ok(main_path.to_string_lossy().to_string())
}

fn enforce_project_glyph_uniqueness(
    project_root: &Path,
    config: &GraphemeProjectToml,
    config_path: &Path,
) -> Result<(), CompilerError> {
    let mut scan_roots = BTreeSet::new();
    if !config.project.main.trim().is_empty() {
        scan_roots.insert(project_root.join(&config.project.main));
    }

    if let Some(examples) = &config.examples {
        for path in examples.namespaces.values() {
            scan_roots.insert(project_root.join(path));
        }
    }

    let mut files = BTreeSet::new();
    for root in scan_roots {
        collect_gr_files(&root, &mut files)?;
    }

    let mut glyph_index: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for file in files {
        let source = fs::read_to_string(&file)
            .map_err(|e| CompilerError::RuntimeError(format!("read '{}': {e}", file.display())))?;

        let parsed = grapheme_compiler::parse(&source).map_err(|e| {
            CompilerError::RuntimeError(format!(
                "parse '{}' while validating glyph uniqueness from '{}': {}",
                file.display(),
                config_path.display(),
                e
            ))
        })?;

        for def in parsed.definitions {
            if let Definition::Glyph(glyph) = def {
                glyph_index
                    .entry(glyph.name)
                    .or_default()
                    .push(file.clone());
            }
        }
    }

    let duplicates = glyph_index
        .iter()
        .filter(|(_, files)| files.len() > 1)
        .collect::<Vec<_>>();

    if !duplicates.is_empty() {
        let detail = duplicates
            .into_iter()
            .map(|(glyph, files)| {
                let joined = files
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("glyph '{}' in [{}]", glyph, joined)
            })
            .collect::<Vec<_>>()
            .join("; ");

        return Err(CompilerError::RuntimeError(format!(
            "glyph names must be unique across project main files (from '{}'): {}",
            config_path.display(),
            detail
        )));
    }

    Ok(())
}

fn collect_gr_files(path: &Path, out: &mut BTreeSet<PathBuf>) -> Result<(), CompilerError> {
    if !path.exists() {
        return Ok(());
    }

    if path.is_file() {
        if path.extension().and_then(|ext| ext.to_str()) == Some("gr") {
            out.insert(path.to_path_buf());
        }
        return Ok(());
    }

    let entries = fs::read_dir(path).map_err(|e| {
        CompilerError::RuntimeError(format!("read directory '{}': {e}", path.display()))
    })?;

    for entry in entries {
        let entry = entry.map_err(|e| {
            CompilerError::RuntimeError(format!(
                "read directory entry in '{}': {e}",
                path.display()
            ))
        })?;
        collect_gr_files(&entry.path(), out)?;
    }

    Ok(())
}

fn discover_project_config(
    start_dir: &Path,
) -> Result<Option<(PathBuf, GraphemeProjectToml)>, CompilerError> {
    let mut dir = start_dir.to_path_buf();

    loop {
        let candidate = dir.join("grapheme.toml");
        if candidate.exists() {
            let raw = fs::read_to_string(&candidate).map_err(|e| {
                CompilerError::RuntimeError(format!("read '{}': {e}", candidate.display()))
            })?;

            let config = toml::from_str::<GraphemeProjectToml>(&raw).map_err(|e| {
                CompilerError::RuntimeError(format!("parse '{}': {e}", candidate.display()))
            })?;

            return Ok(Some((candidate, config)));
        }

        if !dir.pop() {
            break;
        }
    }

    Ok(None)
}

fn load_syntax_file(path: &Path) -> Result<SyntaxCatalog, CompilerError> {
    let raw = fs::read_to_string(path).map_err(|err| {
        CompilerError::RuntimeError(format!(
            "could not read syntax file '{}': {err}",
            path.display()
        ))
    })?;
    if path.extension().and_then(|e| e.to_str()) == Some("json") {
        SyntaxCatalog::parse_json(&raw)
    } else {
        Ok(SyntaxCatalog::compile_source(&raw)?.catalog)
    }
}

fn discover_mounted_catalogs_for_file(
    file_path: &str,
) -> Result<mount::MountedCatalogs, CompilerError> {
    let path = Path::new(file_path);
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let start_dir = abs
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let Some((cfg_path, cfg)) = discover_project_config(start_dir)? else {
        let mut syntax_catalog = SyntaxCatalog::empty();
        let local_syntax = start_dir.join("syntax.gr");
        if local_syntax.is_file() && local_syntax != abs {
            syntax_catalog.merge(&load_syntax_file(&local_syntax)?)?;
        }
        return Ok((
            None,
            CapabilityCatalog::empty(),
            syntax_catalog,
            std::sync::Arc::new(mount::MountedExtensionVerifier::builtin_only()),
        ));
    };

    let project_root = cfg_path.parent().unwrap_or(start_dir);
    let (elements, capabilities, mut syntax_catalog, verifier) = if cfg.capabilities.is_empty() {
        (
            None,
            CapabilityCatalog::empty(),
            SyntaxCatalog::empty(),
            std::sync::Arc::new(mount::MountedExtensionVerifier::builtin_only())
                as std::sync::Arc<dyn grapheme_compiler::ExtensionVerifier>,
        )
    } else {
        mount::load_project_mounted_catalogs(project_root, &cfg.capabilities)?
    };

    if let Some(configured) = cfg.project.syntax.as_deref() {
        let syn_path = project_root.join(configured);
        syntax_catalog.merge(&load_syntax_file(&syn_path)?)?;
    } else {
        let default_syntax = project_root.join("syntax.gr");
        if default_syntax.is_file() && default_syntax != abs {
            syntax_catalog.merge(&load_syntax_file(&default_syntax)?)?;
        }
    }

    Ok((elements, capabilities, syntax_catalog, verifier))
}

fn discover_mounted_runtime_for_file(
    file_path: &str,
) -> Result<Option<mount::MountedProjectRuntime>, CompilerError> {
    let path = Path::new(file_path);
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let start_dir = abs
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let Some((cfg_path, cfg)) = discover_project_config(start_dir)? else {
        return Ok(None);
    };
    if cfg.capabilities.is_empty() {
        return Ok(None);
    }
    let project_root = cfg_path.parent().unwrap_or(start_dir);
    let runtime = mount::load_project_mounted_runtime(project_root, &cfg.capabilities)?;
    if runtime.is_empty() {
        Ok(None)
    } else {
        Ok(Some(runtime))
    }
}

fn is_echo_step(op: &str) -> bool {
    op.eq_ignore_ascii_case("echo") || op.eq_ignore_ascii_case("core.echo")
}

fn printable_line_from_json(value: &JsonValue) -> Option<String> {
    if let Some(message) = value.get("message").and_then(|v| v.as_str()) {
        return Some(message.to_string());
    }
    if let Some(text) = value.get("text").and_then(|v| v.as_str()) {
        return Some(text.to_string());
    }
    if let Some(stdout) = value.get("stdout").and_then(|v| v.as_str()) {
        return Some(stdout.to_string());
    }
    value.as_str().map(|s| s.to_string())
}

fn collect_printable_lines_from_json(value: &JsonValue) -> Vec<String> {
    let mut out = Vec::new();
    collect_printable_lines_into(value, &mut out);
    out
}

fn collect_printable_lines_into(value: &JsonValue, out: &mut Vec<String>) {
    if let Some(line) = printable_line_from_json(value) {
        out.push(line);
        return;
    }

    match value {
        JsonValue::Array(items) => {
            for item in items {
                collect_printable_lines_into(item, out);
            }
        }
        JsonValue::Object(map) => {
            if let Some(pipeline) = map.get("pipeline") {
                collect_printable_lines_into(pipeline, out);
            }
        }
        _ => {}
    }
}

fn policy_guard_from_env() -> PolicyGuard {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let allowed_env_vars = match env::var("GRAPHEME_ALLOWED_ENV_VARS") {
        Ok(raw) => raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Err(_) => vec!["*".to_string()],
    };
    let allowed_fs_read_roots = parse_path_roots_env("GRAPHEME_ALLOWED_FS_READ_ROOTS", &cwd);
    let allowed_fs_write_roots = parse_path_roots_env("GRAPHEME_ALLOWED_FS_WRITE_ROOTS", &cwd);

    PolicyGuard {
        allowed_http_domains: parse_csv_env("GRAPHEME_ALLOWED_HTTP_DOMAINS"),
        allowed_tcp_targets: parse_csv_env("GRAPHEME_ALLOWED_TCP_TARGETS"),
        allowed_smtp_domains: parse_csv_env("GRAPHEME_ALLOWED_SMTP_DOMAINS"),
        allowed_secret_names: parse_csv_env("GRAPHEME_ALLOWED_SECRETS"),
        allowed_sql_connections: parse_csv_env("GRAPHEME_ALLOWED_SQL_CONNECTIONS"),
        allowed_surreal_connections: parse_csv_env("GRAPHEME_ALLOWED_SURREAL_CONNECTIONS"),
        allowed_db_read: parse_csv_env("GRAPHEME_ALLOWED_DB_READ"),
        allowed_db_write: parse_csv_env("GRAPHEME_ALLOWED_DB_WRITE"),
        allowed_env_vars,
        project_root: Some(cwd),
        allowed_fs_read_roots,
        allowed_fs_write_roots,
        ..PolicyGuard::default()
    }
}

fn parse_path_roots_env(var: &str, default_root: &Path) -> Vec<PathBuf> {
    match env::var(var) {
        Ok(raw) => raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect(),
        Err(_) => vec![default_root.to_path_buf()],
    }
}

fn parse_csv_env(var: &str) -> Vec<String> {
    env::var(var)
        .ok()
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

fn parse_optional_usize_env(var: &str) -> Result<(bool, Option<usize>), String> {
    let Some(raw) = env::var(var).ok() else {
        return Ok((false, None));
    };

    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("unbounded") {
        return Ok((true, None));
    }

    trimmed
        .parse::<usize>()
        .map(|value| (true, Some(value)))
        .map_err(|_| format!("{var} must be an integer or 'none'"))
}

fn parse_run_args(args: &[String]) -> Result<(String, RunOptions), CompilerError> {
    let mut run_options = default_run_options();
    let mut file_path = None;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--glyph" => {
                let name = args.get(i + 1).ok_or_else(|| {
                    CompilerError::RuntimeError("--glyph requires a view name".to_string())
                })?;
                if name.is_empty() || name.starts_with('-') {
                    return Err(CompilerError::RuntimeError(
                        "--glyph requires a view name".to_string(),
                    ));
                }
                if run_options.glyph.is_some() {
                    return Err(CompilerError::RuntimeError(
                        "--glyph was given more than once".to_string(),
                    ));
                }
                run_options.glyph = Some(name.clone());
                i += 2;
            }
            "--bind" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--bind requires module=path".to_string(),
                    ));
                }

                let value = &args[i + 1];
                let (module, path) = value.split_once('=').ok_or_else(|| {
                    CompilerError::RuntimeError(format!(
                        "invalid --bind format '{}', expected module=path",
                        value
                    ))
                })?;

                run_options
                    .bindings
                    .push((module.to_lowercase(), PathBuf::from(path)));
                i += 2;
            }
            "--json" => {
                run_options.output_mode = RunOutputMode::Json;
                i += 1;
            }
            "--native-modules" => {
                run_options.native_modules = true;
                i += 1;
            }
            "--state-json" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--state-json requires a JSON value".to_string(),
                    ));
                }
                if run_options.initial_state_current.is_some() {
                    return Err(CompilerError::RuntimeError(
                        "initial state already set; use only one of --state-json or --state-file"
                            .to_string(),
                    ));
                }

                run_options.initial_state_current =
                    Some(parse_json_value_flag("--state-json", &args[i + 1])?);
                i += 2;
            }
            "--state-file" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--state-file requires a path to a JSON file".to_string(),
                    ));
                }
                if run_options.initial_state_current.is_some() {
                    return Err(CompilerError::RuntimeError(
                        "initial state already set; use only one of --state-json or --state-file"
                            .to_string(),
                    ));
                }

                let path = &args[i + 1];
                let raw = fs::read_to_string(path).map_err(|e| {
                    CompilerError::RuntimeError(format!("--state-file could not read {path}: {e}"))
                })?;
                run_options.initial_state_current =
                    Some(parse_json_value_flag("--state-file", &raw)?);
                i += 2;
            }
            "--args-json" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--args-json requires a JSON object value".to_string(),
                    ));
                }
                if run_options.entrypoint_args.is_some() {
                    return Err(CompilerError::RuntimeError(
                        "entrypoint args already set; use --args-json once".to_string(),
                    ));
                }
                let value = parse_json_value_flag("--args-json", &args[i + 1])?;
                if !value.is_object() {
                    return Err(CompilerError::RuntimeError(
                        "--args-json must be a JSON object".to_string(),
                    ));
                }
                run_options.entrypoint_args = Some(value);
                i += 2;
            }
            "--aot-stage" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--aot-stage requires stage_a|stage_b".to_string(),
                    ));
                }

                run_options.aot_stage = Some(parse_aot_stage_selection(&args[i + 1])?);
                i += 2;
            }
            "--strict-stage-b" => {
                run_options.strict_stage_b_container_execution = true;
                i += 1;
            }
            "--allow-stage-b-fallback" => {
                run_options.allow_stage_b_fallback = true;
                i += 1;
            }
            "--stream-steps" => {
                run_options.stream_steps = true;
                i += 1;
            }
            "--trace-profile" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--trace-profile requires lean|debug".to_string(),
                    ));
                }

                run_options.trace_profile = parse_trace_profile(&args[i + 1])?;
                i += 2;
            }
            "--trace-steps" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--trace-steps requires an integer >= 0".to_string(),
                    ));
                }

                run_options.trace_steps = Some(parse_usize_flag("--trace-steps", &args[i + 1])?);
                i += 2;
            }
            "--trace-projection" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--trace-projection requires minimal|full".to_string(),
                    ));
                }

                run_options.trace_projection = Some(parse_trace_projection(&args[i + 1])?);
                i += 2;
            }
            "--trace-max-string-bytes" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--trace-max-string-bytes requires an integer >= 0".to_string(),
                    ));
                }

                run_options.trace_max_string_bytes =
                    Some(parse_usize_flag("--trace-max-string-bytes", &args[i + 1])?);
                i += 2;
            }
            "--type-policy" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--type-policy requires warn|strict".to_string(),
                    ));
                }

                run_options.executable_kind_policy_mode =
                    parse_executable_kind_policy_mode("--type-policy", &args[i + 1])?;
                i += 2;
            }
            other if other.starts_with('-') => {
                return Err(CompilerError::RuntimeError(format!(
                    "unknown run flag '{}'",
                    other
                )));
            }
            other => {
                if file_path.is_some() {
                    return Err(CompilerError::RuntimeError(format!(
                        "unexpected argument '{}'",
                        other
                    )));
                }
                file_path = Some(other.to_string());
                i += 1;
            }
        }
    }

    let file_path = match file_path {
        Some(path) => path,
        None => resolve_project_main_path().map_err(|_| {
            CompilerError::RuntimeError(
                "run requires a file path or a project main configured in grapheme.toml"
                    .to_string(),
            )
        })?,
    };

    Ok((file_path, run_options))
}

fn trace_policy_from_run_options(run_options: &RunOptions) -> TracePolicy {
    let mut policy = match run_options.trace_profile {
        TraceProfile::Lean => TracePolicy::lean_default(),
        TraceProfile::Debug => TracePolicy::debug_default(),
    };

    if let Some(steps) = run_options.trace_steps {
        policy.max_pipeline_steps = steps;
    }
    if let Some(projection) = run_options.trace_projection.clone() {
        policy.projection = projection;
    }
    if let Some(max_string_bytes) = run_options.trace_max_string_bytes {
        policy.max_string_bytes = max_string_bytes;
    }

    policy
}

fn parse_trace_profile(value: &str) -> Result<TraceProfile, CompilerError> {
    match value {
        "lean" => Ok(TraceProfile::Lean),
        "debug" => Ok(TraceProfile::Debug),
        _ => Err(CompilerError::RuntimeError(format!(
            "invalid --trace-profile '{}', expected lean|debug",
            value
        ))),
    }
}

fn parse_trace_projection(value: &str) -> Result<TraceProjection, CompilerError> {
    match value {
        "minimal" => Ok(TraceProjection::Minimal),
        "full" => Ok(TraceProjection::Full),
        _ => Err(CompilerError::RuntimeError(format!(
            "invalid --trace-projection '{}', expected minimal|full",
            value
        ))),
    }
}

fn parse_aot_stage_selection(value: &str) -> Result<AotStageSelection, CompilerError> {
    match value {
        "stage_a" => Ok(AotStageSelection::StageA),
        "stage_b" => Ok(AotStageSelection::StageB),
        _ => Err(CompilerError::RuntimeError(format!(
            "invalid --aot-stage '{}', expected stage_a|stage_b",
            value
        ))),
    }
}

fn parse_executable_kind_policy_mode(
    flag: &str,
    value: &str,
) -> Result<ExecutableKindPolicyMode, CompilerError> {
    match value {
        "warn" => Ok(ExecutableKindPolicyMode::Compatibility),
        "strict" => Ok(ExecutableKindPolicyMode::StrictMutationOnly),
        _ => Err(CompilerError::RuntimeError(format!(
            "invalid {} '{}', expected warn|strict",
            flag, value
        ))),
    }
}

fn resolve_stage_b_strict_mode(run_options: &RunOptions) -> bool {
    let stage_b_selected = matches!(run_options.aot_stage, Some(AotStageSelection::StageB));
    run_options.strict_stage_b_container_execution
        || (stage_b_selected && !run_options.allow_stage_b_fallback)
}

fn parse_usize_flag(flag: &str, value: &str) -> Result<usize, CompilerError> {
    value.parse::<usize>().map_err(|_| {
        CompilerError::RuntimeError(format!(
            "invalid {} value '{}', expected integer >= 0",
            flag, value
        ))
    })
}

fn parse_json_value_flag(flag: &str, value: &str) -> Result<JsonValue, CompilerError> {
    serde_json::from_str(value).map_err(|e| {
        CompilerError::RuntimeError(format!(
            "{flag} requires valid JSON (example: '{{\"user\":\"alice\"}}'): {e}"
        ))
    })
}

fn emit_parse_cmd(args: &[String]) -> Result<(), CompilerError> {
    let (file_path, consumed) = resolve_file_path_arg_or_project_main(args, "parse")?;
    let mut output_mode = DiscoveryOutputMode::Yaml;

    for flag in &args[consumed..] {
        if let Some(mode) = parse_structured_output_flag(flag) {
            output_mode = mode;
            continue;
        }

        return Err(CompilerError::RuntimeError(format!(
            "unknown parse flag '{}'",
            flag
        )));
    }

    emit_parse(&file_path, output_mode)
}

fn emit_parse(file_path: &str, output_mode: DiscoveryOutputMode) -> Result<(), CompilerError> {
    let source = read_source(file_path)?;
    let program = grapheme_compiler::parse(&source)?;
    print_discovery(&program, output_mode)?;
    Ok(())
}

/// `grapheme session <file.gr> [--invoke|--query Name[:<json-args>] | --render View |
/// --mount [Glyph] | --action <id|id:<json-object>> ...]`: opens a headless store session, runs
/// store mutations, queries, view renders / UI glyph mounts and actions in
/// order, and prints every committed revision, query results, renders, app
/// snapshots and each store's final snapshot as JSON.
fn emit_session_cmd(args: &[String]) -> Result<(), CompilerError> {
    let (file_path, consumed) = resolve_file_path_arg_or_project_main(args, "session")?;
    let mut invokes = Vec::new();
    let mut element_catalog = None;
    let mut i = consumed;
    while i < args.len() {
        match args[i].as_str() {
            flag @ ("--invoke" | "--query") => {
                let is_query = flag == "--query";
                let spec = args.get(i + 1).ok_or_else(|| {
                    CompilerError::RuntimeError(format!("{flag} requires Name[:<json-args>]"))
                })?;
                let (name, payload) = match spec.split_once(':') {
                    Some((name, raw)) => {
                        let value: JsonValue = serde_json::from_str(raw).map_err(|e| {
                            CompilerError::RuntimeError(format!(
                                "{flag} {name}: args must be a JSON object: {e}"
                            ))
                        })?;
                        if !value.is_object() {
                            return Err(CompilerError::RuntimeError(format!(
                                "{flag} {name}: args must be a JSON object"
                            )));
                        }
                        (name.to_string(), Some(value))
                    }
                    None => (spec.clone(), None),
                };
                invokes.push((if is_query { "query" } else { "invoke" }, name, payload));
                i += 2;
            }
            "--render" => {
                let value = args.get(i + 1).ok_or_else(|| {
                    CompilerError::RuntimeError("--render requires a view name".to_string())
                })?;
                invokes.push(("render", value.clone(), None));
                i += 2;
            }
            "--action" => {
                let spec = args.get(i + 1).ok_or_else(|| {
                    CompilerError::RuntimeError(
                        "--action requires an action id or id:<json-object>".to_string(),
                    )
                })?;
                // Payload starts at `:{` so `expose:Name` and `view/key#event@n`
                // stay intact; only `id:{"…"}` splits.
                let (id, payload) = if let Some(idx) = spec.find(":{") {
                    let id = &spec[..idx];
                    let raw = &spec[idx + 1..];
                    let value: JsonValue = serde_json::from_str(raw).map_err(|e| {
                        CompilerError::RuntimeError(format!(
                            "--action {id}: payload must be a JSON object: {e}"
                        ))
                    })?;
                    if !value.is_object() {
                        return Err(CompilerError::RuntimeError(format!(
                            "--action {id}: payload must be a JSON object"
                        )));
                    }
                    (id.to_string(), Some(value))
                } else {
                    (spec.clone(), None)
                };
                invokes.push(("action", id, payload));
                i += 2;
            }
            "--mount" => {
                // Optional glyph name; omit to mount the program's sole UI glyph.
                let name = args.get(i + 1).filter(|v| !v.starts_with("--")).cloned();
                if name.is_some() {
                    i += 2;
                } else {
                    i += 1;
                }
                invokes.push(("mount", name.unwrap_or_default(), None));
            }
            "--json" => i += 1,
            "--catalog" => {
                element_catalog = Some(load_element_catalog(catalog_path(args, i)?)?);
                i += 2;
            }
            other => {
                return Err(CompilerError::RuntimeError(format!(
                    "unknown session option '{other}'"
                )));
            }
        }
    }

    let source = read_source(&file_path)?;
    let (mounted_elements, mounted_capabilities, mounted_syntax, mounted_verifier) =
        discover_mounted_catalogs_for_file(&file_path)?;
    let mut engine_builder = GraphemeEngine::builder();
    let mut compile_opts = grapheme_compiler::CompileOptions {
        source_path: Some(PathBuf::from(&file_path)),
        capability_catalog: mounted_capabilities,
        syntax_catalog: mounted_syntax,
        extension_verifier: Some(mounted_verifier),
        ..grapheme_compiler::CompileOptions::default()
    };
    if let Some(catalog) = element_catalog.or(mounted_elements) {
        compile_opts.element_catalog = catalog;
    }
    engine_builder = engine_builder.with_compiler_options(CompilerOptions {
        compile_options: compile_opts,
        ..CompilerOptions::default()
    });
    let engine = engine_builder.build();
    let sdk_error = |e: grapheme_sdk::GraphemeSdkError| CompilerError::RuntimeError(e.to_string());
    let mut session = engine.store_session(&source).map_err(sdk_error)?;
    let mut queries = Vec::new();
    let mut renders = Vec::new();
    let mut apps = Vec::new();
    // The session keeps only its latest revisions, so collect them as they commit.
    let mut revisions = Vec::new();
    let mut seen = BTreeMap::new();
    for (kind, name, payload) in invokes {
        match kind {
            "query" => {
                let result = session.query(&name, payload).map_err(sdk_error)?;
                queries.push(json!({"query": name, "result": result}));
            }
            "render" => renders.push(json!(session.render(&name).map_err(sdk_error)?)),
            "mount" => {
                let glyph = if name.is_empty() {
                    None
                } else {
                    Some(name.as_str())
                };
                apps.push(json!(session.mount(glyph).map_err(sdk_error)?));
            }
            "action" => {
                session.invoke_action(&name, payload).map_err(sdk_error)?;
            }
            _ => {
                session.invoke(&name, payload).map_err(sdk_error)?;
            }
        }
        collect_new_revisions(&session, &mut seen, &mut revisions);
    }
    let mut stores = serde_json::Map::new();
    for store in session.store_names() {
        let snapshot = session.snapshot(&store).map_err(sdk_error)?;
        stores.insert(
            store.clone(),
            json!({"revision": session.revision(&store), "fields": snapshot}),
        );
    }
    let mut out = json!({"revisions": revisions, "stores": stores});
    if !queries.is_empty() {
        out["queries"] = JsonValue::Array(queries);
    }
    if !renders.is_empty() {
        out["renders"] = JsonValue::Array(renders);
    }
    if !apps.is_empty() {
        out["apps"] = JsonValue::Array(apps);
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&out)
            .map_err(|e| CompilerError::RuntimeError(e.to_string()))?
    );
    Ok(())
}

/// Append the revisions committed since the last call, per store.
fn collect_new_revisions(
    session: &grapheme_sdk::GraphemeStoreSession,
    seen: &mut BTreeMap<String, u64>,
    out: &mut Vec<grapheme_runtime::StoreRevision>,
) {
    for revision in session.revisions() {
        let last = seen.entry(revision.store.clone()).or_insert(0);
        if revision.revision > *last {
            *last = revision.revision;
            out.push(revision);
        }
    }
}

fn catalog_path(args: &[String], index: usize) -> Result<&str, CompilerError> {
    args.get(index + 1).map(String::as_str).ok_or_else(|| {
        CompilerError::RuntimeError("--catalog requires a path to a JSON catalog".to_string())
    })
}

fn load_element_catalog(path: &str) -> Result<ElementCatalog, CompilerError> {
    let raw = fs::read_to_string(path).map_err(|err| {
        CompilerError::RuntimeError(format!("--catalog could not read {path}: {err}"))
    })?;
    ElementCatalog::parse(&raw)
        .map_err(|err| CompilerError::RuntimeError(format!("--catalog {path}: {err}")))
}

fn emit_compile_cmd(args: &[String]) -> Result<(), CompilerError> {
    let (file_path, consumed) = resolve_file_path_arg_or_project_main(args, "compile")?;
    let mut emit_target = "mir".to_string();
    let mut aot_stage = AotStageSelection::StageA;
    let mut output_mode = DiscoveryOutputMode::Yaml;
    let mut executable_kind_policy_mode = ExecutableKindPolicyMode::Compatibility;
    let mut element_catalog = None;
    let mut explicit_syntax_paths: Vec<String> = Vec::new();
    let mut llvm_entry: Option<String> = None;
    let mut i = consumed;
    while i < args.len() {
        if let Some(mode) = parse_structured_output_flag(&args[i]) {
            output_mode = mode;
            i += 1;
            continue;
        }

        if let Some(val) = args[i].strip_prefix("--emit=") {
            emit_target = val.to_string();
            i += 1;
            continue;
        }
        if let Some(val) = args[i].strip_prefix("--entry=") {
            llvm_entry = Some(val.to_string());
            i += 1;
            continue;
        }
        if let Some(val) = args[i].strip_prefix("--syntax=") {
            explicit_syntax_paths.push(val.to_string());
            i += 1;
            continue;
        }

        match args[i].as_str() {
            "--emit" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--emit requires a value".to_string(),
                    ));
                }
                emit_target = args[i + 1].clone();
                i += 2;
            }
            "--entry" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--entry requires a function name".to_string(),
                    ));
                }
                llvm_entry = Some(args[i + 1].clone());
                i += 2;
            }
            "--aot-stage" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--aot-stage requires stage_a|stage_b".to_string(),
                    ));
                }

                aot_stage = parse_aot_stage_selection(&args[i + 1])?;
                i += 2;
            }
            "--type-policy" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--type-policy requires warn|strict".to_string(),
                    ));
                }

                executable_kind_policy_mode =
                    parse_executable_kind_policy_mode("--type-policy", &args[i + 1])?;
                i += 2;
            }
            "--catalog" => {
                element_catalog = Some(load_element_catalog(catalog_path(args, i)?)?);
                i += 2;
            }
            "--syntax" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--syntax requires a path to syntax.gr or syntax.catalog.json".to_string(),
                    ));
                }
                explicit_syntax_paths.push(args[i + 1].clone());
                i += 2;
            }
            flag => {
                return Err(CompilerError::RuntimeError(format!(
                    "unknown compile flag '{}'",
                    flag
                )));
            }
        }
    }

    let source = read_source(&file_path)?;
    if emit_target == "llvm" {
        let main_mode = resolve_llvm_main_mode(&source, llvm_entry.as_deref());
        let ir = compile_file_to_llvm_ir(&file_path, &source, &main_mode)?;
        print!("{ir}");
        return Ok(());
    }

    let (mounted_elements, mounted_capabilities, mut mounted_syntax, mounted_verifier) =
        discover_mounted_catalogs_for_file(&file_path)?;
    for syn_path in &explicit_syntax_paths {
        mounted_syntax.merge(&load_syntax_file(Path::new(syn_path))?)?;
    }
    let compiler_options = CompilerOptions {
        compile_options: grapheme_compiler::CompileOptions {
            executable_kind_policy_mode,
            element_catalog: element_catalog
                .or(mounted_elements)
                .unwrap_or_else(ElementCatalog::builtin),
            capability_catalog: mounted_capabilities,
            syntax_catalog: mounted_syntax,
            extension_verifier: Some(mounted_verifier),
            source_path: Some(PathBuf::from(&file_path)),
            ..grapheme_compiler::CompileOptions::default()
        },
        ..CompilerOptions::default()
    };
    let compiled = Compiler::compile_source(&source, compiler_options)?;
    let compilation = compiled.compilation;

    if emit_target != "aot" && aot_stage != AotStageSelection::StageA {
        return Err(CompilerError::RuntimeError(
            "--aot-stage is only valid when --emit aot".to_string(),
        ));
    }

    match emit_target.as_str() {
        "ast" => print_discovery(&compilation.ast, output_mode)?,
        "hir" => print_discovery(&compilation.hir, output_mode)?,
        "mir" => print_discovery(&compilation.mir, output_mode)?,
        "view-ir" => print_discovery(
            &grapheme_artifact::view_ir_document(&compilation.mir.views),
            output_mode,
        )?,
        "data-ir" => print_discovery(
            &grapheme_artifact::data_ir_document(
                &compilation.mir.databases,
                &compilation.mir.functions,
            ),
            output_mode,
        )?,
        "ext-ir" => print_discovery(
            &grapheme_artifact::ext_ir_document(&compilation.mir.extensions),
            output_mode,
        )?,
        "artifact" => {
            print_discovery(&compiled.artifact, output_mode)?;
        }
        "aot" => {
            let stage_a = grapheme_artifact::build_aot_from_artifact(&compiled.artifact)
                .map_err(|e| CompilerError::ArtifactEmitError(e.to_string()))?;
            let aot = match aot_stage {
                AotStageSelection::StageA => stage_a,
                AotStageSelection::StageB => {
                    let imports = stage_b_default_imports();
                    grapheme_artifact::build_stage_b_container_from_aot(
                        &stage_a,
                        stage_b_default_workflow_wasm().as_slice(),
                        &imports,
                    )
                    .map_err(|e| CompilerError::ArtifactEmitError(e.to_string()))?
                }
            };
            print_discovery(&aot, output_mode)?;
        }
        other => {
            return Err(CompilerError::RuntimeError(format!(
                "unsupported emit target '{}'; expected ast|hir|mir|view-ir|data-ir|ext-ir|artifact|aot|llvm",
                other
            )));
        }
    }

    Ok(())
}

fn locate_self_hosted_compiler_root() -> Result<PathBuf, CompilerError> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(env_root) = env::var("GRAPHEME_ROOT") {
        candidates.push(PathBuf::from(env_root));
    }
    if let Ok(cwd) = env::current_dir() {
        let mut cur = Some(cwd.as_path());
        while let Some(dir) = cur {
            candidates.push(dir.to_path_buf());
            cur = dir.parent();
        }
    }
    if let Ok(exe) = env::current_exe() {
        let mut cur = exe.parent();
        while let Some(dir) = cur {
            candidates.push(dir.to_path_buf());
            cur = dir.parent();
        }
    }
    if let Some(workspace_root) = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
    {
        candidates.push(workspace_root.to_path_buf());
    }
    for cand in candidates {
        if cand.join("compiler/llvm.gr").is_file()
            && cand.join("runtime/grapheme_llvm_rt.c").is_file()
        {
            return Ok(cand);
        }
    }
    Err(CompilerError::RuntimeError(
        "could not locate self-hosted LLVM backend (compiler/llvm.gr and runtime/grapheme_llvm_rt.c); set GRAPHEME_ROOT"
            .to_string(),
    ))
}

fn resolve_llvm_main_mode(source: &str, entry: Option<&str>) -> String {
    match entry {
        Some("none") | Some("") => String::new(),
        Some(name) => format!("run:{name}"),
        None => {
            if source.contains("query Main(") || source.contains("action Main(") {
                "run:Main".to_string()
            } else {
                String::new()
            }
        }
    }
}

fn source_needs_module_graph(source: &str) -> Result<bool, CompilerError> {
    let program = parser::parse(source)?;
    Ok(program
        .imports
        .iter()
        .any(|imp| is_file_import_path(&imp.path)))
}

fn load_native_emit_sources(file_path: &str, source: &str) -> Result<Vec<String>, CompilerError> {
    if !source_needs_module_graph(source)? {
        return Ok(vec![source.to_string()]);
    }
    let path = PathBuf::from(file_path);
    let resolver = FsModuleResolver::for_file(&path);
    let root_id = path.to_string_lossy().replace('\\', "/");
    let graph = load_module_graph(source, Some(&root_id), Some(std::sync::Arc::new(resolver)))
        .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;
    flatten_sources_for_self_hosted(&graph).map_err(|e| CompilerError::RuntimeError(e.to_string()))
}

fn compile_file_to_llvm_ir(
    file_path: &str,
    source: &str,
    main_mode: &str,
) -> Result<String, CompilerError> {
    let sources = load_native_emit_sources(file_path, source)?;
    compile_modules_to_llvm_ir(&sources, main_mode)
}

fn compile_modules_to_llvm_ir(
    sources: &[String],
    main_mode: &str,
) -> Result<String, CompilerError> {
    let root = locate_self_hosted_compiler_root()?;
    let llvm_gr = root.join("compiler/llvm.gr");
    let sources_owned = sources.to_vec();
    let mode_owned = main_mode.to_string();

    std::thread::Builder::new()
        .name("grapheme-llvm-emit".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || -> Result<String, CompilerError> {
            let engine = GraphemeEngine::builder().build();
            let comp = engine
                .compile_file_for_eval(&llvm_gr)
                .map_err(|e| CompilerError::RuntimeError(format!("load compiler/llvm.gr: {e}")))?;
            let out = engine
                .eval_statement_op(
                    &comp,
                    "CompileModulesToLlvm",
                    &json!({ "sources": sources_owned, "main_mode": mode_owned }),
                )
                .map_err(|e| CompilerError::RuntimeError(format!("LLVM codegen failed: {e}")))?;

            let mut errs: Vec<String> = Vec::new();
            for key in ["parse_errors", "type_errors", "ownership_errors"] {
                if let Some(arr) = out.get(key).and_then(JsonValue::as_array) {
                    for diag in arr {
                        let code = diag
                            .get("code")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("error");
                        let msg = diag
                            .get("message")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("unknown diagnostic");
                        errs.push(format!("{code}: {msg}"));
                    }
                }
            }
            if !errs.is_empty() {
                return Err(CompilerError::RuntimeError(format!(
                    "LLVM compilation failed:\n  {}",
                    errs.join("\n  ")
                )));
            }
            out.get("llvm_ir")
                .and_then(JsonValue::as_str)
                .map(ToOwned::to_owned)
                .ok_or_else(|| {
                    CompilerError::RuntimeError(
                        "LLVM codegen returned missing 'llvm_ir' field".to_string(),
                    )
                })
        })
        .map_err(|e| CompilerError::RuntimeError(format!("spawn LLVM compiler thread: {e}")))?
        .join()
        .map_err(|_| CompilerError::RuntimeError("LLVM compiler thread panicked".to_string()))?
}

fn emit_build_cmd(args: &[String]) -> Result<(), CompilerError> {
    let (file_path, consumed) = resolve_file_path_arg_or_project_main(args, "build")?;
    let mut emit_target = "aot".to_string();
    let mut aot_stage = AotStageSelection::StageB;
    let mut output_mode = DiscoveryOutputMode::Json;
    let mut output_path: Option<PathBuf> = None;
    let mut element_catalog = None;
    let mut llvm_entry: Option<String> = None;
    let mut explicit_syntax_paths: Vec<String> = Vec::new();
    let mut i = consumed;
    while i < args.len() {
        if let Some(mode) = parse_structured_output_flag(&args[i]) {
            output_mode = mode;
            i += 1;
            continue;
        }

        if let Some(val) = args[i].strip_prefix("--emit=") {
            emit_target = val.to_string();
            i += 1;
            continue;
        }
        if let Some(val) = args[i].strip_prefix("--entry=") {
            llvm_entry = Some(val.to_string());
            i += 1;
            continue;
        }
        if let Some(val) = args[i].strip_prefix("--syntax=") {
            explicit_syntax_paths.push(val.to_string());
            i += 1;
            continue;
        }

        match args[i].as_str() {
            "--emit" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--emit requires aot|llvm|native".to_string(),
                    ));
                }
                emit_target = args[i + 1].clone();
                i += 2;
            }
            "--entry" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--entry requires a function name".to_string(),
                    ));
                }
                llvm_entry = Some(args[i + 1].clone());
                i += 2;
            }
            "--aot-stage" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--aot-stage requires stage_a|stage_b".to_string(),
                    ));
                }
                aot_stage = parse_aot_stage_selection(&args[i + 1])?;
                i += 2;
            }
            "--out" | "-o" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--out requires a path".to_string(),
                    ));
                }
                output_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--catalog" => {
                element_catalog = Some(load_element_catalog(catalog_path(args, i)?)?);
                i += 2;
            }
            "--syntax" => {
                if i + 1 >= args.len() {
                    return Err(CompilerError::RuntimeError(
                        "--syntax requires a path to syntax.gr or syntax.catalog.json".to_string(),
                    ));
                }
                explicit_syntax_paths.push(args[i + 1].clone());
                i += 2;
            }
            other => {
                return Err(CompilerError::RuntimeError(format!(
                    "unknown build flag '{}'",
                    other
                )));
            }
        }
    }

    let source = read_source(&file_path)?;

    if emit_target == "llvm" || emit_target == "native" {
        let main_mode = resolve_llvm_main_mode(&source, llvm_entry.as_deref());
        let ir = compile_file_to_llvm_ir(&file_path, &source, &main_mode)?;
        if emit_target == "llvm" {
            let out_path = output_path.unwrap_or_else(|| PathBuf::from(format!("{file_path}.ll")));
            if let Some(parent) = out_path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent).map_err(|e| {
                    CompilerError::RuntimeError(format!(
                        "create output directory '{}': {e}",
                        parent.display()
                    ))
                })?;
            }
            fs::write(&out_path, ir).map_err(|e| {
                CompilerError::RuntimeError(format!("write LLVM IR '{}': {e}", out_path.display()))
            })?;
            println!("Built {}", out_path.display());
            return Ok(());
        }

        let root = locate_self_hosted_compiler_root()?;
        let rt_c = root.join("runtime/grapheme_llvm_rt.c");
        let default_bin = Path::new(&file_path).with_extension("");
        let out_path = output_path.unwrap_or(default_bin);
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                CompilerError::RuntimeError(format!(
                    "create output directory '{}': {e}",
                    parent.display()
                ))
            })?;
        }
        let tmp_ll = env::temp_dir().join(format!("grapheme_build_{}.ll", process::id()));
        fs::write(&tmp_ll, ir)
            .map_err(|e| CompilerError::RuntimeError(format!("write temporary LLVM IR: {e}")))?;
        let clang_out = Command::new("clang")
            .arg("-O2")
            .arg("-Wno-override-module")
            .arg(&tmp_ll)
            .arg(&rt_c)
            .arg("-o")
            .arg(&out_path)
            .output()
            .map_err(|e| {
                let _ = fs::remove_file(&tmp_ll);
                CompilerError::RuntimeError(format!("invoke clang: {e}"))
            })?;
        let _ = fs::remove_file(&tmp_ll);
        if !clang_out.status.success() {
            return Err(CompilerError::RuntimeError(format!(
                "clang failed:\n{}",
                String::from_utf8_lossy(&clang_out.stderr)
            )));
        }
        println!("Built {}", out_path.display());
        return Ok(());
    }

    if emit_target != "aot" {
        return Err(CompilerError::RuntimeError(format!(
            "unsupported build --emit target '{}'; expected aot|llvm|native",
            emit_target
        )));
    }

    let (mounted_elements, mounted_capabilities, mut mounted_syntax, mounted_verifier) =
        discover_mounted_catalogs_for_file(&file_path)?;
    for syn_path in &explicit_syntax_paths {
        mounted_syntax.merge(&load_syntax_file(Path::new(syn_path))?)?;
    }
    let compiler_options = CompilerOptions {
        compile_options: grapheme_compiler::CompileOptions {
            element_catalog: element_catalog
                .or(mounted_elements)
                .unwrap_or_else(ElementCatalog::builtin),
            capability_catalog: mounted_capabilities,
            syntax_catalog: mounted_syntax,
            extension_verifier: Some(mounted_verifier),
            source_path: Some(PathBuf::from(&file_path)),
            ..grapheme_compiler::CompileOptions::default()
        },
        ..CompilerOptions::default()
    };
    let artifact = Compiler::compile_source(&source, compiler_options)?.artifact;
    let stage_a = grapheme_artifact::build_aot_from_artifact(&artifact)
        .map_err(|e| CompilerError::ArtifactEmitError(e.to_string()))?;
    let aot = match aot_stage {
        AotStageSelection::StageA => stage_a,
        AotStageSelection::StageB => {
            let imports = stage_b_default_imports();
            grapheme_artifact::build_stage_b_container_from_aot(
                &stage_a,
                stage_b_default_workflow_wasm().as_slice(),
                &imports,
            )
            .map_err(|e| CompilerError::ArtifactEmitError(e.to_string()))?
        }
    };

    let output = format_discovery(&aot, output_mode)?;
    let out_path =
        output_path.unwrap_or_else(|| default_build_output_path(&file_path, output_mode));
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            CompilerError::RuntimeError(format!(
                "create output directory '{}': {e}",
                parent.display()
            ))
        })?;
    }
    fs::write(&out_path, output).map_err(|e| {
        CompilerError::RuntimeError(format!("write build output '{}': {e}", out_path.display()))
    })?;

    let manifest = build_manifest_from_aot(&file_path, &out_path, aot_stage, &aot);
    let manifest_path = default_build_manifest_path(&out_path);
    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| CompilerError::RuntimeError(format!("serialize build manifest: {e}")))?;
    fs::write(&manifest_path, manifest_json).map_err(|e| {
        CompilerError::RuntimeError(format!(
            "write build manifest '{}': {e}",
            manifest_path.display()
        ))
    })?;

    println!("Built {}", out_path.display());
    println!("Built {}", manifest_path.display());
    Ok(())
}

fn default_build_output_path(file_path: &str, mode: DiscoveryOutputMode) -> PathBuf {
    let ext = match mode {
        DiscoveryOutputMode::Json => "json",
        DiscoveryOutputMode::Yaml => "yaml",
    };
    PathBuf::from(format!("{file_path}.aot.{ext}"))
}

fn default_build_manifest_path(output_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.manifest.json", output_path.display()))
}

fn build_manifest_from_aot(
    source: &str,
    output_path: &Path,
    stage: AotStageSelection,
    aot: &grapheme_artifact::AotEnvelope,
) -> AotBuildManifest {
    AotBuildManifest {
        source: source.to_string(),
        output: output_path.display().to_string(),
        stage: match stage {
            AotStageSelection::StageA => "stage_a".to_string(),
            AotStageSelection::StageB => "stage_b".to_string(),
        },
        aot_id: aot.aot_id.clone(),
        runtime_contract: aot.compatibility.runtime_contract.clone(),
        host_interface_id: aot.payload.host_interface_id.clone(),
    }
}

fn read_source(path: &str) -> Result<String, CompilerError> {
    fs::read_to_string(path)
        .map_err(|e| CompilerError::RuntimeError(format!("error reading {path}: {e}")))
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<(), CompilerError> {
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| CompilerError::RuntimeError(format!("serialize output: {e}")))?;
    println!("{json}");
    Ok(())
}

fn format_discovery<T: serde::Serialize>(
    value: &T,
    mode: DiscoveryOutputMode,
) -> Result<String, CompilerError> {
    match mode {
        DiscoveryOutputMode::Json => serde_json::to_string_pretty(value)
            .map_err(|e| CompilerError::RuntimeError(format!("serialize output: {e}"))),
        DiscoveryOutputMode::Yaml => serde_yaml::to_string(value)
            .map_err(|e| CompilerError::RuntimeError(format!("serialize output: {e}"))),
    }
}

fn print_discovery<T: serde::Serialize>(
    value: &T,
    mode: DiscoveryOutputMode,
) -> Result<(), CompilerError> {
    let output = format_discovery(value, mode)?;
    print!("{output}");
    Ok(())
}

fn cli_version_line() -> String {
    format!("grapheme-cli {}", env!("CARGO_PKG_VERSION"))
}

fn print_usage() {
    eprintln!("usage:");
    eprintln!("  grapheme --help");
    eprintln!("  grapheme --version");
    eprintln!("  grapheme                    # run project main from grapheme.toml");
    eprintln!("  grapheme <file.gr>");
    eprintln!("  grapheme parse [<file.gr>] [--yaml|--json]");
    eprintln!(
        "  grapheme compile [<file.gr>] [--emit ast|hir|mir|view-ir|data-ir|ext-ir|artifact|aot|llvm] [--entry <Fn>] [--aot-stage stage_a|stage_b] [--type-policy warn|strict] [--catalog file.json] [--syntax file.gr|file.json] [--yaml|--json]"
    );
    eprintln!(
        "  grapheme build [<file.gr>] [--emit aot|llvm|native] [--entry <Fn>] [--aot-stage stage_a|stage_b] [--out path] [--catalog file.json] [--syntax file.gr|file.json] [--yaml|--json]"
    );
    eprintln!("  grapheme plugins build [all|core|io ...]");
    eprintln!(
        "  grapheme examples [list] [--yaml|--json] [--query q] [--tag tag] [--complexity level] [--native-only]"
    );
    eprintln!("  grapheme examples show <name> [--summary] [--raw] [--yaml|--json]");
    eprintln!("  grapheme examples init [--out dir]");
    eprintln!(
        "  grapheme session [<file.gr>] [--catalog file.json] [--invoke|--query Name[:<json-object>] | --render View | --mount [Glyph] | --action <id|id:<json-object>> ...]"
    );
    eprintln!(
        "  grapheme run [<file.gr>] [--glyph <name>] [--bind module=path.wasm ...] [--json] [--native-modules]"
    );
    eprintln!(
        "               a file with a UI glyph and no workflow entry opens in a window (needs `--features ui`)"
    );
    eprintln!(
        "  grapheme dev [<file.gr>] [--glyph <name>]   # watch the file and reload the window (needs `--features ui`)"
    );
    eprintln!("               one UI view opens as before; several views need `--glyph <name>`");
    eprintln!("               [--state-json '<json>' | --state-file path.json]");
    eprintln!("               [--args-json '<json-object>']");
    eprintln!(
        "               [--aot-stage stage_a|stage_b] [--type-policy warn|strict] [--strict-stage-b] [--allow-stage-b-fallback] [--stream-steps]"
    );
    eprintln!("               [--trace-profile lean|debug] [--trace-steps N]");
    eprintln!("               [--trace-projection minimal|full] [--trace-max-string-bytes N]");
    eprintln!(
        "  grapheme verify [<file.gr|dir> ...] [--filter <pattern>] [--catalog file.json] [--json]"
    );
    eprintln!(
        "  grapheme test [<file.gr|dir> ...] [--filter <pattern>] [--tests-only|--proofs-only] [--catalog file.json] [--json]"
    );
    eprintln!(
        "  grapheme lint [<file.gr|dir> ...] [--format text|json] [--deny warnings] [--rule <id>]"
    );
    eprintln!("  grapheme modules [--yaml|--json]");
    eprintln!(
        "  grapheme modules search <query> [--explain] [--detail concise|full] [--top N] [--min-score X] [--include-experimental] [--yaml|--json]"
    );
    eprintln!("  grapheme modules ops <query> [--yaml|--json]");
    eprintln!("  grapheme modules info <module> [--yaml|--json]");
    eprintln!("  grapheme modules types <module> [--yaml|--json]");
    eprintln!("  grapheme modules examples <module> [--yaml|--json]");
    eprintln!("  grapheme modules scan [paths...] [--yaml|--json]");
    eprintln!("  grapheme modules activate <module> [--yaml|--json]");
    eprintln!("  grapheme modules rollback <module> [--yaml|--json]");
    eprintln!("  grapheme modules status [--yaml|--json]");
    eprintln!(
        "  grapheme install <name[@ver]|github:owner/repo[@tag]|url|path> [--global|--local] [--sha256 <hex>]"
    );
    eprintln!("  grapheme update [name] [--global|--local]");
    eprintln!("  grapheme remove <name> [--global|--local]");
    eprintln!("  grapheme new <dir> [--template <name>] [--force] | --list-templates");
    eprintln!("  grapheme capabilities [list|install|update|remove] [--yaml|--json]");
    eprintln!("  grapheme telemetry [summarize|export] [--out path] [--yaml|--json]");
    eprintln!("  grapheme help");
    if let Ok(cwd) = env::current_dir() {
        let (root, caps) = match discover_project_config(&cwd) {
            Ok(Some((cfg_path, cfg))) => {
                (cfg_path.parent().map(Path::to_path_buf), cfg.capabilities)
            }
            _ => (None, BTreeMap::new()),
        };
        let mounted = mount::list_installed_cli_commands(root.as_deref(), &caps);
        if !mounted.is_empty() {
            eprintln!("\nmounted capabilities:");
            for (cmd, summary, version) in mounted {
                eprintln!("  grapheme {cmd:<14} {summary} (v{version})");
            }
        }
    }
}

fn print_modules_usage() {
    eprintln!("usage:");
    eprintln!("  grapheme modules [--yaml|--json]");
    eprintln!(
        "  grapheme modules search <query> [--explain] [--detail concise|full] [--top N] [--min-score X] [--include-experimental] [--yaml|--json]"
    );
    eprintln!("  grapheme modules ops <query> [--yaml|--json]");
    eprintln!("  grapheme modules info <module> [--yaml|--json]");
    eprintln!("  grapheme modules types <module> [--yaml|--json]");
    eprintln!("  grapheme modules examples <module> [--yaml|--json]");
    eprintln!("  grapheme modules scan [paths...] [--yaml|--json]");
    eprintln!("  grapheme modules activate <module> [--yaml|--json]");
    eprintln!("  grapheme modules rollback <module> [--yaml|--json]");
    eprintln!("  grapheme modules status [--yaml|--json]");
    eprintln!("\nnotes:");
    eprintln!("  --yaml is the default for modules discovery output");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn normalized(s: &str) -> String {
        s.replace("\r\n", "\n")
    }

    fn dispatch_std(module: &str, op: &str, args: &JsonValue) -> JsonValue {
        grapheme_stdlib::registry::dispatch(module, op, args)
            .expect("expected stdlib registry op to be registered")
    }

    fn telemetry_event(event: &str, command: &str) -> TelemetryEvent {
        TelemetryEvent {
            event: event.to_string(),
            timestamp_ms: 123,
            command: command.to_string(),
            success: None,
            duration_ms: None,
            error_class: None,
            run_target: None,
            funnel_stage: None,
        }
    }

    #[test]
    fn version_and_help_flags_exit_ok_instead_of_reading_a_file() {
        for flag in ["--version", "-V", "--help", "-h", "help"] {
            let result = run(vec!["grapheme".to_string(), flag.to_string()]);
            assert!(result.is_ok(), "{flag}: {result:?}");
        }
        assert_eq!(
            cli_version_line(),
            format!("grapheme-cli {}", env!("CARGO_PKG_VERSION"))
        );
        assert!(cli_version_line().contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn core_reduce_avg_computes_expected_value() {
        let out = dispatch_std(
            "core",
            "reduce",
            &json!({
                "items": [3, 8, 2, 5],
                "mode": "avg"
            }),
        );
        assert_eq!(out, json!(4.5));
    }

    #[test]
    fn ui_file_without_a_workflow_hands_off_and_a_workflow_does_not() {
        let ui = r#"
state S { n: Int = 0 }
mutation Inc on S { apply { n: $n + 1 } }
view V on S { Text("{$n}") }
glyph App on S { V }
"#;
        let compiled = Compiler::compile_source(ui, CompilerOptions::default()).unwrap();
        assert!(ui_glyph_without_workflow(&compiled.artifact));

        let workflow = "glyph Main { core.echo(message: \"hi\") }\n";
        let compiled = Compiler::compile_source(workflow, CompilerOptions::default()).unwrap();
        assert!(!ui_glyph_without_workflow(&compiled.artifact));
    }

    #[test]
    fn fatal_failure_is_an_error_and_success_is_not() {
        let fatal = ExecutionResult {
            outcome: ExecutionOutcome::FatalFailure,
            output_sttp_node_id: None,
            trace_summary: grapheme_artifact::TraceSummary {
                steps: 1,
                failed_step: Some(0),
            },
            message: Some("cannot apply '+' to Null and Int".into()),
        };
        let err = fatal_failure_error(&fatal).unwrap_err().to_string();
        assert!(
            err.contains("fatal_failure") && err.contains("cannot apply"),
            "{err}"
        );

        let ok = ExecutionResult {
            outcome: ExecutionOutcome::Succeeded,
            output_sttp_node_id: None,
            trace_summary: grapheme_artifact::TraceSummary {
                steps: 1,
                failed_step: None,
            },
            message: None,
        };
        assert!(fatal_failure_error(&ok).is_ok());
    }

    #[cfg(not(feature = "ui"))]
    #[test]
    fn ui_file_without_the_ui_feature_names_the_reinstall() {
        let err = launch_grapheme_ui("app.gr", None).unwrap_err().to_string();
        assert!(
            err.contains("--features ui") && err.contains("cargo install grapheme-cli"),
            "{err}"
        );
    }

    #[cfg(feature = "ui")]
    #[test]
    fn ui_feature_reports_load_diagnostics_without_opening_a_window() {
        let err = launch_grapheme_ui("does-not-exist.gr", None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("does-not-exist.gr"), "{err}");
    }

    #[cfg(feature = "ui")]
    #[test]
    fn launch_forwards_glyph_name_to_run_file_without_opening_a_window() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = env::temp_dir().join(format!("grapheme-cli-glyph-forward-{unique}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("app.gr");
        fs::write(
            &path,
            r#"
state S { n: Int = 0 }
mutation Inc on S { apply { n: $n + 1 } }
view Only on S { Text("{$n}") }
glyph OnlyApp on S { Only }
"#,
        )
        .expect("write ui file");

        let err = launch_grapheme_ui(path.to_str().expect("utf8 path"), Some("Nope"))
            .unwrap_err()
            .to_string();
        let _ = fs::remove_dir_all(&dir);
        assert!(
            err.contains("Nope"),
            "run_file should report the glyph it was given: {err}"
        );
    }

    const TWO_UI_VIEWS: &str = r#"
state S { n: Int = 0 }
mutation Inc on S { apply { n: $n + 1 } }
view AlphaView on S { Text("{$n}") }
view BetaView on S { Text("{$n}") }
glyph Alpha on S { AlphaView }
glyph Beta on S { BetaView }
"#;

    fn compile_ui(source: &str) -> grapheme_artifact::ArtifactEnvelope {
        Compiler::compile_source(source, CompilerOptions::default())
            .expect("ui fixture compiles")
            .artifact
    }

    #[test]
    fn one_ui_view_without_glyph_keeps_the_default() {
        let source = r#"
state S { n: Int = 0 }
mutation Inc on S { apply { n: $n + 1 } }
view One on S { Text("{$n}") }
view Two on S { Text("{$n}") }
glyph App on S { One }
"#;
        let artifact = compile_ui(source);
        assert!(ui_glyph_without_workflow(&artifact));
        assert_eq!(resolve_run_glyph(&artifact, None).unwrap(), None);
        assert_eq!(
            resolve_run_glyph(&artifact, Some("App"))
                .unwrap()
                .as_deref(),
            Some("App")
        );
    }

    #[test]
    fn several_ui_views_without_glyph_list_the_names() {
        let artifact = compile_ui(TWO_UI_VIEWS);
        let err = resolve_run_glyph(&artifact, None)
            .expect_err("several views require --glyph")
            .to_string();
        assert!(err.contains("Alpha") && err.contains("Beta"), "{err}");
        assert!(err.contains("--glyph"), "{err}");
        assert!(
            !err.contains("AlphaView") && !err.contains("BetaView"),
            "the list is the runnable view names, not inner view declarations: {err}"
        );
    }

    #[test]
    fn glyph_flag_selects_a_named_view_and_rejects_an_unknown_one() {
        let artifact = compile_ui(TWO_UI_VIEWS);
        assert_eq!(
            resolve_run_glyph(&artifact, Some("Beta"))
                .unwrap()
                .as_deref(),
            Some("Beta")
        );
        let err = resolve_run_glyph(&artifact, Some("Nope"))
            .expect_err("unknown view")
            .to_string();
        assert!(
            err.contains("Nope") && err.contains("Alpha") && err.contains("Beta"),
            "{err}"
        );
    }

    #[test]
    fn run_without_glyph_lists_multiple_views_and_does_not_open_one() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = env::temp_dir().join(format!("grapheme-cli-multi-view-{unique}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("multi.gr");
        fs::write(&path, TWO_UI_VIEWS).expect("write multi view file");

        let missing = run(vec![
            "grapheme".to_string(),
            "run".to_string(),
            path.to_string_lossy().to_string(),
        ])
        .expect_err("several views require --glyph");
        let unknown = run(vec![
            "grapheme".to_string(),
            "run".to_string(),
            path.to_string_lossy().to_string(),
            "--glyph".to_string(),
            "Nope".to_string(),
        ])
        .expect_err("unknown view");
        let _ = fs::remove_dir_all(&dir);

        let missing = missing.to_string();
        assert!(
            missing.contains("Alpha") && missing.contains("Beta"),
            "{missing}"
        );
        assert!(missing.contains("--glyph"), "{missing}");
        let unknown = unknown.to_string();
        assert!(
            unknown.contains("Nope") && unknown.contains("Alpha") && unknown.contains("Beta"),
            "{unknown}"
        );
    }

    #[test]
    fn parse_run_args_accepts_glyph_before_or_after_the_file() {
        let (_file, options) = parse_run_args(&[
            "app.gr".to_string(),
            "--glyph".to_string(),
            "Beta".to_string(),
        ])
        .expect("glyph after file");
        assert_eq!(_file, "app.gr");
        assert_eq!(options.glyph.as_deref(), Some("Beta"));

        let (file, options) = parse_run_args(&[
            "--glyph".to_string(),
            "Alpha".to_string(),
            "nested/app.gr".to_string(),
        ])
        .expect("glyph before file");
        assert_eq!(file, "nested/app.gr");
        assert_eq!(options.glyph.as_deref(), Some("Alpha"));
    }

    #[test]
    fn parse_run_args_rejects_a_missing_glyph_name() {
        let Err(err) = parse_run_args(&["app.gr".to_string(), "--glyph".to_string()]) else {
            panic!("--glyph without a name should fail");
        };
        assert!(err.to_string().contains("--glyph requires a view name"));
    }

    #[test]
    fn parse_run_args_supports_aot_stage_and_strict_stage_b_flags() {
        let args = vec![
            "examples/hello.gr".to_string(),
            "--aot-stage".to_string(),
            "stage_b".to_string(),
            "--strict-stage-b".to_string(),
            "--json".to_string(),
        ];

        let (_file, run_options) = parse_run_args(&args).expect("parse run args should succeed");

        assert!(matches!(
            run_options.aot_stage,
            Some(AotStageSelection::StageB)
        ));
        assert!(run_options.strict_stage_b_container_execution);
        assert!(matches!(run_options.output_mode, RunOutputMode::Json));
    }

    #[test]
    fn parse_run_args_supports_type_policy_strict() {
        let args = vec![
            "examples/hello.gr".to_string(),
            "--type-policy".to_string(),
            "strict".to_string(),
        ];

        let (_file, run_options) = parse_run_args(&args).expect("parse run args should succeed");
        assert_eq!(
            run_options.executable_kind_policy_mode,
            ExecutableKindPolicyMode::StrictMutationOnly
        );
    }

    #[test]
    fn parse_run_args_supports_state_json() {
        let args = vec![
            "examples/hello.gr".to_string(),
            "--state-json".to_string(),
            r#"{"user":"alice","count":2}"#.to_string(),
        ];

        let (_file, run_options) = parse_run_args(&args).expect("parse run args should succeed");
        assert_eq!(
            run_options.initial_state_current,
            Some(json!({"user": "alice", "count": 2}))
        );
    }

    #[test]
    fn parse_run_args_supports_state_file() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = env::temp_dir().join(format!("grapheme-cli-state-file-{unique}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        let state_path = dir.join("state.json");
        fs::write(&state_path, r#"{"seed":[1,2,3]}"#).expect("write state json");

        let args = vec![
            "examples/hello.gr".to_string(),
            "--state-file".to_string(),
            state_path.to_string_lossy().to_string(),
        ];

        let (_file, run_options) = parse_run_args(&args).expect("parse run args should succeed");
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            run_options.initial_state_current,
            Some(json!({"seed": [1, 2, 3]}))
        );
    }

    #[test]
    fn parse_executable_kind_policy_mode_rejects_unknown_value() {
        let err = parse_executable_kind_policy_mode("--type-policy", "aggressive")
            .expect_err("invalid type-policy should fail");
        assert!(err.to_string().contains("expected warn|strict"));
    }

    #[test]
    fn resolve_project_main_path_from_dir_uses_grapheme_toml_main() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = env::temp_dir().join(format!("grapheme-cli-project-main-{unique}"));
        fs::create_dir_all(&dir).expect("create temp dir");

        fs::write(
            dir.join("grapheme.toml"),
            r#""$schema" = "./grapheme.schema.json"

[project]
name = "demo"
main = "examples/main.gr"

[examples.namespaces]
core = "examples"
showcase = "examples/legacy/showcase"
"#,
        )
        .expect("write project config");

        let file =
            resolve_project_main_path_from_dir(&dir).expect("resolve project main should succeed");
        let _ = fs::remove_dir_all(&dir);

        assert!(file.ends_with("examples/main.gr"));
    }

    #[test]
    fn resolve_project_main_path_from_dir_rejects_duplicate_glyph_names_across_namespaces() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = env::temp_dir().join(format!("grapheme-cli-glyph-dup-{unique}"));
        fs::create_dir_all(dir.join("examples")).expect("create examples dir");
        fs::create_dir_all(dir.join("examples/legacy/showcase")).expect("create showcase dir");

        fs::write(
            dir.join("grapheme.toml"),
            r#""$schema" = "./grapheme.schema.json"

[project]
name = "dup"
main = "examples/main.gr"

[examples.namespaces]
core = "examples"
showcase = "examples/legacy/showcase"
"#,
        )
        .expect("write config");

        fs::write(
            dir.join("examples/main.gr"),
            "glyph Main { core.echo(message: \"a\") }\n",
        )
        .expect("write main");

        fs::write(
            dir.join("examples/legacy/showcase/another.gr"),
            "glyph Main { core.echo(message: \"b\") }\n",
        )
        .expect("write duplicate glyph");

        let err = resolve_project_main_path_from_dir(&dir)
            .expect_err("duplicate glyph names should fail");
        let _ = fs::remove_dir_all(&dir);

        assert!(err.to_string().contains("glyph names must be unique"));
    }

    #[test]
    fn resolve_stage_b_strict_mode_defaults_to_strict_for_stage_b_runs() {
        let run_options = RunOptions {
            bindings: vec![],
            output_mode: RunOutputMode::Plain,
            native_modules: false,
            initial_state_current: None,
            entrypoint_args: None,
            aot_stage: Some(AotStageSelection::StageB),
            strict_stage_b_container_execution: false,
            allow_stage_b_fallback: false,
            stream_steps: false,
            trace_profile: TraceProfile::Lean,
            trace_steps: None,
            trace_projection: None,
            trace_max_string_bytes: None,
            executable_kind_policy_mode: ExecutableKindPolicyMode::Compatibility,
            glyph: None,
        };

        assert!(resolve_stage_b_strict_mode(&run_options));
    }

    #[test]
    fn resolve_stage_b_strict_mode_allows_explicit_fallback_opt_out() {
        let run_options = RunOptions {
            bindings: vec![],
            output_mode: RunOutputMode::Plain,
            native_modules: false,
            initial_state_current: None,
            entrypoint_args: None,
            aot_stage: Some(AotStageSelection::StageB),
            strict_stage_b_container_execution: false,
            allow_stage_b_fallback: true,
            stream_steps: false,
            trace_profile: TraceProfile::Lean,
            trace_steps: None,
            trace_projection: None,
            trace_max_string_bytes: None,
            executable_kind_policy_mode: ExecutableKindPolicyMode::Compatibility,
            glyph: None,
        };

        assert!(!resolve_stage_b_strict_mode(&run_options));
    }

    #[test]
    fn parse_aot_stage_selection_rejects_unknown_value() {
        let err = parse_aot_stage_selection("stage_c").expect_err("invalid aot stage should fail");
        assert!(err.to_string().contains("expected stage_a|stage_b"));
    }

    #[test]
    fn default_build_output_path_uses_expected_suffixes() {
        let json = default_build_output_path("examples/hello.gr", DiscoveryOutputMode::Json);
        let yaml = default_build_output_path("examples/hello.gr", DiscoveryOutputMode::Yaml);

        assert_eq!(json.to_string_lossy(), "examples/hello.gr.aot.json");
        assert_eq!(yaml.to_string_lossy(), "examples/hello.gr.aot.yaml");
    }

    #[test]
    fn default_build_manifest_path_uses_output_suffix() {
        let out = PathBuf::from("examples/hello.gr.aot.json");
        let manifest = default_build_manifest_path(&out);
        assert_eq!(
            manifest.to_string_lossy(),
            "examples/hello.gr.aot.json.manifest.json"
        );
    }

    #[test]
    fn golden_aot_build_manifest_snapshot_contract() {
        let source = r#"import core from "grapheme/core"

query Hello {
    core.echo(message: "hello-aot") {
        state { current }
    }
}
"#;

        let artifact = grapheme_compiler::compile_to_artifact(source, Some("Hello"))
            .expect("artifact compile should succeed");
        let stage_a = grapheme_artifact::build_aot_from_artifact(&artifact)
            .expect("stage_a build should succeed");
        let imports = stage_b_default_imports();
        let stage_b = grapheme_artifact::build_stage_b_container_from_aot(
            &stage_a,
            stage_b_default_workflow_wasm().as_slice(),
            &imports,
        )
        .expect("stage_b build should succeed");

        let out = PathBuf::from("build/hello.aot.json");
        let manifest = build_manifest_from_aot(
            "examples/hello.gr",
            &out,
            AotStageSelection::StageB,
            &stage_b,
        );
        assert!(
            manifest.aot_id.starts_with("aot-")
                && manifest.aot_id.len() == 20
                && manifest.aot_id[4..].chars().all(|c| c.is_ascii_hexdigit()),
            "aot_id should be aot-<16 hex chars>, got {}",
            manifest.aot_id
        );

        let rendered =
            serde_json::to_string_pretty(&manifest).expect("serialize build manifest snapshot");
        let expected = include_str!("../tests/golden/aot-build-manifest.snapshot.json");
        assert_eq!(
            normalized(&rendered.replace(&manifest.aot_id, "aot-<derived>")).trim_end(),
            normalized(expected).trim_end()
        );
    }

    #[test]
    fn core_reduce_concat_respects_initial_prefix() {
        let out = dispatch_std(
            "core",
            "reduce",
            &json!({
                "items": ["-a", "-b"],
                "mode": "concat",
                "initial": "seed"
            }),
        );
        assert_eq!(out, json!("seed-a-b"));
    }

    #[test]
    fn core_reduce_unknown_mode_returns_error_payload() {
        let out = dispatch_std(
            "core",
            "reduce",
            &json!({
                "items": [1, 2],
                "mode": "mystery"
            }),
        );
        assert!(out.get("error").and_then(|v| v.as_str()).is_some());
    }

    #[test]
    fn core_set_and_get_path_round_trip_nested_value() {
        let set_out = dispatch_std(
            "core",
            "set_path",
            &json!({
                "input": {"rollout": {"stage": "canary"}},
                "path": "rollout.owner",
                "value": "platform"
            }),
        );

        let get_out = dispatch_std(
            "core",
            "get_path",
            &json!({
                "input": set_out,
                "path": "rollout.owner"
            }),
        );

        assert_eq!(get_out, json!("platform"));
    }

    #[test]
    fn core_has_path_detects_presence_and_absence() {
        let present = dispatch_std(
            "core",
            "has_path",
            &json!({
                "input": {"a": {"b": 1}},
                "path": "a.b"
            }),
        );
        let missing = dispatch_std(
            "core",
            "has_path",
            &json!({
                "input": {"a": {"b": 1}},
                "path": "a.c"
            }),
        );

        assert_eq!(present.get("has_path"), Some(&json!(true)));
        assert_eq!(missing.get("has_path"), Some(&json!(false)));
    }

    #[test]
    fn core_apply_lane_merges_fields_into_target_lane() {
        let out = dispatch_std(
            "core",
            "apply_lane",
            &json!({
                "lane": "state",
                "fields": { "status": "collecting" },
                "__input": { "state": { "attempt": 1 }, "data": { "text": "x" } }
            }),
        );

        assert_eq!(
            out.get("state")
                .and_then(|v| v.get("attempt"))
                .and_then(|v| v.as_i64()),
            Some(1)
        );
        assert_eq!(
            out.get("state")
                .and_then(|v| v.get("status"))
                .and_then(|v| v.as_str()),
            Some("collecting")
        );
    }

    #[test]
    fn core_math_and_comparison_ops_are_live() {
        let add = dispatch_std("core", "add", &json!({ "a": 7, "b": 5 }));
        let sub = dispatch_std("core", "sub", &json!({ "a": 7, "b": 5 }));
        let gt = dispatch_std("core", "gt", &json!({ "a": 7, "b": 5 }));
        let eq = dispatch_std("core", "eq", &json!({ "a": "x", "b": "x" }));

        assert_eq!(add, json!(12.0));
        assert_eq!(sub, json!(2.0));
        assert_eq!(gt.get("value").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(eq.get("value").and_then(|v| v.as_bool()), Some(true));
    }

    #[test]
    fn example_discovery_row_contains_summary_and_run_hint() {
        let row = discover_examples(None, None, None, false)
            .into_iter()
            .find(|e| e.name == "main")
            .expect("main discovery row exists");

        assert_eq!(row.name, "main");
        assert!(!row.summary.is_empty());
        assert_eq!(row.run, "grapheme run examples/main.gr");
    }

    #[test]
    fn examples_show_rejects_summary_and_raw_together() {
        let err = emit_examples_cmd(&[
            "show".to_string(),
            "main".to_string(),
            "--summary".to_string(),
            "--raw".to_string(),
        ])
        .expect_err("conflicting examples show flags should fail");

        assert!(
            err.to_string()
                .contains("--summary and --raw cannot be combined")
        );
    }

    #[test]
    fn example_matches_filters_supports_tag_complexity_and_query() {
        let matching =
            discover_examples(Some("fallback"), Some("routing"), Some("advanced"), false);
        assert!(matching.iter().any(|e| e.name == "web-provider-routing"));

        let wrong_tag = discover_examples(None, Some("smtp"), None, false);
        assert!(wrong_tag.is_empty());
    }

    #[test]
    fn examples_list_rejects_missing_filter_values() {
        let err = emit_examples_cmd(&["list".to_string(), "--tag".to_string()])
            .expect_err("missing tag value should fail");

        assert!(err.to_string().contains("--tag requires a value"));
    }

    #[test]
    fn parse_modules_search_args_supports_explain_flag() {
        let (query, options) =
            parse_modules_search_args(&["web".to_string(), "--explain".to_string()])
                .expect("modules search args should parse");

        assert_eq!(query, "web");
        assert!(options.explain);
        assert_eq!(options.detail, ModuleSearchDetail::Full);
        assert!(options.top.is_none());
        assert!(options.min_score.is_none());
    }

    #[test]
    fn parse_modules_search_args_supports_detail_flag() {
        let (query, options) = parse_modules_search_args(&[
            "web".to_string(),
            "--detail".to_string(),
            "concise".to_string(),
        ])
        .expect("modules search detail should parse");

        assert_eq!(query, "web");
        assert!(options.explain);
        assert_eq!(options.detail, ModuleSearchDetail::Concise);
    }

    #[test]
    fn parse_modules_search_args_supports_top_and_min_score() {
        let (_query, options) = parse_modules_search_args(&[
            "web".to_string(),
            "--top".to_string(),
            "1".to_string(),
            "--min-score".to_string(),
            "100".to_string(),
        ])
        .expect("modules search top/min-score should parse");

        assert!(options.explain);
        assert_eq!(options.top, Some(1));
        assert_eq!(options.min_score, Some(100.0));
    }

    #[test]
    fn parse_modules_search_args_supports_include_experimental_flag() {
        let (_query, options) =
            parse_modules_search_args(&["web".to_string(), "--include-experimental".to_string()])
                .expect("modules search include-experimental should parse");

        assert!(options.explain);
        assert!(options.include_experimental);
    }

    #[test]
    fn parse_modules_search_args_rejects_missing_detail_value() {
        let err = parse_modules_search_args(&["web".to_string(), "--detail".to_string()])
            .expect_err("missing detail value should fail");

        assert!(err.to_string().contains("--detail requires concise|full"));
    }

    #[test]
    fn parse_modules_search_args_rejects_unknown_flag() {
        let err = parse_modules_search_args(&["web".to_string(), "--oops".to_string()])
            .expect_err("unknown modules search flag should fail");

        assert!(
            err.to_string()
                .contains("expected --explain|--detail|--top|--min-score|--include-experimental")
        );
    }

    #[test]
    fn telemetry_export_requires_out_path_value() {
        let err = parse_telemetry_export_path(&["--out".to_string()])
            .expect_err("missing telemetry export --out value should fail");
        assert!(
            err.to_string()
                .contains("telemetry export --out requires a path")
        );
    }

    #[test]
    fn telemetry_export_redacts_non_example_run_target() {
        let mut event = telemetry_event("command_result", "run");
        event.success = Some(false);
        event.error_class = Some("runtime_error".to_string());
        event.run_target = Some("/home/user/private/workflow.gr".to_string());
        event.funnel_stage = Some("runtime".to_string());

        let summary = summarize_from_events(Path::new("/tmp/events.jsonl"), &[event.clone()]);
        let export = export_telemetry_payload(Path::new("/tmp/events.jsonl"), &[event], summary);

        assert_eq!(export.events.len(), 1);
        assert_eq!(
            export.events[0].run_target.as_deref(),
            Some("<redacted>/workflow.gr")
        );
    }

    #[test]
    fn golden_telemetry_summary_json_contract() {
        let mut command_result_ok = telemetry_event("command_result", "run");
        command_result_ok.success = Some(true);
        command_result_ok.duration_ms = Some(50);
        command_result_ok.run_target = Some("examples/hello-world.gr".to_string());

        let mut command_result_err = telemetry_event("command_result", "run");
        command_result_err.success = Some(false);
        command_result_err.duration_ms = Some(150);
        command_result_err.error_class = Some("parse_error".to_string());

        let ttfs_start = TelemetryEvent {
            event: "ttfs_start".to_string(),
            timestamp_ms: 124,
            command: "run".to_string(),
            success: None,
            duration_ms: None,
            error_class: None,
            run_target: Some("examples/hello-world.gr".to_string()),
            funnel_stage: Some("run".to_string()),
        };

        let ttfs_success = TelemetryEvent {
            event: "ttfs_success".to_string(),
            timestamp_ms: 125,
            command: "run".to_string(),
            success: Some(true),
            duration_ms: Some(50),
            error_class: None,
            run_target: Some("examples/hello-world.gr".to_string()),
            funnel_stage: Some("run".to_string()),
        };

        let ttfs_failure = TelemetryEvent {
            event: "ttfs_failure".to_string(),
            timestamp_ms: 126,
            command: "run".to_string(),
            success: Some(false),
            duration_ms: Some(150),
            error_class: Some("parse_error".to_string()),
            run_target: Some("examples/hello-world.gr".to_string()),
            funnel_stage: Some("parse".to_string()),
        };

        let first_success = TelemetryEvent {
            event: "first_success".to_string(),
            timestamp_ms: 127,
            command: "run".to_string(),
            success: Some(true),
            duration_ms: Some(50),
            error_class: None,
            run_target: Some("examples/hello-world.gr".to_string()),
            funnel_stage: Some("run".to_string()),
        };

        let summary = summarize_from_events(
            Path::new(".grapheme/telemetry/events.jsonl"),
            &[
                command_result_ok,
                command_result_err,
                ttfs_start,
                ttfs_success,
                ttfs_failure,
                first_success,
            ],
        );
        let actual = format_discovery(&summary, DiscoveryOutputMode::Json)
            .expect("json format should succeed");
        let expected = include_str!("../tests/golden/telemetry-summary.json");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn search_modules_payload_hides_experimental_ops_by_default() {
        let payload = modules_search_payload("xaviv", &ModuleSearchOptions::default());
        let count = payload
            .get("count")
            .and_then(|v| v.as_u64())
            .expect("count present");
        assert_eq!(count, 0);
    }

    #[test]
    fn search_modules_payload_can_include_experimental_ops_when_requested() {
        let payload = modules_search_payload(
            "xaviv",
            &ModuleSearchOptions {
                include_experimental: true,
                ..ModuleSearchOptions::default()
            },
        );
        let count = payload
            .get("count")
            .and_then(|v| v.as_u64())
            .expect("count present");
        assert_eq!(count, 1);

        let first = payload
            .get("matches")
            .and_then(|v| v.as_array())
            .and_then(|rows| rows.first())
            .expect("first match");
        assert_eq!(first.get("module_id").and_then(|v| v.as_str()), Some("web"));
    }

    #[test]
    fn search_modules_payload_explain_includes_guidance_fields() {
        let payload = modules_search_payload(
            "web",
            &ModuleSearchOptions {
                explain: true,
                detail: ModuleSearchDetail::Full,
                top: None,
                min_score: None,
                include_experimental: false,
            },
        );
        let matches = payload
            .get("matches")
            .and_then(|v| v.as_array())
            .expect("matches array present");

        let web = matches
            .iter()
            .find(|item| item.get("module_id").and_then(|v| v.as_str()) == Some("web"))
            .expect("web module present in explain matches");

        assert!(web.get("summary").and_then(|v| v.as_str()).is_some());
        assert!(web.get("use_when").and_then(|v| v.as_str()).is_some());
        assert!(web.get("avoid_when").and_then(|v| v.as_str()).is_some());
        assert!(web.get("score").and_then(|v| v.as_f64()).is_some());
        assert!(
            web.get("related_examples")
                .and_then(|v| v.as_array())
                .is_some()
        );
    }

    #[test]
    fn search_modules_payload_concise_excludes_full_guidance_fields() {
        let payload = modules_search_payload(
            "web",
            &ModuleSearchOptions {
                explain: true,
                detail: ModuleSearchDetail::Concise,
                top: None,
                min_score: None,
                include_experimental: false,
            },
        );
        let matches = payload
            .get("matches")
            .and_then(|v| v.as_array())
            .expect("matches array present");
        let first = matches.first().expect("at least one match");

        assert!(first.get("score").and_then(|v| v.as_f64()).is_some());
        assert!(first.get("summary").and_then(|v| v.as_str()).is_some());
        assert!(first.get("use_when").is_none());
        assert!(first.get("avoid_when").is_none());
        assert!(first.get("matching_ops").is_none());
    }

    #[test]
    fn search_modules_payload_applies_top_and_min_score() {
        let payload = modules_search_payload(
            "web",
            &ModuleSearchOptions {
                explain: true,
                detail: ModuleSearchDetail::Concise,
                top: Some(1),
                min_score: Some(100.0),
                include_experimental: false,
            },
        );

        assert_eq!(payload.get("count").and_then(|v| v.as_u64()), Some(1));
        let matches = payload
            .get("matches")
            .and_then(|v| v.as_array())
            .expect("matches array present");
        assert_eq!(matches.len(), 1);
        assert_eq!(
            matches[0].get("module_id").and_then(|v| v.as_str()),
            Some("web")
        );
    }

    #[test]
    fn core_field_mutation_ops_are_live() {
        let inc = dispatch_std(
            "core",
            "inc_field",
            &json!({ "field": "count", "input": { "count": 3 } }),
        );
        let dec = dispatch_std(
            "core",
            "dec_field",
            &json!({ "field": "count", "input": { "count": 3 } }),
        );
        let set = dispatch_std(
            "core",
            "set_fields",
            &json!({ "fields": { "status": "ok" }, "input": { "count": 1 } }),
        );

        assert_eq!(inc.get("count").and_then(|v| v.as_f64()), Some(4.0));
        assert_eq!(dec.get("count").and_then(|v| v.as_f64()), Some(2.0));
        assert_eq!(set.get("status").and_then(|v| v.as_str()), Some("ok"));
    }

    #[test]
    fn golden_modules_examples_yaml_contract() {
        let payload = modules_examples_payload("core").expect("core examples payload");

        let actual = format_discovery(&payload, DiscoveryOutputMode::Yaml)
            .expect("yaml format should succeed");
        let expected = include_str!("../tests/golden/modules-examples-core.yaml");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn golden_modules_examples_json_contract() {
        let payload = modules_examples_payload("core").expect("core examples payload");

        let actual = format_discovery(&payload, DiscoveryOutputMode::Json)
            .expect("json format should succeed");
        let expected = include_str!("../tests/golden/modules-examples-core.json");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn golden_modules_examples_sql_yaml_contract() {
        let payload = modules_examples_payload("sql").expect("sql examples payload");

        let actual = format_discovery(&payload, DiscoveryOutputMode::Yaml)
            .expect("yaml format should succeed");
        let expected = include_str!("../tests/golden/modules-examples-sql.yaml");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn golden_modules_examples_sql_json_contract() {
        let payload = modules_examples_payload("sql").expect("sql examples payload");

        let actual = format_discovery(&payload, DiscoveryOutputMode::Json)
            .expect("json format should succeed");
        let expected = include_str!("../tests/golden/modules-examples-sql.json");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn golden_modules_examples_surreal_yaml_contract() {
        let payload = modules_examples_payload("surreal").expect("surreal examples payload");

        let actual = format_discovery(&payload, DiscoveryOutputMode::Yaml)
            .expect("yaml format should succeed");
        let expected = include_str!("../tests/golden/modules-examples-surreal.yaml");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn golden_modules_examples_surreal_json_contract() {
        let payload = modules_examples_payload("surreal").expect("surreal examples payload");

        let actual = format_discovery(&payload, DiscoveryOutputMode::Json)
            .expect("json format should succeed");
        let expected = include_str!("../tests/golden/modules-examples-surreal.json");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn golden_modules_ops_core_yaml_contract() {
        let payload = modules_ops_payload("core");

        let actual = format_discovery(&payload, DiscoveryOutputMode::Yaml)
            .expect("yaml format should succeed");
        let expected = include_str!("../tests/golden/modules-ops-core.yaml");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn golden_modules_ops_core_json_contract() {
        let payload = modules_ops_payload("core");

        let actual = format_discovery(&payload, DiscoveryOutputMode::Json)
            .expect("json format should succeed");
        let expected = include_str!("../tests/golden/modules-ops-core.json");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn golden_parse_yaml_contract() {
        let source = r#"import core from "grapheme/core"

query HelloWorld {
    core.echo(message: "LETS GO?!!!!!") {
    state { current }
  }
}
"#;

        let program = grapheme_compiler::parse(source).expect("parse should succeed");
        let actual = format_discovery(&program, DiscoveryOutputMode::Yaml)
            .expect("yaml format should succeed");
        let expected = include_str!("../tests/golden/parse-hello-world.yaml");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn golden_parse_json_contract() {
        let source = r#"import core from "grapheme/core"

query HelloWorld {
    core.echo(message: "LETS GO?!!!!!") {
    state { current }
  }
}
"#;

        let program = grapheme_compiler::parse(source).expect("parse should succeed");
        let actual = format_discovery(&program, DiscoveryOutputMode::Json)
            .expect("json format should succeed");
        let expected = include_str!("../tests/golden/parse-hello-world.json");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn golden_compile_mir_yaml_contract() {
        let source = r#"import core from "grapheme/core"

query HelloWorld {
    core.echo(message: "LETS GO?!!!!!") {
    state { current }
  }
}
"#;

        let compilation = grapheme_compiler::compile(source).expect("compile should succeed");
        let actual = format_discovery(&compilation.mir, DiscoveryOutputMode::Yaml)
            .expect("yaml format should succeed");
        let expected = include_str!("../tests/golden/compile-mir-hello-world.yaml");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn golden_compile_mir_json_contract() {
        let source = r#"import core from "grapheme/core"

query HelloWorld {
    core.echo(message: "LETS GO?!!!!!") {
    state { current }
  }
}
"#;

        let compilation = grapheme_compiler::compile(source).expect("compile should succeed");
        let actual = format_discovery(&compilation.mir, DiscoveryOutputMode::Json)
            .expect("json format should succeed");
        let expected = include_str!("../tests/golden/compile-mir-hello-world.json");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn golden_compile_view_ir_json_contract() {
        let source = include_str!("../../../examples/view-counter.gr");
        let compilation = grapheme_compiler::compile(source).expect("compile should succeed");
        let document = grapheme_artifact::view_ir_document(&compilation.mir.views);
        let actual = format_discovery(&document, DiscoveryOutputMode::Json)
            .expect("json format should succeed");
        let expected = include_str!("../tests/golden/compile-view-ir-counter.json");
        assert_eq!(normalized(&actual), normalized(expected));
    }

    #[test]
    fn compile_catalog_flag_accepts_an_element_that_is_not_built_in() {
        let dir = std::env::temp_dir().join(format!(
            "grapheme-catalog-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("view.gr");
        let catalog = dir.join("catalog.json");
        fs::write(
            &source,
            r#"
state S { n: Int = 0 }
mutation Nop on S { apply { n: $n } }
view V on S { Divider }
"#,
        )
        .unwrap();
        fs::write(
            &catalog,
            r#"{"$catalog":"test/divider","elements":[{"name":"Divider","role":"separator","children":false,"content":false,"props":[],"events":[]}]}"#,
        )
        .unwrap();
        let missing = emit_compile_cmd(&[
            source.display().to_string(),
            "--emit".into(),
            "view-ir".into(),
            "--json".into(),
        ])
        .unwrap_err()
        .to_string();
        assert!(
            missing.contains("unknown element 'Divider'")
                && missing.contains("catalog 'grapheme/builtins'")
                && missing.contains("-->"),
            "{missing}"
        );
        emit_compile_cmd(&[
            source.display().to_string(),
            "--emit".into(),
            "view-ir".into(),
            "--json".into(),
            "--catalog".into(),
            catalog.display().to_string(),
        ])
        .expect("Divider compiles against the loaded catalog");
        let _ = fs::remove_dir_all(&dir);
    }
}

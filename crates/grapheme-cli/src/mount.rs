//! Generic external capability mount resolution and execution for `grapheme-cli`.
//!
//! Resolves `grapheme <cap> [args…]` from `[capabilities.<name>]` in
//! `grapheme.toml` or installed capability search directories, enforces
//! declared grants fail-closed via `PolicyGuard`, wires mounted compiler
//! catalogs (`ElementCatalog` + `CapabilityCatalog`), and executes `.gr`,
//! `.wasm`, `hybrid`, or `native` capabilities.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use grapheme_artifact::build_artifact_from_mir;
use grapheme_compiler::{
    BuiltinApiVerifier, CapabilityCatalog, CompileOptions, CompiledScript, Compiler, CompilerError,
    CompilerOptions, ElementCatalog, ExtensionVerifier, ExtensionVerifyInput,
    ExtensionVerifyOutput, FsModuleResolver, SyntaxCatalog,
};
use grapheme_runtime::{
    CapabilityCall, CapabilityRuntimeKind, HostCallError, HttpRequest, HttpResponse,
    HttpServeConfig, LoadedCapabilityMount, ModuleAbi, ModuleManifest, PolicyGuard,
    ResolvedModuleCall, VerifierSandboxLimits, WasixBackend, base64_encode, check_required_grants,
    discover_installed_capabilities, fs_list_dir, fs_read_base64, fs_read_file, fs_stat,
    fs_write_base64, fs_write_file, host_primitive_capability_catalog_json,
    host_primitive_module_manifests, load_capability_manifest, net_http_serve,
    resolve_capability_manifest_path_versioned,
};
use grapheme_sdk::GraphemeEngine;
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};

#[derive(Debug, Clone, Deserialize, Default)]
pub(crate) struct CapabilityMountConfig {
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub config: Option<toml::Value>,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedCliCapability {
    pub command: String,
    pub mount_key: String,
    pub loaded: LoadedCapabilityMount,
    pub project_root: PathBuf,
    pub allow: Vec<String>,
    pub config: JsonValue,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct MountedCapabilitySummary {
    pub name: String,
    pub id: String,
    pub version: String,
    pub kind: String,
    pub command: Option<String>,
    pub summary: Option<String>,
    pub manifest_path: String,
    pub required_grants: Vec<String>,
    pub allowed_grants: Vec<String>,
}

/// Grapheme home directory (`$GRAPHEME_HOME` or `~/.grapheme`).
pub(crate) fn grapheme_home_dir() -> Result<PathBuf, CompilerError> {
    if let Some(explicit) = env::var_os("GRAPHEME_HOME")
        && !explicit.is_empty()
    {
        return Ok(PathBuf::from(explicit));
    }
    if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
        return Ok(PathBuf::from(home).join(".grapheme"));
    }
    Err(CompilerError::RuntimeError(
        "cannot determine Grapheme home directory (set $GRAPHEME_HOME or $HOME)".to_string(),
    ))
}

/// Search directories for capabilities including optional project-local
/// `<project_root>/.grapheme/capabilities`.
pub(crate) fn capability_search_dirs_for_project(project_root: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(root) = project_root {
        dirs.push(root.join(".grapheme").join("capabilities"));
    }
    if let Some(raw) = env::var_os("GRAPHEME_CAPABILITY_PATH") {
        for dir in env::split_paths(&raw) {
            if !dir.as_os_str().is_empty() {
                dirs.push(dir);
            }
        }
    }
    if let Ok(home) = grapheme_home_dir() {
        dirs.push(home.join("capabilities"));
    }
    dirs
}

/// Load merged `ElementCatalog` (if any mounted capability provides one),
/// `CapabilityCatalog`, and `SyntaxCatalog` across all capabilities configured
/// in `grapheme.toml`.
/// Dispatches `verify with <fn>` hooks to a mounted capability's zero-grant
/// WASI `verifier_wasm` module (when declared) or falls back to built-in
/// reference verifiers (`check_api`).
pub(crate) struct MountedExtensionVerifier {
    wasm_by_verifier: BTreeMap<(String, String), PathBuf>,
    wasm_by_keyword: BTreeMap<String, PathBuf>,
    wasix: WasixBackend,
}

impl std::fmt::Debug for MountedExtensionVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountedExtensionVerifier")
            .field("wasm_by_verifier", &self.wasm_by_verifier)
            .field("wasm_by_keyword", &self.wasm_by_keyword)
            .finish()
    }
}

impl MountedExtensionVerifier {
    pub(crate) fn builtin_only() -> Self {
        Self {
            wasm_by_verifier: BTreeMap::new(),
            wasm_by_keyword: BTreeMap::new(),
            wasix: WasixBackend::new(),
        }
    }
}

impl ExtensionVerifier for MountedExtensionVerifier {
    fn verify(
        &self,
        fn_name: &str,
        input: &ExtensionVerifyInput,
    ) -> Result<ExtensionVerifyOutput, String> {
        let wasm_path = self
            .wasm_by_verifier
            .get(&(input.extension.keyword.clone(), fn_name.to_string()))
            .or_else(|| self.wasm_by_keyword.get(&input.extension.keyword));
        if let Some(path) = wasm_path {
            let input_json = serde_json::to_value(input)
                .map_err(|e| format!("serialize grapheme-ext-verify/1 input: {e}"))?;
            let raw_out = self
                .wasix
                .execute_pure_verifier(path, &input_json, VerifierSandboxLimits::default())
                .map_err(|e| e.to_string())?;
            return serde_json::from_value::<ExtensionVerifyOutput>(raw_out)
                .map_err(|e| format!("decode grapheme-ext-verify/1 diagnostics: {e}"));
        }
        BuiltinApiVerifier.verify(fn_name, input)
    }
}

pub(crate) type MountedCatalogs = (
    Option<ElementCatalog>,
    CapabilityCatalog,
    SyntaxCatalog,
    Arc<dyn ExtensionVerifier>,
);

pub(crate) fn load_project_mounted_catalogs(
    project_root: &Path,
    capabilities: &BTreeMap<String, CapabilityMountConfig>,
) -> Result<MountedCatalogs, CompilerError> {
    let search_dirs = capability_search_dirs_for_project(Some(project_root));
    let mut element_catalog: Option<ElementCatalog> = None;
    let mut capability_catalog = CapabilityCatalog::empty();
    let mut syntax_catalog = SyntaxCatalog::empty();
    let mut verifier = MountedExtensionVerifier::builtin_only();

    for (name, cfg) in capabilities {
        let Some(manifest_path) = resolve_capability_manifest_path_versioned(
            name,
            Some(project_root),
            cfg.source.as_deref(),
            cfg.version.as_deref(),
            &search_dirs,
        ) else {
            continue;
        };

        let loaded = load_capability_manifest(&manifest_path)
            .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;
        if let Some(sha) = cfg.sha256.as_deref() {
            crate::pkg::verify_pinned_sha256(&loaded.manifest.id, &loaded.root_dir, sha)?;
        }

        let parsed_caps = CapabilityCatalog::parse(&loaded.raw_json)?;
        capability_catalog.merge(&parsed_caps)?;

        if element_catalog.is_none()
            && let Some(cat_path) = loaded.element_catalog_path.as_ref()
        {
            let raw = fs::read_to_string(cat_path).map_err(|e| {
                CompilerError::RuntimeError(format!(
                    "read mounted element catalog '{}': {e}",
                    cat_path.display()
                ))
            })?;
            element_catalog = Some(ElementCatalog::parse(&raw)?);
        }

        let cap_syntax: Option<SyntaxCatalog> = match (
            loaded.syntax_catalog_path.as_ref(),
            loaded.syntax_source_path.as_ref(),
        ) {
            (Some(syn_path), Some(syn_src_path)) => {
                let raw = fs::read_to_string(syn_path).map_err(|e| {
                    CompilerError::RuntimeError(format!(
                        "read mounted syntax catalog '{}': {e}",
                        syn_path.display()
                    ))
                })?;
                let parsed_syn = SyntaxCatalog::parse_json(&raw)?;
                let src = fs::read_to_string(syn_src_path).map_err(|e| {
                    CompilerError::RuntimeError(format!(
                        "read mounted syntax.gr '{}': {e}",
                        syn_src_path.display()
                    ))
                })?;
                let compiled_syn = SyntaxCatalog::compile_source(&src)?;
                if parsed_syn.to_json_value() != compiled_syn.catalog.to_json_value() {
                    return Err(CompilerError::type_error(format!(
                        "mounted syntax_catalog '{}' does not match compiled syntax_source '{}'",
                        syn_path.display(),
                        syn_src_path.display()
                    )));
                }
                syntax_catalog.merge(&parsed_syn)?;
                Some(parsed_syn)
            }
            (Some(syn_path), None) => {
                let raw = fs::read_to_string(syn_path).map_err(|e| {
                    CompilerError::RuntimeError(format!(
                        "read mounted syntax catalog '{}': {e}",
                        syn_path.display()
                    ))
                })?;
                let parsed_syn = SyntaxCatalog::parse_json(&raw)?;
                syntax_catalog.merge(&parsed_syn)?;
                Some(parsed_syn)
            }
            (None, Some(syn_src_path)) => {
                let raw = fs::read_to_string(syn_src_path).map_err(|e| {
                    CompilerError::RuntimeError(format!(
                        "read mounted syntax.gr '{}': {e}",
                        syn_src_path.display()
                    ))
                })?;
                let compiled_syn = SyntaxCatalog::compile_source(&raw)?;
                syntax_catalog.merge(&compiled_syn.catalog)?;
                Some(compiled_syn.catalog)
            }
            (None, None) => None,
        };

        if let Some(wasm_path) = loaded.verifier_wasm_path.as_ref()
            && let Some(cap_syn) = cap_syntax
        {
            for (kw, spec) in cap_syn.syntaxes() {
                insert_wasm_mapping(
                    &mut verifier.wasm_by_keyword,
                    kw.clone(),
                    wasm_path,
                    &format!("syntax keyword '{kw}'"),
                )?;
                if let Some(fn_name) = spec.verify.as_ref() {
                    insert_wasm_mapping(
                        &mut verifier.wasm_by_verifier,
                        (kw.clone(), fn_name.clone()),
                        wasm_path,
                        &format!("verifier '{fn_name}' for syntax '{kw}'"),
                    )?;
                }
            }
        }
    }

    Ok((
        element_catalog,
        capability_catalog,
        syntax_catalog,
        Arc::new(verifier),
    ))
}

fn insert_wasm_mapping<K: Ord + Clone>(
    map: &mut BTreeMap<K, PathBuf>,
    key: K,
    wasm_path: &Path,
    label: &str,
) -> Result<(), CompilerError> {
    if let Some(existing) = map.get(&key) {
        if existing != wasm_path {
            return Err(CompilerError::RuntimeError(format!(
                "conflicting verifier wasm modules for {label}: '{}' vs '{}'",
                existing.display(),
                wasm_path.display()
            )));
        }
        return Ok(());
    }
    map.insert(key, wasm_path.to_path_buf());
    Ok(())
}

/// Resolve an unknown CLI subcommand `command` to a mounted capability.
pub(crate) fn resolve_cli_capability(
    command: &str,
    project_root: Option<&Path>,
    capabilities: &BTreeMap<String, CapabilityMountConfig>,
) -> Result<Option<ResolvedCliCapability>, CompilerError> {
    let effective_root = match project_root {
        Some(root) => root.to_path_buf(),
        None => env::current_dir()
            .map_err(|e| CompilerError::RuntimeError(format!("resolve current directory: {e}")))?,
    };
    let search_dirs = capability_search_dirs_for_project(Some(&effective_root));

    // 1. Direct match by table key `[capabilities.<command>]` in grapheme.toml.
    if let Some(cfg) = capabilities.get(command) {
        let manifest_path = resolve_capability_manifest_path_versioned(
            command,
            Some(&effective_root),
            cfg.source.as_deref(),
            cfg.version.as_deref(),
            &search_dirs,
        )
        .ok_or_else(|| {
            if let Some(wanted) = cfg.version.as_deref()
                && let Some(other) = resolve_capability_manifest_path_versioned(
                    command,
                    Some(&effective_root),
                    cfg.source.as_deref(),
                    None,
                    &search_dirs,
                )
                && let Ok(installed) = load_capability_manifest(&other)
            {
                return CompilerError::RuntimeError(format!(
                    "capability '{}' version '{}' is pinned in grapheme.toml, but installed version is '{}' (run `grapheme install {}@{}`)",
                    command, wanted, installed.manifest.version, command, wanted
                ));
            }
            CompilerError::RuntimeError(format!(
                "capability '{}' configured in grapheme.toml could not be found (run `grapheme install {}` or set `source = \"...\"`)",
                command, command
            ))
        })?;
        let loaded = load_capability_manifest(&manifest_path)
            .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;
        if let Some(sha) = cfg.sha256.as_deref() {
            crate::pkg::verify_pinned_sha256(&loaded.manifest.id, &loaded.root_dir, sha)?;
        }
        return Ok(Some(ResolvedCliCapability {
            command: command.to_string(),
            mount_key: command.to_string(),
            loaded,
            project_root: effective_root,
            allow: cfg.allow.clone(),
            config: toml_opt_to_json(cfg.config.as_ref()),
        }));
    }

    // 2. Match any `[capabilities.<alias>]` whose manifest declares `cli.command == command`.
    for (mount_key, cfg) in capabilities {
        let Some(manifest_path) = resolve_capability_manifest_path_versioned(
            mount_key,
            Some(&effective_root),
            cfg.source.as_deref(),
            cfg.version.as_deref(),
            &search_dirs,
        ) else {
            continue;
        };
        let loaded = load_capability_manifest(&manifest_path)
            .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;
        if loaded
            .manifest
            .cli
            .as_ref()
            .is_some_and(|cli| cli.command == command)
        {
            if let Some(sha) = cfg.sha256.as_deref() {
                crate::pkg::verify_pinned_sha256(&loaded.manifest.id, &loaded.root_dir, sha)?;
            }
            return Ok(Some(ResolvedCliCapability {
                command: command.to_string(),
                mount_key: mount_key.clone(),
                loaded,
                project_root: effective_root,
                allow: cfg.allow.clone(),
                config: toml_opt_to_json(cfg.config.as_ref()),
            }));
        }
    }

    // 3. Fallback: installed globally/locally in search directories.
    if let Some(manifest_path) = resolve_capability_manifest_path_versioned(
        command,
        Some(&effective_root),
        None,
        None,
        &search_dirs,
    ) {
        let loaded = load_capability_manifest(&manifest_path)
            .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;
        return Ok(Some(ResolvedCliCapability {
            command: command.to_string(),
            mount_key: command.to_string(),
            loaded,
            project_root: effective_root,
            allow: Vec::new(),
            config: json!({}),
        }));
    }

    Ok(None)
}

/// Collect `(command, summary, version)` for mounted/installed CLI commands so
/// `grapheme --help` can surface them dynamically.
pub(crate) fn list_installed_cli_commands(
    project_root: Option<&Path>,
    capabilities: &BTreeMap<String, CapabilityMountConfig>,
) -> Vec<(String, String, String)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let search_dirs = capability_search_dirs_for_project(project_root);

    for (name, cfg) in capabilities {
        let Some(manifest_path) = resolve_capability_manifest_path_versioned(
            name,
            project_root,
            cfg.source.as_deref(),
            cfg.version.as_deref(),
            &search_dirs,
        ) else {
            continue;
        };
        let Ok(loaded) = load_capability_manifest(&manifest_path) else {
            continue;
        };
        if let Some(cli) = loaded.manifest.cli
            && seen.insert(cli.command.clone())
        {
            out.push((
                cli.command,
                cli.summary
                    .unwrap_or_else(|| format!("Mounted capability '{}'", loaded.manifest.id)),
                loaded.manifest.version,
            ));
        }
    }

    for loaded in discover_installed_capabilities(&search_dirs) {
        if let Some(cli) = loaded.manifest.cli
            && seen.insert(cli.command.clone())
        {
            out.push((
                cli.command,
                cli.summary
                    .unwrap_or_else(|| format!("Installed capability '{}'", loaded.manifest.id)),
                loaded.manifest.version,
            ));
        }
    }

    out
}

/// Collect summary metadata for all configured and installed capabilities.
pub(crate) fn list_mounted_capabilities(
    project_root: &Path,
    capabilities: &BTreeMap<String, CapabilityMountConfig>,
) -> Vec<MountedCapabilitySummary> {
    let search_dirs = capability_search_dirs_for_project(Some(project_root));
    let mut out = Vec::new();
    let mut seen_ids = BTreeSet::new();

    for (name, cfg) in capabilities {
        let Some(manifest_path) = resolve_capability_manifest_path_versioned(
            name,
            Some(project_root),
            cfg.source.as_deref(),
            cfg.version.as_deref(),
            &search_dirs,
        ) else {
            continue;
        };
        let Ok(loaded) = load_capability_manifest(&manifest_path) else {
            continue;
        };
        seen_ids.insert(loaded.manifest.id.clone());
        let kind = match loaded.manifest.runtime.kind {
            CapabilityRuntimeKind::Gr => "gr",
            CapabilityRuntimeKind::Wasm => "wasm",
            CapabilityRuntimeKind::Hybrid => "hybrid",
            CapabilityRuntimeKind::Native => "native",
        };
        out.push(MountedCapabilitySummary {
            name: name.clone(),
            id: loaded.manifest.id,
            version: loaded.manifest.version,
            kind: kind.to_string(),
            command: loaded.manifest.cli.as_ref().map(|c| c.command.clone()),
            summary: loaded.manifest.cli.and_then(|c| c.summary),
            manifest_path: loaded.manifest_path.display().to_string(),
            required_grants: loaded.manifest.grants.requires,
            allowed_grants: cfg.allow.clone(),
        });
    }

    for loaded in discover_installed_capabilities(&search_dirs) {
        if !seen_ids.insert(loaded.manifest.id.clone()) {
            continue;
        }
        let kind = match loaded.manifest.runtime.kind {
            CapabilityRuntimeKind::Gr => "gr",
            CapabilityRuntimeKind::Wasm => "wasm",
            CapabilityRuntimeKind::Hybrid => "hybrid",
            CapabilityRuntimeKind::Native => "native",
        };
        out.push(MountedCapabilitySummary {
            name: loaded.manifest.id.clone(),
            id: loaded.manifest.id,
            version: loaded.manifest.version,
            kind: kind.to_string(),
            command: loaded.manifest.cli.as_ref().map(|c| c.command.clone()),
            summary: loaded.manifest.cli.and_then(|c| c.summary),
            manifest_path: loaded.manifest_path.display().to_string(),
            required_grants: loaded.manifest.grants.requires,
            allowed_grants: Vec::new(),
        });
    }

    out
}

#[derive(Clone)]
struct CachedCompiledRoute {
    mtime_nanos: u128,
    byte_len: u64,
    source: String,
    compiled: CompiledScript,
}

struct MountRuntimeEnv {
    compiled: CompiledScript,
    loaded: LoadedCapabilityMount,
    policy_guard: PolicyGuard,
    project_root: PathBuf,
    project_element_catalog: ElementCatalog,
    project_capability_catalog: CapabilityCatalog,
    project_runtime: Option<Arc<MountedProjectRuntime>>,
    mount_context: JsonValue,
    wasm_modules: HashMap<String, PathBuf>,
    wasix: Arc<WasixBackend>,
    route_compile_cache: Mutex<HashMap<PathBuf, CachedCompiledRoute>>,
}

/// Execute a resolved mounted capability (`grapheme <cap> [args…]`).
#[allow(dead_code)]
pub(crate) fn execute_mounted_capability(
    resolved: ResolvedCliCapability,
    cli_args: &[String],
) -> Result<(), CompilerError> {
    execute_mounted_capability_with_project(resolved, cli_args, &BTreeMap::new())
}

/// Execute a resolved mounted capability while also wiring sibling project
/// capabilities declared in `grapheme.toml` (so e.g. `grapheme serve` routes
/// and server actions can compile and invoke sibling capabilities such as
/// `unkernel.*`).
pub(crate) fn execute_mounted_capability_with_project(
    resolved: ResolvedCliCapability,
    cli_args: &[String],
    project_capabilities: &BTreeMap<String, CapabilityMountConfig>,
) -> Result<(), CompilerError> {
    // 1. Fail-closed grant admission check before touching any OS resource.
    if let Err(missing) =
        check_required_grants(&resolved.loaded.manifest.grants.requires, &resolved.allow)
    {
        return Err(CompilerError::RuntimeError(format!(
            "capability '{}' requires grants [{}] which are not allowed in grapheme.toml.\nAdd under [capabilities.{}]:\n  allow = [{}]",
            resolved.loaded.manifest.id,
            missing.join(", "),
            resolved.mount_key,
            missing
                .iter()
                .map(|g| format!("\"{g}\""))
                .collect::<Vec<_>>()
                .join(", "),
        )));
    }

    let policy_guard = PolicyGuard::from_grants(&resolved.project_root, &resolved.allow);

    let mount_context = json!({
        "command": resolved.command,
        "capability_id": resolved.loaded.manifest.id,
        "capability_dir": resolved.loaded.root_dir.display().to_string(),
        "project_root": resolved.project_root.display().to_string(),
        "config": resolved.config,
        "cli_args": cli_args,
        "grants": resolved.allow,
    });

    match resolved.loaded.manifest.runtime.kind {
        CapabilityRuntimeKind::Native => {
            execute_native_capability(&resolved, &policy_guard, &mount_context, cli_args)
        }
        CapabilityRuntimeKind::Wasm => execute_wasm_capability(&resolved, &mount_context),
        CapabilityRuntimeKind::Gr | CapabilityRuntimeKind::Hybrid => {
            execute_gr_capability(resolved, policy_guard, mount_context, project_capabilities)
        }
    }
}

fn execute_native_capability(
    resolved: &ResolvedCliCapability,
    policy_guard: &PolicyGuard,
    mount_context: &JsonValue,
    cli_args: &[String],
) -> Result<(), CompilerError> {
    policy_guard
        .check_native_exec()
        .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;

    let bin_path = resolved.loaded.native_bin_path.as_ref().ok_or_else(|| {
        CompilerError::RuntimeError(format!(
            "capability '{}' missing runtime.native_bin",
            resolved.loaded.manifest.id
        ))
    })?;

    let context_json = serde_json::to_string(mount_context)
        .map_err(|e| CompilerError::RuntimeError(format!("serialize mount context: {e}")))?;

    let interactive = resolved
        .loaded
        .manifest
        .cli
        .as_ref()
        .is_some_and(|cli| cli.interactive);

    let mut cmd = Command::new(bin_path);
    cmd.args(cli_args)
        .current_dir(&resolved.project_root)
        .env("GRAPHEME_MOUNT_CONTEXT", &context_json);

    if interactive {
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
    } else {
        cmd.stdin(Stdio::piped());
    }

    let mut child = cmd.spawn().map_err(|e| {
        CompilerError::RuntimeError(format!(
            "spawn native capability '{}': {e}",
            bin_path.display()
        ))
    })?;

    if !interactive && let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(context_json.as_bytes());
    }

    let status = child.wait().map_err(|e| {
        CompilerError::RuntimeError(format!(
            "wait native capability '{}': {e}",
            bin_path.display()
        ))
    })?;

    if !status.success() {
        return Err(CompilerError::RuntimeError(format!(
            "native capability '{}' exited with status {}",
            resolved.loaded.manifest.id, status
        )));
    }

    Ok(())
}

fn execute_wasm_capability(
    resolved: &ResolvedCliCapability,
    mount_context: &JsonValue,
) -> Result<(), CompilerError> {
    let wasm_path = resolved.loaded.wasm_path.as_ref().ok_or_else(|| {
        CompilerError::RuntimeError(format!(
            "capability '{}' missing runtime.wasm",
            resolved.loaded.manifest.id
        ))
    })?;
    let entry_op = resolved
        .loaded
        .manifest
        .cli
        .as_ref()
        .and_then(|c| c.entry.clone())
        .unwrap_or_else(|| "main".to_string());

    let call = ResolvedModuleCall {
        module_id: resolved.loaded.manifest.id.to_ascii_lowercase(),
        op: entry_op,
        abi: ModuleAbi::WasixV1,
        wasm_path: Some(wasm_path.clone()),
        generation_id: None,
        content_hash: None,
    };

    let backend = WasixBackend::new();
    let result = backend
        .execute_call(wasm_path, &call, mount_context)
        .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;

    if let Some(err) = result.get("error").and_then(JsonValue::as_str) {
        return Err(CompilerError::RuntimeError(format!(
            "capability '{}' failed: {err}",
            resolved.loaded.manifest.id
        )));
    }
    if let Some(data) = result.get("data")
        && !data.is_null()
    {
        if let Some(s) = data.as_str() {
            println!("{s}");
        } else {
            println!(
                "{}",
                serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string())
            );
        }
    }
    Ok(())
}

fn execute_gr_capability(
    resolved: ResolvedCliCapability,
    policy_guard: PolicyGuard,
    mount_context: JsonValue,
    project_capabilities: &BTreeMap<String, CapabilityMountConfig>,
) -> Result<(), CompilerError> {
    let entry_gr_path = resolved.loaded.entry_gr_path.as_ref().ok_or_else(|| {
        CompilerError::RuntimeError(format!(
            "capability '{}' missing runtime.entry_gr",
            resolved.loaded.manifest.id
        ))
    })?;
    let entry_source = fs::read_to_string(entry_gr_path).map_err(|e| {
        CompilerError::RuntimeError(format!(
            "read capability entry '{}': {e}",
            entry_gr_path.display()
        ))
    })?;

    // Build compiler catalog for compiling the capability's own `.gr` source:
    // host primitives (`net.*`, `fs.*`, `compiler.*`) + capability's own declared modules.
    let mut cap_entry_catalog = CapabilityCatalog::parse(host_primitive_capability_catalog_json())?;
    let mut declared_catalog = CapabilityCatalog::parse(&resolved.loaded.raw_json)?;
    cap_entry_catalog.merge(&declared_catalog)?;

    let cli_entry = resolved
        .loaded
        .manifest
        .cli
        .as_ref()
        .and_then(|c| c.entry.clone());

    let compiled = Compiler::compile_source(
        &entry_source,
        CompilerOptions {
            compile_options: CompileOptions {
                capability_catalog: cap_entry_catalog,
                source_path: Some(entry_gr_path.clone()),
                ..CompileOptions::default()
            },
            entrypoint: cli_entry.clone(),
        },
    )?;

    let project_element_catalog = match resolved.loaded.element_catalog_path.as_ref() {
        Some(path) => {
            let raw = fs::read_to_string(path).map_err(|e| {
                CompilerError::RuntimeError(format!(
                    "read element catalog '{}': {e}",
                    path.display()
                ))
            })?;
            ElementCatalog::parse(&raw)?
        }
        None => ElementCatalog::builtin(),
    };

    let project_runtime = if !project_capabilities.is_empty() {
        let (_, sibling_catalog, _, _) =
            load_project_mounted_catalogs(&resolved.project_root, project_capabilities)?;
        declared_catalog.merge(&sibling_catalog)?;
        let rt = load_project_mounted_runtime(&resolved.project_root, project_capabilities)?;
        if rt.is_empty() {
            None
        } else {
            Some(Arc::new(rt))
        }
    } else {
        None
    };

    let mut wasm_modules = HashMap::new();
    for (manifest, maybe_wasm) in resolved.loaded.to_module_manifests() {
        if let Some(wasm_path) = maybe_wasm {
            wasm_modules.insert(manifest.module_id, wasm_path);
        }
    }

    let env = Arc::new(MountRuntimeEnv {
        compiled,
        loaded: resolved.loaded,
        policy_guard,
        project_root: resolved.project_root,
        project_element_catalog,
        project_capability_catalog: declared_catalog,
        project_runtime,
        mount_context: mount_context.clone(),
        wasm_modules,
        wasix: Arc::new(WasixBackend::new()),
        route_compile_cache: Mutex::new(HashMap::new()),
    });

    let result = run_capability_entrypoint(
        Arc::clone(&env),
        cli_entry.as_deref(),
        json!({ "context": mount_context }),
    )?;

    if let Some(current) = result.get("current")
        && let Some(msg) = current.get("message").and_then(JsonValue::as_str)
    {
        println!("{msg}");
    }

    Ok(())
}

fn run_capability_entrypoint(
    env: Arc<MountRuntimeEnv>,
    entrypoint: Option<&str>,
    entrypoint_args: JsonValue,
) -> Result<JsonValue, CompilerError> {
    let artifact = match entrypoint {
        Some(name) => build_artifact_from_mir(&env.compiled.compilation.mir, Some(name))
            .map_err(|e| CompilerError::RuntimeError(format!("select entrypoint '{name}': {e}")))?,
        None => env.compiled.artifact.clone(),
    };

    let loaded_manifests = env.loaded.to_module_manifests();
    let env_for_interceptor = Arc::clone(&env);

    let engine = GraphemeEngine::builder()
        .with_policy_guard(env.policy_guard.clone())
        .with_entrypoint_args(entrypoint_args)
        .configure_module_registry(move |registry| {
            for host_manifest in host_primitive_module_manifests() {
                registry.register_host_module(host_manifest);
            }
            for (manifest, _wasm_path) in loaded_manifests {
                // Registered as MirV1 in registry; the interceptor routes declared
                // Wasm modules through the shared cached `WasixBackend`.
                let mut host_manifest = manifest;
                host_manifest.abi = ModuleAbi::MirV1;
                registry.register_host_module(host_manifest);
            }
        })
        .with_capability_interceptor(move |call| intercept_mount_call(&env_for_interceptor, call))
        .build();

    let payload = engine
        .execute_artifact(&artifact)
        .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;

    if !matches!(
        payload.execution.outcome,
        grapheme_artifact::ExecutionOutcome::Succeeded
    ) {
        let detail = payload
            .execution
            .message
            .unwrap_or_else(|| format!("{:?}", payload.execution.outcome));
        return Err(CompilerError::RuntimeError(detail));
    }

    Ok(payload.final_state)
}

fn intercept_mount_call(
    env: &Arc<MountRuntimeEnv>,
    call: &CapabilityCall,
) -> Option<Result<JsonValue, HostCallError>> {
    let module = call
        .module
        .as_deref()
        .or_else(|| call.capability.split('.').next())?
        .to_ascii_lowercase();
    let op = call.op.as_str();

    // Route declared `.wasm` modules through the shared warm `WasixBackend`,
    // unwrapping the `{ data, meta, error }` host envelope so `.gr` steps can
    // read fields directly on `$state`.
    if let Some(wasm_path) = env.wasm_modules.get(&module) {
        let resolved_call = ResolvedModuleCall {
            module_id: module,
            op: op.to_string(),
            abi: ModuleAbi::WasixV1,
            wasm_path: Some(wasm_path.clone()),
            generation_id: None,
            content_hash: None,
        };
        let outcome = env
            .wasix
            .execute_call(wasm_path, &resolved_call, &call.args)
            .map_err(|e| HostCallError::Fatal(e.to_string()))
            .and_then(|envelope| {
                if let Some(obj) = envelope.as_object()
                    && obj.contains_key("data")
                    && obj.contains_key("meta")
                    && obj.contains_key("error")
                {
                    if let Some(err) = obj.get("error").and_then(JsonValue::as_str) {
                        return Err(HostCallError::Fatal(err.to_string()));
                    }
                    return Ok(obj.get("data").cloned().unwrap_or(JsonValue::Null));
                }
                Ok(envelope)
            });
        return Some(outcome);
    }

    match (module.as_str(), op) {
        ("fs", "read_file") => Some(handle_fs_read_file(env, &call.args)),
        ("fs", "read_base64") => Some(handle_fs_read_base64(env, &call.args)),
        ("fs", "list_dir") => Some(handle_fs_list_dir(env, &call.args)),
        ("fs", "stat") => Some(handle_fs_stat(env, &call.args)),
        ("fs", "write_file") => Some(handle_fs_write_file(env, &call.args)),
        ("fs", "write_base64") => Some(handle_fs_write_base64(env, &call.args)),
        ("compiler", "compile") => Some(handle_compiler_compile(env, &call.args)),
        ("compiler", "eval_store") => Some(handle_compiler_eval_store(env, &call.args)),
        ("compiler", "invoke_action") => Some(handle_compiler_invoke_action(env, &call.args)),
        ("net", "http_serve") => Some(handle_net_http_serve(env, &call.args)),
        _ => None,
    }
}

fn attach_pass(mut value: JsonValue, args: &JsonValue) -> JsonValue {
    if let Some(pass) = args.get("pass")
        && !pass.is_null()
        && let Some(obj) = value.as_object_mut()
    {
        obj.insert("pass".to_string(), pass.clone());
    }
    value
}

fn resolve_project_path(env: &MountRuntimeEnv, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        env.project_root.join(path)
    }
}

fn resolve_package_asset_path(env: &MountRuntimeEnv, rel: &str) -> Result<PathBuf, HostCallError> {
    let trimmed = rel.trim_start_matches('/');
    let root = fs::canonicalize(&env.loaded.root_dir).map_err(|e| {
        HostCallError::Fatal(format!(
            "resolve capability root '{}': {e}",
            env.loaded.root_dir.display()
        ))
    })?;
    let candidate = root.join(trimmed);
    let canonical = fs::canonicalize(&candidate)
        .map_err(|e| HostCallError::Fatal(format!("package asset '{trimmed}' not found: {e}")))?;
    if !canonical.starts_with(&root) {
        return Err(HostCallError::Fatal(format!(
            "policy: package asset '{trimmed}' escapes capability root"
        )));
    }
    Ok(canonical)
}

fn handle_fs_read_file(
    env: &MountRuntimeEnv,
    args: &JsonValue,
) -> Result<JsonValue, HostCallError> {
    let path = args
        .get("path")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| HostCallError::Fatal("fs.read_file requires 'path'".into()))?;
    if let Some(pkg_rel) = path.strip_prefix("package:") {
        let resolved = resolve_package_asset_path(env, pkg_rel)?;
        let content = fs::read_to_string(&resolved)
            .map_err(|e| HostCallError::Fatal(format!("read package asset '{pkg_rel}': {e}")))?;
        return Ok(attach_pass(
            json!({
                "path": resolved.display().to_string(),
                "bytes": content.len(),
                "content": content,
            }),
            args,
        ));
    }
    let target = resolve_project_path(env, path);
    fs_read_file(&env.policy_guard, &target)
        .map(|val| attach_pass(val, args))
        .map_err(|e| HostCallError::Fatal(e.to_string()))
}

fn handle_fs_read_base64(
    env: &MountRuntimeEnv,
    args: &JsonValue,
) -> Result<JsonValue, HostCallError> {
    let path = args
        .get("path")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| HostCallError::Fatal("fs.read_base64 requires 'path'".into()))?;
    if let Some(pkg_rel) = path.strip_prefix("package:") {
        let resolved = resolve_package_asset_path(env, pkg_rel)?;
        let bytes = fs::read(&resolved)
            .map_err(|e| HostCallError::Fatal(format!("read package asset '{pkg_rel}': {e}")))?;
        return Ok(attach_pass(
            json!({
                "path": resolved.display().to_string(),
                "bytes": bytes.len(),
                "content_base64": base64_encode(&bytes),
            }),
            args,
        ));
    }
    let target = resolve_project_path(env, path);
    fs_read_base64(&env.policy_guard, &target)
        .map(|val| attach_pass(val, args))
        .map_err(|e| HostCallError::Fatal(e.to_string()))
}

fn handle_fs_write_file(
    env: &MountRuntimeEnv,
    args: &JsonValue,
) -> Result<JsonValue, HostCallError> {
    let path = args
        .get("path")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| HostCallError::Fatal("fs.write_file requires 'path'".into()))?;
    let content = args
        .get("content")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| HostCallError::Fatal("fs.write_file requires 'content'".into()))?;
    let target = resolve_project_path(env, path);
    fs_write_file(&env.policy_guard, &target, content)
        .map(|val| attach_pass(val, args))
        .map_err(|e| HostCallError::Fatal(e.to_string()))
}

fn handle_fs_write_base64(
    env: &MountRuntimeEnv,
    args: &JsonValue,
) -> Result<JsonValue, HostCallError> {
    let path = args
        .get("path")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| HostCallError::Fatal("fs.write_base64 requires 'path'".into()))?;
    let content_base64 = args
        .get("content_base64")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| HostCallError::Fatal("fs.write_base64 requires 'content_base64'".into()))?;
    let target = resolve_project_path(env, path);
    fs_write_base64(&env.policy_guard, &target, content_base64)
        .map(|val| attach_pass(val, args))
        .map_err(|e| HostCallError::Fatal(e.to_string()))
}

fn handle_fs_stat(env: &MountRuntimeEnv, args: &JsonValue) -> Result<JsonValue, HostCallError> {
    let path = args
        .get("path")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| HostCallError::Fatal("fs.stat requires 'path'".into()))?;
    if let Some(pkg_rel) = path.strip_prefix("package:") {
        let resolved = resolve_package_asset_path(env, pkg_rel)?;
        let meta = fs::metadata(&resolved)
            .map_err(|e| HostCallError::Fatal(format!("stat package asset '{pkg_rel}': {e}")))?;
        return Ok(attach_pass(
            json!({
                "path": resolved.display().to_string(),
                "exists": true,
                "is_file": meta.is_file(),
                "is_dir": meta.is_dir(),
                "bytes": meta.len(),
            }),
            args,
        ));
    }
    let target = resolve_project_path(env, path);
    fs_stat(&env.policy_guard, &target)
        .map(|val| attach_pass(val, args))
        .map_err(|e| HostCallError::Fatal(e.to_string()))
}

fn handle_fs_list_dir(env: &MountRuntimeEnv, args: &JsonValue) -> Result<JsonValue, HostCallError> {
    let path = args
        .get("path")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| HostCallError::Fatal("fs.list_dir requires 'path'".into()))?;
    let recursive = args
        .get("recursive")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    if let Some(sub_paths) = args.get("paths").and_then(JsonValue::as_array) {
        let base = resolve_project_path(env, path);
        let mut combined = Vec::new();
        for item in sub_paths {
            let Some(sub) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let sub_clean = sub.trim_matches('/');
            let sub_target = base.join(sub_clean);
            if !sub_target.exists() {
                continue;
            }
            let listed = fs_list_dir(&env.policy_guard, &sub_target, recursive)
                .map_err(|e| HostCallError::Fatal(e.to_string()))?;
            if let Some(entries) = listed.get("entries").and_then(JsonValue::as_array) {
                for entry in entries {
                    let mut cloned = entry.clone();
                    if let Some(obj) = cloned.as_object_mut()
                        && let Some(rel) = obj.get("rel_path").and_then(JsonValue::as_str)
                    {
                        let prefixed = format!("{sub_clean}/{rel}");
                        obj.insert("rel_path".to_string(), JsonValue::String(prefixed));
                    }
                    combined.push(cloned);
                }
            }
        }
        return Ok(attach_pass(
            json!({
                "path": base.display().to_string(),
                "count": combined.len(),
                "entries": combined,
            }),
            args,
        ));
    }

    let target = resolve_project_path(env, path);
    fs_list_dir(&env.policy_guard, &target, recursive)
        .map(|val| attach_pass(val, args))
        .map_err(|e| HostCallError::Fatal(e.to_string()))
}

fn read_source_from_compiler_args(
    env: &MountRuntimeEnv,
    args: &JsonValue,
) -> Result<(String, Option<String>, Option<PathBuf>), HostCallError> {
    if let Some(source) = args.get("source").and_then(JsonValue::as_str) {
        return Ok((source.to_string(), None, None));
    }
    if let Some(path) = args.get("path").and_then(JsonValue::as_str) {
        let target = resolve_project_path(env, path);
        let resolved = env
            .policy_guard
            .check_fs_read(&target)
            .map_err(|e| HostCallError::Fatal(e.to_string()))?;
        let source = fs::read_to_string(&resolved)
            .map_err(|e| HostCallError::Fatal(format!("read '{}': {e}", resolved.display())))?;
        let label = resolved.display().to_string();
        return Ok((source, Some(label), Some(resolved)));
    }
    Err(HostCallError::Fatal(
        "compiler op requires either 'source' or 'path'".to_string(),
    ))
}

fn file_mtime_and_len(path: &Path) -> Option<(u128, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((mtime, meta.len()))
}

type CompiledRouteLookup = (
    String,
    Option<String>,
    Result<CompiledScript, CompilerError>,
);

fn compile_route_cached(
    env: &MountRuntimeEnv,
    args: &JsonValue,
    mut compiler_options: CompilerOptions,
) -> Result<CompiledRouteLookup, HostCallError> {
    if let Some(path_arg) = args.get("path").and_then(JsonValue::as_str)
        && args.get("source").is_none()
    {
        let target = resolve_project_path(env, path_arg);
        let resolved = env
            .policy_guard
            .check_fs_read(&target)
            .map_err(|e| HostCallError::Fatal(e.to_string()))?;
        let label = Some(resolved.display().to_string());
        let base_dir = resolved
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| env.project_root.clone());
        compiler_options.compile_options.source_path = Some(resolved.clone());
        compiler_options.compile_options.module_resolver = Some(Arc::new(FsModuleResolver::new(
            base_dir,
            Some(env.project_root.clone()),
        )));

        if let Some((mtime_nanos, byte_len)) = file_mtime_and_len(&resolved)
            && let Ok(cache) = env.route_compile_cache.lock()
            && let Some(hit) = cache.get(&resolved)
            && hit.mtime_nanos == mtime_nanos
            && hit.byte_len == byte_len
        {
            return Ok((hit.source.clone(), label, Ok(hit.compiled.clone())));
        }

        let source = fs::read_to_string(&resolved)
            .map_err(|e| HostCallError::Fatal(format!("read '{}': {e}", resolved.display())))?;
        let has_local_imports = source.contains("from \"./")
            || source.contains("from \"../")
            || source.contains("from \"@/");
        let compiled_res = Compiler::compile_source(&source, compiler_options);
        if !has_local_imports
            && let Ok(ref compiled) = compiled_res
            && let Some((mtime_nanos, byte_len)) = file_mtime_and_len(&resolved)
            && let Ok(mut cache) = env.route_compile_cache.lock()
        {
            cache.insert(
                resolved,
                CachedCompiledRoute {
                    mtime_nanos,
                    byte_len,
                    source: source.clone(),
                    compiled: compiled.clone(),
                },
            );
        }
        return Ok((source, label, compiled_res));
    }

    let (source, path_label, _) = read_source_from_compiler_args(env, args)?;
    if let Some(ref p) = path_label {
        let p_buf = PathBuf::from(p);
        let base_dir = p_buf
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| env.project_root.clone());
        compiler_options.compile_options.source_path = Some(p_buf);
        compiler_options.compile_options.module_resolver = Some(Arc::new(FsModuleResolver::new(
            base_dir,
            Some(env.project_root.clone()),
        )));
    }
    let compiled_res = Compiler::compile_source(&source, compiler_options);
    Ok((source, path_label, compiled_res))
}

fn handle_compiler_compile(
    env: &MountRuntimeEnv,
    args: &JsonValue,
) -> Result<JsonValue, HostCallError> {
    env.policy_guard
        .check_compiler_compile()
        .map_err(|e| HostCallError::Fatal(e.to_string()))?;

    let compiler_options = route_compiler_options(env);
    let (source, path_label, compiled_res) = compile_route_cached(env, args, compiler_options)?;

    match compiled_res {
        Ok(compiled) => {
            let ui_glyphs: Vec<String> = compiled
                .compilation
                .mir
                .ui_glyphs
                .iter()
                .map(|g| g.name.clone())
                .collect();
            let stores: Vec<String> = compiled
                .compilation
                .mir
                .stores
                .iter()
                .map(|s| s.name.clone())
                .collect();
            let functions: Vec<String> = compiled
                .compilation
                .mir
                .functions
                .iter()
                .map(|f| f.name.clone())
                .collect();
            Ok(json!({
                "ok": true,
                "path": path_label,
                "artifact_id": compiled.artifact.artifact_id,
                "ui_glyphs": ui_glyphs,
                "stores": stores,
                "functions": functions,
                "source": source,
            }))
        }
        Err(err) => Ok(json!({
            "ok": false,
            "path": path_label,
            "diagnostic": err.to_string(),
            "diagnostics": err.diagnostics().iter().map(|d| json!({
                "message": d.message,
                "line": d.span.as_ref().map(|s| s.line),
                "column": d.span.as_ref().map(|s| s.column),
            })).collect::<Vec<_>>(),
        })),
    }
}

fn route_compiler_options(env: &MountRuntimeEnv) -> CompilerOptions {
    let mut route_cap_catalog = env.project_capability_catalog.clone();
    if let Ok(host_cat) = CapabilityCatalog::parse(host_primitive_capability_catalog_json()) {
        for module in host_cat.modules() {
            if module.module_id == "fs" {
                let _ = route_cap_catalog.insert_module(module.clone());
            }
        }
    }
    CompilerOptions {
        compile_options: CompileOptions {
            element_catalog: env.project_element_catalog.clone(),
            capability_catalog: route_cap_catalog,
            ..CompileOptions::default()
        },
        ..CompilerOptions::default()
    }
}

fn route_store_engine(
    env: &Arc<MountRuntimeEnv>,
    compiler_options: CompilerOptions,
) -> GraphemeEngine {
    let env_for_fs = Arc::clone(env);
    let project_runtime_for_reg = env.project_runtime.clone();
    let project_runtime_for_call = env.project_runtime.clone();
    GraphemeEngine::builder()
        .with_policy_guard(env.policy_guard.clone())
        .with_compiler_options(compiler_options)
        .configure_module_registry(move |registry| {
            for host_manifest in host_primitive_module_manifests() {
                if host_manifest.module_id == "fs" {
                    registry.register_host_module(host_manifest);
                }
            }
            if let Some(ref rt) = project_runtime_for_reg {
                for manifest in rt.module_manifests() {
                    registry.register_host_module(manifest);
                }
            }
        })
        .with_capability_interceptor(move |call| {
            let module = call
                .module
                .as_deref()
                .or_else(|| call.capability.split('.').next())?
                .to_ascii_lowercase();
            match (module.as_str(), call.op.as_str()) {
                ("fs", "read_file") => Some(handle_fs_read_file(&env_for_fs, &call.args)),
                ("fs", "read_base64") => Some(handle_fs_read_base64(&env_for_fs, &call.args)),
                ("fs", "list_dir") => Some(handle_fs_list_dir(&env_for_fs, &call.args)),
                ("fs", "stat") => Some(handle_fs_stat(&env_for_fs, &call.args)),
                _ => project_runtime_for_call
                    .as_ref()
                    .and_then(|rt| rt.intercept(call)),
            }
        })
        .build()
}

fn handle_compiler_eval_store(
    env: &Arc<MountRuntimeEnv>,
    args: &JsonValue,
) -> Result<JsonValue, HostCallError> {
    env.policy_guard
        .check_compiler_compile()
        .map_err(|e| HostCallError::Fatal(e.to_string()))?;

    let requested_glyph = args.get("glyph").and_then(JsonValue::as_str);
    let requested_loader = args.get("loader").and_then(JsonValue::as_str);
    let loader_args = args.get("loader_args").cloned();
    let pass = args.get("pass").cloned().unwrap_or(JsonValue::Null);

    let compiler_options = route_compiler_options(env);
    let (source, path_label, compiled_res) =
        compile_route_cached(env, args, compiler_options.clone())?;

    let compiled = match compiled_res {
        Ok(c) => c,
        Err(err) => {
            return Ok(json!({
                "ok": false,
                "stage": "compile",
                "path": path_label,
                "diagnostic": err.to_string(),
                "pass": pass,
                "diagnostics": err.diagnostics().iter().map(|d| json!({
                    "message": d.message,
                    "line": d.span.as_ref().map(|s| s.line),
                    "column": d.span.as_ref().map(|s| s.column),
                })).collect::<Vec<_>>(),
            }));
        }
    };

    let engine = route_store_engine(env, compiler_options);

    let mut session = match engine.store_session_for_artifact(compiled.artifact.clone()) {
        Ok(s) => s,
        Err(err) => {
            return Ok(json!({
                "ok": false,
                "stage": "open_store",
                "path": path_label,
                "diagnostic": err.to_string(),
                "pass": pass,
            }));
        }
    };

    // Determine whether a store-bound loader mutation/task exists (`Load` by default).
    let loader_candidate = requested_loader.unwrap_or("Load");
    let has_loader = compiled
        .compilation
        .mir
        .functions
        .iter()
        .any(|f| f.name == loader_candidate);

    if has_loader && let Err(err) = session.invoke(loader_candidate, loader_args.clone()) {
        return Ok(json!({
            "ok": false,
            "stage": "loader",
            "path": path_label,
            "loader": loader_candidate,
            "diagnostic": err.to_string(),
            "pass": pass,
        }));
    }

    let ui_glyph = if let Some(name) = requested_glyph {
        compiled
            .compilation
            .mir
            .ui_glyphs
            .iter()
            .find(|g| g.name == name)
            .ok_or_else(|| format!("no UI glyph named '{name}'"))
    } else if compiled.compilation.mir.ui_glyphs.len() == 1 {
        Ok(&compiled.compilation.mir.ui_glyphs[0])
    } else if compiled.compilation.mir.ui_glyphs.is_empty() {
        Err("program defines no UI glyph".to_string())
    } else {
        let names: Vec<&str> = compiled
            .compilation
            .mir
            .ui_glyphs
            .iter()
            .map(|g| g.name.as_str())
            .collect();
        Err(format!(
            "program defines multiple UI glyphs ({}); pass 'glyph'",
            names.join(", ")
        ))
    };

    let (glyph_name, store_name) = match ui_glyph {
        Ok(g) => (g.name.clone(), g.store.clone()),
        Err(err) => {
            return Ok(json!({
                "ok": false,
                "stage": "mount",
                "path": path_label,
                "diagnostic": err,
                "pass": pass,
            }));
        }
    };

    let store_state = session.snapshot(&store_name).unwrap_or_else(|_| json!({}));

    let include_artifact = args
        .get("include_artifact")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let artifact_json = if include_artifact {
        serde_json::to_value(&compiled.artifact).unwrap_or(JsonValue::Null)
    } else {
        JsonValue::Null
    };

    Ok(json!({
        "ok": true,
        "path": path_label,
        "artifact_id": compiled.artifact.artifact_id,
        "artifact": artifact_json,
        "glyph": glyph_name,
        "store": store_name,
        "state": store_state,
        "has_loader": has_loader,
        "loader": if has_loader { JsonValue::String(loader_candidate.to_string()) } else { JsonValue::Null },
        "loader_args": if has_loader { loader_args.unwrap_or_else(|| json!({})) } else { JsonValue::Null },
        "source": source,
        "pass": pass,
    }))
}

fn handle_compiler_invoke_action(
    env: &Arc<MountRuntimeEnv>,
    args: &JsonValue,
) -> Result<JsonValue, HostCallError> {
    env.policy_guard
        .check_compiler_compile()
        .map_err(|e| HostCallError::Fatal(e.to_string()))?;

    let action = args
        .get("action")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostCallError::Fatal("compiler.invoke_action requires 'action'".into()))?;
    let payload = args.get("payload").cloned().filter(|v| !v.is_null());
    let requested_glyph = args.get("glyph").and_then(JsonValue::as_str);
    let requested_loader = args.get("loader").and_then(JsonValue::as_str);
    let loader_args = args.get("loader_args").cloned().filter(|v| !v.is_null());
    let client_state = args.get("client_state").and_then(JsonValue::as_object);

    let compiler_options = route_compiler_options(env);
    let (_source, path_label, compiled_res) =
        compile_route_cached(env, args, compiler_options.clone())?;

    let compiled = match compiled_res {
        Ok(c) => c,
        Err(err) => {
            return Ok(json!({
                "ok": false,
                "status": 500,
                "refused": false,
                "reason": "compile_error",
                "action": action,
                "path": path_label,
                "diagnostic": err.to_string(),
            }));
        }
    };

    // Fail-closed exposure gate: only mutations/tasks explicitly listed under
    // `expose` on the target UI glyph may be invoked from an external boundary.
    let target_glyph = match requested_glyph {
        Some(name) => compiled
            .compilation
            .mir
            .ui_glyphs
            .iter()
            .find(|g| g.name == name),
        None if compiled.compilation.mir.ui_glyphs.len() == 1 => {
            compiled.compilation.mir.ui_glyphs.first()
        }
        None => None,
    };
    let Some(ui_glyph) = target_glyph else {
        return Ok(json!({
            "ok": false,
            "status": 400,
            "refused": true,
            "reason": "missing_glyph",
            "action": action,
            "path": path_label,
            "diagnostic": "route does not declare a unique UI glyph",
        }));
    };

    if !ui_glyph.expose.iter().any(|name| name == action) {
        return Ok(json!({
            "ok": false,
            "status": 403,
            "refused": true,
            "reason": "not_exposed",
            "action": action,
            "glyph": ui_glyph.name,
            "diagnostic": format!(
                "action '{}' is not exposed by glyph '{}' (add `expose {}` to allow server invocation)",
                action, ui_glyph.name, action
            ),
        }));
    }

    let engine = route_store_engine(env, compiler_options);

    let mut session = match engine.store_session_for_artifact(compiled.artifact.clone()) {
        Ok(s) => s,
        Err(err) => {
            return Ok(json!({
                "ok": false,
                "status": 500,
                "refused": false,
                "reason": "open_store",
                "action": action,
                "diagnostic": err.to_string(),
            }));
        }
    };

    let loader_candidate = requested_loader.unwrap_or("Load");
    let loader_fn = compiled
        .compilation
        .mir
        .functions
        .iter()
        .find(|f| f.name == loader_candidate);
    let should_run_loader = match loader_fn {
        Some(f) => requested_loader.is_some() || loader_args.is_some() || f.params.is_empty(),
        None => false,
    };
    if should_run_loader && let Err(err) = session.invoke(loader_candidate, loader_args) {
        return Ok(json!({
            "ok": false,
            "status": 500,
            "refused": false,
            "reason": "loader_failed",
            "action": action,
            "diagnostic": err.to_string(),
        }));
    }

    // Hydrate client-submitted mutable store fields so server actions see
    // client state (unknown / const / derive keys are safely ignored).
    if let Some(state_obj) = client_state {
        let _ = session.hydrate_state(&ui_glyph.store, state_obj);
    }

    match session.invoke(action, payload) {
        Ok(commit) => {
            let store_state = session
                .snapshot(&ui_glyph.store)
                .unwrap_or_else(|_| json!({}));
            Ok(json!({
                "ok": true,
                "status": 200,
                "refused": false,
                "action": action,
                "store": ui_glyph.store,
                "revision": commit.revision,
                "state": store_state,
            }))
        }
        Err(err) => {
            let msg = err.to_string();
            let effects = err.task_effects().unwrap_or_default();
            let is_refusal = msg.contains("policy:")
                || msg.contains("denied")
                || msg.contains("not allowed")
                || msg.contains("disabled")
                || msg.contains("refused")
                || effects.iter().any(|e| {
                    e.status == "failed"
                        && e.error.as_deref().is_some_and(|d| {
                            d.contains("policy:")
                                || d.contains("denied")
                                || d.contains("not allowed")
                                || d.contains("disabled")
                        })
                });
            let status = if is_refusal { 403 } else { 400 };
            let reason = if is_refusal {
                "capability_refused"
            } else {
                "action_failed"
            };
            Ok(json!({
                "ok": false,
                "status": status,
                "refused": is_refusal,
                "reason": reason,
                "action": action,
                "diagnostic": msg,
                "effects": effects,
            }))
        }
    }
}

fn handle_net_http_serve(
    env: &Arc<MountRuntimeEnv>,
    args: &JsonValue,
) -> Result<JsonValue, HostCallError> {
    let bind = args
        .get("bind")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| HostCallError::Fatal("net.http_serve requires 'bind'".into()))?
        .to_string();
    let handler_name = args
        .get("handler")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| HostCallError::Fatal("net.http_serve requires 'handler'".into()))?
        .to_string();
    let hmr_path = args
        .get("hmr_path")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    let max_requests = args
        .get("max_requests")
        .and_then(JsonValue::as_u64)
        .map(|n| n as usize);

    let mut watch_paths = Vec::new();
    if let Some(arr) = args.get("watch_paths").and_then(JsonValue::as_array) {
        for item in arr {
            if let Some(p) = item.as_str() {
                watch_paths.push(resolve_project_path(env, p));
            }
        }
    }

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let announce = std::thread::spawn(move || {
        if let Ok(addr) = ready_rx.recv() {
            eprintln!("grapheme: listening on http://{addr}");
        }
    });

    let config = HttpServeConfig {
        bind,
        hmr_path,
        watch_paths,
        watch_interval_ms: 250,
        max_requests,
        ready_addr_tx: Some(ready_tx),
        shutdown: None,
    };

    let env_for_req = Arc::clone(env);
    let result = net_http_serve(&env.policy_guard, config, move |req: HttpRequest| {
        let req_json = serde_json::to_value(&req).map_err(|e| e.to_string())?;
        let final_state = run_capability_entrypoint(
            Arc::clone(&env_for_req),
            Some(&handler_name),
            json!({
                "request": req_json,
                "context": env_for_req.mount_context,
            }),
        )
        .map_err(|e| e.to_string())?;

        extract_http_response(&final_state)
    })
    .map_err(|e| HostCallError::Fatal(e.to_string()));

    let _ = announce.join();
    result
}

fn extract_http_response(final_state: &JsonValue) -> Result<HttpResponse, String> {
    let raw = final_state.get("current").unwrap_or(final_state);
    // Unwrap Wasix host envelope `{ data, meta, error }` if the final step was a Wasm op.
    let candidate = if let Some(obj) = raw.as_object()
        && obj.contains_key("data")
        && obj.contains_key("meta")
        && obj.contains_key("error")
    {
        if let Some(err) = obj.get("error").and_then(JsonValue::as_str) {
            return Err(err.to_string());
        }
        obj.get("data").unwrap_or(raw)
    } else {
        raw
    };

    let looks_like_http_response = candidate.as_object().is_some_and(|obj| {
        obj.contains_key("status") || obj.contains_key("body") || obj.contains_key("body_base64")
    });
    if looks_like_http_response
        && let Ok(resp) = serde_json::from_value::<HttpResponse>(candidate.clone())
    {
        return Ok(resp);
    }

    if let Some(html) = candidate.get("html").and_then(JsonValue::as_str) {
        let status = candidate
            .get("status")
            .and_then(JsonValue::as_u64)
            .unwrap_or(200) as u16;
        return Ok(HttpResponse {
            status,
            headers: BTreeMap::from([(
                "content-type".to_string(),
                "text/html; charset=utf-8".to_string(),
            )]),
            body: html.to_string(),
            body_base64: None,
        });
    }

    if let Some(text) = candidate.as_str() {
        return Ok(HttpResponse {
            status: 200,
            headers: BTreeMap::from([(
                "content-type".to_string(),
                "text/plain; charset=utf-8".to_string(),
            )]),
            body: text.to_string(),
            body_base64: None,
        });
    }

    Ok(HttpResponse {
        status: 200,
        headers: BTreeMap::from([(
            "content-type".to_string(),
            "application/json; charset=utf-8".to_string(),
        )]),
        body: candidate.to_string(),
        body_base64: None,
    })
}

fn toml_opt_to_json(val: Option<&toml::Value>) -> JsonValue {
    match val {
        Some(v) => serde_json::to_value(v).unwrap_or_else(|_| json!({})),
        None => json!({}),
    }
}

struct NativeRpcWorker {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Drop for NativeRpcWorker {
    fn drop(&mut self) {
        // Close stdin first to signal a clean EOF shutdown to the worker.
        let _ = self.stdin.take();
        // Give the worker a brief moment to exit cleanly before terminating it.
        for _ in 0..20 {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct NativeRpcTarget {
    mount_key: String,
    loaded: LoadedCapabilityMount,
    project_root: PathBuf,
    allow: Vec<String>,
    config: JsonValue,
    worker: Mutex<Option<NativeRpcWorker>>,
    next_id: AtomicU64,
}

impl NativeRpcTarget {
    fn call(&self, module: &str, op: &str, args: &JsonValue) -> Result<JsonValue, HostCallError> {
        // Fail-closed grant admission check before spawning or invoking the native worker.
        if let Err(missing) =
            check_required_grants(&self.loaded.manifest.grants.requires, &self.allow)
        {
            return Err(HostCallError::Fatal(format!(
                "policy refused capability '{}' ({module}.{op}): missing grants [{}] under [capabilities.{}] in grapheme.toml",
                self.loaded.manifest.id,
                missing.join(", "),
                self.mount_key,
            )));
        }

        let policy_guard = PolicyGuard::from_grants(&self.project_root, &self.allow);
        policy_guard
            .check_native_exec()
            .map_err(|e| HostCallError::Fatal(e.to_string()))?;

        let bin_path = self.loaded.native_bin_path.as_ref().ok_or_else(|| {
            HostCallError::Fatal(format!(
                "capability '{}' missing runtime.native_bin",
                self.loaded.manifest.id
            ))
        })?;

        let mut guard = self
            .worker
            .lock()
            .map_err(|_| HostCallError::Fatal("native capability worker lock poisoned".into()))?;

        // Reap an exited worker before respawning.
        let needs_spawn = match guard.as_mut() {
            None => true,
            Some(w) => matches!(w.child.try_wait(), Ok(Some(_)) | Err(_)),
        };
        if needs_spawn {
            *guard = None;
            let context = json!({
                "mode": "rpc",
                "capability_id": self.loaded.manifest.id,
                "capability_dir": self.loaded.root_dir.display().to_string(),
                "project_root": self.project_root.display().to_string(),
                "config": self.config,
                "grants": self.allow,
            });
            let context_json = serde_json::to_string(&context)
                .map_err(|e| HostCallError::Fatal(format!("serialize rpc mount context: {e}")))?;

            let mut child = Command::new(bin_path)
                .arg("--rpc")
                .current_dir(&self.project_root)
                .env("GRAPHEME_MOUNT_CONTEXT", &context_json)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .map_err(|e| {
                    HostCallError::Fatal(format!(
                        "spawn native capability worker '{}': {e}",
                        bin_path.display()
                    ))
                })?;

            let stdin = child.stdin.take().ok_or_else(|| {
                HostCallError::Fatal(format!(
                    "native capability worker '{}' missing stdin pipe",
                    bin_path.display()
                ))
            })?;
            let stdout = child.stdout.take().ok_or_else(|| {
                HostCallError::Fatal(format!(
                    "native capability worker '{}' missing stdout pipe",
                    bin_path.display()
                ))
            })?;

            *guard = Some(NativeRpcWorker {
                child,
                stdin: Some(stdin),
                stdout: BufReader::new(stdout),
            });
        }

        let worker = guard
            .as_mut()
            .ok_or_else(|| HostCallError::Fatal("native capability worker unavailable".into()))?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let req = json!({
            "id": id,
            "module": module,
            "op": op,
            "args": args,
        });
        let req_line = serde_json::to_string(&req)
            .map_err(|e| HostCallError::Fatal(format!("serialize rpc request: {e}")))?;

        let stdin = worker
            .stdin
            .as_mut()
            .ok_or_else(|| HostCallError::Fatal("native capability worker stdin closed".into()))?;
        if let Err(e) = writeln!(stdin, "{req_line}").and_then(|_| stdin.flush()) {
            *guard = None;
            return Err(HostCallError::Fatal(format!(
                "write rpc request to '{}': {e}",
                self.loaded.manifest.id
            )));
        }

        let mut resp_line = String::new();
        loop {
            resp_line.clear();
            let n = match worker.stdout.read_line(&mut resp_line) {
                Ok(n) => n,
                Err(e) => {
                    *guard = None;
                    return Err(HostCallError::Fatal(format!(
                        "read rpc response from '{}': {e}",
                        self.loaded.manifest.id
                    )));
                }
            };
            if n == 0 {
                *guard = None;
                return Err(HostCallError::Fatal(format!(
                    "native capability worker '{}' closed stdout unexpectedly while handling {module}.{op}",
                    self.loaded.manifest.id
                )));
            }
            if !resp_line.trim().is_empty() {
                break;
            }
        }

        let resp: JsonValue = match serde_json::from_str(resp_line.trim()) {
            Ok(v) => v,
            Err(e) => {
                *guard = None;
                return Err(HostCallError::Fatal(format!(
                    "invalid json rpc response from '{}': {e}",
                    self.loaded.manifest.id
                )));
            }
        };

        if resp.get("id").and_then(JsonValue::as_u64) != Some(id) {
            *guard = None;
            return Err(HostCallError::Fatal(format!(
                "native capability worker '{}' returned mismatched rpc id (expected {id}, got {:?})",
                self.loaded.manifest.id,
                resp.get("id")
            )));
        }

        if resp.get("ok").and_then(JsonValue::as_bool) == Some(false) {
            let msg = resp
                .get("error")
                .and_then(JsonValue::as_str)
                .unwrap_or("native capability call failed");
            return Err(HostCallError::Fatal(msg.to_string()));
        }
        if let Some(err) = resp.get("error").and_then(JsonValue::as_str)
            && !err.is_empty()
        {
            return Err(HostCallError::Fatal(err.to_string()));
        }
        Ok(resp.get("data").cloned().unwrap_or(JsonValue::Null))
    }
}

/// Runtime dispatcher for external capabilities mounted in `grapheme.toml`.
///
/// Wires declared `compiler.modules` from project-configured `native` (via
/// persistent stdio NDJSON RPC worker `--rpc`) and `wasm` capabilities into
/// `GraphemeEngine` for `grapheme run` and `grapheme serve` server actions.
pub(crate) struct MountedProjectRuntime {
    manifests: Vec<ModuleManifest>,
    native_by_module: HashMap<String, Arc<NativeRpcTarget>>,
    wasm_by_module: HashMap<String, PathBuf>,
    wasix: Arc<WasixBackend>,
}

impl MountedProjectRuntime {
    pub(crate) fn is_empty(&self) -> bool {
        self.manifests.is_empty()
    }

    pub(crate) fn module_manifests(&self) -> Vec<ModuleManifest> {
        self.manifests.clone()
    }

    pub(crate) fn intercept(
        &self,
        call: &CapabilityCall,
    ) -> Option<Result<JsonValue, HostCallError>> {
        let module = call
            .module
            .as_deref()
            .or_else(|| call.capability.split('.').next())?
            .to_ascii_lowercase();
        let op = call.op.as_str();

        if let Some(target) = self.native_by_module.get(&module) {
            return Some(target.call(&module, op, &call.args));
        }
        if let Some(wasm_path) = self.wasm_by_module.get(&module) {
            let resolved_call = ResolvedModuleCall {
                module_id: module,
                op: op.to_string(),
                abi: ModuleAbi::WasixV1,
                wasm_path: Some(wasm_path.clone()),
                generation_id: None,
                content_hash: None,
            };
            let outcome = self
                .wasix
                .execute_call(wasm_path, &resolved_call, &call.args)
                .map_err(|e| HostCallError::Fatal(e.to_string()))
                .and_then(|envelope| {
                    if let Some(obj) = envelope.as_object()
                        && obj.contains_key("data")
                        && obj.contains_key("meta")
                        && obj.contains_key("error")
                    {
                        if let Some(err) = obj.get("error").and_then(JsonValue::as_str) {
                            return Err(HostCallError::Fatal(err.to_string()));
                        }
                        return Ok(obj.get("data").cloned().unwrap_or(JsonValue::Null));
                    }
                    Ok(envelope)
                });
            return Some(outcome);
        }
        None
    }
}

/// Resolve runtime dispatch targets for project-configured capabilities in
/// `grapheme.toml`.
pub(crate) fn load_project_mounted_runtime(
    project_root: &Path,
    capabilities: &BTreeMap<String, CapabilityMountConfig>,
) -> Result<MountedProjectRuntime, CompilerError> {
    let search_dirs = capability_search_dirs_for_project(Some(project_root));
    let mut manifests = Vec::new();
    let mut native_by_module = HashMap::new();
    let mut wasm_by_module = HashMap::new();

    for (mount_key, cfg) in capabilities {
        let Some(manifest_path) = resolve_capability_manifest_path_versioned(
            mount_key,
            Some(project_root),
            cfg.source.as_deref(),
            cfg.version.as_deref(),
            &search_dirs,
        ) else {
            continue;
        };
        let loaded = load_capability_manifest(&manifest_path)
            .map_err(|e| CompilerError::RuntimeError(e.to_string()))?;
        if let Some(sha) = cfg.sha256.as_deref() {
            crate::pkg::verify_pinned_sha256(&loaded.manifest.id, &loaded.root_dir, sha)?;
        }

        let Some(compiler) = loaded.manifest.compiler.as_ref() else {
            continue;
        };
        let is_native = matches!(loaded.manifest.runtime.kind, CapabilityRuntimeKind::Native)
            && loaded.native_bin_path.is_some();

        let shared_native_target = if is_native {
            Some(Arc::new(NativeRpcTarget {
                mount_key: mount_key.clone(),
                loaded: loaded.clone(),
                project_root: project_root.to_path_buf(),
                allow: cfg.allow.clone(),
                config: toml_opt_to_json(cfg.config.as_ref()),
                worker: Mutex::new(None),
                next_id: AtomicU64::new(0),
            }))
        } else {
            None
        };

        for (mut mod_manifest, maybe_wasm) in loaded.to_module_manifests() {
            let mod_id = mod_manifest.module_id.clone();
            let backing = compiler
                .modules
                .iter()
                .find(|m| m.module_id.eq_ignore_ascii_case(&mod_id))
                .and_then(|m| m.backing.as_deref())
                .map(str::to_ascii_lowercase);

            if let Some(wasm_path) = maybe_wasm {
                mod_manifest.abi = ModuleAbi::MirV1;
                wasm_by_module.insert(mod_id, wasm_path);
                manifests.push(mod_manifest);
            } else if let Some(ref target) = shared_native_target
                && !matches!(backing.as_deref(), Some("client"))
            {
                mod_manifest.abi = ModuleAbi::MirV1;
                native_by_module.insert(mod_id, Arc::clone(target));
                manifests.push(mod_manifest);
            }
        }
    }

    Ok(MountedProjectRuntime {
        manifests,
        native_by_module,
        wasm_by_module,
        wasix: Arc::new(WasixBackend::new()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write as IoWrite};
    use std::net::TcpStream;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn mounted_capability_fails_closed_when_grants_are_missing() {
        let dir = temp_dir("grapheme_mount_denied");
        fs::write(
            dir.join("cap.gr"),
            "query Run($context: Any) {\n  core.echo(message: \"hi\")\n}\n",
        )
        .expect("write gr");
        let manifest_path = dir.join("capability.json");
        fs::write(
            &manifest_path,
            r#"{
              "$schema": "grapheme.capability/v1",
              "id": "demo",
              "version": "0.1.0",
              "runtime": { "kind": "gr", "entry_gr": "cap.gr" },
              "cli": { "command": "demo", "entry": "Run" },
              "grants": { "requires": ["net.listen", "fs.read"] }
            }"#,
        )
        .expect("write manifest");

        let loaded = load_capability_manifest(&manifest_path).expect("load");
        let resolved = ResolvedCliCapability {
            command: "demo".to_string(),
            mount_key: "demo".to_string(),
            loaded,
            project_root: dir.clone(),
            allow: vec!["fs.read:./".to_string()],
            config: json!({}),
        };

        let err = execute_mounted_capability(resolved, &[])
            .expect_err("missing net.listen must fail closed")
            .to_string();
        assert!(err.contains("net.listen"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mounted_gr_capability_runs_http_serve_and_fs_read_end_to_end() {
        let dir = temp_dir("grapheme_mount_e2e");
        fs::write(dir.join("hello.txt"), "hello from mounted gr capability").expect("write file");
        fs::write(
            dir.join("cap.gr"),
            r#"
query ServeCli($context: Any) {
  net.http_serve(bind: "127.0.0.1:0", handler: "HandleRequest", max_requests: 1)
}

query HandleRequest($request: Any, $context: Any) {
  fs.read_file(path: "hello.txt")
}
"#,
        )
        .expect("write gr");
        let manifest_path = dir.join("capability.json");
        fs::write(
            &manifest_path,
            r#"{
              "$schema": "grapheme.capability/v1",
              "id": "demo-http",
              "version": "0.1.0",
              "runtime": { "kind": "gr", "entry_gr": "cap.gr" },
              "cli": { "command": "demo-http", "entry": "ServeCli" },
              "grants": { "requires": ["net.listen", "fs.read"] }
            }"#,
        )
        .expect("write manifest");

        // Use a dedicated ephemeral port picked via TcpListener so we know where to connect.
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
        let port = probe.local_addr().expect("addr").port();
        drop(probe);

        let bind_addr = format!("127.0.0.1:{port}");
        fs::write(
            dir.join("cap.gr"),
            format!(
                r#"
query ServeCli($context: Any) {{
  net.http_serve(bind: "{bind_addr}", handler: "HandleRequest", max_requests: 1)
}}

query HandleRequest($request: Any, $context: Any) {{
  fs.read_file(path: "hello.txt")
}}
"#
            ),
        )
        .expect("write gr with port");

        let loaded = load_capability_manifest(&manifest_path).expect("load");
        let resolved = ResolvedCliCapability {
            command: "demo-http".to_string(),
            mount_key: "demo-http".to_string(),
            loaded,
            project_root: dir.clone(),
            allow: vec![
                "net.listen:127.0.0.1:*".to_string(),
                "fs.read:./".to_string(),
            ],
            config: json!({}),
        };

        let server = std::thread::spawn(move || execute_mounted_capability(resolved, &[]));

        let mut response = String::new();
        for _ in 0..50 {
            if let Ok(mut stream) = TcpStream::connect(&bind_addr) {
                stream
                    .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                    .expect("write");
                stream.read_to_string(&mut response).expect("read");
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        server
            .join()
            .expect("join server")
            .expect("capability server succeeded");
        assert!(response.contains("HTTP/1.1 200 OK"), "{response}");
        assert!(
            response.contains("hello from mounted gr capability"),
            "{response}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compiler_invoke_action_enforces_expose_and_policy_refusals() {
        let dir = temp_dir("grapheme_mount_action");
        fs::write(
            dir.join("cap.gr"),
            "query Run($context: Any) { core.echo(message: \"ok\") }\n",
        )
        .expect("write cap");
        let manifest_path = dir.join("capability.json");
        fs::write(
            &manifest_path,
            r#"{
              "$schema": "grapheme.capability/v1",
              "id": "demo-action",
              "version": "0.1.0",
              "runtime": { "kind": "gr", "entry_gr": "cap.gr" },
              "cli": { "command": "demo-action", "entry": "Run" },
              "grants": { "requires": ["fs.read", "compiler.compile"] }
            }"#,
        )
        .expect("write manifest");

        let route_source = r#"
state PostState {
  current_slug: String = "unset"
  note: String = ""
}

mutation Load($slug: String) on PostState {
  apply { current_slug: $slug }
}

mutation SaveNote($text: String) on PostState {
  apply { note: $text }
}

mutation SecretReset on PostState {
  apply { note: "wiped" }
}

task ForbiddenSql on PostState {
  sql.query(connection: "prod", sql: "select 1")
  |> apply { note: "ran" }
}

view PostView on PostState {
  Column {
    heading: Text("{$current_slug}: {$note}")
  }
}

glyph PostPage on PostState {
  expose SaveNote, ForbiddenSql
  PostView
}
"#;
        let route_path = dir.join("route.gr");
        fs::write(&route_path, route_source).expect("write route");

        let loaded = load_capability_manifest(&manifest_path).expect("load");
        let compiled = Compiler::compile_source(
            "query Run($context: Any) { core.echo(message: \"ok\") }\n",
            CompilerOptions::default(),
        )
        .expect("compile cap");
        let policy_guard = PolicyGuard::from_grants(
            &dir,
            &["fs.read:./".to_string(), "compiler.compile".to_string()],
        );
        let env = Arc::new(MountRuntimeEnv {
            compiled,
            loaded,
            policy_guard,
            project_root: dir.clone(),
            project_element_catalog: ElementCatalog::builtin(),
            project_capability_catalog: CapabilityCatalog::empty(),
            project_runtime: None,
            mount_context: json!({}),
            wasm_modules: HashMap::new(),
            wasix: Arc::new(WasixBackend::new()),
            route_compile_cache: Mutex::new(HashMap::new()),
        });

        // 1. Exposed action succeeds, runs Load($slug), and populates route compile cache.
        let ok = handle_compiler_invoke_action(
            &env,
            &json!({
                "path": "route.gr",
                "action": "SaveNote",
                "payload": { "text": "hello server action" },
                "loader": "Load",
                "loader_args": { "slug": "my-post" },
                "client_state": { "current_slug": "client-override" },
            }),
        )
        .expect("invoke ok");
        assert_eq!(ok["ok"], true, "{ok}");
        assert_eq!(ok["status"], 200, "{ok}");
        assert_eq!(ok["state"]["current_slug"], "client-override", "{ok}");
        assert_eq!(ok["state"]["note"], "hello server action", "{ok}");
        assert_eq!(env.route_compile_cache.lock().unwrap().len(), 1);

        // 2. Unexposed action fails closed with 403.
        let unexposed = handle_compiler_invoke_action(
            &env,
            &json!({
                "path": "route.gr",
                "action": "SecretReset",
            }),
        )
        .expect("unexposed response");
        assert_eq!(unexposed["ok"], false, "{unexposed}");
        assert_eq!(unexposed["status"], 403, "{unexposed}");
        assert_eq!(unexposed["refused"], true, "{unexposed}");
        assert_eq!(unexposed["reason"], "not_exposed", "{unexposed}");

        // 3. Exposed task calling ungranted sql.query is refused by PolicyGuard with 403.
        let refused = handle_compiler_invoke_action(
            &env,
            &json!({
                "path": "route.gr",
                "action": "ForbiddenSql",
            }),
        )
        .expect("refused response");
        assert_eq!(refused["ok"], false, "{refused}");
        assert_eq!(refused["status"], 403, "{refused}");
        assert_eq!(refused["refused"], true, "{refused}");
        assert_eq!(refused["reason"], "capability_refused", "{refused}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gr_capability_writes_files_under_fs_write_grant_and_fails_closed_without_it() {
        let dir = std::env::temp_dir().join(format!(
            "grapheme_mount_fs_write_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("input.txt"), "hello from gr").expect("write input");

        let entry_gr = r#"
query Run($context: Any) {
  fs.read_file(path: "input.txt", pass: { target: "out/copied.txt" })
  |> fs.write_file(path: $state.pass.target, content: $state.content)
}
"#;
        fs::write(dir.join("copy.gr"), entry_gr).expect("write copy.gr");
        let manifest_path = dir.join("capability.json");
        fs::write(
            &manifest_path,
            r#"{
              "$schema": "grapheme.capability/v1",
              "id": "copy",
              "version": "0.1.0",
              "runtime": { "kind": "gr", "entry_gr": "copy.gr" },
              "cli": { "command": "copy", "entry": "Run" },
              "grants": { "requires": ["fs.read", "fs.write"] }
            }"#,
        )
        .expect("write manifest");

        let loaded = load_capability_manifest(&manifest_path).expect("load");
        let resolved_no_write = ResolvedCliCapability {
            command: "copy".to_string(),
            mount_key: "copy".to_string(),
            loaded: loaded.clone(),
            project_root: dir.clone(),
            allow: vec!["fs.read:./".to_string()],
            config: json!({}),
        };
        let err = execute_mounted_capability(resolved_no_write, &[])
            .expect_err("missing fs.write must fail closed");
        assert!(err.to_string().contains("fs.write"), "{err}");

        let resolved_ok = ResolvedCliCapability {
            command: "copy".to_string(),
            mount_key: "copy".to_string(),
            loaded,
            project_root: dir.clone(),
            allow: vec!["fs.read:./".to_string(), "fs.write:./out".to_string()],
            config: json!({}),
        };
        execute_mounted_capability(resolved_ok, &[]).expect("copy capability succeeds");
        assert_eq!(
            fs::read_to_string(dir.join("out/copied.txt")).expect("read copied"),
            "hello from gr"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    fn write_syntax_capability(dir: &Path, id: &str, keyword: &str, wasm_name: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("syntax.gr"),
            format!(
                "syntax {keyword} on Store {{\n    clause track <op: Query | Mutation>\n    verify with check_shared\n}}\n"
            ),
        )
        .unwrap();
        fs::write(
            dir.join("entry.gr"),
            "query Stub() -> Bool { return true }\n",
        )
        .unwrap();
        fs::write(dir.join(wasm_name), b"\0asm\x01\0\0\0").unwrap();
        fs::write(
            dir.join("capability.json"),
            format!(
                r#"{{
                  "$schema": "grapheme.capability/v1",
                  "id": "{id}",
                  "version": "0.1.0",
                  "runtime": {{ "kind": "gr", "entry_gr": "entry.gr" }},
                  "compiler": {{
                    "syntax_source": "syntax.gr",
                    "verifier_wasm": "{wasm_name}"
                  }}
                }}"#
            ),
        )
        .unwrap();
    }

    #[test]
    fn shared_verifier_fn_across_keywords_does_not_overwrite_and_conflicts_fail() {
        let dir = temp_dir("grapheme_mount_verifier_conflict");
        write_syntax_capability(&dir.join("audit-a"), "audit-a", "audit", "a.wasm");
        write_syntax_capability(&dir.join("probe-b"), "probe-b", "probe", "b.wasm");

        let mut capabilities = BTreeMap::new();
        capabilities.insert(
            "audit-a".to_string(),
            CapabilityMountConfig {
                source: Some(dir.join("audit-a").display().to_string()),
                ..CapabilityMountConfig::default()
            },
        );
        capabilities.insert(
            "probe-b".to_string(),
            CapabilityMountConfig {
                source: Some(dir.join("probe-b").display().to_string()),
                ..CapabilityMountConfig::default()
            },
        );
        let (_el, _caps, syntax, verifier) = load_project_mounted_catalogs(&dir, &capabilities)
            .expect("distinct keywords may share a verifier fn name");
        assert!(syntax.syntax("audit").is_some());
        assert!(syntax.syntax("probe").is_some());
        let debug = format!("{verifier:?}");
        assert!(debug.contains("audit"), "{debug}");
        assert!(debug.contains("probe"), "{debug}");

        write_syntax_capability(&dir.join("audit-b"), "audit-b", "audit", "c.wasm");
        capabilities.insert(
            "audit-b".to_string(),
            CapabilityMountConfig {
                source: Some(dir.join("audit-b").display().to_string()),
                ..CapabilityMountConfig::default()
            },
        );
        let err = load_project_mounted_catalogs(&dir, &capabilities)
            .expect_err("same keyword with different wasm must fail")
            .to_string();
        assert!(
            err.contains("conflicting") || err.contains("SYN003"),
            "{err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn mounted_native_rpc_worker_enforces_grants_and_stays_warm() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("grapheme_mount_native_rpc");
        let cap_dir = dir.join("fake-unkernel");
        fs::create_dir_all(&cap_dir).unwrap();

        let worker_path = cap_dir.join("worker.sh");
        fs::write(
            &worker_path,
            r#"#!/usr/bin/env bash
set -euo pipefail
count=0
while IFS= read -r line; do
  [ -z "$line" ] && continue
  count=$((count + 1))
  printf '{"id":%d,"ok":true,"data":{"count":%d,"pid":%d,"mode":"rpc"}}\n' "$count" "$count" "$$"
done
"#,
        )
        .unwrap();
        fs::set_permissions(&worker_path, fs::Permissions::from_mode(0o755)).unwrap();

        fs::write(
            cap_dir.join("capability.json"),
            r#"{
              "$schema": "grapheme.capability/v1",
              "id": "fakevm",
              "version": "0.1.0",
              "runtime": { "kind": "native", "native_bin": "worker.sh" },
              "cli": { "command": "fakevm", "summary": "Fake VM", "interactive": true },
              "compiler": {
                "modules": [
                  {
                    "module_id": "fakevm",
                    "backing": "host",
                    "ops": [
                      { "op": "ping", "effect": "io", "args": [] }
                    ]
                  }
                ]
              },
              "grants": { "requires": ["exec.native"] }
            }"#,
        )
        .unwrap();

        let call = CapabilityCall {
            capability: "fakevm.ping".to_string(),
            module: Some("fakevm".to_string()),
            op: "ping".to_string(),
            args: json!({}),
            arg_count: 0,
            step_index: 0,
        };

        // 1. Fail-closed when exec.native grant is missing.
        let mut denied_caps = BTreeMap::new();
        denied_caps.insert(
            "fakevm".to_string(),
            CapabilityMountConfig {
                source: Some(cap_dir.display().to_string()),
                allow: vec![],
                ..CapabilityMountConfig::default()
            },
        );
        let denied_rt = load_project_mounted_runtime(&dir, &denied_caps).expect("load denied rt");
        let err = denied_rt
            .intercept(&call)
            .expect("handled")
            .expect_err("must refuse without exec.native");
        let err_debug = format!("{err:?}");
        assert!(
            err_debug.contains("exec.native"),
            "unexpected refusal: {err_debug}"
        );

        // 2. Allowed: worker spawns lazily and stays warm (same PID, incrementing count).
        let mut allowed_caps = BTreeMap::new();
        allowed_caps.insert(
            "fakevm".to_string(),
            CapabilityMountConfig {
                source: Some(cap_dir.display().to_string()),
                allow: vec!["exec.native".to_string()],
                ..CapabilityMountConfig::default()
            },
        );
        let allowed_rt =
            load_project_mounted_runtime(&dir, &allowed_caps).expect("load allowed rt");
        let first = allowed_rt
            .intercept(&call)
            .expect("handled")
            .expect("first call succeeds");
        let second = allowed_rt
            .intercept(&call)
            .expect("handled")
            .expect("second call succeeds");

        assert_eq!(first["count"], 1);
        assert_eq!(second["count"], 2);
        assert_eq!(
            first["pid"], second["pid"],
            "worker should stay warm across calls"
        );

        drop(allowed_rt);
        let _ = fs::remove_dir_all(&dir);
    }
}

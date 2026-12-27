//! Unified external capability mount manifest loader (`grapheme.capability/v1`).
//!
//! External capabilities extend Grapheme across three seams using one manifest:
//! 1. **CLI mount** (`grapheme <command> [args…]`)
//! 2. **Compiler mount** (`element_catalog` + typed `modules` signatures)
//! 3. **Runtime mount** (`.gr` orchestrator, `.wasm` WASI/WASIX module, hybrid,
//!    or opt-in native binary gated by `exec.native`)

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::module_manifest::{EffectKind, ExportedOp, ModuleAbi, ModuleManifest, ResourceLimits};

/// Schema identifier for a unified external capability mount manifest.
pub const CAPABILITY_MOUNT_SCHEMA: &str = "grapheme.capability/v1";

/// Runtime packaging kind for an external capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityRuntimeKind {
    /// Pure `.gr` workflow capability.
    Gr,
    /// Pure WASI/WASIX `.wasm` capability.
    Wasm,
    /// `.gr` orchestrator paired with a sandboxed WASI/WASIX `.wasm` worker.
    Hybrid,
    /// Native OS executable escape hatch (requires explicit `exec.native` grant).
    Native,
}

/// Runtime entrypoints declared in `grapheme.capability/v1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityRuntimeSpec {
    pub kind: CapabilityRuntimeKind,
    #[serde(default)]
    pub entry_gr: Option<String>,
    #[serde(default)]
    pub wasm: Option<String>,
    #[serde(default)]
    pub native_bin: Option<String>,
    #[serde(default)]
    pub abi: Option<String>,
    #[serde(default)]
    pub content_sha256: Option<String>,
}

/// Optional CLI subcommand exposed by a mounted capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityCliSpec {
    /// Subcommand name (`grapheme <command>`).
    pub command: String,
    #[serde(default)]
    pub summary: Option<String>,
    /// Entrypoint glyph/query/mutation/task inside `entry_gr` (or op for pure `.wasm`).
    #[serde(default)]
    pub entry: Option<String>,
    /// When true for a `native` capability, inherit the terminal's stdin/stdout/stderr
    /// instead of piping mount context JSON onto stdin (context is always provided via
    /// the `GRAPHEME_MOUNT_CONTEXT` environment variable).
    #[serde(default)]
    pub interactive: bool,
}

/// Named argument declaration for an exported capability op.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityArgDecl {
    pub name: String,
    #[serde(rename = "type", default = "default_arg_type")]
    pub ty: String,
    #[serde(default)]
    pub required: bool,
}

fn default_arg_type() -> String {
    "Any".to_string()
}

/// Operation declaration inside a capability's `compiler.modules` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityOpDecl {
    pub op: String,
    #[serde(default = "default_effect")]
    pub effect: String,
    #[serde(default)]
    pub args: Vec<CapabilityArgDecl>,
    #[serde(default)]
    pub input_schema_ref: Option<String>,
    #[serde(default)]
    pub output_schema_ref: Option<String>,
}

fn default_effect() -> String {
    "io".to_string()
}

/// Module namespace exported by a mounted capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityModuleDecl {
    pub module_id: String,
    /// Optional runtime backing hint: `"wasm"`, `"host"`, or `"client"`.
    #[serde(default)]
    pub backing: Option<String>,
    pub ops: Vec<CapabilityOpDecl>,
}

/// Compiler integration declared by a mounted capability.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityCompilerSpec {
    #[serde(default)]
    pub element_catalog: Option<String>,
    /// Precompiled `grapheme-syntax/1` JSON catalog (`syntax.catalog.json`, RFC-0021).
    #[serde(default)]
    pub syntax_catalog: Option<String>,
    /// Declarative `syntax.gr` source file (RFC-0021).
    #[serde(default)]
    pub syntax_source: Option<String>,
    /// Optional pure zero-grant Wasm verifier module for `verify with <fn>` (RFC-0021).
    #[serde(default)]
    pub verifier_wasm: Option<String>,
    #[serde(default)]
    pub modules: Vec<CapabilityModuleDecl>,
}

/// Permissions required by a mounted capability (enforced fail-closed).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityGrantsSpec {
    #[serde(default)]
    pub requires: Vec<String>,
}

/// Project scaffolding template shipped inside a capability package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityTemplateDecl {
    /// Short template identifier (e.g. `"starter"`, `"fullstack"`).
    pub id: String,
    #[serde(default)]
    pub summary: Option<String>,
    /// Relative directory inside the capability package containing template files.
    pub dir: String,
}

/// On-disk `capability.json` (`grapheme.capability/v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityMountManifest {
    #[serde(rename = "$schema")]
    pub schema: String,
    pub id: String,
    pub version: String,
    /// Optional Grapheme compatibility constraint (e.g. `">=0.13.1"`, `"^0.14"`).
    #[serde(default)]
    pub grapheme_version: Option<String>,
    /// Optional relative directory of static assets bundled inside the package.
    #[serde(default)]
    pub assets_dir: Option<String>,
    pub runtime: CapabilityRuntimeSpec,
    #[serde(default)]
    pub cli: Option<CapabilityCliSpec>,
    #[serde(default)]
    pub compiler: Option<CapabilityCompilerSpec>,
    #[serde(default)]
    pub grants: CapabilityGrantsSpec,
    /// Optional reusable project templates shipped by this capability.
    #[serde(default)]
    pub templates: Vec<CapabilityTemplateDecl>,
}

/// Validated, path-resolved capability mount ready for CLI/compiler/runtime wiring.
#[derive(Debug, Clone)]
pub struct LoadedCapabilityMount {
    pub manifest: CapabilityMountManifest,
    pub manifest_path: PathBuf,
    pub root_dir: PathBuf,
    pub raw_json: String,
    pub entry_gr_path: Option<PathBuf>,
    pub wasm_path: Option<PathBuf>,
    pub native_bin_path: Option<PathBuf>,
    pub element_catalog_path: Option<PathBuf>,
    pub syntax_catalog_path: Option<PathBuf>,
    pub syntax_source_path: Option<PathBuf>,
    pub verifier_wasm_path: Option<PathBuf>,
}

/// Errors while discovering, loading, or validating a capability mount.
#[derive(Debug, Error)]
pub enum CapabilityMountError {
    #[error("failed to read capability manifest '{path}': {source}")]
    ReadFailed {
        path: String,
        source: std::io::Error,
    },
    #[error("invalid capability manifest '{path}': {reason}")]
    InvalidManifest { path: String, reason: String },
    #[error(
        "capability '{id}' requires Grapheme {required}, but this binary is Grapheme {current} — please upgrade `grapheme` or install a compatible version of '{id}'"
    )]
    IncompatibleVersion {
        id: String,
        required: String,
        current: String,
    },
    #[error("capability '{id}' references missing file '{file}' (from '{manifest}')")]
    MissingAsset {
        id: String,
        file: String,
        manifest: String,
    },
    #[error("capability '{id}' digest mismatch for '{file}': expected {expected}, got {actual}")]
    DigestMismatch {
        id: String,
        file: String,
        expected: String,
        actual: String,
    },
}

impl LoadedCapabilityMount {
    /// Convert declared `compiler.modules` into runtime `ModuleManifest` entries
    /// paired with their optional `.wasm` module path.
    pub fn to_module_manifests(&self) -> Vec<(ModuleManifest, Option<PathBuf>)> {
        let Some(compiler) = self.manifest.compiler.as_ref() else {
            return Vec::new();
        };

        let mut out = Vec::with_capacity(compiler.modules.len());
        for module in &compiler.modules {
            let backing = module.backing.as_deref().map(str::to_ascii_lowercase);
            let uses_wasm = match backing.as_deref() {
                Some("wasm") => self.wasm_path.is_some(),
                Some("host") | Some("native") | Some("client") | Some("gr") => false,
                _ => {
                    matches!(self.manifest.runtime.kind, CapabilityRuntimeKind::Wasm)
                        && self.wasm_path.is_some()
                }
            };
            let wasm_path = if uses_wasm {
                self.wasm_path.clone()
            } else {
                None
            };
            let abi = if wasm_path.is_some() {
                ModuleAbi::WasixV1
            } else {
                ModuleAbi::MirV1
            };
            let exported_ops = module
                .ops
                .iter()
                .map(|op| ExportedOp {
                    op: op.op.clone(),
                    input_schema_ref: op.input_schema_ref.clone(),
                    output_schema_ref: op.output_schema_ref.clone(),
                    effect: parse_effect_kind(&op.effect),
                })
                .collect();

            out.push((
                ModuleManifest {
                    module_id: module.module_id.to_ascii_lowercase(),
                    version: self.manifest.version.clone(),
                    abi,
                    entrypoint: format!("{}.main", module.module_id.to_ascii_lowercase()),
                    exported_ops,
                    required_capabilities: Vec::new(),
                    limits: ResourceLimits {
                        max_cpu_ms: 30_000,
                        max_memory_mb: 256,
                        max_io_bytes: 16 * 1024 * 1024,
                        max_network_calls: 0,
                    },
                },
                wasm_path,
            ));
        }
        out
    }
}

/// Load and validate a `grapheme.capability/v1` manifest from disk.
pub fn load_capability_manifest(
    manifest_path: &Path,
) -> Result<LoadedCapabilityMount, CapabilityMountError> {
    let raw_json =
        fs::read_to_string(manifest_path).map_err(|source| CapabilityMountError::ReadFailed {
            path: manifest_path.display().to_string(),
            source,
        })?;

    let manifest: CapabilityMountManifest =
        serde_json::from_str(&raw_json).map_err(|err| CapabilityMountError::InvalidManifest {
            path: manifest_path.display().to_string(),
            reason: format!("json parse failed: {err}"),
        })?;

    validate_manifest(&manifest, manifest_path)?;

    let root_dir = manifest_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let entry_gr_path = resolve_optional_asset(
        &manifest.id,
        manifest_path,
        &root_dir,
        manifest.runtime.entry_gr.as_deref(),
    )?;
    let wasm_path = resolve_optional_asset(
        &manifest.id,
        manifest_path,
        &root_dir,
        manifest.runtime.wasm.as_deref(),
    )?;
    let native_bin_path = resolve_optional_asset(
        &manifest.id,
        manifest_path,
        &root_dir,
        manifest.runtime.native_bin.as_deref(),
    )?;
    let element_catalog_path = resolve_optional_asset(
        &manifest.id,
        manifest_path,
        &root_dir,
        manifest
            .compiler
            .as_ref()
            .and_then(|c| c.element_catalog.as_deref()),
    )?;
    let syntax_catalog_path = resolve_optional_asset(
        &manifest.id,
        manifest_path,
        &root_dir,
        manifest
            .compiler
            .as_ref()
            .and_then(|c| c.syntax_catalog.as_deref()),
    )?;
    let syntax_source_path = resolve_optional_asset(
        &manifest.id,
        manifest_path,
        &root_dir,
        manifest
            .compiler
            .as_ref()
            .and_then(|c| c.syntax_source.as_deref()),
    )?;
    let verifier_wasm_path = resolve_optional_asset(
        &manifest.id,
        manifest_path,
        &root_dir,
        manifest
            .compiler
            .as_ref()
            .and_then(|c| c.verifier_wasm.as_deref()),
    )?;

    for tpl in &manifest.templates {
        let resolved_tpl =
            resolve_optional_asset(&manifest.id, manifest_path, &root_dir, Some(&tpl.dir))?;
        if let Some(dir_path) = resolved_tpl
            && !dir_path.is_dir()
        {
            return Err(CapabilityMountError::InvalidManifest {
                path: manifest_path.display().to_string(),
                reason: format!(
                    "capability '{}' template '{}' dir '{}' is not a directory",
                    manifest.id, tpl.id, tpl.dir
                ),
            });
        }
    }

    if let Some(expected_sha) = manifest.runtime.content_sha256.as_deref() {
        let target = wasm_path
            .as_ref()
            .or(entry_gr_path.as_ref())
            .or(native_bin_path.as_ref());
        if let Some(target_path) = target {
            let bytes =
                fs::read(target_path).map_err(|source| CapabilityMountError::ReadFailed {
                    path: target_path.display().to_string(),
                    source,
                })?;
            let actual = hex::encode(Sha256::digest(&bytes));
            if !actual.eq_ignore_ascii_case(expected_sha.trim()) {
                return Err(CapabilityMountError::DigestMismatch {
                    id: manifest.id.clone(),
                    file: target_path.display().to_string(),
                    expected: expected_sha.to_string(),
                    actual,
                });
            }
        }
    }

    Ok(LoadedCapabilityMount {
        manifest,
        manifest_path: manifest_path.to_path_buf(),
        root_dir,
        raw_json,
        entry_gr_path,
        wasm_path,
        native_bin_path,
        element_catalog_path,
        syntax_catalog_path,
        syntax_source_path,
        verifier_wasm_path,
    })
}

/// Resolve the path to a capability's `capability.json` from an explicit
/// `source` path (e.g. from `grapheme.toml`) or search directories
/// (`$GRAPHEME_CAPABILITY_PATH`, `~/.grapheme/capabilities`).
pub fn resolve_capability_manifest_path(
    name: &str,
    project_root: Option<&Path>,
    configured_source: Option<&str>,
    extra_search_dirs: &[PathBuf],
) -> Option<PathBuf> {
    resolve_capability_manifest_path_versioned(
        name,
        project_root,
        configured_source,
        None,
        extra_search_dirs,
    )
}

/// Like [`resolve_capability_manifest_path`], also honoring an optional exact
/// `version` subdirectory (`<dir>/<name>/<version>/capability.json`) and
/// `<dir>/<name>/current/capability.json`.
pub fn resolve_capability_manifest_path_versioned(
    name: &str,
    project_root: Option<&Path>,
    configured_source: Option<&str>,
    version: Option<&str>,
    extra_search_dirs: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(source) = configured_source {
        let source_path = Path::new(source);
        let candidate = if source_path.is_absolute() {
            source_path.to_path_buf()
        } else if let Some(root) = project_root {
            root.join(source_path)
        } else {
            source_path.to_path_buf()
        };
        if candidate.is_file() {
            return Some(candidate);
        }
        let nested = candidate.join("capability.json");
        if nested.is_file() {
            return Some(nested);
        }
    }

    let wanted_ver = version.map(str::trim).filter(|s| !s.is_empty());

    for dir in extra_search_dirs {
        if let Some(ver) = wanted_ver {
            let versioned = dir.join(name).join(ver).join("capability.json");
            if versioned.is_file() {
                return Some(versioned);
            }
        }
        let candidates = [
            dir.join(name).join("current").join("capability.json"),
            dir.join(name).join("capability.json"),
            dir.join(format!("{name}.capability.json")),
        ];
        for candidate in candidates {
            if !candidate.is_file() {
                continue;
            }
            if let Some(ver) = wanted_ver
                && !manifest_version_matches(&candidate, ver)
            {
                continue;
            }
            return Some(candidate);
        }
    }

    None
}

fn manifest_version_matches(manifest_path: &Path, wanted: &str) -> bool {
    let Ok(raw) = fs::read_to_string(manifest_path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    let Some(actual) = val.get("version").and_then(serde_json::Value::as_str) else {
        return false;
    };
    if actual.trim() == wanted.trim() {
        return true;
    }
    matches!(check_grapheme_version_compat(wanted, actual), Ok(true))
}

/// Discover all installed `capability.json` manifests across `search_dirs`
/// (deduplicated by capability `id`, keeping the first search dir match).
pub fn discover_installed_capabilities(search_dirs: &[PathBuf]) -> Vec<LoadedCapabilityMount> {
    let mut seen_ids = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for dir in search_dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        paths.sort();
        for path in paths {
            let candidate = if path.is_dir() {
                let current = path.join("current").join("capability.json");
                if current.is_file() {
                    current
                } else {
                    path.join("capability.json")
                }
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".capability.json"))
            {
                path
            } else {
                continue;
            };
            if !candidate.is_file() {
                continue;
            }
            if let Ok(loaded) = load_capability_manifest(&candidate)
                && seen_ids.insert(loaded.manifest.id.clone())
            {
                out.push(loaded);
            }
        }
    }
    out
}

/// Check whether `current` (e.g. `"0.13.1"`) satisfies a semver constraint
/// expression `required` (comma-separated clauses supporting `>=`, `>`, `<=`,
/// `<`, `=`, `^`, `~`, or exact `"0.13.1"`).
pub fn check_grapheme_version_compat(required: &str, current: &str) -> Result<bool, String> {
    let cur = parse_semver_tuple(current)
        .ok_or_else(|| format!("invalid current version '{current}'"))?;
    let trimmed = required.trim();
    if trimmed.is_empty() || trimmed == "*" {
        return Ok(true);
    }
    for raw_clause in trimmed.split(',') {
        let clause = raw_clause.trim();
        if clause.is_empty() {
            continue;
        }
        let ok = if let Some(rest) = clause.strip_prefix(">=") {
            let v = parse_semver_partial(rest)?;
            cur >= v
        } else if let Some(rest) = clause.strip_prefix("<=") {
            let v = parse_semver_partial(rest)?;
            cur <= v
        } else if let Some(rest) = clause.strip_prefix('>') {
            let v = parse_semver_partial(rest)?;
            cur > v
        } else if let Some(rest) = clause.strip_prefix('<') {
            let v = parse_semver_partial(rest)?;
            cur < v
        } else if let Some(rest) = clause.strip_prefix('^') {
            let v = parse_semver_partial(rest)?;
            let upper = if v.0 > 0 {
                (v.0 + 1, 0, 0)
            } else if v.1 > 0 {
                (0, v.1 + 1, 0)
            } else {
                (0, 0, v.2 + 1)
            };
            cur >= v && cur < upper
        } else if let Some(rest) = clause.strip_prefix('~') {
            let v = parse_semver_partial(rest)?;
            cur >= v && cur < (v.0, v.1 + 1, 0)
        } else {
            let rest = clause.strip_prefix('=').unwrap_or(clause);
            let v = parse_semver_partial(rest)?;
            cur == v
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

fn parse_semver_tuple(raw: &str) -> Option<(u64, u64, u64)> {
    let core = raw.trim().trim_start_matches('v').split('-').next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn parse_semver_partial(raw: &str) -> Result<(u64, u64, u64), String> {
    parse_semver_tuple(raw).ok_or_else(|| format!("invalid version constraint '{raw}'"))
}

/// Verify that every grant required by a capability manifest is satisfied by
/// the project's `allow` list.
///
/// A required grant like `"net.listen"` is satisfied by `"net.listen"` or any
/// scoped entry `"net.listen:<scope>"`. A scoped requirement `"net.listen:127.0.0.1:*"`
/// requires an exact match or unscoped parent `"net.listen"`.
pub fn check_required_grants(required: &[String], allowed: &[String]) -> Result<(), Vec<String>> {
    let mut missing = Vec::new();
    for req in required {
        let req_trimmed = req.trim();
        if req_trimmed.is_empty() {
            continue;
        }
        let satisfied = allowed.iter().any(|grant| {
            let g = grant.trim();
            if g == req_trimmed {
                return true;
            }
            if !req_trimmed.contains(':') {
                return g
                    .strip_prefix(req_trimmed)
                    .is_some_and(|rest| rest.starts_with(':'));
            }
            if let Some((req_head, _)) = req_trimmed.split_once(':') {
                return g == req_head;
            }
            false
        });
        if !satisfied {
            missing.push(req_trimmed.to_string());
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(missing)
    }
}

fn validate_manifest(
    manifest: &CapabilityMountManifest,
    path: &Path,
) -> Result<(), CapabilityMountError> {
    let path_str = path.display().to_string();
    if manifest.schema != CAPABILITY_MOUNT_SCHEMA {
        return Err(CapabilityMountError::InvalidManifest {
            path: path_str,
            reason: format!(
                "unsupported $schema '{}'; expected '{CAPABILITY_MOUNT_SCHEMA}'",
                manifest.schema
            ),
        });
    }
    if manifest.id.trim().is_empty() {
        return Err(CapabilityMountError::InvalidManifest {
            path: path_str,
            reason: "id cannot be empty".to_string(),
        });
    }
    if manifest.version.trim().is_empty() {
        return Err(CapabilityMountError::InvalidManifest {
            path: path_str,
            reason: "version cannot be empty".to_string(),
        });
    }

    if let Some(required) = manifest.grapheme_version.as_deref() {
        let current = env!("CARGO_PKG_VERSION");
        match check_grapheme_version_compat(required, current) {
            Ok(true) => {}
            Ok(false) => {
                return Err(CapabilityMountError::IncompatibleVersion {
                    id: manifest.id.clone(),
                    required: required.to_string(),
                    current: current.to_string(),
                });
            }
            Err(reason) => {
                return Err(CapabilityMountError::InvalidManifest {
                    path: path_str,
                    reason: format!("invalid grapheme_version '{required}': {reason}"),
                });
            }
        }
    }

    match manifest.runtime.kind {
        CapabilityRuntimeKind::Gr => {
            if manifest
                .runtime
                .entry_gr
                .as_deref()
                .unwrap_or("")
                .is_empty()
            {
                return Err(CapabilityMountError::InvalidManifest {
                    path: path_str,
                    reason: "runtime.kind 'gr' requires 'runtime.entry_gr'".to_string(),
                });
            }
        }
        CapabilityRuntimeKind::Wasm => {
            if manifest.runtime.wasm.as_deref().unwrap_or("").is_empty() {
                return Err(CapabilityMountError::InvalidManifest {
                    path: path_str,
                    reason: "runtime.kind 'wasm' requires 'runtime.wasm'".to_string(),
                });
            }
        }
        CapabilityRuntimeKind::Hybrid => {
            if manifest
                .runtime
                .entry_gr
                .as_deref()
                .unwrap_or("")
                .is_empty()
                || manifest.runtime.wasm.as_deref().unwrap_or("").is_empty()
            {
                return Err(CapabilityMountError::InvalidManifest {
                    path: path_str,
                    reason:
                        "runtime.kind 'hybrid' requires both 'runtime.entry_gr' and 'runtime.wasm'"
                            .to_string(),
                });
            }
        }
        CapabilityRuntimeKind::Native => {
            if manifest
                .runtime
                .native_bin
                .as_deref()
                .unwrap_or("")
                .is_empty()
            {
                return Err(CapabilityMountError::InvalidManifest {
                    path: path_str,
                    reason: "runtime.kind 'native' requires 'runtime.native_bin'".to_string(),
                });
            }
            if !manifest
                .grants
                .requires
                .iter()
                .any(|g| g.trim() == "exec.native" || g.trim().starts_with("exec.native:"))
            {
                return Err(CapabilityMountError::InvalidManifest {
                    path: path_str,
                    reason: "runtime.kind 'native' must declare 'exec.native' in grants.requires"
                        .to_string(),
                });
            }
        }
    }

    if let Some(abi) = manifest.runtime.abi.as_deref()
        && abi != "wasix_v1"
    {
        return Err(CapabilityMountError::InvalidManifest {
            path: path_str,
            reason: format!("unsupported runtime.abi '{abi}'; expected 'wasix_v1'"),
        });
    }

    Ok(())
}

fn resolve_optional_asset(
    id: &str,
    manifest_path: &Path,
    root_dir: &Path,
    rel: Option<&str>,
) -> Result<Option<PathBuf>, CapabilityMountError> {
    let Some(raw) = rel.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(CapabilityMountError::InvalidManifest {
            path: manifest_path.display().to_string(),
            reason: format!(
                "capability '{id}' asset path '{raw}' must be relative to the capability root"
            ),
        });
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(CapabilityMountError::InvalidManifest {
            path: manifest_path.display().to_string(),
            reason: format!("capability '{id}' asset path '{raw}' must not contain '..' segments"),
        });
    }

    let resolved = root_dir.join(path);
    if !resolved.exists() {
        return Err(CapabilityMountError::MissingAsset {
            id: id.to_string(),
            file: resolved.display().to_string(),
            manifest: manifest_path.display().to_string(),
        });
    }

    let canonical_root =
        fs::canonicalize(root_dir).map_err(|source| CapabilityMountError::ReadFailed {
            path: root_dir.display().to_string(),
            source,
        })?;
    let canonical =
        fs::canonicalize(&resolved).map_err(|source| CapabilityMountError::ReadFailed {
            path: resolved.display().to_string(),
            source,
        })?;
    if !canonical.starts_with(&canonical_root) {
        return Err(CapabilityMountError::InvalidManifest {
            path: manifest_path.display().to_string(),
            reason: format!(
                "capability '{id}' asset path '{raw}' escapes capability root '{}'",
                canonical_root.display()
            ),
        });
    }
    Ok(Some(canonical))
}

fn parse_effect_kind(raw: &str) -> EffectKind {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pure" => EffectKind::Pure,
        "network" => EffectKind::Network,
        "state" => EffectKind::State,
        "secrets" => EffectKind::Secrets,
        "control" => EffectKind::Control,
        _ => EffectKind::Io,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn loads_hybrid_capability_manifest_and_checks_grants() {
        let dir = unique_temp_dir("grapheme_cap_mount");
        fs::write(
            dir.join("serve.gr"),
            "query ServeCli { core.echo(message: \"ok\") }\n",
        )
        .expect("write gr");
        fs::write(dir.join("serve_ssr.wasm"), b"\0asm\x01\0\0\0").expect("write wasm");
        fs::write(
            dir.join("capability.json"),
            r#"{
              "$schema": "grapheme.capability/v1",
              "id": "serve",
              "version": "0.1.0",
              "runtime": {
                "kind": "hybrid",
                "entry_gr": "serve.gr",
                "wasm": "serve_ssr.wasm",
                "abi": "wasix_v1"
              },
              "cli": {
                "command": "serve",
                "summary": "Serve a Grapheme site",
                "entry": "ServeCli"
              },
              "compiler": {
                "modules": [
                  {
                    "module_id": "serve_ssr",
                    "backing": "wasm",
                    "ops": [
                      { "op": "render_page", "effect": "pure", "args": [{ "name": "source", "type": "String", "required": true }] }
                    ]
                  }
                ]
              },
              "grants": {
                "requires": ["net.listen", "fs.read", "fs.watch", "compiler.compile"]
              }
            }"#,
        )
        .expect("write manifest");

        let resolved = resolve_capability_manifest_path("serve", Some(&dir), Some("."), &[])
            .expect("resolve manifest");
        let loaded = load_capability_manifest(&resolved).expect("load manifest");
        assert_eq!(loaded.manifest.id, "serve");
        assert!(loaded.entry_gr_path.is_some());
        assert!(loaded.wasm_path.is_some());

        let mods = loaded.to_module_manifests();
        assert_eq!(mods.len(), 1);
        assert_eq!(mods[0].0.module_id, "serve_ssr");
        assert_eq!(mods[0].0.abi, ModuleAbi::WasixV1);
        assert!(mods[0].1.is_some());

        assert!(
            check_required_grants(
                &loaded.manifest.grants.requires,
                &[
                    "net.listen:127.0.0.1:*".to_string(),
                    "fs.read:./".to_string(),
                    "fs.watch:./routes".to_string(),
                    "compiler.compile".to_string(),
                ],
            )
            .is_ok()
        );

        let missing = check_required_grants(
            &loaded.manifest.grants.requires,
            &["fs.read:./".to_string()],
        )
        .expect_err("missing grants should fail closed");
        assert_eq!(missing, vec!["net.listen", "fs.watch", "compiler.compile"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn native_capability_requires_exec_native_grant_declaration() {
        let dir = unique_temp_dir("grapheme_cap_native");
        fs::write(dir.join("helper"), b"#!/bin/sh\n").expect("write bin");
        let manifest_path = dir.join("capability.json");
        fs::write(
            &manifest_path,
            r#"{
              "$schema": "grapheme.capability/v1",
              "id": "desktop",
              "version": "0.1.0",
              "runtime": { "kind": "native", "native_bin": "helper" },
              "grants": { "requires": [] }
            }"#,
        )
        .expect("write manifest");

        let err = load_capability_manifest(&manifest_path)
            .expect_err("native without exec.native must fail")
            .to_string();
        assert!(err.contains("exec.native"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn grapheme_version_constraint_checks_and_rejects_incompatible_manifests() {
        assert!(check_grapheme_version_compat(">=0.13.0", "0.13.1").unwrap());
        assert!(check_grapheme_version_compat(">=0.13.1, <0.15.0", "0.14.0").unwrap());
        assert!(check_grapheme_version_compat("^0.13.1", "0.13.9").unwrap());
        assert!(!check_grapheme_version_compat("^0.13.1", "0.14.0").unwrap());
        assert!(!check_grapheme_version_compat(">=99.0.0", "0.13.1").unwrap());

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("grapheme_cap_ver_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("cap.gr"),
            "query Run { core.echo(message: \"ok\") }",
        )
        .unwrap();
        fs::write(
            dir.join("capability.json"),
            r#"{
              "$schema": "grapheme.capability/v1",
              "id": "future-cap",
              "version": "1.0.0",
              "grapheme_version": ">=99.0.0",
              "runtime": { "kind": "gr", "entry_gr": "cap.gr" },
              "grants": { "requires": [] }
            }"#,
        )
        .unwrap();
        let err = load_capability_manifest(&dir.join("capability.json"))
            .expect_err("incompatible version must fail");
        let msg = err.to_string();
        assert!(msg.contains("requires Grapheme >=99.0.0"), "{msg}");
        assert!(msg.contains("upgrade"), "{msg}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_pin_matches_unversioned_install_dir_and_rejects_mismatch() {
        let dir = unique_temp_dir("grapheme_cap_ver_pin");
        let cap_dir = dir.join("serve");
        fs::create_dir_all(&cap_dir).unwrap();
        fs::write(
            cap_dir.join("capability.json"),
            r#"{ "$schema": "grapheme.capability/v1", "id": "serve", "version": "0.6.0", "runtime": { "kind": "gr", "entry_gr": "serve.gr" } }"#,
        )
        .unwrap();

        let search = vec![dir.clone()];
        assert!(
            resolve_capability_manifest_path_versioned("serve", None, None, Some("0.6.0"), &search)
                .is_some(),
            "exact version pin should match <dir>/serve/capability.json"
        );
        assert!(
            resolve_capability_manifest_path_versioned(
                "serve",
                None,
                None,
                Some("^0.6.0"),
                &search
            )
            .is_some(),
            "semver range pin should match <dir>/serve/capability.json"
        );
        assert!(
            resolve_capability_manifest_path_versioned("serve", None, None, Some("0.7.0"), &search)
                .is_none(),
            "mismatched version pin must not match 0.6.0"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn write_min_capability(dir: &Path, extra_compiler: &str) {
        fs::write(
            dir.join("cap.gr"),
            "query Run { core.echo(message: \"ok\") }\n",
        )
        .unwrap();
        fs::write(
            dir.join("syntax.gr"),
            "syntax audit on Store { verify with check_audit }\n",
        )
        .unwrap();
        fs::write(dir.join("syntax.catalog.json"), "{}\n").unwrap();
        fs::write(dir.join("verifier.wasm"), b"\0asm\x01\0\0\0").unwrap();
        fs::write(
            dir.join("capability.json"),
            format!(
                r#"{{
                  "$schema": "grapheme.capability/v1",
                  "id": "audit",
                  "version": "0.1.0",
                  "runtime": {{ "kind": "gr", "entry_gr": "cap.gr" }},
                  "compiler": {{
                    {extra_compiler}
                  }}
                }}"#
            ),
        )
        .unwrap();
    }

    #[test]
    fn rejects_absolute_and_parent_verifier_wasm_paths() {
        let dir = unique_temp_dir("grapheme_cap_verifier_abs");
        write_min_capability(
            &dir,
            r#""syntax_source": "syntax.gr", "verifier_wasm": "/etc/passwd""#,
        );
        let err = load_capability_manifest(&dir.join("capability.json"))
            .expect_err("absolute verifier_wasm must fail")
            .to_string();
        assert!(err.contains("relative"), "{err}");

        write_min_capability(
            &dir,
            r#""syntax_source": "syntax.gr", "verifier_wasm": "../outside.wasm""#,
        );
        let err = load_capability_manifest(&dir.join("capability.json"))
            .expect_err("parent verifier_wasm must fail")
            .to_string();
        assert!(err.contains(".."), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_symlink_escape_for_syntax_and_verifier_assets() {
        let dir = unique_temp_dir("grapheme_cap_verifier_symlink");
        let outside = unique_temp_dir("grapheme_cap_verifier_outside");
        fs::write(outside.join("escaped.wasm"), b"\0asm\x01\0\0\0").unwrap();
        fs::write(outside.join("escaped.gr"), "syntax audit on Store {}\n").unwrap();
        fs::write(outside.join("escaped.json"), "{}\n").unwrap();

        write_min_capability(
            &dir,
            r#""syntax_catalog": "syntax.catalog.json", "syntax_source": "syntax.gr", "verifier_wasm": "verifier.wasm""#,
        );

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("escaped.wasm"), dir.join("link.wasm"))
                .unwrap();
            std::os::unix::fs::symlink(outside.join("escaped.gr"), dir.join("link.gr")).unwrap();
            std::os::unix::fs::symlink(outside.join("escaped.json"), dir.join("link.json"))
                .unwrap();

            write_min_capability(
                &dir,
                r#""syntax_source": "syntax.gr", "verifier_wasm": "link.wasm""#,
            );
            let err = load_capability_manifest(&dir.join("capability.json"))
                .expect_err("symlink verifier_wasm escape must fail")
                .to_string();
            assert!(err.contains("escapes"), "{err}");

            write_min_capability(&dir, r#""syntax_source": "link.gr""#);
            let err = load_capability_manifest(&dir.join("capability.json"))
                .expect_err("symlink syntax_source escape must fail")
                .to_string();
            assert!(err.contains("escapes"), "{err}");

            write_min_capability(&dir, r#""syntax_catalog": "link.json""#);
            let err = load_capability_manifest(&dir.join("capability.json"))
                .expect_err("symlink syntax_catalog escape must fail")
                .to_string();
            assert!(err.contains("escapes"), "{err}");
        }

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn accepts_contained_relative_syntax_and_verifier_assets() {
        let dir = unique_temp_dir("grapheme_cap_verifier_ok");
        write_min_capability(
            &dir,
            r#""syntax_catalog": "syntax.catalog.json", "syntax_source": "syntax.gr", "verifier_wasm": "verifier.wasm""#,
        );
        let loaded =
            load_capability_manifest(&dir.join("capability.json")).expect("contained assets");
        assert!(loaded.verifier_wasm_path.is_some());
        assert!(loaded.syntax_catalog_path.is_some());
        assert!(loaded.syntax_source_path.is_some());
        let root = fs::canonicalize(&dir).unwrap();
        assert!(loaded.verifier_wasm_path.unwrap().starts_with(&root));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_template_dir_traversal() {
        let dir = unique_temp_dir("grapheme_cap_tpl_traversal");
        fs::write(
            dir.join("cap.gr"),
            "query Run { core.echo(message: \"ok\") }\n",
        )
        .unwrap();
        fs::write(
            dir.join("capability.json"),
            r#"{
              "$schema": "grapheme.capability/v1",
              "id": "tpl-bad",
              "version": "0.1.0",
              "runtime": { "kind": "gr", "entry_gr": "cap.gr" },
              "templates": [{ "id": "escape", "dir": "../../etc" }]
            }"#,
        )
        .unwrap();
        let err = load_capability_manifest(&dir.join("capability.json"))
            .expect_err("template dir with .. must fail")
            .to_string();
        assert!(err.contains(".."), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }
}

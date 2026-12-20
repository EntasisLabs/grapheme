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
    #[serde(default)]
    pub modules: Vec<CapabilityModuleDecl>,
}

/// Permissions required by a mounted capability (enforced fail-closed).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityGrantsSpec {
    #[serde(default)]
    pub requires: Vec<String>,
}

/// On-disk `capability.json` (`grapheme.capability/v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityMountManifest {
    #[serde(rename = "$schema")]
    pub schema: String,
    pub id: String,
    pub version: String,
    pub runtime: CapabilityRuntimeSpec,
    #[serde(default)]
    pub cli: Option<CapabilityCliSpec>,
    #[serde(default)]
    pub compiler: Option<CapabilityCompilerSpec>,
    #[serde(default)]
    pub grants: CapabilityGrantsSpec,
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
                Some("host") | Some("client") | Some("gr") => false,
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

    for dir in extra_search_dirs {
        let direct = dir.join(name).join("capability.json");
        if direct.is_file() {
            return Some(direct);
        }
        let flat = dir.join(format!("{name}.capability.json"));
        if flat.is_file() {
            return Some(flat);
        }
    }

    None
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
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root_dir.join(path)
    };
    if !resolved.exists() {
        return Err(CapabilityMountError::MissingAsset {
            id: id.to_string(),
            file: resolved.display().to_string(),
            manifest: manifest_path.display().to_string(),
        });
    }
    Ok(Some(resolved))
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
}

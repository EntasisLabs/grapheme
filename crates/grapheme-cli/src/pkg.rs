//! Package manager (`grapheme install|update|remove`), lockfile (`grapheme.lock`),
//! and template scaffolding (`grapheme new` / `grapheme <cap> init`).
//!
//! Keeps `grapheme` core completely generic: handles any `grapheme.capability/v1`
//! package (`.gr`, `.wasm`, `hybrid`, `native`) as well as general `.gr` module
//! packages, with SHA-256 checksum verification and `grapheme_version` checks.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use grapheme_compiler::CompilerError;
use grapheme_runtime::{
    LoadedCapabilityMount, check_grapheme_version_compat, discover_installed_capabilities,
    load_capability_manifest,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use sha2::{Digest, Sha256};

use crate::mount::{capability_search_dirs_for_project, grapheme_home_dir};

/// Default static registry index URL for official named capabilities/packages.
pub(crate) const DEFAULT_REGISTRY_URL: &str = "https://grapheme-lang.org/capabilities/index.json";

/// Official short-name fallback GitHub repositories when the static registry
/// index does not yet list a release tag.
const OFFICIAL_GITHUB_FALLBACKS: &[(&str, &str)] = &[
    ("serve", "EntasisLabs/grapheme-ui"),
    ("unkernel", "EntasisLabs/grapheme"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallScope {
    Global,
    Local,
}

impl InstallScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Local => "local",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Lockfile {
    pub version: u32,
    #[serde(default)]
    pub package: Vec<LockPackage>,
}

impl Default for Lockfile {
    fn default() -> Self {
        Self {
            version: 1,
            package: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct LockPackage {
    pub id: String,
    pub kind: String,
    pub version: String,
    pub source: String,
    pub sha256: String,
    pub scope: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RegistryIndex {
    #[serde(default)]
    packages: BTreeMap<String, RegistryPackage>,
}

#[derive(Debug, Clone, Deserialize)]
struct RegistryPackage {
    #[serde(default)]
    latest: Option<String>,
    #[serde(default)]
    versions: BTreeMap<String, RegistryVersion>,
}

#[derive(Debug, Clone, Deserialize)]
struct RegistryVersion {
    url: String,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    grapheme_version: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct InstalledRecord {
    pub id: String,
    pub kind: String,
    pub version: String,
    pub source: String,
    pub sha256: String,
    pub install_dir: PathBuf,
    pub scope: InstallScope,
    pub grants_required: Vec<String>,
    pub cli_command: Option<String>,
    pub templates: Vec<String>,
}

#[derive(Debug, Clone)]
struct InstallOptions {
    spec: String,
    scope: InstallScope,
    expected_sha256: Option<String>,
    allow_unverified: bool,
    registry: Option<String>,
    json_output: bool,
}

pub(crate) fn install_command(args: &[String]) -> Result<(), CompilerError> {
    let opts = parse_install_args(args)?;
    let cwd = env::current_dir().map_err(|e| err(format!("resolve current directory: {e}")))?;
    let project_root = find_project_root(&cwd);
    let record = install_package(&opts, &cwd, project_root.as_deref())?;

    if opts.json_output {
        let payload = json!({
            "ok": true,
            "id": record.id,
            "kind": record.kind,
            "version": record.version,
            "source": record.source,
            "sha256": record.sha256,
            "scope": record.scope.as_str(),
            "path": record.install_dir.display().to_string(),
            "command": record.cli_command,
            "required_grants": record.grants_required,
            "templates": record.templates,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| err(format!("serialize output: {e}")))?
        );
        return Ok(());
    }

    println!(
        "Installed {} '{}' v{} ({}) -> {}",
        record.kind,
        record.id,
        record.version,
        record.scope.as_str(),
        record.install_dir.display()
    );
    println!("  sha256: {}", record.sha256);
    if let Some(cmd) = &record.cli_command {
        println!("  command: grapheme {cmd}");
    }
    if !record.templates.is_empty() {
        println!(
            "  templates: {} (run `grapheme new my-app --template {}`)",
            record.templates.join(", "),
            record.templates[0]
        );
    }
    if !record.grants_required.is_empty() {
        println!("  grants required (fail-closed until allowed in grapheme.toml):");
        println!("    [capabilities.{}]", record.id);
        println!("    allow = {:?}", record.grants_required);
    }
    Ok(())
}

pub(crate) fn remove_command(args: &[String]) -> Result<(), CompilerError> {
    let mut name: Option<String> = None;
    let mut scope = InstallScope::Global;
    for arg in args {
        match arg.as_str() {
            "--local" => scope = InstallScope::Local,
            "--global" => scope = InstallScope::Global,
            "-h" | "--help" => {
                println!("Usage: grapheme remove <name> [--global | --local]");
                return Ok(());
            }
            s if s.starts_with('-') => {
                return Err(err(format!("unknown flag '{s}' for `grapheme remove`")));
            }
            _ => {
                if name.is_some() {
                    return Err(err("`grapheme remove` accepts a single package name"));
                }
                name = Some(arg.clone());
            }
        }
    }
    let Some(name) = name else {
        return Err(err("usage: grapheme remove <name> [--global | --local]"));
    };
    validate_package_name(&name)?;

    let cwd = env::current_dir().map_err(|e| err(format!("resolve current directory: {e}")))?;
    let project_root = find_project_root(&cwd);
    let removed = remove_package(&name, scope, &cwd, project_root.as_deref())?;
    println!("Removed '{}' from {}", name, removed.display());
    Ok(())
}

pub(crate) fn update_command(args: &[String]) -> Result<(), CompilerError> {
    let mut target: Option<String> = None;
    let mut scope = InstallScope::Global;
    let mut registry: Option<String> = None;
    let mut allow_unverified = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--local" => {
                scope = InstallScope::Local;
                i += 1;
            }
            "--global" => {
                scope = InstallScope::Global;
                i += 1;
            }
            "--allow-unverified" => {
                allow_unverified = true;
                i += 1;
            }
            "--registry" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("--registry requires a URL or file path"))?;
                registry = Some(val.clone());
                i += 2;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: grapheme update [name] [--global | --local] [--registry <url|path>] [--allow-unverified]"
                );
                return Ok(());
            }
            s if s.starts_with('-') => {
                return Err(err(format!("unknown flag '{s}' for `grapheme update`")));
            }
            _ => {
                if target.is_some() {
                    return Err(err("`grapheme update` accepts at most one package name"));
                }
                target = Some(args[i].clone());
                i += 1;
            }
        }
    }

    let cwd = env::current_dir().map_err(|e| err(format!("resolve current directory: {e}")))?;
    let project_root = find_project_root(&cwd);
    let lock_path = lockfile_path(scope, &cwd, project_root.as_deref())?;
    let lock = read_lockfile(&lock_path)?;

    let to_update: Vec<LockPackage> = match target {
        Some(name) => {
            let found: Vec<LockPackage> =
                lock.package.into_iter().filter(|p| p.id == name).collect();
            if found.is_empty() {
                // Allow `grapheme update serve` even before a lockfile entry exists.
                vec![LockPackage {
                    id: name.clone(),
                    kind: "capability".to_string(),
                    version: String::new(),
                    source: name,
                    sha256: String::new(),
                    scope: scope.as_str().to_string(),
                }]
            } else {
                found
            }
        }
        None => lock.package,
    };

    if to_update.is_empty() {
        println!("No installed packages recorded in {}.", lock_path.display());
        return Ok(());
    }

    for entry in to_update {
        let opts = InstallOptions {
            spec: entry.source.clone(),
            scope,
            expected_sha256: None,
            allow_unverified,
            registry: registry.clone(),
            json_output: false,
        };
        let updated = install_package(&opts, &cwd, project_root.as_deref())?;
        println!(
            "Updated '{}' -> v{} (sha256: {})",
            updated.id, updated.version, updated.sha256
        );
    }
    Ok(())
}

pub(crate) fn new_command(args: &[String]) -> Result<(), CompilerError> {
    let mut target_dir: Option<String> = None;
    let mut template: Option<String> = None;
    let mut force = false;
    let mut list_only = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--template" | "-t" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("--template requires a template name"))?;
                template = Some(val.clone());
                i += 2;
            }
            "--force" | "-f" => {
                force = true;
                i += 1;
            }
            "--list-templates" | "--list" => {
                list_only = true;
                i += 1;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: grapheme new <dir> [--template <name>] [--force]\n       grapheme new --list-templates"
                );
                return Ok(());
            }
            s if s.starts_with('-') => {
                return Err(err(format!("unknown flag '{s}' for `grapheme new`")));
            }
            _ => {
                if target_dir.is_some() {
                    return Err(err("`grapheme new` accepts a single target directory"));
                }
                target_dir = Some(args[i].clone());
                i += 1;
            }
        }
    }

    let cwd = env::current_dir().map_err(|e| err(format!("resolve current directory: {e}")))?;
    let project_root = find_project_root(&cwd);
    let templates = discover_available_templates(project_root.as_deref());

    if list_only {
        println!("Available templates:");
        for t in &templates {
            println!("  {:<20} {}", t.qualified_name, t.summary);
        }
        return Ok(());
    }

    let Some(dir_str) = target_dir else {
        return Err(err(
            "usage: grapheme new <dir> [--template <name>] (use `--list-templates` to see templates)",
        ));
    };

    let chosen_name = template.as_deref().unwrap_or("workflow");
    let chosen = resolve_template(&templates, chosen_name)?;
    let dest = cwd.join(&dir_str);
    materialize_template(&chosen, &dest, force)?;

    println!(
        "Created project '{}' from template '{}'",
        dest.display(),
        chosen.qualified_name
    );
    if let Some(cmd) = &chosen.next_command {
        println!("Next steps:\n  cd {dir_str}\n  {cmd}");
    } else {
        println!("Next steps:\n  cd {dir_str}\n  grapheme run main.gr");
    }
    Ok(())
}

/// Handle `grapheme <cap> init <dir> [--template <name>] [--force] [--list]`
/// using templates declared inside a mounted capability's `capability.json`.
pub(crate) fn scaffold_from_capability(
    loaded: &LoadedCapabilityMount,
    args: &[String],
) -> Result<(), CompilerError> {
    if loaded.manifest.templates.is_empty() {
        return Err(err(format!(
            "capability '{}' does not ship any project templates",
            loaded.manifest.id
        )));
    }

    let mut target_dir: Option<String> = None;
    let mut template_id: Option<String> = None;
    let mut force = false;
    let mut list_only = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--template" | "-t" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("--template requires a template name"))?;
                template_id = Some(val.clone());
                i += 2;
            }
            "--force" | "-f" => {
                force = true;
                i += 1;
            }
            "--list" | "--list-templates" => {
                list_only = true;
                i += 1;
            }
            "-h" | "--help" => {
                let cmd = loaded
                    .manifest
                    .cli
                    .as_ref()
                    .map(|c| c.command.as_str())
                    .unwrap_or(&loaded.manifest.id);
                println!("Usage: grapheme {cmd} init <dir> [--template <name>] [--force]");
                println!("Templates:");
                for tpl in &loaded.manifest.templates {
                    println!("  {:<16} {}", tpl.id, tpl.summary.as_deref().unwrap_or(""));
                }
                return Ok(());
            }
            s if s.starts_with('-') => {
                return Err(err(format!("unknown flag '{s}' for `init`")));
            }
            _ => {
                if target_dir.is_some() {
                    return Err(err("`init` accepts a single target directory"));
                }
                target_dir = Some(args[i].clone());
                i += 1;
            }
        }
    }

    let cap_templates = templates_from_capability(loaded);
    if list_only {
        println!("Templates for '{}':", loaded.manifest.id);
        for t in &cap_templates {
            println!("  {:<20} {}", t.short_id, t.summary);
        }
        return Ok(());
    }

    let Some(dir_str) = target_dir else {
        let cmd = loaded
            .manifest
            .cli
            .as_ref()
            .map(|c| c.command.as_str())
            .unwrap_or(&loaded.manifest.id);
        return Err(err(format!(
            "usage: grapheme {cmd} init <dir> [--template <name>]"
        )));
    };

    let default_id = &loaded.manifest.templates[0].id;
    let chosen_id = template_id.as_deref().unwrap_or(default_id.as_str());
    let chosen = resolve_template(&cap_templates, chosen_id)?;

    let cwd = env::current_dir().map_err(|e| err(format!("resolve current directory: {e}")))?;
    let dest = cwd.join(&dir_str);
    materialize_template(&chosen, &dest, force)?;

    println!(
        "Initialized '{}' from template '{}'",
        dest.display(),
        chosen.qualified_name
    );
    if let Some(cmd) = &chosen.next_command {
        println!("Next steps:\n  cd {dir_str}\n  {cmd}");
    }
    Ok(())
}

/// Verify that an installed capability matches an optional pinned `sha256` from
/// `grapheme.toml` or `grapheme.lock`.
pub(crate) fn verify_pinned_sha256(
    id: &str,
    root_dir: &Path,
    expected_sha256: &str,
) -> Result<(), CompilerError> {
    let expected = expected_sha256.trim();
    if expected.is_empty() {
        return Ok(());
    }
    let actual = hash_directory_deterministic(root_dir)?;
    if !actual.eq_ignore_ascii_case(expected) {
        // Also accept matching the archive sha recorded in `.grapheme-install.json`,
        // ONLY if the installed directory hash also matches the recorded `dir_sha256`
        // (preventing post-install tampering with extracted files).
        if let Some((meta_archive_sha, meta_dir_sha)) = read_install_shas(root_dir)
            && meta_archive_sha.eq_ignore_ascii_case(expected)
            && meta_dir_sha.eq_ignore_ascii_case(&actual)
        {
            return Ok(());
        }
        return Err(err(format!(
            "capability '{id}' checksum mismatch: expected sha256 {expected}, got {actual}"
        )));
    }
    Ok(())
}

fn parse_install_args(args: &[String]) -> Result<InstallOptions, CompilerError> {
    let mut spec: Option<String> = None;
    let mut scope = InstallScope::Global;
    let mut expected_sha256: Option<String> = None;
    let mut allow_unverified = false;
    let mut registry: Option<String> = None;
    let mut json_output = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--local" => {
                scope = InstallScope::Local;
                i += 1;
            }
            "--global" => {
                scope = InstallScope::Global;
                i += 1;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            "--allow-unverified" => {
                allow_unverified = true;
                i += 1;
            }
            "--sha256" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("--sha256 requires a hex digest"))?;
                expected_sha256 = Some(val.clone());
                i += 2;
            }
            "--registry" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("--registry requires a URL or file path"))?;
                registry = Some(val.clone());
                i += 2;
            }
            "-h" | "--help" => {
                return Err(err(
                    "usage: grapheme install <name[@version]|github:owner/repo[@tag]|url|path> [--global|--local] [--sha256 <hex>] [--allow-unverified] [--registry <url|path>]",
                ));
            }
            s if s.starts_with('-') => {
                return Err(err(format!("unknown flag '{s}' for `grapheme install`")));
            }
            _ => {
                if spec.is_some() {
                    return Err(err("`grapheme install` accepts a single package spec"));
                }
                spec = Some(args[i].clone());
                i += 1;
            }
        }
    }

    let Some(spec) = spec else {
        return Err(err(
            "usage: grapheme install <name[@version]|github:owner/repo[@tag]|url|path> [--global|--local]",
        ));
    };

    Ok(InstallOptions {
        spec,
        scope,
        expected_sha256,
        allow_unverified,
        registry,
        json_output,
    })
}

fn install_package(
    opts: &InstallOptions,
    cwd: &Path,
    project_root: Option<&Path>,
) -> Result<InstalledRecord, CompilerError> {
    let stage_root = make_temp_dir("grapheme_pkg_stage")?;
    let outcome = install_package_staged(opts, cwd, project_root, &stage_root);
    let _ = fs::remove_dir_all(&stage_root);
    outcome
}

fn install_package_staged(
    opts: &InstallOptions,
    cwd: &Path,
    project_root: Option<&Path>,
    stage_root: &Path,
) -> Result<InstalledRecord, CompilerError> {
    let raw_spec = opts.spec.trim();
    let local_candidate = {
        let p = Path::new(raw_spec);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        }
    };

    let (staged_pkg_dir, sha256, canonical_source, archive_sha) = if local_candidate.is_dir() {
        let dst = stage_root.join("pkg");
        copy_dir_filtered(&local_candidate, &dst)?;
        let digest = hash_directory_deterministic(&dst)?;
        verify_optional_sha(&digest, opts.expected_sha256.as_deref(), raw_spec)?;
        let canon = fs::canonicalize(&local_candidate)
            .unwrap_or(local_candidate)
            .display()
            .to_string();
        (dst, digest, canon, None)
    } else if local_candidate.is_file() {
        let bytes = fs::read(&local_candidate)
            .map_err(|e| err(format!("read archive '{}': {e}", local_candidate.display())))?;
        let digest = sha256_hex(&bytes);
        verify_optional_sha(&digest, opts.expected_sha256.as_deref(), raw_spec)?;
        let extracted = extract_tar_gz_bytes(&bytes, stage_root)?;
        let canon = fs::canonicalize(&local_candidate)
            .unwrap_or(local_candidate)
            .display()
            .to_string();
        (extracted, digest.clone(), canon, Some(digest))
    } else if raw_spec.starts_with("https://") || raw_spec.starts_with("http://") {
        let bytes = http_get_bytes(raw_spec)?;
        let digest = sha256_hex(&bytes);
        verify_remote_sha(
            &digest,
            opts.expected_sha256.as_deref(),
            opts.allow_unverified,
            raw_spec,
        )?;
        let extracted = extract_tar_gz_bytes(&bytes, stage_root)?;
        (
            extracted,
            digest.clone(),
            raw_spec.to_string(),
            Some(digest),
        )
    } else if let Some(gh_spec) = raw_spec.strip_prefix("github:") {
        let (url, auto_sha) = resolve_github_release_asset(gh_spec, None)?;
        let bytes = http_get_bytes(&url)?;
        let digest = sha256_hex(&bytes);
        let expected = opts.expected_sha256.as_deref().or(auto_sha.as_deref());
        verify_remote_sha(&digest, expected, opts.allow_unverified, &url)?;
        let extracted = extract_tar_gz_bytes(&bytes, stage_root)?;
        (
            extracted,
            digest.clone(),
            raw_spec.to_string(),
            Some(digest),
        )
    } else {
        // Named package (`serve` or `serve@0.6.0`).
        let (name, version) = match raw_spec.split_once('@') {
            Some((n, v)) => (n.trim(), Some(v.trim())),
            None => (raw_spec, None),
        };
        validate_package_name(name)?;
        let (url, reg_sha, registry_is_remote) =
            resolve_named_package(name, version, opts.registry.as_deref())?;
        let is_remote = url.starts_with("https://") || url.starts_with("http://");
        if registry_is_remote && !is_remote {
            return Err(err(format!(
                "refusing non-HTTP(S) asset URL '{url}' from remote registry"
            )));
        }
        let bytes = if is_remote {
            http_get_bytes(&url)?
        } else {
            let path = Path::new(url.strip_prefix("file://").unwrap_or(&url));
            fs::read(path)
                .map_err(|e| err(format!("read registry asset '{}': {e}", path.display())))?
        };
        let digest = sha256_hex(&bytes);
        let expected = opts.expected_sha256.as_deref().or(reg_sha.as_deref());
        if is_remote {
            verify_remote_sha(&digest, expected, opts.allow_unverified, &url)?;
        } else {
            verify_optional_sha(&digest, expected, &url)?;
        }
        let extracted = extract_tar_gz_bytes(&bytes, stage_root)?;
        (
            extracted,
            digest.clone(),
            raw_spec.to_string(),
            Some(digest),
        )
    };

    let manifest_path = staged_pkg_dir.join("capability.json");
    let (id, kind, version, grants_required, cli_command, templates) = if manifest_path.is_file() {
        let loaded = load_capability_manifest(&manifest_path)
            .map_err(|e| err(format!("invalid capability package: {e}")))?;
        let m = &loaded.manifest;
        validate_package_name(&m.id)?;
        let cli_cmd = m.cli.as_ref().map(|c| c.command.clone());
        let tpls = m
            .templates
            .iter()
            .map(|t| format!("{}:{}", m.id, t.id))
            .collect();
        (
            m.id.clone(),
            "capability".to_string(),
            m.version.clone(),
            m.grants.requires.clone(),
            cli_cmd,
            tpls,
        )
    } else {
        // General `.gr` module/package without capability.json.
        let (pkg_name, pkg_ver) = infer_gr_package_identity(&staged_pkg_dir, raw_spec)?;
        validate_package_name(&pkg_name)?;
        (
            pkg_name,
            "module".to_string(),
            pkg_ver,
            Vec::new(),
            None,
            Vec::new(),
        )
    };

    let install_base = match (opts.scope, kind.as_str()) {
        (InstallScope::Global, "capability") => grapheme_home_dir()?.join("capabilities"),
        (InstallScope::Global, _) => grapheme_home_dir()?.join("packages"),
        (InstallScope::Local, "capability") => {
            let root = project_root.unwrap_or(cwd);
            root.join(".grapheme").join("capabilities")
        }
        (InstallScope::Local, _) => {
            let root = project_root.unwrap_or(cwd);
            root.join(".grapheme").join("packages")
        }
    };

    fs::create_dir_all(&install_base).map_err(|e| {
        err(format!(
            "create install dir '{}': {e}",
            install_base.display()
        ))
    })?;
    let dest_dir = install_base.join(&id);
    if dest_dir.exists() {
        fs::remove_dir_all(&dest_dir)
            .map_err(|e| err(format!("replace existing '{}': {e}", dest_dir.display())))?;
    }
    copy_dir_filtered(&staged_pkg_dir, &dest_dir)?;

    if let Some(arch_sha) = archive_sha {
        let dir_sha = hash_directory_deterministic(&dest_dir)?;
        let meta = json!({
            "id": id,
            "version": version,
            "source": canonical_source,
            "archive_sha256": arch_sha,
            "dir_sha256": dir_sha,
        });
        let _ = fs::write(
            dest_dir.join(".grapheme-install.json"),
            serde_json::to_string_pretty(&meta).unwrap_or_default(),
        );
    }

    let lock_entry = LockPackage {
        id: id.clone(),
        kind: kind.clone(),
        version: version.clone(),
        source: canonical_source.clone(),
        sha256: sha256.clone(),
        scope: opts.scope.as_str().to_string(),
    };
    let lock_path = lockfile_path(opts.scope, cwd, project_root)?;
    upsert_lockfile(&lock_path, lock_entry.clone())?;
    if opts.scope == InstallScope::Global
        && let Some(root) = project_root
    {
        let project_lock = root.join("grapheme.lock");
        if project_lock.exists() {
            upsert_lockfile(&project_lock, lock_entry)?;
        }
    }

    Ok(InstalledRecord {
        id,
        kind,
        version,
        source: canonical_source,
        sha256,
        install_dir: dest_dir,
        scope: opts.scope,
        grants_required,
        cli_command,
        templates,
    })
}

fn remove_package(
    name: &str,
    scope: InstallScope,
    cwd: &Path,
    project_root: Option<&Path>,
) -> Result<PathBuf, CompilerError> {
    let base = match scope {
        InstallScope::Global => grapheme_home_dir()?,
        InstallScope::Local => project_root.unwrap_or(cwd).join(".grapheme"),
    };
    let cap_dir = base.join("capabilities").join(name);
    let mod_dir = base.join("packages").join(name);
    let target = if cap_dir.exists() {
        cap_dir
    } else if mod_dir.exists() {
        mod_dir
    } else {
        return Err(err(format!(
            "package '{name}' is not installed in {} scope ({})",
            scope.as_str(),
            base.display()
        )));
    };
    fs::remove_dir_all(&target).map_err(|e| err(format!("remove '{}': {e}", target.display())))?;

    let lock_path = lockfile_path(scope, cwd, project_root)?;
    if lock_path.exists() {
        let mut lock = read_lockfile(&lock_path)?;
        lock.package.retain(|p| p.id != name);
        write_lockfile(&lock_path, &lock)?;
    }
    Ok(target)
}

fn resolve_named_package(
    name: &str,
    version: Option<&str>,
    registry_override: Option<&str>,
) -> Result<(String, Option<String>, bool), CompilerError> {
    let registry_ref = registry_override
        .map(str::to_string)
        .or_else(|| env::var("GRAPHEME_REGISTRY_URL").ok())
        .unwrap_or_else(|| DEFAULT_REGISTRY_URL.to_string());
    let registry_is_remote =
        registry_ref.starts_with("https://") || registry_ref.starts_with("http://");

    let index_result = fetch_registry_index(&registry_ref);
    if let Ok(index) = index_result
        && let Some(pkg) = index.packages.get(name)
    {
        let chosen_ver = version
            .map(str::to_string)
            .or_else(|| pkg.latest.clone())
            .or_else(|| pkg.versions.keys().next_back().cloned())
            .ok_or_else(|| err(format!("registry entry '{name}' has no published versions")))?;
        let entry = pkg.versions.get(&chosen_ver).ok_or_else(|| {
            err(format!(
                "version '{chosen_ver}' of '{name}' not found in registry"
            ))
        })?;
        if let Some(req) = entry.grapheme_version.as_deref() {
            let current = env!("CARGO_PKG_VERSION");
            if matches!(check_grapheme_version_compat(req, current), Ok(false)) {
                return Err(err(format!(
                    "package '{name}@{chosen_ver}' requires Grapheme {req}, but this binary is Grapheme {current} — please upgrade `grapheme`"
                )));
            }
        }
        return Ok((entry.url.clone(), entry.sha256.clone(), registry_is_remote));
    }

    // Official named capability fallback via GitHub Releases.
    if let Some((_, repo)) = OFFICIAL_GITHUB_FALLBACKS
        .iter()
        .find(|(alias, _)| *alias == name)
    {
        if let Some(v) = version {
            // Try capability-scoped tag (`serve-v0.6.0`) first, then `v0.6.0` / raw tag.
            let candidate_tags: Vec<String> = if v.starts_with(&format!("{name}-")) {
                vec![v.to_string()]
            } else if v.starts_with('v') {
                vec![format!("{name}-{v}"), v.to_string()]
            } else {
                vec![format!("{name}-v{v}"), format!("v{v}"), v.to_string()]
            };
            let mut last_err = None;
            for tag in candidate_tags {
                let spec = format!("{repo}@{tag}");
                match resolve_github_release_asset(&spec, Some(name)) {
                    Ok((url, sha)) => return Ok((url, sha, true)),
                    Err(e) => last_err = Some(e),
                }
            }
            if let Some(e) = last_err {
                return Err(e);
            }
        }
        let (url, sha) = resolve_github_release_asset(repo, Some(name))?;
        return Ok((url, sha, true));
    }

    Err(err(format!(
        "package '{name}' not found in registry '{registry_ref}' (pass a local path, https:// tarball URL, or github:owner/repo[@tag])"
    )))
}

fn fetch_registry_index(registry_ref: &str) -> Result<RegistryIndex, CompilerError> {
    let raw = if registry_ref.starts_with("https://") || registry_ref.starts_with("http://") {
        let bytes = http_get_bytes(registry_ref)?;
        String::from_utf8(bytes).map_err(|e| err(format!("registry index is not UTF-8: {e}")))?
    } else {
        let path = Path::new(registry_ref.strip_prefix("file://").unwrap_or(registry_ref));
        fs::read_to_string(path)
            .map_err(|e| err(format!("read registry index '{}': {e}", path.display())))?
    };
    serde_json::from_str(&raw).map_err(|e| err(format!("parse registry index JSON: {e}")))
}

fn select_release_asset(
    release: &JsonValue,
    preferred_name: Option<&str>,
) -> Option<(String, String, Option<String>)> {
    let assets = release.get("assets").and_then(JsonValue::as_array)?;
    let mut chosen: Option<(String, String)> = None;
    let mut sums_url: Option<String> = None;

    for asset in assets {
        let Some(name) = asset.get("name").and_then(JsonValue::as_str) else {
            continue;
        };
        let Some(url) = asset
            .get("browser_download_url")
            .and_then(JsonValue::as_str)
        else {
            continue;
        };
        if name.eq_ignore_ascii_case("SHA256SUMS") || name.ends_with(".sha256") {
            sums_url = Some(url.to_string());
        }
        if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
            let matches_pref = preferred_name.is_some_and(|p| name.contains(p));
            if matches_pref || (preferred_name.is_none() && chosen.is_none()) {
                chosen = Some((name.to_string(), url.to_string()));
            }
        }
    }

    let (asset_name, download_url) = chosen?;
    Some((asset_name, download_url, sums_url))
}

fn select_release_asset_from_list(
    releases: &[JsonValue],
    preferred_name: Option<&str>,
) -> Option<(String, String, Option<String>)> {
    // Prefer newest non-draft, non-prerelease release that contains a matching tarball
    // so non-capability crate releases (e.g. grapheme-ui `v0.6.1`) do not shadow `serve-v0.6.0`.
    for release in releases {
        if release
            .get("draft")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
            || release
                .get("prerelease")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false)
        {
            continue;
        }
        if let Some(found) = select_release_asset(release, preferred_name) {
            return Some(found);
        }
    }
    None
}

fn resolve_github_release_asset(
    gh_spec: &str,
    preferred_name: Option<&str>,
) -> Result<(String, Option<String>), CompilerError> {
    let (repo, tag) = match gh_spec.split_once('@') {
        Some((r, t)) => (r.trim(), Some(t.trim())),
        None => (gh_spec.trim(), None),
    };
    if !repo.contains('/') {
        return Err(err(format!(
            "invalid github spec '{gh_spec}'; expected github:owner/repo[@tag]"
        )));
    }
    let (asset_name, download_url, sums_url) = match tag {
        Some(t) => {
            let api_url = format!("https://api.github.com/repos/{repo}/releases/tags/{t}");
            let body = http_get_bytes(&api_url)?;
            let release: JsonValue = serde_json::from_slice(&body)
                .map_err(|e| err(format!("parse GitHub release JSON: {e}")))?;
            select_release_asset(&release, preferred_name)
                .or_else(|| select_release_asset(&release, None))
                .ok_or_else(|| {
                    err(format!(
                        "no .tar.gz capability archive found in GitHub release '{gh_spec}'"
                    ))
                })?
        }
        None => {
            let api_url = format!("https://api.github.com/repos/{repo}/releases?per_page=20");
            let body = http_get_bytes(&api_url)?;
            let releases: Vec<JsonValue> = serde_json::from_slice(&body)
                .map_err(|e| err(format!("parse GitHub releases JSON: {e}")))?;
            select_release_asset_from_list(&releases, preferred_name)
                .or_else(|| {
                    if preferred_name.is_some() {
                        None
                    } else {
                        select_release_asset_from_list(&releases, None)
                    }
                })
                .ok_or_else(|| {
                    err(format!(
                        "no GitHub release with a matching .tar.gz capability archive found in '{repo}'"
                    ))
                })?
        }
    };

    let mut sha = None;
    if let Some(sums) = sums_url
        && let Ok(bytes) = http_get_bytes(&sums)
        && let Ok(text) = String::from_utf8(bytes)
    {
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            if let (Some(digest), Some(file)) = (parts.next(), parts.next())
                && (file == asset_name || file.trim_start_matches('*') == asset_name)
            {
                sha = Some(digest.to_string());
                break;
            }
        }
    }

    Ok((download_url, sha))
}

const MAX_HTTP_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 10_000;
const MAX_ARCHIVE_DECOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;

fn http_get_bytes(url: &str) -> Result<Vec<u8>, CompilerError> {
    let mut response = ureq::get(url)
        .header(
            "User-Agent",
            concat!("grapheme-cli/", env!("CARGO_PKG_VERSION")),
        )
        .call()
        .map_err(|e| err(format!("HTTP GET '{url}' failed: {e}")))?;
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(MAX_HTTP_DOWNLOAD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| err(format!("read response body from '{url}': {e}")))?;
    if bytes.len() as u64 > MAX_HTTP_DOWNLOAD_BYTES {
        return Err(err(format!(
            "download from '{url}' exceeded maximum allowed size ({MAX_HTTP_DOWNLOAD_BYTES} bytes)"
        )));
    }
    Ok(bytes)
}

fn extract_tar_gz_bytes(bytes: &[u8], stage_root: &Path) -> Result<PathBuf, CompilerError> {
    let extract_dir = stage_root.join("extracted");
    fs::create_dir_all(&extract_dir).map_err(|e| err(format!("create staging dir: {e}")))?;

    let decoder = GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|e| err(format!("read tar.gz archive: {e}")))?;

    let mut entry_count: usize = 0;
    let mut total_bytes: u64 = 0;

    for entry in entries {
        entry_count += 1;
        if entry_count > MAX_ARCHIVE_ENTRIES {
            return Err(err(format!(
                "refusing archive with more than {MAX_ARCHIVE_ENTRIES} entries"
            )));
        }
        let mut entry = entry.map_err(|e| err(format!("read tar entry: {e}")))?;
        let rel = entry
            .path()
            .map_err(|e| err(format!("read tar entry path: {e}")))?
            .into_owned();
        if rel.is_absolute()
            || rel.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err(err(format!(
                "refusing archive entry with unsafe path '{}'",
                rel.display()
            )));
        }
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err(err(format!(
                "refusing symlink/hardlink archive entry '{}'",
                rel.display()
            )));
        }
        let target = extract_dir.join(&rel);
        if entry_type.is_dir() {
            fs::create_dir_all(&target)
                .map_err(|e| err(format!("create extracted dir '{}': {e}", target.display())))?;
        } else if entry_type.is_file() {
            let remaining = MAX_ARCHIVE_DECOMPRESSED_BYTES.saturating_sub(total_bytes);
            if let Ok(sz) = entry.header().size()
                && sz > remaining
            {
                return Err(err(format!(
                    "refusing archive exceeding decompressed size limit ({MAX_ARCHIVE_DECOMPRESSED_BYTES} bytes)"
                )));
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| err(format!("create parent '{}': {e}", parent.display())))?;
            }
            let mut out = fs::File::create(&target)
                .map_err(|e| err(format!("create extracted file '{}': {e}", target.display())))?;
            let copied = std::io::copy(&mut entry.by_ref().take(remaining + 1), &mut out)
                .map_err(|e| err(format!("extract '{}': {e}", target.display())))?;
            if copied > remaining {
                let _ = fs::remove_file(&target);
                return Err(err(format!(
                    "refusing archive exceeding decompressed size limit ({MAX_ARCHIVE_DECOMPRESSED_BYTES} bytes)"
                )));
            }
            total_bytes = total_bytes.saturating_add(copied);
            #[cfg(unix)]
            if let Ok(mode) = entry.header().mode() {
                use std::os::unix::fs::PermissionsExt;
                // Preserve execute bits safely while masking out setuid/setgid/sticky bits.
                let safe_mode = mode & 0o777;
                let _ = fs::set_permissions(&target, fs::Permissions::from_mode(safe_mode));
            }
        }
    }

    // Unwrap a single top-level directory inside tarballs (e.g. `grapheme-serve-0.6.0/`).
    if extract_dir.join("capability.json").is_file() {
        return Ok(extract_dir);
    }
    let children: Vec<PathBuf> = fs::read_dir(&extract_dir)
        .map_err(|e| err(format!("inspect extracted archive: {e}")))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    if children.len() == 1 && children[0].is_dir() {
        return Ok(children[0].clone());
    }
    Ok(extract_dir)
}

fn infer_gr_package_identity(
    dir: &Path,
    raw_spec: &str,
) -> Result<(String, String), CompilerError> {
    let toml_path = dir.join("grapheme.toml");
    if toml_path.is_file()
        && let Ok(raw) = fs::read_to_string(&toml_path)
        && let Ok(val) = toml::from_str::<toml::Value>(&raw)
        && let Some(name) = val
            .get("project")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
    {
        let version = val
            .get("project")
            .and_then(|p| p.get("version"))
            .and_then(toml::Value::as_str)
            .unwrap_or("0.1.0")
            .to_string();
        return Ok((name.to_string(), version));
    }

    let has_gr = walk_files_sorted(dir)?.iter().any(|p| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("gr"))
    });
    if !has_gr {
        return Err(err(
            "package contains neither `capability.json` nor any `.gr` source files",
        ));
    }

    let stem = Path::new(raw_spec)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("package")
        .trim_end_matches(".tar.gz")
        .trim_end_matches(".tgz")
        .to_string();
    Ok((stem, "0.1.0".to_string()))
}

fn verify_optional_sha(
    actual: &str,
    expected: Option<&str>,
    label: &str,
) -> Result<(), CompilerError> {
    if let Some(exp) = expected.map(str::trim).filter(|s| !s.is_empty())
        && !actual.eq_ignore_ascii_case(exp)
    {
        return Err(err(format!(
            "SHA-256 verification failed for '{label}': expected {exp}, got {actual}"
        )));
    }
    Ok(())
}

fn verify_remote_sha(
    actual: &str,
    expected: Option<&str>,
    allow_unverified: bool,
    label: &str,
) -> Result<(), CompilerError> {
    match expected.map(str::trim).filter(|s| !s.is_empty()) {
        Some(exp) => verify_optional_sha(actual, Some(exp), label),
        None if allow_unverified => Ok(()),
        None => Err(err(format!(
            "refusing to install unverified remote archive '{label}': no SHA-256 checksum provided (pass --sha256 <hex>, publish a SHA256SUMS release asset, or pass --allow-unverified to bypass)"
        ))),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn hash_directory_deterministic(root: &Path) -> Result<String, CompilerError> {
    let files = walk_files_sorted(root)?;
    let mut hasher = Sha256::new();
    for file in files {
        let rel = file.strip_prefix(root).unwrap_or(&file);
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str == ".grapheme-install.json" {
            continue;
        }
        hasher.update(rel_str.as_bytes());
        hasher.update([0u8]);
        let bytes =
            fs::read(&file).map_err(|e| err(format!("hash file '{}': {e}", file.display())))?;
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn read_install_shas(root: &Path) -> Option<(String, String)> {
    let raw = fs::read_to_string(root.join(".grapheme-install.json")).ok()?;
    let val: JsonValue = serde_json::from_str(&raw).ok()?;
    let arch = val
        .get("archive_sha256")
        .and_then(JsonValue::as_str)?
        .to_string();
    let dir = val
        .get("dir_sha256")
        .and_then(JsonValue::as_str)?
        .to_string();
    Some((arch, dir))
}

fn walk_files_sorted(root: &Path) -> Result<Vec<PathBuf>, CompilerError> {
    let mut out = Vec::new();
    collect_files_rec(root, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_files_rec(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), CompilerError> {
    let entries =
        fs::read_dir(dir).map_err(|e| err(format!("read directory '{}': {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| err(format!("read entry: {e}")))?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), "target" | ".git" | "node_modules") {
            continue;
        }
        let ft = entry
            .file_type()
            .map_err(|e| err(format!("stat '{}': {e}", path.display())))?;
        if ft.is_symlink() {
            return Err(err(format!(
                "refusing symlink '{}' inside package directory",
                path.display()
            )));
        }
        if ft.is_dir() {
            collect_files_rec(&path, out)?;
        } else if ft.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn copy_dir_filtered(src: &Path, dst: &Path) -> Result<(), CompilerError> {
    fs::create_dir_all(dst)
        .map_err(|e| err(format!("create directory '{}': {e}", dst.display())))?;
    let entries =
        fs::read_dir(src).map_err(|e| err(format!("read directory '{}': {e}", src.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| err(format!("read entry: {e}")))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), "target" | ".git" | "node_modules") {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let ft = entry
            .file_type()
            .map_err(|e| err(format!("stat '{}': {e}", from.display())))?;
        if ft.is_symlink() {
            return Err(err(format!(
                "refusing symlink '{}' while copying package",
                from.display()
            )));
        }
        if ft.is_dir() {
            copy_dir_filtered(&from, &to)?;
        } else if ft.is_file() {
            fs::copy(&from, &to).map_err(|e| {
                err(format!(
                    "copy '{}' -> '{}': {e}",
                    from.display(),
                    to.display()
                ))
            })?;
        }
    }
    Ok(())
}

fn lockfile_path(
    scope: InstallScope,
    cwd: &Path,
    project_root: Option<&Path>,
) -> Result<PathBuf, CompilerError> {
    match scope {
        InstallScope::Global => Ok(grapheme_home_dir()?.join("capabilities").join("lock.toml")),
        InstallScope::Local => Ok(project_root.unwrap_or(cwd).join("grapheme.lock")),
    }
}

pub(crate) fn read_lockfile(path: &Path) -> Result<Lockfile, CompilerError> {
    if !path.is_file() {
        return Ok(Lockfile::default());
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| err(format!("read lockfile '{}': {e}", path.display())))?;
    toml::from_str(&raw).map_err(|e| err(format!("parse lockfile '{}': {e}", path.display())))
}

fn write_lockfile(path: &Path, lock: &Lockfile) -> Result<(), CompilerError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| err(format!("create lockfile dir '{}': {e}", parent.display())))?;
    }
    let rendered =
        toml::to_string_pretty(lock).map_err(|e| err(format!("serialize lockfile: {e}")))?;
    fs::write(path, rendered).map_err(|e| err(format!("write lockfile '{}': {e}", path.display())))
}

fn upsert_lockfile(path: &Path, entry: LockPackage) -> Result<(), CompilerError> {
    let mut lock = read_lockfile(path)?;
    lock.package.retain(|p| p.id != entry.id);
    lock.package.push(entry);
    lock.package.sort_by(|a, b| a.id.cmp(&b.id));
    write_lockfile(path, &lock)
}

fn validate_package_name(name: &str) -> Result<(), CompilerError> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(err(format!(
            "invalid package name '{name}': use ASCII letters, digits, '-' or '_'"
        )));
    }
    Ok(())
}

fn find_project_root(start: &Path) -> Option<PathBuf> {
    let mut cur = start.to_path_buf();
    loop {
        if cur.join("grapheme.toml").is_file() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn make_temp_dir(prefix: &str) -> Result<PathBuf, CompilerError> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), nanos));
    fs::create_dir_all(&dir)
        .map_err(|e| err(format!("create temp dir '{}': {e}", dir.display())))?;
    Ok(dir)
}

// ---------------------------------------------------------------------------
// Template discovery & scaffolding
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum TemplateSource {
    BuiltinWorkflow,
    Directory(PathBuf),
}

#[derive(Debug, Clone)]
struct ResolvedTemplate {
    qualified_name: String,
    short_id: String,
    summary: String,
    source: TemplateSource,
    next_command: Option<String>,
}

fn discover_available_templates(project_root: Option<&Path>) -> Vec<ResolvedTemplate> {
    let mut out = vec![ResolvedTemplate {
        qualified_name: "workflow".to_string(),
        short_id: "workflow".to_string(),
        summary: "Minimal Grapheme workflow project (built-in)".to_string(),
        source: TemplateSource::BuiltinWorkflow,
        next_command: Some("grapheme run main.gr".to_string()),
    }];

    let search_dirs = capability_search_dirs_for_project(project_root);
    for loaded in discover_installed_capabilities(&search_dirs) {
        out.extend(templates_from_capability(&loaded));
    }
    out
}

fn templates_from_capability(loaded: &LoadedCapabilityMount) -> Vec<ResolvedTemplate> {
    let cmd = loaded
        .manifest
        .cli
        .as_ref()
        .map(|c| format!("grapheme {}", c.command));
    let mut out = Vec::new();
    for tpl in &loaded.manifest.templates {
        let dir = loaded.root_dir.join(&tpl.dir);
        if dir.is_dir() {
            out.push(ResolvedTemplate {
                qualified_name: format!("{}:{}", loaded.manifest.id, tpl.id),
                short_id: tpl.id.clone(),
                summary: tpl.summary.clone().unwrap_or_else(|| {
                    format!("Template '{}' from {}", tpl.id, loaded.manifest.id)
                }),
                source: TemplateSource::Directory(dir),
                next_command: cmd.clone(),
            });
        }
    }
    out
}

fn resolve_template(
    templates: &[ResolvedTemplate],
    requested: &str,
) -> Result<ResolvedTemplate, CompilerError> {
    if let Some(exact) = templates.iter().find(|t| t.qualified_name == requested) {
        return Ok(exact.clone());
    }
    let short_matches: Vec<&ResolvedTemplate> = templates
        .iter()
        .filter(|t| t.short_id == requested)
        .collect();
    match short_matches.len() {
        1 => Ok(short_matches[0].clone()),
        0 => {
            let names: Vec<&str> = templates
                .iter()
                .map(|t| t.qualified_name.as_str())
                .collect();
            Err(err(format!(
                "unknown template '{requested}'. Available templates: {}",
                names.join(", ")
            )))
        }
        _ => {
            let names: Vec<&str> = short_matches
                .iter()
                .map(|t| t.qualified_name.as_str())
                .collect();
            Err(err(format!(
                "ambiguous template '{requested}'; specify one of: {}",
                names.join(", ")
            )))
        }
    }
}

fn materialize_template(
    template: &ResolvedTemplate,
    dest: &Path,
    force: bool,
) -> Result<(), CompilerError> {
    if dest.exists() {
        let non_empty = fs::read_dir(dest)
            .map(|mut it| it.next().is_some())
            .unwrap_or(false);
        if non_empty && !force {
            return Err(err(format!(
                "target directory '{}' already exists and is not empty (pass --force to overwrite)",
                dest.display()
            )));
        }
    }
    fs::create_dir_all(dest).map_err(|e| err(format!("create '{}': {e}", dest.display())))?;

    let project_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("grapheme-app");

    match &template.source {
        TemplateSource::BuiltinWorkflow => {
            fs::write(
                dest.join("grapheme.toml"),
                format!("[project]\nname = \"{project_name}\"\nmain = \"main.gr\"\n"),
            )
            .map_err(|e| err(format!("write grapheme.toml: {e}")))?;
            fs::write(
                dest.join("main.gr"),
                "query Main {\n  core.echo(message: \"Hello from Grapheme!\")\n}\n",
            )
            .map_err(|e| err(format!("write main.gr: {e}")))?;
        }
        TemplateSource::Directory(src_dir) => {
            copy_template_dir(src_dir, dest, project_name)?;
        }
    }
    Ok(())
}

fn copy_template_dir(src: &Path, dst: &Path, project_name: &str) -> Result<(), CompilerError> {
    fs::create_dir_all(dst).map_err(|e| err(format!("create '{}': {e}", dst.display())))?;
    for entry in
        fs::read_dir(src).map_err(|e| err(format!("read template dir '{}': {e}", src.display())))?
    {
        let entry = entry.map_err(|e| err(format!("read template entry: {e}")))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ft = entry
            .file_type()
            .map_err(|e| err(format!("stat template entry '{}': {e}", from.display())))?;
        if ft.is_symlink() {
            return Err(err(format!(
                "refusing symlink '{}' in capability template",
                from.display()
            )));
        }
        if ft.is_dir() {
            copy_template_dir(&from, &to, project_name)?;
        } else if ft.is_file() {
            let bytes = fs::read(&from)
                .map_err(|e| err(format!("read template file '{}': {e}", from.display())))?;
            if let Ok(text) = String::from_utf8(bytes.clone()) {
                let rendered = text.replace("{{project_name}}", project_name);
                fs::write(&to, rendered)
                    .map_err(|e| err(format!("write '{}': {e}", to.display())))?;
            } else {
                fs::write(&to, bytes).map_err(|e| err(format!("write '{}': {e}", to.display())))?;
            }
        }
    }
    Ok(())
}

fn err(msg: impl Into<String>) -> CompilerError {
    CompilerError::RuntimeError(msg.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn make_test_capability_dir(base: &Path) -> PathBuf {
        let cap = base.join("demo-cap");
        fs::create_dir_all(cap.join("templates/starter")).unwrap();
        fs::write(
            cap.join("cap.gr"),
            "query Run($context: Any) { core.echo(message: \"ok\") }\n",
        )
        .unwrap();
        fs::write(
            cap.join("templates/starter/grapheme.toml"),
            "[project]\nname = \"{{project_name}}\"\n\n[capabilities.demo-cap]\nallow = []\n",
        )
        .unwrap();
        fs::write(
            cap.join("capability.json"),
            r#"{
              "$schema": "grapheme.capability/v1",
              "id": "demo-cap",
              "version": "0.2.0",
              "grapheme_version": ">=0.13.0",
              "runtime": { "kind": "gr", "entry_gr": "cap.gr" },
              "cli": { "command": "demo-cap", "summary": "Demo capability", "entry": "Run" },
              "grants": { "requires": [] },
              "templates": [
                { "id": "starter", "summary": "Starter template", "dir": "templates/starter" }
              ]
            }"#,
        )
        .unwrap();
        cap
    }

    fn pack_dir_tar_gz(src_dir: &Path, archive_path: &Path) -> String {
        let buf = Vec::new();
        let enc = GzEncoder::new(buf, Compression::default());
        let mut builder = tar::Builder::new(enc);
        builder
            .append_dir_all("demo-cap", src_dir)
            .expect("pack tar");
        let enc = builder.into_inner().expect("finish tar");
        let bytes = enc.finish().expect("finish gz");
        fs::write(archive_path, &bytes).expect("write tar.gz");
        sha256_hex(&bytes)
    }

    #[test]
    fn install_tarball_verifies_sha256_writes_lockfile_and_scaffolds_template() {
        let tmp = make_temp_dir("grapheme_pkg_test").unwrap();
        let project = tmp.join("my-project");
        fs::create_dir_all(&project).unwrap();
        let src_cap = make_test_capability_dir(&tmp);
        let archive = tmp.join("demo-cap-0.2.0.tar.gz");
        let good_sha = pack_dir_tar_gz(&src_cap, &archive);

        // Wrong SHA fails closed.
        let bad_opts = InstallOptions {
            spec: archive.display().to_string(),
            scope: InstallScope::Local,
            expected_sha256: Some("0000".repeat(16)),
            allow_unverified: false,
            registry: None,
            json_output: false,
        };
        let bad_err = install_package(&bad_opts, &project, Some(&project))
            .expect_err("bad sha256 must fail")
            .to_string();
        assert!(bad_err.contains("SHA-256"), "{bad_err}");

        // Valid SHA installs locally and writes grapheme.lock.
        let good_opts = InstallOptions {
            spec: archive.display().to_string(),
            scope: InstallScope::Local,
            expected_sha256: Some(good_sha.clone()),
            allow_unverified: false,
            registry: None,
            json_output: false,
        };
        let record = install_package(&good_opts, &project, Some(&project)).expect("install");
        assert_eq!(record.id, "demo-cap");
        assert_eq!(record.version, "0.2.0");
        assert_eq!(record.sha256, good_sha);
        assert!(record.install_dir.join("capability.json").is_file());

        let lock = read_lockfile(&project.join("grapheme.lock")).expect("read lockfile");
        assert_eq!(lock.package.len(), 1);
        assert_eq!(lock.package[0].id, "demo-cap");
        assert_eq!(lock.package[0].sha256, good_sha);

        // Verify pinned sha256 helper accepts archive sha256.
        verify_pinned_sha256("demo-cap", &record.install_dir, &good_sha)
            .expect("pinned sha matches");

        // Scaffold a new project from the installed capability's template.
        let loaded = load_capability_manifest(&record.install_dir.join("capability.json"))
            .expect("load installed");
        let templates = templates_from_capability(&loaded);
        assert_eq!(templates.len(), 1);
        let scaffolded = tmp.join("new-site");
        materialize_template(&templates[0], &scaffolded, false).expect("materialize");
        let toml_text = fs::read_to_string(scaffolded.join("grapheme.toml")).unwrap();
        assert!(toml_text.contains("name = \"new-site\""), "{toml_text}");

        // Registry JSON lookup works offline via file path.
        let reg_path = tmp.join("index.json");
        fs::write(
            &reg_path,
            serde_json::to_string_pretty(&json!({
                "schema": "grapheme.registry/v1",
                "packages": {
                    "demo-cap": {
                        "latest": "0.2.0",
                        "versions": {
                            "0.2.0": {
                                "url": archive.display().to_string(),
                                "sha256": good_sha,
                                "grapheme_version": ">=0.13.0"
                            }
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let reg_opts = InstallOptions {
            spec: "demo-cap@0.2.0".to_string(),
            scope: InstallScope::Local,
            expected_sha256: None,
            allow_unverified: false,
            registry: Some(reg_path.display().to_string()),
            json_output: false,
        };
        let reg_rec =
            install_package(&reg_opts, &project, Some(&project)).expect("registry install");
        assert_eq!(reg_rec.id, "demo-cap");

        // Remove cleans up directory and lockfile entry.
        remove_package("demo-cap", InstallScope::Local, &project, Some(&project)).expect("remove");
        assert!(!record.install_dir.exists());
        let lock_after = read_lockfile(&project.join("grapheme.lock")).expect("read lock after");
        assert!(lock_after.package.is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn remote_sha_fails_closed_without_checksum_unless_opted_in() {
        let err = verify_remote_sha("abc123", None, false, "https://example.com/pkg.tar.gz")
            .expect_err("missing remote sha must fail closed")
            .to_string();
        assert!(err.contains("unverified remote archive"), "{err}");
        assert!(err.contains("--allow-unverified"), "{err}");

        verify_remote_sha("abc123", None, true, "https://example.com/pkg.tar.gz")
            .expect("--allow-unverified opts out");
        verify_remote_sha(
            "abc123",
            Some("ABC123"),
            false,
            "https://example.com/pkg.tar.gz",
        )
        .expect("matching digest succeeds");
    }

    #[test]
    fn github_release_selection_skips_unrelated_releases_and_keeps_sha256sums() {
        let releases = vec![
            json!({
                "tag_name": "v0.6.1",
                "draft": false,
                "prerelease": false,
                "assets": []
            }),
            json!({
                "tag_name": "serve-v0.6.0",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {
                        "name": "grapheme-serve-0.6.0.tar.gz",
                        "browser_download_url": "https://example.com/grapheme-serve-0.6.0.tar.gz"
                    },
                    {
                        "name": "SHA256SUMS",
                        "browser_download_url": "https://example.com/SHA256SUMS"
                    }
                ]
            }),
        ];
        let (name, url, sums) =
            select_release_asset_from_list(&releases, Some("serve")).expect("finds serve release");
        assert_eq!(name, "grapheme-serve-0.6.0.tar.gz");
        assert_eq!(url, "https://example.com/grapheme-serve-0.6.0.tar.gz");
        assert_eq!(sums.as_deref(), Some("https://example.com/SHA256SUMS"));
    }
}

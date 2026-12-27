//! Distro image (`alpine.erofs`, `debian.erofs`) and `unkernel.wasm` cache +
//! SHA-256 verified fetcher.
//!
//! Security invariants:
//! - Always re-verifies SHA-256 on cached `unkernel.wasm` before booting.
//! - NEVER deserializes `.cwasm` from world-writable `/tmp`: AOT `.cwasm` caching
//!   is only enabled inside a private user-owned cache directory (mode `0700` on Unix)
//!   and is keyed by the full 64-hex SHA-256 of `unkernel.wasm` + Wasmtime's engine
//!   precompile compatibility hash.
//! - Enforces `https://` (or loopback `http://`) for `UNKERNEL_RELEASE_URL`.

use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const UNKERNEL_RELEASE_TAG: &str = "v0.3.0-261211-8c60aa6";
const DEFAULT_RELEASE_URL: &str =
    "https://github.com/pithings/unkernel/releases/download/v0.3.0-261211-8c60aa6";
pub const UNKERNEL_WASM_SHA256: &str =
    "462be42ae29e3b0797dbb49fd55bf1a092d8b7f31c4dcd781c42038edd52d61b";

#[derive(Debug, Deserialize)]
struct DistroIndex {
    distros: Vec<DistroEntry>,
}

#[derive(Debug, Deserialize)]
struct DistroEntry {
    name: String,
    file: String,
    sha256: String,
    #[serde(default)]
    size: u64,
}

/// Returns `(cache_root, is_private_user_dir)`. Only private user dirs are eligible
/// for `.cwasm` AOT deserialization (never world-writable `env::temp_dir()`).
pub fn cache_root_with_privacy() -> (PathBuf, bool) {
    if let Ok(explicit) = env::var("UNKERNEL_CACHE_DIR")
        && !explicit.trim().is_empty()
    {
        return (PathBuf::from(explicit), false);
    }
    if let Ok(xdg) = env::var("XDG_CACHE_HOME")
        && !xdg.trim().is_empty()
    {
        return (PathBuf::from(xdg).join("unkernel"), true);
    }
    if let Ok(home) = env::var("HOME")
        && !home.trim().is_empty()
    {
        return (PathBuf::from(home).join(".cache").join("unkernel"), true);
    }
    if let Ok(local) = env::var("LOCALAPPDATA")
        && !local.trim().is_empty()
    {
        return (PathBuf::from(local).join("unkernel"), true);
    }
    if let Ok(profile) = env::var("USERPROFILE")
        && !profile.trim().is_empty()
    {
        return (PathBuf::from(profile).join(".cache").join("unkernel"), true);
    }
    (env::temp_dir().join("unkernel-cache"), false)
}

pub fn release_cache_dir() -> PathBuf {
    cache_root_with_privacy().0.join(UNKERNEL_RELEASE_TAG)
}

fn release_base_url() -> Result<String, String> {
    let raw = env::var("UNKERNEL_RELEASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASE_URL.to_string());
    let trimmed = raw.trim().trim_end_matches('/');
    let ok = trimmed.starts_with("https://")
        || trimmed.starts_with("http://127.0.0.1")
        || trimmed.starts_with("http://localhost");
    if !ok {
        return Err(format!(
            "refused insecure UNKERNEL_RELEASE_URL '{trimmed}' (must be https:// or localhost)"
        ));
    }
    Ok(trimmed.to_string())
}

pub fn ensure_kernel_wasm(
    capability_dir: Option<&Path>,
    explicit: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        return Err(format!("kernel wasm not found: {}", p.display()));
    }
    if let Ok(env_path) = env::var("UNKERNEL_WASM_PATH")
        && !env_path.trim().is_empty()
    {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Ok(p);
        }
        return Err(format!("UNKERNEL_WASM_PATH not found: {}", p.display()));
    }
    if let Some(cap) = capability_dir {
        let bundled = cap.join("assets").join("unkernel").join("unkernel.wasm");
        if bundled.is_file() {
            return Ok(bundled);
        }
    }
    let dir = release_cache_dir();
    fs::create_dir_all(&dir)
        .map_err(|e| format!("create kernel cache '{}': {e}", dir.display()))?;
    let cached = dir.join("unkernel.wasm");
    if cached.is_file() {
        let existing =
            fs::read(&cached).map_err(|e| format!("read '{}': {e}", cached.display()))?;
        let actual_sha = hex::encode(Sha256::digest(&existing));
        if actual_sha.eq_ignore_ascii_case(UNKERNEL_WASM_SHA256) {
            return Ok(cached);
        }
        let _ = fs::remove_file(&cached);
    }

    let url = format!("{}/unkernel.wasm", release_base_url()?);
    eprintln!("[grapheme-unkernel] downloading unkernel.wasm from {url}...");
    let bytes = download_bytes(&url)?;
    let actual_sha = hex::encode(Sha256::digest(&bytes));
    if !actual_sha.eq_ignore_ascii_case(UNKERNEL_WASM_SHA256) {
        return Err(format!(
            "SHA-256 mismatch for unkernel.wasm: expected {UNKERNEL_WASM_SHA256}, got {actual_sha}"
        ));
    }
    write_atomic(&cached, &bytes)?;
    Ok(cached)
}

pub fn ensure_distro(name: &str, project_root: &Path) -> Result<PathBuf, String> {
    if name != "alpine" && name != "debian" {
        let p = Path::new(name);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            project_root.join(p)
        };
        if resolved.is_file() {
            return Ok(resolved);
        }
        return Err(format!("distro image not found: {}", resolved.display()));
    }

    let dir = release_cache_dir();
    fs::create_dir_all(&dir)
        .map_err(|e| format!("create distro cache '{}': {e}", dir.display()))?;

    let cached = dir.join(format!("{name}.erofs"));
    if cached.is_file() && cached.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        return Ok(cached);
    }

    let base_url = release_base_url()?;
    let index_url = format!("{base_url}/distros.json");
    let index_body = ureq::get(&index_url)
        .call()
        .map_err(|e| format!("fetch {index_url}: {e}"))?
        .into_body()
        .read_to_string()
        .map_err(|e| format!("read {index_url}: {e}"))?;
    let index: DistroIndex =
        serde_json::from_str(&index_body).map_err(|e| format!("parse distros.json: {e}"))?;
    let entry = index
        .distros
        .iter()
        .find(|d| d.name == name)
        .ok_or_else(|| format!("distro '{name}' not listed in distros.json"))?;

    let img_url = format!("{base_url}/{}", entry.file);
    eprintln!(
        "[grapheme-unkernel] downloading {name} ({} bytes)...",
        entry.size
    );
    let bytes = download_bytes(&img_url)?;

    let actual_sha = hex::encode(Sha256::digest(&bytes));
    if !actual_sha.eq_ignore_ascii_case(&entry.sha256) {
        return Err(format!(
            "SHA-256 mismatch for {name}: expected {}, got {actual_sha}",
            entry.sha256
        ));
    }

    write_atomic(&cached, &bytes)?;
    Ok(cached)
}

/// Returns a safe, private `.cwasm` cache path keyed by the full 64-hex SHA-256
/// of `unkernel.wasm` + Wasmtime engine compatibility hash, or `None` if no
/// private user cache directory is available (never uses world-writable `/tmp`).
pub fn compiled_kernel_cache_path(wasm_bytes: &[u8], engine_compat_hash: u64) -> Option<PathBuf> {
    let (root, is_private) = cache_root_with_privacy();
    if !is_private {
        return None;
    }
    let dir = root.join(UNKERNEL_RELEASE_TAG).join("aot");
    if fs::create_dir_all(&dir).is_err() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            return None;
        };
        let uid = unsafe { libc::geteuid() };
        if !meta.is_dir() || meta.file_type().is_symlink() || meta.uid() != uid {
            return None;
        }
        if (meta.mode() & 0o077) != 0 {
            return None;
        }
    }
    let digest = hex::encode(Sha256::digest(wasm_bytes));
    let arch = env::consts::ARCH;
    let os = env::consts::OS;
    Some(dir.join(format!(
        "unkernel-{digest}-{engine_compat_hash:016x}-{os}-{arch}.cwasm"
    )))
}

/// Verify a `.cwasm` file is a regular, non-symlink file owned by the current user
/// with non-world/group-writable permissions before `unsafe Module::deserialize_file`.
pub fn is_safe_cwasm_file(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid || (meta.mode() & 0o022) != 0 {
            return false;
        }
    }
    true
}

fn download_bytes(url: &str) -> Result<Vec<u8>, String> {
    let mut reader = ureq::get(url)
        .call()
        .map_err(|e| format!("download {url}: {e}"))?
        .into_body()
        .into_reader();
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {url}: {e}"))?;
    Ok(bytes)
}

pub fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("artifact");
    let tmp = target.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("write '{}': {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    #[cfg(windows)]
    if target.exists() {
        let _ = fs::remove_file(target);
    }
    fs::rename(&tmp, target).map_err(|e| format!("install '{}': {e}", target.display()))
}

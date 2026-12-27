//! Distro image (`alpine.erofs`, `debian.erofs`) and `unkernel.wasm` cache +
//! SHA-256 verified fetcher.
//!
//! Uses `~/.cache/unkernel/<RELEASE_TAG>` (or `UNKERNEL_CACHE_DIR`) so cached
//! images and precompiled Wasmtime `.cwasm` artifacts are shared cleanly.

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

pub fn cache_root() -> PathBuf {
    if let Ok(explicit) = env::var("UNKERNEL_CACHE_DIR")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit);
    }
    if let Ok(xdg) = env::var("XDG_CACHE_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("unkernel");
    }
    if let Ok(home) = env::var("HOME") {
        return PathBuf::from(home).join(".cache").join("unkernel");
    }
    env::temp_dir().join("unkernel-cache")
}

pub fn release_cache_dir() -> PathBuf {
    cache_root().join(UNKERNEL_RELEASE_TAG)
}

fn release_base_url() -> String {
    env::var("UNKERNEL_RELEASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASE_URL.to_string())
        .trim_end_matches('/')
        .to_string()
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
    if cached.is_file() && cached.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        return Ok(cached);
    }

    let url = format!("{}/unkernel.wasm", release_base_url());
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

    let base_url = release_base_url();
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

/// Cache path for the AOT-compiled Wasmtime `.cwasm` artifact keyed by the
/// kernel binary SHA-256, host architecture, and Wasmtime major version.
pub fn compiled_kernel_cache_path(wasm_bytes: &[u8]) -> Option<PathBuf> {
    let dir = release_cache_dir();
    let _ = fs::create_dir_all(&dir);
    let digest = hex::encode(Sha256::digest(wasm_bytes));
    let short = &digest[..16];
    let arch = env::consts::ARCH;
    let os = env::consts::OS;
    Some(dir.join(format!("unkernel-{short}-wasmtime48-{os}-{arch}.cwasm")))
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

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("artifact");
    let tmp = target.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| format!("write '{}': {e}", tmp.display()))?;
    fs::rename(&tmp, target).map_err(|e| format!("install '{}': {e}", target.display()))
}

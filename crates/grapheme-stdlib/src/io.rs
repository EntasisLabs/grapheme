//! Native host filesystem operations (`io.*`).
//!
//! Runtime policy enforcement (`PolicyGuard::check_io_read` / `check_io_write`)
//! runs before dispatch in `grapheme-runtime`. Compiles cleanly on native hosts
//! and `wasm32-wasip1`, returning structured errors on `wasm32-unknown-unknown`.

use serde_json::{Value as JsonValue, json};
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::fs::{self, OpenOptions};
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::io::Write;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::path::Path;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::time::UNIX_EPOCH;

/// Reads a UTF-8 text file at `path`.
pub fn read_text(args: &JsonValue) -> JsonValue {
    let Some(path) = arg_str(args, "path") else {
        return json!({
            "ok": false,
            "path": "",
            "error": "io.read_text requires 'path'",
        });
    };

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        return json!({
            "ok": false,
            "path": path,
            "error": "io.read_text is not available on wasm32-unknown-unknown",
        });
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    match fs::read_to_string(&path) {
        Ok(text) => {
            let bytes = text.len();
            json!({
                "ok": true,
                "path": path,
                "text": text,
                "bytes": bytes,
            })
        }
        Err(err) => json!({
            "ok": false,
            "path": path,
            "error": format!("read_text failed for '{path}': {err}"),
        }),
    }
}

/// Writes UTF-8 `text` to `path`, creating parent directories when
/// `create_dirs: true`.
pub fn write_text(args: &JsonValue) -> JsonValue {
    let Some(path) = arg_str(args, "path") else {
        return json!({
            "ok": false,
            "path": "",
            "error": "io.write_text requires 'path'",
        });
    };
    let Some(text) = args.get("text").and_then(|v| v.as_str()) else {
        return json!({
            "ok": false,
            "path": path,
            "error": "io.write_text requires 'text'",
        });
    };
    let create_dirs = args
        .get("create_dirs")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        let _ = (text, create_dirs);
        return json!({
            "ok": false,
            "path": path,
            "error": "io.write_text is not available on wasm32-unknown-unknown",
        });
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        if create_dirs
            && let Some(parent) = Path::new(&path).parent()
            && !parent.as_os_str().is_empty()
            && let Err(err) = fs::create_dir_all(parent)
        {
            return json!({
                "ok": false,
                "path": path,
                "error": format!("write_text failed creating parent dirs for '{path}': {err}"),
            });
        }

        match fs::write(&path, text.as_bytes()) {
            Ok(()) => json!({
                "ok": true,
                "path": path,
                "bytes": text.len(),
            }),
            Err(err) => json!({
                "ok": false,
                "path": path,
                "error": format!("write_text failed for '{path}': {err}"),
            }),
        }
    }
}

/// Appends UTF-8 `text` to `path` (creating the file if absent, and creating
/// parent directories when `create_dirs: true`).
pub fn append_text(args: &JsonValue) -> JsonValue {
    let Some(path) = arg_str(args, "path") else {
        return json!({
            "ok": false,
            "path": "",
            "error": "io.append_text requires 'path'",
        });
    };
    let Some(text) = args.get("text").and_then(|v| v.as_str()) else {
        return json!({
            "ok": false,
            "path": path,
            "error": "io.append_text requires 'text'",
        });
    };
    let create_dirs = args
        .get("create_dirs")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        let _ = (text, create_dirs);
        return json!({
            "ok": false,
            "path": path,
            "error": "io.append_text is not available on wasm32-unknown-unknown",
        });
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        if create_dirs
            && let Some(parent) = Path::new(&path).parent()
            && !parent.as_os_str().is_empty()
            && let Err(err) = fs::create_dir_all(parent)
        {
            return json!({
                "ok": false,
                "path": path,
                "error": format!("append_text failed creating parent dirs for '{path}': {err}"),
            });
        }

        let file = OpenOptions::new().create(true).append(true).open(&path);
        match file.and_then(|mut f| f.write_all(text.as_bytes())) {
            Ok(()) => json!({
                "ok": true,
                "path": path,
                "bytes": text.len(),
            }),
            Err(err) => json!({
                "ok": false,
                "path": path,
                "error": format!("append_text failed for '{path}': {err}"),
            }),
        }
    }
}

/// Lists directory entries at `path` (default `"."`), sorted deterministically.
/// Set `recursive: true` to walk subdirectories recursively.
pub fn list_dir(args: &JsonValue) -> JsonValue {
    let path = arg_str(args, "path").unwrap_or_else(|| ".".to_string());
    let recursive = args
        .get("recursive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        let _ = recursive;
        return json!({
            "ok": false,
            "path": path,
            "entries": [],
            "count": 0,
            "error": "io.list_dir is not available on wasm32-unknown-unknown",
        });
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        let root = Path::new(&path);
        let mut entries = Vec::new();
        if let Err(err) = collect_dir_entries(root, root, recursive, &mut entries) {
            return json!({
                "ok": false,
                "path": path,
                "entries": [],
                "count": 0,
                "error": format!("list_dir failed for '{path}': {err}"),
            });
        }
        entries.sort();
        let count = entries.len();
        json!({
            "ok": true,
            "path": path,
            "entries": entries,
            "count": count,
        })
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn collect_dir_entries(
    root: &Path,
    dir: &Path,
    recursive: bool,
    out: &mut Vec<String>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let entry_path = entry.path();
        let rel = entry_path
            .strip_prefix(root)
            .unwrap_or(&entry_path)
            .to_string_lossy()
            .replace('\\', "/");
        out.push(rel);
        if recursive && entry.file_type()?.is_dir() {
            collect_dir_entries(root, &entry_path, true, out)?;
        }
    }
    Ok(())
}

/// Checks whether `path` exists and whether it is a file or directory.
pub fn exists(args: &JsonValue) -> JsonValue {
    let Some(path) = arg_str(args, "path") else {
        return json!({
            "ok": false,
            "path": "",
            "exists": false,
            "is_file": false,
            "is_dir": false,
            "error": "io.exists requires 'path'",
        });
    };

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        return json!({
            "ok": false,
            "path": path,
            "exists": false,
            "is_file": false,
            "is_dir": false,
            "error": "io.exists is not available on wasm32-unknown-unknown",
        });
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        match fs::metadata(&path) {
            Ok(meta) => json!({
                "ok": true,
                "path": path,
                "exists": true,
                "is_file": meta.is_file(),
                "is_dir": meta.is_dir(),
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => json!({
                "ok": true,
                "path": path,
                "exists": false,
                "is_file": false,
                "is_dir": false,
            }),
            Err(err) => json!({
                "ok": false,
                "path": path,
                "exists": false,
                "is_file": false,
                "is_dir": false,
                "error": format!("exists failed for '{path}': {err}"),
            }),
        }
    }
}

/// Returns filesystem metadata for `path`.
pub fn stat(args: &JsonValue) -> JsonValue {
    let Some(path) = arg_str(args, "path") else {
        return json!({
            "ok": false,
            "path": "",
            "exists": false,
            "error": "io.stat requires 'path'",
        });
    };

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        return json!({
            "ok": false,
            "path": path,
            "exists": false,
            "error": "io.stat is not available on wasm32-unknown-unknown",
        });
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    match fs::metadata(&path) {
        Ok(meta) => {
            let modified_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64);
            json!({
                "ok": true,
                "path": path,
                "exists": true,
                "is_file": meta.is_file(),
                "is_dir": meta.is_dir(),
                "size_bytes": meta.len(),
                "modified_ms": modified_ms,
            })
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => json!({
            "ok": true,
            "path": path,
            "exists": false,
            "is_file": false,
            "is_dir": false,
            "size_bytes": 0,
            "modified_ms": JsonValue::Null,
        }),
        Err(err) => json!({
            "ok": false,
            "path": path,
            "exists": false,
            "error": format!("stat failed for '{path}': {err}"),
        }),
    }
}

/// Creates a directory at `path` (recursively by default, like `mkdir -p`).
pub fn mkdir(args: &JsonValue) -> JsonValue {
    let Some(path) = arg_str(args, "path") else {
        return json!({
            "ok": false,
            "path": "",
            "error": "io.mkdir requires 'path'",
        });
    };
    let recursive = args
        .get("recursive")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        let _ = recursive;
        return json!({
            "ok": false,
            "path": path,
            "error": "io.mkdir is not available on wasm32-unknown-unknown",
        });
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        let res = if recursive {
            fs::create_dir_all(&path)
        } else {
            fs::create_dir(&path)
        };
        match res {
            Ok(()) => json!({
                "ok": true,
                "path": path,
            }),
            Err(err) => json!({
                "ok": false,
                "path": path,
                "error": format!("mkdir failed for '{path}': {err}"),
            }),
        }
    }
}

/// Removes a file or directory at `path` (`recursive: true` required for
/// non-empty directories).
pub fn remove(args: &JsonValue) -> JsonValue {
    let Some(path) = arg_str(args, "path") else {
        return json!({
            "ok": false,
            "path": "",
            "removed": false,
            "error": "io.remove requires 'path'",
        });
    };
    let recursive = args
        .get("recursive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        let _ = recursive;
        return json!({
            "ok": false,
            "path": path,
            "removed": false,
            "error": "io.remove is not available on wasm32-unknown-unknown",
        });
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        let target = Path::new(&path);
        let meta = match fs::symlink_metadata(target) {
            Ok(meta) => meta,
            Err(err) => {
                return json!({
                    "ok": false,
                    "path": path,
                    "removed": false,
                    "error": format!("remove failed for '{path}': {err}"),
                });
            }
        };

        let res = if meta.is_dir() {
            if recursive {
                fs::remove_dir_all(target)
            } else {
                fs::remove_dir(target)
            }
        } else {
            fs::remove_file(target)
        };

        match res {
            Ok(()) => json!({
                "ok": true,
                "path": path,
                "removed": true,
            }),
            Err(err) => json!({
                "ok": false,
                "path": path,
                "removed": false,
                "error": format!("remove failed for '{path}': {err}"),
            }),
        }
    }
}

fn arg_str(args: &JsonValue, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            args.get("__input")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn write_append_read_stat_exists_list_mkdir_remove_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested_dir = dir.path().join("sub/deep");
        let file_path = nested_dir.join("note.txt");

        let mk = mkdir(&json!({ "path": nested_dir.to_string_lossy() }));
        assert_eq!(mk["ok"], true);

        let w = write_text(&json!({
            "path": file_path.to_string_lossy(),
            "text": "hello"
        }));
        assert_eq!(w["ok"], true);
        assert_eq!(w["bytes"], 5);

        let a = append_text(&json!({
            "path": file_path.to_string_lossy(),
            "text": " world"
        }));
        assert_eq!(a["ok"], true);
        assert_eq!(a["bytes"], 6);

        let r = read_text(&json!({ "path": file_path.to_string_lossy() }));
        assert_eq!(r["ok"], true);
        assert_eq!(r["text"], "hello world");
        assert_eq!(r["bytes"], 11);

        let ex = exists(&json!({ "path": file_path.to_string_lossy() }));
        assert_eq!(ex["exists"], true);
        assert_eq!(ex["is_file"], true);
        assert_eq!(ex["is_dir"], false);

        let st = stat(&json!({ "path": file_path.to_string_lossy() }));
        assert_eq!(st["ok"], true);
        assert_eq!(st["size_bytes"], 11);
        assert!(st["modified_ms"].as_u64().is_some());

        let listed = list_dir(&json!({
            "path": dir.path().to_string_lossy(),
            "recursive": true
        }));
        assert_eq!(listed["ok"], true);
        assert_eq!(listed["entries"], json!(["sub", "sub/deep", "sub/deep/note.txt"]));
        assert_eq!(listed["count"], 3);

        // Non-recursive remove of non-empty dir fails cleanly.
        let sub_dir = dir.path().join("sub");
        let fail_rm = remove(&json!({ "path": sub_dir.to_string_lossy() }));
        assert_eq!(fail_rm["ok"], false);
        assert_eq!(fail_rm["removed"], false);

        // Recursive remove succeeds.
        let ok_rm = remove(&json!({
            "path": sub_dir.to_string_lossy(),
            "recursive": true
        }));
        assert_eq!(ok_rm["ok"], true);
        assert_eq!(ok_rm["removed"], true);

        let gone = exists(&json!({ "path": file_path.to_string_lossy() }));
        assert_eq!(gone["exists"], false);
    }

    #[test]
    fn write_text_create_dirs_creates_missing_parents() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a/b/c.txt");
        let out = write_text(&json!({
            "path": path.to_string_lossy(),
            "text": "nested",
            "create_dirs": true
        }));
        assert_eq!(out["ok"], true);
        assert_eq!(fs::read_to_string(&path).expect("read"), "nested");
    }
}

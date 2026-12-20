//! Policy-gated host primitives for externally mounted capabilities.
//!
//! These primitives let `.gr` + `.wasm` capabilities (such as `serve`) perform
//! bounded filesystem reads, directory watching, and HTTP/SSE serving without
//! needing a native binary or baking domain logic into `grapheme` core. Every
//! operation enforces [`PolicyGuard`] fail-closed before touching the OS.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};

use crate::error::RuntimeError;
use crate::module_manifest::{EffectKind, ExportedOp, ModuleAbi, ModuleManifest, ResourceLimits};
use crate::policy::PolicyGuard;

/// Host primitive module manifests (`net`, `fs`, `compiler`) registered into
/// `ModuleRegistry` when executing a mounted `.gr` capability.
pub fn host_primitive_module_manifests() -> Vec<ModuleManifest> {
    let limits = ResourceLimits {
        max_cpu_ms: 60_000,
        max_memory_mb: 256,
        max_io_bytes: 32 * 1024 * 1024,
        max_network_calls: 0,
    };
    vec![
        ModuleManifest {
            module_id: "net".to_string(),
            version: "1.0.0".to_string(),
            abi: ModuleAbi::MirV1,
            entrypoint: "net.host".to_string(),
            exported_ops: vec![ExportedOp {
                op: "http_serve".to_string(),
                input_schema_ref: None,
                output_schema_ref: None,
                effect: EffectKind::Network,
            }],
            required_capabilities: Vec::new(),
            limits: limits.clone(),
        },
        ModuleManifest {
            module_id: "fs".to_string(),
            version: "1.0.0".to_string(),
            abi: ModuleAbi::MirV1,
            entrypoint: "fs.host".to_string(),
            exported_ops: vec![
                ExportedOp {
                    op: "read_file".to_string(),
                    input_schema_ref: None,
                    output_schema_ref: None,
                    effect: EffectKind::Io,
                },
                ExportedOp {
                    op: "read_base64".to_string(),
                    input_schema_ref: None,
                    output_schema_ref: None,
                    effect: EffectKind::Io,
                },
                ExportedOp {
                    op: "list_dir".to_string(),
                    input_schema_ref: None,
                    output_schema_ref: None,
                    effect: EffectKind::Io,
                },
                ExportedOp {
                    op: "stat".to_string(),
                    input_schema_ref: None,
                    output_schema_ref: None,
                    effect: EffectKind::Io,
                },
                ExportedOp {
                    op: "write_file".to_string(),
                    input_schema_ref: None,
                    output_schema_ref: None,
                    effect: EffectKind::Io,
                },
                ExportedOp {
                    op: "write_base64".to_string(),
                    input_schema_ref: None,
                    output_schema_ref: None,
                    effect: EffectKind::Io,
                },
            ],
            required_capabilities: Vec::new(),
            limits: limits.clone(),
        },
        ModuleManifest {
            module_id: "compiler".to_string(),
            version: "1.0.0".to_string(),
            abi: ModuleAbi::MirV1,
            entrypoint: "compiler.host".to_string(),
            exported_ops: vec![
                ExportedOp {
                    op: "compile".to_string(),
                    input_schema_ref: None,
                    output_schema_ref: None,
                    effect: EffectKind::Pure,
                },
                ExportedOp {
                    op: "eval_store".to_string(),
                    input_schema_ref: None,
                    output_schema_ref: None,
                    effect: EffectKind::Pure,
                },
                ExportedOp {
                    op: "invoke_action".to_string(),
                    input_schema_ref: None,
                    output_schema_ref: None,
                    effect: EffectKind::Io,
                },
            ],
            required_capabilities: Vec::new(),
            limits,
        },
    ]
}

/// JSON capability catalog declaring typed signatures for the mount host
/// primitives (`net.http_serve`, `fs.*`, `compiler.*`).
pub fn host_primitive_capability_catalog_json() -> &'static str {
    r#"{
  "modules": [
    {
      "module_id": "net",
      "ops": [
        {
          "op": "http_serve",
          "effect": "network",
          "args": [
            { "name": "bind", "type": "String", "required": true },
            { "name": "handler", "type": "String", "required": true },
            { "name": "hmr_path", "type": "String", "required": false },
            { "name": "watch_paths", "type": "Array", "required": false },
            { "name": "max_requests", "type": "Int", "required": false }
          ]
        }
      ]
    },
    {
      "module_id": "fs",
      "ops": [
        {
          "op": "read_file",
          "effect": "io",
          "args": [
            { "name": "path", "type": "String", "required": true },
            { "name": "pass", "type": "Any", "required": false }
          ]
        },
        {
          "op": "read_base64",
          "effect": "io",
          "args": [
            { "name": "path", "type": "String", "required": true },
            { "name": "pass", "type": "Any", "required": false }
          ]
        },
        {
          "op": "list_dir",
          "effect": "io",
          "args": [
            { "name": "path", "type": "String", "required": true },
            { "name": "paths", "type": "Array", "required": false },
            { "name": "recursive", "type": "Bool", "required": false },
            { "name": "pass", "type": "Any", "required": false }
          ]
        },
        {
          "op": "stat",
          "effect": "io",
          "args": [
            { "name": "path", "type": "String", "required": true },
            { "name": "pass", "type": "Any", "required": false }
          ]
        },
        {
          "op": "write_file",
          "effect": "io",
          "args": [
            { "name": "path", "type": "String", "required": true },
            { "name": "content", "type": "String", "required": true },
            { "name": "pass", "type": "Any", "required": false }
          ]
        },
        {
          "op": "write_base64",
          "effect": "io",
          "args": [
            { "name": "path", "type": "String", "required": true },
            { "name": "content_base64", "type": "String", "required": true },
            { "name": "pass", "type": "Any", "required": false }
          ]
        }
      ]
    },
    {
      "module_id": "compiler",
      "ops": [
        {
          "op": "compile",
          "effect": "pure",
          "args": [
            { "name": "source", "type": "String", "required": false },
            { "name": "path", "type": "String", "required": false }
          ]
        },
        {
          "op": "eval_store",
          "effect": "pure",
          "args": [
            { "name": "source", "type": "String", "required": false },
            { "name": "path", "type": "String", "required": false },
            { "name": "glyph", "type": "String", "required": false },
            { "name": "loader", "type": "String", "required": false },
            { "name": "loader_args", "type": "Object", "required": false },
            { "name": "include_artifact", "type": "Bool", "required": false },
            { "name": "pass", "type": "Any", "required": false }
          ]
        },
        {
          "op": "invoke_action",
          "effect": "io",
          "args": [
            { "name": "source", "type": "String", "required": false },
            { "name": "path", "type": "String", "required": false },
            { "name": "action", "type": "String", "required": true },
            { "name": "payload", "type": "Object", "required": false },
            { "name": "glyph", "type": "String", "required": false },
            { "name": "loader", "type": "String", "required": false },
            { "name": "loader_args", "type": "Object", "required": false },
            { "name": "client_state", "type": "Object", "required": false }
          ]
        }
      ]
    }
  ]
}"#
}

/// Policy-gated UTF-8 file read (`fs.read_file`).
pub fn fs_read_file(guard: &PolicyGuard, path: &Path) -> Result<JsonValue, RuntimeError> {
    let resolved = guard.check_fs_read(path)?;
    let content = fs::read_to_string(&resolved).map_err(|e| {
        RuntimeError::RuntimeError(format!("fs.read_file '{}': {e}", resolved.display()))
    })?;
    Ok(json!({
        "path": resolved.display().to_string(),
        "content": content,
    }))
}

/// Policy-gated binary file read encoded as standard base64 (`fs.read_base64`).
pub fn fs_read_base64(guard: &PolicyGuard, path: &Path) -> Result<JsonValue, RuntimeError> {
    let resolved = guard.check_fs_read(path)?;
    let bytes = fs::read(&resolved).map_err(|e| {
        RuntimeError::RuntimeError(format!("fs.read_base64 '{}': {e}", resolved.display()))
    })?;
    Ok(json!({
        "path": resolved.display().to_string(),
        "size": bytes.len(),
        "content_base64": base64_encode(&bytes),
    }))
}

/// Policy-gated UTF-8 file write (`fs.write_file`). Creates missing parent
/// directories within the granted `fs.write` root before writing.
pub fn fs_write_file(
    guard: &PolicyGuard,
    path: &Path,
    content: &str,
) -> Result<JsonValue, RuntimeError> {
    let resolved = guard.check_fs_write(path)?;
    if let Some(parent) = resolved.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            RuntimeError::RuntimeError(format!("fs.write_file mkdir '{}': {e}", parent.display()))
        })?;
    }
    let verified = guard.check_fs_write(&resolved)?;
    fs::write(&verified, content.as_bytes()).map_err(|e| {
        RuntimeError::RuntimeError(format!("fs.write_file '{}': {e}", verified.display()))
    })?;
    Ok(json!({
        "path": verified.display().to_string(),
        "bytes": content.len(),
    }))
}

/// Policy-gated binary file write from standard base64 (`fs.write_base64`).
/// Creates missing parent directories within the granted `fs.write` root.
pub fn fs_write_base64(
    guard: &PolicyGuard,
    path: &Path,
    content_base64: &str,
) -> Result<JsonValue, RuntimeError> {
    let bytes = base64_decode(content_base64)
        .ok_or_else(|| RuntimeError::RuntimeError("fs.write_base64: invalid base64".to_string()))?;
    let resolved = guard.check_fs_write(path)?;
    if let Some(parent) = resolved.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            RuntimeError::RuntimeError(format!("fs.write_base64 mkdir '{}': {e}", parent.display()))
        })?;
    }
    let verified = guard.check_fs_write(&resolved)?;
    fs::write(&verified, &bytes).map_err(|e| {
        RuntimeError::RuntimeError(format!("fs.write_base64 '{}': {e}", verified.display()))
    })?;
    Ok(json!({
        "path": verified.display().to_string(),
        "bytes": bytes.len(),
    }))
}

/// Policy-gated metadata check (`fs.stat`).
pub fn fs_stat(guard: &PolicyGuard, path: &Path) -> Result<JsonValue, RuntimeError> {
    let resolved = guard.check_fs_read(path)?;
    match fs::metadata(&resolved) {
        Ok(meta) => Ok(json!({
            "path": resolved.display().to_string(),
            "exists": true,
            "is_file": meta.is_file(),
            "is_dir": meta.is_dir(),
            "size": meta.len(),
        })),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(json!({
            "path": resolved.display().to_string(),
            "exists": false,
            "is_file": false,
            "is_dir": false,
            "size": 0,
        })),
        Err(err) => Err(RuntimeError::RuntimeError(format!(
            "fs.stat '{}': {err}",
            resolved.display()
        ))),
    }
}

/// Policy-gated directory listing (`fs.list_dir`).
pub fn fs_list_dir(
    guard: &PolicyGuard,
    path: &Path,
    recursive: bool,
) -> Result<JsonValue, RuntimeError> {
    let resolved = guard.check_fs_read(path)?;
    let mut entries = Vec::new();
    if resolved.is_dir() {
        collect_dir_entries(&resolved, &resolved, recursive, &mut entries)?;
    }
    entries.sort_by(|a, b| {
        let a_rel = a.get("rel_path").and_then(JsonValue::as_str).unwrap_or("");
        let b_rel = b.get("rel_path").and_then(JsonValue::as_str).unwrap_or("");
        a_rel.cmp(b_rel)
    });
    Ok(json!({
        "path": resolved.display().to_string(),
        "entries": entries,
    }))
}

fn collect_dir_entries(
    root: &Path,
    dir: &Path,
    recursive: bool,
    out: &mut Vec<JsonValue>,
) -> Result<(), RuntimeError> {
    let read_dir = fs::read_dir(dir)
        .map_err(|e| RuntimeError::RuntimeError(format!("fs.list_dir '{}': {e}", dir.display())))?;
    for entry in read_dir {
        let entry = entry.map_err(|e| {
            RuntimeError::RuntimeError(format!("fs.list_dir entry '{}': {e}", dir.display()))
        })?;
        let entry_path = entry.path();
        let file_name = entry.file_name().to_string_lossy().to_string();
        if file_name.starts_with('.') || file_name == "target" || file_name == "node_modules" {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let rel = entry_path
            .strip_prefix(root)
            .unwrap_or(&entry_path)
            .to_string_lossy()
            .replace('\\', "/");
        out.push(json!({
            "name": file_name,
            "rel_path": rel,
            "path": entry_path.display().to_string(),
            "is_file": meta.is_file(),
            "is_dir": meta.is_dir(),
        }));
        if recursive && meta.is_dir() {
            collect_dir_entries(root, &entry_path, true, out)?;
        }
    }
    Ok(())
}

/// Incoming HTTP/1.1 request passed into a mounted capability's request handler.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpRequest {
    pub method: String,
    pub raw_path: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
    pub cookies: BTreeMap<String, String>,
    pub body: String,
}

/// HTTP response returned by a mounted capability's request handler.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpResponse {
    #[serde(default = "default_status")]
    pub status: u16,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub body_base64: Option<String>,
}

fn default_status() -> u16 {
    200
}

/// Configuration for [`net_http_serve`].
pub struct HttpServeConfig {
    pub bind: String,
    pub hmr_path: Option<String>,
    pub watch_paths: Vec<PathBuf>,
    pub watch_interval_ms: u64,
    pub max_requests: Option<usize>,
    pub ready_addr_tx: Option<std::sync::mpsc::Sender<SocketAddr>>,
    pub shutdown: Option<Arc<AtomicBool>>,
}

impl Default for HttpServeConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:4173".to_string(),
            hmr_path: None,
            watch_paths: Vec::new(),
            watch_interval_ms: 250,
            max_requests: None,
            ready_addr_tx: None,
            shutdown: None,
        }
    }
}

struct HmrHub {
    state: Mutex<u64>,
    condvar: Condvar,
}

impl HmrHub {
    fn new() -> Self {
        Self {
            state: Mutex::new(0),
            condvar: Condvar::new(),
        }
    }

    fn bump(&self) -> u64 {
        let mut rev = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *rev += 1;
        let current = *rev;
        self.condvar.notify_all();
        current
    }

    fn current(&self) -> u64 {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait_for_change(&self, last_seen: u64, timeout: Duration) -> Option<u64> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if *guard > last_seen {
            return Some(*guard);
        }
        let (guard, _) = self
            .condvar
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());
        if *guard > last_seen {
            Some(*guard)
        } else {
            None
        }
    }
}

/// Policy-gated HTTP/1.1 + SSE server primitive (`net.http_serve`).
///
/// Enforces `guard.check_listen` and `guard.check_fs_watch` before binding any
/// socket or starting the file watcher.
pub fn net_http_serve<F>(
    guard: &PolicyGuard,
    config: HttpServeConfig,
    handler: F,
) -> Result<JsonValue, RuntimeError>
where
    F: Fn(HttpRequest) -> Result<HttpResponse, String> + Send + Sync + 'static,
{
    guard.check_listen(&config.bind)?;
    let mut watched_roots = Vec::with_capacity(config.watch_paths.len());
    for watch_path in &config.watch_paths {
        watched_roots.push(guard.check_fs_watch(watch_path)?);
    }

    let listener = TcpListener::bind(&config.bind).map_err(|e| {
        RuntimeError::RuntimeError(format!("net.http_serve bind '{}': {e}", config.bind))
    })?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| RuntimeError::RuntimeError(format!("net.http_serve local_addr: {e}")))?;

    if let Some(tx) = config.ready_addr_tx {
        let _ = tx.send(local_addr);
    }

    let stop_flag = config
        .shutdown
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    let hmr_hub = Arc::new(HmrHub::new());

    // Start polling directory watcher for SSE hot reload if watch_paths are configured.
    let watcher_handle = if !watched_roots.is_empty() {
        let hub = Arc::clone(&hmr_hub);
        let stop = Arc::clone(&stop_flag);
        let interval = Duration::from_millis(config.watch_interval_ms.max(50));
        Some(thread::spawn(move || {
            let mut prev = snapshot_watch_tree(&watched_roots);
            while !stop.load(Ordering::Relaxed) {
                thread::sleep(interval);
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let next = snapshot_watch_tree(&watched_roots);
                if next != prev {
                    prev = next;
                    hub.bump();
                }
            }
        }))
    } else {
        None
    };

    if config.max_requests.is_some() || stop_flag.load(Ordering::Relaxed) {
        let _ = listener.set_nonblocking(false);
    }
    // Use short accept timeout when a shutdown flag is supplied so callers can stop cleanly.
    let has_external_shutdown = config.max_requests.is_none();
    if has_external_shutdown {
        let _ = listener.set_nonblocking(true);
    }

    let handler = Arc::new(handler);
    let hmr_path = config.hmr_path;
    let mut served: usize = 0;

    loop {
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
        if let Some(limit) = config.max_requests
            && served >= limit
        {
            break;
        }

        let stream = match listener.accept() {
            Ok((stream, _addr)) => stream,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            Err(err) => {
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                return Err(RuntimeError::RuntimeError(format!(
                    "net.http_serve accept: {err}"
                )));
            }
        };

        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

        let Some(request) = read_http_request(&stream) else {
            continue;
        };

        if request.method == "GET"
            && hmr_path
                .as_deref()
                .is_some_and(|p| p == request.path.as_str())
        {
            let hub = Arc::clone(&hmr_hub);
            let stop = Arc::clone(&stop_flag);
            thread::spawn(move || {
                serve_sse_client(stream, hub, stop);
            });
            continue;
        }

        served += 1;
        let handler = Arc::clone(&handler);
        if config.max_requests.is_some() {
            handle_http_connection(stream, request, &*handler);
        } else {
            thread::spawn(move || {
                handle_http_connection(stream, request, &*handler);
            });
        }
    }

    stop_flag.store(true, Ordering::Relaxed);
    hmr_hub.condvar.notify_all();
    if let Some(handle) = watcher_handle {
        let _ = handle.join();
    }

    Ok(json!({
        "bind": local_addr.to_string(),
        "served_requests": served,
    }))
}

fn handle_http_connection(
    mut stream: TcpStream,
    request: HttpRequest,
    handler: &(dyn Fn(HttpRequest) -> Result<HttpResponse, String> + Send + Sync),
) {
    let response = match handler(request) {
        Ok(resp) => resp,
        Err(err) => HttpResponse {
            status: 500,
            headers: BTreeMap::from([(
                "content-type".to_string(),
                "text/plain; charset=utf-8".to_string(),
            )]),
            body: format!("Internal Server Error: {err}"),
            body_base64: None,
        },
    };
    let _ = write_http_response(&mut stream, &response);
}

fn serve_sse_client(mut stream: TcpStream, hub: Arc<HmrHub>, stop: Arc<AtomicBool>) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let header = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream\r\n",
        "Cache-Control: no-cache\r\n",
        "Connection: keep-alive\r\n",
        "X-Accel-Buffering: no\r\n",
        "\r\n",
        "retry: 1000\n\n"
    );
    if stream.write_all(header.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }

    let mut last_seen = hub.current();
    while !stop.load(Ordering::Relaxed) {
        match hub.wait_for_change(last_seen, Duration::from_secs(15)) {
            Some(next_rev) => {
                last_seen = next_rev;
                let event = format!("event: reload\ndata: {{\"revision\":{next_rev}}}\n\n");
                if stream.write_all(event.as_bytes()).is_err() || stream.flush().is_err() {
                    break;
                }
            }
            None => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if stream.write_all(b": keepalive\n\n").is_err() || stream.flush().is_err() {
                    break;
                }
            }
        }
    }
}

fn snapshot_watch_tree(roots: &[PathBuf]) -> HashMap<PathBuf, (u64, u128)> {
    let mut out = HashMap::new();
    for root in roots {
        snapshot_path(root, &mut out);
    }
    out
}

fn snapshot_path(path: &Path, out: &mut HashMap<PathBuf, (u64, u128)>) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.is_file() {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        out.insert(path.to_path_buf(), (meta.len(), mtime));
        return;
    }
    if meta.is_dir()
        && let Ok(entries) = fs::read_dir(path)
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            snapshot_path(&entry.path(), out);
        }
    }
}

fn read_http_request(stream: &TcpStream) -> Option<HttpRequest> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }
    let mut parts = request_line
        .trim_end_matches(['\r', '\n'])
        .split_whitespace();
    let method = parts.next()?.to_ascii_uppercase();
    let raw_target = parts.next()?.to_string();

    let mut headers = BTreeMap::new();
    let mut total_header_bytes = request_line.len();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            break;
        }
        total_header_bytes += n;
        if total_header_bytes > 64 * 1024 {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_string());
        }
    }

    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
        .min(4 * 1024 * 1024);
    let mut body_bytes = vec![0u8; content_len];
    if content_len > 0 && reader.read_exact(&mut body_bytes).is_err() {
        return None;
    }
    let body = String::from_utf8_lossy(&body_bytes).to_string();

    let (raw_path_part, query_part) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target.as_str(), None),
    };
    let path = percent_decode(raw_path_part);
    let mut query = BTreeMap::new();
    if let Some(qs) = query_part {
        for pair in qs.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (percent_decode(k), percent_decode(v)),
                None => (percent_decode(pair), String::new()),
            };
            query.insert(k, v);
        }
    }

    let mut cookies = BTreeMap::new();
    if let Some(cookie_hdr) = headers.get("cookie") {
        for pair in cookie_hdr.split(';') {
            if let Some((k, v)) = pair.trim().split_once('=') {
                cookies.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
    }

    Some(HttpRequest {
        method,
        raw_path: raw_target,
        path,
        query,
        headers,
        cookies,
        body,
    })
}

fn write_http_response(stream: &mut TcpStream, response: &HttpResponse) -> std::io::Result<()> {
    let body_bytes = if let Some(b64) = response.body_base64.as_deref() {
        base64_decode(b64).unwrap_or_else(|| response.body.as_bytes().to_vec())
    } else {
        response.body.as_bytes().to_vec()
    };

    let reason = status_reason(response.status);
    let mut head = format!("HTTP/1.1 {} {}\r\n", response.status, reason);
    let mut has_content_type = false;
    for (k, v) in &response.headers {
        let lower = k.to_ascii_lowercase();
        if lower == "content-length" || lower == "connection" {
            continue;
        }
        if lower == "content-type" {
            has_content_type = true;
        }
        let clean_v = v.replace(['\r', '\n'], "");
        head.push_str(&format!("{k}: {clean_v}\r\n"));
    }
    if !has_content_type {
        head.push_str("Content-Type: text/html; charset=utf-8\r\n");
    }
    head.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    head.push_str("Connection: close\r\n\r\n");

    stream.write_all(head.as_bytes())?;
    stream.write_all(&body_bytes)?;
    stream.flush()
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 encoder (avoids adding an extra crate dependency to `grapheme-runtime`).
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(B64_TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Standard base64 decoder.
pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            vals.push(64u8);
            continue;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        vals.push(v);
    }
    if vals.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity((vals.len() / 4) * 3);
    for chunk in vals.as_chunks::<4>().0 {
        let a = chunk[0];
        let b = chunk[1];
        let c = chunk[2];
        let d = chunk[3];
        if a == 64 || b == 64 {
            return None;
        }
        out.push((a << 2) | (b >> 4));
        if c != 64 {
            out.push((b << 4) | (c >> 2));
        }
        if d != 64 {
            if c == 64 {
                return None;
            }
            out.push((c << 6) | d);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn http_serve_fails_closed_without_listen_grant() {
        let guard = PolicyGuard::default();
        let err = net_http_serve(&guard, HttpServeConfig::default(), |_| {
            Ok(HttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: "ok".to_string(),
                body_base64: None,
            })
        })
        .expect_err("net.http_serve without grant must fail");
        assert!(err.to_string().contains("net.listen is denied"), "{err}");
    }

    #[test]
    fn http_serve_handles_request_and_enforces_fs_watch_grant() {
        let tmp = std::env::temp_dir().join(format!("grapheme_http_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);
        let guard = PolicyGuard::from_grants(
            &tmp,
            &[
                "net.listen:127.0.0.1:*".to_string(),
                "fs.read:./".to_string(),
            ],
        );

        // Watching a path without fs.watch grant fails closed before binding.
        let watch_err = net_http_serve(
            &guard,
            HttpServeConfig {
                bind: "127.0.0.1:0".to_string(),
                watch_paths: vec![tmp.clone()],
                max_requests: Some(1),
                ..HttpServeConfig::default()
            },
            |_| unreachable!(),
        )
        .expect_err("watch without grant must fail");
        assert!(
            watch_err.to_string().contains("fs.watch is denied"),
            "{watch_err}"
        );

        // Serving a single request on an ephemeral port works end-to-end.
        let (tx, rx) = mpsc::channel();
        let guard_clone = guard.clone();
        let server = thread::spawn(move || {
            net_http_serve(
                &guard_clone,
                HttpServeConfig {
                    bind: "127.0.0.1:0".to_string(),
                    max_requests: Some(1),
                    ready_addr_tx: Some(tx),
                    ..HttpServeConfig::default()
                },
                |req| {
                    Ok(HttpResponse {
                        status: 200,
                        headers: BTreeMap::from([(
                            "content-type".to_string(),
                            "application/json".to_string(),
                        )]),
                        body: json!({
                            "path": req.path,
                            "q": req.query.get("name"),
                            "cookie": req.cookies.get("theme"),
                        })
                        .to_string(),
                        body_base64: None,
                    })
                },
            )
        });

        let addr = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server bound");
        let mut client = TcpStream::connect(addr).expect("connect");
        client
            .write_all(
                b"GET /posts/hello?name=world HTTP/1.1\r\nHost: localhost\r\nCookie: theme=dark\r\n\r\n",
            )
            .expect("write req");
        let mut raw_resp = String::new();
        client.read_to_string(&mut raw_resp).expect("read resp");

        assert!(raw_resp.starts_with("HTTP/1.1 200 OK\r\n"), "{raw_resp}");
        assert!(raw_resp.contains("\"path\":\"/posts/hello\""), "{raw_resp}");
        assert!(raw_resp.contains("\"q\":\"world\""), "{raw_resp}");
        assert!(raw_resp.contains("\"cookie\":\"dark\""), "{raw_resp}");

        let summary = server.join().expect("join").expect("serve ok");
        assert_eq!(summary["served_requests"], 1);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn base64_roundtrip() {
        for input in [b"".as_slice(), b"a", b"ab", b"abc", b"hello grapheme!"] {
            let enc = base64_encode(input);
            let dec = base64_decode(&enc).expect("decode");
            assert_eq!(dec, input);
        }
    }

    #[test]
    fn fs_write_enforces_grant_and_creates_nested_parents() {
        let tmp =
            std::env::temp_dir().join(format!("grapheme_fs_write_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("mkdir tmp");

        let deny_guard = PolicyGuard::from_grants(&tmp, &["fs.read:./".to_string()]);
        let denied = fs_write_file(&deny_guard, &tmp.join("out/hello.txt"), "nope")
            .expect_err("write without fs.write must fail closed");
        assert!(
            denied.to_string().contains("fs.write is denied"),
            "{denied}"
        );

        let write_guard = PolicyGuard::from_grants(
            &tmp,
            &["fs.read:./".to_string(), "fs.write:./out".to_string()],
        );
        let escape = fs_write_file(&write_guard, &tmp.join("outside.txt"), "escape")
            .expect_err("write outside fs.write root must fail");
        assert!(
            escape.to_string().contains("outside allowed roots"),
            "{escape}"
        );

        let res = fs_write_file(
            &write_guard,
            &tmp.join("out/nested/page.html"),
            "<h1>ok</h1>",
        )
        .expect("nested write inside allowed root");
        assert_eq!(res["bytes"], 11);
        assert_eq!(
            fs::read_to_string(tmp.join("out/nested/page.html")).expect("read back"),
            "<h1>ok</h1>"
        );

        let bin = b"\x89PNG\r\n\x1a\n\x00\x01";
        let b64_res = fs_write_base64(
            &write_guard,
            &tmp.join("out/assets/logo.png"),
            &base64_encode(bin),
        )
        .expect("binary base64 write");
        assert_eq!(b64_res["bytes"], bin.len());
        assert_eq!(
            fs::read(tmp.join("out/assets/logo.png")).expect("read bin"),
            bin
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}

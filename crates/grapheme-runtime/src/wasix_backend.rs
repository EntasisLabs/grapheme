use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{Value as JsonValue, json};
use wasmtime::{Engine, InstancePre, Linker, Module, Store};
use wasmtime_wasi::p1::{self, WasiP1Ctx};
use wasmtime_wasi::p2::pipe::{MemoryInputPipe, MemoryOutputPipe};
use wasmtime_wasi::{I32Exit, WasiCtxBuilder};

use crate::error::RuntimeError;
use crate::module_registry::ResolvedModuleCall;

/// Default maximum bytes buffered from a WASI module's stdout (64 MiB).
///
/// `MemoryOutputPipe` grows lazily from an empty buffer up to this ceiling, so
/// normal small JSON envelopes pay no upfront allocation while large SSR/HTML
/// responses are never truncated.
const DEFAULT_MAX_STDOUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 1024 * 1024;

/// Cross-platform Wasmtime WASI Preview 1 execution backend.
///
/// Runs sandboxed `wasm32-wasip1` modules (such as `serve_ssr.wasm` and Stage B
/// AOT containers) across Linux, macOS, and Windows (x64 & ARM64) using only
/// in-memory stdin/stdout/stderr pipes and zero host filesystem or network
/// access.
pub struct WasixBackend {
    engine: Engine,
    linker: Linker<WasiP1Ctx>,
    module_cache: Mutex<ModuleCache>,
    max_stdout_bytes: usize,
    timing_enabled: bool,
    timing_stats: Mutex<TimingStats>,
}

struct ModuleCache {
    max_modules: usize,
    modules: HashMap<PathBuf, Arc<InstancePre<WasiP1Ctx>>>,
    order: VecDeque<PathBuf>,
}

impl ModuleCache {
    fn new(max_modules: usize) -> Self {
        Self {
            max_modules,
            modules: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, path: &Path) -> Option<Arc<InstancePre<WasiP1Ctx>>> {
        self.modules.get(path).cloned()
    }

    fn insert(&mut self, path: PathBuf, module: Arc<InstancePre<WasiP1Ctx>>) {
        if self.max_modules == 0 {
            return;
        }

        while self.modules.len() >= self.max_modules {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.modules.remove(&oldest);
        }

        self.order.push_back(path.clone());
        self.modules.insert(path, module);
    }
}

#[derive(Default)]
struct TimingStats {
    calls: u64,
    cache_hits: u64,
    prepare_ms_total: u128,
    run_ms_total: u128,
    read_ms_total: u128,
    total_ms_total: u128,
    total_ms_max: u128,
}

impl TimingStats {
    fn record(
        &mut self,
        cache_hit: bool,
        prepare_ms: u128,
        run_ms: u128,
        read_ms: u128,
        total_ms: u128,
    ) {
        self.calls += 1;
        if cache_hit {
            self.cache_hits += 1;
        }
        self.prepare_ms_total += prepare_ms;
        self.run_ms_total += run_ms;
        self.read_ms_total += read_ms;
        self.total_ms_total += total_ms;
        if total_ms > self.total_ms_max {
            self.total_ms_max = total_ms;
        }
    }
}

impl WasixBackend {
    pub fn new() -> Self {
        let engine = Engine::default();
        let mut linker: Linker<WasiP1Ctx> = Linker::new(&engine);
        p1::add_to_linker_sync(&mut linker, |ctx| ctx)
            .expect("register WASI preview1 imports for wasmtime backend");

        Self {
            engine,
            linker,
            module_cache: Mutex::new(ModuleCache::new(read_cache_max_modules())),
            max_stdout_bytes: read_max_stdout_bytes(),
            timing_enabled: read_timing_enabled(),
            timing_stats: Mutex::new(TimingStats::default()),
        }
    }

    pub fn validate_environment(&self) -> Result<(), RuntimeError> {
        Ok(())
    }

    pub fn execute_call(
        &self,
        wasm_path: &Path,
        call: &ResolvedModuleCall,
        args: &JsonValue,
    ) -> Result<JsonValue, RuntimeError> {
        let started = Instant::now();
        let (instance_pre, cache_hit) = self.load_module(wasm_path)?;

        let after_module_prepare = Instant::now();

        let request = json!({
            "module": call.module_id,
            "op": call.op,
            "args": args,
        });

        let request_bytes = serde_json::to_vec(&request)
            .map_err(|e| RuntimeError::RuntimeError(format!("serialize wasix request: {e}")))?;

        let stdin = MemoryInputPipe::new(request_bytes);
        let stdout = MemoryOutputPipe::new(self.max_stdout_bytes);
        let stderr = MemoryOutputPipe::new(MAX_STDERR_BYTES);

        let wasi_ctx = WasiCtxBuilder::new()
            .arg(&call.module_id)
            .stdin(stdin)
            .stdout(stdout.clone())
            .stderr(stderr.clone())
            .build_p1();

        {
            let mut store = Store::new(&self.engine, wasi_ctx);
            let instance = instance_pre
                .instantiate(&mut store)
                .map_err(|e| RuntimeError::RuntimeError(format!("instantiate wasm module: {e}")))?;
            let start = instance
                .get_typed_func::<(), ()>(&mut store, "_start")
                .map_err(|e| RuntimeError::RuntimeError(format!("resolve wasm _start: {e}")))?;

            if let Err(err) = start.call(&mut store, ()) {
                if let Some(exit) = err.downcast_ref::<I32Exit>() {
                    if exit.0 != 0 {
                        let stderr_bytes = stderr.contents();
                        let detail = String::from_utf8_lossy(&stderr_bytes);
                        let detail = detail.trim();
                        return Err(RuntimeError::RuntimeError(if detail.is_empty() {
                            format!("run wasm module: exited with status {}", exit.0)
                        } else {
                            format!("run wasm module: exited with status {}: {detail}", exit.0)
                        }));
                    }
                } else {
                    let stderr_bytes = stderr.contents();
                    let detail = String::from_utf8_lossy(&stderr_bytes);
                    let detail = detail.trim();
                    return Err(RuntimeError::RuntimeError(if detail.is_empty() {
                        format!("run wasm module: {err}")
                    } else {
                        format!("run wasm module: {err} (stderr: {detail})")
                    }));
                }
            }
        }

        let after_run = Instant::now();

        let stdout_bytes = stdout.contents();
        let stdout_text = String::from_utf8(stdout_bytes.to_vec())
            .map_err(|e| RuntimeError::RuntimeError(format!("read wasm stdout: {e}")))?;

        let finished = Instant::now();

        if self.timing_enabled {
            let prepare_ms = after_module_prepare.duration_since(started).as_millis();
            let run_ms = after_run.duration_since(after_module_prepare).as_millis();
            let read_ms = finished.duration_since(after_run).as_millis();
            let total_ms = finished.duration_since(started).as_millis();

            if let Ok(mut stats) = self.timing_stats.lock() {
                stats.record(cache_hit, prepare_ms, run_ms, read_ms, total_ms);
            }
        }

        let trimmed = stdout_text.trim();
        if trimmed.is_empty() {
            return Ok(JsonValue::Null);
        }

        match serde_json::from_str::<JsonValue>(trimmed) {
            Ok(parsed) => Ok(normalize_host_envelope(parsed)),
            Err(_) => Ok(json!({ "stdout": trimmed })),
        }
    }

    fn load_module(
        &self,
        wasm_path: &Path,
    ) -> Result<(Arc<InstancePre<WasiP1Ctx>>, bool), RuntimeError> {
        {
            let cache = self
                .module_cache
                .lock()
                .map_err(|_| RuntimeError::RuntimeError("acquire module cache lock".to_string()))?;

            if let Some(module) = cache.get(wasm_path) {
                return Ok((module, true));
            }
        }

        let wasm_bytes = std::fs::read(wasm_path).map_err(|e| {
            RuntimeError::RuntimeError(format!("read wasm module '{}': {e}", wasm_path.display()))
        })?;

        let module = Module::new(&self.engine, &wasm_bytes).map_err(|e| {
            RuntimeError::RuntimeError(format!(
                "compile wasm module '{}': {e}",
                wasm_path.display()
            ))
        })?;

        if !is_wasi_module(&module) {
            return Err(RuntimeError::ArtifactCompatibilityError(format!(
                "wasm module '{}' is not WASI/WASIX compatible",
                wasm_path.display()
            )));
        }

        let instance_pre = Arc::new(self.linker.instantiate_pre(&module).map_err(|e| {
            RuntimeError::RuntimeError(format!("link wasm module '{}': {e}", wasm_path.display()))
        })?);

        let mut cache = self
            .module_cache
            .lock()
            .map_err(|_| RuntimeError::RuntimeError("acquire module cache lock".to_string()))?;

        if let Some(existing) = cache.get(wasm_path) {
            return Ok((existing, true));
        }

        cache.insert(wasm_path.to_path_buf(), instance_pre.clone());
        Ok((instance_pre, false))
    }
}

impl Default for WasixBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WasixBackend {
    fn drop(&mut self) {
        if !self.timing_enabled {
            return;
        }

        let Ok(stats) = self.timing_stats.lock() else {
            return;
        };
        if stats.calls == 0 {
            return;
        }

        let calls = stats.calls as u128;
        eprintln!(
            "[timing-summary] calls={} cache_hits={} cache_hit_rate_pct={:.1} avg_prepare_ms={} avg_run_ms={} avg_read_ms={} avg_total_ms={} max_total_ms={}",
            stats.calls,
            stats.cache_hits,
            (stats.cache_hits as f64 / stats.calls as f64) * 100.0,
            stats.prepare_ms_total / calls,
            stats.run_ms_total / calls,
            stats.read_ms_total / calls,
            stats.total_ms_total / calls,
            stats.total_ms_max,
        );
    }
}

fn is_wasi_module(module: &Module) -> bool {
    let has_wasi_import = module
        .imports()
        .any(|import| matches!(import.module(), "wasi_snapshot_preview1" | "wasi_unstable"));
    has_wasi_import && module.get_export("_start").is_some()
}

fn normalize_host_envelope(raw: JsonValue) -> JsonValue {
    if raw.as_object().is_some_and(|obj| {
        obj.contains_key("data") && obj.contains_key("meta") && obj.contains_key("error")
    }) {
        return raw;
    }

    if raw.get("error").and_then(|v| v.as_str()).is_some() {
        return json!({
            "data": raw.get("data").cloned().unwrap_or(JsonValue::Null),
            "meta": json!({ "legacy_flat": true, "adapter": "wasix" }),
            "error": raw.get("error").and_then(|v| v.as_str()),
        });
    }

    json!({
        "data": raw,
        "meta": json!({ "legacy_flat": true, "adapter": "wasix" }),
        "error": null,
    })
}

fn read_cache_max_modules() -> usize {
    std::env::var("GRAPHEME_WASIX_CACHE_MAX_MODULES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(8)
}

fn read_max_stdout_bytes() -> usize {
    std::env::var("GRAPHEME_WASIX_MAX_STDOUT_BYTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_STDOUT_BYTES)
}

fn read_timing_enabled() -> bool {
    std::env::var("GRAPHEME_RUNTIME_TIMING")
        .ok()
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module_manifest::ModuleAbi;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn assert_send_sync<T: Send + Sync>() {}

    fn temp_wasm_path(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "grapheme-wasmtime-{label}-{}-{nanos}.wasm",
            std::process::id()
        ))
    }

    fn test_call(module_id: &str, op: &str, wasm_path: &Path) -> ResolvedModuleCall {
        ResolvedModuleCall {
            module_id: module_id.to_string(),
            op: op.to_string(),
            abi: ModuleAbi::WasixV1,
            wasm_path: Some(wasm_path.to_path_buf()),
            generation_id: None,
            content_hash: None,
        }
    }

    #[test]
    fn backend_is_send_and_sync() {
        assert_send_sync::<WasixBackend>();
    }

    #[test]
    fn executes_wasi_p1_stdin_to_stdout_and_handles_exit_zero() {
        // Minimal WASI P1 module that reads stdin (JSON request), verifies it
        // received non-empty input, writes a JSON envelope to stdout, and exits
        // cleanly via proc_exit(0).
        let wasm = wat::parse_str(
            r#"(module
                (import "wasi_snapshot_preview1" "fd_read"
                    (func $fd_read (param i32 i32 i32 i32) (result i32)))
                (import "wasi_snapshot_preview1" "fd_write"
                    (func $fd_write (param i32 i32 i32 i32) (result i32)))
                (import "wasi_snapshot_preview1" "proc_exit"
                    (func $proc_exit (param i32)))
                (memory 1)
                (export "memory" (memory 0))
                ;; iov for stdin read at offset 0: ptr=256, len=256
                (data (i32.const 0) "\00\01\00\00\00\01\00\00")
                ;; JSON payload at offset 64: {"ok":true,"echo":1} (20 bytes)
                (data (i32.const 64) "{\"ok\":true,\"echo\":1}")
                ;; iov for stdout write at offset 16: ptr=64, len=20
                (data (i32.const 16) "\40\00\00\00\14\00\00\00")
                (func $_start
                    (drop (call $fd_read (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 32)))
                    (if (i32.eqz (i32.load (i32.const 32)))
                        (then (call $proc_exit (i32.const 9)))
                    )
                    (drop (call $fd_write (i32.const 1) (i32.const 16) (i32.const 1) (i32.const 36)))
                    (call $proc_exit (i32.const 0))
                )
                (export "_start" (func $_start))
            )"#,
        )
        .expect("compile WAT");

        let path = temp_wasm_path("ok");
        std::fs::write(&path, wasm).expect("write wasm");

        let backend = WasixBackend::new();
        backend.validate_environment().expect("validate");
        let call = test_call("demo", "ping", &path);

        // Run twice to exercise both cold compile and warm cache hit.
        for _ in 0..2 {
            let out = backend
                .execute_call(&path, &call, &json!({ "hello": "windows" }))
                .expect("execute WASI module");
            assert_eq!(out["data"]["ok"], json!(true));
            assert_eq!(out["data"]["echo"], json!(1));
            assert_eq!(out["error"], JsonValue::Null);
        }

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rejects_non_wasi_module() {
        let wasm = wat::parse_str(r#"(module (func (export "add") (result i32) (i32.const 42)))"#)
            .expect("compile non-WASI WAT");
        let path = temp_wasm_path("non-wasi");
        std::fs::write(&path, wasm).expect("write wasm");

        let backend = WasixBackend::new();
        let call = test_call("demo", "add", &path);
        let err = backend
            .execute_call(&path, &call, &json!({}))
            .expect_err("non-WASI module should be rejected");
        assert!(
            matches!(err, RuntimeError::ArtifactCompatibilityError(_)),
            "expected ArtifactCompatibilityError, got {err:?}"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn surfaces_nonzero_proc_exit_as_runtime_error() {
        let wasm = wat::parse_str(
            r#"(module
                (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))
                (memory 1)
                (export "memory" (memory 0))
                (func $_start (call $proc_exit (i32.const 7)))
                (export "_start" (func $_start))
            )"#,
        )
        .expect("compile failing WAT");
        let path = temp_wasm_path("exit-7");
        std::fs::write(&path, wasm).expect("write wasm");

        let backend = WasixBackend::new();
        let call = test_call("demo", "fail", &path);
        let err = backend
            .execute_call(&path, &call, &json!({}))
            .expect_err("non-zero exit should fail");
        assert!(
            err.to_string().contains("exited with status 7"),
            "unexpected error message: {err}"
        );

        let _ = std::fs::remove_file(&path);
    }
}

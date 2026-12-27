//! Pure-Rust Wasmtime 48 host for the Grapheme `unkernel` capability.
//!
//! Boots unmodified `unkernel.wasm` (Linux 7.3/7.4 compiled to WebAssembly)
//! using Wasmtime's native WebAssembly Stack Switching (`wasm_stack_switching`),
//! Cranelift JIT (`kw_host_jit_*`), `kwblk`, `kwvsock`, `kwtty`, and a
//! `grapheme_runtime::PolicyGuard`-enforced 9P2000.L host mount server.
//!
//! Zero JavaScript. Zero Node.js. Zero V8.

mod block;
mod distro;
mod kernel;
mod net;
mod p9;
mod scheduler;
mod tty;
mod vsock;

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use grapheme_runtime::PolicyGuard;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::block::BlockDisk;
use crate::distro::{ensure_distro, ensure_kernel_wasm, release_cache_dir};
use crate::kernel::VmHandle;
use crate::net::NetPolicy;
use crate::p9::P9Export;
use crate::tty::ExecRequest;

const USAGE: &str = "\
Usage: grapheme unkernel [project_dir] [command] [options]

Pure-Rust Wasmtime 48 host (WebAssembly Stack Switching, zero JS / zero Node.js).

Commands:
  shell                      Boot interactive Linux shell on this terminal (default)
  exec <cmd> [args...]       Run a command inside the policy-governed Linux VM
  status                     Show Wasmtime runtime info, active grants, and VM config
  daemon [--bind HOST:PORT]  Start a policy-gated loopback JSON-RPC HTTP server
  init <dir> [--template ID] Scaffold a project (templates: alpine, web-linux)

Options:
  --distro NAME|none|FILE    alpine (default), debian, none (base busybox), or image path
  --mem MiB                  Guest memory in MiB (default: config.memory_mib or 512)
  --user NAME                Guest user (default: config.user or distro default)
  --mount HOST:GUEST[:ro|rw] Mount a host directory (must match fs.read/fs.write grants)
  --data FILE                Attach persistent ext4 data disk
  --kernel FILE              Explicit path to unkernel.wasm
  --no-net                   Disable guest network even if http:/tcp: grants exist
  --no-jit                   Disable kwemu Cranelift Wasm JIT (interpreter only)
  --run \"shell command\"      Run a shell command non-interactively and exit
  --cwd GUESTDIR             Working directory inside the guest
  --timeout MS               Command timeout in ms (default: 30000)
  --bind HOST:PORT           Daemon listen address (default: 127.0.0.1:4199)
  --verbose                  Stream Linux boot console messages to stderr
  --help, -h                 Show this help
";

#[derive(Debug, Clone, Deserialize)]
struct MountContext {
    #[serde(default)]
    capability_dir: Option<PathBuf>,
    #[serde(default)]
    project_root: Option<PathBuf>,
    #[serde(default)]
    config: Map<String, Value>,
    #[serde(default)]
    grants: Vec<String>,
}

impl MountContext {
    fn from_env() -> Result<Self, String> {
        let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let raw = match env::var("GRAPHEME_MOUNT_CONTEXT") {
            Ok(v) if !v.trim().is_empty() => v,
            _ => {
                let exe_cap_dir = env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().and_then(|b| b.parent()).map(Path::to_path_buf));
                return Ok(Self {
                    capability_dir: exe_cap_dir,
                    project_root: Some(cwd),
                    config: Map::new(),
                    grants: Vec::new(),
                });
            }
        };
        let mut ctx: MountContext =
            serde_json::from_str(&raw).map_err(|e| format!("parse GRAPHEME_MOUNT_CONTEXT: {e}"))?;
        if ctx.project_root.is_none() {
            ctx.project_root = Some(cwd);
        }
        Ok(ctx)
    }

    fn project_root(&self) -> PathBuf {
        self.project_root
            .clone()
            .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Shell,
    Exec,
    Status,
    Daemon,
    Rpc,
}

struct CliOpts {
    mode: Mode,
    distro: Option<String>,
    memory_mib: Option<u32>,
    user: Option<String>,
    data_disk: Option<String>,
    kernel_path: Option<PathBuf>,
    no_net: bool,
    jit: Option<bool>,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
    bind: String,
    mounts: Vec<String>,
    exec_cmd: Option<String>,
    exec_args: Vec<String>,
    verbose: bool,
    help: bool,
}

impl Default for CliOpts {
    fn default() -> Self {
        Self {
            mode: Mode::Shell,
            distro: None,
            memory_mib: None,
            user: None,
            data_disk: None,
            kernel_path: None,
            no_net: false,
            jit: None,
            cwd: None,
            timeout_ms: None,
            bind: "127.0.0.1:4199".to_string(),
            mounts: Vec::new(),
            exec_cmd: None,
            exec_args: Vec::new(),
            verbose: false,
            help: false,
        }
    }
}

fn parse_cli_args(args: &[String]) -> Result<CliOpts, String> {
    let mut opts = CliOpts::default();
    let mut i = 0;

    if let Some(first) = args.first() {
        match first.as_str() {
            "--rpc" => {
                opts.mode = Mode::Rpc;
                return Ok(opts);
            }
            "shell" => {
                opts.mode = Mode::Shell;
                i = 1;
            }
            "status" => {
                opts.mode = Mode::Status;
                i = 1;
            }
            "daemon" => {
                opts.mode = Mode::Daemon;
                i = 1;
            }
            "exec" => {
                opts.mode = Mode::Exec;
                i = 1;
                while i < args.len() && args[i].starts_with('-') {
                    if args[i] == "--" {
                        i += 1;
                        break;
                    }
                    i = consume_flag(args, i, &mut opts)?;
                }
                if i < args.len() {
                    opts.exec_cmd = Some(args[i].clone());
                    opts.exec_args = args[i + 1..].to_vec();
                }
                return Ok(opts);
            }
            _ => {}
        }
    }

    let mut run_shell: Option<String> = None;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            if opts.exec_cmd.is_none() && i + 1 < args.len() {
                opts.mode = Mode::Exec;
                opts.exec_cmd = Some(args[i + 1].clone());
                opts.exec_args = args[i + 2..].to_vec();
            }
            break;
        }
        if arg == "--run" {
            let val = args
                .get(i + 1)
                .ok_or_else(|| "--run requires a value".to_string())?;
            run_shell = Some(val.clone());
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i = consume_flag(args, i, &mut opts)?;
        } else {
            return Err(format!(
                "unexpected argument '{arg}' (run with --help for usage)"
            ));
        }
    }

    if let Some(script) = run_shell {
        opts.mode = Mode::Exec;
        opts.exec_cmd = Some("sh".to_string());
        opts.exec_args = vec!["-c".to_string(), script];
    }

    Ok(opts)
}

fn consume_flag(args: &[String], i: usize, opts: &mut CliOpts) -> Result<usize, String> {
    let flag = args[i].as_str();
    let need = || -> Result<&str, String> {
        args.get(i + 1)
            .map(String::as_str)
            .ok_or_else(|| format!("{flag} requires a value"))
    };
    match flag {
        "--help" | "-h" => {
            opts.help = true;
            Ok(i + 1)
        }
        "--distro" => {
            opts.distro = Some(need()?.to_string());
            Ok(i + 2)
        }
        "--mem" | "--memory" => {
            opts.memory_mib = Some(
                need()?
                    .parse::<u32>()
                    .map_err(|_| format!("invalid {flag} value"))?,
            );
            Ok(i + 2)
        }
        "--cpus" => {
            // Accepted for CLI parity; pure-Rust WasmFX host currently runs UP (1 vCPU).
            let _ = need()?;
            Ok(i + 2)
        }
        "--user" => {
            opts.user = Some(need()?.to_string());
            Ok(i + 2)
        }
        "--data" => {
            opts.data_disk = Some(need()?.to_string());
            Ok(i + 2)
        }
        "--kernel" => {
            opts.kernel_path = Some(PathBuf::from(need()?));
            Ok(i + 2)
        }
        "--mount" => {
            opts.mounts.push(need()?.to_string());
            Ok(i + 2)
        }
        "--no-net" => {
            opts.no_net = true;
            Ok(i + 1)
        }
        "--wasi" => Ok(i + 1),
        "--no-jit" => {
            opts.jit = Some(false);
            Ok(i + 1)
        }
        "--cwd" => {
            opts.cwd = Some(need()?.to_string());
            Ok(i + 2)
        }
        "--timeout" => {
            opts.timeout_ms = Some(
                need()?
                    .parse::<u64>()
                    .map_err(|_| "invalid --timeout value".to_string())?,
            );
            Ok(i + 2)
        }
        "--bind" | "-b" => {
            opts.bind = need()?.to_string();
            Ok(i + 2)
        }
        "--verbose" | "-v" => {
            opts.verbose = true;
            Ok(i + 1)
        }
        other => Err(format!(
            "unknown flag '{other}' (run with --help for usage)"
        )),
    }
}

#[derive(Debug, Clone, Serialize)]
struct BootMeta {
    booted: bool,
    engine: String,
    distro: String,
    memory_mib: u32,
    cpus: u32,
    jit: bool,
    net_enabled: bool,
    mounts: Vec<String>,
    boot_ms: u128,
}

struct ManagedVm {
    ctx: MountContext,
    policy: Arc<PolicyGuard>,
    opts: CliOpts,
    vm: Option<VmHandle>,
    boot_meta: Option<BootMeta>,
}

impl ManagedVm {
    fn new(ctx: MountContext, opts: CliOpts) -> Self {
        let root = ctx.project_root();
        let policy = Arc::new(PolicyGuard::from_grants(&root, &ctx.grants));
        Self {
            ctx,
            policy,
            opts,
            vm: None,
            boot_meta: None,
        }
    }

    fn ensure_booted(&mut self, overrides: &Map<String, Value>) -> Result<&VmHandle, String> {
        if self.vm.is_some() {
            return Ok(self.vm.as_ref().unwrap());
        }

        let started = Instant::now();
        let project_root = self.ctx.project_root();

        let distro_name = overrides
            .get("distro")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| self.opts.distro.clone())
            .or_else(|| {
                self.ctx
                    .config
                    .get("distro")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "alpine".to_string());

        let memory_mib = overrides
            .get("memory_mib")
            .or_else(|| overrides.get("memoryMiB"))
            .and_then(Value::as_u64)
            .map(|n| n.clamp(64, 2048) as u32)
            .or(self.opts.memory_mib.map(|n| n.clamp(64, 2048)))
            .or_else(|| {
                self.ctx
                    .config
                    .get("memory_mib")
                    .and_then(Value::as_u64)
                    .map(|n| n.clamp(64, 2048) as u32)
            })
            .unwrap_or(512);

        let jit = overrides
            .get("jit")
            .and_then(Value::as_bool)
            .or(self.opts.jit)
            .or_else(|| self.ctx.config.get("jit").and_then(Value::as_bool))
            .unwrap_or(true);

        // Enforce policy mounts BEFORE booting (fail-closed!).
        let exports = resolve_policy_exports(
            &project_root,
            &self.ctx.config,
            &self.ctx.grants,
            &self.policy,
            &self.opts.mounts,
        )?;

        let wasm_path = ensure_kernel_wasm(
            self.ctx.capability_dir.as_deref(),
            self.opts.kernel_path.as_deref(),
        )?;
        let wasm_bytes =
            fs::read(&wasm_path).map_err(|e| format!("read '{}': {e}", wasm_path.display()))?;

        let mut disks = Vec::new();
        if !distro_name.is_empty() && distro_name != "none" {
            let is_builtin_distro = distro_name == "alpine" || distro_name == "debian";
            if !is_builtin_distro {
                let candidate = resolve_within(&project_root, &distro_name);
                self.policy.check_fs_read(&candidate).map_err(|_| {
                    format!(
                        "policy refused custom distro image '{}': add \"fs.read:{}\" under [capabilities.unkernel].allow",
                        distro_name, distro_name
                    )
                })?;
            }
            let distro_path = ensure_distro(&distro_name, &project_root)?;
            disks.push(BlockDisk::open(&distro_path, true)?);
        }

        let data_disk = self.opts.data_disk.clone().or_else(|| {
            self.ctx
                .config
                .get("data_disk")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        if let Some(disk_rel) = data_disk {
            let disk_abs = resolve_within(&project_root, &disk_rel);
            self.policy.check_fs_write(&disk_abs).map_err(|_| {
                format!(
                    "policy refused writable data disk '{}': add \"fs.write:{}\" under [capabilities.unkernel].allow",
                    disk_rel, disk_rel
                )
            })?;
            disks.push(BlockDisk::open(&disk_abs, false)?);
        }

        let no_net = overrides.get("net").and_then(Value::as_bool) == Some(false)
            || self.opts.no_net
            || self.ctx.config.get("net").and_then(Value::as_bool) == Some(false);
        let net_policy = NetPolicy::from_grants(&self.ctx.grants, no_net);
        let net_enabled = net_policy.is_guest_net_enabled();

        let verbose = self.opts.verbose;
        let on_stdout: Arc<dyn Fn(&[u8]) + Send + Sync> = Arc::new(move |chunk: &[u8]| {
            if verbose {
                let _ = std::io::stderr().write_all(chunk);
                let _ = std::io::stderr().flush();
            }
        });

        let handle = VmHandle::spawn(
            wasm_bytes, memory_mib, None, jit, disks, net_policy, on_stdout,
        )?;
        handle.wait_ready(Duration::from_secs(60))?;

        if !exports.is_empty() {
            handle.mount_9p(exports.clone(), Arc::clone(&self.policy))?;
        }

        let mounted_paths: Vec<String> = exports.iter().map(|e| e.guest_path.clone()).collect();
        self.boot_meta = Some(BootMeta {
            booted: true,
            engine: "wasmtime-rust-stack-switching".to_string(),
            distro: if distro_name.is_empty() {
                "none".to_string()
            } else {
                distro_name
            },
            memory_mib,
            cpus: 1,
            jit,
            net_enabled,
            mounts: mounted_paths,
            boot_ms: started.elapsed().as_millis(),
        });
        self.vm = Some(handle);
        Ok(self.vm.as_ref().unwrap())
    }

    fn default_user(&self) -> Option<String> {
        self.opts.user.clone().or_else(|| {
            self.ctx
                .config
                .get("user")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
    }

    fn exec_op(&mut self, args: &Map<String, Value>) -> Result<Value, String> {
        let cmd = args
            .get("cmd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "unkernel.exec requires non-empty 'cmd'".to_string())?
            .to_string();

        let argv: Vec<String> = args
            .get("args")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let cwd = args
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| self.opts.cwd.clone());

        let mut env_map = BTreeMap::new();
        if let Some(obj) = args.get("env").and_then(Value::as_object) {
            for (k, v) in obj {
                let val = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                env_map.insert(k.clone(), val);
            }
        }

        let input = args.get("input").and_then(|v| {
            if v.is_null() {
                None
            } else if let Some(s) = v.as_str() {
                Some(s.as_bytes().to_vec())
            } else {
                Some(v.to_string().into_bytes())
            }
        });

        let user = args
            .get("user")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| self.default_user());

        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .or(self.opts.timeout_ms)
            .unwrap_or(30_000);

        let vm = self.ensure_booted(&Map::new())?;
        let out = vm.exec(&ExecRequest {
            cmd,
            args: argv,
            cwd,
            env: env_map,
            input,
            user,
            timeout_ms,
        })?;

        Ok(json!({
            "ok": out.exit_code == 0,
            "exit_code": out.exit_code,
            "signal": out.signal,
            "stdout": String::from_utf8_lossy(&out.stdout),
            "stderr": String::from_utf8_lossy(&out.stderr),
            "duration_ms": out.duration_ms as u64,
        }))
    }

    fn read_file_op(&mut self, args: &Map<String, Value>) -> Result<Value, String> {
        let guest_path = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "unkernel.read_file requires 'path'".to_string())?
            .to_string();
        let user = args
            .get("user")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| self.default_user());
        let vm = self.ensure_booted(&Map::new())?;
        let out = vm.exec(&ExecRequest {
            cmd: "cat".to_string(),
            args: vec!["--".to_string(), guest_path.clone()],
            cwd: None,
            env: BTreeMap::new(),
            input: None,
            user,
            timeout_ms: 30_000,
        })?;
        if out.exit_code != 0 {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "read_file '{}' failed (exit {}): {}",
                guest_path,
                out.exit_code,
                stderr.trim()
            ));
        }
        let content = String::from_utf8_lossy(&out.stdout).into_owned();
        let bytes = out.stdout.len();
        Ok(json!({
            "path": guest_path,
            "bytes": bytes,
            "content": content,
        }))
    }

    fn write_file_op(&mut self, args: &Map<String, Value>) -> Result<Value, String> {
        let guest_path = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "unkernel.write_file requires 'path'".to_string())?
            .to_string();
        let content = match args.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        let bytes = content.len();
        let user = args
            .get("user")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| self.default_user());
        let vm = self.ensure_booted(&Map::new())?;
        let out = vm.exec(&ExecRequest {
            cmd: "sh".to_string(),
            args: vec![
                "-c".to_string(),
                "cat > \"$1\"".to_string(),
                "_".to_string(),
                guest_path.clone(),
            ],
            cwd: None,
            env: BTreeMap::new(),
            input: Some(content.into_bytes()),
            user,
            timeout_ms: 30_000,
        })?;
        if out.exit_code != 0 {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "write_file '{}' failed (exit {}): {}",
                guest_path,
                out.exit_code,
                stderr.trim()
            ));
        }
        Ok(json!({
            "ok": true,
            "path": guest_path,
            "bytes": bytes,
        }))
    }

    fn status_op(&self) -> Value {
        let vm_val = match &self.boot_meta {
            Some(meta) => serde_json::to_value(meta).unwrap_or(json!({ "booted": true })),
            None => json!({ "booted": false }),
        };
        let telemetry = self
            .vm
            .as_ref()
            .map(|vm| serde_json::to_value(vm.telemetry_snapshot()).unwrap_or(Value::Null))
            .unwrap_or(Value::Null);
        json!({
            "engine": "wasmtime-rust-stack-switching",
            "wasmtime": "48.0",
            "js_runtime": null,
            "support": {
                "ok": true,
                "stack_switching": true,
                "cranelift_jit": true,
                "kwnet_policy_proxy": true,
                "problems": []
            },
            "cache_dir": release_cache_dir(),
            "project_root": self.ctx.project_root(),
            "grants": self.ctx.grants,
            "config": self.ctx.config,
            "vm": vm_val,
            "telemetry": telemetry,
        })
    }

    fn stop_op(&mut self) -> Value {
        if let Some(mut handle) = self.vm.take() {
            handle.stop();
        }
        self.boot_meta = None;
        json!({ "ok": true, "stopped": true })
    }

    fn dispatch(&mut self, op: &str, args: &Map<String, Value>) -> Result<Value, String> {
        match op {
            "boot" => {
                self.ensure_booted(args)?;
                Ok(serde_json::to_value(self.boot_meta.as_ref().unwrap())
                    .unwrap_or(json!({ "booted": true })))
            }
            "exec" => self.exec_op(args),
            "read_file" => self.read_file_op(args),
            "write_file" => self.write_file_op(args),
            "status" => Ok(self.status_op()),
            "stop" => Ok(self.stop_op()),
            other => Err(format!("unknown unkernel capability op 'unkernel.{other}'")),
        }
    }
}

impl Drop for ManagedVm {
    fn drop(&mut self) {
        if let Some(mut handle) = self.vm.take() {
            handle.stop();
        }
    }
}

fn resolve_within(project_root: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        project_root.join(p)
    }
}

fn default_guest_mount_path(project_root: &Path, dir: &Path) -> String {
    if let Ok(rel) = dir.strip_prefix(project_root) {
        let s = rel.to_string_lossy().replace('\\', "/");
        if s.is_empty() || s == "." || s == "workspace" {
            return "/workspace".to_string();
        }
        if s.starts_with("workspace/") {
            return format!("/{s}");
        }
        return format!("/workspace/{s}");
    }
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("host");
    format!("/mnt/{name}")
}

fn resolve_policy_exports(
    project_root: &Path,
    config: &Map<String, Value>,
    grants: &[String],
    policy: &PolicyGuard,
    cli_mounts: &[String],
) -> Result<Vec<P9Export>, String> {
    let mut exports: Vec<P9Export> = Vec::new();
    let mut seen_guest = HashSet::new();
    let mut idx = 0usize;

    // 1. Explicit `[capabilities.unkernel.config].mounts`
    if let Some(cfg_mounts) = config.get("mounts").and_then(Value::as_object) {
        for (guest_path, spec) in cfg_mounts {
            let (host_rel, read_only) = match spec {
                Value::String(s) => (s.as_str(), true),
                Value::Object(obj) => {
                    let Some(h) = obj.get("host").and_then(Value::as_str) else {
                        continue;
                    };
                    let ro = obj
                        .get("read_only")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    (h, ro)
                }
                _ => continue,
            };
            let host_abs = resolve_within(project_root, host_rel);
            let allowed = if read_only {
                policy.check_fs_read(&host_abs).is_ok()
            } else {
                policy.check_fs_write(&host_abs).is_ok()
            };
            if !allowed {
                return Err(format!(
                    "policy refused mount '{host_rel}' -> '{guest_path}' ({}): add \"{}:{host_rel}\" under [capabilities.unkernel].allow",
                    if read_only { "read-only" } else { "read-write" },
                    if read_only { "fs.read" } else { "fs.write" }
                ));
            }
            if host_abs.is_dir() && seen_guest.insert(guest_path.clone()) {
                idx += 1;
                exports.push(P9Export {
                    name: format!("m{idx}"),
                    guest_path: guest_path.clone(),
                    host_root: host_abs,
                    read_only,
                });
            }
        }
    }

    // 2. CLI `--mount HOSTDIR:GUESTPATH[:ro|:rw]` (parsed from right to support Windows drive paths)
    for raw in cli_mounts {
        let Some((host_str, guest_path, read_only)) = parse_mount_spec(raw) else {
            return Err(format!(
                "invalid --mount '{raw}' (expected HOSTDIR:GUESTPATH[:ro|:rw])"
            ));
        };
        let host_abs = resolve_within(project_root, host_str);
        let allowed = if read_only {
            policy.check_fs_read(&host_abs).is_ok()
        } else {
            policy.check_fs_write(&host_abs).is_ok()
        };
        if !allowed {
            return Err(format!(
                "policy refused CLI mount '{}' -> '{guest_path}' ({}): not covered by fs.{} grants",
                host_str,
                if read_only { "ro" } else { "rw" },
                if read_only { "read" } else { "write" }
            ));
        }
        if !host_abs.is_dir() {
            return Err(format!(
                "mount host path does not exist: {}",
                host_abs.display()
            ));
        }
        if seen_guest.insert(guest_path.clone()) {
            idx += 1;
            exports.push(P9Export {
                name: format!("m{idx}"),
                guest_path,
                host_root: host_abs,
                read_only,
            });
        }
    }

    // 3. Auto-mount granted roots under `/workspace` when no explicit mounts were configured.
    if exports.is_empty() {
        let mut seen_host = HashSet::new();
        let mut write_dirs = Vec::new();
        let mut read_dirs = Vec::new();
        for g in grants {
            let trimmed = g.trim();
            if trimmed == "fs.write" || trimmed == "io.write" {
                write_dirs.push(project_root.to_path_buf());
            } else if let Some(rel) = trimmed
                .strip_prefix("fs.write:")
                .or_else(|| trimmed.strip_prefix("io.write:"))
            {
                if !rel.trim().is_empty() {
                    write_dirs.push(resolve_within(project_root, rel.trim()));
                }
            } else if trimmed == "fs.read" || trimmed == "io.read" {
                read_dirs.push(project_root.to_path_buf());
            } else if let Some(rel) = trimmed
                .strip_prefix("fs.read:")
                .or_else(|| trimmed.strip_prefix("io.read:"))
            {
                if !rel.trim().is_empty() {
                    read_dirs.push(resolve_within(project_root, rel.trim()));
                }
            }
        }
        for dir in write_dirs {
            if !dir.is_dir() || !seen_host.insert(dir.clone()) {
                continue;
            }
            let guest_path = default_guest_mount_path(project_root, &dir);
            if seen_guest.insert(guest_path.clone()) {
                idx += 1;
                exports.push(P9Export {
                    name: format!("m{idx}"),
                    guest_path,
                    host_root: dir,
                    read_only: false,
                });
            }
        }
        for dir in read_dirs {
            if !dir.is_dir() || !seen_host.insert(dir.clone()) {
                continue;
            }
            let guest_path = default_guest_mount_path(project_root, &dir);
            if seen_guest.insert(guest_path.clone()) {
                idx += 1;
                exports.push(P9Export {
                    name: format!("m{idx}"),
                    guest_path,
                    host_root: dir,
                    read_only: true,
                });
            }
        }
    }

    Ok(exports)
}

fn run_rpc_mode(manager: &mut ManagedVm) -> Result<(), String> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| format!("read rpc stdin: {e}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let resp = json!({ "id": 0, "ok": false, "data": null, "error": format!("invalid JSON: {e}") });
                writeln!(stdout, "{resp}").map_err(|e| format!("write rpc stdout: {e}"))?;
                let _ = stdout.flush();
                continue;
            }
        };
        let id = parsed.get("id").cloned().unwrap_or(json!(0));
        let op = parsed.get("op").and_then(Value::as_str).unwrap_or("");
        let empty = Map::new();
        let args = parsed
            .get("args")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let resp = match manager.dispatch(op, args) {
            Ok(data) => json!({ "id": id, "ok": true, "data": data, "error": null }),
            Err(err) => json!({ "id": id, "ok": false, "data": null, "error": err }),
        };
        writeln!(stdout, "{resp}").map_err(|e| format!("write rpc stdout: {e}"))?;
        let _ = stdout.flush();
    }
    let _ = manager.stop_op();
    Ok(())
}

fn parse_mount_spec(raw: &str) -> Option<(&str, String, bool)> {
    let (rest, read_only) = if let Some(prefix) = raw.strip_suffix(":ro") {
        (prefix, true)
    } else if let Some(prefix) = raw.strip_suffix(":rw") {
        (prefix, false)
    } else if let Some(prefix) = raw.strip_suffix(":RO") {
        (prefix, true)
    } else if let Some(prefix) = raw.strip_suffix(":RW") {
        (prefix, false)
    } else {
        (raw, true)
    };
    let (host, guest) = rest.rsplit_once(':')?;
    if host.is_empty() || guest.is_empty() {
        return None;
    }
    Some((host, guest.to_string(), read_only))
}

fn generate_daemon_token() -> String {
    if let Ok(explicit) = env::var("GRAPHEME_UNKERNEL_TOKEN")
        && !explicit.trim().is_empty()
    {
        return explicit.trim().to_string();
    }
    let mut bytes = [0u8; 32];
    #[cfg(unix)]
    if let Ok(mut f) = fs::File::open("/dev/urandom")
        && f.read_exact(&mut bytes).is_ok()
    {
        return hex::encode(bytes);
    }
    // Fallback entropy mixing on non-Unix
    let mut x = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15)
        ^ (std::process::id() as u64).rotate_left(23);
    for chunk in bytes.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        chunk.copy_from_slice(&x.to_le_bytes());
    }
    hex::encode(bytes)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    origin: Option<String>,
    content_type: Option<String>,
    authorization: Option<String>,
    body: Vec<u8>,
}

fn run_daemon_mode(manager: &mut ManagedVm) -> Result<(), String> {
    let bind = manager.opts.bind.clone();
    let net_policy = NetPolicy::from_grants(&manager.ctx.grants, false);
    net_policy.check_listen_grant(&bind)?;

    let token = generate_daemon_token();
    let expected_auth = format!("Bearer {token}");

    let listener =
        TcpListener::bind(&bind).map_err(|e| format!("daemon bind '{bind}' failed: {e}"))?;
    let actual_addr = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| bind.clone());
    eprintln!("[grapheme-unkernel] daemon listening on http://{actual_addr}");
    eprintln!("[grapheme-unkernel] daemon token: {token}");

    for stream_res in listener.incoming() {
        let Ok(mut stream) = stream_res else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        let Some(req) = read_http_request(&mut stream, Duration::from_secs(10)) else {
            continue;
        };

        // Block browser cross-origin CSRF attempts unconditionally.
        if req.origin.is_some() {
            write_http_json(
                &mut stream,
                "403 Forbidden",
                &json!({ "ok": false, "error": "cross-origin browser requests are forbidden" }),
            );
            continue;
        }

        let (status, resp_json) = if req.method == "GET" && req.path == "/health" {
            (
                "200 OK",
                json!({ "ok": true, "status": manager.status_op() }),
            )
        } else if req.method == "POST" && req.path == "/rpc" {
            let auth_ok = req
                .authorization
                .as_deref()
                .is_some_and(|h| constant_time_eq(h.as_bytes(), expected_auth.as_bytes()));
            let ct_ok = req
                .content_type
                .as_deref()
                .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/json"));
            if !auth_ok {
                (
                    "401 Unauthorized",
                    json!({ "ok": false, "error": "missing or invalid Authorization: Bearer token" }),
                )
            } else if !ct_ok {
                (
                    "415 Unsupported Media Type",
                    json!({ "ok": false, "error": "Content-Type must be application/json" }),
                )
            } else {
                match serde_json::from_slice::<Value>(&req.body) {
                    Ok(parsed) => {
                        let id = parsed.get("id").cloned().unwrap_or(json!(0));
                        let op = parsed.get("op").and_then(Value::as_str).unwrap_or("");
                        let empty = Map::new();
                        let args = parsed
                            .get("args")
                            .and_then(Value::as_object)
                            .unwrap_or(&empty);
                        match manager.dispatch(op, args) {
                            Ok(data) => (
                                "200 OK",
                                json!({ "id": id, "ok": true, "data": data, "error": null }),
                            ),
                            Err(err) => (
                                "200 OK",
                                json!({ "id": id, "ok": false, "data": null, "error": err }),
                            ),
                        }
                    }
                    Err(e) => (
                        "400 Bad Request",
                        json!({ "ok": false, "error": format!("invalid JSON: {e}") }),
                    ),
                }
            }
        } else {
            (
                "404 Not Found",
                json!({ "ok": false, "error": "not found" }),
            )
        };

        write_http_json(&mut stream, status, &resp_json);
    }
    Ok(())
}

fn write_http_json(stream: &mut std::net::TcpStream, status: &str, body: &Value) {
    let payload = body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn read_http_request(
    stream: &mut std::net::TcpStream,
    max_total: Duration,
) -> Option<ParsedHttpRequest> {
    let deadline = Instant::now() + max_total;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let rem = deadline.checked_duration_since(Instant::now())?;
        let _ = stream.set_read_timeout(Some(rem));
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    };
    let head = std::str::from_utf8(&buf[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut content_len = 0usize;
    let mut origin = None;
    let mut content_type = None;
    let mut authorization = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("content-length") {
                content_len = val.parse().unwrap_or(0);
            } else if key.eq_ignore_ascii_case("origin") {
                origin = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("content-type") {
                content_type = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("authorization") {
                authorization = Some(val.to_string());
            }
        }
    }
    if content_len > 4 * 1024 * 1024 {
        return None;
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_len {
        let rem = deadline.checked_duration_since(Instant::now())?;
        let _ = stream.set_read_timeout(Some(rem));
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_len);
    Some(ParsedHttpRequest {
        method,
        path,
        origin,
        content_type,
        authorization,
        body,
    })
}

fn read_piped_stdin_if_any() -> Option<Vec<u8>> {
    #[cfg(unix)]
    {
        const MAX_PIPED_STDIN: usize = 4 * 1024 * 1024;
        unsafe {
            if libc::isatty(libc::STDIN_FILENO) == 1 {
                return None;
            }
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(libc::STDIN_FILENO, &mut st) != 0 {
                return None;
            }
            let ftype = st.st_mode & libc::S_IFMT;
            if ftype == libc::S_IFREG {
                let mut buf = Vec::new();
                let mut limited = std::io::stdin().take(MAX_PIPED_STDIN as u64);
                return if limited.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                    Some(buf)
                } else {
                    None
                };
            }
            // For pipes/sockets/char devices, only read when data is actually ready
            // so automation harnesses (CI, Python subprocess, etc.) that inherit an
            // open idle stdin pipe never deadlock before booting the VM.
            let mut buf = Vec::new();
            let mut tmp = [0u8; 8192];
            let mut first = true;
            while buf.len() < MAX_PIPED_STDIN {
                let mut pfd = libc::pollfd {
                    fd: libc::STDIN_FILENO,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let wait_ms = if first { 10 } else { 25 };
                let ready = libc::poll(&mut pfd, 1, wait_ms);
                if ready <= 0 {
                    break;
                }
                if (pfd.revents & libc::POLLIN) != 0 {
                    let want = tmp.len().min(MAX_PIPED_STDIN - buf.len());
                    let n = libc::read(libc::STDIN_FILENO, tmp.as_mut_ptr().cast(), want);
                    if n <= 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n as usize]);
                    first = false;
                } else {
                    // POLLHUP / POLLERR / POLLNVAL with no data ready.
                    break;
                }
            }
            return if buf.is_empty() { None } else { Some(buf) };
        }
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn main() {
    match run_main() {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            eprintln!("grapheme unkernel: {err}");
            std::process::exit(1);
        }
    }
}

fn run_main() -> Result<i32, String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let opts = parse_cli_args(&args)?;
    if opts.help {
        print!("{USAGE}");
        return Ok(0);
    }

    let ctx = MountContext::from_env()?;
    let mode = match opts.mode {
        Mode::Rpc => Mode::Rpc,
        Mode::Status => Mode::Status,
        Mode::Daemon => Mode::Daemon,
        Mode::Exec => Mode::Exec,
        Mode::Shell => Mode::Shell,
    };
    let mut manager = ManagedVm::new(ctx, opts);

    match mode {
        Mode::Rpc => {
            run_rpc_mode(&mut manager)?;
            Ok(0)
        }
        Mode::Status => {
            let info = manager.status_op();
            println!(
                "{}",
                serde_json::to_string_pretty(&info).unwrap_or_else(|_| info.to_string())
            );
            Ok(0)
        }
        Mode::Daemon => {
            run_daemon_mode(&mut manager)?;
            Ok(0)
        }
        Mode::Exec => {
            let cmd = manager.opts.exec_cmd.clone().ok_or_else(|| {
                "exec requires a command (e.g. `grapheme unkernel exec uname -a`)".to_string()
            })?;
            let argv = manager.opts.exec_args.clone();
            let cwd = manager.opts.cwd.clone();
            let user = manager.default_user();
            let timeout_ms = manager.opts.timeout_ms.unwrap_or(30_000);
            let piped_input = read_piped_stdin_if_any();
            let vm = manager.ensure_booted(&Map::new())?;
            let out = vm.exec(&ExecRequest {
                cmd,
                args: argv,
                cwd,
                env: BTreeMap::new(),
                input: piped_input,
                user,
                timeout_ms,
            })?;
            let _ = std::io::stdout().write_all(&out.stdout);
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().write_all(&out.stderr);
            let _ = std::io::stderr().flush();
            let code = out.exit_code;
            let _ = manager.stop_op();
            Ok(code)
        }
        Mode::Shell => {
            let cwd = manager.opts.cwd.clone();
            let user = manager.default_user();
            let vm = manager.ensure_booted(&Map::new())?;
            let code = vm.run_pty(cwd.as_deref(), user.as_deref())?;
            let _ = manager.stop_op();
            Ok(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn scheduler_wat_compiles_with_wasmtime_stack_switching() {
        let mut cfg = wasmtime::Config::new();
        cfg.wasm_function_references(true);
        cfg.wasm_exceptions(true);
        cfg.wasm_stack_switching(true);
        let engine = wasmtime::Engine::new(&cfg).expect("create engine");
        let wasm = scheduler::compile_scheduler_wasm().expect("parse scheduler WAT");
        wasmtime::Module::new(&engine, &wasm).expect("compile scheduler.wasm");
    }

    #[test]
    fn policy_exports_and_dangling_symlinks_fail_closed() {
        let tmp = env::temp_dir().join(format!("grapheme-unkernel-test-{}", std::process::id()));
        let ws = tmp.join("workspace");
        let secret = tmp.join("secret");
        let _ = fs::create_dir_all(&ws);
        let _ = fs::create_dir_all(&secret);

        let grants = vec!["fs.read:./workspace".to_string()];
        let policy = PolicyGuard::from_grants(&tmp, &grants);

        let ok = resolve_policy_exports(
            &tmp,
            &Map::new(),
            &grants,
            &policy,
            &["./workspace:/work:ro".to_string()],
        );
        assert!(ok.is_ok(), "granted read-only mount should succeed: {ok:?}");
        assert_eq!(ok.unwrap().len(), 1);

        let denied_rw = resolve_policy_exports(
            &tmp,
            &Map::new(),
            &grants,
            &policy,
            &["./workspace:/work:rw".to_string()],
        );
        assert!(denied_rw.is_err(), "ungranted rw mount must be refused");

        let denied_secret = resolve_policy_exports(
            &tmp,
            &Map::new(),
            &grants,
            &policy,
            &["./secret:/secret:ro".to_string()],
        );
        assert!(
            denied_secret.is_err(),
            "ungranted directory must be refused"
        );

        // Regression test for dangling-symlink escape in PolicyGuard::check_fs_write!
        #[cfg(unix)]
        {
            let wr_grants = vec!["fs.write:./workspace".to_string()];
            let wr_policy = PolicyGuard::from_grants(&tmp, &wr_grants);
            let outside_nonexistent = secret.join("pwned.txt");
            let dangling = ws.join("escape_link");
            let _ = fs::remove_file(&dangling);
            std::os::unix::fs::symlink(&outside_nonexistent, &dangling).unwrap();
            assert!(
                wr_policy.check_fs_write(&dangling).is_err(),
                "dangling symlink pointing outside workspace MUST be refused by PolicyGuard"
            );
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn net_policy_blocks_ssrf_cgnat_malformed_ports_and_dns_rebinding() {
        let empty = NetPolicy::from_grants(&[], false);
        assert!(!empty.is_guest_net_enabled());
        assert!(empty.check_listen_grant("127.0.0.1:4199").is_err());

        // Malformed tcp: port MUST fail closed (dropped), never become wildcard!
        let malformed = NetPolicy::from_grants(
            &[
                "tcp:127.0.0.1:notaport".to_string(),
                "tcp:127.0.0.1:99999".to_string(),
            ],
            false,
        );
        assert!(!malformed.is_guest_net_enabled());

        let grants = vec![
            "http:*.alpinelinux.org".to_string(),
            "http:example.com".to_string(),
            "tcp:127.0.0.1:18080".to_string(),
            "net.listen:127.0.0.1:4199".to_string(),
        ];
        let pol = NetPolicy::from_grants(&grants, false);
        assert!(pol.is_guest_net_enabled());
        assert!(pol.is_dns_allowed("dl-cdn.alpinelinux.org"));
        assert!(pol.is_dns_allowed("example.com"));
        assert!(!pol.is_dns_allowed("evil.org"));

        assert!(pol.allows_http_host("dl-cdn.alpinelinux.org", 443));
        assert!(pol.allows_http_host("example.com", 80));
        assert!(!pol.allows_http_host("example.com", 22));
        assert!(!pol.allows_http_host("evil.org", 443));
        // Raw IPv4 in Host/SNI is rejected for http: grants.
        assert!(!pol.allows_http_host("93.184.216.34", 80));

        // Raw arbitrary public IP without DNS resolution MUST NOT enter http sniff (SSRF defense).
        assert!(!pol.needs_http_sniff(Ipv4Addr::new(93, 184, 216, 34), None, 443));
        let mut resolved = HashSet::new();
        resolved.insert("example.com".to_string());
        assert!(pol.needs_http_sniff(Ipv4Addr::new(93, 184, 216, 34), Some(&resolved), 443));
        // Non-global IPs (CGNAT 100.64/10, 0.0.0.1, IMDS 169.254.169.254) MUST be blocked!
        assert!(net::is_non_global_ipv4(Ipv4Addr::new(100, 100, 100, 200)));
        assert!(net::is_non_global_ipv4(Ipv4Addr::new(0, 0, 0, 1)));
        assert!(net::is_non_global_ipv4(Ipv4Addr::new(169, 254, 169, 254)));
        assert!(!pol.needs_http_sniff(Ipv4Addr::new(100, 100, 100, 200), Some(&resolved), 80));

        // 10.0.2.2 maps to host loopback 127.0.0.1 only for explicitly granted ports.
        assert!(pol.allows_tcp_direct(Ipv4Addr::new(10, 0, 2, 2), None, 18080));
        assert!(!pol.allows_tcp_direct(Ipv4Addr::new(10, 0, 2, 2), None, 22));

        assert!(pol.check_listen_grant("127.0.0.1:4199").is_ok());
        assert!(pol.check_listen_grant("0.0.0.0:4199").is_err());

        let disabled = NetPolicy::from_grants(&grants, true);
        assert!(!disabled.is_guest_net_enabled());
    }

    #[test]
    fn http_host_and_tls_sni_sniffers_extract_and_block_smuggling() {
        let req = b"GET /index.html HTTP/1.1\r\nHost: Example.COM:8080\r\nUser-Agent: curl\r\n\r\n";
        assert_eq!(
            net::sniff_http_host(req),
            Ok(Some("example.com".to_string()))
        );
        // Duplicate Host header (HTTP request smuggling) MUST be rejected!
        let dup = b"GET / HTTP/1.1\r\nHost: example.com\r\nHost: evil.com\r\n\r\n";
        assert_eq!(net::sniff_http_host(dup), Err(()));
        // Mismatched absolute-form URI host MUST be rejected!
        let abs = b"GET http://evil.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n";
        assert_eq!(net::sniff_http_host(abs), Err(()));
        assert_eq!(net::sniff_http_host(b"SSH-2.0-OpenSSH\r\n\r\n"), Err(()));

        // Build minimal valid TLS ClientHello with SNI = "api.github.com".
        let host = b"api.github.com";
        let mut sni_ext = Vec::new();
        sni_ext.extend_from_slice(&0x0000u16.to_be_bytes());
        let list_len = (3 + host.len()) as u16;
        let ext_len = 2 + list_len;
        sni_ext.extend_from_slice(&ext_len.to_be_bytes());
        sni_ext.extend_from_slice(&list_len.to_be_bytes());
        sni_ext.push(0);
        sni_ext.extend_from_slice(&(host.len() as u16).to_be_bytes());
        sni_ext.extend_from_slice(host);

        let mut body = Vec::new();
        body.extend_from_slice(&[0x03, 0x03]);
        body.extend_from_slice(&[0u8; 32]);
        body.push(0);
        body.extend_from_slice(&2u16.to_be_bytes());
        body.extend_from_slice(&[0x13, 0x01]);
        body.push(1);
        body.push(0);
        body.extend_from_slice(&(sni_ext.len() as u16).to_be_bytes());
        body.extend_from_slice(&sni_ext);

        let mut hs = vec![
            0x01,
            0,
            ((body.len() >> 8) & 0xff) as u8,
            (body.len() & 0xff) as u8,
        ];
        hs.extend_from_slice(&body);
        let mut rec = vec![0x16, 0x03, 0x01];
        rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        rec.extend_from_slice(&hs);

        assert_eq!(
            net::sniff_tls_sni(&rec),
            Ok(Some("api.github.com".to_string()))
        );
        assert_eq!(net::sniff_tls_sni(b"GET / HTTP/1.1\r\n\r\n"), Err(()));
    }

    #[test]
    fn mount_spec_parser_handles_unix_and_windows_drive_paths() {
        assert_eq!(
            parse_mount_spec("./workspace:/work:ro"),
            Some(("./workspace", "/work".to_string(), true))
        );
        assert_eq!(
            parse_mount_spec(r"C:\Users\dev\proj:/work:rw"),
            Some((r"C:\Users\dev\proj", "/work".to_string(), false))
        );
        assert_eq!(
            parse_mount_spec(r"C:\Users\dev\proj:/work"),
            Some((r"C:\Users\dev\proj", "/work".to_string(), true))
        );
    }

    #[test]
    fn cli_parser_supports_exec_run_status_daemon_and_rpc() {
        let rpc = parse_cli_args(&["--rpc".into()]).unwrap();
        assert_eq!(rpc.mode, Mode::Rpc);

        let st = parse_cli_args(&["status".into()]).unwrap();
        assert_eq!(st.mode, Mode::Status);

        let dm =
            parse_cli_args(&["daemon".into(), "--bind".into(), "127.0.0.1:4200".into()]).unwrap();
        assert_eq!(dm.mode, Mode::Daemon);
        assert_eq!(dm.bind, "127.0.0.1:4200");

        let ex = parse_cli_args(&[
            "exec".into(),
            "--distro".into(),
            "alpine".into(),
            "--no-net".into(),
            "uname".into(),
            "-a".into(),
        ])
        .unwrap();
        assert_eq!(ex.mode, Mode::Exec);
        assert_eq!(ex.distro.as_deref(), Some("alpine"));
        assert!(ex.no_net);
        assert_eq!(ex.exec_cmd.as_deref(), Some("uname"));
        assert_eq!(ex.exec_args, vec!["-a"]);

        let run = parse_cli_args(&["--run".into(), "echo hi".into()]).unwrap();
        assert_eq!(run.mode, Mode::Exec);
        assert_eq!(run.exec_cmd.as_deref(), Some("sh"));
        assert_eq!(run.exec_args, vec!["-c", "echo hi"]);
    }
}

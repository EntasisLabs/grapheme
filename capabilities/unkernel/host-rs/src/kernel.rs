//! Pure-Rust Wasmtime 48 host for `unkernel.wasm`.
//!
//! Uses Wasmtime's native WebAssembly Stack Switching (`scheduler.rs`) to multiplex
//! Linux kernel task stacks inside one `Store`, a minimal WASI preview 1 subset
//! for boot/console/clock/entropy/initrd, and native Cranelift compilation for
//! `kwemu`'s dynamic JIT tier.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use grapheme_runtime::PolicyGuard;
use serde::Serialize;
use wasmtime::{
    Config, Engine, Func, Instance, Linker, Memory, MemoryType, Module, Ref, Store, Table, Val,
    ValType,
};

use crate::block::{BlockDisk, BlockHost};
use crate::distro::compiled_kernel_cache_path;
use crate::net::{GUEST_MAC, IRQ_NET, NetHost, NetPolicy, NetStatsSnapshot};
use crate::p9::{P9Export, start_p9_server};
use crate::scheduler::compile_scheduler_wasm;
use crate::tty::{ExecOutput, ExecRequest, exec_command, run_interactive_pty};
use crate::vsock::{IRQ_VSOCK, VsockHost};

const ERRNO_SUCCESS: i32 = 0;
const ERRNO_AGAIN: i32 = 6;
const ERRNO_BADF: i32 = 8;
const ERRNO_INVAL: i32 = 28;
const ERRNO_NOENT: i32 = 44;
const ERRNO_NOTDIR: i32 = 54;
const ERRNO_ROFS: i32 = 69;

const CLOCK_REALTIME: i32 = 0;
const CLOCK_THREAD_CPUTIME: i32 = 3;

const EVENTTYPE_CLOCK: u8 = 0;
const EVENTTYPE_FD_READ: u8 = 1;
const EVENTTYPE_FD_WRITE: u8 = 2;
const SUBCLOCK_ABSTIME: u16 = 1;

const FILETYPE_CHARACTER_DEVICE: u8 = 2;
const FILETYPE_DIRECTORY: u8 = 3;
const FILETYPE_REGULAR_FILE: u8 = 4;

const OFLAGS_CREAT: i32 = 1;
const OFLAGS_DIRECTORY: i32 = 2;
const OFLAGS_TRUNC: i32 = 8;

const MAX_CONT_SLOTS: usize = 4096;

/// Extracted custom sections from a bundled `unkernel.wasm`.
pub struct BundledSections {
    pub initrd: Option<Vec<u8>>,
    pub cmdline: Option<String>,
}

/// Scan Wasm custom sections (`unkernel.initrd`, `unkernel.cmdline`) directly
/// from the raw `.wasm` bytes without extra dependencies.
pub fn extract_bundled_sections(wasm: &[u8]) -> BundledSections {
    let mut initrd = None;
    let mut cmdline = None;
    if wasm.len() < 8 || &wasm[0..4] != b"\0asm" {
        return BundledSections { initrd, cmdline };
    }
    let mut pos = 8usize;
    while pos < wasm.len() {
        let sec_id = wasm[pos];
        pos += 1;
        let Some(sec_len) = read_uleb32(wasm, &mut pos) else {
            break;
        };
        let end = pos.saturating_add(sec_len as usize).min(wasm.len());
        if sec_id == 0 {
            let mut cur = pos;
            if let Some(name_len) = read_uleb32(wasm, &mut cur) {
                let name_end = cur.saturating_add(name_len as usize).min(end);
                if let Ok(name) = std::str::from_utf8(&wasm[cur..name_end]) {
                    let payload = &wasm[name_end..end];
                    match name {
                        "unkernel.initrd" => initrd = Some(payload.to_vec()),
                        "unkernel.cmdline" => {
                            cmdline = Some(String::from_utf8_lossy(payload).trim().to_string())
                        }
                        _ => {}
                    }
                }
            }
        }
        pos = end;
    }
    BundledSections { initrd, cmdline }
}

fn read_uleb32(buf: &[u8], pos: &mut usize) -> Option<u32> {
    let mut result: u32 = 0;
    let mut shift = 0u32;
    while *pos < buf.len() && shift < 35 {
        let byte = buf[*pos];
        *pos += 1;
        result |= ((byte & 0x7f) as u32) << shift;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
    }
    None
}

/// Shared host-to-guest wake & console queue.
pub struct ConsoleBridge {
    inner: Mutex<ConsoleState>,
    wake: Condvar,
    stop: AtomicBool,
}

struct ConsoleState {
    stdin_buf: VecDeque<u8>,
    pending_irqs: u32,
}

impl ConsoleBridge {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(ConsoleState {
                stdin_buf: VecDeque::new(),
                pending_irqs: 0,
            }),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
        })
    }

    pub fn raise_irq(&self, bit: u32) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending_irqs |= bit;
        self.wake.notify_all();
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake.notify_all();
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn take_irqs(&self) -> u32 {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let bits = guard.pending_irqs;
        guard.pending_irqs = 0;
        bits
    }

    fn stdin_len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stdin_buf
            .len()
    }

    fn read_stdin(&self, dst: &mut [u8]) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let n = dst.len().min(guard.stdin_buf.len());
        for slot in dst.iter_mut().take(n) {
            *slot = guard.stdin_buf.pop_front().unwrap();
        }
        n
    }

    fn wait_until(&self, timeout: Option<Duration>) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.stdin_buf.is_empty() || guard.pending_irqs != 0 || self.is_stopped() {
            return;
        }
        match timeout {
            Some(dur) if !dur.is_zero() => {
                let _ = self.wake.wait_timeout(guard, dur);
            }
            Some(_) => {}
            None => {
                let _ = self.wake.wait_timeout(guard, Duration::from_millis(250));
            }
        }
    }
}

enum OpenFd {
    Stdin,
    Stdout,
    Stderr,
    Dir {
        name: Vec<u8>,
        files: HashMap<String, Vec<u8>>,
    },
    File {
        data: Vec<u8>,
        pos: usize,
    },
}

#[derive(Default)]
pub struct VmTelemetry {
    pub switches: AtomicU64,
    pub jit_compiled: AtomicU64,
    pub jit_failed: AtomicU64,
}

#[derive(Debug, Clone, Serialize)]
pub struct VmTelemetrySnapshot {
    pub switches: u64,
    pub jit_compiled: u64,
    pub jit_failed: u64,
    pub net: NetStatsSnapshot,
}

/// Host state held inside `wasmtime::Store<HostState>`.
struct HostState {
    memory: Option<Memory>,
    irq_addr: Option<u32>,
    indirect_table: Option<Table>,
    engine: Engine,
    jit_enabled: bool,
    jit_stubs: HashMap<u32, Option<Func>>,
    telemetry: Arc<VmTelemetry>,

    // Scheduler slot table: Linux `task_struct *` -> Wasm continuation table slot.
    task_to_slot: HashMap<i64, i32>,
    free_slots: Vec<i32>,
    next_slot: i32,
    exit_code: Option<i32>,

    // Devices.
    block: BlockHost,
    vsock: Arc<VsockHost>,
    net: Arc<NetHost>,

    // WASI p1 state.
    args: Vec<Vec<u8>>,
    fds: HashMap<i32, OpenFd>,
    next_fd: i32,
    boot_instant: Instant,
    stderr_tail: String,
    console: Arc<ConsoleBridge>,
    on_stdout: Arc<dyn Fn(&[u8]) + Send + Sync>,
    console_cols: u16,
    console_rows: u16,
}

impl HostState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        engine: Engine,
        cmdline: &str,
        initrd: Option<Vec<u8>>,
        jit_enabled: bool,
        disks: Vec<BlockDisk>,
        vsock: Arc<VsockHost>,
        net: Arc<NetHost>,
        telemetry: Arc<VmTelemetry>,
        console: Arc<ConsoleBridge>,
        on_stdout: Arc<dyn Fn(&[u8]) + Send + Sync>,
    ) -> Self {
        let mut fds = HashMap::new();
        fds.insert(0, OpenFd::Stdin);
        fds.insert(1, OpenFd::Stdout);
        fds.insert(2, OpenFd::Stderr);
        if let Some(bytes) = initrd {
            let mut files = HashMap::new();
            files.insert("initrd".to_string(), bytes);
            fds.insert(
                3,
                OpenFd::Dir {
                    name: b"/".to_vec(),
                    files,
                },
            );
        }

        let mut args = vec![b"vmlinux\0".to_vec()];
        if !cmdline.is_empty() {
            let mut c = cmdline.as_bytes().to_vec();
            c.push(0);
            args.push(c);
        }

        Self {
            memory: None,
            irq_addr: None,
            indirect_table: None,
            engine,
            jit_enabled,
            jit_stubs: HashMap::new(),
            telemetry,
            task_to_slot: HashMap::new(),
            free_slots: Vec::new(),
            next_slot: 0,
            exit_code: None,
            block: BlockHost::new(disks),
            vsock,
            net,
            args,
            fds,
            next_fd: 4,
            boot_instant: Instant::now(),
            stderr_tail: String::new(),
            console,
            on_stdout,
            console_cols: 80,
            console_rows: 24,
        }
    }

    fn alloc_slot(&mut self, task: i64) -> i32 {
        self.telemetry.switches.fetch_add(1, Ordering::Relaxed);
        if let Some(&slot) = self.task_to_slot.get(&task) {
            return slot;
        }
        let slot = if let Some(reused) = self.free_slots.pop() {
            reused
        } else {
            let s = self.next_slot;
            assert!(
                (s as usize) < MAX_CONT_SLOTS,
                "exceeded {MAX_CONT_SLOTS} concurrent Linux tasks"
            );
            self.next_slot += 1;
            s
        };
        self.task_to_slot.insert(task, slot);
        slot
    }

    fn take_slot(&mut self, task: i64) -> i32 {
        match self.task_to_slot.remove(&task) {
            Some(slot) => {
                self.free_slots.push(slot);
                slot
            }
            None => -1,
        }
    }

    fn monotonic_ns(&self) -> u64 {
        self.boot_instant.elapsed().as_nanos() as u64
    }

    fn realtime_ns(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
    }

    fn clock_ns(&self, id: i32) -> u64 {
        if id == CLOCK_REALTIME {
            self.realtime_ns()
        } else {
            self.monotonic_ns()
        }
    }
}

pub struct BootConfig {
    pub wasm_bytes: Vec<u8>,
    pub memory_mib: u32,
    pub cmdline_extra: Option<String>,
    pub jit: bool,
    pub disks: Vec<BlockDisk>,
    pub console: Arc<ConsoleBridge>,
    pub vsock: Arc<VsockHost>,
    pub net: Arc<NetHost>,
    pub telemetry: Arc<VmTelemetry>,
    pub on_stdout: Arc<dyn Fn(&[u8]) + Send + Sync>,
}

#[allow(dead_code)]
pub struct BootSummary {
    pub exit_code: i32,
    pub banner: String,
    pub switches: u64,
    pub jit_compiled: u64,
    pub jit_failed: u64,
    pub elapsed_ms: u128,
}

fn flush_irqs(store: &mut wasmtime::Caller<'_, HostState>) -> u32 {
    let bits = store.data().console.take_irqs();
    let (Some(mem), Some(addr)) = (store.data().memory, store.data().irq_addr) else {
        return bits;
    };
    let data = mem.data_mut(store);
    let idx = addr as usize;
    if idx + 4 <= data.len() {
        let cur = u32::from_le_bytes(data[idx..idx + 4].try_into().unwrap());
        let next = cur | bits;
        if bits != 0 {
            data[idx..idx + 4].copy_from_slice(&next.to_le_bytes());
        }
        next
    } else {
        bits
    }
}

fn fill_random(dst: &mut [u8]) {
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom")
            && f.read_exact(dst).is_ok()
        {
            return;
        }
    }
    // Fallback deterministic PRNG seeded from clock.
    let mut x = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e3779b97f4a7c15);
    for chunk in dst.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let bytes = x.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
}

fn load_or_compile_kernel(engine: &Engine, wasm_bytes: &[u8]) -> Result<Module, String> {
    if let Some(cache_path) = compiled_kernel_cache_path(wasm_bytes) {
        if cache_path.is_file() {
            // SAFETY: cache file is written atomically by this binary under the user's
            // cache dir and keyed by the SHA-256 of unkernel.wasm, OS, arch, and Wasmtime 48.
            if let Ok(module) = unsafe { Module::deserialize_file(engine, &cache_path) } {
                return Ok(module);
            }
        }
        let module =
            Module::new(engine, wasm_bytes).map_err(|e| format!("compile unkernel.wasm: {e:#}"))?;
        if let Ok(serialized) = module.serialize() {
            let tmp = cache_path.with_extension(format!("{}.cwasm.tmp", std::process::id()));
            if fs::write(&tmp, &serialized).is_ok() {
                let _ = fs::rename(&tmp, &cache_path);
            }
        }
        return Ok(module);
    }
    Module::new(engine, wasm_bytes).map_err(|e| format!("compile unkernel.wasm: {e:#}"))
}

/// Handle to a running pure-Rust Linux VM executing on a background OS thread.
pub struct VmHandle {
    pub console: Arc<ConsoleBridge>,
    pub vsock: Arc<VsockHost>,
    pub net: Arc<NetHost>,
    telemetry: Arc<VmTelemetry>,
    error: Arc<Mutex<Option<String>>>,
    exited: Arc<AtomicBool>,
    join: Option<JoinHandle<Result<BootSummary, String>>>,
}

impl VmHandle {
    pub fn spawn(
        wasm_bytes: Vec<u8>,
        memory_mib: u32,
        cmdline_extra: Option<String>,
        jit: bool,
        disks: Vec<BlockDisk>,
        net_policy: NetPolicy,
        on_stdout: Arc<dyn Fn(&[u8]) + Send + Sync>,
    ) -> Result<Self, String> {
        let console = ConsoleBridge::new();
        let console_vsock = Arc::clone(&console);
        let vsock = VsockHost::new(Arc::new(move || {
            console_vsock.raise_irq(IRQ_VSOCK);
        }));
        let console_net = Arc::clone(&console);
        let net = NetHost::new(
            net_policy,
            Arc::new(move || {
                console_net.raise_irq(IRQ_NET);
            }),
        );
        let telemetry = Arc::new(VmTelemetry::default());
        let error = Arc::new(Mutex::new(None));
        let exited = Arc::new(AtomicBool::new(false));

        let cfg = BootConfig {
            wasm_bytes,
            memory_mib,
            cmdline_extra,
            jit,
            disks,
            console: Arc::clone(&console),
            vsock: Arc::clone(&vsock),
            net: Arc::clone(&net),
            telemetry: Arc::clone(&telemetry),
            on_stdout,
        };
        let error_bg = Arc::clone(&error);
        let exited_bg = Arc::clone(&exited);
        let vsock_bg = Arc::clone(&vsock);
        let net_bg = Arc::clone(&net);

        let join = thread::Builder::new()
            .name("grapheme-unkernel-vm".to_string())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                let res = boot_unkernel(cfg);
                if let Err(ref e) = res {
                    *error_bg.lock().unwrap_or_else(|x| x.into_inner()) = Some(e.clone());
                }
                exited_bg.store(true, Ordering::SeqCst);
                vsock_bg.close_all();
                net_bg.close_all();
                res
            })
            .map_err(|e| format!("spawn VM thread: {e}"))?;

        Ok(Self {
            console,
            vsock,
            net,
            telemetry,
            error,
            exited,
            join: Some(join),
        })
    }

    pub fn telemetry_snapshot(&self) -> VmTelemetrySnapshot {
        VmTelemetrySnapshot {
            switches: self.telemetry.switches.load(Ordering::Relaxed),
            jit_compiled: self.telemetry.jit_compiled.load(Ordering::Relaxed),
            jit_failed: self.telemetry.jit_failed.load(Ordering::Relaxed),
            net: self.net.stats_snapshot(),
        }
    }

    pub fn wait_ready(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(err) = self.error.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                return Err(err);
            }
            if self.exited.load(Ordering::SeqCst) {
                return Err("unkernel VM exited before becoming ready".to_string());
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err("timed out waiting for unkernel vsock/kwtty".to_string());
            };
            if self.vsock.wait_ready(rem.min(Duration::from_millis(250))) {
                // Probe kwtty readiness via a lightweight `true` call once vsock is initialized.
                let probe = ExecRequest {
                    cmd: "true".to_string(),
                    args: Vec::new(),
                    cwd: None,
                    env: BTreeMap::new(),
                    input: None,
                    user: Some("root".to_string()),
                    timeout_ms: rem.as_millis().min(30_000) as u64,
                };
                if exec_command(&self.vsock, &probe).is_ok() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    pub fn exec(&self, req: &ExecRequest) -> Result<ExecOutput, String> {
        if let Some(err) = self.error.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Err(err);
        }
        exec_command(&self.vsock, req)
    }

    pub fn run_pty(&self, cwd: Option<&str>, user: Option<&str>) -> Result<i32, String> {
        run_interactive_pty(&self.vsock, cwd, user)
    }

    pub fn mount_9p(&self, exports: Vec<P9Export>, policy: Arc<PolicyGuard>) -> Result<(), String> {
        if exports.is_empty() {
            return Ok(());
        }
        start_p9_server(&self.vsock, exports.clone(), policy);
        for exp in &exports {
            let mut args = vec!["9p".to_string(), exp.name.clone(), exp.guest_path.clone()];
            if exp.read_only {
                args.push("ro".to_string());
            }
            let req = ExecRequest {
                cmd: "/usr/bin/kwbox".to_string(),
                args,
                cwd: None,
                env: BTreeMap::new(),
                input: None,
                user: Some("root".to_string()),
                timeout_ms: 15_000,
            };
            let out = self.exec(&req)?;
            if out.exit_code != 0 {
                let msg = String::from_utf8_lossy(&out.stderr);
                let out_msg = String::from_utf8_lossy(&out.stdout);
                let detail = if !msg.trim().is_empty() {
                    msg.trim().to_string()
                } else {
                    out_msg.trim().to_string()
                };
                return Err(format!(
                    "mount '{}' -> '{}' failed (exit {}): {}",
                    exp.host_root.display(),
                    exp.guest_path,
                    out.exit_code,
                    detail
                ));
            }
        }
        Ok(())
    }

    pub fn stop(&mut self) {
        if !self.exited.load(Ordering::SeqCst) {
            let _ = self.exec(&ExecRequest {
                cmd: "poweroff".to_string(),
                args: vec!["-f".to_string()],
                cwd: None,
                env: BTreeMap::new(),
                input: None,
                user: Some("root".to_string()),
                timeout_ms: 1500,
            });
        }
        self.console.request_stop();
        self.vsock.close_all();
        self.net.close_all();
        if let Some(handle) = self.join.take() {
            // Wait briefly for clean kernel exit without hanging process shutdown.
            let deadline = Instant::now() + Duration::from_millis(1500);
            while !self.exited.load(Ordering::SeqCst) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            if self.exited.load(Ordering::SeqCst) {
                let _ = handle.join();
            }
        }
    }
}

/// Boot `unkernel.wasm` completely in pure Rust on Wasmtime 48 using native
/// WebAssembly Stack Switching (zero JavaScript, zero Node.js, zero V8).
pub fn boot_unkernel(cfg: BootConfig) -> Result<BootSummary, String> {
    let started = Instant::now();
    let sections = extract_bundled_sections(&cfg.wasm_bytes);
    let mut cmdline = sections
        .cmdline
        .unwrap_or_else(|| "console=hvc0 rdinit=/init".to_string());
    if let Some(extra) = cfg.cmdline_extra.as_deref()
        && !extra.trim().is_empty()
    {
        cmdline.push(' ');
        cmdline.push_str(extra.trim());
    }

    let mut wasm_cfg = Config::new();
    wasm_cfg.wasm_function_references(true);
    wasm_cfg.wasm_exceptions(true);
    wasm_cfg.wasm_stack_switching(true);
    wasm_cfg.wasm_simd(true);
    wasm_cfg.wasm_tail_call(true);
    wasm_cfg.wasm_multi_value(true);
    wasm_cfg.wasm_bulk_memory(true);

    let engine = Engine::new(&wasm_cfg).map_err(|e| format!("create wasmtime engine: {e}"))?;

    let sched_wasm = compile_scheduler_wasm()?;
    let sched_mod =
        Module::new(&engine, &sched_wasm).map_err(|e| format!("compile scheduler.wasm: {e:#}"))?;
    let kernel_mod = load_or_compile_kernel(&engine, &cfg.wasm_bytes)?;

    let state = HostState::new(
        engine.clone(),
        &cmdline,
        sections.initrd,
        cfg.jit,
        cfg.disks,
        Arc::clone(&cfg.vsock),
        Arc::clone(&cfg.net),
        Arc::clone(&cfg.telemetry),
        Arc::clone(&cfg.console),
        Arc::clone(&cfg.on_stdout),
    );
    let mut store = Store::new(&engine, state);

    // 1. Instantiate scheduler.wasm first so it exports `wasm_switch_to` and `proc_exit`.
    let mut sched_linker: Linker<HostState> = Linker::new(&engine);
    sched_linker
        .func_wrap(
            "sched_host",
            "alloc_slot",
            |mut caller: wasmtime::Caller<'_, HostState>, task: i64| -> i32 {
                caller.data_mut().alloc_slot(task)
            },
        )
        .map_err(|e| format!("link alloc_slot: {e}"))?;
    sched_linker
        .func_wrap(
            "sched_host",
            "take_slot",
            |mut caller: wasmtime::Caller<'_, HostState>, task: i64| -> i32 {
                caller.data_mut().take_slot(task)
            },
        )
        .map_err(|e| format!("link take_slot: {e}"))?;
    sched_linker
        .func_wrap(
            "sched_host",
            "drop_slot",
            |mut caller: wasmtime::Caller<'_, HostState>, task: i64| -> i32 {
                caller.data_mut().take_slot(task)
            },
        )
        .map_err(|e| format!("link drop_slot: {e}"))?;
    sched_linker
        .func_wrap(
            "sched_host",
            "on_exit",
            |mut caller: wasmtime::Caller<'_, HostState>, code: i32| {
                caller.data_mut().exit_code = Some(code);
            },
        )
        .map_err(|e| format!("link on_exit: {e}"))?;

    let sched_inst = sched_linker
        .instantiate(&mut store, &sched_mod)
        .map_err(|e| format!("instantiate scheduler.wasm: {e}"))?;
    let wasm_switch_to = sched_inst
        .get_func(&mut store, "wasm_switch_to")
        .ok_or("scheduler.wasm missing wasm_switch_to")?;
    let sched_proc_exit = sched_inst
        .get_func(&mut store, "proc_exit")
        .ok_or("scheduler.wasm missing proc_exit")?;
    let sched_entries = sched_inst
        .get_table(&mut store, "entries")
        .ok_or("scheduler.wasm missing entries table")?;
    let sched_run = sched_inst
        .get_typed_func::<(), i32>(&mut store, "run")
        .map_err(|e| format!("scheduler.wasm missing run: {e}"))?;

    // 2. Allocate guest linear memory (64 KiB pages, fixed size = memory_mib MiB).
    let pages = u64::from(cfg.memory_mib.max(64)) * 16;
    let memory = Memory::new(
        &mut store,
        MemoryType::new(pages as u32, Some(pages as u32)),
    )
    .map_err(|e| format!("allocate {pages} wasm memory pages: {e}"))?;
    store.data_mut().memory = Some(memory);

    // 3. Wire imports for unkernel.wasm.
    let mut linker: Linker<HostState> = Linker::new(&engine);
    linker
        .define(&store, "env", "memory", memory)
        .map_err(|e| format!("define env.memory: {e}"))?;
    linker
        .define(&store, "unkernel", "wasm_switch_to", wasm_switch_to)
        .map_err(|e| format!("define unkernel.wasm_switch_to: {e}"))?;
    linker
        .define(
            &store,
            "wasi_snapshot_preview1",
            "proc_exit",
            sched_proc_exit,
        )
        .map_err(|e| format!("define wasi proc_exit: {e}"))?;

    wire_wasi_imports(&mut linker)?;
    wire_unkernel_imports(&mut linker, &kernel_mod, &mut store)?;

    let kernel_inst = linker
        .instantiate(&mut store, &kernel_mod)
        .map_err(|e| format!("instantiate unkernel.wasm: {e}"))?;

    // 4. Read exported globals (`wasm_host_irqs`, `linux_banner`) and `__indirect_function_table`.
    if let Some(g) = kernel_inst.get_global(&mut store, "wasm_host_irqs") {
        let addr = match g.get(&mut store) {
            Val::I32(v) => v as u32,
            Val::I64(v) => v as u32,
            _ => 0,
        };
        store.data_mut().irq_addr = Some(addr);
    }
    let banner = if let Some(g) = kernel_inst.get_global(&mut store, "linux_banner") {
        let addr = match g.get(&mut store) {
            Val::I32(v) => v as usize,
            Val::I64(v) => v as usize,
            _ => 0,
        };
        read_cstr(memory.data(&store), addr, 512)
    } else {
        String::new()
    };
    if let Some(tbl) = kernel_inst.get_table(&mut store, "__indirect_function_table") {
        store.data_mut().indirect_table = Some(tbl);
    }

    // 5. Populate scheduler.entries[0] = _start, scheduler.entries[1] = ret_from_fork.
    let start_fn = kernel_inst
        .get_func(&mut store, "_start")
        .ok_or("unkernel.wasm missing _start")?;
    let fork_fn = kernel_inst
        .get_func(&mut store, "ret_from_fork")
        .ok_or("unkernel.wasm missing ret_from_fork")?;
    sched_entries
        .set(&mut store, 0, Ref::Func(Some(start_fn)))
        .map_err(|e| format!("set entries[0]=_start: {e}"))?;
    sched_entries
        .set(&mut store, 1, Ref::Func(Some(fork_fn)))
        .map_err(|e| format!("set entries[1]=ret_from_fork: {e}"))?;

    // 6. Boot Linux!
    let exit_code = sched_run
        .call(&mut store, ())
        .map_err(|e| format!("unkernel trapped: {e:?}"))?;

    let st = store.data();
    Ok(BootSummary {
        exit_code: st.exit_code.unwrap_or(exit_code),
        banner,
        switches: st.telemetry.switches.load(Ordering::Relaxed),
        jit_compiled: st.telemetry.jit_compiled.load(Ordering::Relaxed),
        jit_failed: st.telemetry.jit_failed.load(Ordering::Relaxed),
        elapsed_ms: started.elapsed().as_millis(),
    })
}

fn read_cstr(mem: &[u8], offset: usize, max_len: usize) -> String {
    if offset >= mem.len() {
        return String::new();
    }
    let slice = &mem[offset..mem.len().min(offset + max_len)];
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).trim().to_string()
}

fn wire_wasi_imports(linker: &mut Linker<HostState>) -> Result<(), String> {
    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "args_sizes_get",
            |mut caller: wasmtime::Caller<'_, HostState>, argc_ptr: i32, size_ptr: i32| -> i32 {
                let argc = caller.data().args.len() as u32;
                let total: u32 = caller.data().args.iter().map(|a| a.len() as u32).sum();
                let mem = caller.data().memory.unwrap();
                let data = mem.data_mut(&mut caller);
                write_u32(data, argc_ptr as usize, argc);
                write_u32(data, size_ptr as usize, total);
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| format!("link args_sizes_get: {e}"))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "args_get",
            |mut caller: wasmtime::Caller<'_, HostState>, argv_ptr: i32, mut buf_ptr: i32| -> i32 {
                let args = caller.data().args.clone();
                let mem = caller.data().memory.unwrap();
                let data = mem.data_mut(&mut caller);
                for (i, arg) in args.iter().enumerate() {
                    write_u32(data, argv_ptr as usize + 4 * i, buf_ptr as u32);
                    let dst = buf_ptr as usize;
                    data[dst..dst + arg.len()].copy_from_slice(arg);
                    buf_ptr += arg.len() as i32;
                }
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| format!("link args_get: {e}"))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "clock_time_get",
            |mut caller: wasmtime::Caller<'_, HostState>,
             clock_id: i32,
             _precision: i64,
             out_ptr: i32|
             -> i32 {
                if !(0..=CLOCK_THREAD_CPUTIME).contains(&clock_id) {
                    return ERRNO_INVAL;
                }
                flush_irqs(&mut caller);
                let ns = caller.data().clock_ns(clock_id);
                let mem = caller.data().memory.unwrap();
                write_u64(mem.data_mut(&mut caller), out_ptr as usize, ns);
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| format!("link clock_time_get: {e}"))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "random_get",
            |mut caller: wasmtime::Caller<'_, HostState>, buf_ptr: i32, len: i32| -> i32 {
                let mem = caller.data().memory.unwrap();
                let data = mem.data_mut(&mut caller);
                let start = buf_ptr as usize;
                let end = start + len as usize;
                fill_random(&mut data[start..end]);
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| format!("link random_get: {e}"))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "fd_write",
            |mut caller: wasmtime::Caller<'_, HostState>,
             fd: i32,
             iovs_ptr: i32,
             iovs_len: i32,
             nwritten_ptr: i32|
             -> i32 {
                let is_stdout = match caller.data().fds.get(&fd) {
                    Some(OpenFd::Stdout) => true,
                    Some(OpenFd::Stderr) => false,
                    _ => return ERRNO_BADF,
                };
                let mem = caller.data().memory.unwrap();
                let mut chunks = Vec::new();
                let mut total: u32 = 0;
                {
                    let data = mem.data(&caller);
                    for i in 0..(iovs_len as usize) {
                        let base = iovs_ptr as usize + 8 * i;
                        let ptr = read_u32(data, base) as usize;
                        let len = read_u32(data, base + 4) as usize;
                        if len > 0 && ptr + len <= data.len() {
                            chunks.extend_from_slice(&data[ptr..ptr + len]);
                            total += len as u32;
                        }
                    }
                }
                if !chunks.is_empty() {
                    if is_stdout {
                        (caller.data().on_stdout)(&chunks);
                    } else {
                        let text = String::from_utf8_lossy(&chunks);
                        let tail = &mut caller.data_mut().stderr_tail;
                        tail.push_str(&text);
                        if tail.len() > 4096 {
                            let drain = tail.len() - 4096;
                            tail.drain(..drain);
                        }
                    }
                }
                write_u32(mem.data_mut(&mut caller), nwritten_ptr as usize, total);
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| format!("link fd_write: {e}"))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "fd_read",
            |mut caller: wasmtime::Caller<'_, HostState>,
             fd: i32,
             iovs_ptr: i32,
             iovs_len: i32,
             nread_ptr: i32|
             -> i32 {
                let mem = caller.data().memory.unwrap();
                let iovs: Vec<(usize, usize)> = {
                    let data = mem.data(&caller);
                    (0..(iovs_len as usize))
                        .map(|i| {
                            let b = iovs_ptr as usize + 8 * i;
                            (read_u32(data, b) as usize, read_u32(data, b + 4) as usize)
                        })
                        .collect()
                };

                let is_stdin = matches!(caller.data().fds.get(&fd), Some(OpenFd::Stdin));
                let is_file = matches!(caller.data().fds.get(&fd), Some(OpenFd::File { .. }));
                if !is_stdin && !is_file {
                    return ERRNO_BADF;
                }

                let mut total: u32 = 0;
                if is_stdin {
                    let console = Arc::clone(&caller.data().console);
                    let data = mem.data_mut(&mut caller);
                    for (ptr, len) in iovs {
                        if len == 0 {
                            continue;
                        }
                        let got = console.read_stdin(&mut data[ptr..ptr + len]);
                        total += got as u32;
                        if got < len {
                            break;
                        }
                    }
                    if total == 0 && iovs_len > 0 {
                        return ERRNO_AGAIN;
                    }
                } else {
                    let mut staged = Vec::new();
                    if let Some(OpenFd::File { data: fdata, pos }) =
                        caller.data_mut().fds.get_mut(&fd)
                    {
                        for (ptr, len) in &iovs {
                            let avail = fdata.len().saturating_sub(*pos);
                            let take = (*len).min(avail);
                            staged.push((*ptr, fdata[*pos..*pos + take].to_vec()));
                            *pos += take;
                            total += take as u32;
                            if take < *len {
                                break;
                            }
                        }
                    }
                    let data = mem.data_mut(&mut caller);
                    for (ptr, bytes) in staged {
                        data[ptr..ptr + bytes.len()].copy_from_slice(&bytes);
                    }
                }
                write_u32(mem.data_mut(&mut caller), nread_ptr as usize, total);
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| format!("link fd_read: {e}"))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "fd_close",
            |mut caller: wasmtime::Caller<'_, HostState>, fd: i32| -> i32 {
                if matches!(caller.data().fds.get(&fd), Some(OpenFd::File { .. })) {
                    caller.data_mut().fds.remove(&fd);
                    ERRNO_SUCCESS
                } else {
                    ERRNO_BADF
                }
            },
        )
        .map_err(|e| format!("link fd_close: {e}"))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "fd_filestat_get",
            |mut caller: wasmtime::Caller<'_, HostState>, fd: i32, buf_ptr: i32| -> i32 {
                let (ft, size) = match caller.data().fds.get(&fd) {
                    Some(OpenFd::File { data, .. }) => (FILETYPE_REGULAR_FILE, data.len() as u64),
                    Some(OpenFd::Dir { .. }) => (FILETYPE_DIRECTORY, 0),
                    Some(OpenFd::Stdin | OpenFd::Stdout | OpenFd::Stderr) => {
                        (FILETYPE_CHARACTER_DEVICE, 0)
                    }
                    None => return ERRNO_BADF,
                };
                let mem = caller.data().memory.unwrap();
                let data = mem.data_mut(&mut caller);
                let b = buf_ptr as usize;
                data[b..b + 64].fill(0);
                data[b + 16] = ft;
                write_u64(data, b + 24, 1);
                write_u64(data, b + 32, size);
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| format!("link fd_filestat_get: {e}"))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "fd_prestat_get",
            |mut caller: wasmtime::Caller<'_, HostState>, fd: i32, buf_ptr: i32| -> i32 {
                let name_len = match caller.data().fds.get(&fd) {
                    Some(OpenFd::Dir { name, .. }) => name.len() as u32,
                    _ => return ERRNO_BADF,
                };
                let mem = caller.data().memory.unwrap();
                let data = mem.data_mut(&mut caller);
                write_u32(data, buf_ptr as usize, 0);
                write_u32(data, buf_ptr as usize + 4, name_len);
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| format!("link fd_prestat_get: {e}"))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "fd_prestat_dir_name",
            |mut caller: wasmtime::Caller<'_, HostState>,
             fd: i32,
             path_ptr: i32,
             len: i32|
             -> i32 {
                let name = match caller.data().fds.get(&fd) {
                    Some(OpenFd::Dir { name, .. }) => name.clone(),
                    _ => return ERRNO_BADF,
                };
                let mem = caller.data().memory.unwrap();
                let data = mem.data_mut(&mut caller);
                let n = (len as usize).min(name.len());
                let dst = path_ptr as usize;
                data[dst..dst + n].copy_from_slice(&name[..n]);
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| format!("link fd_prestat_dir_name: {e}"))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "path_open",
            |mut caller: wasmtime::Caller<'_, HostState>,
             dirfd: i32,
             _dirflags: i32,
             path_ptr: i32,
             path_len: i32,
             oflags: i32,
             _rights_base: i64,
             _rights_inheriting: i64,
             _fdflags: i32,
             opened_ptr: i32|
             -> i32 {
                if (oflags & (OFLAGS_CREAT | OFLAGS_TRUNC)) != 0 {
                    return ERRNO_ROFS;
                }
                let mem = caller.data().memory.unwrap();
                let raw_name = {
                    let data = mem.data(&caller);
                    let s = path_ptr as usize;
                    String::from_utf8_lossy(&data[s..s + path_len as usize]).into_owned()
                };
                let clean = raw_name.trim_start_matches("./").trim_start_matches('/');
                let file_bytes = match caller.data().fds.get(&dirfd) {
                    None => return ERRNO_BADF,
                    Some(OpenFd::Dir { files, .. }) => match files.get(clean) {
                        Some(bytes) => bytes.clone(),
                        None => return ERRNO_NOENT,
                    },
                    _ => return ERRNO_NOTDIR,
                };
                if (oflags & OFLAGS_DIRECTORY) != 0 {
                    return ERRNO_NOTDIR;
                }
                let fd = caller.data().next_fd;
                caller.data_mut().next_fd += 1;
                caller.data_mut().fds.insert(
                    fd,
                    OpenFd::File {
                        data: file_bytes,
                        pos: 0,
                    },
                );
                write_u32(mem.data_mut(&mut caller), opened_ptr as usize, fd as u32);
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| format!("link path_open: {e}"))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "poll_oneoff",
            |mut caller: wasmtime::Caller<'_, HostState>,
             in_ptr: i32,
             out_ptr: i32,
             nsubs: i32,
             nevents_ptr: i32|
             -> i32 {
                if nsubs <= 0 {
                    return ERRNO_INVAL;
                }
                let pending_irqs = flush_irqs(&mut caller);
                let mem = caller.data().memory.unwrap();

                struct Sub {
                    userdata: u64,
                    tag: u8,
                    clock: i32,
                    deadline: u64,
                    fd: i32,
                }
                let subs: Vec<Sub> = {
                    let data = mem.data(&caller);
                    (0..(nsubs as usize))
                        .map(|i| {
                            let b = in_ptr as usize + 48 * i;
                            let userdata = read_u64(data, b);
                            let tag = data[b + 8];
                            if tag == EVENTTYPE_CLOCK {
                                let clock = read_u32(data, b + 16) as i32;
                                let timeout = read_u64(data, b + 24);
                                let flags = read_u16(data, b + 40);
                                let deadline = if (flags & SUBCLOCK_ABSTIME) != 0 {
                                    timeout
                                } else {
                                    caller.data().clock_ns(clock).saturating_add(timeout)
                                };
                                Sub {
                                    userdata,
                                    tag,
                                    clock,
                                    deadline,
                                    fd: 0,
                                }
                            } else {
                                let fd = read_u32(data, b + 16) as i32;
                                Sub {
                                    userdata,
                                    tag,
                                    clock: 0,
                                    deadline: 0,
                                    fd,
                                }
                            }
                        })
                        .collect()
                };

                let collect_ready = |st: &HostState| -> Vec<(u64, u16, u8, u64)> {
                    let mut events = Vec::new();
                    for s in &subs {
                        if s.tag == EVENTTYPE_CLOCK {
                            if st.clock_ns(s.clock) >= s.deadline {
                                events.push((s.userdata, 0, s.tag, 0));
                            }
                            continue;
                        }
                        match st.fds.get(&s.fd) {
                            None | Some(OpenFd::Dir { .. }) => {
                                events.push((s.userdata, ERRNO_BADF as u16, s.tag, 0));
                            }
                            Some(OpenFd::Stdin) if s.tag == EVENTTYPE_FD_READ => {
                                let q = st.console.stdin_len();
                                if q > 0 {
                                    events.push((s.userdata, 0, s.tag, q as u64));
                                }
                            }
                            Some(OpenFd::File { data, pos }) if s.tag == EVENTTYPE_FD_READ => {
                                events.push((
                                    s.userdata,
                                    0,
                                    s.tag,
                                    data.len().saturating_sub(*pos) as u64,
                                ));
                            }
                            Some(OpenFd::Stdout | OpenFd::Stderr)
                                if s.tag == EVENTTYPE_FD_WRITE =>
                            {
                                events.push((s.userdata, 0, s.tag, 0));
                            }
                            _ => {
                                events.push((s.userdata, ERRNO_BADF as u16, s.tag, 0));
                            }
                        }
                    }
                    events
                };

                let mut events = collect_ready(caller.data());
                if events.is_empty() && pending_irqs == 0 && !caller.data().console.is_stopped() {
                    let mut min_wait: Option<Duration> = None;
                    for s in &subs {
                        if s.tag == EVENTTYPE_CLOCK {
                            let now = caller.data().clock_ns(s.clock);
                            let rem_ns = s.deadline.saturating_sub(now);
                            let dur = Duration::from_nanos(rem_ns);
                            min_wait = Some(match min_wait {
                                Some(cur) => cur.min(dur),
                                None => dur,
                            });
                        }
                    }
                    let console = Arc::clone(&caller.data().console);
                    console.wait_until(min_wait);
                    flush_irqs(&mut caller);
                    events = collect_ready(caller.data());
                }

                let data = mem.data_mut(&mut caller);
                for (i, (userdata, error, ev_type, nbytes)) in events.iter().enumerate() {
                    let b = out_ptr as usize + 32 * i;
                    data[b..b + 32].fill(0);
                    write_u64(data, b, *userdata);
                    write_u16(data, b + 8, *error);
                    data[b + 10] = *ev_type;
                    write_u64(data, b + 16, *nbytes);
                }
                write_u32(data, nevents_ptr as usize, events.len() as u32);
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| format!("link poll_oneoff: {e}"))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "sched_yield",
            |mut caller: wasmtime::Caller<'_, HostState>| -> i32 {
                flush_irqs(&mut caller);
                std::thread::yield_now();
                ERRNO_SUCCESS
            },
        )
        .map_err(|e| format!("link sched_yield: {e}"))?;

    Ok(())
}

fn wire_unkernel_imports(
    linker: &mut Linker<HostState>,
    kernel_mod: &Module,
    store: &mut Store<HostState>,
) -> Result<(), String> {
    linker
        .func_wrap(
            "unkernel",
            "wasm_driver_console_size",
            |caller: wasmtime::Caller<'_, HostState>| -> i32 {
                let st = caller.data();
                ((st.console_cols as i32) << 16) | (st.console_rows as i32)
            },
        )
        .map_err(|e| format!("link wasm_driver_console_size: {e}"))?;

    // `kwblk` block device host (distro EROFS root + optional ext4 data disks).
    linker
        .func_wrap(
            "unkernel",
            "wasm_driver_block_info",
            |mut caller: wasmtime::Caller<'_, HostState>, dev: i32, info_ptr: i64| -> i32 {
                let mem = caller.data().memory.unwrap();
                let (mem_slice, st) = mem.data_and_store_mut(&mut caller);
                st.block.info(dev as u32, mem_slice, info_ptr as usize)
            },
        )
        .map_err(|e| format!("link wasm_driver_block_info: {e}"))?;

    linker
        .func_wrap(
            "unkernel",
            "wasm_driver_block_submit",
            |mut caller: wasmtime::Caller<'_, HostState>, req_ptr: i64| -> i32 {
                let mem = caller.data().memory.unwrap();
                let (mem_slice, st) = mem.data_and_store_mut(&mut caller);
                st.block.submit(mem_slice, req_ptr as usize)
            },
        )
        .map_err(|e| format!("link wasm_driver_block_submit: {e}"))?;

    linker
        .func_wrap(
            "unkernel",
            "wasm_driver_block_reap",
            |_caller: wasmtime::Caller<'_, HostState>| -> i64 { 0 },
        )
        .map_err(|e| format!("link wasm_driver_block_reap: {e}"))?;

    // `kwvsock` virtio-vsock stream host (kwtty on port 1022 + 9p on port 564).
    linker
        .func_wrap(
            "unkernel",
            "wasm_driver_vsock_init",
            |caller: wasmtime::Caller<'_, HostState>, guest_cid: i32, rx_max: i32| -> i32 {
                caller.data().vsock.on_init(guest_cid as u32, rx_max as u32);
                0
            },
        )
        .map_err(|e| format!("link wasm_driver_vsock_init: {e}"))?;

    linker
        .func_wrap(
            "unkernel",
            "wasm_driver_vsock_send",
            |mut caller: wasmtime::Caller<'_, HostState>,
             hdr_ptr: i64,
             data_ptr: i64,
             len: i32|
             -> i32 {
                let mem = caller.data().memory.unwrap();
                let (hdr_bytes, payload) = {
                    let data = mem.data(&caller);
                    let h = hdr_ptr as usize;
                    if h + 44 > data.len() {
                        return -22;
                    }
                    let hdr = data[h..h + 44].to_vec();
                    let n = (len as u32) as usize;
                    let pay = if n > 0 {
                        let d = data_ptr as usize;
                        if d + n > data.len() {
                            return -22;
                        }
                        data[d..d + n].to_vec()
                    } else {
                        Vec::new()
                    };
                    (hdr, pay)
                };
                let vsock = Arc::clone(&caller.data().vsock);
                vsock.on_guest_packet(&hdr_bytes, &payload);
                flush_irqs(&mut caller);
                0
            },
        )
        .map_err(|e| format!("link wasm_driver_vsock_send: {e}"))?;

    linker
        .func_wrap(
            "unkernel",
            "wasm_driver_vsock_rx_len",
            |caller: wasmtime::Caller<'_, HostState>| -> i32 {
                caller.data().vsock.next_to_guest_len()
            },
        )
        .map_err(|e| format!("link wasm_driver_vsock_rx_len: {e}"))?;

    linker
        .func_wrap(
            "unkernel",
            "wasm_driver_vsock_recv",
            |mut caller: wasmtime::Caller<'_, HostState>, buf_ptr: i64, max: i32| -> i32 {
                let vsock = Arc::clone(&caller.data().vsock);
                if buf_ptr == 0 {
                    return vsock.pop_to_guest(None);
                }
                let mem = caller.data().memory.unwrap();
                let data = mem.data_mut(&mut caller);
                let start = buf_ptr as usize;
                let max_u = (max as u32) as usize;
                let end = start.saturating_add(max_u).min(data.len());
                vsock.pop_to_guest(Some(&mut data[start..end]))
            },
        )
        .map_err(|e| format!("link wasm_driver_vsock_recv: {e}"))?;

    linker
        .func_wrap(
            "unkernel",
            "wasm_driver_vsock_keep",
            |_caller: wasmtime::Caller<'_, HostState>, _guest_port: i32, _host_port: i32| -> i32 {
                0
            },
        )
        .map_err(|e| format!("link wasm_driver_vsock_keep: {e}"))?;

    // `kwnet` virtual Ethernet host + fail-closed Grapheme policy proxy.
    linker
        .func_wrap(
            "unkernel",
            "wasm_driver_net_init",
            |mut caller: wasmtime::Caller<'_, HostState>, mac_ptr: i64| -> i64 {
                if !caller.data().net.is_enabled() {
                    return -19; // -ENODEV: stay completely offline
                }
                let mem = caller.data().memory.unwrap();
                let data = mem.data_mut(&mut caller);
                let start = mac_ptr as usize;
                if start + 6 <= data.len() {
                    data[start..start + 6].copy_from_slice(&GUEST_MAC);
                }
                0
            },
        )
        .map_err(|e| format!("link wasm_driver_net_init: {e}"))?;

    linker
        .func_wrap(
            "unkernel",
            "wasm_driver_net_send",
            |mut caller: wasmtime::Caller<'_, HostState>, buf_ptr: i64, len: i64| -> i64 {
                let mem = caller.data().memory.unwrap();
                let n = (len.max(0)) as usize;
                let frame = {
                    let data = mem.data(&caller);
                    let start = buf_ptr as usize;
                    if start.saturating_add(n) > data.len() {
                        return -22;
                    }
                    data[start..start + n].to_vec()
                };
                let net = Arc::clone(&caller.data().net);
                net.on_guest_frame(&frame);
                flush_irqs(&mut caller);
                len
            },
        )
        .map_err(|e| format!("link wasm_driver_net_send: {e}"))?;

    linker
        .func_wrap(
            "unkernel",
            "wasm_driver_net_rx_len",
            |caller: wasmtime::Caller<'_, HostState>| -> i64 {
                caller.data().net.next_to_guest_len()
            },
        )
        .map_err(|e| format!("link wasm_driver_net_rx_len: {e}"))?;

    linker
        .func_wrap(
            "unkernel",
            "wasm_driver_net_recv",
            |mut caller: wasmtime::Caller<'_, HostState>, buf_ptr: i64, max: i64| -> i64 {
                let net = Arc::clone(&caller.data().net);
                if buf_ptr == 0 {
                    return net.pop_to_guest(None);
                }
                let mem = caller.data().memory.unwrap();
                let data = mem.data_mut(&mut caller);
                let start = buf_ptr as usize;
                let max_u = (max.max(0)) as usize;
                let end = start.saturating_add(max_u).min(data.len());
                net.pop_to_guest(Some(&mut data[start..end]))
            },
        )
        .map_err(|e| format!("link wasm_driver_net_recv: {e}"))?;

    linker
        .func_wrap(
            "unkernel",
            "wasm_dump_stacktrace",
            |mut caller: wasmtime::Caller<'_, HostState>, buf: i64, max: i64| {
                let mem = caller.data().memory.unwrap();
                let data = mem.data_mut(&mut caller);
                let msg = b"(rust wasmtime host)\0";
                let n = (max as usize).saturating_sub(1).min(msg.len() - 1);
                let dst = buf as usize;
                if dst + n < data.len() {
                    data[dst..dst + n].copy_from_slice(&msg[..n]);
                    data[dst + n] = 0;
                }
            },
        )
        .map_err(|e| format!("link wasm_dump_stacktrace: {e}"))?;

    // Native Cranelift JIT for kwemu!
    // CAP_AVAILABLE(1) | CAP_MEM32(2) | CAP_TABLE(16) | CAP_SIMD(32) = 51
    linker
        .func_wrap(
            "unkernel",
            "kw_host_jit_caps",
            |caller: wasmtime::Caller<'_, HostState>| -> i32 {
                if caller.data().jit_enabled {
                    1 | 2 | 16 | 32
                } else {
                    0
                }
            },
        )
        .map_err(|e| format!("link kw_host_jit_caps: {e}"))?;

    linker
        .func_wrap(
            "unkernel",
            "kw_host_jit_compile",
            |mut caller: wasmtime::Caller<'_, HostState>,
             buf_ptr: i64,
             buf_len: i64,
             slot: i32,
             _flags: i32|
             -> i32 {
                if !caller.data().jit_enabled {
                    return -1;
                }
                let Some(mem) = caller.data().memory else {
                    return -1;
                };
                let Some(table) = caller.data().indirect_table else {
                    return -1;
                };
                let wasm_bytes = {
                    let data = mem.data(&caller);
                    let start = buf_ptr as usize;
                    let end = start.saturating_add(buf_len as usize);
                    if end > data.len() {
                        caller
                            .data()
                            .telemetry
                            .jit_failed
                            .fetch_add(1, Ordering::Relaxed);
                        return -1;
                    }
                    data[start..end].to_vec()
                };

                let engine = caller.data().engine.clone();
                let Ok(jit_mod) = Module::new(&engine, &wasm_bytes) else {
                    caller
                        .data()
                        .telemetry
                        .jit_failed
                        .fetch_add(1, Ordering::Relaxed);
                    return -1;
                };

                let mut jit_imports = Vec::new();
                for imp in jit_mod.imports() {
                    match (imp.module(), imp.name()) {
                        ("env", "memory") => jit_imports.push(mem.into()),
                        ("env", "table") => jit_imports.push(table.into()),
                        _ => {
                            caller
                                .data()
                                .telemetry
                                .jit_failed
                                .fetch_add(1, Ordering::Relaxed);
                            return -1;
                        }
                    }
                }

                let Ok(jit_inst) = Instance::new(&mut caller, &jit_mod, &jit_imports) else {
                    caller
                        .data()
                        .telemetry
                        .jit_failed
                        .fetch_add(1, Ordering::Relaxed);
                    return -1;
                };
                let Some(jit_fn) = jit_inst.get_func(&mut caller, "f") else {
                    caller
                        .data()
                        .telemetry
                        .jit_failed
                        .fetch_add(1, Ordering::Relaxed);
                    return -1;
                };

                let slot_u = slot as u32;
                if !caller.data().jit_stubs.contains_key(&slot_u)
                    && let Some(Ref::Func(orig)) = table.get(&mut caller, u64::from(slot_u))
                {
                    caller.data_mut().jit_stubs.insert(slot_u, orig);
                }

                if table
                    .set(&mut caller, u64::from(slot_u), Ref::Func(Some(jit_fn)))
                    .is_err()
                {
                    caller
                        .data()
                        .telemetry
                        .jit_failed
                        .fetch_add(1, Ordering::Relaxed);
                    return -1;
                }
                caller
                    .data()
                    .telemetry
                    .jit_compiled
                    .fetch_add(1, Ordering::Relaxed);
                0
            },
        )
        .map_err(|e| format!("link kw_host_jit_compile: {e}"))?;

    linker
        .func_wrap(
            "unkernel",
            "kw_host_jit_free",
            |mut caller: wasmtime::Caller<'_, HostState>, slot: i32| {
                let slot_u = slot as u32;
                let orig = caller.data().jit_stubs.get(&slot_u).cloned().flatten();
                if let (Some(table), Some(orig_fn)) = (caller.data().indirect_table, orig) {
                    let _ = table.set(&mut caller, u64::from(slot_u), Ref::Func(Some(orig_fn)));
                }
            },
        )
        .map_err(|e| format!("link kw_host_jit_free: {e}"))?;

    // Dynamically stub any remaining `unkernel.*` driver imports:
    // `wasm_driver_*_init` returns -19 (-ENODEV) so Linux cleanly skips unused hardware.
    for imp in kernel_mod.imports() {
        if imp.module() != "unkernel" {
            continue;
        }
        if linker.get(&mut *store, imp.module(), imp.name()).is_ok() {
            continue;
        }
        let wasmtime::ExternType::Func(func_ty) = imp.ty() else {
            continue;
        };
        let is_init = imp.name().starts_with("wasm_driver_") && imp.name().ends_with("_init");
        let ret_types: Vec<ValType> = func_ty.results().collect();
        let stub = Func::new(&mut *store, func_ty, move |_caller, _params, results| {
            for (slot, ty) in results.iter_mut().zip(ret_types.iter()) {
                *slot = match ty {
                    ValType::I32 => Val::I32(if is_init { -19 } else { 0 }),
                    ValType::I64 => Val::I64(if is_init { -19 } else { 0 }),
                    ValType::F32 => Val::F32(0),
                    ValType::F64 => Val::F64(0),
                    _ => Val::I32(0),
                };
            }
            Ok(())
        });
        linker
            .define(&*store, imp.module(), imp.name(), stub)
            .map_err(|e| format!("stub {}.{}: {e}", imp.module(), imp.name()))?;
    }

    Ok(())
}

fn read_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(buf[off..off + 2].try_into().unwrap())
}

fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn read_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn write_u16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn write_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn write_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

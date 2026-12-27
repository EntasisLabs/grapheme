# `unkernel` External Capability

Mounts [`pithings/unkernel`](https://github.com/pithings/unkernel) (a real Linux kernel compiled to WebAssembly with an AArch64 user-space emulator and JIT) into Grapheme through `grapheme.capability/v1` — powered by a **100% pure-Rust Wasmtime 48 host** with **zero JavaScript, zero Node.js, and zero V8**:

1. **CLI Linux shell & exec** (`grapheme unkernel`, `grapheme unkernel exec <cmd>`, `grapheme unkernel status`)
2. **Governed `.gr` workflow ops** (`unkernel.boot`, `unkernel.exec`, `unkernel.read_file`, `unkernel.write_file`, `unkernel.status`, `unkernel.stop`) over a persistent warm RPC worker in `grapheme run` and `grapheme serve` server actions
3. **Browser-side Linux** inside `grapheme serve --cross-origin-isolation` via `window.__graphemeCapabilities.unkernel` (`assets/unkernel-browser.mjs`)

## Architecture (Zero JS Host)

`host-rs/` boots the unmodified `unkernel.wasm` binary natively in Rust using:
- **Wasmtime 48 Stack Switching (`wasm_stack_switching`)**: ~100-line WAT WasmFX continuation scheduler (`src/scheduler.rs`) multiplexing Linux kernel tasks (`cont.new`, `suspend`, `resume`) without JSPI or V8
- **Native Cranelift JIT (`kw_host_jit_*`)**: compiles hot AArch64 guest blocks straight to host machine code via Wasmtime + `__indirect_function_table`
- **AOT `.cwasm` caching**: serializes compiled `unkernel.wasm` once into `~/.cache/unkernel/` so subsequent boots skip Wasm compilation
- **Native `kwblk`, `kwvsock`, `kwtty`**: direct Rust `pread`/`pwrite` block I/O, virtio-vsock stream transport, and raw PTY/pipe execution
- **Direct `grapheme_runtime::PolicyGuard` 9P2000.L server**: enforces `fs.read:*` and `fs.write:*` grants directly inside every 9P host mount operation

## Requirements

- Rust toolchain (to build `host-rs/` locally; prebuilt release tarballs ship a standalone native `bin/grapheme-unkernel`)
- `grapheme` ≥ 0.16.0
- **No Node.js or JavaScript runtime required** for CLI or `.gr` workflows

## Quickstart

```bash
# Build & install locally (zero Node/npm required)
./capabilities/unkernel/build.sh
grapheme install ./capabilities/unkernel

# Scaffold a sandbox project
grapheme unkernel init my-sandbox --template alpine
cd my-sandbox

# Run a command inside Alpine Linux
grapheme unkernel exec uname -a

# Open an interactive Linux shell
grapheme unkernel

# Run a .gr workflow that executes commands & file I/O inside the warm Linux VM
grapheme run sandbox.gr
```

## Policy Grants (`grapheme.toml`)

Every host boundary fails closed unless explicitly granted under `[capabilities.unkernel]`:

```toml
[capabilities.unkernel]
allow = [
  "exec.native",                  # Required to launch the native unkernel host
  "fs.read:./workspace",          # Mounted read-only into Linux via 9p (/workspace/...)
  "fs.write:./out",               # Mounted read-write into Linux via 9p
]

[capabilities.unkernel.config]
distro = "alpine"                 # "alpine" | "debian" | "none" | path/to/image.erofs
memory_mib = 512
jit = true
```

Guests boot **completely offline** by default (no host network device attached).

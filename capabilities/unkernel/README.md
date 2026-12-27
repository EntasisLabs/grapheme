# `unkernel` External Capability

Mounts [`pithings/unkernel`](https://github.com/pithings/unkernel) (a real Linux 7.4 kernel compiled to WebAssembly with an AArch64 user-space emulator and JIT) into Grapheme through `grapheme.capability/v1` — supporting:

1. **CLI Linux shell & exec** (`grapheme unkernel`, `grapheme unkernel exec <cmd>`, `grapheme unkernel status`, `grapheme unkernel daemon`)
2. **Governed `.gr` workflow ops** (`unkernel.boot`, `unkernel.exec`, `unkernel.read_file`, `unkernel.write_file`, `unkernel.status`, `unkernel.stop`) over a persistent warm RPC worker in `grapheme run` and `grapheme serve` server actions
3. **Browser-side Linux** inside `grapheme serve --cross-origin-isolation` via `window.__graphemeCapabilities.unkernel` (`assets/unkernel-browser.mjs`)

## Requirements

- **Node.js ≥ 24.20** (for stable V8 WebAssembly JSPI; override binary path with `UNKERNEL_NODE=/path/to/node24`)
- `grapheme` ≥ 0.16.0

## Quickstart

```bash
# Build & install locally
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
  "exec.native",                  # Required to launch the unkernel host runtime
  "fs.read:./workspace",          # Mounted read-only into Linux via 9p (/workspace/...)
  "fs.write:./out",               # Mounted read-write into Linux via 9p
  "http:dl-cdn.alpinelinux.org",  # Enforced via unkernel policyBackend (TLS SNI / HTTP Host)
]

[capabilities.unkernel.config]
distro = "alpine"                 # "alpine" | "debian" | "none" | path/to/image.erofs
memory_mib = 512
cpus = 1
jit = true
```

If no `http:` or `tcp:` grants are declared, the guest boots **completely offline** (no network device attached).

# External Capabilities & Package Manager

Grapheme's CLI, compiler, LSP, and runtime are extensible through one generic manifest contract: **`grapheme.capability/v1`**.

Domain toolkits (such as `serve` for SSR web applications, or future `desktop`, `deploy`, and `db` capabilities) live in their own repositories and install as self-contained packages without bloating `grapheme` core.

## Installing Capabilities (`grapheme install`)

Install a capability or `.gr` package globally (`~/.grapheme/capabilities/`) or project-locally (`--local`, `.grapheme/capabilities/`):

```bash
# Named official capability (resolves via registry index or GitHub Releases)
grapheme install serve

# GitHub release shorthand
grapheme install github:EntasisLabs/grapheme-ui@serve-v0.6.0

# Direct release tarball URL with SHA-256 verification
grapheme install https://example.com/grapheme-serve-0.6.0.tar.gz --sha256 <hex>

# Local tarball or local checkout directory (great for development)
grapheme install ./capabilities/serve --local
```

Manage installed packages and verify lockfile integrity:

```bash
grapheme capabilities list          # List project-configured & globally installed capabilities
grapheme update serve               # Re-fetch and update lockfile checksum
grapheme remove serve               # Remove an installed capability
grapheme --help                     # Shows built-in commands + currently mounted CLI commands
```

Remote installs (`https://`, `github:`, and named registry packages) **fail closed** unless a SHA-256 checksum is verified via `--sha256`, the registry index, or a companion `SHA256SUMS` release asset (pass `--allow-unverified` only to explicitly opt out). Local directory/archive installs verify `--sha256` when supplied and compute/record the digest. Every install checks `grapheme_version` compatibility against the running `grapheme` CLI and records the resolved source, version, and digest in `~/.grapheme/capabilities/lock.toml` (global) or `grapheme.lock` (project-local).

## Project Scaffolding & Templates (`grapheme new` / `grapheme <cap> init`)

Installed capabilities can declare reusable project templates in `capability.json` (`templates: [...]`).

```bash
# List templates offered by installed capabilities
grapheme new --list-templates

# Scaffold from a named template
grapheme new my-site --template fullstack

# Or via the mounted capability's init subcommand
grapheme serve init my-site --template starter
```

Third-party capability packages automatically plug into `grapheme new` and `grapheme <cap> init` simply by shipping a `templates/<name>/` directory and declaring it in `capability.json`.

## Project Configuration & Fail-Closed Grants (`grapheme.toml`)

A globally installed capability needs **no local `source = "../../..."` path** in `grapheme.toml` — declare its name and explicit least-privilege `allow` grants:

```toml
[project]
name = "my-site"

[capabilities.serve]
allow = [
  "net.listen:127.0.0.1:*",
  "fs.read:./",
  "fs.watch:./routes",
  "fs.watch:./public",
  "compiler.compile",
]

[capabilities.serve.config]
host = "127.0.0.1"
port = 4173
routes_dir = "routes"
public_dir = "public"
```

Optional fields on `[capabilities.<name>]` (also documented in `grapheme.schema.json`):

- `source`: Optional local directory path (overrides global `~/.grapheme/capabilities/<name>`).
- `version`: Optional installed version pin or semver range (e.g. `"0.6.0"` or `"^0.6.0"`), matched against both `<dir>/<name>/<ver>/capability.json` and `<dir>/<name>/capability.json`.
- `sha256`: Optional expected digest pin verified against the installed directory / archive checksum.
- `allow`: Explicit host grant patterns (`net.listen:<addr>`, `fs.read:<path>`, `fs.write:<path>`, `fs.watch:<path>`, `compiler.compile`, `exec.native`). Every host primitive fails closed unless matched by an `allow` entry.
- `config`: Arbitrary TOML table passed to the capability's CLI entrypoint as `$context.config`.

## Editor & LSP Support

`grapheme-lsp` automatically loads `element_catalog` and typed module signatures (`modules`) from the workspace's `grapheme.toml` and `~/.grapheme/capabilities/` so `.gr` files get full static type-checking, hover docs, and completions for mounted capability operations (e.g. `serve.action`, `browser.*`) and element catalogs.

## Manifest Contract (`grapheme.capability/v1`)

A capability package directory contains a `capability.json` manifest:

```json
{
  "$schema": "grapheme.capability/v1",
  "id": "serve",
  "version": "0.6.0",
  "grapheme_version": ">=0.14.0",
  "assets_dir": "assets",
  "runtime": {
    "kind": "hybrid",
    "entry_gr": "serve.gr",
    "wasm": "serve_ssr.wasm",
    "abi": "wasix_v1"
  },
  "cli": {
    "command": "serve",
    "summary": "Serve a Grapheme site with file-based routing, per-request SSR, server actions, and slim hydration",
    "entry": "ServeCli"
  },
  "compiler": {
    "element_catalog": "catalog/v2.json",
    "modules": []
  },
  "grants": {
    "requires": ["net.listen", "fs.read", "fs.watch", "compiler.compile"]
  },
  "templates": [
    {
      "id": "starter",
      "summary": "Minimal Grapheme site with file-based routing and slim MIR hydration",
      "dir": "templates/starter"
    }
  ]
}
```

Supported runtime kinds:

- `gr`: Pure `.gr` workflow capability.
- `wasm`: Sandboxed WASI/WASIX `.wasm` capability.
- `hybrid`: `.gr` orchestrator paired with a sandboxed WASI/WASIX `.wasm` worker.
- `native`: Escape hatch for native binaries (requires explicit `exec.native` grant).

## Running `grapheme serve`

```bash
# Production mode (HMR off by default; slim hydrator served from /_gr/pkg/hydrate_slim.js)
grapheme serve my-site

# Development mode (HMR live reload on routes/ and public/)
grapheme serve my-site --dev --port 4173
```

> **Security note on server action `client_state`:** When `compiler.invoke_action` runs a server action, optional `client_state` from the browser is hydrated onto mutable store fields **after** `Load` so server actions can read interactive UI state (form inputs, counters, selections). Treat `client_state` as untrusted user input — **never** rely on client-writable store fields for authentication, roles, or authorization decisions. Verify identity and permissions server-side (e.g. from signed `HttpOnly` cookies or server-owned data).

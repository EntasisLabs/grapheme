# Grapheme

**A typed, capability-governed language and runtime for workflows, relational data, reactive UIs, and full-stack applications.**

[Website & Playground](https://grapheme-lang.org) · [Documentation](docs/README.md) · [Capabilities & Packages](docs/capabilities.md) · [Language Spec](docs/SPEC.md) · [Stdlib](stdlib/README.md) · [Changelog](CHANGELOG.md) · [Releases](https://github.com/EntasisLabs/grapheme/releases)

---

Write programs in `.gr`, compile them into verified MIR artifacts, and execute them under explicit, fail-closed capability policies — across the interpreter, native C99/LLVM backends, sandboxed WASI/WASIX modules, Stage B AOT containers, and the browser.

Grapheme **0.16.1** is the current workspace release. Core stays renderer-free and domain-agnostic. Reactive UI (`state`, `view`, `style`, `theme`, `glyph`) compiles to portable View IR. Relational schemas compile to Data IR (`grapheme-data/1`). Domain syntax from mounted capabilities compiles to Extension IR (`grapheme-ext/1`). External packages such as [`serve`](https://github.com/EntasisLabs/grapheme-ui/tree/main/capabilities/serve) and [`grapheme-ui`](https://github.com/EntasisLabs/grapheme-ui) mount through `grapheme.capability/v1`.

## Install

### Prebuilt binaries (recommended)

Download prebuilt `grapheme` CLI, `grapheme-lsp`, and VS Code extension (`.vsix`) binaries from [GitHub Releases](https://github.com/EntasisLabs/grapheme/releases) (Linux, macOS, and Windows for x64 and arm64, with `SHA256SUMS`).

### From crates.io or source (Rust 1.95+)

```bash
cargo install grapheme-cli --locked
```

Or from git:

```bash
cargo install --git https://github.com/EntasisLabs/grapheme.git grapheme-cli --bin grapheme
```

## Quickstart

### 1. Build and serve a full-stack site

Install the prebuilt `serve` external capability, scaffold a project, and start the dev server:

```bash
grapheme install serve
grapheme serve init my-site --template fullstack   # or --template starter
grapheme serve my-site --dev
```

`serve` is not built into the CLI. After install it mounts as a capability command. Out of the box you get file-based routing (`routes/index.gr`, `routes/posts/[slug].gr`, `routes/404.gr`), per-request SSR, a bundled slim MIR hydrator (`/_gr/pkg/hydrate_slim.js`), typed server actions (`POST /_gr/action/<name>`), and dev-mode live reload (`/_gr/hmr`). Run `grapheme serve my-site` without `--dev` for production mode.

### 2. Run a governed workflow

```bash
grapheme examples init --out .
grapheme run examples/main.gr
grapheme compile examples/main.gr --emit artifact
grapheme lint compiler --deny warnings
```

Host capabilities (`http`, `sql`, `smtp`, `secrets`, `tcp`, `fs`, `net`, `db.read` / `db.write`) fail closed unless explicitly allowed:

```bash
GRAPHEME_ALLOWED_HTTP_DOMAINS=example.com \
  grapheme run examples/http-get.gr --native-modules
```

## Core language and toolchain

Grapheme 0.16.1 is a typed language with several execution targets and a self-hosted compiler written in Grapheme itself.

| Surface | What 0.16.1 ships |
| --- | --- |
| **Typed language** | Statement bodies (`let`, `throws`, `fail`, `?`), `None` / `T?` / `??`, `Map` / `Set`, `Char` / `Bytes`, payload enums, tuples, exhaustive `match`, ownership/`ref`, generics, contracts/`sign`, bounded `while` / `loop` / `for`, `proof` / `test` / `assert`. |
| **`std::` library** | First-party `.gr` modules imported as `"std::strings"`, `"std::lists"`, `"std::maps"`, `"std::encode"`, `"std::url"`, `"std::json"`, `"std::http"`, `"std::io"`, `"std::sql"`, `"std::csv"`, `"std::yaml"`, `"std::html"`. Canonical sources live in [`stdlib/`](stdlib/). |
| **Relational data** | `database`, `Id<T>`, `Table<T>`, relational `query` / `mutation` bodies, joins, and portable Data IR (`grapheme-data/1`, `--emit data-ir`). Runtime uses an in-memory driver or the sqlx adapter; `PolicyGuard` enforces `db.read` / `db.write`. |
| **Self-hosted compiler and linter** | [`compiler/*.gr`](compiler/) implements the lexer, parser, checker, ownership, MIR, C99 codegen, LLVM backend, and linter. `grapheme lint` runs `compiler/lint.gr`. |
| **Native and portable targets** | Interpreter / SDK, C99 (`compiler/codegen.gr`), LLVM 18 IR (`grapheme compile --emit llvm`, `grapheme build --emit llvm\|native`), Stage B Wasm AOT, WASI/WASIX plugins, and `grapheme-wasm`. Native LLVM/C99 do not execute HTTP, SQL, or host IO. |
| **Editor tooling** | `grapheme-lsp` and [`extensions/grapheme-vscode`](extensions/grapheme-vscode): diagnostics, hover, completions, go-to-definition, `std::` imports, mounted catalogs, and syntax-extension tokens with zero user-code execution. |

```bash
grapheme compile examples/hello-world.gr --emit mir
grapheme compile examples/view-counter.gr --emit view-ir --json
grapheme compile billing.gr --emit data-ir --json
grapheme compile billing.gr --emit ext-ir --json
grapheme build native.gr --emit llvm
grapheme verify .
grapheme test .
grapheme session examples/view-counter.gr --mount --invoke Increment
```

`grapheme compile --emit llvm` and `grapheme build --emit llvm|native` target statement-body programs the native backends accept. Pipeline files that use `|>` stay on the interpreter / artifact path.

### `std::` import

```gr
import { StartsWith } from "std::strings"
import { First } from "std::lists"

query Check() -> Bool {
  let ok = StartsWith(s: "grapheme", prefix: "graph")
  let head = First(items: [10, 20]) ?? 0
  return ok && head == 10
}
```

There is no prelude. Host facades (`std::http`, `std::io`, `std::sql`) still go through `PolicyGuard`. See [`stdlib/README.md`](stdlib/README.md).

### Relational query

```gr
enum ClaimStatus {
    Pending,
    Approved,
    Rejected,
}

struct Patient {
    id: Id<Patient>
    name: String
}

struct Claim {
    id: Id<Claim>
    patient: Id<Patient>
    status: ClaimStatus
    revision: Int
}

database Billing {
    patients: Table<Patient> key id
    claims: Table<Claim> key id
    relation claims.patient -> patients.id
}

query Pending(patientId: Id<Patient>) on Billing -> [Claim] {
    from claim in claims
    where claim.patient == $patientId
       && claim.status == Pending
    order by claim.id
    take 100
    select claim
}
```

Compile with `grapheme compile billing.gr --emit data-ir --json`. Design notes: [`docs/internal/rfc/rfc-0018-data-ir-v1.md`](docs/internal/rfc/rfc-0018-data-ir-v1.md).

## What You Can Build

| Area | Capabilities in Grapheme |
| --- | --- |
| **Governed workflows** | Explicit control flow (`if`, `match`, `@loop`, `@retry`, `@timeout`), typed state machines (`transition`), statement bodies, executable `$param` callables, tagged ambient vars (`using`), and policy-scoped `http`, `sql`, `smtp`, `secrets`, `tcp`, `memory`, Polars `data`, `media`, and Wasm plugins. |
| **Renderer-free reactive UI** | Reactive `state` stores, pure `view` trees with typed parameters and `slot`s, `const`, adaptive `theme` tokens (`dark {}`), named `style {}` blocks, responsive `below(px)` rules, fluid CSS lengths, `visible`, and `glyph` with `expose` compiled to View IR (`grapheme-ui/2`). |
| **First-class data** | `database` schemas, typed relational queries and mutations, Data IR, in-memory and sqlx drivers, and fail-closed `db.read` / `db.write` policy. |
| **External capabilities and syntax** | `grapheme.capability/v1` packages, `grapheme install\|update\|remove`, project templates, `syntax.gr` / `SyntaxCatalog`, Extension IR, and sandboxed `verify with` hooks. |
| **Portable execution** | Native Rust runtime, C99/LLVM emit, sandboxed WASI/WASIX modules, Stage B Wasm AOT containers, headless `grapheme session`, and `grapheme-wasm` in the browser. |
| **Editor and SDK tooling** | `grapheme-lsp`, the VS Code extension, and the embeddable Rust SDK (`grapheme-sdk`, `slim` and `full` profiles). |

## Code Examples

### Guarded workflow with explicit state transitions

```gr
struct Release {
  service: String
  step: Float
  status: String
}

glyph Main { Rollout }

query Rollout on Any -> Release {
  Release { service: "checkout", step: 0.0, status: "ramping" }
  |> Ramp
}

iterator Ramp on Release -> Release @core_default @loop(max: 10, merge: "replace") {
  match $state.status {
    case complete => return
    default => Advance
  }
}

mutation Advance on Release -> Release @core_default {
  inc_field(field: "step")
  |> if $state.step >= 3.0 then set { status: "complete" } else set { status: "ramping" }
}
```

### Reactive UI with adaptive theme, responsive styles, and a typed server action

```gr
theme SiteTheme {
  paper: "#f5f2ea"
  ink: "#1f3528"
  dark {
    paper: "#141a16"
    ink: "#ece8df"
  }
}

state PostState {
  current_slug: String = "untitled"
  likes: Int = 0
}

mutation Load($slug: String) on PostState {
  apply { current_slug: $slug }
}

mutation Like on PostState {
  apply { likes: $likes + 1 }
}

task SaveLike on PostState {
  serve.action(name: "Like")
}

view PostView on PostState {
  Column(gap: 16) {
    style {
      padding: 2rem
      max: { width: 720 }
      fill: SiteTheme.paper
      color: SiteTheme.ink
      below(720) { padding: 1rem }
    }
    heading: Text("Post: {$current_slug}") { style { size: clamp(1.4rem, 3vw, 2rem), weight: bold } }
    like_btn: Button(label: "Likes: {$likes}") { on click: SaveLike }
  }
}

glyph PostPage on PostState theme SiteTheme {
  expose Like
  PostView
}
```

## Capabilities

A capability is a versioned package described by `capability.json` with `"$schema": "grapheme.capability/v1"`. The CLI, compiler, LSP, and runtime load the same manifest. Core never hard-codes a framework.

A package can declare:

- `runtime.kind`: `gr`, `wasm`, `hybrid`, or `native`
- `compiler.element_catalog`, `compiler.modules`, `compiler.syntax_source`, `compiler.syntax_catalog`, `compiler.verifier_wasm`
- `cli.command` for a mounted subcommand such as `serve`
- `grants.requires` — host primitives the package needs
- `templates` for `grapheme new` / `grapheme <cap> init`

Projects grant the minimum host scope in `grapheme.toml`. Every ungranted call fails closed with a structured refusal.

```toml
[project]
name = "my-site"

[capabilities.serve]
version = "0.6.0"
allow = [
  "net.listen:127.0.0.1:*",
  "fs.read:./",
  "fs.watch:./routes",
  "fs.watch:./public",
  "compiler.compile",
]
```

Remote installs (`https://`, `github:`, named registry packages) fail closed unless a SHA-256 digest is verified. Local installs record the digest in `grapheme.lock` or `~/.grapheme/capabilities/lock.toml`.

### Reference packages in this repo

| Path | Role |
| --- | --- |
| [`capabilities/api/`](capabilities/api/) | Reference `api` web-framework syntax (`syntax api on Store`). Requires `net.http.serve`. `verify with check_api` enforces fail-closed route auth, path binds, and error maps. Runtime routing lives in `grapheme_runtime::ApiRouter`. |
| [`capabilities/mcp/`](capabilities/mcp/) | Reference `mcp` projection (`syntax mcp on Store \| Database`) that exposes queries and mutations as MCP tools, resources, and prompts. |
| [`capabilities/isa/`](capabilities/isa/) | `isa` machine-code syntax (`syntax isa`). `verify with check_isa` checks register maps, encodings, and ABI roles. A pure-Grapheme IR, two-pass assembler, table-driven x86_64 and aarch64 encoders, and a machine-parameterized static ELF64 emitter build Linux binaries from `grapheme-ext/1`. |

Mount them from a checkout:

```toml
[capabilities.api]
source = "./capabilities/api"
allow = ["net.http.serve"]

[capabilities.mcp]
source = "./capabilities/mcp"
```

```bash
grapheme compile billing.gr --emit ext-ir --json
```

Full manifest, lockfile, and grant rules: [`docs/capabilities.md`](docs/capabilities.md).

## Declarative syntax extensions

RFC-0021 lets a capability add first-class syntax without changing the core grammar and without running user code in the editor.

1. **Author `syntax.gr`.** Only `syntax`, `block`, and `const` declarations are allowed. v1 locks one outer envelope: `<kw> <Name> [on <Target>] [<header>…] { … }` with `clause`, `prop`, and `map` bodies.
2. **Compile a `SyntaxCatalog` (`grapheme-syntax/1`).** The compiler prechecks the catalog (`SYN001`–`SYN008`) and fails closed on native keyword collisions, cross-capability collisions, and ambiguous clause starters.
3. **Discover the catalog.** Project-local `syntax.gr` at the project root, `[project] syntax = "syntax.gr"` in `grapheme.toml`, `--syntax file.gr|file.json`, or a mounted capability's `compiler.syntax_source` / `compiler.syntax_catalog`.
4. **Lower Extension IR.** User declarations type-check against the catalog and emit `grapheme-ext/1`. Inspect with `grapheme compile <file.gr> --emit ext-ir --json`.
5. **LSP with zero execution.** Highlighting, completions, hover, go-to-definition, rename, and structural diagnostics come from the catalog only.
6. **Optional `verify with <fn>`.** Domain checks run after lowering. If the capability declares `compiler.verifier_wasm`, the CLI executes that module in a zero-grant WASI sandbox (`grapheme-ext-verify/1`). The reference `api` package uses the built-in `check_api` verifier when no Wasm module is declared.

```gr
syntax api on Store {
    header at <base_path: String>?
    clause expose <op: Query | Mutation> as <method: get | post | put | patch | delete> <path: String> block Route
    verify with check_api
}
```

```gr
api BillingApi on Billing at "/v1" {
    expose Health as get "/health" {
        access public
    }
}
```

Normative schemas: [`capabilities/api/syntax.gr`](capabilities/api/syntax.gr), [`capabilities/mcp/syntax.gr`](capabilities/mcp/syntax.gr), [`capabilities/isa/syntax.gr`](capabilities/isa/syntax.gr). Design: [`docs/internal/rfc/rfc-0021-syntax-extensions-v1.md`](docs/internal/rfc/rfc-0021-syntax-extensions-v1.md).

## How to extend Grapheme

### Add a capability

1. Create a directory with `capability.json` (`"$schema": "grapheme.capability/v1"`), a runtime entry (`entry.gr` and/or a `.wasm` module), and any catalogs the compiler should load.
2. Declare required host grants in `grants.requires`.
3. Mount it in the consuming project's `grapheme.toml` with `source` (local) or install it with `grapheme install`.
4. Grant only the host primitives the package needs under `allow`.
5. Confirm discovery with `grapheme capabilities list`.

Minimal local package:

```json
{
  "$schema": "grapheme.capability/v1",
  "id": "audit",
  "version": "0.1.0",
  "runtime": { "kind": "gr", "entry_gr": "entry.gr" },
  "compiler": { "modules": [] },
  "grants": { "requires": [] }
}
```

Working references: [`capabilities/api/capability.json`](capabilities/api/capability.json), [`capabilities/mcp/capability.json`](capabilities/mcp/capability.json). Spec: [`docs/capabilities.md`](docs/capabilities.md).

### Declare custom syntax

1. Add `syntax.gr` with `syntax` / `block` declarations. Keep `syntax.gr` free of runtime `query` / `mutation` bodies.
2. Point the capability manifest at it:

```json
"compiler": {
  "syntax_source": "syntax.gr",
  "modules": []
}
```

3. Mount the capability, then compile a user file that uses the new keyword:

```bash
grapheme compile app.gr --emit ext-ir --json
```

For a project-local experiment without a package, put `syntax.gr` at the project root or pass `--syntax syntax.gr`.

### Add a WASI verifier (optional)

1. Add `verify with check_audit` (or another function name) to the `syntax` declaration.
2. Ship a WASI Preview 1 module and declare it:

```json
"compiler": {
  "syntax_source": "syntax.gr",
  "verifier_wasm": "verifier.wasm",
  "modules": []
}
```

3. The verifier receives `grapheme-ext-verify/1` JSON and returns `{ "diagnostics": [ ... ] }`. Error diagnostics fail the compile. The sandbox grants no host capabilities.

The CLI test `cli_executes_mounted_capability_verifier_wasm_in_zero_grant_sandbox` in [`crates/grapheme-cli/tests/api_and_mcp_e2e.rs`](crates/grapheme-cli/tests/api_and_mcp_e2e.rs) is the executable reference for this path.

## Package and capability commands

```bash
grapheme install serve                           # Install official capability (SHA-256 verified)
grapheme install github:owner/repo@tag           # Install from GitHub Releases
grapheme install ./capabilities/api --local      # Install from a local checkout into .grapheme/
grapheme update serve                            # Update and refresh lockfile digest
grapheme remove serve                            # Remove installed package
grapheme new my-site --template fullstack        # Scaffold from an installed capability template
grapheme new --list-templates                    # List available templates
grapheme capabilities list                       # Inspect project and global capabilities
grapheme --help                                  # Lists built-in and mounted capability commands
```

## Runtime policy controls

Environment allow-lists for built-in host capabilities:

- `GRAPHEME_ALLOWED_HTTP_DOMAINS`
- `GRAPHEME_ALLOWED_SQL_CONNECTIONS`
- `GRAPHEME_ALLOWED_SURREAL_CONNECTIONS`
- `GRAPHEME_ALLOWED_TCP_TARGETS`
- `GRAPHEME_ALLOWED_SMTP_DOMAINS`
- `GRAPHEME_ALLOWED_SECRETS`

Runtime tuning:

- `GRAPHEME_HOME` (default `~/.grapheme` for global capability installs and lockfile)
- `GRAPHEME_CAPABILITY_PATH` (extra path-list of capability search directories)
- `GRAPHEME_WASIX_CACHE_MAX_MODULES` (default `8`)
- `GRAPHEME_RUNTIME_TIMING` (`1` or `true`)
- `GRAPHEME_RUNTIME_MAX_STEPS` / `GRAPHEME_RUNTIME_MAX_CALL_DEPTH` (`none` or `unbounded` to disable)

## Workspace and ecosystem

| Path / Repo | Role |
| --- | --- |
| [`compiler/`](compiler/) | Self-hosted Grapheme compiler and linter (`lint.gr`, `llvm.gr`, `codegen.gr`, …) |
| [`stdlib/`](stdlib/) | Canonical `std::` library sources |
| [`capabilities/api/`](capabilities/api/) | Reference API syntax capability |
| [`capabilities/mcp/`](capabilities/mcp/) | Reference MCP projection capability |
| [`capabilities/isa/`](capabilities/isa/) | ISA / machine-code syntax, assembler, and ELF64 emitter |
| [`crates/grapheme-compiler`](crates/grapheme-compiler) | Stage 0 parser, type checker, syntax/data/view lowering, embedded stdlib |
| [`crates/grapheme-artifact`](crates/grapheme-artifact) | MIR artifact envelope, View IR, Data IR, Extension IR |
| [`crates/grapheme-signatures`](crates/grapheme-signatures) | Typed module signature specs and effect metadata |
| [`crates/grapheme-stdlib`](crates/grapheme-stdlib) | Rust host stdlib (`core`, `json`, `http`, `sql`, `data`, `media`, …) |
| [`crates/grapheme-runtime`](crates/grapheme-runtime) | Execution engine, `StoreSession`, `PolicyGuard`, capability mount loader, ApiRouter, Wasix host |
| [`crates/grapheme-aot-container`](crates/grapheme-aot-container) | Stage B Wasm AOT workflow container |
| [`crates/grapheme-wasm`](crates/grapheme-wasm) | WASI runtime-in-Wasm binary |
| [`crates/grapheme-sdk`](crates/grapheme-sdk) | Embeddable Rust SDK (`slim` and `full` feature profiles) |
| [`crates/grapheme-cli`](crates/grapheme-cli) | `grapheme` CLI (`run`, `compile`, `build`, `session`, `lint`, `verify`, `test`, `install`, …) |
| [`crates/grapheme-lsp`](crates/grapheme-lsp) | Language server with mounted catalog and syntax-extension support |
| [`extensions/grapheme-vscode`](extensions/grapheme-vscode) | VS Code extension |
| [`EntasisLabs/grapheme-ui`](https://github.com/EntasisLabs/grapheme-ui) | Companion UI repo: HTML hydrator, `serve` capability, native [`rndr`](https://github.com/EntasisLabs/rndr) bridge |

## Building from source (contributors)

Requires Rust **1.95+** (edition 2024; see `rust-toolchain.toml`) and the `wasm32-wasip1` target:

```bash
rustup target add wasm32-wasip1
cargo check --workspace
cargo run -- parse examples/hello-world.gr
cargo run -- run examples/hello-world.gr
cargo run -- session examples/view-counter.gr --mount --invoke Increment
cargo run -- lint compiler/lint.gr --deny warnings
./scripts/docs-smoke-checks.sh
```

The default `grapheme` CLI stays headless. Build with `cargo build -p grapheme-cli --features ui` to link `grapheme-ui` and open native windows via `grapheme run` / `grapheme dev`.

## Documentation

- **Start here:** [docs/README.md](docs/README.md) · [Why Grapheme](docs/why-grapheme.md) · [Quickstart](docs/quickstart.md) · [Language Tour](docs/language-tour.md) · [Stdlib](stdlib/README.md)
- **Specs and guides:** [Language and UI Spec](docs/SPEC.md) · [External Capabilities and Packages](docs/capabilities.md) · [Playbooks](docs/playbooks.md) · [Tutorials](docs/tutorials/README.md)
- **0.16.1 design RFCs:** [RFC-0018 Data IR](docs/internal/rfc/rfc-0018-data-ir-v1.md) · [RFC-0019 stdlib](docs/internal/rfc/rfc-0019-grapheme-stdlib-v1.md) · [RFC-0021 syntax extensions](docs/internal/rfc/rfc-0021-syntax-extensions-v1.md)
- **Embedders and operators:** [SDK Guide](docs/internal/sdk.md) · [SDK Feature Flags](docs/internal/sdk-feature-flags.md) · [Runtime Policy](docs/internal/runtime-policy.md) · [CLI](docs/internal/cli.md) · [LSP Quickstart](docs/internal/lsp/quickstart.md) · [Troubleshooting](docs/internal/troubleshooting.md)

## Website (`grapheme-lang.org`)

**[https://grapheme-lang.org/](https://grapheme-lang.org/)** is written in Grapheme and built by [EntasisLabs/grapheme-ui](https://github.com/EntasisLabs/grapheme-ui) (`scripts/site-build.sh`), including the in-browser hero runner, `/playground` powered by `grapheme-wasm`, and `/docs/*` pages published via `.github/workflows/pages-site.yml`.

## License

Apache-2.0. See [LICENSE](LICENSE).

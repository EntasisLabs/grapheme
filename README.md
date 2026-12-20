# Grapheme

**A typed, capability-governed language and runtime for workflows, reactive UIs, and full-stack applications.**

[Website & Playground](https://grapheme-lang.org) · [Documentation](docs/README.md) · [Capabilities & Packages](docs/capabilities.md) · [Language Spec](docs/SPEC.md) · [Changelog](CHANGELOG.md) · [Releases](https://github.com/EntasisLabs/grapheme/releases)

---

Write programs in `.gr`, compile them into verified MIR artifacts, and execute them under explicit, fail-closed capability policies — across native hosts, sandboxed WASI/WASIX modules, Stage B AOT containers, and the browser.

Grapheme core stays **renderer-free and domain-agnostic**. Reactive UI primitives (`state`, `view`, `style`, `theme`, `glyph`) compile to portable View IR data in core, while domain toolkits — like [`serve`](https://github.com/EntasisLabs/grapheme-ui/tree/main/capabilities/serve) for full-stack SSR sites or [`grapheme-ui`](https://github.com/EntasisLabs/grapheme-ui) for native desktop rendering — mount cleanly as external capabilities (`grapheme.capability/v1`) without bloating the language core.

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

### 1. Build and serve a full-stack site (zero Rust/Wasm toolchain required)

Install the prebuilt `serve` external capability, scaffold a project, and start the dev server:

```bash
grapheme install serve
grapheme serve init my-site --template fullstack   # or --template starter
grapheme serve my-site --dev
```

Out of the box you get file-based routing (`routes/index.gr`, `routes/posts/[slug].gr`, `routes/404.gr`), single-pass per-request SSR, a bundled slim MIR hydrator (`/_gr/pkg/hydrate_slim.js`), async SPA navigation, typed async server actions (`POST /_gr/action/<name>`) enforced by CSRF + glyph `expose` + `PolicyGuard`, and dev-mode live reload (`/_gr/hmr`). Run `grapheme serve my-site` (without `--dev`) for production mode with HMR disabled.

### 2. Run a governed workflow

```bash
grapheme examples init --out .
grapheme run examples/main.gr
grapheme compile examples/main.gr --emit artifact
```

Every host capability (`http`, `sql`, `smtp`, `secrets`, `tcp`, `fs`, `net`) fails closed unless explicitly allowed:

```bash
GRAPHEME_ALLOWED_HTTP_DOMAINS=example.com \
  grapheme run examples/http-get.gr --native-modules
```

## What You Can Build

| Area | Capabilities in Grapheme |
| --- | --- |
| **Governed workflows** | Explicit control flow (`if`, `match`, `@loop`, `@retry`, `@timeout`), typed state machines (`transition`), statement bodies (`let`, `throws`, `fail`, `?`), executable `$param` callables, tagged ambient vars (`using`), and policy-scoped `http`, `sql`, `smtp`, `secrets`, `tcp`, `memory`, Polars `data`, `media`, and Wasm plugins. |
| **Renderer-free reactive UI** | Reactive `state` stores, pure `view` trees with typed parameters and `slot`s, `const`, adaptive `theme` tokens (`dark {}`), named `style {}` blocks, responsive `below(px)` rules, fluid CSS lengths (`rem`, `em`, `vw`, `vh`, `ch`, `clamp`, `min`, `max`), `visible`, and `glyph` with `expose` compiled to View IR (`grapheme-ui/2`). |
| **External capabilities & packages** | Generic `grapheme.capability/v1` mount contract and built-in package manager (`grapheme install\|update\|remove`, `grapheme new`, `grapheme <cap> init`, `grapheme capabilities list`) with fail-closed remote SHA-256 verification, lockfiles (`grapheme.lock`), version pinning, and `grapheme.toml` least-privilege `allow` grants. |
| **Portable execution** | Native Rust runtime, sandboxed WASI/WASIX modules, Stage B Wasm AOT containers, headless `grapheme session`, and `grapheme-wasm` running inside the browser (powering [grapheme-lang.org](https://grapheme-lang.org)). |
| **Editor & SDK tooling** | `grapheme-lsp` with automatic mounted capability & element catalog loading (diagnostics, hover, completions), VS Code extension (`extensions/grapheme-vscode`), and embeddable Rust SDK (`grapheme-sdk`). |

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

### Fail-closed capability policy (`grapheme.toml`)

External capabilities declare what host primitives they require; projects explicitly grant the minimum scope in `grapheme.toml` (with no local `source` path needed for installed capabilities):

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

[capabilities.serve.config]
host = "127.0.0.1"
port = 4173
```

Any ungranted call (for example, a server action calling `sql.query` without a `sql` grant, or an unexposed mutation invoked over HTTP) fails closed with a structured refusal diagnostic.

## Package & Capability Commands

```bash
grapheme install serve                           # Install official capability (SHA-256 verified)
grapheme install github:owner/repo@tag           # Install from GitHub Releases
grapheme install ./my-cap --local                # Install from local checkout into .grapheme/
grapheme update serve                            # Update and refresh lockfile digest
grapheme remove serve                            # Remove installed package
grapheme new my-site --template fullstack        # Scaffold from any installed capability template
grapheme new --list-templates                    # List available templates
grapheme capabilities list                       # Inspect project & global capabilities
grapheme --help                                  # Lists built-in + mounted capability commands
```

See [docs/capabilities.md](docs/capabilities.md) for the `grapheme.capability/v1` manifest specification, remote SHA-256 policy, lockfiles, LSP integration, and server-action security boundaries.

## Runtime Policy Controls

Environment allow-lists for built-in host capabilities:

- `GRAPHEME_ALLOWED_HTTP_DOMAINS`
- `GRAPHEME_ALLOWED_TCP_TARGETS`
- `GRAPHEME_ALLOWED_SMTP_DOMAINS`
- `GRAPHEME_ALLOWED_SECRETS`

Runtime tuning:

- `GRAPHEME_HOME` (default `~/.grapheme` for global capability installs & lockfile)
- `GRAPHEME_CAPABILITY_PATH` (extra path-list separated capability search directories)
- `GRAPHEME_WASIX_CACHE_MAX_MODULES` (default `8`)
- `GRAPHEME_RUNTIME_TIMING` (`1` or `true`)
- `GRAPHEME_RUNTIME_MAX_STEPS` / `GRAPHEME_RUNTIME_MAX_CALL_DEPTH` (`none` or `unbounded` to disable)

## Workspace & Ecosystem

| Path / Repo | Role |
| --- | --- |
| [`crates/grapheme-compiler`](crates/grapheme-compiler) | Parser (`.pest`), AST/HIR/MIR lowering, static type & capability verification |
| [`crates/grapheme-artifact`](crates/grapheme-artifact) | Signed/hashed MIR artifact envelope & View IR contracts |
| [`crates/grapheme-signatures`](crates/grapheme-signatures) | Typed module signature specs & effect metadata |
| [`crates/grapheme-stdlib`](crates/grapheme-stdlib) | Standard capability modules (`core`, `json`, `csv`, `yaml`, `html`, `http`, `sql`, `data`, `media`, …) |
| [`crates/grapheme-runtime`](crates/grapheme-runtime) | Execution engine, `StoreSession`, `PolicyGuard`, capability mount loader, Wasix host |
| [`crates/grapheme-aot-container`](crates/grapheme-aot-container) | Stage B Wasm AOT workflow container |
| [`crates/grapheme-wasm`](crates/grapheme-wasm) | WASI runtime-in-Wasm binary (powers browser execution) |
| [`crates/grapheme-sdk`](crates/grapheme-sdk) | Embeddable Rust SDK (`slim` and `full` feature profiles) |
| [`crates/grapheme-cli`](crates/grapheme-cli) | `grapheme` CLI (`run`, `compile`, `build`, `session`, `install`, `new`, `capabilities`, `modules`, mounted commands) |
| [`crates/grapheme-lsp`](crates/grapheme-lsp) | Language Server Protocol implementation with mounted catalog support |
| [`extensions/grapheme-vscode`](extensions/grapheme-vscode) | VS Code extension |
| [`EntasisLabs/grapheme-ui`](https://github.com/EntasisLabs/grapheme-ui) | Companion UI repo: static HTML + slim/full Wasm hydrator, `serve` external capability, and native [`rndr`](https://github.com/EntasisLabs/rndr) bridge |

## Building from Source (Contributors)

Requires Rust **1.95+** (edition 2024; see `rust-toolchain.toml`) and the `wasm32-wasip1` target:

```bash
rustup target add wasm32-wasip1
cargo check --workspace
cargo run -- parse examples/hello-world.gr
cargo run -- run examples/hello-world.gr
cargo run -- session examples/view-counter.gr --mount --invoke Increment
./scripts/docs-smoke-checks.sh
```

Headless CLI vs. desktop UI runner: the default `grapheme` CLI stays headless; build with `cargo build -p grapheme-cli --features ui` to link `grapheme-ui` for opening native windows directly via `grapheme run` / `grapheme dev`.

## Documentation

- **Start here:** [docs/README.md](docs/README.md) · [Why Grapheme](docs/why-grapheme.md) · [Quickstart](docs/quickstart.md) · [Language Tour](docs/language-tour.md)
- **Specs & Guides:** [Language & UI Spec](docs/SPEC.md) · [External Capabilities & Packages](docs/capabilities.md) · [Playbooks](docs/playbooks.md) · [Tutorials](docs/tutorials/README.md)
- **Embedders & Operators:** [SDK Guide](docs/internal/sdk.md) · [SDK Feature Flags](docs/internal/sdk-feature-flags.md) · [Runtime Policy](docs/internal/runtime-policy.md) · [LSP Quickstart](docs/internal/lsp/quickstart.md) · [Troubleshooting](docs/internal/troubleshooting.md)

## Website (`grapheme-lang.org`)

**[https://grapheme-lang.org/](https://grapheme-lang.org/)** itself is written in Grapheme and built by [EntasisLabs/grapheme-ui](https://github.com/EntasisLabs/grapheme-ui) (`scripts/site-build.sh`), including the live in-browser hero runner, interactive `/playground` powered by `grapheme-wasm`, and `/docs/*` pages published via `.github/workflows/pages-site.yml`.

## License

Apache-2.0. See [LICENSE](LICENSE).

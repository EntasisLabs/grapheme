# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.16.1] - 2026-12-31

Every publishable workspace crate is **0.16.1**. Intra-workspace dependency requirements match. The VS Code extension is **0.16.1** (not published to a marketplace).

This hotfix makes statement-body `return` values reach pipeline callers on the VM. Tag `v0.16.1` after merge to publish the patched crates, CLI, LSP, and VS Code extension.

### Added

- **ISA aarch64 target.** `capabilities/isa` now describes Linux aarch64 (`targets/aarch64.gr`), encodes a compiler subset through a table-driven 32-bit bitfield encoder, patches branch and PC-relative relocations, and emits `EM_AARCH64` static ELF64 images alongside the existing x86_64 path.

### Fixed

- **Statement-body `return` values on the VM.** A `query` or other callable with a statement body now publishes its `return` value to `$current`. Pipeline callers therefore receive that value, including tuples returned after capability calls, instead of the last capability result or the previous pipeline state. Early `return` from `if` / `match` is included. The typed store fast path falls back to the interpreter for statement-body functions.
- **Expression-level `|>` on the self-hosted native path.** The self-hosted desugarer now walks every expression, statement, and declaration position, reports invalid pipes as compile errors, and keeps free-function signatures separate from method signatures so a method cannot overwrite a free function of the same name. Native LLVM/C/MIR builds therefore match VM value-threading for `lhs |> Fn(...)`. Associated calls such as `lhs |> Type::Assoc(...)` resolve through the exact `Owner::Method` signature.

### Changed

- **ISA builder programs use `|>`.** Straight-line IR builder chains in `capabilities/isa` are written as expression pipes. `check_isa` is architecture-generic: register bounds follow `arch`, ABI conventions include `aapcs64`, and aarch64 encodings are validated as 32-bit bitfields.
- **aarch64 encoder hardening.** The aarch64 encoder now fails on unknown registers, mismatched operands, out-of-range immediates, illegal `sp`/`xzr` slots, and out-of-range relocations. `add`/`sub`/`mul`/`and`/`orr`/`eor`/`lsl`/`lsr` use the real three-operand forms, and `check_isa` requires each aarch64 opcode to equal the encoding with variable fields zeroed. SP forms for `add`/`sub`/`cmp`/`mov` come from declared ISA encodings, `cmp sp, reg` is supported, and `check_isa` requires `sp` and `xzr` to be register 31.

### Crate versions

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.16.1 |
| `grapheme-stdlib` | 0.16.1 |
| `grapheme-aot-container` | 0.16.1 |
| `grapheme-runtime` | 0.16.1 |
| `grapheme-compiler` | 0.16.1 |
| `grapheme-sdk` | 0.16.1 |
| `grapheme-wasm` | 0.16.1 |
| `grapheme-lsp` | 0.16.1 |
| `grapheme-cli` | 0.16.1 |
| `grapheme-artifact` | 0.16.1 |

## [0.16.0] - 2026-12-26

Every publishable workspace crate is **0.16.0**. Intra-workspace dependency requirements match. The VS Code extension is **0.16.0** (not published to a marketplace).

This is a major feature release covering core data types (RFC-0008), ownership and native layout (RFC-0009), generics, contracts, and loops (RFC-0010–0012), the self-hosted compiler and C99/LLVM native backends (RFC-0013–0016), the self-hosted linter (RFC-0017), first-class relational data (RFC-0018 Phases 1–3), the Grapheme-authored `std::` library with LSP support and compiler dogfooding (RFC-0019), and declarative syntax extensions (RFC-0021 Phases 1–4: `syntax.gr`, Extension IR v1 / `--emit ext-ir`, LSP, sandboxed WASI verify hook, and the reference `api` capability plus `mcp` projection). Publish all ten crates in one pass via `./scripts/publish-crates.sh`, then tag `v0.16.0` to publish prebuilt CLI binaries (6 platforms), `grapheme-lsp` binaries (6 platforms), the VS Code VSIX, and `SHA256SUMS`.

### Added

- **Typed op returns, `core.flat_map`, and `core.map` upgrades (#97).** Pipeline ops now carry typed return shapes through the compiler and LSP. `core.flat_map` is added, and `core.map` accepts richer mapping forms.
- **RFC-0008 core data types (#98, #100, #101).** Slice 1 adds `None`, `T?`, `??` coalesce, and `is None` / `match` narrowing, and removes silent `null`. Slice 2 adds typed `Map<K, V>` and `Set<T>` with deterministic ordering. Slice 3 adds `Char`, `Bytes`, and O(1) UTF-8 string scanning. Slice 4 adds payload enums, recursive types, tuples, and exhaustive `match`.
- **RFC-0009 ownership, borrowing, and native layout (#102, #103).** First-class ownership MIR, `ref` structs, borrow checking, physical COW, CFG MIR, an independent MIR verifier, and native layout rules for later C99/LLVM backends.
- **RFC-0010 parametric generics v1 (#104).** Structural bounds, inference, and monomorphization for generic functions and types.
- **RFC-0011 contracts, signs, and contract proofs (#105).** `sign` / `on` blocks, `@sign` derives, and proof integration for contract obligations.
- **RFC-0012 loops and match ergonomics (#106).** `while` / `loop` / `for`, `@max(n)` bounds, `break` / `continue`, and richer `match` forms.
- **RFC-0013 self-hosted compiler (#107, #108, #109, #110).** Grapheme-authored lexer, recursive-descent Pratt parser, type checker, ownership checker, CFG MIR lowering, C99 native codegen with a COW runtime, and a fixed-point self-hosting bootstrap.
- **RFC-0014 sized primitives, bitwise operators, and `as` casts (#111).** Controllable integer/float widths, wrapping/saturating/checked arithmetic, bitwise ops, and explicit `as` casts on Stage 0 (Rust) and Stage 1 (self-hosted) paths.
- **RFC-0015 unboxed LLVM backend (#112, #113, #114).** Self-hosted LLVM 18 IR (`compiler/llvm.gr`) with unboxed scalars/structs/optionals, tagged enums and recursive ADTs, COW collections, monomorphized generics, a 3-stage byte-for-byte fixed-point bootstrap, and CLI `--emit=llvm` / `--emit=native`.
- **RFC-0016 deterministic ARC (#116).** Scope-exit drop lowering and a bounded-memory native runtime for the LLVM path.
- **RFC-0017 self-hosted linter (#117, #118).** `compiler/lint.gr` and `grapheme lint`, plus a permanent zero-findings gate across `compiler/*.gr`.
- **RFC-0018 first-class data (#119, #120, #124, #125).** Phase 1 adds `database` / `Id<T>` / relational `query` and `mutation` bodies and portable `grapheme-data/1` IR (`--emit data-ir`). Phase 2 executes plans through a `DataDriver` and a deterministic in-memory driver; `test` blocks can seed tables with `given`; each relational op records `db.read:<DB>.<table>` / `db.write:<DB>.<table>`. Phase 3 adds a pluggable sqlx adapter (parameterized Postgres `$1` and SQLite `?1`, including inner and left join), an external `grapheme.capability/v1` data hook, fail-closed `PolicyGuard` `db.read` / `db.write`, and LSP tokens/hover/completions for tables and columns.
- **RFC-0019 Grapheme stdlib written in Grapheme (#122, #126, #127, #128, #129, #131, #133, #134).** Design RFC plus Stages 1–6: `std::` load path and multi-file drivers; pure strings/lists/maps; `std::encode`, `std::url`, and `std::json`; typed HTTP, IO, and SQL wrappers; `std::csv`, `std::yaml`, and `std::html`; LSP import/completion/goto for `std::`; and compiler dogfooding so `compiler/*.gr` imports `std::`.
- **RFC-0021 declarative syntax extensions (#135, #136, #137, #139, #140).** Design RFC plus Phases 1–4: `syntax.gr` parser, `SyntaxCatalog` (`grapheme-syntax/1`), and fail-closed precheck (`SYN001`–`SYN008`); `ext_def` lowering, Extension IR v1 (`grapheme-ext/1`), and `grapheme compile --emit ext-ir`; LSP highlighting, completions, hover, and diagnostics from the catalog with zero user-code execution; sandboxed WASI `verify with` hook; reference `api` capability (`capabilities/api`) and `mcp` projection (`capabilities/mcp`).
- **Native `throws` / `?` and structural list equality (#130).** C99 and LLVM backends lower error propagation and structural list equality.

### Fixed

- **Imported relational bodies and Data IR review bugs (#120 follow-ups).** Preserve signed sized-int literals, keep declared types for defaulted query parameters, require foreign-key targets to be table primary keys, exclude relational bodies from workflow entrypoint ambiguity, rewrite imported type/enum references, record `DataMutation` writes as effectful in purity proofs, and stop rewriting bare relational symbols as imported constants.
- **sqlx mutation rollback and quieter test asserts (#125).** Roll back sqlx mutations when `returning one` traps, and stop printing SQL and driver errors in test asserts.
- **JSON exponent parsing and UTF-8 decode (#128).** Keep exponent digits out of the JSON mantissa and restore full UTF-8 decode in Stage 3 helpers.
- **LLVM payload-enum equality and error ARC (#132).** Outline recursive payload-enum equality into LLVM helpers, clean up error ARC, and use a thread-local error channel.
- **`run:` entry-name length guards.** Keep `StartsWith` length checks on native `run:` entry names.
- **LSP `std::` imports (#133).** Replace `std::` import prefixes in completions and cache stdlib goto files.
- **RFC-0021 review hardening (#136, #137, #139, #140).** Syntax catalog and Extension IR review bugs, lexer `=>` / `->` punctuation, LSP syntax-extension editor support, and Phase 4 verifier sandbox, API router, and mount checks.
- **`grapheme-compiler` crate packaging.** Vendor the RFC-0019 `.gr` library into `crates/grapheme-compiler/stdlib/` so `cargo package` / `cargo publish` verification can embed `std::` modules without reading repo-root files outside the crate.

### Crate versions

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.16.0 |
| `grapheme-stdlib` | 0.16.0 |
| `grapheme-aot-container` | 0.16.0 |
| `grapheme-runtime` | 0.16.0 |
| `grapheme-compiler` | 0.16.0 |
| `grapheme-sdk` | 0.16.0 |
| `grapheme-wasm` | 0.16.0 |
| `grapheme-lsp` | 0.16.0 |
| `grapheme-cli` | 0.16.0 |
| `grapheme-artifact` | 0.16.0 |

## [0.15.0] - 2026-12-22

Every publishable workspace crate is **0.15.0**. Intra-workspace dependency requirements match. The VS Code extension is **0.15.0** (not published to a marketplace).

This is a major feature release introducing static `proof` verification (`grapheme verify`) and native `test` / `assert` / `forall` / `fuzz` blocks (`grapheme test`), multi-file modules and imports (`./`, `../`, `@/`), three major stdlib waves (`http`, `url`, `encode`, `json.stringify`, `regex`, `time.sleep`, `env`, native host `io`, `csv.stringify`, `yaml.stringify`, `html.select`, `core.uuid`, and expanded `core` math/collections/strings), and Cargo/Roslyn-grade `grapheme-lsp` and VS Code polish. Publish all ten crates in one pass via `./scripts/publish-crates.sh`, then tag `v0.15.0` to publish prebuilt CLI binaries (6 platforms), `grapheme-lsp` binaries (6 platforms), the VS Code VSIX, and `SHA256SUMS`.

### Added

- **Static `proof` verification & `grapheme verify` (#93, #94).** Added first-class `proof <Name> on <Target> { ... }` blocks and `grapheme verify` CLI checking effect/capability bounds (`pure`, `forbids`, `allows_only`), error bounds (`never_throws`, `throws_only`), termination (`terminates`), state-machine safety (`no_dead_states`, `all_transitions_valid`, `reachable`, `never`), store `invariant`s, and path-sensitive `requires`/`ensures` contracts. Phase 2 adds relational pre-state `old.<field>` / `old(expr)` reasoning, exact affine conservation proofs (`LinearForm`), multi-pass cross-function contract composition, and live editor proof diagnostics + CodeLens badges (`✓` / `✗` / `?`).
- **Native `test`, `assert`, `forall`, and `fuzz` testing (`grapheme test`) (#93, #94).** Added inline runtime `assert <expr> [, "message"]` (which also feeds static proof facts) and `test <Name> [on <Target>] { ... }` blocks with capability `mock`/`deny`, store `given` overrides, `run(...)`, `refused`/`called` predicates, property-based `forall x in <domain>` with automatic shrinking on failure, and deterministic `fuzz N steps [seed: S]` store random walks checking invariants at every step.
- **Multi-file modules & imports (#92).** Added full module loading for named (`import { Foo, Bar as Baz } from "./mod.gr"`), namespace (`import ns from "./mod.gr"`), and project-root (`"@/lib/helper.gr"`) imports across all definition kinds (`query`, `mutation`, `task`, `state`, `struct`, `enum`, `error`, `view`, `style`, `theme`, `const`), with `private` visibility enforcement, cycle detection, and LSP unsaved-buffer overlay resolution.
- **Stdlib Batch 1 — `http` upgrades, `url`, `encode`, and `json.stringify` (#89).** Upgraded `http` with encoded query `params`, `headers`, `auth`, `timeout_ms`, and `put`/`patch`/`delete`/`head`/`request`; added `url.{encode, decode, query_stringify, query_parse, build, parse}`, `encode.{base64, base64_decode, hex, hex_decode, sha256, hmac_sha256}`, and `json.stringify`.
- **Stdlib Batch 2 — expanded `core`, `regex`, and `time.sleep` (#90).** Expanded `core` with math, collection, string, and cast operations; added `regex.{test, find, find_all, replace, split}` and `time.sleep`.
- **Stdlib Batch 3 — policy-gated `env` & native host `io`, `csv.stringify`, `yaml.stringify`, `html.select`, and `core.uuid` (#91).** Added fail-closed `env.{get, require, has, list}`, native host `io.{read_text, write_text, append_text, list_dir, exists, stat, mkdir, remove}`, `csv.stringify`, `yaml.stringify`, `html.select` (CSS selectors), and RFC 9562 `core.uuid` (v4/v7).
- **Cargo/Roslyn-grade LSP & VS Code polish (#95).**
  - *Diagnostics & Quick Fixes:* Humanized parse errors (no raw Pest ASCII art), full-token span underlines, Levenshtein *"did you mean ...?"* hints, structured diagnostic codes, one-click Quick Fixes (missing stdlib imports, typo replacements, `$param` fixes), and Refactor actions to scaffold `proof` and `test` blocks.
  - *Context-aware autocomplete:* Scoped completions for top-level declarations, import paths & `{ named }` members, type/target positions, `proof {}` + `old.<field>`, `test {}`, `view {}` + mounted `ElementCatalog`, `style {}`, `transition -> <Variant>`, unused named-arg keys, and imported `.gr` namespaces, with expanded trigger characters (`.`, `:`, `(`, `"`, `$`, `>`).
  - *Syntax highlighting & navigation:* Single-pass, strictly monotonic, string-aware semantic tokenizer (fixing `"https://..."` URL splitting and overlapping spans) with 14 token types, `{...}` interpolations, fluid lengths, and upgraded TextMate grammar; richer hover (user symbols, store fields, proof/test keywords), named-parameter signature help, full Document Symbols, and cross-file Go-to-Definition.
  - *VS Code UX:* Wired CodeLens (`grapheme.verifyProof` / `grapheme.runTest` via `vscode.ProcessExecution`), editor title/context runner buttons (`Verify`, `Test`, `Run`, `Restart LSP`), status bar quick menu, `grapheme.cli.binaryPath` setting, `**/grapheme.toml` watcher, `semanticTokenScopes`, and folding/indentation rules.

### Crate versions

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.15.0 |
| `grapheme-stdlib` | 0.15.0 |
| `grapheme-aot-container` | 0.15.0 |
| `grapheme-runtime` | 0.15.0 |
| `grapheme-compiler` | 0.15.0 |
| `grapheme-sdk` | 0.15.0 |
| `grapheme-wasm` | 0.15.0 |
| `grapheme-lsp` | 0.15.0 |
| `grapheme-cli` | 0.15.0 |
| `grapheme-artifact` | 0.15.0 |

## [0.14.1] - 2026-12-21

Every publishable workspace crate is **0.14.1**. Intra-workspace dependency requirements match. The VS Code extension is **0.14.1** (not published to a marketplace).

This is a compatible patch of 0.14.0 that switches the WASI/Wasm backend to Wasmtime for full native Windows x64 and ARM64 support (including `grapheme serve`), adds the pure-Rust UTC `time` stdlib module (`time.{now, unix, parse, format, add, diff}`), adds policy-gated filesystem write host primitives (`fs.write_file`, `fs.write_base64`), and fixes parameterized views and `slot`s in `compiler.eval_store`. Publish all ten crates in one pass via `./scripts/publish-crates.sh`, then tag `v0.14.1` to publish prebuilt CLI binaries (6 platforms), `grapheme-lsp` binaries (6 platforms), the VS Code VSIX, and `SHA256SUMS`.

### Added

- **Pure-Rust UTC `time` stdlib module (`import time from "grapheme/time"`) (#88).** Added always-on, zero-dependency `time.now`, `time.unix` (`s`, `ms`, `us`, `ns`), `time.parse` (ISO 8601 / RFC 3339 dates, datetimes, fractional seconds, timezone offsets, and epoch values), `time.format` (Unicode `yyyy-MM-dd` / `HH:mm:ss` and `strftime` `%Y-%m-%d` tokens), `time.add` (`weeks`, `days`, `hours`, `minutes`, `seconds`, `ms`), and `time.diff` across `grapheme-signatures`, `grapheme-stdlib`, `grapheme-runtime`, `grapheme-sdk`, and `grapheme-lsp` (native, `wasm32-wasip1`, and `wasm32-unknown-unknown`).
- **Policy-gated `fs.write` host primitives and `fs.*` pass-through (#85).** Added `fs.write_file` and `fs.write_base64` (gated fail-closed by `fs.write:<path>` in `PolicyGuard`, creating missing parent directories inside the allowed root and canonicalizing the deepest existing ancestor for non-existent targets) plus optional `pass: Any` passthrough across host `fs.*` primitives so `.gr` build workflows (including `grapheme-lang.org`'s Python-free build) can read, compile, and write outputs safely.

### Fixed

- **Native Windows x64 & ARM64 WASI/Wasm execution via Wasmtime (#86, #88).** Replaced `wasmer` / `wasmer-wasix` in `grapheme-runtime`'s `WasixBackend` with `wasmtime 48.0` + `wasmtime-wasi 48.0` (WASI Preview 1, MSRV 1.95), enabling native Cranelift JIT execution of `.wasm` capabilities (such as `grapheme serve` / `serve_ssr.wasm`) and Stage B AOT containers across Linux, macOS, Windows x64 (`x86_64-pc-windows-msvc`), and Windows ARM64 (`aarch64-pc-windows-msvc`), with CI coverage on `windows-latest`.
- **Parameterized views and slots in `compiler.eval_store` (#85).** Resolved `(glyph, store)` directly from compiled MIR `ui_glyphs` instead of calling `session.mount()` on unexpanded host views, allowing `grapheme serve` and `grapheme site-build` pages to use view parameters and `slot`s.

### Changed

- **README & GitHub Pages workflow (#84, #85).** Refreshed `README.md` for `0.14` (governed workflows, reactive UI, external capabilities, and `grapheme install serve`), and updated `.github/workflows/pages-site.yml` to build the `grapheme` CLI and include `wasm32-wasip1` for the Grapheme-driven site build.

### Crate versions

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.14.1 |
| `grapheme-stdlib` | 0.14.1 |
| `grapheme-aot-container` | 0.14.1 |
| `grapheme-runtime` | 0.14.1 |
| `grapheme-compiler` | 0.14.1 |
| `grapheme-sdk` | 0.14.1 |
| `grapheme-wasm` | 0.14.1 |
| `grapheme-lsp` | 0.14.1 |
| `grapheme-cli` | 0.14.1 |
| `grapheme-artifact` | 0.14.1 |

## [0.14.0] - 2026-12-20

Every publishable workspace crate is **0.14.0**. Intra-workspace dependency requirements match. The VS Code extension is **0.14.0** (not published to a marketplace).

`grapheme-cli`'s optional `ui` feature remains on `grapheme-ui` **0.5.0** (which requires `^0.13.0`) until `grapheme-ui` publishes a release depending on `0.14.0`. Publish all ten crates in one pass via `./scripts/publish-crates.sh` (`grapheme-signatures`, `grapheme-artifact`, `grapheme-stdlib`, `grapheme-aot-container`, `grapheme-runtime`, `grapheme-compiler`, `grapheme-wasm`, `grapheme-sdk`, then `grapheme-cli`, then `grapheme-lsp`). Tagging `v0.14.0` automatically publishes prebuilt `grapheme` CLI binaries (6 platforms), `grapheme-lsp` binaries (6 platforms), the VS Code VSIX, and `SHA256SUMS` via `.github/workflows/release-lsp.yml`.

### Added

- **External capability mounting (`grapheme.capability/v1`) (#80, #81).** Unified manifest contract extending the CLI (`grapheme <cmd>`), compiler (`element_catalog` + typed `modules` signatures via `CapabilityCatalog`), and runtime (`.gr`, `.wasm` WASI/WASIX, `hybrid`, or opt-in `native` gated by `exec.native`). Added fail-closed `PolicyGuard` host primitives (`fs.*`, `net.http_serve`, `compiler.{compile, eval_store, invoke_action}`) with pre-compiled MIR artifact export (`include_artifact: true`) and glyph `expose` enforcement at the action boundary.
- **Generic package manager & lockfiles (#82).** Added `grapheme install|update|remove` and `grapheme capabilities install|update|remove|list` supporting named registry packages, GitHub release scanning (`serve-v*` / matching `.tar.gz` + `SHA256SUMS`), `github:owner/repo[@tag]`, direct `https://` tarballs, and local tarballs/directories into `~/.grapheme/capabilities/` (`--global`) or `.grapheme/capabilities/` (`--local`). Remote installs fail closed unless a SHA-256 digest is verified (or `--allow-unverified` is explicitly passed). Added `grapheme_version` semver compatibility enforcement, `assets_dir`, and `templates` declarations to `grapheme.capability/v1`.
- **Project scaffolding & templates (#82).** Added `grapheme new <dir> [--template <name>] [--list-templates]` and `grapheme <cap> init <dir> [--template <name>]` discovering templates shipped inside installed capability manifests.
- **First-5-minutes DX, LSP mounts & schema (#82).** Accepted positional project directories (`grapheme <cap> <dir>`) while rejecting mistyped paths cleanly, surfaced installed mounted commands in `grapheme --help`, added `[capabilities.*]` (`source`, `version`, `sha256`, `allow`, `config`) to `grapheme.schema.json`, wired `grapheme-lsp` to load mounted `ElementCatalog` and `CapabilityCatalog` for diagnostics/hover/completions, and documented capabilities in `docs/capabilities.md`.
- **Route compile cache, targeted scans, package assets & client-state hydration (#82).** Added mtime+size route compile caching, optional `paths` array on `fs.list_dir`, safe read-only `package:<rel>` asset resolution inside `assets_dir`, and `StoreSession::hydrate_state` / `client_state` hydration in `compiler.invoke_action`.
- **Prebuilt CLI release binaries (#82).** Extended `.github/workflows/release-lsp.yml` to build and publish `grapheme-{linux,macos,windows}-{x64,arm64}` binaries and `SHA256SUMS` alongside `grapheme-lsp` and `grapheme-vscode`.

### Fixed

- **Capability version pinning.** `[capabilities.<name>] version = "..."` now matches exact versions and semver ranges against both `<dir>/<name>/<ver>/capability.json` and `<dir>/<name>/capability.json`, reporting clear version-mismatch diagnostics.
- **Mistyped project directory handling.** Passing a non-existent positional project path to a mounted command errors cleanly instead of falling back to the current working directory.
- **Multi-release GitHub asset discovery.** `grapheme install <name>` scans recent GitHub releases for the newest release containing a matching capability tarball (preferring `<name>-v<ver>` tags) and always reads companion `SHA256SUMS` assets regardless of asset ordering.

### Crate versions

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.14.0 |
| `grapheme-stdlib` | 0.14.0 |
| `grapheme-aot-container` | 0.14.0 |
| `grapheme-runtime` | 0.14.0 |
| `grapheme-compiler` | 0.14.0 |
| `grapheme-sdk` | 0.14.0 |
| `grapheme-wasm` | 0.14.0 |
| `grapheme-lsp` | 0.14.0 |
| `grapheme-cli` | 0.14.0 |
| `grapheme-artifact` | 0.14.0 |

## [0.13.1] - 2026-12-19

Every publishable workspace crate is **0.13.1**. Intra-workspace dependency requirements match. The VS Code extension is **0.13.1** (not published to a marketplace).

This is a compatible patch of 0.13.0. `grapheme-cli`'s `ui` feature still uses grapheme-ui **0.5.0**, which depends on `grapheme-runtime`, `grapheme-sdk`, and `grapheme-artifact` **^0.13.0**. 0.13.1 satisfies that range, so `[patch.crates-io]` still maps those crates onto the workspace and `--features ui` links one copy of each. Dependency requirements are unchanged, including SurrealDB 4.1.0. Publish all ten crates in one pass (`grapheme-signatures`, `grapheme-artifact`, `grapheme-stdlib`, `grapheme-aot-container`, `grapheme-runtime`, `grapheme-compiler`, `grapheme-wasm`, `grapheme-sdk`, then `grapheme-cli`, then `grapheme-lsp`).

### Added

- **Fluid length values (#76).** A style length is a bare number or `Npx` (px), or `N` with unit `rem`, `em`, `vw`, `vh`, or `ch`. `clamp(a, b, c)` takes three lengths. `min` and `max` take two or more. Calls nest. `+` and `-` combine lengths, including inside those calls, and associate to the left (`1rem + 2vw - 1px`). A unitless sum such as `4 + 4` stays a number expression. `width`, `height`, `min`, `max`, `padding`, `margin`, `gap`, `size`, `radius`, `border.width`, and `top` accept these lengths. `radius`, `border.width`, and `top` still require an integer when the value is px. `top` may be negative. Bare px stays a JSON number, so existing renderers keep working. Any other length is `{ "$length": … }`: `unit` is `rem`, `em`, `vw`, `vh`, or `ch`, and `op` is `clamp`, `min`, `max`, `add`, or `sub`. A px length inside one of those is a JSON number. `2.6vw + 0.6rem` is `{ "$length": { "op": "add", "args": […vw, …rem] } }`. The px fields on `StyleSlots` stay unset for a fluid value; it is stored on `StyleSlots::fluid` (`FluidLength::Add` / `FluidLength::Sub` for `+` / `-`). Core records the data. It does not resolve it to pixels. See `docs/SPEC.md`.

- **`visible` style key (#77, RFC-0007 C.5).** `style { … }`, `style Name { … }`, and `below(px) { … }` accept `visible: true` or `visible: false`. View IR records the JSON bool `"visible": true` or `"visible": false` on the style object, and the same field inside a `below` entry (`{ "px": 720, "visible": true }`). `StyleSlots.visible` is `Some(true)` or `Some(false)` after the SDK loads that IR, and stays unset when the key is absent. `below(720) { visible: true }` overrides a top-level `visible: false`, and the reverse. A non-bool is a type error. A const bool inlines to that JSON bool on `visible` and on `wrap`. A `Bool` field and a bool `if` are accepted on both keys. The value stays data in core and the SDK.

### Fixed

- **Multiline strings decode escapes (#75).** A double-quoted string may span lines. Decoding went through JSON, which rejects a raw line break, so the fallback kept `\"`, `\\`, `\n`, and the other escapes as source text. A multiline literal now decodes the same JSON escape set as a single-line literal. An unknown escape still leaves the literal undecoded.

### Crate versions

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.13.1 |
| `grapheme-stdlib` | 0.13.1 |
| `grapheme-aot-container` | 0.13.1 |
| `grapheme-runtime` | 0.13.1 |
| `grapheme-compiler` | 0.13.1 |
| `grapheme-sdk` | 0.13.1 |
| `grapheme-wasm` | 0.13.1 |
| `grapheme-lsp` | 0.13.1 |
| `grapheme-cli` | 0.13.1 |
| `grapheme-artifact` | 0.13.1 |

## [0.13.0] - 2026-12-18

Every publishable workspace crate is **0.13.0**, including `grapheme-artifact` (was 0.6.0) and `grapheme-aot-container` / `grapheme-runtime` (were 0.12.1). Intra-workspace dependency requirements match. The VS Code extension is **0.13.0** (not published to a marketplace).

`grapheme-cli`'s `ui` feature uses grapheme-ui **0.5.0**, which depends on `grapheme-runtime`, `grapheme-sdk`, and `grapheme-artifact` **^0.13.0**, so `--features ui` links one copy of each grapheme crate. The library crates are already on crates.io at 0.13.0. Publish `grapheme-cli` and `grapheme-lsp` after this change (`grapheme-signatures`, `grapheme-artifact`, `grapheme-stdlib`, `grapheme-aot-container`, `grapheme-runtime`, `grapheme-compiler`, `grapheme-wasm`, `grapheme-sdk`, then `grapheme-cli`, then `grapheme-lsp`).

### Added

- **UI syntax adopted 2026-12-17 (#72, RFC-0007 C.8).** `const NAME = literal` is a top-level scalar, referenced by its bare name. `theme Name { key: literal … dark { … } }` holds adaptive tokens; `glyph X on Store theme Name` attaches one. A token is `Name.key`, or the bare key when that spelling is unambiguous. `$` on a const or a theme is a compile error. `style Name { … }` is a top-level block applied as `style Name`; an inline `style { … }` on the same element overrides matching keys. `below(px) { … }` is a max-width block inside `style` (an integer greater than 0; the body is style keys). New style keys, checked as data: `font`, `line_height`, `letter_spacing`, `transform`, `radius`, `border`, `decoration`, `whitespace`, `opacity`, `margin` (padding's shape, plus `x: auto`), `position`, `top`, `wrap`, `columns`, and `direction`. `view Name(a: T, b: T = default)` takes bare typed parameters; `on Store` stays optional. `slot name` is declared on the view, placed by that bare name, and filled by a same-named child at the call. View IR stays `grapheme-ui/2`. New artifact fields are additive and omitted when empty (`consts`, `themes`, `named_styles`, `MirUiGlyph.theme`, `MirView.params`, `MirView.slots`, `$slot`, `$fills`), so older artifacts still load. `Grid` and `Link` children are not compiler builtins. See `docs/SPEC.md`.

### Compatibility

- **`Color` stays `Rgba | Role`.** A theme colour is `ThemePaint` (`theme`, `key`) on `StyleSlots` (`fill_theme`, `color_theme`) and on `StyleBorder.theme`. Hosts that match `Color` exhaustively, including grapheme-ui 0.4, still build. View IR records the token as `{ "$theme", "$key" }`.
- **Legacy `$field` and `$item` are still accepted.** In a view, `$field` still reads the store and lowers to `$state.field`. `for` still accepts `$item` and `$index`. A bare name is the same binding. `$` on a const or a theme token is a compile error.

### Changed

- **wasmer 7.4.2 and sqlx 0.9.1, carried forward from 0.12.1 (#71).** No further dependency change. `grapheme-runtime`'s `wasix-runtime` still requires `wasmer` ^7.4 and `wasmer-wasix` ^0.704 (lockfile 7.4.2 / 0.704.2, ruzstd 0.9.1, Rust 1.95). `grapheme-stdlib` still requires `sqlx` ^0.9; the lockfile selects 0.9.1 and `libsqlite3-sys` 0.40.0. The 0.12.1 notes below record the same pins.

### Crate versions

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.13.0 |
| `grapheme-stdlib` | 0.13.0 |
| `grapheme-aot-container` | 0.13.0 |
| `grapheme-runtime` | 0.13.0 |
| `grapheme-compiler` | 0.13.0 |
| `grapheme-sdk` | 0.13.0 |
| `grapheme-wasm` | 0.13.0 |
| `grapheme-lsp` | 0.13.0 |
| `grapheme-cli` | 0.13.0 |
| `grapheme-artifact` | 0.13.0 |

## [0.12.1] - 2026-12-15

Patch of `grapheme-runtime` only. No user-visible CLI, SDK, LSP, or language behavior changes, so the 0.12.0 docs snapshot in `docs/internal/` still applies (`docs/internal/release/release-gates-and-doc-versioning.md` §4.3).

### Changed

- **`grapheme-runtime` 0.12.1.** `wasix-runtime` requires `wasmer` ^7.4 and `wasmer-wasix` ^0.704. wasmer-wasix 0.704.2 requires `wasmer` =7.4.2, and wasmer-compiler 7.4.2 uses `object` ^0.40 / `ruzstd` ^0.9 (resolved 0.9.1, RUSTSEC-2026-0344). wasmer 7.2.1 could not move: wasmer-wasix 0.702.1 requires `wasmer` =7.2.1, and that compiler only accepts `ruzstd` ^0.8. wasmer 7.6.0 also clears the advisory and requires rustc 1.99, above this workspace's 1.95 MSRV. The wasix runner calls are unchanged.
- **`grapheme-stdlib` stays 0.12.0.** Its `sqlx` requirement is already ^0.9, so a crates.io user can resolve sqlx 0.9.1 and `libsqlite3-sys` 0.40.0 (RUSTSEC-2026-0459). sqlx-sqlite 0.9.1 still rejects `libsqlite3-sys` ^0.41. The workspace lockfile now selects 0.9.1 / 0.40.0. No stdlib republish.

### Crate versions

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.12.0 |
| `grapheme-stdlib` | 0.12.0 |
| `grapheme-aot-container` | 0.12.1 |
| `grapheme-runtime` | 0.12.1 |
| `grapheme-compiler` | 0.12.0 |
| `grapheme-sdk` | 0.12.0 |
| `grapheme-wasm` | 0.12.0 |
| `grapheme-lsp` | 0.12.0 |
| `grapheme-cli` | 0.12.0 |
| `grapheme-artifact` | 0.6.0 |

## [0.12.0] - 2026-12-11

Language crates, `grapheme-lsp` and `grapheme-cli` are **0.12.0**. `grapheme-artifact` is **0.6.0** and `grapheme-aot-container` is **0.12.1** (see below). The VS Code extension is **0.12.0** (not published to a marketplace).

`grapheme-cli`'s `ui` feature uses grapheme-ui **0.4.0**, which depends on `grapheme-runtime` and `grapheme-sdk` **^0.12.0** (`slim`) and `grapheme-artifact` **0.6.0**, so `--features ui` links one copy of each grapheme crate.

### Added

- **`let` and `throws` on statement bodies (#67).** `query`, `mutation`, `task`, `iterator`, and `subscription` may use a statement body: `let name = expr`, `let name: Type = expr`, `fail E { ... }`, `if expr { ... } else { ... }`, `if value is E(name) { ... } else { ... }`, and `match value { E(name) => ..., _ => ... }`. A `let` is visible from its declaration to the end of its block, is not visible to other ops, and cannot shadow a parameter, another `let`, or a field of the `on` type. Its type is fixed by the first binding; an annotation such as `let page: String = ...` sets the success type and, for `Any` or `Json`, is a checked narrowing at compile time only. `throws E` and `throws A | B` record the errors an op may raise. `error Name { field: Type }` declares a record-shaped error; `message: String` is added when the declaration omits it. Calling an op declared `throws E` has type `T | E`. Postfix `?` is legal only in an op that declares `throws`: on error it ends the op, otherwise it unwraps. An error that escapes outside the declared list is `error[undeclared_error]`. Using `T | E` as `T` is `error[unchecked_error]`. `?` outside `throws`, or on a value that is not `T | E`, is `error[question_mark]`. In a statement body, parameters and locals are bare names. `$name` is only a program-level tag binding. Built-in errors are `CapabilityError` (`module`, `op`, `status: CapabilityStatus`, `message`) and `Timeout` (`message`). A statement-body call whose module is not `core` has type `Any | CapabilityError`. `CapabilityStatus` has members `failed` and `indeterminate`, written as bare names. The MIR function records `throws`, and user `error` declarations are on the artifact. The interpreter does not run statement bodies yet. `throws` and user `error` declarations are additive artifact fields and default to empty, so older artifacts still load.

- **Catalog prop types `enum`, `list`, and `required`, and `Int` accepted for `Float` (#66).** A prop `type` may be `{ "enum": ["Glass", "Solid"] }` or `{ "list": <type> }` as well as `Text`, `String`, `Int`, `Float`, and `Bool`. `"required": true` makes a missing prop a compile error; omitting it leaves the prop optional, so existing catalogs are unchanged. An enum value is a bare name (`Card(surface: Glass)`). An unknown name is a compile error. A `$field` whose type is a source enum is accepted when every member of that enum is a catalog variant (a subset or an exact match). A member the catalog does not list is a compile error that names it. A field that is not a source enum stays a compile error. The same check applies to enum list elements and to a field whose type is a list of that enum. An `Int` literal or `Int` field is accepted where a prop or list item is `Float`, and the integer is kept in the IR. Slots, view params, and extensible `style { }` properties are unchanged.

- **Inferred lifecycle source states (#64).** The compiler records, for each store mutation and task, the states of each lifecycle field it can run from: `MirFunction.from_states` (`field -> [state]`, omitted when unconstrained). A state is kept unless every path from it makes an illegal transition; `match`/`if` on the field narrow it. An `@loop(each:)` may run zero times and any count up to `max`, and each of those exits is a path. `StoreSession::invoke` (and actions) refuse an invoke from any other state with `invalid_transition: '<op>' cannot run while '<field>' is '<state>'; it runs from …` before anything runs, so a task makes no capability call first. The `grapheme-artifact` field is additive and defaults to empty, so older artifacts load unconstrained.
- **Store checkpoints.** `StoreSession::checkpoint` (and `GraphemeStoreSession::checkpoint`) takes every store's stored field values with their types; `restore` puts them back, for example after a host rolls a reload back to the previous artifact, which would otherwise leave transient and type-changed fields at their defaults. A field is restored only if the current program still stores it with the same type. Each changed store commits one revision with `cause.kind` `"restore"` (`RevisionCause::restore`). No lifecycle check runs and the commit observer is not called.
- **Interpreter fuel.** `FuelBudget` on `RuntimeOptions`, `StoreSession`, `GraphemeEngineBuilder`, `GraphemeStoreSession`, and `GraphemeRuntimeSession` limits one evaluation by step count and an optional wall-clock deadline. The interpreter charges at loop iterations, calls, and recursive entries. Exhaustion is `RuntimeError::FuelExhausted` (also `GraphemeSdkError::fuel_exhausted`) and carries a source span when the compiler recorded one. The session stays usable for the next eval. Unset fuel does not count steps or read a clock. On `wasm32-unknown-unknown` the deadline is not enforced; the step limit still is.

### Fixed

- **Empty `@loop(each:)` no longer refuses the caller (#65).** Derived source states counted an iterator body as always running, so a task whose `each` collection was empty was refused before it ran (`invalid_transition: … cannot run while …`) even though the body would have been skipped. Zero iterations and every longer successful count up to `max` are now exits. A loop without `each` still enters its body.

### Changed

- **Frozen program strings and a bounded revision log (#63).** A session keeps the strings its program names in a base table that does not change after load. Each evaluated tree has its own layer over that base, so evaluation does not copy or grow the base, and a tree's computed strings are freed with the tree. Store field values live in an owned map: cloning a store to change one field copies the map and shares unchanged lists and records. `StoreSession::revisions` keeps the latest 1024 commits.
- **Rust 1.95+.** SurrealDB 4.1 calls `std::hint::cold_path`, which stabilized in Rust 1.95. The default CLI enables the `surreal` feature, so the workspace `rust-version` and the MSRV job move from 1.94 to 1.95. The `ui` feature already required 1.95.
- **SurrealDB 4.1.0.** The `surreal` feature of `grapheme-stdlib` depends on `surrealdb` **4.1.0** with `protocol-http` and `rustls`, in place of 3.0.5. The module is a remote HTTP client. It does not embed a datastore, and it does not enable `kv-mem`, `kv-surrealkv`, or the `kv-indxdb` feature SurrealDB 4 removed. `surreal.query`, `create`, `update`, `delete`, and `health` send the same statements as before. `surreal.select` with `limit` now emits `order by id` before `limit` (`select * from person where active = true order by id limit 5`). SurrealDB 4 returns an arbitrary subset for `LIMIT` without `ORDER BY`; `id` keeps the lowest record ids, which is the 3.x key order. A select without `limit` is unchanged. The Rust client calls (`authenticate`, `use_ns`/`use_db`, `query`, `bind`, `check`, `take`) are the same.

- **`grapheme-artifact` 0.6.0 and `grapheme-aot-container` 0.12.1.** The artifact crate gained `MirSpan`, `span` on `MirFunction` and `MirViewNode`, `MirFunction.from_states` and `throws`, and `MirErrorDef` / `MirErrorField` after 0.5.0 was published, without a version bump. `grapheme-runtime` 0.12.0 does not build against crates.io `grapheme-artifact` 0.5.0, so the artifact crate is **0.6.0** (new public fields on public structs). Every workspace crate now requires `grapheme-artifact` 0.6.0. `grapheme-aot-container` 0.12.0 was already published against `^0.5.0`; **0.12.1** is the same code on artifact 0.6.0, and the workspace crates require it. The serialized artifact format is unchanged: the new fields default to empty.

### Migration

- **SurrealDB 3.x data.** The 4.1 client connects to a 3.x server and to a 4.x server. A 3.x datastore does not open on a 4.1 server until it is upgraded. Stop every writer and take a `surreal db export` (or a copy of the data directory) first. The in-place upgrade is one-way: start that server once with `SURREAL_EXPERIMENTAL_UPGRADE_FROM_3X=true`, wait until it is ready, then remove the variable. Later starts omit it. A 3.x build cannot open the upgraded store. Restoring the export into a new 3.x datastore is the way back, and it drops writes made on 4.1. Grapheme does not open the data directory, so it does not set `experimental_upgrade_from_3x`. Upgrade the server before pointing a connection at the upgraded store. An embedded engine does not read that environment variable; pass `Config::datastore_option("experimental_upgrade_from_3x", true)` in the host that opens the directory.
- **Browser storage and query dialect.** SurrealDB 4 stores a browser database in the origin private file system under `surrealkv://`. `indxdb://` is a deprecated spelling of that engine, and the first open copies an IndexedDB database of the same name. Grapheme never opened either scheme. `surreal.query` forwards SurrealQL unchanged. This crate does not emit `HAVING` or `SELECT DISTINCT`. The SurrealQL `SELECT` statement has no `HAVING` clause, and unique rows are `GROUP BY` (or `array::distinct` / `array::group`). The 4.1 release notes and the 3.x-to-4.0 upgrade guide do not list a SurrealQL `HAVING` removal; `HAVING` remains part of the PostgreSQL and MySQL listeners, which this HTTP client does not speak. A `LIMIT` without `ORDER BY` in a statement sent through `surreal.query` returns an arbitrary subset on a 4.x server. Add `ORDER BY` there when the order matters.

### Crate versions

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.12.0 |
| `grapheme-stdlib` | 0.12.0 |
| `grapheme-aot-container` | 0.12.1 |
| `grapheme-runtime` | 0.12.0 |
| `grapheme-compiler` | 0.12.0 |
| `grapheme-sdk` | 0.12.0 |
| `grapheme-wasm` | 0.12.0 |
| `grapheme-lsp` | 0.12.0 |
| `grapheme-cli` | 0.12.0 |
| `grapheme-artifact` | 0.6.0 |

## [0.11.0] - 2026-11-27

Language crates, `grapheme-lsp` and `grapheme-cli` are **0.11.0**. `grapheme-artifact` stays **0.5.0** (no format change). `grapheme-cli`'s `ui` feature uses grapheme-ui **0.3.1**, which depends on grapheme 0.11. The VS Code extension is **0.11.0** (not published to a marketplace).

### Added

- **`style { … }` on view elements (RFC-0007 C.5).** Properties are `width`, `height` (`fill` | `hug` | px; `full` is `fill`), `min`, `max`, `padding`, `gap`, `align`, `justify`, `fill`, `color`, `size` and `weight`. Bare identifiers resolve by the property's expected type: a theme role (`bg`, `text`, `text_secondary`, `accent`, …) in a colour slot, an enum variant in an enum slot. Interaction states `hover`, `pressed`, `focused` and `disabled` are nested blocks. The compiler records the result as renderer-free View IR (`{ "$role": "bg" }`, `"center"`, lengths in px); it knows no colours or widgets. `Spacer` and `Stack` live in the grapheme-ui catalog, not the compiler. (#53)
- **`StoreSession::reload` (RFC-0007 A.9).** Migrates a running session to a recompiled program: plain and non-transient lifecycle fields keep their values, transient fields reset, `const` fields follow a changed default, added fields take their default, removed fields drop, and a type change resets the field with a diagnostic. Derives recompute on the next snapshot. Each changed store gets one revision with cause kind `reload`. A task running inside `invoke` is fenced and returns `status: "cancelled"`. (#54)
- **Source spans on parse and type errors.** `GraphemeEngine::diagnostics` and `GraphemeSdkError::diagnostics` return structured diagnostics with line/column spans, so hosts no longer scrape positions from the message text. `GraphemeEngine::compile_artifact` compiles with the engine's element catalog. (#54)
- **`grapheme dev <file.gr> [--glyph <name>]`** (with `--features ui`). Watches the file and reloads the window in place; a save is picked up within 300 ms. A broken save keeps the last good UI and shows file, line, column and message over it; the next good save clears it. It runs grapheme-ui 0.3.1's `desktop::dev_file`, so reloads compile against the grapheme-ui element catalog (`Spacer`, `Stack`). The headless CLI stays on Rust 1.94. (#54)

### Changed

- **Revision causes are `{ kind, name }`** (`kind` is `mutation`, `task` or `reload`) instead of a bare string. (#54)
- **`CompilerError::ParseError` and `TypeError` are struct variants `{ message, span }`.** Construct them with `CompilerError::parse_error` / `parse_error_at` / `type_error` / `type_error_at`. (#54)
- **VS Code extension 0.11.0.** `extensions/grapheme-vscode` matches grapheme-lsp 0.11.0, so the release workflow's tag/version check passes on the `v0.11.0` tag.

### Crate versions

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.11.0 |
| `grapheme-stdlib` | 0.11.0 |
| `grapheme-aot-container` | 0.11.0 |
| `grapheme-runtime` | 0.11.0 |
| `grapheme-compiler` | 0.11.0 |
| `grapheme-sdk` | 0.11.0 |
| `grapheme-wasm` | 0.11.0 |
| `grapheme-lsp` | 0.11.0 |
| `grapheme-cli` | 0.11.0 |
| `grapheme-artifact` | 0.5.0 |

## [0.10.0] - 2026-11-27

The `v0.10.0` tag also carries VS Code extension 0.10.0 (#52).

Language crates, `grapheme-lsp` and `grapheme-cli` are **0.10.0**. `grapheme-artifact` stays **0.5.0** (no format change). `grapheme-cli`'s `ui` feature uses grapheme-ui **0.2.0**, which depends on grapheme 0.10.

### Added

- **`StoreSession::set_commit_observer`.** A host can register a callback that sees each store commit as it lands, including every `apply` / `transition` inside a running task, before the task's next step runs. It is renderer-free: grapheme-ui uses it to paint task progress while the task is still running. `grapheme_sdk::GraphemeStoreSession::set_commit_observer` exposes the same hook.
- **Data-only element catalog.** View elements are checked against a catalog of names, props, prop types, events and payload params. The default catalog is still `Column`, `Row`, `Text`, `Button` and `TextField` (`grapheme/builtins`), so existing programs compile unchanged. `GraphemeEngine::builder().element_catalog(json)` and `grapheme compile` / `build` / `session --catalog file.json` load another document. The compiler does not render. Unknown elements and props name the catalog (`$catalog`) and include `--> line:column`.
- **`grapheme --version` and `-V` print the grapheme-cli version and exit 0.** They were read as a source file name. `--help` and `-h` print usage and exit 0 on the same path.
- **`grapheme run --glyph <name>` chooses which UI view to open.** A file may declare several UI glyphs (`glyph Name on Store`). One UI glyph still opens with no flag. Several, and no `--glyph`, exit with an error that lists those names. The name is passed to grapheme-ui `desktop::run_file`. A file still has at most one workflow glyph.

### Changed

- **The `ui` feature needs Rust 1.95. The default CLI stays on 1.94.** `grapheme-cli`'s `rust-version` stays `1.94`, matching the rest of the workspace, because a headless install does not link grapheme-ui. `--features ui` pulls grapheme-ui, whose rust-version is 1.95. The CLI UI job builds that feature on 1.95. The MSRV job checks the default CLI on 1.94.

### Fixed

- **The 0.9.1 note no longer says `grapheme run` replaced an exec of a separate `grapheme-ui` binary.** That hand-off was on main between releases and never shipped. 0.9.1 is the first release that opens a UI file, and it does so in-process.

### Crate versions

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.10.0 |
| `grapheme-stdlib` | 0.10.0 |
| `grapheme-aot-container` | 0.10.0 |
| `grapheme-runtime` | 0.10.0 |
| `grapheme-compiler` | 0.10.0 |
| `grapheme-sdk` | 0.10.0 |
| `grapheme-cli` | 0.10.0 |
| `grapheme-lsp` | 0.10.0 |
| `grapheme-wasm` | 0.10.0 |
| `grapheme-artifact` | 0.5.0 |

## [0.9.1] - 2026-11-11

`grapheme-cli` only. The library crates and `grapheme-lsp` stay at 0.9.0.

### Changed

- **`grapheme run` opens UI files in-process (`grapheme-cli` feature `ui`).** A file with a UI glyph and no workflow entry is opened in a window by the CLI itself through `grapheme-ui`. This is the first release with that behavior. The feature is off by default, so the default install stays headless; without it, `grapheme run` on a UI file says to reinstall with `cargo install grapheme-cli --features ui`. The workspace `[patch.crates-io]` maps grapheme-ui's grapheme-* dependencies to the workspace crates so the binary links one runtime. grapheme-sdk and the other library crates do not depend on grapheme-ui. A run that ends in `fatal_failure` still exits non-zero.

## [0.9.0] - 2026-11-10

**GraphemeUI tasks, view control flow and TextField (RFC-0007 Parts F (headless), C.7 and D).** `grapheme-artifact` is **0.5.0**.

### Added

- **Store tasks (RFC-0007 Part F, headless slice).** `task LoadFeed on Feed { apply { status: "pending" }; core.value(…); apply { status: "ready", posts: $current } }` declares a store-bound effect workflow. Tasks may call capabilities; each of the task's own `apply`/`transition` steps commits its own revision. `$state` is kept on a separate lane so a capability call that replaces `$current` does not erase store fields, and bare `$field` in `if` / `match` reads that lane. `StoreCommit.effects` lists effect receipts for capability calls (not pure `core.value` / `core.echo`), with `cause`. A failed task keeps earlier commits and returns those receipts, including a `failed` receipt when a call is refused. A mutation called from a task is one transaction. Mutations cannot call tasks. Views may bind events to tasks; UI glyphs may `expose` them. Mutations stay pure (no module ops). Concurrency policies, `@if_unchanged`, `time.sleep`, registries and subscriptions are not in this slice. New example `examples/feed-headless.gr`.
- **View `if` / `for` (RFC-0007 Part C.7).** `if $status == "ready" { … } else { … }` and `for $post, $index in $posts key $post.id { … }` are view children. The condition must be `Bool`. Compile-time IR is `grapheme-ui/2` and uses `$if` / `$for`; the headless session expands them (`grapheme-ui/1`: false branches omitted, `else` used when present, list rows keyed by the `key` expression). Nested `for` sees outer items. Duplicate, empty or non-string/number keys fail the render. `/` and `#` in keys are escaped. Example `examples/feed-view.gr`. `VirtualList` is not in this slice.
- **TextField + action payloads (RFC-0007 Part D).** Catalog `TextField` (`value`, `placeholder`, `label`; `change` supplies `value: String`). Bindings may omit params the event supplies; those land in `payload_params`. A bound argument whose name is also in the event payload is a compile error, and the parameter type must be compatible with the payload type. `invoke_action(id, payload)` / CLI `--action 'id:{"value":"…"}'` merge the payload over bound args and check JSON types again. `examples/feed-view.gr` adds `Search` + a controlled search field.

### Fixed

- **Bare `if` / `match` after a capability read the store.** `$status` in a task lowers to `state.status`, so the branch uses the store lane rather than the capability result left in `$current`.
- **A mutation cannot call a task**, including through another mutation or an inline target. The task's capability calls no longer run on the mutation path.
- **A mutation called from a task commits once.** Applies inside that call share one revision and roll back together if the call fails. Earlier task applies stay committed.
- **A store field named `error` is not a step failure.** `__input.error` still fails a step when the input is a previous op's result.
- **Effect receipts match F.4 for this slice.** Capability ops only, with `cause` (`action`, `task`, `generation`). `generation` is null until fencing exists. Refused calls get a `failed` receipt, and the list is returned when the task fails.

### Changed

- **Crate versions.** Language crates and the VS Code extension are **0.9.0**. `grapheme-artifact` is **0.5.0** because `MirFunctionKind::Task` is a new public enum variant; 0.4.0 deserializers reject `"Task"`.

### Crate versions

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.9.0 |
| `grapheme-stdlib` | 0.9.0 |
| `grapheme-aot-container` | 0.9.0 |
| `grapheme-runtime` | 0.9.0 |
| `grapheme-compiler` | 0.9.0 |
| `grapheme-sdk` | 0.9.0 |
| `grapheme-cli` | 0.9.0 |
| `grapheme-lsp` | 0.9.0 |
| `grapheme-wasm` | 0.9.0 |
| `grapheme-artifact` | 0.5.0 |

## [0.8.0] - 2026-11-10

**GraphemeUI language surface (RFC-0007 rollout steps 0–2 + Part H).** State stores, value expressions, views / View IR, and headless UI glyph mount — enough for a counter driven by `grapheme session` or an external renderer bridge. See `docs/internal/rfc/rfc-0007-graphemeui-views-v1.md`.

### Added

- **UI glyphs and headless app session (RFC-0007 Part H / I.2).** `glyph CounterApp on Counter { expose Increment; CounterView }` mounts a store-backed UI app. The body is one root element (a view reference or an inline tree); `expose` lists mutations, queries and views reachable outside the tree. `StoreSession::mount` / `GraphemeStoreSession::mount` (CLI: `grapheme session --mount [Glyph]`) returns `{glyph, store, revision, ir, actions}` including `expose:<Name>` actions for exposed mutations. `invoke_action("expose:Increment")` runs an exposed no-arg mutation. Workflow glyphs are unchanged. Example `examples/view-counter.gr` now includes `CounterApp`.
- **Views and View IR (RFC-0007 Parts C, D, I; rollout step 2).** `view CounterView on Counter { Column { value: Text("{$count}") increment: Button(label: "Increment") { on click: Increment } } }` declares an element tree over a store, using a new built-in catalog of `Column`, `Row`, `Text` and `Button`, named children, positional content, expression props and view references. Unknown elements, props and events, steps or module calls inside a view, and bindings whose target is not a mutation on the view's store or whose arguments don't match its parameters exactly are compile errors; an interactive element with no label or text gets a `view-accessibility` lint. `grapheme compile --emit view-ir` prints `{"$ir": "grapheme-ui/1", "views": [...]}` with stable node keys. `StoreSession::render(view)` / `GraphemeStoreSession::render` evaluate a view at the latest revision and return its action list; `invoke_action(id)` runs an action as one transaction and rejects ids whose binding epoch changed with `stale_action`. `grapheme session` gains `--render View` and `--action <id>`. New example `examples/view-counter.gr`. Styles, view params, slots, `if`/`for`, and `VirtualList` are not in this release. Programs without views compile to the same MIR as before.
- **Expression query bodies (RFC-0007 Part B.5).** A query body may be a single expression whose value is the result: `query ReadSelected on Panel -> Int { $selected }`. It lowers to a new pure `core.value(value: …)` op, so the run returns the value (a scalar, for example) rather than the input object; `StoreSession::query` and `grapheme session --query` return it directly. Under `--type-policy strict` the expression must fit the declared `-> T`; under `warn` a mismatch is an `expression-type` lint. Mutation bodies stay pipelines. Existing programs parse unchanged.
- **State stores (RFC-0007 Part A).** `state Counter { count: Int = 0, const step: Int = 2, transient pulse: Int = 0, derive double: Int = $count * 2 }` declares a store. `mutation Increment on Counter { apply { count: $count + $step } }` reads fields by bare name and writes them with lane-less `apply`; enum fields governed by a `state_machine` are written only by `transition`. Writing const, derive, lifecycle or unknown fields, derive cycles, defaults that read fields, and cross-store calls are compile errors. Store queries are read-only. Each mutation commits one revision with a runtime diff (transient fields included) and a history diff (transient fields removed); failures and illegal transitions commit nothing. New `grapheme session <file.gr> --invoke Name[:<json>] --query Name[:<json>]` command, `GraphemeEngine::store_session` and `grapheme_runtime::StoreSession`. `singleton`/`transient state`, registries, history/undo and hot reload are not in this release. Programs without stores compile to the same MIR as before.
- **Expression type checking and `.count` (RFC-0007 Part B).** Under `--type-policy strict`, ill-typed expressions are compile errors: `"a" - 1`, non-`Bool` `&&`/`||`/`!`/`if` operands, `if` branches of different types, a `set` field whose expression doesn't match its declared type, and enum comparisons against non-members (`$state.density == fast`). Under `warn` they are `expression-type` lints. Operands without a declared type are not checked. `$list.count` and `$text.count` read the length of a list or string.
- **Value expressions (RFC-0007 Part B).** Any value position now accepts `+ - * / %`, comparisons (`== != < <= > >=`), `&& || !`, parentheses and `if … then … else`: `set { count: $state.count + 1, mode: if $busy then pulsing else idle }`. `Int op Int` stays `Int` (`/` truncates); overflow, division by zero and type mismatches fail the step with `EXPRESSION_ERROR`. Stage A and Stage B evaluate the same `{"$expr": …}` MIR form. No new commands, flags or environment variables. Existing programs parse unchanged; parse errors after a value now say "expected operator" where they used to list literal rules.

### Fixed

- **`transition $state.<field>` writes the root field.** The step lowered to `core.set_fields` with a literal `state.status` key, so the field kept its old value and a typed output (`-> T`) rejected it with "field 'state.status' is not declared". It now writes `status`. `examples/mutation-state-machine-apply.gr` (tutorial 02) compiles again under both type policies and ends with `status: approved`; `examples/core-validate-schema.gr` now updates `status` instead of adding a `state.status` key. (RFC-0007 Part J.3)
- **Partial literal patches under `-> T`.** `set`, `core.set_fields` and `core.merge` patches in a query or mutation `on S -> T` no longer have to restate required fields of `T` that the input type `S` declares; the runtime already carried them over. (RFC-0007 Part J.1)
- **`inc_field` / `dec_field` keep integers.** An integer field stays an integer (`5` → `6`, previously `6.0`). Float fields and the missing-field default (`1.0`) are unchanged. (RFC-0007 Part J.2)

### Changed

- **`grapheme-artifact` 0.4.0** — publishes the shared `expr` evaluator and View IR / UI glyph MIR types that RFC-0007 added after 0.3.0. Downstream crates that depended on path `0.3.0` must take `0.4.0` for crates.io builds.

### Crate versions (this release)

Language crates ship at **0.8.0**. `grapheme-artifact` moves to **0.4.0** (expr + View IR MIR surface). The VS Code extension is **0.8.0** (LSP binary ships with the new language surface). The release tag is **v0.8.0**.

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.8.0 |
| `grapheme-stdlib` | 0.8.0 |
| `grapheme-aot-container` | 0.8.0 |
| `grapheme-runtime` | 0.8.0 |
| `grapheme-compiler` | 0.8.0 |
| `grapheme-sdk` | 0.8.0 |
| `grapheme-cli` | 0.8.0 |
| `grapheme-lsp` | 0.8.0 |
| `grapheme-wasm` | 0.8.0 |
| VS Code extension | 0.8.0 |
| `grapheme-artifact` | 0.4.0 |

## [0.7.2] - 2026-10-23

**SQLite link coexistence and TLS/tokio security floors.** The `sql` capability stays on sqlx, moved to 0.9 (#27) so one Cargo build can also link rusqlite 0.37 (`libsqlite3-sys` 0.35). Web search no longer pulls the unfixed `reqwest` 0.11 / `rustls` 0.21 line.

### Fixed

- **`libsqlite3-sys` links conflict** (#27) — `grapheme-stdlib`'s `sql` feature (pulled in by the default `host` profile, and therefore by `grapheme-sdk` / `grapheme-cli` host and full builds) depended on sqlx 0.8.6. That release's `sqlx-sqlite` requires `libsqlite3-sys ^0.30.1`. Cargo allows only one crate with `links = "sqlite3"` per build, so a consumer on rusqlite 0.37 (`libsqlite3-sys ^0.35.0`, as used by locus-sqlite-adapter 0.1.0) could not compile the host stack. sqlx **0.9.0** declares `libsqlite3-sys >=0.30.1, <0.38.0`, which includes 0.35. `sql.query`, `sql.execute`, `sql.health`, and `sql.transaction` behave the same. sqlx 0.9 only treats `&'static str` as SQL-safe, so workflow SQL is passed through `AssertSqlSafe` (parameters stay bound).

### Security

- **`websearch` 0.1.1 removed.** That crate pinned `reqwest` 0.11.27 and `rustls` 0.21, which pull `rustls-webpki` 0.101.x and `webpki-roots` 0.25.x. Those lines have no fix (RUSTSEC-2026-0381, RUSTSEC-2026-0382) and are gone from the tree. `web.*` and `websearch.*` now call DuckDuckGo, Google Custom Search, Exa (`xaviv`), Tavily, and Brave through the workspace `reqwest` 0.13 crate with rustls. Ops, credential env vars, and result fields (`url`, `title`, `snippet`, `domain`, `provider`, plus `published_date` / `raw` where the old crate emitted them) stay the same. Brave was already a direct API call. `websearch`'s other providers (ArXiv, SerpAPI, SearXNG) were not part of Grapheme's public catalog and are not reimplemented.
- **Dependency floors** so a downstream resolver (Stasis) cannot select the vulnerable releases:
  - `tokio` **1.53.3+** (RUSTSEC-2026-0386) on `grapheme-stdlib`, `grapheme-runtime`, and `grapheme-lsp`.
  - `rustls-webpki` **0.103.16+** (RUSTSEC-2026-0382) on the stdlib features that pull rustls (`http` / `web` / `email` / `sql` / `surreal`) and on `grapheme-runtime`'s `wasix-runtime` feature.
  - `webpki-roots` **1.0.10+** (RUSTSEC-2026-0381) on those same stdlib features. The `webpki-roots` 0.26 crate remains as the upstream shim over 1.x (`tokio-tungstenite`).
  - `rustls` **0.23.46+** (RUSTSEC-2026-0285, RUSTSEC-2026-0346, RUSTSEC-2026-0348, RUSTSEC-2026-0349) on those same stdlib features and on `grapheme-runtime`'s `wasix-runtime` feature.
  - `webpki-root-certs` **1.0.11+** (RUSTSEC-2026-0383) on the stdlib `web` feature and on `wasix-runtime`. This is the wasm root store used by `rustls-platform-verifier`, a different crate from `webpki-roots`.
- `plugins/http-rs` (ureq) uses the same `webpki-roots`, `rustls-webpki`, and `rustls` floors.
- Lockfiles move the other reachable advisories and yanked crates: `h2` 0.4.20, `quinn-proto` 0.11.19, `ammonia` 4.2.4, `crossbeam-epoch` 0.9.21, `rkyv` 0.8.18 (0.7 removed via `rust_decimal` 1.43.0), `ctutils` 0.4.5, `chacha20` 0.10.2, `enumset` 1.1.15, `spin` 0.9.9, plus the warning-level `anyhow`, `event-listener`, `lru`, and `memmap2` 0.9 updates. `rsa` 0.9.10, `ruzstd` 0.8.3, and `memmap2` 0.6.2 stay because their parents do not allow the patched release.

### Changed

- **Toolchain** — Rust **1.94+** / edition 2024. sqlx 0.9's MSRV is 1.94. The combined `runtime-tokio-rustls` feature was removed upstream; the `sql` feature now enables `runtime-tokio` + `tls-rustls` (still rustls with ring) and the bundled `sqlite` driver.
- `@timeout` no longer calls `Instant::now()` on `wasm32-unknown-unknown` (that target panics without a JS clock); step budget still applies. WASI/native clocks are unchanged. This replaces downstream patches that swapped in `web_time::Instant`.
- CLI AOT build-manifest golden no longer pins rustc-dependent `aot_id` hashes (redacts to `aot-<derived>` and checks the `aot-<16 hex>` shape). This was already failing on main after 0.7.1.

### Added

- **Runtime-in-Wasm (RFC-0006)** — `grapheme-wasm` WASI crate embeds `RuntimeEngine` + compiler + the wasm-safe stdlib profile so Grapheme can *run inside* Wasm (not only host Wasm plugins or Stage B workflow containers). Wasix stays host-only.
- CI compile gates for `grapheme-runtime` / `grapheme-compiler` / slim SDK on `wasm32-wasip1` and `wasm32-unknown-unknown`, plus `grapheme-wasm` WASI check.

### Crate versions (this release)

Language crates ship at **0.7.2**. `grapheme-artifact` stays **0.3.0**. The VS Code extension stays **0.7.1** (LSP behavior is unchanged). The release tag is **v0.7.2**. Not published from this change.

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.7.2 |
| `grapheme-stdlib` | 0.7.2 |
| `grapheme-aot-container` | 0.7.2 |
| `grapheme-runtime` | 0.7.2 |
| `grapheme-compiler` | 0.7.2 |
| `grapheme-sdk` | 0.7.2 |
| `grapheme-cli` | 0.7.2 |
| `grapheme-lsp` | 0.7.2 |
| `grapheme-wasm` | 0.7.2 |
| VS Code extension | 0.7.1 |
| `grapheme-artifact` | 0.3.0 |

## [0.7.1] - 2026-08-22

**Slim embedded SDK release** — upstreams the host-integration seams needed by
embedded products and adds a dependency-light core profile for iOS and Wasm.

### Added

- **Slim SDK profile** — `grapheme-sdk` can be built with
  `default-features = false, features = ["slim"]`; it keeps the core/json
  compiler and runtime while excluding the host capability stack, AOT
  container, and Wasix runtime.
- **Host module registration** — embedders can register MirV1 host manifests
  with `ModuleRegistry::register_host_module` and configure the registry from
  `GraphemeEngineBuilder`.
- **Per-call initial state** — `execute_source_with_initial_state` seeds
  `state.current` without mutating the engine's reusable runtime options.

### Changed

- **Optional Stage B** — AOT/Stage B support is behind the `stage-b` feature;
  default SDK/compiler/runtime builds retain the existing host + Stage B
  behavior, while slim builds omit it.
- **Target coverage** — the slim SDK is checked for `aarch64-apple-ios`, both
  iOS simulator architectures, and `wasm32-unknown-unknown`.

### Crate versions (this release)

All workspace language crates ship at **0.7.1** except `grapheme-artifact`,
which remains at **0.3.0**. The release tag is **v0.7.1**.

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.7.1 |
| `grapheme-stdlib` | 0.7.1 |
| `grapheme-aot-container` | 0.7.1 |
| `grapheme-runtime` | 0.7.1 |
| `grapheme-compiler` | 0.7.1 |
| `grapheme-sdk` | 0.7.1 |
| `grapheme-cli` | 0.7.1 |
| `grapheme-lsp` | 0.7.1 |
| VS Code extension | 0.7.1 |
| `grapheme-artifact` | 0.3.0 |

## [0.7.0] - 2026-08-21

**Language + Stage B release** — executable parameters / tagged variables (RFC-0004) and a Wasm-compilable Stage B AOT path (RFC-0005). See `docs/internal/rfc/rfc-0004-params-and-tagged-vars-v1.md` and `docs/internal/rfc/rfc-0005-wasm-compilable-stdlib-v1.md`.

### Added

- **Executable parameters (RFC-0004 Phase 1)** — GraphQL-style `$param` lists on `query` / `mutation` / `iterator` / `subscription`, lowered through HIR → MIR → runtime locals with CLI/SDK entrypoint arg binding.
- **Tag schemas + scoped `using` (RFC-0004 Phase 2a)** — tagged variable schemas and block-scoped `using` for ambient auth/session-style handles.
- **Wasm-safe stdlib profile (RFC-0005)** — `grapheme-stdlib` feature split: default `host` vs `wasm` / `transforms` so Stage B containers compile for `wasm32-wasip1` without TLS/DB stacks.
- **`grapheme-aot-container`** — slim MIR walker WASI binary for Stage B workflows; local ops for `core` / `json` / `csv` / `yaml` / `html`; host-only ops surface as `grapheme.runtime.host.v1::call.capability` stubs.
- **Stage B host fulfillment** — multi-round in-process walker + `CapabilityHost` fulfillment (`call.capability`, `state.read` / `state.write`) via `host_fulfillments`.
- **Default Stage B emission** — `compile_to_aot_stage_b` / SDK `compile_source_to_aot_stage_b_default` + `scripts/build-aot-container.sh`.
- **Wasix multi-round Stage B** — optional sandbox path (`prefer_stage_b_wasix` / `GRAPHEME_PREFER_STAGE_B_WASIX`) using the same fulfillment contract.
- **Stage A ↔ Stage B parity fixtures** — outcome + `state.current` parity for core transforms and host-capability paths.

### Changed

- **Toolchain** — Rust edition **2024** / **rust-version 1.92+** required.
- **Strict Stage B** — in-process container walker is the primary path; Wasix is opt-in; parity fallback still available when not strict.
- **CI** — conformance gates for Wasm stdlib check, Stage B container, parity tests, and Wasix multi-round (builds container artifact first).
- **Docs / examples** — onboarding covers params, tags/`using`, and Stage B; canonical demos `examples/params-call-bind.gr` and `examples/tag-using-scope.gr`; author extract `docs/internal/language/params-and-tags-v1.md`.

### Crate versions (this release)

All workspace language crates ship at **0.7.0** except `grapheme-artifact`, which advances to **0.3.0** for the expanded MIR contract. The release tag is **v0.7.0**.

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.7.0 |
| `grapheme-stdlib` | 0.7.0 |
| `grapheme-aot-container` | 0.7.0 |
| `grapheme-runtime` | 0.7.0 |
| `grapheme-compiler` | 0.7.0 |
| `grapheme-sdk` | 0.7.0 |
| `grapheme-cli` | 0.7.0 |
| `grapheme-lsp` | 0.7.0 |
| VS Code extension | 0.7.0 |
| `grapheme-artifact` | 0.3.0 |

### Notes

- Last published Git tag before this cut was **v0.4.0**; Cargo already carried 0.5.x/0.6.x trains without matching tags. **v0.7.0** is the aligned language + Stage B cut.
- `grapheme-artifact` 0.3.0 carries the breaking MIR additions for executable parameters and scoped `using` instructions required by the 0.7.0 crates.
- Build the Stage B wasm asset before Wasix sandbox runs: `./scripts/build-aot-container.sh`.
- RFC-0004 Phases 3+ (tag-typed parameters as the full call-edge model, `uses` sugar) remain follow-ups beyond this release.

## [0.6.1] - 2026-06-03

### Fixed

- **`grapheme-stdlib` publish tarball** — `src/data/` was excluded by a overly broad `.gitignore` rule (`data/`); fixed to `/data/` and included `data/mod.rs` + `data/frame.rs` in the crate.

## [0.6.0] - 2026-06-03

**Extensible platform release** — Wasm discovery, hotload, typed host envelopes, and opt-in capability modules. See `docs/internal/roadmaps/release-0.6.0-extensible-platform.md`.

### Added

- **Opt-in capability modules** (`data`, `pdf`, `image`, `plot`, `media`) behind Cargo feature flags on `grapheme-stdlib`, `grapheme-sdk`, `grapheme-signatures`, `grapheme-runtime`, and `grapheme-compiler`.
- **Host result envelope** (`{ data, meta, error }`) via `grapheme-stdlib::envelope` — capability results normalize to this shape with legacy flat dual-read.
- **Dynamic Wasm module discovery** — `grapheme-runtime::discover_wasm_modules`, manifest sidecar spec (`docs/internal/runtime/wasm-module-manifest-v1.md`, `schemas/wasm-module-manifest.schema.json`).
- **`grapheme modules scan|activate|rollback|status`** — discover Wasm modules, persist generations in `.grapheme/modules/hotload.json`, rollback with in-flight pinning metadata.
- **Hotload store (v1)** — `.grapheme/modules/hotload.json` hydrates CLI runs and SDK sessions via `with_default_hotload_store()`.
- **Reference Wasm plugins** — `plugins/pdf-rs`, `plugins/image-rs`, `plugins/plot-rs` with manifests under `modules/*.module.json`.
- **`data` module (Polars, native)** — `read_csv`, `filter`, `group_by`, `aggregate(op=count)`, `schema`, `to_json` on `grapheme.data.frame/v1` handles.
- **`media` module (ffmpeg native)** — `media.probe` (ffprobe JSON) and `media.transcode` (ffmpeg CLI bridge).
- **LSP envelope hints** — `$current` / `$current.data.*` completion and hover infer payload fields from the prior pipeline op; signature help lists envelope + data output fields.
- **Examples** — `data-read-csv.gr`, `data-filter.gr`, `pdf-generate.gr`, `image-metadata.gr`, `plot-line.gr`, `media-probe.gr`, `platform-release-060.gr`.

### Changed

- **`grapheme-cli`** — `default = ["full"]`; ships all capability features (v0.6.0).
- **`grapheme-sdk`** — `default = []`; embedders opt in with `full` or per-module features (`data`, `pdf`, …).
- **`grapheme-lsp`** — ships with `full` signatures for editor discovery (v0.6.0).
- **Auto-bind on run** — discovered modules from `[modules].scan` (or `modules/` + `plugins/` defaults) bind automatically when referenced in a workflow.

### Crate versions (this release)

All workspace crates ship at **0.6.0** except `grapheme-artifact` (unchanged at 0.2.0). The release tag is **v0.6.0**.

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.6.1 |
| `grapheme-stdlib` | 0.6.1 |
| `grapheme-runtime` | 0.6.1 |
| `grapheme-compiler` | 0.6.1 |
| `grapheme-sdk` | 0.6.1 |
| `grapheme-cli` | 0.6.1 |
| `grapheme-lsp` | 0.6.1 |
| VS Code extension | 0.6.0 |
| `grapheme-artifact` | 0.2.0 (unchanged) |

### Notes

- **`pdf` / `image` / `plot`** resolve to Wasm plugins when activated or auto-bound; stdlib scaffolds remain fallbacks for Mir-only paths.
- **`media`** requires `ffmpeg` and `ffprobe` on `PATH` for probe/transcode ops.
- Legacy `.grapheme/modules/bindings.json` is still read when no hotload store exists.

## [0.5.0] - 2026-06-03

User-facing release tag. Ships stdlib expansion and matching library crates.

### Added

- **`email` module** (host-backed, lettre): `email.smtp`, `email.gmail`, `email.providers`, `email.capabilities` for TLS/auth SMTP delivery with provider presets and env-based credentials (`SMTP_*`, `GMAIL_*`, `EMAIL_FROM`).
- **Web search providers** on `web.*` and `websearch.*`:
  - `google` — `GOOGLE_API_KEY` + `GOOGLE_CX`
  - `xaviv` — semantic search via Exa (`XAVIV_API_KEY` or `EXA_API_KEY`)
  - `tavily` — `TAVILY_API_KEY`
  - `brave` — native Brave Search API (`BRAVE_API_KEY`)
- Examples: `examples/email-smtp.gr`, `examples/web-tavily.gr`, `examples/web-brave.gr`.

### Changed

- `web.providers` / `web.capabilities` catalog reflects all wired providers (no breaking changes to existing ops).
- Policy guard applies recipient-domain rules to `email.smtp` and `email.gmail` (same as `smtp.send_mail`).
- SDK module search guidance includes `email`.

### Crate versions (this release)

| Crate | Version |
| --- | --- |
| `grapheme-signatures` | 0.4.0 |
| `grapheme-stdlib` | 0.4.0 |
| `grapheme-runtime` | 0.4.0 |
| `grapheme-compiler` | 0.4.0 |
| `grapheme-sdk` | 0.4.0 |
| `grapheme-cli` | 0.5.0 |
| `grapheme-lsp` | 0.5.0 |
| VS Code extension | 0.5.0 |
| `grapheme-artifact` | 0.2.0 (unchanged) |

### Notes

- **`smtp.send_mail`** remains available; the `email` module is additive.
- **Brave** uses a direct API integration because `websearch` 0.1.1 still stubs `BraveProvider`.

## [0.4.1] - 2026-05-24

### Changed

- CLI patch release on the 0.4.x tooling line.

## [0.4.0] - 2026-05-24

### Changed

- Major tooling and crate alignment: CLI/LSP/VS Code extension 0.4.x, compiler/runtime/signatures/stdlib 0.3.x → 0.4.x train (see git tag history for full scope).
- Parser and documentation updates for newline handling and release packaging.

## [0.3.0] - 2026-05

### Added

- Extended web provider routing examples, HTTP/websearch modules, and real-world scenario pack foundations.

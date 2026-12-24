# RFC-0017: Self-Hosted Grapheme Linter (`compiler/lint.gr` & `grapheme lint`)

- **Status:** Implemented (Phase 1 — Self-Hosted Linter & CLI; Phase 2 — Compiler Cleanup queued next)
- **Depends on:** RFC-0013 (Self-Hosted Lexer & Parser), RFC-0015 (Unboxed LLVM Backend), RFC-0016 (Deterministic ARC Runtime)
- **Implementation:** `compiler/lint.gr`, `crates/grapheme-cli/src/lint.rs`, `crates/grapheme-cli/src/main.rs`, `crates/grapheme-sdk/tests/self_hosted_lint.rs`, `crates/grapheme-cli/tests/lint_cli.rs`

## 1. Motivation

Now that Grapheme is self-hosted through a deterministic-ARC, zero-leak native LLVM 18+ compiler (RFC-0015 / RFC-0016), we have a real, multi-thousand-line Grapheme codebase (`compiler/*.gr`) to hold to high idiomatic standards. Auditing our own compiler surfaced three recurring structural anti-patterns:

1. **`if / else if` chains instead of `match` branches** — repeated comparisons on the same scrutinee or manual `is None` branching where exhaustive `match` or `??` is clearer and safer.
2. **Repeated loop actions** — manual `while i < xs.len()` index loops, list-rebuild copy/truncate loops, and copy-pasted loop skeletons that obscure intent.
3. **State handling without state machines & native lifecycle control** — parallel `[T]` stacks / `Map<K, V>` tables drifting in lockstep, stringly-typed mode/status tags, transient per-phase fields living flat on long-lived structs (bulk-reset across multiple methods), and manual `Push*`/`Pop*` lifecycle pairs bypassed by early `return`/`break`/`continue`.

This RFC introduces a **self-hosted AST linter written in Grapheme** (`compiler/lint.gr`), wired into `grapheme lint`, verified to pass cleanly on itself (**0 findings, 0 suppressions**), and compilable to a zero-leak native LLVM binary.

## 2. Rule Catalog (v1 — 10 Structural Rules)

### 2.1 Match over `if` (`control-flow`)
- **`prefer-match-if-chain`** — `if / else if` chain (≥ 2 branches) testing the same scrutinee with `==`, `!=`, or `||` of equality tests against constants/enum variants/strings.
- **`prefer-coalesce-optional`** — `if x is None { fallback } else { x }` or `let mut y = fallback; if !(x is None) { y = x }` replaceable with `x ?? fallback` or `match`.
- **`collapsible-if`** — nested `if a { if b { ... } }` with no `else` branch, collapsible to `if a && b { ... }`.

### 2.2 Repeated Loop Actions (`loops`)
- **`manual-index-loop`** — `let mut i = 0; while i < xs.len() { ... xs.get(i) ...; i += 1 }` replaceable with `for item in xs` or `for i in 0..n`.
- **`manual-list-rebuild-loop`** — `while`/`for` loop whose primary action is rebuilding a list element-by-element via `next = next.push(xs.get(i))` or `out = out.push(item)`.
- **`repeated-loop-skeleton`** — structurally identical multi-statement loop AST skeletons (normalized over local identifiers and literals) repeated ≥ 3 times (or ≥ 2 times for substantial loops) within the same file.

### 2.3 State Machines & Lifecycle Control (`state-lifecycle`)
- **`parallel-state-collections`** — struct holding ≥ 2 parallel `[T]` stacks updated in lockstep across methods, or ≥ 3 `Map<K, _>` tables keyed by the exact same key type `K` -> collapse into a single frame/record struct (`[LoopFrame]`, `Map<K, Record>`).
- **`stringly-typed-state`** — same variable, parameter, or field compared with `==`/`!=` against ≥ 2 distinct string literals within a function (or ≥ 3 across an `on` block) -> model as a typed `enum`.
- **`flat-phase-state-reset`** — ≥ 4 fields on the same `struct` bulk-reset to empty/zero/false/`None` together across ≥ 2 distinct methods -> extract an explicit phase/session struct or state-machine `enum`.
- **`unbalanced-lifecycle-pair`** — paired lifecycle calls (`Push*`/`Pop*`, `Enter*`/`Exit*`, `Begin*`/`End*`, `Open*`/`Close*`, `Acquire*`/`Release*`, `Lock*`/`Unlock*`) where an early `return`, `break`, `continue`, or `fail` exits between open and close without invoking the matching close call.

## 3. Inline Suppression

Line-level and file-level comment directives require zero grammar changes:
- `// lint-allow: <rule-id>` (or comma-separated rules, or `all`) placed on the same line or the immediately preceding line suppresses matching findings at that span.
- `// lint-allow-file: <rule-id>` anywhere near the top of a file suppresses matching rules for the entire file.

## 4. Architecture & CLI Surface

- **`compiler/lint.gr`** imports `./span.gr`, `./ast.gr`, and `./parser.gr` (5-module dependency closure: `span`, `token`, `lexer`, `ast`, `parser`, `lint`), exposing:
  - `LintSource(file: String, source: String) -> LintOutput`
  - `LintFiles(files: [LintFileInput]) -> LintReport`
  - `FormatLintReportText(report: LintReport) -> String`
  - `FormatLintReportJson(report: LintReport) -> String`
- **`grapheme lint <path>... [--format text|json] [--deny warnings] [--rule <id>]`:**
  - Expands `.gr` files and directories recursively in deterministic sorted order.
  - Runs the self-hosted `compiler/lint.gr` engine.
  - Exits `0` by default (or `1` when `--deny warnings` is set and findings > 0, or on parse errors).

## 5. Acceptance Criteria

1. Unit & integration tests cover every rule (both positive triggers and clean negative cases) plus inline `lint-allow` and `lint-allow-file` suppressions.
2. **Self-dogfooding gate:** `compiler/lint.gr` lints **itself** with **0 findings and 0 suppressions**.
3. **Native LLVM zero-leak gate:** `compiler/lint.gr` compiles via `compiler/llvm.gr` to a native LLVM binary that runs with `live_allocs=0 live_bytes=0` and matches Stage 0 output identically.
4. `grapheme lint` CLI tests verify text/JSON output, `--deny warnings` exit codes, and running against `compiler/*.gr`.
5. Follow-up PR (RFC-0017 Phase 2) will clean up the compiler findings reported by the linter across `compiler/*.gr`.

## 6. Verified Results (Phase 1)

- **Self-dogfooding gate (`compiler/lint.gr` linting itself):** **`0` findings, `0` parse errors, `0` `// lint-allow` suppressions** (both via `self_hosted_lint` and `grapheme lint compiler/lint.gr --deny warnings`).
- **Rule & suppression coverage (`self_hosted_lint`):** All 10 rules verified with positive/negative cases plus `// lint-allow:` and `// lint-allow-file:` directives.
- **Native LLVM zero-leak gate:** `compiler/lint.gr` compiles via `compiler/llvm.gr` + `clang -O2` and runs natively with **`allocs=0 bytes=0 frees=1434`**.
- **Initial Compiler Audit (`compiler/*.gr`, 11 files, 0 parse errors):** **97 findings** queued for Phase 2 cleanup:
  - `control-flow`: `prefer-match-if-chain` (7), `prefer-coalesce-optional` (3), `collapsible-if` (4)
  - `loops`: `manual-index-loop` (25), `manual-list-rebuild-loop` (5), `repeated-loop-skeleton` (16)
  - `state-lifecycle`: `parallel-state-collections` (4), `stringly-typed-state` (12), `flat-phase-state-reset` (1), `unbalanced-lifecycle-pair` (20)


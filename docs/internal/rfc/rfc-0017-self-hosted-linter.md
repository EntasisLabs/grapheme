# RFC-0017: Self-Hosted Grapheme Linter (`compiler/lint.gr` & `grapheme lint`)

- **Status:** Implemented (Phase 1 — Self-Hosted Linter & CLI; Phase 2 — Compiler Cleanup & Permanent Zero-Finding Gate)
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
- **`prefer-pipe-chain`** — three or more consecutive straight-line reassignments of the same mutable variable where each step calls a function with that variable as the first written argument (`x = Fn(first: x, ...)`). Suggests the equivalent `|>` chain. Does not fire on one or two reassignments, loops, conditionals, or non-first-argument uses.

### 2.2 Repeated Loop Actions (`loops`)
- **`manual-index-loop`** — `let mut i = 0; while i < xs.len() { ... xs.get(i) ...; i += 1 }` replaceable with `for item in xs` or `for i in 0..n`.
- **`manual-list-rebuild-loop`** — `while`/`for` loop whose primary action is rebuilding a list element-by-element via `next = next.push(xs.get(i))` or `out = out.push(item)`.
- **`repeated-loop-skeleton`** — structurally identical multi-statement loop AST skeletons (normalized over local identifiers and literals) repeated ≥ 3 times (or ≥ 2 times for substantial loops) within the same file.

### 2.3 State Machines & Lifecycle Control (`state-lifecycle`)
- **`parallel-state-collections`** — struct holding ≥ 2 parallel `[T]` stacks updated in lockstep across methods, or ≥ 2 `Map<K, _>` fields keyed by the same key type `K` that are written in lockstep (sibling `r.a = r.a.set(k, ..)` / `r.b = r.b.set(k, ..)` statements with the same receiver and key) -> collapse into a single frame/record struct (`[LoopFrame]`, `Map<K, Record>`). Same-key maps that are distinct namespaces (never written together) are not parallel state.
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
- **Initial Compiler Audit (`compiler/*.gr`, 12 files including `codegen.gr`, 0 parse errors):** **115 findings** (97 across the 11 LLVM-pipeline files + 18 in `codegen.gr`) queued for Phase 2 cleanup:
  - `control-flow`: `prefer-match-if-chain` (8), `prefer-coalesce-optional` (5), `collapsible-if` (4)
  - `loops`: `manual-index-loop` (28), `manual-list-rebuild-loop` (5), `repeated-loop-skeleton` (22)
  - `state-lifecycle`: `parallel-state-collections` (5), `stringly-typed-state` (17), `flat-phase-state-reset` (1), `unbalanced-lifecycle-pair` (20)

## 7. Verified Results (Phase 2 — Compiler Cleanup & Permanent Gate)

- **Linter rule refinement (`compiler/lint.gr`):** `parallel-state-collections` for `Map<K, _>` fields now checks for sibling lockstep writes (`r.a = r.a.set(k, ..)` + `r.b = r.b.set(k, ..)` on the same receiver and key), eliminating false positives on distinct-namespace symbol tables (`ProgramSymbols`, `LlvmCodegen` caches) while continuing to catch true parallel maps (`OwnEnv`).
- **Compiler cleanup (`compiler/*.gr`, all 12 modules):** **115 findings → 0 findings, 0 parse errors, 0 `// lint-allow` suppressions**:
  - **State & lifecycle:** consolidated `OwnEnv` into a single `Map<Int, SlotInfo>` (`ownership.gr`), collapsed lockstep scope/loop stacks into typed `ScopeFrame` (`codegen.gr`) and `LlvmScopeFrame`/`LlvmLoopFrame` (`llvm.gr`), centralized per-function transient resets in `ResetFnBuffers` (`llvm.gr`), renamed `mir.gr`'s non-opening `PushScopeEntry` to `BindScopeEntry` and balanced all `PushScope`/`PopScope` pairs (`mir.gr`, `llvm.gr`).
  - **Control flow:** replaced stringly-typed `op`/`method`/`main_mode`/`head.lexeme` and `TokenKind` `if`/`else if` chains with `match`, simplified `is None` guards with `??`, and collapsed nested `if`s with `&&`.
  - **Loops:** converted manual index `while` loops to `for item, i in xs` / `for i in a..b`, converted dynamic BFS/worklist drains to explicit `loop`, and extracted shared helpers (`ParseIdentTuple`, `ParseFieldDefs`, `ParseMethodBlock`, `BindFreshOwnedLocal`/`BindFreshOwnedNames`, `EmitExprsToTmps`/`EmitNamedArgsToTmps`, `EmitArcVariantField`, `FormatEnumPayloadFieldLlvm`, `ListHasItem`/`ListContinues`).
- **Permanent compiler lint gate (`self_hosted_lint`):** `self_hosted_linter_gates_all_compiler_modules_at_zero_findings` dynamically discovers every `compiler/*.gr` file, forbids `// lint-allow-file`, and asserts **0 findings** across all 12 files.
- **Native LLVM zero-leak lint gate:** `allocs=0 bytes=0 frees=1463`.
- **3-stage LLVM fixed-point bootstrap (`self_hosted_llvm_bootstrap`):** `stage1.ll == stage2.ll == stage3.ll` (4,744,388 bytes LLVM IR, Stage 1 = 558ms, Stage 2 = 556ms, **`allocs=0 bytes=0 frees=5265300`**).
- **3-stage C99 fixed-point bootstrap (`self_hosted_bootstrap`):** `stage1.c == stage2.c == stage3.c` (4/4 passed).
- **All self-hosted & CLI suites green:** `self_hosted_lexer` (4/4), `self_hosted_parser` (5/5), `self_hosted_compiler_m3` (4/4), `self_hosted_llvm` (6/6), `self_hosted_llvm_memory` (2/2, `live_allocs=0`), `self_hosted_lint` (5/5), `build_llvm` (1/1), `lint_cli` (2/2), `rustfmt --edition 2024 --check`, and `cargo clippy --workspace --all-targets -- -D warnings`.



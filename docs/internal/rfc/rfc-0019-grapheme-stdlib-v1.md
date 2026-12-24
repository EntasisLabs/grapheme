# RFC-0019: Grapheme Standard Library Written in Grapheme v1

- **Status:** Draft (design RFC; no implementation in this change)
- **Authors:** language + runtime
- **Created:** 2026-12-24
- **Depends on:** RFC-0005 (Wasm-Compilable Stdlib Layering), RFC-0006 (Runtime-in-Wasm), RFC-0008 (Core Data Types), RFC-0009 (Ownership & Borrowing), RFC-0010 (Generics), RFC-0011 (Contracts & Signs), RFC-0012 (Loops), RFC-0013 (Self-Hosted Compiler), RFC-0014 (Sized Primitives), RFC-0015 (Unboxed LLVM Backend), RFC-0016 (Deterministic ARC), RFC-0018 (First-Class Data / Data IR)
- **Related in-flight work (out of scope here):** RFC-0018 Phase 2 data runtime support; a separate RFC on hosting the runtime in Grapheme and emitting machine code directly

## Summary

Grapheme today has **no standard library written in Grapheme**. What programs call “stdlib” is:

1. **Language built-ins** — types, operators, and methods lowered by the compiler (`String.len`, `[T].push`, `Map.get`, RFC-0014 overflow methods, `char.*` / `bytes.*` / `str.*` namespaces).
2. **The Rust crate `grapheme-stdlib`** — JSON-envelope host operations (`core.*`, `json.*`, `http.*`, `sql.*`, …) dispatched by `grapheme-runtime`.
3. **Runtime-owned host modules** that are not in that crate (`memory`, `secrets`, `docs`, `policy`, `runtime`).
4. **Capability modules and plugins** (`data`, `media`, `pdf`, `image`, `plot`, plus external `grapheme.capability/v1` packages).

This RFC proposes a **Grapheme-authored library of `.gr` modules** that sits **beside** those surfaces. It does not remove existing execution targets, the Rust crate, capability modules, or host policy. Pure algorithms that the language can already express (`compiler/*.gr` already reimplements many of them ad hoc) become importable Grapheme code. Operations that need clocks, entropy, files, sockets, TLS, databases, secrets, or process execution stay **host capabilities**.

The library is a design proposal only. **Grapheme syntax decisions belong to Tom.** The import approach, reserved-prefix spelling `std::` (for example `"std::strings"`), prelude, and export rule are decided in sections 10 and 12. This RFC does not add a new keyword.

## 1. Motivation

The self-hosted compiler (`compiler/*.gr`) is already a multi-thousand-line Grapheme program. It cannot call `core.split`, `json.parse`, or `io.read_text` on the C99 / LLVM native paths, so it reimplements string helpers, list joins, and map lookups with language methods (`len`, `get`, `push`, `slice_chars`, `starts_with_at`, …). User programs on the Rust interpreter path instead call loosely typed `core.*` / `json.*` pipeline ops.

That split has four costs:

1. **No shared Grapheme library.** Helpers live in `compiler/llvm.gr`, `compiler/types.gr`, and similar files, copied rather than imported.
2. **Two programming models.** Workflow pipelines use `import core from "grapheme/core"` and `$current`. Statement-body programs use typed methods and cannot reuse those pipeline ops as ordinary functions.
3. **Native and Wasm paths do not share one stdlib story.** Stage B and `grapheme-wasm` execute a Wasm-safe subset of the Rust crate. C99 and LLVM execute language methods plus the C runtimes. A `.gr` library can compile on every path that already compiles Grapheme, provided host calls remain explicit capabilities.
4. **Bootstrap risk if this is done carelessly.** `compiler/*.gr`, `runtime/grapheme_rt.h`, `runtime/grapheme_rt.c`, and `runtime/grapheme_llvm_rt.c` are part of the byte-for-byte 3-stage fixed point. Pulling a new library into that closure changes the bootstrap inputs.

Tom wants to start looking at a Grapheme stdlib **without** dropping the Rust crate, capability modules, or any current execution path.

## 2. Non-Goals

1. Implementing the library, changing the compiler, runtime, CLI, or `grapheme-stdlib`.
2. Removing or replacing `crates/grapheme-stdlib`, Wasix plugins, Stage B containers, `grapheme-wasm`, C99, LLVM, AOT, or the Rust SDK interpreter.
3. Deciding new syntax (export keywords, prelude, package URLs, `std::` paths).
4. Hosting the MIR runtime or C allocator in Grapheme (separate RFC).
5. RFC-0018 Phase 2 `DataDriver` / in-memory database execution.
6. Making `sql` / `http` / TLS / Polars / ffmpeg run inside Stage B or `wasm32-unknown-unknown`.
7. A package registry for third-party Grapheme libraries (capability packages already exist; this RFC is the **first-party** library).

## 3. What Exists Today

### 3.1 Language built-ins (compiler + runtimes, not a library)

These are part of the language. A Grapheme stdlib should **call** them, not re-specify them.

**Types (RFC-0008 / RFC-0014):** `Int`/`i64`, `Float`/`f64`, sized integers and floats, `Bool`, `Char`, `String`, `Bytes`, `None`, `T?`, `[T]`, `Map<K,V>`, `Set<T>`, tuples, `struct`, payload `enum`, `Any`/`Json`, `Id<T>` / `Table<T>` (RFC-0018).

**Receiver methods** (typed in `crates/grapheme-compiler/src/statements.rs`; evaluated by the SDK and lowered by C99/LLVM):

| Receiver | Methods |
| --- | --- |
| `[T]` | `get`, `first`, `last`, `push`, `set`, `len`, `is_empty` |
| `Map<K,V>` | `get`, `has`, `set`, `remove`, `keys`, `values`, `len`, `is_empty` |
| `Set<T>` | `has`, `insert`, `remove`, `union`, `intersect`, `diff`, `len`, `is_empty`, `to_list` |
| `String` | `len`, `is_empty`, `to_string`, `len_bytes`, `byte_at`, `char_at`, `char_at_byte`, `next_char_offset`, `slice_bytes`, `slice_chars`, `slice_ref`, `starts_with_at` |
| `Char` | `to_int`, `to_string`, `is_ascii_digit`, `is_ascii_alpha`, `is_ascii_alnum`, `is_whitespace` |
| `Bytes` | `len`, `is_empty`, `get`, `slice`, `concat`, `to_utf8` |
| integers | `to_string`, `wrapping_*`, `saturating_*`, `checked_*` |
| floats / `Bool` | `to_string` |

**Builtin namespaces:** `char.to_int` / `from_int` / classifiers / `to_string`; `bytes.empty` / `from_utf8` / `to_utf8` / `from_list` / `len` / `get` / `slice` / `concat`; `str.len_bytes` / `byte_at` / `char_at_byte` / `next_char_offset` / `slice_bytes` / `starts_with_at`.

**Control, ownership, proofs:** `if` / `match` / `for` / `while` / `loop` / `@max`, `move` / `mut` / `ref`, `throws` / `fail` / `?`, `contract` / `sign` / `on`, `proof`, `test`. These stay language, not stdlib.

`compiler/*.gr` currently lives entirely on this built-in surface. It does not `import` any `grapheme/*` capability module.

### 3.2 Rust crate `grapheme-stdlib`

Package `grapheme-stdlib` 0.15.0 (`crates/grapheme-stdlib`). Dispatch is `module` + `op` with JSON args (`src/registry.rs`). Signatures live in `grapheme-signatures`. Runtime manifests live in `grapheme-runtime` (`module_manifest.rs`).

**Always-on (including Wasm-safe profiles):**

| Module | Ops |
| --- | --- |
| `core` | `echo`, `tap`, `value`, `assert`, `pack_state_data`, `get_state`, `get_data`, `apply_lane`, `map`, `flat_map`, `filter`, `find`, `reduce`, `group_by`, `merge`, `pick`, `validate_schema`, `add`, `sub`, `inc`, `dec`, `mul`, `div`, `mod`, `abs`, `round`, `floor`, `ceil`, `min`, `max`, `clamp`, `eq`, `neq`, `lt`, `gt`, `gte`, `lte`, `inc_field`, `dec_field`, `set_fields`, `split`, `join`, `replace`, `trim`, `lower`, `upper`, `contains`, `get_path`, `set_path`, `has_path`, `len`, `first`, `last`, `slice`, `take`, `skip`, `reverse`, `sort_by`, `unique`, `flatten`, `concat`, `keys`, `values`, `entries`, `omit`, `coalesce`, `starts_with`, `ends_with`, `lines`, `pad_start`, `pad_end`, `to_string`, `to_number`, `to_int`, `to_bool`, `type_of`, `uuid` |
| `json` | `parse`, `stringify` |
| `time` | `now`, `unix`, `parse`, `format`, `add`, `diff`, `sleep` |
| `url` | `encode`, `decode`, `query_stringify`, `query_parse`, `build`, `parse` |
| `encode` | `base64`, `base64_decode`, `hex`, `hex_decode`, `sha256`, `hmac_sha256` |
| `regex` | `test`, `find`, `find_all`, `replace`, `split` |
| `io` | `read_text`, `write_text`, `append_text`, `list_dir`, `exists`, `stat`, `mkdir`, `remove` |
| `env` | `get`, `require`, `has`, `list` |

**Feature `transforms` / `wasm` (RFC-0005):** `csv.to_list` / `stringify`; `yaml.to_json` / `stringify`; `html.to_md` / `clean_text` / `select`.

**Feature `host` (default):** `http` (`get`/`post`/`put`/`patch`/`delete`/`head`/`request`); `web` / `websearch`; `tcp`; `smtp`; `email`; `sql`; `surreal`.

**Capability features (`full`):** `data` (Polars), `pdf`, `image`, `plot`, `media` (ffmpeg).

Also in the crate, not always a user-facing module: `envelope` (`grapheme.host.result.envelope/v1`) and `capability`.

RFC-0005 already classified this crate into Wasm-safe core/transforms vs host-net / host-db / host-native. A Grapheme stdlib should **reuse that classification**, not invent a second one.

### 3.3 Runtime host modules outside the crate

`grapheme-runtime` still publishes manifests for:

| Module | Ops | Why it is host |
| --- | --- | --- |
| `memory` | `store_context`, `load_context`, `summarize_context` | Persistent agent memory |
| `secrets` | `get_secret_handle`, `sign_request` | Secret material; Wasix ABI today |
| `docs` | `native_module_guide`, `native_module_registry`, `native_module_example` | Tooling catalog |
| `policy` | `check_capability`, `check_data_egress`, `require_approval` | Governance |
| `runtime` | `retry_with_backoff`, `checkpoint_state`, `emit_event` | Engine control |

These stay runtime/host. A `.gr` library may later offer typed wrappers; it must not become the policy authority.

### 3.4 Import and module syntax that already exists

Grammar (`grapheme.pest`):

```text
import_decl = {
    "import" ~ import_list ~ "from" ~ string_lit
  | "import" ~ import_kind? ~ ident ~ "from" ~ string_lit
}
```

Resolved today by `crates/grapheme-compiler/src/modules.rs`:

| Form | Example | Meaning today |
| --- | --- | --- |
| Capability namespace | `import core from "grapheme/core"` | Binds a host/stdlib **module id**. Calls are `core.split(...)`. **Not** a `.gr` file. |
| Relative file | `import { Parse } from "./parser.gr"` | Loads and hygienically links another `.gr` module. |
| Parent / project | `import loki from "../lib/loki.gr"`, `import { Nav } from "@/shared/site.gr"` | Same linker; `@/` is the nearest `grapheme.toml` root. |
| Named file import | `import { QueryLogs as Fetch } from "@/lib/loki"` | File paths only. **`import { … } from "grapheme/http"` is rejected.** |
| Type-only | `import types Domain from "./domain.gr"` | Types from a file module. |

There is **no `export` keyword**. Every top-level `query` / `mutation` / `task` / `iterator` / `struct` / `enum` / `contract` / `error` / `const` / … in a file module is importable. Workflow `glyph`s without a store are entrypoints, not library exports. `compiler/*.gr` already uses named and relative imports (`compiler/llvm.gr` imports `./span.gr`, `./ast.gr`, …).

File import detection (`is_file_import_path`) is true for `./`, `../`, `@/`, or any path ending in `.gr`. A specifier such as `"grapheme/std/strings.gr"` would currently be treated as a **file** import and resolved relative to the importer, which is the wrong place for a toolchain library. `"grapheme/core"` does **not** end in `.gr`, so it stays a capability namespace.

Self-hosted C99/LLVM entrypoints take **already-loaded source strings** (`CompileModulesToC` / `CompileModulesToLlvm`). They do not open the filesystem. Bootstrap tests read `compiler/*.gr` from disk and pass the list in. User `grapheme build --emit=llvm` currently feeds a **single** source string (`CompileSourceToLlvm`). Multi-file user programs on native emit are therefore a driver problem as well as a language problem.

### 3.5 Execution paths that must keep working

| Path | What runs | Stdlib today |
| --- | --- | --- |
| **Rust runtime / SDK** | `grapheme-compiler` → MIR artifact → `RuntimeEngine` / `GraphemeEngine` statement evaluator | Full or feature-gated `grapheme-stdlib` + runtime host modules |
| **CLI** | Thin adapter over SDK (`grapheme run`, `compile`, `build`, `session`, `lint`) | Same as SDK; CLI default features `full` |
| **C99 native** | `compiler/codegen.gr` + `runtime/grapheme_rt.c` / `.h` | Language built-ins + C runtime. No `http`/`sql` dispatch in the C runtime. |
| **LLVM native** | `compiler/llvm.gr` + `runtime/grapheme_llvm_rt.c` | Same: unboxed built-ins + ARC runtime. |
| **Runtime-in-Wasm** | `grapheme-wasm` (RFC-0006) | Wasm-safe crate profile: `core` / `json` / `csv` / `yaml` / `html`. Host-only ops fail closed. |
| **Stage B AOT** | `grapheme-aot-container` walker | Same Wasm-safe subset locally; other ops become `grapheme.runtime.host.v1::call.capability`. |
| **Stage A AOT / Wasix plugins** | Native host + optional Wasm plugins | Host adapters or Wasix modules. |
| **Browser / playground** | `grapheme-wasm` / site Wasm | Same constraints as runtime-in-Wasm. |

A Grapheme stdlib is viable on all of these **only if** pure `.gr` code is compiled into the same artifact or native module graph as the user program, and effectful work remains a capability call the current host already knows how to admit or reject.

## 4. What Can Be Written in Grapheme vs What Must Stay Host

Rule of thumb, aligned with RFC-0005: **if it is a deterministic function of Grapheme values, it can be Grapheme. If it needs a clock, entropy, OS, network, device, secret, or foreign engine, it stays a host capability.** Policy checks stay on the host side of every capability call.

### 4.1 Stay language built-ins (do not move into the library)

- Primitive methods and namespaces in §3.1 (including RFC-0014 overflow methods and UTF-8 scanning).
- Collection identity operations that runtimes implement with COW (`push`, `set`, `get`, `len`).
- Operators, casts, `??`, `match`.

Moving these into `.gr` would either lose O(1) runtime hooks or duplicate three backends (SDK evaluator, C99, LLVM). The library should be written **in terms of** these methods.

### 4.2 Good first Grapheme library modules (pure)

These are expressible with current statement-body Grapheme and are already partly open-coded in `compiler/*.gr`:

| Proposed area | Examples | Notes |
| --- | --- | --- |
| Strings | `split`, `join`, `trim`, `lower`/`upper` (ASCII first), `contains`, `starts_with`/`ends_with`, `lines`, `pad_*`, `replace` | Today: `core.*` on the interpreter; missing as typed methods. Unicode case-folding needs an explicit later decision. |
| Lists | `map`/`filter`/`fold` as generic `query`s, `take`/`skip`/`reverse`/`concat`/`unique`, `sort` with `Ord` | RFC-0010 already shows `query First<T>`. Interpreter `core.map(op: "json.parse")` stays a pipeline feature. |
| Maps / sets | `entries`, `from` helpers, merge | `Map.entries` was specified in RFC-0008; method table today has `keys`/`values`. |
| Option / result helpers | `unwrap_or`, `ok_or` once error conventions are chosen | Do not add syntax; use existing `T?` and `throws`. |
| JSON | `parse` / `stringify` for the Grapheme value model | Hard, but pure. Keep the Rust implementation until a differential gate exists. |
| URL | encode/decode, query parse/build | Pure. |
| Encode | hex, base64 | Pure. `sha256` / `hmac_sha256` are pure **algorithms** but are easy to get wrong; keep the Rust/host implementation until a Grapheme version is proven. |
| Time **civil** math | `parse` / `format` / `add` / `diff` on already-obtained timestamps | `time.now` / `unix` / `sleep` stay host. |
| CSV / YAML / HTML | Wasm-safe transforms from RFC-0005 | Pure, but large. Later phase; do not block the first library on HTML. |
| Regex | engine in Grapheme | Possible, not v1. Keep `regex.*` as the Rust crate until then. |

Pipeline-only `core` ops (`echo`, `tap`, `get_state`, `apply_lane`, `set_fields`, `pack_state_data`) are **workflow runtime** operations on `AgentState`. They are not a general-purpose Grapheme library and should remain `grapheme/core` capability calls.

### 4.3 Must stay host capabilities

| Surface | Why |
| --- | --- |
| `http`, `web`, `websearch`, `tcp`, `smtp`, `email` | Network, TLS, provider credentials |
| `sql`, `surreal`, RFC-0018 `DataDriver` adapters | Database engines; core stays driver-free |
| `io.*`, `env.*` | Filesystem and process environment; fail-closed `PolicyGuard` |
| `time.now`, `time.unix`, `time.sleep` | Clock / timer |
| `core.uuid` | Entropy |
| `secrets.*` | Secret handles and signing |
| `memory.*` | Persistent store |
| `policy.*`, capability admission | Governance authority |
| `runtime.*` | Engine control |
| `data` (Polars), `media` (ffmpeg), `pdf` / `image` / `plot` | Native or plugin engines |
| External `grapheme.capability/v1` | Out-of-tree packages |
| C / LLVM allocators, ARC, panic, process entry | Runtime, not library (RFC-0016; separate hosting RFC) |

A Grapheme module **may** wrap a host op in a typed `query` that still lowers to `MirInst::Call { module, op, … }`. The wrapper is library; the op remains a capability. Wrappers must not hide policy, and they must fail closed on paths that do not provide the capability (Stage B host import, Wasm fatal error, native “capability not linked”).

### 4.4 What `compiler/*.gr` should do

Until Tom decides otherwise, **the bootstrap compiler stays on language built-ins only**. After a pure Grapheme stdlib exists and is in the native module graph, compiler files **may** import it — that is a later bootstrap expansion, not a prerequisite for user programs.

## 5. Where a `.gr` Library Would Live

**Decided by Tom on 2026-12-24:** the first-party Grapheme library lives in `stdlib/` at the repo root. `crates/grapheme-stdlib` stays unchanged. Programs name those modules with the locked import prefix `std::`, for example `"std::strings"`, `"std::lists"`, and `"std::maps"`.

```text
stdlib/                 # first-party Grapheme library sources
  README.md
  strings.gr
  list.gr
  map.gr
  json.gr               # later
  …
compiler/               # unchanged bootstrap compiler
runtime/                # unchanged C runtimes
crates/grapheme-stdlib/ # unchanged Rust capability implementations
```

Reasons:

- Sibling of `compiler/` and `runtime/`, which are already the Grapheme-authored native tree.
- Not inside `crates/grapheme-stdlib`, so the Rust crate and the `.gr` library cannot be confused.
- Easy to embed or ship next to `compiler/*.gr` (`GRAPHEME_ROOT` already locates `compiler/llvm.gr` and `runtime/grapheme_llvm_rt.c`).

Do not put the library under `compiler/` — that directory is the bootstrap compiler closure.

The Rust crate **stays**. Over time, pure ops may be **reimplemented** in `stdlib/*.gr` and differentially tested against the crate; the crate remains the interpreter/Wasm implementation until each path compiles the `.gr` library.

## 6. How Programs Would Import It

**Decided by Tom on 2026-12-24:**

- Use only the existing named and namespace **file** imports. No new import syntax.
- No prelude. Every library use is an explicit `import`.
- Resolve first-party library modules through a **reserved toolchain prefix**, distinct from `@/`, pointing at the library root, so a user directory cannot shadow it.
- Do **not** use `"grapheme/std/strings.gr"` (today that is a relative file import) or capability-style `"grapheme/strings"`.
- **Locked spelling (Tom):** the reserved prefix is `std::`. Examples: `"std::strings"`, `"std::lists"`, `"std::maps"`.

`::` already namespaces names in Grapheme: enum variants (`TokenKind::Eof`), imported members (`loki::QueryLogs`, `ui::SiteTheme`), and `call mod::StepName`. The import path itself is a string literal, so `"std::strings"` does not introduce a new token form. Today that string is not a file import (`is_file_import_path` is true only for `./`, `../`, `@/`, or a `.gr` suffix), so the resolver must learn the reserved `std::` prefix; that is an implementation gap, not a parser conflict.

```gr
// Named import of a library module (existing file-import form)
import { Split, Join } from "std::strings"

// Namespace import of a library module (existing file-import form)
import strings from "std::strings"
// strings.Split(...)  or  strings::Split(...)

// Capability imports stay unchanged
import http from "grapheme/http"
import core from "grapheme/core"
```

What already works without new grammar:

- Named imports, aliases, namespace imports, `@/` project imports, diamond linking, cycle detection.

What does **not** work today and still needs a **resolver / driver** change:

- Locating first-party library files from an installed CLI, Wasm playground, or native bootstrap, rather than from the user’s directory. The reserved prefix must resolve to the toolchain library root and must not be shadowable by a user directory.
- Multi-file load on native LLVM/C99 emit and `grapheme-wasm`. Those paths must load more than one source file before native or browser users can import the library.
- Self-hosted linking: the self-hosted path uses one flat namespace, so it must apply the Rust linker’s renaming or check for name collisions.

Capability imports (`import http from "grapheme/http"`) stay as they are. The `grapheme/` prefix currently means **host module id** and is not the stdlib specifier.

Native C99/LLVM and Wasm playgrounds need the same resolved source set the Rust compiler sees. That is a **driver** responsibility: load library modules, pass them into `CheckModules` / link, and keep capability imports as capability imports.

## 7. Availability Across Current Execution Paths

Constraint: **do not drop any path.**

| Path | How a `.gr` library is available | Host capabilities |
| --- | --- | --- |
| Rust SDK / CLI interpreter | Compile library modules with the user program (same linker as `compiler/*.gr` today). Pure functions become MIR / statement bodies. | Unchanged `grapheme-stdlib` + runtime dispatch + `PolicyGuard`. |
| `grapheme-wasm` / browser | Bundle library sources into the Wasm compiler’s virtual filesystem (`MemoryModuleResolver` already exists for in-memory `.gr` files). | Wasm-safe crate ops stay; host-only ops still fail closed. |
| Stage B AOT | Library functions are ordinary MIR in the container. Pure Grapheme needs no new host import. | Host-only ops still `call.capability`. Wasm-safe Rust transforms can remain until Grapheme versions are gated. |
| Stage A / Wasix | Same MIR artifact as today. | Unchanged. |
| C99 native | Driver loads library `.gr` files into `CompileModulesToC` alongside user sources; link `runtime/grapheme_rt.c`. | C runtime has no HTTP/SQL. Effectful programs either stay on the interpreter path or gain an explicit native capability ABI later — **out of scope**; do not pretend C99 currently runs `http.get`. |
| LLVM native | Same as C99 with `CompileModulesToLlvm` + `runtime/grapheme_llvm_rt.c`. | Same honesty: native LLVM today is a language+runtime path, not a full capability host. |

Implications:

1. **Pure library code is the portable subset.** It is the only stdlib that can run on C99, LLVM, Stage B, and the browser without new host ABIs.
2. **Interpreter and CLI keep the full Rust capability set.** A Grapheme wrapper, if added, still calls those ops.
3. **Native emit of multi-file programs** must learn to load imports (user files and stdlib files). The stdlib location and import approach are decided. Today LLVM CLI compile is single-source. That gap exists even without a stdlib; the library makes it unavoidable.
4. **Do not require C99/LLVM to grow `http`/`sql` in order to ship a Grapheme stdlib.** Those remain interpreter/host paths.

## 8. Versioning and Bootstrap

### 8.1 Bootstrap inputs today

Byte-for-byte fixed points (RFC-0013 / RFC-0015 / RFC-0016 / RFC-0017):

- **C99:** `compiler/{span,token,lexer,ast,parser,types,check,ownership,mir,codegen}.gr` + `runtime/grapheme_rt.h` + `runtime/grapheme_rt.c` → `stage1.c == stage2.c == stage3.c`.
- **LLVM:** `compiler/{span,…,mir,llvm}.gr` + `runtime/grapheme_llvm_rt.c` → `stage1.ll == stage2.ll == stage3.ll`.
- `compiler/lint.gr` is gated separately; it is not in the 10-module LLVM bootstrap list.

The self-hosted compiler does not read files. Tests and the CLI supply source strings. Stage 0 is the Rust compiler + SDK evaluator compiling those same `.gr` files.

### 8.2 Rules if a stdlib is added

1. **Do not add `stdlib/*.gr` to the bootstrap closure.** Tom decided `compiler/*.gr` stays on built-ins until a dedicated bootstrap stage. User programs can use the library while `compiler/*.gr` stays built-in-only. That keeps the current fixed point intact.
2. If the compiler later imports the library, **every imported stdlib file becomes a bootstrap input**. Stage 0, Stage 1, and Stage 2 must compile the same bytes. Native drivers must load those files without consulting a user project tree.
3. **C runtime files stay bootstrap inputs.** A Grapheme stdlib does not replace `grapheme_rt.c` or `grapheme_llvm_rt.c`. Allocator, ARC, and panic stay in C unless a separate RFC changes that.
4. Changing a stdlib file that the compiler imports is a **bootstrap-affecting change**, same class as editing `compiler/parser.gr`. Changing a stdlib file the compiler does not import is not.
5. Versioning is decided: no separate version in v1. The library sources ship with the compiler and are embedded in the CLI binary. The Rust crate (`0.15.0` train today) stays on its own crate version.
6. Embedding the stdlib sources in the CLI binary is the decided shipping choice. Released CLIs currently find `compiler/llvm.gr` only on disk, so embedding is the self-contained choice. A library that only exists in a git checkout is not available on the release path.

### 8.3 Compatibility

- Existing `import core from "grapheme/core"` programs keep working.
- Existing language methods keep working.
- A Grapheme `Split` does not silently replace `core.split` unless a later compatibility RFC says so.
- Artifact format stays `grapheme.mir.v1`. Linking library modules is a compile-time concern; the runtime still executes MIR.

## 9. Staged Plan

Docs and decisions first. No compiler change in this RFC.

| Stage | Deliverable | Bootstrap impact | Paths |
| --- | --- | --- | --- |
| **0 — Decisions** | Done. Decisions, including the `std::` import-prefix spelling, are recorded in §10 and §12. | None | All unchanged |
| **1 — Empty tree + load path** | `stdlib/` with a README and one trivial pure module; resolver/driver design notes; still no requirement that `compiler/*.gr` import it | None if compiler does not import | Rust compile of a user file that imports the module; document Wasm/native driver gaps |
| **2 — Pure core library** | Strings + lists + maps written in Grapheme; tests; `compiler/*.gr` still built-in-only | None | Interpreter +, once drivers load multi-file sources, C99/LLVM |
| **3 — Differential pure ports** | Optional Grapheme `json` / `url` / `encode` hex+base64 vs Rust crate | None unless compiler imports them | Interpreter + Wasm-safe paths |
| **4 — Typed host wrappers** | Optional `.gr` facades over `http` / `io` / `sql` that still emit capability calls | None | Interpreter / CLI / host Wasm imports; native remains capability-limited |
| **5 — Compiler dogfood (optional)** | `compiler/*.gr` imports selected stdlib modules | **Yes** — expand bootstrap file lists and fixed-point tests | Native bootstrap |
| **6 — Larger transforms** | CSV / YAML / HTML / regex in Grapheme, if still wanted | Only if imported by the compiler | Wasm-safe paths |

Each implementation stage is a separate change after this RFC. Stages 2+ need the multi-file native driver work called out in §7.

## 10. Decisions (Tom, 2026-12-24)

Tom approved the RFC-0019 recommendations and locked the following on 2026-12-24, including the reserved import-prefix spelling `std::`.

### Q1. Library location — decided

`stdlib/` at the repo root. `crates/grapheme-stdlib` stays unchanged.

### Q2. Import specifier — decided

Use a **reserved toolchain prefix**, distinct from `@/`, resolved to the library root, so a user directory cannot shadow it.

Do **not** use `"grapheme/std/strings.gr"` (relative today) or capability-style `"grapheme/strings"`.

The locked spelling is `std::`, for example `"std::strings"`, `"std::lists"`, and `"std::maps"`. Tom locked this spelling and noted that `std::strings` feels right and that Grapheme already uses `::` for namespacing. That matches the codebase: `::` is the existing qualifier for enum variants and imported members, and the import path is a string literal, so `"std::strings"` does not conflict with the import parser. The current resolver does not yet treat `std::` as a library root; that remains an implementation task.

### Q3. Named imports from library modules — decided

Use only the existing named and namespace file imports. No new import syntax.

### Q4. Prelude — decided

No prelude.

### Q5. Export control — decided

Keep the rule that every top-level definition is importable. No export marker in v1.

### Q6. Dual surface with `grapheme/core` — decided

Keep `grapheme/core` as it is. The Grapheme library is a separate typed API and does not replace `core.*` pipeline ops.

### Q7. May `compiler/*.gr` import the stdlib? — decided

`compiler/*.gr` stays on built-ins until a dedicated bootstrap stage.

### Q8. Versioning — decided

No separate version in v1. The library ships with the compiler. Embed the stdlib sources in the CLI binary. Released CLIs currently find `compiler/llvm.gr` only on disk, so embedding is the self-contained choice.

### Q9. Native capability story — decided

Pure library code only on native in v1. Native capabilities wait for RFC-0020.

### Q10. First modules — decided

First modules: strings and lists, then maps. Before relying on generic helpers across files, test whether a generic definition can be imported from another file.

### Q11. Unicode — decided

v1 is ASCII-only and documented as such. A Grapheme `Trim` should not be built on `Char.is_whitespace` until that built-in behaves the same on the Rust runtime and the C runtimes.

### Q12. Relationship to RFC-0005 Wasm profiles — decided

Keep the Rust `csv`, `yaml`, and `html` Wasm transforms for now. Decide per module after differential tests.

### Prerequisite

Native LLVM/C99 emit and `grapheme-wasm` must load more than one source file before native or browser users can import the library. The self-hosted path must apply the Rust linker’s renaming or check for name collisions because it uses one flat namespace.

## 11. Acceptance Criteria for This RFC

1. The RFC lives at `docs/internal/rfc/rfc-0019-grapheme-stdlib-v1.md` and follows existing RFC numbering.
2. It inventories current built-ins, `grapheme-stdlib`, runtime host modules, and capability modules.
3. It separates Grapheme-writable library code from host capabilities.
4. It proposes a repo location and import approach **without locking syntax**. Those draft criteria are now recorded as decisions in §10 and §12, including the `std::` spelling.
5. It covers Rust runtime/SDK, C99, LLVM, Wasm, and AOT without dropping a path.
6. It records bootstrap constraints for `compiler/*.gr` and the C runtimes.
7. It lists open decisions for Tom. The draft decisions are now recorded, including the `std::` import-prefix spelling.
8. This change is documentation only.

## 12. Decision

**Decided by Tom on 2026-12-24.** The locked v1 choices are:

1. Library location is `stdlib/` at the repo root. `crates/grapheme-stdlib` stays unchanged.
2. Imports use a reserved toolchain prefix, distinct from `@/`, resolved to the library root so a user directory cannot shadow it. `"grapheme/std/strings.gr"` and capability-style `"grapheme/strings"` are rejected. The locked spelling is `std::`, for example `"std::strings"`, `"std::lists"`, and `"std::maps"`. This aligns with existing Grapheme `::` namespacing; the import path remains a string literal and does not conflict with the import parser.
3. Use only the existing named and namespace file imports. No new import syntax.
4. No prelude.
5. Every top-level definition stays importable. No export marker in v1.
6. Keep `grapheme/core` as it is. The Grapheme library is a separate typed API and does not replace `core.*` pipeline ops.
7. `compiler/*.gr` stays on built-ins until a dedicated bootstrap stage.
8. No separate version in v1. The library ships with the compiler. Embed the stdlib sources in the CLI binary; released CLIs currently find `compiler/llvm.gr` only on disk, so embedding is the self-contained choice.
9. Pure library code only on native in v1. Native capabilities wait for RFC-0020.
10. First modules: strings and lists, then maps. Before relying on generic helpers across files, test whether a generic definition can be imported from another file.
11. v1 is ASCII-only and documented as such. A Grapheme `Trim` should not be built on `Char.is_whitespace` until that built-in behaves the same on the Rust runtime and the C runtimes.
12. Keep the Rust `csv`, `yaml`, and `html` Wasm transforms for now. Decide per module after differential tests.

**Prerequisite:** native LLVM/C99 emit and `grapheme-wasm` must load more than one source file before native or browser users can import the library, and the self-hosted path must apply the Rust linker’s renaming or check for name collisions because it uses one flat namespace.

Until implementation: keep `grapheme-stdlib` and all current execution paths; do not add a `.gr` library to the bootstrap closure; do not add syntax.

# RFC-0020: Runtime Hosted in Grapheme & Direct Machine-Code Target

- **Status:** Draft (design only — no implementation in this RFC)
- **Authors:** language + runtime + compiler
- **Created:** 2026-12-24
- **Depends on:** RFC-0006 (Runtime-in-Wasm), RFC-0008 (Core Data Types), RFC-0009 (Ownership, Borrowing & Native Layout), RFC-0013 (Self-Hosted Compiler), RFC-0014 (Sized Primitives), RFC-0015 (Unboxed LLVM Backend), RFC-0016 (Deterministic ARC), RFC-0018 (First-Class Data — adapter/capability layer only)
- **Related (parallel, out of scope here):** RFC-0018 Phase 2 data runtime support; RFC-0019 (Grapheme stdlib written in Grapheme, in-flight draft)

## Summary

This RFC designs two additional hosts/targets that share one runtime boundary. Implementation is out of scope. Every existing compilation target and runtime stays.

1. **Runtime hosted in Grapheme.** Investigate writing the Grapheme *value runtime* (today: C99 `runtime/grapheme_rt.c` and unboxed `runtime/grapheme_llvm_rt.c`) in Grapheme, so collection, ARC, UTF-8, and trap logic can live beside the self-hosted compiler. A Grapheme-written runtime still needs a thin host for process entry, raw memory, and OS I/O.
2. **Direct machine-code target.** Investigate emitting machine code (object and/or executable) without requiring `clang` as the code generator. `--emit=llvm` and `--emit=native` stay. Direct emission sits beside them as a new backend in new files.

Both goals meet at the **runtime ABI**: every native backend today lowers `String` / `[T]` / `Map` / `Set`, ARC, panics, `@max` traps, printing, and compiler-CLI file I/O onto C symbols. A machine-code emitter that cannot name those symbols, and a Grapheme runtime that cannot be linked, cannot ship independently. Targeting different runtimes and languages remains a product requirement: the Rust interpreter/SDK, C99 boxed backend, LLVM unboxed backend, Wasm, and AOT all stay.

RFC-0018 data (`database`, relational `query` / `mutation`, `grapheme-data/1`) stays at the **adapter / capability layer**. C99 and LLVM backends keep their current language coverage. A Grapheme-hosted runtime or machine-code target would consume data through `DataDriver` / `grapheme.capability/v1`.

## 1. Motivation

Grapheme already has several execution hosts:

| Host / target | What runs | Runtime |
| --- | --- | --- |
| Rust interpreter / SDK (`grapheme-runtime`, `grapheme-sdk`) | Verified MIR artifacts, sessions, policy, capabilities | Rust COW (`crates/grapheme-runtime/src/cow.rs`) + `CapabilityHost` |
| C99 boxed native (RFC-0013) | `compiler/codegen.gr` emits C; `cc -std=c99` | `runtime/grapheme_rt.c` + `grapheme_rt.h` (`GrVal`) |
| Unboxed LLVM IR (RFC-0015 / RFC-0016) | `compiler/llvm.gr` emits LLVM 18+ `.ll`; `clang -O2` | `runtime/grapheme_llvm_rt.c` (`GrLlStr` / `GrLlList` / `GrLlMap` / ARC) |
| Wasm | `grapheme-wasm` (runtime-*in*-Wasm, RFC-0006); Stage B AOT containers (RFC-0005); Wasix plugins | Rust / slim walker / plugin ABI |
| AOT | `grapheme build` default `--emit aot` | Stage A JSON / Stage B container |

`grapheme build --emit=native` does **not** emit machine code. It writes temporary LLVM IR and invokes:

```text
clang -O2 -Wno-override-module <tmp.ll> runtime/grapheme_llvm_rt.c -o <bin>
```

There is no in-tree assembler, object writer, or linker. Native executables therefore depend on a host C toolchain even when the compiler itself is self-hosted Grapheme.

Two pressures follow:

- **Dogfood the language on its own runtime.** The compiler is already Grapheme (`compiler/*.gr`). The value runtime that every native binary links is still C. Hosting that runtime in Grapheme is the next self-hosting step *beside* the C runtimes.
- **A native path that does not require LLVM/clang as the code generator.** Direct machine code is useful for bootstrap environments without clang, for inspecting the last lowering step, and for a future in-process object cache. LLVM remains the optimizing native path.

RFC-0006 already separated “runtime compiled *to* Wasm” from “workflow compiled *to* Wasm.” This RFC is the analogous split for native: “runtime written *in* Grapheme” versus “program compiled *to* machine code,” sharing the ABI that C currently implements.

## 2. Goals

1. Treat a Grapheme-hosted value runtime and a direct machine-code backend as **additional** hosts and targets.
2. Inventory the runtime entry points and C runtime calls the current backends already make.
3. State what a runtime written in Grapheme would still need from a host.
4. Describe how direct machine code would sit next to `--emit=llvm` and `--emit=native`, and what object versus executable output would mean.
5. Keep the byte-for-byte fixed-point bootstraps intact: new backends and runtimes are **new files**.
6. Leave target architecture, object format, and any new Grapheme syntax as open decisions for Donato, with options.
7. Keep RFC-0018 data at the adapter/capability layer.

## 3. Non-Goals

1. Implementing either goal in this RFC.
2. Removing or rewriting `compiler/codegen.gr`, `compiler/llvm.gr`, `runtime/grapheme_rt.c`, `runtime/grapheme_rt.h`, or `runtime/grapheme_llvm_rt.c`.
3. Replacing the Rust interpreter/SDK, Wasm, AOT, C99, or LLVM paths.
4. Changing `--emit=native` so that it stops meaning “LLVM IR + `clang -O2` + `grapheme_llvm_rt.c`.”
5. Deciding Grapheme syntax (pointers, `extern`, allocators, `asm`, target attributes, or any other surface).
6. Porting RFC-0018 `database` / relational `query` / `mutation` / Data IR into C99 or LLVM codegen.
7. Specifying a Grapheme stdlib (separate RFC).
8. Choosing a first ISA, object format, calling convention, or linker.
9. `no_std`, kernel, or freestanding targets.
10. Making the C99 bump allocator match LLVM ARC, or unifying the two C ABIs, as a prerequisite.

## 4. Current Runtime Boundary (inventory)

Native compiled Grapheme does not call `RuntimeEngine`. The self-hosted backends emit C or LLVM that links a C value runtime. The Rust engine remains the host for `grapheme run`, sessions, policy, capabilities, Wasm, and AOT.

### 4.1 Process entry points the backends already emit

**C99 (`compiler/codegen.gr` `EmitMainHarness`)**

| `main_mode` | Emitted entry | Runtime / libc calls |
| --- | --- | --- |
| `compiler_cli` | `int main(int argc, char **argv)` | `gr_list_new`, `gr_list_push`, `gr_read_file`, `gr_fn_CompileModulesToC` / `gr_fn_CompileModulesToMirJson`, `gr_list_len`, `gr_field_get`, `gr_str_new`, `gr_write_file`, `fprintf`, `strcmp` |
| `run:<Fn>` | `int main(void)` | `gr_fn_<Fn>()`, `gr_print_val` |
| `none` / empty | no `main` | library-style C translation unit |

C99 `compiler_cli` modes: `emit-c`, `emit-mir`. Bootstrap (`crates/grapheme-sdk/tests/self_hosted_bootstrap.rs`) compiles `compiler/{span,token,lexer,ast,parser,types,check,ownership,mir,codegen}.gr` with `cc -std=c99 -O2` plus `runtime/grapheme_rt.c`.

**LLVM (`compiler/llvm.gr` `EmitMainHarness`)**

| `main_mode` | Emitted entry | Runtime calls |
| --- | --- | --- |
| `compiler_cli` | `define i32 @main(i32 %argc, ptr %argv)` | `@gr_rt_run_compiler_cli` with callbacks `@gr_cli_emit_llvm` and optionally `@gr_cli_emit_mir`; those callbacks use `@gr_rt_str_retain`, `@gr_rt_list_len`, and generated `@gr_drop_*` |
| `run:<Fn>` | `define i32 @main()` | `@gr_fn_<Fn>`, typed `@gr_rt_print_*`, drop of the result |
| `run_memcheck:<Fn>` | same as `run:` plus stats | `@gr_rt_print_mem_stats` |

LLVM `compiler_cli` modes (implemented in C, `gr_rt_run_compiler_cli`): `emit-llvm`, `emit-llvm-run:<Fn>`, `emit-mir`. File I/O is `gr_rt_read_file` / `gr_rt_write_file` inside that C driver. Bootstrap (`self_hosted_llvm_bootstrap.rs`) compiles `compiler/{span..mir,llvm}.gr` with `clang -O2` plus `runtime/grapheme_llvm_rt.c`.

**CLI today**

- `grapheme compile --emit=llvm` prints IR (Stage 0 interprets `compiler/llvm.gr`).
- `grapheme build --emit=llvm` writes `.ll`.
- `grapheme build --emit=native` IR + `clang -O2` + `grapheme_llvm_rt.c` → executable.
- C99 emission is a bootstrap/test path (`emit-c`). `grapheme build --emit` currently accepts `aot|llvm|native`.

### 4.2 C99 boxed runtime (`runtime/grapheme_rt.h` / `grapheme_rt.c`)

Every value is a 16-byte tagged `GrVal`. Struct fields are string-keyed. Allocation is a 4 MiB bump slab plus `malloc` for large blocks; `gr_dec_rc` decrements refcounts and does **not** implement the LLVM runtime’s free-on-zero ARC. There is no `Bytes` tag (`GrTag` stops at sized integers / `f32`). `codegen.gr` only mentions `Ty::Bytes` as a `for`-loop element type of `Int`.

Constructors and core: `gr_none`, `gr_void`, `gr_bool`, `gr_int`, `gr_float`, `gr_f32`, `gr_char`, `gr_sized_int`, `gr_coerce_sized`, `gr_cast`, `gr_retain`, `gr_dec_rc`.

Strings / chars: `gr_str_new`, `gr_str_from_len`, `gr_str_concat`, `gr_str_len`, `gr_str_byte_len`, `gr_str_is_empty`, `gr_str_char_at`, `gr_str_byte_at`, `gr_str_char_at_byte`, `gr_str_next_char_offset`, `gr_str_slice_bytes`, `gr_str_slice_chars`, `gr_str_slice_ref`, `gr_str_contains`, `gr_str_starts_with`, `gr_str_ends_with`, `gr_str_trim`, `gr_str_chars`, `gr_str_split`, `gr_str_lines`, `gr_char_is_ascii_*`, `gr_char_is_whitespace`, `gr_to_string`.

Lists: `gr_list_new`, `gr_list_len`, `gr_list_is_empty`, `gr_list_get`, `gr_list_first`, `gr_list_last`, `gr_list_push`, `gr_list_set`.

Maps / sets: `gr_map_new`, `gr_map_get`, `gr_map_has`, `gr_map_set`, `gr_map_remove`, `gr_map_keys`, `gr_map_values`, `gr_map_len`, `gr_map_is_empty`, `gr_set_new`, `gr_set_has`, `gr_set_insert`, `gr_set_remove`, `gr_set_to_list`, `gr_set_len`, `gr_set_is_empty`, `gr_set_union`, `gr_set_intersect`, `gr_set_diff`.

Structs / tuples / enums: `gr_struct_new`, `gr_tuple_new`, `gr_variant_unit`, `gr_variant_tuple`, `gr_variant_record`, `gr_is_variant`, `gr_field_get`, `gr_field_set`, `gr_field_set_owned`, `gr_field_take`, `gr_tuple_get`.

Operators / traps: `gr_val_eq`, `gr_eq`, `gr_ne`, `gr_add`, `gr_sub`, `gr_mul`, `gr_div`, `gr_rem`, `gr_lt`, `gr_le`, `gr_gt`, `gr_ge`, `gr_not`, `gr_neg`, `gr_bit_not`, `gr_bit_and`, `gr_bit_or`, `gr_bit_xor`, `gr_shl`, `gr_shr`, `gr_truthy`, `gr_is_none`, `gr_assert_cond`, `gr_trap_max_loop`, `gr_panic`.

Dispatch / iteration / host I/O: `gr_builtin_method0/1/2`, `gr_iter_to_list`, `gr_read_file`, `gr_write_file`, `gr_print_val`.

`codegen.gr` emits these by name. Arithmetic, field access, and method dispatch stay in C because the backend is boxed.

### 4.3 Unboxed LLVM runtime (`runtime/grapheme_llvm_rt.c`)

ABI rule: C functions take/return only scalars or opaque `ptr`. RFC-0016 ARC uses `malloc` / `realloc` / `free`, magic poison, and telemetry. `llvm.gr` declares the following `@gr_rt_*` symbols (header block around the `declare` list):

**Traps / assert:** `gr_rt_panic`, `gr_rt_trap_max_loop`, `gr_rt_assert_cond`.

**Boxes:** `gr_rt_box_alloc`, `gr_rt_box_alloc_arc`, `gr_rt_box_retain`, `gr_rt_box_release`.

**Print / convert:** `gr_rt_print_mem_stats`, `gr_rt_print_i64`, `gr_rt_print_u64`, `gr_rt_print_f64`, `gr_rt_print_bool`, `gr_rt_print_char`, `gr_rt_print_str`, `gr_rt_print_none`, `gr_rt_print_void`, `gr_rt_f64_to_u64_sat`, `gr_rt_f64_to_i64_sat`, `gr_rt_i64_to_str`, `gr_rt_u64_to_str`, `gr_rt_f64_to_str`, `gr_rt_bool_to_str`, `gr_rt_char_to_str`.

**Strings:** `gr_rt_str_from_len`, `gr_rt_str_retain`, `gr_rt_str_release`, `gr_rt_str_elem_retain`, `gr_rt_str_elem_drop`, `gr_rt_str_concat`, `gr_rt_str_eq`, `gr_rt_str_cmp`, `gr_rt_str_len`, `gr_rt_str_byte_len`, `gr_rt_str_is_empty`, `gr_rt_str_char_at`, `gr_rt_str_byte_at`, `gr_rt_str_char_at_byte`, `gr_rt_str_next_char_offset`, `gr_rt_str_slice_chars`, `gr_rt_str_slice_bytes`, `gr_rt_str_slice_ref`, `gr_rt_str_contains`, `gr_rt_str_starts_with`, `gr_rt_str_ends_with`, `gr_rt_str_trim`, `gr_rt_str_chars`, `gr_rt_str_split`, `gr_rt_str_lines`. (`gr_rt_str_new` exists in C for the CLI driver; user IR typically uses `from_len`.)

**Chars:** `gr_rt_char_is_ascii_digit`, `gr_rt_char_is_ascii_alpha`, `gr_rt_char_is_ascii_alnum`, `gr_rt_char_is_whitespace`.

**Lists:** `gr_rt_list_new`, `gr_rt_list_set_hooks`, `gr_rt_list_retain`, `gr_rt_list_release`, `gr_rt_list_elem_retain`, `gr_rt_list_elem_drop`, `gr_rt_list_len`, `gr_rt_list_is_empty`, `gr_rt_list_get_ptr`, `gr_rt_list_first_ptr`, `gr_rt_list_last_ptr`, `gr_rt_list_push`, `gr_rt_list_set`.

**Maps / sets:** `gr_rt_map_new`, `gr_rt_map_set_hooks`, `gr_rt_map_retain`, `gr_rt_map_release`, `gr_rt_map_elem_retain`, `gr_rt_map_elem_drop`, `gr_rt_map_len`, `gr_rt_map_is_empty`, `gr_rt_map_has`, `gr_rt_map_get_ptr`, `gr_rt_map_set`, `gr_rt_map_remove`, `gr_rt_map_keys`, `gr_rt_map_values`, `gr_rt_set_union`, `gr_rt_set_intersect`, `gr_rt_set_diff`.

**CLI / host:** `gr_rt_run_compiler_cli`. Telemetry getters `gr_rt_live_allocs`, `gr_rt_live_bytes`, `gr_rt_total_frees` are used by tests; user IR prints stats through `gr_rt_print_mem_stats`.

Checked arithmetic, saturating ops, shifts, and casts are **LLVM IR / intrinsics** (`@llvm.{s,u}{add,sub,mul}.with.overflow.*`, `@llvm.{s,u}{add,sub}.sat.*`, `sdiv`/`udiv`, `ashr`/`lshr`, `zext`/`sext`/`trunc`, …), with overflow/div-zero/shift-range traps branching to `@gr_rt_panic`. A machine-code backend would have to emit equivalent checks itself or call a shared trap helper.

`Ty::Bytes` is sized as `ptr` in `llvm.gr` layout helpers, but the backend does not lower `as_bytes` / `to_bytes` or a `Bytes` runtime object. The Rust COW runtime does implement `CowBytes`. That gap matters if a Grapheme-hosted runtime wants a byte buffer type: the language type exists; the native C runtimes do not fully host it.

### 4.4 Rust interpreter / SDK runtime (stays)

`RuntimeEngine::execute_artifact` / `execute_aot` own format checks, integrity hashes, entrypoints, `PolicyGuard`, module registry, fuel, traces, `StoreSession`, and `CapabilityHost` dispatch. Host primitives (`fs`, `net`, …) and RFC-0018 `DataDriver` live here or in adapters. C99 and LLVM native binaries today are **closed value programs** plus a tiny CLI file harness; they do not enforce capability policy or execute Data IR.

A Grapheme-hosted *value* runtime does not automatically become a Grapheme-hosted *engine*. Porting `RuntimeEngine` (policy, Wasm, sessions) is a larger, separate question and is not required to host `grapheme_llvm_rt.c`’s job in Grapheme.

### 4.5 What the C runtimes call from the OS / libc

Both C runtimes are hosted C99 programs. They use, among others: `malloc` / `calloc` / `realloc` / `free`, `memcpy` / `memmove` / `memset` / `memcmp`, `strlen` / `strcmp` / `strncmp`, `fopen` / `fread` / `fwrite` / `fclose` / `fseek` / `ftell`, `printf` / `fprintf` / `fputc`, `exit`, `getenv` (LLVM mem stats), `ctype` classification, and `math` for float edges. Process `argc`/`argv` arrive from the platform C runtime (`crt`). None of that is expressible as portable Grapheme today without a host.

## 5. Goal A — Hosting the value runtime in Grapheme

### 5.1 Meaning

“Hosting the runtime itself in Grapheme” means providing a **Grapheme implementation of the native value runtime ABI** (the job of `grapheme_rt.c` and/or `grapheme_llvm_rt.c`) that existing or future backends can link, while the C implementations remain available.

It does **not** mean compiling the Rust `grapheme-runtime` crate with a Grapheme compiler (that crate is Rust). It does **not** mean RFC-0006 runtime-in-Wasm. It does **not** mean replacing `RuntimeEngine`.

Two layers, kept distinct:

| Layer | Today | Grapheme-hosted candidate |
| --- | --- | --- |
| Value runtime | C99 boxed + LLVM unboxed C | New `runtime/*.gr` (and maybe a tiny host shim in a **new** C or object file) exporting the same symbols a backend already calls |
| Engine runtime | Rust `RuntimeEngine` | Out of scope for the first hosting slice; remains the governed interpreter |

### 5.2 Why this shares a boundary with machine code

`llvm.gr` already assumes `@gr_rt_*` symbols with a C ABI. A machine-code emitter that wants to run the same programs must either:

- call those same symbols (C runtime, or a Grapheme runtime compiled to an object that exports them), or
- inline the runtime (then the “runtime in Grapheme” *is* the machine-code payload).

Bootstrapping a Grapheme runtime with a Grapheme compiler is circular unless an existing host compiles the first runtime: Stage 0 interpreter, C99 native compiler, or LLVM native compiler. That is the same Stage 0 → Stage 1 pattern as RFC-0013 / RFC-0015.

### 5.3 Language facts that constrain a Grapheme runtime

Observed in the current language and backends, without proposing new syntax:

- User Grapheme has `String`, `[T]`, `Map`, `Set`, structs, enums, sized integers, and (in the type system) `Bytes`. Heap layout is implicit COW/ARC. There is no source-level raw pointer, allocator, or `extern` linkage.
- Native backends already treat heap values as pointers internally; that is a backend ABI. User Grapheme has no pointer type.
- The self-hosted compiler is written against ordinary Grapheme collections. Those collections are implemented **by** the C runtime. A runtime written in Grapheme that itself uses `String` / `[T]` / `Map` still needs *some* implementation of those types underneath — either the existing C runtime (runtime-on-runtime) or a lower layer (bytes + host alloc).
- File I/O for native compiler CLIs is C (`gr_read_file` / `gr_rt_read_file`). The interpreter’s policy-gated `fs` capability is a separate host path.

Therefore a first Grapheme runtime cannot honestly be “pure Grapheme with zero host.” The design question is how thin the remaining host is.

### 5.4 What a Grapheme-written runtime would still need from a host

Regardless of syntax (undecided), a hosted runtime still needs a host to provide:

1. **Process / image entry.** Platform start, `argc`/`argv` or equivalent, exit status. Today: C `main` emitted by the backend, or `gr_rt_run_compiler_cli`.
2. **Raw memory.** Allocate, resize, free, and copy untyped bytes with alignment. Today: `malloc` family. Grapheme collections cannot implement their own headers without this, unless they sit on another runtime.
3. **Byte-addressable buffers.** Read/write `u8` at offsets, bounds-checked or trap. Needed for UTF-8, list element storage, and object headers. `Bytes` is the closest language type; native C backends do not fully implement it yet.
4. **Panic / abort path.** Write a diagnostic and terminate (`gr_panic` / `gr_rt_panic`, `@max` exit 2).
5. **Stdout / stderr.** Print helpers used by `run:<Fn>` harnesses.
6. **File read/write for compiler CLIs.** Bootstrap still needs to load `compiler/*.gr` and write `.c` / `.ll` / MIR JSON. This can stay a host helper even if collection logic moves to Grapheme.
7. **Environment (optional).** `GRAPHEME_MEM_STATS` is LLVM-runtime-only today.
8. **Linker-visible symbols.** Whatever ABI the backends call (`gr_*` or `gr_rt_*`) must be exported from the runtime object the linker sees.
9. **Capability / data adapters, if the binary is more than a closed value program.** HTTP, SQL, RFC-0018 `DataDriver`, policy, clocks for `@timeout`, fuel — these stay host/capability concerns (RFC-0005 / RFC-0018). A value runtime does not absorb them.

The Rust interpreter already gets (1)–(7) from the OS via Rust std. Wasm gets a subset via WASI. A Grapheme native runtime is the same host cut, moved under a Grapheme implementation of collections and traps.

### 5.5 Hosting shapes (open options)

These are investigation options for Donato. This RFC does not pick one, and none of them require changing current C files.

| Option | Idea | Still needs from host | Risk |
| --- | --- | --- | --- |
| **A. Runtime-on-runtime** | Write higher-level helpers in Grapheme; compile them with `llvm.gr` or `codegen.gr`; they still call `@gr_rt_*` / `gr_*` | Entire current C runtime | Little self-hosting gain; useful as a library experiment only |
| **B. Thin host shim + Grapheme collections** | New tiny host file: alloc/free/memcpy, I/O, panic write, process entry. Grapheme implements strings, lists, maps, ARC, UTF-8 | Shim only | Needs a way to manipulate bytes/headers; syntax is an open decision |
| **C. Dual ABI** | Grapheme runtime exports the **existing** `gr_rt_*` (unboxed) and/or `gr_*` (boxed) symbols so `llvm.gr` / `codegen.gr` stay untouched | Shim + linker | Must match C ABI exactly, including hook function pointers on LLVM lists/maps |
| **D. Engine-in-Grapheme later** | MIR walker + policy in Grapheme, value runtime still C or B | Full host + capabilities | Much larger; overlaps the interpreter. Native codegen can proceed without it |

Recommended investigation order if Donato wants a default later: **C on top of B**, unboxed LLVM ABI first (RFC-0016 already has real free and telemetry), C99 boxed ABI second. That recommendation is **not** locked by this RFC.

### 5.6 Compatibility rules for a Grapheme runtime

- New sources live in **new files** (for example `runtime/llvm_rt.gr` and a new shim such as `runtime/grapheme_host_shim.c`). Do not edit `grapheme_rt.c` / `grapheme_llvm_rt.c` to “become” the Grapheme runtime.
- Existing bootstraps keep linking the C runtimes until a **separate** optional bootstrap job is added.
- Differential tests: same inputs through C runtime vs Grapheme runtime, including RFC-0016 zero-leak gates if the unboxed ABI is the target.
- Data stays on adapters: a Grapheme runtime does not embed Postgres/SQLite/`sqlx`.

## 6. Goal B — Direct machine-code target

### 6.1 Meaning

A new backend lowers verified programs to **machine code for a chosen ISA**, without using LLVM as the code generator. Optimization quality is not required to match `clang -O2` in the first slice. Correctness, traps, ARC, and ABI compatibility with a runtime are required.

`--emit=llvm` continues to mean textual LLVM 18+ IR. `--emit=native` continues to mean that IR compiled by `clang -O2` and linked with `runtime/grapheme_llvm_rt.c`.

### 6.2 Where it sits next to the current CLI

Today:

```text
.gr  --compiler/llvm.gr-->  .ll  --clang -O2 + grapheme_llvm_rt.c-->  executable     [--emit=native]
.gr  --compiler/llvm.gr-->  .ll                                                     [--emit=llvm]
```

A direct path would add a sibling:

```text
.gr  --new backend-->  machine code (asm text and/or object and/or executable)
         \-> still links a runtime (C today; Grapheme-hosted later)
```

Flag spellings are **not** decided here. Plausible options for Donato (names only):

- `--emit=asm` — textual assembly for the chosen ISA (inspectable, like `--emit=llvm`).
- `--emit=obj` — relocatable object.
- `--emit=mc` or a distinct `--emit=native-direct` — executable produced without clang-as-compiler.
- Keep `--emit=native` as the LLVM+clang path forever, or later add `--native-backend=llvm|direct`. Changing the meaning of `--emit=native` is a non-goal of the first slice.

`grapheme compile --emit=…` could print asm the way `--emit=llvm` prints IR. Exact CLI wiring is implementation, after the open decisions.

### 6.3 What object output would mean

A **relocatable object** is not a runnable Grapheme program. It would contain:

- Machine code for lowered functions (and generated retain/drop helpers, as `llvm.gr` already emits `@gr_retain_<T>` / `@gr_drop_<T>`).
- Relocations against runtime symbols (`gr_rt_str_concat`, `gr_rt_panic`, …) and against other compilation units.
- Read-only data (string literals, panic messages, type metadata if any).
- Unwind / trap tables only if the chosen ABI needs them. Current native traps are explicit branches to panic.

Object output is the right artifact for: caching, linking a Grapheme runtime object with a Grapheme program object, and using a system linker without clang compiling IR. It still needs a **runtime object** (C today) and a **linker**.

### 6.4 What executable output would mean

An **executable** is a fully linked image the OS can load:

- Program machine code
- Runtime (C or Grapheme-hosted) providing the ABI in §4
- Platform start files / libc as required by the host ABI
- An entry (`main` or `compiler_cli`) equivalent to today’s harnesses

`--emit=native` already produces this executable via clang. A direct executable path must still answer: who links? Options (open):

1. Emit an object and invoke the system linker (`ld` / `lld` / platform linker) without clang compiling IR.
2. Emit an object and still allow clang/cc as **linker driver only**.
3. Write a minimal in-tree linker for a single object format (large; not assumed).

Until linking is decided, the honest first artifact is asm or object, with executable as a later slice.

### 6.5 Lowering source

The LLVM backend lowers from the self-hosted typed AST / ownership view inside `compiler/llvm.gr`. Native compile time does not read `grapheme-artifact` JSON. RFC-0009 already defined CFG MIR, drop glue, and `Native64` / `Wasm32` layout as the native contract.

Options for the machine-code backend’s input (open):

- Same self-hosted pipeline as `llvm.gr` (new `compiler/<backend>.gr`).
- Consume verified MIR (closer to RFC-0009 drop plans).
- Consume LLVM IR (then it is an LLVM backend by another name — out of scope).

This RFC does not choose. It does require that whatever is chosen live in **new** compiler files so `llvm.gr` / `codegen.gr` fixed points stay byte-identical.

### 6.6 ISA, encoding, object format

All open (§9). RFC-0009 `Native64` already assumes 64-bit pointers for x86_64 / aarch64 layout; that is a layout ABI. Which ISA to emit first remains open. Wasm32 remains a separate target family (RFC-0005 / RFC-0006).

### 6.7 Runtime pairing

A direct machine-code program needs the same runtime services as LLVM IR today (§4.3 if unboxed, §4.2 if boxed). The first slice should pick **one** existing ABI and call it. Unboxed `gr_rt_*` is the ABI `--emit=native` already ships. Boxed `GrVal` is the ABI the C99 bootstrap ships. Either can stay. A single binary uses one of those ABIs.

Checked arithmetic currently depends on LLVM overflow intrinsics. Direct emission must reproduce RFC-0014 trap semantics (overflow, div/rem zero, signed `MIN / -1`, shift range, saturating float-to-int) without those intrinsics.

## 7. Bootstrap implications

Two fixed points are load-bearing:

| Pipeline | Modules | Fixed-point artifact | Runtime linked |
| --- | --- | --- | --- |
| C99 (RFC-0013) | 10 files including `compiler/codegen.gr` | `stage1.c == stage2.c == stage3.c` | `runtime/grapheme_rt.c` |
| LLVM (RFC-0015 / RFC-0016) | 10 files including `compiler/llvm.gr` | `stage1.ll == stage2.ll == stage3.ll` | `runtime/grapheme_llvm_rt.c` |

Rules:

1. **New backends are new files** (`compiler/….gr`). Do not add machine-code emission to `llvm.gr` or `codegen.gr`.
2. **New runtimes are new files.** Do not rewrite `grapheme_rt.c` or `grapheme_llvm_rt.c` in place.
3. Existing bootstrap tests keep compiling the same module lists and comparing the same artifacts. A new backend gets its **own** optional bootstrap job later.
4. Stage 0 (Rust interpreter) remains the root that compiles the first Grapheme compiler, including any new backend module, until a native compiler can compile that module.
5. A Grapheme-hosted runtime is compiled by an existing backend first (interpreter eval is not enough to produce a linkable runtime unless a backend emits it). The LLVM path is the natural first compiler for an unboxed Grapheme runtime; C99 remains available.
6. Direct machine-code self-hosting (`stage1.o == stage2.o`) is a later gate and must not be required for the LLVM or C99 fixed points.
7. `compiler/lint.gr` and the zero-finding compiler lint gate apply to any new `compiler/*.gr` once those files exist; this RFC does not add them.

## 8. Data, capabilities, and other hosts

- RFC-0018: core emits `grapheme-data/1`; drivers and `grapheme.capability/v1` adapters execute it under policy. C99 and LLVM backends do not grow `database` syntax as part of this work.
- Capability modules (`http`, `sql`, `fs`, Wasix, serve, UI) stay host-mounted. Native value binaries remain closed unless a future host ABI for capabilities is designed separately.
- Wasm and AOT stay. Direct machine code is not a Wasm replacement. Runtime-in-Wasm (RFC-0006) stays the way to run the **Rust** engine inside Wasm.
- A stdlib written in Grapheme, if accepted in its own RFC, would be ordinary Grapheme compiled by whichever backend the user chooses; it is not specified here.

## 9. Open decisions for Donato

None of the following are decided by this RFC. Each lists options only.

### 9.1 Target architecture (ISA)

- **A.** x86_64 first (matches current Linux bootstrap measurements in RFC-0015).
- **B.** aarch64 first.
- **C.** Both from the start, with a shared lowering and ISA-specific printers.
- **D.** Another ISA (only if a product host requires it).

Also open: baseline features (e.g. SSE2 vs AVX; ARMv8.0 vs later), and whether the first slice is 64-bit only (`Native64`).

### 9.2 Object format

- **A.** ELF (Linux first).
- **B.** Mach-O (macOS).
- **C.** COFF (Windows).
- **D.** Textual assembly only in slice 1; object format later.
- **E.** A Grapheme-specific relocatable container that a later tool lowers to ELF/Mach-O/COFF.

Also open: whether slice 1 emits `.o` at all, or only asm plus an external assembler.

### 9.3 Executable vs object as the first shippable artifact

- **A.** Asm text first (`--emit=llvm` analogue).
- **B.** Relocatable object first.
- **C.** Executable first (implies a linker story immediately).

### 9.4 Linker

- **A.** System linker, Grapheme emits objects only.
- **B.** clang/cc as linker driver only (no IR compile).
- **C.** In-tree linker (not recommended as a first slice; listed for completeness).

### 9.5 Runtime ABI for the first machine-code slice

- **A.** Unboxed `gr_rt_*` (`grapheme_llvm_rt.c`), same as `--emit=native`.
- **B.** Boxed `GrVal` (`grapheme_rt.c`).
- **C.** A new ABI (would split the runtime boundary; needs its own justification).

### 9.6 Which runtime to host in Grapheme first

- **A.** Unboxed LLVM runtime (ARC, free, telemetry).
- **B.** Boxed C99 runtime.
- **C.** Host shim only; collections stay C until syntax exists.
- **D.** Defer Grapheme-hosted runtime until after a machine-code emitter exists (or the reverse).

### 9.7 New Grapheme syntax (explicitly undecided)

A Grapheme runtime or machine-code backend may eventually need surface for some of: raw bytes/pointers, allocation, exported symbols, target/ISA attributes, or inline machine code. **This RFC does not propose spellings, keywords, or grammar.** Options for *whether* syntax is required:

- **A.** No new syntax: runtime stays C; machine-code backend is a compiler implementation detail.
- **B.** New syntax, designed in a follow-up RFC after Donato chooses the host cut in §5.5.
- **C.** Attributes or pragmas only, still a later RFC.

Until that follow-up, implementation must not add language syntax.

### 9.8 Backend input

- **A.** Self-hosted AST/ownership pipeline (like `llvm.gr`).
- **B.** Verified CFG MIR (RFC-0009).
- **C.** Other, with a written reason.

### 9.9 CLI spelling

Leave `--emit=llvm` and `--emit=native` unchanged. New flag names in §6.2 are options for Donato.

### 9.10 Relationship of the two goals

- **A.** Machine-code backend first, still linking the C runtime; Grapheme runtime later.
- **B.** Grapheme runtime first, compiled by existing LLVM/C99 backends; machine code later.
- **C.** Parallel, with a frozen ABI document as the join point.

The shared ABI is the reason they belong in one RFC; the order is Donato’s.

## 10. Staged plan (design / investigation only)

No stage in this plan is authorized to land compiler, runtime, or CLI code until Donato accepts the relevant open decisions. Stages exist so later work can be sliced without touching current fixed-point files.

**Stage 0 — This RFC.** Inventory, boundary, open decisions. Docs only.

**Stage 1 — ABI freeze note (docs).** After Donato picks §9.5 and §9.6, write a short ABI appendix: symbol list, calling convention, object layout comments, trap codes. Still no code. C runtimes remain the reference implementation.

**Stage 2 — Differential harness design (docs / test plan).** Specify how a candidate runtime or machine-code output is compared to Stage 0 and to `--emit=native` binaries: return values, stdout, trap exits, and RFC-0016 `live_allocs=0` where ARC applies. RFC-0018 data programs are **not** required native fixtures.

**Stage 3 — Grapheme runtime prototype (future implementation RFC or slice).** New files only. Compile with an existing backend. Link beside the C runtime. Keep C bootstrap jobs unchanged.

**Stage 4 — Direct asm or object emitter (future).** New `compiler/*.gr`. Call the frozen ABI. Do not change `--emit=native`. Architecture and object format as decided in §9.

**Stage 5 — Link to executable (future).** Per §9.4. Runtime still required.

**Stage 6 — Optional self-host of the new backend.** Separate fixed-point job. Must not alter `stage1.ll` / `stage1.c` comparisons.

**Stage 7 — Optional pairing.** Link machine-code objects against a Grapheme-hosted runtime object. C runtimes remain supported link inputs.

Rollback at every stage is “keep using C runtimes and LLVM/`clang`.”

## 11. Risks

1. **Circular collections.** A Grapheme runtime that uses `String`/`List` needs those types implemented underneath. Mitigation: Stage 1 ABI freeze; option B/C in §5.5; do not pretend the C runtime can disappear in slice 1.
2. **Bootstrap breakage.** Editing `llvm.gr`, `codegen.gr`, or the C runtimes changes fixed-point bytes. Mitigation: new files only.
3. **Two (then three) native ABIs.** Boxed, unboxed, and a Grapheme runtime can drift. Mitigation: pick one ABI per slice; differential tests.
4. **`--emit=native` confusion.** Users already equate “native” with clang. Mitigation: do not reuse that flag for direct emission in the first slice.
5. **Scope explosion.** ISA × OS × object format × linker. Mitigation: §9 decisions before code; one host triple first.
6. **Policy gap.** Native binaries today skip `PolicyGuard`. A Grapheme runtime does not by itself add governance. Mitigation: keep governed execution on the Rust engine unless a later RFC designs a native capability ABI.
7. **RFC-0018 pressure.** Data syntax in native backends would duplicate adapters. Mitigation: §8 non-goal.
8. **Parallel work.** RFC-0018 Phase 2 and a Grapheme stdlib RFC are in flight. This RFC must not edit shared compiler/runtime files those efforts need.

## 12. Acceptance criteria (for this docs RFC)

1. The RFC lives at `docs/internal/rfc/rfc-0020-runtime-in-grapheme-and-direct-machine-code.md`.
2. Existing targets and runtimes are described as remaining in place.
3. Runtime entry points and C runtime calls are inventoried from the current tree.
4. Host requirements for a Grapheme-written runtime are listed.
5. Direct machine code is positioned beside `--emit=llvm` and `--emit=native`, with object vs executable defined.
6. Bootstrap rules require new files.
7. Open decisions for Donato include architecture, object format, and syntax, with options and no syntax chosen.
8. RFC-0018 data stays at the adapter/capability layer.
9. No compiler, runtime, or CLI code changes.

## 13. Decision

Pending Donato’s review of §9. Until then: keep all current hosts and targets; treat a Grapheme-hosted value runtime and a direct machine-code emitter as optional future additions that share the native runtime ABI; do not implement either in this change.

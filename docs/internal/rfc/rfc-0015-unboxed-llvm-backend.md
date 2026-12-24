# RFC-0015: Self-Hosted Unboxed Native LLVM IR Backend

- **Status:** Implemented (Slices 1, 2 & 3 complete)
- **Depends on:** RFC-0009 (Ownership & CFG MIR), RFC-0013 (Self-Hosted Compiler), RFC-0014 (Sized Primitives, Bitwise Ops & Explicit `as` Casts)
- **Implementation:** `compiler/llvm.gr`, `runtime/grapheme_llvm_rt.c`, `crates/grapheme-cli/src/main.rs`

## 1. Motivation

RFC-0013 established a 3-stage byte-for-byte fixed-point self-hosted compiler via a boxed `GrVal` C99 backend (`compiler/codegen.gr` + `runtime/grapheme_rt.c`). Every scalar and struct in that backend is carried inside a 16-byte tagged `GrVal` union, and struct fields are accessed by string-keyed runtime lookups.

RFC-0015 introduces a **self-hosted unboxed LLVM IR backend (`compiler/llvm.gr`)** that emits textual **LLVM 18+ opaque-pointer IR (`.ll`)** directly from Grapheme, compiled and optimized into native machine code by `clang -O2`:

- **Zero C++/FFI compiler dependencies:** Emitting textual `.ll` keeps the entire compiler 100% pure Grapheme with no `llvm-sys`/`inkwell` version lock-in.
- **True unboxed memory layout & SSA registers:** Fixed-width primitives (`u8..f64`), `Bool`, `Char`, value structs, optionals, tagged enums, and tuples map directly to native LLVM IR types and hardware registers.
- **Hardware-native RFC-0014 safety:** Checked arithmetic lowers to `@llvm.{s,u}{add,sub,mul}.with.overflow.*`, saturating arithmetic to `@llvm.{u,s}{add,sub}.sat.*`, and shifts/casts to native LLVM instructions with deterministic trap blocks.
- **Deterministic native bootstrap:** Achieves a byte-for-byte 3-stage self-hosting fixed point (`stage1.ll == stage2.ll == stage3.ll`) across all 10 standalone compiler modules (`span.gr`..`mir.gr` + `llvm.gr`) with zero dependency on the C99 backend.

## 2. Unboxed Type & ABI Mapping

| Grapheme Type | LLVM 18+ IR Type | Notes |
| --- | --- | --- |
| `u8`, `i8` | `i8` | Signedness is carried by operations (`add`/`sdiv`/`udiv`/`ashr`/`lshr`/`icmp slt`/`ult`) |
| `u16`, `i16` | `i16` | Native 16-bit integer |
| `u32`, `i32` | `i32` | Native 32-bit integer |
| `u64`, `i64`, `Int` | `i64` | Native 64-bit integer (`Int` ≡ `i64`) |
| `usize`, `isize` | `i64` | Target pointer width (64-bit on `Native64`) |
| `f32` | `float` | IEEE-754 binary32 |
| `f64`, `Float` | `double` | IEEE-754 binary64 (`Float` ≡ `f64`) |
| `Bool` | `i1` | Native LLVM boolean |
| `Char` | `i32` | Unicode scalar value |
| `Void` | `void` | Function return type |
| `T?` (Optional) | `{ i1, T }` | Unboxed tagged pair (`0` = `None`, `1` = `Some(val)`) |
| `(T0, T1, ...)` | `{ T0, T1, ... }` | Unboxed literal aggregate struct |
| `struct S { f0: T0, ... }` | `%struct.S = type { T0, ... }` | Named LLVM struct; `O(1)` static `getelementptr` field access |
| `enum E` (unit-only) | `i32` | Bare 32-bit discriminant |
| `enum E` (payload) | `%enum.E = type { i32, [N x i64] }` | Unboxed tagged union + `%enum.E.<V>` payload structs; recursive edges `ptr`-boxed via `@gr_rt_box_alloc` |
| `String`, `[T]`, `Map<K,V>`, `Set<K>` | `ptr` | Opaque pointer to typed unboxed COW runtime object (`GrLlStr`, `GrLlList`, `GrLlMap`) |
| `mut T` / `on mut Self` | `ptr` | Opaque pointer to caller's `alloca` slot for in-place mutation |
| `ref T` / `on ref Self` | `T` (scalars) or `ptr` (aggregates) | Zero-copy read-only borrow |

## 3. RFC-0014 Semantics in LLVM IR

### 3.1 Checked Arithmetic (Default `+`, `-`, `*`, `/`, `%`, unary `-`)
- `+`, `-`, `*` on integers call `@llvm.{s,u}{add,sub,mul}.with.overflow.iN`, branch on the overflow flag (`extractvalue { iN, i1 } %res, 1`), and trap via `@gr_rt_panic` on overflow.
- `/` and `%` guard against divisor `0` (and signed `MIN / -1`, `MIN % -1`) before executing `sdiv`/`udiv`/`srem`/`urem`.
- Unary `-` on signed integers guards against `MIN` before `sub iN 0, %x`.
- Floating-point `+`, `-`, `*`, `/` use `fadd`, `fsub`, `fmul`, `fdiv` (with divide-by-zero trap).

### 3.2 Explicit Overflow Control Methods
- `.wrapping_add`, `.wrapping_sub`, `.wrapping_mul` -> raw `add`, `sub`, `mul`.
- `.saturating_add`, `.saturating_sub` -> `@llvm.{u,s}{add,sub}.sat.iN`; `.saturating_mul` -> `@llvm.{u,s}mul.with.overflow.iN` with clamped select.
- `.checked_add`, `.checked_sub`, `.checked_mul` -> `@llvm.{u,s}{add,sub,mul}.with.overflow.iN` converted directly to unboxed `{ i1, iN }` (`None` on overflow, `Some(val)` otherwise).

### 3.3 Bitwise, Shifts & Explicit `as` Casts
- `~` -> `xor iN %x, -1`; `&`/`|`/`^` -> `and`/`or`/`xor`.
- `<<` / `>>` check shift amount `< width` (and `>= 0` for signed shift counts), trapping via `@gr_rt_panic` if out of range; `>>` uses `lshr` for unsigned and `ashr` for signed integers.
- `as` casts lower directly to `zext`/`sext`/`trunc`, `uitofp`/`sitofp`, `fpext`/`fptrunc`, and saturating float→int guards (returning `0` on `NaN`, clamping to `[MIN, MAX]`).

## 4. Phased Delivery Plan (Complete)

1. **Slice 1 (PR #112):** `compiler/llvm.gr` + `runtime/grapheme_llvm_rt.c` — complete unboxed primitives, value structs, tuples, unboxed optionals `{ i1, T }`, RFC-0014 arithmetic/bitwise/shifts/casts/overflow methods, structured CFG, functions and `on Struct` methods (`ref Self` / `mut Self`), and `run:<Fn>` native executable harness compiled via `clang -O2`.
2. **Slice 2 (PR #113):** Unboxed tagged enums (`i32` / `{ i32, [N x i64] }` + recursive payload boxing via `ptr`), `match` lowering, generic monomorphization (`DrainMonoQueue` for functions, structs, and `on Struct<T>` methods), and typed unboxed COW runtime (`String`, `List`, `Map`, `Set`) + collection `for`-loops.
3. **Slice 3 (PR #114):** Full 3-stage LLVM self-hosting fixed-point bootstrap (`stage1.ll == stage2.ll == stage3.ll`), standalone `compiler_cli` native driver (`emit-llvm`, `emit-llvm-run:<Fn>`, `emit-mir`), and `grapheme build --emit=llvm` / `--emit=native` & `grapheme compile --emit=llvm` CLI integration.

## 5. Verified Bootstrap & CLI Metrics

Measured on Linux `x86_64` (`clang 18.1.3 -O2`) compiling all 10 standalone compiler modules (`compiler/{span,token,lexer,ast,parser,types,check,ownership,mir,llvm}.gr`):

| Stage | Description | Result |
| --- | --- | --- |
| Stage 0 → `stage1.ll` | Rust interpreter compiling 10 modules to unboxed LLVM 18 IR | 3,103,063 bytes (`0` parse/type/ownership errors) in 369,593 ms |
| `clang -O2` | Compile `stage1.ll` + `runtime/grapheme_llvm_rt.c` → `./stage1_llvm` | 453 KB standalone binary in 7,821 ms |
| Stage 1 → `stage2.ll` | Native `./stage1_llvm` compiling all 10 compiler modules | 825 ms (`stage1.ll == stage2.ll` byte-for-byte) |
| Stage 2 → `stage3.ll` | Native `./stage2_llvm` compiling all 10 compiler modules | **488 ms** (**757x** faster than Stage 0; `stage2.ll == stage3.ll` byte-for-byte) |
| MIR Verification | Native `./stage2_llvm emit-mir` → `mir_verify::verify_function` | All 180+ compiler functions verified cleanly |

CLI usage:
- `grapheme build <file.gr> --emit=llvm [--out <path.ll>] [--entry <Fn>]`
- `grapheme build <file.gr> --emit=native [-o <bin>] [--entry <Fn>]`
- `grapheme compile <file.gr> --emit=llvm [--entry <Fn>]`


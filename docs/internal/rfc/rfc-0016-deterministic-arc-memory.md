# RFC-0016: Deterministic ARC, Scope-Exit Drop Lowering & Bounded-Memory Native Runtime

- **Status:** Implemented
- **Depends on:** RFC-0009 (Ownership & CFG MIR), RFC-0015 (Self-Hosted Unboxed LLVM 18+ Backend)
- **Implementation:** `runtime/grapheme_llvm_rt.c`, `compiler/llvm.gr`, `crates/grapheme-sdk/tests/self_hosted_llvm_memory.rs`, `crates/grapheme-sdk/tests/self_hosted_llvm_bootstrap.rs`

## 1. Motivation

RFC-0015 delivered a 453 KB self-hosted unboxed LLVM 18+ compiler with a byte-for-byte 3-stage fixed point (`stage1.ll == stage2.ll == stage3.ll`) compiling all 10 compiler modules in 488 ms. However, its initial runtime (`runtime/grapheme_llvm_rt.c`) used an append-only 4 MB bump-slab allocator where `gr_rt_list_release` / `gr_rt_map_release` decremented `rc` without freeing memory, `GrLlStr` and recursive ADT boxes (`gr_rt_box_alloc`) were never released, and `compiler/llvm.gr` did not emit scope-exit or temporary drops.

That is fast for short-lived CLI commands, but long-running native Grapheme programs (servers, language tooling, `grapheme-ui` / `rndr` desktop apps, and iterative compiler pipelines) require **bounded memory with deterministic destruction and zero GC pauses**.

## 2. Runtime Architecture (`runtime/grapheme_llvm_rt.c`)

### 2.1 Real Heap Allocation + Telemetry & Poison Guards
- Replace the append-only bump slab with `malloc` / `realloc` / `free`.
- Track live heap telemetry in `O(1)`:
  - `gr_rt_live_allocs() -> i64`
  - `gr_rt_live_bytes() -> i64`
  - `gr_rt_total_frees() -> i64`
- Stamp every ARC object header with a 32-bit type magic (`GR_MAGIC_STR`, `GR_MAGIC_LIST`, `GR_MAGIC_MAP`, `GR_MAGIC_BOX`) and poison it to `GR_MAGIC_FREED` immediately prior to `free()` to deterministically trap double-frees and use-after-frees.

### 2.2 Single-Allocation `GrLlStr`
- Allocate `GrLlStr` header and UTF-8 bytes in a single `malloc(sizeof(GrLlStr) + byte_len + 1)` with `s->data = (char *)(s + 1)`.
- `gr_rt_str_retain(s)` / `gr_rt_str_release(s)` manage refcounts and free on `rc == 0`.

### 2.3 Element-Hooked `GrLlList` & `GrLlMap` / `Set`
- `GrLlList` carries optional `elem_retain` / `elem_drop` callbacks (`NULL` for scalar/POD types such as `u8`, `Int`, `Rgb` so POD lists have zero per-element overhead).
- `GrLlMap` carries optional `key_retain`, `key_drop`, `val_retain`, `val_drop` callbacks (with `key_kind == 1` strings handled automatically).
- On unique (`rc == 1`) growth, `gr_rt_list_push` and `gr_rt_map_set` grow via `realloc` / free old bucket arrays instead of leaking old buffers.
- On `rc > 1` COW clone, containers invoke `elem_retain` / `key_retain` / `val_retain` on copied elements and decrement the source container's `rc`.
- On overwrite (`list_set`, `map_set`), deletion (`map_remove`), or `rc == 0` deallocation, containers invoke element drop callbacks before freeing storage.

### 2.4 Refcounted Recursive ADT Boxes (`GrLlBoxHdr`)
- `gr_rt_box_alloc(bytes, drop_fn)` allocates a 24-byte `GrLlBoxHdr` (`magic`, `rc`, `payload_bytes`, `drop_fn`) immediately before the returned payload pointer (`return (void *)(hdr + 1)`), preserving all existing LLVM GEP field offsets.
- `gr_rt_box_retain(ptr)` / `gr_rt_box_release(ptr)` recursively drop child payloads via `hdr->drop_fn(ptr)` and `free(hdr)` when `rc == 0`.

## 3. Compiler ARC & Drop Lowering (`compiler/llvm.gr`)

### 3.1 The +1 Owned-Value Invariant
Every evaluated expression of an ARC-managed type (`String`, `List<T>`, `Map<K,V>`, `Set<K>`, or any struct, enum, tuple, or optional transitively containing an ARC handle) yields a **+1 owned value**:
- **Variable & field reads:** `Expr::Ident(x)` and `Expr::Field(base, f)` retain the loaded value (+1) and release temporary bases. `Expr::Move(Ident(x))` transfers ownership without retaining and stores `zeroinitializer` into `x`'s stack slot (**zero-on-move**).
- **Temporaries:** String ops (`+`, `==`, `!=`, `<..>=`), container methods (`.len()`, `.get()`, `.has()`, `.slice_*()`, `.split()`, `.keys()`, etc.), discarded expression statements (`Stmt::Expr`), and loop iterables consume/release their intermediate operands immediately.
- **O(1) COW fast paths:**
  - Read-only method receivers on local variables / struct fields borrow without retaining or releasing (`EmitBorrowedVal`).
  - Unique self-mutations (`x = x.push(e)`, `self.f = self.f.set(k, v)`, `m = m.remove(k)`) move the container out of its slot (`zero-on-move`), keeping `rc == 1` so the runtime mutates in-place in `O(1)`.
- **Deterministic scope-exit drops:**
  - Every owned local variable in `self.scopes` is dropped in reverse declaration order at scope exit (`PopScope`), early `return` (after evaluating and retaining/moving the return value), `break`, and `continue` (dropping all scopes inside the target loop).
  - Reassignment (`x = new_val`) evaluates `new_val`, loads `old_val`, stores `new_val`, and drops `old_val`.
  - Borrowed pointer parameters (`ref Self`, `mut Self`, `ref T`, `mut T`) are never dropped by the callee.
  - Owned value parameters are dropped by the callee on function exit.
- **Generated `@gr_retain_<T>(ptr)` and `@gr_drop_<T>(ptr)` helpers:**
  - Emitted once per ARC-containing struct, enum (switching on discriminant and dropping fields + recursive boxes), tuple, and optional, and attached to `GrLlList`, `GrLlMap`, and `GrLlBoxHdr` so nested containers and recursive ASTs free completely.

## 4. Acceptance Criteria
1. Exact zero-leak verification: `gr_rt_live_allocs() == 0` and `gr_rt_live_bytes() == 0` after complex workloads covering strings, nested lists/maps/sets, structs with COW fields, tuples, optionals, recursive ADTs, early returns, `break`/`continue`, and reassignments.
2. Bounded-memory 50,000-iteration stress test: `live_allocs == 0` at completion with `total_frees >= 200_000` and constant memory footprint.
3. Zero double-free / use-after-free panics across all runtime magic poison checks.
4. Full 3-stage self-hosted LLVM fixed-point bootstrap (`stage1.ll == stage2.ll == stage3.ll`) remains byte-for-byte identical with dramatically lower peak RSS.

## 5. Verified Results

- **Zero-leak all-types & control-flow gate (`self_hosted_llvm_memory::llvm_deterministic_arc_zero_leaks_across_all_types_and_control_flow`):**
  - Matches Stage 0 differentially (`result=370`), **`live_allocs=0 live_bytes=0 total_frees=187`**.
- **50,000-iteration bounded-memory stress test (`self_hosted_llvm_memory::llvm_bounded_memory_stress_50k_iterations`):**
  - Completes in **`44 ms`**, **`live_allocs=0 live_bytes=0 total_frees=450,000`**.
- **Full 10-module 3-stage self-hosted LLVM fixed-point bootstrap (`self_hosted_llvm_bootstrap`):**
  - Byte-for-byte fixed point **`stage1.ll == stage2.ll == stage3.ll`** (`4,826,872` bytes LLVM IR).
  - Native Stage 1 self-compile: **`516 ms`** (Stage 2: **`566 ms`**).
  - **`GRAPHEME_MEM_STATS=1` on native Stage 2 `emit-llvm`:** **`allocs=0 bytes=0 frees=5,354,016`** (50.46 MB peak RSS).
  - **`GRAPHEME_MEM_STATS=1` on native Stage 2 `emit-mir`:** **`allocs=0 bytes=0 frees=3,543,651`** (all 180+ MIR functions pass `mir_verify`).
- **Strict C99 runtime gate (`clang -std=c99 -O2 -Wall -Wextra -Werror`):** clean with zero warnings.


# RFC-0009 Addendum — Native Compilation Hardening & Memory Layout Specification

- **Status:** Implemented (Planner + CFG MIR + Independent Verifier + Physical COW Runtime)
- **Extends:** [RFC-0009: Ownership, Borrowing, `ref struct`, and Ownership MIR](./rfc-0009-ownership-and-borrowing-v1.md)
- **Scope:** Compiler & runtime hardening ahead of native / Cranelift / LLVM & WASM machine-code emission. Preserves existing `move`, `mut`, `ref`, and `on` source syntax verbatim.

---

## 1. Physical Ownership Semantics & Move vs. Uniqueness

Grapheme values default to **Copy-on-Write (COW) value semantics** backed by reference-counted heap buffers (`CowString`, `CowBytes`, `CowList<T>`, `CowRecord` in `crates/grapheme-runtime/src/cow.rs`).

| Operation | Physical Runtime Behavior | Heap Allocation | Reference Count (`RC`) |
| --- | --- | --- | --- |
| `let b = a` (copy) | Clone RC handle (`Arc::clone`) | **0** | `RC += 1` |
| `let b = move a` | Transfer handle, invalidate `a` | **0** | **Unchanged** |
| `let r = ref a` / `a.slice_ref(s, e)` | Create zero-copy view `{ backing, start, end }` | **0** | Handle shared with view |
| `mut` write when `is_unique()` (`RC == 1`) | Mutate backing storage **in place** | **0** (amortized) | `RC == 1` |
| `mut` write when `!is_unique()` (`RC > 1`) | **COW detach**: allocate fresh private copy, decrement old `RC` | **1** | Old `RC -= 1`, new `RC = 1` |
| `slice.to_owned()` | Materialize independent owned `String`/`Bytes` | **1** | New `RC = 1` |

### Critical Invariant: `move` Does Not Imply Uniqueness

Transferring ownership via `move` avoids incrementing `RC` and invalidates the source binding, but if another copy already shares the underlying buffer (`RC >= 2`), `move` **preserves `RC >= 2`**. Uniqueness (`RC == 1`) is tracked independently on the heap header (via `Arc::strong_count == 1` in the Rust runtime and an atomic/non-atomic refcount word in native codegen). Mutating a moved-but-shared value MUST detach before writing so aliases remain observably immutable.

For `mut` parameters (`Advance(mut lex: Lexer)`), callers pass the slot by **move-in / move-out** (exclusive borrow), so an uniquely owned binding retains `RC == 1` inside the callee and mutates physically in place with zero COW detaches.

---

## 2. Explicit Multi-Block CFG MIR & Independent Verification

Statement-body executables lower to an explicit multi-block CFG (`Vec<MirBlock>`):

- `MirTerminator::Goto { target }` — unconditional jump (branch merges, loop headers, loop back-edges).
- `MirTerminator::Branch { then_block, else_block }` — conditional branches (`if`/`else`, `while` condition, `?` ok/unwind split).
- `MirTerminator::Switch { targets }` — multi-way `match` arm dispatch.
- `MirTerminator::Return { slot }` — explicit return carrying the optional returned slot ID for escape verification.
- `MirTerminator::Unwind` — error exit (`fail`, `?`) after executing deterministic LIFO cleanup.
- `MirInst::AggregateBorrow { dst, sources }` — multi-source borrow provenance (e.g., `ref struct` construction or multi-anchor `on a | b` calls).

### Independent Verification (`crates/grapheme-compiler/src/mir_verify.rs`)

`verify_mir` validates every `MirFunction` via forward fixed-point dataflow analysis over the CFG without trusting HIR:

- **Slot lattice:** `Uninit`, `Live`, `Borrowed`, `Moved`, `MaybeMoved`, `Dropped`.
  - Branch merges joining `Live` + `Moved`/`Dropped` yield `MaybeMoved`.
  - Using (`Copy`, `Move`, `Borrow`, `AggregateBorrow`, `Return`) a `MaybeMoved` slot fails with `error[mir_use_after_move]`.
  - Dropping (`Drop`) a `MaybeMoved` slot is valid (representing a conditional drop flag) and transitions it to `Dropped`.
  - Loop back-edges propagate moves back into the loop header, catching loop-carried use-after-move automatically.
- **Transitive borrow graph:** Every active borrow tracks `(direct_src, root_src, direct_mode, root_mode, direct_path, root_path)` across arbitrary reborrows and `AggregateBorrow` joins.
  - Releasing an intermediate reborrow does not clear transitive locks on the backing `root_src`.
  - Mutably borrowing a `ref struct` (`Read` view) enforces exclusivity on the view binding (`direct_mode = Mut`) while keeping `root_mode = Read` on the underlying borrowed buffer.
- **Exit invariants (normal return, early `Return`, and `Unwind`):**
  - Returned borrows MUST have every transitive `root_src` anchored to a parameter listed in `function.return_on` (`error[mir_ref_escape]`).
  - No non-returned borrow may remain unreleased (`error[mir_unreleased_borrow]`).
  - No non-returned owned local slot may remain `Live` or `MaybeMoved` (`error[mir_leaked_slot]`).

---

## 3. Target-Parameterized Native Memory Layout (`crates/grapheme-compiler/src/layout.rs`)

Two target ABIs are defined:

| Target ABI | `ptr_size` | `ptr_align` | `Int` | `Float` | `Char` | `Bool` | `None` |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `Native64` (x86_64 / aarch64) | 8 | 8 | 8 (align 8) | 8 (align 8) | 4 (align 4) | 1 (align 1) | 0 (align 1, ZST) |
| `Wasm32` (wasm32) | 4 | 4 | 8 (align 8) | 8 (align 8) | 4 (align 4) | 1 (align 1) | 0 (align 1, ZST) |

### 3.1 Heap COW Handles

Owned variable-length or dynamically shared types (`String`, `Bytes`, `[T]`, `Map<K, V>`, `Set<T>`, `Any`, `Json`, and boxed recursive ADT edges) are represented on the stack as a **single non-null pointer** (`size = ptr_size`, `align = ptr_align`, `needs_drop = true`, `has_null_niche = true`) pointing to an RC heap header:

```text
+---------------+---------------+---------------+-------------------+
| strong_count  | len (elems)   | cap (elems)   | payload bytes...  |
| (ptr_size)    | (ptr_size)    | (ptr_size)    | (aligned to T)    |
+---------------+---------------+---------------+-------------------+
```

### 3.2 Borrowed Views (`ref T`)

- **Unsized / sliceable views** (`ref String`, `ref Bytes`, `ref [T]`): **2-word fat pointer** `{ ptr: *const u8, len: usize }` (`size = 2 * ptr_size`, `align = ptr_align`, `needs_drop = false`, `has_null_niche = true` via non-null `ptr`).
- **Sized views** (`ref Struct`, `ref Enum`, `ref Int`, etc.): **1-word thin pointer** `{ ptr: *const T }` (`size = ptr_size`, `align = ptr_align`, `needs_drop = false`, `has_null_niche = true`).

Borrowed views never increment or decrement refcounts on copy or drop.

### 3.3 Optional Niche Optimization (`T?`)

- When `T` has a non-null pointer niche (`has_null_niche == true`: `String`, `Bytes`, `[T]`, `Map`, `Set`, `ref U`, boxed recursive pointers), `T?` encodes `None` as a null pointer (`0`) with **zero extra discriminant bytes**:
  - `size(T?) == size(T)`, `align(T?) == align(T)`.
  - Example on `Native64`: `ref String` is 16 bytes (`(ptr, len)`) and `ref String?` is also 16 bytes (`ptr == 0` encodes `None`).
- Otherwise (`Int?`, `Float?`, `Bool?`, `Char?`, value `Struct?`), `T?` uses a tagged layout `{ tag: u8, pad, payload: T }` where `payload_offset = align_up(1, align(T))`, `align = align(T)`, `size = align_up(payload_offset + size(T), align)`.

### 3.4 Structs, `ref struct`s, and Tuples

Fields are laid out in declaration order using standard C alignment:

```text
cursor = 0
max_align = 1
for field in fields:
    offset = align_up(cursor, field.align)
    cursor = offset + field.size
    max_align = max(max_align, field.align)
total_size = align_up(cursor, max_align)
```

`ref struct`s use the exact same layout rules; their borrowed fields (`ref String`, nested `ref struct`) have `needs_drop = false`, while any owned fields inside a `ref struct` still participate in deterministic drop glue.

### 3.5 Recursive ADTs & Automatic Boxing

- Infinite value-size cycles through structs alone are rejected during HIR verification.
- Recursive enum variants (direct self-recursion such as `Expr::Add(Expr, Expr)` or mutual recursion `Expr -> Stmt -> Expr`) are detected via DFS cycle detection in `layout.rs`.
- Every cyclic field edge inside an enum variant is automatically **boxed** behind a 1-word RC `CowHandle` (`boxed = true`, `size = ptr_size`, `align = ptr_align`, `needs_drop = true`), guaranteeing finite compile-time size and alignment for every valid Grapheme ADT.
- Enum discriminant sizing:
  - `0` or `1` variant: `0`-byte tag (ZST if unit-only).
  - `2..=256` variants: `u8` (`size = 1`, `align = 1`).
  - `257..=65536` variants: `u16` (`size = 2`, `align = 2`).
  - `> 65536` variants: `u32` (`size = 4`, `align = 4`).
- Unit-only enums occupy only their discriminant tag (`needs_drop = false`).
- Payload enums place the active variant's tuple/record payload at `payload_offset = align_up(tag_size, max_variant_align)`, with `total_align = max(tag_align, max_variant_align)` and `total_size = align_up(payload_offset + max_variant_size, total_align)`.

---

## 4. Deterministic Destruction & Drop Glue

1. **Scope exits:** Active borrows are released first (no-op in machine code, verified in MIR), followed by owned locals dropped in strict **reverse declaration order (LIFO)**.
2. **Structs & Tuples:** Fields with `needs_drop == true` are dropped in **reverse field declaration order** (`DropPlan.steps` lists `(field_name, field_offset, drop_kind)` in exact LIFO order).
3. **Tagged Enums:** Drop glue dispatches on the discriminant tag and executes the matched variant's reverse-order field drops (decrementing `strong_count` on boxed recursive handles and freeing when `strong_count` reaches `0`).
4. **Early `return` & Error `Unwind` (`fail` / `?`):** Every early return and error propagation edge lowers to an explicit cleanup sequence in MIR that drops all live/maybe-live owned locals across all enclosing lexical scopes (excluding the returned slot) before emitting `MirTerminator::Return` or `MirTerminator::Unwind`.
5. **Conditional Drop Flags:** Any local slot reaching a `Drop` instruction in `MaybeMoved` state lowers in native codegen to a 1-byte stack drop flag initialized to `1` on `SlotInit`/`Copy`/`Move`-in and cleared to `0` on `Move`-out, guaranteeing at-most-once deterministic destruction across arbitrary CFG branch joins.

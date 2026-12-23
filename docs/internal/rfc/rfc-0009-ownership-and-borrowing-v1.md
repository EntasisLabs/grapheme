# RFC-0009: Ownership, Borrowing, and Scoped Zero-Copy Views v1

Status: Draft (locked-in design baseline alongside RFC-0008)
Authors: language + runtime
Created: 2026-12-22
Target release window: v0.16+ (phased alongside RFC-0008 and executable statement MIR)
Companion RFC: [RFC-0008: Core Data Types v1](rfc-0008-core-data-types-v1.md)

## Summary

Define Grapheme's memory, ownership, mutability, and zero-copy borrowing model without Rust-style `'a` lifetime syntax and without a tracing garbage collector:

1. **Mutable Value Semantics + Copy-on-Write (COW) by default:** `let b = a` shares storage via reference counting in $O(1)$ with zero shared mutable aliasing.
2. **Explicit ownership transfer (`move`):** `let b = move a` transfers ownership without incrementing the reference count and statically invalidates `a`.
3. **Exclusive in-place mutation (`mut`):** `mut` parameters mutate caller-provided bindings in place under a static Law of Exclusivity (no first-class `&mut` escaping into structs).
4. **Zero-copy scoped borrows (`ref` and `ref struct`):** Borrowed views are quarantined to the call stack / lexical scope, infer provenance locally (`let text = ref source`), infer `ref struct` provenance from construction without redundant per-field annotations, and use Grapheme's existing `on <param>` keyword only at operation boundaries (`-> ref String on source`).
5. **Formal static model:** Compile-time **binding state machines** paired with a **reference/borrow graph** supporting multiple concurrent readers, disjoint field borrows, and exact escape checking.
6. **First-class MIR representation:** Ownership transitions (`Copy`, `Move`, `Borrow`, `ReleaseBorrow`, `Drop`) are encoded explicitly in MIR so interpreted, WASI/Wasm, Stage B, and future native backends execute identical semantics.

---

## Core Design Principles

1. **No shared mutable aliasing on values.** Assigning or passing a value never creates hidden mutable aliases. `state` store snapshots, revision diffs, undo history, and static `proof` reasoning (`pure`, `old()`, invariants) remain sound by construction.
2. **No tracing GC.** Pure values cannot form reference cycles, so reference counting never leaks cycles. Cyclic graphs use explicit IDs + `Map<Id, Node>`.
3. **Zero `'a` lifetime sigils.** Local provenance is inferred; boundary lifetime contracts anchor directly to named parameters with `on`.
4. **Quarantined zero-copy borrowing.** `ref` and `ref struct` values cannot escape into `state` stores, `[T]`, `Map<K, V>`, `Set<T>`, regular `struct` / `enum`, or across async `task` boundaries. Ordinary application code stays completely lifetime-free.
5. **Executable semantics live in MIR.** Ownership is not erased during lowering; MIR carries explicit ownership operations that `verify_mir` can validate independently.

---

## 1. Owned Values: COW Value Semantics & Explicit `move`

### 1.1 Default Value Semantics (`let b = a`)

- Small scalars (`Int`, `Float`, `Bool`, `Char`, `None`, unit `enum`) copy trivially by value.
- Heap-backed values (`String`, `Bytes`, `[T]`, `Map<K, V>`, `Set<T>`, `struct`, payload `enum`, tuples containing heap values) are reference-counted (`Arc` / RC) and follow **Copy-on-Write (COW)**:
  - `let b = a` copies the handle (increments RC in $O(1)$).
  - Mutating a binding when its RC == 1 mutates the underlying storage **in place in $O(1)$**.
  - Mutating a binding when its RC > 1 copies only the mutated container first, preserving value isolation for all other holders (including `state` store snapshots and undo history).

### 1.2 Explicit Ownership Transfer (`move`)

```gr
let b = move a
Consume(items: move tokens)
```

Exact semantics of `move x`:
1. **Transfers ownership without incrementing the reference count.**
2. **Statically invalidates `x`.** Any subsequent read, borrow, mutation, or move of `x` (unless `x` is `let mut` and reassigned first) is a compile error (`error[use_after_move]`).
3. **Important clarification on RC:** `move` does **not** guarantee `RC == 1`. If an earlier copy (e.g., `let snapshot = a`) still shares the underlying storage, `RC` remains whatever it was (`>= 2`) and COW still applies on mutation. What `move` guarantees is **zero new RC increment** — so when `a` *is* uniquely owned (`RC == 1`), ownership transfers cleanly with `RC` staying `1`, preserving $O(1)$ in-place mutation without triggering a COW clone.
4. **Move while borrowed is rejected:** Moving `x` (or any parent/child place overlapping an active borrow) while a borrow edge targets it is a compile error (`error[move_while_borrowed]`).
5. **Move of trivial scalars:** Applying `move` to a trivially copied scalar (`Int`, `Bool`, `Char`, `None`) is either a no-op with an optional lint (`lint[unnecessary_move]`) or disallowed; v1 treats it as a valid no-op with a lint so generic/refactored code doesn't break unexpectedly.

---

## 2. Mutability Boundaries: Clarifying `mut` in `query`, `mutation`, and `task`

Grapheme separates **four distinct kinds of mutability**. Conflating them would either break `query` purity or force unnecessary `mutation` wrappers for pure local algorithms (like lexers/parsers).

| Kind of Mutation | Syntax | Observable Outside Caller? | Allowed In | Proof / Store Impact |
| --- | --- | --- | --- | --- |
| **1. Local mutation** | `let mut i = 0` | No (frame-private) | `query`, `mutation`, `task`, `iterator` | Completely pure externally |
| **2. Caller-visible `mut` param** | `query ParseExpr(mut p: Parser) -> Expr` | Only the caller's passed binding (exclusive; equivalent to returning updated `Parser`) | `query`, `mutation`, `task`, `iterator` | Store-pure & effect-free; `old(p)` works in `proof` blocks; caller must pass `mut arg` explicitly at call site |
| **3. Store mutation** | `apply { ... }`, `transition ...` on `state` | Yes — commits a `state` store revision | `mutation`, `task` only (**forbidden in `query`**) | Tracked by `StoreSession` revisions, diffs, undo |
| **4. External effects** | Host capabilities (`http`, `io`, `sql`, …) | Yes — outside the VM | `task` / effect workflows (**forbidden in pure `query` / store `mutation`**) | Governed by `PolicyGuard` and capability grants |

Key call-site rule for **Caller-visible `mut` parameters**:
- Callers must mark mutable arguments explicitly at the call site: `ParseExpr(p: mut parser)`. This ensures neither humans nor LLMs can ever be surprised by an argument being mutated by a `query`.
- **Law of Exclusivity:** Within a single call or overlapping borrow region, a binding passed as `mut` cannot simultaneously be read, borrowed, or passed as `mut` a second time (`foo(a: mut x, b: mut x)` and `foo(a: mut x, b: x)` are both `error[aliasing_mut]`). Disjoint fields of a struct *are* permitted (`swap_parts(a: mut pair.left, b: mut pair.right)`).

---

## 3. Scoped Zero-Copy Borrowing: `ref`, `ref struct`, and `on`

### 3.1 Local Borrow Inference (`let text = ref source`)

Inside a function body, borrow provenance is inferred automatically from the borrowed expression — **no `on` annotation is written on local bindings**:

```gr
let text = ref source               // inferred provenance: { source }
let sub = SliceBytes(text, 0, 5)    // inferred provenance: { source }
```

- Multiple concurrent read-only borrows of the same place are allowed (`let a = ref source; let b = ref source`).
- While any `ref` derived from `source` is live, `source` cannot be mutated or moved (`error[mutate_while_borrowed]`, `error[move_while_borrowed]`).

### 3.2 `ref struct` — Construction-Inferred Provenance

A `ref struct` is a stack/scope-bound aggregate (inspired by C# 13/14 `ref struct`) that may hold `ref` fields and other `ref struct` fields, **without requiring redundant `on` annotations on every borrowed field**:

```gr
ref struct Lexer {
  source: ref String
  pos: Int
}

ref struct TokenView {
  kind: TokenKind
  text: ref String
  span: Span
}
```

- **Construction-inferred provenance:** Constructing `Lexer { source: ref src, pos: 0 }` automatically infers the instance's provenance set as the union of its borrowed fields' provenances (`{ src }`). A `ref struct` holding two borrowed fields from `a` and `b` naturally carries provenance `{ a, b }` with zero lifetime parameters.
- **Strict quarantine (no escaping):**
  - Regular `struct`, `enum`, `error`, `state` stores, `[T]`, `Map<K, V>`, `Set<T>`, and tuples stored in those containers **cannot** contain `ref` or `ref struct` fields (`error[ref_escape]`).
  - `ref` and `ref struct` values cannot live across async `task` suspension/effect boundaries or be captured by escaping closures.
  - Materializing an owned value to escape is explicit: `let owned: String = tok.text.to_owned()`.

### 3.3 Operation Boundary Contracts (`on <param>`)

`on` is reserved for **lifetime contracts crossing operation boundaries**:

```gr
// Explicit `ref` parameter + boundary contract:
query Lexeme(source: ref String, span: Span) -> ref String on source { ... }

// Bare `source: String` with `on source` ALSO borrows `source` at the call site:
query Lexeme(source: String, span: Span) -> ref String on source { ... }

// Returning a `ref struct` tied to an input `mut` ref struct:
query NextToken(mut lex: Lexer) -> TokenView? on lex { ... }

// Multiple possible sources (valid while both `a` and `b` remain alive & unmutated):
query PickPrefix(a: ref String, b: ref String, use_a: Bool) -> ref String on a | b {
  if use_a { return a } else { return b }
}
```

**Critical rule for reference-returning operations:**
- Any parameter named in a return type's `on <param>` clause is **borrowed at the call site** — whether declared `source: ref String` or `source: String` (the `on source` contract implies borrowing `source` rather than copying/moving it into a callee-local temporary that would die on return).
- Passing a temporary rvalue or `move x` to an `on`-anchored parameter when the returned reference outlives the expression is rejected (`error[borrow_of_temporary]` / `error[move_into_on_param]`).
- If an operation returns `ref T` or a `ref struct` without an `on <param>` clause, it is a compile error (`error[missing_on_contract]`) — boundary provenance is never silently guessed across function signatures.

---

## 4. Formal Static Analysis Model: State Machines + Reference Graph

A flat per-variable state machine alone cannot accurately track multiple concurrent readers, disjoint field borrows, reborrows, or transitive escaping references. The compiler therefore combines **two structures** during statement/ownership checking:

### 4.1 Per-Binding Ownership State Machine

Each owned local binding `x` transitions across CFG nodes through:

```text
  [init] ──► Owned ──(move x)──► Moved
               ▲                   │
               └──(reassign mut)───┘

  CFG join(Owned, Moved)      = MaybeMoved
  CFG join(Moved, MaybeMoved) = MaybeMoved
  CFG join(Owned, Owned)      = Owned
```

Rules:
- Reading, borrowing, mutating, or moving a binding in `Moved` or `MaybeMoved` → `error[use_after_move]`.
- Moving an outer-scope binding inside a loop body (where the back-edge re-enters with `Moved` / `MaybeMoved` without definite re-initialization before the back-edge) → `error[move_in_loop]`.
- Reassigning a `let mut` binding in `Moved` or `MaybeMoved` (with no active borrows) transitions it back to `Owned`.

### 4.2 Reference & Borrow Graph (`BorrowGraph`)

Alongside binding states, the checker maintains a directed graph $G = (V, E)$:

- **Place nodes ($V_{\text{place}}$):** Root bindings and field paths (`x`, `pair.left`, `pair.right`, `lex.source`), plus symbolic caller-anchor nodes (`Anchor(param)`) for operation inputs.
- **Borrow nodes ($V_{\text{borrow}}$):** Active `ref` locals, `ref struct` locals, and temporary call-site borrows.
- **Edges ($E$):** Labeled `Read` or `Mut`, pointing from a borrow node to one or more target places (or upstream borrow nodes for reborrows).
  - A `ref struct` node carries edges for each of its borrowed fields (so `TokenView` constructed from `lex.source` has a transitive `Read` edge to `lex.source` → `Anchor(src)`).

**Overlap & Conflict Rules** (two places `p` and `q` *overlap* if `p == q`, `p` is a prefix of `q`, or `q` is a prefix of `p`):
1. **Adding a `Read` borrow on `p`:** Allowed iff `root(p)` is `Owned` (or an active readable `ref`) AND no active `Mut` edge targets any place overlapping `p`. (Multiple `Read` edges on `p` coexist freely.)
2. **Adding a `Mut` borrow on `p`:** Allowed iff `root(p)` is `Owned` (and `mut`) AND **no** active `Read` or `Mut` edge targets any place overlapping `p`.
3. **Mutating or moving `p`:** Allowed iff **no** active `Read` or `Mut` edge targets any place overlapping `p`.
4. **Disjoint field borrows:** `pair.left` and `pair.right` do not overlap, so `Read(pair.left)` + `Mut(pair.right)` (or `Mut(pair.left)` + `Mut(pair.right)`) are simultaneously valid.
5. **Releasing borrows (liveness):** A borrow node's outgoing edges remain active until its **last use** (non-lexical within a block, or end of lexical scope in Slice 1) — releasing the target place cleanly as soon as the borrow is no longer used.
6. **Escape checking:**
   - Returning a value `v`: walk all anchors reachable from `v` in $G$. Every reachable root must be in the function's `on <param>` anchor set; if any local frame variable is reachable → `error[ref_escape]`.
   - Storing `v` into `state`, `[T]`, `Map`, `Set`, regular `struct`/`enum`, or assigning into an outer `mut` binding: reachable borrow set must be **empty** (or for outer `mut` `ref struct` local, must not reach any variable declared inside a narrower inner scope).

---

## 5. First-Class MIR Representation

Ownership transitions are **explicit MIR instructions** in `crates/grapheme-artifact/src/mir.rs`, lowered directly from the checked AST/HIR and verified by `verify_mir`. Every runtime backend (native Rust interpreter, `grapheme-wasm`, `grapheme-aot-container`, and future Wasm/native codegen) executes the same instructions:

```rust
pub enum MirOwnershipMode {
    Read,
    Mut,
}

// Additive MIR instructions for statement-body functions:
pub enum MirInst {
    // ... existing Call, BranchCall, MatchCall, UsingEnter, UsingExit ...

    /// Copy/share a value (COW RC increment for heap values; bitcopy for scalars).
    Copy { dst: u32, src: u32 },

    /// Transfer ownership without RC increment; `src` slot becomes uninitialized.
    Move { dst: u32, src: u32 },

    /// Create a scoped borrow (zero-copy view or exclusive mutable reference) into `src`.
    Borrow {
        dst: u32,
        src: u32,
        mode: MirOwnershipMode,
        path: Vec<String>,
    },

    /// Explicitly terminate an active borrow created in `slot`.
    ReleaseBorrow { slot: u32 },

    /// Deterministically drop/release an owned slot (RC decrement / cleanup)
    /// emitted at scope exit, overwrite of a `let mut`, and early `return` / `fail`.
    Drop { slot: u32 },
}
```

### Runtime Semantics Across Backends

| MIR Instruction | Rust Interpreter / `grapheme-wasm` (`StoreValue`) | Future Native / Wasm AOT Backend |
| --- | --- | --- |
| `Copy { dst, src }` | `slots[dst] = slots[src].clone()` (`Arc::clone` — $O(1)$) | RC increment (or bitcopy for scalars) |
| `Move { dst, src }` | `slots[dst] = mem::take(&mut slots[src])` (zero RC bump!) | Register/slot move; zero RC traffic |
| `Borrow { dst, src, Read, path }` | Zero-copy `StoreValue::Slice` / borrow handle referencing `src` | Fat pointer `(ptr, len)` or direct pointer |
| `Borrow { dst, src, Mut, path }` | Exclusive slot/path pointer into `src`; `Arc::make_mut` on write | `&mut` pointer; in-place write when RC == 1 |
| `ReleaseBorrow { slot }` | Clears borrow handle in `slot` | No-op at runtime (compile-time & MIR-verifier marker) |
| `Drop { slot }` | Drops `slots[slot]` (`Arc` decrement immediately, deterministic!) | RC decrement + free when RC hits 0 |

### Independent MIR Verification (`verify_mir`)

Because ownership is explicit in MIR, `verify_mir` can validate any artifact (even one produced by a future self-hosted `.gr` compiler!) before execution:
- No read/copy/move/borrow from an uninitialized or moved slot.
- Every `Borrow` has a dominating live owner and a balanced `ReleaseBorrow` before the owner is moved or dropped.
- Every owned slot is dropped on all normal and `fail`/`?` exit paths (no leaked slots).

---

## 6. Diagnostics Contract

| Diagnostic Code | Trigger |
| --- | --- |
| `error[use_after_move]` | Reading, borrowing, mutating, or moving a binding in `Moved` or `MaybeMoved` state |
| `error[move_in_loop]` | Moving an outer binding inside a loop body without definite re-init |
| `error[move_while_borrowed]` | Moving a place with an active `Read` or `Mut` borrow edge |
| `error[mutate_while_borrowed]` | Mutating a place overlapping an active `Read` or `Mut` borrow edge |
| `error[aliasing_mut]` | Overlapping `mut` borrow with another `mut` or `Read` borrow |
| `error[ref_escape]` | Returning a borrow not covered by `on <param>`, or storing a `ref`/`ref struct` in an escapable container or `state` store |
| `error[missing_on_contract]` | Operation returns `ref T` or `ref struct` without naming anchor(s) via `on` |
| `error[borrow_of_temporary]` | Binding an `on`-anchored return reference to a temporary rvalue or `move` expression |
| `error[query_store_mutation]` | Attempting `apply`/`transition` on a `state` store inside a `query` (distinct from allowed `mut` local/param) |

---

## 7. Phased Rollout Plan

Ownership rolls out incrementally without blocking RFC-0008's data-type slices:

1. **Stage 0 (RFC-0008 Slice 1 — now):** Land `None`, `T?`, `??`, `is None`, canonical `types.rs`, and `StoreValue::None`. Zero conflict with ownership.
2. **Stage 1 (Executable Statement MIR + `Copy`/`Move`/`Drop`):** Lower statement bodies (`let`, `let mut`, `if`, `match`, `while`, `for`, `return`, `fail`, `?`) to slot-based MIR with explicit `Copy`, `Move`, and `Drop` instructions + binding state-machine checking (`use_after_move`, `move_in_loop`) + `mut` params (`aliasing_mut`, explicit call-site `mut`).
3. **Stage 2 (`ref` & `on <param>` + `BorrowGraph`):** Add `let x = ref src`, `-> ref T on param`, `Borrow`/`ReleaseBorrow` MIR instructions, zero-copy `String`/`Bytes`/`[T]` slices, disjoint field borrows, and MIR ownership verification.
4. **Stage 3 (`ref struct`):** Add `ref struct` declarations with construction-inferred provenance, quarantine enforcement (`ref_escape`), and `on` contracts returning `ref struct` views (`TokenView? on lex`).
5. **Stage 4 (Optional optimization):** Last-use move elision (automatically lowering final reads of owned locals to `MirInst::Move` when no borrows are active) while preserving explicit `move` as a compile-time assertion.

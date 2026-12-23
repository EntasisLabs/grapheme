# RFC-0008: Core Data Types v1 — None, Optionals, Collections, Bytes/Char, Tagged Enums, and Tuples

Status: Accepted — Ready for Slice 1 implementation
Authors: language + runtime
Created: 2026-12-22
Target release window: v0.16+ (phased across four vertical slices)
Companion RFC: [RFC-0009: Ownership, Borrowing, and Scoped Zero-Copy Views v1](rfc-0009-ownership-and-borrowing-v1.md)

## Summary

Upgrade Grapheme's core data-type system from a workflow/JSON-centric baseline (`Int`, `Float`, `Bool`, `String`, `Any`, `Json`, `[T]`, `struct`, unit `enum`, implicit `null`) to a complete, fail-closed algebraic type foundation suitable for general-purpose programs, rich domain modeling, and an eventual self-hosted Grapheme compiler.

| Slice | Additions / Changes | Core Contract |
| --- | --- | --- |
| **Slice 1** | `None` type & value, `T?` optional, `??` coalesce, `is None` / `match` narrowing, hard-remove `null` and dead `!` | Every type is non-optional by default; `T?` = `T \| None`; `?` stays strictly for `throws` error propagation |
| **Slice 2** | `Map<K, V>`, `Set<T>`, safe indexed lookup (`-> V?` / `-> T?`), deterministic ordering | Typed, $O(1)$/$O(\log N)$ collections replacing untyped `Json` bags, with deterministic iteration and serialization |
| **Slice 3** | `Char`, `Bytes`, and $O(1)$ byte-indexed UTF-8 string scanning ops | Linear-time lexing/parsing and binary data without $O(N^2)$ `chars().collect()` slicing |
| **Slice 4** | Payload-carrying `enum` (tagged unions), recursive types, tuples `(A, B)`, exhaustive `match` | Typed AST/HIR/MIR/domain trees and multi-value returns without throwaway wrapper structs |

This RFC also consolidates the compiler's internal type representations (`ast::TypeRef`, `expr_types::Ty`, `statements::Success`) behind a single canonical `types.rs` module during Slice 1 so Slices 2–4 do not duplicate type logic across passes.

---

## Motivation

Today Grapheme has strong workflow orchestration, capability governance, reactive UI views, and static proofs, but its primitive data-type surface has five concrete limitations:

1. **Silent nullability hole (`null`) and dead `!` syntax.** `null` exists as a literal and `expr_types.rs` currently lets `Ty::Null` assign to and compare against every type silently, while `TypeRef`'s GraphQL-era `!` non-null flag is parsed and ignored across `verifier.rs`, `expr_types.rs`, `statements.rs`, and `stores.rs`. Meanwhile, `null` is used only once in `examples/` (`examples/sql-query-params.gr`) and zero times in `grapheme-ui` `.gr` files — making now the ideal moment for a clean break.
2. **No general optional type.** Structs allow `field?: T`, but parameters, return types, locals, and list elements cannot express `T?`.
3. **No typed maps or sets.** Key-value lookup tables, scopes, caches, and sets must drop down to untyped `Json`.
4. **No binary or character primitives.** Text scanning via `core.slice` currently allocates `s.chars().collect()` on every call ($O(N^2)$ over a file), and binary data must be carried as hex/base64 strings.
5. **Unit-only enums and no tuples.** `enum` cannot carry payloads or define recursive trees, and returning multiple values (e.g., `(node, next_pos)`) requires one-off wrapper structs.

## Non-Goals (v1)

1. **User-defined generic declarations** (`struct Box<T>`, `query Map<T, U>`). Only built-in parametric containers (`[T]`, `T?`, `Map<K, V>`, `Set<T>`) are in scope for v1; angle-bracket syntax (`Map<K, V>`, `Set<T>`) is chosen specifically so user-defined generics slot in cleanly later.
2. **Traits / interfaces / typeclasses.** Keyability and equality rules are defined structurally for built-in types in v1.
3. **Sized integer/float families** (`U8`, `I32`, `U32`, `U64`, `F32`). `Int` (`i64`) and `Float` (`f64`) remain the numeric scalars in v1; sized numerics belong to a future low-level/Wasm codegen RFC.
4. **Ownership, borrowing, and executable statement MIR.** Value ownership (`move`, `mut`, `ref`, `ref struct`, `on` boundary contracts, MIR ownership ops) is specified in [RFC-0009](rfc-0009-ownership-and-borrowing-v1.md); executable statement bodies and loops (`while`, `for`) will be specified alongside Stage 1 lowering (RFC-0010).
5. **Implicit truthiness for optionals.** `if opt { ... }` on `opt: T?` is intentionally rejected; conditions require `Bool`.

---

## Part A (Slice 1): `None`, Optionals (`T?`), `??`, and Retiring `null` / `!`

### A.1 `None` Type and Literal

- `None` is a built-in singleton/unit type (`ScalarKind::None`) with exactly one value, also spelled `None`.
- `None` is case-sensitive. Lowercase `none` remains untouched as a style/directive keyword/symbol (`decoration: none`, `transform: none`, `@loop(merge: "none")`).
- `None` also serves as the return type for procedures that return no value (`mutation Reset on Counter -> None`).
- **Hard removal of `null`:** `null` is removed as a literal in `.gr` source. When the parser or type checker encounters bare `null` in value/const/test/proof positions, it emits a dedicated diagnostic:
  - `error[removed_null]: 'null' was removed in favor of 'None'`
- **Hard removal of `!` type suffix:** Trailing `!` on `type_ref` (`String!`, `[Int]!`) is removed because all types are non-optional by default. Encountering `T!` produces a clear migration diagnostic pointing to plain `T`.

### A.2 Optional Type `T?`

- **Syntax:** Any `type_ref` may take a trailing `?`:
  - `String?`, `Int?`, `User?`, `[Token]?` (optional list), `[Token?]` (list of optional tokens), `Map<String, Int?>`.
- **Semantics (`T?` = `T | None`):**
  - `T?` represents either a value of type `T` or `None`.
  - Optionality is flat and idempotent: `(T?)?` normalizes to `T?`; `None?` normalizes to `None` (with a lint warning for redundant `?`).
  - **Auto-lifting (no `Some` wrapper):** Any value of type `T` is directly assignable to `T?`, and `None` is directly assignable to `T?`.
  - **Fail-closed default:** `None` is **not** assignable to any non-optional type `T` (except `Any` / `Json`). The legacy `Ty::Null` wildcard assignability in `expr_types.rs` is removed.
  - **Struct fields:** Existing `bio?: String` syntax remains valid as shorthand for `bio: String?` (omittable in struct literals, defaulting to `None`). Explicitly writing `bio: String?` requires the field unless a default is given (`bio: String? = None`).
  - **Store fields & view props:** `state` fields may be declared `selected: String? = None`. Passing `T?` where a view prop expects `T` is a compile error unless narrowed or coalesced (`selected ?? ""`).

### A.3 Coalesce (`??`) and Narrowing (`is None`, `match`)

- **Coalesce operator `??`:**
  - Precedence: looser than `||`, tighter than `if ... then ... else`. Right-associative (`a ?? b ?? c` parses as `a ?? (b ?? c)`).
  - Short-circuiting: RHS is evaluated only when LHS evaluates to `None`.
  - Typing:
    - If LHS is `T?` and RHS is `T` → result is `T`.
    - If LHS is `T?` and RHS is `T?` → result is `T?`.
    - If LHS is `None` and RHS is `T` → result is `T` (with an optional lint that LHS is always `None`).
    - If LHS is non-optional `T` → compile error (`error[non_optional_coalesce]: '??' requires an optional left-hand operand, found T`).
- **Narrowing with `is None`:**
  - Extend `is_test` in `grapheme.pest` so unit types like `None` do not require parentheses:
    ```gr
    if tok is None {
      return None
    } else {
      // `tok` is narrowed from `Token?` to `Token` here
      let k = tok.kind
    }
    ```
  - Early-exit narrowing: when the `then` branch of `if x is None { ... }` unconditionally diverges (`return` or `fail`), `x` is narrowed to `T` for the remainder of the enclosing block.
  - Equality narrowing (follow-on within Slice 1 if straightforward): `if x != None { /* narrowed to T */ }` and `if x == None { ... } else { /* narrowed to T */ }`.
- **Pattern matching with `match`:**
  - Extend `match_pattern` to allow bare `None` alongside `ErrorType(binding)` and `_`:
    ```gr
    let label = match tok {
      None => "eof",
      _ => tok.text, // `tok` narrowed to `Token`
    }
    ```

### A.4 Zero Clash with Error Propagation (`throws` / `?`)

`T?` and `throws E` stay strictly orthogonal in both syntax and semantics:

1. **Syntactic separation:**
   - `T?` only appears in type positions (`type_ref`); postfix `?` only appears in expression positions (`stmt_postfix`).
   - PEG guard: `stmt_postfix = { stmt_postfix_atom ~ ("?" ~ !"?")? }` prevents `a ?? b` from being parsed as postfix `?`.
2. **Semantic separation:**
   - Every expression type remains `Ty { success, errors }` (`statements.rs`). An op declared `query FindUser(id: Int) throws DbError -> User?` returns `success = Optional(User)`, `errors = { DbError }`.
   - **Rule:** Postfix `?` **only** propagates `throws` errors (`ty.errors` non-empty). It strips `errors` and leaves `success` (`User?`) untouched. Applying postfix `?` to a non-throwing `T?` is a compile error (`error[question_mark]: '?' propagates throws errors, not optional 'None'; use '??' or 'if x is None'`).
   - Composing both is unambiguous and reads left-to-right:
     ```gr
     let user: User = FindUser(id: 42)? ?? guest_user
     ```

### A.5 JSON, SQL, and Runtime Boundary

- Runtime value representation: rename `StoreValue::Null` → `StoreValue::None` (preserving exact serde wire behavior).
- Wire boundaries:
  - `None` ↔ JSON `null` (`json.stringify`, `json.parse`, MIR args, View IR props, capability envelopes).
  - `None` ↔ SQL `NULL` (updating `examples/sql-query-params.gr` from `null` to `None`).
  - Untyped `Json` / `Any` dynamic path misses still evaluate to `None` (typed as `Json` / `Any`), while statically typed `struct` field access remains compile-time checked.
- Truthiness: in statement bodies and typed expressions, `if` requires `Bool`; `None` is not silently coerced to `false`. (Legacy 0.11 untyped `Any` pipeline branches retain compatibility behavior.)

---

## Part B (Slice 2): Typed Collections — `Map<K, V>` and `Set<T>`

### B.1 Syntax

```gr
// Type annotations:
let symbols: Map<String, TypeInfo> = Map<String, TypeInfo> {}
let visited: Set<String> = Set<String> []

// Non-empty literals (types inferred from entries):
let ports = Map { "http": 80, "https": 443 }
let keywords = Set ["if", "else", "match", "let", "return"]
```

- Using `Map { ... }` and `Set [...]` (instead of bare `{ ... }`) avoids any parser ambiguity with record/object literals (`{ a: 1 }`) and statement blocks (`{ let x = 1 }`).
- In `Map { k: v, ... }`, keys are full expressions (not restricted to bare identifiers), so `Map { "a-b": 1 }` and `Map { key_var: val }` both work cleanly.

### B.2 Key Type Constraints (`Keyable`)

- Valid key types `K` in `Map<K, V>` and element types `T` in `Set<T>` are types with deterministic structural equality and total ordering:
  - Slice 2: `String`, `Int`, `Bool`, unit `enum` (plus `Char` in Slice 3, and tuples/structs of keyable fields in Slice 4).
  - Non-keyable types (`Float` due to `NaN`, `Any`, `Json`, `Map`, `Set`, `[T]`) are rejected at compile time with `error[non_keyable_type]`.

### B.3 Deterministic Ordering & Complexity

- Grapheme's runtime and artifact hashing require **deterministic iteration order** (critical for reproducible traces and self-hosting Stage 2 fixed-point builds).
- Runtime backing: `StoreValue::Map(Arc<BTreeMap<MapKey, StoreValue>>)` and `StoreValue::Set(Arc<BTreeSet<MapKey>>)` (or deterministic ordered map with $O(\log N)$ / $O(1)$ amortized lookup/insert via `Arc::make_mut` copy-on-write, avoiding full-JSON cloning on every update).
- Core operations (method or module-call form, returning `V?` on lookup rather than throwing or returning silent `null`):
  - **Map:** `get(k) -> V?`, `has(k) -> Bool`, `set(k, v) -> Map<K, V>`, `remove(k) -> Map<K, V>`, `keys() -> [K]`, `values() -> [V]`, `entries() -> [(K, V)]` (or entry struct prior to Slice 4), `len() -> Int`, `is_empty() -> Bool`.
  - **Set:** `has(x) -> Bool`, `insert(x) -> Set<T>`, `remove(x) -> Set<T>`, `union(other)`, `intersect(other)`, `diff(other)`, `len() -> Int`, `to_list() -> [T]`.
  - **List `[T]` companion ops:** `get(index: Int) -> T?`, `first() -> T?`, `last() -> T?`, `push(item: T) -> [T]`, `set(index: Int, item: T) -> [T]`, `len() -> Int`.
- Note how `map.has(k)` + `map.get(k) -> V?` cleanly solves the `Map<String, Int?>` ambiguity without needing nested `Option<Option<Int>>`.

### B.4 JSON Boundary

- `Map<String, V>` serializes to a JSON object `{ "k": v }` in deterministic sorted key order.
- `Set<T>` serializes to a JSON array `[...]` in deterministic sorted order.
- Non-string-keyed maps (`Map<Int, V>`) serialize as an explicit list of `[key, value]` pairs when converted to JSON (or via explicit `entries()`), never silently stringifying keys in a way that loses type round-tripping.

---

## Part C (Slice 3): `Char`, `Bytes`, and Linear-Time String Scanning

### C.1 `Char`

- Represents one Unicode scalar value (Rust `char`, 32-bit code point).
- **Literal syntax:** Single quotes (`'a'`, `'\n'`, `'\t'`, `'\\'`, `'\''`, `'\u{1F600}'`). Single quotes are currently unused in `grapheme.pest`.
- **Operations:**
  - Comparison & ordering (`==`, `!=`, `<`, `<=`, `>`, `>=`): `'a' <= c && c <= 'z'`.
  - `char.to_int(c) -> Int` (Unicode scalar code point), `char.from_int(n: Int) -> Char?`.
  - `char.is_ascii_digit(c)`, `char.is_ascii_alpha(c)`, `char.is_ascii_alnum(c)`, `char.is_whitespace(c)`.
  - `char.to_string(c) -> String`.
- **JSON boundary:** Serializes as a 1-character JSON string.

### C.2 `Bytes`

- Represents an immutable byte sequence (`StoreValue::Bytes(Arc<[u8]>)`).
- **Operations:**
  - `bytes.empty() -> Bytes`
  - `bytes.from_utf8(s: String) -> Bytes`
  - `bytes.to_utf8(b: Bytes) -> String?` (returns `None` on invalid UTF-8; throwing variant can raise `Utf8Error` once statement lowering ships)
  - `bytes.from_list(xs: [Int]) -> Bytes?` (checks `0..=255`)
  - `bytes.len(b: Bytes) -> Int`
  - `bytes.get(b: Bytes, index: Int) -> Int?` ($O(1)$, returns `0..=255`)
  - `bytes.slice(b: Bytes, start: Int, end: Int) -> Bytes` ($O(1)$ or linear in slice length, never scanning full buffer)
  - `bytes.concat(a: Bytes, b: Bytes) -> Bytes`
  - `encode.sha256`, `encode.hex`, `encode.base64` accept both `String` and `Bytes`.
- **JSON boundary:** Serializes via a tagged base64 envelope or explicit `encode.base64` / `encode.hex` conversion so binary data never corrupts UTF-8 JSON.

### C.3 Fixing $O(N^2)$ String Scanning

Today [`core::slice`](file:///home/antigravity/EntasisLabs/grapheme/crates/grapheme-stdlib/src/core.rs#L813-L870) collects `s.chars().collect()` on every invocation. Slice 3 adds $O(1)$ byte-offset UTF-8 scanning primitives so lexers and parsers run in linear $O(N)$ time:

- `str.len_bytes(s: String) -> Int` — $O(1)$
- `str.byte_at(s: String, offset: Int) -> Int?` — $O(1)$
- `str.char_at_byte(s: String, offset: Int) -> Char?` — $O(1)$ (returns `None` if out of bounds or not on a UTF-8 char boundary)
- `str.next_char_offset(s: String, offset: Int) -> Int?` — $O(1)$ (byte offset after the char at `offset`, enabling linear Unicode iteration without allocating `Vec<char>`)
- `str.slice_bytes(s: String, start: Int, end: Int) -> String?` — $O(\text{end} - \text{start})$ (checks char boundaries, returns `None` on invalid boundary/range)
- `str.starts_with_at(s: String, offset: Int, prefix: String) -> Bool` — $O(\text{prefix.len})$

---

## Part D (Slice 4): Tagged Unions (Payload `enum`s), Recursive Types, and Tuples

### D.1 Payload-Carrying `enum` (Algebraic Sum Types)

Backward-compatible extension of existing `enum`:

```gr
// Unit-only enum (unchanged — 100% compatible with state_machine and existing JSON):
enum JobStatus { queued, running, done }

// Payload-carrying enum (variants may be unit, tuple-payload, or record-payload):
enum Expr {
  IntLit(Int),
  Ident(String),
  Binary { op: BinOp, left: Expr, right: Expr },
  Empty,
}
```

- **Construction:**
  - `Expr::IntLit(42)`
  - `Expr::Binary { op: BinOp::add, left: lhs, right: rhs }`
  - `Expr::Empty`
  - Unit-only enums continue accepting bare member symbols where expected (`queued`, `JobStatus::queued`).
- **Exhaustive `match` destructuring:**
  ```gr
  match expr {
    Expr::IntLit(n) => n,
    Expr::Binary { op, left, right } => eval_bin(op: op, left: left, right: right),
    Expr::Ident(name) => lookup(name: name) ?? 0,
    Expr::Empty => 0,
  }
  ```
  - Exhaustiveness is checked statically; missing variants fail with `error[non_exhaustive]`, duplicate arms fail with `error[duplicate_arm]`, and unreachable arms after `_` produce a warning/error.
- **Recursive types:**
  - Recursive references are permitted through `enum` variants, `[T]`, `Map<K, V>`, `Set<T>`, and `T?`.
  - Because `StoreValue` uses heap `Arc` indirection for records/variants/lists, recursive AST types require no manual `Box<T>` syntax.
  - Direct unguarded infinite cycles in `struct` definitions (e.g. `struct Loop { next: Loop }` with no `?`, `[T]`, `Map`, or `enum` breaking the cycle) are rejected at compile time (`error[infinite_type]`) because no finite value could ever be constructed.
- **Runtime & JSON representation:**
  - **Unit-only enums:** unchanged wire representation (plain JSON string `"queued"`) so `state_machine`, View IR, and all existing tests/artifacts remain 100% compatible.
  - **Payload enums:** `StoreValue::Variant { enum_name: Arc<str>, tag: Arc<str>, payload: VariantPayload }`. At the JSON boundary, serializes deterministically as `{ "$variant": "Binary", "op": ..., "left": ..., "right": ... }` (or `{ "$variant": "IntLit", "$values": [42] }` for positional payloads, `{ "$variant": "Empty" }` for unit variants of a payload enum).

### D.2 Tuples `(A, B, ...)`

- **Type syntax:** `(A, B)`, `(A, B, C)`, ... (2 or more elements; `(T)` remains parenthesized grouping; `None` serves as the 0-tuple/unit).
- **Literal & destructuring:**
  ```gr
  let pair: (Expr, Int) = (node, pos + 1)
  let (expr, next_pos) = pair
  let first = pair.0
  let second = pair.1
  ```
- **Typing & runtime:**
  - Fixed arity checked statically; out-of-bounds `.N` access is a compile error.
  - `StoreValue::Tuple(Arc<[StoreValue]>)`; serializes as a fixed-length JSON array `[a, b]` at the JSON boundary.

---

## Internal Compiler Architecture: Canonical Type Module (`types.rs`)

Before implementing Slices 2–4, Slice 1 introduces a single canonical type module in `crates/grapheme-compiler/src/types.rs` to eliminate drift across the compiler's current four separate type enums:

- `ast::TypeRef` (syntax-level parsed type tree) → lowers via `types::resolve(...)` into `types::Type`
- `expr_types::Ty` → migrates to `types::Type`
- `statements::Success` → migrates to `types::Type` (keeping `Ty { value: Type, errors: BTreeSet<String> }` for the `throws` side channel)
- `grapheme_signatures::ArgType` → bridged cleanly at stdlib boundary checks

Canonical `Type` sketch:

```rust
pub enum Type {
    Int,
    Float,
    Bool,
    String,
    Char,       // Slice 3
    Bytes,      // Slice 3
    None,       // Slice 1
    Never,      // internal diverging type
    Any,
    Json,
    Optional(Box<Type>),                // Slice 1 (normalized: never Optional(Optional(_)))
    List(Box<Type>),
    Map(Box<Type>, Box<Type>),          // Slice 2
    Set(Box<Type>),                     // Slice 2
    Tuple(Vec<Type>),                   // Slice 4
    Struct(String),
    Enum(String),
    Error(String),
    Store(String),
    LiteralSet(Vec<String>),            // string/symbol literal narrowing
}
```

Single source of truth for:
- `normalize_optional(ty)` (`(T?)? -> T?`, `None? -> None`)
- `is_assignable(from, to)`
- `is_keyable(ty)`
- `display_type(ty)` (consistent diagnostics across compiler, proofs, and LSP)

---

## Rollout Plan & Acceptance Criteria

### Slice 1 (`None` + `T?` + `??` + `is None` + retire `null`/`!` + `types.rs`)
- **Compiler:**
  - Grammar updates in `grapheme.pest`: `None` scalar/literal, `T?` on `type_ref`, `??` operator, `("?" ~ !"?")` guard on `stmt_postfix`, unit `is None` and `match` `None => ...`, remove `null_lit` and `!` suffix (with targeted error diagnostics).
  - Introduce `crates/grapheme-compiler/src/types.rs`; migrate `expr_types.rs`, `statements.rs`, `verifier.rs`, `stores.rs`, `views.rs`, `style.rs`, `modules.rs`, `proofs.rs`.
  - Lower `??` into MIR expression op (`{"$expr": {"op": "??", "args": [lhs, rhs]}}`) and evaluate short-circuiting `??` in `grapheme-artifact/src/expr.rs` and `grapheme-runtime/src/store_value.rs`.
- **Runtime & Examples:**
  - Rename `StoreValue::Null` → `StoreValue::None` (wire JSON `null` unchanged).
  - Update `examples/sql-query-params.gr` (`null` → `None`) and any compiler/SDK tests using `null` or `!`.
- **LSP & Editor:**
  - Update `grapheme-lsp` completions/hover/semantic tokens and VS Code grammar (`extensions/grapheme-vscode`) for `None`, `T?`, and `??`.
- **Acceptance tests:**
  - `null` fails with `error[removed_null]`; `T!` fails with clear migration error.
  - `None` is rejected where non-optional `T` is expected; accepted where `T?`, `None`, `Any`, or `Json` is expected.
  - `T` auto-lifts into `T?`; `(T?)?` normalizes to `T?`.
  - `??` short-circuits at runtime and narrows `T? ?? T -> T` and `T? ?? T? -> T?`.
  - `if x is None { ... } else { ... }` and early-exit `if x is None { return ... }` narrow `x` to `T`.
  - `FindUser()? ?? fallback` compiles and verifies cleanly; `opt?` on non-throwing `T?` fails with clear error.
  - JSON/SQL round-trip tests verify `None` ↔ JSON `null` / SQL `NULL`.
  - Full `cargo test --workspace` and `grapheme-ui` checks stay green.

### Slice 2 (`Map<K, V>`, `Set<T>`, fast `List` / `Map` / `Set` ops)
- Grammar, `Type::Map` / `Type::Set`, keyability verifier, `StoreValue::Map` / `StoreValue::Set`, deterministic ordering tests, stdlib ops, LSP support.

### Slice 3 (`Char`, `Bytes`, $O(1)$ string scanning)
- Single-quoted `Char` literals, `StoreValue::Char` / `StoreValue::Bytes`, `bytes.*` / `char.*` / `str.*` linear-time scanning ops, benchmark verifying linear $O(N)$ scanning over a multi-thousand-line `.gr` source string.

### Slice 4 (Payload `enum`, recursive types, tuples `(A, B)`, exhaustive `match`)
- Payload variant parsing/AST/HIR/MIR/runtime, infinite-struct cycle rejection, exhaustive `match` destructuring, tuple types/literals/destructuring/indexing, conformance tests building a miniature expression AST + evaluator in Grapheme.

### Companion RFCs
- **[RFC-0009: Ownership, Borrowing, and Scoped Zero-Copy Views v1](rfc-0009-ownership-and-borrowing-v1.md):** COW value semantics, explicit `move`, `mut` exclusivity across `query`/`mutation`/`task`, scoped `ref`/`ref struct` with local/construction-inferred provenance and `on` boundary contracts, state-machine + borrow-graph static analysis, and first-class MIR ownership instructions (`Copy`, `Move`, `Borrow`, `ReleaseBorrow`, `Drop`).
- **RFC-0010 (next):** Executable statement bodies & imperative loops (`let`, `let mut`, `while`, `for x in list`, `if`/`else`, `match`, `return`, `fail`/`?`, explicit heap call stack) in MIR + `grapheme-runtime` — combining with RFC-0008 and RFC-0009 to complete the Phase 0 foundation for self-hosting Grapheme.

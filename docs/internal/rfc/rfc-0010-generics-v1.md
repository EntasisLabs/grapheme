# RFC-0010 — Parametric Generics v1 (Monomorphization + Built-in Structural Bounds)

- **Status:** Implemented (v1)
- **Depends on:** [RFC-0008 (Core Data Types v1)](./rfc-0008-core-data-types-v1.md), [RFC-0009 (Ownership, Borrowing & Native Layout)](./rfc-0009-ownership-and-borrowing-v1.md)
- **Scope:** Parametric generic `struct`, `ref struct`, `enum` (ADTs), and statement-body operations (`query`, `mutation`, `task`, `iterator`, `subscription`) with type inference, built-in structural bounds (`Eq`, `Ord`, `Key`), RFC-0009 `ref` quarantine enforcement, and compile-time monomorphization into concrete HIR, CFG MIR, and `Native64`/`Wasm32` layouts. User-defined `trait`/`impl` declarations are deferred to RFC-0011.

---

## 1. Syntax

Type parameter declarations use angle brackets `<...>` matching existing `Map<K, V>` and `Set<T>` syntax:

```grapheme
struct Spanned<T> {
  node: T
  span: Span
}

ref struct SliceView<T> {
  items: ref [T]
  pos: Int
}

enum Result<T, E> {
  Ok(T),
  Err(E)
}

enum Tree<T> {
  Leaf(T),
  Branch(Tree<T>, Tree<T>)
}

query First<T>(items: [T]) -> T? {
  if items.len() == 0 {
    return None
  }
  return items.get(0)
}

query Contains<T: Eq>(items: [T], target: T) -> Bool {
  let mut i = 0
  while i < items.len() {
    if items.get(i) == target {
      return true
    }
    i = i + 1
  }
  return false
}

query MinOf<T: Ord>(a: T, b: T) -> T {
  if a < b {
    return a
  }
  return b
}

query IndexBy<K: Key, V>(pairs: [(K, V)]) -> Map<K, V> {
  let mut out: Map<K, V> = Map {}
  let mut i = 0
  while i < pairs.len() {
    let p = pairs.get(i)
    if p is None {
      return out
    }
    out = out.set(p.0, p.1)
    i = i + 1
  }
  return out
}
```

### Type Arguments & Inference
- **Type positions:** `Spanned<Expr>`, `Result<Int, String>`, `Tree<Tree<Int>>`, `ref SliceView<Int>`, `Result<Int, String>?`.
- **Expression positions (inferred by default, optional explicit `<...>`):**
  - Generic struct literals: `Spanned { node: x, span: s }` or `Spanned<Int> { node: x, span: s }`.
  - Generic enum variants: `Result::Ok(42)` (inferred from arg / expected return or binding type) or `Result<Int, String>::Ok(42)`.
  - Generic calls: `First(items: xs)` (inferred from argument types) or `First<Int>(items: [])`.
  - Generic `match` patterns: `match r { Result::Ok(v) => ..., Result::Err(e) => ... }` (type arguments inferred from scrutinee type; explicit `Result<Int, String>::Ok(v)` also accepted).
- **Parser disambiguation:** In expressions, `<T, ...>` is only parsed as type arguments when immediately followed by `(...)`, `{...}`, or `::Variant`, eliminating any ambiguity with `<` comparison operators (`a < b`).

---

## 2. Built-in Structural Bounds (`Eq`, `Ord`, `Key`)

v1 provides three built-in structural bounds (`T: Bound` or `T: Bound1 + Bound2`):

| Bound | Operations Permitted on `T` inside Generic Body | Concrete Types Satisfying the Bound |
| --- | --- | --- |
| `Eq` | `==`, `!=` | `String`, `Int`, `Float`, `Bool`, `Char`, `Bytes`, `None`, unit enums, and any `T?`, `[T]`, `(A, B)`, `struct`, `enum`, `Set<T>`, `Map<K, V>` whose element/field types satisfy `Eq` |
| `Ord` | `<`, `<=`, `>`, `>=` (and implies `Eq`) | `Int`, `Float`, `String`, `Char`, `Bool`, and tuples whose elements satisfy `Ord` |
| `Key` | `Map<T, V>` keys and `Set<T>` elements (implies `Eq` and `Ord`) | `String`, `Int`, `Bool`, `Char`, unit-only enums, and tuples of `Key` types (exact RFC-0008 §B.2 keyability rule) |

### Definition-Site & Call-Site Checking
1. **Definition-site:** Generic bodies are checked against their declared bounds even if never instantiated.
   - Using `a < b` on unbounded `T` fails with `error[missing_type_bound]` (requires `T: Ord`).
   - Using `a == b` on unbounded `T` fails with `error[missing_type_bound]` (requires `T: Eq`).
   - Using unbounded `T` in `Map<T, V>` or `Set<T>` fails with `error[missing_type_bound]` (requires `T: Key`).
2. **Instantiation-site:** Every concrete instantiation `Foo<Concrete>` verifies all bounds on `Concrete` (`error[unsatisfied_type_bound]`).

---

## 3. Ownership & RFC-0009 `ref` Quarantine

- Type parameters `T` represent **owned** types by default.
- Substituting a borrowed type (`ref U` or a `ref struct`) for an owned type parameter `T` (e.g. `Box<ref String>`, `First<Lexer>(...)`) is rejected with `error[ref_type_arg]` to preserve RFC-0009's `ref` quarantine invariant.
- Borrowing an owned type parameter explicitly works seamlessly:
  - `query Peek<T>(x: ref T) -> ref T on x { return x }`
  - `query Swap<T>(mut a: T, mut b: T) -> None { ... }`
  - `ref struct SliceView<T> { items: ref [T], pos: Int }`

---

## 4. Monomorphization, CFG MIR & Native Layout

Before HIR verification, MIR lowering, and native layout planning, the compiler runs `generics::check_and_monomorphize`:

1. Validates all generic definitions (unique type param names, known bounds, definition-site bound checks, recursive type safety).
2. Discovers all reachable concrete instantiations via fixed-point traversal starting from non-generic types, stores, views, executables, and `test` declarations.
3. Specializes each concrete struct, `ref struct`, enum, and executable into a canonical mangled concrete HIR definition (e.g. `Spanned__Int`, `Result__Int__String`, `First__Int`), rewriting all type references, struct/variant constructors, `match` patterns, and calls to the monomorphized concrete names.
4. Detects infinite polymorphic recursion / instantiation depth (`> 64`) with `error[monomorphization_limit]`.
5. Feeds the fully monomorphized HIR into the existing RFC-0008/RFC-0009 pipeline:
   - `verifier::verify_hir` + `ownership::check`
   - `mir_lower::lower_from_hir` + `mir_verify::verify_function`
   - `layout::LayoutEngine` (`Native64` / `Wasm32` exact unboxed field offsets, niche optimization on `T?`, automatic RC boxing of recursive generic ADTs like `Tree<Int>`, and deterministic LIFO drop glue).

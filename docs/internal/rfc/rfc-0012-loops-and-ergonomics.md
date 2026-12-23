# RFC-0012: Loops, `@max(n)` Execution Bounds, `break`/`continue` & Lexer Ergonomics

- **Status:** Implemented (v1)
- **Depends on:** RFC-0007 (Keywords vs Directives), RFC-0008 (Core Data Types), RFC-0009 (Ownership & CFG MIR), RFC-0010 (Generics), RFC-0011 (Contracts & Signs)
- **Authors:** Grapheme Core

---

## 1. Motivation

With RFC-0008 through RFC-0011 in place, Grapheme has the full data, ownership, generic, and contract foundation needed for self-hosting. Writing a real lexer, parser, and typechecker in `.gr` requires ergonomic, ownership-safe, proof-aware loop constructs and scalar `match` patterns that fit Grapheme's existing idioms without reinventing them.

Per RFC-0007 Rule #9 (**"Keywords say what a thing is; directives say how it runs"**):
- `for`, `while`, `loop`, `break`, `continue` are statement **keywords** describing control flow.
- `@max(n)` is an execution-policy **directive** on `loop` and `while` that directly complements `iterator ... @loop(max: N)` and integrates with `proof { terminates }`.

---

## 2. Syntax

### 2.1 Bounded `for` Loops

Mirrors Grapheme's existing view `for item, idx in items` and statement `let (k, v) = ...` syntax:

```grapheme
// List, Set, String (Char), Bytes (Int)
for tok in tokens { ... }

// Item + 0-based index (matches Grapheme view `for`)
for tok, idx in tokens { ... }

// Tuple destructuring (Map<K, V> or [(A, B)])
for (k, v) in counts { ... }

// Zero-copy RFC-0009 borrow per element
for ref tok in tokens { ... }

// Exclusive and inclusive integer ranges (loop-header syntax)
for i in 0..n { ... }
for i in 0..=n { ... }
```

### 2.2 `loop`, `while`, `@max(n)`, `break`, and `continue`

```grapheme
@max(1024)
loop {
    let ch = self.Peek()
    if ch is None {
        break
    }
    match ch ?? '\0' {
        ' ' | '\t' | '\n' | '\r' => {
            self.Advance()
            continue
        }
        _ => { ... }
    }
}

@max(n)
while pos < limit {
    pos += 1
}
```

- `@max(expr)` accepts any `Int` expression (literal or runtime variable). At runtime, the loop runs at most `max(0, expr)` iterations and exits cleanly upon reaching the cap—matching `iterator ... @loop(max: N)`.
- `break` exits the innermost enclosing `for`, `while`, or `loop`; `continue` jumps to its next iteration. Using either outside a loop fails with `error[invalid_loop_control]`.

### 2.3 Scalar Literal & OR `match` Patterns

```grapheme
match ch {
    ' ' | '\t' | '\n' | '\r' => continue,
    '+' | '-' => TokenKind::Op,
    '(' => TokenKind::LParen,
    _ => TokenKind::Other,
}
```

- Supports `Char`, `String`, `Int`, and `Bool` literal patterns as well as flat OR-patterns (`p1 | p2 | ...`) over literals or unit enum variants.
- Exhaustiveness requires `_` for open scalar types (`Char`, `Int`, `String`) and `{true, false}` (or `_`) for `Bool`.

### 2.4 Lexer Helper

- `String.slice_chars(start: Int, end: Int) -> String` extracts a UTF-8 character-index substring safely (clamping out-of-range bounds cleanly).

---

## 3. Ownership, CFG MIR & Proof Semantics

1. **RFC-0009 Ownership:**
   - `for x in xs` holds a read borrow on `xs` for the duration of the loop, rejecting mutations or moves of `xs` while iterating (`mutate_while_borrowed` / `move_while_borrowed`).
   - `for ref x in xs` binds `x: ref T` with provenance edge to `xs`.
   - Moving an outer binding inside `for` / `while` / `loop` without reinitializing along every path (including `continue` edges) is rejected (`use_after_move`).
2. **CFG MIR (`mir_lower.rs` & `mir_verify.rs`):**
   - `for`, `while`, and `loop` lower into explicit `header`, `body`, and `exit` basic blocks.
   - `break` and `continue` emit LIFO `MirInst::Drop` for active loop-body locals before `MirTerminator::Goto` to `exit` or `header`.
3. **Termination Proofs (`proofs.rs`):**
   - `proof { terminates }` proves termination automatically for `for` loops (finite collection or range) and for `while` / `loop` guarded by `@max(n)`.
   - Unbounded `while` / `loop` without `@max(n)` refutes `terminates` with a diagnostic recommending `@max(n)` or `for`.

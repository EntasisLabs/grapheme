# RFC-0011: Contracts, `sign`, Inherent `on` Blocks, `@sign` Derives & Contract Proofs

- **Status:** Implemented (v1)
- **Depends on:** RFC-0008 (Core Data Types v1), RFC-0009 (Ownership, Borrowing & First-Class MIR), RFC-0010 (Parametric Generics v1)
- **Authors:** Grapheme Core

---

## 1. Motivation

RFC-0010 delivered monomorphized parametric generics with built-in structural bounds (`Eq`, `Ord`, `Key`). To write large, idiomatic Grapheme programs—and specifically to bootstrap the Grapheme compiler in Grapheme—the language needs:

1. **User-defined behavioral contracts** (`contract Display`, `contract Cursor`) with optional default method bodies, supercontracts (`contract Debug: Display`), and **contract-level `proof` obligations** (`pure Peek`, `forbids net, fs`) verified across every implementation.
2. **Contract signing** (`sign Cursor for Parser { ... }` and multi-contract `on Parser sign Debug, Clone, Display { ... }`) plus compile-time derivation (`@sign(Debug, Display { field: "pos" })`).
3. **Inherent method & constructor blocks** (`on Parser { query New(...) -> Self { ... } }`) and free receiver operations (`query Read<T: Cursor>() on ref T -> Char? { return self.Peek() }`).
4. **Static zero-cost dispatch** integrated with RFC-0010 monomorphization, RFC-0009 ownership/borrowing (`on Self`, `on ref Self`, `on mut Self`, `-> ref T on self`), CFG MIR, and native `Native64`/`Wasm32` layouts.

---

## 2. Syntax

### 2.1 Contracts & Supercontracts

```grapheme
contract Display {
    query Format() on ref Self -> String
}

contract Debug: Display {
    query Inspect() on ref Self -> String {
        return self.Format()
    }
}

contract Cursor {
    query Peek() on ref Self -> Char?
    query Advance() on mut Self -> Char?

    proof {
        pure Peek
        forbids net, fs
    }
}

contract Into<U> {
    query Convert() on Self -> U
}
```

- A `contract` may declare generic type parameters (`contract Into<U>`), one or more supercontracts (`contract Debug: Display + Clone`), required method signatures (without `{ ... }`), default method implementations (with `{ ... }`), and an optional `proof { ... }` block.
- Receiver ownership uses Grapheme's native `on` clause:
  - *(no `on` clause)*: associated function / constructor (called via `Type::Method(...)` or `T::Method(...)`).
  - `on ref Self`: zero-copy read-only borrow of `self` (supports return provenance `-> ref String on self`).
  - `on mut Self`: exclusive mutable borrow of `self` (allows mutating fields such as `self.pos += 1`).
  - `on Self`: owned COW value receiver.

### 2.2 Contract Signing (`sign` and `on ... sign ...`)

Single-contract form:
```grapheme
sign Cursor for Parser {
    query Peek() on ref Self -> Char? {
        return self.source.char_at(self.pos)
    }

    query Advance() on mut Self -> Char? {
        let ch = self.source.char_at(self.pos)
        self.pos += 1
        return ch
    }
}

sign<T: Display> Display for Spanned<T> {
    query Format() on ref Self -> String {
        return self.value.Format()
    }
}
```

Unified inherent and multi-contract `on` blocks:
```grapheme
// Inherent constructors & methods
on Parser {
    query New(source: String) -> Self {
        return Parser { source: move source, pos: 0 }
    }

    query IsEof() on ref Self -> Bool {
        return self.pos >= self.source.len_bytes()
    }
}

// Multi-contract signing in one block
on Parser sign Debug, Clone, Display {
    query Format() on ref Self -> String {
        return self.pos.to_string()
    }

    query Clone() on ref Self -> Self {
        return Parser { source: self.source, pos: self.pos }
    }
    // Inspect() automatically inherits Debug's default body
}

// Generic inherent / multi-sign blocks
on<T: Display> Spanned<T> sign Display, Debug {
    query Format() on ref Self -> String {
        return self.value.Format()
    }
}
```

### 2.3 Compile-Time Derivation (`@sign(...)`)

```grapheme
@sign(Debug, Display { field: "pos" })
struct Parser {
    source: String
    pos: Int
}
```

- `@sign(...)` attaches to `struct`, `ref struct`, and `enum` definitions.
- Built-in derivable contracts in v1: `Display` (optional `{ field: "name" }` or `{ fields: ["a", "b"] }`), `Debug`, `Clone`, `Eq`, `Ord`, `Key`.
- If a user declares a custom `contract Display` / `contract Debug` / `contract Clone`, `@sign` targets that contract and respects any default method bodies unless overridden; otherwise standard built-in contract signatures are provided automatically.
- `@sign(...)` lowers directly into `sign` blocks before coherence, proof, generic, ownership, and MIR checking—carrying zero special-case bypasses.

### 2.4 Free Receiver Queries & Generic Contract Bounds

```grapheme
query Read<T: Cursor>() on ref T -> Char? {
    return self.Peek()
}

query Step<T: Cursor>() on mut T -> Char? {
    return self.Advance()
}
```

- Free operations with `on ref T`, `on mut T`, or `on T` bind `self` as parameter 0 and can be invoked either as methods (`parser.Read()`, `parser.Step()`) or as direct calls (`Read(ref parser)`).
- Existing `on Store` store-bound operations (`state Store`) remain 100% unchanged.
- Contract bounds coexist with RFC-0010 built-in structural bounds (`<T: Cursor + Display + Eq>`).

### 2.5 Supporting Ergonomics

- Compound assignment operators (`+=`, `-=`, `*=`, `/=`) desugar to `target = target op rhs` on any mutable local or field path (`self.pos += 1`).
- Scalar helpers: `String.char_at(index: Int) -> Char?` and `to_string() -> String` on `Int`, `Float`, `Bool`, `String`, `Char`.

---

## 3. Semantics & Verification Rules

1. **Supercontract Acyclicity & Satisfaction:**
   - Supercontract cycles (`contract A: B`, `contract B: A`) fail with `error[contract_cycle]`.
   - Signing `C` where `C: S` requires `S` to also be signed for the target type (`error[missing_supercontract]`).
   - Generic bound `T: Debug` transitively satisfies `T: Display`.
2. **Coherence & Completeness:**
   - Duplicate `(Contract, Target)` signs fail with `error[duplicate_contract_sign]`.
   - Missing required method fails with `error[missing_contract_method]`.
   - Unknown method in `sign` or `on T sign ...` fails with `error[unknown_contract_method]`.
   - Method name collision between two contracts in the same `on T sign A, B` block fails with `error[ambiguous_multi_sign_method]`.
   - Signature mismatch (receiver mode, parameter count/types, return type, `throws`, `return_on`) fails with `error[contract_signature_mismatch]`.
3. **Contract `proof { ... }` Verification:**
   - Proof clauses inside `contract C { proof { ... } }` may target a single method (`pure Peek`, `never_throws Peek`, `terminates Peek`, `forbids net, fs on Advance`) or apply contract-wide (`forbids net, fs`, `allows_only ...`, `never_throws`, `pure`).
   - Every concrete (and monomorphized) `sign C for T` inherits the contract's proof obligations:
     - Synthesized `ProofDef` entries are emitted into `ast.definitions` so `proofs::verify_program` (`grapheme verify`) proves them.
     - Capability/purity/error obligations (`pure`, `forbids`, `allows_only`, `never_throws`) are also enforced immediately at compile time (`error[contract_proof_violation]`).
4. **Static Dispatch & Ownership Lowering:**
   - Method calls resolve in order: built-in primitive/collection methods → inherent `on Type` methods → free receiver queries → signed contract methods (including supercontracts).
   - Conflicting method names across multiple signed contracts fail with `error[ambiguous_method_call]` (disambiguate with `Contract::Method(ref x)`).
   - Calling an `on ref Self` method auto-borrows (`ref receiver`); calling an `on mut Self` method passes `mut receiver` and rejects immutable or `ref` receivers (`error[immutable_receiver]`); calling an `on Self` method passes by COW value.
   - All resolved methods lower to concrete `HirExecutable`s with explicit `self` parameter 0, flowing directly through RFC-0009 ownership analysis, CFG MIR lowering/verification, `LayoutEngine`, and SDK runtime execution.

---

## 4. Deferred to RFC-0011b+

- Associated types (`type Item` inside contracts).
- Dynamic dispatch (`dyn Contract` trait objects / vtables).
- Blanket implementations over unconstrained bare type parameters (`sign<T: Display> Debug for T`).

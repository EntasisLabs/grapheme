# RFC-0013: Self-Hosted Grapheme Compiler (Bootstrap Roadmap & Milestone 1 Lexer)

- **Status:** Active (Milestone 1 merged; Milestone 2 merged; Milestone 3 in progress)
- **Depends on:** RFC-0008 (Core Data Types & `None`/`Optional`), RFC-0009 (Ownership, Borrowing & CFG MIR), RFC-0010 (Parametric Generics v1), RFC-0011 (Contracts, `sign`, `on` Blocks & Proofs), RFC-0012 (Loops, `@max(n)`, `break`/`continue` & Match Ergonomics)

## 1. Motivation

With RFC-0008 through RFC-0012 merged on `main`, Grapheme has every core language primitive required to write a real, multi-file compiler in Grapheme itself:

- Value-oriented structs, recursive ADTs (`enum`), tuples, `Map`/`Set`/`List`, `Char`/`Bytes`, and `None`/`Optional` (`??`, `is None`)
- COW value semantics with explicit `move`, `mut`, `ref`, `on` lifetime contracts, and CFG-verified ownership MIR
- Parametric generics with monomorphization and `ref` quarantine
- Behavioral `contract`s, `sign`/`on` blocks, `@sign(...)` derives, and contract `proof`s
- Bounded `for` loops, `loop`/`while` with `@max(n)`, `break`/`continue`, scalar literal + OR `match` patterns, `String.slice_chars`, and `proof { terminates }`

Rather than building a speculative backend before dogfooding the language on real compiler code, we start writing the self-hosted compiler frontend **now** under `compiler/`, differential-testing every milestone against the Stage 0 Rust compiler (`crates/grapheme-compiler`). Every language, stdlib, or module-linking rough edge exposed by dogfooding gets fixed cleanly at the source.

## 2. Bootstrap Stages

| Stage | Description | Deliverable & Acceptance Gate |
| --- | --- | --- |
| **Stage 0** | Existing Rust compiler (`crates/grapheme-compiler`) + SDK statement evaluator (`crates/grapheme-sdk`) | Compiles, verifies (`mir_verify` + `proofs`), and executes multi-file `.gr` compiler modules |
| **Stage 1 / M1 (merged — PR #107)** | Self-hosted **Lexer** in Grapheme (`compiler/span.gr`, `compiler/token.gr`, `compiler/lexer.gr`) | Tokenizes 100% of Grapheme lexical syntax; self-tokenizes `compiler/*.gr` with 0 errors and exact byte/char span round-trip fidelity; passes `proof { pure; forbids net, fs; terminates }` |
| **Stage 1 / M2 (merged — PR #108)** | Self-hosted **AST & Parser** in Grapheme (`compiler/ast.gr`, `compiler/parser.gr`) | Recursive-descent + Pratt expression parser with full recursive structural AST equivalence (8,857 verified AST nodes) against Stage 0 Rust |
| **Stage 1 / M3 (this PR)** | Self-hosted **Type Checker, Ownership Checker & CFG MIR Lowering** (`compiler/types.gr`, `compiler/check.gr`, `compiler/ownership.gr`, `compiler/mir.gr`) | Compiles all 9 `compiler/*.gr` modules end-to-end into `grapheme-artifact` CFG MIR JSON directly accepted by `mir_verify::verify_function` |
| **Stage 1.5 (Backend)** | Executable Statement-Body CFG MIR Backend (Cranelift native or WASM codegen + COW runtime ABI) | Compiles verified CFG MIR + `LayoutEngine` directly to executable binary/WASM (`stage1` compiler binary) |
| **Stage 2 (Bootstrap)** | Fixed-Point Self-Compilation | `stage1` compiles `compiler/*.gr` -> `stage2`; `stage2` compiles `compiler/*.gr` -> `stage3`; `stage2 == stage3` |

## 3. Milestone 1 Design: `compiler/` Lexer Architecture

### Module Graph

```text
compiler/span.gr   ──▶ Span, Spanned<T>, Span helpers (Len, Merge)
       │
       ▼
compiler/token.gr  ──▶ TokenKind (all Grapheme tokens), Token, LexError, LexOutput, KeywordKind
       │
       ▼
compiler/lexer.gr  ──▶ contract Cursor, struct Lexer, sign Cursor for Lexer,
                       on Lexer scanners, query Tokenize(source: String) -> LexOutput
```

### Lexical Coverage (100% of `grapheme.pest`)
- **Trivia & position tracking:** whitespace (`' '`, `'\t'`, `'\r'`, `'\n'`) and line comments (`// ...`), tracking 0-based char offset (`start`, `end`) plus 1-based `line` and `col`.
- **Identifiers & Keywords:** all Grapheme keywords (`query`, `mutation`, `task`, `iterator`, `node`, `fragment`, `subscription`, `glyph`, `struct`, `enum`, `error`, `contract`, `sign`, `on`, `state`, `state_machine`, `tag`, `using`, `import`, `from`, `as`, `const`, `theme`, `style`, `view`, `expose`, `let`, `mut`, `ref`, `move`, `if`, `then`, `else`, `is`, `match`, `for`, `in`, `while`, `loop`, `break`, `continue`, `return`, `fail`, `throws`, `assert`, `test`, `proof`, `mock`, `deny`, `given`, `run`, `forall`, `fuzz`, `true`, `false`, `None`, `Map`, `Set`, `types`, `pure`, `forbids`, `allows_only`, `never_throws`, `throws_only`, `terminates`, `invariant`, `requires`, `ensures`, `reachable`, `never`, `no_dead_states`, `all_transitions_valid`).
- **Directives & Variables:** `@ident` (e.g. `@max`, `@sign`, `@loop`, `@retry`) and `$ident` (pipeline/tag variables).
- **Literals:**
  - `IntLit` and `FloatLit` (only consumes `.` when followed by an ASCII digit so `0..5`, `0..=5`, and `1.to_string()` remain unambiguous).
  - `StringLit` with backslash escape handling (`\"`, `\\`, `\n`, `\t`, `\r`, etc.).
  - `CharLit` with escape handling (`\'`, `\\`, `\n`, `\t`, `\r`, `\u{...}`).
- **Operators & Delimiters:**
  - 3-char: `..=`
  - 2-char: `|>`, `=>`, `->`, `::`, `..`, `??`, `==`, `!=`, `<=`, `>=`, `&&`, `||`, `+=`, `-=`, `*=`, `/=`
  - 1-char: `(`, `)`, `{`, `}`, `[`, `]`, `<`, `>`, `,`, `:`, `;`, `.`, `+`, `-`, `*`, `/`, `%`, `=`, `!`, `?`, `|`, `@`
- **Totality & Verification:**
  - `contract Cursor` enforces `proof { pure Peek; forbids net, fs }`.
  - `Tokenize` and every scanner loop uses `@max(...)` bounds so `proof { terminates }` is statically proved with zero panics and structured `LexError` recovery on malformed inputs (unterminated strings/chars, unexpected characters).

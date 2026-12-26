# RFC-0021: Declarative Syntax Extensions, `syntax.gr`, and Extension IR v1

- **Status:** Draft (v1 Design Locked)
- **Authors:** language + compiler + lsp + runtime
- **Created:** 2026-12-26
- **Depends on:** RFC-0002 (Wasm Hot Module Loading), RFC-0007 (GraphemeUI — Views and Element Catalog), RFC-0008 (Core Data Types), RFC-0018 (First-Class Data / Data IR)
- **Related in-flight work (out of scope here):** RFC-0019 (Grapheme Stdlib), RFC-0020 (Runtime in Grapheme and Direct Machine Code)

## Summary

Extend Grapheme's capability-mounting model so frameworks (web APIs, MCP servers, CLIs, schedulers, agent orchestrators) can introduce **first-class, type-checked, LSP-supported domain syntax** without modifying the core compiler grammar or running arbitrary macro code on every editor keystroke.

This RFC follows the exact architectural boundary proven by GraphemeUI (RFC-0007) and First-Class Data (RFC-0018):

| Surface | UI (RFC-0007) | Data (RFC-0018) | Syntax Extensions (RFC-0021) |
| --- | --- | --- | --- |
| **Schema / Contract** | `ElementCatalog` JSON | `database Name { … }` | `syntax.gr` → `SyntaxCatalog` (`grapheme-syntax/1`) |
| **User Syntax** | `view Name on Store { … }` | `query Name(…) on DB { … }` | `<kw> <Name> [on <Target>] [<mod>…] { … }` |
| **Portable IR** | View IR (`grapheme-ui/2`) | Data IR (`grapheme-data/1`) | Extension IR (`grapheme-ext/1`) |
| **Compiler Role** | Checks elements/props/events; never renders | Checks tables/types/queries; never embeds SQL | Checks grammar/symbols/params/variants; never embeds framework runtime |
| **External Host** | `grapheme-ui` / `serve` (`grapheme.capability/v1`) | `sqlx` / external `db` adapters | Mounted `grapheme.capability/v1` framework (e.g., `api`, `mcp`) |

Three design choices make this viable, fast, and fail-closed:

1. **Declarative authoring in `syntax.gr`.** Framework authors declare syntax in Grapheme itself (`syntax` and `block` declarations), compiled and prechecked into a portable, data-only `SyntaxCatalog` (`grapheme-syntax/1`) bundled in `grapheme.capability/v1` manifests (or discovered locally at project root).
2. **Locked v1 patterns + strict prechecks.** Rather than permitting arbitrary user-defined PEG grammars, v1 locks a single unambiguous outer envelope (`<kw> <Name> [on <Target>] [<header_mod>…] { … }`) and three LL(1) body forms (`clause`, `prop`, `map`). A dedicated precheck pass fails closed on native keyword collisions, cross-capability collisions, and prefix ambiguities before any user `.gr` file is parsed.
3. **Zero-execution LSP + optional sandboxed verifier.** All highlighting, completions, go-to-definition, hover, rename, and structural/type diagnostics run purely from `SyntaxCatalog` with zero user code execution. Domain-specific invariants (e.g. URL path parameter matching, middleware/guard argument validation, or flattened route conflicts) run in an optional pure, zero-IO `verify with <fn>` hook.

---

## 1. Normative Examples

### 1.1 First Target Expansion: Web Framework (`api`)

#### Framework syntax declaration (`syntax.gr`)

```gr
// syntax.gr (shipped with the `api` capability, or placed at project root for local tryout)
syntax api on Store {
    header at <base_path: String>?

    clause use <middleware: Call>
    clause expose <op: Query | Mutation> as <method: get | post | put | patch | delete> <path: String> block Route
    clause group <prefix: String> block Group
    clause errors <err: Error | Enum> block ErrorMap

    verify with check_api
}

block Group {
    clause use <middleware: Call>
    clause expose <op: Query | Mutation> as <method: get | post | put | patch | delete> <path: String> block Route
    clause group <prefix: String> block Group
}

block Route {
    clause access <level: public | authenticated | internal>
    clause require <guard: Call>
    clause bind <param: Param(op)> : <source: path.<Ident> | query.<Ident> | header.<Ident> | cookie.<Ident> | body>
    clause respond <status: Int(100..=599)>
}

block ErrorMap {
    map <variant: Variant(err)> => <status: Int(400..=599)>
}
```

#### Application code (`billing_api.gr`)

```gr
api BillingApi on Billing at "/v1" {
    use RequestId
    use Cors(origins: ["https://app.example.com"])

    expose Health as get "/health" {
        access public
    }

    group "/claims" {
        expose GetClaim as get "/{id}" {
            require Auth("billing:read")
            bind id: path.id
        }

        expose CreateClaim as post "/" {
            require Auth("billing:write")
            bind input: body
            respond 201
        }
    }

    errors ClaimError {
        NotFound   => 404
        Validation => 422
    }
}
```

### 1.2 Second Reference Target: MCP Server (`mcp`)

#### Framework syntax declaration (`syntax.gr`)

```gr
syntax mcp on Store | Database {
    prop description: String?
    prop version: String?

    clause expose <op: Query | Mutation> as <role: tool | resource | prompt> <name: String>

    unique (role, name)
}
```

#### Application code (`billing_mcp.gr`)

```gr
mcp BillingTools on Billing {
    description: "Billing domain tools"
    expose GetClaim as tool "get_claim"
    expose CreateClaim as tool "create_claim"
}
```

---

## 2. Motivation, Principles, and Non-Goals

### 2.1 Motivation

Grapheme's top-level grammar already centers on `<kind> <Name> [on <Target>] { … }` (`view`, `glyph`, `query`, `mutation`, `task`, `test`, `proof`). Meanwhile, `grapheme-compiler` and `grapheme-lsp` already load external `ElementCatalog` and `CapabilityCatalog` documents from mounted `grapheme.capability/v1` capabilities (`crates/grapheme-cli/src/mount.rs`, `crates/grapheme-lsp/src/lib.rs`).

Without extensible syntax:
- Every new framework domain (HTTP APIs, MCP servers, CLIs, schedulers, event routers) either bloats core `grapheme.pest` or falls back to stringly-typed JSON/config files that lose static symbol checking, parameter validation, go-to-definition, and rename refactoring.
- Traditional macro systems (Rust proc macros, Lisp reader macros) require executing arbitrary user code during parsing/editing, degrading LSP latency, breaking error recovery on partial edits, and opening supply-chain security risks when opening untrusted repositories.

### 2.2 Core Principles

1. **Data-only syntax & LSP.** Parsing, semantic highlighting, autocomplete, hover, go-to-definition, rename, and structural/type checks must never execute user code.
2. **Fail closed at every boundary.** Unmounted syntax keywords, native keyword collisions, cross-capability collisions, ambiguous clause starters, unresolved symbols, and invalid variants/params are compile errors.
3. **Core stays framework-agnostic.** `grapheme-compiler` knows nothing about HTTP, MCP, or routing; it lowers verified declarations into portable `ExtensionIr` (`grapheme-ext/1`) enriched with resolved type and capability metadata.
4. **Self-hosted parity.** The schema interpreter must stay compact (~300–400 LOC) so `compiler/*.gr` can implement the exact same `SyntaxCatalog` contract without an embedded PEG compiler.

### 2.3 Non-Goals (Deferred to v2+)

1. **Arbitrary user-defined grammars** (custom operator precedence, expression-level macros, custom tokenizers, or non-brace syntax).
2. **AST-synthesizing comptime desugaring ("Mode B")** that injects new top-level `struct`/`query`/`mutation` symbols callable from other `.gr` code. v1 emits verified `ExtensionIr` only; Mode B can layer cleanly on top of `SyntaxCatalog` in a future RFC once v1 is validated in production.
3. **Inline expression / statement slots (`Expr`, `StmtBlock`)** inside custom clauses (planned as v1.1 once core v1 lands).
4. **Namespaced syntax keywords** (`cap::api Name { … }`) for resolving cross-capability collisions (v1 fails closed on collision).

---

## 3. Authoring Surface: `syntax.gr`

### 3.1 File Discovery & Packaging

`syntax.gr` serves both local experimentation and packaged capabilities:

1. **Project-local `syntax.gr`:**
   - Auto-discovered at `<project_root>/syntax.gr` when present, or explicitly configured in `grapheme.toml`:
     ```toml
     [project]
     name = "billing"
     main = "src/main.gr"
     syntax = "syntax.gr"
     ```
   - Compiled into an in-memory `SyntaxCatalog` (and optionally emitted to `.grapheme/syntax.catalog.json`) prior to compiling project `.gr` files.
2. **Packaged capability (`grapheme.capability/v1`):**
   - `CapabilityCompilerSpec` (`crates/grapheme-runtime/src/capability_mount.rs`) gains optional syntax fields alongside `element_catalog` and `modules`:
     ```json
     {
       "compiler": {
         "element_catalog": "catalog.json",
         "syntax_catalog": "syntax.catalog.json",
         "syntax_source": "syntax.gr",
         "verifier_wasm": "verifier.wasm",
         "modules": []
       }
     }
     ```
   - `grapheme build` / capability packaging compiles `syntax_source` (`syntax.gr`) → `syntax_catalog` (`grapheme-syntax/1` JSON), pinned under the capability's integrity hash.
   - When a project mounts `[capabilities.api]` in `grapheme.toml`, both `grapheme-compiler` and `grapheme-lsp` load `syntax_catalog` automatically through the existing `load_project_mounted_catalogs` path.

### 3.2 `syntax.gr` Grammar (v1 Locked Subset)

`syntax.gr` permits only `syntax` definitions, `block` definitions, and `const` declarations (for shared limits/metadata). Core runtime declarations (`query`, `mutation`, `store`, etc.) are rejected in `syntax.gr` in v1.

```pest
syntax_program = { SOI ~ (syntax_def | block_def | const_def)+ ~ EOI }

// Top-level syntax declaration
syntax_def = {
    kw_syntax ~ ident
    ~ (kw_on ~ target_kind_union ~ "?"?)?
    ~ "{"
    ~ (syntax_member ~ ";"?)*
    ~ "}"
}

// Reusable nested block schema
block_def = {
    kw_block ~ ident ~ "{"
    ~ (block_member ~ ";"?)*
    ~ "}"
}

target_kind = {
    "Store" | "Database" | "Struct" | "Enum" | "Error" | "StateMachine" | "View" | "Module"
}
target_kind_union = { target_kind ~ ("|" ~ target_kind)* }

syntax_member = {
    header_decl
  | clause_decl
  | prop_decl
  | map_decl
  | constraint_decl
  | verify_decl
}

block_member = {
    clause_decl
  | prop_decl
  | map_decl
  | constraint_decl
}

// Optional or required header modifier: `header at <base_path: String>?`
header_decl = { kw_header ~ ident ~ slot_decl ~ "?"? }

// Keyword-dispatched clause: `clause expose <op: Query | Mutation> as <method: ...> <path: String> block Route?`
clause_decl = {
    kw_clause ~ ident ~ pattern_item* ~ (kw_block ~ ident ~ "?"?)?
}

// Key-value property: `prop description: String?`
prop_decl = { kw_prop ~ ident ~ ":" ~ slot_type ~ "?"? }

// Mapping entry: `map <variant: Variant(err)> => <status: Int(400..=599)>`
map_decl = { kw_map ~ slot_decl ~ "=>" ~ slot_decl }

// Declarative constraints
constraint_decl = {
    kw_unique ~ "(" ~ ident ~ ("," ~ ident)* ~ ")"
  | kw_exhaustive
  | kw_required ~ ident
  | kw_at_most_one ~ ident
}

// Optional pure verifier hook
verify_decl = { kw_verify ~ kw_with ~ ident }

pattern_item = { slot_decl | glue_token }
slot_decl    = { "<" ~ ident ~ ":" ~ slot_type ~ ">" ~ "?"? }
glue_token   = { "->" | "=>" | ":" | ident }

// Prefix-typed enum branch: `body` or `path.<Ident>`
enum_branch  = { ident ~ ("." ~ "<" ~ "Ident" ~ ">")? }
```

### 3.3 Locked v1 Slot Types

Every `<name: SlotType>` uses one of a closed, statically known set of slot kinds:

| Slot Type | Matches in User `.gr` | Compiler Verification | LSP Behavior |
| --- | --- | --- | --- |
| `String` | `"..."` (or `String` `const`) | Type-checked as `String` | String token |
| `Int` | Integer literal (or `Int` `const`) | Type-checked as `Int` | Number token |
| `Int(min..=max)` | Integer literal / `const` | Range-checked (`min <= v <= max`) | Number token + range hover |
| `Float` | Float or Int literal / `const` | Type-checked as `Float` | Number token |
| `Bool` | `true` \| `false` | Type-checked as `Bool` | Completes `true`, `false` |
| `Ident` | Bare identifier | Valid identifier | Identifier token |
| `Path` | Dotted path (`path.id`) | Valid dot-separated path | Property/path token |
| `a \| b \| c` | Closed lowercase enum (`get \| post`) | Exact membership check | Keyword/enum token + autocomplete all variants |
| `a.<Ident> \| b.<Ident> \| c` | Prefix-typed enum union (`path.id`, `query.page`, `body`, `flag.verbose`) | Exact prefix/variant match + valid tail identifier when `.<Ident>` is declared; instant compile error on typo (e.g. `pth.id`, `bdy`) | Prefix highlights as keyword/enum, tail as property; instant autocomplete for every `prefix.` and bare variant |
| `Query`, `Mutation`, `Task`, `Struct`, `Enum`, `Error`, `Store`, `Database`, `View` (and unions like `Query \| Mutation`) | `qualified_ident` | Resolves to a declared symbol of matching kind; **automatically scoped to `Target`** when the enclosing `syntax` declares `on <Target>` and the target owns operations (e.g. `Query`/`Mutation`/`Task` on `Store`/`Database`) | Function/type token + filtered autocomplete + go-to-def + rename + hover signature |
| `Param(<slot>)` | Bare identifier | `<slot>` must be an earlier `Query \| Mutation \| Task` slot in the enclosing clause; verifies the identifier is a declared parameter of that operation | Parameter token + autocompletes operation's declared parameters + hover param type |
| `Variant(<slot>)` | Bare identifier | `<slot>` must be an earlier `Enum \| Error` slot in the enclosing clause; verifies the identifier is a declared variant of that type | EnumMember token + autocompletes remaining unmapped variants + go-to-def |
| `Call` | `Ident` or `Ident(args…)` (positional or `key: value` args using literal/const/list/object values) | Core validates call syntax and literal/const arg shapes; framework `verify` hook validates callee names and argument schemas against its registry | Function/type token + structured arg validation |

> **Target scoping & cross-file imports:**
> - When a `syntax` declares `on Store` (or `on Store | Database`), any `Query`, `Mutation`, or `Task` symbol slot inside it checks that the referenced operation is declared `on <Target>` (or is an unbound operation if the slot explicitly writes `any Query`). This guarantees `expose GetClaim` inside `api BillingApi on Billing` cannot accidentally expose a query from an unrelated store.
> - Cross-file `on <Target>` accepts `qualified_ident` (e.g. `billing::Billing` or an imported `Billing`), matching `view` and `glyph`. If two imports bring conflicting bare names into scope, compilation fails closed with an import-clash diagnostic prompting the developer to disambiguate via an import alias or qualified module path.

### 3.4 Declarative Constraints

- `unique (a, b)`: Within the enclosing block, no two instances of the clause providing slots `a` and `b` may share identical `(a, b)` values.
- `required <clause_or_prop>`: At least one occurrence of `<clause_or_prop>` must appear in the block.
- `at_most_one <clause_or_prop>`: At most one occurrence of `<clause_or_prop>` may appear in the block (e.g., `at_most_one respond` and `at_most_one access` inside `block Route`).
- `exhaustive`: Valid inside a `block` containing a `map <v: Variant(e)> => ...`; fails compilation if any variant of `e` is unmapped.

---

## 4. Precheck Gate (Collision & Grammar Safety)

Before any user `.gr` file is parsed, `grapheme-compiler` runs a **Syntax Precheck** pass over `syntax.gr` and across all mounted `SyntaxCatalog`s. Prechecks are deterministic and fail closed.

### 4.1 Hard Failures (Compile Errors)

| Code | Rule | Example / Rationale |
| --- | --- | --- |
| `SYN001` | **Core keyword collision** | Declaring `syntax query`, `syntax view`, `syntax proof`, `syntax test`, `syntax database`, `syntax struct`, `syntax if`, etc. Checked against a single authoritative reserved table shared by `grapheme-compiler` and `grapheme-lsp`. |
| `SYN002` | **Future-reserved keyword collision** | Declaring `syntax` with a reserved future keyword: `syntax`, `block`, `clause`, `prop`, `macro`, `comptime`, `fn`, `impl`, `trait`, `async`, `await`, `mod`, `pub`, `export`, `class`, `interface`, `type`, `using`, `on`, `where`. Prevents third-party capabilities from blocking core language evolution. |
| `SYN003` | **Cross-capability collision** | Two mounted capabilities (or a mounted capability and local `syntax.gr`) register the same head keyword (e.g., both declare `syntax api`). Fails closed identically to `CapabilityCatalog::insert_module`. |
| `SYN004` | **LL(1) block dispatch ambiguity** | Within a `syntax` or `block`: (a) two `clause` rules share the same leading keyword; (b) a `prop` name collides with a `clause` keyword; (c) a `block` mixes `map` entries with `clause` or `prop` entries (mapping blocks are dedicated to `<key> => <val>` entries in v1); or (d) two `header` modifiers share the same leading keyword. |
| `SYN005` | **Invalid dependent slot reference** | `Param(op)` where `op` is not bound by an enclosing `Query \| Mutation \| Task` slot, or `Variant(err)` where `err` is not bound by an enclosing `Enum \| Error` slot. |
| `SYN006` | **Invalid glue token** | Structural delimiters (`{`, `}`, `(`, `)`, `[`, `]`, `;`, `,`, `"`, `'`, `//`, `@`, `$`) cannot be declared as glue tokens. |
| `SYN007` | **Malformed schema constraint** | A `clause ... block Foo` references an undeclared `block Foo`, or `Int(min..=max)` has `min > max`, or an inline/prefix-typed enum has `< 2` branches or duplicate variant/prefix names (e.g. both `path` and `path.<Ident>`). |
| `SYN008` | **Duplicate slot name in pattern** | Two slots in the same `clause` or `map` share the same capture name. |

### 4.2 Warnings (Lint Diagnostics)

| Code | Rule | Rationale |
| --- | --- | --- |
| `SYNW01` | **Contextual core word overlap** | A head or clause keyword matches a soft contextual keyword (`style`, `theme`, `expose`, `slot`, `table`, `key`, `below`, `dark`). Safe because clauses are block-scoped, but flagged for author awareness. |
| `SYNW02` | **Head keyword naming convention** | Head keywords should be lowercase ASCII (`[a-z][a-z0-9_]*`). |
| `SYNW03` | **Enum literal shadows bool/None** | An inline enum lists `true`, `false`, or `None`. |
| `SYNW04` | **Unused target binding** | `syntax foo on Store` declares a target, but no clause references a target-scoped symbol and no `verify` hook is configured. |

---

## 5. Core Grammar Envelope & Data-Driven Parsing

### 5.1 Minimal Change to `grapheme.pest`

`crates/grapheme-compiler/src/grapheme.pest` stays static and small. A single fallback rule `ext_def` is appended **last** in `definition`:

```pest
ext_header_atom = { string_lit | float_lit | int_lit | bool_lit | qualified_ident }
ext_header_mod  = { ident ~ ext_header_atom }

// Balanced brace tree: strings, chars, comments, nested braces, or atomic tokens.
ext_balanced_item = _{
    string_lit
  | char_lit
  | "{" ~ ext_balanced_item* ~ "}"
  | "(" ~ ext_balanced_item* ~ ")"
  | "[" ~ ext_balanced_item* ~ "]"
  | (!("{" | "}" | "(" | ")" | "[" | "]") ~ ANY)
}
ext_raw_body = @{ "{" ~ ext_balanced_item* ~ "}" }

ext_def = {
    ident ~ ident ~ (kw_on ~ qualified_ident)? ~ ext_header_mod* ~ ext_raw_body
}
```

Because `definition` tries all built-in rules first (`glyph_def`, `query_def`, `mutation_def`, …, `module_proposal`), **zero existing Grapheme programs change meaning**.

If `ext_def` matches a keyword `foo` that is **not** registered in `CompileOptions.syntax_catalog`, lowering immediately fails closed:

> `error: unknown declaration kind 'mcp' — no mounted capability or syntax.gr provides syntax 'mcp'`

### 5.2 Schema-Driven Body Parser

Once `ext_def` is matched against a registered `SyntaxSpec`:

1. **Header validation:**
   - Checks `on <Target>` presence (`required` / `optional` / `forbidden`).
   - Matches each `<mod_kw> <atom>` against declared `header` modifiers (rejecting unknown or duplicate modifiers).
2. **Lexing & LL(1) body parsing (`ext_raw_body`):**
   - Tokenizes the raw slice inside `{ … }` using Grapheme's standard lexical rules (tracking exact 1-based `MirSpan`s relative to the outer file!).
   - Inside any block:
     - If the block is a `map` block: parses `<key_slot> => <val_slot>` entries (optional trailing comma/semicolon).
     - Otherwise: peeks the leading identifier:
       - If followed by `:` and registered as a `prop`: parses `<prop_name>: <value>`.
       - Else if registered as a `clause`: parses the clause's fixed `pattern_item*` sequence, plus `{ … }` recursively parsed against the clause's attached `block` schema (if any).
       - Else: emits a targeted diagnostic listing the valid clauses/properties in this block (`expected one of: use, expose, group, errors`), and recovers to the next line/balanced brace so LSP keeps working on the rest of the file.

---

## 6. Compilation Pipeline & `ExtensionIr` (`grapheme-ext/1`)

### 6.1 Pipeline Integration (`crates/grapheme-compiler/src/pipeline.rs`)

`CompileOptions` gains:
```rust
pub syntax_catalog: crate::SyntaxCatalog,
```

`compile_program` executes in this exact order:

1. **Syntax precheck:** Validate `options.syntax_catalog` (already prechecked when loaded/merged, re-asserted fail-closed).
2. **Link & core HIR lowering:** `modules::link_program` → `hir::lower_from_ast_with_catalog` lowers all `state`, `database`, `struct`, `enum`, `error`, `query`, `mutation`, `task`, `view`, `const` declarations.
3. **Contracts & generics:** `contracts::lower_and_validate` → `generics::check_and_monomorphize`.
4. **Extension lowering & static checking (`extensions::lower_and_verify`):**
   - Matches every `Ast::ExtensionDef` against `options.syntax_catalog`.
   - Parses `ext_raw_body` with exact source spans.
   - Resolves `Target`, `Query`/`Mutation`/`Task`, `Param(op)`, `Variant(err)`, `Error`/`Enum`, and `const` values against the lowered HIR symbol table (failing closed on ambiguous cross-file imports unless disambiguated via alias or qualified path).
   - Evaluates declarative constraints (`unique`, `required`, `at_most_one`, `exhaustive`, `Int(min..=max)`).
   - Enriches every resolved operation reference with its compiler-verified signature (`params`, `return_type`, `throws`, `capabilities`, `kind`).
5. **Optional sandboxed verifier (`verify with <fn>`):**
   - If the `SyntaxSpec` declares `verify with <fn>` and a verifier artifact is attached, invokes `<fn>` inside a **pure, zero-grant Wasm sandbox** (`WasixBackend` with empty `CapabilityPolicy`, deterministic CPU/memory limits, e.g. `max_cpu_ms = 500`, `max_memory_mb = 64`, `max_network_calls = 0`, `max_io_bytes = 0`).
   - Input JSON: `{ "schema": "grapheme-ext-verify/1", "extension": <MirExtension>, "target": <TargetReflection> }`.
   - Output JSON: `{ "diagnostics": [{ "severity": "error" | "warning", "code": "...", "message": "...", "span": { "line": 12, "column": 9 }, "hint": "..." }] }`.
   - Any `"error"` diagnostic fails compilation just like a native compiler error.
6. **MIR lowering & emission:**
   - Appends verified `MirExtension` nodes to `MirProgram.extensions` (`crates/grapheme-artifact/src/mir.rs`).
   - CLI supports `grapheme compile <file> --emit ext-ir` (mirroring `--emit data-ir` and `--emit view-ir`).

### 6.2 `ExtensionIr` Schema (`grapheme-ext/1`)

In `crates/grapheme-artifact/src/mir.rs`:

```rust
pub const EXT_IR_VERSION: &str = "grapheme-ext/1";

pub struct MirProgram {
    // ... existing fields ...
    /// Verified declarative syntax extensions (RFC-0021).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<MirExtension>,
}
```

Example emitted `ExtensionIr` excerpt for `api BillingApi on Billing at "/v1"`:

```json
{
  "schema": "grapheme-ext/1",
  "keyword": "api",
  "name": "BillingApi",
  "target": { "name": "Billing", "kind": "Store" },
  "headers": { "at": "/v1" },
  "span": { "line": 1, "column": 1 },
  "items": [
    { "kind": "clause", "clause": "use", "slots": { "middleware": { "call": "RequestId", "args": {} } } },
    { "kind": "clause", "clause": "use", "slots": { "middleware": { "call": "Cors", "args": { "origins": ["https://app.example.com"] } } } },
    {
      "kind": "clause",
      "clause": "group",
      "slots": { "prefix": "/claims" },
      "children": [
        {
          "kind": "clause",
          "clause": "expose",
          "slots": {
            "op": {
              "symbol": "GetClaim",
              "decl_kind": "Query",
              "target": "Billing",
              "params": [{ "name": "id", "type": "Id<Claim>", "required": true }],
              "return_type": "Claim?",
              "throws": ["ClaimError"],
              "capabilities": []
            },
            "method": "get",
            "path": "/{id}"
          },
          "children": [
            { "kind": "clause", "clause": "require", "slots": { "guard": { "call": "Auth", "args": { "$0": "billing:read" } } } },
            { "kind": "clause", "clause": "bind", "slots": { "param": "id", "source": { "prefix": "path", "field": "id" } } }
          ]
        }
      ]
    },
    {
      "kind": "clause",
      "clause": "errors",
      "slots": { "err": { "symbol": "ClaimError", "decl_kind": "Error", "variants": ["NotFound", "Validation"] } },
      "entries": [
        { "key": "NotFound", "value": 404 },
        { "key": "Validation", "value": 422 }
      ]
    }
  ]
}
```

Notice the payoff: the runtime host (`api` or `mcp`) receives **complete, compiler-verified type schemas, throws sets, structured binding sources (`{ "prefix": "path", "field": "id" }` vs `{ "variant": "body" }`), and capability requirements** directly from the artifact—no re-parsing `.gr`, no drift between source and runtime!

---

## 7. `SyntaxCatalog` Wire Format (`grapheme-syntax/1`)

Compiling `syntax.gr` produces a deterministic JSON catalog stored in `syntax.catalog.json` (and cached in memory):

```json
{
  "$schema": "grapheme-syntax/1",
  "syntaxes": [
    {
      "keyword": "api",
      "target": { "required": true, "kinds": ["Store"] },
      "headers": [
        { "keyword": "at", "name": "base_path", "type": "String", "optional": true }
      ],
      "body": {
        "clauses": [
          {
            "keyword": "expose",
            "pattern": [
              { "slot": "op", "type": { "symbol": ["Query", "Mutation"] }, "scope": "target" },
              { "glue": "as" },
              { "slot": "method", "type": { "enum": ["get", "post", "put", "patch", "delete"] } },
              { "slot": "path", "type": "String" }
            ],
            "block": "Route"
          }
        ],
        "props": [],
        "constraints": []
      },
      "verify": "check_api"
    }
  ],
  "blocks": {
    "Route": {
      "clauses": [
        { "keyword": "access", "pattern": [{ "slot": "level", "type": { "enum": ["public", "authenticated", "internal"] } }] },
        { "keyword": "require", "pattern": [{ "slot": "guard", "type": "Call" }] },
        {
          "keyword": "bind",
          "pattern": [
            { "slot": "param", "type": { "param_of": "op" } },
            { "glue": ":" },
            {
              "slot": "source",
              "type": {
                "prefixed_enum": [
                  { "prefix": "path", "tail": "Ident" },
                  { "prefix": "query", "tail": "Ident" },
                  { "prefix": "header", "tail": "Ident" },
                  { "prefix": "cookie", "tail": "Ident" },
                  { "variant": "body" }
                ]
              }
            }
          ]
        },
        { "keyword": "respond", "pattern": [{ "slot": "status", "type": { "int_range": [100, 599] } }] }
      ]
    },
    "ErrorMap": {
      "map": {
        "key": { "name": "variant", "type": { "variant_of": "err" } },
        "value": { "name": "status", "type": { "int_range": [400, 599] } }
      }
    }
  }
}
```

---

## 8. First-Class LSP Support (`grapheme-lsp`)

`crates/grapheme-lsp` already merges `ElementCatalog` and `CapabilityCatalog` from `grapheme.toml` (`crates/grapheme-lsp/src/lib.rs`). Adding `SyntaxCatalog` gives every custom syntax full IDE support automatically:

1. **Workspace loading & hot reload:**
   - Loads `syntax_catalog` from mounted capabilities + compiles local `syntax.gr` on workspace open and whenever `syntax.gr` or `grapheme.toml` changes.
   - Precheck errors/warnings inside `syntax.gr` surface directly as red/yellow squiggles in `syntax.gr`.
2. **Semantic Tokens (`crates/grapheme-lsp/src/semantic_tokens.rs`):**
   - `DocKnowledge` ingests active `SyntaxCatalog` definitions.
   - Top-level head keyword (`api`, `mcp`), header modifiers (`at`), contextual clause keywords (`use`, `expose`, `group`, `errors`, `access`, `require`, `bind`, `respond`), glue words (`as`), enum values (`get`, `post`, `public`, `tool`), and prefix-typed branch heads (`path`, `query`, `header`, `cookie`, `body`) emit `TOK_KEYWORD` / `TOK_ENUM_MEMBER` dynamically—overriding static TextMate grammars.
   - Resolved symbol slots emit `TOK_FUNCTION` (`GetClaim`), `TOK_TYPE` (`Billing`, `ClaimError`), `TOK_PARAMETER` (`id`, `input`), `TOK_PROPERTY` (`.id` tail of `path.id`), and `TOK_ENUM_MEMBER` (`NotFound`, `Validation`).
3. **Context-Aware Autocomplete (`crates/grapheme-lsp/src/completion.rs`):**
   - Top level → suggests registered head keywords (`api`, `mcp`) with snippet templates.
   - After `api BillingApi on |` → suggests declared `Store`s (`Billing`).
   - Inside `{ | }` → suggests valid `clause` / `prop` starters for the active block (`use`, `expose`, `group`, `errors`; inside `expose { | }`: `access`, `require`, `bind`, `respond`).
   - At enum slot (`expose GetClaim as |`) → suggests `get`, `post`, `put`, `patch`, `delete`.
   - At prefix-typed union slot (`bind id: |`) → immediately suggests `path.`, `query.`, `header.`, `cookie.`, `body`.
   - At `Param(op)` slot (`bind |`) → suggests declared parameters of `GetClaim` (`id`) not yet bound.
   - At `Variant(err)` slot (`errors ClaimError { | }`) → suggests unmapped variants of `ClaimError` (`NotFound`, `Validation`).
4. **Go-to-Definition, Hover, and Rename:**
   - Symbol/Param/Variant slots record exact target references in the LSP index: `F12` on `GetClaim`, `Billing`, `id`, `ClaimError`, or `NotFound` jumps straight to its declaration, and `F2` rename updates all references inside extension blocks.
5. **Tiered Diagnostics:**
   - **Immediate (synchronous, 0 ms code exec):** parse errors, unknown clauses, unresolved targets/ops/params/variants, enum & prefix-typed union mismatches (`pth.id`, `bdy`), int ranges, `unique`/`exhaustive` constraints.
   - **Debounced (optional, sandboxed Wasm):** `verify with <fn>` diagnostics (route collisions, missing `{id}` path bindings, middleware/guard schema checks, auth policy checks).

---

## 9. End-to-End Walkthrough: The `api` Web Framework Capability

To prove the architecture end-to-end, the first capability built on RFC-0021 is `api`:

1. **Mount in `grapheme.toml`:**
   ```toml
   [capabilities.api]
   source = "./capabilities/api"
   allow = ["net.http.serve"]
   ```
2. **Compile-time verification (`check_api` verifier hook):**
   - Flattens `at "/v1"` + nested `group "/claims"` + `expose ... "/{id}"` into canonical `(method, path)` tuples and fails on duplicates or shadowed dynamic segments.
   - Parses `{param}` segments from each route path and verifies every `bind <p>: path.<seg>` references a real segment in that route.
   - Verifies every required parameter of `op` has a `bind` (or fails closed).
   - Validates `use` middleware (`RequestId`, `Cors(origins: [...])`) and `require` guard (`Auth("billing:read")`) names and argument shapes against the `api` capability's registry.
   - Enforces fail-closed auth: every `expose` block must declare either `access public` or at least one `require ...` guard (or `access authenticated`).
   - Verifies that `errors` mappings cover errors in exposed operations' `throws` clauses (warning on unmapped errors that will fall back to `500`).
3. **Runtime execution (`grapheme api serve`):**
   - Compiles the project into a `MirProgram` containing `extensions` (`grapheme-ext/1`).
   - Reads `BillingApi` from `extensions`, builds a radix router over `grapheme-runtime`'s existing `net_http_serve` (`HttpRequest` / `HttpResponse` / `HttpServeConfig`), wires `RequestId` / `Cors` middleware and `Auth(...)` guards, deserializes and validates `path.*` / `body` against the compiler-emitted param types, invokes `GetClaim`/`CreateClaim` through `GraphemeEngine` under `PolicyGuard`, and translates thrown `ClaimError` variants using the verified status table.

---

## 10. Self-Hosted Compiler Parity & Bootstrap Impact

- `compiler/*.gr` (RFC-0013) does **not** need `syntax.gr` parsing to compile itself, so the 3-stage bootstrap fixed point is completely untouched.
- When user programs use syntax extensions on the self-hosted path, `compiler/parser.gr` and `compiler/check.gr` only need the same ~10-line `ext_def` balanced-brace rule plus a ~300-line JSON `SyntaxCatalog` clause interpreter—no dynamic grammar engine required.

---

## 11. Phased Implementation Plan

1. **Phase 1 — `SyntaxCatalog`, `syntax.gr` Parser, and Precheck Gate (`grapheme-compiler`)**
   - Define `SyntaxCatalog` (`grapheme-syntax/1`), shared reserved keyword table (`SYN001`–`SYN008`, `SYNW01`–`SYNW04`), and `syntax.gr` parser (including prefix-typed enum unions).
   - Unit tests covering valid `api` & `mcp` `syntax.gr` specs and every hard-fail/warning precheck code.
2. **Phase 2 — `ext_def`, Schema-Driven Lowering, and `ExtensionIr` (`grapheme-compiler`, `grapheme-artifact`, `grapheme-cli`)**
   - Add `ext_def` fallback rule to `grapheme.pest`.
   - Implement schema-driven body parser + HIR symbol/param/variant resolver (with fail-closed import clash checks) + declarative constraint checker.
   - Add `MirProgram.extensions` (`grapheme-ext/1`), `CompileOptions.syntax_catalog`, `CapabilityCompilerSpec.syntax_catalog`, and `grapheme compile --emit ext-ir`.
3. **Phase 3 — LSP Integration (`grapheme-lsp`)**
   - Load `SyntaxCatalog` from mounted capabilities and local `syntax.gr` (with reload on save).
   - Wire dynamic semantic tokens, context-aware completions (`on Target`, clauses, enums, prefix-typed unions, `Param(op)`, `Variant(err)`), hover, go-to-definition, rename, and diagnostics.
4. **Phase 4 — Sandboxed `verify with <fn>` Hook & Reference `api` Capability**
   - Execute pure zero-grant Wasm verifiers via `WasixBackend` during compilation (and debounced in LSP).
   - Build the reference `api` web framework capability (`BillingApi` end-to-end with `net_http_serve`) and `mcp` smoke fixture.

---

## 12. Locked v1 Design Decisions

1. **Typing `Call` arguments (`Cors(origins: [...])`, `Auth("billing:read")`):** Core validates call syntax and literal/const argument shapes; the framework's pure `verify` hook (`check_api`) validates callee names and argument schemas against its registry.
2. **Authoring file & config:** Dedicated `syntax.gr` at project root (overridable via `[project] syntax = "syntax.gr"` in `grapheme.toml`) and `compiler.syntax_source = "syntax.gr"` in `grapheme.capability/v1`.
3. **Prefix-typed enum unions (`bind id: path.id` vs `bind input: body`):** Inline enums support an optional `.<Ident>` suffix per branch (`path.<Ident> | query.<Ident> | header.<Ident> | cookie.<Ident> | body`), providing instant LSP autocomplete and declarative typo errors across `api`, `cli`, and other frameworks without waiting for a Wasm verifier.
4. **Cross-file `target` resolution:** `on <Target>` accepts `qualified_ident` (imported or module-qualified). Ambiguous bare imports fail closed with an import-clash diagnostic, resolved cleanly by the developer via an import alias or qualified path.

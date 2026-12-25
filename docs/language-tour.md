# Language Tour

This page gives a conceptual map of Grapheme syntax and workflow structure.

## Mental Model

A Grapheme program defines one or more executable units (for example, queries or mutations) that compose module operations into a stateful flow.

Think in three layers:

1. intent (what outcome you want),
2. flow (how data moves and branches),
3. capabilities (which modules perform side effects).

## Building Blocks

- Imports: declare module capabilities (`import core from "grapheme/core"`) or load Grapheme files, including the first-party library (`import { StartsWith } from "std::strings"`, `import { First } from "std::lists"`, `import { Merge } from "std::maps"`, `import { HexEncode } from "std::encode"`, `import { Encode } from "std::url"`, `import { Parse } from "std::json"`, `import { Get } from "std::http"`, `import { ReadText } from "std::io"`, `import { Query } from "std::sql"`, `import { ToList } from "std::csv"`, `import { Parse as ParseYaml } from "std::yaml"`, `import { Escape } from "std::html"`). Stage 3 decode helpers accept full UTF-8; see `stdlib/README.md`. Stage 4 `std::http` / `std::io` / `std::sql` are typed facades over the existing host capabilities and still go through `PolicyGuard`. Pipeline `json.*` / `url.*` / `encode.*` / `csv.*` / `yaml.*` / `html.*` ops and `grapheme/http` / `grapheme/io` / `grapheme/sql` stay in `crates/grapheme-stdlib`. Native LLVM/C99 does not execute HTTP, IO, or SQL.
- Executables: define named workflow entry points (`query`, `mutation`, `iterator`, …).
- **Parameters (0.7.0):** named `$param` lists with defaults on pipeline ops; bind via `call` or CLI `--args-json`.
- **Statement bodies:** `let`, `throws`, `fail`, `?`, `if value is Error(name)`, and `match` inside `query`, `mutation`, `task`, `iterator`, and `subscription`. Parameters in that body are bare names. `$name` is a tag binding. Pipeline ops still use `$param`.
- **Tags / `using` (0.7.0):** ambient tagged bindings activated for a scoped block.
- **State stores (0.8.0):** `state Name { … }` with `mutation` / `apply`, revisions, and `grapheme session`.
- **Views / UI glyphs (0.8.0):** pure `view` trees, View IR, and `glyph … on Store { expose …; View }`.
- Operations: call module functions.
- State transitions: evolve structured data through steps.
- Control flow: branch and iterate with explicit intent.
- **Stage B AOT (0.7.0):** compile/run workflows through the Wasm container path (`grapheme build` defaults to `stage_b`).

## Statement bodies, `let`, and `throws`

A pipeline op is still a chain of steps, and its parameters are still `$name`. An op may instead use a statement body. That body declares bare parameters and reads them by those names:

```gr
error PayError { code: Int }

query Charge(cents: Int) on Any throws PayError -> Int {
  if cents <= 0 {
    fail PayError { code: 1, message: "empty" }
  }
  let paid = cents
  return paid
}
```

`let paid = cents` is visible until the end of the block and nowhere else. `let paid: Int = cents` keeps that type. `Charge` returns `Int | PayError` to its caller. The caller handles it with `paid?` (only if the caller also declares `throws`), `if result is PayError(e) { ... } else { ... }` (the else branch sees `Int`), or `match result { PayError(e) => 0, _ => result }`. `?` in an op that does not declare `throws` is a compile error. So is using `Int | PayError` where an `Int` is required.

`http.get(...)` in a statement body has type `Any | CapabilityError`. `Timeout` is the other built-in error. Neither is raised by the runtime in this slice, and a statement body is typechecked and stored on the artifact but not executed yet.

## Authoring Style

Prefer:

- explicit data shaping,
- small composable steps,
- stable module ops unless experimental behavior is required.

Avoid:

- hidden side-effect assumptions,
- monolithic workflow blobs,
- overloading one executable with unrelated jobs.

## Safety Model

Grapheme is designed to run with policy boundaries around side effects.

In practice, that means your workflow logic and operational permissions stay separate:

- source defines intent,
- runtime policy defines allowed external actions.

## Learn by Running

Use these examples to see core language patterns:

- `examples/hello-world.gr`
- `examples/params-call-bind.gr` (executable parameters)
- `examples/tag-using-scope.gr` (tags + scoped `using`)
- `examples/core-merge.gr`
- `examples/core-filter.gr`
- `examples/resilience-composition.gr`
- `examples/mutation-state-machine-apply.gr`

Author extract: `docs/internal/language/params-and-tags-v1.md`.

Then progress to scenario playbooks in `playbooks.md`.

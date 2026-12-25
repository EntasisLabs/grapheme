# Grapheme standard library (v1)

This directory is the first-party Grapheme library: pure `.gr` modules that
programs import with the reserved `std::` prefix. It sits beside the language
built-ins, the Rust crate `crates/grapheme-stdlib`, and host capability modules.
It does not replace any of those surfaces.

RFC-0019 records the locked v1 decisions. Stage 1 ships the tree, the load
path, and one initial module.

## v1 rules

1. **Pure Grapheme modules.** Files in this directory are ordinary `.gr`
   sources. They use language built-ins only. Clocks, entropy, files, sockets,
   TLS, databases, secrets, and process execution stay host capabilities.
2. **`std::` import prefix.** Programs name library modules with the reserved
   specifier `std::`, for example `"std::strings"`. The prefix is distinct from
   `@/` and cannot be shadowed by a user directory or file.
3. **ASCII-only v1.** Helpers in this tree are documented as ASCII-only.
   Unicode case-folding and Unicode whitespace wait for a later decision.
   A Grapheme `Trim` is not built on `Char.is_whitespace` in v1, because that
   built-in does not yet match across the Rust runtime and the C99/LLVM
   runtimes.
4. **No prelude.** Every library use is an explicit `import`. Nothing is
   injected into a program automatically.
5. **Every top-level definition is importable.** There is no `export` keyword
   in v1. Named imports (`import { StartsWith } from "std::strings"`) and
   namespace imports (`import strings from "std::strings"`) use the existing
   file-import forms.
6. **`crates/grapheme-stdlib` and `grapheme/core` stay unchanged.** Pipeline
   programs keep `import core from "grapheme/core"` and `core.*` ops. The
   Grapheme library is a separate typed API.
7. **`compiler/*.gr` stays built-in-only.** The bootstrap compiler does not
   import this library. `stdlib/` is not part of the 3-stage C99/LLVM fixed
   point.

## Import examples

```gr
import { StartsWith, Contains } from "std::strings"

import strings from "std::strings"
// strings.StartsWith(...)  or  strings::StartsWith(...)

import core from "grapheme/core"
```

Capability imports such as `"grapheme/core"` and `"grapheme/http"` keep their
current meaning. Specifiers such as `"grapheme/std/strings.gr"` and
`"grapheme/strings"` are not library imports.

## Shipping

Library sources ship with the compiler and are embedded in the CLI and Wasm
binaries, so a released toolchain can resolve `"std::strings"` without a git
checkout on disk. There is no separate library version in v1.

## Stage 1 modules

| Module | Specifier | Notes |
| --- | --- | --- |
| `strings.gr` | `"std::strings"` | Minimal ASCII helpers: `IsEmpty`, `Len`, `StartsWith`, `EndsWith`, `Contains`, `Slice`. |

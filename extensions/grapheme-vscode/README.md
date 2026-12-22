# Grapheme VS Code Extension

VS Code language support for Grapheme Lang (`.gr`) powered by `grapheme-lsp` **0.15.0**.

## Runtime Model

The extension runs a prebuilt LSP binary and does not invoke Cargo at runtime.

Binary resolution order:

1. `grapheme.lsp.binaryPath` (explicit path)
2. bundled binary at `server/grapheme-lsp` (or `.exe` on Windows)
3. auto-download from GitHub Releases into VS Code global storage

Set `grapheme.lsp.releaseTag` to `v0.15.0` (or `latest`) when using auto-download.

## Supported Features

- **Humanized diagnostics & Quick Fixes** — readable parse/type errors with full-token underlines, Levenshtein *"did you mean ...?"* hints, one-click Quick Fixes (missing imports, typo replacements), and `proof`/`test` scaffold refactors
- **Live static `proof` verification & CodeLens** — real-time proof diagnostics (`grapheme-proof`) and clickable `✓` / `✗` / `?` Proof and `▶` Test CodeLens actions
- **Context-aware autocomplete** — tailored to cursor scope (`import` paths & `{ named }` members, `proof {}` + `old.<field>`, `test {}`, `view {}` + mounted UI catalogs, `style {}`, `transition -> <Variant>`, unused named-arg keys, `$current.*`, and imported `.gr` namespaces)
- **Single-pass semantic highlighting & TextMate grammar** — string-aware highlighting with `{...}` interpolations, triple-quoted strings, fluid lengths, enums, directives, and `semanticTokenScopes`
- **Rich hover & named-parameter signature help** — stdlib ops, mounted capability ops, local/imported user symbols, store fields, and proof/test keywords
- **Cross-file navigation & workspace tooling** — Go-to-Definition (`ns.Member`, `ns::Type`, named imports, import paths), Find References, Rename Symbol, full Document Symbols, and formatting
- **Built-in CLI runner & Status Bar menu** — Verify Proofs, Run Tests & Proofs, Run File, and Restart Language Server from the editor title bar, context menu, CodeLens, or `$(beaker) Grapheme` status bar item (executed via `vscode.ProcessExecution`)
- **Automatic `grapheme.toml` & mounted capability watching** — loads mounted `ElementCatalog` and `CapabilityCatalog` manifests automatically

## Settings

- `grapheme.cli.binaryPath` — path to the `grapheme` CLI binary used by CodeLens and runner commands (default: `grapheme`)
- `grapheme.lsp.binaryPath` — explicit path to a local `grapheme-lsp` binary
- `grapheme.lsp.releaseRepo` — GitHub `owner/repo` hosting release assets (default: `entasislabs/grapheme`)
- `grapheme.lsp.releaseTag` — use `v0.15.0` or `latest`
- `grapheme.lsp.autoDownload` — automatically download `grapheme-lsp` when missing

## Expected Release Asset Names

Auto-download looks for one of these names by platform:

- `grapheme-lsp-linux-x64`
- `grapheme-lsp-linux-arm64`
- `grapheme-lsp-macos-x64`
- `grapheme-lsp-macos-arm64`
- `grapheme-lsp-windows-x64.exe`
- `grapheme-lsp-windows-arm64.exe`

## Local Development

```bash
cd extensions/grapheme-vscode
npm install
npm run build
```

Press `F5` in VS Code to launch an Extension Development Host.

## Package VSIX

```bash
cd extensions/grapheme-vscode
npx --yes @vscode/vsce package --allow-missing-repository
```

## Related Docs

- LSP quickstart: `docs/internal/lsp/quickstart.md`
- Release guide: `docs/internal/release/lsp-release.md`

# Vendored RFC-0019 stdlib sources

These `.gr` files are a packaging mirror of the canonical repo-root `stdlib/`
directory. Edit `stdlib/*.gr`, then copy the same bytes here.

`cargo package` only ships files inside this crate, so the compiler embeds
these vendored copies. The test
`vendored_stdlib_matches_workspace_canonical_sources` fails if the copies
drift from repo-root `stdlib/*.gr`. That check is skipped when the crate is
built outside the workspace, including from a packaged tarball.

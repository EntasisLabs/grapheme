# Grapheme Docs (Product-Facing)

Grapheme is for teams who are done with fragile automation.

If your workflows matter, they should be legible, policy-aware, and production-safe by design.

This directory is the product track: outcome-first, language-first, and operator-realistic.

## Release notes

- [CHANGELOG.md](../CHANGELOG.md) — version history and crate alignment per release.
- **0.8.0 GraphemeUI language:** stores, views, UI glyphs — `docs/internal/release/release-0.8.0.md`, `docs/internal/rfc/rfc-0007-graphemeui-views-v1.md`
- **2026-12-17 UI syntax (unreleased):** const, theme, named style, `below`, view params and slots — `docs/SPEC.md`
- **0.7.0 language + Stage B:** params/tags + AOT container — `docs/internal/release/release-0.7.0.md`, `docs/internal/language/params-and-tags-v1.md`
- **0.6.0 extensible platform:** Wasm discovery, hotload, capability modules — `docs/internal/roadmaps/release-0.6.0-extensible-platform.md`

## Start Here

1. why-grapheme.md
2. quickstart.md
3. tutorials/README.md
4. hero-workflow.md
5. language-tour.md
6. playbooks.md
7. capabilities.md
8. faq.md
9. ../stdlib/README.md — first-party Grapheme library (`std::strings`, `std::lists`, `std::maps`, `std::encode`, `std::url`, `std::json`, `std::http`, `std::io`, `std::sql`, `std::csv`, `std::yaml`, `std::html`)

## Who This Is For

- Builders who need automation that survives contact with production.
- Teams who need policy boundaries without rewriting business logic.
- Agents and humans who need the same workflow source to stay understandable.

## Product Promise

Grapheme aims to make workflow automation:

- explicit in intent,
- safe in execution,
- fast to evolve.

## Relationship to Internal Docs

Legacy and deep technical documentation now lives under `docs/internal/`.
Use that tree for compiler/runtime internals, release workflows, and contributor-facing references.

## Learning Tracks

- Full tutorial curriculum: `docs/tutorials/README.md`
- Real-world scenario pack: `examples/realworld/README.md`
- Flagship practical build-along: `docs/tutorials/08-weekly-kpi-build-along.md`
- Support triage build-along: `docs/tutorials/09-support-triage-build-along.md`
- Invoice intake build-along: `docs/tutorials/10-invoice-intake-build-along.md`

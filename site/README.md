# Grapheme site

Product site for Grapheme — landing, docs, and an in-browser WASM playground (SvelteKit), in the spirit of svelte.dev.

## Develop

From the repo root:

```bash
bash scripts/build-runtime-wasm.sh   # once (or after runtime changes)
cd site
npm install
npm run sync-wasm
npm run sync-docs
npm run dev
```

Open http://localhost:5173

## Surfaces

| Route | Purpose |
| --- | --- |
| `/` | Brand landing |
| `/docs/*` | Product docs mirrored from `docs/` (excludes `docs/internal/`) |
| `/playground` | Client-side compile + execute via `grapheme-wasm.wasm` |

## Playground notes

- Loads the RFC-0006 WASI engine in the browser through `@bjorn3/browser_wasi_shim`.
- Wasm-safe stdlib only: `core`, `json`, `csv`, `yaml`, `html`.
- Host-only ops (`http`, `sql`, …) fail closed by design.

## Build

```bash
npm run build   # writes static site to site/build
npm run preview
```

The WASM binary is copied into `static/` at build time and is gitignored (~3.6MB). A local build of this tree, and a rollback that publishes it again, runs `scripts/build-runtime-wasm.sh` before `npm run build`.

### Base path

The site can be served from the domain root or under a URL prefix. `BASE_PATH` (read in `svelte.config.js`) sets SvelteKit's `kit.paths.base`; every internal link and asset URL goes through `resolve()` / `asset()` from `$app/paths`, so the prefix is applied everywhere at build time.

| Deploy target | `BASE_PATH` | `PUBLIC_SITE_URL` |
| --- | --- | --- |
| GitHub Pages, custom domain (SvelteKit rollback) | *(empty)* | `https://grapheme-lang.org` |
| GitHub Pages project site (if the custom domain is removed) | `/grapheme` | `https://entasislabs.github.io` |
| Local `vite dev` / `preview` | *(empty)* | *(optional)* |

```bash
PUBLIC_SITE_URL=https://grapheme-lang.org npm run build
npm run preview   # serves at http://localhost:4173/

# Project-site layout, for checking that base-path handling still works:
BASE_PATH=/grapheme PUBLIC_SITE_URL=https://entasislabs.github.io npm run build
npm run preview   # serves at http://localhost:4173/grapheme/
```

`PUBLIC_SITE_URL` is scheme + host only (no path); it is combined with the base path for canonical and Open Graph URLs.

## Deploy (GitHub Pages)

**Live site:** https://grapheme-lang.org/ (custom domain; https://entasislabs.github.io/grapheme/ redirects there)

[`.github/workflows/pages-site.yml`](../.github/workflows/pages-site.yml) publishes the live site. On every push to `main` and on `workflow_dispatch` it:

1. Checks out this repo and [EntasisLabs/grapheme-ui](https://github.com/EntasisLabs/grapheme-ui) at `main` into `grapheme-ui/`.
2. Installs stable Rust with the `wasm32-unknown-unknown` target and the `wasm-bindgen-cli` version pinned in `grapheme-ui/Cargo.lock`.
3. Downloads `grapheme-linux-x64` and `SHA256SUMS` from the latest [EntasisLabs/grapheme GitHub Release](https://github.com/EntasisLabs/grapheme/releases/latest), verifies the binary checksum, and uses that CLI for the site build.
4. Runs `GRAPHEME_BIN=$RUNNER_TEMP/grapheme-bin/grapheme-linux-x64 DOCS_DIR=$GITHUB_WORKSPACE/docs OUT=$GITHUB_WORKSPACE/site-out ./grapheme-ui/scripts/site-build.sh`.
5. Verifies `site-out` (`index.html`, `404.html`, `playground/index.html`, `docs/index.html`, `docs/why-grapheme/index.html`, `CNAME` equal to `grapheme-lang.org`, `.nojekyll`, `favicon.svg`, `og.png`, `robots.txt`, `sitemap.xml`, a non-empty `pkg/hydrate_web.js` + `pkg/hydrate_web_bg.wasm`, and the `/rndr/` bundle: `rndr/site.js`, `rndr/pkg/site_rndr.js`, `rndr/pkg/site_rndr_bg.wasm`, `rndr/pkg/webgl/site_rndr.js`, `rndr/pkg/webgl/site_rndr_bg.wasm`).
6. Uploads `site-out` with `actions/upload-pages-artifact` and publishes it with `actions/deploy-pages` to the `github-pages` environment.

Pull requests that touch the workflow or `docs/**` run the same build and output checks. `actions/configure-pages`, the artifact upload, and the deploy job are skipped on those runs.

The Cargo cache key is `pages-grapheme-ui` (`Swatinem/rust-cache`, workspace `grapheme-ui`). The workflow uses `contents: read`, `pages: write`, and `id-token: write`.

This SvelteKit tree is unchanged so rollback stays a revert of `pages-site.yml` to the previous job: Node 22, `npm ci && npm run build` in `site/`, artifact `site/build`, with `BASE_PATH` taken from `actions/configure-pages` and `PUBLIC_SITE_URL` pinned to `https://grapheme-lang.org`.

**One-time setup:** in the repository go to *Settings → Pages → Build and deployment* and set *Source* to **GitHub Actions**. Until that is done, the `Configure Pages` step fails with `Get Pages site failed` on deploys. Nothing else needs configuring; the `github-pages` environment is created automatically on the first deploy.

Notes:

- `site-build.sh` writes `.nojekyll` into every artifact so GitHub Pages does not run Jekyll. This tree's `static/.nojekyll` is what a SvelteKit rollback ships (it keeps `_app/` out of Jekyll).
- `CNAME` (`grapheme-lang.org`) is copied from grapheme-ui `examples/site/CNAME` into every artifact. Because the site is deployed from an Actions artifact rather than a branch, a deploy without it would detach the custom domain; the workflow fails the build if it is missing or is not `grapheme-lang.org`. This tree's [`static/CNAME`](static/CNAME) is the same value and is what a SvelteKit rollback ships.
- `404.html` is a rendered page. GitHub Pages serves it for unknown URLs.
- The root `/` of the deployed site is `index.html`; `docs/index.html` redirects to `/docs/why-grapheme`.
- `pkg/hydrate_web.js` and `pkg/hydrate_web_bg.wasm` are the shared hydration bundle. The workflow fails the build if either is missing or empty.

### Custom domain: `grapheme-lang.org`

The site is served from the apex domain `grapheme-lang.org`. The pieces, and where each one lives:

| Piece | Where | Value |
| --- | --- | --- |
| Pages custom domain | Repo *Settings → Pages → Custom domain* (also settable via the Pages API `cname` field) | `grapheme-lang.org` |
| `CNAME` file in every deploy | grapheme-ui `examples/site/CNAME` (rollback copy: [`static/CNAME`](static/CNAME)) | `grapheme-lang.org` |
| Canonical / OG origin | pinned in grapheme-ui `scripts/site-build.sh` | `https://grapheme-lang.org` |

**DNS** (at the registrar / DNS provider for `grapheme-lang.org`):

| Name | Type | Value |
| --- | --- | --- |
| `@` (apex) | `A` | `185.199.108.153` |
| `@` (apex) | `A` | `185.199.109.153` |
| `@` (apex) | `A` | `185.199.110.153` |
| `@` (apex) | `A` | `185.199.111.153` |
| `@` (apex), optional | `AAAA` | `2606:50c0:8000::153`, `2606:50c0:8001::153`, `2606:50c0:8002::153`, `2606:50c0:8003::153` |
| `www`, optional | `CNAME` | `entasislabs.github.io` (no repository name in the target) |

All four `A` records are required; do not put a `CNAME` on the apex. If `www` is added, GitHub redirects `www.grapheme-lang.org` to the apex automatically once the apex is the configured custom domain. GitHub's current values: https://docs.github.com/pages/configuring-a-custom-domain-for-your-github-pages-site/managing-a-custom-domain-for-your-github-pages-site

Verify with `dig +short grapheme-lang.org A` (expect the four IPs) and `dig +short www.grapheme-lang.org CNAME` (expect `entasislabs.github.io.`).

**After DNS propagates:**

1. *Settings → Pages* shows "DNS check successful". GitHub then requests a Let's Encrypt certificate, which can take up to an hour after the check passes.
2. Once the certificate exists, tick *Enforce HTTPS*. Until then `http://grapheme-lang.org` works but `https://` does not, and the *Enforce HTTPS* checkbox is greyed out.
3. Optionally add `grapheme-lang.org` under the organisation's *Settings → Pages → Verified domains* to prevent takeover.

**Removing or changing the domain:** update grapheme-ui `examples/site/CNAME`, the origin pinned in grapheme-ui `scripts/site-build.sh`, and the Pages setting together. A SvelteKit rollback also updates `static/CNAME` and `PUBLIC_SITE_URL` in the restored workflow. `site-build.sh` emits absolute `https://grapheme-lang.org` URLs, so removing the custom domain does not by itself switch canonical links to `https://entasislabs.github.io/grapheme/`.

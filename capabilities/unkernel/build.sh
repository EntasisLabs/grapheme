#!/usr/bin/env bash
# Build (and optionally pack) the `unkernel` external capability bundle:
# - Installs the zero-dependency `unkernel` npm SDK and stages its runtime into `host/vendor/unkernel/`
#   (flat directory with no `node_modules` or symlinks, so `grapheme install` copies it cleanly)
# - Copies browser assets (`web.mjs`, `unkernel.wasm`) into `assets/unkernel/`
# - Ensures `bin/grapheme-unkernel` is executable
# - With `--pack`: creates `dist/grapheme-unkernel-<version>.tar.gz` + `SHA256SUMS`
set -euo pipefail

CAP_DIR="$(cd "$(dirname "$0")" && pwd)"
PACK=0
for arg in "$@"; do
  case "$arg" in
    --pack) PACK=1 ;;
    *) echo "Unknown flag: $arg" >&2; exit 2 ;;
  esac
done

chmod +x "$CAP_DIR/bin/grapheme-unkernel"

echo "Installing unkernel SDK in $CAP_DIR/host..."
if command -v pnpm >/dev/null 2>&1; then
  (cd "$CAP_DIR/host" && pnpm install --prod --no-frozen-lockfile)
elif command -v npm >/dev/null 2>&1; then
  (cd "$CAP_DIR/host" && npm install --omit=dev --no-audit --no-fund)
else
  echo "error: npm or pnpm is required to install unkernel" >&2
  exit 1
fi

UNK_PKG="$CAP_DIR/host/node_modules/unkernel"
if [ ! -d "$UNK_PKG/dist" ]; then
  echo "error: expected $UNK_PKG/dist after install" >&2
  exit 1
fi

# Stage flat copy into host/vendor/unkernel (grapheme install filters out node_modules).
rm -rf "$CAP_DIR/host/vendor/unkernel"
mkdir -p "$CAP_DIR/host/vendor/unkernel"
cp -RL "$UNK_PKG/dist" "$CAP_DIR/host/vendor/unkernel/dist"
for f in package.json LICENSE LICENSE-MIT THIRD-PARTY.md; do
  [ -f "$UNK_PKG/$f" ] && cp -L "$UNK_PKG/$f" "$CAP_DIR/host/vendor/unkernel/$f"
done

# Stage browser assets under assets/unkernel/ for serve apps.
mkdir -p "$CAP_DIR/assets/unkernel"
for f in web.mjs unkernel.wasm; do
  [ -f "$UNK_PKG/dist/$f" ] && cp -L "$UNK_PKG/dist/$f" "$CAP_DIR/assets/unkernel/$f"
done

echo "Built capabilities/unkernel:"
ls -lh "$CAP_DIR/bin/grapheme-unkernel" "$CAP_DIR/host/vendor/unkernel/dist/" 2>/dev/null || true

if [ "$PACK" = "1" ]; then
  VERSION="$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$CAP_DIR/capability.json" | head -n1)"
  DIST="$CAP_DIR/dist"
  STAGE="$DIST/grapheme-unkernel-$VERSION"
  rm -rf "$STAGE"
  mkdir -p "$STAGE/host"
  cp "$CAP_DIR/capability.json" "$CAP_DIR/README.md" "$STAGE/"
  cp -R "$CAP_DIR/bin" "$CAP_DIR/assets" "$CAP_DIR/templates" "$STAGE/"
  cp "$CAP_DIR/host/package.json" "$CAP_DIR/host/cli.mjs" "$CAP_DIR/host/policy.mjs" "$STAGE/host/"
  cp -R "$CAP_DIR/host/vendor" "$STAGE/host/vendor"
  ARCHIVE="$DIST/grapheme-unkernel-$VERSION.tar.gz"
  tar -czf "$ARCHIVE" -C "$DIST" "grapheme-unkernel-$VERSION"
  (cd "$DIST" && sha256sum "grapheme-unkernel-$VERSION.tar.gz" > SHA256SUMS)
  rm -rf "$STAGE"
  echo "Packed: $ARCHIVE"
  cat "$DIST/SHA256SUMS"
fi

#!/usr/bin/env bash
# Build (and optionally pack) the pure-Rust `unkernel` external capability bundle:
# - Compiles the zero-JS Wasmtime 48 host (`host-rs`) in release mode into `bin/grapheme-unkernel`
# - Downloads & SHA-256 verifies `unkernel.wasm` directly from the pithings/unkernel GitHub release
#   into `assets/unkernel/unkernel.wasm` (no Node.js, npm, or pnpm required)
# - With `--pack`: creates `dist/grapheme-unkernel-<version>.tar.gz` + `SHA256SUMS`
set -euo pipefail

CAP_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$CAP_DIR/../.." && pwd)"
RELEASE_TAG="v0.3.0-261211-8c60aa6"
RELEASE_URL="${UNKERNEL_RELEASE_URL:-https://github.com/pithings/unkernel/releases/download/${RELEASE_TAG}}"
WASM_SHA256="462be42ae29e3b0797dbb49fd55bf1a092d8b7f31c4dcd781c42038edd52d61b"

PACK=0
for arg in "$@"; do
  case "$arg" in
    --pack) PACK=1 ;;
    *) echo "Unknown flag: $arg" >&2; exit 2 ;;
  esac
done

echo "Building pure-Rust Wasmtime host (host-rs)..."
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
CARGO_TARGET_DIR="$TARGET_DIR" cargo build --release --manifest-path "$CAP_DIR/host-rs/Cargo.toml"

mkdir -p "$CAP_DIR/bin"
cp "$TARGET_DIR/release/grapheme-unkernel" "$CAP_DIR/bin/grapheme-unkernel"
chmod +x "$CAP_DIR/bin/grapheme-unkernel"

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    echo "error: sha256sum or shasum is required" >&2
    exit 1
  fi
}

# Fetch & verify unkernel.wasm directly (no Node/npm/pnpm needed).
mkdir -p "$CAP_DIR/assets/unkernel"
WASM_OUT="$CAP_DIR/assets/unkernel/unkernel.wasm"
if [ ! -f "$WASM_OUT" ]; then
  echo "Fetching unkernel.wasm (${RELEASE_TAG})..."
  TMP_WASM="$WASM_OUT.tmp.$$"
  curl -fL --retry 3 -o "$TMP_WASM" "${RELEASE_URL}/unkernel.wasm"
  ACTUAL_SHA="$(sha256_file "$TMP_WASM")"
  if [ "$ACTUAL_SHA" != "$WASM_SHA256" ]; then
    rm -f "$TMP_WASM"
    echo "error: SHA-256 mismatch for unkernel.wasm (expected $WASM_SHA256, got $ACTUAL_SHA)" >&2
    exit 1
  fi
  mv "$TMP_WASM" "$WASM_OUT"
fi

echo "Built capabilities/unkernel (pure Rust, zero JS):"
ls -lh "$CAP_DIR/bin/grapheme-unkernel" "$WASM_OUT"

if [ "$PACK" = "1" ]; then
  VERSION="$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$CAP_DIR/capability.json" | head -n1)"
  DIST="$CAP_DIR/dist"
  STAGE="$DIST/grapheme-unkernel-$VERSION"
  rm -rf "$STAGE"
  mkdir -p "$STAGE"
  cp "$CAP_DIR/capability.json" "$CAP_DIR/README.md" "$STAGE/"
  cp -R "$CAP_DIR/bin" "$CAP_DIR/assets" "$CAP_DIR/templates" "$STAGE/"
  ARCHIVE="$DIST/grapheme-unkernel-$VERSION.tar.gz"
  tar -czf "$ARCHIVE" -C "$DIST" "grapheme-unkernel-$VERSION"
  (cd "$DIST" && printf "%s  %s\n" "$(sha256_file "grapheme-unkernel-$VERSION.tar.gz")" "grapheme-unkernel-$VERSION.tar.gz" > SHA256SUMS)
  rm -rf "$STAGE"
  echo "Packed: $ARCHIVE"
  cat "$DIST/SHA256SUMS"
fi

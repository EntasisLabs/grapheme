#!/usr/bin/env bash
set -euo pipefail

# Runs the full RFC-0013 Stage 1 -> Stage 2 -> Stage 3 fixed-point self-hosting bootstrap:
#   Stage 0 (Rust)   compiles compiler/*.gr (10 modules) -> stage1.c -> cc -> ./stage1
#   Stage 1 (native) compiles compiler/*.gr (10 modules) -> stage2.c -> cc -> ./stage2
#   Stage 2 (native) compiles compiler/*.gr (10 modules) -> stage3.c
#   Verifies stage1.c == stage2.c == stage3.c (byte-for-byte identical) AND validates
#   stage2's emitted grapheme-artifact CFG MIR via mir_verify::verify_function.

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

cargo test --release -p grapheme-sdk --test self_hosted_bootstrap -- --nocapture

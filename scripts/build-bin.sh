#!/usr/bin/env bash
# Build the host binary and the guest agent as static executables -> dist/
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${MOTE_OUT:-$ROOT/dist}"
WORK="${MOTE_WORK:-$HOME/.cache/mote-build}"
TARGET=x86_64-unknown-linux-musl
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$WORK/target}"
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"

cd "$ROOT"
cargo build --release --workspace --target "$TARGET"
mkdir -p "$OUT"
cp "$CARGO_TARGET_DIR/$TARGET/release/mote" "$CARGO_TARGET_DIR/$TARGET/release/mote-agent" "$OUT/"
ls -lh "$OUT/mote" "$OUT/mote-agent"

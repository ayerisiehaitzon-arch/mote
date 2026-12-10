#!/usr/bin/env bash
# Build the guest kernel: tinyconfig + guest/kernel.config -> dist/vmlinux
set -euo pipefail

VER="${KERNEL_VERSION:-6.12.121}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${MOTE_OUT:-$ROOT/dist}"
WORK="${MOTE_WORK:-$HOME/.cache/mote-build}"
MAJOR="v${VER%%.*}.x"

mkdir -p "$WORK" "$OUT"
cd "$WORK"

if [ ! -d "linux-$VER" ]; then
  echo "==> downloading linux $VER"
  curl -fsSL "https://cdn.kernel.org/pub/linux/kernel/$MAJOR/linux-$VER.tar.xz" -o "linux-$VER.tar.xz"
  curl -fsSL "https://cdn.kernel.org/pub/linux/kernel/$MAJOR/sha256sums.asc" -o sha256sums.asc
  grep " linux-$VER.tar.xz\$" sha256sums.asc | sha256sum -c -
  tar xf "linux-$VER.tar.xz"
fi

cd "linux-$VER"
echo "==> configuring"
make -s tinyconfig >/dev/null
./scripts/kconfig/merge_config.sh -m .config "$ROOT/guest/kernel.config" >/dev/null
make -s olddefconfig >/dev/null

# Fail loudly if kconfig silently dropped something we asked for.
missing=0
while IFS= read -r line; do
  if ! grep -qx "$line" .config; then
    echo "    not applied: $line"
    missing=1
  fi
done < <(grep -E '^CONFIG_[A-Z0-9_]+=y$' "$ROOT/guest/kernel.config")
[ "$missing" = 0 ] || echo "    (continuing; check the list above)"

echo "==> building"
make -s -j"$(nproc)" vmlinux
strip -o "$OUT/vmlinux" vmlinux
ls -lh "$OUT/vmlinux"

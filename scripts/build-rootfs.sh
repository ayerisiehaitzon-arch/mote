#!/usr/bin/env bash
# Build the guest filesystem: Alpine minirootfs + packages + agent -> dist/rootfs.cpio
#
#   MOTE_PACKAGES="python3 nodejs git" ./scripts/build-rootfs.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${MOTE_OUT:-$ROOT/dist}"
WORK="${MOTE_WORK:-$HOME/.cache/mote-build}"
PACKAGES="${MOTE_PACKAGES-python3}"
MIRROR="${ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine}"
BASE="$MIRROR/latest-stable/releases/x86_64"

[ "$(id -u)" = 0 ] || { echo "run as root: installing packages needs chroot" >&2; exit 1; }
[ -x "$OUT/mote-agent" ] || { echo "build the binaries first: scripts/build-bin.sh" >&2; exit 1; }

mkdir -p "$WORK/download"
echo "==> fetching Alpine"
file="$(curl -fsSL "$BASE/latest-releases.yaml" | grep -o 'alpine-minirootfs-[0-9.]*-x86_64\.tar\.gz' | head -1)"
curl -fsSL "$BASE/$file" -o "$WORK/download/$file"
curl -fsSL "$BASE/$file.sha256" -o "$WORK/download/$file.sha256"
(cd "$WORK/download" && sha256sum -c "$file.sha256")

tree="$(mktemp -d "$WORK/rootfs.XXXXXX")"
trap 'rm -rf --one-file-system "$tree"' EXIT
chmod 755 "$tree"
tar -xzf "$WORK/download/$file" -C "$tree"

if [ -n "$PACKAGES" ]; then
  echo "==> installing: $PACKAGES"
  cat /etc/resolv.conf > "$tree/etc/resolv.conf"
  mknod -m 666 "$tree/dev/null" c 1 3 2>/dev/null || true
  # shellcheck disable=SC2086
  chroot "$tree" /sbin/apk add --no-cache -q $PACKAGES
  rm -f "$tree/etc/resolv.conf" "$tree/dev/null"
fi

echo 'sandbox:x:1000:1000:sandbox:/work:/bin/sh' >> "$tree/etc/passwd"
echo 'sandbox:x:1000:' >> "$tree/etc/group"
install -m 755 "$OUT/mote-agent" "$tree/init"

echo "==> packing"
(cd "$tree" && find . -print0 | LC_ALL=C sort -z | cpio --null -o -H newc --quiet -R 0:0) > "$OUT/rootfs.cpio"
ls -lh "$OUT/rootfs.cpio"

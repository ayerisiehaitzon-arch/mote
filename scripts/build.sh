#!/usr/bin/env bash
# Everything, start to finish: binaries, guest kernel, guest filesystem, snapshot.
set -euo pipefail
cd "$(dirname "$0")/.."

./scripts/build-bin.sh
./scripts/build-kernel.sh

# Installing packages into the guest filesystem needs root.
if [ "$(id -u)" = 0 ]; then
  ./scripts/build-rootfs.sh
else
  sudo --preserve-env=MOTE_OUT,MOTE_PACKAGES,ALPINE_MIRROR ./scripts/build-rootfs.sh
fi

./dist/mote snapshot --kernel dist/vmlinux --rootfs dist/rootfs.cpio
echo
echo "Done. Try:  ./dist/mote run -- python3 -c 'print(\"hello\")'"

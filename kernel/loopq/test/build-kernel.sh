#!/bin/bash
# Download Linux $V, check its SHA-256 against kernel.org's published
# list, and build a debug kernel for the QEMU tests:
#   KASAN           out-of-bounds and use-after-free on every access
#   PROVE_LOCKING   lockdep: lock-order cycles, locks in the wrong context
#   DEBUG_KMEMLEAK  memory never freed
#   DEBUG_ATOMIC_SLEEP  sleeping while holding a spinlock
#
#   build-kernel.sh /root/kernel        -> /root/kernel/linux-$V
set -euo pipefail
V=6.12
dir=${1:?usage: build-kernel.sh DIR}
mkdir -p "$dir" && cd "$dir"
if [ ! -f "linux-$V.tar.xz" ]; then
  curl -fsSLO "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$V.tar.xz"
fi
curl -fsSL https://cdn.kernel.org/pub/linux/kernel/v6.x/sha256sums.asc -o sha256sums.asc
want=$(grep " linux-$V.tar.xz\$" sha256sums.asc | awk '{print $1}')
got=$(sha256sum "linux-$V.tar.xz" | awk '{print $1}')
if [ -z "$want" ] || [ "$want" != "$got" ]; then
  echo "SHA-256 mismatch: want '$want' got '$got'" >&2
  exit 1
fi
[ -d "linux-$V" ] || tar xf "linux-$V.tar.xz"
cd "linux-$V"
[ -f .config ] || make -s x86_64_defconfig
# Applied every time (make is incremental): a tree built by an older
# version of this script picks up new options.
./scripts/config -e MODULES -e MODULE_UNLOAD -e DEVTMPFS -e DEVTMPFS_MOUNT \
  -e SERIAL_8250_CONSOLE -e DEBUG_FS -e MEMCG \
  -e KASAN -e KASAN_GENERIC -e DEBUG_KMEMLEAK -e PROVE_LOCKING \
  -e DEBUG_ATOMIC_SLEEP -e BUG_ON_DATA_CORRUPTION -d WERROR
make -s olddefconfig
# Full build: external modules need Module.symvers to resolve symbols.
make -s -j"$(nproc)"
echo "kernel ready: $PWD"

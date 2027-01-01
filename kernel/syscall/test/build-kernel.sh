#!/bin/bash
# Download Linux $V, check its SHA-256 against kernel.org's published list,
# apply kernel/syscall/*.patch, and build the same debug kernel as
# kernel/loopq/test/build-kernel.sh (KASAN, lockdep, kmemleak), plus Yama
# (ptrace_scope 1 tells READ from ATTACH) and a RAM disk (real block I/O
# for read_bytes and write_bytes).
#
#   build-kernel.sh /root/k2        -> /root/k2/linux-$V
#
# A tree built from another patch set is extracted again: the patches are
# applied once, to pristine sources.
set -euo pipefail
V=6.12
here=$(cd "$(dirname "$0")" && pwd)
patches=$(dirname "$here")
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
sum=$(cat "$patches"/*.patch | sha256sum | awk '{print $1}')
if [ ! -f "linux-$V/.patches" ] || [ "$(cat "linux-$V/.patches")" != "$sum" ]; then
  rm -rf "linux-$V"
  tar xf "linux-$V.tar.xz"
  for p in "$patches"/*.patch; do
    patch -s -p1 -d "linux-$V" < "$p"
  done
  echo "$sum" > "linux-$V/.patches"
fi
cd "linux-$V"
[ -f .config ] || make -s x86_64_defconfig
./scripts/config -e MODULES -e MODULE_UNLOAD -e DEVTMPFS -e DEVTMPFS_MOUNT \
  -e SERIAL_8250_CONSOLE -e DEBUG_FS -e MEMCG \
  -e TASKSTATS -e TASK_XACCT -e TASK_IO_ACCOUNTING \
  -e SECURITY_YAMA -e BLK_DEV_RAM \
  -e KASAN -e KASAN_GENERIC -e DEBUG_KMEMLEAK -e PROVE_LOCKING \
  -e DEBUG_ATOMIC_SLEEP -e BUG_ON_DATA_CORRUPTION -d WERROR
make -s olddefconfig
make -s -j"$(nproc)"
echo "kernel ready: $PWD"

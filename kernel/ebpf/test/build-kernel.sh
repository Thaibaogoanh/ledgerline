#!/bin/bash
# The kernel for the fsynclat tests: Linux $V with the task_io_stat patches
# of kernel/syscall/ (the tests check eBPF's counts against syscfs), built
# as kernel/syscall/test/build-kernel.sh builds it (KASAN, lockdep,
# kmemleak, a RAM disk), plus what eBPF tracing needs: the bpf(2) system
# call, the JIT (not forced on: the tests also run the interpreter), perf
# events and the per-system-call tracepoints.
#
#   build-kernel.sh /root/k3        -> /root/k3/linux-$V
set -euo pipefail
V=6.12
here=$(cd "$(dirname "$0")" && pwd)
patches=$(cd "$here/../../syscall" && pwd)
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
./scripts/config -e MODULES -e DEVTMPFS -e DEVTMPFS_MOUNT \
  -e SERIAL_8250_CONSOLE -e DEBUG_FS \
  -e TASKSTATS -e TASK_XACCT -e TASK_IO_ACCOUNTING -e BLK_DEV_RAM \
  -e BPF_SYSCALL -e BPF_JIT -d BPF_JIT_ALWAYS_ON -e BPF_UNPRIV_DEFAULT_OFF \
  -e PERF_EVENTS -e FTRACE -e FTRACE_SYSCALLS -e KPROBES -e KPROBE_EVENTS \
  -e BPF_EVENTS -e USERFAULTFD \
  -e KASAN -e KASAN_GENERIC -e DEBUG_KMEMLEAK -e PROVE_LOCKING \
  -e DEBUG_ATOMIC_SLEEP -e BUG_ON_DATA_CORRUPTION -d WERROR
make -s olddefconfig
# olddefconfig drops what a dependency rules out: check what we rely on.
for opt in BPF_SYSCALL BPF_JIT BPF_EVENTS FTRACE_SYSCALLS KASAN PROVE_LOCKING USERFAULTFD; do
  grep -q "^CONFIG_$opt=y" .config || { echo "CONFIG_$opt is not set" >&2; exit 1; }
done
make -s -j"$(nproc)"
echo "kernel ready: $PWD"

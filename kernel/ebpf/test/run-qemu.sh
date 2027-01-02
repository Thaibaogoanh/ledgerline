#!/bin/bash
# Build fsynclat and its tests against a kernel tree's UAPI headers, boot
# that kernel in QEMU, run the tests (with the BPF JIT, then with the
# interpreter) and the fsynclat tool itself.
#
#   KDIR=/root/k3/linux-6.12 kernel/ebpf/test/run-qemu.sh
#
# KDIR is built by build-kernel.sh. The eBPF programs are only ever loaded
# into that kernel, inside the guest, never into the build machine's.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
src=$(dirname "$here")
KDIR=${KDIR:?set KDIR to a kernel tree built by build-kernel.sh}
work=${WORK:-$(mktemp -d)}

make -s -C "$KDIR" headers_install INSTALL_HDR_PATH="$work/hdr"
cflags=(-O2 -g -Wall -Wextra -Werror -static -pthread -I"$work/hdr/include")
gcc "${cflags[@]}" -o "$work/fsynclat" "$src/main.c" "$src/fsynclat.c"
gcc "${cflags[@]}" -o "$work/fsynclat_test" "$here/fsynclat_test.c" "$src/fsynclat.c"

rm -rf "$work/root" && mkdir -p "$work/root"/{bin,proc,sys,dev,tmp,mnt}
cp "$(command -v busybox)" "$work/root/bin/busybox"
for app in sh mount mkdir cat printf grep dmesg sleep tail head poweroff echo \
  timeout mke2fs umount dd sync wc seq kill; do
  ln -s busybox "$work/root/bin/$app"
done
cp "$work/fsynclat" "$work/fsynclat_test" "$work/root/"
cp "$here/init.sh" "$work/root/init"
chmod +x "$work/root/init"
(cd "$work/root" && find . | cpio -o -H newc --quiet | gzip) > "$work/initramfs.gz"

accel=()
if [ -w /dev/kvm ]; then accel=(-enable-kvm -cpu host); fi
log="$work/console.log"
timeout 900 qemu-system-x86_64 "${accel[@]}" -m 1024 -smp 4 -nographic -no-reboot \
  -kernel "$KDIR/arch/x86/boot/bzImage" -initrd "$work/initramfs.gz" \
  -append "console=ttyS0 panic=-1 oops=panic kmemleak=on quiet" | tee "$log"

grep -q '^RESULT: PASS' "$log"

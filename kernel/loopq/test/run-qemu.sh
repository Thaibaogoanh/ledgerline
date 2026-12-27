#!/bin/bash
# Build loopq.ko and the tests, boot a debug kernel in QEMU, run them.
#
#   KDIR=/root/kernel/linux-6.12 kernel/loopq/test/run-qemu.sh
#
# KDIR is a built kernel tree (bzImage + Module.symvers) configured with
# KASAN, lockdep and kmemleak; see build-kernel.sh. The module is never
# loaded into the machine's own kernel: a bug there would take the
# machine down, inside QEMU only the guest.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
src=$(dirname "$here")
KDIR=${KDIR:?set KDIR to a built kernel tree}
work=${WORK:-$(mktemp -d)}

make -s -C "$src" KDIR="$KDIR"
gcc -O2 -Wall -Wextra -Werror -static -o "$work/loopq_test" "$here/loopq_test.c"

rm -rf "$work/root" && mkdir -p "$work/root"/{bin,proc,sys,dev}
cp "$(command -v busybox)" "$work/root/bin/busybox"
for app in sh mount mkdir insmod rmmod cat printf grep dmesg sleep tail head poweroff echo dd timeout; do
  ln -s busybox "$work/root/bin/$app"
done
cp "$src/loopq.ko" "$work/loopq_test" "$work/root/"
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

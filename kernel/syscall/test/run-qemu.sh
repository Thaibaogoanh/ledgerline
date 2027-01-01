#!/bin/bash
# Build the task_io_stat tests against a patched kernel's UAPI headers,
# boot that kernel in QEMU, run them.
#
#   KDIR=/root/k2/linux-6.12 kernel/syscall/test/run-qemu.sh
#
# KDIR is a kernel tree with kernel/syscall/*.patch applied and built with
# KASAN, lockdep and kmemleak; see build-kernel.sh. The patched kernel only
# ever runs inside the QEMU guest.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
KDIR=${KDIR:?set KDIR to a patched, built kernel tree}
work=${WORK:-$(mktemp -d)}

# The installed UAPI headers: <linux/task_io_stat.h> and __NR_task_io_stat
# as user space sees them. headers_install also checks the new header.
make -s -C "$KDIR" headers_install INSTALL_HDR_PATH="$work/hdr"
gcc -O2 -Wall -Wextra -Werror -static -pthread -I"$work/hdr/include" \
  -o "$work/task_io_stat_test" "$here/task_io_stat_test.c"

rm -rf "$work/root" && mkdir -p "$work/root"/{bin,proc,sys,dev,tmp,mnt}
cp "$(command -v busybox)" "$work/root/bin/busybox"
for app in sh mount mkdir cat printf grep dmesg sleep tail head poweroff echo timeout mke2fs umount; do
  ln -s busybox "$work/root/bin/$app"
done
cp "$work/task_io_stat_test" "$work/root/"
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

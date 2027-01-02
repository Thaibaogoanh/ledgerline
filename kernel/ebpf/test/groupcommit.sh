#!/bin/bash
# Measure loopdb's group commit with fsynclat, in the QEMU guest of
# run-qemu.sh: loopdb-bench with 1, 8 and 64 committing threads, each run
# traced by fsynclat, on two file systems:
#   - ext4 on a virtio disk with cache=none: the guest's flushes reach the
#     host's disk (a file on the build machine's file system);
#   - ext2 on a 512 MiB RAM disk (the default 4 MiB is too small): fsync
#     costs only CPU.
#
#   KDIR=/root/k3/linux-6.12 LOOPDB=path/to/loopdb kernel/ebpf/test/groupcommit.sh
#
# Prints one block per run; see docs/kernel/03-ebpf-fsync-latency.md §10.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
src=$(dirname "$here")
KDIR=${KDIR:?set KDIR to a kernel tree built by build-kernel.sh}
LOOPDB=${LOOPDB:?set LOOPDB to the loopdb directory}
work=${WORK:-$(mktemp -d)}
SECONDS_PER_RUN=${SECONDS_PER_RUN:-5}
REPEAT=${REPEAT:-3}
# Which file systems, thread counts and commit_delay values (microseconds).
FSES=${FSES:-virtio ram}
THREADS=${THREADS:-1 8 64}
DELAYS=${DELAYS:-0}
SIBLINGS=${SIBLINGS:-5}
# engine: loopdb-bench in one process; server: loopdb-server + loopdb-pgbench;
# pwrite: test/pwbench.c alone (append/overwrite/memcpy x the SYNC modes).
BENCH=${BENCH:-engine}
# With BENCH=server: engine is loopdb-bench, the rest are loopdb-pgbench --mode.
MODES=${MODES:-engine autocommit batch txn}
# Rows of the accounts table for the update modes.
ACCOUNTS=${ACCOUNTS:-20000}
# 1: fsynclat -w, pwrite64 latency too (docs/kernel/03 §15).
PWRITE=${PWRITE:-0}
# With BENCH=pwrite: pwbench's modes, SYNC values, record sizes, and the
# pause of SYNC 3/4 (test/pwbench.c, docs/kernel/03 §15.6).
PW_MODES=${PW_MODES:-append overwrite}
PW_SYNCS=${PW_SYNCS:-0 1 2}
PW_RECORDS=${PW_RECORDS:-8216}
PW_PAUSE_US=${PW_PAUSE_US:-2000}
# Extra kernel command line, e.g. idle=poll.
APPEND=${APPEND:-}
# Mount options of the ext4 disk, e.g. lazytime.
VIRTIO_OPTS=${VIRTIO_OPTS:-}

make -s -C "$KDIR" headers_install INSTALL_HDR_PATH="$work/hdr"
gcc -O2 -Wall -Wextra -Werror -static -pthread -I"$work/hdr/include" \
  -o "$work/fsynclat" "$src/main.c" "$src/fsynclat.c"
gcc -O2 -Wall -Wextra -Werror -static -pthread -o "$work/pwbench" "$here/pwbench.c"
# The guest has no libc: link the benchmark statically.
(cd "$LOOPDB" && RUSTFLAGS="-C target-feature=+crt-static" CARGO_TARGET_DIR="$work/target" \
  cargo build --release -q --bin loopdb-bench --bin loopdb-server \
    --bin loopdb-pgbench --target x86_64-unknown-linux-gnu)

rm -rf "$work/root" && mkdir -p "$work/root"/{bin,proc,sys,dev,tmp,mnt}
cp "$(command -v busybox)" "$work/root/bin/busybox"
for app in sh mount mkdir cat printf grep dmesg sleep tail head poweroff echo \
  timeout mke2fs umount seq kill rm ifconfig wc; do
  ln -s busybox "$work/root/bin/$app"
done
rel="$work/target/x86_64-unknown-linux-gnu/release"
cp "$work/fsynclat" "$work/pwbench" "$rel/loopdb-bench" "$rel/loopdb-server" "$rel/loopdb-pgbench" "$work/root/"
cp "$here/groupcommit-init.sh" "$work/root/init"
chmod +x "$work/root/init"
printf 'SECONDS_PER_RUN=%s\nREPEAT=%s\nFSES="%s"\nTHREADS="%s"\nDELAYS="%s"\nSIBLINGS=%s\nBENCH=%s\nMODES="%s"\nACCOUNTS=%s\nPWRITE=%s\n' \
  "$SECONDS_PER_RUN" "$REPEAT" "$FSES" "$THREADS" "$DELAYS" "$SIBLINGS" "$BENCH" "$MODES" "$ACCOUNTS" "$PWRITE" \
  > "$work/root/params"
printf 'PW_MODES="%s"\nPW_SYNCS="%s"\nPW_RECORDS="%s"\nPW_PAUSE_US=%s\nVIRTIO_OPTS="%s"\n' \
  "$PW_MODES" "$PW_SYNCS" "$PW_RECORDS" "$PW_PAUSE_US" "$VIRTIO_OPTS" >> "$work/root/params"
(cd "$work/root" && find . | cpio -o -H newc --quiet | gzip) > "$work/initramfs.gz"

# ext4 made on the host (busybox has no journal support); cache=none opens
# the image with O_DIRECT, and the guest's flushes become fdatasync on it.
rm -f "$work/disk.img"
truncate -s 2G "$work/disk.img"
mkfs.ext4 -q -F "$work/disk.img"

accel=()
if [ -w /dev/kvm ]; then accel=(-enable-kvm -cpu host); fi
timeout 3600 qemu-system-x86_64 "${accel[@]}" -m 2048 -smp 4 -nographic -no-reboot \
  -kernel "$KDIR/arch/x86/boot/bzImage" -initrd "$work/initramfs.gz" \
  -drive file="$work/disk.img",if=virtio,format=raw,cache=none \
  -append "console=ttyS0 panic=-1 oops=panic quiet ramdisk_size=524288 $APPEND" | tee "$work/console.log"
grep -q '^GROUPCOMMIT DONE' "$work/console.log"

#!/bin/sh
# /init of the QEMU guest: run the task_io_stat tests, check the kernel
# log, print one RESULT line, power off. Runs as PID 1 under busybox.
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
mount -t debugfs debugfs /sys/kernel/debug
mount -t tmpfs tmp /tmp
# A block device for read_bytes and write_bytes: tmpfs does no block I/O.
# noatime: reading must not dirty the inode.
mke2fs -q /dev/ram0 && mount -t ext2 -o noatime /dev/ram0 /mnt
# Boot messages are not ours to judge (see kernel/loopq/test/init.sh).
dmesg -c > /dev/null

fail=0
step() { echo "== $*"; }
bad() { echo "FAIL: $*"; fail=1; }

step "tests"
if ! timeout 300 /task_io_stat_test; then
  dmesg | tail -n 80
  bad "task_io_stat_test"
fi

step "kmemleak"
# kmemleak reports objects unreferenced for at least 5 seconds.
sleep 6
echo scan > /sys/kernel/debug/kmemleak
sleep 1
echo scan > /sys/kernel/debug/kmemleak
cat /sys/kernel/debug/kmemleak > /leaks
leaks=$(grep -c 'unreferenced object' /leaks)
if [ "$leaks" != 0 ]; then
  head -n 40 /leaks
  bad "kmemleak reported $leaks leaked objects"
fi

step "kernel log"
# KASAN (memory errors), lockdep (lock order, RCU misuse), any WARN/BUG.
if dmesg | grep -E 'BUG:|KASAN|WARNING:|possible circular locking|inconsistent lock state|suspicious RCU usage|sleeping function called|Call Trace' >/dev/null; then
  dmesg | tail -n 80
  bad "kernel log has errors"
fi

if [ $fail = 0 ]; then echo "RESULT: PASS"; else echo "RESULT: FAIL"; fi
poweroff -f

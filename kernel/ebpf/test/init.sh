#!/bin/sh
# /init of the QEMU guest: run the fsynclat tests with the BPF JIT and with
# the interpreter, run the tool on a real workload, check the kernel log,
# print one RESULT line, power off. Runs as PID 1 under busybox.
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
mount -t debugfs debugfs /sys/kernel/debug
mount -t tracefs tracefs /sys/kernel/tracing
mount -t tmpfs tmp /tmp
# fsync on tmpfs does nothing: a block device makes it real work.
mke2fs -q /dev/ram0 && mount -t ext2 -o noatime /dev/ram0 /mnt
# Boot messages are not ours to judge (see kernel/loopq/test/init.sh).
dmesg -c > /dev/null

fail=0
step() { echo "== $*"; }
bad() { echo "FAIL: $*"; fail=1; }

for jit in 1 0; do
  step "tests, bpf_jit_enable=$jit"
  echo $jit > /proc/sys/net/core/bpf_jit_enable
  if ! timeout 300 /fsynclat_test; then
    dmesg | tail -n 80
    bad "fsynclat_test, bpf_jit_enable=$jit"
  fi
done
echo 1 > /proc/sys/net/core/bpf_jit_enable

step "fsynclat on dd conv=fsync"
# -m 0: every call is printed, with its command name.
/fsynclat -m 0 > /tmp/out 2> /tmp/err &
tracer=$!
# Start the workload once the programs are attached, not after a guess.
for i in $(seq 100); do grep -q '^Tracing' /tmp/err && break; sleep 0.1; done
for i in 1 2 3 4 5; do
  dd if=/dev/zero of=/mnt/dd bs=4k count=16 conv=fsync 2> /dev/null
done
kill -INT $tracer
wait $tracer
cat /tmp/out
grep -q '^fsync: 5 calls' /tmp/out || bad "fsynclat did not count 5 fsync calls"
[ "$(grep -c '^dd ' /tmp/out)" = 5 ] || bad "fsynclat did not print 5 dd events"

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

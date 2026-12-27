#!/bin/sh
# /init of the QEMU guest: load loopq, run the tests, check the kernel log,
# print one RESULT line, power off. Runs as PID 1 under busybox.
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
mount -t debugfs debugfs /sys/kernel/debug
# Boot messages are not ours to judge: on some CPUs the kernel logs
# "RETBleed: WARNING: ..." at boot. Start the checked log empty.
dmesg -c > /dev/null

fail=0
step() { echo "== $*"; }
bad() { echo "FAIL: $*"; fail=1; }

step "insmod with a bad parameter is refused"
insmod /loopq.ko capacity=0 2>/dev/null && bad "capacity=0 loaded"
[ -e /dev/loopq ] && bad "/dev/loopq exists after a failed load"

step "insmod capacity=8"
insmod /loopq.ko capacity=8 || bad "insmod"
[ -c /dev/loopq ] || bad "/dev/loopq missing"
[ "$(cat /sys/module/loopq/parameters/capacity)" = 8 ] || bad "parameter"

step "tests"
# A lost wake-up would hang forever: give up after two minutes.
if ! timeout 120 /loopq_test; then
  # Children of a hung test may still sit in the module's wait queues and
  # hold it open, so the steps below could block until the QEMU timeout.
  dmesg | tail -n 80
  echo "FAIL: loopq_test"
  echo "RESULT: FAIL"
  poweroff -f
fi

step "rmmod while a file is open is refused"
exec 3<>/dev/loopq
rmmod loopq 2>/dev/null && bad "rmmod succeeded with an open file"
exec 3<&-

step "unload with messages still queued frees them"
printf 'left behind' > /dev/loopq
printf 'and me' > /dev/loopq
rmmod loopq || bad "rmmod"
[ -e /dev/loopq ] && bad "/dev/loopq still there"

step "queued messages are charged to the writer's memory cgroup"
# 4096 messages of 4000 bytes: about 16 MiB of kmalloc-4k objects. With
# __GFP_ACCOUNT they count in the writer's memory.current; without it the
# kernel pays and no container limit applies. The signal must dwarf the
# noise: starting dd and the per-CPU charge batches (64 pages each) add
# about a megabyte on their own, so a 64-message test passes either way.
mkdir -p /sys/fs/cgroup
mount -t cgroup2 none /sys/fs/cgroup
echo +memory > /sys/fs/cgroup/cgroup.subtree_control
mkdir /sys/fs/cgroup/writer
insmod /loopq.ko capacity=4096 || bad "insmod capacity=4096"
sh -c '
  [ -f /sys/fs/cgroup/writer/memory.current ] || { echo "no memory controller (CONFIG_MEMCG)"; exit 3; }
  echo $$ > /sys/fs/cgroup/writer/cgroup.procs
  before=$(cat /sys/fs/cgroup/writer/memory.current)
  # One process, 4096 write() calls of 4000 bytes: 4096 messages.
  dd if=/dev/zero of=/dev/loopq bs=4000 count=4096 2>/dev/null || exit 2
  after=$(cat /sys/fs/cgroup/writer/memory.current)
  echo "memory.current grew by $((after - before)) bytes"
  [ $((after - before)) -ge 12000000 ]
' || bad "queue memory not charged to the writer"
rmmod loopq || bad "rmmod after memcg"

step "load and unload 50 times"
i=0
while [ $i -lt 50 ]; do
  insmod /loopq.ko || bad "insmod $i"
  printf 'x' > /dev/loopq
  rmmod loopq || bad "rmmod $i"
  i=$((i + 1))
done

step "kmemleak"
# kmemleak reports objects unreferenced for at least 5 seconds.
sleep 6
echo scan > /sys/kernel/debug/kmemleak
sleep 1
echo scan > /sys/kernel/debug/kmemleak
cat /sys/kernel/debug/kmemleak > /leaks
# A leak in the message path leaves one object per message; printing tens of
# thousands of reports over the serial console takes many minutes.
leaks=$(grep -c 'unreferenced object' /leaks)
if [ "$leaks" != 0 ]; then
  head -n 40 /leaks
  bad "kmemleak reported $leaks leaked objects"
fi

step "kernel log"
# KASAN (memory errors), lockdep (lock order, sleeping in atomic context),
# and any WARN/BUG.
if dmesg | grep -E 'BUG:|KASAN|WARNING:|possible circular locking|inconsistent lock state|sleeping function called|Call Trace' >/dev/null; then
  dmesg | tail -n 80
  bad "kernel log has errors"
fi

if [ $fail = 0 ]; then echo "RESULT: PASS"; else echo "RESULT: FAIL"; fi
poweroff -f

#!/bin/sh
# /init of the group commit guest (groupcommit.sh): for each file system and
# thread count, run loopdb-bench under fsynclat and print both outputs.
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
mount -t tracefs tracefs /sys/kernel/tracing
mount -t tmpfs tmp /tmp
. /params
mkdir -p /mnt/virtio /mnt/ram
mount -t ext4 /dev/vda /mnt/virtio
mke2fs -q /dev/ram0 && mount -t ext2 -o noatime /dev/ram0 /mnt/ram

for fs in virtio ram; do
  for threads in 1 8 64; do
    for rep in $(seq "$REPEAT"); do
      echo "### fs=$fs threads=$threads rep=$rep"
      rm -rf "/mnt/$fs/bench" && mkdir -p "/mnt/$fs/bench"
      /fsynclat > /tmp/lat 2> /tmp/err &
      tracer=$!
      for i in $(seq 100); do grep -q '^Tracing' /tmp/err && break; sleep 0.1; done
      /loopdb-bench "/mnt/$fs/bench" "$SECONDS_PER_RUN" "$threads"
      kill -INT $tracer
      wait $tracer
      cat /tmp/lat
    done
  done
done
echo "GROUPCOMMIT DONE"
poweroff -f

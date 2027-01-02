#!/bin/sh
# /init of the group commit guest (groupcommit.sh): for each file system,
# commit_delay and thread count, run loopdb-bench under fsynclat and print
# both outputs. With BENCH=server: a fresh loopdb-server per run, driven by
# loopdb-pgbench over the loopback interface (MODE-opt: with
# --optimistic-txn); mode "engine" runs
# loopdb-bench in the same loop, for a baseline under the same host drift.
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
mount -t tracefs tracefs /sys/kernel/tracing
mount -t tmpfs tmp /tmp
. /params
mkdir -p /mnt/virtio /mnt/ram
mount -t ext4 ${VIRTIO_OPTS:+-o "$VIRTIO_OPTS"} /dev/vda /mnt/virtio
echo "### mount: $(grep /mnt/virtio /proc/mounts)"
mke2fs -q /dev/ram0 && mount -t ext2 -o noatime /dev/ram0 /mnt/ram
ifconfig lo 127.0.0.1 up

# One traced run: start fsynclat, wait until it is attached, run "$@",
# stop it and print what it saw.
traced() {
  wflag=""
  [ "$PWRITE" = 1 ] && wflag=-w
  /fsynclat $wflag > /tmp/lat 2> /tmp/err &
  tracer=$!
  for i in $(seq 100); do grep -q '^Tracing' /tmp/err && break; sleep 0.1; done
  "$@"
  kill -INT $tracer
  wait $tracer
  cat /tmp/lat
}

if [ "$BENCH" = pwrite ]; then
  for rep in $(seq "$REPEAT"); do
    for fs in $FSES; do
      for mode in $PW_MODES; do
        for sync in $PW_SYNCS; do
          for record in $PW_RECORDS; do
            echo "### fs=$fs pwbench=$mode sync=$sync record=$record rep=$rep"
            rm -rf "/mnt/$fs/bench" && mkdir -p "/mnt/$fs/bench"
            traced /pwbench "$mode" "$sync" "/mnt/$fs/bench" "$SECONDS_PER_RUN" \
              "$record" "$PW_PAUSE_US"
          done
        done
      done
    done
  done
  echo "GROUPCOMMIT DONE"
  poweroff -f
fi

if [ "$BENCH" = server ]; then
  for rep in $(seq "$REPEAT"); do
    for fs in $FSES; do
      for mode in $MODES; do
        for threads in $THREADS; do
          for delay in $DELAYS; do
            echo "### fs=$fs mode=$mode delay=$delay threads=$threads rep=$rep"
            rm -rf "/mnt/$fs/bench" && mkdir -p "/mnt/$fs/bench"
            if [ "$mode" = engine ]; then
              traced /loopdb-bench --commit-delay-us "$delay" --commit-siblings "$SIBLINGS" \
                "/mnt/$fs/bench" "$SECONDS_PER_RUN" "$threads"
              continue
            fi
            # MODE-opt: the same client, against a server with
            # --optimistic-txn (MODE-optr: and --optimistic-replay-only).
            flags=""
            case $mode in
              *-opt) flags=--optimistic-txn ;;
              # -optr: replay every overtaken commit, no page check.
              *-optr) flags="--optimistic-txn --optimistic-replay-only" ;;
            esac
            acct=""
            case $mode in update*) acct="--accounts $ACCOUNTS" ;; esac
            /loopdb-server --data "/mnt/$fs/bench/db" --listen 127.0.0.1:5433 \
              --max-connections 128 --commit-delay-us "$delay" \
              --commit-siblings "$SIBLINGS" $flags > /tmp/server.log 2>&1 &
            server=$!
            /loopdb-pgbench --setup $acct > /dev/null || cat /tmp/server.log
            traced /loopdb-pgbench $acct --mode "${mode%-opt*}" "$SECONDS_PER_RUN" "$threads"
            # A WAL that no checkpoint could reset keeps growing.
            echo "wal bytes: $(wc -c < "/mnt/$fs/bench/db-wal")"
            kill $server
            wait $server
          done
        done
      done
    done
  done
  echo "GROUPCOMMIT DONE"
  poweroff -f
fi

# Repetitions outermost, so that every setting sees the same drift of the
# host's disk (its flushes got faster by half within one run).
for rep in $(seq "$REPEAT"); do
  for fs in $FSES; do
    for threads in $THREADS; do
      for delay in $DELAYS; do
        echo "### fs=$fs delay=$delay threads=$threads rep=$rep"
        rm -rf "/mnt/$fs/bench" && mkdir -p "/mnt/$fs/bench"
        traced /loopdb-bench --commit-delay-us "$delay" --commit-siblings "$SIBLINGS" \
          "/mnt/$fs/bench" "$SECONDS_PER_RUN" "$threads"
      done
    done
  done
done
echo "GROUPCOMMIT DONE"
poweroff -f

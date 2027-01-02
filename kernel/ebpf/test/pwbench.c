// SPDX-License-Identifier: GPL-2.0
/*
 * pwbench MODE SYNC DIR SECONDS
 *
 * pwrite64() latency in the pattern of loopdb's WAL: 8216-byte records
 * (one frame: 24-byte header + 8 KiB page) written one after another, so
 * a record is never aligned to a page. Measured in user space, to compare
 * with what fsynclat -w sees in the kernel (docs/kernel/03 §15).
 *
 *   MODE append:    the file grows; back to empty every 64 MiB (ftruncate),
 *                   like a WAL reset: every record needs new blocks.
 *   MODE overwrite: the same 64 MiB, written once and fdatasync'ed first,
 *                   then overwritten in a loop: no block is allocated.
 *   SYNC 1:         a second thread fdatasyncs the file in a loop, on its
 *                   own file descriptor (loopdb: Inner::wal_sync), as the
 *                   group commit leader does; SYNC 0: no sync at all;
 *   SYNC 2:         fdatasync after every record, in the same thread, as a
 *                   lone committer does (not counted in the latency).
 *
 * Prints "pwbench mode=.. sync=..: N writes, mean .. us, p50 .. p99 .. max
 * .. us, M syncs".
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define RECORD 8216
#define SPAN (64L << 20)
#define MAX_SAMPLES (4 << 20)

static int stop;
static long syncs;

static uint64_t now_ns(void)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}

static void *sync_loop(void *arg)
{
	int fd = *(int *)arg;

	while (!__atomic_load_n(&stop, __ATOMIC_RELAXED)) {
		if (fdatasync(fd) < 0) {
			perror("fdatasync");
			exit(1);
		}
		syncs++;
	}
	return NULL;
}

static int cmp(const void *a, const void *b)
{
	uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;

	return x < y ? -1 : x > y;
}

int main(int argc, char **argv)
{
	static char buf[RECORD];
	uint64_t *lat, end, sum = 0;
	long n = 0, off = 0;
	int fd, sfd, overwrite, sync;
	char path[4096];
	pthread_t t;

	if (argc != 5 || (strcmp(argv[1], "append") && strcmp(argv[1], "overwrite"))) {
		fprintf(stderr, "usage: %s append|overwrite 0|1|2 DIR SECONDS\n", argv[0]);
		return 2;
	}
	overwrite = !strcmp(argv[1], "overwrite");
	sync = atoi(argv[2]);
	snprintf(path, sizeof(path), "%s/pwbench", argv[3]);
	fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
	sfd = open(path, O_RDWR);
	lat = malloc(MAX_SAMPLES * sizeof(*lat));
	if (fd < 0 || sfd < 0 || !lat) {
		perror(path);
		return 1;
	}
	memset(buf, 'w', sizeof(buf));
	if (overwrite) {
		for (off = 0; off < SPAN; off += RECORD)
			if (pwrite(fd, buf, RECORD, off) != RECORD) {
				perror("prefill");
				return 1;
			}
		if (fdatasync(fd) < 0) {
			perror("fdatasync");
			return 1;
		}
		off = 0;
	}
	if (sync == 1)
		pthread_create(&t, NULL, sync_loop, &sfd);
	end = now_ns() + strtoull(argv[4], NULL, 10) * 1000000000ULL;
	while (n < MAX_SAMPLES) {
		uint64_t t0 = now_ns(), d;

		if (t0 >= end)
			break;
		if (off + RECORD > SPAN) {
			/* A WAL reset: append mode gives the blocks back. */
			if (!overwrite && ftruncate(fd, 0) < 0) {
				perror("ftruncate");
				return 1;
			}
			off = 0;
			t0 = now_ns();
		}
		if (pwrite(fd, buf, RECORD, off) != RECORD) {
			perror("pwrite");
			return 1;
		}
		d = now_ns() - t0;
		lat[n++] = d;
		sum += d;
		off += RECORD;
		if (sync == 2) {
			if (fdatasync(sfd) < 0) {
				perror("fdatasync");
				return 1;
			}
			syncs++;
		}
	}
	__atomic_store_n(&stop, 1, __ATOMIC_RELAXED);
	if (sync == 1)
		pthread_join(t, NULL);
	qsort(lat, n, sizeof(*lat), cmp);
	printf("pwbench mode=%s sync=%d: %ld writes, mean %.1f us, ", argv[1], sync, n,
	       n ? sum / 1000.0 / n : 0.0);
	printf("p50 %.1f p99 %.1f max %.1f us, %ld syncs\n", n ? lat[n / 2] / 1000.0 : 0.0,
	       n ? lat[n * 99 / 100] / 1000.0 : 0.0, n ? lat[n - 1] / 1000.0 : 0.0, syncs);
	return 0;
}

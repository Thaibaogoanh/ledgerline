// SPDX-License-Identifier: GPL-2.0
/*
 * pwbench MODE SYNC DIR SECONDS [RECORD [PAUSE_US]]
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
 *   MODE memcpy:    no system call: the records are copied into a 64 MiB
 *                   buffer in memory, at the same offsets, as a control
 *                   for what the kernel adds (docs/kernel/03 §15.6).
 *   SYNC 1:         a second thread fdatasyncs the file in a loop, on its
 *                   own file descriptor (loopdb: Inner::wal_sync), as the
 *                   group commit leader does; SYNC 0: no sync at all;
 *   SYNC 2:         fdatasync after every record, in the same thread, as a
 *                   lone committer does (not counted in the latency).
 *   SYNC 3, 4:      controls for 2 (docs/kernel/03 §15.6): after every
 *                   record, sleep (3) or spin (4) for PAUSE_US (default
 *                   2000), without syncing.
 *
 * RECORD (default 8216) is the record size; 8192 aligns every record to
 * a page, so that no record shares a page with the one before it.
 *
 * Prints "pwbench mode=.. sync=..: N writes, mean .. us, p50 .. p99 .. max
 * .. us, M syncs" (and the mean fdatasync with SYNC 2).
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

#define MAX_RECORD (1024 * 1024)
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

static void pause_for(int sync, uint64_t us)
{
	struct timespec t = { .tv_sec = us / 1000000, .tv_nsec = us % 1000000 * 1000 };
	uint64_t end = now_ns() + us * 1000;

	if (sync == 3) {
		nanosleep(&t, NULL);
		return;
	}
	while (now_ns() < end)
		;
}

static int cmp(const void *a, const void *b)
{
	uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;

	return x < y ? -1 : x > y;
}

int main(int argc, char **argv)
{
	static char buf[MAX_RECORD];
	uint64_t *lat, end, sum = 0, sync_sum = 0, pause_us = 2000;
	long n = 0, off = 0, record = 8216;
	int fd, sfd, overwrite, copy, sync;
	char *mem = NULL;
	char path[4096];
	pthread_t t;

	if (argc < 5 || argc > 7 || (strcmp(argv[1], "append") &&
				     strcmp(argv[1], "overwrite") && strcmp(argv[1], "memcpy"))) {
		fprintf(stderr,
			"usage: %s append|overwrite|memcpy 0-4 DIR SECONDS [RECORD [PAUSE_US]]\n",
			argv[0]);
		return 2;
	}
	if (argc > 5)
		record = atol(argv[5]);
	if (argc > 6)
		pause_us = strtoull(argv[6], NULL, 10);
	if (record < 1 || record > MAX_RECORD) {
		fprintf(stderr, "RECORD must be 1..%d\n", MAX_RECORD);
		return 2;
	}
	copy = !strcmp(argv[1], "memcpy");
	overwrite = copy || !strcmp(argv[1], "overwrite");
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
	if (copy) {
		mem = malloc(SPAN);
		if (!mem) {
			perror("malloc");
			return 1;
		}
		memset(mem, 0, SPAN);
	} else if (overwrite) {
		for (off = 0; off < SPAN; off += record)
			if (pwrite(fd, buf, record, off) != record) {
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
		if (off + record > SPAN) {
			/* A WAL reset: append mode gives the blocks back. */
			if (!overwrite && ftruncate(fd, 0) < 0) {
				perror("ftruncate");
				return 1;
			}
			off = 0;
			t0 = now_ns();
		}
		if (copy) {
			memcpy(mem + off, buf, record);
			/* Keep the copy: the compiler may not drop it. */
			__asm__ volatile("" : : "r"(mem) : "memory");
		} else if (pwrite(fd, buf, record, off) != record) {
			perror("pwrite");
			return 1;
		}
		d = now_ns() - t0;
		lat[n++] = d;
		sum += d;
		off += record;
		if (sync == 2) {
			t0 = now_ns();
			if (fdatasync(sfd) < 0) {
				perror("fdatasync");
				return 1;
			}
			sync_sum += now_ns() - t0;
			syncs++;
		} else if (sync >= 3) {
			pause_for(sync, pause_us);
		}
	}
	__atomic_store_n(&stop, 1, __ATOMIC_RELAXED);
	if (sync == 1)
		pthread_join(t, NULL);
	qsort(lat, n, sizeof(*lat), cmp);
	printf("pwbench mode=%s sync=%d record=%ld: %ld writes, mean %.1f us, ", argv[1], sync,
	       record, n, n ? sum / 1000.0 / n : 0.0);
	printf("p50 %.1f p99 %.1f max %.1f us, %ld syncs", n ? lat[n / 2] / 1000.0 : 0.0,
	       n ? lat[n * 99 / 100] / 1000.0 : 0.0, n ? lat[n - 1] / 1000.0 : 0.0, syncs);
	if (sync == 2 && syncs)
		printf(", mean fdatasync %.1f us", sync_sum / 1000.0 / syncs);
	printf("\n");
	return 0;
}

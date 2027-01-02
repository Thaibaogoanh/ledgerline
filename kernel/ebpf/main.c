// SPDX-License-Identifier: GPL-2.0
/*
 * fsynclat [-w] [-p PID] [-m MIN_US] [-d SECONDS]
 *
 * Trace fsync() and fdatasync() for SECONDS (default: until Ctrl-C), print
 * each call slower than MIN_US microseconds as it ends, then a latency
 * histogram per call. -p: only process PID. -w: pwrite64() too, in two
 * histograms: while no fsync/fdatasync ran, and while one did. Needs
 * CAP_BPF and CAP_PERFMON (or root).
 */
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include "fsynclat.h"

/* Set by the signal handler: a lock-free int, so async-signal-safe. */
static int stop;

static void on_signal(int sig)
{
	(void)sig;
	__atomic_store_n(&stop, 1, __ATOMIC_RELAXED);
}

static const char *const op_name[FL_OPS] = {
	"fsync", "fdatasync", "pwrite", "pwrite_during_sync",
};

static void print_event(const struct fl_event *e, void *arg)
{
	(void)arg;
	printf("%-16.16s %7u %7u %4u %-9s %10.1f %5lld\n", e->comm,
	       (unsigned int)(e->pid_tgid >> 32), (unsigned int)e->pid_tgid,
	       e->fd, e->op < FL_OPS ? op_name[e->op] : "?", e->lat_ns / 1000.0,
	       (long long)e->ret);
}

static void print_hist(const char *name, const uint64_t *h, uint64_t calls, uint64_t ns)
{
	uint64_t max = 0;
	int b, first = -1, last = -1;

	printf("\n%s: %llu calls, mean %.1f us\n", name, (unsigned long long)calls,
	       calls ? ns / 1000.0 / calls : 0.0);
	for (b = 0; b < FL_BUCKETS; b++) {
		if (!h[b])
			continue;
		if (first < 0)
			first = b;
		last = b;
		if (h[b] > max)
			max = h[b];
	}
	if (first < 0)
		return;
	printf("%22s : %-8s distribution\n", "ns", "count");
	for (b = first; b <= last; b++) {
		unsigned long long lo = b ? 1ULL << b : 0, hi = (1ULL << (b + 1)) - 1;
		int bar = (int)(h[b] * 40 / max);

		printf("%10llu -> %-10llu: %-8llu |%-40.*s|\n", lo, hi,
		       (unsigned long long)h[b], bar,
		       "****************************************");
	}
}

int main(int argc, char **argv)
{
	struct fl_config cfg = { .min_ns = UINT64_MAX };
	struct fl_stats st;
	struct timespec end;
	long seconds = 0;
	struct fl *fl;
	int c, op;

	while ((c = getopt(argc, argv, "wp:m:d:h")) != -1) {
		switch (c) {
		case 'w':
			cfg.pwrite = 1;
			break;
		case 'p':
			cfg.tgid = strtoul(optarg, NULL, 10);
			break;
		case 'm':
			cfg.min_ns = strtoull(optarg, NULL, 10) * 1000;
			break;
		case 'd':
			seconds = strtol(optarg, NULL, 10);
			break;
		default:
			fprintf(stderr, "usage: %s [-w] [-p PID] [-m MIN_US] [-d SECONDS]\n",
				argv[0]);
			return 2;
		}
	}
	fl = fl_open(&cfg);
	if (!fl) {
		fprintf(stderr, "fsynclat: %s\n", strerror(errno));
		return 1;
	}
	signal(SIGINT, on_signal);
	signal(SIGTERM, on_signal);
	/* Attached: from here on every call is seen. */
	fprintf(stderr, "Tracing fsync and fdatasync%s... Ctrl-C to end.\n",
		cfg.pwrite ? " and pwrite64" : "");
	clock_gettime(CLOCK_MONOTONIC, &end);
	end.tv_sec += seconds;
	if (cfg.min_ns != UINT64_MAX)
		printf("%-16s %7s %7s %4s %-9s %10s %5s\n", "COMM", "PID", "TID", "FD",
		       "CALL", "LAT(us)", "RET");
	while (!__atomic_load_n(&stop, __ATOMIC_RELAXED)) {
		struct timespec now;

		if (fl_poll(fl, 200, print_event, NULL) < 0) {
			perror("fsynclat: poll");
			break;
		}
		clock_gettime(CLOCK_MONOTONIC, &now);
		if (seconds && (now.tv_sec > end.tv_sec ||
				(now.tv_sec == end.tv_sec && now.tv_nsec >= end.tv_nsec)))
			break;
	}
	fl_poll(fl, 0, print_event, NULL);
	if (fl_stats(fl, &st) < 0) {
		perror("fsynclat: stats");
		fl_close(fl);
		return 1;
	}
	for (op = 0; op < (cfg.pwrite ? FL_OPS : FL_PWRITE); op++)
		print_hist(op_name[op], st.hist[op], st.calls[op], st.ns[op]);
	printf("\nerrors %llu, slow events dropped %llu, calls not tracked %llu\n",
	       (unsigned long long)st.errors, (unsigned long long)st.dropped,
	       (unsigned long long)st.untracked);
	fl_close(fl);
	return 0;
}
